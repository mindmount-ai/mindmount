# mindmount Clean-Code Refactor Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remove the structural debt the clean-code review found in `apps/mindmount` without changing behaviour, apart from the four named behaviour fixes.

**Architecture:**
- Groundwork first: typed domain enums and wire constants in `mindmount-proto`.
- Then each crate is refactored behind its existing public surface: server storage → server API → client → mount core → mount edges → CLI and tests.
- Every task is a behaviour-preserving refactor guarded by the existing 633 tests, plus new unit tests where a pure function is extracted.

**Tech Stack:** Rust 2024 (stable; async closures available), axum, sqlx/Postgres, reqwest, fuser 0.18, utoipa, figment, clap, pytest (e2e).

**Spec:** `docs/specs/2026-10-25-mindmount-clean-code-refactor-design.md`. Its item numbers (1–34) are cited per task. The evidence for each item (file:line, current shape) is in `docs/specs/2026-10-25-mindmount-clean-code-review.md`. Read the matching section before changing code: line numbers there are from `cc09117c` and may have shifted.

## Global Constraints

- All cargo commands run in `apps/mindmount` (the workspace root).
- **Green gate after every task:**
  - `cargo fmt --all --check`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings`. On macOS this runs inside `docker/dev/linux-check.sh`, which also runs the adapter/runner/CLI unit tests; run it for any task that touches `mindmount-mount` or `mindmount-cli`.
  - `cargo test --workspace` (needs Docker for testcontainers).
- **No wire or API behaviour change:** status codes, JSON shapes and header names stay as they are. The only exceptions are items 32 and 34, plus any change a task names explicitly.
- **External config keys do not change:** file keys and `MINDMOUNT_*` env vars, e.g. `MINDMOUNT_LIMITS__LIST_MAX`.
- **Mount lock order:** InodeLock → WriteState tokio mutex → std mutexes. A std mutex is never held across an await.
- **Mount request counts are unchanged:**
  - 0 requests to re-read a 50 MB file;
  - 0 to `stat` a cached file;
  - 3 for an editor save;
  - 1 for an append;
  - repeat walks are metadata-only.

  `docker/mount-e2e/run.sh --bench` asserts these. Never mount on the host Mac; only in that Docker suite.
- **House style** (repo CLAUDE.md):
  - names that reveal intent;
  - functions that do one thing;
  - named constants;
  - early returns;
  - comments only for non-obvious *why*;
  - match the surrounding code.
- Each task ends with one or more commits whose messages start `refactor(mindmount):` (or `fix(mindmount):` for items 32–34). Commit message trailer: `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Do not push.

## File structure (target)

```
mindmount-proto/src/  types.rs (+NodeKind, ChangeOp), wire.rs (new: headers, routes, query structs)
mindmount-server/src/store/  locking.rs, preconditions.rs, write.rs, media.rs, access.rs (+Access ctx),
                            budget.rs, batch/{mod,read,write,lookup}.rs, settings.rs
mindmount-server/src/api/    extract.rs (new: Tenant, Mutation, FsPathParam)
mindmount-client/src/        lib.rs (re-exports), config.rs, auth.rs, transport.rs, error.rs,
                            endpoints/{files,tree,search,history,batch}.rs
mindmount-mount/src/core/    prefetcher.rs, chunk_fetches.rs, file_table.rs, own_changes.rs,
                            binding.rs, virtual_node.rs, rename_plan.rs
mindmount-cli/src/commands/  migrate.rs, keys.rs, token.rs (+ existing files)
```

---

### Task 1: Behaviour fixes: client timeouts and the mislabelled mount log (items 32, 33)

**Files:**
- Modify: `crates/mindmount-client/src/lib.rs` (`edit`, `glob`, `grep`, `changes`, `write_batch`)
- Modify: `crates/mindmount-mount/src/core/read.rs` (the `log_failure("read", …, errno_for(&error, Op::Lookup))` site, about line 229)
- Test: `crates/mindmount-server/tests/client.rs`

**Interfaces:** none new.

- [ ] **Step 1: Write the failing test.** Add a test that points a `Client` with `request_timeout = 200 ms` at a TCP listener that accepts and never answers. Assert that each of `edit`, `glob`, `changes` and `write_batch` returns `Err(ClientError::Timeout)` within 2 s.

```rust
#[tokio::test]
async fn metadata_calls_time_out_on_a_silent_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let mut held = vec![]; loop { held.push(listener.accept().await.unwrap()); } });
    let config = ClientConfig { request_timeout: Duration::from_millis(200), retry: RetryPolicy::none(), ..Default::default() };
    let client = Client::with_config(format!("http://{addr}"), Auth::None, config);
    let started = Instant::now();
    assert!(matches!(client.glob(&glob_request()).await, Err(ClientError::Timeout)));
    // same for edit, changes, write_batch
    assert!(started.elapsed() < Duration::from_secs(2));
}
```
Use the real `ClientConfig` field names and a real no-retry policy constructor. If `RetryPolicy::none()` does not exist, build `RetryPolicy { attempts: 1, delays: vec![] }`.
- [ ] **Step 2: Run it and confirm it fails:** `cargo test -p mindmount-server --test client metadata_calls_time_out` should hang until the test harness times out, or fail.
- [ ] **Step 3: Fix the client.** Build `edit`, `glob`, `changes` and `write_batch` with `metadata_request(..)`. Give `grep` (streamed NDJSON) the stall timeout: pass `Some(self.config.stall_timeout)` as `ndjson`'s stall argument.
- [ ] **Step 4: Fix the mount label at `core/read.rs`.** Make the label and the `Op` agree: the label names the operation actually performed, and the `Op` is the one whose errno mapping is intended. Read `errno::api_errno` to choose.
- [ ] **Step 5: Run the green gate and commit:** `fix(mindmount): bound metadata client calls by the request timeout`.

