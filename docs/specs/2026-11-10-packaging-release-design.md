# Packaging and release: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `P1` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `R1`, `N1`.

Names in this spec are the working names (`agent-fs`). `R1` renames them mechanically; every
artifact, image and crate name below follows the rename.

## Problem

Today one binary, `agent-fs` (crate `agent-fs-cli`, `crates/agent-fs-cli/src/main.rs`), carries
five jobs:

- `serve` and `migrate`: the server and its database and S3 setup. These pull in
  `agent-fs-server`, `sqlx` and `aws-sdk-s3` (see `crates/agent-fs-cli/Cargo.toml`).
- `keys` and `token`: development key pairs and tokens.
- The API commands (`ls`, `cat`, `grep`, ...): a plain HTTP client.
- `mount`, behind the `mount` Cargo feature and `cfg(target_os = "linux")`.

Consequences:

- A user who wants a CLI downloads the server and the whole S3 and Postgres stack with it.
- A sandbox image that only needs the mount carries `serve`.
- Two Dockerfile targets (`server`, `mount` in the root `Dockerfile`) are the same build with
  a different base image, built with `--features mount`.
- Nothing is released: there is no tag workflow, no checksums, no macOS or arm64 mount
  binary, no Homebrew formula. CI (`.github/workflows/ci.yml`) only checks.
- The mount exists for Linux only. `N1` adds a macOS NFS backend; macOS users need a binary.

Owner decision (2026-11-10): ship **separate server, CLI and mount artifacts**.

## Goals

- Three binaries, each built from the crate that owns its code, with no feature flag that
  changes what a binary is.
- Release artifacts per tag: server (Linux x86_64 and arm64), CLI and mount (Linux x86_64 and
  arm64, macOS arm64 and x86_64), container images for the server and the mount sidecar
  (multi-arch), checksums, provenance.
- `brew install` of the CLI and mount on macOS and Linux through a tap.
- One workspace version (`0.1.0`) and one pinned toolchain.
- A reference compose deployment that follows the production setup of the README.

## Non-goals

- No publish to crates.io (`publish = false` stays), no `.deb` or `.rpm`, no Windows.
- No Helm chart (roadmap, "After v0.1").
- No macOS server binary: macOS developers run the server image in Docker.
- No auto-update mechanism in the binaries.

## Design

### 1. Binaries and crates

| Binary | Crate | Contents | Targets |
|---|---|---|---|
| `agent-fs-server` | `agent-fs-server` (gains a `[[bin]]`) | `serve`, `migrate`, `keys`, `token` | Linux x86_64, arm64 |
| `agent-fs` | `agent-fs-cli` | the API commands (`ls`, `cat`, `grep`, `history`, `acl`, ...) | Linux, macOS, x86_64 and arm64 |
| `agent-fs-mount` | `agent-fs-mount` (gains a `[[bin]]`) | `mount <dir>` | Linux (FUSE), macOS (NFS, `N1`) |

Reasons for each placement:

- **`serve` and `migrate`** need the server library, `sqlx` and `aws-sdk-s3` (for
  `migrate --s3-lifecycle`, `crates/agent-fs-cli/src/lifecycle.rs`). They move from
  `agent-fs-cli` (`src/commands/migrate.rs`, `src/lifecycle.rs`, and the `Serve` arm in
  `main.rs`) into `agent-fs-server` under `src/bin/main.rs` plus a `src/admin/` module. The
  server crate gains `clap` and the `aws-config` and `aws-sdk-s3` dependencies from the CLI.
- **`keys` and `token`** (`src/commands/keys.rs`, `token.rs`) are issuer tooling: they
  generate the signing key pair the server verifies and mint tokens with it. They follow the
  server binary because they are used by whoever operates the issuer and need no connection
  to a server. They are documented as development and operator tools, as today.
- **The CLI** keeps only commands that talk HTTP through `agent-fs-client`. Its dependency
  list shrinks to `agent-fs-client`, `agent-fs-proto`, `clap`, `tokio`, `serde_json`,
  `tracing` and the output code. It drops `agent-fs-server`, `sqlx`, `aws-*`, `toml`. Tracing
  initialisation is today `agent_fs_server::telemetry::init_tracing` (OTLP export included);
  the CLI gets a plain `tracing-subscriber` setup instead and the OTLP export stays
  server-only.
