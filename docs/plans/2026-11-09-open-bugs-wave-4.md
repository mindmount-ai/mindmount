# Open bugs, wave 4 (server storage, audit, jobs) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the eleven wave 4 items of the open-bugs spec:
- long shown paths in `list` and read-batch (B-15, X-2);
- a time bound on the read-batch prefix walk (B-41);
- a node cap on folder delete and move (B-11);
- paging for `GET /v1/versions` (B-12);
- a streamed, less frequent orphan-object sweep (B-14);
- audit and log gaps (B-38, B-40, B-37);
- the upload clean-up gaps (B-43, B-44).

**This wave changes the API.** Every change is listed under "API changes" below; the PR says so. The project is not live, so behaviour changes are allowed. Every API change updates the OpenAPI document and the README in the same commit.

**Architecture:**
- One task per bug, ordered by the spec's fix groups:
  - "Long shown paths" (B-15 with X-2: one skip policy), then "Read-batch" (B-41, same function as X-2);
  - "Large subtree" (B-11), then "Audit" (B-38, B-40, B-37);
  - B-12 (the only task that touches the client and CLI);
  - "Background job cost" (B-14), then "Uploads and blobs" (B-43, B-44; B-44's test uses B-14's streamed listing).
- The last task runs every check, the mount e2e once, and updates the spec summary.
- All code is in `mindmount-server` and `mindmount-proto`, plus `mindmount-client` and `mindmount-cli` for B-12. No mount code changes (see "Decisions for the controller", B-11).
- No migration: B-37 is a log line (owner decision), and B-40 adds a field to an audit row's JSON context.

**Tech Stack:** Rust 2024, axum 0.8, sqlx 0.9 (Postgres), object_store 0.14 (`list` returns `BoxStream<'static, Result<ObjectMeta>>`), futures (`TryStreamExt::try_chunks`), tokio, utoipa, clap, testcontainers through `mindmount-testkit`.

**Spec:** `docs/specs/2026-11-08-mindmount-open-bugs.md`. Read these sections: "Owner decisions", "Waves", "Rules for every fix" and "Fix groups". Also read the evidence sections of B-11, B-12, B-14, B-15, X-2, B-37, B-38, B-40, B-41, B-43 and B-44.

**Stacked on wave 3.** Branch `fix/open-bugs-wave-4` starts from `fix/open-bugs-wave-3` (complete at `45ec4ed`), and the PR is stacked on it. Wave 3's plan is `docs/plans/2026-11-09-open-bugs-wave-3.md`. This wave relies on these wave 3 results:
- `ApiJson<T>` and `ApiQuery<T>` (`api/extract.rs`): handlers take them instead of `Json` and `Query`. `versions_handler` already uses `ApiQuery<VersionsQuery<String>>`.
- Request bodies are `deny_unknown_fields`, and query-string types stay lenient. This wave adds no request body; `VersionsQuery` is a query type and stays lenient.
- `openapi::error_responses::Unavailable` (503), and `AppError::unavailable(..)`, which sets `Retry-After`.
- Config keys use wave 3's style: a named default, `positive_limits`, and both config tests (see Global Constraints).
- `IngestLimits` has a `slot_wait` field, and the `limits(..)` helper in `tests/it/ingest.rs` sets it.

## API changes

| Bug | Change on the wire |
|---|---|
| B-15 | `GET /v1/list` of a folder reached through a link no longer fails with `400 invalid_path` when a child's shown path would be over 4096 bytes. That child is left out, as `tree`, `glob` and `grep` already do. The `cursor` is checked as a single name on its own, so a valid cursor under a long path no longer answers 400. |
| X-2 | A read-batch prefix read leaves out a file whose shown path would be over 4096 bytes. It used to return the file with an invalid path, which clients cannot parse. |
| B-41 | A read-batch prefix read stops when the search time budget (`limits.search_time_budget_ms`) runs out. It then answers `complete: false` with `next_cursor` set to the last item returned. If no item was returned, it answers `503 unavailable` with `Retry-After`. |
| B-11 | `POST /v1/delete-folder` and `POST /v1/move` answer `413 too_large` when the subtree holds more than `limits.max_subtree_nodes` nodes (default 100000). New config key. |
| B-12 | `GET /v1/versions` takes `limit` (default 100, at most 1000) and `cursor` (a change id: versions older than it). The response gains `next_cursor`. Before, every version came back in one response. Client: `Client::versions(path, limit)`. CLI: `versions <path> [-n N]`, default 50; a notice on stderr when more exist. |
| B-40 | `set_acl` on a path with no node writes a `policy` audit row with `created_for_acl: true` in its context, before its `acl` row. These rows are admin-only. |
| B-14, B-37, B-38, B-43, B-44 | Nothing on the wire. B-14 adds the config key `jobs.orphan_sweep_interval_secs` (default 21600). |

## Global Constraints

- **Owner decision B-37:** a settings change is logged (who, tenant, which keys). No audit row, no migration, no new `ChangeOp`.
- **Owner decision H-1:** deferred. Do not change the unreferenced-blob sweep or its grace logic. B-44 only deletes the object a failed request uploaded itself, and B-14 only changes how the orphan sweep lists objects and how often it runs. Its grace (`jobs.orphan_grace_secs`) and its check against `blobs` stay as they are.
- **Every fix starts with a test that fails before it and passes after it** (spec, "Rules for every fix").
  - A compile error ("function not defined", a missing config field) never counts as the red step. When a test needs a new name, first add the name with today's behaviour, see the test fail on an assertion, then change the behaviour.
  - B-38 is the one exception the plan allows, and only if its statement count cannot be observed (see Task 4).
- **An API change updates the OpenAPI document and the README in the same commit** (spec, "Rules for every fix"). Everything else keeps the wire, config keys and CLI output unchanged.
- **No status codes or error codes beyond the existing ones.** New failures use `too_large` (413) or `unavailable` (503 with `Retry-After`).
- **No migration.** No schema change is planned; `migrations/` is not touched.
- **Config keys:** every new key gets a named default and is added to the config tests in `crates/mindmount-server/src/config.rs`.
  - A `limits.*` key is validated positive (`positive_limits`) and added to `every_limits_env_key_sets_its_field`'s `KEYS` with its own assert, and to `limits_that_must_be_positive_are_validated`'s `POSITIVE`.
  - A `jobs.*` key is added to `todays_config_keys_still_load`'s `[jobs]` table, and a zero value is rejected like `interval_secs` (`a_zero_job_interval_is_rejected`).
- **Every task leaves the workspace green:**
  - `cargo fmt --all --check`;
  - `cargo clippy --locked --all-targets -- -D warnings` (workspace lints, including the cast lints, are on);
  - the task's own test filters while working;
  - before the commit, `cargo test --locked -p mindmount-server` (the server lib, `it`, `openapi`, `query_plans` and `bench` binaries; about 10 min here). Task 7 (B-12) changes the client and CLI, so it runs `cargo test --locked --workspace` (about 20 min).
- **Valid cargo commands only.** `cargo test` takes one test-name filter. To run two filters, run two commands. Example: `cargo test --locked -p mindmount-server --test it browse::` and, separately, `cargo test --locked -p mindmount-server --test it batch::`.
- **One heavy command at a time.** The host is Linux aarch64 with 2 cores and 3 GB RAM.
  - Never overlap `cargo test`, `cargo clippy`, `docker/dev/linux-check.sh`, a Docker build or the mount e2e.
  - Run long commands in the background (`run_in_background`) and wait for the completion notice (or `kill -0 <pid>`).
  - Never `until ! pgrep -f ...`.
- **The host is Linux.** `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings` lints the Linux-only mount code natively. Task 7 (CLI) runs it; Task 11 runs it once more.
- **Known flake:** a test can fail with "test environment did not start" (testkit container start under load). Rerun that test alone; if it passes, note it in the report and go on.
- **Never mount on the host.** Mount code runs only in `linux-check.sh`, `docker/mount-e2e/run.sh` and the playground.
- **Docker hygiene:** throwaway compose projects (`-p <name>`), each ended with `down -v`. Never a global `docker system prune` or `volume prune`.
- **No new dependencies.** `Cargo.lock` does not change.
- **Spec tables:** each fix task marks its bug in the same commit, in the table row of `docs/specs/2026-11-08-mindmount-open-bugs.md`:
  - the "Bug" cell starts with `**Fixed** (wave 4). `;
  - the evidence section gets a `**Status:**` line right under its heading:

  ```markdown
  **Status:** fixed in wave 4 (this commit): <one sentence>; <test names>.
  ```

  Task 11 replaces each `(this commit)` with the short hash.
- **House style:**
  - match the surrounding code;
  - comments only for a non-obvious why;
  - named constants;
  - doc comments state the rule and its reason (see `crates/mindmount-mount/src/core/write/`).
