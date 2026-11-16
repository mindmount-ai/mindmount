# Large-file writes: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A change to a large file costs about the size of the change on the network: the mount sends a librsync delta (`PATCH /v1/files/{path}`), the server builds the new version in object storage and stores the Dropbox content hash, and opening a file for writing downloads nothing. Judged by five new benchmark scenarios against a measured full-upload baseline.

**Architecture:**
- `mindmount-proto` gains two shared modules: `content_hash` (the Dropbox content hash, streaming, with 4 MiB block hashes) and `delta` (librsync delta encoder and streaming decoder).
- Server: `content_sha256` becomes `content_hash`, and `content_blocks` is stored next to every `object_key` (migration `0009`, type `StoredObject`). A new `PATCH` route decodes the delta and builds the result either by streaming it through `ingest` (stream-copy path) or with S3 `UploadPartCopy` plus uploaded parts (part-copy path), rehashing only the blocks it must; then it commits like a `PUT`. `POST ?append` goes.
- Mount: one partial buffer (base, `present` and `changed` range sets, `kept_base_len`) replaces `BufferMode::{Whole, Append}`. Opening fetches nothing; holes are fetched on read. A save is a full upload or a delta: encoded from the ranges for appends and offset writes, or from `fast_rsync::diff` against a signature taken at `O_TRUNC` from the content cache for rewrites.
- Benchmark: a `large` group with five scenarios and byte counters from the mount container's interface. Its first commit is run before any delta code, as the full-upload baseline.

**Tech Stack:** Rust 2024, axum 0.8, sqlx (Postgres 17), `object_store` 0.14, `aws-sdk-s3` 1.155 (already a server dependency), `fast_rsync` 0.2.0 and `memmap2` (mount only), `sha2`; fuser; testcontainers via `mindmount-testkit` (RustFS 1.0.4, which supports `UploadPartCopy` with a source range); Node 24 with `node:sqlite` in `docker/mount-bench/`; pytest in `docker/mount-e2e/`.

