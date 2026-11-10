# Rename: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `R1` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** the owner approves the name.

The working name `mindmount` is a draft. It is not approved. Approval also needs a
trademark search and the domains and handles (organisation, repository, package names).
This spec is the mechanical plan for the day the name is approved. If the owner picks a
different name, replace `mindmount` and `MINDMOUNT` below; nothing else changes. Until `R1`
lands, every other spec and all code say `agent-fs`.

## Problem

The name `agent-fs` is in 285 tracked files. Measured with `git ls-files | xargs grep`
(2026-11-10, tracked files only, so `target/` is excluded):

| Category | Matches | Files | Examples |
|---|---|---|---|
| Hyphenated `agent-fs` | 4,919 | 103 | crate names, binary name, issuer `agent-fs-dev`, audience `agent-fs`, docs |
| Underscored `agent_fs` | 1,307 | 198 | Rust crate identifiers (`agent_fs_proto` 768, `agent_fs_server` 173, `agent_fs_mount` 117, `agent_fs_client` 83, `agent_fs_testkit` 53); the DB role `agent_fs_app` (31); the SQL function `agent_fs_current_tenant` (13) |
| Env vars `AGENT_FS_*` | 225 | 44 | 26 distinct names, see below |
| Headers `x-agent-fs-*` | 77 | 17 | `-tenant`, `-principal`, `-groups`, `-scope`, `-context`, `-metadata`, `-external-key`, `-not-started` |
| Status folder `.agent-fs` | 134 | 30 | `/.agent-fs/status`, `/.agent-fs/errors`; virtual folder in `crates/agent-fs-mount/src/core/virtual_node.rs` and `names.rs` |
| Metric names `agent_fs_http_*` | 12 | 2 | `agent_fs_http_requests_total`, `agent_fs_http_request_duration_seconds` (`crates/agent-fs-server/src/telemetry.rs`) |
| `agentfs` and `AgentFs` | 24 | 10 | `AgentFs` type names (15, for example `AgentFsBackend`), the job-runner advisory lock constant `agentfs1` (`jobs.rs`), the Unix user `agentfs` in the `Dockerfile` |
| Mentions of the product `Ventos` | 31 | 7 | `docs/ventos-integration.md`, README (not a rename, see the table below) |

By area (all name forms): `crates/agent-fs-server` 466, `-mount` 184, `-cli` 130, `-client` 38,
`-testkit` 22, `-proto` 9, `docker/` 157, `README.md` 95, `migrations/` 17, `Cargo.lock` 22,
`.github/` 5, `CLAUDE.md` 13, root `Dockerfile` 12, `docker-compose.yaml` 14,
`agent-fs.example.toml` 9. Historic documents: `docs/plans/` 4,583 matches and the dated
specs 679.

Other places the name appears and the counts above do not show: 216 tracked files live under
`crates/agent-fs-*/` (paths change), 8 plan files and 8 spec files have `agent-fs` in their
file name, the root `agent-fs.example.toml`, and the repository `ventos-ai/agent-fs`. The blob key prefix default (`default_prefix()` in
`crates/agent-fs-server/src/config.rs`) is `"agent-fs"`.

## Goals

- Every product-facing name (crates, binaries, images, env vars, headers, status folder,
  metrics, default issuer and audience, docs, repo) uses the new name, in one PR.
- A grep checklist proves nothing is left, with a short, explicit list of intentional
  leftovers.
- The build, the full test suite and the e2e suite pass after the rename with no
  behaviour change other than names.

## Non-goals

- No behaviour change, no refactor, no formatting churn beyond what `cargo fmt` does after the
  rename.
- No rewrite of history: plans, reviews and the benchmark baseline report keep the old name.
- No logo, copy or marketing changes (`D1`).
- No compatibility layer (see the decision below).

## Design

### 1. Decisions

