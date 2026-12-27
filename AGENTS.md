# mindmount

A multi-tenant file service for AI agents: an axum HTTP server over Postgres and S3, and a FUSE
mount (`fuser`, and an NFS backend for macOS) that presents it as a folder. User docs: `README.md` (the front page) and `docs/guide/` (index: `docs/guide/README.md`). Designs: `docs/specs/`. Terms: `docs/glossary.md`.

## Crates

| Crate | Role |
|---|---|
| `mindmount-proto` | Shared wire types and route constants |
| `mindmount-server` | The HTTP API: auth, ACLs, RLS, audit, file history, grep/glob; also the `mindmount-server` binary: `serve`, `migrate`, `keys`, `token`, `chunks check` |
| `mindmount-client` | HTTP client used by the CLI and the mount |
| `mindmount-mount` | The mount. `src/core/` is kernel-free and tested in-process; `adapter.rs` and `runner.rs` (FUSE) are Linux-only; `src/nfs/` is the NFS backend (default on macOS, also runs on Linux) |
| `mindmount-nfs` | The vendored NFSv3 server (`nfsserve`) behind the NFS backend |
| `mindmount-cli` | The `mindmount` binary: API commands, and `mount` on Linux and macOS |
| `mindmount-testkit` | Postgres and RustFS (S3) containers for tests (testcontainers) |

The Helm chart for the server is `charts/mindmount/` (not a crate); `charts/mindmount/README.md` is generated.

