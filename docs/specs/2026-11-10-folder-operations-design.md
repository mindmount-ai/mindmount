# Folder operations at scale: design

**Status:** draft, 2026-11-10, awaiting review. Post-v0.1: none of these items blocks the first
release.
**Work items:** `F1`, `F2`, `F3` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `F1` on `S2`; `F2` on `B1`; `F3` on `F1` and `F2`.

## Problem

Numbers from `docs/benchmarks/2026-11-09-baseline-report.md` (t4g, 2 vCPU, default Postgres
settings, migration 0005 applied).

**Folder delete is bound by per-row foreign-key triggers** (report section 3).
`delete_folder` in `crates/agent-fs-server/src/store/folders.rs` runs one transaction:
`subtree()` loads every row, `check_subtree_writable` checks each carrier,
`links_into_from_outside` collects links, `delete_subtree` runs one range `DELETE`, and
`record_folder_delete` writes one `changes` row per node. The `DELETE` itself is set-based,
but Postgres runs three row-level triggers for every deleted row
(`migrations/0001_init.sql`):

1. `nodes (tenant_id, target_id) REFERENCES nodes ON DELETE CASCADE` (links);
2. `nodes (tenant_id, acl_node_id) REFERENCES nodes` (the carrier check, indexed since 0005);
3. `acl_entries (tenant_id, acl_node_id) REFERENCES nodes ON DELETE CASCADE`.

Each is a query against a 32-partition table, and Postgres cannot batch them. The cost is
about 0.55 ms per entry whatever the indexes:

| Files | Folder delete | Delete WAL | Delete RSS |
|---|---|---|---|
| 100k | 50.6 s | 75 MB | +59 MB |
| 200k | 108.6 s | 290 MB | +83 MB |
| 400k | 218.4 s | 699 MB | +161 MB |
| 800k | 457.1 s | 1.55 GB | +259 MB |

All of it happens inside one HTTP request. The client's metadata deadline is 10 s
(`DEFAULT_REQUEST_TIMEOUT` in `crates/agent-fs-client/src/config.rs`), so a delete of more
than about 15k files already times out in the CLI, and a dropped connection rolls the whole
transaction back.

**Folder move holds the subtree in memory** (report section 3). `move_locked` in
`crates/agent-fs-server/src/store/moves.rs` calls `subtree()` (`store/subtree.rs`) and keeps
every `SubtreeRow` for three uses: `check_subtree_writable` (write access per distinct
carrier), `check_rebased_lengths` (the longest rebased path) and `record_moves` (one `move`
audit row per node). At 800k entries that is +392 MB of server RSS. The audit table
`changes` reached 1.4 GB after the runs, one row per moved or deleted entry.

This branch already removed the largest move cost: `apply_rebase` now skips rows that
already carry the destination's carrier (`AND acl_node_id <> $5`). An 800k-entry move went
from 253.6 s to 87.2 s (WAL 4.0 GB to 2.4 GB), about 0.06–0.11 ms per entry. What remains
is the `SET path` rewrite of each row and its index entries, plus one audit row per entry.

During a move, a write to another folder took 21–404 ms (it is not blocked by the move's
locks, so this is contention for CPU and WAL on a 2-vCPU machine), and a read inside the
moving folder took 3–10 ms.

**The cap.** `MAX_SUBTREE_NODES` (`crates/agent-fs-server/src/config.rs`, 100,000) refuses
larger deletes and moves with `too_large`. The benchmark lifted it to 1,000,000; the report
concludes a 1M cap is workable for moves, but not for deletes as they are.

## Goals

| Measure | Today | Target | Item |
|---|---|---|---|
| Folder delete, 100k files | 50.6 s in one request | answers at once; done in 10 s | `F1` |
| Folder move, 800k files, server memory | +392 MB | no growth with folder size | `F2` |
| `max_subtree_nodes` default | 100,000 | 1,000,000 | `F3` |

"Answers at once" is made measurable here: the `delete-folder` response at 100k files has a
p50 under 200 ms, and at 1M under 1 s (one index scan, no row writes). "Done in 10 s" means
the last row of a 100k-file folder is gone 10 s after the response, on the `B1`
production-like profile. These two precise numbers are proposed by this spec; the roadmap
states only "answers at once".

