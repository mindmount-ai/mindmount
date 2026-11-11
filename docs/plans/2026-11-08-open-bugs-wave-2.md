# Open bugs, wave 2 (workspace and CI) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the eight wave 2 items of the open-bugs spec: the toolchain pin (B-46), `--locked` in CI (B-50), shared dependency versions (B-49), the second HTTP/TLS stack (B-48), workspace lints (B-16, step 1 and the cast lints of step 2), the testkit start-up (B-20), the `set_var` SAFETY comments (B-45) and the server image user and build context (B-47). No wire, API, config or CLI output change.

**Architecture:**
- One task per bug. Manifest work goes first, in the order that keeps each diff small: B-46 adds `rust-version` to every manifest, B-49 rewrites the dependency tables, B-48 trims the CLI's aws features, and B-16 adds `[lints]` to the manifests B-49 left, then its cast lints and their fixes. Then test code (B-20 before B-45: both edit `testkit/src/lib.rs`), then Docker (B-47). The last task runs every check, the mount e2e once (it builds both images, so it proves B-46 and B-47), and the spec summary.
- Most items are build and CI configuration. They have no test that can fail before the fix; each task states its red and green check (a command that shows the old state, then the new one). B-16 has a failing clippy run, B-20 a test that fails on today's behaviour, and B-45 a `grep` that finds `set_var` in the jwt test.

**Tech Stack:** Rust 2024, Cargo workspaces (`[workspace.dependencies]`, `[workspace.lints]`), GitHub Actions, Docker (multi-stage `Dockerfile`, compose), testcontainers through `mindmount-testkit`.

**Spec:** `docs/specs/2026-11-08-mindmount-open-bugs.md` (sections "Owner decisions", "Waves", "Rules for every fix", and the evidence sections of B-16, B-20, B-45, B-46, B-47, B-48, B-49, B-50)

## Global Constraints

- **No wire or API change.** Status codes, JSON shapes, header names, config keys, `MINDMOUNT_*` env vars, CLI output and the OpenAPI document stay as they are. No task touches a handler, a wire type or `Config`.
- **Owner decision B-46:** pin Rust 1.99.1 (`rust-toolchain.toml`, CI, Dockerfiles, `linux-check.sh`) and set `rust-version = "1.99"`.
- **Every fix starts with a check that fails before it** (spec, "Rules for every fix"). For build and CI configuration (B-46, B-47, B-48, B-49, B-50) the task names a command whose output shows the bug before the change and its absence after. B-16 has a failing clippy run, B-20 a failing test, B-45 a `grep`. A compile error ("function not defined") never counts as the red step.
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the task's own test filter while working, then `cargo test --workspace` before the commit (needs Docker: testcontainers);
  - for a change to a manifest, a lint, the CLI or the mount crate, also `docker/dev/linux-check.sh` (Linux-only `runner.rs`, `adapter.rs` and the CLI's `mount` feature build only there).
- **Valid cargo commands only.** `cargo test` takes one test-name filter. To run two filters, run two commands. Example: `cargo test -p mindmount-testkit --lib started` and, separately, `cargo test -p mindmount-server --lib a_non_utf8_hs256_secret`.
- **Never run two `cargo test` at once.** Run long commands in the background and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f ...`.
- **One heavy command at a time.** The host is Linux aarch64 with 2 cores and 3 GB RAM. Never overlap `cargo test`, `cargo clippy`, `docker/dev/linux-check.sh`, a Docker build or the mount e2e: two at once can run out of memory. Where a step says "(background)", wait for its completion notice before the next check starts. linux-check.sh runs `cargo test` itself.
- **The host is Linux.** Linux-only code (`mount/src/runner.rs`, `mount/src/adapter.rs`, the CLI's `mount` feature) builds natively here: `cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings` lints it on the host. `linux-check.sh` still runs, because CI and the Docker builds use it.
- **Never mount on the host.** Mount code runs only in `linux-check.sh`, `docker/mount-e2e/run.sh` and the playground.
- **Docker hygiene:** throwaway compose projects (`-p <name>`), each ended with `down -v`. Never a global `docker system prune` or `volume prune`.
- **No new dependencies.** Tasks only move, trim or unify what the manifests already list. `Cargo.lock` may lose packages (B-48) but no package may change version except as a task says.
- **Spec tables:** each fix task marks its bug in the table row of `docs/specs/2026-11-08-mindmount-open-bugs.md` (lines 79-113) in the same commit: the "Bug" cell starts with `**Fixed** (wave 2). ` and the evidence section gets a `**Status:**` line right under its heading, like wave 1's B-17:

  ```markdown
  **Status:** fixed in wave 2 (<short hash>): <one sentence>; <test or check>.
  ```

  The commit cannot name its own hash. Write `(this commit)` in the Status line; Task 10 replaces each `(this commit)` with the short hash.
- **House style:** match the surrounding code; comments only for a non-obvious why; named constants; doc comments state the rule and its reason.
- **Commits:**
  - message `<type>(<scope>): <what changed>` in plain words, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `TASK.md`, `skills-lock.json` that are not ours);
  - commit on branch `fix/open-bugs-wave-2` (HEAD at the start: the two commits that add and then revise this plan, on top of `492f6e4`);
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
| 6 | B-16 step 2 (cast lints) | cast lints, `try_from` | clippy fails with the cast lints, then passes |
| 7 | B-20 | testkit start-up | `mindmount-testkit` lib test `tests::a_failed_start_is_not_tried_again` (fails on today's behaviour first) |
| 8 | B-45 | SAFETY comments, jwt secret seam | `grep set_var` in `jwt.rs`; tests `a_non_utf8_hs256_secret_is_rejected_without_echoing_it` and `an_unset_hs256_secret_env_is_named` |
| 9 | B-47 | server image user, `.dockerignore`, playground `keys` | `grep '^USER' Dockerfile`; `id -u` in the image; build-stage listing; playground up |
| 10 | all | full checks, mount e2e, spec summary | none |

## Decisions for the controller

- **B-16 does step 1 and the cast lints of step 2; `significant_drop_tightening` stays open.** The spec stages B-16: step 1 (S) is the low-noise set; step 2 (M) is the cast lints and `significant_drop_tightening`.
  - Task 5 does step 1. Task 6 adds `cast_possible_truncation`, `cast_sign_loss` and `cast_possible_wrap`. A clippy run at `bcd0280` (code as `492f6e4`, with `--features mindmount-cli/mount` on this Linux host) gives 54 cast hits: `mindmount-mount` 41 (11 in production code, 30 in tests), `mindmount-server` 13 (2 in production code, 11 in tests), none in the other crates or in the Linux-only code.
  - `significant_drop_tightening` (about 20 hits in the mount's lock code: `core/file_table.rs`, `core/namespace.rs`, `core/write/`, `locks.rs`) is deferred, for two reasons. Moving guard drops there changes how long mount locks are held, which the mount spec governs; that is not a workspace chore. And it is a nursery lint, with known false positives.
  - B-16's row becomes `**Partly fixed** (wave 2: steps 1 and the cast lints of step 2).` and B-16 stays open, with `significant_drop_tightening` named as what is left.
- **B-16's "zero-noise" set is not zero today.** At `492f6e4`:
  - `unchecked_time_subtraction` is the current name of the spec's `unchecked_duration_subtraction` (it also lints `Duration - Duration`); it has 9 hits, all in test code (`mount/src/own_change_log.rs` tests, `server/src/auth/jwt.rs` test at `:805`). Production code has none. Fixed with a scoped `#[expect(..., reason = ...)]` on the two test scopes, so the lint still guards production code and fails if the test code stops needing it.
  - `print_stdout` has 4 hits in the CLI (allowed for the whole CLI, as the spec says) and 7 in `server/tests/bench.rs` (the benchmark prints its report; allowed in that file).
  - `undocumented_unsafe_blocks` has 3 hits in `mount/tests/write_memory.rs` (the spec counted 1); all three get SAFETY comments.
  - `[lints] workspace = true` in a crate cannot be combined with crate-level `[lints.clippy]` entries, so the CLI and bench allowances are crate or file attributes.
- **B-48 is fixable; it is not closed.** A trial build at `492f6e4` with the feature sets in Task 4 removed `rustls 0.21.12` and `hyper 0.14.32` from the graph and `cargo check -p mindmount-cli` passed. The trial kept `credentials-process` and `sso` from `aws-config`'s defaults, so `migrate --s3-lifecycle` still accepts the same credential sources (profiles with `credential_process` or SSO). `aws-config`'s defaults (`default-https-client`, `rt-tokio`, `credentials-process`, `sso`) hold no legacy feature, so its line stays unchanged; only `aws-sdk-s3` drops its `rustls` default.
- **B-48 changes no runtime path.** `lifecycle.rs` passes `BehaviorVersion::latest()`, and for that version `aws-smithy-runtime` (`src/client/defaults.rs:113-137`) already picks the `default-https-client` (hyper 1, rustls 0.23) over the legacy connector. The legacy client is compiled today but never used; the trim removes dead code, not the TLS stack in use.
- **B-48 test is a characterization test.** No test can fail before a dependency trim. `migrate --s3-lifecycle` against the testkit's s3mock had no test at all; the new one passes before and after the trim and proves the trimmed HTTP client still talks to S3. The red check is `cargo tree -i rustls@0.21.12`.
- **B-49 scope:** only crates.io dependencies used by two or more crates move to `[workspace.dependencies]`. Single-crate dependencies and the internal `path` dependencies stay where they are (YAGNI). Workspace entries carry versions only; features stay per crate. `uuid` is unified on `1.29.0` (the lockfile already resolves one `uuid`, so `Cargo.lock` does not change).
- **B-49 sqlx:** `mindmount-proto` needs `sqlx` without default features, and a member cannot turn default features off on a workspace dependency that has them on. So the workspace entry is `default-features = false`, and the server, CLI and testkit list their features. The default set is `any`, `macros`, `migrate`, `json`; the server already lists `macros`, `migrate`, `json`, and nothing uses `any` (`grep -rn 'sqlx::any\|AnyPool' crates` is empty). The CLI and testkit list `runtime-tokio`, `postgres`, `migrate` as today.
- **B-45 default from the spec:** fix the testkit comment (it states the true invariant, and why it is accepted), and remove the jwt test's `set_var` by testing the `VarError` mapping directly. Passing the S3 credentials explicitly needs a test-only seam in the server's `S3BlobStore` (`AmazonS3Builder::from_env()`), which the spec does not ask for.
- **B-46 also fixes a slip in the spec.** B-46's "Verified" paragraph (spec line 1316) begins with H-2's owner decision ("links into the host are not supported..."). Task 1 replaces it with B-46's own decision.
- **B-47 check uses the playground images.** The build overwrites the local `mindmount-playground/server` and `/mount` image tags with this branch's build, as `up --build` would. The keys check writes and deletes one probe file in `docker/playground/.data/keys`; it does not touch existing keys. The playground smoke test runs as its own project (`-p mindmount-wave2-check`); it needs host port 5555, so if that port is taken (for example by the user's own playground), the task stops and reports instead of touching that project.
- **Summary:** Task 10 also fixes a wave 1 leftover: B-51 was closed by owner decision but the Summary still counts it open. The "Not a bug" column becomes "Closed (decision)" and counts B-34 and B-51.

