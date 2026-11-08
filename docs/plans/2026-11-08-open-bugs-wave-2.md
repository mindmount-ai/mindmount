# Open bugs, wave 2 (workspace and CI) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the eight wave 2 items of the open-bugs spec: the toolchain pin (B-46), `--locked` in CI (B-50), shared dependency versions (B-49), the second HTTP/TLS stack (B-48), workspace lints (B-16, step 1), the testkit start-up (B-20), the `set_var` SAFETY comments (B-45) and the server image user and build context (B-47). No wire, API, config or CLI output change.

**Architecture:**
- One task per bug. Manifest work goes first, in the order that keeps each diff small: B-46 adds `rust-version` to every manifest, B-49 rewrites the dependency tables, B-48 trims the CLI's aws features, and B-16 adds `[lints]` to the manifests B-49 left. Then test code (B-20 before B-45: both edit `testkit/src/lib.rs`), then Docker (B-47). The last task runs every check, the mount e2e once (it builds both images, so it proves B-46 and B-47), and the spec summary.
- Most items are build and CI configuration. They have no test that can fail before the fix; each task states its red and green check (a command that shows the old state, then the new one). B-16, B-20 and B-45 have a real red step.

**Tech Stack:** Rust 2024, Cargo workspaces (`[workspace.dependencies]`, `[workspace.lints]`), GitHub Actions, Docker (multi-stage `Dockerfile`, compose), testcontainers through `agent-fs-testkit`.

**Spec:** `docs/specs/2026-11-08-agent-fs-open-bugs.md` (sections "Owner decisions", "Waves", "Rules for every fix", and the evidence sections of B-16, B-20, B-45, B-46, B-47, B-48, B-49, B-50)

## Global Constraints

- **No wire or API change.** Status codes, JSON shapes, header names, config keys, `AGENT_FS_*` env vars, CLI output and the OpenAPI document stay as they are. No task touches a handler, a wire type or `Config`.
- **Owner decision B-46:** pin Rust 1.99.1 (`rust-toolchain.toml`, CI, Dockerfiles, `linux-check.sh`) and set `rust-version = "1.99"`.
- **Every fix starts with a check that fails before it** (spec, "Rules for every fix"). For build and CI configuration (B-46, B-47, B-48, B-49, B-50) the task names a command whose output shows the bug before the change and its absence after. B-16, B-20 and B-45 have a failing compile, clippy run or test.
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the task's own test filter while working, then `cargo test --workspace` before the commit (needs Docker: testcontainers);
  - for a change to a manifest, a lint, the CLI or the mount crate, also `docker/dev/linux-check.sh` (Linux-only `runner.rs`, `adapter.rs` and the CLI's `mount` feature build only there).
- **Valid cargo commands only.** `cargo test` takes one test-name filter. To run two filters, run two commands. Example: `cargo test -p agent-fs-testkit --lib started` and, separately, `cargo test -p agent-fs-server --lib a_non_utf8_hs256_secret`.
- **Never run two `cargo test` at once.** Run long commands in the background and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f ...`.
- **Never mount on the macOS host.** Mount code runs only in `linux-check.sh`, `docker/mount-e2e/run.sh` and the playground.
- **Docker hygiene:** throwaway compose projects (`-p <name>`), each ended with `down -v`. Never a global `docker system prune` or `volume prune`.
- **No new dependencies.** Tasks only move, trim or unify what the manifests already list. `Cargo.lock` may lose packages (B-48) but no package may change version except as a task says.
- **Spec tables:** each fix task marks its bug in the table row of `docs/specs/2026-11-08-agent-fs-open-bugs.md` (lines 79-113) in the same commit: the "Bug" cell starts with `**Fixed** (wave 2). ` and the evidence section gets a `**Status:**` line right under its heading, like wave 1's B-17:

  ```markdown
  **Status:** fixed in wave 2 (<short hash>): <one sentence>; <test or check>.
  ```

  The commit cannot name its own hash. Write `(this commit)` in the Status line; Task 9 replaces each `(this commit)` with the short hash.
- **House style:** match the surrounding code; comments only for a non-obvious why; named constants; doc comments state the rule and its reason.
- **Commits:**
  - message `<type>(<scope>): <what changed>` in plain words, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `.claude/`, `TASK.md`, `skills-lock.json` that are not ours);
  - commit on branch `fix/open-bugs-wave-2` (HEAD at the start: the commit that adds this plan, on top of `492f6e4`);
  - never push, merge or open a PR; the controller does that.
- **Line numbers** below are those of `492f6e4`. A later task that edits a file an earlier task changed finds the code by its text.

---

## Task order

| Task | Item | Area | Red / green check |
|---|---|---|---|
| 1 | B-46 | toolchain pin, `rust-version` | `grep` for unpinned refs; `cargo metadata` shows `rust_version` |
| 2 | B-50 | CI `--locked` | `grep` of `ci.yml` |
| 3 | B-49 | `[workspace.dependencies]` | `grep` for repeated versions; `Cargo.lock` unchanged |
| 4 | B-48 | CLI aws features | `cargo tree -i rustls@0.21.12`; new test `it::local::migrate_installs_the_s3_lifecycle_rule` |
| 5 | B-16 step 1 | `[workspace.lints]` | clippy fails with the new lints, then passes |
| 6 | B-20 | testkit start-up | `agent-fs-testkit` lib test `tests::a_failed_start_is_not_tried_again` |
| 7 | B-45 | SAFETY comments, jwt secret seam | `auth::jwt::tests::a_non_utf8_hs256_secret_is_rejected_without_echoing_it` (rewritten, no `set_var`) |
| 8 | B-47 | server image user, `.dockerignore`, playground `keys` | `id -u` in the image; build-stage listing |
| 9 | all | full checks, mount e2e, spec summary | none |

## Decisions for the controller

- **B-16 does step 1 only.** The spec stages B-16: step 1 (S) is the low-noise set; step 2 (M) is the cast lints and `significant_drop_tightening`. A clippy run at `492f6e4` gives about 75 step-2 hits, 20 of them `significant_drop_tightening` in the mount's lock code (`core/file_table.rs`, `core/namespace.rs`, `core/write/`, `locks.rs`). Moving guard drops there changes how long locks are held, which the mount spec governs; that is not a workspace chore. B-16's row is marked `**Partly fixed** (wave 2, step 1).` and B-16 stays open, with step 2 named as what is left.
- **B-16's "zero-noise" set is not zero today.** At `492f6e4`:
  - `unchecked_duration_subtraction` is renamed `unchecked_time_subtraction` in 1.99; it has 9 hits, all in test code (`mount/src/own_change_log.rs` tests, `server/src/auth/jwt.rs` test at `:805`). Production code has none. Fixed with a scoped `#[expect(..., reason = ...)]` on the two test scopes, so the lint still guards production code and fails if the test code stops needing it.
  - `print_stdout` has 4 hits in the CLI (allowed for the whole CLI, as the spec says) and 7 in `server/tests/bench.rs` (the benchmark prints its report; allowed in that file).
  - `undocumented_unsafe_blocks` has 3 hits in `mount/tests/write_memory.rs` (the spec counted 1); all three get SAFETY comments.
  - `[lints] workspace = true` in a crate cannot be combined with crate-level `[lints.clippy]` entries, so the CLI and bench allowances are crate or file attributes.
- **B-48 is fixable; it is not closed.** A trial build at `492f6e4` with the feature sets in Task 4 removed `rustls 0.21.12` and `hyper 0.14.32` from the graph and `cargo check -p agent-fs-cli` passed. The trial kept `credentials-process` and `sso` from `aws-config`'s defaults, so `migrate --s3-lifecycle` still accepts the same credential sources (profiles with `credential_process` or SSO).
- **B-48 test is a characterization test.** No test can fail before a dependency trim. `migrate --s3-lifecycle` against the testkit's s3mock had no test at all; the new one passes before and after the trim and proves the trimmed HTTP client still talks to S3. The red check is `cargo tree -i rustls@0.21.12`.
- **B-49 scope:** only crates.io dependencies used by two or more crates move to `[workspace.dependencies]`. Single-crate dependencies and the internal `path` dependencies stay where they are (YAGNI). Workspace entries carry versions only; features stay per crate. `uuid` is unified on `1.29.0` (the lockfile already resolves one `uuid`, so `Cargo.lock` does not change).
- **B-49 sqlx:** `agent-fs-proto` needs `sqlx` without default features, and a member cannot turn default features off on a workspace dependency that has them on. So the workspace entry is `default-features = false`, and the server, CLI and testkit list their features. The default set is `any`, `macros`, `migrate`, `json`; the server already lists `macros`, `migrate`, `json`, and nothing uses `any` (`grep -rn 'sqlx::any\|AnyPool' crates` is empty). The CLI and testkit list `runtime-tokio`, `postgres`, `migrate` as today.
- **B-45 default from the spec:** fix the testkit comment (it states the true invariant, and why it is accepted), and remove the jwt test's `set_var` by testing the `VarError` mapping directly. Passing the S3 credentials explicitly needs a test-only seam in the server's `S3BlobStore` (`AmazonS3Builder::from_env()`), which the spec does not ask for.
- **B-46 also fixes a slip in the spec.** B-46's "Verified" paragraph (spec line 1316) begins with H-2's owner decision ("links into the host are not supported..."). Task 1 replaces it with B-46's own decision.
- **B-47 check uses the playground images.** The build overwrites the local `agent-fs-playground/server` and `/mount` image tags with this branch's build, as `up --build` would. The keys check writes and deletes one probe file in `docker/playground/.data/keys`; it does not touch existing keys.
- **Summary:** Task 9 also fixes a wave 1 leftover: B-51 was closed by owner decision but the Summary still counts it open. The "Not a bug" column becomes "Closed (decision)" and counts B-34 and B-51.

## Flagged as dangerous

- **B-16 step 2, `significant_drop_tightening` in the mount.** It moves lock guard drops in the mount's lock code. It is not in this wave (see the first decision above). Nothing else in wave 2 is dangerous: no data migration, no mount lock-order change, no loosened auth (B-45 changes a test only), no irreversible operation, and every owner choice the wave needs (B-46) is made.

---

### Task 1: B-46, pin Rust 1.99.1 and declare `rust-version`

Today `rust-toolchain.toml` says `stable`, CI uses `dtolnay/rust-toolchain@stable`, and both Docker builds use `rust:1-bookworm`. A new Rust release can add clippy lints and turn an unchanged `main` red under `-D warnings`. Edition 2024 and let-chains need a compiler that nothing declares.

**Files:**
- Modify: `rust-toolchain.toml:2`
- Modify: `.github/workflows/ci.yml:18`
- Modify: `Dockerfile:4`
- Modify: `docker/dev/linux-check.sh:15`
- Modify: `Cargo.toml:5-7` (`[workspace.package]`)
- Modify: every `crates/*/Cargo.toml` (`[package]`)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-46 row line 109, B-46 section lines 1312-1316)

