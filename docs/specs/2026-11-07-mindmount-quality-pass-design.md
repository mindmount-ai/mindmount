# mindmount quality pass: design

**Status:** approved by the user on 2026-11-07, part by part, in a brainstorming session.

**Source:** `2026-11-07-mindmount-quality-review.md` gives the file:line evidence for every item below. IDs such as `ST-T05` (quality review) and `R-server-store-03` (open rust-skills finding) refer to that file.

## Goal

Make the test suite trustworthy, then remove the structural debt and the Rust-rule violations that two reviews found on 2026-11-07. Behaviour stays the same.

The work has three themes. Each theme is one plan, one branch and one PR:

| Order | Theme | Touches |
|---|---|---|
| 1 | Test code: redundant, weak and duplicated tests | Test code only |
| 2 | Clean-code refactors | Production code |
| 3 | Rust rules: types, errors, observability | Production code |

The themes run in this order, one after the other. The plan for a theme is written only after the previous theme's PR is merged, because line numbers move.

**Why tests come first:** themes 2 and 3 change and add tests. If the test cleanup came later, it would review tests that had already changed. With the tests cleaned first, themes 2 and 3 start from a trusted suite and touch tests only where a signature changes.

## Binding rules

These rules apply to every task in every theme. They follow the approved 2026-10-25 clean-code spec.

1. **No wire or API behaviour change.** Status codes, JSON shapes and header names stay the same. The OpenAPI document does not change, except where an item below names the change.
   - Exception: an error message whose text is wrong today may change (`P-D02`). The error code and status stay the same.
   - The client crate's public Rust API may change: it has no users (see the "no users yet" decision). The CLI's commands, flags and output do not change.
2. **External config keys do not change.** This covers file keys and `MINDMOUNT_*` env vars.
3. **Mount performance does not change.** The e2e benchmark's request-count asserts must still pass.
4. **Mount lock order does not change:** InodeLock → WriteState tokio mutex → std mutexes. A std mutex is never held across an await.
5. **Every task leaves the workspace green:**
   - `cargo fmt --all --check`;
   - `cargo clippy --all-targets -- -D warnings`;
   - `cargo test --workspace`;
   - for mount and CLI changes, also `docker/dev/linux-check.sh`.
6. **Mount behaviour is checked in Docker, never on the host Mac.** The full e2e suite (`docker/mount-e2e/run.sh --bench`) runs after the mount tasks of a theme and at the end of the theme.
7. **A test is deleted only when another test still covers its behaviour.** The task names that covering test.
8. **No new dependencies or dev-dependencies.** Property and snapshot tests from the review become table tests.
9. **Follow the house style:** match the surrounding code, comments only for a non-obvious why, named constants, early returns.

## Out of scope

These go to GitHub issues, not to this work:

- The 51 open bugs from the first diagnosis pass (bugs, security, performance). They change behaviour, which is a different kind of risk. This includes the `batch/read.rs:415/:480` rebase that can show a path over 4096 bytes.
- The two fixes held back as risky: the blob grace period counted from the last claim, and mount links whose target is outside the mount root.

## Theme 1: test code

**Scope:** `tests/`, `#[cfg(test)]` modules, `mindmount-testkit`, and the test-code findings of the rust-skills review (all Part B items tagged Theme 1). Production code changes only where a test needs a hook.

### 1A. Delete redundant tests

Each task names the test that still covers the behaviour.

- `ST-T05`: `a_retried_move_replays_the_move`, a subset of the overwriting-move test.
- `ST-T01`: about 13 scope refusals already in the `scopes.rs` table, including the whole tests `acl_needs_admin` and `admin_writes_need_admin` in `client_routes.rs`, and the "nothing written" count after the 403 in `links.rs:142-145`.
- `ST-T03`: the restricted half of `files_write.rs:427-449`, the same as `concealment.rs:106-120`.
- `ST-T06`: the client copy of the subtree 413 test (`client.rs:814-822`).
- `M-T05`: `errors_keep_their_number` (`adapter.rs:643-647`).
- `M-T01`: `write.rs:643`. `write.rs:670` moves to `append.rs` and stays: it is the only test that catches an fsync that skips the pending replay.
- `CC-T04`: the CLI `ls` path-parse test. The ttl test stays: it guards an earlier bug.
- `CC-T03`: `anchor_set_turns_snapshots_on`, after its `anchor_removed` output assertion moves to another test. The CLI tests that set an anchor through the client use `anchor set` through the CLI.
- `P-T03`: `files_pattern_extends_the_files_prefix`.

### 1B. Strengthen weak assertions

Assert the exact value, not only "it failed" or "it is ok".

