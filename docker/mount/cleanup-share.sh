#!/usr/bin/env bash
# Lazily unmounts the dead mindmount mounts left in a share directory and removes the directory.
# The mounts are read from the mount table, deepest first, and unmounted without touching
# their paths (`umount -c`): a stat of a dead loopback NFS mount, which a glob or a path
# lookup makes, hangs until its soft timeout (about 3 minutes).
# Usage: docker/mount/cleanup-share.sh /var/lib/docker/mindmount-share/example
set -euo pipefail
share="$1"
docker run --rm --privileged -v "$share:/share:rshared" debian:bookworm-slim sh -c '
  awk "\$5 ~ \"^/share/\" { print \$5 }" /proc/self/mountinfo | sort -r | while read -r m; do
    umount -l -c "$(printf "%b" "$m")" 2>/dev/null || true
  done'
docker run --rm --privileged -v "$(dirname "$share"):/parent" debian:bookworm-slim \
  rm -rf "/parent/$(basename "$share")"
