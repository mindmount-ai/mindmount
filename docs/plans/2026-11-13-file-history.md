# File history and storage Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Per-file and per-folder history in folders whose policy turns it on (versions,
point-in-time reads, restores, purge), on a storage model where every content has one owner and
S3 objects are deleted only through a delete queue.

**Architecture:** `nodes` owns the live content (`object_key` replaces `blob_sha256`). In a
versioned folder each change adds a `versions` row; the newest version borrows the live content,
and the hand-over moves the old content to it when the file changes. Pending uploads and the
delete queue replace `blobs` and both sweeps. History is read by path and moment (`?at=`).

**Tech Stack:** Rust (axum, sqlx, object_store), Postgres 17 with row-level security, S3
(RustFS in tests), clap, `similar` (new, CLI only), `rand` (already a server dependency).

**Spec:** `docs/specs/2026-11-13-file-history.md` (issue #49). Read it before any task; section
numbers below ("spec 5") refer to it. Scope: `docs/product/initiatives/4-file-history.md`
(git-ignored, in the main checkout).

## Global Constraints

- Run every command from the worktree root `/home/ubuntu/projects/agent-fs/.worktrees/file-history`.
- **Box: 2 vCPU, 7 GB, arm64.** One `cargo` build or test run at a time across you and all
  your subagents; reviewers only read. Never wait with a `pgrep -f` loop; use background runs
  and their completion notice.
- Clean break, no compat code: no aliases, fallbacks, old-field readers or data migration.
- Schema changes go in one new migration `migrations/0008_file_history.sql`; never edit 0001–0007.
- Unversioned folders must not get slower: an unversioned save of an inline file runs **no**
  statement it does not run today; the write path reads `object_key` and `history_change_id` in
  the `FOR UPDATE` it already runs (`locked_version`).
- One owner per content (spec 1). Every content removal goes through the one hand-over function
  in `crates/mindmount-server/src/store/versions.rs`; no other code queues a key or copies a
  version's content.
- Database clock everywhere (`now()`), never the server's clock, for merge, expiry, grace, leases.
- Constants (spec 3): `UPLOAD_HEARTBEAT` 60 s, `UPLOAD_STALE_AFTER` 15 min, `DELETE_CLAIM_LEASE`
  5 min, `OBJECT_DELETE_GRACE` 1 h (the grace is `max(OBJECT_DELETE_GRACE, limits.presign_ttl)`),
  delete backoff doubling from 1 min capped at 1 h, worker and expiry batches of 1,000.
- Config: remove `jobs.unreferenced_grace_secs`, `jobs.orphan_grace_secs`,
  `jobs.orphan_sweep_interval_secs`, tenant settings `snapshot_retention_days`,
  `snapshot_keep_last`; add `jobs.object_delete_interval_secs` (default 60) and
  `limits.history.max_restore_files` (default 1,000).
- Window 1–365 days, default 30. Turn-on cap and purge cap: `limits.max_subtree_nodes`.
- Scopes: `fs:history`; `fs:versions` implies `fs:history`; `fs:admin` implies both.
- Words: plain English or `docs/glossary.md` terms; never item codes. Glossary terms are added
  **in the task that introduces their code** (named in each task), not before.
- Repo rules in `AGENTS.md`: one `tests/it` binary per crate (add modules), stage by explicit path
  (never `git add -A`), commit messages `type(scope): what changed` ending with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No push.
- Per task: the focused tests while building, then the whole `it` binary of each crate changed
  (`cargo test -p <crate> --test it`), `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`.
  When SQL changed: `cargo test -p mindmount-server --test query_plans` once at the end of the
  task. `cargo test -p mindmount-server --test openapi` when a route or wire type changed.

## Review Focus

Inputs the spec implies that a person will hit and no rule test names directly; each has its
test in the owning task.

1. **A large file saved twice with the same bytes in a versioned folder** — the borrowing
   version still resolves and the replaced object is queued, not leaked or lost (Task 4,
   `same_hash_save_queues_the_old_object_and_keeps_the_version`).
2. **A rename followed by a bad save, then a read at the moment after the rename** — returns the
   good content (Task 5, `a_read_after_a_rename_returns_the_content_then`).
3. **Turning history off and on again on a folder** — versions from the first on-period are
   still readable by `?at=`, and a folder view of the off period is refused, never partial
   (Task 8, `views_of_an_off_period_are_refused_and_older_reads_work`).
4. **A restore of a deleted large file while the delete grace is still running** — the restore
   copies from the version's own object, which the delete did not queue (Task 9,
   `restoring_a_deleted_large_file_copies_the_versions_object`).
5. **A purge of a folder a file only passed through** — the file's older versions keep their
   content (Task 11, `purge_by_path_keeps_content_of_older_versions`).

---

## File Structure

New server modules:

- `crates/mindmount-server/src/store/versions.rs` — the hand-over, new-version insert, merge
  decision, resume/baseline, the version read rule. The only code that moves version content.
- `crates/mindmount-server/src/store/history_policy.rs` — `HistoryPolicy`, the effective-policy
  comparison that sets `history_since`/`history_until`, the "newly versioned files" set.
- `crates/mindmount-server/src/store/at.rs` — `At` (change id or timestamp), its resolution to a
  change id, and the answering-version lookup used by files, stat, list and restore.
- `crates/mindmount-server/src/store/restore.rs` — file and folder restore (replaces the restore
  half of `store/history.rs`).
- `crates/mindmount-server/src/store/purge.rs` — purge.
- `crates/mindmount-server/src/store/object_queue.rs` — pending-upload rows and their heartbeat,
  queue inserts, the delete worker.
- `crates/mindmount-server/src/expiry.rs` — the expiry pass and gauges (called by `jobs.rs`).

Changed: `store/write.rs`, `store/edit.rs`, `store/files.rs`, `store/moves.rs`,
`store/folders.rs`, `store/batch/bulk.rs`, `store/anchors.rs`, `store/resolver.rs`,
`store/node.rs`, `store/history.rs` (keeps `list_changes`, the version list), `store/settings.rs`,
`tenancy.rs`, `config.rs`, `jobs.rs`, `ingest.rs`, `blobs/{mod,s3}.rs`, `auth/mod.rs`,
`api/{files,browse,history,admin,mod}.rs`, proto `api.rs`/`wire.rs`/`ids.rs`, client
`endpoints/{files,history,admin}.rs`, CLI `commands/{history,admin,cat,mod}.rs`.

Removed: `store/blob_rows.rs`, the sweeps in `jobs.rs`, `SnapshotPolicy`, `snapshots`/`blobs`.

Tests (server `tests/it/`): new folder module `history/` (`mod.rs`, `invariant.rs`, `clock.rs`,
`policy.rs`, `write.rs`, `moves.rs`, `expiry.rs`, `access.rs`, `at.rs`, `restore.rs`,
`purge.rs`, `random.rs`) replacing `history.rs`; `object_queue.rs` new; `blobs.rs`, `jobs.rs`,
`settings.rs`, `schema.rs`, `edit.rs`, `batch.rs`, `scopes.rs` changed. `tests/query_plans.rs`
gains five plans.

