#!/usr/bin/env bash
# The mount bench's timed steps. Runs wherever the mount is (a container or a host); a driver
# starts the stack, sets the variables below, runs this, then report.mjs. Needs bash 5, node and git.
# Usage: run-suite.sh
#
# Required: BENCH_MOUNT_DIR (empty folder in the mount), BENCH_LOCAL_DIR (empty folder on local
#   disk), BENCH_METRICS_URL (server /metrics), BENCH_FIXTURES_DIR (prepared by
#   fixtures/prepare.sh), BENCH_LOG (step log to append to), BENCH_REMOUNT_CMD (restarts the mount
#   with empty caches and returns when it is ready; run from /).
# Optional: BENCH_SCENARIOS (comma list of npm, git, grep; default all), BENCH_NPM_BIN_LINKS
#   (0, the default, adds --no-bin-links to every npm call; removed by MT4), BENCH_SMOKE (1: the
#   small fixtures), BENCH_KNOWLEDGE_FILES (default 5000, 200 with BENCH_SMOKE=1),
#   BENCH_GIT_REF / BENCH_GIT_REF2 (override the fixtures' refs.env).
# Test-only: BENCH_STEP_LIMIT_SECONDS overrides the step watchdog's limit.
#
# Exits 0 once every step is logged, failed ones included; non-zero only for a set-up error.
if ((BASH_VERSINFO[0] < 5)); then echo "run-suite.sh: needs bash 5 (this is bash $BASH_VERSION)" >&2; exit 1; fi
set -euo pipefail
suite="$(cd "$(dirname "$0")" && pwd)"
gen_knowledge="$suite/../fixtures/knowledge/gen.sh"

# A step still running after this long is killed and logged failed, so a stuck mount cannot
# hold the run until the CI timeout.
STEP_LIMIT_SECONDS=${BENCH_STEP_LIMIT_SECONDS:-1800}
TIMEOUT_EXIT_CODE=124
# Grace between the watchdog's TERM and KILL.
KILL_GRACE_SECONDS=5
# The mount saves some files at release and finishes prefetches after a command exits: the
# after-snapshot waits until two reads this far apart match, for at most SETTLE_MAX_MS.
SETTLE_INTERVAL_MS=500
SETTLE_MAX_MS=10000
MICROS_PER_SECOND=1000000
SMOKE_KNOWLEDGE_FILES=200
FULL_KNOWLEDGE_FILES=5000
ALL_SCENARIOS=(npm git grep)
REQUIRED=(BENCH_MOUNT_DIR BENCH_LOCAL_DIR BENCH_METRICS_URL BENCH_FIXTURES_DIR BENCH_LOG BENCH_REMOUNT_CMD)

fail() { echo "run-suite.sh: $*" >&2; exit 1; }

# --- inputs ---------------------------------------------------------------------------------

