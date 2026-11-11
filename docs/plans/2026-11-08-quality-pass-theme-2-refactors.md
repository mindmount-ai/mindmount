# Quality pass, theme 2 (clean-code refactors) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remove the structural debt the 2026-11-07 reviews found in production code: duplication, dead code, oversized functions and modules, one-user abstractions and module layering. Behaviour does not change.

**Architecture:**
- Four sections, run in this order: C (proto, client, CLI), A (server outside `store/`), S (server `store/`), M (mount).
- Inside each section, in-place refactors come first and file moves and splits come last, so each refactor is reviewed as a small diff before its file moves.
- Tests change only where a signature changes, or where an item asks for a test (C9, S3, S8, A5).

**Tech Stack:** Rust 2024; axum, sqlx (Postgres with RLS), utoipa; reqwest client; clap CLI; fuser mount; testcontainers through `mindmount-testkit`.

**Spec:** `docs/specs/2026-11-07-mindmount-quality-pass-design.md` (sections "Binding rules" and "Theme 2: clean-code refactors"). The evidence for every ID is in `docs/specs/2026-11-07-mindmount-quality-review.md`. Open bugs that some tasks touch are listed in `docs/specs/2026-11-08-mindmount-open-bugs.md`.

## Global Constraints

- No wire or API behaviour change. Status codes, JSON shapes and header names stay as they are. The OpenAPI document does not change; C1 and A8 prove this with a before/after dump.
  - Exception: an error message whose text is wrong today may change (`P-D02`). The error code and status stay the same.
  - The client crate's public Rust API may change (no users). The CLI's commands, flags and output do not change, except that the truncation note prints the wire name (`CC-D01`).
- External config keys and `MINDMOUNT_*` env vars do not change.
- Mount performance does not change: the e2e benchmark's request-count asserts must still pass.
- Mount lock order does not change: InodeLock → WriteState tokio mutex → std mutexes. A std mutex is never held across an await.
- Types and errors are theme 3: no newtypes, no enums in place of options or flags, no error-cause changes. A task that drifts into theme 3 is cut back.
- Every task leaves the workspace green:
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the task's own test filters while working, then `cargo test --workspace` before the commit;
  - for mount and CLI changes, also `docker/dev/linux-check.sh`.
- Mount code is never mounted on the macOS host. `adapter.rs` and `runner.rs` are Linux-only and are checked by `docker/dev/linux-check.sh`. `docker/mount-e2e/run.sh --bench` runs at the end of section M and at the end of the theme.
- Never run two `cargo test` at once.
- A test is deleted only when another test still covers its behaviour; the task names that test.
- No new dependencies or dev-dependencies. Integration tests stay one `tests/it` binary per crate. A temporary test file used for an OpenAPI dump is deleted before the commit.
- Follow the house style: match the surrounding code, comments only for a non-obvious why, named constants, early returns. Doc comments state the rule and its reason.
- Commits:
  - the message is `refactor(<crate>): <what changed>` (or `docs(...)` / `test(...)` when that is all the task does), ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`;
  - stage files by explicit path;
  - commit on branch `refactor/quality-pass-theme-2`, created from `main` at `a1606f2`;
  - never push or open a PR without the user's go-ahead.

---

## Task order and labels

Tasks are numbered 1–38 for execution. Each heading keeps its section label; the notes and cross-references inside a section use the labels. The order is binding.

| Tasks | Section | Labels |
|---|---|---|
| 1–9 | C: proto, client and CLI | C1–C9 |
| 10–17 | A: server outside `store/` | A1–A8 |
| 18–30 | S: server `store/` | S1–S13 |
| 31–38 | M: mount | M1–M8 |

## Cross-section interfaces

Line numbers in each section are those of `a1606f2`. A later task that edits a file an earlier section already changed names the code by its text, not by line.

| Produced by | Change | Used or touched by |
|---|---|---|
| C4 | `Auth::open_as(tenant, principal, groups: &[&str])` replaces `as_principal`, `with_groups` and `with_scope`; the `scope` field of `Auth::Open` and the testkit's `TestServer::open_auth` are removed | testkit, `server/tests/it/client_routes.rs`, `mount/tests/common/mod.rs`, `mount/src/test_support.rs` (all edited in C4) |
| C6 | `Connection::auth()` in the CLI | the CLI mount command (C6, C7) |
| A1 | `Caller.root` is removed; `bypasses_acl` reads the scopes | `store/history.rs` test helper (edited in A1) |
| A2 | `IngestLimits::new(&Config, inline_max)` | `store/edit.rs` inside `edit_file`'s closure (edited in A2, before S splits closures) |
| A5 | `config::bounded` page-size helper | `store/search.rs` (glob and grep) and `store/listing.rs` limit lines; S9 and S13 keep those lines as A5 leaves them, and S13 carries the import into `search/glob.rs` and `search/grep.rs` |
| A6 | `api::headers::text_header` → `header_text::text_header` | `auth/` |
| A7 | `tenancy::readable_ids` → `store::acl::get_readable_ids` | `api/` handler (keeps its name for the OpenAPI `operationId`) |
| S5 | `store::resolver::chain_sql()` → `store::node::nodes_at_paths_sql()` | `server/tests/query_plans.rs` (edited in S5) |
| S10 | `store::locks` → `store::advisory_locks` | `tests/it/locks.rs`, `tests/it/concurrency.rs` (edited in S10) |
| S12 | `store::node::stat` → `store::stat::stat` | `api/browse.rs` (edited in S12) |
| S13 | `BASENAME_PAGE_SQL`, `RANGE_PAGE_SQL` → `store::search::glob::`; `GREP_PAGE_SQL` → `store::search::grep::` | `server/tests/query_plans.rs` (edited in S13) |
| M4 | `remote::Health::reachable()` → `is_reachable()` | mount only |

## Decisions for the owner

- **P-D01 (C1) is narrowed.** The spec asks for one shared completion type that produces `complete` from `truncated_reason`. Serde can only do that with `#[serde(flatten)]`, and utoipa turns a flattened field into `allOf`, which changes three OpenAPI schemas (`GlobResponse`, `TreeResponse`, `GrepLine`). C1 therefore deletes the three `*Wire` mirror types and keeps `complete` as a field that the constructors fill. The OpenAPI document stays byte-identical. To get the full shared type instead, accept `allOf` in those three schemas, and C1 changes.

## Notes from the section authors

Each section starts with its authors' notes: the disposition of every ID (task, narrowed, or dropped with the reason), the rulings, and the order inside the section. Read them before the tasks they name.


### Section C: proto, client and CLI (tasks C1–C9)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`. Line numbers are those
of commit `a1606f2` (branch `refactor/quality-pass-theme-2`). Where a task's line numbers can have
shifted because an earlier task of this section edited the same file, the step names the code by
its text.

Commands used in this section (all from the repo root):

