# Quality pass, theme 3 (Rust rules: types and errors) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Apply the open Rust-rule findings of the 2026-11-07 reviews to production code: errors keep their cause, ids and paths get their own types, enums replace loose options and flags, string-typed values become types, and logging happens in one place. Behaviour does not change.

**Architecture:**
- Six sections, run in this order: E (server errors keep their cause), N (newtype ids and the `Operation` bundle), P (typed paths and enums, server and client), M (mount types and errors), T (string-typed values and errors: server config, CLI, client), O (observability).
- E comes first because every later section builds errors with its constructors; N comes next because every later section uses its types. O comes last because it logs and records what the earlier sections typed.
- Tests change only where a signature changes, or where a task adds a test that pins the new type's rule.

**Tech Stack:** Rust 2024; axum, sqlx (Postgres with RLS), utoipa, figment; reqwest client; clap CLI; fuser mount; testcontainers through `mindmount-testkit`.

**Spec:** `docs/specs/2026-11-07-mindmount-quality-pass-design.md` (sections "Binding rules" and "Theme 3: Rust rules"). The evidence for every ID is in `docs/specs/2026-11-07-mindmount-quality-review.md`. Theme 2's plan (`docs/plans/2026-11-08-quality-pass-theme-2-refactors.md`) recorded the items it left for this theme; each section's Notes say where they went.

## Global Constraints

- No wire or API behaviour change. Status codes, JSON shapes and header names stay as they are. The OpenAPI document does not change; every task that touches a wire type proves it with a before/after dump (method: theme 2 plan Task 1, with an absolute `$PWD/target/...` output path).
  - Exception: an error message whose text is wrong today may change (`P-D02`). The error code and status stay the same.
  - The client crate's public Rust API may change (no users). The CLI's commands, flags and output do not change.
- External config keys and `MINDMOUNT_*` env vars do not change.
- Mount performance does not change: the e2e benchmark's request-count asserts must still pass.
- Mount lock order does not change: InodeLock → WriteState tokio mutex → std mutexes. A std mutex is never held across an await.
- Every task leaves the workspace green:
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the task's own test filters while working, then `cargo test --workspace` before the commit;
  - for mount and CLI changes, also `docker/dev/linux-check.sh`.
- Mount code is never mounted on the macOS host. `docker/mount-e2e/run.sh --bench` runs at the end of section M and at the end of the theme.
- Never run two `cargo test` at once.
- A test is deleted only when another test still covers its behaviour; the task names that test.
- No new dependencies or dev-dependencies. A crate uses only what its own `Cargo.toml` already lists.
- Follow the house style: match the surrounding code, comments only for a non-obvious why, named constants, early returns. Doc comments state the rule and its reason.
- Commits:
  - the message is `refactor(<crate>): <what changed>` (or `docs(...)` / `test(...)` when that is all the task does), ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage files by explicit path;
  - commit on branch `refactor/quality-pass-theme-3`, created from `main` at `0ccdf13`;
  - never push or open a PR without the user's go-ahead.

---

## Task order and labels

Tasks are numbered 1–54 for execution. Each heading keeps its section label; the notes and cross-references inside a section use the labels. The order is binding.

| Tasks | Section | Labels |
|---|---|---|
| 1–6 | E: errors keep their cause (server) | E1–E6 |
| 7–15 | N: newtype ids and the `Operation` bundle | N1–N9 |
| 16–22 | P: typed paths and enums (server, client) | P1–P7 |
| 23–34 | M: mount types and errors | M1–M12 |
| 35–49 | T: string-typed values and errors (server config, CLI, client) | T1–T15 |
| 50–54 | O: observability | O1–O5 |

The spec lists seven items in order. The plan keeps that order except that the mount's parts of items 4 and 6 are one section (M), so the mount's Docker checks and the e2e run happen once after a block of mount tasks (binding rule 6).

## Cross-section interfaces

Line numbers in each section are those of `0ccdf13`. A later task that edits a file an earlier section already changed names the code by its text, not by line. The sections were drafted in parallel against the names below; where a snippet in a later section disagrees with this table, **this table wins** and the implementer adapts the snippet.

| Produced by | Change | Used or touched by |
|---|---|---|
| E1 | `ErrorCode::as_str(self) -> &'static str` and `Display` in proto | E2; T1 replaces it with the macro-generated one (same strings) |
| E2 | `AppError` keeps a private `source`; `AppError::internal_from(context: &'static str, source)`, `with_source`, `report()`, `is_statement_timeout()`; `From<sqlx::Error>` keeps the cause; `trait DbContext<T> { fn db(self, op: &'static str) -> AppResult<T> }`; `AppError` no longer derives `thiserror::Error` | every later server section |
| E5, E6 | store queries end in `.await.db("<fn name>")?` | N, P, T snippets written before this: keep the `.db(..)` call when applying them |
| N1, N8 | proto `ids.rs`: `NodeId`, `CarrierId`, `OperationId` (Uuid), `ChangeId`, `Version` (i64), all `Copy + Eq + Hash + Display`; `ETag` with `From<String>`/`From<&str>` (no `FromStr`), `ETag::current(NodeId, Version)`, `ETag::snapshot(NodeId, ChangeId)`, `ETag::current_version() -> Option<(NodeId, Version)>`, `as_str`; `types::{etag, snapshot_etag, parse_etag}` are deleted in N8; `NodeId::as_carrier()`, `CarrierId::node()` | P, M, T |
| N2 | `auth::Identity { tenant_external_id, caller }`; `Caller.tenant` is removed; `Caller::root()` takes no argument | O2 |
| N3 | `store::ids::TenantId` (with `Display`); `TestApp::tenant_id()` replaces `tenant_uuid()` | P, T7, O2 |
| N4 | `store::operation::Operation { tenant: TenantId, caller: Caller, ctx: RequestContext }`, `Operation::with_idempotency_key`, `Operation::access()`; mutations take `op: &Operation`, reads take `(TenantId, &Caller)`; `api::extract::Mutation(pub Operation)`; `api::extract::Tenant { id: TenantId, caller }` stays for reads | P, T, O |
| N5 | `store::ids::Sha256::{of, from_bytes, as_bytes, to_hex}` | T |
| N7 | carrier fields are `carrier_id` in Rust (SQL columns keep their names); `store::audit::CarrierChange { from, to }` | P3, T6 |
| N9 | mount `Ino(pub u64)`, `Fh(pub u64)` in `attr.rs`, `Copy + Eq + Hash` | M |
| P1 | `FsPath` implements sqlx `Type`/`Decode` behind proto's `sqlx` feature; row types hold `FsPath`; `stored_path` is deleted | T5 |
| P3 | `store::access::Readable { All, Only(Arc<[CarrierId]>) }` with `allows()` and `sql_filter()` | — |
| P5 | the six `?path=` query structs are generic, `StatQuery<P = FsPath>` etc.; the server reads `Query<StatQuery<String>>` | — |
| P6 | client `Auth::Open(OpenIdentity { tenant, principal: Option<OpenPrincipal { name, groups }> })` | — |
| P7 | CLI `Command` holds a flattened `ApiCommand`; one exhaustive match | T11 (the one `connection.client()` call) |
| M1 | mount `From<PathError> for Errno` lists every variant | if a task adds a `PathError` variant, it adds the arm |
| M5, M12 | edit `crates/mindmount-cli/src/mount.rs` | T must not rewrite those lines |
| T11, T12 | edit the `errno_for` arm in `crates/mindmount-mount/src/errno.rs` (`Build(_)`, `Decode { .. }`) | after M1 |
| T1 | `wire_names!` gives `as_str`/`Display`/`FromStr` to `NodeKind`, `ChangeOp`, `PrincipalType`, `ErrorCode`, `TruncatedReason`; `mindmount_proto::names::UnknownName` | — |

## Decisions for the owner

- **R-client-cli-01 is done (T1), R-client-cli-03 is dropped.** The spec left both to this plan. Uniform `as_str`/`Display`/`FromStr` on the wire enums removes the serde round trip the CLI uses for wire names. One calling convention for the client's endpoints changes its public API without fixing a rule violation; the gap it names (`changes` cannot page) is a feature.
- **M10 changes two errno answers, only with a server that breaks the protocol.** mindmount always sends an ETag for a file. If a file record has no ETag, an `O_APPEND` open now fails with a logged `EIO` (today the open succeeds and the first save fails with `EIO`). If an append save's answer has no ETag, the state is marked lost and later calls get `ESTALE` (today the next save fails with `EIO`).

- **Invalid input is refused earlier in three places.** Each refuses only input that is already broken today; valid input behaves the same.
  - T15: a malformed `token mint --paths` value (relative, trailing `/`, `.` segment) is a usage error (exit 2). Today the CLI mints a token whose path the server can never match.
  - T3: `auth.issuers` with no key source, or `hs256` without `allow_hs256`, fails at config load instead of at `serve`; `blobs.endpoint` and `jwks_url` that are not URLs fail at load.

## Notes from the section authors

Each section starts with its authors' notes: the disposition of every ID (task, narrowed, or dropped with the reason), the rulings, and the order inside the section. Read them before the tasks they name.

### Section E: errors keep their cause (tasks E1–E6)

**Notes**

Dispositions:
- `R-server-api-01`: Tasks E2 (the field, constructors, `From<sqlx::Error>`) and E3 (the `internal(error.to_string())` sites, `BlobError::Storage`).
- `R-server-api-14`: Task E1 (`ErrorCode::as_str` + `Display` in proto) and Task E2 (`AppError`'s `Display`).
- `R-server-store-03`: Task E2 (the `DbContext` trait, `.db(op)`) and Tasks E5, E6 (the sweep over the query sites). Narrowed: the evidence also offers `#[instrument]` on store entry points. Not used here: a span has exited by the time `into_response` logs the error, so it cannot name the operation. The context must live in the error. Narrowed: `stored_path` does NOT put the raw path in the message, as the evidence asks. Logs deliberately never carry file paths (`request_spans_record_the_route_template_not_the_path`); it keeps the `PathError` as cause instead.
- `R-server-store-09`: Task E4. Narrowed: the `budgeted(conn, deadline, f)` helper is not added. The two detections become one (SQLSTATE 57014, decided once in `error.rs`); the repeated `limit_statement_time(..) == Exceeded` matches stay (each has a different "no time left" return value, so a helper would need a closure per call site). Behaviour change, intended by the evidence: a pool timeout or other 503 after the deadline is now an error, not a silent partial result.

Rulings:
- Ruling: `AppError` no longer derives `thiserror::Error`; it hand-writes `Display` and `Error::source`. — `thiserror`'s `#[source]` handling of `Option<Arc<dyn Error + Send + Sync>>` is not something to bet a task on, and the hand impl is 8 lines. — cost if wrong: none.
- Ruling: `Display` stays `code: message` and does NOT print the source. A new `AppError::report(&self) -> String` prints `code: message: cause: cause`. — logging both from `Display` and from a chain printer prints the cause twice. — cost if wrong: a log site that uses `%error` on an `AppError` loses the cause. E2 switches every such site (`jobs.rs`, listed in the task) to `report()`.
- Ruling: an error that carries a cause shows the operation through a private wrapper `Failed { operation, source }` (Display = the operation name, `source()` = the cause), used for the 503 database errors, whose `message` is the fixed public text. For `internal_from` the `message` field is the context itself (it is never sent; `public_message` hides it).
- Ruling: `BlobError::Storage` holds `object_store::Error` (`#[error("object storage error")]`, `#[source]`), as the evidence asks. `object_store` is already a server dependency. The `Display` of the variant does not repeat the cause.
- Ruling: the capture helper for log tests is a `#[cfg(test)]` module `src/log_capture.rs` (`tracing_subscriber::fmt` into an in-memory buffer, `with_default` for the closure). `tracing-subscriber` is already a server dependency (default features include `fmt`). The server has a tracing test setup only in `tests/openapi.rs` (a global span-field recorder, spans only, no events), so it cannot be reused for events. Integration tests cannot see `cfg(test)` items; Section O adds the same ~25 lines to `tests/common` only where it needs them.

Interface changes (reported to the controller): `interfaces.md` lists `source`, `internal_from`, `From<sqlx::Error>` and `ErrorCode::as_str`. E adds, all in `crates/mindmount-server/src/error.rs`: `AppError::with_source(self, source: impl Error + Send + Sync + 'static) -> Self`, `AppError::report(&self) -> String`, `AppError::is_statement_timeout(&self) -> bool`, `pub fn error_chain(error: &(dyn Error + 'static)) -> String`, `pub trait DbContext<T> { fn db(self, operation: &'static str) -> AppResult<T>; }` (implemented for `Result<T, sqlx::Error>`), `pub(crate) fn is_statement_timeout(error: &sqlx::Error) -> bool`. In proto: `impl Display for ErrorCode` next to `as_str`. `internal_from` and the `From<sqlx::Error>` impl are exactly as in `interfaces.md`.

Ordering: E1 → E2 → E3, E4 (independent of each other, both need E2) → E5 → E6 (E5 and E6 both need E2 only; E6 after E5 only to keep each diff small).

Other sections must know:
- N and P rewrite many of the lines E5/E6 touch. E runs first, so they rebase onto `.await.db("name")?`. The context string is the enclosing function's name; if N/P rename a function, the string stays (it is a log label, not an API).
- P replaces `stored_path` (`store/node.rs`) with a typed row load. P must keep the same shape of error: `AppError::internal_from("parsing a stored path", error)`.
- Section O removes the two logging `From` side effects (E leaves them in place so no failure goes unlogged between sections).
- `TenantId` is not used in any E code.

---

### Task E1: `ErrorCode::as_str` and `Display` (R-server-api-14)

**Files:**
- Modify: `crates/mindmount-proto/src/error.rs` (the `ErrorCode` enum, lines 4-20; tests at the end of the file)

**Interfaces:**
- Consumes: nothing.
- Produces: `ErrorCode::as_str(self) -> &'static str`; `impl std::fmt::Display for ErrorCode`. Strings equal the serde `snake_case` names.

- [ ] **Step 1: Test that pins the names.** Add to `error.rs` tests. It fails to compile until Step 2, which is the red step.

```rust
const ALL_CODES: [ErrorCode; 14] = [
    ErrorCode::InvalidPath,
    ErrorCode::InvalidRequest,
    ErrorCode::Unauthenticated,
    ErrorCode::Forbidden,
    ErrorCode::NotFound,
    ErrorCode::AlreadyExists,
    ErrorCode::NotADirectory,
    ErrorCode::IsADirectory,
    ErrorCode::LinkLoop,
    ErrorCode::ExternalKeyConflict,
    ErrorCode::VersionConflict,
    ErrorCode::TooLarge,
    ErrorCode::Unavailable,
    ErrorCode::Internal,
];

#[test]
fn the_name_of_a_code_is_its_wire_string() {
    for code in ALL_CODES {
        let wire = serde_json::to_value(code).unwrap();
        assert_eq!(wire, code.as_str());
        assert_eq!(code.to_string(), code.as_str());
    }
}
```

- [ ] **Step 2: Implement.** After the enum:

```rust
impl ErrorCode {
    /// The name on the wire. Matches the serde form; the test above pins it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidPath => "invalid_path",
            Self::InvalidRequest => "invalid_request",
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::NotADirectory => "not_a_directory",
            Self::IsADirectory => "is_a_directory",
            Self::LinkLoop => "link_loop",
            Self::ExternalKeyConflict => "external_key_conflict",
            Self::VersionConflict => "version_conflict",
            Self::TooLarge => "too_large",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
```

The `match` has no wildcard, so a new variant fails to compile here; `ALL_CODES` is the list the test walks (a new variant also needs a line there; the array length `14` makes a forgotten line a compile error only if the variant count is also bumped, so the test comment is the guard).

- [ ] **Step 3: OpenAPI proof.** `Display` and `as_str` do not touch the schema, but proto's `ErrorCode` has `ToSchema`. Dump before and after as the theme 2 plan's Task 1 does (`curl /v1/openapi.json` from a `TestApp`, or its dump helper) and `diff` the two files: no output.
- [ ] **Step 4: Run.** `cargo test -p mindmount-proto --lib`. Expected: pass. Then `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`.
- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-proto/src/error.rs
git commit -m "refactor(proto): ErrorCode has a wire name and Display

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task E2: `AppError` keeps a cause; `Display` prints the wire name (R-server-api-01, R-server-api-14, R-server-store-03)

**Files:**
- Modify: `crates/mindmount-server/src/error.rs` (struct at 19-32, `impl AppError` 73-184, `IntoResponse` 186-215, `From<sqlx::Error>` 217-241, tests 243-325)
- Create: `crates/mindmount-server/src/log_capture.rs` (`#[cfg(test)]`)
- Modify: `crates/mindmount-server/src/lib.rs` (add `#[cfg(test)] mod log_capture;`)
- Modify: `crates/mindmount-server/src/jobs.rs` (the `%error` sites on an `AppError`: in `run_once`, `tracing::warn!(%error, %tenant, "background jobs failed for a tenant")`; in `lead_pass`, `"could not try the job leader lock"` and `"background jobs failed"`; in `sweep_unreferenced_blobs`/`sweep_orphan_objects` the `%error` on a `BlobError` stay: they print a `BlobError`, not an `AppError`)
- Modify: `crates/mindmount-server/src/app.rs` (`warn_if_isolation_is_bypassed`, `"could not check whether the database role bypasses row-level security"`: `role_isolation()` returns an `AppResult`)

**Interfaces:**
- Consumes: `ErrorCode: Display` (E1).
- Produces (all in `error.rs`):

```rust
pub struct AppError { /* existing fields */, source: Option<Arc<dyn Error + Send + Sync>>, statement_timeout: bool }
pub fn internal_from(context: &'static str, source: impl Error + Send + Sync + 'static) -> Self
pub fn with_source(self, source: impl Error + Send + Sync + 'static) -> Self
pub fn report(&self) -> String
pub fn is_statement_timeout(&self) -> bool
pub fn error_chain(error: &(dyn Error + 'static)) -> String
pub trait DbContext<T> { fn db(self, operation: &'static str) -> AppResult<T>; }
pub(crate) fn is_statement_timeout(error: &sqlx::Error) -> bool   // free fn; the method above calls the field
```

(Rust allows a free function and a method with the same name. The free function takes `&sqlx::Error`.)

- [ ] **Step 1: Tests first (red).** Name the tests that pin today's behaviour and must stay green: `error::tests::obstruction_travels_as_a_response_extension_and_is_not_serialized` (the wire body has exactly `code, message, path, request_id`), `tests/it/errors.rs::retryable_database_errors_are_unavailable_with_retry_after`, `::other_database_errors_stay_internal`, `blobs::tests::storage_errors_do_not_reach_the_client`. Add the capture helper and new tests.

`src/log_capture.rs`:

```rust
//! Captures what `tracing` events print, so a test can assert on a log line.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Buffer {
    type Writer = Buffer;

    fn make_writer(&'a self) -> Buffer {
        self.clone()
    }
}

/// Runs `body` with a subscriber that prints every event (down to DEBUG) into memory, and
/// returns what `body` returned and the printed text. Covers only this thread, so use it
/// around synchronous code.
pub fn capture_logs<T>(body: impl FnOnce() -> T) -> (T, String) {
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let result = tracing::subscriber::with_default(subscriber, body);
    let text = String::from_utf8(buffer.0.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .expect("log output is UTF-8");
    (result, text)
}
```

New tests in `error.rs` (`mod tests`):

```rust
use crate::log_capture::capture_logs;

#[derive(Debug, thiserror::Error)]
#[error("disk exploded")]
struct DiskError;

#[test]
fn display_names_the_code_the_way_the_wire_does() {
    assert_eq!(AppError::unavailable("busy").to_string(), "unavailable: busy");
    assert_eq!(AppError::not_found("/x").to_string(), "not_found: not found");
}

#[test]
fn a_clone_keeps_the_cause() {
    let error = AppError::internal_from("loading a node", DiskError).clone();
    assert_eq!(error.source().unwrap().to_string(), "disk exploded");
    assert_eq!(error.report(), "internal: loading a node: disk exploded");
}

#[tokio::test]
async fn the_log_names_the_cause_and_the_response_does_not() {
    let (response, log) = capture_logs(|| {
        AppError::internal_from("loading a node", DiskError).into_response()
    });
    assert!(log.contains("loading a node"), "{log}");
    assert!(log.contains("disk exploded"), "{log}");

    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["message"], "internal error");
    assert!(!body.to_string().contains("disk exploded"), "{body}");
}

Database cases (`RowNotFound` is a plain `sqlx::Error` variant):

```rust
#[test]
fn a_database_error_keeps_its_cause_and_names_the_operation() {
    let error = Err::<(), _>(sqlx::Error::RowNotFound).db("fetch_node").unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    let report = error.report();
    assert!(report.contains("fetch_node"), "{report}");
    assert!(report.contains("no rows returned"), "{report}");

    let plain = AppError::from(sqlx::Error::RowNotFound);
    assert!(plain.report().contains("database"), "{}", plain.report());
}

#[test]
fn an_unavailable_database_keeps_its_cause_and_its_public_message() {
    let error = AppError::from(sqlx::Error::PoolTimedOut);
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert_eq!(error.message, "database unavailable");
    assert!(error.source().is_some());
    assert!(!error.is_statement_timeout());
}
```

(`use std::error::Error;` in the test module.) Run `cargo test -p mindmount-server --lib -- error::` and see the compile failure: that is red.

- [ ] **Step 2: The struct and `Display`.** Replace the `#[derive(Debug, Clone, thiserror::Error)] #[error(..)]` header (drop `use uuid::Uuid` only if nothing else in the file uses it: `Obstruction` still does, keep):

```rust
use std::error::Error;
use std::fmt;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub path: Option<String>,
    pub item_index: Option<usize>,
    pub retry_after_secs: Option<u64>,
    /// The node that caused a structural error ... (unchanged doc)
    pub obstruction: Option<Box<Obstruction>>,
    /// What went wrong underneath. Logged with the error, never sent: `public_message` and
    /// the response body do not read it. An `Arc` keeps `AppError` `Clone`, which the
    /// concealment middleware relies on.
    source: Option<Arc<dyn Error + Send + Sync>>,
    /// The database cancelled a statement at the search time budget. Search and tree walks
    /// answer a partial result for this and for nothing else.
    statement_timeout: bool,
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl Error for AppError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as &(dyn Error + 'static))
    }
}
```

In `AppError::new` add `source: None, statement_timeout: false`. `unavailable` keeps `..Self::new(..)`. Add builders and readers:

```rust
    /// An internal error whose `context` names the operation that failed (`"loading a
    /// node"`) and whose cause stays in the logs. The client still gets `internal error`.
    pub fn internal_from(
        context: &'static str,
        source: impl Error + Send + Sync + 'static,
    ) -> Self {
        Self::internal(context).with_source(source)
    }

    pub fn with_source(mut self, source: impl Error + Send + Sync + 'static) -> Self {
        self.source = Some(Arc::new(source));
        self
    }

    /// `code: message: cause: cause`, for logs.
    pub fn report(&self) -> String {
        let mut report = self.to_string();
        append_causes(&mut report, self.source());
        report
    }

    pub fn is_statement_timeout(&self) -> bool {
        self.statement_timeout
    }
```

and free functions:

```rust
/// `error` and every cause below it, joined with `: `.
pub fn error_chain(error: &(dyn Error + 'static)) -> String {
    let mut chain = error.to_string();
    append_causes(&mut chain, error.source());
    chain
}

fn append_causes(text: &mut String, mut cause: Option<&(dyn Error + 'static)>) {
    use std::fmt::Write;
    while let Some(error) = cause {
        let _ = write!(text, ": {error}");
        cause = error.source();
    }
}
```

- [ ] **Step 3: The log carries the chain.** In `IntoResponse`, replace

```rust
tracing::error!(message = %self.message, "internal error");
```

with

```rust
tracing::error!(error = %self.report(), "internal error");
```

(Section O widens this to every system failure.)

- [ ] **Step 4: `From<sqlx::Error>` and `DbContext`.** Replace lines 217-241:

```rust
/// What the log says when a query has no more specific name: `.db(operation)` gives one.
const DEFAULT_DB_OPERATION: &str = "database";
/// SQLSTATE of a statement cancelled by `statement_timeout`.
const STATEMENT_TIMEOUT_SQLSTATE: &str = "57014";

/// Deadlock, serialization failure, lock not available, query cancelled: the same request
/// can succeed when retried.
const RETRYABLE_SQLSTATES: [&str; 4] = ["40P01", "40001", "55P03", STATEMENT_TIMEOUT_SQLSTATE];

fn sqlstate(error: &sqlx::Error) -> Option<String> {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .map(|code| code.into_owned())
}

fn is_retryable(error: &sqlx::Error) -> bool {
    sqlstate(error).is_some_and(|code| RETRYABLE_SQLSTATES.contains(&code.as_str()))
}

/// The statement ran past `statement_timeout`: the search time budget ran out.
pub(crate) fn is_statement_timeout(error: &sqlx::Error) -> bool {
    sqlstate(error).is_some_and(|code| code == STATEMENT_TIMEOUT_SQLSTATE)
}

/// A database error with the operation that ran: the cause of an error whose message is
/// a fixed public text.
#[derive(Debug)]
struct DbFailure {
    operation: &'static str,
    source: sqlx::Error,
}

impl fmt::Display for DbFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.operation)
    }
}

impl Error for DbFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

impl AppError {
    fn from_db(operation: &'static str, error: sqlx::Error) -> Self {
        let unavailable = match &error {
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed => {
                Self::unavailable("database unavailable")
            }
            _ if is_statement_timeout(&error) => {
                tracing::warn!(%error, "retryable database error");
                Self {
                    statement_timeout: true,
                    ..Self::unavailable("database busy; retry")
                }
            }
            _ if is_retryable(&error) => {
                tracing::warn!(%error, "retryable database error");
                Self::unavailable("database busy; retry")
            }
            _ => return Self::internal_from(operation, error),
        };
        unavailable.with_source(DbFailure { operation, source: error })
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        Self::from_db(DEFAULT_DB_OPERATION, error)
    }
}

/// Names the database operation that failed, so the log says which query it was.
pub trait DbContext<T> {
    fn db(self, operation: &'static str) -> AppResult<T>;
}

impl<T> DbContext<T> for Result<T, sqlx::Error> {
    fn db(self, operation: &'static str) -> AppResult<T> {
        self.map_err(|error| AppError::from_db(operation, error))
    }
}
```

Both `tracing::warn!` lines are today's behaviour and stay until Section O removes them.

- [ ] **Step 5: Log sites that print an `AppError`.** Before → after, same shape at each:

```rust
// before (jobs.rs run_once)
tracing::warn!(%error, %tenant, "background jobs failed for a tenant");
// after
tracing::warn!(error = %error.report(), %tenant, "background jobs failed for a tenant");
```

Do the same for the `lead_pass` sites `"could not try the job leader lock"` and `"background jobs failed"`, and the `app.rs` isolation-check site. Leave `%error` where the value is a `BlobError`, `anyhow::Error` or `JoinError`. Check with `grep -n "%error" crates/mindmount-server/src/jobs.rs crates/mindmount-server/src/app.rs` and read each type.

- [ ] **Step 6: Run.**
  - `cargo test -p mindmount-server --lib -- error::` (the new tests pass, the obstruction tests still pass).
  - `cargo test -p mindmount-server --test it -- errors:: jobs::`.
  - `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`.
  - OpenAPI: the error body type is `ApiError`, unchanged; add no dump (no wire type is touched). The test `obstruction_travels_as_a_response_extension_and_is_not_serialized` pins the body's field list.
- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-server/src/error.rs crates/mindmount-server/src/log_capture.rs crates/mindmount-server/src/lib.rs crates/mindmount-server/src/jobs.rs crates/mindmount-server/src/app.rs
git commit -m "refactor(server): AppError keeps its cause and shows the wire name of its code

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task E3: the `to_string()` sites keep their cause (R-server-api-01)

**Files (current lines):**
- `crates/mindmount-server/src/api/idempotency.rs:88`
- `crates/mindmount-server/src/api/responses.rs:32`
- `crates/mindmount-server/src/store/idempotency.rs:113` (`to_json`)
- `crates/mindmount-server/src/store/settings.rs:50` (`get`)
- `crates/mindmount-server/src/store/ndjson.rs:27` (`line_bytes`)
- `crates/mindmount-server/src/store/tree.rs:83` (`join` in the folder walk)
- `crates/mindmount-server/src/store/node.rs:169-171` (`stored_path`)
- `crates/mindmount-server/src/store/history.rs:456, :458` (`try_into` and `u64::try_from`)
- `crates/mindmount-server/src/blobs/mod.rs:49-67` (`BlobError`, `From<BlobError>`, test at ~141), `crates/mindmount-server/src/blobs/s3.rs:22-27` (`map_error`)

**Interfaces:**
- Consumes: `AppError::internal_from`, `AppError::with_source`, `error_chain` (E2).
- Produces: `BlobError::Storage(object_store::Error)`.

- [ ] **Step 1: Pin today's behaviour.** `blobs::tests::storage_errors_do_not_reach_the_client` (code `Unavailable`, retry-after set, message `object storage unavailable`) must stay green with a new constructor. Existing integration tests for the other sites: `tests/it/idempotency.rs` (replay decodes `recall`), `tests/it/settings.rs` (get/put), `tests/it/history.rs` (restore reads a snapshot). They pin that the happy path is unchanged; nothing today pins the cause, which is what the E2 `the_log_names_the_cause_and_the_response_does_not` test already proves for the constructor.
- [ ] **Step 2: New test for the blob cause (red first).** Change the existing test to build the typed variant and add the cause assertion:

```rust
#[test]
fn storage_errors_do_not_reach_the_client() {
    let detail = "dispatch failure: http://s3.internal:9000/bucket/mindmount/tenants/t1/blobs/k";
    let cause = object_store::Error::Generic {
        store: "S3",
        source: detail.into(),
    };
    let error = AppError::from(BlobError::Storage(cause));
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.retry_after_secs.is_some());
    assert_eq!(error.message, "object storage unavailable");
    assert!(error.report().contains(detail), "{}", error.report());
}
```

- [ ] **Step 3: `BlobError`.**

```rust
#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("object not found")]
    NotFound,
    #[error("object storage error")]
    Storage(#[source] object_store::Error),
}

impl From<BlobError> for AppError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::NotFound => AppError::internal("blob object missing from storage"),
            BlobError::Storage(source) => {
                // The cause can name the endpoint, the bucket and tenant-bearing keys: it
                // goes to the log, never to the client.
                tracing::error!(error = %error_chain(&source), "object storage error");
                AppError::unavailable(STORAGE_UNAVAILABLE).with_source(source)
            }
        }
    }
}
```

(import `crate::error::error_chain`.) The log call is today's side effect with the full chain; Section O removes it.

`s3.rs`:

```rust
fn map_error(error: object_store::Error) -> BlobError {
    match error {
        object_store::Error::NotFound { .. } => BlobError::NotFound,
        other => BlobError::Storage(other),
    }
}
```

Other places that print a `BlobError` with `%error` (`jobs.rs` orphan delete, `sweep_unreferenced_blobs`) print `object storage error` only now, since `Display` no longer includes the cause. Change each of those two `tracing::warn!(%error, ..)` to `error = %error_chain(&error)`.

- [ ] **Step 4: the `to_string()` sites.** Before → after:

```rust
// api/idempotency.rs:88, api/responses.rs:32, store/idempotency.rs:113, store/ndjson.rs:27
.map_err(|error| AppError::internal(error.to_string()))
.map_err(|error| AppError::internal_from("<what was being done>", error))
```

with these contexts, in order: `"decoding a recorded result"`, `"writing an NDJSON line"`, `"encoding a value as JSON"`, `"measuring an NDJSON line"`.

```rust
// store/settings.rs:50
.map_err(|error| AppError::internal(format!("bad stored settings: {error}")))
.map_err(|error| AppError::internal_from("decoding the stored settings", error))

// store/node.rs stored_path and store/tree.rs:83
.map_err(|_| AppError::internal("invalid stored path"))
.map_err(|error| AppError::internal_from("parsing a stored path", error))

// store/history.rs:456 and :458
.map_err(|_| AppError::internal("snapshot hash is not 32 bytes"))
.map_err(|error| AppError::internal_from("reading a snapshot hash", error))   // TryFromSliceError
.map_err(|_| AppError::internal("snapshot size is negative"))
.map_err(|error| AppError::internal_from("reading a snapshot size", error))   // TryFromIntError
```

The `PathError` in `tree.rs:83` comes from `FsPath::join`, so it is the same `PathError`. Static-message sites that have no underlying error (`"tenant vanished"`, `"link without a target"`, ...) stay as `AppError::internal(..)`.

- [ ] **Step 5: grep that must return nothing.**

```bash
grep -rnE "AppError::internal\((error|e)\.to_string\(\)\)|AppError::internal\(format!" crates/mindmount-server/src
grep -rn "BlobError::Storage(.*to_string\|BlobError::Storage(String" crates/mindmount-server
```

- [ ] **Step 6: Run.** `cargo test -p mindmount-server --lib -- blobs:: error::`, `cargo test -p mindmount-server --test it -- idempotency:: settings:: history:: jobs:: blobs::`, then fmt, clippy, `cargo test --workspace`. `tests/it/ingest.rs` implements `BlobStore` with `BlobError` returns: it only uses `BlobError::NotFound` or stores; if it builds `Storage(..)`, adapt (grep showed none).
- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-server/src/api/idempotency.rs crates/mindmount-server/src/api/responses.rs crates/mindmount-server/src/store/idempotency.rs crates/mindmount-server/src/store/settings.rs crates/mindmount-server/src/store/ndjson.rs crates/mindmount-server/src/store/tree.rs crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/blobs/mod.rs crates/mindmount-server/src/blobs/s3.rs crates/mindmount-server/src/jobs.rs
git commit -m "refactor(server): internal and storage errors keep their cause

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task E4: one test for "ran out of the search budget" (R-server-store-09)

**Files:**
- Modify: `crates/mindmount-server/src/store/budget.rs` (lines 1-61)
- Modify: `crates/mindmount-server/src/store/tree.rs` (import at 11, `list_folder` at ~133-149)
- Modify: `crates/mindmount-server/src/store/search/mod.rs` (import at 20, `scope_verdict` match at ~197-205)
- Modify: `crates/mindmount-server/tests/it/errors.rs`

**Interfaces:**
- Consumes: `AppError::is_statement_timeout`, `error::is_statement_timeout(&sqlx::Error)` (E2).
- Produces: `ran_out_of_time(error: &AppError) -> bool` (no `deadline` parameter).

- [ ] **Step 1: Test first (red).** Extend `tests/it/errors.rs` (the existing `retryable_database_errors_are_unavailable_with_retry_after` loop already makes real SQLSTATE errors). Add:

```rust
#[tokio::test]
async fn only_a_cancelled_statement_is_marked_as_a_timeout() {
    let pool = common::app_pool().await;
    for sqlstate in RETRYABLE_SQLSTATES {
        let error = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DO $$ BEGIN RAISE EXCEPTION 'raised by test' USING ERRCODE = '{sqlstate}'; END $$"
        )))
        .execute(&pool)
        .await
        .unwrap_err();
        let marked = AppError::from(error).is_statement_timeout();
        assert_eq!(marked, sqlstate == "57014", "{sqlstate}");
    }
    assert!(!AppError::from(sqlx::Error::PoolTimedOut).is_statement_timeout());
}
```

It does not compile until E2's method exists and, after E2, it passes before this task changes `budget.rs`: that is fine, it pins the rule the next step relies on. The behaviour this task changes (a 503 that is not a timeout is no longer swallowed) is the reason for the test above: before this task such an error after the deadline was treated as a timeout.

- [ ] **Step 2: `budget.rs`.** Delete `STATEMENT_TIMEOUT_SQLSTATE` and the private `is_statement_timeout` (now in `error.rs`), drop the `ErrorCode` and `AppError` imports that become unused, and replace:

```rust
use crate::error::{AppError, AppResult, is_statement_timeout};

pub fn within_budget<T>(result: Result<T, sqlx::Error>) -> AppResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_statement_timeout(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A statement timeout that a shared helper already turned into an `AppError`. `From<sqlx::Error>`
/// marks it, so a pool timeout or any other 503 is not mistaken for a spent budget.
pub fn ran_out_of_time(error: &AppError) -> bool {
    error.is_statement_timeout()
}
```

`Instant` stays imported (used by `search_deadline`, `limit_statement_time`).

- [ ] **Step 3: call sites.**

```rust
// store/tree.rs list_folder
Err(error) if ran_out_of_time(&error, deadline) => Ok(None),
Err(error) if ran_out_of_time(&error) => Ok(None),
// store/search/mod.rs
Err(error) if ran_out_of_time(&error, deadline) => Ok(ScopeVerdict::OutOfTime),
Err(error) if ran_out_of_time(&error) => Ok(ScopeVerdict::OutOfTime),
```

`deadline` stays a parameter of both functions (still used by `limit_statement_time`).
- [ ] **Step 4: Run.** `cargo test -p mindmount-server --test it -- errors:: tree:: search:: history:: browse::`. The `search_time_budget = Duration::ZERO` tests (`tree.rs:168`, `search.rs:280`, `:626`) and the 1 ms history test (`history.rs:503`) cover the `Exceeded` and `within_budget` paths. The mid-query `ran_out_of_time` arm is covered by the marker test above plus `AppError::from` being the only producer; a real mid-query cancel needs a controllable slow statement, which no existing test builds, and none is added (Ruling: the marker test is the pin; cost if wrong: a regression in the two `Err(..) if ran_out_of_time` arms is caught only by review). Then fmt, clippy, `cargo test --workspace`.
- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-server/src/store/budget.rs crates/mindmount-server/src/store/tree.rs crates/mindmount-server/src/store/search/mod.rs crates/mindmount-server/tests/it/errors.rs
git commit -m "refactor(server): the search budget is spent only on a cancelled statement

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task E5: database errors name the operation, shared helpers (R-server-store-03)

**Files (functions that hold a query; one context per function, its own name):**
`store/node.rs` (`fetch_node`, `has_descendants`, and the four other queries in the file: read each enclosing `fn`), `store/acl.rs` (`make_carrier_locked`, `unmake_carrier_locked`, `replace_entries`, `repoint_descendants`, `remove_anchor_if_unused`, `load_entries`, `readable_carriers_within_paths`), `store/access.rs` (`readable_carrier_ids`, `carrier_perm`), `store/audit.rs` (`record_change`, `record_changes`, `record_snapshot`), `store/blob_rows.rs` (`claim_blob`, `blob_object_key`), `store/advisory_locks.rs` (`lock_paths`), `store/subtree.rs` (`subtree`), `store/external_key.rs`, `store/anchors.rs` (`put_anchor`, `insert_anchor`, `is_link_target`), `store/links.rs` (`create_link_locked`), `store/settings.rs` (`get`, `put`), `store/idempotency.rs` (`remember`, `recall`).

**Interfaces:**
- Consumes: `DbContext::db` (E2).
- Produces: nothing new. Every sqlx call in these functions ends `.await.db("<fn name>")?`.

- [ ] **Step 1: Pin.** The context is a log label; the behaviour pinned is the status/code mapping: `tests/it/errors.rs::retryable_database_errors_are_unavailable_with_retry_after` and `::other_database_errors_stay_internal`, and the whole `it` suite as regression. Add one test that the context appears (red first), in `tests/it/errors.rs`:

```rust
#[tokio::test]
async fn a_failing_query_names_the_store_function_that_ran_it() {
    let app = common::TestApp::spawn().await;
    let tenant = app.tenant_uuid().await;
    let mut conn = app.state.db.pool().acquire().await.unwrap();
    let missing = uuid::Uuid::new_v4();
    let error = mindmount_server::store::node::fetch_node(&mut conn, tenant, missing)
        .await
        .unwrap_err();
    assert!(error.report().contains("fetch_node"), "{}", error.report());
}
```

Adjust the call to the real `fetch_node` signature in the tree (read `store/node.rs` around the function; it takes a connection, the tenant and the node id today; after N the ids are typed, but E runs first). If `store::node` is not `pub` to the test crate, put the test as a `#[cfg(test)]` unit test next to `fetch_node` using `Db` from the testkit as sibling unit tests in `store/` do, or, if none exist, assert through the HTTP path with `app.owner_raw` deleting a node mid-request is not deterministic: in that case move the pin to the E2 test `a_database_error_keeps_its_cause_and_names_the_operation` and delete this step's test, and say so in the PR.
- [ ] **Step 2: Sweep.** One pattern. Before → after:

```rust
// before
let node = sqlx::query_as::<_, NodeRow>(&select_nodes("id = $2"))
    .bind(tenant)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
// after (inside fn fetch_node)
    .fetch_one(&mut *conn)
    .await
    .db("fetch_node")?;
```

Where a function holds two queries, both use the function's name. `use crate::error::DbContext;` in each file. Calls that return `Result<_, sqlx::Error>` and go through `within_budget` stay as they are. `tx.commit().await?`, `tx.rollback().await?`, `begin` stay `?` (context `database`; a failed commit is rare and the caller's function is on the span of the request).
- [ ] **Step 3: grep that must return nothing** (files of this task):

```bash
cd crates/mindmount-server
rg -U '(fetch_one|fetch_all|fetch_optional|execute)\(.*\)\s*\.await\?' src/store/node.rs src/store/acl.rs src/store/access.rs src/store/audit.rs src/store/blob_rows.rs src/store/advisory_locks.rs src/store/subtree.rs src/store/external_key.rs src/store/anchors.rs src/store/links.rs src/store/settings.rs src/store/idempotency.rs
```

- [ ] **Step 4: Run.** `cargo test -p mindmount-server --test it` (the whole binary; it is one binary), `cargo test -p mindmount-server --lib`, fmt, clippy, `cargo test --workspace`.
- [ ] **Step 5: Commit** (`git add` the files listed above, by path, and `crates/mindmount-server/tests/it/errors.rs` unless Step 1's test moved into `store/node.rs`).

```bash
git commit -m "refactor(server): store helpers name the database operation that failed

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task E6: database errors name the operation, the rest (R-server-store-03)

**Files:** `store/write.rs` (`upsert_node`, `nodes_below`), `store/moves.rs` (`apply_rebase`, `reject_link_inside_its_target`, `any_descendant`), `store/folders.rs` (`links_into_from_outside`, `delete_subtree`), `store/files.rs` (`read_inline_content`, `delete_file_locked`), `store/edit.rs` (`set_metadata`), `store/listing.rs` (`list_children`, `has_readable_descendant`, `existing_folders`), `store/history.rs` (`touch_snapshot_blob`, `list_versions`, `list_changes`, `current_location` and the other queries: read each enclosing `fn`), `store/search/mod.rs` (`load_scope_rows`), `store/search/grep.rs` (`grep_scope`), `store/search/glob.rs` (`glob_scope`), `store/budget.rs` (`limit_statement_time`), `store/batch/write.rs` (`locked_versions`, `key_holders`, `apply_updates`, `apply_inserts`), `store/batch/read.rs` (`read_prefix`, `inline_lengths`, `inline_contents`), `store/batch/lookup.rs` (`lookup`), `store/files.rs`, `store/tree.rs` (queries outside `visible_listing`), `jobs.rs` (`run_once`'s tenants query as `"list_tenants"`, `delete_unreferenced_batch`, `sweep_orphan_objects`, `prune_snapshots`, `prune_idempotency_keys`, `database_cutoff`), `tenancy.rs` and `db.rs` (every query: grep `rg -l "sqlx::query|query_as|query_scalar" src`).

**Interfaces:** Consumes `DbContext::db` (E2). Produces nothing.

- [ ] **Step 1: Pin.** Same suite as E5; no new test (E2's and E5's pin the mechanism).
- [ ] **Step 2: Sweep** with the E5 pattern. Where a `Result<_, sqlx::Error>` goes to `within_budget`, leave it (a timeout is not an error there).
- [ ] **Step 3: grep that must return nothing** (the whole crate; E5's files already clean):

```bash
cd crates/mindmount-server
rg -U '(fetch_one|fetch_all|fetch_optional|execute)\(.*\)\s*\.await\?' src
```

Any hit left must be a deliberate exception: list it in the PR with the reason (for example a query whose caller already maps the error).
- [ ] **Step 4: Run.** `cargo test -p mindmount-server --test it`, `--lib`, then fmt, clippy, `cargo test --workspace`. Also `cargo test -p mindmount-server --test query_plans` is untouched (SQL text is unchanged) but compiles the same crate: run it once.
- [ ] **Step 5: Commit** (`git add` each file by path).

```bash
git commit -m "refactor(server): every query names the operation it belongs to

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Section N: newtype ids and the `Operation` bundle (tasks N1–N9)

Line numbers are those of `0ccdf13` (theme 2 merged). Section E runs first and changes only
`AppError` (`crates/mindmount-server/src/error.rs` and the call sites of its constructors); a
step below that edits a file E also edited names the code by its text, not by line.

**Notes**

Per-ID disposition:
- `R-server-store-01`: Tasks N3 (`TenantId`), N5 (`Sha256`), N6 (`NodeId`, `CarrierId`,
  `Version`, `ChangeId`, `OperationId` inside the server), N7 (the audit constructors' carrier
  arguments, see below), N8 (the same types on the wire). Narrowed: the evidence's
  `api/files.rs` `AppendBase { node_id: Uuid, version: i64 }` and `error.rs`
  `link_carriers`/`node_carrier` are covered (N6); nothing is dropped.
- `R-client-cli-10`: Task N1 produces `ETag`; N6 uses it in the server; N8 puts it on the wire,
  in the client (`Fetched::Content.etag`, `WriteCondition::IfMatch`, `append`/`read_range`
  `if_match`, `get_if_changed`) and in the mount, and deletes `types::{etag, snapshot_etag,
  parse_etag}`.
- `R-client-cli-11`: Tasks N1 (types) and N8 (proto fields, client `read_at`, CLI). Narrowed
  for the CLI: the clap fields `--at`, `restore <change_id>` and `--if-version` stay `i64` and
  are converted where the request is built (Ruling below).
- `R-mount-rest-01`: Task N9 (`Ino(u64)`, `Fh(u64)` in `attr.rs`, the fuser conversions in
  `adapter.rs`). Only the two types and their sweep; the mount's other type work is section M.
- `SS-D06`: Tasks N2 (the tenant stops travelling twice), N4 (`Operation`).
- Theme 2 deferral "carrier-id names (`acl_node_id`, `carrier` → `carrier_id`) with
  `CarrierId`": Task N7.

Order: N1 → N2 → N3 → N4 → N5 → N6 → N7 → N8 → N9. N3 needs nothing from N2, but N2 first
keeps N3's `Tenant` edit a pure type change. N4 needs N3 (`Operation.tenant: TenantId`). N5 is
independent of N4 and comes after it only so N4's sweep and N5's sweep never touch the same
signature in one commit. N6 needs N1 and N3. N7 renames the fields N6 typed. N8 needs N1, N6
(server internals already typed, so the wire flip removes conversions instead of adding them).
N9 is independent of the rest and comes last so section M starts right after it.

Rulings:
- Ruling: `Caller.tenant` is removed. Authentication returns `Identity { tenant_external_id:
  String, caller: Caller }` (`auth/mod.rs`); the extractors resolve `tenant_external_id` to a
  `TenantId` once, and from then on only the id travels (`api::extract::Tenant.id`,
  `Operation.tenant`). — The external id is needed only to resolve the row id
  (`app.rs:41` is its one reader), so a `Caller` that still held it next to a resolved id would
  carry the tenant in two forms, which the spec forbids; making `Caller` hold the `TenantId`
  instead would make the authenticators (pure token checks) touch the database. — Cost if
  wrong: the `Authenticate` trait and two authenticators change back (about 30 lines).
- Ruling: `CarrierId` is a type of its own, not an alias of `NodeId`. A carrier is a node row
  (`nodes.acl_node_id` and `acl_entries.acl_node_id` reference `nodes.id`), so the conversions
  are explicit and lossless: `NodeId::as_carrier(self) -> CarrierId` where a node becomes or is
  used as a carrier (`set_acl`, `put_anchor`, `create_link`, `NodeRow::is_carrier`), and
  `CarrierId::node(self) -> NodeId` where a carrier's own row is loaded
  (`fetch_node(.., resolved.carrier_id.node())` in `get_acl`). — The evidence's bug class is a
  node id passed as a carrier (`ChangeRecord::acl(carrier, .., carrier, ..)`); one type would
  not catch it. — Cost if wrong: merging the two types later is a rename.
- Ruling: reads take `(state, tenant: TenantId, caller: &Caller, ..)`; only functions that also
  take a `RequestContext` take `op: &Operation`. — A read has no audit context; building one
  would mint an `operation_id` nothing records. The two remaining arguments now have distinct
  types and cannot be swapped. `api::extract::Tenant { id: TenantId, caller }` stays as the read
  extractors' bundle. — Cost if wrong: about 15 read signatures change again, mechanically.
- Ruling: functions that take `(tenant, request)` without a caller (`record_change`,
  `record_changes`, `audit_carrier_removed`, `audit_policy`, the `acl_audit_context` callers)
  keep `(TenantId, &RequestContext)`: several of them receive a derived context
  (`with_audit_fields`), not the operation's own.
- Ruling: `Operation::with_idempotency_key` replaces `Mutation::with_idempotency_key`, and the
  `KeyedOperation` parameter named `operation` in `or_replay`, `recall`, `still_writable` is
  renamed `keyed`, so `op` (the `Operation`) and `keyed` (what a retry replays) never read alike.
- Ruling: `ETag` is opaque text (`ETag(String)`, `serde(transparent)`), with `From<String>` and
  `From<&str>` in place of the `impl FromStr` the shared interfaces list. — HTTP clients compare
  tags, they do not read them, and a server can send any text; a fallible `FromStr` would make
  the client reject a response it accepts today (rule 1), and an infallible one is a `FromStr`
  that cannot fail. The one fallible read is `ETag::current_version(&self) -> Option<(NodeId,
  Version)>`, exactly today's `parse_etag` (trims, needs the quotes, `None` for a snapshot's
  `c` tag). — Cost if wrong: adding `FromStr` later is 5 lines.
- Ruling: the CLI's clap fields for change ids and versions stay `i64`; `lookup <ids>` becomes
  `Vec<NodeId>`. — clap parses `i64` with its own ranged parser, and a newtype would go through
  `FromStr` instead, so the error text for a bad number could change (rule 1: CLI output does
  not change). `NodeId::from_str` returns `uuid::Error`, the same error clap prints today
  through `Uuid`'s `FromStr`. — Cost if wrong: none at runtime; three `::new` calls.
- Ruling: the proto ids derive no `ToSchema`. Each wire field that holds one carries
  `#[cfg_attr(feature = "openapi", schema(value_type = ..))]` naming the old type with a full
  path (`uuid::Uuid`, `i64`, `String`). — utoipa renders a field of a non-primitive type as a
  `$ref` to a new component (`#/components/schemas/NodeId`), which changes the document; with
  `value_type` the derive sees exactly the tokens it saw before (`utoipa-gen` 6.0.1 matches
  `Uuid` and `i64` by last path segment, `schema_type.rs:65-95`), so the output is the same. The
  full path avoids a `use uuid::Uuid` that is unused when the `openapi` feature is off.
- Ruling: `Ino` and `Fh` have a public field (`pub struct Ino(pub u64)`), like fuser's
  `INodeNo(pub u64)`. — Unit tests name inode numbers as literals (`Ino(7)`); the type still
  keeps an inode number from being passed as a handle or an offset. The evidence's private
  field would need a constructor used only by tests.
- Ruling: the uuid ids' `Display` and the counters' `Display` print exactly the inner value
  (`Uuid`'s hyphenated form, `i64`'s decimal). `TenantId`'s `Display` likewise. — These strings
  are stored or compared: the RLS setting `mindmount.tenant`, blob keys
  (`{prefix}/tenants/{tenant}/blobs`), advisory lock keys, ETags, the mount's cache file names
  (`{node}-{version}-whole`). Each type has a unit test that pins it.
- Ruling: `Sha256` decoding checks the length (sqlx's `[u8; 32]` decoder does), so the test
  fixtures that store a 1-byte (`'\x00'`) or 16-byte (`md5`) "digest" are changed to a real
  SHA-256 (`sha256('x'::bytea)`, `sha256(int8send(i))`): N5 lists them. Production rows always
  hold 32 bytes (`ingest` and `write_batch` are the only writers).

For other sections:
- P: `store::access::Readable { All, Only(Arc<[CarrierId]>) }` replaces `Option<&[CarrierId]>` /
  `Option<Vec<CarrierId>>` (N6 types them; P changes the shape). Row structs hold typed ids after
  N6 and `carrier_id` names after N7.
- M: after N8 the mount's `ContentKey` is `{ node_id: NodeId, version: Version, chunk }` and
  every etag field is `ETag` (`WriteState.base_etag: Option<ETag>`, `FileTable` `served_etag`,
  `CachedWhole.etag`, `OpenFile.etag`); after N9 `Ino`/`Fh` are typed and `Handles` keys are
  `Fh`. M writes against these.
- T: tuple rows already hold typed ids after N6 (for example `(NodeId, ChangeId)` from
  `record_changes`); `FromRow` structs over them keep those types. N7 adds
  `#[sqlx(rename = "acl_node_id")]` on renamed fields of derived `FromRow` structs.
- O: the request span can record the tenant from `Tenant::with_scope` (`api/extract.rs`), where
  `TenantId` is first known; `TenantId: Display`.
- Every section: store mutation entry points take `op: &Operation`; reads take
  `(TenantId, &Caller)`.

---

### Task N1: proto: typed ids and `ETag` (R-server-store-01, R-client-cli-10, R-client-cli-11)

**Files:**
- Create: `crates/mindmount-proto/src/ids.rs`.
- Modify: `crates/mindmount-proto/src/lib.rs` (5 lines).

**Interfaces:**
- Consumes: nothing.
- Produces (re-exported from the crate root, `mindmount_proto::{..}`):
  - `NodeId`, `CarrierId`, `OperationId`: `new(Uuid) -> Self` (const), `new_v4() -> Self`,
    `From<Self> for Uuid`, `Display`, `FromStr<Err = uuid::Error>`; `serde(transparent)`;
    `sqlx(transparent)` behind `sqlx`. `NodeId::as_carrier(self) -> CarrierId`,
    `CarrierId::node(self) -> NodeId`.
  - `ChangeId`, `Version`: `new(i64) -> Self` (const), `get(self) -> i64` (const), `Display`;
    same derives.
  - `ETag`: `current(NodeId, Version)`, `snapshot(NodeId, ChangeId)`, `as_str(&self) -> &str`,
    `current_version(&self) -> Option<(NodeId, Version)>`, `From<String>`, `From<&str>`,
    `Display`; `serde(transparent)`.
- No existing code uses them yet; `types::{etag, snapshot_etag, parse_etag}` stay until N8.

Behaviour pinned: `types::tests::etag_round_trips` (the format N1 copies). New tests below pin
the serialized form and `Display`, which the wire and the stored strings depend on.

- [ ] **Step 1: Write the module with its tests**

`crates/mindmount-proto/src/ids.rs`:

```rust
//! Typed ids. Each wraps the value the wire and the database carry (a UUID or a 64-bit
//! integer) and serializes as that value, so the JSON stays the same; the type keeps one id
//! from being passed where another is expected. None derives `ToSchema`: a wire field names
//! its old type with `schema(value_type = ..)`, so the OpenAPI document does not change.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        #[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
        pub struct $name(Uuid);

        impl $name {
            pub const fn new(id: Uuid) -> Self {
                Self(id)
            }

            /// A fresh random id, for a row this process creates.
            pub fn new_v4() -> Self {
                Self(Uuid::new_v4())
            }
        }

        impl From<$name> for Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        /// The hyphenated UUID: ETags, lock keys and cache file names embed it.
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(raw).map(Self)
            }
        }
    };
}

macro_rules! counter_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        #[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
        pub struct $name(i64);

        impl $name {
            pub const fn new(value: i64) -> Self {
                Self(value)
            }

            pub const fn get(self) -> i64 {
                self.0
            }
        }

        /// The decimal number: ETags and cache file names embed it.
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

uuid_id!(
    /// A node: a file, link or anchor row. It stays the same across moves.
    NodeId
);
uuid_id!(
    /// A node whose ACL entries govern itself and the nodes that inherit from it
    /// (`acl_node_id`). Every carrier is a node; the conversions say where one is used as the
    /// other.
    CarrierId
);
uuid_id!(
    /// One request's change: every audit row the request writes shares it.
    OperationId
);
counter_id!(
    /// One row of the change log; also names the snapshot that change took.
    ChangeId
);
counter_id!(
    /// A node's version: 1 at creation, one more on every content or metadata write.
    Version
);

impl NodeId {
    /// This node as a carrier: it carries ACL entries, or it is the carrier a link is
    /// checked against.
    pub const fn as_carrier(self) -> CarrierId {
        CarrierId(self.0)
    }
}

impl CarrierId {
    /// The node that carries the entries.
    pub const fn node(self) -> NodeId {
        NodeId(self.0)
    }
}

/// An entity tag as the server sends it (`ETag`) and takes it (`If-Match`): the quoted
/// `"<node>:<version>"` of a file's current version, or `"<node>:c<change>"` of a snapshot.
/// A client compares tags and never reads them, so any text is a tag; `current_version` is
/// the one reading, for the server and for the mount's cache keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ETag(String);

impl ETag {
    pub fn current(node_id: NodeId, version: Version) -> Self {
        Self(format!("\"{node_id}:{version}\""))
    }

    /// The `c` keeps it distinct from every current tag, so a conditional write never
    /// accepts it.
    pub fn snapshot(node_id: NodeId, change_id: ChangeId) -> Self {
        Self(format!("\"{node_id}:c{change_id}\""))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The node and version a current-version tag names; `None` for a snapshot's tag, a
    /// weak tag, or text this server did not make.
    pub fn current_version(&self) -> Option<(NodeId, Version)> {
        let inner = self.0.trim().strip_prefix('"')?.strip_suffix('"')?;
        let (id, version) = inner.split_once(':')?;
        Some((id.parse().ok()?, Version(version.parse().ok()?)))
    }
}

impl From<String> for ETag {
    fn from(raw: String) -> Self {
        Self(raw)
    }
}

impl From<&str> for ETag {
    fn from(raw: &str) -> Self {
        Self(raw.to_owned())
    }
}

impl fmt::Display for ETag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ID: &str = "00000000-0000-0000-0000-000000000007";

    fn node() -> NodeId {
        ID.parse().unwrap()
    }

    #[test]
    fn ids_serialize_as_their_inner_value() {
        assert_eq!(serde_json::to_value(node()).unwrap(), json!(ID));
        assert_eq!(serde_json::from_value::<NodeId>(json!(ID)).unwrap(), node());
        assert_eq!(serde_json::to_value(Version::new(7)).unwrap(), json!(7));
        assert_eq!(
            serde_json::from_value::<ChangeId>(json!(42)).unwrap(),
            ChangeId::new(42)
        );
        assert_eq!(
            serde_json::to_value(ETag::from("\"x\"")).unwrap(),
            json!("\"x\"")
        );
    }

    #[test]
    fn display_is_the_inner_value() {
        assert_eq!(node().to_string(), ID);
        assert_eq!(node().as_carrier().to_string(), ID);
        assert_eq!(Version::new(7).to_string(), "7");
        assert_eq!(ChangeId::new(-1).to_string(), "-1");
    }

    #[test]
    fn a_carrier_is_the_same_node() {
        assert_eq!(node().as_carrier().node(), node());
        assert_eq!(Uuid::from(node().as_carrier()), Uuid::from(node()));
    }

    #[test]
    fn etag_round_trips() {
        let id = NodeId::new_v4();
        let tag = ETag::current(id, Version::new(7));
        assert_eq!(tag.as_str(), format!("\"{id}:7\""));
        assert_eq!(tag.current_version(), Some((id, Version::new(7))));
        assert_eq!(ETag::from(format!(" {tag} ")).current_version(), Some((id, Version::new(7))));
        assert_eq!(ETag::from("W/\"x\"").current_version(), None);
        assert_eq!(ETag::from("\"not-a-uuid:1\"").current_version(), None);
    }

    #[test]
    fn a_snapshot_tag_names_no_current_version() {
        let id = NodeId::new_v4();
        let tag = ETag::snapshot(id, ChangeId::new(9));
        assert_eq!(tag.as_str(), format!("\"{id}:c9\""));
        assert_eq!(tag.current_version(), None);
    }
}
```

`crates/mindmount-proto/src/lib.rs` becomes:

```rust
pub mod api;
pub mod error;
pub mod ids;
pub mod path;
pub mod types;
pub mod wire;

pub use ids::{CarrierId, ChangeId, ETag, NodeId, OperationId, Version};
```

- [ ] **Step 2: Run.** `cargo test -p mindmount-proto --lib ids::` — expected: 5 passed. Then
  `cargo test -p mindmount-proto` and `cargo check -p mindmount-server` (it builds proto with the
  `sqlx` and `openapi` features, which compiles the `sqlx(transparent)` derives). Then the full
  checks: `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --workspace`.

- [ ] **Step 3: Commit.**

```bash
git add crates/mindmount-proto/src/ids.rs crates/mindmount-proto/src/lib.rs
git commit -m "refactor(proto): typed ids and an ETag type

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N2: server: authentication returns an `Identity`; `Caller` loses `tenant` (SS-D06, part 1)

**Files:**
- Modify: `crates/mindmount-server/src/auth/mod.rs` (`Caller` `:49-57`, `Caller::root`
  `:59-70`, `Authenticate` `:102-106`).
- Modify: `crates/mindmount-server/src/auth/open.rs` (`authenticate` `:15-55`, tests `:57-140`).
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`authenticate` `:389-416`; in `mod tests`
  from `:425`, the tests that read the result of `authenticate`, e.g. `:481-497`, `:749-751`,
  `:771`).
- Modify: `crates/mindmount-server/src/app.rs` (`AppState::tenant_id` `:40-42`,
  `impl FromRequestParts for Caller` `:51-67`, `conceal_obstructions` `:133-155`,
  `answer_for_caller` `:155-166`).
- Modify: `crates/mindmount-server/src/api/extract.rs` (`Tenant::with_scope` `:31-41`,
  `FsPathParam` `:130-143`).
- Modify: `crates/mindmount-server/src/store/history.rs` tests (`alice()` `:538-546`,
  `Caller::root("t".into())` `:618`).
- Modify tests: `crates/mindmount-server/tests/it/concealment.rs` (`CountingAuthenticator`
  `:322-338`), `tests/it/access.rs` (`caller()` `:10-18`, `:144`), `tests/it/search.rs`
  (`:223-229`), `tests/it/audit.rs` (`:18-21`).

**Interfaces:**
- Produces: `auth::Identity { pub tenant_external_id: String, pub caller: Caller }` (`Debug,
  Clone`); `Authenticate::authenticate(&self, &HeaderMap) -> AppResult<Identity>`;
  `Caller::root() -> Caller` (no argument); `AppState::tenant_id(&self, external_id: &str)`;
  `impl FromRequestParts<AppState> for Identity` (replaces the impl for `Caller`).
- Removed: `Caller.tenant`.

Behaviour pinned (must pass unchanged in meaning; only the field access changes):
`auth::open::tests::no_headers_is_root_in_the_default_tenant`,
`auth::open::tests::identity_headers_behave_like_claims`, the `auth::jwt::tests` that assert
the tenant claim (`:496`), and the integration modules `concealment::` (the
authenticate-once test with `CountingAuthenticator`), `isolation::`, `tenancy::`, `scopes::`.

- [ ] **Step 1: Add `Identity`, drop `Caller.tenant`**

In `auth/mod.rs`, replace the `Caller` struct and `Caller::root` with:

```rust
/// What authentication establishes: the tenant the token or the identity headers name, by
/// its external id, and the caller inside it. The extractors resolve the external id to a
/// `TenantId` once; from then on only that id travels, so the tenant is never carried in two
/// forms.
#[derive(Debug, Clone)]
pub struct Identity {
    pub tenant_external_id: String,
    pub caller: Caller,
}

#[derive(Debug, Clone)]
pub struct Caller {
    pub principal: String,
    pub groups: Vec<String>,
    pub scopes: Scopes,
    /// Allowed path prefixes from the token; `None` means unrestricted.
    pub paths: Option<Vec<FsPath>>,
}

impl Caller {
    /// Open mode without identity headers: every scope and no path restriction, so the
    /// caller bypasses the ACL like any `fs:admin` caller.
    pub fn root() -> Self {
        Self {
            principal: ROOT_PRINCIPAL.to_owned(),
            groups: Vec::new(),
            scopes: Scopes::all(),
            paths: None,
        }
    }
```

and the trait method:

```rust
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Identity>;
```

- [ ] **Step 2: Authenticators**

`auth/open.rs`, before → after:

```rust
            return Ok(Caller::root(tenant));
```
```rust
            return Ok(Identity {
                tenant_external_id: tenant,
                caller: Caller::root(),
            });
```

```rust
        Ok(Caller {
            tenant,
            principal,
            groups,
            scopes,
            paths: None,
        })
```
```rust
        Ok(Identity {
            tenant_external_id: tenant,
            caller: Caller {
                principal,
                groups,
                scopes,
                paths: None,
            },
        })
```

`auth/jwt.rs` (`:410-416`):

```rust
        Ok(Identity {
            tenant_external_id: claims.tenant,
            caller: Caller {
                principal: claims.sub,
                groups: claims.groups,
                scopes: Scopes::parse(&claims.scope),
                paths,
            },
        })
```

Both files import `Identity` next to `Caller`. In their tests, the value from `authenticate`
is renamed `identity`; `caller.tenant` → `identity.tenant_external_id`, every other
`caller.<field>` → `identity.caller.<field>`, `caller.bypasses_acl()` →
`identity.caller.bypasses_acl()`.

- [ ] **Step 3: State, extractors and concealment**

`app.rs`:

```rust
impl AppState {
    pub async fn tenant_id(&self, external_id: &str) -> AppResult<Uuid> {
        self.tenants.resolve(&self.db, external_id).await
    }
```

`impl FromRequestParts<AppState> for Caller` becomes `for Identity`, with
`parts.extensions.get::<Identity>()` and `parts.extensions.insert(identity.clone())`; its body
is otherwise the same. `conceal_obstructions`: `caller` → `identity` (type `Option<Identity>`),
inserted into the extensions the same way; `answer_for_caller(&state, &identity, &obstruction)`:

```rust
async fn answer_for_caller(
    state: &AppState,
    identity: &Identity,
    obstruction: &Obstruction,
) -> AppResult<Option<AppError>> {
    let tenant = state.tenant_id(&identity.tenant_external_id).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    Access::new(tenant, &identity.caller)
        .obstruction_answer(&mut tx, obstruction)
        .await
}
```

The doc comment of `conceal_obstructions` says "the `Caller` extractor"; it becomes "the
`Identity` extractor".

`api/extract.rs`, `Tenant::with_scope`:

```rust
        let Identity {
            tenant_external_id,
            caller,
        } = Identity::from_request_parts(parts, state).await?;
        require(&caller)?;
        let id = state.tenant_id(&tenant_external_id).await?;
        Ok(Self { id, caller })
```

`FsPathParam::from_request_parts`:

```rust
        let Identity { caller, .. } = Identity::from_request_parts(parts, state).await?;
```

- [ ] **Step 4: Tests**

- `tests/it/concealment.rs`: `async fn authenticate(&self, headers: &HeaderMap) ->
  AppResult<Identity>`; import `Identity` in place of `Caller` if `Caller` is then unused.
- `tests/it/access.rs` `caller()`, `tests/it/search.rs:223`, `store/history.rs` `alice()`:
  delete the `tenant: ...` line of the `Caller` literal.
- `Caller::root(app.tenant.clone())` (`tests/it/access.rs:144`, `tests/it/audit.rs:19`) and
  `Caller::root("t".into())` (`store/history.rs:618`) → `Caller::root()`.

Afterwards both must return nothing:

```bash
grep -rn "caller\.tenant\|tenant: app\.tenant\|Caller::root([^)]" crates/mindmount-server
grep -rn "AppResult<Caller>" crates/mindmount-server
```

- [ ] **Step 5: Run.** `cargo test -p mindmount-server --lib auth::`, then
  `cargo test -p mindmount-server --test it -- concealment:: access:: search:: audit:: isolation:: tenancy:: scopes::`.
  Expected: all pass. Then the full checks (fmt, clippy, `cargo test --workspace`).

- [ ] **Step 6: Commit.**

```bash
git add crates/mindmount-server/src/auth/mod.rs crates/mindmount-server/src/auth/open.rs \
  crates/mindmount-server/src/auth/jwt.rs crates/mindmount-server/src/app.rs \
  crates/mindmount-server/src/api/extract.rs crates/mindmount-server/src/store/history.rs \
  crates/mindmount-server/tests/it/concealment.rs crates/mindmount-server/tests/it/access.rs \
  crates/mindmount-server/tests/it/search.rs crates/mindmount-server/tests/it/audit.rs
git commit -m "refactor(server): authentication returns an Identity, Caller no longer holds the tenant

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N3: server: `TenantId` (R-server-store-01, SS-D06)

**Files:**
- Create: `crates/mindmount-server/src/store/ids.rs`; `store/mod.rs` gets `pub mod ids;`.
- Modify (every `tenant: Uuid`, 137 sites; counts per file from
  `grep -rn "tenant: Uuid\|tenant_id: Uuid"`): `src/db.rs` (3: `tenant_tx`, `tenant_read_tx`,
  `scope_to_tenant`), `src/app.rs` (1), `src/tenancy.rs` (2, plus the two caches),
  `src/ingest.rs` (1), `src/jobs.rs` (6), `src/blobs/mod.rs` (2: `tenant_blob_prefix`,
  `BlobKey::for_new_blob`), `src/api/files.rs` (4), `src/api/idempotency.rs` (1),
  `src/api/extract.rs` (`Tenant.id`), `src/store/` `access.rs` (7), `acl.rs` (13),
  `advisory_locks.rs` (2), `anchors.rs` (5), `audit.rs` (3), `batch/lookup.rs` (1),
  `batch/read.rs` (6), `batch/write.rs` (10), `blob_rows.rs` (2), `edit.rs` (2),
  `external_key.rs` (1), `files.rs` (4), `folders.rs` (4), `history.rs` (5),
  `idempotency.rs` (3), `links.rs` (5), `listing.rs` (4), `locking.rs` (3), `moves.rs` (9),
  `node.rs` (6), `resolver.rs` (5), `search/glob.rs` (1), `search/grep.rs` (2),
  `search/mod.rs` (1), `settings.rs` (2), `stat.rs` (1), `subtree.rs` (1), `tree.rs` (1),
  `write.rs` (8).
- Modify tests: `tests/common/mod.rs` (`tenant_uuid` `:108-114` and its 50 callers across
  `tests/it/{access,links,audit,append,concurrency,batch,errors,resolver,files_write,jobs,search,settings}.rs`
  and `tests/query_plans.rs`), tenant ids minted in tests: `tests/it/locks.rs`
  (`:42,59,74,112`), `tests/it/blobs.rs` (`:31,72,82`), `tests/it/ingest.rs` (9 calls of
  `ingest(.., Uuid::new_v4(), ..)`), `tests/it/schema.rs` (`:38` and the other tenant ids it
  binds to `tenant_tx`), `tests/it/tenancy.rs` (`resolve` results), `tests/query_plans.rs`
  (`Seeded.tenant` `:127`), and the unit test in `src/blobs/mod.rs:121`.

**Interfaces:**
- Produces: `crate::store::ids::TenantId` (`pub`): `new(Uuid) -> Self` (const),
  `new_v4() -> Self`, `Display`; `Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type`
  (transparent). `TenantRegistry::resolve -> AppResult<TenantId>`,
  `AppState::tenant_id -> AppResult<TenantId>`, `AppState::settings(TenantId)`,
  `api::extract::Tenant { pub id: TenantId, pub caller: Caller }`,
  `Db::tenant_tx(TenantId)`, `Db::tenant_read_tx(TenantId)`. `TestApp::tenant_id() -> TenantId`
  replaces `TestApp::tenant_uuid()`.
- Note: `db.rs`, `tenancy.rs`, `blobs/mod.rs`, `ingest.rs`, `jobs.rs` import
  `crate::store::ids::TenantId`. `store/ids.rs` depends on nothing in the crate, so this adds no
  cycle; the interfaces fix its location in `store/`.

Behaviour pinned: the RLS setting, blob keys and lock keys embed the tenant as text; their
tests are `schema::` (RLS), `jobs::` and `blobs::` (blob prefixes), `locks::` and
`concurrency::` (lock keys), `tenancy::` (resolve and cache). The new unit test pins `Display`.

- [ ] **Step 1: Write `store/ids.rs`**

```rust
//! Server-side typed values: the resolved tenant (and, from N5, a content digest).

use std::fmt;

use uuid::Uuid;

/// A tenant's row id, resolved once per request from the external id the token names
/// (`TenantRegistry::resolve`). Every tenant-scoped query, transaction and key takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct TenantId(Uuid);

impl TenantId {
    pub const fn new(id: Uuid) -> Self {
        Self(id)
    }

    /// The id of a tenant this process creates.
    pub fn new_v4() -> Self {
        Self(Uuid::new_v4())
    }
}

/// The hyphenated UUID. Row-level security compares `mindmount.tenant` with this text, and
/// blob keys and advisory lock keys embed it, so it must stay exactly `Uuid`'s form.
impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_id_prints_as_its_uuid() {
        let id = Uuid::new_v4();
        assert_eq!(TenantId::new(id).to_string(), id.to_string());
    }
}
```

- [ ] **Step 2: Sweep `tenant: Uuid` → `tenant: TenantId`**

One pattern, every file in the list above:
- parameter and field types: `tenant: Uuid` → `tenant: TenantId` (and `tenant_id: Uuid` in
  `store/` likewise); `Access.tenant`, `Tenant.id`;
- `tenancy.rs`: `cache: RwLock<HashMap<String, TenantId>>`,
  `settings: RwLock<HashMap<TenantId, (EffectiveSettings, Instant)>>`; `find`/`create` return
  `AppResult<Option<TenantId>>` / `AppResult<TenantId>` with `query_scalar::<_, TenantId>` (or the
  typed `let` binding) and `.bind(TenantId::new_v4())` in place of `.bind(Uuid::new_v4())`;
- `jobs.rs`: the tenant list query decodes `Vec<TenantId>`;
- `db.rs` keeps `.bind(tenant.to_string())` (now `TenantId: Display`);
- `.bind(tenant)` stays as written everywhere (the type encodes as a `uuid`).

`tests/common/mod.rs`:

```rust
    pub async fn tenant_id(&self) -> TenantId {
        self.state
            .tenants
            .resolve(&self.state.db, &self.tenant)
            .await
            .unwrap()
    }
```

Every `app.tenant_uuid()` → `app.tenant_id()`. A tenant id minted in a test
(`let tenant = Uuid::new_v4();` passed to `tenant_tx`, `lock_key`, `BlobKey::for_new_blob`,
`ingest`) → `TenantId::new_v4()`; where the same value is also bound in raw SQL
(`tests/it/schema.rs`) the binding takes the `TenantId` unchanged.

Afterwards these return nothing:

```bash
grep -rn "tenant: Uuid\|tenant_id: Uuid\|tenant_uuid" crates/mindmount-server
grep -rn "HashMap<Uuid, (EffectiveSettings" crates/mindmount-server/src
```

- [ ] **Step 3: Run.** `cargo test -p mindmount-server --lib store::ids::` (1 passed), then
  `cargo test -p mindmount-server --test it -- schema:: tenancy:: locks:: blobs:: jobs:: concurrency:: isolation::`,
  then the full checks (fmt, clippy, `cargo test --workspace`; it builds
  `tests/query_plans.rs` and `tests/bench.rs` too).

- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-server/src crates/mindmount-server/tests
git commit -m "refactor(server): a TenantId type for the resolved tenant

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

(`git add` of the two directories is explicit: this task touches only files inside them and
the task starts from a clean tree; run `git status` first and add by file if anything else
under them is modified.)

---

### Task N4: server: the `Operation` bundle (SS-D06)

**Files:**
- Create: `crates/mindmount-server/src/store/operation.rs`; `store/mod.rs` gets
  `pub mod operation;`.
- Modify `crates/mindmount-server/src/api/extract.rs`: `Mutation` (`:70-104`),
  `AdminMutation` (`:106-117`).
- Modify the 20 functions that take `(tenant, caller, request)` today:

  | File | Functions |
  |---|---|
  | `src/api/idempotency.rs` | `or_replay` (`:49`) |
  | `src/store/acl.rs` | `set_acl` (`:248`), `remove_acl` (`:296`) |
  | `src/store/anchors.rs` | `put_anchor` (`:97`), `delete_anchor` (`:171`) |
  | `src/store/batch/write.rs` | `write_batch` (`:97`), `write_locked_batch` (`:246`) |
  | `src/store/edit.rs` | `edit_file` (`:64`), `set_metadata` (`:144`) |
  | `src/store/files.rs` | `delete_file` (`:63`) |
  | `src/store/folders.rs` | `delete_folder` (`:135`) |
  | `src/store/history.rs` | `restore` (`:419`) |
  | `src/store/idempotency.rs` | `recall` (`:157`) |
  | `src/store/links.rs` | `create_link` (`:76`), `create_link_locked` (`:101`), `delete_link` (`:191`) |
  | `src/store/moves.rs` | `move_path` (`:308`), `move_locked` (`:340`) |
  | `src/store/write.rs` | `commit_write` (`:210`), `write_locked` (`:354`) |

- Modify their callers, the mutation handlers: `src/api/admin.rs` (`put_acl` `:72`,
  `delete_acl` `:92`, `put_anchor_handler` `:113`, `delete_anchor_handler` `:141`,
  `create_link_handler` `:162`, `delete_link_handler` `:191`), `src/api/tree_ops.rs`
  (`move_handler` `:46`, `delete_folder_handler` `:81`, `edit_handler` `:102`,
  `metadata_handler` `:122`), `src/api/history.rs` (`restore_handler` `:69`),
  `src/api/batch.rs` (`write_batch_handler` `:24`), `src/api/files.rs` (`resolve_in_read_tx`
  `:50`, `preflight_write` `:69`, `ingest_and_commit` `:137`, `put_file` `:182`,
  `read_file` `:348`, `delete_file_handler` `:571`, `load_for_append` `:612`, `append_to`
  `:664`, `append_file` `:706`).
- Also: `store/idempotency.rs` `still_writable` (`:196`): parameter `operation` → `keyed`.
- Tests: no integration test calls these functions (they are reached over HTTP); the store's
  own `#[cfg(test)]` modules do not call them either (`grep -rn "commit_write\|move_path(" crates/mindmount-server/src/store/*/tests` is empty today).

**Interfaces:**
- Consumes: `TenantId` (N3), `Caller` without `tenant` (N2).
- Produces:
  - `crate::store::operation::Operation { pub tenant: TenantId, pub caller: Caller, pub ctx:
    RequestContext }` (`Debug, Clone`), `Operation::with_idempotency_key(self, Option<Uuid>) ->
    Self`, `pub(crate) fn access(&self) -> Access<'_>`.
  - `api::extract::Mutation(pub Operation)`; `AdminMutation(pub Mutation)` unchanged in shape.
  - Store mutation entry points: `(state | conn, op: &Operation, ..rest)`; for example
    `set_acl(state: &AppState, op: &Operation, path: &FsPath, entries: &[AclEntry])`,
    `commit_write(state: &AppState, op: &Operation, write: &WriteRequest<'_>)`,
    `or_replay(state: &AppState, op: &Operation, keyed: KeyedOperation<'_>, outcome:
    AppResult<Response>)`, `recall(state: &AppState, op: &Operation, keyed: KeyedOperation<'_>)`.
  - `api/files.rs` helpers: `resolve_in_read_tx(state, tenant: TenantId, caller: &'t Caller,
    path)`, `preflight_write(state, tenant: TenantId, caller: &Caller, path)`,
    `load_for_append(state, op: &Operation, path, base)`, `ingest_and_commit(state, op:
    &Operation, path, content, fields)`, `append_to(state, op: &Operation, append)`.
- Removed: `Mutation { tenant, ctx }` fields and `Mutation::with_idempotency_key`.
- Unchanged: read functions keep `(state, tenant: TenantId, caller: &Caller, ..)` (Ruling);
  `record_change`/`record_changes`/`audit_*` keep `(TenantId, &RequestContext)` (Ruling).

Behaviour pinned (HTTP-level, unchanged): `idempotency::` (replay paths, the `or_replay` and
`recall` code), `acl::`, `anchors::`, `links::`, `moves::`, `edit::`, `batch::`,
`files_write::`, `files_delete::`, `append::`, `history::` (restore), `audit::`, `scopes::`.

- [ ] **Step 1: Write `store/operation.rs`**

```rust
use uuid::Uuid;

use crate::auth::Caller;
use crate::store::access::Access;
use crate::store::audit::RequestContext;
use crate::store::ids::TenantId;

/// One change a caller makes in one tenant, with the audit context its rows record. The API
/// layer builds it (the `Mutation` extractor) and store entry points take it whole, so the
/// tenant, the caller and the context travel together and cannot be mixed up.
#[derive(Debug, Clone)]
pub struct Operation {
    pub tenant: TenantId,
    pub caller: Caller,
    pub ctx: RequestContext,
}

impl Operation {
    /// The same operation, recorded under `key` so a retry can replay it.
    pub fn with_idempotency_key(self, key: Option<Uuid>) -> Self {
        Self {
            ctx: self.ctx.with_idempotency_key(key),
            ..self
        }
    }

    /// The caller's permission checks in this tenant, for one transaction.
    pub(crate) fn access(&self) -> Access<'_> {
        Access::new(self.tenant, &self.caller)
    }
}
```

- [ ] **Step 2: `Mutation` yields an `Operation`**

In `api/extract.rs`, replace `Mutation`, its `impl` and its `with_idempotency_key` with:

```rust
/// A change by a caller whose token holds `fs:write`: the store operation it starts.
pub struct Mutation(pub Operation);

impl Mutation {
    async fn with_scope(
        parts: &mut Parts,
        state: &AppState,
        require: fn(&Caller) -> AppResult<()>,
    ) -> AppResult<Self> {
        let Tenant { id, caller } = Tenant::with_scope(parts, state, require).await?;
        let ctx = request_context(state, &caller, &parts.headers)?;
        Ok(Self(Operation {
            tenant: id,
            caller,
            ctx,
        }))
    }
}
```

The `FromRequestParts` impls of `Mutation` and `AdminMutation` do not change.

- [ ] **Step 3: Store signatures (the 20 functions)**

One pattern. Signature, before → after (`set_acl`; the others alike):

```rust
pub async fn set_acl(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    entries: &[AclEntry],
) -> AppResult<AclResponse> {
```
```rust
pub async fn set_acl(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    entries: &[AclEntry],
) -> AppResult<AclResponse> {
```

Body, each kind of use:
- `tenant` → `op.tenant` (it is `Copy`);
- `caller` → `&op.caller`; `request` → `&op.ctx` (`request.actor` → `op.ctx.actor`);
- `Access::new(tenant, caller)` → `op.access()`;
- a call to another of the 20 → passes `op`: `write_locked(conn, tenant, caller, request,
  write, resolved)` → `write_locked(conn, op, write, resolved)`;
- a call to a read or access helper → `(op.tenant, &op.caller)`;
- a closure passed to `with_locked_retry` captures `op` (a `&Operation`) in place of the three.

`or_replay`, `recall`, `still_writable`: the `operation: KeyedOperation<'_>` parameter is
renamed `keyed` (and its uses). `still_writable(state, conn, op.tenant, &op.caller, keyed)` keeps
`(TenantId, &Caller)` (it builds its own `Access`).

- [ ] **Step 4: Handlers**

Admin handlers, before → after (`put_acl`; the five others alike):

```rust
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Json(body): Json<SetAclRequest>,
) -> AppResult<Json<AclResponse>> {
    check_requested_path(&caller, &body.path)?;
    Ok(Json(
        set_acl(&state, tenant, &caller, &ctx, &body.path, &body.entries).await?,
    ))
```
```rust
    AdminMutation(Mutation(op)): AdminMutation,
    Json(body): Json<SetAclRequest>,
) -> AppResult<Json<AclResponse>> {
    check_requested_path(&op.caller, &body.path)?;
    Ok(Json(set_acl(&state, &op, &body.path, &body.entries).await?))
```

Keyed handlers (`move_handler`, `delete_file_handler`), before → after (`delete_file_handler`):

```rust
    let precondition = precondition(&headers)?;
    let request = ctx.with_idempotency_key(key);
    let deleted = delete_file(&state, tenant, &caller, &request, &path, precondition)
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response());
    let operation = KeyedOperation::Delete(&path);
    or_replay(&state, tenant, &caller, &request, operation, deleted).await
```
```rust
    let precondition = precondition(&headers)?;
    let op = op.with_idempotency_key(key);
    let deleted = delete_file(&state, &op, &path, precondition)
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response());
    or_replay(&state, &op, KeyedOperation::Delete(&path), deleted).await
```

`put_file` and `append_file` (they hold the whole `mutation` today):

```rust
    let mutation = mutation.with_idempotency_key(key);
    let written = async {
        preflight_write(&state, &mutation.tenant, &path).await?;
        let content = Box::pin(body.into_data_stream());
        ingest_and_commit(&state, &mutation, &path, content, fields).await
    }
    .await;
    let Mutation { tenant, ctx } = &mutation;
    let operation = KeyedOperation::Put(&path);
    or_replay(&state, tenant.id, &tenant.caller, ctx, operation, written).await
```
```rust
    let op = op.with_idempotency_key(key);
    let written = async {
        preflight_write(&state, op.tenant, &op.caller, &path).await?;
        let content = Box::pin(body.into_data_stream());
        ingest_and_commit(&state, &op, &path, content, fields).await
    }
    .await;
    or_replay(&state, &op, KeyedOperation::Put(&path), written).await
```

with the extractor `Mutation(op): Mutation` in place of `mutation: Mutation`.
`ingest_and_commit` drops `let Tenant { id: tenant, caller } = &mutation.tenant;` and uses
`op.tenant` / `commit_write(state, op, &write)`. `resolve_in_read_tx` and `preflight_write` take
`(tenant: TenantId, caller: &'t Caller)`; `read_file` (a read) keeps `tenant: &Tenant` and calls
`resolve_in_read_tx(state, tenant.id, &tenant.caller, target.path())`; `load_for_append` takes
`op: &Operation` and reads `op.tenant` where it read `tenant.id`.

Afterwards:

```bash
grep -rn "Mutation {" crates/mindmount-server/src/api                    # nothing
grep -rn -A1 "caller: &Caller,$" crates/mindmount-server/src | grep "request: &RequestContext"   # nothing
grep -rn "Tenant { id: tenant, caller }" crates/mindmount-server/src/api | wc -l   # 13 (the read handlers)
```

- [ ] **Step 5: Run.** `cargo test -p mindmount-server --test it -- idempotency:: acl:: anchors:: links:: moves:: edit:: batch:: files_write:: files_delete:: append:: history:: audit:: scopes::`,
  then the full checks.

- [ ] **Step 6: Commit.**

```bash
git add crates/mindmount-server/src/store/operation.rs crates/mindmount-server/src/store/mod.rs \
  crates/mindmount-server/src/api crates/mindmount-server/src/store
git commit -m "refactor(server): store mutations take one Operation (tenant, caller, audit context)

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N5: server: `Sha256` digest type (R-server-store-01)

**Files:**
- Modify: `crates/mindmount-server/src/store/ids.rs` (add `Sha256`).
- Modify (every digest held as `[u8; 32]`, `Vec<u8>` or `&[u8]`):
  - `src/ingest.rs`: `use sha2::{Digest, Sha256}` (`:5`) → `use sha2::Digest;` and
    `sha2::Sha256::new()`; `Ingested.sha256` (`:22`), `verify_digest` (`:75`), `ingest`'s
    `expected_sha256` (`:93`), the two `finalize().into()` (`:121`, `:148`).
  - `src/api/headers.rs`: `content_digest -> AppResult<Option<Sha256>>` (`:145-165`).
  - `src/api/files.rs`: `WriteFields.expected_digest` (`:93`), `StoredBody::Blob` (`:290`),
    `blob_payload(sha: &Sha256)` (`:335`), `ContentSource::from_node`/`from_snapshot`,
    `load_for_append` (`:625`).
  - `src/store/node.rs`: `NodeRow.blob_sha256`, `content_sha256` (`:74-76`), `to_entry` hex
    (`:155`).
  - `src/store/write.rs`: the stored-content struct (`blob_sha`, `sha`, `:258-259`), `:272`,
    the binds `:322`, `:343`, `:400`, `:414-415`.
  - `src/store/batch/write.rs`: `use sha2::{Digest, Sha256}` (`:6`) → removed; `sha: [u8; 32]`
    (`:170`), `:301`, the `shas` vectors (`:380`, `:428`), `:479`, `:501`.
  - `src/store/audit.rs`: `ChangeRecord.content_sha256` (`:63`) and its constructors
    (`:89`, `:104`), `record_changes`' vector (`:210`), `SnapshotRecord` (`:245-246`).
  - `src/store/history.rs`: `ChangeRow.content_sha256` (`:80`), hex `:225`, `SnapshotRow`
    (`:262-263`), the versions row (`:350`), hex `:407`, `restore` (`:452-456`, the length
    re-check goes), `touch_snapshot_blob(sha256: &Sha256)` (`:517`).
  - `src/store/blob_rows.rs`: `claim_blob(.., sha256: &Sha256, ..)` (`:13`),
    `blob_object_key(.., sha256: &Sha256)` (`:34`).
  - `src/store/files.rs` (`:41`, `:133`), `src/store/folders.rs` (`:118`),
    `src/store/subtree.rs` (`:34`), `src/jobs.rs` (`locked: Vec<Sha256>`, `:123`).
- Modify test fixtures that store a digest that is not 32 bytes (they would now fail to load):
  `tests/common/mod.rs:291` (`db_insert_file`), `tests/it/schema.rs:101` and `:140`,
  `tests/query_plans.rs:81` and `:109`, `tests/bench.rs:49`.
- Modify tests that pass digests: `tests/it/audit.rs` (`:36`, `:51`, `:78-91`),
  `tests/it/jobs.rs` (`claim_blob` `:111`, `touch_snapshot_blob` `:236`), `tests/it/ingest.rs`
  (reads `ingested.sha256`), and the unit tests in `store/resolver.rs` (`:313-314`),
  `store/history.rs` (`:560`), `store/moves.rs` (`:499`).

**Interfaces:**
- Produces: `crate::store::ids::Sha256` (`pub`): `of(bytes: &[u8]) -> Self`,
  `from_bytes([u8; 32]) -> Self` (const), `as_bytes(&self) -> &[u8; 32]`,
  `to_hex(&self) -> String`; `Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type`
  (transparent over `[u8; 32]`, whose decoder rejects any other length).
- Changed signatures: `ingest(.., expected_sha256: Option<Sha256>, ..)`,
  `Ingested.sha256: Sha256`, `content_digest -> AppResult<Option<Sha256>>`,
  `claim_blob(conn, tenant, sha256: &Sha256, key, size)`,
  `touch_snapshot_blob(conn, tenant, sha256: &Sha256)`, `ChangeRecord.content_sha256:
  Option<Sha256>`, `SnapshotRecord { blob_sha256: Option<Sha256>, content_sha256: Sha256, .. }`
  (by value: 32 bytes, `Copy`).

Behaviour pinned: `ingest::` (digest checks and `Content-Digest` mismatch), `files_write::`
(the `Content-Digest` header), `history::` (restore copies the snapshot digest), `jobs::` and
`concurrency::` (blob sweep by digest), `audit::`, `batch::` (write-batch digests, the
`encode(content_sha256, 'hex')` assertion at `tests/it/batch.rs:326`). The new unit test pins
the hex form the wire carries.

- [ ] **Step 1: Add `Sha256` to `store/ids.rs`**

```rust
use sha2::Digest;

/// A SHA-256 digest. The database stores it as `bytea`; decoding checks the length once,
/// so every later use holds exactly 32 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct Sha256([u8; 32]);

impl Sha256 {
    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha2::Sha256::digest(bytes).into())
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hex, as `content_sha256` carries it on the wire.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}
```

Test, in the same `tests` module:

```rust
    #[test]
    fn a_digest_prints_as_lowercase_hex() {
        assert_eq!(
            Sha256::of(b"x").to_hex(),
            "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881"
        );
    }
```

(`sha256('x')`, the same value Postgres' `sha256('x'::bytea)` gives, which the fixtures below use.)

- [ ] **Step 2: Sweep the digests**

Patterns, before → after:
- `pub content_sha256: Option<Vec<u8>>` / `Vec<u8>` / `&'a [u8]` / `[u8; 32]` holding a digest
  → `Option<Sha256>` / `Sha256`;
- `self.content_sha256.as_deref().map(hex::encode)` → `self.content_sha256.map(|sha| sha.to_hex())`;
  `hex::encode(row.content_sha256)` → `row.content_sha256.to_hex()`;
- `let sha256: [u8; 32] = progress.hasher.finalize().into();` →
  `let sha256 = Sha256::from_bytes(progress.hasher.finalize().into());`;
- `Sha256::digest(item.content.as_bytes()).into()` (batch write) → `Sha256::of(item.content.as_bytes())`;
- `let shas: Vec<&[u8]> = updates.iter().map(|p| p.sha.as_slice()).collect();` →
  `let shas: Vec<Sha256> = updates.iter().map(|p| p.sha).collect();`;
- `content_digest`: `let digest: [u8; 32] = bytes.try_into().map_err(..)?; return Ok(Some(digest));`
  → `... return Ok(Some(Sha256::from_bytes(digest)));` (the 32-byte check and its message stay);
- `restore`: delete the `let sha256: [u8; 32] = snapshot.content_sha256.as_slice().try_into()
  .map_err(..)?;` block (E3 made its `map_err` `internal_from("reading a snapshot hash", error)`)
  and use `sha256: snapshot.content_sha256` in `Ingested`;
- `.bind(sha)` stays as written; `Some(sha) => StoredBody::Blob(sha.clone())` →
  `StoredBody::Blob(*sha)`.

Fixtures, before → after:

```sql
'x', '\\x00', 1, 't', 't'          -- tests/common/mod.rs:291, tests/it/schema.rs:101,140
'x', sha256('x'::bytea), 1, 't', 't'
```
```sql
'\\x00'::bytea                     -- tests/query_plans.rs:81,109
sha256('x'::bytea)
```
```sql
decode(md5(i::text), 'hex'), 1320, 's', 's'    -- tests/bench.rs:49
sha256(int8send(i)), 1320, 's', 's'
```

`tests/it/audit.rs`: `content_sha256: Some(&[1, 2, 3])` → `Some(Sha256::of(b"abc"))`,
`content_sha256: &[1, 2, 3]` → `Sha256::of(b"abc")`, `let sha = [7_u8; 32];` →
`let sha = Sha256::from_bytes([7; 32]);`. The test only counts rows, so its meaning is the same.

Afterwards this returns only `src/store/ids.rs`:

```bash
grep -rnE "sha.*(\[u8; 32\]|Vec<u8>|&\[u8\])|(\[u8; 32\]|Vec<u8>|&\[u8\]).*sha" crates/mindmount-server/src
```

and this returns nothing: `grep -rn "x00', 1\|x00'::bytea\|decode(md5" crates/mindmount-server/tests`.

- [ ] **Step 3: Run.** `cargo test -p mindmount-server --lib store::ids::`, then
  `cargo test -p mindmount-server --test it -- ingest:: files_write:: history:: jobs:: concurrency:: audit:: batch:: schema:: browse::`,
  `cargo test -p mindmount-server --test query_plans`, then the full checks.

- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-server/src crates/mindmount-server/tests
git commit -m "refactor(server): a Sha256 type for content digests, length checked at load

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N6: server: typed node, carrier, version, change and operation ids (R-server-store-01, R-client-cli-10 server side)

The proto wire structs still carry `Uuid`/`i64`/`String` here; N8 changes them. Every
conversion at the wire boundary written in this task is `Uuid::from(id)`, `X::new(raw)` or
`.get()`, and each one becomes a type error when N8 types the wire, so N8's compiler run finds
them all.

**Files:**
- Modify `src/store/`: `access.rs` (`carrier_perm`, `PermCache` keys and readable set,
  `Access::{perm, can_read, readable}`, `readable_carrier_ids -> Option<Vec<CarrierId>>`,
  `is_readable(Option<&[CarrierId]>, CarrierId)`, `:443` set), `acl.rs` (`make_carrier_locked`,
  `repoint_descendants(from: CarrierId, to: CarrierId)`, `unmake_carrier_locked`,
  `replace_entries`, `load_entries`, `parent_carrier`, `audit_carrier_removed`,
  `readable_carriers_within_paths`, `get_acl` `fetch_node(.., resolved.carrier_id.node())`),
  `anchors.rs` (`insert_anchor`, `AnchorRecord`), `audit.rs` (`RequestContext.operation_id:
  OperationId`, `ChangeRecord` ids, `record_change -> AppResult<ChangeId>`,
  `record_changes -> AppResult<Vec<(NodeId, ChangeId)>>`, `SnapshotRecord`), `batch/lookup.rs`,
  `batch/read.rs`, `batch/write.rs` (`:196` rows `Vec<(NodeId, Version)>`), `edit.rs`,
  `files.rs`, `folders.rs`, `history.rs` (`ChangesFilter.cursor: Option<ChangeId>`,
  `ChangeRow`, `SnapshotRow`, versions row, `current_location`, `list_versions(.., node_id:
  Option<NodeId>)`), `links.rs`, `listing.rs`, `moves.rs`, `node.rs` (`LinkTarget.carrier`,
  `NodeRow.{id, target_id, acl_node_id, version}`, `fetch_node(.., id: NodeId)`,
  `fetch_nodes(.., ids: &[NodeId])`, `delete_node`, `LinkRow`, `locked_version -> Version`),
  `preconditions.rs` (all of it), `resolver.rs` (`TraversedLink.link_carrier`,
  `Resolved.carrier_id`, `obstruction(node_carrier: CarrierId, ..)`, test helper `node`),
  `search/{mod,glob,grep}.rs`, `subtree.rs`, `write.rs`.
- Modify `src/error.rs`: `Obstruction.link_carriers: Vec<CarrierId>`, `node_carrier: CarrierId`.
- Modify `src/api/`: `files.rs` (`ReadQuery.at_change: Option<ChangeId>`, `ReadTarget`,
  `FileRead::NotModified { etag: ETag }`, `FileContent.etag: ETag`, `StoredBody::LiveInline(NodeId)`,
  `ContentSource.etag: ETag`, `AppendBase { node_id: NodeId, version: Version }`),
  `headers.rs` (`IfMatch::Tags(Vec<ETag>)`, `matches(&ETag)`, `as_precondition` via
  `current_version`, `check_read_if_match(headers, tag: &ETag)`, `client_holds(headers, tag:
  &ETag)`, `not_modified_response`, `entry_response`'s `ETag` header from `meta.etag`, the
  tests `:215-250`), `tree_ops.rs` (`target_condition`), `history.rs`, `batch.rs`.
- Tests: `tests/it/audit.rs` (`ChangeRecord` literal, `node`/`carrier` ids), `tests/it/access.rs`
  (`readable_carrier_ids` result), `tests/it/resolver.rs`, `tests/it/scopes.rs:95`
  (`etag(Uuid::nil(), 1)` → `ETag::current(NodeId::new(Uuid::nil()), Version::new(1))`),
  `tests/it/links.rs`, `tests/it/anchors.rs`, `tests/it/isolation.rs`, `tests/it/tenancy.rs`,
  `tests/it/errors.rs` (E5's `fetch_node` test: `NodeId::new_v4()` for `uuid::Uuid::new_v4()`),
  `tests/common/mod.rs` (helpers that compare stored ids with decoded ones).

**Interfaces:**
- Consumes: `NodeId`, `CarrierId`, `OperationId`, `ChangeId`, `Version`, `ETag` (N1).
- Produces (names unchanged, types changed): `Precondition::IfMatch { node_id: NodeId,
  version: Version }`, `Precondition::IfVersion(Version)`, `Precondition::if_version(Option<Version>)`,
  `Precondition::check(Option<(NodeId, Version)>)`, `Resolved.carrier_id: CarrierId`,
  `NodeRow.id: NodeId`, `NodeRow.acl_node_id: CarrierId`, `NodeRow.version: Version`,
  `readable_carrier_ids -> AppResult<Option<Vec<CarrierId>>>`, `ChangeRecord { node_id: NodeId,
  acl_node_id: CarrierId, old_acl_node_id: Option<CarrierId>, .. }`, `RequestContext.operation_id:
  OperationId`, `check_read_if_match(&HeaderMap, &ETag)`, `client_holds(&HeaderMap, &ETag)`.
  (N7 renames the `acl_node_id` fields.)

Behaviour pinned: the whole server integration suite, in particular `acl::`, `anchors::`,
`links::`, `moves::` (carrier moves), `history::` (cursors, versions, restore), `audit::`,
`concealment::` (`Obstruction` carriers), `files_read::` (`If-Match`, `If-None-Match`, snapshot
ETags), `append::` (`AppendBase`), `access::`, `resolver::`; unit tests
`api::headers::tests::*` (ETag parsing and matching), `store::preconditions::tests::*`,
`store::history::tests::*`.

- [ ] **Step 1: Types in the store's rows and records**

Patterns, before → after:
- a node id: `id: Uuid` / `node_id: Uuid` / `target_id: Option<Uuid>` / `ids: &[Uuid]` →
  `NodeId` / `Option<NodeId>` / `&[NodeId]`;
- a carrier: `acl_node_id: Uuid`, `old_acl_node_id: Option<Uuid>`, `carrier: Uuid`,
  `link_carrier`, `node_carrier`, `parent: Uuid` (a parent carrier), `from`/`to` in
  `repoint_descendants` → `CarrierId`;
- `version: i64` → `Version`; `change_id: i64`, `cursor: Option<i64>`, `id: i64` of a change
  row → `ChangeId`; `operation_id: Uuid` → `OperationId`;
- `Uuid::new_v4()` minting a node → `NodeId::new_v4()`; minting an operation
  (`RequestContext::new`) → `OperationId::new_v4()`;
- `sqlx::query_scalar(..)` / `query_as(..)` results that decode ids: the annotated type
  changes (`let ids: Vec<Uuid>` → `Vec<CarrierId>`); `.bind(x)` stays;
- a node used as a carrier: `(anchor, resolved.carrier_id)` where `anchor` is a new node id →
  `(anchor.as_carrier(), resolved.carrier_id)`; `NodeRow::is_carrier`:
  `self.acl_node_id == self.id` → `self.acl_node_id == self.id.as_carrier()`;
- `audit_carrier_removed`: `ChangeRecord::acl(node.id, physical, parent, node.id)` →
  `ChangeRecord::acl(node.id, physical, parent, node.id.as_carrier())`;
- a carrier's own row: `fetch_node(&mut tx, tenant, resolved.carrier_id)` →
  `fetch_node(&mut tx, tenant, resolved.carrier_id.node())`;
- `ChangeRecord::acl(carrier, &resolved.physical, carrier, resolved.carrier_id)` (`acl.rs:277`)
  → `ChangeRecord::acl(carrier.node(), &resolved.physical, carrier, resolved.carrier_id)` (N7
  replaces the two positional carriers);
- `node.rs::to_entry` (wire boundary until N8):

```rust
            node_id: Some(Uuid::from(self.id)),
            version: Some(self.version.get()),
            etag: Some(ETag::current(self.id, self.version).to_string()),
            acl_id: Some(Uuid::from(self.acl_node_id)),
```

- `preconditions.rs`:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Precondition {
    #[default]
    None,
    IfMatch {
        node_id: NodeId,
        version: Version,
    },
    CreateOnly,
    /// The target must exist at exactly this version.
    IfVersion(Version),
}
```

  with `if_version(version: Option<Version>)`, `check`, `check_destination`, `check_named`
  taking `existing: Option<(NodeId, Version)>`; the match arms are unchanged.

- [ ] **Step 2: `ETag` in the server**

`api/headers.rs`:
- `IfMatch::Tags(Vec<String>)` → `Tags(Vec<ETag>)`, built with `ETag::from(tag.trim())` where
  the list is split today (the trimming stays where it is);
- `fn matches(&self, tag: &ETag) -> bool` compares `candidate == tag`;
- `as_precondition`: `let (node_id, version) = parse_etag(tag).ok_or_else(malformed)?;` →
  `let (node_id, version) = tag.current_version().ok_or_else(malformed)?;`;
- `check_read_if_match(headers: &HeaderMap, tag: &ETag)`;
- `client_holds(headers: &HeaderMap, tag: &ETag) -> bool`: `== Some(tag)` →
  `== Some(tag.as_str())`;
- the header value written for `ETag` takes `etag.as_str()`;
- tests `:215-250`: `etag(Uuid::new_v4(), 3)` → `ETag::current(NodeId::new_v4(), Version::new(3))`,
  `snapshot_etag(node_id, 9)` → `ETag::snapshot(node_id, ChangeId::new(9))`.

`api/tree_ops.rs` `target_condition` (wire still `Option<String>` until N8):

```rust
    ETag::from(tag)
        .current_version()
        .map(|(node_id, version)| Precondition::IfMatch { node_id, version })
        .ok_or_else(|| AppError::invalid_request("malformed target_if_match"))
```

`api/files.rs`: `etag(node.id, node.version)` → `ETag::current(node.id, node.version)`,
`snapshot_etag(snapshot.node_id, snapshot.change_id)` → `ETag::snapshot(..)`; the fields that
held them become `ETag`. `entry_response` reads `meta.etag` (still `Option<String>` until N8).

- [ ] **Step 3: The wire boundary (until N8)**

Each site where a wire value enters or leaves, with the conversion this task writes:
- `store/history.rs` `visible_entry` → `ChangeEntry { id: row.id.get(), operation_id:
  Uuid::from(row.operation_id), node_id: Uuid::from(row.node_id), .. }`; `next_cursor` →
  `.map(ChangeId::get)`; `VersionEntry.change_id` → `.get()`; `VersionsResponse.node_id` →
  `Uuid::from(..)`; `restore`: `ChangeId::new(body.change_id)`,
  `body.if_version.map(Version::new)`;
- `store/acl.rs` `AclResponse.carrier_id: Uuid::from(carrier)`;
  `ReadableIdsResponse.ids`: `ids.into_iter().map(Uuid::from).collect()`;
- `store/batch/lookup.rs`: `request.node_ids` → `.iter().copied().map(NodeId::new).collect::<Vec<_>>()`;
- `store/edit.rs` (`edit_file`, `set_metadata`), `store/batch/write.rs`: `Precondition::if_version(body.if_version.map(Version::new))`;
- `api/history.rs`: `cursor: query.cursor.map(ChangeId::new)`,
  `query.node_id.map(NodeId::new)`;
- `node.rs::to_entry` (Step 1), `api/tree_ops.rs` (Step 2), `api/files.rs` `entry_response`.

Afterwards these return nothing:

```bash
grep -rnE "\b(id|node_id|target_id|acl_node_id|old_acl_node_id|carrier|carrier_id|link_carrier|node_carrier|operation_id): (Option<)?(Vec<)?Uuid" crates/mindmount-server/src
grep -rnE "\b(version|change_id|cursor|if_version): (Option<)?i64" crates/mindmount-server/src
grep -rn "parse_etag\|snapshot_etag\|types::etag\|types::{etag" crates/mindmount-server
grep -rn "Option<&\[Uuid\]>\|Arc<\[Uuid\]>\|HashMap<Uuid, Perm>" crates/mindmount-server/src
```

(`Uuid` remains for idempotency keys, blob object names and the boundary conversions above.)

- [ ] **Step 4: Run.** `cargo test -p mindmount-server --lib`, then
  `cargo test -p mindmount-server --test it` (the whole binary: ids pass through every route),
  then the full checks.

- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-server/src crates/mindmount-server/tests
git commit -m "refactor(server): typed node, carrier, version, change and operation ids

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N7: server: carrier fields are named `carrier_id`; the audit constructors name old and new carriers (theme 2 deferral, R-server-store-01)

**Files:** the Rust identifiers below, in `src/store/{access,acl,anchors,audit,batch/lookup,batch/read,batch/write,edit,files,folders,history,links,listing,moves,node,resolver,search/glob,search/grep,search/mod,subtree,write}.rs`
(about 96 sites, `grep -rnw "acl_node_id\|old_acl_node_id\|carrier"` outside SQL strings) and
tests `tests/common/mod.rs`, `tests/it/{anchors,audit,isolation,tenancy}.rs`,
`tests/query_plans.rs` where they use the Rust names. SQL text (column names `acl_node_id`,
`old_acl_node_id`, aliases like `target_carrier`, `current_acl`) does not change.

**Interfaces:**
- Renames (Rust only): field and parameter `acl_node_id` → `carrier_id`, `old_acl_node_id` →
  `old_carrier_id` (in `NodeRow`, `LinkRow`, `ChangeRecord`, `SnapshotRecord`, `ChangeRow`,
  `SnapshotRow`, `AnchorRecord`, the subtree and listing rows); a local or parameter of type
  `CarrierId` named `carrier` → `carrier_id`; `LinkTarget.carrier` → `carrier_id`. Qualified
  names stay (`link_carrier`, `node_carrier`, `link_carriers`, `parent_carrier`,
  `current_acl`): the qualifier says which carrier, the type says it is one.
- Produces: `pub struct CarrierChange { pub from: CarrierId, pub to: CarrierId }` in
  `store/audit.rs`; `ChangeRecord::moved(node_id, old_path, path, carriers: CarrierChange)`,
  `ChangeRecord::acl(node_id, path, carriers: CarrierChange)`; `ChangeRecord::policy(node_id,
  path, carrier_id, old_carrier_id: Option<CarrierId>)` keeps its shape (one is optional, so
  they cannot swap with each other in type).
- Derived `FromRow` structs keep their columns with `#[sqlx(rename = "acl_node_id")]` /
  `#[sqlx(rename = "old_acl_node_id")]` on the renamed fields; the manual `FromRow for NodeRow`
  (`node.rs:93-118`) keeps `row.try_get("acl_node_id")` and assigns `carrier_id`.

Behaviour pinned: as N6 (`acl::`, `anchors::`, `moves::`, `history::`, `audit::`), plus
`store::history::tests::*` (move rows across carriers). The evidence's bug class (old and new
carrier in opposite orders in `moved` and `acl`) is closed by `CarrierChange`; no test is
needed for a compile-time rule.

- [ ] **Step 1: `CarrierChange`**

In `store/audit.rs`, add:

```rust
/// A node's carrier before and after a change. Named fields, because `moved` and `acl` took
/// the two carriers in opposite orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarrierChange {
    pub from: CarrierId,
    pub to: CarrierId,
}
```

and replace `moved` and `acl`:

```rust
    pub fn moved(
        node_id: NodeId,
        old_path: &'a FsPath,
        path: &'a FsPath,
        carriers: CarrierChange,
    ) -> Self {
        Self {
            old_path: Some(old_path),
            old_carrier_id: Some(carriers.from),
            ..Self::plain(ChangeOp::Move, node_id, path, carriers.to)
        }
    }

    /// An ACL change that moved the node's carrier.
    pub fn acl(node_id: NodeId, path: &'a FsPath, carriers: CarrierChange) -> Self {
        Self {
            old_carrier_id: Some(carriers.from),
            ..Self::plain(ChangeOp::Acl, node_id, path, carriers.to)
        }
    }
```

Call sites, before → after:

```rust
&ChangeRecord::acl(carrier.node(), &resolved.physical, carrier, resolved.carrier_id)   // acl.rs set_acl
&ChangeRecord::acl(
    carrier_id.node(),
    &resolved.physical,
    CarrierChange { from: resolved.carrier_id, to: carrier_id },
)
```
```rust
&ChangeRecord::acl(node.id, physical, parent, node.id)   // acl.rs audit_carrier_removed (N6 wrote node.id.as_carrier())
&ChangeRecord::acl(
    node.id,
    physical,
    CarrierChange { from: node.id.as_carrier(), to: parent },
)
```
```rust
ChangeRecord::moved(id, old_path, path, old_acl_node_id, acl_node_id)   // moves.rs:284
ChangeRecord::moved(id, old_path, path, CarrierChange { from: old_carrier_id, to: carrier_id })
```

(The argument names at `moves.rs:284` are whatever the caller holds there; keep its values, map
the old carrier to `from`, the new to `to`.)

- [ ] **Step 2: Rename.** Apply the renames above. `#[sqlx(rename = ..)]` on every renamed
  field of a `#[derive(sqlx::FromRow)]` struct (`history.rs` `ChangeRow`, `SnapshotRow`;
  `node.rs` `LinkRow`; `subtree.rs` row; `listing.rs:18` row; `batch/read.rs:395` row) whose
  query selects `acl_node_id` / `old_acl_node_id` without an alias.

Afterwards these return nothing:

```bash
grep -rnE "\.(old_)?acl_node_id\b|\b(old_)?acl_node_id: " crates/mindmount-server/src crates/mindmount-server/tests
grep -rnE "\bcarrier: CarrierId|let carrier =|\.carrier\b" crates/mindmount-server/src
```

- [ ] **Step 3: Run.** `cargo test -p mindmount-server --lib store::`, then
  `cargo test -p mindmount-server --test it -- acl:: anchors:: links:: moves:: history:: audit:: concealment:: resolver::`,
  `cargo test -p mindmount-server --test query_plans`, then the full checks.

- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-server/src crates/mindmount-server/tests
git commit -m "refactor(server): carrier fields are named carrier_id; audit rows name old and new carriers

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N8: typed ids and `ETag` on the wire, in the client, the CLI and the mount (R-client-cli-10, R-client-cli-11, R-server-store-01)

**Files:**
- Modify `crates/mindmount-proto/src/types.rs`: `EntryMeta` (`:73-96`), delete `etag`,
  `snapshot_etag`, `parse_etag` (`:133-147`) and the test `etag_round_trips` (`:152-161`;
  covered by `ids::tests::etag_round_trips` from N1, rule 7).
- Modify `crates/mindmount-proto/src/api.rs`: `AclResponse.carrier_id` (`:88`),
  `ReadableIdsResponse.ids` (`:100`), `SetMetadataRequest.if_version` (`:111`),
  `EditRequest.if_version` (`:122`), `MoveRequest.target_if_match` (`:136`),
  `WriteBatchItem.if_version` (`:168`), `LookupRequest.node_ids` (`:291`),
  `ChangeEntry.{id, operation_id, node_id}` (`:471-473`), `ChangesResponse.next_cursor`
  (`:493`), `VersionEntry.change_id` (`:500`), `VersionsResponse.node_id` (`:512`),
  `RestoreRequest.{change_id, if_version}` (`:522-524`); the `tests` module where it builds
  these.
- Modify `crates/mindmount-proto/src/wire.rs`: `ChangesQuery.cursor` (`:67`),
  `VersionsQuery.node_id` (`:90`), test `:165`.
- Modify the server's N6 boundary conversions (N6 Step 3 lists them) and `api/tree_ops.rs`
  `target_condition`, `api/files.rs` `entry_response`; tests in `tests/it/` that build or read
  these fields: `edit.rs` (`:15`, `:279`), `concurrency.rs` (`:235`, `:512`), `isolation.rs`
  (`:92`), `history.rs` (`:554`, `:670`), `client.rs`, `client_routes.rs`, `idempotency.rs`,
  `links.rs`, `browse.rs`, `moves.rs`, `acl.rs`, `anchors.rs`, `append.rs`, `files_write.rs`,
  `batch.rs`, `scopes.rs`, `tests/common/mod.rs` (`etag_of -> ETag`).
- Modify the client `crates/mindmount-client/src/endpoints/files.rs`: `Fetched::Content.etag`
  (`:23`), `WriteCondition::IfMatch` (`:33`), `WriteOptions::apply` (`:58`), `append`
  (`:121`, `:127`), `read_at` (`:154`), `get_if_changed` (`:180-203`), `read_range`
  (`:208-221`).
- Modify the CLI `crates/mindmount-cli/src/commands/`: `files.rs` (`Lookup.ids: Vec<NodeId>`
  `:83`; `if_version` fields `:66`, `:99` stay `Option<i64>` and convert at `:161`, `:187`),
  `history.rs` (`Restore` `:25-30` stay `i64`, convert at `:49-51`; tests `:104-215`),
  `cat.rs` (`:83`), `admin.rs` tests (`:214`, `:257`, `:295`), `src/output.rs` tests
  (`:242-250`, `:302-310`); integration tests `crates/mindmount-cli/tests/it/{every_command,cat,files}.rs`
  where they read typed fields.
- Modify the mount: `src/content.rs` (`ContentKey` `:12-48` and tests `:273-307`),
  `src/meta.rs` (`:149-156`), `src/core/read.rs` (`:7`, `:32-34`, `:131-177`, `:195-275`,
  `:340-452`), `src/core/file_table.rs` (`:16`, `:39-46`, `:65-100`, test `:216-220`),
  `src/core/chunk_fetches.rs` (test `:68-73`), `src/buffer.rs` (`:250-338`),
  `src/core/write/{mod,open,upload,release}.rs` (etag fields and `parse_etag` at
  `open.rs:6,230`), `src/core/rename_plan.rs` and `src/core/namespace.rs` (`target_if_match`),
  `src/remote.rs` (`:387-475`); tests `tests/common/mod.rs`, `tests/it/{dirs,prefetch}.rs`.
- Temporary, never committed: `crates/mindmount-server/tests/openapi_dump.rs`.

**Interfaces:**
- Wire fields (JSON unchanged, `schema(value_type)` keeps the OpenAPI document):
  `EntryMeta { node_id: Option<NodeId>, version: Option<Version>, etag: Option<ETag>,
  acl_id: Option<CarrierId>, .. }`, `AclResponse.carrier_id: CarrierId`,
  `ReadableIdsResponse.ids: Vec<CarrierId>`, `if_version: Option<Version>` (3 requests),
  `MoveRequest.target_if_match: Option<ETag>`, `LookupRequest.node_ids: Option<Vec<NodeId>>`,
  `ChangeEntry { id: ChangeId, operation_id: OperationId, node_id: NodeId, .. }`,
  `ChangesResponse.next_cursor: Option<ChangeId>`, `VersionEntry.change_id: ChangeId`,
  `VersionsResponse.node_id: NodeId`, `RestoreRequest { change_id: ChangeId, if_version:
  Option<Version>, .. }`, `ChangesQuery.cursor: Option<ChangeId>`,
  `VersionsQuery.node_id: Option<NodeId>`.
- Client: `Fetched::Content { bytes, etag: ETag }`, `WriteCondition::IfMatch(ETag)`,
  `append(&self, path, bytes, base_size, if_match: &ETag, idempotency_key)`,
  `read_at(&self, path, change_id: ChangeId)`, `get_if_changed(&self, path, if_none_match:
  Option<&ETag>)`, `read_range(&self, path, range, if_match: &ETag)`.
- Mount: `ContentKey { node_id: NodeId, version: Version, chunk: Option<u64> }`,
  `ContentKey::whole(NodeId, Version)`, `ContentKey::chunk(NodeId, Version, u64)`; every etag
  field and parameter is `ETag` / `&ETag` / `Option<ETag>`.
- Removed: `mindmount_proto::types::{etag, snapshot_etag, parse_etag}`.

Behaviour pinned: proto `api::tests::*` and `wire::tests::*` (serialization and query
encoding of these structs), CLI `commands::*::tests::*_keep_their_json_contract` and the CLI
`tests/it` binary (exact output), server `tests/it` (all), `tests/openapi.rs`, mount
`tests/it` (`read_small::`, `read_large::`, `write::`, `append::`, `prefetch::`, `dirs::`),
`content::tests::*` (cache file names). The OpenAPI dump proves the document unchanged.

- [ ] **Step 1: Dump the OpenAPI document before the change**

Create `crates/mindmount-server/tests/openapi_dump.rs`:

```rust
use utoipa::OpenApi;

#[test]
fn dump_openapi() {
    let out = std::env::var("OPENAPI_OUT").expect("OPENAPI_OUT names the output file");
    let document = mindmount_server::openapi::ApiDoc::openapi();
    std::fs::write(out, document.to_pretty_json().unwrap()).unwrap();
}
```

Run from the repo root: `OPENAPI_OUT=$PWD/target/openapi-before.json cargo test -p mindmount-server --test openapi_dump`.
Expected: `1 passed`; `target/openapi-before.json` exists and contains `"EntryMeta"`.

- [ ] **Step 2: Proto fields**

Each field gets its type and a `value_type` naming the old type with a full path. Before →
after (`EntryMeta`; the rest follow the table):

```rust
    pub node_id: Option<Uuid>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    pub version: Option<i64>,
    pub etag: Option<String>,
    ...
    pub acl_id: Option<Uuid>,
```
```rust
    #[cfg_attr(feature = "openapi", schema(value_type = Option<uuid::Uuid>))]
    pub node_id: Option<NodeId>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub version: Option<Version>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub etag: Option<ETag>,
    ...
    #[cfg_attr(feature = "openapi", schema(value_type = Option<uuid::Uuid>))]
    pub acl_id: Option<CarrierId>,
```

| Field | New type | `value_type` |
|---|---|---|
| `AclResponse.carrier_id` | `CarrierId` | `uuid::Uuid` |
| `ReadableIdsResponse.ids` | `Vec<CarrierId>` | `Vec<uuid::Uuid>` |
| `SetMetadataRequest.if_version`, `EditRequest.if_version`, `WriteBatchItem.if_version`, `RestoreRequest.if_version` | `Option<Version>` | `Option<i64>` |
| `MoveRequest.target_if_match` | `Option<ETag>` | `Option<String>` |
| `LookupRequest.node_ids` | `Option<Vec<NodeId>>` | `Option<Vec<uuid::Uuid>>` |
| `ChangeEntry.id` | `ChangeId` | `i64` |
| `ChangeEntry.operation_id` | `OperationId` | `uuid::Uuid` |
| `ChangeEntry.node_id`, `VersionsResponse.node_id` | `NodeId` | `uuid::Uuid` |
| `ChangesResponse.next_cursor` | `Option<ChangeId>` | `Option<i64>` |
| `VersionEntry.change_id`, `RestoreRequest.change_id` | `ChangeId` | `i64` |

The attribute goes after the field's doc comment and before any `#[serde(..)]` it has
(`MoveRequest.target_if_match` keeps its `#[serde(default, skip_serializing_if =
"Option::is_none")]`). `wire.rs` query structs derive no schema (the query parameters are
listed by hand in the handlers' `#[utoipa::path]`), so `ChangesQuery.cursor:
Option<ChangeId>` and `VersionsQuery.node_id: Option<NodeId>` need no attribute. `api.rs`
and `types.rs` import the ids from `crate::ids`; `use uuid::Uuid;` stays in a file only while
something there still names it.

In `types.rs`, delete `etag`, `snapshot_etag`, `parse_etag` and `tests::etag_round_trips`.

- [ ] **Step 3: Server**

Remove each conversion N6 Step 3 wrote; the compiler names each one (a mismatched type, or
`clippy::useless_conversion`). After:

```rust
            node_id: Some(self.id),
            version: Some(self.version),
            etag: Some(ETag::current(self.id, self.version)),
            acl_id: Some(self.carrier_id),
```

`target_condition`: `let Some(tag) = body.target_if_match.as_ref() else { .. }` and
`tag.current_version()`. `entry_response`: the `ETag` header from `etag.as_str()`.
`tests/common/mod.rs` `etag_of` returns `ETag` (`ETag::from(..)`); test structs with
`if_version: Option<i64>` / `change_id: i64` fields that are serialized into requests keep
their JSON form and, where they build a proto struct, use `Version::new` / `ChangeId::new`.

Afterwards: `grep -rn "Uuid::from(" crates/mindmount-server/src` returns nothing.

- [ ] **Step 4: Client**

`endpoints/files.rs`, before → after for each kind:

```rust
        etag: String,                                    // Fetched::Content
        etag: ETag,
```
```rust
    IfMatch(String),                                     // WriteCondition
    IfMatch(ETag),
```
```rust
            WriteCondition::IfMatch(tag) => builder.header(reqwest::header::IF_MATCH, tag),
            WriteCondition::IfMatch(tag) => builder.header(reqwest::header::IF_MATCH, tag.as_str()),
```
```rust
        if_match: &str,                                  // append, read_range
        if_match: &ETag,
            .header(reqwest::header::IF_MATCH, if_match)
            .header(reqwest::header::IF_MATCH, if_match.as_str())
```
```rust
    pub async fn read_at(&self, path: &FsPath, change_id: i64) -> Result<Response> {
    pub async fn read_at(&self, path: &FsPath, change_id: ChangeId) -> Result<Response> {
```
(the URL `?at_change={change_id}` prints the same digits through `Display`)
```rust
        if_none_match: Option<&str>,                     // get_if_changed
        if_none_match: Option<&ETag>,
            builder = builder.header(reqwest::header::IF_NONE_MATCH, tag);
            builder = builder.header(reqwest::header::IF_NONE_MATCH, tag.as_str());
            .map(str::to_owned)
            .map(ETag::from)
```

- [ ] **Step 5: CLI**

- `files.rs`: `ids: Vec<Uuid>` → `ids: Vec<NodeId>` (clap parses through
  `NodeId::from_str`, which returns `uuid::Error` as `Uuid`'s did); `if_version` fields stay
  `Option<i64>` and the request takes `if_version: if_version.map(Version::new)`; drop
  `Uuid` from `use mindmount_client::{Client, Uuid}` if unused.
- `history.rs`: `RestoreRequest { change_id: ChangeId::new(change_id), path: to, if_version:
  if_version.map(Version::new) }`; tests build `ChangeEntry`/`VersionEntry`/`VersionsResponse`
  with `ChangeId::new(..)`, `NodeId::new(Uuid::nil())`, `OperationId::new(Uuid::nil())`.
- `cat.rs`: `Some(change_id) => client.read_at(&path, ChangeId::new(change_id)).await`.
  `CatFile.etag` stays `Option<String>` (it prints a response header as text).
- `output.rs` / `admin.rs` tests: typed values where they build `EntryMeta` /
  `ReadableIdsResponse` (`entry.version = Some(Version::new(3))`).

The text output is unchanged: `Display` of `Version` and `ChangeId` prints the same digits
(`output.rs:185`, `history.rs:91`).

- [ ] **Step 6: Mount**

Patterns, before → after:
- `content.rs`:

```rust
pub struct ContentKey {
    pub node_id: NodeId,
    pub version: Version,
    pub chunk: Option<u64>,
}
```
  with `whole(node_id: NodeId, version: Version)`, `chunk(node_id: NodeId, version: Version,
  index: u64)`; `file_name` is unchanged (the same text through `Display`); tests mint
  `NodeId::new_v4()` and `Version::new(1)`.
- `parse_etag(&etag)` / `parse_etag(etag)` → `etag.current_version()`;
- `etag: String` / `served_etag: Option<String>` / `base_etag: Option<String>` / `etag: &str`
  → `ETag` / `Option<ETag>` / `Option<ETag>` / `&ETag`; `etag.to_owned()` → `etag.clone()`;
  `cached.etag.as_str()` passed as `if_none_match` → `&cached.etag`;
- `remote.rs`: `if_match: &str` → `&ETag`, `if_match: Option<String>` → `Option<ETag>`,
  `target_if_match: Option<String>` → `Option<ETag>`; `meta.rs`: `version: i64` →
  `Version`;
- test literals: `"\"x:1\"".to_owned()` → `ETag::from("\"x:1\"")`, `ContentKey::chunk(Uuid::nil(), 1, 0)`
  → `ContentKey::chunk(NodeId::new(Uuid::nil()), Version::new(1), 0)`.

Lock order and request counts do not change: only the types of values already held change.

Afterwards these return nothing:

```bash
grep -rn "parse_etag\|snapshot_etag\|types::etag" crates
grep -rnE "etag: (Option<)?String|etag: &str|if_match: &str|if_match: Option<String>" crates/mindmount-client/src crates/mindmount-mount/src
grep -rnE "(node_id|version): (Option<)?(Uuid|i64)" crates/mindmount-mount/src crates/mindmount-client/src
```

- [ ] **Step 7: Dump after and compare**

Run: `OPENAPI_OUT=$PWD/target/openapi-after.json cargo test -p mindmount-server --test openapi_dump`,
then `diff target/openapi-before.json target/openapi-after.json`. Expected: no output. If a
field differs, its `value_type` does not match the old type exactly (for example
`Vec<uuid::Uuid>` written where the old type was `Option<Vec<Uuid>>`); fix the attribute, never
the document. Then delete the temporary files:
`rm crates/mindmount-server/tests/openapi_dump.rs target/openapi-before.json target/openapi-after.json`.

- [ ] **Step 8: Run.** `cargo test -p mindmount-proto`, `cargo test -p mindmount-cli`,
  `cargo test -p mindmount-server --test openapi`, `cargo test -p mindmount-server --test it`,
  `cargo test -p mindmount-mount --lib`, `cargo test -p mindmount-mount --test it`, then the full
  checks, then `docker/dev/linux-check.sh` (mount and CLI changed).

- [ ] **Step 9: Commit.**

```bash
git status   # only the files listed above; openapi_dump.rs is gone
git add crates/mindmount-proto/src crates/mindmount-server/src crates/mindmount-server/tests \
  crates/mindmount-client/src crates/mindmount-cli/src crates/mindmount-cli/tests \
  crates/mindmount-mount/src crates/mindmount-mount/tests
git commit -m "refactor(proto): typed ids and ETag on the wire, in the client, the CLI and the mount

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task N9: mount: `Ino` and `Fh` types (R-mount-rest-01)

**Files:**
- Modify `crates/mindmount-mount/src/attr.rs`: `pub type Ino = u64;` and the inode constants
  (`:6-11`), `Opened.fh` and its constructors (`:185-205`).
- Modify the adapter `crates/mindmount-mount/src/adapter.rs` (Linux-only): conversions to and
  from fuser's `INodeNo`/`FileHandle` (57 sites: `parent.0`, `ino.0`, `fh.0`,
  `fh.map(|f| f.0)`, `INodeNo(attr.ino)` `:92`, `INodeNo(ino)` `:71`, `FileHandle(opened.fh)`
  `:203`, `:225`), tests `:115` (`ino: 0`), `:591` (`ino: 42`).
- Modify the core (every `fh: u64` and every `Ino` literal): `src/core/mod.rs` (`next_fh`
  stays `AtomicU64`; `new_fh`, `insert_handle`, `handle`, the handle table key `:249-262`,
  test const `:581`), `src/core/dir.rs` (`opendir -> Result<Fh, Errno>`, `readdir(fh: Fh,
  offset: u64)`, `releasedir`, `:17`, `:50`, `:62-63`, `:78`), `src/core/read.rs` (2 `fh`
  sites), `src/core/write/mod.rs` (2), `src/core/write/release.rs` (6),
  `src/core/binding.rs` (test const `:63`), `src/core/rename_plan.rs` (test const `:58`),
  `src/core/file_table.rs` (test const `:216`), `src/inodes.rs` (`self.next += 1` `:75`, test
  `:298`), `src/locks.rs` (tests `:75`, `:78`).
- No change needed (they name `Ino` already and receive it typed): `src/buffer.rs`,
  `src/notify.rs`, `src/core/{lookup,namespace,own_changes,shutdown,virtual_node}.rs`,
  `src/core/write/open.rs`, `tests/common/mod.rs`, `tests/it/prefetch.rs`,
  `tests/write_memory.rs` (they use `h.ino(..)` and `opened.fh`).

**Interfaces:**
- Produces in `attr.rs`:

```rust
/// An inode number the kernel knows a file by. Its own type, so an inode number is never
/// passed where a file handle or an offset is expected (all three are `u64` to fuser).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ino(pub u64);

/// An open file or folder handle this mount handed to the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fh(pub u64);

pub const ROOT_INO: Ino = Ino(1);
pub const STATUS_DIR_INO: Ino = Ino(2);
pub const ERRORS_FILE_INO: Ino = Ino(3);
pub const STATUS_FILE_INO: Ino = Ino(4);
pub const FIRST_DYNAMIC_INO: Ino = Ino(16);
```

  `Opened { pub fh: Fh, .. }`, `Opened::fresh(fh: Fh)`, `Opened::new(fh: Fh, keep_cache: bool)`.
- Produces in `adapter.rs`: `From<INodeNo> for Ino`, `From<Ino> for INodeNo`,
  `From<FileHandle> for Fh`, `From<Fh> for FileHandle`.
- Core: every `fh: u64` parameter and return is `Fh`; the handle table is `HashMap<Fh, Handle>`.
  Section M's `Handles` wrapper builds on this.

Behaviour pinned: the mount `tests/it` binary (every callback path: `lookup::`, `dirs::`,
`read_small::`, `read_large::`, `write::`, `append::`, `namespace::`, `emptied_folders::`,
`failures::`, `prefetch::`), `tests/write_memory.rs`, the core unit tests
(`inodes::tests::*`, `locks::tests::*`, `core::binding::tests::*`,
`core::rename_plan::tests::*`, `core::file_table::tests::*`), and the adapter tests run by
`docker/dev/linux-check.sh`. Pattern matches on the constants (`virtual_node.rs:26-47`) keep
working: `Ino` derives `PartialEq, Eq`, which constant patterns need.

- [ ] **Step 1: Types and constants** (`attr.rs`, as above).

- [ ] **Step 2: Core sweep.** Patterns, before → after:
- `fh: u64` → `fh: Fh`; `-> Result<u64, Errno>` of `opendir` → `-> Result<Fh, Errno>`;
- `new_fh`: `self.inner.next_fh.fetch_add(1, Ordering::Relaxed)` →
  `Fh(self.inner.next_fh.fetch_add(1, Ordering::Relaxed))`, returning `Fh`;
  `insert_handle(..) -> Fh`; `handle(&self, fh: Fh)`;
- `inodes.rs`: `self.next += 1;` → `self.next.0 += 1;`;
- test literals: `const NEVER_HANDED_OUT: Ino = 9_999;` → `Ino(9_999)`, `const INO: Ino = 7;`
  → `Ino(7)`, `const TARGET_INO: Ino = 40;` → `Ino(40)`, `locks.lock(7)` → `locks.lock(Ino(7))`.

- [ ] **Step 3: Adapter.** Add after the imports:

```rust
impl From<INodeNo> for Ino {
    fn from(ino: INodeNo) -> Self {
        Self(ino.0)
    }
}

impl From<Ino> for INodeNo {
    fn from(ino: Ino) -> Self {
        Self(ino.0)
    }
}

impl From<FileHandle> for Fh {
    fn from(fh: FileHandle) -> Self {
        Self(fh.0)
    }
}

impl From<Fh> for FileHandle {
    fn from(fh: Fh) -> Self {
        Self(fh.0)
    }
}
```

Call sites, before → after:

```rust
        self.respond(reply, move |core| async move { core.getattr(ino.0).await });
        self.respond(reply, move |core| async move { core.getattr(ino.into()).await });
```
```rust
            core.setattr(ino.0, fh.map(|f| f.0), SetAttr { size }).await
            core.setattr(ino.into(), fh.map(Fh::from), SetAttr { size }).await
```
```rust
        ino: INodeNo(attr.ino),
        ino: attr.ino.into(),
```
```rust
        self.opened(FileHandle(opened.fh), fopen_flags(&opened));
        self.opened(opened.fh.into(), fopen_flags(&opened));
```

`NEGATIVE_INO: INodeNo = INodeNo(0)` stays (a fuser value, never one of ours). Adapter tests:
`ino: 0` → `ino: Ino(0)`, `ino: 42` → `ino: Ino(42)`.

Afterwards these return nothing:

```bash
grep -rn "pub type Ino\|fh: u64\|Result<u64, Errno>" crates/mindmount-mount/src
grep -rnE "\b(ino|parent|newparent|fh)\.0\b" crates/mindmount-mount/src/adapter.rs
```

(`.0` remains only inside the four `From` impls, which use `ino.0` / `fh.0` on the source
value; the second grep is run on the call sites, so check its hits are those four impls.)

- [ ] **Step 4: Run.** `cargo test -p mindmount-mount --lib`, `cargo test -p mindmount-mount --test it`,
  `cargo test -p mindmount-mount --test write_memory`, then the full checks, then
  `docker/dev/linux-check.sh` (adapter and runner are Linux-only). The e2e benchmark
  (`docker/mount-e2e/run.sh --bench`) runs at the end of section M, which follows; N8 and N9
  change no request.

- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-mount/src
git commit -m "refactor(mount): Ino and Fh types for inode numbers and file handles

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Section P: typed paths and enums (server, client) (tasks P1–P7)

**Notes**

Line numbers are those of `0ccdf13`. Sections E and N run before P and change many of the same
files (`Operation` bundle, `TenantId`, `NodeId`, `CarrierId`, the carrier renames, `internal_from`).
Each step therefore names the code by its text. Snippets use N's names: `TenantId`, `CarrierId`,
`NodeId`, `Version`, `op: &Operation`, and `carrier_id` for the fields N renamed from
`acl_node_id` / `carrier`. Where N kept another name, keep N's name: P changes only the path
fields, the readable-carrier type, the borrowed rows and the flags named here.

Dispositions:
- `R-server-store-07` (stored paths are `String`, re-parsed at 17 sites): **P1**. `FsPath` gets
  `sqlx::Type` + `sqlx::Decode` behind proto's existing `sqlx` feature. `NodeRow`, `LinkRow`,
  `SubtreeRow`, `ChangeRow`, `SnapshotRow`, `VersionRow` and the five positional rows that held a
  stored path hold `FsPath`. `stored_path` is deleted. `tree.rs`'s copy of it gets a cause.
  Narrowed: the glob and grep scan pages (`search/glob.rs`, `search/grep.rs`) and the batch-write
  key and insert rows (`batch/write.rs` `key_holders`, `insert_files`) stay `String`. They are SQL
  cursors and lookup keys that are compared or sliced, never parsed. Decoding them would add one
  parse per scanned row on the search hot path.
- `R-server-store-13` (whole `NodeRow`s cloned): **P2**. `check_existing_file` returns
  `&'r NodeRow`. `delete_link`, `delete_anchor` and `remove_acl` borrow the row. Narrowed: three
  callers still clone, because they keep the row after the resolution is gone: `read_file`
  (`FileContent` holds it), `load_for_append` (returned) and `batch/read.rs::readable_file` (its
  candidates outlive the loop). Those clones exist today; the five store sites lose theirs.
- `R-server-store-14` (`Destination::File` carries nothing): **P2**. `Destination::File(&'r NodeRow)`.
  The `internal("a file destination without its node")` branch goes away.
- `R-server-store-02` (readable carriers as `Option<&[Uuid]>`): **P3**. `Readable { All, Only(..) }`.
  It deletes `is_readable`, the two inline `is_none_or` closures and the `unwrap_or_default()` bind.
- `R-server-store-18` (positional booleans): **P4**, narrowed to what the spec allows ("where a
  matching enum exists"). `NodeRow::to_entry` takes `Perm`. The seven "after a change" calls use a
  named `to_entry_after_change`. `TreeEntry` is built by a named helper (the theme 2 deferral from
  S9). Not done: `create_link(.., traverse: bool)` and `WriteKind::change_op(created: bool)`. No
  matching enum exists for either. `traverse` is a wire field and a stored `bool` (one caller
  passes `body.traverse`). `created` is passed as `existing.is_none()`, which reads without the
  signature. A new `Traverse` enum would add two conversions and fix nothing the reader cannot
  already see.
- `R-server-store-20` (`with_locked_retry` with `BoxFuture` + `PhantomData`): **dropped**. The
  spike the evidence asks for was run while this plan was written (rustc 1.99.1, edition 2024, a
  stand-alone model of `with_locked_retry` and two callers). `body: impl AsyncFnMut(Locked<'_, V>)
  -> AppResult<T>` compiles without the `Send` requirement. With it (axum needs handler futures to
  be `Send`), it fails with "implementation of `Send` is not general enough" and
  "implementation of `AsyncFnMut` is not general enough". This is the higher-ranked auto-trait
  limit of async closures. The evidence's own fallback applies: keep the current documented design.
- `CC-D05` Part A (open mode can hold groups without a principal): **P6**. `Auth::Open(OpenIdentity)`
  with `OpenIdentity { tenant, principal: Option<OpenPrincipal> }` and
  `OpenPrincipal { name, groups }`. A variant literal can no longer express groups without a
  principal. `with_scope` and the testkit's `open_auth` were already removed by theme 2 (C4).
- `R-client-cli-02` (wire query structs carry `path: String`): **P5**, narrowed on the server. The
  six query structs take the path type as a parameter: `P = FsPath` by default, so the client
  builds only typed queries and `Client::tree(&TreeQuery)` is typed. The server reads
  `Query<StatQuery<String>>` etc., so an invalid `?path=` still answers `invalid_path` JSON.
  The server's duplicate `PathQuery` is deleted. Not done: the evidence's server-side
  `ApiQuery<T>` + `RequestedPath<Q>` extractor. It needs a rejection wrapper that turns axum's
  plain-text query rejections into JSON, which changes the body of every other malformed query
  (binding rule 1). `TreeLimits` is not added: a typed `TreeQuery` already gives the typed entry
  point.
- `R-client-cli-06` (API and local commands in one enum, `unreachable!`): **P7**. `ApiCommand` is
  nested and flattened into `Command`. `run` matches every variant once, with no `unreachable!` and
  no `allow(unused_variables)`. The `--help` output is diffed before and after.
- Theme 2 deferrals in this area: `Destination::File` and its `.clone().ok_or_else(..)` (P2); the
  `TreeEntry` closure in `visit_child` (P4); positional `bool`s in the store (P4, narrowed as above).

Rulings:
- Ruling: a bad stored path fails in `sqlx` decoding (`FsPath: Decode`), not at a call site with
  `AppError::internal_from`. — sqlx wraps it as `ColumnDecode { index: "<column>", source:
  PathError }`. Section E's `From<sqlx::Error>` makes that `internal_from("database", ..)`, so the
  load fails once, as `internal`, with a cause chain that names the column and the broken rule.
  This is the spec's "one error with context at load". `node.rs::link_target` already decodes
  `target_path` this way. — Cost if wrong: the log context says "database" rather than "loading a
  node"; adding a per-query context would need an `.map_err` at each of about 20 fetches.
- Ruling: only `Type` and `Decode` are implemented for `FsPath`, not `Encode`. — Every bind already
  passes `as_str()`, and bound arrays of paths are `Vec<String>` bounds and keys. YAGNI. — Cost if
  wrong: none; add `Encode` when a bind needs it.
- Ruling (interfaces change): `Readable` lives in `store/access.rs`, not `store/acl.rs`, and its
  payload is `Arc<[CarrierId]>`, not `Vec<CarrierId>`. — `access.rs` produces it
  (`readable_carrier_ids`) and caches it (`PermCache`). `acl.rs` already imports from `access.rs`.
  `Access::readable` hands out an owned copy per call (a borrow of the cache would hold `&mut
  Access` across the next permission lookup), so `Arc` keeps that copy a reference-count bump, as
  it is today. — Cost if wrong: a section that names `store::acl::Readable` must use
  `store::access::Readable`.
- Ruling: the query structs become generic (`StatQuery<P = FsPath>`), not two parallel struct
  sets and not constructors over a `String` field. — One definition keeps the wire-name test
  (`every_query_field_has_its_wire_name`) covering both sides. The server's `String` is visible
  in its handler signatures. A new test pins that each route answers `invalid_path` as JSON.
  — Cost if wrong: a server handler written as `Query<StatQuery>` (default `FsPath`) would answer
  a bad path with axum's plain text. `errors::an_invalid_query_path_answers_invalid_path` fails
  then.

Order inside the section: P1 → P2 (both edit `moves.rs`; P2 builds on P1's typed rows) → P3 → P4
(edits `node.rs` after P1) → P5 → P6 → P7. P5–P7 do not depend on P1–P4.

For other sections:
- T ("positional tuple rows become `FromRow` structs"): after P1, the tuples in `moves.rs`
  (`LINKS_IN_SUBTREE_SQL`'s pairs, `any_descendant`), `write.rs::nodes_below`,
  `history.rs::current_location` and `search/mod.rs::ScopeRow` hold `FsPath` for stored paths. The
  named structs keep `FsPath`.
- T (`Client::new` returning an error): P7's `respond` calls `connection.client()` once. T changes
  that call.
- E: P1 deletes `store::node::stored_path`, whatever body E left it with. P1 needs
  `AppError::internal_from`.

---

### Task P1: stored paths decode into `FsPath` when a row loads (R-server-store-07)

**Files:**
- Modify: `crates/mindmount-proto/src/path.rs` (new `#[cfg(feature = "sqlx")]` module before
  `#[cfg(test)]` at `:258`).
- Modify: `crates/mindmount-server/src/store/node.rs`: `NodeRow.path` (`:61`), `link_target`
  (`:119-136`), `stored_path` (`:169-171`), `LinkRow.path` (`:239`), imports (`:8`).
- Modify: `crates/mindmount-server/src/store/subtree.rs`: `SubtreeRow.path` (`:31`).
- Modify: `crates/mindmount-server/src/store/history.rs`: import (`:17`), `ChangeRow` (`:75-76`),
  `visible_entry` (`:195-196`), `conceal_link_target` (`:244`), `SnapshotRow.recorded_path`
  (`:260`), `recorded_path_allowed` (`:296-298`) and its two callers (`:317`, `:400`),
  `VersionRow.recorded_path` (`:346`), `current_location` (`:492-500`), test `move_row`
  (`:549-566`).
- Modify: `crates/mindmount-server/src/store/moves.rs`: import (`:14`), `any_descendant`
  (`:118-134`), `check_destination` (`:156`), `check_rebased_lengths` (`:186`),
  `reject_link_inside_its_target` (`:244-262`), `record_moves` (`:265-293`), tests (`:487-514`).
- Modify: `crates/mindmount-server/src/store/files.rs` (`:12`, `:138-146`),
  `crates/mindmount-server/src/store/folders.rs` (`:12`, `:101-125`),
  `crates/mindmount-server/src/store/acl.rs` (`:14`, `:137-143`, `:484`),
  `crates/mindmount-server/src/store/write.rs` (`:16`, `:122-147`),
  `crates/mindmount-server/src/store/search/mod.rs` (`:21`, `:93`, `:224-228`),
  `crates/mindmount-server/src/store/batch/lookup.rs` (`:10`, `:48-55`),
  `crates/mindmount-server/src/store/batch/read.rs` (`:18`, `:474`, `:485`),
  `crates/mindmount-server/src/store/listing.rs` (`:221`),
  `crates/mindmount-server/src/store/resolver.rs` (`:80-103`, `:123`, `:129`, `:166`, `:171`,
  `:206`, `:273`, tests `:303-331`),
  `crates/mindmount-server/src/store/tree.rs` (`:80-83`).
- Test: `crates/mindmount-server/tests/it/errors.rs` (new test).
- Temporary (never committed): a `mod dump` at the end of `crates/mindmount-server/src/openapi.rs`.

**Interfaces:**
- Consumes: `AppError::internal_from` (E); `NodeId`, `CarrierId`, `TenantId`, `Version` (N).
- Produces: `impl<DB: Database> sqlx::Type<DB> for FsPath` and
  `impl<'r, DB: Database> sqlx::Decode<'r, DB> for FsPath` (proto, feature `sqlx`). Row fields
  `NodeRow.path`, `LinkRow.path`, `SubtreeRow.path`, `ChangeRow.path`, `SnapshotRow.recorded_path`,
  `VersionRow.recorded_path`: `FsPath`; `ChangeRow.old_path: Option<FsPath>`.
  `recorded_path_allowed(caller, &FsPath) -> bool`. Removed: `store::node::stored_path`.

Behaviour pinned by existing tests (they must pass unchanged): `history::`, `moves::`, `folders::`,
`files_delete::`, `acl::`, `links::`, `search::`, `tree::`, `batch::`, `browse::`, `resolver::`,
`concealment::` (integration); `store::moves::tests::a_rebase_may_reach_the_path_limit_but_not_pass_it`,
`store::history::tests::*`, `store::resolver::tests::*` (unit, signatures change). No test pins a
bad stored path today; Step 2 adds one.

- [ ] **Step 1: Dump the OpenAPI document before the change**

`FsPath` is a wire type. Add this temporary module at the end of
`crates/mindmount-server/src/openapi.rs` (do not commit it):

```rust
#[cfg(test)]
mod dump {
    use utoipa::OpenApi;

    #[test]
    fn dump_openapi_for_diff() {
        let path = std::env::var("OPENAPI_DUMP").expect("set OPENAPI_DUMP");
        let json = super::ApiDoc::openapi().to_pretty_json().unwrap();
        std::fs::write(path, json).unwrap();
    }
}
```

```bash
OPENAPI_DUMP=$PWD/target/openapi-before.json cargo test -p mindmount-server --lib dump_openapi_for_diff
```

Expected: `1 passed`; `target/openapi-before.json` exists.

- [ ] **Step 2: Pin a bad stored path as an internal error**

Append to `crates/mindmount-server/tests/it/errors.rs` (add `use reqwest::Method;`,
`use mindmount_proto::api::LookupRequest;` and `use crate::common::TestApp;` to its imports):

```rust
/// A stored path that breaks the path rules is a broken invariant: loading its row fails as an
/// internal error, never as an answer about the request.
#[tokio::test]
async fn a_bad_stored_path_is_an_internal_error_at_load() {
    let app = TestApp::spawn().await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, 'no-leading-slash', 'file', acl_node_id, 'bad:1', 'x', sha256('x'::bytea), 1, 't', 't'
         FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    let request = LookupRequest {
        node_ids: None,
        external_keys: Some(vec!["bad:1".into()]),
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/lookup")
        .json(&request)
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 500, ErrorCode::Internal).await;
}
```

Run: `cargo test -p mindmount-server --test it -- errors::a_bad_stored_path_is_an_internal_error_at_load`
Expected: PASS (today `batch/lookup.rs` fails in `stored_path`; after this task the row fails to
decode).

- [ ] **Step 3: `FsPath` decodes from a text column**

In `crates/mindmount-proto/src/path.rs`, insert before `#[cfg(test)]`:

```rust
/// A stored path decodes straight into `FsPath`, so a row holds a parsed path. A stored path
/// that breaks the rules is a broken invariant: decoding fails, and sqlx names the column.
#[cfg(feature = "sqlx")]
mod sql {
    use sqlx::error::BoxDynError;
    use sqlx::{Database, Decode, Type};

    use super::FsPath;

    impl<DB: Database> Type<DB> for FsPath
    where
        String: Type<DB>,
    {
        fn type_info() -> DB::TypeInfo {
            <String as Type<DB>>::type_info()
        }

        fn compatible(ty: &DB::TypeInfo) -> bool {
            <String as Type<DB>>::compatible(ty)
        }
    }

    impl<'r, DB: Database> Decode<'r, DB> for FsPath
    where
        String: Decode<'r, DB>,
    {
        fn decode(value: <DB as Database>::ValueRef<'r>) -> Result<Self, BoxDynError> {
            let raw = <String as Decode<'r, DB>>::decode(value)?;
            Ok(FsPath::parse(&raw)?)
        }
    }
}
```

The impls are generic over `Database`, so proto's `sqlx` dependency stays
`default-features = false` and needs no `postgres` feature.

- [ ] **Step 4: Type the row fields**

`crates/mindmount-server/src/store/node.rs`:
- `NodeRow`: `pub path: String,` → `pub path: FsPath,` (doc "The physical path, as stored." stays).
  `from_row` keeps `path: row.try_get("path")?,`.
- `link_target`: replace the body's first part

  ```rust
  let path: Option<String> = row.try_get("target_path")?;
  let carrier: Option<CarrierId> = row.try_get("target_carrier")?;
  let kind: Option<NodeKind> = row.try_get("target_kind")?;
  let (Some(path), Some(carrier), Some(kind)) = (path, carrier, kind) else {
      return Ok(None);
  };
  let path = FsPath::parse(&path).map_err(|error| sqlx::Error::ColumnDecode {
      index: "target_path".to_owned(),
      source: Box::new(error),
  })?;
  ```

  with

  ```rust
  let path: Option<FsPath> = row.try_get("target_path")?;
  let carrier: Option<CarrierId> = row.try_get("target_carrier")?;
  let kind: Option<NodeKind> = row.try_get("target_kind")?;
  let (Some(path), Some(carrier), Some(kind)) = (path, carrier, kind) else {
      return Ok(None);
  };
  ```

  (keep N's local names and the `LinkTarget { .. }` literal after it as they are).
- Delete `pub(crate) fn stored_path(..)` and remove `AppError` from `use crate::error::{..}`
  (nothing else in the file uses it).
- `LinkRow`: `pub path: String,` → `pub path: FsPath,`.

`crates/mindmount-server/src/store/subtree.rs`: `SubtreeRow`: `pub path: String,` →
`pub path: FsPath,`.

`crates/mindmount-server/src/store/history.rs`:
- `ChangeRow`: `path: String,` → `path: FsPath,`; `old_path: Option<String>,` →
  `old_path: Option<FsPath>,`.
- `SnapshotRow`: `pub recorded_path: String,` → `pub recorded_path: FsPath,`.
- `VersionRow`: `recorded_path: String,` → `recorded_path: FsPath,`.

- [ ] **Step 5: Remove the re-parses (one pattern per site)**

Pattern A: `stored_path(&x.path)?` → `x.path` (or `&x.path`):

| File | Before | After |
|---|---|---|
| `history.rs` `visible_entry` | `let path = stored_path(&row.path)?;`<br>`let old_path = row.old_path.as_deref().map(stored_path).transpose()?;` | `let path = row.path;`<br>`let old_path = row.old_path;` |
| `files.rs` `delete_file_locked` | `let link_path = stored_path(&link.path)?;` then `ChangeRecord::unlink(link.id, &link_path, ..)` | delete the `let`; `ChangeRecord::unlink(link.id, &link.path, ..)` |
| `acl.rs` `unmake_carrier_locked` | `&stored_path(&node.path)?,` | `&node.path,` |
| `acl.rs` `get_acl` | `carrier_path: stored_path(&carrier.path)?,` | `carrier_path: carrier.path,` |
| `batch/lookup.rs` | `let path = stored_path(&row.path)?;`<br>`if !paths_allow(caller, &[&path]) \|\| ..`<br>`entries.push(row.to_entry(&path, can_write));` | delete the `let`;<br>`if !paths_allow(caller, &[&row.path]) \|\| ..`<br>`entries.push(row.to_entry(&row.path, can_write));` |
| `batch/read.rs` `read_prefix` | `shown: stored_path(&row.node.path)?.rebase(&resolved.physical, prefix),` | `shown: row.node.path.rebase(&resolved.physical, prefix),` |

`folders.rs` `record_folder_delete`: delete `row_paths` and `link_paths` and zip the rows' own
paths:

```rust
    let inside = rows.iter().map(|row| match row.kind {
        NodeKind::Link => ChangeRecord::unlink(row.id, &row.path, row.carrier_id),
        NodeKind::File | NodeKind::Dir => ChangeRecord::delete(
            row.id,
            &row.path,
            row.carrier_id,
            row.content_sha256,
            row.size_bytes,
        ),
    });
    let outside = outside_links
        .iter()
        .map(|link| ChangeRecord::unlink(link.id, &link.path, link.carrier_id));
```

(the rest of the function, which chains `inside` and `outside`, stays).

`moves.rs` `record_moves`: replace the `old_paths` / `new_paths` / `records` lines with

```rust
    let new_paths: Vec<FsPath> = rows
        .iter()
        .map(|row| row.path.rebase(rebase.source, rebase.destination))
        .collect();
    let records: Vec<ChangeRecord<'_>> = rows
        .iter()
        .zip(&new_paths)
        .map(|(row, path)| {
            ChangeRecord::moved(
                row.id,
                &row.path,
                path,
                CarrierChange {
                    from: row.carrier_id,
                    to: rebase.carrier_after(row.carrier_id),
                },
            )
        })
        .collect();
```

`moves.rs` `check_rebased_lengths`: `rows.iter().map(|row| row.path.len())` →
`rows.iter().map(|row| row.path.as_str().len())`.

Pattern B: a positional row whose path column is re-parsed gets `FsPath` in the tuple:

| File | Before | After |
|---|---|---|
| `moves.rs` `any_descendant` | `-> AppResult<Option<(CarrierId, String)>>` | `-> AppResult<Option<(CarrierId, FsPath)>>` |
| `moves.rs` `check_destination` | `destination.obstruction(carrier, stored_path(&path)?)` | `destination.obstruction(carrier, path)` |
| `moves.rs` `reject_link_inside_its_target` | `let pairs: Vec<(String, String, CarrierId)> = ..`<br>`let target = stored_path(&target)?;`<br>`if stored_path(&link)?.is_same_or_descendant_of(&target) {` | `let pairs: Vec<(FsPath, FsPath, CarrierId)> = ..`<br>delete the `let`<br>`if link.is_same_or_descendant_of(&target) {` |
| `write.rs` `nodes_below` | `let rows: Vec<(String, CarrierId, String)> = ..` | `let rows: Vec<(String, CarrierId, FsPath)> = ..` |
| `history.rs` `current_location` | `let current: Option<(String, Version)> = ..`<br>`let path = stored_path(&current)?;` | `let current: Option<(FsPath, Version)> = ..`<br>`let (path, version) = current.ok_or_else(no_current_path)?;` replaces the two lines that destructure and parse |
| `search/mod.rs` | `type ScopeRow = (String, String, String, String, Option<CarrierId>);`<br>`for (phys, virt, lo, hi, target_carrier) in rows {`<br>`    let physical = stored_path(&phys)?;` | `type ScopeRow = (FsPath, String, String, String, Option<CarrierId>);`<br>`for (physical, virt, lo, hi, target_carrier) in rows {` (the `let` goes) |

`write.rs` `nodes_below` then maps without a fallible step:

```rust
    Ok(rows
        .into_iter()
        .map(|(new_path, carrier_id, path)| (new_path, NodeBelow { carrier_id, path }))
        .collect())
```

Update the `ScopeRow` doc comment's wording only if it says "path" strings; the virtual path stays
a `String` because it may exceed the length limit (`FsPath::parse(&virt)` stays).

`history.rs`:

```rust
/// Whether the token's `paths` cover where the snapshot was taken. Applies to `fs:admin`
/// too: admin bypasses the ACL, never `paths`.
fn recorded_path_allowed(caller: &Caller, recorded_path: &FsPath) -> bool {
    paths_allow(caller, &[recorded_path])
}
```

and its two callers drop the `?`: `if !recorded_path_allowed(access.caller, &snapshot.recorded_path) {`
and `if recorded_path_allowed(caller, &row.recorded_path) {`.

`history.rs` `conceal_link_target` parses a path from the audit row's JSON `context`, not from a
column, so it keeps a parse with its own cause:

```rust
    let target = target
        .as_str()
        .map(|raw| {
            FsPath::parse(raw)
                .map_err(|error| AppError::internal_from("the target a link row recorded", error))
        })
        .transpose()?;
```

Pattern C: comparisons that used the raw string:
- `batch/read.rs` `read_prefix`: `after = last.node.path.clone();` →
  `after = last.node.path.as_str().to_owned();` (`after` stays the `String` SQL cursor).
- `listing.rs` `visible_children`: `.map(|row| (row.path.rsplit('/').next().unwrap_or("").to_owned(), row))`
  → `.map(|row| (row.path.name().to_owned(), row))` (`FsPath::name` is the same `rsplit`).
- `resolver.rs`: key the chain rows by `FsPath`. `HashMap<String, NodeRow>` →
  `HashMap<FsPath, NodeRow>` in `rows_at`, `chain_rows`, `evaluate_chain` and the test helper
  `rows`; every `rows.get(step.as_str())` / `rows.get(path.as_str())` → `rows.get(step)` /
  `rows.get(path)`; `rows.remove(physical.as_str())` → `rows.remove(&physical)`. `row.path.clone()`
  as the key stays. `fetch_nodes_at(.., &[String])` and the `chain: Vec<String>` binds stay.

Pattern D: `tree.rs` keeps the one join it needs (a child name read from the listing), with a
cause:

```rust
            let physical = folder
                .physical
                .join(&child.name)
                .map_err(|error| AppError::internal_from("a stored child path", error))?;
```

(E3 already wrote this line as `internal_from("parsing a stored path", error)`; leave E3's text.)

Remove `stored_path` from the `use super::node::{..}` / `use crate::store::node::{..}` lines of
`moves.rs`, `write.rs`, `files.rs`, `folders.rs`, `history.rs` (the whole line), `acl.rs`,
`search/mod.rs`, `batch/lookup.rs`, `batch/read.rs`.

- [ ] **Step 6: Unit tests build typed paths**

`store/resolver.rs` test helper `node`: `path: path.to_owned(),` → `path: p(path),`.

`store/history.rs` test `move_row`: `path: "/pub/x.md".into(),` →
`path: FsPath::parse("/pub/x.md").unwrap(),`; `old_path: Some("/team/x.md".into()),` →
`old_path: Some(FsPath::parse("/team/x.md").unwrap()),`.

`store/moves.rs` tests: a segment may be at most `MAX_SEGMENT_BYTES`, so the long paths are built
from several segments. Replace `fn row(path: String) -> SubtreeRow` and the two `let` lines of
`a_rebase_may_reach_the_path_limit_but_not_pass_it`:

```rust
    use mindmount_proto::path::MAX_SEGMENT_BYTES;


    /// A path under `/s` of exactly `len` bytes, in segments short enough to parse.
    fn path_under_s(len: usize) -> FsPath {
        let mut raw = String::from("/s");
        while raw.len() < len {
            let segment = (len - raw.len() - 1).min(MAX_SEGMENT_BYTES);
            raw.push('/');
            raw.push_str(&"x".repeat(segment));
        }
        FsPath::parse(&raw).unwrap()
    }
```

The helper `row` keeps its body; only its parameter changes: `fn row(path: String) -> SubtreeRow`
→ `fn row(path: FsPath) -> SubtreeRow`. Add `path_under_s` next to it. In the test:

```rust
        let at_limit = row(path_under_s(MAX_PATH_BYTES - 1));
        let over = row(path_under_s(MAX_PATH_BYTES));
```

Both lengths are the old ones (`"/s/" + 4092` = 4095 bytes, `"/s/" + 4093` = 4096 bytes).

- [ ] **Step 7: Check that nothing re-parses a stored path**

```bash
grep -rn "stored_path\|invalid stored path" crates/mindmount-server/src
```

Expected: no output.

- [ ] **Step 8: Run**

```bash
cargo test -p mindmount-proto
cargo test -p mindmount-server --lib store::
cargo test -p mindmount-server --test it -- errors:: history:: moves:: folders:: files_delete:: acl:: links:: search:: tree:: batch:: browse:: resolver:: concealment::
cargo test -p mindmount-server --test query_plans
```

Expected: all pass.

- [ ] **Step 9: Diff the OpenAPI document**

```bash
OPENAPI_DUMP=$PWD/target/openapi-after.json cargo test -p mindmount-server --lib dump_openapi_for_diff
diff target/openapi-before.json target/openapi-after.json
```

Expected: no output. Then delete the temporary `mod dump` and both JSON files.

- [ ] **Step 10: Full checks**

`cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace`.
`git status --short` must not list `openapi.rs`.

- [ ] **Step 11: Commit**

```bash
git add crates/mindmount-proto/src/path.rs \
  crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/subtree.rs \
  crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/moves.rs \
  crates/mindmount-server/src/store/files.rs crates/mindmount-server/src/store/folders.rs \
  crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/write.rs \
  crates/mindmount-server/src/store/search/mod.rs crates/mindmount-server/src/store/batch/lookup.rs \
  crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/listing.rs \
  crates/mindmount-server/src/store/resolver.rs crates/mindmount-server/src/store/tree.rs \
  crates/mindmount-server/tests/it/errors.rs
git commit -m "$(cat <<'EOF'
refactor(server): stored paths decode into FsPath when a row loads

FsPath implements sqlx Type and Decode behind proto's sqlx feature. The row
types hold FsPath, so the 17 stored_path re-parses go, and a bad stored path
fails once at load as an internal error that names its column.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Task P2: the checked file and the move's destination borrow their row (R-server-store-13, R-server-store-14)

**Files:**
- Modify: `crates/mindmount-server/src/store/access.rs`: `check_existing_file` (`:320-336`).
- Modify: `crates/mindmount-server/src/api/files.rs` callers: `read_file` (`:348-367`),
  `load_for_append` (`:612-631`).
- Modify: `crates/mindmount-server/src/store/files.rs` (`:93-98`),
  `crates/mindmount-server/src/store/edit.rs` (`:85-92`, `:164-182`),
  `crates/mindmount-server/src/store/batch/read.rs` `readable_file` (`:184-191`).
- Modify: `crates/mindmount-server/src/store/moves.rs`: `Destination` (`:38-45`),
  `check_destination` (`:138-160`), `move_locked` (`:338-345`), `replaced_destination`
  (`:337-368`), `destination_carrier` call.
- Modify: `crates/mindmount-server/src/store/links.rs` `delete_link` (`:208-212`),
  `crates/mindmount-server/src/store/anchors.rs` `delete_anchor` (`:198-219`),
  `crates/mindmount-server/src/store/acl.rs` `remove_acl` (`:320-345`).

**Interfaces:**
- Consumes: P1 (rows), N (`Operation`, ids).
- Produces: `Access::check_existing_file<'r>(&mut self, conn, resolved: &'r Resolved, need: Need)
  -> AppResult<(&'r NodeRow, Perm)>`; private `enum Destination<'r> { Free, File(&'r NodeRow),
  Occupied }`; `replaced_destination(..) -> AppResult<Option<&'r NodeRow>>`.

Behaviour pinned by existing tests: `files_read::`, `append::`, `files_delete::`, `edit::`,
`moves::` (overwrite cases, `target_if_match`), `anchors::`, `acl::`, `links::`, `batch::`
(read-batch), `history::` (versions by path).

- [ ] **Step 1: Name the tests.** Run them once on the tree before the change:
  `cargo test -p mindmount-server --test it -- files_read:: append:: files_delete:: edit:: moves:: anchors:: acl:: links:: batch:: history::`.
  Expected: all pass.

- [ ] **Step 2: `check_existing_file` returns a borrow**

```rust
    pub async fn check_existing_file<'r>(
        &mut self,
        conn: &mut PgConnection,
        resolved: &'r Resolved,
        need: Need,
    ) -> AppResult<(&'r NodeRow, Perm)> {
        let Some(file) = file_node(resolved) else {
            return Err(match self.folder_visibility(conn, resolved).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            });
        };
        let perm = self.check(conn, resolved, need).await?;
        Ok((file, perm))
    }
```

(The doc comment stays; its last sentence becomes "Returns the file, borrowed from `resolved`,
with the caller's permission on it.")

Callers:
- `store/files.rs` delete closure: `delete_file_locked(tx, .., &node, &resolved.physical)` →
  `delete_file_locked(tx, .., node, &resolved.physical)`.
- `store/edit.rs` edit closure: `read_text(state, tx, tenant, &node, ..)` →
  `read_text(state, tx, tenant, node, ..)`. The metadata closure uses only `node.id` and the
  carrier: no change beyond the binding.
- `store/history.rs` `list_versions`: `file.id` already reads a field; no change.
- `api/files.rs` `read_file`: `ContentSource::from_node(&node)` → `ContentSource::from_node(node)`;
  `snapshot_source(&mut tx, &mut access, &node, path, change_id)` →
  `snapshot_source(&mut tx, &mut access, node, path, change_id)`;
  `build_read(state, &mut tx, tenant.id, node, source, options)` →
  `build_read(state, &mut tx, tenant.id, node.clone(), source, options)` (the response keeps the
  row after the transaction ends).
- `api/files.rs` `load_for_append`: `Ok((node, content))` → `Ok((node.clone(), content))` (the
  row is returned past the transaction).
- `store/batch/read.rs` `readable_file`:

  ```rust
  async fn readable_file(
      conn: &mut PgConnection,
      access: &mut Access<'_>,
      resolved: AppResult<Resolved>,
  ) -> AppResult<(NodeRow, Perm)> {
      let resolved = resolved?;
      let (file, perm) = access
          .check_existing_file(conn, &resolved, Need::Read)
          .await?;
      Ok((file.clone(), perm))
  }
  ```

  (the batch's candidates outlive each item's resolution, so this one copy stays, as today).

- [ ] **Step 3: `Destination::File` carries the row**

`store/moves.rs`:

```rust
/// What the caller may learn is at the destination.
enum Destination<'r> {
    Free,
    /// A file the caller can see.
    File(&'r NodeRow),
    /// A folder or a link the caller can see.
    Occupied,
}
```

`check_destination` becomes `async fn check_destination<'r>(conn, access, destination: &'r Resolved)
-> AppResult<Destination<'r>>`, and its first arm
`Target::Entry(node, _) if node.kind == NodeKind::File => return Ok(Destination::File),` →
`Target::Entry(node, _) if node.kind == NodeKind::File => return Ok(Destination::File(node)),`.

`replaced_destination` becomes

```rust
async fn replaced_destination<'r>(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    source: &Resolved,
    destination: &'r Resolved,
    found: Destination<'r>,
    options: MoveOptions,
) -> AppResult<Option<&'r NodeRow>> {
```

and its file arm

```rust
        Destination::File(file) if options.overwrite && source_is_file => {
            access.check(conn, destination, Need::Write).await?;
            if options.target_precondition.is_conditional() {
                let current = locked_version(conn, access.tenant, file.id).await?;
                options
                    .target_precondition
                    .check_destination(Some((file.id, current)))
                    .map_err(|error| error.at(to))?;
            }
            Ok(Some(file))
        }
        Destination::File(_) | Destination::Occupied => Err(AppError::already_exists(to)),
```

(the `let file = destination.node.clone().ok_or_else(|| AppError::internal(..))?;` lines go).

In `move_locked`: `destination_carrier(conn, .., destination, replaced.as_ref(), max_hops)` →
`destination_carrier(conn, .., destination, replaced, max_hops)`;
`if let Some(file) = &replaced {` → `if let Some(file) = replaced {`.

- [ ] **Step 4: The admin closures borrow the node**

`store/links.rs` `delete_link`: `Some(node) if node.kind == NodeKind::Link => node.clone(),` →
`Some(node) if node.kind == NodeKind::Link => node,`.

`store/anchors.rs` `delete_anchor`:

```rust
                let anchor = resolved
                    .node
                    .as_ref()
                    .filter(|node| node.kind == NodeKind::Dir)
                    .ok_or_else(|| AppError::invalid_request("path is not an anchor").at(path))?;
```

and `unmake_carrier_locked(tx, .., &anchor, parent)` → `(tx, .., anchor, parent)`,
`audit_carrier_removed(tx, .., &anchor, &resolved.physical, parent)` →
`(tx, .., anchor, &resolved.physical, parent)`.

`store/acl.rs` `remove_acl`:

```rust
                let node = resolved
                    .node
                    .as_ref()
                    .filter(|node| node.is_carrier())
                    .ok_or_else(|| {
                        AppError::invalid_request("path is not an ACL carrier").at(path)
                    })?;
```

and `&node` → `node` in the `unmake_carrier_locked`, `audit_carrier_removed` and
`remove_anchor_if_unused` calls.

Check: `grep -n "node.clone()\|\.node\.clone()\|file.clone()" crates/mindmount-server/src/store/{access,moves,links,anchors,acl}.rs`
prints nothing.

- [ ] **Step 5: Run.** The Step 1 filters, then `cargo test -p mindmount-server --lib`. Expected: all
  pass. Then `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`;
  `cargo test --workspace`.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/store/access.rs crates/mindmount-server/src/api/files.rs \
  crates/mindmount-server/src/store/files.rs crates/mindmount-server/src/store/edit.rs \
  crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/moves.rs \
  crates/mindmount-server/src/store/links.rs crates/mindmount-server/src/store/anchors.rs \
  crates/mindmount-server/src/store/acl.rs
git commit -m "$(cat <<'EOF'
refactor(server): the checked file and the move destination borrow their row

check_existing_file returns &NodeRow like classify_target, Destination::File
carries the row, and the admin closures borrow the node instead of cloning it.
The "file destination without its node" internal error cannot happen anymore.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Task P3: `Readable` in place of `Option<&[CarrierId]>` (R-server-store-02)

**Files:**
- Modify: `crates/mindmount-server/src/store/access.rs`: new `Readable` (after `Perm`, `:24-27`),
  `PermCache` (`:107-145`), `Access::readable` (`:182-185`), `folder_visibility` (`:258-261`),
  `target_visible` (`:368-378`), `node_below_free_path` (`:401-402`), `check_file_write`
  (`:426-427`), `readable_carrier_ids` (`:486-508`), `is_readable` (`:510-513`, deleted).
- Modify: `crates/mindmount-server/src/store/write.rs` (`:8`, `nodes_below` `:108-147`,
  `node_below` `:151-160`, `reject_nodes_below` `:165-179`, `reject_implicit_folder` `:242-251`).
- Modify: `crates/mindmount-server/src/store/listing.rs` (`list_children` `:70-110`,
  `existing_folders` `:153-184`, `has_readable_descendant` `:256-275`, `list_page` `:309-323`).
- Modify: `crates/mindmount-server/src/store/tree.rs` (`visible_listing` `:158-166`),
  `crates/mindmount-server/src/store/history.rs` (`:112`, `:129`, `:153`, `visible_entry`
  `:188-199`, `:389-393`, tests `:568-629`),
  `crates/mindmount-server/src/store/search/mod.rs` (`:10`, `SearchRoot` `:38-44`, `:145`),
  `crates/mindmount-server/src/store/search/glob.rs` (`:111`),
  `crates/mindmount-server/src/store/search/grep.rs` (`:330`),
  `crates/mindmount-server/src/store/acl.rs` (`:10`, `readable_carriers_within_paths` `:398-428`,
  `get_readable_ids` `:430-458`),
  `crates/mindmount-server/src/store/batch/write.rs` (`:256-269`),
  `crates/mindmount-server/src/store/batch/lookup.rs` (`:43`),
  `crates/mindmount-server/src/store/batch/read.rs` (`:467`).
- Test: `crates/mindmount-server/tests/it/access.rs` (`:6`, `:202-211`).

**Interfaces:**
- Consumes: `CarrierId`, `TenantId` (N).
- Produces (`crate::store::access`, public): `pub enum Readable { All, Only(Arc<[CarrierId]>) }`,
  `Readable::allows(&self, CarrierId) -> bool`, `Readable::sql_filter(&self) -> Option<&[CarrierId]>`.
  `readable_carrier_ids(..) -> AppResult<Readable>`; `Access::readable(..) -> AppResult<Readable>`.
  Every `readable: Option<&[CarrierId]>` parameter becomes `readable: &Readable`. Removed:
  `access::is_readable`.

Behaviour pinned by existing tests: `access::` (`readable_carrier_ids` directly), `acl::`
(readable-ids, all and narrowed), `browse::` (implicit folders, hidden links, displaced folders),
`search::`, `tree::`, `history::`, `batch::` (lookup, read prefix, write-batch below-path checks),
`files_write::` (writes over implicit folders), `concealment::`, `isolation::`; unit
`store::history::tests::*`; `query_plans` (binds its own arrays, unchanged).

- [ ] **Step 1: Name the tests.** Run
  `cargo test -p mindmount-server --test it -- access:: acl:: browse:: search:: tree:: history:: batch:: files_write:: concealment:: isolation::`
  on the tree before the change. Expected: all pass.

- [ ] **Step 2: Add the type** (`store/access.rs`, after `Perm`)

```rust
/// The carriers a caller may read: the one input of every ACL filter.
#[derive(Debug, Clone)]
pub enum Readable {
    /// No filter: the caller bypasses the ACL (`fs:admin`).
    All,
    /// Only these carriers; empty when the caller may read nothing (no `fs:read`).
    Only(Arc<[CarrierId]>),
}

impl Readable {
    pub fn allows(&self, carrier: CarrierId) -> bool {
        match self {
            Self::All => true,
            Self::Only(ids) => ids.contains(&carrier),
        }
    }

    /// The bind value of a `$n::uuid[] IS NULL OR acl_node_id = ANY($n)` filter, where SQL
    /// `NULL` stands for `All`. This is the one place that convention is written: a
    /// `sql_filter().unwrap_or_default()` would turn "every carrier" into "none".
    pub fn sql_filter(&self) -> Option<&[CarrierId]> {
        match self {
            Self::All => None,
            Self::Only(ids) => Some(ids),
        }
    }
}
```

- [ ] **Step 3: Produce and cache it**

```rust
/// Carriers the caller may read, for `acl_node_id = ANY(..)` filters.
pub async fn readable_carrier_ids(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
) -> AppResult<Readable> {
    if caller.bypasses_acl() {
        return Ok(Readable::All);
    }
    if !caller.scopes.read {
        return Ok(Readable::Only(Arc::from([])));
    }
    let ids: Vec<CarrierId> = sqlx::query_scalar(..) // the query and binds stay as they are
        ..;
    Ok(Readable::Only(Arc::from(ids)))
}
```

`PermCache`: field `readable: Option<Option<Arc<[CarrierId]>>>` (doc "`readable_carrier_ids`,
once looked up.") → `readable: Option<Readable>`; its method:

```rust
    async fn readable(
        &mut self,
        conn: &mut PgConnection,
        tenant: TenantId,
        caller: &Caller,
    ) -> AppResult<Readable> {
        if let Some(readable) = &self.readable {
            return Ok(readable.clone());
        }
        let readable = readable_carrier_ids(conn, tenant, caller).await?;
        self.readable = Some(readable.clone());
        Ok(readable)
    }
```

`Access::readable`: doc "The carriers the caller may read." and return type `AppResult<Readable>`.

Delete `pub(crate) fn is_readable(..)`.

- [ ] **Step 4: Consume it (one pattern per kind of site)**

Pattern A, a parameter: `readable: Option<&[CarrierId]>` → `readable: &Readable` in
`write.rs::{nodes_below, node_below, reject_nodes_below}`, `listing.rs::{list_children,
existing_folders, has_readable_descendant}`, `history.rs::visible_entry`,
`acl.rs::readable_carriers_within_paths`. Call sites pass `&readable` where they passed
`readable.as_deref()` or `readable`:
`access.rs` (`folder_visibility`, `target_visible`, `node_below_free_path`), `write.rs`
(`node_below`'s forward, `reject_implicit_folder`), `listing.rs` (`list_children`'s forward to
`existing_folders`, `list_page`), `tree.rs::visible_listing`, `history.rs::list_changes` (the
`visible_entry` call), `acl.rs::get_readable_ids`, `batch/write.rs` (`nodes_below`,
`reject_nodes_below`).

Pattern B, a SQL bind of the `NULL`-means-all filter: `.bind(readable)` (in `list_children`,
`existing_folders`, `readable_carriers_within_paths`) and `.bind(readable.as_deref())` /
`.bind(root.readable.as_deref())` (in `history.rs` twice, `search/mod.rs`, `search/glob.rs`,
`search/grep.rs`, `batch/lookup.rs`, `batch/read.rs`) → `.bind(readable.sql_filter())` /
`.bind(root.readable.sql_filter())`.

Pattern C, a membership test:
- `access.rs::target_visible`: `if readable.as_deref().is_none_or(|ids| ids.contains(&target.carrier_id)) {`
  → `if readable.allows(target.carrier_id) {`.
- `access.rs::check_file_write`: `below.is_some_and(|node| is_readable(readable.as_deref(), node.carrier_id))`
  → `below.is_some_and(|node| readable.allows(node.carrier_id))`.
- `write.rs::reject_nodes_below`: `if is_readable(readable, node.carrier_id) {` →
  `if readable.allows(node.carrier_id) {`.
- `history.rs::visible_entry`: `let can_read = |carrier: CarrierId| readable.is_none_or(|ids| ids.contains(&carrier));`
  → `let can_read = |carrier: CarrierId| readable.allows(carrier);`.

Pattern D, the two places that branch on "all":
- `listing.rs::has_readable_descendant`:

  ```rust
  /// Whether any node below `folder` has a carrier in `readable`. An implicit folder is
  /// visible to a caller exactly then.
  pub async fn has_readable_descendant(
      conn: &mut PgConnection,
      tenant: TenantId,
      folder: &FsPath,
      readable: &Readable,
  ) -> AppResult<bool> {
      let Readable::Only(ids) = readable else {
          return has_descendants(conn, tenant, folder).await;
      };
      let (lo, hi) = folder.descendant_bounds();
      Ok(sqlx::query_scalar(READABLE_DESCENDANTS_SQL)
          .bind(tenant)
          .bind(lo)
          .bind(hi)
          .bind(&ids[..])
          .fetch_one(&mut *conn)
          .await
          .db("has_readable_descendant")?)
  }
  ```

- `acl.rs::get_readable_ids`:

  ```rust
      let response = match (&caller.paths, readable) {
          (None, Readable::All) => ReadableIdsResponse {
              all: true,
              ids: Vec::new(),
              paths: None,
          },
          (None, Readable::Only(ids)) => ReadableIdsResponse {
              all: false,
              ids: ids.to_vec(),
              paths: None,
          },
          (Some(allowed), readable) => ReadableIdsResponse {
              all: false,
              ids: readable_carriers_within_paths(&mut tx, tenant, &readable, allowed).await?,
              paths: Some(allowed.clone()),
          },
      };
  ```

Pattern E, the ordering preference in `write.rs::nodes_below` (today
`.bind(readable.unwrap_or_default())`):

```rust
    // Only orders the candidates: under `All` every node is readable, so none is preferred.
    let preferred: &[CarrierId] = match readable {
        Readable::All => &[],
        Readable::Only(ids) => ids,
    };
```

and `.bind(preferred)` in place of `.bind(readable.unwrap_or_default())`.

`search/mod.rs`: `SearchRoot.readable`: doc "The carriers the caller may read." and type
`Readable`; remove `use std::sync::Arc;`. `open_search_root` keeps `let readable =
access.readable(conn).await?;`.

Imports: `write.rs` `use super::access::{Access, Readable, readable_carrier_ids};`; add
`use super::access::Readable;` (or extend the existing `access` import) in `listing.rs`,
`history.rs`, `search/mod.rs`, `acl.rs`; `access.rs` keeps `use std::sync::Arc;`.

- [ ] **Step 5: Tests use the type**

`store/history.rs` tests (add `use std::sync::Arc;` and `use crate::store::access::Readable;`):
`Some(&[public][..]),` → `&Readable::Only(Arc::from([public])),` (two tests); `None,` →
`&Readable::All,` (`a_caller_who_reads_both_sides_sees_the_whole_row`).

`tests/it/access.rs` (import `Readable` next to `readable_carrier_ids`):

```rust
    let Readable::Only(ids) = readable_carrier_ids(&mut tx, tenant, &carol).await.unwrap() else {
        panic!("carol does not bypass the ACL");
    };
    assert_eq!(ids.len(), 2, "root (tenant:*) and /team");
    let admin = caller(&app, "ops", &[], "fs:admin");
    assert!(matches!(
        readable_carrier_ids(&mut tx, tenant, &admin).await.unwrap(),
        Readable::All
    ));
```

- [ ] **Step 6: Check the old forms are gone**

```bash
grep -rn "is_readable\|Option<&\[CarrierId\]>\|Option<Arc<\[\|readable.as_deref\|readable.unwrap_or\|is_none_or(|ids" crates/mindmount-server/src
```

Expected: only `Readable::sql_filter`'s own `-> Option<&[CarrierId]>` line.

- [ ] **Step 7: Run.** The Step 1 filters, `cargo test -p mindmount-server --lib store::`,
  `cargo test -p mindmount-server --test query_plans`. Expected: all pass. Then
  `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`;
  `cargo test --workspace`.

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-server/src/store/access.rs crates/mindmount-server/src/store/write.rs \
  crates/mindmount-server/src/store/listing.rs crates/mindmount-server/src/store/tree.rs \
  crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/search/mod.rs \
  crates/mindmount-server/src/store/search/glob.rs crates/mindmount-server/src/store/search/grep.rs \
  crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/batch/write.rs \
  crates/mindmount-server/src/store/batch/lookup.rs crates/mindmount-server/src/store/batch/read.rs \
  crates/mindmount-server/tests/it/access.rs
git commit -m "$(cat <<'EOF'
refactor(server): readable carriers are a Readable enum, not Option<&[Uuid]>

Readable::All and Readable::Only replace None-means-all. allows() replaces
is_readable and the inline closures; sql_filter() is the one place the
NULL-means-all bind convention lives.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Task P4: `to_entry` takes `Perm`; the tree builds its entries by name (R-server-store-18, narrowed)

**Files:**
- Modify: `crates/mindmount-server/src/store/node.rs` `NodeRow::to_entry` (`:142-166`), imports.
- Modify (callers): `crates/mindmount-server/src/store/stat.rs` (`:32`, `:34`, `:38`),
  `crates/mindmount-server/src/store/listing.rs` (`:346-347`),
  `crates/mindmount-server/src/store/batch/lookup.rs` (`:53-54`),
  `crates/mindmount-server/src/store/batch/read.rs` (`Candidate` `:231-240`, `:268-276`, `:382`,
  `:483-487`), `crates/mindmount-server/src/store/links.rs` (`:146`),
  `crates/mindmount-server/src/store/edit.rs` (`:128`, `:184`),
  `crates/mindmount-server/src/store/write.rs` (`:95`),
  `crates/mindmount-server/src/store/history.rs` (`:479`),
  `crates/mindmount-server/src/store/anchors.rs` (`:162`),
  `crates/mindmount-server/src/store/batch/write.rs` (`:315`).
- Modify: `crates/mindmount-server/src/store/tree.rs` `visit_child` (`:91-128`).

**Interfaces:**
- Consumes: `store::access::Perm` (existing).
- Produces: `NodeRow::to_entry(&self, shown_path: &FsPath, perm: Perm) -> EntryMeta`;
  `NodeRow::to_entry_after_change(&self, shown_path: &FsPath) -> EntryMeta`; private
  `tree::tree_entry(path: FsPath, depth: u32, node: &ChildNode) -> TreeEntry`.

Behaviour pinned by existing tests (`can_write` and tree entries are in their JSON):
`browse::` (stat, list), `tree::`, `batch::` (read, lookup, write), `links::`, `anchors::`,
`edit::`, `files_write::`, `history::` (restore), `client_routes::tree_walks_the_folder_breadth_first`.

- [ ] **Step 1: Name the tests.** Run
  `cargo test -p mindmount-server --test it -- browse:: tree:: batch:: links:: anchors:: edit:: files_write:: history:: client_routes::`
  before the change. Expected: all pass.

- [ ] **Step 2: Split `to_entry`** (`store/node.rs`; add `use super::access::Perm;`)

```rust
    /// The entry shown at `shown_path` (virtual when reached through a link) to a caller with
    /// `perm` on the node's carrier.
    pub fn to_entry(&self, shown_path: &FsPath, perm: Perm) -> EntryMeta {
        self.entry(shown_path, perm.write)
    }

    /// The entry answered after a change the caller just made to the node. The change needed
    /// write access, so the entry says the caller can write.
    pub fn to_entry_after_change(&self, shown_path: &FsPath) -> EntryMeta {
        self.entry(shown_path, true)
    }

    fn entry(&self, shown_path: &FsPath, can_write: bool) -> EntryMeta {
        EntryMeta {
            // the body of today's `to_entry`, unchanged
        }
    }
```

- [ ] **Step 3: Callers**

| File | Before | After |
|---|---|---|
| `stat.rs` | `link.to_entry(path, target_perm.write)` | `link.to_entry(path, target_perm)` |
| `stat.rs` | `file.to_entry(path, perm.write)` | `file.to_entry(path, perm)` |
| `stat.rs` | `anchor.to_entry(path, perm.write)` | `anchor.to_entry(path, perm)` |
| `listing.rs` `list_page` | `let can_write = access.perm(&mut tx, effective_carrier).await?.write;`<br>`entries.push(row.to_entry(&shown, can_write));` | `let perm = access.perm(&mut tx, effective_carrier).await?;`<br>`entries.push(row.to_entry(&shown, perm));` |
| `batch/lookup.rs` | `let can_write = access.perm(&mut tx, row.carrier_id).await?.write;`<br>`entries.push(row.to_entry(&row.path, can_write));` | `let perm = access.perm(&mut tx, row.carrier_id).await?;`<br>`entries.push(row.to_entry(&row.path, perm));` |
| `links.rs` `create_link_locked` | `node.to_entry(path, true)` | `node.to_entry_after_change(path)` |
| `edit.rs` (2) | `.to_entry(&edit.path, true)`, `.to_entry(&body.path, true)` | `.to_entry_after_change(&edit.path)`, `.to_entry_after_change(&body.path)` |
| `write.rs` `WriteOutcome::entry` | `self.node.to_entry(requested, true)` | `self.node.to_entry_after_change(requested)` |
| `history.rs` `restore` | `outcome.node.to_entry(&destination, true)` | `outcome.node.to_entry_after_change(&destination)` |
| `anchors.rs` `put_anchor` | `anchor.to_entry(path, true)` | `anchor.to_entry_after_change(path)` |
| `batch/write.rs` | `nodes[id].to_entry(&p.item.path, true)` | `nodes[id].to_entry_after_change(&p.item.path)` |

`batch/read.rs`: `Candidate::Entry`'s field `can_write: bool,` → `perm: Perm,` (import
`crate::store::access::Perm`); in `into_line` the pattern `can_write,` → `perm,` and
`node.to_entry(&shown, can_write)` → `node.to_entry(&shown, perm)`; in `read_paths`
`can_write: perm.write,` → `perm: *perm,`; in `read_prefix`
`let can_write = access.perm(&mut tx, row.node.carrier_id).await?.write;` →
`let perm = access.perm(&mut tx, row.node.carrier_id).await?;` and `can_write,` → `perm,`.

Check: `grep -rn "to_entry(.*true)\|can_write" crates/mindmount-server/src/store` prints only the
`can_write` parameter of `NodeRow::entry` and the `EntryMeta` field it fills.

- [ ] **Step 4: Name the tree entry** (`store/tree.rs`; add `use super::listing::ChildNode;` if
  not imported)

```rust
/// How the tree shows a child at `path`, `depth` levels down.
fn tree_entry(path: FsPath, depth: u32, node: &ChildNode) -> TreeEntry {
    let folder = TreeEntry {
        path,
        kind: NodeKind::Dir,
        implicit: false,
        depth,
        link_target: None,
        size_bytes: None,
    };
    match node {
        ChildNode::Implicit { .. } => TreeEntry {
            implicit: true,
            ..folder
        },
        ChildNode::Node(row) => TreeEntry {
            kind: row.kind,
            size_bytes: row.size_bytes,
            ..folder
        },
        ChildNode::Link { target, .. } => TreeEntry {
            kind: NodeKind::Link,
            link_target: Some(target.path.clone()),
            ..folder
        },
    }
}
```

`visit_child` body becomes

```rust
    let entry = tree_entry(shown.clone(), folder.level, &child.node);
    let descend = folder.level < depth;
    let next = match child.node {
        ChildNode::Implicit { .. } => Some(physical),
        ChildNode::Node(row) => (row.kind == NodeKind::Dir).then_some(physical),
        ChildNode::Link { row, target } => {
            let traversable = row.traverse == Some(true) && target.kind == NodeKind::Dir;
            (traversable && descend && visited.insert(target.path.clone())).then_some(target.path)
        }
    };
    let next = next.filter(|_| descend).map(|physical| Folder {
        physical,
        shown,
        level: folder.level + 1,
    });
    (entry, next)
```

(`ChildNode::Node(row)` with `row.kind == NodeKind::Dir` — today the `entry` closure gave a file or
anchor its own `kind`, which `tree_entry` keeps.)

- [ ] **Step 5: Run.** The Step 1 filters and `cargo test -p mindmount-server --lib`. Expected: all
  pass. Then `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`;
  `cargo test --workspace`.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/stat.rs \
  crates/mindmount-server/src/store/listing.rs crates/mindmount-server/src/store/batch/lookup.rs \
  crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/links.rs \
  crates/mindmount-server/src/store/edit.rs crates/mindmount-server/src/store/write.rs \
  crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/anchors.rs \
  crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/store/tree.rs
git commit -m "$(cat <<'EOF'
refactor(server): to_entry takes Perm and the tree names its entries

NodeRow::to_entry takes the caller's Perm; the seven answers after a change
use to_entry_after_change instead of a bare `true`. The tree builds each
TreeEntry with tree_entry instead of a four-argument closure.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Task P5: the `?path=` query structs carry a typed path on the client (R-client-cli-02, narrowed)

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs`: module doc (`:1-2`), `StatQuery`, `ListQuery`,
  `ChangesQuery`, `PathQuery`, `TreeQuery`, `VersionsQuery` (`:46-91`), tests (`:93-207`).
- Modify (server, reads `String`): `crates/mindmount-server/src/api/browse.rs` (`:2`, `:26`, `:42`),
  `crates/mindmount-server/src/api/history.rs` (`:3`, `:30`, `:54`),
  `crates/mindmount-server/src/api/search.rs` (`:2`, `:55`),
  `crates/mindmount-server/src/api/admin.rs` (`:12-14`, `:98`, `:147`, `:197`, `:214`),
  `crates/mindmount-server/src/api/extract.rs` (`PathQuery` `:154-158` deleted; `use serde::Deserialize;` `:13`).
- Modify (client, builds `FsPath`): `crates/mindmount-client/src/endpoints/tree.rs` (`:17-20`,
  `:32-36`), `crates/mindmount-client/src/endpoints/history.rs` (`:15-18`, `:31-40`),
  `crates/mindmount-client/src/endpoints/admin.rs` (`:13-17`).
- Modify: `crates/mindmount-cli/src/commands/files.rs` (`:141-146`),
  `crates/mindmount-server/tests/it/client_routes.rs` (`:34-39`).
- Test: `crates/mindmount-server/tests/it/errors.rs` (new test).
- Temporary (never committed): `mod dump` in `crates/mindmount-server/src/openapi.rs` (as in P1).

**Interfaces:**
- Consumes: `NodeId` (N) in `VersionsQuery.node_id`.
- Produces: `StatQuery<P = FsPath>`, `ListQuery<P = FsPath>`, `ChangesQuery<P = FsPath>`,
  `PathQuery<P = FsPath>`, `TreeQuery<P = FsPath>`, `VersionsQuery<P = FsPath>` (`path: P`, or
  `Option<P>` for `VersionsQuery`). The client's public API: `Client::tree(&TreeQuery)` now takes a
  typed path. Removed: `mindmount_server::api::extract::PathQuery`.

Behaviour pinned by existing tests: proto `wire::tests::every_query_field_has_its_wire_name`,
`wire::tests::changes_query_encodes_its_time_range_and_op` (exact query strings); server
`browse::`, `history::`, `tree::`, `acl::`, `anchors::`, `links::`, `client_routes::`; CLI
`commands::files::tests::file_commands_keep_their_json_contract`. Nothing pins the JSON
`invalid_path` answer to a bad `?path=`; Step 2 adds it.

- [ ] **Step 1: Dump the OpenAPI document** (the P1 Step 1 module and command, output
  `$PWD/target/openapi-before.json`).

- [ ] **Step 2: Pin the `invalid_path` answer on every `?path=` route**

Append to `crates/mindmount-server/tests/it/errors.rs`:

```rust
/// A `?path=` that is not a valid path answers `invalid_path` as JSON on every route that takes
/// one, never axum's plain-text query rejection. The server's query structs read the path as a
/// `String` for this.
#[tokio::test]
async fn an_invalid_query_path_answers_invalid_path() {
    let app = TestApp::spawn().await;
    let routes = [
        (Method::GET, "/v1/stat"),
        (Method::GET, "/v1/list"),
        (Method::GET, "/v1/tree"),
        (Method::GET, "/v1/changes"),
        (Method::GET, "/v1/versions"),
        (Method::GET, "/v1/acl"),
        (Method::DELETE, "/v1/acl"),
        (Method::DELETE, "/v1/anchors"),
        (Method::DELETE, "/v1/links"),
    ];
    for (method, route) in routes {
        let response = app
            .root()
            .request(method, &format!("{route}?path=relative"))
            .send()
            .await
            .unwrap();
        let error = common::assert_refused(response, 400, ErrorCode::InvalidPath).await;
        assert_eq!(error.message, "path must start with '/'", "{route}");
    }
}
```

Run: `cargo test -p mindmount-server --test it -- errors::an_invalid_query_path_answers_invalid_path`
Expected: PASS.

- [ ] **Step 3: Make the structs generic** (`crates/mindmount-proto/src/wire.rs`)

Module doc, after the first paragraph:

```rust
//! HTTP wire contract shared by the server and its clients: header names, routes and
//! query-string shapes.
//!
//! The `?path=` query structs take the path's type as a parameter. A client builds them with
//! `FsPath` (the default), so it sends only valid paths. The server reads them with `String`,
//! so an invalid `?path=` reaches the handler and answers `invalid_path` as JSON, where axum
//! would reject the whole query with plain text.
```

(keep the module doc's first sentence exactly as it is today; only the second paragraph is new).

Add `use crate::path::FsPath;` and replace the six structs:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatQuery<P = FsPath> {
    pub path: P,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListQuery<P = FsPath> {
    pub path: P,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesQuery<P = FsPath> {
    pub path: P,
    #[serde(default)]
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub op: Option<ChangeOp>,
    pub cursor: Option<ChangeId>,
    pub limit: Option<usize>,
}

/// The `?path=` query of the routes that take only a path (`GET /v1/acl`, the `DELETE`s of
/// `/v1/acl`, `/v1/anchors` and `/v1/links`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathQuery<P = FsPath> {
    pub path: P,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeQuery<P = FsPath> {
    pub path: P,
    pub depth: Option<u32>,
    pub per_dir: Option<usize>,
    pub limit: Option<usize>,
}

/// Exactly one of `path` and `node_id`; a deleted file is reached by its `node_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsQuery<P = FsPath> {
    pub path: Option<P>,
    pub node_id: Option<NodeId>,
}
```

(`cursor` and `node_id` keep whatever types N gave them; shown here as `ChangeId` and `NodeId`.)

Tests in the same file: add `fn path(raw: &str) -> FsPath { FsPath::parse(raw).unwrap() }` next to
`at`, and replace every `path: "/a".into()` / `path: "/a b".into()` with `path: path("/a")` /
`path: path("/a b")`, and `path: Some("/a".into())` with `path: Some(path("/a"))`. The literal with
no path cannot infer `P` (a default type parameter is not used for inference), so the "versions by
node id" case spells it: `encoded(VersionsQuery {` → `encoded(VersionsQuery::<FsPath> {`; its
fields stay as they are.

The expected query strings do not change.

- [ ] **Step 4: The server reads `String`**

| File | Before | After |
|---|---|---|
| `api/browse.rs` | `Query(query): Query<StatQuery>,` / `Query<ListQuery>` | `Query<StatQuery<String>>` / `Query<ListQuery<String>>` |
| `api/history.rs` | `Query<ChangesQuery>` / `Query<VersionsQuery>` | `Query<ChangesQuery<String>>` / `Query<VersionsQuery<String>>` |
| `api/search.rs` | `Query<TreeQuery>` | `Query<TreeQuery<String>>` |
| `api/admin.rs` (4) | `Query(query): Query<PathQuery>,` | `Query(query): Query<PathQuery<String>>,` |

`api/admin.rs`: drop `PathQuery` from the `use super::extract::{..}` list and add `PathQuery` to
its `mindmount_proto::wire` import (or add `use mindmount_proto::wire::PathQuery;`).
`api/extract.rs`: delete the `PathQuery` struct and its doc line, and `use serde::Deserialize;`
(nothing else in the file uses it). The handler bodies (`parse_query_path(&query.path)?`,
`check_requested_path`) do not change.

Check: `grep -rn "Query<\(Stat\|List\|Changes\|Path\|Tree\|Versions\)Query>" crates/mindmount-server/src`
prints nothing.

- [ ] **Step 5: The client builds `FsPath`**

| File | Before | After |
|---|---|---|
| `endpoints/tree.rs` `stat` | `StatQuery { path: path.as_str().to_owned(), }` | `StatQuery { path: path.clone() }` |
| `endpoints/tree.rs` `list` | `path: path.as_str().to_owned(),` | `path: path.clone(),` |
| `endpoints/history.rs` `versions` | `path: Some(path.as_str().to_owned()),` | `path: Some(path.clone()),` |
| `endpoints/history.rs` `changes` | `path: path.as_str().to_owned(),` | `path: path.clone(),` |
| `endpoints/admin.rs` `path_query` | `PathQuery { path: path.as_str().to_owned(), }` | `PathQuery { path: path.clone() }` |
| CLI `commands/files.rs` `Tree` arm | `path: path.as_str().to_owned(),` | `path,` |
| `tests/it/client_routes.rs` | `path: "/t".into(),` | `path: p("/t"),` |

Check: `grep -rn "path: path.as_str().to_owned()" crates/` prints nothing.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-proto wire::
cargo test -p mindmount-client
cargo test -p mindmount-cli
cargo test -p mindmount-server --test it -- errors:: browse:: history:: tree:: acl:: anchors:: links:: client_routes::
```

Expected: all pass.

- [ ] **Step 7: Diff the OpenAPI document** (P1 Step 9's commands). Expected: no output (the query
  parameters are the hand-written `QueryPath` and tuples). Delete the temporary module and both
  JSON files.

- [ ] **Step 8: Full checks.** `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`;
  `cargo test --workspace`; `docker/dev/linux-check.sh` (CLI change).

- [ ] **Step 9: Commit**

```bash
git add crates/mindmount-proto/src/wire.rs \
  crates/mindmount-server/src/api/browse.rs crates/mindmount-server/src/api/history.rs \
  crates/mindmount-server/src/api/search.rs crates/mindmount-server/src/api/admin.rs \
  crates/mindmount-server/src/api/extract.rs \
  crates/mindmount-client/src/endpoints/tree.rs crates/mindmount-client/src/endpoints/history.rs \
  crates/mindmount-client/src/endpoints/admin.rs crates/mindmount-cli/src/commands/files.rs \
  crates/mindmount-server/tests/it/client_routes.rs crates/mindmount-server/tests/it/errors.rs
git commit -m "$(cat <<'EOF'
refactor(proto): query structs take the path type, FsPath on the client

StatQuery, ListQuery, ChangesQuery, PathQuery, TreeQuery and VersionsQuery
are generic over the path. The client builds them with FsPath; the server
reads String so an invalid ?path= still answers invalid_path as JSON, which a
new test pins. The server's duplicate PathQuery is gone. The query strings and
the OpenAPI document are unchanged.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Task P6: `Auth::Open(OpenIdentity)` cannot hold groups without a principal (CC-D05 Part A)

**Files:**
- Modify: `crates/mindmount-client/src/auth.rs` (`Auth` `:9-20`, `open` / `open_as` `:22-45`,
  `Debug` `:47-64`).
- Modify: `crates/mindmount-client/src/transport.rs` `Client::request` (`:200-212`).
- Modify: `crates/mindmount-client/src/lib.rs` (`:10`).
- Modify: `crates/mindmount-cli/src/mount.rs` test `a_token_file_wins_over_a_token` (`:166`).

**Interfaces:**
- Produces (client public API): `pub struct OpenIdentity { pub tenant: String, pub principal:
  Option<OpenPrincipal> }`, `pub struct OpenPrincipal { pub name: String, pub groups: Vec<String> }`,
  `Auth::Open(OpenIdentity)`. `Auth::open(tenant)` and `Auth::open_as(tenant, principal, groups)`
  keep their signatures.

Behaviour pinned by existing tests: `transport::tests::each_auth_mode_sends_its_headers` (root,
principal with groups, bearer, token file); the server's `client::` and `client_routes::`, the
testkit and the mount tests use `Auth::open` / `open_as`.

- [ ] **Step 1: Name the test.** `cargo test -p mindmount-client --lib transport::tests::each_auth_mode_sends_its_headers`.
  Expected: PASS.

- [ ] **Step 2: Split the identity** (`auth.rs`)

```rust
#[derive(Clone)]
pub enum Auth {
    Bearer(String),
    /// A JWT read from this file: again when the file changes, and after a `401`.
    TokenFile(PathBuf),
    /// Open mode (`MINDMOUNT_AUTH_MODE=none`).
    Open(OpenIdentity),
}

/// Who an open-mode client acts as. Groups belong to a principal: the server refuses the groups
/// header without the principal header, so this type cannot hold one without the other.
#[derive(Debug, Clone)]
pub struct OpenIdentity {
    pub tenant: String,
    /// `None`: root, which the ACL does not apply to.
    pub principal: Option<OpenPrincipal>,
}

#[derive(Debug, Clone)]
pub struct OpenPrincipal {
    pub name: String,
    pub groups: Vec<String>,
}

impl Auth {
    /// Open mode in `tenant`, as root: no principal and no groups.
    pub fn open(tenant: impl Into<String>) -> Self {
        Self::Open(OpenIdentity {
            tenant: tenant.into(),
            principal: None,
        })
    }

    /// Open mode in `tenant` as `principal`, in `groups`.
    pub fn open_as(
        tenant: impl Into<String>,
        principal: impl Into<String>,
        groups: &[&str],
    ) -> Self {
        Self::Open(OpenIdentity {
            tenant: tenant.into(),
            principal: Some(OpenPrincipal {
                name: principal.into(),
                groups: groups.iter().map(|group| (*group).to_owned()).collect(),
            }),
        })
    }
}
```

`Debug for Auth`: the `Open` arm becomes
`Self::Open(identity) => f.debug_tuple("Open").field(identity).finish(),` (the bearer stays
redacted; an open identity holds no secret).

`lib.rs`: `pub use auth::Auth;` → `pub use auth::{Auth, OpenIdentity, OpenPrincipal};`.

- [ ] **Step 3: Send the headers from the identity** (`transport.rs`, `Client::request`)

```rust
            Auth::Open(identity) => {
                let mut builder = builder.header(TENANT_HEADER, &identity.tenant);
                if let Some(principal) = &identity.principal {
                    builder = builder.header(PRINCIPAL_HEADER, &principal.name);
                    if !principal.groups.is_empty() {
                        builder = builder.header(GROUPS_HEADER, principal.groups.join(","));
                    }
                }
                builder
            }
```

- [ ] **Step 4: The CLI test matches the new variant** (`crates/mindmount-cli/src/mount.rs`):
  `Auth::Open { .. }` → `Auth::Open(_)`.

Check: `grep -rn "Auth::Open {" crates/` prints nothing.

- [ ] **Step 5: Run.** `cargo test -p mindmount-client`; `cargo test -p mindmount-server --test it -- client:: client_routes::`;
  `cargo test -p mindmount-mount --test it -- remote::`. Expected: all pass. Then
  `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace`;
  `docker/dev/linux-check.sh` (it compiles and tests `mount.rs`).

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-client/src/auth.rs crates/mindmount-client/src/transport.rs \
  crates/mindmount-client/src/lib.rs crates/mindmount-cli/src/mount.rs
git commit -m "$(cat <<'EOF'
refactor(client): Auth::Open holds an OpenIdentity

Groups live on OpenPrincipal, so open mode cannot express groups without a
principal, a request the server refuses. Auth::open and Auth::open_as keep
their signatures.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Task P7: the CLI dispatches API and local commands without `unreachable!` (R-client-cli-06)

**Files:**
- Modify: `crates/mindmount-cli/src/commands/mod.rs` (new `ApiCommand` after `Respond`, `:33-36`;
  imports `:1`).
- Modify: `crates/mindmount-cli/src/main.rs`: `Command` (`:27-57`), `impl Command` (`:59-67`,
  deleted), `main` (`:78-83`), `run` (`:93-112`), `run_local` (`:114-142`, replaced).

**Interfaces:**
- Produces (CLI-internal): `pub enum ApiCommand { Admin(AdminCommand), File(FileCommand),
  Search(SearchCommand), History(HistoryCommand) }` with `check_usage(&self) -> Result<(), String>`
  and `impl Respond for ApiCommand`. `Command::Api(ApiCommand)` replaces the four API variants.
- Unchanged: every command, flag, help text and output (binding rule 1).

Behaviour pinned by existing tests: `tests::cli_definition_is_valid`,
`tests::connection_options_follow_the_subcommand`, the Linux-only mount parse tests in
`main.rs`, `commands::*::tests` (JSON contracts), and the CLI integration tests in
`crates/mindmount-cli/tests/it/`. The help text has no test; Steps 1 and 5 diff it.

- [ ] **Step 1: Save the help text**

```bash
cargo run -q -p mindmount-cli -- --help > $PWD/target/cli-help-before.txt
```

- [ ] **Step 2: `ApiCommand`** (`commands/mod.rs`; `use clap::{Args, Subcommand};`)

```rust
/// The commands that talk to the file API. `run` answers them with one client; nothing else
/// builds one.
#[derive(Subcommand)]
pub enum ApiCommand {
    #[command(flatten)]
    Admin(AdminCommand),
    #[command(flatten)]
    File(FileCommand),
    #[command(flatten)]
    Search(SearchCommand),
    #[command(flatten)]
    History(HistoryCommand),
}

impl ApiCommand {
    /// The usage rules clap cannot express, checked before anything runs.
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Admin(command) => command.check_usage(),
            Self::File(command) => command.check_usage(),
            Self::Search(_) | Self::History(_) => Ok(()),
        }
    }
}

impl Respond for ApiCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Admin(command) => command.respond(client, printer).await,
            Self::File(command) => command.respond(client, printer).await,
            Self::Search(command) => command.respond(client, printer).await,
            Self::History(command) => command.respond(client, printer).await,
        }
    }
}
```

- [ ] **Step 3: `Command` nests it at the same place** (`main.rs`). The four flattened variants
  between `Migrate` and `Keys` become one, so the subcommands keep their order in `--help`:

```rust
    /// Apply database migrations. Use an owner role, not the server's role.
    Migrate(commands::MigrateArgs),
    #[command(flatten)]
    Api(commands::ApiCommand),
    /// Development key pairs.
    Keys {
```

Delete `impl Command { fn check_usage .. }`. In `main`:

```rust
    let cli = Cli::parse();
    if let Command::Api(command) = &cli.command
        && let Err(message) = command.check_usage()
    {
        Cli::command()
            .error(clap::error::ErrorKind::ArgumentConflict, message)
            .exit();
    }
```

- [ ] **Step 4: One exhaustive dispatch** (`main.rs`, replacing `run` and `run_local`)

```rust
async fn run(cli: Cli) -> ExitCode {
    let connection = &cli.connection;
    match cli.command {
        Command::Api(command) => respond(command, connection, cli.json).await,
        Command::Serve { config } => local_outcome(
            async { mindmount_server::app::serve(Config::load(config.as_deref())?).await }.await,
        ),
        Command::Migrate(args) => local_outcome(args.run().await),
        Command::Keys { command } => local_outcome(command.run().await),
        Command::Token { command } => local_outcome(command.run().await),
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => local_outcome(args.run(connection).await),
    }
}

/// An API command. Only this path builds a client: building one needs CA certificates, which a
/// box that only runs `serve` or `migrate` may lack.
async fn respond(command: commands::ApiCommand, connection: &commands::Connection, json: bool) -> ExitCode {
    let printer = Printer::new(json);
    match command.respond(&connection.client(), &printer).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !error.is::<Reported>() {
                printer.error(&error);
            }
            ExitCode::FAILURE
        }
    }
}

/// The outcome of a command that does not talk to the file API: errors print as before
/// (`Error: ...`).
fn local_outcome(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}
```

The `#[cfg_attr(.., allow(unused_variables))]` on `connection` goes: the `Api` arm always uses it.

Check: `grep -n "unreachable!\|unused_variables" crates/mindmount-cli/src/main.rs` prints nothing.

- [ ] **Step 5: Diff the help text**

```bash
cargo run -q -p mindmount-cli -- --help > $PWD/target/cli-help-after.txt
diff target/cli-help-before.txt target/cli-help-after.txt
```

Expected: no output. If clap orders the nested subcommands differently, add
`#[command(display_order = ..)]` only to restore the old order, and diff again. Delete both files.

- [ ] **Step 6: Run.** `cargo test -p mindmount-cli`. Expected: all pass. Then
  `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo test --workspace`;
  `docker/dev/linux-check.sh` (the `Mount` arm and its parse tests are Linux-only).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-cli/src/commands/mod.rs crates/mindmount-cli/src/main.rs
git commit -m "$(cat <<'EOF'
refactor(cli): API commands are one nested enum, dispatched without unreachable!

ApiCommand flattens the admin, file, search and history commands into Command
at their old place, so --help is unchanged. run matches every variant once;
a new API command cannot compile into a runtime panic.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
EOF
)"
```

---

### Section M: mount types and errors (tasks M1–M12)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`. Mount paths are under
`crates/mindmount-mount/`. Line numbers are those of `0ccdf13` (theme 2 merged). Sections E, N
and P run before this section and move lines (N turns `Ino` into a newtype and adds `Fh`), and
earlier tasks of this section move lines again: locate every edit by its quoted text, not by the
number alone.

Commands used in this section:

- core integration tests (need Docker; containers start automatically):
  `cargo test -p mindmount-mount --test it -- <module>::` (several modules after one `--`)
- lib unit tests: `cargo test -p mindmount-mount --lib -- <module>::`
- Linux-only `src/adapter.rs` / `src/runner.rs` and the CLI's `mount` feature:
  `docker/dev/linux-check.sh` (clippy with `--features mindmount-cli/mount`, the adapter and runner
  unit tests, the CLI's `mount` tests, in a Linux container). Never build or mount natively on
  the Mac.
- Every task ends with `cargo fmt --all`, then `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, and
  `docker/dev/linux-check.sh` (every task here changes mount code). Never run two `cargo test`
  at once.

**Types from earlier sections.** The code below uses section N's `Ino(u64)` and `Fh(u64)`
(`src/attr.rs`) wherever an inode or a handle number appears; N9 derives
`Debug, Clone, Copy, PartialEq, Eq, Hash` on `Fh` (a `HashMap` key in M8). After N8 every mount
ETag is `mindmount_proto::ETag` (`EntryMeta.etag`, the write state's base,
`base_etag_for(ino, Option<&ETag>) -> Option<ETag>`, `load_into(.., etag: &ETag, ..)`,
`Client::append(.., if_match: &ETag, ..)`, `WriteCondition::IfMatch(ETag)`), and the files that
hold one already import it; the snippets below are written with `ETag`. `ETag` has no `Default`.
A "before" quote of `0ccdf13` that shows `.as_deref()`, `.map(str::to_owned)` or `String` on an
ETag reads `.as_ref()`, `.cloned()` or `ETag` in the tree N8 left.

**Notes: disposition of each ID**

- R-mount-rest-07: Task M1. `impl From<PathError> for Errno` lists every variant;
  `impl From<&io::Error> for Errno`; `impl From<Errno> for fuser::Errno` in `adapter.rs`.
  `names::join_errno` goes; its test moves to `errno.rs`.
- R-mount-rest-08: Task M2 (`Respond` with an associated `Value`). Ruling: no `macro_rules!` for
  the nine `err` bodies — after M1 each is one line (`self.error(errno.into())`), and a macro
  would hide the reply method each type calls. Cost if wrong: nine one-line bodies stay.
- R-mount-core-08 (with R-mount-rest-03): Task M3. Ruling: a separate `LoggedOp` enum, not four
  new `Op` variants: `Op` decides what a `412` means (`errno_for`), and `Buffer`, `Write`,
  `Release` and `Shutdown` never map a server answer. Adding them to `Op` would put four
  unreachable arms in `api_errno`. Cost if wrong: one wrapper variant (`LoggedOp::Request`).
- R-mount-core-05: Task M4 (all six sites). Narrowed: a cached copy that cannot be read still
  answers `EIO` (today's errno), now with a line that names the cause; it does not switch to the
  OS errno, since a broken cache file is the mount's own failure and `EIO` is the documented
  answer. `buffer_failure` keeps the OS errno, as today.
- R-mount-rest-05: Task M5. `ConfigError` is hand-written (`Display`, `Error`): the mount crate
  does not depend on `thiserror` (binding rule 8).
- "Introduced by PR #3" item 3 (`MountConfig::apply` range_chunk_bytes string error): Task M5
  (`ConfigError::RangeChunkTooLarge`).
- R-mount-rest-06: Task M5, narrowed. The policy is stated once, per key, on `MountSettings`, and
  the values accepted today stay accepted. Not done: `NonZeroU64` in `MountSettings` (serde's
  refusal text, `invalid value: integer 0, expected a nonzero u64`, would replace
  `attr_ttl_ms must be greater than 0` on the CLI's stderr: binding rule 1), and refusing
  `max_in_flight = 0` (a config file that works today would fail: a behaviour change). Ruling:
  `max_in_flight = 0` keeps counting as 1, now documented. Cost if wrong: one more
  behaviour-change item for a later pass.
- R-mount-rest-14: Task M6.
- R-mount-core-10: Task M7.
- R-mount-core-01: Task M8. Narrowed: `Handles` and `OpenDirs` are one generic
  `HandleTable<T>` (insert, get_cloned, visit, remove, contains). Ruling: `Inodes` and `Metadata`
  get one method each, `lock()`, not 10–12 forwarding methods. Many call sites read or change
  several things under one lock on purpose (`rmdir`, `rename`, `fetch_record`, `apply_to_meta`
  stamp the time under the lock), so forwarding methods would either split those sections, which
  changes what is atomic, or need one method per section. `lock()` is still the single place for
  the poison policy, the fields are no longer raw `Mutex`es, and the lock-order rule moves from a
  field comment to the `Metadata` type's doc. Cost if wrong: a later pass adds named methods
  behind the same wrappers, with no change at the call sites that keep `lock()`.
- Theme 2 deferral "`Handles` wrapper (R-mount-core-07 narrowed)": Task M8 —
  `MountCore::insert_handle` and `MountCore::handle` keep their names and delegate to
  `HandleTable`.
- R-mount-core-03 (with R-mount-rest-04): Tasks M9 (named constructors, private `ino`, `handles`,
  `on_server`, `base_etag`) and M10 (`SaveBase` in place of the `(base_etag, on_server)` pair).
  Already done by theme 2 (M7): the `WriteState::new(0, ..)` placeholder in `create` is gone.
- Theme 2 deferral "`WriteState` named constructors and private fields": Task M9.
- R-mount-core-02: Task M10. `BufferMode::Append { base_size, base_etag: String }`; both
  `APPEND_WITHOUT_BASE` checks and the constant go away.
- R-mount-core-04: Task M11 (`RenameSource` for rename; `Option<(InodeGuard, Origin)>` for
  unlink). Both `expect`s go.
- Theme 2 deferral "rename/unlink parallel `Option`s, the `.expect`": Task M11.
- R-mount-core-09: Task M11, narrowed to the `(overwrite, target_if_match)` tuple: `rename`
  builds the wire `MoveRequest` (named fields) and `move_on_server`/`Remote::move_path` take it.
  Dropped: `save_handle(fh, true/false)` and `after_upload(.., true/false)`. Spec theme 3 item 4
  limits this item to "positional `bool` arguments become enums where a matching enum exists";
  neither has one (`UploadOutcome` cannot be passed: its payload is moved out before the call).
  Both are private, with two callers each, next to doc comments that name the case.
- Theme 2 deferral "the `(overwrite, target_if_match)` tuple": Task M11.
- R-mount-rest-12: narrowed. `move_path(.., overwrite: bool, target_if_match, ..)`: Task M11
  (it takes a `&MoveRequest`). `process_owner() -> (u32, u32)` and
  `MountConfig::new(root, cache_dir, uid, gid)`: Task M12 (`EntryOwner { uid, gid }`; two
  `u32`s of the same meaning side by side are the real swap risk). Dropped, by the same spec
  limit as R-mount-core-09 (no matching enum): `Opened::new(fh, keep_cache)` (its production
  callers pass a variable named `keep_cache`; the only literal is one adapter test),
  `Attr::new(.., can_write, ..)` (the callers pass `meta.can_write` or sit in one-line functions
  whose docs say "writable" / "read-only"), core `rename(.., no_replace: bool)` (the adapter
  passes a variable named `no_replace`; fuser's `RenameFlags` is kernel-side and the core has no
  FUSE types).
- Theme 2 deferral "`Respond<T>` (R-mount-rest-08)": Task M2.

**Rulings**

- Ruling (M10): an `O_APPEND` write-only open of a file whose record has no ETag fails at open
  with `EIO` (logged `append <path> EIO record has no ETag`), where today the open succeeds and
  the first save fails with `EIO` (`append buffer has no base version`). A save of an append
  buffer answered without an ETag marks the state lost (later calls `ESTALE`, one `EIO` line),
  as an append buffer whose saved bytes cannot leave the buffer already is; today the next
  append's save fails with `EIO`. Both need a server that breaks the protocol: mindmount always
  sends an ETag for a file. This is what makes "an append buffer always has a base" a type rule.
  Cost if wrong: a protocol-violating server sees a different errno, earlier.
- Ruling (M4): new or longer lines in `/.mindmount/errors` and the mount log (a cached copy that
  cannot be read, a record without node/version/ETag, the shutdown cause, the cached-chunk
  cause) are observability, not behaviour: no errno, request or kernel answer changes. The
  errors file keeps its columns; only the free-text detail grows.
- Ruling: no change to `docs/specs/2026-10-24-mindmount-mount-design.md`, the README or
  `docker/mount-e2e/known-pjdfstest-failures.txt`. No task changes what the kernel sees on the
  mindmount server (the M10 cases need a server that breaks the protocol), and the documents do
  not quote the log details M4 extends. Each task restates this.
- Ruling: no new e2e test. No kernel path changes.

**Lock order and request counts (binding rules 3 and 4).** No task adds, removes or reorders a
lock, moves work into or out of a critical section, or holds a std mutex across an await. M8
replaces `x.lock().unwrap()` with `x.lock()` in place; M9–M11 work under the same InodeLock and
`WriteState` tokio mutex as today. No task adds or removes a request; M11 builds the move request
at the point where the tuple is built today, so `base_etag_for` runs at the same time. Each task
says how it keeps both.

**Ordering**

- M1 before M2 (M2's `err` bodies use M1's `From<Errno> for fuser::Errno`) and before M4 (M4's
  helpers use `Errno::from(&io::Error)`).
- M3 before M4 (M4 logs through `LoggedOp`).
- M4 before M9/M10 (M4 adds `etag_of` in `core/write/mod.rs`; M10 edits the lines next to it).
- M8 before M9 (both touch `core/mod.rs`; M8 is a mechanical sweep and is easier to review
  first). M9 before M10 before M11 (M10 edits the constructors M9 adds; M11 is independent of
  them but edits `namespace.rs` lines M8 changed).
- M12 last: it ends with `docker/mount-e2e/run.sh --bench` (binding rules 3 and 6).

**For other sections**

- Public mount API changes: `names::join_errno` is removed (M1); `MountConfig::apply` returns
  `Result<(), ConfigError>` and `ConfigError` is exported from the crate root (M5);
  `MountConfig::new(root, cache_dir, owner: EntryOwner)`, `MountConfig.owner` replaces
  `uid`/`gid`, `runner::process_owner() -> EntryOwner`, `EntryOwner` exported (M12).
- `crates/mindmount-cli/src/mount.rs` is edited in M5 (line 73, `config.apply(settings)?`) and
  M12 (lines 58–64 and the test at 115–116). Section T (CLI errors) must not also rewrite those
  lines; if T runs after M, it sees the new text.
- If section P adds a `PathError` variant, M1's `From<PathError> for Errno` must list it (the
  impl has no `_` arm on purpose); M1 then fails to compile until it does.
- Section O (observability): M4 adds `tracing::debug!` lines for content-cache insert failures
  in the mount; O need not repeat them.

---

### Task M1: errno conversions are `From` impls (R-mount-rest-07)

**Files:**
- Modify: `crates/mindmount-mount/src/errno.rs:1-2` (imports), after `:128` (new impls), tests
  `:130-279`
- Modify: `crates/mindmount-mount/src/names.rs:102-110` (remove `join_errno`), `:170-176` (remove
  its test)
- Modify: `crates/mindmount-mount/src/core/mod.rs:42`, `:233-235`
- Modify: `crates/mindmount-mount/src/core/dir.rs:9`, `:188`
- Modify: `crates/mindmount-mount/src/core/namespace.rs:8`, `:22`, `:165`
- Modify: `crates/mindmount-mount/src/core/write/open.rs:19`, `:35`
- Modify: `crates/mindmount-mount/src/core/write/mod.rs:67-75` (`buffer_failure`)
- Modify: `crates/mindmount-mount/src/adapter.rs:78-80` (`fuse_errno`) and its 9 calls `:163-248`

**Interfaces:**
- Produces: `impl From<PathError> for Errno`, `impl From<&std::io::Error> for Errno`
  (`src/errno.rs`); `impl From<Errno> for fuser::Errno` (`src/adapter.rs`, Linux only).
- Removes: `pub fn names::join_errno`, `fn adapter::fuse_errno`.

Lock order: untouched (pure conversions). Requests: none added or removed. Spec/README: no
change, no behaviour changes (same errno for every input).

- [ ] **Step 1: Name the tests that pin the behaviour.**
  - `names::tests::long_and_invalid_joins_map_to_errnos` (moves to `errno.rs` in Step 2).
  - `namespace::a_folder_cannot_move_into_its_own_subtree` (`EINVAL` path in `rename`),
    `namespace::renaming_onto_a_rejected_name_is_eperm`, the whole `write::` module (buffer
    failures map through `buffer_failure`).
  - `adapter::tests` (run by `linux-check.sh`).

  Run: `cargo test -p mindmount-mount --lib -- names:: errno::`, then
  `cargo test -p mindmount-mount --test it -- namespace:: write::`. Expected: all pass.

- [ ] **Step 2: Add the impls in `src/errno.rs`.** Imports, before:

```rust
use mindmount_client::ClientError;
use mindmount_proto::error::{ApiError, ErrorCode};
```

  after:

```rust
use std::io;

use mindmount_client::ClientError;
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::path::PathError;
```

  After `is_not_found` (before `#[cfg(test)]`):

```rust
/// A name that cannot become a path: too long is `ENAMETOOLONG`, any other invalid name
/// (`.`/`..`, NUL, empty, ...) is `EINVAL`. Every variant is listed, so a new one must be
/// placed here.
impl From<PathError> for Errno {
    fn from(error: PathError) -> Self {
        match error {
            PathError::TooLong | PathError::SegmentTooLong => Errno::ENAMETOOLONG,
            PathError::NotAbsolute
            | PathError::EmptySegment
            | PathError::DotSegment
            | PathError::Nul
            | PathError::TrailingSlash
            | PathError::BadEncoding
            | PathError::SlashInSegment => Errno::EINVAL,
        }
    }
}

/// A failure of this mount's own disk keeps the system's error number (`ENOSPC` stays
/// `ENOSPC`); an error without one is `EIO`.
impl From<&io::Error> for Errno {
    fn from(error: &io::Error) -> Self {
        error.raw_os_error().map_or(Errno::EIO, Errno)
    }
}
```

  In `mod tests`, add (moved from `names.rs`, plus the io case):

```rust
    #[test]
    fn long_and_invalid_joins_map_to_errnos() {
        use mindmount_proto::path::FsPath;
        let error = FsPath::root().join(&"x".repeat(256)).unwrap_err();
        assert_eq!(Errno::from(error), Errno::ENAMETOOLONG);
        let error = FsPath::root().join("..").unwrap_err();
        assert_eq!(Errno::from(error), Errno::EINVAL);
    }

    #[test]
    fn local_disk_errors_keep_their_number() {
        let full = io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(Errno::from(&full), Errno::ENOSPC);
        assert_eq!(Errno::from(&io::Error::other("no number")), Errno::EIO);
    }
```

- [ ] **Step 3: Remove `join_errno`.** Delete `src/names.rs:102-110` (the doc comment and
  `pub fn join_errno ..`) and the test `long_and_invalid_joins_map_to_errnos` (`:170-176`; it
  now lives in `errno.rs`, binding rule 7). If `FsPath` is then unused in the `names` tests,
  drop that import.

- [ ] **Step 4: Use `?` at the five join sites.** One pattern, before → after:

```rust
let path = parent_path.join(name).map_err(join_errno)?;
```

```rust
let path = parent_path.join(name)?;
```

  Sites: `src/core/mod.rs:234` (`self.path_of(parent)?.join(name).map_err(join_errno)` →
  `Ok(self.path_of(parent)?.join(name)?)`), `src/core/dir.rs:188`,
  `src/core/namespace.rs:22`, `:165`, `src/core/write/open.rs:35`. Remove the
  `use crate::names::join_errno;` lines (`core/mod.rs:42`, `namespace.rs:8`, `write/open.rs:19`)
  and `join_errno` from `use crate::names::{STATUS_DIR_NAME, join_errno};` (`dir.rs:9`).

  After: `grep -rn "join_errno" crates/` returns nothing.

- [ ] **Step 5: `buffer_failure` uses the impl.** `src/core/write/mod.rs:70`, before:

```rust
        let errno = error.raw_os_error().map_or(Errno::EIO, Errno);
```

  after:

```rust
        let errno = Errno::from(error);
```

- [ ] **Step 6: `fuser::Errno` from `Errno` in `src/adapter.rs`.** Replace `fn fuse_errno`
  (`:78-80`):

```rust
fn fuse_errno(errno: Errno) -> FuseErrno {
    FuseErrno::from_i32(errno.0)
}
```

  with:

```rust
impl From<Errno> for FuseErrno {
    fn from(errno: Errno) -> Self {
        FuseErrno::from_i32(errno.0)
    }
}
```

  and each of the 9 `err` bodies (`:163, :172, :188, :197, :206, :215, :230, :239, :248`),
  before → after:

```rust
        self.error(fuse_errno(errno));
```

```rust
        self.error(errno.into());
```

  After: `grep -n "fuse_errno" crates/mindmount-mount/src/adapter.rs` returns nothing.

- [ ] **Step 7: Run.** `cargo test -p mindmount-mount --lib -- names:: errno::`, then
  `cargo test -p mindmount-mount --test it -- namespace:: write:: dirs::`. Then the full checks
  (fmt, clippy, `cargo test --workspace`, `docker/dev/linux-check.sh`). Expected: all pass.

- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-mount/src/errno.rs crates/mindmount-mount/src/names.rs \
  crates/mindmount-mount/src/core/mod.rs crates/mindmount-mount/src/core/dir.rs \
  crates/mindmount-mount/src/core/namespace.rs crates/mindmount-mount/src/core/write/open.rs \
  crates/mindmount-mount/src/core/write/mod.rs crates/mindmount-mount/src/adapter.rs
git commit -m "refactor(mount): errno conversions are From impls

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M2: `Respond` names its value as an associated type (R-mount-rest-08)

**Files:**
- Modify: `crates/mindmount-mount/src/adapter.rs:49-61` (`respond`), `:137-151` (trait),
  `:153-246` (9 impls)

**Interfaces:**
- Produces (private): `trait Respond: Send + 'static { type Value: Send + 'static; fn ok(self, value: Self::Value); fn err(self, errno: Errno); fn send(self, result: Result<Self::Value, Errno>) }`;
  `fn respond<R: Respond, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F) where F: Future<Output = Result<R::Value, Errno>> + Send + 'static`.

Lock order: untouched. Requests: none. Spec/README: no change, no behaviour change (the same
reply method answers each callback).

- [ ] **Step 1: Name the tests that pin the behaviour.** Compile-time only: every callback's
  closure must still produce its reply's value type. `adapter::tests` and the CLI `mount` tests
  run in `docker/dev/linux-check.sh`; the e2e suite (M12) exercises every reply.

- [ ] **Step 2: Change the trait.** Before (`:137-151`):

```rust
/// A fuser reply and the core value it answers with.
trait Respond<T>: Send + 'static {
    fn ok(self, value: T);
    fn err(self, errno: Errno);

    fn send(self, result: Result<T, Errno>)
```

  after:

```rust
/// A fuser reply and the one core value it answers with.
trait Respond: Send + 'static {
    type Value: Send + 'static;

    fn ok(self, value: Self::Value);
    fn err(self, errno: Errno);

    fn send(self, result: Result<Self::Value, Errno>)
```

  (the `send` body is unchanged).

- [ ] **Step 3: Change each impl.** One pattern, before → after:

```rust
impl Respond<Entry> for ReplyAttr {
    fn ok(self, entry: Entry) {
```

```rust
impl Respond for ReplyAttr {
    type Value = Entry;

    fn ok(self, entry: Entry) {
```

  All nine: `ReplyEmpty` (`()`), `ReplyAttr` (`Entry`), `ReplyEntry` (`Lookup`), `ReplyData`
  (`Bytes`), `ReplyOpen` (`Opened`), `ReplyWrite` (`u32`), `ReplyCreate` (`(Entry, Opened)`),
  `ReplyDirectory` (`()`), `ReplyDirectoryPlus` (`()`). The `err` bodies stay
  `self.error(errno.into());` (M1).

- [ ] **Step 4: Change `respond`.** Before (`:52-57`):

```rust
    fn respond<R, T, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F)
    where
        R: Respond<T>,
        T: Send + 'static,
        F: Future<Output = Result<T, Errno>> + Send + 'static,
```

  after:

```rust
    fn respond<R, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F)
    where
        R: Respond,
        F: Future<Output = Result<R::Value, Errno>> + Send + 'static,
```

  The call sites (`self.respond(reply, ..)`, `reply.err(..)`, `reply.send(result)`) do not
  change.

- [ ] **Step 5: Run.** `docker/dev/linux-check.sh`, then fmt, clippy, `cargo test --workspace`.
  Expected: all pass.

- [ ] **Step 6: Commit.**

```bash
git add crates/mindmount-mount/src/adapter.rs
git commit -m "refactor(mount): Respond names its value as an associated type

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M3: error-log operation names are one enum (R-mount-core-08, R-mount-rest-03)

**Files:**
- Modify: `crates/mindmount-mount/src/errno.rs:42-83` (new `LoggedOp` after `impl Op`), label
  test `:246-265`
- Modify: `crates/mindmount-mount/src/status.rs:10`, `:38-49` (`record`), tests `:99-155`
- Modify: `crates/mindmount-mount/src/core/mod.rs:501-507` (`log_failure`)
- Modify: `crates/mindmount-mount/src/core/write/mod.rs:69-75` (`"buffer"`), `:92-97` (`"write"`)
- Modify: `crates/mindmount-mount/src/core/write/release.rs:102-104`, `:133-135` (`"release"`)
- Modify: `crates/mindmount-mount/src/core/shutdown.rs:78-84` (`"shutdown"`)

**Interfaces:**
- Produces: `pub enum LoggedOp { Request(Op), Buffer, Write, Release, Shutdown }` with
  `pub fn label(self) -> &'static str` and `impl From<Op> for LoggedOp` (`src/errno.rs`).
- Changes: `ErrorLog::record(&self, op: LoggedOp, path: &FsPath, errno: Errno, detail: &str)`.

Lock order: `record` takes its two std mutexes exactly as today. Requests: none. Spec/README: no
change; every label string stays the same (pinned by the extended test).

- [ ] **Step 1: Name the tests that pin the behaviour.**
  `errno::tests::labels_are_the_logged_operation_names` (11 request labels);
  `write::a_write_to_a_released_handle_is_discarded_and_logged_once` (`write`),
  `failures::shutdown_reports_what_it_could_not_save_and_keeps_the_buffer` (`shutdown /stuck.txt`),
  the `status::tests` module. Run: `cargo test -p mindmount-mount --lib -- errno:: status::`,
  `cargo test -p mindmount-mount --test it -- write:: failures::`. Expected: all pass.

- [ ] **Step 2: Add `LoggedOp`** in `src/errno.rs`, after `impl Op { .. }`:

```rust
/// What a line in the error log is about: a request (`Op`), or the mount's own work, which
/// never maps a server answer. The labels are the errors file's operation column, which
/// scripts read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoggedOp {
    Request(Op),
    /// A write buffer on this mount's own disk.
    Buffer,
    /// A write through a handle released lately.
    Write,
    /// The last close of a write handle.
    Release,
    /// The save pass when the mount stops.
    Shutdown,
}

impl LoggedOp {
    pub fn label(self) -> &'static str {
        match self {
            LoggedOp::Request(op) => op.label(),
            LoggedOp::Buffer => "buffer",
            LoggedOp::Write => "write",
            LoggedOp::Release => "release",
            LoggedOp::Shutdown => "shutdown",
        }
    }
}

impl From<Op> for LoggedOp {
    fn from(op: Op) -> Self {
        LoggedOp::Request(op)
    }
}
```

  Extend `labels_are_the_logged_operation_names` after its loop:

```rust
        let own_work = [
            (LoggedOp::Buffer, "buffer"),
            (LoggedOp::Write, "write"),
            (LoggedOp::Release, "release"),
            (LoggedOp::Shutdown, "shutdown"),
        ];
        for (op, label) in own_work {
            assert_eq!(op.label(), label, "{op:?}");
        }
        assert_eq!(LoggedOp::from(Op::Save).label(), "save");
```

- [ ] **Step 3: `ErrorLog::record` takes `LoggedOp`.** `src/status.rs:10`:
  `use crate::errno::Errno;` → `use crate::errno::{Errno, LoggedOp};`. `record`, before:

```rust
    pub fn record(&self, op: &str, path: &FsPath, errno: Errno, detail: &str) {
        if self.repeats_previous(format!("{op} {path} {} {detail}", errno.name())) {
```

  after:

```rust
    pub fn record(&self, op: LoggedOp, path: &FsPath, errno: Errno, detail: &str) {
        let op = op.label();
        if self.repeats_previous(format!("{op} {path} {} {detail}", errno.name())) {
```

  (the rest of the body is unchanged). The status tests pass ops, before → after:
  `log.record("save", ..)` → `log.record(Op::Save.into(), ..)`,
  `log.record("read", ..)` → `log.record(Op::Read.into(), ..)`; add
  `use crate::errno::Op;` to `mod tests`.

- [ ] **Step 4: The call sites.** One pattern each, before → after:
  - `src/core/mod.rs:504`: `self.inner.errors.record(op.label(), path, errno, detail);` →
    `self.inner.errors.record(op.into(), path, errno, detail);`
  - `src/core/write/mod.rs:73`: `.record("buffer", path, errno, &error.to_string());` →
    `.record(LoggedOp::Buffer, path, errno, &error.to_string());`
  - `src/core/write/mod.rs:96`: `.record("write", &path, Errno::EBADF, WRITE_AFTER_RELEASE);` →
    `.record(LoggedOp::Write, &path, Errno::EBADF, WRITE_AFTER_RELEASE);`
  - `src/core/write/release.rs:104` and `:135`: `"release"` → `LoggedOp::Release`
  - `src/core/shutdown.rs:82`: `"shutdown"` → `LoggedOp::Shutdown`

  Add `LoggedOp` to the `crate::errno` imports of `write/mod.rs`, `write/release.rs`
  (`use crate::errno::{Errno, LoggedOp};`) and `shutdown.rs`.

  After: `grep -rnE 'errors\s*\.record\("' crates/mindmount-mount/src` and
  `grep -rn '\.record("' crates/mindmount-mount/src` return nothing.

- [ ] **Step 5: Run.** `cargo test -p mindmount-mount --lib -- errno:: status::`, then
  `cargo test -p mindmount-mount --test it -- write:: failures:: append::`, then the full checks.
  Expected: all pass.

- [ ] **Step 6: Commit.**

```bash
git add crates/mindmount-mount/src/errno.rs crates/mindmount-mount/src/status.rs \
  crates/mindmount-mount/src/core/mod.rs crates/mindmount-mount/src/core/write/mod.rs \
  crates/mindmount-mount/src/core/write/release.rs crates/mindmount-mount/src/core/shutdown.rs
git commit -m "refactor(mount): error-log operation names are one enum

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M4: mount failures keep their cause in the log (R-mount-core-05)

**Files:**
- Modify: `crates/mindmount-mount/src/core/read.rs:80-101` (`read`, whole branch), `:263-284`
  (`open_ranged`), `:332-343` (`chunk_piece`), `:404-413` (`cache_chunk_in_background`),
  `:415-419` (`cached_chunk`), `:485-506` (`unreadable_cached_chunk`, `read_at`); new test module
- Modify: `crates/mindmount-mount/src/core/write/mod.rs` (new `etag_of` and constant), `:179`
  (`truncate_closed_file`)
- Modify: `crates/mindmount-mount/src/core/write/open.rs:202` (`new_write_state`)
- Modify: `crates/mindmount-mount/src/core/write/upload.rs:255-275` (`cache_saved`)
- Modify: `crates/mindmount-mount/src/core/prefetcher.rs:286-296` (`cache_inline_content`)
- Modify: `crates/mindmount-mount/src/core/shutdown.rs:12`, `:44-58`, `:78-84`
- Modify: `crates/mindmount-mount/tests/it/failures.rs:128-154` (two asserts)

**Interfaces:**
- Changes: `pub(crate) fn read_at(file: &std::fs::File, offset: u64, size: u32) -> io::Result<Bytes>`
  (was `Result<Bytes, Errno>`); `fn unreadable_cached_chunk(error: &io::Error) -> ChunkFailure`.
- Produces (private): `MountCore::cache_read_failure(&self, ino: Ino, error: &io::Error) -> Errno`
  (`read.rs`); `MountCore::etag_of(&self, path: &FsPath, meta: &EntryMeta) -> Result<ETag, Errno>`
  (`write/mod.rs`, `pub(super)` so `write/open.rs` uses it);
  `MountCore::record_unsaved(&self, ino: Ino, cause: &str, report: &mut ShutdownReport)`.
- Consumes: `LoggedOp` (M3), `Op`.

Lock order: unchanged. The new log calls run where the bare `EIO`s were returned, with no lock
held (`log_failure` takes the error log's own mutexes, as every other failure does). The
`tracing::debug!` lines run in the same blocking task or function, after the cache's own lock
is released. Requests: none added or removed. Spec/README: no change; errnos stay the same, only
log details grow (Ruling M4 in the Notes).

- [ ] **Step 1: Name the tests that pin the behaviour.**
  - Whole reads from the cache: `read_small::` (all). Ranged reads from cached chunks:
    `read_large::` (all). Open of a large file: `read_large::a_remote_save_between_chunks_fails_the_read_instead_of_mixing_versions`.
  - Loads into a write buffer: `write::a_read_write_open_saves_over_the_version_it_loaded`,
    `write::` (all), `append::reading_a_file_being_appended_to_loads_it_first`.
  - Cache inserts: `write::saving_a_large_file_does_not_copy_it_into_the_content_cache`,
    `prefetch::a_repeat_walk_reads_metadata_only_and_fetches_only_changed_files`.
  - Shutdown: `failures::shutdown_reports_what_it_could_not_save_and_keeps_the_buffer`,
    `failures::shutdown_gives_up_at_the_deadline_while_a_flush_hangs`.

  Run: `cargo test -p mindmount-mount --test it -- read_small:: read_large:: write:: append:: prefetch:: failures::`.
  Expected: all pass.

- [ ] **Step 2: Pin the new rules first** (they fail before Steps 3–8).
  Add to `src/core/read.rs` (end of file):

```rust
#[cfg(test)]
mod tests {
    use super::*;

    /// A file this mount cannot read back reports the system's own error, for the log.
    #[test]
    fn read_at_keeps_the_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let write_only = std::fs::File::create(dir.path().join("f")).unwrap();
        let error = read_at(&write_only, 0, 4).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }
}
```

  In `tests/it/failures.rs`, `shutdown_reports_what_it_could_not_save_and_keeps_the_buffer`,
  after `assert!(h.core.error_log_text().contains("shutdown /stuck.txt"));` add:

```rust
    assert!(
        h.core
            .error_log_text()
            .contains("not saved before shutdown: the save failed with EIO"),
        "{}",
        h.core.error_log_text()
    );
```

  and in `shutdown_gives_up_at_the_deadline_while_a_flush_hangs`, after
  `assert_eq!(report.failed.len(), 1);`:

```rust
    assert!(
        h.core
            .error_log_text()
            .contains("not saved before shutdown: the deadline passed"),
        "{}",
        h.core.error_log_text()
    );
```

- [ ] **Step 3: `read_at` returns the io error.** `src/core/read.rs:492-506`, before:

```rust
/// Up to `size` bytes at `offset`, fewer at the end of the file. An interrupted read is
/// retried; any other error is `EIO`.
pub(crate) fn read_at(file: &std::fs::File, offset: u64, size: u32) -> Result<Bytes, Errno> {
```

```rust
            Err(_) => return Err(Errno::EIO),
```

  after:

```rust
/// Up to `size` bytes at `offset`, fewer at the end of the file. An interrupted read is
/// retried; any other error is returned for the caller to log.
pub(crate) fn read_at(file: &std::fs::File, offset: u64, size: u32) -> io::Result<Bytes> {
```

```rust
            Err(error) => return Err(error),
```

  Add `use std::io;` to the imports. The cached-chunk helper (`:485-490`), before:

```rust
fn unreadable_cached_chunk(errno: Errno) -> ChunkFailure {
    ChunkFailure {
        errno,
        detail: "the cached chunk could not be read".to_owned(),
    }
}
```

  after:

```rust
fn unreadable_cached_chunk(error: io::Error) -> ChunkFailure {
    ChunkFailure {
        errno: Errno::EIO,
        detail: format!("the cached chunk could not be read: {error}"),
    }
}
```

  Its two callers (`:342`, `:418`, `.map_err(unreadable_cached_chunk)`) do not change.

- [ ] **Step 4: A whole cached copy that cannot be read is logged.** In `impl MountCore` of
  `read.rs`, next to `log_read_failure`:

```rust
    /// A cached whole copy this mount cannot read back (its own disk): `EIO`, logged with the
    /// cause.
    fn cache_read_failure(&self, ino: Ino, error: &io::Error) -> Errno {
        let path = self.path_for_log(ino);
        let detail = format!("the cached copy could not be read: {error}");
        self.log_failure(Op::Read, &path, Errno::EIO, &detail)
    }
```

  `read` (`:87-90`), before:

```rust
            Handle::Read {
                source: ReadSource::Whole(file),
                ..
            } => read_at(&file, offset, size),
```

  after:

```rust
            Handle::Read {
                ino,
                source: ReadSource::Whole(file),
            } => read_at(&file, offset, size).map_err(|error| self.cache_read_failure(ino, &error)),
```

- [ ] **Step 5: A record without node, version or ETag is logged.** Add near the top of
  `read.rs`:

```rust
const RECORD_WITHOUT_VERSION: &str = "the record names no node, version or ETag";
```

  `open_ranged` (`:263-268`), before:

```rust
        let (Some(node_id), Some(version), Some(etag)) =
            (meta.node_id, meta.version, meta.etag.clone())
        else {
            return Err(Errno::EIO);
        };
```

  after:

```rust
        let (Some(node_id), Some(version), Some(etag)) =
            (meta.node_id, meta.version, meta.etag.clone())
        else {
            return Err(self.log_failure(Op::Read, &meta.path, Errno::EIO, RECORD_WITHOUT_VERSION));
        };
```

  In `src/core/write/mod.rs`, next to the other constants:

```rust
const RECORD_WITHOUT_ETAG: &str = "record has no ETag";
```

  and in `impl MountCore`, after `base_etag_for`:

```rust
    /// The version a file's record names. A file record without one breaks the protocol: no
    /// version can be loaded or replaced, so it is `EIO`, logged.
    pub(super) fn etag_of(&self, path: &FsPath, meta: &EntryMeta) -> Result<ETag, Errno> {
        meta.etag
            .clone()
            .ok_or_else(|| self.log_failure(Op::Load, path, Errno::EIO, RECORD_WITHOUT_ETAG))
    }
```

  (add `use mindmount_proto::types::EntryMeta;`). The two sites, before → after
  (`write/mod.rs:179` in `truncate_closed_file`, `write/open.rs:202` in `new_write_state`):

```rust
        let etag = meta.etag.clone().ok_or(Errno::EIO)?;
```

```rust
        let etag = self.etag_of(&path, &meta)?;
```

- [ ] **Step 6: Background cache-insert failures leave a debug line.**
  `read.rs` `cache_chunk_in_background` (`:407-411`), before:

```rust
        tokio::task::spawn_blocking(move || {
            let _ = core.inner.content.insert(key, &bytes);
            core.inner.chunk_fetches.finish(&key, &fetch);
        });
```

  after:

```rust
        tokio::task::spawn_blocking(move || {
            if let Err(error) = core.inner.content.insert(key, &bytes) {
                // Only the next read of this chunk pays: it fetches the chunk again.
                tracing::debug!(%error, ?key, "caching a range chunk failed");
            }
            core.inner.chunk_fetches.finish(&key, &fetch);
        });
```

  `prefetcher.rs` `cache_inline_content` (`:295`), before:

```rust
        let _ = self.inner.content.insert(key, content.as_bytes());
```

  after:

```rust
        if let Err(error) = self.inner.content.insert(key, content.as_bytes()) {
            tracing::debug!(%error, ?key, "caching inline content failed");
        }
```

  `write/upload.rs` `cache_saved` (`:267-274`), before:

```rust
        if self
            .inner
            .content
            .insert_from(key, state.buffer().file(), len)
            .is_ok()
        {
            self.inner.files.set_cached(state.ino, key, etag.clone());
        }
```

  after:

```rust
        match self.inner.content.insert_from(key, state.buffer().file(), len) {
            Ok(_) => self.inner.files.set_cached(state.ino, key, etag.clone()),
            Err(error) => tracing::debug!(%error, ?key, "caching a saved file failed"),
        }
```

  (`insert_from` returns `io::Result<File>`; the file is not needed here, as before.)

- [ ] **Step 7: Shutdown names why a save failed.** `src/core/shutdown.rs`. Constants, before:

```rust
const NOT_SAVED_DETAIL: &str = "not saved before shutdown";
```

  after:

```rust
const NOT_SAVED_DETAIL: &str = "not saved before shutdown";
const DEADLINE_PASSED: &str = "the deadline passed";
const SAVE_PANICKED: &str = "the save panicked";
```

  The join loop (`:45-56`), before:

```rust
                Ok((task, Ok(Err(_)) | Err(_))) => {
                    self.record_unsaved(file_of_task[&task], &mut report);
                }
                Err(panicked) => {
                    self.record_unsaved(file_of_task[&panicked.id()], &mut report);
                }
```

  after:

```rust
                Ok((task, Ok(Err(errno)))) => {
                    let cause = format!("the save failed with {}", errno.name());
                    self.record_unsaved(file_of_task[&task], &cause, &mut report);
                }
                Ok((task, Err(_elapsed))) => {
                    self.record_unsaved(file_of_task[&task], DEADLINE_PASSED, &mut report);
                }
                Err(panicked) => {
                    self.record_unsaved(file_of_task[&panicked.id()], SAVE_PANICKED, &mut report);
                }
```

  `record_unsaved` (`:78-84`), before:

```rust
    fn record_unsaved(&self, ino: Ino, report: &mut ShutdownReport) {
        let path = self.path_for_log(ino);
        self.inner
            .errors
            .record(LoggedOp::Shutdown, &path, Errno::EIO, NOT_SAVED_DETAIL);
        report.failed.push(path);
    }
```

  after:

```rust
    fn record_unsaved(&self, ino: Ino, cause: &str, report: &mut ShutdownReport) {
        let path = self.path_for_log(ino);
        let detail = format!("{NOT_SAVED_DETAIL}: {cause}");
        self.inner
            .errors
            .record(LoggedOp::Shutdown, &path, Errno::EIO, &detail);
        report.failed.push(path);
    }
```

- [ ] **Step 8: Run.** `cargo test -p mindmount-mount --lib -- core::`, then
  `cargo test -p mindmount-mount --test it -- read_small:: read_large:: write:: append:: prefetch:: failures::`,
  then the full checks. Expected: all pass, including the three new assertions.

- [ ] **Step 9: Commit.**

```bash
git add crates/mindmount-mount/src/core/read.rs crates/mindmount-mount/src/core/write/mod.rs \
  crates/mindmount-mount/src/core/write/open.rs crates/mindmount-mount/src/core/write/upload.rs \
  crates/mindmount-mount/src/core/prefetcher.rs crates/mindmount-mount/src/core/shutdown.rs \
  crates/mindmount-mount/tests/it/failures.rs
git commit -m "refactor(mount): mount failures keep their cause in the log

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M5: `MountConfig::apply` returns a typed error (R-mount-rest-05, R-mount-rest-06 narrowed, PR #3 item 3)

**Files:**
- Modify: `crates/mindmount-mount/src/config.rs:1-7` (imports), `:95-144` (`apply`,
  `greater_than_zero`), `:146-160` (`MountSettings` field docs), tests `:170-221`
- Modify: `crates/mindmount-mount/src/lib.rs:27` (export)
- Modify: `crates/mindmount-cli/src/mount.rs:73`

**Interfaces:**
- Produces: `pub enum ConfigError { Zero(&'static str), RangeChunkTooLarge, RejectedNames(globset::Error) }`
  with `Display`, `std::error::Error`, `From<globset::Error>`; exported as
  `mindmount_mount::ConfigError`.
- Changes: `MountConfig::apply(&mut self, settings: MountSettings) -> Result<(), ConfigError>`.

Lock order and requests: not involved (config load). Spec/README: no change. The accepted values
and every message text stay the same (`Display` of `RejectedNames` is the glob error's own text,
as `e.to_string()` gave before), so the CLI prints the same `Error: ...` line.

- [ ] **Step 1: Name the tests that pin the behaviour.**
  `config::tests::range_chunk_bytes_must_fit_one_read`,
  `config::tests::settings_override_and_reject_zero_ttl` (both compare message text today),
  `config::tests::defaults_match_the_spec`; the CLI's
  `mount::tests::a_settings_file_tunes_the_config_and_rejects_unknown_keys` (linux-check).
  Run: `cargo test -p mindmount-mount --lib -- config::`. Expected: pass.

- [ ] **Step 2: Add `ConfigError`** in `src/config.rs` (imports: add `use std::fmt;`), after the
  constants:

```rust
/// Why a `--config` setting was refused. Each message names the TOML key.
#[derive(Debug)]
pub enum ConfigError {
    /// The setting must be greater than 0.
    Zero(&'static str),
    /// `range_chunk_bytes` is above `MAX_RANGE_CHUNK_BYTES`.
    RangeChunkTooLarge,
    /// A `rejected_names` pattern is not a valid glob.
    RejectedNames(globset::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Zero(setting) => write!(f, "{setting} must be greater than 0"),
            ConfigError::RangeChunkTooLarge => {
                write!(f, "range_chunk_bytes must be at most {MAX_RANGE_CHUNK_BYTES}")
            }
            ConfigError::RejectedNames(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for ConfigError {
    // `RejectedNames` shows the glob error as its own text, so the glob error is not listed
    // again as a cause (the CLI would print it twice).
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::RejectedNames(error) => std::error::Error::source(error),
            ConfigError::Zero(_) | ConfigError::RangeChunkTooLarge => None,
        }
    }
}

impl From<globset::Error> for ConfigError {
    fn from(error: globset::Error) -> Self {
        ConfigError::RejectedNames(error)
    }
}
```

- [ ] **Step 3: `apply` and `greater_than_zero` use it.** Before:

```rust
    /// Applies a TOML `--config` file. Zero TTLs are rejected: TTL 0 made `ls -l` on 20k
    /// entries take 100k requests in the spike.
    pub fn apply(&mut self, settings: MountSettings) -> Result<(), String> {
```

  after:

```rust
    /// Applies a TOML `--config` file. A value that would break the mount is refused, naming
    /// its key; the other values are taken as given (each field of `MountSettings` says what
    /// 0 means).
    pub fn apply(&mut self, settings: MountSettings) -> Result<(), ConfigError> {
```

  In the body, before → after:

```rust
            if bytes > MAX_RANGE_CHUNK_BYTES {
                return Err(format!(
                    "range_chunk_bytes must be at most {MAX_RANGE_CHUNK_BYTES}"
                ));
            }
```

```rust
            if bytes > MAX_RANGE_CHUNK_BYTES {
                return Err(ConfigError::RangeChunkTooLarge);
            }
```

```rust
            self.rejected_names = RejectedNames::new(&patterns).map_err(|e| e.to_string())?;
```

```rust
            self.rejected_names = RejectedNames::new(&patterns)?;
```

  `greater_than_zero`, before:

```rust
fn greater_than_zero(setting: &str, value: u64) -> Result<u64, String> {
    if value == 0 {
        return Err(format!("{setting} must be greater than 0"));
    }
    Ok(value)
}
```

  after:

```rust
fn greater_than_zero(setting: &'static str, value: u64) -> Result<u64, ConfigError> {
    if value == 0 {
        return Err(ConfigError::Zero(setting));
    }
    Ok(value)
}
```

- [ ] **Step 4: State the policy on the fields (R-mount-rest-06, narrowed).** `MountSettings`,
  before:

```rust
pub struct MountSettings {
    pub attr_ttl_ms: Option<u64>,
    pub negative_ttl_ms: Option<u64>,
    pub metadata_freshness_ms: Option<u64>,
    pub cache_capacity_bytes: Option<u64>,
    pub whole_file_max_bytes: Option<u64>,
    pub range_chunk_bytes: Option<u64>,
    pub read_ahead_chunks: Option<usize>,
    pub max_in_flight: Option<usize>,
    pub shutdown_flush_deadline_secs: Option<u64>,
    pub rejected_names: Option<Vec<String>>,
}
```

  after:

```rust
pub struct MountSettings {
    /// Above 0: TTL 0 made `ls -l` on 20k entries take 100k requests in the spike.
    pub attr_ttl_ms: Option<u64>,
    /// 0: "not found" is not cached by the kernel.
    pub negative_ttl_ms: Option<u64>,
    /// Above 0, for the same reason as `attr_ttl_ms`.
    pub metadata_freshness_ms: Option<u64>,
    /// 0: nothing is kept in the content cache.
    pub cache_capacity_bytes: Option<u64>,
    /// 0: every non-empty file is read by ranges.
    pub whole_file_max_bytes: Option<u64>,
    /// Above 0 and at most `MAX_RANGE_CHUNK_BYTES` (one ranged read is held in memory).
    pub range_chunk_bytes: Option<u64>,
    /// 0: no read-ahead.
    pub read_ahead_chunks: Option<usize>,
    /// 0 counts as 1: at least one request must be able to go out.
    pub max_in_flight: Option<usize>,
    /// 0: dirty buffers get no time to upload when the mount stops.
    pub shutdown_flush_deadline_secs: Option<u64>,
    pub rejected_names: Option<Vec<String>>,
}
```

- [ ] **Step 5: Tests compare the typed error and keep the message text.**
  `range_chunk_bytes_must_fit_one_read`, before:

```rust
        assert_eq!(
            c.apply(too_big),
            Err(format!(
                "range_chunk_bytes must be at most {MAX_RANGE_CHUNK_BYTES}"
            ))
        );
```

  after:

```rust
        let refused = c.apply(too_big).unwrap_err();
        assert!(matches!(refused, ConfigError::RangeChunkTooLarge));
        assert_eq!(
            refused.to_string(),
            format!("range_chunk_bytes must be at most {MAX_RANGE_CHUNK_BYTES}")
        );
```

  `settings_override_and_reject_zero_ttl`, before:

```rust
        assert_eq!(
            c.apply(MountSettings {
                attr_ttl_ms: Some(0),
                ..Default::default()
            }),
            Err("attr_ttl_ms must be greater than 0".into())
        );
```

  after:

```rust
        let refused = c
            .apply(MountSettings {
                attr_ttl_ms: Some(0),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(refused, ConfigError::Zero("attr_ttl_ms")));
        assert_eq!(refused.to_string(), "attr_ttl_ms must be greater than 0");
```

  New test, pinning the glob error kept as a value with its own text:

```rust
    #[test]
    fn a_bad_rejected_names_pattern_keeps_the_glob_error() {
        let glob_error = RejectedNames::new(&["a[".to_owned()]).unwrap_err();
        let refused = config()
            .apply(MountSettings {
                rejected_names: Some(vec!["a[".to_owned()]),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(refused, ConfigError::RejectedNames(_)));
        assert_eq!(refused.to_string(), glob_error.to_string());
    }
```

- [ ] **Step 6: Export and use it.** `src/lib.rs:27`:
  `pub use config::{MountConfig, MountSettings};` →
  `pub use config::{ConfigError, MountConfig, MountSettings};`.
  `crates/mindmount-cli/src/mount.rs:73`, before → after:

```rust
        config.apply(settings).map_err(anyhow::Error::msg)?;
```

```rust
        config.apply(settings)?;
```

- [ ] **Step 7: Run.** `cargo test -p mindmount-mount --lib -- config::`, then
  `docker/dev/linux-check.sh` (builds and tests the CLI's `mount` feature), then fmt, clippy,
  `cargo test --workspace`. Expected: all pass.

- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-mount/src/config.rs crates/mindmount-mount/src/lib.rs \
  crates/mindmount-cli/src/mount.rs
git commit -m "refactor(mount): MountConfig::apply returns a typed ConfigError

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M6: the token expiry is read through a typed claim (R-mount-rest-14)

**Files:**
- Modify: `crates/mindmount-mount/src/status.rs:1-10` (imports), `:84-93` (`token_expiry`)

**Interfaces:**
- Produces (private): `struct ExpiryClaim { exp: i64 }` (`#[derive(Deserialize)]`).

Lock order and requests: not involved. Spec/README: no change. Behaviour: the same `None` cases
(no `exp`, a non-integer `exp`, bad JSON); unknown claims are ignored as before.

- [ ] **Step 1: Name the tests that pin the behaviour.** `status::tests::reads_the_token_expiry`,
  `failures::the_status_file_shows_the_token_expiry`. Run:
  `cargo test -p mindmount-mount --lib -- status::`. Expected: pass.

- [ ] **Step 2: Change `token_expiry`.** Add `use serde::Deserialize;` to the imports and, above
  `token_expiry`:

```rust
/// The one JWT claim the status file shows.
#[derive(Deserialize)]
struct ExpiryClaim {
    exp: i64,
}
```

  Before:

```rust
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    DateTime::from_timestamp(claims.get("exp")?.as_i64()?, 0)
```

  after:

```rust
    let claim: ExpiryClaim = serde_json::from_slice(&bytes).ok()?;
    DateTime::from_timestamp(claim.exp, 0)
```

- [ ] **Step 3: Run.** `cargo test -p mindmount-mount --lib -- status::`, then
  `cargo test -p mindmount-mount --test it -- failures::`, then the full checks. Expected: all
  pass.

- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-mount/src/status.rs
git commit -m "refactor(mount): read the token expiry through a typed claim

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M7: the root-refresh flag is cleared by a guard (R-mount-core-10)

**Files:**
- Modify: `crates/mindmount-mount/src/core/lookup.rs:1` (imports), `:113-123`
  (`refresh_root_in_background`), new guard type, new test module

**Interfaces:**
- Produces (private): `struct RefreshingRoot(MountCore)` with
  `fn claim(core: &MountCore) -> Option<RefreshingRoot>` and `impl Drop` (clears
  `Inner::refreshing_root`).

Lock order: no lock involved (an atomic flag). Requests: the same single background `stat`.
Spec/README: no change. Behaviour: the same, except that a refresh task that panics or is dropped
no longer leaves the root unrefreshable (the bug the item names). Ordering: `swap` uses
`AcqRel` and the clear uses `Release` in place of `SeqCst` (the flag guards no other data; the
pair is still a correct "at most one" claim).

- [ ] **Step 1: Name the tests that pin the behaviour.**
  `failures::the_root_answers_at_once_while_the_server_is_known_to_be_down`,
  `failures::the_root_keeps_answering_at_once_long_after_the_failure`,
  `failures::the_root_and_the_status_file_stay_reachable_while_the_server_is_down`. Run:
  `cargo test -p mindmount-mount --test it -- failures::`. Expected: pass.

- [ ] **Step 2: Pin the new rule.** Add to the end of `src/core/lookup.rs`:

```rust
#[cfg(test)]
mod tests {
    use crate::test_support::offline_core;

    use super::*;

    /// A refresh that never ran (its task dropped or panicked) still frees the claim.
    #[tokio::test]
    async fn a_dropped_root_refresh_frees_its_claim() {
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        let claim = RefreshingRoot::claim(&core).expect("no refresh in flight");
        assert!(RefreshingRoot::claim(&core).is_none());
        drop(claim);
        assert!(RefreshingRoot::claim(&core).is_some());
    }
}
```

- [ ] **Step 3: Add the guard and use it.** After `impl MountCore { .. }` in `lookup.rs`:

```rust
/// The one background refresh of the root's record. Dropping it frees the claim, so a task
/// that panics or is dropped never stops later refreshes.
struct RefreshingRoot(MountCore);

impl RefreshingRoot {
    /// The claim, unless a refresh is already in flight.
    fn claim(core: &MountCore) -> Option<Self> {
        if core.inner.refreshing_root.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self(core.clone()))
    }
}

impl Drop for RefreshingRoot {
    fn drop(&mut self) {
        self.0.inner.refreshing_root.store(false, Ordering::Release);
    }
}
```

  `refresh_root_in_background`, before:

```rust
    fn refresh_root_in_background(&self, root: &FsPath) {
        if self.inner.refreshing_root.swap(true, Ordering::SeqCst) {
            return;
        }
        let (core, root) = (self.clone(), root.clone());
        tokio::spawn(async move {
            let _ = core.fetch_meta(&root).await;
            core.inner.refreshing_root.store(false, Ordering::SeqCst);
        });
    }
```

  after:

```rust
    fn refresh_root_in_background(&self, root: &FsPath) {
        let Some(refreshing) = RefreshingRoot::claim(self) else {
            return;
        };
        let root = root.clone();
        tokio::spawn(async move {
            // A failure is logged by `fetch_meta`; the next walk asks again.
            let _ = refreshing.0.fetch_meta(&root).await;
        });
    }
```

- [ ] **Step 4: Run.** `cargo test -p mindmount-mount --lib -- core::lookup::`, then
  `cargo test -p mindmount-mount --test it -- failures:: lookup::`, then the full checks.
  Expected: all pass.

- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-mount/src/core/lookup.rs
git commit -m "refactor(mount): clear the root-refresh flag with a guard

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M8: the shared tables own their mutexes (R-mount-core-01, theme 2 `Handles` deferral)

**Files:**
- Create: `crates/mindmount-mount/src/core/tables.rs`
- Modify: `crates/mindmount-mount/src/core/mod.rs:1-49` (module, imports), `:65-89` (`Inner`),
  `:134-155` (`MountCore::new`), `:249-264` (`new_fh`, `insert_handle`, `handle`), and every
  `inodes`/`meta` lock below
- Modify: `crates/mindmount-mount/src/core/prefetcher.rs:7`, `:15`, `:168-178` (`install`)
- Modify: `crates/mindmount-mount/src/core/dir.rs:62-99` (`opendir` tail, `readdir_each`,
  `releasedir`)
- Modify: `crates/mindmount-mount/src/core/read.rs:106` (`release`)
- Modify: `crates/mindmount-mount/src/core/write/release.rs:79`
- Sweep (`.lock().unwrap()` → `.lock()` on `inodes`/`meta`): `core/mod.rs` (13 sites, tests
  included), `core/dir.rs` (6), `core/namespace.rs` (9), `core/own_changes.rs` (5),
  `core/lookup.rs` (3), `core/read.rs` (2), `core/prefetcher.rs` (1 + `install`),
  `core/write/open.rs` (2), `core/write/release.rs` (1)

**Interfaces:**
- Produces (`src/core/tables.rs`, `pub(crate)`):
  - `struct Inodes` with `fn new(InodeTable) -> Self`, `fn lock(&self) -> MutexGuard<'_, InodeTable>`;
  - `struct Metadata` with `fn new(MetaCache) -> Self`, `fn lock(&self) -> MutexGuard<'_, MetaCache>`;
  - `struct HandleTable<T>` (`Default`) with `insert(&self, Fh, T)`, `remove(&self, Fh) -> Option<T>`,
    `contains(&self, Fh) -> bool`, `visit<R>(&self, Fh, impl FnOnce(&T) -> R) -> Option<R>`,
    and for `T: Clone` `get_cloned(&self, Fh) -> Option<T>`.
- Changes: `Inner.inodes: Inodes`, `Inner.meta: Metadata`, `Inner.handles: HandleTable<Handle>`,
  `Inner.dirs: HandleTable<Vec<DirItem>>`; `SubtreePrefetcher::install(&self, SubtreeSnapshot, meta: &Metadata)`.
- Unchanged names: `MountCore::new_fh`, `insert_handle`, `handle` (they delegate).

Lock order: unchanged. Each wrapper's `lock()` is the old `lock().unwrap()`; no critical section
grows, shrinks or merges, and every one is synchronous. `HandleTable::visit` runs `readdir_each`'s
`add` under the dirs lock exactly as today (it only copies into the kernel's reply). The prefetch
lock is still taken before the metadata lock in `install`, now stated on `Metadata`. Requests:
none. Spec/README: no change, no behaviour change.

- [ ] **Step 1: Name the tests that pin the behaviour.** The whole mount suite: every core path
  takes these locks. Run before: `cargo test -p mindmount-mount --lib`, then
  `cargo test -p mindmount-mount --test it`. Expected: all pass.

- [ ] **Step 2: Create `src/core/tables.rs`:**

```rust
//! The tables every part of `MountCore` locks. Each owns its mutex, so the poison policy
//! lives in one place per table: a panic while one was held left it half-changed, which is
//! a bug, so the next `lock` panics too. Every critical section is synchronous: no std
//! mutex is held across an await (Concurrency model).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::attr::Fh;
use crate::inodes::InodeTable;
use crate::meta::MetaCache;

/// The inode table. Reads under one `lock` see one consistent table, so a caller that needs
/// several facts at once takes them under one guard.
pub(crate) struct Inodes(Mutex<InodeTable>);

impl Inodes {
    pub fn new(table: InodeTable) -> Self {
        Self(Mutex::new(table))
    }

    pub fn lock(&self) -> MutexGuard<'_, InodeTable> {
        self.0.lock().unwrap()
    }
}

/// Metadata records and this mount's own-change log. Taken after the prefetcher's lock
/// (`SubtreePrefetcher::install`), never before it.
pub(crate) struct Metadata(Mutex<MetaCache>);

impl Metadata {
    pub fn new(cache: MetaCache) -> Self {
        Self(Mutex::new(cache))
    }

    pub fn lock(&self) -> MutexGuard<'_, MetaCache> {
        self.0.lock().unwrap()
    }
}

/// Open handles by number: file handles or directory listings. A value is cloned or visited
/// under the lock and used once the lock is gone.
pub(crate) struct HandleTable<T> {
    entries: Mutex<HashMap<Fh, T>>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> HandleTable<T> {
    fn lock(&self) -> MutexGuard<'_, HashMap<Fh, T>> {
        self.entries.lock().unwrap()
    }

    pub fn insert(&self, fh: Fh, value: T) {
        self.lock().insert(fh, value);
    }

    pub fn remove(&self, fh: Fh) -> Option<T> {
        self.lock().remove(&fh)
    }

    pub fn contains(&self, fh: Fh) -> bool {
        self.lock().contains_key(&fh)
    }

    /// Runs `visit` on the handle's value under the lock: it must not block or lock anything.
    pub fn visit<R>(&self, fh: Fh, visit: impl FnOnce(&T) -> R) -> Option<R> {
        self.lock().get(&fh).map(visit)
    }
}

impl<T: Clone> HandleTable<T> {
    pub fn get_cloned(&self, fh: Fh) -> Option<T> {
        self.lock().get(&fh).cloned()
    }
}
```

- [ ] **Step 3: `Inner` holds the wrappers.** `src/core/mod.rs`: add `mod tables;` (after
  `mod shutdown;`) and `use tables::{HandleTable, Inodes, Metadata};`. In `Inner`, before:

```rust
    pub inodes: Mutex<InodeTable>,
    /// Taken after the prefetcher's lock (`SubtreePrefetcher::install`), never before it.
    pub meta: Mutex<MetaCache>,
    pub errors: ErrorLog,
    pub next_fh: AtomicU64,
    pub handles: Mutex<HashMap<Fh, Handle>>,
```

```rust
    /// Open directories: the listing taken at `opendir`, paged by `readdir`.
    pub dirs: Mutex<HashMap<Fh, Vec<DirItem>>>,
```

  after:

```rust
    pub inodes: Inodes,
    pub meta: Metadata,
    pub errors: ErrorLog,
    pub next_fh: AtomicU64,
    pub handles: HandleTable<Handle>,
```

```rust
    /// Open directories: the listing taken at `opendir`, paged by `readdir`.
    pub dirs: HandleTable<Vec<DirItem>>,
```

  (`next_fh` stays: file and directory handles share one counter, as today.) In
  `MountCore::new`, before → after:

```rust
            inodes: Mutex::new(InodeTable::new(config.root.clone())),
            meta: Mutex::new(MetaCache::new(config.metadata_freshness)),
```

```rust
            inodes: Inodes::new(InodeTable::new(config.root.clone())),
            meta: Metadata::new(MetaCache::new(config.metadata_freshness)),
```

```rust
            handles: Mutex::new(HashMap::new()),
```

```rust
            handles: HandleTable::default(),
```

```rust
            dirs: Mutex::new(HashMap::new()),
```

```rust
            dirs: HandleTable::default(),
```

  `insert_handle` and `handle` (`:253-264`), before:

```rust
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(fh, handle);
        fh
```

```rust
        let handles = self.inner.handles.lock().unwrap();
        handles.get(&fh).cloned().ok_or(Errno::EBADF)
```

  after:

```rust
        let fh = self.new_fh();
        self.inner.handles.insert(fh, handle);
        fh
```

```rust
        self.inner.handles.get_cloned(fh).ok_or(Errno::EBADF)
```

  Remove `HashMap` and `Mutex` from the `std` imports of `core/mod.rs` if nothing else there
  uses them.

- [ ] **Step 4: Directory and release sites.** `src/core/dir.rs` `opendir` (`:63`):
  `self.inner.dirs.lock().unwrap().insert(fh, items);` → `self.inner.dirs.insert(fh, items);`.
  `readdir_each` (`:86-95`), before:

```rust
        let dirs = self.inner.dirs.lock().unwrap();
        let items = dirs.get(&fh).ok_or(Errno::EBADF)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for item in items.iter().skip(start) {
            if add(item) {
                break;
            }
        }
        Ok(())
```

  after:

```rust
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        self.inner
            .dirs
            .visit(fh, |items| {
                for item in items.iter().skip(start) {
                    if add(item) {
                        break;
                    }
                }
            })
            .ok_or(Errno::EBADF)
```

  `releasedir` (`:98`): `self.inner.dirs.lock().unwrap().remove(&fh);` →
  `self.inner.dirs.remove(fh);`.
  `src/core/read.rs:106`: `let handle = self.inner.handles.lock().unwrap().remove(&fh);` →
  `let handle = self.inner.handles.remove(fh);`.
  `src/core/write/release.rs:79`:
  `Err(_) if self.inner.handles.lock().unwrap().contains_key(&fh) => Ok(()),` →
  `Err(_) if self.inner.handles.contains(fh) => Ok(()),`.

- [ ] **Step 5: `install` takes `&Metadata`.** `src/core/prefetcher.rs`: replace
  `use crate::meta::MetaCache;` with `use super::tables::Metadata;` (and drop `Mutex` from
  `use std::sync::{Arc, Mutex};` if unused). Before:

```rust
    pub fn install(&self, snapshot: SubtreeSnapshot, meta: &Mutex<MetaCache>) {
        let mut state = self.lock();
        // Read under the prefetch lock: a change logged after this invalidates the read
        // once it is published (`apply_own_change`).
        let changes_since: Vec<FsPath> = meta
            .lock()
            .unwrap()
            .own_changes()
```

  after:

```rust
    pub fn install(&self, snapshot: SubtreeSnapshot, meta: &Metadata) {
        let mut state = self.lock();
        // Read under the prefetch lock: a change logged after this invalidates the read
        // once it is published (`apply_own_change`).
        let changes_since: Vec<FsPath> = meta
            .lock()
            .own_changes()
```

  The two callers (`:278`, `:314`, `install(snapshot, &self.inner.meta)`) do not change.

- [ ] **Step 6: Sweep the `inodes`/`meta` locks.** One pattern; single-line and multi-line forms:

```rust
self.inner.inodes.lock().unwrap().find(&path)
```

```rust
self.inner.inodes.lock().find(&path)
```

  Mechanically:

```bash
perl -0pi -e 's/\.(inodes|meta)(\s*)\.lock\(\)\s*\.unwrap\(\)/.$1$2.lock()/g' \
  crates/mindmount-mount/src/core/*.rs crates/mindmount-mount/src/core/write/*.rs
cargo fmt --all
```

  (`src/notify.rs` has its own `inodes: Mutex<Vec<Ino>>` and is not in the list; it stays.)
  After: `grep -rnPzo '\.(inodes|meta|handles|dirs)\s*\.lock\(\)\s*\.unwrap\(\)' crates/mindmount-mount/src/core`
  returns nothing, and the crate compiles (a leftover `.unwrap()` on a `MutexGuard` does not).

- [ ] **Step 7: Run.** `cargo test -p mindmount-mount --lib`, then
  `cargo test -p mindmount-mount --test it`, then the full checks (including
  `docker/dev/linux-check.sh`). Expected: all pass.

- [ ] **Step 8: Commit.**

```bash
git add crates/mindmount-mount/src/core/tables.rs crates/mindmount-mount/src/core/mod.rs \
  crates/mindmount-mount/src/core/prefetcher.rs crates/mindmount-mount/src/core/dir.rs \
  crates/mindmount-mount/src/core/read.rs crates/mindmount-mount/src/core/namespace.rs \
  crates/mindmount-mount/src/core/own_changes.rs crates/mindmount-mount/src/core/lookup.rs \
  crates/mindmount-mount/src/core/write/open.rs crates/mindmount-mount/src/core/write/release.rs
git commit -m "refactor(mount): the shared tables own their mutexes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M9: `WriteState` has named starting points and private fields (R-mount-core-03, part 1; theme 2 deferral)

**Files:**
- Modify: `crates/mindmount-mount/src/buffer.rs:241-310` (`WriteState` fields, `new`,
  `start_append`), tests `:709-858`
- Modify: `crates/mindmount-mount/src/core/write/open.rs:44-50`, `:86-105`, `:163-169`,
  `:189-211`
- Modify: `crates/mindmount-mount/src/core/write/mod.rs:148`, `:160`, `:177-182`, `:196`,
  `:208-209`, `:243`
- Modify: `crates/mindmount-mount/src/core/write/upload.rs:86`, `:92`, `:136`, `:158`,
  `:188-192`, `:241`, `:245`, `:250`, `:273`
- Modify: `crates/mindmount-mount/src/core/write/release.rs:91-94`
- Modify: `crates/mindmount-mount/src/core/mod.rs:446-447` (`install_write`)
- Modify: `crates/mindmount-mount/src/core/file_table.rs:223` (test fixture)

**Interfaces:**
- Produces (`impl WriteState`, `pub`, in the `pub(crate)` module `buffer`):
  - `fn plain_create(ino: Ino, buffer: WriteBuffer) -> Self` — dirty, not on the server;
  - `fn on_server(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self` — clean
    whole file (an exclusive create's answer, a loaded version, a closed file being cut);
  - `fn truncated(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self` — dirty
    empty whole file (`O_TRUNC`);
  - `fn appending(ino: Ino, buffer: WriteBuffer, base_size: u64, base_etag: Option<ETag>) -> Self`
    — clean append buffer (M10 makes `base_etag` a `String`);
  - `fn ino(&self) -> Ino`, `fn base_etag(&self) -> Option<&ETag>`,
    `fn save_condition(&self) -> WriteCondition`, `fn join_handle(&mut self)`,
    `fn leave_handle(&mut self) -> bool` (true when it was the last handle).
- Removes: `WriteState::new`, `WriteState::start_append`; the `pub` on `ino`, `on_server`,
  `base_etag`, `handles`.

Lock order: unchanged. Every changed line runs under the same InodeLock and `WriteState` tokio
mutex as before; the constructors run before the state is shared, as `new` did. Requests: none.
Spec/README: no change, no behaviour change (each constructor produces exactly the fields the
old `new` plus its patch-ups produced).

- [ ] **Step 1: Name the tests that pin the behaviour.**
  - `buffer::tests` (all `WriteState` unit tests), `file_table::tests`.
  - Create paths: `write::` tests of plain and exclusive create (the whole `write::` module),
    `namespace::renaming_a_new_file_still_open_uploads_it_then_moves_it`.
  - Truncate / append / load: `write::`, `append::` (all).
  - Handle counting: `namespace::an_unlinked_files_state_is_dropped_once_nothing_uses_it`,
    `write::a_write_to_a_released_handle_is_discarded_and_logged_once`.

  Run: `cargo test -p mindmount-mount --lib -- buffer:: core::file_table::`, then
  `cargo test -p mindmount-mount --test it -- write:: append:: namespace::`. Expected: pass.

- [ ] **Step 2: Fields private, named constructors.** `src/buffer.rs`, before:

```rust
pub struct WriteState {
    pub ino: Ino,
    buffer: WriteBuffer,
    mode: BufferMode,
    /// False for a plain create not uploaded yet (its upload uses `If-None-Match: *`).
    pub on_server: bool,
    /// The condition of the next save (spec "The base ETag").
    pub base_etag: Option<ETag>,
    pub handles: u32,
```

  after:

```rust
pub struct WriteState {
    ino: Ino,
    buffer: WriteBuffer,
    mode: BufferMode,
    /// False for a plain create not uploaded yet (its upload uses `If-None-Match: *`).
    on_server: bool,
    /// The condition of the next save (spec "The base ETag").
    base_etag: Option<ETag>,
    /// Open write handles sharing this state.
    handles: u32,
```

  Replace `pub fn new(..)` (`:263-280`) with:

```rust
    /// A clean whole-file state of a file on the server, with one handle.
    pub fn on_server(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self {
        Self::start(ino, buffer, BufferMode::Whole, true, base_etag)
    }

    /// A plain create: an empty file only this mount knows, dirty until its first upload
    /// (`If-None-Match: *`).
    pub fn plain_create(ino: Ino, buffer: WriteBuffer) -> Self {
        let mut state = Self::start(ino, buffer, BufferMode::Whole, false, None);
        state.mark_dirty();
        state
    }

    /// `O_TRUNC`: an empty whole file, dirty, replacing `base_etag` on save.
    pub fn truncated(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self {
        let mut state = Self::on_server(ino, buffer, base_etag);
        state.mark_dirty();
        state
    }

    /// `O_APPEND` without reading: the (empty) buffer collects bytes after `base_size`.
    pub fn appending(
        ino: Ino,
        buffer: WriteBuffer,
        base_size: u64,
        base_etag: Option<ETag>,
    ) -> Self {
        debug_assert!(buffer.is_empty());
        Self::start(ino, buffer, BufferMode::Append { base_size }, true, base_etag)
    }

    fn start(
        ino: Ino,
        buffer: WriteBuffer,
        mode: BufferMode,
        on_server: bool,
        base_etag: Option<ETag>,
    ) -> Self {
        let state = Self {
            ino,
            buffer,
            mode,
            on_server,
            base_etag,
            handles: 1,
            status: SaveStatus::Clean,
            written_since_upload: false,
            save_at_release: false,
            facts: Arc::default(),
        };
        state.publish_size();
        state
    }

    pub fn ino(&self) -> Ino {
        self.ino
    }

    /// The version the next save replaces, if one is known.
    pub fn base_etag(&self) -> Option<&ETag> {
        self.base_etag.as_ref()
    }

    /// The condition of a whole-file save: `If-None-Match: *` for a file not on the server
    /// yet, else `If-Match` on the base ETag (unconditional when none is known).
    pub fn save_condition(&self) -> WriteCondition {
        match (&self.base_etag, self.on_server) {
            (_, false) => WriteCondition::IfAbsent,
            (Some(base), true) => WriteCondition::IfMatch(base.clone()),
            (None, true) => WriteCondition::None,
        }
    }

    /// Another handle opened on this state.
    pub fn join_handle(&mut self) {
        self.handles += 1;
    }

    /// A handle on this state closed; true when it was the last one.
    pub fn leave_handle(&mut self) -> bool {
        self.handles = self.handles.saturating_sub(1);
        self.handles == 0
    }
```

  Delete `pub fn start_append(..)` (`:305-310`). Add `use mindmount_client::WriteCondition;` to
  `buffer.rs`. `mark_saved` keeps setting `self.on_server = true; self.base_etag = etag;` (the
  fields are private now, the method is the only writer).

- [ ] **Step 3: The call sites.** Before → after, by file:
  - `core/write/open.rs` `create` (`:44`, `:48-50`): `let ino = state.ino;` →
    `let ino = state.ino();`;
    `.set_served_etag(ino, state.base_etag.clone());` →
    `.set_served_etag(ino, state.base_etag().cloned());`
  - `create_exclusive` (`:90`): `Ok((WriteState::new(ino, buffer, base_etag), record))` →
    `Ok((WriteState::on_server(ino, buffer, base_etag), record))`
  - `create_local` (`:101-104`), before:

```rust
        let mut state = WriteState::new(ino, buffer, None);
        state.mark_dirty();
        state.on_server = false;
        state
```

    after:

```rust
        WriteState::plain_create(ino, buffer)
```

  - `join_write_state` (`:163`, `:169`): `state.ino` → `state.ino()`;
    `state.handles += 1;` → `state.join_handle();`
  - `new_write_state` (`:191-211`), before:

```rust
        if mode.truncate {
            let mut state = WriteState::new(ino, buffer, base_etag);
            state.mark_dirty();
            return Ok(self.install_write(inode, state));
        }
        if mode.append && !mode.read {
            let mut state = WriteState::new(ino, buffer, base_etag);
            state.start_append(file_size(&meta));
            return Ok(self.install_write(inode, state));
        }
```

    after:

```rust
        if mode.truncate {
            let state = WriteState::truncated(ino, buffer, base_etag);
            return Ok(self.install_write(inode, state));
        }
        if mode.append && !mode.read {
            let state = WriteState::appending(ino, buffer, file_size(&meta), base_etag);
            return Ok(self.install_write(inode, state));
        }
```

    and `WriteState::new(ino, buffer, base_etag)` / `WriteState::new(ino, buffer, Some(etag))`
    (`:206`, `:211`) → `WriteState::on_server(..)` with the same arguments. Since `buffer` is no
    longer reassigned before the truncate/append branches, keep `let mut buffer` (it is still
    filled by `load_into` below).
  - `core/write/mod.rs`: `state.ino` → `state.ino()` at `:148`, `:160`, `:196`, `:208`, `:243`;
    `truncate_closed_file` (`:182`): `WriteState::new(ino, buffer, base_etag)` →
    `WriteState::on_server(ino, buffer, base_etag)`; `switch_to_whole` (`:209`):
    `let Some(base) = state.base_etag.clone() else {` →
    `let Some(base) = state.base_etag().cloned() else {`
  - `core/write/upload.rs`: `state.ino` → `state.ino()` at `:86`, `:92`, `:241`, `:245`, `:250`,
    `:273`; `:136` `state.base_etag.as_ref()` → `state.base_etag()`; `:158`
    `state.base_etag.clone()` → `state.base_etag().cloned()`; `send_whole`
    (`:188-192`), before:

```rust
        let condition = match (&state.base_etag, state.on_server) {
            (_, false) => WriteCondition::IfAbsent,
            (Some(base), true) => WriteCondition::IfMatch(base.clone()),
            (None, true) => WriteCondition::None,
        };
```

    after:

```rust
        let condition = state.save_condition();
```

    (drop `WriteCondition` from the `mindmount_client` import if now unused).
  - `core/write/release.rs` `release_write` (`:91-94`), before:

```rust
        guard.handles = guard.handles.saturating_sub(1);
        if guard.handles > 0 {
            return;
        }
```

    after:

```rust
        if !guard.leave_handle() {
            return;
        }
```

  - `core/mod.rs` `install_write` (`:446-447`): `state.ino` → `state.ino()` (twice).
  - Tests: `buffer.rs` fixture (`:709-711`):
    `WriteState::new(16, WriteBuffer::new(dir.path()).unwrap(), None)` →
    `WriteState::on_server(Ino(16), WriteBuffer::new(dir.path()).unwrap(), None)`; add next to it

```rust
    const BASE_ETAG: &str = "\"n:1\"";

    fn appending(dir: &tempfile::TempDir, base_size: u64) -> WriteState {
        let buffer = WriteBuffer::new(dir.path()).unwrap();
        WriteState::appending(Ino(16), buffer, base_size, Some(ETag::from(BASE_ETAG)))
    }
```

    and in the three append tests replace `let mut state = state(&dir); state.start_append(N);`
    with `let mut state = appending(&dir, N);` (`:810-812`, `:825-827`, `:836-838`).
    `file_table.rs:223`: `WriteState::new(INO, ..)` → `WriteState::on_server(INO, ..)`.

  After: `grep -rnE "WriteState::new|start_append|\.handles \+=|state\.ino\b[^(]|\.on_server\b|\.base_etag\b[^(]" crates/mindmount-mount/src`
  returns only the private uses inside `src/buffer.rs`.

- [ ] **Step 4: Pin the handle count.** Add to `buffer.rs` tests:

```rust
    #[test]
    fn only_the_last_handle_to_leave_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state(&dir);
        state.join_handle();
        assert!(!state.leave_handle());
        assert!(state.leave_handle());
    }
```

- [ ] **Step 5: Run.** `cargo test -p mindmount-mount --lib -- buffer:: core::`, then
  `cargo test -p mindmount-mount --test it -- write:: append:: namespace:: failures::`, then the
  full checks. Expected: all pass.

- [ ] **Step 6: Commit.**

```bash
git add crates/mindmount-mount/src/buffer.rs crates/mindmount-mount/src/core/write/open.rs \
  crates/mindmount-mount/src/core/write/mod.rs crates/mindmount-mount/src/core/write/upload.rs \
  crates/mindmount-mount/src/core/write/release.rs crates/mindmount-mount/src/core/mod.rs \
  crates/mindmount-mount/src/core/file_table.rs
git commit -m "refactor(mount): WriteState has named starting points and private fields

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M10: the save base lives in the buffer mode (R-mount-core-02, R-mount-core-03 part 2)

**Files:**
- Modify: `crates/mindmount-mount/src/buffer.rs:174-180` (`BufferMode`), `WriteState` (fields,
  constructors from M9, `size`, `mode`, `replace_with_whole`, `rebase_append`, `mark_saved`,
  `base_etag`, `save_condition`, `write_at`, `truncate`), tests
- Modify: `crates/mindmount-mount/src/core/write/mod.rs:25` (`APPEND_WITHOUT_BASE`), `:89-108`
  (`write`), `:142-164` (`truncate_buffer`), `:200-224` (`switch_to_whole`)
- Modify: `crates/mindmount-mount/src/core/write/open.rs:196-200` (append branch of
  `new_write_state`)
- Modify: `crates/mindmount-mount/src/core/write/upload.rs:15`, `:106-147` (`upload_once`),
  `:149-177` (`send_append`), `:179-209` (`send_whole`), `:211-253` (`after_upload`)

**Interfaces:**
- Produces (`src/buffer.rs`):

```rust
pub enum BufferMode {
    Whole { base: SaveBase },
    Append { base_size: u64, base_etag: ETag },
}
pub enum SaveBase { NotOnServer, OnServer { etag: Option<ETag> } }
impl SaveBase { pub fn condition(&self) -> WriteCondition }
```

  (`#[derive(Debug, Clone, PartialEq, Eq)]` on both).
- Changes: `WriteState::mode(&self) -> &BufferMode`; `WriteState::appending(ino, buffer, base_size, base_etag: ETag)`;
  `WriteState::rebase_append(&mut self, base_size: u64, base_etag: ETag, sent_len: u64) -> io::Result<()>`;
  new `WriteState::is_appending(&self) -> bool`.
- Removes: `WriteState::save_condition` (M9), the private `on_server` and `base_etag` fields,
  `APPEND_WITHOUT_BASE`.
- Produces (private): `MountCore::rebase_after_append(&self, state, path, meta, sent_len)`
  (`upload.rs`).

Lock order: unchanged; every method runs under the state's tokio mutex, as before. Requests:
none added or removed (`switch_to_whole` loads the same ranges, uploads send the same bodies and
conditions). Spec/README: no change (Ruling M10 in the Notes: the two changed cases need a server
that sends a file record or save answer without an ETag).

- [ ] **Step 1: Name the tests that pin the behaviour.**
  - `append::` (all): append open, switch to whole, rebase after a save, replay of a lost
    append, a large append saved as a whole file.
  - `write::` (all): plain create `If-None-Match: *`, saves `If-Match` on the base,
    `write::a_read_write_open_saves_over_the_version_it_loaded`.
  - `namespace::renaming_a_new_file_still_open_uploads_it_then_moves_it` (a pending create's
    first upload).
  - `buffer::tests` (mode transitions).

  Run: `cargo test -p mindmount-mount --lib -- buffer::`, then
  `cargo test -p mindmount-mount --test it -- append:: write:: namespace::`. Expected: pass.

- [ ] **Step 2: The mode carries the base.** `src/buffer.rs`, replace `BufferMode` with:

```rust
/// What the buffer holds, and the version its next save replaces (spec "The base ETag").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferMode {
    /// The buffer holds the whole file.
    Whole { base: SaveBase },
    /// `O_APPEND` without reading: the buffer holds only bytes after the first `base_size`
    /// bytes of version `base_etag`. An append is conditional on that version, so it always
    /// has one.
    Append { base_size: u64, base_etag: ETag },
}

/// What a whole-file save is conditional on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveBase {
    /// A plain create not uploaded yet.
    NotOnServer,
    /// A file on the server, last seen at `etag` (unknown: `None`).
    OnServer { etag: Option<ETag> },
}

impl SaveBase {
    /// `If-None-Match: *` for a file not on the server yet, else `If-Match` on the base
    /// (unconditional when none is known).
    pub fn condition(&self) -> WriteCondition {
        match self {
            SaveBase::NotOnServer => WriteCondition::IfAbsent,
            SaveBase::OnServer { etag: Some(etag) } => WriteCondition::IfMatch(etag.clone()),
            SaveBase::OnServer { etag: None } => WriteCondition::None,
        }
    }
}
```

  In `WriteState`, delete the `on_server` and `base_etag` fields (and their doc lines). The
  constructors become:

```rust
    /// A clean whole-file state of a file on the server, with one handle.
    pub fn on_server(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self {
        let base = SaveBase::OnServer { etag: base_etag };
        Self::start(ino, buffer, BufferMode::Whole { base })
    }

    /// A plain create: an empty file only this mount knows, dirty until its first upload.
    pub fn plain_create(ino: Ino, buffer: WriteBuffer) -> Self {
        let base = SaveBase::NotOnServer;
        let mut state = Self::start(ino, buffer, BufferMode::Whole { base });
        state.mark_dirty();
        state
    }

    /// `O_TRUNC`: an empty whole file, dirty, replacing `base_etag` on save.
    pub fn truncated(ino: Ino, buffer: WriteBuffer, base_etag: Option<ETag>) -> Self {
        let mut state = Self::on_server(ino, buffer, base_etag);
        state.mark_dirty();
        state
    }

    /// `O_APPEND` without reading: the (empty) buffer collects bytes after the first
    /// `base_size` bytes of version `base_etag`.
    pub fn appending(ino: Ino, buffer: WriteBuffer, base_size: u64, base_etag: ETag) -> Self {
        debug_assert!(buffer.is_empty());
        let mode = BufferMode::Append {
            base_size,
            base_etag,
        };
        Self::start(ino, buffer, mode)
    }

    fn start(ino: Ino, buffer: WriteBuffer, mode: BufferMode) -> Self {
        let state = Self {
            ino,
            buffer,
            mode,
            handles: 1,
            status: SaveStatus::Clean,
            written_since_upload: false,
            save_at_release: false,
            facts: Arc::default(),
        };
        state.publish_size();
        state
    }
```

  Replace `base_etag` and delete `save_condition`:

```rust
    /// The version the next save replaces, if one is known.
    pub fn base_etag(&self) -> Option<&ETag> {
        match &self.mode {
            BufferMode::Whole {
                base: SaveBase::OnServer { etag },
            } => etag.as_ref(),
            BufferMode::Whole {
                base: SaveBase::NotOnServer,
            } => None,
            BufferMode::Append { base_etag, .. } => Some(base_etag),
        }
    }

    pub fn is_appending(&self) -> bool {
        matches!(self.mode, BufferMode::Append { .. })
    }
```

  `size`, `mode`, `write_at` (before → after):

```rust
            BufferMode::Whole => self.buffer.len(),
            BufferMode::Append { base_size } => base_size + self.buffer.len(),
```

```rust
            BufferMode::Whole { .. } => self.buffer.len(),
            BufferMode::Append { base_size, .. } => base_size + self.buffer.len(),
```

```rust
    pub fn mode(&self) -> BufferMode {
        self.mode
    }
```

```rust
    pub fn mode(&self) -> &BufferMode {
        &self.mode
    }
```

```rust
            BufferMode::Whole => offset,
            BufferMode::Append { base_size } => offset - base_size,
```

```rust
            BufferMode::Whole { .. } => offset,
            BufferMode::Append { base_size, .. } => offset - base_size,
```

  One helper for both ways an append buffer becomes whole:

```rust
    /// The buffer now holds the whole file: an append's base becomes the whole file's.
    fn become_whole(&mut self) {
        // `ETag` has no `Default` to `take`: move the mode out and rebuild it.
        let placeholder = BufferMode::Whole {
            base: SaveBase::NotOnServer,
        };
        self.mode = match std::mem::replace(&mut self.mode, placeholder) {
            BufferMode::Append { base_etag, .. } => BufferMode::Whole {
                base: SaveBase::OnServer {
                    etag: Some(base_etag),
                },
            },
            whole => whole,
        };
    }
```

  `replace_with_whole`, before → after:

```rust
        self.buffer = whole;
        self.mode = BufferMode::Whole;
        self.publish_size();
```

```rust
        self.buffer = whole;
        self.become_whole();
        self.publish_size();
```

  `truncate`, before → after:

```rust
        if let BufferMode::Append { .. } = self.mode {
            debug_assert_eq!(len, 0, "an append buffer loads the old content first");
            self.mode = BufferMode::Whole;
        }
```

```rust
        if self.is_appending() {
            debug_assert_eq!(len, 0, "an append buffer loads the old content first");
            self.become_whole();
        }
```

  `rebase_append`, before:

```rust
    /// The first `sent_len` appended bytes were saved, making the file `base_size` long:
    /// they leave the buffer, and any bytes appended since stay dirty.
    pub fn rebase_append(&mut self, base_size: u64, sent_len: u64) -> io::Result<()> {
        debug_assert!(matches!(self.mode, BufferMode::Append { .. }));
        self.mode = BufferMode::Append { base_size };
```

  after:

```rust
    /// The first `sent_len` appended bytes were saved as version `base_etag`, `base_size`
    /// long: they leave the buffer, and any bytes appended since stay dirty.
    pub fn rebase_append(
        &mut self,
        base_size: u64,
        base_etag: ETag,
        sent_len: u64,
    ) -> io::Result<()> {
        debug_assert!(self.is_appending());
        self.mode = BufferMode::Append {
            base_size,
            base_etag,
        };
```

  `mark_saved`, before:

```rust
    /// An upload saved the buffer as the server's version `etag`, the base of the next save.
    pub fn mark_saved(&mut self, etag: Option<ETag>) {
        self.mark_clean();
        self.on_server = true;
        self.base_etag = etag;
```

  after:

```rust
    /// An upload saved the buffer as the server's version `etag`. A whole-file buffer's next
    /// save replaces that version; an append buffer's base moves with `rebase_append`.
    pub fn mark_saved(&mut self, etag: Option<ETag>) {
        self.mark_clean();
        if let BufferMode::Whole { base } = &mut self.mode {
            *base = SaveBase::OnServer { etag };
        }
```

  (the two flag lines after it stay).

- [ ] **Step 3: The write path.** `src/core/write/mod.rs`: delete
  `const APPEND_WITHOUT_BASE: &str = "append buffer has no base version";`. `write` (`:101`)
  and `truncate_buffer` (`:150`), before → after:

```rust
        if matches!(state.mode(), BufferMode::Append { .. }) && !appending {
```

```rust
        if state.is_appending() && !appending {
```

```rust
        if matches!(state.mode(), BufferMode::Append { .. }) {
```

```rust
        if state.is_appending() {
```

  `switch_to_whole` (`:203-212`), before:

```rust
        let BufferMode::Append { base_size } = state.mode() else {
            return Ok(());
        };
        self.check_append_settled(state)?;
        let path = self.path_of(state.ino())?;
        let Some(base) = state.base_etag().cloned() else {
            return Err(self.log_failure(Op::Append, &path, Errno::EIO, APPEND_WITHOUT_BASE));
        };
        let mut whole = self.new_buffer(&path)?;
        if let Err(errno) = self.load_into(&path, &base, base_size, &mut whole).await {
```

  after:

```rust
        let BufferMode::Append {
            base_size,
            base_etag,
        } = state.mode().clone()
        else {
            return Ok(());
        };
        self.check_append_settled(state)?;
        let path = self.path_of(state.ino())?;
        let mut whole = self.new_buffer(&path)?;
        if let Err(errno) = self.load_into(&path, &base_etag, base_size, &mut whole).await {
```

  `src/core/write/open.rs` `new_write_state`, the append branch (after M9), before:

```rust
        if mode.append && !mode.read {
            let state = WriteState::appending(ino, buffer, file_size(&meta), base_etag);
            return Ok(self.install_write(inode, state));
        }
```

  after:

```rust
        if mode.append && !mode.read {
            // An append is conditional on its base, so a record without a version cannot be
            // appended to (Ruling M10).
            let Some(base_etag) = base_etag else {
                return Err(self.log_failure(Op::Append, &path, Errno::EIO, RECORD_WITHOUT_ETAG));
            };
            let state = WriteState::appending(ino, buffer, file_size(&meta), base_etag);
            return Ok(self.install_write(inode, state));
        }
```

  (make M4's `RECORD_WITHOUT_ETAG` in `write/mod.rs` `pub(super)` and import it here).

- [ ] **Step 4: The upload path.** `src/core/write/upload.rs`: remove
  `use super::APPEND_WITHOUT_BASE;` (no `SaveBase` import is needed: the `Whole` arm binds `base`).
  `upload_once` (`:116-122`), before:

```rust
        let attempt = match state.mode() {
            BufferMode::Append { base_size } => {
                self.send_append(state, path, base_size, retrying, key)
                    .await?
            }
            BufferMode::Whole => self.send_whole(state, path, key).await?,
        };
```

  after:

```rust
        let attempt = match state.mode().clone() {
            BufferMode::Append {
                base_size,
                base_etag,
            } => {
                self.send_append(state, path, base_size, &base_etag, retrying, key)
                    .await?
            }
            BufferMode::Whole { base } => {
                self.send_whole(state, path, base.condition(), key).await?
            }
        };
```

  `send_append`, before:

```rust
    async fn send_append(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        base_size: u64,
        retrying: Option<PendingUpload>,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let Some(base) = state.base_etag().cloned() else {
            return Err(self.log_failure(Op::Save, path, Errno::EIO, APPEND_WITHOUT_BASE));
        };
        let sent_len = ..
```

  after:

```rust
    async fn send_append(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        base_size: u64,
        base_etag: &ETag,
        retrying: Option<PendingUpload>,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let sent_len = ..
```

  and in its body `.append(path, bytes, base_size, &base, key)` →
  `.append(path, bytes, base_size, base_etag, key)`.
  `send_whole`, before:

```rust
    async fn send_whole(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let condition = state.save_condition();
```

  after:

```rust
    async fn send_whole(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        condition: WriteCondition,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
```

  (keep its doc comment; `WriteCondition` is imported again from `mindmount_client`).
  `after_upload` (`:223-237`), before:

```rust
        let changed_at = state.facts().unsaved_change_at();
        state.mark_saved(meta.etag.clone());
        let version = ContentKey::whole_of(&meta);
        match state.mode() {
            BufferMode::Append { .. } => {
                if let Err(error) = state.rebase_append(file_size(&meta), sent_len) {
                    // The saved bytes cannot leave the buffer, so a later append would send
                    // them twice: refuse further changes on these handles instead.
                    state.mark_lost();
                    self.buffer_failure(path, &error);
                }
            }
            BufferMode::Whole if buffer_is_this_version => self.cache_saved(state, &meta),
            BufferMode::Whole => {}
        }
```

  after:

```rust
        let changed_at = state.facts().unsaved_change_at();
        state.mark_saved(meta.etag.clone());
        let version = ContentKey::whole_of(&meta);
        if state.is_appending() {
            self.rebase_after_append(state, path, &meta, sent_len);
        } else if buffer_is_this_version {
            self.cache_saved(state, &meta);
        }
```

  and add after `after_upload`:

```rust
    /// The saved bytes leave an append buffer, whose base becomes the version just saved.
    /// When that cannot happen (the answer names no version, or the local disk failed), a
    /// later append could not be conditional or would send the bytes twice: these handles
    /// refuse further changes instead.
    fn rebase_after_append(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        meta: &EntryMeta,
        sent_len: u64,
    ) {
        let Some(etag) = meta.etag.clone() else {
            state.mark_lost();
            self.log_failure(Op::Append, path, Errno::EIO, SAVED_WITHOUT_ETAG);
            return;
        };
        if let Err(error) = state.rebase_append(file_size(meta), etag, sent_len) {
            state.mark_lost();
            self.buffer_failure(path, &error);
        }
    }
```

  with `const SAVED_WITHOUT_ETAG: &str = "the save's answer has no ETag";` at the top of
  `upload.rs`. (`buffer_failure` is private to `write/mod.rs`; it is already called from
  `upload.rs` today, so it is visible to the child module.)

  After: `grep -rn "APPEND_WITHOUT_BASE\|save_condition\|on_server =" crates/mindmount-mount/src`
  returns nothing.

- [ ] **Step 5: Tests.** `buffer.rs` tests, M9's `appending` fixture: `Some(ETag::from(BASE_ETAG))`
  → `ETag::from(BASE_ETAG)`. Before → after:

```rust
        state.mark_saved(Some("\"n:2\"".into()));
        state.rebase_append(14, 4).unwrap();
        assert_eq!(state.mode(), BufferMode::Append { base_size: 14 });
```

```rust
        state.mark_saved(Some("\"n:2\"".into()));
        state.rebase_append(14, "\"n:2\"".into(), 4).unwrap();
        assert_eq!(
            state.mode(),
            &BufferMode::Append {
                base_size: 14,
                base_etag: "\"n:2\"".into()
            }
        );
```

  and in `emptying_an_append_buffer_makes_it_an_empty_whole_file` and
  `replacing_with_a_whole_buffer_publishes_its_size`, `assert_eq!(state.mode(), BufferMode::Whole);` →

```rust
        let base = SaveBase::OnServer {
            etag: Some(ETag::from(BASE_ETAG)),
        };
        assert_eq!(state.mode(), &BufferMode::Whole { base });
```

  New test pinning the save conditions:

```rust
    #[test]
    fn a_plain_create_saves_if_absent_until_its_first_upload() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = WriteState::plain_create(Ino(16), WriteBuffer::new(dir.path()).unwrap());
        let BufferMode::Whole { base } = state.mode() else {
            panic!("a create holds the whole file");
        };
        assert_eq!(base.condition(), WriteCondition::IfAbsent);
        state.mark_saved(Some("\"n:2\"".into()));
        let BufferMode::Whole { base } = state.mode() else {
            panic!("a create holds the whole file");
        };
        assert_eq!(base.condition(), WriteCondition::IfMatch("\"n:2\"".into()));
        assert_eq!(
            SaveBase::OnServer { etag: None }.condition(),
            WriteCondition::None
        );
    }
```

- [ ] **Step 6: Run.** `cargo test -p mindmount-mount --lib -- buffer:: core::`, then
  `cargo test -p mindmount-mount --test it -- append:: write:: namespace:: failures::`, and
  `cargo test -p mindmount-mount --test write_memory`, then the full checks. Expected: all pass.

- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-mount/src/buffer.rs crates/mindmount-mount/src/core/write/mod.rs \
  crates/mindmount-mount/src/core/write/open.rs crates/mindmount-mount/src/core/write/upload.rs
git commit -m "refactor(mount): the save base lives in the buffer mode

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M11: rename and unlink resolve their source once (R-mount-core-04, R-mount-core-09 narrowed, R-mount-rest-12 `move_path`)

**Files:**
- Modify: `crates/mindmount-mount/src/core/rename_plan.rs:1-52` (new `RenameSource`), tests
- Modify: `crates/mindmount-mount/src/core/namespace.rs:97-147` (`unlink`), `:149-227`
  (`rename`), `:229-248` (`resolve_rename_source`), `:270-291` (`move_on_server`)
- Modify: `crates/mindmount-mount/src/remote.rs:461-481` (`move_path`)

**Interfaces:**
- Produces (`rename_plan.rs`, `pub(crate)`):

```rust
pub(crate) enum RenameSource { LocalFolder, PendingCreate(Ino), Server(Kind) }
impl RenameSource { pub fn kind(&self) -> Kind }
```

- Produces (private, `namespace.rs`): `fn move_request(&self, from: &FsPath, to: &FsPath, plan: ReplacePlan) -> MoveRequest`.
- Changes: `MountCore::resolve_rename_source(&self, from: &FsPath, known: Option<(Ino, Origin)>) -> Result<RenameSource, Errno>`;
  `MountCore::move_on_server(&self, request: &MoveRequest) -> Result<(), Errno>`;
  `Remote::move_path(&self, request: &MoveRequest, key: Uuid) -> RemoteResult<()>`.

Lock order: unchanged. `rename` takes the same InodeLocks in the same ascending order, before
the same awaits; `unlink` takes the file's InodeLock at the same point and keeps it to the end,
as today (the guard now lives in `known`). Std mutexes are taken only inside synchronous calls
(`binding`, `find`). Requests: the same requests in the same order: `move_request` (no I/O) runs
where the `(overwrite, target_if_match)` tuple is built today, before the pending create's
upload, so `base_etag_for` reads the same state. Spec/README: no change, no behaviour change.

- [ ] **Step 1: Name the tests that pin the behaviour.**
  - Rename: the whole `namespace::` module, in particular
    `namespace::renaming_a_new_file_still_open_uploads_it_then_moves_it` (pending create),
    `namespace::a_local_folder_renamed_to_a_free_name_stays_local` (local folder),
    `namespace::replacing_a_target_changed_elsewhere_is_rejected` (`target_if_match`),
    `namespace::a_move_to_a_name_that_appeared_since_the_mount_looked_is_estale` (`EEXIST` →
    `ESTALE` without overwrite), `namespace::an_editor_save_is_one_upload_and_one_move`
    (request count); `emptied_folders::` (a folder this mount emptied moves as local).
  - Unlink: `namespace::unlinking_an_open_file_never_recreates_it`,
    `namespace::an_unlink_during_a_new_files_first_upload_leaves_nothing_on_the_server`,
    `namespace::releasing_an_unlinked_pending_create_leaves_a_new_file_of_the_same_name_alone`,
    `namespace::unlinking_a_local_folder_is_eisdir`,
    `namespace::unlinking_a_file_changed_elsewhere_is_rejected`,
    `emptied_folders::unlinking_a_folder_this_mount_emptied_is_eisdir`.
  - `rename_plan::tests`.

  Run: `cargo test -p mindmount-mount --lib -- core::rename_plan::`, then
  `cargo test -p mindmount-mount --test it -- namespace:: emptied_folders:: write::`. Expected:
  pass.

- [ ] **Step 2: Add `RenameSource`** in `rename_plan.rs`, after `ReplacePlan`:

```rust
/// What `rename` moves, resolved once its locks are held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenameSource {
    /// A folder that exists only in this mount (made by `mkdir`, or emptied here): moved
    /// in the inode table, with no server move.
    LocalFolder,
    /// A file not uploaded yet: uploaded first, then moved on the server.
    PendingCreate(Ino),
    /// An entry the server has, of this kind.
    Server(Kind),
}

impl RenameSource {
    pub fn kind(&self) -> Kind {
        match self {
            RenameSource::LocalFolder => Kind::Dir,
            RenameSource::PendingCreate(_) => Kind::File,
            RenameSource::Server(kind) => *kind,
        }
    }
}
```

  and a test in its `mod tests`:

```rust
    #[test]
    fn a_rename_source_knows_its_kind() {
        assert_eq!(RenameSource::LocalFolder.kind(), Kind::Dir);
        assert_eq!(RenameSource::PendingCreate(TARGET_INO).kind(), Kind::File);
        assert_eq!(RenameSource::Server(Kind::Symlink).kind(), Kind::Symlink);
    }
```

- [ ] **Step 3: `Remote::move_path` takes the wire request.** `src/remote.rs:461-481`, before:

```rust
    pub async fn move_path(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
        target_if_match: Option<ETag>,
        key: Uuid,
    ) -> RemoteResult<()> {
        let request = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match,
        };
        self.call(
            RequestKind::Move,
            self.client.move_with(&request, Some(key)),
        )
```

  after:

```rust
    pub async fn move_path(&self, request: &MoveRequest, key: Uuid) -> RemoteResult<()> {
        self.call(
            RequestKind::Move,
            self.client.move_with(request, Some(key)),
        )
```

- [ ] **Step 4: `rename` resolves its source once.** `namespace.rs` imports: add
  `use mindmount_proto::api::MoveRequest;` and `RenameSource` to
  `use super::rename_plan::{RenameSource, RenameTarget, ReplacePlan, replace_plan};`.
  In `rename`, before (`:187-190`):

```rust
        let source_origin = match source_ino {
            Some(ino) => Some(self.binding(ino).origin_at(&from)?),
            None => None,
        };
```

  after:

```rust
        let known_source = source_ino
            .map(|ino| Ok((ino, self.binding(ino).origin_at(&from)?)))
            .transpose()?;
```

  and the tail (`:199-226`), before:

```rust
        let (source_origin, source_kind) = self.resolve_rename_source(&from, source_origin).await?;
        let (overwrite, target_if_match) = match replace_plan(source_kind, target)? {
            ReplacePlan::KeepTarget => (false, None),
            ReplacePlan::ReplaceFile { ino, etag } => {
                let base = match ino {
                    Some(ino) => self.base_etag_for(ino, etag.as_ref()),
                    None => etag,
                };
                (true, base)
            }
        };

        if source_origin == Some(Origin::PendingCreate) {
            let source = source_ino.expect("an origin comes from a known inode");
            self.upload_pending_create(guard_of(&inodes, source))
                .await?;
        }
        if source_origin != Some(Origin::LocalFolder) {
            self.move_on_server(&from, &to, overwrite, target_if_match)
                .await?;
        }
        let change = if source_origin == Some(Origin::LocalFolder) {
            OwnChange::MovedLocalFolder { to }
        } else {
            OwnChange::Moved { to }
        };
        self.apply_own_change(&from, change);
        Ok(())
```

  after:

```rust
        let source = self.resolve_rename_source(&from, known_source).await?;
        let request = self.move_request(&from, &to, replace_plan(source.kind(), target)?);
        let change = match source {
            RenameSource::LocalFolder => OwnChange::MovedLocalFolder { to },
            RenameSource::PendingCreate(ino) => {
                self.upload_pending_create(guard_of(&inodes, ino)).await?;
                self.move_on_server(&request).await?;
                OwnChange::Moved { to }
            }
            RenameSource::Server(_) => {
                self.move_on_server(&request).await?;
                OwnChange::Moved { to }
            }
        };
        self.apply_own_change(&from, change);
        Ok(())
```

  `resolve_rename_source`, before:

```rust
    async fn resolve_rename_source(
        &self,
        from: &FsPath,
        origin: Option<Origin>,
    ) -> Result<(Option<Origin>, Kind), Errno> {
        match origin {
            Some(Origin::LocalFolder) => Ok((origin, Kind::Dir)),
            Some(Origin::PendingCreate) => Ok((origin, Kind::File)),
            Some(Origin::Server) | None => match self.fetch_meta(from).await? {
                Some(source) => Ok((origin, Kind::of(&source))),
                None => {
                    self.keep_emptied_folder(from).ok_or(Errno::ENOENT)?;
                    Ok((Some(Origin::LocalFolder), Kind::Dir))
                }
            },
        }
    }
```

  after (doc comment unchanged):

```rust
    async fn resolve_rename_source(
        &self,
        from: &FsPath,
        known: Option<(Ino, Origin)>,
    ) -> Result<RenameSource, Errno> {
        match known {
            Some((_, Origin::LocalFolder)) => Ok(RenameSource::LocalFolder),
            Some((ino, Origin::PendingCreate)) => Ok(RenameSource::PendingCreate(ino)),
            Some((_, Origin::Server)) | None => match self.fetch_meta(from).await? {
                Some(source) => Ok(RenameSource::Server(Kind::of(&source))),
                None => {
                    self.keep_emptied_folder(from).ok_or(Errno::ENOENT)?;
                    Ok(RenameSource::LocalFolder)
                }
            },
        }
    }
```

  Add `move_request` and change `move_on_server` (`:270-291`), before:

```rust
    async fn move_on_server(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
        target_if_match: Option<ETag>,
    ) -> Result<(), Errno> {
        let result = self
            .inner
            .remote
            .move_path(from, to, overwrite, target_if_match, Uuid::new_v4())
            .await;
        let Err(error) = result else {
            return Ok(());
        };
        let errno = match errno_for(&error, Op::Move) {
            // The destination appeared after the mount looked (spec "Rename").
            Errno::EEXIST if !overwrite => Errno::ESTALE,
            errno => errno,
        };
        Err(self.log_failure(Op::Move, to, errno, &format!("from {from}: {error}")))
    }
```

  after:

```rust
    /// The server move for `plan`: replacing a file is conditional on that file's base ETag.
    fn move_request(&self, from: &FsPath, to: &FsPath, plan: ReplacePlan) -> MoveRequest {
        let (overwrite, target_if_match) = match plan {
            ReplacePlan::KeepTarget => (false, None),
            ReplacePlan::ReplaceFile { ino, etag } => match ino {
                Some(ino) => (true, self.base_etag_for(ino, etag.as_ref())),
                None => (true, etag),
            },
        };
        MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match,
        }
    }

    async fn move_on_server(&self, request: &MoveRequest) -> Result<(), Errno> {
        let result = self.inner.remote.move_path(request, Uuid::new_v4()).await;
        let Err(error) = result else {
            return Ok(());
        };
        let errno = match errno_for(&error, Op::Move) {
            // The destination appeared after the mount looked (spec "Rename").
            Errno::EEXIST if !request.overwrite => Errno::ESTALE,
            errno => errno,
        };
        let detail = format!("from {}: {error}", request.from);
        Err(self.log_failure(Op::Move, &request.to, errno, &detail))
    }
```

  (The pair inside `move_request` is the one place the wire's two fields are filled; no
  function takes or returns it.)

- [ ] **Step 5: `unlink` keeps the guard and the origin together.** Before (`:104-124`):

```rust
        let ino = self.inner.inodes.lock().find(&path);
        let inode = match ino {
            Some(ino) => Some(self.lock_inode(ino).await),
            None => None,
        };
        let origin = match ino {
            Some(ino) => Some(self.binding(ino).origin_at(&path)?),
            None => None,
        };
        match origin {
            Some(Origin::LocalFolder) => return Err(Errno::EISDIR),
            Some(Origin::PendingCreate) => {
                self.inner.inodes.lock().detach(&path);
                self.forget_orphaned_file(ino.expect("an origin comes from a known inode"));
                return Ok(());
            }
            Some(Origin::Server) | None => {}
        }
        if let Some(inode) = &inode {
            self.settle_pending_upload(inode).await?;
        }
```

  after:

```rust
        let ino = self.inner.inodes.lock().find(&path);
        // The file's InodeLock is held until the unlink is done (Concurrency model rule 1).
        let known = match ino {
            Some(ino) => {
                let inode = self.lock_inode(ino).await;
                let origin = self.binding(ino).origin_at(&path)?;
                Some((inode, origin))
            }
            None => None,
        };
        match &known {
            Some((_, Origin::LocalFolder)) => return Err(Errno::EISDIR),
            Some((inode, Origin::PendingCreate)) => {
                self.inner.inodes.lock().detach(&path);
                self.forget_orphaned_file(inode.ino());
                return Ok(());
            }
            Some((inode, Origin::Server)) => self.settle_pending_upload(inode).await?,
            None => {}
        }
```

  and the base (`:134-137`), before → after:

```rust
        let base = match ino {
            Some(ino) => self.base_etag_for(ino, meta.etag.as_ref()),
            None => meta.etag.clone(),
        };
```

```rust
        let base = match &known {
            Some((inode, _)) => self.base_etag_for(inode.ino(), meta.etag.as_ref()),
            None => meta.etag.clone(),
        };
```

  After: `grep -n "expect(\"an origin" crates/mindmount-mount/src/core/namespace.rs` returns
  nothing, and `grep -rn "move_path(" crates/mindmount-mount/src` shows only the new signature
  and its one caller.

- [ ] **Step 6: Run.** `cargo test -p mindmount-mount --lib -- core::rename_plan::`, then
  `cargo test -p mindmount-mount --test it -- namespace:: emptied_folders:: write:: prefetch::`,
  then the full checks. Expected: all pass.

- [ ] **Step 7: Commit.**

```bash
git add crates/mindmount-mount/src/core/rename_plan.rs crates/mindmount-mount/src/core/namespace.rs \
  crates/mindmount-mount/src/remote.rs
git commit -m "refactor(mount): rename and unlink resolve their source once

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task M12: the entry owner is one type; full e2e run (R-mount-rest-12 owner part)

**Files:**
- Modify: `crates/mindmount-mount/src/config.rs:33-93` (`MountConfig` fields, `new`), test
  fixture `:166-168`
- Modify: `crates/mindmount-mount/src/lib.rs:27` (export)
- Modify: `crates/mindmount-mount/src/core/mod.rs:207-214` (`MountCore::owner`)
- Modify: `crates/mindmount-mount/src/runner.rs:34-38` (`process_owner`)
- Modify: `crates/mindmount-mount/src/test_support.rs:22`
- Modify: `crates/mindmount-mount/tests/common/mod.rs:141`, `:329`
- Modify: `crates/mindmount-cli/src/mount.rs:4`, `:58-64`, tests `:115-116`

**Interfaces:**
- Produces: `pub struct EntryOwner { pub uid: u32, pub gid: u32 }`
  (`#[derive(Debug, Clone, Copy, PartialEq, Eq)]`, `src/config.rs`), exported as
  `mindmount_mount::EntryOwner`.
- Changes: `MountConfig::new(root: FsPath, cache_dir: PathBuf, owner: EntryOwner)`;
  `MountConfig.owner: EntryOwner` replaces `uid`/`gid`; `runner::process_owner() -> EntryOwner`.

Lock order and requests: not involved (config). Spec/README: no change, no behaviour change (the
same ids reach `Attr`). The CLI's flags and output do not change.

- [ ] **Step 1: Name the tests that pin the behaviour.**
  `mount::tests::flags_build_the_mount_config` (CLI, linux-check),
  `lookup::unwritable_entries_show_read_only_modes`, `config::tests::defaults_match_the_spec`.
  Run: `cargo test -p mindmount-mount --test it -- lookup::`. Expected: pass.

- [ ] **Step 2: Add `EntryOwner` and use it in `MountConfig`.** `src/config.rs`, before
  `MountConfig`:

```rust
/// The user and group shown as every entry's owner (the workload's user).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryOwner {
    pub uid: u32,
    pub gid: u32,
}
```

  In `MountConfig`, before → after:

```rust
    /// Owner shown for every entry (the workload's user).
    pub uid: u32,
    pub gid: u32,
```

```rust
    pub owner: EntryOwner,
```

```rust
    pub fn new(root: FsPath, cache_dir: PathBuf, uid: u32, gid: u32) -> Self {
        Self {
            root,
            read_only: false,
            uid,
            gid,
```

```rust
    pub fn new(root: FsPath, cache_dir: PathBuf, owner: EntryOwner) -> Self {
        Self {
            root,
            read_only: false,
            owner,
```

  `src/lib.rs:27`: `pub use config::{ConfigError, MountConfig, MountSettings};` →
  `pub use config::{ConfigError, EntryOwner, MountConfig, MountSettings};`.

- [ ] **Step 3: The users.** `src/core/mod.rs` `owner()`, before → after:

```rust
        Owner {
            uid: c.uid,
            gid: c.gid,
            read_only: c.read_only,
        }
```

```rust
        Owner {
            uid: c.owner.uid,
            gid: c.owner.gid,
            read_only: c.read_only,
        }
```

  `src/runner.rs` (`:34-38`), before:

```rust
/// The calling process's user and group (the default owner shown for entries).
pub fn process_owner() -> (u32, u32) {
    // SAFETY: getuid/getgid cannot fail and have no preconditions.
    unsafe { (libc::getuid(), libc::getgid()) }
}
```

  after:

```rust
/// The calling process's user and group (the default owner shown for entries).
pub fn process_owner() -> EntryOwner {
    // SAFETY: getuid/getgid cannot fail and have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    EntryOwner { uid, gid }
}
```

  (import `crate::config::EntryOwner` in `runner.rs`). Test fixtures, one pattern
  (`config.rs:167`, `src/test_support.rs:22`, `tests/common/mod.rs:141`, `:329`), before → after:

```rust
MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000)
```

```rust
MountConfig::new(FsPath::root(), cache.path().join("mount"), TEST_OWNER)
```

  with, in each of the three files, `const TEST_OWNER: EntryOwner = EntryOwner { uid: 1000, gid: 1000 };`
  (`tests/common/mod.rs` imports `mindmount_mount::EntryOwner`; `config.rs` tests use
  `PathBuf::from("/tmp/x")` as today).
  `crates/mindmount-cli/src/mount.rs`: import `use mindmount_mount::{EntryOwner, MountConfig, MountSettings};`;
  `mount_config` (`:58-64`), before:

```rust
    let (process_uid, process_gid) = mindmount_mount::runner::process_owner();
    let mut config = MountConfig::new(
        args.root.clone(),
        args.cache_dir.clone(),
        args.uid.unwrap_or(process_uid),
        args.gid.unwrap_or(process_gid),
    );
```

  after:

```rust
    let process = mindmount_mount::runner::process_owner();
    let owner = EntryOwner {
        uid: args.uid.unwrap_or(process.uid),
        gid: args.gid.unwrap_or(process.gid),
    };
    let mut config = MountConfig::new(args.root.clone(), args.cache_dir.clone(), owner);
```

  and its test (`:115-116`), before → after:

```rust
        assert_eq!(config.uid, 1000);
        assert_eq!(config.gid, 2000);
```

```rust
        assert_eq!(
            config.owner,
            EntryOwner {
                uid: 1000,
                gid: 2000
            }
        );
```

  After: `grep -rnE "config\.(uid|gid)\b|process_uid|process_gid|, 1000, 1000\)" crates/`
  returns nothing.

- [ ] **Step 4: Run.** `cargo test -p mindmount-mount --lib`, then
  `cargo test -p mindmount-mount --test it`, then the full checks including
  `docker/dev/linux-check.sh`. Expected: all pass.

- [ ] **Step 5: Full mount e2e with the benchmark (end of section M, binding rules 3 and 6).**
  `docker/mount-e2e/run.sh --bench` (about 15 minutes; run it in the background and wait for
  its completion notice). Expected: pytest, fsx and toxiproxy pass; pjdfstest failures match
  `docker/mount-e2e/known-pjdfstest-failures.txt` exactly (no new failure, no newly passing
  line); every bench request-count assert passes. If the baseline differs, stop and report:
  this section changes no kernel-visible behaviour, so any difference is a bug in a task above.

- [ ] **Step 6: Commit.**

```bash
git add crates/mindmount-mount/src/config.rs crates/mindmount-mount/src/lib.rs \
  crates/mindmount-mount/src/core/mod.rs crates/mindmount-mount/src/runner.rs \
  crates/mindmount-mount/src/test_support.rs crates/mindmount-mount/tests/common/mod.rs \
  crates/mindmount-cli/src/mount.rs
git commit -m "refactor(mount): the entry owner is one type

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```
### Section T: string-typed values and errors (server, CLI, client) (tasks T1–T15)

**Notes**

Dispositions (every ID given to this section):
- R-client-cli-01: T1. Ruling (controller): done. `as_str`/`Display`/`FromStr` for the five wire enums come from one `wire_names!` table in proto; `ErrorCode::as_str` from section E is replaced by the macro (same strings). The CLI's `truncated_notice` is already the one place that words the truncation note (theme 2 put it behind `Text::notices()`); it stays and uses `Display`, so `wire_name` is deleted.
- R-client-cli-03: dropped. Ruling (controller): it changes the client's public API without fixing a rule violation; the one real gap it names (`changes` cannot page) is a feature, not a refactor. Not touched here.
- R-client-cli-04: T11 (fallible `Client::new`/`with_config`, `ClientError::Build`).
- R-client-cli-05 and "Introduced by PR #3" item 4: T13 (`token.rs`, `migrate.rs`, `lifecycle.rs`, `keys.rs` `write_key`).
- R-client-cli-08: T12 (`ClientError::Decode` names what failed to decode).
- R-client-cli-13: T15. Narrowed: `put` takes a `PathBuf`, `token mint --paths` takes `FsPath`s. The `Ln`/`Unlink` split is not done, because `ln -d` is a flag today and a second clap subcommand would change the CLI's commands (binding rule 1). Instead one function parses `(delete, paths)` into a `LinkAction`, so the rule is stated once and `try_from` plus the double check go away.
- R-client-cli-16: T2. R-client-cli-17: T2 (narrowed: rule written down, applied to `ReadBatchRequest.max_bytes` only). R-client-cli-18: T2.
- R-client-cli-19: T14 (`SettingKey`; the review tags it theme 2, theme 2 did not do it: `settings.rs` still spells the keys three times).
- R-server-api-03: T7. R-server-api-05: T3 (issuer key sources and `blobs.endpoint`). R-server-api-08: dropped, see Ruling 1. R-server-api-09: T4.
- R-server-api-12: T9. R-server-api-13: T8 (with R-server-store-17).
- R-server-store-06: T5. R-server-store-08: T10. R-server-store-12 and theme 2's minor (`RequestContext::with_audit_fields` panics on a non-object value): T6; the typed audit fields cannot be a non-object. R-server-store-16: T10. R-server-store-17: T8.

Ordering:
- T1 first (it changes `from_stored` that T5's `acl.rs` block uses, and the CLI call sites T14 does not touch).
- T5 after N (ids) and P (`FsPath` in rows). T6 after N (`Operation` keeps `ctx: RequestContext`; `with_audit_fields` stays a method of `RequestContext`).
- T8 before T9 (both edit `ContentSource::from_node` and `from_snapshot` in `api/files.rs`).
- T7 after N (`tenant: TenantId` in `ingest`) and E (`AppError::from(BlobError)` keeps the storage source, so the storage error that `ingest` now passes through unchanged still has its cause).
- T11 before T12 (both edit the `errno_for` match in `crates/mindmount-mount/src/errno.rs`; T11 adds `Build(_)`, T12 changes `Decode(_)` to `Decode { .. }`). Section M must not rewrite that arm in between; if M already did, apply the same one-token changes to M's text.
- T3 and T4 both extend the config test `todays_config_keys_still_load` (T3 creates it).
- T11, T13 and T15 change CLI code: each runs `docker/dev/linux-check.sh`. T11 also changes `mount.rs` (Linux only).
- Line numbers in this section are those of `0ccdf13`. E, N, P and M edit most files T touches first, so find every site by its quoted text or function name; where a "before" quote predates an earlier task, apply the change to that task's text. M1 does not touch the `errno_for` arm, so T11's and T12's one-token changes apply as written.

Rulings:
- Ruling 1: R-server-api-08 (`NonZero*` limits) is dropped. Why: `Limits` groups are `#[serde(flatten)]`. serde buffers flattened values as `Content`, and figment attaches the key path (`limits.max_file_bytes`) only when it deserializes a map value itself (`figment-0.10.19/src/value/de.rs:207,223`). A `NonZeroU64` field would fail outside figment and the error would not name the key; the test `limits_that_must_be_positive_are_validated` (which asserts the key is in the message) would have to go, and the user-facing message gets worse. It would also add `.get()` at about 120 use sites (36 are `snapshot_keep_last` in tests). The review itself allows "if the churn is too high, keep the current approach". Cost if wrong: the eight `positive_limits()` stay; the literal-list test already guards a limit left out.
- Ruling 2: "mode = jwt with no issuers" stays a check in `JwtAuthenticator::from_config`, not in `Config::validate`. Why: `config::tests::loads_file_with_defaults`, the testkit and `mindmount migrate` all load a default (`jwt`) config with no issuers and must keep working; only `serve` needs an issuer. The "issuer has no key source" and "hs256 needs `allow_hs256`" checks move to config load (they belong to one issuer's own block). `from_config` calls `AuthConfig::validate` first so a config built in code is checked too. Cost if wrong: one more message moves.
- Ruling 3: an issuer that names `public_key_file` or `jwks_url` and also `hs256_secret_env` keeps today's behaviour (the HS256 name is ignored: it was "used only when `allow_hs256`" and only reached when no asymmetric source was set). `IssuerKeys` therefore has three variants and the parse picks the first of file, JWKS, HS256.
- Ruling 4: `ClientError::Decode` becomes `Decode { what: &'static str, source }` where `what` is `std::any::type_name::<T>()`. Both `json()` and `parse_ndjson` pass it. Message: `cannot decode the response as {what}: {source}`. A non-JSON proxy page on `stat` then prints that instead of "malformed NDJSON line" (the text was wrong, the code and status are unchanged).
- Ruling 5 (path fields in T5): the `FromRow` structs below type stored-path columns as `FsPath`. P1 made `FsPath` a sqlx `Type`/`Decode` and deleted `stored_path`, so a row holds a parsed path and no site re-parses it. The cursors and keys P1 left as `String` (`ScopeRow`'s virtual path and bounds, `KeyHolder.path`, `GrepRow.path`) stay `String`.
- Ruling 6: `sql_count(usize) -> i64` saturates (to `i64::MAX`). For a `LIMIT`, bound or page-size comparison that is the right answer (no limit), and the value can never be reached by a `Vec` length.

Binding rule 1 reminders for this section: the only CLI behaviour change is T15's refusal of a malformed `token mint --paths` value at parse time (the token minted before was one the server read as a path it could not match). Config keys and `MINDMOUNT_*` names do not change: T3 and T4 pin them with a test that uses today's key names. T3 makes `blobs.endpoint` and `jwks_url` fail at load when they are not URLs, and `auth.issuers` with no key source fail at load instead of at `serve`.

---

### Task T1: one name API on the wire enums (R-client-cli-01)

**Files:**
- Create: `crates/mindmount-proto/src/names.rs`
- Modify: `crates/mindmount-proto/src/lib.rs`, `src/types.rs` (`NodeKind` `:22-30`, `ChangeOp` `:55-71`, tests `:163-201`), `src/api.rs` (`PrincipalType` `:48-63`, `TruncatedReason` `:306`), `src/error.rs` (`ErrorCode`, E1's `as_str` and `Display`)
- Modify (consumers): `crates/mindmount-server/src/store/acl.rs` (`:60`, `:188`, `:231`), `crates/mindmount-cli/src/output.rs` (`:99-104`, `:130-144`, test `:350`), `crates/mindmount-cli/src/commands/files.rs` (`:218`, `:233`, `:298`), `commands/acl_entry.rs` (`:53`), `commands/history.rs` (`:71`, `:92`)
- Temporary, never committed: `crates/mindmount-server/tests/openapi_dump.rs` (as in theme 2 Task 1 (C1) Step 1)

**Interfaces:**
- Consumes: `ErrorCode::as_str(self) -> &'static str` (E; replaced here by the macro, same strings).
- Produces, for each of `NodeKind`, `ChangeOp`, `PrincipalType`, `ErrorCode`, `TruncatedReason`: `pub fn as_str(self) -> &'static str`, `impl Display` (uses `Formatter::pad`, so `{:<8}` works), `impl FromStr { type Err = UnknownName }`. `pub struct UnknownName { pub kind: &'static str, pub value: String }` (`thiserror`, `Display`: `unknown {kind} {value:?}`) exported as `mindmount_proto::names::UnknownName`. Removed: `PrincipalType::from_stored`, the CLI's `wire_name`.

Behaviour pinned by existing tests (they pass unchanged in meaning): `types::tests::node_kind_wire_strings_are_stable`, `types::tests::change_op_wire_strings_are_stable`, `output::tests::a_truncation_notice_names_the_reason_as_the_wire_does`, `error::tests::serializes_wire_format`, server `acl::` and `history::` (through HTTP), CLI `files::` / `history::` text tests.

- [ ] **Step 1: Dump the OpenAPI document before the change**

Create the temporary `openapi_dump.rs` exactly as theme 2 Task 1 (C1) Step 1 shows, then run
`OPENAPI_OUT=$PWD/target/openapi-before.json cargo test -p mindmount-server --test openapi_dump`.

- [ ] **Step 2: Write the failing tests** (`crates/mindmount-proto/src/names.rs`, bottom)

Each enum's name table is checked against serde, so a variant added to serde but not to the table (or the reverse) fails here:

```rust
#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use crate::api::{PrincipalType, TruncatedReason};
    use crate::error::ErrorCode;
    use crate::types::{ChangeOp, NodeKind};

    fn agrees_with_serde<T>(variants: &[T])
    where
        T: Copy + PartialEq + std::fmt::Debug + std::fmt::Display + std::str::FromStr
            + Serialize + DeserializeOwned,
        T::Err: std::fmt::Debug,
    {
        for &variant in variants {
            let name = serde_json::to_value(variant).unwrap();
            let name = name.as_str().expect("a wire enum serializes to a string");
            assert_eq!(variant.to_string(), name);
            assert_eq!(name.parse::<T>().unwrap(), variant);
        }
    }

    #[test]
    fn every_wire_enum_names_its_variants_as_serde_does() {
        agrees_with_serde(&[NodeKind::File, NodeKind::Link, NodeKind::Dir]);
        agrees_with_serde(&[PrincipalType::User, PrincipalType::Group, PrincipalType::Tenant]);
        agrees_with_serde(&[
            TruncatedReason::Time,
            TruncatedReason::Bytes,
            TruncatedReason::Scopes,
            TruncatedReason::Limit,
        ]);
        agrees_with_serde(&[
            ErrorCode::InvalidPath,
            ErrorCode::InvalidRequest,
            ErrorCode::Unauthenticated,
            ErrorCode::Forbidden,
            ErrorCode::NotFound,
            ErrorCode::AlreadyExists,
            ErrorCode::NotADirectory,
            ErrorCode::IsADirectory,
            ErrorCode::LinkLoop,
            ErrorCode::ExternalKeyConflict,
            ErrorCode::VersionConflict,
            ErrorCode::TooLarge,
            ErrorCode::Unavailable,
            ErrorCode::Internal,
        ]);
        agrees_with_serde(&[
            ChangeOp::Create, ChangeOp::Write, ChangeOp::Edit, ChangeOp::Move,
            ChangeOp::Delete, ChangeOp::Link, ChangeOp::Unlink, ChangeOp::Acl,
            ChangeOp::Policy, ChangeOp::Restore, ChangeOp::Metadata,
        ]);
    }

    #[test]
    fn an_unknown_name_says_which_kind_and_what_was_given() {
        let error = "robot".parse::<PrincipalType>().unwrap_err();
        assert_eq!(error.to_string(), "unknown principal type \"robot\"");
    }

    #[test]
    fn display_honours_width_so_columns_can_align() {
        assert_eq!(format!("{:<6}|", NodeKind::Dir), "dir   |");
    }
}
```

Run: `cargo test -p mindmount-proto --lib -- names::` Expected: compile error (no `FromStr`, no `names` module).

- [ ] **Step 3: Add the table macro** (`crates/mindmount-proto/src/names.rs`, top; `lib.rs` gets `pub mod names;` between N1's `pub mod ids;` and `pub mod path;`, so the error is `mindmount_proto::names::UnknownName`; the macro is reached by path, `crate::names::wire_names!`, so no `#[macro_use]`)

```rust
//! One name API for the wire enums: `as_str`, `Display` and `FromStr` come from one table, so
//! a variant's name is spelled once. serde and `sqlx` still derive their own spelling from
//! `rename_all`; the test below keeps the two in step.

/// A string that names no variant of a wire enum.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind} {value:?}")]
pub struct UnknownName {
    pub kind: &'static str,
    pub value: String,
}

/// `wire_names!(Type, "kind", { Variant => "name", .. })`. The `match` in `as_str` has no
/// wildcard, so a new variant does not compile until it is named.
macro_rules! wire_names {
    ($type:ident, $kind:literal, { $($variant:ident => $name:literal),+ $(,)? }) => {
        impl $type {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),+
                }
            }
        }

        impl ::std::fmt::Display for $type {
            fn fmt(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                formatter.pad(self.as_str())
            }
        }

        impl ::std::str::FromStr for $type {
            type Err = $crate::names::UnknownName;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                match raw {
                    $($name => Ok(Self::$variant),)+
                    _ => Err($crate::names::UnknownName {
                        kind: $kind,
                        value: raw.to_owned(),
                    }),
                }
            }
        }
    };
}
pub(crate) use wire_names;
```

- [ ] **Step 4: Replace each hand-written `as_str`**

`types.rs`, delete both `impl NodeKind { fn as_str }` and `impl ChangeOp { fn as_str }` blocks and add after each enum:

```rust
crate::names::wire_names!(NodeKind, "node kind", { File => "file", Link => "link", Dir => "dir" });

crate::names::wire_names!(ChangeOp, "change op", {
    Create => "create", Write => "write", Edit => "edit", Move => "move", Delete => "delete",
    Link => "link", Unlink => "unlink", Acl => "acl", Policy => "policy",
    Restore => "restore", Metadata => "metadata",
});
```

`api.rs`: delete `impl PrincipalType { as_str, from_stored }`; add `crate::names::wire_names!(PrincipalType, "principal type", { User => "user", Group => "group", Tenant => "tenant" });` and after `TruncatedReason`: `crate::names::wire_names!(TruncatedReason, "truncation reason", { Time => "time", Bytes => "bytes", Scopes => "scopes", Limit => "limit" });`.

`error.rs`: delete E1's `impl ErrorCode { pub fn as_str .. }` and E1's `impl std::fmt::Display for ErrorCode` (the macro generates both; E1's test `the_name_of_a_code_is_its_wire_string` still compiles and passes) and add `crate::names::wire_names!(ErrorCode, "error code", { InvalidPath => "invalid_path", InvalidRequest => "invalid_request", Unauthenticated => "unauthenticated", Forbidden => "forbidden", NotFound => "not_found", AlreadyExists => "already_exists", NotADirectory => "not_a_directory", IsADirectory => "is_a_directory", LinkLoop => "link_loop", ExternalKeyConflict => "external_key_conflict", VersionConflict => "version_conflict", TooLarge => "too_large", Unavailable => "unavailable", Internal => "internal" });` (copy the strings from `serde_json::to_value` of each variant if E's table differs; the Step 2 test is the check).

In `types.rs` tests, the `assert_eq!(kind.as_str(), wire)` lines stay (`as_str` still exists).

- [ ] **Step 5: Move the consumers**

Server `store/acl.rs:231` (the `from_stored` call; T5 rewrites this block again, keep this form there):

```rust
// before
principal_type: PrincipalType::from_stored(&principal_type)
    .ok_or_else(|| AppError::internal("invalid stored principal type"))?,
// after
principal_type: principal_type
    .parse::<PrincipalType>()
    .map_err(|error| AppError::internal_from("loading an ACL entry", error))?,
```

CLI `output.rs`: delete `wire_name`; the three uses become Display:

```rust
// before
(false, Some(api)) => writeln!(out, "{}: {}", wire_name(&api.code), api.message),
pub fn truncated_notice(reason: TruncatedReason) -> String {
    format!("results truncated: {}", wire_name(&reason))
}
// after
(false, Some(api)) => writeln!(out, "{}: {}", api.code, api.message),
pub fn truncated_notice(reason: TruncatedReason) -> String {
    format!("results truncated: {reason}")
}
```
(`use serde::Serialize` stays: `json_line` uses it.) Drop `.as_str()` where the value is only formatted: `files.rs:218` `entry.kind.as_str()` to `entry.kind`; `:233` `self.kind.as_str()` to `self.kind`; `:298` same; `acl_entry.rs:53` `entry.principal_type.as_str(),` to `entry.principal_type,`; `history.rs:71` `change.op.as_str()` to `change.op`; `:92` `version.op.as_str(),` to `version.op,`. Server `acl.rs:60` (`entry.principal_type.as_str()` inside `format!`) to `entry.principal_type`. Keep `.as_str()` where a `&str` is bound to SQL (`acl.rs:188`).

- [ ] **Step 6: Run**

`cargo test -p mindmount-proto --lib`, `cargo test -p mindmount-cli`, `cargo test -p mindmount-server --lib`, `cargo test -p mindmount-server --test it -- acl:: history::`. Expected: pass.
Then `OPENAPI_OUT=$PWD/target/openapi-after.json cargo test -p mindmount-server --test openapi_dump` and `diff target/openapi-before.json target/openapi-after.json` must print nothing. Delete the three temporary files (`git status --short` must not list `openapi_dump.rs`).
Greps that must return nothing: `grep -rn "from_stored" crates --include=*.rs | grep -i principal`; `grep -rn "fn wire_name" crates`.
`cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test --workspace`; `docker/dev/linux-check.sh`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-proto/src/names.rs crates/mindmount-proto/src/lib.rs crates/mindmount-proto/src/types.rs crates/mindmount-proto/src/api.rs crates/mindmount-proto/src/error.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-cli/src/output.rs crates/mindmount-cli/src/commands/files.rs crates/mindmount-cli/src/commands/acl_entry.rs crates/mindmount-cli/src/commands/history.rs
git commit -m "refactor(proto): one as_str/Display/FromStr table for the wire enums

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T2: small gaps on the shared types (R-client-cli-16, -17, -18)

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`AmbiguousReadBatchTarget` `:209-220`, `ReadBatchRequest.max_bytes` `:187-190`, module doc at top, derives), `src/path.rs` (`TryFrom<String>` `:229-240`, new `AsRef<str>`), `src/error.rs` (`ApiError` derives), `src/wire.rs` (query structs' derives)
- Modify: `crates/mindmount-client/src/endpoints/files.rs` (`Fetched`), `endpoints/batch.rs` (`ReadBatchPage`)
- Temporary, never committed: `crates/mindmount-server/tests/openapi_dump.rs`

**Interfaces:**
- Produces: `FsPath::validate(raw: &str) -> Result<(), PathError>` (private to the crate: `pub(crate)`), `impl AsRef<str> for FsPath`; `PartialEq` on `ApiError`, `ReadBatchItem`, `ReadBatchPage`, `Fetched` and the wire query types; `AmbiguousReadBatchTarget` with the same `Display` text via `thiserror`.

Behaviour pinned: `path::tests` (parse and rejection tables, `a_deserialized_path_is_validated` or the nearest serde test: run `cargo test -p mindmount-proto --lib -- path::` first and note the names), `api::tests` wire-shape tests, server `files::`, `batch::`.

- [ ] **Step 1: Dump OpenAPI before** (as T1 Step 1; `target/openapi-before.json`).

- [ ] **Step 2: Failing tests** (`path.rs` tests, `api.rs` tests)

```rust
#[test]
fn a_path_built_from_an_owned_string_keeps_that_string() {
    let owned = String::from("/a/b");
    let pointer = owned.as_ptr();
    let path = FsPath::try_from(owned).unwrap();
    assert_eq!(path.as_str().as_ptr(), pointer, "no second allocation");
    let as_ref: &str = path.as_ref();
    assert_eq!(as_ref, "/a/b");
}

#[test]
fn an_unset_max_bytes_is_left_out_of_a_read_batch_request() {
    let json = serde_json::to_value(ReadBatchRequest::paths(vec![])).unwrap();
    assert!(json.get("max_bytes").is_none(), "{json}");
}
```
Run `cargo test -p mindmount-proto --lib -- a_path_built an_unset_max_bytes`. Expected: both fail.

- [ ] **Step 3: R-client-cli-18, `path.rs`**

```rust
// before
impl FsPath {
    pub fn parse(raw: &str) -> Result<Self, PathError> {
        if !raw.starts_with('/') { return Err(PathError::NotAbsolute); }
        ...
        Ok(Self(raw.to_owned()))
    }
}
impl TryFrom<String> for FsPath {
    type Error = PathError;
    fn try_from(value: String) -> Result<Self, Self::Error> { Self::parse(&value) }
}
// after
impl FsPath {
    pub fn parse(raw: &str) -> Result<Self, PathError> {
        Self::validate(raw)?;
        Ok(Self(raw.to_owned()))
    }

    /// The rules of `parse`, without building the path: `TryFrom<String>` checks, then wraps
    /// the string it was given.
    pub(crate) fn validate(raw: &str) -> Result<(), PathError> {
        // the body of today's `parse`, up to (not including) `Ok(Self(raw.to_owned()))`,
        // with `return Ok(Self::root())` for "/" becoming `return Ok(())`
    }
}
impl TryFrom<String> for FsPath {
    type Error = PathError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::validate(&value)?;
        Ok(Self(value))
    }
}
impl AsRef<str> for FsPath {
    fn as_ref(&self) -> &str { &self.0 }
}
```
(P1's `sqlx::Decode` builds through `parse`; leave it.)

`PartialEq` (`Eq` where every field is `Eq`; `serde_json::Value` is only `PartialEq`): add to `ApiError` (`#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]`), `ReadBatchItem` (`PartialEq`), and each struct in `wire.rs` that derives only `Debug, Clone, Serialize, Deserialize` (`PartialEq, Eq`; check with `cargo check` which hold `f64`, none expected). In the client: `#[derive(Debug, PartialEq)] pub struct Fetched` and `ReadBatchPage` (`PartialEq`).

- [ ] **Step 4: R-client-cli-16, `api.rs`**

```rust
// before
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmbiguousReadBatchTarget;
impl std::fmt::Display for AmbiguousReadBatchTarget { .. }
impl std::error::Error for AmbiguousReadBatchTarget {}
// after
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("set exactly one of paths or prefix")]
pub struct AmbiguousReadBatchTarget;
```

- [ ] **Step 5: R-client-cli-17, the rule and `max_bytes`**

Add to the top of `api.rs`:

```rust
//! Request and response bodies. Responses always carry every field (an explicit `null`).
//! A request field added after v1 is skipped when `None`, so an old server never sees a key
//! it does not know; v1 request fields are sent as `null`.
```
and `ReadBatchRequest.max_bytes`:

```rust
// before
    pub max_bytes: Option<usize>,
// after
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
```
Ruling: `max_bytes` is the only request field changed. The request body the client sends loses `"max_bytes": null`; the server reads a missing key as `None`, as it did `null`, and the OpenAPI schema does not change (an `Option` is never `required`). Step 6 proves the schema claim.

- [ ] **Step 6: Run and compare**

`cargo test -p mindmount-proto --lib`, `cargo test -p mindmount-client`, `cargo test -p mindmount-server --test it -- batch:: client_routes::`; OpenAPI dump after + `diff` empty; delete temporaries. Workspace gates (`fmt`, `clippy`, `cargo test --workspace`); `docker/dev/linux-check.sh` is not needed (no CLI/mount source changed).

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-proto/src/api.rs crates/mindmount-proto/src/path.rs crates/mindmount-proto/src/error.rs crates/mindmount-proto/src/wire.rs crates/mindmount-client/src/endpoints/files.rs crates/mindmount-client/src/endpoints/batch.rs
git commit -m "refactor(proto): thiserror for the read-batch target error, no copy in FsPath::try_from, one skip rule

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T3: typed issuer key source and blob endpoint (R-server-api-05)

**Files:**
- Modify: `crates/mindmount-server/src/config.rs` (`ConfigError` `:13-26`, `AuthConfig::validate` `:86-93`, `IssuerConfig`/`IssuerKeys` `:95-128`, `BlobConfig.endpoint` `:142`, tests `:858-880`)
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`from_config` `:236-249`, `load_issuer` `:299-321`, `load_hs256_issuer` `:323-345`, tests `:604-611`, `:721-728`)
- Modify: `crates/mindmount-server/src/blobs/s3.rs:39`, `crates/mindmount-cli/src/lifecycle.rs:26-28`
- Modify: `crates/mindmount-testkit/src/lib.rs` (`:188` endpoint, `:388-394` issuer literal), `crates/mindmount-server/tests/it/blobs.rs:17`

**Interfaces:**
- Produces: `IssuerConfig { pub issuer: String, pub audience: String, pub keys: IssuerKeys }` (`#[serde(try_from = "RawIssuerConfig")]`); `enum IssuerKeys { PublicKeyFile(PathBuf), Jwks(Url), Hs256Env(String) }`; `BlobConfig.endpoint: Option<Url>`; `BlobConfig::endpoint_str(&self) -> Option<&str>` (without a trailing `/`); `ConfigError::{NoIssuerKeys(String), Hs256NotAllowed(String)}`; `load_issuer(client: &reqwest::Client, config: &IssuerConfig) -> anyhow::Result<Arc<TrustedIssuer>>` (no `allow_hs256` parameter). Removed: `IssuerConfig::keys()`.
- Config keys do not change: `auth.issuers[].{issuer, audience, jwks_url, public_key_file, hs256_secret_env}`, `auth.allow_hs256`, `blobs.endpoint`.

Behaviour pinned by existing tests: `config::tests::an_issuer_with_both_a_public_key_file_and_a_jwks_url_is_rejected`, `config::tests::loads_file_with_defaults`, `auth::jwt::tests::a_non_utf8_hs256_secret_is_rejected_without_echoing_it` and the other `auth::jwt::` tests, server `blobs::` and `client::` (real S3 through the endpoint).

- [ ] **Step 1: Pin today's key names** (`config.rs` tests; passes before and after)

```rust
/// The key names an operator writes today, in a file and in the environment.
#[test]
fn todays_config_keys_still_load() {
    Jail::expect_with(|jail| {
        jail.create_file(
            "mindmount.toml",
            &format!(
                r#"{MINIMAL}
                endpoint = "http://localhost:9000"
                [auth]
                allow_hs256 = true
                [[auth.issuers]]
                issuer = "https://a.test"
                audience = "mindmount"
                public_key_file = "a.pub"
                [[auth.issuers]]
                issuer = "https://b.test"
                audience = "mindmount"
                jwks_url = "https://b.test/jwks.json"
                [[auth.issuers]]
                issuer = "https://c.test"
                audience = "mindmount"
                hs256_secret_env = "C_SECRET"
                [jobs]
                enabled = false
                interval_secs = 7
                unreferenced_grace_secs = 8
                orphan_grace_secs = 9
                idempotency_retention_secs = 10
                "#
            ),
        )?;
        let config = Config::load(Some(Path::new("mindmount.toml")))?;
        assert_eq!(config.auth.issuers.len(), 3);
        Ok(())
    });
}
```
Note `endpoint` sits under `[blobs]` in `MINIMAL` (the last table before it), so the key lands in `blobs.endpoint`. Run: `cargo test -p mindmount-server --lib -- config::tests::todays_config_keys_still_load` Expected: pass on today's code.

- [ ] **Step 2: Failing tests for the new load-time checks** (`config.rs` tests)

```rust
fn load_issuers(issuers: &str, allow_hs256: bool) -> figment::Error {
    let mut error = None;
    Jail::expect_with(|jail| {
        jail.create_file(
            "mindmount.toml",
            &format!("{MINIMAL}\n[auth]\nallow_hs256 = {allow_hs256}\n{issuers}"),
        )?;
        error = Config::load(Some(Path::new("mindmount.toml"))).err();
        Ok(())
    });
    error.expect("the config is rejected")
}

#[test]
fn an_issuer_without_a_key_source_is_rejected_at_load() {
    let error = load_issuers(
        "[[auth.issuers]]\nissuer = \"https://x.test\"\naudience = \"mindmount\"\n",
        false,
    );
    assert!(error.to_string().contains("https://x.test"), "{error}");
    assert!(error.to_string().contains("hs256_secret_env"), "{error}");
}

#[test]
fn an_hs256_issuer_needs_allow_hs256_at_load() {
    let error = load_issuers(
        "[[auth.issuers]]\nissuer = \"https://x.test\"\naudience = \"mindmount\"\nhs256_secret_env = \"S\"\n",
        false,
    );
    assert!(error.to_string().contains("allow_hs256"), "{error}");
}

#[test]
fn a_blob_endpoint_that_is_not_a_url_is_rejected_at_load() {
    Jail::expect_with(|jail| {
        jail.create_file("mindmount.toml", MINIMAL)?;
        jail.set_env("MINDMOUNT_BLOBS__ENDPOINT", "not a url");
        assert!(Config::load(Some(Path::new("mindmount.toml"))).is_err());
        Ok(())
    });
}
```
Run them: Expected: the first two fail (today these pass `Config::load`), the third fails.

- [ ] **Step 3: The parsed shape** (`config.rs`)

```rust
// before
#[derive(Debug, Clone, Deserialize)]
pub struct IssuerConfig {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: Option<String>,
    pub public_key_file: Option<PathBuf>,
    /// Name of the env var holding an HS256 secret. Used only when `allow_hs256` is true.
    pub hs256_secret_env: Option<String>,
}
// (IssuerKeys with two variants, IssuerConfig::keys() -> Result<Option<IssuerKeys>>)

// after
/// An issuer as the config file writes it. `IssuerConfig` is what it parses into.
#[derive(Deserialize)]
struct RawIssuerConfig {
    issuer: String,
    audience: String,
    jwks_url: Option<String>,
    public_key_file: Option<PathBuf>,
    /// Name of the env var holding an HS256 secret. Used only when `allow_hs256` is true.
    hs256_secret_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawIssuerConfig")]
pub struct IssuerConfig {
    pub issuer: String,
    pub audience: String,
    pub keys: IssuerKeys,
}

/// Where an issuer's verification keys come from: exactly one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuerKeys {
    PublicKeyFile(PathBuf),
    Jwks(Url),
    /// The name of the env var holding an HS256 secret; needs `auth.allow_hs256`.
    Hs256Env(String),
}

impl TryFrom<RawIssuerConfig> for IssuerConfig {
    type Error = ConfigError;

    fn try_from(raw: RawIssuerConfig) -> Result<Self, ConfigError> {
        let keys = match (raw.public_key_file, raw.jwks_url, raw.hs256_secret_env) {
            (Some(_), Some(_), _) => return Err(ConfigError::ConflictingIssuerKeys(raw.issuer)),
            (Some(file), None, _) => IssuerKeys::PublicKeyFile(file),
            (None, Some(url), _) => IssuerKeys::Jwks(Url::parse(&url).map_err(|error| {
                ConfigError::InvalidJwksUrl {
                    issuer: raw.issuer.clone(),
                    reason: error.to_string(),
                }
            })?),
            (None, None, Some(env)) => IssuerKeys::Hs256Env(env),
            (None, None, None) => return Err(ConfigError::NoIssuerKeys(raw.issuer)),
        };
        Ok(Self { issuer: raw.issuer, audience: raw.audience, keys })
    }
}
```
`ConfigError` gains:

```rust
    #[error("issuer {0}: set public_key_file, jwks_url or hs256_secret_env")]
    NoIssuerKeys(String),
    #[error("issuer {0}: hs256_secret_env needs auth.allow_hs256 = true")]
    Hs256NotAllowed(String),
```
`AuthConfig::validate`:

```rust
// before
for issuer in &self.issuers { issuer.keys()?; }
Ok(())
// after
if self.allow_hs256 {
    return Ok(());
}
match self.issuers.iter().find(|issuer| matches!(issuer.keys, IssuerKeys::Hs256Env(_))) {
    Some(issuer) => Err(ConfigError::Hs256NotAllowed(issuer.issuer.clone())),
    None => Ok(()),
}
```
Blob endpoint:

```rust
// before
pub endpoint: Option<String>,
// after
pub endpoint: Option<Url>,

impl BlobConfig {
    /// The endpoint as object storage clients take it. `Url` always writes a bare host with a
    /// trailing `/`, which would give `//bucket` in path-style requests.
    pub fn endpoint_str(&self) -> Option<&str> {
        self.endpoint.as_ref().map(|url| url.as_str().trim_end_matches('/'))
    }
}
```
`blobs/s3.rs:39`:

```rust
// before
if let Some(endpoint) = &config.endpoint {
    builder = builder.with_endpoint(endpoint).with_allow_http(endpoint.starts_with("http://"));
}
// after
if let (Some(url), Some(endpoint)) = (&config.endpoint, config.endpoint_str()) {
    builder = builder.with_endpoint(endpoint).with_allow_http(url.scheme() == "http");
}
```
`lifecycle.rs:26`: `if let Some(endpoint) = blobs.endpoint_str() { s3_config = s3_config.endpoint_url(endpoint); }`.
Testkit `:188` and `tests/it/blobs.rs:17`: `endpoint: Some(env.s3_endpoint.parse().expect("the S3 endpoint is a URL")),`.

- [ ] **Step 4: `jwt.rs`**

```rust
// before
pub async fn from_config(config: &AuthConfig) -> anyhow::Result<Self> {
    anyhow::ensure!(!config.issuers.is_empty(), "auth.mode = jwt needs at least one [[auth.issuers]]");
    ...
    issuers.push(load_issuer(&client, issuer, config.allow_hs256).await?);
// after
pub async fn from_config(config: &AuthConfig) -> anyhow::Result<Self> {
    config.validate()?;
    anyhow::ensure!(!config.issuers.is_empty(), "auth.mode = jwt needs at least one [[auth.issuers]]");
    ...
    issuers.push(load_issuer(&client, issuer).await?);
```
```rust
// before: match config.keys()? { Some(IssuerKeys::PublicKeyFile(file)) => .. Some(IssuerKeys::Jwks(url)) => .. None => load_hs256_issuer(config, allow_hs256) }
// after
async fn load_issuer(client: &reqwest::Client, config: &IssuerConfig) -> anyhow::Result<Arc<TrustedIssuer>> {
    match &config.keys {
        IssuerKeys::PublicKeyFile(file) => {
            let pem = std::fs::read_to_string(file)?;
            Ok(Arc::new(TrustedIssuer::from_public_pem(config.issuer.clone(), config.audience.clone(), &pem)?))
        }
        IssuerKeys::Jwks(url) => {
            let issuer = Arc::new(TrustedIssuer::from_jwks(client, config, url.clone()).await?);
            spawn_jwks_refresh(Arc::clone(&issuer));
            Ok(issuer)
        }
        IssuerKeys::Hs256Env(env_name) => load_hs256_issuer(config, env_name),
    }
}

fn load_hs256_issuer(config: &IssuerConfig, env_name: &str) -> anyhow::Result<Arc<TrustedIssuer>> {
    // `let (true, Some(env_name)) = ... else { bail! }` is gone: `validate` checked both.
    let secret = read_secret_env(env_name).with_context(|| format!("issuer {}: reading hs256_secret_env {env_name}", config.issuer))?;
    ... // the rest is unchanged
}
```
(The `std::fs::read_to_string(file)?` line gets its context in section O or here: add `.with_context(|| format!("issuer {}: reading {}", config.issuer, file.display()))`; it is a bare `?` today.)
Test literals: `jwt.rs:604-610` `IssuerConfig { issuer: ISSUER.into(), audience: AUDIENCE.into(), keys: IssuerKeys::Hs256Env(ENV_NAME.into()) }` and the call `load_issuer(&reqwest::Client::new(), &config)`; `:721-728` `keys: IssuerKeys::Jwks(url.parse().unwrap())`; testkit `:388-394` `keys: IssuerKeys::PublicKeyFile(public_key.0.clone())` (import `IssuerKeys`).

- [ ] **Step 5: Extend the pin test with typed assertions** (after the `len() == 3` line)

```rust
assert!(matches!(config.auth.issuers[0].keys, IssuerKeys::PublicKeyFile(_)));
assert!(matches!(config.auth.issuers[1].keys, IssuerKeys::Jwks(_)));
assert!(matches!(config.auth.issuers[2].keys, IssuerKeys::Hs256Env(_)));
assert_eq!(config.blobs.endpoint_str(), Some("http://localhost:9000"));
```

- [ ] **Step 6: Run**

`cargo test -p mindmount-server --lib -- config:: auth::jwt::`, `cargo test -p mindmount-server --test it -- blobs:: client::`, `cargo test -p mindmount-cli`. Greps that must return nothing: `grep -rn "\.keys()?" crates/mindmount-server/src`; `grep -rn "starts_with(\"http://\")" crates`. Gates: `fmt`, `clippy`, `cargo test --workspace`; `docker/dev/linux-check.sh` (lifecycle.rs is CLI code).
The e2e stack sets `MINDMOUNT_BLOBS__ENDPOINT: http://s3:9090` (docker/mount-e2e, docker/playground): it must still parse; no change needed.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/src/config.rs crates/mindmount-server/src/auth/jwt.rs crates/mindmount-server/src/blobs/s3.rs crates/mindmount-cli/src/lifecycle.rs crates/mindmount-testkit/src/lib.rs crates/mindmount-server/tests/it/blobs.rs
git commit -m "refactor(server): parse issuer key sources and the blob endpoint at config load

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T4: `jobs.*_secs` are `Duration`s (R-server-api-09)

**Files:**
- Modify: `crates/mindmount-server/src/config.rs` (`JobsConfig` `:516-548`, test `a_zero_job_interval_is_rejected`)
- Modify: `crates/mindmount-server/src/jobs.rs` (`:237-241`, `:255`), `crates/mindmount-server/src/store/idempotency.rs:167`
- Modify (tests): `crates/mindmount-server/tests/it/concurrency.rs:534,573`, `tests/it/jobs.rs:85,232`

**Interfaces:**
- Produces: `JobsConfig { pub enabled: bool, pub interval: Duration, pub unreferenced_grace: Duration, pub orphan_grace: Duration, pub idempotency_retention: Duration }`. Config keys stay `jobs.interval_secs`, `jobs.unreferenced_grace_secs`, `jobs.orphan_grace_secs`, `jobs.idempotency_retention_secs`.

Behaviour pinned: `config::tests::a_zero_job_interval_is_rejected` (message contains `jobs.interval_secs`), `todays_config_keys_still_load` (T3, `[jobs]` table), server `jobs::` and `concurrency::` (read the grace periods).

- [ ] **Step 1: Add the typed assertions to the pin test first** (after T3's asserts; they fail to compile now, which is the failing test)

```rust
assert!(!config.jobs.enabled);
assert_eq!(config.jobs.interval, Duration::from_secs(7));
assert_eq!(config.jobs.unreferenced_grace, Duration::from_secs(8));
assert_eq!(config.jobs.orphan_grace, Duration::from_secs(9));
assert_eq!(config.jobs.idempotency_retention, Duration::from_secs(10));
```
Run `cargo test -p mindmount-server --lib -- config::` Expected: compile error (no field `interval`).

- [ ] **Step 2: The fields** (`config.rs`)

```rust
// before
pub struct JobsConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub unreferenced_grace_secs: u64,
    pub orphan_grace_secs: u64,
    /// How long a keyed write's result is replayed to a retry.
    pub idempotency_retention_secs: u64,
}
const IDEMPOTENCY_RETENTION_SECS: u64 = 86_400;
// after
pub struct JobsConfig {
    pub enabled: bool,
    #[serde(rename = "interval_secs", deserialize_with = "duration_from_secs")]
    pub interval: Duration,
    #[serde(rename = "unreferenced_grace_secs", deserialize_with = "duration_from_secs")]
    pub unreferenced_grace: Duration,
    #[serde(rename = "orphan_grace_secs", deserialize_with = "duration_from_secs")]
    pub orphan_grace: Duration,
    /// How long a keyed write's result is replayed to a retry.
    #[serde(rename = "idempotency_retention_secs", deserialize_with = "duration_from_secs")]
    pub idempotency_retention: Duration,
}
const IDEMPOTENCY_RETENTION: Duration = Duration::from_secs(86_400);

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_secs(300),
            unreferenced_grace: Duration::from_secs(3_600),
            orphan_grace: Duration::from_secs(86_400),
            idempotency_retention: IDEMPOTENCY_RETENTION,
        }
    }
}

impl JobsConfig {
    /// `tokio::time::interval` panics on a zero period.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.interval.is_zero() {
            return Err(ConfigError::ZeroJobInterval);
        }
        Ok(())
    }
}
```
(`JobsConfig` is not flattened, so figment still names the key in a type error.)
`jobs.rs`: `run_for_tenant` becomes `let unreferenced_grace = jobs.unreferenced_grace;` etc. (the three `Duration::from_secs(jobs.x_secs)` lines become field reads: `sweep_unreferenced_blobs(state, tenant, jobs.unreferenced_grace)`, `sweep_orphan_objects(state, tenant, jobs.orphan_grace)`, `prune_idempotency_keys(state, tenant, jobs.idempotency_retention)`); `spawn`: `tokio::time::interval(state.config.jobs.interval)`; `idempotency.rs:167`: `let retention = state.config.jobs.idempotency_retention;`. Tests: `Duration::from_secs(app.state.config.jobs.unreferenced_grace_secs)` becomes `app.state.config.jobs.unreferenced_grace` (4 sites). Section O (O5) rewrites `jobs::spawn` later and reads `jobs.interval` there.

- [ ] **Step 3: Run**

`cargo test -p mindmount-server --lib -- config::`, `cargo test -p mindmount-server --test it -- jobs:: concurrency::`. Grep that must return nothing: `grep -rn "_grace_secs\|idempotency_retention_secs\|interval_secs" crates --include=*.rs | grep -v "rename\|config.rs\|\"jobs\.\|MINDMOUNT_JOBS"`. Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/src/config.rs crates/mindmount-server/src/jobs.rs crates/mindmount-server/src/store/idempotency.rs crates/mindmount-server/tests/it/concurrency.rs crates/mindmount-server/tests/it/jobs.rs
git commit -m "refactor(server): jobs durations are Duration, keys unchanged

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T5: named rows instead of positional tuples (R-server-store-06)

**Files (current locations; the review's are stale):**
- `crates/mindmount-server/src/store/search/mod.rs` `ScopeRow` `:93`, `SCOPES_SQL` final select `:79`, loop `:215-231`
- `crates/mindmount-server/src/store/moves.rs` `LINKS_IN_SUBTREE_SQL` `:25-30`, `reject_link_inside_its_target` `:244-262`, `any_descendant` `:119-135`, its caller `:150-156`
- `crates/mindmount-server/src/store/write.rs` `nodes_below` `:122-152`
- `crates/mindmount-server/src/store/acl.rs` `load_entries` `:220-241`
- `crates/mindmount-server/src/store/idempotency.rs` `recall` `:174-190`
- `crates/mindmount-server/src/store/history.rs` `current_location` `:496-513`
- `crates/mindmount-server/src/store/batch/write.rs` `key_holders` `:219-229` (same-typed `(String, String)`, so it is in scope)
- `crates/mindmount-server/src/store/search/grep.rs` page rows `:325`, `:336-345` (`(String, Option<String>)`)

**Interfaces:**
- Consumes: N's `CarrierId`, `NodeId`, `Version`; P's `FsPath` (Ruling 5).
- Produces (all private to their module; each `#[derive(sqlx::FromRow)]`): `ScopeRow { physical: FsPath, virtual_path: String, lo: String, hi: String, target_carrier: Option<CarrierId> }`; `LinkInSubtree { link_path: FsPath, target_path: FsPath, target_carrier: CarrierId }`; `Descendant { carrier_id: CarrierId, path: FsPath }`; `NodeBelowRow { new_path: String, carrier_id: CarrierId, path: FsPath }`; `AclEntryRow { principal_type: String, principal_id: String, can_read: bool, can_write: bool }`; `RecalledRow { outcome: i16, body: Option<serde_json::Value> }`; `CurrentLocation { path: FsPath, version: Version }`; `KeyHolder { external_key: String, path: String }`; `GrepRow { path: String, content: Option<String> }`.
- Not changed (the two columns have different types, so a swap does not compile): `(Uuid, i64)` pairs in `audit.rs:200`, `batch/write.rs:196`, `batch/read.rs:199`, `(Uuid, String)` in `batch/read.rs:219`, `(String, Uuid)` in `batch/write.rs:437`. They are `(NodeId, Version)` etc. after N.

Behaviour pinned by existing tests: server `moves::` (a link moved into its own target), `search::` (links crossing scopes), `acl::`, `idempotency::`, `history::` (restore without a current path), `batch::` (external key conflict), `grep`; and `query_plans` (the two pub SQL constants keep their plan; only the select list gets aliases).

- [ ] **Step 1: Run the pins before touching anything**

`cargo test -p mindmount-server --test it -- moves:: search:: acl:: idempotency:: history:: batch::` and `cargo test -p mindmount-server --test query_plans`. Expected: pass. No new test is needed: a swapped column in any of these rows is caught by those tests (the link-inside-target check, the scope virtual path, the ACL principal order).

- [ ] **Step 2: Each site, before to after**

Each "before" quotes `0ccdf13`. P1 already made the stored-path tuple fields `FsPath` and removed every `stored_path(..)?`, N typed the ids (`Uuid` is `CarrierId`, `i64` is `Version`) and E5/E6 end each query in `.await.db("<fn>")?`; start from that text and keep the `.db(..)`.

`search/mod.rs`:

```rust
// before
type ScopeRow = (String, String, String, String, Option<Uuid>);
SELECT s.phys, s.virt, s.lo, s.hi, s.target_carrier FROM scopes s
for (phys, virt, lo, hi, target_carrier) in rows {
    let physical = stored_path(&phys)?;
    let Ok(virtual_path) = FsPath::parse(&virt) else { continue; };
    let scope = SearchScope { physical, virtual_path, lo, hi };
    match scope_verdict(conn, root, &scope, target_carrier, deadline).await? {
// after
/// A row of `SCOPES_SQL`: the scope's physical and virtual paths, its bounds, and the link
/// target's carrier (`None` for the root).
#[derive(sqlx::FromRow)]
struct ScopeRow {
    physical: FsPath,
    virtual_path: String,
    lo: String,
    hi: String,
    target_carrier: Option<CarrierId>,
}
SELECT s.phys AS physical, s.virt AS virtual_path, s.lo, s.hi, s.target_carrier FROM scopes s
for row in rows {
    let Ok(virtual_path) = FsPath::parse(&row.virtual_path) else { continue; };
    let scope = SearchScope { physical: row.physical, virtual_path, lo: row.lo, hi: row.hi };
    match scope_verdict(conn, root, &scope, row.target_carrier, deadline).await? {
```
`load_scope_rows` uses `sqlx::query_as::<_, ScopeRow>` (it already returns `Vec<ScopeRow>` through inference).

`moves.rs`:

```rust
// before
"SELECT l.path, t.path, t.acl_node_id FROM nodes l ..."
let pairs: Vec<(String, String, Uuid)> = sqlx::query_as(LINKS_IN_SUBTREE_SQL)...;
for (link, target, target_carrier) in pairs {
    let target = stored_path(&target)?;
    if stored_path(&link)?.is_same_or_descendant_of(&target) {
        ... destination.obstruction(target_carrier, target)
// after
"SELECT l.path AS link_path, t.path AS target_path, t.acl_node_id AS target_carrier FROM nodes l ..."
/// A link inside the moved subtree, with the node it points at and that node's carrier.
#[derive(sqlx::FromRow)]
struct LinkInSubtree { link_path: FsPath, target_path: FsPath, target_carrier: CarrierId }
let links: Vec<LinkInSubtree> = sqlx::query_as(LINKS_IN_SUBTREE_SQL)...;
for link in links {
    if link.link_path.is_same_or_descendant_of(&link.target_path) {
        ... destination.obstruction(link.target_carrier, link.target_path)
```
`any_descendant`:

```rust
// before
) -> AppResult<Option<(Uuid, String)>> { ... sqlx::query_as("SELECT acl_node_id, path FROM nodes ...")
if let Some((carrier, path)) = any_descendant(..).await? {
    let obstruction = destination.obstruction(carrier, stored_path(&path)?);
// after
/// A node under the destination: its carrier and path.
#[derive(sqlx::FromRow)]
struct Descendant { carrier_id: CarrierId, path: FsPath }
) -> AppResult<Option<Descendant>> { ... "SELECT acl_node_id AS carrier_id, path FROM nodes ..."
if let Some(below) = any_descendant(..).await? {
    let obstruction = destination.obstruction(below.carrier_id, below.path);
```
`write.rs` `nodes_below`:

```rust
// before
let rows: Vec<(String, Uuid, String)> = sqlx::query_as("SELECT u.p, d.acl_node_id, d.path FROM unnest(..)...");
rows.into_iter().map(|(new_path, carrier, path)| Ok((new_path, NodeBelow { carrier, path: stored_path(&path)? }))).collect()
// after
#[derive(sqlx::FromRow)]
struct NodeBelowRow { new_path: String, carrier_id: CarrierId, path: FsPath }
"SELECT u.p AS new_path, d.acl_node_id AS carrier_id, d.path FROM unnest(..)..."
Ok(rows.into_iter().map(|row| (row.new_path, NodeBelow { carrier_id: row.carrier_id, path: row.path })).collect())
```
(the function still returns `AppResult<HashMap<..>>`; `NodeBelow`'s fields are `carrier_id` and `path` since P1.)
`acl.rs` `load_entries` (keeps T1's parse):

```rust
// before
let rows: Vec<(String, String, bool, bool)> = sqlx::query_as("SELECT principal_type, principal_id, can_read, can_write FROM acl_entries ...")
rows.into_iter().map(|(principal_type, principal_id, can_read, can_write)| Ok(AclEntry { principal_type: <parse>, principal_id, can_read, can_write })).collect()
// after
#[derive(sqlx::FromRow)]
struct AclEntryRow { principal_type: String, principal_id: String, can_read: bool, can_write: bool }
let rows: Vec<AclEntryRow> = sqlx::query_as(<same SQL>)...;
rows.into_iter().map(|row| Ok(AclEntry {
    principal_type: row.principal_type.parse::<PrincipalType>()
        .map_err(|error| AppError::internal_from("loading an ACL entry", error))?,
    principal_id: row.principal_id,
    can_read: row.can_read,
    can_write: row.can_write,
})).collect()
```
`idempotency.rs`:

```rust
// before
let row: Option<(i16, Option<serde_json::Value>)> = sqlx::query_as(RECALL_SQL)...;
row.map(|(stored, body)| Ok(Remembered { outcome: KeyedOutcome::from_stored(stored)?, body })).transpose()
// after
/// A row of `RECALL_SQL`: the stored outcome code and the recorded body.
#[derive(sqlx::FromRow)]
struct RecalledRow { outcome: i16, body: Option<serde_json::Value> }
```
and change `RECALL_SQL`'s select list to `... AS outcome, ... AS body` (read its two selected columns at the top of the file; alias exactly those). Then `row.map(|row| Ok(Remembered { outcome: KeyedOutcome::from_stored(row.outcome)?, body: row.body })).transpose()`.
`history.rs` `current_location`:

```rust
// before
let current: Option<(String, i64)> = sqlx::query_as("SELECT path, version FROM nodes WHERE tenant_id = $1 AND id = $2")...;
let (current, version) = current.ok_or_else(no_current_path)?;
let path = stored_path(&current)?;
// after
#[derive(sqlx::FromRow)]
struct CurrentLocation { path: FsPath, version: Version }
let current: Option<CurrentLocation> = sqlx::query_as("SELECT path, version FROM nodes WHERE tenant_id = $1 AND id = $2")...;
let CurrentLocation { path, version } = current.ok_or_else(no_current_path)?;
```
(the function's return `(FsPath, Version)` is unchanged).
`batch/write.rs` `key_holders`:

```rust
// before
let rows: Vec<(String, String)> = sqlx::query_as("SELECT external_key, path FROM nodes ...")...;
Ok(rows.into_iter().collect())
// after
#[derive(sqlx::FromRow)]
struct KeyHolder { external_key: String, path: String }
Ok(rows.into_iter().map(|row| (row.external_key, row.path)).collect())
```
`grep.rs`:

```rust
// before
let page: Result<Vec<(String, Option<String>)>, sqlx::Error> = sqlx::query_as(GREP_PAGE_SQL)...
let Some((last, _)) = page.last() else { return Ok(true); };
after = last.clone();
for (physical, content) in page { let relative = to_relative(&physical, scope, &base); ...
// after
/// A row of `GREP_PAGE_SQL`; `content` is `NULL` for a blob-backed file.
#[derive(sqlx::FromRow)]
struct GrepRow { path: String, content: Option<String> }
let page: Result<Vec<GrepRow>, sqlx::Error> = sqlx::query_as(GREP_PAGE_SQL)...
let Some(last) = page.last() else { return Ok(true); };
after = last.path.clone();
for GrepRow { path: physical, content } in page { let relative = to_relative(&physical, scope, &base); ...
```

- [ ] **Step 3: Run**

`cargo test -p mindmount-server --test it -- moves:: search:: acl:: idempotency:: history:: batch::`, `cargo test -p mindmount-server --test query_plans`, `cargo test -p mindmount-server --lib`. Grep that must return nothing: `grep -rnE "query_as::<_, \(|Vec<\((String|Uuid|CarrierId|FsPath), (String|Uuid|bool|FsPath)" crates/mindmount-server/src/store/{search,moves.rs,write.rs,acl.rs,idempotency.rs,history.rs}`; `grep -n "type ScopeRow" -r crates`. Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/src/store/search/mod.rs crates/mindmount-server/src/store/search/grep.rs crates/mindmount-server/src/store/moves.rs crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/idempotency.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/batch/write.rs
git commit -m "refactor(server): named FromRow structs in place of tuple rows

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T6: typed audit context (R-server-store-12, and theme 2's `with_audit_fields` minor)

**Files:**
- Modify: `crates/mindmount-server/src/store/audit.rs` (`CALLER_CONTEXT_FIELD` `:10`, `RequestContext::with_audit_fields` `:37-45`, test `:279-305`)
- Modify: `crates/mindmount-server/src/store/links.rs` (`:134-138`), `store/anchors.rs` (`AnchorChange::fields` `:51-58`, `audit_policy` `:79`), `store/acl.rs` (`acl_audit_context` `:242-244` and its caller)
- Modify: `crates/mindmount-server/src/store/history.rs` (`LINK_TARGET_FIELD` `:55-56`, `conceal_link_target` `:234-251`)

**Interfaces:**
- Produces in `store/audit.rs`: `pub(crate) trait AuditFields: Serialize {}`; `pub(crate) struct AuditContext<F> { #[serde(flatten)] pub fields: F, pub caller_context: Option<serde_json::Value> }` (`Serialize + Deserialize`); `RequestContext::with_audit_fields(&self, fields: &impl AuditFields) -> AppResult<Self>`. In `links.rs`: `pub(crate) struct LinkAuditFields { pub target: Option<FsPath>, pub traverse: bool }`. In `anchors.rs`: `AnchorAuditFields`. In `acl.rs`: `AclAuditFields<'a> { acl_entries: &'a [AclEntry] }`. Removed: `LINK_TARGET_FIELD`, `CALLER_CONTEXT_FIELD`.
- The JSON stored in `changes.context` is unchanged: `{"target", "traverse", "caller_context"}` for a link; `{"snapshots", ["created_for_link"|"deleted"], "caller_context"}` for an anchor; `{"acl_entries", "caller_context"}` for an ACL.

Behaviour pinned: `audit::tests::audit_fields_keep_the_callers_context_beside_them` (adapted below), server `history::` (a link row's target is concealed and kept per caller), `acl::` and `anchors::` history rows.

- [ ] **Step 1: Find the pinning history tests**

Run `grep -n "target\|created_for_link\|acl_entries" crates/mindmount-server/tests/it/history.rs crates/mindmount-server/tests/it/links.rs crates/mindmount-server/tests/it/anchors.rs` and note the tests that assert a context's `target`, `traverse`, `created_for_link`, `deleted` or `acl_entries`. They must pass unchanged. If none asserts `snapshots`/`deleted` for an anchor, add to the anchors test file one `assert_eq!(change.context, Some(json!({"snapshots": null, "deleted": true, "caller_context": null})))` for a deleted anchor (use the existing helper that reads the log) before editing.

- [ ] **Step 2: Failing test** (`history.rs` unit tests)

```rust
#[test]
fn a_link_rows_context_round_trips_through_its_type() {
    let written = AuditContext {
        fields: LinkAuditFields { target: Some(FsPath::parse("/t").unwrap()), traverse: true },
        caller_context: Some(json!({ "note": "n" })),
    };
    let stored = serde_json::to_value(&written).unwrap();
    assert_eq!(stored, json!({ "target": "/t", "traverse": true, "caller_context": { "note": "n" } }));
    let read: AuditContext<LinkAuditFields> = serde_json::from_value(stored).unwrap();
    assert_eq!(read.fields.target, Some(FsPath::parse("/t").unwrap()));
}
```
Run: `cargo test -p mindmount-server --lib -- history::tests::a_link_rows_context`. Expected: compile error.

- [ ] **Step 3: The types** (`audit.rs`)

```rust
/// The operation-specific part of an audit row's `context`. Only structs implement it, so
/// the fields always serialize to a JSON object that `caller_context` can sit beside.
pub(crate) trait AuditFields: Serialize {}

/// What `changes.context` holds for an operation that records its own fields: those fields,
/// with the caller's own context under `caller_context`.
#[derive(Serialize, Deserialize)]
pub(crate) struct AuditContext<F> {
    #[serde(flatten)]
    pub fields: F,
    #[serde(default)]
    pub caller_context: Option<serde_json::Value>,
}

impl RequestContext {
    /// This request with `fields` as its audit context, the caller's own context kept under
    /// `caller_context`.
    pub(crate) fn with_audit_fields(&self, fields: &impl AuditFields) -> AppResult<Self> {
        let context = AuditContext { fields, caller_context: self.context.clone() };
        let context = serde_json::to_value(&context)
            .map_err(|error| AppError::internal_from("serializing an audit context", error))?;
        Ok(Self { context: Some(context), ..self.clone() })
    }
}
```
(`&F` is `Serialize` when `F` is, so `AuditContext<&impl AuditFields>` serializes; if the generic bound needs it, write `impl<F: AuditFields + ?Sized> AuditFields for &F {}`.) Delete `CALLER_CONTEXT_FIELD`.

Writers:

```rust
// links.rs before
let audit = request.with_audit_fields(json!({ "target": goal.physical, "traverse": traverse, }));
// after
/// A `link` row's own context fields.
#[derive(Serialize, Deserialize)]
pub(crate) struct LinkAuditFields {
    /// `None` only after a history read redacted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<FsPath>,
    pub traverse: bool,
}
impl AuditFields for LinkAuditFields {}
let audit = request.with_audit_fields(&LinkAuditFields { target: Some(goal.physical.clone()), traverse })?;
```
(`traverse` is a `bool` (P4 keeps it). Adapt: after N4, `create_link_locked` holds `op: &Operation`, so the call is `op.ctx.with_audit_fields(..)?` where this says `request`.)

```rust
// anchors.rs before
fn fields(self) -> serde_json::Value { match self { Self::Set { snapshots } => json!({"snapshots": Option::<bool>::from(snapshots)}), Self::CreatedForLink => json!({"snapshots": null, "created_for_link": true}), Self::Deleted => json!({"snapshots": null, "deleted": true}) } }
let request = request.with_audit_fields(change.fields());
// after
/// What happened to an anchor, as its `policy` row's context says it.
#[derive(Serialize)]
struct AnchorAuditFields {
    snapshots: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    created_for_link: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    deleted: bool,
}
impl AuditFields for AnchorAuditFields {}

impl AnchorChange {
    fn fields(self) -> AnchorAuditFields {
        let (snapshots, created_for_link, deleted) = match self {
            Self::Set { snapshots } => (Option::<bool>::from(snapshots), false, false),
            Self::CreatedForLink => (None, true, false),
            Self::Deleted => (None, false, true),
        };
        AnchorAuditFields { snapshots, created_for_link, deleted }
    }
}
let request = request.with_audit_fields(&change.fields())?;
```
```rust
// acl.rs before
fn acl_audit_context(request: &RequestContext, entries: &[AclEntry]) -> RequestContext {
    request.with_audit_fields(json!({ "acl_entries": entries }))
}
// after
#[derive(Serialize)]
struct AclAuditFields<'a> { acl_entries: &'a [AclEntry] }
impl AuditFields for AclAuditFields<'_> {}
fn acl_audit_context(request: &RequestContext, entries: &[AclEntry]) -> AppResult<RequestContext> {
    request.with_audit_fields(&AclAuditFields { acl_entries: entries })
}
```
and add `?` at its caller(s) (`grep -n acl_audit_context crates/mindmount-server/src`).

Reader (`history.rs`), same behaviour, key spelled once (the "before" is `0ccdf13`'s; P1 replaced its `stored_path` line with a `FsPath::parse` that has its own cause, and the "after" replaces the whole function either way):

```rust
// before
const LINK_TARGET_FIELD: &str = "target";
fn conceal_link_target(caller: &Caller, context: &mut Option<Value>) -> AppResult<()> {
    let Some(Value::Object(fields)) = context else { return Ok(()); };
    let Some(target) = fields.get(LINK_TARGET_FIELD) else { return Ok(()); };
    let target = target.as_str().map(stored_path).transpose()?;
    let shown = caller.bypasses_acl() && target.is_some_and(|target| paths_allow(caller, &[&target]));
    if !shown { fields.remove(LINK_TARGET_FIELD); }
    Ok(())
}
// after
fn conceal_link_target(caller: &Caller, context: &mut Option<Value>) -> AppResult<()> {
    let Some(stored) = context.take() else { return Ok(()); };
    let mut read: AuditContext<LinkAuditFields> = serde_json::from_value(stored)
        .map_err(|error| AppError::internal_from("reading a link row's context", error))?;
    let shown = caller.bypasses_acl()
        && read.fields.target.as_ref().is_some_and(|target| paths_allow(caller, &[target]));
    if !shown {
        read.fields.target = None;
    }
    *context = Some(serde_json::to_value(read)
        .map_err(|error| AppError::internal_from("writing a link row's context", error))?);
    Ok(())
}
```
Ruling (in the task, recorded in Notes too): this assumes every `link` row's context was written by `create_link` (the only writer of `ChangeOp::Link`; `grep -rn "ChangeRecord::link" crates` shows one site) and so has the `LinkAuditFields` shape. A row with another shape now answers 500 instead of passing through unredacted; no such row can exist.

Test `audit::tests::audit_fields_keep_the_callers_context_beside_them`: replace the two `json!` field arguments with a test-only struct and `?`-free `unwrap()`:

```rust
#[derive(Serialize)]
struct Probe { target: &'static str }
impl AuditFields for Probe {}
let audited = request.with_audit_fields(&Probe { target: "/t" }).unwrap();
// second case: #[derive(Serialize)] struct Deleted { deleted: bool }
```
The expected JSON values stay identical.

- [ ] **Step 4: Run**

`cargo test -p mindmount-server --lib -- audit:: history::`, `cargo test -p mindmount-server --test it -- history:: links:: anchors:: acl::`. Greps that must return nothing: `grep -rn "LINK_TARGET_FIELD\|CALLER_CONTEXT_FIELD" crates`; `grep -rn "with_audit_fields(json" crates`. Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 5: Commit** (add `crates/mindmount-server/tests/it/anchors.rs` too if Step 1 added its assertion)

```bash
git add crates/mindmount-server/src/store/audit.rs crates/mindmount-server/src/store/links.rs crates/mindmount-server/src/store/anchors.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/history.rs
git commit -m "refactor(server): typed audit context fields, read and written through one type

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T7: `ingest` takes a stream of `AppError` (R-server-api-03)

**Files:**
- Modify: `crates/mindmount-server/src/ingest.rs` (`interrupted` `:56-58`, `ingest` `:73-130`, `pump` `:158-175`, `use std::fmt::Display`)
- Modify: `crates/mindmount-server/src/api/files.rs` (`ingest_and_commit` `:137-173`, `put_file` `:198-200`, `current_content_stream` `:622-649`, `append_to` `:652-690`, imports)
- Modify: `crates/mindmount-server/src/store/edit.rs` (`:96-106`)
- Modify (tests): `crates/mindmount-server/tests/it/ingest.rs` (`chunks` `:26-35`, `interrupted_stream_fails_and_aborts` `:308-325`)

**Interfaces:**
- Consumes: N's `TenantId` (the `tenant` parameter of `ingest`), N5's `Sha256`, N4's `op: &Operation` (`ingest_and_commit`, `append_to`); E's `AppError::from(BlobError)` (keeps the cause).
- Produces: `pub async fn ingest<S>(body: S, blobs: &dyn BlobStore, tenant: TenantId, limits: &IngestLimits, expected_sha256: Option<Sha256>, upload_slots: &Semaphore) -> AppResult<Ingested> where S: Stream<Item = AppResult<Bytes>> + Unpin`; `pub(crate) fn interrupted(error: impl Display) -> AppError` (callers map a client body error with it); `ingest_and_commit<S: Stream<Item = AppResult<Bytes>> + Unpin>`. Removed: `Arc<Mutex<Option<AppError>>>` side channel, `remember`, the `map_err` swap in `append_to`.

Behaviour pinned: `ingest::interrupted_stream_fails_and_aborts` (code `InvalidRequest`, upload aborted), server `files::` append tests (append with a wrong `If-Match`, append of a blob-backed file), `ingest::`.

- [ ] **Step 1: Find the append test that proves a storage fault stays a storage error**

Run `grep -n "append" crates/mindmount-server/tests/it/*.rs | grep -i "fn \|blob\|fault\|unavailable"`. If a test already fails the blob read of a current file during append and asserts `Unavailable`, note it as the pin. If none does, add to `tests/it/ingest.rs` (the new test below pins the same rule at the `ingest` level, which is where the rule now lives).

- [ ] **Step 2: Tests** (`tests/it/ingest.rs`)

```rust
fn chunks(data: &[u8], size: usize)
    -> impl futures::Stream<Item = Result<Bytes, AppError>> + Unpin
{ /* same body; the item type is AppError */ }

#[tokio::test]
async fn interrupted_stream_fails_and_aborts() {
    // before: Err(std::io::Error::other("connection reset"))
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::invalid_request("upload interrupted: connection reset")),
    ]);
    // the rest unchanged: code InvalidRequest, upload aborted
}

/// A fault of the source that is not the client's (the current content of an append)
/// reaches the caller as it is, not as a 400.
#[tokio::test]
async fn a_storage_error_in_the_stream_passes_through_unchanged() {
    let store = RecordingStore::new();
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(AppError::unavailable("object storage unavailable")),
    ]);
    let error = ingest(body, &store, tenant(), &limits(100, 1 << 20), None, &slots)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert_upload_aborted(&store);
}
```
(`tenant()` stands for `TenantId::new_v4()`, as N3 left the file; import `mindmount_server::error::AppError`.) Run `cargo test -p mindmount-server --test it -- ingest::`. Expected: fails to compile (the stream item type).

- [ ] **Step 3: `ingest.rs`**

```rust
// before
fn interrupted(error: impl Display) -> AppError { AppError::invalid_request(format!("upload interrupted: {error}")) }
pub async fn ingest<S, E>(mut body: S, ...) -> AppResult<Ingested>
where S: Stream<Item = Result<Bytes, E>> + Unpin, E: Display,
{ ... let chunk = chunk.map_err(interrupted)?; ... }
async fn pump<S, E>(...) where S: Stream<Item = Result<Bytes, E>> + Unpin, E: Display
{ ... let chunk = chunk.map_err(interrupted)?; ... }
// after
/// A body that broke off mid-upload is the client's fault. A caller maps its client body
/// stream with this; a stream with another source yields that source's own `AppError`.
pub(crate) fn interrupted(error: impl Display) -> AppError { AppError::invalid_request(format!("upload interrupted: {error}")) }
pub async fn ingest<S>(mut body: S, ...) -> AppResult<Ingested>
where S: Stream<Item = AppResult<Bytes>> + Unpin,
{ ... let chunk = chunk?; ... }
async fn pump<S>(...) where S: Stream<Item = AppResult<Bytes>> + Unpin
{ ... let chunk = chunk?; ... }
```
`edit.rs`: `futures::stream::once(async move { Ok::<_, Infallible>(Bytes::from(edited)) })` becomes `Ok::<_, AppError>(..)`; drop the `Infallible` import if unused.

- [ ] **Step 4: `api/files.rs`**

```rust
// before
async fn ingest_and_commit<S, E>(..., content: S, ...) -> AppResult<Response>
where S: Stream<Item = Result<Bytes, E>> + Unpin, E: Display,
// after
async fn ingest_and_commit<S>(..., content: S, ...) -> AppResult<Response>
where S: Stream<Item = AppResult<Bytes>> + Unpin,
```
`put_file`: `let content = Box::pin(body.into_data_stream());` becomes `let content = Box::pin(body.into_data_stream().map_err(interrupted));` (import `crate::ingest::interrupted`; `TryStreamExt` is already imported for `.map_err` on streams).

```rust
// before
fn current_content_stream(state: &AppState, content: Stored, failure: Arc<Mutex<Option<AppError>>>) -> BoxStream<'static, Result<Bytes, String>> {
    let remember = move |error: AppError| { let message = error.to_string(); *failure.lock()... = Some(error); message };
    match content {
        Stored::Inline(text) => stream::once(async move { Ok(Bytes::from(text)) }).boxed(),
        Stored::Blob(key) => { ... .flatten().map_err(remember).boxed() }
    }
}
// after
/// Streams the current content. A failed read is the storage's `AppError`, so `ingest`
/// reports it as it is, not as an interrupted upload.
fn current_content_stream(state: &AppState, content: Stored) -> BoxStream<'static, AppResult<Bytes>> {
    match content {
        Stored::Inline(text) => stream::once(async move { Ok(Bytes::from(text)) }).boxed(),
        Stored::Blob(key) => {
            let blobs = state.blobs.clone();
            stream::once(async move {
                match blobs.get(&key, None).await.map_err(AppError::from) {
                    Ok(object) => object.map_err(AppError::from).boxed(),
                    Err(error) => stream::once(async move { Err(error) }).boxed(),
                }
            })
            .flatten()
            .boxed()
        }
    }
}
```
`append_to`:

```rust
// before
let current_failure = Arc::new(Mutex::new(None));
let head = current_content_stream(state, current, current_failure.clone());
let tail = suffix.into_data_stream().map_err(|error| error.to_string());
let content = Box::pin(head.chain(tail));
let fields = WriteFields::for_append(base);
ingest_and_commit(state, op, path, content, fields).await.map_err(|error| { ...current_failure... current_error.unwrap_or(error) })
// after
let head = current_content_stream(state, current);
let tail = suffix.into_data_stream().map_err(interrupted);
let content = Box::pin(head.chain(tail));
let fields = WriteFields::for_append(base);
ingest_and_commit(state, op, path, content, fields).await
```
Remove now-unused imports (`Arc`, `Mutex`, `PoisonError` if nothing else uses them; `Display` in `files.rs`).

- [ ] **Step 5: Run**

`cargo test -p mindmount-server --test it -- ingest:: files::`. Grep that must return nothing: `grep -n "current_failure\|PoisonError\|E: Display" crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/ingest.rs`. Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/ingest.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/store/edit.rs crates/mindmount-server/tests/it/ingest.rs
git commit -m "refactor(server): ingest streams AppError, so append needs no side channel for storage faults

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T8: one checked conversion for stored sizes and counts (R-server-api-13, R-server-store-17)

**Files:**
- Modify: `crates/mindmount-server/src/store/node.rs` (new `NodeRow::size`), `store/history.rs` (`SnapshotRow::size`), `store/mod.rs` (`sql_count`)
- Modify: `crates/mindmount-server/src/api/files.rs` (`:308`, `:324`, `:676`), `store/files.rs:44`
- Modify: `store/listing.rs:84,93`, `store/search/mod.rs:147`, `store/search/glob.rs:20,112,122`, `store/search/grep.rs:27,333,343`, `store/batch/read.rs:22,468,475`, `store/batch/write.rs:176`, `jobs.rs:126`, `store/locking.rs:109`

**Interfaces:**
- Produces: `NodeRow::size(&self) -> u64`; `SnapshotRow::size(&self) -> u64`; `pub(crate) fn sql_count(count: usize) -> i64` in `store/mod.rs` (Ruling 6). Page constants `SCAN_PAGE`, `GREP_PAGE`, `PREFIX_PAGE` become `usize`.
- Left alone on purpose: `history.rs:457` (`u64::try_from(snapshot.size_bytes).map_err(..internal)`: already checked and stricter), and `usize`-to-`u64` widenings (`rows.len() as u64`, `content.len() as u64`): they cannot lose a value.

Behaviour pinned: server `files::` (range reads, size headers, append oversize), `search::`, `listing::`/`list` pagination, `batch::`, `jobs::`, `moves::`, `history::` restore. No new test: the conversions are identity for every value the database holds; the edit test `files::edit_of_a_blob_above_the_limit_is_rejected` (find the exact name with `grep -n "cannot be edited\|edit_blob_max" crates/mindmount-server/tests/it/*.rs`) covers `store/files.rs:44`.

- [ ] **Step 1: Run the pins** `cargo test -p mindmount-server --test it -- files:: search:: list:: batch:: jobs::`. Expected: pass.

- [ ] **Step 2: The helpers**

```rust
// store/node.rs
impl NodeRow {
    /// The recorded size in bytes. A file's size is written from an unsigned length that fits
    /// an `i64`, so it is never negative; `0` is for links and anchors, which have none.
    pub fn size(&self) -> u64 {
        self.size_bytes.map_or(0, |bytes| u64::try_from(bytes).unwrap_or(0))
    }
}
// store/history.rs
impl SnapshotRow {
    /// The size the snapshot recorded; never negative (see `NodeRow::size`).
    pub fn size(&self) -> u64 {
        u64::try_from(self.size_bytes).unwrap_or(0)
    }
}
// store/mod.rs
/// A count as the database takes it, for a `LIMIT`, a bound or a page-size comparison.
/// Saturates: a `Vec` length cannot reach `i64::MAX`, and a limit that high means no limit.
pub(crate) fn sql_count(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}
```

- [ ] **Step 3: Sites, before to after**

```rust
// api/files.rs from_node / from_snapshot / append_to
recorded_size: node.size_bytes.unwrap_or(0) as u64,                      // before
recorded_size: node.size(),                                              // after
recorded_size: snapshot.size_bytes as u64,                               // before
recorded_size: snapshot.size(),                                          // after
let current_size = u64::try_from(node.size_bytes.unwrap_or(0)).unwrap_or(0);   // before
let current_size = node.size();                                          // after
// store/files.rs:44
if node.size_bytes.unwrap_or(0) as u64 > max_blob_bytes {                // before
if node.size() > max_blob_bytes {                                        // after
// store/listing.rs
let max_steps = (2 * limit + 2) as i64;  .bind((limit + 1) as i64)       // before
let max_steps = sql_count(2 * limit + 2);  .bind(sql_count(limit + 1))   // after
// store/search/mod.rs:147
.bind(limits.search.search_max_scopes.saturating_add(1) as i64)          // before
.bind(sql_count(limits.search.search_max_scopes.saturating_add(1)))      // after
// glob.rs, grep.rs, batch/read.rs: page constants
const SCAN_PAGE: i64 = 1_000;   .bind(SCAN_PAGE)   page.len() as i64 == SCAN_PAGE     // before
const SCAN_PAGE: usize = 1_000; .bind(sql_count(SCAN_PAGE))   page.len() == SCAN_PAGE // after
// same for GREP_PAGE (32) in grep.rs:27,333,343 and PREFIX_PAGE (200) in batch/read.rs:22,468,475
// store/batch/write.rs:176 (Prepared::size)
self.item.content.len() as i64                                           // before
sql_count(self.item.content.len())                                       // after
// jobs.rs:126
.bind(SWEEP_BATCH as i64)                                                // before
.bind(sql_count(SWEEP_BATCH))                                            // after
// store/locking.rs:109
RESOLVE_RETRY_BASE_DELAY * 2u32.pow(retry as u32)                        // before
RESOLVE_RETRY_BASE_DELAY * 2u32.saturating_pow(u32::try_from(retry).unwrap_or(u32::MAX))  // after
```
(`saturating_pow` keeps `Duration * u32` from overflowing for a huge `retry`; the retry loop is bounded by `RESOLVE_ATTEMPTS`, so the value is unchanged.) Import `use super::sql_count;` or `crate::store::sql_count` per file.

- [ ] **Step 4: Run**

Same filter as Step 1 plus `cargo test -p mindmount-server --lib`. Grep that must return nothing: `grep -rnE "size_bytes(\.unwrap_or\(0\))? as u64|\) as i64|len\(\) as i64|\bas i64\b" crates/mindmount-server/src`. Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/mod.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/store/files.rs crates/mindmount-server/src/store/listing.rs crates/mindmount-server/src/store/search/mod.rs crates/mindmount-server/src/store/search/glob.rs crates/mindmount-server/src/store/search/grep.rs crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/jobs.rs crates/mindmount-server/src/store/locking.rs
git commit -m "refactor(server): checked conversions for sizes, limits and page sizes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T9: inline reads move their text instead of copying it (R-server-api-12)

**Files:**
- Modify: `crates/mindmount-server/src/api/files.rs` (`file_headers` `:439-470`, `inline_body` `:476-483`, `body_response` `:486-505`)

**Interfaces:**
- Produces: `fn inline_body(text: String, range: Option<ByteRange>) -> bytes::Bytes`; `body_response(state, mut content: FileContent)`; `file_headers` borrows its strings. No signature change outside the file.

Behaviour pinned: server `files::` (inline GET, range GET, HEAD, conditional GET, snapshot reads), `client_routes::`.

- [ ] **Step 1: Run the pins** `cargo test -p mindmount-server --test it -- files:: client_routes::`. Expected: pass.

- [ ] **Step 2: `inline_body` and `body_response`**

```rust
// before
fn inline_body(text: &str, range: Option<ByteRange>) -> bytes::Bytes {
    let bytes = bytes::Bytes::copy_from_slice(text.as_bytes());
    match range { Some(range) => bytes.slice(range.start as usize..range.end_exclusive as usize), None => bytes }
}
async fn body_response(state: &AppState, content: FileContent) -> AppResult<Response> {
    ...
    let mut response = match &content.payload {
        Payload::Redirect(url) => return redirect_response(url),
        Payload::Inline(text) => (status, inline_body(text, content.range)).into_response(),
        Payload::Blob(key) => (status, Body::from_stream(state.blobs.get(key, content.range).await?)).into_response(),
        Payload::Headers => status.into_response(),
    };
    file_headers(&mut response, &content);
// after
/// `byte_range` clamps to `size`, which for inline content is the text's own length, so
/// the slice is always in bounds. The text is moved into the body, not copied.
fn inline_body(text: String, range: Option<ByteRange>) -> bytes::Bytes {
    let bytes = bytes::Bytes::from(text);
    match range { Some(range) => bytes.slice(range.start as usize..range.end_exclusive as usize), None => bytes }
}
async fn body_response(state: &AppState, mut content: FileContent) -> AppResult<Response> {
    ...
    // `file_headers` reads no payload, so the payload can be taken out and consumed.
    let mut response = match std::mem::replace(&mut content.payload, Payload::Headers) {
        Payload::Redirect(url) => return redirect_response(&url),
        Payload::Inline(text) => (status, inline_body(text, content.range)).into_response(),
        Payload::Blob(key) => (status, Body::from_stream(state.blobs.get(&key, content.range).await?)).into_response(),
        Payload::Headers => status.into_response(),
    };
    file_headers(&mut response, &content);
```

- [ ] **Step 3: `file_headers` borrows**

```rust
// before
let set = |headers: &mut HeaderMap, name: header::HeaderName, value: String| {
    if let Ok(value) = HeaderValue::from_str(&value) { headers.insert(name, value); }
};
set(headers, header::ETAG, content.etag.clone());
set(headers, header::CONTENT_TYPE, content.node.media_type.clone().unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_owned()));
set(headers, header::ACCEPT_RANGES, "bytes".to_owned());
set(headers, header::CONTENT_LENGTH, (range.end_exclusive - range.start).to_string());
// after
let set = |headers: &mut HeaderMap, name: header::HeaderName, value: &str| {
    if let Ok(value) = HeaderValue::from_str(value) { headers.insert(name, value); }
};
set(headers, header::ETAG, content.etag.as_str());
set(headers, header::CONTENT_TYPE, content.node.media_type.as_deref().unwrap_or(DEFAULT_MEDIA_TYPE));
set(headers, header::ACCEPT_RANGES, "bytes");
set(headers, header::CONTENT_LENGTH, &(range.end_exclusive - range.start).to_string());
```
(the `CONTENT_RANGE` and `None => size.to_string()` arms get `&format!(..)` / `&size.to_string()` the same way; `content.etag` is an `ETag` since N6.) Hot path claim is checked by reading, not benchmarked: the removed copy is the `Bytes::copy_from_slice` of up to `max_inline_text_setting` bytes per inline GET. If section O added a request-level test of response headers, it covers the header values.

- [ ] **Step 4: Run** `cargo test -p mindmount-server --test it -- files:: client_routes::`; `cargo test -p mindmount-server --test bench`: not needed (no change to request counts). Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/api/files.rs
git commit -m "refactor(server): inline reads move their text into the body

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T10: no panicking lookups, no wildcard arms (R-server-store-16, R-server-store-08)

**Files:**
- Modify: `crates/mindmount-server/src/store/batch/write.rs` (`:309-316`, `:344-353`, `:455-505`)
- Modify: `crates/mindmount-server/src/store/search/mod.rs` (`to_relative` `:286-298`, tests `:340-350`), `search/glob.rs:124`, `search/grep.rs:345`, `search/grep.rs:287-300`
- Modify: `crates/mindmount-server/src/store/batch/read.rs` (`:101-115`)

**Interfaces:**
- Consumes: N's `NodeId`, `ChangeId` (the map keys in `batch/write.rs`).
- Produces: `fn to_relative(physical: &str, scope: &SearchScope, base: &str) -> AppResult<String>`; `GrepRun::emit_file` with a private `record_file_hit(&mut self, query: &GrepQuery, path: &FsPath, count: Option<u64>) -> AppResult<bool>`.

Behaviour pinned: `search::tests::to_relative_prefixes_the_scope_base` (unit; adapt to `.unwrap()`), server `search::` (glob and grep: files, count, lines, limit), `batch::` (write-batch, read-batch prefix paging).

- [ ] **Step 1: Run the pins** `cargo test -p mindmount-server --lib -- search::` and `cargo test -p mindmount-server --test it -- search:: batch::`. Expected: pass.

- [ ] **Step 2: Failing test** (`search/mod.rs` tests)

```rust
#[test]
fn to_relative_refuses_a_path_outside_its_scope() {
    assert!(to_relative("/other/c.md", &scope("/b", "/a/to-b"), "to-b").is_err());
}
```
Expected: compile error (returns `String`).

- [ ] **Step 3: `to_relative`**

```rust
// before
fn to_relative(physical: &str, scope: &SearchScope, base: &str) -> String {
    let suffix = if scope.physical.is_root() { &physical[1..] } else { &physical[scope.physical.as_str().len() + 1..] };
    if base.is_empty() { suffix.to_owned() } else { format!("{base}/{suffix}") }
}
// after
/// `physical` (a path inside `scope`) relative to the search root.
fn to_relative(physical: &str, scope: &SearchScope, base: &str) -> AppResult<String> {
    let suffix = physical
        .strip_prefix(scope.physical.child_prefix().as_str())
        .ok_or_else(|| AppError::internal("a scanned path lies outside its search scope"))?;
    Ok(if base.is_empty() { suffix.to_owned() } else { format!("{base}/{suffix}") })
}
```
(`child_prefix()` is `"/"` for the root and `"x/"` otherwise, so the strip is the old slice.) Callers: `glob.rs:124` and `grep.rs:345`: `let relative = to_relative(&physical, scope, &base)?;`. The existing assertions in `to_relative_prefixes_the_scope_base` get `.unwrap()`.

- [ ] **Step 4: `batch/write.rs` lookups**

```rust
// before (P4's text)
.map(|(p, id)| nodes[id].to_entry_after_change(&p.item.path))
.collect())
// after
.map(|(p, id)| Ok(batch_row(&nodes, id)?.to_entry_after_change(&p.item.path)))
.collect()
// helper, next to Prepared:
/// The row of a node this batch just wrote. A missing one is a database or RLS surprise: a 500, not a panic.
fn batch_row<'n>(nodes: &'n HashMap<NodeId, NodeRow>, id: &NodeId) -> AppResult<&'n NodeRow> {
    nodes.get(id).ok_or_else(|| AppError::internal("a batch node is missing after its write"))
}
```
```rust
// before (:344-353, write_nodes)
p.existing.unwrap_or_else(|| inserted[p.resolved.physical.as_str()])
// after
match p.existing {
    Some(id) => Ok(id),
    None => inserted.get(p.resolved.physical.as_str()).copied()
        .ok_or_else(|| AppError::internal("an inserted batch node has no id")),
}
// the closing `.collect()` becomes `.collect::<AppResult<Vec<_>>>()`; the function already returns AppResult<Vec<NodeId>>, so wrap: `prepared.iter().map(..).collect()`
```
```rust
// before (record_batch, :455-505)
nodes[id].carrier_id             // twice (N7's name)
change_ids[id]
// after
batch_row(nodes, id)?.carrier_id    // inside the `records` map: collect into AppResult<Vec<ChangeRecord>> with `.collect::<AppResult<Vec<_>>>()?`
*change_ids.get(id).ok_or_else(|| AppError::internal("a batch change has no id"))?
```
(`record_batch` returns `AppResult<()>`, so `?` works at both sites; `ChangeRecord::content(..)` calls stay as they are inside `Ok(..)`.)

- [ ] **Step 5: Explicit match arms (R-server-store-08)**

```rust
// search/grep.rs, before (:278-300): `GrepOutput::Files | GrepOutput::Count => { ... let count = match query.output { GrepOutput::Count => matching.count(), _ => usize::from(matching.next().is_some()) }; ... }`
// after: split the outer arm so no inner wildcard is needed
GrepOutput::Files => {
    if !content.lines().any(|line| query.regex.is_match(line)) {
        return Ok(true);
    }
    self.record_file_hit(query, path, None)
}
GrepOutput::Count => {
    let count = content.lines().filter(|line| query.regex.is_match(line)).count();
    if count == 0 {
        return Ok(true);
    }
    self.record_file_hit(query, path, Some(count as u64))
}
// in `impl GrepRun`:
/// Adds `path` as a matching file. False once the limit is reached with matches left over,
/// or the response budget is spent.
fn record_file_hit(&mut self, query: &GrepQuery, path: &FsPath, count: Option<u64>) -> AppResult<bool> {
    if self.hits == query.limit {
        return Ok(self.stop(TruncatedReason::Limit));
    }
    self.hits += 1;
    self.push(GrepLine::File { path: path.clone(), count })
}
```
(`count as u64` is a `usize` widening.)

```rust
// batch/read.rs, before
        (ReadBatchTarget::Prefix(_), false) => match last_item_path(&lines) { ... },
        _ => None,
// after
        (ReadBatchTarget::Prefix(_), false) => match last_item_path(&lines) { ... },
        (ReadBatchTarget::Prefix(_), true) | (ReadBatchTarget::Paths(_), _) => None,
```

- [ ] **Step 6: Run** the Step 1 commands. Greps that must return nothing: `grep -nE "nodes\[|inserted\[|change_ids\[" crates/mindmount-server/src/store/batch/write.rs`; `grep -nE "^\s*_ =>" crates/mindmount-server/src/store/search/grep.rs crates/mindmount-server/src/store/batch/read.rs`. Gates: `fmt`, `clippy`, `cargo test --workspace`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/search/mod.rs crates/mindmount-server/src/store/search/glob.rs crates/mindmount-server/src/store/search/grep.rs
git commit -m "refactor(server): a missing batch row is a 500, not a panic; no wildcard arms over owned enums

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T11: `Client::new` and `with_config` return an error (R-client-cli-04)

**Files:**
- Modify: `crates/mindmount-client/src/error.rs`, `src/transport.rs` (`:168-195`, test `:440`)
- Modify: `crates/mindmount-cli/src/commands/mod.rs` (`Connection::client` `:68-70`), `crates/mindmount-cli/src/main.rs` (P7's `respond`), `crates/mindmount-cli/src/mount.rs` (`run_blocking`, the `Client::new` line)
- Modify: `crates/mindmount-mount/src/errno.rs` (`errno_for`)
- Modify (callers): `crates/mindmount-testkit/src/lib.rs:239-247`, `crates/mindmount-server/tests/it/client_routes.rs:17,22`, `tests/it/client.rs` (about 15 calls), `crates/mindmount-mount/tests/it/remote.rs:43`, `crates/mindmount-mount/src/test_support.rs:23`, `crates/mindmount-mount/tests/common/mod.rs` (`:131`, `:326`)

**Interfaces:**
- Produces: `Client::new(base_url: impl Into<String>, auth: Auth) -> Result<Self>`; `Client::with_config(base_url, auth, config) -> Result<Self>`; `ClientError::Build(#[source] reqwest::Error)` (`#[error("cannot build the HTTP client: {0}")]`); `Connection::client(&self) -> anyhow::Result<Client>`; P7's `respond` in `main.rs` prints a client that fails to build like any API error.

Behaviour pinned by existing tests: every server `client::`/`client_routes::` test (they build clients), CLI `commands::` tests, mount `remote::`.

- [ ] **Step 1: Failing test** (`transport.rs` tests): a builder failure is an `Err`, not a panic. The reqwest builder fails on an unusable setting that `ClientConfig` can reach; the portable check is the constructor's type:

```rust
#[test]
fn building_a_client_returns_a_result() {
    let built: Result<Client> = Client::new("http://x", Auth::Bearer("t".into()));
    assert!(built.is_ok());
}
```
Run `cargo test -p mindmount-client -- building_a_client` Expected: compile error (`Client` is not a `Result`).

- [ ] **Step 2: Client**

```rust
// error.rs, new variant after `Http`
    /// The HTTP client could not be built, for example because the system has no CA certificates.
    #[error("cannot build the HTTP client: {0}")]
    Build(#[source] reqwest::Error),
// transport.rs before
pub fn new(base_url: impl Into<String>, auth: Auth) -> Self { Self::with_config(base_url, auth, ClientConfig::default()) }
pub fn with_config(...) -> Self {
    let http = reqwest::Client::builder().connect_timeout(config.connect_timeout).build()
        .expect("the HTTP client builds with default TLS settings");
    ...
    Self { http, base_url: .., auth, token_file, config }
}
// after
pub fn new(base_url: impl Into<String>, auth: Auth) -> Result<Self> { Self::with_config(base_url, auth, ClientConfig::default()) }
pub fn with_config(...) -> Result<Self> {
    let http = reqwest::Client::builder().connect_timeout(config.connect_timeout).build()
        .map_err(ClientError::Build)?;
    ...
    Ok(Self { http, base_url: .., auth, token_file, config })
}
```
The `is_transient` match's `Err(_) => false` already covers `Build`. `transport.rs:440` test: `Client::new("http://x", auth).unwrap().request(..)`.

- [ ] **Step 3: Callers**

`errno.rs` `errno_for` (M1 left this arm as it is): `ClientError::Http(_) | ClientError::Build(_) | ClientError::Decode(_) | ClientError::MissingHeader(_) => Errno::EIO,` (a `Build` error cannot reach a mounted filesystem call, but the match stays exhaustive).
`commands/mod.rs`:

```rust
// before
pub fn client(&self) -> Client { Client::new(self.server.clone(), self.auth()) }
// after
pub fn client(&self) -> anyhow::Result<Client> {
    Client::new(self.server.clone(), self.auth()).context("building the HTTP client")
}
```
(`use anyhow::Context;`.) `main.rs`: since P7, `respond` is the one place an API command builds its client. Before → after:

```rust
    let printer = Printer::new(json);
    match command.respond(&connection.client(), &printer).await {
```
```rust
    let printer = Printer::new(json);
    let outcome = match connection.client() {
        Ok(client) => command.respond(&client, &printer).await,
        Err(error) => Err(error),
    };
    match outcome {
```
(the arms after it do not change, so a build failure prints through `printer.error`.) `mount.rs` `run_blocking`: `let client = Client::new(connection.server.clone(), auth(connection, &args)).context("building the HTTP client")?;`.
Test and testkit callers: append `.expect("the HTTP client builds")` in the testkit's two helpers (`client`, `client_as`), and `.unwrap()` in `client_routes.rs`, `client.rs`, `remote.rs`, the mount's `src/test_support.rs` and `tests/common/mod.rs`. List them with `grep -rn "Client::new(\|Client::with_config(" crates --include=*.rs | grep -v "reqwest::Client\|fn new\|fn with_config\|aws_sdk"` and add the suffix at each; a multi-line call gets it after the closing paren.

- [ ] **Step 4: Check whether this is the "No CA certificates were loaded" panic**

On a Linux container without `ca-certificates` (throwaway compose project, rule: no shared DB), run the built `mindmount file ls /` and read the output. If it prints `error: building the HTTP client: ...` the known mount panic (CLAUDE.md Gotchas, open-bugs X-4) is fixed for the CLI and mount: update the CLAUDE.md gotcha to "now an error: ..." and the X-4 row in `docs/specs/2026-11-08-mindmount-open-bugs.md` (untracked; do not `git add` it). If it still panics, the panic is inside reqwest's TLS init at request time: leave both documents alone and say so in the PR text.

- [ ] **Step 5: Run**

`cargo test -p mindmount-client`, `cargo test -p mindmount-server --test it -- client:: client_routes::`, `cargo test -p mindmount-mount`, `cargo test -p mindmount-cli`. Grep that must return nothing: `grep -rn "builds with default TLS" crates`. Gates: `fmt`, `clippy`, `cargo test --workspace`; `docker/dev/linux-check.sh`.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-client/src/error.rs crates/mindmount-client/src/transport.rs crates/mindmount-cli/src/commands/mod.rs crates/mindmount-cli/src/main.rs crates/mindmount-cli/src/mount.rs crates/mindmount-mount/src/errno.rs crates/mindmount-mount/src/test_support.rs crates/mindmount-mount/tests/common/mod.rs crates/mindmount-mount/tests/it/remote.rs crates/mindmount-testkit/src/lib.rs crates/mindmount-server/tests/it/client_routes.rs crates/mindmount-server/tests/it/client.rs
# and CLAUDE.md if Step 4 updated the gotcha
git commit -m "refactor(client): Client::new and with_config return an error instead of panicking

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T12: `ClientError::Decode` names what failed to decode (R-client-cli-08)

**Files:**
- Modify: `crates/mindmount-client/src/error.rs:15-17`, `src/transport.rs` (`json` `:363`, `parse_ndjson` `:388-395`, test `:405-415`)
- Modify: `crates/mindmount-mount/src/errno.rs` (`errno_for`)

**Interfaces:**
- Produces: `ClientError::Decode { what: &'static str, source: serde_json::Error }` (Ruling 4), `#[error("cannot decode the response as {what}: {source}")]`.

Behaviour pinned: `transport::tests::a_malformed_ndjson_line_is_a_decode_error` (adapted), `errno::` mapping tests (`Decode` maps to `EIO`).

- [ ] **Step 1: Adapt the test first** (it fails to compile until Step 2):

```rust
#[test]
fn a_malformed_ndjson_line_is_a_decode_error_naming_the_type() {
    let parsed = parse_ndjson::<GrepLine>("{\"kind\":\n");
    assert!(matches!(parsed, Err(ClientError::Decode { .. })), "{parsed:?}");
    let error = parsed.unwrap_err();
    assert!(error.to_string().contains("cannot decode the response as"), "{error}");
    assert!(error.to_string().contains("GrepLine"), "{error}");
    assert_eq!(error.code(), None);
}

#[test]
fn a_body_that_is_not_json_is_not_called_ndjson() {
    let decoded = serde_json::from_slice::<u32>(b"<html>").map_err(decode_error::<u32>);
    assert!(!decoded.unwrap_err().to_string().contains("NDJSON"));
}
```
Run `cargo test -p mindmount-client -- decode` Expected: fails to compile.

- [ ] **Step 2: Change**

```rust
// error.rs before
    /// A line of a streamed (NDJSON) response that is not the expected JSON.
    #[error("malformed NDJSON line: {0}")]
    Decode(#[source] serde_json::Error),
// after
    /// A response body, or one line of an NDJSON body, that is not the JSON the call expects:
    /// `what` is the Rust type it was read as.
    #[error("cannot decode the response as {what}: {source}")]
    Decode { what: &'static str, #[source] source: serde_json::Error },
// transport.rs
pub(crate) fn decode_error<T>(source: serde_json::Error) -> ClientError {
    ClientError::Decode { what: std::any::type_name::<T>(), source }
}
// before
serde_json::from_slice(&answer.body).map_err(ClientError::Decode)
.map(|line| serde_json::from_str(line).map_err(ClientError::Decode))
// after
serde_json::from_slice(&answer.body).map_err(decode_error::<T>)
.map(|line| serde_json::from_str(line).map_err(decode_error::<T>))
```
`errno.rs` `errno_for`: `ClientError::Decode(_)` (next to T11's `Build(_)`) becomes `ClientError::Decode { .. }`.

- [ ] **Step 3: Run** `cargo test -p mindmount-client`, `cargo test -p mindmount-mount --lib -- errno`, `cargo test -p mindmount-cli`. Gates: `fmt`, `clippy`, `cargo test --workspace`; `docker/dev/linux-check.sh` (CLI prints `{error:#}`).

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-client/src/error.rs crates/mindmount-client/src/transport.rs crates/mindmount-mount/src/errno.rs
git commit -m "refactor(client): a decode error says what it tried to decode

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T13: CLI local commands name what failed (R-client-cli-05, PR #3 item 4)

**Files:**
- Modify: `crates/mindmount-cli/src/commands/token.rs:51-56`, `commands/migrate.rs:22-25`, `src/lifecycle.rs` (`:51-67` the two `.build()?`, `:69-76` `send().await?`), `commands/keys.rs:56-65` (`write_key`)

**Interfaces:** none new. Errors print through `run_local`'s `Error: {error:?}` chain (`caused by`), as they do for the contexts PR #3 added.

Behaviour pinned: none exercises these failures. Add one test per site that can run without a database or S3:

- [ ] **Step 1: Failing tests**

`token.rs` (unit, `commands/token.rs` tests):

```rust
#[tokio::test]
async fn a_missing_key_file_is_named_in_the_error() {
    let command = TokenCommand::Mint { args: MintArgs::for_test("/no/such/issuer.key") };
    let error = command.run().await.unwrap_err();
    assert!(format!("{error:#}").contains("/no/such/issuer.key"), "{error:#}");
}
```
(`MintArgs::for_test`: construct through `Cli::try_parse_from(["mindmount","token","mint","--key", path, "--tenant","t","--sub","s"])` as the existing tests do, and take `args` from the parsed command; no new constructor in production code.)

`keys.rs` (unit):

```rust
#[test]
fn a_failed_write_names_the_key_file() {
    let error = write_key(Path::new("/dev/full"), "pem", 0o600, true).unwrap_err();
    assert!(format!("{error:#}").contains("/dev/full"), "{error:#}");
}
```
(`/dev/full` opens for writing and fails every write with `ENOSPC`; on macOS the host test is skipped by `#[cfg(target_os = "linux")]`, and it runs in `linux-check.sh`.) The permission call on `/dev/full` fails before the write for a non-owner; the assertion holds for either, because both get the path in their context.
Run: `cargo test -p mindmount-cli -- a_missing_key_file a_failed_write`. Expected: both fail (no path in the message).

- [ ] **Step 2: Contexts**

```rust
// token.rs before
println!("{}", mint_token(&std::fs::read_to_string(args.key)?, &request)?);
// after (args.key is moved today: read it first)
let key = std::fs::read_to_string(&args.key)
    .with_context(|| format!("reading the signing key {}", args.key.display()))?;
println!("{}", mint_token(&key, &request)?);
// migrate.rs before
let pool = sqlx::PgPool::connect(&self.database_url).await?;
mindmount_server::db::MIGRATOR.run(&pool).await?;
// after (never put `database_url` in a context: it holds the password)
let pool = sqlx::PgPool::connect(&self.database_url)
    .await
    .context("connecting to the migration database")?;
mindmount_server::db::MIGRATOR.run(&pool).await.context("applying migrations")?;
// lifecycle.rs
.build()?                                    // the rule: .context("building the lifecycle rule")?
.build()?                                    // the configuration: .context("building the lifecycle configuration")?
.send().await?;                              // .await.context("putting the bucket's lifecycle rules")?;
// keys.rs write_key before
file.set_permissions(Permissions::from_mode(mode))?;
file.write_all(pem.as_bytes())?;
// after
file.set_permissions(Permissions::from_mode(mode))
    .with_context(|| format!("setting permissions on {}", path.display()))?;
file.write_all(pem.as_bytes())
    .with_context(|| format!("writing {}", path.display()))?;
```
(`use anyhow::Context;` in `token.rs`, `migrate.rs`, `lifecycle.rs`.)

- [ ] **Step 3: Run** `cargo test -p mindmount-cli`; gates: `fmt`, `clippy`, `cargo test --workspace`; `docker/dev/linux-check.sh`. Check by hand that no context interpolates `database_url`: `grep -n "database_url" crates/mindmount-cli/src/commands/migrate.rs` shows only the `connect(&self.database_url)` argument.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-cli/src/commands/token.rs crates/mindmount-cli/src/commands/migrate.rs crates/mindmount-cli/src/lifecycle.rs crates/mindmount-cli/src/commands/keys.rs
git commit -m "refactor(cli): local commands say which file or step failed

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T14: the tenant setting keys are named once (R-client-cli-19)

**Files:**
- Modify: `crates/mindmount-cli/src/commands/settings.rs` (parser `:45-60`, tests `:98-117`), `commands/admin.rs` (`Text for TenantSettings` `:224-243`)

**Interfaces:**
- Produces in `settings.rs`: `pub enum SettingKey { InlineTextMaxBytes, SnapshotRetentionDays, SnapshotKeepLast }` with `pub const ALL: [Self; 3]`, `pub fn as_str(self) -> &'static str`, `pub fn from_name(name: &str) -> Option<Self>`, `pub fn read(self, settings: &TenantSettings) -> Option<String>` (the override's value, `None` when unset). `SettingAssignment` and `DEFAULT_VALUE` keep their shape.

Behaviour pinned: `settings::tests::unknown_keys_and_bad_values_are_rejected` (exact messages, unchanged), `a_set_changes_only_its_key`, `default_clears_an_override`, `admin::tests::admin_commands_keep_their_json_contract`, and a text test of `settings get` if one exists (`grep -n "snapshot_keep_last" crates/mindmount-cli/src/commands/*.rs`); if none prints the text form, add:

- [ ] **Step 1: Pin the text form** (`admin.rs` tests)

```rust
#[test]
fn settings_get_lists_the_three_keys_in_order() {
    let settings = TenantSettings { inline_text_max_bytes: Some(1024), snapshot_retention_days: None, snapshot_keep_last: Some(5) };
    assert_eq!(
        crate::output::tests::printed(false, &settings),
        "inline_text_max_bytes\t1024\nsnapshot_retention_days\tdefault\nsnapshot_keep_last\t5\n"
    );
}
```
Run `cargo test -p mindmount-cli -- settings_get_lists`. Expected: pass on today's code.

- [ ] **Step 2: The key type** (`settings.rs`)

```rust
/// The tenant settings a client can set. The names are the JSON keys of `TenantSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKey {
    InlineTextMaxBytes,
    SnapshotRetentionDays,
    SnapshotKeepLast,
}

impl SettingKey {
    pub const ALL: [Self; 3] = [Self::InlineTextMaxBytes, Self::SnapshotRetentionDays, Self::SnapshotKeepLast];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InlineTextMaxBytes => "inline_text_max_bytes",
            Self::SnapshotRetentionDays => "snapshot_retention_days",
            Self::SnapshotKeepLast => "snapshot_keep_last",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == name)
    }

    /// The override's value, or `None` when the server default applies.
    pub fn read(self, settings: &TenantSettings) -> Option<String> {
        match self {
            Self::InlineTextMaxBytes => settings.inline_text_max_bytes.map(|v| v.to_string()),
            Self::SnapshotRetentionDays => settings.snapshot_retention_days.map(|v| v.to_string()),
            Self::SnapshotKeepLast => settings.snapshot_keep_last.map(|v| v.to_string()),
        }
    }
}
```
Parser:

```rust
// before
match key {
    "inline_text_max_bytes" => Ok(Self::InlineTextMaxBytes(value(key, raw_value)?)),
    "snapshot_retention_days" => Ok(Self::SnapshotRetentionDays(value(key, raw_value)?)),
    "snapshot_keep_last" => Ok(Self::SnapshotKeepLast(value(key, raw_value)?)),
    _ => Err(format!("unknown setting {key:?}; known: inline_text_max_bytes, snapshot_retention_days, snapshot_keep_last")),
}
// after
let known = || SettingKey::ALL.map(SettingKey::as_str).join(", ");
let setting = SettingKey::from_name(key)
    .ok_or_else(|| format!("unknown setting {key:?}; known: {}", known()))?;
match setting {
    SettingKey::InlineTextMaxBytes => Ok(Self::InlineTextMaxBytes(value(key, raw_value)?)),
    SettingKey::SnapshotRetentionDays => Ok(Self::SnapshotRetentionDays(value(key, raw_value)?)),
    SettingKey::SnapshotKeepLast => Ok(Self::SnapshotKeepLast(value(key, raw_value)?)),
}
```
(The old message wrapped after `known: inline_text_max_bytes, ` with a source-line continuation; the rendered text is identical: `inline_text_max_bytes, snapshot_retention_days, snapshot_keep_last`.) The `match setting` has no wildcard, so a fourth key does not compile until it is handled here and in `SettingKey`.
Printer (`admin.rs`):

```rust
// before: three writeln! calls, each with a hand-typed key and a `shown` closure
// after
fn text(&self, out: &mut dyn Write) -> io::Result<()> {
    for key in SettingKey::ALL {
        let shown = key.read(self).unwrap_or_else(|| DEFAULT_VALUE.into());
        writeln!(out, "{}\t{shown}", key.as_str())?;
    }
    Ok(())
}
```
(import `SettingKey` next to `DEFAULT_VALUE, SettingAssignment`.)

- [ ] **Step 3: Run** `cargo test -p mindmount-cli`. Grep that must return one file: `grep -rln "snapshot_retention_days" crates/mindmount-cli/src` lists `settings.rs` and `admin.rs` (tests only in `admin.rs`: the JSON fixture). Gates: `fmt`, `clippy`, `cargo test --workspace`; `docker/dev/linux-check.sh`.

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-cli/src/commands/settings.rs crates/mindmount-cli/src/commands/admin.rs
git commit -m "refactor(cli): one SettingKey type for the tenant setting names

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task T15: CLI arguments are parsed into their types (R-client-cli-13)

**Files:**
- Modify: `crates/mindmount-cli/src/commands/files.rs` (`Put` `:31-32`, its arm `:118-128`), `commands/mod.rs` (`STDIN_MARKER`), `commands/token.rs` (`MintArgs.paths` `:33-34`, `run` `:41-56`), `commands/admin.rs` (`Ln` `:22-31`, `check_usage` `:108-123`, `respond` `:127-147`)

**Interfaces:**
- Produces: `FileCommand::Put { local: PathBuf, remote: FsPath }`; `MintArgs.paths: Option<Vec<FsPath>>`; in `admin.rs`: `enum LinkAction<'a> { Create { target: &'a FsPath, link: &'a FsPath }, Delete { link: &'a FsPath } }` and `fn link_action(delete: bool, paths: &[FsPath]) -> Result<LinkAction<'_>, &'static str>`. Flags and arguments of `ln` do not change (Notes, R-client-cli-13).

Behaviour pinned: existing `token::tests`, CLI `check_usage` tests (find with `grep -rn "ln takes\|ln -d" crates/mindmount-cli`; they must pass with the same messages), server `files::` (put from a file and from stdin through the CLI if any test does; else the `put` e2e in `docker/mount-e2e` is not touched). Add:

- [ ] **Step 1: Failing tests**

```rust
// token.rs
#[test]
fn mint_refuses_a_relative_path_at_parse_time() {
    let refused = Cli::try_parse_from([
        "mindmount", "token", "mint", "--key", "k", "--tenant", "t", "--sub", "s", "--paths", "relative/dir",
    ]).err().expect("a relative path is refused");
    assert_eq!(refused.kind(), clap::error::ErrorKind::ValueValidation);
}
// admin.rs
#[test]
fn link_action_states_the_ln_rule_once() {
    let a = FsPath::parse("/a").unwrap();
    let b = FsPath::parse("/b").unwrap();
    assert!(matches!(link_action(false, &[a.clone(), b.clone()]), Ok(LinkAction::Create { .. })));
    assert!(matches!(link_action(true, &[a.clone()]), Ok(LinkAction::Delete { .. })));
    assert_eq!(link_action(false, &[a.clone()]).err(), Some("ln takes <target> <link>"));
    assert_eq!(link_action(true, &[a, b]).err(), Some("ln -d takes the one link to delete"));
}
```
Run `cargo test -p mindmount-cli -- mint_refuses link_action_states`. Expected: fail.

- [ ] **Step 2: `put`**

```rust
// before
Put { local: String, remote: FsPath },
let body = if local == STDIN_MARKER { ... } else {
    let file = tokio::fs::File::open(&local).await.with_context(|| format!("cannot open local file {local}"))?;
// after
Put { local: PathBuf, remote: FsPath },
let body = if local.as_os_str() == STDIN_MARKER { ... } else {
    let file = tokio::fs::File::open(&local).await.with_context(|| format!("cannot open local file {}", local.display()))?;
```
(`use std::path::PathBuf;`.) The help text, argument name and `-` meaning are unchanged; a non-UTF-8 local path now works instead of being refused by clap.

- [ ] **Step 3: `token mint --paths`**

```rust
// before
paths: Option<Vec<String>>,
paths: args.paths,
// after
paths: Option<Vec<FsPath>>,
paths: args.paths.map(|paths| paths.iter().map(|path| path.as_str().to_owned()).collect()),
```
(`use mindmount_proto::path::FsPath;`; `FsPath` is a clap value through its `FromStr`, as in `admin.rs`'s `paths: Vec<FsPath>`.) This is the one visible change in the section: a malformed `--paths` value (relative, trailing `/`, `.` segment) is now a usage error (exit 2, the same code clap gives any bad value). `FsPath::as_str` returns the argument verbatim, so a valid token is byte-for-byte what it was.

- [ ] **Step 4: `ln`**

```rust
// before: AdminCommand::check_usage matches Ln { delete: true/false, paths } with two length checks;
// respond matches Ln { delete: true, mut paths, .. } with paths.remove(0), then Ln { traverse, paths, .. } with <[FsPath; 2]>::try_from(paths).map_err(..)
// after
/// What `ln` was asked to do, once its positional paths are checked against `-d`.
enum LinkAction<'a> {
    Create { target: &'a FsPath, link: &'a FsPath },
    Delete { link: &'a FsPath },
}

/// The rule clap cannot express: `-d` takes the one link to delete, otherwise `<target> <link>`.
fn link_action(delete: bool, paths: &[FsPath]) -> Result<LinkAction<'_>, &'static str> {
    match (delete, paths) {
        (true, [link]) => Ok(LinkAction::Delete { link }),
        (true, _) => Err("ln -d takes the one link to delete"),
        (false, [target, link]) => Ok(LinkAction::Create { target, link }),
        (false, _) => Err("ln takes <target> <link>"),
    }
}

impl AdminCommand {
    /// Rules clap cannot express. A violation is a usage error (exit 2).
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Ln { delete, paths, .. } => link_action(*delete, paths).map(|_| ()).map_err(str::to_owned),
            _ => Ok(()),
        }
    }
}
// respond
Self::Ln { traverse, delete, paths } => match link_action(delete, &paths).map_err(|rule| anyhow::anyhow!(rule))? {
    LinkAction::Delete { link } => {
        client.delete_link(link).await?;
        printer.print(&Done::Unlinked(link.clone()))
    }
    LinkAction::Create { target, link } => {
        let request = CreateLinkRequest { path: link.clone(), target: target.clone(), traverse };
        printer.print(&client.create_link(&request).await?)
    }
},
```
`check_usage` still runs before `respond` (so the `respond` error is unreachable in practice); the rule has one home, no `unreachable!`, no `remove(0)`, no `try_from`.

- [ ] **Step 5: Run** `cargo test -p mindmount-cli`. Grep that must return nothing: `grep -n "try_from(paths)\|paths.remove(0)\|local == STDIN_MARKER" crates/mindmount-cli/src -r`. Gates: `fmt`, `clippy`, `cargo test --workspace`; `docker/dev/linux-check.sh`.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-cli/src/commands/files.rs crates/mindmount-cli/src/commands/token.rs crates/mindmount-cli/src/commands/admin.rs crates/mindmount-cli/src/commands/mod.rs
git commit -m "refactor(cli): put, token mint and ln parse their arguments into types

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Section O: observability (tasks O1–O5)

**Notes**

Dispositions:
- `R-server-api-02`: Task O1.
- `R-server-api-04`: Task O2. Narrowed: no span on the JWKS refresher (its two log lines already carry `%url`); the spans are the tenant on the request span, `jobs_pass`, and `run_for_tenant`. Related `R-server-store-03` (spans on store entry points) is not done: the E section solved the "which operation" question inside the error, and a request already has its span.
- `R-server-api-07`: Task O3.
- `R-server-api-15`: Task O5. Narrowed (Ruling): no `CancellationToken`, because `tokio-util` is not a dependency of the server crate (binding rule 8; it is only in `Cargo.lock` transitively). The jobs loop stops through a `tokio::sync::watch` channel and is awaited after `axum::serve` returns. The JWKS refresher stops when its issuer is dropped (it holds a `Weak`), so `build_state` no longer leaks a refresher per call, and it gets `MissedTickBehavior::Delay`.
- `R-server-api-16`: Task O4.

Rulings:
- Ruling: the log level for a request error is `error` for `Internal` and `warn` for `Unavailable` (a 503 is expected under load; an internal error is a bug). — keeps today's level for the one case that logs, and does not page on a busy database. — cost if wrong: one line to change.
- Ruling: a rejected token logs at `debug`, as the evidence asks, with the reason and the algorithm only, never the token or its claims.
- Ruling: O uses `%tenant` on `TenantId`, whose `Display` N3 writes (the hyphenated UUID).
- Ruling: O runs last and names code by its text. After N, `api::extract::Tenant { id: TenantId, caller }` is still the read bundle and `Tenant::with_scope` is where the id is first resolved (`Mutation` builds on it), so O2 records the tenant there. After T4, `jobs.interval` is a `Duration`.

Ordering: O1 → O2 → O3 → O4 → O5 (O1 first because O3 and O4 add log lines under the policy O1 sets; O5 last because it changes `serve` and `jobs::spawn`).

Other sections must know: nothing; O is last.

---

### Task O1: one place logs a request error (R-server-api-02)

**Files:**
- Modify: `crates/mindmount-server/src/error.rs` (`IntoResponse for AppError`; `AppError::from_db`)
- Modify: `crates/mindmount-server/src/blobs/mod.rs` (`From<BlobError> for AppError`)
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`refetch`: the `%error` on an `anyhow::Error`)
- Check: `crates/mindmount-server/src/jobs.rs` (the policy for background code, below)

**Interfaces:** Consumes `AppError::report`, `is_system_failure` (E2, existing). Produces: policy text in the `IntoResponse` doc comment.

Policy: a request error is logged once, by `into_response`, when it is a system failure (a 5xx), with its chain. Conversions (`From`) never log. A background pass logs at its top: `run_once` per tenant, `lead_pass` for the pass.

- [ ] **Step 1: Tests first (red).** In `error.rs` tests:

```rust
#[test]
fn a_system_failure_is_logged_once_with_its_cause_and_the_conversion_logs_nothing() {
    let (error, converted) = capture_logs(|| AppError::from(sqlx::Error::PoolTimedOut));
    assert!(converted.is_empty(), "{converted}");

    let (_response, rendered) = capture_logs(|| error.into_response());
    assert_eq!(rendered.matches("request failed").count(), 1, "{rendered}");
    assert!(rendered.contains("WARN"), "{rendered}");
    assert!(rendered.contains("database"), "{rendered}");
}

#[test]
fn an_internal_error_is_logged_at_error_level_and_a_client_error_is_not_logged() {
    let (_response, internal) = capture_logs(|| AppError::internal("x").into_response());
    assert!(internal.contains("ERROR"), "{internal}");

    let (_response, client) = capture_logs(|| AppError::not_found("/x").into_response());
    assert!(client.is_empty(), "{client}");
}
```

In `blobs/mod.rs` tests, extend `storage_errors_do_not_reach_the_client`'s sibling:

```rust
#[test]
fn converting_a_storage_error_logs_nothing_and_rendering_it_logs_the_endpoint() {
    let detail = "dispatch failure: http://s3.internal:9000/bucket";
    let cause = object_store::Error::Generic { store: "S3", source: detail.into() };
    let (error, converted) = capture_logs(|| AppError::from(BlobError::Storage(cause)));
    assert!(converted.is_empty(), "{converted}");
    let (_response, rendered) = capture_logs(|| error.into_response());
    assert!(rendered.contains(detail), "{rendered}");
}
```

Red: today `From` logs and a pool timeout renders silently.
- [ ] **Step 2: Implement.**

```rust
// IntoResponse for AppError, replacing the Internal-only log
/// A system failure is logged here, once, with its cause chain; conversions into `AppError`
/// never log, so a failure is not logged twice or, when it ends in a 503, not at all.
fn log_system_failure(&self) {
    if self.code == ErrorCode::Internal {
        tracing::error!(error = %self.report(), "request failed");
    } else if self.is_system_failure() {
        tracing::warn!(error = %self.report(), "request failed");
    }
}
```

called first in `into_response`. In `from_db` delete both `tracing::warn!(%error, "retryable database error")` lines. In `From<BlobError>` delete the `tracing::error!` and its comment's first half; keep the comment that the cause can name endpoints and keys and is logged only through `into_response`:

```rust
BlobError::Storage(source) => {
    // The cause can name the endpoint, the bucket and tenant-bearing keys: it is logged
    // with the error (`AppError::report`) and never sent to the client.
    AppError::unavailable(STORAGE_UNAVAILABLE).with_source(source)
}
```

In `jwt.rs::refetch` change `tracing::warn!(%url, %error, ..)` to `tracing::warn!(%url, error = %format!("{error:#}"), ..)`.
- Step 3: the background policy. In `jobs.rs`, the sites already log with `error.report()` (E2). Removing the `From` logs removes the double log for `sweep_orphan_objects` → `list_older_than` (once at the conversion, once in `run_once`). Check with `grep -n "tracing::" crates/mindmount-server/src/jobs.rs`: each failure is logged at `run_once` (tenant) or `lead_pass` (pass), never in a helper that returns the error.
- [ ] **Step 4: Run.** `cargo test -p mindmount-server --lib -- error:: blobs::`, `cargo test -p mindmount-server --test it -- errors:: jobs::`, fmt, clippy, `cargo test --workspace`.
- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-server/src/error.rs crates/mindmount-server/src/blobs/mod.rs crates/mindmount-server/src/auth/jwt.rs
git commit -m "refactor(server): a request error is logged once, where it is rendered

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task O2: the request span has the tenant; job passes have spans (R-server-api-04)

**Files:**
- Modify: `crates/mindmount-server/src/app.rs` (`request_span`)
- Modify: `crates/mindmount-server/src/api/extract.rs` (`Tenant::with_scope`, the line that calls `state.tenant_id(&tenant_external_id)` since N2)
- Modify: `crates/mindmount-server/src/jobs.rs` (`run_for_tenant`, the periodic loop in `spawn`)
- Modify: `crates/mindmount-server/tests/openapi.rs` (span tests), `crates/mindmount-server/tests/it/jobs.rs` (job span test)
- Create: `crates/mindmount-server/tests/common/logs.rs` and `mod logs;` in `tests/common/mod.rs` (same body as `log_capture.rs`, public, because integration tests cannot see `cfg(test)` items of the lib)

**Interfaces:** Consumes `TenantId: Display` (N). Produces: span field `tenant`, spans `jobs_pass` and `run_for_tenant`.

- [ ] **Step 1: Tests first (red).**
  - `tests/openapi.rs`, next to `request_spans_carry_the_request_id` (it uses the global span recorder):

```rust
/// The tenant's UUID is on the request span, never the principal, which is a caller name.
#[tokio::test]
async fn request_spans_record_the_tenant_id() {
    recorded_span_fields();
    let app = common::TestApp::spawn().await;
    let tenant = app.tenant_id().await.to_string();
    let stat = app.root().request(Method::GET, "/v1/stat?path=/").send().await.unwrap();
    assert_eq!(stat.status(), 200);

    let recorded = recorded_values("tenant");
    assert!(recorded.contains(&tenant), "{recorded:?}");
}
```

  - `tests/it/jobs.rs`: arrange as `old_idempotency_keys_are_pruned` does (an old idempotency key), then run `mindmount_server::jobs::run_once(&app.state)` while capturing. The capture is the async-safe form: `tracing::subscriber::set_default(subscriber)` returns a guard held across the awaits (`#[tokio::test]` is single-threaded, so the guard covers every task). Put in `tests/common/logs.rs`:

```rust
pub fn capture() -> (tracing::subscriber::DefaultGuard, Logs) { /* same Buffer + fmt subscriber as log_capture.rs; Logs::text() -> String */ }
```

    Assert the line `background jobs` carries the span names: `assert!(log.contains("run_for_tenant{tenant="), "{log}")`. fmt prints the span list as `jobs_pass:run_for_tenant{tenant=<uuid>}` when events are inside the spans; the test needs `run_once` to be called inside `jobs_pass` too, so call it through `lead_pass(&app.state.db, async move { run_once(&state).await })` exactly as the loop does.
- [ ] **Step 2: Implement.**

```rust
// app.rs request_span
tracing::info_span!(
    "request",
    method = %request.method(),
    route = tracing::field::Empty,
    tenant = tracing::field::Empty,
    request_id,
)
```

```rust
// api/extract.rs Tenant::with_scope, after the tenant resolves
let id = state.tenant_id(&tenant_external_id).await?;
tracing::Span::current().record("tenant", tracing::field::display(id));
Ok(Self { id, caller })
```

(`id` is a `TenantId` (N3); the lines around it are N2's.)

```rust
// jobs.rs
/// Pruning runs first, so blobs it frees are collected once their grace period has passed.
#[tracing::instrument(skip_all, fields(%tenant))]
async fn run_for_tenant(state: &AppState, tenant: TenantId) -> AppResult<()> {

// in spawn's loop
let pass_state = state.clone();
let pass = async move { run_once(&pass_state).await }.instrument(tracing::info_span!("jobs_pass"));
lead_pass(&state.db, pass).await;
```

(`use tracing::Instrument;`.) `lead_pass` spawns the future as a task: the future carries its span, so the span follows it.
- [ ] **Step 3: Run.** `cargo test -p mindmount-server --test openapi -- request_spans`, `cargo test -p mindmount-server --test it -- jobs::`, fmt, clippy, `cargo test --workspace`. The existing `request_spans_record_the_route_template_not_the_path` asserts no recorded value contains the file path: the tenant is a UUID, so it stays green.
- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-server/src/app.rs crates/mindmount-server/src/api/extract.rs crates/mindmount-server/src/jobs.rs crates/mindmount-server/tests/openapi.rs crates/mindmount-server/tests/it/jobs.rs crates/mindmount-server/tests/common/logs.rs crates/mindmount-server/tests/common/mod.rs
git commit -m "refactor(server): request spans carry the tenant and job passes have spans

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task O3: concealment logs the failure it hides (R-server-api-07)

**Files:**
- Modify: `crates/mindmount-server/src/app.rs` (`conceal_obstructions`, the `Err(_) => obstruction.concealed().into_response()` arm)

**Interfaces:** Consumes `AppError::report`. Produces: private `fn concealed_after_failure(obstruction: &Obstruction, error: &AppError) -> Response`.

- [ ] **Step 1: Test first (red).** No test reaches this arm today (it needs the answer lookup to fail). Extract the arm into a function so it is testable without a database, and test that. In `app.rs` tests:

```rust
#[test]
fn a_failed_obstruction_answer_is_logged_and_the_caller_sees_not_found() {
    let obstruction = Obstruction { /* as error.rs tests::obstruction_at; copy its fields */ };
    let failure = AppError::from(sqlx::Error::PoolTimedOut);
    let (response, log) = crate::log_capture::capture_logs(|| concealed_after_failure(&obstruction, &failure));
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(log.contains("concealing"), "{log}");
    assert!(log.contains("database"), "{log}");
}
```

(`obstruction_at` in `error.rs` tests is private to that module: copy its six-field literal into this test, using `FsPath::parse` and the carrier id type N produced.)
- [ ] **Step 2: Implement.**

```rust
Err(error) => concealed_after_failure(&obstruction, &error),
```

```rust
/// The answer could not be decided (a database outage, a pool timeout). The safe answer is
/// `not_found`, but without this line an outage would read as a run of 404s.
fn concealed_after_failure(obstruction: &Obstruction, error: &AppError) -> Response {
    tracing::warn!(error = %error.report(), "could not decide the obstruction answer; concealing");
    obstruction.concealed().into_response()
}
```

(The evidence's snippet logs `error.message` and `?error.code`: `report()` carries both and the cause.)
- [ ] **Step 3: Run.** `cargo test -p mindmount-server --lib -- app::`, `cargo test -p mindmount-server --test it -- concealment::`, fmt, clippy, `cargo test --workspace`.
- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-server/src/app.rs
git commit -m "refactor(server): concealment logs the failure it hides

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task O4: a rejected token says why, in the log (R-server-api-16)

**Files:**
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`JwtAuthenticator::verify` and `verify_with_refresh`, `impl Authenticate for JwtAuthenticator::authenticate`; unit tests)

**Interfaces:**
- Consumes: `crate::log_capture::capture_logs` (E2).
- Produces (private to `jwt.rs`):

```rust
#[derive(Debug)]
enum Rejection {
    Header(jsonwebtoken::errors::ErrorKind),
    AlgorithmNotAllowed(Algorithm),
    NoMatchingKey(Algorithm),
    Invalid(jsonwebtoken::errors::ErrorKind),
}
```

`fn verify(&self, token: &str) -> Result<Claims, Rejection>` and `async fn verify_with_refresh(&self, token: &str) -> Result<Claims, Rejection>`. The public result of `authenticate` is unchanged (`unauthenticated("invalid or expired token")`).

- [ ] **Step 1: Pin and test first.** The existing rejection tests in `auth::jwt::tests` (`rejection(..)` helper, message `INVALID_TOKEN`) pin the answer and stay unchanged. Add, using the helper those tests use to mint a token for `accepts_a_valid_token` but with an audience the issuer does not expect:

```rust
#[tokio::test]
async fn a_wrong_audience_is_logged_as_the_reason_and_never_the_token() {
    let keys = generate_keypair();
    let token = /* mint like accepts_a_valid_token, audience = "someone-else" */;
    let auth = /* authenticator built like accepts_a_valid_token */;
    let headers = bearer_headers(&token); // the helper those tests use to build a HeaderMap

    let (_result, log) = capture_logs_async(|| auth.authenticate(&headers)).await;
    assert!(log.contains("InvalidAudience"), "{log}");
    assert!(!log.contains(&token), "{log}");
}
```

`capture_logs` is sync-only. Add to `log_capture.rs` (E2's file) an async twin built on `tracing::subscriber::set_default`:

```rust
/// As `capture_logs`, around a future. Covers this thread, so run the test on the default
/// single-threaded `#[tokio::test]` runtime.
pub async fn capture_logs_async<T>(body: impl Future<Output = T>) -> (T, String) {
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let result = body.await;
    let text = /* same read as capture_logs */;
    (result, text)
}
```

(Factor the buffer read into a small `fn text(buffer: &Buffer) -> String` used by both.) Also add `a_token_for_a_disallowed_algorithm_logs_the_algorithm` using an HS256 token against an authenticator with `allow_hs256: false`, asserting `AlgorithmNotAllowed` is in the log. Both fail now: there is no log line.
- [ ] **Step 2: Implement `verify`.** Build the `Validation` once per issuer, outside the candidate loop, and keep the last error kind:

```rust
fn verify(&self, token: &str) -> Result<Claims, Rejection> {
    let header = decode_header(token).map_err(|error| Rejection::Header(error.into_kind()))?;
    if !self.algorithm_allowed(header.alg) {
        return Err(Rejection::AlgorithmNotAllowed(header.alg));
    }
    let mut rejection = Rejection::NoMatchingKey(header.alg);
    for issuer in &self.issuers {
        let validation = issuer.validation(header.alg);
        let keys = issuer.keys.read().expect("issuer keys lock");
        let candidates = keys
            .iter()
            .filter(|k| k.algorithm == header.alg)
            .filter(|k| header.kid.is_none() || k.kid.is_none() || k.kid == header.kid);
        for candidate in candidates {
            match decode::<Claims>(token, &candidate.key, &validation) {
                Ok(data) => return Ok(data.claims),
                Err(error) => rejection = Rejection::Invalid(error.into_kind()),
            }
        }
    }
    Err(rejection)
}
```

with, on `TrustedIssuer`:

```rust
/// The checks every token for this issuer passes, whatever key signed it.
fn validation(&self, algorithm: Algorithm) -> Validation {
    let mut validation = Validation::new(algorithm);
    validation.set_issuer(&[&self.issuer]);
    validation.set_audience(&[&self.audience]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.leeway = CLOCK_SKEW_SECS;
    validation.validate_nbf = true;
    validation
}
```

`verify_with_refresh` returns the first verify's `Rejection` when no issuer obtained the key, and the second verify's when it did:

```rust
async fn verify_with_refresh(&self, token: &str) -> Result<Claims, Rejection> {
    let rejection = match self.verify(token) {
        Ok(claims) => return Ok(claims),
        Err(rejection) => rejection,
    };
    let Ok(header) = decode_header(token) else { return Err(rejection) };
    let Some(kid) = header.kid.filter(|_| self.algorithm_allowed(header.alg)) else {
        return Err(rejection);
    };
    let mut obtained = false;
    for issuer in &self.issuers {
        obtained |= issuer.obtain_kid(&kid).await;
    }
    if obtained { self.verify(token) } else { Err(rejection) }
}
```

In `authenticate`:

```rust
let claims = self.verify_with_refresh(token).await.map_err(|rejection| {
    // The reason and the algorithm only: never the token, which is a credential.
    tracing::debug!(reason = ?rejection, "token rejected");
    AppError::unauthenticated("invalid or expired token")
})?;
```

`Rejection` holds only an `ErrorKind` and an `Algorithm`; `ErrorKind` carries no token text for the variants these paths produce (a JSON-decode kind carries a `serde_json::Error` about the claims; if clippy or review shows one that echoes claim text, map it to `Invalid(ErrorKind::InvalidToken)`: the test above would catch a token echo). 
- [ ] **Step 3: Run.** `cargo test -p mindmount-server --lib -- auth::`, `cargo test -p mindmount-server --test it -- scopes::` (JWT-mode routes), fmt, clippy, `cargo test --workspace`.
- [ ] **Step 4: Commit.**

```bash
git add crates/mindmount-server/src/auth/jwt.rs crates/mindmount-server/src/log_capture.rs
git commit -m "refactor(server): a rejected token logs its reason at debug

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task O5: background tasks can be stopped (R-server-api-15)

**Files:**
- Modify: `crates/mindmount-server/src/jobs.rs` (`spawn`, new `JobsHandle`)
- Modify: `crates/mindmount-server/src/app.rs` (`serve`, line ~223-229)
- Modify: `crates/mindmount-server/src/auth/jwt.rs` (`spawn_jwks_refresh`, its caller in `load_issuer`)
- Modify: `crates/mindmount-server/tests/it/jobs.rs`

**Interfaces:**
- Consumes: nothing from other tasks.
- Produces:

```rust
pub struct JobsHandle { /* private */ }
impl JobsHandle {
    /// Ends the loop after the pass in progress (at most `JOBS_STOP_GRACE`), then returns.
    pub async fn stop(self);
}
pub fn spawn(state: AppState) -> Option<JobsHandle>   // None when jobs are disabled
```

- [ ] **Step 1: Tests first (red).** In `tests/it/jobs.rs`:

```rust
#[tokio::test]
async fn stopping_the_jobs_loop_ends_it() {
    let app = TestApp::spawn_with(|config| {
        config.jobs.enabled = true;
        config.jobs.interval = Duration::from_secs(3600);
    })
    .await;
    let jobs = mindmount_server::jobs::spawn(app.state.clone()).expect("jobs are enabled");

    tokio::time::timeout(Duration::from_secs(10), jobs.stop())
        .await
        .expect("the loop stops while idle");
}

#[test]
fn disabled_jobs_start_nothing() { /* TestApp default has jobs.enabled = false: spawn returns None */ }
```

Make the second an `#[tokio::test]` using `TestApp::spawn()` and `assert!(spawn(app.state.clone()).is_none())`. Check `TestApp::spawn_with`'s signature (`customize: impl FnOnce(&mut Config)`) and that `app.state` is a field (the `common/mod.rs` listing shows `tenant_id` using `self.state`). Red: `spawn` returns `()` today.
- [ ] **Step 2: Implement the loop and handle.**

```rust
/// A pass in progress gets this long to finish when the server shuts down.
const JOBS_STOP_GRACE: Duration = Duration::from_secs(20);

pub struct JobsHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl JobsHandle {
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let abort = self.task.abort_handle();
        if tokio::time::timeout(JOBS_STOP_GRACE, self.task).await.is_err() {
            tracing::warn!("a background pass did not finish in time; abandoning it");
            abort.abort();
        }
    }
}

/// The periodic loop. Only `app::serve` starts it.
pub fn spawn(state: AppState) -> Option<JobsHandle> {
    if !state.config.jobs.enabled {
        return None;
    }
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(state.config.jobs.interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = stopped.changed() => return,
            }
            let pass_state = state.clone();
            let pass = async move { run_once(&pass_state).await }
                .instrument(tracing::info_span!("jobs_pass"));
            lead_pass(&state.db, pass).await;
        }
    });
    Some(JobsHandle { stop, task })
}
```

(Keep the `.instrument(info_span!("jobs_pass"))` from O2: the code above already contains it.) The `select!` sits between passes only: a running pass finishes (`lead_pass` is awaited outside the `select!`), which is what the grace period waits for.

`app.rs`:

```rust
pub async fn serve(config: Config) -> anyhow::Result<()> {
    let listener = TcpListener::bind(config.listen_addr).await?;
    tracing::info!(addr = %config.listen_addr, "mindmount listening");
    let state = build_state(config).await?;
    warn_if_isolation_is_bypassed(&state.db).await;
    let jobs = crate::jobs::spawn(state.clone());
    let served = serve_on(listener, state).await;
    if let Some(jobs) = jobs {
        jobs.stop().await;
    }
    served
}
```

- [ ] **Step 3: JWKS refresher.** It holds a `Weak` so it ends with its issuer, and it delays missed ticks like the jobs loop:

```rust
fn spawn_jwks_refresh(issuer: &Arc<TrustedIssuer>) {
    let issuer = Arc::downgrade(issuer);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(JWKS_REFRESH);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(issuer) = issuer.upgrade() else {
                return;
            };
            let Some(source) = &issuer.jwks else {
                return;
            };
            issuer.refetch(&source.client, &source.url).await;
        }
    });
}
```

and in `load_issuer`: `spawn_jwks_refresh(&issuer);`. Before: the task held an `Arc<TrustedIssuer>` forever, so dropping the authenticator never freed it. The issuer is dropped when the last `JwtAuthenticator` clone goes (the process, or a test's `AppState`); the loop then ends at its next tick (up to `JWKS_REFRESH` later; nothing waits for it). Pin by a unit test in `jwt.rs`: construct an issuer with a JWKS source via the test helper if one exists (`TrustedIssuer::from_jwks` needs a server; `jwt.rs` tests have a JWKS fixture if they test refresh: grep `from_jwks` in the tests). If no fixture exists, do not add a server for this: say in the PR that the `Weak` upgrade is covered by review (Ruling: cost if wrong: a leaked refresher, as today).
- [ ] **Step 4: Run.** `cargo test -p mindmount-server --test it -- jobs::`, `cargo test -p mindmount-server --lib -- auth::`, fmt, clippy, `cargo test --workspace`. Manual check once, from the repo root, on the dev stack: `cargo run -p mindmount-cli -- serve` with `jobs.enabled`, then Ctrl-C: the process exits after the in-flight pass, no hang. (Server code only; no mount, so no Docker check.)
- [ ] **Step 5: Commit.**

```bash
git add crates/mindmount-server/src/jobs.rs crates/mindmount-server/src/app.rs crates/mindmount-server/src/auth/jwt.rs crates/mindmount-server/tests/it/jobs.rs
git commit -m "refactor(server): shutdown stops the jobs loop; a dropped issuer ends its refresher

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```
