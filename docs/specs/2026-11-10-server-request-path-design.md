# Server request path: fewer statements, `delete-batch`, `write-batch` locks and binary items: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `S1`, `S2`, `S3` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `B1` (all three). `MT3` depends on `S2` and `S3` and relies on the contract in
"Contract for the mount's group commit".

## Problem

Numbers are from `docs/benchmarks/2026-11-09-baseline-report.md` (t4g, 2 vCPU, Postgres 16 with
default settings, database round trip p50 0.38 ms).

### S1: single-file requests are bound by round trips

A single-file `DELETE` takes about 7 ms, and 1,000 of them take 6.89 s one after another and
4.15 s with 16 in parallel (report section 4). The report counts "about 15 statements one after
another at about 0.4 ms each". Read from the code, a `DELETE` (`store/files.rs` `delete_file`,
through `store/locking.rs` `with_locked_retry` and `LockPath::resolve_and_lock`) sends these,
each waiting for the one before:

| # | Statement | Where |
|---|---|---|
| 0 | the pool's liveness ping on an idle connection (`test_before_acquire`, on by default) | sqlx `pool/inner.rs` `check_idle_conn` |
| 1 | `BEGIN` | `db.rs` `Db::tenant_tx` |
| 2 | `SELECT set_config('agent_fs.tenant', …)` | `db.rs` `scope_to_tenant` |
| 3 | the chain rows of the path | `resolver.rs` `resolve` |
| 4 | the advisory locks | `advisory_locks.rs` `lock_paths` |
| 5 | the chain rows again, under the locks | `resolver.rs` `resolve` |
| 6 | the caller's ACL entries on the carrier | `access.rs` `carrier_perm` |
| 7 | `SELECT version … FOR UPDATE` | `node.rs` `locked_version` |
| 8 | the links that target the file | `files.rs` `delete_file_locked` |
| 9 | `DELETE FROM nodes` | `node.rs` `delete_node` |
| 10 | `INSERT INTO changes` | `audit.rs` `record_changes` |
| 11 | `SELECT now() - make_interval(…)` (with an `Idempotency-Key`) | `jobs.rs` `database_cutoff` |
| 12 | `INSERT INTO idempotency_keys` (with an `Idempotency-Key`) | `idempotency.rs` `remember` |
| 13 | `COMMIT` | `locking.rs` `with_locked_retry` |

That is 12 statements without a key and 14 with one (the mount always sends one), which matches
the report's "about 15". `PUT` (`store/write.rs` `commit_write`, `write_locked`) has the same
skeleton plus `readable_carrier_ids` and `nodes_below` for a new path, `fetch_node` after the
upsert, and `claim_blob` for blob content. `stat` (`store/stat.rs`) and an inline read
(`api/files.rs` `read_file`) open a read transaction with three statements (`BEGIN`,
`SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY`, `set_config`) before they
resolve, check the ACL and read the content in separate statements.

**List first page.** The first page of a 22k-child folder takes 7.77 ms p50 against the 5 ms
target (report section 1). The benchmark (`tests/bench.rs`, `list_request`) lists
`/kb/companies` with `limit=100` as the root caller, who bypasses the ACL; every child is an
implicit folder (`c{n}/doc{i}.md`). `store/listing.rs` `list_page` sends:

| # | Statement |
|---|---|
| 0 | the pool's ping |
| 1–3 | `BEGIN`, `SET TRANSACTION …`, `set_config` (`Db::tenant_read_tx`) |
| 4 | `resolve` of `/kb/companies` |
| 5 | `has_descendants`: `/kb/companies` has no row, so `Access::folder_visibility` asks whether anything is below it (`has_readable_descendant` for a caller with an ACL, after a 6th statement, `readable_carrier_ids`) |
| 6 | `LIST_CHILDREN_SQL`, sent with `.persistent(false)`, which costs a parse and a plan on every call |
| 7 | `fetch_nodes_at` for the 101 child paths (all absent here: the children are implicit) |
| 8 | `COMMIT` |

Nine round trips are about 3.4 ms at 0.38 ms before any work. The walk itself is a recursive CTE
with one index probe per step, and it takes **twice as many steps as it needs**:
`list_children` sets the step budget `$6` to `2 * limit + 2` = 202, the walk's counter `n`
counts every step, and the outer `DISTINCT ON … ORDER BY` reads the whole walk before
`LIMIT $8` applies. The doubled budget exists because an anchor row (`kind = 'dir'`) at
`/p/notes` and the rows below it (`/p/notes/…`) give the same child twice; a file, a link or
an implicit folder can only appear once (an implicit-folder step jumps to `next_lo =
prefix || child || '0'`, past its whole subtree). For a folder of implicit children, the walk
probes 202 rows to return 101.

This brief does not allow running Postgres, so this spec has no `EXPLAIN ANALYZE` output. The
plan's first step captures `EXPLAIN (ANALYZE, BUFFERS, SUMMARY)` of `LIST_CHILDREN_SQL` and
`fetch_nodes_at` on the benchmark data (planning time, steps, buffers) before and after; the
design below follows from the code and the round-trip arithmetic.

### S2: deleting many files has no batch

There is no batch delete. The mount sends one `DELETE` per file (10,166 for `rm -rf
node_modules`, 120.8 s, report section 6). `delete-folder` of the same 1,000 files takes
0.46 s and a 1,000-file `write-batch` 0.25 s (section 4). A batch delete still pays the three
per-row foreign-key triggers, about 0.5 ms per row (section 3), so about 0.5 s per 1,000
files.

### S3: `write-batch` locks and content

- **Locks.** `store/batch/write.rs` `LockBatch::resolve_and_lock` passes every physical path as
  exclusive and every ancestor as shared to `lock_paths`, which already keeps one entry per
  distinct path (`BTreeMap`) in sorted order and takes them in one statement. The 5,003 locks
  of the deep benchmark batch (`deep_batch_path`: `/deep/r{round}/p{i}/q/r/s/doc.md`) are
  therefore already one per distinct path: 1,000 files, 4,000 private folders
  (`p{i}`, `p{i}/q`, `p{i}/q/r`, `p{i}/q/r/s`) and `/`, `/deep`, `/deep/r{round}`.
  Deduplication cannot reduce them. Postgres holds advisory locks in the shared lock table
  (`max_locks_per_transaction` x `max_connections` = 64 x 100 = 6,400 entries by default), so two
  deep batches at once can fail with "out of shared memory" (report section 1).