- proto unit tests: `cargo test -p mindmount-proto <filter>`
- client unit tests: `cargo test -p mindmount-client --lib <filter>`
- CLI unit tests: `cargo test -p mindmount-cli --bin mindmount <filter>` (the CLI is a bin-only crate)
- client integration tests (they live in the server's `it` binary, need Docker):
  `cargo test -p mindmount-server --test it -- client:: client_routes::`
- CLI integration tests: `cargo test -p mindmount-cli --test it <module>::` (needs Docker)
- Linux-only CLI code (`src/mount.rs`, the mount tests in `src/main.rs`) and mount test code:
  `docker/dev/linux-check.sh` (several minutes; run it in the background and wait for its
  completion notice)
- Every task ends with `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings` and
  `cargo test --workspace` (binding rule 5). Never run two `cargo test` at once.

**Notes**

Per-ID disposition:
- `P-D01`: narrowed, Task C1. Ruling: no shared completion type. The `*Wire` mirrors, their `From`
  impls and the three recompute tests go; `complete` stays a field filled by `GlobResponse::new`,
  `TreeResponse::new` and `GrepLine::summary`. Why: two keys (`complete`, `truncated_reason`) can
  come from one value only through `#[serde(flatten)]`, and utoipa-gen 6.0.1 turns a flattened
  field into an `allOf` schema (`utoipa-gen-6.0.1/src/component/schema.rs:477-530`). That changes
  the `GlobResponse`, `TreeResponse` and `GrepLine` schemas, and binding rule 1 forbids it (P-D01 in
  the spec does not name an OpenAPI change). Hand-written `ToSchema` impls for three types would be
  more code than the mirrors. utoipa ignores `#[serde(from)]`, so removing it leaves the document
  byte-identical (Task C1 verifies this with a before/after dump). **For the owner:** this drops the
  read-side recompute. A client that reads `complete: true` together with a `truncated_reason` now
  keeps the `complete` it read. `is_complete()` still follows the reason. Only a re-serialization
  (`mindmount --json glob/tree/grep`) of such an inconsistent answer differs, and the server never
  sends one. If you want the full shared type instead, it costs `allOf` in three schemas; say so and
  C1 changes. Server call sites do not change, so section C touches no server `src/` file.
- `P-D02`: Task C2.
- `CC-D01`: Task C9. It also fixes open bug B-24 completely: the notices go through the printer, and
  the reason prints as its wire name. The table's other point, that "`--json` output does not carry
  it", is already untrue: the JSON has `truncated_reason`, `more` and `next_cursor`. Update the
  open-bugs list after C9 lands.
- `CC-D02`: Task C8 (together with `R-client-cli-14`).
- `CC-D03`: Task C6 (narrowed as the review says: only `Connection::auth`, no `client_with`).
- `CC-D04`: Task C3 (narrowed as the review says: `send` checks the status after the attempt loop;
  `send_unchecked` serves `get_if_changed`).
- `CC-D05`: Task C4. Ruling: one constructor `Auth::open_as(tenant, principal, groups)` replaces
  `as_principal` and `with_groups`; `with_scope` and the `scope` field of `Auth::Open` go. Why:
  the spec wants groups to be impossible without a principal. With a builder, `with_groups` can be
  called on an open auth that has no principal. A constructor that takes both cannot be. A
  variant literal `Auth::Open { principal: None, groups: vec![..], .. }` can still express it;
  the `OpenIdentity` type split that closes this is theme 3, and is not done here.
- `R-client-cli-07`: narrowed, Task C5. Ruling: the retry rule and the error type are stated once
  on `Client`. Each public method gets one line: what it does, its retry class, and an error code
  only where a caller acts on it (`AlreadyExists`, `VersionConflict`). Methods whose existing doc
  already states the retry behaviour (`put_with`, `read`, `read_response`, `read_at`,
  `get_if_changed`, `read_range`, `list_all`) keep their docs.
- `R-client-cli-12`: Task C7. Ruling: `run_local` keeps its `connection` parameter, with
  `#[cfg_attr(not(all(feature = "mount", target_os = "linux")), allow(unused_variables))]` on that
  parameter. Why: only `mount` reads it, and `mount` exists only on Linux with the feature on. Moving
  the mount dispatch into `run` would need a second `unreachable!` arm and a shared exit-code helper,
  which is more code than the attribute.
- `R-client-cli-14`: Task C8 (the cat JSON block is rewritten together with CC-D02).

Ordering inside the section:
- C1 → C2 (both edit `crates/mindmount-proto`; independent in content, ordered to keep proto commits
  together).
- C3 → C4 → C5: C3 and C4 edit `transport.rs`, and C5 adds doc lines to the same methods and to
  `Client`. C5 identifies its sites by text.
- C6 → C7: both edit `crates/mindmount-cli/src/mount.rs` and `commands/mod.rs`.
- C8 → C9: C8 adds `json_line` and `Printer::print_json` in `output.rs`; C9 adds notices next to them.
- C9 uses `GlobResponse::new`, `TreeResponse::new` and `GrepLine::summary` in its tests. They exist
  today and C1 keeps them.

For other sections:
- No server `src/` file is touched by section C. The server's `store/tree.rs` and
  `store/search.rs` keep calling `TreeResponse::new`, `GlobResponse::new` and `GrepLine::summary`.
- C1 adds and then deletes a temporary test binary `crates/mindmount-server/tests/openapi_dump.rs`
  (nothing is committed). If section A changes the OpenAPI document later, the same dump can show the
  diff.
- C4 changes the client's public API, and test code in three crates: `mindmount-testkit`
  (`open_auth` removed, `client()`/`client_as()` rewritten),
  `crates/mindmount-server/tests/it/client_routes.rs:24`, and
  `crates/mindmount-mount/tests/common/mod.rs:133`. New: `Auth::open_as(tenant: impl Into<String>,
  principal: impl Into<String>, groups: &[&str]) -> Auth`. Removed: `Auth::as_principal`,
  `Auth::with_groups`, `Auth::with_scope`, `TestServer::open_auth`, and the `scope` field of
  `Auth::Open`.
- **Theme 3 overlap:** after C4 there are no `Auth` builder methods left. Theme 3's item "Client:
  the `Auth` builder methods that do nothing on some variants" is then gone. Only the optional
  `OpenIdentity` split remains for theme 3.
- C3 changes only `pub(crate)` client items (`Client::send`, new `Client::send_unchecked`).

---

### Task 1 (C1): proto: drop the `*Wire` mirrors of the glob, tree and grep responses (P-D01, narrowed)

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs`: `GlobResponse` and `GlobResponseWire` (`:321-356`),
  `TreeResponse` and `TreeResponseWire` (`:383-426`), `GrepLine`, `GrepLineWire` and the `From` impl
  (`:451-519`), tests `:659-685`.
- Temporary (created and deleted inside this task, never committed):
  `crates/mindmount-server/tests/openapi_dump.rs`.

**Interfaces:**
- Consumes: nothing new.
- Produces: unchanged public API: `GlobResponse::new(paths, truncated_reason)`,
  `GlobResponse::is_complete()`, `TreeResponse::new(entries, more, truncated_reason)`,
  `TreeResponse::is_complete()`, `GrepLine::summary(truncated_reason, skipped_blob_files,
  files_scanned)`. Removed (private): `GlobResponseWire`, `TreeResponseWire`, `GrepLineWire` and
  their `From` impls.

Behaviour pinned by existing tests (they must pass unchanged):
- `api::tests::complete_glob_response_keeps_its_wire_shape`,
  `api::tests::truncated_glob_response_keeps_its_wire_shape`,
  `api::tests::tree_response_keeps_its_wire_shape`,
  `api::tests::grep_summary_line_keeps_its_wire_shape` (serialization).
- CLI `commands::search::tests::search_commands_keep_their_json_contract` and
  `commands::files::tests::file_commands_keep_their_json_contract` (read and print again, exact JSON).
- Server `search::`, `tree::`, `isolation::`, `client_routes::tree_walks_the_folder_breadth_first`
  (through HTTP).

Deleted tests (they pin the read-side recompute that this task removes, see the Notes; no other test
covers it because the behaviour is gone): `completeness_follows_the_reason_whatever_the_wire_said`,
`a_tree_response_recomputes_complete_when_read`, `a_grep_summary_recomputes_complete_when_read`.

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

Run: `OPENAPI_OUT=target/openapi-before.json cargo test -p mindmount-server --test openapi_dump`
Expected: `test result: ok. 1 passed`; `target/openapi-before.json` exists and contains
`"GlobResponse"`.

- [ ] **Step 2: Remove the glob mirror**

In `crates/mindmount-proto/src/api.rs`, replace (`:321-351`)

```rust
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "GlobResponseWire")]
pub struct GlobResponse {
    pub paths: Vec<FsPath>,
    // Always `truncated_reason.is_none()`; kept as a field for the wire. Read `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

/// What a `GlobResponse` reads from the wire: `complete` is ignored and recomputed.
#[derive(Deserialize)]
struct GlobResponseWire {
    paths: Vec<FsPath>,
    truncated_reason: Option<TruncatedReason>,
}

impl From<GlobResponseWire> for GlobResponse {
    fn from(wire: GlobResponseWire) -> Self {
        Self::new(wire.paths, wire.truncated_reason)
    }
}

impl GlobResponse {
```

with

```rust
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobResponse {
    pub paths: Vec<FsPath>,
    // `new` sets it to `truncated_reason.is_none()`; kept as a field for the wire. Read
    // `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

impl GlobResponse {
```

`GlobResponse::new` and `is_complete` stay as they are.

- [ ] **Step 3: Remove the tree mirror**

Replace (`:383-409`)

```rust
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "TreeResponseWire")]
pub struct TreeResponse {
    pub entries: Vec<TreeEntry>,
    /// The folders whose listing was cut at `per_dir` children.
    pub more: Vec<FsPath>,
    // Always `truncated_reason.is_none()`; kept as a field for the wire. Read `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

/// What a `TreeResponse` reads from the wire: `complete` is ignored and recomputed.
#[derive(Deserialize)]
struct TreeResponseWire {
    entries: Vec<TreeEntry>,
    more: Vec<FsPath>,
    truncated_reason: Option<TruncatedReason>,
}

impl From<TreeResponseWire> for TreeResponse {
    fn from(wire: TreeResponseWire) -> Self {
        Self::new(wire.entries, wire.more, wire.truncated_reason)
    }
}

impl TreeResponse {
```

with

```rust
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeResponse {
    pub entries: Vec<TreeEntry>,
    /// The folders whose listing was cut at `per_dir` children.
    pub more: Vec<FsPath>,
    // `new` sets it to `truncated_reason.is_none()`; kept as a field for the wire. Read
    // `is_complete`.
    complete: bool,
    pub truncated_reason: Option<TruncatedReason>,
}

impl TreeResponse {
```

(The leading `/// A breadth-first walk, each folder's children in name order.` line above the
derive stays.)

- [ ] **Step 4: Remove the grep mirror**

In the `GrepLine` attributes (`:454`) change

```rust
#[serde(tag = "type", rename_all = "snake_case", from = "GrepLineWire")]
```

to

```rust
#[serde(tag = "type", rename_all = "snake_case")]
```

Delete the whole block from `/// What a \`GrepLine\` reads from the wire: a summary's \`complete\` is
ignored and recomputed.` through the closing `}` of `impl From<GrepLineWire> for GrepLine`
(`:476-519`: the `GrepLineWire` enum and its `From` impl). `impl GrepLine { pub fn summary(..) }`
stays.

- [ ] **Step 5: Delete the three recompute tests**

In the `tests` module delete the functions `completeness_follows_the_reason_whatever_the_wire_said`,
`a_tree_response_recomputes_complete_when_read` and `a_grep_summary_recomputes_complete_when_read`
(`:659-685`, each with its `#[test]` line).

- [ ] **Step 6: Run the proto and CLI tests**

Run: `cargo test -p mindmount-proto api::tests::`
Expected: all pass (the 4 wire-shape tests and `a_request_names_exactly_one_target`).

Run: `cargo test -p mindmount-cli --bin mindmount json_contract`
Expected: all pass (`search_commands_keep_their_json_contract`, `file_commands_keep_their_json_contract`
and the others that match).

- [ ] **Step 7: Prove the OpenAPI document did not change**

Run: `OPENAPI_OUT=target/openapi-after.json cargo test -p mindmount-server --test openapi_dump`
then `diff target/openapi-before.json target/openapi-after.json`
Expected: the test passes and `diff` prints nothing.

Then delete the temporary binary and the dumps:
`rm crates/mindmount-server/tests/openapi_dump.rs target/openapi-before.json target/openapi-after.json`.
`git status --short` must not list `openapi_dump.rs`.

- [ ] **Step 8: Run the server's search tests**

Run: `cargo test -p mindmount-server --test it -- search:: tree:: isolation:: client_routes::`
Expected: all pass.

- [ ] **Step 9: Lint and the whole workspace**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`.
Expected: clean; all pass.

- [ ] **Step 10: Commit**

```bash
git add crates/mindmount-proto/src/api.rs
git commit -m "refactor(proto): drop the wire mirrors of the glob, tree and grep responses

complete stays on the wire, set by the constructors. A response read
from the wire now keeps the complete it read; is_complete() still
follows truncated_reason. The OpenAPI document is unchanged.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2 (C2): proto: an encoded `/` in a URL segment is `SlashInSegment` (P-D02)

**Files:**
- Modify: `crates/mindmount-proto/src/path.rs:95-97` (`from_url_tail`), test `:320`.

**Interfaces:**
- Consumes: `PathError::SlashInSegment` (`path.rs:53-54`).
- Produces: nothing new. `FsPath::from_url_tail("a%2Fb")` returns `Err(PathError::SlashInSegment)`.
  The HTTP status and error code stay `400 invalid_path` (both variants go through
  `AppError::invalid_path`); only the message changes, from "path is not valid percent-encoded
  UTF-8" to "a path segment must not contain '/'". The mount does not match either variant
  (`crates/mindmount-mount/src/names.rs:107` maps only `TooLong`/`SegmentTooLong`).

- [ ] **Step 1: Change the test first**

In `crates/mindmount-proto/src/path.rs:320` change

```rust
        assert_eq!(FsPath::from_url_tail("a%2Fb"), Err(PathError::BadEncoding));
```

to

```rust
        assert_eq!(
            FsPath::from_url_tail("a%2Fb"),
            Err(PathError::SlashInSegment)
        );
```

Run: `cargo test -p mindmount-proto path::tests::`
Expected: one FAIL, with `left: Err(BadEncoding)` and `right: Err(SlashInSegment)`.

- [ ] **Step 2: Return the right variant**

In `from_url_tail` (`:95-97`) change

```rust
            if segment.contains('/') {
                return Err(PathError::BadEncoding);
            }
```

to

```rust
            if segment.contains('/') {
                return Err(PathError::SlashInSegment);
            }
```

- [ ] **Step 3: Run**

Run: `cargo test -p mindmount-proto path::tests::`
Expected: all pass.

Run: `cargo test -p mindmount-server --test it -- files_write:: scopes::`
Expected: all pass (`/v1/files/x%2Fy` still answers `400 invalid_path`; these tests check only the
status and code).

- [ ] **Step 4: Lint and the whole workspace**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`.
Expected: clean; all pass.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-proto/src/path.rs
git commit -m "refactor(proto): report an encoded slash in a segment as SlashInSegment

The code and status stay invalid_path/400; the message no longer
claims bad percent-encoding.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3 (C3): client: `send` checks the status after the attempts (CC-D04, narrowed)

**Files:**
- Modify: `crates/mindmount-client/src/transport.rs:235-251` (`send`), `:335-353` (`json`, `ndjson`).
- Modify: `crates/mindmount-client/src/endpoints/files.rs:131-137` (`delete_with`), `:164-172`
  (`read`), `:185-190` (`get_if_changed`), `:219-223` (`read_range`).
- Modify: `crates/mindmount-client/src/endpoints/admin.rs:75-81` (`delete_by_path`).

**Interfaces:**
- Consumes: `Buffered::checked(self) -> Result<Buffered>` (`transport.rs:113-120`), unchanged.
- Produces (crate-private):
  - `Client::send(&self, builder: RequestBuilder, call: Call) -> Result<Buffered>`: now returns only
    a success answer.
  - `Client::send_unchecked(&self, builder: RequestBuilder, call: Call) -> Result<Buffered>`: the
    old `send`, any status.

Why the check stays outside `attempts`: `is_transient` (`transport.rs:139-149`) retries only an
`Ok(answer)` with a `5xx`. A check inside the `send` closure would turn a `5xx` into
`Err(ClientError::Api)`, which is not transient, and server-error retries would stop.

Behaviour pinned by existing tests in `crates/mindmount-server/tests/it/client.rs`:
`reads_retry_transient_failures` (fails if the check moves into the loop),
`reads_give_up_after_the_attempt_limit`, `client_errors_are_not_retried`,
`unconditional_writes_are_not_retried`, `api_errors_carry_the_server_error_body`,
`conditional_and_ranged_reads` (the `304` path of `get_if_changed`), `round_trips_every_file_operation`
(`delete`); and `client_routes::set_acl_then_clear_acl_returns_to_inheritance` (`delete_by_path`).

- [ ] **Step 1: Run the pinning tests first**

Run: `cargo test -p mindmount-server --test it -- client:: client_routes::`
Expected: all pass (baseline).

- [ ] **Step 2: Split `send`**

In `transport.rs` replace (`:235-251`)

```rust
    /// Sends `builder` and reads the whole response inside each attempt: a connection that
    /// drops or stalls after the headers is retried like one that failed before them. A
    /// retried write is the same request, with the same `Idempotency-Key`.
    pub(crate) async fn send(&self, builder: RequestBuilder, call: Call) -> Result<Buffered> {
        let stall_timeout = self.config.stall_timeout;
```

with

```rust
    /// `send_unchecked`, then a non-success status becomes the server's error. The status is
    /// checked after the attempts: inside them a `5xx` must stay an answer, the one status
    /// `is_transient` retries.
    pub(crate) async fn send(&self, builder: RequestBuilder, call: Call) -> Result<Buffered> {
        self.send_unchecked(builder, call).await?.checked()
    }

    /// Sends `builder` and reads the whole response inside each attempt: a connection that
    /// drops or stalls after the headers is retried like one that failed before them. A
    /// retried write is the same request, with the same `Idempotency-Key`. Returns any status,
    /// for a caller that expects a non-success one (`304`).
    pub(crate) async fn send_unchecked(
        &self,
        builder: RequestBuilder,
        call: Call,
    ) -> Result<Buffered> {
        let stall_timeout = self.config.stall_timeout;
```

The rest of the old `send` body stays as it is.

- [ ] **Step 3: Drop the now-redundant `.checked()` calls**

`transport.rs`, in `json` and in `ndjson`, change

```rust
        let answer = self.send(builder, call).await?.checked()?;
```

to

```rust
        let answer = self.send(builder, call).await?;
```

`endpoints/files.rs`, `delete_with`: change

```rust
        self.send(builder, Call::metadata(opts.retry()))
            .await?
            .checked()?;
        Ok(())
```

to

```rust
        self.send(builder, Call::metadata(opts.retry())).await?;
        Ok(())
```

`endpoints/files.rs`, `read`: change

```rust
        Ok(self
            .send(builder, Call::stall(Retry::Yes))
            .await?
            .checked()?
            .body)
```

to

```rust
        Ok(self.send(builder, Call::stall(Retry::Yes)).await?.body)
```

`endpoints/files.rs`, `get_if_changed`: change

```rust
        let answer = self.send(builder, Call::stall(Retry::Yes)).await?;
```

to

```rust
        let answer = self
            .send_unchecked(builder, Call::stall(Retry::Yes))
            .await?;
```

(its later `let answer = answer.checked()?;` stays: it runs after the `304` check.)

`endpoints/files.rs`, `read_range`: change

```rust
        let answer = self
            .send(builder, Call::stall(Retry::Yes))
            .await?
            .checked()?;
```

to

```rust
        let answer = self.send(builder, Call::stall(Retry::Yes)).await?;
```

`endpoints/admin.rs`, `delete_by_path`: change

```rust
        self.send(builder, Call::metadata(Retry::No))
            .await?
            .checked()?;
        Ok(())
```

to

```rust
        self.send(builder, Call::metadata(Retry::No)).await?;
        Ok(())
```

Check: `grep -rn "checked()" crates/mindmount-client/src` lists only `Buffered::checked`'s
definition, its call in `send`, the one in `get_if_changed`, `Client::checked`'s definition and
its call in `stream_from`.

- [ ] **Step 4: Run**

Run: `cargo test -p mindmount-client --lib`
Expected: all pass.

Run: `cargo test -p mindmount-server --test it -- client:: client_routes::`
Expected: all pass.

- [ ] **Step 5: Lint and the whole workspace**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`.
Expected: clean; all pass.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-client/src/transport.rs crates/mindmount-client/src/endpoints/files.rs crates/mindmount-client/src/endpoints/admin.rs
git commit -m "refactor(client): send checks the status after the attempts

A new endpoint can no longer forget the check. get_if_changed, which
needs the 304, uses send_unchecked.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4 (C4): client: open-mode groups only with a principal; no scope (CC-D05)

**Files:**
- Modify: `crates/mindmount-client/src/auth.rs:9-85` (`Auth`, its builders, its `Debug`).
- Modify: `crates/mindmount-client/src/transport.rs:5-7` (imports), `:192-209` (`Client::request`),
  test `:440-450` (`each_auth_mode_sends_its_headers`).
- Modify: `crates/mindmount-testkit/src/lib.rs:237-255` (`client`, `client_as`, `open_auth`).
- Modify: `crates/mindmount-server/tests/it/client_routes.rs:20-26` (`user`).
- Modify: `crates/mindmount-mount/tests/common/mod.rs:131-135` (`behind_proxy_with`).

**Interfaces:**
- Consumes: `PRINCIPAL_HEADER`, `GROUPS_HEADER`, `TENANT_HEADER` (`mindmount_proto::wire`).
- Produces:
  - `pub fn Auth::open(tenant: impl Into<String>) -> Auth` (unchanged signature).
  - `pub fn Auth::open_as(tenant: impl Into<String>, principal: impl Into<String>, groups: &[&str]) -> Auth` (new).
  - `Auth::Open { tenant: String, principal: Option<String>, groups: Vec<String> }` (the `scope`
    field is gone).
  - Removed: `Auth::as_principal`, `Auth::with_groups`, `Auth::with_scope`,
    `TestServer::open_auth`.
  - `TestServer::client()` and `TestServer::client_as(principal, groups)` keep their signatures.

Behaviour pinned by: `transport::tests::each_auth_mode_sends_its_headers` (headers per auth mode;
it loses no case: no test sent a scope), `client_routes::` (the `user` helper), and every server
and mount test that uses `TestServer::client()` / `client_as`.

- [ ] **Step 1: Point the header test at the new constructor**

In `crates/mindmount-client/src/transport.rs` (test module, `:442-443`) change

```rust
                "open as a principal in groups",
                Auth::open("t").as_principal("ann").with_groups(["a", "b"]),
```

to

```rust
                "open as a principal in groups",
                Auth::open_as("t", "ann", &["a", "b"]),
```

Run: `cargo test -p mindmount-client --lib each_auth_mode_sends_its_headers`
Expected: compile error, `no function or associated item named open_as found for enum Auth`.

- [ ] **Step 2: Replace the builders with `open_as`**

In `crates/mindmount-client/src/auth.rs` replace `:9-62` (from `#[derive(Clone)]` on `Auth` through
the closing `}` of `impl Auth`) with

```rust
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
    },
}

impl Auth {
    /// Open mode in `tenant`, as root: no principal and no groups.
    pub fn open(tenant: impl Into<String>) -> Self {
        Self::Open {
            tenant: tenant.into(),
            principal: None,
            groups: vec![],
        }
    }

    /// Open mode in `tenant` as `principal`, in `groups`. Groups come only with a principal:
    /// the server refuses the groups header without the principal header.
    pub fn open_as(
        tenant: impl Into<String>,
        principal: impl Into<String>,
        groups: &[&str],
    ) -> Self {
        Self::Open {
            tenant: tenant.into(),
            principal: Some(principal.into()),
            groups: groups.iter().map(|group| (*group).to_owned()).collect(),
        }
    }
}
```

In the `Debug` impl (`:64-84`) change

```rust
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
```

to

```rust
            Self::Open {
                tenant,
                principal,
                groups,
            } => f
                .debug_struct("Open")
                .field("tenant", tenant)
                .field("principal", principal)
                .field("groups", groups)
                .finish(),
```

- [ ] **Step 3: Stop sending a scope**

In `crates/mindmount-client/src/transport.rs` change the import (`:5-7`)

```rust
use mindmount_proto::wire::{
    GROUPS_HEADER, IDEMPOTENCY_KEY_HEADER, PRINCIPAL_HEADER, SCOPE_HEADER, TENANT_HEADER,
};
```

to

```rust
use mindmount_proto::wire::{GROUPS_HEADER, IDEMPOTENCY_KEY_HEADER, PRINCIPAL_HEADER, TENANT_HEADER};
```

(run `cargo fmt --all` afterwards; it decides whether the list wraps), and in `Client::request` (`:192-209`) change

```rust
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
```

to

```rust
            Auth::Open {
                tenant,
                principal,
                groups,
            } => {
                let mut builder = builder.header(TENANT_HEADER, tenant);
                if let Some(principal) = principal {
                    builder = builder.header(PRINCIPAL_HEADER, principal);
                }
                if !groups.is_empty() {
                    builder = builder.header(GROUPS_HEADER, groups.join(","));
                }
                builder
            }
```

Run: `cargo test -p mindmount-client --lib`
Expected: all pass.

- [ ] **Step 4: The testkit builds its auth with the constructors**

In `crates/mindmount-testkit/src/lib.rs` replace `:237-255`

```rust
    /// Root in this tenant: no identity headers, so the ACL does not apply.
    pub fn client(&self) -> Client {
        Client::new(self.base_url.clone(), self.open_auth(None, &[]))
    }

    pub fn client_as(&self, principal: &str, groups: &[&str]) -> Client {
        Client::new(
            self.base_url.clone(),
            self.open_auth(Some(principal), groups),
        )
    }

    pub fn open_auth(&self, principal: Option<&str>, groups: &[&str]) -> Auth {
        let auth = Auth::open(self.tenant.clone()).with_groups(groups.iter().copied());
        match principal {
            Some(principal) => auth.as_principal(principal),
            None => auth,
        }
    }
```

with

```rust
    /// Root in this tenant: no identity headers, so the ACL does not apply.
    pub fn client(&self) -> Client {
        Client::new(self.base_url.clone(), Auth::open(self.tenant.clone()))
    }

    pub fn client_as(&self, principal: &str, groups: &[&str]) -> Client {
        Client::new(
            self.base_url.clone(),
            Auth::open_as(self.tenant.clone(), principal, groups),
        )
    }
```

- [ ] **Step 5: Update the two test call sites**

`crates/mindmount-server/tests/it/client_routes.rs` (`:21-26`), change

```rust
    Client::new(
        app.base_url.clone(),
        Auth::open(app.tenant.clone()).as_principal(principal),
    )
```

to

```rust
    Client::new(
        app.base_url.clone(),
        Auth::open_as(app.tenant.clone(), principal, &[]),
    )
```

`crates/mindmount-mount/tests/common/mod.rs` (`:131-135`, in `behind_proxy_with`), change

```rust
        let client = Client::with_config(
            proxy.url.clone(),
            server.open_auth(None, &[]),
            no_retry_config(),
        );
```

to

```rust
        let client = Client::with_config(
            proxy.url.clone(),
            Auth::open(server.tenant.clone()),
            no_retry_config(),
        );
```

(`Auth` is already imported there, `:6`.)

Check: `grep -rn "as_principal\|with_groups\|with_scope\|open_auth(" crates --include=*.rs` prints only
`crates/mindmount-server/tests/it/client.rs` lines with its own local `fn open_auth()` helper and its
callers (that helper is `Auth::open("t")` and is untouched).

- [ ] **Step 6: Run**

Run: `cargo test -p mindmount-server --test it -- client_routes:: client:: acl::`
Expected: all pass.

Run: `cargo test -p mindmount-mount --test it`
Expected: all pass.

- [ ] **Step 7: Lint, the whole workspace, Linux**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`, then `docker/dev/linux-check.sh` (mount test code changed; run it in the
background and wait for its completion notice).
Expected: clean; all pass; linux-check clean.

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-client/src/auth.rs crates/mindmount-client/src/transport.rs crates/mindmount-testkit/src/lib.rs crates/mindmount-server/tests/it/client_routes.rs crates/mindmount-mount/tests/common/mod.rs
git commit -m "refactor(client): open-mode groups come only with a principal

Auth::open_as(tenant, principal, groups) replaces as_principal and
with_groups, so the client cannot build groups without a principal,
which the server refuses. with_scope and the scope field had no caller.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5 (C5): client: public methods state what they do and their retry class (R-client-cli-07, narrowed)

**Files:**
- Modify: `crates/mindmount-client/src/transport.rs` (`pub struct Client`, `Client::new`,
  `Client::with_config`; `:151-166` before C3/C4).
- Modify: `crates/mindmount-client/src/endpoints/tree.rs`, `search.rs`, `batch.rs`, `history.rs`,
  `admin.rs`, `files.rs` (doc lines only).

**Interfaces:** none (doc comments only).

Doc-only task: no test pins a doc line. The retry classes below were read from each method's
`Call::..(Retry::..)` argument; a reviewer checks each line against that argument.

- [ ] **Step 1: State the rule once on `Client`**

In `transport.rs`, directly above `#[derive(Debug, Clone)]` of `pub struct Client`, insert

```rust
/// The mindmount HTTP client. Reads, searches and writes that carry an idempotency key are
/// retried on transient failures (a refused or dropped connection, a timeout, a `5xx`) as
/// `ClientConfig::retry` allows. A write without a key is sent once: after a lost success,
/// its retry would answer with a false `404`, `409` or `412`. A non-success status is
/// `ClientError::Api`, with the server's `ApiError` body when it sent one.
```

Above `pub fn new(` insert `/// A client with the default \`ClientConfig\`.` and above
`pub fn with_config(` insert `/// A client with \`config\`'s deadlines and retry policy.`

- [ ] **Step 2: Add one line to each undocumented method, and the retry class to documented ones**

Insert each line directly above the `pub async fn` named (identify by name; line numbers are from
`a1606f2`). "Append" means: add the sentence at the end of the last line of the existing doc.

`endpoints/tree.rs`:
- `stat` (`:15`): `/// The entry at \`path\`. Retried on transient failures; \`NotFound\` when it is missing or hidden from the caller.`
- `list` (`:22`): `/// One page of the folder's children, from \`cursor\` (the previous page's \`next_cursor\`). Retried on transient failures.`
- `move_with` (`:51`): two lines:
  `/// Moves \`request.from\` to \`request.to\`. Retried on transient failures only with \`idempotency_key\`.`
  `/// \`AlreadyExists\` when the destination exists without \`overwrite\`; \`VersionConflict\` when \`target_if_match\` no longer matches.`
- `move_path` (`:64`): `/// \`move_with\` without a target condition or a key: sent once.`
- `delete_folder` (`:79`, existing doc): append ` Sent once.`
- `set_metadata` (`:88`): `/// Replaces the entry's metadata. Sent once; \`VersionConflict\` when \`if_version\` no longer matches.`

`endpoints/search.rs`:
- `glob` (`:9`): `/// The paths under \`request.path\` that match \`request.pattern\`, cut short as \`truncated_reason\` says. Retried on transient failures, within \`search_timeout\`.`
- `tree` (`:14`): `/// A breadth-first walk under \`query.path\`, cut short as \`truncated_reason\` says. Retried on transient failures, within \`search_timeout\`.`
- `grep` (`:19`): `/// The matching lines or files, then the summary line. Retried on transient failures; each attempt reads the whole response.`

`endpoints/batch.rs`:
- `lookup` (`:19`): `/// The entries with these node ids or external keys, at their physical paths. Retried on transient failures.`
- `read_batch_page` (existing doc, `:24-26`): append ` Retried on transient failures.`
- `write_batch` (`:43`): `/// Writes every item or none, in one transaction. Sent once: it carries no idempotency key.`

`endpoints/history.rs`:
- `versions` (existing doc, `:12`): append ` Retried on transient failures.`
- `changes` (`:22`): `/// One page of the change log for \`path\` (its subtree with \`recursive\`), newest first. Retried on transient failures, within \`search_timeout\`.`
- `restore` (existing doc, `:42`): append ` Sent once.`

`endpoints/admin.rs`:
- `acl` (existing doc, `:20`): append ` Retried on transient failures.`
- `readable_ids` (`:28`): `/// The ACL carriers the caller may read (\`all\` for an unrestricted admin). Retried on transient failures.`
- `tenant_settings` (`:33`): `/// The tenant's stored overrides; \`None\` is the server default. Retried on transient failures.`
- `set_acl` (existing doc, `:38`): append ` Sent once.`
- `clear_acl` (existing doc, `:44`): append ` Sent once.`
- `put_anchor` (`:49`): `/// Makes \`request.path\` an anchor with its snapshot policy. Sent once.`
- `delete_anchor` (`:54`): `/// Removes the anchor at \`path\`. Sent once.`
- `create_link` (`:58`): `/// Creates a link at \`request.path\` to \`request.target\`. Sent once; \`AlreadyExists\` when the path is taken.`
- `delete_link` (`:63`): `/// Removes the link at \`path\`, not its target. Sent once.`
- `set_tenant_settings` (existing doc, `:67`): append ` Sent once.`

`endpoints/files.rs`:
- `put` (existing doc, `:81`): append ` Sent once: it carries no key.`
- `append` (existing doc, `:110-112`): add a fourth line
  `/// Retried on transient failures (it always carries \`idempotency_key\`); \`VersionConflict\` once the file is no longer at \`if_match\`.`
- `delete_with` (`:131`): `/// Deletes the file under \`opts.condition\`. Retried on transient failures only with \`opts.idempotency_key\`; \`VersionConflict\` when the condition fails.`
- `delete` (`:139`): `/// Deletes the file whatever its version. Sent once.`
- `edit` (`:236`): `/// Replaces \`request.old\` with \`request.new\` in the file. Sent once: an edit is not idempotent. \`VersionConflict\` when \`if_version\` no longer matches.`

Write each line as a normal `///` comment (the backslashes above only escape the backticks in this
plan). `cargo fmt` does not wrap comments; keep each line within 100 columns by breaking a long
sentence over two `///` lines, as the existing docs in these files do.

- [ ] **Step 3: Check every public method has a doc**

Run: `grep -B1 -n "pub async fn\|pub fn" crates/mindmount-client/src/endpoints/*.rs crates/mindmount-client/src/transport.rs | grep -v "pub(crate)"`
Expected: the line printed directly above every `pub fn` / `pub async fn` line is a `///` line;
none is a blank line or an `impl Client {` line.

- [ ] **Step 4: Lint, docs and the whole workspace**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo doc -p mindmount-client --no-deps` (expected: no warnings), then `cargo test --workspace`.
Expected: clean; all pass.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-client/src/transport.rs crates/mindmount-client/src/endpoints/tree.rs crates/mindmount-client/src/endpoints/search.rs crates/mindmount-client/src/endpoints/batch.rs crates/mindmount-client/src/endpoints/history.rs crates/mindmount-client/src/endpoints/admin.rs crates/mindmount-client/src/endpoints/files.rs
git commit -m "docs(client): state each method's job, retry class and notable errors

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6 (C6): cli: auth selection lives in `Connection::auth` (CC-D03, narrowed)

**Files:**
- Modify: `crates/mindmount-cli/src/commands/mod.rs:63-71` (`impl Connection`).
- Modify: `crates/mindmount-cli/src/mount.rs:77-85` (`auth`).

**Interfaces:**
- Consumes: `Auth::Bearer`, `Auth::open`, `Auth::TokenFile`.
- Produces: `pub fn Connection::auth(&self) -> Auth` (`--token` when given, else open mode in
  `--tenant`). `Connection::client(&self) -> Client` and `mount::auth(connection, args) -> Auth`
  keep their signatures.

Behaviour pinned by: `mount::tests::a_token_file_wins_over_a_token` (Linux-only: token file wins,
then bearer, then open), and every CLI integration test (`cargo test -p mindmount-cli --test it`),
which runs through `Connection::client` in open mode and with `--token`.

- [ ] **Step 1: Add `Connection::auth` and use it in `client`**

In `crates/mindmount-cli/src/commands/mod.rs` replace (`:63-71`)

```rust
impl Connection {
    pub fn client(&self) -> Client {
        let auth = match &self.token {
            Some(token) => Auth::Bearer(token.clone()),
            None => Auth::open(self.tenant.clone()),
        };
        Client::new(self.server.clone(), auth)
    }
}
```

with

```rust
impl Connection {
    /// `--token` when given; else open mode in `--tenant`.
    pub fn auth(&self) -> Auth {
        match &self.token {
            Some(token) => Auth::Bearer(token.clone()),
            None => Auth::open(self.tenant.clone()),
        }
    }

    pub fn client(&self) -> Client {
        Client::new(self.server.clone(), self.auth())
    }
}
```

- [ ] **Step 2: The mount reuses it**

In `crates/mindmount-cli/src/mount.rs` replace (`:77-85`)

```rust
/// A token file wins over `--token`; neither means open mode in `--tenant`.
fn auth(connection: &Connection, args: &MountArgs) -> Auth {
    match (&args.token_file, &connection.token) {
        (Some(file), _) => Auth::TokenFile(file.clone()),
        (None, Some(token)) => Auth::Bearer(token.clone()),
        (None, None) => Auth::open(connection.tenant.clone()),
    }
}
```

with

```rust
/// A token file wins over the connection's own auth.
fn auth(connection: &Connection, args: &MountArgs) -> Auth {
    args.token_file
        .clone()
        .map_or_else(|| connection.auth(), Auth::TokenFile)
}
```

- [ ] **Step 3: Run**

Run: `cargo test -p mindmount-cli --bin mindmount` and `cargo test -p mindmount-cli --test it`
Expected: all pass.

Run: `docker/dev/linux-check.sh` (in the background; wait for its completion notice). It runs the
Linux-only `mount::tests::a_token_file_wins_over_a_token`.
Expected: clean.

- [ ] **Step 4: Lint and the whole workspace**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`.
Expected: clean; all pass.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-cli/src/commands/mod.rs crates/mindmount-cli/src/mount.rs
git commit -m "refactor(cli): one Connection::auth for the API commands and the mount

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7 (C7): cli: drop the `Run` trait (R-client-cli-12)

**Files:**
- Modify: `crates/mindmount-cli/src/commands/mod.rs:33-36` (`trait Run`).
- Modify: `crates/mindmount-cli/src/commands/keys.rs:10`, `:30-31`; `token.rs:6`, `:39-40`;
  `migrate.rs:6`, `:20-21`.
- Modify: `crates/mindmount-cli/src/mount.rs:8`, `:40-48`.
- Modify: `crates/mindmount-cli/src/main.rs:6`, `:114-138` (`run_local`).

**Interfaces:**
- Produces: inherent `pub async fn run(self) -> anyhow::Result<()>` on `KeysCommand`,
  `TokenCommand` and `MigrateArgs`; inherent `pub async fn run(self, connection: &Connection) ->
  anyhow::Result<()>` on `MountArgs`. Removed: `commands::Run`.

Behaviour pinned by: CLI integration module `local::` (keys, token, migrate run through `main`),
`cargo test -p mindmount-cli --test it local::`, and `main::tests::cli_definition_is_valid`. The
mount dispatch compiles only on Linux: `docker/dev/linux-check.sh`.

- [ ] **Step 1: Remove the trait**

In `crates/mindmount-cli/src/commands/mod.rs` delete (`:33-36`)

```rust
/// A subcommand that does its work with the connection options it was given.
pub trait Run {
    async fn run(self, connection: &Connection) -> anyhow::Result<()>;
}

```

- [ ] **Step 2: Inherent `run` on each local command**

`commands/keys.rs`: change the import (`:10`)

```rust
use super::{Connection, DEV_KEYS_DIR, Run};
```

to

```rust
use super::DEV_KEYS_DIR;
```

and (`:30-31`)

```rust
impl Run for KeysCommand {
    async fn run(self, _connection: &Connection) -> anyhow::Result<()> {
```

to

```rust
impl KeysCommand {
    pub async fn run(self) -> anyhow::Result<()> {
```

`commands/token.rs`: change (`:6`)

```rust
use super::{Connection, DEV_AUDIENCE, DEV_ISSUER, DEV_SCOPE, DEV_TOKEN_TTL_SECONDS, Run};
```

to

```rust
use super::{DEV_AUDIENCE, DEV_ISSUER, DEV_SCOPE, DEV_TOKEN_TTL_SECONDS};
```

and (`:39-40`)

```rust
impl Run for TokenCommand {
    async fn run(self, _connection: &Connection) -> anyhow::Result<()> {
```

to

```rust
impl TokenCommand {
    pub async fn run(self) -> anyhow::Result<()> {
```

`commands/migrate.rs`: change (`:6`)

```rust
use super::{Connection, Run};
use crate::lifecycle;
```

to

```rust
use crate::lifecycle;
```

and (`:20-21`)

```rust
impl Run for MigrateArgs {
    async fn run(self, _connection: &Connection) -> anyhow::Result<()> {
```

to

```rust
impl MigrateArgs {
    pub async fn run(self) -> anyhow::Result<()> {
```

`mount.rs`: change (`:8`)

```rust
use crate::commands::{Connection, Run};
```

to

```rust
use crate::commands::Connection;
```

and (`:40-43`)

```rust
impl Run for MountArgs {
    /// The runner builds and blocks on its own tokio runtime. `spawn_blocking` threads carry
    /// this runtime's context, where that panics, so use a plain thread.
    async fn run(self, connection: &Connection) -> anyhow::Result<()> {
```

to

```rust
impl MountArgs {
    /// The runner builds and blocks on its own tokio runtime. `spawn_blocking` threads carry
    /// this runtime's context, where that panics, so use a plain thread.
    pub async fn run(self, connection: &Connection) -> anyhow::Result<()> {
```

- [ ] **Step 3: Dispatch without the trait**

In `crates/mindmount-cli/src/main.rs` change (`:6`)

```rust
use commands::{Respond, Run};
```

to

```rust
use commands::Respond;
```

and in `run_local` (`:114-123`) change

```rust
async fn run_local(command: Command, connection: &commands::Connection) -> ExitCode {
    let result = match command {
        Command::Serve { config } => {
            async { mindmount_server::app::serve(Config::load(config.as_deref())?).await }.await
        }
        Command::Migrate(args) => args.run(connection).await,
        Command::Keys { command } => command.run(connection).await,
        Command::Token { command } => command.run(connection).await,
```

to

```rust
async fn run_local(
    command: Command,
    // Only `mount` reads the connection, and it exists only on Linux with the feature on.
    #[cfg_attr(not(all(feature = "mount", target_os = "linux")), allow(unused_variables))]
    connection: &commands::Connection,
) -> ExitCode {
    let result = match command {
        Command::Serve { config } => {
            async { mindmount_server::app::serve(Config::load(config.as_deref())?).await }.await
        }
        Command::Migrate(args) => args.run().await,
        Command::Keys { command } => command.run().await,
        Command::Token { command } => command.run().await,
```

The `Command::Mount(args) => args.run(connection).await,` arm stays as it is.

- [ ] **Step 4: Run**

Run: `cargo test -p mindmount-cli --bin mindmount` and `cargo test -p mindmount-cli --test it local::`
Expected: all pass.

Run: `docker/dev/linux-check.sh` (in the background; wait for its completion notice).
Expected: clean (the mount arm and `MountArgs::run` compile with `--features mount`).

- [ ] **Step 5: Lint and the whole workspace**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`.
Expected: clean (no `unused_variables` on macOS); all pass.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-cli/src/commands/mod.rs crates/mindmount-cli/src/commands/keys.rs crates/mindmount-cli/src/commands/token.rs crates/mindmount-cli/src/commands/migrate.rs crates/mindmount-cli/src/mount.rs crates/mindmount-cli/src/main.rs
git commit -m "refactor(cli): drop the Run trait; only mount takes the connection

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8 (C8): cli: `cat --json` prints through `Printer::print_json` (CC-D02, R-client-cli-14)

**Files:**
- Modify: `crates/mindmount-cli/src/output.rs:24-28` (`Output::write_json` for `T`), `:35-59`
  (`Printer`).
- Modify: `crates/mindmount-cli/src/commands/cat.rs:15` (import), `:72-85` (the two `Text` impls),
  `:123-132` (the JSON block), test `:183-197` (`several_files_are_a_json_array`).

**Interfaces:**
- Produces:
  - `fn json_line<T: Serialize + ?Sized>(value: &T, out: &mut dyn Write) -> io::Result<()>`
    (private to `output.rs`).
  - `pub fn Printer::print_json<T: Serialize>(&self, value: &T) -> anyhow::Result<()>`.
- Removed: `impl Text for CatFile`, `impl Text for Vec<CatFile>`.

Behaviour pinned by CLI integration tests `cat::several_paths_print_in_order` (an array for several
paths), `cat::a_missing_path_is_reported_and_the_others_still_print` (an array of one when one of
two paths fails), `cat::at_reads_a_snapshot` and `cat::binary_content_is_base64_in_json` (a single
object for one path); unit tests `cat::tests::text_content_is_a_string`,
`cat::tests::non_utf8_content_is_base64`.

- [ ] **Step 1: Run the pinning tests first**

Run: `cargo test -p mindmount-cli --test it cat::`
Expected: all pass (baseline).

- [ ] **Step 2: One JSON writer and `print_json`**

In `crates/mindmount-cli/src/output.rs` change (`:24-28`)

```rust
impl<T: Serialize + Text> Output for T {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()> {
        serde_json::to_writer(&mut *out, self)?;
        writeln!(out)
    }
```

to

```rust
impl<T: Serialize + Text> Output for T {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()> {
        json_line(self, out)
    }
```

and directly after the closing `}` of that impl (before `pub struct Printer`) insert

```rust
/// `value` as one line of JSON.
fn json_line<T: Serialize + ?Sized>(value: &T, out: &mut dyn Write) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out)
}
```

In `impl Printer`, after `pub fn print(..) { .. }` (`:48-52`) insert

```rust
    /// Prints `value` as JSON, for a command with no text form of its result: `cat` streams
    /// the bytes in text mode and calls this only with `--json`.
    pub fn print_json<T: Serialize>(&self, value: &T) -> anyhow::Result<()> {
        json_line(value, &mut io::stdout().lock())?;
        Ok(())
    }
```

- [ ] **Step 3: `cat` uses it; the `Text` impls go**

In `crates/mindmount-cli/src/commands/cat.rs` change the import (`:15`)

```rust
use crate::output::{Printer, Reported, Text};
```

to

```rust
use crate::output::{Printer, Reported};
```

Delete `impl Text for CatFile { .. }` and `impl Text for Vec<CatFile> { .. }` (`:72-85`).

Replace the JSON block (`:123-132`)

```rust
    if printer.is_json() {
        match (requested, read.pop()) {
            (1, Some(only)) => printer.print(&only)?,
            (1, None) => {}
            (_, last) => {
                read.extend(last);
                printer.print(&read)?;
            }
        }
    }
```

with

```rust
    if printer.is_json() {
        if requested == 1 {
            if let Some(only) = read.pop() {
                printer.print_json(&only)?;
            }
        } else {
            printer.print_json(&read)?;
        }
    }
```

- [ ] **Step 4: The array unit test reads the serialized value**

`printed_json` takes `&dyn Output`, which `Vec<CatFile>` no longer is. In
`cat::tests::several_files_are_a_json_array` change

```rust
        assert_eq!(
            crate::output::tests::printed_json(&files),
```

to

```rust
        assert_eq!(
            serde_json::to_value(&files).unwrap(),
```

as the two other cat unit tests already do. (`print_json` and `Output::write_json` share
`json_line`, which every `printed_json` test exercises.)

- [ ] **Step 5: Run**

Run: `cargo test -p mindmount-cli --bin mindmount cat::` and `cargo test -p mindmount-cli --test it cat::`
Expected: all pass.

- [ ] **Step 6: Lint, the whole workspace, Linux**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`, then `docker/dev/linux-check.sh` (in the background).
Expected: clean; all pass; linux-check clean.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-cli/src/output.rs crates/mindmount-cli/src/commands/cat.rs
git commit -m "refactor(cli): cat --json prints through Printer::print_json

The Text impls of CatFile existed only to satisfy print's bound and
were never called: text-mode cat streams the bytes.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9 (C9): cli: notices go through the printer and name the wire reason (CC-D01)

**Files:**
- Modify: `crates/mindmount-cli/src/output.rs` (`Text`, `Output`, `Printer::print`, `code_name`
  `:98-104`, `render_error` `:89`, tests module).
- Modify: `crates/mindmount-cli/src/commands/files.rs:17` (import), `:263-282` (`Text for
  TreeResponse`), tests module.
- Modify: `crates/mindmount-cli/src/commands/search.rs:10` (import), `:84-120` (`Text for
  GrepResults`, `Text for GlobResponse`), tests module.
- Modify: `crates/mindmount-cli/src/commands/history.rs:58-79` (`Text for ChangesResponse`), tests
  module.

**Interfaces:**
- Produces:
  - `Text::notices(&self) -> Vec<String>` (default: none).
  - `Output::notices(&self) -> Vec<String>`.
  - `Printer::render_notices(&self, output: &dyn Output, err: &mut dyn Write) -> io::Result<()>`
    (private).
  - `pub fn truncated_notice(reason: TruncatedReason) -> String` in `output.rs`.
  - `fn wire_name<T: Serialize + std::fmt::Debug>(value: &T) -> String` (replaces `code_name`).
  - Test helper `pub(crate) fn noticed(json: bool, output: &dyn Output) -> String` in
    `output::tests`.
- Output change (allowed by binding rule 1 for CC-D01): `results truncated: Time` becomes
  `results truncated: time` (also `bytes`, `scopes`, `limit`). Every other notice text, and the
  stderr/stdout split, is unchanged; `--json` still prints no notice.

No test sees the notices today (they go straight to stderr). This task adds the tests listed in
step 1 and step 5.

- [ ] **Step 1: Add the tests (they fail to compile until step 2-4)**

In `crates/mindmount-cli/src/output.rs`, `tests` module, after `printed_json` insert

```rust
    /// What `printer` writes to stderr for `output`, after the result.
    pub(crate) fn noticed(json: bool, output: &dyn Output) -> String {
        let mut err = Vec::new();
        Printer::new(json).render_notices(output, &mut err).unwrap();
        String::from_utf8(err).unwrap()
    }
```

and at the end of the module add

```rust
    #[test]
    fn a_truncation_notice_names_the_reason_as_the_wire_does() {
        let cases = [
            (TruncatedReason::Time, "time"),
            (TruncatedReason::Bytes, "bytes"),
            (TruncatedReason::Scopes, "scopes"),
            (TruncatedReason::Limit, "limit"),
        ];
        for (reason, name) in cases {
            assert_eq!(
                truncated_notice(reason),
                format!("results truncated: {name}")
            );
        }
    }
```

In `crates/mindmount-cli/src/commands/search.rs`, `tests` module, insert
`use mindmount_proto::api::TruncatedReason;` as the first line of the first `use` group (directly
above `use mindmount_testkit::p;`), and change

```rust
    use crate::output::tests::{assert_json_round_trip, printed, printed_json};
```

to

```rust
    use crate::output::tests::{assert_json_round_trip, noticed, printed, printed_json};
```

Then add after `glob_prints_one_path_per_line`

```rust
    #[test]
    fn truncation_is_a_stderr_notice_in_text_mode_only() {
        let found = GlobResponse::new(vec![p("/w/a.md")], Some(TruncatedReason::Limit));
        assert_eq!(printed(false, &found), "/w/a.md\n");
        assert_eq!(noticed(false, &found), "results truncated: limit\n");
        assert_eq!(noticed(true, &found), "");

        let lines = GrepResults(vec![GrepLine::summary(Some(TruncatedReason::Time), 0, 1)]);
        assert_eq!(printed(false, &lines), "");
        assert_eq!(noticed(false, &lines), "results truncated: time\n");
        assert_eq!(noticed(false, &GrepResults(vec![summary()])), "");
    }
```

In `crates/mindmount-cli/src/commands/files.rs`, `tests` module, change

```rust
    use serde_json::json;

    use super::*;
    use crate::output::tests::{assert_json_round_trip, entry_wire};
```

to

```rust
    use mindmount_proto::api::TruncatedReason;
    use serde_json::json;

    use super::*;
    use crate::output::tests::{assert_json_round_trip, entry_wire, noticed};
```

and add after `tree_indents_by_depth_and_marks_folders`

```rust
    #[test]
    fn tree_notes_cut_folders_and_truncation_on_stderr() {
        let tree = TreeResponse::new(
            vec![],
            vec![FsPath::parse("/t/sub").unwrap()],
            Some(TruncatedReason::Bytes),
        );
        assert_eq!(crate::output::tests::printed(false, &tree), "");
        assert_eq!(
            noticed(false, &tree),
            "/t/sub: more entries than --per-dir\nresults truncated: bytes\n"
        );
    }
```

In `crates/mindmount-cli/src/commands/history.rs`, `tests` module, change

```rust
    use crate::output::tests::{ID_1, ID_2, assert_json_round_trip, printed};
```

to

```rust
    use crate::output::tests::{ID_1, ID_2, assert_json_round_trip, noticed, printed};
```

and add after `log_prints_time_actor_op_and_path_or_redacted`

```rust
    #[test]
    fn log_says_on_stderr_when_more_changes_exist() {
        let page = |next_cursor| ChangesResponse {
            changes: vec![],
            next_cursor,
        };
        assert_eq!(
            noticed(false, &page(Some(8))),
            "more changes exist; raise -n or narrow the query\n"
        );
        assert_eq!(noticed(false, &page(None)), "");
    }
```

Run: `cargo test -p mindmount-cli --bin mindmount notice`
Expected: compile errors (`render_notices`, `truncated_notice` not found).

- [ ] **Step 2: Notices in `Text` and `Output`; the printer writes them**

In `crates/mindmount-cli/src/output.rs`:

Add to the imports: `use mindmount_proto::api::TruncatedReason;` (next to the other
`mindmount_proto` imports).

Replace the `Text` trait (`:12-15`)

```rust
/// The human form of a command's result: one record per line, tab-separated fields.
pub trait Text {
    fn text(&self, out: &mut dyn Write) -> io::Result<()>;
}
```

with

```rust
/// The human form of a command's result: one record per line, tab-separated fields.
pub trait Text {
    fn text(&self, out: &mut dyn Write) -> io::Result<()>;

    /// Lines about the result that are not part of it (cut short, more pages). The printer
    /// writes them to stderr, so a pipe of the result stays clean; `--json` has the same facts
    /// as fields.
    fn notices(&self) -> Vec<String> {
        Vec::new()
    }
}
```

In `pub trait Output` add a third method after `write_text`:

```rust
    fn notices(&self) -> Vec<String>;
```

and in `impl<T: Serialize + Text> Output for T`, after `write_text`, add

```rust
    fn notices(&self) -> Vec<String> {
        Text::notices(self)
    }
```

Replace `Printer::print` (`:48-52`)

```rust
    pub fn print(&self, output: &dyn Output) -> anyhow::Result<()> {
        let mut out = io::stdout().lock();
        self.render(output, &mut out)?;
        Ok(())
    }
```

with

```rust
    pub fn print(&self, output: &dyn Output) -> anyhow::Result<()> {
        self.render(output, &mut io::stdout().lock())?;
        self.render_notices(output, &mut io::stderr().lock())?;
        Ok(())
    }
```

and after `fn render(..) { .. }` insert

```rust
    /// Text mode only: in `--json` the notices' facts are fields of the document.
    fn render_notices(&self, output: &dyn Output, err: &mut dyn Write) -> io::Result<()> {
        if self.json {
            return Ok(());
        }
        for notice in output.notices() {
            writeln!(err, "{notice}")?;
        }
        Ok(())
    }
```

- [ ] **Step 3: One wire-name helper and the truncation notice**

Replace `code_name` (`:97-104`)

```rust
/// The wire name of `code` (`not_found`), as the server's JSON spells it.
fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"))
}
```

with

```rust
/// The wire name of `value` (`not_found`, `time`), as the server's JSON spells it.
fn wire_name<T: Serialize + std::fmt::Debug>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{value:?}"))
}

/// The notice of a search or walk that the server cut short.
pub fn truncated_notice(reason: TruncatedReason) -> String {
    format!("results truncated: {}", wire_name(&reason))
}
```

In `render_error` change

```rust
            (false, Some(api)) => writeln!(out, "{}: {}", code_name(api.code), api.message),
```

to

```rust
            (false, Some(api)) => writeln!(out, "{}: {}", wire_name(&api.code), api.message),
```

`ErrorCode` is now used only by the tests module (`api_error`). Remove
`use mindmount_proto::error::ErrorCode;` from the top of `output.rs` and add the same line to the
`tests` module's imports (after `use serde_json::json;`), or the non-test build warns
`unused import`.

- [ ] **Step 4: The four `Text` impls return notices instead of printing them**

`crates/mindmount-cli/src/commands/files.rs`: change the import (`:17`)

```rust
use crate::output::{Done, Printer, Text, Written};
```

to

```rust
use crate::output::{Done, Printer, Text, Written, truncated_notice};
```

and in `impl Text for TreeResponse` replace

```rust
        for folder in &self.more {
            eprintln!("{folder}: more entries than --per-dir");
        }
        if let Some(reason) = self.truncated_reason {
            eprintln!("results truncated: {reason:?}");
        }
        Ok(())
    }
}
```

with

```rust
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        let cut_folders = self
            .more
            .iter()
            .map(|folder| format!("{folder}: more entries than --per-dir"));
        cut_folders
            .chain(self.truncated_reason.map(truncated_notice))
            .collect()
    }
}
```

`crates/mindmount-cli/src/commands/search.rs`: change the import (`:10`)

```rust
use crate::output::{Printer, Text};
```

to

```rust
use crate::output::{Printer, Text, truncated_notice};
```

In `impl Text for GrepResults` replace the two summary arms

```rust
                GrepLine::Summary {
                    truncated_reason: Some(reason),
                    ..
                } => eprintln!("results truncated: {reason:?}"),
                GrepLine::Summary { .. } => {}
```

with

```rust
                GrepLine::Summary { .. } => {}
```

and after that impl's `text` method (before its closing `}`) add

```rust

    fn notices(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|line| match line {
                GrepLine::Summary {
                    truncated_reason: Some(reason),
                    ..
                } => Some(truncated_notice(*reason)),
                _ => None,
            })
            .collect()
    }
```

In `impl Text for GlobResponse` replace

```rust
        if let Some(reason) = self.truncated_reason {
            eprintln!("results truncated: {reason:?}");
        }
        Ok(())
    }
}
```

with

```rust
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        self.truncated_reason
            .map(truncated_notice)
            .into_iter()
            .collect()
    }
}
```

`crates/mindmount-cli/src/commands/history.rs`, in `impl Text for ChangesResponse` replace

```rust
        if self.next_cursor.is_some() {
            eprintln!("more changes exist; raise -n or narrow the query");
        }
        Ok(())
    }
}
```

with

```rust
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        match self.next_cursor {
            Some(_) => vec!["more changes exist; raise -n or narrow the query".to_owned()],
            None => Vec::new(),
        }
    }
}
```

Check: `grep -rn "eprintln" crates/mindmount-cli/src` lists only the two `Error: {error:?}` lines in
`main.rs`.

- [ ] **Step 5: Run**

Run: `cargo test -p mindmount-cli --bin mindmount`
Expected: all pass, including `a_truncation_notice_names_the_reason_as_the_wire_does`,
`truncation_is_a_stderr_notice_in_text_mode_only`, `tree_notes_cut_folders_and_truncation_on_stderr`
and `log_says_on_stderr_when_more_changes_exist`.

Prove a new test sees the notice path: temporarily change the body of `render_notices` to
`return Ok(());` only, run `cargo test -p mindmount-cli --bin mindmount notice`, expect the three
command tests to FAIL (left `""`), then revert. `git diff crates/mindmount-cli/src/output.rs` must show
only this task's changes.

Run: `cargo test -p mindmount-cli --test it`
Expected: all pass.

- [ ] **Step 6: Lint, the whole workspace, Linux**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`, then
`cargo test --workspace`, then `docker/dev/linux-check.sh` (in the background).
Expected: clean; all pass; linux-check clean.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-cli/src/output.rs crates/mindmount-cli/src/commands/files.rs crates/mindmount-cli/src/commands/search.rs crates/mindmount-cli/src/commands/history.rs
git commit -m "refactor(cli): notices go through the printer and name the wire reason

Text::notices returns the stderr lines and Printer::print writes them
in text mode, so tests can see them. A truncation note now prints the
reason as the JSON spells it (time, not Time).

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Section A: server outside `store/` (tasks A1–A8)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`. Server paths are under
`crates/mindmount-server/`. Line numbers are those of `a1606f2` (before any theme 2 task); Section C
runs first, so re-locate each site by the code shown, not by the number.

**Notes**

- `SS-D01`: Task A1.
- `SS-D03`: Task A2. Narrowed: the evidence counted 3 copies, but the two `files.rs` copies were
  already merged into `ingest_limits` (`api/files.rs:196-204`). 2 sites remain: that function and
  `store/edit.rs:96-101`. The PUT path keeps its own settings fetch, as the spec says.
- `SS-D02`: Task A3. Narrowed: `CurrentContent` becomes `ingest::Stored`. No shared
  `current_content` helper: `read_text` checks the size before `blob_object_key`, so a shared
  helper would add a lookup it skips today (review "Second review").
- `SS-D05`: Task A5. All 7 copies get the helper, each in its current layer. Store files touched:
  `src/store/search.rs` (glob `:373-377`, grep `:844-848`) and `src/store/listing.rs:294-297`.
- `R-server-api-11`: Task A4. Narrowed to the 3 copies in `api/files.rs`. The other 13
  `max_link_hops` sites are in `store/` (Section S) and differ in shape (open a locked tx, take a
  `conn`, or hand the hops to a helper).
- `R-server-api-17`: Tasks A6 (`text_header`) and A7 (`readable_ids`). Split because a reviewer can
  take one move and reject the other.
- `R-server-api-18`: Task A8. Also covers the query `path` parameter ("Absolute path", 8 copies),
  which repeats the same way.
- Ruling: the page-size helper is `crate::config::bounded`, next to `require_positive`. Both
  `api/` and `store/` already depend on `config`, and the caps it applies are config values.
- Ruling: `text_header` moves to a new top-level module `src/header_text.rs`, not into `auth`.
  `api` uses it for non-auth headers (`external-key`, `If-Match`, `Content-Digest`), so it belongs to
  neither layer.
- Ruling: the moved `readable_ids` is named `store::acl::get_readable_ids(state: &AppState, ..)`.
  The handler is also named `readable_ids` and keeps its name (utoipa takes the OpenAPI
  `operationId` from it), and `get_` plus `&AppState` match the neighbour `get_acl`.
- Ruling: `Stored` keeps its name; the optional rename to `StoredContent` is naming churn across
  `store/write.rs`, `store/history.rs` and `tests/it/ingest.rs` for no reader gain.

**Ordering inside the section:** A2 → A3 → A4 (same `api/files.rs` functions), then A6 (it edits
the `files.rs` import block), then A8 last (it edits the `files.rs` `#[utoipa::path]` blocks).
A1, A5 and A7 are independent of the others.

**What other sections must know:**
- Section S: A1 edits `src/store/history.rs` (test helper `alice()`, `:542-551`). A2 edits
  `src/store/edit.rs:96-101`, inside the `edit_file` write closure that S splits. A5 edits
  `src/store/search.rs` (`glob` `:373-377`, `grep` `:844-848`), which S splits by feature, and
  `src/store/listing.rs:294-297`. A7 adds `get_readable_ids` to `src/store/acl.rs` after
  `readable_carriers_within_paths` (`:401-430`). S moves these lines verbatim.
- Section C: A5 edits the limit lines in `tree_handler` (`api/search.rs:55-71`) and in store
  `glob`/`grep`; C's response-building changes touch other lines of the same functions.
- Signatures: `auth::Caller` loses the pub field `root` (only the server crate uses it).
  `tenancy::readable_ids` is gone; use `store::acl::get_readable_ids`. `api::headers::text_header`
  is now `header_text::text_header`. New: `config::bounded`, `IngestLimits::new`,
  `openapi::params::{ContextHeader, IdempotencyHeader, FilePath, QueryPath}`. No change crosses
  crates.
- Theme 3 (`SS-D06` `Operation` bundle) will change the `Tenant`/`Access::new` shapes that A4's
  helper uses; A4 does not anticipate it.

---

### Task 10 (A1): remove `Caller.root` (SS-D01)

**Files:**
- Modify: `crates/mindmount-server/src/auth/mod.rs:49-75`
- Modify: `crates/mindmount-server/src/auth/open.rs:42-49,63,71,84`
- Modify: `crates/mindmount-server/src/auth/jwt.rs:410-417,502`
- Modify: `crates/mindmount-server/src/store/history.rs:542-551` (unit-test helper)
- Modify: `crates/mindmount-server/tests/it/access.rs:10-19,145-146`
- Modify: `crates/mindmount-server/tests/it/search.rs:223-230`

**Interfaces:**
- Consumes: `Caller::root(tenant: String) -> Caller`, `auth::ROOT_PRINCIPAL`.
- Produces: `Caller` without the field `root`. `Caller::bypasses_acl(&self) -> bool` is now
  `self.scopes.admin`. `Caller::root` keeps its signature.

- [ ] **Step 1: Name the pinning tests**

These cover the behaviour and must pass unchanged in meaning after the change:
`access::principal_named_root_gets_no_root_powers`, `auth::open::tests::no_headers_is_root_in_the_default_tenant`,
`auth::open::tests::identity_headers_behave_like_claims`, `auth::jwt::tests::accepts_a_valid_token`,
the `scopes::` table, `audit::` (uses `Caller::root`).

- [ ] **Step 2: Remove the field and simplify `bypasses_acl`** (`src/auth/mod.rs`)

Before:

```rust
    /// Allowed path prefixes from the token; `None` means unrestricted.
    pub paths: Option<Vec<FsPath>>,
    /// Open mode without identity headers: no ACL, no restrictions.
    pub root: bool,
}

impl Caller {
    pub fn root(tenant: String) -> Self {
        Self {
            tenant,
            principal: ROOT_PRINCIPAL.to_owned(),
            groups: Vec::new(),
            scopes: Scopes::all(),
            paths: None,
            root: true,
        }
    }

    pub fn bypasses_acl(&self) -> bool {
        self.root || self.scopes.admin
    }
```

After:

```rust
    /// Allowed path prefixes from the token; `None` means unrestricted.
    pub paths: Option<Vec<FsPath>>,
}

impl Caller {
    /// Open mode without identity headers: every scope and no path restriction, so the
    /// caller bypasses the ACL like any `fs:admin` caller.
    pub fn root(tenant: String) -> Self {
        Self {
            tenant,
            principal: ROOT_PRINCIPAL.to_owned(),
            groups: Vec::new(),
            scopes: Scopes::all(),
            paths: None,
        }
    }

    /// Only the scope grants the bypass, never the principal's name.
    pub fn bypasses_acl(&self) -> bool {
        self.scopes.admin
    }
```

- [ ] **Step 3: Drop `root: false` from every struct literal**

Delete the line `root: false,` (or `            root: false,`) at each of these sites; nothing else in the
literal changes:

| File | Literal |
|---|---|
| `src/auth/open.rs:48` | `Ok(Caller { tenant, principal, groups, scopes, paths: None, root: false })` |
| `src/auth/jwt.rs:416` | `Ok(Caller { tenant: claims.tenant, .., paths, root: false })` |
| `src/store/history.rs:549` | `fn alice() -> Caller` in `mod tests` |
| `tests/it/access.rs:17` | `fn caller(app, principal, groups, scope) -> Caller` |
| `tests/it/search.rs:229` | `let restricted = Caller { .. }` |

Check: `grep -rn "root: \(true\|false\)" crates/mindmount-server` prints nothing.

- [ ] **Step 4: Replace the `.root` reads in tests**

`src/auth/open.rs`, `mod tests`:
- line 63: `use crate::auth::Authenticate;` → `use crate::auth::{Authenticate, ROOT_PRINCIPAL};`
- line 71: `assert!(caller.root);` → `assert_eq!(caller.principal, ROOT_PRINCIPAL);`
  (the test already asserts `caller.bypasses_acl()` at line 73).
- line 84: `assert!(!caller.root);` → `assert!(!caller.bypasses_acl());`

`src/auth/jwt.rs:502`: `assert!(!caller.root);` → `assert!(!caller.bypasses_acl());`

`tests/it/access.rs:145-146`, in `principal_named_root_gets_no_root_powers`:

Before:

```rust
    let mut real_root = caller(&app, "root", &[], READ_WRITE_SCOPES);
    real_root.root = true;
```

After:

```rust
    let real_root = Caller::root(app.tenant.clone());
```

The test still shows the rule: the impostor (principal `root`, read-write scopes) is refused, and
only the caller the open authenticator builds passes. `Caller` is already imported in `access.rs`.

Check: `grep -rn "\.root\b" crates/mindmount-server/src crates/mindmount-server/tests | grep -v "FsPath::root\|app.root()\|\.root()"`
prints nothing.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --lib auth:: store::history::
cargo test -p mindmount-server --test it -- access:: search:: scopes:: audit::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

Expected: same pass count as before.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/auth/mod.rs crates/mindmount-server/src/auth/open.rs crates/mindmount-server/src/auth/jwt.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/tests/it/access.rs crates/mindmount-server/tests/it/search.rs
git commit -m "refactor(server): remove Caller.root, the admin scope alone bypasses the ACL

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 11 (A2): one `IngestLimits` constructor (SS-D03)

**Files:**
- Modify: `crates/mindmount-server/src/ingest.rs:9-31` (import, new `impl IngestLimits`)
- Modify: `crates/mindmount-server/src/api/files.rs:196-204` (`ingest_limits`)
- Modify: `crates/mindmount-server/src/store/edit.rs:96-101`

**Interfaces:**
- Consumes: `crate::config::Config` (`config.limits.upload.{max_file_bytes, upload_part_bytes}`,
  `config.blobs.prefix`), `EffectiveSettings::inline_text_max_bytes`.
- Produces: `pub fn IngestLimits::new(config: &Config, inline_max: usize) -> IngestLimits`.

- [ ] **Step 1: Name the pinning tests**

`files_write::` (PUT), `append::appending_past_the_inline_limit_or_a_nul_byte_makes_a_blob`,
`append::append_beyond_the_file_size_limit_is_413`, `edit::` (incl.
`an_edit_that_would_grow_past_the_cap_is_rejected_before_allocating`),
`settings::admin_sets_inline_limit_and_writes_follow_it`. `tests/it/ingest.rs` builds
`IngestLimits` by literal and does not change.

- [ ] **Step 2: Add the constructor** (`src/ingest.rs`)

Add the import after `use crate::blobs::{BlobKey, BlobStore, BlobUpload};`:

```rust
use crate::config::Config;
```

Add after `pub struct IngestLimits { .. }`:

```rust
impl IngestLimits {
    /// The server's upload limits with the tenant's inline threshold. The caller supplies
    /// `inline_max` because it comes from the tenant's settings, which `edit` already holds
    /// inside its transaction and `PUT` fetches on its own.
    pub fn new(config: &Config, inline_max: usize) -> Self {
        Self {
            inline_max,
            max_file_bytes: config.limits.upload.max_file_bytes,
            part_bytes: config.limits.upload.upload_part_bytes,
            key_prefix: config.blobs.prefix.clone(),
        }
    }
}
```

- [ ] **Step 3: Use it at both sites**

`src/api/files.rs:196-204`, before:

```rust
async fn ingest_limits(state: &AppState, tenant: Uuid) -> AppResult<IngestLimits> {
    let limits = &state.config.limits;
    Ok(IngestLimits {
        inline_max: state.settings(tenant).await?.inline_text_max_bytes,
        max_file_bytes: limits.upload.max_file_bytes,
        part_bytes: limits.upload.upload_part_bytes,
        key_prefix: state.config.blobs.prefix.clone(),
    })
}
```

After:

```rust
async fn ingest_limits(state: &AppState, tenant: Uuid) -> AppResult<IngestLimits> {
    let inline_max = state.settings(tenant).await?.inline_text_max_bytes;
    Ok(IngestLimits::new(&state.config, inline_max))
}
```

`src/store/edit.rs:96-101`, before:

```rust
                let ingest_limits = IngestLimits {
                    inline_max: settings.inline_text_max_bytes,
                    max_file_bytes: limits.upload.max_file_bytes,
                    part_bytes: limits.upload.upload_part_bytes,
                    key_prefix: state.config.blobs.prefix.clone(),
                };
```

After:

```rust
                let ingest_limits =
                    IngestLimits::new(&state.config, settings.inline_text_max_bytes);
```

(`limits` in `edit_file` stays: it still gives `edit_blob_max_bytes`.)

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it -- files_write:: append:: edit:: settings:: ingest::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

Expected: same pass count as before.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/ingest.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/store/edit.rs
git commit -m "refactor(server): build IngestLimits in one constructor for PUT and edit

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 12 (A3): append uses `ingest::Stored`, not a copy of it (SS-D02)

**Files:**
- Modify: `crates/mindmount-server/src/api/files.rs:26,29,598-602,625,641-644,653,662-663`

**Interfaces:**
- Consumes: `crate::ingest::Stored { Inline(String), Blob(BlobKey) }`.
- Produces: `load_for_append(..) -> AppResult<(NodeRow, Stored)>`,
  `current_content_stream(state, content: Stored, failure)`. Both are private. `CurrentContent` is
  deleted.

- [ ] **Step 1: Name the pinning tests**

`append::` (whole module: inline and blob bases, the blob-read failure path, the size checks).

- [ ] **Step 2: Replace the type**

- Delete `src/api/files.rs:598-602`:

  ```rust
  /// The file's content as it is now.
  enum CurrentContent {
      Inline(String),
      Blob(BlobKey),
  }
  ```

- Line 29: `use crate::ingest::{IngestLimits, ingest};` → `use crate::ingest::{IngestLimits, Stored, ingest};`
- Then rename in this file only:

  ```bash
  perl -pi -e 's/\bCurrentContent\b/Stored/g' crates/mindmount-server/src/api/files.rs
  ```

  This rewrites the return type of `load_for_append` (`:625`), the two constructors (`:642-643`),
  the parameter of `current_content_stream` (`:653`) and its two match arms (`:662-663`).
- `BlobKey` (line 26) is still used by `Payload::Blob` (`:257`); keep the import.

Check: `grep -n CurrentContent crates/mindmount-server/src/api/files.rs` prints nothing.

- [ ] **Step 3: Run**

```bash
cargo test -p mindmount-server --test it -- append::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-server/src/api/files.rs
git commit -m "refactor(server): append holds the current content as ingest::Stored

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 13 (A4): one resolve-then-check preamble in `files.rs` (R-server-api-11)

**Files:**
- Modify: `crates/mindmount-server/src/api/files.rs:15,41` (imports), `:46-61` (`preflight_write`),
  `:341-358` (`read_file`), `:618-637` (`load_for_append`)

**Interfaces:**
- Consumes: `Db::tenant_read_tx(Uuid) -> AppResult<Transaction<'static, Postgres>>`,
  `resolver::resolve`, `Access::new(Uuid, &Caller)`.
- Produces (private): `async fn resolve_in_read_tx<'t>(state: &AppState, tenant: &'t Tenant, path: &FsPath) -> AppResult<(Transaction<'static, Postgres>, Resolved, Access<'t>)>`.

- [ ] **Step 1: Name the pinning tests**

`files_write::` (preflight refusals before upload), `files_read::` (live and `at_change` reads),
`append::`, `concealment::` (not-found vs forbidden on these paths).

- [ ] **Step 2: Add the helper** (`src/api/files.rs`, just above `preflight_write`)

Imports:
- line 15: `use sqlx::PgConnection;` → `use sqlx::{PgConnection, Postgres, Transaction};`
- line 41: `use crate::store::resolver::{FollowFinal, resolve};` → `use crate::store::resolver::{FollowFinal, Resolved, resolve};`

```rust
/// Opens a read-only snapshot, resolves `path` in it (following a final link) and starts the
/// caller's access checks, which each caller then runs for its own need.
async fn resolve_in_read_tx<'t>(
    state: &AppState,
    tenant: &'t Tenant,
    path: &FsPath,
) -> AppResult<(Transaction<'static, Postgres>, Resolved, Access<'t>)> {
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    Ok((tx, resolved, Access::new(tenant.id, &tenant.caller)))
}
```

- [ ] **Step 3: Use it at the three sites**

`preflight_write`, before:

```rust
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant.id, &tenant.caller);
    access.check_single_file_write(&mut tx, &resolved).await?;
```

After:

```rust
    let (mut tx, resolved, mut access) = resolve_in_read_tx(state, tenant, path).await?;
    access.check_single_file_write(&mut tx, &resolved).await?;
```

`read_file`, before:

```rust
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        target.path(),
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant.id, &tenant.caller);
    let (node, _) = access
```

After:

```rust
    let (mut tx, resolved, mut access) = resolve_in_read_tx(state, tenant, target.path()).await?;
    let (node, _) = access
```

`load_for_append`, before:

```rust
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    let (node, _) = Access::new(tenant.id, &tenant.caller)
        .check_existing_file(&mut tx, &resolved, Need::Write)
        .await?;
```

After:

```rust
    let (mut tx, resolved, mut access) = resolve_in_read_tx(state, tenant, path).await?;
    let (node, _) = access
        .check_existing_file(&mut tx, &resolved, Need::Write)
        .await?;
```

Check: `grep -n "max_link_hops" crates/mindmount-server/src/api/files.rs` prints one line (the
helper).

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it -- files_write:: files_read:: append:: concealment::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/api/files.rs
git commit -m "refactor(server): share the resolve-then-check start of file reads, writes and appends

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 14 (A5): one page-size helper (SS-D05)

**Files:**
- Modify: `crates/mindmount-server/src/config.rs:194-199` (add after `require_positive`), `:596-` (`mod tests`)
- Modify: `crates/mindmount-server/src/api/search.rs:9-13,54-71` (`tree_handler`)
- Modify: `crates/mindmount-server/src/api/history.rs:11-14,38-41` (`changes_handler`)
- Modify: `crates/mindmount-server/src/store/search.rs:26,373-377` (`glob`), `:844-848` (`grep`)
- Modify: `crates/mindmount-server/src/store/listing.rs:11-13,294-297` (`list_page`)

**Interfaces:**
- Produces: `pub fn crate::config::bounded<T: Ord + From<u8>>(requested: Option<T>, default: T, max: T) -> T`.
  Generic because tree `depth` is `u32` and the others are `usize`.

- [ ] **Step 1: Pin the behaviour**

Existing: `tree::walks_breadth_first_with_depth_and_caps`, `browse::` (paging with `limit`),
`history::acl_rows_are_admin_only_and_pages_chain`, `search::grep_truncates_at_the_limit_and_rejects_bad_regex`,
`search::` glob tests with `limit`. None covers a max of 0, which is why the helper avoids `clamp`;
add this unit test to `mod tests` in `src/config.rs`:

```rust
    #[test]
    fn bounded_defaults_caps_and_never_returns_zero() {
        for (requested, default, max, expected) in [
            (None, 5_usize, 10, 5),
            (Some(20), 5, 10, 10),
            (Some(0), 5, 10, 1),
            (None, 5, 0, 1),
        ] {
            assert_eq!(
                bounded(requested, default, max),
                expected,
                "{requested:?} {default} {max}"
            );
        }
    }
```

- [ ] **Step 2: Add the helper** (`src/config.rs`, right after `fn require_positive`)

```rust
/// The requested size, or `default` when none is asked for, capped at `max` and at least 1.
/// It is `.min(max).max(1)`, not `clamp(1, max)`: `clamp` panics on a max of 0, and a
/// `Limits` built in code does not go through `validate`.
pub fn bounded<T: Ord + From<u8>>(requested: Option<T>, default: T, max: T) -> T {
    requested.unwrap_or(default).min(max).max(T::from(1))
}
```

- [ ] **Step 3: Use it at the seven sites**

`src/api/search.rs` — add `use crate::config::bounded;` after `use crate::app::AppState;`. In
`tree_handler`, before:

```rust
    let limits = &state.config.limits;
    let path = parse_query_path(&query.path)?;
    let depth = query
        .depth
        .unwrap_or(limits.listing.tree_default_depth)
        .min(limits.listing.tree_max_depth)
        .max(1);
    let per_dir = query
        .per_dir
        .unwrap_or(limits.listing.tree_per_dir)
        .min(limits.listing.list_max)
        .max(1);
    let limit = query
        .limit
        .unwrap_or(limits.listing.tree_max_entries)
        .min(limits.listing.tree_max_entries)
        .max(1);
```

After:

```rust
    let listing = &state.config.limits.listing;
    let path = parse_query_path(&query.path)?;
    let depth = bounded(
        query.depth,
        listing.tree_default_depth,
        listing.tree_max_depth,
    );
    let per_dir = bounded(query.per_dir, listing.tree_per_dir, listing.list_max);
    let limit = bounded(
        query.limit,
        listing.tree_max_entries,
        listing.tree_max_entries,
    );
```

(If Section C changed this handler, keep its changes; only these lines move.)

`src/api/history.rs` — add `use crate::config::bounded;` after `use crate::app::AppState;`. In
`changes_handler`, before:

```rust
        limit: query
            .limit
            .unwrap_or(DEFAULT_CHANGES_LIMIT)
            .clamp(1, MAX_CHANGES_LIMIT),
```

After (same result: `MAX_CHANGES_LIMIT` is 1000, so `clamp` never panicked here):

```rust
        limit: bounded(query.limit, DEFAULT_CHANGES_LIMIT, MAX_CHANGES_LIMIT),
```

`src/store/search.rs` — line 26: `use crate::config::Limits;` → `use crate::config::{Limits, bounded};`.
In `glob`, before:

```rust
    let limit = request
        .limit
        .unwrap_or(limits.search.glob_default)
        .min(limits.search.glob_max)
        .max(1);
```

After:

```rust
    let limit = bounded(
        request.limit,
        limits.search.glob_default,
        limits.search.glob_max,
    );
```

In `grep` (the `GrepPlan`/options literal), before:

```rust
        limit: request
            .limit
            .unwrap_or(limits.search.grep_default)
            .min(limits.search.grep_max)
            .max(1),
```

After:

```rust
        limit: bounded(
            request.limit,
            limits.search.grep_default,
            limits.search.grep_max,
        ),
```

`src/store/listing.rs` — add `use crate::config::bounded;` after `use crate::auth::Caller;`. In
`list_page`, before:

```rust
    let limit = limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .min(state.config.limits.listing.list_max)
        .max(1);
```

After:

```rust
    let limit = bounded(
        limit,
        DEFAULT_LIST_LIMIT,
        state.config.limits.listing.list_max,
    );
```

Run `cargo fmt --all` (it may join the short calls onto one line). Check:
`grep -rn "\.max(1)" crates/mindmount-server/src/api crates/mindmount-server/src/store` prints only
`store/budget.rs` (a duration, not a page size).

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --lib config::
cargo test -p mindmount-server --test it -- tree:: browse:: history:: search::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/config.rs crates/mindmount-server/src/api/search.rs crates/mindmount-server/src/api/history.rs crates/mindmount-server/src/store/search.rs crates/mindmount-server/src/store/listing.rs
git commit -m "refactor(server): one helper bounds every requested page size

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 15 (A6): `auth` no longer imports from `api` (R-server-api-17, part 1)

**Files:**
- Create: `crates/mindmount-server/src/header_text.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add the module)
- Modify: `crates/mindmount-server/src/api/headers.rs:94-104` (remove `text_header`), imports
- Modify: `crates/mindmount-server/src/api/files.rs:19-22`, `src/api/idempotency.rs:12`, `src/auth/open.rs:5`

**Interfaces:**
- Produces: `pub fn crate::header_text::text_header(headers: &HeaderMap, name: &str) -> AppResult<Option<String>>`
  (moved verbatim from `api::headers`; `api::headers::text_header` no longer exists).

- [ ] **Step 1: Name the pinning tests**

`auth::open::tests::` (identity headers), `errors::` and `files_write::` (non-ASCII header
refusals), `idempotency::`.

- [ ] **Step 2: Create `src/header_text.rs`**

```rust
//! Header parsing that both authentication and the HTTP handlers use. It sits below both, so
//! `auth` does not depend on `api`.

use axum::http::HeaderMap;

use crate::error::{AppError, AppResult};

/// The header's value as text, `None` when it is absent; `invalid_request` when it is not ASCII.
pub fn text_header(headers: &HeaderMap, name: &str) -> AppResult<Option<String>> {
    headers
        .get(name)
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .map_err(|_| AppError::invalid_request(format!("{name} must be ASCII")))
        })
        .transpose()
}
```

`src/lib.rs`: add `pub mod header_text;` between `pub mod error;` and `pub mod ingest;`.

- [ ] **Step 3: Move the callers**

- `src/api/headers.rs`: delete `pub fn text_header` (`:94-104`, with the blank line after it) and
  add `use crate::header_text::text_header;` after `use crate::error::{AppError, AppResult};`
  (the file still calls it at `:45`, `:107`, `:124`, `:157`).
- `src/api/files.rs:19-22`: remove `text_header` from the `super::headers::{..}` list and add
  `use crate::header_text::text_header;` after `use crate::error::{AppError, AppResult};`.
- `src/api/idempotency.rs:12`: `use super::headers::text_header;` → delete, and add
  `use crate::header_text::text_header;` in the `crate::` import group.
- `src/auth/open.rs:5`: `use crate::api::headers::text_header;` → `use crate::header_text::text_header;`

Check: `grep -rn "crate::api" crates/mindmount-server/src/auth` prints nothing.

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --lib auth:: api::headers::
cargo test -p mindmount-server --test it -- errors:: files_write:: idempotency::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/header_text.rs crates/mindmount-server/src/lib.rs crates/mindmount-server/src/api/headers.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/api/idempotency.rs crates/mindmount-server/src/auth/open.rs
git commit -m "refactor(server): move text_header below api so auth stops importing it

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 16 (A7): the readable-ids query lives in `store::acl` (R-server-api-17, part 2)

**Files:**
- Modify: `crates/mindmount-server/src/tenancy.rs:5,8,12-13,42-70` (remove)
- Modify: `crates/mindmount-server/src/store/acl.rs:3,10` (imports), after `:430` (add)
- Modify: `crates/mindmount-server/src/api/admin.rs:20,25,227-234`

**Interfaces:**
- Consumes: `store::access::readable_carrier_ids`, `store::acl::readable_carriers_within_paths`.
- Produces: `pub async fn store::acl::get_readable_ids(state: &AppState, tenant: Uuid, caller: &Caller) -> AppResult<ReadableIdsResponse>`.
  Removes `tenancy::readable_ids`.

- [ ] **Step 1: Name the pinning tests**

`acl::readable_ids_endpoint`, `acl::readable_ids_respect_the_token_paths`,
`access::readable_ids_list_root_and_group_carriers`, `client_routes::readable_ids_is_everything_for_root`.

- [ ] **Step 2: Add `get_readable_ids` to `src/store/acl.rs`**

Imports:
- line 3: `use mindmount_proto::api::{AclEntry, AclResponse, PrincipalType};` →
  `use mindmount_proto::api::{AclEntry, AclResponse, PrincipalType, ReadableIdsResponse};`
- line 10: `use super::access::Access;` → `use super::access::{Access, readable_carrier_ids};`

Insert right after `readable_carriers_within_paths` (after its closing `}` at `:430`). The body is
`tenancy::readable_ids` verbatim except the first line takes the db from `state`:

```rust
/// The carriers `caller` can read, narrowed to the token's `paths` when it has them.
pub async fn get_readable_ids(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
) -> AppResult<ReadableIdsResponse> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let response = match (&caller.paths, readable) {
        (None, None) => ReadableIdsResponse {
            all: true,
            ids: Vec::new(),
            paths: None,
        },
        (None, Some(ids)) => ReadableIdsResponse {
            all: false,
            ids,
            paths: None,
        },
        (Some(allowed), readable) => ReadableIdsResponse {
            all: false,
            ids: readable_carriers_within_paths(&mut tx, tenant, readable.as_deref(), allowed)
                .await?,
            paths: Some(allowed.clone()),
        },
    };
    tx.commit().await?;
    Ok(response)
}
```

- [ ] **Step 3: Remove it from `src/tenancy.rs`**

- Delete `:42-70` (the doc comment and `pub async fn readable_ids`).
- Line 5: `use mindmount_proto::api::{ReadableIdsResponse, TenantSettings};` → `use mindmount_proto::api::TenantSettings;`
- Delete line 8 `use crate::auth::Caller;`, line 12 `use crate::store::access::readable_carrier_ids;`
  and line 13 `use crate::store::acl::readable_carriers_within_paths;`.

- [ ] **Step 4: Point the handler at it** (`src/api/admin.rs`)

- line 20: `use crate::store::acl::{get_acl, remove_acl, set_acl};` → `use crate::store::acl::{get_acl, get_readable_ids, remove_acl, set_acl};`
- delete line 25 `use crate::tenancy;` (its only use is the call below).
- `:231-233`, before:

  ```rust
      Ok(Json(
          tenancy::readable_ids(&state.db, tenant, &caller).await?,
      ))
  ```

  After:

  ```rust
      Ok(Json(get_readable_ids(&state, tenant, &caller).await?))
  ```

The handler keeps its name `readable_ids` (the OpenAPI `operationId`).

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it -- acl:: access:: client_routes:: tenancy::
cargo test -p mindmount-server --test openapi
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/tenancy.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/api/admin.rs
git commit -m "refactor(server): move the readable-ids query from tenancy into store::acl

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 17 (A8): shared OpenAPI parameter definitions (R-server-api-18)

**Files:**
- Modify: `crates/mindmount-server/src/openapi.rs` (new `pub mod params` after `error_responses`)
- Modify the `params(..)` of these `#[utoipa::path]` blocks (lines at `a1606f2`; re-locate with
  `grep -n "params(" crates/mindmount-server/src/api/*.rs`):
  `api/files.rs:165,519,544,569,717`; `api/tree_ops.rs:40,75,96,116`; `api/batch.rs:18`;
  `api/history.rs:21,65`; `api/admin.rs:67,88,108,137,157,187,207`; `api/browse.rs:18,34`;
  `api/search.rs:46`.

**Interfaces:**
- Produces: `crate::openapi::params::{ContextHeader, IdempotencyHeader, FilePath, QueryPath}`, each
  `#[derive(utoipa::IntoParams)]`, used only inside `params(..)`.
- The OpenAPI document must stay byte-for-byte equal (binding rule 1).

- [ ] **Step 1: Pin the document**

There is no OpenAPI snapshot test; take one by hand. Add this temporary test at the end of
`src/openapi.rs` (do not commit it):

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

- [ ] **Step 2: Add the definitions** (`src/openapi.rs`, after `pub mod error_responses { .. }`)

The doc comment of each field is the parameter's OpenAPI `description`, so its text must stay
exactly as below (no trailing period).

```rust
/// Parameters many operations share, defined once. A handler lists them in `params(..)`
/// next to its own tuples, e.g. `params(FilePath, ContextHeader)`.
pub mod params {
    use utoipa::IntoParams;

    #[derive(IntoParams)]
    #[into_params(parameter_in = Header)]
    pub struct ContextHeader {
        /// JSON audit context recorded with the change
        #[param(rename = "x-mindmount-context")]
        pub context: Option<String>,
    }

    #[derive(IntoParams)]
    #[into_params(parameter_in = Header)]
    pub struct IdempotencyHeader {
        /// UUID naming this operation; a retry with the same key gets the first attempt's result
        #[param(rename = "idempotency-key")]
        pub key: Option<String>,
    }

    #[derive(IntoParams)]
    #[into_params(parameter_in = Path)]
    pub struct FilePath {
        /// File path without the leading slash, percent-encoded per segment
        pub path: String,
    }

    #[derive(IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct QueryPath {
        /// Absolute path
        pub path: String,
    }
}
```

- [ ] **Step 3: Replace the tuples**

In each file add `use crate::openapi::params::{..};` with the names it uses (next to its
`crate::openapi::error_responses` import). Replace only the tuples named here; every other tuple
stays where it is, so the parameter order is unchanged.

| Tuple (exact text today) | Becomes |
|---|---|
| `("x-mindmount-context" = Option<String>, Header, description = "JSON audit context recorded with the change")` | `ContextHeader` |
| `("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result")` | `IdempotencyHeader` |
| `("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment")` | `FilePath` |
| `("path" = String, Query, description = "Absolute path")` | `QueryPath` |

```bash
cd crates/mindmount-server/src/api
perl -pi -e 's/\("x-mindmount-context" = Option<String>, Header, description = "JSON audit context recorded with the change"\)/ContextHeader/g; s/\("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt\x27s result"\)/IdempotencyHeader/g; s/\("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"\)/FilePath/g; s/\("path" = String, Query, description = "Absolute path"\)/QueryPath/g' files.rs tree_ops.rs batch.rs history.rs admin.rs browse.rs search.rs
cd -
```

Imports per file:

| File | Add |
|---|---|
| `api/files.rs` | `use crate::openapi::params::{ContextHeader, FilePath, IdempotencyHeader};` |
| `api/tree_ops.rs` | `use crate::openapi::params::{ContextHeader, IdempotencyHeader};` |
| `api/batch.rs` | `use crate::openapi::params::ContextHeader;` |
| `api/history.rs` | `use crate::openapi::params::{ContextHeader, QueryPath};` |
| `api/admin.rs` | `use crate::openapi::params::{ContextHeader, QueryPath};` |
| `api/browse.rs` | `use crate::openapi::params::QueryPath;` |
| `api/search.rs` | `use crate::openapi::params::QueryPath;` |

Check: `grep -rn '"x-mindmount-context"\|"idempotency-key"\|"File path without\|description = "Absolute path"' crates/mindmount-server/src/api`
prints nothing (`history.rs:48`'s optional `path` with its own description stays a tuple).

- [ ] **Step 4: Diff the document**

```bash
OPENAPI_DUMP=$PWD/target/openapi-after.json cargo test -p mindmount-server --lib dump_openapi_for_diff
diff target/openapi-before.json target/openapi-after.json
```

Expected: no output. In utoipa-gen 6.0.1 a tuple `Header`/`Path` parameter and an `IntoParams`
field both set `option_is_nullable = true`, and both set it false for `Query`, so the schemas
should match. If the diff shows a difference for one struct, fix it with `#[param(..)]` on that
field (`nullable = false`, `required = ..`) until the diff is empty. If it cannot be made equal,
drop that struct, restore its tuples, and say so in the commit message.

Then delete the temporary `mod dump` and the two JSON files.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test openapi
cargo test -p mindmount-server --lib openapi::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/openapi.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/api/tree_ops.rs crates/mindmount-server/src/api/batch.rs crates/mindmount-server/src/api/history.rs crates/mindmount-server/src/api/admin.rs crates/mindmount-server/src/api/browse.rs crates/mindmount-server/src/api/search.rs
git commit -m "refactor(server): define the shared OpenAPI parameters once

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Section S: Server `store/` (tasks S1–S13)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`; server paths are under
`crates/mindmount-server/`. **Line numbers are those of `a1606f2`** (before any task of this plan).
Sections C and A run before this one and move lines, so every edit quotes the code it changes:
find the edit by the quoted code and use the line only as a hint.

Commands used below:

- server integration tests (need Docker): `cargo test -p mindmount-server --test it -- <module>::`
  (several module filters after `--` are fine);
- server unit tests: `cargo test -p mindmount-server --lib <path>::`;
- the query-plan guard: `cargo test -p mindmount-server --test query_plans`;
- every task ends with `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings` and
  `cargo test --workspace`. No task here touches mount or CLI code, so `docker/dev/linux-check.sh`
  is not needed.

Never run two `cargo test` at once.

**Notes**

Per-ID disposition:

- `SS-D07` (`item_index` stored twice): **S1**. Narrowed: the `item_index: None` in
  `resolver.rs::route_obstruction` stays (a struct literal must set the field); it now means "unset
  until the error is rendered", and nothing reads it before `into_response`.
- `R-server-store-04` (80–115-line write bodies): **S6** (`move_path`, `create_link`), **S7**
  (`write_locked` → `store_content` + `upsert_node`), **S9** (`glob` → `glob_scope`, `tree` →
  `visit_child`). Narrowed: the `TreeEntry` closure stays inside `visit_child` (a named builder is
  R-server-store-18, theme 3); `Destination::File` and its `.clone().ok_or_else(..)` stay
  (R-server-store-14, theme 3).
- `R-server-store-05` (duplicated SQL fragments): **S4** (subtree range predicate) and **S5**
  (`NODE_COLUMNS` loaders, `delete_node`, one `LinkRow`). Narrowed: `batch/lookup.rs` and
  `batch/read.rs` keep their own filters (lookup uses the shared `select_nodes`; the prefix walk
  selects an extra column and stays as is).
- `R-server-store-10` (`search.rs` three features; `impl Access` in four files): **S12** (Access
  methods into `access.rs`, `line_bytes` → `ndjson.rs`, `stat` → `stat.rs`) and **S13**
  (`search/{mod,glob,grep}.rs`). Narrowed: `edit::validate_metadata` stays where it is (see Ruling).
- `R-server-store-11` (duplicated small helpers): **S3**.
- `R-server-store-15` (names): **S10**, narrowed: `history::Scope` → `ChangeScope`,
  `search::Scope` → `SearchScope`, `batch/read.rs::Budget` → `ResponseBudget`,
  `Resolved.snapshots` → `keeps_snapshots`, `locks.rs` → `advisory_locks.rs`. The carrier rename
  (`acl_node_id`/`carrier` → `carrier_id` in Rust) is **moved to theme 3**: the evidence says "do it
  with R-server-store-01" (the `CarrierId` newtype), it touches about 96 sites, and theme 3's
  `FromRow` and typed-row work (R-server-store-06/07) rewrites the same fields again.
- `R-server-store-19` (hand-written `Ok/Err` re-wrapping): **S2**, the three sites the evidence
  names. The pass-through arms after a guard arm (`tree.rs:141`, `search.rs:220`,
  `resolver.rs:278`) are not re-wrapping and stay.
- `R-server-store-21` (field docs on the central types): **S11**.
- `R-server-store-23` (single-file and batch node column lists): **S8**, narrowed: one shared
  `NEW_FILE_COLUMNS` for both inserts plus a parity test; the two `UPDATE ... SET` lists stay
  separate (scalar parameters vs `unnest` columns), and the audit/snapshot steps stay separate
  (one row vs a multi-row insert). The parity test also compares the audit rows.

Rulings:

- **Ruling: in-place refactors first, structural moves last.** Order: S1–S3 small fixes; S4–S5
  SQL sharing; S6–S9 function splits (S7 before S8 so the column-list change lands in the new
  `upsert_node`; S9's `glob_scope` before the split so S13 moves it verbatim); S10 renames before
  S11 docs so docs are written once with the final names; S12 and S13 move code last, so a
  reviewer sees each refactor as a small diff in its old file before the files move. S13 (the
  biggest move) is last.
- **Ruling: the subtree predicate is shared as SQL text, not as a bind helper.** A `macro_rules!`
  (`in_subtree!`) yields a string literal, so the `pub const` queries that `tests/query_plans.rs`
  checks stay `&'static str` (`concat!`). The three binds (`root`, `lower`, `upper` as `$2..$4`)
  stay at each call site: a `bind_to` helper would need a trait over sqlx's three query types for
  three lines.
- **Ruling: `move_locked` and `create_link_locked` name paths through `Resolved::requested`.**
  `resolve` sets `requested` to the path it was given, so `source.requested == from`,
  `destination.requested == to`, `link.requested == path`, `goal.requested == target`. This keeps
  both functions within clippy's 7-argument limit; the values (errors, response, idempotency
  record) are identical.
- **Ruling: `with_audit_fields` takes a `serde_json::Value` object.** All three callers pass a
  `json!({..})` literal; `audit` stores `jsonb`, so key order does not matter.
- **Ruling: `edit::validate_metadata` stays in `edit.rs`.** The batch write reuses the single-file
  metadata endpoint's validator; moving it only relocates one import.
- **Ruling: `stat` goes to a new `store/stat.rs`.** It answers for files, links and folders, so
  `files.rs` would be a wrong home; it also removes `node.rs`'s dependency on `resolver` and
  `access`.

Dependencies on other sections:

- **Section A, `SS-D05`** changes the `let limit = ...` lines in `store/search.rs` (`glob` and
  `grep`) and `store/listing.rs` to the page-size helper. S9 and S13 keep those lines exactly as
  Section A left them, and S13 carries the helper's `use` line into `glob.rs`/`grep.rs`.
- **Section C, `P-D01`** may change how `GlobResponse`, `TreeResponse` and the grep summary are
  built. S9 and S13 do not touch those lines; S13 moves them verbatim.
- Section A may also edit `src/error.rs`; S1 quotes its code, so it applies on top.

Interfaces other code must know (all server-internal; `tests/query_plans.rs` and the `it` binary
are updated in the task that changes them):

- `store::resolver::chain_sql()` becomes `store::node::nodes_at_paths_sql()` (S5).
- `store::search::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL}` move to `store::search::glob::`,
  `GREP_PAGE_SQL` to `store::search::grep::`; `SCOPES_SQL`, `glob`, `grep` keep their paths (S13).
- `store::locks` becomes `store::advisory_locks` (S10).
- `store::node::stat` becomes `store::stat::stat` (S12).
- New: `Precondition::if_version(Option<i64>)`, `RequestContext::with_audit_fields(Value)` (S3);
  `node::{select_nodes, fetch_nodes, fetch_nodes_at, delete_node, LinkRow}` (S5);
  `write::NEW_FILE_COLUMNS` (S8); `access::is_readable` (S12).
- `Resolved.snapshots` becomes `Resolved.keeps_snapshots` (S10).

---

### Task 18 (S1): `item_index` is copied into the obstruction once, when the error is rendered (SS-D07)

**Files:**
- `crates/mindmount-server/src/error.rs` (`Obstruction.item_index` 53, `obstructed_by` 83-89,
  `with_item_index` 96-102, `into_response` 192-218, unit tests 244-320)
- `crates/mindmount-server/tests/it/resolver.rs` (234, 249)

**Interfaces:**
- Consumes: `AppError`, `Obstruction` (unchanged fields).
- Produces: same signatures. Behaviour: `AppError::obstruction.item_index` is `None` until
  `into_response`, which copies `AppError::item_index` into the response extension. Only the
  extension (read by the concealment middleware) used the copy.

- [ ] **Step 1: Name the tests that pin the behaviour**

End to end: `batch::a_hidden_file_ancestor_is_not_found_at_the_item` (a concealed batch error keeps
`item_index`). Unit: `error::tests::concealed_obstruction_is_not_found_at_the_requested_path_with_the_item_index`
and `error::tests::with_item_index_keeps_the_obstruction_in_sync_in_either_order` (both rewritten in
Step 3 to read the rendered extension). `batch/read.rs::item_error_code` reads
`error.obstruction` before rendering but uses only the answer's `code`, so the index there does not
matter.

- [ ] **Step 2: Change `error.rs`**

`Obstruction` field (line 53), before:

```rust
    /// Physical path of the node that caused the error.
    pub path: FsPath,
    pub item_index: Option<usize>,
}
```

after:

```rust
    /// Physical path of the node that caused the error.
    pub path: FsPath,
    /// The batch item the error names. Set from `AppError::item_index` when the error is
    /// rendered (`into_response`); unset before.
    pub item_index: Option<usize>,
}
```

`obstructed_by`, before:

```rust
    pub fn obstructed_by(mut self, obstruction: Obstruction) -> Self {
        self.obstruction = Some(Box::new(Obstruction {
            item_index: self.item_index,
            ..obstruction
        }));
        self
    }
```

after:

```rust
    pub fn obstructed_by(mut self, obstruction: Obstruction) -> Self {
        self.obstruction = Some(Box::new(obstruction));
        self
    }
```

`with_item_index`, before:

```rust
    pub fn with_item_index(mut self, index: usize) -> Self {
        self.item_index = Some(index);
        if let Some(obstruction) = &mut self.obstruction {
            obstruction.item_index = Some(index);
        }
        self
    }
```

after:

```rust
    pub fn with_item_index(mut self, index: usize) -> Self {
        self.item_index = Some(index);
        self
    }
```

`into_response`, before:

```rust
        if let Some(obstruction) = self.obstruction {
            response.extensions_mut().insert(*obstruction);
        }
        response
```

after:

```rust
        if let Some(mut obstruction) = self.obstruction {
            obstruction.item_index = self.item_index;
            response.extensions_mut().insert(*obstruction);
        }
        response
```

- [ ] **Step 3: Rewrite the two unit tests in `error.rs`**

Replace `with_item_index_keeps_the_obstruction_in_sync_in_either_order` with:

```rust
    #[test]
    fn the_rendered_obstruction_carries_the_item_index_in_either_order() {
        let before = AppError::not_a_directory("/a/b/c")
            .obstructed_by(obstruction_at("/a/b"))
            .with_item_index(3);
        let after = AppError::not_a_directory("/a/b/c")
            .with_item_index(3)
            .obstructed_by(obstruction_at("/a/b"));

        for error in [before, after] {
            let response = error.into_response();
            let obstruction = response.extensions().get::<Obstruction>().unwrap();
            assert_eq!(obstruction.item_index, Some(3));
        }
    }
```

Replace the body of `concealed_obstruction_is_not_found_at_the_requested_path_with_the_item_index`:

```rust
    #[test]
    fn concealed_obstruction_is_not_found_at_the_requested_path_with_the_item_index() {
        let response = AppError::not_a_directory("/a/b/c")
            .with_item_index(2)
            .obstructed_by(obstruction_at("/a/b"))
            .into_response();

        let concealed = response
            .extensions()
            .get::<Obstruction>()
            .unwrap()
            .concealed();

        assert_eq!(concealed.code, ErrorCode::NotFound);
        assert_eq!(concealed.path.as_deref(), Some("/a/b/c"));
        assert_eq!(concealed.item_index, Some(2));
        assert!(concealed.obstruction.is_none());
    }
```

- [ ] **Step 4: Drop the two pre-render asserts in `tests/it/resolver.rs`**

In `batch_resolution_errors_keep_their_obstruction_and_name_the_item`, delete these two lines
(the `error.item_index` asserts just above them stay, and the obstruction's carrier and path
asserts stay):

```rust
    assert_eq!(obstruction.item_index, Some(1));
```

```rust
    assert_eq!(obstruction.item_index, Some(2));
```

Covering tests for the deleted lines: `error::tests::the_rendered_obstruction_carries_the_item_index_in_either_order`
and `batch::a_hidden_file_ancestor_is_not_found_at_the_item`.

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --lib error::
cargo test -p mindmount-server --test it -- resolver:: batch:: concealment::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/error.rs crates/mindmount-server/tests/it/resolver.rs
git commit -m "refactor(server): copy an error's item index into its obstruction once, when rendered

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 19 (S2): no hand-written `Ok/Err` re-wrapping (R-server-store-19)

**Files:**
- `crates/mindmount-server/src/store/idempotency.rs` (`still_writable` 192-217)
- `crates/mindmount-server/src/store/batch/write.rs` (`write_nodes` 270-306)
- `crates/mindmount-server/src/store/batch/read.rs` (`read_item` 168-186)

**Interfaces:**
- Produces (all private): `idempotency::check_writable(conn: &mut PgConnection, access: &mut Access<'_>, path: &FsPath, follow: FollowFinal, max_hops: u8) -> AppResult<()>`;
  `batch::write::apply_writes(conn: &mut PgConnection, tenant: Uuid, request: &RequestContext, updates: &[&Prepared<'_>], inserts: &[&Prepared<'_>]) -> Result<HashMap<String, Uuid>, sqlx::Error>`;
  `batch::read::readable_file(conn: &mut PgConnection, access: &mut Access<'_>, resolved: AppResult<Resolved>) -> AppResult<(NodeRow, Perm)>`.

- [ ] **Step 1: Name the tests that pin the behaviour**

- `still_writable`: `idempotency::a_replay_never_answers_for_a_put_the_caller_can_no_longer_see`,
  `..._for_a_delete_...`, `..._for_a_move_...`.
- `write_nodes`: `batch::a_key_claimed_by_a_concurrent_write_is_an_external_key_conflict`,
  `batch::creates_and_updates_in_one_transaction`.
- `read_item`: `batch::read_batch_by_paths_reports_per_item_errors`,
  `batch::item_errors_do_not_reveal_unreadable_files`.

- [ ] **Step 2: `idempotency.rs`**

Before:

```rust
    let max_hops = state.config.limits.links.max_link_hops;
    let mut access = Access::new(tenant, caller);
    for path in operation.paths() {
        let checked = match resolve(conn, tenant, path, operation.follow_final(), max_hops).await {
            Ok(resolved) => access.check(conn, &resolved, Need::Write).await.map(|_| ()),
            Err(error) => Err(error),
        };
        match checked {
            Ok(()) => {}
            Err(error) if error.is_system_failure() => return Err(error),
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}
```

After:

```rust
    let max_hops = state.config.limits.links.max_link_hops;
    let mut access = Access::new(tenant, caller);
    for path in operation.paths() {
        match check_writable(conn, &mut access, path, operation.follow_final(), max_hops).await {
            Ok(()) => {}
            Err(error) if error.is_system_failure() => return Err(error),
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}

/// The route and write checks on one path of a keyed operation.
async fn check_writable(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    path: &FsPath,
    follow: FollowFinal,
    max_hops: u8,
) -> AppResult<()> {
    let resolved = resolve(conn, access.tenant, path, follow, max_hops).await?;
    access.check(conn, &resolved, Need::Write).await?;
    Ok(())
}
```

(`FsPath`, `FollowFinal`, `resolve`, `Need` are already imported.)

- [ ] **Step 3: `batch/write.rs`**

In `write_nodes`, before:

```rust
    let mut savepoint = conn.begin().await?;
    let written = match apply_updates(&mut savepoint, tenant, request, &updates).await {
        Ok(()) => apply_inserts(&mut savepoint, tenant, request, &inserts).await,
        Err(error) => Err(error),
    };
    let inserted = match written {
```

After:

```rust
    let mut savepoint = conn.begin().await?;
    let inserted = match apply_writes(&mut savepoint, tenant, request, &updates, &inserts).await {
```

(the three match arms below stay as they are). Add after `write_nodes`:

```rust
/// The updates, then the inserts (keyed by physical path to their new ids): what the savepoint
/// holds.
async fn apply_writes(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    updates: &[&Prepared<'_>],
    inserts: &[&Prepared<'_>],
) -> Result<HashMap<String, Uuid>, sqlx::Error> {
    apply_updates(conn, tenant, request, updates).await?;
    apply_inserts(conn, tenant, request, inserts).await
}
```

- [ ] **Step 4: `batch/read.rs`**

Before:

```rust
async fn read_item(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    resolved: AppResult<Resolved>,
) -> AppResult<Result<(NodeRow, Perm), ErrorCode>> {
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(error) => return Ok(Err(item_error_code(conn, access, error).await?)),
    };
    match access
        .check_existing_file(conn, &resolved, Need::Read)
        .await
    {
        Ok(file) => Ok(Ok(file)),
        Err(error) => Ok(Err(item_error_code(conn, access, error).await?)),
    }
}
```

After (the doc comment above `read_item` stays):

```rust
async fn read_item(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    resolved: AppResult<Resolved>,
) -> AppResult<Result<(NodeRow, Perm), ErrorCode>> {
    match readable_file(conn, access, resolved).await {
        Ok(file) => Ok(Ok(file)),
        Err(error) => Ok(Err(item_error_code(conn, access, error).await?)),
    }
}

/// The file at `resolved` with the caller's permission on it, as the single-file read checks
/// it.
async fn readable_file(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    resolved: AppResult<Resolved>,
) -> AppResult<(NodeRow, Perm)> {
    access
        .check_existing_file(conn, &resolved?, Need::Read)
        .await
}
```

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it -- idempotency:: batch::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/store/idempotency.rs crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/store/batch/read.rs
git commit -m "refactor(server): use ? in inner functions instead of re-wrapping errors by hand

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 20 (S3): one helper each for the version precondition, the audit context, and JSON values (R-server-store-11)

**Files:**
- `crates/mindmount-server/src/store/preconditions.rs` (impl 22-27, tests 90-149)
- `crates/mindmount-server/src/store/audit.rs` (`RequestContext` 9-33; new test module at the end)
- `crates/mindmount-server/src/store/edit.rs` (89-91, 174-176)
- `crates/mindmount-server/src/store/history.rs` (436-437)
- `crates/mindmount-server/src/store/batch/write.rs` (284-286)
- `crates/mindmount-server/src/store/links.rs` (146-153)
- `crates/mindmount-server/src/store/anchors.rs` (`AnchorChange::context` 51-64, `audit_policy` 79-82)
- `crates/mindmount-server/src/store/acl.rs` (`acl_audit_context` 241-246)
- `crates/mindmount-server/src/store/settings.rs` (54-55)

**Interfaces:**
- Produces: `Precondition::if_version(version: Option<i64>) -> Precondition`;
  `RequestContext::with_audit_fields(&self, fields: serde_json::Value) -> RequestContext`;
  private `AnchorChange::fields(self) -> serde_json::Value` (replaces `context`).
- Consumes: `idempotency::to_json` (already `pub`).

- [ ] **Step 1: Add the unit tests first**

In `preconditions.rs`'s `mod tests` (it has `const VERSION`), add:

```rust
    #[test]
    fn if_version_is_a_condition_only_when_a_version_is_named() {
        assert_eq!(Precondition::if_version(None), Precondition::None);
        assert_eq!(
            Precondition::if_version(Some(VERSION)),
            Precondition::IfVersion(VERSION)
        );
    }
```

At the end of `audit.rs`, add:

```rust
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn audit_fields_keep_the_callers_context_beside_them() {
        let request = RequestContext {
            operation_id: Uuid::new_v4(),
            actor: "alice".to_owned(),
            context: Some(json!({ "ticket": 7 })),
            idempotency_key: None,
        };
        let audited = request.with_audit_fields(json!({ "target": "/t" }));
        assert_eq!(
            audited.context,
            Some(json!({ "target": "/t", "caller_context": { "ticket": 7 } }))
        );
        assert_eq!(audited.operation_id, request.operation_id);

        let without = RequestContext {
            context: None,
            ..request
        };
        assert_eq!(
            without.with_audit_fields(json!({ "deleted": true })).context,
            Some(json!({ "deleted": true, "caller_context": null }))
        );
    }
}
```

Run `cargo test -p mindmount-server --lib preconditions:: audit::` — expected: compile error
(the two methods do not exist yet).

- [ ] **Step 2: Add the helpers**

`preconditions.rs`, in `impl Precondition` after `is_conditional`:

```rust
    /// `IfVersion` when the request names a version; no condition otherwise.
    pub fn if_version(version: Option<i64>) -> Self {
        version.map_or(Self::None, Self::IfVersion)
    }
```

`audit.rs`, above `RequestContext`:

```rust
/// The audit context key under which a server-written context keeps the caller's own.
const CALLER_CONTEXT_FIELD: &str = "caller_context";
```

and in `impl RequestContext` after `with_idempotency_key`:

```rust
    /// This request with `fields` (a JSON object) as its audit context, the caller's own
    /// context kept under `caller_context`.
    pub fn with_audit_fields(&self, mut fields: serde_json::Value) -> Self {
        fields[CALLER_CONTEXT_FIELD] = serde_json::json!(self.context);
        Self {
            context: Some(fields),
            ..self.clone()
        }
    }
```

- [ ] **Step 3: Use `Precondition::if_version` (4 sites)**

`edit.rs` (two sites, `edit.if_version` and `body.if_version`), before:

```rust
                edit.if_version
                    .map_or(Precondition::None, Precondition::IfVersion)
                    .check(Some((node.id, version)))?;
```

after:

```rust
                Precondition::if_version(edit.if_version).check(Some((node.id, version)))?;
```

and the same with `body.if_version`.

`history.rs`, before:

```rust
            body.if_version
                .map_or(Precondition::None, Precondition::IfVersion),
```

after:

```rust
            Precondition::if_version(body.if_version),
```

`batch/write.rs`, before:

```rust
        item.if_version
            .map_or(Precondition::None, Precondition::IfVersion)
            .check(current)
            .map_err(at(index))?;
```

after:

```rust
        Precondition::if_version(item.if_version)
            .check(current)
            .map_err(at(index))?;
```

- [ ] **Step 4: Use `with_audit_fields` (3 sites)**

`links.rs` (in `create_link`), before:

```rust
                let audit = RequestContext {
                    context: Some(json!({
                        "target": goal.physical,
                        "traverse": traverse,
                        "caller_context": request.context,
                    })),
                    ..request.clone()
                };
```

after:

```rust
                let audit = request.with_audit_fields(json!({
                    "target": goal.physical,
                    "traverse": traverse,
                }));
```

`anchors.rs`, before:

```rust
impl AnchorChange {
    fn context(self, caller_context: &Option<serde_json::Value>) -> serde_json::Value {
        match self {
            Self::Set { snapshots } => {
                json!({ "snapshots": Option::<bool>::from(snapshots), "caller_context": caller_context })
            }
            Self::CreatedForLink => {
                json!({ "snapshots": null, "created_for_link": true, "caller_context": caller_context })
            }
            Self::Deleted => {
                json!({ "snapshots": null, "deleted": true, "caller_context": caller_context })
            }
        }
    }
}
```

after:

```rust
impl AnchorChange {
    /// The audit fields that say what happened to the anchor.
    fn fields(self) -> serde_json::Value {
        match self {
            Self::Set { snapshots } => json!({ "snapshots": Option::<bool>::from(snapshots) }),
            Self::CreatedForLink => json!({ "snapshots": null, "created_for_link": true }),
            Self::Deleted => json!({ "snapshots": null, "deleted": true }),
        }
    }
}
```

and in `audit_policy`, before:

```rust
    let request = RequestContext {
        context: Some(change.context(&request.context)),
        ..request.clone()
    };
```

after:

```rust
    let request = request.with_audit_fields(change.fields());
```

`acl.rs`, before:

```rust
fn acl_audit_context(request: &RequestContext, entries: &[AclEntry]) -> RequestContext {
    RequestContext {
        context: Some(json!({ "acl_entries": entries, "caller_context": request.context })),
        ..request.clone()
    }
}
```

after:

```rust
fn acl_audit_context(request: &RequestContext, entries: &[AclEntry]) -> RequestContext {
    request.with_audit_fields(json!({ "acl_entries": entries }))
}
```

- [ ] **Step 5: `settings.rs` reuses `to_json`**

Before:

```rust
    let stored =
        serde_json::to_value(settings).map_err(|error| AppError::internal(error.to_string()))?;
```

after:

```rust
    let stored = to_json(settings)?;
```

and add `use super::idempotency::to_json;` to the imports (`AppError` stays: `get` still uses it).

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --lib preconditions:: audit::
cargo test -p mindmount-server --test it -- edit:: history:: batch:: links:: anchors:: acl:: settings:: audit::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

Pinning integration tests: `links::folder_link_creates_an_anchor_and_reads_through` (reads
`context->>'created_for_link'`), `anchors.rs:87` (`context->'acl_entries' = '[]'`), the
`if_version` refusals in `edit::`, `history::` and `batch::any_failing_item_rolls_back_everything`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/src/store/preconditions.rs crates/mindmount-server/src/store/audit.rs crates/mindmount-server/src/store/edit.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/store/links.rs crates/mindmount-server/src/store/anchors.rs crates/mindmount-server/src/store/acl.rs crates/mindmount-server/src/store/settings.rs
git commit -m "refactor(server): one helper each for if_version, audit context fields and JSON values

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 21 (S4): one subtree range predicate (R-server-store-05, part 1)

**Files:**
- `crates/mindmount-server/src/store/subtree.rs` (`subtree` 22-39; macro added at the top)
- `crates/mindmount-server/src/store/folders.rs` (`LINKS_INTO_SUBTREE_SQL` 19-24, `delete_subtree` 82-94)
- `crates/mindmount-server/src/store/moves.rs` (`LINKS_IN_SUBTREE_SQL` 22-27, `apply_rebase` 194-228)

**Interfaces:**
- Produces: `macro_rules! in_subtree` re-exported as `pub(crate) use in_subtree;` from
  `store::subtree`. `in_subtree!("l.path")` expands to the literal
  `"(l.path = $2 OR (l.path > $3 AND l.path < $4))"`.
- `LINKS_IN_SUBTREE_SQL` and `LINKS_INTO_SUBTREE_SQL` stay `pub const &str` with the same
  predicate (built with `concat!`).

The range form is load-bearing (RLS index rule: bounds are bound parameters), so every predicate
must expand to exactly the old text; only surrounding whitespace may differ.

- [ ] **Step 1: Name the tests that pin the behaviour**

`moves::` (all; `folder_move_keeps_inner_carriers_and_rehomes_inherited_acls` and
`links_follow_moved_targets_and_cannot_end_inside_them` exercise `apply_rebase` and
`LINKS_IN_SUBTREE_SQL`), `folders::` (delete with links into the subtree), and
`query_plans` ("links in subtree", "links into subtree" plan checks).

- [ ] **Step 2: Add the macro at the top of `subtree.rs`** (after the `use` lines, before
`SubtreeRow`)

```rust
/// SQL: `column` is the subtree root `$2` or lies strictly between its descendant bounds `$3`
/// and `$4` (`FsPath::descendant_bounds`). The bounds are bound parameters, never expressions
/// like `$2 || '/'`: under row-level security an index condition must compare against a
/// parameter or a column.
macro_rules! in_subtree {
    ($column:literal) => {
        concat!("(", $column, " = $2 OR (", $column, " > $3 AND ", $column, " < $4))")
    };
}
pub(crate) use in_subtree;
```

- [ ] **Step 3: Use it at the six sites**

`subtree.rs::subtree`, before:

```rust
    Ok(sqlx::query_as(
        "SELECT id, path, kind, acl_node_id, content_sha256, size_bytes FROM nodes
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4)) ORDER BY path",
    )
```

after:

```rust
    Ok(sqlx::query_as(concat!(
        "SELECT id, path, kind, acl_node_id, content_sha256, size_bytes FROM nodes
         WHERE tenant_id = $1 AND ",
        in_subtree!("path"),
        " ORDER BY path"
    ))
```

`folders.rs`, add `use super::subtree::in_subtree;` (merge into the existing
`use super::subtree::{SubtreeRow, subtree};` as `{SubtreeRow, in_subtree, subtree}`). Before:

```rust
pub const LINKS_INTO_SUBTREE_SQL: &str = "SELECT l.id, l.path, l.acl_node_id FROM nodes t
 JOIN nodes l ON l.tenant_id = t.tenant_id AND l.target_id = t.id
 WHERE t.tenant_id = $1 AND (t.path = $2 OR (t.path > $3 AND t.path < $4))";
```

after:

```rust
pub const LINKS_INTO_SUBTREE_SQL: &str = concat!(
    "SELECT l.id, l.path, l.acl_node_id FROM nodes t
 JOIN nodes l ON l.tenant_id = t.tenant_id AND l.target_id = t.id
 WHERE t.tenant_id = $1 AND ",
    in_subtree!("t.path")
);
```

`folders.rs::delete_subtree`, before:

```rust
    sqlx::query(
        "DELETE FROM nodes WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))",
    )
```

after:

```rust
    sqlx::query(concat!(
        "DELETE FROM nodes WHERE tenant_id = $1 AND ",
        in_subtree!("path")
    ))
```

`moves.rs`, merge `in_subtree` into `use super::subtree::{SubtreeRow, subtree};`. Before:

```rust
pub const LINKS_IN_SUBTREE_SQL: &str = "SELECT l.path, t.path, t.acl_node_id FROM nodes l
 JOIN nodes t ON t.tenant_id = l.tenant_id AND t.id = l.target_id
 WHERE l.tenant_id = $1 AND l.kind = 'link' AND (l.path = $2 OR (l.path > $3 AND l.path < $4))";
```

after:

```rust
pub const LINKS_IN_SUBTREE_SQL: &str = concat!(
    "SELECT l.path, t.path, t.acl_node_id FROM nodes l
 JOIN nodes t ON t.tenant_id = l.tenant_id AND t.id = l.target_id
 WHERE l.tenant_id = $1 AND l.kind = 'link' AND ",
    in_subtree!("l.path")
);
```

`moves.rs::apply_rebase`, the first query, before:

```rust
        "UPDATE nodes SET acl_node_id = $5
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))
           AND NOT (acl_node_id = ANY($6::uuid[]))",
```

after:

```rust
        concat!(
            "UPDATE nodes SET acl_node_id = $5 WHERE tenant_id = $1 AND ",
            in_subtree!("path"),
            " AND NOT (acl_node_id = ANY($6::uuid[]))"
        ),
```

the second query, before:

```rust
        "UPDATE nodes SET path = $5 || substr(path, length($2) + 1),
                          modified_by = $6, modified_at = now()
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))",
```

after:

```rust
        concat!(
            "UPDATE nodes SET path = $5 || substr(path, length($2) + 1),
                          modified_by = $6, modified_at = now()
             WHERE tenant_id = $1 AND ",
            in_subtree!("path")
        ),
```

The binds stay as they are at every site (`$2` root, `$3`/`$4` from `descendant_bounds`).

- [ ] **Step 4: Check that no copy is left**

```bash
grep -rnF 'OR (path > $3' crates/mindmount-server/src/store
grep -rnF '.path > $3 AND' crates/mindmount-server/src/store
```

Expected: no line from `subtree.rs`, `folders.rs` or `moves.rs` (the `history.rs` and
`search.rs` predicates are different shapes and stay).

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --test it -- moves:: folders:: acl:: links::
cargo test -p mindmount-server --test query_plans
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/store/subtree.rs crates/mindmount-server/src/store/folders.rs crates/mindmount-server/src/store/moves.rs
git commit -m "refactor(server): one subtree range predicate for the subtree queries

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 22 (S5): `node.rs` owns the node loaders, the node delete and the link row (R-server-store-05, part 2)

**Files:**
- `crates/mindmount-server/src/store/node.rs` (`fetch_node` 164-172; new items after it)
- `crates/mindmount-server/src/store/resolver.rs` (imports 8, `chain_sql` 66-69, `rows_at` 71-86)
- `crates/mindmount-server/src/store/listing.rs` (imports 9, `visible_children` 215-221)
- `crates/mindmount-server/src/store/batch/write.rs` (imports 23, call 264, `fetch_nodes` 448-460)
- `crates/mindmount-server/src/store/batch/lookup.rs` (imports 10, query 35-41)
- `crates/mindmount-server/src/store/files.rs` (`LinkToFile` 33-38, `delete_file_locked` 124-135)
- `crates/mindmount-server/src/store/folders.rs` (`LinkRow` 26-31)
- `crates/mindmount-server/src/store/links.rs` (`delete_link` 197-201)
- `crates/mindmount-server/src/store/anchors.rs` (`delete_anchor` 222-226)
- `crates/mindmount-server/tests/query_plans.rs` (imports 23, call 384)

**Interfaces:**
- Produces in `store::node`:
  - `pub(crate) fn select_nodes(condition: &str) -> String`
  - `pub fn nodes_at_paths_sql() -> String` (was `resolver::chain_sql`, same SQL text)
  - `pub(crate) async fn fetch_nodes(conn: &mut PgConnection, tenant: Uuid, ids: &[Uuid]) -> AppResult<Vec<NodeRow>>`
  - `pub(crate) async fn fetch_nodes_at(conn: &mut PgConnection, tenant: Uuid, paths: &[String]) -> AppResult<Vec<NodeRow>>`
  - `pub(crate) async fn delete_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<()>`
  - `pub(crate) struct LinkRow { pub id: Uuid, pub path: String, pub acl_node_id: Uuid }` (`sqlx::FromRow`)
- Removes: `resolver::chain_sql`, `files::LinkToFile`, `folders::LinkRow`, `batch::write::fetch_nodes`.

- [ ] **Step 1: Name the tests that pin the behaviour**

`resolver::` (all), `browse::` and `links::stat_list_tree_and_lookup_agree_on_links_to_unreadable_anchors`
(`visible_children`), `batch::` (write-batch answers, `lookup_*`), `files_delete::`,
`links::deleting_a_link_keeps_the_target`, `anchors::`, `folders::`, and `query_plans` ("resolve
chain").

- [ ] **Step 2: Add to `node.rs`**

Replace `fetch_node` (164-172) with:

```rust
/// A `SELECT` of `NODE_COLUMNS` over the tenant's (`$1`) nodes. `condition` follows the tenant
/// filter and may end with `ORDER BY` or `LIMIT`.
pub(crate) fn select_nodes(condition: &str) -> String {
    format!("SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND {condition}")
}

/// The node rows at the stored paths in `$2`, with their link targets.
pub fn nodes_at_paths_sql() -> String {
    select_nodes("n.path = ANY($2)")
}

pub async fn fetch_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<NodeRow> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(select_nodes("n.id = $2")))
        .bind(tenant)
        .bind(id)
        .fetch_one(&mut *conn)
        .await?)
}

/// The node rows with the ids in `ids`, in no order; an id with no row is left out.
pub(crate) async fn fetch_nodes(
    conn: &mut PgConnection,
    tenant: Uuid,
    ids: &[Uuid],
) -> AppResult<Vec<NodeRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(select_nodes("n.id = ANY($2)")))
        .bind(tenant)
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?)
}

/// The node rows at `paths` (stored physical paths), in no order; a path with no row is left
/// out.
pub(crate) async fn fetch_nodes_at(
    conn: &mut PgConnection,
    tenant: Uuid,
    paths: &[String],
) -> AppResult<Vec<NodeRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(nodes_at_paths_sql()))
        .bind(tenant)
        .bind(paths)
        .fetch_all(&mut *conn)
        .await?)
}

/// Deletes one node row. Links that target it go with it through the foreign-key cascade;
/// the caller audits both.
pub(crate) async fn delete_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<()> {
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// A link removed with the node or subtree it targets: what its `unlink` audit row needs.
#[derive(sqlx::FromRow)]
pub(crate) struct LinkRow {
    pub id: Uuid,
    pub path: String,
    pub acl_node_id: Uuid,
}
```

- [ ] **Step 3: Callers of the loaders**

`resolver.rs`: delete `chain_sql` (66-69) and its doc. `rows_at`, before:

```rust
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(chain_sql()))
        .bind(tenant)
        .bind(paths)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
```

after:

```rust
    let rows = fetch_nodes_at(conn, tenant, paths).await?;
    Ok(rows
```

Import: `use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow, SnapshotPolicy};` →
`use super::node::{NodeRow, SnapshotPolicy, fetch_nodes_at};`.

`listing.rs::visible_children`, before:

```rust
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    )))
    .bind(access.tenant)
    .bind(&child_paths)
    .fetch_all(&mut *conn)
    .await?;
```

after:

```rust
    let rows = fetch_nodes_at(conn, access.tenant, &child_paths).await?;
```

Import: drop `NODE_COLUMNS, NODE_FROM`, add `fetch_nodes_at` in the `super::node` use.

`batch/write.rs`: delete the local `fetch_nodes` fn (448-460). In `write_locked_batch`, before:

```rust
    let nodes = fetch_nodes(conn, tenant, &node_ids).await?;
```

after:

```rust
    let nodes: HashMap<Uuid, NodeRow> = fetch_nodes(conn, tenant, &node_ids)
        .await?
        .into_iter()
        .map(|node| (node.id, node))
        .collect();
```

Import: `use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow};` →
`use crate::store::node::{NodeRow, fetch_nodes};`.

`batch/lookup.rs`, before:

```rust
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS}
         FROM {NODE_FROM}
         WHERE n.tenant_id = $1 AND (n.id = ANY($2) OR n.external_key = ANY($3))
           AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
         ORDER BY n.path"
    )))
```

after:

```rust
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(select_nodes(
        "(n.id = ANY($2) OR n.external_key = ANY($3))
           AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
         ORDER BY n.path",
    )))
```

Import: `use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow, stored_path};` →
`use crate::store::node::{NodeRow, select_nodes, stored_path};`.

`tests/query_plans.rs`: `use mindmount_server::store::resolver::chain_sql;` →
`use mindmount_server::store::node::nodes_at_paths_sql;` (merge into the existing
`store::node::HAS_DESCENDANTS_SQL` import), and `.check("resolve chain", &chain_sql(), |q| {` →
`.check("resolve chain", &nodes_at_paths_sql(), |q| {`.

- [ ] **Step 4: `delete_node` and `LinkRow`**

`files.rs`: delete `LinkToFile` (33-38). In `delete_file_locked`, before:

```rust
    let links: Vec<LinkToFile> = sqlx::query_as(
        "SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2",
    )
    .bind(tenant)
    .bind(node.id)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(node.id)
        .execute(&mut *conn)
        .await?;
```

after:

```rust
    let links: Vec<LinkRow> = sqlx::query_as(
        "SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2",
    )
    .bind(tenant)
    .bind(node.id)
    .fetch_all(&mut *conn)
    .await?;
    delete_node(conn, tenant, node.id).await?;
```

Import: `use super::node::{NodeRow, locked_version, stored_path};` →
`use super::node::{LinkRow, NodeRow, delete_node, locked_version, stored_path};`.

`folders.rs`: delete the local `LinkRow` (26-31) and add `LinkRow` to the `super::node` import
(`use super::node::{LinkRow, stored_path};`).

`links.rs::delete_link`, before:

```rust
                sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant)
                    .bind(link.id)
                    .execute(&mut *tx)
                    .await?;
```

after:

```rust
                delete_node(tx, tenant, link.id).await?;
```

Import: add `delete_node` to the `super::node` use.

`anchors.rs` (the anchor delete), before:

```rust
                sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant)
                    .bind(anchor.id)
                    .execute(&mut *tx)
                    .await?;
```

after:

```rust
                delete_node(tx, tenant, anchor.id).await?;
```

Import: `use super::node::{SnapshotPolicy, fetch_node};` →
`use super::node::{SnapshotPolicy, delete_node, fetch_node};`.

- [ ] **Step 5: Check that no copy is left**

```bash
grep -rn 'SELECT {NODE_COLUMNS} FROM {NODE_FROM}' crates/mindmount-server/src
grep -rnF 'DELETE FROM nodes WHERE tenant_id = $1 AND id = $2' crates/mindmount-server/src
```

Expected: the first prints only `node.rs` (`select_nodes`); the second only `node.rs`.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --lib resolver::
cargo test -p mindmount-server --test it -- resolver:: browse:: batch:: files_delete:: links:: anchors:: folders:: tree::
cargo test -p mindmount-server --test query_plans
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/resolver.rs crates/mindmount-server/src/store/listing.rs crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/store/batch/lookup.rs crates/mindmount-server/src/store/files.rs crates/mindmount-server/src/store/folders.rs crates/mindmount-server/src/store/links.rs crates/mindmount-server/src/store/anchors.rs crates/mindmount-server/tests/query_plans.rs
git commit -m "refactor(server): node.rs owns the node loaders, the node delete and the link row

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 23 (S6): the move and link-creation bodies become named functions (R-server-store-04, part 1)

**Files:**
- `crates/mindmount-server/src/store/moves.rs` (`move_path` 302-426)
- `crates/mindmount-server/src/store/links.rs` (`create_link` 74-167)

**Interfaces:**
- `move_path` and `create_link` keep their signatures.
- Produces (private, `moves.rs`): `move_locked(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, request: &RequestContext, options: MoveOptions, max_hops: u8, locked: &LockedMove) -> AppResult<MoveResponse>`;
  `replaced_destination(conn: &mut PgConnection, access: &mut Access<'_>, source: &Resolved, destination: &Resolved, found: Destination, options: MoveOptions) -> AppResult<Option<NodeRow>>`;
  `destination_carrier(conn: &mut PgConnection, tenant: Uuid, destination: &Resolved, replaced: Option<&NodeRow>, max_hops: u8) -> AppResult<Uuid>`;
  `remember_move(conn: &mut PgConnection, tenant: Uuid, request: &RequestContext, response: &MoveResponse) -> AppResult<()>`.
- Produces (private, `links.rs`): `create_link_locked(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, request: &RequestContext, traverse: bool, locked: &LockedLink) -> AppResult<EntryMeta>`;
  `target_node_id(conn: &mut PgConnection, tenant: Uuid, request: &RequestContext, goal: &Resolved) -> AppResult<Uuid>`.

The bodies run the same statements in the same order. Paths come from `Resolved::requested`
(see Ruling in the Notes).

- [ ] **Step 1: Name the tests that pin the behaviour**

`moves::` (all, including `rejects_bad_moves`, `an_overwriting_move_replaces_the_file`,
`overwriting_a_file_that_is_its_own_carrier_inherits_the_destination_folder`,
`a_stale_target_condition_is_412_and_moves_nothing`, `a_target_condition_on_a_free_destination_is_412`),
`idempotency::a_retried_overwriting_move_replays_the_move`,
`idempotency::a_retried_conditional_overwriting_move_replays_the_move`; `links::` (all, including
`folder_link_creates_an_anchor_and_reads_through`, `invalid_links_are_rejected`,
`concurrent_links_to_one_implicit_folder_share_one_anchor`).

- [ ] **Step 2: `moves.rs`**

Replace the whole `move_path` body after the root check with:

```rust
    let max_hops = state.config.limits.links.max_link_hops;
    let lock = LockMove { from, to };
    with_locked_retry(
        state,
        tenant,
        lock,
        "the move",
        |Locked { tx, resolved, .. }| {
            Box::pin(move_locked(
                tx, tenant, caller, request, options, max_hops, resolved,
            ))
        },
    )
    .await
}

/// The move once both paths are locked: the checks in the concealment order, then the
/// replaced file's delete, the rebase, its audit rows and the keyed answer.
async fn move_locked(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    options: MoveOptions,
    max_hops: u8,
    locked: &LockedMove,
) -> AppResult<MoveResponse> {
    let LockedMove {
        source,
        destination,
    } = locked;
    let to = &destination.requested;
    let mut access = Access::new(tenant, caller);
    access.check_route(conn, source).await?;
    access.check_route(conn, destination).await?;
    check_source(conn, &mut access, source).await?;
    let found = check_destination(conn, &mut access, destination).await?;

    if destination
        .physical
        .is_same_or_descendant_of(&source.physical)
    {
        return Err(AppError::invalid_request("cannot move a path into itself").at(to));
    }
    let replaced =
        replaced_destination(conn, &mut access, source, destination, found, options).await?;
    let rows = subtree(conn, tenant, &source.physical).await?;
    let carrier =
        destination_carrier(conn, tenant, destination, replaced.as_ref(), max_hops).await?;
    let rebase = Rebase {
        source: &source.physical,
        destination: &destination.physical,
        inner_carriers: rows
            .iter()
            .filter(|row| row.id == row.acl_node_id)
            .map(|row| row.id)
            .collect(),
        destination_carrier: carrier,
    };
    access.check_subtree_writable(conn, &rows).await?;
    check_destination_carrier_writable(conn, &mut access, &rows, &rebase).await?;
    check_rebased_lengths(&rows, &source.physical, &destination.physical)
        .map_err(|error| error.at(to))?;

    if let Some(file) = &replaced {
        delete_file_locked(conn, tenant, request, file, &destination.physical).await?;
    }
    apply_rebase(conn, tenant, &rebase, &request.actor).await?;
    reject_link_inside_its_target(conn, tenant, destination).await?;
    record_moves(conn, tenant, request, &rows, &rebase).await?;
    let response = MoveResponse {
        from: source.requested.clone(),
        to: to.clone(),
        moved: rows.len() as u64,
    };
    remember_move(conn, tenant, request, &response).await?;
    Ok(response)
}

/// The file the move replaces: only a visible file, under `overwrite`, when the source is a
/// file too, and with write access to it. The destination precondition is checked either way.
async fn replaced_destination(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    source: &Resolved,
    destination: &Resolved,
    found: Destination,
    options: MoveOptions,
) -> AppResult<Option<NodeRow>> {
    let to = &destination.requested;
    let source_is_file = source
        .node
        .as_ref()
        .is_some_and(|node| node.kind == NodeKind::File);
    match found {
        Destination::Free => {
            options
                .target_precondition
                .check_destination(None)
                .map_err(|error| error.at(to))?;
            Ok(None)
        }
        Destination::File if options.overwrite && source_is_file => {
            access.check(conn, destination, Need::Write).await?;
            let file = destination
                .node
                .clone()
                .ok_or_else(|| AppError::internal("a file destination without its node"))?;
            if options.target_precondition.is_conditional() {
                let current = locked_version(conn, access.tenant, file.id).await?;
                options
                    .target_precondition
                    .check_destination(Some((file.id, current)))
                    .map_err(|error| error.at(to))?;
            }
            Ok(Some(file))
        }
        Destination::File | Destination::Occupied => Err(AppError::already_exists(to)),
    }
}

/// The carrier the moved nodes inherit from at the destination. A replaced file that carries
/// its own entries takes them with it, like a Unix rename: the moved file then inherits from
/// the destination folder.
async fn destination_carrier(
    conn: &mut PgConnection,
    tenant: Uuid,
    destination: &Resolved,
    replaced: Option<&NodeRow>,
    max_hops: u8,
) -> AppResult<Uuid> {
    match replaced {
        Some(file) if file.is_carrier() => {
            parent_carrier(conn, tenant, &destination.physical, max_hops).await
        }
        _ => Ok(destination.carrier_id),
    }
}

/// Records, for a keyed request, the answer the move gives.
async fn remember_move(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    response: &MoveResponse,
) -> AppResult<()> {
    if request.idempotency_key.is_none() {
        return Ok(());
    }
    let body = to_json(response)?;
    let operation = KeyedOperation::Move {
        from: &response.from,
        to: &response.to,
    };
    remember(
        conn,
        tenant,
        request,
        operation,
        KeyedOutcome::Updated,
        Some(&body),
    )
    .await
}
```

Import: `use super::node::{locked_version, stored_path};` →
`use super::node::{NodeRow, locked_version, stored_path};`.

- [ ] **Step 3: `links.rs`**

Replace the `create_link` body with:

```rust
    let lock = LockLink { path, target };
    with_locked_retry(
        state,
        tenant,
        lock,
        "the link change",
        |Locked { tx, resolved, .. }| {
            Box::pin(create_link_locked(
                tx, tenant, caller, request, traverse, resolved,
            ))
        },
    )
    .await
}

/// The link creation once both paths are locked. Errors name the requested paths.
async fn create_link_locked(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    traverse: bool,
    locked: &LockedLink,
) -> AppResult<EntryMeta> {
    let LockedLink { link, target: goal } = locked;
    let path = &link.requested;
    let mut access = Access::new(tenant, caller);
    access.check_route(conn, link).await?;
    access.check_route(conn, goal).await?;

    if link.node.is_some() || has_descendants(conn, tenant, &link.physical).await? {
        return Err(AppError::already_exists(path));
    }
    if link.physical.is_same_or_descendant_of(&goal.physical) {
        return Err(
            AppError::invalid_request("a link cannot target one of its own ancestors").at(path),
        );
    }
    let target_id = target_node_id(conn, tenant, request, goal).await?;

    let link_id: Uuid = sqlx::query_scalar(INSERT_LINK_SQL)
        .bind(tenant)
        .bind(link.physical.as_str())
        .bind(target_id)
        .bind(traverse)
        .bind(link.carrier_id)
        .bind(&request.actor)
        .fetch_one(&mut *conn)
        .await?;
    let audit = request.with_audit_fields(json!({
        "target": goal.physical,
        "traverse": traverse,
    }));
    record_change(
        conn,
        tenant,
        &audit,
        &ChangeRecord::link(link_id, &link.physical, link.carrier_id),
    )
    .await?;
    let node = fetch_node(conn, tenant, link_id).await?;
    Ok(node.to_entry(path, true))
}

/// The id of the node behind the link's target. An implicit folder (content below, no node)
/// becomes an anchor, audited as created for the link; a path with nothing there is
/// `not_found`.
async fn target_node_id(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    goal: &Resolved,
) -> AppResult<Uuid> {
    if let Some(node) = &goal.node {
        return Ok(node.id);
    }
    if !has_descendants(conn, tenant, &goal.physical).await? {
        return Err(AppError::not_found(&goal.requested));
    }
    let anchor_id = insert_anchor(
        conn,
        tenant,
        &goal.physical,
        goal.carrier_id,
        SnapshotPolicy::Inherit,
        &request.actor,
    )
    .await?;
    audit_policy(
        conn,
        tenant,
        request,
        &AnchorRecord {
            anchor_id,
            physical: &goal.physical,
            acl_node_id: goal.carrier_id,
            old_acl_node_id: None,
        },
        AnchorChange::CreatedForLink,
    )
    .await?;
    Ok(anchor_id)
}
```

(Query order is unchanged: the `has_descendants` probe on the target runs only when there is no
node there, as the `None if has_descendants(..)` guard did.)

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it -- moves:: links:: idempotency:: concealment::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/store/moves.rs crates/mindmount-server/src/store/links.rs
git commit -m "refactor(server): name the move and link-creation bodies and split them by step

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 24 (S7): `write_locked` stores the content and upserts the node in named steps (R-server-store-04, part 2)

**Files:**
- `crates/mindmount-server/src/store/write.rs` (`write_locked` 304-418)

**Interfaces:**
- `write_locked` keeps its signature (`edit.rs` and `commit_write` call it).
- Produces (private): `struct StoredContent<'a>`;
  `store_content<'a>(conn: &mut PgConnection, tenant: Uuid, content: &'a Ingested) -> AppResult<StoredContent<'a>>`;
  `upsert_node(conn: &mut PgConnection, tenant: Uuid, request: &RequestContext, write: &WriteRequest<'_>, resolved: &Resolved, existing: Option<Uuid>, content: &StoredContent<'_>) -> AppResult<Uuid>`.

- [ ] **Step 1: Name the tests that pin the behaviour**

`files_write::` (create, replace, preconditions, external keys), `blobs::` (blob claim and orphaned
upload), `append::`, `edit::`, `history::` (snapshots and restore), `audit::`.

- [ ] **Step 2: Add the two steps above `write_locked`**

```rust
/// The write's content as the node row stores it.
struct StoredContent<'a> {
    /// The text, for inline content.
    inline_text: Option<&'a str>,
    /// The claimed blob's digest, for blob content.
    blob_sha: Option<&'a [u8]>,
    sha: &'a [u8],
    size: i64,
    /// Our upload, when an identical blob already existed; deleted after commit.
    orphaned_upload: Option<BlobKey>,
}

/// Claims the blob of blob content (an identical existing blob wins); inline content needs
/// nothing stored yet.
async fn store_content<'a>(
    conn: &mut PgConnection,
    tenant: Uuid,
    content: &'a Ingested,
) -> AppResult<StoredContent<'a>> {
    let sha = content.sha256.as_slice();
    let size = i64::try_from(content.size)
        .map_err(|_| AppError::too_large("file size does not fit in a signed 64-bit integer"))?;
    let (inline_text, blob_sha, orphaned_upload) = match &content.stored {
        Stored::Inline(text) => (Some(text.as_str()), None, None),
        Stored::Blob(uploaded) => {
            let used = claim_blob(conn, tenant, sha, uploaded, size).await?;
            let orphan = (used != *uploaded).then(|| uploaded.clone());
            (None, Some(sha), orphan)
        }
    };
    Ok(StoredContent {
        inline_text,
        blob_sha,
        sha,
        size,
        orphaned_upload,
    })
}

/// Updates the file `existing`, or inserts a new one at the physical path, with the write's
/// content and attributes. Returns the node's id.
async fn upsert_node(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    existing: Option<Uuid>,
    content: &StoredContent<'_>,
) -> AppResult<Uuid> {
    let written: Result<Uuid, sqlx::Error> = match existing {
        Some(id) => {
            sqlx::query_scalar(
                "UPDATE nodes SET content = $3, blob_sha256 = $4, content_sha256 = $5, size_bytes = $6,
                        media_type = coalesce($7, media_type), metadata = coalesce($8, metadata),
                        external_key = coalesce($9, external_key),
                        version = version + 1, modified_by = $10, modified_at = now()
                 WHERE tenant_id = $1 AND id = $2 RETURNING id",
            )
            .bind(tenant)
            .bind(id)
            .bind(content.inline_text)
            .bind(content.blob_sha)
            .bind(content.sha)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&write.external_key)
            .bind(&request.actor)
            .fetch_one(&mut *conn)
            .await
        }
        None => {
            sqlx::query_scalar(
                "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, blob_sha256,
                                    content_sha256, size_bytes, media_type, metadata, created_by, modified_by)
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, coalesce($10, '{}'::jsonb), $11, $11)
                 RETURNING id",
            )
            .bind(tenant)
            .bind(resolved.physical.as_str())
            .bind(resolved.carrier_id)
            .bind(&write.external_key)
            .bind(content.inline_text)
            .bind(content.blob_sha)
            .bind(content.sha)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&request.actor)
            .fetch_one(&mut *conn)
            .await
        }
    };
    written.map_err(|error| external_key_violation(error, write.external_key.as_deref()))
}
```

- [ ] **Step 3: Rewrite `write_locked`**

The part from `let sha = write.content.sha256.as_slice();` to the end of the function becomes:

```rust
    let content = store_content(conn, tenant, write.content).await?;
    let node_id = upsert_node(
        conn,
        tenant,
        request,
        write,
        resolved,
        existing.map(|(id, _)| id),
        &content,
    )
    .await?;

    let node = fetch_node(conn, tenant, node_id).await?;
    let change_id = record_change(
        conn,
        tenant,
        request,
        &ChangeRecord::content(
            write.kind.change_op(existing.is_none()),
            node_id,
            &resolved.physical,
            node.acl_node_id,
            content.sha,
            content.size,
        ),
    )
    .await?;
    if resolved.snapshots {
        record_snapshot(
            conn,
            tenant,
            &SnapshotRecord {
                change_id,
                node_id,
                acl_node_id: node.acl_node_id,
                content: content.inline_text,
                blob_sha256: content.blob_sha,
                content_sha256: content.sha,
                size_bytes: content.size,
            },
        )
        .await?;
    }
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
        orphaned_upload: content.orphaned_upload,
    })
}
```

The part above it (the `existing` match, precondition check, implicit-folder rejection and
external-key check) stays as it is.

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it -- files_write:: blobs:: append:: edit:: history:: audit:: ingest::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/src/store/write.rs
git commit -m "refactor(server): split write_locked into store_content and upsert_node

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 25 (S8): one insert column list for single-file and batch writes, and a parity test (R-server-store-23)

**Files:**
- `crates/mindmount-server/tests/it/batch.rs` (new test after `external_keys_upsert_only_at_the_same_path`, line ~300; imports 1-11)
- `crates/mindmount-server/src/store/write.rs` (new const; `upsert_node` insert from S7)
- `crates/mindmount-server/src/store/batch/write.rs` (`apply_inserts` 393-446)

**Interfaces:**
- Produces: `pub(crate) const NEW_FILE_COLUMNS: &str` in `store::write`.

- [ ] **Step 1: Add the parity test (it pins today's behaviour and must pass before the change)**

In `tests/it/batch.rs`, extend the imports:

```rust
use mindmount_proto::wire::METADATA_HEADER;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
```

and add:

```rust
const PARITY_MEDIA_TYPE: &str = "text/markdown";
const PARITY_METADATA: &str = r#"{"k":1}"#;

/// The node row at `path` without the columns that name the node or the time it was written.
async fn stored_row(app: &TestApp, path: &str) -> serde_json::Value {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT to_jsonb(n) - ARRAY['id', 'path', 'name', 'created_at', 'modified_at']
         FROM nodes n WHERE n.path = $1",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// The audit rows of `path`, oldest first, without ids and times.
async fn audited(app: &TestApp, path: &str) -> serde_json::Value {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT jsonb_agg(jsonb_build_array(op, acl_node_id, encode(content_sha256, 'hex'),
                                            size_bytes, actor) ORDER BY id)
         FROM changes WHERE path = $1",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// The single-file and batch writes keep separate node statements (the batch's are
/// `unnest`-based), so a column one of them forgets shows up here.
#[tokio::test]
async fn a_batch_stores_the_same_rows_as_a_put() {
    let app = TestApp::spawn().await;
    let created = app
        .root()
        .request(Method::PUT, &Actor::file_url("/put.md"))
        .header("content-type", PARITY_MEDIA_TYPE)
        .header(METADATA_HEADER, STANDARD.encode(PARITY_METADATA))
        .body("one")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let mut first = item("/batch.md", "one");
    first.media_type = Some(PARITY_MEDIA_TYPE.to_owned());
    first.metadata = Some(serde_json::from_str(PARITY_METADATA).unwrap());
    assert_eq!(batch(&app, vec![first]).await.status(), 200);
    assert_eq!(
        stored_row(&app, "/put.md").await,
        stored_row(&app, "/batch.md").await,
        "created"
    );

    app.root().seed_text("/put.md", "two").await;
    let mut second = item("/batch.md", "two");
    second.media_type = Some(PARITY_MEDIA_TYPE.to_owned());
    assert_eq!(batch(&app, vec![second]).await.status(), 200);
    assert_eq!(
        stored_row(&app, "/put.md").await,
        stored_row(&app, "/batch.md").await,
        "updated: metadata kept, version bumped"
    );
    assert_eq!(
        audited(&app, "/put.md").await,
        audited(&app, "/batch.md").await
    );
}
```

Run: `cargo test -p mindmount-server --test it -- batch::a_batch_stores_the_same_rows_as_a_put` —
expected: PASS on the unchanged code. If it fails, stop: the two paths already differ, which is a
bug to report, not to fix here.

- [ ] **Step 2: Add the shared column list to `write.rs`** (above `upsert_node`)

```rust
/// The columns a new file's row is inserted with. The single-file and the batch insert both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const NEW_FILE_COLUMNS: &str = "tenant_id, path, kind, acl_node_id, external_key, \
     content, blob_sha256, content_sha256, size_bytes, media_type, metadata, created_by, modified_by";
```

In `upsert_node`, the insert, before:

```rust
            sqlx::query_scalar(
                "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, blob_sha256,
                                    content_sha256, size_bytes, media_type, metadata, created_by, modified_by)
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, coalesce($10, '{}'::jsonb), $11, $11)
                 RETURNING id",
            )
```

after:

```rust
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "INSERT INTO nodes ({NEW_FILE_COLUMNS})
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, coalesce($10, '{{}}'::jsonb), $11, $11)
                 RETURNING id"
            )))
```

- [ ] **Step 3: The batch insert uses it** (`batch/write.rs::apply_inserts`)

Before:

```rust
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256,
                            size_bytes, media_type, metadata, created_by, modified_by)
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.content, u.sha, u.size, u.media,
                coalesce(u.meta, '{}'::jsonb), $10, $10
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bigint[], $7::text[],
                     $8::jsonb[], $9::text[]) AS u(path, acl, content, sha, size, media, meta, ekey)
         RETURNING path, id",
    )
```

after (the batch writes inline content only, so `blob_sha256` is `NULL`):

```rust
    let rows: Vec<(String, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO nodes ({NEW_FILE_COLUMNS})
         SELECT $1, u.path, 'file', u.acl, u.ekey, u.content, NULL::bytea, u.sha, u.size, u.media,
                coalesce(u.meta, '{{}}'::jsonb), $10, $10
         FROM unnest($2::text[], $3::uuid[], $4::text[], $5::bytea[], $6::bigint[], $7::text[],
                     $8::jsonb[], $9::text[]) AS u(path, acl, content, sha, size, media, meta, ekey)
         RETURNING path, id"
    )))
```

Import: `use crate::store::write::{WriteKind, nodes_below, reject_nodes_below};` →
`use crate::store::write::{NEW_FILE_COLUMNS, WriteKind, nodes_below, reject_nodes_below};`.

The two `UPDATE ... SET` lists stay separate (scalar parameters vs `unnest` columns); the parity
test's "updated" assertion guards them.

- [ ] **Step 4: Run**

```bash
cargo test -p mindmount-server --test it -- batch:: files_write::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/batch/write.rs
git commit -m "refactor(server): one insert column list for single-file and batch writes, with a parity test

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 26 (S9): `glob` scans a scope in `glob_scope`; `tree` shows a child in `visit_child` (R-server-store-04, part 3)

**Files:**
- `crates/mindmount-server/src/store/search.rs` (`glob` 364-457)
- `crates/mindmount-server/src/store/tree.rs` (`tree` 36-125)

**Interfaces:**
- `glob` and `tree` keep their signatures.
- Produces (private, `search.rs`): `struct GlobQuery<'a> { matcher: GlobMatcher, literal: Vec<String>, basename: Option<&'a str>, page_sql: &'static str, limit: usize }`;
  `glob_scope(conn: &mut PgConnection, root: &SearchRoot<'_>, scope: &Scope, query: &GlobQuery<'_>, deadline: Instant, matches: &mut Vec<FsPath>) -> AppResult<bool>`.
- Produces (private, `tree.rs`): `visit_child(folder: &Folder, child: VisibleChild, shown: FsPath, physical: FsPath, depth: u32, visited: &mut HashSet<FsPath>) -> (TreeEntry, Option<Folder>)`.

The `let limit = ...` statement in `glob` and the final `GlobResponse`/`TreeResponse` lines stay
exactly as Sections A and C left them.

- [ ] **Step 1: Name the tests that pin the behaviour**

`search::globs_with_star_and_double_star`, `search::follows_only_traversable_readable_links_with_virtual_paths`,
`search::hides_unreadable_files_and_reports_truncation`, `search::scopes_cut_by_the_query_limit_mark_the_search_partial`,
`search::a_spent_time_budget_returns_partial_results`, `search::a_statement_timeout_counts_as_an_exhausted_budget`;
`tree::` (all: depth and caps, traversable links, cycles walked once, hidden links); unit tests
`store::search::tests::`.

- [ ] **Step 2: `search.rs` — add above `glob`**

```rust
/// What `glob` looks for in every scope.
struct GlobQuery<'a> {
    matcher: GlobMatcher,
    /// The pattern's leading literal folders, which narrow each scope's range.
    literal: Vec<String>,
    /// The name of a `**/<name>` pattern, answered from the basename index.
    basename: Option<&'a str>,
    page_sql: &'static str,
    limit: usize,
}

/// Adds one scope's matches to `matches`, page by page, stopping once the scope has given one
/// more than the limit (enough to tell that the results were cut). False when the time budget
/// ran out.
async fn glob_scope(
    conn: &mut PgConnection,
    root: &SearchRoot<'_>,
    scope: &Scope,
    query: &GlobQuery<'_>,
    deadline: Instant,
    matches: &mut Vec<FsPath>,
) -> AppResult<bool> {
    let requested = &root.resolved.requested;
    let base = relative_base(scope, requested);
    let Some((lo, hi)) = narrowed_bounds(scope, &base, &query.literal) else {
        return Ok(true);
    };
    let mut scope_matches = 0;
    let mut after = lo;
    loop {
        if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
            return Ok(false);
        }
        let page: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(query.page_sql)
            .bind(root.access.tenant)
            .bind(query.basename)
            .bind(&after)
            .bind(&hi)
            .bind(root.readable.as_deref())
            .bind(SCAN_PAGE)
            .fetch_all(&mut *conn)
            .await;
        let Some(page) = within_budget(page)? else {
            return Ok(false);
        };
        let Some(last) = page.last() else {
            return Ok(true);
        };
        after = last.clone();
        let full_page = page.len() as i64 == SCAN_PAGE;
        for physical in page {
            let relative = to_relative(&physical, scope, &base);
            if !query.matcher.is_match(&relative) {
                continue;
            }
            // A virtual path past the length limit cannot be named.
            let Some(found) = requested.join_relative(&relative) else {
                continue;
            };
            matches.push(found);
            scope_matches += 1;
        }
        // One more than the limit is enough to tell that the results were cut.
        if !full_page || scope_matches > query.limit {
            return Ok(true);
        }
    }
}
```

- [ ] **Step 3: `search.rs` — rewrite `glob`'s body**

Before (after the `let limit = ...;` statement, up to `tx.rollback().await?;`):

```rust
    let matcher = matcher(&request.pattern)?;
    let literal = literal_prefix(&request.pattern);
    let basename = basename_only(&request.pattern);
    let page_sql = if basename.is_some() {
        BASENAME_PAGE_SQL
    } else {
        RANGE_PAGE_SQL
    };
    let deadline = search_deadline(&limits.search);
    ...
    'scopes: for scope in &scopes {
        ...
    }
    tx.rollback().await?;
```

After:

```rust
    let basename = basename_only(&request.pattern);
    let query = GlobQuery {
        matcher: matcher(&request.pattern)?,
        literal: literal_prefix(&request.pattern),
        basename,
        page_sql: if basename.is_some() {
            BASENAME_PAGE_SQL
        } else {
            RANGE_PAGE_SQL
        },
        limit,
    };
    let deadline = search_deadline(&limits.search);

    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut root = open_search_root(
        &mut tx,
        tenant,
        caller,
        &request.path,
        limits.links.max_link_hops,
    )
    .await?;
    let mut matches: Vec<FsPath> = Vec::new();
    let (scopes, mut reason) = match budgeted_scopes(&mut tx, &mut root, limits, deadline).await? {
        Some((scopes, truncated)) => (scopes, truncated.then_some(TruncatedReason::Scopes)),
        None => (Vec::new(), Some(TruncatedReason::Time)),
    };
    for scope in &scopes {
        if !glob_scope(&mut tx, &root, scope, &query, deadline, &mut matches).await? {
            reason = Some(TruncatedReason::Time);
            break;
        }
    }
    tx.rollback().await?;
```

The lines after `tx.rollback().await?;` (sort, dedup, truncate, the response) stay. Running out of
time still overwrites an earlier `scopes` reason, as the old `break 'scopes` did.

- [ ] **Step 4: `tree.rs` — add `visit_child` after `tree`**

```rust
/// One child of `folder` as the tree shows it, and the folder the walk goes into for it, if
/// any: a folder above `depth`, or a `traverse` link's folder target not visited yet.
fn visit_child(
    folder: &Folder,
    child: VisibleChild,
    shown: FsPath,
    physical: FsPath,
    depth: u32,
    visited: &mut HashSet<FsPath>,
) -> (TreeEntry, Option<Folder>) {
    let entry = |kind, implicit, link_target, size_bytes| TreeEntry {
        path: shown.clone(),
        kind,
        implicit,
        depth: folder.level,
        link_target,
        size_bytes,
    };
    let descend = folder.level < depth;
    let (shown_entry, next) = match child.node {
        ChildNode::Implicit { .. } => (entry(NodeKind::Dir, true, None, None), Some(physical)),
        ChildNode::Node(row) => (
            entry(row.kind, false, None, row.size_bytes),
            (row.kind == NodeKind::Dir).then_some(physical),
        ),
        ChildNode::Link { row, target } => {
            let shown_entry = entry(NodeKind::Link, false, Some(target.path.clone()), None);
            let traversable = row.traverse == Some(true) && target.kind == NodeKind::Dir;
            let next = (traversable && descend && visited.insert(target.path.clone()))
                .then_some(target.path);
            (shown_entry, next)
        }
    };
    let next = next.filter(|_| descend).map(|physical| Folder {
        physical,
        shown,
        level: folder.level + 1,
    });
    (shown_entry, next)
}
```

- [ ] **Step 5: `tree.rs` — the loop body uses it**

Before (inside `for child in listing.children`, from `let entry = |kind, ...` to the end of the
`if let Some(physical) = next.filter(..)` block):

```rust
            let entry = |kind, implicit, link_target, size_bytes| TreeEntry {
            ...
            if let Some(physical) = next.filter(|_| descend) {
                queue.push_back(Folder {
                    physical,
                    shown,
                    level: folder.level + 1,
                });
            }
```

After:

```rust
            let (entry, next) =
                visit_child(&folder, child, shown, physical, depth, &mut visited);
            entries.push(entry);
            queue.extend(next);
```

The limit check, the `let Ok(shown) = folder.shown.join(..) else { continue }` and the `physical`
join above it stay.

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --lib search::
cargo test -p mindmount-server --test it -- search:: tree:: links::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/src/store/search.rs crates/mindmount-server/src/store/tree.rs
git commit -m "refactor(server): glob scans one scope in glob_scope, tree shows one child in visit_child

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 27 (S10): one name per concept in the store (R-server-store-15, narrowed)

**Files:**
- `crates/mindmount-server/src/store/search.rs` (`Scope` 35-41 and its uses, incl. tests)
- `crates/mindmount-server/src/store/history.rs` (`Scope` 172-182 and uses 148, 191, tests 578, 600, 618)
- `crates/mindmount-server/src/store/batch/read.rs` (`Budget` 24-60 and uses 78, 286, 326, 428)
- `crates/mindmount-server/src/store/resolver.rs` (29, 107, 162, 170, 197, 204, 263, 269, tests 389, 394, 395, 400)
- `crates/mindmount-server/src/store/write.rs` (`resolved.snapshots`, 397 before S7)
- `crates/mindmount-server/src/store/batch/write.rs` (`p.resolved.snapshots`, 493)
- `crates/mindmount-server/tests/it/resolver.rs` (33, 167, 177)
- `crates/mindmount-server/src/store/locks.rs` → `crates/mindmount-server/src/store/advisory_locks.rs`;
  `store/mod.rs`, `store/locking.rs`, `store/links.rs`, `store/moves.rs`, `store/batch/write.rs`,
  `tests/it/locks.rs`, `tests/it/concurrency.rs` (imports)

**Interfaces:**
- `search::Scope` → `search::SearchScope`; `history::Scope` (private) → `ChangeScope`;
  `batch::read::Budget` (private) → `ResponseBudget`.
- `Resolved.snapshots: bool` → `Resolved.keeps_snapshots: bool`; `ChainOutcome::Done { snapshots }`
  → `ChainOutcome::Done { keeps_snapshots }`. `NodeRow.snapshots: SnapshotPolicy` keeps its name
  (it is the stored policy, not the resolved answer).
- `store::locks::{lock_key, lock_paths}` → `store::advisory_locks::{lock_key, lock_paths}`.
- Not done here: the carrier-id names (`acl_node_id`, `carrier`) — theme 3, with `CarrierId`.

- [ ] **Step 1: Name the tests that pin the behaviour**

Pure renames: the compiler is the check. Run sets: `--lib` (resolver, history, search, batch unit
tests), `it -- resolver:: history:: search:: batch:: locks:: concurrency::`.

- [ ] **Step 2: Type renames**

```bash
perl -pi -e 's/\bScope\b/SearchScope/g' crates/mindmount-server/src/store/search.rs
perl -pi -e 's/\bScope\b/ChangeScope/g' crates/mindmount-server/src/store/history.rs
perl -pi -e 's/\bBudget\b/ResponseBudget/g' crates/mindmount-server/src/store/batch/read.rs
grep -n 'ScopeRow\|ScopeVerdict\|BudgetOutcome' crates/mindmount-server/src/store/search.rs | head -3
```

Expected: `ScopeRow`, `ScopeVerdict`, `BudgetOutcome` are unchanged (`\b` does not match inside
them). Check doc comments that say "scope" in prose are untouched (the pattern is case-sensitive).

- [ ] **Step 3: `keeps_snapshots`**

In `resolver.rs`, rename exactly these (by quoted code):
- `pub snapshots: bool,` → `pub keeps_snapshots: bool,` (in `Resolved`)
- `Done { carrier_id: Uuid, snapshots: bool },` → `Done { carrier_id: Uuid, keeps_snapshots: bool },`
- in `evaluate_chain`: `let snapshots = chain` → `let keeps_snapshots = chain`, and in its
  `Ok(ChainOutcome::Done { carrier_id: deepest.acl_node_id, snapshots, })` → `keeps_snapshots,`
- in `resolve` and `resolve_each`: each `ChainOutcome::Done { carrier_id, snapshots, }` pattern
  and the `Resolved { .., snapshots, .. }` literal next to it → `keeps_snapshots`
- unit test `the_nearest_carrier_and_the_nearest_set_snapshot_policy_win`: the two
  `ChainOutcome::Done` patterns and the asserts use `keeps_snapshots`:

```rust
        let Ok(ChainOutcome::Done {
            carrier_id,
            keeps_snapshots,
        }) = evaluate("/team/a/b.md", &rows, FollowFinal::Yes)
        else {
            panic!("no link, no file: done");
        };
        assert_eq!((carrier_id, keeps_snapshots), (team, true));
        let Ok(ChainOutcome::Done {
            keeps_snapshots, ..
        }) = evaluate("/team/raw/c.md", &rows, FollowFinal::Yes)
        else {
            panic!("no link, no file: done");
        };
        assert!(!keeps_snapshots, "the nearest set policy is Off");
```

Not renamed: `row.snapshots` (lines 166-167, a `NodeRow`), the `node(.., snapshots: SnapshotPolicy)`
test helper (297, 312).

Elsewhere: `write.rs` `if resolved.snapshots {` → `if resolved.keeps_snapshots {`;
`batch/write.rs` `if !p.resolved.snapshots {` → `if !p.resolved.keeps_snapshots {`;
`tests/it/resolver.rs` `resolved.snapshots` / `inside.snapshots` / `raw.snapshots` →
`.keeps_snapshots` (3 asserts).

- [ ] **Step 4: `locks.rs` → `advisory_locks.rs`**

```bash
git mv crates/mindmount-server/src/store/locks.rs crates/mindmount-server/src/store/advisory_locks.rs
perl -pi -e 's/\b(super|store)::locks::/$1::advisory_locks::/g' \
  crates/mindmount-server/src/store/locking.rs crates/mindmount-server/src/store/links.rs \
  crates/mindmount-server/src/store/moves.rs crates/mindmount-server/src/store/batch/write.rs \
  crates/mindmount-server/tests/it/locks.rs crates/mindmount-server/tests/it/concurrency.rs
grep -rn '::locks::' crates/mindmount-server
```

Expected: the grep prints nothing. In `store/mod.rs`, delete `pub mod locks;` and insert
`pub mod advisory_locks;` between `pub mod acl;` and `pub mod anchors;` (the list is
alphabetical).

- [ ] **Step 5: Run**

```bash
cargo test -p mindmount-server --lib resolver:: history:: search:: batch::
cargo test -p mindmount-server --test it -- resolver:: history:: search:: batch:: locks:: concurrency::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/store/search.rs crates/mindmount-server/src/store/history.rs crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/resolver.rs crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/tests/it/resolver.rs crates/mindmount-server/src/store/locks.rs crates/mindmount-server/src/store/advisory_locks.rs crates/mindmount-server/src/store/mod.rs crates/mindmount-server/src/store/locking.rs crates/mindmount-server/src/store/links.rs crates/mindmount-server/src/store/moves.rs crates/mindmount-server/tests/it/locks.rs crates/mindmount-server/tests/it/concurrency.rs
git commit -m "refactor(server): distinct names for the two scopes, the response budget, snapshots and advisory locks

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 28 (S11): field docs on the central store types (R-server-store-21)

**Files:**
- `crates/mindmount-server/src/store/resolver.rs` (`TraversedLink` 16-20, `Resolved` 22-31)
- `crates/mindmount-server/src/store/node.rs` (`NodeRow` 60-82, `fetch_node`, `locked_version`)
- `crates/mindmount-server/src/store/audit.rs` (`ChangeRecord` 35-44, `record_change` 140)
- `crates/mindmount-server/src/store/write.rs` (`WriteRequest` 25-33, `commit_write` 261)

**Interfaces:** none (doc comments only).

- [ ] **Step 1: `resolver.rs`**

```rust
/// A link the resolution followed on the way to the physical path.
#[derive(Debug, Clone)]
pub struct TraversedLink {
    /// The link's own physical path.
    pub link_path: FsPath,
    /// The link's carrier: the caller must be able to read it to use the route.
    pub link_carrier: Uuid,
}

/// Where a requested path leads, read in the transaction that resolved it.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The path the caller asked for; errors name it, never `physical`.
    pub requested: FsPath,
    /// Where the path's row is or would be, once every link on the way is followed.
    pub physical: FsPath,
    /// The row at `physical`; `None` for a free path or an implicit folder.
    pub node: Option<NodeRow>,
    /// The carrier of the deepest existing node on `physical`'s chain (the node itself when
    /// it exists): its ACL governs the path, and a new node there inherits it.
    pub carrier_id: Uuid,
    /// Whether a write at `physical` records a snapshot: the nearest anchor with a set policy
    /// decides, and there is none when no anchor sets one.
    pub keeps_snapshots: bool,
    /// The links followed on the way, in order.
    pub traversed_links: Vec<TraversedLink>,
}
```

- [ ] **Step 2: `node.rs`**

```rust
/// One row of `nodes` as `NODE_COLUMNS` loads it: everything but the content.
#[derive(Debug, Clone)]
pub struct NodeRow {
    pub id: Uuid,
    /// The physical path, as stored.
    pub path: String,
    pub kind: NodeKind,
    /// For a link, the node it points at.
    pub target_id: Option<Uuid>,
    /// The link's target, loaded with the link (`NODE_COLUMNS`); `None` for other nodes.
    pub target: Option<LinkTarget>,
    /// For a link, whether searches and tree walks go on into its target.
    pub traverse: Option<bool>,
    /// The carrier whose ACL entries govern the node; the node itself when it carries entries.
    pub acl_node_id: Uuid,
    /// The caller's key for the node, unique in the tenant; it moves with the node.
    pub external_key: Option<String>,
    /// For a blob file, the digest naming its blob; `None` for inline content.
    pub blob_sha256: Option<Vec<u8>>,
    /// For a file, the SHA-256 of its content.
    pub content_sha256: Option<Vec<u8>>,
    /// For a file, the content's length in bytes.
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    /// Starts at 1 and grows by one on every content or metadata write; with `id` it makes
    /// the ETag.
    pub version: i64,
    /// For an anchor, its snapshot policy; `Inherit` on every other node.
    pub snapshots: SnapshotPolicy,
    /// The caller's JSON object for the node.
    pub metadata: serde_json::Value,
    pub created_by: String,
    pub modified_by: String,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
}
```

Above `fetch_node`:

```rust
/// The node row `id`; an error when it does not exist.
```

Above `locked_version`:

```rust
/// The node's current version, row-locked (`FOR UPDATE`) so that it cannot change before the
/// transaction ends. Preconditions compare against it.
```

- [ ] **Step 3: `audit.rs`**

```rust
/// One row of the change log, before it is written.
pub struct ChangeRecord<'a> {
    /// The node the change is about; it may be gone when the log is read.
    pub node_id: Uuid,
    pub op: ChangeOp,
    /// The node's physical path after the change.
    pub path: &'a FsPath,
    /// For a move, the physical path before it.
    pub old_path: Option<&'a FsPath>,
    /// The node's carrier after the change; the log shows the row to callers who can read it.
    pub acl_node_id: Uuid,
    /// The carrier before the change: set for a move, and for an ACL or anchor change that
    /// moved the node to another carrier.
    pub old_acl_node_id: Option<Uuid>,
    /// For new content or a deleted file, the content's SHA-256.
    pub content_sha256: Option<&'a [u8]>,
    /// With `content_sha256`, the content's size in bytes.
    pub size_bytes: Option<i64>,
}
```

Above `record_change`:

```rust
/// Writes one audit row in the request's operation. Returns the row's change id, which a
/// snapshot of the same write references.
```

- [ ] **Step 4: `write.rs`**

```rust
/// One file write, as `commit_write` and `write_locked` take it.
pub struct WriteRequest<'a> {
    /// The requested path; links on the way and a link at the path are followed.
    pub path: &'a FsPath,
    /// The new content, already ingested (inline text or an uploaded blob).
    pub content: &'a Ingested,
    /// Replaces the stored media type; `None` keeps it (a new file then has none).
    pub media_type: Option<String>,
    /// Replaces the stored metadata object; `None` keeps it (a new file gets `{}`).
    pub metadata: Option<serde_json::Value>,
    /// Sets the external key; `None` keeps the stored one.
    pub external_key: Option<String>,
    /// What the file must be for the write to go ahead.
    pub precondition: Precondition,
    pub kind: WriteKind,
}
```

Above `commit_write`:

```rust
/// Writes `write` in one locked transaction: the route and write checks, the precondition,
/// the content, its audit row and snapshot, and the answer under the request's idempotency
/// key. The caller must hold `fs:write`.
```

- [ ] **Step 5: Run**

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-server/src/store/resolver.rs crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/audit.rs crates/mindmount-server/src/store/write.rs
git commit -m "docs(server): document the fields of Resolved, NodeRow, ChangeRecord and WriteRequest

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 29 (S12): every `Access` method in `access.rs`; `line_bytes` and `stat` get their own modules (R-server-store-10, part 1)

**Files:**
- `crates/mindmount-server/src/store/access.rs` (impl block 160-378; imports 1-13)
- `crates/mindmount-server/src/store/write.rs` (`is_readable` 92-94, `impl Access<'_>` 96-151)
- `crates/mindmount-server/src/store/subtree.rs` (`impl Access<'_>` 41-57)
- `crates/mindmount-server/src/store/links.rs` (`impl Access<'_>` 216-238)
- `crates/mindmount-server/src/store/batch/mod.rs` (9-35) → new `crates/mindmount-server/src/store/ndjson.rs`
- `crates/mindmount-server/src/store/batch/read.rs` (import 12), `crates/mindmount-server/src/store/search.rs` (import 18)
- `crates/mindmount-server/src/store/node.rs` (`stat` 205-239, imports 8-11) → new `crates/mindmount-server/src/store/stat.rs`
- `crates/mindmount-server/src/api/browse.rs` (import 12)
- `crates/mindmount-server/src/store/mod.rs`

**Interfaces:**
- Methods keep their signatures; only their file changes: `Access::check_single_file_write`,
  `Access::node_below_free_path` (private), `Access::check_file_write`,
  `Access::check_subtree_writable`, `Access::link_target_perm`.
- `write::is_readable` (private) → `access::is_readable` (`pub(crate)`), used by
  `write::reject_nodes_below` and `Access::check_file_write`.
- `batch::line_bytes` → `ndjson::line_bytes` (`pub(crate)`).
- `node::stat` → `stat::stat`.

All moves are verbatim (bodies and doc comments unchanged).

- [ ] **Step 1: Name the tests that pin the behaviour**

Moves only: the compiler is the check. Run `files_write::`, `batch::`, `moves::`, `folders::`,
`links::`, `browse::`, `search::` integration tests and the `--lib` unit tests after the move.

- [ ] **Step 2: `Access` methods into `access.rs`**

Move verbatim to the end of `impl<'a> Access<'a>` in `access.rs`, in this order:
1. `check_single_file_write`, `node_below_free_path`, `check_file_write` (from `write.rs`'s
   `impl Access<'_>` block; delete that block);
2. `check_subtree_writable` (from `subtree.rs`; delete its `impl Access<'_>` block);
3. `link_target_perm` (from `links.rs`; delete its `impl Access<'_>` block).

Move `is_readable` from `write.rs` to `access.rs` (after `readable_carrier_ids`), as:

```rust
/// Whether `carrier` is among the readable carriers (`None`: no filter).
pub(crate) fn is_readable(readable: Option<&[Uuid]>, carrier: Uuid) -> bool {
    readable.is_none_or(|ids| ids.contains(&carrier))
}
```

Imports:
- `access.rs`: `use std::collections::HashMap;` → `use std::collections::{HashMap, HashSet};`; add
  `use super::subtree::SubtreeRow;` and `use super::write::{NodeBelow, node_below};`.
- `write.rs`: `use super::access::{Access, Need, readable_carrier_ids};` →
  `use super::access::{Access, is_readable, readable_carrier_ids};` (`Need` is no longer used).
- `subtree.rs`: drop `use std::collections::HashSet;`, `use super::access::Access;`, and
  `AppError` from the error import (`use crate::error::AppResult;`).
- `links.rs`: `use super::access::{Access, Perm};` → `use super::access::Access;`; drop `NodeRow`
  from the `super::node` import if the compiler reports it unused.

- [ ] **Step 3: `ndjson.rs`**

Create `crates/mindmount-server/src/store/ndjson.rs` with the items moved verbatim from
`batch/mod.rs`: `LINE_TERMINATOR_BYTES`, `ByteCount` with its `impl std::io::Write`, and
`line_bytes`, preceded by:

```rust
//! Sizes of NDJSON response lines, for the responses that stop at a byte budget.

use crate::error::{AppError, AppResult};
```

`batch/mod.rs` keeps only:

```rust
mod lookup;
mod read;
mod write;

pub use lookup::lookup;
pub use read::read_batch;
pub use write::write_batch;
```

Imports: `batch/read.rs` `use super::line_bytes;` → `use crate::store::ndjson::line_bytes;`;
`search.rs` `use super::batch::line_bytes;` → `use super::ndjson::line_bytes;`.

- [ ] **Step 4: `stat.rs`**

Create `crates/mindmount-server/src/store/stat.rs` with `stat` moved verbatim from `node.rs`
(with its doc comment), and these imports:

```rust
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use uuid::Uuid;

use super::access::{Access, Need, Target};
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
```

In `node.rs`, delete `stat` and the imports only it used:
`use super::access::{Access, Need, Target};`, `use super::resolver::{FollowFinal, resolve};`,
`use crate::app::AppState;`, `use crate::auth::Caller;`.

`api/browse.rs`: `use crate::store::node::stat as stat_node;` →
`use crate::store::stat::stat as stat_node;`.

- [ ] **Step 5: `store/mod.rs`**

Add, keeping the list alphabetical: `pub mod ndjson;` (between `pub mod moves;` and
`pub mod node;`) and `pub mod stat;` (between `pub mod settings;` and `pub mod subtree;`).

- [ ] **Step 6: Check**

```bash
grep -rn 'impl Access' crates/mindmount-server/src/store
```

Expected: only `access.rs`.

- [ ] **Step 7: Run**

```bash
cargo test -p mindmount-server --lib
cargo test -p mindmount-server --test it -- files_write:: batch:: moves:: folders:: links:: browse:: search:: tree::
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-server/src/store/access.rs crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/subtree.rs crates/mindmount-server/src/store/links.rs crates/mindmount-server/src/store/batch/mod.rs crates/mindmount-server/src/store/ndjson.rs crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/search.rs crates/mindmount-server/src/store/node.rs crates/mindmount-server/src/store/stat.rs crates/mindmount-server/src/api/browse.rs crates/mindmount-server/src/store/mod.rs
git commit -m "refactor(server): keep Access methods in access.rs; line_bytes and stat in their own modules

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 30 (S13): split `search.rs` by feature into `search/{mod,glob,grep}.rs` (R-server-store-10, part 2)

**Files:**
- `crates/mindmount-server/src/store/search.rs` → `crates/mindmount-server/src/store/search/mod.rs`
- new `crates/mindmount-server/src/store/search/glob.rs`, `crates/mindmount-server/src/store/search/grep.rs`
- `crates/mindmount-server/tests/query_plans.rs` (imports 24-26)

**Interfaces:**
- `store::search::{glob, grep}` (re-exported), `store::search::SCOPES_SQL`,
  `store::search::open_search_root` and `SearchRoot` keep their paths (`api/search.rs`, `tree.rs`,
  `tests/it/search.rs:237` unchanged).
- `BASENAME_PAGE_SQL`, `RANGE_PAGE_SQL` → `store::search::glob::`; `GREP_PAGE_SQL` →
  `store::search::grep::`.
- `literal_prefix` → `search::glob::literal_prefix`; `required_literals` →
  `search::grep::required_literals` (both `pub`, no caller outside `search`).
- Visibility: `glob.rs`/`grep.rs` reach `mod.rs`'s private items through `super::` (child modules
  see their parent's private items), so no visibility changes.

- [ ] **Step 1: Count the unit tests before**

```bash
cargo test -p mindmount-server --lib store::search 2>&1 | grep 'test result'
```

Expected: 11 passed. The same 11 must pass after the split (under `store::search::tests`,
`store::search::glob::tests`, `store::search::grep::tests`).

- [ ] **Step 2: Move the file**

```bash
mkdir crates/mindmount-server/src/store/search
git mv crates/mindmount-server/src/store/search.rs crates/mindmount-server/src/store/search/mod.rs
```

- [ ] **Step 3: Move items out of `mod.rs`, verbatim**

To `glob.rs`: `GLOB_CHARS`, `SCAN_PAGE`, `BASENAME_PAGE_SQL` (with its doc), `RANGE_PAGE_SQL`,
`literal_prefix`, `basename_only`, `narrowed_bounds`, `GlobQuery`, `glob_scope`, `glob`.

To `grep.rs`: `MAX_PREFILTER_LITERALS`, `MIN_PREFILTER_LITERAL_BYTES`, `GREP_PAGE`,
`MAX_GREP_LINE_BYTES`, `CUT_LINE_MARK`, `SUMMARY_RESERVE_BYTES`, `LIKE_ESCAPE`, `GREP_PAGE_SQL`,
`required_literals`, `contains_pattern`, `build_regex`, `IncludeFilter`, `LineHit`, `FileHits`,
`line_hits`, `display_line`, `GrepQuery`, `GrepRun` (with its impl), `grep_scope`, `grep`.

Stays in `mod.rs`: `SCOPE_KIND`, `SearchScope`, `SearchRoot`, `SCOPES_SQL`, `ScopeRow`,
`open_search_root`, `load_scope_rows`, `allowed_bounds`, `ScopeVerdict`, `scope_verdict`,
`visible_scopes`, `budgeted_scopes`, `relative_base`, `to_relative`, `matcher` (used by `glob` and
by grep's `IncludeFilter`).

Tests:
- stay in `mod.rs`'s `mod tests`: the helpers `p` and `scope` (make `scope` `pub(super)`),
  `relative_base_names_a_scope_from_the_search_root`, `to_relative_prefixes_the_scope_base`;
- to a new `#[cfg(test)] mod tests` in `glob.rs` (`use super::*;` and
  `use crate::store::search::tests::scope;`): `literal_prefix_stops_at_the_first_glob_segment`,
  `basename_only_takes_a_literal_name_under_double_star`, `narrowed_bounds_follow_the_literal_prefix`;