- **The mount** gets its own binary because it is deployed alone: a sandbox sidecar image
  needs it and nothing else. `crates/agent-fs-cli/src/mount.rs` (`MountArgs`, `mount_config`)
  moves into `crates/agent-fs-mount/src/bin/main.rs`. The `mount` Cargo feature of the CLI
  and the CI lines that use it (`clippy --features agent-fs-cli/mount`,
  `test ... --features mount --bin agent-fs`) are deleted.
- **Shared connection flags** (`--server`, `--token`, `--token-file`, `--tenant`, today
  `commands::Connection` in `crates/agent-fs-cli/src/commands/mod.rs`) are needed by the CLI
  and the mount. They move to `agent-fs-client` behind a Cargo feature `clap`
  (`ConnectionArgs`, building the `Client` and the auth). Both binaries enable it. No new crate
  (YAGNI).
- **Backends in the mount crate:** `adapter.rs` (FUSE, `fuser`) stays Linux-only
  (`[target.'cfg(target_os = "linux")'.dependencies] fuser`). The NFS backend from `N1` is
  `cfg(target_os = "macos")` (and may be compiled on Linux for the Docker tests per the `N1`
  spec). The binary picks the backend by target OS; there is no runtime flag and no Cargo
  feature that changes it. `agent-fs-mount` builds on macOS today for its `core` module
  (see mount design: "builds on macOS"); the binary adds the NFS entry point there.
- **Static versus dynamic.** The CLI is built as a static musl binary on Linux if the build
  passes (`rustls`, no OpenSSL, no `libfuse`): `x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl`. The server likewise. The mount on Linux uses `fuser` 0.18
  without `libfuse` (it calls `fusermount3`), so musl is expected to work too, but this is
  checked by the plan (`ldd` on the artifact). If any binary needs glibc, it is built on the
  oldest supported runner (`ubuntu-22.04`, glibc 2.35) so it runs on newer systems.

After the split, a user can still run a whole dev stack: the playground scripts that call
`agent-fs keys generate` (`docker/playground/docker-compose.yaml`, `scripts/mint-token.sh`)
call `agent-fs-server keys generate`. The list of files to update is found with
`grep -rn "agent-fs keys\|agent-fs token\|agent-fs serve\|agent-fs migrate\|agent-fs mount"`
(README, `docker/`, `CLAUDE.md`, specs that are living documents, tests).

**Compatibility:** pre-1.0 and not yet released, so the old subcommands are removed, not
aliased.

### 2. Versioning and toolchain

- **Workspace version.** `[workspace.package]` in `Cargo.toml` gets `version = "0.1.0"`; every
  crate uses `version.workspace = true`. The internal path dependencies
  (`agent-fs-client = { version = "0.1.0", path = ... }`) move to `[workspace.dependencies]`
  with `path` only (the crates are not published, so no version is needed on them), so a
  version bump is one line. `Cargo.lock` is committed (it already is) and every release build
  uses `--locked`.
- **Tag rule.** A release is a git tag `vMAJOR.MINOR.PATCH` that equals the workspace
  version. The release workflow's first job fails if `v${version}` does not match the tag, if
  the tag is not on `main`, or if `CHANGELOG.md` has no section for the version.
- **`CHANGELOG.md`** (new, Keep a Changelog style, one section per release). Release notes
  of the GitHub release are that section.
- **Pre-releases.** Tags with a suffix (`v0.1.0-rc.1`) publish as GitHub pre-releases, and do
  not move the `latest` image tag or update the Homebrew tap.
- **Toolchain.** `rust-toolchain.toml` already pins `1.99.1` with `rustfmt` and `clippy`. It
  is the single source. Three other places repeat it today and must agree: `ci.yml`
  (`dtolnay/rust-toolchain@1.99.1`), the root `Dockerfile` (`rust:1.99.1-bookworm`) and
  `rust-version = "1.99"` in `Cargo.toml`. A small CI step (`scripts/check-toolchain.sh`)
  reads `rust-toolchain.toml` and fails if any of the three differs. The release workflow
  installs the toolchain from the file (`dtolnay/rust-toolchain` with
  `toolchain: ${{ steps.pin.outputs.channel }}` read from the file), so a bump is one PR that
  edits the file and the two literals the check names.

