#!/usr/bin/env bash
# The timed steps of one place: the groups in BENCH_GROUPS (default: npm, git and grep), each in its own folder under
# BENCH_ROOT, one line per step in /out/steps.jsonl. run.sh runs it in the runner, as uid 1000.
# Usage: run-suite.sh, with
#   BENCH_PLACE        local or mount
#   BENCH_ROOT         a folder that does not exist yet; the suite creates it
#   BENCH_PASS         local only: 1, 2 or 3
#   BENCH_PROFILE      mount only: the benchmark profile, for the log
#   BENCH_METRICS_URL  mount only: the server's /metrics
#   BENCH_API_URL      mount only: the server's API, straight from the runner (open mode)
#   BENCH_GROUPS       comma-separated groups to run (default: every group but the opt-in ones)
#   BENCH_SQLITE_COMMITS, BENCH_SIZE_DIVISOR   the large group's commit count and size divisor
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
# The large group's files, made once per run on the runner's disk and copied into each step's folder.
LARGE_FIXTURES=$FIXTURES/large
# The changed bytes of the SQLite step, found by the local counting pass and read by every later run.
SQLITE_CHANGED_BYTES_FILE=$OUT/sqlite-changed-bytes.json
# The routes whose requests save a file's content: a new version, an append, a delta, a batch.
SAVE_ROUTES='["PUT /v1/files/{*path}","PATCH /v1/files/{*path}","POST /v1/files/{*path}","POST /v1/batch"]'
MICROS_PER_SECOND=1000000
# Where the mount's root is in the runner, and how long a file put through the API may take to show.
MOUNT_ROOT=/share/fs
# The mount's status file: its change feed lines are read before and after each mount step.
STATUS_FILE=$MOUNT_ROOT/.mindmount/status
VISIBLE_LIMIT_SECONDS=60
# The mount trusts its record of a file this long (mount spec "Freshness"); a re-read step's
# set-up waits past it after the other writer's commit, so the step itself finds the change.
PAST_FRESHNESS_SECONDS=1.1
# The SQLite history step's folder (history on, on the mount) and its window.
HISTORY_FOLDER_NAME=history
HISTORY_WINDOW_DAYS=30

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
    [[ -n ${BENCH_API_URL:-} ]] || fail "BENCH_API_URL is required on the mount"
    steps_mjs -e '
      const { PROFILES_IN_ORDER, REAL_S3 } = await import(process.env.STEPS_MJS);
      process.exit([...PROFILES_IN_ORDER, REAL_S3].includes(process.argv[1]) ? 0 : 1);
    ' "${BENCH_PROFILE:-}" || fail "unknown BENCH_PROFILE '${BENCH_PROFILE:-}'"
    log_pass=null
    log_profile="\"$BENCH_PROFILE\""
    place_label=$BENCH_PROFILE
    # The large scenarios read the mount container's byte counters through the request channel.
    export BENCH_COUNTERS=1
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

# feed_snapshot FILE: the server's change feed metrics and the mount's status lines, with the
# time they were read, into FILE. Read before the step's request counts and after they settled,
# so the status read's own requests count in no step.
feed_snapshot() {
  # shellcheck disable=SC2016  # JavaScript template strings
  METRICS_MJS="$suite/metrics.mjs" node --input-type=module -e '
    const [url, statusFile, out] = process.argv.slice(1);
    const { fetchFeed, parseMountStatus } = await import(process.env.METRICS_MJS);
    const { readFileSync, writeFileSync } = await import("node:fs");
    const atMicros = (performance.timeOrigin + performance.now()) * 1000;
    let status = null;
    try {
      status = parseMountStatus(readFileSync(statusFile, "utf8"));
    } catch (error) {
      console.error(`cannot read ${statusFile}: ${error.message}`);
    }
    try {
      writeFileSync(out, JSON.stringify({ atMicros, feed: await fetchFeed(url), status }));
    } catch (error) {
      console.error(`cannot read the feed metrics from ${url}: ${error.cause?.code ?? error.message}`);
      process.exit(1);
    }
  ' "$BENCH_METRICS_URL" "$STATUS_FILE" "$1"
}

