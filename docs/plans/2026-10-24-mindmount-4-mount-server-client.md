# mindmount Mount, Plan 1 of 2 (Plan 4): Server and Client Changes — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the server and `mindmount-client` everything the FUSE mount (Plan 5) needs:
- reads pinned to a version (`If-Match` on `GET`/`HEAD`);
- idempotent retries (`Idempotency-Key` on `PUT`, append, `DELETE` and move);
- a condition on a move's target (`target_if_match`);
- an append operation that carries only the new bytes;
- resumable subtree reads (`read-batch` prefix mode with a cursor, an inline size cap, and links and anchors as entries);
- a client with timeouts, retries, a reloading token file, conditional and ranged reads, conditional idempotent writes and paged subtree reads.

**Architecture:**
- **Server.** Each feature is a small change on an existing path:
  - `If-Match` is checked where reads already compute their ETag.
  - Idempotency results live in a new tenant-partitioned table, written in the same transaction as the operation and looked up only when a retry fails.
  - Append streams the old content followed by the new bytes into the existing `ingest` and commits through `commit_write` with the caller's `If-Match`.
  - `read-batch` prefix mode gains a cursor and kind filter on its existing paged walk.
- **Client.** Every request goes through one `send` loop that applies the token, retries transient failures under a `RetryPolicy`, and reloads a token file after a `401`.

**Tech Stack:** As Plans 1–3 (Rust 2024, axum 0.8, sqlx 0.9, reqwest 0.13, testcontainers-modules 0.15). The client adds `tokio` (`time`) and `uuid`.

**Spec:** `docs/specs/2026-10-24-mindmount-mount-design.md` (section "Server and client changes"). The server spec, `docs/specs/2026-10-23-mindmount-server-design.md`, still governs everything this plan does not change.

**Prerequisites:** Plans 1–3 are complete (HEAD `78d4c5ea` or later). This plan uses:
- `files::{commit_write, write_locked, delete_file, check_existing_file, check_precondition, locked_version, read_inline_content, blob_object_key, delete_orphaned_upload, WriteRequest, WriteOutcome, Precondition}`;
- `moves::move_path`, `batch::{read_batch, read_prefix, fill_lines, Budget, Candidate}`;
- `audit::{RequestContext, record_change}`, `ingest::{ingest, IngestLimits}`;
- `access::{check_requested_path, link_target_visible, readable_carrier_ids, check_route}`;
- `api::headers::{precondition, text_header, json_header, entry_response, request_context}`;
- `jobs::{run_for_tenant, database_cutoff}`;
- the test harness (`TestApp`, `Actor`, `JwtIssuer`, `p`, `restrict`, `add_anchor`, `count`, `owner_sql`) and the suites `isolation.rs`, `concurrency.rs`, `openapi.rs`, `batch.rs`, `moves.rs`, `client.rs`.

## Global Constraints

Plans 1–3's constraints apply unchanged. The ones this plan leans on:
- **Index rule under row-level security.** An indexed column may only be compared to a literal, a `$n` parameter, or a column. Compute bounds and cutoffs first (as `jobs::database_cutoff` does) and bind them.
- **Reads use `tenant_read_tx`** and end with `rollback()`; writes use `tenant_tx`.
- **Concealment guiding rule.** Checks run in this order: the token's paths on the requested path (403), then traversed links (404), then the token's paths on the physical path (403), then the node's carrier or folder visibility (404 / 409). Only then come structural errors and preconditions. A new check (`If-Match`, `target_if_match`, append) never answers before access is settled, so a `412` never reveals something a `404` would hide.
- **The token's `paths` restriction applies to every path a response reveals**, including link targets in subtree reads.
- **Every new table** is hash-partitioned by `tenant_id` (32 partitions), has row-level security enabled with the `tenant_isolation` policy, and is granted to `mindmount_app`, as `0001_init.sql` does.
- **Every routed operation** gets a probe in `tests/isolation.rs` (the suite fails on an unprobed route) and an entry in `src/openapi.rs`; `tests/openapi.rs` counts operations.
- **Each task runs `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings`** before its commit.
- **Dependencies** are added with `cargo add`. **Commit after every task**, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Disk.** The workspace keeps the lean dev profile (`debug = "line-tables-only"`, dependencies without debug info). Do not change it. Docker must be running for the test suites (testcontainers).

Spec rules for this plan, verbatim:
- "**`If-Match` on `GET`.** A read (including ranged) with `If-Match` returns `412` when the file's ETag differs."
- "**`Idempotency-Key`** on `PUT`, append, `DELETE` and move. … When a request fails its precondition and a change with the same key and the same caller exists within a retention window (default 24 h), the server returns that change's result (status, ETag, metadata) instead of `412`. Keys are only looked up on that failure path."
- "**Move target condition.** `POST /v1/move` accepts `target_if_match`. With `overwrite: true` the target is replaced only if its ETag matches; with `overwrite: false` an existing target fails as today. A failed condition returns `412 version_conflict`. Checked inside the move's transaction, under its locks."
- "**Append.** `POST /v1/files/{*path}?append` with `If-Match` (required) and the new bytes as the body. … Same audit row, version bump, snapshot and size rules as `PUT`: the result is stored exactly as a `PUT` of the full content would be."
- "**Resumable subtree reads.** `read-batch` prefix mode accepts `cursor` … and `inline_max_bytes` … Links and anchors appear as entries under the existing concealment rules."
- Client: "Per-call timeout and transfer stall timeout; retries with backoff for reads and conditional writes. `Auth` can read a token file and reload it."

## Defaults

| Setting | Default |
|---|---|
| Client metadata-call timeout (stat, list, delete, move) | 10 s |
| Client connect timeout | 2 s |
| Client stall timeout (no bytes received) | 10 s |
| Client upload deadline | metadata timeout + length ÷ 1 MiB/s |
| Client retries | 3 attempts; delays 100 ms, 400 ms, 1.6 s |
| Idempotency retention (`jobs.idempotency_retention_secs`) | 86,400 s (24 h) |

## Recorded deviations from the spec text

These are decided here. All three, and the idempotency and move details decided during execution (replay keyed on caller, operation kind and paths; replay on `version_conflict`, `not_found` and `already_exists`; the access re-check before a replay; `target_if_match` without `overwrite` is `400`), are now reflected in the spec's "Server and client changes" (amended in Task 7).
1. **Where idempotency results live.** *(Now in the spec.)* The spec says the key is stored "on the operation's `changes` row". `changes` has no result version, so a replay could not rebuild the ETag a `PUT` answered. Results go to a new table, `idempotency_keys`, with the original status and JSON body, written in the operation's transaction. The behaviour the spec describes is unchanged.
2. **Links and anchors in prefix mode are opt-in.** *(Now in the spec.)* The flag is `include_links_and_anchors`, default `false`, so existing prefix readers keep getting files only. The client's `read_batch_page` always sets it.
3. **Stall timeout for uploads.** *(Now in the spec.)* reqwest has no write-progress timeout. As implemented, there is no global `read_timeout`: deadlines are per call. Content reads must get their headers within the stall timeout, and every buffered body chunk must arrive within it; an upload whose length is known gets a deadline of the metadata timeout plus its length at 1 MiB/s. A streamed upload of unknown length has no total deadline.

## File Structure

```
migrations/0004_idempotency_keys.sql                  # NEW: idempotency_keys table (partitioned, RLS)
crates/mindmount-proto/src/api.rs                      # MoveRequest.target_if_match; ReadBatchRequest cursor,
                                                      # inline_max_bytes, include_links_and_anchors;
                                                      # ReadBatchSummary.next_cursor
crates/mindmount-server/src/
├── api/
│   ├── files.rs                                      # If-Match on reads; append_file; idempotent PUT/DELETE
│   ├── headers.rs                                    # check_read_if_match
│   ├── idempotency.rs                                # NEW: idempotency_key(), or_replay()
│   ├── tree_ops.rs                                   # idempotent move, target_if_match parsing
│   ├── batch.rs                                      # (unchanged handler)
│   └── mod.rs                                        # POST /v1/files/{*path}
├── store/
│   ├── idempotency.rs                                # NEW: remember(), recall(), to_json()
│   ├── audit.rs                                      # RequestContext.idempotency_key
│   ├── files.rs                                      # remember in commit_write / delete_file
│   ├── moves.rs                                      # target condition; remember
│   └── batch.rs                                      # cursor, inline cap, links/anchors, next_cursor
├── config.rs                                         # JobsConfig.idempotency_retention_secs
├── jobs.rs                                           # prune_idempotency_keys
└── openapi.rs                                        # files::append_file
crates/mindmount-server/tests/
├── files_read.rs  idempotency.rs (NEW)  append.rs (NEW)  moves.rs  batch.rs
├── client.rs  concurrency.rs  isolation.rs  openapi.rs  jobs.rs
crates/mindmount-client/src/lib.rs                     # config, retries, token file, new methods
crates/mindmount-client/Cargo.toml                     # + tokio (time), uuid
apps/mindmount/README.md                               # API notes
```

---

### Task 1: Client foundation — config, timeouts, retries, token file

**Files:**
- Modify: `crates/mindmount-client/Cargo.toml`, `crates/mindmount-client/src/lib.rs`
- Test: `crates/mindmount-server/tests/client.rs`

**Interfaces:**
- Consumes: the existing `Client`, `Auth`, `ClientError`.
- Produces:
  - `pub struct RetryPolicy { pub attempts: u32, pub delays: Vec<Duration> }` (`Default`: 3 attempts; 100 ms, 400 ms, 1.6 s)
  - `pub struct ClientConfig { pub request_timeout: Duration, pub connect_timeout: Duration, pub stall_timeout: Duration, pub min_upload_bytes_per_sec: u64, pub retry: RetryPolicy }` (`Default`: 10 s, 2 s, 10 s, 1 MiB/s, default retry)
  - `Auth::TokenFile(PathBuf)` (new variant; `Bearer` and `Open` stay)
  - `Client::with_config(base_url: impl Into<String>, auth: Auth, config: ClientConfig) -> Client`; `Client::new` = `with_config(…, ClientConfig::default())`
  - `ClientError::{Timeout, TokenFile(std::io::Error), InvalidToken, MissingHeader(&'static str)}` (new variants; `Api`, `Http`, `Decode` stay); `ClientError::status(&self) -> Option<u16>`
  - Private, used by later tasks: `enum Retry { Yes, No }`; `struct Buffered { status: StatusCode, headers: HeaderMap, body: Bytes }` with `Buffered::checked(self) -> Result<Buffered>`; `Client::send_buffered(&self, builder: RequestBuilder, retry: Retry) -> Result<Buffered>` (every call that reads its whole response: JSON, NDJSON, `read`, ranged and conditional reads, deletes); `Client::send(&self, builder: RequestBuilder, retry: Retry) -> Result<Response>` (only for `read_response`, which hands the body stream to the caller); `Client::metadata_request(&self, method, path_and_query) -> RequestBuilder`, `Client::upload_timeout(&self, length: Option<u64>) -> Option<Duration>`.
- Rules:
  - Retries happen on connection errors, timeouts and `5xx`, never on `4xx`. The delays come from `RetryPolicy` (the last delay repeats).
  - **The retry boundary includes the response body** for every buffered call: a connection that drops or stalls after the headers, while the body is read, is retried exactly like one that failed before them. A retried write is the same request, so it carries the same `Idempotency-Key` (Task 6) and the server replays its first result. Only `read_response` (a stream handed to the caller) is not retried once its headers arrived.
  - A request body that cannot be cloned (a stream) is sent once.
  - `Auth::TokenFile`: the token is the trimmed file content. It is read on first use, read again whenever the file's modification time changes, and read again (forced) after a `401`, followed by one retry. The forced retry does not count as an attempt.
  - Metadata calls (`stat`, `list`, `delete`, `move_path`) get `request_timeout`. Transfers have no total deadline; `stall_timeout` is the client's `read_timeout`. An upload of known length gets `upload_timeout(length)`.
  - Reads (`read`, `read_response`, `stat`, `list`, `glob`, `grep`, `changes`) retry; `put`, `delete`, `move_path`, `edit`, `write_batch` do not.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-client && cargo add tokio --features time && cargo add uuid --features v4 && cd ../..
```

- [ ] **Step 2: Write the failing tests**

Append to `crates/mindmount-server/tests/client.rs` (keep the existing tests; extend the `use` lines as shown):

```rust
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mindmount_client::{ClientConfig, RetryPolicy};
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use common::ADMIN_SCOPES;

type Responder = Arc<dyn Fn(usize, &HeaderMap) -> (StatusCode, String) + Send + Sync>;

/// A local server that records each request's `authorization` header and answers the
/// n-th request (0-based) with `respond(n, headers)`. Returns its URL and the recorded headers.
async fn stub(
    respond: impl Fn(usize, &HeaderMap) -> (StatusCode, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let respond: Responder = Arc::new(respond);
    let recorded = seen.clone();
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let respond = respond.clone();
        let recorded = recorded.clone();
        async move {
            let auth = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let index = {
                let mut seen = recorded.lock().unwrap();
                seen.push(auth);
                seen.len() - 1
            };
            respond(index, &headers)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn open_auth() -> Auth {
    Auth::Open {
        tenant: "t".into(),
        principal: None,
        groups: vec![],
        scope: None,
    }
}

fn fast_config(attempts: u32) -> ClientConfig {
    ClientConfig {
        retry: RetryPolicy {
            attempts,
            delays: vec![Duration::from_millis(1)],
        },
        ..ClientConfig::default()
    }
}

fn unavailable() -> (StatusCode, String) {
    (StatusCode::SERVICE_UNAVAILABLE, String::new())
}

#[tokio::test]
async fn reads_retry_transient_failures() {
    let (url, seen) = stub(|n, _| {
        if n < 2 {
            unavailable()
        } else {
            (StatusCode::OK, "ok".into())
        }
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(3));
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"ok");
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn reads_give_up_after_the_attempt_limit() {
    let (url, seen) = stub(|_, _| unavailable()).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3));
    let error = fs.read(&p("/a")).await.unwrap_err();
    assert_eq!(error.status(), Some(503));
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn client_errors_are_not_retried() {
    let (url, seen) = stub(|_, _| (StatusCode::NOT_FOUND, String::new())).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3));
    assert_eq!(fs.read(&p("/a")).await.unwrap_err().status(), Some(404));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn unconditional_writes_are_not_retried() {
    let (url, seen) = stub(|_, _| unavailable()).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3));
    assert_eq!(
        fs.put(&p("/a"), "x", None).await.unwrap_err().status(),
        Some(503)
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_slow_metadata_call_times_out() {
    let app = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        "late"
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = ClientConfig {
        request_timeout: Duration::from_millis(100),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config);
    let started = std::time::Instant::now();
    let error = fs.stat(&p("/a")).await.unwrap_err();
    assert!(matches!(error, ClientError::Timeout), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
}

fn token_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("mindmount-token-{}", uuid::Uuid::new_v4()))
}

#[tokio::test]
async fn a_changed_token_file_is_read_again() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    let file = token_path();
    let valid = issuer.token(&app.tenant, "agent", ADMIN_SCOPES, None);
    std::fs::write(&file, &valid).unwrap();
    let fs = Client::new(app.base_url.clone(), Auth::TokenFile(file.clone()));
    fs.stat(&p("/")).await.unwrap();

    std::fs::write(&file, "not-a-token").unwrap();
    assert_eq!(fs.stat(&p("/")).await.unwrap_err().status(), Some(401));

    std::fs::write(&file, format!("{valid}\n")).unwrap();
    fs.stat(&p("/")).await.unwrap();
    std::fs::remove_file(&file).unwrap();
}

#[tokio::test]
async fn a_401_reads_the_token_file_again_and_retries_once() {
    let (url, seen) = stub(|_, headers| {
        match headers.get("authorization").and_then(|v| v.to_str().ok()) {
            Some("Bearer new") => (StatusCode::OK, "ok".into()),
            _ => (StatusCode::UNAUTHORIZED, String::new()),
        }
    })
    .await;
    let file = token_path();
    std::fs::write(&file, "old").unwrap();
    let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    let fs = Client::with_config(url, Auth::TokenFile(file.clone()), fast_config(1));

    assert_eq!(fs.read(&p("/a")).await.unwrap_err().status(), Some(401));
    assert_eq!(*seen.lock().unwrap(), ["Bearer old", "Bearer old"]);

    // Same modification time: only the 401 can make the client read the file again.
    std::fs::write(&file, "new").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"ok");
    assert_eq!(
        *seen.lock().unwrap(),
        ["Bearer old", "Bearer old", "Bearer old", "Bearer new"]
    );
    std::fs::remove_file(&file).unwrap();
}

