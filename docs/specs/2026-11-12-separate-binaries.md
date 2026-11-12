# Separate binaries: design

**Status:** design pre-reviewed by the owner proxy in a brainstorming session, 2026-11-12. Waits
for the owner's review.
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

- **One binary**, `mindmount`, built from `crates/mindmount-cli`. Its `Cargo.toml` depends
  unconditionally on `mindmount-server`, `sqlx` and `aws-config`/`aws-sdk-s3`.
- **Logging for every command goes through the server.** `main()` calls
  `mindmount_server::telemetry::init_tracing()` before parsing arguments
  (`crates/mindmount-cli/src/main.rs:60`). That sets up `tracing-subscriber` with the default
  filter `info` (`telemetry.rs`, `DEFAULT_LOG_FILTER`), JSON with `MINDMOUNT_LOG_FORMAT=json`,
  and an OTLP exporter when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
- **Server-side commands in the CLI crate:** `serve` (`main.rs`, calls
  `mindmount_server::app::serve`); `migrate` (`commands/migrate.rs`, with `--s3-lifecycle` in
  `lifecycle.rs`, the only user of the AWS SDK); `keys generate` (`commands/keys.rs`) and
  `token mint` (`commands/token.rs`), both through `mindmount_server::auth::dev`. Their defaults
  (`DEV_KEYS_DIR`, `DEV_ISSUER`, `DEV_AUDIENCE`, `DEV_SCOPE`, `DEV_TOKEN_TTL_SECONDS`) live in
  `commands/mod.rs`.
- **Global connection flags.** `--server`, `--token`, `--token-file` and `--tenant` (with their
  `MINDMOUNT_*` variables) and `--json` are global on every subcommand, including the
  server-side ones. `token mint --tenant` shares its id with the global `--tenant`; a unit test
  in `token.rs` checks that clap keeps the subcommand's own value.
- **The `mount` cargo feature** (`mount = ["dep:mindmount-mount", "dep:toml"]`) gates the
  `mount` subcommand with `#[cfg(all(feature = "mount", target_os = "linux"))]`. `fuser` 0.18
  has no default features; only its optional `libfuse*` features use `pkg-config`, so a Linux
  build needs no libfuse.
- **Mount logs.** The mount's only `info` lines are in `crates/mindmount-mount/src/runner.rs`:
  `mounted` (line 74), `the FUSE loop ended` (line 250) and the shutdown save pass with its
  `saved`/`failed` counts (line 267). The e2e `run.sh` prints mount-b's last log lines after
  SIGTERM, and the playground sends mount logs to `/var/log/mindmount-<user>.log`.
- **Test-only links.** `mindmount-testkit` depends on `mindmount-server` and
  `mindmount-client`; the CLI, mount and server crates take the testkit as a dev-dependency, and
  `mindmount-server` takes `mindmount-client` as a dev-dependency. The CLI's
  `tests/it/local.rs` runs `keys` and `migrate` through `CARGO_BIN_EXE_mindmount`.
- **CI** (`.github/workflows/ci.yml`, check job): clippy twice (without and with
  `--features mindmount-cli/mount`), `cargo test --workspace`, then
  `cargo test -p mindmount-cli --features mount --bin mindmount` for the mount command's own
  tests, then `cargo test -p mindmount-cli --features mount --no-run` to build the binary that
  the mount e2e job takes as an artifact (`target/debug/mindmount`).
- **Docker.** The `Dockerfile` builds one binary (`-p mindmount-cli --features mount`) and copies
  it into both the `server` image (`ENTRYPOINT ["mindmount"]`, `CMD ["serve"]`) and the `mount`
  image. `BINARY_SOURCE=prebuilt` copies that one file from the `mindmount-binary` build context;
  the e2e `run.sh` fills it from `MINDMOUNT_E2E_BINARY`.
- **The playground** (`docker/playground/`) runs `mindmount keys generate` in a one-shot `keys`
  service from the server image. Its `box` service runs the mount image with `.data/keys` mounted,
  and `scripts/mint-token.sh` runs `mindmount token mint` inside the box.