# feed_fields BEFORE AFTER: the log field feed, what the change feed did between two snapshots.
feed_fields() {
  # shellcheck disable=SC2016  # JavaScript template strings
  METRICS_MJS="$suite/metrics.mjs" node --input-type=module -e '
    const [beforeFile, afterFile] = process.argv.slice(1);
    const { diffFeed, diffMountStatus } = await import(process.env.METRICS_MJS);
    const { readFileSync } = await import("node:fs");
    const [before, after] = [beforeFile, afterFile].map((file) => JSON.parse(readFileSync(file, "utf8")));
    const seconds = (after.atMicros - before.atMicros) / 1e6;
    const feed = { ...diffFeed(before.feed, after.feed, seconds), mount: diffMountStatus(before.status, after.status) };
    console.log(`"feed":${JSON.stringify(feed)}`);
  ' "$1" "$2"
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
# broken tree. step_extra (set by the caller) adds fields to the line; step_finish (a function name,
# set by the caller) runs after the counts settled, gets the settle fields and the exit code, and
# prints more fields (none is fine); step_excluded (a function name) prints microseconds to leave
# out of the step's time.
step() {
  local name=$1 dir=$2 exit_code=0 start end seconds fields settled finished excluded=0
  shift 2
  if $group_failed; then
    log_line "$name" '"skipped":true'
    echo "$place / $group / $name: skipped"
    return
  fi
  if [[ $place == mount ]]; then
    feed_snapshot "$work/feed-before.json" || fail "$group / $name: cannot read the feed before the step"
    node "$suite/metrics.mjs" "$BENCH_METRICS_URL" > "$work/before.json" \
      || fail "$group / $name: cannot read $BENCH_METRICS_URL before the step"
  fi
  echo "starting $place_label / $group / $name"
  start=$(micros_now)
  run_limited "$dir" step_then_sync "$@" || exit_code=$?
  end=$(micros_now)
  # Time spent waiting on the harness (the large scenarios' counter requests) is not the step's.
  [[ -z $step_excluded ]] || excluded=$("$step_excluded")
  start=$((start + excluded))
  seconds=$(format_seconds $((end - start)))
  fields="\"seconds\":$seconds,\"exit_code\":$exit_code$step_extra"
  if [[ $place == mount ]]; then
    settled=$(settle "$work/before.json" "$start") \
      || fail "$group / $name: cannot read $BENCH_METRICS_URL after the step"
    fields+=",$settled"
    feed_snapshot "$work/feed-after.json" || fail "$group / $name: cannot read the feed after the step"
    fields+=",$(feed_fields "$work/feed-before.json" "$work/feed-after.json")"
  fi
  if [[ -n $step_finish ]]; then
    finished=$("$step_finish" "${settled:-}" "$exit_code") || fail "$group / $name: $step_finish failed"
    [[ -z $finished ]] || fields+=",$finished"
  fi
  log_line "$name" "$fields"
  echo "$place / $group / $name: $seconds s, exit $exit_code"
  ((exit_code == 0)) || group_failed=true
  step_extra=""
  step_finish=""
  step_excluded=""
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

# --- the large group --------------------------------------------------------------------------

# large_fixture KIND: the scenario file of that kind, made once per run; prints its path.
large_fixture() { node "$suite/large/setup.mjs" "$1" "$LARGE_FIXTURES"; }

# A step's own counts and bytes: the scenario's printed line, the save requests from the settle
# fields (given as $1), and the mount's byte counters around the step (run.sh answers `counters`
# with "<tx> <rx>"; local disk has none).
large_finish() {
  local after="" exit_code=$2 manifest_bytes=""
  # A failed scenario has no result line: the step is logged failed, with no byte fields.
  ((exit_code == 0)) || return 0
  if [[ $place == mount ]]; then
    request counters
    after=$answer
    [[ $after != failed ]] || fail "the counters request failed after the step"
    node "$suite/metrics.mjs" --object-storage "$BENCH_METRICS_URL" > "$work/object-after.json" \
      || fail "cannot read the object-storage counters from $BENCH_METRICS_URL after the step"
    manifest_bytes=$(manifest_bytes "${large_manifest_path#"$MOUNT_ROOT"}") || fail "cannot read the manifest of $large_manifest_path"
  fi
  OBJECT_BEFORE="$work/object-before.json" OBJECT_AFTER="$work/object-after.json" SCENARIO_FILE="$work/scenario.json" SETTLED="{$1}" COUNTERS_BEFORE="$counters_before" COUNTERS_AFTER="$after" \
    MANIFEST_BYTES="${manifest_bytes:-}" SAVE_ROUTES=$SAVE_ROUTES node -e '
      const { readFileSync } = require("node:fs");
      const env = process.env;
      const scenario = JSON.parse(readFileSync(env.SCENARIO_FILE, "utf8"));
      const fields = { ...scenario };
      if (env.COUNTERS_AFTER) {
        const [tx0, rx0] = env.COUNTERS_BEFORE.split(" ").map(Number);
        const [tx1, rx1] = env.COUNTERS_AFTER.split(" ").map(Number);
        fields.tx_bytes = tx1 - tx0;
        fields.rx_bytes = rx1 - rx0;
        const routes = JSON.parse(env.SETTLED).routes ?? {};
        const object = (file) => JSON.parse(readFileSync(file, "utf8"));
        const [objectBefore, objectAfter] = [object(env.OBJECT_BEFORE), object(env.OBJECT_AFTER)];
        fields.object_uploaded_bytes = objectAfter.uploaded - objectBefore.uploaded;
        fields.object_copied_bytes = objectAfter.copied - objectBefore.copied;
        // null for a server without the request counter, so the report prints "-".
        fields.object_requests = objectAfter.requests && Object.fromEntries(
          Object.entries(objectAfter.requests).map(([op, count]) => [op, count - (objectBefore.requests?.[op] ?? 0)]),
        );
        fields.manifest_bytes = env.MANIFEST_BYTES === "null" ? null : Number(env.MANIFEST_BYTES);
        fields.saves = JSON.parse(env.SAVE_ROUTES).reduce((sum, key) => sum + (routes[key]?.count ?? 0), 0);
      }
      console.log(JSON.stringify(fields).slice(1, -1));
    ' || return
}

# manifest_bytes SERVER_PATH: the size of the file's manifest as the server answers it
# (`GET ?manifest`, the manifest a save's answer carries; an inline file answers one with no
# chunks), or null when there is no file (404). Any other answer fails.
manifest_bytes() {
  # shellcheck disable=SC2016  # JavaScript template strings
  node --input-type=module -e '
    const [api, path] = process.argv.slice(1);
    const response = await fetch(`${api}/v1/files${path}?manifest`, { signal: AbortSignal.timeout(30_000) });
    if (response.ok) console.log((await response.arrayBuffer()).byteLength);
    else if (response.status === 404) console.log("null");
    else {
      console.error(`GET ${path}?manifest answered ${response.status}: ${await response.text()}`);
      process.exit(1);
    }
  ' "$BENCH_API_URL" "$1"
}

# large_cmd SCRIPT ARGS...: a scenario script; its one line of output is kept for large_finish.
large_cmd() {
  local script=$1
  shift
  node "$suite/large/$script" "$@" > "$work/scenario.json" || { rm -f "$work/scenario.json"; return 1; }
}

# The microseconds the scenario waited on counter requests (0 when it printed nothing).
large_waited() {
  [[ -s $work/scenario.json ]] || { echo 0; return; }
  node -e 'console.log(Math.round(JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8")).channel_seconds * 1e6))' "$work/scenario.json"
}

# The SQLite step's changed bytes come from a counting pass on local disk, run once (pass 1)
# before the timed passes, untimed, on a copy of the same file; later runs read what it found.
sqlite_changed_bytes() {
  local fixture=$1 scratch="$root/count-pages"
  if [[ $place == local && $BENCH_PASS == 1 ]]; then
    mkdir "$scratch" && cp "$fixture" "$scratch/" || return
    node "$suite/large/sqlite.mjs" "$scratch" --count-pages > "$work/count.json" || return
    rm -rf "$scratch"
    COUNT_FILE="$work/count.json" node -e '
      const { readFileSync, writeFileSync } = require("node:fs");
      const { commits, changed_bytes } = JSON.parse(readFileSync(process.env.COUNT_FILE, "utf8"));
      writeFileSync(process.argv[1], JSON.stringify({ commits, changed_bytes }));
    ' "$SQLITE_CHANGED_BYTES_FILE" || return
  fi
  BENCH_SQLITE_CHANGED_BYTES=$(COMMITS=$BENCH_SQLITE_COMMITS node -e '
    const { commits, changed_bytes } = JSON.parse(require("node:fs").readFileSync(process.argv[1], "utf8"));
    if (commits !== Number(process.env.COMMITS)) throw new Error(`the counting pass ran ${commits} commits, not ${process.env.COMMITS}`);
    console.log(changed_bytes);
  ' "$SQLITE_CHANGED_BYTES_FILE") || return
  export BENCH_SQLITE_CHANGED_BYTES
}

# large_put FIXTURE DIR FILE: the file arrives through the server's API, not the mount, and is
# waited for until the mount shows it whole. The rewrite steps measure editing a file this mount
# did not just save, the re-read and cold-read steps reading one, and the copy copying one the
# server holds.
large_put() {
  local fixture=$1 dir=$2 file=$3 size deadline=$((EPOCHSECONDS + VISIBLE_LIMIT_SECONDS))
  node "$suite/large/put.mjs" "$BENCH_API_URL" "${dir#"$MOUNT_ROOT"}/$file" "$fixture" || fail "cannot upload $file through the API"
  size=$(stat -c %s "$fixture")
  until [[ $(stat -c %s "$dir/$file" 2> /dev/null) == "$size" ]]; do
    ((EPOCHSECONDS < deadline)) || fail "the mount does not show $dir/$file within $VISIBLE_LIMIT_SECONDS s"
    sleep 1
  done
}

# Waits until the mount's content cache stops growing (two reads of its status a second apart
# agree), at most VISIBLE_LIMIT_SECONDS: a read's ranges are cached off the reader's path, and a
# re-read step starts from a cache that holds what the set-up read.
wait_cache_filled() {
  local deadline=$((EPOCHSECONDS + VISIBLE_LIMIT_SECONDS)) previous="" current
  for (( ; ; )); do
    current=$(sed -n 's/^cache_bytes: \([0-9]*\)\/.*/\1/p' "$STATUS_FILE") || return
    [[ -n $current ]] || { echo "no cache_bytes line in $STATUS_FILE" >&2; return 1; }
    [[ $current != "$previous" ]] || return 0
    ((EPOCHSECONDS < deadline)) || { echo "the content cache still grew after $VISIBLE_LIMIT_SECONDS s" >&2; return 1; }
    previous=$current
    sleep 1
  done
}

# large_history_folder DIR: the SQLite history step's folder. On the mount it is made by turning
# history on there (the anchor creates the folder), then waited for until the mount shows it.
large_history_folder() {
  local dir=$1 deadline=$((EPOCHSECONDS + VISIBLE_LIMIT_SECONDS))
  if [[ $place != mount ]]; then
    mkdir "$dir"
    return
  fi
  # shellcheck disable=SC2016  # JavaScript template strings
  node --input-type=module -e '
    const [api, path, windowDays] = process.argv.slice(1);
    const response = await fetch(`${api}/v1/anchors`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ path, history: "on", window_days: Number(windowDays) }),
    });
    if (!response.ok) {
      console.error(`PUT /v1/anchors for ${path} answered ${response.status}: ${await response.text()}`);
      process.exit(1);
    }' "$BENCH_API_URL" "${dir#"$MOUNT_ROOT"}" "$HISTORY_WINDOW_DAYS" || return
  until [[ -d $dir ]]; do
    ((EPOCHSECONDS < deadline)) || { echo "the mount does not show $dir within $VISIBLE_LIMIT_SECONDS s" >&2; return 1; }
    sleep 1
  done
}

