# Large-file writes: design

**Status:** designed on 2026-11-15 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-14 (initiative note `docs/product/initiatives/14-large-file-writes.md`,
decisions 1–5 and the defaults accepted with them). Built on main at ce673a0 (file history,
#50).

## Goal

A change to a large file costs about the size of the change on the network, not the size of
the file: an append to a log, writes at offsets (a database, random updates), and an agent
rewriting a big file with a small change. Opening a large file for writing downloads nothing.

The mount sends a **delta write**: a librsync delta against the version it last saw, and the
server builds the new version in object storage from the old object and the delta. Every file
gets a **content hash**, the Dropbox content hash, which the server can update for a delta by
rehashing only the 4 MiB blocks the delta touches.

## Done when

The speed benchmark gains five scenarios, each against local disk and against a full upload,
in the local and cloud-like profiles (the remote-mount profile runs once, at the very end,
after the cloud-like numbers satisfy the owner):

| # | Scenario | Case | Today, network |
|---|---|---|---|
| S1 | Append 1 KB to a 1 GiB log (read-write handle), `fsync` | append | ~1 GiB |
| S2 | SQLite: 100 single-row commits on a 1 GiB database | offset writes near byte 0 | ~100 GiB |
| S3 | Random 4 KB writes across a 1 GiB file, one `fsync` | offset writes, scattered | ~1 GiB |
| S4 | Rewrite a 200 MB CSV, one line changed in place | rewrite, no shift | 200 MB |
| S5 | Rewrite a 200 MB CSV, one line inserted near the top | rewrite, shifted tail | 200 MB |

- **Hard gate: network bytes** sent by the mount, at most 2× the changed bytes plus 64 KiB per
  save; and opening a file for writing downloads nothing (at most `OPEN_RX_MAX_BYTES` received
  by the mount during the open, a metadata lookup; section 7).
- **Reported, not gated:** wall time (starting targets: under 0.5 s per save for the appends
  and offset writes and under 2 s for the rewrites, cloud-like, including the mount's diff) and
  object-storage bytes written (uploaded and copied). A miss does not hold the PR: it ships with
  its numbers, each miss gets an issue, the owner decides.
- **Against a full upload** is measured: the plan's first task adds only the five scenarios to
  the harness, and that commit is run (local and cloud-like) before any delta code exists. The
  finished branch's run is compared with it by `run.sh compare`. The report also shows, per
  save, the file size (what a full upload sends).

## Context (main, ce673a0)

- **Mount buffer** (`crates/mindmount-mount/src/buffer.rs`, `core/write/`). A write handle's
  `WriteState` holds a `WriteBuffer` (an unnamed temp file, or bytes in memory for a queued
  small file) in one of two modes, `BufferMode::Whole` and `BufferMode::Append`
  (`buffer.rs:306-315`). A read-write open loads the whole file first (`core/write/open.rs`
  `new_write_state`, from the content cache or as 1 MiB version-pinned ranges, `load_into`). A
  write-only `O_APPEND` handle keeps only the new bytes and sends them with the append route up
  to 64 MiB (`IN_MEMORY_UPLOAD_MAX_BYTES`); a read or a write elsewhere switches it to whole
  (`switch_to_whole`, `core/write/mod.rs`). Every save uploads the whole buffer
  (`core/write/upload.rs` `send_whole`), with the SHA-256 of the body kept to detect a replay
  of an older attempt (`Attempt::outcome`).
- **Append route** (`api/files.rs:668-796`). `POST /v1/files/{path}?append` with `If-Match`
  reads the whole current content back from object storage and ingests it again with the body,
  so its cost grows with the file.
- **Ingest** (`ingest.rs`). One streaming function decides inline or object storage by size
  (`inline_max_bytes`, 256 KiB by default), hashes with SHA-256, registers the pending upload,
  and uploads in parts of `upload_part_bytes` (8 MiB). `PUT`, append and edit all use it.
  `Content-Digest` (RFC 9530, `sha-256`) is checked when sent (`api/headers.rs:171`).
- **Storage model** (file history, `docs/specs/2026-11-13-file-history.md`). Every upload is a
  new object; a key is referenced by a node and by versions; `object_queue::release_keys`
  queues a key once its last reference goes; a pending upload row covers an object from its
  first byte to its commit. A version stores the node's key and `content_sha256`.
- **Idempotency.** Single-file writes carry `Idempotency-Key`; a keyed write that fails with a
  replayable error (`412` included) answers the first attempt's recorded result when that
  attempt committed (`api/idempotency.rs:49-66`, `store/idempotency.rs`). The mount keeps the
  key of an upload whose answer was lost and reuses it (`PendingUpload`).
- **Version-pinned reads.** A ranged `GET` with `If-Match` is checked against the file's
  current version (`api/files.rs` `build_read`). The mount spec already says that a large
  read-only handle whose file another writer saved reads `ESTALE` ("Pinned to a version",
  `docs/specs/2026-10-24-mindmount-mount-design.md:287-292`).
- **Content cache** (`content.rs`): a 1 GiB LRU on disk keyed by (node, version), holding a
  whole version up to `whole_file_max_bytes` (8 MiB) or 1 MiB range chunks
  (`ContentKey::chunk`). An evicted file stays readable while open.
- **Object storage.** `BlobStore` (`blobs/mod.rs`) wraps `object_store` 0.14, which has no part
  copy. `aws-sdk-s3` is already a server dependency (`migrate --s3-lifecycle`). S3 limits:
  parts of at least 5 MiB except the last, at most 10,000 parts, `max_file_bytes` 5 GiB.
- **Benchmark** (`docker/mount-bench/`). Groups `npm`, `git`, `grep` (`suite/steps.mjs`), run by
  `suite/run-suite.sh`; per-step time and request counts per route from the server's
  `/metrics` (`suite/metrics.mjs`). No byte counts.

### Facts checked for this design

- **RustFS 1.0.4** (the test and benchmark S3 store, pinned in `crates/mindmount-testkit/src/lib.rs`
  and the compose files) supports `UploadPartCopy` with `x-amz-copy-source-range`
  (`rustfs/src/app/multipart_usecase.rs`, `execute_upload_part_copy`; range parsing in
  `rustfs/src/storage/options.rs`). It also accepts suffix and open ranges that AWS refuses, so
  the server always sends `bytes=first-last`. The tests therefore cover the part-copy path; no
  second test store is needed.
- **`fast_rsync` 0.2.0** (Dropbox, Apache-2.0, released 2023-03-31, one runtime dependency
  `arrayref`): `Signature::calculate(&[u8], SignatureOptions { block_size, crypto_hash_size })`
  (MD4 signatures only, `rs\x016`), `Signature::index()`, `diff(&IndexedSignature, &[u8], impl
  Write)`, `apply`/`apply_limited` (in memory). `diff` writes the librsync delta format and its
  tests check librsync interop in both directions. It needs only the old content's signature,
  but the whole new content as one slice; `Signature::calculate` needs the old content as one
  slice. No streaming API. **`arrayref` 0.3.10 was a malicious release (RUSTSEC-2026-0260,
  removed from crates.io); the lockfile must keep `arrayref` at 0.3.9 or lower.**
- **librsync delta format** (`prototab.h`, `doc/formats.md`): magic `0x72730236`; `0x00` END;
  `0x01`–`0x40` a literal of 1–64 bytes; `0x41`–`0x44` a literal with a 1/2/4/8-byte length;
  `0x45`–`0x54` COPY with 1/2/4/8-byte offset and length (opcode `0x45 + 4·idx(offset width) +
  idx(length width)`); `0x55`–`0xff` reserved; integers big-endian.
- **Dropbox content hash** (docs.dropboxapi.com, "Content hash"): SHA-256 of each 4,194,304-byte
  block, the raw digests concatenated, SHA-256 of that, lowercase hex. Empty content:
  `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`. Published vector:
  `milky-way-nasa.jpg` (9,711,423 bytes) →
  `485291fa0ee50c016982abbfa943957bcd231aae0492ccbaa22c58e3997b35e0`. rclone's
  `backend/dropbox/dbhash/dbhash_test.go` gives vectors for N bytes of `A`: 1 →
  `1cd6ef71e6e0ff46ad2609d403dc3fee244417089aa4461245a4e4fe23a55e42`, 4,194,304 →
  `d4d63bac5b866c71620185392a8a6218ac1092454a2d16f820363b69852befa3`, 4,194,305 →
  `8f553da8d00d0bf509d8470e242888be33019c20c0544811f5b2b89e98360b92`, 8,388,608 →
  `e08b3ba1f538804075c5f939accdeaa9efc7b5c01865c94a41e78ca6550a88e7`.

## Decisions

Decisions 1–5 of the initiative note and its stated defaults are the scope and are not repeated
in full. The design decisions below were answered by the owner proxy or set as defaults by the
tech lead or the team lead; the issue's decisions comment lists each with its implications and
reversibility.

1. **The expected content hash is optional on every delta write** (proxy, question on when the
   hash is sent). The server checks it when present (`422` on a mismatch) and always computes
   and stores the content hash itself. The mount sends it whenever every byte of the result is
   local: always for a rewrite, and for an append or offset write only when the whole file is
   in the buffer. It never downloads anything to compute it. This restates the initiative's
   decision 2 ("one write carries … the expected content hash") as "carries it when the client
   can compute it": the hash of the result needs every 4 MiB block a change touches and the
   block hashes of the others, which a lazy buffer does not have; computing it would download
   up to the whole file per save. The hash check exists for the rewrite's untrusted MD4
   matching, and a rewrite always has it. Appends and offset writes are encoded straight from
   the written ranges and rely on `If-Match` and the encoder's tests.
2. **A retry is safe through the idempotency key** (team lead and proxy). `PATCH` is a keyed
   write like `PUT`: a retry with the same key and `If-Match` gets the first attempt's answer if
   that attempt committed, so a `412` that survives the replay always means another writer
   changed the file. A replayed answer the mount cannot check by hash is followed by one more
   small delta onto the version it answered (re-applying absolute-offset ranges is harmless).
3. **A hole read fails once another writer replaced the base** (proxy, question on hole reads;
   reopened at the team lead's request and kept). The read gets `412`, returns `ESTALE` (seen as
   `EIO` through the page cache), and the write state is marked lost, as a failed load is today.
   This is the rule read-only handles on large files already follow (mount spec, "Pinned to a
   version"). It restates decision 5's "once the old version is gone" as "once another writer
   replaced it": no route can read a replaced version of an unversioned file today. Keeping it
   readable would need a new mapping from (node, version) to the old key on every large save.
4. **A rewrite's signature is computed at `O_TRUNC` from local content** (proxy, question on
   a rewrite's old content). When every byte of the base is local (content cache, whole or all
   chunks, or the buffer's present ranges), the mount computes the base's signature in the
   background and keeps only it; otherwise the save is a full upload. Eviction after that does
   not matter.
5. **The mount diffs a memory-mapped buffer** (proxy): `memmap2` maps the buffer's temp file
   read-only and `fast_rsync::diff` reads it as one slice; the page cache holds it, not the
   heap. The fallback, if a spike shows a problem, is 64 MiB windows (each seam costs at most
   one block of literal).
6. **Signature block size** (tech lead, accepted by the proxy): the larger of 4 KiB and the
   file size divided by 1,000,000, rounded up to a power of two (4 KiB up to about 4 GB, 8 KiB at
   5 GiB). A one-line change in a 200 MB file sends one 4 KiB literal; the signature stays under
   about 8 MB at 5 GiB. The block size is at most 1 MiB, so every block falls inside one cache
   chunk, and a signature built chunk by chunk equals the one-slice signature.
7. **Only `O_TRUNC` or a truncate to 0 is a rewrite** (tech lead, accepted). A rewrite in place
   without truncation is an offset write; its delta is over half the file, so it is a full
   upload.
8. **Benchmark bytes** (proxy, question on measuring): the gate reads the mount container's
   interface counters (`tx_bytes` for saves, `rx_bytes` for the open) before and after each
   step; one new server counter, `mindmount_object_bytes_written_total{how="uploaded"|"copied"}`,
   gives the object-storage number. "Against a full upload" is a measured baseline (team lead's
   follow-up, accepted by the proxy): the harness-only first commit, run before any delta code.
9. **Error for a hash mismatch** (tech lead): a new error code `content_mismatch` (`422`), used
   by `PATCH` and by `PUT` when the expected content hash does not match. `Content-Digest`
   keeps its RFC 9530 meaning and its `400 invalid_request` on a mismatch.
10. **Words** (initiative default): delta write, content hash and partial buffer are written into
    the glossary with the code that introduces them.

## Approaches

The scope note settled the approach after a survey: one wire format (the librsync delta) for
every case, the Dropbox content hash for every file, and an applier behind `BlobStore` that
uses part copy where the store has it. The alternatives considered and dropped there:

- **`Content-Range` writes** (the earlier draft on `issue/28-o1-blob-ownership`): one format per
  case, and SHA-256 checkpoints every 8 MiB, which do not help changes near the start of a file.
- **Other content hashes** (S3 composite and full-object checksums, BLAKE3/Bao, BitTorrent v2,
  IPFS, Tiger tree, QuickXorHash, restic/borg/casync, ParallelHash, KangarooTwelve): the Dropbox
  hash is canonical, cryptographic, publicly specified with test vectors, and checkable locally
  (`rclone hashsum dropbox`).
- **Chunked storage** (a file as a manifest of shared chunks): the real fix for database-like
  files and inserts, but it reverses initiative 4's "no sharing between versions"; its own
  initiative.

Within that, this design chose between: hashing on every delta or only when computable
(decision 1); failing hole reads at replacement or keeping replaced objects readable for the
delete grace (decision 3); a signature at `O_TRUNC`, at save time, or a full local copy of the
old content (decision 4); diffing in windows or through a memory map (decision 5); and measured
or computed full-upload numbers (decision 8).

## Design

### 1. The wire format and the route

**`PATCH /v1/files/{path}`** (`fs:write`), body a librsync delta, `application/octet-stream`.

| Header | |
|---|---|
| `If-Match` | Required: the base version. Missing: `400 invalid_request` ("PATCH needs If-Match"); `If-None-Match` is refused the same way. |
| `x-mindmount-content-hash` | Optional: the expected content hash of the result, 64 lowercase hex characters. |
| `Idempotency-Key` | As on `PUT`; the keyed operation is `patch` (`KeyedOperation::Patch`, which replaces `Append`). |
| `x-mindmount-context` | As on `PUT`. |

The answer is the `PUT` answer: `200` with the entry and its `ETag`. The change is a `write`
(audit op and history op as a save). `POST /v1/files/{path}?append` goes, with `AppendQuery`,
`load_for_append`, `current_content_stream`, `append_to` and the client's `append` (clean break,
no alias). `/v1/batch` gets no delta items.

**The delta** is the librsync format, parsed by our own streaming decoder:

- magic `0x72730236`, then commands, then END; nothing after END;
- `LITERAL` (`0x01`–`0x44`): the bytes follow; `COPY` (`0x45`–`0x54`): a range of the base
  version, any offset in the base, any order (a rewrite's matches can move data);
- refused with `400 invalid_request`: a bad magic, a reserved opcode, a zero-length command, a
  `COPY` past the end of the base, data after END, or a body that ends before END;
- the result is the concatenation of the commands' bytes; a result over `max_file_bytes` is
  `413 too_large`, detected while parsing, before more is read.

**One shared codec** in `mindmount-proto` (module `delta`): the command type, a streaming
encoder (the mount writes appends and offset writes with it) and a streaming decoder (the
server parses with it). `fast_rsync` is a mount dependency only (signature and diff), never the
server's.

### 2. The content hash

- **Algorithm:** the Dropbox content hash (see "Facts checked"). One implementation in
  `mindmount-proto` (module `content_hash`): a streaming hasher that yields the block hashes
  (32 bytes each) and the final hash, and a function that combines stored block hashes with
  rehashed ones. Server, mount and CLI all use it. Unit tests: empty content, and rclone's `A`
  vectors at 1, 4,194,304, 4,194,305 and 8,388,608 bytes; Dropbox's own image vector is checked
  by an ignored test that reads the image from a path given in `MINDMOUNT_CONTENT_HASH_IMAGE`
  (the image is 9.7 MB, too big for the repo).
- **Rename:** `content_sha256` becomes `content_hash` everywhere: the columns on `nodes` and
  `versions`, the API fields (`EntryMeta`, the version and listing types in `mindmount-proto`),
  the CLI output, the idempotency records' answers. `store::ids::Sha256` becomes `ContentHash`.
  It no longer equals `sha256sum` for any file.
- **Block hashes** are stored packed, next to every `object_key`: a new column
  `content_blocks BYTEA` on `nodes` and `versions`, 32 bytes per 4 MiB block in order (40 KiB at
  5 GiB). Inline content stores none (its hash is computed from its bytes). Every code path that
  copies an `object_key` copies `content_blocks` with it: a new version, a merge, a baseline, a
  file or folder restore, a move.
- **Migration** `0009_content_hash.sql`: renames the two columns, adds `content_blocks` to both
  tables with `CHECK ((object_key IS NULL) = (content_blocks IS NULL))` and
  `CHECK (content_blocks IS NULL OR octet_length(content_blocks) = 32 * ((size_bytes + 4194303) / 4194304))`.
  The storage checks of migration 0008 that name `content_sha256` are recreated with
  `content_hash`. No backfill (no live installs); the idempotency rows' recorded bodies change
  shape, which needs nothing either.
- **Computed by the server at commit**, synchronously: `ingest` hashes with the streaming hasher
  instead of SHA-256, so `PUT`, edit and the delta fallback all store the hash and blocks; the
  batch computes it for inline items with the same function.
- **Headers:** the mount and the CLI send the expected hash in `x-mindmount-content-hash` on
  `PUT` and `PATCH`; a mismatch is `422 content_mismatch` and nothing is stored (the upload is
  aborted and its key queued, as for any refused write). `Content-Digest` keeps its RFC 9530
  meaning, the plain SHA-256 of the body, checked only when sent.
- **CLI:** `mindmount hash <local file>...` prints `<hash>  <file>` per file (the `sha256sum`
  layout); `-` reads standard input. `put` sends the header when its source is a file (hashed
  first, a second read of the local file); from standard input it sends none.

### 3. The applier

`BlobStore` gains one operation: **a new object from a base object plus a delta**. Its input
is the base (key, size, block hashes), the decoded command stream, the new key, and the
expected hash if any; its output is the new object's size, content hash and block hashes.
Each backend implements it; the delta, the hash and the API do not depend on which.

**Which path.** The server uses the part-copy path when the base is in object storage, at least
16 MiB (`PART_COPY_MIN_BASE_BYTES`), and the backend has part copy (S3 and compatible stores).
Otherwise (an inline base, a smaller base, a backend without part copy) it uses the stream-copy
path. With parts of at least 5 MiB and a 5 GiB maximum, a plan never exceeds 1,024 parts, so the
10,000-part limit cannot be reached; the plan still checks it and falls back, so a later raise
of `max_file_bytes` cannot break it.

**Stream-copy path** (generic). The result is produced as a byte stream, in order: literals
from the body, copies read from the base (ranged reads of the object, or the inline bytes), and
fed to `ingest`. `ingest` already decides inline or object storage by size, registers the
pending upload, uploads in parts, hashes, and enforces `max_file_bytes`. So a result within the
tenant's inline limit is stored inline, as with `PUT`.

**Part-copy path** (S3, through `aws-sdk-s3`, built from the same `BlobConfig` as the
`object_store` client: endpoint, region, credentials, path style). The result is cut into
parts, in output order, each either:

- a **copy part**: one contiguous range of the base, `UploadPartCopy` with
  `x-amz-copy-source-range: bytes=first-last` (always this form; RustFS accepts others AWS does
  not); or
- an **upload part**: bytes the server holds, literals plus base bytes it read.

Rules: every part except the last is at least 5 MiB (`S3_MIN_PART_BYTES`). An upload part is
cut at `upload_part_bytes` (8 MiB), so memory stays bounded. A copy span is sent as a copy part
only when it is at least 5 MiB after the bytes needed to bring a pending upload part to 5 MiB
are taken from its front; a shorter span is read from the base into the pending upload part
(the span is widened into a legal part). A copy part longer than `COPY_PART_MAX_BYTES` is split,
and copy parts run concurrently, up to `COPY_PARTS_IN_FLIGHT` (named constants, set in the
plan). Each base byte is read at most once per save.

**Rehash.** The result's block hashes come from the base where a 4 MiB result block is exactly a
base block (one copy whose source is that whole base block, at the same length): its stored hash
is reused. Every other block is hashed from its bytes: literals and base bytes the server
already reads for upload parts, plus ranged reads of the base for copy parts it must hash. An
append rehashes the base's last block only; a change in place rehashes the blocks it touches;
an insert rehashes every block after it (decision 3 of the note: the server reads them from
object storage; reported as object-storage reads, not gated).

**The check.** Once every part is sent and every block hashed, the content hash is compared
with the expected hash if one was sent. On a mismatch the multipart upload is aborted (no object
is created) and the key moved to the delete queue: `422 content_mismatch`. Otherwise the
upload is completed.

**Metrics.** `mindmount_object_bytes_written_total{how="uploaded"|"copied"}` counts bytes sent
to object storage and bytes copied inside it, on every path (`ingest` counts uploaded bytes too).

**Later backends** (Azure: Put Block From URL with a source range; GCS: compose joins whole
objects only, so the stream-copy path) are one implementation each.

### 4. The server's delta write

1. **Check the request**: `If-Match` present; the expected hash, if any, is 64 hex characters.
2. **Read the base** in a read transaction, as the append route's `load_for_append` did: resolve,
   write access, the node and version equal the `If-Match` (else `412 version_conflict`, after
   which `or_replay` answers a replay if the key committed), the base's storage (inline bytes, or
   key, size and `content_blocks`), and the tenant's settings. The transaction ends before any
   body byte is read.
3. **Build the new content** with the applier, holding an upload slot (`upload_slot_wait`, as
   `ingest`). A part-copy result registers its pending upload before its first part; the
   stream-copy path registers through `ingest`.
4. **Commit** through `commit_write` with the `If-Match` precondition, the new `Stored` content,
   its hash and its block hashes, exactly as a `PUT` commits: history (a save: the minute merge,
   identical content makes no version), `release_keys` for the replaced key (delete queue), the
   audit row, the idempotency record. A lost race is `412`, and the new key is queued.

A delta write never holds a transaction or a lock while it talks to object storage.

### 5. The mount: one partial buffer

The two buffer modes (`BufferMode::Whole`, `BufferMode::Append`) are replaced by one
**partial buffer**: a sparse temp file plus

- `base`: the version the next save replaces (ETag, size), or none for a new file;
- `len`: the file's current length;
- `kept_base_len`: the length up to which bytes not written still equal the base (the smallest
  length the file was cut to since the base; `base.size` if never cut);
- `present`: the byte ranges held locally (written, or fetched from the base);
- `changed`: the byte ranges written since the base, plus every byte at or past `kept_base_len`
  (a cut and a regrowth leaves zeros, not base bytes);
- `signature`: a rewrite's base signature, when one was computed (section 5.4).

A **hole** is a range below `min(len, kept_base_len)` that is not present.

`switch_to_whole`, `replace_with_whole`, `rebase_append`, `PendingUpload::sent_len` for appends,
`IN_MEMORY_UPLOAD_MAX_BYTES` and the 64 MiB append case go.

#### 5.1 Opening

Opening for writing fetches no content: one metadata lookup, as today (`existing_meta`). The
base is that version (a readable handle also makes it the served ETag, as today). `O_TRUNC` and
new files start at length 0; `O_TRUNC` keeps the base (for `If-Match` and as the delta's copy
source) and sets `kept_base_len` to 0. When the file is already open for writing here, the new
handle joins the state, as today.

#### 5.2 Reading and writing

- **Read:** the parts of the requested range that are holes are fetched first, through the
  existing ranged read: from the content cache when it holds the base version (whole or the
  chunks), else as version-pinned `range_chunk_bytes` ranges (1 MiB, aligned), which also fill
  the content cache. A fetched range is written only into the parts of the file that are not
  present, so a write is never overwritten by base bytes. A `412` is `ESTALE` and marks the
  state lost (decision 3), as `load_into` does today. A read-only handle on a file this mount
  writes reads through the same buffer (Concurrency model rule 3).
- **Write:** local, recorded in `present` and `changed`. Past `MAX_FILE_BYTES` is `EFBIG`, as
  today.
- **Truncate** (`setattr` size, `O_TRUNC`): sets `len`; a cut lowers `kept_base_len`. A file
  nobody here has open is cut through a fresh partial buffer (no load), saved as below.

#### 5.3 Saving

At every point that saves today (`fsync`, `flush`, `release`, the group-commit sender) the
mount picks one of:

- **Full upload**, as today (group commit for files within the known inline limit, else a
  direct `PUT`), when the file is new, the base is unknown or within the inline limit, the
  result is within the inline limit, or the delta (below) is at least half of `len`. Holes are
  fetched first (today's load, done later), then the whole buffer is sent with `If-Match`.
- **Delta write** (`PATCH`) otherwise:
  - **Rewrite** (a `signature` exists): the buffer is mapped read-only (`memmap2`) and passed to
    `fast_rsync::diff` as one slice; the delta goes to an unnamed temp file in the buffers
    folder and is sent from it. The diff stops as soon as its output reaches half of `len`
    (a writer that refuses more), and the save becomes a full upload.
  - **Append or offset writes** (no signature): the delta is encoded from the range sets with
    the shared encoder, streamed: `COPY` for each kept range of the base not changed, `LITERAL`
    for each changed range read from the buffer. Its size is known before it is sent.

  `x-mindmount-content-hash` is sent when every byte of the result is present (always for a
  rewrite), computed on the blocking pool from the buffer (decision 1).

The saved state rebases: `base` becomes the answered version, `kept_base_len` = `len`,
`changed` and `signature` are cleared, `present` is kept (the answered version holds the same
bytes there, so a later hole read pinned to it fills the rest). This holds for a full upload and
a delta write alike.

**Answers:**

- `412` (after the server's replay): the save is lost, `ESTALE`, as today.
- `422 content_mismatch` on a delta: logged as a mount bug (`/.mindmount/errors`, with the
  base and the expected hash), then one full upload with the same `If-Match`. On a full upload:
  the save failed (kept dirty, tried again at the next save), logged.
- **Lost answer** (a 5xx or no answer): the key is kept (rule 4). The next commit sends the
  delta or upload of the buffer as it is then, with the same key and `If-Match`. When the
  answer is a replay that carries a different content hash than the one sent, or when no hash
  was sent, the mount treats it as possibly older: it rebases onto the answered version but
  keeps `changed`, and sends one more delta. Writes at absolute offsets give the same bytes when
  applied again, so the extra save is harmless; it is sent with `If-Match` on the version the
  replay answered, so another writer since then still gets `412`.

#### 5.4 A rewrite's signature

When a handle opens with `O_TRUNC`, or the open buffer is cut to 0, and the base is over the
inline limit, the mount checks whether every byte of the base is local: in the content cache
(the whole version, or every 1 MiB chunk) or in the buffer's `present` ranges before the cut.
If so, a background task on the blocking pool computes the signature with the block size of
decision 6, reading one chunk at a time; chunk signatures are joined into one (one header, the
blocks in order). Only the signature is kept (about 12 bytes per block). A chunk evicted before
it is read cancels the signature: the save will be a full upload. A save waits for a task still
running. Without a signature a rewrite is a full upload; the mount never downloads a base to
diff it.

The plan's first mount task is a spike that checks, with a parity test against
`Signature::calculate` on one slice, that chunk-by-chunk signatures join into the same bytes.
If they do not, the chunks are copied into one temp file and mapped, for the signature only.

### 6. Client

`mindmount-client` gets `patch(path, body, if_match, expected_hash, key)` and the content hash
header on `put`; `append` goes. `EntryMeta.content_hash` replaces `content_sha256`.

### 7. Benchmark harness

- **Group `large`** in `suite/steps.mjs`, five steps named by what they do: "append 1 KB to a
  1 GiB log", "100 SQLite commits on a 1 GiB database", "random 4 KB writes across 1 GiB",
  "rewrite a 200 MB CSV, one line changed", "rewrite a 200 MB CSV, one line inserted". The
  steps are small Node scripts in the runner (`node:24-bookworm-slim`, no Python); SQLite
  through Node's built-in `node:sqlite`. The plan checks that `node:sqlite` runs without a
  flag in the pinned image and that each commit calls `fsync` (SQLite's default journal and
  `synchronous` settings), or the scenario saves fewer times than it claims.
- **Set-up, untimed, before the counters are read:** the step's file is created through the
  mount (a 1 GiB log and file of random bytes, a 1 GiB SQLite database, a 200 MB CSV). The
  rewrites read the file first (`cat > /dev/null`), as an editing agent does, so the content
  cache holds its chunks. Each script reports the bytes it changed.
- **Bytes:** `run.sh` reads the mount container's `/sys/class/net/eth0/statistics/{tx,rx}_bytes`
  through the request channel before and after each step, and the open's received bytes around
  the open itself (each script signals the moment through the channel). The step line records
  `tx_bytes`, `rx_bytes`, `open_rx_bytes`, the changed bytes, the saves (the step's `PATCH` and
  `PUT` counts from `/metrics`), and `mindmount_object_bytes_written_total` by `how`.
- **Gate:** the report marks a step whose `tx_bytes` exceed `2 × changed + 64 KiB × saves`, or
  whose `open_rx_bytes` exceed `OPEN_RX_MAX_BYTES` (64 KiB: a metadata lookup with headers is a
  few KiB; the constant states that reason). This is the only pass/miss column in the report.
  The report also shows the file size per save (a full upload's cost). The README says that the
  full-upload side's wall time comes from the baseline run, not from the report's computation.
- **Baseline:** the first plan task adds only this group (and the counters). Its commit is run
  with `--profile local` and `--profile cloud-like`; a step that passes the harness's step
  limit is recorded as over the limit, with its computed bytes. No scaling or sampling code.
- **Runs:** at the end, `run.sh --profile cloud-like` on the finished branch, compared with the
  baseline. No remote-mount run in this work.

### 8. Docs

- Server spec (`docs/specs/2026-10-23-mindmount-server-design.md`): the API table (`PATCH`,
  append gone), the content hash and `content_blocks` in the data model, the delta write.
- Mount spec (`docs/specs/2026-10-24-mindmount-mount-design.md`): "Writing" (one partial buffer;
  "Loading streams to disk"; "Append-only handles" goes), "When uploads happen" (delta or full),
  "Large files" (hole reads, decision 3), the table of what common commands send (`>>` on a
  large file: one delta; on a small file: one save through group commit), "Retries" (a replayed
  delta), "Known limitations".
- README: the "Mount" section (opening downloads nothing; deltas; hole reads), the API list, the
  CLI `hash` command, the content hash.
- CLI spec: `hash`; `content_hash` in outputs.
- Glossary: **delta write**, **content hash**, **partial buffer**, each in the task that
  introduces its code; "Blob" mentions the block hashes.

## Accepted limitations

- **A database-like file writes a full new object per save.** S2's 100 commits copy about
  100 GiB inside object storage, and each replaced object waits out the delete grace. Chunked
  storage (future initiative) is the fix.
- **A hole read fails once another writer replaced the base** (decision 3), also for a
  read-write handle with no changes (for example SQLite reading a database another agent
  writes). The handle must be reopened. Several agents writing one SQLite file through
  different mounts has no cross-mount locking anyway. Not built: a handle with no changes
  rebasing silently to the new version (it would mix bytes already read with new ones).
- **A rewrite of a file the mount does not hold locally is a full upload**: a file not read
  through this mount, or whose chunks were evicted before `O_TRUNC`.
- **A rewrite in place without truncation is a full upload** (decision 7).
- **`>>` on a small file** (within the inline limit) no longer sends only the new bytes: the
  file is loaded (one ranged read or a cache hit) and saved whole through group commit, because
  deltas are for files over the inline limit (initiative default).
- **On RustFS a part copy is a real copy** on the container's disk, so cloud-like wall times
  for the appends and offset writes measure RustFS copying 1 GiB per save; on S3 the copy is
  inside the service.

## Error handling

- `400 invalid_request`: `PATCH` without `If-Match` or with `If-None-Match`; a malformed delta
  (bad magic, reserved opcode, zero-length command, data after END, truncated body); a `COPY`
  past the end of the base; a malformed expected hash.
- `412 version_conflict`: the base is not the current version (read check or commit).
- `413 too_large`: a result over `max_file_bytes`.
- `422 content_mismatch` (new): the expected content hash does not match the result, on `PATCH`
  or `PUT`. Nothing is stored; the key goes to the delete queue.
- `503 unavailable`: no upload slot within `upload_slot_wait`; object storage unavailable; a
  pending upload already queued (as for `PUT`).
- Mount: `ESTALE` on a hole read after a replacement and on a lost save; a `422` on a delta is
  followed by a full upload; a failure of the local disk is reported as today (`buffer_failure`).

## Testing

All server tests are modules of `crates/mindmount-server/tests/it/`; mount core tests of
`crates/mindmount-mount/tests/it/`.

- **Codec** (`mindmount-proto` unit tests): every opcode width; encoder output applied by
  `fast_rsync::apply` (a dev-dependency) equals the expected bytes; `fast_rsync::diff` output
  decoded by ours equals `apply`'s; every refusal of the decoder; a property test (seeded random
  base, random writes, truncations and regrowths) that encodes, decodes and applies.
- **Content hash** (unit): empty, rclone's vectors, block boundaries, combining stored block
  hashes with rehashed ones equals hashing the whole; the image vector as an ignored test.
- **Server, delta writes** (`tests/it/files_patch.rs`): append, change in place, insert (shifted
  copies), truncation, a delta into the inline limit (stored inline), an inline base
  (stream-copy), a base under 16 MiB (stream-copy), a base over 16 MiB (part copy, on RustFS):
  in each, the stored bytes equal a local application of the same delta, the stored content
  hash and blocks equal a full hash of the result, and the reused block hashes are counted
  (the rehash touches only the expected blocks). Widening: copy spans shorter than 5 MiB between
  and around changes. Refusals: each `400`, `412` (changed base, at read and at commit), `413`,
  `422` (no object left: the key is queued). The idempotent retry (a committed key replays its
  answer after a `412`). History: a delta save merges and releases the replaced key like a `PUT`;
  identical content makes no version. The invariant checker of file history runs after each.
- **Server, content hash:** `PUT`, edit and batch store the Dropbox hash; `content_blocks` is
  copied with every key (version, merge, baseline, restore); `x-mindmount-content-hash` on `PUT`
  (`422`); `Content-Digest` unchanged.
- **Mount core** (`tests/it/`): opening for writing fetches nothing (request counts); hole reads
  fill only holes and never overwrite writes; a hole read after another writer's save is
  `ESTALE` and marks the state lost; append, offset writes, truncate and regrow (zeros, not base
  bytes), `O_TRUNC` with and without a signature; the save choice (inline limit, half-file
  rule, new file); a parity test: random writes, truncations and saves through the mount equal
  the same operations on a local file, read back from the server; the replay of a lost delta
  (with and without a hash) and the `422` fallback; rebase after a save; the signature spike's
  parity test.
- **Mount e2e** (`docker/mount-e2e/tests/`): `>>` on a large file, `dd conv=notrunc` at an
  offset, a rewrite after a read, a SQLite database over the inline limit with a few commits;
  each checks the server's bytes. pjdfstest and fsx run as today
  (`known-pjdfstest-failures.txt` updated only if a result changes).
- **`query_plans`**: no new query shapes beyond the base read of a delta write (the existing
  node lookup).
- **CLI**: `hash` against the vectors; `put` sends the header.

## Out of scope

- Atomic saves (write `file.tmp`, rename over `file`): the open follow-up in the initiative note,
  not designed here.
- Chunked storage, a CRC64NVME check, the mount diffing a rewrite whose old content is not local
  (initiative note, "Out of scope").
- Reading a replaced version by its ETag (decision 3).
- Delta items in `/v1/batch`.
- Any upgrade path for existing databases (clean break).

## Left to the plan

- `COPY_PART_MAX_BYTES` and `COPY_PARTS_IN_FLIGHT`, from a measurement on RustFS.
- The trait signature of the new `BlobStore` operation and how the part-copy and rehash reads
  are shared.
- The order of tasks after the harness-only first task and the signature spike.