/// How a broken connection fails after sending the response headers.
#[derive(Debug, Clone, Copy)]
enum Break {
    /// Close the connection: the body never arrives.
    Cut,
    /// Send nothing more: the body stalls.
    Stall,
}

/// A raw HTTP server. Each connection gets the headers of a `200` with a 5-byte body; the
/// first `broken` connections then break as `how` says, later ones send `hello`. Returns
/// the URL and the number of connections served.
async fn breaks_after_headers(broken: usize, how: Break) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut request = vec![0u8; 64 * 1024];
                let _ = socket.read(&mut request).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\n\
                            content-length: 5\r\nconnection: close\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
                if index < broken {
                    if let Break::Stall = how {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    return;
                }
                let _ = socket.write_all(b"hello").await;
            });
        }
    });
    (url, served)
}

#[tokio::test]
async fn a_body_cut_off_after_the_headers_is_retried() {
    let (url, served) = breaks_after_headers(2, Break::Cut).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3));
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"hello");
    assert_eq!(served.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_body_that_stalls_after_the_headers_is_retried() {
    let (url, served) = breaks_after_headers(1, Break::Stall).await;
    let config = ClientConfig {
        stall_timeout: Duration::from_millis(200),
        ..fast_config(2)
    };
    let fs = Client::with_config(url, open_auth(), config);
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"hello");
    assert_eq!(served.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_unconditional_write_is_not_retried_after_a_cut_body() {
    let (url, served) = breaks_after_headers(1, Break::Cut).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3));
    assert!(fs.put(&p("/a"), "x", None).await.is_err());
    assert_eq!(served.load(Ordering::SeqCst), 1);
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test client`
Expected: compile errors: `ClientConfig`, `RetryPolicy`, `Client::with_config`, `Auth::TokenFile`, `ClientError::Timeout` and `ClientError::status` do not exist.

- [ ] **Step 4: Implement**

Replace the top of `crates/mindmount-client/src/lib.rs`, from the `use` lines through the end of `impl ClientError`, with:

```rust
//! HTTP client for mindmount. Paths are percent-encoded once, per segment, from the
//! unencoded `FsPath`; errors are the server's JSON `ApiError` body.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use mindmount_proto::api::{
    ChangesResponse, EditRequest, GlobRequest, GlobResponse, GrepLine, GrepRequest, MoveRequest,
    MoveResponse, WriteBatchItem, WriteBatchRequest, WriteBatchResponse,
};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse};
use bytes::Bytes;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;

/// Re-exported so callers can build streaming request bodies without their own reqwest dependency.
pub use reqwest;

const TENANT_HEADER: &str = "x-mindmount-tenant";
const PRINCIPAL_HEADER: &str = "x-mindmount-principal";
const GROUPS_HEADER: &str = "x-mindmount-groups";
const SCOPE_HEADER: &str = "x-mindmount-scope";

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(10);
/// An upload of known length may take `request_timeout` plus its length at this rate.
const DEFAULT_MIN_UPLOAD_BYTES_PER_SEC: u64 = 1024 * 1024;
const DEFAULT_RETRY_ATTEMPTS: u32 = 3;
const DEFAULT_RETRY_DELAYS_MS: [u64; 3] = [100, 400, 1_600];

/// How often, and after which pauses, a retryable request is sent again.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Total attempts, the first one included.
    pub attempts: u32,
    /// The pause before each retry; the last one repeats.
    pub delays: Vec<Duration>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_RETRY_ATTEMPTS,
            delays: DEFAULT_RETRY_DELAYS_MS
                .iter()
                .map(|ms| Duration::from_millis(*ms))
                .collect(),
        }
    }
}

impl RetryPolicy {
    /// The pause before retry number `retry` (1 for the first retry).
    fn delay_before(&self, retry: u32) -> Duration {
        let index = usize::try_from(retry.saturating_sub(1)).unwrap_or(usize::MAX);
        self.delays
            .get(index)
            .or(self.delays.last())
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Total deadline of a metadata call (stat, list, delete, move).
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
    /// A response that delivers no bytes for this long fails.
    pub stall_timeout: Duration,
    /// Sets an upload's deadline: `request_timeout` plus its length at this rate.
    pub min_upload_bytes_per_sec: u64,
    pub retry: RetryPolicy,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            min_upload_bytes_per_sec: DEFAULT_MIN_UPLOAD_BYTES_PER_SEC,
            retry: RetryPolicy::default(),
        }
    }
}

#[derive(Clone)]
pub enum Auth {
    Bearer(String),
    /// A JWT read from this file: again when the file changes, and after a `401`.
    TokenFile(PathBuf),
    /// Open mode (`MINDMOUNT_AUTH_MODE=none`). Without a principal the server treats the caller as root.
    Open {
        tenant: String,
        principal: Option<String>,
        groups: Vec<String>,
        scope: Option<String>,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::TokenFile(path) => f.debug_tuple("TokenFile").field(path).finish(),
            Self::Open {
                tenant,
                principal,
                groups,
                scope,
            } => f
                .debug_struct("Open")
                .field("tenant", tenant)
                .field("principal", principal)
                .field("groups", groups)
                .field("scope", scope)
                .finish(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("mindmount returned {status}: {}", error.as_ref().map_or("(no error body)", |e| e.message.as_str()))]
    Api {
        status: u16,
        error: Option<ApiError>,
    },
    #[error("request timed out")]
    Timeout,
    #[error(transparent)]
    Http(reqwest::Error),
    /// A line of a streamed (NDJSON) response that is not the expected JSON.
    #[error("malformed NDJSON line: {0}")]
    Decode(#[source] serde_json::Error),
    #[error("cannot read the token file: {0}")]
    TokenFile(#[source] std::io::Error),
    #[error("the token file does not hold a valid header value")]
    InvalidToken,
    #[error("the response has no {0} header")]
    MissingHeader(&'static str),
}

impl From<reqwest::Error> for ClientError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Http(error)
        }
    }
}

impl ClientError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Api {
                error: Some(error), ..
            } => Some(error.code),
            _ => None,
        }
    }

    /// The HTTP status of a server error response.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// Whether a request should be sent again after a transient failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Yes,
    No,
}

/// The token last read from an `Auth::TokenFile`, and the file time it was read at.
#[derive(Default)]
struct CachedToken {
    token: String,
    modified: Option<SystemTime>,
}

struct TokenFile {
    path: PathBuf,
    cached: Mutex<CachedToken>,
}

impl std::fmt::Debug for TokenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenFile").field("path", &self.path).finish()
    }
}

impl TokenFile {
    /// The current token: read again when the file changed, or always when `force`. The file
    /// is a few hundred bytes, so the blocking read stays short.
    fn current(&self, force: bool) -> Result<String> {
        let modified = std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .map_err(ClientError::TokenFile)?;
        let mut cached = self.cached.lock().expect("token cache lock");
        if force || cached.modified != Some(modified) {
            let token = std::fs::read_to_string(&self.path).map_err(ClientError::TokenFile)?;
            *cached = CachedToken {
                token: token.trim().to_owned(),
                modified: Some(modified),
            };
        }
        Ok(cached.token.clone())
    }
}

/// A whole response, read inside the attempt that produced it.
struct Buffered {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Buffered {
    fn checked(self) -> Result<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        Err(ClientError::Api {
            status: self.status.as_u16(),
            error: serde_json::from_slice(&self.body).ok(),
        })
    }
}

/// What one attempt produced, as far as retrying is concerned.
trait Answer {
    fn status(&self) -> StatusCode;
}

impl Answer for Response {
    fn status(&self) -> StatusCode {
        Response::status(self)
    }
}

impl Answer for Buffered {
    fn status(&self) -> StatusCode {
        self.status
    }
}

fn is_transient<T: Answer>(outcome: &std::result::Result<T, reqwest::Error>) -> bool {
    match outcome {
        Ok(answer) => answer.status().is_server_error(),
        // Refused or reset, timed out (including a body that stalled past `read_timeout`), or
        // a body cut off after the headers.
        Err(error) => {
            error.is_connect()
                || error.is_timeout()
                || error.is_request()
                || error.is_body()
                || error.is_decode()
        }
    }
}
```

Also add `use std::future::Future;` and `use reqwest::header::HeaderMap;` (next to `AUTHORIZATION, HeaderValue`) to the imports above.

Replace the `Client` struct, `Client::new`, `Client::request` and the private helpers `checked`, `json`, `ndjson` with:

```rust
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    auth: Auth,
    token_file: Option<Arc<TokenFile>>,
    config: ClientConfig,
}

impl Client {
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Self {
        Self::with_config(base_url, auth, ClientConfig::default())
    }

    pub fn with_config(base_url: impl Into<String>, auth: Auth, config: ClientConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.stall_timeout)
            .build()
            .expect("the HTTP client builds with default TLS settings");
        let token_file = match &auth {
            Auth::TokenFile(path) => Some(Arc::new(TokenFile {
                path: path.clone(),
                cached: Mutex::new(CachedToken::default()),
            })),
            _ => None,
        };
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            auth,
            token_file,
            config,
        }
    }

    fn request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        let builder = self
            .http
            .request(method, format!("{}{}", self.base_url, path_and_query));
        match &self.auth {
            Auth::Bearer(token) => builder.bearer_auth(token),
            // `send` sets the header, so that every attempt carries the current token.
            Auth::TokenFile(_) => builder,
            Auth::Open {
                tenant,
                principal,
                groups,
                scope,
            } => {
                let mut builder = builder.header(TENANT_HEADER, tenant);
                if let Some(principal) = principal {
                    builder = builder.header(PRINCIPAL_HEADER, principal);
                }
                if !groups.is_empty() {
                    builder = builder.header(GROUPS_HEADER, groups.join(","));
                }
                if let Some(scope) = scope {
                    builder = builder.header(SCOPE_HEADER, scope);
                }
                builder
            }
        }
    }

    /// A request for a metadata call, bounded by `request_timeout`.
    fn metadata_request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        self.request(method, path_and_query)
            .timeout(self.config.request_timeout)
    }

    /// The deadline for an upload of `length` bytes; none when the length is unknown.
    fn upload_timeout(&self, length: Option<u64>) -> Option<Duration> {
        let rate = self.config.min_upload_bytes_per_sec.max(1);
        length.map(|length| self.config.request_timeout + Duration::from_secs(length / rate))
    }

    /// Sends `builder` and reads the whole response inside each attempt: a connection that
    /// drops or stalls after the headers is retried like one that failed before them. A
    /// retried write is the same request, with the same `Idempotency-Key`.
    async fn send_buffered(&self, builder: RequestBuilder, retry: Retry) -> Result<Buffered> {
        self.attempts(builder, retry, |response: Response| async move {
            let status = response.status();
            let headers = response.headers().clone();
            let body = response.bytes().await?;
            Ok(Buffered { status, headers, body })
        })
        .await
    }

    /// Returns once the headers arrive; the body stream is the caller's and is not retried.
    /// Only for `read_response`.
    async fn send(&self, builder: RequestBuilder, retry: Retry) -> Result<Response> {
        self.attempts(builder, retry, |response: Response| async move { Ok(response) })
            .await
    }

    /// The attempt loop: `finish` turns a response into the caller's answer within the
    /// attempt, so its failures are retried too. Retries transient failures when `retry`
    /// allows and the body can be sent again, and reads the token file again once after a
    /// `401`.
    async fn attempts<T, F, Fut>(&self, builder: RequestBuilder, retry: Retry, finish: F) -> Result<T>
    where
        T: Answer,
        F: Fn(Response) -> Fut,
        Fut: Future<Output = std::result::Result<T, reqwest::Error>>,
    {
        let mut pending = Some(builder.build()?);
        let replayable = pending
            .as_ref()
            .is_some_and(|request| request.try_clone().is_some());
        let attempts = match (retry, replayable) {
            (Retry::Yes, true) => self.config.retry.attempts.max(1),
            _ => 1,
        };
        let mut attempt = 1;
        let mut reloaded_token = false;
        let mut force_reload = false;
        loop {
            let mut request = match (replayable, pending.as_ref()) {
                (true, Some(original)) => original.try_clone().expect("checked as replayable"),
                // A body that cannot be cloned is sent exactly once.
                _ => pending.take().expect("a one-shot request is sent once"),
            };
            if let Some(file) = &self.token_file {
                let token = file.current(force_reload)?;
                let value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| ClientError::InvalidToken)?;
                request.headers_mut().insert(AUTHORIZATION, value);
            }
            force_reload = false;
            let outcome = match self.http.execute(request).await {
                Ok(response)
                    if response.status() == StatusCode::UNAUTHORIZED
                        && self.token_file.is_some()
                        && replayable
                        && !reloaded_token =>
                {
                    reloaded_token = true;
                    force_reload = true;
                    continue;
                }
                Ok(response) => finish(response).await,
                Err(error) => Err(error),
            };
            if attempt < attempts && is_transient(&outcome) {
                tokio::time::sleep(self.config.retry.delay_before(attempt)).await;
                attempt += 1;
                continue;
            }
            return outcome.map_err(ClientError::from);
        }
    }

    async fn checked(response: Response) -> Result<Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        Err(ClientError::Api {
            status,
            error: response.json().await.ok(),
        })
    }

    async fn json<T: DeserializeOwned>(&self, builder: RequestBuilder, retry: Retry) -> Result<T> {
        let answer = self.send_buffered(builder, retry).await?.checked()?;
        serde_json::from_slice(&answer.body).map_err(ClientError::Decode)
    }

    async fn ndjson<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        retry: Retry,
    ) -> Result<Vec<T>> {
        let answer = self.send_buffered(builder, retry).await?.checked()?;
        parse_ndjson(&String::from_utf8_lossy(&answer.body))
    }
```

(`checked(response)` stays for `read_response`, the one streaming call.)

Then route the existing public methods through `send`, keeping their signatures:

```rust
    /// Uploads `body`; pass `Body::wrap_stream` to upload without buffering the file.
    pub async fn put(
        &self,
        path: &FsPath,
        body: impl Into<reqwest::Body>,
        content_type: Option<&str>,
    ) -> Result<EntryMeta> {
        let body: reqwest::Body = body.into();
        let length = body.as_bytes().map(|bytes| bytes.len() as u64);
        let mut builder = self.request(Method::PUT, &Self::file_url(path)).body(body);
        if let Some(content_type) = content_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        if let Some(timeout) = self.upload_timeout(length) {
            builder = builder.timeout(timeout);
        }
        self.json(builder, Retry::No).await
    }

    /// The checked response, for streaming a file with `bytes_stream()`.
    pub async fn read_response(&self, path: &FsPath) -> Result<Response> {
        Self::checked(
            self.send(self.request(Method::GET, &Self::file_url(path)), Retry::Yes)
                .await?,
        )
        .await
    }

    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        let builder = self
            .metadata_request(Method::GET, "/v1/stat")
            .query(&[("path", path.as_str())]);
        self.json(builder, Retry::Yes).await
    }

    pub async fn list(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let mut query = vec![("path", path.as_str().to_owned())];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let builder = self.metadata_request(Method::GET, "/v1/list").query(&query);
        self.json(builder, Retry::Yes).await
    }

    pub async fn delete(&self, path: &FsPath) -> Result<()> {
        let builder = self.metadata_request(Method::DELETE, &Self::file_url(path));
        self.send_buffered(builder, Retry::No).await?.checked()?;
        Ok(())
    }

    /// The whole file. Read inside the retry boundary: a body cut off mid-way is retried.
    pub async fn read(&self, path: &FsPath) -> Result<Bytes> {
        let builder = self.request(Method::GET, &Self::file_url(path));
        Ok(self.send_buffered(builder, Retry::Yes).await?.checked()?.body)
    }

    pub async fn move_path(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
    ) -> Result<MoveResponse> {
        let body = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
        };
        let builder = self.metadata_request(Method::POST, "/v1/move").json(&body);
        self.json(builder, Retry::No).await
    }

    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta> {
        self.json(self.request(Method::POST, "/v1/edit").json(request), Retry::No)
            .await
    }

    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        self.json(self.request(Method::POST, "/v1/glob").json(request), Retry::Yes)
            .await
    }

    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        self.ndjson(self.request(Method::POST, "/v1/grep").json(request), Retry::Yes)
            .await
    }
