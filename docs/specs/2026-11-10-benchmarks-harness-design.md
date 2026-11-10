# Benchmark harness: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `B1` (see `2026-11-10-v0.1-roadmap.md`). It also owns the measuring side of gate
`G1` ("Agent speed").
**Depends on:** `M0`.

## Problem

Every performance item (`S1`-`S3`, `MT1`-`MT5`, `F1`-`F3`, `L1`) must state its numbers before
and after, and gate `G1` is a measurement. Today the tools for that are incomplete:

- **Server benchmarks are in the repo** and repeatable: `crates/agent-fs-server/tests/bench.rs`
  (spec targets) and `tests/bench/scale.rs` (`scale::folder_scale`, `scale::delete_many`,
  `scale::large_file`), run with
  `cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture`. Switches:
  `BENCH_MOVE_ONLY=1` and `BENCH_NO_CARRIER_INDEX=1` (both read in `scale.rs`).
- **The mount benchmark is not.** The report's section 6 (`npm ci`, `npm install`, `rm -rf`,
  `cp -r` through the mount, with request counts) was produced by scratch files outside the
  repo: a compose file, `mount.toml`, `run.sh`, `metrics.mjs`, `delta.mjs`, and two
  `package.json` plus lockfiles. Nobody else can repeat it, and `MT1`-`MT5` need it.
- **The existing mount benchmark** (`docker/mount-e2e/tests/bench.py`, run by
  `docker/mount-e2e/run.sh --bench`) measures request counts for `ls`, `find`, `grep -r`, a
  save and a 50 MB read. It has no dependency-install workload and no `git clone`.
- **Postgres runs at defaults** in every benchmark: `shared_buffers` 128 MB,
  `max_locks_per_transaction` 64. The report lists "Postgres with production-like settings"
  and "Real S3 instead of s3mock" under "Not yet measured". Gate `G1` requires the production-like
  profile.
- **Operators have no recommended Postgres settings.** README "Production setup" explains the
  lock table (item 2) but gives no `shared_buffers`, `work_mem` or sizing advice.

## Goals

- One command per harness runs each scenario and prints the report's tables, with the
  server's request counts per scenario.
- The npm scenarios of the report run from the repo, with committed lockfiles, and add
  `git clone` and `grep -r` scenarios (gate `G1`).
- A named **production profile** for Postgres, used by the `G1` measurements, and the same
  values documented for operators.
- An option to run against real S3 (bucket and credentials from the environment).
- A defined way to record results: one dated report per milestone in `docs/benchmarks/`.
- The `G1` target is checkable: each scenario prints its ratio to local disk next to the
  5x (10x for the delete and copy rows of the roadmap's benchmark-targets table) limit and exits
  non-zero on a miss in gate mode.

## Non-goals

- No new server benchmark scenarios here: `S1`-`S3`, `F1`-`F3` and `L1` add their own to
  `tests/bench/`.
- No CI run of the new harness on every PR (it takes minutes and its times depend on the
  machine). A manual workflow dispatch is allowed, see "Rollout".
- No benchmark of the macOS NFS mount on a macOS host (see "Mount backends" and the open
  questions).
- No load or soak testing, no multi-client concurrency scenarios.

## Design

Two harnesses with one shared notion of profile:

| Harness | Measures | Runs | Where |
|---|---|---|---|
| Server bench | The HTTP API: latency, batches, folder scale, large files | `cargo test --release ... --test bench -- --ignored --nocapture` | `crates/agent-fs-server/tests/bench*` |
| Mount bench | Agent workloads through a real mount: `npm`, `git clone`, `grep -r`, `rm -rf`, `cp -r` | `docker/mount-bench/run.sh` | `docker/mount-bench/` (new) |

### 1. The mount benchmark in the repo (`docker/mount-bench/`)

New folder, modelled on `docker/mount-e2e/` (same compose idioms, same `cleanup` trap):

```
docker/mount-bench/
  docker-compose.yaml    # throwaway project `agent-fs-bench`
  run.sh                 # the host-side driver: build, up, run scenarios, always down -v
  mount.toml             # the mount settings the bench needs (see below)
  postgres.production.conf   # the production profile (section 3)
  scenarios/
    run-suite.sh         # runs inside the runner container: times each step
    metrics.mjs          # server /metrics -> request counts by "METHOD route"
    delta.mjs            # the requests between two snapshots
    report.mjs           # turns the step log into the report's markdown tables
  fixtures/
    npm/v1/package.json, package-lock.json
    npm/v2/package.json, package-lock.json   # the "bump"
    git/REPO             # the pinned repository (section 2)
```

**What moves over unchanged** from the scratch files: the compose topology (`postgres`,
`s3`, `migrate`, `agent-fs`, `mount`, `runner` on `node:24-bookworm-slim`), the shared bind
mount with `rshared` on the mount and `rslave` on the runner, `metrics.mjs` reading
`agent_fs_http_requests_total` from the server's `:9464/metrics`, `delta.mjs`, and the
suite's step sequence (`npm ci`, `find`, `npm install` after the bump, `npm install` again,
`rm -rf`, `cp -r` from local disk, `rm -rf` again), each run once on local disk and once on
the mount.

