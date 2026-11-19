#!/usr/bin/env bash
# Smoke test of `mindmount mount --backend nfs` on a hosted Mac (see docs/specs/2026-11-19-macos-mount.md,
# "Testing"). Builds the binaries, starts Postgres and RustFS, runs the server in open mode, mounts
# as the runner user and checks a few workloads. If macOS itself refuses `mount_nfs`, it prints a
# warning and exits 0; every other failure exits 1.
set -euo pipefail

RUSTFS_VERSION=1.0.4
RUSTFS_ZIP="rustfs-macos-aarch64-v${RUSTFS_VERSION}.zip"
RUSTFS_BASE_URL="https://github.com/rustfs/rustfs/releases/download/${RUSTFS_VERSION}"
# Throwaway credentials of a server that lives for this job only (the same as the e2e stack's).
S3_ACCESS_KEY=mindmountdev
S3_SECRET_KEY=mindmountdevsecret
BUCKET=mindmount
POSTGRES_PORT=5433
S3_PORT=9000
SERVER_PORT=7070
WAIT_SECONDS=120
MOUNT_FAILED_MARKER='mount_nfs failed:'

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
WORK=$(mktemp -d)
MNT="$HOME/mnt"
SERVER_URL="http://127.0.0.1:${SERVER_PORT}"
export MINDMOUNT_SERVER="$SERVER_URL"
MINDMOUNT="$ROOT/target/debug/mindmount"
MINDMOUNT_SERVER_BIN="$ROOT/target/debug/mindmount-server"

PIDS=()
PG_BIN=""

now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
elapsed() { perl -e 'printf "%.1f", $ARGV[1] - $ARGV[0]' "$1" "$(now)"; }
step() { echo "==> $*"; }
fail() { echo "::error::$*"; exit 1; }

# Runs a command in the background with a default SIGINT (a non-interactive shell starts
# background jobs with it ignored), logs to $WORK/<name>.log and remembers the pid in LAST_PID.
start() {
  local name=$1
  shift
  perl -e '$SIG{INT} = "DEFAULT"; exec @ARGV or die "exec: $!"' -- "$@" >"$WORK/$name.log" 2>&1 &
  LAST_PID=$!
  PIDS+=("$LAST_PID")
}

# Polls a command until it succeeds or WAIT_SECONDS pass.
wait_for() {
  local what=$1
  shift
  local deadline=$((SECONDS + WAIT_SECONDS))
  until "$@" >/dev/null 2>&1; do
    ((SECONDS < deadline)) || fail "timed out after ${WAIT_SECONDS}s waiting for $what"
    sleep 1
  done
}

