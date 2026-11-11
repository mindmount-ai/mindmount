# B1 benchmark harness Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A repeatable mount benchmark in the repo (`bench/mount/`: npm, `git clone`, `grep -r`
through a real FUSE mount, judged against local disk with the `G1` limits), a production
Postgres profile shared by the mount bench and the server bench, a `bench-gate` workflow, and
operator docs for the Postgres settings.

**Architecture:** A backend-neutral suite (`bench/mount/suite/`: `run-suite.sh` times the steps,
`metrics.mjs`/`delta.mjs` turn the server's `/metrics` into per-step request counts,
`report.mjs` owns ratios, limits, the grep floor and the exit code) driven by a Linux driver
(`bench/mount/linux/run.sh`) that starts a throwaway compose stack. The Postgres profile is one
file, `bench/mount/postgres.production.conf`, read by the compose stack and (at compile time)
by the testkit when `BENCH_PG_PROFILE=production`.

**Tech Stack:** bash, Node 24 standard library only (`node --test`), Docker Compose v2,
Rust (testkit, server bench), GitHub Actions.

**Spec:** GitHub issue #16 (`gh issue view 16 --comments`): the body is the design, the
comments hold decisions; a later owner comment overrides the body. Context:
`docs/specs/2026-11-10-v0.1-roadmap.md` (gate `G1`), `docs/benchmarks/2026-11-09-baseline-report.md`
(section 6 is what the npm scenario reproduces).

## Global Constraints