### 3. Release workflow (`.github/workflows/release.yml`)

Trigger: `push` of tags `v*`. Permissions at the top: `contents: read`; jobs that need more
say so (`contents: write` to create the release, `packages: write` for images,
`id-token: write` and `attestations: write` for provenance). Actions are pinned to a commit
SHA (not a tag) in this workflow, since it holds release credentials.

Jobs:

1. **`verify`**: tag-versus-version check above; then the same checks as `ci.yml`
   (`fmt`, `clippy`, `cargo test --locked --workspace`) on the tagged commit. A release never
   ships code that CI did not pass; the mount e2e (`docker/mount-e2e/run.sh`) is required to
   have passed on the commit (checked with `gh run list --commit`), not re-run.
2. **`build`** (matrix):

   | Runner | Target | Packages |
   |---|---|---|
   | `ubuntu-24.04` | `x86_64-unknown-linux-musl` | server, CLI, mount |
   | `ubuntu-24.04-arm` | `aarch64-unknown-linux-musl` | server, CLI, mount |
   | `macos-14` (arm64) | `aarch64-apple-darwin` | CLI, mount |
   | `macos-14` | `x86_64-apple-darwin` (cross, `rustup target add`) | CLI, mount |

   Each job runs `cargo build --locked --release --target T -p <crate> --bin <bin>` for its
   packages, runs `<bin> --version` where the runner can execute it (not for the cross
   build), and packs `agent-fs-<version>-<target>.tar.gz` containing the binary, `LICENSE`,
   `NOTICE` (`D1`) and `README` excerpt. The server and mount are separate tarballs from the
   CLI: `agent-fs-server-<version>-<target>.tar.gz`, `agent-fs-mount-<version>-<target>.tar.gz`,
   `agent-fs-<version>-<target>.tar.gz`. Binaries are stripped (`strip = "symbols"` in a
   `[profile.release]` of the workspace `Cargo.toml`, plus `lto = "thin"` and
   `codegen-units = 1` only if the plan shows a size or speed benefit; the dev profile's
   `debug = false` already stays as it is).

   macOS binaries are ad-hoc signed (`codesign -s -`; the Rust linker already does it for
   arm64). They are not notarized (see "Open questions"). Homebrew installs avoid the
   quarantine flag that blocks an unnotarized download, and the README tells `curl` users that
   `curl` does not set it.
3. **`images`**: builds and pushes multi-arch (`linux/amd64`, `linux/arm64`) images to
   `ghcr.io/<owner>/agent-fs-server` and `ghcr.io/<owner>/agent-fs-mount` with
   `docker buildx`, tags `<version>`, `<major>.<minor>` and `latest` (stable releases only).
   The images are assembled from the **already built musl binaries** of the `build` job
   (`docker/release/server.Dockerfile`, `docker/release/mount.Dockerfile`, `COPY` from the
   artifact directory), not rebuilt, so the image contains the same bytes as the tarball.
   Details in section 4. Images are signed by digest with `cosign sign` (keyless, GitHub OIDC).
4. **`release`**: needs `verify`, `build` and `images`; downloads the artifacts, writes
   `SHA256SUMS` (one line per tarball), creates the GitHub release with the changelog section
   as notes and uploads tarballs and `SHA256SUMS`.
5. **`attest`**: `actions/attest-build-provenance` over every tarball and over the image
   digests: GitHub's artifact attestations (SLSA provenance, signed with Sigstore, free for
   public repositories). Users verify with `gh attestation verify <file> --repo <owner>/agent-fs`.
   `SHA256SUMS` is itself attested. This is the cheap signing level for v0.1: no key to
   manage. A detached GPG signature is not added.
6. **`tap`** (stable releases only): updates the Homebrew tap (section 5).

CI (`ci.yml`) changes: remove the two `mount`-feature steps; add `cargo build --locked -p
agent-fs-server -p agent-fs-cli -p agent-fs-mount` implicitly covered by `clippy --all-targets`;
add the toolchain check; add a matrix leg that compiles the CLI and mount on `macos-14` (build
only, no mount run, per the rule that nothing is mounted on a Mac host).

### 4. Container images

