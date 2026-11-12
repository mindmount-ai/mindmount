# Speed benchmark: design

**Status:** design pre-reviewed by the owner proxy in a brainstorming session, 2026-11-12. The
owner reviews it on the issue and on the PR.
**Source:** initiative note `docs/product/initiatives/2-speed-measure.md` (local, not in the
repository). Its decisions 1–7 and "done when" were agreed with the owner on 2026-11-12 and are
taken as given here. The next initiative, "speed: make it fast" (`3-speed-fast.md`), is built
on this branch and judged with this harness. Code facts are from `main` at `9a97f0a`.

## Goal

Numbers before any speed change, so every speed change shows a before and an after. One
command runs agent work (npm, git, grep) through the mount and on local disk, in three
benchmark profiles, and prints a report: the ratio (mount ÷ local), the absolute times, the
requests the mount sent and the server time they took. A second form of the command compares
two runs. Nothing in the mount or the server gets faster in this PR, and no product code
changes.

## Context

What exists today (`main`):

- **No agent-work benchmark in the repository.** The November 9 numbers (`npm ci` 5.1 s local
  against 110.1 s on the mount, 22×, 40,128 requests; `rm -rf node_modules` 400×; `cp -r` 81×)
  came from scratch files and then from a harness on the old branch
  `issue/16-b1-benchmark-harness` (`bench/mount/`), which was never merged. That branch still
  uses the old product name, item codes, s3mock, Postgres 16 and a gate mode. No git or grep
  ratio was ever published.
- **`docker/mount-e2e/run.sh --bench`** (`tests/bench.py`) checks request counts of `ls`,
  `find`, `grep -r`, a save and a large read against fixed budgets. **`cargo test --release -p
  mindmount-server --test bench`** measures the HTTP API. Both stay as they are (decision 2).
- **The e2e stack** (`docker/mount-e2e/docker-compose.yaml`) is the pattern: its own Postgres 17
  and RustFS (S3, in memory), `migrate`, the server, FUSE mounts in containers sharing a bind
  folder (`rshared` on the mount, `rslave` on the runner), toxiproxy
  (`ghcr.io/shopify/toxiproxy:2.9.0`) in front of the server, and a `trap` that runs
  `down -v` and `docker/mount/cleanup-share.sh`. Images come from the root `Dockerfile`
  targets `server` (holds `mindmount-server`) and `mount` (holds `mindmount`).
- **The server's `/metrics`** (own listener, port 9464, `crates/mindmount-server/src/telemetry.rs`)
  has `mindmount_http_requests_total` and the histogram `mindmount_http_request_duration_seconds`,
  both labelled by method and route template.
- **The mount's default rejected names** (`crates/mindmount-mount/src/names.rs`) include
  `node_modules`, `.git`, `target` and `.cache`. The mount's `--config` TOML file replaces the
  list with `rejected_names` (`MountSettings`, `crates/mindmount-mount/src/config.rs`), so a
  bench-only list needs no code change.
- **The mount cannot create symbolic links** (by design for now), so npm runs with
  `--no-bin-links` (decision 6). The mount's content cache lives under `--cache-dir`
  (default `/var/cache/mindmount`) inside the mount container.
- **Small files live in Postgres.** A file whose body ends within the tenant's inline limit
  (256 KiB by default) is inline content; only larger files reach S3. In the npm fixture that
  is a few hundred of 10,145 files, in git the pack file, in grep none.

## Decisions

Owner decisions (agreed 2026-11-12, from the initiative note):

1. **Port, don't redesign.** Take what fits from the old harness: the pinned npm and git
   fixtures, the runner, the ratio report, the production-like Postgres profile. Its draft
   specs and server fixes stay behind.
2. **Standalone.** Never part of `cargo test`, `docker/mount-e2e/run.sh` or CI. One command
   runs every scenario in every profile. The e2e benchmark and the server benchmark stay.
3. **Scenarios** on the mount and on local disk, reported as ratio, absolute times and the
   mount's request counts: npm (`npm ci`, install after a version bump, install again with no
   change, `rm -rf node_modules`, `cp -r` of the tree); git (clone from a local copy,
   `git status`, checkout of a second tag, `rm -rf`); grep (cold `grep -r` after a remount,
   warm `grep -r`, `find`, `ls -lR`). No network download during a timed step.