- Pre-release: no compatibility code, no aliases, no switches that keep old behaviour. One code path.
- MinIO is banned. s3mock `adobe/s3mock:4.7.0` is the only S3 stand-in. No RustFS.
- No time estimates in docs or plans.
- `report.mjs`, `delta.mjs`, `metrics.mjs`, `header.mjs` use only Node's standard library; a driver needs only `node` (24) and `bash`.
- Gate limits: `npm ci` 5x, `npm install` after the bump 5x, `git clone` 5x, cold `grep -r` `max(5x local, GREP_GATE_FLOOR)` with `GREP_GATE_FLOOR = 1 s`, `rm -rf node_modules` 10x, `cp -r node_modules` 10x. All other steps are reported, not gated. Limits are named constants in `report.mjs`.
- `BENCH_GATE=1`: exit non-zero if any gated step is over its limit, failed, skipped or missing. Without it: print verdicts, exit 0.
- `BENCH_NPM_BIN_LINKS` is temporary (removed by `MT4`): `0` (default) adds `--no-bin-links` to every npm call.
- `BENCH_PG_PROFILE` takes `default` or `production`. Mount bench default `production`; server bench default `default`.
- Compose project `agent-fs-bench`; no published host ports; trap runs `down -v --remove-orphans` and `docker/mount/cleanup-share.sh "$AGENT_FS_SHARE_DIR/bench"`; never `prune`; never mount on the host; `flock` on `target/bench/.lock`.
- Credentials only from the caller's environment, passed to containers by name, never echoed, never `set -x`, never in a committed file or the report.
- Shell scripts: `#!/usr/bin/env bash`, `set -euo pipefail`, a header comment with usage, like `docker/mount-e2e/run.sh`.
- Commits: `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage by explicit path.
- Never run two `cargo test` at once; long commands in the background.

## Decisions this plan makes (spec leaves them open)

- **Runner is privileged, the suite runs as uid 1000** (`node` in the image), the mount uses `--uid 1000 --gid 1000`, as the report did. Only dropping caches needs root: the runner image has `sudo` with one `NOPASSWD` rule for `node` to run `/usr/local/bin/drop-caches` (a root-owned script that runs `sync` and writes `3` to `/proc/sys/vm/drop_caches`). The suite tries `sudo -n drop-caches`; failure means `caches_dropped: false`. Dropping caches empties the whole host's page cache (Postgres and s3mock included); the README says so. The run folder is bind-mounted at `/out`; the trap `chown`s it back to the caller.
- **The suite holds nothing under the mount during a remount:** before `BENCH_REMOUNT_CMD` it `cd /`; every step runs in a subshell that `cd`s into its folder.
- **Portability (macOS host for `N1`):** `run-suite.sh` targets bash 5 (Homebrew bash on macOS) and uses `$EPOCHREALTIME` for timing; no `date +%N`, GNU `timeout`, `stat -c`, `sed -i`, `find -printf`. A step watchdog (bash background `sleep` + `kill`) enforces `STEP_LIMIT_SECONDS=1800` and logs the step failed with exit code 124.
- **Request counts settle before the after-snapshot:** the mount saves some files at release and finishes prefetches after the command exits. The time stops at command exit; the after-snapshot is taken when two `/metrics` reads `SETTLE_INTERVAL_MS=500` apart match, at most `SETTLE_MAX_MS=10000`.
- **Smoke must prove the harness:** `suite/check-complete.mjs STEPS.jsonl` exits non-zero if any step failed, was skipped, or an expected step is missing; the smoke job and `run.sh --smoke` run it after the report. Gate mode is still `report.mjs`'s.
- **`node` runs in the runner container only**; the Linux host needs `bash`, `docker` and `flock` (Linux host only; documented).
- **Remount hook on Linux:** the suite runs inside the runner, but only the host can restart a compose service. `BENCH_REMOUNT_CMD=/bench/linux/remount-request.sh` writes `/out/remount.request` and waits (bounded) for `/out/remount.done`; `run.sh` runs the suite in the background and serves requests with `docker compose stop mount && docker compose up -d --wait mount`.
- **Local disk** in the runner is a named volume at `/local` (not the container's overlay).
- **Git fixture:** `fastapi/fastapi` (MIT), clone tag `0.162.4` (commit `e10178c18d8dc2dcc21a70e14152253abc4a4e2f`, 3,240 tracked files, no symlinks), checkout tag `0.150.0` (commit `03002a00b48335fdd8159edb7920157b508d8c15`, 3,192 files, no symlinks); repository about 60 MB. (vite was rejected: it tracks symlinks, which the mount cannot create before `MT4`.) `fetch.sh` fetches only the two tags into a bare repo, checks both commit SHAs, refuses a ref whose tree has a `120000` entry, and writes `refs.env` (`BENCH_GIT_REF`, `BENCH_GIT_REF2`) that the suite sources. The clone step is exactly `git clone --quiet --branch "$BENCH_GIT_REF" "file://$BENCH_FIXTURES_DIR/git/repo.git" clone` (the bare repo has no `HEAD` branch, so `--branch` is required).
- **npm fixture:** the report's own lockfiles (from the report's scratch folder), copied verbatim. Smoke fixture: `debug` 4.3.4 → 4.3.7.
- **Timed npm flags:** `--offline --no-audit --no-fund --ignore-scripts --loglevel=error` (as the report), plus `--no-bin-links` while `BENCH_NPM_BIN_LINKS=0`. The header lists them.
- **Skip scope:** a failed step skips the rest of its scenario *at that place*; the mount side still runs after a local failure.
- **Header:** written by `suite/header.mjs` from `HEADER_*` variables the driver sets (shared with `N1`'s macOS driver). The suite adds `"caches_dropped":true|false` to the local cold `grep -r` line; `report.mjs` prints a note when false.
- **Server bench Postgres:** `Default` keeps the testkit's image cmd (`-c fsync=off`) untouched, so earlier reports stay comparable. `Production` calls `with_cmd` with the full list (no `fsync=off`, so fsync is on as in production, plus `-c key=value` per profile setting; `with_cmd` replaces the image cmd) and `with_shm_size` 256 MiB. The mount bench runs the stock image (fsync on) with `shm_size: 256mb` (work_mem 16 MB parallel hashes use `/dev/shm`, 64 MB by default in Docker).
- **Health check:** mount-e2e's `start_interval: 2s` with `interval: 3600s`, so no check lands inside a run's steps. Postgres health check uses `pg_isready -h 127.0.0.1` (TCP, not the init socket).
- **`BENCH_SCENARIOS`** with an unknown name refuses to start. `header.mjs` records the effective values of `BENCH_PG_PROFILE`, `BENCH_NPM_BIN_LINKS`, `BENCH_SCENARIOS`, `BENCH_SMOKE`, `BENCH_KNOWLEDGE_FILES`, not only the set ones, and in real-S3 mode `BENCH_RUNNER_LOCATION` (free text, where the machine sits).
- **Smoke wiring:** `BENCH_SMOKE=1` makes `prepare.sh` use the smoke npm pair and `fetch.sh --smoke`, and the suite default `BENCH_KNOWLEDGE_FILES` to 200 (5,000 otherwise).
- **Gate job and `BENCH_NPM_BIN_LINKS`:** the gate job sets `BENCH_NPM_BIN_LINKS: "1"` (plain npm, as `G1` requires) and runs on `workflow_dispatch` only (`if:`), because until `MT4` it must fail at `npm ci` (no symlinks). `MT4` deletes both the variable line and the `if:`, so RC tags then run it. The smoke job runs on both triggers. The first smoke run on the hosted arm64 runner is the proof that FUSE works there (ci.yml's mount e2e runs on x86).
- **Credentials in s3mock mode:** `run.sh` exports `AWS_ACCESS_KEY_ID=dev`, `AWS_SECRET_ACCESS_KEY=dev` and unsets `AWS_SESSION_TOKEN`, so a caller's real keys never reach the stack. `server.env` holds only `AGENT_FS_BLOBS__{BACKEND,BUCKET,REGION,PREFIX,ENDPOINT,FORCE_PATH_STYLE}` (`ENDPOINT`/`FORCE_PATH_STYLE` only when set).
- **`.dockerignore` gains `bench`**, so bench edits do not invalidate the Rust build layer.

## Flagged, not done

- **Automatic deletion of the real-S3 prefix on exit.** It deletes data in a real bucket. `run.sh` refuses an empty or `/` prefix, and at exit prints the command that removes the prefix; the operator runs it. Asked of the owner in the PR (needs an S3 client too, for example a pinned `amazon/aws-cli` one-off container with credentials by name).
- **The real-S3 run itself** (needs the owner's bucket, credentials, a cloud machine in the region). The switch is implemented and its refusal tests run; nothing touches real S3.
- **The macOS driver and job** belong to `N1`.
- **The acceptance run at the `M0` commit** is run on this t4g at this branch's tip: this branch changes no server or mount code, so the code under test equals `M0`'s.

## Review Focus

- A gated step missing from the log (suite crashed, scenario left out with `BENCH_SCENARIOS`) in gate mode must fail, never pass by absence. Test in Task 1.
- A truncated or malformed step-log line (suite killed mid-write) must make `report.mjs` exit non-zero naming the line, not print a partial table as success. Test in Task 1.
- A non-empty `BENCH_MOUNT_DIR`/`BENCH_LOCAL_DIR` (leftovers from a run) must refuse, not mix trees. Test in Task 2.
- An unreachable `BENCH_METRICS_URL` must stop the suite before the first step, not log steps with `{}` requests. Test in Task 2.
- A step that hangs (a stuck mount) must not stall the run until the CI timeout: the watchdog fails it after `STEP_LIMIT_SECONDS`. Test in Task 2 with a small limit override (`BENCH_STEP_LIMIT_SECONDS`, test-only knob documented as such).
- A step name typo between the suite and `report.mjs` would make a gated step `missing` only in gate mode. Test in Task 2: a real suite log fed to `buildReport` has no `missing` gated step for its scenarios.
- Ctrl-C or a failed build mid-run must still tear the stack down and release the lock: `trap cleanup EXIT` set before the first `docker` command, plus `INT`/`TERM` exiting through it. Checked by hand in Task 4 (interrupt a smoke run, then `docker compose -p agent-fs-bench ps -a` is empty).

---

### Task 1: report, metrics and delta (Node, TDD)

**Files:**
- Create: `bench/mount/suite/metrics.mjs`, `bench/mount/suite/delta.mjs`, `bench/mount/suite/report.mjs`, `bench/mount/suite/header.mjs`, `bench/mount/suite/steps.mjs` (the step-name constants, by scenario, imported by `report.mjs` and `check-complete.mjs`), `bench/mount/suite/check-complete.mjs`
- Test: `bench/mount/suite/test/metrics.test.mjs`, `delta.test.mjs`, `report.test.mjs`, `header.test.mjs`

**Interfaces:**
- Produces:
  - `metrics.mjs`: `export function parseRequestCounts(text: string): Record<string, number>` (keys `"METHOD route"` from `agent_fs_http_requests_total{...}` lines, all `status` values summed, other metrics ignored). CLI: `node metrics.mjs URL` prints the JSON object; exits non-zero with a message if the fetch fails.
  - `delta.mjs`: `export function delta(before, after): Record<string, number>` (only keys whose value grew; a key absent before counts from 0). CLI: `node delta.mjs BEFORE.json AFTER.json` prints the JSON object.
  - `report.mjs`: `export const GATES` (map step name → `{ scenario, limit }`), `export const GREP_GATE_FLOOR_SECONDS = 1`, `export function parseStepLog(text): Step[]` (throws `Error` naming the 1-based line number on bad JSON), `export function buildReport(header, steps, { gate: boolean }): { text: string, exitCode: 0|1 }`. CLI: `node report.mjs HEADER.json STEPS.jsonl`; reads `BENCH_GATE`.
  - `header.mjs`: `export function buildHeader(env, os): object`; CLI prints the header JSON to stdout.
  - Step names (the contract, used by Task 2): npm: `npm ci`, `find node_modules`, `npm install after the bump`, `npm install again`, `rm -rf node_modules`, `cp -r node_modules`, `rm -rf node_modules again`; git: `git clone`, `git status`, `git checkout`, `rm -rf the clone`; grep: `cold grep -r`, `warm grep -r`, `find -type f`, `ls -lR`.
  - Step log line: `{"scenario","step","place":"local"|"mount","seconds","exit_code","requests":{...}}`, or `{"scenario","step","place","skipped":true}`; the local `cold grep -r` line also has `"caches_dropped"`.
  - Header JSON keys: `commit`, `machine {instance_type, cpu_model, vcpus, ram_gb}`, `os`, `kernel`, `mount_backend`, `postgres {profile, settings}`, `s3 {mode, bucket?, region?, prefix?, endpoint?}`, `server_overrides`, `mount_overrides`, `fixtures {npm, git {url, ref, ref2, files, objects}, knowledge_files}`, `npm_flags`, `bench_env`. `header.mjs` reads `HEADER_COMMIT`, `HEADER_INSTANCE_TYPE`, `HEADER_CPU_MODEL`, `HEADER_OS`, `HEADER_MOUNT_BACKEND`, `HEADER_PG_PROFILE`, and JSON in `HEADER_PG_SETTINGS`, `HEADER_S3`, `HEADER_SERVER_OVERRIDES`, `HEADER_MOUNT_OVERRIDES`, `HEADER_FIXTURES`, `HEADER_NPM_FLAGS`; `vcpus`, `ram_gb`, `kernel` come from `node:os`; `bench_env` is every `BENCH_*` variable except ones whose name contains `SECRET`, `TOKEN` or `KEY`.

- [ ] **Step 1: Write the failing tests.** `node:test` + `node:assert/strict`. Required cases:
  - `parseRequestCounts`: two `status` series of `PUT /v1/files/{*path}` (`200` 3, `201` 4) → `{"PUT /v1/files/{*path}": 7}`; a `# HELP` line and another metric are ignored.
  - `delta`: unchanged series left out; new key counted from 0.
  - `buildReport` gate cases (header minimal `{}`): `npm ci` local 5 s, mount 24 s → pass at 4.8x; mount 26 s → miss, `exitCode` 1 with `gate: true`, 0 with `gate: false`; `rm -rf node_modules` local 1, mount 9.9 → pass (10x limit); `cold grep -r` local 0.05 s, mount 0.9 s → pass (floor 1 s), mount 1.1 s → miss; a gated mount step with `exit_code` 2 → `failed`, exit 1 in gate mode; a gated step with `skipped:true` → `skipped`, exit 1; a log with no `git clone` lines → `missing`, exit 1 in gate mode; `find node_modules` 100x slower → reported, never affects the exit code.
  - `buildReport` text: contains a `| Step | Local disk | Mount | Slower | Mount requests |` table per scenario present; the requests cell for `{"PUT /v1/files/{*path}":10145,"GET /v1/stat":29983}` reads `40,128: 29,983 GET /v1/stat, 10,145 PUT /v1/files/{*path}` (largest first); the gate table shows `max(5×, 1 s)` for cold grep; `caches_dropped:false` prints a note that local cold grep ran warm.
  - `parseStepLog`: a truncated last line throws an error whose message contains `line 3`.
  - more gate cases: without `gate` a failed, a skipped and a missing gated step each give `exitCode` 0; a gated step that failed on the local side is `failed`; local `0` seconds does not crash (ratio shown as `∞`, verdict `miss` unless the grep floor passes it).
  - `check-complete.mjs` (`export function incompleteSteps(steps, scenarios): string[]`): a failed, a skipped and a missing expected step are each listed; a complete log gives `[]`.
  - `buildHeader`: `HEADER_PG_SETTINGS='{"shared_buffers":"1GB"}'` lands in `postgres.settings`; `BENCH_S3_SECRET_X` is not in `bench_env`; `BENCH_SCENARIOS` is.
