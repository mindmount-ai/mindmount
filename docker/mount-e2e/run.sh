#!/usr/bin/env bash
# The real-mount suite. Every mount lives in a container; nothing is mounted on the host.
# Usage (from the repo root): docker/mount-e2e/run.sh [--bench] [pytest args]
# --bench runs the smoothness benchmark first. It fails on a missed request-count or
# request-kind target (BENCH_ASSERT=0: report only). Time targets depend on the machine and
# fail the run only with BENCH_ASSERT_TIME=1; otherwise a time miss is reported as `slow`.
# MINDMOUNT_E2E_BINARIES=<folder> puts the Linux `mindmount` and `mindmount-server` binaries in
# that folder (built for the Docker host's CPU) in the images instead of compiling them; CI
# passes its check job's.
# During pytest a control loop on the host stops and starts the server for the change feed
# tests; it shares MINDMOUNT_E2E_CONTROL_DIR (a temp folder this script makes) with the runner.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
export MINDMOUNT_SHARE_DIR="${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}"
compose=(docker compose -f "$here/docker-compose.yaml")
# A signalled mount saves within its flush deadline (20 s), then waits at most 5 s for
# processes still using it; the late save pass shares that 5 s, so the whole shutdown takes
# at most 25 s and must be gone before the 30 s stop grace period.
SHUTDOWN_LIMIT_SECONDS=27

# The one service the control loop may stop and start (see `control_loop`).
SERVER_SERVICE=mindmount
# How long a stopped server may take to exit: its 5 s drain plus the close of open connections.
SERVER_EXIT_LIMIT_SECONDS=60

binary_dir=""
# The run's temp directory. Its `control/` folder is shared with the runner (`/control`).
run_dir="$(mktemp -d)"
export MINDMOUNT_E2E_CONTROL_DIR="$run_dir/control"
mkdir "$MINDMOUNT_E2E_CONTROL_DIR"
control_pid=""
cleanup() {
  [ -z "$control_pid" ] || { kill "$control_pid" 2>/dev/null; wait "$control_pid" 2>/dev/null; } || true
  "${compose[@]}" down -v --remove-orphans || true
  "$here/../mount/cleanup-share.sh" "$MINDMOUNT_SHARE_DIR/e2e" || true
  [ -z "$binary_dir" ] || rm -rf "$binary_dir"
  rm -rf "$run_dir"
}
trap cleanup EXIT

