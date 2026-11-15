# Speed benchmark Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One command, `docker/mount-bench/run.sh`, that times npm, git and grep work through
the mount and on local disk in three benchmark profiles (plus a real-S3 run when a bucket is
given), writes `results.json` and `report.md`, and compares two runs.

**Architecture:** A throwaway compose stack (Postgres 17 with the production-like profile,
RustFS, the server as a non-owner role, one toxiproxy in front of Postgres, S3 and the API,
one FUSE mount, an unprivileged node runner). `run.sh` on the host owns the stack, the
database resets, the remounts and the page-cache drops; `suite/run-suite.sh` in the runner
times the steps of one place and appends to a step log; node scripts turn `/metrics` and the
step log into `results.json`, `report.md` and the compare tables. Ported from the old branch
`issue/16-b1-benchmark-harness` (`bench/mount/`), renamed and cut down.

**Tech Stack:** bash 5, node 24 (no npm dependencies), Docker Compose, toxiproxy 2.9.0,
Postgres 17, RustFS.

**Spec:** `docs/specs/2026-11-12-speed-benchmark.md` (issue #45; its decisions comment lists
every choice made for the owner). Read both.

## Global Constraints

- No product code changes: nothing under `crates/`, `migrations/`, `.github/`,
  `docker/mount-e2e/` or the root `Dockerfile` changes. Never part of `cargo test` or CI.
- Profiles (named constants in one place, `suite/toxics.mjs`): local = no toxics; cloud-like =
  `postgres` 1 ms, `s3` 20 ms; remote mount = cloud-like + `api` 50 ms; real-S3 run =
  `postgres` 1 ms only. Every toxic: `type: latency`, `stream: downstream`, `jitter: 0`.
- npm flags, every call: `--offline --no-audit --no-fund --ignore-scripts --no-bin-links
  --loglevel=error --cache <cache>`.
- Timed steps (exact names, `suite/steps.mjs`): npm: `npm ci`, `npm install after the bump`,
  `npm install again`, `rm -rf node_modules`, `cp -r node_modules`; git: `git clone`,
  `git status`, `git checkout`, `rm -rf the clone`; grep: `cold grep -r`, `warm grep -r`,
  `find -type f`, `ls -lR`.
- Local side: each group 3 passes, median per step, once per run. Mount side: once per
  profile. No repeat, profile, scenario, Postgres-profile, bin-links, git-ref, notes-count or
  npm-cache-folder switch. The only environment input is `BENCH_S3_BUCKET` (plus
  `MINDMOUNT_BLOBS__REGION` and `AWS_*` passed by name).
- No speed targets, no gate, no pass/fail on a ratio. Exit 0 = every expected step ran and
  succeeded; 1 = a step failed, was skipped or is missing, or set-up failed; 2 = usage.
