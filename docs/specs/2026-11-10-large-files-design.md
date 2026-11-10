# Large files: append and ranged writes without a full re-upload: design

**Status:** draft, 2026-11-10, awaiting review. Post-v0.1: not needed for the first release.
**Work items:** `L1` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `B1`.

## Problem

From `docs/benchmarks/2026-11-09-baseline-report.md`, section 5 (t4g, s3mock on the same
machine, so network and S3 costs are not included):

| Operation on a 100 MB file | Time |
|---|---|
| Create (`PUT` 100 MB) | 3.95 s |
| Change 1 byte (`PUT` 100 MB with `If-Match`) | 3.65 s |
| Append 1 byte | 3.68 s |
| Read the whole file | 0.76 s |
| Read a 4 KB range | 35 ms |

Three causes, all in `crates/agent-fs-server/src/api/files.rs`:

1. **An append rewrites the whole object.** `append_to` loads the file (`load_for_append`),
   streams the current object back from storage (`current_content_stream`), chains the new
   bytes after it, and sends the whole stream through `ingest_and_commit`, which uploads a
   new object and hashes every byte (`ingest` in `src/ingest.rs`). The client sends only the
   new bytes, but the server moves `size + n` bytes twice. Cost grows with the file size.
2. **There is no ranged write.** A one-byte change in the middle of a file is a full `PUT`
   from the client.
3. **Each version is a full object.** Content is addressed by the SHA-256 of the whole file
   (`blobs` keyed by `(tenant_id, sha256)`), so any change makes a new blob. Three versions
   of the 100 MB file stored 300 MB.

The whole-file SHA-256 is part of the model: `nodes.content_sha256`, `changes.content_sha256`,
`Content-Digest` checks and deduplication all use it. Computing it is what forces the server
to read every byte today.

## Goals

| Measure | Today | Target |
|---|---|---|
| 1-byte append to a 100 MB file | 3.68 s | under 0.5 s (roadmap) |
| 1-byte ranged write at the end region (last 8 MiB) of a 100 MB file | 3.65 s (as a full `PUT`) | under 0.5 s (proposed here) |
| 1-byte ranged write in the middle of a 100 MB file | 3.65 s (as a full `PUT`) | under 1 s (proposed here) |
| Server memory per append or ranged write | about 16 MiB (upload buffers) | the same bound, whatever the file size |

The two ranged-write targets are proposals of this spec; the roadmap names only the append.

Also: content stays addressed by the whole-file SHA-256, deduplication and both blob sweeps
keep working unchanged, and every byte the server sends to storage streams with bounded
memory.

## Non-goals

- Changing the content address (for example to a tree hash). It would break
  `content_sha256` for every client and the `Content-Digest` contract.
- Content-defined chunking in this item. It is described as a later phase, not designed.
- Changing the mount in `L1`. The mount's use of ranged writes is described for a later item.
- Truncate through the API (the mount still uploads the whole file for a truncate).
- Fixing H-1 (`docs/specs/2026-11-08-agent-fs-open-bugs.md`, deferred). This design does not
  depend on it and does not make it worse; see "Blob lifecycle".

## Design

### The idea

An S3 multipart upload can take a part from an existing object with **`UploadPartCopy`**
(a server-side copy of a byte range; no bytes pass through agent-fs). A new version of a
large file is then composed from:

- copied ranges of the current object for the bytes that did not change, and
- uploaded parts for the new bytes.

The result is an independent, complete object with a fresh random key, exactly like any
other upload. Nothing else in the blob model changes.

The hash is the other half. SHA-256 processes 64-byte blocks in order, so its internal state
after a prefix can be saved and resumed. The server saves that state at fixed offsets while
it hashes any upload (**hash checkpoints**). A new version's hash then starts from the last
checkpoint before the first changed byte and reads only what follows.

### S3 constraints

| Rule | Value | Consequence |
|---|---|---|
| Part size, every part but the last | 5 MiB to 5 GiB | small pieces are merged with neighbouring bytes and uploaded instead of copied |
| Parts per upload | at most 10,000 | copy pieces of 16 MiB: a 5 GiB file (`max_file_bytes`) needs 320 |
| `UploadPartCopy` range | at most 5 GiB per part | the same split |

Named constants in the new module: `MIN_PART_BYTES` (5 MiB), `MAX_PART_BYTES` (5 GiB),
`MAX_PARTS` (10,000). They are S3's rules, not configuration.

### Hash checkpoints

- While `ingest` hashes a blob upload, it saves the serialized SHA-256 state at every
  `CHECKPOINT_BYTES` (8 MiB, a multiple of the 64-byte block, so the state carries no
  buffered bytes there) and once more at the end (the final state, with its partial block).
  `sha2` 0.11 (the workspace version) can serialize and restore its state; the plan
  confirms the exact API (`SerializableState`).
