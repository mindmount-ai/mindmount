#!/usr/bin/env bash
# Smoke test of `mindmount mount --backend nfs` on a hosted Mac (see docs/specs/2026-11-19-macos-mount.md,
# "Testing"). Builds the binaries, starts Postgres and RustFS, runs the server in open mode, mounts
# as the runner user and checks a few workloads. Last, it kills a second mount's process and
# prints how long macOS takes to fail a `stat` of that dead mount. If macOS itself refuses
# `mount_nfs`, it prints a warning and exits 0; every other failure exits 1.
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
# How long the mount may take to stop after SIGINT before the step fails.
STOP_SECONDS=60
# How long the step waits for a `stat` of a dead mount to fail before it reports a hang:
# well above the 3 minutes the mount options give on Linux.
DEAD_MOUNT_SECONDS=900
# `umount -f` of a dead NFS mount can hang.
FORCED_UNMOUNT_SECONDS=30
MOUNT_FAILED_MARKER='mount_nfs failed:'

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
WORK=$(mktemp -d)
MNT="$HOME/mnt"
DEAD_MNT="$HOME/mnt-dead"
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

# Runs a command, killed after a number of seconds (SIGALRM survives the exec).
bounded() {
  local seconds=$1
  shift
  perl -e 'alarm shift; exec @ARGV or die "exec: $!"' -- "$seconds" "$@"
}

# `umount -f`, as the runner user first, then with sudo (passwordless on hosted runners).
force_unmount() {
  bounded "$FORCED_UNMOUNT_SECONDS" umount -f "$1" 2>/dev/null ||
    bounded "$FORCED_UNMOUNT_SECONDS" sudo -n umount -f "$1"
}

is_mounted() { mount | grep -F " on $1 " >/dev/null; }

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
  for mounted in "$MNT" "$DEAD_MNT"; do
    is_mounted "$mounted" && force_unmount "$mounted"
  done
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
MINDMOUNT_AUTH__MODE=none \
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

step "chmod +x"
printf '#!/bin/sh\necho ran\n' >"$MNT/run.sh"
"$MNT/run.sh" 2>/dev/null && fail "a script ran without its executable bit"
chmod +x "$MNT/run.sh"
[[ "$("$MNT/run.sh")" == ran ]] || fail "an executable script did not run"
mount | grep -F " on $MNT " | grep -q nosuid || fail "the mount is not nosuid"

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
deadline=$((SECONDS + STOP_SECONDS))
while kill -0 "$mount_pid" 2>/dev/null; do
  if ((SECONDS >= deadline)); then
    # A second signal forces the mount to exit; the logs then show what held it.
    kill -INT "$mount_pid" 2>/dev/null
    fail "the mount did not stop within ${STOP_SECONDS}s after SIGINT"
  fi
  sleep 0.5
done
mount_status=0
wait "$mount_pid" || mount_status=$?
echo "kill -INT to exit: $(elapsed "$t0")s (exit $mount_status)"
((mount_status == 0)) || fail "the mount exited with $mount_status after SIGINT"
if is_mounted "$MNT"; then
  fail "$MNT is still mounted"
fi

# The number the mount options' timeouts were chosen by: how long programs wait on a mount
# whose process died before they get an error. Only a mount that never fails fails the step.
step "time to EIO after the mount process died"
mkdir -p "$DEAD_MNT"
start dead-mount "$MINDMOUNT" mount "$DEAD_MNT" --backend nfs
dead_pid=$LAST_PID
wait_for "the second mount" test -e "$DEAD_MNT/.mindmount/status"
kill -9 "$dead_pid"
t0=$(now)
deadline=$((SECONDS + DEAD_MOUNT_SECONDS))
stat_failed=false
# The client may answer from its attribute cache for a moment: `stat` again until one fails.
while ((SECONDS < deadline)); do
  stat "$DEAD_MNT/" >/dev/null 2>"$WORK/dead-stat.err" &
  stat_pid=$!
  while kill -0 "$stat_pid" 2>/dev/null && ((SECONDS < deadline)); do
    sleep 1
  done
  if kill -0 "$stat_pid" 2>/dev/null; then
    kill -9 "$stat_pid" 2>/dev/null
    break
  fi
  if ! wait "$stat_pid"; then
    stat_failed=true
    break
  fi
  sleep 1
done
if $stat_failed; then
  echo "time to EIO after the mount process died: $(elapsed "$t0") s ($(tr -d '\n' <"$WORK/dead-stat.err"))"
else
  # A measurement for the timeout choice, not a pass criterion.
  echo "::warning::a stat of the dead mount still hung after ${DEAD_MOUNT_SECONDS}s"
fi
force_unmount "$DEAD_MNT" || fail "could not unmount the dead mount at $DEAD_MNT"
echo "macOS smoke test passed"
