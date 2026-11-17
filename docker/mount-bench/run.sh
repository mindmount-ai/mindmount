#!/usr/bin/env bash
# The mount benchmark: times npm, git and grep work through the FUSE mount against local disk,
# in a throwaway stack (Postgres, RustFS or a real bucket, the server, one mount, a runner)
# behind one toxiproxy. Nothing is mounted on the host; the stack is always torn down.
# Usage (from anywhere; Linux host with bash, docker and flock):
#   docker/mount-bench/run.sh [--smoke] [--profile NAME] [--group NAME] [--versioned]
#   docker/mount-bench/run.sh compare BEFORE_DIR AFTER_DIR   two run folders, side by side
# --smoke: the small fixtures. --profile NAME: after the local-disk passes, measure only that
# benchmark profile (one of `node suite/steps.mjs --profiles`, or real-s3, which needs BENCH_S3_BUCKET).
# --group NAME: run only that group (one of `node suite/steps.mjs` groups: npm, git, grep, or the
# opt-in large, which a run without --group never includes). With --smoke the large group's sizes
# divide by 64. BENCH_SQLITE_COMMITS: commits of the large group's SQLite step (default 3).
# --versioned: turns history on (30 days) for the tenant, at its root, to time the suite with file history.
# Exit 0 when every expected step ran and succeeded; 1 when a step
# failed, was skipped or is missing (the report is still written), or the set-up failed; 2: usage.
# Output: target/bench/<UTC time>/ (steps.jsonl, header.json, results.json, report.md, the logs).
# BENCH_S3_BUCKET: also run against this real bucket; the caller's AWS_ACCESS_KEY_ID,
# AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN and MINDMOUNT_BLOBS__REGION reach the server by name only.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
export MINDMOUNT_SHARE_DIR="${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}"

PROJECT=mindmount-bench
share_dir="$MINDMOUNT_SHARE_DIR/bench"
# Machine-wide, not per checkout: the compose project and the share folder are machine-wide too.
LOCK_FILE=/tmp/mindmount-bench.lock
# Docker commands close it, so a straggler cannot hold the lock after this script exits.
LOCK_FD=9
NPM_CACHE_VOLUME=mindmount-bench-npm-cache
# Built here only: every `docker run` of it passes --pull never, so a failed build never runs an
# image of that name from a registry (one run is privileged, one runs as root on the run folder).
RUNNER_IMAGE=mindmount-bench/runner
RUNNER_UID=1000
RUNNER_HOME=/home/node
# The RustFS container's bucket, reached through toxiproxy's s3 proxy; its public development
# keys are the ones mount-e2e's compose file already has.
RUSTFS_BUCKET=mindmount
RUSTFS_ENDPOINT=http://toxiproxy:19000
RUSTFS_ACCESS_KEY=mindmountdev
RUSTFS_SECRET_KEY=mindmountdevsecret
RUSTFS_REGION=us-east-1
REAL_S3_PREFIX_BYTES=4
# Checked before anything starts: the value goes into the env file and the printed `aws s3 rm`
# line, where a newline or a space would break or inject. AWS stays the authority on bucket names.
BUCKET_NAME_PATTERN='^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$'
# Straight to the server from the runner: the readiness wait is not part of any step.
READY_URL=http://mindmount:7070/ready
READY_LIMIT_SECONDS=120
READY_BACKOFF_CAP_MS=2000
REQUEST_POLL_SECONDS=1
# The large group: --smoke divides its sizes by this; SQLite's commit count default.
SMOKE_SIZE_DIVISOR=64
DEFAULT_SQLITE_COMMITS=3
# The mount container's network counters, as the suite's `counters` request reads them.
MOUNT_NET_STATS=/sys/class/net/eth0/statistics
# --versioned: the anchor route, open mode (no headers: root), from the runner. History goes on at the
# tenant root, never on the measured folder: an anchor there would create the folder, and the
# suite stops when BENCH_ROOT already exists.
ANCHORS_URL=http://mindmount:7070/v1/anchors
HISTORY_WINDOW_DAYS=30
LOCAL_PASSES=3
# What the steps read in the runner, read once before each place's suite (warm_fixtures); /tmp
# holds node's compile cache, which npm turns on.
WARM_PATHS=(/fixtures /npm-cache /tmp /usr/local/bin/node /usr/local/lib/node_modules/npm /usr/bin/git /usr/lib/git-core)
SUITE=/bench/suite
# Inside the stack: the server's metrics port (its own reads are not counted) and toxiproxy's admin API.
METRICS_URL=http://mindmount:9464/metrics
# The server's API straight from the runner, for set-up that must not go through the mount.
API_URL=http://mindmount:7070
TOXICS_URL=http://toxiproxy:8474
# As docker-compose.yaml and reset_database run the server; recorded in the header.
DATABASE_ROLE="mindmount_server (LOGIN, IN ROLE mindmount_app: row-level security applies)"
# The server's default, which the compose file keeps.
BACKGROUND_JOBS=on
INSTANCE_TYPE_FILE=/sys/devices/virtual/dmi/id/product_name
# Every `up --wait`: a container that keeps running but never turns healthy (a mount that never
# mounts) fails the set-up instead of hanging the run. A remount needs at most the mount's stop
# grace period (30 s) plus its health check's start period (120 s), and must answer within the
# 300 s the suite waits, so the suite reads "failed" rather than timing out itself.
WAIT_TIMEOUT_SECONDS=240
# After the large group (storage_report): the delete worker's job is tried every 30 s and runs
# 60 s after its last finish, so the drain of the queue it is timed on may wait about 90 s for
# its turn; past this limit the drain is reported as timed out. The queue is read every
# RELEASE_POLL_SECONDS; a pass that claims and settles between two reads has no measured start.
RELEASE_LIMIT_SECONDS=180
RELEASE_POLL_SECONDS=0.1
# The worker's claim lease (DELETE_CLAIM_LEASE in store/object_queue.rs): a claimed row is due
# again this long after its claim, which dates the claim.
DELETE_CLAIM_LEASE_SECONDS=300

