# Benchmark report: baseline at `main` (waves 1–6)

**Status:** complete.
**Branch:** `perf/benchmark-report`, from `main` at `c988294`.
**Purpose:** measure the current design before the database-architecture and performance
specs. The project is not live, so the numbers decide the design, not a release.

## Summary

**Fixed on this branch** (each with its measurement below):
1. **Missing index on the ACL-carrier foreign key** (migration 0005). Every delete scanned the
   tenant: a single `DELETE` took 1.27 s in a 1.5M-row tenant (8 ms with the index), and a
   100k-file folder delete did not finish in 11 minutes (51 s with the index).
2. **New migrations were silently not applied** in builds (`build.rs`).
3. **A folder move wrote every row twice** (one-line change in `apply_rebase`): an 800k-entry
   move went from 254 s to 87 s.

**What the numbers say about the design:**
- **Folder moves are fine at this scale with the fix:** about 0.1 ms per entry, 87 s for
  800k on this t4g, without blocking the rest of the tenant. The server holds the subtree in
  memory (+383 MB at 800k). Keying by path is not the bottleneck it looked like.
- **Folder deletes are bound by foreign-key triggers:** about 0.55 ms per entry (457 s for
  800k), from three per-row triggers on 32-partition tables. Indexes cannot fix that; a
  faster delete needs a design change (hide the folder at once and remove its rows in the
  background, or drop the per-row foreign keys).
- **Single-file requests are bound by round trips:** about 15 statements, 7 ms per `DELETE`.
  1,000 deletes take 4–7 s, against 0.25 s for a 1,000-file `write-batch`. A batch delete
  endpoint is the fix.
- **The mount is 20–400× slower than local disk for dependency installs.** One request per
  file (the batch endpoints are never used), about 3 `stat`s per new file, 2 `PUT`s per file
  for `cp -r`. And `npm install` fails outright, because the mount does not create symlinks.
- **Large files:** a 1-byte change or a 1-byte append to a 100 MB file rewrites the whole
  object (3.7 s each, 100 MB stored per version).
- **On this machine** two spec targets are missed: list first page (7.8 ms, target 5 ms) and
  a 1,000-item `write-batch` (420 ms, target 300 ms). A deep 1,000-item batch takes 5,003
  advisory locks, close to the 6,400-entry lock table of a default Postgres.

**Limits:** `max_subtree_nodes` (100,000) and the mount's `rejected_names` were lifted only in
the benchmark configuration, not in the product defaults. With the fixes, a 1M cap is
workable for moves; for deletes, 7–8 minutes in one request is too long for most HTTP clients,
so the delete design should change before the cap goes up.

## Machine and method

- AWS t4g (Graviton, arm64): 2 vCPU, 3.8 GB RAM, no swap, 150 GB EBS. Burstable: long runs
  can use up CPU credits (no steal time was seen in these runs).
- Server benchmarks: `cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture`.
  The server runs in the test process over loopback HTTP. Postgres 16 and s3mock run in
  testcontainers with **default settings** (`shared_buffers` 128 MB, `max_locks_per_transaction` 64).
  New scenarios: `crates/agent-fs-server/tests/bench/scale.rs` (`scale::folder_scale`,
  `scale::delete_many`, `scale::large_file`).
- Mount benchmark: a throwaway compose stack (`agent-fs-bench`) with the server, Postgres,
  s3mock, one mount, and a `node:24` runner. `npm` runs offline from a warm cache, so the
  registry does not affect the times. Request counts come from the server's `/metrics`.
  The mount's health check adds about one `stat` every 2 s to every count.
- Limits lifted for the measurements: `max_subtree_nodes` set to 1,000,000 in the
  benchmark (product default 100,000); the mount's default `rejected_names` replaced by the
  editor scratch patterns only, so `node_modules` can be written.

## 1. Existing benchmark (spec targets)

