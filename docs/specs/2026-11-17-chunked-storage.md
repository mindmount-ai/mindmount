# Chunked storage: design

**Status:** designed on 2026-11-17 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-16/17 (initiative note `docs/product/initiatives/16-chunked-storage.md`,
decisions 1–7, the defaults accepted with them, the out-of-scope list and the "For the spec"
list). The owner approved the design on #61 (2026-11-17); his answers are recorded under
"Owner decisions on the issue".
Built on main at ba7d1e9 (the change feed, #60), because it needs the change feed's migration
0010, its definer-function rules and its generic-plan guards.

## Goal

The wall time of a save to a large file follows the size of the change, not the size of the
file. A file over the inline limit becomes a **manifest** of 4 MiB **chunks**, each its own S3
object, shared by reference between a file, its versions, its restores and its copies. A save
writes only the chunks it touches. The mount caches chunk content by **chunk id**, so a second
mount re-reads only what changed. Storage savings (versions sharing chunks) are a side effect:
reported, not a goal.

## Done when

- **Hard gates:**
  - Object-storage bytes written per save are at most 4 MiB × the blocks it touches, plus a new
    upload's bytes (server `it` and the benchmark, from `mindmount_object_bytes_written_total`).
  - Nothing lost: after the race tests and after a benchmark run, `mindmount-server chunks
    check` finds no missing chunks and no orphans (section 7; stricter than "no orphans outside
    the delete grace", since the check needs no grace).
  - Races: a restore or copy racing the release of its chunks; expiry racing a save; a chunk
    id queued again between the delete worker's claim and its check, and between its check and
    its drop; a download running while its version expires completes within the grace.
  - Isolation: `mindmount_unused_chunks` never answers from another tenant's rows, and answers
    nothing with no tenant set; its plan test shows the GIN index in use. (The note's wording is
    "never reports another tenant's chunk". The function cannot know whose an id is without
    reading other tenants' rows, so an id of tenant B passed with tenant A set is answered from
    A's rows: "unused". That is the only answer that leaks nothing: answering "in use" would
    need B's rows, the cross-tenant existence check the gate forbids. Its S3 key is built under
    A's prefix, so nothing of B's can be deleted, and ids reach the worker only from A's own
    rows, so it takes a bug to happen at all. The owner accepted this
    reading on #61.)
  - `copy_file_range`: `cp` of a 1 GiB file in the mount writes no chunk and reads back
    identical; other ranges are copied by the kernel through read and write, and never turn
    copies off.
- **Goal, measured (cloud-like, against the latest run of each scenario):** under 0.5 s per
  save for the 1 GiB append, a SQLite commit and the 256 random 4 KiB writes; under 2 s for the
  rewrite with one line changed in place; the insert near the top reported only. The 256
  random writes are expected to miss: 256 distinct 4 KiB writes touch about 162 of the 256
  blocks (256 × (1 − (255/256)^256)), so the save reads and writes about 650 MiB of chunks,
  close to today's 629 MiB uploaded; the number is reported against that expectation and
  #58's 13.8 s. The owner accepted this miss on #61. The miss comes from decision 1's fixed 4 MiB unit, whatever the code does: the
  only levers are smaller chunks (which reopens decision 1 and the content hash) or accepting
  it. New
  scenarios: a second mount re-reads the 1 GiB file after a small commit and downloads only the
  changed 1 MiB ranges it reads; `cp` of a 1 GiB file under 1 s. A miss ships with its numbers
  and an issue.
- **Reported:** object-storage bytes and requests per save; the size of the manifest in a save's
  response; cold random 4 KiB read bytes and latency; bytes re-read by a second mount after a
  small commit (1 GiB, and a 4–8 MiB file); Postgres table and index sizes and the GIN pending
  list after the SQLite run with a long history; `object_deletes` rows during that run; release
  (delete worker) durations.
- The remote-mount profile is not run in this work (owner's standing rule: once, at the very
  end, after the cloud-like numbers satisfy the owner).

## Context (main, ba7d1e9)

### Today, in the code

- **Storage.** A file over the inline limit (256 KiB by default) is one S3 object per upload,
  `{prefix}/tenants/{tenant}/blobs/{uuid}` (`BlobKey::for_new_blob`, `blobs/mod.rs:37`).
  `nodes` and `versions` hold `object_key` and `content_blocks` (32 bytes per 4 MiB block,
  migration 0009), with a btree index on `(tenant_id, object_key)` each (0008).
- **Release.** Every transaction that adds or removes a reference to a key takes one advisory
  lock per key (`lock_keys`, `object_queue.rs:84`; `LockClass::Key`, `advisory_locks.rs:76`),
  then `RELEASE_KEYS_SQL` (`object_queue.rs:35`) queues the keys no node and no version
  references into `object_deletes`, due after the grace (max(1 h, presign TTL)). Pending
  uploads are `object_uploads` rows registered before the first byte (`UploadGuard`).
  Callers: `write.rs:865,913,943`, `versions.rs:566` (expiry and purge), `moves.rs:617-632`,
  `folders.rs:209`, `files.rs:342`, `batch/bulk.rs:907`, `restore/folder.rs:354`,
  `history_policy.rs:556`.
- **Row locks on sources already exist.** A restore holds its source version `FOR SHARE`
  (`expiry.rs:104-110`, `restore/folder.rs:556-560`); a save holds its node `FOR UPDATE`.
- **Delta writes** (PR #58): a base object of at least 16 MiB is rebuilt with S3
  `UploadPartCopy` (`delta/apply.rs:28,73`, `delta/part_copy.rs`, `delta/plan.rs`,
  `blobs/s3_compose.rs`, `BlobStore::compose_upload`); smaller ones by a stream copy. The
  content hash is rehashed per touched block (`delta/rehash.rs`).
- **Reads.** `GET /v1/files/{path}` streams one object with one `Range`
  (`api/files.rs:582-600`); `?redirect=presigned` answers a 302 to a presigned URL
  (`api/files.rs:427-438`), used by no client.
- **Mount.** Files up to `whole_file_max_bytes` (8 MiB, `config.rs:14`) are read whole on open
  and cached by (node, version). Larger files are read in `range_chunk_bytes` pieces (1 MiB,
  `config.rs:15`) keyed (node, version, index) (`content.rs:17-55`, `core/read.rs:352-590`),
  with read-ahead and joined fetches (`core/chunk_fetches.rs`). `cache_saved`
  (`core/write/upload.rs:402`) caches a saved file only up to 8 MiB and with no holes. No
  `copy_file_range` handler exists; a copy is a read plus a full upload.

### Why (measured on 2026-11-16, PR #58, cloud-like profile on RustFS)

| Step | Sent by the mount | Object storage written per save | Wall time |
|---|---|---|---|
| Append 1 KB to a 1 GiB log | 3.1 KiB | 5 MiB uploaded + 1019 MiB copied | 8.9 s (target 0.5 s) |
| 256 random 4 KiB writes, 1 GiB | 1.0 MiB | 629 MiB uploaded + the rest copied | 13.8 s |
| SQLite commit, 100 MB database | 31 KiB | ~100 MB copied | 1.0 s |

A 512 MB SQLite database with 100 commits needs about 50 GB of object copies waiting out the
delete grace; the benchmark filled the 31 GB free disk at about commit 53. Part copy is one
serial request per unchanged span, so even on S3 the time grows with the file.

## Decisions

### Owner decisions (initiative note, 2026-11-16/17)

1. **Fixed 4 MiB chunks, one per content-hash block.** A chunk's block hash is the one the
   Dropbox content hash already stores. Content-defined chunks (FastCDC, as in restic, borg,
   casync) were rejected: an insert near the top still rehashes every later block for the
   content hash. Each chunk is its own S3 object, no packing (JuiceFS 4 MiB blocks, Dropbox
   4 MiB blocks, Ceph RGW 4 MiB stripes).
2. **Chunks are shared by reference only, never by hash, never across tenants.** A save keeps
   the chunk ids of its base it did not touch; a restore reuses the version's manifest; sharing
   across files happens only when an operation names its source (restore to another path,
   folder restore, copy). Whole-file copies by reference are in scope, through FUSE
   `copy_file_range` (`EOPNOTSUPP` for other ranges, never `ENOSYS`).
3. **Manifests are the only record of chunk use; release through one fixed definer
   function** (`mindmount_unused_chunks(chunk_ids)`), following the change feed's definer
   rules, with a GIN index on the chunk ids. Reference counts, a reference row per chunk and a
   log of chunk writes were rejected. Two checks, as JuiceFS ships `gc` and `fsck`: one for
   objects no manifest uses, one for manifests whose chunks are missing.
4. **`?redirect=presigned` is removed.** Every file streams through the server, with `Range`.
5. **The mount caches large files by chunk id**, and fetches a file's manifest with its own
   request (`GET /v1/files/{path}?manifest`, pinned with `If-Match`), once per version, at
   open. `stat`, listings and feed lines do not carry it.
6. **Chunk ids are UUID v4**, stored as `uuid`; the key is
   `{prefix}/tenants/{tenant}/chunks/{uuid}`.
7. **One storage form.** Every file over the inline limit is a manifest, even with one chunk.
   The part-copy machinery of PR #58 is removed; `BlobStore` becomes put, ranged get and
   delete. The librsync delta format, the content hash and the mount's partial buffer stay.

Defaults accepted with the scope: no migration of existing objects (a clean break, no live
installs); glossary terms first (chunk, manifest, chunk id: added); a copy by reference is
recorded as a `create` change (a `write` when the destination file existed).

### Owner decisions on the issue (#61, 2026-11-17)

- **Release with no lock per chunk** (rewords decision 3): every dropped chunk id goes to the
  delete queue, and the delete worker deletes only the ids no row holds. Accepted.
- **The manifest is fetched at the first read**, not at open (refines decision 5). Accepted.
- **The 256 random 4 KiB writes miss the 0.5 s goal** by design (about 650 MiB read and written
  per save with 4 MiB chunks). The miss is accepted; the number is reported.
- **The manifest JSON fields and the copy headers** stay as written in sections 4 and 5 for
  now. The owner confirms the names before the first release.
- **The isolation gate reads as written in "Done when"**: an id of another tenant is answered
  "unused" from the caller's rows only, because answering "in use" would need the other
  tenant's rows. Accepted.
- **`copy_file_range` uses the simple rule** (section 6): only a call that covers the whole
  file counts. Files over about 4 GiB copy normally, as an accepted limitation with its own
  issue. The proxy's continuation for the kernel's 4 GiB cap is dropped.
- The owner approved the design on #61 on 2026-11-17.

### Design session (owner proxy, 2026-11-17)

- **Q1. Release: check at delete time** (rewords decision 3; accepted by the owner on #61). Every remover queues the chunk ids it drops in `object_deletes`, with no lock and no
  GIN read. The delete worker calls `mindmount_unused_chunks` on each claimed batch and deletes
  only the unused; it drops the row of an id still in use. Adders hold the row they copy ids
  from. One lock per chunk would have been thousands of advisory locks for a large delete, past
  Postgres's shared lock table (64 × `max_connections` by default). `object_deletes` and
  `object_uploads` are keyed by `chunk_id uuid`.
- **Q2. The manifest after a save:** a `PUT` or `PATCH` sent with `?manifest` answers its
  `EntryMeta` plus `manifest`. The mount cannot compute the new manifest (the server chooses
  the ids), and a second request per save would be waste.
- **Q3. Copy route:** `PUT /v1/files/{dest}` with `x-mindmount-copy-source` and
  `x-mindmount-copy-source-if-match`, no body (S3 `CopyObject`'s shape). The proxy's mount
  rule (a continuation for the kernel's 4 GiB cap, a truncate on release when a copy stops
  early) was overridden by the owner: only a call covering the whole file counts.
- **Q4. Mount cache:** only files over 8 MiB use it; its unit is a 1 MiB range of a chunk,
  keyed (chunk id, range index). A cold random 4 KiB read downloads 1 MiB, as today (team
  lead's question: a 4 MiB unit made it 4×).
- **Q5. One check command, two reports:** `mindmount-server chunks check [--tenant T]
  [--queue-orphans]`.
- **Q6. Design approved**, with: the race test drives the worker's steps directly (no pause seam); the
  migration's own checks refuse old rows (no extra guard code); `upload_parts_in_flight`
  becomes `upload_chunks_in_flight`; the worker runs the function in a tenant transaction and
  logs an error if none is set. (The proxy's first change, a delta reusing a whole base block
  at any position, was dropped afterwards by the team lead: see section 3.)

## Approaches

The initiative note settled the approach after a survey (decisions 1–3). This design chose
between:

- **Release:** (A) the per-key lock rule per chunk, with a cap on chunk ids per transaction;
  (B) a new table of release candidates and one release job; (C) lock stripes per tenant;
  (D, chosen) every dropped id goes to the existing delete queue, and the delete worker checks
  it. D needs no lock, no new table and no new job, and is safe because the check is monotone:
  chunk ids are never reused, and every adder copies ids from a row it holds locked, so once no
  committed row holds an id, no row ever will again. C was dropped: an expiry batch holding
  most stripes would block every save in the tenant.
- **The manifest after a save:** in the write response (chosen), a second `GET ?manifest`, or
  no cache warming.
- **Copy:** a `PUT` with copy headers (chosen) or a new `POST /v1/copy`.
- **Mount cache:** files over 8 MiB (chosen) or every file over the inline limit; a 1 MiB range
  of a chunk (chosen) or the whole 4 MiB chunk.
- **Checks:** one command with two reports (chosen), two commands, or an admin HTTP route.

## Design

### 1. Data (migration `0011_chunked_storage.sql`)

- **Manifests.** `nodes` and `versions` drop `object_key` and gain `chunk_ids uuid[]`, beside
  the existing `content_blocks bytea`. Together they are decision 3's "packed array": 16 + 32 =
  48 bytes per 4 MiB, as two aligned columns because a GIN index needs a real array. Checks,
  replacing those that named `object_key` (0008, 0009):
  - `(chunk_ids IS NULL) = (content_blocks IS NULL)`;
  - `content_blocks IS NULL OR octet_length(content_blocks) = 32 * cardinality(chunk_ids)`;
  - the 0009 size check (`32 * ceil(size / 4 MiB)`) stays;
  - every check that names `object_key` goes with the column (Postgres drops a check whose
    column is dropped) and is added again with `chunk_ids` in its place: on `nodes`,
    `nodes_file_has_content`, `nodes_file_text_is_alone`, `nodes_text_content_matches_size`,
    `nodes_link_has_no_content`, `nodes_dir_has_no_content` and
    `nodes_content_blocks_follow_object_key` (renamed `..._follow_chunk_ids`); on `versions`,
    the three unnamed checks of 0008 (lines 95–97: inline or chunks, never both; a delete
    version has neither; any other version has one) and
    `versions_content_blocks_follow_object_key`.
  `chunk_ids` holds no NULL element and has at least one element (a file over the inline
  limit has at least one chunk).
- **Indexes.** `CREATE INDEX nodes_chunk_ids ON nodes USING gin (chunk_ids) WITH (fastupdate =
  off)` and `versions_chunk_ids` the same (one per partition). The btree indexes
  `nodes_object_key` and `versions_object_key` go. `fastupdate` is off, decided on read
  numbers in the first task: every probe scans the partition's whole pending list (up to
  `gin_pending_list_limit`, 4 MB), and a 1,000-id check of a large tenant took about 1.4 s
  with a full one, about 6–8 ms without. A write then adds its entries to the index itself;
  the SQLite run reports save times to confirm that costs saves nothing that matters.
- **Queues.** `object_uploads` and `object_deletes` replace `object_key text` with
  `chunk_id uuid`, primary key `(tenant_id, chunk_id)`. The key is derived:
  `ChunkKey::new(prefix, tenant, chunk_id)` replaces `BlobKey`.
- **Clean break.** No conversion. A database that still has an `object_key` row fails the
  migration on the new checks (a row with `content_blocks` and no `chunk_ids`); one comment
  line in the migration says to recreate the database (no live installs).
- **`mindmount_unused_chunks(ids uuid[]) RETURNS SETOF uuid`.** Of the ids given, the ones
  no node and no version of the current tenant holds. Rules, as `mindmount_feed_rows` (0010):
  `SECURITY DEFINER`, owned by the migration role, `LANGUAGE plpgsql STABLE STRICT`,
  `search_path = pg_catalog, pg_temp`, every name schema-qualified, `SET jit =
  off`, `SET max_parallel_workers_per_gather = 0`, `SET enable_seqscan = off`, `SET
  plan_cache_mode = force_generic_plan`, `REVOKE ALL ...
  FROM PUBLIC`, `GRANT EXECUTE ... TO mindmount_app`. The tenant comes from
  `current_setting('mindmount.tenant', true)`, never from a parameter; unset or empty, it
  returns nothing before any read. It finds the tenant's partition of each table once, from
  one of its rows (`SELECT tableoid::regclass … WHERE tenant_id = t LIMIT 1`; a table with no
  row of the tenant holds nothing, and an empty relation stands in), and runs the query on
  those partitions with `EXECUTE format(…) USING ids, t`. The query, per distinct id
  (`chunks::release::UNUSED_CHUNKS_QUERY`, verbatim in the migration):

  ```sql
  SELECT c.id FROM (SELECT DISTINCT u.id FROM pg_catalog.unnest($1::uuid[]) AS u(id)) c
  WHERE NOT EXISTS (SELECT 1 FROM %1$s n
                    WHERE n.chunk_ids @> ARRAY[c.id] AND n.tenant_id IS NOT DISTINCT FROM $2)
    AND NOT EXISTS (SELECT 1 FROM %2$s v
                    WHERE v.chunk_ids @> ARRAY[c.id] AND v.tenant_id IS NOT DISTINCT FROM $2)
  ```

  Each id is one probe of the partition's GIN index, and each `EXISTS` stops at the first
  holder. The tenant is a recheck that no index can use. This is the one exception to the
  definer rules' "static SQL only": only the partition names are text, from `regclass`, which
  quotes them; the ids and the tenant are `USING` parameters. Why, measured with 1,000 ids
  (the first task):
  - `tenant_id = t` (the first design, pruned at executor start) let a generic plan estimate a
    tenant at its partition's rows per tenant, a few rows among thousands of small tenants, and
    pick a tenant btree: it then read all of the tenant's rows once per id. A `btree_gin` index
    on `(tenant_id, chunk_ids)` (the planned fallback) was tried and rejected: the same skew
    still picked a tenant btree for a small tenant that grew after `ANALYZE`.
  - The recheck on the parent table, with nothing pruned, probed all 32 partitions of both
    tables: about 3.9 s a check.
  - The partition named, with `fastupdate` off: about 6–8 ms in the database, under 100 ms a
    call, for a large tenant and for a small one.

  Why a function: under row-level security
  Postgres uses an index only for leakproof operators, and `@>` is not (measured: the GIN index
  is never used under row-level security). Why it is safe: it reads only `nodes` and `versions`
  of the caller's tenant and returns only ids the caller passed. An id of another tenant
  passed by mistake is answered "unused" from the caller's rows only; its key is built under
  the caller's tenant prefix, so no other tenant's object can be deleted through it.
  **Plan guard:** the generic-plan tenant skew (change feed, "Cost of a check") is the reason
  for the form above. The plan test seeds thousands of small tenants in every partition plus
  one large tenant, and a small tenant that grows after `ANALYZE`, and plans the dynamic
  statement on each arm's partitions as `EXECUTE` runs it: every scan of `nodes` and
  `versions` must be on that partition's `_chunk_ids_idx` index, no `Seq Scan`, no tenant
  btree.
- **`mindmount_feed_groups` (0010) is replaced.** It selects `n.object_key` and returns an
  `object_key text` column (`0010_change_feed.sql:154,203,237`). Dropping the column would
  succeed (a PL/pgSQL body records no dependency) and every feed check would then fail. 0011
  drops and creates it again without that column (the return type changes); the stat it runs
  carries no manifest. Its statement texts in `feed::groups`, which a test finds in the
  migration text, are found in 0011 from then on.
- **Columns read elsewhere.** `object_key` leaves `NODE_COLUMNS` and `FILE_RETURNING`
  (`store/node.rs:19,28`), `VERSIONS_SQL` (`store/history.rs:278`) and `PAST_FILES_SQL`
  (`store/at.rs:408`); those two keep the change feed's generic-plan guard (lateral primary-key
  probes). No manifest joins the node, stat, listing, feed or version-list columns (4 KiB per
  GiB in every row would cost every listing). Reads, writes, copies and `at` reads load
  `chunk_ids` and `content_blocks` with their own primary-key query in the same transaction.
  Any new manifest query follows the same guard: a probe by `(tenant_id, id)` or
  `(tenant_id, change_id)`, checked in `query_plans` on the skewed seed.
- **The history gauge.** `HISTORY_SIZE_SQL` (`expiry.rs:61-64`) sums `size_bytes` per version:
  with shared chunks that is the logical size, not storage. It stays, labelled "logical bytes"
  wherever it is shown. `bytes_queued` (expiry and purge, `versions.rs:570`) goes: what a release frees is
  known only when the worker deletes. The check command and the benchmark's Postgres and S3
  sizes report physical storage.

**Invariant (stated in the code and in the spec):** a chunk id enters a manifest only (a) by
copying it from a row the transaction holds locked (`FOR SHARE` or `FOR UPDATE`), or (b) by
adopting the transaction's own pending upload (its `object_uploads` row, locked). Every
manifest change bumps the file's version number (a manifest changes only through a write), so
the feed's line rule, which ignores lines at a version the mount holds, stays right. A later
dedup by hash would add ids by hash, not from a held row: it must bring its own adder lock.

### 2. Release

- **Removers queue.** Any statement that takes chunk ids out of a row (a save replacing the
  node's manifest, a merge replacing a version's, a delete or a move over a file without
  history, expiry, purge, a folder delete, a batch, a restore that replaces a file) queues the
  ids leaving that row, as one statement per batch:

  ```sql
  INSERT INTO object_deletes (tenant_id, chunk_id, next_attempt_at)
  SELECT $1, d.id, clock_timestamp() + make_interval(secs => $3)
  FROM (SELECT DISTINCT u.id FROM unnest($2::uuid[]) AS u(id)) d
  ORDER BY d.id
  ON CONFLICT (tenant_id, chunk_id) DO UPDATE
      SET next_attempt_at = greatest(object_deletes.next_attempt_at, EXCLUDED.next_attempt_at)
  ```

  The input is `ORDER BY d.id`, so every remover and the worker lock `object_deletes` rows in
  one order and cannot deadlock on them (`DO UPDATE` locks the existing row, where today's
  `DO NOTHING` did not). `DISTINCT`, because `ON CONFLICT DO UPDATE` cannot touch one row twice
  in a statement. `clock_timestamp()`, not `now()`: a remover whose transaction started before
  the worker's claim still moves a claimed row past its claimed time. A
  save queues only `old − new` (as sets). An id still held by another row is queued anyway;
  the worker drops it. The last drop of an id always gets the full grace (`greatest`).
  Expiry and purge keep their 1,000-version batches; their release is one statement, with no
  cap and no lock.
- **The grace** is the fixed `OBJECT_DELETE_GRACE` (1 h): with presigned URLs gone, the presign
  TTL no longer counts.
- **Pending uploads.** A new chunk is registered in `object_uploads` before its first byte, in
  one statement for a batch of chunks; one heartbeat statement refreshes all of a request's
  rows. A write adopts its chunks (deletes their rows, `FOR UPDATE`) in its transaction. An
  upload that never commits, or a stale one, moves to `object_deletes` like any dropped id.
  `queue_delete` and `release_keys` become one path; `lock_keys`, `release_keys_locked`,
  `RELEASE_KEYS_SQL` and `LockClass::Key` go.
- **The restore guard goes.** Today a restore refuses a reused key found in `object_deletes`
  (`KEY_NOT_QUEUED`, `store/write.rs:583-594`: "released meanwhile; retry"). Now a save queues
  ids that versions still hold, for an hour, so that guard would refuse every restore of a
  recently saved file. The held source row is the guard: it goes, with `reused_key_queued`.
- **The delete worker** (`run_delete_pass`), per tenant, in three plain functions, each its own
  short transaction:
  1. **claim** due rows, as today (`CLAIM_DUE_DELETES_SQL`, lease, `SKIP LOCKED`, 1,000 rows),
     returning each row's new `next_attempt_at`;
  2. **check:** in a tenant transaction (`tenant_tx`, which sets `mindmount.tenant`), one
     statement that calls `mindmount_unused_chunks(claimed ids)` and keeps only the ids whose
     row still has the claimed `next_attempt_at`, read in the same snapshot. A remover's
     re-queue commits with its removal: if the check sees the removal that made an id unused,
     it also sees the re-queue that moved `next_attempt_at`, and the id is not deleted now (it
     comes due again after the full grace). If the tenant setting is unset there, the worker
     logs an error and deletes nothing (the function would answer nothing: never a loss, but a
     silent leak);
  3. **delete and drop:** S3 `DeleteObjects` for the ids the check kept (up to 1,000 a call),
     then delete their rows. For the other claimed ids (still in use, or re-queued), delete the
     row only where `next_attempt_at` still equals the claimed value, locking the rows in
     `chunk_id` order (`SELECT … ORDER BY chunk_id FOR UPDATE`, then `DELETE`). Failed S3
     deletes back off as today; their rows stay.
  The check needs no lock: it is monotone (see the invariant). An id the check found unused
  can never be held again, and so never queued again, so deleting its object and its row after
  the check is safe whenever it runs.
- **Adders hold their source row.** A save: the node, `FOR UPDATE` (as today). A restore and a
  folder restore: the source versions, `FOR SHARE` (as today). A baseline: the node row it
  copies (already locked, `history_policy.rs:419`). A copy: the source node, `FOR SHARE`, not
  `FOR KEY SHARE`, because a save to the source is an `UPDATE` and must wait.
- **A delta write holds no lock while it builds** (as today, `delta/apply.rs:57-61`): it reads
  the base manifest with the base version, builds and uploads its chunks, and only then its
  write transaction locks the node `FOR UPDATE` and refuses (`412`) if the version moved. By
  the invariant (every manifest change bumps the version), an unchanged version means the
  locked row still holds the kept ids: they are copied from a held row.

### 3. Server writes

- **`BlobStore`** becomes `put(key, bytes)`, `get(key, range)`, `head(key)` and
  `delete_many(keys)`, the same on every backend (`head` beyond the note's "put, ranged get and
  delete", for the check command). `compose_upload`, `ComposedUpload`, `start_upload`/`BlobUpload`
  (multipart), `presign_get`, `blobs/s3_compose.rs`, `S3_MIN_PART_BYTES`,
  `S3_MAX_PARTS`, `S3_MAX_COPY_PART_BYTES` and `MAX_FILE_BYTES_CEILING` (and its config check)
  go. Settings: `upload_part_bytes` and `presign_ttl_secs` go; `upload_parts_in_flight`
  becomes `upload_chunks_in_flight` (its default is set from the benchmark); `max_file_bytes`
  (5 GiB) stays.
- **A new upload** (`PUT`, an `edit` of a large file, a full upload) is cut at 4 MiB; each
  chunk is hashed and written with one plain S3 `PUT`, `upload_chunks_in_flight` at once. The
  block hashes are the content hash's blocks. A body that ends within the inline limit is
  inline, as today. Every chunk is new: a full upload never compares blocks with the old
  content (decision 2: never by hash).
- **A delta write** starts from the base's manifest (read without a lock, see section 2) and
  produces the output in 4 MiB blocks:
  - output block i keeps base chunk id i and block hash i when the delta's `COPY` commands
    cover exactly base block i at the same position (by reference to the base the delta
    names, never by comparing hashes). A block shifted by whole blocks is not reused: such
    shifts are rare, and an insert of N bytes shifts by N (the proxy proposed reuse at any
    position; the team lead dropped it as YAGNI and as too close to sharing by hash);
  - any other block is built from its literals and base ranges (each read with a ranged GET
    of the base chunks the copies name, only those bytes), hashed, and written as a new chunk.
  The content hash comes from the block hashes, as today (`delta/rehash.rs`). An append touches
  the last block and the new ones; an in-place write touches its blocks; an insert near the top
  shifts every later block and rewrites them (decision 1: inserts keep today's cost).
  `delta/part_copy.rs`, `delta/plan.rs` and `PART_COPY_MIN_BASE_BYTES` go; the stream-copy
  path becomes the block builder.
- **Write accounting.** `mindmount_object_bytes_written_total{how}` keeps `uploaded` (`copied`
  goes); a new `mindmount_object_requests_total{op="put"|"get"|"delete"}` counts S3 requests,
  for the "per save" reports.
- **`?manifest` on `PUT` and `PATCH`.** With the flag, the response is the usual `EntryMeta`
  JSON plus `"manifest"` (format in section 4). The CLI never sends it.

### 4. Reads and the manifest

- **`GET /v1/files/{path}?manifest`**, honouring `If-Match` and `at` as a read does, answers
  `200` with JSON:

  ```json
  {"chunk_bytes": 4194304, "size": 1073741824,
   "chunks": [{"id": "6f1c…", "hash": "<64 hex>"}, …]}
  ```

  Chunk i covers bytes i × `chunk_bytes` up to min((i + 1) × `chunk_bytes`, `size`). A file
  within the inline limit answers `"chunks": []` with its size, so clients need no special
  case. About 110 bytes per chunk: 28 KB for 1 GiB, 280 KB for 10 GiB. The same format is the
  write response's `manifest` field. It is a public wire format.
- **Chunk ids are visible to anyone who can read the file.** No route takes a chunk id, so an
  id is not a handle and opens no existence check. A later route by chunk id needs its own
  threat model.
- **File bytes** stream through the server: a `Range` (or the whole file) maps to the chunks it
  covers; each is one ranged S3 GET, in order, up to 4 in flight (a constant), so the response
  reads ahead. The read's snapshot ends before the body streams (`api/files.rs:472`), as today:
  the delete grace is what keeps the chunks of a version that is dropped meanwhile.
- **`?redirect=presigned` is removed** from the route, the OpenAPI document and the docs, with
  `presign_get`. Follow-up issue (not this work): the CLI resumes a cut download with `Range`
  plus `If-Match`.

### 5. Copy

- **Route:** `PUT /v1/files/{dest}` with `x-mindmount-copy-source: <path>` (percent-encoded, as
  S3 does) and, optionally, `x-mindmount-copy-source-if-match: <etag>`. The body must be empty;
  a copy header with a body is `400`. The destination's `If-Match` and `If-None-Match` apply as
  for any `PUT`, and `?manifest` works.
- **Rules:** the token must read the source and write the destination. A source the token
  cannot read answers `404`, the same as a missing one. A source that does not match its
  `if-match` answers `412`. The copy takes the source's path lock shared and the destination's
  exclusive, in the usual lock order, and holds the source node `FOR SHARE`. An inline source
  copies its bytes (and searchable text); a large source's `chunk_ids` and `content_blocks` are
  copied as they are, with no S3 call. History, the change row (`create` for a new file,
  `write` otherwise) and the response are the write path's. No request hash exists: an
  idempotency key is recorded with the copy's source, destination and source tag (the body is
  empty), so it matches only a retry with the same source, destination and source tag, and a
  reused key with another source answers `412`. Copies across tenants cannot happen (paths are
  per tenant).

### 6. The mount

- **Which files.** Files up to `whole_file_max_bytes` (8 MiB) stay as today: one `GET`, cached
  whole by (node, version). Larger files use the chunk cache.
- **The manifest** is fetched with `GET ?manifest` and `If-Match` of the version's ETag, once
  per version, at the first range read or hole read of a larger file, whatever the open mode
  (the mount keeps the manifests of open files and of its last saves, in a bounded map). Opens
  stay free: the append, random-write and SQLite scenarios open `r+`, and a manifest fetched at
  open would exceed the benchmark's 64 KiB open gate for a 5 GiB file (about 140 KB). This
  refines decision 5's "at open" (accepted by the owner on #61). A manifest whose `chunk_bytes` is not
  4 MiB is an error: `EIO` and one log line (the mount and the server ship together; no
  second read path).
- **The cache unit** is a 1 MiB range of a chunk, keyed (chunk id, range index); the range size
  is a constant that divides 4 MiB. A miss is a ranged `GET` of the file, pinned with
  `If-Match`, inside one chunk. Content for a key never changes (chunk ids are never reused), so
  a hit needs no check. Read-ahead and joined fetches stay, with the new key.
  `range_chunk_bytes`, its setting, docs and tests go. In the mount code, today's "chunk" (the
  1 MiB piece) becomes "range"; "chunk" means the glossary's chunk.
- **The partial buffer** is unchanged. Opening for writing still fetches nothing (the
  benchmark's open gate). Hole reads go through the chunk cache, with the base's manifest
  fetched at the first one, so SQLite on a second mount reads each range once. A rewrite's
  signature reads the base from the cache by chunk id the same way.
- **Own saves keep the cache warm.** A save of a large file sends `?manifest`. Off the reply
  path, the mount caches every 1 MiB range of the new version that it fully holds: written
  bytes, plus base bytes it holds in the cache for the holes. A range it does not hold is not
  cached, and neither is a range already cached (a chunk the save did not change). A save warms
  at most a quarter of the cache's capacity (256 MiB at the 1 GiB default), in file order, then
  stops: a file up to that size stays fully warm, and one save cannot flush the rest of the
  cache (team lead's decision). The new manifest replaces the old one in the map.
- **`copy_file_range`** (FUSE, kernel 4.20+, `fuser` 0.18). A call is a **whole-file copy**
  when `off_in = off_out = 0`, the destination has size 0 and no unsaved bytes, `len` covers the
  whole file (at least the source's size), and the size fits `u32` (fuser 0.18's
  `ReplyWrite::written`). A kernel that caps one call at `u32::MAX` rounded down to the page
  size (0xFFFFF000 on 4 KiB pages, because `fuse_write_out.size` is 32 bits) sends a short
  `len` for a larger file, which is then not a whole-file copy. Owner decision on #61: no
  continuation across calls. Then the mount:
  1. saves unsaved edits to the source (decision 2's note);
  2. waits for the group-commit queue's pending create or delete of the destination path (as
     `claim_now` does with `hides`, `core/write/open.rs:44-48`), then sends the copy:
     `If-None-Match: *` when the destination is not on the server, else `If-Match` of the server
     version its empty state is based on (for `cp` over an existing file, the version its
     pending `O_TRUNC` would replace; the pending truncate is dropped), plus
     `x-mindmount-copy-source-if-match` of the source version it saved or holds, with
     `?manifest`;
  3. resets the destination's write state to the copied version, caches nothing new (the
     source's ranges are already keyed by the same chunk ids), and answers the source's size.
  Every other call (an offset, a short `len`), and any refusal of the copy (`412`, `404`, any
  other `4xx`), answers `EOPNOTSUPP`, never `ENOSYS` (which turns copies off for the whole
  connection). A copy whose outcome is unknown (no answer, a `5xx` after retries) or that
  landed with an answer the mount cannot read is not `EOPNOTSUPP`, which would claim nothing
  was copied: the destination's state is lost (its close and release upload nothing), its
  record is dropped, and the call fails as a save does (`EIO`, or `ETIMEDOUT`), with an
  errors line. On `EOPNOTSUPP` the kernel itself copies that
  call through FUSE read and write (`fuse_copy_file_range` falls back to a splice copy), so the
  program sees a successful call. The plan confirms that fallback and the 64-bit copy request
  (which fuser 0.18 answers `ENOSYS`, and the kernel then retries with the 32-bit one) against
  the e2e image's kernel source. The handler subscribes the source's and the destination's
  folders (`use_folder_of`), as open, read and write do.
  `cp` (coreutils 9.0+), Node `fs.copyFile` (libuv 1.39+) and Python 3.14 `shutil` reach it;
  git, rsync and Python 3.13 and older write normally.

### 7. The check command

`mindmount-server chunks check [--tenant T] [--queue-orphans]`, beside `serve`, `migrate`,
`keys` and `token`, run with the server's config and the app role, one tenant at a time under
row-level security. The check lives in the server library (`chunks::check`), shared by the
command and the tests. Two reports from one listing, as JuiceFS splits `gc` (may delete) and
`fsck` (only reports):

- For each tenant: list `{prefix}/tenants/{t}/chunks/` (S3 `ListObjectsV2`, paged); then, in
  one `REPEATABLE READ` snapshot taken after the listing, stream the tenant's manifests
  (`nodes`, `versions`), `object_uploads` and `object_deletes`. What is held: the listed chunk
  ids as a sorted set, 16 bytes each (about 40 MB for a 10 TB tenant, 2.5 million chunks).
  Manifests stream against it and are not kept; a missing id is noted as it streams.
- **Orphans:** listed objects in no manifest, not pending and not queued. Each is checked with
  a `HEAD` before it is reported (an object the worker deleted after
  the listing is not an orphan). No grace is needed: at any moment a chunk object is in a
  manifest, a pending upload or the queue, or already deleted, and each move between them is
  one transaction. An orphan of any age is a leak, with one short exception: a pending upload
  the worker found stale and deleted, whose slow `PUT` lands afterwards, is an orphan until its
  upload guard queues it again (`object_queue.rs:194-197`); a second run no longer reports
  it. A `PUT` that lands more than about 1 h 15 min late (the 15-minute stale limit plus the
  grace), re-queued by its upload guard between the worker's delete and its settle, can stay an
  orphan, since the settle removes the row of a deleted id: `chunks check` reports it.
- **Missing:** manifest ids with no listed object, re-checked once with a fresh manifest read
  and a `HEAD` before they are reported. This report never changes anything.
- `--queue-orphans` inserts the orphans into `object_deletes`, due after the usual grace; the
  worker's own check guards the delete, so the command never deletes. `--help` says which report acts.
- Output: one JSON line per finding and a summary line; exit code 1 when anything is reported.

### 8. Benchmark harness

- The five `large` scenarios of PR #58 stay. New steps: "a second mount re-reads the 1 GiB
  file after a small commit" (bytes the second mount receives), "`cp` a 1 GiB file", "cold
  random 4 KiB reads across 1 GiB", "re-read a 6 MiB file after a small commit".
- The SQLite step runs with a long history: `BENCH_SQLITE_COMMITS` raised (the plan picks the
  count; 100 commits now cost about 100 × the touched chunks, not 10 GB), in a folder with
  history on.
- After the large group, `run.sh` runs `chunks check` in the server container; a non-zero exit
  marks the run.
- Reports as listed in "Done when", including Postgres sizes (`pg_relation_size` summed over
  `pg_partition_tree` of `nodes`, `versions`, their GIN indexes and `object_deletes`; a
  partitioned parent alone reports 0) and the GIN pending list (`pgstatginindex` per partition
  index; `pgstattuple` is not a trusted extension, so the benchmark's own database installs it
  as superuser at set-up, never the server's migrations).
- **Baseline:** a fresh local and cloud-like run of the `large` group on the branch's base
  commit, by the plan's first task before any code changes (one run at a time on the box),
  because the base is main with the change feed (ba7d1e9), not the main of #58's numbers. The new scenarios have
  no baseline: reported only.

### 9. Docs

- Server spec: data model (manifests, chunk ids, the queues), the API table (`?manifest`, the
  copy headers, `?redirect` gone), the delete worker, the check command.
- Mount spec (`docs/specs/2026-10-24-mindmount-mount-design.md`): "Content cache" and line 330
  ("keyed by version": now by version for small files and by chunk id for large ones), "Large
  files", a new "Copies" section, "Known limitations".
- Change-feed spec: line 958 ("keyed by (node, version)").
- File-history spec: "each version holds its own content" for chunks (initiative 4 decision 5,
  reversed: shared by reference, released only when no row holds them).
- README "Mount" (cache, copies) and API list (`?manifest`, copy, `?redirect` gone).
- Glossary: chunk, manifest, chunk id (added with this spec); the build rewrites "Blob",
  "Content hash", "Delete queue", "Delta write", "Pending upload", "Read rule", "Restore",
  "Upload rule", "Inline content", "Searchable text", "Version" and "Content cache" in the
  task that changes their code.

## Accepted limitations

- **Inserts near the top cost as today**: every later block is rewritten (decision 1).
- **Files over about 4 GiB are not copied by reference** (owner decision on #61): one
  `copy_file_range` reply cannot carry their size, so the kernel copies them through read and
  write, a full upload. An issue draft records it (a continuation across calls is the
  possible fix).
- **Files of 8 MiB or less are cached by version**: a small commit to one makes another mount
  re-read it whole (at most 8 MiB).
- **A full upload writes every chunk**, even where the old content had the same block (never by
  hash). An agent's atomic save (`file.tmp`, then rename) is a full upload; still the open
  follow-up from large-file writes.
- **Downloads stream through the server**: its bandwidth carries large downloads. A server
  instance replaced mid-download cuts a single-request download; the mount retries one range.
- **`object_deletes` holds ids still in use** until their first due check (1 h): rows grow with
  churn and are cleared at that check. The SQLite run reports the row count.
- **A download longer than the grace can fail** if its version is dropped meanwhile: a 5 GiB
  download below about 12 MB/s whose version expires or is overwritten loses its chunks 1 h
  after the drop, as today (where only the presign TTL could add to the hour). The mount is
  unaffected: it retries one range on the new version.
- **A copy by reference covers whole files only**, through `cp` and the tools listed in
  section 6; other tools write the copy.
- **A copy whose answer is lost fails with `EIO` although it may have landed**, after the
  client's retries. The destination's record is dropped, so the next `stat` shows what landed.

## Error handling

- A chunk read that fails (S3 down): `503` with `Retry-After`, as today; the mount's range
  retry rules apply.
- A chunk missing from S3 while a manifest names it: `500` before the first byte of the body,
  a cut response after it, and an error log line naming the tenant and chunk id (never the
  bucket endpoint); `chunks check` reports it.
- A copy whose source is gone or unreadable: `404`; whose source version changed: `412`; the
  mount answers `EOPNOTSUPP` and the kernel copies through read and write. A copy whose
  answer is lost or unreadable may have landed: the mount answers `EIO` (or `ETIMEDOUT`) with
  an errors line, and the destination's close and release upload nothing.
- The delete worker: an S3 delete failure backs off as today; a check that fails (statement
  error) leaves the rows claimed until their lease ends, then they are retried.

## Testing

- **Server `it`:**
  - write accounting: object-storage bytes per save ≤ 4 MiB × touched blocks + new bytes, for
    an append, an in-place write, scattered writes and a full upload;
  - delta: an untouched block keeps its id; a block copied from another position is a new
    chunk;
  - races, each ending with `chunks::check` finding nothing: a restore (and a folder restore)
    racing expiry of its version; a copy racing a save that drops the source's chunks; expiry
    racing a save of the same file; a re-queue between the worker's claim and check, and
    between its check and drop (the test calls claim, check and drop itself and re-queues in
    between: the S3 object and the row stay); a download started before its version expires
    completes; a restore right after a save with history on succeeds (no restore guard);
  - isolation: with tenant A set, an id held only by tenant B is answered from A's rows only;
    a chunk held by A is never answered unused; no tenant set answers nothing; `PUBLIC` cannot
    execute the function;
  - `?manifest` on `GET` (with `If-Match`, `at`, an inline file) and on `PUT`/`PATCH`; the
    copy route (new destination, existing empty destination, unreadable source `404`,
    `if-match` `412`, body with copy header `400`, inline source, history on, a replayed copy
    under one idempotency key);
  - the check command: an orphan, a missing chunk, `--queue-orphans`, the exit code.
- **Query plans** (`tests/query_plans.rs`): the function's query, kept as a Rust constant the
  test also finds in the migration text, planned as the owner with the function's settings on
  the tenant's partitions, on a seed of thousands of small tenants per partition plus one large
  tenant and a small tenant that grew after `ANALYZE`: every scan on a `_chunk_ids_idx` index,
  no `Seq Scan`; a 1,000-id batch.
- **Mount core** (`crates/mindmount-mount/tests/it/`): a second open after a small save by
  another mount fetches only the changed ranges; own save warms the cache (no request on the
  next read of a written range); an `r+` open fetches nothing and its first hole read fetches
  the manifest once; a manifest with another `chunk_bytes` fails with `EIO`;
  `copy_file_range`: a whole-file copy, `cp` over an existing file with a pending truncate, a
  short `len`, as a capping kernel sends for a larger file (`EOPNOTSUPP`), a non-zero offset
  (`EOPNOTSUPP`), a failed copy request (`EOPNOTSUPP`).
- **e2e** (`docker/mount-e2e/tests/`): `cp` of a 1 GiB file reads back identical, and the
  server's chunk write counter does not move; a range copy (`copy_file_range` with an offset,
  from Python) succeeds with identical bytes and the server's copy counter does not move, and a
  later whole-file `cp` still copies by reference; a second mount sees a small commit and
  re-reads only the changed ranges.
- **Benchmark:** section 8.

## Out of scope

- Dedup by hash (possible later with no format change, with its own adder lock).
- Content-defined chunks (needs a new content hash).
- Presigned chunk URLs for downloads that bypass the server.
- `copy_file_range` for ranges other than whole files.
- History as a log of chunk writes.
- Packing chunks into larger objects.
- The CLI resuming downloads; a CLI `cp` using the copy route.
- Atomic saves (write `file.tmp`, rename over `file`).
- A write response carrying only the touched chunks (follow-up if the full manifest costs too
  much).

## Left to the plan

- Task order: the baseline run first (no code), then the migration and the function with its
  plan and isolation tests, then `BlobStore` and the writes, the release and the worker, the
  reads and `?manifest`, the copy route, the check command, the mount cache, `copy_file_range`,
  the benchmark steps, the docs.
- `upload_chunks_in_flight`'s default (2 today for parts), from the benchmark.
- The bounded map of manifests in the mount (size, eviction).
- The SQLite step's commit count for a "long history".
- `fastupdate` is off (decided on read numbers in the first task); the SQLite run reports
  save times to confirm it.