- [ ] **Step 2:** `node --test bench/mount/suite/test` → FAIL (modules missing).
- [ ] **Step 3:** Implement the four modules. Each CLI runs only when the file is the entry point (`import.meta.url === pathToFileURL(process.argv[1]).href`). Number formatting: seconds `x.y s`; ratio `N×` (one decimal under 10, integer above); counts with `,` thousands separators. `buildReport` prints the header block (commit, machine, OS/kernel, backend, Postgres profile and settings, S3 mode, overrides, fixtures, npm flags, `BENCH_*`), then per scenario its table, then the gate table `| Step | Local disk | Mount | Ratio | Limit | Verdict |`, then a one-line verdict.
- [ ] **Step 4:** `node --test bench/mount/suite/test` → all pass.
- [ ] **Step 5:** Commit `feat(bench): report, metrics and delta for the mount bench`.

### Task 2: fixtures, Postgres profile and the suite

**Files:**
- Create: `bench/mount/postgres.production.conf` (the section 4 table: `shared_buffers = 1GB`, `effective_cache_size = 2GB`, `max_connections = 100`, `max_locks_per_transaction = 256`, `work_mem = 16MB`, `maintenance_work_mem = 256MB`, `wal_compression = on`, `max_wal_size = 4GB`, `checkpoint_timeout = 15min`, `random_page_cost = 1.1`, `synchronous_commit = on`; one comment line per setting with its reason; plain `key = value`, no quotes)
- Create: `bench/mount/fixtures/npm/v1/{package.json,package-lock.json}`, `npm/v2/...` (copy verbatim from `/tmp/claude-1000/-home-ubuntu-projects-agent-fs/9e969249-baa8-42ef-adc7-37bc1e0c718a/scratchpad/mountbench/v1|v2`), `npm/smoke/v1`, `npm/smoke/v2` (generate lockfiles with `npm install --package-lock-only`, `debug` `4.3.4` and `4.3.7`)
- Create: `bench/mount/fixtures/git/fetch.sh` (`fetch.sh DEST` fetches the two pinned tags of `https://github.com/fastapi/fastapi.git` into `DEST/repo.git`, checks their commit SHAs and refuses symlinks (see Decisions); `fetch.sh --smoke DEST` generates a 50-file repository with tags `smoke-v1`, `smoke-v2` instead; both write `DEST/refs.env`; `BENCH_GIT_URL`, `BENCH_GIT_REF`, `BENCH_GIT_REF2` override)
- Create: `bench/mount/fixtures/knowledge/gen.sh` (`gen.sh DEST FILES` writes `FILES` markdown files of about 1.3 KB in `FILES/10` folders, every 100th containing the phrase; `gen.sh --phrase` prints the phrase; deterministic, uses `awk`, no per-file subprocess)
- Create: `bench/mount/fixtures/prepare.sh` (`prepare.sh DEST`: copies `npm/` into `DEST`, warms `DEST/npm-cache` with `npm ci --ignore-scripts --no-audit --no-fund` for v1 and v2 (or the smoke pair under `BENCH_SMOKE=1`) in a temp folder, runs `fetch.sh` (with `--smoke` under `BENCH_SMOKE=1`) into `DEST/git`. Network allowed here only.)
- Create: `bench/mount/suite/run-suite.sh`
- Test: `bench/mount/suite/test/run-suite.test.mjs`