| Operation | p50 | p99 | Spec target |
|---|---|---|---|
| `stat` | 1.79 ms | 2.92 ms | p99 < 10 ms: met |
| Inline read | 2.01 ms | 6.71 ms | p99 < 10 ms: met |
| List first page (22k children) | 7.77 ms | 8.94 ms | p50 < 5 ms: **missed** |
| Literal grep over 110k files | 402 ms | 430 ms | p50 < 500 ms: met |
| `write-batch` 1,000 items | 420 ms | 422 ms | p50 < 300 ms: **missed** |
| `write-batch` 1,000 items, deep paths | 445 ms | 446 ms | none |

- Database round trip p50: 0.38 ms.
- Advisory locks per 1,000-item batch: 1,053 (shallow), **5,003 (deep)**. Postgres sizes its
  lock table as `max_locks_per_transaction` × `max_connections` = 64 × 100 = 6,400 entries
  in total, so two deep batches at the same time can fail with "out of shared memory".

## 2. Findings that changed code on this branch

### 2.1 Missing index on the ACL-carrier foreign key (fixed: migration 0005)

- `nodes` has `FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id)`, and no
  index had `acl_node_id` in it.
- When a node is deleted, Postgres checks that no other node names it as its carrier. Without
  an index, that check was a **sequential scan of the tenant's partition, once per deleted
  row**.
- Effect: a folder delete cost (deleted rows) × (rows in the tenant). A 100k-file folder
  delete in a 200k-row tenant ran for over 11 minutes and was stopped.
- Fix: `migrations/0005_nodes_carrier_index.sql`, `CREATE INDEX nodes_carrier ON nodes
  (acl_node_id, tenant_id)`.
- **Single-file `DELETE` without and with the index** (p50 of 20 deletes; without the index
  the folders were not deleted between sizes, so the tenant grows):

  | Folder size | Without index (tenant rows) | With index (tenant rows) |
  |---|---|---|
  | 100k | 25.4 ms (about 100k) | 6.6 ms (about 100k) |
  | 200k | 72.1 ms (about 300k) | 7.2 ms (about 200k) |
  | 400k | 178.7 ms (about 700k) | 8.6 ms (about 400k) |
  | 800k | **1.27 s** (about 1.5M) | 8.4 ms (about 800k) |

  Without the index a delete grows with the tenant, and past the 128 MB of `shared_buffers`
  faster than linearly. With it, a delete stays at about 7–9 ms.
- **Column order matters.** A first version with `(tenant_id, acl_node_id)` made inserts
  19 ms per row: the planner's row estimate for the tenant was stale (3 rows against
  400,000), so the insert-side check by `(tenant_id, id)` walked the whole tenant through the
  new index instead of the primary key. With `acl_node_id` first, the planner cannot use the
  index for a lookup by tenant alone.

### 2.2 New migrations were silently not applied (fixed: `build.rs`)

- `sqlx::migrate!("../../migrations")` embeds the migration files at compile time.
  `agent-fs-server` had no `build.rs`, so adding a migration file did not rebuild the crate,
  and tests ran without it, with no error.
- Fix: `crates/agent-fs-server/build.rs` with `cargo:rerun-if-changed=../../migrations`.

## 3. Folder move and delete at scale

Each folder is a dependency-like tree under its own root: 1,000 files per top folder, 20 per
leaf folder, 256-byte inline files. One tenant; the folder is deleted before the next size.
With migration 0005.

| Files | Table size | Single `DELETE` p50 | Move | Move WAL | Move RSS | Folder delete | Delete WAL | Delete RSS |
|---|---|---|---|---|---|---|---|---|
| 100k | 92 MB | 6.6 ms | 24.1 s | 357 MB | +58 MB | 50.6 s | 75 MB | +59 MB |
| 200k | 297 MB | 7.2 ms | 50.9 s | 821 MB | +84 MB | 108.6 s | 290 MB | +83 MB |
| 400k | 643 MB | 8.6 ms | 112.3 s | 1.8 GB | +172 MB | 218.4 s | 699 MB | +161 MB |
| 800k | 1.2 GB | 8.4 ms | 253.6 s | 4.0 GB | +392 MB | 457.1 s | 1.55 GB | +259 MB |