**Hygiene (CLAUDE.md "Docker hygiene").** The compose project is named `agent-fs-bench`, has
its own Postgres and S3 volumes, and publishes no host ports. `run.sh` ends with
`docker compose ... down -v --remove-orphans` in a `trap` (like `mount-e2e/run.sh`) and calls
`docker/mount/cleanup-share.sh` for the share folder (`$AGENT_FS_SHARE_DIR/bench`). It never
runs `docker system prune` or `volume prune`. It never mounts on the host: the mount runs in
the `mount` container only.

**Images.** The compose file builds the existing root `Dockerfile` targets (`server`, `mount`)
under the tags `agent-fs-bench/server` and `agent-fs-bench/mount`, like `mount-e2e`. After
`P1` the build targets change with the Dockerfile; the harness follows (see "Rollout").

**The npm cache is fetched on the first run, not committed.** The scratch version copied a
pre-warmed cache from the host. The repo version warms it in the stack:

1. `run.sh` creates a named volume `agent-fs-bench_npm-cache` (removed by `down -v`) and a
   `warm-cache` one-shot service on `node:24-bookworm-slim` runs
   `npm ci --ignore-scripts --no-bin-links` for `v1` and `npm install` for `v2` with network
   access and `npm_config_cache` on that volume.
2. The timed steps then run with `npm --offline`, so the registry never affects a time.
3. `BENCH_NPM_CACHE_DIR=<host dir>` mounts a host directory as the cache instead, so
   repeated runs on a machine skip the download. The default is the throwaway volume, which
   follows the throwaway-stack rule.

The lockfiles are committed and pinned (express 4.19.2, react 18.2.0, and so on, as in the
report: 474 packages, 10,145 files in 1,400 folders without `.bin`), so every run installs
the same tree. The `v2` lockfile is the report's bump (express, react, react-dom, axios,
typescript, eslint, webpack; 598 files differ).

**`--no-bin-links` goes away with `MT4`.** The report's `npm` runs use `--no-bin-links`
because the mount cannot create symlinks. `run-suite.sh` reads `BENCH_NPM_BIN_LINKS`
(default `0` before `MT4`; the `MT4` PR flips the default to `1`). `G1` requires plain
`npm ci`, so the gate run uses `1`.

**`mount.toml`** keeps the editor-scratch patterns as `rejected_names`
(`*.swp`, `*.swo`, `*~`, `.#*`, `4913`) so `node_modules` is writable, exactly as in the
report. `MT5` makes `node_modules` allowed by default; the PR that lands `MT5` deletes the
override and the harness then measures the shipped defaults. Until then the file is labelled
"limits lifted for the measurement" in a comment, and the report's "Limits" paragraph is
reproduced in the report for every run.

**Server limits.** The bench server sets `AGENT_FS_LIMITS__MAX_SUBTREE_NODES=1000000` as the
report did, so the folder-delete step is not refused. It is printed in the run header. (After
`F3` this override is removed.)

**Output.** `run.sh` prints, per scenario and per place (local, mount), a line like the
report's table:

```
mount: npm ci (v1, warm cache)     110.1s   22.0x   requests=40128 PUT=10145 stat=29983
```

and a final markdown table with the columns of the report (`Step`, `Local disk`, `Mount`,
`Slower`, `Mount requests`), ready to paste into a dated report. The ratio column is
`mount / local`. In gate mode (`BENCH_GATE=1`) each row carries its limit from the roadmap
and the script exits non-zero if any row is above it.

| Row | Gate limit (roadmap) |
|---|---|
| `npm ci`, `npm install` after bump, `npm install` again | 5x local |
| `git clone`, `grep -r` | 5x local |
| `rm -rf node_modules`, `cp -r node_modules` | 10x local (roadmap targets table), 5x per the `G1` gate text |