## Flagged as dangerous

- **B-16 step 2, `significant_drop_tightening` in the mount.** It moves lock guard drops in the mount's lock code, which changes how long mount locks are held; the mount spec governs that. It is also a nursery lint (known false positives). It is not in this wave (see the first decision above).
- **B-16 cast lints (Task 6) can change behaviour at the edges:** a `try_from` turns a silent wrap into an error. That is the point, and only out-of-range values take the new path; no in-range value changes. Nothing else in wave 2 is dangerous: no data migration, no mount lock-order change, no loosened auth (B-45 changes a test only), no irreversible operation, and every owner choice the wave needs (B-46) is made.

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
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-46 row line 109, B-46 section lines 1312-1316)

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
git add rust-toolchain.toml .github/workflows/ci.yml Dockerfile docker/dev/linux-check.sh Cargo.toml crates/mindmount-cli/Cargo.toml crates/mindmount-client/Cargo.toml crates/mindmount-mount/Cargo.toml crates/mindmount-proto/Cargo.toml crates/mindmount-server/Cargo.toml crates/mindmount-testkit/Cargo.toml docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "build(workspace): pin Rust 1.99.1 and declare rust-version 1.99

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: B-50, `--locked` on every CI cargo build

The `Dockerfile` and `linux-check.sh` build with `--locked`; CI does not, so a stale `Cargo.lock` passes CI (cargo updates it silently) and then fails the Docker build. Four commands, not three.

**Files:**
- Modify: `.github/workflows/ci.yml` (the Clippy, Clippy (mount feature), Test and Test (mount feature) steps)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-50 row line 113, B-50 section line 1398)

- [ ] **Step 1: Red check.** `grep -n 'run: cargo' .github/workflows/ci.yml`. Expected: five lines; four (`clippy` twice, `test` twice) without `--locked`. `cargo fmt` needs none.

- [ ] **Step 2: Add `--locked`.** The four `run:` lines become:

```yaml
        run: cargo clippy --locked --all-targets -- -D warnings
```

```yaml
        run: cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings
```

```yaml
        run: cargo test --locked --workspace
```

```yaml
        run: cargo test --locked -p mindmount-cli --features mount --bin mindmount
```