**Interfaces:**
- Produces: `rust-version.workspace = true` in every crate's `[package]`; Task 5 adds `[lints]` below the same tables.

- [ ] **Step 1: Red check.** Run:

```bash
grep -rn 'rust:1-bookworm\|toolchain@stable\|channel = "stable"' --exclude-dir=target --exclude-dir=docs --exclude-dir=.git --exclude-dir=.agents --exclude-dir=.claude --exclude-dir=.superpowers .
cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(sorted({p["rust_version"] for p in json.load(sys.stdin)["packages"]}, key=str))'
```

Expected: four lines (`rust-toolchain.toml`, `ci.yml`, `Dockerfile`, `linux-check.sh`), then `[None]`.

- [ ] **Step 2: Pin the toolchain.**

`rust-toolchain.toml`:

```toml
[toolchain]
channel = "1.99.1"
components = ["rustfmt", "clippy"]
```

`.github/workflows/ci.yml`, the toolchain step (the action publishes a branch per Rust release; `1.99.1` exists):

```yaml
      - uses: dtolnay/rust-toolchain@1.99.1
        with:
          components: rustfmt, clippy
```

`Dockerfile` line 4:

```dockerfile
FROM rust:1.99.1-bookworm AS build
```

`docker/dev/linux-check.sh` line 15:

```bash
  rust:1.99.1-bookworm \
```

- [ ] **Step 3: Declare `rust-version`.** Root `Cargo.toml`:

```toml
[workspace.package]
edition = "2024"
publish = false
rust-version = "1.99"
```

In each of the six `crates/*/Cargo.toml`, add one line after `publish.workspace = true`:

```toml
rust-version.workspace = true
```

- [ ] **Step 4: Green check.** Run the two commands from Step 1 again. Expected: no `grep` output, then `['1.99']`. Also `rustup show active-toolchain` names `1.99.1`.

