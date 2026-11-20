#!/usr/bin/env bash
# Lazily unmounts a dead mindmount mount left in a share directory and removes the directory.
# Each `/share/*/fs` is unmounted first: a dead loopback NFS mount there would hang the `rm`
# until its soft timeout.
# Usage: docker/mount/cleanup-share.sh /var/lib/docker/mindmount-share/example
set -euo pipefail
share="$1"
docker run --rm --privileged -v "$share:/share:rshared" debian:bookworm-slim \
  sh -c 'for m in /share/*/fs /share/*/; do umount -l "$m" 2>/dev/null || true; done; umount -l /share/fs 2>/dev/null || true'
docker run --rm --privileged -v "$(dirname "$share"):/parent" debian:bookworm-slim \
  rm -rf "/parent/$(basename "$share")"