- to a new `#[cfg(test)] mod tests` in `grep.rs` (`use super::*;`):
  `extracts_required_literals`, `refuses_unsafe_prefilters`, `PREFILTER_CASES`,
  `every_text_the_regex_matches_contains_a_required_literal`,
  `line_hits_stops_once_enough_matches_are_found`, `line_hits_flags_context_and_never_repeats_a_line`,
  `display_line_cuts_long_lines_at_a_char_boundary`.

- [ ] **Step 4: Module lines and imports**

Top of `mod.rs` (before its `use` lines):

```rust
//! Searches under a folder and the folders its readable `traverse` links lead to. This module
//! finds the scopes; `glob` and `grep` scan them, and `tree` opens its root the same way.

pub mod glob;
pub mod grep;

pub use self::glob::glob;
pub use self::grep::grep;
```

`mod.rs` imports, after the move:

```rust
use std::sync::Arc;
use std::time::Instant;

use mindmount_proto::path::{FsPath, MAX_PATH_BYTES};
use mindmount_proto::types::NodeKind;
use globset::{GlobBuilder, GlobMatcher};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, check_requested_path, paths_allow};
use super::budget::{BudgetOutcome, limit_statement_time, ran_out_of_time, within_budget};
use super::node::{LinkTarget, stored_path};
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};
```