- Stored on the blob row, keyed like the content (new migration, next free number):

  ```sql
  -- SHA-256 states at every 8 MiB and at the end, so that an append or ranged write hashes
  -- only the bytes from the last checkpoint on. NULL for blobs written before this column.
  ALTER TABLE blobs ADD COLUMN hash_checkpoints BYTEA;
  ```

  A packed array of `(offset, state)`. A serialized state is about 100 bytes, so a 5 GiB
  blob holds about 640 checkpoints, under 70 KB (TOAST-stored).
- Same content, same states: on a dedup hit (`ON CONFLICT` in `blob_rows.rs`) the existing
  row's checkpoints are kept.
- Inline files have none (they are at most the inline limit and are spliced in memory).
- A blob from before the migration has no checkpoints. Its first append or ranged write
  hashes from offset 0 (reading the whole object once, about today's read cost) and the new
  blob gets checkpoints. No backfill job.

### API

**Append** keeps its route and contract: `POST /v1/files/{*path}?append` with `If-Match`
required (`append_file`). Only the implementation changes.

**Ranged write** is new: `PATCH /v1/files/{*path}`.

| Header | Rule |
|---|---|
| `Content-Range: bytes {first}-{last}/{complete}` | required. `{complete}` is `*` or the file's current size (a guard). `first <= current size`: a range that starts at the end is an append, one that starts past it is `400 invalid_request` ("a write cannot start past the end of the file"). The range may extend the file. |
| `If-Match` | required, as for append (`400 invalid_request` without it, `412 version_conflict` on mismatch) |
| `Content-Length` | optional; if present it must equal `last - first + 1`. A body of another length is `400 invalid_request` and nothing is stored. |
| `Content-Digest: sha-256=…` | optional; the digest of the **body** (the range bytes), as RFC 9530 defines it for a request body |
| `Idempotency-Key`, `X-Agent-Fs-Context` | as for `PUT` |

- The response is the append's: `200` with the entry and the new `ETag`.
- `max_file_bytes` applies to the resulting size, checked before any byte is read.
- The audit row is `write` with the new `content_sha256` and size; a snapshot is written
  when the policy says so, as for any write. Media type, metadata and external key stay.
- New `KeyedOperation::Patch(path)`: a retry replays the recorded entry. A `PUT` or an
  append reusing the key is another operation, as `Append` already is.
- Access: write access on the file, checked like append (`check_existing_file` with
  `Need::Write`). A ranged write on a path that is not a file answers as an append does.

The proto gets a `ContentRange` type next to the existing range types; the client gets
`write_range(path, offset, bytes, etag)`; the CLI gets nothing in `L1`.

### Composing the new object

New module `crates/agent-fs-server/src/compose.rs`. Inputs: the base object (key, size,
checkpoints), the write offset `o`, and the new bytes as a stream of length `n`.

**Small files take the existing path.** When the base is inline, or a blob smaller than
`compose_min_bytes` (default 16 MiB), the server splices as today (prefix, new bytes,
suffix through `ingest`): copying saves little below a few parts. Bounded by the threshold.

**Part plan** (a pure function, unit-tested). With `A = base[0, o)`, `N` = the new bytes,
`B = base[o + n, size)`:

1. `A`: if `|A| >= MIN_PART_BYTES`, copy pieces of about `copy_part_bytes` (default 16 MiB),
   split evenly so that each is at least `MIN_PART_BYTES`. Otherwise download `A` and stream it
   ahead of `N`.
2. `N`: uploaded in parts of `upload_part_bytes` (8 MiB) through the existing writer.
3. If `B` is not empty and the last uploaded part is smaller than `MIN_PART_BYTES`, top it up
   with the first bytes of `B` (downloaded, at most `MIN_PART_BYTES`).
4. The rest of `B`: copy pieces as in step 1. It ends the object, so its last piece may be
   any size.

Every non-final part is at least 5 MiB, no part exceeds 5 GiB, the pieces cover the result
exactly once, and the count stays under 10,000.

**Hash plan.** Let `c` be the last checkpoint at or before `o` (the final state when
`o == size`). The new hash resumes from the state at `c` and absorbs `base[c, o)` (downloaded,
under 8 MiB), then `N`, then `B` (streamed from storage, hashed, not kept). It records the new
blob's checkpoints from `c` on; those before `c` are the base's.

What each case reads and sends:

| Case | Copied in storage | Downloaded | Uploaded |
|---|---|---|---|
| Append to 100 MB | 100 MB (6 copy parts of about 16 MiB) | nothing | the new bytes |
| 1 byte in the last 8 MiB | `A` | `base[c, o)` and `B`, under 8 MiB together | about 5 MiB (the byte plus its top-up) |
| 1 byte in the middle | `A`, most of `B` | `base[c, o)` and `B` (about 50 MB, for the hash) | about 5 MiB |
| 1 byte at offset 0 | most of `B` | all of `B` (100 MB, for the hash) | about 5 MiB |

A write near the start reads the whole file for its hash. That is inherent to a whole-file
SHA-256, and still avoids the upload.

**Execution.** Copy parts run concurrently, at most `copy_parts_in_flight` (default 8), while
the upload parts stream as they do today (at most `upload_parts_in_flight`). Memory: the
upload part buffers, one top-up buffer (5 MiB) and the hashing stream's chunk. A composed
upload takes an upload slot (`upload_slots`), like any blob upload.

**Failure.** Any failed part aborts the multipart upload (`BlobUpload::abort`); the bucket's
abort-incomplete-uploads rule and the orphan-object sweep are the safety nets, as for uploads.

### Commit, deduplication and the blob lifecycle

The composed object is handed to `commit_write` as an `Ingested { stored: Blob(key), sha256,
size }` with the `If-Match` precondition, the way `append_to` does now. So:

- **Deduplication** is unchanged: the `blobs` upsert in the write transaction; when the hash
  already exists, the composed object is deleted after commit.
- **A concurrent write wins cleanly.** The precondition is checked under the row lock at
  commit: if the base version is no longer current, the request answers `412` and the
  composed object is deleted at once (a refusal, as in `ingest_and_commit`).
- **The base object disappears during the copy.** That can happen only when the base blob
  lost its last reference (a concurrent write replaced the file and no snapshot keeps it) and
  the unreferenced-blob sweep ran. A copy that fails with `NotFound` therefore answers `412`,
  never `500`. A copy that finished before the delete produced an independent object, so
  nothing ever references a deleted object. This is why composing does not depend on H-1:
  the base is read (copied) only while the request still expects it to be current, and
  failure is detected.
- **The sweeps** see ordinary blobs and objects. No new reference kind.

### Interfaces

`BlobStore` (`src/blobs/mod.rs`) gets one method:

```rust
/// A multipart upload whose parts are copied ranges of existing objects or uploaded bytes,
/// in the order they are added.
async fn start_composed_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError>;

#[async_trait]
pub trait ComposedUpload: Send {
    async fn copy_part(&mut self, source: &BlobKey, range: ByteRange) -> Result<(), BlobError>;
    async fn write_part(&mut self, bytes: Bytes) -> Result<(), BlobError>;
    async fn finish(self: Box<Self>) -> Result<(), BlobError>;
    async fn abort(self: Box<Self>) -> Result<(), BlobError>;
}
```

`object_store` 0.14 (the current S3 client in `src/blobs/s3.rs`) has no `UploadPartCopy`. The
S3 implementation of `ComposedUpload` uses `aws-sdk-s3`, built from the same `BlobConfig`
(bucket, region, endpoint, path style) and the same standard credential chain; credentials
never appear in config or logs. The rest of `S3BlobStore` stays on `object_store`.
The testkit's `adobe/s3mock` supports `UploadPartCopy`; the plan confirms it in the first test.

Config, `[limits.upload]`:

| Key | Default | Why |
|---|---|---|
| `compose_min_bytes` | 16 MiB | below it, splicing through memory costs less than a multipart upload |
| `copy_part_bytes` | 16 MiB | at least `MIN_PART_BYTES`; 320 parts for 5 GiB, far under 10,000 |
| `copy_parts_in_flight` | 8 | copies are server-side, so concurrency costs no memory |

Validation rejects `copy_part_bytes` below 5 MiB or above 5 GiB.

### How the mount can use it later

Not part of `L1`; a separate item once `L1` is merged (proposed ID `L2`).

- **Append-only handles** already send only the new bytes with the append operation (mount
  spec, "Append-only handles"). They get the speed-up with no mount change.
- **Partial overwrites** today load the content into the buffer and upload the whole file at
  `flush`/`fsync`. The mount would record the dirty span (first to last written byte) of each
  buffer. When the base ETag is known, the span is small next to the file (say under a
  quarter) and the file is not truncated, the save is one `PATCH` of the span with the base
  ETag. One request per save keeps one server version per save, as today. Otherwise the
  whole-file upload stays.
- A `412` keeps today's meaning (`ESTALE` handling for a stale base).
- The mount needs the core test, the e2e test and the mount spec and README updates that
  `CLAUDE.md` requires for a mount behaviour change.

### Smaller version storage: content-defined chunking (later phase)

Composing keeps each version a complete object, and S3 bills a copied range as new storage.
Versions share storage only if a file is stored as **chunks**. A later item, with its own
spec, would:

- Split blob content with content-defined chunking (FastCDC: chunk boundaries come from the
  content, so an insert shifts only nearby boundaries). Average chunk around 1 MiB, applied
  only above a size threshold.
- Store each chunk once per tenant, content-addressed, and a version as a manifest (ordered
  chunk hashes). The file's `content_sha256` stays the whole-file hash.
- Costs and open points, to settle in that spec: more S3 requests per read (one per chunk in
  range); `?redirect=presigned` cannot serve a chunked file as one URL; the sweeps must
  count references from manifests to chunks, which needs H-1's mark-then-sweep
  (`unreferenced_since`) first, because a chunk can lose its last reference while a read is
  in flight far more often than a whole blob.
- Until then, `snapshot_keep_last` and `snapshot_retention_days` bound the cost of versions.

## Testing

Integration tests go in the existing `crates/agent-fs-server/tests/it` binary.

| Where | Test | Proves |
|---|---|---|
| `src/compose.rs` unit tests | part plans for append, start, middle, end, extension past the end, `A` or `B` under 5 MiB, sizes at each boundary, a 5 GiB file: every non-final part at least 5 MiB, none above 5 GiB, coverage exact, count under 10,000 | the S3 rules |
| `src/ingest.rs` unit tests | a hash resumed from any checkpoint equals the hash of the whole content | checkpoints |
| `tests/it/append.rs` | append to a 40 MiB blob: content, `content_sha256`, size and `ETag` equal a `PUT` of the same bytes; the blob row has checkpoints | composed append |
| `tests/it/append.rs` | append to a blob without checkpoints (column set to NULL) works and adds them | migration fallback |
| `tests/it/ranged_write.rs` (new module) | writes at offset 0, middle, end region, extending past the end, starting at the end; content and hash equal a full `PUT` | ranged write |
| `tests/it/ranged_write.rs` | refusals: no `If-Match`, wrong `If-Match` (`412`), start past the end, length mismatch, `{complete}` not the current size, over `max_file_bytes`, a folder or link path | the contract |
| `tests/it/ranged_write.rs` | a concurrent `PUT` between load and commit gives `412` and leaves no object (orphan sweep finds nothing to delete) | concurrency |
| `tests/it/blobs.rs` | the base object deleted during the compose gives `412`, not `500` | the sweep race |
| `tests/it/blobs.rs` | a ranged write whose result equals existing content reuses that blob and deletes the composed object | dedup |
| `tests/it/idempotency.rs` | a keyed `PATCH` retry replays the entry; a `PUT` with the same key is refused | keyed writes |
| `tests/it/ingest.rs` | server memory stays bounded during a ranged write in the middle of a 200 MiB file (the existing bounded-memory harness) | streaming |

**Benchmark:** `scale::large_file` in `crates/agent-fs-server/tests/bench/scale.rs` adds a
1-byte append (exists), a 1-byte `PATCH` at the middle (the offset its current one-byte `PUT`
uses) and in the last 8 MiB, with peak RSS. Run on s3mock (comparable to the report) and on
real S3 (`B1`). Pass: append under 0.5 s and end-region `PATCH` under 0.5 s on the s3mock
profile; middle under 1 s.

## Rollout and compatibility

- **Wire:** one new route (`PATCH /v1/files/{*path}`); append unchanged. OpenAPI and README
  change in the same PR.
- **Migration:** one nullable column on `blobs`; no rewrite, no backfill.
- **Storage:** composed objects are ordinary objects; a server without `L1` reads them.
- **Dependency:** `aws-sdk-s3` added to `agent-fs-server` for the compose path. Other S3 calls
  are unchanged.
- **S3-compatible stores** without `UploadPartCopy`: a config switch
  `blobs.compose_with_copy` (default `true`) falls back to the splice path (today's
  behaviour) when `false`.

## Open questions

1. **One S3 client or two.** This spec adds `aws-sdk-s3` only for composed uploads and keeps
   `object_store` for the rest. Moving the whole backend to `aws-sdk-s3` would leave one
   client, at the cost of rewriting `s3.rs` and its listing and presigning. Recommended: two
   clients now, revisit if a second feature needs the SDK.
2. **Multi-range `PATCH`.** One range per request keeps one version per request and a simple
   contract; a mount save with scattered writes sends their span. Recommended: one range.
3. **Roadmap ID for the mount follow-up.** Proposed `L2`, after `L1`.