| Question | Decision | Reason |
|---|---|---|
| Old environment variable names as aliases | **No.** | No users yet and the project is pre-1.0. An alias doubles the config surface (two names per setting, a precedence rule, tests) and has to be removed again. The owner's own environments (playground, the Ventos integration) change in the same PR. |
| Warn when an old variable is set | **No.** | Same reason. If a platform builder complains, a one-time warning is a small follow-up, not part of `R1`. |
| Old HTTP headers accepted | **No.** | The server and mount ship together; there is no deployed mismatch. |
| Old status folder `.agent-fs` | **No alias.** | Mount and server ship in lockstep; a stale mount reads a new server's data only in test setups. |
| Rewriting historic docs | **No.** | `CLAUDE.md` calls plans a historical record. A one-line note at the top of `docs/plans/` is enough: "Written under the name agent-fs." |
| DB objects `agent_fs_app` (role) and `agent_fs_current_tenant()` (function) | **Rename in a new migration** (next free number), not by editing `0001_init.sql`. | `CLAUDE.md`: never edit an applied migration. Postgres renames keep dependencies: role membership, grants and the row-level-security policies refer to the function and role by object id, so `ALTER ROLE ... RENAME` and `ALTER FUNCTION ... RENAME` need no other change. |
| Blob prefix default `agent-fs` | **Change to the new name; dev data is recreated.** | With no users the only data is test data. The prefix is part of every blob key. A bucket that has objects under the old prefix is not read through the new one, and the orphan sweep only walks the new prefix. Said plainly in the PR and the changelog. |
| Job-runner advisory lock `agentfs1` | **Leave as is.** | It is an internal constant, not a name a user sees. Changing it only risks two server versions both running jobs during a rolling deploy. |
| The `Ventos` mentions | **Not part of `R1`.** | They are a different product name. `D1` rewrites `docs/ventos-integration.md` as "a platform that embeds it". |
| Rust identifiers `AgentFs*` | **Rename** to `Mindmount*` (type names), `agent_fs_*` to `mindmount_*`. | One search per form leaves no leftover. |

### 2. Name forms

| Old | New | Where |
|---|---|---|
| `agent-fs` | `mindmount` | binary name, docs, config file names, issuer base, image base, repo |
| `agent-fs-<crate>` | `mindmount-<crate>` | crates and their folders, `-cli`, `-client`, `-mount`, `-proto`, `-server`, `-testkit` |
| `agent_fs` | `mindmount` | Rust identifiers, DB objects |
| `AGENT_FS_` | `MINDMOUNT_` | environment variables |
| `x-agent-fs-` | `x-mindmount-` | HTTP headers |
| `.agent-fs` | `.mindmount` | the status folder |
| `agent_fs_http_` | `mindmount_http_` | Prometheus metrics |
| `AgentFs` | `Mindmount` | Rust type names |
| `agentfs` (Unix user) | `mindmount` | `Dockerfile` |
| `agent-fs-dev` | `mindmount-dev` | development issuer (`DEV_ISSUER` in `crates/agent-fs-cli/src/commands/mod.rs`) |
| audience `agent-fs` | `mindmount` | development audience default and the example config |

Two-form names do not exist elsewhere, so the order of replacement matters only to avoid
partial matches: replace the most specific form first (see the script).

**Environment variable names today (about 26 distinct, from the grep):** `AGENT_FS_AUTH_MODE`,
`_TOKEN`, `_TOKEN_FILE`, `_SHARE_DIR`, `_SERVER`, `_TENANT`, `_MIGRATE_DATABASE_URL`,
`_DATABASE_URL`, `_BLOBS__{BUCKET,ENDPOINT,BACKEND,FORCE_PATH_STYLE,PREFIX}`,
`_METRICS_LISTEN_ADDR`, `_LISTEN_ADDR`, `_CONFIG`, `_URL`, `_LOG_FORMAT`, `_LIMITS__*`,
`_JOBS__*`, `_ISSUER_SECRET` (documented as an example of a variable named by the config),
and the test-only `_TEST_HS`, `_TEST_UNSET_HS`. The server's config loader reads the prefix
through `figment` (`ENV_PREFIX` and `AUTH_MODE_ENV` in `crates/agent-fs-server/src/config.rs`);
the prefix constant changes in one place, the rest are literals in docs, tests, compose files
and the CLI's `#[arg(env = ...)]` attributes.

