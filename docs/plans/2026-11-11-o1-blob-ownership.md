# O1 blob ownership and delete queue Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the shared, content-addressed `blobs` table, the `snapshots` table and the two
blob sweeps with single ownership: a `versions` table owns each version's S3 object (or its
non-current inline text), pending rows (`object_uploads`) cover uploads in flight, and a delete
queue (`object_deletes`) written in the same transaction releases objects after a grace.

**Architecture:** One migration (`0006_versions.sql`) drops `blobs`, `snapshots` and
`nodes.blob_sha256`, adds `nodes.current_version_id` and the three tables. A new module
`store/objects.rs` owns every statement on them: the `delete_versions!` SQL fragment (the only
statement that deletes version rows), the version insert, and the pending-upload calls. A new
`src/object_deletes.rs` beside `jobs.rs` is the worker. The read path keeps reading `nodes`; only
a blob read looks up `versions` by primary key.

**Tech Stack:** Rust, sqlx 0.9 (Postgres, RLS), object_store 0.14.2 (`delete_stream` =
`DeleteObjects` with per-key results, `copy` = `CopyObject`), `metrics` gauges, testcontainers
(Postgres + s3mock).

**Spec:** GitHub issue #28 (`gh issue view 28 --comments`): the body is the design, the comment
holds the decisions table. Context: `docs/specs/2026-11-10-v0.1-roadmap.md`. Run everything from
the repo root.

## Global Constraints

- Pre-release: no compatibility code, no data migration, no aliases, no switch that keeps the old
  behaviour. One code path. The migration must be correct on a fresh database (and in tests); a
  development database with files is recreated, not migrated.
- MinIO is banned; s3mock is the S3 stand-in.
- No time estimates. No credentials in code or logs.
- Integration tests are modules of the one `crates/agent-fs-server/tests/it` binary.
- Never run two `cargo test` at once (this box: 1 vCPU, 4 GiB; use `CARGO_BUILD_JOBS=1` on OOM).
  Run a filtered test (`cargo test -p agent-fs-server --test it <filter>`) per step; the full
  workspace only in Task 7.
- Commits: `type(scope): what changed`, ending with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage by explicit path. Never touch
  the untracked `.agents/`, `.claude/`, `skills-lock.json`, `work-on-issues.md`.
- Values from the spec: delete grace `jobs.object_delete_grace_secs` = 3,600 (refused below
  `limits.presign_ttl_secs`); `jobs.upload_stale_after_secs` = 900; heartbeat
  `UPLOAD_HEARTBEAT` = 60 s; worker batch 1,000 keys per `DeleteObjects`; backoff
  `min(1 s × 2^attempts, 1 h)` (attempts = the count before this failure); rows never dropped;
  warn and count as failing past 10 attempts; metrics `agent_fs_object_deletes_pending`,
  `agent_fs_object_deletes_oldest_due_seconds`, `agent_fs_object_deletes_failing`.
- Policy names stay: `nodes.snapshots`, `SnapshotPolicy`, `Resolved::keeps_snapshots`,
  `snapshot_keep_last` (20), `snapshot_retention_days` (90). They now mean "keeps non-current
  versions".
- `ETag` stays `node:version` (and `ETag::snapshot(node, change)` for `at_change` reads).
  Object keys stay random (`BlobKey::for_new_blob`). `content_sha256` is not a key.

## Decisions this plan makes (not in the spec, or narrowing it)