# large_run NAME DIR KIND HOW SCRIPT ARGS...: untimed set-up, then settle, so that the set-up's
# saves land first; then the byte counters, then the timed script. HOW is how the file arrives:
#   copy     copied in through the mount (or on local disk) and synced
#   history  the same, into a folder with history on (large_history_folder)
#   api      on the mount uploaded through the server's API (large_put); on local disk copied
#   read     as api, then read once, as an editor does, so the content cache holds it
#   commit   as read, then another writer commits one page (reread.mjs commit) and the set-up
#            waits past the mount's freshness window
large_run() {
  local name=$1 dir=$2 kind=$3 how=$4 fixture file
  shift 4
  if $group_failed; then
    step "$name" "$dir" true
    return
  fi
  fixture=$(large_fixture "$kind") || fail "cannot make the $kind file for '$name'"
  file=$(basename "$fixture")
  [[ $how != history ]] || large_history_folder "$dir" || fail "cannot make the history folder $dir"
  if [[ $how =~ ^(api|read|commit)$ && $place == mount ]]; then
    large_put "$fixture" "$dir" "$file"
  else
    cp "$fixture" "$dir/$file" && sync "$root/$SYNC_MARKER_NAME" || fail "cannot copy $file into $dir"
  fi
  if [[ $how =~ ^(read|commit)$ ]]; then
    cat "$dir/$file" > /dev/null || fail "cannot read $dir/$file"
  fi
  if [[ $how == commit && $place == mount ]]; then
    wait_cache_filled || fail "the content cache did not settle after reading $dir/$file"
    node "$suite/large/reread.mjs" commit "$dir/$file" "$BENCH_API_URL" "${dir#"$MOUNT_ROOT"}/$file" \
      || fail "cannot commit a page to $dir/$file through the API"
    sleep "$PAST_FRESHNESS_SECONDS"
  elif [[ $how == commit ]]; then
    node "$suite/large/reread.mjs" commit "$dir/$file" || fail "cannot commit a page to $dir/$file"
  fi
  if [[ $kind == sqlite && $how == copy ]]; then
    sqlite_changed_bytes "$fixture" || fail "no changed bytes for '$name'"
  fi
  large_manifest_path="$dir/$file"
  [[ $script_copies != true ]] || large_manifest_path="$dir/$file.copy"
  counters_before=""
  if [[ $place == mount ]]; then
    echo '{}' > "$work/empty.json"
    settle "$work/empty.json" "$(micros_now)" > /dev/null || fail "cannot read $BENCH_METRICS_URL"
    request counters
    counters_before=$answer
    [[ $counters_before != failed ]] || fail "the counters request failed"
    node "$suite/metrics.mjs" --object-storage "$BENCH_METRICS_URL" > "$work/object-before.json" \
      || fail "cannot read the object-storage counters from $BENCH_METRICS_URL"
  fi
  rm -f "$work/scenario.json"
  step_finish=large_finish
  step_excluded=large_waited
  step "$name" "$dir" large_cmd "$@"
  # Untimed: the mount then deletes the objects, and the next set-up's settle waits for that.
  rm -f "$dir/$file" "$dir/$file-journal" "$dir/$file.copy"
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

large_step() {
  local name=$1 dir=$2
  script_copies=false
  case $name in
    "append 1 KB to a 1 GiB log") large_run "$name" "$dir" log copy append.mjs "$dir" ;;
    "SQLite single-row commits on a 100 MB database") large_run "$name" "$dir" sqlite copy sqlite.mjs "$dir" ;;
    "256 random 4 KiB writes across 1 GiB") large_run "$name" "$dir" random copy random-writes.mjs "$dir" ;;
    "rewrite a 200 MB CSV, one line changed") large_run "$name" "$dir" csv read rewrite.mjs "$dir" --change ;;
    "rewrite a 200 MB CSV, one line inserted") large_run "$name" "$dir" csv read rewrite.mjs "$dir" --insert ;;
    "a second mount re-reads the 1 GiB file after a small commit") large_run "$name" "$dir" random commit reread.mjs read "$dir" random ;;
    "cp a 1 GiB file")
      script_copies=true
      large_run "$name" "$dir" random api copy.mjs "$dir"
      ;;
    "cold random 4 KiB reads across 1 GiB") large_run "$name" "$dir" random api cold-reads.mjs "$dir" ;;
    "re-read a 6 MiB file after a small commit") large_run "$name" "$dir" small commit reread.mjs read "$dir" small ;;
    "SQLite, 50 commits with history on")
      large_run "$name" "$dir/$HISTORY_FOLDER_NAME" sqlite history sqlite-history.mjs "$dir/$HISTORY_FOLDER_NAME"
      ;;
    *) fail "no command for large step '$name'" ;;
  esac
}

