#!/usr/bin/env bash
# The mount bench's Linux driver: builds and starts a throwaway stack (Postgres with a profile,
# s3mock or a real bucket, the server, one FUSE mount, a runner), runs the suite in the runner,
# prints the report and always tears the stack down. Nothing is mounted on the host.
# Usage (from anywhere; Linux host with bash, docker, flock and pkill): bench/mount/linux/run.sh [--smoke]
#
# --smoke                 the small fixtures; also checks that every expected step ran.
# BENCH_PG_PROFILE        production (default) or default.
# BENCH_GATE              1: exit non-zero unless this is a G1 run that passes every gate and
#                         fails or skips no step (report.mjs); 0 or unset: report only.
# BENCH_SCENARIOS, BENCH_NPM_BIN_LINKS, BENCH_KNOWLEDGE_FILES, BENCH_GIT_URL, BENCH_GIT_REF,
#   BENCH_GIT_REF2        passed to the suite and fixtures (see suite/run-suite.sh).
# BENCH_NPM_CACHE_DIR     an absolute host folder for the npm cache, kept between runs.
# Real S3: BENCH_S3_BUCKET (switches it on), BENCH_S3_REGION (us-east-1), BENCH_S3_ENDPOINT
#   (optional, path-style), BENCH_S3_PREFIX (bench-<random>), BENCH_RUNNER_LOCATION (where this
#   machine sits, for the header); AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_SESSION_TOKEN
#   from the caller's environment only.
# Output: target/bench/<UTC timestamp>/ (steps.jsonl, header.json, report.md, server.log,
# mount.log). The exit code is the report's.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
bench="$(cd "$here/.." && pwd)"
export AGENT_FS_SHARE_DIR="${AGENT_FS_SHARE_DIR:-/var/lib/docker/agent-fs-share}"

PROJECT=agent-fs-bench
# Machine-wide, not per checkout: the compose project and the share folder are machine-wide too.
LOCK_FILE=/tmp/agent-fs-bench.lock
S3MOCK_BUCKET=agent-fs
S3MOCK_PREFIX=bench
DEFAULT_REGION=us-east-1
# The server's rule for blobs.prefix: '/'-separated segments of [A-Za-z0-9._-].
PREFIX_PATTERN='^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$'
RANDOM_PREFIX_BYTES=4
SERVER_SUBTREE_LIMIT=1000000
# As docker-compose.yaml runs the server; recorded in the header (the owner keeps these for now).
DATABASE_ROLE="postgres (table owner; row-level security bypassed)"
AUTH_MODE=none
REMOUNT_POLL_SECONDS=1
# Inside the runner.
METRICS_URL=http://agent-fs:9464/metrics
SUITE=/bench/suite
RUNNER_UID=1000
RUNNER_HOME=/home/node
# Passed by name from this environment to the runner when set: the suite's and fixtures' inputs
# and, for the header, every BENCH_* setting of the run.
FORWARDED_VARS=(BENCH_SMOKE BENCH_SCENARIOS BENCH_NPM_BIN_LINKS BENCH_KNOWLEDGE_FILES BENCH_GIT_URL
  BENCH_GIT_REF BENCH_GIT_REF2 BENCH_STEP_LIMIT_SECONDS BENCH_GATE BENCH_PG_PROFILE BENCH_NPM_CACHE_DIR
  BENCH_S3_BUCKET BENCH_S3_REGION BENCH_S3_ENDPOINT BENCH_S3_PREFIX BENCH_RUNNER_LOCATION)

fail() { echo "run.sh: $*" >&2; exit 1; }
usage() { echo "usage: bench/mount/linux/run.sh [--smoke]" >&2; exit 2; }

# --- arguments and settings: all checked before the lock and before any docker command ---------

smoke=false
case $# in
  0) ;;
  1) [[ $1 == --smoke ]] || usage; smoke=true ;;
  *) usage ;;