compose_files=(-f "$here/docker-compose.yaml")
run_dir=""
# What write_server_env wrote last: rustfs or real.
server_blobs=""
real_s3_prefix=""
started_utc=""
smoke=false
versioned=false
# The groups the suite runs (comma-separated, empty: the default groups), and the SQLite commits.
run_groups=""
sqlite_commits=$DEFAULT_SQLITE_COMMITS
suite_env=()
# Where RustFS keeps its objects: memory (tmpfs), or a disk volume for the large group.
s3_storage="memory (tmpfs)"
# The profiles this run measures, comma-separated; set by main, recorded in the header.
measured_profiles=""
# The benchmark profile being measured, empty before the first; names the saved logs.
current_profile=""
# What the current server and mount containers were started for, empty once their logs are saved.
server_started_for=""
mount_started_for=""
# Set once the server started with the real bucket, so the exit prints how to remove the objects.
real_s3_used=false
# Set when a `chunks check` after the large group did not exit 0: the run then exits 1.
chunks_check_failed=false

fail() { echo "run.sh: $*" >&2; exit 1; }
usage() {
  echo "usage: docker/mount-bench/run.sh [--smoke] [--profile NAME] [--group NAME] [--versioned] | compare BEFORE_DIR AFTER_DIR" >&2
  exit 2
}

# The benchmark profiles steps.mjs lists, one per line. Read with sed, not node: the runner image
# may not exist yet when the arguments are checked.
profile_names() { sed -n 's/^export const PROFILES_IN_ORDER = \[\(.*\)\];$/\1/p' "$here/suite/steps.mjs" | tr -d '" ' | tr ',' '\n'; }

# The names in steps.mjs's list VARIABLE (GROUPS, or OPT_IN_GROUPS), one per line.
steps_list() { sed -n "s/^export const $1 = \\[\\(.*\\)\\];\$/\\1/p" "$here/suite/steps.mjs" | tr -d '" ' | tr ',' '\n'; }

compose() { docker compose -p "$PROJECT" "${compose_files[@]}" "$@" {LOCK_FD}>&-; }
runner() { compose exec -T -u "$RUNNER_UID:$RUNNER_UID" -e HOME="$RUNNER_HOME" runner "$@"; }
runner_root() { compose exec -T runner "$@"; }
psql_owner() { compose exec -T postgres psql -v ON_ERROR_STOP=1 -U postgres -d mindmount "$@"; }

# One run per machine. Taken before any docker command.
take_lock() {
  # In the sticky /tmp, another user's lock file cannot be opened for writing (fs.protected_regular).
  { eval "exec $LOCK_FD>\"\$LOCK_FILE\""; } 2> /dev/null \
    || fail "cannot open the lock file $LOCK_FILE (another user's file?); remove it when no benchmark run is using it"
  flock -n "$LOCK_FD" || fail "another benchmark run holds $LOCK_FILE"
}

# The run folder, the env files compose needs, and the traps that always tear the stack down.
begin_run() {
  run_dir="$repo/target/bench/$(date -u +%Y%m%dT%H%M%SZ)"
  mkdir -p "$run_dir"
  export BENCH_RUN_DIR="$run_dir" BENCH_SERVER_ENV_FILE="$run_dir/server.env"
  # Compose reads the env file for every command, `down` included; write_server_env fills it.
  : > "$BENCH_SERVER_ENV_FILE"
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
}