# Untimed set-up of a group's folder.
prepare_group() {
  local dir=$1
  case $group in
    npm) mkdir "$dir" && copy_lockfiles v1 "$dir" ;;
    git) mkdir "$dir" ;;
    grep) cp -r "$FIXTURES/source/notes" "$dir" ;;
    large) mkdir "$dir" ;;
  esac
}

mkdir "$root"
# Untimed, and outside every folder a step removes.
: > "$root/$SYNC_MARKER_NAME"
# BENCH_GROUPS, or every group that is not opt-in.
mapfile -t groups < <(steps_mjs -e '
  const { GROUPS, OPT_IN_GROUPS } = await import(process.env.STEPS_MJS);
  const wanted = process.argv[1] ? process.argv[1].split(",") : GROUPS;
  const unknown = wanted.filter((group) => ![...GROUPS, ...OPT_IN_GROUPS].includes(group));
  if (unknown.length) { console.error(`unknown group: ${unknown.join(", ")}`); process.exit(1); }
  console.log(wanted.join("\n"))
' "${BENCH_GROUPS:-}")
((${#groups[@]} > 0)) || fail "steps.mjs lists no groups"
for group in "${groups[@]}"; do
  mapfile -t names < <(node "$suite/steps.mjs" "$group")
  ((${#names[@]} > 0)) || fail "steps.mjs lists no steps for $group"
  dir="$root/$group"
  prepare_group "$dir" || fail "cannot set up the $group group in $dir"
  group_failed=false
  step_extra=""
  step_finish=""
  step_excluded=""
  for name in "${names[@]}"; do "${group}_step" "$name" "$dir"; done
done