Also:

- A folder move writes no more than one audit row per operation, and its WAL per entry
  drops (no per-node `changes` insert, no foreign-key check on the carrier update).
- Side-write latency during a 100k move is measured on the `B1` profile and reported in the
  `F2` PR, before and after.

## Non-goals

- An inode model or path aliases. Paths stay the keys (roadmap product decision).
- Making a move asynchronous. A move must be visible all at once at its new path; with path
  keys that means one transaction that rewrites every path (see "Rejected alternatives").
- Undoing a folder delete. A hidden folder is never shown again.
- Changing single-file `DELETE` (that is `S1`) or `delete-batch` (that is `S2`), beyond
  replacing the foreign-key cascade they rely on.

## Design

### Shared: remove the per-row foreign keys (`F1`, used by `F2`)

**Decision: drop the three self-referencing foreign keys and replace each with an explicit
set-based statement in the transaction that removes the referenced rows.**

Options evaluated:

| Option | Effect on a delete of N rows | Verdict |
|---|---|---|
| Keep the foreign keys | 3 trigger queries per row (0.55 ms per row) | the problem |
| `DEFERRABLE INITIALLY DEFERRED` | the same 3 queries per row, run at commit instead | no gain: deferral moves the cost, it does not batch it |
| Drop them; explicit statements | 1 statement per table per batch | chosen |

New migration (next free number; `0006` if nothing else claims it), named
`000N_drop_node_foreign_keys.sql`:

```sql
-- Folder deletes paid three row-level trigger queries per deleted node, about 0.55 ms each
-- row on 32 partitions. The service keeps these references itself, set-based, in the
-- transaction that removes the referenced node (spec 2026-11-10-folder-operations-design).
ALTER TABLE nodes DROP CONSTRAINT nodes_tenant_id_target_id_fkey;
ALTER TABLE nodes DROP CONSTRAINT nodes_tenant_id_acl_node_id_fkey;
ALTER TABLE acl_entries DROP CONSTRAINT acl_entries_tenant_id_acl_node_id_fkey;
```

The names are the ones Postgres generated for the unnamed constraints in `0001_init.sql`;
the plan confirms them with `\d nodes` before writing the file. The foreign keys to `blobs`
stay: they fire on insert of a referencing row and on delete of a `blobs` row (the sweep),
never on a node delete.

What replaces each foreign key:

| Foreign key | Replaced by | Where |
|---|---|---|
| `target_id … ON DELETE CASCADE` | `DELETE FROM nodes WHERE kind = 'link' AND target_id = ANY($ids)` before the target goes, with its `unlink` audit rows (the rows are already collected for the audit today) | `delete_file_locked` (`store/files.rs`), `delete_node` callers in `store/anchors.rs`, `store/links.rs`, `delete-batch` (`S2`), the folder delete below |
| `acl_node_id` (no dangling carrier) | invariant 6, kept by the code that already repoints nodes before a carrier goes (`store/acl.rs`, `store/anchors.rs`) | unchanged code; new invariant test |
| `acl_entries … ON DELETE CASCADE` | `DELETE FROM acl_entries WHERE acl_node_id = ANY($ids)` in the same statement as the node delete (a data-modifying CTE) | anchor removal, folder cleanup |

`delete_node`'s doc comment ("Links that target it go with it through the foreign-key
cascade") and `delete_file_locked`'s change accordingly.

**Integrity without the database's help.** A new test helper in
`crates/agent-fs-server/tests/it/` (`assert_references_intact`) runs three anti-join queries
(links whose target is missing, nodes whose carrier is missing, entries whose carrier is
missing; hidden rows of a pending folder delete excluded, see below) and is called at the
end of every test in `folders.rs`, `moves.rs`, `links.rs`, `anchors.rs`, `acl.rs` and
`files_delete.rs`.

The inserts benefit too: each new node no longer checks `target_id` and `acl_node_id` by
trigger. `S3` should note this when it measures `write-batch`.

### `F1`: folder delete answers at once, a job removes the rows

#### Behaviour