- Both grow linearly: a move costs about **0.3 ms per entry**, a folder delete about **0.55 ms
  per entry**.
- During a move, a write to another folder took 21–404 ms, and a read inside the moving
  folder took 3–10 ms (it sees the old state). A move does not block the rest of the tenant.
- RSS: the server holds every row of the subtree in memory, plus the audit records.
- The audit table `changes` reached 1.4 GB after these runs: one row per moved or deleted
  entry.

**Why a folder delete costs 0.5 ms per entry** (`EXPLAIN ANALYZE` of a 1,000-file folder
delete: 531 ms in total). The rows are found with one index scan; almost all the time is in
three foreign-key triggers that Postgres runs for each deleted row:
1. `nodes.target_id` (`ON DELETE CASCADE` for links);
2. `nodes.acl_node_id` (the carrier check, now indexed);
3. `acl_entries.acl_node_id`.

Each trigger is a query against a table of 32 hash partitions. Postgres cannot batch these
checks, so the per-row cost stays whatever the indexes.

**What a move runs** (`move_locked` in `store/moves.rs`): one transaction of about a dozen
statements, all set-based, no per-row round trips:
1. resolve both paths, take the advisory locks, resolve again;
2. access checks on source and destination;
3. `SELECT` every row of the subtree into the server's memory (the RSS column);
4. `UPDATE … SET acl_node_id` over the subtree;
5. `UPDATE … SET path` over the subtree;
6. a check that no moved link sits inside its own target;
7. `INSERT` one `changes` row per moved entry, as arrays through `unnest`;
8. the idempotency record, then commit.

Step 3 exists to check write access on every carrier and to build the audit rows. A move
that does not load the subtree into memory would need those checks in SQL, or one
"folder moved" audit row instead of one per entry.

**Why a move writes so much** (`apply_rebase` in `store/moves.rs`). It runs two `UPDATE`s
over the whole subtree: first `SET acl_node_id` on every row whose carrier is outside the
subtree, **even when the value does not change** (a move within one ACL area, as here), then
`SET path`. Every row and its index entries are written twice.

**Fixed on this branch:** the first `UPDATE` now skips rows that already have the
destination's carrier (`AND acl_node_id <> $5`). Same result, measured with
`BENCH_MOVE_ONLY=1` (folders not deleted between sizes, so the tenant is larger than in
the table above):

| Files | Move before | Move after | Faster | WAL before → after |
|---|---|---|---|---|
| 100k | 24.1 s | 5.5 s | 4.4× | 357 → 241 MB |
| 200k | 50.9 s | 14.2 s | 3.6× | 821 → 543 MB |
| 400k | 112.3 s | 37.9 s | 3.0× | 1.8 → 1.2 GB |
| 800k | 253.6 s | **87.2 s** | 2.9× | 4.0 → 2.4 GB |

A move now costs about 0.06–0.11 ms per entry. The remaining cost is the `SET path` rewrite of
each row and its index entries, and one audit row per entry.

## 4. Deleting 1,000 files

Tenant of about 5,000 files.

| Method | Without index | With index |
|---|---|---|
| One `DELETE` each, one after another | 7.10 s | 6.89 s |
| One `DELETE` each, 16 at a time | 4.40 s | 4.15 s |
| `delete-folder` of the 1,000 files | 0.93 s | 0.46 s |
| `write-batch` of 1,000 files (comparison) | 0.25 s | 0.25 s |

- A single-file `DELETE` is bound by round trips: about 15 statements one after another
  (resolve, lock, resolve again, access checks, version lock, link lookup, delete, audit,
  idempotency record) at about 0.4 ms each. 16 in parallel give only 1.7× on 2 cores.
- Only a batch endpoint can spread that cost. A batch delete will still pay the 0.5 ms per
  row of foreign-key triggers (section 3): about 0.5 s per 1,000 files.

## 5. A 100 MB file

s3mock on the same machine, so network and S3 costs are not included.