missing=()
for name in "${REQUIRED[@]}"; do [[ -n ${!name:-} ]] || missing+=("$name"); done
((${#missing[@]} == 0)) || fail "missing required variable: ${missing[*]}"
[[ $STEP_LIMIT_SECONDS =~ ^[1-9][0-9]*$ ]] || fail "BENCH_STEP_LIMIT_SECONDS must be a positive whole number"

smoke=${BENCH_SMOKE:-0}
[[ $smoke == 0 || $smoke == 1 ]] || fail "BENCH_SMOKE must be 0 or 1"
bin_links=${BENCH_NPM_BIN_LINKS:-0}
[[ $bin_links == 0 || $bin_links == 1 ]] || fail "BENCH_NPM_BIN_LINKS must be 0 or 1"
default_files=$FULL_KNOWLEDGE_FILES
[[ $smoke == 0 ]] || default_files=$SMOKE_KNOWLEDGE_FILES
knowledge_files=${BENCH_KNOWLEDGE_FILES:-$default_files}
[[ $knowledge_files =~ ^[1-9][0-9]*$ ]] || fail "BENCH_KNOWLEDGE_FILES must be a positive whole number"

IFS=, read -r -a requested <<< "${BENCH_SCENARIOS:-npm,git,grep}"
for scenario in "${requested[@]}"; do
  [[ " ${ALL_SCENARIOS[*]} " == *" $scenario "* ]] || fail "unknown scenario in BENCH_SCENARIOS: '$scenario'"
done
wanted() { [[ ",${BENCH_SCENARIOS:-npm,git,grep}," == *",$1,"* ]]; }

# Absolute paths, because the suite works from / (it must hold nothing under the mount while
# the mount restarts) and every step runs in a subshell that enters its own folder.
absolute_dir() { [[ -d $1 ]] || fail "$2 is not a folder: $1"; (cd "$1" && pwd); }
mount_dir=$(absolute_dir "$BENCH_MOUNT_DIR" BENCH_MOUNT_DIR)
local_dir=$(absolute_dir "$BENCH_LOCAL_DIR" BENCH_LOCAL_DIR)
fixtures=$(absolute_dir "$BENCH_FIXTURES_DIR" BENCH_FIXTURES_DIR)
log=$BENCH_LOG
[[ $log == /* ]] || log="$PWD/$log"
cd /

for place_dir in "$mount_dir" "$local_dir"; do
  [[ -z $(ls -A "$place_dir") ]] || fail "not empty, leftovers of an earlier run? $place_dir"
done

npm_lockfiles="$fixtures/npm"
[[ $smoke == 0 ]] || npm_lockfiles="$fixtures/npm/smoke"
if wanted npm; then
  for needed in "$npm_lockfiles/v1/package-lock.json" "$npm_lockfiles/v2/package-lock.json" "$fixtures/npm-cache"; do
    [[ -e $needed ]] || fail "missing fixture $needed (run fixtures/prepare.sh)"
  done
fi
if wanted git; then
  for needed in "$fixtures/git/repo.git" "$fixtures/git/refs.env"; do
    [[ -e $needed ]] || fail "missing fixture $needed (run fixtures/prepare.sh)"
  done
  # The caller's BENCH_GIT_REF and BENCH_GIT_REF2 win over the fetched defaults.
  ref_override=${BENCH_GIT_REF:-}
  ref2_override=${BENCH_GIT_REF2:-}
  # shellcheck source=/dev/null
  source "$fixtures/git/refs.env"
  git_ref=${ref_override:-$BENCH_GIT_REF}
  git_ref2=${ref2_override:-$BENCH_GIT_REF2}
fi

node "$suite/metrics.mjs" "$BENCH_METRICS_URL" > /dev/null || fail "the metrics endpoint is unreachable: $BENCH_METRICS_URL"

npm_flags=(--offline --no-audit --no-fund --ignore-scripts --loglevel=error --cache "$fixtures/npm-cache")
[[ $bin_links == 1 ]] || npm_flags+=(--no-bin-links)
# Checking out a tag detaches HEAD; git's advice about it is noise in the run's output.
# Appended to the caller's GIT_CONFIG_* entries, which stay in effect.
git_config_index=${GIT_CONFIG_COUNT:-0}
export "GIT_CONFIG_KEY_$git_config_index=advice.detachedHead" "GIT_CONFIG_VALUE_$git_config_index=false"
export GIT_CONFIG_COUNT=$((git_config_index + 1))

work=$(mktemp -d)
step_group=""
watchdog_group=""
stop_step() {
  [[ -z $step_group ]] || kill -KILL -- "-$step_group" 2> /dev/null || true
  [[ -z $watchdog_group ]] || kill -KILL -- "-$watchdog_group" 2> /dev/null || true
}
trap 'stop_step; rm -rf "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- timing, requests and the step log --------------------------------------------------------

micros_now() { local now=${EPOCHREALTIME/[.,]/}; echo "$((10#$now))"; }
format_seconds() { printf '%d.%06d' "$(($1 / MICROS_PER_SECOND))" "$(($1 % MICROS_PER_SECOND))"; }
snapshot() { node "$suite/metrics.mjs" "$BENCH_METRICS_URL" > "$1"; }

# settled_snapshot OUT: the first read that matches the read SETTLE_INTERVAL_MS before it, or the
# last read after SETTLE_MAX_MS. Sets counts_settled, so the step log can say the counts moved on
# (a status would run the function under `||`, where set -e no longer stops a failed read).
settled_snapshot() {
  local waited=0 interval
  interval=$(printf '%d.%03d' "$((SETTLE_INTERVAL_MS / 1000))" "$((SETTLE_INTERVAL_MS % 1000))")
  counts_settled=true
  snapshot "$1"
  while ((waited < SETTLE_MAX_MS)); do
    sleep "$interval"
    waited=$((waited + SETTLE_INTERVAL_MS))
    snapshot "$work/settle.json"
    if [[ $(node "$suite/delta.mjs" "$1" "$work/settle.json") == "{}" ]]; then return; fi
    mv "$work/settle.json" "$1"
  done
  counts_settled=false
}

log_line() { printf '{"scenario":"%s","step":"%s","place":"%s",%s}\n' "$scenario" "$1" "$place" "$2" >> "$log"; }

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

# step [--before HOOK] NAME DIR CMD...: times CMD in DIR and logs it. HOOK runs untimed first
# and its failure fails the step. After a failed step the scenario's later steps at this place
# are logged skipped, because they would measure a broken tree.
step() {
  local hook="" name dir exit_code=0 start end requests="{}"
  if [[ $1 == --before ]]; then hook=$2; shift 2; fi
  name=$1 dir=$2
  shift 2
  if $scenario_failed; then
    log_line "$name" '"skipped":true'
    echo "$scenario / $name ($place): skipped"
    return
  fi
  step_extra=""
  if [[ -n $hook ]]; then "$hook" || exit_code=$?; fi
  if ((exit_code != 0)); then
    log_line "$name" "\"seconds\":0,\"exit_code\":$exit_code,\"requests\":{}$step_extra"
    echo "$scenario / $name ($place): set-up failed (exit $exit_code)"
    scenario_failed=true
    return
  fi
  [[ $place == local ]] || snapshot "$work/before.json"
  start=$(micros_now)
  run_limited "$dir" "$@" || exit_code=$?
  end=$(micros_now)
  if [[ $place == mount ]]; then
    settled_snapshot "$work/after.json"
    requests=$(node "$suite/delta.mjs" "$work/before.json" "$work/after.json")
    $counts_settled || step_extra+=',"settled":false'
  fi
  log_line "$name" "\"seconds\":$(format_seconds $((end - start))),\"exit_code\":$exit_code,\"requests\":$requests$step_extra"
  echo "$scenario / $name ($place): $(format_seconds $((end - start))) s, exit $exit_code"
  ((exit_code == 0)) || scenario_failed=true
}

# --- step commands ----------------------------------------------------------------------------

count_files() { find "$1" -type f | wc -l; }

copy_lockfiles() { cp "$1/package.json" "$1/package-lock.json" "$2/"; }

# The clone must have checked out a file and written exactly one pack: an empty or unpacked
# clone would pass the gate without doing the work it measures.
clone_and_check() {
  local files first packs
  git clone --quiet --branch "$git_ref" "file://$fixtures/git/repo.git" clone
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

drop_local_caches() {
  local dropped=false
  sync
  if { echo 3 > /proc/sys/vm/drop_caches; } 2> /dev/null || sudo -n drop-caches > /dev/null 2>&1; then dropped=true; fi
  step_extra=",\"caches_dropped\":$dropped"
}

remount() { (cd / && bash -c "$BENCH_REMOUNT_CMD"); }

# --- scenarios: each step name comes from steps.mjs, the report's list ----------------------

npm_step() {
  local name=$1 app=$2
  case $name in
    "npm ci") step "$name" "$app" npm "${npm_flags[@]}" ci ;;
    "find node_modules") step "$name" "$app" count_files node_modules ;;
    "npm install after the bump")
      $scenario_failed || copy_lockfiles "$npm_lockfiles/v2" "$app"
      step "$name" "$app" npm "${npm_flags[@]}" install
      ;;
    "npm install again") step "$name" "$app" npm "${npm_flags[@]}" install ;;
    "rm -rf node_modules" | "rm -rf node_modules again") step "$name" "$app" rm -rf node_modules ;;
    "cp -r node_modules") step "$name" "$app" cp -r "$local_dir/source/npm/node_modules" node_modules ;;
    *) fail "no command for npm step '$name'" ;;
  esac
}

git_step() {
  local name=$1 dir=$2
  case $name in
    "git clone") step "$name" "$dir" clone_and_check ;;
    "git status") step "$name" "$dir/clone" check_clean ;;
    "git checkout") step "$name" "$dir/clone" git checkout --quiet "$git_ref2" ;;
    "rm -rf the clone") step "$name" "$dir" rm -rf clone ;;
    *) fail "no command for git step '$name'" ;;
  esac
}

grep_step() {
  local name=$1 dir=$2 cold_hook=remount
  [[ $place == mount ]] || cold_hook=drop_local_caches
  case $name in
    "cold grep -r") step --before "$cold_hook" "$name" "$dir" grep -r "$phrase" . ;;
    "warm grep -r") step "$name" "$dir" grep -r "$phrase" . ;;
    "find -type f") step "$name" "$dir" count_files . ;;
    "ls -lR") step "$name" "$dir" ls -lR ;;
    *) fail "no command for grep step '$name'" ;;
  esac
}

# Untimed set-up of one scenario at one place; prints the folder its steps run in.
prepare_place() {
  local root=$1
  case $scenario in
    npm) mkdir "$root/npm" && copy_lockfiles "$npm_lockfiles/v1" "$root/npm" && echo "$root/npm" ;;
    git) mkdir "$root/git" && echo "$root/git" ;;
    grep) mkdir "$root/grep" && cp -R "$local_dir/source/knowledge" "$root/grep/knowledge" && echo "$root/grep/knowledge" ;;
  esac
}

# Untimed set-up shared by both places: the local npm tree that cp -r copies, the knowledge tree.
prepare_sources() {
  case $scenario in
    npm)
      mkdir -p "$local_dir/source/npm"
      copy_lockfiles "$npm_lockfiles/v1" "$local_dir/source/npm"
      (cd "$local_dir/source/npm" && npm "${npm_flags[@]}" ci > /dev/null) || fail "cannot install the local npm source tree"
      ;;
    grep)
      "$gen_knowledge" "$local_dir/source/knowledge" "$knowledge_files"
      phrase=$("$gen_knowledge" --phrase)
      ;;
  esac
}

for scenario in "${ALL_SCENARIOS[@]}"; do
  wanted "$scenario" || continue
  mapfile -t names < <(node "$suite/steps.mjs" "$scenario")
  ((${#names[@]} > 0)) || fail "steps.mjs lists no steps for $scenario"
  prepare_sources
  for place in local mount; do
    root=$local_dir
    [[ $place == local ]] || root=$mount_dir
    dir=$(prepare_place "$root") || fail "cannot set up $scenario at $place"
    scenario_failed=false
    for name in "${names[@]}"; do "${scenario}_step" "$name" "$dir"; done
  done
done