# shellcheck disable=SC2317  # run by the EXIT trap
cleanup() {
  local status=$?
  trap '' INT TERM
  echo "== tearing down"
  save_server_logs
  save_mount_logs
  # A run stopped by a set-up failure still reports the steps it measured; the ones it did not
  # reach show as missing. The header reads the live stack, so this comes before `down`. Best
  # effort, in a subshell: a failing collector must not end the trap early. Never exit 0 here.
  if [[ -e $run_dir/steps.jsonl && ! -e $run_dir/results.json ]]; then
    echo "== report of the steps measured so far"
    (write_header "$smoke") || true
    runner node "$SUITE/report.mjs" build /out/header.json /out/steps.jsonl /out || true
    ((status != 0)) || status=1
  fi
  compose down -v --remove-orphans || true
  "$repo/docker/mount/cleanup-share.sh" "$share_dir" {LOCK_FD}>&- || true
  # The runner writes as uid 1000 or root, whatever the caller's user is.
  docker run --rm --pull never -v "$run_dir:/out" --entrypoint chown "$RUNNER_IMAGE" -R "$(id -u):$(id -g)" /out \
    {LOCK_FD}>&- || true
  if $real_s3_used; then
    echo "The run's objects stay in the bucket. Remove them with:"
    echo "  aws s3 rm --recursive s3://$BENCH_S3_BUCKET/$real_s3_prefix/"
  fi
  echo "run folder: $run_dir"
  exit "$status"
}

# save_logs SERVICE FILE STARTED_FOR: appends the container's log to FILE in the run folder under
# a line naming what it ran for. Compose keeps only the current container's log, and the server
# is replaced per profile and the mount per profile and per cold grep, so each is saved before
# it is replaced and at the end. Nothing to save when STARTED_FOR is empty.
save_logs() {
  local service=$1 file=$2 started_for=$3
  [[ -n $started_for ]] || return 0
  {
    echo "== $service container: $started_for"
    compose logs --no-color --no-log-prefix "$service" 2>&1
  } >> "$run_dir/$file" || true
}
save_server_logs() { save_logs mindmount server.log "$server_started_for"; server_started_for=""; }
save_mount_logs() { save_logs mount mount.log "$mount_started_for"; mount_started_for=""; }

valid_bucket_name() { [[ $1 =~ $BUCKET_NAME_PATTERN ]]; }

# The server's blob settings: `rustfs` (the S3 container) or `real` (BENCH_S3_BUCKET under a
# fresh prefix). Never a caller's credentials: for real S3, real-s3.yaml passes them by name.
# An endpoint line only when there is an endpoint: an empty one fails the server's URL parse.
write_server_env() {
  compose_files=(-f "$here/docker-compose.yaml")
  [[ $s3_storage == memory* ]] || compose_files+=(-f "$here/large-data.yaml")
  case ${1:-} in
    rustfs)
      cat > "$BENCH_SERVER_ENV_FILE" << EOF
MINDMOUNT_BLOBS__BACKEND=s3
MINDMOUNT_BLOBS__BUCKET=$RUSTFS_BUCKET
MINDMOUNT_BLOBS__ENDPOINT=$RUSTFS_ENDPOINT
MINDMOUNT_BLOBS__FORCE_PATH_STYLE=true
AWS_ACCESS_KEY_ID=$RUSTFS_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=$RUSTFS_SECRET_KEY
AWS_REGION=$RUSTFS_REGION
EOF
      ;;
    real)
      valid_bucket_name "${BENCH_S3_BUCKET:-}" || fail "BENCH_S3_BUCKET '${BENCH_S3_BUCKET:-}' is not a valid bucket name"
      real_s3_prefix="bench-$(od -An -N"$REAL_S3_PREFIX_BYTES" -tx1 /dev/urandom | tr -d ' \n')"
      cat > "$BENCH_SERVER_ENV_FILE" << EOF
MINDMOUNT_BLOBS__BACKEND=s3
MINDMOUNT_BLOBS__BUCKET=$BENCH_S3_BUCKET
MINDMOUNT_BLOBS__PREFIX=$real_s3_prefix
EOF
      compose_files+=(-f "$here/real-s3.yaml")
      ;;
    *) fail "write_server_env takes rustfs or real, not '${1:-}'" ;;
  esac
  server_blobs=$1
}

# The server and mount images share one Rust build: the mount image builds it, and the server
# image then reuses its cached layer.
build_images() {
  compose build mount runner
  compose build mindmount
}

# Everything but the server and the mount, which reset_database and recreate_mount start.
start_stack() {
  docker volume create "$NPM_CACHE_VOLUME" > /dev/null {LOCK_FD}>&-
  compose up -d --no-build --wait --wait-timeout "$WAIT_TIMEOUT_SECONDS" postgres s3 toxiproxy runner
}

