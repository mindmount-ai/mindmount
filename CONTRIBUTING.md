# Contributing

Thanks for looking. mindmount is pre-release, so interfaces still change.

## Development

The workspace is a set of Rust crates (the server, the client, the mount, the CLI, shared wire
types and test containers); [`AGENTS.md`](AGENTS.md) lists them and the full set of commands.
Run everything from the repo root:

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace --lib --bins                            # unit tests, no Docker needed
cargo test --workspace                                         # needs Docker (testcontainers)
cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1   # benchmark
```

Without `--release` the benchmark measures a debug server, which is slower and misses the
targets. Each integration test binary starts its own Postgres and S3 containers on random
ports and removes them when it exits.

The mount is Linux only. Never mount on a macOS host: on macOS, `docker/dev/linux-check.sh`
lints and tests the Linux-only code in a container, and `docker/mount-e2e/run.sh` runs real
mounts in containers. [Performance](docs/guide/performance.md) describes both benchmarks.

## Changes

- Words: issues, specs and pull requests use the terms in [`docs/glossary.md`](docs/glossary.md)
  or plain English.
- A change to mount behaviour comes with a core test in `crates/mindmount-mount/tests/it/`, an
  end-to-end test in `docker/mount-e2e/tests/` when the kernel path matters, and updates to the
  mount spec (`docs/specs/2026-10-24-mindmount-mount-design.md`) and [docs/guide/mount.md](docs/guide/mount.md).
- A server schema change is a new file in `migrations/`; an applied migration is never edited.
- Pull requests follow [`.github/pull_request_template.md`](.github/pull_request_template.md).