```

`changes` and `write_batch` keep their bodies but end with `self.json(builder, Retry::Yes)` and `self.json(builder, Retry::No)` respectively; `list_all` is unchanged; `read` is replaced as above (it no longer goes through `read_response`). The `MoveRequest` literal in `move_path` gains `target_if_match: None` in Task 4.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test client && cargo test -p mindmount-client`
Expected: PASS (the existing client tests and the ten new ones).

- [ ] **Step 6: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-client crates/mindmount-server/tests/client.rs Cargo.lock
git commit -m "feat(mindmount): client timeouts, retries and a reloading token file

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: `If-Match` on reads; conditional and ranged client reads

**Files:**
- Modify: `crates/mindmount-server/src/api/headers.rs`, `crates/mindmount-server/src/api/files.rs`
- Modify: `crates/mindmount-client/src/lib.rs`
- Test: `crates/mindmount-server/tests/files_read.rs`, `tests/client.rs`, `tests/isolation.rs`

**Interfaces:**
- Consumes: `load_live_read`, `load_snapshot_read`, `not_modified` (files.rs); Task 1's `send`, `Retry`.
- Produces:
  - `api::headers::check_read_if_match(headers: &HeaderMap, tag: &str) -> AppResult<()>`
  - Client: `pub enum Fetched { NotModified, Content { bytes: Bytes, etag: String } }` (derives `Debug`)
  - `Client::get_if_changed(&self, path: &FsPath, if_none_match: Option<&str>) -> Result<Fetched>`
  - `Client::read_range(&self, path: &FsPath, range: std::ops::Range<u64>, if_match: &str) -> Result<Bytes>`
- Rules:
  - `If-Match` is checked after access (so a hidden file stays `404`) and before `If-None-Match` (RFC 9110). `*` and the current tag pass; a comma-separated list passes if any member matches.
  - `HEAD` and snapshot reads (`?at_change=`) honour it the same way, against their own tag.
  - `read_range` asks for `bytes=start-(end-1)`. A `200` (the server ignores a range that starts past the end) is cut to the range locally; an empty range returns no bytes without a request.

- [ ] **Step 1: Write the failing server tests**

Append to `crates/mindmount-server/tests/files_read.rs` (add `use mindmount_proto::error::ApiError;` and `use common::restrict;` if missing):

```rust
fn etag_header(response: &reqwest::Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_owned()
}

async fn read_with(
    app: &TestApp,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
) -> reqwest::Response {
    let mut builder = app.root().request(method, &Actor::file_url(path));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.send().await.unwrap()
}

#[tokio::test]
async fn if_match_on_a_read_serves_only_the_version_it_names() {
    let app = TestApp::spawn().await;
    let etag = etag_header(&app.root().put_text("/r.md", "0123456789").await);

    let current = read_with(&app, Method::GET, "/r.md", &[("if-match", &etag)]).await;
    assert_eq!(current.status(), 200);
    let any = read_with(&app, Method::GET, "/r.md", &[("if-match", "*")]).await;
    assert_eq!(any.status(), 200);
    let ranged = read_with(
        &app,
        Method::GET,
        "/r.md",
        &[("if-match", &etag), ("range", "bytes=2-4")],
    )
    .await;
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.text().await.unwrap(), "234");

    app.root().put_text("/r.md", "changed").await;
    for headers in [
        vec![("if-match", etag.as_str())],
        vec![("if-match", etag.as_str()), ("range", "bytes=0-1")],
    ] {
        let stale = read_with(&app, Method::GET, "/r.md", &headers).await;
        assert_eq!(stale.status(), 412, "{headers:?}");
        let error: ApiError = stale.json().await.unwrap();
        assert_eq!(error.code, ErrorCode::VersionConflict);
    }
    let stale_head = read_with(&app, Method::HEAD, "/r.md", &[("if-match", &etag)]).await;
    assert_eq!(stale_head.status(), 412);
}

#[tokio::test]
async fn if_match_on_a_missing_or_hidden_file_answers_like_without_it() {
    let app = TestApp::spawn().await;
    let stale = "\"00000000-0000-0000-0000-000000000000:1\"";
    let missing = read_with(&app, Method::GET, "/nope.md", &[("if-match", stale)]).await;
    assert_eq!(missing.status(), 404);

    app.root().put_text("/private/s.md", "x").await;
    restrict(&app, "/private", "bob").await;
    let hidden = app
        .user("alice")
        .request(Method::GET, &Actor::file_url("/private/s.md"))
        .header("if-match", stale)
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), 404);
}
```

In `tests/isolation.rs`, `probe_reads_and_mutations`, after the `HEAD {path}` assertion inside the first loop, add:

```rust
        assert_eq!(
            status_of(b.file(Method::GET, path).header("if-match", "*")).await,
            404,
            "GET {path} with If-Match"
        );
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test files_read if_match`
Expected: FAIL: stale `If-Match` returns `200`/`206`, not `412`.

- [ ] **Step 3: Implement the server check**

In `src/api/headers.rs`:

```rust
/// RFC 9110 `If-Match` on a read: absent, `*`, or a list naming `tag` passes; anything else
/// is `412`. Callers run it after access checks, so a hidden file still answers `404`.
pub fn check_read_if_match(headers: &HeaderMap, tag: &str) -> AppResult<()> {
    let Some(value) = text_header(headers, header::IF_MATCH.as_str())? else {
        return Ok(());
    };
    let matches = value
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == ANY_ETAG || candidate == tag);
    if matches {
        Ok(())
    } else {
        Err(AppError::version_conflict("file changed since it was read"))
    }
}
```

In `src/api/files.rs`, import it and call it first in both loaders, right after `tag` is computed:

```rust
    let tag = etag(node.id, node.version);
    check_read_if_match(request.headers, &tag)?;
    if let Some(response) = not_modified(request.headers, &tag) {
```

```rust
    let tag = format!("\"{}:c{change_id}\"", node.id);
    check_read_if_match(request.headers, &tag)?;
    if let Some(response) = not_modified(request.headers, &tag) {
```

Extend the `#[utoipa::path]` of `get_file` and `head_file`: add the parameter `("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise")` and the response `(status = 412, body = mindmount_proto::error::ApiError)`.

- [ ] **Step 4: Write the failing client test**

Append to `tests/client.rs` (add `use mindmount_client::Fetched;`):

```rust
#[tokio::test]
async fn conditional_and_ranged_reads() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let etag = fs
        .put(&p("/c.txt"), "0123456789", None)
        .await
        .unwrap()
        .etag
        .unwrap();

    let unchanged = fs.get_if_changed(&p("/c.txt"), Some(&etag)).await.unwrap();
    assert!(matches!(unchanged, Fetched::NotModified), "{unchanged:?}");
    match fs.get_if_changed(&p("/c.txt"), None).await.unwrap() {
        Fetched::Content { bytes, etag: tag } => {
            assert_eq!(bytes.as_ref(), b"0123456789");
            assert_eq!(tag, etag);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        fs.read_range(&p("/c.txt"), 2..5, &etag).await.unwrap().as_ref(),
        b"234"
    );
    assert!(fs.read_range(&p("/c.txt"), 20..30, &etag).await.unwrap().is_empty());
    assert!(fs.read_range(&p("/c.txt"), 3..3, &etag).await.unwrap().is_empty());

    fs.put(&p("/c.txt"), "changed", None).await.unwrap();
    let stale = fs.read_range(&p("/c.txt"), 0..2, &etag).await.unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::VersionConflict));
}
```

- [ ] **Step 5: Implement the client methods**

In `crates/mindmount-client/src/lib.rs`, after `Result`:

```rust
/// A conditional read's outcome.
#[derive(Debug)]
pub enum Fetched {
    /// The client's copy (its `If-None-Match` tag) is current.
    NotModified,
    Content { bytes: Bytes, etag: String },
}
```

In `impl Client`:

```rust
    /// The whole file unless `if_none_match` still names its current version.
    pub async fn get_if_changed(
        &self,
        path: &FsPath,
        if_none_match: Option<&str>,
    ) -> Result<Fetched> {
        let mut builder = self.request(Method::GET, &Self::file_url(path));
        if let Some(tag) = if_none_match {
            builder = builder.header(reqwest::header::IF_NONE_MATCH, tag);
        }
        // Buffered: a body cut off mid-way is retried (Task 1's retry boundary).
        let answer = self.send_buffered(builder, Retry::Yes).await?;
        if answer.status == StatusCode::NOT_MODIFIED {
            return Ok(Fetched::NotModified);
        }
        let answer = answer.checked()?;
        let etag = answer
            .headers
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
            .ok_or(ClientError::MissingHeader("ETag"))?;
        Ok(Fetched::Content {
            bytes: answer.body,
            etag,
        })
    }

    /// Bytes `range` of the version `if_match` names; `412` (`VersionConflict`) once the file
    /// changed. A range past the end returns the bytes that exist, possibly none.
    pub async fn read_range(
        &self,
        path: &FsPath,
        range: std::ops::Range<u64>,
        if_match: &str,
    ) -> Result<Bytes> {
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        let builder = self
            .request(Method::GET, &Self::file_url(path))
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", range.start, range.end - 1),
            )
            .header(reqwest::header::IF_MATCH, if_match);
        let answer = self.send_buffered(builder, Retry::Yes).await?.checked()?;
        let partial = answer.status == StatusCode::PARTIAL_CONTENT;
        let bytes = answer.body;
        if partial {
            return Ok(bytes);
        }
        // The server answers a range it cannot satisfy with the whole body.
        let length = bytes.len() as u64;
        let start = usize::try_from(range.start.min(length)).unwrap_or(usize::MAX);
        let end = usize::try_from(range.end.min(length)).unwrap_or(usize::MAX);
        Ok(bytes.slice(start..end))
    }
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test files_read --test client --test isolation --test openapi`
Expected: PASS.

- [ ] **Step 7: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-server crates/mindmount-client
git commit -m "feat(mindmount): If-Match on reads; conditional and ranged client reads

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: `Idempotency-Key` on `PUT`, `DELETE` and move

**Files:**
- Create: `migrations/0004_idempotency_keys.sql`
- Create: `crates/mindmount-server/src/store/idempotency.rs`; modify `src/store/mod.rs`
- Create: `crates/mindmount-server/src/api/idempotency.rs`; modify `src/api/mod.rs`
- Modify: `src/store/audit.rs`, `src/store/files.rs`, `src/store/moves.rs`, `src/api/files.rs`, `src/api/tree_ops.rs`, `src/config.rs`, `src/jobs.rs`, `README.md`
- Test: create `crates/mindmount-server/tests/idempotency.rs`; modify `tests/concurrency.rs`, `tests/jobs.rs`

**Interfaces:**
- Consumes: `commit_write`, `delete_file`, `move_path`, `RequestContext`, `jobs::database_cutoff`.
- Produces:
  - Table `idempotency_keys (tenant_id, key, actor, status, body, created_at)`, primary key `(tenant_id, key)`.
  - `RequestContext.idempotency_key: Option<Uuid>` (set to `None` by `RequestContext::new`) and `RequestContext::with_idempotency_key(self, key: Option<Uuid>) -> Self`.
  - `store::idempotency`:
    - `to_json<T: Serialize>(value: &T) -> AppResult<serde_json::Value>`
    - `remember(conn, tenant, request: &RequestContext, status: StatusCode, body: Option<&serde_json::Value>) -> AppResult<()>`
    - `Remembered { status: StatusCode, body: Option<serde_json::Value> }` with `into_response(self) -> Response`
    - `recall(state, tenant, actor: &str, key: Uuid) -> AppResult<Option<Remembered>>`
  - `api::idempotency`:
    - `IDEMPOTENCY_KEY_HEADER = "idempotency-key"`
    - `idempotency_key(headers) -> AppResult<Option<Uuid>>`
    - `or_replay(state, tenant, caller, request, outcome: AppResult<Response>) -> AppResult<Response>`
  - `JobsConfig.idempotency_retention_secs: u64` (86,400); `jobs::prune_idempotency_keys(state, tenant, retention: Duration) -> AppResult<u64>`.
- Rules:
  - Only the `PUT`, `DELETE`, move and (Task 5) append handlers read the header. A malformed key is `400 invalid_request`.
  - The result is written in the operation's own transaction, just before its commit:
    - `PUT`: `201`/`200` and the entry the handler answers;
    - `DELETE`: `204` and no body;
    - move: `200` and the `MoveResponse`.
  - A key already recorded (`ON CONFLICT DO NOTHING` inserted nothing) fails the operation with `version_conflict`, which rolls it back and replays the first result. So a key always names one operation.
  - Replay happens only when the operation failed with `version_conflict`, `not_found` or `already_exists`, the request carried a key, and a row with that key and the same principal exists within the retention window. Otherwise the original error stands.
  - The background job deletes rows older than the retention window.

- [ ] **Step 1: Write the failing tests**

Create `crates/mindmount-server/tests/idempotency.rs`:

```rust
//! A write retried with its `Idempotency-Key` after a lost response gets the first attempt's
//! result instead of a precondition failure, and the write happens once.

mod common;

use mindmount_proto::api::{MoveRequest, MoveResponse};
use mindmount_proto::types::EntryMeta;
use common::{Actor, TestApp, count, p};
use reqwest::{Method, RequestBuilder, Response};
use uuid::Uuid;

const KEY_HEADER: &str = "idempotency-key";

fn keyed(builder: RequestBuilder, key: Uuid) -> RequestBuilder {
    builder.header(KEY_HEADER, key.to_string())
}

fn etag_of(response: &Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_owned()
}

async fn put_if_match(actor: &Actor<'_>, path: &str, etag: &str, body: &str, key: Uuid) -> Response {
    keyed(
        actor
            .request(Method::PUT, &Actor::file_url(path))
            .header("if-match", etag)
            .body(body.to_owned()),
        key,
    )
    .send()
    .await
    .unwrap()
}

#[tokio::test]
async fn a_retried_put_replays_the_first_result_and_writes_once() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.root().put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();

    let first = put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    assert_eq!(first.status(), 200);
    let first_etag = etag_of(&first);
    let first_entry: EntryMeta = first.json().await.unwrap();

    let retry = put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    assert_eq!(retry.status(), 200);
    assert_eq!(etag_of(&retry), first_etag);
    let retry_entry: EntryMeta = retry.json().await.unwrap();
    assert_eq!(retry_entry.etag, first_entry.etag);
    assert_eq!(retry_entry.version, Some(2));
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/k.md'").await,
        2
    );
}

#[tokio::test]
async fn a_retried_exclusive_create_replays_201() {
    let app = TestApp::spawn().await;
    let key = Uuid::new_v4();
    let create = || {
        keyed(
            app.root()
                .request(Method::PUT, &Actor::file_url("/new.md"))
                .header("if-none-match", "*")
                .body("x"),
            key,
        )
        .send()
    };
    let first = create().await.unwrap();
    assert_eq!(first.status(), 201);
    let retry = create().await.unwrap();
    assert_eq!(retry.status(), 201);
    assert_eq!(etag_of(&retry), etag_of(&first));
}

#[tokio::test]
async fn a_retried_delete_replays_204() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/d.md", "x").await);
    let key = Uuid::new_v4();
    let delete = || {
        keyed(
            app.root()
                .request(Method::DELETE, &Actor::file_url("/d.md"))
                .header("if-match", &etag),
            key,
        )
        .send()
    };
    assert_eq!(delete().await.unwrap().status(), 204);
    assert_eq!(delete().await.unwrap().status(), 204);
    let without_key = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/d.md"))
        .send()
        .await
        .unwrap();
    assert_eq!(without_key.status(), 404);
}

#[tokio::test]
async fn a_retried_move_replays_the_move() {
    let app = TestApp::spawn().await;
    app.root().put_text("/from.md", "x").await;
    let key = Uuid::new_v4();
    let body = MoveRequest {
        from: p("/from.md"),
        to: p("/to.md"),
        overwrite: false,
    };
    let send = || {
        keyed(app.root().request(Method::POST, "/v1/move").json(&body), key).send()
    };
    let first: MoveResponse = send().await.unwrap().json().await.unwrap();
    let retry = send().await.unwrap();
    assert_eq!(retry.status(), 200);
    let replayed: MoveResponse = retry.json().await.unwrap();
    assert_eq!((replayed.to, replayed.moved), (first.to, first.moved));
}

#[tokio::test]
async fn a_key_names_one_operation() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.root().put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();
    let first = put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    let first_etag = etag_of(&first);
    // An unconditional write that would succeed is refused and answered with the first result.
    let reused = keyed(
        app.root()
            .request(Method::PUT, &Actor::file_url("/k.md"))
            .body("v3"),
        key,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(reused.status(), 200);
    assert_eq!(etag_of(&reused), first_etag);
    let content = app.root().get_file("/k.md").await.text().await.unwrap();
    assert_eq!(content, "v2");
}

#[tokio::test]
async fn another_principal_or_tenant_never_replays_a_key() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.user("alice").put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();
    assert_eq!(
        put_if_match(&app.user("alice"), "/k.md", &base, "v2", key)
            .await
            .status(),
        200
    );
    assert_eq!(
        put_if_match(&app.user("bob"), "/k.md", &base, "v2", key)
            .await
            .status(),
        412
    );

    let other = TestApp::spawn().await;
    other.root().put_text("/k.md", "v1").await;
    assert_eq!(
        put_if_match(&other.root(), "/k.md", &base, "v2", key)
            .await
            .status(),
        412
    );
}

#[tokio::test]
async fn an_expired_key_is_not_replayed() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.root().put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();
    put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    assert_eq!(
        put_if_match(&app.root(), "/k.md", &base, "v2", key)
            .await
            .status(),
        412
    );
}

#[tokio::test]
async fn a_malformed_key_is_rejected() {
    let app = TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(KEY_HEADER, "not-a-uuid")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}
```