`POST /v1/delete-folder {path}` keeps its route, request and `200 {deleted}` response. In one
short transaction it **hides** the subtree and records the operation; the rows are removed
afterwards by a background cleanup. From the commit on, every read, write, search and move
behaves as if the folder were gone. Cleanup is invisible except for its cost.

#### Hiding without touching the rows

Rewriting or flagging 100k rows costs about what moving them costs (5.5 s at 100k), so
hiding must not write per row. Two schema additions make it O(1):

```sql
-- One row per folder delete whose rows are not all removed yet. Almost always empty.
CREATE TABLE folder_deletes (
    tenant_id     UUID NOT NULL,
    id            UUID NOT NULL DEFAULT gen_random_uuid(),
    root_path     TEXT COLLATE "C" NOT NULL,
    lower_bound   TEXT COLLATE "C" NOT NULL,   -- FsPath::descendant_bounds, stored so that
    upper_bound   TEXT COLLATE "C" NOT NULL,   -- queries compare columns, never expressions
    cutoff_seq    BIGINT NOT NULL,             -- rows with created_seq <= this are hidden
    cursor_path   TEXT COLLATE "C",            -- cleanup progress (keyset)
    operation_id  UUID NOT NULL,
    actor         TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
) PARTITION BY HASH (tenant_id);
-- 32 partitions, row-level security and grants as for every tenant table.

CREATE SEQUENCE nodes_created_seq AS BIGINT;
ALTER TABLE nodes ADD COLUMN created_seq BIGINT;   -- NULL: created before this migration
ALTER TABLE nodes ALTER COLUMN created_seq SET DEFAULT nextval('nodes_created_seq');
GRANT USAGE ON SEQUENCE nodes_created_seq TO agent_fs_app;
```

Adding a nullable column and then a default does not rewrite the table. A NULL counts as 0.

**A row is hidden** when some `folder_deletes` row of its tenant covers its path (the root
itself or strictly between the bounds) and `coalesce(created_seq, 0) <= cutoff_seq`. The
sequence tells the old rows (hidden) from rows written under the same path after the delete
(visible). The order is sound because of the path locks: the delete holds the exclusive
advisory lock on the root and reads `nextval('nodes_created_seq')` under it, and every write
below the root holds a shared lock on it. So every row inserted below the root before the
delete committed has a smaller value, and every row inserted after has a larger one. A move
cannot bring old rows into a hidden area (see "Moves and hidden folders").

**Every statement that reads `nodes` excludes hidden rows**, through one SQL fragment next to
`in_subtree!` in `store/subtree.rs`:

```rust
/// SQL: the row aliased `n` is not hidden by a pending folder delete. `folder_deletes` is
/// almost always empty for a tenant, so the anti-join costs one empty scan.
macro_rules! not_hidden { … }
// NOT EXISTS (SELECT 1 FROM folder_deletes d
//             WHERE d.tenant_id = n.tenant_id
//               AND coalesce(n.created_seq, 0) <= d.cutoff_seq
//               AND (n.path = d.root_path OR (n.path > d.lower_bound AND n.path < d.upper_bound)))
```