## Commands (from the repo root)

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace                       # needs Docker (testcontainers)
cargo deny --locked check advisories licenses bans   # known vulnerabilities and licences of dependencies (deny.toml); needs cargo-deny
( set -e; tree=$(cargo tree --locked -p mindmount-cli -e normal --target all --prefix none); ! grep -E '^(mindmount-server|sqlx|aws-sdk-s3) ' <<<"$tree" )   # CLI dependency check: prints offending crates and fails
docker/dev/linux-check.sh                    # non-Linux hosts (macOS) only: the Linux-only lint and tests, in a Linux container
helm lint --strict -f charts/mindmount/ci/default-values.yaml charts/mindmount && helm unittest charts/mindmount   # the chart; also `helm-docs --chart-search-root charts` after a values or template change
docker/mount-e2e/run.sh [--bench] [pytest args]   # real mount in containers: pytest, fsx, pjdfstest, toxiproxy (~8 min); also the NFS backend's workloads
# .github/workflows/macos-smoke.yml: mounts the NFS backend on a hosted Mac (a flagged extra, not a merge gate)
# Releasing (the owner's call): Actions, release, Run workflow on main with the version (X.Y.Z or X.Y.Z-rc.N) and dry-run off. release.yml checks the version, calls build.yml (binaries, archives, images, all checked and smoke-tested, nothing published), then publishes exactly those files: the images, the chart, the tag and the GitHub release. A dry run (the default) publishes nothing. build.yml also runs on a PR that changes the release path and every Monday on main. Cargo.toml and Chart.yaml stay at the 0.0.0 placeholder: the tag is the version.
docker/mount-bench/run.sh [--smoke] | compare BEFORE AFTER   # agent work through the mount against local disk, three benchmark profiles (long)
cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1   # server benchmark
docker compose -f docker/playground/docker-compose.yaml up -d --build --wait   # hands-on playground, see its README
```

Local ports: main stack Postgres 5433, playground Postgres 5555, the e2e stack publishes none.

## How to test

Each test binary starts its own Postgres and RustFS (S3) containers on random ports, runs the
migrations, and removes them when it exits. A new migration is always tested from an empty
database, and several worktrees can test at the same time.

- **First, no Docker needed:** `cargo test --workspace --lib --bins` runs the unit tests of every
  crate (about 370, a few seconds).
- **While building:** run the tests you are changing, with a filter, in the crate you touch:
  `cargo test -p mindmount-server --test it files_delete::`. Not the whole binary after every
  edit.
- **Once per task:** the whole `it` binary of each crate you changed (`-p <crate> --test it`).
- **When SQL or a migration changes:** also `cargo test -p mindmount-server --test query_plans`.
  It loads a large data set, so skip it when no SQL changed.
- **Before a PR, once:** `cargo test --workspace`, plus, when mount code or mount behaviour
  changed, the Linux-only mount code check and `mount-e2e/run.sh`. On a Linux host `cargo test --workspace` and
  `cargo clippy --all-targets` already cover the mount command (the adapter and runner tests
  included). On a non-Linux host (macOS) it is `linux-check.sh`, which compiles and tests that
  code in a container, as CI's check job does natively.
- **Reviewers** read the reported test output. They run a focused test only for a specific doubt,
  never the whole suite.
- **Test threads:** keep the default (one per CPU). On a 1-vCPU box, 4 threads cut the server `it`
  binary by only about 12%: the tests use the CPU, not just wait.

## Rules

- **Never mount the file system on the macOS host.** Mount code runs only in Linux containers:
  `linux-check.sh` for lint and unit tests (on a non-Linux host), `mount-e2e/run.sh` for real mounts, the playground for
  manual tries. Build Linux code in Docker, not natively on the Mac.
- **Docker hygiene.** Use throwaway compose projects with their own database, never a shared one.
  Never run a global `docker system prune` / `volume prune`; remove by project (`down -v`) or by id.
- **Waiting on long commands.** Use a background run and wait for its completion notice, or
  `kill -0 <pid>`. Never `until ! pgrep -f "<cmd>"` (it matches its own command line and never
  exits). One `cargo test` at a time per worktree (they share its build lock). Tests in different
  worktrees can run together, since each binary has its own containers on random ports, but on a
  small box (1–2 vCPU) run one at a time anyway.
- **Git.** Never push, merge or open a PR without the user's go-ahead. Follow-up work goes on the
  checked-out branch. Stage files by explicit path, never `git add -A` with unrelated local edits
  around. Commit messages: `type(scope): what changed` in plain words, ending with the
  `Co-Authored-By` line Claude Code provides.
- **Words.** Issues, specs and PRs use the terms in `docs/glossary.md` or plain English. A new
  internal term goes into the glossary first; industry terms (JWT, ACL, FUSE, …) do not. Never name work by item codes (such as `S2` or `MT3`).
- **Pull requests** follow `.github/pull_request_template.md`: a conventional-commit title and the
  What, Why, Approach and Changes sections, filled in, never left as the template's comments.
- **Check before changing.** If existing code already does what is asked, say so and ask before
  editing.

## Conventions

- Clean code: names reveal intent, functions do one thing, early returns, named constants instead
  of magic values, KISS and YAGNI. Comments only for a non-obvious why.
- Doc comments state the rule and its reason (see `crates/mindmount-mount/src/core/write/`).
  Match the surrounding code's style and density.
- Integration tests are **one `tests/it` binary per crate** (modules under `tests/it/`). Add tests
  as modules there, not as new test binaries: each binary costs link time and container start-up.
  Separate binaries exist only for `mount/write_memory`, `server/openapi`, `server/query_plans`
  and `server/bench`.
- Mount behaviour changes need: a core test in `crates/mindmount-mount/tests/it/`, an e2e test in
  `docker/mount-e2e/tests/` when the kernel path matters, and the spec
  (`docs/specs/2026-10-24-mindmount-mount-design.md`) and `docs/guide/mount.md` updated.
- `docker/mount-e2e/known-pjdfstest-failures.txt` is the expected-failures baseline. A change that
  fixes or adds a failure updates it, each line with its reason from the header list. Prefer
  fixing the behaviour over adding a baseline line.
- Server schema changes: from the first release on, a new file in `migrations/`
  (`000N_description.sql`), and an applied migration is never edited. Before the first release,
  a change may edit an applied migration in place; it then states that dev databases must be
  recreated.
- Workflows keep `run:` blocks short: logic longer than about five lines, or any embedded
  Python, goes into `.github/scripts/*.sh` (a header comment, `set -euo pipefail`, inputs as env
  vars or arguments), clean under shellcheck and actionlint.
- Retries use exponential backoff with a cap. No credentials in code or logs.
- The user prefers small choices made and stated as defaults rather than asked as questions; ask
  only for decisions that are truly theirs.

## Gotchas learned the hard way

- **macOS test slowness:** dev builds carry no debug info on purpose (see `Cargo.toml`). With debug
  info, `target/debug/deps` collected ~800k stale object files and every test binary's first
  `reqwest` client spent ~18 s scanning it. If tests get slow again, check that directory first.
- **FUSE close semantics:** `flush` runs on every `close` (including a `dup2`'d descriptor),
  `release` only on the last one. bash's `>` does open, dup2, close before the command writes;
  that is why an unwritten file is saved at release (see the spec, "When uploads happen").
- **pjdfstest `create` uses `O_CREAT|O_EXCL`**, which takes the mount's exclusive-create path; its
  reply times must equal what `getattr` reports later, or ctime checks flake.
- **A box without `ca-certificates`:** the CLI and the mount exit 1 with "cannot build the HTTP
  client" (they panicked before theme 3). Install the package; root certificates are not bundled.
- **testkit container start can flake** under load (S3 readiness has a bounded wait; container
  start itself has no retry yet).