### Task 2: Typed `NodeKind` and `ChangeOp` in proto (item 1)

**Files:**
- Modify: `crates/mindmount-proto/src/types.rs`, `crates/mindmount-proto/src/api.rs` (`ChangeEntry.op`, `VersionEntry.op`), `crates/mindmount-proto/Cargo.toml` (optional `sqlx` feature)
- Modify: the server's `ChangeOp` definition (find it with `grep -rn "enum ChangeOp" crates/mindmount-server/src`); delete it and re-export proto's
- Modify: the CLI and client places that compare `"file"` / `"dir"` strings
- Test: `crates/mindmount-proto/src/types.rs` unit tests

**Interfaces:**
- Produces:
  - `mindmount_proto::types::NodeKind { File, Dir, Link, Anchor }`, with exactly the variants the server stores today; check the `nodes.kind` CHECK constraint in the migrations.
  - `mindmount_proto::types::ChangeOp`, with the variants of the server's existing enum.
  - Both are `Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, ToSchema, #[serde(rename_all = "snake_case")]`, with `as_str()`, and `#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]`.

- [ ] **Step 1: Write round-trip tests.** Every variant serializes to exactly the string the server writes today, and deserializes back.

```rust
#[test]
fn change_op_wire_strings_are_stable() {
    for (op, wire) in [(ChangeOp::Write, "write"), /* every variant */] {
        assert_eq!(serde_json::to_value(op).unwrap(), serde_json::json!(wire));
        assert_eq!(op.as_str(), wire);
    }
}
```
- [ ] **Step 2: Run and confirm failure** (the types are not defined yet).
- [ ] **Step 3: Implement.** Move the enums into proto, enable the `sqlx` feature from `mindmount-server/Cargo.toml`, and switch `ChangeEntry.op` and `VersionEntry.op` to `ChangeOp`. If `ChangesQuery.op` is a filter string, make it `Option<ChangeOp>`.
- [ ] **Step 4: Run the green gate.** The OpenAPI test may need its expected schema for `op` updated from `string` to the enum. That is the one OpenAPI change this task is allowed.
- [ ] **Step 5: Commit:** `refactor(mindmount): typed NodeKind and ChangeOp in proto`.

### Task 3: Wire constants and query structs in proto (item 2)

**Files:**
- Create: `crates/mindmount-proto/src/wire.rs`
- Modify: `crates/mindmount-proto/src/lib.rs`
- Modify: the server header constants (`api/headers.rs`, `api/idempotency.rs`, `auth/open.rs`), the server query structs (`ListQuery`, `StatQuery`, `ChangesQuery` in `api/browse.rs` and `api/history.rs`), and the client's header constants and hand-built query strings in `mindmount-client/src/lib.rs`
- Test: existing server and client tests; plus a unit test in `wire.rs` that each query struct's `serde_urlencoded` output omits `None` fields

**Interfaces:**
- Produces:
  - `mindmount_proto::wire::{TENANT_HEADER, PRINCIPAL_HEADER, GROUPS_HEADER, SCOPE_HEADER, IDEMPOTENCY_KEY_HEADER, CONTEXT_HEADER /* whatever the server defines */}`;
  - `mindmount_proto::wire::routes::{FILES, MOVE, READ_BATCH, …}`;
  - `mindmount_proto::wire::{ListQuery, StatQuery, ChangesQuery}`.

  The string values are copied verbatim from the current server definitions.

- [ ] **Step 1: Write the `serde_urlencoded` test** for each query struct, e.g. `ListQuery { path: "/a".into(), cursor: None, limit: None }` → `"path=%2Fa"`.
- [ ] **Step 2: Run and confirm failure.**
- [ ] **Step 3: Move the definitions.**
  - Server handlers deserialize the proto structs (`Query<ListQuery>`).
  - The client calls `.query(&ListQuery{..})`; delete its hand-built strings.
  - Every `"x-mindmount-…"` literal outside `wire.rs`, tests included, uses the constant.
- [ ] **Step 4: Run the green gate.** `grep -rn '"x-mindmount-' crates/*/src` should find matches only in `wire.rs`.
- [ ] **Step 5: Commit:** `refactor(mindmount): one definition of the wire contract in proto`.

### Task 4: Remove duplicated response and request state in proto (item 3)

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (glob, tree and grep responses; `ReadBatchRequest`; `LookupRequest`)
- Modify: the server code that sets `complete: reason.is_none()`; the client's `ReadBatchPrefixRequest`
- Test: proto unit tests

**Interfaces:**
- Produces:
  - Response structs keep only `truncated_reason: Option<TruncatedReason>` (use the existing reason type) plus `pub fn is_complete(&self) -> bool`.
  - Serialization still emits `"complete": bool`, through a custom `Serialize` or `#[serde(serialize_with)]` on a computed field.
  - Deserialization accepts and ignores `complete`.

- [ ] **Step 1: Write the JSON-shape test.** A truncated response and a complete response serialize to exactly today's JSON. Take a sample from an existing server test, or build it by hand from today's struct.
- [ ] **Step 2: Run and confirm failure.**
- [ ] **Step 3: Implement the responses.**
- [ ] **Step 4: Rework the exclusive request fields.** If an untagged enum keeps the JSON shape *and* the OpenAPI schema test passes, use `ReadBatchTarget::{Paths{..}, Prefix{..}}`. Otherwise keep the fields and add a validating constructor, `ReadBatchRequest::prefix(..)` / `::paths(..)`, plus `fn target(&self) -> Result<ReadBatchTarget<'_>, ApiError>` used by the server. Delete the client's `ReadBatchPrefixRequest` in favour of `ReadBatchRequest::prefix`. Record the choice in the commit body.
- [ ] **Step 5: Run the green gate and commit:** `refactor(mindmount): derive completeness and exclusive targets in proto types`.