- **Commits:**
  - message `<type>(<scope>): <what changed>` in plain words, ending with the `Co-Authored-By` line your harness provides;
  - stage files by explicit path, never `git add -A` (the tree has untracked `.agents/`, `TASK.md`, `skills-lock.json` that are not ours);
  - commit on branch `fix/open-bugs-wave-4`, which starts from the head of `fix/open-bugs-wave-3` once all of wave 3 is committed. The PR is stacked on wave 3. If wave 3 is squash-merged first, the controller rebases with `git rebase --onto <new base> fix/open-bugs-wave-3 fix/open-bugs-wave-4`;
  - never push, merge or open a PR; the controller does that.
- **Line numbers** below are those of `fix/open-bugs-wave-3` at `45ec4ed`. A later task that edits a file an earlier task changed finds the code by its text.

## Review Focus

These are inputs the spec implies but no single fix covers. Each one's test is in the task that owns it.

1. **A versions page whose rows are all hidden.**
   - Rows are filtered after the query (`recorded_path_allowed`), so a page can come back empty and still have more after it.
   - The cursor must follow the rows scanned, not the rows shown, as `list_changes` does.
   - With `node_id` and a cursor, an empty page must not answer `404`.
   - On the first page by `node_id`, hidden newest snapshots must not hide older visible ones behind a `404`.
   - Task 7 tests this with a token whose `paths` hide the older snapshots.
2. **A subtree of exactly the cap.**
   - `max_subtree_nodes` nodes must still be deleted or moved; one more is refused.
   - A refused delete or move changes nothing.
   - A single-file move is unaffected, since its subtree is one row.
   - Task 3 tests both sides of the boundary.
3. **A list page whose children are all skipped** for a long shown path must still return its `next_cursor`. Paging follows the raw children, not the shown ones, so the folder can still be listed to the end. Task 1's test lists with `limit=1` across a skipped child.
4. **An object listing that fails partway** (S3 error on a later page).
   - The orphan sweep checks and deletes what it already received.
   - It then returns the error.
   - The next pass starts again from the beginning; nothing is skipped for good.
   - Task 8 tests this with a store whose listing yields one key, then an error.
5. **A retried large `PUT` whose first attempt committed** (same `Idempotency-Key`).
   - The retry gets the replay.
   - Its own upload is deleted.
   - The committed object stays.
   - Task 10 tests this, because it is the case the spec names.

## Task order

| Task | Item | Area | Red test |
|---|---|---|---|
| 1 | B-15, X-2 | `store/listing.rs`, `store/batch/read.rs`: skip children whose shown path is too long; check the list cursor as a name | `it::browse::a_folder_through_a_long_link_lists_without_its_too_long_children`, `it::browse::a_cursor_under_a_long_path_is_accepted`, `it::batch::a_prefix_read_through_a_long_link_leaves_out_too_long_paths` |
| 2 | B-41 | `store/batch/read.rs`: time budget on the prefix walk | `it::batch::a_prefix_read_out_of_time_answers_unavailable` |
| 3 | B-11 | `store/subtree.rs`, `folders.rs`, `moves.rs`, `config.rs`: `max_subtree_nodes`, OpenAPI 413 | `it::folders::a_subtree_over_the_cap_is_too_large_to_delete_or_move` |
| 4 | B-38 | `store/files.rs`: one `record_changes` for a file delete and its links | `it::files_delete::a_file_delete_audits_its_links_in_one_statement` |
| 5 | B-40 | `store/acl.rs`, `store/anchors.rs`: `AnchorChange::CreatedForAcl` | `it::acl::an_anchor_created_by_set_acl_is_audited` |
| 6 | B-37 | `api/admin.rs`, `store/settings.rs`: log a settings change | `it::settings::a_settings_change_is_logged` |
| 7 | B-12 | proto, `store/history.rs`, `api/history.rs`, client, CLI, OpenAPI, `query_plans` | `it::history::versions_are_paged`, `it::history::a_versions_page_of_hidden_snapshots_still_moves_on` (plus the guard `a_first_versions_page_skips_past_hidden_newest_snapshots`), `files::versions_with_more_print_a_notice` (CLI `it`) |
| 8 | B-14 | `blobs/*.rs`, `jobs.rs`, `config.rs`: streamed listing, checked per chunk; own interval | `it::jobs::an_orphan_listing_that_fails_midway_still_sweeps_what_arrived`, `jobs::tests::the_orphan_sweep_runs_once_per_interval` |
| 9 | B-43 | `ingest.rs`: log a failed abort; doc comment | `it::ingest::a_failed_abort_is_logged` |
| 10 | B-44 | `api/files.rs`: delete the upload of a write that did not commit | `it::files_write::the_upload_of_a_refused_write_is_deleted`, `it::files_write::a_replayed_large_put_deletes_its_own_upload` |
| 11 | all | full checks, mount e2e, spec summary | none |

## Decisions for the controller

- **One skip policy for long shown paths (B-15, X-2).** A child or item whose shown (virtual) path would be over `MAX_PATH_BYTES` is left out, as `tree` (`store/tree.rs:77`), `glob` and `grep` already do.
  - In `list_page`: `let Ok(shown) = path.join(&child.name) else { continue };`.
  - In `read_prefix`: `let Ok(shown) = row.node.path.try_rebase(&resolved.physical, prefix) else { continue };`.
  - Paging is unaffected: `list` pages over `children` (raw rows), and the prefix walk advances `after` by the physical path.
  - The cursor rebase in `walk_start` is only an SQL bound and stays (spec X-2).
  - The `list` cursor is checked as a name on its own: `FsPath::root().join(cursor)`. This applies the same segment rules (empty, `/`, `.`/`..`, NUL, 255 bytes) without the parent's length.
- **B-41 uses the search time budget, not a row cap.**
  - A cursor at the last scanned row would leak the name of a hidden link (spec B-41).
  - The walk runs every statement under `limit_statement_time(&mut tx, deadline)`, with `deadline = search_deadline(&limits.search)` taken once per request.
  - When the budget is spent before a page, or a statement times out, the walk stops. The current page's lines are dropped, so the cursor is always the last item already emitted and nothing is skipped.
  - `ResponseBudget` gets an `out_of_time: bool`. When it is set and no item was emitted, `read_batch` answers `503 unavailable`: "the read ran out of the search time budget; narrow the prefix and retry". This is the `list_changes` rule (`change_log_out_of_time`). It applies to every prefix read, paging or not, because an empty incomplete answer to an old reader would look like an empty folder.
  - The read transaction ends with `rollback`, since it may be aborted by a timeout. It is read-only, so this loses nothing.
  - Batching the per-row visibility check is not done (YAGNI). The time bound alone closes the bug.
