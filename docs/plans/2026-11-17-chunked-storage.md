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
  (4,194,304); mount cache range 1 MiB (a constant dividing 4 MiB); whole-file read limit
  `whole_file_max_bytes` 8 MiB stays; server read-ahead 4 chunk GETs in flight (constant);
  `OBJECT_DELETE_GRACE` 1 h fixed; delete batch 1,000; `copy_file_range` cap 0xFFFFF000 on 4 KiB
  pages (`u32::MAX` rounded down to the page size); copy headers `x-mindmount-copy-source`,
  `x-mindmount-copy-source-if-match`; manifest JSON
  `{"chunk_bytes", "size", "chunks": [{"id", "hash"}]}`.
- **Security:** `mindmount_unused_chunks` follows 0010's definer rules exactly (spec §1 list,
  including `plan_cache_mode = force_generic_plan`). It takes the tenant only from
  `mindmount.tenant`. No route takes a chunk id. Errors never name the bucket endpoint.
- **SQL over many ids:** every statement that takes an array of ids or paths gets a
  `query_plans` case on the skewed seed (`seed_spread_tenants`: thousands of small tenants in
  every partition) with the plan that actually runs (generic where it runs generic), no
  `Seq Scan`, and the intended index. Every manifest load is a primary-key probe
  (`(tenant_id, id)` or `(tenant_id, change_id)`).
- **Metrics are honest:** a failed check, a failed S3 delete or a skipped batch is counted as
  failed, never as done.
- **Benchmarks:** never the remote-mount profile; always `--profile local` or
  `--profile cloud-like` with `--group large`; 45-minute cap per run (`timeout 45m`); if a run
  hits the cap, stop, rerun with `--smoke`, and tell the team lead.
