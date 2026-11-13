# File history and storage Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Per-file and per-folder history in folders whose policy turns it on (versions,
point-in-time reads, restores, purge), on a storage model where an S3 object is deleted only
through a delete queue, once no file and no version references its key.

**Architecture:** `nodes` holds the live content (`object_key` replaces `blob_sha256`). In a
versioned folder each change adds a `versions` row that holds its own content: a copy of the
inline bytes, or the same S3 key as the live file (keys are shared, never copied). A key is
queued for deletion only when its last reference goes (`object_queue::release_keys`, under a
per-key lock). An implicit folder whose parent is versioned now gets `folder_versions` rows, so
a point-in-time view reads only direct children. Pending uploads and the delete queue replace
`blobs` and both sweeps. History is read by path and moment (`?at=`).

**Tech Stack:** Rust (axum, sqlx, object_store), Postgres 17 with row-level security, S3
(RustFS in tests), clap, `similar` (new, CLI only), `rand` (already a server dependency).

**Spec:** `docs/specs/2026-11-13-file-history.md` (issue #49). Read it before any task; "spec N"
below means its design section N. Scope: `docs/product/initiatives/4-file-history.md`
(git-ignored, in the main checkout).

## Global Constraints

- Run every command from the worktree root `/home/ubuntu/projects/agent-fs/.worktrees/file-history`.
- **Box: 2 vCPU, 7 GB, arm64.** One `cargo` build or test run at a time across you and all your
  subagents; reviewers only read. Never wait with a `pgrep -f` loop; use background runs and
  their completion notice. Every long run has a hard timeout: `timeout 2400` on a whole `it`
  binary, `timeout 3600` on `cargo test --workspace`, as written in the steps.
- Clean break, no compat code: no aliases, fallbacks, old-field readers or data migration.
- Schema changes go in one new migration `migrations/0008_file_history.sql`; never edit 0001–0007.
- **Unversioned folders must not get slower.** An unversioned save of an inline file runs no
  statement it does not run on the speed-fast code. The write path reads `object_key` and
  `history_change_id` in the `FOR UPDATE` it already runs. Proven by the pinned statement-count
  tests of Task 2 (kept green by every later task) and by Task 16's per-route request counts.
- Every removal of a key reference goes through `object_queue::release_keys` (spec 3, "Shared
  keys"); no other code queues a key that a node or a version referenced. `object_queue::queue_delete`
  stays only as the low-level insert for pending uploads and the worker. Every add of a key
  reference (a new version copying the node's key, a baseline, a merge, a restore) takes
  `object_queue::lock_keys` first and re-checks, in the statement that adds it, that a
  referencing row still exists and the key is not queued (else `unavailable`; a restore whose
  source went: `not_found`). Inline writes take no key lock.
- Database clock everywhere (`now()`), never the server's clock, for merge, expiry, grace, leases.
- Constants (spec 3): `UPLOAD_HEARTBEAT` 60 s, `UPLOAD_STALE_AFTER` 15 min, `DELETE_CLAIM_LEASE`
  5 min, `OBJECT_DELETE_GRACE` 1 h; the grace is `max(OBJECT_DELETE_GRACE, limits.upload.presign_ttl)`.
  Delete backoff doubles from 1 min, capped at 1 h. Worker and expiry batches: 1,000.
- Config: remove `jobs.unreferenced_grace_secs`, `jobs.orphan_grace_secs`,
  `jobs.orphan_sweep_interval_secs`, tenant settings `snapshot_retention_days`,
  `snapshot_keep_last`; add `jobs.object_delete_interval_secs` (default 60) and
  `limits.history.max_restore_files` (default 1,000).
- Window 1–365 days, default 30. Turn-on cap and purge cap: `limits.max_subtree_nodes`.
- Scopes: `fs:history`; `fs:versions` implies `fs:history`; `fs:admin` implies both.
- **Lock order** everywhere: path locks (as today), node rows, version rows, folder locks, key
  locks (both advisory, sorted, each taken in one statement per transaction, ahead of the first
  history statement). Expiry locks rows `SKIP LOCKED`; purge waits, in the same order. A
  transaction that only removes key references (an unversioned S3 overwrite or delete) takes
  no lock up front: `release_keys` locks itself (exactly two statements); a caller that already
  holds the key locks calls `release_keys_locked`. A writer's version statements touch only
  its node's newest version, which nothing else changes without the node lock (spec 3).
- Every history test calls `invariant::check` (Task 5) after every step that changes state.
- Words: plain English or `docs/glossary.md` terms; never item codes. Glossary terms are added in
  the task that introduces their code (named in each task), not before.
- Repo rules in `AGENTS.md`: one `tests/it` binary per crate (add modules), stage by explicit path
  (never `git add -A`), commit messages `type(scope): what changed` ending with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No push.
- Per task: the focused tests while building, then under `timeout 2400` the whole `it` binary of
  each crate changed (`cargo test -p <crate> --test it`), `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings`. When SQL changed: `cargo test -p mindmount-server --test query_plans`
  once at the end of the task. `--test openapi` when a route or wire type changed.

## Review Focus

Inputs a person will hit that no rule test names directly; each has its test in the owning task.

1. **A large file saved twice with the same bytes in a versioned folder** — the same-hash save
   keeps the old key referenced by the version, the live file gets the new key, nothing is
   queued (Task 5, `same_hash_save_keeps_the_old_key_for_the_version_and_queues_nothing`).
2. **A rename followed by a bad save, then a read at the moment after the rename** — returns the
   good content (Task 6 by the checker, Task 9 through `?at=`:
   `a_read_after_a_rename_returns_the_content_then`).
3. **History turned off and on again on a folder** — versions from the first on-period are still
   readable by `?at=`, and a folder view of the off period is refused, never partial (Task 9,
   `views_of_an_off_period_are_refused_and_older_reads_work`).
4. **A restore of a deleted large file** — the restore reuses the version's key; a later expiry
   of that version does not queue it while the restored file uses it (Task 10,
   `restoring_a_deleted_large_file_reuses_the_versions_key`).
5. **A purge of a folder a file only passed through** — the file's older versions keep their
   content (Task 12, `purge_by_path_keeps_content_of_older_versions`).

---

## File Structure

New server modules:

- `src/store/versions.rs` — new-version insert (copying the node's content), merge,
  `end_newest`, release (expiry/purge), resume/baseline, reading a version's content.
- `src/store/folder_versions.rs` — starting and ending `folder_versions` rows, the per-folder
  locks, folder baselines. (The key and folder lock classes extend the existing
  `src/store/advisory_locks.rs`.)
- `src/store/history_policy.rs` — `HistoryPolicy`, the effective-policy comparison that sets
  `history_since`/`history_until`, the "newly versioned files" set.
- `src/store/at.rs` — `At` resolution to a change id, the answering-version lookup, folder views.
- `src/store/restore.rs` — file and folder restore.
- `src/store/purge.rs` — purge.
- `src/store/object_queue.rs` — `lock_keys`, `release_keys`, the low-level `queue_delete`,
  pending uploads and their heartbeat, the worker.
- `src/expiry.rs` — the expiry pass and the gauges (called by `jobs.rs`).

Removed: `src/store/blob_rows.rs`, the sweeps in `jobs.rs`, `SnapshotPolicy`, `snapshots`, `blobs`.

Server tests (`crates/mindmount-server/tests/`): `it/history.rs` becomes the folder module
`it/history/` (`mod.rs` keeps today's `/v1/changes` tests; new `invariant.rs`, `policy.rs`,
`write.rs`, `folders.rs`, `moves.rs`, `expiry.rs`, `access.rs`, `at.rs`, `restore.rs`,
`purge.rs`, `random.rs`); `common/clock.rs` and `common/bucket.rs` (test helpers, Task 3); new
`it/object_queue.rs`. Testkit (`crates/mindmount-testkit/src/lib.rs`) gains
`TestServer::spawn_with_state` (Task 4).

---

### Task 1: Benchmark switch `--versioned`

**Files:** Modify `docker/mount-bench/run.sh`, `docker/mount-bench/README.md`,
`docker/mount-bench/suite/report.mjs`, `docker/mount-bench/suite/compare.mjs`.

**Interfaces:** Produces `run.sh [--smoke] [--profile NAME] [--versioned]`; header field
`"versioned": true|false`. The anchor route takes `history` only from Task 5, so the switch is
used for real in Task 16.

- [ ] **Step 1:** Parse `--versioned) versioned=true; shift ;;` and record it in `header.json`. In
  `measure_profile`, after `reset_database` and before `run_suite`, when `versioned` is true,
  call from the runner (like the readiness wait, against `http://mindmount:7070`, open mode, no
  headers = root) `PUT /v1/anchors {"path": "/<profile>", "history": "on", "window_days": 30}`,
  and `fail` the set-up on a non-2xx answer. `/<profile>` is the server path of `BENCH_ROOT=/share/fs/<profile>`.
- [ ] **Step 2:** `report.md` header line `- History: on (30 days) in the measured folder` or
  `- History: off`; `compare` prints both runs' history lines.
- [ ] **Step 3:** README documents `--versioned` beside `--profile`.
- [ ] **Step 4:** `bash -n docker/mount-bench/run.sh` → no output; `docker/mount-bench/run.sh --bogus` → exit 2 with usage.
- [ ] **Step 5: Commit** `test(mount-bench): --versioned runs the suite in a folder with history on`.

---

### Task 2: Remove snapshots (no schema change yet), pin the statement counts

**Files:**
- Modify: server `store/{write,history,node,resolver,anchors,acl,links,audit}.rs`,
  `store/batch/bulk.rs`, `api/{files,history,admin,mod}.rs`, `jobs.rs` (`prune_snapshots`),
  `config.rs`, `tenancy.rs`, `store/settings.rs`, `openapi.rs`; proto `api.rs`, `wire.rs`,
  `ids.rs` (`ETag::snapshot` goes), `types.rs` (`ChangeOp::Purge` added, wire name `"purge"`);
  client `endpoints/{history,files,admin}.rs`; CLI `commands/{history,admin,cat,settings}.rs`;
  testkit `src/lib.rs` (`anchor(path)` without `snapshots`)
- Tests: server `tests/it/{history,files_write,files_delete,isolation,concurrency,resolver,instances,audit,client,client_routes,settings,anchors}.rs`,
  `tests/common/mod.rs`, `tests/query_plans.rs`; CLI `tests/it/{every_command,cat,files,admin}.rs`;
  mount `tests/it/namespace.rs` (the `anchor` helper call)
- Glossary: remove "Snapshot", "Retention"; drop the snapshot sentences of "Admin", "Anchor",
  "Change", "Restore", "Tenant settings", "Upload rule".

**Interfaces:**
- Produces: `PutAnchorRequest { path }` (Task 5 adds `history`, `window_days`);
  `ChangeOp::Purge`; `CHANGES_SQL` treats `purge` rows like `acl`/`policy` (admin-only).
- Produces test: `tests/it/statement_counts.rs` (new module) with
  `fn statements(logs: &Logs) -> Vec<String>` (the `sqlx::query` lines, as
  `files_delete.rs::a_file_delete_audits_its_links_in_one_statement` reads them).

- [ ] **Step 1: Pin today's cost first.** Before changing code, write in `tests/it/statement_counts.rs`:
  `an_inline_overwrite_runs_the_pinned_statements` (seed `/a.md`, capture, overwrite with `PUT`,
  assert the count equals the number measured now, written as a named constant
  `INLINE_OVERWRITE_STATEMENTS` with a comment "measured on speed-fast, a39f3e2") and
  `an_inline_batch_runs_the_pinned_statements` (a batch of 3 creates and 2 overwrites,
  `BATCH_STATEMENTS`) and `an_inline_delete_runs_the_pinned_statements` (`DELETE_STATEMENTS`). Run them on the unchanged code under `timeout 2400` → PASS; these numbers
  never change in this plan, and both tests also assert that no statement names `versions` or
  `object_deletes`.
- [ ] **Step 2: Remove** every snapshot item (spec 2, 4): `record_snapshot(s)`, `SnapshotRecord`,
  `keeps_snapshots`, `SnapshotPolicy` (anchors now carry no policy until Task 5), `SNAPSHOT_SQL`,
  `VERSIONS_SQL`, `visible_snapshot`, `list_versions`, `restore`, `touch_snapshot_blob`, the
  `VERSIONS` and `RESTORE` routes, the `at_change` read path, `PRUNE_SNAPSHOTS_SQL`,
  `prune_snapshots`, the two snapshot tenant settings and their defaults, proto
  `VersionEntry`/`VersionsResponse`/`RestoreRequest`/`VersionsQuery`/`at_change`/`ChangeEntry.has_snapshot`,
  the client calls, the CLI `versions`, `restore`, `cat --at` and `anchor set --snapshots`.
  The `snapshots` table and `nodes.snapshots` column stay until Task 3 (unused).
- [ ] **Step 3: Update the tests** that use removed items (the files listed above): delete the
  snapshot, `at_change` and restore cases; keep everything about `/v1/changes`.
- [ ] **Step 4:** Under `timeout 2400`: server `it`, `query_plans`, `openapi`; CLI `it`; mount
  `it`; fmt; `cargo clippy --all-targets -- -D warnings` (whole workspace); the CLI dependency
  check from AGENTS.md → all PASS, statement-count tests unchanged.
- [ ] **Step 5: Commit** `refactor!: remove snapshots ahead of file history`.

---

### Task 3: Schema; files reference their S3 objects by key

**Files:**
- Create: `migrations/0008_file_history.sql`, `src/store/object_queue.rs`,
  `tests/common/bucket.rs`, `tests/common/clock.rs`
- Delete: `src/store/blob_rows.rs`
- Modify: `store/{write,files,folders,moves,node,edit,advisory_locks}.rs`, `store/batch/{bulk,read}.rs`,
  `api/files.rs`, `jobs.rs`, `config.rs`, `blobs/{mod,s3}.rs`, `tests/common/mod.rs`
  (`stored_content` reads `object_key`)
- Tests: `tests/it/{schema,blobs,files_write,batch,jobs,moves}.rs`
- Glossary: rewrite "Blob" (content in S3, one object per upload, referenced by key from the file
  that stored it and, later, its versions; no sharing by hash; deleted through the delete queue
  once nothing references the key), "Read rule" (`object_key` for "the blob"); remove "Sweep".

**Interfaces:**
- Produces schema exactly as spec 2: `nodes.object_key` (plain index `nodes_object_key`, not
  unique), `history_change_id`, `history`, `history_window_days`, `history_since`,
  `history_until`; tables `versions` (with `kind`, `path`, `parent_path`, `superseded_by`,
  `expires_at`; the check `kind = 'delete' OR content IS NOT NULL OR object_key IS NOT NULL`;
  plain index `versions_object_key`; `versions_parent`), `folder_versions` (with
  `folder_versions_parent`, `folder_versions_open`, `folder_versions_policy`,
  `folder_versions_expiry`), `object_uploads`, `object_deletes`.
- Produces in `store/node.rs`: `struct LockedFile { version: Version, object_key: Option<BlobKey>, history_change_id: Option<ChangeId> }`
  and `locked_file(conn, tenant, id) -> AppResult<LockedFile>` (one
  `SELECT version, object_key, history_change_id ... FOR UPDATE`), replacing `locked_version`;
  `LOCK_VERSIONS_SQL` in `batch/bulk.rs` returns the same two columns so the batch has a
  `LockedFile` per item.
- Produces in `store/advisory_locks.rs` (extended, no new module): `enum LockClass { Key, Folder }`
  and `lock_class(conn, class: LockClass, tenant, names: &[&str]) -> AppResult<()>`: names
  sorted and deduped in Rust, one statement with `unnest ... WITH ORDINALITY` (as
  `LOCK_IN_ORDER_SQL`), the two-integer `pg_advisory_xact_lock(<class>, hashtext(tenant || ':'
  || name))`. Its doc comment says this key space does not overlap the single-bigint path
  locks of `lock_paths`.
- Produces in `object_queue.rs`:
  - `queue_delete(conn, tenant, keys: &[&BlobKey], grace: Duration) -> AppResult<()>` (one
    `INSERT ... ON CONFLICT DO NOTHING`, `next_attempt_at = now() + grace`): the low-level
    insert, used only by pending uploads and the worker (Task 4).
  - `lock_keys(conn, tenant, keys: &[&BlobKey]) -> AppResult<()>` (`lock_class(Key, ..)`).
  - `release_keys(conn, tenant, keys: &[&BlobKey], grace: Duration) -> AppResult<()>` (pub, so a
    test can call it inside its own transaction): `lock_keys`, then `release_keys_locked`;
    exactly two statements. Used by callers that add no reference (an unversioned S3 overwrite
    or delete).
  - `release_keys_locked(conn, tenant, keys, grace)`: the one `INSERT INTO object_deletes ...
    SELECT ... WHERE NOT EXISTS (node with that key) AND NOT EXISTS (version with that key) ON
    CONFLICT DO NOTHING`, for a caller that already holds the key locks. The caller has already
    removed or changed its own reference in this transaction. No statement for an empty list.
  - `delete_grace(config: &Config) -> Duration`.
- Produces: `struct WriteSettings { idempotency_retention: Duration, delete_grace: Duration }`,
  built once from `state.config` and passed where `write_and_remember`, `delete_and_remember`,
  the batch and moves take `retention` today.
- Produces (test helpers): `common::bucket::objects(app) -> BTreeSet<String>` (lists RustFS under
  the tenant prefix with object_store `list` against the testkit's S3 endpoint; test code only)
  and `common::clock::age(app, minutes: i64)` (as the owner role, shifts back
  `changes.created_at`, `versions.updated_at`, `versions.expires_at`, `nodes.history_since`,
  `nodes.history_until`, `object_deletes.next_attempt_at`, `object_uploads.heartbeat_at`).

- [ ] **Step 1: Failing tests.** `schema.rs`:
  `the_history_schema_has_object_keys_and_no_blobs` (no `blobs`, `snapshots`,
  `nodes.blob_sha256`, `nodes.snapshots`; the new columns and tables exist with row-level
  security and 32 partitions; a `kind = 'delete'` version with `content` fails its check; a
  `save` version with neither `content` nor `object_key` fails its check; two `versions` rows
  and two `nodes` rows may name one key; a `changes` row with `op = 'purge'` inserts).
  `blobs.rs`:
  `overwriting_a_large_file_queues_its_old_object` (one `object_deletes` row,
  `next_attempt_at >= now() + 1 h`), `deleting_a_large_file_queues_its_object`,
  `identical_uploads_are_separate_objects`, `an_inline_overwrite_queues_nothing`,
  `moving_over_a_large_file_queues_its_object` (`moves.rs`),
  `a_folder_delete_and_a_batch_delete_queue_their_objects`,
  `a_key_another_node_references_is_not_queued` (as owner, point a second node's `object_key` at
  the key, then delete the first file: nothing queued; delete the second: queued once),
  `two_last_removals_of_one_key_queue_it_once` (two sessions: an owner-role transaction removes
  one reference and calls `object_queue::release_keys`, and holds; a `DELETE` of the other file
  through the API waits on the key lock; the test commits; the key is queued exactly once). Port
  `files_write.rs::the_upload_of_a_refused_write_is_deleted` and
  `batch.rs::a_batch_touches_no_s3` from `list_older_than` to `common::bucket::objects`.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it schema:: blobs::` → FAIL.
- [ ] **Step 3: Write `0008_file_history.sql`** per spec 2. Drop order: `snapshots`; the `nodes`
  checks naming `blob_sha256` or `snapshots`; `nodes.blob_sha256`; `blobs`. Recreate the 0005
  storage checks with `object_key`, the shape checks with `history`, add the policy check.
  Partitions, RLS and grants as in 0004's `DO` block. Header comment: clean break, no data kept.
- [ ] **Step 4: Nodes own their objects.** `store_content` sets `object_key` from
  `Stored::Blob(key)`; `claim_blob`, `blob_object_key`, `WriteOutcome.orphaned_upload` go.
  `delete_orphaned_upload` is kept only as the immediate delete of a **refused** write's own
  upload (`api/files.rs` `delete_refused_upload`) until Task 4 replaces it. Replaced or deleted
  content with an `object_key` → `release_keys` in the same transaction, after the node write:
  single write, `delete_file_locked`, the move-overwrite path (which now locks the replaced row
  with `locked_file` even when its precondition is unconditional), folder delete, batch deletes
  and updates (one call for the batch). Reads (`api/files.rs`, `batch/read.rs`, `edit.rs`
  `read_text`) take the key from `nodes.object_key`. Delete both sweeps, the `orphan_sweep` job,
  `BlobStore::list_older_than`, `tenant_blob_prefix` and the removed config keys.
- [ ] **Step 5:** Run the new tests → PASS; then under `timeout 2400` the server `it` binary,
  `query_plans` (drop the sweep plans), mount `it` → PASS. Statement-count tests unchanged.
- [ ] **Step 6:** fmt, clippy. **Commit** `feat(server)!: files reference S3 objects by key; blobs and sweeps go`.

---

### Task 4: Pending uploads and the delete worker

**Files:**
- Modify: `store/object_queue.rs`, `ingest.rs`, `store/{write,edit}.rs`, `api/files.rs`,
  `jobs.rs`, `config.rs`, `blobs/{mod,s3}.rs`, `telemetry.rs`; testkit `src/lib.rs`
- Tests: `tests/it/{object_queue,edit,jobs,files_write}.rs` (`the_upload_of_a_refused_write_is_deleted`
  becomes "queued once, never the node's", or is deleted in favour of
  `a_refused_large_put_queues_its_upload`)
- Glossary: add "Pending upload", "Delete queue".

**Interfaces:**
- Consumes: `queue_delete`, `delete_grace`, `WriteSettings` (Task 3).
- Produces:
  - `ingest(..)` gains a `db: &Db` parameter (all callers pass `state.db`).
  - `object_queue::register_upload(db: &Db, tenant, key: &BlobKey) -> AppResult<UploadGuard>`
    (own short transaction, before the first byte; a connection taken before any locked
    transaction). `UploadGuard` spawns `heartbeat(db, tenant, key, every: Duration)` (an inner
    function taking the interval, so a test runs it at 100 ms) until `adopted()` or drop. On
    drop without `adopted()` it spawns a small transaction: `DELETE FROM object_uploads ... RETURNING`
    then `queue_delete` of what it returned (safe whatever the write's outcome: a committed
    write already deleted the row).
  - `object_queue::adopt_upload(conn, tenant, key) -> AppResult<()>` in the write transaction:
    `DELETE ... RETURNING`; no row → `AppError::unavailable("the upload expired before its write committed; retry")`.
  - `Ingested.upload: Option<UploadGuard>` for `Stored::Blob`, so the heartbeat runs until the
    request's write ends (lock waits and commit included).
  - `BlobStore::delete_many(&self, keys: &[BlobKey]) -> Vec<(BlobKey, Result<(), BlobError>)>`
    (not found = `Ok`). Nothing copies an S3 object (no `BlobStore::copy`).
  - Job `object_deletes` (interval `jobs.object_delete_interval_secs`):
    `object_queue::run_delete_pass(state) -> AppResult<DeletePass { deleted, failed, stale_uploads }>`;
    counter `mindmount_object_delete_failures_total`.
  - Testkit `TestServer::spawn_with_state(customize: impl FnOnce(&mut AppState))` serving the
    modified state (so a test can wrap `BlobStore` and its `BlobUpload`).

- [ ] **Step 1: Failing tests** (`tests/it/object_queue.rs`):
  `a_large_put_registers_and_adopts_its_upload`; `a_refused_large_put_queues_its_upload`;
  `the_heartbeat_runs_until_the_write_ends` (heartbeat at 100 ms through the inner function;
  a wrapped `BlobUpload::finish` that waits on a test channel; `heartbeat_at` advances while
  paused); `a_write_whose_upload_was_queued_fails_and_stores_nothing` (paused as above, move the
  row to the queue with `owner_sql`, resume → 503, node unchanged, key in the queue once);
  `a_stale_upload_is_queued_by_the_worker`; `the_worker_waits_for_the_grace_then_deletes`
  (`common::clock::age` moves the queue row; `common::bucket::objects` no longer lists it);
  `a_missing_object_counts_as_deleted`; `a_failed_delete_backs_off_and_counts` (wrapped
  `delete_many` fails one key: `attempts = 1`, `next_attempt_at ≈ now() + 1 min`, counter +1);
  `a_claimed_batch_is_not_claimed_twice`. `jobs.rs`: the `object_deletes` job is scheduled and
  `orphan_sweep` is not. Every test ends with "every object under the tenant prefix is referenced
  by a node or a version, or is exactly one `object_uploads` or one `object_deletes` row, never
  both kinds" (`bucket::objects` against the four tables).
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it object_queue::` → FAIL.
- [ ] **Step 3: Implement** the guard, adopt (in `upsert_node`'s transaction before the node
  write), `delete_many` (object_store `delete_stream`), the worker per spec 3
  (claim: move `next_attempt_at` forward by `DELETE_CLAIM_LEASE` for up to 1,000 due rows
  `FOR UPDATE SKIP LOCKED` and commit; `delete_many`; one transaction deletes done rows and sets
  backoff `now() + least(1 h, 1 min * 2^attempts)`, `attempts + 1` on failed ones; stale
  uploads moved in the same pass). Remove `delete_orphaned_upload` and `delete_refused_upload`.
- [ ] **Step 4: Edit uploads outside the lock** (spec 3): the locked transaction computes the
  result; over the tenant's inline limit it ends, the result is uploaded with no transaction
  open, and `commit_write` stores it with `Precondition::IfMatch { node_id, version }` from the
  first read. Tests (`edit.rs`): `editing_a_large_text_file_uploads_outside_the_lock`
  (`object_uploads` empty after, old key queued) and
  `a_large_edit_racing_a_write_answers_version_conflict`.
- [ ] **Step 5:** Module tests → PASS; under `timeout 2400` the server `it` binary.
  `query_plans`: `delete_worker_claim_uses_the_due_index`. fmt, clippy.
- [ ] **Step 6:** Glossary "Pending upload" (an S3 upload in progress, registered before its
  first byte, so an upload that never commits is found and deleted without listing the bucket);
  "Delete queue" (S3 keys that no file and no version references any more, deleted by a
  background job after a grace).
- [ ] **Step 7: Commit** `feat(server): pending uploads and a delete queue replace the sweeps`.

---

### Task 5: History policy and versions on single-file writes

**Files:**
- Create: `src/store/versions.rs`, `src/store/history_policy.rs`, `src/store/folder_versions.rs`;
  tests `tests/it/history/{mod,invariant,policy,write,folders}.rs` (`history.rs` moves to
  `history/mod.rs` unchanged)
- Modify: `store/{write,files,edit,resolver,anchors,node}.rs`, `api/admin.rs`, proto `api.rs`,
  `types.rs`; testkit `src/lib.rs` (`anchor(path)` builds the new `PutAnchorRequest` with
  `history: None, window_days: None`)
- Glossary: "Version" rewritten (a stored state of a file in its history, made by each change in
  a folder whose history is on; each version keeps its own copy of inline content and shares
  the S3 key with the live file and other versions); "Version number" (the old "Version" text);
  "History policy", "History window", "History start", "Baseline", "Resumed version" (an ended
  version made current again when history turns back on and nothing changed the file since),
  "Folder version" (the record of when a folder existed while its parent was versioned, from
  its first entry to its last).

**Interfaces:**
- Consumes: `LockedFile`, `lock_keys`, `release_keys`, `release_keys_locked`,
  `advisory_locks::lock_class`,
  `WriteSettings` (Task 3).
- Produces in `store/node.rs`: `enum HistoryFlag { Inherit { since: Option<DateTime<Utc>>, until: Option<DateTime<Utc>> }, On { window_days: u16, since: DateTime<Utc> }, Off { since: Option<DateTime<Utc>>, until: Option<DateTime<Utc>> } }`
  in `NodeRow` (anchors keep `history_since`/`history_until` in every state; spec 4).
- Produces in `store/history_policy.rs`:
  - `struct HistoryPolicy { anchor_id: NodeId, window_days: u16, since: DateTime<Utc> }`;
    `Resolved.history: Option<HistoryPolicy>` (nearest anchor with `On`/`Off`; `On` → `Some`).
  - `apply_policy_change(conn, tenant, anchor: &NodeRow, new: HistoryFlag, cap: usize) -> AppResult<()>`:
    locks the affected node rows first (lock order), compares the effective policy before and
    after for the subtree, sets `history_since`/`history_until` per spec 4, then takes the
    folder locks of the folders that newly get rows, then one `lock_keys` on the keys the
    baselines copy, then resumes, baselines (each copies the node's inline bytes or key; cap →
    `too_large` "turn history on per subfolder"), the pointer update and the folder rows
    (`folder_versions::baseline` with the set of folders whose parent's effective policy goes
    from not on to on, each with its own `HistoryPolicy`, as the file baseline), and the window
    change (`window_days` and `expires_at` = the
    superseding change's `created_at` plus the new window, on `versions` and `folder_versions`).
- Produces in proto `types.rs`: `enum VersionKind { Save, Create, Restore, Move, Delete, Baseline }`,
  with the same `cfg_attr(sqlx::Type)` and `wire_names!` pattern as `ChangeOp`; the server uses it.
- Produces in `store/versions.rs`:
  - `record_version(conn, tenant, new: &NewVersion<'_>) -> AppResult<()>` — one statement (CTE):
    supersede the previous newest version if unset, insert copying the node's content from its
    row (`INSERT ... SELECT coalesce(content_bytes, convert_to(content_text, 'UTF8')), object_key
    ... FROM nodes`, after the node write; none for `Delete`), set the pointer (not for
    `Delete`). When it copies a key, the caller has taken `lock_keys` on it, and the statement's
    `WHERE` re-checks that the key is not in `object_deletes` (no row → `unavailable`).
    `struct NewVersion<'a> { change_id, node_id, path: &'a FsPath, kind: VersionKind, sha: Option<Sha256>, size: Option<i64>, policy: &'a HistoryPolicy, ends_at_start: bool }`
    (`parent_path` is derived from `path`).
  - `try_merge(conn, tenant, locked: &LockedFile, actor: &str) -> AppResult<MergeOutcome>`,
    `enum MergeOutcome { NotMerged, Merged { replaced_key: Option<BlobKey> } }` — one
    `UPDATE ... WHERE <spec 5 merge condition>` after the node write, replacing the version's
    content copy, key, `content_sha256`, `size_bytes` and `updated_at` from the node row, and
    returning the version's old key (read in the same statement through a CTE); only for
    `WriteKind::Replace`, `Append` and `Edit`, never for `Restore`.
  - `end_newest(conn, tenant, locked: &LockedFile, ending: ChangeId) -> AppResult<()>` — no
    statement when the pointer is NULL; else one statement (CTE): end the version it names if
    not ended (`superseded_by = ending`, `expires_at = now() + window`) and clear the pointer.
- Produces in `store/folder_versions.rs`:
  - `affected_folders(resolved, paths) -> Vec<FolderPolicy<'_>>` (Rust only): the ancestors of
    the given paths whose **parent** is versioned now (spec 5, "Folder versions": rows are
    driven by the parent's policy, whatever the folder's own), each with the parent's
    `HistoryPolicy`. Empty → the write runs no folder statement and takes no folder lock.
  - `lock_folders(conn, tenant, folders: &[&FsPath])` (`advisory_locks::lock_class(Folder, ..)`).
  - `update_folders(conn, tenant, change: ChangeId, folders: &[FolderPolicy<'_>]) -> AppResult<()>`
    — one statement (CTE over the given folders): start each folder that has a live entry under
    it and no open row; end each open one that has none. The probe is `EXISTS (SELECT 1 FROM
    nodes WHERE tenant_id = $1 AND path >= $folder || '/' AND path < $folder || '0' LIMIT 1)`,
    no filter on the kind (a file, a link or an anchor keeps a folder, as in the live model).
    `struct FolderPolicy<'a> { path: &'a FsPath, policy: &'a HistoryPolicy }`.
  - `baseline(conn, tenant, change: ChangeId, folders: &[FolderPolicy<'_>])` — one statement:
    for the folders that newly get rows, start each one that has a live entry and no open row,
    and end each open row there with no live entry (left from an earlier on-period).
- Produces wire: `PutAnchorRequest { path, history: Option<HistorySetting>, window_days: Option<u16> }`,
  `enum HistorySetting { On, Off }` as `"on"`/`"off"`; `null` inherits. `window_days` outside
  1–365 or given without `"on"` → `invalid_request`. The `policy` audit context records
  `history` and `window_days`.
- Produces (test): `history::invariant::check(app: &TestApp, model: Option<&Model>)`,
  `history::policy::history_on(app, path, days)`, `history::write::same_minute(app)` (when the
  database clock's second is 55 or more, sleeps past the minute: at most 5 s, never a whole
  minute; call before every same-minute pair). A test that needs "the next minute" uses
  `clock::age`, never a wait.

- [ ] **Step 1: The invariant checker** (`history/invariant.rs`), per spec 1 and "Testing":
  every version not expired, except a delete version, has its own content (`content` or
  `object_key`); each object under the tenant prefix (`bucket::objects`) is referenced by at
  least one node or version, or is exactly one `object_uploads` or one `object_deletes` row,
  never both kinds; every key a node or a version references exists in the bucket and is
  neither pending nor queued; every live file whose resolved policy is on has
  `history_change_id` naming a version with `superseded_by IS NULL`; every live folder whose
  parent is versioned now has an open `folder_versions` row, and no ended row of such a folder
  has a live entry under it unless a newer open row for its path exists (folders whose parent
  is not versioned now are not checked; turn-on reconciles them). The `Model` part (reads through `?at=`)
  is wired in Task 9.
- [ ] **Step 2: Failing rule tests** (`history/policy.rs`, `history/write.rs`,
  `history/folders.rs`):
  `turning_history_on_makes_a_baseline_for_each_file` (and a start row per folder);
  `turning_on_over_the_cap_is_too_large`;
  `inherit_or_removal_of_an_off_anchor_versions_its_files`;
  `an_override_under_an_on_folder_keeps_its_history_start`;
  `turning_off_sets_history_until_and_inherit_under_an_unset_parent_counts_as_off`;
  `a_bad_window_or_window_without_on_is_invalid`; `the_policy_row_records_history_and_window`;
  `a_save_keeps_the_old_content_in_the_previous_version` (inline: the version's `content` is a
  copy; large: the version keeps the old key, the live file has a new key, nothing queued);
  `every_version_keeps_its_own_copy_of_inline_content`;
  `saves_by_one_actor_in_one_minute_merge`; `a_merged_large_save_queues_the_replaced_object`;
  `another_actor_or_the_next_minute_starts_a_version` (`clock::age(app, 1)`);
  `a_save_never_merges_into_a_create_or_baseline` (restore: Task 10);
  `after_history_is_turned_off_saves_never_merge`;
  `a_save_after_history_is_turned_off_ends_the_newest_version` (`end_newest`; a read rule
  check comes in Task 9);
  `same_hash_save_keeps_the_old_key_for_the_version_and_queues_nothing` (Review Focus 1);
  `a_delete_writes_a_delete_version_and_the_key_stays_with_the_previous_version`;
  `a_key_is_queued_only_when_its_last_reference_goes` (a large file with two versions sharing
  keys: deleting version rows as owner through `release_keys` queues nothing while the node or
  another version references the key; the last removal queues it once);
  `a_new_reference_racing_the_last_removal_of_its_key_never_loses_content` (covers the
  outcome, content never lost; the proof of the key lock is Task 3's
  `two_last_removals_of_one_key_queue_it_once`. Two sessions: an
  owner-role transaction holds the key lock, or the node row, while it removes what it believes
  is the last reference and calls `release_keys`; a turn-on baseline or a versioned save that
  adds the key through the API runs at the same time and waits; after the test commits, the add
  either committed and the key is referenced and not queued, or answered `unavailable` and
  nothing references the queued key; `invariant::check` passes);
  `an_unversioned_folder_never_gets_versions`.
  Folders (`history/folders.rs`): `the_first_file_starts_a_folder_and_the_last_delete_ends_it`
  (nested folders up to the anchor; a folder whose parent is not versioned now gets no row,
  and an `off` subfolder of an `on` folder does get rows, so it shows in its parent's view; a
  link alone keeps a folder);
  `two_last_deletes_at_once_end_the_folder` and `a_create_racing_the_last_delete_keeps_the_folder_open`
  (two sessions: an owner-role transaction holds the folder lock through
  `folder_versions::lock_folders` or does its half of the race and holds; the API call waits;
  after the commit the folder rows match the live files);
  `an_unversioned_write_touches_no_folder_rows`.
  Unit tests in `versions.rs`/`history_policy.rs`: the merge condition, the effective policy
  and the history start/end function (on, off, inherit under an off or unset parent, removal).
- [ ] **Step 3:** Run `cargo test -p mindmount-server --test it history::` → FAIL.
- [ ] **Step 4: Implement**: `HistoryFlag`, `HistoryPolicy` and the resolver;
  `apply_policy_change` called by `put_anchor` and `delete_anchor`; `versions.rs`;
  `folder_versions.rs`; then `write_locked`. `locked_file` stays as Task 3 defines it. Today's
  statements keep today's order (node write, then `record_change`); the history statements run
  after both (spec 5 "Statements and their order"):
  - only when versioned now, the pointer is set and the write may merge or add a key: one
    `SELECT object_key FROM versions` for the newest version's key (by primary key), so every
    key is known before the locks.
  - locks, in the lock order, ahead of the first history statement: `lock_folders` on
    `affected_folders` when the write adds or removes an entry (none → no statement); then, when
    the write adds a key reference, one `lock_keys` on every key it adds or releases (the
    node's new and old keys, the newest version's key).
  - versioned now, existing file: same hash → no version, no merge; else `try_merge` (not a
    restore) → merged; else `record_version(Save | Restore)`.
  - versioned now, new file: `record_version(Create)`.
  - not versioned now: `end_newest` (no statement when the pointer is NULL).
  - `update_folders` when `affected_folders` is not empty.
  - last, for the node's old key and a merge's replaced key, when there are any:
    `release_keys_locked` when the write took `lock_keys`, else `release_keys` (an unversioned
    S3 overwrite: exactly two statements).
  Unversioned inline writes whose path has no folder with a versioned parent thus run today's
  statements exactly, so the pinned counts hold.
  `delete_file_locked(conn, tenant, request, node: &NodeRow, locked: &LockedFile, physical, settings)`:
  today's delete and change row; then the folder locks when `affected_folders` is not empty;
  `record_version(Delete, ends_at_start)` when versioned or `end_newest` when not;
  `update_folders`; then `release_keys` for the old key (a delete adds no reference, so it takes
  no key lock up front; also from the move-overwrite path).
- [ ] **Step 5:** Run the history module, then under `timeout 2400` the server `it` binary and
  the mount `it` binary → PASS (statement-count tests unchanged). `query_plans`:
  `a_deep_writes_folder_statement_is_index_only` (the ancestor CTE's probe and open-row lookup
  use `nodes`' path index and `folder_versions_open`). fmt, clippy, `openapi`.
- [ ] **Step 6: Commit** `feat(server): history policy and versions on single-file writes`.

---

### Task 6: Versions on moves, folder deletes and batches

**Files:** Modify `store/{moves,folders,versions,folder_versions}.rs`, `store/batch/bulk.rs`.
Tests `tests/it/history/{moves,folders}.rs`, `tests/it/batch.rs`.

**Interfaces:**
- Consumes: Task 5's `versions.rs`, `folder_versions.rs` and `HistoryPolicy`.
- Produces in `versions.rs`, one statement each (unnest), same rules as the single forms:
  `record_versions(conn, tenant, rows: &[NewVersion<'_>])`,
  `try_merge_many(conn, tenant, items: &[MergeItem<'_>]) -> AppResult<HashMap<NodeId, Option<BlobKey>>>`
  (merged nodes and each one's replaced key;
  `struct MergeItem<'a> { node: NodeId, locked: &'a LockedFile, actor: &'a str }`),
  `end_newest_many(conn, tenant, items: &[(&LockedFile, ChangeId)])` (no statement when no item
  has a pointer).
- Produces in `folder_versions.rs`: `update_folders` takes every affected folder of a request
  (both sides of a move, the moved folders at their old and new paths) in its one statement.

- [ ] **Step 1: Failing tests** (`invariant::check` after every step):
  `a_read_after_a_rename_resolves_to_the_content_then` (save good, rename, save bad: the move
  version holds the good bytes); `moving_out_ends_history_and_the_next_save_clears_the_pointer`;
  `moving_in_writes_a_move_version_with_its_own_content`;
  `a_moved_out_file_whose_folder_turns_on_is_resumed` and
  `a_moved_out_file_with_a_metadata_change_since_gets_a_baseline`;
  `a_folder_move_writes_one_version_per_file_with_its_destination_policy` (a nested anchor moves
  with the subtree); `a_folder_move_ends_the_old_folders_and_starts_the_new_ones` (`folders.rs`);
  `moving_over_a_file_in_a_versioned_folder_writes_its_delete_version`;
  `a_folder_delete_writes_delete_versions_and_ends_its_folders`; `batch.rs`:
  `batches_follow_the_single_write_rules` (batch 1: a create, an overwrite, a delete; batch 2,
  same minute, same actor: the overwritten path again → merges; the versions and folder rows
  equal those of the same requests sent singly in another folder),
  `a_batch_in_an_unversioned_folder_writes_no_versions`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement.** One order for moves, folder deletes and the batch (spec 3 lock
  order): node rows (as today), then `lock_folders` on the request's `affected_folders`, then
  one `lock_keys` with every key the request adds or releases (only when it adds a key
  reference), then `record_versions`, `update_folders`, and last `release_keys_locked` (or
  `release_keys` when no key lock was taken). Moves: per moved file, source and destination
  policy (destination resolved with the moved anchors); kind `Move`, each with a copy of the
  content: within, in, out (`ends_at_start`, source policy); one `record_versions` per request.
  Folder delete: `record_versions(Delete)`, `update_folders`, one `release_keys`. Batch (spec
  5): today's node writes and change rows, then, only when an item needs them, the newest
  versions' keys in one `SELECT` (only for items whose pointer is set and that may merge, as in
  Task 5), the locks as above, `try_merge_many`, `record_versions`, `end_newest_many`, one
  pointer `UPDATE nodes`, `update_folders`, one release.
- [ ] **Step 4:** Module, then under `timeout 2400` the server `it` binary → PASS (counts
  unchanged). fmt, clippy.
- [ ] **Step 5: Commit** `feat(server): versions on moves, folder deletes and batches`.

---

### Task 7: Expiry, the anchors listing and the gauges

**Files:** Create `src/expiry.rs`. Modify `jobs.rs`, `store/{versions,anchors}.rs`,
`api/{admin,mod}.rs`, proto `api.rs`, `wire.rs`, `telemetry.rs`. Tests
`tests/it/history/expiry.rs`, `tests/it/anchors.rs`, `tests/query_plans.rs`.

**Interfaces:**
- Produces: `versions::release(conn, tenant, versions: &[ChangeId], settings) -> AppResult<Released { count, bytes }>` —
  the one entry for expiry and purge, for a whole batch: one `DELETE ... RETURNING` of the rows
  (inline bytes go with them), one `UPDATE nodes SET history_change_id = NULL` where the
  pointer names a removed version, one `release_keys` for their keys (spec 6). The caller holds
  the node and version row locks. Also `folder_versions::remove_expired(conn, tenant, limit)`
  and the purge's folder-row delete (no keys, no locks beyond the rows).
- Produces: `expiry::run_expiry_pass(state, tenant) -> AppResult<ExpiryPass { removed, bytes_queued }>`,
  called by `run_for_tenant` before the idempotency prune; gauges `mindmount_history_versions`
  and `mindmount_history_bytes`, label `tenant` only.
- Produces: `GET /v1/anchors?path=&cursor=&limit=` (`fs:admin`) →
  `AnchorsResponse { anchors: Vec<AnchorEntry>, next_cursor: Option<FsPath> }`,
  `AnchorEntry { path, history: Option<HistorySetting>, window_days: Option<u16>, history_since, history_until, versions: u64, bytes_inline: u64, bytes_object: u64 }`.

- [ ] **Step 1: Failing tests:** `expired_versions_go_and_their_objects_are_queued`;
  `the_version_current_at_the_window_start_is_kept`;
  `a_newer_version_expiring_first_leaves_the_older_versions_their_content` (`/a` 90 days, moved
  to `/b` 1 day, saved, aged 2 days, large and inline: the `/a` versions still hold their own
  bytes or key, and a key they share with an expired version is not queued);
  `expiry_does_not_queue_a_key_the_live_file_still_uses`;
  `a_moved_out_files_pointer_is_cleared_when_its_version_expires`;
  `expired_folder_rows_go`;
  `expiry_removes_a_deleted_files_versions_and_queues_its_object` (no node row);
  `expiry_skips_a_node_or_version_a_writer_holds` (owner transaction holds the lock; the pass
  finishes; the next pass removes it); `shrinking_the_window_applies_at_the_next_pass`;
  `growing_keeps_what_is_left`; `the_gauges_report_versions_and_bytes_per_tenant`;
  `anchors_lists_policy_and_history_size`; `anchors_needs_admin`. `query_plans`:
  `expiry_pass_uses_the_expiry_index`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 6: up to 1,000 versions with `expires_at < now()` by
  `expires_at`; lock their live nodes `FOR UPDATE SKIP LOCKED`, then the versions
  `FOR UPDATE SKIP LOCKED` (versions of a deleted file need no node lock; a version a restore
  holds `FOR SHARE` is skipped); one `release` for the batch (key locks last); then the expired
  folder rows; commit per batch. The gauges come from one aggregate per tenant (`count(*)`,
  `sum(octet_length(content))`, `sum(size_bytes) FILTER (WHERE object_key IS NOT NULL)`): a
  background scan at the maintenance interval, accepted because it is off the request path; if
  it shows in measurements, the gauges move to the pass's own deltas.
- [ ] **Step 4:** Module; under `timeout 2400` the server `it` binary; `query_plans`; `openapi`; fmt; clippy.
- [ ] **Step 5: Commit** `feat(server): history expiry, the anchors listing and history gauges`.

---

### Task 8: Scopes and history access

**Files:** Modify `auth/{mod,jwt}.rs`, `api/{extract,history}.rs`, `store/history.rs`, proto
`api.rs`, `wire.rs`, `bin/mindmount-server/token.rs` (help text). Tests `tests/it/scopes.rs`,
`tests/it/history/access.rs`, and every test that calls `/v1/changes` as a non-root user with
`fs:read fs:write` (`isolation.rs`, `client.rs`, `errors.rs`, `history/mod.rs`): give those
callers `fs:history`.

**Interfaces:**
- Produces: `Scopes { read, write, admin, history, versions }`; `Caller::require_history()`
  (history || versions || admin) and `Caller::require_versions()` (versions || admin);
  extractors `HistoryScope`, `VersionsScope`.
- Produces: `GET /v1/versions?path=|node_id=&cursor=&limit=` (`fs:history`) →
  `VersionsResponse { node_id, versions: Vec<VersionEntry>, next_cursor: Option<ChangeId> }`,
  `VersionEntry { change_id, kind, op, path, created_at, updated_at, actor, size_bytes: Option<i64>, content_sha256: Option<String>, has_content: bool }`.
- Produces: `store::history::file_visibility(conn, tenant, readable, node_ids: &[NodeId]) -> AppResult<VisibleFiles>`
  — the files whose history the caller may see (spec 7, decision 10, owner 2026-11-13): a live
  node by its own carrier (the carrier of its current path); a node with no live row by the
  current carrier of its newest version's `parent_path` (deepest existing node on that chain;
  Rust computes the ancestor arrays and binds them, never an SQL expression on a column, per
  the RLS rule in `write.rs` `nodes_below`). The recorded carrier is not checked. A visible
  file shows all its versions; token `paths` still filter the paths an answer shows.
  `GET /v1/changes` keeps its row rule (recorded and current carrier); only its scope moves.
  Tasks 9–12 reuse `file_visibility` to filter a page in SQL by node
  (`node_id = ANY(visible.node_ids())`).

- [ ] **Step 1: Failing tests:** `fs_read_alone_sees_no_history`;
  `fs_versions_implies_fs_history`; `admin_implies_both`;
  `versions_follow_renames_newest_first`; `versions_of_a_deleted_file_by_node_id`;
  `a_file_moved_under_a_hidden_folder_hides_all_its_versions`;
  `a_version_written_under_a_hidden_carrier_shows_after_the_file_moves_to_a_readable_folder`;
  `a_deleted_file_follows_the_folder_it_was_in_last`;
  `changes_keep_the_recorded_and_current_carrier_rule`;
  `token_paths_apply_to_versions_for_admins_too`; `purge_rows_are_admin_only` (a `purge` row
  inserted with `owner_sql`).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement**; `/v1/changes` moves to `HistoryScope`.
- [ ] **Step 4:** Modules; under `timeout 2400` the server `it` binary; `openapi`; fmt; clippy.
- [ ] **Step 5: Commit** `feat(server): fs:history and fs:versions scopes; the version list`.

---

### Task 9: Reading the past (`?at=` on files, stat and list)

**Files:** Create `src/store/at.rs`. Modify `api/{files,browse}.rs`, `store/listing.rs`, proto
`wire.rs`, `api.rs`, `ids.rs`. Tests `tests/it/history/at.rs`, `tests/query_plans.rs`. Glossary
"Point-in-time view".

**Interfaces:**
- Produces proto: `enum At { Change(ChangeId), Time(DateTime<Utc>) }` with `FromStr` (all digits
  → change id; else RFC 3339; else error → `invalid_request`); `at: Option<At>` on `StatQuery`,
  `ListQuery` and the file read query; `ETag::version(node_id, change_id, sha_hex: &str)` →
  `"{node}:c{change}:{first 8 hex of sha}"`.
- Produces proto responses: `PastEntry { path, kind: NodeKind, node_id, change_id, version_kind: VersionKind, updated_at, actor, op: ChangeOp, size_bytes: Option<i64>, content_sha256: Option<String> }`
  for `stat?at=`; `PastListResponse { entries: Vec<PastEntry>, next_cursor: Option<String> }`
  for `list?at=` (implicit folders as `kind: Dir` with the version fields empty).
- Produces in `at.rs`: `resolve(conn, tenant, at: At) -> AppResult<ChangeId>`;
  `answering_version(conn, tenant, path, n, visibility) -> AppResult<Option<VersionRow>>`;
  `view(conn, tenant, folder, n, visibility, page) -> AppResult<PastListResponse>` (one level:
  files from `versions` by `parent_path` through `versions_parent`, folders from
  `folder_versions` by `parent_path` through `folder_versions_parent`; never the subtree, no
  folder derived from deeper rows);
  `view_all(conn, tenant, folder, n, visibility, cap) -> AppResult<Vec<PastEntry>>` (recursive,
  for Task 11); `check_view_period(conn, tenant, folder, n) -> AppResult<()>` (spec 8 refusals,
  after the access check, naming the folder only when readable). `visibility` is Task 8's
  `file_visibility` (per file, not per version path): an `?at=` read by path checks the file
  that answers there, by its current access (a deleted file: the carrier recorded on its
  delete change, admins only once it is gone), never the old path.
- Produces: `versions::read_content(state, conn, tenant, version: &VersionRow) -> AppResult<ContentSource>`
  (the version's own inline bytes or key, reusing `api/files.rs` `ContentSource`).

- [ ] **Step 1: Failing tests:** `a_file_reads_as_it_was_at_a_change_and_at_a_time`;
  `a_reused_path_reads_the_file_that_was_there`;
  `a_deleted_file_reads_at_a_moment_before_its_delete`;
  `a_moment_after_a_state_ended_has_no_history` (off then save; move out then save → 404, never
  the older content); `a_read_after_a_rename_returns_the_content_then` (Review Focus 2);
  `views_of_an_off_period_are_refused_and_older_reads_work` (Review Focus 3);
  `a_view_before_the_history_start_is_refused_including_the_governing_anchor`;
  `a_folder_whose_anchor_was_removed_has_no_view_but_files_read`;
  `list_at_shows_files_and_folders_as_they_were` (paged; a folder emptied before the moment is
  not shown, one created after it is not shown);
  `list_at_filters_file_visibility_in_the_query` (3 visible, 3 hidden, `limit=3` → 3
  entries);
  `stat_at_answers_the_entry_as_it_was`; `the_etag_of_an_at_read_changes_with_a_merge`;
  `at_reads_need_fs_versions`; `range_and_presigned_work_at_a_moment`;
  `a_bad_at_is_invalid_request`. Unit tests: `At` parsing. Wire the `Model` part of
  `invariant::check`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 8 on `versions_path`: candidates with `path = $path AND
  change_id <= $n`; per node the answering version (newest `change_id <= $n`, then
  `superseded_by IS NULL OR superseded_by > $n`); keep it when its `path` is `$path` and
  `kind <> 'delete'`. `list?at=` applies the same rule to the candidates with `parent_path =
  $folder`, and takes folders whose `folder_versions` row started at or before N and had not
  ended at N.
- [ ] **Step 4:** `query_plans`: `file_at_uses_versions_path`,
  `list_at_reads_only_direct_children` (about 50,000 versions and deep `folder_versions` rows
  loaded under `docs/sub/`:
  `list?at=` of `docs` uses `versions_parent` and `folder_versions_parent` with the visibility
  filter and a bounded row count, never the subtree), `version_list_uses_versions_node`.
- [ ] **Step 5:** Modules; under `timeout 2400` the server `it` binary; `query_plans`;
  `openapi`; fmt; clippy.
- [ ] **Step 6:** Glossary "Point-in-time view" (a folder as it was at a change or a time, one
  level, refused where history did not cover that moment).
- [ ] **Step 7: Commit** `feat(server): read files, stat and list at a moment`.

---

### Task 10: File restore

**Files:** Create `src/store/restore.rs`. Modify `api/history.rs`, `api/mod.rs`, proto `api.rs`,
`store/write.rs`. Tests `tests/it/history/restore.rs`. Glossary: rewrite "Restore" (writing a
file's or folder's content as it was at a moment back as new versions; it never rewrites history).

**Interfaces:**
- Produces: `RestoreRequest { path, at: At, to: Option<FsPath>, #[serde(default)] overwrite: bool, if_match: Option<ETag>, if_unchanged_since: Option<ChangeId> }`
  (`deny_unknown_fields`; `if_match` and `if_unchanged_since` together → `invalid_request`);
  `RestoreResponse { written: Vec<FsPath>, returned: Vec<FsPath>, deleted: Vec<FsPath> }`.
- Produces: `restore::restore(state, op, req) -> AppResult<RestoreResponse>` (dispatches on what
  was at `path` at `at`), `restore::restore_file(state, op, source: &VersionRow, destination: &FsPath, req)`.
- Produces in `write.rs`: `WriteRequest.reinsert_node: Option<NodeId>` — an insert uses that id
  (an undelete); and a content source `WriteContent::FromVersion(ChangeId)`: in the write
  transaction, after the node lock, the source version is locked `FOR SHARE` and re-read (gone →
  `not_found`); its key is reused (`lock_keys` on it with the write's other keys, and the node
  write's `WHERE` re-checks the key is not queued) or its inline bytes are read and stored
  inline (text or binary by the upload rule's UTF-8 test) whatever the current inline limit.
  No pending upload, no `adopt_upload`, no S3 call. Lock order: node row, source version
  `FOR SHARE`, folder locks, key locks.

- [ ] **Step 1: Failing tests:** `restoring_an_old_version_makes_a_new_restore_version`;
  `a_save_never_merges_into_a_restore`;
  `a_restored_inline_version_stays_inline_after_the_limit_shrinks`;
  `a_deleted_file_returns_with_its_node_id_and_history_continues`;
  `a_restore_to_another_path_of_a_live_file_is_a_copy_with_a_new_node`;
  `a_taken_path_is_a_conflict_without_to_or_overwrite`; `if_match_guards_the_destination`;
  `restoring_a_deleted_large_file_reuses_the_versions_key` (Review Focus 4: then the version is
  aged past its window and expired; the key is not queued while the restored file uses it);
  `a_restore_to_another_path_shares_the_key_between_two_files` (deleting one queues nothing);
  `a_restore_racing_the_expiry_of_its_source_keeps_the_object_or_is_not_found` (two sessions: an
  owner-role transaction deletes the source version and calls `release_keys`, holding the key
  lock; the restore through the API waits; after the commit it answers `not_found` and nothing
  references a queued key; and the other order: the restore holds the source `FOR SHARE`, an
  expiry pass skips it);
  `a_restore_with_the_live_hash_makes_no_version`;
  `restore_needs_fs_versions_fs_write_and_read_on_the_source`;
  `nothing_at_that_moment_is_not_found`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement:** answering version in a read transaction; then `commit_write` with
  `WriteKind::Restore` and `WriteContent::FromVersion`, `reinsert_node` when the source node is
  deleted and the destination is free; a copy's `restore` change context names its source node
  and change. A restore that returns a file updates the folder rows of its path as a create
  does.
- [ ] **Step 4:** Module; under `timeout 2400` the server `it` binary; `openapi`; fmt; clippy.
- [ ] **Step 5: Commit** `feat(server): restore a file as it was at a moment`.

---

### Task 11: Folder restore

**Files:** Modify `store/restore.rs`, `config.rs` (`limits.history.max_restore_files`). Tests
`tests/it/history/restore.rs`.

**Interfaces:**
- Consumes: `at::view_all`, `at::check_view_period`, `WriteContent::FromVersion` (Task 10).
- Produces: `restore::restore_folder(state, op, folder: &FsPath, n: ChangeId, req) -> AppResult<RestoreResponse>`.

- [ ] **Step 1: Failing tests:** `a_folder_returns_to_its_view_exactly`;
  `an_unversioned_subfolder_only_gets_files_back_on_free_paths`;
  `a_link_anchor_folder_or_unversioned_file_on_a_needed_path_refuses_the_whole_restore`
  (conflict names only visible paths); `over_the_cap_is_too_large`;
  `if_unchanged_since_refuses_after_a_change`;
  `a_folder_restore_reuses_keys_and_queues_nothing`;
  `a_view_refused_for_history_start_refuses_the_restore`; `links_and_anchors_are_never_touched`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 9, in one transaction, no copy step, in the lock order:
  path locks (an exclusive lock on the folder and shared on its ancestors, as `moves.rs`
  `LockMove`); compute the view and the folder under them; then every destination node row
  (including the rows it will delete); then the source versions `FOR SHARE` (gone →
  `not_found`); then the folder locks; then one `lock_keys` with every key reused or released.
  These sets are supersets of what each file needs, so the per-file writes
  (`write_locked`/`delete_file_locked` with `WriteContent::FromVersion`) take no lock again and
  release with `release_keys_locked`; `update_folders` runs once at the end.
- [ ] **Step 4:** Module; under `timeout 2400` the server `it` binary; `openapi`; fmt; clippy.
- [ ] **Step 5: Commit** `feat(server): restore a folder as it was at a moment`.

---

### Task 12: Purge

**Files:** Create `src/store/purge.rs`. Modify `api/{history,mod}.rs`, proto `api.rs`, `wire.rs`
(route constant `HISTORY_PURGE = "/v1/history/purge"`), `store/audit.rs` (`ChangeRecord::purge`).
Tests `tests/it/history/purge.rs`.

**Interfaces:**
- Produces: `PurgeRequest { path, before: Option<At>, #[serde(default)] dry_run: bool }` →
  `PurgeResponse { versions: u64, bytes: u64 }`.
- Consumes: `versions::release` (Task 7) and the folder-row delete.

- [ ] **Step 1: Failing tests:** `purge_removes_the_past_and_keeps_the_present`;
  `purge_before_a_moment`; `dry_run_counts_without_removing`;
  `purge_by_path_keeps_content_of_older_versions` (Review Focus 5);
  `purge_keeps_a_key_the_live_file_or_a_kept_version_uses`; `purge_removes_ended_folder_rows_only`;
  `purge_of_a_deleted_files_versions`; `over_the_cap_is_too_large_with_a_hint`;
  `purge_writes_one_admin_only_audit_row` (its `node_id` and carrier per spec 10, also for an
  implicit folder); `purge_needs_admin`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 10: lock nodes then versions (`SKIP LOCKED` is not used
  here: purge waits, as an admin request); select by `versions.path` range or the node's current
  path range, `change_id < before`, excluding every `nodes.history_change_id`; one `release`
  per batch (key locks last); the ended folder rows at or below `path` before `before`.
- [ ] **Step 4:** Module; under `timeout 2400` the server `it` binary; `openapi`; fmt; clippy.
- [ ] **Step 5: Commit** `feat(server): purge history under a folder`.

---

### Task 13: The random driver

**Files:** Create `tests/it/history/random.rs`.

**Interfaces:** Consumes `invariant::check` with `Model`, `common::clock::age`,
`history::write::same_minute`, every server route above.

- [ ] **Step 1: Write the driver** (spec "Testing"): a `Model` (per path and change: expected
  bytes, or "no history"; per folder and change: present or not), so every `?at=` read checks
  content and every `list?at=` checks the folder entries; steps chosen by
  `rand::rngs::StdRng::seed_from_u64(seed)` from: save (small and large), same-hash save,
  same-minute save by the same and by another actor (after `same_minute`), move in/out/within
  (versioned and unversioned), folder create (the first file in a new folder), folder move,
  folder delete, delete, file restore (to its path and to another path, so two files share a
  key), folder restore, policy on/off/inherit/removal/window change (nested anchors),
  `clock::age`, expiry pass, purge (by `before` and by path), delete-worker pass, and a
  two-session step (one of: an adder and the last remover of one key, where an owner-role
  transaction removes the last version reference with `release_keys` and holds while a restore
  or a baseline adds the key through the API; two last deletes in one folder; a create racing
  the last delete in a folder). `invariant::check(app, Some(&model))` after every step. Fixed seeds `[1, 2, 3, 4]`, 60 steps each, every run;
  `MINDMOUNT_HISTORY_SEEDS=<n>` runs seeds `5..5+n`. Each seed runs inside
  `tokio::time::timeout(Duration::from_secs(300), …)`. A failure prints the seed and its steps.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it history::random::` → PASS. A
  failure is a bug in Tasks 3–12: fix it in the owning code, add a hand-written test to that
  task's module, and say so in the commit.
- [ ] **Step 3:** Once, in the background: `MINDMOUNT_HISTORY_SEEDS=20 timeout 1800 cargo test -p mindmount-server --test it history::random::`
  → PASS; report its seconds in the PR.
- [ ] **Step 4:** fmt, clippy. **Commit** `test(server): seeded random history sequences check the invariant`.

---

### Task 14: Client and CLI

**Files:** Modify client `endpoints/{files,history,admin}.rs`; testkit `src/lib.rs` (its
`anchor` helper follows the new `put_anchor`); CLI `commands/{history,admin,cat,mod}.rs`,
`output.rs`, `main.rs` (exit code of `diff`), `Cargo.toml` (`similar`), CLI `tests/it/` modules.

**Interfaces:**
- Produces client calls: `get_file_at(path, at)`, `stat_at(path, at) -> PastEntry`,
  `list_at(path, at, cursor, limit) -> PastListResponse`, `versions(VersionsTarget, cursor, limit)`,
  `restore(&RestoreRequest) -> RestoreResponse`, `anchors(path, cursor, limit)`,
  `purge(&PurgeRequest) -> PurgeResponse`; `put_anchor(path, history, window_days)`.
- Produces CLI (spec 11 table exactly). `diff` returns `DiffOutcome { Same, Differ }`; `main.rs`
  maps `Same` → 0, `Differ` → 1, any error → 2 for `diff` only (other commands keep exit 1).

- [ ] **Step 1: Failing tests** (CLI `tests/it`): `history_of_a_file_lists_versions`,
  `history_of_a_folder_lists_changes`, `show_prints_a_file_and_lists_a_folder_at_a_moment`,
  `diff_exits_0_when_same_1_when_different_2_on_error`,
  `diff_of_binary_files_says_binary_files_differ`, `restore_prints_written_returned_and_deleted`,
  `anchor_set_history_and_ls`, `anchor_purge_asks_and_refuses_without_a_terminal_unless_yes`,
  `the_removed_commands_are_gone` (`log`, `versions`, `cat --at`, `anchor set --snapshots` are
  clap errors).
- [ ] **Step 2:** Run `cargo test -p mindmount-cli --test it` → FAIL.
- [ ] **Step 3: Implement.** `diff`: `similar::TextDiff::from_lines(..).unified_diff()` with headers
  `a/<path>@<rev>` and `b/<path>@<rev or now>`; binary = not UTF-8 or contains NUL (the upload rule).
- [ ] **Step 4:** Under `timeout 2400` the CLI `it` binary and the mount `it` binary; the CLI dependency check from
  AGENTS.md; fmt; clippy.
- [ ] **Step 5: Commit** `feat(cli): history, show, diff, restore and anchor history commands`.

---

### Task 15: Docs

**Files:** `docs/specs/2026-10-23-mindmount-server-design.md`, `README.md`,
`docs/specs/2026-11-06-mindmount-cli-design.md`, `AGENTS.md` (crate table "snapshots" →
"history"), the mount spec and README "Mount" section only where they say "snapshot",
`docker/playground/README.md` (scopes, if it shows tokens).

- [ ] **Step 1:** Server spec per spec 13: data model, "Blob lifecycle" → "Content storage",
  "History access", the API tables (`at` on files/stat/list, versions, restore, purge, anchors
  GET), "Background jobs" (maintenance: expiry and idempotency; `object_deletes`), invariants 5
  and 7.
- [ ] **Step 2:** README: history (policy, window, reading the past, restore, purge), scopes, the
  CLI commands, `jobs.object_delete_interval_secs`, `limits.history.max_restore_files`.
- [ ] **Step 3:** `grep -rn -i "snapshot" README.md AGENTS.md docs/glossary.md docs/specs/2026-10-2*.md docs/specs/2026-11-06-mindmount-cli-design.md crates/ docker/`
  → only hits about database read snapshots (`tenant_read_tx`), none about file history.
- [ ] **Step 4: Commit** `docs: file history in the server spec, README and CLI spec`.

---

### Task 16: Full suite, query plans and the speed check

**Files:** none changed unless a check fails; results go in the PR.

- [ ] **Step 1:** In the background: `timeout 3600 cargo test --workspace` → PASS. Report counts.
- [ ] **Step 2:** `timeout 2400 cargo test -p mindmount-server --test query_plans` → PASS.
- [ ] **Step 3: Unversioned run.** In the background, nothing else on the box:
  `timeout 3600 docker/mount-bench/run.sh --profile cloud-like`. The cap is about three times
  the speed-fast run's length; a run that reaches it is itself a miss to report, not something to
  wait longer for. Expected: exit 0 and a run folder under `target/bench/`.
- [ ] **Step 4: Versioned run**, after Step 3 ends:
  `timeout 3600 docker/mount-bench/run.sh --profile cloud-like --versioned` → exit 0.
- [ ] **Step 5: Compare.** `docker/mount-bench/run.sh compare /home/ubuntu/projects/agent-fs/.worktrees/speed-fast/target/bench/20261113T082225Z <Step 3 folder>`
  and `compare <Step 3 folder> <Step 4 folder>`. A step is a miss when it is more than 10% slower,
  or more than 1 s slower for a step under 10 s, than the speed-fast run; for each miss compare
  its requests per route with that run (the counts should match) to tell noise from cause.
  Versioned steps are gated at 5×/10× local disk (spec "Done when") and reported against the
  unversioned step. Each miss gets an issue draft in the PR (where the time goes); a miss does
  not hold the PR. No remote-mount run.