- **Time.** A 1,000-item batch takes 420 ms p50 against the 300 ms target (445 ms deep). The
  batch sends, in order: `BEGIN`, `set_config`, `resolve_batch` (one query over ~1,050 chain
  paths), `lock_paths`, `resolve_batch` again, `readable_carrier_ids`, `nodes_below` (one
  lateral probe per new path), `locked_versions`, `key_holders` (when keys are set),
  `SAVEPOINT`, the `UPDATE` and the `INSERT`, `RELEASE`, `fetch_nodes` (the 1,000 rows read back
  with their link join), `record_changes`, `record_snapshots`, `COMMIT`.
- **Content.** Items are JSON strings: UTF-8 text without NUL, each within the tenant's inline
  limit (256 KB by default), at most 1,000 items and 50 MB (`validate_item`, `BatchLimits`).
  The whole body is buffered (`DefaultBodyLimit`, `api/buffered.rs`). Binary files and text
  over 256 KB need one `PUT` each, so a group commit of a `node_modules` tree (images, `.wasm`,
  bundles over 256 KB) cannot use the batch.
- **No idempotency.** `write-batch` takes no `Idempotency-Key`; the client sends it again only
  when the server says it did not start (`agent-fs-client` `Client::write_batch`). A batch
  whose response was lost cannot be retried safely, which a group commit needs.

## Goals

Targets from the roadmap, measured with the `B1` harness:

| Measure | Today | Target | Item |
|---|---|---|---|
| One `DELETE`, statements | about 15 (14 with a key, read from the code) | 6 or fewer | `S1` |
| List first page (22k children), p50 | 7.77 ms | 5 ms | `S1` |
| 1,000 deletes in one request | no API (4.15 s with 16 in parallel) | 0.5 s | `S2` |
| `write-batch` 1,000 items, p50 | 420 ms | 300 ms | `S3` |

And:

- `PUT`, `stat` and inline read follow the same pattern: 6 statements or fewer for a `PUT` of
  a new or existing inline file with a key, 4 or fewer for `stat` and an inline read, on the
  common path (each one fewer once the pool's ping is off).
- One batch holds at most `batch_max_advisory_locks` advisory locks (default 1,500), whatever
  the depth of its paths.
- `write-batch` takes binary and large items, streamed to S3 with bounded memory; the JSON form
  keeps working unchanged.
- No weakening of ACLs, row-level security, advisory locking, `If-Match` or the audit log: the
  same checks run in the same order, the same audit rows are written, every existing test
  passes unchanged.

## Non-goals

- Removing the per-row foreign-key triggers (`F1` decides that for folder deletes).
- Recursive deletes in `delete-batch`: folders stay with `delete-folder` (`F1`).
- Links in `delete-batch`: `DELETE /v1/files` refuses a link today and `delete-batch` does the
  same. `MT4` decides whether batches create or remove symlinks.
- A CLI command for `write-batch` (none exists today).
- Changing the lock key function, the isolation levels or the schema. No migration.
- Pipelining statements on the wire (sqlx does not), prepared transactions, or stored
  procedures.

## Design

### Shared building blocks

These serve all three items.

**1. One round trip to open a tenant transaction.** `Db::tenant_tx` and `Db::tenant_read_tx`
use sqlx 0.9 `Pool::begin_with`, which sends its statement as one simple query and checks that a
transaction started (`sqlx-postgres` `transaction.rs` `begin`). The statement is
`BEGIN; SELECT set_config('agent_fs.tenant', '<tenant>', true)`, or
`BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; SELECT set_config(…)` for reads.
`<tenant>` is the hyphenated text of `TenantId`, a `Uuid` newtype: only hex digits and dashes,
never caller text. It is formatted in one function next to `scope_to_tenant` with a doc comment
stating that rule, and wrapped in `AssertSqlSafe`. Row-level security is unchanged: the
setting is transaction-local, as today. Saves 1 round trip per write and 2 per read.

**2. Lock first, resolve once.** Today `LockPath` resolves, locks the physical path, and
resolves again to see whether the physical path moved meanwhile. When no link lies on the way,
the physical path is the requested path. The new fast path locks the **requested** path
(exclusive) and its ancestors (shared) in one `lock_paths` call, then resolves once under the
locks. If the result's `physical` equals the requested path, the transaction goes on: this is
the same check the second resolve makes today, against an assumed first result. If a link
moved the physical path, the fast path **rolls back** and runs today's resolve, lock, resolve
loop in a fresh transaction. It must not add locks for the physical path in the same
transaction: a second `lock_paths` call would break the single sorted order that keeps writers
free of deadlocks (`advisory_locks.rs`). The rolled-back attempt counts as one of the
`MAX_RESOLVE_ATTEMPTS`. Saves 1 statement on every write whose path crosses no link, and for a
batch, one ~1,050-path chain query. `LockTarget` gets the fast path as a provided step;
`LockPath`, `LockBatch` and the new `LockDeleteBatch` use it. `LockMove` and `LockLink` keep
their current loop (two paths, rare).

**3. One statement reads what a write checks.** The resolve under the locks is extended into a
single read, `RESOLVE_FOR_WRITE_SQL` in `store/resolver.rs`, that returns per chain row:

- the `NODE_COLUMNS` row, as `fetch_nodes_at` returns it today;
- for a caller who does not bypass the ACL, the caller's `bool_or(can_read)`,
  `bool_or(can_write)` on that row's carrier (one `LEFT JOIN LATERAL` on `acl_entries` with the
  existing `principal_match` predicate; `carrier_perm` keeps the same SQL for the other
  callers). Every carrier the resolver can choose is a chain row's carrier, so the chosen one
  is among them;
- for the final path, its `version` locked with `FOR UPDATE` (a `locked` CTE over
  `nodes WHERE tenant_id = $1 AND path = $final AND kind = 'file' FOR UPDATE`; only the target
  row is locked, never the ancestor rows, which every writer in the folder shares);