- **Words:** glossary terms or plain English; no item codes; "server instance", not "pod".
- **Git:** `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5
  <noreply@anthropic.com>`; stage by explicit path; never `git add -A` or a bare `git stash`;
  do not push. The uncommitted `Dockerfile` cache id (`mindmount-target-chunked-storage`, #53)
  stays uncommitted and is restored before the PR.
- **Known flake:** "test environment did not start": rerun that test alone, note it, go on.
- **Decisions this plan made where the spec left room:**
  - Server module `crates/mindmount-server/src/chunks/`: `manifest.rs` (types, load),
    `key.rs` (`ChunkKey`), `upload.rs` (chunked upload), `build.rs` (delta block builder),
    `read.rs` (streamed read), `release.rs` (queue and worker check), `check.rs` (the check
    command's logic). `blobs/` keeps the `BlobStore` trait and its S3 implementation.
  - `upload_chunks_in_flight` default 4 (the benchmark may change it in Task 8).
  - The mount keeps manifests in a bounded LRU of 256 entries (`MANIFESTS_KEPT`).
  - The SQLite step's long history: `BENCH_SQLITE_COMMITS=50` in a folder with history on.

## Review Focus

1. **A save racing expiry of a version that shares its chunks.** Nothing the live file holds is
   deleted. Task 2: `expiry_racing_a_save_deletes_no_held_chunk`.
2. **A chunk re-queued between the worker's claim and check.** Its object survives the full
   grace. Task 2: `a_requeue_between_claim_and_check_keeps_the_object`.
3. **A restore right after a save with history on** (ids of the restored version sit in the
   queue). It succeeds. Task 2: `a_restore_right_after_a_save_succeeds`.
4. **A delta whose base was replaced while it built.** `412`, and the chunks it uploaded are
   queued, never adopted. Task 3: `a_delta_onto_a_replaced_base_is_refused_and_its_chunks_queued`.
5. **A second mount reading a large file after a small commit elsewhere.** It fetches only the
   changed ranges it reads, and never serves a range of the old version as the new one. Task 6:
   `a_second_mount_fetches_only_changed_ranges`.

## File Structure

| File | Responsibility |
|---|---|
| `migrations/0011_chunked_storage.sql` (new) | columns, checks, GIN, queues by `chunk_id`, `mindmount_unused_chunks`, `mindmount_feed_groups` re-created |
| `crates/mindmount-proto/src/types.rs`, `wire.rs` | `Manifest`, `ManifestChunk`; `COPY_SOURCE_HEADER`, `COPY_SOURCE_IF_MATCH_HEADER` |
| `crates/mindmount-server/src/chunks/*.rs` (new) | spec §1–§4, §7 server logic |
| `crates/mindmount-server/src/blobs/{mod,s3}.rs` | `BlobStore` = put, get, head, delete_many; `s3_compose.rs` deleted |
| `crates/mindmount-server/src/delta/` | `apply.rs` uses `chunks::build`; `part_copy.rs`, `plan.rs` deleted |
| `crates/mindmount-server/src/{ingest,config,telemetry,expiry}.rs`, `store/{object_queue,write,versions,node,history,at,restore/*,history_policy,moves,folders,files,batch/bulk}.rs`, `api/{files,patch,responses}.rs` | the switch from keys to manifests |
| `crates/mindmount-server/src/bin/mindmount-server/chunks.rs` (new), `main.rs` | `chunks check` |
| `crates/mindmount-client/src/endpoints/files.rs` | `manifest`, `put_with` / `patch` returning a manifest, `copy` |
| `crates/mindmount-mount/src/{content,config,remote}.rs`, `core/{read,chunk_fetches}.rs`, `core/write/{holes,rewrite,upload}.rs`, `core/copy.rs` (new), `adapter.rs` | chunk-id cache, manifests, warming, `copy_file_range` |
| `crates/mindmount-server/tests/it/chunks/*.rs` (new), `tests/query_plans.rs`, `tests/openapi.rs` | server tests |
| `crates/mindmount-mount/tests/it/{chunk_cache,copy}.rs` (new) | mount core tests |
| `docker/mount-e2e/tests/test_chunks.py` (new) | e2e |
| `docker/mount-bench/suite/{steps,metrics,report}.mjs`, `suite/large/*.mjs`, `run.sh`, `README.md` | new steps and reports |

---

### Task 0: Baseline (no code change)

Already started by the tech lead on the design commit (see the handoff note): image build, then
`run.sh --profile local --group large` and `run.sh --profile cloud-like --group large`, each
under `timeout 45m`, alone on the box.

- [ ] **Step 1:** Read the result paths from the handoff note and write
  `target/bench/chunked-storage-baseline.md` (git-ignored): per-step wall time, saves, `tx_bytes`,
  `mindmount_object_bytes_written_total` by `how`, the set that ran, and the result paths. If the
  runs failed or hit the cap, rerun them the same way before Task 1 and say so to the team lead.

### Task 1: The schema's new parts and the check function

**Files:**
- Create: `migrations/0011_chunked_storage.sql`, `crates/mindmount-server/src/chunks/{mod,release}.rs`.
- Modify: `crates/mindmount-server/src/lib.rs`, `tests/query_plans.rs`.
- Test: `tests/it/chunks/{mod,unused}.rs` (add `mod chunks;` to `tests/it/main.rs`).

**Interfaces:**
- Produces:
  - `pub const UNUSED_CHUNKS_QUERY: &str` in `chunks::release`: the function's statement (spec §1),
    found verbatim in the migration by a test.
  - `pub async fn unused_chunks(conn: &mut PgConnection, ids: &[Uuid]) -> AppResult<Vec<Uuid>>`:
    `SELECT id FROM mindmount_unused_chunks($1::uuid[]) AS id`.

- [ ] **Step 1: Write the failing tests** in `tests/it/chunks/unused.rs` (rows inserted directly
  with SQL as the table owner, since no writer produces `chunk_ids` yet):
  - `unused_chunks_answers_ids_no_node_and_no_version_hold`: ids held by a node, by a version
    only, by both, and by none; only the last comes back; an id given twice comes back once.
  - `unused_chunks_reads_only_the_current_tenant`: the same id held by tenant B only is
    "unused" with tenant A set; held by A, never unused.
  - `unused_chunks_answers_nothing_with_no_tenant_set`.
  - `public_cannot_execute_unused_chunks`; `the_app_role_still_cannot_read_other_tenants_nodes`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::unused::`. Expected: FAIL.
- [ ] **Step 3: Write the migration's first part:** `chunk_ids uuid[]` on `nodes` and `versions`
  (no NULL element, at least one element), the checks pairing it with `content_blocks` (spec §1,
  the first two bullets), the two GIN indexes, and the function with 0010's rules plus
  `SET plan_cache_mode = force_generic_plan`, `REVOKE`, `GRANT`. The header comment states the
  invariant (spec §1) and that the schema now has two definer functions, each a fixed read.
  `object_key` stays until Task 2.
- [ ] **Step 4:** Same command. Expected: PASS.
- [ ] **Step 5: Query plans.** Add `unused_chunks_probe_the_gin_index_among_many_tenants`: plan
  `UNUSED_CHUNKS_QUERY` as the owner with `apply_function_settings(tx, "mindmount_unused_chunks(uuid[])")`,
  generic, for the spread tenant and for the large seeded tenant, with 1,000 ids and with
  statistics taken before the seed grew (stale). Both arms must use `nodes_chunk_ids` /
  `versions_chunk_ids` (`Bitmap Index Scan` on the GIN index), no `Seq Scan`, and prune to one
  partition. Assert the constant appears in `0011_chunked_storage.sql`. Run
  `cargo test -p mindmount-server --test query_plans`. If the planner picks the tenant btree,
  switch to the spec's fallback (a `btree_gin` index on `(tenant_id, chunk_ids)`, `CREATE
  EXTENSION btree_gin` in 0011) and say so in the commit message.
- [ ] **Step 6:** Commit: `feat(server): chunk_ids columns and the unused-chunk check`.

### Task 2: Chunks replace blobs on the server, with release by queue

The switch. The `it` binary is green at the end of the task; the task may commit in steps.

**Files:**
- Modify: `migrations/0011_chunked_storage.sql` (second part), `src/blobs/{mod,s3}.rs`, delete
  `src/blobs/s3_compose.rs`, `src/delta/{mod,apply}.rs`, delete `src/delta/{part_copy,plan}.rs`,
  `src/ingest.rs`, `src/config.rs`, `src/telemetry.rs`, `src/expiry.rs`,
  `src/store/{object_queue,write,versions,node,history,at,history_policy,moves,folders,files}.rs`,
  `src/store/restore/*.rs`, `src/store/batch/bulk.rs`, `src/api/files.rs`, `src/feed/groups.rs`
  (the stat text without `object_key`).
- Create: `src/chunks/{manifest,key,upload,read}.rs`.
- Test: `tests/it/chunks/{storage,release,races}.rs`; existing tests updated where they name
  `object_key`, `BlobKey`, part copy or presign (`blobs.rs`, `object_queue.rs`, `ingest.rs`,
  `files_patch.rs`, `files_read.rs`, `history/at.rs`, `isolation.rs`, `schema.rs`).

**Interfaces:**
- Consumes: Task 1's `unused_chunks`.
- Produces:
  - `chunks::key::ChunkKey` (replaces `BlobKey`): `fn new(prefix: &str, tenant: TenantId, id: Uuid) -> Self`, `fn as_str(&self) -> &str`; canonical `object_store` form; `{prefix}/tenants/{tenant}/chunks/{id}`.
  - `chunks::manifest::Manifest { ids: Vec<Uuid>, blocks: BlockHashes, size: u64 }` with
    `fn chunk_count(&self) -> usize`, `fn to_wire(&self) -> mindmount_proto::types::Manifest`,
    and `pub async fn load_node_manifest(conn, tenant, node: NodeId) -> AppResult<Option<Manifest>>`,
    `pub async fn load_version_manifest(conn, tenant, change: ChangeId) -> AppResult<Option<Manifest>>`
    (primary-key probes).
  - `ingest::Stored::Chunks(Manifest)` replaces `Stored::Blob(StoredObject)`; `Ingested.upload`
    becomes `Option<ChunkUploads>` (one guard for all of a request's chunk ids: one register,
    one heartbeat, one adopt statement).
  - `BlobStore`: `put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError>`,
    `get(&self, key, range: Option<ByteRange>) -> Result<ByteStream, BlobError>`,
    `head(&self, key) -> Result<Option<BlobMeta>, BlobError>`, `delete_many(&self, keys: &[ChunkKey])`.
  - `chunks::read::stream_range(blobs, prefix, tenant, manifest: &Manifest, range: Option<ByteRange>) -> ByteStream`
    (4 chunk GETs in flight, in order).
  - `store::object_queue::queue_dropped(conn, tenant, ids: &[Uuid]) -> AppResult<()>`: the
    spec §2 upsert (`DISTINCT`, `ORDER BY`, `greatest`). The only way an id reaches the queue.
  - Delete worker: `claim_due_deletes(db, tenant) -> AppResult<Vec<Claimed>>` with
    `Claimed { id: Uuid, next_attempt_at: DateTime<Utc> }`; `check_claimed(db, tenant, &[Claimed]) -> AppResult<Vec<Uuid>>`
    (one statement in `tenant_tx`: the function joined with the rows still at their claimed
    `next_attempt_at`); `settle_claimed(db, tenant, &[Claimed], deleted: &[Uuid], failed: HashMap<Uuid, BlobError>)`.
    `run_delete_pass_for_tenant` calls claim → check → `delete_many` → settle.

- [ ] **Step 1: Write the failing tests:**
  - `tests/it/chunks/storage.rs`:
    - `a_new_upload_is_cut_into_4_mib_chunks`: a 9 MiB `PUT` stores 3 chunk ids, block hashes
      match `ContentHasher`, the S3 objects exist under `tenants/{t}/chunks/`, and reading back
      (whole and a `Range` across chunks 1–2) returns the bytes.
    - `a_restore_reuses_the_versions_manifest_and_writes_no_chunk`
      (`mindmount_object_bytes_written_total` unchanged).
    - `stat_and_listings_carry_no_manifest`.
    - `a_missing_chunk_is_500_before_the_first_byte` (the object deleted behind the server's
      back; the log line names the tenant and chunk id, not the endpoint).
  - `tests/it/chunks/release.rs`:
    - `a_save_queues_only_the_ids_it_dropped`; `a_delete_without_history_queues_every_id`.
    - `the_worker_deletes_unused_ids_and_drops_rows_of_held_ones`.
    - `a_requeue_between_claim_and_check_keeps_the_object` and
      `a_requeue_between_check_and_settle_keeps_the_row` (the test calls `claim_due_deletes`,
      re-queues with `queue_dropped`, then `check_claimed` and `settle_claimed` itself).
    - `the_worker_with_no_tenant_set_deletes_nothing_and_logs_an_error` (calls the check on a
      plain transaction; `log_capture`).
  - `tests/it/chunks/races.rs` (each ends with `chunks::check` once Task 5 exists; until then
    with a direct "every manifest id has an object" assertion):
    - `a_restore_racing_expiry_of_its_version_keeps_its_chunks`.
    - `expiry_racing_a_save_deletes_no_held_chunk`.
    - `a_restore_right_after_a_save_succeeds` (history on; no `503`).
    - `a_download_started_before_its_version_expires_completes`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::`. Expected: FAIL.
- [ ] **Step 3: Migration, second part (spec §1):** drop `object_key` from `nodes` and
  `versions` with every check and index naming it; add back the checks with `chunk_ids` (spec
  §1 list, by name); `object_uploads` and `object_deletes` re-keyed `(tenant_id, chunk_id uuid)`;
  drop and create `mindmount_feed_groups` without `object_key` (its texts move to the
  `feed::groups` constants the existing test finds, now in 0011).
- [ ] **Step 4: Storage code:** `ChunkKey`, the slimmer `BlobStore` (multipart, compose and
  presign removed, with `S3_MIN_PART_BYTES`, `S3_MAX_PARTS`, `S3_MAX_COPY_PART_BYTES`,
  `MAX_FILE_BYTES_CEILING` and its config check), the chunked `ingest` (`upload_chunks_in_flight`
  PUTs at once, the inline rule unchanged), `Manifest` loads, `NODE_COLUMNS` /
  `FILE_RETURNING` / `VERSIONS_SQL` / `PAST_FILES_SQL` without `object_key` (keeping their
  lateral primary-key probes), every writer copying `chunk_ids` + `content_blocks` from the row
  it holds (restore, folder restore, baseline, version rows), reads through `stream_range`, the
  `?redirect=presigned` branch and `presign_ttl` gone, `delta::apply` on its stream-copy path
  for every base (part copy deleted; Task 3 makes it a block builder).
  Config: `upload_part_bytes`, `presign_ttl_secs` removed; `upload_parts_in_flight` renamed
  `upload_chunks_in_flight` (default 4). Telemetry: `how="copied"` removed;
  `mindmount_object_requests_total{op}` added.
- [ ] **Step 5: Release code:** every former `release_keys` / `lock_keys` caller passes the ids
  leaving its rows to `queue_dropped`; `lock_keys`, `release_keys(_locked)`, `RELEASE_KEYS_SQL`,
  `QUEUE_DELETE_SQL`, `LockClass::Key`, `KEY_NOT_QUEUED` and `reused_key_queued` deleted; a copy
  of ids always reads them from a row locked `FOR SHARE` or `FOR UPDATE` in the same transaction
  (doc comment on `queue_dropped` states the invariant). Stale uploads go through
  `queue_dropped`. `Released.bytes_queued` and `ExpiryPass.bytes_queued` removed;
  `HISTORY_SIZE_SQL` documented as logical bytes. The worker as in Interfaces; a failed check
  counts its batch as failed.
- [ ] **Step 6:** `cargo test -p mindmount-server --test it` (whole binary). Expected: PASS.
- [ ] **Step 7: Query plans:** update `OBJECT_KEY_INDEX` cases to the manifest probes; add
  `queue_dropped` (1,000 ids), `check_claimed` and the manifest loads on the skewed seed. Run
  `cargo test -p mindmount-server --test query_plans`. Expected: PASS.
- [ ] **Step 8:** Commit(s): `feat(server)!: files over the inline limit are manifests of 4 MiB chunks`.

### Task 3: The delta writes only the blocks it touches

**Files:**
- Create: `src/chunks/build.rs`.
- Modify: `src/delta/apply.rs`, `src/delta/rehash.rs`, `src/api/patch.rs`.
- Test: `tests/it/chunks/delta.rs`.

**Interfaces:**
- Consumes: `Manifest`, `ChunkUploads`, `BlobStore`.
- Produces: `chunks::build::build_from_delta(state, tenant, base: &Manifest, body: DeltaReader, limits, expected) -> AppResult<Ingested>`:
  output block i keeps base id i and hash i when its `COPY` commands cover exactly base block
  i at the same position; any other block is built (base bytes read by ranged GETs of only the
  chunks the copies name), hashed and uploaded as a new chunk. An output within the inline
  limit is inline as today.

- [ ] **Step 1: Write the failing tests** (`mindmount_object_bytes_written_total` and
  `mindmount_object_requests_total` read around each write):
  - `an_append_of_1_kb_to_a_12_mib_file_writes_one_chunk`: bytes written ≤ 4 MiB; ids 0–1 kept.
  - `an_in_place_write_writes_only_its_block`; `scattered_writes_write_only_touched_blocks`
    (bytes written ≤ 4 MiB × touched blocks).
  - `a_fully_overwritten_block_reads_no_base_bytes` (no `get` request for that chunk).
  - `a_block_copied_from_another_position_is_a_new_chunk`.
  - `a_delta_onto_a_replaced_base_is_refused_and_its_chunks_queued` (`412`; the new ids are in
    `object_deletes`, none in a manifest).
  - `the_content_hash_after_a_delta_matches_a_full_upload`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::delta::`. Expected: FAIL.
- [ ] **Step 3:** Implement `build_from_delta`; `apply_delta` calls it for a manifest base and
  keeps its stream path for an inline base. It holds no lock while it builds; `patch_file`'s
  transaction locks the node and checks the version (spec §2, last bullet).
- [ ] **Step 4:** Same command, then the whole `it` binary. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server): a delta writes new chunks only for the blocks it touches`.

### Task 4: `?manifest` and the copy route

**Files:**
- Modify: `crates/mindmount-proto/src/{types,wire}.rs`, `src/api/{files,patch,responses}.rs`,
  `src/store/write.rs`, `src/openapi.rs`, `crates/mindmount-client/src/endpoints/files.rs`.
- Test: `tests/it/chunks/{manifest_route,copy}.rs`, `tests/openapi.rs`.

**Interfaces:**
- Produces:
  - proto: `pub struct Manifest { pub chunk_bytes: u64, pub size: u64, pub chunks: Vec<ManifestChunk> }`,
    `pub struct ManifestChunk { pub id: Uuid, pub hash: String }` (64 lowercase hex);
    `pub struct WrittenWithManifest { #[serde(flatten)] pub meta: EntryMeta, pub manifest: Option<Manifest> }`;
    `wire::COPY_SOURCE_HEADER = "x-mindmount-copy-source"`,
    `wire::COPY_SOURCE_IF_MATCH_HEADER = "x-mindmount-copy-source-if-match"`.
  - client: `Client::manifest(&self, path: &FsPath, if_match: &ETag) -> Result<Manifest>`;
    `WriteOptions.want_manifest: bool` (adds `?manifest`; `put_with` and `patch` then return
    `WrittenWithManifest`); `Client::copy(&self, source: &FsPath, source_if_match: Option<&ETag>, dest: &FsPath, opts: &WriteOptions) -> Result<WrittenWithManifest>`.
- [ ] **Step 1: Write the failing tests:**
  - `manifest_route.rs`: `get_manifest_lists_chunks_in_order` (with `If-Match`; `412` on a stale
    tag; `at=` a past version); `an_inline_file_has_an_empty_manifest`;
    `put_and_patch_with_manifest_return_it`; `the_cli_write_response_has_no_manifest_field`.
  - `copy.rs`: `a_copy_to_a_new_path_writes_no_chunk_and_reads_back_identical` (a `create`
    change); `a_copy_over_an_existing_empty_file_is_a_write`; `an_unreadable_source_is_404`
    (same body as a missing one); `a_stale_source_if_match_is_412`;
    `a_copy_header_with_a_body_is_400`; `an_inline_source_copies_its_bytes_and_text`;
    `a_copy_in_a_versioned_folder_makes_a_version`;
    `a_replayed_copy_under_one_idempotency_key_returns_the_first_answer` (and a different
    source under the same key is refused as today's key reuse is);
    `a_copy_racing_a_save_that_drops_the_sources_chunks_keeps_them` (Review: release).
  - `openapi.rs`: the two headers and `manifest` on `PUT`, `manifest` on `GET`, no `redirect`.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::manifest_route:: chunks::copy::`. Expected: FAIL.
- [ ] **Step 3:** Implement: `?manifest` on `GET` (read path, same transaction) and on
  `PUT`/`PATCH`; the copy branch of `put_file` (source path lock shared, destination exclusive,
  in lock order; source node `FOR SHARE`; the idempotency request hash includes both copy
  headers). Then the client methods.
- [ ] **Step 4:** Same command, the whole `it` binary, `--test openapi`, `--test query_plans`.
  Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server,client): ?manifest and copies by reference`.

### Task 5: The check command

**Files:**
- Create: `src/chunks/check.rs`, `src/bin/mindmount-server/chunks.rs`.
- Modify: `src/bin/mindmount-server/main.rs`, `tests/it/chunks/races.rs` (call the check).
- Test: `tests/it/chunks/check.rs`.

**Interfaces:**
- Produces: `chunks::check::check_tenant(db: &Db, blobs: &dyn BlobStore, prefix: &str, tenant: TenantId, queue_orphans: bool) -> AppResult<CheckReport>`
  with `CheckReport { orphans: Vec<Uuid>, missing: Vec<(Uuid, ManifestOwner)>, listed: usize }`;
  `BlobStore::list(&self, prefix: &str) -> BoxStream<Result<ChunkKey, BlobError>>` (S3
  `ListObjectsV2`, paged). The command `mindmount-server chunks check [--tenant T]
  [--queue-orphans]` prints one JSON line per finding and a summary line; exit 1 when any
  finding.
- [ ] **Step 1: Write the failing tests:** `an_object_in_no_manifest_is_an_orphan`;
  `a_pending_upload_and_a_queued_id_are_not_orphans`; `an_id_with_no_object_is_missing`;
  `a_release_racing_the_listing_is_not_reported_missing` (fresh manifest read and `head`);
  `queue_orphans_queues_and_never_deletes`; `the_check_holds_only_the_listed_ids`
  (it streams manifests: asserted by a tenant of 5,000 manifest rows and a bounded
  `fetch` page). Each race test in `races.rs` now ends with `check_tenant` reporting nothing.
- [ ] **Step 2:** `cargo test -p mindmount-server --test it chunks::check::`. Expected: FAIL.
- [ ] **Step 3:** Implement as spec §7 (list first; then one `REPEATABLE READ` snapshot; a
  sorted id set; `head` before reporting). The `--help` text says that only `--queue-orphans`
  changes anything, and that it only queues.
- [ ] **Step 4:** Same command, then `chunks::` and the whole `it` binary. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(server): chunks check reports orphans and missing chunks`.

### Task 6: The mount's chunk cache and manifests

**Files:**
- Modify: `crates/mindmount-mount/src/{content,config,remote}.rs`, `core/{read,chunk_fetches,mod}.rs`,
  `core/write/{holes,rewrite,upload}.rs`, `docs/specs/2026-10-24-mindmount-mount-design.md`
  ("Content cache", line 330, "Large files"), `README.md` ("Mount").
- Test: `crates/mindmount-mount/tests/it/chunk_cache.rs` (new); `read_large.rs`, `partial.rs`,
  `rewrite.rs`, `delta.rs` updated.

**Interfaces:**
- Consumes: `Client::manifest`, `WriteOptions.want_manifest`, `WrittenWithManifest`.
- Produces:
  - `ContentKey::Range { chunk: Uuid, index: u8 }` beside `ContentKey::Whole { node, version }`
    (the old `chunk: Option<u64>` form goes); `RANGE_BYTES: u64 = 1 << 20`; `RANGES_PER_CHUNK = 4`.
  - `MountCore::manifest_for(&self, ino, node, version, etag) -> Result<Arc<Manifest>, Errno>`:
    from the bounded map (`MANIFESTS_KEPT = 256`) or one `GET ?manifest`; `chunk_bytes` ≠
    `BLOCK_BYTES` gives `EIO` and one log line.
  - `range_chunk_bytes` (config field, setting, docs, test) deleted; the mount's word for the
    1 MiB unit is "range".
- [ ] **Step 1: Write the failing tests** (`chunk_cache.rs`, with the test server):
  - `opening_a_large_file_fetches_nothing`; `the_first_read_fetches_the_manifest_once`.
  - `a_second_mount_fetches_only_changed_ranges` (12 MiB file; mount B writes 4 KiB in chunk 1;
    mount A re-reads the whole file: requests only for that chunk's touched range, bytes equal).
  - `own_save_warms_the_cache` (after a save, reading the written range sends no request).
  - `an_r_plus_open_fetches_nothing_and_its_first_hole_read_fetches_the_manifest`.
  - `a_manifest_with_another_chunk_bytes_fails_with_eio`.
- [ ] **Step 2:** `cargo test -p mindmount-mount --test it chunk_cache::`. Expected: FAIL.
- [ ] **Step 3:** Implement: ranged reads key by (chunk id, range) through `manifest_for`;
  hole reads (`holes.rs`) and the rewrite signature (`rewrite.rs`) read the base the same way;
  `commit` sends `want_manifest` for a file over the inline limit and, off the reply path,
  caches every range the buffer fully holds (written bytes plus cached base ranges for holes),
  then stores the new manifest in the map. Mount spec and README updated in this task.
- [ ] **Step 4:** Same command, then `cargo test -p mindmount-mount --test it`. Expected: PASS.
- [ ] **Step 5:** Commit: `feat(mount): large files are cached by chunk id and 1 MiB range`.

### Task 7: `copy_file_range`

**Files:**
- Create: `crates/mindmount-mount/src/core/copy.rs`.
- Modify: `crates/mindmount-mount/src/adapter.rs` (`copy_file_range`), `core/mod.rs`,
  `core/write/open.rs` (reuse the `hides` wait), the mount spec ("Copies", "Known
  limitations"), `README.md`.
- Test: `crates/mindmount-mount/tests/it/copy.rs`.

**Interfaces:**
- Consumes: `Client::copy`, `manifest_for`.
- Produces: `MountCore::copy_file_range(&self, ino_in: Ino, fh_in: Fh, off_in: u64, ino_out: Ino, fh_out: Fh, off_out: u64, len: u64) -> Result<u32, Errno>`;
  `pub const COPY_REPLY_CAP: u64` = `u32::MAX` rounded down to the page size (from
  `libc::sysconf(libc::_SC_PAGESIZE)` at start-up); the adapter answers `reply.written(n)` or
  `reply.error(EOPNOTSUPP)`, never `ENOSYS`.
- [ ] **Step 1: Write the failing tests:** `a_whole_file_copy_is_one_request_and_writes_nothing`
  (the destination reads back identical; its write state is clean at the copied version);
  `cp_over_an_existing_file_with_a_pending_truncate_copies`;
  `a_source_with_unsaved_edits_is_saved_first`;
  `a_copy_waits_for_a_queued_delete_of_the_destination`;
  `a_non_zero_offset_is_eopnotsupp`; `a_short_len_is_eopnotsupp`;
  `a_source_over_the_reply_cap_is_eopnotsupp` (a fake size, no 4 GiB file);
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
- Create: `docker/mount-e2e/tests/test_chunks.py`, `docker/mount-bench/suite/large/{reread,copy,cold-reads}.mjs`.
- Modify: `docker/mount-bench/suite/{steps,metrics,report}.mjs`, `suite/large/sqlite.mjs`
  (history on), `run.sh` (`chunks check` after the large group; Postgres sizes;
  `pgstattuple` installed in the bench database at set-up), `docker/mount-bench/README.md`.
- [ ] **Step 1: e2e tests** (`test_chunks.py`): `test_cp_of_1_gib_writes_no_chunk` (bytes equal;
  `mindmount_object_bytes_written_total` unchanged); `test_range_copy_succeeds_through_the_kernel`
  (Python `os.copy_file_range` with an offset: succeeds, bytes equal, copy counter unchanged;
  a later whole-file `cp` still copies by reference); `test_second_mount_rereads_only_changed_ranges`.
  Run `docker/mount-e2e/run.sh -k test_chunks` under `timeout 30m`. Expected: PASS.
- [ ] **Step 2: Benchmark steps:** "a second mount re-reads the 1 GiB file after a small
  commit" (received bytes), "`cp` a 1 GiB file", "cold random 4 KiB reads across 1 GiB",
  "re-read a 6 MiB file after a small commit"; the SQLite step in a versioned folder with
  `BENCH_SQLITE_COMMITS=50`; the report adds per save: object-storage bytes and requests, the
  manifest response size; after the group: `pg_relation_size` summed over `pg_partition_tree`
  for `nodes`, `versions`, their GIN indexes and `object_deletes`, `pgstatginindex` per partition
  index, `object_deletes` rows, delete-worker durations; `chunks check` exit status. Check with
  `run.sh --smoke --profile local --group large` under `timeout 20m`.
- [ ] **Step 3:** Commit: `test(e2e,bench): chunked storage scenarios and reports`.

### Task 9: Docs, final checks and the runs

**Files:** server spec (data model, API table, delete worker, check command), change-feed spec
line 958, file-history spec (versions share chunks by reference; initiative 4 decision 5
reversed), README API list, glossary entries rewritten ("Blob" removed, "Content hash",
"Delete queue", "Delta write", "Pending upload", "Read rule", "Restore", "Upload rule",
"Inline content", "Searchable text", "Version", "Content cache").

- [ ] **Step 1:** Update the docs above; `grep -rn "object_key\|presign\|part copy\|range_chunk_bytes" docs README.md crates migrations/0011*`
  shows only historical specs and plans.
- [ ] **Step 2:** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; the
  CLI dependency check; `cargo test --workspace` (under `timeout 90m`); the full
  `docker/mount-e2e/run.sh` (under `timeout 45m`). Expected: all PASS; the pjdfstest baseline
  unchanged.
- [ ] **Step 3:** `run.sh --profile local --group large`, then `--profile cloud-like --group large`,
  each under `timeout 45m`, alone; `run.sh compare` against Task 0's runs. Record the goal
  numbers (spec "Done when") and `chunks check` = 0. Each miss gets an issue draft in
  `target/issue-drafts/` with its numbers. The random-writes miss is expected and accepted.
  If the SQLite run shows saves stalling on GIN pending-list cleanup (save time spikes while
  `pgstatginindex` pending pages drop), set `fastupdate = off` on both GIN indexes in 0011,
  rerun the cloud-like run, and record both numbers.
- [ ] **Step 4:** Restore the `Dockerfile` cache id; commit the docs:
  `docs: chunked storage in the server, mount and file-history specs`.