# A new Postgres with a new data volume, migrated, the server's login role, and the server
# restarted on it: no rows, snapshots or dead rows of a profile before. The role is created
# without IF NOT EXISTS, so a database that was not reset fails here.
reset_database() {
  [[ -n $server_blobs ]] || fail "reset_database needs write_server_env first"
  echo "== fresh database"
  save_server_logs
  compose stop mindmount mount
  compose rm --stop --force --volumes postgres
  compose up -d --no-deps --wait --wait-timeout "$WAIT_TIMEOUT_SECONDS" postgres
  compose run --rm -T migrate
  psql_owner -c "CREATE ROLE mindmount_server LOGIN PASSWORD 'bench' IN ROLE mindmount_app"
  # The GIN pending list is read with pgstatginindex. pgstattuple is not a trusted extension, so
  # the benchmark's own database installs it as the superuser; the server's migrations never do.
  psql_owner -c "CREATE EXTENSION pgstattuple"
  [[ $server_blobs != real ]] || real_s3_used=true
  server_started_for="benchmark profile $current_profile"
  compose up -d --force-recreate --no-deps mindmount
  wait_until_ready
  local nodes
  nodes=$(psql_owner -tAc 'SELECT count(*) FROM nodes')
  [[ $nodes == 0 ]] || fail "the fresh database has $nodes rows in nodes, not 0"
}

# Exponential backoff, capped, with an overall limit.
wait_until_ready() {
  # shellcheck disable=SC2016  # JavaScript template strings
  runner node --input-type=module -e '
    const [url, limitSeconds, capMs] = process.argv.slice(1);
    const deadline = Date.now() + Number(limitSeconds) * 1000;
    let delayMs = 100;
    for (;;) {
      try {
        if ((await fetch(url, { signal: AbortSignal.timeout(Number(capMs)) })).ok) process.exit(0);
      } catch {}
      if (Date.now() + delayMs > deadline) {
        console.error(`the server was not ready within ${limitSeconds} s (${url})`);
        process.exit(1);
      }
      await new Promise((resolve) => setTimeout(resolve, delayMs));
      delayMs = Math.min(delayMs * 2, Number(capMs));
    }' "$READY_URL" "$READY_LIMIT_SECONDS" "$READY_BACKOFF_CAP_MS"
}

# turn_history_on: history on, with the window, for the tenant (its root); the set-up fails on any
# answer but 2xx.
turn_history_on() {
  echo "== history on ($HISTORY_WINDOW_DAYS days) for the tenant"
  # shellcheck disable=SC2016  # JavaScript template strings
  runner node --input-type=module -e '
    const [url, path, windowDays] = process.argv.slice(1);
    const response = await fetch(url, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ path, history: "on", window_days: Number(windowDays) }),
    });
    if (!response.ok) {
      console.error(`PUT ${url} for ${path} answered ${response.status}: ${await response.text()}`);
      process.exit(1);
    }' "$ANCHORS_URL" / "$HISTORY_WINDOW_DAYS" || fail "cannot turn history on for the tenant"
}

# recreate_mount REASON: a fresh mount container, empty kernel caches and content cache.
recreate_mount() {
  save_mount_logs
  mount_started_for="benchmark profile $current_profile, $1"
  compose up -d --force-recreate --no-deps --no-build --wait --wait-timeout "$WAIT_TIMEOUT_SECONDS" mount
}

# Empties the host's page cache, the only privileged action of a run. Prints ok or failed and
# never fails the run: the local cold grep is then reported as run warm.
drop_page_cache() {
  if docker run --rm --pull never --privileged --entrypoint sh "$RUNNER_IMAGE" -c 'sync; echo 3 > /proc/sys/vm/drop_caches' \
    {LOCK_FD}>&- >&2; then
    echo ok
  else
    echo failed
  fi
}

# "<tx> <rx>": the bytes the mount container's eth0 has sent and received, or failed.
mount_counters() {
  local counters
  counters=$(compose exec -T mount cat "$MOUNT_NET_STATS/tx_bytes" "$MOUNT_NET_STATS/rx_bytes" | tr '\n' ' ') || { echo failed; return; }
  echo "${counters% }"
}

# The request channel: while PID runs, answers the suite's `remount`, `drop-caches` and `counters` requests.
# The suite holds nothing open under the mount while it waits, so the mount can stop cleanly.
serve_requests() {
  local pid=$1
  while kill -0 "$pid" 2> /dev/null; do
    [[ ! -e $run_dir/request ]] || serve_request
    sleep "$REQUEST_POLL_SECONDS"
  done
}

