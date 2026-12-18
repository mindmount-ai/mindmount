#!/usr/bin/env bash
# Checks release binaries before they are packaged (build.yml, jobs `linux` and `macos`):
# - `--version` prints exactly "<binary> $MINDMOUNT_VERSION (commit $MINDMOUNT_COMMIT)";
# - on Linux, the newest glibc symbol a binary needs is at most GLIBC_FLOOR (2.35: Ubuntu
#   22.04+, Debian 12+), as the install docs promise;
# - `mindmount mount --help` runs (the mount's code paths link and start).
#
# Usage: release-check-binaries.sh <dir> <binary>...
# Env: MINDMOUNT_VERSION, MINDMOUNT_COMMIT, GITHUB_STEP_SUMMARY (optional).
set -euo pipefail

GLIBC_FLOOR=2.35
dir=$1
shift

for bin in "$@"; do
  expected="$bin $MINDMOUNT_VERSION (commit $MINDMOUNT_COMMIT)"
  actual=$("$dir/$bin" --version)
  if [ "$actual" != "$expected" ]; then
    echo "::error::$bin --version printed '$actual', expected '$expected'"
    exit 1
  fi
  echo "$actual"

  if [ "$(uname -s)" = Linux ]; then
    floor=$(objdump -T "$dir/$bin" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -V | tail -1)
    echo "$bin on $(uname -m) needs glibc $floor" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
    if [ "$(printf '%s\n%s\n' "$floor" "$GLIBC_FLOOR" | sort -V | tail -1)" != "$GLIBC_FLOOR" ]; then
      echo "::error::$bin needs glibc $floor, newer than the promised $GLIBC_FLOOR"
      exit 1
    fi
  fi
done

"$dir/mindmount" mount --help > /dev/null