- **B-11: a cap, not chunking.**
  - Chunking saves memory but not lock time (spec B-11).
  - The key is `limits.max_subtree_nodes`, default 100000 (`MAX_SUBTREE_NODES`, named like `config.rs`'s other defaults), in `ListingLimits`. That struct's doc becomes "Folder listings, `tree`, and whole-subtree operations".
  - `subtree(conn, tenant, root, max_nodes: usize)` reads `LIMIT max_nodes + 1` and answers `too_large`: "the folder holds more than {max_nodes} entries; delete or move it in smaller parts". Both delete and move pass the cap. The refusal comes after the route and target checks (`check_folder_target`; `check_source`/`check_destination`), as today, and before any write and before the subtree's write check (`check_subtree_writable`).
  - Side effect: a caller who can see the folder but cannot write all of it now learns that the subtree holds more than `max_subtree_nodes` nodes (hidden ones included), where it used to get 403. Accepted; see "Flagged as dangerous".
  - **Mount errno: unchanged.** The mount maps `TooLarge` to `EFBIG` for every operation, so a `rename` of a folder over the cap fails with `EFBIG` ("File too large"). `EXDEV` would make `mv` copy the whole tree through the mount, file by file: a bigger behaviour change, which belongs to the mount wave with its own e2e test. `rm -r` through the mount deletes file by file and never calls `delete-folder` on a full folder.
  - Accepted, and named in the README "Mount" section in one line.
- **B-38: try to observe the statement count first.**
  - sqlx logs every statement at DEBUG (target `sqlx::query`), and the test's log capture (`common::logs::capture()`) records DEBUG events on the test's thread, where the in-process server runs.
  - The test counts the captured statements that insert into `changes` during one file delete with three incoming links. That is 4 before the fix and 1 after.
  - If the capture does not see sqlx's statement events, fall back to a characterization test, as wave 1 did for B-13. It checks that the `delete` row and one `unlink` row per link (path, carrier) are stored. Say so in the report.
- **B-40 audit row shape.**
  - `make_carrier_locked` returns `CarrierMade { carrier_id: CarrierId, anchor_created: bool }`. Its only caller is `set_acl`.
  - When an anchor was created, `set_acl` calls `audit_policy` with `AnchorChange::CreatedForAcl` before the `acl` row. The `AnchorRecord` is `{ anchor_id, physical, carrier_id: resolved.carrier_id (the carrier the anchor was created under), old_carrier_id: None }`.
  - The `acl` row that follows records the switch to the anchor itself, as today.
  - `AnchorAuditFields` gains `created_for_acl` (skipped when false, like `created_for_link`).
  - The server design spec's "History" section gets one sentence on `policy` row contexts.
- **B-37: one `info!` line.**
  - The line is `tracing::info!(%tenant, actor = %caller.principal, settings = ?settings, "tenant settings changed")`, written after the update commits.
  - `TenantSettings` holds three optional numbers, so the debug form names the keys and their values. It carries no content or metadata, which the logging rule forbids.
  - It goes in `store::settings::put`, which takes the actor: `put(state, tenant, actor: &str, settings)`.
- **B-12 paging.**
  - The query type `VersionsQuery<P>` gains `cursor: Option<ChangeId>` and `limit: Option<usize>`, and stays lenient.
  - `VersionsResponse` gains `#[serde(default)] next_cursor: Option<ChangeId>` (schema `Option<i64>`). `default`, so that a newer client still reads an older server's answer.
  - The handler uses `bounded(query.limit, DEFAULT_VERSIONS_LIMIT /* 100 */, MAX_VERSIONS_LIMIT /* 1000 */)`.
  - `VERSIONS_SQL` adds `AND ($4::bigint IS NULL OR s.change_id < $4)` and `LIMIT $5`, with `$5 = limit + 1`.
  - `next_cursor` is the last *raw* row's change id when more rows exist (spec B-12 detail).
  - Today's concealment is kept. On the first page by `node_id` (no cursor), when a fetched page has no visible row and more rows exist, `list_versions` keeps fetching keyset pages (same SQL, `$4` = the last raw row's change id) until a page has a visible row or the rows run out. It answers `404` only when the scan ends with no visible row, so a path-fenced token never sees an empty page that hints at hidden history. Later pages (with a cursor) answer what they find, possibly an empty page with a `next_cursor`.
  - Client: `versions(&self, path: &FsPath, limit: Option<usize>)`, like `changes`; no cursor in the client (YAGNI; the CLI does not page).
  - CLI: `versions <path> -n <N>` (default 50, like `log`), with the notice "more versions exist; raise -n" when `next_cursor` is set, like `log`'s notice.
- **B-14 streamed listing.**
  - `BlobStore::list_older_than` becomes a plain (non-async) method: `fn list_older_than(&self, prefix: &str, older_than: SystemTime) -> BlobKeyStream`, where `pub type BlobKeyStream = BoxStream<'static, Result<BlobKey, BlobError>>;`. `S3BlobStore` maps `self.store.list(..)` lazily: no `try_collect`.
  - The sweep reads it with `try_chunks(ORPHAN_CHECK_CHUNK)` and checks each chunk against `blobs` as it arrives.
  - On `Err(TryChunksError(keys, error))` it checks and deletes `keys`, then returns the error. So a listing failure never discards what was already listed.
  - Test fakes forward the stream.
- **B-14 interval.**
  - New key `jobs.orphan_sweep_interval_secs`, default 21600 (6 h, `ORPHAN_SWEEP_INTERVAL`); zero is rejected like `interval_secs`.
  - The periodic loop in `jobs::spawn` keeps an `OrphanSweepSchedule { interval, last: Option<Instant> }`. Its `due(&mut self, now: Instant) -> bool` is true, and records `now`, when the sweep has not run in this process or `interval` has passed (`now.saturating_duration_since(last) >= interval`).
  - The schedule is per process, and `due` is called on every tick, before the leader lock is tried. So a non-leader, or a leader whose pass fails, also records the tick as swept. Both effects are harmless and cost storage only: a new leader can sweep early once, or up to one interval late.
  - `run_once(state)` keeps sweeping orphans (the tests call it). The loop calls a new `run_pass(state, PassPlan { sweep_orphans })`, and `run_once` is `run_pass(state, PassPlan { sweep_orphans: true })`.
- **B-14's `PRUNE_SNAPSHOTS_SQL` stays as it is, noted.** The spec allows "fix it in the same PR or leave it noted". It is the smaller version of the cost problem, and the README already names it ("Production setup", item 4). Changing it would touch the query-plan guard (`check_tenant_wide("prune snapshots", ..)`) and retention semantics. That is left for a follow-up, and B-14's Status line says so.
- **B-43 cannot abort after a failed `finish`.** `finish(self: Box<Self>)` consumes the writer (spec B-43). The fix is limited to two things:
  - a `tracing::warn!` when `abort()` fails;
  - the doc comment rewritten to name the bucket's abort-incomplete-multipart lifecycle rule as the backstop for a failed `finish` and for a cancelled request.
- **B-44 only on a refusal.**
  - In `ingest_and_commit`, when `commit_write` returns `Err(error)` and `!error.is_system_failure()`, spawn `delete_orphaned_upload` for `Stored::Blob(key)`, then return the error.
  - A 4xx means the transaction did not commit. The key is per request (`BlobKey::for_new_blob`), so nothing else references it.
  - It never runs on a 5xx: a commit whose result was lost may have succeeded.
  - The "recall before ingest" extra (spec, optional M) is not done (YAGNI).
  - The idempotent replay is covered: `remember` refuses a reused key with `version_conflict` (412, not a system failure), so the retry's upload is deleted before `or_replay` answers with the recorded result.
- **Per-task test scope:**
  - Tasks 1–6 and 8–10 change only server code, so each runs the server crate's tests.
  - Task 7 (proto, client, CLI) runs the whole workspace and the mount-feature clippy.
  - Task 11 runs everything.

## Flagged as dangerous

Nothing in wave 4 is skipped. No task deletes stored data on its own:
- B-14 changes only how the existing orphan check is fed, and when it runs. The check against `blobs` and the grace are unchanged.
- B-44 deletes only the object the failing request uploaded under its own fresh key, and never after a 5xx.

The risks, all accepted because the project is not live:
- **B-11:**
  - A folder over 100000 nodes can no longer be deleted or moved in one call. The client must work in parts, and the key is configurable.
  - Through the mount, such a `rename` fails with `EFBIG`.
  - The 413 can tell a caller that sees the folder, but not all of it, that the subtree holds more than the cap, hidden nodes included (before: 403). It reveals a count, and only above 100000.
- **B-41:** a prefix read over a tree full of hidden links can now answer `503`, where it used to run without a bound. It is retryable, and only admins create links.
- **B-12:** `versions` returns at most 100 by default. A client that read "all versions" from one response now sees `next_cursor`. Our client and CLI handle it, and the CLI prints a notice.
- **B-14:** an orphan object now waits up to `orphan_grace` plus 6 h to be swept, instead of `orphan_grace` plus 5 min. That costs storage only.
- **B-44:** a deletion spawned for a refused write races nothing: the key is fresh and never referenced, since the transaction rolled back.

---

### Task 1: B-15 and X-2, long shown paths are left out, and the list cursor is checked as a name

**Files:**
- Modify: `crates/mindmount-server/src/store/listing.rs` (`list_page`: the cursor check at `:289-292`, the `shown` at `:338`)
- Modify: `crates/mindmount-server/src/store/batch/read.rs` (`read_prefix`: `shown` at `:493`)
- Test: `crates/mindmount-server/tests/it/browse.rs`, `crates/mindmount-server/tests/it/batch.rs`
- Modify: `README.md` (one line where `list` paging is described, or the API section), the open-bugs spec (B-15 row and section, X-2 row and section)

**Interfaces:**
- Produces: a shared test helper is not needed. Each test builds its own long link with `app.db_insert_link(path, target, traverse)` (`tests/common/mod.rs:248`).

- [ ] **Step 1: Write the failing tests.** The long path is built once per test as follows:
  - `let long = format!("/{}", vec!["s".repeat(250); 16].join("/"));` gives 4016 bytes.
  - Create the target first: `app.db_insert_anchor("/x").await;`. `db_insert_link` inserts with `… FROM nodes t WHERE t.path = <target>` and inserts nothing when the target has no node, and a folder written only through `seed_text` is implicit. Without the anchor the link is missing, and the request answers 404 before and after the fix.
  - The link is at `format!("{long}/l")` (4018 bytes) and points to `/x`, with `traverse: true`: `app.db_insert_link(&format!("{long}/l"), "/x", true).await;`.
  - The files are `/x/a.md`, `/x/{n}` with `n = "n".repeat(200)`, and `/x/z.md`. Shown through the link, `a.md` and `z.md` take 4023 bytes and fit; `n…` takes 4219 bytes and does not.

  In `tests/it/browse.rs`:

```rust
/// A child whose shown path would pass the length limit is left out, as `tree` does; the
/// rest of the folder lists, and paging still reaches the end.
#[tokio::test]
async fn a_folder_through_a_long_link_lists_without_its_too_long_children() {
    // build `long`, the anchor /x, the link and the three files as described in Step 1
    // GET /v1/list?path={long}/l&limit=1        → 200, one entry `{long}/l/a.md`, next_cursor = "a.md"
    // GET the next page with that cursor        → 200, no entries (the long child is skipped), next_cursor = n
    // GET the next page with cursor n           → 200, one entry `{long}/l/z.md`, no next_cursor
    // GET /v1/list?path={long}/l                → 200, entries `{long}/l/a.md` and `{long}/l/z.md`
}

/// The cursor is a name; its validity does not depend on how long the listed path is.
#[tokio::test]
async fn a_cursor_under_a_long_path_is_accepted() {
    // same setup; GET /v1/list?path={long}/l&cursor={n} → 200 (was 400 "cursor must be a single name")
    // and GET /v1/list?path=/&cursor=a/b → still 400 invalid_request
}
```

  In `tests/it/batch.rs` (use the existing `prefix_request` and `read_batch` helpers):

```rust
/// A prefix read never returns a path a client cannot parse.
#[tokio::test]
async fn a_prefix_read_through_a_long_link_leaves_out_too_long_paths() {
    // same setup; read-batch with prefix `{long}/l` as root
    // → items: exactly `{long}/l/a.md` and `{long}/l/z.md`; summary complete
}
```

  Fill in the bodies with the module's own request helpers. The assertions are the comments above.

- [ ] **Step 2: Run them.**
  - `cargo test --locked -p mindmount-server --test it browse::a_folder_through_a_long_link` fails with status 400 `invalid_path`.
  - `... browse::a_cursor_under_a_long_path` fails with status 400.
  - `... --test it batch::a_prefix_read_through_a_long_link` fails: an item with the 4219-byte path, or `read_batch_lines` failing to parse it.
- [ ] **Step 3: Implement.** Apply the skip policy described in "Decisions for the controller". For the cursor check, use `FsPath::root().join(cursor).map_err(|_| AppError::invalid_request("cursor must be a single name"))?`.
- [ ] **Step 4: Run the three tests.** Expected: PASS.
- [ ] **Step 5: Docs.**
  - README, where the list and read-batch API is described: one sentence. An entry whose path through a link would be over 4096 bytes is left out of `list` and read-batch, as in `tree`, `glob` and `grep`.
  - Spec: rows B-15 and X-2 start with `**Fixed** (wave 4). `.
  - B-15 Status: `**Status:** fixed in wave 4 (this commit): a child whose shown path is too long is skipped and the cursor is checked as a name; `it::browse::a_folder_through_a_long_link_lists_without_its_too_long_children`, `it::browse::a_cursor_under_a_long_path_is_accepted`.`
  - X-2 Status: `**Status:** fixed in wave 4 (this commit): `try_rebase` and skip; `it::batch::a_prefix_read_through_a_long_link_leaves_out_too_long_paths`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background and wait for the notice.
- [ ] **Step 7: Commit.**
  - Stage the two source files, the two test files, `README.md` and the spec.
  - Message: `fix(server): leave out entries whose path through a link is too long`.

---

### Task 2: B-41, the read-batch prefix walk has a time bound

**Files:**
- Modify: `crates/mindmount-server/src/store/batch/read.rs` (`ResponseBudget`, `read_batch`, `read_prefix`)
- Modify: `crates/mindmount-server/src/api/batch.rs` (the read-batch handler's `responses(..)`: add `Unavailable`)
- Test: `crates/mindmount-server/tests/it/batch.rs`
- Modify: `README.md` (read-batch paging sentence), the open-bugs spec (B-41 row and section)

**Interfaces:**
- Consumes: `store::budget::{search_deadline, limit_statement_time, within_budget, ran_out_of_time, BudgetOutcome}`, and wave 3's `openapi::error_responses::Unavailable`.
- Produces: `ResponseBudget::run_out_of_time(&mut self)` (sets `complete = false` and `out_of_time = true`).

- [ ] **Step 1: Write the failing test** in `tests/it/batch.rs`:

```rust
/// With no time left, a prefix read that has returned nothing yet says so instead of
/// walking without a bound.
#[tokio::test]
async fn a_prefix_read_out_of_time_answers_unavailable() {
    let app = TestApp::spawn_with(|config| {
        config.limits.search.search_time_budget = std::time::Duration::ZERO;
    })
    .await;
    app.root().seed_text("/p/a.md", "a").await;
    // read-batch with prefix "/p" → 503; assert the `retry-after` header on the response first
    // (as `tests/it/history.rs:522` does), then common::assert_refused(response, 503, ErrorCode::Unavailable)
}
```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it batch::a_prefix_read_out_of_time`. Expected: FAIL with status 200.
- [ ] **Step 3: Implement** the B-41 rule from "Decisions for the controller":
  - the deadline is taken once;
  - `limit_statement_time` runs before each page, and an `Exceeded` result calls `run_out_of_time` and breaks;
  - a statement timeout in the page query (`within_budget` gives `None`) or later in the page (`ran_out_of_time(&error)`) also calls `run_out_of_time` and breaks;
  - the walk ends with `tx.rollback()`;
  - in `read_batch`, no item with `out_of_time` set returns `AppError::unavailable(..)`.

  Add `Unavailable` to the read-batch operation's documented responses.
- [ ] **Step 4: Run it**, then all of `batch::`. Expected: PASS. The existing paging tests stay green, because the default budget is 10 s.
- [ ] **Step 5: Docs.**
  - README: where read-batch paging (`next_cursor`) is described, add: a prefix read stops at the search time budget (`limits.search_time_budget_ms`) with `complete: false`, or answers `503` if it found nothing to return yet.
  - Spec: the row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): the prefix walk runs under the search time budget and stops with `complete: false`, or `503` when nothing was emitted; the test covers a budget spent before the first page (a timeout in mid-walk is not timed in a test); `it::batch::a_prefix_read_out_of_time_answers_unavailable`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 7: Commit.**
  - Stage `store/batch/read.rs`, `api/batch.rs`, `tests/it/batch.rs`, `README.md` and the spec.
  - Message: `fix(server): bound the read-batch prefix walk by the search time budget`.

---

### Task 3: B-11, folder delete and move refuse a subtree over the cap

**Files:**
- Modify: `crates/mindmount-server/src/config.rs` (`ListingLimits`: `max_subtree_nodes`, default, `positive_limits`, both config tests)
- Modify: `crates/mindmount-server/src/store/subtree.rs` (`subtree` takes `max_nodes`)
- Modify: `crates/mindmount-server/src/store/folders.rs` (`delete_folder`), `crates/mindmount-server/src/store/moves.rs` (the `subtree(..)` call at `:383` and the path that brings the limit to it)
- Modify: `crates/mindmount-server/src/api/tree_ops.rs` (`responses(..)` of `/v1/move` and `/v1/delete-folder`: add `PayloadTooLarge`)
- Test: `crates/mindmount-server/tests/it/folders.rs`
- Modify: `README.md`, `docs/specs/2026-10-23-mindmount-server-design.md` (`/v1/move` and `/v1/delete-folder` rows, `:412-413`; the limits table before "Background jobs"), `docs/specs/2026-10-24-mindmount-mount-design.md` (the `EFBIG` lines, `:297` and the errno table `:477`), the open-bugs spec (B-11 row and section)

**Interfaces:**
- Produces: `ListingLimits { max_subtree_nodes: usize /* key max_subtree_nodes, default 100_000 */, .. }`; `subtree(conn: &mut PgConnection, tenant: TenantId, root: &FsPath, max_nodes: usize) -> AppResult<Vec<SubtreeRow>>`.

- [ ] **Step 1: Add the config field with no effect.** Add `ListingLimits::max_subtree_nodes` with `MAX_SUBTREE_NODES: usize = 100_000`. Put it in `positive_limits` (the array grows by one) and in both config tests. Nothing reads it yet.
- [ ] **Step 2: Write the failing test** in `tests/it/folders.rs`:

```rust
/// A subtree of exactly the cap is deleted and moved; one node more is refused whole,
/// before anything changes.
#[tokio::test]
async fn a_subtree_over_the_cap_is_too_large_to_delete_or_move() {
    let app = TestApp::spawn_with(|config| config.limits.listing.max_subtree_nodes = 3).await;
    for path in ["/small/a", "/small/b", "/small/c", "/big/a", "/big/b", "/big/c", "/big/d"] {
        app.root().seed_text(path, "x").await;
    }
    // POST /v1/delete-folder {"path": "/big"} → 413 too_large; GET /v1/files/big/a still 200
    // POST /v1/move {"from": "/big", "to": "/moved"} → 413 too_large; /big/a still there, /moved absent
    // POST /v1/move {"from": "/small", "to": "/moved"} → 200; then delete-folder /moved → 200
}
```

  Use the module's request helpers. Check that `seed_text` writes no folder nodes, so that `/small` holds exactly 3 rows. If it writes them, adjust the cap so that `/small` sits exactly at it.