serve_request() {
  local request answer
  request=$(tr -d '[:space:]' < "$run_dir/request")
  # Created but not written yet: read it at the next poll.
  [[ -n $request ]] || return 0
  runner_root rm -f /out/request
  echo "== request: $request"
  case $request in
    remount) answer=ok; recreate_mount "for the cold grep" || answer=failed ;;
    drop-caches) answer=$(drop_page_cache) ;;
    counters) answer=$(mount_counters) ;;
    object-deletes) answer=$(psql_owner -tAc 'SELECT count(*) FROM object_deletes') || answer=failed ;;
    *) echo "run.sh: unknown request '$request'" >&2; answer=failed ;;
  esac
  # Renamed into place, so the suite never reads a half-written answer.
  # shellcheck disable=SC2016  # expanded by the runner's shell
  runner_root sh -c 'echo "$1" > /out/request.done.tmp && mv /out/request.done.tmp /out/request.done' \
    sh "$answer"
}

# --- the run ----------------------------------------------------------------------------------

# Each profile's toxics as toxiproxy read them back, a JSON object by profile, for the header.
toxics_json=""

# Untimed: only the cold grep is meant to be cold, and a page-cache drop before an earlier one
# would leave the next place's steps reading from disk what they read: the fixtures, the npm
# cache, node's compile cache, and the runner's node, npm and git. Running npm and git also
# loads their libraries. Warming only helps, so a file that vanishes between find and cat (in
# /tmp) never stops the run.
warm_fixtures() {
  # The large group's files (gigabytes) are not warmed: the steps copy them in themselves.
  runner_root find "${WARM_PATHS[@]}" -type f -not -path '/fixtures/large/*' -exec cat {} + > /dev/null || true
  runner sh -c 'npm --version && git --version' > /dev/null
}

# run_suite VAR=VALUE...: the timed steps of one place, answering the suite's requests meanwhile
# (the local cold grep asks for a page-cache drop, the mount's for a remount).
run_suite() {
  local pid
  warm_fixtures
  runner env "${suite_env[@]}" "$@" "$SUITE/run-suite.sh" &
  pid=$!
  serve_requests "$pid"
  wait "$pid" || fail "run-suite.sh stopped with a set-up error ($*)"
}

# measure_profile PROFILE: a fresh database and server, the profile's toxics, a fresh mount, and
# the suite in /share/fs/PROFILE.
measure_profile() {
  local profile=$1 toxics
  echo "== benchmark profile: $profile"
  current_profile=$profile
  reset_database
  ! $versioned || turn_history_on
  toxics=$(runner node "$SUITE/toxics.mjs" "$TOXICS_URL" "$profile")
  toxics_json+="${toxics_json:+,}\"$profile\":$toxics"
  recreate_mount "from the start"
  run_suite BENCH_PLACE=mount BENCH_PROFILE="$profile" BENCH_ROOT="/share/fs/$profile" BENCH_METRICS_URL="$METRICS_URL" BENCH_API_URL="$API_URL"
  [[ ,$run_groups, != *,large,* ]] || storage_report "$profile"
}

# --- after the large group: Postgres sizes, the check and the delete worker -------------------

# Postgres's view after the group, as one JSON object: pg_relation_size summed over each
# relation's partition tree (a partitioned parent alone is 0) for nodes, versions, their GIN
# indexes and object_deletes; pgstatginindex and the reloptions of every partition of those
# GIN indexes; and the rows of object_deletes.
STORAGE_SQL="
WITH gin AS (
  SELECT c.oid, c.relname::text AS name
  FROM pg_index i
  JOIN pg_class c ON c.oid = i.indexrelid
  JOIN pg_class t ON t.oid = i.indrelid
  JOIN pg_am am ON am.oid = c.relam
  WHERE t.relname IN ('nodes', 'versions') AND am.amname = 'gin' AND c.relkind = 'I'
), relations AS (
  SELECT name::regclass AS rel, name FROM unnest(ARRAY['nodes', 'versions', 'object_deletes']) AS name
  UNION ALL SELECT oid::regclass, name FROM gin
)
SELECT json_build_object(
  'sizes', (SELECT json_object_agg(name, bytes) FROM (
      SELECT name, coalesce((SELECT sum(pg_relation_size(relid)) FROM pg_partition_tree(rel)), 0)::bigint AS bytes
      FROM relations) s),
  'gin_partitions', (SELECT coalesce(json_agg(json_build_object(
          'index', c.relname, 'parent', gin.name, 'pending_pages', g.pending_pages,
          'pending_tuples', g.pending_tuples, 'reloptions', coalesce(array_to_string(c.reloptions, ','), ''))
        ORDER BY c.relname), '[]'::json)
      FROM gin
      CROSS JOIN LATERAL pg_partition_tree(gin.oid) AS tree
      JOIN pg_class c ON c.oid = tree.relid
      CROSS JOIN LATERAL pgstatginindex(tree.relid) AS g
      WHERE tree.isleaf),
  'object_deletes_rows', (SELECT count(*) FROM object_deletes))"

