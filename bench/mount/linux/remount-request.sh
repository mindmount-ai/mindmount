#!/usr/bin/env bash
# The suite's BENCH_REMOUNT_CMD inside the runner: only the host can restart the mount service,
# so this asks run.sh through the run folder and waits until the fresh mount is healthy.
# Usage: remount-request.sh    (run.sh removes /out/remount.request, restarts, writes /out/remount.done)
set -euo pipefail
REQUEST=/out/remount.request
DONE=/out/remount.done
# The mount's stop grace period (30 s) plus its health check's start period (120 s), with room.
WAIT_LIMIT_SECONDS=300
POLL_SECONDS=0.2
POLLS_PER_SECOND=5

rm -f "$DONE"
: > "$REQUEST"
for ((poll = 0; poll < WAIT_LIMIT_SECONDS * POLLS_PER_SECOND; poll++)); do
  if [[ -e $DONE ]]; then
    rm -f "$DONE"
    exit 0
  fi
  sleep "$POLL_SECONDS"
done
echo "remount-request.sh: the mount was not restarted within ${WAIT_LIMIT_SECONDS}s" >&2
exit 1