esac
if $smoke; then export BENCH_SMOKE=1; fi

export BENCH_PG_PROFILE="${BENCH_PG_PROFILE:-production}"
case $BENCH_PG_PROFILE in
  production) pg_profile_file="$bench/postgres.production.conf" ;;
  default) pg_profile_file="$here/postgres.default.conf" ;;
  *) fail "BENCH_PG_PROFILE must be production or default, not '$BENCH_PG_PROFILE'" ;;
esac

if [[ -n ${BENCH_GATE+set} && $BENCH_GATE != 0 && $BENCH_GATE != 1 ]]; then
  fail "BENCH_GATE must be 0 or 1 (or unset), not '$BENCH_GATE'"
fi

if [[ -n ${BENCH_NPM_CACHE_DIR:-} && $BENCH_NPM_CACHE_DIR != /* ]]; then
  fail "BENCH_NPM_CACHE_DIR must be an absolute path: $BENCH_NPM_CACHE_DIR"
fi

real_s3=false
[[ -z ${BENCH_S3_BUCKET:-} ]] || real_s3=true
if ! $real_s3; then
  for name in BENCH_S3_PREFIX BENCH_S3_REGION BENCH_S3_ENDPOINT; do
    [[ -z ${!name+set} ]] || fail "$name is set without BENCH_S3_BUCKET; set the bucket for real S3 or unset it"
  done
fi
if $real_s3; then
  if [[ -z ${BENCH_S3_PREFIX+set} ]]; then
    BENCH_S3_PREFIX="bench-$(od -An -N"$RANDOM_PREFIX_BYTES" -tx1 /dev/urandom | tr -d ' \n')"
  fi
  export BENCH_S3_PREFIX BENCH_S3_REGION="${BENCH_S3_REGION:-$DEFAULT_REGION}"
  [[ -n $BENCH_S3_PREFIX && $BENCH_S3_PREFIX != / ]] \
    || fail "BENCH_S3_PREFIX must not be empty or '/': a run must never touch other data in the bucket"
  [[ $BENCH_S3_PREFIX =~ $PREFIX_PATTERN ]] \
    || fail "BENCH_S3_PREFIX '$BENCH_S3_PREFIX' must be '/'-separated segments of [A-Za-z0-9._-]"
  IFS=/ read -r -a prefix_segments <<< "$BENCH_S3_PREFIX"
  for segment in "${prefix_segments[@]}"; do
    [[ $segment != . && $segment != .. ]] || fail "BENCH_S3_PREFIX '$BENCH_S3_PREFIX' must not have a '.' or '..' segment"
  done
  [[ -n ${AWS_ACCESS_KEY_ID:-} && -n ${AWS_SECRET_ACCESS_KEY:-} ]] \
    || fail "real S3 needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the environment"
  export AWS_REGION="$BENCH_S3_REGION"
else
  # s3mock accepts any key; fixed ones keep a caller's real credentials out of the stack.
  export AWS_ACCESS_KEY_ID=dev AWS_SECRET_ACCESS_KEY=dev AWS_REGION="$DEFAULT_REGION"
  unset AWS_SESSION_TOKEN
fi

# --- one run per machine ---------------------------------------------------------------------

# In the sticky /tmp, another user's lock file cannot be opened for writing (fs.protected_regular).
{ exec {lock_fd}> "$LOCK_FILE"; } 2> /dev/null \
  || fail "cannot open the lock file $LOCK_FILE (another user's file?); remove it when no bench run is using it"
flock -n "$lock_fd" || fail "another bench run holds $LOCK_FILE"

run_dir="$repo/target/bench/$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$run_dir"
export BENCH_RUN_DIR="$run_dir" BENCH_PG_PROFILE_FILE="$pg_profile_file"
export BENCH_SERVER_ENV_FILE="$run_dir/server.env"

compose_args=(-p "$PROJECT" -f "$here/docker-compose.yaml")
$real_s3 || compose_args+=(--profile s3mock)
# Docker commands never inherit the lock, so a straggler cannot hold it after this script exits.
compose() { docker compose "${compose_args[@]}" "$@" {lock_fd}>&-; }
# A command in the background, so an INT or TERM is handled at once instead of after it ends.
# Its process is killed on exit, and it never holds the lock either.
background_pid=""
interruptible() {
  "$@" {lock_fd}>&- &
  background_pid=$!
  local status=0
  wait "$background_pid" || status=$?
  background_pid=""
  return "$status"
}

forward_args=()
for name in "${FORWARDED_VARS[@]}"; do
  [[ -z ${!name+set} ]] || forward_args+=(-e "$name=${!name}")
done
runner_root() { compose exec -T "${forward_args[@]}" runner "$@"; }
runner_user() { compose exec -T -u "$RUNNER_UID:$RUNNER_UID" -e HOME="$RUNNER_HOME" "${forward_args[@]}" runner "$@"; }

# shellcheck disable=SC2317  # run by the EXIT trap
cleanup() {
  local status=$?
  trap '' INT TERM
  echo "== tearing down"
  if [[ -n $background_pid ]]; then
    # Its docker child first: killing the subshell alone would leave a build running.
    pkill -TERM -P "$background_pid" 2> /dev/null || true
    kill "$background_pid" 2> /dev/null || true
  fi
  runner_root chown -R "$(id -u):$(id -g)" /out > /dev/null 2>&1 || true
  if [[ -n ${BENCH_NPM_CACHE_DIR:-} ]]; then
    runner_root chown -R "$(id -u):$(id -g)" /fixtures/npm-cache > /dev/null 2>&1 || true
  fi
  compose logs --no-color --no-log-prefix agent-fs > "$run_dir/server.log" 2>&1 || true
  compose logs --no-color --no-log-prefix mount > "$run_dir/mount.log" 2>&1 || true
  compose down -v --remove-orphans || true
  "$repo/docker/mount/cleanup-share.sh" "$AGENT_FS_SHARE_DIR/bench" || true
  if $real_s3; then
    local endpoint_arg=""
    [[ -z ${BENCH_S3_ENDPOINT:-} ]] || endpoint_arg=" --endpoint-url $BENCH_S3_ENDPOINT"
    echo "The run's objects stay in the bucket. Remove them with:"
    echo "  aws s3 rm --recursive$endpoint_arg s3://$BENCH_S3_BUCKET/$BENCH_S3_PREFIX/"
  fi
  echo "run folder: $run_dir"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- the stack -------------------------------------------------------------------------------

{
  echo "AGENT_FS_BLOBS__BACKEND=s3"
  if $real_s3; then
    echo "AGENT_FS_BLOBS__BUCKET=$BENCH_S3_BUCKET"
    echo "AGENT_FS_BLOBS__REGION=$BENCH_S3_REGION"
    echo "AGENT_FS_BLOBS__PREFIX=$BENCH_S3_PREFIX"
    if [[ -n ${BENCH_S3_ENDPOINT:-} ]]; then
      echo "AGENT_FS_BLOBS__ENDPOINT=$BENCH_S3_ENDPOINT"
      echo "AGENT_FS_BLOBS__FORCE_PATH_STYLE=true"
    fi
  else
    echo "AGENT_FS_BLOBS__BUCKET=$S3MOCK_BUCKET"
    echo "AGENT_FS_BLOBS__REGION=$DEFAULT_REGION"
    echo "AGENT_FS_BLOBS__PREFIX=$S3MOCK_PREFIX"
    echo "AGENT_FS_BLOBS__ENDPOINT=http://s3:9090"
    echo "AGENT_FS_BLOBS__FORCE_PATH_STYLE=true"
  fi
} > "$BENCH_SERVER_ENV_FILE"

echo "== build"
# The server and mount images share one Rust build: the mount image builds it, and the server
# image then reuses its cached layer.
interruptible compose build mount runner
interruptible compose build migrate
echo "== up"
interruptible compose up -d --no-build --wait

# The suite runs as uid 1000, the owner the mount shows; npm writes to its cache even offline.
runner_root chown "$RUNNER_UID:$RUNNER_UID" /fixtures /local /out
runner_root chown -R "$RUNNER_UID:$RUNNER_UID" /fixtures/npm-cache
echo "== fixtures"
interruptible runner_user /bench/fixtures/prepare.sh /fixtures
runner_user mkdir /share/fs/bench /local/bench

# --- the header ------------------------------------------------------------------------------

json_string() {
  local text=${1//\\/\\\\}
  printf '"%s"' "${text//\"/\\\"}"
}

# The changed settings of the production profile as Postgres reports them, under either profile.
pg_settings() {
  local key separator="" value
  printf '{'
  while read -r key; do
    # Its own stdin, or exec would swallow the rest of the key list.
    value=$(compose exec -T postgres psql -U postgres -d agent_fs -Atc "SHOW $key" < /dev/null)
    printf '%s%s:%s' "$separator" "$(json_string "$key")" "$(json_string "$value")"
    separator=","
  done < <(sed -n 's/^\([a-z_]*\)[[:space:]]*=.*/\1/p' "$bench/postgres.production.conf")
  printf '}'
}

s3_header() {
  if ! $real_s3; then
    printf '{"mode":"s3mock"}'
    return
  fi
  printf '{"mode":"real","bucket":%s,"region":%s,"prefix":%s,"endpoint":%s,"runner_location":%s}' \
    "$(json_string "$BENCH_S3_BUCKET")" "$(json_string "$BENCH_S3_REGION")" \
    "$(json_string "$BENCH_S3_PREFIX")" "$(json_string "${BENCH_S3_ENDPOINT:-}")" \
    "$(json_string "${BENCH_RUNNER_LOCATION:-}")"
}

# The values go in as written: mount.toml keeps to numbers and lists of plain strings, which
# are JSON too, and header.mjs fails the run on anything that is not.
mount_overrides() {
  local setting separator="" json="{"
  while read -r setting; do
    json+="$separator$(json_string "${setting%% =*}"):${setting#*= }"
    separator=","
  done < <(grep -v -e '^#' -e '^[[:space:]]*$' "$here/mount.toml")
  printf '%s,"note":"limits lifted for the measurement"}' "$json"
}

fixtures_header() {
  local npm_set=full git_source="${BENCH_GIT_URL:-the pinned repository of fixtures/git/fetch.sh}" git_facts
  if $smoke; then npm_set=smoke git_source="generated (fixtures/git/fetch.sh --smoke)"; fi
  # As the fixtures' owner: git refuses a repository another user owns.
  # shellcheck disable=SC2016  # expanded by the runner's shell
  git_facts=$(runner_user bash -c 'source /fixtures/git/refs.env
    repo=/fixtures/git/repo.git
    echo "$BENCH_GIT_REF" "$BENCH_GIT_REF2" \
      "$(git -C "$repo" ls-tree -r --name-only "$BENCH_GIT_REF" | wc -l)" \
      "$(git -C "$repo" count-objects -v | sed -n "s/^in-pack: //p")"')
  local git_ref git_ref2 git_files git_objects
  read -r git_ref git_ref2 git_files git_objects <<< "$git_facts"
  [[ $git_files =~ ^[0-9]+$ && $git_objects =~ ^[0-9]+$ ]] \
    || fail "cannot count the git fixture's files and objects (got '$git_facts')"
  printf '{"npm":%s,"git":{"source":%s,"ref":%s,"ref2":%s,"tracked_files":%d,"objects":%d}}' \
    "$(json_string "$npm_set")" "$(json_string "$git_source")" "$(json_string "$git_ref")" \
    "$(json_string "$git_ref2")" "$git_files" "$git_objects"
}

npm_flags_header() {
  local flags='"--offline","--no-audit","--no-fund","--ignore-scripts","--loglevel=error"'
  [[ ${BENCH_NPM_BIN_LINKS:-0} == 1 ]] || flags+=',"--no-bin-links"'
  printf '[%s]' "$flags"
}

echo "== header"
# Plain assignments, so a failing collector stops the run (set -e ignores one inside an argument).
commit=$(git -C "$repo" rev-parse HEAD)
instance_type=$(cat /sys/devices/virtual/dmi/id/product_name 2> /dev/null || true)
cpu_model=$(lscpu 2> /dev/null | sed -n 's/^Model name:[[:space:]]*//p' | head -n 1)
# shellcheck source=/dev/null
os_name=$(. /etc/os-release && echo "${PRETTY_NAME:-}")
pg_settings_json=$(pg_settings)
s3_json=$(s3_header)
mount_overrides_json=$(mount_overrides)
fixtures_json=$(fixtures_header)
npm_flags_json=$(npm_flags_header)
runner_root env \
  HEADER_COMMIT="$commit" \
  HEADER_INSTANCE_TYPE="$instance_type" \
  HEADER_CPU_MODEL="$cpu_model" \
  HEADER_OS="$os_name" \
  HEADER_MOUNT_BACKEND=fuse \
  HEADER_PG_PROFILE="$BENCH_PG_PROFILE" \
  HEADER_PG_SETTINGS="$pg_settings_json" \
  HEADER_DATABASE_ROLE="$DATABASE_ROLE" \
  HEADER_AUTH_MODE="$AUTH_MODE" \
  HEADER_S3="$s3_json" \
  HEADER_SERVER_OVERRIDES="{\"AGENT_FS_LIMITS__MAX_SUBTREE_NODES\":\"$SERVER_SUBTREE_LIMIT\"}" \
  HEADER_MOUNT_OVERRIDES="$mount_overrides_json" \
  HEADER_FIXTURES="$fixtures_json" \
  HEADER_NPM_FLAGS="$npm_flags_json" \
  sh -c "node $SUITE/header.mjs > /out/header.json"

# --- the suite, serving its remount requests ---------------------------------------------------

# The suite holds nothing under the mount while it waits here, so the mount can stop cleanly.
serve_remount() {
  echo "== remount"
  runner_root rm -f /out/remount.request
  compose stop mount
  compose up -d --no-build --no-deps --wait mount
  runner_root touch /out/remount.done
}

echo "== suite"
runner_user env \
  BENCH_MOUNT_DIR=/share/fs/bench \
  BENCH_LOCAL_DIR=/local/bench \
  BENCH_METRICS_URL="$METRICS_URL" \
  BENCH_FIXTURES_DIR=/fixtures \
  BENCH_LOG=/out/steps.jsonl \
  BENCH_REMOUNT_CMD=/bench/linux/remount-request.sh \
  bash "$SUITE/run-suite.sh" {lock_fd}>&- &
suite_pid=$!
background_pid=$suite_pid
while kill -0 "$suite_pid" 2> /dev/null; do
  if [[ -e $run_dir/remount.request ]]; then serve_remount; fi
  sleep "$REMOUNT_POLL_SECONDS"
done
suite_status=0
wait "$suite_pid" || suite_status=$?
background_pid=""
((suite_status == 0)) || fail "run-suite.sh stopped with a set-up error (exit $suite_status)"

echo "== report"
report_status=0
runner_root sh -c "node $SUITE/report.mjs /out/header.json /out/steps.jsonl > /out/report.md
  status=\$?; cat /out/report.md; exit \$status" || report_status=$?
if $smoke; then
  echo "== every expected step ran"
  runner_root node "$SUITE/check-complete.mjs" /out/steps.jsonl || report_status=$?
fi
exit "$report_status"
