# Speed, cheaper batches and a refused save at close: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `POST /v1/batch` without links runs in 5 statements between its opening and its `COMMIT` instead of 13–14, and `close()` of a file saved on top of a server version waits for its batch, so a refused save fails that `close` with `ESTALE`; judged by one cloud-like benchmark run against `20261114T203938Z`.

**Architecture:**
- Server: the batch (`store/batch/run.rs`, `bulk.rs`) keeps its checks and answers. Its statements are folded:
  - the writes return the rows the answer needs;
  - the change rows and the idempotency keys go in one statement;
  - the reads before the write go in one statement, with the idempotency cutoff computed inside it;
  - the locks are taken on the requested paths first, with the tenant settings read in the same statement, then the paths are resolved once;
  - the savepoint goes: a failed bulk write is retried one by one in a fresh transaction;
  - the batch's transaction plans its queries generically.

  A batch that crosses a link, or whose bulk write fails, rolls back and runs again the old way, in a fresh transaction (`TxEnd::RollBack`).
- Mount: `flush` learns from `queue_or_defer` that it queued a save whose queue entry carries `If-Match`. It then sends the queue and waits (`send_queue_and_wait`), and returns the file's kept error.

**Tech Stack:** Rust 2024, axum 0.8, sqlx (Postgres 17, `pg_stat_statements` in tests, `EXPLAIN (GENERIC_PLAN)`), fuser, testcontainers via `mindmount-testkit`; pytest in `docker/mount-e2e/`; `docker/mount-bench/`.