---

### Task 1: Benchmark switch `--versioned`

**Files:**
- Modify: `docker/mount-bench/run.sh`, `docker/mount-bench/README.md`
- Modify: `docker/mount-bench/suite/report.mjs` (the header line), `compare.mjs` only if it
  prints header fields

**Interfaces:**
- Produces: `run.sh [--smoke] [--profile NAME] [--versioned]`. Header field `"versioned": true|false`.

The anchor route does not take `history` until Task 4, so this task only adds the switch and
the call; it is exercised for real in Task 15.

- [ ] **Step 1:** In `run.sh` argument parsing add `--versioned) versioned=true; shift ;;` and
  record `versioned` in `header.json`. In `measure_profile`, after `reset_database` and before
  `run_suite`, when `versioned` is true call (from the runner, like the readiness wait, against
  `http://mindmount:7070`, open mode, no headers = root):
  `PUT /v1/anchors {"path": "/<profile>", "history": "on", "window_days": 30}` and fail the
  set-up (`fail`) on a non-2xx answer. `/<profile>` is the server path of `BENCH_ROOT=/share/fs/<profile>`.
- [ ] **Step 2:** `report.md` header gets a line `- History: on (30 days) in the measured folder`
  or `- History: off`. `compare` prints both runs' history line.
- [ ] **Step 3:** README: document `--versioned` beside `--profile`.
- [ ] **Step 4:** `bash -n docker/mount-bench/run.sh` → no output. `run.sh --bogus` → exit 2 with usage.
- [ ] **Step 5: Commit** `test(mount-bench): --versioned runs the suite in a folder with history on`.

---

### Task 2: Schema and the clean break (nodes own their objects)

**Files:**
- Create: `migrations/0008_file_history.sql`
- Delete: `crates/mindmount-server/src/store/blob_rows.rs`
- Modify: `store/write.rs`, `store/edit.rs` (read path only), `store/files.rs`, `store/node.rs`,
  `store/resolver.rs`, `store/anchors.rs`, `store/acl.rs`, `store/links.rs`, `store/batch/bulk.rs`,
  `store/batch/read.rs`, `store/history.rs`, `api/files.rs`, `api/history.rs`, `api/admin.rs`,
  `api/mod.rs`, `jobs.rs`, `config.rs`, `tenancy.rs`, `store/settings.rs`, `blobs/mod.rs`,
  `blobs/s3.rs`, `openapi.rs`, proto `api.rs`, `wire.rs`, client `endpoints/history.rs`,
  `endpoints/files.rs`, `endpoints/admin.rs`, CLI `commands/history.rs`, `commands/admin.rs`,
  `commands/cat.rs`, `commands/settings.rs`
- Test: `tests/it/{schema,blobs,jobs,settings,history,files_read,anchors}.rs`, `tests/query_plans.rs`
- Modify: `docs/glossary.md` ("Blob", "Read rule", "Sweep", "Retention", "Snapshot", "Tenant settings", "Upload rule", "Anchor", "Admin")

**Interfaces:**
- Produces: `nodes.object_key`, `nodes.history_change_id`, `nodes.history`,
  `nodes.history_window_days`, `nodes.history_since`, `nodes.history_until`; tables `versions`,
  `object_uploads`, `object_deletes` exactly as spec 2 (with `kind`, `path`, `superseded_by`,
  `expires_at`, no `superseded_at`); `changes.op` accepts `purge`.
- Produces: `NodeRow { object_key: Option<BlobKey>, history_change_id: Option<ChangeId>, history: HistoryFlag, .. }`
  where `enum HistoryFlag { Inherit, On { window_days: u16, since: DateTime<Utc> }, Off { until: Option<DateTime<Utc>>, since: Option<DateTime<Utc>> } }`
  replaces `SnapshotPolicy` in `store/node.rs`.
- Produces: `object_queue::queue_delete(conn, tenant, keys: &[&BlobKey], grace: Duration) -> AppResult<()>`
  (one `INSERT ... ON CONFLICT DO NOTHING`, `next_attempt_at = now() + grace`) and
  `object_queue::delete_grace(config: &Config) -> Duration` (`max(OBJECT_DELETE_GRACE, limits.presign_ttl)`).
  Task 3 adds the worker.
- Produces: `locked_file(conn, tenant, id) -> AppResult<LockedFile>` in `store/node.rs`,
  replacing `locked_version`: `struct LockedFile { version: Version, object_key: Option<BlobKey>, history_change_id: Option<ChangeId> }`,
  one `SELECT version, object_key, history_change_id ... FOR UPDATE`.

This task removes snapshots and the old history routes; `/v1/changes` stays (still `fs:read`
until Task 7). `/v1/versions`, `/v1/restore`, `?at_change=`, the `log`-independent CLI
commands `versions`, `restore`, `cat --at`, and `anchor set --snapshots` are deleted here and
come back in their new shape in Tasks 4–12.