cleanup() {
  local status=$?
  set +e
  if ((status != 0)); then
    for log in "$WORK"/*.log; do
      echo "::group::$(basename "$log")"
      cat "$log"
      echo "::endgroup::"
    done
  fi
  mount | grep -F " on $MNT " >/dev/null && umount -f "$MNT" 2>/dev/null
  for pid in "${PIDS[@]:-}"; do
    [[ -n "$pid" ]] && kill "$pid" 2>/dev/null
  done
  [[ -n "$PG_BIN" ]] && "$PG_BIN/pg_ctl" -D "$WORK/pgdata" -m immediate stop >/dev/null 2>&1
  exit "$status"
}
trap cleanup EXIT

step "build"
t0=$(now)
(cd "$ROOT" && cargo build --locked -p mindmount-cli -p mindmount-server)
echo "build: $(elapsed "$t0")s"

step "postgres"
brew install postgresql@17
PG_BIN="$(brew --prefix postgresql@17)/bin"
"$PG_BIN/initdb" -D "$WORK/pgdata" -U postgres -A trust >"$WORK/initdb.log"
"$PG_BIN/pg_ctl" -D "$WORK/pgdata" -o "-p $POSTGRES_PORT -c listen_addresses=127.0.0.1" \
  -l "$WORK/postgres.log" -w start
"$PG_BIN/createdb" -h 127.0.0.1 -p "$POSTGRES_PORT" -U postgres mindmount
DATABASE_URL="postgres://postgres@127.0.0.1:${POSTGRES_PORT}/mindmount"

step "rustfs ${RUSTFS_VERSION}"
mkdir "$WORK/rustfs-download" "$WORK/rustfs-data"
(
  cd "$WORK/rustfs-download"
  curl -fsSL --retry 3 --retry-delay 2 -O "$RUSTFS_BASE_URL/$RUSTFS_ZIP"
  curl -fsSL --retry 3 --retry-delay 2 -O "$RUSTFS_BASE_URL/SHA256SUMS"
  expected=$(grep -E "^[0-9a-f]{64}  ${RUSTFS_ZIP}\$" SHA256SUMS || true)
  [[ -n "$expected" ]] || fail "SHA256SUMS has no line for $RUSTFS_ZIP"
  echo "$expected" | shasum -a 256 -c - || fail "checksum mismatch for $RUSTFS_ZIP"
  unzip -q "$RUSTFS_ZIP"
  found=$(find . -type f -name rustfs -print -quit)
  [[ -n "$found" ]] || fail "$RUSTFS_ZIP holds no rustfs binary"
  chmod +x "$found"
  mv "$found" "$WORK/rustfs-bin"
)
# RustFS serves every folder under its data directory as a bucket.
mkdir "$WORK/rustfs-data/$BUCKET"
RUSTFS_ACCESS_KEY=$S3_ACCESS_KEY RUSTFS_SECRET_KEY=$S3_SECRET_KEY \
  RUSTFS_ADDRESS="127.0.0.1:${S3_PORT}" RUSTFS_VOLUMES="$WORK/rustfs-data" \
  start rustfs "$WORK/rustfs-bin"
rustfs_pid=$LAST_PID
# Any HTTP answer (even a 403) shows the S3 listener is serving; curl fails only without one.
wait_for "RustFS" curl -s --max-time 5 -o /dev/null "http://127.0.0.1:${S3_PORT}/"
kill -0 "$rustfs_pid" || fail "RustFS exited"

step "server"
MINDMOUNT_MIGRATE_DATABASE_URL=$DATABASE_URL "$MINDMOUNT_SERVER_BIN" migrate
MINDMOUNT_AUTH_MODE=none \
  MINDMOUNT_DATABASE_URL=$DATABASE_URL \
  MINDMOUNT_BLOBS__BACKEND=s3 \
  MINDMOUNT_BLOBS__BUCKET=$BUCKET \
  MINDMOUNT_BLOBS__ENDPOINT="http://127.0.0.1:${S3_PORT}" \
  MINDMOUNT_BLOBS__FORCE_PATH_STYLE=true \
  AWS_ACCESS_KEY_ID=$S3_ACCESS_KEY \
  AWS_SECRET_ACCESS_KEY=$S3_SECRET_KEY \
  AWS_REGION=us-east-1 \
  start server "$MINDMOUNT_SERVER_BIN" serve
server_pid=$LAST_PID
wait_for "the server" "$MINDMOUNT" ls /
kill -0 "$server_pid" || fail "the server exited"

step "mount"
mkdir -p "$MNT"
t0=$(now)
start mount "$MINDMOUNT" mount "$MNT" --backend nfs
mount_pid=$LAST_PID
deadline=$((SECONDS + WAIT_SECONDS))
until [[ -e "$MNT/.mindmount/status" ]]; do
  if ! kill -0 "$mount_pid" 2>/dev/null; then
    # The mount's own log carries the line when macOS refuses the NFS mount.
    refusal=$(grep -F "$MOUNT_FAILED_MARKER" "$WORK/mount.log" | head -n 1 || true)
    if [[ -n "$refusal" ]]; then
      echo "::warning::macOS could not mount NFS: $refusal"
      exit 0
    fi
    fail "the mount exited before it was ready"
  fi
  ((SECONDS < deadline)) || fail "the mount was not ready after ${WAIT_SECONDS}s"
  sleep 0.5
done
echo "time to the status file: $(elapsed "$t0")s"
t0=$(now)
ls "$MNT" >/dev/null
echo "first ls: $(elapsed "$t0")s"

step "write and read back"
t0=$(now)
printf 'hello from macOS\n' >"$MNT/hello.txt"
[[ "$(cat "$MNT/hello.txt")" == "hello from macOS" ]] || fail "read back through the mount differs"
echo "write and read back: $(elapsed "$t0")s"
wait_for "hello.txt on the server" bash -c "[[ \$('$MINDMOUNT' cat /hello.txt) == 'hello from macOS' ]]"
echo "time until the server has it: $(elapsed "$t0")s"

step "git"
t0=$(now)
mkdir "$MNT/repo"
(
  cd "$MNT/repo"
  git init -q
  echo content >file.txt
  git add file.txt
  git -c user.name=smoke -c user.email=ci commit -q -m smoke
  [[ -z "$(git status --porcelain)" ]] || fail "git status is not clean: $(git status --porcelain)"
)
echo "git init, add, commit, status: $(elapsed "$t0")s"

step ".DS_Store stays off the server"
printf 'finder noise' >"$MNT/.DS_Store"
[[ -e "$MNT/.DS_Store" ]] || fail ".DS_Store did not read back locally"
# A normal file written after it is the positive control: once the server has that file, a
# wrongly saved .DS_Store would have arrived too.
printf 'after\n' >"$MNT/after-ds-store.txt"
wait_for "after-ds-store.txt on the server" "$MINDMOUNT" cat /after-ds-store.txt
listing=$("$MINDMOUNT" ls /) || fail "mindmount ls / failed"
echo "$listing"
grep -qF after-ds-store.txt <<<"$listing" || fail "listing lacks the control file"
if grep -F '.DS_Store' <<<"$listing"; then
  fail ".DS_Store reached the server"
fi

step "stop"
t0=$(now)
kill -INT "$mount_pid"
mount_status=0
wait "$mount_pid" || mount_status=$?
echo "kill -INT to exit: $(elapsed "$t0")s (exit $mount_status)"
((mount_status == 0)) || fail "the mount exited with $mount_status after SIGINT"
if mount | grep -F " on $MNT "; then
  fail "$MNT is still mounted"
fi
echo "macOS smoke test passed"