- [ ] **Step 3: Run it.** `cargo test --locked -p mindmount-server --test it folders::a_subtree_over_the_cap`. Expected: FAIL (the delete of `/big` answers 200).
- [ ] **Step 4: Implement.**
  - `subtree` binds `LIMIT $5` with `sql_count(max_nodes + 1)` (`store::sql_count`, as `read.rs` uses it), and answers `AppError::too_large(format!("the folder holds more than {max_nodes} entries; delete or move it in smaller parts"))` when it gets more than `max_nodes` rows.
  - `delete_folder` passes `state.config.limits.listing.max_subtree_nodes`.
  - In `moves.rs`, pass the limit to the function that calls `subtree`, the same way `max_hops` reaches it.
  - Add `PayloadTooLarge` to both operations' responses.
- [ ] **Step 5: Run it**, then `folders::` and `moves::`. Expected: PASS.
- [ ] **Step 6: Docs.**
  - README:
    - in the configuration table's `MINDMOUNT_LIMITS__*` row or the limits text, name `max_subtree_nodes` (100000);
    - in the "Mount" section, one line: renaming a folder with more nodes than that fails with `EFBIG`.
  - Server design spec rows `:412-413`: append "Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes." Its limits table gets a row: `| Nodes in a folder delete or move | 100,000 |`.
  - Mount design spec, next to "Writes beyond the server's max file size (5 GiB) return `EFBIG`" (`:297`): "A `rename` of a folder with more than the server's `limits.max_subtree_nodes` nodes (100,000) also returns `EFBIG`."
  - Spec: the row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): `subtree` reads at most `max_subtree_nodes + 1` rows and delete and move answer `too_large` past the cap (default 100000; the mount keeps `EFBIG`); `it::folders::a_subtree_over_the_cap_is_too_large_to_delete_or_move`.`
- [ ] **Step 7: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background. The OpenAPI tests check the new 413s resolve.
- [ ] **Step 8: Commit.**
  - Stage `config.rs`, `subtree.rs`, `folders.rs`, `moves.rs`, `api/tree_ops.rs`, `tests/it/folders.rs`, `README.md`, the server design spec, the mount design spec and the open-bugs spec.
  - Message: `fix(server): refuse to delete or move a subtree over max_subtree_nodes`.

---

### Task 4: B-38, a file delete audits its links in one statement

**Files:**
- Modify: `crates/mindmount-server/src/store/files.rs` (`delete_file_locked`, `:120-159`)
- Test: `crates/mindmount-server/tests/it/files_delete.rs`
- Modify: the open-bugs spec (B-38 row and section)

- [ ] **Step 1: Write the test** in `tests/it/files_delete.rs`:

```rust
/// A file with three links: one `delete` row and one `unlink` row per link, written in
/// one statement inside the locked delete.
#[tokio::test]
async fn a_file_delete_audits_its_links_in_one_statement() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/real.md", "x").await;
    for alias in ["/l1", "/l2", "/l3"] {
        app.db_insert_link(alias, "/real.md", false).await;
    }
    let (_guard, logs) = common::logs::capture();
    assert_eq!(app.root().delete_file("/real.md").await.status(), 204);
    let inserts = logs.text().lines()
        .filter(|line| line.contains("sqlx::query") && line.contains("INSERT INTO changes"))
        .count();
    assert_eq!(inserts, 1, "{}", logs.text());
    // and the rows: one 'delete' at /real.md, 'unlink' at /l1, /l2, /l3 (count(*) per op and path)
}
```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it files_delete::a_file_delete_audits`. Expected: FAIL with `inserts` = 4.
  - If it gives 0 (sqlx's statement events do not reach the capture), the count cannot be observed. Drop the count assertion and keep the row assertions. This is the characterization fallback named in "Decisions for the controller"; state it in the report and the Status line.
- [ ] **Step 3: Implement.** Build one `Vec<ChangeRecord>`: the `delete` record first, then one `unlink` per link. Call `record_changes` once, as `record_folder_delete` does (`folders.rs:96-118`). Drop the `record_change` import if it is no longer used.
- [ ] **Step 4: Run it**, then `files_delete::`, `links::` and `audit::`. Expected: PASS.
- [ ] **Step 5: Spec.**
  - The row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): the `delete` row and every `unlink` row go in one `record_changes` statement; `it::files_delete::a_file_delete_audits_its_links_in_one_statement`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 7: Commit.**
  - Stage `store/files.rs`, `tests/it/files_delete.rs` and the spec.
  - Message: `fix(server): audit a file delete and its links in one statement`.

---

### Task 5: B-40, an anchor created by `set_acl` gets its `policy` creation row

**Files:**
- Modify: `crates/mindmount-server/src/store/acl.rs` (`make_carrier_locked` `:73-106`, `set_acl` `:276-320`)
- Modify: `crates/mindmount-server/src/store/anchors.rs` (`AnchorChange`, `AnchorAuditFields`)
- Test: `crates/mindmount-server/tests/it/acl.rs`
- Modify: `docs/specs/2026-10-23-mindmount-server-design.md` (History section, near `:682`), the open-bugs spec (B-40 row and section)

**Interfaces:**
- Produces: `pub struct CarrierMade { pub carrier_id: CarrierId, pub anchor_created: bool }`, returned by `make_carrier_locked`; `AnchorChange::CreatedForAcl`.

- [ ] **Step 1: Write the failing test** in `tests/it/acl.rs`:

```rust
/// `set_acl` on a path with no node creates an anchor; the audit trail records its
/// creation as well as its later removal.
#[tokio::test]
async fn an_anchor_created_by_set_acl_is_audited() {
    let app = TestApp::spawn().await;
    // PUT /v1/acl {"path": "/team", "entries": [..one valid entry..]} → 200
    // SELECT count(*) FROM changes WHERE op = 'policy' AND path = '/team'
    //   AND context->>'created_for_acl' = 'true'  → 1
    // and that row's id is lower than the 'acl' row's id for /team
    // DELETE /v1/acl?path=/team → 204; a 'policy' row with deleted = true follows (as today)
}
```

  Use the entry shape the other tests in `acl.rs` use.
- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it acl::an_anchor_created_by_set_acl`. Expected: FAIL with count 0.
- [ ] **Step 3: Implement.** Follow "Decisions for the controller", B-40:
  - `make_carrier_locked` returns `CarrierMade`;
  - `AnchorChange::CreatedForAcl` maps to `created_for_acl: true` (a new `#[serde(skip_serializing_if = "std::ops::Not::not")]` field);
  - in `set_acl`, when `anchor_created`, call `audit_policy` before `record_change(.. ChangeRecord::acl ..)`.
- [ ] **Step 4: Run it**, then `acl::`, `anchors::` and `audit::`. Expected: PASS.
- [ ] **Step 5: Docs.**
  - Server design spec, after the line on `acl` and `policy` rows (`:682`), add: "A `policy` row's context says what happened to the anchor: `snapshots` for a set, `created_for_link` or `created_for_acl` for an anchor created by a link or an ACL, `deleted` for a removal."
  - Spec: the row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): `set_acl` audits a `policy` row with `created_for_acl` when it creates the anchor; `it::acl::an_anchor_created_by_set_acl_is_audited`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 7: Commit.**
  - Stage `store/acl.rs`, `store/anchors.rs`, `tests/it/acl.rs` and both specs.
  - Message: `fix(server): audit the anchor that set_acl creates`.

---

### Task 6: B-37, a settings change is logged

**Files:**
- Modify: `crates/mindmount-server/src/store/settings.rs` (`put` takes `actor: &str`; the `info!` line)
- Modify: `crates/mindmount-server/src/api/admin.rs` (`put_settings` passes `&caller.principal`)
- Test: `crates/mindmount-server/tests/it/settings.rs`
- Modify: the open-bugs spec (B-37 row and section)

- [ ] **Step 1: Write the failing test** in `tests/it/settings.rs`:

```rust
/// Who changed which tenant setting is in the log (owner decision B-37: a log line, no
/// audit row).
#[tokio::test]
async fn a_settings_change_is_logged() {
    let app = TestApp::spawn().await;
    let (_guard, logs) = common::logs::capture();
    // PUT /v1/tenant/settings {"snapshot_keep_last": 3} as root → 200
    let log = logs.text();
    assert!(log.contains("tenant settings changed"), "{log}");
    assert!(log.contains("snapshot_keep_last: Some(3)"), "{log}");
    // and the root actor's principal appears on that line
}
```

- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it settings::a_settings_change_is_logged`. Expected: FAIL (no such line).
- [ ] **Step 3: Implement.** Add `tracing::info!(%tenant, actor, settings = ?settings, "tenant settings changed")` after the `UPDATE` succeeds, before `invalidate_settings`. Update every caller of `put`.
- [ ] **Step 4: Run it**, then `settings::`. Expected: PASS.
- [ ] **Step 5: Spec.**
  - The row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): owner decision level 1, an `info!` line with tenant, actor and the new settings; `it::settings::a_settings_change_is_logged`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 7: Commit.**
  - Stage `store/settings.rs`, `api/admin.rs`, `tests/it/settings.rs` and the spec.
  - Message: `fix(server): log who changed the tenant settings`.

---

### Task 7: B-12, `GET /v1/versions` is paged

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs` (`VersionsQuery`; its encoding tests keep passing with `None`s, and `every_query_field_has_its_wire_name` gets a new case)
- Modify: `crates/mindmount-proto/src/api.rs` (`VersionsResponse`, `:521-528`)
- Modify: `crates/mindmount-server/src/store/history.rs` (`VERSIONS_SQL`, `list_versions`)
- Modify: `crates/mindmount-server/src/api/history.rs` (`versions_handler`, its `params(..)`, constants)
- Modify: `crates/mindmount-server/tests/query_plans.rs` (the `versions` check binds `$4`, `$5`)
- Modify: `crates/mindmount-client/src/endpoints/history.rs` (`versions`)
- Modify: `crates/mindmount-cli/src/commands/history.rs` (`Versions { path, limit }`, `Text for VersionsResponse` notices, and its unit tests: `versions_print_change_op_time_actor_and_size` builds a `VersionsResponse` literal, `history_commands_keep_their_json_contract` round-trips a versions JSON)
- Modify: the callers of `Client::versions`: `crates/mindmount-cli/tests/it/cat.rs:60`, `crates/mindmount-server/tests/it/client_routes.rs:57,131`
- Test: `crates/mindmount-server/tests/it/history.rs`, `crates/mindmount-cli/tests/it/files.rs`, `crates/mindmount-proto/src/wire.rs` (tests), `crates/mindmount-cli/src/commands/history.rs` (tests)
- Modify: `README.md` (CLI table row `versions`, `:117`; the API section's paging list, `:198-200`), `docs/specs/2026-10-23-mindmount-server-design.md` (`GET /v1/versions` row, `:436`), the open-bugs spec (B-12 row and section)

**Interfaces:**
- Produces:
  - `VersionsQuery<P> { path: Option<P>, node_id: Option<NodeId>, cursor: Option<ChangeId>, limit: Option<usize> }`;
  - `VersionsResponse { node_id, versions, next_cursor: Option<ChangeId> }`;
  - `store::history::VersionsPage { cursor: Option<ChangeId>, limit: usize }`, passed to `list_versions`;
  - `Client::versions(&self, path: &FsPath, limit: Option<usize>) -> Result<VersionsResponse>`.

- [ ] **Step 1: Write the failing server tests** in `tests/it/history.rs`. Use the module's existing helpers to set a snapshot anchor and write versions.

```rust
/// Three snapshots, two per page: the first page has a cursor, the second does not.
#[tokio::test]
async fn versions_are_paged() {
    // anchor /n with snapshots on; write /n/p.md three times
    // GET /v1/versions?path=/n/p.md&limit=2 → 200, 2 versions (newest first), next_cursor = c
    // GET /v1/versions?path=/n/p.md&limit=2&cursor=c → 200, 1 version (the oldest), next_cursor = null
}

/// Rows are filtered after the query: a page of hidden snapshots is empty but not the end.
#[tokio::test]
async fn a_versions_page_of_hidden_snapshots_still_moves_on() {
    // snapshots recorded at a path outside a token's `paths` (for example: write /old/p.md
    // twice under a snapshot anchor, move it to /new/p.md under a snapshot anchor, write once
    // more; a token with paths ["/new"] then sees only the newest)
    // as that token, by node_id: limit=1 → 1 version, next_cursor = c1
    //   limit=1&cursor=c1 → 200 (not 404), 0 versions, next_cursor = Some(_)
    //   following the cursors reaches a page with next_cursor = null
}
```

  Add a third test for the first-page rule (Review Focus 1, "Decisions for the controller"):

```rust
/// The newest snapshots are hidden from a path-fenced token and an older one is visible:
/// the first page by node id finds the older one instead of answering 404.
#[tokio::test]
async fn a_first_versions_page_skips_past_hidden_newest_snapshots() {
    // a node whose newest snapshot is recorded outside the token's `paths` and an older one
    // inside them (for example: write /new/p.md under a snapshot anchor, move it to /old/p.md
    // under a snapshot anchor, write once more there)
    // as a token with paths ["/new"], by node_id, limit=1 → 200 with the older version (never 404)
}
```

  Read the `node_id` from a response made as root. Read every response as `serde_json::Value`, so the tests compile against today's types. If a move records no snapshot, any other way to put a snapshot's recorded path outside the token's `paths` is fine.
- [ ] **Step 2: Run them.** `cargo test --locked -p mindmount-server --test it history::versions_are_paged` fails with 3 versions and no `next_cursor`. The second test fails too: `limit` is ignored, and there is no cursor. The third passes before the fix (every version is loaded today); it guards the paged code against a 404.
- [ ] **Step 3: Implement the server.**
  - Make the proto changes (`#[serde(default)]` on `next_cursor`; schema `value_type = Option<i64>` as `ChangesResponse` has).
  - In the handler, add `DEFAULT_VERSIONS_LIMIT` (100) and `MAX_VERSIONS_LIMIT` (1000) through `bounded`. Document `cursor` and `limit` in `params(..)`.
  - Change `VERSIONS_SQL` and `list_versions` as "Decisions for the controller" says:
    - fetch `limit + 1` rows;
    - `has_more = rows.len() > limit`, then truncate;
    - `next_cursor = rows.last().filter(|_| has_more).map(|row| row.change_id)`;
    - filter by `recorded_path_allowed` after that;
    - on the first page by `node_id`, keep fetching while the page has no visible row and more rows exist; the `404` only when that scan ends with no visible row (Decisions, B-12).
  - In `query_plans.rs`, the `versions` check binds `.bind(None::<i64>).bind(PAGE)` (the existing `PAGE = 101`).
  - In `wire.rs`, `every_query_field_has_its_wire_name` gets the case "versions with cursor and limit": `VersionsQuery { path: Some(path("/a")), node_id: None, cursor: Some(ChangeId::new(7)), limit: Some(5) }` encodes as `path=%2Fa&cursor=7&limit=5`. The names must match the `params(..)` in the handler.
- [ ] **Step 4: Run both server tests.** Expected: PASS.
- [ ] **Step 5: Write the failing CLI test** in `crates/mindmount-cli/tests/it/files.rs`, next to `versions_and_restore`:

```rust
#[tokio::test]
async fn versions_with_more_print_a_notice() {
    // anchor /n snapshots on; put /n/p.md twice
    // `versions /n/p.md -n 1` → success, one stdout line, stderr contains "more versions exist"
}
```

  Run `cargo test --locked -p mindmount-cli --test it files::versions_with_more`. Expected: FAIL (clap rejects `-n`).
- [ ] **Step 6: Implement the client and CLI.**
  - `Client::versions(path, limit)` sends `VersionsQuery { path: Some(..), node_id: None, cursor: None, limit }`.
  - The CLI's `Versions { path, #[arg(short = 'n', default_value_t = 50)] limit: usize }` passes `Some(limit)`.
  - `Text for VersionsResponse` gets `notices()`, returning `"more versions exist; raise -n"` when `next_cursor` is set, as `ChangesResponse` does.
  - Update the three other callers to pass `None`.
  - In the CLI's unit tests, add `next_cursor: None` to the `VersionsResponse` literal in `versions_print_change_op_time_actor_and_size`, add `"next_cursor": null` to the versions JSON in `history_commands_keep_their_json_contract`, and add a `noticed(..)` test for "more versions exist; raise -n", like the `ChangesResponse` one.
- [ ] **Step 7: Run it**, then `files::versions_and_restore`. Expected: PASS.
- [ ] **Step 8: Docs.**
  - README CLI table: `versions <path> [-n N]` … "newest first, at most N (50)".
  - README API section, in the list that describes read-batch paging: "`GET /v1/versions` pages with `limit` (100, at most 1000) and `cursor`; keep following `next_cursor` while it is set, since a page can be empty."
  - Server design spec `:436`: add "Paged: `limit` (default 100, at most 1000) and `cursor` (versions older than that change id); the answer's `next_cursor` continues."
  - Open-bugs spec: the row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): `limit` and `cursor` with a keyset on `change_id`, `next_cursor` from the last row scanned; client `versions(path, limit)`, CLI `-n`; `it::history::versions_are_paged`, `it::history::a_versions_page_of_hidden_snapshots_still_moves_on`, `it::history::a_first_versions_page_skips_past_hidden_newest_snapshots`, CLI `files::versions_with_more_print_a_notice`.`
- [ ] **Step 9: Checks.**
  - fmt and clippy;
  - `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings`;
  - `cargo test --locked --workspace` in the background (the client and CLI changed).
- [ ] **Step 10: Commit.**
  - Stage every file listed above.
  - Message: `feat(history): page GET /v1/versions with limit and cursor`.

---

### Task 8: B-14, the orphan sweep streams its listing and runs on its own interval

**Files:**
- Modify: `crates/mindmount-server/src/blobs/mod.rs` (`BlobKeyStream`, the trait method `:98-103`)
- Modify: `crates/mindmount-server/src/blobs/s3.rs` (`list_older_than` `:128-145`)
- Modify: `crates/mindmount-server/src/jobs.rs` (`sweep_orphan_objects` `:154-191`, `run_once`, new `run_pass` and `PassPlan`, `OrphanSweepSchedule`, `spawn`'s loop)
- Modify: `crates/mindmount-server/src/config.rs` (`JobsConfig::orphan_sweep_interval`, default, zero check, `todays_config_keys_still_load`, a zero test)
- Modify: the test fakes `crates/mindmount-server/tests/it/ingest.rs` (`RecordingStore`) and `crates/mindmount-server/tests/it/jobs.rs` (`FailingDelete`)
- Test: `crates/mindmount-server/tests/it/jobs.rs`, `jobs.rs` `#[cfg(test)] mod tests`
- Modify: `README.md` (`MINDMOUNT_JOBS__*` row `:223`; "Production setup" item 4), `docs/specs/2026-10-23-mindmount-server-design.md` (the `BlobStore` trait listing after "Object storage"; "Background jobs" `:805-811`), the open-bugs spec (B-14 row and section)