- **Error codes, not only status codes:** `ST-T06` (assert `(413, "too_large")` in `batch.rs:1364`); `ST-T10` (the auth `is_err()` checks, 11 places, including PR #3's `nbf` test); PR #3's rewritten settings 403 test; the status-only refusals in the rust-skills test findings.
- **Mount:** `M-T02` (`Lookup::Found`, not `is_ok()`); `M-T03` (`is_known_down()`, not `!reachable()`); `M-T07` (a timeout on the permit-leak waits, so a leak fails the test and does not hang the run).
- **New coverage:**
  - `P-T04`: the root cases of `FsPath::rebase`;
  - `CC-T02`: one header test on `Client::request(..).build()` in place of the three setter tests (groups header; the scope header goes away in theme 2);
  - `CC-T01`: the text output of grep (all three modes), glob, log (with `<redacted>`), versions and restore, as unit tests;
  - `M-T06`: the `direct_io` → `FOPEN_DIRECT_IO` case.
- **From the rust-skills test findings:**
  - setup writes check their response;
  - fixed sleeps become polling with a deadline;
  - concurrency tests run on a multi-thread runtime;
  - the metadata-freshness tests configure a short window, not sleep past 1 s.

### 1C. Restructure tests

- `ST-T04`: one unreadable-anchor link fixture for `links.rs` and `tree.rs`. Keep the tree walk and the lookup checks.
- `ST-T11`: `browse.rs:293` goes over HTTP with `spawn_jwt`. Its data is set up with a JWT admin token, as in `tree.rs`.
- `M-D01`: the six container tests in `mount/src/core/dir.rs` move to `tests/it/dirs.rs`. `the_hidden_status_folder_gets_no_inode` is dropped if `dirs.rs:57` covers it, or gets a test-seam accessor.
- `P-T02`: the five proto query tests become one table test that fills every field and pins every wire name.
- `ST-T09`: the config limits test iterates a literal list, not `positive_keys()`.
- `ST-T08`: the obstruction test checks the response body.

### 1D. Shared test helpers

- `ST-D04`: scope strings come from constants in `common`.
- `ST-D02`: the testkit's `anchor()` takes a snapshots option. The 8 copies of "enable snapshots" use it.
- `ST-D01`: `db_insert_file`, and a carrier option on `db_insert_link`. Paths are bound, not pasted into SQL with `format!`.
- `ST-D05`: one HTTP stub helper in `client.rs`.
- `ST-D03`: shared move, stat and status request builders on `Actor`, without the idempotency builders and the concealment `Route` arms.
- `M-D04`: one shared `p()` (use `mindmount_testkit::p`), one offline core builder, one item builder, one exclusive-create mode constant.
- `ST-D06`: rename `make_carrier` to `db_make_carrier`. Calls do not switch to the API.
- `M-T04`: a `server_lacks` helper that checks for a 404, used by the 13 "not on the server" asserts.
- From the rust-skills test findings: one "poll until blocked" helper and a typed JWT actor.

### Reviewed and kept as they are
- `ST-T02`: the non-admin "through a hidden link" refusals. They are cheap and are the only guard if admin rights become path-scoped.
- `ST-T07`: the slow-metadata timeout test. It is the matching half of `a_search_outlives_the_metadata_deadline`.

**Not in theme 1:** the CLI truncation notices. They are written to stderr outside the printer, so no test can see them. Theme 2 changes the code (`CC-D01`) and then adds the test.

## Theme 2: clean-code refactors

**Scope:** production code. Behaviour stays the same. Tests change only where a signature changes.

**How themes 2 and 3 divide the work:**
- **Theme 2:** duplication, dead code, oversized functions and modules, one-user abstractions, module layering.
- **Theme 3:** types and errors.

### proto
- `P-D01`: one shared completion type produces `complete` from `truncated_reason` for glob, tree and grep. The JSON stays the same. Read-batch does not change: its `complete` is its only flag.
- `P-D02`: an encoded `%2F` in a path returns `SlashInSegment`, not `BadEncoding`. The error code and status stay the same.

### server
- `SS-D01`: remove `Caller.root`. `bypasses_acl` gives the same answer from the scopes. The struct literals and `tests/it/access.rs:167` change.
- `SS-D03`: one sync `IngestLimits` constructor that takes `inline_max`, in place of 3 copies. The PUT path keeps its own settings fetch.
- `SS-D02`: remove `CurrentContent` and use `ingest::Stored`. The lazy read path (`ContentSource`/`load_payload`) does not change.
- `SS-D05`: one page-size helper in place of 7 copies. It keeps `.min(max).max(1)`, because `clamp` panics when a configured max is 0. The store's glob and grep keep their own call.
- `SS-D07`: `item_index` is copied into the response in one place. The resolver tests change with it.
- From the rust-skills findings tagged Theme 2:
  - split the 80–115-line write closures into named functions;
  - share the duplicated SQL fragments;
  - split `search.rs` by feature;
  - share the resolve-then-check steps in `files.rs`;
  - one OpenAPI header-parameter definition;
  - fix the module layering (`auth` depends on `api`; `tenancy` holds an endpoint body).

### cli and client
- `CC-D01`: a `notices()` method on `Text`; `Printer::print` writes notices to stderr. The truncation note uses the wire name, not `Debug`. Add the tests for the notices.
- `CC-D02`: delete `Text for CatFile` and `Text for Vec<CatFile>`; add `Printer::print_json` for `cat`.
- `CC-D03`: a `Connection::auth()` method, used by `Connection::client` and `mount`.
- `CC-D04`: the client checks the HTTP status once, after the retry loop, not inside the `send` closure. Inside the closure, a 5xx would become an error that is not retried. `get_if_changed` keeps its `304` path.
- `CC-D05`: `Auth::open` cannot get groups without a principal. Remove `with_scope`: it has no caller.

### mount
- `M-D02`: one `ContentKey::whole_of` helper in place of 4 inline copies. The ranged-chunk keys stay as constructor calls.
- `M-D03`: one helper for the path to log when an inode has no path. Shutdown then logs the mount root, not `/`.
- From the rust-skills findings tagged Theme 2:
  - one helper for the setup that every fuser callback repeats;
  - split `core/write.rs` by job, and split `rename` and `create`;
  - remove the handle-table duplication and the enum that mirrors `ReadSource`.

## Theme 3: Rust rules

**Scope:** all Part B findings tagged Theme 3, including the large cross-cutting ones, and the PR #3 items tagged Theme 3. The JSON stays the same (binding rule 1).

Theme 3 has seven tasks, in this order.

1. **`AppError` keeps its cause.**
   - `AppError` gets a `source`. Database and I/O errors go through a constructor that keeps the original error, not `to_string()`. The log prints the full chain.
   - The response body does not change.
   - `AppError`'s `Display` prints the wire name of the code, not its `Debug` form.
   - The two ways to detect "ran out of the search budget" become one.
2. **Newtype ids and the `Operation` bundle.**
   - **On the wire, in `mindmount-proto`:** `NodeId`, `CarrierId`, `OperationId`, `ChangeId`, `Version`, and an `ETag` type in place of `String` and free functions. Each has `serde(transparent)`, and `sqlx(transparent)` behind proto's existing `sqlx` feature. The JSON and the OpenAPI schema stay a UUID string or an integer.
   - **Server only:** `TenantId` and a `Sha256` digest type.
   - **Mount:** inode numbers and file handles get their own types.
   - **The `Operation` bundle (`SS-D06`):** the store functions take one `&Operation` (tenant, caller, request context) in place of `(tenant, caller, ctx)`. It carries a `TenantId`. It lives in `store/`, so the store does not depend on `api/`. Handlers build it from the `Mutation` extractor. `Caller.tenant` and `Tenant.id` stop carrying the tenant twice.
3. **Typed paths in row types.** `NodeRow` and the other rows hold `FsPath`, parsed once when the row loads. A bad stored path gives one error with context at load. The wire query structs take `FsPath` in place of `path: String`; the JSON stays the same.
4. **Enums in place of loose `Option`s and flags.**
   - **Mount:** `WriteState` (built with placeholders, patched through public fields); the append buffer's base version; the parallel `Option`s in rename and unlink; the four raw `pub Mutex` tables.
   - **Server:** readable carriers (`Option<&[Uuid]>` where `None` means "all"); `Destination::File`.
   - **Client:** the `Auth` builder methods that do nothing on some variants.
   - Positional `bool` arguments become enums where a matching enum exists.
5. **String-typed values become types:**
   - mount error-log operation names;
   - the three tenant setting keys;
   - audit `context` keys;
   - positional tuple rows (`FromRow` structs);
   - the issuer key source (one enum, checked at config load);
   - `jobs.*_secs` (`Duration`);
   - "must be at least 1" limits (validated types).
6. **Errors in the CLI, client and mount.**
   - CLI errors name what failed: `token.rs`, `migrate.rs`, `lifecycle.rs`, `keys.rs` `write_key`.
   - `Client::new` and `with_config` return an error, not a panic.
   - `ClientError::Decode` names what failed to decode.
   - `MountConfig::apply` returns a typed error (this includes the error PR #3 added).
   - `ingest` takes a typed stream error.
   - The `_` arms at `search.rs:728` and `batch/read.rs:113` become explicit.
   - Lossy `as` casts become `try_from` where the value can be out of range.
7. **Observability.**
   - Errors are logged in one place.
   - The request span records the tenant.
   - Background tasks keep their handles and stop at shutdown.
   - JWT rejections leave a debug-level reason.

**Decided when the theme 3 plan is written** (listed in the review file, not committed to here):
- the client endpoints' three calling styles;
- uniform name methods (`Display`/`FromStr`) on the wire enums.

Both change the client's public API without fixing a rule violation.

## Done

A theme is done when:
- all its items are applied, or recorded as dropped with a reason in the plan's ledger;
- the binding rules hold;
- its PR is merged.

The whole pass is done after theme 3. Then the review file's open counts are zero, except for items explicitly dropped.