The sites, from `grep -l "FROM nodes" src/`: `store/node.rs` (`nodes_at_paths_sql`, the
resolver's chain rows), `store/listing.rs`, `store/search/{mod,glob,grep}.rs`,
`store/tree.rs`, `store/batch/read.rs` (prefix mode), `store/batch/write.rs`,
`store/write.rs` (the `is_a_directory` probe), `store/moves.rs` (`any_descendant`, the
aggregates below, `LINKS_IN_SUBTREE_SQL`), `store/folders.rs`, `store/external_key.rs`,
`store/history.rs` (`current_location`, the `LEFT JOIN nodes` in `CHANGES_SQL`),
`store/acl.rs`, `store/anchors.rs`, and the lookup by node ids. A test lists every SQL
constant and query string that names `nodes` and fails when one lacks the fragment, except a
short allow-list (the cleanup itself, the sweeps in `jobs.rs`, which must still see hidden
rows' blob references until the rows are gone).

**Cost gate.** The fragment ships only if the `B1` benchmark rows for `stat`, list first page
and literal grep regress by less than 2% with an empty `folder_deletes`. If the planner makes
the anti-join cost more, the fallback is to load the tenant's pending deletes once per
request (the resolver's chain statement returns them, so no extra round trip) and bind them
as arrays.

#### The delete transaction

Under the existing `LockPath` (exclusive on the root, shared on its ancestors):

1. `check_folder_target` as today (concealment order, root refused).
2. **One aggregate scan** instead of `subtree()`:

   ```sql
   SELECT count(*) AS nodes,
          count(*) FILTER (WHERE kind = 'file') AS files,
          array_agg(DISTINCT acl_node_id) AS carriers
   FROM nodes n WHERE n.tenant_id = $1 AND <in_subtree> AND <not_hidden>
   ```

   `kind` and `acl_node_id` are in the `nodes_path` index's `INCLUDE`, so this can be an
   index-only scan. `nodes > max_subtree_nodes` answers `too_large` as today.
3. Write access on each distinct carrier (`Access::perm`, cached), replacing
   `check_subtree_writable`'s loop over rows. The distinct set is bounded by the number of
   ACL carriers, not by the folder size.
4. **Links from outside into the folder** are removed now, so that no visible link points
   at a hidden node: one statement driven by the tenant's links (the `nodes_links` partial
   index), not by the subtree:

   ```sql
   DELETE FROM nodes l USING nodes t
   WHERE l.tenant_id = $1 AND l.kind = 'link' AND t.tenant_id = $1 AND t.id = l.target_id
     AND <t in subtree> AND NOT <l in subtree> AND <both not hidden>
   RETURNING l.id, l.path, l.acl_node_id
   ```

   Each returned link gets an `unlink` audit row, as today. Links inside the folder are
   hidden with it.
5. `INSERT INTO folder_deletes … cutoff_seq = nextval('nodes_created_seq')`.
6. One folder-level audit row (see "Audit").
7. The idempotency record (new `KeyedOperation::DeleteFolder(path)`), then commit.
8. After the commit, the handler hands the delete's id to the cleanup worker.

The response's `deleted` is the `files` count from step 2: the meaning stays "files deleted".

#### Cleanup job

New module `crates/agent-fs-server/src/folder_cleanup.rs`, beside `jobs.rs`.

- **Batches.** Each batch is its own tenant transaction (`state.db.tenant_tx`):

  ```sql
  WITH victims AS (
      SELECT id, path FROM nodes
      WHERE tenant_id = $1 AND <in folder bounds> AND path > coalesce($cursor, '')
        AND coalesce(created_seq, 0) <= $cutoff
      ORDER BY path LIMIT $batch
      FOR UPDATE SKIP LOCKED),
  entries AS (DELETE FROM acl_entries a USING victims v
              WHERE a.tenant_id = $1 AND a.acl_node_id = v.id),
  gone AS (DELETE FROM nodes n USING victims v WHERE n.tenant_id = $1 AND n.id = v.id
           RETURNING v.path)
  UPDATE folder_deletes SET cursor_path = (SELECT max(path) FROM gone)
  WHERE tenant_id = $1 AND id = $delete_id
  ```

  The keyset cursor makes each batch start where the last stopped, so a batch never walks
  the dead index entries of earlier batches. `SKIP LOCKED` skips a row a writer is evicting
  (below); the final pass picks up anything skipped.
- **Done.** When a batch removes fewer rows than `$batch`, one last statement checks that no
  hidden row of this delete remains from the start of the range and deletes the
  `folder_deletes` row in the same transaction. From then on the anti-join is empty again.
- **Who runs it.** The request's instance starts it at once in a spawned task, bounded by a
  semaphore (`jobs.folder_delete_workers`, default 2); a delete that finds no free worker
  waits for the next periodic pass. The task takes a session advisory lock keyed by the
  delete's id (`pg_try_advisory_lock`) on the connection it uses for its batches, the
  pattern `jobs::try_lead` uses for the leader lock. If the lock is held elsewhere, it
  leaves the delete to that holder.
- **Crash recovery.** Every periodic pass (`run_for_tenant`) tries the same lock on each of
  the tenant's `folder_deletes` rows and runs the ones it wins. A crashed instance's session
  ends, its locks go, and the next pass resumes from `cursor_path`. Batches are idempotent:
  deleting rows that are gone deletes nothing, so a lost lock or a double run costs time,
  never data.
- **Shutdown** stops a worker between batches, like `JobsHandle::stop`.
- **Pace.** Batches run back to back. Between batches the worker yields; there is no
  throttle in this version (YAGNI until the side-latency numbers ask for one).
- **Blobs.** Removed file rows stop referencing their blobs. The unreferenced-blob sweep
  collects them after `jobs.unreferenced_grace_secs` as for any delete. Snapshots keep their
  blobs alive until pruned.
- **Metrics:** `agent_fs_folder_deletes_pending` (gauge), `agent_fs_folder_delete_rows_total`
  (counter). An info log line when a delete finishes, with its row count and duration.

Config (`[jobs]`, defaults):

| Key | Default | Why |
|---|---|---|
| `folder_delete_workers` | 2 | one per vCPU on the measured machine; each holds one pool connection |
| `folder_delete_batch` | 5,000 | short transactions, small WAL bursts; the plan tunes it against the 10 s target |

#### Writes into a hidden folder, and recreating its path

A write below a hidden root is allowed and lands in a fresh, empty folder. Two cases need
care, because the hidden rows still hold their unique keys:

- **The same path.** The resolver's chain statement returns hidden rows flagged as hidden
  instead of filtering them, and `evaluate_chain` ignores them (they neither carry ACLs nor
  set snapshot policy). When the row at the physical path itself is hidden, the write
  **evicts** it in its own transaction before the insert: one `DELETE` of that node and its
  `acl_entries`. This also covers `PUT /v1/acl`, anchor and link creation at that path.
- **The same `external_key`.** The `external_key` lookup (`store/external_key.rs`) reports a
  hidden holder the same way, and the write evicts it.

A new file thus inherits the nearest visible carrier, never a hidden one. Hidden rows below
a new file's path (a hidden `/r/a/b` under a new file `/r/a`) are left for the cleanup; they
do not count for the `is_a_directory` check.

Recreating the folder with `delete-folder` again while the first cleanup runs adds a second
`folder_deletes` row with a higher cutoff. The two cleanups overlap; batches are idempotent.

#### Moves and hidden folders

- A source inside a hidden folder is `not_found` (the resolver ignores hidden rows).
- **A move whose destination is at or below a pending delete's root answers `unavailable`
  with `Retry-After`** until that cleanup is done. Rebasing a subtree onto hidden rows would
  need an eviction as large as the subtree, and it would also give old `created_seq` values
  a place under the root. The wait is bounded by the cleanup target (10 s per 100k rows).
  `Retry-After` is the remaining rows divided by the cleanup's measured rate, at least 1 s;
  the client caps what it honours at its own `MAX_RETRY_AFTER` (5 s, `transport.rs`) and
  retries.

#### Audit

**One folder-level row per folder delete** instead of one per node.

- New nullable columns on `changes` (same migration):
  - `subtree_nodes BIGINT`: set on a folder-level row, the number of nodes it covered;
    NULL on every per-node row.
  - `subtree_carriers UUID[]`: the distinct carriers in the subtree at the time.
- The row: `op = 'delete'`, `path` = the root, `acl_node_id` = the root's carrier,
  `node_id` = the root anchor's id when there is one, otherwise a fresh id that names no
  node (the column is `NOT NULL` and history already outlives nodes). No CHECK change, so no
  new `ChangeOp` value.
- The wire: `ChangeEntry` gains `subtree_nodes: Option<u64>` (serde default `None`). Older
  clients ignore an unknown response field.
- `unlink` rows for removed outside links stay per link.

Why not keep per-node rows: at 1M entries they are the largest single write of the
operation and the 1.4 GB `changes` table in the report. Nothing is lost that history cannot
answer: each file's last content hash is on its last `create`/`write`/`edit` row, and its
snapshots stay addressable by `node_id`.

**History of a single path inside the folder.** `CHANGES_SQL` (`store/history.rs`) gains one
condition: folder-level rows whose `path` or `old_path` is an **ancestor** of the queried
physical path (`$13`, the ancestors computed in Rust, matched with `= ANY`, which the
`changes_path` and `changes_old_path` indexes serve):

```sql
OR (c.subtree_nodes IS NOT NULL AND (c.path = ANY($13) OR c.old_path = ANY($13)))
```

So `GET /v1/changes?path=/r/a/x` after `delete-folder /r` returns the file's own rows and the
folder row `delete /r` with `subtree_nodes` set. The row states what happened to the folder;
it does not claim that `x` existed at that moment (the file's own rows say that).

**Visibility of a folder-level row:** as today for the root's recorded carrier. A caller who
cannot read the root's carrier but can read one of `subtree_carriers` gets the row
redacted (no paths, no context), the way `visible_entry` redacts a hidden side today.

#### Snapshots, versions and restore

- Snapshots have no foreign key to `nodes`; they stay after the rows go, and retention prunes
  them as before.
- `GET /v1/versions?node_id=` keeps answering for a deleted file.
- `POST /v1/restore` without `path` needs the node's current location (`current_location`):
  a hidden node counts as deleted, so the caller must give `path`, as for any deleted file.

#### Idempotency and repeats

- `delete-folder` accepts `Idempotency-Key` (new `KeyedOperation::DeleteFolder`). A retry
  whose first attempt committed finds the folder hidden (`not_found`), and `or_replay`
  replays the recorded `{deleted}`.
- Without a key, a second delete of the same path answers `not_found`, as for a gone folder.

#### ACL and RLS

- `folder_deletes` is a tenant table: hash-partitioned, row-level security, grants, like the
  others in `0001_init.sql`.
- The cleanup runs in tenant transactions, so RLS applies to it.
- Access is checked once, in the delete transaction, for every carrier in the subtree, as
  today. Hidden rows never grant or reveal anything: they are excluded before any access
  check sees them.

### `F2`: move without the subtree in memory

`move_locked` keeps its transaction and order. `subtree()` and `SubtreeRow` go away from the
move path; three SQL statements replace what the rows were for.

1. **Aggregates** (one scan, before any write):

   ```sql
   SELECT count(*) AS nodes,
          max(octet_length(path)) AS longest,
          array_agg(DISTINCT acl_node_id) AS carriers,
          array_agg(id) FILTER (WHERE id = acl_node_id) AS inner_carriers
   FROM nodes n WHERE n.tenant_id = $1 AND <in_subtree> AND <not_hidden>
   ```

   - `nodes > max_subtree_nodes`: `too_large`.
   - `check_rebased_lengths(longest, source, destination)` takes the number instead of rows.
   - Write access on each of `carriers`, as in `F1` step 3 (`Access::check_subtree_writable`
     takes the carrier set instead of rows).
   - `check_destination_carrier_writable`: some moved node inherits from the destination
     exactly when `carriers` has an element not in `inner_carriers`.
   - `Rebase.inner_carriers` comes from `inner_carriers`. Its size is bounded by the number of
     ACL carriers in the subtree.
2. `apply_rebase` as on this branch (carrier update skipping unchanged rows, then the path
   update). Without the foreign key, the carrier update no longer runs a trigger check per
   changed row.
3. `reject_link_inside_its_target` as today: it already scans only links (`nodes_links`).

**Audit: one folder-level `move` row**: `path` = the destination, `old_path` = the source,
`acl_node_id` = the destination's carrier, `old_acl_node_id` = the source's carrier,
`subtree_nodes` and `subtree_carriers` set as for a delete. `node_id` as for a delete. A file
move keeps its per-node row; a folder move is any move whose source is not a file or link.

**History of a file inside a moved folder.** The ancestor condition above finds the move for
either location: `/b/x` finds `move /a → /b` through its ancestor `/b`, and `/a/x` finds it
through `old_path`. The client rebases the file's path (`old_path` + the remainder) to
continue to the earlier rows, the same step it takes today with a per-node row's `old_path`.
`MoveResponse.moved` keeps its meaning (the `nodes` count).

**Memory:** the transaction holds a fixed set of values (the aggregates and the carrier
sets), whatever the folder size.

**Side-write latency during a move** (21–404 ms in the report). The move does not lock other
folders, so this is resource contention: the move's `UPDATE` produces WAL (2.4 GB at 800k)
that other commits wait behind, and both compete for two vCPUs. `F2` removes two sources of
that load (the per-node `changes` insert with its three indexes, and the carrier foreign-key
check). Splitting the path `UPDATE` into chunks inside the same transaction would not
reduce the total. The `F2` PR measures the latency on the `B1` production-like profile
(`max_wal_size`, `wal_buffers`, checkpoint settings) before and after; if it stays above
100 ms p99, the follow-up is a separate item, not part of `F2`.

### `F3`: raise `max_subtree_nodes` to 1,000,000

After `F1` and `F2`, the cap protects the answering scan and the move's single transaction,
not server memory. Changes:

| What | Today | After `F3` | Why |
|---|---|---|---|
| `MAX_SUBTREE_NODES` (`config.rs`) | 100,000 | 1,000,000 | the target |
| Server spec "Limits" table and README | 100,000 | 1,000,000 | documentation |
| Client deadline for `move` and `delete-folder` | `request_timeout`, 10 s | new `tree_timeout`, default 600 s (`Deadline::Tree` in `transport.rs`) | a 1M move takes about 60–110 s at the measured 0.06–0.11 ms per entry |
| Move survives a dropped connection | no: the handler future is dropped and the transaction rolls back | the move's transaction runs in a spawned task; the handler awaits it | a retry with the same `Idempotency-Key` then waits on the path locks and replays the result instead of redoing a minute of work |
| Waiting writers | wait for path locks without a bound | `lock_timeout` on `lock_paths`' statement, config `limits.lock_wait_secs`, default 5; on expiry `unavailable` with `Retry-After` | a write under a folder that is moving would otherwise wait up to the move's duration, past every client deadline |
| Statement timeout | none set by the server | the move sets `SET LOCAL statement_timeout` to `limits.listing.tree_statement_timeout_secs`, default 900 | an operator's role-level `statement_timeout` must not cancel a legitimate 1M move halfway; the bound is explicit instead |
| Postgres `max_wal_size` | default 1 GB | documented recommendation of at least 4 GB in the `B1` Postgres settings page | a 1M move writes about 3 GB of WAL (2.4 GB at 800k); a smaller value forces checkpoints mid-move |
| Autovacuum | default | documented: a large delete or move leaves dead tuples in one tenant partition; the docs show per-partition `autovacuum_vacuum_scale_factor` | the cleanup's `SKIP LOCKED` scans and later reads slow down over bloat |

The mount's `rename` of a huge folder goes through the client's move: with `tree_timeout`
the FUSE request waits for it. The mount spec notes that a rename of a folder near the cap
can take minutes.

`delete-folder` at 1M: the answering scan reads the index once (its p50 target is under 1 s
above); the cleanup takes about ten times the 100k figure.

### Rejected alternatives

- **Hide by moving the subtree to a trash prefix.** It costs a full path rewrite (87 s at
  800k), not "at once".
- **Flag each row as deleted.** An `UPDATE` of every row costs about what the move costs.
- **Refuse every write under a hidden root until the cleanup ends.** Simpler (no
  `created_seq`, no eviction), but a "clean and rebuild" pattern (`delete-folder build`, then
  write `build/…`) would fail for up to the cleanup's duration. Kept only for moves, where
  eviction would be as large as the subtree.
- **An asynchronous move.** With path keys, the new paths must all appear in one commit.

## Testing

All server tests go in the existing `crates/agent-fs-server/tests/it` binary.

| Module | Test | Proves |
|---|---|---|
| `tests/it/schema.rs` | the three foreign keys are gone; `folder_deletes` has RLS and 32 partitions | the migration |
| `tests/it/folders.rs` | a delete answers before its rows are gone (cleanup paused by a test hook), and `stat`, `list`, `read`, `glob`, `grep`, `tree`, `read-batch` (paths and prefix), lookup by id and by external key all treat the folder as gone | hiding is complete |
| `tests/it/folders.rs` | every SQL string that names `nodes` uses `not_hidden!` or is on the allow-list | no read path is forgotten later |
| `tests/it/folders.rs` | write into the hidden folder at a hidden path and at a new path; both visible, the hidden sibling not; the new file's carrier is the visible one; an `external_key` held by a hidden row can be reused | recreation |
| `tests/it/folders.rs` | the cleanup removes every hidden row and no new row; `folder_deletes` ends empty; `assert_references_intact` | cleanup scope |
| `tests/it/folders.rs` | kill the cleanup between batches (drop its connection); the next `jobs::run_once` resumes from the cursor and finishes | crash recovery |
| `tests/it/folders.rs` | two overlapping deletes (`/r/a`, then `/r`) | idempotent batches |
| `tests/it/folders.rs` | a link outside pointing into the folder is gone at the response, with an `unlink` row; a link inside goes with the cleanup | links |
| `tests/it/moves.rs` | a move into a pending delete answers `unavailable` with `Retry-After`, and succeeds after the cleanup | the move rule |
| `tests/it/moves.rs` | the move's checks (write access per carrier, destination carrier, path length, inner carriers) give the same answers as before on the existing cases | `F2` keeps behaviour |
| `tests/it/history.rs` | one folder-level row per delete and per folder move; a file query finds it through an ancestor, on either side of a move; redaction for a caller who reads only an inner carrier | audit |
| `tests/it/idempotency.rs` | a keyed `delete-folder` retry replays `{deleted}` | idempotency |
| `tests/it/history.rs` | versions by `node_id` of a file in a deleted folder; restore without `path` refuses, with `path` succeeds | snapshots |
| `tests/it/locks.rs` | a write under a moving folder gets `unavailable` after `lock_wait_secs` (`F3`) | lock wait bound |
| `tests/it/files_delete.rs`, `links.rs`, `anchors.rs` | links and ACL entries go explicitly with their nodes | the replaced cascades |

**Benchmark** (`crates/agent-fs-server/tests/bench/scale.rs`, `scale::folder_scale`, on the
`B1` production-like profile): per size (100k, 200k, 400k, 800k, and 1M after `F3`) record
the `delete-folder` response time, the time until `folder_deletes` is empty, the move time,
move RSS growth, WAL per operation, and side-write latency during each. Pass: 100k delete
answered under 200 ms and done in 10 s; move RSS growth flat across sizes; stat, list and
grep rows of the existing benchmark within 2% of the `B1` baseline.

## Rollout and compatibility

- **Wire.** Unchanged routes and response shapes. Additions: `ChangeEntry.subtree_nodes`,
  `Idempotency-Key` on `delete-folder`, `unavailable` for a move into a pending delete and
  (`F3`) for a lock wait that expires. OpenAPI and README change in the same PR.
- **Audit meaning changes**: folder deletes and folder moves write one row, not one per node.
  Anyone reading `changes` per node (a change feed later) must expand folder-level rows. The
  server spec's "`changes`: one row per affected node" sentence and its "Move"/"Delete" audit
  bullets are updated.
- **Migration** (one file, next free number) drops three foreign keys, adds `folder_deletes`,
  `nodes.created_seq` and two `changes` columns. None rewrites a table. It is not reversible
  in place: re-adding the foreign keys would require a full validation scan.
- **Order inside the items.** `F1` ships the migration and the foreign-key replacement first
  (one PR), then hiding and the cleanup. `F2` needs the `changes` columns from `F1`'s
  migration; if `F2` lands first, it carries that part of the migration instead.
- **Configuration.** New keys `jobs.folder_delete_workers`, `jobs.folder_delete_batch`,
  `limits.lock_wait_secs`, `limits.listing.tree_statement_timeout_secs`; client
  `tree_timeout`. `max_subtree_nodes` keeps its key; only the default changes.

## Open questions

1. **Per-node audit rows for folder operations.** This spec drops them. If the owner wants
   them for compliance, the cleanup can write `delete` rows per batch (set-based, from the
   `victims` CTE) and the move can `INSERT … SELECT` them in SQL without loading rows; the
   cost is the WAL and table growth of today. Recommended: drop them, as specified.
2. **`delete-folder` response status.** Kept as `200` because the namespace change is
   complete at the response. `202` would suggest that the delete might still fail, which it
   cannot. Recommended: keep `200`.
3. **A status endpoint for cleanups.** Not specified (metrics and logs only), since the
   namespace is already final. Recommended: add one only when an operator asks.