- [ ] **Step 5: Spec.**
  - Row line 109: the Bug cell becomes `**Fixed** (wave 2). Unpinned toolchain with `-D warnings` and no `rust-version`` and the Effect cell drops ` Needs a decision: which version.`
  - Section B-46: add under the heading `**Status:** fixed in wave 2 (this commit): Rust 1.99.1 pinned in `rust-toolchain.toml`, CI, `Dockerfile` and `linux-check.sh`; `rust-version = "1.99"` in `[workspace.package]`; checked by `grep` and `cargo metadata`.`
  - Line 1316: replace `**Owner decision (2026-11-08):** links into the host are not supported; fix with the relative dangling text below.` with `**Owner decision (2026-11-08):** pin 1.99.1 and set `rust-version = "1.99"`.` (that sentence was H-2's decision, pasted here by mistake).

- [ ] **Step 6: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `docker/dev/linux-check.sh` (it now pulls `rust:1.99.1-bookworm`; expected: passes). `cargo test --workspace` is not needed for a toolchain pin that equals the compiler in use (1.99.1), but run it if `rustc --version` on this host is not 1.99.1.

- [ ] **Step 7: Commit.**

```bash
git add rust-toolchain.toml .github/workflows/ci.yml Dockerfile docker/dev/linux-check.sh Cargo.toml crates/agent-fs-cli/Cargo.toml crates/agent-fs-client/Cargo.toml crates/agent-fs-mount/Cargo.toml crates/agent-fs-proto/Cargo.toml crates/agent-fs-server/Cargo.toml crates/agent-fs-testkit/Cargo.toml docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "build: pin Rust 1.99.1 and declare rust-version 1.99

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: B-50, `--locked` on every CI cargo build

The `Dockerfile` and `linux-check.sh` build with `--locked`; CI does not, so a stale `Cargo.lock` passes CI (cargo updates it silently) and then fails the Docker build. Four commands, not three.

**Files:**
- Modify: `.github/workflows/ci.yml` (the Clippy, Clippy (mount feature), Test and Test (mount feature) steps)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-50 row line 113, B-50 section line 1398)

- [ ] **Step 1: Red check.** `grep -n 'run: cargo' .github/workflows/ci.yml`. Expected: five lines; four (`clippy` twice, `test` twice) without `--locked`. `cargo fmt` needs none.

- [ ] **Step 2: Add `--locked`.** The four `run:` lines become:

```yaml
        run: cargo clippy --locked --all-targets -- -D warnings
```

```yaml
        run: cargo clippy --locked --all-targets --features agent-fs-cli/mount -- -D warnings
```

```yaml
        run: cargo test --locked --workspace
```

```yaml
        run: cargo test --locked -p agent-fs-cli --features mount --bin agent-fs
```

- [ ] **Step 3: Green check.** `grep -n 'run: cargo' .github/workflows/ci.yml`: every `clippy` and `test` line has `--locked`. Then run `cargo clippy --locked --all-targets -- -D warnings` on the host. Expected: passes, so the committed `Cargo.lock` is current.

- [ ] **Step 4: Spec.** Row line 113: `**Fixed** (wave 2). CI builds without `--locked` (four cargo commands)`. Section B-50: `**Status:** fixed in wave 2 (this commit): the four CI cargo commands use `--locked`; checked by `grep` and a `--locked` clippy run.`

- [ ] **Step 5: Commit.**

```bash
git add .github/workflows/ci.yml docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "ci: build and test with --locked

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: B-49, shared dependency versions in `[workspace.dependencies]`

Versions repeat in two to six manifests and already drift (`uuid` 1.28.0 in proto and server, 1.29.0 in client, mount and testkit). A forgotten bump of, say, `sqlx` in one crate would put two sqlx versions in the graph and break the types at the testkit/server boundary.

**Files:**
- Modify: `Cargo.toml` (new `[workspace.dependencies]`)
- Modify: every `crates/*/Cargo.toml`
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-49 row line 112, B-49 section line 1381)

**Interfaces:**
- Consumes: Task 1's `rust-version.workspace = true` lines (keep them).
- Produces: the manifests below; Task 4 edits the CLI's two `aws-*` lines, Task 5 appends `[lints]`.

- [ ] **Step 1: Red check.** Run (the names are the 20 shared dependencies of Step 2):

```bash
grep -nE '^(anyhow|base64|bytes|chrono|futures|globset|hex|reqwest|serde|serde_json|sha2|sqlx|tempfile|thiserror|tokio|tokio-util|toml|tracing|utoipa|uuid) = ("|\{ version)' crates/*/Cargo.toml
```

Expected: about 50 lines, each with its own version; `uuid` with both `1.28.0` and `1.29.0`.

- [ ] **Step 2: Root manifest.** Append to `Cargo.toml`, after `[workspace.package]` (before the `# No debug info` comment and `[profile.dev]`):

```toml
# Versions shared by two or more crates. Features stay in each crate.
[workspace.dependencies]
anyhow = "1.0.104"
base64 = "0.23.1"
bytes = "1.12.1"
chrono = "0.4.45"
futures = "0.3.34"
globset = "0.4.20"
hex = "0.4.3"
reqwest = "0.13.5"
serde = "1.0.229"
serde_json = "1.0.154"
sha2 = "0.11.1"
# Off here because agent-fs-proto needs it off, and a member cannot turn defaults back off.
sqlx = { version = "0.9.0", default-features = false }
tempfile = "3.27.0"
thiserror = "2.0.21"
tokio = "1.54.1"
tokio-util = "0.7.20"
toml = "1.1.8"
tracing = "0.1.44"
utoipa = "6.0.0"
uuid = "1.29.0"
```