- for a free final path, whether any row lies below it (`EXISTS … path > $lo AND path < $hi`,
  bounds computed in Rust and bound, as the RLS index rule requires);
- when an external key is given, the path of the node that holds it.

`Access` gets `prime(perms)`, which fills `PermCache` from these columns, so `check`,
`check_existing_file` and `check_file_write` run with no query on the common path. Their error
paths are unchanged: `folder_visibility`, `has_readable_descendant`, `nodes_below` with the
readable preference and `obstruction_answer` still run their own queries when a check fails,
so concealment answers exactly as today. The scope cap (`caller.scopes`) is still applied in
Rust. The `EXISTS` below a free path replaces `readable_carrier_ids` plus `nodes_below` on the
happy path; only when it is true do those two run, to choose the error and its concealment.
Saves 2–4 statements per write.

**4. One statement writes what a write records.** The row change, the audit rows, the
snapshot and the idempotency record go into one statement with data-modifying CTEs, which
Postgres runs on one snapshot and in the order the values depend on:

- **Delete** (`DELETE_FILE_SQL`, `store/files.rs`): `gone AS (DELETE FROM nodes WHERE
  tenant_id = $1 AND id = $2 AND version = $3 RETURNING …)`, `links AS (SELECT id, path,
  acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2)` (read on the statement's
  snapshot, so it sees the links the cascade then removes), `audit AS (INSERT INTO changes …
  SELECT … ORDER BY position RETURNING …)` with the `delete` row first and one `unlink` per link,
  exactly the rows `delete_file_locked` writes today, and, when the request has a key,
  `keyed AS (INSERT INTO idempotency_keys … ON CONFLICT … DO UPDATE … WHERE
  idempotency_keys.created_at <= now() - make_interval(secs => $n) RETURNING 1)`. The main
  `SELECT` returns the counts of `gone` and `keyed`. `gone = 0` is an internal error (the row
  is locked); `keyed = 0` is today's "idempotency key already used" `version_conflict`, which
  rolls the delete back and lets `or_replay` answer. The `version = $3` guard repeats the
  `If-Match` check in SQL as a second line of defence; the Rust check (`Precondition::check`
  against the locked version) still runs first and still produces the error.
- **Write** (`store/write.rs`): the `INSERT` or `UPDATE` of `upsert_node` returns the columns
  `to_entry_after_change` needs (a file has no link target, so the `NODE_FROM` join is not
  needed), and the same statement inserts the `changes` row, the snapshot row when
  `keeps_snapshots`, and the idempotency row. The keyed body is the response's `EntryMeta`,
  built in SQL with `jsonb_build_object` from the written row; a unit test compares it with
  `to_entry_after_change` so the two cannot drift. `fetch_node` after the upsert goes away.
- **Idempotency cutoff.** `database_cutoff` is folded into `REMEMBER_SQL` as
  `now() - make_interval(secs => $8)`. The bound-value rule in its comment exists for
  `RECALL_SQL`, whose `created_at > $6` must use the index; the `ON CONFLICT … WHERE` of
  `REMEMBER_SQL` filters one conflicting row and needs no index. `RECALL_SQL` keeps its bound
  cutoff.

Variants of these statements (with or without a key, snapshot, blob) are separate constants,
not SQL built from flags at run time, so the `query_plans` test can check each one.

**5. The pool's ping.** `test_before_acquire` pings an idle connection on every acquire: one
round trip per request. The design sets `PgPoolOptions::test_before_acquire(false)` and relies
on `idle_timeout` and `max_lifetime` (sqlx defaults: 10 and 30 minutes) to retire connections.
A connection that died anyway fails its request with a 5xx `unavailable`, which every client
retries for reads and keyed writes. This is a real trade-off (see "Open questions"); the
statement targets are met with or without it.

### S1: statements per request

**Counts after the change** (fast path: no link on the way, no error):

| Request | Today | After | Statements after |
|---|---|---|---|
| `DELETE`, with key | 14 | 4 (5 with the ping) | open (`BEGIN; set_config`), lock, resolve-for-write, delete-and-record, `COMMIT` minus the ping |
| `DELETE`, no key | 12 | 4 (5) | same, without the idempotency CTE |
| `PUT` inline, new file, with key | 17 | 5 (6) | open, lock, resolve-for-write, write-and-record, `COMMIT` |
| `PUT` blob, existing file, with key | 15 | 6 (7) | as above plus `claim_blob` |
| `stat` of a file | 7 | 3 (4) | open (`BEGIN …; set_config`), resolve-with-perms, `COMMIT` |
| inline read | 8 | 3 (4) | open, resolve-with-perms-and-content, `ROLLBACK` |
| list first page (bench) | 9 | 4 (5) | open, resolve-with-perms, walk-with-rows, `COMMIT` |

"Today" counts include the ping. A new-file `PUT` counts 17 today because
`check_single_file_write` looks up `readable_carrier_ids` and `node_below`, and
`write_locked` then runs both again through `reject_implicit_folder`; after the change one
`EXISTS` column answers both on the happy path. The 6-statement target is met for `DELETE`
either way. A blob `PUT` with the ping kept is the one case at 7: `claim_blob` stays a
separate statement because the blob row must be locked before the node row references it
(`blob_rows.rs`); if the ping stays, the plan folds it into the write statement as its first
CTE.

For reads, `resolve` (`store/resolver.rs`) gets a read variant of statement 3 that returns
the chain rows with the caller's permission on each row's carrier, and for an inline read the
`content` of the final row only (`CASE WHEN n.path = $final THEN n.content END`, so ancestor
rows carry no content). `stat` of a link also needs the target's permission: the target's
carrier comes from the `NODE_FROM` join, and the lateral permission join covers it too. A
caller with an ACL who stats an implicit folder still needs `readable_carrier_ids` and
`has_readable_descendant`; the read variant returns the readable set as an aggregated column
(the same query as `readable_carrier_ids`) so that only the descendant probe remains. The
`query_plans` test guards that this subquery keeps using `acl_entries_principal`.