Append to `tests/concurrency.rs` (add `use uuid::Uuid;`):

```rust
#[tokio::test]
async fn a_retry_racing_its_first_attempt_answers_the_same_result() {
    let app = TestApp::spawn().await;
    let etag = app.root().put_text("/c.md", "v0").await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    let key = Uuid::new_v4();
    let attempt = || {
        let actor = app.root();
        let etag = etag.clone();
        async move {
            let response = actor
                .request(Method::PUT, &Actor::file_url("/c.md"))
                .header("if-match", etag)
                .header("idempotency-key", key.to_string())
                .body("v1")
                .send()
                .await
                .unwrap();
            let tag = response.headers()["etag"].to_str().unwrap().to_owned();
            (response.status().as_u16(), tag)
        }
    };
    let (first, second) = queued_in_order(&app, "/c.md", (attempt(), 1), (attempt(), 1)).await;
    assert_eq!(first.0, 200);
    assert_eq!(first, second);
}
```

Append to `tests/jobs.rs`:

```rust
#[tokio::test]
async fn old_idempotency_keys_are_pruned() {
    let app = TestApp::spawn().await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header("idempotency-key", uuid::Uuid::new_v4().to_string())
        .body("x")
        .send()
        .await
        .unwrap();
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    let tenant = app.tenant_uuid().await;
    let pruned = mindmount_server::jobs::prune_idempotency_keys(
        &app.state,
        tenant,
        std::time::Duration::from_secs(86_400),
    )
    .await
    .unwrap();
    assert_eq!(pruned, 1);
    assert_eq!(count(&app, "SELECT count(*) FROM idempotency_keys").await, 0);
}
```

(Import `Actor` and `count` from `common` in `jobs.rs` if they are not imported yet.)

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test idempotency`
Expected: FAIL: retries answer `412`/`404`; the table `idempotency_keys` does not exist.

- [ ] **Step 3: Add the migration**

`migrations/0004_idempotency_keys.sql`:

```sql
-- Results of writes sent with an Idempotency-Key. A retry whose first attempt succeeded but
-- whose response was lost gets this result instead of a precondition failure.
CREATE TABLE idempotency_keys (
    tenant_id   UUID NOT NULL,
    key         UUID NOT NULL,
    actor       TEXT NOT NULL,
    status      SMALLINT NOT NULL,
    body        JSONB,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, key)
) PARTITION BY HASH (tenant_id);

-- The retention job deletes by age.
CREATE INDEX idempotency_keys_created ON idempotency_keys (tenant_id, created_at);

DO $$
DECLARE
    remainder INT;
BEGIN
    FOR remainder IN 0..31 LOOP
        EXECUTE format(
            'CREATE TABLE %I PARTITION OF idempotency_keys FOR VALUES WITH (MODULUS 32, REMAINDER %s)',
            'idempotency_keys_p' || remainder, remainder);
    END LOOP;
END $$;

ALTER TABLE idempotency_keys ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON idempotency_keys
    USING (tenant_id = mindmount_current_tenant())
    WITH CHECK (tenant_id = mindmount_current_tenant());
GRANT SELECT, INSERT, UPDATE, DELETE ON idempotency_keys TO mindmount_app;
```

- [ ] **Step 4: Implement the store side**

`src/store/audit.rs`: add the field and builder.

```rust
/// Shared by every audit row one request writes.
#[derive(Debug, Clone)]
pub struct RequestContext {
    pub operation_id: Uuid,
    pub actor: String,
    pub context: Option<serde_json::Value>,
    /// The caller's `Idempotency-Key`: the operation records its result under it.
    pub idempotency_key: Option<Uuid>,
}

impl RequestContext {
    pub fn new(caller: &Caller, context: Option<serde_json::Value>) -> Self {
        Self {
            operation_id: Uuid::new_v4(),
            actor: caller.principal.clone(),
            context,
            idempotency_key: None,
        }
    }

    pub fn with_idempotency_key(mut self, key: Option<Uuid>) -> Self {
        self.idempotency_key = key;
        self
    }
}
```

`src/store/idempotency.rs`:

```rust
//! Results of keyed writes, replayed to a retry whose first attempt already succeeded.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::audit::RequestContext;
use crate::app::AppState;
use crate::error::{AppError, AppResult};

pub const REMEMBER_SQL: &str = "INSERT INTO idempotency_keys (tenant_id, key, actor, status, body)
 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (tenant_id, key) DO NOTHING";

pub const RECALL_SQL: &str = "SELECT status, body FROM idempotency_keys
 WHERE tenant_id = $1 AND key = $2 AND actor = $3
   AND created_at > now() - make_interval(secs => $4)";

pub fn to_json<T: Serialize>(value: &T) -> AppResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|error| AppError::internal(error.to_string()))
}

/// Records the answer to the operation `request` carries a key for, in the operation's
/// transaction. A key that is already recorded refuses the operation (rolling it back), so
/// that its handler replays the first result: one key names one operation.
pub async fn remember(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    status: StatusCode,
    body: Option<&serde_json::Value>,
) -> AppResult<()> {
    let Some(key) = request.idempotency_key else {
        return Ok(());
    };
    let inserted = sqlx::query(REMEMBER_SQL)
        .bind(tenant)
        .bind(key)
        .bind(&request.actor)
        .bind(status.as_u16() as i16)
        .bind(body)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    if inserted == 0 {
        return Err(AppError::version_conflict("idempotency key already used"));
    }
    Ok(())
}

pub struct Remembered {
    pub status: StatusCode,
    pub body: Option<serde_json::Value>,
}

impl Remembered {
    /// The recorded answer, with the `ETag` header of a recorded entry.
    pub fn into_response(self) -> Response {
        let Some(body) = self.body else {
            return self.status.into_response();
        };
        let etag = body
            .get("etag")
            .and_then(|value| value.as_str())
            .and_then(|tag| HeaderValue::from_str(tag).ok());
        let mut response = (self.status, Json(body)).into_response();
        if let Some(etag) = etag {
            response.headers_mut().insert(header::ETAG, etag);
        }
        response
    }
}

/// The result recorded under `key` by `actor`, if it is younger than the retention window.
pub async fn recall(
    state: &AppState,
    tenant: Uuid,
    actor: &str,
    key: Uuid,
) -> AppResult<Option<Remembered>> {
    let retention = state.config.jobs.idempotency_retention_secs as f64;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let row: Option<(i16, Option<serde_json::Value>)> = sqlx::query_as(RECALL_SQL)
        .bind(tenant)
        .bind(key)
        .bind(actor)
        .bind(retention)
        .fetch_optional(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(row.map(|(status, body)| Remembered {
        status: StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK),
        body,
    }))
}
```

Add `pub mod idempotency;` to `src/store/mod.rs`.

`src/store/files.rs`, in `commit_write`, between `write_locked` and `tx.commit()`:

```rust
        let outcome = write_locked(&mut tx, tenant, caller, request, write, &resolved).await?;
        remember_write(&mut tx, tenant, request, &outcome, write.path).await?;
        tx.commit().await?;
```

and add:

```rust
/// Records, for a keyed request, the answer `PUT` gives: the entry at the requested path.
async fn remember_write(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    outcome: &WriteOutcome,
    path: &FsPath,
) -> AppResult<()> {
    if request.idempotency_key.is_none() {
        return Ok(());
    }
    let status = if outcome.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let body = to_json(&outcome.node.to_entry(path, true))?;
    remember(conn, tenant, request, status, Some(&body)).await
}
```

In `delete_file`, before `tx.commit()`:

```rust
        delete_file_locked(&mut tx, tenant, request, &node, &resolved.physical).await?;
        remember(&mut tx, tenant, request, StatusCode::NO_CONTENT, None).await?;
        tx.commit().await?;
```

(Import `axum::http::StatusCode` and `super::idempotency::{remember, to_json}` in `files.rs`.)

`src/store/moves.rs`, at the end of the successful attempt:

```rust
        record_moves(&mut tx, tenant, request, &rows, &rebase).await?;
        let response = MoveResponse {
            from: from.clone(),
            to: to.clone(),
            moved: rows.len() as u64,
        };
        remember(&mut tx, tenant, request, StatusCode::OK, Some(&to_json(&response)?)).await?;
        tx.commit().await?;
        return Ok(response);
```

- [ ] **Step 5: Implement the API side**

`src/api/idempotency.rs`:

```rust
//! Reading `Idempotency-Key` and replaying a recorded result to a retry.

use mindmount_proto::error::ErrorCode;
use axum::http::HeaderMap;
use axum::response::Response;
use uuid::Uuid;

use super::headers::text_header;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::audit::RequestContext;
use crate::store::idempotency::recall;

pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

/// What a retry gets when its first attempt already did the work: the precondition no
/// longer holds, the source is gone, or the created file exists.
const REPLAYABLE: [ErrorCode; 3] = [
    ErrorCode::VersionConflict,
    ErrorCode::NotFound,
    ErrorCode::AlreadyExists,
];

pub fn idempotency_key(headers: &HeaderMap) -> AppResult<Option<Uuid>> {
    text_header(headers, IDEMPOTENCY_KEY_HEADER)?
        .map(|raw| {
            Uuid::parse_str(raw.trim())
                .map_err(|_| AppError::invalid_request("Idempotency-Key must be a UUID"))
        })
        .transpose()
}

/// `outcome`, or the result recorded under the request's key when the operation failed the
/// way a retry of a completed operation fails. Keys are looked up only on that path.
pub async fn or_replay(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    outcome: AppResult<Response>,
) -> AppResult<Response> {
    let error = match outcome {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    let Some(key) = request.idempotency_key else {
        return Err(error);
    };
    if !REPLAYABLE.contains(&error.code) {
        return Err(error);
    }
    match recall(state, tenant, &caller.principal, key).await? {
        Some(remembered) => Ok(remembered.into_response()),
        None => Err(error),
    }
}
```

Add `pub mod idempotency;` to `src/api/mod.rs`.

`src/api/files.rs`, `put_file`: build the request context with the key, and run everything after tenant resolution through `or_replay`:

```rust
    let request = RequestContext::new(&caller, context)
        .with_idempotency_key(idempotency_key(&headers)?);
    let tenant = state.tenant_id(&caller).await?;
    let written: AppResult<Response> = async {
        preflight_write(&state, tenant, &caller, &path).await?;
        let ingested = ingest(
            Box::pin(body.into_data_stream()),
            state.blobs.as_ref(),
            tenant,
            &ingest_limits(&state, tenant).await?,
            expected_digest,
            &state.upload_slots,
        )
        .await?;
        let write = WriteRequest {
            path: &path,
            content: &ingested,
            media_type,
            metadata,
            external_key,
            precondition,
            op_override: None,
        };
        let outcome = commit_write(&state, tenant, &caller, &request, &write).await?;
        if let Some(orphan) = outcome.orphaned_upload {
            delete_orphaned_upload(state.blobs.clone(), orphan);
        }
        let status = if outcome.created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok(entry_response(status, outcome.node.to_entry(&path, true)))
    }
    .await;
    or_replay(&state, tenant, &caller, &request, written).await
```

with the `IngestLimits` construction moved into a helper Task 5 reuses:

```rust
async fn ingest_limits(state: &AppState, tenant: Uuid) -> AppResult<IngestLimits> {
    let limits = &state.config.limits;
    Ok(IngestLimits {
        inline_max: state.settings(tenant).await?.inline_text_max_bytes,
        max_file_bytes: limits.max_file_bytes,
        part_bytes: limits.upload_part_bytes,
        key_prefix: state.config.blobs.prefix.clone(),
    })
}
```

`delete_file_handler` now returns `AppResult<Response>`:

```rust
    let request = RequestContext::new(&caller, context)
        .with_idempotency_key(idempotency_key(&headers)?);
    let deleted = delete_file(&state, tenant, &caller, &request, &path, precondition(&headers)?)
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response());
    or_replay(&state, tenant, &caller, &request, deleted).await
```

`src/api/tree_ops.rs`, `move_handler` now returns `AppResult<Response>`:

```rust
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?
        .with_idempotency_key(idempotency_key(&headers)?);
    let moved = move_path(&state, tenant, &caller, &request, &body.from, &body.to, body.overwrite)
        .await
        .map(|response| Json(response).into_response());
    or_replay(&state, tenant, &caller, &request, moved).await
```

On `put_file`, `delete_file_handler` and `move_handler`, add the OpenAPI parameter `("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result")`.

- [ ] **Step 6: Retention**

`src/config.rs`, `JobsConfig`: add `pub idempotency_retention_secs: u64`, default `IDEMPOTENCY_RETENTION_SECS` (a new `const IDEMPOTENCY_RETENTION_SECS: u64 = 86_400;`).

`src/jobs.rs`:

```rust
pub const PRUNE_IDEMPOTENCY_SQL: &str =
    "DELETE FROM idempotency_keys WHERE tenant_id = $1 AND created_at < $2";

/// Deletes idempotency results older than `retention`; returns how many.
pub async fn prune_idempotency_keys(
    state: &AppState,
    tenant: Uuid,
    retention: Duration,
) -> AppResult<u64> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let pruned = sqlx::query(PRUNE_IDEMPOTENCY_SQL)
        .bind(tenant)
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(pruned)
}
```

In `run_for_tenant`, after the orphan sweep:

```rust
    let keys = prune_idempotency_keys(
        state,
        tenant,
        Duration::from_secs(jobs.idempotency_retention_secs),
    )
    .await?;
    if pruned > 0 || swept > 0 || orphans > 0 || keys > 0 {
        tracing::info!(%tenant, pruned, swept, orphans, keys, "background jobs");
    }
```

README, Configuration table, the `MINDMOUNT_JOBS__*` row's notes become: "`ENABLED`, `INTERVAL_SECS` (300), grace periods, `IDEMPOTENCY_RETENTION_SECS` (86400)."

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test idempotency --test concurrency --test jobs --test files_write --test files_delete --test moves --test openapi --test isolation --test schema`
Expected: PASS.