- [ ] **Step 1: Write the failing schema test** in `tests/it/schema.rs`:
  `the_history_schema_has_owned_objects_and_no_shared_blobs` — asserts (via `owner_sql`
  queries on `information_schema`/`pg_class`): no `blobs`, no `snapshots`, no
  `nodes.blob_sha256`, no `nodes.snapshots`; `nodes.object_key`, `nodes.history_change_id`
  exist; `versions`, `object_uploads`, `object_deletes` exist with row-level security enabled
  and 32 partitions each; inserting a `versions` row with `kind = 'delete'` and non-null
  `content` fails the check; a `changes` row with `op = 'purge'` inserts.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it schema::` → FAIL.
- [ ] **Step 3: Write `migrations/0008_file_history.sql`** per spec 2. Drop order: `snapshots`,
  then the `nodes` checks naming `blob_sha256`/`snapshots`, then `nodes.blob_sha256`, then
  `blobs`. Recreate the 0005 storage checks with `object_key`; recreate the shape checks with
  `history`; add the policy check `history IS NOT TRUE OR (history_window_days BETWEEN 1 AND 365 AND history_since IS NOT NULL)`.
  Partition, RLS, and grants as in 0004's `DO` block. Header comment states: clean break, no
  data kept (no installs).
- [ ] **Step 4: Remove snapshots and blobs from the code.** `write.rs`: `store_content` sets
  `object_key` from `Stored::Blob(key)` (no claim, no orphan); `WriteOutcome.orphaned_upload`
  and `delete_orphaned_upload` go; `upsert_node` writes `object_key`; replaced content: if the
  old `object_key` is set, `queue_delete` it in the same transaction (this is the hand-over's
  NULL branch; Task 4 moves it into `versions::hand_over`). `files.rs` delete: same for the
  deleted row's key; `folders.rs` delete-folder and `batch/bulk.rs` deletes and updates: collect
  old keys and queue them in one insert. Reads (`api/files.rs`, `batch/read.rs`, `edit.rs`
  `read_text`): the key comes from `nodes.object_key`. Delete `record_snapshot(s)`,
  `SnapshotRecord`, `keeps_snapshots`, `SnapshotPolicy`, `touch_snapshot_blob`, `SNAPSHOT_SQL`,
  `VERSIONS_SQL`, `list_versions`, `restore`, the `VERSIONS`/`RESTORE` routes and the
  `at_change` read path, `PRUNE_SNAPSHOTS_SQL`, both sweeps and the `orphan_sweep` job,
  `BlobStore::list_older_than`, `tenant_blob_prefix`, and the removed config and tenant
  settings. `PutAnchorRequest` loses `snapshots` (Task 4 adds `history`); `put_anchor` with no
  policy just creates the anchor. Proto: delete `VersionEntry`, `VersionsResponse`,
  `RestoreRequest`, `VersionsQuery`, `at_change` fields; `ChangeEntry.has_snapshot` goes.
  Client and CLI: delete the matching calls and commands.
- [ ] **Step 5: Update tests.** `tests/it/blobs.rs`: an S3-sized `PUT` stores `nodes.object_key`;
  overwriting it adds one `object_deletes` row for the old key with `next_attempt_at` ≥ now + 1 h
  (`overwriting_a_large_file_queues_its_old_object`); deleting it does the same
  (`deleting_a_large_file_queues_its_object`); two uploads of the same bytes are two objects
  (`identical_uploads_are_separate_objects`); an inline overwrite adds no queue row
  (`an_inline_overwrite_queues_nothing`). Delete the sweep tests in `jobs.rs` and the snapshot
  tests in `history.rs` (keep the `/v1/changes` tests), snapshot settings tests in
  `settings.rs`, and `at_change` tests in `files_read.rs`. `query_plans.rs`: drop the sweep
  and snapshot plans.
- [ ] **Step 6:** Glossary: rewrite "Blob" (content in S3, one object per stored content, owned by
  one row; no sharing by hash); "Read rule" (`object_key` replaces "the blob"); "Upload rule"
  (no restore sentence); "Tenant settings", "Anchor", "Admin" (no snapshot words); remove
  "Snapshot", "Sweep", "Retention", and the snapshot sentence of "Change" and "Restore" (the
  "Restore" entry is rewritten in Task 9).
- [ ] **Step 7:** Run `cargo test -p mindmount-server --test it`, `-p mindmount-cli`, `-p mindmount-client`,
  `--test query_plans`, `--test openapi` → PASS; fmt; clippy; the CLI dependency check from AGENTS.md.
- [ ] **Step 8: Commit** `feat(server)!: files own their S3 objects; snapshots, blobs and sweeps go`.

---

### Task 3: Pending uploads and the delete worker

**Files:**
- Create: `crates/mindmount-server/src/store/object_queue.rs` (extend from Task 2)
- Modify: `ingest.rs`, `store/write.rs`, `store/edit.rs`, `api/files.rs` (`put_file`), `jobs.rs`,
  `config.rs`, `blobs/mod.rs`, `blobs/s3.rs`, `telemetry.rs` (failure counter name)
- Test: `tests/it/object_queue.rs` (new module), `tests/it/edit.rs`, `tests/it/jobs.rs`
- Modify: `docs/glossary.md` (add "Pending upload", "Delete queue")

**Interfaces:**
- Consumes: `queue_delete`, `delete_grace` (Task 2).
- Produces:
  - `object_queue::register_upload(db: &Db, tenant, key: &BlobKey) -> AppResult<UploadGuard>`;
    `UploadGuard` runs the heartbeat task (`UPDATE object_uploads SET heartbeat_at = now()` every
    `UPLOAD_HEARTBEAT`) until dropped or `finish`ed; on drop without `adopted()` it moves the key
    to `object_deletes` (spawned small transaction).
  - `object_queue::adopt_upload(conn, tenant, key) -> AppResult<()>`: `DELETE ... RETURNING`;
    no row → `AppError::unavailable("the upload expired before its write committed; retry")`.
  - `BlobStore::copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError>` and
    `BlobStore::delete_many(&self, keys: &[BlobKey]) -> Vec<(BlobKey, Result<(), BlobError>)>`
    (not found = `Ok`).
  - `jobs` job `object_deletes` (interval `jobs.object_delete_interval_secs`):
    `object_queue::run_delete_pass(state) -> AppResult<DeletePass { deleted, failed, stale_uploads }>`.
  - `Ingested` keeps the `UploadGuard` for a `Stored::Blob` (field `upload: Option<UploadGuard>`),
    so every caller holds the heartbeat until its write ends.

- [ ] **Step 1: Failing tests** in `tests/it/object_queue.rs`:
  - `a_large_put_registers_and_adopts_its_upload` — after a large `PUT`, `object_uploads` is
    empty and `nodes.object_key` is set.
  - `a_refused_large_put_queues_its_upload` — a large `PUT` with a failing `If-Match` leaves no
    `object_uploads` row and one `object_deletes` row for the new key.
  - `a_write_whose_upload_was_queued_fails_and_stores_nothing` — use the test hook below to
    pause between ingest and commit, move the row to the queue with `owner_sql`, resume: the
    answer is 503 `unavailable`, the node is unchanged.
  - `a_stale_upload_is_queued_by_the_worker` — insert an `object_uploads` row with
    `heartbeat_at = now() - interval '16 minutes'`; run the pass; the row is in `object_deletes`.
  - `the_worker_waits_for_the_grace_then_deletes` — queue a real object; a pass leaves it; shift
    `next_attempt_at` back (clock helper `history::clock::shift_queue`); a pass deletes object
    and row.
  - `a_missing_object_counts_as_deleted` and
    `a_failed_delete_backs_off_and_counts` (fault-inject S3 with a `BlobStore` wrapper in
    the test that fails `delete_many` for one key: `attempts = 1`,
    `next_attempt_at ≈ now() + 1 min`, `mindmount_object_delete_failures_total` incremented).
  - `a_claimed_batch_is_not_claimed_twice` — two passes started together delete each key once
    (lease).
  The pause hook: none in the server. Use `TestApp::spawn_with` and a `BlobStore` wrapper whose
  `finish` waits on a test channel; the commit follows `finish`.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it object_queue::` → FAIL.