**Interfaces:**
- Consumes: Task 1 CLIs and step names.
- Produces: `run-suite.sh` per the spec's input table; reads `$BENCH_FIXTURES_DIR/{npm,npm-cache,git/repo.git,git/refs.env}`; exit 0 when all steps were logged (failed steps included), non-zero only for a setup error.

- [ ] **Step 1: Write the failing test** `run-suite.test.mjs` (spawns `bash run-suite.sh` with a tiny `node:http` server serving a fixed `/metrics` body whose counter grows per request, both dirs in `fs.mkdtemp` folders on local disk, `BENCH_REMOUNT_CMD=true`, `BENCH_SMOKE=1`):
  - `refuses a missing required variable`: unset `BENCH_LOG` → non-zero exit, stderr names `BENCH_LOG`.
  - `refuses a non-empty mount folder`: a file in `BENCH_MOUNT_DIR` → non-zero, stderr says not empty.
  - `refuses an unreachable metrics endpoint`: `BENCH_METRICS_URL=http://127.0.0.1:9/metrics` → non-zero before any log line.
  - `grep scenario logs every step at both places`: `BENCH_SCENARIOS=grep`, `BENCH_KNOWLEDGE_FILES=200` → 8 lines, mount lines have non-empty `requests`, local lines `{}`, local `cold grep -r` has `caches_dropped`.
  - `git scenario on a smoke repository`: a fixtures dir prepared with `fetch.sh --smoke` → `git clone`, `git status`, `git checkout`, `rm -rf the clone` all `exit_code` 0 at both places.
  - `an empty clone fails the clone step`: the `git clone` step's command is the clone followed by a check that `clone` has a checked-out file and exactly one `clone/.git/objects/pack/*.pack`; with a fixtures repo whose `refs.env` names a ref that exists but the check is fed an empty tree (smoke repo tag `smoke-empty` with no files), the step logs `exit_code` 1.
  - `npm calls carry the timed flags`: a fake `npm` first on `PATH` records its arguments; every timed call has `--offline --no-audit --no-fund --ignore-scripts`, and `--no-bin-links` exactly when `BENCH_NPM_BIN_LINKS` is unset or `0`; with `1` it is absent.
  - `the remount runs outside the mount`: `BENCH_REMOUNT_CMD` is a script that exits 1 if `$PWD` is under `BENCH_MOUNT_DIR`; the cold step succeeds.
  - `a hung step is failed by the watchdog`: `BENCH_STEP_LIMIT_SECONDS=1` and a fake `grep` that sleeps 5 s → `cold grep -r` `exit_code` 124, later grep steps skipped.
  - `unknown scenario refuses`: `BENCH_SCENARIOS=npm,foo` → non-zero.
  - `suite step names match the report`: the grep and git log from these tests fed to `buildReport` show no `missing` verdict for git/grep gated steps.
  - `a failed step skips the rest of its scenario at that place`: `BENCH_GIT_REF2=does-not-exist` → `git checkout` failed and `rm -rf the clone` `skipped:true`, for each place.