- [ ] **Step 8: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add migrations crates/mindmount-server README.md
git commit -m "feat(mindmount): Idempotency-Key replays a retried PUT, DELETE or move

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Move with a target condition (`target_if_match`)

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`MoveRequest`)
- Modify: `crates/mindmount-server/src/api/tree_ops.rs`, `src/store/moves.rs`
- Modify: every `MoveRequest { … }` literal: `crates/mindmount-client/src/lib.rs`, `tests/concurrency.rs`, `tests/moves.rs`, `tests/isolation.rs`, `tests/history.rs`, `tests/idempotency.rs`
- Test: `tests/moves.rs`, `tests/concurrency.rs`, `tests/isolation.rs`

**Interfaces:**
- Consumes: `move_path`, `Destination`, `locked_version` (files.rs, `pub(crate)`), `parse_etag`.
- Produces:
  - `MoveRequest.target_if_match: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).
  - `move_path(state, tenant, caller, request, from, to, overwrite, target_if_match: Option<(Uuid, i64)>)`.
- Rules:
  - `target_if_match` without `overwrite: true` is `400 invalid_request`; a malformed tag is `400`.
  - Order:
    1. Access and concealment run as today: a hidden destination stays `404`.
    2. Write access on the destination file.
    3. The target's identity and locked version are compared with the tag; a mismatch is `412`.
  - With the condition set, a free destination is `412` ("destination does not exist"), so a target someone deleted after the caller read it is not silently recreated by the move.

- [ ] **Step 1: Add the field and update literals**

In `crates/mindmount-proto/src/api.rs`:

```rust
pub struct MoveRequest {
    pub from: FsPath,
    pub to: FsPath,
    #[serde(default)]
    pub overwrite: bool,
    /// With `overwrite`, replace the destination only while its ETag is this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_if_match: Option<String>,
}
```

Add `target_if_match: None,` to every `MoveRequest {` literal (`grep -rn "MoveRequest {" crates`).

- [ ] **Step 2: Write the failing tests**

Append to `tests/moves.rs` (reuse its imports; add `use mindmount_proto::api::MoveRequest;` and `use common::restrict;` if missing):

```rust
async fn conditional_move(
    actor: Actor<'_>,
    from: &str,
    to: &str,
    overwrite: bool,
    target_if_match: Option<&str>,
) -> reqwest::Response {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite,
        target_if_match: target_if_match.map(str::to_owned),
    };
    actor
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn etag_header(response: &reqwest::Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_matching_target_condition_replaces_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let target = etag_header(&app.root().put_text("/doc.md", "old").await);
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(&target)).await;
    assert_eq!(moved.status(), 200);
    assert_eq!(app.root().get_file("/doc.md").await.text().await.unwrap(), "new");
}

#[tokio::test]
async fn a_stale_target_condition_is_412_and_moves_nothing() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let target = etag_header(&app.root().put_text("/doc.md", "old").await);
    app.root().put_text("/doc.md", "someone else").await;
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(&target)).await;
    assert_eq!(moved.status(), 412);
    assert_eq!(
        app.root().get_file("/doc.md").await.text().await.unwrap(),
        "someone else"
    );
    assert_eq!(app.root().get_file("/tmp.md").await.status(), 200);
}

#[tokio::test]
async fn a_target_condition_on_a_free_destination_is_412() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let tag = "\"00000000-0000-0000-0000-000000000000:1\"";
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(tag)).await;
    assert_eq!(moved.status(), 412);
}

#[tokio::test]
async fn a_target_condition_needs_overwrite_and_a_valid_tag() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let target = etag_header(&app.root().put_text("/doc.md", "old").await);
    let without_overwrite =
        conditional_move(app.root(), "/tmp.md", "/doc.md", false, Some(&target)).await;
    assert_eq!(without_overwrite.status(), 400);
    let malformed = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some("x")).await;
    assert_eq!(malformed.status(), 400);
}

#[tokio::test]
async fn a_target_condition_on_a_hidden_destination_answers_like_without_it() {
    let app = TestApp::spawn().await;
    app.user("alice").put_text("/mine/tmp.md", "new").await;
    let hidden = etag_header(&app.root().put_text("/private/doc.md", "old").await);
    restrict(&app, "/private", "bob").await;
    let plain = conditional_move(app.user("alice"), "/mine/tmp.md", "/private/doc.md", true, None).await;
    let conditional = conditional_move(
        app.user("alice"),
        "/mine/tmp.md",
        "/private/doc.md",
        true,
        Some(&hidden),
    )
    .await;
    assert_eq!(plain.status(), 404);
    assert_eq!(conditional.status(), 404);
}
```

Append to `tests/concurrency.rs`:

```rust
async fn conditional_replace(app: &TestApp, target_etag: String) -> u16 {
    let body = MoveRequest {
        from: p("/tmp.md"),
        to: p("/t.md"),
        overwrite: true,
        target_if_match: Some(target_etag),
    };
    app.root()
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn write_if_match(app: &TestApp, etag: String) -> u16 {
    app.root()
        .request(Method::PUT, &Actor::file_url("/t.md"))
        .header("if-match", etag)
        .body("written")
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn a_conditional_replace_and_a_write_to_its_target_have_one_winner_in_either_order() {
    for move_first in [false, true] {
        let app = TestApp::spawn().await;
        app.root().put_text("/tmp.md", "moved").await;
        let etag = app.root().put_text("/t.md", "v0").await.headers()["etag"]
            .to_str()
            .unwrap()
            .to_owned();
        let (moved, written) = if move_first {
            let (moved, written) = queued_in_order(
                &app,
                "/t.md",
                (conditional_replace(&app, etag.clone()), 1),
                (write_if_match(&app, etag.clone()), 1),
            )
            .await;
            (moved, written)
        } else {
            let (written, moved) = queued_in_order(
                &app,
                "/t.md",
                (write_if_match(&app, etag.clone()), 1),
                (conditional_replace(&app, etag.clone()), 1),
            )
            .await;
            (moved, written)
        };
        let mut statuses = [moved, written];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 412], "move first: {move_first}");
    }
}
```

In `tests/isolation.rs`, `probe_reads_and_mutations`, after the existing move probe (`from: p("/kept"), to: p("/taken")`):

```rust
    let conditional = MoveRequest {
        from: p("/kept/secret.md"),
        to: p(SECRET_PATH),
        overwrite: true,
        target_if_match: a.secret.etag.clone(),
    };
    assert_eq!(
        status_of(b.request(Method::POST, "/v1/move", "/v1/move").json(&conditional)).await,
        404,
        "a conditional replace of A's file"
    );
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test moves target_condition`
Expected: FAIL: the condition is ignored (`200` where `412` or `400` is expected).

- [ ] **Step 4: Implement**

`src/api/tree_ops.rs`, in `move_handler` before `move_path`:

```rust
    let target_if_match = match body.target_if_match.as_deref() {
        None => None,
        Some(_) if !body.overwrite => {
            return Err(AppError::invalid_request(
                "target_if_match needs overwrite: true",
            ));
        }
        Some(tag) => Some(
            parse_etag(tag)
                .ok_or_else(|| AppError::invalid_request("malformed target_if_match"))?,
        ),
    };
```

and pass `target_if_match` as the new last argument of `move_path`. Add `(status = 412, body = mindmount_proto::error::ApiError)` to the handler's OpenAPI responses.

`src/store/moves.rs`, new parameter `target_if_match: Option<(Uuid, i64)>` on `move_path` (document it: "With `overwrite`, the destination file must still be this node at this version"). Replace the `replaced` match:

```rust
        let replaced = match found {
            Destination::Free if target_if_match.is_some() => {
                return Err(AppError::version_conflict("destination does not exist").at(to));
            }
            Destination::Free => None,
            Destination::File if overwrite && source_is_file => {
                check_cached(
                    &mut tx,
                    tenant,
                    caller,
                    &destination,
                    Need::Write,
                    &mut cache,
                )
                .await?;
                let file = destination
                    .node
                    .clone()
                    .ok_or_else(|| AppError::internal("a file destination without its node"))?;
                if let Some((node_id, version)) = target_if_match {
                    let current = locked_version(&mut tx, tenant, file.id).await?;
                    if file.id != node_id || current != version {
                        return Err(AppError::version_conflict(
                            "destination changed since it was read",
                        )
                        .at(to));
                    }
                }
                Some(file)
            }
            Destination::File | Destination::Occupied => {
                return Err(AppError::already_exists(to));
            }
        };
```

Import `locked_version` from `super::files`.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test moves --test concurrency --test isolation --test history --test idempotency --test client`
Expected: PASS.

- [ ] **Step 6: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates
git commit -m "feat(mindmount): move replaces its target only while target_if_match holds

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: Append (`POST /v1/files/{*path}?append`)

**Files:**
- Modify: `crates/mindmount-server/src/api/files.rs`, `src/api/mod.rs`, `src/openapi.rs`
- Test: create `crates/mindmount-server/tests/append.rs`; modify `tests/concurrency.rs`, `tests/isolation.rs`, `tests/openapi.rs`

**Interfaces:**
- Consumes:
  - `commit_write` with `Precondition::IfMatch`;
  - `ingest`, Task 3's `ingest_limits`, `idempotency_key`, `or_replay`;
  - `check_existing_file`, `read_inline_content`, `blob_object_key`, `delete_orphaned_upload`.
- Produces: `files::append_file` handler; route `POST /v1/files/{*path}` (requires the `append` query flag); OpenAPI operation count 30.
- Rules:
  - `If-Match` is required (`400 invalid_request` without it, or with `If-None-Match: *`).
  - Order:
    1. Access: `404` for missing or hidden, `409` for a folder, `403` for read-only.
    2. The precondition: `412`.
    3. Then the bytes are read.
  - The new content is the current content followed by the body. It goes through `ingest` and `commit_write` exactly as a `PUT` of the whole content would, with the caller's `If-Match` checked again under the write locks. So:
    - inline text that stays within the inline limit (UTF-8, no NUL) stays inline;
    - anything else becomes a blob;
    - the audit op is `write`, the version goes up by one, and a snapshot is taken where the folder takes snapshots.
  - The current content is loaded in a read transaction that ends before any byte is streamed. A change in between fails the commit's `If-Match` (`412`).
  - A `Content-Length` that, with the current size, exceeds `max_file_bytes` is `413` before reading.
  - A `POST` without `?append` is `400`.

- [ ] **Step 1: Write the failing tests**

Create `crates/mindmount-server/tests/append.rs`:

```rust
//! `POST /v1/files/{path}?append`: the body is added to the end of the file the caller's
//! `If-Match` names, stored as a `PUT` of the whole content would be.

mod common;

use mindmount_proto::types::EntryMeta;
use common::{Actor, TestApp, count, restrict};
use reqwest::{Method, Response};

fn etag_of(response: &Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_owned()
}

fn append_url(path: &str) -> String {
    format!("{}?append", Actor::file_url(path))
}

async fn append(actor: &Actor<'_>, path: &str, if_match: Option<&str>, body: impl Into<reqwest::Body>) -> Response {
    let mut builder = actor.request(Method::POST, &append_url(path)).body(body);
    if let Some(tag) = if_match {
        builder = builder.header("if-match", tag);
    }
    builder.send().await.unwrap()
}

#[tokio::test]
async fn appending_extends_inline_text() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "a\n").await);
    let appended = append(&app.root(), "/log.md", Some(&etag), "b\n").await;
    assert_eq!(appended.status(), 200);
    let entry: EntryMeta = appended.json().await.unwrap();
    assert_eq!(entry.version, Some(2));
    assert_eq!(entry.size_bytes, Some(4));
    assert_eq!(app.root().get_file("/log.md").await.text().await.unwrap(), "a\nb\n");
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/log.md' AND op = 'write'").await,
        1
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/log.md' AND content IS NOT NULL").await,
        1
    );
}

#[tokio::test]
async fn appending_past_the_inline_limit_or_a_nul_byte_makes_a_blob() {
    let app = TestApp::spawn().await;
    let big = "x".repeat(250 * 1024);
    let etag = etag_of(&app.root().put_text("/big.md", &big).await);
    let appended = append(&app.root(), "/big.md", Some(&etag), "y".repeat(10 * 1024)).await;
    assert_eq!(appended.status(), 200);
    let body = app.root().get_file("/big.md").await.text().await.unwrap();
    assert_eq!(body.len(), 260 * 1024);
    assert!(body.ends_with('y'));

    let etag = etag_of(&app.root().put_text("/nul.md", "text").await);
    assert_eq!(append(&app.root(), "/nul.md", Some(&etag), vec![0u8]).await.status(), 200);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path IN ('/big.md', '/nul.md') AND blob_sha256 IS NOT NULL").await,
        2
    );
}

#[tokio::test]
async fn appending_to_a_blob_file() {
    let app = TestApp::spawn().await;
    let etag = etag_of(
        &app.root()
            .request(Method::PUT, &Actor::file_url("/b.bin"))
            .body(vec![1u8; 300_000])
            .send()
            .await
            .unwrap(),
    );
    assert_eq!(append(&app.root(), "/b.bin", Some(&etag), vec![2u8; 10]).await.status(), 200);
    let bytes = app.root().get_file("/b.bin").await.bytes().await.unwrap();
    assert_eq!(bytes.len(), 300_010);
    assert_eq!(&bytes[299_999..300_001], &[1, 2]);
}

#[tokio::test]
async fn append_needs_a_current_if_match() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/f.md", "a").await);
    assert_eq!(append(&app.root(), "/f.md", None, "b").await.status(), 400);
    let create_only = app
        .root()
        .request(Method::POST, &append_url("/f.md"))
        .header("if-none-match", "*")
        .body("b")
        .send()
        .await
        .unwrap();
    assert_eq!(create_only.status(), 400);
    app.root().put_text("/f.md", "changed").await;
    assert_eq!(append(&app.root(), "/f.md", Some(&etag), "b").await.status(), 412);
}

#[tokio::test]
async fn append_answers_like_a_read_for_what_is_not_a_writable_file() {
    let app = TestApp::spawn().await;
    let tag = "\"00000000-0000-0000-0000-000000000000:1\"";
    assert_eq!(append(&app.root(), "/nope.md", Some(tag), "b").await.status(), 404);
    app.root().put_text("/dir/f.md", "a").await;
    assert_eq!(append(&app.root(), "/dir", Some(tag), "b").await.status(), 409);

    let etag = etag_of(&app.root().put_text("/private/s.md", "a").await);
    restrict(&app, "/private", "bob").await;
    assert_eq!(append(&app.user("alice"), "/private/s.md", Some(&etag), "b").await.status(), 404);

    let plain_post = app
        .root()
        .request(Method::POST, &Actor::file_url("/f.md"))
        .body("b")
        .send()
        .await
        .unwrap();
    assert_eq!(plain_post.status(), 400);
}

#[tokio::test]
async fn append_beyond_the_file_size_limit_is_413() {
    let app = TestApp::spawn_with(|config| config.limits.max_file_bytes = 100).await;
    let etag = etag_of(&app.root().put_text("/f.md", &"a".repeat(90)).await);
    let response = append(&app.root(), "/f.md", Some(&etag), "b".repeat(20)).await;
    assert_eq!(response.status(), 413);
}

#[tokio::test]
async fn a_retried_append_replays_and_appends_once() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/log.md", "a").await);
    let key = uuid::Uuid::new_v4().to_string();
    let send = || {
        app.root()
            .request(Method::POST, &append_url("/log.md"))
            .header("if-match", &etag)
            .header("idempotency-key", &key)
            .body("b")
            .send()
    };
    let first = send().await.unwrap();
    assert_eq!(first.status(), 200);
    let retry = send().await.unwrap();
    assert_eq!(retry.status(), 200);
    assert_eq!(etag_of(&retry), etag_of(&first));
    assert_eq!(app.root().get_file("/log.md").await.text().await.unwrap(), "ab");
}
```

Append to `tests/concurrency.rs`:

```rust
#[tokio::test]
async fn concurrent_appends_with_one_version_have_exactly_one_winner() {
    let app = TestApp::spawn().await;
    let etag = app.root().put_text("/log.md", "base").await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    let appends = (0..WRITERS).map(|i| {
        let etag = etag.clone();
        let actor = app.root();
        async move {
            actor
                .request(Method::POST, &format!("{}?append", Actor::file_url("/log.md")))
                .header("if-match", etag)
                .body(format!("+{i}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    });
    let statuses = join_all(appends).await;
    assert_eq!(statuses.iter().filter(|s| **s == 200).count(), 1, "{statuses:?}");
    assert_eq!(statuses.iter().filter(|s| **s == 412).count(), WRITERS - 1);
    let content = app.root().get_file("/log.md").await.text().await.unwrap();
    assert!(content.starts_with("base+") && content.len() == "base+0".len(), "{content}");
}
```

In `tests/isolation.rs`, `probe_reads_and_mutations`, after the `DELETE SECRET_PATH` assertion:

```rust
    let append = b
        .request(
            Method::POST,
            "/v1/files/{*path}",
            &format!("{}?append", Actor::file_url(SECRET_PATH)),
        )
        .header("if-match", a.secret.etag.clone().unwrap())
        .body("x");
    assert_eq!(status_of(append).await, 404, "append to A's file");
```

`assert_tenant_a_intact` already proves the content did not change.

In `tests/openapi.rs`: `EXPECTED_OPERATIONS` becomes `30`, and its comment reads "files GET/HEAD/PUT/DELETE/POST (5)".

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test append`
Expected: FAIL with `405 Method Not Allowed` on every `POST`.

- [ ] **Step 3: Implement**

In `src/api/files.rs`:

```rust
#[derive(Deserialize, Default)]
pub struct AppendQuery {
    /// Present (any value, or none) on an append.
    pub append: Option<String>,
}

/// The file's content as it is now, loaded under the caller's read and write checks and
/// compared with their `If-Match` before any byte is read.
enum CurrentContent {
    Inline(String),
    Blob(BlobKey),
}

async fn load_for_append(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
    base: (Uuid, i64),
) -> AppResult<(NodeRow, CurrentContent)> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let node = check_existing_file(&mut tx, tenant, caller, &resolved, Need::Write).await?;
    if (node.id, node.version) != base {
        return Err(AppError::version_conflict("file changed since it was read"));
    }
    let content = match &node.blob_sha256 {
        None => CurrentContent::Inline(read_inline_content(&mut tx, tenant, node.id).await?),
        Some(sha) => CurrentContent::Blob(blob_object_key(&mut tx, tenant, sha).await?),
    };
    tx.rollback().await?;
    Ok((node, content))
}

/// Writes the current content followed by `suffix`, as a `PUT` of the whole would.
async fn append_to(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    base: (Uuid, i64),
    suffix: Body,
    suffix_length: Option<u64>,
) -> AppResult<Response> {
    let (node, current) = load_for_append(state, tenant, caller, path, base).await?;
    let max_file_bytes = state.config.limits.max_file_bytes;
    let current_size = node.size_bytes.unwrap_or(0) as u64;
    if suffix_length.is_some_and(|length| current_size.saturating_add(length) > max_file_bytes) {
        return Err(AppError::too_large(format!("file exceeds {max_file_bytes} bytes")));
    }
    let head: futures::stream::BoxStream<'static, Result<bytes::Bytes, String>> = match current {
        CurrentContent::Inline(text) => {
            futures::stream::once(async move { Ok(bytes::Bytes::from(text)) }).boxed()
        }
        CurrentContent::Blob(key) => state
            .blobs
            .get(&key, None)
            .await?
            .map_err(|error| error.to_string())
            .boxed(),
    };
    let tail = suffix.into_data_stream().map_err(|error| error.to_string());
    let ingested = ingest(
        head.chain(tail),
        state.blobs.as_ref(),
        tenant,
        &ingest_limits(state, tenant).await?,
        None,
        &state.upload_slots,
    )
    .await?;
    let write = WriteRequest {
        path,
        content: &ingested,
        media_type: None,
        metadata: None,
        external_key: None,
        precondition: Precondition::IfMatch {
            node_id: base.0,
            version: base.1,
        },
        op_override: None,
    };
    let outcome = commit_write(state, tenant, caller, request, &write).await?;
    if let Some(orphan) = outcome.orphaned_upload {
        delete_orphaned_upload(state.blobs.clone(), orphan);
    }
    Ok(entry_response(StatusCode::OK, outcome.node.to_entry(path, true)))
}

#[utoipa::path(
    post, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("append" = String, Query, description = "Required flag: add the body to the end of the file"), ("if-match" = String, Header, description = "Required: the version the body is appended to"), ("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result"), ("x-mindmount-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body(content = Vec<u8>, description = "Bytes to append", content_type = "application/octet-stream"),
    responses((status = 200, description = "Appended", body = mindmount_proto::types::EntryMeta), (status = 400, body = mindmount_proto::error::ApiError), (status = 404, body = mindmount_proto::error::ApiError), (status = 409, body = mindmount_proto::error::ApiError), (status = 412, body = mindmount_proto::error::ApiError), (status = 413, body = mindmount_proto::error::ApiError)),
    tag = "files"
)]
pub async fn append_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<AppendQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    caller.require_write()?;
    if query.append.is_none() {
        return Err(AppError::invalid_request("POST on a file needs ?append"));
    }
    let path = path_from_uri(&uri)?;
    check_requested_path(&caller, &path)?;
    let Precondition::IfMatch { node_id, version } = precondition(&headers)? else {
        return Err(AppError::invalid_request("append needs If-Match"));
    };
    let context = json_header(
        &headers,
        CONTEXT_HEADER,
        state.config.limits.context_header_max_bytes,
    )?;
    let request = RequestContext::new(&caller, context)
        .with_idempotency_key(idempotency_key(&headers)?);
    let tenant = state.tenant_id(&caller).await?;
    let appended = append_to(
        &state,
        tenant,
        &caller,
        &request,
        &path,
        (node_id, version),
        body,
        content_length(&headers),
    )
    .await;
    or_replay(&state, tenant, &caller, &request, appended).await
}
```

Add `use futures::{StreamExt, TryStreamExt};` and the imports of `Precondition`, `Need`, `idempotency_key` and `or_replay`. The `append_to` function has eight parameters; if clippy's `too_many_arguments` fires, gather `path`, `base`, `suffix` and `suffix_length` into a private `struct AppendRequest<'a> { path: &'a FsPath, base: (Uuid, i64), suffix: Body, suffix_length: Option<u64> }` and pass that instead.

In `src/api/mod.rs`, extend the files route with `.post(files::append_file)`. In `src/openapi.rs`, add `files::append_file` after `files::delete_file_handler`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test append --test concurrency --test isolation --test openapi`
Expected: PASS.

- [ ] **Step 5: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-server
git commit -m "feat(mindmount): append the body to a file's current version

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Client conditional, idempotent writes

**Files:**
- Modify: `crates/mindmount-client/src/lib.rs`, `apps/mindmount/README.md`
- Test: `crates/mindmount-server/tests/client.rs`

**Interfaces:**
- Consumes: Task 1's `send_buffered` (the retry boundary includes the response body, so a write whose response body is lost is retried with the same key), `metadata_request`, `upload_timeout`; the server features of Tasks 3–5.
- Produces:
  - `pub enum WriteCondition { None, IfMatch(String), IfAbsent }` (`Default` = `None`)
  - `pub struct WriteOptions { pub condition: WriteCondition, pub idempotency_key: Option<Uuid>, pub media_type: Option<String>, pub content_length: Option<u64> }` (`Default`)
  - `Client::put_with(&self, path: &FsPath, body: reqwest::Body, opts: &WriteOptions) -> Result<EntryMeta>`
  - `Client::append(&self, path: &FsPath, bytes: Bytes, if_match: &str, idempotency_key: Uuid) -> Result<EntryMeta>`
  - `Client::delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()>`
  - `Client::move_with(&self, request: &MoveRequest, idempotency_key: Option<Uuid>) -> Result<MoveResponse>`
  - `pub use uuid::Uuid;` (re-export, so callers do not need their own `uuid`)
- Rules:
  - A write is retried only when it is conditional or carries a key:
    - for `put_with` and `delete_with`, a condition other than `None` or a key;
    - `append` is always retried;
    - `move_with` is retried with a key or a `target_if_match`.
  - Every retry reuses the same key.
  - `content_length` sends a `Content-Length` header (the server answers `413` before any upload when it is too large) and sets the upload deadline. A `Bytes` body's length is used when `content_length` is `None`.

- [ ] **Step 1: Write the failing tests**

Append to `tests/client.rs` (add `use mindmount_client::{Uuid, WriteCondition, WriteOptions};`, `use mindmount_proto::api::MoveRequest;`, `use axum::body::Body as AxumBody;`, `use axum::extract::Request;`, `use axum::response::IntoResponse;`; `AtomicUsize` and `Ordering` are already imported by Task 1):

```rust
fn if_match(tag: &str) -> WriteOptions {
    WriteOptions {
        condition: WriteCondition::IfMatch(tag.to_owned()),
        ..WriteOptions::default()
    }
}

#[tokio::test]
async fn conditional_writes_report_conflicts() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let first = fs.put(&p("/w.md"), "v1", None).await.unwrap();
    let etag = first.etag.unwrap();

    let second = fs
        .put_with(&p("/w.md"), "v2".into(), &if_match(&etag))
        .await
        .unwrap();
    assert_eq!(second.version, Some(2));
    let stale = fs
        .put_with(&p("/w.md"), "v3".into(), &if_match(&etag))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::VersionConflict));
    let exists = fs
        .put_with(
            &p("/w.md"),
            "v3".into(),
            &WriteOptions {
                condition: WriteCondition::IfAbsent,
                ..WriteOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(exists.code(), Some(ErrorCode::VersionConflict));

    let current = second.etag.unwrap();
    let appended = fs
        .append(&p("/w.md"), "+".into(), &current, Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(fs.read(&p("/w.md")).await.unwrap().as_ref(), b"v2+");

    let stale_delete = fs.delete_with(&p("/w.md"), &if_match(&current)).await.unwrap_err();
    assert_eq!(stale_delete.code(), Some(ErrorCode::VersionConflict));
    fs.put(&p("/tmp.md"), "new", None).await.unwrap();
    let replace = MoveRequest {
        from: p("/tmp.md"),
        to: p("/w.md"),
        overwrite: true,
        target_if_match: appended.etag.clone(),
    };
    fs.move_with(&replace, None).await.unwrap();
    assert_eq!(fs.read(&p("/w.md")).await.unwrap().as_ref(), b"new");
}

/// How the first response to a `method` request is lost.
#[derive(Debug, Clone, Copy)]
enum Loss {
    /// Answered with `502` instead.
    Status,
    /// The real status and headers arrive, then the connection is cut before the body.
    CutBody,
}

/// Forwards every request to `upstream`, except that the first request with `method` is
/// forwarded (so the server applies it) and its response is then lost as `loss` says.
/// Returns the URL and the number of `method` requests seen.
async fn lossy_proxy(upstream: String, method: Method, loss: Loss) -> (String, Arc<AtomicUsize>) {
    let lost = Arc::new(AtomicUsize::new(0));
    let counter = lost.clone();
    let http = reqwest::Client::new();
    let app = Router::new().fallback(move |request: Request| {
        let (upstream, http, counter, method) =
            (upstream.clone(), http.clone(), counter.clone(), method.clone());
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut forward = http.request(
                parts.method.clone(),
                format!("{upstream}{}", parts.uri),
            );
            for (name, value) in &parts.headers {
                if name != "host" {
                    forward = forward.header(name, value);
                }
            }
            let response = forward.body(body).send().await.unwrap();
            let first = parts.method == method && counter.fetch_add(1, Ordering::SeqCst) == 0;
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.unwrap();
            let body = match (first, loss) {
                (true, Loss::Status) => return StatusCode::BAD_GATEWAY.into_response(),
                // The headers (with the real content-length) go out, then the body fails,
                // so the server-side connection is aborted mid-response.
                (true, Loss::CutBody) => AxumBody::from_stream(futures::stream::once(async {
                    Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other("response cut"))
                })),
                (false, _) => AxumBody::from(bytes),
            };
            let mut answer = (status, body).into_response();
            *answer.headers_mut() = headers;
            answer
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, lost)
}

fn through(proxy: &str, app: &TestApp) -> Client {
    Client::with_config(
        proxy.to_owned(),
        Auth::Open {
            tenant: app.tenant.clone(),
            principal: None,
            groups: vec![],
            scope: None,
        },
        fast_config(3),
    )
}

#[tokio::test]
async fn a_lost_write_response_is_answered_by_the_retry() {
    let app = TestApp::spawn().await;
    let direct = client(&app);
    let etag = direct.put(&p("/l.md"), "v1", None).await.unwrap().etag.unwrap();

    let (proxy, lost) = lossy_proxy(app.base_url.clone(), Method::PUT, Loss::Status).await;
    let fs = through(&proxy, &app);
    let options = WriteOptions {
        condition: WriteCondition::IfMatch(etag),
        idempotency_key: Some(Uuid::new_v4()),
        ..WriteOptions::default()
    };
    let written = fs.put_with(&p("/l.md"), "v2".into(), &options).await.unwrap();
    assert_eq!(written.version, Some(2));
    assert_eq!(lost.load(Ordering::SeqCst), 2);

    let (proxy, _) = lossy_proxy(app.base_url.clone(), Method::POST, Loss::Status).await;
    let fs = through(&proxy, &app);
    let appended = fs
        .append(&p("/l.md"), "+".into(), written.etag.as_deref().unwrap(), Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(appended.version, Some(3));
    assert_eq!(direct.read(&p("/l.md")).await.unwrap().as_ref(), b"v2+");

    let (proxy, _) = lossy_proxy(app.base_url.clone(), Method::DELETE, Loss::Status).await;
    let fs = through(&proxy, &app);
    let delete = WriteOptions {
        condition: WriteCondition::IfMatch(appended.etag.unwrap()),
        idempotency_key: Some(Uuid::new_v4()),
        ..WriteOptions::default()
    };
    fs.delete_with(&p("/l.md"), &delete).await.unwrap();
}

/// Task 1's retry boundary includes the body: the headers of a committed write arrive, the
/// body does not, and the retry (same key) gets the first result instead of a conflict.
#[tokio::test]
async fn a_keyed_write_whose_response_body_is_cut_is_answered_by_the_retry() {
    let app = TestApp::spawn().await;
    let direct = client(&app);
    let etag = direct.put(&p("/c.md"), "v1", None).await.unwrap().etag.unwrap();
    let (proxy, seen) = lossy_proxy(app.base_url.clone(), Method::PUT, Loss::CutBody).await;
    let fs = through(&proxy, &app);
    let options = WriteOptions {
        condition: WriteCondition::IfMatch(etag),
        idempotency_key: Some(Uuid::new_v4()),
        ..WriteOptions::default()
    };
    let written = fs.put_with(&p("/c.md"), "v2".into(), &options).await.unwrap();
    assert_eq!(written.version, Some(2), "the replayed first result");
    assert_eq!(seen.load(Ordering::SeqCst), 2, "sent twice, applied once");
    assert_eq!(direct.read(&p("/c.md")).await.unwrap().as_ref(), b"v2");
}
```

(`futures` is already a dependency of `mindmount-server`, so its tests can use it.)

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test client conditional_writes lost_write keyed_write`
Expected: compile errors: `WriteOptions`, `put_with`, `append`, `delete_with`, `move_with` do not exist.

- [ ] **Step 3: Implement**

In `crates/mindmount-client/src/lib.rs` (add `pub use uuid::Uuid;` near `pub use reqwest;`):

```rust
const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
const ANY_ETAG: &str = "*";

/// The precondition a write carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WriteCondition {
    #[default]
    None,
    /// The file must still be at this ETag.
    IfMatch(String),
    /// The file must not exist yet.
    IfAbsent,
}

#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    pub condition: WriteCondition,
    /// Names the operation, so that a retry after a lost response gets its result.
    pub idempotency_key: Option<Uuid>,
    pub media_type: Option<String>,
    /// The body's length, when the body is a stream: sent as `Content-Length`, and it sets the
    /// upload deadline.
    pub content_length: Option<u64>,
}

impl WriteOptions {
    /// A write is safe to send again when its condition or key stops a second effect.
    fn retry(&self) -> Retry {
        if self.condition != WriteCondition::None || self.idempotency_key.is_some() {
            Retry::Yes
        } else {
            Retry::No
        }
    }