### Task 5: `with_locked_retry` in server storage (item 4)

**Files:**
- Create: `crates/mindmount-server/src/store/locking.rs`
- Modify: every `for attempt in 0..MAX_RESOLVE_ATTEMPTS` loop: `files.rs` (2), `acl.rs` (2), `anchors.rs` (2), `links.rs` (2), `edit.rs` (2), `folders.rs`, `moves.rs`, `batch.rs`; plus the 4 hand-written lock variants named in review H1
- Test: `store/locking.rs` unit tests for the delay schedule; existing integration tests for behaviour

**Interfaces:**
- Produces:
```rust
pub(crate) enum LockTarget<'a> { Path { path: &'a FsPath, follow: FollowFinal }, /* one variant per existing lock shape: pair-for-move, node id, … */ }
pub(crate) async fn with_locked_retry<T>(
    state: &AppState, tenant: Uuid, target: LockTarget<'_>, op: &'static str,
    body: impl AsyncFnMut(&mut Transaction<'static, Postgres>, &LockedTarget) -> AppResult<T>,
) -> AppResult<T>
```
  - Use the transaction type `state.db.tenant_tx` actually returns.
  - `LockedTarget` is whatever each lock shape yields: `Resolved`, or a pair of them.
  - Body: wait before the attempt, open the tx, resolve and lock (`None` → rollback, continue), run the body, commit, return.
  - After the loop: `AppError::unavailable(format!("the path kept changing during {op}; retry"))`.
  - `MAX_RESOLVE_ATTEMPTS`, `wait_before_attempt` and `resolve_retry_delay` move into `locking.rs`.

- [ ] **Step 1: Move the delay tests.** The `resolve_retry_delay` tests (`files.rs`, about line 831) move to `locking.rs` and still pass.
- [ ] **Step 2: Implement `with_locked_retry`**, and convert `commit_write` first. Run `cargo test -p mindmount-server --test files_write --test concurrency`.
- [ ] **Step 3: Convert the remaining loops one module at a time**, running that module's integration test file after each.
  - Where a loop does work between resolve and body, such as a permission check, that work goes inside the body closure.
  - Error messages: keep today's wording if a test asserts it; otherwise use the `op` form.
- [ ] **Step 4: Run the green gate.** `grep -rn "0..MAX_RESOLVE_ATTEMPTS" crates/mindmount-server/src` should match only `locking.rs`.
- [ ] **Step 5: Commit:** `refactor(mindmount): one resolve-lock-retry loop for every store write`.

### Task 6: Typed node kind and change op through the storage layer (item 5)

**Files:**
- Modify: `crates/mindmount-server/src/store/node.rs` (`Node.kind`), `store/audit.rs` / `history.rs` (`ChangeRecord.op`), and every string comparison (`grep -rn 'kind == "\|op == "\|kind.as_str()' crates/mindmount-server/src`); `api/*` handlers that compare kinds or flags (`redirect == "presigned"` → enum)
- Test: existing tests

**Interfaces:**
- Consumes: `NodeKind` and `ChangeOp` (Task 2).
- Produces: `Node.kind: NodeKind`, `ChangeRecord.op: ChangeOp`, and `Redirect` enum query params in the API.

- [ ] **Step 1: Change the field types.** Let the compiler list every site.
- [ ] **Step 2: Convert each site.** Use `match` with every variant listed where code branches on more than one kind. SQL that binds a kind uses `.bind(NodeKind::Link)`.
- [ ] **Step 3: Run the green gate.** The grep above should find no string comparisons.
- [ ] **Step 4: Commit:** `refactor(mindmount): typed node kinds and change ops in the server`.

### Task 7: An `Access` context in server storage (item 6)

**Files:**
- Modify: `crates/mindmount-server/src/store/access.rs`, `acl.rs`, `files.rs`, `batch.rs` and every `_cached` / non-cached function pair (review H3)
- Test: existing ACL, access and isolation tests

**Interfaces:**
- Produces: `pub(crate) struct Access<'a> { pub tenant: Uuid, pub caller: &'a Caller, perms: PermCache }`, with `Access::new(tenant, caller)`, and permission checks as `&mut self` methods (`check_file_write`, `check_existing_file`, `can_read`, …).
- Each `_cached` function and its twin become one method.

- [ ] **Step 1: Build `Access`** around the existing cache type.
- [ ] **Step 2: Merge each pair** into one method, update the callers, and delete the twin.
- [ ] **Step 3: Run the green gate** (`--test acl --test access --test isolation` first).
- [ ] **Step 4: Commit:** `refactor(mindmount): one Access context for permission checks`.

### Task 8: Split server storage into modules, plus preconditions and the search budget (item 7, part of 8)

**Files:**
- Create: `store/preconditions.rs`, `store/write.rs`, `store/media.rs`, `store/budget.rs`, `store/batch/{mod,read,write,lookup}.rs`
- Modify: `store/files.rs`, `store/batch.rs` (becomes the `batch/` directory), `store/acl.rs` (`stored_path` → `node.rs`), `store/search.rs`, `store/tree.rs`, `store/history.rs`, `store/mod.rs`
- Test: unit tests for `Precondition::check`; existing tests

