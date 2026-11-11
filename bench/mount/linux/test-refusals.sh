#!/usr/bin/env bash
# Checks that run.sh refuses a bad configuration or a second run before it starts anything.
# Runs without Docker: a stand-in `docker` on PATH records any call, and none may happen.
# Usage (from anywhere): bench/mount/linux/test-refusals.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
lock_file=/tmp/agent-fs-bench.lock

work=$(mktemp -d)
holder_pid=""
cleanup() {
  [[ -z $holder_pid ]] || kill "$holder_pid" 2> /dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

mkdir "$work/bin"
cat > "$work/bin/docker" << EOF
#!/usr/bin/env bash
echo "docker \$*" >> "$work/docker-calls"
exit 1
EOF
chmod +x "$work/bin/docker"

failures=0

# expect_refusal NAME EXPECTED_MESSAGE [VAR=VALUE...]: run.sh exits non-zero, says why, calls no docker.
expect_refusal() {
  local name=$1 expected=$2 status=0
  shift 2
  rm -f "$work/docker-calls"
  env -u BENCH_S3_BUCKET -u BENCH_S3_PREFIX -u BENCH_S3_REGION -u BENCH_S3_ENDPOINT -u BENCH_PG_PROFILE -u BENCH_GATE \
    -u AWS_ACCESS_KEY_ID \
    -u AWS_SECRET_ACCESS_KEY -u AWS_SESSION_TOKEN PATH="$work/bin:$PATH" "$@" \
    "$here/run.sh" --smoke > "$work/out" 2>&1 || status=$?
  if ((status == 0)); then
    echo "FAIL $name: run.sh exited 0"
    failures=$((failures + 1))
  elif ! grep -qF -- "$expected" "$work/out"; then
    echo "FAIL $name: no message containing '$expected'; output:"
    sed 's/^/  /' "$work/out"
    failures=$((failures + 1))
  elif [[ -e $work/docker-calls ]]; then
    echo "FAIL $name: run.sh called docker:"
    sed 's/^/  /' "$work/docker-calls"
    failures=$((failures + 1))
  else
    echo "ok   $name: $(head -n 1 "$work/out")"
  fi
}

expect_refusal "empty S3 prefix" "BENCH_S3_PREFIX" BENCH_S3_BUCKET=x BENCH_S3_PREFIX= \
  AWS_ACCESS_KEY_ID=id AWS_SECRET_ACCESS_KEY=secret
expect_refusal "root S3 prefix" "BENCH_S3_PREFIX" BENCH_S3_BUCKET=x BENCH_S3_PREFIX=/ \
  AWS_ACCESS_KEY_ID=id AWS_SECRET_ACCESS_KEY=secret
expect_refusal "dot-dot S3 prefix segment" "'..' segment" BENCH_S3_BUCKET=x BENCH_S3_PREFIX=bench/../other \
  AWS_ACCESS_KEY_ID=id AWS_SECRET_ACCESS_KEY=secret
expect_refusal "dot S3 prefix segment" "'..' segment" BENCH_S3_BUCKET=x BENCH_S3_PREFIX=./bench \
  AWS_ACCESS_KEY_ID=id AWS_SECRET_ACCESS_KEY=secret
expect_refusal "S3 prefix without a bucket" "without BENCH_S3_BUCKET" BENCH_S3_PREFIX=bench-test
expect_refusal "unknown Postgres profile" "BENCH_PG_PROFILE" BENCH_PG_PROFILE=other
expect_refusal "BENCH_GATE other than 0 or 1" "BENCH_GATE must be 0 or 1" BENCH_GATE=true
expect_refusal "empty BENCH_GATE" "BENCH_GATE must be 0 or 1" BENCH_GATE=
expect_refusal "real S3 without keys" "AWS_ACCESS_KEY_ID" BENCH_S3_BUCKET=x BENCH_S3_PREFIX=bench-test

# One process holds the lock (the subshell becomes sleep), so killing it releases the lock.
(exec 8> "$lock_file" && flock 8 && exec sleep 600) &
holder_pid=$!
# flock opens the file before it locks it; wait until the lock is really held.
for _ in $(seq 50); do
  if ! flock -n "$lock_file" true; then break; fi
  sleep 0.1
done
expect_refusal "second run while the lock is held" "another bench run"
kill "$holder_pid"
wait "$holder_pid" 2> /dev/null || true
holder_pid=""

if ((failures > 0)); then
  echo "$failures refusal check(s) failed"
  exit 1
fi
echo "all refusal checks passed"