- [ ] **Step 3: Green check.** `grep -n 'run: cargo' .github/workflows/ci.yml`: every `clippy` and `test` line has `--locked`. Then run `cargo clippy --locked --all-targets -- -D warnings` on the host. Expected: passes, so the committed `Cargo.lock` is current.

- [ ] **Step 4: Spec.** Row line 113: `**Fixed** (wave 2). CI builds without `--locked` (four cargo commands)`. Section B-50: `**Status:** fixed in wave 2 (this commit): the four CI cargo commands use `--locked`; checked by `grep` and a `--locked` clippy run.`

- [ ] **Step 5: Commit.**

```bash
git add .github/workflows/ci.yml docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "ci(github): build and test with --locked

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: B-49, shared dependency versions in `[workspace.dependencies]`

Versions repeat in two to six manifests and already drift (`uuid` 1.28.0 in proto and server, 1.29.0 in client, mount and testkit). A forgotten bump of, say, `sqlx` in one crate would put two sqlx versions in the graph and break the types at the testkit/server boundary.

**Files:**
- Modify: `Cargo.toml` (new `[workspace.dependencies]`)
- Modify: every `crates/*/Cargo.toml`
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-49 row line 112, B-49 section line 1381)

**Interfaces:**
- Consumes: Task 1's `rust-version.workspace = true` lines (keep them).
- Produces: the manifests below; Task 4 edits the CLI's `aws-sdk-s3` line, Task 5 appends `[lints]`.

- [ ] **Step 1: Red check.** Run (the names are the 20 shared dependencies of Step 2):

```bash
grep -nE '^(anyhow|base64|bytes|chrono|futures|globset|hex|reqwest|serde|serde_json|sha2|sqlx|tempfile|thiserror|tokio|tokio-util|toml|tracing|utoipa|uuid) = ("|\{ version)' crates/*/Cargo.toml
```

Expected: 63 lines, each with its own version; `uuid` with both `1.28.0` and `1.29.0`.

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
# Off here because mindmount-proto needs it off, and a member cannot turn defaults back off.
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

`crates/mindmount-proto/Cargo.toml`:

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

`crates/mindmount-client/Cargo.toml`:

```toml
[dependencies]
mindmount-proto = { version = "0.1.0", path = "../mindmount-proto" }
bytes.workspace = true
reqwest = { workspace = true, features = ["json", "query", "stream"] }
serde.workspace = true
serde_json.workspace = true
thiserror.workspace = true
tokio = { workspace = true, features = ["time"] }
uuid = { workspace = true, features = ["v4"] }
```

`crates/mindmount-server/Cargo.toml`:

```toml
[dependencies]
mindmount-proto = { version = "0.1.0", path = "../mindmount-proto", features = ["openapi", "sqlx"] }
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
mindmount-client = { path = "../mindmount-client" }
mindmount-testkit = { path = "../mindmount-testkit" }
figment = { version = "0.10.19", features = ["toml", "env", "test"] }
memory-stats = "1.2.0"
reqwest = { workspace = true, features = ["json", "query", "stream"] }
```

(`figment` is used by the server only, as a normal and a dev dependency of the same crate, so it stays local.)

`crates/mindmount-mount/Cargo.toml`:

```toml
[dependencies]
mindmount-client = { version = "0.1.0", path = "../mindmount-client" }
mindmount-proto = { version = "0.1.0", path = "../mindmount-proto" }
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
mindmount-mount = { path = ".", features = ["test-seams"] }
mindmount-testkit = { path = "../mindmount-testkit" }
tokio = { workspace = true, features = ["full", "test-util"] }
toml.workspace = true
```

(`[target.'cfg(target_os = "linux")'.dependencies] fuser = "=0.18.0"` and `[features]` stay as they are.)

`crates/mindmount-cli/Cargo.toml`:

```toml
[dependencies]
mindmount-client = { version = "0.1.0", path = "../mindmount-client" }
mindmount-mount = { version = "0.1.0", path = "../mindmount-mount", optional = true }
mindmount-proto = { version = "0.1.0", path = "../mindmount-proto" }
mindmount-server = { version = "0.1.0", path = "../mindmount-server" }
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
mindmount-testkit = { path = "../mindmount-testkit" }
tempfile.workspace = true
```

`crates/mindmount-testkit/Cargo.toml`:

```toml
[dependencies]
mindmount-client = { version = "0.1.0", path = "../mindmount-client" }
mindmount-proto = { version = "0.1.0", path = "../mindmount-proto" }
mindmount-server = { version = "0.1.0", path = "../mindmount-server" }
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

- [ ] **Step 5: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings` (on this Linux host it also lints the Linux-only mount code, with the feature graph CI uses); `cargo test --workspace` (background; wait for its notice); then `docker/dev/linux-check.sh`.

- [ ] **Step 6: Spec.** Row line 112: `**Fixed** (wave 2). No `[workspace.dependencies]`; versions repeated per crate and already drifting`. Section B-49: `**Status:** fixed in wave 2 (this commit): the 20 crates.io dependencies shared by two or more crates take their version from `[workspace.dependencies]` (`uuid` unified on 1.29.0); `Cargo.lock` unchanged.`

- [ ] **Step 7: Commit.**

```bash
git add Cargo.toml crates/mindmount-cli/Cargo.toml crates/mindmount-client/Cargo.toml crates/mindmount-mount/Cargo.toml crates/mindmount-proto/Cargo.toml crates/mindmount-server/Cargo.toml crates/mindmount-testkit/Cargo.toml docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "build(workspace): take shared dependency versions from the workspace

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: B-48, drop the aws crates' legacy HTTP/TLS stack

`aws-sdk-s3`'s default feature `rustls` enables `aws-smithy-runtime/tls-rustls`, the legacy client on hyper 0.14 and rustls 0.21. Everything else (reqwest, object_store, and the aws crates' own `default-https-client`) uses hyper 1 and rustls 0.23. The aws crates are used only by `migrate --s3-lifecycle` (`crates/mindmount-cli/src/lifecycle.rs`).

**Files:**
- Modify: `crates/mindmount-cli/Cargo.toml` (the `aws-sdk-s3` line; `aws-config` stays as it is)
- Modify: `Cargo.lock` (cargo removes the legacy packages)
- Test: `crates/mindmount-cli/tests/it/local.rs` (new test)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-48 row line 111, B-48 section line 1357)

- [ ] **Step 1: Red check.**

```bash
cargo tree -i rustls@0.21.12 --target all | head -3
cargo tree -i hyper@0.14.32 --target all | head -3
```

Expected: both print a tree (the packages are in the graph).

- [ ] **Step 2: Add the characterization test.** `migrate --s3-lifecycle` has no test. Add to `crates/mindmount-cli/tests/it/local.rs` (it already has the `mindmount` helper). Update the module doc comment's first line to `//! Commands that need no API server: `keys`, `migrate`.`

