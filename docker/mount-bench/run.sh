#!/usr/bin/env bash
# The mount benchmark: times npm, git and grep work through the FUSE mount against local disk,
# in a throwaway stack (Postgres, RustFS or a real bucket, the server, one mount, a runner)
# behind one toxiproxy. Nothing is mounted on the host; the stack is always torn down.
# Usage (from anywhere; Linux host with bash, docker and flock): docker/mount-bench/run.sh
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
# AWS's rule for a bucket name; it also keeps the env file to the lines run.sh means to write.
BUCKET_NAME_PATTERN='^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$'
# Straight to the server from the runner: the readiness wait is not part of any step.
READY_URL=http://mindmount:7070/ready
READY_LIMIT_SECONDS=120
READY_BACKOFF_CAP_MS=2000
REQUEST_POLL_SECONDS=1
# Every `up --wait`: a container that keeps running but never turns healthy (a mount that never
# mounts) fails the set-up instead of hanging the run. A remount needs at most the mount's stop
# grace period (30 s) plus its health check's start period (120 s), and must answer within the
# 300 s the suite waits, so the suite reads "failed" rather than timing out itself.
WAIT_TIMEOUT_SECONDS=240

compose_files=(-f "$here/docker-compose.yaml")
run_dir=""
# What write_server_env wrote last: rustfs or real.
server_blobs=""
real_s3_prefix=""
# Set once the server started with the real bucket, so the exit prints how to remove the objects.
real_s3_used=false

fail() { echo "run.sh: $*" >&2; exit 1; }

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
  compose logs --no-color --no-log-prefix mindmount > "$run_dir/server.log" 2>&1 || true
  compose logs --no-color --no-log-prefix mount > "$run_dir/mount.log" 2>&1 || true
  compose down -v --remove-orphans || true
  "$repo/docker/mount/cleanup-share.sh" "$share_dir" {LOCK_FD}>&- || true
  # The runner writes as uid 1000 or root, whatever the caller's user is.
  docker run --rm -v "$run_dir:/out" --entrypoint chown "$RUNNER_IMAGE" -R "$(id -u):$(id -g)" /out \
    {LOCK_FD}>&- || true
  if $real_s3_used; then
    echo "The run's objects stay in the bucket. Remove them with:"
    echo "  aws s3 rm --recursive s3://$BENCH_S3_BUCKET/$real_s3_prefix/"
  fi
  echo "run folder: $run_dir"
  exit "$status"
}

valid_bucket_name() { [[ $1 =~ $BUCKET_NAME_PATTERN ]]; }

# The server's blob settings: `rustfs` (the S3 container) or `real` (BENCH_S3_BUCKET under a
# fresh prefix). Never a caller's credentials: for real S3, real-s3.yaml passes them by name.
# An endpoint line only when there is an endpoint: an empty one fails the server's URL parse.
write_server_env() {
  compose_files=(-f "$here/docker-compose.yaml")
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
  compose stop mindmount mount
  compose rm --stop --force --volumes postgres
  compose up -d --no-deps --wait --wait-timeout "$WAIT_TIMEOUT_SECONDS" postgres
  compose run --rm -T migrate
  psql_owner -c "CREATE ROLE mindmount_server LOGIN PASSWORD 'bench' IN ROLE mindmount_app"
  [[ $server_blobs != real ]] || real_s3_used=true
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

# A fresh mount container: empty kernel caches and content cache.
recreate_mount() {
  compose up -d --force-recreate --no-deps --no-build --wait --wait-timeout "$WAIT_TIMEOUT_SECONDS" mount
}

# Empties the host's page cache, the only privileged action of a run. Prints ok or failed and
# never fails the run: the local cold grep is then reported as run warm.
drop_page_cache() {
  if docker run --rm --privileged --entrypoint sh "$RUNNER_IMAGE" -c 'sync; echo 3 > /proc/sys/vm/drop_caches' \
    {LOCK_FD}>&- >&2; then
    echo ok
  else
    echo failed
  fi
}

# The request channel: while PID runs, answers the suite's `remount` and `drop-caches` requests.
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
    remount) answer=ok; recreate_mount || answer=failed ;;
    drop-caches) answer=$(drop_page_cache) ;;
    *) echo "run.sh: unknown request '$request'" >&2; answer=failed ;;
  esac
  # Renamed into place, so the suite never reads a half-written answer.
  # shellcheck disable=SC2016  # expanded by the runner's shell
  runner_root sh -c 'echo "$1" > /out/request.done.tmp && mv /out/request.done.tmp /out/request.done' \
    sh "$answer"
}