**Spec:** `docs/specs/2026-11-14-speed-batches.md`. Read it with this plan.
- Investigation behind it: `.superpowers/sdd/2026-11-13-speed-lookups/batch-cost-findings.md` (git-ignored, in the `speed-fast` worktree). Its tables name every statement's code site.
- Background: mount spec `docs/specs/2026-10-24-mindmount-mount-design.md` ("When uploads happen", "Lost saves"); `docs/specs/2026-11-12-speed-fast.md` §5 (group commit).
- Repo rules: `AGENTS.md`. Terms: `docs/glossary.md`.
- Branch: `feat/speed-fast` (worktree `.worktrees/speed-fast`, PR #48).

## Global Constraints

- **One build or test run at a time across all agents** (2 vCPU, 7 GB, arm64).
  - Long commands run with `run_in_background` and wait for the completion notice, or `kill -0 <pid>`. Never `until ! pgrep -f …`.
  - The benchmark run is alone on the box: no cargo, no other docker work while it runs.
  - If a build stalls in sccache, build with `RUSTC_WRAPPER=` set to empty.
- **Test ladder (AGENTS.md "How to test"):**
  - `cargo test --workspace --lib --bins` first.
  - Filtered tests while building: `cargo test -p <crate> --test it <module>::`.
  - The whole `it` binary of each changed crate once per task.
  - `cargo test -p mindmount-server --test query_plans` in each task that changes SQL.
  - `cargo test --workspace`, fmt, clippy, the CLI dependency check and `docker/mount-e2e/run.sh --bench`, once, in Task 9.
  - This is a Linux host: no `linux-check.sh`.
- **TDD:** each behaviour starts with a test that fails on an assertion. Guard tests pass before and after.
- **Same answers:** every batch answer stays as today, item by item:
  - status, error code, entry fields, `inline_max_bytes`;
  - the stored rows, audit rows, snapshots and idempotency rows.

  The Task 1 guard and the existing `tests/it/batch.rs` tests must stay green unchanged. Never weaken them.
- **Kept:**
  - `synchronous_commit = on`;
  - the foreign keys, and no migration;
  - the "resolve, lock, resolve again" path for batches that cross a link;
  - a JWT caller's permission queries (`Access::load_perms`, `readable`);
  - `key_holders` (runs only when a put carries an external key);
  - the per-item savepoints inside the one-by-one fallback;
  - `with_locked_retry`'s behaviour for every other caller;
  - the listing's custom plans (`listing.rs`).
- **Statement count:** counted with `pg_stat_statements` (`calls`), for a login role only that test's server uses (the `counting_role` pattern in `tests/it/browse.rs`). The count leaves out the opening statement's parts (`BEGIN…`, `SELECT set_config…`, `SET LOCAL plan_cache_mode…`) and `COMMIT`. Everything else counts, including `SAVEPOINT` and `RELEASE`.
- **Under row-level security an index condition compares with a parameter, a column or a sub-select, never a non-leakproof expression** (`RECALL_SQL`'s comment). A cutoff computed in SQL is a scalar sub-select (`created_at > (SELECT now() - $n::interval)`), and `query_plans` proves the index is used.
- **Mount rule (spec change 2):** only a `flush` that queued (or found already queued) a save whose entry carries `If-Match` waits.
  - New files (`If-None-Match: *`), saves with no condition, saves left to `release`, `unlink` and direct saves are unchanged.
  - A wait whose batch answer is lost (transport error) does not fail the `close`: only the file's kept error does. The sender retries in the background, as today.
- **Existing tests whose premise was "the close of an edit returns before its save"** (for example `group_commit::a_rejected_put_reaches_the_errors_file_and_the_next_close`): change how the test produces the conflict, never what it asserts. Where a test asserts that a handle opened before the failure gets the kept error later, make the conflict with **new** files: a plain create carries `If-None-Match: *` (`MustNotExist`), its close still returns before the save, and its refusal still logs `save <path> ESTALE`. Do not let the edit's own close meet the conflict: that close would take the kept error first. List every changed test in the task report with one line each.
- **Words:** glossary terms or plain English; no new term is needed. Never item codes.
- **Git:**
  - Commits `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
  - Stage by explicit path. Never `git add -A`, never bare `git stash`. Do not push.
- **Mount rules (AGENTS.md):** a core test in `crates/mindmount-mount/tests/it/`, an e2e test in `docker/mount-e2e/tests/` (the kernel path matters: `close()`'s error), and the mount spec and README "Mount" updated (Task 8).
- **Known flake:** "test environment did not start" (testkit start under load): rerun that test alone, note it, go on.
- **Decisions this plan made where the spec left room** (one line each):
  - Settings are read in the lock statement, not in the opening statement: `begin_with` cannot return rows.
  - The one-by-one fallback re-runs the batch's checks in the fresh transaction, then writes the checked items one by one, as today's fallback after its savepoint. A replayed or refused item keeps its answer.
  - Snapshots stay their own statement: it runs only under a snapshot setting, never in the benchmark.
  - A failed wait at `close` without a kept error returns 0.

## Review Focus

1. **A batch that crosses a link** (put through a link, a link at a delete's path, two items reaching one file through a link) answers exactly as today, and takes the locks of its physical paths. Task 4: guard rows plus `a_batch_crossing_a_link_takes_the_old_path`.
2. **A bulk write that fails** (a race the checks could not see: `a_clash_found_late_falls_back_per_item`) leaves no partial rows. Its fallback answers item by item as today, a replayed key included. Task 5.
3. **An idempotency key recorded just before the cutoff** is still replayed, one past it is not, and the recall statement uses the `idempotency_keys` index under row-level security. Task 3: `query_plans`, plus the existing `idempotency::` tests.
4. **The close of an edit whose batch answer is lost** returns 0, and the save lands after the sender's retry. No false `ESTALE`. Task 7: `close_of_an_edit_with_a_lost_answer_returns_ok`.
5. **Several handles on one edited file:** the first write handle's close waits and reports `ESTALE`. A read handle opened before the failure and closed after it gets `Ok`: the kept error is taken once. A second write handle on the same lost buffer gets `ESTALE`, as today. The errors file has exactly one line. Task 7: `the_refusal_is_reported_once`.

---

### Task 1: Guard the batch's answers and count its statements (server)

**Files:**
- Modify: `crates/mindmount-server/tests/common/mod.rs` (the `it` binary's `common` module; move `counting_role`, `statements_of`, `reset_statements_of` out of `tests/it/browse.rs` into `common`, `pub`, unchanged; `browse.rs` uses them from there)
- Test: `crates/mindmount-server/tests/it/batch.rs`

**Interfaces:**
- Produces: `common::counting_role() -> (String, u32)`, `common::statements_of(&TestApp, u32) -> Vec<(String, i64)>`, `common::reset_statements_of(&TestApp, u32)`; in `batch.rs`, `async fn batch_statements(app, role, form) -> i64` (the count by the Global Constraints rule, printing the statements on failure) and the test `a_batch_without_links_runs_few_statements` that every later server task edits.

- [ ] **Step 1: Guard test** `batch_answers_for_each_kind_of_item` (passes before and after). One batch per row, as `app.root()` unless stated. Assert status, error code, and for a 2xx the entry's `kind`, `version`, `etag`, `size_bytes`, `can_write`, `content_sha256`; plus the response's `inline_max_bytes`.
  - Rows:
    - a new file;
    - a new file with `if_none_match: "*"` over an existing file (`412`);
    - a replace with the right `if_match`;
    - a replace with a stale `if_match` (`412`);
    - a delete with the right `if_match`;
    - a delete with a stale `if_match` (`412`);
    - a delete of a missing file (`404`);
    - a delete of a link (`400`, `LINK_AT_PATH_MESSAGE`);
    - a put through a link to a file (the target replaced, shown at the requested path);
    - a put under a file (`/a.md/x`);
    - a put over a folder;
    - a body over the inline limit (`413`);
    - a keyed put and a keyed delete sent twice (the second replays the first answer);
    - a hidden file, as a user without access (`404`);
    - a mixed batch of a put and a delete.
  - Setup: reuse the helpers already in `batch.rs` (`put_json`, `delete_json`, `keyed`, `items_json`, `BatchForm`, `send_batch`, `batch_answer`, `set_inline_limit`) and the ACL and link setup used by `acl_links_and_snapshots_apply_per_item`.
- [ ] **Step 2: Count test** `a_batch_without_links_runs_few_statements`: a server on `counting_role()` with `db_max_connections = 1`; a warm-up batch of each shape first (the first run on a connection may look up types).
  - Three shapes, each 3 keyed items with no link: new files; replacing existing files with `if_match`; deleting with `if_match`.
  - Assert `batch_statements` for each against today's numbers, read from a first run and written into the test, with one comment line naming them. The investigation expects about 13 / 13 / 14.
  - It passes today. Each later server task lowers one or more expected numbers first.
- [ ] **Step 3:** Run `cargo test -p mindmount-server --test it batch::` and `browse::`: green.
- [ ] **Step 4: Commit** `test(server): guard the batch's answers and count its statements`. Put the three counts in the message.

### Task 2: The writes return their rows; change rows and keys in one statement (server)

**Files:**
- Modify: `crates/mindmount-server/src/store/batch/bulk.rs`:
  - `insert_files` and `update_files` return `Vec<NodeRow>` via `RETURNING`;
  - `write_checked` drops `fetch_nodes`;
  - `remember_items` and the `record_changes` call become one call.
- Modify: `crates/mindmount-server/src/store/node.rs` (new `pub const FILE_RETURNING: &str`: the `NODE_COLUMNS` names for a just-written file row, the link-target columns `NULL` with their types, so `NodeRow`'s `FromRow` reads it unchanged; its names are `n.`-qualified, so the insert is written `INSERT INTO nodes AS n …`)
- Modify: `crates/mindmount-server/src/store/audit.rs` (new `pub async fn record_changes_and_keys(conn, tenant, request: &RequestContext, records: &[ChangeRecord<'_>], keys: &[KeyRecord<'_>], cutoff: DateTime<Utc>) -> AppResult<Vec<(NodeId, ChangeId)>>`:
  - one statement, a data-modifying CTE for `idempotency_keys` (the `REMEMBER_KEYS_SQL` rule) beside the `changes` insert;
  - it returns the change ids and the count of key rows written;
  - the count check of `remember_keys` (`version_conflict("idempotency key already used")`) applies to that count;
  - with no keys it is the `changes` insert alone.)
- Test: `tests/it/batch.rs`, `tests/query_plans.rs`

**Interfaces:**
- Consumes: Task 1's count test.
- Produces: `record_changes_and_keys` as above. `insert_files(...) -> AppResult<Vec<NodeRow>>`, `update_files(...) -> AppResult<Vec<NodeRow>>`.

- [ ] **Step 1:** In `a_batch_without_links_runs_few_statements`, lower each expected count by 2 (the read-back and the separate key insert). Run: fails.
- [ ] **Step 2:** Implement. `to_entry_after_change` reads the returned rows. A file replaced through a link answers at the requested path, as today, since `put.put.path` is passed.
- [ ] **Step 3:** `query_plans`: add the combined statement (`"changes and keys"`) to `hot_queries_use_indexes_as_the_rls_role`; the `ON CONFLICT` arbiter uses the key's unique index.
- [ ] **Step 4:** `cargo test -p mindmount-server --test it batch::`, `idempotency::`, `audit::`; then the whole server `it`; then `--test query_plans`. All green.
- [ ] **Step 5: Commit** `perf(server): a batch's writes return their rows and record changes and keys in one statement`.

### Task 3: One statement for the reads before the write, with the cutoff inside (server)

**Files:**
- Modify: `crates/mindmount-server/src/store/batch/bulk.rs` (`ItemChecks::prefetch` and `run_in_bulk`):
  - one statement replaces `nodes_below`, `locked_versions`, `recall_keys` and, for deletes, `LINKS_TO_SQL`;
  - `delete_files` takes the links from `Prefetched` and only deletes;
  - `database_cutoff` is no longer called.
- Modify: `crates/mindmount-server/src/store/batch/` (new file `prefetch.rs`, holding the statement `pub const BATCH_PREFETCH_SQL`, its row decoding and `async fn prefetch_rows(conn, tenant, input: &PrefetchInput<'_>) -> AppResult<PrefetchRows>`). Inputs: new paths with bounds, file ids to lock, keys, the retention as an interval, the deleted file ids for links.
- Modify: `crates/mindmount-server/src/store/audit.rs` (`record_changes_and_keys` takes the retention, not a cutoff, and computes the cutoff by the sub-select rule)
- Test: `tests/it/batch.rs`, `tests/query_plans.rs`

**The statement:**
- One CTE per read:
  - the nodes below each new path, the `nodes_below` SQL, unchanged;
  - the locked versions (`… FOR UPDATE`, in a CTE that the final `SELECT` reads, so its rows are locked);
  - the recalled keys (`created_at > (SELECT now() - $n::interval)`);
  - the links to the deleted files.
- The final `SELECT` is a `UNION ALL` of the four, each row tagged with its kind, its payload a `jsonb`.
- With no key, the recall CTE returns nothing; with no deletes, the links CTE does too. The statement always runs once.

**Interfaces:**
- Consumes: Task 2's `record_changes_and_keys`.
- Produces: `PrefetchRows { below: HashMap<String, NodeBelow>, versions: HashMap<NodeId, Version>, recorded: RecordedKeys, links: Vec<LinkToFile> }`. `RecordedRow` is private to `idempotency.rs`: give it a `pub(crate)` constructor from its fields (or make it deserializable from the jsonb payload), and `RecordedKeys` a constructor from those rows.

- [ ] **Step 1:** Lower the expected counts: new files and replaces by 2 (the cutoff, plus `nodes_below` or `locked_versions` merged with the recall), deletes by 3 (cutoff, `locked_versions`, `LINKS_TO`). Run: fails.
- [ ] **Step 2:** Implement.
- [ ] **Step 3:** `query_plans`: `BATCH_PREFETCH_SQL` bound for:
  - a new deep path under `/kb/f7`;
  - an existing file id;
  - two keys;
  - a deleted id.

  It uses the `nodes` path index, the primary key, the `idempotency_keys` index and the `target_id` index, with no sequential scan on `nodes` or `idempotency_keys`.
- [ ] **Step 4:** The same test runs as Task 2 Step 4, plus `cargo test -p mindmount-server --test it concurrency::` (the row locks).
- [ ] **Step 5: Commit** `perf(server): a batch reads what its checks need in one statement`.

### Task 4: Lock the requested paths first and resolve once (server)

**Files:**
- Modify: `crates/mindmount-server/src/store/locking.rs`:
  - new `pub(crate) enum TxEnd<T> { Commit(T), RollBack(T) }`;
  - new `pub(crate) async fn with_locked_attempt<'env, L: LockTarget, T>(state, tenant, target: L, op: &'static str, body: impl for<'c> FnMut(Locked<'c, 'env, L::Locked>) -> BoxFuture<'c, AppResult<TxEnd<T>>>) -> AppResult<T>`, which ends the transaction as the body says;
  - `with_locked_retry` becomes a wrapper that always commits.
- Modify: `crates/mindmount-server/src/store/advisory_locks.rs` (new `pub async fn lock_paths_reading_settings(conn, tenant, exclusive: &[FsPath], shared: &[FsPath]) -> AppResult<serde_json::Value>`: `LOCK_IN_ORDER_SQL`'s ordered locking and `SELECT settings FROM tenants WHERE id = $3` in one statement)
- Modify: `crates/mindmount-server/src/store/settings.rs` (`EffectiveSettings` from a stored JSON value: factor the decoding out of `effective`)
- Modify: `crates/mindmount-server/src/store/batch/run.rs`:
  - new `LockRequested` (`LockTarget`): it locks the requested paths exclusive and their ancestors shared, reads the settings, then runs `resolve_targets` once;
  - an item that followed a link (`traversed_links` not empty, or `physical != requested`) makes the attempt `LinkCrossed`;
  - `run_batch` loops over attempts: `LockRequested` first; on `LinkCrossed`, `TxEnd::RollBack` and a fresh attempt with today's `LockItems`, plus `settings::effective`.
  - `LockRequested::resolve_and_lock` always returns `Some`: `None` means "a path changed, retry the same target" in `with_locked_attempt`, and a crossed link must not loop there (3 retries with backoff, then a 503). Its `Locked` value carries `link_crossed: bool` and the settings; the body sees `link_crossed` and returns `TxEnd::RollBack(LinkCrossed)` before any check.
- Test: `tests/it/batch.rs`, `tests/query_plans.rs`, unit tests in `locking.rs`

**Interfaces:**
- Consumes: Tasks 2–3.
- Produces: `TxEnd`, `with_locked_attempt`, and the attempt loop in `run_batch` with `enum LockMode { RequestedFirst, ResolveTwice }`, which Task 5 extends with a write mode.

- [ ] **Step 1:** Lower every expected count by 2 (the second resolve, the settings read). Add `a_batch_crossing_a_link_takes_the_old_path`:
  - a put through `/l -> /a.md` and a plain put in one batch both answer as today, and `/a.md` holds the new body;
  - its statement count equals the count before this task plus the first attempt's statements;
  - one comment line explains the sum.

  Run: the count test fails.
- [ ] **Step 2:** Implement. Ancestors are taken from the requested paths (`FsPath::ancestors`), as `LockItems` takes them from the physical paths.
- [ ] **Step 3:** `query_plans`: add the lock-and-settings statement to the checked statements; `plan_both`'s guard (no sequential scan on a guarded table) is the only assertion. `tenants` is tiny and not guarded, so no index-scan assertion on it.
- [ ] **Step 4:** Tests: `batch::`, `links::`, `concurrency::`, `moves::`; the whole server `it`; `--test query_plans`.
- [ ] **Step 5: Commit** `perf(server): a batch without links locks first and resolves once`.

### Task 5: No savepoint; a failed bulk write falls back in a fresh transaction (server)

**Files:**
- Modify: `crates/mindmount-server/src/store/batch/bulk.rs`:
  - `write_or_fall_back` becomes `write_in_bulk`: no savepoint;
  - a failed write statement returns `BulkWrite::Failed(AppError)` (logged as today's info line) instead of falling back in place.
- Modify: `crates/mindmount-server/src/store/batch/run.rs`:
  - the attempt loop gains `enum WriteMode { Bulk, OneByOne }`;
  - on `Failed`, `TxEnd::RollBack` and a fresh attempt in `OneByOne`, which runs the same checks and then `run_one_by_one` for the items that passed. Those keep their per-item savepoints.
  - Attempt order, at most three: `RequestedFirst/Bulk` → (bulk failed) `RequestedFirst/OneByOne`, or (link crossed) `ResolveTwice/Bulk` → (bulk failed) `ResolveTwice/OneByOne`. A link that appears during a `RequestedFirst/OneByOne` attempt moves it to `ResolveTwice/OneByOne`. Each change of mode happens once, so the loop ends after three attempts; a fourth is an internal error.
  - Decided (review M8): re-running the checks in the fresh attempt may answer one race differently from today. An idempotency key another request recorded meanwhile is now recalled (replayed, or refused as taken) instead of `idempotency key already used` from the old in-place fallback. This matches the single-file route, which recalls first. Accepted; the task report names it.
- Test: `tests/it/batch.rs`

**Interfaces:**
- Consumes: Task 4's `TxEnd`, `with_locked_attempt`, `LockMode`.
- Produces: none for later tasks.

- [ ] **Step 1:** Lower every expected count by 2 (`SAVEPOINT`, `RELEASE`). Expected now: 5 for each shape, against about 13–14 in Task 1. If a shape differs, the report says why. Run: fails.
- [ ] **Step 2:** Implement.
- [ ] **Step 3:** `a_clash_found_late_falls_back_per_item` stays unchanged and green. Add one assertion to it, if it is not already implied: no row of `/kb/plain.md` exists twice, and the `changes` rows of the batch are one per written item.
- [ ] **Step 4:** Tests: `batch::`, `idempotency::`; the whole server `it`.
- [ ] **Step 5: Commit** `perf(server): a batch writes without a savepoint and falls back in a fresh transaction`.

### Task 6: Generic plans for the batch's queries (server)

**Files:**
- Modify: `crates/mindmount-server/src/db.rs` (new `pub async fn tenant_tx_generic_plans(&self, tenant) -> AppResult<Transaction<'static, Postgres>>`: the opening statement of `tenant_tx` plus `SET LOCAL plan_cache_mode = force_generic_plan`, still one round trip; the unit test of `tenant_scope_sql` extended)
- Modify: `crates/mindmount-server/src/store/locking.rs` (`with_locked_attempt` takes `opening: Opening`, `enum Opening { Plain, GenericPlans }`; `with_locked_retry` passes `Plain`)
- Modify: `crates/mindmount-server/src/store/batch/run.rs` (every batch attempt opens with `GenericPlans`)
- Note (review M9): the setting also reaches the foreign-key trigger queries and a JWT caller's `carrier_perms` and `readable_carrier_ids` in the batch's transaction. The permission queries are already checked as generic plans in `query_plans`; Task 9 compares the per-item slope.
- Test: `tests/it/batch.rs`, `tests/query_plans.rs`

- [ ] **Step 1: Failing test** `a_batch_does_not_plan_its_queries_again`: on `counting_role()` with one connection, after the warm-up batch, after a reset, a second batch of each shape plans none of its statements: every row of `pg_stat_statements` for the role has `plans = 0`, leaving out the opening statement's parts (`BEGIN…`, `SELECT set_config…`, `SET LOCAL…`) and `COMMIT` as the count rule does (a simple-protocol `SELECT set_config` is planned on every call). On failure, print the offending rows. Needs `pg_stat_statements.track_planning`. The testkit does not set it: as the admin, `ALTER ROLE <counting role> SET pg_stat_statements.track_planning = on` before the server connects, in this test only. Today: above 0.
- [ ] **Step 2:** Implement.
- [ ] **Step 3:** `query_plans`: run each batch statement (the resolve, the lock-and-settings statement, `BATCH_PREFETCH_SQL`, the insert and update with `RETURNING`, the delete, `record_changes_and_keys`'s statement) as a real generic plan with bound values: in the planner's tenant transaction, `SET LOCAL plan_cache_mode = force_generic_plan`, then `PREPARE p(<types>) AS <sql>` and `EXPLAIN (FORMAT JSON) EXECUTE p(<values>)`. Each uses its index, with no sequential scan on `nodes`, and shows pruning at executor start (`Subplans Removed`). (`EXPLAIN (GENERIC_PLAN)`, which `plan_both` already uses, skips initial pruning since Postgres 16 and lists every partition, so it cannot show pruning.) If `EXECUTE` still cannot show pruning reliably, drop the pruning assertion, keep the index and sequential-scan checks, and say so in the task report.
- [ ] **Step 4:** Tests: `batch::`, `browse::` (listings keep custom plans); the whole server `it`; `--test query_plans`.
- [ ] **Step 5: Commit** `perf(server): a batch plans its queries once per connection`.

### Task 7: `close()` waits for a save on top of a server version (mount)

**Files:**
- Modify: `crates/mindmount-mount/src/core/write/release.rs`:
  - `AfterQueue` gets `Queued { must_match: bool }`, returned when this flush queued the save, or found its content already queued;
  - `Done` stays for "nothing to save", "left to release" and "refused";
  - `must_match` is read under the InodeLock right after queueing;
  - in `flush_write`, `Queued { must_match: true }` runs `let _ = self.send_queue_and_wait().await;` (holding no lock), then `drop(self.lock_inode(ino).await)` as `fsync_write` does (a save the sender handed to its own task keeps its error before it lets go of the file's lock), then returns `Ok(())`. `flush` turns that into the kept error through `with_kept_error`, as today.
- Modify: `crates/mindmount-mount/src/core/group_commit/sender.rs` (new `pub fn carries_if_match(&self, path: &FsPath) -> bool`) and `queue.rs` (new `pub fn carries_if_match(&self, path: &FsPath) -> bool`: the entry queued for `path`, or the one waiting there, has `Condition::IfMatch`)
- Test: `crates/mindmount-mount/tests/it/group_commit.rs`, unit tests in `queue.rs`; e2e `docker/mount-e2e/tests/test_two_mounts.py`

**Interfaces:**
- Consumes: none from earlier tasks (independent of the server tasks).
- Produces: none for later tasks.

- [ ] **Step 1: Failing core tests** in `group_commit.rs`, with `config.group_commit_window = NO_WINDOW_END` unless stated, so only a wait sends the batch:
  - `close_of_an_edit_waits_for_its_batch`:
    - `h.put("/f.txt", "v1")`;
    - open for write without truncate, write, `flush`;
    - right after `flush` returns: 1 `Batch` sent, and the server has the new bytes.
  - `close_of_a_refused_edit_is_estale`:
    - `h.put("/f.txt", "v1")`;
    - open for write (base v1);
    - the second mount writes and settles "theirs";
    - write "mine", then `flush` → `Err(ESTALE)`;
    - the errors log contains `save /f.txt ESTALE`, and the server has `theirs`.
  - `rm_then_create_refused_at_close_is_estale`:
    - `h.put("/f", "old")`, `h.ino("/f")`;
    - the second mount rewrites `/f` and settles;
    - `unlink`, then create `/f`, write, `flush` → `Err(ESTALE)`.
  - `close_of_a_new_file_returns_before_its_save`: create `/n.txt`, write, `flush` → `Ok`; 0 `Batch`; the server lacks it; then `settle` → 1 `Batch`.
  - `a_truncate_left_to_release_still_returns_before_its_save`: `: > f` on a server file (open with `O_TRUNC`, `flush` with no write) → `Ok`, 0 `Batch`.
  - `close_of_an_edit_with_a_lost_answer_returns_ok`:
    - `Harness::behind_proxy_with`, `proxy.set(Mode::DropResponse)` before the `flush` (as `a_lost_answer_is_resent_with_the_same_keys`), then `Mode::Pass` and `settle_after_failures`;
    - `flush` returns `Ok`;
    - after `settle`, the server has the bytes and the errors log has no `ESTALE`.
  - `the_refusal_is_reported_once`:
    - `h.put("/f.txt", "v1")`; open a read handle and two write handles on `/f.txt`, all before the second mount's save;
    - the second mount writes and settles "theirs";
    - write "mine" through the first write handle, `flush` → `Err(ESTALE)`;
    - the read handle's `flush` after that → `Ok` (the kept error was taken once);
    - the second write handle's `flush` → `Err(ESTALE)` (it shares the lost buffer, `ensure_live`, as today);
    - the errors log has exactly one `save /f.txt ESTALE` line.
- [ ] **Step 2:** Unit tests in `queue.rs`:
  - `carries_if_match_for_an_edit_and_for_a_put_after_a_queued_delete` (true);
  - `carries_if_match_is_false_for_a_new_file_and_for_no_entry`.
- [ ] **Step 3:** Run `cargo test -p mindmount-mount --lib group_commit::queue` and `--test it group_commit::close_`, `group_commit::rm_then_create_refused`, `group_commit::a_truncate_left`, `group_commit::the_refusal`: they fail.
- [ ] **Step 4:** Implement.
- [ ] **Step 5:** Run the whole mount `it` binary. Adapt the tests whose premise changed, as the Global Constraints say, and list them in the report. Expected: `a_rejected_put_reaches_the_errors_file_and_the_next_close` (h writes **new** `/f.txt` and `/g.txt`, queued under `NO_WINDOW_END`, then opens the read handles; the second mount creates the same names and settles; then `h.settle()`; every assertion unchanged). Tests that save only new files (`open_writer`, `/in-flight-*`, `/queued-*`, `/next`) should be unaffected; change one only if it fails, and say why.
- [ ] **Step 6: e2e** in `test_two_mounts.py`, `test_a_refused_edit_fails_close`:
  - `put(f"{folder}/f", "v1")`;
  - open `f"{MOUNT_A}{folder}/f"` with `"r+"`, read it;
  - `with open(f"{MOUNT_B}{folder}/f", "w") as g: g.write("theirs")`;
  - in A, `f.seek(0); f.write("mine")`;
  - `f.close()` raises `OSError` with `errno.ESTALE`;
  - `"save {folder}/f ESTALE"` is in `errors_of(MOUNT_A)`;
  - `get(f"{folder}/f")` is `"theirs"`.

  Check `assert_fsync_and_close_are_estale` and its callers: where an edit's close now reports first, change the setup, never the assertion. Run only these tests: `docker/mount-e2e/run.sh -k test_two_mounts` (pytest is narrowed; the script's later shell stages still run, about a minute).
- [ ] **Step 7: Commit** `feat(mount): close of a file saved on top of a server version waits and reports a refused save`.

### Task 8: Docs (mount spec, glossary, README)

**Files:**
- Modify: `docs/specs/2026-10-24-mindmount-mount-design.md`:
  - "When uploads happen": the group-commit bullet and its "Errors" bullet;
  - "Errors and failures" (the section, including its error mapping);
  - "Lost saves": the paragraph "A lost save of a queued file reaches the program later…" now covers new files only; an edit's close reports it;
- Modify: `docs/glossary.md`: "Save" and "Dirty file" say a save may wait in the queue after `close` returns; that now holds only for new files, saves left to release and a close whose wait failed
- Modify: `README.md` "Mount" (one or two lines: `close()` of an edited file waits for its save and fails with `ESTALE` if another mount saved first; new files still return at once)
- Modify: `docs/specs/2026-11-12-speed-fast.md` §5 only if it states that every queued save returns before its save (a one-line pointer to the new rule)

- [ ] **Step 1:** Edit. State the rule, its reason (a program that checks `close` learns of a lost edit), and the limits:
  - a save left to `release` stays silent;
  - a refused delete stays silent;
  - a close whose wait fails on the network (it may be another batch's failure) returns 0, and a later refusal shows only in the errors file;
  - the cost: one batch per such close.
- [ ] **Step 2:** `rg -n "returns before" docs/specs README.md` and fix any sentence that now says otherwise.
- [ ] **Step 3: Commit** `docs(mount): close of an edited file reports a refused save`.

### Task 9: Whole checks and the cloud-like benchmark

- [ ] **Step 1:** One at a time:
  - `cargo fmt --all --check`;
  - `cargo clippy --all-targets -- -D warnings`;
  - the CLI dependency check from AGENTS.md;
  - `cargo test --workspace`;
  - `cargo test -p mindmount-server --test query_plans`;
  - `docker/mount-e2e/run.sh --bench`.

  Expected: all clean or green. Note any rerun of a known flake. Request budgets in `bench.py` may go down. A budget that goes up (closes of edits now send batches earlier) is raised only with a one-line reason beside it.
- [ ] **Step 2:** Alone on the box: `docker/mount-bench/run.sh --profile cloud-like` (background run; wait for its notice). Expected: exit 0 and `target/bench/<UTC time>/report.md`.
- [ ] **Step 3:** `docker/mount-bench/run.sh compare target/bench/20261114T203938Z target/bench/<after>`. A table per step:
  - mount time, ratio, gate (≤ 5× or ≤ 10×, as PR #48);
  - `POST /v1/batch` count and server time, and server time per batch;
  - `GET /v1/stat` and `GET /v1/list` counts.

  Say what `git checkout` and `npm install after the bump` paid for change 2. Fit server time per batch against items per batch, as the investigation did, and compare both the fixed cost and the per-item slope: `force_generic_plan` also gives generic plans to the foreign-key trigger queries (the per-item cost) and to a JWT caller's permission queries in the batch's transaction. No remote-mount run, no local-profile run.
- [ ] **Step 4:** If a fix follows from the run, re-run only what it touches and say so. Nothing else to commit (`target/` is ignored).