- [ ] **Step 3: Crate manifests.** Replace each dependency table as below. Everything else in the files (`[package]` incl. Task 1's line, `[[bin]]`, `[features]`, comments, `[target...]`) stays.

`crates/agent-fs-proto/Cargo.toml`:

```toml
[dependencies]
chrono = { workspace = true, features = ["serde"] }
percent-encoding = "2.3.2"
serde = { workspace = true, features = ["derive"] }
serde_json.workspace = true
thiserror.workspace = true
utoipa = { workspace = true, features = ["chrono", "uuid"], optional = true }
sqlx = { workspace = true, optional = true }
uuid = { workspace = true, features = ["serde", "v4"] }

[dev-dependencies]
serde_urlencoded = "0.7.1"
```

`crates/agent-fs-client/Cargo.toml`:

```toml
[dependencies]
agent-fs-proto = { version = "0.1.0", path = "../agent-fs-proto" }
bytes.workspace = true
reqwest = { workspace = true, features = ["json", "query", "stream"] }
serde.workspace = true
serde_json.workspace = true
thiserror.workspace = true
tokio = { workspace = true, features = ["time"] }
uuid = { workspace = true, features = ["v4"] }
```

`crates/agent-fs-server/Cargo.toml`:

```toml
[dependencies]
agent-fs-proto = { version = "0.1.0", path = "../agent-fs-proto", features = ["openapi", "sqlx"] }
anyhow.workspace = true
async-trait = "0.1.92"
axum = "0.8.9"
base64.workspace = true
bytes.workspace = true
chrono = { workspace = true, features = ["serde"] }
ed25519-dalek = { version = "3.0.0", features = ["pkcs8", "pem"] }
figment = { version = "0.10.19", features = ["toml", "env"] }
futures.workspace = true
globset.workspace = true
hex.workspace = true
http = "1.5.0"
jsonwebtoken = { version = "11.1.0", features = ["rust_crypto"] }
metrics = "0.24.6"
metrics-exporter-prometheus = { version = "0.18.3", default-features = false }
mime_guess = "2.0.5"
object_store = { version = "0.14.2", features = ["aws"] }
opentelemetry = "0.33.1"
opentelemetry-otlp = "0.33.1"
opentelemetry_sdk = { version = "0.33.1", features = ["rt-tokio"] }
rand = "0.10.3"
regex = "1.13.1"
regex-syntax = "0.8.11"
reqwest = { workspace = true, features = ["json"] }
serde = { workspace = true, features = ["derive"] }
serde_json.workspace = true
sha2.workspace = true
sqlx = { workspace = true, features = ["runtime-tokio", "tls-rustls-ring-webpki", "postgres", "uuid", "chrono", "json", "migrate", "macros"] }
thiserror.workspace = true
tokio = { workspace = true, features = ["full"] }
tower-http = { version = "0.7.1", features = ["trace"] }
tracing.workspace = true
tracing-opentelemetry = "0.34.0"
tracing-subscriber = { version = "0.3.23", features = ["env-filter", "json"] }
utoipa = { workspace = true, features = ["axum_extras", "chrono", "uuid"] }
uuid = { workspace = true, features = ["serde", "v4"] }

[dev-dependencies]
agent-fs-client = { path = "../agent-fs-client" }
agent-fs-testkit = { path = "../agent-fs-testkit" }
figment = { version = "0.10.19", features = ["toml", "env", "test"] }
memory-stats = "1.2.0"
reqwest = { workspace = true, features = ["json", "query", "stream"] }
```

(`figment` is used by the server only, as a normal and a dev dependency of the same crate, so it stays local.)

`crates/agent-fs-mount/Cargo.toml`:

```toml
[dependencies]
agent-fs-client = { version = "0.1.0", path = "../agent-fs-client" }
agent-fs-proto = { version = "0.1.0", path = "../agent-fs-proto" }
base64.workspace = true
bytes.workspace = true
chrono.workspace = true
globset.workspace = true
hex.workspace = true
libc = "0.2.191"
serde = { workspace = true, features = ["derive"] }
serde_json.workspace = true
sha2.workspace = true
tempfile.workspace = true
tokio = { workspace = true, features = ["rt-multi-thread", "sync", "time", "fs", "macros", "signal", "io-util"] }
tokio-util = { workspace = true, features = ["io"] }
tracing.workspace = true
uuid = { workspace = true, features = ["v4"] }
```

and its dev-dependencies:

```toml
[dev-dependencies]
agent-fs-mount = { path = ".", features = ["test-seams"] }
agent-fs-testkit = { path = "../agent-fs-testkit" }
tokio = { workspace = true, features = ["full", "test-util"] }
toml.workspace = true
```

(`[target.'cfg(target_os = "linux")'.dependencies] fuser = "=0.18.0"` and `[features]` stay as they are.)

`crates/agent-fs-cli/Cargo.toml`:

```toml
[dependencies]
agent-fs-client = { version = "0.1.0", path = "../agent-fs-client" }
agent-fs-mount = { version = "0.1.0", path = "../agent-fs-mount", optional = true }
agent-fs-proto = { version = "0.1.0", path = "../agent-fs-proto" }
agent-fs-server = { version = "0.1.0", path = "../agent-fs-server" }
anyhow.workspace = true
aws-config = "1.13.0"
aws-sdk-s3 = "1.155.0"
base64.workspace = true
chrono.workspace = true
clap = { version = "4.6.7", features = ["derive", "env"] }
futures.workspace = true
serde = { workspace = true, features = ["derive"] }
serde_json.workspace = true
sqlx = { workspace = true, features = ["runtime-tokio", "postgres", "migrate"] }
tokio = { workspace = true, features = ["full"] }
tokio-util = { workspace = true, features = ["io"] }
toml = { workspace = true, optional = true }
tracing.workspace = true
```

and:

```toml
[dev-dependencies]
agent-fs-testkit = { path = "../agent-fs-testkit" }
tempfile.workspace = true
```

`crates/agent-fs-testkit/Cargo.toml`:

```toml
[dependencies]
agent-fs-client = { version = "0.1.0", path = "../agent-fs-client" }
agent-fs-proto = { version = "0.1.0", path = "../agent-fs-proto" }
agent-fs-server = { version = "0.1.0", path = "../agent-fs-server" }
reqwest = { workspace = true, features = ["json"] }
sqlx = { workspace = true, features = ["runtime-tokio", "postgres", "migrate"] }
testcontainers-modules = { version = "0.15.0", features = ["postgres", "watchdog"] }
tokio = { workspace = true, features = ["full"] }
uuid = { workspace = true, features = ["v4"] }
```

- [ ] **Step 4: Green check.** Run:

```bash
cargo metadata --format-version 1 >/dev/null
git diff --exit-code Cargo.lock
grep -nE '^(anyhow|base64|bytes|chrono|futures|globset|hex|reqwest|serde|serde_json|sha2|sqlx|tempfile|thiserror|tokio|tokio-util|toml|tracing|utoipa|uuid) = ("|\{ version)' crates/*/Cargo.toml
```

Expected: metadata succeeds with no warning about ignored `default-features`; `Cargo.lock` is unchanged (exit 0); the `grep` prints nothing (every shared dependency is now `name.workspace = true` or `name = { workspace = true, ... }`). If `Cargo.lock` changed, stop and report the diff: a moved version must equal what the lock already resolves.

- [ ] **Step 5: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo clippy --all-targets --features agent-fs-cli/mount -- -D warnings` (it builds the mount crate's non-Linux parts with the feature graph CI uses); `cargo test --workspace` (background); `docker/dev/linux-check.sh`.

- [ ] **Step 6: Spec.** Row line 112: `**Fixed** (wave 2). No `[workspace.dependencies]`; versions repeated per crate and already drifting`. Section B-49: `**Status:** fixed in wave 2 (this commit): the 20 crates.io dependencies shared by two or more crates take their version from `[workspace.dependencies]` (`uuid` unified on 1.29.0); `Cargo.lock` unchanged.`

- [ ] **Step 7: Commit.**

```bash
git add Cargo.toml crates/agent-fs-cli/Cargo.toml crates/agent-fs-client/Cargo.toml crates/agent-fs-mount/Cargo.toml crates/agent-fs-proto/Cargo.toml crates/agent-fs-server/Cargo.toml crates/agent-fs-testkit/Cargo.toml docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "build: take shared dependency versions from the workspace

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: B-48, drop the aws crates' legacy HTTP/TLS stack

`aws-sdk-s3`'s default feature `rustls` enables `aws-smithy-runtime/tls-rustls`, the legacy client on hyper 0.14 and rustls 0.21. Everything else (reqwest, object_store, and the aws crates' own `default-https-client`) uses hyper 1 and rustls 0.23. The aws crates are used only by `migrate --s3-lifecycle` (`crates/agent-fs-cli/src/lifecycle.rs`).

**Files:**
- Modify: `crates/agent-fs-cli/Cargo.toml` (the `aws-config` and `aws-sdk-s3` lines)
- Modify: `Cargo.lock` (cargo removes the legacy packages)
- Test: `crates/agent-fs-cli/tests/it/local.rs` (new test)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-48 row line 111, B-48 section line 1357)

- [ ] **Step 1: Red check.**

```bash
cargo tree -i rustls@0.21.12 --target all | head -3
cargo tree -i hyper@0.14.32 --target all | head -3
```

Expected: both print a tree (the packages are in the graph).

- [ ] **Step 2: Add the characterization test.** `migrate --s3-lifecycle` has no test. Add to `crates/agent-fs-cli/tests/it/local.rs` (it already has the `agent_fs` helper). Update the module doc comment's first line to `//! Commands that need no API server: `keys`, `migrate`.`