```rust
/// Its own prefix, so the rule does not touch the other tests' objects.
const LIFECYCLE_PREFIX: &str = "cli-lifecycle-test";

/// The aws client the lifecycle rule goes through reaches S3 (s3mock), reads the rules and
/// writes them; the second run reads back the rule the first one wrote.
#[tokio::test]
async fn migrate_installs_the_s3_lifecycle_rule() {
    // Starts the containers and puts the test S3 credentials in this process's environment,
    // which the child process inherits.
    let env = mindmount_testkit::env();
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
        let output = mindmount(&args, &[]).await;
        assert!(output.status.success(), "{run} run: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&installed), "{run} run: {stdout}");
    }
}
```

`local.rs` has no constants block, so the `const` goes right above the test, as shown. If the test process has other `MINDMOUNT_*` variables set (it should not), `Config::load` merges them; the test sets every key it needs in the file.

- [ ] **Step 3: Run it against the current code.** `cargo test -p mindmount-cli --test it local::migrate_installs_the_s3_lifecycle_rule`. Expected: PASS (it characterizes today's behaviour). If s3mock answers the lifecycle calls with an error (for example `NotImplemented`), do not weaken the test silently: report it as DONE_WITH_CONCERNS with the stderr, and change the assertion to "the command got an S3 answer" (stderr names an S3 error code, not a connect or TLS error), stating that in the report.

- [ ] **Step 4: Trim the features.** In `crates/mindmount-cli/Cargo.toml`, replace the `aws-sdk-s3` line. Leave `aws-config = "1.13.0"` as it is: its defaults (`default-https-client`, `rt-tokio`, `credentials-process`, `sso`) hold no legacy feature.

```toml
# Its defaults minus `rustls`, which adds a legacy hyper 0.14 / rustls 0.21 client next to
# the hyper 1 / rustls 0.23 one (`default-https-client`) everything else uses.
aws-sdk-s3 = { version = "1.155.0", default-features = false, features = ["default-https-client", "http-1x", "rt-tokio", "sigv4a"] }
```

(No `behavior-version-latest`: `lifecycle.rs` passes `BehaviorVersion::latest()` itself.)

- [ ] **Step 5: Green check.**

```bash
cargo tree -i rustls@0.21.12 --target all
cargo tree -i hyper@0.14.32 --target all
cargo tree -i h2@0.3.27 --target all
git diff Cargo.lock | grep -E '^[-+]version' | sort | uniq -c
```

Expected: the three `cargo tree` commands fail with `did not match any packages`; the lock diff only removes packages (lines starting `-version`), and any `+version` line is a package that also appears as `-version` with the same value (a moved entry). If a version goes up, stop and report.

Then run the test again: `cargo test -p mindmount-cli --test it local::migrate_installs_the_s3_lifecycle_rule`. Expected: PASS.

- [ ] **Step 6: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background; wait for its notice); then `docker/dev/linux-check.sh` (it builds the CLI with the `mount` feature and `--locked`).

- [ ] **Step 7: Spec.** Row line 111: `**Fixed** (wave 2). `aws-sdk-s3`/`aws-config` default features pull a second HTTP/TLS stack`. Section B-48: `**Status:** fixed in wave 2 (this commit): `aws-sdk-s3` builds without its `rustls` default (keeping `default-https-client`; `aws-config` keeps its defaults), so rustls 0.21, hyper 0.14 and h2 0.3 leave the graph; test `it::local::migrate_installs_the_s3_lifecycle_rule`.`

- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-cli/Cargo.toml Cargo.lock crates/mindmount-cli/tests/it/local.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "build(cli): drop the aws crates' legacy hyper 0.14 and rustls 0.21 client

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: B-16 step 1, workspace lints

No crate declares lints, so every crate is checked with clippy's defaults only. Step 1 adds the low-noise set from the spec. Task 6 adds the cast lints of step 2; `significant_drop_tightening` is left open (see "Decisions for the controller").

**Files:**
- Modify: `Cargo.toml` (new `[workspace.lints.rust]`, `[workspace.lints.clippy]`)
- Modify: every `crates/*/Cargo.toml` (new `[lints]`)
- Modify: `crates/mindmount-cli/src/main.rs` (crate attribute)
- Modify: `crates/mindmount-server/tests/bench.rs` (file attribute)
- Modify: `crates/mindmount-mount/tests/write_memory.rs:17-30` (SAFETY comments)
- Modify: `crates/mindmount-mount/src/own_change_log.rs:137-138` (test module attribute)
- Modify: `crates/mindmount-server/src/auth/jwt.rs:799` (test attribute)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-16 row line 79, B-16 section line 581)

- [ ] **Step 1: Add the lints.** Root `Cargo.toml`, after `[workspace.dependencies]`:

```toml
[workspace.lints.rust]
unsafe_op_in_unsafe_fn = "deny"

[workspace.lints.clippy]
undocumented_unsafe_blocks = "warn"
# `Instant`/`Duration` subtraction panics on underflow.
unchecked_time_subtraction = "warn"
dbg_macro = "deny"
todo = "deny"
# Output goes through each command's writer; the CLI crate allows it.
print_stdout = "warn"
```