**Interfaces:**
- Produces:
  - `pub(crate) enum Precondition { None, IfMatch(String), IfAbsent, /* the existing variants */ }` and `impl Precondition { pub fn check(&self, current: Option<&Node>) -> AppResult<()> }`. This replaces the five forms listed in review M1.
  - `store::budget::{TimeBudget, …}`, moved out of `search.rs`.

- [ ] **Step 1: Write unit tests** for `Precondition::check`: each variant against an absent node, a matching node and a mismatching node, giving the same errors the five current forms give.
- [ ] **Step 2: Run and confirm failure.**
- [ ] **Step 3: Implement.** Replace the five forms with it, then move the code into the new modules. This is a pure move: no behaviour change, and visibility is the narrowest that compiles.
- [ ] **Step 4: Delete dead code.** Remove the duplicate `LINKS_INTO_SUBTREE_SQL` that is only used by tests (point the tests at the live one), and the inline re-implementations of `stored_path`.
- [ ] **Step 5: Run the green gate and commit**, as two commits: `refactor(mindmount): one precondition check` and `refactor(mindmount): split store helpers by responsibility`.

### Task 9: Link visibility, `ChangeRecord` constructors and parameter enums (rest of item 8)

**Files:**
- Modify: `store/node.rs` (`NODE_COLUMNS` plus the target join), `store/access.rs` (`can_see_target`), the four visibility sites in review H6, every `ChangeRecord { … }` literal, and the sites in review M6 (`op_override` + `is_append`, the `Option<bool>` out-of-time flag, the `Option<bool>` snapshot policy); the remaining `StatusCode` uses in storage (review M8)
- Test: existing links, search, batch and history tests; plus `tests/query_plans.rs` (the join must not change the plans the test asserts)

**Interfaces:**
- Produces:
  - `Node.target: Option<LinkTarget>`;
  - `Access::can_see_target(&mut self, conn, &Node) -> AppResult<bool>`;
  - `ChangeRecord::{write, append, delete, moved, link, acl, …}(…) -> ChangeRecord` (one per op);
  - `pub enum WriteKind { Replace, Append }`;
  - `pub enum SnapshotPolicy { Inherit, On, Off }`, mapped to and from today's `Option<bool>` at the DB boundary;
  - `pub enum BudgetOutcome { Within, Exceeded }`.

- [ ] **Step 1: Link visibility first.** If the `query_plans` test shows the join changes an asserted plan, do NOT join; load targets in one batched query per page instead. Record which in the commit body.
- [ ] **Step 2: Named constructors and enums.** Then the storage layer returns `AppError` kinds only, and the status mapping stays in `error.rs`.
- [ ] **Step 3: Run the green gate and commit**, as 2–3 commits by concern.

### Task 10: Server API extractors (item 9)

**Files:**
- Create: `crates/mindmount-server/src/api/extract.rs`
- Modify: every handler in `api/*.rs` that does the scope check, path parse, `check_requested_path`, `state.tenant_id(&caller)`, `request_context(..)` or idempotency-key parse by hand
- Test: `tests/acl.rs`, `tests/isolation.rs`, `tests/idempotency.rs`, `tests/concealment.rs`; plus a new test that every write route rejects a read-only token with the same status as today

**Interfaces:**
- Produces (`FromRequestParts<AppState>`):
```rust
pub struct Tenant { pub id: Uuid, pub caller: Caller }
pub struct Mutation { pub tenant: Tenant, pub ctx: RequestContext, pub idempotency_key: Option<Uuid> } // checks fs:write
pub struct ReadScope(pub Tenant);                    // checks fs:read
pub struct FsPathParam(pub FsPath);                  // from the URL path segment: parse + check_requested_path
```
  - Query-string paths keep `parse_query_path`, now called inside the proto query structs' handlers.
  - Scope checks are removed from storage (review M8): storage checks only node ACLs.

- [ ] **Step 1: Write the scope test.** Table-driven over every mutating route: a token with only `fs:read` gets today's status code and error code. Run it first against the current code; it must pass there, because it pins behaviour.
- [ ] **Step 2: Implement the extractors** and convert the handlers file by file.
- [ ] **Step 3: Delete the storage-layer scope checks.** The scope test stays green.
- [ ] **Step 4: Run the green gate and commit:** `refactor(mindmount): request extractors for tenant, scope and path`.

### Task 11: Server API read and write pipelines, and handler logic moved to the storage layer (items 10, 11)

**Files:**
- Modify: `api/files.rs` (live and snapshot reads, `get_file`/`head_file`, put/append), `api/browse.rs` (`stat`, `list`), `api/admin.rs` (`put_settings`, `readable_ids`), `api/headers.rs` (split response building from header parsing; one `If-Match` parser)
- Create: `store/settings.rs`; `api/responses.rs` if the split warrants it
- Test: `tests/files_read.rs`, `tests/files_write.rs`, `tests/append.rs`, `tests/browse.rs`, `tests/settings.rs`

**Interfaces:**
- Produces:
  - `enum ReadTarget<'a> { Live(&'a FsPath), Snapshot { path: &'a FsPath, version: i64 } }`;
  - `async fn read_file(state, &Tenant, ReadTarget, &ReadOptions) -> AppResult<FileRead>`, where `FileRead::NotModified` is a variant, not a nested `Result`;
  - `async fn ingest_and_commit(state, &Mutation, &FsPath, Body, WriteKind) -> AppResult<Response>`;
  - `store::listing::list_page(..)`, `store::node::stat(..)`;
  - `TenantSettings::validate(&self) -> AppResult<()>`, `store::settings::{get, put}`;
  - `tenancy::readable_ids(..)`.