- **Docs** name the old commands in the README (development tokens, CLI intro, config table,
  deployment steps including "Several instances", the Mount section's `--features mount`, the
  benchmark notes' `MINDMOUNT_E2E_BINARY` and a reference to `docker/mount/Dockerfile`, which
  no longer exists), in `AGENTS.md` (crates table, commands, how to test), in
  `docker/dev/linux-check.sh` and in the playground README.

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
   operator reads. `RUST_LOG` replaces the default whole.
10. **The playground mints tokens from the host.** A one-shot `token` service from the server
    image runs `mint-token.sh` and writes `.data/tokens/<user>.jwt`. The box mounts
    `.data/tokens` read-only and no longer holds the private key.
11. **No test of clap's own behaviour.** No test that `mindmount serve` is refused (the CLI's
    command enum has no `Serve`, and the `cargo tree` check keeps the server code out), and no
    test of the default filter string.

## Design

### 1. The server binary

`crates/mindmount-server/Cargo.toml` gains:

```toml
[[bin]]
name = "mindmount-server"
path = "src/bin/mindmount-server/main.rs"
```

and the dependencies `clap` (`derive`, `env`), `aws-config` and `aws-sdk-s3` (the features the CLI
uses today, with their comment). The library (`src/lib.rs`) gains nothing.

The binary's source, moved from the CLI crate with its unit tests:

| File | From | Holds |
|---|---|---|
| `src/bin/mindmount-server/main.rs` | `cli/src/main.rs` (parts) | `Cli`, `Command`, `main`, the `Error: …` exit path |
| `keys.rs` | `cli/src/commands/keys.rs` | `keys generate` |
| `token.rs` | `cli/src/commands/token.rs` | `token mint` |
| `migrate.rs` | `cli/src/commands/migrate.rs` | `migrate` |
| `lifecycle.rs` | `cli/src/lifecycle.rs` | the S3 lifecycle rule |

The `DEV_*` constants move with the commands that use them. The CLI shape:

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
  change. Without the global connection flags, `token mint --tenant` is simply its own flag.
- `main` calls `mindmount_server::telemetry::init_tracing()` for every command and shuts the
  tracer provider down on exit, as the CLI does today.
- Every error prints `Error: {error:?}` and exits 1, as `local_outcome` does today.

### 2. The CLI

`crates/mindmount-cli/Cargo.toml`:

- Drops `mindmount-server`, `sqlx`, `aws-config` and `aws-sdk-s3`. `chrono` becomes a
  dev-dependency: after `token mint` leaves, only a test in `commands/history.rs` uses it.
- `mindmount-mount` and `toml` move to `[target.'cfg(target_os = "linux")'.dependencies]`, so a
  macOS build of the CLI compiles neither. The `[features]` section goes.
- Gains `tracing-subscriber` (`env-filter`, `json`).

`tracing-subscriber` moves to `[workspace.dependencies]` with those two features; the server and
the CLI both take it with `.workspace = true`.

Source:

- `serve`, `migrate`, `keys` and `token` leave `Command`, `commands/mod.rs` and `main.rs`;
  `lifecycle.rs` and the moved command files are deleted. `local_outcome` stays for `mount`.
- `#[cfg(all(feature = "mount", target_os = "linux"))]` becomes `#[cfg(target_os = "linux")]`
  everywhere in the crate. The mount unit tests in `main.rs` then run in every Linux
  `cargo test`.