**Spec:** `docs/specs/2026-11-15-large-file-writes.md` (issue #57, with the owner's decisions in its comments). Read it with this plan; section numbers below are the spec's.
- Background: mount spec `docs/specs/2026-10-24-mindmount-mount-design.md` ("Writing", "When uploads happen", "Large files", "Retries"); file history spec `docs/specs/2026-11-13-file-history.md` §3 (pending uploads, `release_keys`, the delete grace).
- Repo rules: `AGENTS.md`. Terms: `docs/glossary.md`.
- Branch: `feat/large-file-writes` (worktree `.worktrees/large-file-writes`).

## Global Constraints

- **One build, test or benchmark run at a time across all agents** (2 vCPU). Long commands run with `run_in_background` and wait for the completion notice, or `kill -0 <pid>`. Never `until ! pgrep -f …`. A benchmark run is alone on the box: no cargo, no other docker work. If a build stalls in sccache, build with `RUSTC_WRAPPER=` set to empty.
- **Test ladder (AGENTS.md "How to test"):** `cargo test --workspace --lib --bins` first; filtered tests while building (`cargo test -p <crate> --test it <module>::`); the whole `it` binary of each changed crate once per task; `cargo test -p mindmount-server --test query_plans` in each task that changes SQL; `cargo test --workspace`, fmt, clippy, the CLI dependency check and `docker/mount-e2e/run.sh`, once, in the last task. This is a Linux host: no `linux-check.sh`.
- **TDD:** each behaviour starts with a test that fails on an assertion.
- **Clean break, no compat code** (owner): no alias for `?append`, no backfill, no old-behaviour switch, no fallback branch for a case that cannot happen.
- **Dependencies:** `fast_rsync = "0.2.0"` and `memmap2` in `mindmount-mount` only; `fast_rsync` also as a dev-dependency of `mindmount-proto` (test oracle). **`arrayref` must resolve to 0.3.9 or lower** (0.3.10 was malicious, RUSTSEC-2026-0260): after adding `fast_rsync`, run `cargo update -p arrayref --precise 0.3.9` and check `cargo tree -i arrayref`. `mindmount-cli` must still not depend on `mindmount-server`, `sqlx` or `aws-sdk-s3` (AGENTS.md check).
- **Exact values from the spec:** content hash block 4,194,304 bytes (`BLOCK_BYTES`); delta magic `0x72730236`; opcodes `0x00` END, `0x01`–`0x40` short literal, `0x41`–`0x44` literal with 1/2/4/8-byte length, `0x45`–`0x54` COPY (`0x45 + 4·idx(offset width) + idx(length width)`), `0x55`–`0xff` reserved, big-endian; S3 minimum part 5 MiB (`S3_MIN_PART_BYTES`); part-copy path only for bases ≥ 16 MiB (`PART_COPY_MIN_BASE_BYTES`); start-up refusal when `max_file_bytes > 10_000 × 5 MiB`; `x-mindmount-content-hash` (64 lowercase hex); error code `content_mismatch` = 422; signature block size `max(4096, ceil(len / 1_000_000))` rounded up to a power of two; the half-file rule (a delta at least half of `len` → full upload, except on a retry of a pending `PATCH`); gate `tx ≤ 2 × changed + 64 KiB × saves`; `OPEN_RX_MAX_BYTES` = 64 KiB.
- **The expected hash** (owner, 2026-11-15): the mount sends `x-mindmount-content-hash` on every full upload and every rewrite delta (`fast_rsync::diff`), never on an append or offset-write delta. No `?blocks` route, no block-hash tracking in the mount.
- **Hole reads** (spec decision 3): a `412` on a hole read is `ESTALE` and marks the state lost; a pending (lost-answer) save is settled first.
- **Benchmark runs:** never the remote-mount profile. No run that takes hours without the owner's word. SQLite baseline: 3 commits (`BENCH_SQLITE_COMMITS=3`), with the computed total for 100. "After" run: 100 commits unless the measured per-commit time says 100 would pass 30 minutes; then 10 commits, the computed total, and tell the team lead before any longer run.
- **Words:** glossary terms or plain English. New glossary terms, each in the task that introduces its code: **content hash** (Task 3), **delta write** (Task 5), **partial buffer** (Task 8). Never item codes (the spec's scenarios are named by what they do).
- **Git:** commits `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage by explicit path. Never `git add -A`, never bare `git stash`. Do not push.
- **Mount rules (AGENTS.md):** core tests in `crates/mindmount-mount/tests/it/`, e2e tests in `docker/mount-e2e/tests/`, mount spec and README "Mount" updated.
- **Known flake:** "test environment did not start" (testkit start under load): rerun that test alone, note it, go on.
- **Decisions this plan made where the spec left room** (one line each):
  - The composition (planning parts, widening, rehash) is shared code in `crates/mindmount-server/src/delta/`; `BlobStore` gains only the per-backend primitive `compose_upload`, `None` for a backend without part copy.
  - `StoredObject { key, size, hash, blocks }` is the payload of `Stored::Blob`.
  - The content hash type lives in `mindmount-proto` (`content_hash::ContentHash`, with `sqlx::Type` under the existing `sqlx` feature); `store::ids::Sha256` stays for `Content-Digest`.
  - `run.sh` gains `--group NAME` so the baseline and final runs measure only the `large` group.
  - Signature crypto hash: 8 bytes (`SIGNATURE_CRYPTO_HASH_BYTES`); the content hash check covers a false match.
  - `?append` and the mount's append path stay until Task 8, which removes both, so every task compiles and passes.
  - The `large` group is opt-in: not in `GROUPS`, run only with `--group large`, so a default `run.sh` never starts the 1 GiB scenarios or the remote-mount profile with them.
  - `compose_upload` is a required `BlobStore` method with no `Option`: S3 is the only backend, and the path choice is by base size only. A later backend without part copy adds its own choice then; the method's doc comment says so (a backend implements it with part copies, or the choice comes back with that backend), so "later backends are one implementation each" still holds.
  - The mount's fallback after a `422` keys on the error code `content_mismatch`, not on the status alone.
  - Baseline notes go in `target/bench/large-baseline.md` (`target/` is git-ignored).

## Review Focus

1. **A file cut and regrown inside one session** (truncate to n, write past n): the bytes between n and the write are zeros, never base bytes, in the delta and after a full upload. Task 8: `cut_then_regrow_saves_zeros_not_base_bytes`; Task 9: `cut_and_regrow_delta_applies_to_zeros`.
2. **A lost `PATCH` answer, then more writes, then a save:** the retry is a `PATCH` under the same key (even when now over half the file), and the extra delta after the answer goes under a new key with `If-Match` on the answered version; the final server bytes equal the local file. Task 9: `a_retried_patch_stays_a_patch_and_converges`.
3. **Two handles on one mount**, one saves a delta while the other has the file open read-write and then reads a hole: no `ESTALE`, it reads the new version's bytes. Task 9: `a_save_by_one_handle_rebases_the_other` (a delta save leaves holes; a full upload in Task 8 fills them all, so the test belongs where holes survive a save).
4. **A delta whose copies are shorter than 5 MiB and scattered across a ≥ 16 MiB base** (the SQLite pattern: header page plus pages near the end): every part but the last is ≥ 5 MiB, and the stored bytes and hash equal a local application. Task 6: `scattered_short_copies_widen_into_legal_parts`.
5. **A rewrite whose base chunk was evicted between `O_TRUNC` and the signature read:** the save is a full upload, never a wrong delta. Task 10: `an_evicted_chunk_cancels_the_signature`.

## File Structure

| File | Responsibility |
|---|---|
| `docker/mount-bench/suite/steps.mjs`, `run-suite.sh`, `run.sh`, `report.mjs`, `compare.mjs`, `README.md` | the `large` group, `--group`, byte counters, the gate column |
| `docker/mount-bench/suite/large/*.mjs` (new) | the five scenario scripts and their set-up |
| `crates/mindmount-proto/src/content_hash.rs` (new) | Dropbox content hash: streaming hasher, block hashes, combine |
| `crates/mindmount-proto/src/delta.rs` (new) | librsync delta: command encoding, streaming decoder |
| `migrations/0009_content_hash.sql` (new) | renames, `content_blocks` |
| `crates/mindmount-server/src/ingest.rs` | content hash and blocks, optional SHA-256, `StoredObject`, inline hold step shared with the applier |
| `crates/mindmount-server/src/delta/{mod,plan,apply,rehash}.rs` (new) | the applier: path choice, stream-copy path, part planner, part-copy path, rehash |
| `crates/mindmount-server/src/blobs/{mod,s3}.rs` | `compose_upload` and its S3 implementation (`aws-sdk-s3`) |
| `crates/mindmount-server/src/api/files.rs`, `api/patch.rs` (new) | `PATCH` handler; `?append` removed (Task 8) |
| `crates/mindmount-client/src/endpoints/files.rs` | `patch`, `WriteOptions::content_hash`; `append` removed (Task 8) |
| `crates/mindmount-cli/src/commands/files.rs` (+ `hash` command) | `mindmount hash`, `put` sends the header |
| `crates/mindmount-mount/src/ranges.rs` (new) | `RangeSet` |
| `crates/mindmount-mount/src/signature.rs` (new) | block size, batch signature builder (spike) |
| `crates/mindmount-mount/src/buffer.rs` | `WriteState` as a partial buffer |
| `crates/mindmount-mount/src/core/write/{open,mod,upload,holes,delta,rewrite}.rs` | lazy open, hole reads, save choice, deltas, rewrite signature and diff |

---

### Task 1: Benchmark scenarios and the full-upload baseline (no mount or server change)

**Files:**
- Modify: `docker/mount-bench/suite/steps.mjs`, `suite/run-suite.sh`, `run.sh`, `suite/report.mjs`, `suite/compare.mjs`, `docker/mount-bench/README.md`
- Create: `docker/mount-bench/suite/large/{setup,append,sqlite,random-writes,rewrite,channel}.mjs`

**Interfaces:**
- Produces: step names (exact): `"append 1 KB to a 1 GiB log"`, `"SQLite single-row commits on a 512 MB database"`, `"256 random 4 KiB writes across 1 GiB"`, `"rewrite a 200 MB CSV, one line changed"`, `"rewrite a 200 MB CSV, one line inserted"`; step-log fields `tx_bytes`, `rx_bytes`, `open_rx_bytes`, `changed_bytes`, `saves`, `file_bytes`, `commits` (SQLite only, the `BENCH_SQLITE_COMMITS` it ran); request word `counters` answered by `run.sh` with `<tx> <rx>` of the mount container's `eth0`.

- [ ] **Step 1:** `steps.mjs`: add `large` to `STEPS` with the five names above and a new `export const OPT_IN_GROUPS = ["large"]`; `GROUPS` stays `npm`, `git`, `grep`, so a default run never includes `large`. `run.sh`: `--group NAME` (one of `GROUPS` or `OPT_IN_GROUPS`, else exit 2 with the list), passed to the suite as `BENCH_GROUPS`; `BENCH_SQLITE_COMMITS` passed through (default 100) and recorded in the header. With `--smoke`, the `large` scenarios divide every size by 64 (the existing switch; no new setting).
- [ ] **Step 1b: Check SQLite in the runner:** in the runner image, `node -e "require('node:sqlite')"` exits 0 with no flag; and 3 commits of `sqlite.mjs` on a mount (`--smoke`) produce at least 3 saves of the database (from `/metrics`), so each commit syncs. If either fails, stop and report.
- [ ] **Step 2:** `run.sh` answers the request word `counters` by reading `/sys/class/net/eth0/statistics/tx_bytes` and `rx_bytes` in the mount container (`docker compose exec -T mount cat …`); on local disk the suite skips counters. `large/channel.mjs` exports `request(word) -> Promise<string>`, the same file protocol as `run-suite.sh` `request()`.
- [ ] **Step 3:** scenario scripts, each `node large/<name>.mjs <dir>` printing one JSON line `{changed_bytes, saves_expected, file_bytes, open_rx_bytes|null}`:
  - `setup.mjs <kind> <local-dir>`: deterministic (seeded) files on the runner's local disk, made once per run: a 1 GiB log of random printable lines (exactly 1,073,741,824 bytes), a 1 GiB file of random bytes, a 512 MB SQLite database (`node:sqlite`, one table `rows(id INTEGER PRIMARY KEY, body BLOB)`, page size default), a 200 MB CSV (deterministic rows, 1 header line). The suite copies the step's file into the measured place untimed (`cp`), then syncs.
  - `append.mjs`: `open(path, 'r+')`, counters around the open (`open_rx_bytes`), write 1,024 bytes at the end, `fsync`, close.
  - `sqlite.mjs [--count-pages]`: `BENCH_SQLITE_COMMITS` single-row inserts, each its own transaction (default rollback journal, `synchronous` default). `--count-pages` (local disk only, untimed, run by the suite before the timed local passes) hashes every page before and after each commit and prints the summed changed bytes; the timed step reads that number.
  - `random-writes.mjs`: open `r+` (counters around the open), 256 writes of 4,096 bytes at seeded 4 KiB-aligned offsets, one `fsync`, close; `changed_bytes` = 1,048,576.
  - `rewrite.mjs --change|--insert`: untimed first: `cat` the file (the content cache gets its chunks). Timed: read it into memory, change one line in place (same length) or insert one line after line 10, `open(path, 'w')` (`O_TRUNC`), write all, close; `changed_bytes` = the line's length.
- [ ] **Step 4:** `run-suite.sh`: `large_step` runs set-up (untimed), then `settle` (the set-up copy's save at release lands first), then reads `counters`; runs the timed command; reads `counters` again only after `settle` returns (saves at release are counted); logs the fields above; `saves` = the step's `PUT /v1/files/{path}`, `PATCH /v1/files/{path}` (absent today), `POST /v1/files/{path}` and `POST /v1/batch` counts from `/metrics`.
- [ ] **Step 5:** `report.mjs`: for the `large` group, a bytes table `Step | Sent | Changed | Saves | Limit (2 × changed + 64 KiB × saves) | Gate | Open received | Full upload per save | Per save: time, bytes`; per-save columns divide by the step's saves, so a 3-commit baseline and a 100-commit run compare; `Gate` is `pass`/`miss` (`OPEN_RX_MAX_BYTES = 65536`, with a comment: an open is one metadata lookup, a few KiB with headers). `compare.mjs` shows `Sent before → after` for the group. README: the group, `--group`, `BENCH_SQLITE_COMMITS`, that `tx_bytes` includes TCP acknowledgements of received bytes, and that a full upload's wall time comes from the baseline run.
- [ ] **Step 6: Smoke** — `docker/mount-bench/run.sh --smoke --group large`; expected exit 0 and the bytes table in the report.
- [ ] **Step 7: Commit** — `git add` the files above; `feat(bench): five large-file scenarios with byte counters`.
- [ ] **Step 8: Baseline run** (alone on the box) — `BENCH_SQLITE_COMMITS=3 docker/mount-bench/run.sh --group large --profile local`, then the same with `--profile cloud-like`. Record both result folders, and the per-commit SQLite time and bytes with the computed total for 100, in `target/bench/large-baseline.md` (git-ignored; not committed). This is the "before" for Task 12.

### Task 2: Shared content hash and delta codec (`mindmount-proto`)

**Files:**
- Create: `crates/mindmount-proto/src/content_hash.rs`, `crates/mindmount-proto/src/delta.rs`
- Modify: `crates/mindmount-proto/src/lib.rs`, `crates/mindmount-proto/Cargo.toml` (`sha2`, `hex`, `bytes` from the workspace; dev: `fast_rsync = "0.2.0"`, `rand`)

**Interfaces:**
- Produces (`content_hash`): `pub const BLOCK_BYTES: u64 = 4_194_304;` `pub struct ContentHash([u8; 32])` (`to_hex()`, `from_hex(&str) -> Result<Self, ParseHashError>`, `Display`, serde as hex string, `sqlx::Type` as `BYTEA` under feature `sqlx`); `pub struct BlockHashes(Vec<[u8; 32]>)` (`from_packed(&[u8]) -> Result<Self, ParseHashError>`, `to_packed(&self) -> Vec<u8>`, `len()`, `get(i) -> Option<&[u8; 32]>`, `set(i, [u8; 32])`, `truncate(n)`, `push`); `pub fn hash_block(bytes: &[u8]) -> [u8; 32]`; `pub fn combine(blocks: &BlockHashes) -> ContentHash`; `pub struct ContentHasher` (`new()`, `update(&mut self, &[u8])`, `finish(self) -> (ContentHash, BlockHashes)`).
- Produces (`delta`): `pub const DELTA_MAGIC: [u8; 4] = [0x72, 0x73, 0x02, 0x36];` `pub fn copy_command(offset: u64, len: u64) -> Vec<u8>` (smallest widths); `pub fn literal_header(len: u64) -> Vec<u8>` (`0x01`–`0x40` when `len ≤ 64`); `pub const END: u8 = 0;` `pub enum DeltaEvent { Copy { offset: u64, len: u64 }, Literal(Bytes), End }` (a literal may arrive in several `Literal` pieces); `pub struct DeltaDecoder` (`new()`, `feed(&mut self, chunk: Bytes) -> Result<Vec<DeltaEvent>, DeltaError>`, `finish(&self) -> Result<(), DeltaError>`); `pub enum DeltaError { BadMagic, ReservedOpcode(u8), ZeroLength, DataAfterEnd, Truncated }` (`thiserror`).

- [ ] **Step 1: Failing tests, content hash:** `empty_is_sha256_of_nothing` (`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`); `rclone_vectors` (N bytes of `A`: 1 → `1cd6ef71e6e0ff46ad2609d403dc3fee244417089aa4461245a4e4fe23a55e42`, 4,194,304 → `d4d63bac5b866c71620185392a8a6218ac1092454a2d16f820363b69852befa3`, 4,194,305 → `8f553da8d00d0bf509d8470e242888be33019c20c0544811f5b2b89e98360b92`, 8,388,608 → `e08b3ba1f538804075c5f939accdeaa9efc7b5c01865c94a41e78ca6550a88e7`); `chunking_does_not_change_the_hash` (feeding in 1-byte, 4 MiB−1 and random chunk sizes); `combine_of_finished_blocks_equals_finish`; `packed_round_trip_and_bad_length_refused`.
- [ ] **Step 2: Failing tests, delta:** `each_opcode_width_round_trips` (literal lengths 1, 64, 65, 256, 65,536, and 2^32 for the header encoding only; copy offsets/lengths at each width boundary); `our_encoding_applies_with_fast_rsync` (encode `COPY`/`LITERAL` sequences, `fast_rsync::apply` gives the expected bytes); `fast_rsync_diff_decodes_with_ours` (`diff` of random old/new; replaying our `DeltaEvent`s over old equals new); `decoder_accepts_any_chunking` (1-byte feeds); refusals `bad_magic`, `reserved_opcode_0x55`, `zero_length_copy`, `zero_length_literal_0x41`, `data_after_end`, `truncated_before_end`; `random_writes_encode_decode_apply` (seeded: random base, random writes, cuts and regrowths, encoded as copies of kept base ranges and literals of changed ranges; applying gives the local result).
- [ ] **Step 3:** run `cargo test -p mindmount-proto --lib`; expected FAIL (missing modules).
- [ ] **Step 4:** implement both modules (no server or mount use yet).
- [ ] **Step 5:** `cargo test -p mindmount-proto --lib` PASS; `cargo update -p arrayref --precise 0.3.9`; `cargo tree -i arrayref` shows 0.3.9.
- [ ] **Step 6: Commit** — `feat(proto): Dropbox content hash and librsync delta codec`.

### Task 3: The content hash everywhere (server, client, mount, CLI)

**Files:**
- Create: `migrations/0009_content_hash.sql`
- Modify: `crates/mindmount-server/src/ingest.rs`, `store/ids.rs`, every file the grep `grep -rln 'content_sha256\|object_key' crates/mindmount-server/src crates/mindmount-server/tests` lists (the grep is the list, not this line; among them `write.rs`, `node.rs`, `versions.rs`, `history_policy.rs`, `restore/folder.rs`, `moves.rs`, `expiry.rs`, `purge.rs`, `object_queue.rs`, `batch/*.rs`, `blobs/mod.rs`, `tests/bench.rs`, `tests/query_plans.rs`), `api/files.rs`, `api/headers.rs`, `error.rs`; `crates/mindmount-proto/src/{types,api,error,wire}.rs`; `crates/mindmount-client/src/endpoints/files.rs`; `crates/mindmount-mount/src/buffer.rs`, `core/write/upload.rs`, `core/group_commit/sender.rs`; `crates/mindmount-cli/src/{output.rs,commands/files.rs,commands/history.rs}` and a new `hash` command; server tests that name `content_sha256`; `docs/glossary.md` ("content hash"; "Blob" mentions block hashes)
- Test: `crates/mindmount-server/tests/it/content_hash.rs` (new), `tests/it/schema.rs`, `tests/it/ingest.rs`, `tests/it/history/write.rs`, CLI tests

**Interfaces:**
- Consumes: `content_hash::{ContentHash, BlockHashes, ContentHasher}` (Task 2).
- Produces: `ingest::StoredObject { pub key: BlobKey, pub size: u64, pub hash: ContentHash, pub blocks: BlockHashes }`; `Stored::Blob(StoredObject)`; `Ingested { stored, hash: ContentHash, size, upload }` (field `sha256` gone); `ingest(body, db, blobs, tenant, limits, expected: ExpectedContent, upload_slots)` with `pub struct ExpectedContent { pub digest: Option<Sha256>, pub hash: Option<ContentHash> }`; `ErrorCode::ContentMismatch` (`"content_mismatch"`, HTTP 422) and `AppError::content_mismatch()`; `wire::CONTENT_HASH_HEADER = "x-mindmount-content-hash"`; `api::headers::content_hash(&HeaderMap) -> AppResult<Option<ContentHash>>`; `EntryMeta.content_hash: Option<String>` (and the change, version and listing types); client `WriteOptions.content_hash: Option<ContentHash>`; mount `Attempt.sent_hash: Option<ContentHash>`; `WriteBuffer::upload_body() -> io::Result<(reqwest::Body, ContentHash)>`.

- [ ] **Step 1: Failing tests:** `schema::content_blocks_follow_object_key` (the two checks of spec §2 refuse a key without blocks and blocks of the wrong length); `content_hash::put_stores_the_dropbox_hash` (inline and 9 MiB bodies: `content_hash` equals `ContentHasher` over the body; `content_blocks` packed and 3 blocks long for 9 MiB); `content_hash::expected_hash_mismatch_is_422_and_stores_nothing` (inline and object storage; the object's key is in `object_deletes`); `content_hash::content_digest_still_checks_plain_sha256` (400 on mismatch, 200 on match); `content_hash::edit_and_batch_store_the_hash`; `history::write::versions_copy_blocks_with_the_key` (save, merge, baseline, file restore, folder restore, move: each version's `content_blocks` equals the node's at that time; one assertion that the save's `changes.content_hash` equals the node's); `write::a_full_upload_sends_the_content_hash` (mount: the header is present and equals `ContentHasher` over the file); CLI `hash_prints_sha256sum_layout` (empty file and 4,194,305 bytes of `A`) and `put_sends_the_content_hash_header`.
- [ ] **Step 2:** run them; expected FAIL.
- [ ] **Step 3:** migration `0009_content_hash.sql`: `ALTER TABLE nodes|versions|changes RENAME COLUMN content_sha256 TO content_hash`; `ADD COLUMN content_blocks BYTEA` on `nodes` and `versions` with the two `CHECK`s of spec §2 (named constraints).
- [ ] **Step 4:** server: `ingest` hashes with `ContentHasher` and computes SHA-256 only when `expected.digest` is set; a mismatch of `expected.hash` is `content_mismatch` (abort, queue the key, as a digest mismatch does). Extract the "hold the first `inline_max` bytes, then decide" step into `pub(crate) async fn hold_inline_head(...)` for reuse by the part-copy path (Task 6). `StoredObject` flows through every query that touches `object_key`; `PUT` reads `x-mindmount-content-hash`. `api/files.rs` `reject_oversize` stays.
- [ ] **Step 5:** proto and clients: rename the API fields; client sends the header when `WriteOptions.content_hash` is set; mount: `upload_body` returns the content hash (one pass), `Attempt::outcome` compares `content_hash`, the group-commit sender compares batch answers the same way; CLI: `output.rs` shows `content_hash`; `mindmount hash <file>... | -` prints `<hex>  <name>`; `put` from a file hashes first and sets the header, from stdin sends none.
- [ ] **Step 6:** `cargo test --workspace --lib --bins`; `cargo test -p mindmount-server --test it`; `cargo test -p mindmount-server --test query_plans`; `cargo test -p mindmount-mount --test it`; `cargo test -p mindmount-cli`. All PASS.
- [ ] **Step 7:** check Dropbox's image vector once by hand: download `https://www.dropbox.com/static/images/developers/milky-way-nasa.jpg` into the scratchpad, `mindmount hash` it, expect `485291fa0ee50c016982abbfa943957bcd231aae0492ccbaa22c58e3997b35e0`; record the result for the PR.
- [ ] **Step 8: Commit** — `feat!: Dropbox content hash for every file, block hashes next to each object`.

### Task 4: Start-up limit and the object-bytes counter

**Files:**
- Modify: `crates/mindmount-server/src/config.rs`, `telemetry.rs`, `ingest.rs`, `blobs/mod.rs`
- Test: `config.rs` unit tests, `tests/it/content_hash.rs`

**Interfaces:**
- Produces: `pub const S3_MIN_PART_BYTES: u64 = 5 * 1024 * 1024;` `pub const S3_MAX_PARTS: u64 = 10_000;` (in `blobs/mod.rs`); `telemetry::record_object_bytes(how: ObjectWrite, bytes: u64)` with `pub enum ObjectWrite { Uploaded, Copied }` → `mindmount_object_bytes_written_total{how="uploaded"|"copied"}`.

- [ ] **Step 1: Failing tests:** `config::max_file_bytes_beyond_ten_thousand_parts_is_refused` (`max_file_bytes = 10_000 × 5 MiB + 1` → error naming both numbers; `= 10_000 × 5 MiB` accepted); `content_hash::uploads_count_object_bytes` (`/metrics` grows by the body size for a 9 MiB `PUT`, not for an inline one).
- [ ] **Step 2:** run; FAIL. **Step 3:** implement (doc comment on the limit: a part-copy plan cannot exceed 10,000 parts below it, so no fallback exists). **Step 4:** unit tests, then the whole server `it` binary PASS.
- [ ] **Step 5: Commit** — `feat(server): refuse a file limit beyond S3's part count; count object bytes written`.

### Task 5: `PATCH` with the stream-copy path

**Files:**
- Create: `crates/mindmount-server/src/delta/mod.rs`, `delta/apply.rs`, `crates/mindmount-server/src/api/patch.rs`
- Modify: `api/mod.rs` (route), `openapi.rs`, `store/idempotency.rs` (`KeyedOperation::Patch`, name `"patch"`), `store/write.rs` (`WriteKind::Patch`), `crates/mindmount-client/src/endpoints/files.rs` (`patch`), `docs/glossary.md` ("delta write")
- Test: `crates/mindmount-server/tests/it/files_patch.rs` (new), `tests/openapi`; port to `PATCH` the append cases of `tests/it/scopes.rs:101` (`fs:write` needed) and `tests/it/isolation.rs:246-255` (another tenant's file: 404)

**Interfaces:**
- Consumes: `delta::DeltaDecoder` (Task 2); `ingest`, `hold_inline_head`, `StoredObject`, `ExpectedContent` (Task 3).
- Produces: `delta::BaseContent { pub node: NodeRow, pub stored: BaseStored }` with `pub enum BaseStored { Inline(Bytes), Object(StoredObject) }`; `pub async fn apply_delta(state: &AppState, tenant: TenantId, base: &BaseContent, body: BoxStream<'static, AppResult<Bytes>>, limits: &IngestLimits, expected: ExpectedContent) -> AppResult<Ingested>`; `pub(crate) async fn load_base(state, op, path, if_match: (NodeId, Version)) -> AppResult<(BaseContent, EffectiveSettings)>` (from today's `load_for_append`); client `pub async fn patch(&self, path: &FsPath, body: reqwest::Body, result_len: u64, if_match: &ETag, expected_hash: Option<ContentHash>, key: Uuid) -> Result<EntryMeta>` (deadline from `result_len`).

- [ ] **Step 1: Failing tests** (`files_patch.rs`), each comparing the stored bytes with a local application of the same delta and `content_hash`/`content_blocks` with `ContentHasher` over the result: `append_to_an_inline_file`, `change_in_place_under_16_mib`, `insert_shifts_the_tail_under_16_mib`, `cut_to_a_few_bytes_is_stored_inline`, `growing_past_the_inline_limit_goes_to_object_storage`; refusals `patch_without_if_match_is_400`, `patch_with_if_none_match_is_400`, `malformed_delta_is_400` (each `DeltaError`), `copy_past_the_base_is_400`, `changed_base_is_412`, `lost_race_at_commit_is_412_and_queues_the_key`, `result_over_max_file_bytes_is_413`, `expected_hash_mismatch_is_422_and_queues_the_key`, `content_digest_covers_the_delta_body`; `a_committed_key_replays_after_412` (same key twice: second answers the first's entry); history: `a_delta_save_merges_and_releases_the_old_key_like_put`, `identical_result_makes_no_version`; each test runs the history invariant checker after its steps.
- [ ] **Step 2:** run `cargo test -p mindmount-server --test it files_patch::`; FAIL (404 route).
- [ ] **Step 3:** implement: the handler reads `If-Match` (required), `x-mindmount-content-hash`, `Content-Digest` (verified over the body stream as it is read), `Idempotency-Key`; `load_base` in a read transaction; `apply_delta` here only takes the stream-copy path: decoded events become the result stream (copies: inline slices or ranged `BlobStore::get` reads, adjacent copies joined; a copy past `base size` → `invalid_request`), fed to `ingest` with the upload slot; commit through `commit_write` with `WriteKind::Patch` and the `IfMatch` precondition; `or_replay` with `KeyedOperation::Patch`. `WriteKind::Patch.change_op` is that of `Replace`. A `NoSuchKey` reading the base answers `version_conflict` (412).
- [ ] **Step 4:** `files_patch::` PASS; `cargo test -p mindmount-server --test openapi`; whole `it` binary PASS.
- [ ] **Step 5: Commit** — `feat(server): PATCH a file with a librsync delta`.

### Task 6: The part-copy path

**Files:**
- Create: `crates/mindmount-server/src/delta/plan.rs`, `delta/rehash.rs`
- Modify: `delta/apply.rs`, `blobs/mod.rs`, `blobs/s3.rs`
- Test: `delta/plan.rs` unit tests, `tests/it/files_patch.rs`

**Interfaces:**
- Consumes: Tasks 4 and 5.
- Produces: `#[async_trait] pub trait ComposedUpload: Send { async fn upload_part(&mut self, number: u16, bytes: Bytes) -> Result<(), BlobError>; async fn copy_part(&mut self, number: u16, source: &BlobKey, range: ByteRange) -> Result<(), BlobError>; async fn complete(self: Box<Self>) -> Result<(), BlobError>; async fn abort(self: Box<Self>) -> Result<(), BlobError>; }` — `upload_part` and `copy_part` queue the part and return once a slot is free (at most `upload_parts_in_flight` in flight); `complete` waits for every part, and fails if one failed; `BlobStore::compose_upload(&self, key: &BlobKey) -> Result<Box<dyn ComposedUpload>, BlobError>` (required); `BlobError::SourceMissing` (`NoSuchKey`); `plan::PartPlanner` (`new(part_bytes: u64)`, `push(&mut self, segment: Segment) -> Vec<PlannedPart>`, `finish(self) -> Vec<PlannedPart>`) with `pub enum Segment { Copy { offset: u64, len: u64 }, Literal(u64) }` and `pub enum PlannedPart { Copy { offset: u64, len: u64 }, Upload(Vec<Piece>) }`, `pub enum Piece { Base { offset: u64, len: u64 }, Literal { len: u64 } }`; `rehash::reusable_base_block(out_block: u64, segments: &[(u64, Segment)], base_len: u64) -> Option<u64>`.

- [ ] **Step 1: Failing unit tests (`plan.rs`):** `a_long_copy_is_one_copy_part`; `a_short_copy_between_literals_is_read_into_the_upload_part`; `a_pending_part_under_5_mib_is_filled_from_the_next_copy`; `upload_parts_cut_at_part_bytes`; `only_the_last_part_may_be_short`; `parts_never_exceed_ten_thousand_at_max_file_bytes` (property, seeded); `rehash::aligned_unshifted_block_reuses_the_base_hash`, `shifted_block_is_rehashed`, `last_block_reused_only_at_equal_length`.
- [ ] **Step 2: Failing it tests** (bases ≥ 16 MiB, RustFS): `append_to_a_large_file_copies_and_rehashes_the_last_block` (the object-bytes counter shows `copied` ≈ base and `uploaded` ≤ 5 MiB + literal); `change_in_place_in_a_large_file`; `insert_near_the_top_of_a_large_file`; `scattered_short_copies_widen_into_legal_parts` (writes at 0, 4 KiB, 8 MiB, end); `cut_of_a_large_file_to_a_few_bytes_is_stored_inline`; `expected_hash_mismatch_aborts_the_multipart_upload` (no object under the key; key queued); `a_base_object_gone_answers_412`.
- [ ] **Step 3:** run; FAIL.
- [ ] **Step 4:** implement: the S3 `ComposedUpload` with `aws-sdk-s3` (`CreateMultipartUpload`, `UploadPart`, `UploadPartCopy` with `x-amz-copy-source-range: bytes=first-last` only, `CompleteMultipartUpload`, `AbortMultipartUpload`), the client built from `BlobConfig` (endpoint, region, credentials, path style), parts in flight up to `upload_parts_in_flight`; `apply_delta` takes the part-copy path when the base is an object of at least `PART_COPY_MIN_BASE_BYTES` (16 MiB) ; the result's head is held by `hold_inline_head` and stored inline when it ends within the tenant limit; the pending upload is registered before the first part; each base byte is read at most once (one ranged read feeds both the upload part and the rehash); the expected hash is checked before `complete`. Count `copied` and `uploaded` bytes.
- [ ] **Step 5:** unit and filtered tests PASS; whole `it` binary; `query_plans` (no new SQL expected; run because `load_base` moved).
- [ ] **Step 6: Commit** — `feat(server): build a delta's result with S3 part copies`.

### Task 7: Signature spike (mount)

**Files:**
- Create: `crates/mindmount-mount/src/signature.rs`
- Modify: `crates/mindmount-mount/Cargo.toml` (`fast_rsync = "0.2.0"`, `memmap2`), `lib.rs`

**Interfaces:**
- Produces: `pub const SIGNATURE_CRYPTO_HASH_BYTES: u32 = 8;` `pub fn block_size_for(len: u64) -> u32` (`max(4096, ceil(len / 1_000_000))` rounded up to a power of two); `pub struct SignatureBuilder` (`new(block_size: u32)`, `push(&mut self, bytes: &[u8])` accepting any chunking and keeping a partial block across calls, `finish(self) -> fast_rsync::Signature`).

- [ ] **Step 1: Failing tests:** `block_sizes` (0 and 200 MB → 4096; 4,096,000,001 → 8192; 5 GiB → 8192); `builder_matches_one_slice` (random 9 MiB + 123 bytes, fed in 1 MiB, 3 MiB + 7 and 1-byte pieces: `serialized()` equals `Signature::calculate` on the whole); `diff_against_built_signature_applies` (`fast_rsync::diff` then `apply` gives the new data).
- [ ] **Step 2:** run; FAIL. **Step 3:** implement: compute per whole-block batch with `Signature::calculate`, strip each batch's 12-byte header after the first, `Signature::deserialize` the joined bytes. If the parity test cannot pass, stop and report: the spec's fallback (copy the base into one temp file and map it) then applies in Task 10. **Step 4:** PASS; `cargo tree -i arrayref` still 0.3.9.
- [ ] **Step 5: Commit** — `feat(mount): build a librsync signature from cached chunks`.

### Task 8: The partial buffer (mount), and `?append` removed

**Files:**
- Create: `crates/mindmount-mount/src/ranges.rs`, `core/write/holes.rs`
- Modify: `buffer.rs`, `core/write/{mod,open,upload,release}.rs`, `core/read.rs`, `core/group_commit/sender.rs`, `remote.rs`, `errno.rs` (`Op::Append` goes), `config.rs` (`IN_MEMORY_UPLOAD_MAX_BYTES` goes); server `api/files.rs` (append route and helpers go), `api/mod.rs`, `openapi.rs`, `store/idempotency.rs` (`Append` goes), `store/write.rs` (`WriteKind::Append` goes); client (`append` goes); `docs/glossary.md` ("partial buffer")
- Test: `ranges.rs` unit tests; `crates/mindmount-mount/tests/it/write.rs`, `append.rs` (rewritten: appends now through the partial buffer), new `tests/it/partial.rs`; server `tests/it/append.rs` removed

**Interfaces:**
- Produces: `PendingUpload.sent_len` keeps one meaning: the result length the pending request sent (a `PUT`'s whole size, a `PATCH`'s `result_len`); `base_size` always comes from the same record as the base ETag (when `base_etag_for` returns a served ETag, the size is that version's, from the served record, never `meta`'s). `ranges::RangeSet` (`insert(Range<u64>)`, `cut(len: u64)`, `missing_in(Range<u64>) -> Vec<Range<u64>>`, `covers(Range<u64>) -> bool`, `iter() -> impl Iterator<Item = Range<u64>>`, `total() -> u64`); `WriteState` fields `base: SaveBase` (kept), `base_size: Option<u64>`, `kept_base_len: u64`, `present: RangeSet`, `changed: RangeSet`; methods `holes_in(&self, Range<u64>) -> Vec<Range<u64>>`, `fill(&mut self, at: u64, bytes: &[u8]) -> io::Result<()>` (writes only into non-present parts), `rebase(&mut self, etag: ETag, size: u64)`; `PendingUpload { key, sent_len, kind: SaveKind }` with `pub enum SaveKind { Put, Patch }`; `MountCore::fill_holes(&self, inode: Option<&InodeGuard>, state: &mut WriteState, range: Range<u64>) -> Result<(), Errno>`.

- [ ] **Step 1: Failing tests:** unit `ranges::*` (merge, cut, missing, covers); `partial::opening_for_write_fetches_no_content` (request counts: one metadata lookup, no `GET` of content, for `r+`, `w`, `a`, `a+`); `partial::reads_fill_holes_and_never_overwrite_writes`; `partial::cut_then_regrow_saves_zeros_not_base_bytes`; `partial::a_hole_read_after_another_writer_is_estale_and_marks_lost`; `partial::truncate_of_a_closed_file_loads_nothing`; `partial::small_file_append_saves_whole_through_group_commit`; existing `write::*`, `append::*`, `group_commit::*` adjusted only where they assert today's eager load or the append route (list each in the task report). Server tests that call the removed route or client `append` go with it: `tests/it/append.rs`, `tests/it/client.rs:1127,1241`, `tests/it/concurrency.rs:568` (the scope and isolation cases were ported in Task 5).
- [ ] **Step 2:** run `cargo test -p mindmount-mount --test it partial::`; FAIL.
- [ ] **Step 3:** implement: `BufferMode`, `switch_to_whole`, `replace_with_whole`, `rebase_append`, `appending`, `send_append`, `check_append_settled`, `IN_MEMORY_UPLOAD_MAX_BYTES` go. `new_write_state` installs a lazy state (no `load_into`); `O_TRUNC` sets `kept_base_len = 0`. `read_from_buffer` calls `fill_holes` first (from the content cache when it holds the base version, else `read_range` pinned to the base in `range_chunk_bytes` chunks, inserted into the cache); with a pending key it settles that save first, in the lock order of the mount spec ("Lock order"): drop the state lock, take the path pass and the InodeLock, take the state lock again, check the pending key again (another handle may have settled it), commit, then fill the holes pinned to the answered version. Every save in this task is still a full upload: `commit` fills all holes, then `send_whole`; the group-commit sender fills holes before taking its copy (under the InodeLock). After any save, `rebase`. Remove the server's `?append` route, its helpers and test module, and the client's `append`.
- [ ] **Step 4:** `partial::`, then the whole mount `it` binary, `cargo test -p mindmount-server --test it` and `--test openapi` PASS.
- [ ] **Step 5: Commit** — `feat(mount)!: one partial buffer; opening for writing fetches nothing; append route removed`.

### Task 9: Delta saves for appends and offset writes

**Files:**
- Create: `crates/mindmount-mount/src/core/write/delta.rs`
- Modify: `core/write/upload.rs`, `remote.rs` (`patch`, `RequestKind::Patch`)
- Test: `crates/mindmount-mount/tests/it/delta.rs` (new); `crates/mindmount-mount/tests/common/proxy.rs` gains `Proxy::client_bytes() -> u64` (bytes forwarded from the mount, headers included), the test's measure of bytes sent

**Interfaces:**
- Consumes: `delta::{copy_command, literal_header, DELTA_MAGIC, END}` (Task 2), client `patch` (Task 5), Task 8's state.
- Produces: `pub(super) struct RangeDelta { pub encoded_len: u64, pub result_len: u64 }` and `fn range_delta(state: &WriteState) -> RangeDelta`; `fn range_delta_body(state: &WriteState) -> io::Result<reqwest::Body>` (streamed: header, commands, literal bytes read from the buffer in 1 MiB pieces); `enum SaveChoice { Full, RangeDelta(RangeDelta) }` and `fn choose_save(state: &WriteState, inline_max: Option<u64>) -> SaveChoice`.

- [ ] **Step 1: Failing tests:** `delta::append_sends_only_the_new_bytes` (`Harness::behind_proxy`; `client_bytes()` grows by under 2 × 1 KB + 64 KiB for a 20 MiB file); `delta::offset_writes_send_a_delta`; `delta::cut_and_regrow_delta_applies_to_zeros`; `delta::half_the_file_or_more_is_a_full_upload`; `delta::base_within_inline_limit_is_a_full_upload`; `delta::no_expected_hash_on_range_deltas` (header absent); `delta::a_retried_patch_stays_a_patch_and_converges` (lost answer, more writes so the delta passes half the file, next save is a `PATCH` with the same key; the extra delta uses a new key and `If-Match` on the answered version; server bytes equal the local file); `delta::a_412_after_replay_is_a_lost_save`; unit `delta::tests::choose_save_rules`, one row per rule (a pending `PATCH` after a cut to a few bytes → `PATCH`; a pending `PUT` with a small change → `PUT`; a new file → full; base unknown → full; base within the inline limit → full; result within the inline limit → full; delta at half of `len` → full; a small change to a large base → range delta); `delta::a_closed_file_truncate_is_a_delta` (`truncate(2)` of a closed 20 MiB file to 10 MiB sends a delta of one `COPY`); `delta::a_save_by_one_handle_rebases_the_other` (20 MiB base, two handles, one writes near the end and saves a delta, the other reads an unread range: new version's bytes, no `ESTALE`); `delta::a_hole_read_settles_a_lost_save_first` (20 MiB base, write near the end, save with `lose_answers`, then read an unread range: the pending save is settled and the read returns the answered version's bytes, no `ESTALE`); `delta::parity_random_writes_cuts_and_saves` (seeded: random writes, cuts, regrowths and saves on a 20 MiB file through the mount equal the same operations on a local file, read back from the server).
- [ ] **Step 2:** run; FAIL. **Step 3:** implement `choose_save`, rules in this order: (1) a pending key → its recorded `SaveKind`, whatever else holds (a key replays only to the same operation, `store/idempotency.rs:265-269`); (2) full when new, base unknown, base or result within the inline limit, or `encoded_len ≥ result_len / 2`; (3) else a range delta; `upload_once` sends `PATCH` with the `RangeDelta` body and records `SaveKind::Patch`; on an answer to a retried key without a hash: rebase onto it, keep `changed`, save once more under a new key. **Step 4:** PASS; whole mount `it` binary.
- [ ] **Step 5: Commit** — `feat(mount): save appends and offset writes as deltas`.

### Task 10: Rewrites: signature at `O_TRUNC`, diff, expected hash

**Files:**
- Create: `crates/mindmount-mount/src/core/write/rewrite.rs`
- Modify: `buffer.rs` (`signature` slot), `core/write/{open,mod,upload}.rs`, `content.rs` (read a version's chunks in order without changing their recency more than a read does); test seams under `test-seams`: `ContentCache::remove(&ContentKey)`, a signature hold (its own seam in `core/write/rewrite.rs`, not a request `HoldPoint`) that pauses the signature task before it opens chunk `n`, and `Remote::refuse_next(RequestKind, ApiError)` that answers the next request of that kind with that error without sending it
- Test: `crates/mindmount-mount/tests/it/rewrite.rs` (new)

**Interfaces:**
- Consumes: `signature::{SignatureBuilder, block_size_for}` (Task 7), Task 9's `choose_save`.
- Produces: `pub enum SignatureSlot { None, Computing(JoinHandle<Option<fast_rsync::Signature>>), Ready(fast_rsync::Signature) }` on `WriteState`; `fn start_signature(&self, state: &mut WriteState)` (called on `O_TRUNC` open and on a cut to 0 when the base is over the inline limit); `async fn rewrite_delta(&self, state: &WriteState) -> Result<Option<RewriteDelta>, Errno>` returning `None` when the diff output reaches half of `len` (not on a retry of a pending `PATCH`); `RewriteDelta { file: std::fs::File, encoded_len: u64, hash: ContentHash }`.

- [ ] **Step 1: Failing tests:** `rewrite::a_rewrite_after_a_read_sends_a_small_delta` (behind the test proxy: 20 MiB CSV read, then `O_TRUNC` + one line changed: `client_bytes()` grows by under 2 × line + 64 KiB, header `x-mindmount-content-hash` present and correct); `rewrite::an_inserted_line_sends_a_small_delta`; `rewrite::a_rewrite_without_a_cached_base_is_a_full_upload`; `rewrite::an_evicted_chunk_cancels_the_signature` (hold the task at chunk 1, `remove` chunk 1, release: the save is a full upload); `rewrite::a_rewrite_of_unrelated_content_is_a_full_upload` (diff over half); `rewrite::a_422_falls_back_to_a_full_upload_with_a_new_key` (`refuse_next(RequestKind::Patch, content_mismatch)`; the fallback `PUT` goes through and the server holds the local bytes); `rewrite::a_lost_rewrite_answer_with_a_matching_hash_needs_no_extra_save` (`lose_answers` on the `PATCH`; the retry's answer carries the sent hash: no extra delta); `rewrite::range_chunk_bytes_not_a_multiple_of_the_block_size` (config 3 MiB + 1 byte).
- [ ] **Step 2:** run; FAIL. **Step 3:** implement: the signature task reads the cached whole version or its chunks in order on the blocking pool; a missing chunk returns `None`. At save: wait for `Computing`; map the buffer read-only with `memmap2` (an `unsafe` block with a `// SAFETY:` comment: the state lock is held, and only this mount writes the unnamed temp file); `fast_rsync::diff` into a writer over an unnamed temp file that refuses past `len / 2`; content hash from the map on the blocking pool; send `PATCH` with the header. On `422`: log to `/.mindmount/errors` as a mount bug, then one full upload with a new key. **Step 4:** PASS; whole mount `it` binary.
- [ ] **Step 5: Commit** — `feat(mount): rewrite a large file as a delta against its cached version`.

### Task 11: End-to-end tests and docs

**Files:**
- Modify: `docker/mount-e2e/tests/test_behaviour.py`; `docker/mount-e2e/known-pjdfstest-failures.txt` (only if a result changes); `docs/specs/2026-10-24-mindmount-mount-design.md`, `docs/specs/2026-10-23-mindmount-server-design.md`, `docs/specs/2026-11-06-mindmount-cli-design.md`, `README.md`

- [ ] **Step 1: e2e tests:** `test_append_to_a_large_file_sends_a_delta` (`>>` onto a 20 MiB file; server bytes and `content_hash` checked through the API); `test_dd_notrunc_write_at_an_offset`; `test_rewrite_after_read`; `test_sqlite_over_the_inline_limit` (a few commits, `PRAGMA integrity_check` on a fresh copy read back). (Opening without a download is covered by the core test and by the benchmark's gate through the kernel.)
- [ ] **Step 2:** `docker/mount-e2e/run.sh` (alone on the box); expected all PASS, pjdfstest and fsx as their baseline.
- [ ] **Step 3: Docs** per spec §8: mount spec ("Writing": partial buffer, "Loading streams to disk", "Append-only handles" removed; "When uploads happen": delta or full; "Large files": hole reads and the same-mount rule; the commands table (`>>` on a large file: one delta; on a small file: one save through group commit); "Retries": a pending `PATCH` stays a `PATCH`; "Known limitations"); server spec (API table, data model, the delta write); CLI spec (`hash`, `content_hash`); README ("Mount", the API list, `mindmount hash`, the content hash).
- [ ] **Step 4: Commit** — `test(e2e): large-file writes through the kernel; docs`.

### Task 12: Full suite and the benchmark "after"

- [ ] **Step 1:** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace`; the CLI dependency check from AGENTS.md; `cargo tree -i arrayref` (0.3.9). All pass.
- [ ] **Step 2:** `BENCH_SQLITE_COMMITS=3 docker/mount-bench/run.sh --group large --profile cloud-like`; read the SQLite per-commit time. If 100 commits would take under 30 minutes, run `BENCH_SQLITE_COMMITS=100`; otherwise run 10, report the computed total for 100, and tell the team lead before any longer run. Then `--profile local` with the commit count the cloud-like probe chose (no second probe).
- [ ] **Step 3:** `docker/mount-bench/run.sh compare <baseline> <after>` for each profile. Check the hard gate (every `large` step `pass`, open received ≤ 64 KiB). Report wall times against the starting targets (under 0.5 s per save for the append and offset-write steps, under 2 s for the rewrites, cloud-like) and object bytes written; each miss gets an issue, written in plain words, and the PR ships with its numbers.
- [ ] **Step 4:** record the numbers and the Dropbox image check for the PR; no remote-mount run.