- [ ] **Step 2:** `node --test bench/mount/suite/test/run-suite.test.mjs` → FAIL.
- [ ] **Step 3:** Implement `run-suite.sh` (bash 5). Timing with `$EPOCHREALTIME`; metrics after-snapshot settles as in Decisions; watchdog as in Decisions. A `step SCENARIO NAME DIR CMD...` function: skip if the scenario failed at this place; mount place takes `metrics.mjs` snapshots around the command and `delta.mjs` between them; writes one JSON line to `BENCH_LOG`. Scenario order npm, git, grep, each local then mount; untimed set-up (a separate local `npm ci` source tree for `cp -r`; `gen.sh` into local and `cp -r` into each place; `git status --porcelain` must be empty or the step exits 1) is not logged. Cold grep: local runs `sync` then tries `echo 3 > /proc/sys/vm/drop_caches`; mount runs `$BENCH_REMOUNT_CMD` first (its failure fails the step).
- [ ] **Step 4:** `node --test bench/mount/suite/test` → all pass. `shellcheck` the scripts if available.
- [ ] **Step 5:** Commit `feat(bench): mount bench suite, fixtures and the production Postgres profile`.

### Task 3: server bench profile switch (testkit)

**Files:**
- Modify: `crates/agent-fs-testkit/src/lib.rs` (`start_postgres`)
- Modify: `crates/agent-fs-server/tests/bench.rs`, `crates/agent-fs-server/tests/bench/scale.rs` (print the profile at the start of each of the four bench tests)