```rust
/// The aws client the lifecycle rule goes through reaches S3 (s3mock), reads the rules and
/// writes them; the second run reads back the rule the first one wrote.
#[tokio::test]
async fn migrate_installs_the_s3_lifecycle_rule() {
    // Starts the containers and puts the test S3 credentials in this process's environment,
    // which the child process inherits.
    let env = agent_fs_testkit::env();
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("server.toml");
    std::fs::write(
        &config,
        format!(
            "database_url = \"{database}\"\n\
             [auth]\nmode = \"none\"\n\
             [blobs]\nbackend = \"s3\"\nbucket = \"{bucket}\"\nendpoint = \"{endpoint}\"\n\
             force_path_style = true\nprefix = \"{LIFECYCLE_PREFIX}\"\n",
            database = env.app_db_url,
            bucket = env.bucket,
            endpoint = env.s3_endpoint,
        ),
    )
    .unwrap();
    let args = [
        "migrate",
        "--database-url",
        env.admin_db_url.as_str(),
        "--s3-lifecycle",
        "--config",
        config.to_str().unwrap(),
    ];
    let installed = format!(
        "lifecycle rule installed on s3://{}/{LIFECYCLE_PREFIX}/",
        env.bucket
    );

    for run in ["first", "second"] {
        let output = agent_fs(&args, &[]).await;
        assert!(output.status.success(), "{run} run: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&installed), "{run} run: {stdout}");
    }
}

/// Its own prefix, so the rule does not touch the other tests' objects.
const LIFECYCLE_PREFIX: &str = "cli-lifecycle-test";
```

Put the `const` above the test with the module's other items if `local.rs` has a constants block; otherwise right above the test. If the test process has other `AGENT_FS_*` variables set (it should not), `Config::load` merges them; the test sets every key it needs in the file.

- [ ] **Step 3: Run it against the current code.** `cargo test -p agent-fs-cli --test it local::migrate_installs_the_s3_lifecycle_rule`. Expected: PASS (it characterizes today's behaviour). If s3mock answers the lifecycle calls with an error (for example `NotImplemented`), do not weaken the test silently: report it as DONE_WITH_CONCERNS with the stderr, and change the assertion to "the command got an S3 answer" (stderr names an S3 error code, not a connect or TLS error), stating that in the report.

- [ ] **Step 4: Trim the features.** In `crates/agent-fs-cli/Cargo.toml`, replace the two aws lines:

```toml
# No default features: aws-sdk-s3's `rustls` default adds a legacy hyper 0.14 / rustls 0.21
# client next to the hyper 1 / rustls 0.23 one (`default-https-client`) everything else uses.
# aws-config keeps its other defaults, so the same credential sources work.
aws-config = { version = "1.13.0", default-features = false, features = ["behavior-version-latest", "credentials-process", "default-https-client", "rt-tokio", "sso"] }
aws-sdk-s3 = { version = "1.155.0", default-features = false, features = ["behavior-version-latest", "default-https-client", "http-1x", "rt-tokio", "sigv4a"] }
```

- [ ] **Step 5: Green check.**

```bash
cargo tree -i rustls@0.21.12 --target all
cargo tree -i hyper@0.14.32 --target all
git diff Cargo.lock | grep -E '^[-+]version' | sort | uniq -c
```

Expected: both `cargo tree` commands fail with `did not match any packages`; the lock diff only removes packages (lines starting `-version`), and any `+version` line is a package that also appears as `-version` with the same value (a moved entry). If a version goes up, stop and report.

Then run the test again: `cargo test -p agent-fs-cli --test it local::migrate_installs_the_s3_lifecycle_rule`. Expected: PASS.

- [ ] **Step 6: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background); `docker/dev/linux-check.sh` (it builds the CLI with the `mount` feature and `--locked`).

- [ ] **Step 7: Spec.** Row line 111: `**Fixed** (wave 2). `aws-sdk-s3`/`aws-config` default features pull a second HTTP/TLS stack`. Section B-48: `**Status:** fixed in wave 2 (this commit): the aws crates build without default features (keeping `default-https-client`, `credentials-process` and `sso`), so rustls 0.21, hyper 0.14 and h2 0.3 leave the graph; test `it::local::migrate_installs_the_s3_lifecycle_rule`.`

- [ ] **Step 8: Commit.**

```bash
git add crates/agent-fs-cli/Cargo.toml Cargo.lock crates/agent-fs-cli/tests/it/local.rs docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "build(cli): drop the aws crates' legacy hyper 0.14 and rustls 0.21 client

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: B-16 step 1, workspace lints

No crate declares lints, so every crate is checked with clippy's defaults only. Step 1 adds the low-noise set from the spec. Step 2 (the cast lints and `significant_drop_tightening`) is left open; see "Decisions for the controller".

**Files:**
- Modify: `Cargo.toml` (new `[workspace.lints.rust]`, `[workspace.lints.clippy]`)
- Modify: every `crates/*/Cargo.toml` (new `[lints]`)
- Modify: `crates/agent-fs-cli/src/main.rs` (crate attribute)
- Modify: `crates/agent-fs-server/tests/bench.rs` (file attribute)
- Modify: `crates/agent-fs-mount/tests/write_memory.rs:17-30` (SAFETY comments)
- Modify: `crates/agent-fs-mount/src/own_change_log.rs:137-138` (test module attribute)
- Modify: `crates/agent-fs-server/src/auth/jwt.rs:799` (test attribute)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-16 row line 79, B-16 section line 581)

- [ ] **Step 1: Add the lints.** Root `Cargo.toml`, after `[workspace.dependencies]`:

```toml
[workspace.lints.rust]
unsafe_op_in_unsafe_fn = "deny"

[workspace.lints.clippy]
undocumented_unsafe_blocks = "warn"
# Instant - Duration panics on underflow.
unchecked_time_subtraction = "warn"
dbg_macro = "deny"
todo = "deny"
# Output goes through each command's writer; the CLI crate allows it.
print_stdout = "warn"
```

(`unchecked_duration_subtraction`, the name in the spec, is renamed `unchecked_time_subtraction` in 1.99.)

At the end of each of the six `crates/*/Cargo.toml`:

```toml
[lints]
workspace = true
```

- [ ] **Step 2: Red check.** `cargo clippy --all-targets -- -D warnings`. Expected: FAIL. At `492f6e4` the hits are: `print_stdout` at `cli/src/commands/keys.rs:45`, `migrate.rs:30,34`, `token.rs:58` and `server/tests/bench.rs:347-366` (7); `unchecked_time_subtraction` in `mount/src/own_change_log.rs` tests (`:222`, `:266`, `:267`, `:280`, `:294`) and `server/src/auth/jwt.rs:805`; `undocumented_unsafe_blocks` at `mount/tests/write_memory.rs:17`, `:19`, `:28`.

- [ ] **Step 3: CLI and bench allowances.** First line of `crates/agent-fs-cli/src/main.rs` (above the `use` lines):

```rust
#![expect(clippy::print_stdout, reason = "the local commands print their one-line result")]
```

In `crates/agent-fs-server/tests/bench.rs`, after the `//!` doc comment and before `#[allow(dead_code)]`:

```rust
#![expect(clippy::print_stdout, reason = "the benchmark prints its report")]
```

(Inner attributes must come before items; a `//!` comment may precede them.)

- [ ] **Step 4: Test-only time subtraction.** In `crates/agent-fs-mount/src/own_change_log.rs`, above `mod tests {`:

```rust
#[cfg(test)]
#[expect(
    clippy::unchecked_time_subtraction,
    reason = "test instants start at or after Instant::now(), far from the clock's origin"
)]
mod tests {
```

In `crates/agent-fs-server/src/auth/jwt.rs`, on `an_on_demand_fetch_is_due_once_per_interval` (line 799):