- [ ] **Step 1: Reads** — a pure refactor, verified with `cargo test -p mindmount-server --test files_read`.
- [ ] **Step 2: put/append** → `ingest_and_commit`, verified with `--test files_write --test append --test idempotency`.
- [ ] **Step 3: Move browse/admin logic** to storage and tenancy; handlers only map request → call → response.
- [ ] **Step 4: Split `headers.rs`** and use one `If-Match` parser.
- [ ] **Step 5: Run the green gate and commit** per step.

### Task 12: Server config and auth cleanups (items 12, 13)

**Files:**
- Modify: `crates/mindmount-server/src/config.rs`, `auth/jwt.rs` (issuer loading), `auth/open.rs`, `auth/mod.rs` (the concealment middleware), `error.rs` (`redacted`), `app.rs`, the utoipa annotations in `api/*.rs`
- Test: `config.rs` tests (figment `Jail`), `tests/concealment.rs`, `tests/openapi.rs`

**Interfaces:**
- Produces:
  - `Limits` holds sub-structs (`upload`, `listing`, `search`, `links`, `batch`, … grouped as review M6 suggests), each `#[serde(flatten)]`, so every existing key still parses. Each sub-struct has `fn validate(&self) -> Result<(), ConfigError>`.
  - `enum IssuerKeys { PublicKeyFile(PathBuf), Jwks(Url) }` built from the existing fields. Setting both fails at startup.

- [ ] **Step 1: Write the config compatibility test.** Under `Jail`, set every `MINDMOUNT_LIMITS__*` key that exists today, each to a distinct value, and assert each lands in its new field. Run it against today's code first, then keep it green. Make the existing per-limit zero test iterate the real validation, not a copied list.
- [ ] **Step 2: Write the issuer test**: a config with both a public key file and a JWKS URL is rejected with a message naming both keys.
- [ ] **Step 3: Implement** the regrouping and `IssuerKeys`.
- [ ] **Step 4: Concealment.** The middleware inserts `Caller` into request extensions; the `Caller` extractor takes it from there before authenticating. Add a test, using a counter on the authenticator if one exists or else a `tracing` span count, that a request authenticates once. If no seam exists without adding production test hooks, skip the test and say so in the report.
- [ ] **Step 5: The small items.**
  - Delete `AppError::redacted`. Delete `ApiError.redacted` from proto only if it is `skip_serializing_if = "Option::is_none"` and always `None`.
  - `open.rs` uses `headers::text_header`.
  - Shared utoipa response sets (`#[derive(IntoResponses)]`).
  - Named constants for the magic values in `error.rs` and `app.rs` (review L3).
- [ ] **Step 6: Run the green gate and commit** by concern.

### Task 13: Client send path and write API (items 14, 15, 16)

**Files:**
- Modify: `crates/mindmount-client/src/lib.rs`
- Test: `crates/mindmount-server/tests/client.rs` (existing; plus the Task 1 timeout test, which must stay green)

**Interfaces:**
- Produces (crate-private):
```rust
struct Call { retry: Retry, deadline: Deadline }
enum Deadline { Metadata, Upload { length: Option<u64> }, Stall }
impl Retry { fn when_keyed(key: Option<Uuid>) -> Self }
trait IdempotentExt { fn idempotent(self, key: Option<Uuid>) -> Self } // for RequestBuilder
struct AuthState { … } // fn apply(&self, RequestBuilder) -> Result<RequestBuilder>; async fn reload_after_401(&self) -> bool  (true at most once per call)
impl RetryPolicy { fn backoff(&self) -> impl Iterator<Item = Duration> + '_ }
```
- Public: `put`, `delete` and `move_path` keep their signatures as one-line wrappers over `put_with`, `delete_with` and `move_with`.

- [ ] **Step 1: The wrappers first.** Run `cargo test -p mindmount-server --test client`.
- [ ] **Step 2: Introduce `Call`/`Deadline` and one `send(builder, call)`.** Delete `request` vs `metadata_request` as a timeout choice: there is one `request()` that only builds the URL and auth, and the deadline comes from `Call`.
- [ ] **Step 3: Split `attempts`** into `AuthState`, `backoff()` and the idempotency helpers. Retry rules stay exactly as they are: writes retry only with a condition or a key; retry on connection errors and 5xx; never on 4xx; one 401 token reload.
- [ ] **Step 4: Run the green gate and commit:** `refactor(mindmount): one send path in the client`.

### Task 14: Client module split (item 17)

**Files:**
- Create: `crates/mindmount-client/src/{config,auth,transport,error}.rs`, `src/endpoints/{mod,files,tree,search,history,batch}.rs`
- Modify: `crates/mindmount-client/src/lib.rs` (re-exports only), `crates/mindmount-client/Cargo.toml` (drop `futures` if unused)
- Test: existing tests; plus a `range_header` unit test

**Interfaces:**
- Produces:
  - The public API is unchanged and source-compatible (`use mindmount_client::{Client, ClientConfig, Auth, ClientError, WriteOptions, WriteCondition, Fetched, …}` all still resolve).
  - `ClientError::from_response(status: StatusCode, body: &[u8]) -> ClientError`, used by both former mapping sites.
  - `fn range_header(range: &Range<u64>) -> String`.

- [ ] **Step 1: Write the `range_header` unit test** (`0..10` → `"bytes=0-9"`). Run it and confirm it fails.
- [ ] **Step 2: Move the code into the modules**, and merge the two error mappings.
- [ ] **Step 3: Run the green gate.** The mount crate, the main consumer, must compile unchanged. Commit: `refactor(mindmount): split the client into modules`.