Errors keep their current statements: a check that fails runs the same functions as today
before it answers, so concealment and error codes do not change.

**List first page.** Four changes in `store/listing.rs`, each measured on its own in the plan:

1. **Open the read transaction in one round trip** (building block 1): saves 2.
2. **Count children, not steps.** The walk carries two counters: `steps` (every probe, capped
   at `2 * limit + 2` as today, which bounds a folder full of empty anchors) and `children`
   (steps whose `explicit_kind` is not `dir` and whose child is past the cursor). The walk
   stops when `children` reaches `limit + 1` or `steps` reaches its cap. A file, a link or an
   implicit folder can be produced only once, so `children` never counts a name twice; an
   anchor and the implicit step after it are the only duplicate, and the anchor step counts
   only towards `steps`. The `DISTINCT ON` and the outer `LIMIT` stay, so the result is the
   same set; `displaced_folder_candidates` already handles a walk that stops anywhere. For the
   benchmark folder the walk drops from 202 probes to 101.
3. **Return the child rows from the walk.** The final `SELECT` of `LIST_CHILDREN_SQL` joins
   each child to its row (`LEFT JOIN … nodes n ON n.tenant_id = $1 AND n.path = $5 || child`,
   with the link target join of `NODE_FROM`), so `visible_children` takes the rows from the walk
   and `fetch_nodes_at` goes away. Anchors the caller cannot read are found by this join as
   today (the join is not filtered by the readable set). For a caller who bypasses the ACL an
   implicit child has no row, and the join probe costs one index lookup per child, which the
   plan's `EXPLAIN` confirms is cheaper than the separate statement.
4. **Visibility from the walk.** For a folder with no row of its own, `folder_visibility`
   asks whether anything readable lies below it. The walk answers the same question: it is
   filtered by the same readable set, so a non-empty first page proves visibility. `list_page`
   runs the walk first, and runs `folder_visibility` only when the walk is empty (to choose
   between an empty folder and `not_found`) or when the folder has its own row (its permission
   decides `can_write`). The token-path and link checks of `check_route` still run first. Saves
   1–2 statements.

`persistent(false)` stays unless the plan's measurement shows its planning cost matters. If it
does, the alternative is a cached statement with `SET LOCAL plan_cache_mode =
force_custom_plan` added to the list transaction's opening statement: the comment in
`list_children` (a generic plan after five runs made the first page about four times slower)
is about the plan, not about preparing, and this keeps a custom plan while saving the parse.

Expected effect, for the plan to confirm: from 9 to 4 round trips (about 1.9 ms less at
0.38 ms), half the walk's probes, and no separate 101-path row fetch. If the target is still missed, the PR reports the
`EXPLAIN` breakdown and the owner decides (see "Open questions").

### S2: `POST /v1/delete-batch`

**Route.** `POST /v1/delete-batch` (`agent_fs_proto::wire::routes::DELETE_BATCH`), scope
`fs:write` (`Mutation` extractor), optional `Idempotency-Key` and `X-Agent-Fs-Context`
headers. Handler `api/batch.rs` `delete_batch_handler`, store `store/batch/delete.rs`
`delete_batch`.

**Request** (`agent_fs_proto::api`, `deny_unknown_fields`):

```json
{
  "items": [
    {"path": "/p/node_modules/a/index.js"},
    {"path": "/p/node_modules/a/package.json", "if_match": "\"<node>:<version>\""},
    {"path": "/p/old.md", "if_version": 3}
  ],
  "missing_ok": true
}
```

- `items`: 1 to `delete_batch_max_items` (new `BatchLimits` key, default 1,000, like
  `write_batch_max_items`). Each item: `path`; at most one of `if_match` (an `ETag`, compared
  as `Precondition::IfMatch`: node id and version) and `if_version` (as in `write-batch`).
  Both at once is `invalid_request` for that item.
- `missing_ok` (default `false`): an item whose path holds no file the caller can see is
  reported `absent` instead of failing the batch. It never applies to an item with a
  precondition: a missing file with `if_match` or `if_version` is `version_conflict`, as
  `Precondition::check(None)` answers today.
- Body limit: `delete_batch_max_items × (MAX_PATH_BYTES + room for an ETag)` plus
  `JSON_BODY_OVERHEAD_BYTES`, computed like `read_batch_body_limit` in `api/mod.rs`. No
  buffered-body slot (the body is at most a few MB, as for `read-batch`).

**Response** `200`:

```json
{"items": [{"path": "/p/node_modules/a/index.js", "outcome": "deleted"},
           {"path": "/p/node_modules/a/package.json", "outcome": "deleted"},
           {"path": "/p/old.md", "outcome": "absent"}]}
```

One result per item, in request order, at the requested path. `outcome` is `deleted` or
`absent`.

**All or nothing, one transaction.** If any item fails, nothing is deleted and the error body
carries `item_index`, as `write-batch` does (`AppError::with_item_index`). Reasons:

- It is the rule `write-batch` already has, so the two batches behave alike and the mount has
  one error model.
- The audit log then shows a batch either completely or not at all; per-item results inside
  one transaction would need a savepoint per item (more round trips, which is the cost being
  removed), and per-item transactions would cost one commit each.
- The expected failures are rare for a group commit (another writer changed a file in the
  meantime). `missing_ok` turns the common harmless case, a file already gone, into a result
  instead of an error.

**Validation before the database** (`validate_delete_items`, like `validate_items` in
`store/batch/write.rs`): not empty, within the item limit, no root, no duplicate requested
path, at most one precondition per item, and `check_requested_path` on every item in the
handler. Nesting needs no check: a file cannot have nodes under it, so of two nested items at
most one can be a file.

**Locks.** `LockDeleteBatch` locks every physical path exclusively and every ancestor shared,
in one `lock_paths` call, through the lock-first fast path (building block 2) with
`FollowFinal::No` for the final segment (a delete acts on the link itself, as `KeyedOperation::
follow_final` says). The batch lock set goes through the same escalation as `write-batch`
(S3), so a deep batch stays within `batch_max_advisory_locks`. One sorted pass for the whole
batch is what makes two overlapping batches, or a batch and a single write, free of deadlocks;
the existing order is unchanged.