`glob.rs` imports:

```rust
use std::time::Instant;

use mindmount_proto::api::{GlobRequest, GlobResponse, TruncatedReason};
use mindmount_proto::path::FsPath;
use globset::GlobMatcher;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    SearchRoot, SearchScope, budgeted_scopes, matcher, open_search_root, relative_base,
    to_relative,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::budget::{BudgetOutcome, limit_statement_time, search_deadline, within_budget};
```

`grep.rs` imports:

```rust
use std::collections::{BTreeSet, VecDeque};
use std::time::Instant;

use mindmount_proto::api::{GrepLine, GrepOutput, GrepRequest, TruncatedReason};
use mindmount_proto::path::FsPath;
use globset::GlobMatcher;
use regex::{Regex, RegexBuilder};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::literal::{ExtractKind, Extractor};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    SearchRoot, SearchScope, budgeted_scopes, matcher, open_search_root, relative_base,
    to_relative,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::budget::{BudgetOutcome, limit_statement_time, search_deadline, within_budget};
use crate::store::ndjson::line_bytes;
```

Also carry into `glob.rs` and `grep.rs` the `use` line of Section A's page-size helper (SS-D05),
and into `glob.rs`/`grep.rs`/`mod.rs` any import Section C's P-D01 added for the response
constructors, each to the file whose code uses it. Then let `cargo clippy --all-targets -- -D warnings`
name any import that is unused or missing, and fix only those lines.

