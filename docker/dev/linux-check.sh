#!/usr/bin/env bash
# Lints and unit-tests the Linux-only mount code (adapter, runner, `agent-fs mount`) in a
# Linux container, so macOS hosts never build for Linux natively. The core's own tests need
# Docker (testcontainers) and run on the host, so only the adapter and runner tests run here.
# Build caches live in two named Docker volumes; remove them with:
#   docker volume rm agent-fs-linux-target agent-fs-linux-registry
set -euo pipefail
workspace="$(cd "$(dirname "$0")/../.." && pwd)"
docker run --rm \
  -v "$workspace":/src:ro \
  -v agent-fs-linux-target:/target \
  -v agent-fs-linux-registry:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  rust:1.99.1-bookworm \
  bash -c 'rustup component add clippy >/dev/null &&
    cargo clippy --locked --workspace --all-targets --features agent-fs-cli/mount -- -D warnings &&
    cargo test --locked -p agent-fs-mount --lib -- adapter:: runner:: &&
    cargo test --locked -p agent-fs-cli --features mount --bin agent-fs'