### Task 15: Mount core: one remote-failure helper, plus small helpers (items 20, part of 22)

**Files:**
- Modify: `crates/mindmount-mount/src/core/{mod,read,write,dir,lookup,namespace}.rs`, `src/errno.rs` (`Op::label`), `src/meta.rs` (`Scope`)
- Test: `crates/mindmount-mount/tests/*` (core tests run on the host); plus `errno.rs` unit tests for `Op::label`

**Interfaces:**
- Produces:
```rust
impl Op { pub fn label(self) -> &'static str }  // every label string used today, one per Op; add Op variants if two labels share an Op today (e.g. "load" vs "read")
impl MountCore { pub(crate) fn remote_failure(&self, op: Op, path: &FsPath, error: &ClientError) -> Errno }
pub enum Scope { Path, Subtree }                  // MetaCache::own_change(path, Scope)
fn local_attr(&self, ino: Ino, kind: FileType, size: u64) -> Attr
impl Opened { fn fresh(fh: u64) -> Self; fn keeping_cache(fh: u64, keep: bool) -> Self }
```
  - `remote_failure` maps the errno with `errno_for(error, op)`. On ESTALE, or on not-found where the site does so today, it invalidates the meta record. It logs through `log_failure(op.label(), …)` and returns the errno.
  - Sites that do NOT invalidate today must keep not invalidating. Add a variant such as `remote_failure_keep_meta`, or a policy argument as an enum, if needed. Read each site.

- [ ] **Step 1: Write the `Op::label` unit test** pinning every label that appears in today's error-log output. The e2e suite and `/.mindmount/errors` readers depend on them.
- [ ] **Step 2: Implement and convert every `log_failure(.., errno_for(..))` site.** `grep -n 'log_failure("' crates/mindmount-mount/src` should then match only inside `remote_failure`.
- [ ] **Step 3: The small helpers:** `Scope`, `local_attr`, the `Opened` constructors, `getattr_root()` (review M7, infallible), and named structs for the anonymous tuples (review L7).
- [ ] **Step 4: Run the green gate,** including `docker/dev/linux-check.sh`. Commit by concern.

### Task 16: Mount core: one own-change command and one log (item 19, `Fresh<EntryMeta>`)

**Files:**
- Create: `crates/mindmount-mount/src/core/own_changes.rs`
- Modify: `core/mod.rs` (`Snapshots.own_changes`), `meta.rs` (`MetaCache.own_changes`, `record_meta`), `core/write.rs` (create, `after_upload`), `core/namespace.rs` (unlink, rename), `src/remote.rs` (constructs `Fresh`)
- Test: unit tests in `own_changes.rs`; `crates/mindmount-mount/tests/{write,namespace,prefetch}.rs`

**Interfaces:**
- Produces:
```rust
pub(crate) enum OwnChange { Created { meta: EntryMeta }, Wrote { meta: EntryMeta }, Removed, Moved { to: FsPath } }
pub(crate) struct OwnChangeLog { … }   // path -> { at: Instant, scope: Scope }, amortised prune, retention = the longer of today's two windows
impl OwnChangeLog { fn note(&mut self, path, Scope); fn changed_since(&self, path, t) -> bool; fn changes_since(&self, t) -> impl Iterator<Item=&FsPath> }
impl MountCore { pub(crate) fn apply_own_change(&self, path: &FsPath, change: OwnChange) }
pub struct Fresh<T>(T);  // constructor pub(crate) in remote.rs only; MetaCache::record_meta(&mut self, Fresh<EntryMeta>)
```
  - `apply_own_change` performs the bookkeeping in one fixed order: inodes, meta, ancestors, snapshots, file table. Use the order `after_upload` uses today. If another site uses a different order on purpose, the review's H2 lists the drift; keep the behaviour each site's tests require and document why in one comment.

- [ ] **Step 1: Write `OwnChangeLog` unit tests** covering exact-path and subtree changes, `changed_since` before and after, and the prune keeping entries inside retention.
- [ ] **Step 2: Implement it, and merge both logs into it.**
- [ ] **Step 3: Implement `apply_own_change`** and convert create, `after_upload`, unlink and rename.
- [ ] **Step 4: `Fresh<EntryMeta>`.** The compiler will flag every `record_meta` caller; each must hold a server answer.
- [ ] **Step 5: Run the green gate,** including `linux-check.sh`, then `docker/mount-e2e/run.sh` (no `--bench`). Commit by concern.

### Task 17: Mount core: split up `Inner` (item 18)

**Files:**
- Create: `core/prefetcher.rs` (`SubtreePrefetcher`), `core/chunk_fetches.rs` (`ChunkFetches`), `core/file_table.rs` (`FileTable`), and `ReleasedWrites` (in `core/write.rs`, or its own file if over about 80 lines)
- Modify: `core/mod.rs`, `core/read.rs`, `core/write.rs`
- Test: `tests/prefetch.rs`, `tests/write.rs`; plus `FileTable` unit tests

**Interfaces:**
- Produces:
  - Each component owns its fields and its own lock.
  - `Inner` keeps `remote`, `meta`, `inodes`, `config`, `errors` and the four components.
  - `FileTable` methods: `note_served(ino, key, etag) -> KernelCopy`, `set_cached(ino, key, etag)`, `base_etag(ino) -> Option<String>`, plus whatever today's chains need (review M8), with no public access to the inner `HashMap`.
  - `SubtreePrefetcher` exposes only what `MountCore` calls today.

