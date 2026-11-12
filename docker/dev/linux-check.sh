#!/usr/bin/env bash
# For non-Linux hosts (macOS) only. Lints and unit-tests the Linux-only mount code (adapter,
# runner, `mindmount mount`) in a Linux container, so macOS hosts never build for Linux
# natively. A Linux host runs the same clippy and CLI tests natively instead (see AGENTS.md), as
# CI's check job does. The core's own tests need Docker (testcontainers) and run on the host, so
# only the adapter and runner tests run here.
# Build caches live in two named Docker volumes; remove them with:
#   docker volume rm mindmount-linux-target mindmount-linux-registry
set -euo pipefail
workspace="$(cd "$(dirname "$0")/../.." && pwd)"
docker run --rm \
  -v "$workspace":/src:ro \
  -v mindmount-linux-target:/target \
  -v mindmount-linux-registry:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  rust:1.99.1-bookworm \
  bash -c 'rustup component add clippy >/dev/null &&
    cargo clippy --locked --workspace --all-targets -- -D warnings &&
    cargo test --locked -p mindmount-mount --lib -- adapter:: runner:: &&
    cargo test --locked -p mindmount-cli --bin mindmount &&
    cargo test --locked -p mindmount-server --bin mindmount-server'