4. **Three benchmark profiles** with toxiproxy: local (no added delay); cloud-like (about 1 ms
   to Postgres, about 20 ms to S3); remote mount (cloud-like plus 50 ms between the mount and
   the API). One manual run against real S3 is reported, never a pass or fail.
5. **Same machine, same settings.** All runs use the dev box (2 vCPU, 7 GB, arm64) with the
   production-like Postgres profile. Every report starts with a header: machine, Postgres
   settings, commit.
6. **npm always runs with `--no-bin-links`**, on both sides.
7. **A bench-only mount config** allows `node_modules` and `.git`.

Decided in the design session (owner proxy):

8. **Location: `docker/mount-bench/`**, next to `mount-e2e`, one folder, one `run.sh`. The
   server and mount images come from the same `Dockerfile` targets as mount-e2e; the toxiproxy
   image is the same. The runner has its own small image (node and git), because mount-e2e's
   runner builds pjdfstest and fsx and has no node.
9. **No speed targets in this PR.** The report shows ratios, times, request counts and server
   time. "Make it fast" adds its targets (5×/10×, the 1 s floor) as a column with its own
   constants. No gate mode is ported.
10. **Where time goes comes from the server's `/metrics` only.** Per mount step: requests per
    route and server time per route (the delta of the duration histogram's `_sum`), and a
    total of each. The column is called "server time, summed over requests" and is never
    subtracted from the wall time: npm and git send requests in parallel, so the sum can
    exceed the step's time. No mount status counters, no `pg_stat_statements`.
11. **Local disk is measured once per run, three times, median per step.** The profiles do not
    touch local disk, so all profiles share those numbers. The mount side runs once per
    profile. No repeat switch.
12. **Each run writes `results.json`**, and `run.sh compare BEFORE AFTER` prints a before/after
    table per profile. It warns when the two headers differ and still prints.
13. **The grep tree is generated**: the old notes generator (5,000 markdown notes of about
    1.3 KB, a fixed seed), so the three scenario groups stay independent.
14. **Real S3 is the cloud-like profile with real S3 in place of the S3 container** (and so
    without the 20 ms delay), one extra report column "real S3", run only when
    `BENCH_S3_BUCKET` is set. Without it the header says "real S3: not run". The old safety
    rules come along. If the developer has no credentials, the PR says so and gives the owner
    the command.
15. **Self-check: `run.sh --smoke` only.** Small fixtures, all profiles, every step must be
    present, then a compare of the smoke run with itself. No unit tests of the scripts, no
    test mode, no CI workflow. Kept: the machine-wide lock. Dropped: every switch the owner
    decisions fix (Postgres profile, bin links, git URL and tags, notes count, npm cache
    folder) and the old testkit change for the server bench.
16. **Only the steps decision 3 names are timed.** The old `find node_modules` step is
    dropped (the grep group times `find`); the copy left by `cp -r` is removed untimed.
17. **One report table per profile**, with the scenario groups as blocks of rows, so it fits a
    PR description.

Defaults chosen in the design (the proxy saw them and did not object):

18. **Every profile uses the same network path.** The server reaches Postgres and S3, and the
    mount reaches the server, always through one toxiproxy; the local profile has no toxics.
19. **Delay on the response direction only** (toxiproxy's `downstream` stream), so one round
    trip carries the stated delay once. Toxiproxy delays each chunk from its arrival time, so
    throughput is not cut.
20. **A fresh mount container for each profile and for each cold grep** (`up -d
    --force-recreate`), so the content cache is empty and nothing from a profile before
    carries over.
21. **The npm cache is one named Docker volume, `mindmount-bench-npm-cache`**, created by
    `run.sh` outside the compose project, so `down -v` keeps it and repeat runs download
    nothing. The README says how to remove it.
22. **The bench mount config rejects only editor scratch names** (`*.swp`, `*.swo`, `*~`,
    `.#*`, `4913`). Packages ship folders such as `target` and `.cache`; a default list with
    only two names taken out could reject a folder inside a package and fail `npm ci`.

## Design

### 1. Files

```
docker/mount-bench/
  README.md               how to run, real S3, output, the npm cache volume, the page-cache drop
  run.sh                  the one command: run, --smoke, compare
  docker-compose.yaml     project mindmount-bench
  runner.Dockerfile       node 24 + git + procps + sudo (page-cache drop)
  postgres.conf           the production-like Postgres profile
  mount.toml              the bench mount config
  toxiproxy.json          three proxies
  suite/
    run-suite.sh          timed steps of one place (local, or the mount in one profile)
    steps.mjs             the step names: the contract between the suite and the report
    metrics.mjs           /metrics -> {route: {count, seconds}}
    report.mjs            results.json -> report.md
    compare.mjs           two results.json -> before/after tables
  fixtures/
    prepare.sh            the only network step: npm cache, git copy
    npm/v1, npm/v2        package.json + package-lock.json (the November pair)
    npm/smoke/v1, v2      the small pair
    git/fetch.sh          the pinned repository, or the generated smoke repository
    notes/gen.sh          the grep tree
```

Ported from the old branch with `agent-fs` renamed to `mindmount` (`AGENT_FS_*` to
`MINDMOUNT_*`, `/.agent-fs/` to `/.mindmount/`) and every item code replaced by plain words.
The old `header.mjs`, `delta.mjs` and `check-complete.mjs` fold into the scripts above; the old
`test/`, `linux/test-refusals.sh`, `bench-gate.yml` and the testkit change are not ported.

### 2. The stack

`docker-compose.yaml`, project `mindmount-bench`, no published ports:

| Service | Image | Role |
|---|---|---|
| `postgres` | `postgres:17-alpine` | `postgres -c config_file=…`: the stock config, then `postgres.conf`; `shm_size: 256mb` (parallel hashes use `/dev/shm`) |
| `s3` | RustFS, the digest mount-e2e pins | In memory (`tmpfs`), bucket made before start |
| `migrate` | `mindmount-bench/server` | `mindmount-server migrate`, straight to Postgres |
| `mindmount` | `mindmount-bench/server` | `serve`, open mode; database URL and S3 endpoint point at toxiproxy |
| `toxiproxy` | `ghcr.io/shopify/toxiproxy:2.9.0` | Proxies `postgres`, `s3`, `api` (`toxiproxy.json`) |
| `mount` | `mindmount-bench/mount` | `mindmount --server http://toxiproxy:<api port> mount /share/fs --uid 1000 --gid 1000 --config /bench/mount.toml` |
| `runner` | `runner.Dockerfile` | Runs the suite as uid 1000; `privileged` only for the page-cache drop |

- The share folder is `$MINDMOUNT_SHARE_DIR/bench` (same default root as mount-e2e), bound
  `rshared` in `mount` and `rslave` in `runner`. Local disk is a named volume `local` in the
  runner. The fixtures are a named volume; the npm cache is the external volume of decision 21.
- The mount's health check reads `/share/fs/.mindmount/status`, with a long interval once
  healthy, as mount-e2e's `mount-b`: each check costs a `stat` that would land in a step's count.
- The server keeps its default limits. `max_subtree_nodes` is not raised: the mount deletes a
  tree file by file and the folder moves npm makes are small.
- `run.sh` traps `EXIT`: `docker compose down -v --remove-orphans`, then
  `docker/mount/cleanup-share.sh` on the share folder, then the real-S3 prefix cleanup (section
  7). Nothing is mounted on the host. No global prune.

### 3. Benchmark profiles

| Profile | `postgres` proxy | `s3` proxy | `api` proxy |
|---|---|---|---|
| local | — | — | — |
| cloud-like | 1 ms | 20 ms | — |
| remote mount | 1 ms | 20 ms | 50 ms |
| real S3 (only with `BENCH_S3_BUCKET`) | 1 ms | not used: the server talks to the bucket | — |

Each delay is a toxiproxy `latency` toxic on the `downstream` stream with no jitter. The delays
are named constants in one place, printed in the header. `run.sh` sets a profile's toxics
through toxiproxy's HTTP API (port 8474, inside the stack) after removing the previous
profile's toxics. For real S3, `run.sh` recreates the `mindmount` service with the bucket
settings (section 7) after the three profiles.

### 4. Fixtures

`fixtures/prepare.sh` runs once per run, untimed, in the runner, and is the only step that uses
the network:

- **npm:** the November pair, pinned lockfiles: v1 (express 4.19.2, react 18.2.0, react-dom,
  lodash, axios, typescript, eslint, jest, webpack; 474 packages, 10,145 files in 1,400
  folders without `.bin`) and v2, the bump (598 files differ). `npm ci` of both lockfiles
  fills the cache volume; when the cache already holds them, it downloads nothing.
- **git:** a bare repository with two tags of fastapi (`0.162.4` and `0.150.0`, commit SHAs
  pinned and checked), fetched into the fixtures volume. A tag that tracks a symbolic link is
  refused, since the mount cannot create one.
- **notes:** `notes/gen.sh DEST FILES` writes 5,000 notes of about 1.3 KB in 500 folders, every
  100th with a fixed phrase, with its own random generator: the same bytes on every run.

`--smoke` uses the small npm pair, a generated 50-file git repository with two tags, and 200
notes.

### 5. Steps

| Group | Step | Command (in the group's folder) |
|---|---|---|
| npm | `npm ci` | `npm ci` |
| npm | install after the bump | copy v2's `package.json` and lockfile in (untimed), `npm install` |
| npm | install again | `npm install` |
| npm | `rm -rf node_modules` | `rm -rf node_modules` |
| npm | `cp -r node_modules` | `cp -r <local source tree>/node_modules node_modules`; then `rm -rf` untimed |
| git | `git clone` | `git clone --branch <tag 1> file://<bare copy> clone`; checked: a tracked file exists, exactly one pack file |
| git | `git status` | `git status --porcelain` in the clone; checked: empty |
| git | `git checkout` | `git checkout <tag 2>` |
| git | `rm -rf` | `rm -rf clone` |
| grep | cold `grep -r` | before it, untimed: a fresh mount container (mount side), a page-cache drop (local side); `grep -r <phrase> .` |
| grep | warm `grep -r` | `grep -r <phrase> .` |
| grep | `find` | `find . -type f` |
| grep | `ls -lR` | `ls -lR` |

- Every npm call: `--offline --no-audit --no-fund --ignore-scripts --no-bin-links
  --loglevel=error --cache <cache volume>`.
- The grep tree is copied into the place untimed before the group. The `cp -r` source is a
  local tree installed untimed from v1.
- A failed step makes the later steps of its group at that place "skipped", since they would
  measure a broken tree. A watchdog kills a step that runs longer than a named limit, set well
  above the slowest remote-mount step, and logs it failed.
- The suite works from `/` and holds nothing open under the mount, so a remount can stop the
  mount cleanly. It asks `run.sh` for a remount through a request file in the run folder, as
  the old harness did, and waits for the answer.

**Order of a run:** prepare the fixtures; the local side (each group three times, from an empty
folder each time); then for each profile: set the toxics, fresh mount, each group in a new
folder `/share/fs/<profile>/<group>`.

### 6. Measuring

- **Time:** wall time of the step's command, from bash's `EPOCHREALTIME`.
- **Requests and server time (mount side only):** before a step, a snapshot of `/metrics`;
  after it, snapshots every 500 ms until two in a row are equal (the mount saves some files at
  release, after the command exits), at most 10 s. The step's numbers are the differences:
  `mindmount_http_requests_total` per method and route, and the `_sum` of
  `mindmount_http_request_duration_seconds` per method and route. A step whose counts did not
  settle is marked, and the report says so.
- **Local side:** each step's median of three runs.

### 7. Real S3

Set by the caller's environment only:

| Variable | Meaning |
|---|---|
| `BENCH_S3_BUCKET` | The bucket; turns the real-S3 column on |
| `BENCH_S3_REGION` | Default `us-east-1` |
| `BENCH_S3_ENDPOINT` | Optional, for an S3-compatible service (path-style) |
| `BENCH_S3_PREFIX` | Default `bench-<random>`; never empty or `/`, segments of `[A-Za-z0-9._-]`, no `.` or `..` |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | Passed into the server container by name only |

- Credentials never appear in a committed file, a log, the header or the report. `run.sh` never
  uses `set -x`. The header shows the bucket, region and prefix only.
- At exit, the run deletes the objects under its own prefix and nothing else.
- The report adds one line: only files over the inline limit reach S3 (few in npm, the pack in
  git, none in grep).

### 8. Output

Each run writes `target/bench/<UTC time>/`: `results.json`, `report.md`, and the server and
mount logs. `run.sh` prints `report.md` and its folder.

**`results.json`** holds:

- `header`: commit and whether the tree had uncommitted changes; machine (instance type, CPU
  model, vCPUs, RAM), OS and kernel; the Postgres settings of `postgres.conf` as the server
  reports them (`SHOW`); the delays of each profile; S3 (the container, or bucket, region and
  prefix, or "real S3: not run"); the fixtures (npm set, git tags and their file and object
  counts, notes count); the npm flags; the bench mount config; "local: median of 3, measured
  once per run; mount: one run per profile"; smoke or full.
- `local`: per group and step, the three times and their median, and the exit code.
- `profiles`: per profile, per group and step, the time, exit code or "skipped", requests and
  server seconds per route, and whether the counts settled.

Its shape only has to stay readable across one before/after: a later PR's "before" is a run at
its base commit.

**`report.md`:** the header as a list, then one table per profile:

| Step | Local disk | Mount | Ratio | Requests | Server time, summed over requests |
|---|---|---|---|---|---|
| `npm ci` | 5.1 s | 110.1 s | 22× | 40,128 | … |

with the npm, git and grep groups as blocks of rows. Under each table, a detail list: for each
step, its requests and server time per route. A ratio rounds up, so a ratio never shows lower
than it is. Notes follow where they apply: counts that did not settle; a local cold grep whose
page cache could not be dropped.

**`run.sh compare BEFORE_DIR AFTER_DIR`** reads the two `results.json` files and prints, per
profile, `Step | Before | After | After ÷ before | Requests before → after`. If the two headers
differ in anything but the commit and the time, it prints the differences at the top, then the
tables.

### 9. The command

```text
docker/mount-bench/run.sh                      every group, every profile (+ real S3 when set)
docker/mount-bench/run.sh --smoke              the small fixtures; fails on a missing step; ends with a self-compare
docker/mount-bench/run.sh compare BEFORE AFTER
```

- **Exit codes:** 0 when every step ran and succeeded; 1 when a step failed, was skipped or is
  missing (the report is still written), or the set-up failed; 2 for a usage error.
- **Lock:** a machine-wide `flock` on a file under `/tmp` (the compose project and share folder
  are machine-wide); a second run stops with a message.
- **Build:** the images are built from the working tree, as mount-e2e does.

### 10. Documentation

- Glossary, first: **Benchmark profile** (added with this spec).
- `AGENTS.md` "Commands": the `run.sh` line. Its "Rules" already cover Docker hygiene; the
  README notes that a run must not overlap a `cargo test` or another benchmark on this box.
- `docker/mount-bench/README.md`: how to run, the real-S3 variables, the output folder, the
  npm cache volume and how to remove it, and that the local cold grep drops the host's page
  cache through a privileged runner.

## What the next initiative uses

"Make it fast" reads, in the cloud-like table: the ratio of each step (its 5×/10× targets),
request counts per route ("about 3 stats per new file", "2 puts per file in `cp -r`"), and
server time per route ("less time per request"). Its PR runs `run.sh` at its base commit and at
its head, and pastes `run.sh compare`. It adds the target column.

## Testing

- `run.sh --smoke` on the dev box: every step of every group present in local, local profile,
  cloud-like and remote mount, exit 0, then the self-compare prints with no header warning. The
  PR reports its output.
- The full run is the deliverable: its `report.md` goes into the PR description (three
  profiles, plus the real-S3 column or the owner's command to make it). Nothing is committed
  under `docs/benchmarks/`.
- `shellcheck` on the scripts. No change to `cargo test`, CI or mount-e2e, so their runs are
  not needed for this PR beyond the usual `cargo fmt --check` (nothing Rust changes).

## Out of scope

- Any speed change in the mount or the server; the two server fixes of the old report branch
  (the carrier index, the folder-move fix) go to "make it fast".
- Speed targets, gates, CI runs.
- Creating symbolic links through the mount; npm runs with `--no-bin-links`.
- Benchmarks of the macOS mount, concurrency or load.
- A committed report.