- [ ] **Step 3: Implement** `register_upload`/`UploadGuard` (connection from the pool, before any
  locked transaction; `ingest` calls it right before `start_upload`), `adopt_upload` (called in
  `upsert_node`'s transaction when content is `Stored::Blob`, before the node write),
  `copy`/`delete_many` in `S3BlobStore` (object_store `copy` and `delete_stream`), the worker
  (claim: `UPDATE object_deletes SET next_attempt_at = now() + DELETE_CLAIM_LEASE WHERE (tenant_id, object_key) IN (SELECT ... WHERE next_attempt_at <= now() LIMIT 1000 FOR UPDATE SKIP LOCKED) RETURNING object_key, attempts`, commit;
  `delete_many`; then one transaction deletes done rows and sets backoff
  `next_attempt_at = now() + least(1 h, 1 min * 2^attempts)`, `attempts = attempts + 1` on
  failed ones; stale uploads: `DELETE FROM object_uploads WHERE heartbeat_at < now() - UPLOAD_STALE_AFTER RETURNING object_key` then `queue_delete` in the same transaction).
- [ ] **Step 4: Edit outside the lock** (spec 3): `edit_file` computes the result in the locked
  transaction; if `ingest` would go to S3 (result over the tenant's inline limit), return a
  `BufferedCommit::OverInlineLimit`-like answer, upload with no transaction open, then commit
  with `commit_write` and `Precondition::IfMatch { node_id, version }` from the first read.
  Test in `tests/it/edit.rs`: `editing_a_large_text_file_uploads_outside_the_lock` — a large
  text file edit succeeds, `object_uploads` is empty after, and the old key is queued; and
  `a_large_edit_racing_a_write_answers_version_conflict`.
- [ ] **Step 5:** Run the module tests → PASS; then the whole server `it` binary.
- [ ] **Step 6:** Glossary: "Pending upload" (an S3 upload in progress, registered before its
  first byte so that an upload that never commits is found and deleted without listing the
  bucket) and "Delete queue" (S3 keys whose last owner is gone, deleted by a background job
  after a grace period).
- [ ] **Step 7:** fmt, clippy, `--test query_plans` (the claim plan: add
  `delete_worker_claim_uses_the_due_index` asserting `object_deletes_due` in the plan).
- [ ] **Step 8: Commit** `feat(server): pending uploads and a delete queue replace the sweeps`.

---

### Task 4: History policy and versions on single-file writes

**Files:**
- Create: `store/versions.rs`, `store/history_policy.rs`
- Create tests: `tests/it/history/{mod,invariant,clock,policy,write}.rs` (and `main.rs`
  `mod history;`)
- Modify: `store/write.rs`, `store/files.rs`, `store/edit.rs`, `store/resolver.rs`,
  `store/anchors.rs`, `store/node.rs`, `api/admin.rs`, proto `api.rs` (`PutAnchorRequest`),
  `docs/glossary.md`

**Interfaces:**
- Consumes: `LockedFile` (Task 2), `queue_delete` (Task 2).
- Produces (in `store/versions.rs`):
  - `enum VersionKind { Save, Create, Restore, Move, Delete, Baseline }` (`sqlx::Type`, text).
  - `enum Leaving { Replaced, MergedAway, Deleted }`.
  - `async fn hand_over(conn, tenant, node: NodeId, locked: &LockedFile, leaving: Leaving, ending_change: ChangeId, grace: Duration) -> AppResult<()>` —
    the one rule (spec 5): `MergedAway` always drops; `history_change_id` NULL drops; else moves
    inline bytes (`UPDATE versions v SET content = coalesce(n.content_bytes, convert_to(n.content_text,'UTF8')) FROM nodes n ...`)
    or the key, sets `superseded_by = ending_change`, `expires_at = now() + window` if unset,
    and `nodes.history_change_id = NULL`; zero rows updated → drop.
  - `async fn record_version(conn, tenant, new: NewVersion<'_>) -> AppResult<()>` — one statement
    (CTE): supersede the node's previous newest version if unset (`superseded_by = new.change_id`,
    `expires_at = now() + its window`), insert the new row, set `nodes.history_change_id` (not for
    `Delete`). `struct NewVersion<'a> { change_id, node_id, path: &'a FsPath, kind: VersionKind, sha: Option<Sha256>, size: Option<i64>, policy: &'a HistoryPolicy, ends_at_start: bool }`
    (`ends_at_start` for delete and move-out: `superseded_by = change_id`, `expires_at = now() + window`).
  - `async fn try_merge(conn, tenant, locked: &LockedFile, actor: &str, sha, size) -> AppResult<bool>` —
    the merge condition of spec 5 in one `UPDATE ... WHERE ... RETURNING`; true means merged.
- Produces (in `store/history_policy.rs`):
  - `struct HistoryPolicy { anchor_id: NodeId, window_days: u16, since: DateTime<Utc> }`;
    `Resolved.history: Option<HistoryPolicy>` replaces `keeps_snapshots`.
  - `async fn apply_policy_change(conn, tenant, anchor: &NodeRow, new: HistoryFlag, actor) -> AppResult<PolicyChange>` —
    computes the effective policy before/after for the anchor's subtree, sets `history_since`
    (not on → on: `now()`; override under an on ancestor: the inherited `since`) and
    `history_until` (on → not on), runs resumes, baselines and pointer update for newly
    versioned files (cap `max_subtree_nodes` → `too_large` "turn history on per subfolder"),
    and the window `UPDATE` (Task 6 adds `expires_at` recomputation from the superseding change's
    `created_at`; write it here already).
- Produces (wire): `PutAnchorRequest { path, history: Option<HistorySetting>, window_days: Option<u16> }`
  with `enum HistorySetting { On, Off }` serialized `"on"`/`"off"`; `null` inherits. `put_anchor`
  and `delete_anchor` call `apply_policy_change`.
- Produces (test support, `tests/it/history/`): `invariant::check(app: &TestApp, model: Option<&Model>)`,
  `clock::age(app, minutes: i64)` (shifts `changes.created_at`, `versions.updated_at`,
  `versions.expires_at`, `nodes.history_since/until`, `object_deletes.next_attempt_at`,
  `object_uploads.heartbeat_at` back, as the owner role), `policy::history_on(app, path, days)`.

The write paths covered here: `PUT`, append, edit, single-file delete, metadata (no version).
Moves, batch and folder delete come in Task 5.

- [ ] **Step 1: The invariant checker first** (`tests/it/history/invariant.rs`), per spec
  "Testing": for every version not expired, it resolves (own `content`; own `object_key`
  exists in RustFS via the app's `BlobStore`; else the next version of the node; else the live
  node if newest) and delete versions have no content; every `object_key` in `nodes`,
  `versions`, `object_uploads`, `object_deletes` appears once across all four; no queued key is
  a node's or a version's; every live file whose resolved policy is on has `history_change_id`
  naming a version whose `superseded_by` is NULL. With a `Model`, every `(path, at) → bytes` it
  holds is read through the API (Task 8 wires reads; until then the model part is skipped).
- [ ] **Step 2: Failing rule tests** (`tests/it/history/write.rs` and `policy.rs`), each calling
  `invariant::check` after every step:
  - `turning_history_on_makes_a_baseline_for_each_file` — 3 files, turn on: 3 versions of kind
    `baseline`, keyed by each file's newest change, each node's pointer set; `history_since` set.
  - `turning_on_over_the_cap_is_too_large` — `max_subtree_nodes = 2` via `spawn_with`, 3 files →
    413/`too_large`, nothing changed.
  - `inherit_or_removal_of_an_off_anchor_versions_its_files` — `/d` on, `/d/x` off with a file,
    then `history: null` on `/d/x` → the file gets a baseline; same with `DELETE /v1/anchors`.
  - `an_override_under_an_on_folder_keeps_its_history_start` — `/d` on; later `/d/x` on with 7
    days → `/d/x.history_since` equals `/d.history_since`.
  - `turning_off_sets_history_until_and_inherit_under_an_unset_parent_counts_as_off`.
  - `a_save_hands_the_old_content_to_the_newest_version` — inline and large; old version owns
    the old bytes/key, new version borrows, `superseded_by` = the save's change id.
  - `saves_by_one_actor_in_one_minute_merge` / `another_actor_or_the_next_minute_starts_a_version`
    (use `clock::age(app, 1)` between saves) / `a_save_never_merges_into_a_create_restore_or_baseline`
    / `after_history_is_turned_off_saves_never_merge`.
  - `same_hash_save_queues_the_old_object_and_keeps_the_version` (Review Focus 1).
  - `a_delete_hands_over_and_writes_a_delete_version`.
  - `an_unversioned_save_runs_no_versions_statement` — with `pg_stat_statements` unavailable,
    assert instead that `versions` stays empty and `nodes.history_change_id` is NULL for files
    in a folder never versioned (the statement count is guaranteed by code review: the only
    calls into `versions.rs` are behind `locked.history_change_id.is_some() || resolved.history.is_some()`).
- [ ] **Step 3:** Run `cargo test -p mindmount-server --test it history::` → FAIL.
- [ ] **Step 4: Implement** in the order: `HistoryFlag`/`HistoryPolicy` and the resolver
  (nearest anchor with a set flag; `On` → `Some(policy)`); `apply_policy_change`; `versions.rs`;
  then `write_locked`: for an existing file, when `locked.history_change_id.is_some() || resolved.history.is_some()`,
  call `record_change` **before** `upsert_node` (spec 5 "Statements and their order"), then
  `try_merge` (if versioned now) or `hand_over(Replaced)`, then `upsert_node`, then
  `record_version(Save | Restore)` unless merged or same hash; for a create, after the insert,
  `record_version(Create)`. Same hash: `hand_over(MergedAway)` (drops, version keeps borrowing).
  Otherwise the existing order stays. `delete_file_locked`: `hand_over(Deleted)` then, if
  versioned, `record_version(Delete, ends_at_start)`. The append and edit paths go through
  `write_locked` and inherit this.
- [ ] **Step 5:** Run the history module, then the whole server `it` binary → PASS.
- [ ] **Step 6:** Glossary: "Version" (rewritten: a stored state of a file in its history, made by
  each change in a folder whose history is on), "Version number" (the counter the ETag names;
  the old "Version" text), "History policy", "History window", "History start", "Baseline",
  "Hand-over" (with "borrow").
- [ ] **Step 7:** fmt, clippy, openapi test.
- [ ] **Step 8: Commit** `feat(server): history policy and versions on single-file writes`.

---

### Task 5: Versions on moves, folder deletes and batches

**Files:**
- Modify: `store/moves.rs`, `store/folders.rs`, `store/batch/bulk.rs`, `store/versions.rs`
  (bulk forms)
- Test: `tests/it/history/moves.rs`, `tests/it/batch.rs`

**Interfaces:**
- Consumes: Task 4's `versions.rs` and `HistoryPolicy`.
- Produces: `versions::record_versions(conn, tenant, rows: &[NewVersion<'_>])` and
  `versions::hand_over_many(conn, tenant, items: &[(NodeId, &LockedFile, Leaving, ChangeId)])`,
  one statement each (unnest), with the same rules as the single forms.

- [ ] **Step 1: Failing tests** (each with `invariant::check` after every step):
  - `a_read_after_a_rename_returns_the_content_then` — save v1 (good), rename, save (bad); the
    move version's resolved bytes are v1's (Review Focus 2; through the API in Task 8, here by
    the checker's resolve).
  - `moving_out_ends_history_and_the_next_save_hands_over`.
  - `moving_in_writes_a_move_version_that_borrows`.
  - `a_moved_out_file_whose_folder_turns_on_is_resumed` and
    `…_with_a_metadata_change_since_gets_a_baseline`.
  - `a_folder_move_writes_one_version_per_file_with_its_destination_policy` — including a
    nested anchor moving with the subtree.
  - `a_folder_delete_writes_delete_versions`.
  - `a_batch_follows_the_single_write_rules` (`tests/it/batch.rs`) — a batch with a create, an
    overwrite, a same-minute second overwrite (merge), a delete, in a versioned folder; versions
    equal what single requests produce (compare with the same sequence sent singly).
  - `a_batch_in_an_unversioned_folder_writes_no_versions`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement.** Moves: per moved file compute source policy and destination policy
  (destination resolved with the moved anchors), then kind `Move` with: within (no own
  content), in (borrows), out (`ends_at_start`, source policy); pointer to the new version. One
  `record_versions` per move request. Folder delete: `hand_over_many(Deleted)` then
  `record_versions(Delete)`. Batch (spec 5): the change rows of items that hand over or merge
  first (a second `record_changes` call only when such items exist), then `hand_over_many`,
  the node writes, the remaining change rows, `record_versions`, one pointer `UPDATE nodes`,
  one `queue_delete`.
- [ ] **Step 4:** Run the module, then the whole server `it` binary → PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(server): versions on moves, folder deletes and batches`.

---

### Task 6: Expiry, window changes, anchors listing and gauges

**Files:**
- Create: `crates/mindmount-server/src/expiry.rs`
- Modify: `jobs.rs`, `store/history_policy.rs`, `store/anchors.rs`, `api/admin.rs`, `api/mod.rs`,
  proto `api.rs`, `wire.rs` (`AnchorsQuery`, `AnchorEntry`, `AnchorsResponse`), `telemetry.rs`
- Test: `tests/it/history/expiry.rs`, `tests/it/anchors.rs`, `tests/query_plans.rs`

**Interfaces:**
- Produces: `expiry::run_expiry_pass(state, tenant) -> AppResult<ExpiryPass { removed, bytes_queued }>`
  called by `run_for_tenant` before the idempotency prune; gauges `mindmount_history_versions`
  and `mindmount_history_bytes`, label `tenant` only.
- Produces: `GET /v1/anchors?path=&cursor=&limit=` (`fs:admin`) → `AnchorsResponse { anchors: Vec<AnchorEntry>, next_cursor: Option<FsPath> }`,
  `AnchorEntry { path, history: Option<HistorySetting>, window_days: Option<u16>, history_since, history_until, versions: u64, bytes_inline: u64, bytes_object: u64 }`.

- [ ] **Step 1: Failing tests:**
  - `expired_versions_go_and_their_objects_are_queued` — save large twice, `clock::age` past the
    window; the pass removes the old version and queues its key; the live version stays.
  - `the_version_current_at_the_window_start_is_kept`.
  - `a_newer_version_expiring_first_hands_content_back` — file in `/a` (90 days), moved to `/b`
    (1 day), saved; age 2 days: the `/b` version that owned content expires and the `/a`
    version that read from it now owns it.
  - `a_moved_out_files_pointer_moves_back_when_its_version_expires`.
  - `expiry_skips_a_node_a_writer_holds` — hold a node lock in an owner transaction; the pass
    finishes without waiting and removes that node's versions on the next pass.
  - `shrinking_the_window_applies_at_the_next_pass` and `growing_keeps_what_is_left`.
  - `anchors_lists_policy_and_history_size` and `anchors_needs_admin`.
  - `query_plans`: `expiry_pass_uses_the_expiry_index`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** the pass per spec 6: per tenant, loop: select up to 1,000 versions with
  `expires_at < now()` ordered by `expires_at`; lock their nodes `FOR UPDATE SKIP LOCKED`; lock
  the versions of locked nodes; for each, hand back per spec 6 (through `versions.rs`; add
  `versions::release(conn, tenant, version) -> AppResult<()>` there, the only expiry/purge entry
  point), delete, pointer fix; commit per batch. Gauges from one `count(*)`,
  `sum(octet_length(content))`, and `sum(size_bytes) FILTER (WHERE object_key IS NOT NULL)` per tenant.
- [ ] **Step 4:** Run the module, the whole server `it` binary, `--test query_plans`, `--test openapi` → PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(server): history expiry, window changes and the anchors listing`.

---

### Task 7: Scopes and history access

**Files:**
- Modify: `auth/mod.rs`, `auth/jwt.rs` (scope parsing tests), `auth/open.rs` (doc only),
  `api/extract.rs` (`HistoryScope`, `VersionsScope` extractors), `api/history.rs`,
  `store/history.rs`, proto `api.rs`/`wire.rs` (new `VersionEntry`, `VersionsResponse`,
  `VersionsQuery`), `bin/mindmount-server/token.rs` (scope help)
- Test: `tests/it/scopes.rs`, `tests/it/history/access.rs`

**Interfaces:**
- Produces: `Scopes { read, write, admin, history, versions }`; `Caller::require_history()`
  (history || versions || admin), `Caller::require_versions()` (versions || admin).
- Produces: `GET /v1/versions?path=|node_id=&cursor=&limit=` (`fs:history`) →
  `VersionsResponse { node_id, versions: Vec<VersionEntry>, next_cursor }`,
  `VersionEntry { change_id, kind, op, path, created_at, updated_at, actor, size_bytes: Option<i64>, content_sha256: Option<String>, has_content: bool }`.
- Produces: `store::history::visible_versions_filter` — SQL fragment binding the caller's readable
  carriers, checking both the path's current carrier (deepest existing node on `versions.path`'s
  chain) and the start change's `acl_node_id` (spec 7). Used by Tasks 8–11.

- [ ] **Step 1: Failing tests:** `fs_read_alone_sees_no_history` (403 on `/v1/changes`,
  `/v1/versions`); `fs_versions_implies_fs_history`; `admin_implies_both`;
  `versions_follow_renames_newest_first`; `versions_of_a_deleted_file_by_node_id`;
  `a_version_whose_recorded_carrier_is_hidden_is_left_out` (file is its own carrier, deleted;
  a reader of the folder gets 404 by node id); `a_version_hidden_by_the_current_carrier_is_left_out`;
  `token_paths_apply_to_versions_for_admins_too`; `purge_rows_are_admin_only` (insert a `purge`
  change via `owner_sql` until Task 11).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** the scopes, the extractors, `/v1/changes` on `HistoryScope`, and the
  version list with the both-carriers filter in SQL (the "deepest existing node on the chain"
  as a `LATERAL` over the ancestor paths, which Rust computes and binds as an array per page,
  never as an SQL expression on a column — RLS index rule in `write.rs` `nodes_below`).
- [ ] **Step 4:** Run the modules, the whole server `it` binary, `--test openapi`; fmt, clippy.
- [ ] **Step 5: Commit** `feat(server): fs:history and fs:versions scopes; the version list`.

---

### Task 8: Reading the past (`?at=` on files, stat and list)

**Files:**
- Create: `store/at.rs`
- Modify: `api/files.rs`, `api/browse.rs`, `store/listing.rs`, proto `wire.rs`
  (`at: Option<At>` on `StatQuery`, `ListQuery` and the file read query), proto `ids.rs`
  (`ETag::version(node_id, change_id, sha)`, replacing `ETag::snapshot`), `docs/glossary.md`
- Test: `tests/it/history/at.rs`, `tests/query_plans.rs`

**Interfaces:**
- Produces: `enum At { Change(ChangeId), Time(DateTime<Utc>) }` (proto, parsed from a query string:
  all digits → change id; else RFC 3339; else `invalid_request`); `at::resolve(conn, tenant, at) -> AppResult<ChangeId>`.
- Produces: `at::answering_version(conn, tenant, path: &FsPath, n: ChangeId, readable) -> AppResult<Option<VersionRow>>`
  and `at::view(conn, tenant, folder: &FsPath, n: ChangeId, readable, page) -> AppResult<ViewPage>`
  (one level, files and implicit folders), with the refusals of spec 8 in
  `at::check_view_period(conn, tenant, folder, n) -> AppResult<()>`.
- Produces: `versions::read_content(state, conn, tenant, version: &VersionRow) -> AppResult<ContentSource>`
  (the version read rule, reusing `api/files.rs`'s `ContentSource`).

- [ ] **Step 1: Failing tests:** `a_file_reads_as_it_was_at_a_change_and_at_a_time`;
  `a_reused_path_reads_the_file_that_was_there`; `a_deleted_file_reads_at_a_moment_before_its_delete`;
  `a_moment_after_a_state_ended_has_no_history` (off then save; and move out then save → 404,
  never the older content); `views_of_an_off_period_are_refused_and_older_reads_work`
  (Review Focus 3); `a_view_before_the_history_start_is_refused_including_the_governing_anchor`;
  `list_at_shows_files_and_folders_as_they_were` (paged); `list_at_hides_entries_by_both_carriers_in_the_query`
  (a page is never short: 3 visible + 3 hidden, `limit=3` → 3 entries);
  `stat_at_answers_the_entry_as_it_was`; `the_etag_of_an_at_read_changes_with_a_merge`;
  `at_reads_need_fs_versions`; `range_and_presigned_work_at_a_moment`; `a_bad_at_is_invalid_request`.
  Wire the `Model` part of `invariant::check` here (reads through `?at=`).
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 8 with `versions_path`: a file read is the newest version per
  node with `path = $path AND change_id <= $n`, then the node's answering version (newest
  `change_id <= $n`, `superseded_by IS NULL OR superseded_by > $n`), kept when its `path` is
  `$path` and `kind <> 'delete'`. `history starts at`/`history was off from` messages only after
  the access check, naming the folder only when readable.
- [ ] **Step 4:** `query_plans`: `file_at_uses_versions_path`, `list_at_uses_versions_path_with_the_carrier_filter`,
  `version_list_uses_versions_node`.
- [ ] **Step 5:** Run modules, the whole server `it` binary, `query_plans`, `openapi`; fmt, clippy.
- [ ] **Step 6:** Glossary: "Point-in-time view" (a folder as it was at a change or a time, one
  level, refused where history did not cover that moment).
- [ ] **Step 7: Commit** `feat(server): read files, stat and list at a moment`.

---

### Task 9: File restore

**Files:**
- Create: `store/restore.rs`
- Modify: `api/history.rs` (`POST /v1/restore`), proto `api.rs` (`RestoreRequest`,
  `RestoreResponse`), `store/write.rs` (`WriteKind::Restore` with `node_id: Option<NodeId>` to
  re-insert a deleted node with its id), `docs/glossary.md` ("Restore")
- Test: `tests/it/history/restore.rs`

**Interfaces:**
- Produces: `RestoreRequest { path, at: At, to: Option<FsPath>, overwrite: bool (default false), if_match: Option<ETag>, if_unchanged_since: Option<ChangeId> }`
  (`if_match` and `if_unchanged_since` exclusive, `deny_unknown_fields`);
  `RestoreResponse { written: Vec<FsPath>, returned: Vec<FsPath>, deleted: Vec<FsPath> }`.
- Produces: `restore::restore_file(state, op, source: &VersionRow, destination: &FsPath, req) -> AppResult<RestoreResponse>`;
  Task 10 adds `restore_folder` and the dispatcher picks by what was at `path`.

- [ ] **Step 1: Failing tests:** `restoring_an_old_version_makes_a_new_restore_version`;
  `a_deleted_file_returns_with_its_node_id_and_history_continues`;
  `a_restore_to_another_path_of_a_live_file_is_a_copy_with_a_new_node`;
  `a_taken_path_is_a_conflict_without_to_or_overwrite`; `if_match_guards_the_destination`;
  `restoring_a_deleted_large_file_copies_the_versions_object` (Review Focus 4: delete, then
  restore within the grace; the new node owns a new key; the version keeps its own; the
  delete queue holds nothing of either); `a_restore_with_the_live_hash_makes_no_version`;
  `restore_needs_fs_versions_and_fs_write_and_read_on_the_source`;
  `nothing_at_that_moment_is_not_found`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement:** read the answering version in a read transaction; S3 content →
  `register_upload` + `BlobStore::copy` to a new key, no transaction open; then `commit_write`
  with `WriteKind::Restore` (re-insert with the old node id when the source node is deleted and
  the destination is free; the `restore` change's context names source node and change when it
  is a copy).
- [ ] **Step 4:** Run module, the whole server `it` binary, `openapi`; fmt, clippy.
- [ ] **Step 5:** Glossary: rewrite "Restore" (writing a file's or folder's content as it was at
  a moment back as new versions; it never rewrites history).
- [ ] **Step 6: Commit** `feat(server): restore a file as it was at a moment`.

---

### Task 10: Folder restore

**Files:**
- Modify: `store/restore.rs`, `config.rs` (`limits.history.max_restore_files`, default 1,000)
- Test: `tests/it/history/restore.rs`

**Interfaces:**
- Consumes: `at::view` (recursive form `at::view_all(conn, tenant, folder, n, readable, cap) -> AppResult<Vec<ViewEntry>>`; add it to `at.rs`), `restore_file`'s copy step.
- Produces: `restore::restore_folder(state, op, folder: &FsPath, n: ChangeId, req) -> AppResult<RestoreResponse>`.

- [ ] **Step 1: Failing tests:** `a_folder_returns_to_its_view_exactly` (changed written back,
  deleted and moved-out returned, created-later deleted as delete versions);
  `an_unversioned_subfolder_only_gets_files_back_on_free_paths`;
  `a_link_anchor_folder_or_unversioned_file_on_a_needed_path_refuses_the_whole_restore`
  (conflict lists only visible paths); `over_the_cap_is_too_large`;
  `if_unchanged_since_refuses_after_a_change`; `a_change_between_copies_and_commit_answers_version_conflict_and_queues_the_copies`
  (S3 wrapper pausing after the copies; a write lands; resume);
  `a_view_refused_for_history_start_refuses_the_restore`; `links_and_anchors_are_never_touched`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 9: view and copies outside the locks (each copy registered);
  then exclusive lock on the folder, shared on ancestors (as `moves.rs` `LockMove`), recompute
  view and folder; differing copy set → rollback, `queue_delete` the copies,
  `version_conflict` "the folder changed while restoring; run it again"; else apply all writes
  through `write_locked`/`delete_file_locked` in the one transaction; unused copies queued.
- [ ] **Step 4:** Run module, the whole server `it` binary, `openapi`; fmt, clippy.
- [ ] **Step 5: Commit** `feat(server): restore a folder as it was at a moment`.

---

### Task 11: Purge

**Files:**
- Create: `store/purge.rs`
- Modify: `api/history.rs` (`POST /v1/history/purge`), `api/mod.rs`, proto `api.rs`, `wire.rs`
  (route constant `HISTORY_PURGE`), `store/audit.rs` (`ChangeOp::Purge`, `ChangeRecord::purge`)
- Test: `tests/it/history/purge.rs`

**Interfaces:**
- Produces: `PurgeRequest { path, before: Option<At>, dry_run: bool }` →
  `PurgeResponse { versions: u64, bytes: u64 }`.
- Consumes: `versions::release` (Task 6).

- [ ] **Step 1: Failing tests:** `purge_removes_the_past_and_keeps_the_present`;
  `purge_before_a_moment`; `dry_run_counts_without_removing`;
  `purge_by_path_keeps_content_of_older_versions` (Review Focus 5: save in `/a`, move to
  `/secret`, save, move to `/b`, save; purge `/secret`: the `/a` version still resolves to its
  own bytes); `purge_of_a_deleted_files_versions`; `over_the_cap_is_too_large_with_a_hint`;
  `purge_writes_one_admin_only_audit_row`; `purge_needs_admin`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3: Implement** per spec 10: lock nodes then versions; select by `versions.path`
  range or node's current path range, `change_id < before`, excluding every
  `nodes.history_change_id`; release newest-first per node through `versions::release` so the
  hand-back finds the nearest earlier kept version; queue from `DELETE ... RETURNING`.
- [ ] **Step 4:** Run module, the whole server `it` binary, `openapi`; fmt, clippy.
- [ ] **Step 5: Commit** `feat(server): purge history under a folder`.

---

### Task 12: Client and CLI

**Files:**
- Modify: client `endpoints/{files,history,admin}.rs`; CLI `commands/{history,admin,cat,mod}.rs`,
  `output.rs`, `Cargo.toml` (`similar`), `crates/mindmount-cli/tests/it/` modules
- Test: CLI `tests/it` modules for each command; unit tests in `commands/history.rs`

**Interfaces:**
- Produces client calls: `get_file_at(path, at)`, `stat_at(path, at)`, `list_at(path, at, cursor, limit)`,
  `versions(path | node_id, cursor, limit)`, `restore(&RestoreRequest)`, `anchors(path, cursor, limit)`,
  `purge(&PurgeRequest)`; `put_anchor` takes `history`/`window_days`.
- Produces CLI (spec 11 table exactly): `history`, `show`, `diff`, `restore`,
  `anchor set --history on|off|inherit [--window-days N]`, `anchor ls`, `anchor purge [--before] [--yes]`.

- [ ] **Step 1: Failing tests:** `history_of_a_file_lists_versions` and `history_of_a_folder_lists_changes`;
  `show_prints_a_file_and_lists_a_folder_at_a_moment`; `diff_exit_codes_are_0_1_and_2`
  (same, differ, error) and `diff_of_binary_files_says_binary_files_differ`;
  `restore_prints_written_returned_and_deleted`; `anchor_set_history_and_ls`;
  `anchor_purge_asks_and_refuses_without_a_terminal_unless_yes`;
  `the_removed_commands_are_gone` (`log`, `versions`, `cat --at`, `anchor set --snapshots` are
  clap errors).
- [ ] **Step 2:** Run `cargo test -p mindmount-cli --test it` → FAIL.
- [ ] **Step 3: Implement.** `diff` with `similar::TextDiff::from_lines(..).unified_diff()`
  headers `a/<path>@<rev>` and `b/<path>@<rev|now>`; binary = not valid UTF-8 or contains NUL
  (the upload rule). Exit codes through the CLI's existing error-to-exit mapping (`output.rs`).
- [ ] **Step 4:** Run the CLI and client `it` binaries; the CLI dependency check from AGENTS.md
  (no `mindmount-server`, `sqlx`, `aws-sdk-s3`); fmt, clippy.
- [ ] **Step 5: Commit** `feat(cli): history, show, diff, restore and anchor history commands`.

---

### Task 13: The random driver

**Files:**
- Create: `tests/it/history/random.rs`

**Interfaces:**
- Consumes: `invariant::check` with `Model`, `clock::age`, every route above.

- [ ] **Step 1: Write the driver** per spec "Testing": a `Model` (per path and change: expected
  bytes or "no history"), steps chosen by `rand::rngs::StdRng::seed_from_u64(seed)` from: save
  (small and large), same-minute save by the same and by another actor, move in/out/within
  (versioned and unversioned), folder move, delete, file restore, folder restore, policy
  on/off/inherit/removal/window change (nested anchors), `clock::age`, expiry pass, purge (by
  `before` and by path), delete-worker pass. After every step: `invariant::check(app, Some(&model))`.
  Fixed seeds `[1, 2, 3, 4]`, 60 steps each on every run; `MINDMOUNT_HISTORY_SEEDS=<n>` runs seeds
  `5..5+n`. On failure print the seed and the step list.
- [ ] **Step 2:** Run `cargo test -p mindmount-server --test it history::random::` → PASS (a
  failure here is a bug in Tasks 2–11: fix it in the owning code, add its hand-written test to
  that task's module, and note it in the commit).
- [ ] **Step 3:** Run with `MINDMOUNT_HISTORY_SEEDS=20` once, in the background, under
  `timeout 1800` → PASS; report the seconds it took in the PR.
- [ ] **Step 4:** fmt, clippy. **Commit** `test(server): seeded random history sequences check the invariant`.

---

### Task 14: Docs

**Files:**
- Modify: `docs/specs/2026-10-23-mindmount-server-design.md`, `README.md`,
  `docs/specs/2026-11-06-mindmount-cli-design.md`, `AGENTS.md` (crate table: "snapshots" →
  "history"), `docs/specs/2026-10-24-mindmount-mount-design.md` and the README "Mount" section
  (only if they say "snapshot"), `docker/playground/README.md` (scopes if it shows tokens)

- [ ] **Step 1:** Server spec per spec 13: data model (`versions`, `object_uploads`,
  `object_deletes`, the `nodes` columns; `blobs` and `snapshots` gone), "Blob lifecycle" →
  "Content ownership", "History access", the API tables (files/stat/list `at`, versions,
  restore, purge, anchors GET), "Background jobs" (maintenance: expiry + idempotency;
  object_deletes), invariants 5 and 7 rewritten.
- [ ] **Step 2:** README: history (policy, window, reading the past, restore, purge), the scopes,
  the CLI commands, `jobs.object_delete_interval_secs`, `limits.history.max_restore_files`.
- [ ] **Step 3:** `grep -rn -i "snapshot" README.md AGENTS.md docs/specs/2026-10-2*.md docs/specs/2026-11-06-mindmount-cli-design.md docs/glossary.md crates/ docker/`
  → only hits that mean a database or read snapshot (`tenant_read_tx`), none about file history.
- [ ] **Step 4: Commit** `docs: file history in the server spec, README and CLI spec`.

---

### Task 15: Query plans, full suite and the speed check

**Files:** none changed unless a check fails; results go in the PR.

- [ ] **Step 1:** `cargo test --workspace` once, in the background → PASS. Report counts.
- [ ] **Step 2:** `cargo test -p mindmount-server --test query_plans` → PASS.
- [ ] **Step 3: Unversioned run.** `timeout 7200 docker/mount-bench/run.sh --profile cloud-like`
  in the background; nothing else runs on the box meanwhile. Expected: exit 0 and a run folder
  under `target/bench/`.
- [ ] **Step 4: Versioned run.** `timeout 7200 docker/mount-bench/run.sh --profile cloud-like --versioned`
  in the background, after Step 3 ends. Expected: exit 0.
- [ ] **Step 5: Compare.** `docker/mount-bench/run.sh compare /home/ubuntu/projects/agent-fs/.worktrees/speed-fast/target/bench/20261113T082225Z <Step 3 folder>`
  and `compare <Step 3 folder> <Step 4 folder>`. A step is a miss when it is more than 10%
  slower, or more than 1 s slower for a step under 10 s, than the speed-fast run; for each miss
  compare its requests per route with the speed-fast run (the counts should match) to tell
  noise from cause. Versioned steps are gated at 5×/10× local disk (spec "Done when") and
  reported against the unversioned step. Each miss gets an issue draft in the PR (where the
  time goes); a miss does not hold the PR. No remote-mount run.
