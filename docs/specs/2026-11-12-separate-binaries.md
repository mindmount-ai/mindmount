# Separate binaries: design

**Status:** design pre-reviewed by the owner proxy in a brainstorming session, 2026-11-12;
approved by the owner on 2026-11-12, who kept the mount's default log level, added a quiet
switch (decision 13) and chose host-side token minting for the playground (decision 10). Plan:
`docs/plans/2026-11-12-separate-binaries.md`. Implemented in issue #43.
**Source:** initiative note `docs/product/initiatives/9-separate-binaries.md` (local, not in the
repository). Its scope, "done when" and non-goals were agreed with the owner on 2026-11-12 and are
taken as given here. Code facts are from `main` at `32425a8`.

## Goal

Two binaries instead of one. `mindmount`, the CLI, talks to the server only over HTTP and carries
none of the server's dependencies (the database driver, the AWS SDK, OpenTelemetry, the server
code). `mindmount-server` runs and administers the server. A client gets a smaller binary with
fewer dependencies, and the server image no longer ships the mount.

## Context

What the code does today (`main`):

- **One binary**, `mindmount`, from `crates/mindmount-cli`, which depends unconditionally on
  `mindmount-server`, `sqlx` and the AWS SDK. `serve`, `migrate` (`--s3-lifecycle` in
  `lifecycle.rs` is the only AWS SDK user), `keys generate` and `token mint` (both through
  `mindmount_server::auth::dev`) live in `commands/`, with their `DEV_*` defaults in
  `commands/mod.rs`. They print their one-line result, allowed by a crate-level
  `#![expect(clippy::print_stdout)]` in `main.rs`.
- **Logging goes through the server for every command.** `main()` calls
  `mindmount_server::telemetry::init_tracing()` (`main.rs:60`): default filter `info`, logs on
  **stdout** (`fmt::layer()`'s default writer), JSON with `MINDMOUNT_LOG_FORMAT=json`, OTLP when
  `OTEL_EXPORTER_OTLP_ENDPOINT` is set. So a mount's or a client's log lines mix with command
  output. The mount's own `info` lines are `mounted`, `the FUSE loop ended` and the shutdown
  save report (`crates/mindmount-mount/src/runner.rs:74, 250, 267`); `fuser` adds `Mounting`
  and `Unmounting` at `info` through `log`.
- **Global connection flags** (`--server`, `--token`, `--token-file`, `--tenant`) and `--json`
  apply to every subcommand, server-side ones included. `token mint --tenant` collides with the
  global `--tenant`; the unit test `mint_keeps_its_own_tenant` exists only for that.
- **The `mount` cargo feature** gates `mount` with `#[cfg(all(feature = "mount", target_os =
  "linux"))]`. `fuser` 0.18 has no default features and needs no libfuse to build.
- **Test-only links:** `mindmount-testkit` depends on the server and the client; the CLI, mount
  and server crates take the testkit as a dev-dependency. The mount crate's dev-dependency on
  itself turns on its `test-seams` feature in a workspace test build. Today that build of
  `mindmount` has the `mount` feature off, so this does not show; once the feature is gone, a
  `cargo test --workspace` build of `mindmount` would link the mount's test hooks. CI's separate
  `-p mindmount-cli --features mount --no-run` build (the e2e artifact) does not.
- **CI, Docker, e2e and the playground** each assume one binary built with `--features mount`:
  two extra CI steps, one `Dockerfile` binary in both images, `MINDMOUNT_E2E_BINARY` in
  `run.sh`, and a playground box (the mount image) that holds the private key and runs
  `mindmount token mint` in `scripts/mint-token.sh`.

## Decisions

Owner decisions (agreed 2026-11-12, from the initiative note):

1. `mindmount` holds the file, admin, search and history commands over HTTP, plus `mount` on
   Linux. `mindmount-server` holds `serve`, `migrate` (with `--s3-lifecycle`), `keys generate`
   and `token mint`. Whoever signs tokens holds the issuer key, so the development token tools
   belong to the server.
2. No new crate: `mindmount-server` is a `[[bin]]` target of the `mindmount-server` crate, and the
   AWS SDK moves there with `migrate`.
3. `mindmount-cli` and `mindmount-server` have no normal dependency on each other; tests may link
   both. A CI check enforces this with `cargo tree`.
4. The CLI has its own logging setup without OpenTelemetry. The server keeps `init_tracing`
   unchanged.
5. The `mount` cargo feature is removed; every Linux build of `mindmount` has `mount`.
6. One `Dockerfile` build stage compiles both binaries; each image holds only its own.
7. The `keys` and `migrate` tests move to the server's `it` binary.
8. Clean break: `mindmount serve` is an unknown subcommand, with no alias or hint. Each binary has
   only its own flags. The crate names stay.

Decided in the design session (owner proxy):

9. **The CLI's default log filter is `warn,mindmount_mount=info`.** The initiative says "default
   `warn`, so `ls` and `cat` stay quiet". This spec follows the reason: the only `info` lines in
   the client, mount and CLI crates are the mount's three start, stop and save-report lines, and
   only `mount` runs that code. So `ls` and `cat` stay quiet and the mount keeps the lines an
   operator reads. `fuser`'s own `Mounting`/`Unmounting` lines drop out; the mount's `mounted`
   line says the same. `RUST_LOG` replaces the default whole. The owner confirmed this default
   and added a way to turn the mount's `info` lines off (decision 13).
10. **The playground mints tokens from the host.** A one-shot `token` service from the server
    image runs `mint-token.sh` and writes `.data/tokens/<user>.jwt`. The box mounts
    `.data/tokens` read-only and no longer holds the private key.
11. **No test of clap's own behaviour.** No test that `mindmount serve` is refused (the CLI's
    command enum has no `Serve`, and the dependency check keeps the server code out), and no
    test of the default filter string.