The two roadmap tables disagree for `rm -rf` and `cp -r` (10x in "Benchmark targets", 5x in the
`G1` text "no more than 5 times local disk"). The harness prints both and gates on 5x, the
stricter, until the owner chooses. See "Open questions".

**Request counts.** `metrics.mjs` reads the server's counters, so counts include every client
of the server in the stack. The mount's own health check adds about one `stat` every 2 s to
every count (the report notes this); the harness subtracts nothing and says so in the
header. The existing `docker/mount-e2e/tests/bench.py` takes counts from the mount's
`/.agent-fs/status`; that is unchanged and stays the deterministic CI check. The new harness
uses the server's view because the point is what reaches the server.

### 2. New scenarios: `git clone` and `grep -r`

Both are gate `G1` rows.

**`git clone`.** Clones a pinned repository from a local bare repository into the mount, then
into local disk for the baseline.

- The repository must not come from the network at measure time and must not be committed as
  a large blob. `fixtures/git/` holds a script `make-repo.sh` that builds a deterministic bare
  repository in the runner container: it clones a pinned tag of a public project over the
  network once (warm step, like the npm cache) and stores it in the named volume
  `agent-fs-bench_git-src`. Default: `https://github.com/expressjs/express`, tag `4.19.2`
  (small, thousands of objects, matches the npm fixture). `BENCH_GIT_URL` and `BENCH_GIT_REF`
  override.
- The timed step is `git clone --no-hardlinks <bare> <target>` followed by `git status`
  (clean). `--no-hardlinks` because hard links are not supported by the mount and git would
  otherwise fall back differently per place. The tree is the working copy plus `.git`
  (pack files, many small ref and object files, `.lock` creation, renames of `.lock` to the
  final name). That mix is the point: it exercises exclusive create (`O_CREAT|O_EXCL`),
  rename-over, and large pack writes.
- Steps: `git clone`; `git status`; `git checkout <other tag>` (many file rewrites);
  `rm -rf` of the clone.

**`grep -r` over a knowledge folder.** The agent-facing read workload.

- The folder is generated, not fetched: `fixtures/knowledge/gen.sh` writes a deterministic tree
  of markdown files into local disk, then `cp -r` (not timed) into the mount, so the same files
  exist in both places. Default shape: 5,000 files of about 1.3 KB (matching the server bench's
  seeded files) in 500 folders, with every 100th file containing a fixed phrase. `BENCH_KNOWLEDGE_FILES`
  overrides.
- Timed steps: cold `grep -r phrase` (a fresh mount process, empty cache: the harness restarts
  the `mount` service between seeding and the timed run); repeat `grep -r`; `find -type f | wc -l`;
  `ls -lR` of the root. The server's `read-batch`, `list` and `stat` counts are printed, which is how
  `MT1` shows it primes attributes from listings.
- The comparison is local `grep -r` over the same tree. Local `grep -r` of 5,000 small files
  is milliseconds, so a 5x ratio is a hard target by design (the gate text says "no more than 5
  times local disk"). The report prints absolute times next to the ratio, and the gate has a
  floor: a row passes if the mount time is at most `max(5 x local, 1 s)` to avoid failing on timer
  noise. The floor is a named constant in `report.mjs`.

### 3. A production-like Postgres profile

The profile is a file, `docker/mount-bench/postgres.production.conf`, passed to the
container with `postgres -c config_file=...` (or `-c key=value` flags in `command:`). The
server bench takes the same values through `agent_fs_testkit`'s container start (a
`BENCH_PG_PROFILE=production` switch adds the `-c` flags; the default stays the Postgres
defaults so earlier reports remain comparable).

Target box: a small production host, **2 vCPU, 4 GB RAM** for the whole stack, Postgres
getting about 2 GB of it (the benchmark machine in the report is a 2 vCPU, 3.8 GB t4g).
Values and reasons:

| Setting | Default | Profile | Why |
|---|---|---|---|
| `shared_buffers` | 128 MB | `1GB` | About a quarter of the RAM Postgres gets. The report saw single `DELETE` times grow faster than linearly once the tenant passed the 128 MB default (section 2.1, "without the index"); a 1.2 GB table at 800k files does not fit 128 MB either. |
| `effective_cache_size` | 4 GB | `2GB` | A planner hint, not an allocation. Tells the planner how much the OS plus Postgres can cache, so it prefers the index plans the server's queries are written for. |
| `max_connections` | 100 | `100` | Unchanged. The server's pool is `limits.db_max_connections` (default 32, `config.rs`), so 100 leaves room for `migrate`, `psql` and the job runner. |
| `max_locks_per_transaction` | 64 | `256` | The shared lock table holds `max_locks_per_transaction x (max_connections + max_prepared_transactions)` entries: 6,400 at defaults, 25,600 at 256 with 100 connections. The report measured 5,003 advisory locks for one deep 1,000-item `write-batch`, so two deep batches at once fail with "out of shared memory" at defaults. 256 survives four concurrent worst-case batches, the figure README "Production setup" already uses. Changing it needs a restart. |
| `work_mem` | 4 MB | `16MB` | Per sort or hash node, per query. Folder moves and deletes sort and hash subtree rows in memory, and list and grep queries sort page results. With a pool of 32 and a few nodes per query the worst case is about 1.5 GB at 16 MB; real use is far lower, but this is the value to lower first if memory is tight. |
| `maintenance_work_mem` | 64 MB | `256MB` | Index builds and `VACUUM`. Migration 0005's index build on a large tenant is the case. |
| `wal_compression` | off | `on` | The report measured 2.4 GB of WAL for an 800k-file move and 4 GB before the fix. Compression of full-page images cuts that at small CPU cost. |
| `max_wal_size` | 1 GB | `4GB` | A big move writes WAL faster than the default allows, forcing checkpoints mid-operation. |
| `checkpoint_timeout` | 5 min | `15min` | With the larger `max_wal_size`, fewer checkpoints. |
| `random_page_cost` | 4.0 | `1.1` | The bench and a typical production box use SSD or EBS; the default assumes spinning disks and can steer the planner away from the carrier and path indexes. |
| `synchronous_commit` | on | `on` | Unchanged and not to be turned off: the audit log must be durable when the request returns. |
| `autovacuum` settings | default | default | The folder-delete design (`F1`) may need tuning; that spec owns it. |

The profile applies the same values for the server bench and the mount bench so numbers
compare. Both harnesses print the active profile (name and the changed settings) in the run
header, and every report records it.

`BENCH_PG_PROFILE` takes `default` (today's behaviour) or `production`. Gate `G1` runs use
`production` only.

### 4. Real S3

s3mock runs on the same machine, so the report's blob numbers exclude the network and S3
latency (report section 5). The harness accepts a real bucket:

| Variable | Meaning |
|---|---|
| `BENCH_S3_BUCKET` | Bucket name. If set, the harness uses real S3 and does not start the `s3` service. |
| `BENCH_S3_REGION` | Region (default `us-east-1`). |
| `BENCH_S3_ENDPOINT` | Optional, for an S3-compatible service; sets path-style addressing. |
| `BENCH_S3_PREFIX` | Optional blob prefix (default `bench-<random>`), so a run never touches other data. |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | Credentials, read from the caller's environment only. |

Rules:

- Credentials are passed to the server container with `environment: [AWS_ACCESS_KEY_ID, ...]`
  (variable name only, no value) so compose copies them from the caller's environment. They
  never appear in a committed file, in the script's `set -x` output (`run.sh` never uses
  `set -x`), or in the report. The header prints only the bucket, region and prefix.
- The run writes under a unique prefix and, on exit, deletes objects under that prefix (the
  `trap`). It refuses to start if the prefix is empty or equals the bucket root.
- The report notes "real S3" and the region; a run from a laptop to a distant region measures
  the network, so the report records where the runner sits. The recommended setup is an EC2 or
  similar instance in the bucket's region.
- The server bench (`cargo test ... --test bench`) gets the same variables for the blob-heavy
  scenarios (`scale::large_file`). Its testkit builds the server config's `blobs` section from
  them. The default stays s3mock.

### 5. Mount backends

`G1` says "Through the mount, on Linux and macOS". Under CLAUDE.md, mount code never runs on
the macOS host, and `N1` is "tested in Docker". So the harness measures the NFS backend the way
`N1` is tested: a Linux container runs the NFS loopback server, and a second container (or the
same, privileged) mounts it with the Linux NFS client. `run.sh` takes `BENCH_MOUNT_BACKEND=fuse`
(default) or `nfs`, and `nfs` is available once `N1` is merged. The macOS kernel's NFS client
differs from Linux's, so a macOS number needs a run on a real Mac. The harness does not do that;
the owner's decision is in "Open questions".

### 6. How results are recorded