(`unchecked_time_subtraction` is the current name of the spec's `unchecked_duration_subtraction`.)

At the end of each of the six `crates/*/Cargo.toml`:

```toml
[lints]
workspace = true
```

- [ ] **Step 2: Red check.** `cargo clippy --all-targets -- -D warnings`. Expected: FAIL. At `492f6e4` the hits are: `print_stdout` at `cli/src/commands/keys.rs:45`, `migrate.rs:30,34`, `token.rs:58` and `server/tests/bench.rs:347-366` (7); `unchecked_time_subtraction` in `mount/src/own_change_log.rs` tests (`:222`, `:266`, `:267`, `:280`, `:294`) and `server/src/auth/jwt.rs:805`; `undocumented_unsafe_blocks` at `mount/tests/write_memory.rs:17`, `:19`, `:28`.

- [ ] **Step 3: CLI and bench allowances.** First line of `crates/mindmount-cli/src/main.rs` (above the `use` lines):

```rust
#![expect(clippy::print_stdout, reason = "the local commands print their one-line result")]
```

In `crates/mindmount-server/tests/bench.rs`, after the `//!` doc comment and before `#[allow(dead_code)]`:

```rust
#![expect(clippy::print_stdout, reason = "the benchmark prints its report")]
```

(Inner attributes must come before items; a `//!` comment may precede them.)

- [ ] **Step 4: Test-only time subtraction.** In `crates/mindmount-mount/src/own_change_log.rs`, above `mod tests {`:

```rust
#[cfg(test)]
#[expect(
    clippy::unchecked_time_subtraction,
    reason = "test instants start at or after Instant::now(), far from the clock's origin"
)]
mod tests {
```

In `crates/mindmount-server/src/auth/jwt.rs`, on `an_on_demand_fetch_is_due_once_per_interval` (line 799):

```rust
    #[test]
    #[expect(
        clippy::unchecked_time_subtraction,
        reason = "start + interval - 1 ms cannot go below start"
    )]
    fn an_on_demand_fetch_is_due_once_per_interval() {
```

- [ ] **Step 5: SAFETY comments** in `crates/mindmount-mount/tests/write_memory.rs`:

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

- [ ] **Step 6: Green check.** `cargo clippy --all-targets -- -D warnings`: PASS. `cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings`: PASS (on this Linux host it lints `runner.rs`, `adapter.rs` and the CLI's `mount.rs` natively; the two `unsafe` blocks in `runner.rs` already have SAFETY comments). If it reports a hit there, fix it the same way (a SAFETY comment for an unsafe block, never an `allow`) and name it in the report.

- [ ] **Step 7: Checks.** `cargo fmt --all --check`; `cargo test --workspace` (background; wait for its notice); then `docker/dev/linux-check.sh`.

- [ ] **Step 8: Spec.**
  - Row line 79: the Bug cell starts `**Partly fixed** (wave 2, step 1). ` (Task 6 replaces it).
  - Section B-16, under the heading: `**Status:** step 1 fixed in wave 2 (this commit): `[workspace.lints]` with `unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks`, `unchecked_time_subtraction` (the current name of `unchecked_duration_subtraction`), `dbg_macro`, `todo`, `print_stdout` (allowed in the CLI and the server benchmark); every crate inherits them.` Task 6 adds to this line.

- [ ] **Step 9: Commit.**

```bash
git add Cargo.toml crates/mindmount-cli/Cargo.toml crates/mindmount-client/Cargo.toml crates/mindmount-mount/Cargo.toml crates/mindmount-proto/Cargo.toml crates/mindmount-server/Cargo.toml crates/mindmount-testkit/Cargo.toml crates/mindmount-cli/src/main.rs crates/mindmount-server/tests/bench.rs crates/mindmount-mount/tests/write_memory.rs crates/mindmount-mount/src/own_change_log.rs crates/mindmount-server/src/auth/jwt.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "build(workspace): add workspace lints, step 1 (unsafe, dbg, todo, stdout, time subtraction)

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: B-16 step 2, cast lints

An `as` cast between integer types truncates or wraps silently. Step 2 of B-16 adds the three cast lints and fixes each hit. `significant_drop_tightening`, the rest of step 2, stays open (see "Decisions for the controller").

**Files:**
- Modify: `Cargo.toml` (`[workspace.lints.clippy]`)
- Modify: `crates/mindmount-mount/src/buffer.rs`, `src/core/lookup.rs`, `src/core/read.rs`, `src/core/write/mod.rs`
- Modify: `crates/mindmount-mount/tests/it/append.rs`, `tests/it/read_large.rs`, `tests/it/read_small.rs`
- Modify: `crates/mindmount-server/src/api/files.rs`
- Modify: `crates/mindmount-server/tests/bench.rs`, `tests/it/blobs.rs`, `tests/it/concurrency.rs`, `tests/it/jobs.rs`
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-16 row line 79, B-16 Status line from Task 5)

**How to fix a hit (the rule for every line below):**
- **The value can really be out of range** (a size, an offset or a length that comes from outside, or a `u64` file offset turned into a `usize` index): use `T::try_from(x)` and handle the error the way the function already reports errors (`io::Error`, `Errno`, ...). When the value is only an upper bound for a slice (it gets `.min(len)` next), clamp instead: `usize::try_from(x).map_or(len, |x| x.min(len))`. No in-range value changes behaviour.
- **The cast is proven safe** (a constant, or a value the code has already bounded): `#[expect(clippy::<lint>, reason = "<why it fits>")]` at the narrowest scope, which is the `let` statement when there is one, otherwise the function. Never at module or crate level. If a typed constant removes the cast (`u64::from(..)`, a `u32` constant next to the `usize` one), prefer that over an attribute.
- **Test code:** prefer typed constants and `From` conversions. Where a computed test value is converted, `T::try_from(x).unwrap()` is fine: a panic fails the test, which is the right outcome. No attribute is needed.
- Never `allow`. The lints stay `warn`, so `-D warnings` keeps them at zero.

- [ ] **Step 1: Add the lints.** In the root `Cargo.toml`, append to `[workspace.lints.clippy]` (after Task 5's entries):

```toml
# `as` between integer types truncates or wraps silently; use `try_from`.
cast_possible_truncation = "warn"
cast_sign_loss = "warn"
cast_possible_wrap = "warn"
```

- [ ] **Step 2: Red check.** First count the hits (no `-D warnings` here, so clippy checks every target instead of stopping at the first crate that fails; `sort -u` because a library's lines are reported for both its lib and its lib-test build):

```bash
cargo clippy --all-targets --features mindmount-cli/mount --message-format short 2>&1 | grep 'casting' | sort -u | wc -l
```

Expected: `54` (listed below). Then `cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings`: FAIL. This host is Linux aarch64, so this one command also lints `runner.rs`, `adapter.rs` and the CLI's `mount.rs` natively (they have no hits today).

- [ ] **Step 3: Fix each hit.** The checklist, as clippy reported it at `bcd0280` (lines are those of `492f6e4` plus Task 5's edits; find each by its text):

`mindmount-mount`, production code (11):
- [ ] `src/buffer.rs:60` `vec![0u8; (end - offset) as usize]`: `end - offset <= size` (a `u32`). `usize::try_from` with `io::Error::other`, since `read_at` returns `io::Result`.
- [ ] `src/buffer.rs:87` `(len - copied).min(COPY_CHUNK_BYTES as u64) as usize`: bounded by `COPY_CHUNK_BYTES` (1 MiB). Use `#[expect]` on the `let`, or compute in `usize` (`usize::try_from(len - copied).map_or(COPY_CHUNK_BYTES, |left| left.min(COPY_CHUNK_BYTES))`).
- [ ] `src/buffer.rs:106` `COPY_CHUNK_BYTES as u32`: a 1 MiB constant. Add a `u32` constant (`const COPY_CHUNK_BYTES_U32: u32 = 1 << 20;` with `COPY_CHUNK_BYTES` derived from it) or use `#[expect]` on the `let`.
- [ ] `src/core/lookup.rs:162` `name_max: MAX_NAME_BYTES as u32`: the constant 255. Use a typed constant, or `#[expect]` on the function.
- [ ] `src/core/read.rs:86` `(offset as usize).min(bytes.len())`: the kernel's offset. Clamp: `usize::try_from(offset).map_or(bytes.len(), |o| o.min(bytes.len()))`.
- [ ] `src/core/read.rs:299` `Vec::with_capacity((last - first + 1) as usize)`: a capacity hint, at most `size / chunk + 1`. `usize::try_from(..).unwrap_or(0)` (a hint may be 0), or `#[expect]` on the `let`.
- [ ] `src/core/read.rs:347` `(to - from) as u32`: at most one chunk, and the config caps `range_chunk_bytes` at `MAX_RANGE_CHUNK_BYTES` (64 MiB). Use `#[expect]` on the function, with the reason naming that cap.
- [ ] `src/core/read.rs:351` (two hits) `(from as usize).min(len)..(to as usize).min(len)`: clamp both, as for `:86`.
- [ ] `src/core/read.rs:426` `chunk_bytes as u32`: `range_chunk_bytes <= MAX_RANGE_CHUNK_BYTES` (validated in `config.rs`). Use `#[expect]` on the function, with that reason.
- [ ] `src/core/write/mod.rs:117` `Ok(data.len() as u32)`: the function returns `Result<u32, Errno>`. `u32::try_from(data.len()).map_err(|_| Errno::EINVAL)`; the kernel never sends more than its `max_write`.

`mindmount-mount`, test code (30):
- [ ] `src/buffer.rs` tests: `:599`, `:621`, `:740` (`(i % 251) as u8`); `:696` (two hits), `:704`, `:708`, `:719`, `:720` (`u64` offsets and lengths as `usize`).
- [ ] `tests/it/append.rs:323` `(5 + APPENDED_MIB * MIB) as i64`.
- [ ] `tests/it/read_large.rs` (19 hits): `:16` `(i % 251) as u8`; `CHUNK as u32` at `:66`, `:67`, `:72`, `:92`, `:93`, `:102`, `:143`, `:144`, `:149`; `piece as u32` at `:257`; `u64` as `usize` at `:75` (two hits), `:105` (two), `:190` (two), `:261` (two). A `u32` chunk constant with `u64::from(..)` and `usize::try_from(..).unwrap()` removes most of them.
- [ ] `tests/it/read_small.rs:91` `WHOLE_FILE_MAX_BYTES as usize`.

`mindmount-server`, production code (2):
- [ ] `src/api/files.rs:484` (two hits) `bytes.slice(range.start as usize..range.end_exclusive as usize)`: `byte_range` clamps both to the inline text's length, which is a `usize` (the doc comment above says so). Use `#[expect]` on `inline_body`, with that reason.

`mindmount-server`, test code (11):
- [ ] `tests/bench.rs:56` (two hits: truncation and sign loss) `((samples.len() as f64 - 1.0) * pct).round() as usize`: `pct` is in `0..=1`. Use `#[expect]` on the percentile function.
- [ ] `tests/bench.rs:103` `SEEDED_FILES as usize`.
- [ ] `tests/it/blobs.rs:25` `(i % 251) as u8`.
- [ ] `tests/it/concurrency.rs:305`, `:308`, `:351`, `:361`, `:412`, `:415` `QUEUED_WRITERS as i64` (a typed constant, or `i64::try_from(QUEUED_WRITERS).unwrap()` once).
- [ ] `tests/it/jobs.rs:118` `BLOB_SIZE as i64`.

If clippy reports a hit that is not on this list (code moved, or the Linux-only code), fix it by the same rule and name it in the report.

- [ ] **Step 4: Green check.** `cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings`: PASS. Then `cargo clippy --all-targets -- -D warnings`: PASS. Then `grep -rn 'allow(clippy::cast' crates`: no output.

- [ ] **Step 5: Checks.** `cargo fmt --all --check`; `cargo test --workspace` (background; wait for its notice); then `docker/dev/linux-check.sh`.

- [ ] **Step 6: Spec.**
  - Row line 79: the Bug cell starts `**Partly fixed** (wave 2: steps 1 and the cast lints of step 2). ` (it replaces Task 5's prefix).
  - Section B-16: extend Task 5's Status line with `Step 2's cast lints (`cast_possible_truncation`, `cast_sign_loss`, `cast_possible_wrap`) fixed in wave 2 (this commit): 54 hits, each a `try_from` or a scoped `#[expect]` with its reason. Open: `significant_drop_tightening` (about 20 guard drops in the mount's lock code; it changes lock hold times, which the mount spec governs, and it is a nursery lint).` That line then has two `(this commit)` markers for two commits; Task 10 fills each with its own hash.

- [ ] **Step 7: Commit.**

```bash
git add Cargo.toml crates/mindmount-mount/src/buffer.rs crates/mindmount-mount/src/core/lookup.rs crates/mindmount-mount/src/core/read.rs crates/mindmount-mount/src/core/write/mod.rs crates/mindmount-mount/tests/it/append.rs crates/mindmount-mount/tests/it/read_large.rs crates/mindmount-mount/tests/it/read_small.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/tests/bench.rs crates/mindmount-server/tests/it/blobs.rs crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/jobs.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "build(workspace): add the cast lints and fix each cast

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: B-20, a failed testkit start is remembered, and readiness probes have a timeout

`env()` caches the environment in `OnceLock<TestEnv>`, and `OnceLock::get_or_init` does not remember a panic. When the first start fails, every later test in the binary starts a new Postgres and s3mock pair and can wait up to 180 s. The container ids are registered only after both containers start, and `wait_for_http` uses a client without a request timeout, so one hung probe can use up the whole start budget. (The spec's "Postgres leaks" half is mostly not true: testcontainers removes a container when its handle drops during unwinding.)

**Files:**
- Modify: `crates/mindmount-testkit/src/lib.rs:38-116` (`env`, new `started`, `start_env`, `register_for_removal`), `:57-66` (`remove_containers`), `:160-169` (`wait_for_http`)
- Test: `crates/mindmount-testkit/src/lib.rs` (new `#[cfg(test)] mod tests` at the end of the file)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-20 row line 83, B-20 section line 669)

**Interfaces:**
- Produces: `fn started<T>(cell: &OnceLock<Result<T, String>>, start: impl FnOnce() -> Result<T, String>) -> &T` (private). `pub fn env() -> &'static TestEnv` keeps its signature. Task 8 edits `set_aws_credentials`'s comment only.

- [ ] **Step 1: Write the failing test.** At the end of `crates/mindmount-testkit/src/lib.rs`:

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

- [ ] **Step 2: Show the bug.** Add `started` with **today's** behaviour: `get_or_init` panics inside its closure, so nothing is stored and the next call starts again. Above the `#[cfg(test)]` module, for now:

```rust
fn started<T>(
    cell: &OnceLock<Result<T, String>>,
    start: impl FnOnce() -> Result<T, String>,
) -> &T {
    match cell.get_or_init(|| {
        Ok(start().unwrap_or_else(|reason| panic!("test environment did not start: {reason}")))
    }) {
        Ok(value) => value,
        Err(_) => unreachable!("only `Ok` is stored"),
    }
}
```

Run `cargo test -p mindmount-testkit --lib a_failed_start_is_not_tried_again`. Expected: FAIL at `assert_eq!(attempts, 1)` with `left: 2` (each failed start is tried again). A compile error does not count as this red step.

- [ ] **Step 3: Implement.** Replace this temporary `started` with the one below. Replace the `ENV` static, `env()` and the readiness probe; keep `start_postgres`, `start_s3_mock`, `migrate_and_create_app_role` as they are.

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

- [ ] **Step 4: Run it.** `cargo test -p mindmount-testkit --lib a_failed_start_is_not_tried_again`. Expected: PASS.

- [ ] **Step 5: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background; wait for its notice; it proves the normal start path, since every integration test binary calls `env()`).

- [ ] **Step 6: Spec.** Row line 83: the Bug cell starts `**Fixed** (wave 2). `. Section B-20: `**Status:** fixed in wave 2 (this commit): a failed start is cached as an `Err` and later tests fail at once; container ids are registered as each container starts, with `atexit` installed first; readiness probes time out after 2 s; test `tests::a_failed_start_is_not_tried_again` (testkit lib).`

- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-testkit/src/lib.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "test(testkit): remember a failed start and bound each readiness probe

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: B-45, true `set_var` SAFETY comments, and no `set_var` in the jwt test

`std::env::set_var` is undefined behaviour while any other thread reads or writes any environment variable (glibc `getenv` is not synchronized with it), not only readers of the same name. Both comments claim a narrower invariant. libtest runs tests on parallel threads, which read the environment through reqwest, aws and tracing set-up.

**Files:**
- Modify: `crates/mindmount-testkit/src/lib.rs` (`set_aws_credentials`, `:118-125` at `492f6e4`)
- Modify: `crates/mindmount-server/src/auth/jwt.rs:384-392` (`read_secret_env`, new `secret_from_var`), `:692-713` (the test)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-45 row line 108, B-45 section line 1284)

- [ ] **Step 1: Red check.** `grep -n 'set_var' crates/mindmount-server/src/auth/jwt.rs`. Expected: one hit, `:700` (the test sets the process environment, with a SAFETY comment that states the wrong invariant).

- [ ] **Step 2: Rewrite the jwt test.** Replace `a_non_utf8_hs256_secret_is_rejected_without_echoing_it` (`#[cfg(unix)] #[tokio::test] async fn ...`, lines 692-713) with:

```rust
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_hs256_secret_is_rejected_without_echoing_it() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let value = Err(std::env::VarError::NotUnicode(OsString::from_vec(
            b"do-not-print-me-\xff".to_vec(),
        )));
        let error = secret_from_var("MINDMOUNT_TEST_HS256_SECRET", value)
            .expect_err("a non-UTF-8 secret is rejected");
        let message = format!("{error:#} {error:?}");
        assert!(!message.contains("do-not-print-me"), "{message}");
        assert!(message.contains("not valid UTF-8"), "{message}");
    }

    /// The only test of the whole `Hs256Env` path (`load_issuer` -> `read_secret_env`): an
    /// error must go through the mapping above, so a secret is never echoed. Reading the
    /// environment needs no `set_var`; only `set_var` is unsafe.
    #[tokio::test]
    async fn an_unset_hs256_secret_env_is_named() {
        const UNSET: &str = "MINDMOUNT_TEST_UNSET_HS256_SECRET";
        let config = IssuerConfig {
            issuer: ISSUER.into(),
            audience: AUDIENCE.into(),
            keys: IssuerKeys::Hs256Env(UNSET.into()),
        };
        let error = load_issuer(&reqwest::Client::new(), &config)
            .await
            .err()
            .expect("an unset secret variable is rejected");
        let message = format!("{error:#}");
        assert!(message.contains(UNSET), "{message}");
        assert!(message.contains("is not set"), "{message}");
    }
```

The new `an_unset_hs256_secret_env_is_named` passes before and after the split (it guards the wiring). The `set_var` grep of Step 1 is the red check; the compile error that `secret_from_var` does not exist yet is not.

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

- [ ] **Step 4: Run them.** `cargo test -p mindmount-server --lib a_non_utf8_hs256_secret`, then separately `cargo test -p mindmount-server --lib an_unset_hs256_secret_env_is_named`. Expected: both PASS. Then `grep -n 'set_var' crates/mindmount-server/src/auth/jwt.rs`: no output.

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

- [ ] **Step 6: Checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background; wait for its notice).

- [ ] **Step 7: Spec.** Row line 108: the Bug cell starts `**Fixed** (wave 2). `. Section B-45: `**Status:** fixed in wave 2 (this commit): the testkit comment states the real invariant and why it is accepted; the jwt test checks the `VarError` mapping (`secret_from_var`) without touching the process environment; tests `auth::jwt::tests::a_non_utf8_hs256_secret_is_rejected_without_echoing_it` and `auth::jwt::tests::an_unset_hs256_secret_env_is_named`.`

- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-testkit/src/lib.rs crates/mindmount-server/src/auth/jwt.rs docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "test(server): state the real set_var invariant and drop set_var from the jwt test

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9: B-47, the server image runs as a non-root user, and a narrower build context

The `server` stage has no `USER`, so `mindmount serve` runs as uid 0. `.dockerignore` lists only `target`, so `COPY . .` sends `.git`, `.claude`, `.agents`, `.superpowers`, `dev-keys/` (local issuer keys) and the docs into the build stage: any doc edit invalidates the layer, and local keys sit in the build cache. The `mount` stage stays root: FUSE needs `SYS_ADMIN`.

The playground `keys` service runs the server image to write the key pair into a host bind mount; a non-root user cannot write there, so that service runs as `0:0`. The server itself only reads `/keys/issuer.pub` (written with mode 0644 by `keys generate`).

**Files:**
- Modify: `Dockerfile:21-26` (server stage)
- Modify: `.dockerignore`
- Modify: `docker/playground/docker-compose.yaml:39-44` (`keys` service and its comment)
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (B-47 row line 110, B-47 section line 1331)

- [ ] **Step 1: Red check.**

```bash
grep -c '^USER' Dockerfile
```

Expected: `0` (no stage sets a user, so the server runs as root). No image build here: the new `.dockerignore` changes the `COPY . .` context, so a build before the change would not be reused later.

- [ ] **Step 2: Server stage.** In `Dockerfile`, the `server` stage becomes:

```dockerfile
FROM debian:bookworm-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --user-group --no-create-home mindmount
COPY --from=build /mindmount /usr/local/bin/mindmount
# `serve` needs no privileges. The mount stage stays root: FUSE needs SYS_ADMIN.
# Numeric, so a runtime (Kubernetes `runAsNonRoot`) can check it is not root.
USER 10001:10001
EXPOSE 7070
ENTRYPOINT ["mindmount"]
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
    entrypoint: ["sh", "-c", "[ -f /keys/issuer.pub ] || mindmount keys generate --out /keys"]
    command: []
    volumes: ["./.data/keys:/keys"]
```

- [ ] **Step 5: Green check.** `grep -c '^USER' Dockerfile` prints `1`. Then build, in the background, and wait for the notice (a release build; long on this host, and nothing else runs meanwhile):

```bash
docker compose -p mindmount-wave2-check -f docker/playground/docker-compose.yaml build mindmount box
```

Then:

```bash
docker run --rm --entrypoint id mindmount-playground/server -u
docker compose -p mindmount-wave2-check -f docker/playground/docker-compose.yaml run --rm --no-deps --entrypoint sh keys -c 'id -u && touch /keys/.write-check && rm /keys/.write-check && echo writable'
docker build -q --target build -t mindmount-wave2-context .
docker run --rm --entrypoint sh mindmount-wave2-context -c 'cd /src && for p in .git .claude .agents .superpowers dev-keys docs docker/mount-e2e/tests; do [ -e "$p" ] && echo "present: $p"; done; echo checked'
docker image rm mindmount-wave2-context
```

Expected: `10001`; then `0` and `writable`; then only `checked` (no `present:` line). The build stage reuses the cache of the compose build.

- [ ] **Step 6: Playground smoke test.** The spec asks to run the playground once after the change. It is the only stack where the non-root server reads files: `/etc/mindmount/server.toml` and `/keys/issuer.pub`, from read-only bind mounts. First the port guard: the playground publishes `127.0.0.1:5555`.

```bash
ss -ltn 'sport = :5555' | grep -q 5555 && echo "port 5555 taken"
```

If it prints `port 5555 taken` (for example the user's own playground is up), stop and report; do not touch that project. Otherwise:

```bash
docker compose -p mindmount-wave2-check -f docker/playground/docker-compose.yaml up -d --wait
docker compose -p mindmount-wave2-check -f docker/playground/docker-compose.yaml exec -T box \
  sh -c 'mint-token.sh admin "fs:read fs:write fs:admin" && as.sh admin ls /'
docker compose -p mindmount-wave2-check -f docker/playground/docker-compose.yaml down -v
```

Expected: `up` succeeds, and `ls /` answers (no 401, no error reading the config or the key). On a failure, run `docker compose -p mindmount-wave2-check -f docker/playground/docker-compose.yaml logs mindmount` before `down -v`. Always end with `down -v`; the images stay (they are the playground's tagged images).

- [ ] **Step 7: Checks.** The mount e2e in Task 10 runs the server image (migrate and serve as uid 10001) end to end. No cargo change in this task, so no `cargo test` is needed.

- [ ] **Step 8: Spec.** Row line 110: the Bug cell starts `**Fixed** (wave 2). `. Section B-47: `**Status:** fixed in wave 2 (this commit): the server stage runs as `mindmount` (`USER 10001:10001`); `.dockerignore` keeps `.git`, `.claude`, `.agents`, `.superpowers`, `dev-keys`, `docs`, `docker/*/tests` and `**/.data` out of the context; the playground `keys` service runs as `0:0`; checked with `id -u`, a write probe, a listing of the build stage, a playground run and the mount e2e (Task 10).`

- [ ] **Step 9: Commit.**

```bash
git add Dockerfile .dockerignore docker/playground/docker-compose.yaml docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "build(docker): run the server image as a non-root user and narrow the build context

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 10: full checks, the mount e2e, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (intro line 3, Summary table lines 13-19, the `(this commit)` markers)

Run the steps one at a time: each waits for the previous one's completion notice (2 cores, 3 GB RAM).

- [ ] **Step 1: Host checks.** `cargo fmt --all --check`; `cargo clippy --locked --all-targets -- -D warnings`; `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings`; `cargo test --locked --workspace` (background; wait for the notice).
- [ ] **Step 2: Linux checks.** `docker/dev/linux-check.sh` (after Step 1 has finished).
- [ ] **Step 3: Mount e2e, once.** It builds both images from the pinned `rust:1.99.1-bookworm` with the new `.dockerignore`, and runs the server as uid 10001. In the background (about 15 min, longer on this host), with nothing else running:

```bash
docker/mount-e2e/run.sh > target/wave2-e2e.log 2>&1
```

Expected: exit 0 (pytest, the SIGTERM check, fsx, pjdfstest against `known-pjdfstest-failures.txt`). If it fails, read the log, fix it in the task that caused it (a new commit), and run this step again.

- [ ] **Step 4: Fill in the hashes.** For each `(this commit)` in the spec, find the commit with `git log --oneline 492f6e4..HEAD -- docs/specs/2026-11-08-mindmount-open-bugs.md` and the task's commit subject, and replace it with `(<short hash>)`. `grep -c '(this commit)' docs/specs/2026-11-08-mindmount-open-bugs.md` then prints `0`.
- [ ] **Step 5: Summary.** In the open-bugs spec:
  - line 3: replace `wave 1 fixed X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39 and B-42, and one is mostly not a bug (B-34); the rest are open.` with `wave 1 fixed X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39 and B-42, wave 2 fixed B-20, B-45, B-46, B-47, B-48, B-49 and B-50 and all of B-16 but `significant_drop_tightening`, and two are closed by owner decision (B-34, B-51); the rest are open.`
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

  B-51 is in the low group (row line 114). Its row's Bug cell starts `**Closed** (owner decision). `, its Effect cell drops the closing ` Needs a decision: keep the policy and close, or recover the lock or add `parking_lot`.`, and its section gets `**Status:** closed by owner decision (2026-11-08): a poisoned lock means a bug and fails loudly; no `parking_lot`.` (wave 1 left both out).
  - B-34 (row line 97) still reads `**Mostly not a bug.** ...` and its Effect cell ends ` Recommended: close as by design.`. The Bug cell becomes `**Closed** (owner decision). Auto-create is the specified design (server spec, l.177-181); the caches are bounded by the tenant count in the database. Only open mode (`auth.mode = none`, documented as fully open) remains`, the Effect cell drops ` Recommended: close as by design.`, and its section (`### B-34`, line 1002) gets `**Status:** closed by owner decision (2026-11-08): the server spec says the first request creates the tenant.`
  - If any wave 2 bug ended "closed" instead of "fixed" (for example B-48), adjust the row and say so in the report.
- [ ] **Step 6: Commit.**

```bash
git add docs/specs/2026-11-08-mindmount-open-bugs.md
git commit -m "docs(specs): open bugs summary after wave 2

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

- [ ] **Step 7: Report.** `git log --oneline 492f6e4..HEAD` (the two plan commits plus 10 task commits), the e2e result from Step 3, and every decision taken on the way. Do not push or open the PR.