**Standard names stay:** `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`,
`OTEL_EXPORTER_OTLP_ENDPOINT`, `RUST_LOG`, `POSTGRES_*`.

### 3. The mechanical steps

One branch, one PR, steps in order. Each step ends with `cargo build --workspace` or the check
named.

1. **Folders and files.**
   `git mv crates/agent-fs-X crates/mindmount-X` for the six crates; `git mv
   agent-fs.example.toml mindmount.example.toml`. Plans and dated specs keep their file names
   (historic); living specs that carry the name in the file name
   (`2026-10-24-agent-fs-mount-design.md`, `2026-10-23-agent-fs-server-design.md`,
   `2026-11-06-agent-fs-cli-design.md`) keep their names too, because the roadmap and other
   specs link to them by name. The new specs of this wave use no product name in their file
   names.
2. **Text replacement.** One script, `scripts/rename.sh` (kept in the PR for review, deleted
   after merge), takes the file list from `git ls-files`, excludes the paths in "Not changed",
   and runs `perl -pi` with these replacements in this order:
   1. `x-agent-fs-` to `x-mindmount-`
   2. `AGENT_FS_` to `MINDMOUNT_`
   3. `\.agent-fs\b` to `.mindmount`
   4. `agent-fs-dev` to `mindmount-dev`
   5. `agent-fs-` to `mindmount-` (crate and image names)
   6. `agent_fs_` to `mindmount_` (identifiers, metrics, DB objects, but see the migration
      step: the old migrations are excluded)
   7. `AgentFs` to `Mindmount`
   8. `agent-fs` to `mindmount` (what remains: the binary, prose, audience, prefix)
   9. `agentfs` to `mindmount` except the `agentfs1` constant (exclude `jobs.rs` line by name)
3. **Cargo.** `Cargo.toml` members glob needs no change. Update each crate's `name =` and
   path dependencies (step 2 does), then `cargo update -w` so `Cargo.lock` is rewritten
   (22 lines). Never hand-edit the lock file.
