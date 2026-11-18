# Mount benchmark

Times the work an agent does in a folder (npm, git and grep) through the FUSE mount, against the
same work on local disk, and writes a report. It runs a throwaway stack in containers (Postgres,
RustFS as the S3 store, the server, one mount, a runner), all behind one toxiproxy, so each
benchmark profile adds its own network delays. Nothing is mounted on the host. Design and
reasons: [`docs/specs/2026-11-12-speed-benchmark.md`](../../docs/specs/2026-11-12-speed-benchmark.md).

The three benchmark profiles (see `docs/glossary.md`): local (no delay), cloud-like (1 ms to
Postgres, 20 ms to S3) and remote mount (cloud-like plus 50 ms between the mount and the
server). The local side is the median of 3 passes, measured once per run; the mount side is one
run per profile. There are no speed targets: the report shows times, ratios and request counts,
and nothing passes or fails on them.

## Run

From the repo root, on a Linux host with bash, docker and flock:

```bash
docker/mount-bench/run.sh            # every group, every benchmark profile
docker/mount-bench/run.sh --smoke    # the small fixtures; ends with a compare of the run against itself
docker/mount-bench/run.sh --profile cloud-like   # the local-disk passes, then only that profile
docker/mount-bench/run.sh --versioned            # history on (30 days) for the tenant
docker/mount-bench/run.sh --group large --profile local|cloud-like   # only the large-file group (never part of a default run)
BENCH_SQLITE_COMMITS=3 docker/mount-bench/run.sh --group large --profile local
docker/mount-bench/run.sh compare BEFORE_DIR AFTER_DIR
```

