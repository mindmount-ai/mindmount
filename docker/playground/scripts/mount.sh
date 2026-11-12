#!/usr/bin/env bash
# Usage: mount.sh <user> [extra `mindmount mount` flags, e.g. --root /notes or --read-only]
# Mounts as <user> at /mnt/<user>, with the token minted on the host (README, "From the host"). In open mode
# (PLAYGROUND_AUTH=none) no token is needed: the mount runs as root of the `default` tenant.
# The mount runs in the background and logs to /var/log/mindmount-<user>.log.
set -euo pipefail

user="${1:?usage: mount.sh <user> [extra mount flags...]}"
shift
mountpoint="/mnt/$user"
log="/var/log/mindmount-$user.log"
pid_file="/run/mindmount-$user.pid"
token_file="/root/tokens/$user.jwt"

auth=()
if [[ -f "$token_file" ]]; then
  auth=(--token-file "$token_file")
else
  echo "no $token_file: mounting without a token (works only in open mode)"
fi

mindmount mount "$mountpoint" "${auth[@]}" "$@" > "$log" 2>&1 &
echo $! > "$pid_file"
for _ in $(seq 50); do
  if cat "$mountpoint/.mindmount/status" >/dev/null 2>&1; then
    echo "mounted at $mountpoint (log: $log)"
    exit 0
  fi
  sleep 0.2
done
echo "the mount did not come up; its log:" >&2
cat "$log" >&2
exit 1