- One dated report per milestone in `docs/benchmarks/`, named
  `YYYY-MM-DD-<milestone>-report.md` (the first is `2026-11-09-baseline-report.md`). Milestones:
  the `v0.1` gate run, and any PR-level comparison the owner wants kept.
- A report has the sections of the baseline report: summary, machine and method, then one
  section per scenario. It adds a header block the harness prints: git commit, machine
  (instance type, vCPU, RAM), Postgres profile and changed settings, S3 mode (s3mock or real,
  region), mount backend, server limits overridden, harness version (commit of
  `docker/mount-bench`).
- Raw logs are not committed. `run.sh` writes them to `target/bench/<timestamp>/` (already
  untracked) and prints the path. The report states that and keeps only the tables.
- A performance PR (roadmap: "A performance item states its benchmark numbers before and
  after") pastes the two relevant tables into the PR description and does not add a report
  file. A report file is for a milestone.
- Numbers in specs and READMEs quote a report by filename.

### 7. Operator documentation

README "Production setup" gets a new item "Postgres settings" with the table of section 3
(setting, value, reason, in operator terms), and the existing "Lock table" item (item 2) keeps
its measurements and points to it. The README "Performance" section is updated to say which
profile its numbers used and to link the report; its Apple-silicon table stays labelled as
measured on that machine. The README's "Development" section and `CLAUDE.md` "Commands" gain
the `docker/mount-bench/run.sh` line. The reference compose of `P1` uses the same Postgres
settings (`docker/mount-bench/postgres.production.conf` is the single source; `P1` copies it
into `deploy/`, and a CI check compares the two files byte for byte).

### Concurrency and safety notes

- Never run two harnesses at once, and never run a harness during `cargo test` (CLAUDE.md:
  never two `cargo test` at once). The scripts take `flock` on `target/bench/.lock` and fail
  with a message if it is held.
- Nothing in the harness changes the server or the mount. It reads `/metrics` and runs
  tools in the runner container.

## Testing

| Test | Proves |
|---|---|
| `docker/mount-bench/run.sh --smoke` | A short run (small npm fixture, 200-file knowledge folder, tiny git repo) completes and prints every table. Runs in CI on a manual dispatch, not per PR. |
| Unit test of `report.mjs` and `delta.mjs` (`node --test`, in the runner) with canned logs | The ratio, the gate limits and the floor are computed as specified, and a miss exits non-zero. |
| `BENCH_S3_BUCKET` dry run with an empty prefix | The script refuses to start. |
| Server bench with `BENCH_PG_PROFILE=production` | The profile applies: the bench prints `SHOW shared_buffers` and `SHOW max_locks_per_transaction` in its header. |
| Reproduce the report | A run at the baseline commit with `BENCH_PG_PROFILE=default` and `BENCH_NPM_BIN_LINKS=0` lands within noise of report section 6 (for example `npm ci` about 110 s on the same t4g). This is the acceptance check for the move. |

## Rollout and compatibility

- `B1` lands one PR: `docker/mount-bench/`, the testkit profile and S3 switches, README and
  `CLAUDE.md` text, and a first run recorded in a new dated report only if the owner asks.
- The scratch directory stays outside the repo and is not deleted by this work.
- `docker/mount-e2e/` is untouched; `run.sh --bench` there stays the deterministic CI gate.
- After `P1` splits the artifacts, the compose build targets change; the harness is updated in
  that PR, and `mount-bench` stays the one place that composes a mount stack for measurement.
- After `R1`, names follow the rename mechanically (project `mindmount-bench`, env variables).

## Open questions

1. **Gate limits for `rm -rf` and `cp -r`:** roadmap "Benchmark targets" says 10x, `G1`
   text says 5x. Recommended: gate on 5x (the gate text) once `MT3` lands, report 10x as the
   per-item target meanwhile. The owner should make the two roadmap tables agree.
2. **macOS measurement:** the rule forbids mounting on the Mac host, so the `G1` "on macOS"
   number would come from the NFS backend on the Linux NFS client. Recommended: accept that for
   v0.1 and add one manual macOS run by the owner, recorded in the report, as a sanity check,
   outside the rule's scope of agent runs.
3. **Real S3 for the gate run:** recommended yes, one run, in the bucket's region, in addition
   to the s3mock run; the owner provides the bucket and credentials through the environment.
4. **Git fixture:** pinned public repository fetched on the first run (recommended) versus a
   synthetic generated one (no network, less realistic).