    fn apply(&self, mut builder: RequestBuilder) -> RequestBuilder {
        builder = match &self.condition {
            WriteCondition::None => builder,
            WriteCondition::IfMatch(tag) => builder.header(reqwest::header::IF_MATCH, tag),
            WriteCondition::IfAbsent => builder.header(reqwest::header::IF_NONE_MATCH, ANY_ETAG),
        };
        if let Some(key) = self.idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY_HEADER, key.to_string());
        }
        if let Some(media_type) = &self.media_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, media_type);
        }
        if let Some(length) = self.content_length {
            builder = builder.header(reqwest::header::CONTENT_LENGTH, length);
        }
        builder
    }
}
```

In `impl Client`:

```rust
    /// Uploads `body` under `opts`. A streamed body (`Body::wrap_stream`) is sent once; a
    /// `Bytes` body is retried when the write is conditional or keyed.
    pub async fn put_with(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        opts: &WriteOptions,
    ) -> Result<EntryMeta> {
        let length = opts
            .content_length
            .or_else(|| body.as_bytes().map(|bytes| bytes.len() as u64));
        let mut builder = opts.apply(self.request(Method::PUT, &Self::file_url(path)).body(body));
        if let Some(timeout) = self.upload_timeout(length) {
            builder = builder.timeout(timeout);
        }
        self.json(builder, opts.retry()).await
    }

    /// Adds `bytes` to the end of the version `if_match` names.
    pub async fn append(
        &self,
        path: &FsPath,
        bytes: Bytes,
        if_match: &str,
        idempotency_key: Uuid,
    ) -> Result<EntryMeta> {
        let length = bytes.len() as u64;
        let mut builder = self
            .request(Method::POST, &format!("{}?append", Self::file_url(path)))
            .header(reqwest::header::IF_MATCH, if_match)
            .header(IDEMPOTENCY_KEY_HEADER, idempotency_key.to_string())
            .body(bytes);
        if let Some(timeout) = self.upload_timeout(Some(length)) {
            builder = builder.timeout(timeout);
        }
        self.json(builder, Retry::Yes).await
    }

    pub async fn delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()> {
        let builder = opts.apply(self.metadata_request(Method::DELETE, &Self::file_url(path)));
        self.send_buffered(builder, opts.retry()).await?.checked()?;
        Ok(())
    }

    pub async fn move_with(
        &self,
        request: &MoveRequest,
        idempotency_key: Option<Uuid>,
    ) -> Result<MoveResponse> {
        let mut builder = self.metadata_request(Method::POST, "/v1/move").json(request);
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY_HEADER, key.to_string());
        }
        let retry = if idempotency_key.is_some() || request.target_if_match.is_some() {
            Retry::Yes
        } else {
            Retry::No
        };
        self.json(builder, retry).await
    }
```

- [ ] **Step 4: README**

In `apps/mindmount/README.md`, after the bullet list of the "API" section, add:

```markdown
Conditional and retried requests:

- `If-Match` on `GET`/`HEAD` (also with `Range`) serves only that version; `412` otherwise.
- `PUT`, `DELETE`, `POST /v1/move` and appends accept `Idempotency-Key: <uuid>`. A retry
  with the same key after a lost response gets the first attempt's result (kept 24 h,
  `jobs.idempotency_retention_secs`).
- `POST /v1/files/{path}?append` with `If-Match` adds the body to the end of that version.
- `POST /v1/move` with `overwrite: true` and `target_if_match` replaces the destination only
  while it is still that version.
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test client`
Expected: PASS.

- [ ] **Step 6: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-client crates/mindmount-server/tests/client.rs README.md
git commit -m "feat(mindmount): client conditional, idempotent writes and append

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: Resumable subtree reads (`read-batch` prefix mode)

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`ReadBatchRequest`, `ReadBatchSummary`)
- Modify: `crates/mindmount-server/src/store/batch.rs`
- Modify: every `ReadBatchRequest {` / `ReadBatchSummary {` literal (`tests/batch.rs`, `tests/isolation.rs`, `src/store/batch.rs`)
- Modify: `crates/mindmount-client/src/lib.rs`, `apps/mindmount/README.md`
- Test: `tests/batch.rs`, `tests/client.rs`, `tests/isolation.rs`

**Interfaces:**
- Consumes: `read_batch`, `read_prefix`, `Budget`, `Candidate`, `fill_lines`, `link_target_visible`, `stored_path`, `FsPath::{rebase, is_same_or_descendant_of}`.
- Produces:
  - Proto `ReadBatchRequest`, all three new fields `#[serde(default)]`, the options skipped when `None`:
    - `cursor: Option<String>`
    - `inline_max_bytes: Option<u64>`
    - `include_links_and_anchors: bool`
  - Proto `ReadBatchSummary.next_cursor: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).
  - Client:
    - `pub struct ReadBatchPrefixRequest { pub prefix: FsPath, pub cursor: Option<String>, pub inline_max_bytes: u64, pub max_bytes: Option<u64> }`
    - `pub struct ReadBatchPage { pub items: Vec<ReadBatchItem>, pub next_cursor: Option<String> }`
    - `Client::read_batch_page(&self, request: &ReadBatchPrefixRequest) -> Result<ReadBatchPage>` (always sets `include_links_and_anchors: true`).
- Rules:
  - `cursor` and `include_links_and_anchors` are prefix-mode only; with `paths` they are `400`.
  - `cursor` must be a path strictly under the requested prefix (`400` otherwise). The walk resumes after it, in byte order on the `(tenant_id, path)` index.
  - `inline_max_bytes` applies in both modes. Inline content larger than it is left out (metadata only); `0` gives metadata only.
  - With `include_links_and_anchors`, the walk also returns:
    - links whose carrier is readable and whose target is visible (`link_target_visible`, which also enforces the token's paths);
    - anchors whose carrier is readable.

    Unreadable anchors are skipped, as `list` treats them; their readable descendants still appear. Neither carries content.
  - When the response is cut by the byte budget or the line cap, the summary's `next_cursor` is the last item's path. If not even one item fits, the request is `413 too_large`. `next_cursor` is absent when the walk is complete, and always absent in paths mode.

- [ ] **Step 1: Add the fields and update literals**

In `crates/mindmount-proto/src/api.rs`:

```rust
/// Exactly one of `paths` and `prefix`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadBatchRequest {
    pub paths: Option<Vec<FsPath>>,
    pub prefix: Option<FsPath>,
    /// Response budget; defaults to, and is capped by, the server's `read_batch_max_bytes`.
    pub max_bytes: Option<usize>,
    /// Prefix mode: continue after this path, the `next_cursor` of the previous response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Inline content larger than this is left out; `0` returns metadata only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_max_bytes: Option<u64>,
    /// Prefix mode: also return links and readable anchors, not only files.
    #[serde(default)]
    pub include_links_and_anchors: bool,
}
```

```rust
pub struct ReadBatchSummary {
    pub complete: bool,
    /// Prefix mode, when `complete` is false: pass it as `cursor` to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}
```

Update every literal (`grep -rn "ReadBatchRequest {\|ReadBatchSummary {" crates`): requests gain `cursor: None, inline_max_bytes: None, include_links_and_anchors: false`; summaries gain `next_cursor: None`.

- [ ] **Step 2: Write the failing tests**

Append to `tests/batch.rs` (reuse `read_batch`, `prefix_request`, `shown_paths`, `is_complete`, `error_of`; add `use common::{JwtIssuer, restrict};` and `use mindmount_proto::types::NodeKind;` if missing):

```rust
fn subtree_request(prefix: &str, cursor: Option<&str>, inline_max: Option<u64>) -> ReadBatchRequest {
    ReadBatchRequest {
        paths: None,
        prefix: Some(FsPath::parse(prefix).unwrap()),
        max_bytes: None,
        cursor: cursor.map(str::to_owned),
        inline_max_bytes: inline_max,
        include_links_and_anchors: true,
    }
}

fn next_cursor(lines: &[ReadBatchLine]) -> Option<String> {
    lines.iter().find_map(|line| match line {
        ReadBatchLine::Summary(summary) => summary.next_cursor.clone(),
        ReadBatchLine::Item(_) => None,
    })
}

#[tokio::test]
async fn a_subtree_read_pages_through_everything_once_in_order() {
    let app = TestApp::spawn_with(|config| config.limits.batch_max_paths = 10).await;
    let mut expected = Vec::new();
    for i in 0..25 {
        let path = format!("/t/{:02}/f.md", i);
        app.root().put_text(&path, "x").await;
        expected.push(path);
    }
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let lines = read_batch(app.root(), &subtree_request("/t", cursor.as_deref(), Some(0))).await;
        seen.extend(shown_paths(&lines).iter().map(|path| path.to_string()));
        cursor = next_cursor(&lines);
        if cursor.is_none() {
            assert!(is_complete(&lines));
            break;
        }
    }
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn a_subtree_read_caps_inline_content() {
    let app = TestApp::spawn().await;
    app.root().put_text("/c/small.md", "abc").await;
    app.root().put_text("/c/large.md", &"z".repeat(100)).await;
    let lines = read_batch(app.root(), &subtree_request("/c", None, Some(10))).await;
    let items: Vec<_> = lines
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => Some((item.path.as_str().to_owned(), item.content.clone())),
            ReadBatchLine::Summary(_) => None,
        })
        .collect();
    assert_eq!(
        items,
        [
            ("/c/large.md".to_owned(), None),
            ("/c/small.md".to_owned(), Some("abc".to_owned()))
        ]
    );
    let metadata_only = read_batch(app.root(), &subtree_request("/c", None, Some(0))).await;
    assert!(metadata_only.iter().all(|line| match line {
        ReadBatchLine::Item(item) => item.content.is_none() && item.meta.is_some(),
        ReadBatchLine::Summary(_) => true,
    }));
}

#[tokio::test]
async fn a_subtree_read_returns_visible_links_and_readable_anchors() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/own.md", "x").await;
    add_anchor(&app, "/kb/empty").await;
    app.root().put_text("/other/far.md", "x").await;
    add_anchor(&app, "/other").await;
    app.add_link("/kb/alias", "/other", true).await;
    app.root().put_text("/secret/s.md", "x").await;
    restrict(&app, "/secret", "bob").await;
    app.add_link("/kb/hidden-alias", "/secret", true).await;

    let as_alice = read_batch(app.user("alice"), &subtree_request("/kb", None, None)).await;
    assert_eq!(
        shown_paths(&as_alice),
        ["/kb/alias", "/kb/empty", "/kb/own.md"],
        "the link to a hidden target is left out"
    );
    let kinds: Vec<NodeKind> = as_alice
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => item.meta.as_ref().map(|meta| meta.kind),
            ReadBatchLine::Summary(_) => None,
        })
        .collect();
    assert_eq!(kinds, [NodeKind::Link, NodeKind::Dir, NodeKind::File]);

    let files_only = read_batch(app.user("alice"), &prefix_request("/kb", None)).await;
    assert_eq!(shown_paths(&files_only), ["/kb/own.md"]);
}

#[tokio::test]
async fn a_subtree_read_reports_write_access() {
    let app = TestApp::spawn().await;
    app.root().put_text("/ro/f.md", "x").await;
    app.make_carrier("/ro", &[("user", "alice", true, false)]).await;
    let lines = read_batch(app.user("alice"), &subtree_request("/ro", None, None)).await;
    match &lines[0] {
        ReadBatchLine::Item(item) => assert!(!item.meta.as_ref().unwrap().can_write),
        other => panic!("{other:?}"),
    }
    let lines = read_batch(app.root(), &subtree_request("/ro", None, None)).await;
    match &lines[0] {
        ReadBatchLine::Item(item) => assert!(item.meta.as_ref().unwrap().can_write),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_subtree_cursor_must_lie_under_the_prefix() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    for cursor in ["/b/f.md", "/a", "not a path"] {
        let response = app
            .root()
            .request(Method::POST, "/v1/read-batch")
            .json(&subtree_request("/a", Some(cursor), None))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{cursor}");
    }
    let mut by_paths = paths_request(&["/a/f.md"]);
    by_paths.cursor = Some("/a/f.md".into());
    let response = app
        .root()
        .request(Method::POST, "/v1/read-batch")
        .json(&by_paths)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn a_subtree_read_too_small_for_one_entry_is_413() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/f.md", "x").await;
    let mut request = subtree_request("/a", None, None);
    request.max_bytes = Some(5);
    let response = app
        .root()
        .request(Method::POST, "/v1/read-batch")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(error_of(response).await.0, 413);
}

#[tokio::test]
async fn a_subtree_read_leaves_out_links_whose_target_is_outside_the_token_paths() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let token = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/kb"]));
    let admin = issuer.token(&app.tenant, "admin", common::ADMIN_SCOPES, None);
    for path in ["/kb/own.md", "/other/far.md"] {
        app.bearer(&admin, Method::PUT, &Actor::file_url(path))
            .body("x")
            .send()
            .await
            .unwrap();
    }
    let link = mindmount_proto::api::CreateLinkRequest {
        path: FsPath::parse("/kb/alias").unwrap(),
        target: FsPath::parse("/other").unwrap(),
        traverse: true,
    };
    app.bearer(&admin, Method::POST, "/v1/links")
        .json(&link)
        .send()
        .await
        .unwrap();
    let response = app
        .bearer(&token, Method::POST, "/v1/read-batch")
        .json(&subtree_request("/kb", None, None))
        .send()
        .await
        .unwrap();
    assert_eq!(shown_paths(&read_batch_lines(response).await), ["/kb/own.md"]);
}
```

In `tests/isolation.rs`, after the existing `by_prefix` probe:

```rust
    let subtree = ReadBatchRequest {
        paths: None,
        prefix: Some(p("/kept")),
        max_bytes: None,
        cursor: Some("/kept/a".into()),
        inline_max_bytes: Some(0),
        include_links_and_anchors: true,
    };
    let lines: Vec<ReadBatchLine> = ndjson_of(
        b.request(Method::POST, "/v1/read-batch", "/v1/read-batch")
            .json(&subtree)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        lines.iter().all(|line| matches!(line, ReadBatchLine::Summary(_))),
        "{lines:?}"
    );
