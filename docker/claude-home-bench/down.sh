#!/usr/bin/env bash
# Unmounts the three mounts, stops both servers and removes the compose project with its volumes.
cd "$(dirname "$0")"
STATE=${STATE:-/tmp/claude-home-bench}
for m in local cloud cloud-tuned; do
  sudo fusermount3 -u "$STATE/mnt-$m" 2>/dev/null || sudo umount -l "$STATE/mnt-$m" 2>/dev/null
  [ -f "$STATE/mount-$m.pid" ] && sudo kill "$(cat "$STATE/mount-$m.pid")" 2>/dev/null; rm -f "$STATE/mount-$m.pid"
done
for s in a b; do [ -f "$STATE/server-$s.pid" ] && kill "$(cat "$STATE/server-$s.pid")" 2>/dev/null; rm -f "$STATE/server-$s.pid"; done
docker compose -f compose.yaml down -v
