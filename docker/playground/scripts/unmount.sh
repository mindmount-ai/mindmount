#!/usr/bin/env bash
# Usage: unmount.sh <user>
# Stops the mount at /mnt/<user> the clean way: SIGTERM saves pending writes, then detaches.
set -euo pipefail

user="${1:?usage: unmount.sh <user>}"
pid_file="/run/mindmount-$user.pid"
# The pid file comes from mount.sh; the image has no pkill.
[[ -f "$pid_file" ]] && kill -TERM "$(cat "$pid_file")" 2>/dev/null \
  || { echo "no mount at /mnt/$user"; exit 1; }
rm -f "$pid_file"
for _ in $(seq 150); do
  mountpoint -q "/mnt/$user" || { echo "unmounted /mnt/$user"; exit 0; }
  sleep 0.2
done
echo "/mnt/$user is still mounted; see /var/log/mindmount-$user.log" >&2
exit 1