12. **The e2e job tests a build with no test hooks.** CI keeps one build step for the e2e
    binaries (section 4), so the mount it tests has no `test-seams` or `test-util` code. Its
    dependency features may differ from the release build: the CLI's test dependencies (the
    testkit, which links the server) add extra derives (`mindmount-proto`'s `sqlx` and
    `openapi`) and transport features (reqwest, rustls, hyper-util, tower), with no path in the
    mount's code. Two plain `cargo build` runs would give the exact release feature set but cost
    about 1.6× the step's compile work on every run (about 121 crate builds against about 73,
    from `cargo tree -e features`). The release image uses the plain builds (section 5). If a bug
    ever appears only with the CLI's exact feature set, the step switches to plain builds.

Owner decision (review of the issue, 2026-11-12):

13. **The mount's `info` lines can be turned off by flag, by environment variable and by
    config.** The flag is `mindmount mount --quiet` (`-q`), the config key is `quiet = true` in
    the mount's `--config` TOML file, and the environment variable is `MINDMOUNT_QUIET` (clap's
    `env` on `--quiet`, as other CLI flags have; it takes true/false, 1/0, yes/no, on/off, and
    anything else is a usage error, exit 2). `RUST_LOG` still replaces the whole filter and
    wins over all three. The mount's `--config` file is the CLI's only config source today
    (`MountSettings`, `crates/mindmount-mount/src/config.rs:196`), so no new file is added.

## Design

### 1. The server binary

`crates/mindmount-server/Cargo.toml` gains:

```toml
[[bin]]
name = "mindmount-server"
path = "src/bin/mindmount-server/main.rs"
```

the dependencies `clap` (`derive`, `env`), `aws-config` and `aws-sdk-s3` (the features the CLI
uses today, with their comment), and the dev-dependency `tempfile` (the moved integration tests
use it). The library (`src/lib.rs`) gains nothing.

The binary's source, moved from the CLI crate:

