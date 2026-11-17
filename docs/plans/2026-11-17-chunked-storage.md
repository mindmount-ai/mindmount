# Chunked storage: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A save to a large file writes only the 4 MiB chunks it touches, versions and copies
share chunks by reference, and the mount caches large files by chunk id, so a save's wall time
follows the size of the change.

**Architecture:**
- **Database:** migration `0011_chunked_storage.sql` replaces `object_key` with `chunk_ids uuid[]`
  (GIN-indexed) on `nodes` and `versions`, keys the queues by `chunk_id`, adds the definer
  function `mindmount_unused_chunks`, and re-creates `mindmount_feed_groups` without
  `object_key`.
- **Server:** a new `chunks` module owns the manifest type, chunk keys, the chunked upload, the
  block builder of a delta, the streamed read and the check. Removers queue dropped ids with no
  lock; the delete worker checks them with the function before deleting. `PUT` gains
  `?manifest` and the copy headers; `GET` gains `?manifest`; `?redirect=presigned` goes.
- **Mount:** large files (over 8 MiB) are cached by (chunk id, 1 MiB range), with the manifest
  fetched at the first read; own saves warm the cache from the write response's manifest;
  `copy_file_range` sends whole-file copies to the server.

**Tech Stack:** Rust 2024, axum 0.8, sqlx on Postgres 17 (GIN, `uuid[]`), `object_store` (S3),
fuser 0.18, testcontainers via `mindmount-testkit`, pytest in `docker/mount-e2e/`, Node in
`docker/mount-bench/`.

**Spec:** `docs/specs/2026-11-17-chunked-storage.md` (issue #61, approved by the owner on
2026-11-17; his answers are in the spec's "Owner decisions on the issue"). "Spec §N" means its
Design section N. Background: the change-feed spec (definer-function rules, generic-plan tenant
skew), the large-file-writes spec (delta format, partial buffer, benchmark), the mount spec.
Repo rules: `AGENTS.md`. Terms: `docs/glossary.md` (chunk, manifest, chunk id already added).
Branch `feat/chunked-storage` (worktree `.worktrees/chunked-storage`), on main at ba7d1e9.

## Global Constraints

- **One build, test or benchmark run at a time across all agents** (2 vCPU). Long commands run in
  the background with a wall-clock cap (`timeout`), and the agent waits for the completion
  notice or uses `kill -0 <pid>`; never `until ! pgrep -f …`. A benchmark run is alone on the
  box. If sccache stalls a build, set `RUSTC_WRAPPER=` empty.
- **Test ladder** (AGENTS.md): `cargo test --workspace --lib --bins` first; filtered tests while
  building (`cargo test -p mindmount-server --test it chunks::`); the whole `it` binary of each
  changed crate once per task; `cargo test -p mindmount-server --test query_plans` in every
  task that changes SQL; in Task 9 only: `cargo test --workspace`, fmt, clippy, the CLI
  dependency check and the full `docker/mount-e2e/run.sh`. Linux host: no `linux-check.sh`.
- **Tests:** TDD; each behaviour starts with a test that fails on an assertion. Every await in a
  test that waits on another task or connection is bounded (`tokio::time::timeout`), so a hang
  fails the test instead of the run.
- **No compat code** (owner): no conversion of old rows, no old-behaviour switch, no shims for
  removed settings (`range_chunk_bytes`, `upload_part_bytes`, `presign_ttl_secs`) or routes
  (`?redirect`), no test-only branch in production code. A test sets a real setting or calls a
  real function.
- **Exact values from the spec:** chunk = `mindmount_proto::content_hash::BLOCK_BYTES`
  (4,194,304); mount cache range 1 MiB (`RANGE_BYTES`, 4 per chunk); whole-file read limit
  `whole_file_max_bytes` 8 MiB stays; server read-ahead 4 chunk GETs in flight (constant);
  `OBJECT_DELETE_GRACE` 1 h fixed; delete batch 1,000; copy headers `x-mindmount-copy-source`,
  `x-mindmount-copy-source-if-match`; manifest JSON
  `{"chunk_bytes", "size", "chunks": [{"id", "hash"}]}`.
- **Security:** `mindmount_unused_chunks` follows 0010's definer rules (spec §1 list,
  including `plan_cache_mode = force_generic_plan`), with one exception spec §1 explains: its
  statement runs on the tenant's partitions, named in text, with the values passed by
  `USING`. It takes the tenant only from
  `mindmount.tenant`. No route takes a chunk id. Errors never name the bucket endpoint.
- **SQL over many ids:** every statement that takes an array of ids or paths gets a
  `query_plans` case with the plan that actually runs (generic where it runs generic), no
  `Seq Scan`, and the intended index, on the skewed seed (`seed_spread_tenants`: thousands of
  small tenants in every partition). Any new seeding runs last, after
  `feed_group_reads_probe_by_key_among_many_tenants` (`query_plans.rs:1042`), because more seed
  rows change the plans of about nine other guards (`:1758-1768`). Every manifest load is a
  primary-key probe (`(tenant_id, id)` or `(tenant_id, change_id)`).
- **Release:** each transaction collects the ids it drops and calls `queue_dropped` once, at its
  end, so its queue rows are locked in one `chunk_id` order; the worker locks in the same order.
- **Metrics are honest:** a failed check, a failed S3 delete or a skipped batch is counted as
  failed, never as done.