- The `print_stdout` `#[expect]` in `main.rs` ("the local commands print their one-line
  result") goes if nothing in `main.rs` prints any more; otherwise its reason is updated.
- The connection flags and `--json` stay global; the README line "`serve`, `migrate`, `keys`,
  `token` and `mount` are separate and ignore the global `--json`" becomes "`mount` ignores the
  global `--json`".

**Logging** (`src/logging.rs`, called first in `main`):

- Text logs on stderr. JSON when `MINDMOUNT_LOG_FORMAT=json` (case-insensitive, as the server).
- The filter comes from `RUST_LOG`; without it, the named constant
  `DEFAULT_LOG_FILTER = "warn,mindmount_mount=info"` (decision 9).
- No OpenTelemetry: the `OTEL_*` variables do nothing in the CLI. The client and the mount have
  no spans, so an exporter would send empty traces (mount traces are a non-goal).
- Logging setup cannot fail in a way the CLI must report: `try_init` errors are ignored, so
  `main` no longer has an early-exit path before parsing.

### 3. The dependency check

A step in CI's check job, after clippy:

it runs `cargo tree --locked -p mindmount-cli -e normal --target all --prefix none` and fails
when a line names the crate `mindmount-server`, `sqlx` or `aws-sdk-s3` (exact crate names, not
prefixes such as `sqlx-core`), printing those lines. It also fails when `cargo tree` itself
fails, so a broken command never passes. `--target all` counts the Linux-only and macOS-only
dependencies too. The plan may write it as a small script under `docker/dev/` if the inline form
is hard to read; either way the same check goes into `AGENTS.md`'s command list, so a developer
can run it before a PR.

### 4. CI

- "Clippy (mount feature)" and "Test (mount feature)" go: `cargo clippy --all-targets` and
  `cargo test --workspace` on the Linux runner now build and test the mount command.
- "Build the binary for the end-to-end job" goes. `cargo test --workspace` already builds
  `target/debug/mindmount` (with `mount`) and `target/debug/mindmount-server` for their crates'
  integration tests, with the dev-dependencies' features, so no dependency compiles again.
- The artifact uploads both files; the mount e2e job downloads them into one folder and passes
  that folder to `run.sh` (section 6).

### 5. Dockerfile

- One build stage: `cargo build --locked --release -p mindmount-server -p mindmount-cli`, then
  copies `target/release/mindmount` and `target/release/mindmount-server` out of the cache mount.
- The `prebuilt` stage copies both files from the `mindmount-binary` context.
- `server` image: `/usr/local/bin/mindmount-server` only, `ENTRYPOINT ["mindmount-server"]`,
  `CMD ["serve"]`. User, ports and packages unchanged.
- `mount` image: `/usr/local/bin/mindmount` only, entrypoint and command unchanged.
- The header comment loses "The mount feature only adds the `mount` subcommand" and says each
  image holds one binary.

Compose files that run the server image with `["migrate"]` or `["serve", …]` (root
`docker-compose.yaml`, `docker/mount/docker-compose.example.yaml`, the e2e stack, the
playground) keep their `command` lines; only the entrypoint changes. An `entrypoint` that names
the binary (the playground's `keys` service) changes to `mindmount-server`.

### 6. Mount e2e

`run.sh`'s `MINDMOUNT_E2E_BINARY` (one file) becomes `MINDMOUNT_E2E_BINARIES`: a folder that
holds both `mindmount` and `mindmount-server` for the Docker host's CPU. `run.sh` checks both
files exist and copies them into its temporary build context. CI sets it to the artifact folder.
No e2e test changes.

### 7. `docker/dev/linux-check.sh` (non-Linux hosts)

Runs `cargo clippy --locked --workspace --all-targets -- -D warnings`,
`cargo test --locked -p mindmount-mount --lib -- adapter:: runner::` and
`cargo test --locked -p mindmount-cli --bin mindmount`. The header comment drops the feature.

### 8. Playground (decision 10)

- A `token` service, shaped like `keys`: the server image, `user: "0:0"`, `.data/keys` read-only
  at `/keys`, `.data/tokens` at `/tokens`, `./scripts` at `/playground/scripts`, entrypoint
  `mint-token.sh`. It is started only on demand (a compose profile, so `up` does not run it).
- `mint-token.sh` keeps its usage line, calls `mindmount-server token mint`, and writes
  `/tokens/<user>.jwt` (through a temporary file and `mv`, as today).
- The box mounts `.data/tokens` read-only at `/root/tokens`; its `.data/keys` mount goes.
  `as.sh` and `mount.sh` do not change.
- The `keys` service's entrypoint runs `mindmount-server keys generate --out /keys`.
- The playground README: minting is
  `docker compose -f docker/playground/docker-compose.yaml run --rm token <user> [scope] [flags]`
  from the host; the file table, the "In the box" walkthrough, the `--paths` tip, the re-mint tip
  and the troubleshooting rows follow. `.data/` is already git-ignored.

### 9. Docs

- **README:** the development tokens block uses `mindmount-server migrate`, `keys generate`,
  `serve` and `token mint`, and names both `cargo run -p mindmount-cli --` and
  `cargo run -p mindmount-server --`. The CLI intro line (section 2). The configuration
  section's `mindmount serve --config` and the `MINDMOUNT_MIGRATE_DATABASE_URL` row. The
  deployment steps, including "Several instances" (`mindmount-server serve`,
  `mindmount-server migrate`). The Mount section: "built with `--features mount`" becomes
  "part of every Linux build of `mindmount`". The benchmark notes: `MINDMOUNT_E2E_BINARIES`,
  and `docker/mount/Dockerfile` becomes the `Dockerfile`'s `mount` target. A new short note
  on the CLI's logging (`RUST_LOG`, default, `MINDMOUNT_LOG_FORMAT`).
- **`AGENTS.md`:** the crates table (`mindmount-server` also builds the `mindmount-server`
  binary; `mindmount-cli` is the `mindmount` binary with `mount` on Linux); the commands list
  loses the two mount-feature lines and gains the dependency check; "How to test" says
  `cargo test --workspace` on Linux covers the mount command, and the Linux-only check is
  `linux-check.sh` on non-Linux hosts only.
- Specs and plans already in `docs/` are a record and stay as they are. No glossary change: the
  two binary names are product names, not new terms.

## Error handling

No new failure modes. Each binary's exit codes stay as today: clap's usage errors exit 2, a
failed server-side command prints `Error: …` and exits 1, an API command prints through its
printer and exits 1. `mindmount serve` and the other moved commands get clap's usual
"unrecognized subcommand" error (exit 2).

## Testing

**Unit (no Docker):** the moved unit tests run in the server binary unchanged in substance
(`keys::a_failed_write_names_the_key_file`, the four `token` tests parsing through the server's
`Cli`, `lifecycle::only_a_missing_configuration_counts_as_no_rules`). The CLI's mount parse tests
in `main.rs` now run on every Linux `cargo test`. `cli_definition_is_valid` gets a twin for the
server's `Cli`.

**Integration:** `crates/mindmount-cli/tests/it/local.rs` moves to
`crates/mindmount-server/tests/it/commands.rs` (a module of the server's `it` binary) and runs
`CARGO_BIN_EXE_mindmount-server`: `keys generate` writes a `0600` key, refuses to replace without
`--force`; `migrate --help` hides the database URL; `migrate --s3-lifecycle` installs the rule
twice. The CLI's other `it` modules do not change.

**CI:** the dependency check (section 3). `cargo test --workspace` on Linux.

**Mount e2e:** `run.sh` with the two prebuilt binaries in CI; unchanged tests.

**Manual, once:** the playground from a clean `.data/`: `up --build --wait`, mint two tokens with
the `token` service, mount, and run the README walkthrough.

## Non-goals

- Mount traces: spans in the client and the mount, with trace context sent to the server.
- Tuning the CLI's own dependencies (`tokio`'s `full`, `reqwest` defaults, the TLS backend).
- Release build settings (`strip`, `lto`, `codegen-units`), release artifacts and `--version`.
- A schema check in `serve` at start (a later initiative).

## Done when

- Both binaries build, and the workspace tests pass on Linux.
- The dependency check runs in CI.
- The PR records, before and after, the size of the `mindmount` release binary on Linux
  (aarch64, this dev box) and the number of crates in the CLI's normal dependency tree. "Before"
  is `cargo build --release -p mindmount-cli --features mount` and
  `cargo tree -p mindmount-cli -e normal --features mount --prefix none | sort -u | wc -l`,
  measured once before any code change; "after" is the same without `--features mount`. These
  numbers are evidence, not a gate.