`--versioned` turns file history on for the tenant, at its root (`/`), after each profile's
database reset and before the suite, so the steps run with history on. It is set at the root, not
on the measured folder: an anchor there would create the folder, and the suite stops when its
folder already exists. The report header says `History: on (30 days) for the tenant` (the window
the run set, from the header's `history_window_days`) or `History: off`, and `compare` prints
both runs' history lines.

`--profile NAME` and `--smoke` combine in any order. `NAME` is one of `local`, `cloud-like`,
`remote-mount`, or `real-s3` (which needs `BENCH_S3_BUCKET`); another name exits 2 and prints the
list. The header's `profiles_measured` says what the run measured, and the report and `compare`
cover only those.

`--group NAME` runs one group: `npm`, `git`, `grep`, or the opt-in `large`; another name exits 2
and prints the list. A run without `--group` runs `npm`, `git` and `grep` and never `large`. The
header's `groups` says what ran.

## The large group

Five steps of an agent writing into big files, each named by what it does: "append 1 KB to a
1 GiB log", "SQLite single-row commits on a 100 MB database", "256 random 4 KiB writes across
1 GiB", "rewrite a 200 MB CSV, one line changed", "rewrite a 200 MB CSV, one line inserted". Then
five steps that are reported only, never gated (chunked storage):

- "a second mount re-reads the 1 GiB file after a small commit" and "re-read a 6 MiB file after a
  small commit": the file arrives through the API, the mount reads it once and its content cache
  settles (its `cache_bytes` stops growing), then another writer commits one 4 KiB page in a
  chunk in the middle of the file, as a delta write through the API (`PATCH`, what a second
  mount sends; the benchmark has one mount, which plays the second one here). The set-up waits
  past the mount's 1 s freshness window; the timed step reads the whole file and fails if it does
  not see the commit. The step's received bytes are what the mount downloaded: a large file's
  changed chunk and the new manifest, a file under 8 MiB whole. On local disk the commit is a
  write in place.
- "cp a 1 GiB file": `cp` of a file that arrived through the API. On the mount a whole-file
  `copy_file_range` is one copy request (the step line's `copy_requests`, from the mount's status
  file) and writes no chunk.
- "cold random 4 KiB reads across 1 GiB": 256 timed reads at seeded offsets of a file the mount
  has not read; the step line has the median and the p99 in ms (a p99 only with at least 100
  reads).
- "SQLite, 50 commits with history on": the SQLite step with 50 commits, in a folder with history
  on (30 days, set on the folder through the API, which creates it). On the mount it samples the
  rows of `object_deletes` every 10 commits through the request channel (`object-deletes`, which
  `run.sh` answers from Postgres). The compared SQLite step keeps `BENCH_SQLITE_COMMITS` with
  history off.

The scripts are in `suite/large/` (Node, SQLite through the built-in `node:sqlite`). With `--smoke`
every size divides by 64, except the 6 MiB file (a smaller one would fall under the inline limit).

- **Files** are made once per run on the runner's disk, from a fixed seed, and copied into the
  step's folder before the step (untimed, then synced and settled). The CSV of the rewrites is
  instead uploaded through the server's API on the mount, as a file this mount did not save
  (the mount does not cache its own large saves yet), and waited for until the mount shows it.
  The rewrites then `cat` the file once, as an editor does, so the content cache holds its chunks.
- **`BENCH_SQLITE_COMMITS`** (default 3) is the number of single-row commits of the SQLite
  step on a 100 MB database, each its own transaction with SQLite's default rollback journal.
  The count is small because each commit writes a new object of the database's size inside
  object storage, and the replaced object is kept for the delete grace: 100 commits would need
  about 10 GB of copies. Set the variable for more. The header records it.
- **Byte counters.** `run.sh` answers the suite's `counters` request with the mount container's
  `eth0` `tx_bytes` and `rx_bytes`; the suite reads them before the step and after the step's
  counts settled, so saves at release are counted. The step line records `tx_bytes`, `rx_bytes`,
  `changed_bytes`, `saves` (the step's `PUT`, `PATCH` and `POST` file requests and `POST
  /v1/batch`, from `/metrics`), `file_bytes`, and for the append and the random writes
  `open_rx_bytes`, the bytes received while the file was opened (the script reads the counters
  around its `open`). `tx_bytes` includes the TCP acknowledgements of bytes the mount receives, so
  a step that reads a lot shows more sent bytes than its requests carry. Local disk has no
  counters.
- **Object storage written.** The step line also records `object_uploaded_bytes` and
  `object_copied_bytes`: the change of the server's `mindmount_object_bytes_written_total`, by
  how (`uploaded` by the server, `copied` inside object storage), read from `/metrics` around the
  step like the request counts. The report shows them as one column, "Object storage written
  (uploaded + copied)", not gated. Mount only; a run from before the counter shows `-`.
- **SQLite's changed bytes** come from an untimed counting pass on local disk (pass 1): the same
  commits, with every page hashed before and after each. SQLite writes the same pages for the
  same statements, so the mount's run changes as many.
- **The report** adds a bytes table per profile: `Sent`, `Changed`, `Saves`, the `Limit` (2 ×
  changed + 64 KiB × saves), `Gate` (`pass` or `miss`; the one verdict in the report, and it does
  not change the exit code; an open that receives more than 64 KiB is also a `miss`), `Open
  received`, the file size (what a full upload sends per save) and the time and bytes per save.
  Per-save figures divide by the step's saves; the SQLite row also has per-commit figures (time
  and bytes divided by its commits), so a 3-commit run and a 100-commit run compare. A step's
  time leaves out the waits for the counters (the step line keeps them as `channel_seconds`).
  `compare` adds `Sent before → after` for the group.
- **Object storage per save.** Each step line also records `object_requests`, the change of the
  server's `mindmount_object_requests_total` by operation (`put`, `get`, `delete`), and
  `manifest_bytes`, the size of the step's file's manifest as `GET ?manifest` answers it after
  the step (the manifest a save's answer carries; null for a file with none). The bytes table
  shows the requests per save and the manifest; the reported-only steps have their own table.
- **After the large group** (each benchmark profile), `run.sh` records, without timing:
  - Postgres sizes: `pg_relation_size` summed over the partition tree of `nodes`, `versions`,
    their GIN indexes and `object_deletes` (a partitioned parent alone is 0);
  - the GIN pending list: `pgstatginindex` of every partition of those indexes, with its
    reloptions. `pgstattuple` is not a trusted extension, so `run.sh` installs it in the
    benchmark's own database as the superuser at each reset; the server's migrations never do.
    The indexes have `fastupdate` off, so the list stays empty; the report says so;
  - the rows of `object_deletes`;
  - `mindmount-server chunks check` in the server container (`chunks-check-PROFILE-before-release.*`);
  - the delete worker, timed: every queued row is made due at once, as if its hour of grace had
    ended, and Postgres is read every 0.1 s until the worker's pass has finished (its first
    claim, dated by the claim lease, to its finish in `job_runs`; a pass that claims and settles
    between two reads has no measured start, and a pass that does not finish within 180 s is
    reported as timed out). The wait for the job's turn (tried every 30 s, run 60 s after its
    last finish) is shown apart;
  - `chunks check` again, after the worker's deletes (`chunks-check-PROFILE-after-release.*`).

  The files are `storage-PROFILE.json`, `release-PROFILE.json` and the checks' `.jsonl`, `.stderr`
  and `.exit`; the report lists them under "After the large group". A check that does not exit
  0 fails the run (exit 1), and the report says what it found.
- **A failed scenario** is logged as a failed step with no byte fields; the suite goes on.
- **Object storage on disk.** With `--group large`, RustFS keeps its objects on a disk volume
  instead of memory (`large-data.yaml`, removed with the run's `down -v`): a full-size run writes
  several GiB of objects that stay until the server's delete grace ends. Other groups keep memory,
  so their numbers stay comparable. The report header says where the objects were.
- **A full upload's wall time** comes from the baseline run (the run at the commit before delta
  writes), not from a computation: the report's per-save size says what a full upload sends, not
  how long it takes.

Each step ends with `sync` on a marker file (`.bench-sync` at the root of the place), inside the
timing. On the mount that returns once the server holds the step's work, so a step is not cut
short by uploads still queued behind it; on local disk it is a cheap flush. The marker is a file
because the mount has no folder sync. A mount step whose request counts settle more than 0.5 s
after it ended is marked "(work after the sync)". The suite also prints `starting <place> /
<group> / <step>` before each step. Before and after come from the same harness: a "before" run
is made with this harness at the base commit, never with an older copy of it.

**The change feed.** Around each mount step the suite also reads the server's feed metrics
(`/metrics`) and the mount's status file (`/.mindmount/status`): before the step's request counts,
and after they settled, so the status read's own requests count in no step. The step line gets a
`feed` field, and the report a table per profile, "Change feed, per step":

- from the mount's status lines: folders subscribed at the end of the step (`feed folders`),
  `answers trusted by feed` and `repeat requests in subscribed folders` during the step, and the
  repeats as a share of the step's requests. A remount restarts the mount's counters; such a step
  shows no mount numbers.
- from the server, over the step and its settle wait: feed frames, checks, feed statements
  (`mindmount_feed_statements_total`) and catch-up queries (`mindmount_feed_catch_ups_total`) per
  second; rows read per check; the check time's median and p99, read from the
  `mindmount_feed_check_seconds` buckets (linear inside a bucket); and `relist` lines. The checks,
  their rate and their times include failed checks (`outcome="failed"` in the histogram), and
  the failed ones are printed next to the p99 by reason from `mindmount_feed_check_failures_total`,
  for example `> 1 s (12 timed out)`. A median or p99 that falls in the histogram's top bucket
  prints as `> 1 s` (the top bound): the buckets cannot tell how far past it the checks took, so
  no number is made up. Runs made before failed checks were recorded show the top bound as a
  number (`1000.00`) and no failed checks.

Below the table, the spec's goal for `npm ci` and `npm install`, measured and not gated: at most 1%
of a step's requests are repeat requests in subscribed folders (`met` or `missed`).

Exit 0 means every expected step ran and succeeded. Exit 1 means a step failed, was skipped or
is missing, a `chunks check` after the large group found something or failed (the report is
still written), or the set-up failed. Exit 2 is a usage error, or, for
`compare`, a missing or unreadable `results.json`.

A full run is long: each request through the remote-mount profile carries 50 ms, and a step
makes thousands of them. Use `--smoke` to check that everything works first. Do not run it
alongside a `cargo test`, another benchmark run or any other heavy work on a small box: the
numbers would measure the contention. A second run on the same machine stops with a message
(the compose project and the share folder are machine-wide).

## Compare two runs

```bash
docker/mount-bench/run.sh compare target/bench/<before> target/bench/<after>
```

Prints, for each benchmark profile both runs have (and the real-S3 run when both have it), a
table of `Step | Before | After | After ÷ before | Requests before → after` for the mount, each
step's requests per route before → after, the change feed's numbers before → after when either
run has them, and for the large group a table of the bytes sent before → after.
When the two headers differ in anything but the commit, the dirty flag, the start time and the
real-S3 prefix, a `Header differences:` section comes first: a comparison across different
machines or settings is not a comparison of the code. It runs in a throwaway runner container,
so the host needs no node, and it works before any full run. A later change's "before" is a run
at its base commit.

## Real S3

By default every profile uses the RustFS container. To also run one more profile against a
real bucket (1 ms to Postgres, no added delay to S3, which is real):

```bash
BENCH_S3_BUCKET=my-bucket [MINDMOUNT_BLOBS__REGION=eu-west-1] docker/mount-bench/run.sh
```

`BENCH_S3_BUCKET` is the only switch; the region defaults to `us-east-1`. The server writes under
a prefix `run.sh` makes itself (`bench-<random>`). Credentials reach the server container by
name only, from your environment: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and
`AWS_SESSION_TOKEN` (when set). They are never written to a file, a log, the header or the
report. With none of them set, the server looks for an instance role over IMDSv2; from inside a
container that often needs the instance's metadata hop limit set to 2. When the role is not
reached, pass the keys.

`run.sh` deletes nothing in the bucket. At exit it prints the command that removes the run's
objects, which you run yourself:

```text
aws s3 rm --recursive s3://<bucket>/<prefix>/
```

While the run goes on, the server itself removes the objects of the files the steps delete,
within the run's prefix. Only files over the inline limit (256 KiB) reach S3; the report says how
many that is for each group.

## Output

Each run writes `target/bench/<UTC time>/`: `results.json` (what `compare` reads), `report.md`
(the header as a list, then one table per benchmark profile with times, ratios, requests and
server time, a detail list per route, and the change feed's table), `steps.jsonl`, `header.json`, and the server and mount
logs. `run.sh` prints `report.md` and the folder when it ends.

## Things to know

- **The npm cache** is a docker volume, `mindmount-bench-npm-cache`, kept between runs so the
  steps run offline. Remove it with `docker volume rm mindmount-bench-npm-cache` (the next run
  fills it again).
- **The page cache.** The local cold grep needs an empty page cache.
  A throwaway privileged container drops the host's page cache for it. This also empties the
  npm cache's files from memory, a small effect on the next npm step.
- **Teardown.** The stack, its volumes and the share folder are removed when the run ends, even
  when it fails or is interrupted; only the run folder stays.