# release_sql: times the delete worker on the queue as the large group left it. Every row is made
# due now, as if its grace had ended; then, every RELEASE_POLL_SECONDS (each read in its own
# transaction), the earliest claim (a claimed row is due again one lease after its claim), the
# job's last finish (job_runs) and the rows still due. Done at once with no rows, else once no
# row is still due and the job finished after the rows were made due (and after the claim, when
# one was seen); the limit stops the wait. Prints one JSON object as a NOTICE.
release_sql() {
  cat << SQL
DO \$\$
DECLARE
  made_due timestamptz;
  deadline timestamptz;
  rows_due bigint;
  first_claim timestamptz;
  claim timestamptz;
  finished timestamptz;
  still_due bigint;
  timed_out boolean := false;
BEGIN
  made_due := clock_timestamp();
  UPDATE object_deletes SET next_attempt_at = made_due;
  GET DIAGNOSTICS rows_due = ROW_COUNT;
  COMMIT;
  deadline := clock_timestamp() + make_interval(secs => $RELEASE_LIMIT_SECONDS);
  LOOP
    SELECT min(next_attempt_at) - make_interval(secs => $DELETE_CLAIM_LEASE_SECONDS) INTO claim
      FROM object_deletes WHERE next_attempt_at > made_due;
    IF claim > made_due AND (first_claim IS NULL OR claim < first_claim) THEN
      first_claim := claim;
    END IF;
    SELECT last_finished_at INTO finished FROM job_runs WHERE job = 'object_deletes';
    SELECT count(*) INTO still_due FROM object_deletes WHERE next_attempt_at <= made_due;
    EXIT WHEN rows_due = 0
      OR (still_due = 0 AND finished > made_due AND (first_claim IS NULL OR finished > first_claim));
    IF clock_timestamp() > deadline THEN
      timed_out := true;
      EXIT;
    END IF;
    COMMIT;
    PERFORM pg_sleep($RELEASE_POLL_SECONDS);
  END LOOP;
  RAISE NOTICE '%', json_build_object(
    'rows_due', rows_due,
    'timed_out', timed_out,
    'poll_seconds', $RELEASE_POLL_SECONDS,
    'claim_seen', first_claim IS NOT NULL,
    'seconds', CASE WHEN NOT timed_out AND first_claim IS NOT NULL
                    THEN extract(epoch FROM finished - first_claim) END,
    'waited_seconds', extract(epoch FROM clock_timestamp() - made_due),
    'rows_left', (SELECT count(*) FROM object_deletes));
END
\$\$;
SQL
}

# chunks_check PROFILE WHEN: `mindmount-server chunks check` in the server container (its
# settings: the database as the server's role, the run's bucket). Its JSON lines go to
# chunks-check-PROFILE-WHEN.jsonl, its stderr beside them, its exit status to .exit. A non-zero
# exit marks the run failed, and the report shows it.
chunks_check() {
  local profile=$1 when=$2 status=0 base
  base="$run_dir/chunks-check-$profile-$when"
  echo "== chunks check ($when)"
  compose exec -T mindmount mindmount-server chunks check > "$base.jsonl" 2> "$base.stderr" || status=$?
  echo "$status" > "$base.exit"
  tail -n 1 "$base.jsonl" || true
  ((status == 0)) || { echo "run.sh: chunks check ($when) exited $status" >&2; chunks_check_failed=true; }
}

# storage_report PROFILE: after the large group, Postgres's sizes, GIN pending lists and delete
# queue (storage-PROFILE.json); the check; the delete worker timed on the queue
# (release-PROFILE.json, and the object-storage counters around it); and the check again once
# the worker deleted what it found unused.
storage_report() {
  local profile=$1 release
  echo "== Postgres sizes and the delete queue after the large group"
  psql_owner -tAc "$STORAGE_SQL" > "$run_dir/storage-$profile.json"
  chunks_check "$profile" before-release
  echo "== the delete worker on the queue, every row made due"
  runner node "$SUITE/metrics.mjs" --object-storage "$METRICS_URL" > "$run_dir/release-$profile-before.json"
  release_sql | psql_owner -q > /dev/null 2> "$run_dir/release-$profile.log" \
    || fail "timing the delete worker failed: $(cat "$run_dir/release-$profile.log")"
  release=$(sed -n 's/^NOTICE:  //p' "$run_dir/release-$profile.log")
  [[ -n $release ]] || fail "the delete worker's timing printed nothing"
  echo "$release" > "$run_dir/release-$profile.json"
  echo "$release"
  runner node "$SUITE/metrics.mjs" --object-storage "$METRICS_URL" > "$run_dir/release-$profile-after.json"
  chunks_check "$profile" after-release
}

