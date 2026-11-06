## What

<!-- What changes, in a few plain sentences. Link the spec or plan in docs/ if there is one. -->

## Why

<!-- The problem or the decision behind it. -->

## How it was tested

<!-- Commands run and what they showed. Say what was skipped and why. -->

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `docker/dev/linux-check.sh` (mount, adapter, runner or CLI code)
- [ ] `docker/mount-e2e/run.sh` (the kernel path matters)

## Checklist

- [ ] Mount behaviour change: core test in `crates/agent-fs-mount/tests/it/`, e2e test in
      `docker/mount-e2e/tests/` if the kernel path matters, mount spec and README "Mount" updated
- [ ] pjdfstest results changed: `docker/mount-e2e/known-pjdfstest-failures.txt` updated, each line with its reason
- [ ] Schema change: a new file in `migrations/`, no applied migration edited
- [ ] New integration tests are modules in the crate's `tests/it`, not new test binaries
- [ ] No credentials in code or logs; no Ventos names in code