| Image | Base | Contents | User | Entrypoint |
|---|---|---|---|---|
| `agent-fs-server` | `debian:bookworm-slim` | `agent-fs-server`, `ca-certificates` | `10001:10001` (numeric) | `agent-fs-server`, default `serve` |
| `agent-fs-mount` | `debian:bookworm-slim` | `agent-fs-mount`, `ca-certificates`, `fuse3`, `user_allow_other` in `/etc/fuse.conf` | root (FUSE needs `SYS_ADMIN`) | `agent-fs-mount` |

These are the stages of today's root `Dockerfile` (`server`, `mount`), kept, with the binary
names changed. The root `Dockerfile` stays as the **development** build (builds from source,
used by `docker-compose.yaml`, the playground, `mount-e2e` and `mount-bench`); its `build`
stage builds the three packages and the two stages copy the right binary. The release
Dockerfiles under `docker/release/` copy prebuilt binaries instead. A CI check builds both
variants' `--version` output and compares it.

Both images expose and document what exists today: server ports 7070 (API) and 9464
(metrics, unauthenticated: not to be published). The server image has no shell tools beyond
the base; migrations run with `agent-fs-server migrate` from the same image.

The mount image's contract stays as in README "Running the mount as a sidecar" and
"Kubernetes" (`rshared`/`rslave` bind mounts or `Bidirectional` propagation,
`stop_grace_period`). Those README sections change only in the command and image names.