- **Benchmarks:** never the remote-mount profile; always `--profile local` or
  `--profile cloud-like` with `--group large`; 45-minute cap per run (`timeout 45m`); if a run
  hits the cap, stop, rerun with `--smoke`, and tell the team lead. The compared steps keep the
  baseline's workload (SQLite: 3 commits, history off); the long-history SQLite run is a
  separate, reported-only step.
- **Words:** glossary terms or plain English; no item codes; "server instance", not "pod". A
  glossary entry changes in the task that changes its code.
- **Git:** `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5
  <noreply@anthropic.com>`; stage by explicit path; never `git add -A` or a bare `git stash`;
  do not push. The uncommitted `Dockerfile` cache id (`mindmount-target-chunked-storage`, #53)
  stays uncommitted and is restored before the PR.
- **Known flake:** "test environment did not start": rerun that test alone, note it, go on.
- **Decisions this plan made where the spec left room:**
  - Server module `crates/mindmount-server/src/chunks/`: `manifest.rs` (types, loads),
    `key.rs` (`ChunkKey`), `upload.rs` (chunked upload), `build.rs` (delta block builder),
    `read.rs` (streamed read), `release.rs` (queue and worker check), `check.rs` (the check
    command's logic). `blobs/` keeps the `BlobStore` trait and its S3 implementation.
  - `upload_chunks_in_flight` default 4; Task 9's runs may change it, with the numbers.
  - The mount keeps manifests in a bounded LRU of 256 entries (`MANIFESTS_KEPT`).
  - The long-history SQLite step: 50 commits in a folder with history on, reported only.
  - `queue_dropped` stamps `next_attempt_at` from `clock_timestamp()`, not `now()`, so a long
    remover transaction still moves the row past the worker's claimed value.

## Review Focus

1. **A save racing expiry of a version that shares its chunks.** Nothing the live file holds is
   deleted. Task 2: `expiry_racing_a_save_deletes_no_held_chunk`.
2. **A chunk re-queued between the worker's claim and check.** Its object survives the full
   grace. Task 2: `a_requeue_between_claim_and_check_keeps_the_object`.
3. **A restore right after a save with history on** (ids of the restored version sit in the
   queue). It succeeds. Task 2: `a_restore_right_after_a_save_succeeds`.
4. **A `cp` to a new path** (`O_CREAT|O_TRUNC`, a local unsaved file). Its release must not
   upload an empty file over the copy. Task 7: `cp_to_a_new_path_then_release_keeps_the_copy`.
5. **The check command on a large tenant.** It holds only the sorted listed ids and streams the
   manifests; the Task 5 reviewer reads `check_tenant` for that, since a test cannot show memory.

## File Structure

| File | Responsibility |
|---|---|
| `migrations/0011_chunked_storage.sql` (new) | columns, checks, GIN, queues by `chunk_id`, `mindmount_unused_chunks`, `mindmount_feed_groups` re-created |
| `crates/mindmount-proto/src/types.rs`, `wire.rs` | `Manifest`, `ManifestChunk`, `WrittenWithManifest`; copy header names |
| `crates/mindmount-server/src/chunks/*.rs` (new) | spec §1–§4, §7 server logic |
| `crates/mindmount-server/src/blobs/{mod,s3}.rs` | `BlobStore` = put, get, head, list, delete_many; `s3_compose.rs` deleted |
| `crates/mindmount-server/src/delta/` | `apply.rs` uses `chunks::build`; `part_copy.rs`, `plan.rs` deleted |
| `crates/mindmount-server/src/{ingest,config,telemetry,expiry,jobs}.rs`, `store/**`, `api/{files,patch,responses}.rs`, `feed/groups.rs` | the switch from keys to manifests |
| `crates/mindmount-server/src/bin/mindmount-server/chunks.rs` (new), `main.rs` | `chunks check` |
| `crates/mindmount-client/src/endpoints/files.rs` | `manifest`, `put_with_manifest`, `patch_with_manifest`, `copy` |
| `crates/mindmount-mount/src/{content,config,remote}.rs`, `core/{read,chunk_fetches,file_table,mod}.rs`, `core/write/{holes,rewrite,upload,open}.rs`, `core/copy.rs` (new), `adapter.rs` | chunk-id cache, manifests, warming, `copy_file_range` |
| `crates/mindmount-server/tests/it/chunks/*.rs` (new), `tests/query_plans.rs`, `tests/openapi.rs`, `tests/it/commands.rs` | server tests |
| `crates/mindmount-mount/tests/it/{chunk_cache,copy}.rs` (new) | mount core tests |
| `docker/mount-e2e/{docker-compose.yaml,tests/conftest.py,tests/test_chunks.py}` | e2e, with server metrics |
| `docker/mount-bench/suite/{steps,metrics,report}.mjs`, `suite/large/*.mjs`, `run.sh`, `README.md` | new steps and reports |

---

### Task 0: Baseline (no code change)

Already run by the tech lead on the design commit (see the handoff note): image build, then
`run.sh --profile local --group large` and `run.sh --profile cloud-like --group large`, each
under `timeout 45m`, alone on the box, with the default 3 SQLite commits and history off.

- [ ] **Step 1:** Read the result paths from the handoff note and write
  `target/bench/chunked-storage-baseline.md` (git-ignored): per-step wall time, saves, `tx_bytes`,
  `mindmount_object_bytes_written_total` by `how`, the set that ran, and the result paths. If the
  runs failed or hit the cap, rerun them the same way before Task 1 and tell the team lead.

### Task 1: The new column and the check function

**Files:**
- Create: `migrations/0011_chunked_storage.sql`, `crates/mindmount-server/src/chunks/{mod,release}.rs`.
- Modify: `crates/mindmount-server/src/lib.rs`, `tests/query_plans.rs`.
- Test: `tests/it/chunks/{mod,unused}.rs` (add `mod chunks;` to `tests/it/main.rs`).

**Interfaces:**
- Produces:
  - `pub const UNUSED_CHUNKS_QUERY: &str` in `chunks::release`: the function's statement with
    `$1` (the ids), `$2` (the tenant) and `%1$s`/`%2$s` (the tenant's partitions of `nodes`
    and `versions`). As built, the migration contains it verbatim, not through
    `with_variables`: the function runs it with `EXECUTE format(…) USING ids, t`, so `$1` and
    `$2` are real parameters. A test checks the migration contains it.
  - `pub async fn unused_chunks(conn: &mut PgConnection, ids: &[Uuid]) -> AppResult<Vec<Uuid>>`:
    `SELECT id FROM mindmount_unused_chunks($1::uuid[]) AS id`.

- [ ] **Step 1: Write the failing tests** in `tests/it/chunks/unused.rs`, as `mindmount_app`.
  Rows are inserted with SQL as the table owner and, since `object_key` still exists in this
  task, a file row sets `object_key`, `content_blocks` and `chunk_ids` together (0008's and
  0009's checks still hold):
  - `unused_chunks_answers_ids_no_node_and_no_version_hold`: ids held by a node, by a version
    only, by both, and by none; only the last comes back; an id given twice comes back once.
  - `unused_chunks_reads_only_the_current_tenant`: an id held by tenant B only is "unused" with
    tenant A set; held by A, it never is.
  - `unused_chunks_answers_nothing_with_no_tenant_set`.
  - `public_cannot_execute_unused_chunks`.
  (Row-level security on `nodes` itself is already tested: `tests/it/schema.rs`
  `row_level_security_isolates_tenants`, `nothing_is_visible_without_a_tenant`.)
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::unused::`. Expected: FAIL.
- [ ] **Step 3: Write the migration's first part:** `chunk_ids uuid[]` on `nodes` and `versions`
  with only its own checks (no NULL element, at least one element); the two GIN indexes; the
  function with 0010's rules plus `SET plan_cache_mode = force_generic_plan`, `REVOKE`,
  `GRANT`. The pairing checks with `content_blocks` come in Task 2, with the column switch
  (today's writers leave `chunk_ids` NULL). The header comment states the invariant (spec §1)
  and that the schema has two definer functions, each a fixed read.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5: Query plans.** Add `unused_chunks_probe_the_gin_index_among_many_tenants`, run
  last in `hot_queries_use_indexes_as_the_rls_role`:
  - seed `chunk_ids` on the large seeded tenant's object files and on some spread tenants'
    files (owner SQL);
  - plan as the **owner** (the function runs as its owner; under row-level security `@>` is no
    index condition), on the owner pool, with
    `apply_function_settings(tx, "mindmount_unused_chunks(uuid[])")`, prepared and executed as
    a generic plan (an owner-side twin of `plan_generic_executed`, `query_plans.rs:469`), so
    pruning at executor start shows; 1,000 ids; for the large tenant and for a spread tenant,
    with statistics taken before the seed grew;
  - assert: both arms use an index whose name ends in `_chunk_ids_idx` (partition indexes have
    generated names, as `OBJECT_KEY_INDEX` shows), one partition each, no `Seq Scan`;
  - assert the migration contains the `with_variables` form of the constant.
  Run `cargo test -p mindmount-server --test query_plans`. If the planner picks the tenant
  btree, switch to the spec's fallback (`CREATE EXTENSION btree_gin` and a GIN index on
  `(tenant_id, chunk_ids)` in 0011) and say so in the commit message.
- [ ] **Step 6:** Commit: `feat(server): chunk_ids columns and the unused-chunk check`.

### Task 2: Chunks replace blobs on the server, with release by queue

One task because dropping `object_key` breaks every old path at once: no smaller step builds
and passes. It may commit in steps; the `it` binary is green at the end. Its reviewer reads the
release code (Step 5) as one unit, against Review Focus 1–3.

**Files:**
- Modify: `migrations/0011_chunked_storage.sql` (second part); `src/blobs/{mod,s3}.rs`, delete
  `src/blobs/s3_compose.rs`; `src/delta/{mod,apply}.rs`, delete `src/delta/{part_copy,plan}.rs`;
  `src/{ingest,config,telemetry,expiry,jobs}.rs` (`jobs.rs:224` `bytes_queued`);
  `src/store/{object_queue,write,versions,node,history,at,history_policy,moves,folders,files,anchors,purge,subtree,restore}.rs`
  (`anchors.rs:344` `LIST_ANCHORS_SQL` logical bytes from `chunk_ids IS NOT NULL`;
  `purge.rs:43` `PURGE_CANDIDATES_SQL`; `subtree.rs:7,53` folder-delete rows), `src/store/restore/folder.rs`,
  `src/store/batch/{bulk,prefetch}.rs` (`prefetch.rs:44` returns `chunk_ids`);
  `src/api/{files,responses}.rs` (`redirect_response` deleted); `src/feed/groups.rs` (stat text
  without `object_key`; the text test at `:306-335` keeps a 0010 constant for `NODE_FACTS_SQL`,
  whose function 0011 does not touch, and adds a 0011 constant for the stat and carriers
  statements); `docker/playground/queries.sql:6,10`.
- Create: `src/chunks/{manifest,key,upload,read}.rs`;
  `crates/mindmount-proto/src/types.rs`: `Manifest`, `ManifestChunk` (Task 4 uses them on the wire).
- Test: `tests/it/chunks/{storage,release,races}.rs`. Existing tests updated where they name
  `object_key`, `BlobKey`, part copy or presign: `tests/common/{bucket,mod}.rs`,
  `tests/it/{anchors,batch,blobs,edit,files_patch,files_read,files_write,ingest,isolation,moves,object_queue,schema,settings}.rs`,
  `tests/it/history/{at,expiry,invariant,moves,policy,purge,random,restore,write}.rs`; the test
  stores implementing the old traits (`object_queue.rs:88-153`, `ingest.rs:67-140`,
  `files_patch.rs:684-712`); `tests/query_plans.rs` (`seed_sql` `:138,171-176` seeds
  `chunk_ids`; the queue inserts at `:1061-1068`).

**Interfaces:**
- Consumes: Task 1's `UNUSED_CHUNKS_QUERY` and function.
- Produces:
  - proto: `pub struct Manifest { pub chunk_bytes: u64, pub size: u64, pub chunks: Vec<ManifestChunk> }`,
    `pub struct ManifestChunk { pub id: Uuid, pub hash: String }` (64 lowercase hex).
  - `chunks::key::ChunkKey` (replaces `BlobKey`): `fn new(prefix: &str, tenant: TenantId, id: Uuid) -> Self`,
    `fn as_str(&self) -> &str`, `fn chunk_id(&self) -> Option<Uuid>` (for listings);
    `{prefix}/tenants/{tenant}/chunks/{id}` in `object_store`'s canonical form.
  - `chunks::manifest::Manifest { ids: Vec<Uuid>, blocks: BlockHashes, size: u64 }` with
    `fn to_wire(&self) -> mindmount_proto::types::Manifest`;
    `load_node_manifest(conn, tenant, node: NodeId) -> AppResult<Option<Manifest>>`,
    `load_version_manifest(conn, tenant, change: ChangeId) -> AppResult<Option<Manifest>>`.
  - `ingest::Stored::Chunks(Manifest)` replaces `Stored::Blob(StoredObject)`;
    `Ingested.upload: Option<ChunkUploads>`: chunk ids are registered in `object_uploads` in
    batches as they are cut (one statement per `upload_chunks_in_flight` group, each before its
    chunks' first byte, on a pool connection outside any locked transaction, as
    `register_upload` does, `object_queue.rs:242-244`); one heartbeat statement and one adopt
    statement cover all of the request's ids.
  - `BlobStore`: `put(&self, key: &ChunkKey, bytes: Bytes)`, `get(&self, key, range: Option<ByteRange>) -> ByteStream`,
    `head(&self, key) -> Option<BlobMeta>`, `delete_many(&self, keys: &[ChunkKey])`;
    `list` comes in Task 5.
  - `chunks::read::stream_range(blobs, prefix, tenant, manifest: &Manifest, range: Option<ByteRange>) -> AppResult<ByteStream>`:
    async; it awaits the first chunk's GET before the response starts (so a missing first
    chunk is a `500`), then streams in order with 4 GETs in flight.
  - `store::object_queue::queue_dropped(conn, tenant, ids: &[Uuid]) -> AppResult<()>`: the spec
    §2 upsert (`DISTINCT`, `ORDER BY`, `greatest`, `clock_timestamp()`), the only way an id
    reaches the queue; stale uploads use it too.
  - Delete worker: `claim_due_deletes(db, tenant) -> AppResult<Vec<Claimed>>` with
    `Claimed { id: Uuid, next_attempt_at: DateTime<Utc> }`;
    `check_claimed_on(conn: &mut PgConnection, claimed: &[Claimed]) -> AppResult<Vec<Uuid>>`
    (one statement: the function's answer joined with the rows still at their claimed
    `next_attempt_at`; if `current_setting('mindmount.tenant', true)` is unset or empty it logs
    an error, counts the batch as failed and returns nothing); `check_claimed(db, tenant, claimed)`
    wraps it in `tenant_tx`; `settle_claimed(db, tenant, claimed, deleted: &[Uuid], failed: HashMap<Uuid, BlobError>)`
    deletes the deleted ids' rows and the other claimed rows still at their claimed value,
    locking in `chunk_id` order (`SELECT … ORDER BY chunk_id FOR UPDATE`, then `DELETE`), and
    backs off the failed. `run_delete_pass_for_tenant` = claim → check → `delete_many` → settle.

- [ ] **Step 1: Write the failing tests:**
  - `tests/it/chunks/storage.rs`:
    - `a_new_upload_is_cut_into_4_mib_chunks`: a 9 MiB `PUT` stores 3 chunk ids, block hashes
      match `ContentHasher`, the objects exist under `tenants/{t}/chunks/`, and reading back
      (whole, and a `Range` across chunks 1–2) returns the bytes.
    - `a_streamed_upload_of_unknown_length_registers_its_chunks_before_writing_them` (a gated
      `BlobStore` wrapper, as `GatedUpload` in `tests/it/object_queue.rs:88`, sees each id in
      `object_uploads` before its `put`).
    - `a_restore_reuses_the_versions_manifest_and_writes_no_chunk`
      (`mindmount_object_bytes_written_total` unchanged).
    - `stat_and_listings_carry_no_manifest`.
    - `a_missing_chunk_is_500_before_the_first_byte` (object deleted behind the server; the
      log line names the tenant and chunk id, not the endpoint).
  - `tests/it/chunks/release.rs`:
    - `a_save_queues_only_the_ids_it_dropped`; `a_delete_without_history_queues_every_id`.
    - `the_worker_deletes_unused_ids_and_drops_rows_of_held_ones`.
    - `a_requeue_between_claim_and_check_keeps_the_object` and
      `a_requeue_between_check_and_settle_keeps_the_row` (the test calls `claim_due_deletes`,
      re-queues with `queue_dropped`, then `check_claimed` and `settle_claimed`).
    - `the_check_with_no_tenant_set_deletes_nothing_and_logs_an_error` (`check_claimed_on` on a
      plain transaction; `log_capture`).
  - `tests/it/chunks/races.rs` (each ends with every manifest id having an object; Task 5
    replaces that with `check_tenant`):
    - `a_restore_racing_expiry_of_its_version_keeps_its_chunks`;
    - `a_folder_restore_racing_expiry_of_its_versions_keeps_their_chunks`;
    - `expiry_racing_a_save_deletes_no_held_chunk`;
    - `a_restore_right_after_a_save_succeeds` (history on; no `503`);
    - `a_download_started_before_its_version_expires_completes`.
    Every wait on another task is under `tokio::time::timeout`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::`. Expected: FAIL.
- [ ] **Step 3: Migration, second part (spec §1):** drop `object_key` from `nodes` and
  `versions` with every check and index naming it; add the pairing checks and the 0008/0009
  checks again with `chunk_ids` (spec §1 list, by name); `object_uploads` and `object_deletes`
  re-keyed `(tenant_id, chunk_id uuid)`; drop and create `mindmount_feed_groups` without
  `object_key`.
- [ ] **Step 4: Storage code:** `ChunkKey`, the slimmer `BlobStore` (multipart, compose and
  presign removed, with `S3_MIN_PART_BYTES`, `S3_MAX_PARTS`, `S3_MAX_COPY_PART_BYTES`,
  `MAX_FILE_BYTES_CEILING` and its config check), the chunked `ingest`, the manifest loads,
  `NODE_COLUMNS` / `FILE_RETURNING` / `VERSIONS_SQL` / `PAST_FILES_SQL` without `object_key`
  (keeping their lateral primary-key probes), every writer copying `chunk_ids` + `content_blocks`
  from the row it holds (restore, folder restore, baseline, version rows), reads through
  `stream_range`, `?redirect=presigned` and `presign_ttl` gone, `delta::apply` on its
  stream-copy path for every base (Task 3 makes it a block builder). Config:
  `upload_part_bytes`, `presign_ttl_secs` removed; `upload_parts_in_flight` renamed
  `upload_chunks_in_flight` (default 4). Telemetry: `how="copied"` removed;
  `mindmount_object_requests_total{op}` added. Glossary: "Blob" removed; "Pending upload",
  "Read rule", "Restore", "Upload rule", "Inline content", "Searchable text", "Version" and
  "Content hash" say chunks and manifests.
- [ ] **Step 5: Release code:** every former `release_keys` / `lock_keys` caller collects the ids
  leaving its rows and calls `queue_dropped` once at the end of its transaction; `lock_keys`,
  `release_keys(_locked)`, `RELEASE_KEYS_SQL`, `QUEUE_DELETE_SQL`, `LockClass::Key`,
  `KEY_NOT_QUEUED` and `reused_key_queued` deleted; a copy of ids always reads them from a row
  locked `FOR SHARE` or `FOR UPDATE` in the same transaction (the doc comment on
  `queue_dropped` states the invariant). `Released.bytes_queued`, `ExpiryPass.bytes_queued`
  and the job log field removed; `HISTORY_SIZE_SQL` documented as logical bytes. The worker as
  in Interfaces. Glossary "Delete queue" updated.
- [ ] **Step 6:** `cargo test -p mindmount-server --test it` (whole binary). Expected: PASS.
- [ ] **Step 7: Query plans:** the seed and the `OBJECT_KEY_INDEX` cases move to `chunk_ids`
  and the manifest probes; add `queue_dropped` (1,000 ids), `check_claimed_on` and the two
  manifest loads. Run `cargo test -p mindmount-server --test query_plans`. Expected: PASS.
- [ ] **Step 8:** Commit(s): `feat(server)!: files over the inline limit are manifests of 4 MiB chunks`.

### Task 3: The delta writes only the blocks it touches

**Files:**
- Create: `src/chunks/build.rs`.
- Modify: `src/delta/apply.rs`, `src/delta/rehash.rs`, `src/api/patch.rs`; glossary "Delta write".
- Test: `tests/it/chunks/delta.rs`.

**Interfaces:**
- Consumes: `Manifest`, `ChunkUploads`, `BlobStore`.
- Produces: `chunks::build::build_from_delta(state, tenant, base: &Manifest, body: DeltaReader, limits, expected) -> AppResult<Ingested>`:
  output block i keeps base id i and hash i when its `COPY` commands cover exactly base block i
  at the same position; any other block is built (base bytes read by ranged GETs of only the
  chunks the copies name), hashed and uploaded as a new chunk. An output within the inline
  limit is inline as today.

- [ ] **Step 1: Write the failing tests** (`mindmount_object_bytes_written_total` and
  `mindmount_object_requests_total` read around each write):
  - `an_append_of_1_kb_to_a_12_mib_file_writes_one_chunk`: bytes written ≤ 4 MiB; ids 0–1 kept.
  - `an_in_place_write_writes_only_its_block`; `scattered_writes_write_only_touched_blocks`
    (bytes written ≤ 4 MiB × touched blocks).
  - `a_fully_overwritten_block_reads_no_base_bytes` (no `get` for that chunk).
  - `a_block_copied_from_another_position_is_a_new_chunk`.
  - `a_delta_onto_a_replaced_base_is_refused_and_its_chunks_queued`: a gated `BlobStore`
    (Task 2's wrapper) holds the delta's last `put` while another `PUT` replaces the base; the
    delta answers `412`; within a bounded wait, its new ids are in `object_deletes` and in no
    manifest.
  - `the_content_hash_after_a_delta_matches_a_full_upload`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::delta::`. Expected: FAIL.
- [ ] **Step 3:** Implement `build_from_delta`; `apply_delta` calls it for a manifest base and
  keeps its stream path for an inline base. It holds no lock while it builds; `patch_file`'s
  transaction locks the node and checks the version (spec §2, last bullet).
- [ ] **Step 4:** Same command, then the whole `it` binary. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server): a delta writes new chunks only for the blocks it touches`.

### Task 4: `?manifest` and the copy route

**Files:**
- Modify: `crates/mindmount-proto/src/{types,wire}.rs`, `src/api/{files,patch}.rs`,
  `src/store/write.rs`, `src/openapi.rs`, `crates/mindmount-client/src/endpoints/files.rs`.
- Test: `tests/it/chunks/{manifest_route,copy}.rs`, `tests/openapi.rs`.

**Interfaces:**
- Consumes: Task 2's proto `Manifest`.
- Produces:
  - proto: `pub struct WrittenWithManifest { #[serde(flatten)] pub meta: EntryMeta, pub manifest: Manifest }`;
    `wire::COPY_SOURCE_HEADER = "x-mindmount-copy-source"`,
    `wire::COPY_SOURCE_IF_MATCH_HEADER = "x-mindmount-copy-source-if-match"`.
  - client (new methods; `put_with`, `patch` and the CLI are unchanged):
    `Client::manifest(&self, path: &FsPath, if_match: &ETag) -> Result<Manifest>`;
    `Client::put_with_manifest(&self, path, body, opts: &WriteOptions) -> Result<WrittenWithManifest>`;
    `Client::patch_with_manifest(&self, path, body, result_len, if_match, expected_hash, key) -> Result<WrittenWithManifest>`;
    `Client::copy(&self, source: &FsPath, source_if_match: Option<&ETag>, dest: &FsPath, opts: &WriteOptions) -> Result<WrittenWithManifest>`.
- [ ] **Step 1: Write the failing tests:**
  - `manifest_route.rs`: `get_manifest_lists_chunks_in_order` (with `If-Match`; `412` on a stale
    tag; `at=` a past version); `an_inline_file_has_an_empty_manifest`;
    `put_and_patch_with_manifest_return_it`.
  - `copy.rs`: `a_copy_to_a_new_path_writes_no_chunk_and_reads_back_identical` (a `create`
    change); `a_copy_over_an_existing_empty_file_is_a_write`; `an_unreadable_source_is_404`
    (same body as a missing one); `a_stale_source_if_match_is_412`;
    `a_copy_header_with_a_body_is_400`; `an_inline_source_copies_its_bytes_and_text`;
    `a_copy_in_a_versioned_folder_makes_a_version`;
    `a_replayed_copy_under_one_idempotency_key_returns_the_first_answer` (and another source
    under the same key is refused, as key reuse is today);
    `a_copy_racing_a_save_that_drops_the_sources_chunks_keeps_them` (ends with every manifest
    id having an object; Task 5 switches it to `check_tenant`).
  - `openapi.rs`: the two headers and `manifest` on `PUT`, `manifest` on `GET`, no `redirect`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::manifest_route:: chunks::copy::`. Expected: FAIL.
- [ ] **Step 3:** Implement `?manifest` on `GET` (read path, same transaction) and on
  `PUT`/`PATCH`; the copy branch of `put_file` (source path lock shared, destination exclusive,
  in lock order; source node `FOR SHARE`; the idempotency request hash includes both copy
  headers). Then the client methods.
- [ ] **Step 4:** Same command, the whole `it` binary, `--test openapi`, `--test query_plans`.
  Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server,client): ?manifest and copies by reference`.

### Task 5: The check command

**Files:**
- Create: `src/chunks/check.rs`, `src/bin/mindmount-server/chunks.rs`.
- Modify: `src/blobs/{mod,s3}.rs` (`list`), `src/bin/mindmount-server/main.rs`,
  `tests/it/chunks/{races,copy}.rs` (end with `check_tenant`).
- Test: `tests/it/chunks/check.rs`, `tests/it/commands.rs`.

**Interfaces:**
- Produces:
  - `BlobStore::list(&self, prefix: &str) -> BoxStream<'static, Result<ChunkKey, BlobError>>`
    (S3 `ListObjectsV2`, paged, in key order).
  - `chunks::check::check_tenant(db: &Db, blobs: &dyn BlobStore, prefix: &str, tenant: TenantId, queue_orphans: bool) -> AppResult<CheckReport>`;
    `CheckReport { orphans: Vec<Uuid>, missing: Vec<Missing>, listed: usize }`;
    `Missing { chunk: Uuid, holder: Holder }`, `enum Holder { Node(NodeId), Version(ChangeId) }`.
  - The command `mindmount-server chunks check [--tenant T] [--queue-orphans]`: one JSON line
    per finding (`{"tenant", "kind": "orphan"|"missing", "chunk", "holder"}`), a summary line;
    exit 1 when there is a finding.
- [ ] **Step 1: Write the failing tests:** `an_object_in_no_manifest_is_an_orphan`;
  `a_pending_upload_and_a_queued_id_are_not_orphans`; `an_id_with_no_object_is_missing`;
  `a_release_racing_the_listing_is_not_reported_missing` (a gated `BlobStore` holds the
  listing while the worker deletes; fresh manifest read and `head`);
  `queue_orphans_queues_and_never_deletes`; in `commands.rs`,
  `chunks_check_prints_json_lines_and_exits_1_on_a_finding` and `…_exits_0_when_clean`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::check:: commands::`. Expected: FAIL.
- [ ] **Step 3:** Implement spec §7: list first (the listed ids as a sorted set, 16 bytes
  each); then one `REPEATABLE READ` snapshot streaming manifests, `object_uploads` and
  `object_deletes` with `fetch` (never `fetch_all`); `head` before reporting. `--help` says that
  only `--queue-orphans` changes anything, and that it only queues.
- [ ] **Step 4:** Same command, then `chunks::` and the whole `it` binary. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server): chunks check reports orphans and missing chunks`.

### Task 6: The mount's chunk cache and manifests

**Files:**
- Modify: `crates/mindmount-mount/src/{content,config,remote}.rs`,
  `core/{read,chunk_fetches,file_table,mod}.rs`, `core/write/{holes,rewrite,upload}.rs`,
  `docs/specs/2026-10-24-mindmount-mount-design.md` ("Content cache", line 330, "Large files"),
  `README.md` ("Mount"), glossary ("Content cache"; a new entry only if "range" is used as a
  term beyond the mount code; "range delta" keeps its meaning).
- Test: `crates/mindmount-mount/tests/it/chunk_cache.rs` (new); `read_large.rs`, `partial.rs`,
  `rewrite.rs`, `delta.rs` updated.

**Interfaces:**
- Consumes: `Client::manifest`, `Client::put_with_manifest`, `Client::patch_with_manifest`.
- Produces:
  - `enum ContentKey { Whole { node: NodeId, version: Version }, Range { chunk: Uuid, index: u8 } }`;
    `RANGE_BYTES: u64 = 1 << 20`; `RANGES_PER_CHUNK: u64 = 4`.
  - `file_table::note_served` takes the served (node, version) as its own argument, not from the
    cache key, so the kernel's page cache is still dropped on a version change
    (`core/file_table.rs:130-131`).
  - `MountCore::manifest_for(&self, ino, node, version, etag) -> Result<Arc<Manifest>, Errno>`:
    the bounded map (`MANIFESTS_KEPT = 256`) or one `GET ?manifest`; `chunk_bytes` ≠
    `BLOCK_BYTES` gives `EIO` and one log line.
  - Test seam `MountCore::remove_cached_range(chunk: Uuid, index: u8)` replaces
    `remove_cached_chunk(node, version, index)` (`core/mod.rs:296-305`).
  - `range_chunk_bytes` (config field, setting, docs, test) deleted.
- [ ] **Step 1: Write the failing tests** (`chunk_cache.rs`, with the test server):
  - `opening_a_large_file_fetches_nothing`; `the_first_read_fetches_the_manifest_once`.
  - `a_second_mount_fetches_only_changed_ranges`: a 12 MiB file read whole by mount A; mount B
    writes 4 KiB in chunk 1; A re-reads the whole file: exactly one `?manifest` request and
    the `RANGES_PER_CHUNK` (4) range requests of the new chunk 1, no others; bytes equal.
  - `a_version_change_drops_the_kernel_copy` (`RecordingNotifier` sees the inode
    invalidation after B's save, as today).
  - `own_save_warms_the_cache` (after a save, reading the written range sends no request).
  - `an_r_plus_open_fetches_nothing_and_its_first_hole_read_fetches_the_manifest`.
  - `a_manifest_with_another_chunk_bytes_fails_with_eio`.
- [ ] **Step 2:** `cargo test -p mindmount-mount --test it chunk_cache::`. Expected: FAIL.
- [ ] **Step 3:** Implement: ranged reads key by (chunk id, range) through `manifest_for`;
  hole reads (`holes.rs`) and the rewrite signature (`rewrite.rs`) read the base the same way;
  a save of a file over `whole_file_max_bytes` uses the `_with_manifest` client calls and, off
  the reply path, caches every range the buffer fully holds (written bytes plus cached base
  ranges for holes), then stores the new manifest in the map. Mount spec, README and glossary
  updated in this task.
- [ ] **Step 4:** Same command, then `cargo test -p mindmount-mount --test it`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(mount): large files are cached by chunk id and 1 MiB range`.

### Task 7: `copy_file_range`

**Files:**
- Create: `crates/mindmount-mount/src/core/copy.rs`.
- Modify: `crates/mindmount-mount/src/adapter.rs` (`copy_file_range`), `core/mod.rs`,
  `core/write/open.rs` (reuse the `hides` wait), `remote.rs` (`RequestKind::Copy`, so status
  request counts show copies), the mount spec ("Copies", "Known limitations": files over
  `u32::MAX` bytes copy normally), `README.md`.
- Test: `crates/mindmount-mount/tests/it/copy.rs`.

**Interfaces:**
- Consumes: `Client::copy`.
- Produces: `MountCore::copy_file_range(&self, ino_in: Ino, fh_in: Fh, off_in: u64, ino_out: Ino, fh_out: Fh, off_out: u64, len: u64) -> Result<u32, Errno>`.
  A whole-file copy: offsets 0, the destination of size 0 with no unsaved bytes, `len` ≥ the
  source's size, and the size fits `u32` (`ReplyWrite::written`'s type). The adapter answers
  `reply.written(n)` or `reply.error(EOPNOTSUPP)`, never `ENOSYS`.
- [ ] **Step 1: Write the failing tests:**
  - `a_whole_file_copy_is_one_request_and_writes_nothing` (the destination reads back
    identical; its write state is clean at the copied version);
  - `cp_to_a_new_path_then_release_keeps_the_copy` (`O_CREAT|O_TRUNC` destination, local and
    unsaved; after the copy, release and a sync, the server holds the source's content and no
    `PUT` with a body was sent; the queued create is awaited or dropped);
  - `cp_over_an_existing_file_with_a_pending_truncate_copies`;
  - `a_source_with_unsaved_edits_is_saved_first`;
  - `a_copy_waits_for_a_queued_delete_of_the_destination`;
  - `a_non_zero_offset_is_eopnotsupp`; `a_short_len_is_eopnotsupp`;
    `a_failed_copy_request_is_eopnotsupp`; `the_handler_uses_both_folders`.
- [ ] **Step 2:** `cargo test -p mindmount-mount --test it copy::`. Expected: FAIL.
- [ ] **Step 3:** Implement spec §6 "`copy_file_range`" (steps 1–3). Read the kernel source of
  the e2e image's kernel (`fs/fuse/file.c`) and confirm two facts in the commit message: the
  `EOPNOTSUPP` fallback to a splice copy, and what fuser 0.18 answers to a 64-bit copy request.
  If either differs from the spec, stop and tell the team lead.
- [ ] **Step 4:** Same command, then the whole mount `it` binary. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(mount): whole-file copy_file_range copies by reference`.

### Task 8: e2e and the benchmark steps

**Files:**
- Create: `docker/mount-e2e/tests/test_chunks.py`,
  `docker/mount-bench/suite/large/{reread,copy,cold-reads,sqlite-history}.mjs`.
- Modify: `docker/mount-e2e/docker-compose.yaml` and `tests/conftest.py` (the server's metrics
  listener reachable from the runner, and a `server_metric(name, labels)` helper);
  `docker/mount-bench/suite/{steps,metrics,report}.mjs`, `run.sh` (`chunks check` after the
  large group; Postgres sizes; `pgstattuple` installed in the bench database at set-up),
  `docker/mount-bench/README.md`.
- [ ] **Step 1: e2e tests** (`test_chunks.py`):
  - `test_cp_of_1_gib_writes_no_chunk`: bytes equal; `mindmount_object_bytes_written_total`
    unchanged; the mount's status shows one `copy` request.
  - `test_range_copy_succeeds_through_the_kernel`: Python `os.copy_file_range` with an offset
    succeeds, bytes equal, no `copy` request counted; a later whole-file `cp` is one `copy`
    request.
  - `test_second_mount_rereads_only_changed_ranges`: after a 4 KiB commit on mount B, mount A's
    re-read receives about one chunk (4 MiB) plus the manifest, not the file.
  Run `timeout 30m docker/mount-e2e/run.sh -k test_chunks`. Expected: PASS.
- [ ] **Step 2: Benchmark steps:** "a second mount re-reads the 1 GiB file after a small
  commit" (received bytes), "`cp` a 1 GiB file", "cold random 4 KiB reads across 1 GiB",
  "re-read a 6 MiB file after a small commit", and "SQLite, 50 commits with history on"
  (reported only; the compared SQLite step keeps 3 commits, history off). The report adds per
  save: object-storage bytes and requests, the manifest response size; after the group:
  `pg_relation_size` summed over `pg_partition_tree` for `nodes`, `versions`, their GIN
  indexes and `object_deletes`, `pgstatginindex` per partition index, `object_deletes` rows,
  delete-worker durations, and the `chunks check` exit status. Check with
  `timeout 20m run.sh --smoke --profile local --group large`.
- [ ] **Step 3:** Commit: `test(e2e,bench): chunked storage scenarios and reports`.

### Task 9: Docs, final checks and the runs

**Files:** server spec (data model, API table, delete worker, check command), change-feed spec
line 958, file-history spec (versions share chunks by reference; initiative 4 decision 5
reversed), README API list.

- [ ] **Step 1:** Update the docs above. `grep -rn "object_key\|presign\|part copy\|range_chunk_bytes" README.md docs/glossary.md crates`
  shows nothing left. In the server spec's API table, data model and delete-worker sections,
  and in the file-history spec, every remaining match is rewritten or marked as history
  ("before chunked storage, …"); other specs and plans are design records and stay.
- [ ] **Step 2:** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; the
  CLI dependency check; `timeout 90m cargo test --workspace`; `timeout 45m docker/mount-e2e/run.sh`.
  Expected: all PASS; the pjdfstest baseline unchanged.
- [ ] **Step 3:** `run.sh --profile local --group large`, then `--profile cloud-like --group large`,
  each under `timeout 45m`, alone; `run.sh compare` against Task 0's runs. Record the goal
  numbers (spec "Done when") and `chunks check` = 0. The random-writes miss is accepted by the
  owner (#61): report its number against #58's 13.8 s, no issue draft. Every other miss gets an
  issue draft in `target/issue-drafts/` with its numbers. `fastupdate` is already off on both
  GIN indexes (Task 1, read numbers): record the long-history SQLite step's save times to
  confirm that adding GIN entries directly does not slow saves. If
  the numbers favour another `upload_chunks_in_flight`, change the default and record why.
- [ ] **Step 4:** Restore the `Dockerfile` cache id; commit the docs:
  `docs: chunked storage in the server, mount and file-history specs`.
