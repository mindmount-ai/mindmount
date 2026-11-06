#!/usr/bin/env bash
# Usage: unmount.sh <user>
# Stops the mount at /mnt/<user> the clean way: SIGTERM saves pending writes, then detaches.
set -euo pipefail

user="${1:?usage: unmount.sh <user>}"
pkill -TERM -f "^agent-fs mount /mnt/$user( |$)" || { echo "no mount at /mnt/$user"; exit 1; }
for _ in $(seq 150); do
  mountpoint -q "/mnt/$user" || { echo "unmounted /mnt/$user"; exit 0; }
  sleep 0.2
done
echo "/mnt/$user is still mounted; see /var/log/agent-fs-$user.log" >&2
exit 1