| Operation | Time |
|---|---|
| Create (`PUT` 100 MB) | 3.95 s |
| Change 1 byte (`PUT` 100 MB with `If-Match`) | 3.65 s |
| Append 1 byte | 3.68 s |
| Read the whole file | 0.76 s |
| Read a 4 KB range | 35 ms |

- An append sends only the new bytes, but the server downloads the whole current object,
  adds the bytes and uploads a whole new object (`append_to` in `api/files.rs`). Its cost
  grows with the file size.
- Each version is a full object: 3 versions stored 300 MB.

## 6. `npm` through the mount

Sample project: express, react, react-dom, lodash, axios, typescript, eslint, jest, webpack
(474 packages; 10,145 files in 1,400 folders without `.bin`, 120 MB). The bump updates express, react,
react-dom, axios, typescript, eslint and webpack (598 files differ).

**Plain `npm ci` fails on the mount:** `EPERM` on `symlink` for `node_modules/.bin/*`. The
mount does not support creating symlinks (a documented non-goal), and npm links every
package's executables into `.bin`. So lifting `rejected_names` alone does not make
`npm install` work. The runs below use `npm --no-bin-links` on both sides (no symlinks;
`npx` and `npm run` then cannot find package binaries).

| Step | Local disk | Mount | Slower | Mount requests |
|---|---|---|---|---|
| `npm ci` (warm cache) | 5.1 s | 110.1 s | 22× | 40,128: 10,145 `PUT`, 29,983 `stat` |
| `find node_modules` | 0.0 s | 3.4 s | | 108: 73 `list`, 28 `read-batch`, 7 `stat` |
| `npm install` after the bump | 2.3 s | 48.3 s | 21× | 17,034: 2,008 `PUT`, 1,985 `DELETE`, 130 `move`, 12,587 `stat` |
| `npm install` again, no change | 2.1 s | 40.4 s | 19× | 14,395: 1,775 `PUT`, 1,773 `DELETE`, 46 `move`, 10,534 `stat` |
| `rm -rf node_modules` | 0.3 s | 120.8 s | 400× | 26,354: 10,166 `DELETE`, 15,365 `stat` |
| `cp -r` the tree in | 3.0 s | 243.3 s | 81× | 43,754: 20,269 `PUT`, 23,485 `stat` |
| `rm -rf node_modules` again | 0.3 s | 115.8 s | 390× | 25,855: 10,145 `DELETE`, 14,911 `stat` |

What the counts show:
- **One request per file, as predicted.** Every file is one `PUT` and every delete one
  `DELETE`. The server's batch endpoints are never used through the mount.
- **`stat` is the largest group: about 3 per new file.** npm and `mkdir` check each name
  before creating it, and the mount asks the server about every name, even inside a folder
  this mount itself just created. A mount that knew a folder was brand new could answer most
  of these locally.
- **`cp -r` sends two `PUT`s per file.** `cp` creates with `O_CREAT|O_EXCL`; the mount claims
  the name at once with an empty upload (`If-None-Match: *`), then uploads the content on
  close. npm creates without `O_EXCL`, so it costs one `PUT`.
- **npm moves folders in normal use:** 130 moves during the bump (npm moves an old package
  folder aside before replacing it).
- **The "no change" install rewrote 1,775 files.** With `--no-bin-links`, npm "changes" 28
  packages to the same version on every install (`change acorn 8.19.0 => 8.19.0`): all 28
  ship executables, and npm repairs their missing `.bin` links by reinstalling them. Local
  disk does the same (`changed 28 packages`), at 1–2 s; through the mount it costs 40 s. The
  root cause is the missing symlink support.
- Folder times on the mount read as 1970-01-01 (implicit server folders have no stored times).
  npm was not misled by them here, but other tools that compare folder times may be.

## Not yet measured

- Postgres with production-like settings (`shared_buffers`, `max_locks_per_transaction`).
- Real S3 instead of s3mock.

## Raw output

Saved under `target/bench/` while the work is in progress (not committed).