- Real credentials: passed into the server container by name only; never in a file, a log,
  the header or the report; no `set -x`. (The public RustFS development keys, already in
  mount-e2e's compose file, are the only keys written to a file.) `run.sh` deletes nothing in
  a bucket; the server itself removes the objects of files the steps delete, within the run's
  prefix. Never run `docker compose config` with real keys exported: it prints their values.
- Words: plain English or `docs/glossary.md` terms (benchmark profile); no item codes; no
  `agent-fs` / `AGENT_FS` anywhere. Check: `grep -rnE 'agent[-_]fs|AGENT_FS' docker/mount-bench`
  and `grep -rnwE --exclude=package-lock.json --exclude=package.json '[A-Z]{1,2}[0-9]'
  docker/mount-bench | grep -vw S3` print nothing.
- Docker hygiene (AGENTS.md): project `mindmount-bench`, no published ports, `down -v` in the
  `EXIT` trap, `docker/mount/cleanup-share.sh`, no global prune, nothing mounted on the host.
- The box has 2 vCPU: one build or run at a time across you and all your subagents; no run
  while a `cargo test` runs. Shell scripts are checked with
  `docker run --rm -v "$PWD:/mnt" -w /mnt koalaman/shellcheck:v0.10.0 <files>` (no shellcheck
  on the host).

## Review Focus

- **A database that was not reset.** Each profile must start on an empty `nodes` table;
  `rm --stop --force --volumes postgres` (a new data volume, nothing left behind) is what makes it so. Task 2 checks the count after every reset, and
  the role creation has no `IF NOT EXISTS`.
- **Toxics that did not apply.** A wrong proxy name or stream would make cloud-like equal to
  local without a sign. Task 3's read-back must fail the run on any mismatch; Task 3's check
  sets cloud-like and reads it back.
- **Counts from another step.** Saves at release land after the command exits. The settle
  loop (Task 4) must wait for two equal snapshots and record `settled: false` when it gives up;
  the remount health check must not run during a step.
- **A stuck step or a stuck remount.** The watchdog (3 h) kills the step's whole process group;
  the remount and page-cache requests time out (300 s) and fail the set-up, never hang.
- **Real-S3 leaks.** A run without `BENCH_S3_BUCKET` never contacts AWS; a run with it prints
  the bucket, region and prefix but never a key; `run.sh` never takes a prefix from outside.

---

## File map

```
docker/mount-bench/
  README.md                 Task 6
  run.sh                    Task 2 (stack, resets), Task 5 (the run), Task 6 (compare mode)
  docker-compose.yaml       Task 2
  real-s3.yaml              Task 2  (override: AWS_* by name, real-S3 run only)
  runner.Dockerfile         Task 1
  postgresql.conf           Task 2  (config_file: include stock, then the profile)
  postgres-profile.conf     Task 2  (old postgres.production.conf, wal_compression = lz4)
  mount.toml                Task 2
  toxiproxy.json            Task 2
  suite/
    steps.mjs               Task 4
    metrics.mjs             Task 3
    toxics.mjs              Task 3
    run-suite.sh            Task 4
    report.mjs              Task 5
    compare.mjs             Task 6
  fixtures/
    prepare.sh              Task 1
    npm/v1, npm/v2, npm/smoke/v1, npm/smoke/v2   Task 1 (copied as is from the old branch)
    git/fetch.sh            Task 1
    notes/gen.sh            Task 1 (old knowledge/gen.sh, renamed)
AGENTS.md                   Task 6 (one command line)
```

Copy an old file with `git show issue/16-b1-benchmark-harness:bench/mount/<path> > <new path>`,
then rename and cut as the task says.

## Interfaces shared across tasks

**Toxiproxy proxies** (`toxiproxy.json`): `postgres` listen `0.0.0.0:15432` → `postgres:5432`;
`s3` `0.0.0.0:19000` → `s3:9000`; `api` `0.0.0.0:17070` → `mindmount:7070`. Admin API
`http://toxiproxy:8474`.

**Folders in the runner:** `/bench` (this folder, read-only), `/fixtures` (named volume),
`/npm-cache` (external volume `mindmount-bench-npm-cache`), `/local` (named volume),
`/share` (bind of `$MINDMOUNT_SHARE_DIR/bench`, `rslave` here and `rshared` in `mount`; the
mount point is `/share/fs`, which `cleanup-share.sh` unmounts), `/out` (the run folder
`target/bench/<UTC time>/`, bind). `run-suite.sh` creates its `BENCH_ROOT` folder itself.

**Fixtures layout** (Task 1 writes, Task 4 reads):
`/fixtures/npm/{v1,v2}/{package.json,package-lock.json}` (the smoke pair when smoke),
`/fixtures/source/npm/node_modules` (installed from v1, the `cp -r` source),
`/fixtures/source/notes/` (the grep tree), `/fixtures/git/repo.git`, `/fixtures/git/refs.env`
(`BENCH_GIT_REF=…`, `BENCH_GIT_REF2=…`), `/fixtures/notes.env` (`BENCH_PHRASE=…`),
`/fixtures/facts.json`:
`{"set":"full|smoke","npm":{"files":N,"over_inline":N},"git":{"objects":N,"refs":{"<ref>":{"files":N,"over_inline":N},"<ref2>":{…}}},"notes":{"files":N}}`.

**Request channel** (Task 4 writes, Task 2/5 serve): the suite writes one word, `remount` or
`drop-caches`, to `/out/request`, then waits up to 300 s for `/out/request.done`, whose
content is `ok` or `failed`, and removes it. `run.sh` polls for `$run_dir/request` every
second while the suite runs; it removes the request and writes `request.done` through
`runner_root` (the folder belongs to uid 1000 in the container, whatever the host user is).

**Step log line** (`/out/steps.jsonl`, one JSON object per line, Task 4 writes, Task 5 reads):

```json
{"place":"local","pass":1,"profile":null,"group":"npm","step":"npm ci","seconds":5.1,"exit_code":0}
{"place":"mount","pass":null,"profile":"cloud-like","group":"npm","step":"npm ci","seconds":110.1,
 "exit_code":0,"settled_seconds":110.6,"settled":true,
 "routes":{"PUT /v1/files/{*path}":{"count":10145,"not_found":0,"seconds":61.2}}}
{"place":"mount","pass":null,"profile":"cloud-like","group":"npm","step":"npm install again","skipped":true}
```

Optional fields: `"caches_dropped": true|false` on the local `cold grep -r`. Profiles:
`local`, `cloud-like`, `remote-mount`, `real-s3`.

**`results.json`** (Task 5 writes, Task 6 reads): `{"header":{…},"local":[{"group","step",
"seconds":[a,b,c],"median","exit_code"}],"profiles":{"<profile>":[{"group","step","seconds",
"settled_seconds","exit_code","skipped","settled","routes"}]}}`. A local step's `exit_code`
is the first non-zero exit of its passes (0 when all succeeded), and its `median` is `null`
unless all three passes succeeded; the report then shows the step as failed. `header` keys: `commit`,
`dirty`, `started_utc`, `smoke`, `machine` (`instance_type`, `cpu_model`, `vcpus`, `ram_gb`),
`os`, `kernel`, `postgres` (setting → value from `SHOW`), `database_role`, `jobs`,
`toxics` (profile → read-back JSON), `s3` (`{"profiles":"rustfs","real_s3":"not run"}` or
`{"profiles":"rustfs","real_s3":{"bucket","region","prefix"}}`), `fixtures`
(`facts.json`), `npm_flags`, `mount_config` (the `mount.toml` lines), `method` (the two fixed
sentences of spec section 8: the median/one-run line and the cold-grep line).

---

### Task 1: Runner image and fixtures

**Files:**
- Create: `docker/mount-bench/runner.Dockerfile`, `docker/mount-bench/fixtures/prepare.sh`,
  `fixtures/git/fetch.sh`, `fixtures/notes/gen.sh`, the four npm folders.

**Interfaces:**
- Produces: the fixtures layout above; `prepare.sh [--smoke] DEST`; `gen.sh DEST FILES`,
  `gen.sh --phrase`; `fetch.sh [--smoke] DEST`.

- [ ] **Step 1: Runner image.** `FROM node:24-bookworm-slim`, `apt-get install` `ca-certificates
  git`, `ENV NPM_CONFIG_UPDATE_NOTIFIER=false`. No sudo, no procps (the watchdog in Task 4 uses
  bash's own job control and `kill`).
- [ ] **Step 2: Port the fixtures.** npm folders as they are. `knowledge/gen.sh` →
  `notes/gen.sh` (same algorithm, seed and phrase; "knowledge" → "notes" in names and
  comments). `git/fetch.sh`: keep the pinned URL, tags and SHA checks and the `--smoke`
  generated repository (drop its `smoke-empty` tag if nothing uses it); remove
  `refuse_symlinks` and the `BENCH_GIT_URL/REF/REF2` overrides.
- [ ] **Step 3: `prepare.sh [--smoke] DEST`**, from the old one: copy the chosen npm pair to
  `DEST/npm/{v1,v2}`; warm the cache at `/npm-cache` with `npm ci` of both lockfiles (with the
  global npm flags with `--prefer-offline` in place of `--offline`, so a warm cache downloads
  nothing); install
  `DEST/source/npm` from v1 offline; `gen.sh DEST/source/notes 5000` (200 with `--smoke`) and
  write `DEST/notes.env`; `fetch.sh`; write `DEST/facts.json` (constant
  `INLINE_LIMIT_BYTES=262144`; over-inline npm = `find … -type f -size +262144c | wc -l`;
  over-inline git = blobs over the limit in `git ls-tree -r -l <ref>`, for each ref). The
  fixtures volume is thrown away with the stack, so `prepare.sh` always builds from scratch;
  only the npm cache survives.
- [ ] **Step 4: Check.** Build the image (`docker build -f docker/mount-bench/runner.Dockerfile
  -t mindmount-bench/runner docker/mount-bench`), then in a throwaway container with two
  throwaway volumes run `prepare.sh --smoke /fixtures`. Expected: exit 0; `facts.json` has
  `"set":"smoke"`, npm files > 0, git `files` 50; a second run downloads nothing (add
  `--offline` to a repeat `npm ci` by hand to prove the cache is warm). Then `docker volume rm`
  both volumes. Shellcheck the three scripts: no findings.
- [ ] **Step 5: Commit** `feat(bench): runner image and fixtures for the mount benchmark`.

### Task 2: The stack and its resets

**Files:**
- Create: `docker-compose.yaml`, `real-s3.yaml`, `postgresql.conf`, `postgres-profile.conf`, `mount.toml`,
  `toxiproxy.json`, `run.sh` (the stack part).

**Interfaces:**
- Consumes: the runner image (Task 1).
- Produces, as bash functions in `run.sh` used by Task 5: `compose …`, `runner …` (exec as
  uid 1000), `runner_root …`, `write_server_env rustfs|real`, `reset_database`,
  `recreate_mount`, `drop_page_cache` (→ `ok`/`failed`), `serve_requests PID` (runs the
  request channel until the PID exits), `cleanup` (the `EXIT` trap).

- [ ] **Step 1: Config files.** `postgresql.conf`: `include
  '/var/lib/postgresql/data/postgresql.conf'` then `include '/etc/postgresql/profile.conf'`.
  `postgres-profile.conf`: the old `postgres.production.conf` with `wal_compression = lz4`
  and comments rewritten without item codes or section numbers of the old spec.
  `mount.toml`: `rejected_names = ["*.swp", "*.swo", "*~", ".#*", "4913"]` with the reason
  comment from spec decision 22. `toxiproxy.json`: the three proxies above.
- [ ] **Step 2: `docker-compose.yaml`**, project `mindmount-bench`, per spec section 2:
  - No `depends_on` anywhere except `migrate` on `postgres: service_healthy`: `run.sh` sets the
    order (the server must not start before `migrate` and the role exist).
  - `postgres` (`postgres:17-alpine`, `POSTGRES_PASSWORD=postgres`, `POSTGRES_DB=mindmount`,
    `shm_size: 256mb`, the two config
    files bound read-only, health check `pg_isready -h 127.0.0.1`), `s3` (the RustFS image,
    digest, entrypoint and `tmpfs` exactly as `docker/mount-e2e/docker-compose.yaml`),
    `toxiproxy`, `migrate` (owner URL straight to `postgres:5432`, `profiles: [tools]` so `up`
    never starts it; `run.sh` runs it with `compose run --rm migrate`).
  - `mindmount`: images `mindmount-bench/server` (build target `server`), `env_file:
    ${BENCH_SERVER_ENV_FILE:?run through run.sh}`, `MINDMOUNT_AUTH_MODE=none`, `NO_COLOR=1`,
    `MINDMOUNT_DATABASE_URL=postgres://mindmount_server:bench@toxiproxy:15432/mindmount`.
    No `AWS_*` entry here, so a caller's exported keys never reach the RustFS stack.
  - `real-s3.yaml` (a compose override, added with `-f` only for the real-S3 run): the
    `mindmount` service gets `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`
    and `MINDMOUNT_BLOBS__REGION` by name only (no value), so compose copies them from the
    caller's environment.
  - `mount`: image `mindmount-bench/mount` (target `mount`), `MINDMOUNT_TENANT=default`,
    `NO_COLOR=1`, FUSE device, `SYS_ADMIN`, `apparmor:unconfined`, `stop_grace_period: 30s`,
    share bind `rshared`, `mount.toml` bound read-only, volume `mount-cache` at
    `/var/cache/mindmount`, command `--server http://toxiproxy:17070 mount /share/fs --uid 1000
    --gid 1000 --config /bench/mount.toml`, health check `cat /share/fs/.mindmount/status`
    with `start_period: 120s`, `start_interval: 2s`, `interval: 1000h` (once healthy it never
    runs again, so no check lands in a step's counts).
  - `runner`: `mindmount-bench/runner`, `sleep infinity`, `init: true`, not privileged, the
    folders of "Folders in the runner" (`npm-cache` as `external: true, name:
    mindmount-bench-npm-cache`), share bind `rslave`, `/out` from
    `${BENCH_RUN_DIR:?run through run.sh}`.
- [ ] **Step 3: `run.sh` stack functions** (spec sections 2 and 7):
  - `set -euo pipefail`, never `set -x`.
  - `MINDMOUNT_SHARE_DIR` default as mount-e2e, share `…/bench`.
  - The machine-wide lock: `flock -n` on `/tmp/mindmount-bench.lock`, message and exit 1 if
    held.
  - `cleanup`: save `compose logs` of `mindmount` and `mount` to the run folder, `down -v
    --remove-orphans`, `cleanup-share.sh`, `chown` the run folder back to the caller, and
    whenever the server was started with the bucket (even if the run then failed), print
    `aws s3 rm --recursive s3://<bucket>/<prefix>/`.
  - `write_server_env rustfs` writes `MINDMOUNT_BLOBS__BACKEND=s3`, bucket `mindmount`,
    endpoint `http://toxiproxy:19000`, `FORCE_PATH_STYLE=true`, and the RustFS development
    keys `AWS_ACCESS_KEY_ID=mindmountdev`, `AWS_SECRET_ACCESS_KEY=mindmountdevsecret`,
    `AWS_REGION=us-east-1` (public, already in mount-e2e's compose file). `write_server_env
    real` writes backend, bucket `$BENCH_S3_BUCKET` and
    `MINDMOUNT_BLOBS__PREFIX=bench-<8 hex from /dev/urandom>`, no endpoint line and no key;
    from then on the `compose` function adds `-f real-s3.yaml`. `run.sh` never exports or
    writes an `AWS_*` value of its own.
  - `reset_database`: stop `mindmount` and `mount`; `rm --stop --force --volumes postgres`
    (removes the container and its anonymous data volume, so nothing is left behind), then
    `up -d --no-deps --wait postgres`; `compose run --rm migrate`;
    `CREATE ROLE mindmount_server LOGIN PASSWORD 'bench' IN ROLE mindmount_app` through
    `psql -U postgres` in the `postgres` container (no `IF NOT EXISTS`); `up -d
    --force-recreate --no-deps mindmount`; wait for `http://mindmount:7070/ready` from the
    runner (node `fetch`, exponential backoff capped at 2 s, give up after 120 s); fail the
    run unless `SELECT count(*) FROM nodes` is `0`.
  - `recreate_mount`: `up -d --force-recreate --no-deps --no-build --wait mount`.
  - `drop_page_cache`: `docker run --rm --privileged mindmount-bench/runner sh -c 'sync; echo
    3 > /proc/sys/vm/drop_caches'`; prints `ok` or `failed`, never fails the run.
  - `serve_requests PID`: the request channel loop.
- [ ] **Step 4: Check by hand** with a temporary driver at the end of `run.sh` (removed before
  commit; one bring-up for the whole check): build, `up -d --wait postgres s3 toxiproxy runner`, `write_server_env rustfs`,
  `reset_database`, `recreate_mount`; write a file through `/share/fs` from the runner and read
  it back; `reset_database` again and see the `nodes` check pass (count 0); `drop_page_cache`
  prints `ok`; the server log has no "bypasses row-level security" warning. Do it with a dummy
  `AWS_ACCESS_KEY_ID=x` exported in the calling shell: the RustFS stack must still save a file
  larger than 256 KiB (it goes to S3). Exit, and see
  `docker compose -p mindmount-bench ps -a` and `docker volume ls --filter
  label=com.docker.compose.project=mindmount-bench` empty (the npm cache volume stays). Dry check of the
  real-S3 path with dummy values only: `BENCH_S3_BUCKET=bench-dry-run write_server_env real`
  writes no key and no endpoint line, and `compose -f docker-compose.yaml -f real-s3.yaml
  config mindmount`, run as `env AWS_ACCESS_KEY_ID=dummy AWS_SECRET_ACCESS_KEY=dummy
  AWS_SESSION_TOKEN=dummy …` so no real key can be printed, shows the `AWS_*` entries.
  Shellcheck `run.sh`.
- [ ] **Step 5: Commit** `feat(bench): mount benchmark stack with a fresh database per profile`.

### Task 3: Metrics and toxics

**Files:**
- Create: `suite/metrics.mjs`, `suite/toxics.mjs`.

**Interfaces:**
- Produces: `metrics.mjs`: exports `parseMetrics(text) → {"<METHOD> <route>": {count,
  not_found, seconds}}` (sums every `status` of `mindmount_http_requests_total`, `not_found` =
  the `status="404"` part, `seconds` = `mindmount_http_request_duration_seconds_sum`) and
  `diffMetrics(before, after)` (drops routes whose count did not change); CLI `node
  metrics.mjs URL` prints `parseMetrics` as JSON, exit 1 with a message when unreachable
  (10 s timeout). `toxics.mjs`: exports `PROFILES` (the delays of Global Constraints) and
  `applyProfile(adminUrl, profile) → readBack`; CLI `node toxics.mjs ADMIN_URL PROFILE`
  removes every toxic of the three proxies, adds the profile's, reads `GET /proxies` back,
  prints `{proxy: [{type, stream, latency}]}`, and exits 1 if the read-back is not exactly the
  profile's.

- [ ] **Step 1: Write both**, porting the old `metrics.mjs` (prefix `mindmount_`, labels
  `method`, `route`, `status`). Toxic names `<proxy>-latency`.
- [ ] **Step 2: Check against the Task 2 stack** (same temporary driver): after a few file
  writes through the mount, `node metrics.mjs http://mindmount:9464/metrics` shows `PUT` and
  `stat` routes with counts and seconds > 0, and one `not_found` > 0 after a `stat` of a
  missing name; `node toxics.mjs http://toxiproxy:8474 cloud-like` prints `postgres` 1 ms and
  `s3` 20 ms downstream and no `api` toxic; then `local` prints three empty lists. Time a
  `ls` of the mount root after a remount in `remote-mount`: at least 50 ms.
- [ ] **Step 3: Commit** `feat(bench): request metrics and benchmark profiles`.

### Task 4: The timed steps

**Files:**
- Create: `suite/steps.mjs`, `suite/run-suite.sh`.

**Interfaces:**
- Consumes: the fixtures layout (Task 1), `metrics.mjs` (Task 3), the request channel.
- Produces: `steps.mjs` exports `STEPS` (the names of Global Constraints, by group, in order),
  `GROUPS = ["npm","git","grep"]`, `PROFILES_IN_ORDER = ["local","cloud-like","remote-mount"]`,
  `REAL_S3 = "real-s3"`; CLI `node steps.mjs <group>` prints the names one per line, and
  `node steps.mjs --profiles` prints `PROFILES_IN_ORDER` one per line.
  `run-suite.sh`, run as uid 1000 from `/`, reads `BENCH_PLACE` (`local`|`mount`),
  `BENCH_PROFILE` (mount only), `BENCH_PASS` (local only, 1–3), `BENCH_ROOT` (a folder that
  must not exist yet; the suite creates it), `BENCH_METRICS_URL` (mount only); fixtures at `/fixtures`, cache at
  `/npm-cache`, log `/out/steps.jsonl`. It runs the three groups and exits 0 once every step is
  logged (failed ones too), non-zero only for a set-up error.

- [ ] **Step 1: Port `run-suite.sh`** from the old one, cut to spec section 5:
  - the step table of spec section 5 (no `find node_modules`, no second timed `rm -rf`: after
    `cp -r node_modules`, run `rm -rf node_modules` untimed);
  - the npm flags of Global Constraints;
  - `git clone --quiet --branch "$BENCH_GIT_REF" "file:///fixtures/git/repo.git" clone` with the
    old `clone_and_check` checks;
  - before `cold grep -r`: `remount` on the mount side, `drop-caches` on the local side (log
    `caches_dropped`); the grep tree is copied from `/fixtures/source/notes` untimed before the
    group, at both places;
  - a failed step makes the group's later steps at this place `skipped`;
  - the watchdog: `STEP_LIMIT_SECONDS=10800` (spec decision 27), the step in its own process
    group, TERM then KILL after 5 s, exit code 124;
  - mount side: the settle loop (`SETTLE_INTERVAL_MS=500`, `SETTLE_MAX_MS=10000`), with
    `settled_seconds` = from the step's start to the first of the two equal snapshots, and
    `routes` = `diffMetrics` of the step's before and settled snapshots.
- [ ] **Step 2: Check with a temporary driver** on the smoke fixtures: one local pass and the
  mount in `local`. Expected: 13 lines per place in `steps.jsonl`, every `exit_code` 0; the
  mount's `npm ci` line has `PUT` routes; `settled_seconds` ≥ `seconds`. Then force a failure
  (a missing tag via a temporary edit of `refs.env` in the fixtures volume) and see `git
  clone` failed and the three later git steps `skipped`. Shellcheck `run-suite.sh`.
- [ ] **Step 3: Commit** `feat(bench): timed npm, git and grep steps`.

### Task 5: The run and the report

**Files:**
- Modify: `run.sh` (the main flow).
- Create: `suite/report.mjs`.

**Interfaces:**
- Consumes: Tasks 1–4.
- Produces: `report.mjs`: CLI `node report.mjs header > header.json` (builds the header from
  `HEADER_*` environment variables `run.sh` sets, plus `os` for vCPUs and RAM), and `node
  report.mjs build HEADER STEPS OUTDIR` (writes `OUTDIR/results.json` and `OUTDIR/report.md`,
  prints the report, exits 1 when any expected step is missing, failed or skipped); exports
  `buildResults(header, steps)` and `renderReport(results)`.

- [ ] **Step 1: `run.sh` main flow** (spec "Order of a run"): parse arguments (none or
  `--smoke`; anything else exit 2); when `BENCH_S3_BUCKET` is set, check it against
  `^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$` (exit 2 otherwise; the comment beside the regex says
  why: the value goes into the env file and the printed `aws s3 rm` line, where a newline or
  a space would break or inject; AWS stays the authority on bucket names) before the lock and before any docker command; lock; create the run folder, export
  `BENCH_RUN_DIR`, `write_server_env rustfs` and export `BENCH_SERVER_ENV_FILE` before the
  first compose call (compose reads every env file whenever it loads the project, the `EXIT`
  trap's `down` included); create the npm cache volume (`docker volume create` if missing);
  build `mount` first, then `mindmount` and `runner` (as mount-e2e, so both Rust images share
  one build); `up -d --wait postgres s3 toxiproxy runner`; `chown` the volumes to uid 1000; `prepare.sh`; the local side: passes 1–3,
  each in `/local/pass-N`; for each profile of `node steps.mjs --profiles` (run in the runner;
  prints `PROFILES_IN_ORDER` one per line): `reset_database`, `node
  toxics.mjs … <profile>` (keep the read-back for the header), `recreate_mount`, `run-suite.sh`
  with `BENCH_ROOT=/share/fs/<profile>`, with `serve_requests` running; then the real-S3 run
  when the bucket is set (`write_server_env real`, the same sequence with profile `real-s3`);
  then the header and `report.mjs build`. The header reads the Postgres settings with `SHOW`
  for each key of `postgres-profile.conf`, the instance type from
  `/sys/devices/virtual/dmi/id/product_name` or `unknown`, `git status --porcelain` for
  `dirty`, and `jobs: on`.
- [ ] **Step 2: `report.mjs`**, porting the old one's formatting (`formatRatio` rounding up,
  counts with thousands separators) and dropping its gate: per spec section 8, the header as a
  list, one table per profile and one for `real-s3` when present, columns `Step | Local disk |
  Mount | Ratio | Requests | Server time, summed over requests`, groups as blocks of rows
  (the local column is the median); under each table, per step: routes sorted by count with
  count, 404s and seconds, and the time until settled; the notes (counts not settled, local
  cold grep ran warm, the inline-limit line on the real-S3 table with the counts from
  `facts.json`, the streamed-body note on the server-time column).
- [ ] **Step 3: Check:** `run.sh --smoke`. Expected: exit 0; `report.md` has three tables (no
  real-S3 table, header says "real S3: not run"), 13 rows each, ratios and request counts in
  every mount row, toxics in the header equal to the profiles; `docker compose -p
  mindmount-bench ps -a` empty afterwards. Shellcheck.
- [ ] **Step 4: Commit** `feat(bench): run every profile and write the report`.

### Task 6: Compare, docs and the baseline

**Files:**
- Create: `suite/compare.mjs`, `docker/mount-bench/README.md`.
- Modify: `run.sh` (the `compare` mode and the smoke self-compare), `AGENTS.md`.

**Interfaces:**
- Consumes: `results.json` (Task 5).
- Produces: `node compare.mjs BEFORE/results.json AFTER/results.json` prints, for each profile
  in both (and `real-s3` when in both), `Step | Before | After | After ÷ before | Requests
  before → after` (mount times), preceded, when there are any, by a section `Header
  differences:` listing them, ignoring `commit`, `dirty`, `started_utc` and
  `s3.real_s3.prefix`; exit 0, or 2 for a missing or unreadable file.

- [ ] **Step 1: `compare.mjs`** and `run.sh compare BEFORE_DIR AFTER_DIR`: `docker build -f
  docker/mount-bench/runner.Dockerfile -t mindmount-bench/runner docker/mount-bench` (cached;
  not through compose, which needs the run's env files), then `docker run --rm` of the runner
  image with both folders bound read-only. `run.sh --smoke` ends with a compare of its own
  folder against itself, which proves compare runs on real output; the smoke run fails if
  compare exits non-zero.
- [ ] **Step 2: README and `AGENTS.md`.** README sections: what it measures (link the spec);
  run, smoke, compare; the real-S3 run (`BENCH_S3_BUCKET`, region, credentials by name,
  instance role over IMDSv2 may need hop limit 2, pass keys if not reached, the printed
  removal command); output folder; that a full run is long (each remote-mount request carries
  50 ms); never alongside a `cargo test` or another run on a small box; the page-cache drop
  also empties the npm cache from memory (a small effect); the server removes objects of
  deleted files within the real-S3 prefix while the run goes on; the npm cache volume
  and `docker volume rm mindmount-bench-npm-cache`; the page-cache drop by a throwaway
  privileged container. `AGENTS.md` "Commands": `docker/mount-bench/run.sh [--smoke] |
  compare BEFORE AFTER   # agent work through the mount against local disk, three benchmark
  profiles (long)`.
- [ ] **Step 3: Check:** `run.sh --smoke` exit 0 with the self-compare and no header
  difference; the words check of Global Constraints prints nothing; shellcheck all scripts.
- [ ] **Step 4: Commit** `feat(bench): compare two benchmark runs; docs`.
- [ ] **Step 5: The baseline (the deliverable).** On a quiet box (no other build, test or
  benchmark), run `docker/mount-bench/run.sh` once at the branch head. Keep the run folder.
  If the box has a bucket and credentials, `BENCH_S3_BUCKET=… run.sh` once more for the real-S3
  table; otherwise the PR says "real S3: not run" and gives the owner the command. The PR
  description gets `report.md` (and the real-S3 table) and the smoke output. Nothing is
  committed under `docs/benchmarks/`.