- [ ] **Step 5: `tests/query_plans.rs` imports**

Before:

```rust
use mindmount_server::store::search::{
    BASENAME_PAGE_SQL, GREP_PAGE_SQL, RANGE_PAGE_SQL, SCOPES_SQL,
};
```

After:

```rust
use mindmount_server::store::search::SCOPES_SQL;
use mindmount_server::store::search::glob::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL};
use mindmount_server::store::search::grep::GREP_PAGE_SQL;
```

- [ ] **Step 6: Run**

```bash
cargo test -p mindmount-server --lib store::search 2>&1 | grep 'test result'
cargo test -p mindmount-server --test it -- search:: tree::
cargo test -p mindmount-server --test query_plans
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

Expected: 11 unit tests pass; all else passes.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-server/src/store/search.rs crates/mindmount-server/src/store/search/mod.rs crates/mindmount-server/src/store/search/glob.rs crates/mindmount-server/src/store/search/grep.rs crates/mindmount-server/tests/query_plans.rs
git commit -m "refactor(server): split store search into scopes, glob and grep modules

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Section M: Mount (tasks M1–M8)

All paths are relative to the repo root `/Users/orlevi/work_dev/mindmount`. Mount paths are under
`crates/mindmount-mount/`. Line numbers are those of `a1606f2` (the branch start). Earlier tasks in
this section move lines, so every edit is also given as exact old/new text or by item name: locate
it by the text, not by the number alone.

Commands used in this section:

- core integration tests (need Docker; containers start automatically):
  `cargo test -p mindmount-mount --test it -- <module>::` (several modules after one `--`)
- lib unit tests: `cargo test -p mindmount-mount --lib -- <module>::`
- Linux-only `src/adapter.rs` / `src/runner.rs`: `docker/dev/linux-check.sh` (lint with
  `--features mindmount-cli/mount` plus the adapter and runner unit tests, in a Linux container).
  Never build or mount natively on the Mac.
- Every task ends with `cargo fmt --all`, then `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` and
  `docker/dev/linux-check.sh`. Never run two `cargo test` at once.

**Notes: disposition of each ID**

- M-D02: Task M1.
- M-D03: Task M1. The shutdown line names the mount root, not `/` (the spec allows this change).
- R-mount-rest-02: Task M5. Narrowed: `Respond<T>` stays generic (the associated type is
  R-mount-rest-08, theme 3). `readdir`, `readdirplus`, `releasedir` and `statfs` keep answering on
  the FUSE loop thread on purpose (module doc of `adapter.rs`), and `symlink`/`link`/`mknod` keep
  their direct `EPERM`, so "every callback replies through `respond`" is limited to the callbacks
  that already spawn a task.
- R-mount-rest-10: Task M6.
- R-mount-rest-11: Task M4.
- R-mount-rest-13: Task M4. Narrowed: the optional merge of `ErrorLog`'s two mutexes is dropped.
  Ruling: keep two mutexes — merging them changes which work runs under which lock (the
  `tracing::warn!` call and the line formatting sit between the two locks today), which is lock
  structure, not naming.
- R-mount-core-06: Tasks M7 (split `create` and `rename` in place) and M8 (split `core/write.rs`
  by job, the last code task). Narrowed for `rename`: only `resolve_rename_source` is extracted.
  The parallel `Option`s, the `.expect` and the `(overwrite, target_if_match)` tuple are
  R-mount-core-04 / R-mount-core-09 (theme 3); extracting them now would create functions theme 3
  deletes.
- R-mount-core-07: Task M2. Narrowed: the `Handles` wrapper type is R-mount-core-01 (theme 3, "raw
  `pub Mutex` tables"). Theme 2 adds `MountCore::insert_handle` and `MountCore::handle` (clone out
  of the table) next to `new_fh` in `src/core/mod.rs`; theme 3 moves them into the wrapper.
- R-mount-core-11: Task M6 (doc comments only).
- R-mount-core-12: Task M3 (all five items).

**Rulings**

- Ruling: M7's `create` split builds the `WriteState` once the inode is known, so the
  `WriteState::new(0, ..)` placeholder in `create` goes away as a side effect. The split still
  uses `WriteState::new` plus `mark_dirty()` / `on_server = false`, exactly as today. The named
  constructors and private fields stay with R-mount-core-03 (theme 3).
- Ruling: M2 keeps `insert_write_handle` as a one-line wrapper over `insert_handle`. It has two
  callers that would otherwise repeat the `Handle::Write { .. }` literal.
- Ruling: M3 makes `list_server_folder` private. Its only caller is `folder_entries` in the same
  file, and a `pub(crate)` function returning the new private `Listed` would trip the
  `private_interfaces` lint.
- Ruling: no new tests in this section. Every item is pinned by existing tests, named in each
  task. The M-D03 fallback (an inode that left the table while its write was live) is not
  reachable from a test; `failures::shutdown_reports_what_it_could_not_save_and_keeps_the_buffer`
  pins the normal path of the same line.
- Ruling: no change to `docs/specs/2026-10-24-mindmount-mount-design.md`, the README or
  `docker/mount-e2e/known-pjdfstest-failures.txt`. No kernel-visible behaviour changes; the
  design spec does not describe the shutdown fallback path.

**Ordering**

- M1–M6 are in-place refactors, in any order among themselves; the order below keeps each diff
  small. M2, M3, M6 and M7 edit `src/core/write.rs`; M8 moves those edited items, so M8 comes
  after all of them (spec: moves last).
- M8 ends with the full `docker/mount-e2e/run.sh --bench` (binding rules 3 and 6).

**For other sections**

- No mount API used by another crate changes. `MountCore`'s public methods, `ShutdownReport` and
  `mindmount_mount::remote::Health` keep their names, except `Health::reachable()` →
  `Health::is_reachable()` (M4). It has no caller outside the mount crate
  (`crates/mindmount-cli` does not use it).
- Section C (CC-D05, `Auth`) may touch `crates/mindmount-mount/tests/it/remote.rs:43` and
  `crates/mindmount-mount/tests/common/mod.rs:326` (`Auth::open("t")`) and
  `src/test_support.rs:23` (`Auth::Bearer(..)`). Section C owns those lines; M4 touches only
  `tests/it/remote.rs:35` (`remote.health().reachable()`).

---

### Task 31 (M1): one helper for a record's whole-version key, one for the path to log (M-D02, M-D03)

**Files:**
- Modify: `crates/mindmount-mount/src/content.rs:1-41` (import, new `ContentKey::whole_of`)
- Modify: `crates/mindmount-mount/src/core/mod.rs:214-222` (new `path_for_log` after `path_of`)
- Modify: `crates/mindmount-mount/src/core/read.rs:157-161`, `:360-365`
- Modify: `crates/mindmount-mount/src/core/write.rs:176-181`, `:404-413`, `:713-718`, `:750-761`
- Modify: `crates/mindmount-mount/src/core/prefetcher.rs:288-303`
- Modify: `crates/mindmount-mount/src/core/shutdown.rs:76-82`

**Interfaces:**
- Produces: `impl ContentKey { pub fn whole_of(meta: &EntryMeta) -> Option<ContentKey> }`
  (`src/content.rs`).
- Produces: `impl MountCore { pub(crate) fn path_for_log(&self, ino: Ino) -> FsPath }`
  (`src/core/mod.rs`).
- Consumes: `ContentKey::whole`, `MountCore::path_of`, `MountConfig::root`.

- [ ] **Step 1: Name the tests that pin the behaviour.** No new test.
  - The cache key at open: `read_small::a_second_open_within_freshness_sends_no_request_and_keeps_the_page_cache`,
    `read_small::a_stale_record_at_open_costs_one_stat_and_reuses_the_cached_copy`,
    `read_small::a_first_open_that_fetches_a_newer_version_drops_the_kernels_size`.
  - The key after a save: `write::saving_a_large_file_does_not_copy_it_into_the_content_cache`,
    `write::a_read_write_open_saves_over_the_version_it_loaded`, the whole `write::` module.
  - Inline content from a subtree read:
    `prefetch::a_repeat_walk_reads_metadata_only_and_fetches_only_changed_files`.
  - The paths in log lines: `write::a_write_to_a_released_handle_is_discarded_and_logged_once`,
    `read_large::a_remote_save_between_chunks_fails_the_read_instead_of_mixing_versions`,
    `failures::shutdown_reports_what_it_could_not_save_and_keeps_the_buffer`.

  Run them before the change: `cargo test -p mindmount-mount --test it -- read_small:: write:: prefetch:: read_large:: failures::`. Expected: all pass.

- [ ] **Step 2: Add `ContentKey::whole_of`.** In `src/content.rs`, add the import after
  `use std::sync::Mutex;` block (keep `use uuid::Uuid;`):

```rust
use mindmount_proto::types::EntryMeta;
use uuid::Uuid;
```

  and add the method in `impl ContentKey`, after `pub fn whole(..)`:

```rust
    /// The whole version a record names. Only a record with both a node and a version names
    /// one (an implicit folder has neither), so only such a record can be cached.
    pub fn whole_of(meta: &EntryMeta) -> Option<Self> {
        meta.node_id
            .zip(meta.version)
            .map(|(node, version)| Self::whole(node, version))
    }