runner() { "${compose[@]}" exec -T runner "$@"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

if [[ -n "${MINDMOUNT_E2E_BINARIES:-}" ]]; then
  for name in mindmount mindmount-server; do
    [ -f "$MINDMOUNT_E2E_BINARIES/$name" ] || fail "no $name in MINDMOUNT_E2E_BINARIES=$MINDMOUNT_E2E_BINARIES"
  done
  # The build context holds only the binaries, so nothing else is sent to the builder.
  binary_dir="$(mktemp -d)"
  cp "$MINDMOUNT_E2E_BINARIES/mindmount" "$MINDMOUNT_E2E_BINARIES/mindmount-server" "$binary_dir/"
  export MINDMOUNT_BINARY_SOURCE=prebuilt MINDMOUNT_BINARY_DIR="$binary_dir"
fi

# Several services share each image, so each image is built through one service. Without
# prebuilt binaries the server and mount images share one Rust build: the mount image builds
# it, and the server image then reuses its cached layer.
"${compose[@]}" build mount-a mount-nfs runner
"${compose[@]}" build migrate
"${compose[@]}" up -d --no-build --wait

if [[ "${1:-}" == "--bench" ]]; then
  shift
  echo "== benchmark"
  "${compose[@]}" exec -T -e BENCH_ASSERT="${BENCH_ASSERT:-1}" \
    -e BENCH_ASSERT_TIME="${BENCH_ASSERT_TIME:-0}" runner python3 /tests/bench.py
fi

# Stops the server with `signal` and waits until it has exited; prints its exit code.
stop_server() {
  local signal="$1" id
  id="$("${compose[@]}" ps -a -q "$SERVER_SERVICE")"
  "${compose[@]}" kill -s "$signal" "$SERVER_SERVICE" >&2 || return 1
  timeout "$SERVER_EXIT_LIMIT_SECONDS" docker wait "$id"
}

# The drain and kill tests stop and start the server, which the runner cannot do: it has no
# Docker socket, since that would give it root on the host. A test writes `<name>.request`
# into the shared control folder, holding one action; this loop runs it and answers in
# `<name>.done` (`ok …` or `failed …`). Only `sigterm`, `sigkill` and `start`, for
# SERVER_SERVICE, are run; any other request is logged and deleted, never passed to docker.
control_loop() {
  set +e
  local request name action result
  while true; do
    for request in "$MINDMOUNT_E2E_CONTROL_DIR"/*.request; do
      # A symlink could point the read anywhere on the host: never followed.
      if [ -L "$request" ]; then
        echo "control: ignored a symlink request"
        rm -f "$request"
        continue
      fi
      [ -f "$request" ] || continue
      name="$(basename "$request" .request)"
      action="$(head -c 16 "$request")"
      rm -f "$request"
      if [[ ! "$name" =~ ^[a-z0-9-]{1,64}$ ]]; then
        echo "control: ignored a request with a bad name: $(printf '%q' "$name")"
        continue
      fi
      case "$action" in
        sigterm) result="$(stop_server TERM)" && result="ok exit=$result" || result="failed" ;;
        sigkill) result="$(stop_server KILL)" && result="ok exit=$result" || result="failed" ;;
        start) "${compose[@]}" start "$SERVER_SERVICE" >&2 && result="ok" || result="failed" ;;
        *)
          echo "control: ignored request $name: $(printf '%q' "$action")"
          continue
          ;;
      esac
      echo "control: $name: $action: $result"
      echo "$result" > "$MINDMOUNT_E2E_CONTROL_DIR/.$name.done"
      mv "$MINDMOUNT_E2E_CONTROL_DIR/.$name.done" "$MINDMOUNT_E2E_CONTROL_DIR/$name.done"
    done
    sleep 0.1
  done
}

echo "== pytest"
control_loop &
control_pid=$!
runner pytest -q -p no:cacheprovider /tests "$@"
kill "$control_pid" 2>/dev/null || fail "the control loop died during the tests"
wait "$control_pid" 2>/dev/null || true
control_pid=""

echo "== SIGTERM while a process holds the mount: it exits in time and saves the open write"
held="/e2e-sigterm-$$"
runner sh -c "nohup python3 /tests/hold_open.py /share/b/fs$held /tmp/held-ready >/dev/null 2>&1 &"
runner sh -c 'for _ in $(seq 100); do [ -e /tmp/held-ready ] && exit 0; sleep 0.1; done; exit 1' \
  || fail "the holder never opened its file"
runner sh -c "cd /share/b/fs$held && nohup sleep 600 >/dev/null 2>&1 &"
started=$(date +%s)
"${compose[@]}" stop mount-b
took=$(( $(date +%s) - started ))
exit_code=$(docker inspect -f '{{.State.ExitCode}}' "$("${compose[@]}" ps -a -q mount-b)")
echo "mount-b stopped in ${took}s with exit code $exit_code; its last lines:"
"${compose[@]}" logs --no-log-prefix --tail 8 mount-b
[ "$took" -le "$SHUTDOWN_LIMIT_SECONDS" ] || fail "the busy mount took ${took}s to exit"
[ "$exit_code" = 0 ] || fail "the busy mount exited with $exit_code (killed?)"
saved=$(runner python3 -c "
import sys; sys.path.insert(0, '/tests')
from conftest import get
from hold_open import HELD_CONTENT
try:
    print('saved' if get('$held/held.txt') == HELD_CONTENT else 'different')
except Exception as error:
    print(f'missing ({error})')
" || true)
echo "unclosed write after SIGTERM: $saved"
# The server is healthy here, so the shutdown save must succeed, not merely be logged.
[ "$saved" = saved ] || fail "the unclosed write was not saved at shutdown ($saved)"
# The bracket keeps pkill from matching this very shell's command line.
runner sh -c 'pkill -f "[h]old_open.py"; pkill -f "[s]leep 600"; true'

echo "== sidecar death is visible to the workload"
"${compose[@]}" kill -s SIGKILL mount-a
if runner cat /share/a/fs/.mindmount/status >/dev/null 2>&1; then
  fail "status still readable after the sidecar was killed"
fi
echo "== a restarted sidecar clears the stale mount"
"${compose[@]}" up -d --wait mount-a
# `unknown` until the first request; the health check's path walk may already have made one.
runner grep -qE "reachable: (unknown|yes)" /share/a/fs/.mindmount/status \
  || fail "a fresh mount must not report the server unreachable before trying it"
runner ls /share/a/fs >/dev/null
runner grep -q "reachable: yes" /share/a/fs/.mindmount/status || fail "the restarted mount is not reachable"
echo "e2e: all green"