A `HEALTHCHECK` is not added to the images (the platform's checks differ); the status-file check (mount) and `GET /health` (server) remain the documented ones.

### 5. Distribution

- **GitHub release:** tarballs, `SHA256SUMS`, attestations.
- **Install script:** `scripts/install.sh` (hosted as a release asset, fetched by URL)
  downloads the right tarball for `uname -sm`, verifies it against `SHA256SUMS`, and installs
  to `~/.local/bin`. It installs the CLI by default; `--with-mount` adds the mount. It never
  uses `sudo` and prints what it did. `curl | sh` is documented, with the checksum path as the
  alternative.
- **Homebrew tap:** a repository `<owner>/homebrew-agent-fs` with `Formula/agent-fs.rb`:
  one formula installing the `agent-fs` and `agent-fs-mount` binaries from the tarballs of the
  user's platform (`on_macos`/`on_linux`, `on_arm`/`on_intel` blocks with url and sha256). The
  formula's `caveats` say that the macOS mount needs no extra kernel extension (it is NFS), and
  how to mount. The `tap` job renders the formula from a template with the new version and the
  checksums from `SHA256SUMS` and opens a commit on the tap repository using a fine-grained
  token stored as the repository secret `HOMEBREW_TAP_TOKEN` (limited to that one repository,
  contents write). `brew install <owner>/agent-fs/agent-fs`, and `brew test` runs
  `agent-fs --version` and `agent-fs-mount --version`.
- **Server:** the image is the supported way; the Linux tarball serves those who run it
  under systemd. A sample unit file is in the reference deployment, not the tarball.

### 6. Reference deployment (`deploy/compose/`)

A compose project operators copy, distinct from the developer stacks (which use s3mock, open
mode and the table owner):

```
deploy/compose/
  docker-compose.yaml   # postgres, migrate, db-roles, server (+ optional mount sidecar profile)
  .env.example          # the variables the operator sets; no values for secrets
  postgres.conf         # the production profile from the benchmark harness (B1)
  server.toml           # jwt mode, one issuer, blobs from env
  README.md             # the steps
```

- **`postgres`**: `postgres:16-alpine` with `postgres.conf` mounted
  (`shared_buffers`, `max_locks_per_transaction`, `work_mem` and the rest, with the reasons,
  from `2026-11-10-benchmarks-harness-design.md` section 3), and a named volume. No published
  port.
- **`migrate`**: the server image, `agent-fs-server migrate`, with the owner URL from
  `.env`. Run once, `service_completed_successfully`.
- **`db-roles`**: a one-shot on the `postgres` image running `psql` to create the login role
  `agent_fs_server` as a member of `agent_fs_app` (the group role the migration creates),
  `IF NOT EXISTS`, password from `.env`. This is README "Production setup" item 1 as code:
  the server connects as a non-owner, so row-level security applies.
- **`agent-fs`**: the server image in `jwt` mode, `AGENT_FS_DATABASE_URL` as the non-owner
  role, blobs configured from `.env` for a real S3 bucket (credentials only through the
  environment, never in the file), `restart: unless-stopped`, a read-only root filesystem and
  `no-new-privileges`. Port 7070 is published on `127.0.0.1` by default, with a comment on
  putting a TLS proxy in front. Port 9464 is not published.
- **Issuer:** `server.toml` has the issuer block with `jwks_url` or `public_key_file` as in
  `agent-fs.example.toml`; the README links to the two issuer patterns of `D1`.
- **Profile `mount-sidecar`:** the mount image with the options of
  `docker/mount/docker-compose.example.yaml` (device, `SYS_ADMIN`, shared bind mount). Off by
  default.
- **Profile `dev-s3`:** s3mock, labelled not for production, so a first try works without a
  bucket. The operator's S3 settings and this profile are mutually exclusive in the README.

A CI job (`deploy-smoke`) runs `docker compose -f deploy/compose/docker-compose.yaml --profile dev-s3 up --wait`
under its own project name and `down -v` at the end, then calls `GET /health`. The
check that `deploy/compose/postgres.conf` equals the harness profile is part of it.

## Testing

| Test | Where | Proves |
|---|---|---|
| Existing CLI parse tests (`main.rs`) split into three crates' tests | each crate | the commands exist where moved, with the same flags and `AGENT_FS_*` env names |
| `agent-fs-server migrate` and `keys`/`token` tests | `crates/agent-fs-server/tests/it/` and the moved CLI tests | the admin commands work from the new binary (`migrate` tests use testcontainers as today) |
| `dependency check`: `cargo tree -p agent-fs-cli` has no `sqlx`, `aws-sdk-s3`, `agent-fs-server` | CI step | the CLI really is client-only |
| Build the three bins on the macOS leg | CI | macOS targets compile |
| `scripts/check-toolchain.sh` | CI | the toolchain stays pinned in one place |
| Release dry run: the workflow on a `v0.0.0-test` tag in a fork or with `workflow_dispatch` and `dry-run: true` (build, no release, no push) | manual | tarballs, checksums, the formula render, image build for both arches |
| `docker/mount-e2e/run.sh` | existing | the mount image built from the new targets behaves as before |
| `docker/mount-bench/run.sh --smoke` | `B1` | the benchmark stack builds with the new targets |
| `deploy-smoke` | CI | the reference compose starts and answers |
| Install script test: run in clean Debian and Alpine containers against a local file server with a fake release | CI | download, checksum failure aborts, install path |

## Rollout and compatibility

- `P1` is one PR for the crate split and a second for the release machinery (workflow, tap,
  images, deploy folder, install script), because the split touches every doc and script that
  names a subcommand and should merge first.
- No users yet, so nothing is deprecated. The README, `CLAUDE.md` (Crates table, Commands),
  `docker/`, the playground scripts and the living specs (`2026-10-24-agent-fs-mount-design.md`,
  `2026-11-06-agent-fs-cli-design.md`) are updated in the split PR. Plans and dated reviews are a
  historical record and are not edited.
- Order with other items: `T1` (telemetry) adds a ping to the server and CLI binaries and
  `A1`, `X1` touch the server crate; they should merge before the split or follow it, but not
  be in flight on `crates/agent-fs-cli` during it. The roadmap lists `P1` after `R1` and `N1`,
  so `T1` (after `R1`) can run first; this spec assumes so.
- The first tag is `v0.1.0` on `main` after `G1` passes. Release candidates (`v0.1.0-rc.N`)
  exercise the pipeline first.

## Open questions

1. **macOS notarization.** Needs an Apple Developer ID. Recommended: not for v0.1 (ad-hoc
   signing plus Homebrew); add when direct downloads matter.
2. **`x86_64-apple-darwin`.** Cheap to build with a cross target, but Intel Macs are shrinking.
   Recommended: include it for v0.1 (build only; the formula supports both).
3. **Static musl for the mount.** Expected to work with `fuser` without `libfuse`; the plan
   verifies. Recommended: musl if `ldd` is clean, otherwise glibc on `ubuntu-22.04`.
4. **Image registry.** Recommended: GHCR only for v0.1; Docker Hub later if asked.
5. **Where `keys` and `token` live.** Recommended: the server binary (issuer tooling, no
   server connection). The alternative is a fourth small binary; not worth it.
6. **GitHub owner for the tap and images** depends on the repository's final home (open
   question of `R1`).