- [ ] **Step 1: `FileTable` first.** Write unit tests for its methods, then convert the Law-of-Demeter chains.
- [ ] **Step 2: Move the other components.** Each move is its own commit, with the green gate (host tests) between them.
- [ ] **Step 3: Run `linux-check.sh`** and `docker/mount-e2e/run.sh --bench` (request counts must hold).

### Task 18: Mount core: state and lock types (items 21, `replace_plan`)

**Files:**
- Create: `core/binding.rs`, `core/virtual_node.rs`, `core/rename_plan.rs`
- Modify: `core/write.rs` (`WriteState` flags → `SaveStatus`, `upload_once`/`after_upload` → `UploadOutcome`), `src/locks.rs` (`InodeGuard` exposes `ino()`), `core/lookup.rs`, `core/dir.rs`, `core/read.rs`, `core/namespace.rs`, `core/shutdown.rs`
- Test: `rename_plan.rs` unit tests (the full source × target matrix); `binding.rs` unit tests; existing mount tests

**Interfaces:**
- Produces:
```rust
pub(crate) enum SaveStatus { Clean, Dirty, Saving, Saved { etag: String }, Lost { errno: Errno } } // exact variants per today's flags
async fn lock_live(&self, state: &Arc<Mutex<WriteState>>) -> Result<MutexGuard<'_, WriteState>, Errno>
pub(crate) enum UploadOutcome { Saved(EntryMeta), Conflict, Retryable(ClientError), Failed(Errno) }
pub(crate) enum Binding { Live(FsPath), Orphaned { last_path: FsPath }, Virtual(VirtualNode) }
pub(crate) enum VirtualNode { /* the virtual inodes that exist today: status file, errors file, control dir */ }
fn binding(&self, ino: Ino) -> Binding
pub(crate) fn replace_plan(source: &Binding, source_kind: Kind, target: Option<(&Binding, Kind)>) -> Result<ReplacePlan, Errno>
```
  - Functions that require "caller holds the InodeLock" take `&InodeGuard` and `debug_assert_eq!(guard.ino(), …)`.
  - Unknown inodes must NOT fall through to the status file (review M6): an unknown ino is ENOENT, unless a test proves the fallthrough is required. If one does, keep it and record why.

- [ ] **Step 1: Write the `replace_plan` matrix tests** from today's `rename` behaviour: file→none, file→file, dir→empty dir, dir→non-empty dir (ENOTEMPTY), file→dir (EISDIR), dir→file (ENOTDIR), orphan source, virtual source or target (EPERM/EACCES, whatever today returns). Confirm they fail, implement, and convert `rename`.
- [ ] **Step 2: `Binding` and `VirtualNode`.** Convert the orphan and virtual checks.
- [ ] **Step 3: `SaveStatus`, `lock_live` and `UploadOutcome`.**
- [ ] **Step 4: Add the `InodeGuard` parameters.**
- [ ] **Step 5: Run the green gate,** `linux-check.sh` and `docker/mount-e2e/run.sh --bench`. Commit by concern.

### Task 19: Mount adapter and runner (items 23, 24)

**Files:**
- Modify: `crates/mindmount-mount/src/adapter.rs`, `src/runner.rs`
- Test: `adapter::` and `runner::` unit tests (run in `linux-check.sh`); e2e SIGTERM/SIGKILL checks in `run.sh`

**Interfaces:**
- Produces:
```rust
trait Respond<T>: Send + 'static { fn ok(self, value: T); fn err(self, errno: Errno); }  // one impl per fuser Reply type used
fn respond<R: Respond<T>, T: Send + 'static>(&self, reply: R, work: impl Future<Output = Result<T, Errno>> + Send + 'static)
struct Deadlines { flush: Duration, signalled_at: Instant }  // fn late_budget(&self) -> Duration  == LATE_SAVE_DEADLINE.min((flush + FUSE_LOOP_EXIT_WAIT).saturating_sub(signalled_at.elapsed()))
async fn shut_down(core: &impl ShutdownCore, session: &mut impl Session, deadlines: Deadlines) -> ShutdownReport
```
  - `shut_down` reads as named steps: `detach_lazily`, `save_open_files`, `wait_for_fuse_loop`, `save_late_writes`, `log_shutdown`.
  - `ShutdownCore` and `Session` are minimal traits so the unit tests can use fakes.
  - Replace the constant-slice tests with behaviour tests: ordering, the late pass running only when the loop ended, and the budget never exceeding flush + 5 s.

- [ ] **Step 1: The adapter `respond` helper.** Validate the name before spawning.
- [ ] **Step 2: Runner `shut_down`, with the fake-based tests.**
- [ ] **Step 3: Run the green gate,** `linux-check.sh` and `docker/mount-e2e/run.sh`. The suite must still report "unclosed write after SIGTERM: saved". Commit per step.

### Task 20: Mount support modules (items 25, 26, test seams)

**Files:**
- Modify: `src/remote.rs` (`request_kinds!`, `Health`, `Hold`), `src/buffer.rs`, `src/content.rs`, `src/attr.rs`, `src/errno.rs`, `src/lib.rs`, `src/config.rs` (validation), `core/lookup.rs` (status format, block size), `Cargo.toml` (`test-seams` feature plus a self-referencing dev-dependency)
- Test: unit tests for `chunks_from` and `Lru`; existing tests

**Interfaces:**
- Produces:
  - `request_kinds!{…}` generates `enum RequestKind`, `RequestKind::ALL`, `label()`, and the counters `[AtomicU64; N]`. The status-file lines iterate `ALL` and keep today's exact text.
  - `fn chunks_from(&self, start: u64) -> impl Iterator<Item = io::Result<Bytes>> + '_`.
  - `struct Lru<K, V>`.
  - `pub fn file_size(meta: &EntryMeta) -> u64`.
  - `WriteState`'s `buffer`/`mode` are private, with transitions `start_append`, `replace_with_whole`, `rebase_append`, `mark_saved` that publish the size.
  - `Health { last_success: Option<Instant>, last_failure: Option<Instant> }` with `reachable()`.
  - Test seams (`Hold` and the core seams from review L9) behind `#[cfg(any(test, feature = "test-seams"))]`.

