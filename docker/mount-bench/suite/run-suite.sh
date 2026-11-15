#!/usr/bin/env bash
# The timed steps of one place: the npm, git and grep groups, each in its own folder under
# BENCH_ROOT, one line per step in /out/steps.jsonl. run.sh runs it in the runner, as uid 1000.
# Usage: run-suite.sh, with
#   BENCH_PLACE        local or mount
#   BENCH_ROOT         a folder that does not exist yet; the suite creates it
#   BENCH_PASS         local only: 1, 2 or 3
#   BENCH_PROFILE      mount only: the benchmark profile, for the log
#   BENCH_METRICS_URL  mount only: the server's /metrics
# Reads the fixtures at /fixtures (fixtures/prepare.sh) and the npm cache at /npm-cache.
# Exits 0 once every step is logged, failed and skipped ones included; 1 for a set-up error.
set -euo pipefail
suite="$(cd "$(dirname "$0")" && pwd)"

FIXTURES=/fixtures
NPM_CACHE=/npm-cache
OUT=/out
LOG="$OUT/steps.jsonl"
PASSES=3
# Each step ends with a sync of this file under BENCH_ROOT, inside the timing: on the mount it
# returns once the server holds the step's work. A file, not a folder: the mount has no fsyncdir.
SYNC_MARKER_NAME=.bench-sync
# A step still running after this long is killed and logged failed (exit code TIMEOUT_EXIT_CODE).
# Long enough for a remote-mount `cp -r`, tens of thousands of requests each with 50 ms added.
STEP_LIMIT_SECONDS=10800
TIMEOUT_EXIT_CODE=124
# Grace between the watchdog's TERM and KILL.
KILL_GRACE_SECONDS=5
# The mount saves some files at release, after the command exits: after a step, /metrics is read
# every SETTLE_INTERVAL_MS until two reads in a row have the same counts, for at most SETTLE_MAX_MS.
SETTLE_INTERVAL_MS=500
SETTLE_MAX_MS=10000
# The request channel: run.sh answers within this time, or the set-up failed.
REQUEST_LIMIT_SECONDS=300
REQUEST_POLL_SECONDS=1
MICROS_PER_SECOND=1000000

fail() { echo "run-suite.sh: $*" >&2; exit 1; }
# Node code that imports steps.mjs. Its path goes in the environment: as argv[1], steps.mjs would
# take itself for the command.
steps_mjs() { STEPS_MJS="$suite/steps.mjs" node --input-type=module "$@"; }

# --- inputs ---------------------------------------------------------------------------------