| File | From | Holds |
|---|---|---|
| `src/bin/mindmount-server/main.rs` | `cli/src/main.rs` (parts) | `Cli`, `Command`, `main`, the `Error: …` exit path |
| `keys.rs` | `cli/src/commands/keys.rs` | `keys generate` |
| `token.rs` | `cli/src/commands/token.rs` | `token mint` |
| `migrate.rs` | `cli/src/commands/migrate.rs` | `migrate` |
| `lifecycle.rs` | `cli/src/lifecycle.rs` | the S3 lifecycle rule |

`main.rs` carries `#![expect(clippy::print_stdout, reason = "the commands print their one-line
result")]`, since the workspace warns on `print_stdout`. The `DEV_*` constants move with the
commands that use them. The command line:

```text
mindmount-server serve   [--config FILE]                (MINDMOUNT_CONFIG)
mindmount-server migrate --database-url URL [--s3-lifecycle --config FILE]
                                                        (MINDMOUNT_MIGRATE_DATABASE_URL, MINDMOUNT_CONFIG)
mindmount-server keys generate [--out DIR] [--force]
mindmount-server token mint --key FILE --tenant T --sub S [--issuer] [--audience]
                            [--groups] [--scope] [--paths] [--ttl]
```

- A subcommand is required; the binary has no default command.
- Flags, environment variables, defaults, output and exit codes of the four commands do not
  change. With no global connection flags, `token mint --tenant` is simply its own flag.
- `main` calls `mindmount_server::telemetry::init_tracing()` for every command and shuts the
  tracer provider down on exit, as the CLI does today.
- Every error prints `Error: {error:?}` and exits 1, as `local_outcome` does today.

### 2. The CLI

`crates/mindmount-cli/Cargo.toml`:

- Drops `mindmount-server`, `sqlx`, `aws-config` and `aws-sdk-s3`, and `tracing` unless the new
  logging module uses it. `chrono` becomes a dev-dependency: after `token mint` leaves, only a
  test in `commands/history.rs` uses it.
- `mindmount-mount` and `toml` move to `[target.'cfg(target_os = "linux")'.dependencies]`, so a
  macOS build of the CLI compiles neither. The `[features]` section goes.
- Gains `tracing-subscriber` (`env-filter`, `json`). Its version moves to
  `[workspace.dependencies]`, used by the server and the CLI with `.workspace = true`; the
  features stay in each crate, as the workspace manifest's rule says.

Source:

- `serve`, `migrate`, `keys` and `token` leave `Command`, `commands/mod.rs` and `main.rs`;
  `lifecycle.rs` and the moved command files are deleted.
- `#[cfg(all(feature = "mount", target_os = "linux"))]` becomes `#[cfg(target_os = "linux")]`
  everywhere in the crate. The mount parse tests in `main.rs` then run in every Linux
  `cargo test`.
- `local_outcome` is used only by `mount` and gets `#[cfg(target_os = "linux")]`, so a macOS
  clippy run has no dead code.
- The crate-level `#![expect(clippy::print_stdout)]` goes: nothing in the CLI calls `print!`
  any more, and an unmet expectation fails clippy. The workspace comment "the CLI crate allows
  it" (`Cargo.toml:56`) names the server binary instead.
- The `respond` doc comment (`main.rs:99`) stops naming `serve` and `migrate`: the reason it
  gives (only API commands need CA certificates) becomes "only API commands build a client;
  `mount` builds its own".
- The connection flags and `--json` stay global.

**Logging** (`src/logging.rs`, called in `main` right after argument parsing):

- Text logs on **stderr**. This is a deliberate change: today the logs go to stdout and can mix
  into `cat` and `--json` output. JSON lines when `MINDMOUNT_LOG_FORMAT=json`
  (case-insensitive, as in the server).