```rust
    #[test]
    #[expect(
        clippy::unchecked_time_subtraction,
        reason = "start + interval - 1 ms cannot go below start"
    )]
    fn an_on_demand_fetch_is_due_once_per_interval() {
```

- [ ] **Step 5: SAFETY comments** in `crates/agent-fs-mount/tests/write_memory.rs`:

```rust
// SAFETY: each method forwards its arguments unchanged to `System`, so `System`'s guarantees
// hold; the counters only read `layout`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
```

```rust
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` above, which got it from `System` with this `layout`.
        unsafe { System.dealloc(ptr, layout) };
```

- [ ] **Step 6: Green check.** `cargo clippy --all-targets -- -D warnings`: PASS. `cargo clippy --all-targets --features agent-fs-cli/mount -- -D warnings`: PASS. `docker/dev/linux-check.sh`: PASS. It lints the Linux-only `runner.rs` and `adapter.rs` with the new lints; if it reports a hit there, fix it the same way (a SAFETY comment for an unsafe block, never an `allow`) and name it in the report.

- [ ] **Step 7: Checks.** `cargo fmt --all --check`; `cargo test --workspace` (background).

- [ ] **Step 8: Spec.**
  - Row line 79: the Bug cell starts `**Partly fixed** (wave 2, step 1). `.
  - Section B-16, under the heading: `**Status:** step 1 fixed in wave 2 (this commit): `[workspace.lints]` with `unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks`, `unchecked_time_subtraction` (the 1.99 name of `unchecked_duration_subtraction`), `dbg_macro`, `todo`, `print_stdout` (allowed in the CLI and the server benchmark); every crate inherits them. Step 2 is open: the cast lints and `significant_drop_tightening` (about 75 hits at 492f6e4, 20 of them guard drops in the mount's lock code, which need a mount-spec review).`

- [ ] **Step 9: Commit.**

```bash
git add Cargo.toml crates/agent-fs-cli/Cargo.toml crates/agent-fs-client/Cargo.toml crates/agent-fs-mount/Cargo.toml crates/agent-fs-proto/Cargo.toml crates/agent-fs-server/Cargo.toml crates/agent-fs-testkit/Cargo.toml crates/agent-fs-cli/src/main.rs crates/agent-fs-server/tests/bench.rs crates/agent-fs-mount/tests/write_memory.rs crates/agent-fs-mount/src/own_change_log.rs crates/agent-fs-server/src/auth/jwt.rs docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "build: add workspace lints, step 1 (unsafe, dbg, todo, stdout, time subtraction)

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: B-20, a failed testkit start is remembered, and readiness probes have a timeout

`env()` caches the environment in `OnceLock<TestEnv>`, and `OnceLock::get_or_init` does not remember a panic. When the first start fails, every later test in the binary starts a new Postgres and s3mock pair and can wait up to 180 s. The container ids are registered only after both containers start, and `wait_for_http` uses a client without a request timeout, so one hung probe can use up the whole start budget. (The spec's "Postgres leaks" half is mostly not true: testcontainers removes a container when its handle drops during unwinding.)

**Files:**
- Modify: `crates/agent-fs-testkit/src/lib.rs:38-116` (`env`, new `started`, `start_env`, `register_for_removal`), `:57-66` (`remove_containers`), `:160-169` (`wait_for_http`)
- Test: `crates/agent-fs-testkit/src/lib.rs` (new `#[cfg(test)] mod tests` at the end of the file)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-20 row line 83, B-20 section line 669)

**Interfaces:**
- Produces: `fn started<T>(cell: &OnceLock<Result<T, String>>, start: impl FnOnce() -> Result<T, String>) -> &T` (private). `pub fn env() -> &'static TestEnv` keeps its signature. Task 7 edits `set_aws_credentials`'s comment only.

- [ ] **Step 1: Write the failing test.** At the end of `crates/agent-fs-testkit/src/lib.rs`:

```rust
#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::started;

    #[test]
    fn a_failed_start_is_not_tried_again() {
        let cell = OnceLock::new();
        let attempts = AtomicU32::new(0);
        let failing_start = || {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err::<(), _>("no docker".to_owned())
        };
        for _ in 0..2 {
            let outcome = catch_unwind(AssertUnwindSafe(|| started(&cell, failing_start)));
            let message = *outcome
                .expect_err("a failed start fails the test")
                .downcast::<String>()
                .expect("a formatted panic message");
            assert!(message.contains("no docker"), "{message}");
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1, "started once");
    }
}
```

- [ ] **Step 2: Run it.** `cargo test -p agent-fs-testkit --lib a_failed_start_is_not_tried_again`. Expected: FAIL to compile (`started` is not defined).

- [ ] **Step 3: Implement.** Replace the `ENV` static, `env()` and the readiness probe; keep `start_postgres`, `start_s3_mock`, `migrate_and_create_app_role` as they are.

Constants (next to `S3_READY_POLL_INTERVAL`):

```rust
/// One readiness probe may not use up the whole start-up budget.
const S3_READY_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
```

Statics:

```rust
static ENV: OnceLock<Result<TestEnv, String>> = OnceLock::new();
```

`remove_containers` returns early when there is nothing to remove (it is now registered before any container starts):

```rust
extern "C" fn remove_containers() {
    let ids = CONTAINER_IDS
        .lock()
        .map(|ids| ids.clone())
        .unwrap_or_default();
    if ids.is_empty() {
        return;
    }
    let _ = Command::new("docker")
        .args(["rm", "--force", "--volumes"])
        .args(&ids)
        .output();
}
```

`env` and its helpers:

```rust
/// Containers live on a dedicated thread with its own runtime, so every `#[tokio::test]`
/// runtime can share them safely. They are removed by `remove_containers` on exit.
pub fn env() -> &'static TestEnv {
    started(&ENV, start_env)
}

/// `OnceLock::get_or_init` does not remember a panic, so a failed start is kept as an `Err`:
/// every later test fails at once instead of starting its own containers.
fn started<T>(
    cell: &OnceLock<Result<T, String>>,
    start: impl FnOnce() -> Result<T, String>,
) -> &T {
    match cell.get_or_init(start) {
        Ok(value) => value,
        Err(reason) => panic!("test environment did not start: {reason}"),
    }
}

fn start_env() -> Result<TestEnv, String> {
    set_aws_credentials();
    // Registered before anything starts, so a container that starts is removed even when
    // the next one fails.
    // SAFETY: `remove_containers` is a plain `extern "C" fn` with no captured state.
    unsafe { atexit(remove_containers) };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async move {
            let postgres = start_postgres().await;
            register_for_removal(postgres.id());
            let s3 = start_s3_mock().await;
            register_for_removal(s3.id());
            let postgres_port = postgres
                .get_host_port_ipv4(POSTGRES_PORT)
                .await
                .expect("pg port");
            let s3_port = s3.get_host_port_ipv4(S3_MOCK_PORT).await.expect("s3 port");
            let s3_endpoint = format!("http://127.0.0.1:{s3_port}");
            wait_for_http(&s3_endpoint).await;

            let admin_db_url = format!(
                "postgres://{POSTGRES_ADMIN_CREDENTIAL}:{POSTGRES_ADMIN_CREDENTIAL}@127.0.0.1:{postgres_port}/postgres"
            );
            migrate_and_create_app_role(&admin_db_url).await;

            sender
                .send(TestEnv {
                    app_db_url: format!(
                        "postgres://{APP_ROLE}:{APP_ROLE_PASSWORD}@127.0.0.1:{postgres_port}/postgres"
                    ),
                    admin_db_url,
                    s3_endpoint,
                    bucket: BUCKET.to_owned(),
                })
                .expect("send env");
            let _keep_alive = (postgres, s3);
            std::future::pending::<()>().await;
        });
    });
    receiver
        .recv_timeout(ENV_START_TIMEOUT)
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => format!("no answer within {ENV_START_TIMEOUT:?}"),
            RecvTimeoutError::Disconnected => {
                "the start-up thread panicked; its message is printed above".to_owned()
            }
        })
}