4. **Format and lint.** `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, and
   the mount-feature lint (`docker/dev/linux-check.sh`; after `P1` that step reflects the
   split binaries).
5. **Migration.** Add `migrations/000N_rename_database_objects.sql` (next free number):

   ```sql
   -- Renames the objects the first migration named after the old product name.
   ALTER ROLE agent_fs_app RENAME TO mindmount_app;
   ALTER FUNCTION agent_fs_current_tenant() RENAME TO mindmount_current_tenant;
   ```

   guarded with `IF EXISTS` through a `DO` block if the plan finds a case where the role is
   absent (the `0001` migration creates it only if missing, so an operator may have created it
   earlier under the old name; the rename is then the right move). Server code and tests that
   name the role or call the function (step 2 already rewrote them) must run against the
   post-migration schema. The older migrations are **not** edited and are excluded from step 2.
   An existing deployment's login role stays a member of the renamed group role because
   membership is by id. Operators' scripts that say `IN ROLE agent_fs_app` change; the
   README production steps and the reference deployment (`P1`) are updated by step 2.
6. **Behaviour that is keyed by name.**
   - `default_prefix()` returns `"mindmount"` (decision above).
   - The mount's virtual folder name and its test paths (`names.rs`, `virtual_node.rs`,
     `docker/mount-e2e/tests/`, `docker/playground/`, `docs`) use `.mindmount`.
   - `crates/agent-fs-server/src/telemetry.rs`: `SERVICE_NAME` and the two metric constants.
     Dashboards and alerts on the old metric names are the operator's to update; the README
     "Observability" item lists the new names.
   - `crates/agent-fs-server/src/openapi.rs`: the OpenAPI title. `tests/openapi.rs` asserts the
     metric names (`agent_fs_http_requests_total`) and the header constants; it follows the rename.
   - `T1` (telemetry) and `A1` (the `act` claim) add new names after this item; they use the new
     names from the start (roadmap order: `T1` depends on `R1`).
7. **Docker and CI.** Compose project names (`agent-fs-bench`, `agent-fs-mount-e2e`,
   `agent-fs-playground`, `agent-fs-mount-example`), image tags (`agent-fs-*/server`), cache
   ids in the `Dockerfile` (`agent-fs-cargo-registry`, `agent-fs-target`), the share
   folder default (`/var/lib/docker/agent-fs-share`) and the `ci.yml` variable
   `AGENT_FS_SHARE_DIR` change with step 2. An operator's existing share folder keeps its old name
   on disk; `docker/mount/cleanup-share.sh` takes a path, so it still works. CLAUDE.md "Docker
   hygiene" and the commands block are updated by the same script.
8. **Docs.** README, `CLAUDE.md`, `docs/product/`, the living specs and
   `docs/benchmarks/` future reports use the new name. The baseline report and `docs/plans/` do
   not change (see "Not changed"); add the one-line note at the top of `docs/plans/` only.
9. **Repository.** Rename the GitHub repository (`ventos-ai/agent-fs`), after merge, in the
   settings. GitHub redirects the old URL, including `git` remotes, so the rename is safe at any
   time; update `origin` locally. If the owner moves the repository to a new organisation, that
   is a transfer, done before the first release (`P1`) so release and image URLs are final.
   The names of the organisation, image registry path and Homebrew tap follow the approved name.

### 4. Not changed (the intentional leftovers)

The grep checklist excludes exactly these, and nothing else:

| Path or string | Reason |
|---|---|
| `docs/plans/**` | historical record (`CLAUDE.md`) |
| `docs/specs/2026-10-25-*`, `2026-11-07-*review*`, `2026-11-08-*` and other dated reviews | historical record; the living specs (mount, server, CLI designs) are updated |
| `docs/benchmarks/2026-11-09-baseline-report.md` | it records what was measured under the old names |
| `migrations/0001`..`0005` | applied migrations are never edited |
| `agentfs1` in `crates/mindmount-server/src/jobs.rs` | internal constant (decision above) |
| `Cargo.lock` entries | regenerated, not edited |
| the git history | not rewritten |

### 5. The grep checklist

Run from the repo root after the PR's last commit. Each command must print nothing, except
where the table says what remains. `EXCL` is
`-e docs/plans -e 2026-10-25 -e 2026-11-07 -e 2026-11-08 -e baseline-report -e migrations/000[1-5]`.

```bash
# 1. no old name in any tracked file, outside the intentional leftovers
git ls-files | grep -v $EXCL | xargs grep -n -I -i -E 'agent[-_ ]?fs|agentfs'
# expected: only the lines of the living specs that describe the rename itself
#           (this spec) and `agentfs1` in jobs.rs

# 2. no old name in a tracked file or directory name
git ls-files | grep -i -E 'agent[-_]fs' | grep -v -e docs/plans -e docs/specs
# expected: empty

# 3. no old crate or env prefix in the lock file or manifests
grep -n -E 'agent[-_]fs' Cargo.lock Cargo.toml crates/*/Cargo.toml    # empty
grep -rn 'AGENT_FS_' .github docker deploy README.md CLAUDE.md          # empty

# 4. no old name in built artifacts and in a running stack
cargo build --workspace && strings target/debug/mindmount* | grep -i agent.fs   # empty
docker compose -f docker/playground/docker-compose.yaml up -d --build --wait
curl -s localhost:9464/metrics | grep -c agent_fs                       # 0
curl -si localhost:7070/health | grep -i x-agent-fs                     # empty
docker compose -f docker/playground/docker-compose.yaml down -v