**Interfaces:**
- Produces:
  - `pub type BlobKeyStream = BoxStream<'static, Result<BlobKey, BlobError>>;` and `fn list_older_than(&self, prefix: &str, older_than: SystemTime) -> BlobKeyStream;`. Task 10's test collects it with `try_collect`.
  - `JobsConfig { orphan_sweep_interval: Duration /* key orphan_sweep_interval_secs, default 21600 s */, .. }`.

- [ ] **Step 1: Stream the listing, behaviour unchanged.**
  - Change the trait method and `S3BlobStore`: map `self.store.list(..)` lazily, filter by `last_modified`, and map to `BlobKey`.
  - Update both fakes to forward the stream.
  - In `sweep_orphan_objects`, collect the stream with `try_collect::<Vec<_>>()` and keep the rest as it is.
  - Run `cargo test --locked -p mindmount-server --test it jobs::`. Expected: PASS (a pure refactor).
- [ ] **Step 2: Write the failing test** in `tests/it/jobs.rs`:

```rust
/// The listing fails after its first key: what arrived is still checked and swept, and
/// the error is returned for the next pass to retry.
#[tokio::test]
async fn an_orphan_listing_that_fails_midway_still_sweeps_what_arrived() {
    let app = TestApp::spawn().await;
    let orphan = upload_orphan(&app).await;
    let mut state = app.state.clone();
    state.blobs = Arc::new(ListingFailsAfter { inner: app.state.blobs.clone(), first: orphan.clone() });
    let tenant = app.tenant_id().await;
    assert!(sweep_orphan_objects(&state, tenant, Duration::ZERO).await.is_err());
    assert!(app.state.blobs.head(&orphan).await.unwrap().is_none(), "the listed orphan was swept");
}
```

  `ListingFailsAfter` is a new fake next to `FailingDelete`. It forwards everything, and its `list_older_than` returns `stream::iter([Ok(first), Err(BlobError::Storage(object_store::Error::Generic { store: "test", source: "injected listing failure".into() }))]).boxed()`.

  Run `cargo test --locked -p mindmount-server --test it jobs::an_orphan_listing_that_fails_midway`. Expected: FAIL (the orphan is still there).
- [ ] **Step 3: Check per chunk.** Replace the collect with `try_chunks(ORPHAN_CHECK_CHUNK)`, as "Decisions for the controller" says. Move the per-chunk check-and-delete into a helper, `sweep_orphan_chunk(state, tenant, &[BlobKey]) -> AppResult<usize>`, which both the `Ok` and the `TryChunksError` arms call. Run the test and `jobs::`. Expected: PASS.
- [ ] **Step 4: Add the interval config field with no effect.**
  - Add `JobsConfig::orphan_sweep_interval` (`#[serde(rename = "orphan_sweep_interval_secs", deserialize_with = "duration_from_secs")]`) with `ORPHAN_SWEEP_INTERVAL: Duration = Duration::from_secs(21_600)`.
  - In `validate`, reject zero with a new `ConfigError::ZeroOrphanSweepInterval` ("jobs.orphan_sweep_interval_secs must be at least 1").
  - Add the key to `todays_config_keys_still_load` (`orphan_sweep_interval_secs = 11`, with its assert), and add a zero test like `a_zero_job_interval_is_rejected`.
  - Nothing reads the field yet.
- [ ] **Step 5: Write the failing schedule test.**
  - In `jobs.rs`, add `struct OrphanSweepSchedule { interval: Duration, last: Option<Instant> }` with `fn due(&mut self, now: Instant) -> bool`. For now it always returns `true`: today's behaviour, where the sweep runs every pass.
  - Add `#[cfg(test)] mod tests` with:

```rust
#[test]
fn the_orphan_sweep_runs_once_per_interval() {
    let start = Instant::now();
    let mut schedule = OrphanSweepSchedule { interval: Duration::from_secs(60), last: None };
    assert!(schedule.due(start));
    assert!(!schedule.due(start + Duration::from_secs(59)));
    assert!(schedule.due(start + Duration::from_secs(60)));
    assert!(!schedule.due(start + Duration::from_secs(61)));
}
```

  Run `cargo test --locked -p mindmount-server --lib jobs::tests`. Expected: FAIL on the second assert. Do not run clippy until Step 6: until then `OrphanSweepSchedule` is used only from tests, and `dead_code` fails.
- [ ] **Step 6: Implement the schedule.**
  - Write the real `due`.
  - Add `run_pass(state, PassPlan { sweep_orphans })`: `run_for_tenant` skips `sweep_orphan_objects` when it is false and logs `orphans = 0`.
  - `run_once` becomes `run_pass(state, PassPlan { sweep_orphans: true })`.
  - In `spawn`'s loop, build `OrphanSweepSchedule { interval: config.jobs.orphan_sweep_interval, last: None }` once. Each tick calls `run_pass` with `sweep_orphans: schedule.due(Instant::now())`.

  Run the unit test and `jobs::`. Expected: PASS.