**Interfaces:**
- Produces in `agent_fs_testkit`: `pub enum PostgresProfile { Default, Production }`, `pub fn postgres_profile() -> PostgresProfile` (reads `BENCH_PG_PROFILE`; unset → `Default`; unknown value → panic naming the allowed values), `impl PostgresProfile { pub fn name(self) -> &'static str; pub fn settings(self) -> Vec<(&'static str, &'static str)> }` (`Production` parses `include_str!("../../../bench/mount/postgres.production.conf")`; `Default` returns empty), `pub fn profile_setting_names() -> Vec<&'static str>` (the production file's keys, so the default profile prints the same `SHOW`s).
- Server bench: `async fn print_postgres_profile()` in `bench.rs`, used by `scale.rs` through `crate::`; prints `postgres profile: <name>` then `  <setting> = <SHOW value>` per name, via the existing `server_setting`.

- [ ] **Step 1: Write the failing unit tests** in the testkit's `mod tests`: `the_production_profile_sets_the_gate_values` (settings contain `("shared_buffers","1GB")` and `("max_locks_per_transaction","256")`, and `synchronous_commit` is `on`); `the_default_profile_changes_nothing` (empty); `comments_and_blank_lines_are_ignored` (a private `parse_profile(text)` on a sample with `# x`, blank lines, `a = b # trailing`).
- [ ] **Step 2:** `cargo test -p agent-fs-testkit --lib` → FAIL.
- [ ] **Step 3:** Implement. `start_postgres`: `Default` unchanged; `Production` calls `with_cmd` with the explicit list of `-c key=value` pairs (no `fsync=off`) and `with_shm_size(PRODUCTION_SHM_BYTES)` (`256 * 1024 * 1024`). Add a unit test `the_production_command_has_no_fsync_off` on a private `fn postgres_args(profile) -> Option<Vec<String>>` (`None` for `Default`). Add the print calls.
- [ ] **Step 4:** `cargo test -p agent-fs-testkit --lib` → pass; `cargo clippy --all-targets -- -D warnings` clean. Then (background, alone) `BENCH_PG_PROFILE=production cargo test --release -p agent-fs-server --test bench large_file -- --ignored --nocapture` prints `shared_buffers = 1GB` and `max_locks_per_transaction = 256`.
- [ ] **Step 5:** Commit `feat(testkit): production Postgres profile for the server bench`.

### Task 4: Linux driver

**Files:**
- Create: `bench/mount/linux/docker-compose.yaml`, `bench/mount/linux/mount.toml`, `bench/mount/linux/postgresql.conf`, `bench/mount/linux/postgres.default.conf`, `bench/mount/linux/runner.Dockerfile`, `bench/mount/linux/remount-request.sh`, `bench/mount/linux/run.sh`
- Modify: `.dockerignore` (add `bench`)

**Interfaces:**
- Consumes: Tasks 1–2 (`prepare.sh`, `run-suite.sh`, `header.mjs`, `report.mjs`), `docker/mount/cleanup-share.sh`.
- Produces: `bench/mount/linux/run.sh [--smoke]`; output in `target/bench/<UTC timestamp>/` (`steps.jsonl`, `header.json`, `report.md`, `server.log`, `mount.log`); exit code = the report's.

- [ ] **Step 1: Write the refusal checks first** (they run without Docker): `BENCH_S3_BUCKET=x BENCH_S3_PREFIX= bench/mount/linux/run.sh` and `BENCH_S3_PREFIX=/` each exit non-zero with a message and start nothing; `BENCH_PG_PROFILE=other` exits non-zero; a second `run.sh` while the first holds `target/bench/.lock` exits non-zero. Run them → fail (script missing).
- [ ] **Step 2: Compose file.** Project `agent-fs-bench`. Services: `postgres` (`postgres:16-alpine`, `shm_size: 256mb`, command `postgres -c config_file=/etc/postgresql/bench.conf`; `postgresql.conf` there `include`s `/var/lib/postgresql/data/postgresql.conf` then `/etc/postgresql/profile.conf`, bound from `${BENCH_PG_PROFILE_FILE}`), `s3` (`adobe/s3mock:4.7.0`, `profiles: [s3mock]`), `migrate`, `agent-fs` (images `agent-fs-bench/server`, `agent-fs-bench/mount` from the root `Dockerfile`; `env_file: ${BENCH_SERVER_ENV_FILE}`; `environment: [AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN, AWS_REGION]` by name; `AGENT_FS_LIMITS__MAX_SUBTREE_NODES: "1000000"`; `depends_on.s3.required: false`), `mount` (the e2e `x-mount` block verbatim: `/dev/fuse`, `SYS_ADMIN`, `apparmor:unconfined`, `AGENT_FS_TENANT: default`, `stop_grace_period: 30s`, share bind `rshared`; plus `./mount.toml:/bench/mount.toml:ro`; command `--server http://agent-fs:7070 mount /share/fs --uid 1000 --gid 1000 --config /bench/mount.toml`; health check `start_period: 120s`, `start_interval: 2s`, `interval: 3600s`), `runner` (built from `runner.Dockerfile`: `node:24-bookworm-slim` + `git`, `procps`, `ca-certificates`, `sudo` and the `drop-caches` rule; `privileged: true`; suite and `prepare.sh` run with `exec -u 1000:1000` after a root `chown` of `/fixtures`, `/local`, `/out`; volumes `../:/bench:ro`, `fixtures:/fixtures`, `${BENCH_NPM_CACHE_DIR:-npm-cache}:/fixtures/npm-cache`, `local:/local`, `${BENCH_RUN_DIR}:/out`, share bind `rslave`). `mount.toml`: `rejected_names = ["*.swp", "*.swo", "*~", ".#*", "4913"]` under a comment "limits lifted for the measurement".
- [ ] **Step 3: `run.sh`.** In order: parse `--smoke`; validate `BENCH_PG_PROFILE` (default `production`) and the S3 variables (refusals above; real mode needs `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` set; s3mock mode exports `dev`/`dev`/`us-east-1` so a caller's real keys never reach the stack); take the `flock`; create the run folder; `trap cleanup EXIT` and `trap 'exit 130' INT TERM` before any `docker` call; write `server.env` (blob settings only); build (`mount` then `migrate`, as e2e does) and `up -d --wait` (with `--profile s3mock` unless real S3); `prepare.sh /fixtures` in the runner; create `/share/fs/bench` and `/local/bench`; collect header inputs (`git rev-parse HEAD`, `/sys/devices/virtual/dmi/id/product_name`, `lscpu` model, `/etc/os-release` `PRETTY_NAME`, `SHOW` for each key of the production file through `psql`, git fixture file and object counts) and run `header.mjs`; start `run-suite.sh` in the runner in the background and serve remount requests until it exits; run `report.mjs` in the runner (prints the report and writes `report.md`); with `--smoke` also `check-complete.mjs`; a setup failure of `run-suite.sh` (non-zero exit) fails `run.sh`; save server and mount logs; exit with the report's code. `cleanup`: `chown` `/out` back to the caller through the runner (best effort), `down -v --remove-orphans`, `cleanup-share.sh "$AGENT_FS_SHARE_DIR/bench"`, in real-S3 mode print the prefix-removal command (flagged: not run), print the run folder.
- [ ] **Step 4:** Refusal checks from Step 1 pass. `bench/mount/linux/run.sh --smoke` (background) exits 0 and prints the npm, git and grep tables. Interrupt a second smoke run during `prepare`; `docker compose -p agent-fs-bench ps -a` is empty and `docker volume ls --filter label=com.docker.compose.project=agent-fs-bench` is empty.
- [ ] **Step 5:** Commit `feat(bench): Linux driver for the mount bench`.

### Task 5: `bench-gate` workflow

**Files:**
- Create: `.github/workflows/bench-gate.yml`

- [ ] **Step 1:** Triggers `workflow_dispatch` and `push: tags: ['v*-rc*']`; the `linux-gate` job has `if: github.event_name == 'workflow_dispatch'` until `MT4` (comment says so). Job `smoke` on `ubuntu-24.04-arm`: `actions/setup-node` (24), `node --test bench/mount/suite/test`, `bench/mount/linux/run.sh --smoke` with `AGENT_FS_SHARE_DIR: /tmp/agent-fs-share`, upload `target/bench/` with `actions/upload-artifact` (`if: always()`). Job `linux-gate` on `ubuntu-24.04-arm`, `timeout-minutes: 120`: `run.sh` with `BENCH_GATE: "1"`, `BENCH_PG_PROFILE: production`, `BENCH_NPM_BIN_LINKS: "1"` (comment: `MT4` removes this line with the variable), upload as above. A comment says `N1` adds the `macos-15` job.
- [ ] **Step 2:** Validate the YAML parses (`python3 -c 'import yaml,sys; yaml.safe_load(open(sys.argv[1]))'` or `node`-based check); `actionlint` if available.
- [ ] **Step 3:** Commit `ci(bench): bench-gate workflow for the mount bench`.

### Task 6: docs

**Files:**
- Modify: `README.md` ("Production setup": new item "Postgres settings" after "Lock table" with the profile table in operator terms, the lock-table item points to it, later items renumbered; "Performance": numbers used the default Postgres profile, link `docs/benchmarks/2026-11-09-baseline-report.md`, `BENCH_PG_PROFILE=production`; new "Agent workload benchmark" section after "Mount benchmark": command, scenarios, variables, gate limits, output folder, real S3; "Development": `bench/mount/linux/run.sh [--smoke]` and `node --test bench/mount/suite/test`)
- Modify: `CLAUDE.md` ("Commands": `bench/mount/linux/run.sh [--smoke]`)
- Modify: `docs/specs/2026-11-10-v0.1-roadmap.md` (`B1` status: `done on its branch, not merged`, the wording `M0` uses)
- README text also states: `run.sh` needs a Linux host (bash, Docker, `flock`), never a Mac; dropping caches empties the host's page cache.

- [ ] **Step 1:** Write the text; numbers quoted by report filename only.
- [ ] **Step 2:** Commit `docs(bench): Postgres settings for operators and the mount bench`.

### Task 7: verification and acceptance run

- [ ] `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace` (background, alone); `node --test bench/mount/suite/test`.
- [ ] `docker/dev/linux-check.sh` is not needed (no mount code changed); say so.
- [ ] Acceptance: `BENCH_PG_PROFILE=default BENCH_SCENARIOS=npm bench/mount/linux/run.sh` on this t4g; compare with report section 6 (`npm ci` about 110 s, about 40,000 requests). Then a full `bench/mount/linux/run.sh` (production profile, all scenarios, `BENCH_GATE` unset). Paste both reports into the PR description.