# 5. the database has no old object names
psql ... -c "SELECT rolname FROM pg_roles WHERE rolname LIKE 'agent%'"  # 0 rows
psql ... -c "SELECT proname FROM pg_proc WHERE proname LIKE 'agent_fs%'"  # 0 rows
```

Check 1 is also the PR's acceptance command and is run in CI as a "no old name" step added to
`ci.yml` for a limited time (until the first release) with the exclusion list, so a later
branch cannot reintroduce the old name by merging a stale change. The `strings` check uses the
built binary names.

### 6. What else changes for users (all pre-release)

| Surface | Before | After |
|---|---|---|
| CLI binary | `agent-fs` | `mindmount` |
| Server (after `P1`) | `agent-fs-server` | `mindmount-server` |
| Mount (after `P1`) | `agent-fs-mount` | `mindmount-mount` (open question 3) |
| Status folder | `/.agent-fs/status` | `/.mindmount/status` |
| Env | `AGENT_FS_*` | `MINDMOUNT_*` |
| Headers | `x-agent-fs-*` | `x-mindmount-*` |
| Metrics | `agent_fs_http_*` | `mindmount_http_*` |
| Dev issuer, audience | `agent-fs-dev`, `agent-fs` | `mindmount-dev`, `mindmount` |
| Config file example | `agent-fs.example.toml` | `mindmount.example.toml` |
| DB group role, function | `agent_fs_app`, `agent_fs_current_tenant()` | `mindmount_app`, `mindmount_current_tenant()` |
| Blob prefix default | `agent-fs` | `mindmount` |

The JWT audience is configured per issuer, so tokens minted for a platform's own issuer carry
whatever audience the platform configured; only the development default and the example
configuration change. A deployment that kept audience `agent-fs` in its config keeps working.

## Testing

- `cargo test --workspace` (needs Docker) passes: it covers the server, headers, the env
  prefix through `figment` tests in `config.rs`, and the migration (testcontainers apply all
  migrations including the rename; a test asserts that the role `mindmount_app` and the
  function `mindmount_current_tenant` exist and the old ones do not, and that RLS still isolates
  tenants: the existing RLS tests run unchanged apart from names).
- `docker/dev/linux-check.sh` and `docker/mount-e2e/run.sh` pass (the mount's status folder,
  `fsx`, `pjdfstest`).
- `known-pjdfstest-failures.txt` is checked for the old name.
- The grep checklist of section 5 is run and its output attached to the PR.
- A start of the playground in `jwt` mode: mint a token (`mindmount-server token mint` or the
  pre-split `mindmount token mint`), mount, read a file.

## Rollout and compatibility

- Pre-1.0 and no users: no deprecation period and no aliases. The changelog (`P1`) says "the
  project was renamed".
- Merge `R1` when no other branch is open on the crates, because the rename touches about 280
  files and any open branch conflicts. Open branches rebase by running the same script on
  their tree (`scripts/rename.sh` is idempotent), then resolve the rest.
- After `R1`: `T1` and `P1` start; the specs of this wave that use the old name are updated by
  the same script when `R1` runs (they are living, unless dated reviews).
- The owner's deployments (Ventos integration, playground state in `docker/playground/.data`
  keys named by issuer `agent-fs-dev`) are recreated: the playground key pair stays valid but the
  issuer name in `server.toml` changes with the script, and `docs/ventos-integration.md`'s
  issuer name is part of `D1`.

## Open questions

1. **The name.** `mindmount` is a draft. Needs the owner's approval, a trademark search, and
   the domains and handles. The script and this spec need no change for another name.
2. **Repository home.** Rename in place (`ventos-ai/<name>`) or transfer to a new
   organisation before the first release. Recommended: decide before `P1`, so release URLs, image
   paths and the tap are final.
3. **Mount binary name after `P1`.** `mindmount-mount` reads badly. Recommended: keep it; it is
   only a file name, and users type `mount` through the CLI docs or a Homebrew-installed path.
4. **Blob prefix.** Recommended: change it (above). The alternative is to keep `agent-fs` as an
   opaque default so existing dev buckets keep working; it leaves the old name in every blob
   key.