- [ ] **Step 7: Docs.**
  - README `:223` row: add `ORPHAN_SWEEP_INTERVAL_SECS` (21600).
  - README "Production setup" item 4: add "The orphan-object sweep lists the bucket at most every `jobs.orphan_sweep_interval_secs` (6 h) and checks it a page at a time."
  - Server design spec: the `BlobStore` trait listing (after "Object storage") lists only `put`, `get`, `head`, `delete` and `presign_get`; add `fn list_older_than(&self, prefix: &str, older_than: SystemTime) -> BlobKeyStream;` with a one-line comment (keys under `prefix` older than `older_than`, as a stream). Add the interval to "Background jobs".
  - Open-bugs spec: the row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): the listing is a stream checked `ORPHAN_CHECK_CHUNK` keys at a time, and the sweep runs at most every `jobs.orphan_sweep_interval_secs` (6 h); `PRUNE_SNAPSHOTS_SQL` is left as noted in the README; `it::jobs::an_orphan_listing_that_fails_midway_still_sweeps_what_arrived`, `jobs::tests::the_orphan_sweep_runs_once_per_interval`.`
- [ ] **Step 8: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 9: Commit.**
  - Stage `blobs/mod.rs`, `blobs/s3.rs`, `jobs.rs`, `config.rs`, `tests/it/jobs.rs`, `tests/it/ingest.rs`, `README.md` and both specs.
  - Message: `fix(server): stream the orphan-object sweep and run it on its own interval`.

---

### Task 9: B-43, a failed multipart abort is logged

**Files:**
- Modify: `crates/mindmount-server/src/ingest.rs` (the doc comment `:88-91`, the `let _ = upload.abort().await;` at `:153`)
- Test: `crates/mindmount-server/tests/it/ingest.rs`
- Modify: the open-bugs spec (B-43 row and section)

- [ ] **Step 1: Write the failing test** in `tests/it/ingest.rs`:

```rust
/// A digest mismatch aborts the upload; when the abort itself fails, the failure is
/// logged (the bucket's lifecycle rule reaps the upload later).
#[tokio::test]
async fn a_failed_abort_is_logged() {
    // a store whose uploads fail `abort` (a `fail_abort` flag on RecordingStore, or a small
    // new wrapper); ingest 2_000 bytes past inline_max with a wrong expected_sha256
    let (_guard, logs) = common::logs::capture();
    // → Err(invalid_request / digest mismatch) as today
    assert!(logs.text().contains("multipart abort failed"), "{}", logs.text());
}
```

  Use the module's `chunks`, `limits` and semaphore setup, as in the existing digest-mismatch test.
- [ ] **Step 2: Run it.** `cargo test --locked -p mindmount-server --test it ingest::a_failed_abort_is_logged`. Expected: FAIL (no log line).
- [ ] **Step 3: Implement.**
  - Replace the `let _ = upload.abort().await;` with: `if let Err(abort) = upload.abort().await { tracing::warn!(error = %error_chain(&abort), "multipart abort failed; the bucket's abort-incomplete-uploads rule will reap it"); }`. Use `error_chain`, as `delete_orphaned_upload` does.
  - Rewrite the doc comment's last sentence: "On an error while uploading, the multipart upload is aborted. A failed `finish`, a failed abort, or a cancelled request leaves it to the bucket's abort-incomplete-uploads lifecycle rule (`migrate --s3-lifecycle`)."
- [ ] **Step 4: Run it**, then `ingest::`. Expected: PASS.
- [ ] **Step 5: Spec.**
  - The row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): a failed abort is logged and the doc comment names the lifecycle rule as the backstop (`finish` consumes the writer, so a failed finish cannot be aborted); `it::ingest::a_failed_abort_is_logged`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 7: Commit.**
  - Stage `ingest.rs`, `tests/it/ingest.rs` and the spec.
  - Message: `fix(server): log a failed multipart abort`.

---

### Task 10: B-44, the upload of a write that did not commit is deleted

**Files:**
- Modify: `crates/mindmount-server/src/api/files.rs` (`ingest_and_commit` `:142-176`)
- Modify: `crates/mindmount-server/src/store/write.rs` (`delete_orphaned_upload`'s doc comment and log message, `:451-461`, now that it has two callers)
- Test: `crates/mindmount-server/tests/it/files_write.rs`
- Modify: `docs/specs/2026-10-23-mindmount-server-design.md` ("On rollback, the new object is left for the orphan-object sweep", `:534`), the open-bugs spec (B-44 row and section)

**Interfaces:**
- Consumes: Task 8's `BlobStore::list_older_than` stream, through `try_collect`, to count the tenant's objects.

- [ ] **Step 1: Write the failing tests** in `tests/it/files_write.rs`. Add a helper, `async fn stored_objects(app) -> Vec<BlobKey>`. It returns `app.state.blobs.list_older_than(&tenant_blob_prefix(&app.state.config.blobs.prefix, tenant), SystemTime::now() + Duration::from_secs(3_600)).try_collect().await.unwrap()`.

```rust
/// A blob-sized PUT refused by its precondition rolls back; its upload is deleted.
#[tokio::test]
async fn the_upload_of_a_refused_write_is_deleted() {
    // PUT /x.bin "one" (inline) → ETag e1; PUT /x.bin "two" (inline) → e1 is now stale
    // PUT /x.bin with a body containing a NUL byte (forces object storage) and If-Match: e1 → 412
    // wait_until("the refused upload is deleted", stored_objects is empty)
}

/// A retried large PUT whose first attempt committed gets the replay; the retry's own
/// upload is deleted and the committed object stays.
#[tokio::test]
async fn a_replayed_large_put_deletes_its_own_upload() {
    // PUT the same NUL-containing body twice with the same Idempotency-Key → 201, then the replayed 201
    // wait_until("one object is left", stored_objects has exactly 1)
    // GET the file → the committed content
}
```

  The retry sends the same body, as a real retry does. Its commit is refused by `remember` (412) before the existing same-sha clean-up could run, so only this fix deletes its upload.
- [ ] **Step 2: Run them.** `cargo test --locked -p mindmount-server --test it files_write::the_upload_of_a_refused` (and, separately, `files_write::a_replayed_large_put`). Expected: FAIL with "waited ... for the refused upload is deleted".
- [ ] **Step 3: Implement.**
  - In `ingest_and_commit`, keep the uploaded key: `let uploaded = match &ingested.stored { Stored::Blob(key) => Some(key.clone()), Stored::Inline(_) => None };`.
  - Match on `commit_write(..).await`. On `Err(error)`, when `!error.is_system_failure()` and `uploaded` is `Some(key)`, call `delete_orphaned_upload(state.blobs.clone(), key)` and return `Err(error)`.
  - Generalise `delete_orphaned_upload`'s doc comment and warn message to "an upload no committed node references".
- [ ] **Step 4: Run both**, then `files_write::` and `idempotency::`. Expected: PASS.
- [ ] **Step 5: Docs.**
  - Server design spec `:534`: "On a rollback the write was refused for (any 4xx), the new object is deleted at once; after a system failure (5xx), whose commit may have succeeded, it is left for the orphan-object sweep."
  - Open-bugs spec: the row starts with `**Fixed** (wave 4). `.
  - Status: `**Status:** fixed in wave 4 (this commit): a refused write (4xx, including an idempotent replay) deletes its own upload, never after a 5xx; `it::files_write::the_upload_of_a_refused_write_is_deleted`, `it::files_write::a_replayed_large_put_deletes_its_own_upload`.`
- [ ] **Step 6: Checks.** Run fmt and clippy, then `cargo test --locked -p mindmount-server` in the background.
- [ ] **Step 7: Commit.**
  - Stage `api/files.rs`, `store/write.rs`, `tests/it/files_write.rs` and both specs.
  - Message: `fix(server): delete the upload of a write that did not commit`.

---

### Task 11: full checks, the mount e2e, and the spec summary

**Files:**
- Modify: `docs/specs/2026-11-08-mindmount-open-bugs.md` (intro line 3, Summary table, the `(this commit)` markers)

Run the steps one at a time. Each waits for the previous one's completion notice.

- [ ] **Step 1: Host checks.** Run, in order:
  1. `cargo fmt --all --check`;
  2. `cargo clippy --locked --all-targets -- -D warnings`;
  3. `cargo clippy --locked --all-targets --features mindmount-cli/mount -- -D warnings`;
  4. `cargo test --locked --workspace` (background).
- [ ] **Step 2: Linux checks.** Run `docker/dev/linux-check.sh` after Step 1.
- [ ] **Step 3: Mount e2e, once.** The mount talks to the changed server through listings and moves (it calls neither `delete-folder` nor `versions`). Nothing else may run. In the background:

```bash
docker/mount-e2e/run.sh > target/wave4-e2e.log 2>&1
```

  Expected: exit 0. If it fails, read the log, fix the cause in a new commit attributed to the task that caused it, and run this step again.
- [ ] **Step 4: Fill in the hashes.**
  - Replace each `(this commit)` in the spec with the short hash of the task commit that wrote it: `git log --oneline fix/open-bugs-wave-3..HEAD -- docs/specs/2026-11-08-mindmount-open-bugs.md`.
  - Then `grep -c '(this commit)' docs/specs/2026-11-08-mindmount-open-bugs.md` prints `0`.
- [ ] **Step 5: Summary.** In the open-bugs spec:
  - Line 3: after the wave 3 clause, add `wave 4 fixed B-11, B-12, B-14, B-15, X-2, B-37, B-38, B-40, B-41, B-43 and B-44,`.
  - Summary table (starting from wave 3's):

```markdown
| Group | Count | Open | Fixed | Closed (decision) |
|---|---|---|---|---|
| B: first-pass bugs, medium | 15 | 6 | 9 (B-13, B-03, B-08, B-09, B-10, B-11, B-12, B-14, B-15) | 0 |
| B: first-pass bugs, low | 36 | 9 | 25 (B-24, B-17, B-23, B-29, B-30, B-39, B-42, B-20, B-45, B-46, B-47, B-48, B-49, B-50, B-31, B-32, B-33, B-35, B-36, B-37, B-38, B-40, B-41, B-43, B-44) | 2 (B-34, B-51) |
| H: held fixes | 2 | 2 | 0 | 0 |
| X: other known bugs | 8 | 4 | 4 (X-4, X-1, X-3, X-2) | 0 |
| Total | 61 | 21 | 38 | 2 |
```

  If wave 3's final table differs from the one its plan gives (for example a bug ended "closed", not "fixed"), carry that difference over and say so in the report. B-16 stays counted as open, being partly fixed.
- [ ] **Step 6: Commit.**
  - Stage `docs/specs/2026-11-08-mindmount-open-bugs.md`.
  - Message: `docs(specs): open bugs summary after wave 4`.
- [ ] **Step 7: Report.** Give:
  - `git log --oneline fix/open-bugs-wave-3..HEAD` (12 commits: the plan commit, 10 task commits and this summary commit, plus any e2e fix commits);
  - the e2e result;
  - B-38's test mode (statement count, or characterization);
  - every decision taken on the way.

  Do not push or open the PR.