- [ ] **Step 1: Unit tests first** for `chunks_from` (empty buffer, an exact 1 MiB multiple, a ragged tail, a start mid-chunk) and for `Lru` (eviction order, re-touch). Run and confirm they fail.
- [ ] **Step 2: Implement and convert.** Also drop the dead `Http` timeout arm in `errno_for` only if the compiler and tests agree it is unreachable. If `reqwest` timeouts can still surface as `ClientError::Http`, keep it and leave a one-line comment explaining why.
- [ ] **Step 3: Narrow the visibility** (`pub(crate)`) of modules with no outside users. Check `mindmount-cli` and the tests.
- [ ] **Step 4: Run the green gate,** `linux-check.sh` and `docker/mount-e2e/run.sh --bench`. Commit by concern.

### Task 21: CLI cleanups (items 27, 28, 29, 34)

**Files:**
- Create: `crates/mindmount-cli/src/commands/{migrate,keys,token}.rs` (convert `commands.rs` into `commands/mod.rs`)
- Modify: `crates/mindmount-cli/src/main.rs`, `crates/mindmount-client/src/auth.rs` (`Auth::open` plus builders), `crates/mindmount-proto/src/path.rs` (`FromStr for FsPath`), and every `Auth::Open { … }` literal across the repo, tests included
- Test: CLI clap tests in `main.rs`; proto `FromStr` test

**Interfaces:**
- Produces:
  - `Auth::open(tenant: impl Into<String>) -> Auth`, plus `.as_principal(p)`, `.with_groups(g)` and `.with_scope(s)` (each returns `Auth`, only meaningful on `Open`).
  - `impl FromStr for FsPath` (same validation as `FsPath::parse`).
  - `trait Run { async fn run(self, ctx: &Ctx) -> anyhow::Result<()> }` per subcommand, using the CLI's existing error type.

- [ ] **Step 1: Write the clap tests.** `grep -l -c` fails to parse; `put` output with a missing version prints `version unknown` (test the formatting function). Run and confirm they fail.
- [ ] **Step 2: Implement.** Also make `ttl: u32`, give the dev defaults `DEV_*` constants, and move the mount-thread rationale comment next to its code.
- [ ] **Step 3: Use `Auth::open`** everywhere (`grep -rn "Auth::Open {" crates` should then match only the builder).
- [ ] **Step 4: Run the green gate and `linux-check.sh`.** Commit by concern; the behaviour fix is `fix(mindmount): reject grep -l with -c and show an unknown version`.

### Task 22: Test helpers and the e2e suite (items 30, 31), plus final verification

**Files:**
- Modify: `crates/mindmount-server/tests/common/mod.rs`, `crates/mindmount-testkit/src/lib.rs` (`p()`, `Clone` for `TestServer`, named constants, split `env()`), `crates/mindmount-mount/tests/common/mod.rs` and the duplicated name-listing and OpenMode helpers
- Modify: `docker/mount-e2e/{bench.py,conftest.py,test_*.py,run.sh}`
- Test: the whole workspace plus e2e

**Interfaces:**
- Produces:
  - `mindmount_testkit::p(&str) -> FsPath`;
  - `TestServer: Clone`;
  - `TestApp::spawn_with` delegates to `TestServer::spawn`;
  - SQL fixtures renamed `db_insert_link` / `db_insert_anchor`, using bound parameters;
  - `make_carrier` goes through the API where possible. If it must bypass the API, leave one comment explaining why.
  - Python: `@dataclass BenchResult`; `conftest.request_counts()` and `conftest.editor_save()` shared; `PAST_FRESHNESS_SECONDS` instead of `1.1`; `@pytest.mark.parametrize("mmap", [False, True])` for fsx; descriptive names instead of `l`/`m`.

- [ ] **Step 1: Server test helpers.** Run `cargo test --workspace`.
- [ ] **Step 2: Mount test helpers.**
- [ ] **Step 3: e2e Python.** Run `docker/mount-e2e/run.sh --bench`.
- [ ] **Step 4: Final full verification.**
  - Green gate, `linux-check.sh`, `docker/mount-e2e/run.sh --bench`.
  - Confirm the stack is torn down (`docker compose -p mindmount-mount-e2e ps` is empty).
  - Remove only this run's images and volumes, by name.
- [ ] **Step 5: Commit by concern.**

---

## Self-review notes

- **Spec coverage:**
  - items 1 → T2; 2 → T3; 3 → T4; 4 → T5; 5 → T6; 6 → T7; 7 and part of 8 → T8; the rest of 8 → T9;
  - 9 → T10; 10–11 → T11; 12–13 → T12;
  - 14–16 → T13; 17 → T14;
  - 18 → T17; 19 → T16; 20 and part of 22 → T15; 21 and the rest of 22 → T18;
  - 23–24 → T19; 25–26 → T20;
  - 27–29 and 34 → T21; 30–31 → T22; 32–33 → T1.
- **Ordering:**
  - T2 must precede T6.
  - T3 precedes T10, T13 and T14.
  - T13 precedes T14.
  - T15 precedes T16 (`Scope`).
  - T16 and T17 precede T18.
  - `Auth::open` (T21) depends on T14's `auth.rs`.
