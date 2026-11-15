# mindmount open bugs

All known open bugs, in one place. Sources: the first diagnosis pass (2026-11-07, 63 unique findings: 10 fixed in PR #3, 2 held, 51 open), the quality-pass review, and the earlier backlog. B-24 and X-4 were fixed before the waves, wave 1 fixed X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39 and B-42, wave 2 fixed B-20, B-45, B-46, B-47, B-48, B-49 and B-50 and all of B-16 but `significant_drop_tightening`, wave 3 fixed B-03, B-08, B-09, B-10, B-31, B-32, B-33, B-35 and B-36, wave 4 fixed B-11, B-12, B-14, B-15, X-2, B-37, B-38, B-40, B-41, B-43 and B-44, wave 5 fixed B-01, B-02, B-18, B-19, B-21 and B-22, wave 6 fixed B-04, B-05, B-06, B-26, B-27, B-28, H-2, X-5, X-7 and X-8, partly fixed B-07 (the metadata cache prunes; `forget` is not honoured) and documented B-25, and two are closed by owner decision (B-34, B-51); the rest are open. Fixing them changes behaviour, so they were kept out of the quality pass (`docs/specs/2026-11-07-mindmount-quality-pass-design.md`, "Out of scope").

**Re-verified:** every bug was checked again against `main` at `0e55cae` (after quality-pass themes 1-3) on 2026-11-08. The "Where now" lines refer to `0e55cae`. Each evidence section has a **Verified 0e55cae:** paragraph with the status and any change to the fix. The quoted evidence below it is the original text from before PR #3.

**Line numbers:** later changes may move lines; check each one before fixing.

**IDs:** `B-NN` for the 51 first-pass bugs, `H-N` for the held fixes, `X-N` for other known bugs. Keep the IDs stable; mark a bug fixed here (or delete its row) in the PR that fixes it.

## Summary

| Group | Count | Open | Fixed | Closed (decision) |
|---|---|---|---|---|
| B: first-pass bugs, medium | 15 | 1 | 14 (B-13, B-03, B-08, B-09, B-10, B-11, B-12, B-14, B-15, B-01, B-02, B-04, B-05, B-06) | 0 |
| B: first-pass bugs, low | 36 | 2 | 32 (B-24, B-17, B-23, B-29, B-30, B-39, B-42, B-20, B-45, B-46, B-47, B-48, B-49, B-50, B-31, B-32, B-33, B-35, B-36, B-37, B-38, B-40, B-41, B-43, B-44, B-18, B-19, B-21, B-22, B-26, B-27, B-28) | 2 (B-34, B-51) |
| H: held fixes | 2 | 1 | 1 (H-2) | 0 |
| X: other known bugs | 8 | 0 | 8 (X-4, X-1, X-3, X-2, X-5, X-7, X-8, X-6) | 0 |
| Total | 61 | 4 | 55 | 2 |

B-16 moved from medium to low in the re-verification (code quality only). H-1 is rated medium.

This doc is also the spec for fixing them: the decisions, waves and rules below bind every fix, and each bug's evidence section holds its fix. Each wave gets its own implementation plan in `docs/plans/`.

## Owner decisions (2026-11-08)

| ID | Decision |
|---|---|
| B-33 | `/metrics` moves to its own listener, `metrics_listen_addr`, and leaves the API port. |
| B-34 | Closed as intended: the server spec says the first request creates the tenant. |
| B-37 | A settings change is logged (who, tenant, which keys). No audit row, no migration, no new `ChangeOp`. |
| B-46 | Pin Rust 1.99.1 (`rust-toolchain.toml`, CI, Dockerfiles, `linux-check.sh`) and set `rust-version = "1.99"`. |
| B-51 | Closed: a poisoned lock means a bug and fails loudly, as `core/tables.rs` states. No `parking_lot`. |
| H-1 | Deferred. The sweep's clean-up logic needs more thought first; the `unreferenced_since` note in its section is input, not a decision. |
| H-2 | Fix: a link whose target is outside the mount root must never resolve on the host. Its `readlink` text is relative and points into the status folder (`.mindmount/outside-root/<server path>`), so it always dangles. |

## Waves

One branch, `fix/open-bugs`, and one PR per wave, in this order. Issue #6 comes first. A wave that changes the API says so in its PR.

| Wave | Bugs | API change |
|---|---|---|
| 1. Issue #6 and small fixes | #6 (bench repeat read), X-1, X-3, B-13, B-17, B-23, B-29, B-30, B-39, B-42 | none |
| 2. Workspace and CI | B-16, B-20, B-45, B-46, B-47, B-48, B-49, B-50 | none |
| 3. Server request hardening, HTTP, JWT | B-03, B-08, B-09, B-10, B-31, B-32, B-33, B-35, B-36 | yes: 400 for unknown fields, extractor statuses, conditional headers, `/metrics` port |
| 4. Server storage, audit, jobs | B-11, B-12, B-14, B-15, X-2, B-37, B-38, B-40, B-41, B-43, B-44 | yes: B-11 413, B-12 paging fields |
| 5. Client and CLI | B-01, B-02, B-18, B-19, B-21, B-22 | yes: B-21 settings guard, B-22 `--token-file` |
| 6. Mount | B-04, X-8, B-05, B-06, B-07, B-25, B-28, B-26, B-27, X-5, X-7, X-6, H-2 | kernel-visible behaviour |

Closed: B-24, X-4 (fixed), B-34, B-51 (decisions). Deferred: H-1.

## Rules for every fix

- A fix starts with a test that fails before it and passes after it. A bug that cannot be reproduced first (X-6) is not fixed by guess.
- Mount fixes follow `CLAUDE.md`: a core test, an e2e test when the kernel path matters, and the mount spec and README "Mount" section updated. Mount lock order changes only with a spec update (B-04).
- An API change updates the OpenAPI document and the README in the same PR. Everything else keeps the wire, config keys and CLI output unchanged.
- Schema changes are new migrations; none is planned outside a deferred item.
- The PR that fixes a bug marks it fixed in this doc.

## B: first-pass bugs

| ID | Severity | Area | Bug | Effect on the system |
|---|---|---|---|---|
| B-01 | Medium | CLI | **Fixed** (wave 5). `cat` (and any `read_response`/`read_at` caller) can hang forever on a stalled body | `mindmount cat` waits forever if the server stops sending mid-file; a script or agent that runs it freezes. |
| B-02 | Medium | CLI | **Fixed** (wave 5). CLI `put` streams with unknown length: no deadline at all, and a known file size is thrown away | An upload from a stream can freeze forever the same way. |
| B-03 | Medium | proto/server | **Fixed** (wave 3). Request types accept unknown fields: a misspelled `if_version` silently drops the concurrency guard (14 request types lack `deny_unknown_fields`) | A misspelled field (for example `if_version`) is ignored, so the request runs without the guard the caller asked for. |
| B-04 | Medium | mount | **Fixed** (wave 6). Folder rename races with a save of a file below it that was opened after the lock set was computed | A file opened just after a folder rename starts can be saved under the old path: data lands in the wrong place. |
| B-05 | Medium | mount | **Fixed** (wave 6). A small file that grew between `stat` and `GET` is read whole into memory, up to 5 GiB | A file small at `stat` but huge at download is loaded whole into RAM (up to 5 GiB); the mount can run out of memory. |
| B-06 | Medium | mount | **Fixed** (wave 6). Multi-GiB file I/O and hashing run synchronously on Tokio worker threads | While a big file saves, other file operations on the mount stall. |
| B-07 | Medium | mount | **Partly fixed** (wave 6). Per-path tables only grow: `forget` is ignored, so the inode, metadata and orphan state is never freed | Mount memory grows with every path it has seen; a long-running mount leaks memory (backlog item M14). |
| B-08 | Medium | server | **Fixed** (wave 3). No request or body-idle timeout: slow uploaders can hold every large-upload slot | A client that stops sending holds an upload slot forever; a few such clients block all large uploads. |
| B-09 | Medium | server | **Fixed** (wave 3). Extractor rejections bypass `ApiError`: wrong status, plain text, no request id | Bad JSON gets axum's plain-text error, not the `{code, message}` body; clients cannot read the reason. |
| B-10 | Medium | server | **Fixed** (wave 3). `write-batch` buffers up to 50 MB of JSON per request with no concurrency cap | 100 parallel batches buffer about 5 GB; the server can run out of memory. |
| B-11 | Medium | server | **Fixed** (wave 4). Folder delete loads and audits an unbounded subtree in one transaction | Deleting a folder with 1M files is one huge transaction: long locks, high memory, possible timeout. |
| B-12 | Medium | server | **Fixed** (wave 4). `list_versions` returns every snapshot of a node with no limit or pagination | A file with thousands of versions returns them all in one slow, large response. |
| B-13 | Medium | server | **Fixed** (wave 1). Batch write inserts snapshots one statement per item while holding the batch's locks | A large batch holds its locks longer; other writers wait. |
| B-14 | Medium | server | **Fixed** (wave 4). The orphan-object sweep lists every tenant's entire blob prefix on every pass and holds all keys in memory | Cost grows with data: 10M objects means about 10k S3 LIST calls and about 1 GB RAM per pass. |
| B-15 | Medium | server | **Fixed** (wave 4). `list` of a folder reached through a link fails entirely when one child's shown path is too long; the cursor check also fails for any cursor under a long shown path | One child with a too-long shown path makes the whole folder listing fail. |
| B-16 | Low | workspace | **Partly fixed** (wave 2: steps 1 and the cast lints of step 2). No `[workspace.lints]`; a curated set would have caught the items below | Crates are checked with different lint rules. Code quality only. |
| B-17 | Low | client | **Fixed** (wave 1). No jitter in retry backoff | After an outage all clients retry at the same moment; a load spike hits the recovering server. |
| B-18 | Low | client | **Fixed** (wave 5). An unknown `ErrorCode` from a newer server drops the whole error body | An older client loses the message of a newer server's new error code. |
| B-19 | Low | proto/CLI | **Fixed** (wave 5). FsPath accepts control characters; CLI text output prints names raw | A file name with terminal escape codes can change the user's terminal when listed. |
| B-20 | Low | testkit | **Fixed** (wave 2). Testkit re-starts containers on every later test after a failed start (the Postgres leak is mostly not true: testcontainers removes the container on unwind) | Tests only: after one failed start, every later test in the binary starts a new container pair and can wait up to 180 s. |
| B-21 | Low | CLI | **Fixed** (wave 5). `settings set` is an unguarded read-modify-write | Two admins changing settings at the same time: one change is lost. |
| B-22 | Low | CLI | **Fixed** (wave 5). `--token` on argv; the CLI has no `--token-file` | The token shows in `ps` and shell history. |
| B-23 | Low | CLI | **Fixed** (wave 1). Writing to a closed stdout reports an error and exits 1 (`mindmount ls / | head -1`) | `mindmount cat x | head` reports failure; scripts with `pipefail` break. |
| B-24 | Low | CLI | **Fixed.** In `main` since theme 2 (task 9, f90ae27, `Text::notices` hook in `cli/src/output.rs`). Search/tree "truncated" notices bypass the writer and print enum Debug names | Was: the notice showed a Rust name, not the wire name. The `--json` part was never true: the JSON carries `truncated_reason`. |
| B-25 | Low | mount | **Documented** (wave 6). Per-file facts (`FileTable`) are never dropped for files that stay live | Slow memory growth (smaller than B-07). |
| B-26 | Low | mount | **Fixed** (wave 6). `load_into` accepts a short range answer, and `switch_to_whole` can ask for more bytes than the base version has (smaller impact than first written: the range request sends `If-Match`, so a stale ETag gives 412 and `ESTALE`) | A short answer leaves the local copy short. Hard to reach: a stale served ETag already ends in `ESTALE`. |
| B-27 | Low | mount | **Fixed** (wave 6). `open(O_RDWR)` on a file with an unsettled append fails with `EIO` although it holds the InodeLock | Opening a file read-write after an append with an unknown result gives EIO. |
| B-28 | Low | mount | **Fixed** (wave 6). An inode number is reused when a path changes kind, with a constant generation | Rare, but worse than first written: when a path changes from file to folder, every open handle on the old file gets `EIO`. |
| B-29 | Low | mount | **Fixed** (wave 1). Content cache: rename outside the index lock can leave an index entry with no file, and a failed open keeps it | Rare race in the local read cache: an entry can be lost or wrong. |
| B-30 | Low | mount | **Fixed** (wave 1). A second SIGINT/SIGTERM during shutdown is swallowed | Ctrl-C twice does not force the mount to stop; it looks frozen. |
| B-31 | Low | server | **Fixed** (wave 3). Conditional headers: ignored `If-None-Match` tags, `If-Match` dropped, no 304 for lists/`*`/weak tags | Standard HTTP caching does not fully work; clients get full responses where 304 is correct. |
| B-32 | Low | server | **Fixed** (wave 3). Bearer scheme is case-sensitive and 401s carry no `WWW-Authenticate` | `bearer xyz` is refused; clients cannot tell what kind of auth error happened. |
| B-33 | Low | server | **Fixed** (wave 3). `/metrics` is unauthenticated on the public listener | Anyone who reaches the server can read its metrics. Already documented in the README (l.259-261). |
| B-34 | Low | server | **Closed** (owner decision). Auto-create is the specified design (server spec, l.177-181); the caches are bounded by the tenant count in the database. Only open mode (`auth.mode = none`, documented as fully open) remains | Memory grows with the tenants the database already holds. |
| B-35 | Low | server | **Fixed** (wave 3). Issuer key loading: any EC PEM (and any EC JWK without `alg`) is labelled ES256. The key-file half was fixed in 0e55cae: the read error names the issuer and the file. | A key on the wrong curve loads, then every token fails with "invalid or expired token". |
| B-36 | Low | server | **Fixed** (wave 3). Every rejected token with a known `kid` is signature-checked twice | Extra CPU for every bad token: up to 4 verifications (the known-kid retry, plus the middleware and the extractor repeat). |
| B-37 | Low | server | **Fixed** (wave 4). `put_settings` changes are not audited | No record of who changed tenant settings. A log line needs no migration; an audit row needs a migration and a new `ChangeOp`. |
| B-38 | Low | server | **Fixed** (wave 4). `delete_file_locked` writes one audit row per incoming link (N+1) | One statement (round trip) per link inside the locked delete transaction. The audit rows themselves are required. |
| B-39 | Low | server | **Fixed** (wave 1). Readable-carrier membership is a linear scan, repeated for each row or link (now centralised in `Readable::allows`) | Reads get slower as a user's ACL entries grow. |
| B-40 | Low | server | **Fixed** (wave 4). An anchor created by `set_acl` has no `policy` creation row, but its removal gets one | The audit trail shows the removal of an anchor but not its creation. |
| B-41 | Low | server | **Fixed** (wave 4). Read-batch prefix walk has no time or row bound when rows are skipped | One request can scan many rows and be slow. |
| B-42 | Low | server | **Fixed** (wave 1). An idempotency key past retention but not yet pruned turns a new operation into a 412 | A client reusing an old key gets 412 instead of a new run. |
| B-43 | Low | server | **Fixed** (wave 4). Ingest swallows abort errors, and `finish` failures are never aborted | Partial uploads stay in S3: storage cost, no log line. |
| B-44 | Low | server | **Fixed** (wave 4). Uploads from writes that roll back stay in S3 for 24 h, including idempotent retries of large PUTs | Wasted storage for 24 h after every failed write. |
| B-45 | Low | testkit/server | **Fixed** (wave 2). `set_var` SAFETY comments state the wrong invariant (test code) | Documentation only. |
| B-46 | Low | workspace | **Fixed** (wave 2). Unpinned toolchain with `-D warnings` and no `rust-version` | A new Rust release can break CI with no code change. |
| B-47 | Low | workspace | **Fixed** (wave 2). Server image runs as root; build context copies everything but `target` | A break-in has more power; local files can leak into the image. |
| B-48 | Low | workspace | **Fixed** (wave 2). `aws-sdk-s3`/`aws-config` default features pull a second HTTP/TLS stack | Bigger binary, slower builds. |
| B-49 | Low | workspace | **Fixed** (wave 2). No `[workspace.dependencies]`; versions repeated per crate and already drifting | Versions drift (`uuid` 1.28 vs 1.29). |
| B-50 | Low | workspace | **Fixed** (wave 2). CI builds without `--locked` (four cargo commands) | CI can test other dependency versions than `Cargo.lock`. |
| B-51 | Low | mount | **Closed** (owner decision). `std::sync::Mutex` poisoning wedges the mount after one panic; theme 3 recorded "poison means a bug, fail loudly" in `core/tables.rs` | A panic does not kill the mount (tokio catches it, EIO), but every later op that touches the poisoned table fails with EIO. |

## H: fixes held back as risky

| ID | Severity | Area | Bug | Effect |
|---|---|---|---|---|
| H-1 | Medium | server | Blob grace is counted from the last claim, not from when the blob lost its last reference, so in-flight downloads and presigned URLs can lose their object | A download or presigned URL in flight can lose its object. No stored data is lost (both sweep statements re-check references). Held in PR #3. Proposed fix: `unreferenced_since` mark-then-sweep, needs a migration. |
| H-2 | Medium | mount | **Fixed** (wave 6). A link whose target is outside the mount root becomes an absolute symlink into the host filesystem | A link to a path outside the mount root shows as an absolute symlink into the host file system. Only mounts with `--root` are affected. Decided: fix in the mount wave; a link to a target outside the root must never resolve on the host. |

## X: other known bugs

| ID | Area | Bug | Effect / where |
|---|---|---|---|
| X-1 | proto | **Fixed** (wave 1). `FsPath::root().rebase(&root, &p("/z"))` returns the invalid path `/z/` (expected `/z`) | `FsPath::rebase` in `crates/mindmount-proto/src/path.rs`. Fixed by an early return in `FsPath::rebase` when `self == from`; test `path::tests::the_root_rebased_from_itself_is_the_target`. Evidence: P-T04 in `docs/specs/2026-11-07-mindmount-quality-review.md` |
| X-2 | server | **Fixed** (wave 4). Read-batch can build a shown path over 4096 bytes (`FsPath::rebase` is unchecked) | `crates/mindmount-server/src/store/batch/read.rs:493` (`shown`). The cursor rebase at `:427` is only an SQL bound and is harmless. A client then fails to parse the path. Same class as B-15. Fix: `try_rebase` and skip the row. Evidence: PR #3 section, row 5, of the quality review |
| X-3 | docs | **Fixed** (wave 1). README "Development tokens" (line 80) says a new tenant's root has no ACL entries; in fact the root grants `tenant:*` read and write | The playground README is right |
| X-4 | mount | **Fixed.** The mount panicked with "No CA certificates were loaded" on a box without `ca-certificates` | **Fixed** by plan task T11 and theme 3: `Client::new` returns a `Result`, and the CLI and mount fail with `cannot build the HTTP client` (`ClientError::Build`). Bundling roots is not done. Confirm in docker without `ca-certificates` |
| X-5 | mount | **Fixed** (wave 6). Creating a file in a read-only folder behaves oddly | Seen in the playground. Cause found by reading the code: as root the kernel skips the mode bits, a plain create is mount-local, and the 403 shows only at release. Not yet reproduced. Fix: refuse with `EACCES` in `create` and `mkdir` when the parent's record says `can_write == false` |
| X-6 | mount | **Passes** (large-file writes, issue #57). `ftruncate` ctime is stale for about 1 s | pjdfstest `ftruncate/00.t:15` passed in three full e2e runs and left the baseline. Cause never reproduced |
| X-7 | mount | **Fixed** (wave 6). A folder kept as mount-local switches to the server listing only after a parent listing | Documented limitation (spec l.398-401). Also `rmdir` of such a folder returns 0 although the server has entries |
| X-8 | mount | **Fixed** (wave 6). A create racing its folder's rename can land at the old path | Related to B-04; the same fix |

## Fix groups

Groups proposed by the re-verification. Fix each group in one change where it makes sense.

- **Request hardening:** B-09 first (the shared rejection-to-`AppError` mapping), then B-08, B-10, B-03. A body timeout on a `Json` route surfaces through the `Json` rejection, so without B-09 it answers in plain text.
- **Large subtree:** B-11, B-13, B-38 (bulk work in long locked transactions).
- **Long shown paths:** B-15, X-2, and the listing cursor check (one skip policy).
- **Background job cost:** B-14 (and `PRUNE_SNAPSHOTS_SQL`).
- **HTTP conformance:** B-31, B-32.
- **JWT:** B-35, B-36 (same file).
- **Uploads and blobs:** B-43, B-44 (H-1, same sweep code, is deferred).
- **Audit:** B-38, B-40, B-37.
- **Read-batch:** X-2, B-41 (same function).
- **Testkit:** B-20, B-45.
- **Workspace:** B-16, B-46, B-49, B-50, B-47, B-48 (B-47 shares the Dockerfile edit with B-46).
- **Client and CLI timeouts:** B-01, B-02.
- **Mount rename versus save:** B-04, X-8 (L; adds a lock-order rule to the spec).
- **Mount inode lifetime:** B-07, B-25, B-28 (B-28 alone is S and can go first).
- **Mount write-state open:** B-27, B-26 (both S, both in `write/open.rs`).
- **Mount large files:** B-05, B-06.
- **Mount local entries:** X-5, X-7 (both S, both need spec updates).
- **Standalone:** B-17, B-18, B-19, B-21, B-22, B-23, X-1, X-3, B-29, B-30, B-39, B-42, H-2.
- **Reproduce first:** X-6.

## Evidence

The original findings, unchanged except for the ID heading. "Where now" is the location on `main` at `0e55cae`, and the **Verified 0e55cae:** paragraph is the result of the re-verification on 2026-11-08. The X bugs have no first-pass evidence; their verified notes are at the end.

### B-01: `cat` (and any `read_response`/`read_at` caller) can hang forever on a stalled body

**Status:** fixed in wave 5 aa4baea: `read_response`/`read_at` return a `Download` whose every chunk must arrive within `stall_timeout`, and an error body is read under the same timeout; `it::client::a_streamed_read_that_stalls_after_the_headers_times_out`, `it::client::an_error_body_that_stalls_is_given_up_after_the_stall_timeout`.

**Where now:** `cat` can hang forever on a stalled body. `cli/src/commands/cat.rs` `stream_to_stdout` (`bytes_stream()` loop, ~:124-131) and `CatFile::read` (`response.bytes().await?`, ~:66). `client/src/transport.rs:227` `Deadline::Stall => None` (no total timeout), `:234` header deadline only. `client/src/endpoints/files.rs:150-168` `read_response`/`read_at`/`stream_from`. `transport.rs:348` `Client::checked` reads the error body with no timeout

**Verified 0e55cae:** OPEN, lines moved. Only the streaming callers and `checked` are exposed: `Client::read` (whole file) goes through `send` and is bounded. Fix: wrap the returned stream in a per-chunk `timeout(stall_timeout)` adapter, and read the error body in `checked` under `stall_timeout`. Size M. The user sees a timeout error instead of a hang.

_Source: first pass, `client-cli.md`, [MEDIUM]_

- where: crates/mindmount-client/src/endpoints/files.rs:143-163; crates/mindmount-cli/src/commands/cat.rs:57-69, 139-147
- rule: async-cancel-safety (no) / none — missing timeout
- evidence:
  ```rust
  // files.rs
  .attempts(builder, Call::stall(Retry::Yes), |response| async move { Ok(response) })
  ...
  Self::checked(response).await          // error body: response.bytes().await, no timeout
  // cat.rs
  while let Some(chunk) = stream.next().await { out.write_all(&chunk?)?; }
  let bytes = response.bytes().await?;   // --json path
  ```
- problem: `Deadline::Stall` sets no total timeout (`total_timeout` returns `None`) and only bounds the *headers* with `stall_timeout`. The body is handed to the caller "not retried", but neither `stream_to_stdout` nor `CatFile::read` applies a per-chunk stall timeout, and `Client::checked` reads an error body with no timeout either. A server/S3 proxy that sends headers and then stops leaves `mindmount cat` blocked indefinitely (`connect_timeout` does not apply after connect). `send()`/`read_body` already implements the right per-chunk timeout; this path bypasses it.
- fix: in `stream_from`, wrap the returned body so each chunk is under `tokio::time::timeout(stall_timeout, ..)` (e.g. return a stream adapter, or expose `stall_timeout` and apply it in `stream_to_stdout`/`CatFile::read`); in `Client::checked`, read the error body via `read_body(response, stall_timeout)`.
- confidence: high

### B-02: CLI `put` streams with unknown length: no deadline at all, and a known file size is thrown away

**Status:** fixed in wave 5 6fa595d: `put` of a non-empty local file sends `Content-Length` (length deadline; a `/proc` file, which reports 0, goes as unknown length); an upload of unknown length must be answered within `queued_timeout` after its body ends, which covers the server's upload-slot wait; `mindmount-cli it::files::put_of_a_local_file_sends_its_length`, `it::files::put_of_a_proc_file_stores_its_content`, `it::client::an_upload_of_unknown_length_times_out_when_no_answer_follows_its_end`, `it::client::an_upload_of_unknown_length_may_wait_for_an_upload_slot`. Follow-up: a known-length upload's deadline (`request_timeout` plus length at the minimum rate, shared with the mount) can still end before the server's 30 s slot wait.

**Where now:** CLI `put` streams with unknown length, no deadline. `cli/src/commands/files.rs:~118-127` `Body::wrap_stream(ReaderStream::new(file))`, `client.put(&remote, body, None)`. `client/src/endpoints/files.rs:84-110` `put`/`put_with`. `transport.rs:222-226` (`length.map(..)`, so `None` gives no timeout), `:232` header deadline is `None` for `Upload`

**Verified 0e55cae:** OPEN, location only. For a file: `file.metadata().await?.len()` and `put_with(.., &WriteOptions { content_length: Some(len), .. })`, which also sends `Content-Length` instead of chunked. For stdin: a header deadline would start at request send, so use a deadline on the response after the body ends, or document it. Size S (file), M (stdin).

_Source: first pass, `client-cli.md`, [MEDIUM]_

- where: crates/mindmount-cli/src/commands/files.rs:118-127; crates/mindmount-client/src/transport.rs:204-223
- rule: none (timeouts)
- evidence:
  ```rust
  let file = tokio::fs::File::open(&local).await...;
  Body::wrap_stream(ReaderStream::new(file))
  ...
  printer.print(&Written(client.put(&remote, body, None).await?))
  // transport.rs
  Deadline::Upload { length } => ... length.map(|length| ...)   // None => no timeout
  Deadline::Stall => Some(..), Deadline::Metadata | Deadline::Upload { .. } => None  // header deadline
  ```
- problem: `put` with a stream body and no `content_length` yields `Deadline::Upload { length: None }` → no total timeout and no header deadline. If the server stops reading (or never answers after the body), `mindmount put` hangs forever. For a regular local file the length is one `metadata()` call away, which would also send `Content-Length` instead of chunked encoding.
- fix: for a local file, `file.metadata().await?.len()` and call `put_with` with `WriteOptions { content_length: Some(len), .. }`. For stdin (truly unknown), apply at least a header/stall deadline in `Deadline::Upload { length: None }` (e.g. `stall_timeout` for the response headers after the body is sent).
- confidence: high

### B-03: Request types accept unknown fields: a misspelled `if_version` silently drops the concurrency guard

**Status:** fixed in wave 3 62f3061: `deny_unknown_fields` on the 14 request bodies (`AclEntry` and responses stay lenient); `api::tests::request_bodies_reject_unknown_fields`, `it::errors::unknown_fields_in_request_bodies_are_rejected`, `openapi::request_body_schemas_forbid_unknown_fields`.

**Where now:** Request types accept unknown fields. `proto/src/api.rs`: `deny_unknown_fields` only at `:18` (`TenantSettings`). Missing on `SetMetadataRequest` :99, `EditRequest` :108, `MoveRequest` :120, `DeleteFolderRequest` :142, `WriteBatchItem` :156, `WriteBatchRequest` :168, `ReadBatchRequest` :182, `PutAnchorRequest` :27, `CreateLinkRequest` :35, `SetAclRequest` :67, `LookupRequest` :278, `GlobRequest` :308, `GrepRequest` :398, `RestoreRequest` :520

**Verified 0e55cae:** OPEN, the list of types is longer than the original six. Fix as written (request bodies only). Check `ReadBatchRequest` and `WriteBatchItem` for `flatten` or untagged use, which breaks `deny_unknown_fields`. A newer client against an older server now gets 400 instead of a silent ignore (low risk, no users). Each type needs a server test. Size S plus M for tests.

_Source: first pass, `client-cli.md`, [MEDIUM]_

- where: crates/mindmount-proto/src/api.rs:107-123 (`SetMetadataRequest`, `EditRequest`), 126-135 (`MoveRequest`), 161-169 (`WriteBatchItem`), 592-597 (`RestoreRequest`), 186-201 (`ReadBatchRequest`)
- rule: serde-deny-unknown-fields
- evidence:
  ```rust
  #[derive(Debug, Clone, Serialize, Deserialize)]
  pub struct EditRequest {
      pub path: FsPath, pub old: String, pub new: String,
      #[serde(default)] pub replace_all: bool,
      pub if_version: Option<i64>,
  }
  ```
- problem: these are the server's JSON inputs, written by hand by agents/integrators. `{"path":"/a","old":"x","new":"y","ifVersion":3}` (or `if_verison`) deserializes with `if_version: None`, so an edit/restore/metadata write meant to be conditional becomes unconditional and can overwrite a concurrent change (lost update). Likewise `"overwite": true` on a move is ignored, `"replaceAll"` silently replaces once. `TenantSettings` already uses `deny_unknown_fields` for exactly this reason (its doc comment says so); the request bodies with optional safety fields have the same exposure.
- fix: add `#[serde(deny_unknown_fields)]` to the request bodies (not the responses, to keep client forward-compat). The server then returns `invalid_request` naming the field. Keep responses lenient.
- confidence: high (behaviour); medium on how often callers misspell

### B-04: Folder rename races with a save of a file below it that was opened after the lock set was computed

**Status:** fixed in wave 6 (4962779): a rename gate (in-flight rename roots, `core/rename_gate.rs`) makes saves and creates below a path being renamed wait for it; `it::namespace::a_save_opened_during_a_folder_rename_lands_at_the_new_path`, `it::namespace::an_exclusive_create_during_a_folder_rename_lands_at_the_new_path`, deadlock guard `it::namespace::concurrent_renames_and_saves_never_deadlock`.

**Where now:** Folder rename races with a save of a file opened after the lock set. `mount/src/core/namespace.rs:179-184` (lock set `source_ino + target_ino + writers_below(&from)`, computed before `lock_inodes`), `:286-300` `writers_below`, `:198-210` move then `apply_own_change`. Save side `core/write/upload.rs:93-102` (`commit` reads `Binding::Live { path }`, takes only its own InodeLock). Create side `core/write/open.rs:27-65,109-118`

**Verified 0e55cae:** OPEN, behaviour unchanged. Both failures (`IfAbsent` re-creates `from/x`; `IfMatch` gets 412 and `ESTALE`) are still reachable. The fix needs a lock-order rule: the namespace lock must come before the InodeLock at every `commit` caller, or `commit` under a held InodeLock deadlocks with a rename that holds the write side. A mount-wide RwLock also makes every save wait behind one `mv` (writers are preferred). Narrower option: a set of in-flight rename roots, registered before `writers_below`; callers wait only while their path is below a root. Size L. Fix together with X-8.

_Source: first pass, `mount-core.md`, [MEDIUM]_

- where: crates/mindmount-mount/src/core/namespace.rs:181-186, 227-236 (and `writers_below` 284-297)
- rule: none (lock-ordering / check-then-act)
- evidence:
  ```rust
  let locked: Vec<Ino> = source_ino
      .into_iter()
      .chain(target_ino)
      .chain(self.writers_below(&from))
      .collect();
  let inodes = self.lock_inodes(&locked).await;
  ...
  self.move_on_server(&from, &to, overwrite, target_if_match).await?;
  ...
  self.apply_own_change(&from, change);
  ```
- problem: `writers_below` is a snapshot of files that have a write state *before* the locks
  are taken. A file below `from` that gets a write state afterwards (a `create`, or an
  `open(O_WRONLY)` on an existing file) is not locked. The Linux VFS does not serialize this
  either: renaming a directory does not lock the source directory's inode, so `create` inside it
  runs concurrently. Its `flush` -> `commit` takes only its own InodeLock, reads
  `Binding::Live { path }`, which is still `from/x` until `apply_own_change` runs, and uploads
  there while the server move is in flight. Two failures follow:
  1. A new file (`IfAbsent` PUT) that lands after the server move re-creates `from/` on the
     server with `from/x` in it. Then `apply_own_change(Moved)` renames the inode to `to/x`.
     The program sees `to/x`, the server has `from/x`, and the next `getattr` of `to/x` is
     `ENOENT`. The file has moved somewhere the program does not expect, and the moved folder
     has come back.
  2. An existing file's `IfMatch` PUT to `from/x` after the move fails with 412, so the state
     is marked lost and the program's whole buffer is discarded (`ESTALE`).
  For example: `mv build build.old` while a compiler is still writing `build/foo.o`.
- fix: after `lock_inodes`, block new saves below `from` until `apply_own_change` has run. The
  smallest change is a mount-wide `tokio::sync::RwLock<()>` ("namespace epoch"): `commit` takes
  the read side, and a folder rename takes the write side around move + `apply_own_change`.
  Alternatively, re-check in `commit` that `path` is not below a folder whose rename is in flight
  (a set of in-flight rename roots) and wait.
- confidence: medium (the interleaving is real; the window is one move round trip)

### B-05: A small file that grew between `stat` and `GET` is read whole into memory, up to 5 GiB

**Status:** fixed in wave 6 (42c8e9d): the whole `GET` sends `If-Match` with the record's ETag and a `412` drops the record and the kernel's size and re-runs the size decision once; `it::read_small::a_file_that_grew_after_its_record_opens_by_ranges`.

**Where now:** A small file that grew between stat and GET is read whole into memory. `mount/src/core/read.rs:47-80` `open` (size decision `:75-78`), `:136-145` `open_whole`, `:149-190` `fetch_whole`, `:205-233` `store_whole`. `client/src/endpoints/files.rs:177-204` `get_if_changed` (no body cap)

**Verified 0e55cae:** OPEN. The window is not limited by `metadata_freshness`: even a fresh `stat` leaves the stat-to-GET round trip open, so the comment at `read.rs:133-135` is too strong. Preferred fix: send `If-Match: <recorded ETag>` on the whole GET (the server checks `If-Match` on a plain GET, `server/src/api/files.rs:402`); map 412 to: invalidate the record, re-stat, re-run `open`. Alternative: a byte cap in `get_if_changed`. Size S-M.

_Source: first pass, `mount-core.md`, [MEDIUM]_

- where: crates/mindmount-mount/src/core/read.rs:72-76, 157-209, 225-252; client crates/mindmount-client/src/endpoints/files.rs:185-200
- rule: mem-unbounded / sec-unbounded-input (memory DoS)
- evidence:
  ```rust
  let size = file_size(&meta);
  if size > self.inner.config.whole_file_max_bytes {
      return self.open_ranged(ino, &meta, size);
  }
  self.open_whole(ino, &path, &meta).await
  ```
  ```rust
  // Buffered: a body cut off mid-way is retried.
  let answer = self.send(builder, Call::stall(Retry::Yes)).await?;
  ```
- problem: the small-vs-large decision uses a record that can be up to `metadata_freshness`
  old (1 s by default), and the record comes from a lookup that happened earlier. The comment at
  read.rs:155-156 says a file that grew "never reaches this whole-body GET", but that only holds
  within freshness. If another writer replaces an 8 KiB file with a 2 GiB one inside that
  window, the unconditional (or `If-None-Match`) `GET` buffers the entire new body in memory,
  then `store_whole` writes all of it to the content cache synchronously. `MAX_FILE_BYTES` is
  5 GiB, so one `open` can cost gigabytes of RSS.
- fix: give `get_if_changed` a byte cap (`whole_file_max_bytes`) and fail fast on a larger
  `Content-Length`. Map that answer to "re-stat and open ranged": invalidate the record and fall
  back to `open_ranged` with a fresh `stat`. Or send `If-Match` with the recorded ETag on the
  first GET, so a changed version answers 412 and the open re-stats.
- confidence: high (code path); the trigger needs a concurrent writer

### B-06: Multi-GiB file I/O and hashing run synchronously on Tokio worker threads

**Status:** fixed in wave 6 (d3d6a59): the upload body (read and hash), the append-to-whole copy and the content-cache copies run in `spawn_blocking`; the saved-file cache copy is detached so a save publishes its new record without an await; `buffer::tests::building_an_upload_body_yields_to_other_tasks`.

**Where now:** Multi-GiB hashing/copying runs synchronously on Tokio workers. `mount/src/buffer.rs:141-164` `upload_body`/`sha256`, `:117-123` `append_from`, `:127-136` `drop_front`, `:83-97` `copy_from`. Callers `core/write/upload.rs:192-195,271-289`, `core/write/mod.rs:213-238`, `core/write/open.rs:231-235`, `core/read.rs:228-230`. The only `spawn_blocking` is `read.rs:414`

**Verified 0e55cae:** OPEN. Fix as written: `spawn_blocking` with a `try_clone()`d `File`; awaiting the handle under the WriteState mutex and the InodeLock is allowed. Correction: `drop_front` is bounded (appends above 64 MiB switch to whole). The real offenders are the >64 MiB `sha256`, `append_from` in `switch_to_whole`, and the content-cache copies. Size M. The honest test is a bench or e2e check that `stat` stays fast during a 2 GiB save.

_Source: first pass, `mount-core.md`, [MEDIUM]_

- where: crates/mindmount-mount/src/core/write.rs:683-686 (`upload_body`), 556-566 (`switch_to_whole` -> `append_from`), 374-399 (`load_into` -> `copy_from`/`write_at`), 750-770 (`cache_saved` -> `insert_from`); read.rs:248-251 (`store_whole` -> `content.insert`); prefetcher.rs:287-302 (`cache_inline_content`)
- rule: async-no-blocking (async-spawn-blocking)
- evidence:
  ```rust
  let (body, sha) = state
      .buffer()
      .upload_body()   // > 64 MiB: sha256 over the whole temp file, synchronously
  ```
  ```rust
  whole
      .append_from(state.buffer())   // copies the whole append buffer, 1 MiB at a time, sync
  ```
- problem: FUSE ops run as tasks on the mount's Tokio runtime (`adapter.rs:57`). An upload
  above 64 MiB first hashes the whole buffer (up to 5 GiB) with blocking `pread`s. That takes
  seconds of one worker thread, and every other FUSE op queued on that worker stalls
  (`getattr`, `/.mindmount/status`, other files' reads). The same applies to `switch_to_whole`,
  which copies a large append buffer, and to `cache_saved`, which copies up to
  `whole_file_max_bytes`. The code already knows about this cost: chunk caching was moved to
  `spawn_blocking` on purpose (read.rs:441-450), but the larger copies were not.
- fix: wrap the large synchronous steps in `tokio::task::spawn_blocking`, at least the >64 MiB
  hash in `upload_body`, `append_from`/`copy_from` in `switch_to_whole`/`load_into`, and
  `insert_from` in `cache_saved`. The buffer `File` can be `try_clone`d into the closure.
- confidence: high

_Source: first pass, `mount-rest.md`, [MEDIUM]_

- where: crates/mindmount-mount/src/buffer.rs:140-163 (`upload_body`, `sha256`), also `copy_from` :82, `append_from` :116, `drop_front` :126; called from core/write.rs:382, :564, :685, :721
- rule: async-spawn-blocking
- evidence:
  ```rust
  if self.len <= IN_MEMORY_UPLOAD_MAX_BYTES {
      let bytes = self.read_all()?;               // up to 64 MiB pread on the worker
      let sha = hex::encode(Sha256::digest(&bytes));
  ...
  let sha = self.sha256()?;                       // reads + hashes the whole file (up to 5 GiB)
  ```
  `send_whole` calls `state.buffer().upload_body()` directly inside the async `commit`.
- problem: the adapter answers every kernel request from a tokio task (adapter.rs:57), so tokio workers are the mount's only request threads. A save of a 2 GiB file hashes 2 GiB synchronously (several seconds) on one worker. `switch_to_whole` (`append_from`) and `rebase_append` (`drop_front`) copy the same amounts. A container with 2 CPUs runs 2 workers, so two concurrent large saves (or one save plus an append rewrite) freeze every `stat`, `read` and `ls` on the mount until they finish.
- fix: run the buffer work in `tokio::task::spawn_blocking`. The buffer is already behind the state lock, so move it in and out, or share the `File` through `Arc`. `read.rs:446` already does this for chunk inserts. At minimum, wrap the >64 MiB `sha256()` call and the `append_from`/`drop_front`/`copy_from` loops.
- confidence: high

### B-07: Per-path tables only grow: `forget` is ignored, so the inode, metadata and orphan state is never freed

**Status:** partly fixed in wave 6 (0899f4c, refactor 50041ab): `MetaCache` drops records older than `ANSWER_WINDOW.max(freshness)`; `forget` is not honoured (flagged in the wave 6 plan: the kernel's lookup counting cannot be tested here), so inodes still live for the mount's lifetime; `meta::tests::records_older_than_the_retention_are_pruned`.

**Where now:** Per-path tables only grow; `forget` ignored. `mount/src/inodes.rs:30-31` ("`forget` is ignored"), `:63-88` `ino_for`, `:268-275` `detach`. `meta.rs:17-21` `MetaCache::records`. No `forget` in `adapter.rs`. Theme 3 wrapped the table in `core/tables.rs` `Inodes` (no change in behaviour)

**Verified 0e55cae:** OPEN, still a documented policy. Fix: a lookup count per inode (lookup, create, mkdir, readdirplus); drop an inode at 0 when it has no handle, write state, InodeLock entry or local/pending state; keep ROOT and virtual inodes; drop its `FileTable` entry in the same step (B-25); prune `MetaCache` by age. `forget` must not take the FileTable mutex while holding `Inodes`. Size L. Add an e2e with `drop_caches`. Fix together with B-25 and B-28.

_Source: first pass, `mount-rest.md`, [MEDIUM]_

- where: crates/mindmount-mount/src/inodes.rs:30-31, :67-88, :268-275; meta.rs:18, :52; adapter.rs (no `forget`/`batch_forget`)
- rule: mem-bounded-collections (and perf: O(n) scans)
- evidence:
  ```rust
  /// Inode numbers ↔ server paths. Inodes live for the mount's lifetime (`forget` is ignored)
  ...
  pub fn detach(&mut self, path: &FsPath) -> Option<Ino> {
      let ino = self.by_path.remove(path)?;   // by_ino entry kept forever as an orphan
  ```
  `MetaCache::records` is likewise only overwritten, never pruned by age.
- problem: memory grows with every path the mount has ever seen. That includes `find` over a large tree, agents that create and delete temp files (each unlink leaves an orphan `Inode` with its `FsPath` and `last_attr` in `by_ino`), and remote churn. It also grows the cost of every rename: `InodeTable::rename`/`detach_replaced` scan all of `by_path`, and `MetaCache::own_change(Subtree)` scans all records, so after a few million paths each `mv` costs a full table scan under the `inodes` std mutex. This is already in the backlog ("Mount in-memory tables only grow (M14)"). It is listed here because it is the main unbounded-memory path in this layer.
- fix: implement `forget`/`batch_forget` with a per-inode lookup count. Drop an inode with count 0 that has no open handles and is not local/pending, and keep `ROOT_INO` and the virtual inodes. Prune `MetaCache` records older than the freshness window opportunistically, the way `OwnChangeLog::prune` does.
- confidence: high (the growth); the backlog already tracks it

### B-08: No request or body-idle timeout: slow uploaders can hold every large-upload slot

**Status:** fixed in wave 3 d7ba259: `RequestBodyTimeoutLayer` (idle, reset per frame; `limits.body_idle_timeout_secs`, 60) and a bounded slot wait (`limits.upload_slot_wait_secs`, 30, then 503); `it::ingest::a_full_upload_queue_answers_unavailable_after_the_slot_wait`, `it::files_write::a_stalled_upload_body_is_cut_after_the_idle_timeout`. Not fixed: a client that trickles a byte before each idle timeout can still hold a slot (bounded by the slot count).

**Where now:** No request/body-idle timeout; slow uploaders hold upload slots. `server/src/ingest.rs:134-137` `upload_slots.acquire().await` (no wait bound), the body is read in `pump` after it. `app.rs:206-226` `router()` has only `TraceLayer` and `request_id`. `api/files.rs:202` (PUT body), `:675` (append)

**Verified 0e55cae:** OPEN. Fix: `tower-http` (0.7.1, already a dependency) has `RequestBodyTimeoutLayer`, which resets on every frame, so it is the per-chunk idle timeout and does not cut long uploads that keep sending. Add the `timeout` feature and the layer on the router. The error already maps through `ingest::interrupted` to 400. Also wrap `acquire()` in `tokio::time::timeout`, answering `unavailable` with Retry-After. Default about 60 s and configurable (`some_slow_cmd | mindmount put` can pause). No new status codes. Do B-09 first.

_Source: first pass, `server-api.md`, [MEDIUM]_

- where: crates/mindmount-server/src/app.rs:196-221 (router/serve); slot taken in ingest.rs:118
- rule: async-* (unbounded waits) / none
- evidence:
  ```rust
  Router::new()
      .merge(operations)
      .merge(api)
      .layer(TraceLayer::new_for_http().make_span_with(request_span))
      .layer(middleware::from_fn(request_id))
  ```
  ```rust
  let _permit = upload_slots.acquire().await ...   // held while `pump` reads the body
  ```
- problem: once a body passes the inline threshold, ingest holds one of
  `large_upload_concurrency` (default 32) permits while it reads the client body, and nothing
  bounds how long a read can take. A client with `fs:write` that opens 32 PUTs and trickles a
  byte every few seconds blocks every other tenant's large upload forever; those wait on
  `acquire()` with no timeout. A crashed or stalled client does the same by accident. The
  open S3 multipart uploads stay open as well.
- fix: put an idle timeout on the body stream before ingest (wrap `into_data_stream()` with a
  per-chunk `tokio::time::timeout`, mapped to a 408/400). Optionally use a bounded
  `acquire` wait that returns `unavailable`. A global `tower_http::timeout` layer would also
  cut legitimate multi-GB uploads, so the per-chunk idle timeout fits better.
- confidence: medium (axum::serve/hyper apply no body read timeout by default)

### B-09: Extractor rejections bypass `ApiError`: wrong status, plain text, no request id

**Status:** fixed in wave 3 15ade06: `ApiJson`/`ApiQuery` map every extractor rejection to `invalid_request` or `too_large`; every operation with a body or query documents 400; `it::errors::rejected_bodies_and_queries_are_json_errors`, `openapi::every_operation_with_a_body_or_query_documents_400`.

**Where now:** Extractor rejections bypass `ApiError`. Plain `Json(..)` at `server/src/api/batch.rs:27,47,61`, `tree_ops.rs:49,78,94,111`, `search.rs:26,41`, `admin.rs:74,107,148`, `history.rs:72`. Plain `Query(..)` at `browse.rs:26,42`, `search.rs:55`, `admin.rs:89,130,165,182`, `history.rs:30,54`, `files.rs:529,554,693`. Only `admin.rs:54-59` (`put_settings`) maps the rejection

**Verified 0e55cae:** OPEN. Correction: `x-request-id` is still set on every response by the `request_id` middleware (`app.rs:99-124`); only the body's `request_id` is missing. Fix: `api/extract.rs` with `ApiJson<T>` and `ApiQuery<T>` (`#[derive(FromRequest)] #[from_request(via(axum::Json), rejection(AppError))]`); `PAYLOAD_TOO_LARGE` gives `too_large`, the rest `invalid_request`. Status codes change from 422/415 to 400 (as OpenAPI already says); check tests that assert 422. Size S, about 25 call sites.

_Source: first pass, `server-api.md`, [MEDIUM]_

- where: every `Json(..)`/`Query(..)` handler, e.g. api/batch.rs:29, api/tree_ops.rs:52,
  api/files.rs:527, api/browse.rs:25; the one exception is admin.rs:46-50
- rule: err-* (consistent error type) / api design
- evidence:
  ```rust
  Json(body): Json<WriteBatchRequest>,          // batch.rs:29
  Query(query): Query<ReadQuery>,               // files.rs:527
  ```
  vs. the one place that maps it:
  ```rust
  let Json(settings) = body.map_err(|rejection| {
      AppError::invalid_request(format!("invalid settings: {}", rejection.body_text()))
  })?;
  ```
- problem: axum's built-in rejections answer in `text/plain` with their own statuses. A write
  batch over `write_batch_max_bytes` gets `413 "length limit exceeded"` with no `code:
  too_large` and no `request_id`. A malformed body gets 422 (or 415 without a content type), but
  the OpenAPI declares 400. `?at_change=abc` gets a plain-text 400. The client
  (mindmount-client/src/error.rs) then has `error: None`, so the mount and CLI cannot tell
  "too large" from other failures, and support loses the request id.
- fix: add one `ApiJson<T>`/`ApiQuery<T>` wrapper (or `#[derive(FromRequest)] #[from_request(via(Json), rejection(AppError))]`)
  with `impl From<JsonRejection> for AppError` that maps `PayloadTooLarge`→`too_large`,
  everything else→`invalid_request`. Use it in all handlers and drop the special case in
  `put_settings`.
- confidence: high

### B-10: `write-batch` buffers up to 50 MB of JSON per request with no concurrency cap

**Status:** fixed in wave 3 8220a17: a semaphore middleware on `write-batch` and `edit` (`limits.buffered_body_concurrency`, 8) with a bounded wait (`limits.buffered_body_wait_secs`, 10 s, then 503); `it::batch::buffered_body_requests_wait_for_a_slot_then_are_unavailable`. Client retry of this 503: wave 5 49f9d25.

**Where now:** write-batch buffers up to 50 MB with no concurrency cap. `server/src/api/mod.rs:89-93` `DefaultBodyLimit::max(limits.batch.write_batch_max_bytes)`, `:82-85` edit limit. `config.rs:309` `write_batch_max_bytes: 50_000_000`

**Verified 0e55cae:** OPEN. A semaphore inside the handler does not help: `Json<T>` buffers the body before the handler runs, so the cap must be a layer on those routes. `tower` is not a direct dependency, and `ConcurrencyLimitLayer` queues without limit (waits forever, as in B-08). The fix uses a `from_fn_with_state` middleware on an `Arc<Semaphore>` in `AppState` (config `limits.batch.buffered_body_concurrency`, default 8) with a bounded wait (not `try_acquire_owned`), answering 503 `unavailable` with Retry-After.

_Source: first pass, `server-api.md`, [MEDIUM]_

- where: crates/mindmount-server/src/api/mod.rs:89-93; default in config.rs:282 (`write_batch_max_bytes: 50_000_000`)
- rule: mem-* / unbounded input
- evidence:
  ```rust
  post(batch::write_batch_handler)
      .layer(DefaultBodyLimit::max(limits.batch.write_batch_max_bytes)),
  ```
- problem: `Json<WriteBatchRequest>` buffers the whole body, then deserializes it into owned
  `String`s, so peak memory is about 2x the body. Unlike streamed uploads (`upload_slots`), nothing
  limits how many run at once. 100 concurrent max-size batches from any `fs:write` callers
  (any tenant) use about 10 GB and can OOM the pod. Edit (`2 * edit_blob_max_bytes`) is smaller but
  also has no cap.
- fix: give the buffered-body routes (write-batch, edit) a semaphore like `upload_slots` (a
  `tower::limit::ConcurrencyLimitLayer` on those routes is enough), or lower the default.
- confidence: medium (impact depends on deployment memory)

### B-11: Folder delete loads and audits an unbounded subtree in one transaction

**Status:** fixed in wave 4 (38bfabf): `subtree` reads at most `max_subtree_nodes + 1` rows and delete and move answer `too_large` past the cap (default 100000; the mount keeps `EFBIG`); `it::folders::a_subtree_over_the_cap_is_too_large_to_delete_or_move`.

**Where now:** Folder delete loads and audits an unbounded subtree in one tx. `server/src/store/folders.rs:144-150` (`subtree`, `check_subtree_writable`, `links_into_from_outside`, `delete_subtree`, `record_folder_delete`). `store/subtree.rs:41-60` (`fetch_all`, no LIMIT). Move has the same pattern at `store/moves.rs:377`

**Verified 0e55cae:** OPEN, lines moved. Fix: `limits.tree.max_subtree_nodes` (for example 100k), `LIMIT cap+1` in `subtree`, and `too_large` when it is exceeded, for both delete and move. Chunking saves memory but not lock time. This adds a 413 to `POST /v1/folders/delete` and `/v1/move` (OpenAPI). The mount maps `TooLarge` to `EFBIG`, an odd errno for `rename`; decide per operation. Size M.

_Source: first pass, `server-store-a.md`, [MEDIUM]_

- where: crates/mindmount-server/src/store/folders.rs:158-164 (with store/subtree.rs:23-38)
- rule: perf-bounded-collections / none
- evidence:
  ```rust
  let rows = subtree(tx, tenant, &resolved.physical).await?;   // fetch_all, no LIMIT
  access.check_subtree_writable(tx, &rows).await?;
  let outside_links = links_into_from_outside(tx, tenant, &resolved.physical, &rows).await?;
  delete_subtree(tx, tenant, &resolved.physical).await?;
  record_folder_delete(tx, tenant, request, &rows, &outside_links).await?;  // one INSERT with N-element arrays
  ```
- problem: `DELETE /v1/folders` on a folder with, say, 2M nodes reads every row (path, sha, size) into memory. It then builds eight 2M-element arrays plus a `Vec<FsPath>` copy of every path and inserts 2M `changes` rows in one statement. The whole time it holds an exclusive advisory lock on the folder and row locks on every node. A tenant with `fs:write` can drive server memory to hundreds of MB, and the long transaction blocks every writer under the folder. No limit like `max_subtree_nodes` applies (moves.rs:373 has the same pattern).
- fix: add a configured cap (count the rows with `LIMIT cap+1` first and return `too_large` when it is exceeded), or delete and audit in fixed-size chunks inside the transaction. Use the same cap for moves.
- confidence: high

### B-12: `list_versions` returns every snapshot of a node with no limit or pagination

**Status:** fixed in wave 4 (4fb08bd): `limit` and `cursor` with a keyset on `change_id`, `next_cursor` from the last row scanned; client `versions(path, limit)`, CLI `-n`; `it::history::versions_are_paged`, `it::history::a_versions_page_of_hidden_snapshots_still_moves_on`, `it::history::a_first_versions_page_skips_past_hidden_newest_snapshots`; after the final review every `node_id` page scans past hidden snapshots, so a node whose snapshots are all hidden answers like an unknown node id with or without a cursor (`it::history::a_hidden_node_with_a_cursor_answers_like_an_unknown_node`); CLI `files::versions_with_more_print_a_notice`.

**Where now:** `list_versions` has no limit or pagination. `server/src/store/history.rs:294-302` (`VERSIONS_SQL`, no LIMIT), `:406-410` `fetch_all`. Proto `VersionsQuery` (`wire.rs:94-97`), `VersionsResponse` (`api.rs:509-513`). The index `snapshots_node` (`migrations/0001_init.sql:131`) fits the keyset

**Verified 0e55cae:** OPEN. Fix as written, plus one detail: rows are filtered after the query (`recorded_path_allowed`), so `next_cursor` must be the last raw row's change id, not the last returned one; a page can be short but still have more. Additive wire change (client, CLI, OpenAPI). Size S.

_Source: first pass, `server-store-a.md`, [MEDIUM]_

- where: crates/mindmount-server/src/store/history.rs:279-287, 390-395
- rule: perf-bounded-collections / none
- evidence:
  ```rust
  WHERE s.tenant_id = $1 AND s.node_id = $2
    AND ($3::uuid[] IS NULL OR ...)
  ORDER BY s.change_id DESC";
  ...
  let rows: Vec<VersionRow> = sqlx::query_as(VERSIONS_SQL) ... .fetch_all(&mut *tx)
  ```
- problem: retention is by age only (`snapshot_retention_days: 90`), not by count. A file under a snapshot policy that an agent or the mount rewrites every second collects about 7.8M snapshots in 90 days. Each `GET /v1/versions` then loads all of them, with their actor strings and hashes, and returns them in one JSON body. `list_changes` has `limit`/`cursor` and a time budget; this endpoint has neither.
- fix: add `limit` (clamped like `MAX_CHANGES_LIMIT`) and a `before change_id` cursor: `AND ($4::bigint IS NULL OR s.change_id < $4) ... LIMIT $5`.
- confidence: high

### B-13: Batch write inserts snapshots one statement per item while holding the batch's locks

**Status:** fixed in wave 1 (96e9469): `record_snapshots` inserts all of a batch's snapshots in one `unnest` statement; test `a_batch_stores_the_same_snapshots_as_puts`.

**Where now:** Batch write inserts snapshots one statement per item under the batch's locks. `server/src/store/batch/write.rs:507-529` (loop with `record_snapshot`, `store/audit.rs:279-301`). `record_changes` (`audit.rs:222-267`) is already `unnest`-based

**Verified 0e55cae:** OPEN. Fix as written: `record_snapshots(conn, tenant, &[SnapshotRecord])` with `unnest`, called once. No wire change. It matters only with snapshots on. Size S.

_Source: first pass, `server-store-a.md`, [MEDIUM]_

- where: crates/mindmount-server/src/store/batch/write.rs:492-511
- rule: perf-n-plus-one / none
- evidence:
  ```rust
  for (p, id) in prepared.iter().zip(node_ids) {
      if !p.resolved.snapshots { continue; }
      record_snapshot(conn, tenant, &SnapshotRecord { ... }).await.map_err(at(p.index))?;
  }
  ```
- problem: everything else in the batch is set-based (one UPDATE, one INSERT, one `record_changes`). Under a snapshot policy, a 1,000-item batch (`write_batch_max_items` default) makes 1,000 sequential round trips while it holds exclusive advisory locks on 1,000 paths and `FOR UPDATE` row locks. That stretches lock hold time by about 1,000 times the RTT.
- fix: add `record_snapshots(conn, tenant, &[SnapshotRecord])` built on `unnest(...)`, like `record_changes`, and call it once with the filtered items. The per-item error index is lost, but a snapshot insert failure is a system failure anyway.
- confidence: high

### B-14: The orphan-object sweep lists every tenant's entire blob prefix on every pass and holds all keys in memory

**Status:** fixed in wave 4 (b5656c1): the listing is a stream checked `ORPHAN_CHECK_CHUNK` keys at a time, and the sweep runs at most every `jobs.orphan_sweep_interval_secs` (6 h); `PRUNE_SNAPSHOTS_SQL` is left as noted in the README; `it::jobs::an_orphan_listing_that_fails_midway_still_sweeps_what_arrived`, `jobs::tests::the_orphan_sweep_runs_once_per_interval`.

**Where now:** Orphan sweep lists every tenant's whole prefix each pass. `server/src/blobs/s3.rs:128-145` (`list_older_than`, `try_collect`). `jobs.rs:154-191` `sweep_orphan_objects`, `:251` called from `run_for_tenant` every tick (default 300 s). Tenants run sequentially (`jobs.rs:232-243`)

**Verified 0e55cae:** OPEN. The `BlobStore` trait returns a `Vec`, so the fix changes the trait (a stream or a page callback) and the test fakes. Then chunk with `try_chunks(ORPHAN_CHECK_CHUNK)`. Add `jobs.orphan_sweep_interval_secs` (for example 6 h) and track the last sweep per pass. `PRUNE_SNAPSHOTS_SQL` (`jobs.rs:49-54`) ranks every snapshot each tick; fix it in the same PR or leave it noted (README l.255-257). Size M.

_Source: first pass, `server-store-b.md`, [MEDIUM]_

- where: crates/mindmount-server/src/blobs/s3.rs:128-145, crates/mindmount-server/src/jobs.rs:146-157, 240
- rule: perf-* / unbounded collection (mem-*)
- evidence:
  ```rust
  let objects: Vec<ObjectMeta> = self.store.list(Some(&Path::from(prefix))).try_collect().await...;
  ```
  and `run_for_tenant` calls `sweep_orphan_objects` on every pass (`interval_secs` default 300).
- problem: The sweep's grace is 24 h, but it runs every 5 minutes. Each run issues one S3 LIST per 1000 objects for every tenant and collects the full listing (plus a `Vec<BlobKey>`) before checking anything. A tenant with 10 M blobs costs about 10k LIST calls every 5 minutes (about 2.9 M/day, a real S3 bill) and roughly 1 GB of RAM per pass, held by the job leader. One tenant this large also delays the other tenants' jobs, because they run sequentially.
- fix: Stream the listing and check it in `ORPHAN_CHECK_CHUNK` batches as pages arrive (`list` already returns a stream; filter by `last_modified` and chunk it without `try_collect`). Run the orphan sweep on its own, much longer interval (for example once per `orphan_grace_secs / N`, or daily) instead of on every job tick. `PRUNE_SNAPSHOTS_SQL` has a smaller version of the same problem: it ranks every snapshot of the tenant on every pass (jobs.rs:43-48) in a single unbatched DELETE.
- confidence: high

### B-15: `list` of a folder reached through a link fails entirely when one child's shown path is too long

**Status:** fixed in wave 4 (e5348e8): a child whose shown path is too long is skipped and the cursor is checked as a name; `it::browse::a_folder_through_a_long_link_lists_without_its_too_long_children`, `it::browse::a_cursor_under_a_long_path_is_accepted`.

**Where now:** `list` through a link fails when one child's shown path is too long. `server/src/store/listing.rs:338` `let shown = path.join(&child.name).map_err(AppError::invalid_path)?;`. Cursor check at `:289-292`

**Verified 0e55cae:** OPEN, with a second bug at the same site. Fix as written (`let Ok(shown) = ... else { continue };`, as `tree` does at `store/tree.rs:77`). Second bug: `listing.rs:289-292` validates the cursor with `path.join(cursor)`, so under a long virtual path a valid cursor fails ("cursor must be a single name") and page 2 is refused even after the first fix. Validate the name on its own. Medium is a little high (it needs a near-4096-byte path through a link), but the failure is total for that folder. Size S. Fix together with X-2.

_Source: first pass, `server-store-b.md`, [MEDIUM]_

- where: crates/mindmount-server/src/store/listing.rs:338
- rule: err-* (one bad item fails the whole request)
- evidence:
  ```rust
  let shown = path.join(&child.name).map_err(AppError::invalid_path)?;
  ```
- problem: The requested (virtual) path can be long while the physical folder it resolves to is short. Example: a 4000-byte path that crosses a link to `/x`. Then `/x`'s children, with names up to 255 bytes, produce shown paths over 4096. The `?` turns one such child into a 400 `invalid_path` for the whole page, so the folder cannot be listed through that link at all. `tree` (tree.rs:77-79), `glob` and `grep` deliberately skip such entries ("A virtual path past the length limit cannot be named").
- fix: `let Ok(shown) = path.join(&child.name) else { continue };`, as in `tree`. The cursor logic uses `children`, not `visible`, so paging is unaffected.
- confidence: high

### B-16: No `[workspace.lints]`; a curated set would have caught the items below

**Status:** step 1 fixed in wave 2 (bd81056): `[workspace.lints]` with `unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks`, `unchecked_time_subtraction` (the current name of `unchecked_duration_subtraction`), `dbg_macro`, `todo`, `print_stdout` (allowed in the CLI and the server benchmark); every crate inherits them. Step 2's cast lints (`cast_possible_truncation`, `cast_sign_loss`, `cast_possible_wrap`) fixed in wave 2 (d2072c7): 54 hits, each a `try_from` or a scoped `#[expect]` with its reason. Open: `significant_drop_tightening` (about 20 guard drops in the mount's lock code; it changes lock hold times, which the mount spec governs, and it is a nursery lint).

**Where now:** No `[workspace.lints]`. `Cargo.toml` has only `[workspace]`, `[workspace.package]`, `[profile.dev]`. No `[lints]` in any `crates/*/Cargo.toml`

**Verified 0e55cae:** OPEN. Severity changed from Medium to Low: it is code quality only. Stage the fix. Step 1 (S): the zero-noise set (`unsafe_op_in_unsafe_fn`, `undocumented_unsafe_blocks` with 1 hit at `mount/tests/write_memory.rs:17-19`, `dbg_macro`, `todo`, `unchecked_duration_subtraction`, `print_stdout` allowed in the CLI). Step 2 (M): the cast lints; about 55 `as` casts remain in `*/src`. The mount's Linux-only code is linted only by `docker/dev/linux-check.sh`.

_Source: first pass, `workspace.md`, [MEDIUM]_

- where: Cargo.toml (no `[workspace.lints]`), every crates/*/Cargo.toml (no `[lints] workspace = true`)
- rule: lint-workspace-lints (and lint-* family)
- evidence: `Cargo.toml` has only `[workspace]`, `[workspace.package]`, `[profile.dev]`.
- problem: the bar is "clippy defaults with -D warnings". The full pedantic set is too noisy (844,
  mostly docs/`must_use`/`const fn`), but a handful of lints point at real issues in this code base
  and are cheap to keep at zero.
- fix: add to the root manifest and `[lints] workspace = true` in each crate:
  ```toml
  [workspace.lints.rust]
  unsafe_op_in_unsafe_fn = "deny"
  [workspace.lints.clippy]
  undocumented_unsafe_blocks = "warn"     # 1 hit: tests/write_memory.rs GlobalAlloc
  cast_possible_truncation = "warn"       # see LOW finding on range_chunk_bytes; ~10 non-test hits to annotate
  cast_sign_loss = "warn"                 # 4 hits (i64 size_bytes -> u64)
  cast_possible_wrap = "warn"             # 16 hits, usize -> i64 for SQL LIMIT/counts; use i64::try_from
  significant_drop_tightening = "warn"    # 20 hits, mostly mount std::Mutex guards
  unchecked_duration_subtraction = "warn" # Instant - Duration panics on underflow
  dbg_macro = "deny"
  todo = "deny"
  print_stdout = "warn"                   # allow in mindmount-cli
  ```
  Skip `missing_errors_doc`, `must_use_candidate`, `missing_const_for_fn`, `use_self`,
  `redundant_pub_crate`, `future_not_send` (CLI only, runs on `#[tokio::main]`, not spawned).
- confidence: high

### B-17: No jitter in retry backoff

**Status:** fixed in wave 1 (04a7e6e): retry pauses are jittered into [0.5, 1.0] of the delay; tests `jitter_keeps_a_pause_between_half_and_all_of_it`, `backoff_varies_between_runs`.

**Where now:** No jitter in retry backoff. `client/src/config.rs:12` `DEFAULT_RETRY_DELAYS_MS = [100, 400, 1_600]`, `:27`. `transport.rs` delays iterator. No `rand` dependency in the client

**Verified 0e55cae:** OPEN. Fix as written (factor in [0.5, 1.0]). It needs a small RNG (`fastrand` or the clock). Tests that assert exact delays need jitter off or a seam. Size S.

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-client/src/config.rs:9, crates/mindmount-client/src/transport.rs:18-24
- rule: none (CLAUDE.md "exponential backoff with a cap")
- evidence: `const DEFAULT_RETRY_DELAYS_MS: [u64; 3] = [100, 400, 1_600];` and `self.delays.iter().copied().chain(std::iter::repeat(last))`
- problem: backoff is exponential and capped as the project rule asks, but deterministic. Many mounts that lose the server at the same moment (restart, LB blip) retry in lockstep at +100/+500/+2100 ms, hitting the server as synchronized bursts.
- fix: multiply each pause by a random factor in [0.5, 1.0] (full or equal jitter); `rand` or a cheap `fastrand`-style hash of `Instant::now()` is enough.
- confidence: medium

### B-18: An unknown `ErrorCode` from a newer server drops the whole error body

**Status:** fixed in wave 5 30bec58: when the typed parse fails, the client keeps `code`, `message` and `request_id` as `ClientError::Api::unrecognized`, and the CLI prints them; the `ChangeOp` half is not done (a new op still fails the page with a decode error, loudly); `it::client::an_error_with_an_unknown_code_keeps_its_message`, `mindmount-cli output::tests::an_unrecognized_error_prints_its_code_and_message`.

**Where now:** Unknown `ErrorCode` drops the whole error body. `proto/src/error.rs:3-21` `ErrorCode` (no `#[serde(other)]`), `:23` `wire_names!` (theme 3, `proto/src/names.rs`). `client/src/error.rs:~38-43` `serde_json::from_slice(body).ok()`

**Verified 0e55cae:** OPEN, fix changed. A `#[serde(other)] Unknown` variant clashes with the exhaustive `wire_names!` mapping and with the exhaustive matches on the code (mount `errno.rs`). Prefer the fallback: when the typed parse fails, parse `{code, message, request_id}` leniently (`code` as a string) and keep the message and request id. The `ChangeOp` half was not re-checked (`wire_names!` applies there too). Size S-M.

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-proto/src/error.rs:3-21; crates/mindmount-client/src/error.rs:38-43
- rule: serde-default-compat / serde-enum-representation
- evidence:
  ```rust
  pub enum ErrorCode { InvalidPath, ..., Internal }   // no #[serde(other)]
  error: serde_json::from_slice(body).ok(),
  ```
- problem: if the server adds a code, an older client fails to parse `ApiError` and returns `Api { error: None }`: the CLI prints "mindmount returned 4xx: (no error body)", losing the server's message and request_id. Same for `ChangeOp` in `ChangesResponse`, where a new op makes the whole `log` page fail to decode.
- fix: add an `#[serde(other)] Unknown` variant to `ErrorCode` (and `ChangeOp` if wire evolution is expected), or fall back to parsing `message`/`request_id` from a `serde_json::Value` when the typed parse fails.
- confidence: high

### B-19: FsPath accepts control characters; CLI text output prints names raw

**Status:** fixed in wave 5 cec3866: CLI text output escapes control characters in names and paths (`output::Escaped`); `FsPath` still accepts them (a wire and mount change, not made); `mindmount-cli output::tests::control_characters_are_escaped_and_other_text_is_not`, `commands::files::tests::a_listing_escapes_control_characters_in_names`.

**Where now:** FsPath accepts control characters; CLI prints names raw. `proto/src/path.rs:62-82` (`validate` rejects only NUL, `:69`), `:226-237` `validate_segment`. CLI text output in `files.rs`, `search.rs`, `history.rs`

**Verified 0e55cae:** OPEN. Default fix: escape control characters in the CLI `Text` impls (`escape_debug`). Rejecting them in `validate_segment` is a wire and data change and also hits the mount: names with a newline are legal on Linux and pjdfstest may create them (check the baseline). Size S (CLI), M (proto).

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-proto/src/path.rs:62-82, 209-220; crates/mindmount-cli/src/commands/files.rs:214-222 (and tree/grep/glob/log text)
- rule: type-newtype-validated
- evidence:
  ```rust
  if raw.contains('\0') { return Err(PathError::Nul); }   // only NUL rejected
  writeln!(out, "{}\t{size}\t{}", entry.kind.as_str(), entry.name)?;
  ```
- problem: a name containing `\n`, `\t` or ESC sequences is a valid `FsPath`. Another tenant member (or an agent) can create `/x\n/etc/passwd`-looking names that split `ls`/`glob`/`grep -l` text output into fake records, or ANSI escapes that rewrite the terminal. The "one record per line, tab-separated" contract of `output.rs` is breakable by data.
- fix: either reject ASCII control chars (`c.is_ascii_control()`) in `validate_segment` (a wire-contract change; check existing data), or escape control chars in the CLI's `Text` impls (e.g. `name.escape_debug()` when it contains any).
- confidence: high

### B-20: Testkit leaks the Postgres container when s3mock fails to start, and re-starts containers on every later test

**Status:** fixed in wave 2 (f163360): a failed start is cached as an `Err` and later tests fail at once; container ids are registered as each container starts, with `atexit` installed first; readiness probes time out after 2 s; test `tests::a_failed_start_is_not_tried_again` (testkit lib).

**Where now:** Testkit re-starts containers on every later test after a failed start. `testkit/src/lib.rs:69-116` `env()` (`start_s3_mock()` at `:78`, ids registered `:79-82`, `atexit` `:84`). `:160-169` `wait_for_http` (`reqwest::Client::new()`, no timeout)

**Verified 0e55cae:** OPEN-CHANGED. The "leaks Postgres" half is mostly not true: testcontainers 0.27.3 removes the container in `ContainerAsync::drop`, and a panic in `start_s3_mock` unwinds through it. It leaks only if that drop fails or the process aborts. Still true: `OnceLock::get_or_init` does not remember a panic, so every later test in the binary starts a new pair (up to 180 s each), and `wait_for_http` has no request timeout. Fix: cache `OnceLock<Result<TestEnv, String>>`, register ids and `atexit` before starting, add `.timeout(S3_READY_POLL_INTERVAL * 4)`. Size S.

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-testkit/src/lib.rs:71-116
- rule: test-fixture-raii
- evidence:
  ```rust
  let postgres = start_postgres().await;
  let s3 = start_s3_mock().await;            // .expect("s3mock") panics here
  CONTAINER_IDS.lock().unwrap().extend([postgres.id().to_owned(), s3.id().to_owned()]);
  unsafe { atexit(remove_containers) };
  ```
- problem: the ids are registered (and `atexit` installed) only after both containers start. CLAUDE.md notes container start flakes under load; when `start_s3_mock` (or its port lookup) panics, the already running Postgres is never removed (testcontainers 0.27 has no reaper, per the comment). Also `OnceLock::get_or_init` does not memoize a panic: after the first test's `recv_timeout(...).expect(..)` fails, every following test in the binary starts a fresh Postgres + s3mock pair. And `wait_for_http` uses a `reqwest::Client` without a request timeout, so one hung connect/response can consume the whole 180 s budget.
- fix: push each container id into `CONTAINER_IDS` (and register `atexit` once, before starting anything) right after each `start()` succeeds; cache a start failure (e.g. `OnceLock<Result<TestEnv, String>>`) so later tests fail fast; give the readiness client `.timeout(S3_READY_POLL_INTERVAL * 4)`.
- confidence: high

### B-21: `settings set` is an unguarded read-modify-write

**Status:** fixed in wave 5 22d5ccc: settings `ETag` (hash of the stored settings) and `If-Match` with compare-and-swap (412), and `settings set` re-reads and re-applies on a conflict; `it::settings::settings_carry_an_etag_and_a_stale_if_match_is_refused`, `it::settings::a_settings_swap_against_replaced_json_is_refused`, `it::client::update_tenant_settings_reapplies_its_change_after_a_conflict`, `openapi::tenant_settings_document_their_etag_and_if_match`.

**Where now:** `settings set` is an unguarded read-modify-write. `cli/src/commands/admin.rs:~183-190`. The server `PUT /v1/tenant/settings` replaces all

**Verified 0e55cae:** OPEN. It needs server support (`If-Match` or a PATCH merge), so the CLI cannot fix it alone; until then, document it. A PATCH route changes the API (proto, client, CLI). Size M.

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-cli/src/commands/admin.rs:179-188
- rule: none
- evidence:
  ```rust
  let mut settings = client.tenant_settings().await?;
  for assignment in &assignments { assignment.apply(&mut settings); }
  printer.print(&client.set_tenant_settings(&settings).await?)
  ```
- problem: two admins running `settings set snapshot_keep_last=10` and `settings set snapshot_retention_days=30` concurrently: the second PUT reverts the first's key (lost update). The comment itself notes a reset retention can let pruning delete snapshots. Rare, but the consequence is data loss.
- fix: the server would need an ETag/`If-Match` (or a PATCH that merges) on `/v1/tenant/settings`; until then, document it. Not fixable in the CLI alone.
- confidence: medium

### B-22: `--token` on argv; the CLI has no `--token-file`

**Status:** fixed in wave 5 3dc4c8e: global `--token-file` (`MINDMOUNT_TOKEN_FILE`) mapped to `Auth::TokenFile`, conflicting with `--token`; `mindmount mount` uses it instead of its own flag; `mindmount-cli it::basics::a_token_file_authenticates`, `it::basics::token_and_token_file_conflict`.

**Where now:** `--token` on argv, no `--token-file`. `cli/src/commands/mod.rs:83-84` `token: Option<String>`, `auth()` at `~:96-101`. `Auth::TokenFile` exists in the client, and the mount has `--token-file`

**Verified 0e55cae:** OPEN. Fix as written: a global `--token-file` (env `MINDMOUNT_TOKEN_FILE`) mapped to `Auth::TokenFile`, `conflicts_with` `--token`, and a help warning. Additive flag. Size S.

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-cli/src/commands/mod.rs:52-53
- rule: obs-no-sensitive-data
- evidence: `#[arg(long, global = true, env = "MINDMOUNT_TOKEN", hide_env_values = true)] pub token: Option<String>,`
- problem: env and help are handled, but the documented flag puts a bearer JWT in argv (visible to other users via `ps`/`/proc/<pid>/cmdline`, kept in shell history). The client already supports `Auth::TokenFile` and the mount exposes `--token-file`, but API commands do not.
- fix: make `--token-file` (env `MINDMOUNT_TOKEN_FILE`) a global connection option mapped to `Auth::TokenFile`; mention in help that `--token` is visible in process listings.
- confidence: high

### B-23: Writing to a closed stdout reports an error and exits 1 (`mindmount ls / | head -1`)

**Status:** fixed in wave 1 (82df088): a stdout write's `BrokenPipe` becomes `StdoutClosed`, and `main` exits 0 quietly (except when an earlier path already failed, which keeps exit 1); tests `a_closed_stdout_ends_the_command_quietly`, `a_closed_stdout_after_a_failed_path_still_exits_1`.

**Where now:** Closed stdout (EPIPE) exits 1. `cli/src/output.rs:~48` `Printer::print`, `cat.rs` `stream_to_stdout`. `rg BrokenPipe crates/mindmount-cli/src` finds nothing

**Verified 0e55cae:** OPEN. Simplest single place: `main`, when it downcasts the error, treats `io::ErrorKind::BrokenPipe` as a clean exit (covers print, cat, tree). Do not swallow it for stderr writes. Size S.

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-cli/src/output.rs:48-52, crates/mindmount-cli/src/main.rs:105-112
- rule: none
- evidence: `self.render(output, &mut out)?;` → `printer.error(&error)` → `error: Broken pipe (os error 32)`, `ExitCode::FAILURE`
- problem: Rust ignores SIGPIPE, so a downstream `head` closing the pipe turns into an `EPIPE` error that the CLI prints to stderr and exits 1, unlike Unix tools. Scripts with `set -o pipefail` see a failure.
- fix: in `Printer::print` (and `stream_to_stdout`), treat `io::ErrorKind::BrokenPipe` as success / exit quietly.
- confidence: high

### B-24: Search/tree "truncated" notices bypass the writer and print enum Debug names

**Status:** fixed by theme 2 task 9 (CC-D01, commit f90ae27): notices go through `Printer` to stderr and the reason prints as its wire name.

**Where now:** Truncated notices now go through the printer. `cli/src/output.rs:19,41` (`Text::notices`), `:87-95` `Printer::render_notices` (stderr, skipped with `--json`), `:134` `truncated_notice`. `files.rs:282-289`, `search.rs:105`

**Verified 0e55cae:** FIXED (theme 2 task 9, f90ae27, in `main` via PR #5). No `eprintln!` of a Debug name is left in these paths. The reason prints with Display, its wire name (`wire_names!`).

_Source: first pass, `client-cli.md`, [LOW]_

- where: crates/mindmount-cli/src/commands/files.rs:274-279, search.rs:99-102, 115-117, history.rs:74-76
- rule: type-display-vs-debug
- evidence: `eprintln!("results truncated: {reason:?}");` inside `Text::text(&self, out: &mut dyn Write)`
- problem: `Text` impls write to stderr directly instead of returning through the printer, so the unit-test helper `printed()` cannot observe them, and the user sees `Time`/`Bytes` rather than the wire names (`time`, `bytes`) used in `--json`. Minor, but the truncation signal is the one thing a user needs to notice.
- fix: give `TruncatedReason` an `as_str` (like `ChangeOp`) and route notices through a `Printer::notice` that writes to stderr.
- confidence: high

## Checked and fine

- FsPath: parse rejects relative, `.`/`..`, empty segments, trailing slash, NUL, over-long path/segment; `from_url_tail` decodes once per segment and rejects an encoded `/`; `to_url_tail` encodes `%`, `/`, `?`, `#`; serde goes through `try_from = "String"` so every deserialized path is validated. `parent`/`name`/slicing are on validated data; `rebase` slicing relies on a documented caller contract.
- Response wire types: `Option` fields default to `None` when missing; `GlobResponse`/`TreeResponse`/`GrepLine` recompute `complete` from `truncated_reason` on read; `ReadBatchLine` untagged order (Item needs `path`) disambiguates correctly; `GrepLine` is internally tagged.
- Client retry classes: writes retry only with an `Idempotency-Key` (`Retry::when_keyed`); `edit`, `write_batch`, `delete_folder`, `set_metadata`, `restore`, ACL/anchor/link/settings writes are `Retry::No`; read POSTs (`lookup`, `glob`, `grep`, `read-batch`) retry. Non-cloneable (streamed) bodies are sent once. Retries are bounded by `attempts`; 401 reload happens once per call.
- Token handling: `Auth` and `TokenFile` have redacting `Debug`; no token is logged; `HeaderValue::from_str` failure maps to `InvalidToken` without echoing the token. Token-file reads are small blocking reads (documented).
- `read_range` slicing is clamped to the body length; `range_header` is only called with a non-empty range.
- CLI exit codes: usage errors exit 2 via clap; API errors exit 1 with `code: message` on stderr (or `ApiError` JSON with `--json`); `cat` reports per-path failures and still exits 1 (`Reported`). Results go to stdout, errors/notices to stderr.
- `token mint`: TTL is `u32`, so `timestamp + ttl` cannot overflow; token goes to stdout only.
- `lifecycle.rs`: only `NoSuchLifecycleConfiguration` counts as "no rules"; other failures abort before the replacing PUT.
- CLI integration tests: harness clears `MINDMOUNT_*` env, one `tests/it` binary as required.

### B-25: Per-file facts (`FileTable`) are never dropped for files that stay live

**Status:** documented in wave 6 (0899f4c): the growth is listed in the mount spec "Known limitations" and the README; dropping the entries needs B-07's `forget`.

**Where now:** `FileTable` facts never dropped for live files. `mount/src/core/file_table.rs:70-71,85-91,101-103,107-114,133-135,143-145` (`entry(ino).or_default()`). The only removal is `forget_unless_written` at `:196-201`, reached through `forget_orphaned_file` (`core/mod.rs:454-459`). `uninstall_write` (`:180-193`) clears `write` but keeps the entry

**Verified 0e55cae:** OPEN. It depends on B-07 (drop the entry in the same step as the inode). Without B-07, document the growth in the spec beside the inode-table growth. Size S on top of B-07.

_Source: first pass, `mount-core.md`, [LOW]_

- where: crates/mindmount-mount/src/core/file_table.rs:67-80, 133-135, 194-199; read.rs:269-270
- rule: mem-unbounded
- evidence:
  ```rust
  let file = files.entry(ino).or_default();
  file.served_etag = Some(etag.to_owned());
  file.kernel_version.replace(version)
  ```
  The only removal is `forget_unless_written`, called only for orphaned inodes (mod.rs:436-441).
- problem: every file ever opened gets a `FileState` with up to three ETag strings. The entry
  is removed only after an unlink or replace, so an agent that reads a million-file tree keeps
  a million entries for the life of the mount. This mirrors the deliberate "inodes live for the
  mount's lifetime" policy (inodes.rs:30), so the total growth is roughly twice that policy's.
  The served ETag must outlive the open (spec "The base ETag"), so this cannot simply be
  dropped at release.
- fix: if FUSE `forget` is ever honoured for inodes, drop the `FileState` at the same time.
  Otherwise, list this growth beside the inode-table growth in the spec, so it is a known cost.
- confidence: high

### B-26: `load_into` accepts a short range answer, and `switch_to_whole` can ask for more bytes than the base version has

**Status:** fixed in wave 6 (a02b907): `load_into` refuses a range answer of another length than asked with `ESTALE`, logged, and drops the record (defence in depth; the real server answers `412` first); `core::write::open::tests::a_range_answer_of_another_length_is_stale`.

**Where now:** `load_into` accepts a short range; `switch_to_whole` may ask past the base. `mount/src/core/write/open.rs:187` (`base_etag_for`), `:199` (`WriteState::appending(.., file_size(&meta), base_etag)`), `:240-249` `load_into` (no `chunk.len() == end - start` check). The cache path `:231-235` is safe (`copy_from` returns `UnexpectedEof`)

**Verified 0e55cae:** OPEN-CHANGED, smaller impact. `read_range` sends `If-Match` and the server checks it on every GET, so a served ETag older than the current version gives 412 on the first range, which ends in `ESTALE` with the state lost. That is the safe result, not shifted bytes. A short answer needs the served ETag to be still current while the record carries another size, which is hard to reach (`store_whole` invalidates the record). Fix as defence in depth: treat `chunk.len() != end - start` as `ESTALE`, logged. Size S.

_Source: first pass, `mount-core.md`, [LOW]_

- where: crates/mindmount-mount/src/core/write.rs:338-348 and 384-398
- rule: none (defensive correctness)
- evidence:
  ```rust
  let base_etag = self.base_etag_for(ino, meta.etag.as_deref()); // served ETag, may be older
  ...
  state.start_append(file_size(&meta));                            // size of the *current* version
  ```
  ```rust
  let chunk = self.inner.remote.read_range(path, start..end, etag).await ...?;
  buffer.write_at(start, &chunk).map_err(local)?;   // chunk.len() never checked
  ```
- problem: for `O_APPEND` without read, the base ETag is the version this mount last served
  (it may be older), while `base_size` comes from the current record. A later `switch_to_whole`
  then loads `base_size` bytes pinned to the older ETag. The client says a range past the end
  "returns the bytes that exist", so the buffer silently comes out shorter than `base_size`.
  The appended bytes are then placed at the wrong offset, and reads through the handle show
  content shifted from what `getattr` reported. The eventual `IfMatch(old)` save fails with
  `ESTALE`, so the server is not corrupted, but the handle reads wrong bytes until then.
- fix: in `load_into`, check `chunk.len() == end - start` and return `ESTALE` (the version
  is not the size we expected) when it differs. Alternatively, take `base_size` from the same
  version as `base_etag`.
- confidence: medium

### B-27: `open(O_RDWR)` on a file with an unsettled append fails with `EIO` although it holds the InodeLock

**Status:** fixed in wave 6 (30db686, fix b6a7ac6): `join_write_state` commits a pending append before switching to the whole file; `it::append::an_rdwr_open_after_a_lost_append_replays_it`.

**Where now:** `open(O_RDWR)` with an unsettled append fails with EIO. `mount/src/core/write/open.rs:155-169` `join_write_state` (the read branch calls `switch_to_whole` at `:164-165`). `core/write/mod.rs:202-208` `check_append_settled` (`APPEND_OUTCOME_UNKNOWN` at `:26`). `truncate_buffer` (`mod.rs:152-174`) already settles correctly

**Verified 0e55cae:** OPEN. Fix as written: `if state.pending().is_some() { self.commit(inode, state).await?; }` before `switch_to_whole` (`commit` keeps `Append` mode after a successful replay). It costs one append replay, only in this state. Lock order is unchanged. Size S.

_Source: first pass, `mount-core.md`, [LOW]_

- where: crates/mindmount-mount/src/core/write.rs:316-320, 536-542
- rule: none
- evidence:
  ```rust
  if mode.truncate {
      self.truncate_buffer(inode, state, 0).await?;   // settles a pending append via commit
  } else if mode.read {
      self.switch_to_whole(state).await?;              // refuses with EIO "fsync first"
  }
  ```
- problem: `check_append_settled` is meant for paths *without* the InodeLock.
  `join_write_state` holds it, as its `&InodeGuard` shows, and could settle with `commit` as
  `truncate_buffer` does. Instead, opening an append-in-progress file for read-write after a
  lost response fails with `EIO` until somebody runs `fsync`.
- fix: in `join_write_state`'s read branch, `if state.pending().is_some() { self.commit(inode,
  state).await?; }` before `switch_to_whole`.
- confidence: high

### B-28: An inode number is reused when a path changes kind, with a constant generation

**Status:** fixed in wave 6 (3149889): `ino_for` orphans the old inode (and a folder's children) and gives the path a new number when its kind changes; `inodes::tests::a_path_that_changes_kind_gets_a_new_inode`, `it::lookup::a_file_replaced_by_a_folder_gets_a_new_inode_and_its_handle_keeps_reading`, `it::write::a_write_handle_on_a_file_replaced_by_a_folder_saves_nothing`, e2e `test_a_file_replaced_by_a_folder_shows_as_a_folder_and_its_handle_keeps_working`.

Follow-up (wave 6): a server folder replaced by a file while a pending create or local folder is below it is kept as a local folder (with the folders down to the create) instead of detached (the create was dropped silently) and handed back to the server once no pending create is left below, and a local folder is adopted only when the server itself lists a folder at its name; `inodes::tests::a_server_folder_with_local_entries_below_is_kept_as_a_local_folder`, `inodes::tests::the_folders_down_to_a_pending_create_are_kept_and_handed_back_once_it_goes`, `it::write::a_listing_of_a_file_at_an_emptied_folder_keeps_the_unsaved_file_below`, `it::write::an_unsaved_file_deep_below_a_folder_replaced_by_a_file_stays_reachable`.

**Where now:** Inode number reused when a path changes kind. `mount/src/inodes.rs:63-72` `ino_for` (`inode.kind = kind;`). `adapter.rs:58-59` ("never reused within a mount")

**Verified 0e55cae:** OPEN, worse than written. The entry TTL equals the attr TTL, so the usual path is dentry revalidation: `fuse_dentry_revalidate` sees the wrong type and drops the dentry, the new lookup finds the same nodeid and marks the old inode bad, and every open fd on the old file then gets `EIO` (also `fstat` within the TTL). That breaks the spec rule that a replaced file's handles keep working. Still Low (it needs a remote file-to-folder replace). Fix: in `ino_for`, orphan the old inode and assign a fresh number; watch `add_local` (`inodes.rs:91`). Size S. Fix with B-07.

_Source: first pass, `mount-rest.md`, [LOW]_

- where: crates/mindmount-mount/src/inodes.rs:67-73; adapter.rs:28-29
- rule: none
- evidence:
  ```rust
  if let Some(&ino) = self.by_path.get(path) {
      if let Some(inode) = self.by_ino.get_mut(&ino) {
          inode.kind = kind;          // same ino, now a folder
  ```
  `/// Every inode keeps generation 0: inode numbers are never reused within a mount.`
- problem: when another client replaces file `/a` with folder `/a`, the same inode number comes back with a different type. Linux `fuse_do_getattr` treats `inode_wrong_type` as corruption: it marks the cached inode bad and returns `EIO`. A process that `stat`s `/a` within the entry TTL therefore gets `EIO` instead of seeing a folder, until the dentry is looked up again. The comment above `GENERATION` is also not quite true: numbers are reused across object kinds.
- fix: in `ino_for`, when the stored kind differs, detach the old inode (orphan it) and assign a fresh number.
- confidence: medium (kernel behaviour from `fs/fuse/dir.c`; not reproduced)

### B-29: Content cache: rename outside the index lock can leave an index entry with no file, and a failed open keeps it

**Status:** fixed in wave 1 (aaa0593): the content cache renames under its index lock and a failed open drops the entry; test `an_entry_whose_file_is_gone_is_dropped`.

**Where now:** Content cache rename outside the index lock. `mount/src/content.rs:200` `std::fs::rename(&temp, ..)` before `index.lock()` at `:201`. `:169-172` `get` (touch, then `File::open(..).ok()`). `:210-223` `evict`

**Verified 0e55cae:** OPEN. The race is still valid (two opens of the same version both GET; only chunk fetches are joined). Fix as written: rename under the index lock; in `get`, on an open error remove the key and subtract its size from `used`. Size S. Add a unit test in `content.rs`.

_Source: first pass, `mount-rest.md`, [LOW]_

- where: crates/mindmount-mount/src/content.rs:161-164, :200-207
- rule: none (race)
- evidence:
  ```rust
  std::fs::rename(&temp, self.dir.join(key.file_name()))?;   // outside the lock
  let mut index = self.index.lock().unwrap();
  ...
  pub fn get(&self, key: &ContentKey) -> Option<File> {
      self.index.lock().unwrap().sizes.touch(key)?;
      File::open(self.dir.join(key.file_name())).ok()
  ```
- problem: when key K is re-stored while a concurrent `store` evicts the old K, the eviction's `remove_file` can unlink the file that was just renamed in, and then the index insert records K anyway. After that, `contains(K)` is true (read-ahead at read.rs:406 skips the fetch), `get(K)` fails to open but `touch` keeps K the most recently used, and `used` counts bytes that are not on disk. Rare, because chunk fetches are joined, but nothing heals it.
- fix: do the `rename` while holding the index lock, and in `get`, remove the entry from the index when `File::open` fails.
- confidence: medium

### B-30: A second SIGINT/SIGTERM during shutdown is swallowed

**Status:** fixed in wave 1 (495aef1): a second signal during shutdown forces exit; tests `a_second_signal_cuts_a_hanging_shutdown_short`, `without_a_second_signal_the_shutdown_completes`.

**Where now:** Second SIGINT/SIGTERM during shutdown swallowed. `mount/src/runner.rs:78-91` `block_on(shut_down(..))` with no signal listener, `:162-167` `ending`, `:252-264` `termination`

**Verified 0e55cae:** OPEN. Fix as written: `select!` between `shut_down(..)` and a second `termination()`; on the second signal log "forced exit" with the count of unsaved buffers, then `runtime.shutdown_background()`. Test with the existing fakes (`shut_down_with_fakes`, `runner.rs:350`) and `linux-check.sh`. Size S.

_Source: first pass, `mount-rest.md`, [LOW]_

- where: crates/mindmount-mount/src/runner.rs:251-263, :78-83
- rule: none
- evidence: `termination()` installs tokio signal handlers, which stay installed after the `Signal` streams drop; nothing listens once `ending()` returns.
- problem: after the first Ctrl-C the process ignores further Ctrl-C/SIGTERM for up to `shutdown_flush_deadline + FUSE_LOOP_EXIT_WAIT + LATE_SAVE_DEADLINE` (default about 27 s) while saves hang on a dead server. The operator's only way out is SIGKILL.
- fix: keep listening during `shut_down`. On a second signal, log "forced exit" and return early (`select!` between `shut_down(...)` and `termination()`).
- confidence: high

## Checked and fine
- adapter.rs: every callback replies exactly once. Early-return `reply.err`, and `respond` moves the reply into the task. A panicking task drops the reply, and fuser 0.18's `ReplyRaw::drop` answers `EIO`, so the kernel never hangs. Only memory-only work (`readdir*` over a std mutex, `releasedir`, `statfs`) runs on the loop thread. `name_of` rejects non-UTF-8 with `EINVAL`. `RENAME_EXCHANGE/WHITEOUT` are rejected. Unimplemented ops return ENOSYS, which the kernel caches.
- runner.rs: both `unsafe` blocks (`getuid/getgid`, `umount2`) carry correct SAFETY comments, and the `CString` outlives the call. Shutdown deadlines use `saturating_sub`. The finished oneshot is not re-polled after an external unmount. A stale-mount clear runs only on `ENOTCONN`.
- buffer.rs: temp files are unnamed `tempfile_in` (0600, auto-removed). `write_at` offset overflow is pre-checked in core (`check_file_size(offset.saturating_add(..))`, write.rs:403). Append-mode `offset - base_size` is guarded by the caller's switch-to-whole. ENOSPC keeps its errno through `buffer_failure`. A `rebase_append` failure marks the state lost (no double send).
- names.rs: NAME_MAX 255 is checked before `FsPath::join`. `.`/`..`/NUL/empty map to EINVAL and long paths to ENAMETOOLONG via `join_errno`. The kernel already filters `/` and NUL.
- errno.rs mapping matches the spec. `Timeout` gives ETIMEDOUT, token problems give EACCES. 412 is per-op.
- locks.rs: ascending-order multi-lock with no deadlock; weak entries are pruned. remote.rs: one semaphore bounds in-flight requests and health records no secrets. The mount does no retries itself (they live in the client).
- status.rs: the error log is bounded and newline-sanitised. `token_expiry` is display-only and never logs the token.
- own_change_log.rs / prefetch.rs: pruning is bounded. `insert_implicit_folders` always terminates (the path is a strict descendant of root). Casts in this layer (`as usize` on 64-bit sizes, `kind as usize`, `MAX_NAME_BYTES as u32`) are lossless.
- workdir.rs: crash leftovers are removed only when marked, a real dir and unlocked. Staging plus rename prevents a sibling deleting a folder that is still being built.

### B-31: Conditional headers: ignored `If-None-Match` tags, `If-Match` dropped, no 304 for lists/`*`/weak tags

**Status:** fixed in wave 3 6521a58: reads parse `If-None-Match` lists, `W/` and `*`; writes accept only `*` and not with `If-Match`; the OpenAPI document lists `If-None-Match` and the write 400; `it::files_read::if_none_match_lists_weak_tags_and_any_answer_304`, `it::files_write::a_write_with_an_if_none_match_tag_or_both_conditions_is_refused`, `openapi::conditional_file_operations_document_if_none_match_and_400`.

**Where now:** Conditional headers (If-None-Match tags ignored, etc.). `server/src/api/headers.rs:89-94` `client_holds` (raw `==`), `:96-106` `precondition`. Used at `api/files.rs:104,402-403,582,700`

**Verified 0e55cae:** OPEN. Fix as written. Our own client sends only `If-None-Match: *` or one exact tag, so the stricter rules do not affect it or the mount. Wire effect: a PUT with a tag in `If-None-Match`, or with both headers, now gets 400 instead of running unconditionally; reads give more 304s. Size S.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/api/headers.rs:87-116
- rule: none (RFC 9110)
- evidence:
  ```rust
  if let Some(value) = text_header(headers, header::IF_NONE_MATCH.as_str())?
      && value.trim() == ANY_ETAG
  {
      return Ok(Precondition::CreateOnly);
  }
  match IfMatch::parse(headers)? { None => Ok(Precondition::None), ... }
  ```
  ```rust
  headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(tag)
  ```
- problem: (a) `PUT` with `If-None-Match: "<etag>"` (only write if changed) is silently
  unconditional. (b) A request with both `If-None-Match: *` and `If-Match` keeps only
  CreateOnly. (c) `client_holds` compares the raw header string, so `If-None-Match: "a", "b"`,
  `*` or `W/"…"` never gets a 304. That costs bandwidth, not correctness.
- fix: on writes, reject `If-None-Match` other than `*` and reject both headers together with
  `invalid_request`. For reads, reuse `IfMatch::parse`-style list parsing (strip `W/`) in
  `client_holds`.
- confidence: high

### B-32: Bearer scheme is case-sensitive and 401s carry no `WWW-Authenticate`

**Status:** fixed in wave 3 de65ef1: the scheme is compared ignoring case; every `unauthenticated` answer carries `WWW-Authenticate: Bearer`; `auth::jwt::tests::the_bearer_scheme_is_case_insensitive`, `error::tests::unauthenticated_answers_carry_www_authenticate`.

**Where now:** Bearer scheme case-sensitive; no `WWW-Authenticate`. `server/src/auth/jwt.rs:423-429` `bearer_token` (`strip_prefix("Bearer ")`). `error.rs:248-270` `IntoResponse` adds only Retry-After

**Verified 0e55cae:** OPEN. Fix as written. Add `WWW-Authenticate: Bearer` when `code == Unauthenticated` (optionally `error="invalid_token"`, which needs a flag on the error). Additive. Size S.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/auth/jwt.rs:378-384; error.rs:190-215
- rule: none (RFC 6750 / 9110)
- evidence:
  ```rust
  .and_then(|value| value.strip_prefix("Bearer "))
  ```
- problem: `Authorization: bearer <jwt>` (valid per RFC 9110, as some proxies and SDKs send it) is
  answered "missing bearer token". 401 responses lack `WWW-Authenticate: Bearer`.
- fix: split on the first space and compare the scheme with `eq_ignore_ascii_case("Bearer")`.
  Add `WWW-Authenticate: Bearer` in `IntoResponse` when `code == Unauthenticated`.
- confidence: high

### B-33: `/metrics` is unauthenticated on the public listener

**Status:** fixed in wave 3 88543d1: `/metrics` is served only on `metrics_listen_addr` (default `0.0.0.0:9464`); `it::health::metrics_are_served_on_their_own_listener_only`.

**Where now:** `/metrics` unauthenticated on the public listener. `server/src/app.rs:213-217` (`operations` router), `telemetry.rs:76-78`

**Verified 0e55cae:** OPEN, decision needed. The README already documents it (`README.md:259-261`, since #1), so the "or document" option is done. Labels carry only method, route template and status. Options: keep as documented and close; a separate listener (recommended: `metrics_listen_addr`, a second `axum::serve`, `/metrics` off the API port; update the README and the playground compose); a bearer token for `/metrics`. Size S.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/app.rs:203-207
- rule: none
- evidence:
  ```rust
  .route("/metrics", get(crate::telemetry::render_metrics))
  ```
- problem: anyone who can reach the API port can read request rates, error rates and latency
  per route (labels are bounded, no tenant data). This is operational information disclosure
  in a multi-tenant service exposed to agents.
- fix: serve `/metrics` on a separate `metrics_listen_addr`, or document that the port must
  not be exposed. Only state it if the deployment already isolates it.
- confidence: high

### B-34: Tenant caches grow without bound, and any request auto-creates a tenant

**Status:** closed by owner decision (2026-11-08): the server spec says the first request creates the tenant.

**Where now:** Tenant caches and tenant auto-create. `server/src/tenancy.rs:40-65` `resolve`, `:67-85` settings cache, `:105-145` `create`. Called from `api/extract.rs:42` for every authenticated route

**Verified 0e55cae:** MOSTLY NOT A BUG. Auto-create is the specified design (`docs/specs/2026-10-23-mindmount-server-design.md:177-181`: the first valid request for an unknown tenant creates it). In JWT mode only a trusted issuer names tenants. In open mode (`auth.mode = none`) anyone can, but that mode is documented as fully open and warns at startup (`auth/mod.rs:123`). Each cache entry matches a tenant row, so memory grows with the data. Recommended: close as by design; optionally drop stale settings entries or note open mode in the README.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/tenancy.rs:74-97
- rule: mem-* (unbounded collections)
- evidence:
  ```rust
  cache: RwLock<HashMap<String, Uuid>>,
  settings: RwLock<HashMap<Uuid, (EffectiveSettings, Instant)>>,
  ...
  None => create(db, external_id).await?,
  ```
- problem: in `auth.mode = none` any client can send `x-mindmount-tenant: <random>` on a GET,
  which creates a DB tenant (root node and ACL row) and a cache entry per request, with no
  eviction. In JWT mode the issuer bounds it, but a long-lived process still never shrinks the
  maps (settings entries stay after their TTL).
- fix: create tenants only on mutating routes (reads of an unknown tenant answer `not_found`),
  and/or use a bounded cache. Low priority since open mode is documented as fully open.
- confidence: high

### B-35: Issuer key loading: any EC PEM is labelled ES256; a key-file read error has no path

**Status:** fixed in wave 3 16e2ccd: a PEM must carry the P-256 OID and a JWK must be EC P-256 to be ES256; `auth::jwt::tests::an_ec_pem_on_another_curve_is_refused`, `auth::jwt::tests::a_jwk_on_another_curve_is_skipped`.

**Where now:** Issuer key loading. PEM: `server/src/auth/jwt.rs:197-221` `pem_key` (`from_ec_pem` gives `Algorithm::ES256` for any curve). JWK: `:231-232`. Key-file context: `:351-352`

**Verified 0e55cae:** OPEN-CHANGED, half fixed. The read-error half is FIXED in 0e55cae: `read_to_string(file).with_context(..)` names the issuer and the file. The curve half is open and also affects JWKs: a P-384/P-521 JWK without `alg` is labelled ES256 (`jwt.rs:231-232`). Fix: for JWKs match only `EllipticCurve::P256`; for PEMs check the prime256v1 OID in the SPKI (or document "P-256 only") and bail at startup. Size S.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/auth/jwt.rs:170-176, 305-306
- rule: err-context (anyhow `.context`)
- evidence:
  ```rust
  if let Ok(key) = DecodingKey::from_ec_pem(bytes) {
      return Ok(VerifyKey { kid: None, algorithm: Algorithm::ES256, key });
  ```
  ```rust
  let pem = std::fs::read_to_string(file)?;
  ```
- problem: a P-384 public key loads fine, then every token fails at runtime with
  "invalid or expired token" and the startup log gives no hint. A missing key file reports
  "No such file or directory" without naming the file or the issuer.
- fix: check the curve (or document P-256 only) and bail at startup on another curve. Use
  `.with_context(|| format!("issuer {}: reading public_key_file {}", config.issuer, file.display()))`.
- confidence: medium (curve check), high (context)

### B-36: Every rejected token with a known `kid` is signature-checked twice

**Status:** fixed in wave 3 c947cec: a kid known before the first verification never triggers a second one, and the middleware's failed authentication is reused by the extractor; `auth::jwt::tests::a_rejected_token_with_a_known_kid_is_verified_once`, `it::scopes::a_rejected_token_is_verified_once_per_request`.

**Where now:** Rejected token with a known kid is verified more than once. `server/src/auth/jwt.rs:321-341` `verify_with_refresh`, `:166-172` `obtain_kid` (returns `true` at once for a known kid). `app.rs:139-143` `conceal_obstructions`, `:52-67` `Identity`

**Verified 0e55cae:** OPEN. One bad token still means up to 4 verifications (the retry, plus the middleware and the extractor). The "return early when every issuer knows the kid" fix does not fit: non-JWKS issuers never know a kid. Fix: make `obtain_kid` report whether it fetched new keys that now include the kid, and re-verify only then. Store the failed outcome in the request extensions so the extractor does not repeat it. Size S.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/auth/jwt.rs:284-295, 130-136
- rule: perf-* (wasted work)
- evidence:
  ```rust
  let kid = header.kid.filter(|_| self.algorithm_allowed(header.alg))?;
  ...
  obtained |= issuer.obtain_kid(&kid).await;   // returns true at once if the kid is known
  ...
  if obtained { self.verify(token) } else { None }
  ```
- problem: an expired or wrong-audience token whose `kid` is already known runs `verify` a
  second time for nothing. The `conceal_obstructions` middleware plus the `Caller` extractor
  repeat a failed authentication, so one bad request does 4 full verification passes. Cheap for
  EdDSA, noticeable for RS256 under a flood of expired tokens.
- fix: in `verify_with_refresh`, return `None` when every issuer already `knows_kid(kid)`
  before calling `obtain_kid`. Optionally cache the failed `AppError` in extensions so the
  extractor does not re-run it.
- confidence: high

### B-37: `put_settings` changes are not audited

**Status:** fixed in wave 4 (771767c): owner decision level 1, an `info!` line with tenant, actor and the new settings; `it::settings::a_settings_change_is_logged`.

**Where now:** `put_settings` changes not audited. `server/src/api/admin.rs:51-62` (`AdminScope`, no `RequestContext`). `store/settings.rs:55-66` (`UPDATE tenants SET settings`, no audit, no log line)

**Verified 0e55cae:** OPEN, owner decision on depth. Level 1 (S, no migration): take `AdminMutation` and log `tracing::info!` with tenant, actor and the new values. Level 2 (M): a real change row needs a migration (the `changes.op` CHECK in `0001_init.sql:97-99` has no settings value), a `ChangeOp::Settings` in `proto/src/types.rs:35` (a wire change: older clients fail to parse a log that contains it) and admin-only visibility. Default: level 1 now.

_Source: first pass, `server-api.md`, [LOW]_

- where: crates/mindmount-server/src/api/admin.rs:43-53 (`AdminScope`, "records no audit context")
- rule: none
- evidence: `AdminScope(Tenant { id: tenant, .. }): AdminScope,` → `tenant_settings::put(...)`
  with no `RequestContext`.
- problem: a change that can trigger tenant-wide history purges (retention 0) leaves no
  record of who made it, while far smaller changes (ACL entries) are audited.
- fix: take `AdminMutation` and record a change row (or at least an `info!` with principal and
  tenant).
- confidence: medium (comment shows this was a deliberate choice; listed because of the
  retention impact)

## Checked and fine
- JWT: alg allow-list (EdDSA/ES256/RS256, HS256 only with `allow_hs256`); candidate keys
  filtered by `alg`, so no RS/HS key confusion; `oct` JWKs dropped; `alg: none` rejected;
  `exp`/`iss`/`aud` required, 60 s leeway; HS256 secret ≥32 bytes, read from env, never echoed
  (NotUnicode rebuilt); on-demand JWKS refetch serialized per issuer and rate-limited (30 s),
  background refresh keeps old keys on failure or an empty set; std `RwLock` never held across
  `.await`.
- Tenant and `paths` claims validated (`is_valid_tenant_id`, `FsPath::parse`); open mode rejects
  groups/scope without principal.
- Authz on every route: scope extractors (`ReadScope`/`Mutation`/`AdminScope`/`AdminMutation`)
  on all handlers; token `paths` checked in the handler (files via `FsPathParam`, move, edit,
  metadata, delete-folder, write-batch, all admin path routes) or in the store (read-batch,
  lookup, glob, grep, tree via `open_search_root`, changes, versions, restore); physical path
  after links checked in `Access::check_route`.
- Body limits: per-route `DefaultBodyLimit` for edit/batch/lookup, axum's 2 MB default
  elsewhere; streamed PUT/append bodies capped by ingest (`max_file_bytes`) and by
  Content-Length up front.
- `Range` parsing: no underflow (`size == 0` returns early), clamps the end, inline slicing is in
  bounds; `If-Match` on writes needs exactly one live tag.
- Header JSON (`context`, `metadata`) size-checked after base64 decode, objects enforced;
  `Idempotency-Key` must be a UUID; replay only on VersionConflict/NotFound/AlreadyExists and
  only for the same operation.
- Error mapping: `Internal` messages replaced by "internal error" for clients and logged
  server-side; sqlx pool/IO errors become 503 with Retry-After; obstruction concealment
  defaults to `not_found` on any failure.
- `Config` Debug redacts `database_url`; no secrets in config structs; request URI not logged
  (span has method/route/request id only); request id length-capped; metric labels bounded
  (method mapped to fixed set, route template).
- Tenant settings: inline threshold capped by `max_inline_text_setting`, keep_last ≥ 1;
  settings cache invalidated on put.
- Concurrent tenant creation handled with `ON CONFLICT DO NOTHING` + re-read.

### B-38: `delete_file_locked` writes one audit row per incoming link (N+1)

**Status:** fixed in wave 4 (65071eb): the `delete` row and every `unlink` row go in one `record_changes` statement; `it::files_delete::a_file_delete_audits_its_links_in_one_statement`.

**Where now:** `delete_file_locked` one audit row per incoming link. `server/src/store/files.rs:110-150` (loop at `:139-147`). Callers `files.rs:98`, `moves.rs:395`

**Verified 0e55cae:** OPEN-CHANGED, wording. The effect is round trips, not noise: one `unlink` row per removed link is required (folder delete writes the same). The bug is one statement per link inside the locked transaction. Fix as written: one `Vec<ChangeRecord>` and one `record_changes` call (`audit.rs:222`), as `folders.rs:96-118` does. Size S.

_Source: first pass, `server-store-a.md`, [LOW]_

- where: crates/mindmount-server/src/store/files.rs:149-158
- rule: perf-n-plus-one
- evidence:
  ```rust
  for link in &links {
      let link_path = stored_path(&link.path)?;
      record_change(conn, tenant, request, &ChangeRecord::unlink(link.id, &link_path, link.acl_node_id)).await?;
  }
  ```
- problem: the number of links to a file is unbounded. Each one costs a round trip inside the locked delete. `folders.rs::record_folder_delete` already batches the same records with `record_changes`.
- fix: build the `delete` and `unlink` records into one `Vec<ChangeRecord>` and call `record_changes` once.
- confidence: high

### B-39: Readable-carrier membership is a linear scan, repeated for each row or link

**Status:** fixed in wave 1 (28320f3): readable carriers are sorted once and `Readable::allows` does a binary search; test `allows_finds_every_carrier_of_an_unsorted_list`.

**Where now:** Readable-carrier membership is a linear scan. `server/src/store/access.rs:39-45` `Readable::allows` (`ids.contains(&carrier)` on `Only(Arc<[CarrierId]>)`). Callers `access.rs:405`, `:460`, `history.rs:195`, `write.rs:192`. Built in `readable_carrier_ids`, `access.rs:520-541`

**Verified 0e55cae:** OPEN-CHANGED, location. Theme 3 centralised the check, so the fix now lives in one place. Smaller option: sort the ids once in `readable_carrier_ids` and `binary_search` in `allows` (derive `Ord` on `CarrierId`). Or keep a `HashSet` beside the slice. Size S.

_Source: first pass, `server-store-a.md`, [LOW]_

- where: crates/mindmount-server/src/store/access.rs:367-369; crates/mindmount-server/src/store/history.rs:194
- rule: perf-choose-collection (HashSet for membership)
- evidence:
  ```rust
  if readable.as_deref().is_none_or(|ids| ids.contains(&target.carrier)) {   // access.rs
  let can_read = |carrier: Uuid| readable.is_none_or(|ids| ids.contains(&carrier));  // history.rs
  ```
- problem: `readable` is every carrier the caller can read, which is unbounded (`readable_carrier_ids`). A tenant with per-file ACLs can have 100k carriers. `list_changes` makes up to 3 scans per row over up to `MAX_CHANGES_LIMIT` rows, and `stat`/`list`/`lookup`/read-batch make one scan per link. That is about 10^8 UUID comparisons per request at that scale.
- fix: cache a `HashSet<Uuid>` next to the `Arc<[Uuid]>` in `PermCache::readable` (SQL still needs the slice) and do membership checks against the set.
- confidence: medium (the cost appears only with many carriers)

### B-40: An anchor created by `set_acl` has no `policy` creation row, but its removal gets one

**Status:** fixed in wave 4 (ac5951a): `set_acl` audits a `policy` row with `created_for_acl` when it creates the anchor; `it::acl::an_anchor_created_by_set_acl_is_audited`.

**Where now:** `set_acl` anchor creation has no policy row; removal does. `server/src/store/acl.rs:73-106` `make_carrier_locked` (insert at `:90-101`), `:276-326` `set_acl` (only the `acl` row), `:328-376` `remove_acl` (`AnchorChange::Deleted` at `:356-370`). `store/anchors.rs:42-49` `AnchorChange`

**Verified 0e55cae:** OPEN. Fix as written: `make_carrier_locked` returns whether it created an anchor (its only caller is `set_acl`), and `set_acl` then audits `AnchorChange::CreatedForAcl` (a new `created_for_acl` field next to `created_for_link`). Additive JSON in the row's context; update the server spec. No migration. Size S.

_Source: first pass, `server-store-a.md`, [LOW]_

- where: crates/mindmount-server/src/store/acl.rs:88-100 (creation), 335-349 (removal)
- rule: none (audit completeness)
- evidence:
  ```rust
  None => {
      let anchor: Uuid = sqlx::query_scalar("INSERT INTO nodes (... 'dir' ...) ... RETURNING id")
      ...
  // remove_acl:
  if remove_anchor_if_unused(tx, tenant, &node).await? {
      audit_policy(..., AnchorChange::Deleted).await?;
  ```
- problem: `set_acl` on an implicit folder creates a `dir` node and audits only the `acl` row. `remove_acl` later audits `acl` plus `policy {deleted: true}` for that node. An audit consumer that rebuilds anchors from `policy` rows sees a deletion of an anchor that was never created. `create_link` does record `CreatedForLink`.
- fix: when `make_carrier_locked` inserts an anchor, have `set_acl` also call `audit_policy`, using a new `AnchorChange::CreatedForAcl` or the `Set { snapshots: Inherit }` context.
- confidence: high

### B-41: Read-batch prefix walk has no time or row bound when rows are skipped

**Status:** fixed in wave 4 (9c2823d): the prefix walk runs under the search time budget and stops with `complete: false`, or `503` when nothing was emitted; the test covers a budget spent before the first page (a timeout in mid-walk is not timed in a test); `it::batch::a_prefix_read_out_of_time_answers_unavailable`.

**Where now:** Read-batch prefix walk unbounded when rows are skipped. `server/src/store/batch/read.rs:434-509` `read_prefix` (loop `:463-506`, skip `:488-490`, `PREFIX_PAGE = 200` at `:24`). `store/access.rs:378-412` `target_visible`

**Verified 0e55cae:** OPEN, fix changed. A cursor at the last scanned row leaks the name of a hidden link: `next_cursor` is a shown path, and a link with a hidden target is concealed. A cursor at the last emitted item makes no progress. Use a time budget instead: `search_deadline` and `limit_statement_time` (as `tree.rs:46,157`). When it is exceeded, end with `complete: false` and the last emitted item as the cursor, or return an error if nothing was emitted (as `list_changes` does). Optionally batch the visibility check per page. Size M.

_Source: first pass, `server-store-a.md`, [LOW]_

- where: crates/mindmount-server/src/store/batch/read.rs:451-493
- rule: none
- evidence:
  ```rust
  loop {
      let page: Vec<PrefixRow> = ... LIMIT $5 ...
      after = last.node.path.clone();
      ...
      if !access.can_see_target(&mut tx, &row.node).await? { continue; }   // costs no budget
      ...
      if !budget.complete || !full_page { break; }
  }
  ```
- problem: with `include_links_and_anchors`, a link whose target the caller cannot see is skipped without charging the line or byte budget. For a dir target, each skip also runs a `has_readable_descendant` query. A prefix holding many such links makes the walk page through the whole subtree, issuing one extra query per link, in one REPEATABLE READ transaction, with no `search_deadline`. Only admins create links, so this is not attacker-driven, but nothing bounds the request.
- fix: count scanned rows against a cap (for example `batch_max_paths * k`), or use `limit_statement_time`/`search_deadline` as `list_changes` does. When the cap is hit, stop with `complete: false` and a cursor at the last scanned path.
- confidence: medium

## Checked and fine
- **RLS / tenant scoping:** every query in scope runs on a transaction from `tenant_tx`/`tenant_read_tx` (set_config `mindmount.tenant`, tx-local), directly or through `with_locked_retry`, and also filters `tenant_id = $1`. All five tenant tables and `idempotency_keys` have the `tenant_isolation` policy with USING and WITH CHECK. `tenant_read_tx` issues `SET TRANSACTION` as its first statement.
- **Check-then-write races:** ACL, anchor, edit, metadata, delete-file, delete-folder and batch writes all run resolve, advisory-lock (physical exclusive, ancestors shared, sorted) and resolve again, and recheck preconditions against `locked_version` / `FOR UPDATE` versions. `set_acl`/`remove_acl`/`delete_anchor` hold the carrier path exclusively, so writers below (shared on it) and `create_link` (shared on the target) serialize against the repoint. `delete_anchor`'s `is_link_target` check cannot race a link creation for the same reason. Batch writes catch the external-key unique violation in a savepoint and name the holder again.
- **ACL inheritance:** `make_carrier_locked`/`unmake_carrier_locked` repoint only `acl_node_id = previous` inside the subtree, so nested carriers are untouched. `parent_carrier` resolves the physical parent. `carrier_perm` caps by token scopes. Admin bypass matches `require_write`/`require_admin`. `check_route` checks token paths before links and before the physical path, as documented. `validate_entries` bounds the count and size of entries and rejects duplicates.
- **History visibility:** `CHANGES_SQL`/`VERSIONS_SQL`/`visible_snapshot` apply the same rule (recorded carrier plus current carrier while the node exists), and `acl`/`policy` rows are admin-only. Token `paths` apply to admins too. `list_changes` has a limit clamp and a statement-time budget. Restore re-checks write access through `commit_write` and binds an in-place restore with `IfMatch`. `touch_snapshot_blob` protects the blob between the two transactions.
- **Audit:** create/write/edit/delete/unlink/acl/policy/metadata rows are written in the same transaction as the change. In `record_changes`, ids follow `ORDER BY position`, and callers map results by node id, which is unique within a batch (`reject_shared_physical`).
- **Edit:** `edited_len` is overflow-checked. Blob size is checked against `edit_blob_max_bytes` before the download. `new` is checked for NUL. The precondition is checked under lock.
- **Casts:** `deleted as u64`, `page.len() as i64`, `content.len() as i64` (bounded by inline max) are safe. `octet_length` → `usize::try_from` is safe. `size_bytes.unwrap_or(0) as u64` in files.rs:51 would only reject the edit if a size were negative, and writers never store one. The HashMap indexes in batch/write.rs:312/352/482/500 rely on invariants that hold: RETURNING path equals the bound path, and fetched ids come from the same transaction.
- **external_key / budget / blob_rows:** the conflict detection matches partition index names. The statement timeout is tx-local and SQLSTATE 57014 is told apart from other errors. `claim_blob`'s upsert row lock against the sweep is correct.

### B-42: An idempotency key past retention but not yet pruned turns a new operation into a 412

**Status:** fixed in wave 1 (9bbfc58): `remember` takes over an expired key, so a new operation runs and a live key still answers 412 `version_conflict`; test `an_expired_key_can_name_a_new_operation`.

**Where now:** Idempotency key past retention but not pruned gives 409. `server/src/store/idempotency.rs:17-19` `REMEMBER_SQL` (`ON CONFLICT (tenant_id, key) DO NOTHING`), `:126-152` `remember`, `:23-25` `RECALL_SQL`. Prune at `jobs.rs:56-57`

**Verified 0e55cae:** OPEN. Fix as written: `ON CONFLICT .. DO UPDATE SET .. created_at = now() WHERE idempotency_keys.created_at <= $cutoff`, with the cutoff from `database_cutoff`. `mindmount_app` already has UPDATE on the table. No migration or wire change. Size S.

_Source: first pass, `server-store-b.md`, [LOW]_

- where: crates/mindmount-server/src/store/idempotency.rs:18-20, 141-143; 24-26
- rule: none
- evidence: `REMEMBER_SQL ... ON CONFLICT (tenant_id, key) DO NOTHING` checks against all rows, while `RECALL_SQL` only reads `created_at > $6`.
- problem: Between `idempotency_retention_secs` and the next prune pass (up to `interval_secs`), reusing a key runs the operation, `remember` hits the conflict and rolls it back with `version_conflict`, and `or_replay`'s `recall` finds nothing (the row is past the cutoff). The client gets a 409 "idempotency key already used" with nothing to replay. The window is small, and well-behaved clients don't reuse keys.
- fix: Make `REMEMBER_SQL` `ON CONFLICT (tenant_id, key) DO UPDATE SET ... WHERE idempotency_keys.created_at <= $cutoff` (replace an expired row), or document that keys stay reserved until pruned.
- confidence: high

### B-43: Ingest swallows abort errors, and `finish` failures are never aborted

**Status:** fixed in wave 4 (0ad4eca): a failed abort is logged and the doc comment names the lifecycle rule as the backstop (`finish` consumes the writer, so a failed finish cannot be aborted); `it::ingest::a_failed_abort_is_logged`.

**Where now:** Ingest swallows abort errors; `finish` failures not aborted. `server/src/ingest.rs:150-154` (`let _ = upload.abort().await;` at `:151`, `upload.finish().await?` at `:154`), doc comment `:88-89`. `blobs/s3.rs:68-74`

**Verified 0e55cae:** OPEN, fix narrowed. `BlobUpload::finish(self: Box<Self>)` (and object_store's `WriteMultipart::finish`) consumes the writer, so aborting after a failed `finish` is not possible with this API. Fix: log the abort failure with `tracing::warn!`, and reword the doc comment to name the bucket's abort-incomplete-multipart lifecycle rule as the backstop for `finish` failure and cancellation. Size S.

_Source: first pass, `server-store-b.md`, [LOW]_

- where: crates/mindmount-server/src/ingest.rs:134-138
- rule: err-* (error swallowing)
- evidence:
  ```rust
  if let Err(error) = pumped.and_then(|()| verify_digest(&sha256, expected_sha256)) {
      let _ = upload.abort().await;
      return Err(error);
  }
  upload.finish().await?;
  ```
- problem: The doc comment says "aborted on every error path", but a failed `finish()` leaves the multipart upload open, and a failed `abort()` is dropped silently. The same is true when the handler future is cancelled, for example on client disconnect. The bucket's abort-incomplete-multipart lifecycle rule (README, `migrate --s3-lifecycle`) cleans these up after a day, so there is no lasting leak, but the failure is invisible in the logs.
- fix: `if let Err(e) = upload.abort().await { tracing::warn!(error = %e, "multipart abort failed; the bucket lifecycle rule will reap it") }`. Reword the doc comment to name the lifecycle rule as the backstop for `finish` failures and cancellation.
- confidence: high

### B-44: Uploads from writes that roll back stay in S3 for 24 h, including idempotent retries of large PUTs

**Status:** fixed in wave 4 (b5b075a): a refused write (4xx, including an idempotent replay) deletes its own upload, never after a 5xx; `it::files_write::the_upload_of_a_refused_write_is_deleted`, `it::files_write::a_replayed_large_put_deletes_its_own_upload`.

**Where now:** Uploads from rolled-back writes stay 24 h. `server/src/api/files.rs:142-176` `ingest_and_commit` (`commit_write(..).await?` at `:170` returns early; `orphaned_upload` at `:172-174` runs only on success). `store/write.rs:444-455` `delete_orphaned_upload`. Grace in `config.rs:565`

**Verified 0e55cae:** OPEN. Fix as written: on `Err(e)` with `!e.is_system_failure()` (`error.rs:214`), spawn `delete_orphaned_upload` for `Stored::Blob(key)`. This is safe because the key is per request (`BlobKey::for_new_blob`) and a 4xx means the transaction did not commit. Never on 5xx. Optional extra (M): `recall` before ingest for a keyed PUT, so a retry of a committed 5 GiB PUT does not re-upload. Size S.

_Source: first pass, `server-store-b.md`, [LOW]_

- where: crates/mindmount-server/src/api/files.rs:136-160 (ingest before `commit_write`), store/write.rs:272-288
- rule: none
- evidence: `ingest(...)` completes the object before `commit_write`. On any `Err` from `commit_write` (precondition, `forbidden`, or `remember` refusing a reused key), nothing deletes `Stored::Blob(key)`.
- problem: This matches the spec ("On rollback, the new object is left for the orphan-object sweep"). Still, a client that retries a 5 GiB PUT with the same `Idempotency-Key` re-uploads the whole body, then rolls back and gets the replay, and each attempt leaves up to 5 GiB of storage for a day. The same happens with repeated `If-Match` failures.
- fix (optional): When `commit_write` returns an error that is not `is_system_failure()` (so the transaction certainly did not commit), spawn `delete_orphaned_upload` for the uploaded key. Never do this on a system failure: a commit whose result was lost may have succeeded.
- confidence: high (behaviour); impact is cost only

### B-45: `set_var` SAFETY comments state the wrong invariant (test code)

**Status:** fixed in wave 2 (10dd7ac): the testkit comment states the real invariant and why it is accepted; the jwt test checks the `VarError` mapping (`secret_from_var`) without touching the process environment; tests `auth::jwt::tests::a_non_utf8_hs256_secret_is_rejected_without_echoing_it` and `auth::jwt::tests::an_unset_hs256_secret_env_is_named`.

**Where now:** `set_var` SAFETY comments state the wrong invariant. `testkit/src/lib.rs:118-125` `set_aws_credentials` (called from `env()` at `:71`). `server/src/auth/jwt.rs:699-700` (read back at `:386`)

**Verified 0e55cae:** OPEN. Minimum (S): state the true invariant (UB if any thread reads any env var concurrently; accepted in test code because ...). Better: pass credentials explicitly, but `S3BlobStore` uses `AmazonS3Builder::from_env()` (`blobs/s3.rs:32`), so that needs a test-only seam. Default: fix the comments now; inject the secret lookup for the jwt test only.

_Source: first pass, `workspace.md`, [LOW]_

- where: crates/mindmount-testkit/src/lib.rs:119-125; crates/mindmount-server/src/auth/jwt.rs:567-568
- rule: unsafe-safety-comment
- evidence:
  ```rust
  // SAFETY: called once, before any test spawns S3 clients that read these variables.
  unsafe { std::env::set_var("AWS_ACCESS_KEY_ID", AWS_TEST_CREDENTIAL); ... }
  ```
  ```rust
  // SAFETY: no other test reads or writes this variable.
  unsafe { std::env::set_var(ENV_NAME, OsStr::from_bytes(b"do-not-print-me-\xff")) };
  ```
- problem: `set_var` is unsafe because any concurrent `getenv` of *any* variable on another thread
  is UB on glibc, not just readers of the same name. `env()` is called from inside `#[tokio::test]`
  threads while the libtest harness runs other tests in parallel (which read env through
  reqwest/aws/tracing). Test-only, rare crash, so LOW; but the comment hides the real risk.
- fix: in testkit, pass credentials to the S3 client explicitly instead of via env, or set them from a
  `#[ctor]`-free single-threaded entry (not available in libtest), or at minimum document the true
  invariant. For the jwt test, read the secret through an injectable lookup instead of the process env.
- confidence: medium (UB is real per std docs; observed failure not reproduced)

### B-46: Unpinned toolchain with `-D warnings` and no `rust-version`

**Status:** fixed in wave 2 (45978ad): Rust 1.99.1 pinned in `rust-toolchain.toml`, CI, `Dockerfile` and `linux-check.sh`; `rust-version = "1.99"` in `[workspace.package]`; checked by `grep` and `cargo metadata`.

**Where now:** Unpinned toolchain, no `rust-version`. `rust-toolchain.toml` `channel = "stable"`. `.github/workflows/ci.yml:18` `dtolnay/rust-toolchain@stable`. `Dockerfile:4` and `docker/dev/linux-check.sh:15` `rust:1-bookworm`

**Verified 0e55cae:** OPEN. **Owner decision (2026-11-08):** pin 1.99.1 and set `rust-version = "1.99"`. Current stable seen: 1.99.1 (2026-10-13); 1.100 is due about mid-November. Recommended: pin 1.99.1 in `rust-toolchain.toml`, `Dockerfile`, `linux-check.sh` and CI; set `rust-version = "1.99"` in `[workspace.package]` (declare the pinned version; nothing tests an older compiler). Bump in its own PR. Size S.

_Source: first pass, `workspace.md`, [LOW]_

- where: rust-toolchain.toml (`channel = "stable"`), ci.yml (`dtolnay/rust-toolchain@stable`), Dockerfile:4 (`rust:1-bookworm`), docker/dev/linux-check.sh (`rust:1-bookworm`); no `rust-version` in `[workspace.package]`
- rule: proj-* (MSRV)
- evidence: `channel = "stable"` / `FROM rust:1-bookworm AS build`
- problem: each new stable release can add clippy lints, so an untouched `main` can go red overnight
  under `-D warnings`; local, CI and Docker builds may also use different compilers. Edition 2024
  plus let-chains (`if let ... && let ...`, crates/mindmount-cli/src/main.rs:85) need >= 1.88, which
  nothing declares.
- fix: pin `channel = "1.xx"` in rust-toolchain.toml, use the same in the Dockerfile tag, and set
  `rust-version = "1.xx"` in `[workspace.package]` (inherit with `rust-version.workspace = true`).
- confidence: high

### B-47: Server image runs as root; build context copies everything but `target`

**Status:** fixed in wave 2 (d5910bc): the server stage runs as `mindmount` (`USER 10001:10001`); `.dockerignore` keeps `.git`, `.claude`, `.agents`, `.superpowers`, `dev-keys`, `docs`, `docker/*/tests` and `**/.data` out of the context; the playground `keys` service runs as `0:0`; checked with `id -u`, a write probe, a listing of the build stage, a playground run and the mount e2e (Task 10).

**Where now:** Server image runs as root; broad build context. `Dockerfile:22-27` (server stage, no `USER`). `.dockerignore` is `target` only (the context also holds `.git`, `.superpowers`, `docs`, `.agents`, `.claude`, `dev-keys/`)

**Verified 0e55cae:** OPEN. Catch: the playground `keys` service (`docker/playground/docker-compose.yaml:40-44`) runs the server image to write keys into a bind mount, which a non-root user cannot write. Give that service `user: "0:0"`. The server only reads `/keys/issuer.pub`. Run the playground and mount-e2e once after the change. Extend `.dockerignore` as written, plus `**/.data`. Size S.

_Source: first pass, `workspace.md`, [LOW]_

- where: Dockerfile:22-27, .dockerignore
- rule: none
- evidence:
  ```dockerfile
  FROM debian:bookworm-slim AS server
  ...
  ENTRYPOINT ["mindmount"]
  ```
  `.dockerignore` contains only `target`.
- problem: `mindmount serve` needs no privileges but runs as uid 0, widening any RCE. `COPY . .` sends
  `.git`, `.claude`, `.agents`, `.superpowers`, `dev-keys/` (gitignored local issuer keys) and docs into
  the build stage: any doc edit busts the layer and recompiles from the `COPY`, and local secrets
  sit in the build cache (not in the final image, which copies only the binary).
- fix: add `RUN useradd -r -u 10001 mindmount` + `USER mindmount` to the `server` stage (the mount stage
  needs root/SYS_ADMIN, leave it); extend `.dockerignore` with `.git`, `.claude`, `.agents`,
  `.superpowers`, `dev-keys`, `docs`, `docker/*/tests`.
- confidence: high

### B-48: `aws-sdk-s3`/`aws-config` default features pull a second HTTP/TLS stack

**Status:** fixed in wave 2 (54e0750): `aws-sdk-s3` builds without its `rustls` default (keeping `default-https-client`; `aws-config` keeps its defaults), so rustls 0.21, hyper 0.14 and h2 0.3 leave the graph; test `it::local::migrate_installs_the_s3_lifecycle_rule`.

**Where now:** aws-sdk default features pull a second HTTP/TLS stack. `crates/mindmount-cli/Cargo.toml:13-14`, used only in `cli/src/lifecycle.rs:3-30`. `Cargo.lock` still has rustls 0.21.12 and 0.23.46, hyper 0.14.32 and 1.12.0

**Verified 0e55cae:** OPEN. Drop the "through `object_store`" option: it has no bucket-lifecycle API. Keep the feature trim (`default-features = false`, `rt-tokio`, `behavior-version-latest`, an HTTPS client feature on hyper 1 and rustls 0.23) and check `cargo tree -i rustls@0.21.12`. It needs a trial build; if no feature set removes the legacy stack, close as won't fix (it is not a bug). Size S-M.

_Source: first pass, `workspace.md`, [LOW]_

- where: crates/mindmount-cli/Cargo.toml (`aws-config = "1.13.0"`, `aws-sdk-s3 = "1.155.0"`), used only in crates/mindmount-cli/src/lifecycle.rs
- rule: perf-* / deps (compile time)
- evidence (`cargo tree -i rustls@0.21.12 -e features`): `aws-sdk-s3 feature "default-https-client"`
  -> `aws-smithy-http-client feature "rustls-aws-lc"` -> `hyper-rustls 0.24` -> `rustls 0.21`, `hyper 0.14`, `h2 0.3`, `http 0.2`.
- problem: the CLI (and so the server image) links hyper 0.14 + hyper 1, rustls 0.21 + 0.23, and both
  `ring` (sqlx `tls-rustls-ring-webpki`, rustls 0.21) and `aws-lc-rs` (object_store, reqwest, aws).
  Not a bug (checked: sqlx and reqwest both pass an explicit provider, so having both rustls
  provider features on does not panic), but it is build time, binary size and an old rustls line
  to track for advisories. Also the server's `ed25519-dalek 3` sits next to `ed25519-dalek 2`
  (via `jsonwebtoken`), and three `rand` majors (0.8, 0.9, 0.10).
- fix: the lifecycle rule is one S3 call; either do it through `object_store`/raw signed reqwest, or set
  `default-features = false` on aws crates with `features = ["rt-tokio", "behavior-version-latest", "default-https-client"]`
  and check which smithy feature still enables the legacy client. Optionally switch sqlx to
  `tls-rustls-aws-lc-rs` to drop `ring` once rustls 0.21 is gone.
- confidence: medium (the cleanest feature set needs a trial build)

### B-49: No `[workspace.dependencies]`; versions repeated per crate and already drifting

**Status:** fixed in wave 2 (cfb948c): the 20 crates.io dependencies shared by two or more crates take their version from `[workspace.dependencies]` (`uuid` unified on 1.29.0); `Cargo.lock` unchanged.

**Where now:** No `[workspace.dependencies]`; versions drift. `uuid = "1.28.0"` in `proto/Cargo.toml:15` and `server/Cargo.toml:44`; `"1.29.0"` in client `:15`, mount `:23`, testkit `:15`

**Verified 0e55cae:** OPEN, detail changed. The CLI no longer lists `uuid` (theme 1). tokio, sqlx, reqwest, serde, chrono, base64, sha2 and tracing repeat in 2-6 manifests, all equal today. Fix as written; keep per-crate features and the target-gated `fuser = "=0.18.0"` in the mount. Size S.

_Source: first pass, `workspace.md`, [LOW]_

- where: crates/mindmount-proto/Cargo.toml & crates/mindmount-server/Cargo.toml (`uuid = "1.28.0"`) vs client/mount/cli/testkit (`uuid = "1.29.0"`); tokio, serde, sqlx, reqwest, chrono, base64, sha2 repeated in 3-6 manifests
- rule: proj-workspace-deps
- evidence: `uuid = { version = "1.28.0", features = ["serde", "v4"] }` (proto, server) vs `uuid = { version = "1.29.0", features = ["v4"] }` (client)
- problem: harmless today (the lockfile resolves one version), but upgrades need N edits and drift
  is already visible; a forgotten bump of e.g. `sqlx` in testkit would produce two sqlx versions
  and a type mismatch at the testkit/server boundary.
- fix: move shared versions to `[workspace.dependencies]` and use `dep.workspace = true` (+ per-crate features).
- confidence: high

### B-50: CI builds without `--locked`

**Status:** fixed in wave 2 (ebf9e5d): the four CI cargo commands use `--locked`; checked by `grep` and a `--locked` clippy run.

**Where now:** CI builds without `--locked`. `.github/workflows/ci.yml:28,31,36,41` (four cargo commands). `linux-check.sh:17-19` and `Dockerfile:10` already use `--locked`

**Verified 0e55cae:** OPEN. Four commands, not three. Add `--locked` to all four; `cargo fmt` needs none. Size S.

_Source: first pass, `workspace.md`, [LOW]_

- where: .github/workflows/ci.yml:28,31,38
- rule: none
- evidence: `run: cargo clippy --all-targets -- -D warnings` / `run: cargo test --workspace`
- problem: Dockerfile and linux-check use `--locked`, CI does not, so a stale `Cargo.lock` passes CI
  (cargo silently updates it) and then fails the `--locked` Docker build in mount-e2e/production.
- fix: add `--locked` to the three cargo invocations.
- confidence: high

### B-51: `std::sync::Mutex` poisoning turns one panic into a dead mount

**Status:** closed by owner decision (2026-11-08): a poisoned lock means a bug and fails loudly; no `parking_lot`.

**Where now:** `std::sync::Mutex` poisoning wedges the mount. `mount/src/core/tables.rs:1-4` (policy comment), `Inodes::lock` `:22-24`, `Metadata::lock` `:36-38`, `HandleTable::lock` `:56-58`. About 32 `lock().unwrap()` sites remain outside it: `core/file_table.rs` 10, `content.rs` 5, `core/chunk_fetches.rs` 4, `core/write/release.rs` 2, `notify.rs` 2, `status.rs` 2, `prefetch.rs` 2, `locks.rs` 1, `core/prefetcher.rs` 1

**Verified 0e55cae:** OPEN-CHANGED, owner decision. Theme 3 wrote the policy into the code: a panic under a lock left the table half-changed, which is a bug, so the next `lock` panics too. Correction to the effect: tokio catches a panic in a request task and fuser answers `EIO`, so the mount does not go `ENOTCONN`; every later op that touches the poisoned table panics and answers `EIO`. Decide: keep the policy and close (the only fix is consistency: put the remaining tables behind the same per-table `lock()`), or reverse it with `parking_lot` or `PoisonError::into_inner`. Size S or S-M.

_Source: first pass, `workspace.md`, [LOW]_

- where: crates/mindmount-mount/src (104 `unwrap`/`expect` in non-test code, nearly all `.lock().unwrap()`, e.g. core/file_table.rs:86,110,127,158,169; core/mod.rs:218,258,275; core/dir.rs:104,186,219)
- rule: err-no-unwrap-prod / async-* (lock choice)
- evidence: `self.inner.meta.lock().unwrap().fresh(path).cloned()` (core/mod.rs:329)
- problem: a panic while any of these locks is held poisons it; every later FUSE op touching it
  panics too, so one bug becomes a fully wedged mountpoint (ENOTCONN for the workload) instead of
  one failed op. Cross-cutting, so noted here; the mount reviewers own whether any panic under a
  lock is reachable.
- fix: `lock().unwrap_or_else(PoisonError::into_inner)` via a small helper, or `parking_lot::Mutex`
  (no poisoning) if a dependency is acceptable.
- confidence: medium

## Grep results (for the coordinator)

- `unsafe`: 6 production/test sites. All production ones have SAFETY comments
  (mindmount-mount/src/runner.rs:36-37 getuid/getgid, :280-281 umount2; testkit atexit at lib.rs:84-85).
  Missing: crates/mindmount-mount/tests/write_memory.rs:17-28 (`unsafe impl GlobalAlloc`, trivially
  forwarding to `System`, correct). Wrong invariant: the two `set_var` sites above.
- `unwrap()`/`expect(` outside `#[cfg(test)]` and `tests/`: client 4, mount 104, server 15, testkit 20
  (test helper, fine). Server ones are lock poisoning (tenancy.rs, jwt.rs), startup
  (telemetry.rs:36-38, auth/dev.rs:18-23), and invariants (`HeaderValue::from_str(&uuid)`,
  `etag is ASCII`). One worth a look by the server reviewer: crates/mindmount-server/src/store/node.rs:131
  `FsPath::parse(&self.path).expect("stored paths are valid")` panics a request if a DB row ever
  holds a path the current parser rejects (e.g. after tightening path rules). Client ones are
  invariants (transport.rs:161,279,281).
- Blocking I/O in async: mount uses `std::fs` and `pread` for its local cache/buffers
  (content.rs, buffer.rs, core/read.rs) inside async core methods; that is a design choice for the
  mount reviewers. crates/mindmount-client/src/auth.rs:117-122 does `std::fs::metadata` and
  `read_to_string` on the token file inside the request path (small file, page-cache hit; LOW at most).
  No `std::thread::sleep` in non-test code.
- `println!`/`eprintln!` outside mindmount-cli: none. `todo!`/`unimplemented!`/`dbg!`: none.
- `cargo audit` / `cargo deny` / `cargo machete`: not installed, not run.

## Checked and fine

- Features are additive: `mindmount-proto` `openapi`/`sqlx` only add derives; `mindmount-cli`
  `mount` only adds a subcommand; `mindmount-mount` `test-seams` is enabled only via the
  self dev-dependency and gates counters/holds (`#[cfg(any(test, feature = "test-seams"))]`).
  `fuser` is target-gated to Linux and exact-pinned (`=0.18.0`) on purpose.
- No obviously unused dependencies (each `[dependencies]` entry is referenced in its crate's `src`).
- `[profile.dev] debug = false` is deliberate and documented.
- Two rustls crypto providers do not cause the "no process-level CryptoProvider" panic: verified
  sqlx-core 0.9 (`builder_with_provider(ring)`) and reqwest 0.13 (`get_default().unwrap_or_else(default)`).
- Cast lints in the server (`usize as i64` for LIMIT/counts, `i64 as u64` for `size_bytes`, retry
  `2u32.pow(retry as u32)` bounded by `MAX_RESOLVE_ATTEMPTS = 3`) are all bounded in practice.
- `unchecked_duration_subtraction` hits in own_change_log.rs and jwt.rs:675 are in tests, after
  adding a larger offset first.
- `significant_drop_tightening` / `if let` scrutinee lock (core/mod.rs:329) only extend a guard over
  an immediate `return`; no std guard is held across `.await` (it would not compile in Send futures).
- `future_not_send` only in the CLI, which runs on `#[tokio::main]` and never spawns those futures.
- Cargo.lock is committed; CI concurrency/cancel is set; mount-e2e pins pjdfstest/xfstests by commit/tag.

### H-1: Blob grace is counted from the last claim, not from when the blob lost its last reference, so in-flight downloads and presigned URLs can lose their object

**Where now:** `server/src/jobs.rs:31-45` (`LOCK_UNREFERENCED_SQL`, `DELETE_LOCKED_SQL`, both `b.last_used_at < cutoff`). `last_used_at` is written only by `claim_blob` (`store/blob_rows.rs:19`) and `touch_snapshot_blob` (`store/history.rs:537`). Presign TTL default 300 s (`config.rs:272`), grace default 3600 s, sweep every 300 s (`config.rs:563-565`)

**Verified 0e55cae:** OPEN, severity Medium. The code is unchanged by themes 2-3. The bug can fail an in-flight download or a presigned URL. It cannot delete a referenced blob: both SQL statements re-check `NOT EXISTS` against `nodes` and `snapshots`, and a fix that only deletes later cannot lose stored data. The risk of the fix above is different: a blob loses its last reference in many places (overwrite, file delete, folder delete, move over a file, batch write, edit, snapshot prune, link cascades), so a missed site is likely, and touching `last_used_at` in each writer adds blob row locks inside write transactions.

- Proposed design (mark then sweep, no writer changes): a migration `ALTER TABLE blobs ADD COLUMN unreferenced_since TIMESTAMPTZ` (nullable, no rewrite).
- In each sweep pass: set `unreferenced_since = now()` where it is NULL and the blob is unreferenced; clear it where the blob is referenced again; delete only where `unreferenced_since < cutoff AND last_used_at < cutoff` and the blob is still unreferenced (keep the re-check and `SKIP LOCKED`). `claim_blob` and `touch_snapshot_blob` also set it to NULL.
- The grace then counts from when the sweep first saw the blob unreferenced, at most one interval late. Add config validation `presign_ttl < unreferenced_grace`, and document that downloads longer than the grace are not protected.
- Rejected alternative: triggers on `nodes` and `snapshots`, which fire per row on a 1M-node folder delete and take blob row locks in writer transactions.
- Needs a migration and the owner's approval. Size M.

_Source: first pass, `server-store-b.md`_

- where: crates/mindmount-server/src/jobs.rs:26-39; store/blob_rows.rs:17-21 (`last_used_at` is set only by claim and restore)
- rule: none (lifecycle race)
- evidence:
  ```sql
  WHERE b.tenant_id = $1 AND b.last_used_at < $2
    AND NOT EXISTS (SELECT 1 FROM nodes n ...) AND NOT EXISTS (SELECT 1 FROM snapshots s ...)
  ```
  `rg last_used_at` finds it written only by `claim_blob` and `touch_snapshot_blob`. Overwrite and delete never touch it.
- problem: A blob written more than an hour ago has an old `last_used_at`. When a file is overwritten or deleted (snapshots off), its blob becomes unreferenced and can be swept by the very next job pass (default interval 300 s) with no grace at all. Readers resolve the object key in a read transaction that commits before streaming (`blob_object_key`, then `blobs.get` in api/files.rs:500), and `?redirect=presigned` hands out a 300 s URL. Scenario: an agent starts a 2 GiB download, another agent overwrites the file, the sweep deletes the object, and the download breaks partway (object_store's retry after an error re-requests the range and gets a 404). A presigned URL issued just before the overwrite also returns 404. The spec gives the one-hour grace exactly to protect readers, but the code measures it from the wrong moment.
- fix: Set `last_used_at = now()` on the old blob when a write replaces or deletes a node's (or snapshot's) blob reference. One `UPDATE blobs SET last_used_at = now() WHERE tenant_id=$1 AND sha256=$2` in `write_locked` for the previous `blob_sha256`, in `delete_file_locked`, and in snapshot pruning. Then the grace starts when the blob loses its last reference. Also keep `presign_ttl` below `unreferenced_grace` (config validation).
- confidence: medium (the race window needs a sweep to land during the read; the code path is certain)

### H-2: A link whose target is outside the mount root becomes an absolute symlink into the host filesystem

**Status:** fixed in wave 6 (1dceda1): `readlink` of an out-of-root link answers `[../…/].mindmount/outside-root/<target>`, which never resolves on the host; `attr::tests::link_text_outside_the_root_dangles_in_the_status_folder`, e2e `test_a_link_outside_the_root_dangles_in_the_status_folder`.

**Where now:** `mount/src/attr.rs:217-223` `link_text` (returns the target as is when it is not under the root). Used at `core/mod.rs:293` (`attr_of`) and `core/lookup.rs:146` (`readlink`). Test `attr.rs:259-265`. Spec `docs/specs/2026-10-24-mindmount-mount-design.md:409-415`

**Verified 0e55cae:** OPEN, owner decision. Only mounts with `--root` are affected: with root `/` every target is inside the root. The spec says the symlink is dangling, which is true only when that path does not exist on the host. Recommended default: a relative text that climbs to the mount root and into the status folder, `../../.mindmount/outside-root/<server path>`. Lookups below `.mindmount` answer `ENOENT` (`lookup.rs:24-28`), so it always dangles and the server path stays visible. Update the spec "Links", the README "Mount" section and the unit test. The e2e stack needs a mount with `--root`. Size S.

_Source: first pass, `mount-rest.md`_

- where: crates/mindmount-mount/src/attr.rs:208-213
- rule: none (security: path confusion)
- evidence:
  ```rust
  /// ... else the absolute server path (the symlink then dangles; spec "Links").
  pub fn link_text(link: &FsPath, target: &FsPath, root: &FsPath) -> String {
      if !target.is_same_or_descendant_of(root) {
          return target.as_str().to_owned();
  ```
- problem: the kernel resolves an absolute symlink against the reading process's root, not the server. A server link `/proj/notes -> /home/agent/.bashrc`, or a mount rooted at `/proj` with a link to `/tmp/x` or `/etc/...`, does not dangle on the mount host. It points at a real host file. An agent that writes to `mnt/notes` then overwrites a host file with its own privileges, and a read returns host data that looks like tenant content. Links are admin-managed on the server, so whoever can create links in a tenant can steer the mount host's writes outside the mount.
- fix: never emit an absolute target for an out-of-root link. Either answer `readlink` with a target that cannot resolve on the host (for example a relative path climbing into a reserved non-existent name such as `.mindmount/outside-root/<server path>`), or hide such links / give them `ENOENT` on readlink. Update the spec's "Links" section to match.
- confidence: medium (behaviour is certain; severity depends on who may create links)

### X-1: `FsPath::root().rebase(&root, &p("/z"))` returns the invalid path `/z/`

**Status:** fixed in wave 1 (10bf400): early return in `FsPath::rebase` when `self == from`; test `path::tests::the_root_rebased_from_itself_is_the_target`.

**Where now:** `crates/mindmount-proto/src/path.rs:194-205` `rebase`

**Verified 0e55cae:** OPEN, description accurate. When `self == from == root`, `rest` is `"/"` (non-empty), so the early `rest.is_empty()` return does not fire and the result is `/z/`. The tests at `path.rs:459-477` cover other cases but not `root.rebase(&root, &p("/z"))`. Fix: `if self == from { return to.clone(); }` at the top; `try_rebase` inherits it. Add that test. Size S. Latent.

### X-2: Read-batch can build a shown path over 4096 bytes

**Status:** fixed in wave 4 (e5348e8): `try_rebase` and skip; `it::batch::a_prefix_read_through_a_long_link_leaves_out_too_long_paths`.

**Where now:** `crates/mindmount-server/src/store/batch/read.rs:427` and `:493`

**Verified 0e55cae:** OPEN-CHANGED, only one of the two sites is a bug. `:493` (`shown`) goes into the item line and, for the last item, into `next_cursor`. `:427` is used only as the SQL bound `after`; it is never parsed or sent, so it is harmless. Fix at `:493`: `let Ok(shown) = row.node.path.try_rebase(&resolved.physical, prefix) else { continue };`. Paging is unaffected (`after` advances by the physical path at `:482`). `try_rebase` exists (`proto/src/path.rs:209-215`). Fix together with B-15 and B-41 (one skip policy).

### X-3: README "Development tokens" says a new tenant's root has no ACL entries

**Status:** fixed in wave 1 (ec1487b): the README now says the root grants `tenant:*` read and write.

**Where now:** `README.md:80`

**Verified 0e55cae:** OPEN, docs only. The claim is confirmed: `crates/mindmount-server/src/tenancy.rs:103` and `create` insert the root anchor plus `tenant:*` read and write. Fix: reword the README (the root grants `tenant:*` read and write to every token of the tenant; `acl set` restricts it) and check `docs/specs` for the same sentence. The playground README was not re-read. Size S.

### X-4: The mount panics with "No CA certificates were loaded"

**Where now:** `crates/mindmount-client/src/transport.rs:~182` (`.map_err(ClientError::Build)?`), `error.rs:15-17`. `cli/src/commands/mod.rs:105`, `cli/src/mount.rs:53`. `mount/src/errno.rs:130`

**Verified 0e55cae:** FIXED. `Client::new` returns a `Result` (theme 3), so there is no panic path from it. The message is "cannot build the HTTP client" with the reqwest source (not "building the HTTP client"). Bundling roots is not done (no webpki-roots feature on reqwest). Residual: reqwest's platform verifier may still panic lazily at connect time instead of at build; confirm in docker with a mount image without `ca-certificates`.

### X-5: Creating a file in a read-only folder behaves oddly

**Status:** fixed in wave 6 (11574e0): `create` and `mkdir` refuse with `EACCES` when the parent's fresh record says `can_write: false`; `it::write::a_create_in_a_read_only_folder_is_refused_at_once`.

**Where now:** `mount/src/attr.rs:96-105`, `core/write/open.rs:95-103`, `core/write/release.rs:73-76,117-124`, `core/namespace.rs:17-35`, `runner.rs:239`

**Verified 0e55cae:** OPEN. Explained by reading the code, not reproduced. A folder without `can_write` shows mode `0555` and the mount uses `default_permissions`, so a non-root caller gets `EACCES` from the kernel. Root bypasses the mode bits. A plain create is mount-local and sends no request, so it succeeds; the save at release gets 403, which is logged only in `.mindmount/errors`, and the pending create is detached.

- So `touch ro/x` exits 0 and the file then vanishes; `echo hi > ro/x` loses its data (bash ignores the flush error); `mkdir ro/d` succeeds locally. `O_EXCL` asks the server and gets `EACCES`.
- It is a bug: the answer is known before the create (the parent's record carries `can_write`), but it surfaces only at close, where programs ignore it.
- Fix: in plain `create` and `mkdir`, refuse with `EACCES` when the parent's record says `can_write == false` (no new request; a local parent counts as writable). Caveat: implicit folders from a subtree prefetch inherit `root_can_write` until a listing corrects them (`prefetch.rs:81-84`).
- Size S. Update the spec "Permissions and modes". Test in the core suite with a fake (the e2e stack runs in open mode). Repro in the playground as root: `as.sh admin acl set /secret user:bob=r`, mount as bob, `touch /mnt/bob/secret/x; echo $?; ls /mnt/bob/secret; cat /mnt/bob/.mindmount/errors`.

### X-6: `ftruncate` ctime is stale for about 1 s

**Where now:** no longer in `docker/mount-e2e/known-pjdfstest-failures.txt`: `ftruncate/00.t:15` passes (see "Large-file writes" below).

**Verified 0e55cae:** OPEN, cause not found by reading. By the code, the `setattr` reply and later `getattr` answers should already carry the new time (`write/mod.rs:147`, `core/mod.rs:414-422`, `adapter.rs:122`). One possible window: in `after_upload` (`core/write/upload.rs:222-244`), `mark_saved` clears `unsaved_change_at` before `remember_saved_change` and `put_own` run, so a `getattr` in between sees the old time, cached for 1 s. It has no await, so it probably does not explain a failure on every run. Next step: run `ftruncate/00.t` alone in mount-e2e with `RUST_LOG=debug` and log the `setattr` reply and every `getattr`. If the window is the cause, publish the saved change before clearing the unsaved time (S). A fix drops the baseline line.

**Wave 6 (reproduction):** not reproduced at `4962779`, so no code change. A throwaway mount-e2e stack (`-p mindmount-x6-repro`, `RUST_LOG=mindmount_mount=debug` on `mount-a`, temporary `debug!` lines, not committed, on the `lookup`, `create`, `open`, `setattr`, `getattr`, `flush` and `release` replies and in `after_upload`) ran `ftruncate/00.t` alone 25 times and the whole pjdfstest subset once in the suite's order, all in folders made by a server `put`. Test 15 passed in all 26 runs, and the subset showed no failure outside the baseline. The baseline entries that did not fail were `ftruncate/00.t:15`, `open/00.t:33` and `open/00.t:34`. The log shows the order: the `setattr` reply already carries the truncate's time as mtime (and so as ctime), for example 59.644 s against 58.617 s at create. `release` saves, and `after_upload` logs the same `changed_at`. Then the test's `stat` is answered by the kernel from the `setattr` reply's attributes: in all 29 truncates to 123 bytes in the log (the 26 runs of the ctime case, plus 3 from the subset's `truncate` scripts), the mount got no `getattr` for the file before its `unlink`. The `after_upload` window above (`mark_saved` before `remember_saved_change`) can only matter to a `getattr` that runs during the save, and none did. X-6 stays open with its baseline line until a full e2e run (or a reproduction elsewhere) shows test 15 failing or passing for good.

**Large-file writes (issue #57):** `ftruncate/00.t:15` passed in three full mount-e2e runs on `feat/large-file-writes`, so its baseline line (and the "times after truncate" reason) was removed. That work changed how a truncate is saved (a cut is a range delta onto the base, with no load), not the `setattr` reply or `getattr` times, so it is not known which change made it pass, or whether it never failed for good. X-6 is closed as passing; if test 15 fails again, reopen it here with the run's log.

### X-7: A folder kept as mount-local switches to the server listing only after a parent listing

**Status:** fixed in wave 6 (1f5df16): a lookup hit below local folders marks them as on the server; `it::dirs::a_local_folder_lists_another_mounts_files_after_a_lookup_inside`, `it::dirs::nested_local_folders_list_and_refuse_rmdir_after_a_lookup_inside`, e2e `test_a_local_folder_shows_another_mounts_files_once_one_is_looked_up`.

**Where now:** `mount/src/core/dir.rs:103-125` `folder_entries`, `:227-241` `adopt_local_folders_on_server`. `core/lookup.rs:20-37`. `core/mod.rs:382-395` `local_entry`. `core/namespace.rs:56-59`

**Verified 0e55cae:** OPEN, but documented behaviour: the spec (l.398-401) says that until the parent is listed, the folder's own listing shows only this mount's entries. It is a known limitation, not a regression. Example: mount A runs `mkdir d`; mount B runs `mkdir d` and `echo x > d/f`. On A, `ls d` shows nothing, `cat d/f` works, and `ls .` followed by `ls d` shows `f`.

- Worse: on A, `rmdir d` (origin `LocalFolder`) only forgets it locally and returns 0 although the server has `d/f`; the next `ls .` shows `d` again. Expected: `ENOTEMPTY`.
- Fix (S): on a lookup or `fetch_meta` hit for a path whose parent is a `LocalFolder`, call `inodes.mark_on_server(path)` (no new request). Optional: `rmdir` of a local folder older than `metadata_freshness` costs one `stat`. Update the spec sentence. E2e test in `test_two_mounts.py` as in the example. Severity Low.

### X-8: A create racing its folder's rename can land at the old path

**Status:** fixed in wave 6 (4962779): a rename gate (in-flight rename roots, `core/rename_gate.rs`) makes saves and creates below a path being renamed wait for it; `it::namespace::a_save_opened_during_a_folder_rename_lands_at_the_new_path`, `it::namespace::an_exclusive_create_during_a_folder_rename_lands_at_the_new_path`, deadlock guard `it::namespace::concurrent_renames_and_saves_never_deadlock`.

**Where now:** `mount/src/core/write/open.rs:35-45` (`path_of(parent)` resolved before `create_local` or `create_exclusive`, with no lock on the parent or the namespace). `core/namespace.rs:149-212`

**Verified 0e55cae:** OPEN. The Linux VFS does not lock a directory's own inode when it renames it, so `create` inside `from` runs concurrently. For a plain create the failure needs `path_of(parent)` before `apply_own_change` and `add_local` after it; the window is short, and the later upload is B-04's problem. For an exclusive create the `IfAbsent` PUT to `from/x` is in flight during the move, so the window is a full round trip, and a PUT that lands after the move re-creates `from/` on the server. Fix: the same mechanism as B-04 (`create` registers with, or waits on, the in-flight rename roots before resolving the parent's path). Size L together with B-04. Core test with a held move plus an `O_EXCL` create below `from`.