1. **No `hash_checkpoints` column.** It belongs to `L1` (#27, deferred); its `CHECK` would force
   every blob write to compute checkpoints nobody reads. `L1` adds it. (YAGNI; flagged in the PR.)
2. **Restore above 5 GiB is not implemented.** S3 `CopyObject` copies up to 5 GiB
   (`COPY_OBJECT_MAX_BYTES`), which is the default `max_file_bytes`. The composed `UploadPartCopy`
   belongs to `L1` (deferred). Restoring a larger version is refused up front with `too_large`
   ("restoring a version above 5 GiB needs multipart copy, not available yet"), so clients do not
   retry a 503 forever. (Flagged.)
3. **`VersionEntry` and `ChangeEntry.has_snapshot` keep their wire names**; only their meaning
   changes (spec decision 11, and #21 "VersionEntry keeps its fields").
4. **A blob read learns "blob or inline" without a join**: `NODE_COLUMNS` gains
   `CASE WHEN n.content IS NULL THEN n.current_version_id END AS blob_version_id`
   (a null test reads the null bitmap, not the TOASTed text). `NodeRow::blob_sha256` becomes
   `blob_version_id: Option<VersionId>`.
5. **No foreign key** from `nodes.current_version_id` to `versions` or from `versions` to
   `nodes` (F0 removes FKs; the test invariant guards them).
6. **A commit whose pending row is gone is refused** (`unavailable`, "the upload expired before
   it was committed; retry"): the stale-upload pass already queued that key, and committing it
   would give one key two owners.
7. **Deleting a file deletes all its versions** (spec table). So a deleted file can no longer be
   listed by `node_id` or restored. Before, its snapshots outlived it. (In "Needs the owner", FYI.)
8. **The invariant helper is named `assert_references_intact`** so `F0` extends it.
9. **Edit ingests inside its locked transaction** (unchanged, 5 MB cap). A blob edit now also
   takes a second pool connection briefly for `register_upload`. Pool-size concurrent blob edits
   can wait on the pool until its acquire timeout (a 503), never deadlock forever. Accepted and
   stated in the PR; restructuring edit is `S1`'s statement work.
10. **Statements the worker and retention send are `pub const`s** (built with `delete_versions!`
   where they delete versions), so `tests/query_plans.rs` can check their plans. Database time is
   bound as a parameter (`database_cutoff`), never `now()` in an index condition.

## Review Focus

1. **A versioned file overwritten while inline** (text): the old text must move into the old
   version row, and `GET ?at_change=<old change>` must serve it. Test: Task 3
   `an_overwrite_in_a_versioned_folder_keeps_the_old_text`.
2. **A slow blob upload outliving `upload_stale_after`**: its commit must be refused, not commit a
   key already queued. Test: Task 4 `a_commit_after_its_pending_row_went_stale_is_refused`.
3. **Restore while retention prunes the kept version** between the read and the copy: the copy
   still finds the object (grace). Test: Task 4 `restore_copies_even_when_the_version_is_pruned_mid_copy`.
4. **`rm -rf` of a big folder of blobs**: every file's versions are queued in one statement, and
   the worker sends one `DeleteObjects` per 1,000 keys. Tests: Task 3
   `a_folder_delete_queues_every_files_objects`, Task 5 `one_delete_call_per_thousand_due_keys`.
5. **A presigned URL handed out just before a delete** still works for the grace (H-1). Test:
   Task 5 `a_presigned_url_outlives_the_delete_for_the_grace`.

---

### Task 1: `BlobStore` gains `delete_many` and `copy`

**Files:**
- Modify: `crates/agent-fs-server/src/blobs/mod.rs`, `crates/agent-fs-server/src/blobs/s3.rs`
- Modify: fake stores implementing `BlobStore` in `crates/agent-fs-server/tests/it/jobs.rs`
  (and any other `impl BlobStore` found by `grep -rn "impl BlobStore"`)
- Test: `crates/agent-fs-server/tests/it/blobs.rs`

**Interfaces:**
- Produces, on `trait BlobStore`:
  - `async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError>`:
    one `DeleteObjects` call for at most 1,000 keys (`object_store`'s `delete_stream`). Outer
    `Err` = the whole call failed; otherwise one result per key **in input order**; a key
    already gone is `Ok(())`. Doc comment states the 1,000 limit (`MAX_KEYS_PER_DELETE`,
    `pub const` in `blobs/mod.rs`); more keys is a caller bug (`debug_assert!`).
  - `async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError>`: server-side
    `CopyObject`; a missing source is `BlobError::NotFound`.
  - The single-key `delete` stays for now (Task 5 removes it if unused).

- [ ] **Step 1: Write failing tests** in `tests/it/blobs.rs`:
  `delete_many_reports_each_key_and_ignores_missing_ones` (upload two objects, call with
  `[a, missing, b]`, assert `Ok(vec![Ok, Ok, Ok])` and both objects gone via `head`);
  `copy_makes_an_independent_object` (upload `a`, copy to `b`, delete `a`, `get(b)` returns the
  bytes); `copy_of_a_missing_object_is_not_found`.
- [ ] **Step 2:** `cargo test -p agent-fs-server --test it blobs::` → fails to compile.
- [ ] **Step 3: Implement** in `s3.rs`: `delete_stream` over `futures::stream::iter` of the paths,
  collect every item. `object_store` yields one `Err` for a whole failed call and, per key, an
  `Err` that does not name its path (only its position does). So: when the number of items
  differs from the number of keys, return the outer `Err` (the first error, or a
  `BlobError::Storage` generic one); otherwise map by position, a per-key `NotFound` → `Ok`. Update fake stores
  (delegate or fail as their test needs).
- [ ] **Step 4:** run the filter again → PASS. `cargo clippy --all-targets -- -D warnings` clean.
- [ ] **Step 5: Commit** `feat(blobs): batch delete and server-side copy`.

### Task 2: Config keys for the delete grace and stale uploads

**Files:**
- Modify: `crates/agent-fs-server/src/config.rs` (struct `JobsConfig`, `Config::validate`, its
  unit tests)

**Interfaces:**
- Produces: `JobsConfig::object_delete_grace: Duration` (`object_delete_grace_secs`, default
  3,600) and `JobsConfig::upload_stale_after: Duration` (`upload_stale_after_secs`, default 900).
  `ConfigError::DeleteGraceBelowPresignTtl` ("jobs.object_delete_grace_secs must be at least
  limits.presign_ttl_secs") checked where both sections are visible (top-level validate);
  `ConfigError::UploadStaleTooShort` when `upload_stale_after` < 3 × the 60 s heartbeat (180 s), so
  one late heartbeat never makes a live upload stale.
  The old keys stay until Task 3 removes them with the sweeps.

- [ ] **Step 1: Failing unit tests** in `config.rs` `mod tests`: the defaults; both keys parsed
  from TOML; `a_delete_grace_below_the_presign_ttl_is_rejected` (grace 60, ttl 300); a stale
  age of 179 rejected, 180 accepted.
- [ ] **Step 2:** `cargo test -p agent-fs-server --lib config` → FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** same command → PASS.
- [ ] **Step 5: Commit** `feat(config): object delete grace and upload stale age`.

### Task 3: The `versions` model (schema, writes, deletes, reads, restore, retention)

The core switch. Everything that names `blobs` or `snapshots` changes in this task, because the
migration drops them. No pending rows yet (Task 4) and no worker yet (Task 5): released keys
only accumulate in `object_deletes`.

**Files:**
- Create: `migrations/0006_versions.sql`
- Create: `crates/agent-fs-server/src/store/objects.rs` (register in `store/mod.rs`)
- Delete: `crates/agent-fs-server/src/store/blob_rows.rs`
- Modify: `store/ids.rs` (`VersionId`), `store/node.rs`, `store/write.rs`, `store/audit.rs`
  (remove `SnapshotRecord`, `record_snapshot(s)`), `store/batch/write.rs`, `store/files.rs`,
  `store/folders.rs`, `store/moves.rs` (passes the grace), `store/edit.rs`,
  `store/history.rs`, `api/files.rs`, `jobs.rs`, `config.rs` (remove
  `unreferenced_grace_secs`, `orphan_grace_secs`, `orphan_sweep_interval_secs`,
  `ConfigError::ZeroOrphanSweepInterval`), `blobs/mod.rs` + `s3.rs` (remove `list_older_than`,
  `BlobKeyStream`; `tenant_blob_prefix` doc no longer names the sweep)
- Modify tests: `tests/common/mod.rs` (`assert_references_intact`), new `tests/it/versions.rs`
  (add `mod versions;` to `tests/it/main.rs`), and every module that names `blobs`,
  `snapshots`, `claim_blob`, `touch_snapshot_blob`, the sweeps or `PassPlan`: `jobs.rs`,
  `history.rs`, `schema.rs`, `audit.rs`, `anchors.rs`, `batch.rs`, `concurrency.rs`,
  `files_write.rs`, `isolation.rs`, `resolver.rs`, `ingest.rs`, `settings.rs`, `edit.rs`,
  `append.rs`, `client_routes.rs`; `tests/query_plans.rs`; `tests/bench/scale.rs`
  (`blob_totals` reads `SELECT count(*), coalesce(sum(size_bytes),0)::bigint FROM versions WHERE object_key IS NOT NULL`);
  CLI tests: `crates/agent-fs-cli/tests/it/every_command.rs:139` (an `off` folder now lists 1
  version, the current one; the kept case lists 2) and any that rely on a deleted file's snapshots.
  **Direct file inserts** must also insert the file's current `versions` row (and set
  `current_version_id`): `tests/common/mod.rs` `db_insert_file`, `tests/bench.rs`
  `seed_files_sql`, `tests/it/errors.rs:76`, `tests/it/batch.rs:260` (the racer insert),
  `tests/query_plans.rs:77` (also drops `blob_sha256`), and the `NodeRow` literal in the
  `resolver.rs` unit test. `batch::a_batch_stores_the_same_rows_as_a_put` ignores
  `current_version_id` (random per write).
  `tests/query_plans.rs`: `GUARDED_TABLES` lists `versions`, `object_uploads`,
  `object_deletes` instead of `snapshots`/`blobs`; plan checks added for `VERSION_SQL`,
  `VERSIONS_SQL`, `PRUNE_VERSIONS_SQL`, `DELETE_FILE_VERSIONS_SQL` (index, no seq scan).

**Schema (`0006_versions.sql`)** — header comment: pre-release, carries no data; a development
database with files is recreated.
- `ALTER TABLE nodes DROP COLUMN blob_sha256` (drops its FK, `nodes_blob` and the three unnamed
  kind `CHECK`s, which all name it); `ADD COLUMN current_version_id UUID`; re-add the three kind
  checks **named** `nodes_file_shape`, `nodes_link_shape`, `nodes_dir_shape`: file =
  `target_id`, `traverse`, `snapshots` NULL and `content_sha256`, `size_bytes`,
  `current_version_id` NOT NULL; link and dir = `content` and `current_version_id` NULL (link
  also: `target_id`, `traverse` NOT NULL, `snapshots` NULL; dir: `target_id`, `traverse` NULL).
- `DROP TABLE snapshots, blobs` (with `snapshots_blob`, `blobs_object_key` going with them).
- `versions` exactly as the spec minus `hash_checkpoints` (Decision 1): columns, `PRIMARY KEY
  (tenant_id, id)`, `CHECK (object_key IS NULL OR content IS NULL)`, indexes `versions_object_key`
  (unique, partial), `versions_node (tenant_id, node_id, change_id DESC)`, `versions_change`
  (unique `(tenant_id, change_id)`).
- `object_uploads` and `object_deletes` exactly as the spec, plus
  `object_uploads_stale (tenant_id, heartbeat_at)`; `object_deletes_due (tenant_id, next_attempt_at)`.
- The three tables: 32 hash partitions, RLS `tenant_isolation` policy, grants to
  `agent_fs_app` (same `DO` loop shape as `0001_init.sql`).

**Interfaces (`store/objects.rs`, `store/ids.rs`):**
- `VersionId(Uuid)` newtype in `store/ids.rs` with `new_v4()`, sqlx `Type/Encode/Decode`
  (copy `TenantId`'s pattern).
- `macro_rules! delete_versions { ($condition:literal) => { concat!(...) } }` and
  `pub(crate) use delete_versions;`: expands to
  `WITH released AS (DELETE FROM versions WHERE tenant_id = $1 AND <condition> RETURNING object_key)
   INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
   SELECT $1, object_key, now() + make_interval(secs => $2), now() + make_interval(secs => $2)
   FROM released WHERE object_key IS NOT NULL`.
  `$1` = tenant, `$2` = grace seconds (`f64`); the condition uses `$3`.... Doc comment: the only
  statement that deletes version rows; it queues their objects in the same statement.
  This macro text is the only `DELETE FROM versions` in `src/`.
- `pub struct NewVersion<'a> { id: VersionId, node_id: NodeId, change_id: ChangeId, carrier_id: CarrierId, object_key: Option<&'a BlobKey>, content_sha256: Sha256, size_bytes: i64 }`
- `pub async fn insert_versions(conn, tenant, versions: &[NewVersion<'_>]) -> AppResult<()>`
  (one `unnest` insert; `content` NULL: a current version holds no text).
- `pub async fn retire_current_versions(conn, tenant, kept: &[NodeId], dropped: &[NodeId], grace: Duration) -> AppResult<()>`:
  must run **before** the node rows are updated. `kept`: `UPDATE versions v SET content = n.content
  FROM nodes n WHERE n.tenant_id = $1 AND n.id = ANY($2) AND v.tenant_id = $1 AND v.id = n.current_version_id`
  (inline text moves in; a blob version's `content` stays NULL because `n.content` is NULL).
  `dropped`: `delete_versions!("id IN (SELECT current_version_id FROM nodes WHERE tenant_id = $1 AND id = ANY($3))")`.
  Skips an empty list (no round trip).
- `pub async fn delete_file_versions(conn, tenant, node_ids: &[NodeId], grace: Duration) -> AppResult<()>`:
  `pub const DELETE_FILE_VERSIONS_SQL = delete_versions!("node_id = ANY($3)")`; skips an empty list.
- `pub async fn version_object_key(conn, tenant, id: VersionId) -> AppResult<BlobKey>`:
  `SELECT object_key FROM versions WHERE tenant_id = $1 AND id = $2` (error if NULL/missing:
  `AppError::internal`).

**Write path:** `write_locked` (single) and `write_locked_batch`:
1. existing file → `retire_current_versions` with the node in `kept` when
   `resolved.keeps_snapshots`, else in `dropped`;
2. node upsert sets `current_version_id = <VersionId::new_v4() made in Rust>` (and no
   `blob_sha256`; `NEW_FILE_COLUMNS` gets `current_version_id` in its place);
3. `record_change(s)` as today;
4. `insert_versions` with the change id, the node's carrier, `object_key` = the uploaded key for
   `Stored::Blob`, else `None`.
`WriteOutcome::orphaned_upload`, `StoredContent::orphaned_upload`/`blob_sha`, `claim_blob`,
`delete_orphaned_upload` and every caller of them go. The grace comes from
`state.config.jobs.object_delete_grace`; functions that only have a connection take it as a
`grace: Duration` parameter (`write_locked`, `delete_file_locked`).

**Delete paths:** `delete_file_locked` calls `delete_file_versions(&[node.id])`; the move
overwrite goes through it; `delete_folder` calls `delete_file_versions` with the ids of the
`NodeKind::File` rows of `subtree(...)`, before `delete_subtree`.

**Read paths:**
- `NODE_COLUMNS`: drop `n.blob_sha256`, add Decision 4's `blob_version_id`. `NodeRow::blob_version_id: Option<VersionId>`.
- `api/files.rs` (`blob_payload`, `load_for_append`, `ContentSource::from_node`) and
  `files.rs::read_text` use `version_object_key(node.blob_version_id)`.
- `history.rs`: `SnapshotRow` → `KeptVersion` with `object_key: Option<BlobKey>` and
  `content: Option<String>`; `SNAPSHOT_SQL` → `VERSION_SQL` over `versions v JOIN changes c ...
  LEFT JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id WHERE v.tenant_id = $1 AND v.change_id = $2`,
  selecting `coalesce(v.content, CASE WHEN n.current_version_id = v.id THEN n.content END) AS content`
  (the current version's text lives on its node). `visible_snapshot` → `visible_version`
  (same visibility rules). `VERSIONS_SQL` reads `versions` (same filters, same order).
  `CHANGES_SQL`'s `has_snapshot` = `EXISTS (SELECT 1 FROM versions v WHERE v.tenant_id = $1 AND v.change_id = c.id)`.
  `ContentSource::from_version`: inline text → `Inline`, object key → a blob body holding the
  `BlobKey` directly (no second lookup).
- **Restore:** reads the visible version in its tx; inline → `Stored::Inline(text)`; blob →
  `new = BlobKey::for_new_blob(prefix, tenant)`, `state.blobs.copy(&old, &new)` (a
  `BlobError::NotFound` answers `change not found`), then `commit_write` with
  `Stored::Blob(new)`. `touch_snapshot_blob` goes.

**Retention (`jobs.rs`):** `prune_snapshots` → `prune_versions(state, tenant) -> AppResult<u64>`
with `PRUNE_VERSIONS_SQL = delete_versions!(...)` whose condition picks rows that are not their
node's current version (`LEFT JOIN nodes n ... WHERE n.current_version_id IS DISTINCT FROM v.id`),
ranked newest first per `node_id` among non-current rows, rank > `$3` (`snapshot_keep_last`)
and `created_at < $4` (cutoff from `snapshot_retention_days`). Remove `sweep_unreferenced_blobs`,
`sweep_orphan_objects` and helpers, `LOCK_UNREFERENCED_SQL`, `DELETE_LOCKED_SQL`, `PassPlan`,
`OrphanSweepSchedule`; `run_pass(state)` and `run_once(state)` take no plan;
`run_for_tenant` runs `prune_versions` then `prune_idempotency_keys`. Module doc names the new jobs.

**Test helper (`tests/common/mod.rs`):**
`pub async fn assert_references_intact(app: &TestApp)` as the table owner, for this tenant:
(a) no object key is in two of `versions`, `object_uploads`, `object_deletes`; (b) every file
node's `current_version_id` names a `versions` row of that node, whose `content` is NULL;
(c) every non-current version row has `object_key` or `content`; (e) a file node's `content` is
NULL exactly when its current version row has an `object_key` (Decision 4 relies on it: the
dropped node `CHECK` used to enforce it). Also `pub async fn object_owner(app, key: &str) ->
Option<&'static str>` returning the table name holding the key. Check (d), the bucket listing,
comes in Task 4: until pending rows exist, a refused upload's object is owned by no table.

- **Restore** checks the version's `size_bytes` against `COPY_OBJECT_MAX_BYTES` (5 GiB,
  `pub const` in `blobs/mod.rs`) before copying (Decision 2). A copy that finds no source object is
  `AppError::internal` (the grace should have kept it: a broken invariant, not a user error).

- [ ] **Step 1: Failing tests** in new `tests/it/versions.rs` (each ends with
  `assert_references_intact`; helpers: blob body of 300,000 bytes so it is not inline):
  - `two_writes_of_identical_bytes_make_two_objects` (two paths, same bytes → two `versions` keys, distinct).
  - `an_overwrite_outside_a_versioned_folder_queues_the_old_object` (blob, overwrite → 1 row per
    file, old key in `object_deletes` with `delete_after - enqueued_at` = the 3,600 s grace and
    `next_attempt_at = delete_after`; object still in the bucket).
  - `an_overwrite_in_a_versioned_folder_keeps_the_old_text` (anchor `Some(true)`, inline v1 then
    v2 → two rows, old row `content = 'v1'`, current row `content` NULL, `GET ?at_change=<v1 change>` = "v1").
  - `an_overwrite_in_a_versioned_folder_keeps_the_old_object` (blob variant; nothing queued).
  - `retention_deletes_old_versions_never_the_current_and_queues_them` (keep_last 1,
    retention 0, five blob writes under a versioned anchor → `prune_versions` = 3; current row
    kept; three keys queued; change log untouched).
  - `a_file_delete_queues_all_its_versions`, `a_move_overwrite_queues_the_replaced_files_versions`,
    `a_folder_delete_queues_every_files_objects` (10 blob files under a versioned folder, one
    overwritten each → 20 keys queued, no `versions` rows left).
  - `restore_copies_into_a_new_object_and_a_new_current_version` (blob v1, v2 under a versioned
    folder; restore v1 → 3 rows, new current key ≠ v1's key, v1's key still owned by its row,
    content = v1 bytes).
  - `versions_lists_the_current_version_outside_any_policy` (one write, no anchor →
    `GET /v1/versions` has 1 entry).
  - `the_browse_statements_never_read_versions`: the SQL constants that `stat`, `list`, `glob`,
    `grep`, an inline read and `NODE_COLUMNS` use (`select_nodes(..)`, `GREP_PAGE_SQL`, the
    listing and glob consts, `READ_CONTENT_SQL`) contain no `versions` (spec: no join on the read
    path).
  - `only_delete_versions_deletes_version_rows`: scans every `.rs` under
    `concat!(env!("CARGO_MANIFEST_DIR"), "/src")` and finds `DELETE FROM versions` exactly once,
    in `store/objects.rs`.
- [ ] **Step 2:** `cargo test -p agent-fs-server --test it versions::` → fails (compile).
- [ ] **Step 3: Implement** the migration, `objects.rs`, and the write, delete, read, restore and
  retention changes above; delete `blob_rows.rs`; update `schema.rs` (new tables partitioned with
  RLS; `blobs` and `snapshots` absent) and every listed test module to the new model
  (sweep tests go; `prune_snapshots` tests become `prune_versions` tests; the deleted-file
  restore test in `history.rs` now asserts that a deleted file's versions are gone: `versions`
  by `node_id` answers 404).
- [ ] **Step 4:** run `versions::`, then `history:: jobs:: schema:: files_ batch:: edit:: append:: folders:: moves::`
  (one at a time), then `cargo test -p agent-fs-server --test it` and
  `cargo test -p agent-fs-cli` → PASS. `cargo test -p agent-fs-server --test query_plans`
  → PASS. Clippy clean.
- [ ] **Step 5: Commit** `feat(server): versions own blob objects; deletes go through a queue`.

### Task 4: Pending upload rows and heartbeat

**Files:**
- Modify: `store/objects.rs`, `ingest.rs` (`IngestLimits` gains `delete_grace`), `store/write.rs`,
  `api/files.rs`, `store/edit.rs`, `store/history.rs` (restore)
- Test: `tests/it/versions.rs`, `tests/it/ingest.rs`

**Interfaces (`store/objects.rs`):**
- `pub const UPLOAD_HEARTBEAT: Duration = Duration::from_secs(60);`
- `pub async fn register_upload(db: &Db, tenant, key: &BlobKey) -> AppResult<()>`: own short
  transaction, `INSERT INTO object_uploads`. Called **before** `start_upload` / `copy`.
- `pub async fn heartbeat_upload(db: &Db, tenant, key) -> AppResult<()>`: `heartbeat_at = now()`.
- `pub async fn with_heartbeat<T>(db: &Db, tenant, key: &BlobKey, every: Duration, work: impl Future<Output = T>) -> T`:
  runs `work`, calling `heartbeat_upload` each `every` (first one after `every`); a failed
  heartbeat is a `warn` line, not an error.
- `pub async fn release_upload(db: &Db, tenant, key, grace: Duration) -> AppResult<()>`: one
  statement, `WITH released AS (DELETE FROM object_uploads ... RETURNING object_key) INSERT INTO
  object_deletes ... SELECT ... FROM released` (queues only if the pending row was still there).
- `pub async fn claim_upload(conn: &mut PgConnection, tenant, key) -> AppResult<()>`: inside the
  write transaction, deletes the pending row; none deleted → Decision 6's `unavailable` error.
- Callers: `ingest` registers, runs pump + finish under `with_heartbeat(UPLOAD_HEARTBEAT)`, and on
  any failure after registering aborts the multipart upload (as today) and calls `release_upload`
  (a failed release is a `warn` line; the row then goes stale). `write_locked` calls
  `claim_upload` for `Stored::Blob` before `insert_versions`. `ingest_and_commit` on a refusal
  (`!is_system_failure()`) calls `release_upload` instead of the old orphan delete; after a 5xx
  it does nothing. `edit_file`: when `write_locked` fails after a blob ingest with a refusal,
  release that key before returning the error. Restore: `register_upload(new)`, `copy` under
  `with_heartbeat`, `release_upload` on a failed copy or a refused commit.
  `ingest`'s signature takes `db: &Db` next to `blobs`.

- [ ] **Step 1: Failing tests** in `versions.rs`:
  - `a_committed_upload_leaves_no_pending_row` (blob PUT → key owned by `versions`, `object_uploads` empty).
  - `a_refused_write_queues_its_upload_at_once` (blob PUT with a wrong `If-Match` → 412;
    `object_uploads` empty; the uploaded key in `object_deletes`; invariant intact).
  - `a_broken_upload_body_queues_its_key` (blob PUT whose body stream errors after 300,000
    bytes, via `reqwest::Body::wrap_stream` → 400; no pending row; key queued).
  - `a_commit_after_its_pending_row_went_stale_is_refused`: open a write path with
    `register_upload` + manual move of the row to `object_deletes` (owner SQL), then
    `claim_upload` in a tenant tx → `ErrorCode::Unavailable`; key stays only in `object_deletes`.
  - `the_heartbeat_keeps_a_long_upload_fresh`: `register_upload`, set `heartbeat_at` an hour back
    (owner SQL), run `with_heartbeat(.., Duration::from_millis(50), sleep(200 ms))`, assert
    `heartbeat_at` within the last second.
  - `restoring_a_pruned_version_is_not_found`: settings keep_last 1, retention 0, three writes
    under a versioned anchor, `prune_versions`, restore the oldest change → 404 `not_found`.
- [ ] **Step 2:** `cargo test -p agent-fs-server --test it versions::` → new tests FAIL.
  - `restore_copies_even_when_the_version_is_pruned_mid_copy`: an `AppState` clone whose `blobs`
    is a wrapper whose `copy` first deletes the kept version through the retention statement
    (owner SQL running the `delete_versions!` text for that version id, as `prune_versions` would)
    and then delegates; call `store::history::restore` with that state → succeeds; the restored
    file reads v1; the pruned version's key sits in `object_deletes`.
  - Add check (d) to `assert_references_intact`: every object listed in the bucket under
    `tenant_blob_prefix(prefix, tenant)` is in one of the three tables, and every key in
    `versions` and `object_uploads` exists in the bucket (listing is fine in tests; production
    never lists). Call the helper at the end of the main write/delete tests of
    `files_write.rs`, `files_delete.rs`, `folders.rs`, `moves.rs`, `append.rs`, `edit.rs`,
    `batch.rs`, `history.rs`.
- [ ] **Step 3: Implement** the interfaces and callers above.
- [ ] **Step 4:** `versions:: ingest:: files_write:: edit:: append:: history::` → PASS, then
  the whole `--test it`. Clippy clean.
- [ ] **Step 5: Commit** `feat(server): pending rows for uploads in flight`.

### Task 5: The delete-queue worker, stale uploads and metrics

**Files:**
- Create: `crates/agent-fs-server/src/object_deletes.rs` (register in `lib.rs`)
- Modify: `jobs.rs` (`run_for_tenant`, `run_pass` sets gauges), `blobs/` (drop single `delete`
  if nothing else uses it)
- Test: `tests/it/jobs.rs` (worker tests live with the other job tests)

**Interfaces (`object_deletes.rs`):**
- `pub const DELETE_BATCH: usize = MAX_KEYS_PER_DELETE` (1,000); `const MAX_BACKOFF_SECS: f64 = 3_600.0`;
  `const BACKOFF_EXPONENT_CAP: i32 = 12` (2^12 s > 1 h; keeps `power` finite);
  `pub const FAILING_AFTER_ATTEMPTS: i32 = 10`.
- `pub async fn release_stale_uploads(state, tenant) -> AppResult<u64>`: per batch of 1,000, one
  statement moving rows with `heartbeat_at < cutoff` (`database_cutoff(jobs.upload_stale_after)`)
  from `object_uploads` to `object_deletes` (`FOR UPDATE SKIP LOCKED` in the selecting subquery;
  `delete_after = next_attempt_at = now() + grace`).
- `pub async fn delete_due_objects(state, tenant) -> AppResult<DeletePass>` with
  `pub struct DeletePass { pub deleted: u64, pub failed: u64 }`: loop: tenant tx; lock up to
  1,000 rows `next_attempt_at <= $cutoff` (`database_cutoff(Duration::ZERO)`, bound) ordered by `next_attempt_at`, `FOR UPDATE SKIP LOCKED`;
  `state.blobs.delete_many`; delete the rows whose keys succeeded; for failed keys
  `UPDATE ... SET attempts = attempts + 1, last_error = $, next_attempt_at = now() + make_interval(secs => least(power(2, least(attempts, 12)), 3600)) RETURNING object_key, attempts`
  (right side reads the old `attempts`: 1 s, 2 s, 4 s, …); a whole-call `Err` backs off every
  locked row the same way; commit; `warn!` (key, attempts, error) for each row whose new
  `attempts == FAILING_AFTER_ATTEMPTS + 1`; stop when a batch was not full. `last_error` holds
  `error_chain` text (it names keys, no credentials).
- `pub async fn queue_stats(state, tenant) -> AppResult<QueueStats>` with
  `pub struct QueueStats { pub pending: u64, pub oldest_due_seconds: f64, pub failing: u64 }`
  (oldest due = `now() - min(next_attempt_at)` over due rows, 0 when none; failing = rows with
  `attempts > 10`). `QueueStats::merge` sums counts and takes the max age.
- `pub const` statements for `tests/query_plans.rs` (plan checks added there in this task):
  `LOCK_DUE_DELETES_SQL`, `RELEASE_STALE_UPLOADS_SQL`, `BACK_OFF_SQL`.
- `jobs::run_for_tenant` order: `prune_versions`, `release_stale_uploads`, `delete_due_objects`,
  `prune_idempotency_keys`, then `queue_stats`; `run_pass` merges stats over tenants and sets the
  three gauges (`metrics::gauge!`), names as `pub const` in `object_deletes.rs`.

- [ ] **Step 1: Failing tests** in `tests/it/jobs.rs`. Every test calls the per-tenant functions
  (`delete_due_objects`, `release_stale_uploads`, `queue_stats`) for its own tenant, never
  `run_once`: the shared Postgres holds other tests' tenants, and a wrapper store must never
  touch their rows. Wrapper stores are used through an `AppState` clone with `blobs` replaced.
  - `due_objects_are_deleted_and_their_rows_go` (blob PUT, delete file, owner SQL sets
    `next_attempt_at = now() - interval '1 s'`, `delete_due_objects` → object gone, queue empty).
  - `objects_inside_the_grace_are_kept` (no time shift → row and object stay).
  - `one_delete_call_per_thousand_due_keys` (owner SQL inserts 1,001 due rows with fake keys;
    a counting store wrapper → 2 `delete_many` calls, sizes 1,000 and 1; queue empty).
  - `a_failed_key_backs_off_and_stays` (store wrapper failing one key: after pass 1
    `attempts = 1`, `next_attempt_at - now()` ≈ 1 s (±0.5); force due, pass 2 → 2 and ≈ 2 s; set
    `attempts = 20`, force due, pass → ≈ 3,600 s; the row is still there; the other keys gone).
  - `a_failed_call_backs_off_every_locked_row` (wrapper whose `delete_many` returns `Err`).
  - `stale_uploads_are_queued_fresh_ones_kept` (two `register_upload`s, one shifted 16 min back
    → only it moves to `object_deletes`).
  - `queue_stats_count_pending_due_and_failing` (rows: one due with `attempts = 11`, one not due →
    `pending = 2`, `failing = 1`, `oldest_due_seconds > 0`; asserts on the returned `QueueStats`).
  - `the_queue_gauges_are_published`: after one `run_once`, scraping `metrics_url("/metrics")`
    shows the three gauge names (names only: the recorder is process-wide and other passes may
    run).
  - `a_presigned_url_outlives_the_delete_for_the_grace` (blob PUT, `GET ?redirect=presigned`,
    delete the file, `delete_due_objects` → fetching the presigned URL answers 200 with the bytes).
  Remove the fake stores' `list_older_than` and the sweep tests if Task 3 left any.
- [ ] **Step 2:** `cargo test -p agent-fs-server --test it jobs::` → FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4:** `jobs::` → PASS; whole `--test it`; clippy clean.
- [ ] **Step 5: Commit** `feat(jobs): delete-queue worker with backoff and metrics`.

### Task 6: Measure stored object bytes per fixture

**Files:**
- Modify: `crates/agent-fs-server/tests/bench/scale.rs` (new `#[ignore]` test `fixture_storage`)

**Interfaces:** `fixture_storage` reads `BENCH_FIXTURE_DIR` (skips with a message when unset),
walks it (files only, symlinks skipped), `PUT`s each file at `/fixture/<relative path>` with 8 in
flight, counts paths the server refuses (and prints them), then prints one line:
`files N, inline N (X MB), objects N (B = X MB)` from `versions` (`object_key IS NOT NULL` vs
`content`/node inline) and runs `assert_references_intact`.

- [ ] **Step 1:** add the test; `cargo test --release -p agent-fs-server --test bench fixture_storage -- --ignored --nocapture`
  without the env var → prints the skip line.
- [ ] **Step 2:** build the three fixtures in the scratchpad: knowledge (`bench/mount/fixtures/knowledge/gen.sh`,
  default size), npm (`npm ci` of `bench/mount/fixtures/npm/v1` lockfile, `--ignore-scripts`; in a
  `node:24` container if npm is not on the host), git (`bench/mount/fixtures/git/fetch.sh` into a
  folder). Run the test once per fixture. Record the three lines for the PR (measured on this
  m6g.medium; storage bytes do not depend on the machine).
- [ ] **Step 3: Commit** `test(bench): stored object bytes per fixture`.

### Task 7: Docs, client and CLI text

**Files:**
- `README.md`: CLI table rows for `cat --at`, `versions`, `restore` (versions, not snapshots);
  "Concepts → History"; "Production setup" item 7 (Observability) lists the three gauges; item 5 (background jobs: the delete queue, its grace
  `jobs.object_delete_grace_secs`, stale uploads `jobs.upload_stale_after_secs`, the three
  metrics; no sweeps); the versions cost sentence (versions on in a folder that tools rewrite in
  place keeps up to `snapshot_keep_last` full copies for `snapshot_retention_days`); a deleted
  file's versions go with it.
- `docs/specs/2026-10-23-agent-fs-server-design.md`: sections `blobs`, `snapshots`,
  "Blob lifecycle", "Background jobs" rewritten to this model.
- `docs/specs/2026-11-08-agent-fs-open-bugs.md`: H-1 closed by `O1` (#28).
- `docker/playground/queries.sql`; doc comments in `agent-fs-proto/src/api.rs`
  (`VersionEntry`, `VersionsResponse`, `RestoreRequest`, `has_snapshot`),
  `agent-fs-client/src/endpoints/history.rs`, `agent-fs-cli/src/commands/history.rs` and
  `admin.rs` help texts; `crates/agent-fs-server/src/api/files.rs` `at_change` param text.
- [ ] **Step 1:** edit; `grep -rn "blob_sha256\|snapshots table\|orphan sweep\|unreferenced" --exclude-dir=target --exclude-dir=.git --exclude-dir=plans .`
  shows only historical docs (`docs/plans`, review/spec history).
- [ ] **Step 2:** `cargo test -p agent-fs-server --test openapi` and `cargo test -p agent-fs-cli` → PASS.
- [ ] **Step 3: Commit** `docs: versions, delete queue and grace replace snapshots and sweeps`.

### Task 8: Full verification

- [ ] `cargo fmt --all --check` → no output.
- [ ] `cargo clippy --all-targets -- -D warnings` → clean.
- [ ] `cargo test --workspace` (background; wait for the notice) → all pass; record counts.
- [ ] `docker/dev/linux-check.sh` only if mount code changed (it should not: the mount does not
  call versions or restore). State it in the PR either way.
- [ ] Server bench before/after on this box for the rows the spec names (`B1`'s server bench,
  `cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture`), run on the
  parent commit and on the branch head, one at a time; never the full production mount bench.