# Postgres's settings for each key of postgres-profile.conf, one "setting<TAB>value" line each.
postgres_settings() {
  local key value
  while read -r key; do
    # Its own stdin, or exec would swallow the rest of the key list.
    value=$(psql_owner -tAc "SHOW $key" < /dev/null)
    printf '%s\t%s\n' "$key" "$value"
  done < <(sed -n 's/^\([a-z_]*\)[[:space:]]*=.*/\1/p' "$here/postgres-profile.conf")
}

# /out/header.json, built by report.mjs from the HEADER_* variables. Plain assignments, so a
# failing collector stops the run (set -e ignores one inside an argument).
write_header() {
  local smoke=$1 commit changes dirty=false instance_type cpu_model os_name postgres fixtures mount_config
  local s3_vars=()
  commit=$(git -C "$repo" rev-parse HEAD)
  changes=$(git -C "$repo" status --porcelain)
  [[ -z $changes ]] || dirty=true
  instance_type=$(cat "$INSTANCE_TYPE_FILE" 2> /dev/null || true)
  cpu_model=$(lscpu 2> /dev/null | sed -n 's/^Model name:[[:space:]]*//p' | head -n 1 || true)
  # shellcheck disable=SC1091
  os_name=$(. /etc/os-release && echo "${PRETTY_NAME:-unknown}")
  postgres=$(postgres_settings)
  fixtures=$(runner cat /fixtures/facts.json)
  mount_config=$(grep -v -e '^#' -e '^[[:space:]]*$' "$here/mount.toml")
  if $real_s3_used; then
    # The server's default region when the caller sets none.
    s3_vars=(HEADER_S3_BUCKET="$BENCH_S3_BUCKET" HEADER_S3_REGION="${MINDMOUNT_BLOBS__REGION:-$RUSTFS_REGION}"
      HEADER_S3_PREFIX="$real_s3_prefix")
  fi
  # shellcheck disable=SC2016  # expanded by the runner's shell
  runner env \
    HEADER_COMMIT="$commit" \
    HEADER_DIRTY="$dirty" \
    HEADER_STARTED_UTC="$started_utc" \
    HEADER_SMOKE="$smoke" \
    HEADER_GROUPS="$run_groups" \
    HEADER_SQLITE_COMMITS="$sqlite_commits" \
    HEADER_S3_STORAGE="$s3_storage" \
    HEADER_VERSIONED="$versioned" \
    HEADER_HISTORY_WINDOW_DAYS="$HISTORY_WINDOW_DAYS" \
    HEADER_PROFILES="$measured_profiles" \
    HEADER_INSTANCE_TYPE="${instance_type:-unknown}" \
    HEADER_CPU_MODEL="$cpu_model" \
    HEADER_OS="$os_name" \
    HEADER_POSTGRES="$postgres" \
    HEADER_DATABASE_ROLE="$DATABASE_ROLE" \
    HEADER_JOBS="$BACKGROUND_JOBS" \
    HEADER_TOXICS="{$toxics_json}" \
    HEADER_FIXTURES="$fixtures" \
    HEADER_MOUNT_CONFIG="$mount_config" \
    "${s3_vars[@]}" \
    sh -c 'node "$1/report.mjs" header > /out/header.json' sh "$SUITE"
}

# Prints what two run folders measured, side by side, in a throwaway runner container: the host
# needs no node, and the stack is not involved. Prints to stdout; exits 2 on a missing file.
compare_runs() {
  local before=$1 after=$2 dir
  for dir in "$before" "$after"; do
    [[ -f $dir/results.json ]] || { echo "run.sh: $dir/results.json is missing" >&2; exit 2; }
  done
  before="$(cd "$before" && pwd)"
  after="$(cd "$after" && pwd)"
  docker build -q -f "$here/runner.Dockerfile" -t "$RUNNER_IMAGE" "$here" > /dev/null {LOCK_FD}>&-
  docker run --rm --pull never -v "$here:/bench:ro" -v "$before:/before:ro" -v "$after:/after:ro" \
    "$RUNNER_IMAGE" node /bench/suite/compare.mjs /before/results.json /after/results.json {LOCK_FD}>&-
}