fn register_for_removal(id: &str) {
    CONTAINER_IDS.lock().unwrap().push(id.to_owned());
}
```

Add `use std::sync::mpsc::RecvTimeoutError;` to the imports.

`wait_for_http`:

```rust
async fn wait_for_http(url: &str) {
    let client = reqwest::Client::builder()
        .timeout(S3_READY_REQUEST_TIMEOUT)
        .build()
        .expect("the readiness client builds");
    for _ in 0..S3_READY_ATTEMPTS {
        if client.get(url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(S3_READY_POLL_INTERVAL).await;
    }
    panic!("{url} did not become ready");
}
```

- [ ] **Step 4: Run it.** `cargo test -p agent-fs-testkit --lib a_failed_start_is_not_tried_again`. Expected: PASS.

- [ ] **Step 5: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background; it proves the normal start path, since every integration test binary calls `env()`).

- [ ] **Step 6: Spec.** Row line 83: the Bug cell starts `**Fixed** (wave 2). `. Section B-20: `**Status:** fixed in wave 2 (this commit): a failed start is cached as an `Err` and later tests fail at once; container ids are registered as each container starts, with `atexit` installed first; readiness probes time out after 2 s; test `tests::a_failed_start_is_not_tried_again` (testkit lib).`

- [ ] **Step 7: Commit.**

```bash
git add crates/agent-fs-testkit/src/lib.rs docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "test(testkit): remember a failed start and bound each readiness probe

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: B-45, true `set_var` SAFETY comments, and no `set_var` in the jwt test

`std::env::set_var` is undefined behaviour while any other thread reads or writes any environment variable (glibc `getenv` is not synchronized with it), not only readers of the same name. Both comments claim a narrower invariant. libtest runs tests on parallel threads, which read the environment through reqwest, aws and tracing set-up.

**Files:**
- Modify: `crates/agent-fs-testkit/src/lib.rs` (`set_aws_credentials`, `:118-125` at `492f6e4`)
- Modify: `crates/agent-fs-server/src/auth/jwt.rs:384-392` (`read_secret_env`, new `secret_from_var`), `:692-713` (the test)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-45 row line 108, B-45 section line 1284)

- [ ] **Step 1: Rewrite the jwt test first.** Replace `a_non_utf8_hs256_secret_is_rejected_without_echoing_it` (`#[cfg(unix)] #[tokio::test] async fn ...`, lines 692-713) with:

```rust
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_hs256_secret_is_rejected_without_echoing_it() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let value = Err(std::env::VarError::NotUnicode(OsString::from_vec(
            b"do-not-print-me-\xff".to_vec(),
        )));
        let error = secret_from_var("AGENT_FS_TEST_HS256_SECRET", value)
            .expect_err("a non-UTF-8 secret is rejected");
        let message = format!("{error:#} {error:?}");
        assert!(!message.contains("do-not-print-me"), "{message}");
        assert!(message.contains("not valid UTF-8"), "{message}");
    }
```

- [ ] **Step 2: Run it.** `cargo test -p agent-fs-server --lib a_non_utf8_hs256_secret`. Expected: FAIL to compile (`secret_from_var` is not defined).

- [ ] **Step 3: Split the mapping from the read.** Replace `read_secret_env` (lines 384-392):

```rust
fn read_secret_env(name: &str) -> anyhow::Result<String> {
    secret_from_var(name, std::env::var(name))
}

/// `VarError::NotUnicode` displays the value, so the error is rebuilt without it.
fn secret_from_var(
    name: &str,
    value: Result<String, std::env::VarError>,
) -> anyhow::Result<String> {
    value.map_err(|error| match error {
        std::env::VarError::NotPresent => anyhow::anyhow!("environment variable {name} is not set"),
        std::env::VarError::NotUnicode(_) => {
            anyhow::anyhow!("environment variable {name} is not valid UTF-8")
        }
    })
}
```

- [ ] **Step 4: Run it.** `cargo test -p agent-fs-server --lib a_non_utf8_hs256_secret`. Expected: PASS. Then `grep -n 'set_var' crates/agent-fs-server/src/auth/jwt.rs`: no output.

- [ ] **Step 5: Testkit comment.** `set_aws_credentials` becomes (code unchanged, comment rewritten):

```rust
fn set_aws_credentials() {
    // SAFETY: not guaranteed. `set_var` is undefined behaviour while another thread reads or
    // writes any environment variable, and this runs inside the first test that needs the
    // environment while libtest may run other tests. Accepted in test code: it runs once,
    // before this process builds an S3 client, and the risk is a rare crash of a test run.
    // Passing the credentials explicitly needs a test-only seam in the server's
    // `S3BlobStore`, which reads them through `AmazonS3Builder::from_env`.
    unsafe {
        std::env::set_var("AWS_ACCESS_KEY_ID", AWS_TEST_CREDENTIAL);
        std::env::set_var("AWS_SECRET_ACCESS_KEY", AWS_TEST_CREDENTIAL);
        std::env::set_var("AWS_REGION", AWS_TEST_REGION);
    }
}
```

- [ ] **Step 6: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background).

- [ ] **Step 7: Spec.** Row line 108: the Bug cell starts `**Fixed** (wave 2). `. Section B-45: `**Status:** fixed in wave 2 (this commit): the testkit comment states the real invariant and why it is accepted; the jwt test checks the `VarError` mapping (`secret_from_var`) without touching the process environment; test `auth::jwt::tests::a_non_utf8_hs256_secret_is_rejected_without_echoing_it`.`

- [ ] **Step 8: Commit.**

