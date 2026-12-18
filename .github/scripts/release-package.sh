#!/usr/bin/env bash
# Packages the CLI for one target (build.yml, jobs `linux` and `macos`):
# <out-dir>/mindmount-<target>.tar.gz holds mindmount-<target>/ with the binary, LICENSE, NOTICE
# and README.md. The name carries no version, so
# https://github.com/mindmount-ai/mindmount/releases/latest/download/mindmount-<target>.tar.gz
# always fetches the newest release.
#
# Usage: release-package.sh <binary> <target> <out-dir>
set -euo pipefail

binary=$1
target=$2
out=$3

name="mindmount-$target"
work=$(mktemp -d)
mkdir -p "$work/$name" "$out"
cp "$binary" LICENSE NOTICE README.md "$work/$name/"
tar -C "$work" -czf "$out/$name.tar.gz" "$name"
echo "$out/$name.tar.gz"