```

- [ ] **Step 3: Use it at the four sites.**

  `src/core/read.rs` `open_whole` (`:158-161`), before:

```rust
        let recorded = meta
            .node_id
            .zip(meta.version)
            .map(|(node, version)| ContentKey::whole(node, version));
```

  after:

```rust
        let recorded = ContentKey::whole_of(meta);
```

  `src/core/write.rs` `after_upload` (`:715-718`), before:

```rust
        let version = meta
            .node_id
            .zip(meta.version)
            .map(|(node, version)| ContentKey::whole(node, version));
```

  after (`meta` is a `Fresh<EntryMeta>`; `&meta` derefs to `&EntryMeta`):

```rust
        let version = ContentKey::whole_of(&meta);
```

  `src/core/write.rs` `cache_saved` (`:754-761`), before:

```rust
        let (Some((node, version)), Some(etag)) = (meta.node_id.zip(meta.version), &meta.etag)
        else {
            return;
        };
        if !fits {
            return;
        }
        let key = ContentKey::whole(node, version);
        if self
```

  after:

```rust
        let (Some(key), Some(etag)) = (ContentKey::whole_of(meta), &meta.etag) else {
            return;
        };
        if !fits {
            return;
        }
        if self
```

  `src/core/prefetcher.rs` `cache_inline_content` (`:292-302`), before:

```rust
        let Some((node, version)) = item
            .meta
            .as_ref()
            .and_then(|meta| meta.node_id.zip(meta.version))
        else {
            return;
        };
        let _ = self
            .inner
            .content
            .insert(ContentKey::whole(node, version), content.as_bytes());