```bash
git add crates/agent-fs-testkit/src/lib.rs crates/agent-fs-server/src/auth/jwt.rs docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "test: state the real set_var invariant and drop set_var from the jwt test

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: B-47, the server image runs as a non-root user, and a narrower build context

The `server` stage has no `USER`, so `agent-fs serve` runs as uid 0. `.dockerignore` lists only `target`, so `COPY . .` sends `.git`, `.claude`, `.agents`, `.superpowers`, `dev-keys/` (local issuer keys) and the docs into the build stage: any doc edit invalidates the layer, and local keys sit in the build cache. The `mount` stage stays root: FUSE needs `SYS_ADMIN`.

The playground `keys` service runs the server image to write the key pair into a host bind mount; a non-root user cannot write there, so that service runs as `0:0`. The server itself only reads `/keys/issuer.pub` (written with mode 0644 by `keys generate`).

**Files:**
- Modify: `Dockerfile:22-27` (server stage)
- Modify: `.dockerignore`
- Modify: `docker/playground/docker-compose.yaml:40-44` (`keys` service)
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (B-47 row line 110, B-47 section line 1331)

- [ ] **Step 1: Red check.**

```bash
docker compose -p agent-fs-wave2-check -f docker/playground/docker-compose.yaml build agent-fs
docker run --rm --entrypoint id agent-fs-playground/server -u
```

Expected: `0`. (The build takes several minutes the first time; run it in the background and wait for the notice.)

- [ ] **Step 2: Server stage.** In `Dockerfile`, the `server` stage becomes:

```dockerfile
FROM debian:bookworm-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home agentfs
COPY --from=build /agent-fs /usr/local/bin/agent-fs
# `serve` needs no privileges. The mount stage stays root: FUSE needs SYS_ADMIN.
USER agentfs
EXPOSE 7070
ENTRYPOINT ["agent-fs"]
CMD ["serve"]
```

- [ ] **Step 3: Build context.** `.dockerignore` becomes:

```
target
.git
.claude
.agents
.superpowers
dev-keys
docs
docker/*/tests
**/.data
```

(The build needs `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `crates/` and `migrations/`, which `sqlx::migrate!` embeds; none is excluded. No crate has a `build.rs` or an `include_str!` outside its own tree.)

- [ ] **Step 4: Playground `keys` service.** In `docker/playground/docker-compose.yaml`:

```yaml
  # The token issuer's key pair, generated once into .data/keys on the host. The server image
  # runs as a non-root user, which cannot write into the host directory, so this one runs as
  # root.
  keys:
    <<: *server-build
    user: "0:0"
    entrypoint: ["sh", "-c", "[ -f /keys/issuer.pub ] || agent-fs keys generate --out /keys"]
    command: []
    volumes: ["./.data/keys:/keys"]
```

- [ ] **Step 5: Green check.** In the background, then wait:

```bash
docker compose -p agent-fs-wave2-check -f docker/playground/docker-compose.yaml build agent-fs box
```

Then:

```bash
docker run --rm --entrypoint id agent-fs-playground/server -u
docker compose -p agent-fs-wave2-check -f docker/playground/docker-compose.yaml run --rm --no-deps --entrypoint sh keys -c 'id -u && touch /keys/.write-check && rm /keys/.write-check && echo writable'
docker build -q --target build -t agent-fs-wave2-context .
docker run --rm --entrypoint sh agent-fs-wave2-context -c 'cd /src && for p in .git .claude .agents .superpowers dev-keys docs docker/mount-e2e/tests; do [ -e "$p" ] && echo "present: $p"; done; echo checked'
docker image rm agent-fs-wave2-context
docker compose -p agent-fs-wave2-check -f docker/playground/docker-compose.yaml down -v
```

Expected: `10001`; then `0` and `writable`; then only `checked` (no `present:` line). The build stage reuses the cache of the compose build. `down -v` removes the check project's containers and volumes; the images stay (they are the playground's tagged images).

- [ ] **Step 6: Checks.** The mount e2e in Task 9 runs the server image (migrate and serve as uid 10001) end to end. No cargo change in this task, so no `cargo test` is needed.

- [ ] **Step 7: Spec.** Row line 110: the Bug cell starts `**Fixed** (wave 2). `. Section B-47: `**Status:** fixed in wave 2 (this commit): the server stage runs as `agentfs` (uid 10001); `.dockerignore` keeps `.git`, `.claude`, `.agents`, `.superpowers`, `dev-keys`, `docs`, `docker/*/tests` and `**/.data` out of the context; the playground `keys` service runs as `0:0`; checked with `id -u`, a write probe and a listing of the build stage, and the mount e2e (Task 9).`

- [ ] **Step 8: Commit.**

```bash
git add Dockerfile .dockerignore docker/playground/docker-compose.yaml docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "build(docker): run the server image as a non-root user and narrow the build context

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9: full checks, the mount e2e, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-agent-fs-open-bugs.md` (intro line 3, Summary table lines 13-19, the `(this commit)` markers)

- [ ] **Step 1: Host checks.** `cargo fmt --all --check`; `cargo clippy --locked --all-targets -- -D warnings`; `cargo clippy --locked --all-targets --features agent-fs-cli/mount -- -D warnings`; `cargo test --locked --workspace` (background; wait for the notice).
- [ ] **Step 2: Linux checks.** `docker/dev/linux-check.sh`.
- [ ] **Step 3: Mount e2e, once.** It builds both images from the pinned `rust:1.99.1-bookworm` with the new `.dockerignore`, and runs the server as uid 10001. In the background (about 15 min):

```bash
docker/mount-e2e/run.sh > target/wave2-e2e.log 2>&1
```

Expected: exit 0 (pytest, the SIGTERM check, fsx, pjdfstest against `known-pjdfstest-failures.txt`). If it fails, read the log, fix it in the task that caused it (a new commit), and run this step again.

- [ ] **Step 4: Fill in the hashes.** For each `(this commit)` in the spec, find the commit with `git log --oneline 492f6e4..HEAD -- docs/specs/2026-11-08-agent-fs-open-bugs.md` and the task's commit subject, and replace it with `(<short hash>)`. `grep -c '(this commit)' docs/specs/2026-11-08-agent-fs-open-bugs.md` then prints `0`.
- [ ] **Step 5: Summary.** In the open-bugs spec:
  - line 3: replace `wave 1 fixed X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39 and B-42, and one is mostly not a bug (B-34); the rest are open.` with `wave 1 fixed X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39 and B-42, wave 2 fixed B-20, B-45, B-46, B-47, B-48, B-49 and B-50 and step 1 of B-16, and two are closed by owner decision (B-34, B-51); the rest are open.`
  - Summary table (the column "Not a bug" becomes "Closed (decision)"; B-51 moves there from Open, B-16 stays open):

```markdown
| Group | Count | Open | Fixed | Closed (decision) |
|---|---|---|---|---|
| B: first-pass bugs, medium | 15 | 14 | 1 (B-13) | 0 |
| B: first-pass bugs, low | 36 | 20 | 14 (B-24, B-17, B-23, B-29, B-30, B-39, B-42, B-20, B-45, B-46, B-47, B-48, B-49, B-50) | 2 (B-34, B-51) |
| H: held fixes | 2 | 2 | 0 | 0 |
| X: other known bugs | 8 | 5 | 3 (X-4, X-1, X-3) | 0 |
| Total | 61 | 41 | 18 | 2 |
```

  B-51 is in the low group (row line 114). Its row's Bug cell starts `**Closed** (owner decision). ` and its section gets `**Status:** closed by owner decision (2026-11-08): a poisoned lock means a bug and fails loudly; no `parking_lot`.` (wave 1 left both out). If any wave 2 bug ended "closed" instead of "fixed" (for example B-48), adjust the row and say so in the report.
- [ ] **Step 6: Commit.**

```bash
git add docs/specs/2026-11-08-agent-fs-open-bugs.md
git commit -m "docs(specs): open bugs summary after wave 2

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

- [ ] **Step 7: Report.** `git log --oneline 492f6e4..HEAD` (the plan commit plus 9 task commits), the e2e result from Step 3, and every decision taken on the way. Do not push or open the PR.