```

Append to `tests/client.rs` (add `use mindmount_client::ReadBatchPrefixRequest;`):

```rust
#[tokio::test]
async fn subtree_pages_follow_the_cursor() {
    let app = TestApp::spawn_with(|config| config.limits.batch_max_paths = 4).await;
    let fs = client(&app);
    for i in 0..10 {
        fs.put(&p(&format!("/s/{i}.md")), "x", None).await.unwrap();
    }
    let mut request = ReadBatchPrefixRequest {
        prefix: p("/s"),
        cursor: None,
        inline_max_bytes: 0,
        max_bytes: None,
    };
    let mut paths = Vec::new();
    loop {
        let page = fs.read_batch_page(&request).await.unwrap();
        paths.extend(page.items.iter().map(|item| item.path.as_str().to_owned()));
        match page.next_cursor {
            Some(cursor) => request.cursor = Some(cursor),
            None => break,
        }
    }
    assert_eq!(paths.len(), 10);
    assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test batch subtree`
Expected: FAIL: no `next_cursor`, links and anchors are missing, and cursors are ignored.

- [ ] **Step 4: Implement**

In `src/store/batch.rs`:

```rust
/// One page of a prefix walk, after `$2`, before `$3`, of the kinds in `$6`.
pub const PREFIX_PAGE_SQL: &str = "SELECT {NODE_COLUMNS}, octet_length(n.content) AS content_bytes,
        t.acl_node_id AS target_carrier, t.kind AS target_kind
 FROM {NODE_FROM}
 WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3 AND n.kind = ANY($6)
   AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
 ORDER BY n.path LIMIT $5";

const FILE_KINDS: [&str; 1] = ["file"];
const ALL_KINDS: [&str; 3] = ["file", "link", "dir"];
```

`PrefixRow` gains:

```rust
    /// Carrier and kind of a link's target; `None` for other nodes.
    target_carrier: Option<Uuid>,
    target_kind: Option<String>,
```

`read_batch` validates the mode-specific fields and adds the cursor:

```rust
    if request.paths.is_some() && (request.cursor.is_some() || request.include_links_and_anchors) {
        return Err(AppError::invalid_request(
            "cursor and include_links_and_anchors need prefix mode",
        ));
    }
    // … existing dispatch …
    let next_cursor = match (&request.prefix, budget.complete) {
        (Some(_), false) => Some(last_item_path(&lines).ok_or_else(|| {
            AppError::too_large("max_bytes is too small for the next entry")
        })?),
        _ => None,
    };
    lines.push(ReadBatchLine::Summary(ReadBatchSummary {
        complete: budget.complete,
        next_cursor,
    }));
```

with

```rust
fn last_item_path(lines: &[ReadBatchLine]) -> Option<String> {
    lines.iter().rev().find_map(|line| match line {
        ReadBatchLine::Item(item) => Some(item.path.as_str().to_owned()),
        ReadBatchLine::Summary(_) => None,
    })
}
```

Pass `request` (not only `prefix`) into `read_prefix`, and pass `request.inline_max_bytes` into both walks, where each `Candidate::Entry` gets `content_bytes: content_bytes.filter(|bytes| inline_fits(*bytes, inline_max))`:

```rust
/// Whether inline content of `bytes` goes into the line under the request's cap.
fn inline_fits(bytes: usize, inline_max: Option<u64>) -> bool {
    inline_max.is_none_or(|max| bytes as u64 <= max)
}
```

In `read_prefix`:

```rust
    let (lower, upper) = resolved.physical.descendant_bounds();
    let mut after = match &request.cursor {
        None => lower,
        Some(raw) => {
            let cursor = FsPath::parse(raw).map_err(AppError::invalid_path)?;
            if cursor == *prefix || !cursor.is_same_or_descendant_of(prefix) {
                return Err(AppError::invalid_request(
                    "cursor must be a path under the prefix",
                ));
            }
            cursor.rebase(prefix, &resolved.physical).as_str().to_owned()
        }
    };
    let kinds: &[&str] = if request.include_links_and_anchors {
        &ALL_KINDS
    } else {
        &FILE_KINDS
    };
```

The page query becomes `sqlx::query_as(sqlx::AssertSqlSafe(PREFIX_PAGE_SQL.replace("{NODE_COLUMNS}", NODE_COLUMNS).replace("{NODE_FROM}", NODE_FROM)))`, keeping the binds and adding `.bind(kinds)` as `$6`. In the candidate loop, a link is kept only when its target is visible:

```rust
        for row in &page {
            if row.node.kind == "link" {
                let (Some(target_path), Some(carrier), Some(kind)) = (
                    row.node.target_path.as_deref(),
                    row.target_carrier,
                    row.target_kind.as_deref(),
                ) else {
                    continue;
                };
                let target_path = stored_path(target_path)?;
                if !link_target_visible(
                    &mut tx,
                    tenant,
                    caller,
                    &target_path,
                    carrier,
                    kind,
                    readable.as_deref(),
                )
                .await?
                {
                    continue;
                }
            }
            let can_write = cache
                .perm(&mut tx, tenant, caller, row.node.acl_node_id)
                .await?
                .write;
            candidates.push(Candidate::Entry {
                shown: stored_path(&row.node.path)?.rebase(&resolved.physical, prefix),
                node: &row.node,
                can_write,
                content_bytes: row
                    .content_bytes
                    .map(|bytes| usize::try_from(bytes).unwrap_or(0))
                    .filter(|bytes| inline_fits(*bytes, request.inline_max_bytes)),
            });
        }
```

`after` still advances to the page's last physical path. Skipped links never end a walk early: the loop stops only when a page is short or the budget stops.

- [ ] **Step 5: Client**

In `crates/mindmount-client/src/lib.rs` (import `ReadBatchItem`, `ReadBatchLine`, `ReadBatchRequest`):

```rust
/// One page of a subtree read, in path order.
#[derive(Debug, Clone)]
pub struct ReadBatchPrefixRequest {
    pub prefix: FsPath,
    /// `next_cursor` of the previous page; `None` starts at the beginning.
    pub cursor: Option<String>,
    /// Inline content larger than this is left out; `0` returns metadata only.
    pub inline_max_bytes: u64,
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ReadBatchPage {
    pub items: Vec<ReadBatchItem>,
    /// `None` once the subtree is complete.
    pub next_cursor: Option<String>,
}
```

```rust
    /// One page of files, links and readable anchors under `request.prefix`.
    pub async fn read_batch_page(&self, request: &ReadBatchPrefixRequest) -> Result<ReadBatchPage> {
        let body = ReadBatchRequest {
            paths: None,
            prefix: Some(request.prefix.clone()),
            max_bytes: request
                .max_bytes
                .map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX)),
            cursor: request.cursor.clone(),
            inline_max_bytes: Some(request.inline_max_bytes),
            include_links_and_anchors: true,
        };
        let lines: Vec<ReadBatchLine> = self
            .ndjson(self.request(Method::POST, "/v1/read-batch").json(&body), Retry::Yes)
            .await?;
        let mut page = ReadBatchPage {
            items: Vec::new(),
            next_cursor: None,
        };
        for line in lines {
            match line {
                ReadBatchLine::Item(item) => page.items.push(*item),
                ReadBatchLine::Summary(summary) => page.next_cursor = summary.next_cursor,
            }
        }
        Ok(page)
    }
```

README, in the "Conditional and retried requests" list from Task 6, add:

```markdown
- `POST /v1/read-batch` prefix mode pages with `cursor` (the previous response's
  `next_cursor`), caps inline content with `inline_max_bytes` (`0`: metadata only), and with
  `include_links_and_anchors` also returns links and readable anchors.
```

- [ ] **Step 6: Run the full suite**

Run: `cargo test --workspace`
Expected: PASS (the benchmark and the large-upload test stay ignored).

- [ ] **Step 7: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates README.md
git commit -m "feat(mindmount): resumable subtree reads with links, anchors and an inline cap

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Self-Review

**Spec coverage** (spec "Server and client changes"):

| Spec item | Task |
|---|---|
| 1. `can_write` in `read-batch` metadata | Already present (`Candidate::Entry.can_write`); asserted in Task 7 (`a_subtree_read_reports_write_access`) |
| 2. Move target condition | Task 4 |
| 3. Append | Task 5 (client: Task 6) |
| 4. Resumable subtree reads | Task 7 |
| 5. `If-Match` on `GET` | Task 2 |
| 6. `Idempotency-Key` | Task 3 (append: Task 5; client: Task 6) |
| Client: conditional put, not-modified GET, ranges, append, move condition, read-batch cursor, keys | Tasks 2, 6, 7 |
| Client: timeouts, stall timeout, retries, token file | Task 1 |
| Isolation, concealment, concurrency tests and OpenAPI per server change | Tasks 2–5, 7 |

**Placeholders:** none. Each code step shows the code. Literal updates name the grep that finds every site.

**Type consistency:** `RequestContext::with_idempotency_key`, `remember`, `recall`, `or_replay`, `ingest_limits`, `WriteOptions`, `WriteCondition`, `Fetched`, `ReadBatchPrefixRequest` and `ReadBatchPage` are each defined once and used with the same signatures in later tasks. The new `move_path` parameter is threaded through its only caller (`move_handler`).

---

## Produces for Plan 5

Final client surface (`mindmount-client`), exact, as implemented (checked against `crates/mindmount-client/src/lib.rs` at the end of Task 7):

```rust
pub use reqwest;
pub use uuid::Uuid;
pub type Result<T> = std::result::Result<T, ClientError>;

#[derive(Debug, Clone)]
pub struct RetryPolicy { pub attempts: u32, pub delays: Vec<Duration> }            // Default: 3; 100/400/1600 ms; the last delay repeats
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub request_timeout: Duration,          // 10 s: total deadline of stat, list, delete(_with), move_path, move_with
    pub connect_timeout: Duration,          // 2 s
    pub stall_timeout: Duration,            // 10 s: headers of a content read (read, read_response, get_if_changed,
                                            // read_range, read_batch_page) must arrive within it, and every
                                            // buffered body chunk of any call; no global read_timeout
    pub min_upload_bytes_per_sec: u64,      // 1 MiB/s: upload deadline = request_timeout + len / rate
    pub retry: RetryPolicy,
}                                                                                // Default
#[derive(Clone)]                                                                 // Debug redacts the bearer token
pub enum Auth {
    Bearer(String),
    TokenFile(PathBuf),
    Open { tenant: String, principal: Option<String>, groups: Vec<String>, scope: Option<String> },
}

#[derive(Debug, Clone)]
pub struct Client { /* private */ }
impl Client {
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Self;
    pub fn with_config(base_url: impl Into<String>, auth: Auth, config: ClientConfig) -> Self;

    pub async fn put_with(&self, path: &FsPath, body: reqwest::Body, opts: &WriteOptions) -> Result<EntryMeta>;
    pub async fn append(&self, path: &FsPath, bytes: Bytes, base_size: u64, if_match: &str, idempotency_key: Uuid) -> Result<EntryMeta>;
    pub async fn delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()>;
    pub async fn move_with(&self, request: &MoveRequest, idempotency_key: Option<Uuid>) -> Result<MoveResponse>;
    pub async fn get_if_changed(&self, path: &FsPath, if_none_match: Option<&str>) -> Result<Fetched>;
    pub async fn read_range(&self, path: &FsPath, range: std::ops::Range<u64>, if_match: &str) -> Result<Bytes>;
    pub async fn read_batch_page(&self, request: &ReadBatchPrefixRequest) -> Result<ReadBatchPage>;
    // unchanged signatures (they gain the per-call deadlines and, for reads, retries):
    pub async fn put(&self, path: &FsPath, body: impl Into<reqwest::Body>, content_type: Option<&str>) -> Result<EntryMeta>;
    pub async fn read(&self, path: &FsPath) -> Result<Bytes>;
    pub async fn read_response(&self, path: &FsPath) -> Result<reqwest::Response>;
    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta>;
    pub async fn list(&self, path: &FsPath, cursor: Option<&str>, limit: Option<usize>) -> Result<ListResponse>;
    pub async fn list_all(&self, path: &FsPath) -> Result<Vec<EntryMeta>>;
    pub async fn delete(&self, path: &FsPath) -> Result<()>;
    pub async fn move_path(&self, from: &FsPath, to: &FsPath, overwrite: bool) -> Result<MoveResponse>;
    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta>;
    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse>;
    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>>;
    pub async fn changes(&self, path: &FsPath, recursive: bool, limit: Option<usize>) -> Result<ChangesResponse>;
    pub async fn write_batch(&self, items: Vec<WriteBatchItem>) -> Result<WriteBatchResponse>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WriteCondition { #[default] None, IfMatch(String), IfAbsent }
#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    pub condition: WriteCondition,
    pub idempotency_key: Option<Uuid>,
    pub media_type: Option<String>,
    pub content_length: Option<u64>,
}
#[derive(Debug)]
pub enum Fetched { NotModified, Content { bytes: Bytes, etag: String } }
#[derive(Debug, Clone)]
pub struct ReadBatchPrefixRequest { pub prefix: FsPath, pub cursor: Option<String>, pub inline_max_bytes: u64, pub max_bytes: Option<u64> }
#[derive(Debug, Clone)]
pub struct ReadBatchPage { pub items: Vec<ReadBatchItem>, pub next_cursor: Option<String> }
// ReadBatchItem (proto): path, meta: Option<EntryMeta> (kind File/Link/Dir, can_write, etag, size_bytes,
// link_target, version, node_id, ...), content: Option<String>, error: Option<ErrorCode>.
// MoveRequest (proto): from, to, overwrite, target_if_match: Option<String>.

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    Api { status: u16, error: Option<ApiError> },   // .status() -> Option<u16>, .code() -> Option<ErrorCode>
    Timeout,                                        // a total deadline, a header deadline or a stalled body chunk
    Http(reqwest::Error),                           // connection and other transport errors
    Decode(serde_json::Error),                      // a response body (JSON or an NDJSON line) that does not parse
    TokenFile(std::io::Error),
    InvalidToken,
    MissingHeader(&'static str),
}
```

Retry behaviour Plan 5 relies on:
- Reads (`get_if_changed`, `read_range`, `read_batch_page`, `stat`, `list`, `read`) retry on connection errors, timeouts and `5xx`.
- The retry boundary includes reading the response body for every call except `read_response`: a connection cut or stalled after the headers is retried like one that failed before them, and a retried write reuses its idempotency key. When retries are exhausted (or not allowed), such a failure surfaces as `ClientError::Http` or `ClientError::Timeout` — an *unknown outcome* for a write, which Plan 5 keeps as a pending key.
- `put_with`, `delete_with` and `move_with` retry only with a key (a condition alone would turn a lost success into a false `412`, `404` or `409` on the retry); `append` always has a key, so it always retries. `append` takes the size of the version it is conditioned on (`base_size`): the server rewrites the whole file, so its deadline covers `base_size + bytes.len()`.
- A streamed `reqwest::Body` is sent once, whatever the options. To get retries for a large upload, pass a `Bytes` body, or handle the error and resend.
- After a successful first attempt whose response was lost, a retry with the same key gets the original status and body.
- With `Auth::TokenFile`, a `401` makes the client read the token file again and retry once.

Server behaviour Plan 5 relies on:
- `GET`/`HEAD /v1/files/{path}` with `If-Match` (and with `Range`) answers `412` when stale; `404` for missing or hidden.
- `PUT`, `DELETE`, `POST /v1/move` and `POST /v1/files/{path}?append` accept `Idempotency-Key`. A replay answers the recorded status and body (with `ETag`) when the retry fails with `412`, `404` or `409 already_exists`, and only to the same caller, for the same operation kind (append is its own kind) on the same paths, while the caller can still write those paths. A key reused for a different operation gets that operation's own error.
- `POST /v1/move` with `overwrite: true, target_if_match`:
  - `412` if the destination changed or no longer exists;
  - `400` if `target_if_match` comes without `overwrite`.
- Append needs `If-Match` (`400` without it) and returns the new `EntryMeta` with `200`.
- `read-batch` prefix mode:
  - `cursor`, `inline_max_bytes` and `include_links_and_anchors` (the client always sets the last one);
  - entries are in byte order of path;
  - a link entry has `meta.kind = Link` and `meta.link_target`, an anchor has `meta.kind = Dir`;
  - implicit folders are not entries, so the mount derives them from paths; an unreadable anchor is not an entry either, while readable content below it is;
  - a link is an entry only while its target is visible to the caller (readable and inside the token's paths);
  - a cut page's `next_cursor` is its last entry's path, and `next_cursor` is absent when complete;
  - the cursor must lie under the prefix (`400` otherwise); a cursor whose path no longer exists still resumes after it;
  - `read_batch_page` with a `max_bytes` too small for the next entry fails with `ClientError::Api { status: 413, .. }` (`too_large`), so the walk never stalls on an empty page.

Deviations from the contract file (`scratchpad/mount-plan-contract.md`), for the Plan 5 author:
1. `Auth::None` does not exist. Open mode is `Auth::Open { tenant, principal: None, groups: vec![], scope: None }`.
2. `Fetched::Content` carries `{ bytes, etag }`, not `{ bytes, meta }`: a file `GET` returns headers, not an `EntryMeta`. Use the size from `bytes.len()` and the version from the ETag (`mindmount_proto::types::parse_etag`).
3. `WriteOptions` has an extra field, `content_length: Option<u64>`, for streamed bodies.
4. `ClientConfig` has an extra field, `min_upload_bytes_per_sec`. `stall_timeout` applies to receiving bytes: it is a per-call header deadline for content reads and a per-chunk deadline for every buffered body, not a global reqwest `read_timeout`. An upload's deadline comes from its length; a streamed upload without `content_length` has no total deadline.
5. Idempotency results are stored in their own table, not on `changes` rows (see "Recorded deviations"; now in the spec). A replay additionally requires the same operation kind and paths and a still-writable caller.
6. `read_batch_page` returns one page at a time; the caller loops on `next_cursor`. It fails with `413` rather than returning an empty incomplete page. (Plain prefix requests without a cursor or `include_links_and_anchors` keep the old answer: `200`, no items, `complete: false`.)