place=${BENCH_PLACE:-}
root=${BENCH_ROOT:-}
[[ $root == /* ]] || fail "BENCH_ROOT must be an absolute path, not '$root'"
[[ ! -e $root ]] || fail "BENCH_ROOT already exists, leftovers of an earlier run? $root"
case $place in
  local)
    if ! [[ ${BENCH_PASS:-} =~ ^[1-9]$ ]] || ((BENCH_PASS > PASSES)); then fail "BENCH_PASS must be 1 to $PASSES"; fi
    log_pass=$BENCH_PASS
    log_profile=null
    place_label="local disk"
    ;;
  mount)
    [[ -n ${BENCH_METRICS_URL:-} ]] || fail "BENCH_METRICS_URL is required on the mount"
    steps_mjs -e '
      const { PROFILES_IN_ORDER, REAL_S3 } = await import(process.env.STEPS_MJS);
      process.exit([...PROFILES_IN_ORDER, REAL_S3].includes(process.argv[1]) ? 0 : 1);
    ' "${BENCH_PROFILE:-}" || fail "unknown BENCH_PROFILE '${BENCH_PROFILE:-}'"
    log_pass=null
    log_profile="\"$BENCH_PROFILE\""
    place_label=$BENCH_PROFILE
    ;;
  *) fail "BENCH_PLACE must be local or mount, not '$place'" ;;
esac

for needed in "$FIXTURES"/npm/v{1,2}/package-lock.json "$FIXTURES/source/npm/node_modules" \
  "$FIXTURES/source/notes" "$FIXTURES/git/repo.git" "$FIXTURES/git/refs.env" "$FIXTURES/notes.env" "$NPM_CACHE"; do
  [[ -e $needed ]] || fail "missing $needed (run fixtures/prepare.sh)"
done
# shellcheck disable=SC1091  # written by fixtures/git/fetch.sh: BENCH_GIT_REF, BENCH_GIT_REF2
source "$FIXTURES/git/refs.env"
# shellcheck disable=SC1091  # written by fixtures/prepare.sh: BENCH_PHRASE
source "$FIXTURES/notes.env"

# The suite holds nothing open under the mount, so a remount can stop it cleanly.
cd /
if [[ $place == mount ]]; then
  node "$suite/metrics.mjs" "$BENCH_METRICS_URL" > /dev/null || fail "cannot read $BENCH_METRICS_URL"
fi

npm_flags=(--offline --no-audit --no-fund --ignore-scripts --no-bin-links --loglevel=error --cache "$NPM_CACHE")
# Checking out a tag detaches HEAD; git's advice about it is noise in the run's output.
git_config_index=${GIT_CONFIG_COUNT:-0}
export "GIT_CONFIG_KEY_$git_config_index=advice.detachedHead" "GIT_CONFIG_VALUE_$git_config_index=false"
export GIT_CONFIG_COUNT=$((git_config_index + 1))

work=$(mktemp -d)
answer=""
step_group=""
watchdog_group=""
stop_step() {
  [[ -z $step_group ]] || kill -KILL -- "-$step_group" 2> /dev/null || true
  [[ -z $watchdog_group ]] || kill -KILL -- "-$watchdog_group" 2> /dev/null || true
}
trap 'stop_step; rm -rf "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- the request channel ----------------------------------------------------------------------

# request WORD: asks run.sh for a remount or a page-cache drop and sets `answer` to its reply,
# ok or failed. No reply within REQUEST_LIMIT_SECONDS fails the set-up: the run never hangs here.
# A variable, not printed: in a command substitution the set-up failure would only end a subshell.
request() {
  local deadline=$((EPOCHSECONDS + REQUEST_LIMIT_SECONDS))
  rm -f "$OUT/request.done"
  # Renamed into place, so run.sh never reads a half-written request.
  echo "$1" > "$OUT/request.tmp"
  mv "$OUT/request.tmp" "$OUT/request"
  until [[ -e $OUT/request.done ]]; do
    ((EPOCHSECONDS < deadline)) || fail "no answer to the '$1' request within $REQUEST_LIMIT_SECONDS s"
    sleep "$REQUEST_POLL_SECONDS"
  done
  answer=$(< "$OUT/request.done")
  rm -f "$OUT/request.done"
}

# --- timing, request counts and the step log --------------------------------------------------

micros_now() { local now=${EPOCHREALTIME/[.,]/}; echo "$((10#$now))"; }
format_seconds() { printf '%d.%06d' "$(($1 / MICROS_PER_SECOND))" "$(($1 % MICROS_PER_SECOND))"; }

# settle BEFORE START_MICROS: after a mount step, reads /metrics until two reads in a row have the
# same counts and prints the log fields settled_seconds (from the step's start to the first of
# the two reads), settled and routes (the step's requests). Gives up after SETTLE_MAX_MS with
# settled false. A count below BEFORE's means the server restarted during the step: such a read
# never counts as settled, so the report flags the step. A failed read exits 1 with one line: the
# caller then fails the set-up, and the report shows the step as missing.
settle() {
  # The path in the environment: as argv[1], metrics.mjs would take itself for the command.
  # shellcheck disable=SC2016  # JavaScript template strings
  METRICS_MJS="$suite/metrics.mjs" node --input-type=module -e '
    const [url, beforeFile, startMicros, intervalMs, maxMs] = process.argv.slice(1);
    const { fetchMetrics, diffMetrics } = await import(process.env.METRICS_MJS);
    const { readFileSync } = await import("node:fs");
    const before = JSON.parse(readFileSync(beforeFile, "utf8"));
    const sameCounts = (a, b) =>
      Object.keys(a).length === Object.keys(b).length &&
      Object.entries(a).every(([key, route]) => b[key]?.count === route.count);
    const restarted = (routes) =>
      Object.entries(before).some(([key, route]) => (routes[key]?.count ?? 0) < route.count);
    const read = async () => {
      const atMicros = (performance.timeOrigin + performance.now()) * 1000;
      try {
        return { atMicros, routes: await fetchMetrics(url) };
      } catch (error) {
        console.error(`cannot read metrics from ${url}: ${error.cause?.code ?? error.message}`);
        process.exit(1);
      }
    };
    const round = (seconds) => Number(seconds.toFixed(6));
    const first = await read();
    let previous = first;
    let settledAt = null;
    for (;;) {
      await new Promise((resolve) => setTimeout(resolve, Number(intervalMs)));
      const current = await read();
      if (sameCounts(previous.routes, current.routes) && !restarted(current.routes)) {
        settledAt = previous;
        break;
      }
      previous = current;
      if ((current.atMicros - first.atMicros) / 1000 >= Number(maxMs)) break;
    }
    const routes = diffMetrics(before, previous.routes);
    for (const route of Object.values(routes)) route.seconds = round(route.seconds);
    const fields = {
      settled_seconds: settledAt && round((settledAt.atMicros - Number(startMicros)) / 1e6),
      settled: settledAt !== null,
      routes,
    };
    console.log(JSON.stringify(fields).slice(1, -1));
  ' "$BENCH_METRICS_URL" "$1" "$2" "$SETTLE_INTERVAL_MS" "$SETTLE_MAX_MS"
}

# log_line STEP FIELDS: one JSON line; FIELDS is the rest of the object, without braces.
log_line() {
  printf '{"place":"%s","pass":%s,"profile":%s,"group":"%s","step":"%s",%s}\n' \
    "$place" "$log_pass" "$log_profile" "$group" "$1" "$2" >> "$LOG"
}

# run_limited DIR CMD...: CMD in DIR in its own process group, killed with all its children
# once it runs longer than STEP_LIMIT_SECONDS (exit code TIMEOUT_EXIT_CODE).
run_limited() {
  local dir=$1 status=0
  shift
  rm -f "$work/timed-out"
  set -m
  (cd "$dir" && "$@") > /dev/null < /dev/null &
  step_group=$!
  (
    sleep "$STEP_LIMIT_SECONDS"
    : > "$work/timed-out"
    kill -TERM -- "-$step_group"
    sleep "$KILL_GRACE_SECONDS"
    kill -KILL -- "-$step_group"
  ) > /dev/null 2>&1 &
  watchdog_group=$!
  set +m
  wait "$step_group" || status=$?
  kill -KILL -- "-$watchdog_group" 2> /dev/null || true
  wait "$watchdog_group" 2> /dev/null || true
  step_group=""
  watchdog_group=""
  if [[ -e $work/timed-out ]]; then return "$TIMEOUT_EXIT_CODE"; fi
  return "$status"
}

# step_then_sync CMD...: CMD, then the sync that ends the step. The exit code is CMD's; a failed
# sync fails the step with its own message.
step_then_sync() {
  local status=0
  "$@" || status=$?
  sync "$root/$SYNC_MARKER_NAME" || { echo "run-suite.sh: sync of $root/$SYNC_MARKER_NAME failed" >&2; ((status != 0)) || status=1; }
  return "$status"
}

# step NAME DIR CMD...: times CMD in DIR and logs it, with the mount's requests on the mount.
# After a failed step the group's later steps here are logged skipped: they would measure a
# broken tree. step_extra (set by the caller) adds fields to the line.
step() {
  local name=$1 dir=$2 exit_code=0 start end seconds fields
  shift 2
  if $group_failed; then
    log_line "$name" '"skipped":true'
    echo "$place / $group / $name: skipped"
    return
  fi
  if [[ $place == mount ]]; then
    node "$suite/metrics.mjs" "$BENCH_METRICS_URL" > "$work/before.json" \
      || fail "$group / $name: cannot read $BENCH_METRICS_URL before the step"
  fi
  echo "starting $place_label / $group / $name"
  start=$(micros_now)
  run_limited "$dir" step_then_sync "$@" || exit_code=$?
  end=$(micros_now)
  seconds=$(format_seconds $((end - start)))
  fields="\"seconds\":$seconds,\"exit_code\":$exit_code$step_extra"
  if [[ $place == mount ]]; then
    fields+=",$(settle "$work/before.json" "$start")" \
      || fail "$group / $name: cannot read $BENCH_METRICS_URL after the step"
  fi
  log_line "$name" "$fields"
  echo "$place / $group / $name: $seconds s, exit $exit_code"
  ((exit_code == 0)) || group_failed=true
  step_extra=""
}

# --- step commands ----------------------------------------------------------------------------

copy_lockfiles() { cp "$FIXTURES/npm/$1/package.json" "$FIXTURES/npm/$1/package-lock.json" "$2/"; }

# The clone must have checked out a file and written exactly one pack: an empty or unpacked
# clone would not do the work the step measures.
clone_and_check() {
  local files first packs
  git clone --quiet --branch "$BENCH_GIT_REF" "file://$FIXTURES/git/repo.git" clone || return
  files=$(git -C clone ls-files)
  first=${files%%$'\n'*}
  [[ -n $first && -f clone/$first ]] || { echo "the clone checked out no file" >&2; return 1; }
  packs=$(shopt -s nullglob; set -- clone/.git/objects/pack/*.pack; echo $#)
  ((packs == 1)) || { echo "the clone has $packs pack files, expected 1" >&2; return 1; }
}

check_clean() {
  local changes
  changes=$(git status --porcelain)
  [[ -z $changes ]] || { printf 'the clone is not clean:\n%s\n' "$changes" >&2; return 1; }
}

# Before the cold grep, untimed: a fresh mount container, or an empty page cache on local disk.
# A failed remount fails the set-up; a failed page-cache drop is logged and the grep runs warm.
before_cold_grep() {
  if [[ $place == mount ]]; then
    request remount
    [[ $answer == ok ]] || fail "the remount before the cold grep failed"
  else
    local dropped=false
    request drop-caches
    [[ $answer != ok ]] || dropped=true
    step_extra=",\"caches_dropped\":$dropped"
  fi
}

# --- groups: each step name comes from steps.mjs, the report's list ----------------------------

npm_step() {
  local name=$1 dir=$2
  case $name in
    "npm ci") step "$name" "$dir" npm ci "${npm_flags[@]}" ;;
    "npm install after the bump")
      $group_failed || copy_lockfiles v2 "$dir"
      step "$name" "$dir" npm install "${npm_flags[@]}"
      ;;
    "npm install again") step "$name" "$dir" npm install "${npm_flags[@]}" ;;
    "rm -rf node_modules") step "$name" "$dir" rm -rf node_modules ;;
    "cp -r node_modules")
      step "$name" "$dir" cp -r "$FIXTURES/source/npm/node_modules" node_modules
      # The copy is removed untimed; only one rm -rf of node_modules is measured.
      rm -rf "${dir:?}/node_modules" || echo "run-suite.sh: cannot remove the copied node_modules" >&2
      ;;
    *) fail "no command for npm step '$name'" ;;
  esac
}

git_step() {
  local name=$1 dir=$2
  case $name in
    "git clone") step "$name" "$dir" clone_and_check ;;
    "git status") step "$name" "$dir/clone" check_clean ;;
    "git checkout") step "$name" "$dir/clone" git checkout --quiet "$BENCH_GIT_REF2" ;;
    "rm -rf the clone") step "$name" "$dir" rm -rf clone ;;
    *) fail "no command for git step '$name'" ;;
  esac
}

grep_step() {
  local name=$1 dir=$2
  case $name in
    "cold grep -r")
      $group_failed || before_cold_grep
      step "$name" "$dir" grep -r "$BENCH_PHRASE" .
      ;;
    "warm grep -r") step "$name" "$dir" grep -r "$BENCH_PHRASE" . ;;
    "find -type f") step "$name" "$dir" find . -type f ;;
    "ls -lR") step "$name" "$dir" ls -lR ;;
    *) fail "no command for grep step '$name'" ;;
  esac
}

# Untimed set-up of a group's folder.
prepare_group() {
  local dir=$1
  case $group in
    npm) mkdir "$dir" && copy_lockfiles v1 "$dir" ;;
    git) mkdir "$dir" ;;
    grep) cp -r "$FIXTURES/source/notes" "$dir" ;;
  esac
}

mkdir "$root"
# Untimed, and outside every folder a step removes.
: > "$root/$SYNC_MARKER_NAME"
mapfile -t groups < <(steps_mjs -e 'console.log((await import(process.env.STEPS_MJS)).GROUPS.join("\n"))')
((${#groups[@]} > 0)) || fail "steps.mjs lists no groups"
for group in "${groups[@]}"; do
  mapfile -t names < <(node "$suite/steps.mjs" "$group")
  ((${#names[@]} > 0)) || fail "steps.mjs lists no steps for $group"
  dir="$root/$group"
  prepare_group "$dir" || fail "cannot set up the $group group in $dir"
  group_failed=false
  step_extra=""
  for name in "${names[@]}"; do "${group}_step" "$name" "$dir"; done
done