main() {
  local profile pass only_profile="" known
  local prepare_args=() profiles=()
  sqlite_commits=${BENCH_SQLITE_COMMITS:-$DEFAULT_SQLITE_COMMITS}
  case ${1:-} in
    compare)
      (($# == 3)) || usage
      compare_runs "$2" "$3"
      return
      ;;
  esac
  while (($# > 0)); do
    case $1 in
      --smoke) smoke=true; prepare_args=(--smoke); shift ;;
      --versioned) versioned=true; shift ;;
      --group)
        (($# >= 2)) || usage
        run_groups=$2
        shift 2
        ;;
      --profile)
        (($# >= 2)) || usage
        only_profile=$2
        shift 2
        ;;
      *) usage ;;
    esac
  done
  local groups=() opt_in_groups=()
  mapfile -t groups < <(steps_list GROUPS)
  mapfile -t opt_in_groups < <(steps_list OPT_IN_GROUPS)
  ((${#groups[@]} > 0)) || fail "steps.mjs lists no groups"
  if [[ -z $run_groups ]]; then
    run_groups=$(IFS=,; echo "${groups[*]}")
  elif ! printf '%s\n' "${groups[@]}" "${opt_in_groups[@]}" | grep -qxF -- "$run_groups"; then
    echo "run.sh: unknown group '$run_groups'; the groups are:" >&2
    printf '  %s\n' "${groups[@]}" "${opt_in_groups[@]}" >&2
    exit 2
  fi
  if ! [[ $sqlite_commits =~ ^[1-9][0-9]*$ ]]; then
    echo "run.sh: BENCH_SQLITE_COMMITS must be a positive integer, not '$sqlite_commits'" >&2
    exit 2
  fi
  # A full-size large run writes several GiB of objects, more than a small box has free in RAM.
  [[ $run_groups != large ]] || s3_storage="a disk volume"
  local size_divisor=1
  ! $smoke || size_divisor=$SMOKE_SIZE_DIVISOR
  suite_env=(BENCH_GROUPS="$run_groups" BENCH_SQLITE_COMMITS="$sqlite_commits" BENCH_SIZE_DIVISOR="$size_divisor")
  mapfile -t profiles < <(profile_names)
  ((${#profiles[@]} > 0)) || fail "steps.mjs lists no benchmark profiles"
  known=("${profiles[@]}" real-s3)
  if [[ -n $only_profile ]]; then
    if ! printf '%s\n' "${known[@]}" | grep -qxF -- "$only_profile"; then
      echo "run.sh: unknown profile '$only_profile'; the profiles are:" >&2
      printf '  %s\n' "${known[@]}" >&2
      exit 2
    fi
    profiles=("$only_profile")
    if [[ $only_profile == real-s3 && -z ${BENCH_S3_BUCKET:-} ]]; then
      echo "run.sh: --profile real-s3 needs BENCH_S3_BUCKET" >&2
      exit 2
    fi
  elif [[ -n ${BENCH_S3_BUCKET:-} ]]; then
    profiles+=(real-s3)
  fi
  measured_profiles=$(IFS=,; echo "${profiles[*]}")
  if [[ -n ${BENCH_S3_BUCKET:-} ]] && ! valid_bucket_name "$BENCH_S3_BUCKET"; then
    echo "run.sh: BENCH_S3_BUCKET '$BENCH_S3_BUCKET' is not a valid bucket name" >&2
    exit 2
  fi

  take_lock
  started_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  begin_run
  # Before the first compose call: compose reads the server's env file whenever it loads the project.
  write_server_env rustfs
  echo "== build"
  build_images
  echo "== up"
  start_stack
  # The suite runs as uid 1000, the owner the mount shows, whatever the host user is; npm writes
  # to its cache even offline.
  runner_root chown "$RUNNER_UID:$RUNNER_UID" /out /fixtures /local
  runner_root chown -R "$RUNNER_UID:$RUNNER_UID" /npm-cache
  echo "== fixtures"
  runner /bench/fixtures/prepare.sh "${prepare_args[@]}" /fixtures

  for ((pass = 1; pass <= LOCAL_PASSES; pass++)); do
    echo "== local disk, pass $pass"
    run_suite BENCH_PLACE=local BENCH_PASS="$pass" BENCH_ROOT="/local/pass-$pass"
  done
  for profile in "${profiles[@]}"; do
    if [[ $profile == real-s3 ]]; then
      write_server_env real
      echo "== real S3: bucket $BENCH_S3_BUCKET, region ${MINDMOUNT_BLOBS__REGION:-$RUSTFS_REGION}, prefix $real_s3_prefix"
    fi
    measure_profile "$profile"
  done

  echo "== report"
  write_header "$smoke"
  runner node "$SUITE/report.mjs" build /out/header.json /out/steps.jsonl /out
  ! $chunks_check_failed || fail "a chunks check after the large group found something or failed (see the report)"
  if $smoke; then
    # Proves compare runs on real output: a run against itself has no difference and ratios of 1.
    echo "== compare (the smoke run against itself)"
    compare_runs "$run_dir" "$run_dir"
  fi
}

main "$@"
