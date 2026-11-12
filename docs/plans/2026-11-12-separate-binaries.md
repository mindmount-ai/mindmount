# Separate binaries Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Split the one `mindmount` binary into `mindmount` (API commands, plus `mount` on every
Linux build) and `mindmount-server` (`serve`, `migrate`, `keys generate`, `token mint`), so the
CLI carries none of the server's dependencies.

**Architecture:**
- `mindmount-server` is a new `[[bin]]` in the existing `mindmount-server` crate
  (`src/bin/mindmount-server/`); the four server-side commands move there from the CLI crate,
  with their tests.
- The CLI loses its dependency on the server crate, `sqlx` and the AWS SDK, gets its own stderr
  logging (`src/logging.rs`, no OpenTelemetry) with a quiet switch for the mount, and loses the
  `mount` cargo feature (`mount` is gated on `target_os = "linux"` only).
- CI checks the CLI's dependency tree; the Dockerfile builds both binaries in one stage and puts
  one in each image; the e2e stack, the playground and the docs follow.

**Tech Stack:** Rust 2024 (1.99), clap 4 (derive, env), tracing-subscriber (env-filter, json),
aws-sdk-s3, Docker / compose, GitHub Actions.

**Spec:** `docs/specs/2026-11-12-separate-binaries.md` (issue #43, owner-approved). Read it
first; this plan does not repeat its reasons.

## Global Constraints

- Clean break, pre-release: no alias, hint or fallback for `mindmount serve|migrate|keys|token`;
  no `mount` feature left behind. Crate names stay.
- `mindmount-cli` has no normal dependency on `mindmount-server`, `sqlx` or `aws-sdk-s3`, on any
  target. Tests may link both crates.
- The four server-side commands keep their flags, environment variables
  (`MINDMOUNT_CONFIG`, `MINDMOUNT_MIGRATE_DATABASE_URL`), defaults, output and exit codes.
- CLI logs: stderr; `RUST_LOG` replaces the filter whole; else `warn` for a quiet mount
  (`--quiet`/`-q`, `MINDMOUNT_QUIET`, or `quiet = true` in the mount's `--config`); else
  `DEFAULT_LOG_FILTER = "warn,mindmount_mount=info"`; JSON when `MINDMOUNT_LOG_FORMAT=json`
  (case-insensitive). No OpenTelemetry in the CLI.
- The server binary keeps `mindmount_server::telemetry::init_tracing()` unchanged.
- `[workspace.dependencies]` holds the versions of crates used by two or more members; features
  stay in each crate (`Cargo.toml:10`). After this work that includes `clap` and
  `tracing-subscriber`.
- Integration tests stay one `tests/it` binary per crate; new tests are modules there.
- Box: 2 vCPU. One `cargo` or Docker build at a time across you and every subagent. Never wait
  with a `pgrep -f` loop. Stage files by explicit path; never `git add -A`, never bare
  `git stash`. Do not push.
- Commit messages: `type(scope): what changed`, ending with the `Co-Authored-By` line.

## Before numbers (measured, do not re-measure)

Measured by the tech lead on 2026-11-12 on this box (aarch64, rustc 1.99.1) at `d6c5878`, before
any code change, alone on the box:

| What | Command | Result |
|---|---|---|
| `mindmount` release binary | `cargo build --locked --release -p mindmount-cli --features mount`, then `ls -l target/release/mindmount` | 48,405,392 bytes (unstripped) |
| Crates in the CLI's normal tree | `cargo tree --locked -p mindmount-cli -e normal --features mount --prefix none --no-dedupe \| sort -u \| wc -l` | 386 |

Task 7 runs the same two commands without `--features mount`.

## Review Focus

1. **An unreadable or invalid mount `--config` file** is now read before logging starts: it must
   still fail with `Error: reading <path>` / `parsing <path>` and exit 1, not panic or start a
   quiet mount. (Task 3, `read_settings` tests.)
2. **An invalid `RUST_LOG`** (for example `RUST_LOG='=='`) must not stop the CLI: the filter
   falls back to the quiet-aware default. (Task 3, `log_filter` test.)
3. **`MINDMOUNT_QUIET=0`, `no` or `off`** must leave the mount loud, not fail. A derived `bool`
   flag's default parser accepts only `true`/`false` in its env value, so `quiet` uses
   `value_parser = clap::builder::BoolishValueParser::new()` (true/false, 1/0, yes/no, on/off).
   A unit test cannot set the variable safely (`set_var` is `unsafe` in edition 2024 and races
   other tests); the task reviewer checks the attribute.
4. **The dependency check must fail on today's tree** before it can be trusted to pass later.
   (Task 2, Step 1.)
5. **A prebuilt context missing one of the two binaries** must stop `run.sh` with a clear
   message before any image builds. (Task 4, Step 4.)

---

### Task 1: The `mindmount-server` binary

**Files:**
- Modify: `Cargo.toml` (`[workspace.dependencies]`: `clap`, `tracing-subscriber`)
- Modify: `crates/mindmount-server/Cargo.toml`
- Create: `crates/mindmount-server/src/bin/mindmount-server/main.rs`
- Create (copied, then edited): `.../bin/mindmount-server/{keys,token,migrate,lifecycle}.rs` from
  `crates/mindmount-cli/src/commands/{keys,token,migrate}.rs` and `crates/mindmount-cli/src/lifecycle.rs`
- Create: `crates/mindmount-server/tests/it/commands.rs` (from `crates/mindmount-cli/tests/it/local.rs`)
- Modify: `crates/mindmount-server/tests/it/main.rs`
- Modify: `crates/mindmount-cli/Cargo.toml` (only `clap.workspace` with its features)

The CLI keeps its copies of the commands until Task 2, so both binaries build after this task.

**Interfaces:**
- Produces: binary `mindmount-server` with subcommands `serve [--config]`, `migrate`,
  `keys generate`, `token mint`; `env!("CARGO_BIN_EXE_mindmount-server")` in server tests.

- [ ] **Step 1: Manifests.**
  - `[workspace.dependencies]` (alphabetical): `clap = "4.6.7"`,
    `tracing-subscriber = "0.3.23"`.
  - `crates/mindmount-cli/Cargo.toml`: `clap = { workspace = true, features = ["derive", "env"] }`.
  - `crates/mindmount-server/Cargo.toml`: the `[[bin]]` (`name = "mindmount-server"`,
    `path = "src/bin/mindmount-server/main.rs"`); `clap = { workspace = true, features = ["derive", "env"] }`,
    `aws-config = "1.13.0"`, `aws-sdk-s3` with the exact features and comment from
    `crates/mindmount-cli/Cargo.toml`; `tracing-subscriber = { workspace = true, features = ["env-filter", "json"] }`
    in place of its own version line; dev-dependency `tempfile.workspace = true`.

- [ ] **Step 2: The tests.** Create `tests/it/commands.rs` from `local.rs`: module doc
  "`mindmount-server`'s commands that need no API server: `keys`, `migrate`."; rename the helper
  `mindmount` to `mindmount_server` and run `env!("CARGO_BIN_EXE_mindmount-server")`; rename
  `LIFECYCLE_PREFIX` to `"server-lifecycle-test"`. Test bodies otherwise unchanged. Add
  `mod commands;` to `tests/it/main.rs` between `client_routes` and `concealment`.

- [ ] **Step 3: The binary.** `main.rs`:
  - `#![expect(clippy::print_stdout, reason = "the commands print their one-line result")]`
  - `mod keys; mod lifecycle; mod migrate; mod token;`
  - The `DEV_*` constants (`crates/mindmount-cli/src/commands/mod.rs:29-33`) move into the files
    that use them as private `const`s: `DEV_KEYS_DIR` into `keys.rs` (drop
    `use super::DEV_KEYS_DIR`), the other four into `token.rs` (drop its `use super::{…}`).
  - `#[derive(Parser)] #[command(name = "mindmount-server", about = "The mindmount server: run it and administer it")] struct Cli { #[command(subcommand)] command: Command }`
  - `enum Command { Serve { #[arg(long, env = "MINDMOUNT_CONFIG")] config: Option<PathBuf> }, Migrate(migrate::MigrateArgs), Keys { #[command(subcommand)] command: keys::KeysCommand }, Token { #[command(subcommand)] command: token::TokenCommand } }`
    with the doc comments from the CLI's `Command` (`crates/mindmount-cli/src/main.rs:31-54`).
  - `#[tokio::main] async fn main() -> ExitCode`: `init_tracing()` first (an error prints
    `Error: {error:?}` and exits 1), then `Cli::parse()`, run, shut the provider down with the
    same `warn!` as `crates/mindmount-cli/src/main.rs:76-80`.
  - `fn outcome(result: anyhow::Result<()>) -> ExitCode`: the body of the CLI's `local_outcome`.
  - Unit test `cli_definition_is_valid` (`Cli::command().debug_assert()`).
  In the copied files: the `mindmount_server::…` paths stay (the bin is its own crate);
  `migrate.rs` uses `crate::lifecycle`; the `token.rs` tests use `crate::{Cli, Command}` and parse
  from `"mindmount-server"`. Delete `mint_keeps_its_own_tenant` with its doc comment and the
  then-unused `use super::TokenCommand;`. Keep the other three token tests, the Linux-only `keys`
  test and the lifecycle test unchanged.

- [ ] **Step 4: Run the tests.**
  Run: `cargo test -p mindmount-server --bin mindmount-server` then
  `cargo test -p mindmount-server --test it commands::`
  Expected: 6 unit tests (5 off Linux) and 4 integration tests pass.

- [ ] **Step 5: Lint.** `cargo clippy -p mindmount-server -p mindmount-cli --all-targets -- -D warnings`: clean.

- [ ] **Step 6: Commit.**
  ```bash
  git add Cargo.toml Cargo.lock crates/mindmount-cli/Cargo.toml crates/mindmount-server/Cargo.toml crates/mindmount-server/src/bin crates/mindmount-server/tests/it/commands.rs crates/mindmount-server/tests/it/main.rs
  git commit -m "feat(server): a mindmount-server binary with serve, migrate, keys and token"
  ```

### Task 2: A CLI without the server

**Files:**
- Modify: `crates/mindmount-cli/Cargo.toml`, `crates/mindmount-cli/src/main.rs`,
  `crates/mindmount-cli/src/commands/mod.rs`, `crates/mindmount-cli/tests/it/main.rs`,
  `Cargo.toml:56` (the `print_stdout` comment)
- Create: `crates/mindmount-cli/src/logging.rs`
- Delete: `crates/mindmount-cli/src/commands/{keys,token,migrate}.rs`,
  `crates/mindmount-cli/src/lifecycle.rs`, `crates/mindmount-cli/tests/it/local.rs`
- Modify: `.github/workflows/ci.yml` (the dependency check, and the two mount-feature steps go,
  so no commit leaves CI pointing at a feature that does not exist),
  `docker/dev/linux-check.sh` (its commands, Task 4 Step 5's list, done here for the same reason),
  `Dockerfile` (only `--features mount` goes, for the same reason)

**Interfaces:**
- Consumes: Task 1 (the commands now live in the server).
- Produces: `logging::init(quiet_mount: bool)`, `logging::DEFAULT_LOG_FILTER: &str`. Task 3
  fills in what `quiet_mount` is.

- [ ] **Step 1: The dependency check, failing on today's tree.** Add a CI step "CLI dependency
  check" right after "Clippy" in the check job:
  ```yaml
      # The CLI talks to the server over HTTP only; none of the server's code or its database
      # and S3 clients may reach its normal dependency tree, on any target.
      - name: CLI dependency check
        run: |
          tree=$(cargo tree --locked -p mindmount-cli -e normal --target all --prefix none)
          if grep -E '^(mindmount-server|sqlx|aws-sdk-s3) ' <<<"$tree"; then exit 1; fi
  ```
  Run the two lines locally in `bash -e`.
  Expected: prints the `mindmount-server v0.1.0 (…)`, `sqlx v…` and `aws-sdk-s3 v…` lines, exit 1.
  (`tree=$(…)` under the step's `bash -e` fails the step when `cargo tree` fails.)

- [ ] **Step 2: Manifest.** Remove `mindmount-server`, `aws-config`, `aws-sdk-s3`, `sqlx`,
  `tracing` (re-add only if `logging.rs` uses it), the `[features]` section and the `optional`
  flags; move `chrono` to `[dev-dependencies]`; add
  `[target.'cfg(target_os = "linux")'.dependencies]` with `mindmount-mount` (path and version
  as today) and `toml.workspace = true`; add
  `tracing-subscriber = { workspace = true, features = ["env-filter", "json"] }`.

- [ ] **Step 3: Source.**
  - `main.rs`: drop `Serve`, `Migrate`, `Keys`, `Token` and their `run` arms, the
    `mindmount_server` and `PathBuf` imports, the crate-level `#![expect(clippy::print_stdout)]`
    and the tracer shutdown. Add `mod logging;`. `main`: `Cli::parse()` and `check_usage` first,
    then `logging::init(false)` (Task 3 replaces `false`). Every
    `#[cfg(all(feature = "mount", target_os = "linux"))]` becomes `#[cfg(target_os = "linux")]`,
    in `main.rs` and its tests. `local_outcome` gets `#[cfg(target_os = "linux")]` and its doc
    says it is `mount`'s outcome. The `respond` doc comment (`main.rs:99-100`): "Only this path
    builds a client: building one needs CA certificates, and `mount` builds its own."
  - `commands/mod.rs`: drop `mod keys; mod migrate; mod token;`, their `pub use` lines and the
    `DEV_*` constants.
  - `logging.rs`: `pub const DEFAULT_LOG_FILTER: &str = "warn,mindmount_mount=info";` and
    `pub fn init(quiet_mount: bool)`: `tracing_subscriber::registry()` with an `EnvFilter`
    (from `RUST_LOG` when it parses, else `DEFAULT_LOG_FILTER`),
    `fmt::layer().with_writer(std::io::stderr)` (`.json()` when `MINDMOUNT_LOG_FORMAT` equals
    `json` ignoring case), `try_init()` with the error ignored. The doc comment states the rule
    and why stderr (log lines never mix into command output).
  - `Cargo.toml:56` comment: "Output goes through each command's writer; the server binary
    allows it for its one-line results."
  - Delete the moved files and `tests/it/local.rs`; drop `mod local;` from `tests/it/main.rs`.
  - `ci.yml`: remove "Clippy (mount feature)" and "Test (mount feature)"; in "Build the binary
    for the end-to-end job" drop `--features mount` (Task 4 finishes that step).
  - `linux-check.sh`: the four commands of Task 4 Step 5.
  - `Dockerfile`: drop `--features mount` from its cargo line (Task 4 finishes the file), so
    source builds keep working between the commits.

- [ ] **Step 4: Run the CLI's tests and lints.**
  Run: `cargo test -p mindmount-cli` then `cargo clippy --all-targets -- -D warnings`
  Expected: all pass, including the mount parse tests in `main.rs` and `mount.rs` (Linux box);
  clippy clean.

- [ ] **Step 5: The dependency check passes.** Run the Step 1 lines again.
  Expected: no output, exit 0.

- [ ] **Step 6: Commit.**
  ```bash
  git add -u crates/mindmount-cli
  git add crates/mindmount-cli/src/logging.rs .github/workflows/ci.yml docker/dev/linux-check.sh Dockerfile Cargo.toml Cargo.lock
  git commit -m "refactor(cli): drop the server commands, the server dependency and the mount feature"
  ```

### Task 3: Turning the mount's info lines off

**Files:**
- Modify: `crates/mindmount-mount/src/config.rs` (`MountSettings`)
- Modify: `crates/mindmount-cli/src/logging.rs`, `crates/mindmount-cli/src/mount.rs`,
  `crates/mindmount-cli/src/main.rs`

**Interfaces:**
- Consumes: `logging::init`, `DEFAULT_LOG_FILTER` (Task 2).
- Produces:
  - `MountSettings.quiet: Option<bool>` (doc: "Hides the mount's start, stop and save-report
    lines. Read by the CLI's logging setup, not by the mount.")
  - `logging::QUIET_MOUNT_FILTER: &str = "warn"`
  - `logging::log_filter(rust_log: Option<&str>, quiet_mount: bool) -> EnvFilter`: `rust_log`
    when it parses, else `QUIET_MOUNT_FILTER` or `DEFAULT_LOG_FILTER`.
  - `logging::init(quiet_mount: bool)` calls `log_filter(std::env::var("RUST_LOG").ok().as_deref(), quiet_mount)`.
  - `mount::read_settings(path: Option<&Path>) -> anyhow::Result<MountSettings>` (the reading
    and parsing now in `mount_config`, same error context; `None` gives `MountSettings::default()`).
  - `MountArgs.quiet: bool` with
    `#[arg(short, long, env = "MINDMOUNT_QUIET", value_parser = clap::builder::BoolishValueParser::new())]`,
    doc "Hide the mount's start, stop and save-report log lines (also `quiet = true` in --config)."
  - `MountArgs::is_quiet(&self, settings: &MountSettings) -> bool`:
    `self.quiet || settings.quiet == Some(true)`.
  - `MountArgs::run(self, connection: &Connection, settings: MountSettings)` and
    `mount_config(connection: &Connection, args: &MountArgs, settings: MountSettings)`; the file
    is read once.
  - `main`'s `run(cli: Cli)` becomes `run(cli: Cli, mount_settings: …)` or the mount branch moves
    into `main`; either way the settings read before `logging::init` are the ones `run` gets.

- [ ] **Step 1: Tests.**
  In `logging.rs` (every comparison through `EnvFilter`'s own `Display`, which orders
  directives most specific first):
  ```rust
  fn shown(directives: &str) -> String { EnvFilter::new(directives).to_string() }

  #[test]
  fn rust_log_replaces_the_filter_whole() {
      assert_eq!(log_filter(Some("debug"), true).to_string(), shown("debug"));
  }
  #[test]
  fn a_quiet_mount_logs_warnings_only() {
      assert_eq!(log_filter(None, true).to_string(), shown(QUIET_MOUNT_FILTER));
  }
  #[test]
  fn otherwise_the_default_keeps_the_mounts_info_lines() {
      assert_eq!(log_filter(None, false).to_string(), shown(DEFAULT_LOG_FILTER));
  }
  #[test]
  fn an_invalid_rust_log_falls_back_to_the_default() {
      assert_eq!(log_filter(Some("=="), true).to_string(), shown(QUIET_MOUNT_FILTER));
      assert_eq!(log_filter(Some("=="), false).to_string(), shown(DEFAULT_LOG_FILTER));
  }
  ```
  In `mount.rs`:
  - `a_settings_file_tunes_the_config_and_rejects_unknown_keys` goes through `read_settings`
    for both files, then `mount_config(&connection(), &args(), settings)`.
  - `quiet_comes_from_the_flag_or_the_settings_file`: a file with `quiet = true` read with
    `read_settings` and the flag off → quiet; flag on with `MountSettings::default()` → quiet;
    neither → not quiet.
  - `an_unreadable_settings_file_is_named`: the error of
    `read_settings(Some(Path::new("/no/such/mount.toml")))` contains `/no/such/mount.toml`.
  - The `args()` helper sets `quiet: false`. `flags_build_the_mount_config` and
    `a_connection_token_file_reaches_the_mount_config` pass `MountSettings::default()`.
  In `main.rs`: `mount_takes_quiet_by_flag` parses `["mindmount","mount","/mnt/fs","-q"]` and
  `[…,"--quiet"]`, each giving `args.quiet == true`, and plain `mount /mnt/fs` giving `false`.

- [ ] **Step 2: Implement** the interfaces above. `main` after parsing and `check_usage`: for
  `Command::Mount(args)` (Linux), `read_settings(args.config.as_deref())`; on error,
  `local_outcome(Err(error))` (prints `Error: …`, exit 1); else
  `logging::init(args.is_quiet(&settings))` and run with the settings. Every other command:
  `logging::init(false)`.

- [ ] **Step 3: Run the tests.** `cargo test -p mindmount-cli --bin mindmount`: pass. Clippy on
  `mindmount-cli` and `mindmount-mount`: clean.

- [ ] **Step 4: Commit.**
  ```bash
  git add crates/mindmount-mount/src/config.rs crates/mindmount-cli/src/logging.rs crates/mindmount-cli/src/mount.rs crates/mindmount-cli/src/main.rs
  git commit -m "feat(cli): mount --quiet, MINDMOUNT_QUIET and quiet = true hide the mount's info lines"
  ```

### Task 4: CI, Dockerfile and the mount e2e

**Files:**
- Modify: `.github/workflows/ci.yml`, `Dockerfile`, `docker/mount-e2e/run.sh`
- (`docker/dev/linux-check.sh` was done in Task 2, with the list in Step 5 below.)

- [ ] **Step 1: CI.** The e2e build step runs
  `cargo test --locked -p mindmount-cli -p mindmount-server --no-run`. Replace its comment with
  these points: the binaries `cargo test --workspace` leaves carry test hooks (the mount crate's
  dev-dependency on itself turns on `test-seams`, its `tokio` dev-dependency turns on
  `test-util`); this step's binaries have none, but their dependency features may differ from
  the release build (extra derives and transport features from test dependencies, with no
  behaviour change); it recompiles `tokio` and the crates above it. Never say "shipped build". The artifact keeps its name
  and uploads both files:
  ```yaml
          path: |
            target/debug/mindmount
            target/debug/mindmount-server
  ```
  (`if-no-files-found: error` does not catch one missing file; `run.sh`'s guard does.) The e2e
  job sets `MINDMOUNT_E2E_BINARIES: ${{ runner.temp }}/mindmount-bin` in place of
  `MINDMOUNT_E2E_BINARY`.

- [ ] **Step 2: Dockerfile.** One build stage, one `RUN`, two cargo commands so that each binary
  gets only its own crates' features (one `cargo build -p A -p B` merges features across both,
  which would give the CLI the server's `mindmount-proto` features, `sqlx` among them):
  `cargo build --locked --release -p mindmount-server && cargo build --locked --release -p mindmount-cli`,
  then `cp target/release/mindmount target/release/mindmount-server /`. Shared crates with the
  same features compile once (one target directory). `prebuilt`: two `COPY
  --from=mindmount-binary --chmod=0755` lines (`mindmount`, `mindmount-server`). `mount`: copies
  only `/mindmount`. `server`: copies only `/mindmount-server` to
  `/usr/local/bin/mindmount-server`, `ENTRYPOINT ["mindmount-server"]`, `CMD ["serve"]`. A comment
  above the `RUN` says why there are two commands, so nobody merges them. Header:
  one stage builds both binaries; each image holds one; `BINARY_SOURCE=prebuilt` takes both
  from the `mindmount-binary` context.

- [ ] **Step 3: run.sh.** `MINDMOUNT_E2E_BINARIES=<folder>` replaces `MINDMOUNT_E2E_BINARY`;
  check that `mindmount` and `mindmount-server` both exist there
  (`fail "no <name> in MINDMOUNT_E2E_BINARIES=<dir>"`), copy both into the temporary context.
  The header comment follows.

- [ ] **Step 4: Check run.sh's guard.** `MINDMOUNT_E2E_BINARIES=$(mktemp -d) docker/mount-e2e/run.sh`
  Expected: `FAIL: no mindmount in MINDMOUNT_E2E_BINARIES=…`, exit 1, before any build.

- [ ] **Step 5: linux-check.sh** (already in place from Task 2; check it): runs
  `cargo clippy --locked --workspace --all-targets -- -D warnings`,
  `cargo test --locked -p mindmount-mount --lib -- adapter:: runner::`,
  `cargo test --locked -p mindmount-cli --bin mindmount` and
  `cargo test --locked -p mindmount-server --bin mindmount-server`; its header no longer names
  the feature.

- [ ] **Step 6: The real-mount suite with the two binaries.** Build them as CI does
  (`cargo test --locked -p mindmount-cli -p mindmount-server --no-run`), copy
  `target/debug/mindmount` and `target/debug/mindmount-server` into a fresh folder, then
  `MINDMOUNT_E2E_BINARIES=<folder> docker/mount-e2e/run.sh`.
  Expected: ends with `e2e: all green`. (Alone on the box.)

- [ ] **Step 7: Commit.**
  ```bash
  git add .github/workflows/ci.yml Dockerfile docker/mount-e2e/run.sh
  git commit -m "ci(docker): build both binaries, one per image, and run the e2e with both"
  ```

### Task 5: Playground tokens from the host

**Files:**
- Modify: `docker/playground/docker-compose.yaml`, `docker/playground/scripts/mint-token.sh`,
  `docker/playground/scripts/as.sh`, `docker/playground/server.toml`, `docker/playground/README.md`

- [ ] **Step 1: Compose.** `keys`: entrypoint
  `["sh", "-c", "[ -f /keys/issuer.pub ] || mindmount-server keys generate --out /keys"]`
  (guard kept). New `token` service: `<<: *server-build`, `user: "0:0"`,
  `profiles: ["tools"]`, `entrypoint: ["/playground/scripts/mint-token.sh"]`, `command: []`,
  volumes `./.data/keys:/keys:ro`, `./.data/tokens:/tokens`, `./scripts:/playground/scripts:ro`;
  a comment says it mints from the host so only the issuer holds the key, and that
  `PLAYGROUND_TENANT` goes in with `run -e`. `box`: drop the `.data/keys` mount and its comment,
  add `./.data/tokens:/root/tokens:ro`. The file's header comment gains the minting line.

- [ ] **Step 2: Scripts.** `mint-token.sh`: usage
  `docker compose -f docker/playground/docker-compose.yaml run --rm [-e PLAYGROUND_TENANT=t] token <user> [scope] [extra mindmount-server token mint flags...]`;
  runs `mindmount-server token mint`; writes `/tokens/<user>.jwt` via `.tmp` and `mv`; prints
  `docker/playground/.data/tokens/<user>.jwt`. `as.sh`: the missing-token hint names the host
  command. `server.toml:6`: `mindmount-server token mint`.

- [ ] **Step 3: README.** The file table (the box reads `.data/tokens`; the `token` service reads
  the private key), the `.data` paragraph, a "From the host" block before "In the box" with the
  two mint commands, the `--paths` tip, the re-mint tip, the troubleshooting rows that name
  `mint-token.sh`, and "The box already has … `mindmount`".

- [ ] **Step 4: Manual run** (alone on the box; Docker builds a release image). `.data` is
  root-owned (Docker made it), so clear it with
  `docker run --rm -v "$PWD/docker/playground:/p" debian:trixie-slim rm -rf /p/.data`. Then
  `up -d --build --wait`, `run --rm token admin "fs:read fs:write fs:admin"`, `run --rm token bob`,
  in the box `mount.sh admin`, `mount.sh bob` and the README walkthrough; a second
  `up -d --wait` succeeds (the `keys` guard); `down -v` at the end.
  Expected: every step as the README says; record the outcome for the PR.

- [ ] **Step 5: Commit.**
  ```bash
  git add docker/playground/docker-compose.yaml docker/playground/scripts/mint-token.sh docker/playground/scripts/as.sh docker/playground/server.toml docker/playground/README.md
  git commit -m "chore(playground): mint tokens from the host with a token service"
  ```

### Task 6: Docs

**Files:**
- Modify: `README.md`, `AGENTS.md`, `mindmount.example.toml`,
  `docs/specs/2026-10-24-mindmount-mount-design.md`, `docs/specs/2026-11-12-separate-binaries.md`
  (status line)

- [ ] **Step 1: README.** As spec section 9: the development tokens block (`mindmount-server
  migrate|keys generate|serve|token mint`; `cargo run -p mindmount-cli --` and
  `cargo run -p mindmount-server --`); the CLI intro line ("`mount` ignores the global
  `--json`"); a CLI logging paragraph (stderr, `RUST_LOG`, `warn,mindmount_mount=info`,
  `--quiet`, `MINDMOUNT_LOG_FORMAT`); Configuration (`mindmount-server serve --config`, the
  `MINDMOUNT_MIGRATE_DATABASE_URL` row); Production setup steps 1, 3 and 5; the Mount section
  (Linux builds include it; the synopsis and a `-q`/`--quiet` bullet with `MINDMOUNT_QUIET`,
  which takes true/false, 1/0, yes/no, on/off); the Mount settings table row `quiet` (`false`);
  the e2e paragraph (`MINDMOUNT_E2E_BINARIES`, "a Linux build of both binaries"); the dated
  benchmark line gains "(now the `Dockerfile`'s `mount` target)".

- [ ] **Step 2: AGENTS.md.** Crates table: `mindmount-server` "…; also the `mindmount-server`
  binary: `serve`, `migrate`, `keys`, `token`"; `mindmount-cli` "The `mindmount` binary: API
  commands, and `mount` on Linux". Commands: drop the two mount-feature lines; the
  `linux-check.sh` comment says "the Linux-only lint and tests"; add the dependency check in the
  two-line form from `ci.yml` (a one-line pipe would pass when `cargo tree` itself fails), with
  the comment "CLI dependency check: prints offending crates and fails". How to test, "Before a PR": on a
  Linux host `cargo test --workspace` and clippy already cover the mount command; on macOS
  `linux-check.sh`.

- [ ] **Step 3: Others.**
  - `mindmount.example.toml:9-10`: `mindmount-server keys generate`, `mindmount-server token mint`.
  - Mount design spec: line 89 (`mindmount mount`, Linux only); lines 643–644 (the
    `Dockerfile`'s `mount` target holds the `mindmount` binary); the options synopsis at line 106
    gains `[-q|--quiet]`, with one sentence under it: `--quiet` (`MINDMOUNT_QUIET`, or
    `quiet = true` in `--config`) hides the mount's start, stop and save-report lines.
  - This spec's status line: keep it, and append "Implemented in issue #43."

- [ ] **Step 4: Check for old names.** The pattern is
  `mindmount (serve|migrate|keys|token)|features mount|mindmount-cli/mount|MINDMOUNT_E2E_BINARY\b`.
  Run: `git grep -nE '<pattern>' -- . ':!docs/plans' ':!docs/specs'` and
  `git grep -nE '<pattern>' -- docs/specs/2026-10-24-mindmount-mount-design.md`
  Expected: no output from either. (Plans and the other specs are a record. The mount spec's
  feature sentence at lines 643–644 spans a line break, so Step 3's explicit edit covers it.)

- [ ] **Step 5: Commit.**
  ```bash
  git add README.md AGENTS.md mindmount.example.toml docs/specs/2026-10-24-mindmount-mount-design.md docs/specs/2026-11-12-separate-binaries.md
  git commit -m "docs(readme): the two binaries, the CLI's logging and the quiet mount"
  ```

### Task 7: Final checks and the numbers

- [ ] **Step 1:** `cargo fmt --all --check`; `cargo clippy --locked --all-targets -- -D warnings`;
  the dependency check from Task 2. All clean.
- [ ] **Step 2:** `cargo test --locked --workspace` (alone on the box). All pass.
- [ ] **Step 3: After numbers.** The commands of "Before numbers" without `--features mount`:
  `cargo build --locked --release -p mindmount-cli` then `ls -l target/release/mindmount`;
  `cargo tree --locked -p mindmount-cli -e normal --prefix none --no-dedupe | sort -u | wc -l`.
- [ ] **Step 4:** The PR (after the owner's go-ahead to push) states: the before and after
  numbers (evidence, not a gate), the e2e result from Task 4, the playground run from Task 5,
  the CI e2e build step's time, that logs moved from stdout to stderr, and that the Dockerfile
  runs two cargo commands in its one build stage (and why).