- The filter, in this order:
  1. `RUST_LOG` when set: it replaces the filter whole, also over `--quiet` (it is the one
     setting that names every level, so it stays the expert's override);
  2. `warn` for `mount` when `--quiet` is given (or `MINDMOUNT_QUIET` is true) or the mount's
     `--config` file sets `quiet = true` (decision 13);
  3. otherwise the named constant `DEFAULT_LOG_FILTER = "warn,mindmount_mount=info"`
     (decision 9).
- Logging starts after argument parsing, so the filter can depend on the command. A mount's
  `--config` file is therefore read before logging starts; `mount` reads it once and hands the
  parsed settings on, and a file that cannot be read or parsed fails as today (`Error: …`,
  exit 1). Clap's own usage errors print without logging, as today.
- `quiet` is a field of `MountSettings` (so `deny_unknown_fields` accepts it). The mount core
  ignores it; only the CLI's logging setup reads it. `--quiet` is a plain `bool` flag, so a
  file's `quiet = true` cannot be undone by a flag; leave the key out instead.
- No OpenTelemetry: the `OTEL_*` variables do nothing in the CLI. The client and the mount have
  no spans, so an exporter would send empty traces (mount traces are a non-goal).
- Setup cannot fail in a way the CLI must report: a `try_init` error is ignored, so `main` has
  no early exit before parsing.

### 3. The dependency check

A step in CI's check job, written inline in `ci.yml`, after clippy. It runs
`cargo tree --locked -p mindmount-cli -e normal --target all --prefix none` and fails when a line
names the crate `mindmount-server`, `sqlx` or `aws-sdk-s3` (exact crate names, not prefixes such
as `sqlx-core`), printing those lines. It also fails when `cargo tree` itself fails, so a broken
command never passes. `--target all` counts the Linux-only and macOS-only dependencies too. The
same one-liner goes into `AGENTS.md`'s command list.

### 4. CI

- "Clippy (mount feature)" and "Test (mount feature)" go: `cargo clippy --all-targets` and
  `cargo test --workspace` on the Linux runner now build and test the mount command.
- "Build the binary for the end-to-end job" stays, as
  `cargo test --locked -p mindmount-cli -p mindmount-server --no-run` (decision 12). The
  binaries `cargo test --workspace` leaves behind are not used: the workspace build turns on the
  mount crate's `test-seams` feature (its dev-dependency on itself), which no production build
  has. The step's binaries have no test hooks, but their dependency features may differ from the
  release build (decision 12). Like today's step, it recompiles `tokio` and the crates above it (hyper, reqwest, sqlx,
  axum, …), because the mount crate's dev-dependency turns on `tokio`'s `test-util` in the
  workspace build; that is the price of a build with no test-only features. The step's comment
  says this (today's "no dependency compiles again" is wrong), and the PR records the step's
  time.
- The artifact uploads `target/debug/mindmount` and `target/debug/mindmount-server`; the mount
  e2e job downloads them into one folder and passes that folder to `run.sh` (section 6).

### 5. Dockerfile

- One build stage, one `RUN` with two commands:
  `cargo build --locked --release -p mindmount-server && cargo build --locked --release -p mindmount-cli`,
  then copies `target/release/mindmount` and `target/release/mindmount-server` out of the cache
  mount. One `cargo build -p mindmount-server -p mindmount-cli` would merge features across both
  packages and give the CLI the server's `mindmount-proto` features (`sqlx` among them), so the
  shipped `mindmount` would not be the tree the dependency check passes. Two commands in one
  target directory still compile shared crates with the same features once.
- The `prebuilt` stage copies both files from the `mindmount-binary` context, each with
  `--chmod=0755` (artifact downloads lose the executable bit).
- `server` image: `/usr/local/bin/mindmount-server` only, `ENTRYPOINT ["mindmount-server"]`,
  `CMD ["serve"]`. User, ports and packages unchanged.
- `mount` image: `/usr/local/bin/mindmount` only; entrypoint and command unchanged.
- The header comment says the build makes two binaries and each image holds one; the mount
  feature sentence goes.

Compose files that run the server image with `["migrate"]` or `["serve", …]` (root
`docker-compose.yaml`, `docker/mount/docker-compose.example.yaml`, the e2e stack, the
playground) keep their `command` lines; only the entrypoint changes.

### 6. Mount e2e

`run.sh`'s `MINDMOUNT_E2E_BINARY` (one file) becomes `MINDMOUNT_E2E_BINARIES`: a folder that
holds `mindmount` and `mindmount-server` for the Docker host's CPU. `run.sh` checks both files
exist and copies them into its temporary build context; its header comment follows. CI sets it to
the artifact folder. No e2e test changes.

### 7. `docker/dev/linux-check.sh` (non-Linux hosts)

Runs `cargo clippy --locked --workspace --all-targets -- -D warnings`,
`cargo test --locked -p mindmount-mount --lib -- adapter:: runner::`,
`cargo test --locked -p mindmount-cli --bin mindmount` and
`cargo test --locked -p mindmount-server --bin mindmount-server` (the `keys` unit test is
Linux-only). The header comment drops the feature.

### 8. Playground (decision 10)

- A `token` service, shaped like `keys`: the server image, `user: "0:0"`, `.data/keys` read-only
  at `/keys`, `.data/tokens` at `/tokens`, `./scripts` at `/playground/scripts`, entrypoint
  `/playground/scripts/mint-token.sh` (the server image's `PATH` does not hold the scripts). It
  is in a compose profile, so `up` does not run it; `docker compose run` turns the profile on.
  `PLAYGROUND_TENANT` is passed with `run -e`.
- `mint-token.sh` keeps its arguments; its usage line names `mindmount-server token mint`. It
  calls `mindmount-server token mint` and writes `/tokens/<user>.jwt` through a temporary file
  and `mv`, as today.
- The box mounts `.data/tokens` read-only at `/root/tokens`; its `.data/keys` mount goes.
  `mount.sh` does not change; `as.sh`'s hint for a missing token names the host command.
- The `keys` service keeps its guard (`[ -f /keys/issuer.pub ] || …`); only the binary name in
  it changes to `mindmount-server`.
- `server.toml`'s comment names `mindmount-server token mint`.
- The playground README: minting is
  `docker compose -f docker/playground/docker-compose.yaml run --rm token <user> [scope] [flags]`
  from the host; the file table (the box no longer reads the private key), the "In the box"
  walkthrough, the `--paths` tip, the re-mint tip and the troubleshooting rows follow. `.data/`
  is already git-ignored.

### 9. Docs

- **README:** the development tokens block uses `mindmount-server migrate`, `keys generate`,
  `serve` and `token mint`, and names both `cargo run -p mindmount-cli --` and
  `cargo run -p mindmount-server --`. The CLI intro line "`serve`, `migrate`, `keys`, `token`
  and `mount` are separate and ignore the global `--json`" becomes "`mount` ignores the global
  `--json`". The configuration section's `mindmount serve --config` and the
  `MINDMOUNT_MIGRATE_DATABASE_URL` row. The deployment steps, including "Several instances"
  (`mindmount-server serve`, `mindmount-server migrate`). The Mount section: "built with
  `--features mount`" becomes "part of every Linux build of `mindmount`". The e2e paragraph:
  `MINDMOUNT_E2E_BINARIES`. The dated benchmark record ("release builds from
  `docker/mount/Dockerfile`") stays as written, with "(now the `Dockerfile`'s `mount` target)"
  added. A short note on the CLI's logging: stderr, `RUST_LOG`, the default,
  `MINDMOUNT_LOG_FORMAT`. The Mount section lists `--quiet` (`MINDMOUNT_QUIET`), and the "Mount settings" table
  gains `quiet` (default `false`: hide the mount's start, stop and save-report lines).
- **`mindmount.example.toml`:** the issuer comment names `mindmount-server keys generate` and
  `mindmount-server token mint`.
- **`AGENTS.md`:** the crates table (`mindmount-server` also builds the `mindmount-server`
  binary; `mindmount-cli` is the `mindmount` binary, with `mount` on Linux); the commands list
  loses the two mount-feature lines and gains the dependency check; "How to test" says
  `cargo test --workspace` on Linux covers the mount command, and `linux-check.sh` is the
  Linux-only check on non-Linux hosts.
- **The mount design spec** (`docs/specs/2026-10-24-mindmount-mount-design.md`), which
  `AGENTS.md` keeps current: the crate tree line 89 (`mindmount mount`, Linux only) and the
  packaging lines 643–644 (the `Dockerfile`'s `mount` target holds the `mindmount` binary), and
  the mount's options gain `--quiet` (`MINDMOUNT_QUIET`) and the `quiet` setting.
- Other specs and the plans are a record and stay as they are. No glossary change: the two
  binary names are product names, not new terms.

## Error handling

No new failure modes. Each binary's exit codes stay as today: clap's usage errors exit 2, a
failed server-side command prints `Error: …` and exits 1, an API command prints through its
printer and exits 1. `mindmount serve` and the other moved commands get clap's usual
"unrecognized subcommand" error (exit 2).

## Testing

**Unit (no Docker):** these move to the server binary unchanged in substance:
`keys::a_failed_write_names_the_key_file`, three `token` tests parsing through the server's `Cli`
(`mint_refuses_a_relative_path_at_parse_time`, `a_missing_key_file_is_named_in_the_error`,
`mint_rejects_a_ttl_that_does_not_fit_a_u32`), and
`lifecycle::only_a_missing_configuration_counts_as_no_rules`. `mint_keeps_its_own_tenant` and
its doc comment are deleted: the server binary has no global `--tenant` to collide with. The
CLI's mount parse tests in `main.rs` now run on every Linux `cargo test`. New CLI unit tests for
decision 13: the filter choice (a function of `RUST_LOG`, the command, `--quiet` and the file's
`quiet`) gives `RUST_LOG` when set, `warn` for a quiet mount by flag or by file, and the default
otherwise; `mount -q` and `--quiet` set the flag; a settings file with `quiet = true` parses.
`MINDMOUNT_QUIET` has no unit test (setting a variable in a test is `unsafe` in edition 2024 and
races other tests); the task review checks its attribute. Logging is
not mount behaviour in the core, so there is no core or e2e test.
`cli_definition_is_valid` gets a twin for the server's `Cli`.

**Integration:** `crates/mindmount-cli/tests/it/local.rs` moves to
`crates/mindmount-server/tests/it/commands.rs` (a module of the server's `it` binary) and runs
`CARGO_BIN_EXE_mindmount-server`: `keys generate` writes a `0600` key and refuses to replace it
without `--force`; `migrate --help` hides the database URL; `migrate --s3-lifecycle` installs
the rule twice. The CLI's other `it` modules do not change.

**CI:** the dependency check (section 3). `cargo test --workspace` on Linux. The PR states that
the e2e job ran with the two binaries from the kept build step.

**Mount e2e:** `run.sh` with the two prebuilt binaries in CI; unchanged tests.

**Manual, once:** the playground from a clean `.data/`: `up --build --wait`, mint two tokens with
the `token` service, mount, and run the README walkthrough.

## Non-goals

- Mount traces: spans in the client and the mount, with trace context sent to the server.
- Tuning the CLI's own dependencies (`tokio`'s `full`, `reqwest` defaults, the TLS backend).
- Release build settings (`strip`, `lto`, `codegen-units`), release artifacts and `--version`.

## Done when

- Both binaries build, and the workspace tests pass on Linux.
- The dependency check runs in CI.
- The PR records, before and after, the size of the `mindmount` release binary on Linux
  (aarch64, this dev box) and the number of crates in the CLI's normal dependency tree. "Before"
  is `cargo build --release -p mindmount-cli --features mount` and
  `cargo tree -p mindmount-cli -e normal --features mount --prefix none --no-dedupe | sort -u | wc -l`,
  measured once before any code change; "after" is the same without `--features mount`. These
  numbers are evidence, not a gate.