**Per item, under the locks** (all from one `RESOLVE_FOR_WRITE` batch statement: the chains of
all items, the permissions of their carriers, and `SELECT id, version … FOR UPDATE` of every
file row, as `locked_versions` does for `write-batch`):

| Item state | Result |
|---|---|
| A file the caller can write | deleted |
| A file the caller can read but not write | `forbidden`, batch fails |
| A link | `invalid_request` "path is a link; use DELETE /v1/links", batch fails (as `delete_file`) |
| A folder the caller can see (anchor or implicit) | `is_a_directory`, batch fails |
| Nothing the caller can see (absent, or a hidden file or folder) | `absent` with `missing_ok`, else `not_found` |
| Precondition does not match, or no file with a precondition | `version_conflict`, batch fails |
| Two items that reach the same file through links | `invalid_request` "two items resolve to the same file" (`reject_shared_physical`) |

A hidden file is `absent`, never deleted, and answers exactly as a missing one: `missing_ok`
reveals nothing `not_found` does not. Every check is the single-file check
(`Access::check_existing_file` with `Need::Write`), with the permission cache primed once per
distinct carrier.

**The write statement.** One `DELETE_BATCH_SQL`: `gone AS (DELETE FROM nodes WHERE tenant_id =
$1 AND id = ANY($2) RETURNING id)`, `links AS (SELECT … WHERE target_id = ANY($2))`, the audit
insert, and the idempotency insert when keyed. Audit rows are the same as for single deletes:
one `delete` per file and one `unlink` per link removed by the cascade, ordered item by item in
request order (each file's `delete`, then its `unlink`s), all under the request's one
`operation_id`, actor and context. Blob rows are left to the unreferenced-blob sweep, as after
a single delete.

**Statements.** Open, lock, resolve-for-write (one statement for all items), delete-and-record,
`COMMIT`: 5 (6 with the ping), whatever the item count. A batch whose items cross links takes
the slow path: rollback, then today's resolve, lock, resolve.

**Cost.** The `DELETE` of 1,000 rows runs three per-row foreign-key triggers (report section
3: `nodes.target_id`, `nodes.acl_node_id`, `acl_entries.acl_node_id`), about 0.5 ms per row,
so about 0.5 s per 1,000 files. That is the floor: `delete-folder` of 1,000 files measured
0.46 s. The target of 0.5 s leaves little room for the rest, which is why the batch has a
fixed statement count and no per-item round trip. `F1` removes the trigger cost for folder
deletes; this item does not.

**Idempotency.** `KeyedOperation::DeleteBatch(&[FsPath])`, operation name `delete-batch`,
paths = the requested paths in order (the `paths TEXT[]` column already holds a list), body =
the response JSON, stored status `200`. A retry whose first attempt committed fails on the key
(`keyed = 0`, or a `not_found` without `missing_ok`) and `or_replay` answers with the recorded
response. `idempotency.rs` `still_writable` checks every path of a keyed operation; for a
batch it resolves all paths in one `resolve_each` query instead of one `resolve` per path.
No schema change: `operation` is `TEXT` without a check constraint.

**Errors** (in addition to the per-item table): `too_large` for more items than the limit or
an oversize body; `invalid_request` for an empty list or a duplicate path (with `item_index`);
`unavailable` when the paths kept changing (`MAX_RESOLVE_ATTEMPTS`).

**Client** (`agent-fs-client` `endpoints/batch.rs`): `Client::delete_batch(&DeleteBatchRequest,
idempotency_key: Option<Uuid>) -> Result<DeleteBatchResponse>`, retried on transient failures
when keyed (`Retry::when_keyed`), sent once otherwise, as `delete_with` is.

**CLI** (`agent-fs-cli` `commands/files.rs`): `rm` takes one or more paths and a `-f` flag.
Without `-r`, more than one path or `-f` sends `delete-batch` in chunks of 1,000 with a new
idempotency key per chunk; `-f` sets `missing_ok`. One path without `-f` keeps the single
`DELETE` and its current output. Text output: `deleted N file(s)` (`absent` items counted
separately when `-f`); JSON output: the responses' items concatenated. With `-r`, each path is
a `delete-folder` as today. A failed chunk stops the command with the server's error and the
item's path; earlier chunks stay deleted (the command prints how many).

**OpenAPI.** `#[utoipa::path(post, path = "/v1/delete-batch", …)]` with the request and
response schemas, tag `batch`; the `server/openapi` test binary's `EXPECTED_PATHS` grows to 22
and `EXPECTED_OPERATIONS` to 31.

### S3: `write-batch` locks, time, and binary items

#### Bounded advisory locks: lock escalation

Deduplication is already in place, so the bound comes from **escalation**: when a batch's lock
set would exceed `batch_max_advisory_locks` (new `BatchLimits` key, default 1,500), the batch
replaces the locks below some folders with one exclusive lock on each of those folders.

Why it is correct: every lock taker goes through `lock_paths` and takes a shared lock on every
ancestor of each path it locks (`LockPath`, `LockMove`, `LockLink`, `LockBatch`: writes,
deletes, moves, folder deletes, ACL and anchor changes, links). An exclusive lock on folder `A`
therefore conflicts with every operation on `A` or anywhere below it, which is everything the
replaced locks below `A` conflicted with, and more. It also keeps `A`'s ancestors shared, as
before. Reads take no advisory locks and are not affected.

The rule, in `advisory_locks.rs` `batch_lock_set(physical: &[FsPath], max_locks) ->
(exclusive, shared)`, used by `LockBatch` and `LockDeleteBatch`:

1. Build today's set: each physical path exclusive, its ancestors shared. If it has at most
   `max_locks` distinct paths, use it.
2. Otherwise find the **deepest** depth `D` at which the escalated set fits: every path deeper
   than `D` is replaced by its ancestor at depth `D` (exclusive), with that ancestor's own
   ancestors shared; paths at depth `D` or less keep their own locks. Depth 0 is `/` alone, so
   a fitting `D` always exists.
3. The resulting set goes to `lock_paths` as one sorted statement, as today. The global lock
   order is unchanged, so escalation adds no deadlock.

The deepest fitting depth blocks as little as possible. For the deep benchmark batch, `D = 3`
gives an exclusive lock on each `/deep/r{round}/p{i}` (1,000) plus `/`, `/deep`,
`/deep/r{round}` shared: 1,003 locks instead of 5,003, and since each `p{i}` holds only its
own item, nothing else is blocked that was not blocked before. The shallow benchmark batch
(1,053 locks) is not escalated. The worst case, 1,000 items in 1,000 different top-level
folders, escalates to depth 1 (1,001 locks). Escalation to `/` happens only when even one lock
per top-level folder exceeds the limit, which the default item limit rules out.

The cost of escalation is contention: while the batch's transaction runs, other writers inside
an escalated folder wait. The uploads of a streamed batch (below) happen before the
transaction, so the wait is the transaction's length, not the upload's. The default leaves
room for four batches at once in the default 6,400-entry lock table; `B1` recommends
`max_locks_per_transaction = 256` for production.

#### Time: 420 ms to 300 ms

The changes, each with its statement saved, applied to `store/batch/write.rs`:

| Change | Saves |
|---|---|
| Lock first, resolve once (building block 2) | one `resolve_batch` (~1,050 index probes) |
| One read under the locks: chains, carrier permissions, `FOR UPDATE` versions, the "anything below" flag for new paths, and key holders, in one statement (building block 3) | `readable_carrier_ids`, `nodes_below` (unless something is below), `locked_versions`, `key_holders` |
| `UPDATE … RETURNING` and `INSERT … RETURNING` the entry columns | `fetch_nodes` (1,000 rows with the link join) |
| The audit and snapshot inserts as CTEs of the write statement, from the rows it returns | `record_changes`, `record_snapshots`, and sending the path arrays twice |
| One open statement (building block 1) | `set_config` |

The savepoint around the writes stays: it exists so that an `external_key` claimed by a
concurrent batch can be named (`write_nodes`). Per-row costs that stay: the `acl_node_id`
foreign-key check on each inserted row, the index entries of `nodes` and `changes`, and the
commit. The plan first records the per-statement times of a benchmark batch (sqlx logs each
statement's elapsed time at `sqlx::query`), so the PR shows where the 420 ms went and which
change bought what. If the changes above do not reach 300 ms, the PR states the remaining
breakdown and the owner decides (see "Open questions").

#### Preconditions for a group commit

`WriteBatchItem` gains `if_match: Option<ETag>` and `create_only: bool` (default `false`, the
`If-None-Match: *` of a `PUT`), mapped to `Precondition::IfMatch` and `Precondition::CreateOnly`.
At most one of `if_version`, `if_match`, `create_only` per item; more is `invalid_request` with
`item_index`. The mount saves with `If-Match` and creates with `If-None-Match: *` today, so its
batched saves keep the same conflict rules (`MT2`, `MT3`).

#### Idempotency

`write-batch` accepts `Idempotency-Key`: `KeyedOperation::WriteBatch(&[FsPath])`, operation
name `write-batch`, the requested paths in order, the response JSON as body (about 0.5 KB per
item; kept for `idempotency_retention`, 24 hours by default, then pruned), stored status
`200`. A retry after a lost success writes again, then fails on the key and replays the first
response, as a keyed `PUT` does. The client retries a keyed JSON batch on transient failures.

#### Binary and large items: `multipart/form-data`

The same route takes a second body form, chosen by `Content-Type`:

- `application/json`: today's `WriteBatchRequest`, unchanged (inline UTF-8 text items, 50 MB).
- `multipart/form-data`: a manifest part, then one content part per item.

```
POST /v1/write-batch
Content-Type: multipart/form-data; boundary=x

--x
Content-Disposition: form-data; name="manifest"
Content-Type: application/json

{"items": [{"path": "/p/logo.png", "create_only": true},
           {"path": "/p/dist/app.js", "if_match": "\"<node>:<version>\"", "size": 812345,
            "sha256": "<hex>"}]}
--x
Content-Disposition: form-data; name="0"

<bytes of /p/logo.png>
--x
Content-Disposition: form-data; name="1"

<bytes of /p/dist/app.js>
--x--
```

Why multipart: it is a standard, streamable framing; `curl -F` and every HTTP client library
can send it; axum parses it as a stream (`axum::extract::Multipart`, feature `multipart`,
backed by `multer`); utoipa can describe it in the OpenAPI document. NDJSON with base64 would
grow content by a third and could not stream within one JSON value. A tar stream could not
carry the per-item fields without a side channel and is not describable in OpenAPI.

**Manifest** (`WriteBatchManifest { items: Vec<WriteBatchManifestItem> }`,
`deny_unknown_fields`): each item has the fields of `WriteBatchItem` except `content`, plus
optional `size` (bytes; a mismatch with the part is `invalid_request`, a size over
`max_file_bytes` is `too_large` before any byte is read) and optional `sha256` (lowercase hex;
verified like `Content-Digest` on `PUT`). It must be the first part and at most
`write_batch_max_items × (MAX_PATH_BYTES + metadata_header_max_bytes)` plus
`JSON_BODY_OVERHEAD_BYTES`. All request-shape checks (`validate_items`, `check_requested_path`,
preconditions) run on the manifest before any content is read, so a malformed batch fails
before it uploads anything.

**Content parts.** Exactly one per item, in item order, each named with its item index in
decimal. A missing, extra, misnamed or out-of-order part is `invalid_request` with
`item_index`. The part's own `Content-Type` is ignored: `media_type` comes from the manifest,
or is guessed from the extension, as in the JSON form.

**Streaming and memory.** The handler reads parts one at a time and passes each part's byte
stream to `ingest::ingest`, the function `PUT` uses: content within the tenant's inline limit
that is UTF-8 without NUL is kept inline; anything else streams to S3 as a multipart upload,
hashed chunk by chunk, holding at most `part_bytes` in memory, under one upload slot at a time
(`large_upload_concurrency`). Memory per request is therefore bounded by the manifest, the
inline items (their total is capped by `write_batch_max_bytes`, 50 MB, as the JSON form is;
over it is `too_large`), and one S3 part buffer. The request holds a buffered-body slot
(`api/buffered.rs`) for its whole length, as the JSON form does, because of the inline items.

**Commit.** After the last part, the batch runs the same transaction as the JSON form, with
`Ingested` content per item instead of a `String`: blob items are claimed in one statement
(`claim_blobs`, the `claim_blob` upsert over `unnest`, **sorted by `sha256`** so that two
batches that share blobs lock the `blobs` rows in one order and cannot deadlock), then the
`UPDATE` and `INSERT` write `content` or `blob_sha256`, and snapshots record either. Uploads
happen before the transaction, as for `PUT` ("content is stored first, outside any
transaction"), so locks are held only for the transaction.

**Failure.** A refusal (4xx) rolls back and deletes the objects this request uploaded
(`delete_orphaned_upload`, as `put` in `api/files.rs` does), plus any upload that lost to an
existing blob with the same hash. After a 5xx the commit may have happened: the objects are
left to the sweeps, as for `PUT`. A body that breaks off mid-part aborts that part's multipart
upload (`ingest` does) and deletes the earlier ones.

**Limits** (new `BatchLimits` key): `write_batch_stream_max_bytes`, default 1 GiB, the whole
multipart body; each item is also within `max_file_bytes`. The route's `DefaultBodyLimit`
becomes the larger of `write_batch_max_bytes` and `write_batch_stream_max_bytes`; the JSON form
enforces its own 50 MB limit in the handler (`http_body_util::Limited` before parsing), so
its behaviour does not change. `body_idle_timeout_secs` applies to both forms.

**Client.** `Client::write_batch_streamed(manifest, parts, idempotency_key)`, where each part
is a `reqwest::Body` (`reqwest` feature `multipart`, `Part::stream_with_length` when the size
is known). A streamed body is sent once, by the client's existing rule; the caller (the mount)
rebuilds and resends it with the same key, which the idempotency record makes safe.
`Client::write_batch` gains the optional key and retries when keyed.

**OpenAPI.** The `write-batch` operation lists both request bodies:
`request_body(content((WriteBatchRequest = "application/json"), (WriteBatchForm =
"multipart/form-data")))`, where `WriteBatchForm` documents the manifest part and the numbered
binary parts.

### Contract for the mount's group commit (`MT3`)

`MT3` may rely on the following, for both batch routes:

1. **Atomic.** A `200` means every item was applied in one transaction; any error means none
   was. There is no partial success.
2. **Per item, in request order.** `write-batch` answers one `EntryMeta` per item, at the
   requested path, with `node_id`, `version`, `etag` (the ETag a later `If-Match` uses),
   `size_bytes` and `content_sha256`. `delete-batch` answers one `{path, outcome}` per item,
   `deleted` or `absent`.
3. **One failing item named.** An error names one failing item by `item_index` (index into the
   request's `items`), with that item's error code (`version_conflict`, `not_found`,
   `is_a_directory`, `forbidden`, …). It is not necessarily the lowest failing index: checks
   run in phases (resolution, access, structure, preconditions, keys). To make progress the
   mount removes that item, handles it alone (single request, its own error to the program),
   and resends the rest under a new key.
4. **Preconditions per item.** `if_match`, `if_version`, `create_only` on writes; `if_match`,
   `if_version` on deletes. A failed precondition is `version_conflict` for that item.
5. **Retries.** With an `Idempotency-Key`, a retry of a batch whose first attempt committed
   gets the first response, for 24 hours (`idempotency_retention`). The key names the
   operation and the exact list of paths: a resend with a changed item list needs a new key.
   A `503` with `x-agent-fs-not-started: true` did nothing and can be resent as is.
6. **Order between batches.** A batch's changes are ordered after every batch whose response
   arrived before it was sent. Two batches in flight at once are serialised by their locks in
   an order the server does not promise; the mount must not have two batches in flight that
   name the same path.
7. **Order inside a batch.** Audit rows are written in item order (ascending `changes.id`), all
   under one `operation_id`. A batch cannot name the same path twice, nor two paths that reach
   the same file through links.
8. **Limits.** At most 1,000 items per batch (both defaults; configurable on the server), 50 MB
   of inline content, 1 GiB per multipart body. A `413` `too_large` on the request as a whole
   (no `item_index`) means the batch is too big: the mount halves it and retries.
9. **Blob items.** In multipart form any content is accepted, binary or text, of any size up to
   `max_file_bytes`; the server decides inline or blob storage as for `PUT`. The JSON form
   still takes only inline text.
10. **Folders.** `delete-batch` deletes files only; a folder item fails the batch with
    `is_a_directory`. Implicit folders vanish with their last file, so `rm -rf` of a tree of
    files and implicit folders needs no folder request; anchors and links need their own
    routes.

### Concurrency and locking summary

- Every write still holds an exclusive advisory lock on its physical path and shared locks on
  its ancestors (or an escalated exclusive lock on a folder above them) before it reads what it
  checks; the read under the locks is the one the checks use.
- All locks of a transaction are taken in one `lock_paths` statement in path order. The fast
  path's rollback on a link keeps that rule.
- Row locks: only the target file rows (`FOR UPDATE`) and `blobs` rows (sorted by hash).
- Isolation levels are unchanged: `READ COMMITTED` for writes (each statement after the locks
  sees what committed before), `REPEATABLE READ, READ ONLY` for reads.

### ACL, RLS and audit effects

- RLS: unchanged; every statement still runs inside a tenant-scoped transaction, and every
  query still filters `tenant_id = $1` for the partition and index rules.
- ACL: the same permission questions are asked; only their answers arrive in one statement.
  The `query_plans` test checks the new statements as the RLS role.
- Audit: the same rows, in the same order, with the same `operation_id`, actor and context.
  `delete-batch` adds `delete` and `unlink` rows exactly as the single delete; `write-batch`
  multipart items record `create` or `write` with their content hash and size.

## Testing

All server tests are modules of `crates/agent-fs-server/tests/it` (no new test binary).

| Where | What it proves |
|---|---|
| `tests/it/files_delete.rs` | A `DELETE` with a key sends at most 6 statements, counted from the `sqlx::query` events captured with `log_capture`; the test pins the exact count so a regression shows. Same for `PUT` new and existing (`files_write.rs`), `stat` and inline read (`files_read.rs`, `browse.rs`), list (`browse.rs`). |
| `tests/it/links.rs` | A delete and a write through a link on the way still land on the physical path (slow path after the fast path's rollback); the statement count there is allowed to be higher. |
| `tests/it/concurrency.rs`, `locks.rs` | A folder move waiting on a fast-path delete inside it, and the reverse, both finish with a consistent result; a link created on the way while a delete waits for its lock sends the delete down the slow path. Two `delete-batch` and two `write-batch` requests with overlapping paths in opposite orders both finish (no deadlock). |
| `tests/it/locks.rs` | A deep 1,000-item batch holds at most `batch_max_advisory_locks` advisory locks (peak from `pg_locks` on another connection, as `bench.rs` measures); while it runs, a write inside an escalated folder waits and a write outside it does not; a batch under the limit is not escalated. Unit tests of `batch_lock_set` in `advisory_locks.rs`: chosen depth, fit, sort order, deep and shallow cases. |
| `tests/it/batch.rs` (`delete_batch` tests) | Deletes many files in one transaction; `absent` with `missing_ok`; hidden files are `absent` and survive; folder, link, precondition and duplicate errors carry `item_index` and delete nothing; audit rows (`delete`, `unlink`) per item in order under one `operation_id`; links to a deleted file are removed and audited. |
| `tests/it/idempotency.rs` | A keyed `delete-batch` and a keyed `write-batch` replay their first response after a lost success; a different path list with the same key is refused; replay needs write access to every path. |
| `tests/it/batch.rs` (multipart) | A binary item, a 1 MB text item and a small text item in one batch: blob, blob, inline; manifest errors fail before any upload; part count, order and name errors; `size` and `sha256` mismatches; a refused batch leaves no object in S3 (`blobs.rs` helpers); the JSON form's 50 MB limit is unchanged while a multipart batch above it succeeds. `if_match` and `create_only` items in both forms. |
| `tests/it/access.rs`, `concealment.rs`, `isolation.rs`, `scopes.rs` | Unchanged tests pass; added: `delete-batch` and multipart `write-batch` refuse other tenants' paths, paths outside the token's `paths`, and hidden carriers, with the same answers as the single routes. |
| `tests/query_plans.rs` | Every new or changed SQL constant (`RESOLVE_FOR_WRITE_SQL` and its read variant, `DELETE_FILE_SQL`, `DELETE_BATCH_SQL`, the write statements, the changed `LIST_CHILDREN_SQL`) uses the guarded indexes as the RLS role, with custom and generic plans. |
| `tests/openapi.rs` | `/v1/delete-batch` is listed; `write-batch` has both request content types. |
| `agent-fs-client` `tests/it` | `delete_batch` and `write_batch_streamed` against the server; keyed retries. |
| `agent-fs-cli` tests | `rm a b c`, `rm -f`, chunking above 1,000 paths, text and JSON output. |
| `crates/agent-fs-server/src/store/listing.rs` unit tests | The two-counter walk lists the same names as today for folders mixing anchors, implicit folders, files and names with bytes below `/`, on every page. |

**Benchmarks** (`cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture`,
with the `B1` profiles):

- `server_side_targets`: list first page p50 < 5 ms; `write-batch` 1,000 items p50 < 300 ms;
  the deep batch's advisory locks row shows at most 1,500 (1,003 expected); a new row prints the
  statements of one `DELETE`.
- `scale::delete_many`: a new row "`delete-batch` of 1,000 files", target 0.5 s, next to the
  existing rows.
- A new row: multipart `write-batch` of 1,000 × 4 KB binary items, and of 10 × 10 MB items,
  with the server's peak RSS during the request (bounded by the inline cap, not by the body).

## Rollout and compatibility

- No migration. Lock keys are unchanged (`lock_key`), so servers of the old and new version
  running side by side still exclude each other; an escalated lock is only stronger.
- `write-batch` JSON requests and responses are unchanged; the new item fields are optional.
- `delete-batch` and the multipart form are new; old clients do not see them.
- `Cargo.toml`: axum feature `multipart`; reqwest feature `multipart` in `agent-fs-client`.
- New config keys under `[limits]` (`BatchLimits`), each validated positive like the others:
  `delete_batch_max_items = 1000`, `batch_max_advisory_locks = 1500`,
  `write_batch_stream_max_bytes = 1073741824`.
- Docs: the server spec's endpoint table, "Writes" and "Limits" sections, the README's API and
  configuration sections, and `docs/benchmarks` with the before and after numbers.
- Suggested order: `S1` first (it builds the shared blocks 1–4), then `S3` locks and time, then
  `S2`, then `S3` multipart. The roadmap allows one PR for the three items or one per item;
  `S2` and `S3` both reuse the blocks, so starting them before `S1` lands means building the
  blocks there.

## Open questions

1. **Turn off the pool's ping (`test_before_acquire`)?** It saves one round trip on every
   request, and a dead connection then fails one request with a 503 that clients retry.
   Recommended: yes, with `idle_timeout` kept below the shortest idle cutoff of any proxy
   between the server and Postgres (documented in the README's production setup).
2. **`batch_max_advisory_locks` default.** 1,500 keeps four concurrent worst-case batches within
   the default lock table. Recommended: 1,500, and document that raising
   `max_locks_per_transaction` (to 256, as `B1` recommends) allows raising it.
3. **If the list page or `write-batch` still misses its target** after these changes on the
   t4g: recommended, accept the measured number on the production-like profile of `B1` if it
   meets the target there, and otherwise record the per-statement breakdown and decide on the
   next change (for example a covering index for the child join) in a follow-up.
4. **`delete-batch` and links (symlinks).** `MT4` adds symlinks to the mount, and `rm -rf` of a
   `node_modules` with `.bin` links would then need batched link deletes. Recommended: `MT4`
   decides; if it needs them, `delete-batch` items gain `kind: "link"` with the same
   permission rule as `DELETE /v1/links`.