```

  after:

```rust
        let Some(key) = item.meta.as_ref().and_then(ContentKey::whole_of) else {
            return;
        };
        let _ = self.inner.content.insert(key, content.as_bytes());
```

  The ranged-chunk keys (`ContentKey::chunk(..)` in `read.rs`) and `open_ranged`'s
  `ContentKey::whole(node_id, version)` (built from fields it already destructured) stay as they
  are.

- [ ] **Step 4: Add `MountCore::path_for_log`.** In `src/core/mod.rs`, right after `path_of`
  (`:214-222`):

```rust
    /// The path to name in an error line about `ino`. An inode that left the table meanwhile
    /// (rare: a live write's file forgotten) is named by the mount root.
    pub(crate) fn path_for_log(&self, ino: Ino) -> FsPath {
        self.path_of(ino)
            .unwrap_or_else(|_| self.inner.config.root.clone())
    }
```

- [ ] **Step 5: Use it at the four sites.**

  `src/core/write.rs` `buffer_failure_of` (`:176-181`), before:

```rust
    fn buffer_failure_of(&self, ino: Ino, error: &io::Error) -> Errno {
        let path = self
            .path_of(ino)
            .unwrap_or_else(|_| self.inner.config.root.clone());
        self.buffer_failure(&path, error)
    }
```

  after:

```rust
    fn buffer_failure_of(&self, ino: Ino, error: &io::Error) -> Errno {
        self.buffer_failure(&self.path_for_log(ino), error)
    }
```

  `src/core/write.rs` `write` (`:405-411`), before:

```rust
            if let Some(ino) = self.inner.released_writes.take(fh) {
                let path = self
                    .path_of(ino)
                    .unwrap_or_else(|_| self.inner.config.root.clone());
                self.inner
                    .errors
                    .record("write", &path, Errno::EBADF, WRITE_AFTER_RELEASE);
            }
```

  after:

```rust
            if let Some(ino) = self.inner.released_writes.take(fh) {
                let path = self.path_for_log(ino);
                self.inner
                    .errors
                    .record("write", &path, Errno::EBADF, WRITE_AFTER_RELEASE);
            }
```

  `src/core/read.rs` `log_read_failure` (`:360-365`), before:

```rust
    fn log_read_failure(&self, ino: Ino, failure: ChunkFailure) -> Errno {
        let path = self
            .path_of(ino)
            .unwrap_or_else(|_| self.inner.config.root.clone());
        self.log_failure(Op::Read, &path, failure.errno, &failure.detail)
    }
```

  after:

```rust
    fn log_read_failure(&self, ino: Ino, failure: ChunkFailure) -> Errno {
        let path = self.path_for_log(ino);
        self.log_failure(Op::Read, &path, failure.errno, &failure.detail)
    }
```

  `src/core/shutdown.rs` `record_unsaved` (`:77`), before:

```rust
        let path = self.path_of(ino).unwrap_or_else(|_| FsPath::root());
```

  after (this is the one behaviour change: with `--root /proj` the line and `report.failed` name
  `/proj`, not `/`):

```rust
        let path = self.path_for_log(ino);
```

  `FsPath` is still used in `shutdown.rs` (`ShutdownReport::failed`), so its import stays.

- [ ] **Step 6: Run.** `cargo test -p mindmount-mount --test it -- read_small:: write:: prefetch:: read_large:: failures::`,
  then `cargo test -p mindmount-mount --lib`. Expected: all pass. Then `cargo fmt --all`,
  `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --workspace`, `docker/dev/linux-check.sh`. Expected: clean.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/src/content.rs crates/mindmount-mount/src/core/mod.rs \
  crates/mindmount-mount/src/core/read.rs crates/mindmount-mount/src/core/write.rs \
  crates/mindmount-mount/src/core/prefetcher.rs crates/mindmount-mount/src/core/shutdown.rs
git commit -m "refactor(mount): one helper each for a record's cache key and the path to log

Shutdown now names the mount root, like the other log lines, when a file's
inode has left the table.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 32 (M2): one way to store and take out an open handle (R-mount-core-07)

**Files:**
- Modify: `crates/mindmount-mount/src/core/mod.rs:102-116` (`Handle` derives `Clone`), `:240-242`
  (new methods after `new_fh`)
- Modify: `crates/mindmount-mount/src/core/read.rs:21-28` (`ReadSource` derives `Clone`),
  `:54-63`, `:79-118`, `:133-138`, `:271-279`, `:313-321`
- Modify: `crates/mindmount-mount/src/core/write.rs:289-305`, `:867-875`

**Interfaces:**
- Produces: `#[derive(Clone)] pub(crate) enum Handle`, `#[derive(Clone)] pub(crate) enum ReadSource`.
- Produces: `impl MountCore { pub(crate) fn insert_handle(&self, handle: Handle) -> u64; pub(crate) fn handle(&self, fh: u64) -> Result<Handle, Errno> }`.
- Removes: the local `enum Source` in `MountCore::read`.
- Unchanged: `new_fh` (still used by `opendir`), `write_handle_state`'s signature,
  `save_handle`'s `contains_key` check, `release`'s `remove`.

Lock order (binding rule 4): `handle` clones under the std mutex and returns; nothing is awaited
while it is held, exactly as the `Source` block did. Performance (rule 3): a clone is one `Arc`
or `Bytes` refcount bump, as before.

- [ ] **Step 1: Name the tests that pin the behaviour.** No new test.
  - virtual handle: `read_small::status_files_are_read_with_direct_io`;
  - whole: `read_small::reads_a_small_file`;
  - ranged: `read_large::opening_a_large_file_fetches_nothing_and_head_reads_one_chunk`,
    `read_large::a_read_spanning_chunks_and_past_eof_is_clamped`;
  - read handle on a buffer: `write::a_reader_sees_a_new_files_content_before_it_is_saved`;
  - write handle, readable and not: `append::reading_through_an_append_handle_switches_to_the_whole_file`,
    `write::writing_through_a_read_only_handle_is_ebadf`;
  - `write_handle_state`'s `EBADF`: `write::a_write_to_a_released_handle_is_discarded_and_logged_once`.

- [ ] **Step 2: Derive `Clone`.** In `src/core/mod.rs`, before:

```rust
/// An open file handle.
pub(crate) enum Handle {
```

  after:

```rust
/// An open file handle. Every payload is shared (`Bytes`, `Arc`), so a clone is cheap: a
/// handle is cloned out of the table and used once the table's lock is gone.
#[derive(Clone)]
pub(crate) enum Handle {
```

  In `src/core/read.rs`, before `pub(crate) enum ReadSource {` add `#[derive(Clone)]`.

- [ ] **Step 3: Add the two methods.** In `src/core/mod.rs`, right after `new_fh` (`:240-242`):

```rust
    /// Stores an open file handle under a new number.
    pub(crate) fn insert_handle(&self, handle: Handle) -> u64 {
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(fh, handle);
        fh
    }

    /// The open handle `fh`, cloned out of the table: no std mutex is held across an await.
    pub(crate) fn handle(&self, fh: u64) -> Result<Handle, Errno> {
        let handles = self.inner.handles.lock().unwrap();
        handles.get(&fh).cloned().ok_or(Errno::EBADF)
    }
```

- [ ] **Step 4: Use `insert_handle` at the five insert sites.**

  `read.rs` `open` (`:54-63`), before:

```rust
        if let Some(state) = self.write_state(ino) {
            let fh = self.new_fh();
            self.inner.handles.lock().unwrap().insert(
                fh,
                Handle::Read {
                    ino,
                    source: ReadSource::Buffer(state),
                },
            );
            return Ok(Opened::fresh(fh));
        }
```

  after:

```rust
        if let Some(state) = self.write_state(ino) {
            let fh = self.insert_handle(Handle::Read {
                ino,
                source: ReadSource::Buffer(state),
            });
            return Ok(Opened::fresh(fh));
        }
```

  `read.rs` `open_virtual` (`:133-138`), before:

```rust
        let fh = self.new_fh();
        self.inner
            .handles
            .lock()
            .unwrap()
            .insert(fh, Handle::Virtual(Bytes::from(text)));
```

  after:

```rust
        let fh = self.insert_handle(Handle::Virtual(Bytes::from(text)));
```

  `read.rs` `install_whole` (`:271-278`), before:

```rust
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(
            fh,
            Handle::Read {
                ino,
                source: ReadSource::Whole(Arc::new(file)),
            },
        );
```

  after:

```rust
        let fh = self.insert_handle(Handle::Read {
            ino,
            source: ReadSource::Whole(Arc::new(file)),
        });
```

  `read.rs` `open_ranged` (`:313-320`), before:

```rust
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(
            fh,
            Handle::Read {
                ino,
                source: ReadSource::Ranged(Arc::new(file)),
            },
        );
```

  after:

```rust
        let fh = self.insert_handle(Handle::Read {
            ino,
            source: ReadSource::Ranged(Arc::new(file)),
        });
```

  `write.rs` `insert_write_handle` (`:289-305`), before:

```rust
    fn insert_write_handle(
        &self,
        ino: Ino,
        state: Arc<AsyncMutex<WriteState>>,
        mode: OpenMode,
    ) -> u64 {
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(
            fh,
            Handle::Write {
                ino,
                state,
                readable: mode.read,
            },
        );
        fh
    }
```

  after:

```rust
    fn insert_write_handle(
        &self,
        ino: Ino,
        state: Arc<AsyncMutex<WriteState>>,
        mode: OpenMode,
    ) -> u64 {
        self.insert_handle(Handle::Write {
            ino,
            state,
            readable: mode.read,
        })
    }
```

- [ ] **Step 5: `read` matches the cloned handle; the mirror enum goes.** `read.rs`
  `MountCore::read` (`:79-118`), replace the whole function with:

```rust
    pub async fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Bytes, Errno> {
        match self.handle(fh)? {
            Handle::Virtual(bytes) => {
                let start = (offset as usize).min(bytes.len());
                let end = (start + size as usize).min(bytes.len());
                Ok(bytes.slice(start..end))
            }
            Handle::Read {
                source: ReadSource::Whole(file),
                ..
            } => read_at(&file, offset, size),
            Handle::Read {
                ino,
                source: ReadSource::Ranged(file),
            } => self.read_ranged(ino, &file, offset, size).await,
            Handle::Read {
                source: ReadSource::Buffer(state),
                ..
            } => self.read_from_buffer(state, true, offset, size).await,
            Handle::Write {
                state, readable, ..
            } => self.read_from_buffer(state, readable, offset, size).await,
        }
    }
```

  `write.rs` `write_handle_state` (`:867-875`), before:

```rust
        match self.inner.handles.lock().unwrap().get(&fh) {
            Some(Handle::Write { ino, state, .. }) => Ok((*ino, state.clone())),
            _ => Err(Errno::EBADF),
        }
```

  after:

```rust
        match self.handle(fh)? {
            Handle::Write { ino, state, .. } => Ok((ino, state)),
            Handle::Virtual(_) | Handle::Read { .. } => Err(Errno::EBADF),
        }
```

  Remove imports that became unused (clippy names them; expected: none in `read.rs`, since
  `Arc`, `Bytes` and `WriteState` are still used there).

- [ ] **Step 6: Run.** `cargo test -p mindmount-mount --test it -- read_small:: read_large:: write:: append::`,
  then `cargo test -p mindmount-mount --lib`. Expected: all pass. Then the full checks:
  `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --workspace`, `docker/dev/linux-check.sh`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/src/core/mod.rs crates/mindmount-mount/src/core/read.rs \
  crates/mindmount-mount/src/core/write.rs
git commit -m "refactor(mount): one insert and one clone-out for open handles

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 33 (M3): readability in `dir.rs`, `namespace.rs`, `read.rs` (R-mount-core-12)

**Files:**
- Modify: `crates/mindmount-mount/src/core/dir.rs:1-251` (new `Listed`, new `push_listed`, seven
  signatures)
- Modify: `crates/mindmount-mount/src/core/namespace.rs:319-326` (`local_target`)
- Modify: `crates/mindmount-mount/src/core/mod.rs:316-326` (new `existing_meta` after `fetch_meta`)
- Modify: `crates/mindmount-mount/src/core/read.rs:65-66`, `:146-156`, `:269`, `:282-294`, `:304`
- Modify: `crates/mindmount-mount/src/core/write.rs:332`, `:515`
- Modify: `crates/mindmount-mount/src/core/lookup.rs:137`

**Interfaces:**
- Produces (private to `core::dir`): `struct Listed { name: String, attr: Attr }`;
  `fn push_listed(&self, folder: &FsPath, meta: Fresh<EntryMeta>, sent_at: Instant, entries: &mut Vec<Listed>) -> Result<(), Errno>`.
- Changes: `list_server_folder` goes from `pub(crate)` to private and returns `Vec<Listed>`
  (only caller: `folder_entries`).
- Produces: `impl MountCore { pub(crate) async fn existing_meta(&self, path: &FsPath) -> Result<EntryMeta, Errno> }` in `core/mod.rs`.
- Removes: `MountCore::meta_for_open` (`read.rs:150-152`).
- Renames: `MountCore::note_served` → `MountCore::keep_kernel_cache_for` (same signature,
  `(&self, ino: Ino, key: ContentKey, etag: &str) -> bool`). `FileTable::note_served` keeps its
  name.

- [ ] **Step 1: Name the tests that pin the behaviour.** No new test.
  - listings: the whole `dirs::` module (`lists_every_entry_in_name_order_across_pages_and_fills_their_records`,
    `links_are_symlinks_and_the_status_folder_is_hidden`, `the_status_folder_lists_its_files`,
    `local_names_sort_in_among_server_names`, `a_server_name_wins_over_a_local_entry_of_the_same_name`);
    `emptied_folders::` (keep/adopt/merge rules); `prefetch::a_recursive_walk_reads_the_subtree_instead_of_every_folder_and_file`
    (`entries_from_snapshot`);
  - `local_target`: `namespace::a_folder_rename_onto_a_local_folder_with_entries_is_enotempty`,
    `namespace::renaming_onto_a_local_new_file_replaces_it`;
  - `existing_meta`: `read_small::a_404_at_open_invalidates_the_record`,
    `write::truncate_without_an_open_handle_saves_immediately`,
    `write::a_partial_overwrite_keeps_the_rest_of_the_file`, `lookup::finds_files_folders_and_links`
    (readlink);
  - `keep_kernel_cache_for`: `read_small::a_second_open_within_freshness_sends_no_request_and_keeps_the_page_cache`,
    `read_small::a_remote_change_drops_the_kernel_copy_and_reads_whole_new_content`.

- [ ] **Step 2: `Listed` and `push_listed` in `dir.rs`.** Add after the imports (before
  `impl MountCore {`):

```rust
/// One entry of a folder listing, before `opendir` numbers it.
struct Listed {
    name: String,
    attr: Attr,
}
```

  Add this method inside `impl MountCore`, right after `entries_from_snapshot`:

```rust
    /// Adds one server entry of `folder` to `entries`, storing its record as answered to a
    /// request sent at `sent_at`. The status folder's name in the mount root is the mount's
    /// own and is never listed from the server.
    fn push_listed(
        &self,
        folder: &FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
        entries: &mut Vec<Listed>,
    ) -> Result<(), Errno> {
        if self.is_status_folder(folder, &meta.name) {
            return Ok(());
        }
        let child = folder.join(&meta.name).map_err(join_errno)?;
        let name = meta.name.clone();
        let attr = self.record_meta(&child, meta, sent_at);
        entries.push(Listed { name, attr });
        Ok(())
    }
```

- [ ] **Step 3: The seven signatures and their bodies.**

  `opendir` (`:18-42`), before:

```rust
        let mut entries = if VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
            VirtualNode::STATUS_DIR_FILES
                .into_iter()
                .map(|node| (node.name().to_owned(), self.virtual_entry(node).attr))
                .collect()
        } else {
            self.folder_entries(ino).await?
        };
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
```

  after:

```rust
        let mut entries = if VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
            VirtualNode::STATUS_DIR_FILES
                .into_iter()
                .map(|node| Listed {
                    name: node.name().to_owned(),
                    attr: self.virtual_entry(node).attr,
                })
                .collect()
        } else {
            self.folder_entries(ino).await?
        };
        entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
```

  and before:

```rust
        let items = [(".".to_owned(), dot), ("..".to_owned(), dotdot)]
            .into_iter()
            .chain(entries)
            .enumerate()
            .map(|(index, (name, attr))| DirItem {
```

  after:

```rust
        let dots = [
            Listed {
                name: ".".to_owned(),
                attr: dot,
            },
            Listed {
                name: "..".to_owned(),
                attr: dotdot,
            },
        ];
        let items = dots
            .into_iter()
            .chain(entries)
            .enumerate()
            .map(|(index, Listed { name, attr })| DirItem {
```

  `folder_entries` (`:82`): `-> Result<Vec<(String, Attr)>, Errno>` becomes
  `-> Result<Vec<Listed>, Errno>`. Body unchanged.

  `list_server_folder` (`:114-148`), before (signature and inner loop):

```rust
    pub(crate) async fn list_server_folder(
        &self,
        path: &FsPath,
    ) -> Result<Vec<(String, Attr)>, Errno> {
```

```rust
            for meta in page.map(|page| page.entries) {
                if self.is_status_folder(path, &meta.name) {
                    continue;
                }
                let child = path.join(&meta.name).map_err(join_errno)?;
                entries.push((meta.name.clone(), self.record_meta(&child, meta, sent_at)));
            }
```

  after:

```rust
    async fn list_server_folder(&self, path: &FsPath) -> Result<Vec<Listed>, Errno> {
```

```rust
            for meta in page.map(|page| page.entries) {
                self.push_listed(path, meta, sent_at, &mut entries)?;
            }
```

  `entries_from_snapshot` (`:150-165`), replace with:

```rust
    fn entries_from_snapshot(
        &self,
        path: &FsPath,
        children: &[Fresh<EntryMeta>],
        taken: Instant,
    ) -> Result<Vec<Listed>, Errno> {
        let mut entries = Vec::with_capacity(children.len());
        for meta in children.iter().cloned() {
            self.push_listed(path, meta, taken, &mut entries)?;
        }
        Ok(entries)
    }
```

  `keep_emptied_children` (`:175-178`), before:

```rust
    fn keep_emptied_children(&self, folder: &FsPath, entries: &[(String, Attr)]) {
        let noted = self.inner.inodes.lock().unwrap().emptied_children(folder);
        for child in noted {
            if !entries.iter().any(|(name, _)| name == child.name()) {
```

  after:

```rust
    fn keep_emptied_children(&self, folder: &FsPath, entries: &[Listed]) {
        let noted = self.inner.inodes.lock().unwrap().emptied_children(folder);
        for child in noted {
            if !entries.iter().any(|listed| listed.name == child.name()) {
```

  `lists_anything_on_server` (`:198-202`), replace with:

```rust
    fn lists_anything_on_server(&self, folder: &FsPath, entries: &[Listed]) -> bool {
        entries.iter().any(|listed| {
            folder
                .join(&listed.name)
                .is_ok_and(|child| self.has_record(&child))
        })
    }
```

  `adopt_local_folders_on_server` (`:206-214`): the signature's `entries: &[(String, Attr)]`
  becomes `entries: &[Listed]`, and before:

```rust
            let listed_as_folder = entries
                .iter()
                .any(|(name, attr)| name == child.name() && attr.kind == Kind::Dir);
```

  after:

```rust
            let listed_as_folder = entries
                .iter()
                .any(|listed| listed.name == child.name() && listed.attr.kind == Kind::Dir);
```

  `merge_local_children` (`:225-237`): the signature's `entries: &mut Vec<(String, Attr)>`
  becomes `entries: &mut Vec<Listed>`, and before:

```rust
            if entries.iter().any(|(name, _)| name == child.name()) {
                continue;
            }
            if let Some(entry) = self.local_entry(&child) {
                entries.push((child.name().to_owned(), entry.attr));
            }
```

  after:

```rust
            if entries.iter().any(|listed| listed.name == child.name()) {
                continue;
            }
            if let Some(entry) = self.local_entry(&child) {
                entries.push(Listed {
                    name: child.name().to_owned(),
                    attr: entry.attr,
                });
            }
```

- [ ] **Step 4: `local_target` names every kind.** `namespace.rs:320-325`, before:

```rust
        match kind {
            Kind::Dir => RenameTarget::LocalFolder {
                empty: !self.inner.inodes.lock().unwrap().has_local_descendants(to),
            },
            _ => RenameTarget::LocalFile,
        }
```

  after:

```rust
        match kind {
            Kind::Dir => RenameTarget::LocalFolder {
                empty: !self.inner.inodes.lock().unwrap().has_local_descendants(to),
            },
            Kind::File | Kind::Symlink => RenameTarget::LocalFile,
        }
```

- [ ] **Step 5: `existing_meta` in `core/mod.rs`, used at all four sites.** Add right after
  `fetch_meta` (`:316-326`):

```rust
    /// `fetch_meta` for a path that must exist: a real `404` is `ENOENT`.
    pub(crate) async fn existing_meta(&self, path: &FsPath) -> Result<EntryMeta, Errno> {
        self.fetch_meta(path).await?.ok_or(Errno::ENOENT)
    }
```

  `read.rs` `open` (`:65-66`), before:

```rust
        let path = self.path_of(ino)?;
        let meta = self.meta_for_open(&path).await?;
```

  after (the why from `meta_for_open`'s doc moves here):

```rust
        let path = self.path_of(ino)?;
        // A fresh record, else `stat`: it decides small vs large and pins ranged reads. A stale
        // one could pin a large file to a version that is already gone, making the first read
        // fail with a false `ESTALE`. (The kernel's own lookup or getattr right before `open`
        // usually leaves a fresh record, so this rarely costs a request.)
        let meta = self.existing_meta(&path).await?;
```

  Delete `meta_for_open` with its doc comment (`read.rs:146-152`). In `open_whole`'s doc
  (`read.rs:155`), replace `` `meta` is always fresh here (`meta_for_open`), `` with
  `` `meta` is always fresh here (see `open`), ``.

  `write.rs:332` (`new_write_state`) and `write.rs:515` (`truncate_closed_file`), before:

```rust
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
```

  after (both sites):

```rust
        let meta = self.existing_meta(&path).await?;
```

  `lookup.rs:137` (`readlink`), before:

```rust
            None => self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?,
```

  after:

```rust
            None => self.existing_meta(&path).await?,
```

- [ ] **Step 6: Rename the core's `note_served`.** `read.rs:285`, before:

```rust
    pub(crate) fn note_served(&self, ino: Ino, key: ContentKey, etag: &str) -> bool {
```

  after:

```rust
    pub(crate) fn keep_kernel_cache_for(&self, ino: Ino, key: ContentKey, etag: &str) -> bool {
```

  Its doc comment stays. Call sites: `read.rs:269`
  `let keep_cache = self.note_served(ino, key, &etag);` →
  `let keep_cache = self.keep_kernel_cache_for(ino, key, &etag);`, and `read.rs:304`
  `self.note_served(ino, ContentKey::whole(node_id, version), &etag)` →
  `self.keep_kernel_cache_for(ino, ContentKey::whole(node_id, version), &etag)`. The inner call
  `self.inner.files.note_served(..)` (`read.rs:286`) is `FileTable`'s and keeps its name.

- [ ] **Step 7: Run.** `cargo test -p mindmount-mount --test it -- dirs:: emptied_folders:: prefetch:: namespace:: read_small:: write:: lookup::`,
  then `cargo test -p mindmount-mount --lib`. Expected: all pass. Then the full checks:
  `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --workspace`, `docker/dev/linux-check.sh`.

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-mount/src/core/dir.rs crates/mindmount-mount/src/core/namespace.rs \
  crates/mindmount-mount/src/core/mod.rs crates/mindmount-mount/src/core/read.rs \
  crates/mindmount-mount/src/core/write.rs crates/mindmount-mount/src/core/lookup.rs
git commit -m "refactor(mount): named listing entries, one existing-record helper, clearer names

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 34 (M4): names for the reachability check and for anonymous state tuples (R-mount-rest-11, R-mount-rest-13)

**Files:**
- Modify: `crates/mindmount-mount/src/remote.rs:202`, `:212`, `:552`, `:560`
- Modify: `crates/mindmount-mount/src/core/lookup.rs:239`
- Modify: `crates/mindmount-mount/tests/it/remote.rs:35` (signature change only)
- Modify: `crates/mindmount-mount/src/prefetch.rs:15-45`, `:73`, `:144-150`, `:162-168`
- Modify: `crates/mindmount-mount/src/meta.rs:17-21`, `:52-53`, `:75-77`, `:94`, `:102-112`, `:120`
- Modify: `crates/mindmount-mount/src/status.rs:16-22`, `:55-64`

**Interfaces:**
- Renames: `pub fn Health::reachable(&self) -> bool` → `pub fn Health::is_reachable(&self) -> bool`.
- Produces (private): `prefetch::Run { root: FsPath, opendirs: usize, last_at: Instant }`,
  `type FolderEntries = HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>>;` (private to
  `prefetch.rs`), `meta::Record { meta: EntryMeta, asked_at: Instant }`,
  `status::PreviousLine { text: String, at: Instant }`.
- No public signature of `RecursiveDetector`, `SubtreeSnapshot`, `MetaCache` or `ErrorLog`
  changes.

- [ ] **Step 1: Name the tests that pin the behaviour.** No new test.
  - `remote::tests::the_latest_outcome_decides_reachability` (lib),
    `remote::counts_requests_and_records_health` (it; the assert at `tests/it/remote.rs:35`),
    `remote::an_unreachable_server_is_reported_and_fails_fast` (it), `failures::the_status_file_reports_requests_and_reachability`,
    `failures::the_status_file_says_unknown_before_any_request`;
  - `prefetch::tests::a_walk_into_one_folder_triggers_after_three_opendirs`,
    `prefetch::tests::sibling_listings_and_slow_walks_do_not_trigger`,
    `prefetch::tests::the_snapshot_derives_implicit_folders_in_name_order` (lib);
  - the four `meta::tests::` (lib) and `lookup::metadata_records_are_fresh_for_one_second` (it);
  - `status::tests::a_line_repeating_the_previous_one_within_a_second_is_dropped`,
    `status::tests::two_failures_with_different_details_are_both_kept` (lib).

- [ ] **Step 2: `is_reachable`.** `remote.rs:202`, before
  `pub fn reachable(&self) -> bool {` → after `pub fn is_reachable(&self) -> bool {`. Callers,
  each `reachable()` → `is_reachable()`:
  - `remote.rs:212` `self.last_failure.is_some() && !self.reachable()` →
    `self.last_failure.is_some() && !self.is_reachable()`;
  - `remote.rs:552` `!health.reachable() && !health.is_known_down(),` →
    `!health.is_reachable() && !health.is_known_down(),`;
  - `remote.rs:560` `assert!(health.reachable() && !health.is_known_down());` →
    `assert!(health.is_reachable() && !health.is_known_down());`;
  - `core/lookup.rs:239` `if health.reachable() {` → `if health.is_reachable() {`;
  - `tests/it/remote.rs:35` `remote.health().reachable(),` → `remote.health().is_reachable(),`.

- [ ] **Step 3: `Run` and `FolderEntries` in `prefetch.rs`.** Before (`:15-45`):

```rust
/// Spots a recursive walk from the sequence of `opendir` calls.
pub struct RecursiveDetector {
    window: Duration,
    min_run: usize,
    run: Option<(FsPath, usize, Instant)>,
}
```

  after:

```rust
/// Spots a recursive walk from the sequence of `opendir` calls.
pub struct RecursiveDetector {
    window: Duration,
    min_run: usize,
    run: Option<Run>,
}

/// The walk being watched: its root, the `opendir`s seen in it, and when the last one came.
struct Run {
    root: FsPath,
    opendirs: usize,
    last_at: Instant,
}
```

  and `observe`, before:

```rust
        if let Some((root, count, last)) = &mut self.run
            && now.duration_since(*last) <= self.window
            && path != root
            && path.is_same_or_descendant_of(root)
        {
            *count += 1;
            *last = now;
            return (*count >= self.min_run).then(|| root.clone());
        }
        self.run = Some((path.clone(), 1, now));
        None
```

  after:

```rust
        if let Some(run) = &mut self.run
            && now.duration_since(run.last_at) <= self.window
            && *path != run.root
            && path.is_same_or_descendant_of(&run.root)
        {
            run.opendirs += 1;
            run.last_at = now;
            return (run.opendirs >= self.min_run).then(|| run.root.clone());
        }
        self.run = Some(Run {
            root: path.clone(),
            opendirs: 1,
            last_at: now,
        });
        None
```

  Add after `SUBTREE_RETRY_BACKOFF` (`:13`):

```rust
/// A snapshot's folders while it is built, each with its entries by name (an anchor then
/// replaces an implicit folder of the same name).
type FolderEntries = HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>>;
```

  Use it at the three sites: `:73`
  `let mut folders: HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>> = HashMap::new();` →
  `let mut folders = FolderEntries::new();`; `:145` and `:163`
  `folders: &mut HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>>,` →
  `folders: &mut FolderEntries,`.

- [ ] **Step 4: `Record` in `meta.rs`.** Before (`:17-21`):

```rust
pub struct MetaCache {
    records: HashMap<FsPath, (EntryMeta, Instant)>,
```

  after:

```rust
pub struct MetaCache {
    records: HashMap<FsPath, Record>,
```

  and add after the `MetaCache` struct:

```rust
/// A server record and when its request was *sent*: the time an answer is compared by.
struct Record {
    meta: EntryMeta,
    asked_at: Instant,
}
```

  Sites:
  - `put_at` (`:52-53`) `.insert(path.clone(), (meta.into_inner(), sent_at));` →

```rust
            self.records.insert(
                path.clone(),
                Record {
                    meta: meta.into_inner(),
                    asked_at: sent_at,
                },
            );
```

  - `own_change` (`:75-77`) `.retain(|record, _| !record.is_same_or_descendant_of(path)),` →
    `.retain(|record_path, _| !record_path.is_same_or_descendant_of(path)),` (the key is a path,
    not a record);
  - `put_own` (`:94`) `self.records.insert(path, (meta.into_inner(), at));` →

```rust
        let record = Record {
            meta: meta.into_inner(),
            asked_at: at,
        };
        self.records.insert(path, record);
```

  - `fresh` (`:103-106`) →

```rust
        self.records
            .get(path)
            .filter(|record| record.asked_at.elapsed() < self.freshness)
            .map(|record| &record.meta)
```

  - `latest` (`:111`) `self.records.get(path).map(|(meta, _)| meta)` →
    `self.records.get(path).map(|record| &record.meta)`;
  - `is_outdated` (`:120`) `.is_some_and(|(_, at)| *at > sent_at);` →
    `.is_some_and(|record| record.asked_at > sent_at);`.

- [ ] **Step 5: `PreviousLine` in `status.rs`.** Before (`:20-21`):

```rust
    /// The previous line's `op path errno detail`, and when it was recorded.
    previous: Mutex<Option<(String, Instant)>>,
```

  after:

```rust
    previous: Mutex<Option<PreviousLine>>,
```

  and add after the `ErrorLog` struct:

```rust
/// The previous line's `op path errno detail`, and when it was recorded.
struct PreviousLine {
    text: String,
    at: Instant,
}
```

  `repeats_previous` (`:57-62`), before:

```rust
        let repeat = previous
            .as_ref()
            .is_some_and(|(last, at)| *last == what && at.elapsed() < REPEAT_WINDOW);
        if !repeat {
            *previous = Some((what, Instant::now()));
        }
```

  after:

```rust
        let repeat = previous
            .as_ref()
            .is_some_and(|last| last.text == what && last.at.elapsed() < REPEAT_WINDOW);
        if !repeat {
            *previous = Some(PreviousLine {
                text: what,
                at: Instant::now(),
            });
        }
```

  `ErrorLog` keeps its two mutexes (see the Ruling in the Notes).

- [ ] **Step 6: Run.** `cargo test -p mindmount-mount --lib -- remote:: prefetch:: meta:: status::`,
  then `cargo test -p mindmount-mount --test it -- remote:: failures:: lookup:: prefetch::`.
  Expected: all pass. Then the full checks: `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`,
  `docker/dev/linux-check.sh`.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/src/remote.rs crates/mindmount-mount/src/core/lookup.rs \
  crates/mindmount-mount/tests/it/remote.rs crates/mindmount-mount/src/prefetch.rs \
  crates/mindmount-mount/src/meta.rs crates/mindmount-mount/src/status.rs
git commit -m "refactor(mount): is_reachable, and named structs for tuple state

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 35 (M5): one helper for every fuser callback that answers from a task (R-mount-rest-02)

**Files:**
- Modify: `crates/mindmount-mount/src/adapter.rs:51-58` (`respond`), `:265-277`, `:298-301`,
  `:319-325`, `:335-362`, `:413-423`, `:425-430`, `:442-455`, `:468-469`, `:484-485`, `:496-497`,
  `:508-509`, `:522-526`, `:531-534`

**Interfaces:**
- Changes (private): `Mindmount::respond` takes a closure that gets its own `MountCore` clone:

```rust
fn respond<R, T, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F)
where
    R: Respond<T>,
    T: Send + 'static,
    F: Future<Output = Result<T, Errno>> + Send + 'static;
```

- Unchanged: the `Respond<T>` trait and its impls (the associated type is R-mount-rest-08,
  theme 3); `init`, `statfs`, `readdir`, `readdirplus`, `releasedir` (loop thread, by design);
  `symlink`, `link`, `mknod` (`EPERM`); `rename`'s flag check (answered on the loop thread).
- Behaviour: a name that is not UTF-8 is now refused from the task (`EINVAL`), not on the loop
  thread. The kernel sees the same answer; no request is sent either way.

`adapter.rs` is Linux-only: this task is checked only by `docker/dev/linux-check.sh` (clippy with
`--features mindmount-cli/mount` builds it) and the e2e run at the end of M8.

- [ ] **Step 1: Name the tests that pin the behaviour.** No new test.
  - `adapter::tests::replies_and_the_filesystem_can_move_to_tasks` (Linux lib test, run by
    `linux-check.sh`) checks the replies stay `Send + 'static` and `Mindmount: Filesystem`.
  - The kernel path is covered by the e2e suite (`docker/mount-e2e/run.sh`), run once at the end
    of M8 (binding rule 6).

- [ ] **Step 2: The new `respond`.** Replace `adapter.rs:51-58`:

```rust
    /// Runs `work` on a tokio task and answers the kernel from that task.
    fn respond<R: Respond<T>, T: Send + 'static>(
        &self,
        reply: R,
        work: impl Future<Output = Result<T, Errno>> + Send + 'static,
    ) {
        self.runtime.spawn(async move { reply.send(work.await) });
    }
```

  with:

```rust
    /// Runs `work` on a tokio task, with its own `MountCore`, and answers the kernel from
    /// that task.
    fn respond<R, T, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F)
    where
        R: Respond<T>,
        T: Send + 'static,
        F: Future<Output = Result<T, Errno>> + Send + 'static,
    {
        let work = work(self.core.clone());
        self.runtime.spawn(async move { reply.send(work.await) });
    }
```

- [ ] **Step 3: Each callback becomes one `respond` call.** The `name_of` check moves into the
  future: `name_of(name)` runs on the loop thread (the `&OsStr` is borrowed), and its `Result`
  is unwrapped with `?` inside the task. Replace each body as follows (signatures unchanged).

  `lookup` (`:266-271`):

```rust
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.lookup(parent.0, &name?).await
        });
```

  `getattr` (`:275-276`):

```rust
        self.respond(reply, move |core| async move { core.getattr(ino.0).await });
```

  `setattr` (`:298-301`):

```rust
        self.respond(reply, move |core| async move {
            core.setattr(ino.0, fh.map(|f| f.0), SetAttr { size }).await
        });
```

  `readlink` (`:320-324`):

```rust
        self.respond(reply, move |core| async move {
            core.readlink(ino.0).await.map(Bytes::from)
        });
```

  `mkdir` (`:336-343`):

```rust
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.mkdir(parent.0, &name?).await.map(Lookup::Found)
        });
```

  `unlink` (`:347-352`):

```rust
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.unlink(parent.0, &name?).await
        });
```

  `rmdir` (`:356-361`):

```rust
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.rmdir(parent.0, &name?).await
        });
```

  `rename` (`:413-422`), keeping the flag checks above it (`:410-413`) as they are. Before:

```rust
        let (name, newname) = match (name_of(name), name_of(newname)) {
            (Ok(name), Ok(newname)) => (name, newname),
            (Err(errno), _) | (_, Err(errno)) => return reply.err(errno),
        };
        let core = self.core.clone();
        self.respond(reply, async move {
            core.rename(parent.0, &name, newparent.0, &newname, no_replace)
                .await
        });
```

  after (`name?` is evaluated before `newname?`, so the first bad name's error wins, as today):

```rust
        let (name, newname) = (name_of(name), name_of(newname));
        self.respond(reply, move |core| async move {
            core.rename(parent.0, &name?, newparent.0, &newname?, no_replace)
                .await
        });
```

  `open` (`:426-429`):

```rust
        self.respond(reply, move |core| async move {
            core.open(ino.0, OpenMode::from_flags(flags.0)).await
        });
```

  `create` (`:442-454`):

```rust
        let name = name_of(name);
        let mode = OpenMode {
            write: true,
            ..OpenMode::from_flags(flags)
        };
        self.respond(reply, move |core| async move {
            core.create(parent.0, &name?, mode).await
        });
```

  `read` (`:468-469`):

```rust
        self.respond(reply, move |core| async move {
            core.read(fh.0, offset, size).await
        });
```

  `write` (`:484-485`), the copy stays on the loop thread (the kernel's slice is borrowed):

```rust
        let data = Bytes::copy_from_slice(data);
        self.respond(reply, move |core| async move {
            core.write(fh.0, offset, data).await
        });
```

  `flush` (`:496-497`):

```rust
        self.respond(reply, move |core| async move { core.flush(fh.0).await });
```

  `fsync` (`:508-509`):

```rust
        self.respond(reply, move |core| async move { core.fsync(fh.0).await });
```

  `release` (`:522-526`):

```rust
        self.respond(reply, move |core| async move {
            core.release(fh.0).await;
            Ok(())
        });
```

  `opendir` (`:531-534`):

```rust
        self.respond(reply, move |core| async move {
            core.opendir(ino.0).await.map(Opened::fresh)
        });
```

  After this, `grep -n "self.core.clone()" crates/mindmount-mount/src/adapter.rs` finds only the
  one inside `respond`. `cargo fmt` may re-wrap the one-liners; accept its layout.

- [ ] **Step 4: Run.** `docker/dev/linux-check.sh` (clippy over the adapter with
  `--features mindmount-cli/mount`, then `adapter::` and `runner::` lib tests, then the CLI's
  mount tests). Expected: clean, all pass. If clippy reports a type it cannot infer for `?` in
  one of the async blocks, write that block's first line as `let name = name?;` and pass
  `&name`; do not add annotations elsewhere. Then on the host: `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings` (the adapter is not built on macOS; this checks
  nothing else broke), `cargo test --workspace`.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-mount/src/adapter.rs
git commit -m "refactor(mount): every task-answered fuser callback is one respond call

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 36 (M6): doc comments on the rule-bearing functions (R-mount-core-11, R-mount-rest-10)

**Files:**
- Modify: `crates/mindmount-mount/src/errno.rs:58`
- Modify: `crates/mindmount-mount/src/core/write.rs` (`new_write_state` `:325`, `write` `:402`,
  `setattr` `:457`, `send_whole` `:672`)
- Modify: `crates/mindmount-mount/src/core/read.rs` (`read_ranged` `:324`, `read_at` `:529`)
- Modify: `crates/mindmount-mount/src/core/lookup.rs` (`lookup` `:17`, `getattr` `:41`)
- Modify: `crates/mindmount-mount/src/core/dir.rs` (`parent_ino` `:240`)
- Modify: `crates/mindmount-mount/src/core/shutdown.rs` (`ShutdownReport` `:14-15`)

**Interfaces:** none (comments only).

- [ ] **Step 1: The stale `Op::Append` doc.** `errno.rs:58`, before:

```rust
    /// An append whose outcome or base is unknown (not mapped today; kept for exhaustiveness).
```

  after:

```rust
    /// An append whose outcome or base is unknown; maps like `Save`.
```

- [ ] **Step 2: Add the doc comments.** Insert each comment directly above the item (after any
  attributes, before `pub`/`async`/`fn`/`struct`). Line numbers are of `a1606f2`; M1–M3 shift
  them, so locate each by its signature.

  `write.rs`, above `async fn new_write_state(`:

```rust
    /// The first write handle on a file in this mount: `O_TRUNC` starts empty, a write-only
    /// `O_APPEND` keeps only the appended bytes, and anything else loads the version this open
    /// saw. A readable handle makes that version the base of the next save.
```

  `write.rs`, above `pub async fn write(`:

```rust
    /// Writes into the file's shared buffer. Past `MAX_FILE_BYTES` it is `EFBIG` before
    /// anything else; a write that does not continue an append-only buffer switches it to a
    /// whole-file buffer first. A handle released lately (a memory mapping's write-back) is
    /// `EBADF`, logged once.
```

  `write.rs`, above `pub async fn setattr(`:

```rust
    /// Only a size change is acted on; mode, owner and times are accepted and not stored. It
    /// cuts the open buffer, or loads, cuts and saves a file nobody here has open. Virtual
    /// files are read-only (`EROFS`).
```

  `write.rs`, above `async fn send_whole(`:

```rust
    /// Uploads the whole buffer: `If-None-Match: *` for a file not on the server yet, else
    /// `If-Match` on the base ETag (unconditional when none is known). The key is recorded as
    /// pending before the request, so a lost answer is retried with it (rule 4).
```

  `read.rs`, above `async fn read_ranged(`:

```rust
    /// Reads a large file's range chunk by chunk, each chunk pinned to the version opened. A
    /// read that starts where the previous one ended is sequential and starts read-ahead past
    /// its last chunk.
```

  `read.rs`, above `pub(crate) fn read_at(`:

```rust
/// Up to `size` bytes at `offset`, fewer at the end of the file. An interrupted read is
/// retried; any other error is `EIO`.
```

  `lookup.rs`, above `pub async fn lookup(`:

```rust
    /// The status folder's names first, then this mount's local entries, then the server. A
    /// name nobody has is a negative entry the kernel caches for `negative_ttl`; a folder this
    /// mount emptied answers as a local folder.
```

  `lookup.rs`, above `pub async fn getattr(`:

```rust
    /// Virtual nodes answer from memory and the root keeps answering while the server is down
    /// (`getattr_root`). An unlinked or replaced inode answers from itself, and the answer
    /// always carries `ino`, whatever its path names now.
```

  `dir.rs`, above `fn parent_ino(`:

```rust
    /// The `..` entry. The root and the status folder have the root as parent, and so does an
    /// inode whose parent this mount no longer knows.
```

  `shutdown.rs`, above `#[derive(Debug, Default)]` of `pub struct ShutdownReport`:

```rust
/// What `shutdown` did: how many buffers it uploaded, and the files it could not save (each
/// also logged; their buffers stay in place).
```

- [ ] **Step 3: Run.** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test -p mindmount-mount --lib`, `cargo test --workspace`, `docker/dev/linux-check.sh`.
  Expected: clean (comments only).

- [ ] **Step 4: Commit**

```bash
git add crates/mindmount-mount/src/errno.rs crates/mindmount-mount/src/core/write.rs \
  crates/mindmount-mount/src/core/read.rs crates/mindmount-mount/src/core/lookup.rs \
  crates/mindmount-mount/src/core/dir.rs crates/mindmount-mount/src/core/shutdown.rs
git commit -m "docs(mount): state the rules of the undocumented core functions

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 37 (M7): split `create` by strategy and take the source resolution out of `rename` (R-mount-core-06, part 1)

**Files:**
- Modify: `crates/mindmount-mount/src/core/write.rs:187-252` (`create`; new `create_exclusive`,
  `create_local` right after it)
- Modify: `crates/mindmount-mount/src/core/namespace.rs:149-238` (`rename`; new
  `resolve_rename_source` right after it)

**Interfaces:**
- Produces (private, `core::write`):
  - `async fn create_exclusive(&self, path: &FsPath, buffer: WriteBuffer) -> Result<(WriteState, EntryMeta), Errno>`
  - `fn create_local(&self, path: &FsPath, buffer: WriteBuffer) -> WriteState`
- Produces (private, `core::namespace`):
  `async fn resolve_rename_source(&self, from: &FsPath, origin: Option<Origin>) -> Result<(Option<Origin>, Kind), Errno>`
- Unchanged: `create`'s and `rename`'s signatures, the request order and count, and the lock
  order (no lock is taken in the new functions except the `inodes` std mutex, released before
  any await, as today).

- [ ] **Step 1: Name the tests that pin the behaviour.** No new test.
  - exclusive create: `write::an_exclusive_create_exists_on_the_server_at_once`,
    `write::an_exclusive_create_of_a_taken_name_is_eexist`,
    `write::an_exclusive_create_answers_with_the_times_getattr_reports`,
    `prefetch::an_exclusive_create_inside_a_walk_shows_in_the_next_listing`;
  - plain create: `write::a_python_style_write_creates_the_file_with_one_upload`,
    `write::touch_creates_an_empty_file_at_release`,
    `write::a_create_keeps_its_time_when_its_save_lands_at_release`,
    `write::rejected_names_are_eperm_without_a_request`;
  - rename sources: the whole `namespace::` module, plus
    `emptied_folders::renaming_the_only_entry_out_of_a_folder_keeps_the_folder` and
    `emptied_folders::an_emptied_folder_keeps_its_parent_non_empty_and_moves_with_it` (the
    emptied-folder branch).

- [ ] **Step 2: Split `create`.** Replace `create` (`write.rs:187-252`, doc comment included)
  with these three functions:

```rust
    /// Spec "Creating": a plain create lives in this mount until its first upload; an
    /// exclusive create (`O_EXCL`) asks the server at once, because only the server can
    /// make it exclusive across mounts.
    pub async fn create(
        &self,
        parent: Ino,
        name: &str,
        mode: OpenMode,
    ) -> Result<(Entry, Opened), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;

        let buffer = self.new_buffer(&path)?;
        let (state, server_record) = if mode.exclusive {
            let (state, record) = self.create_exclusive(&path, buffer).await?;
            (state, Some(record))
        } else {
            (self.create_local(&path, buffer), None)
        };
        let ino = state.ino;
        // Installing a write state happens under the file's InodeLock (Concurrency model
        // rule 1), even though a new name rarely has one yet.
        let inode = self.lock_inode(ino).await;
        self.inner
            .files
            .set_served_etag(ino, state.base_etag.clone());
        let state = self.install_write(&inode, state);
        let fh = self.insert_write_handle(ino, state, mode);
        // The kernel caches this answer: it carries the times later `getattr`s report.
        let attr = match server_record {
            Some(record) => self.attr_of(&path, &record),
            None => {
                let mut attr = self.local_attr(ino, Kind::File, 0);
                self.show_unsaved_write(&mut attr);
                attr
            }
        };
        Ok((self.entry(attr), Opened::fresh(fh)))
    }

    /// `O_EXCL`: a `PUT` with `If-None-Match: *` creates the empty file on the server now.
    /// Its answer is the base of the next save and the record `create` answers with.
    async fn create_exclusive(
        &self,
        path: &FsPath,
        buffer: WriteBuffer,
    ) -> Result<(WriteState, EntryMeta), Errno> {
        let meta = self
            .inner
            .remote
            .put(
                path,
                reqwest::Body::from(Bytes::new()),
                Some(0),
                WriteCondition::IfAbsent,
                Uuid::new_v4(),
            )
            .await
            .map_err(|error| {
                self.remote_failure(Op::ExclusiveCreate, path, &error, RecordOnFailure::Keep)
            })?;
        let base_etag = meta.etag.clone();
        let record = meta.clone().into_inner();
        self.apply_own_change(path, OwnChange::Created { meta });
        let ino = self.inner.inodes.lock().unwrap().ino_for(path, Kind::File);
        Ok((WriteState::new(ino, buffer, base_etag), record))
    }

    /// A plain create: an empty, dirty file that only this mount knows until its first upload.
    fn create_local(&self, path: &FsPath, buffer: WriteBuffer) -> WriteState {
        let ino =
            self.inner
                .inodes
                .lock()
                .unwrap()
                .add_local(path, Kind::File, Origin::PendingCreate);
        let mut state = WriteState::new(ino, buffer, None);
        state.mark_dirty();
        state.on_server = false;
        state
    }
```

  What stays the same: the buffer is still made before the `PUT` (a full local disk still fails
  before any request), the `PUT`, `apply_own_change` and `ino_for` run in the same order, and
  the state is installed under the InodeLock exactly as before. `EntryMeta` and `WriteBuffer`
  are already imported in `write.rs`.

- [ ] **Step 3: Take the source resolution out of `rename`.** In `namespace.rs`, before
  (`:199-210`):

```rust
        let (source_origin, source_kind) = match source_origin {
            Some(Origin::LocalFolder) => (source_origin, Kind::Dir),
            Some(Origin::PendingCreate) => (source_origin, Kind::File),
            Some(Origin::Server) | None => match self.fetch_meta(&from).await? {
                Some(source) => (source_origin, Kind::of(&source)),
                // A folder this mount emptied moves as the local folder it now is.
                None => {
                    self.keep_emptied_folder(&from).ok_or(Errno::ENOENT)?;
                    (Some(Origin::LocalFolder), Kind::Dir)
                }
            },
        };
```

  after:

```rust
        let (source_origin, source_kind) =
            self.resolve_rename_source(&from, source_origin).await?;
```

  and add after `rename`:

```rust
    /// What the source of a rename is once the locks are held: a local folder or a pending
    /// create is known from its inode, anything else from the server. A folder this mount
    /// emptied moves as the local folder it now is.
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

  The rest of `rename` (the parallel `Option`s, the `.expect`, the `(overwrite,
  target_if_match)` tuple) stays for theme 3 (R-mount-core-04, R-mount-core-09).

- [ ] **Step 4: Run.** `cargo test -p mindmount-mount --test it -- write:: namespace:: emptied_folders:: prefetch::`,
  then `cargo test -p mindmount-mount --lib`. Expected: all pass. Then the full checks:
  `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --workspace`, `docker/dev/linux-check.sh`.

- [ ] **Step 5: Commit**

```bash
git add crates/mindmount-mount/src/core/write.rs crates/mindmount-mount/src/core/namespace.rs
git commit -m "refactor(mount): split create by strategy and rename's source resolution

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 38 (M8): split `core/write.rs` by job; full e2e run (R-mount-core-06, part 2)

**Files:**
- Move: `crates/mindmount-mount/src/core/write.rs` → `crates/mindmount-mount/src/core/write/mod.rs`
  (`git mv`, keeps history)
- Create: `crates/mindmount-mount/src/core/write/open.rs`
- Create: `crates/mindmount-mount/src/core/write/upload.rs`
- Create: `crates/mindmount-mount/src/core/write/release.rs`
- Unchanged: `crates/mindmount-mount/src/core/mod.rs:13` (`mod write;`) and `:22`
  (`use write::ReleasedWrites;`) — the re-export below keeps that path.

**Interfaces:**
- No function signature or visibility changes, except one re-export: `write/mod.rs` gets
  `pub(super) use release::ReleasedWrites;`.
- Private items stay private. Rust lets a child module use its parent's private items, so the
  items that stay in `write/mod.rs` (`lock_live`, `check_file_size`, `APPEND_WITHOUT_BASE`,
  `buffer_failure`, `new_buffer`, `switch_to_whole`, `truncate_buffer`, ...) need no new
  visibility. Every item that moves to a child and is called from outside that child is already
  `pub` or `pub(crate)` (`commit`, `load_into`, `open_for_write`, `release_write`, `flush`,
  `fsync`, `create`). If the compiler reports a private item called across files, the list
  below has it in the wrong file: fix the placement, do not widen the visibility.

- [ ] **Step 1: Name the tests that pin the behaviour.** The full mount suite:
  `cargo test -p mindmount-mount --test it` and `cargo test -p mindmount-mount --lib`. Run both
  before the move. Expected: all pass. This is a verbatim move, so the same tests must pass
  after it.

- [ ] **Step 2: Make the folder.**

```bash
mkdir crates/mindmount-mount/src/core/write
git mv crates/mindmount-mount/src/core/write.rs crates/mindmount-mount/src/core/write/mod.rs
```

- [ ] **Step 3: Move items verbatim, doc comments with them.** Move each item with its doc
  comment and attributes, with no edits to its body. Each moved `MountCore` method goes into an
  `impl MountCore { .. }` block in its new file. Keep the order the items have today within each
  file.

  **`write/open.rs`** — opening a file for writing (create, join, load):
  - `impl MountCore`: `create`, `create_exclusive`, `create_local` (from M7), `open_for_write`,
    `joinable_write_state`, `insert_write_handle`, `join_write_state`, `new_write_state`,
    `load_into`.

  **`write/upload.rs`** — the commit protocol and its types:
  - `const MAX_UPLOADS_PER_COMMIT`, `fn outcome_unknown`, `struct Attempt`,
    `enum UploadOutcome`, `impl Attempt`;
  - `impl MountCore`: `commit`, `upload_once`, `send_append`, `send_whole`, `after_upload`,
    `cache_saved`, `conflict_detail`.

  **`write/release.rs`** — saves at flush/fsync, and the last close:
  - `const DISCARDED_AT_RELEASE`, `const SAVE_AT_RELEASE_FAILED`,
    `const RECENTLY_RELEASED_WRITES`, `pub(crate) struct ReleasedWrites`,
    `struct ReleasedWrite`, `impl ReleasedWrites`;
  - `impl MountCore`: `flush`, `fsync`, `save_handle`, `release_write`, `save_at_release`.

  **Stays in `write/mod.rs`** — shared checks and buffer helpers, writes and truncates:
  - `const WRITE_AFTER_RELEASE`, `const APPEND_OUTCOME_UNKNOWN`, `const APPEND_WITHOUT_BASE`,
    `async fn lock_live`, `fn check_file_size`;
  - `impl MountCore`: `check_writable_mount`, `check_create_name`, `base_etag_for`,
    `buffer_failure`, `buffer_failure_of`, `new_buffer`, `write`, `setattr`, `truncate_buffer`,
    `truncate_closed_file`, `check_append_settled`, `switch_to_whole`, `read_from_buffer`,
    `write_handle_state`.

- [ ] **Step 4: Module declarations and imports.** At the top of `write/mod.rs`, after its
  `use` lines:

```rust
mod open;
mod release;
mod upload;

pub(super) use release::ReleasedWrites;
```

  In the children, reach the core with `crate::core::..` and the parent with `super::..`. The
  expected imports (trim what clippy reports unused; add only what the compiler asks for):

  `write/open.rs`:

```rust
use std::io;
use std::sync::Arc;

use mindmount_client::{WriteCondition, reqwest};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, parse_etag};
use bytes::Bytes;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attr::{Entry, Ino, Kind, OpenMode, Opened, file_size};
use crate::buffer::{WriteBuffer, WriteState};
use crate::content::ContentKey;
use crate::core::virtual_node::refuse_virtual;
use crate::core::{Handle, MountCore, OwnChange, RecordOnFailure};
use crate::errno::{Errno, Op};
use crate::inodes::Origin;
use crate::locks::InodeGuard;
use crate::names::join_errno;
```

  `write/upload.rs`:

```rust
use mindmount_client::{ClientError, WriteCondition};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use uuid::Uuid;

use crate::attr::file_size;
use crate::buffer::{BufferMode, PendingUpload, WriteState};
use crate::config::IN_MEMORY_UPLOAD_MAX_BYTES;
use crate::content::ContentKey;
use crate::core::{Binding, MountCore, OwnChange, RecordOnFailure};
use crate::errno::{Errno, Op, errno_for};
use crate::locks::InodeGuard;
use crate::remote::Fresh;

use super::APPEND_WITHOUT_BASE;
```

  `write/release.rs`:

```rust
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use mindmount_proto::path::FsPath;
use tokio::sync::Mutex as AsyncMutex;

use crate::attr::Ino;
use crate::buffer::WriteState;
use crate::core::{Binding, MountCore, log_failure_records};
use crate::errno::Errno;
use crate::inodes::Origin;
use crate::locks::InodeGuard;
```

  `write/mod.rs` (what remains; `Handle` is used by `write_handle_state`, and
  `Op` by `check_append_settled`/`switch_to_whole`):

```rust
use std::io;
use std::sync::Arc;

use mindmount_proto::path::FsPath;
use bytes::Bytes;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};

use crate::attr::{Entry, Ino, Kind, SetAttr, file_size};
use crate::buffer::{BufferMode, WriteBuffer, WriteState};
use crate::config::MAX_FILE_BYTES;
use crate::errno::{Errno, Op};
use crate::locks::InodeGuard;
use crate::names::{NameCheck, check_new_name};

use super::{Handle, MountCore, VirtualNode};
```

  If a child needs `lock_live` or `check_file_size`, import it as `use super::lock_live;` (by the
  list above none does: both are used only by items that stay in `mod.rs`).

- [ ] **Step 5: Check the move is verbatim.** Every function body must be unchanged:

```bash
git diff -M --stat HEAD -- crates/mindmount-mount/src/core/
git show HEAD:crates/mindmount-mount/src/core/write.rs | grep -cE '^    (pub(\([a-z]+\))? )?(async )?fn '
cat crates/mindmount-mount/src/core/write/*.rs | grep -cE '^    (pub(\([a-z]+\))? )?(async )?fn '
```

  Expected: the two method counts are equal. Expected line counts, roughly: `mod.rs` about 300,
  `open.rs` about 230, `upload.rs` about 240, `release.rs` about 130.

- [ ] **Step 6: Run.** `cargo fmt --all`, `cargo fmt --all --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test -p mindmount-mount --lib`,
  `cargo test -p mindmount-mount --test it`, then `cargo test --workspace`,
  `docker/dev/linux-check.sh`. Expected: all pass.

- [ ] **Step 7: Commit**

```bash
git add crates/mindmount-mount/src/core/write.rs crates/mindmount-mount/src/core/write/mod.rs \
  crates/mindmount-mount/src/core/write/open.rs crates/mindmount-mount/src/core/write/upload.rs \
  crates/mindmount-mount/src/core/write/release.rs
git commit -m "refactor(mount): split core/write.rs into open, upload and release modules

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

- [ ] **Step 8: Full mount e2e with the benchmark (binding rules 3 and 6).** This is the last
  step of the mount section. Run it in the background and wait for the completion notice (never
  poll with `pgrep -f`); it takes about 15 minutes:

```bash
docker/mount-e2e/run.sh --bench
```

  Expected: pytest, fsx and pjdfstest pass against the baseline in
  `docker/mount-e2e/known-pjdfstest-failures.txt` with no new failure and no newly fixed line,
  and every request-count assert of the benchmark passes. A failure here is a regression from
  M1–M8: bisect by task (check out each task's commit in turn and re-run only the failing
  pytest, `docker/mount-e2e/run.sh -k <test>`). Do not edit the baseline. No commit for this
  step.

---
