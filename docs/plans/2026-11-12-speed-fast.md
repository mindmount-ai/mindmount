# Speed, make it fast: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Agent work through the mount runs close to local-disk speed: a `POST /v1/batch` of puts and deletes replaces `write-batch`, the mount sends saves and deletes in groups (group commit), the mount asks the server less, and each server request does less work; judged by the cloud-like benchmark profile (5×/10× local disk).

**Architecture:**
- Harness first, so "before" and "after" come from one harness: each timed step ends with `sync <marker>`, `run.sh --profile`, `starting <step>` lines. Then the "before" run on the unchanged product code.
- Server: one round trip to open a tenant transaction; a small `PUT` resolves its path once; the carrier index; the folder move skips unchanged carriers. Then `/v1/batch`: multipart in, JSON out, checks in bulk, writes in bulk under one savepoint, a per-item fallback through the single-file code, one result and one optional key per item.
- Mount: a new kernel-free module `core/group_commit/` holds the queue (merge rules, caps, hides) and the sender task (one batch in flight). `flush`/`release`/`unlink`/exclusive create feed it; `fsync`, rename, append, truncate of a closed file, `rmdir` (when it cannot answer locally) and shutdown send it and wait. Then new-folder "not found" answers and the default rejected names.
- Last: docs, the "after" run in all three profiles, the `.git` default from the measured ratio, one follow-up issue per missed gate.

**Tech Stack:** Rust 2024, axum 0.8 (+ `multipart`), reqwest 0.13 (+ `multipart`), sqlx (Postgres 17), fuser, testcontainers via `mindmount-testkit`, utoipa; bash and node 24 in `docker/mount-bench/`.

**Spec:** `docs/specs/2026-11-12-speed-fast.md` (also issue #47, with its decisions comment). Read it with this plan; section numbers below (§N) refer to it. Repo rules: `AGENTS.md`. Terms: `docs/glossary.md` (batch, group commit and immediate-claim list are already in it). Benchmark harness spec: `docs/specs/2026-11-12-speed-benchmark.md`.

## Global Constraints

- **One build or test run at a time across all agents** (2 vCPU, 7 GB, arm64). Long commands run with `run_in_background` and wait for the completion notice, or `kill -0 <pid>`; never `until ! pgrep -f …`. A benchmark run is alone on the box: no cargo, no other docker work while it runs.
- **Test ladder (AGENTS.md):** filtered tests while building; the whole `it` binary of each changed crate once per task; `cargo test -p mindmount-server --test query_plans` in each task that changes SQL or a migration (Tasks 3, 4, 5, 7); `--test openapi` in Tasks 6 and 8; `cargo test --workspace`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, the CLI dependency check and `docker/mount-e2e/run.sh` once, in Task 17 (and again after Task 18 if it changes code). This is a Linux host: no `linux-check.sh`.
- **TDD:** each behaviour starts with a test that fails on an assertion.
- **No compat code:** `write-batch` is removed, not kept or aliased (route, types, client method, config keys, helpers). No old-behaviour switches.
- **Migrations:** one new file, `migrations/0007_nodes_carrier_index.sql`; never edit `0001`–`0006`.
- **Constants, copied from the spec:** `BATCH_MAX_ITEMS = 1_000`; `BATCH_MAX_BYTES = 64 MiB` (sum of put bodies); `BATCH_OVERHEAD_BYTES = 8 MiB` (the `items` part and part headers on top); `DEFAULT_INLINE_MAX_BYTES = 256 KiB`; mount `group_commit_window_ms = 10` (0 = no window), `immediate_claim_names = ["*.lock"]`, `negative_ttl` 1 s; settle interval 500 ms.
- **Gates (cloud-like):** ≤ 5× local disk for `npm ci`, `npm install after the bump`, `npm install again`, `git clone`, `cold grep -r` (a mount time under 1 s always passes); ≤ 10× for `rm -rf node_modules`, `cp -r node_modules`. Local and remote mount: reported only. A miss does not hold the PR.
- **Status lines:** `queued: <entries>` and `batch in flight: <items or 0>`.
- **Words:** glossary terms or plain English; never item codes. Commits `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage by explicit path; never `git add -A`, never bare `git stash`. Do not push.
- **Mount rules (AGENTS.md):** each mount behaviour change has a core test in `crates/mindmount-mount/tests/it/`, an e2e test in `docker/mount-e2e/tests/` where the kernel path matters, and the mount spec and README "Mount" updated (Task 16). Integration tests are modules of the one `tests/it` binary per crate.
- **Known flake:** "test environment did not start" (testkit start under load): rerun that test alone, note it, go on.

## Review Focus

1. **`rm -rf` of a tree whose files are queued deletes**: `rmdir` must answer locally and never `ENOTEMPTY`; a failed delete must bring the file and its folders back (Task 12).
2. **Delete then create of one name inside one window** (`rm f; echo x > f`, `rm -rf pkg; mkdir pkg`): no false `ESTALE`, no `EEXIST` (Tasks 10, 11).
3. **A rename while a batch is in flight or entries are queued under it**: saves land at the new path only, no deadlock (Task 12).
4. **A server that stays down while the queue is full**: `close` blocks on back-pressure, `fsync` returns `EIO`/`ETIMEDOUT`, unmount gives up at the shutdown deadline and lists unsaved files; nothing spins (Task 11).
5. **A put rejected as `too_large`** after an admin lowered the inline limit: the file still lands, as a single `PUT` (Task 11).

---

## Phase A: harness and "before"

### Task 1: Harness: sync at step end, `--profile`, `starting <step>`

**Files:**
- Modify: `docker/mount-bench/run.sh` (argument parsing in `main`, `usage`, header: profiles measured)
- Modify: `docker/mount-bench/suite/run-suite.sh` (`step`, a marker before the groups, `starting` line)
- Modify: `docker/mount-bench/suite/report.mjs` (`expectedProfiles` reads `header.profiles_measured`; `HEADER_PROFILES` in `REQUIRED_HEADER_VARIABLES`; note "each step ends with a sync"; flag a step whose `settled_seconds` > `seconds` + 0.5)
- Modify: `docker/mount-bench/suite/compare.mjs` (only profiles both runs have)
- Modify: `docker/mount-bench/README.md`

**Interfaces:**
- Produces: `run.sh [--smoke] [--profile <name>]`, `run.sh compare BEFORE AFTER`; `<name>` is one of `node steps.mjs --profiles` or `real-s3` (needs `BENCH_S3_BUCKET`); unknown name: exit 2 and print the list. `results.json` `header.profiles_measured: string[]`.

- [ ] **Step 1:** In `run-suite.sh`, before the first group at a root (local pass root and `/share/fs/<profile>`), create `$BENCH_ROOT/.bench-sync` (empty, untimed). In `step`, print `starting <local disk|profile name> / <group> / <step>` to stdout before timing, and time `CMD…; sync "$BENCH_ROOT/.bench-sync"` as one unit (the exit code is the command's; a failed sync makes the step fail with its own message).
- [ ] **Step 2:** `run.sh`: accept `--smoke` and `--profile <name>` in any order. Check the name before `take_lock`, the build and `up`: read the names from `steps.mjs` with `sed` (the runner image may not exist yet), plus `real-s3`; unknown: exit 2 with the list. With `--profile` the local-disk passes run as today, then only `measure_profile <name>`. `write_header` passes `HEADER_PROFILES` (the profiles this run measured, comma-separated) to `report.mjs header`, which writes `profiles_measured`; without `--profile` it lists every profile measured, as today.
- [ ] **Step 3:** `report.mjs`: one line under the tables, "Each step ends with `sync` on a marker file, so a mount step ends when the server holds its work." Mark a mount step `(work after the sync)` when `settled_seconds - seconds > 0.5`. `compare.mjs`: skip a profile missing on either side and say which.
- [ ] **Step 4:** README: `--profile`, the sync and why, "before and after come from the same harness".
- [ ] **Step 5:** `shellcheck docker/mount-bench/run.sh docker/mount-bench/suite/run-suite.sh` → no findings; `run.sh --profile nope` → exit 2 with the list.
- [ ] **Step 6:** Alone on the box, `docker/mount-bench/run.sh --smoke` → exit 0, every step present, every mount step has a `starting` line, the self-compare shows ratios 1.00×. This is the harness test against the base mount (product code still `15a2eda`): the `sync` of the marker must succeed there. Then `run.sh --smoke --profile local` → exit 0, only the local table, no step reported missing.
- [ ] **Step 7: Commit** `feat(bench): end each step with a sync; run one profile; print each step as it starts`.

### Task 2: The "before" run

No code change. Product code is still `15a2eda`'s.

- [ ] **Step 1:** Alone on the box: `docker/mount-bench/run.sh --profile cloud-like` (background run; wait for its notice). Expected: exit 0, `report.md` with the local-disk medians and the cloud-like table.
- [ ] **Step 2:** Write the run folder (`target/bench/<UTC time>/`) and the cloud-like table into the task log for the PR. Nothing to commit (`target/` is ignored). PR #46's run (`.worktrees/speed-bench/target/bench/20261112T183004Z/`) stays as history and as "before" for local and remote mount.

## Phase B: server, less time per request

### Task 3: Open a tenant transaction in one round trip

**Files:**
- Modify: `crates/mindmount-server/src/db.rs` (`connect`, `tenant_tx`, `tenant_read_tx`; new private `begin_tenant_tx`, `tenant_scope_sql`)
- Modify: `crates/mindmount-server/src/error.rs` only if no "connection lost" check exists (`is_connection_lost(&sqlx::Error) -> bool`)
- Test: `crates/mindmount-server/tests/it/` (the module that covers `db` today, else a new `db.rs` module), unit tests in `db.rs`

**Interfaces:**
- Produces: `Db::tenant_tx` and `Db::tenant_read_tx` keep their signatures. `fn tenant_scope_sql(tenant: TenantId, read_only: bool) -> sqlx::AssertSqlSafe<String>`.

- [ ] **Step 1: Failing tests.** Unit: `tenant_scope_sql(t, true)` equals `BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY; SELECT set_config('mindmount.tenant', '<t>', true)` and `(t, false)` starts with `BEGIN; `. Integration: `a_connection_lost_while_idle_is_replaced_once` (a pool of one connection; terminate exactly that backend with `pg_terminate_backend(<its pid>)`, then a `stat` still answers 200). No production code only for tests: no new event to count round trips.
- [ ] **Step 2:** Run them; they fail.
- [ ] **Step 3:** Implement with `pool.begin_with(tenant_scope_sql(..))`; `connect` keeps `extra_float_digits(None)` and adds `test_before_acquire(false)`; a connection-lost error on the opening statement is retried once on another connection, a second is returned. `scope_to_tenant` stays for tenant creation.
- [ ] **Step 4:** Tests pass; whole server `it`; `query_plans`.
- [ ] **Step 5: Statement counts (diagnostic, by hand, once):** run one `stat` and one small `PUT` against a throwaway testkit Postgres started with `log_statement = all` (or read `pg_stat_statements` if enabled there), before and after this task's change; write the counts per route in the commit message. Tasks 4, 5 and 7 do the same for the routes they change (`PUT`; `DELETE` and move; one batch).
- [ ] **Step 6: Commit** `perf(server): open a tenant transaction in one round trip, no ping before each request`.

### Task 4: A small `PUT` resolves its path once

**Files:**
- Modify: `crates/mindmount-server/src/api/files.rs` (`put_file`, `preflight_write`, `ingest_and_commit`)
- Modify: `crates/mindmount-server/src/store/write.rs` (`commit_write` reads settings and reports "over the tenant's limit")
- Test: `crates/mindmount-server/tests/it/files_put.rs` (or the module holding `PUT` tests today)

**Interfaces:**
- Produces: `commit_write` gains the case "inline body over the tenant's limit" as a distinct outcome (e.g. `WriteOutcome` or an error variant `NeedsBlob`) that the handler answers by uploading and calling `commit_write` again.

- [ ] **Step 1: Guard tests** (they pass before and after the change; Step 5's hand count of statements is the proof that the preflight is gone): `a_small_put_refused_by_access_answers_as_before` (403/404 bodies unchanged), `a_small_put_over_a_lowered_tenant_limit_lands_in_s3` (set the tenant's `inline_max_bytes` to 1 KiB, `PUT` 2 KiB with a length: 201, read back equal, the row has a blob), `a_put_without_length_keeps_its_preflight`.
- [ ] **Step 2:** Run; they pass on today's code.
- [ ] **Step 3:** With `Content-Length` ≤ `limits.tenant_defaults.max_inline_setting`: read the body into memory, `commit_write` reads `settings::effective` inside the locked transaction; within the tenant's limit it stores inline; over it, the transaction rolls back, the handler uploads from memory (`ingest` with the buffered body) and runs `commit_write` again. No S3 call while path locks are held.
- [ ] **Step 4:** Tests pass; whole server `it`; `query_plans`.
- [ ] **Step 5: Commit** `perf(server): a small PUT resolves its path once`.

### Task 5: Carrier index and folder move without unchanged carriers

**Files:**
- Create: `migrations/0007_nodes_carrier_index.sql` (from old commit `40cb0a7`, comment kept, name and number new)
- Modify: `crates/mindmount-server/src/store/moves.rs` (the rebase updates `acl_node_id` only when it changes, as `013bb7b`)
- Test: `crates/mindmount-server/tests/query_plans.rs` (a delete's foreign-key check uses `nodes_carrier`), `tests/it/moves.rs` (a move inside one ACL area leaves `acl_node_id` rows untouched: compare `xmin` or a row count of updated rows)

- [ ] **Step 1:** Failing tests as above. `git show 40cb0a7 013bb7b` on branch `perf/benchmark-report` for reference (crate names there are old).
- [ ] **Step 2:** Run; they fail.
- [ ] **Step 3:** Migration and the `moves.rs` change.
- [ ] **Step 4:** Tests pass; whole server `it`; `query_plans`.
- [ ] **Step 5: Commit** `perf(server): index the ACL-carrier key; skip unchanged carriers in a folder move`.

## Phase C: `POST /v1/batch`

### Task 6: Batch types, route and request checks

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (new types; `WriteBatch*` removed in Task 8)
- Create: `crates/mindmount-proto/src/limits.rs` (constants; re-exported from `lib.rs`)
- Modify: `crates/mindmount-proto/src/wire.rs` (`routes::BATCH = "/v1/batch"`)
- Modify: `crates/mindmount-server/Cargo.toml` (axum feature `multipart`; the `reqwest` dev-dependency gains `multipart`, so the tests can send a batch before `Client::batch` exists)
- Modify: `crates/mindmount-server/src/api/batch.rs` (`batch_handler`), `api/mod.rs` (route, with `.layer(buffered())` like `write-batch` today: the shared buffered-body slot bounds memory and its `503` is the "did not start" answer clients rely on; the `BUFFERED_BODY_CONCURRENCY` comment says 72 MiB), `openapi.rs`
- Create: `crates/mindmount-server/src/store/batch/run.rs` (empty run for now: checks only)
- Test: `crates/mindmount-server/tests/it/batch.rs` (new tests beside the old ones until Task 8)

**Interfaces:**
- Produces (proto):
  - `pub const BATCH_MAX_ITEMS: usize = 1_000; pub const BATCH_MAX_BYTES: usize = 64 * MIB; pub const BATCH_OVERHEAD_BYTES: usize = 8 * MIB; pub const DEFAULT_INLINE_MAX_BYTES: usize = 256 * KIB;`
  - `#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)] pub enum BatchItem { Put(BatchPut), Delete(BatchDelete) }`
  - `pub struct BatchPut { path: FsPath, body: String, if_match: Option<ETag>, if_none_match: Option<String>, key: Option<Uuid>, media_type: Option<String>, metadata: Option<serde_json::Value>, external_key: Option<String> }` (all `pub`, options `skip_serializing_if = "Option::is_none"`)
  - `pub struct BatchDelete { path: FsPath, if_match: Option<ETag>, key: Option<Uuid> }`
  - `pub struct BatchItems { pub items: Vec<BatchItem> }` (the `items` part)
  - `pub struct BatchItemResult { pub status: u16, pub entry: Option<EntryMeta>, pub error: Option<ApiError> }`
  - `pub struct BatchResponse { pub inline_max_bytes: u64, pub items: Vec<BatchItemResult> }`
- Produces (server): `pub async fn batch_handler(State, Mutation(op), Multipart) -> AppResult<Json<BatchResponse>>`; `fn read_batch_request(multipart) -> AppResult<(Vec<BatchItem>, HashMap<String, Bytes>)>`; `fn check_batch_shape(items, bodies) -> AppResult<()>`.

- [ ] **Step 1: Failing tests:** one table-driven test `the_request_shape_is_refused_before_any_work`, a row per case with its status and code: `400 invalid_request` for no `items` part, items not JSON, an empty list, a put without its part, a part no item names, a part name used twice, `if_match` with `if_none_match`, `if_none_match` other than `*`, the same path twice, a path above another item, the root; `413 too_large` for 1,001 items and for bodies adding up to `BATCH_MAX_BYTES + 1`. Separately: `a_token_without_fs_write_is_forbidden` (`403`), and `a_valid_batch_is_accepted` (`200`, one result per item, a put `201` and a delete `204`).
- [ ] **Step 2:** Run; they fail (404 route).
- [ ] **Step 3:** Implement the types, the route (`DefaultBodyLimit` for this route = `BATCH_MAX_BYTES + BATCH_OVERHEAD_BYTES`), the multipart read (`items` first, then parts; part sizes summed while reading, stop at the cap) and `check_batch_shape`. Nesting uses the existing `first_nesting_ancestor`, made `pub(super)` in `store/batch/mod.rs` so `write.rs` keeps using it until Task 8. Until Task 7, the handler runs the shape checks and then each item, in list order, through the single-file locked code (`write_locked` / `delete_file_locked` under its own savepoint, in one transaction); this is the per-item fallback of §4 step 4, which Task 7 keeps and puts behind the bulk run. OpenAPI: request body `multipart/form-data` with an `items` field of `BatchItems` and binary fields; response `BatchResponse`.
- [ ] **Step 4:** Tests pass; `--test openapi`.
- [ ] **Step 5: Commit** `feat(server): POST /v1/batch request format and its checks`.

### Task 7: Batch run: bulk checks, bulk writes, per-item results, keys

**Files:**
- Modify: `crates/mindmount-server/src/store/batch/run.rs`
- Modify: `crates/mindmount-server/src/store/idempotency.rs` (bulk recall and bulk remember for a list of `(key, KeyedOperation, outcome, body)`)
- Modify: `crates/mindmount-server/src/store/locking.rs` or `batch/write.rs`'s `LockBatch` (per-item `FollowFinal`)
- Modify: `crates/mindmount-server/src/api/batch.rs` (per-item concealment)
- Modify: `crates/mindmount-server/src/app.rs` (`answer_for_caller` callable from the handler: `pub(crate)`)
- Test: `crates/mindmount-server/tests/it/batch.rs`, `tests/query_plans.rs`

**Interfaces:**
- Consumes: Task 6 types; `write_locked`, `delete_file_locked`, `remember`, `nodes_below`, `reject_nodes_below`, `record_changes`, `record_snapshots`, `Precondition`.
- Produces: `pub async fn run_batch(state: &AppState, op: &Operation, items: &[BatchItem], bodies: &HashMap<String, Bytes>) -> AppResult<BatchRun>`; `pub struct BatchRun { pub inline_max_bytes: u64, pub results: Vec<Result<ItemDone, AppError>> }`; `pub enum ItemDone { Created(EntryMeta), Replaced(EntryMeta), Deleted }`.

- [ ] **Step 1: Failing tests:**
  - `a_path_outside_the_token_paths_is_its_own_result` (`check_requested_path` per item, as the old handler did, but as that item's error);
  - `puts_and_deletes_in_one_batch` (text and binary bodies; 201/200/204; bytes read back equal);
  - `one_rejected_item_leaves_the_others_written` (one each: `412` precondition, `403`, a folder in the way `409`/`is_a_directory`, `too_large` over the tenant's limit, a delete of a link `400`);
  - `a_hidden_item_answers_not_found` (caller cannot read the carrier: item `404`, no path leak, response has no obstruction);
  - `a_recorded_key_replays_its_item` (send, send again with one new item: first item's result equal, the new one written, one audit row for the first);
  - `a_key_from_a_batch_replays_for_a_single_put` and `a_key_from_a_put_replays_in_a_batch` (same for `DELETE`);
  - `a_clash_found_late_falls_back_per_item` (an external key taken by a concurrent `PUT` between the checks and the write, forced as the old `write-batch` tests force it: that item `409 external_key_conflict`, the others written);
  - `a_batch_stores_the_same_rows_as_a_put` (moved from the `write-batch` test);
  - `each_item_is_its_own_change` (audit ops `create`, `write`, `delete`; snapshots under a snapshot anchor);
  - `the_answer_carries_the_tenant_inline_limit`;
  - `a_batch_touches_no_s3` (no blob rows, no S3 objects after a batch of puts);
  - `query_plans`: the bulk statements use their indexes.
- [ ] **Step 2:** Run; they fail.
- [ ] **Step 3:** Implement §4 "Run" steps 1–5, building the bulk statements from today's `write_locked_batch` and its helpers in `store/batch/write.rs` (not from scratch). Bulk checks give each item `Result<Checked, AppError>`; the bulk writes cover the items still `Ok`; on a statement error roll back the savepoint and loop the remaining items in list order through `write_locked` / `delete_file_locked` + single `remember`, each under its own savepoint, with `op.with_idempotency_key(item.key)` per item (the single-file code reads the key from `op.ctx`). Deletes use `FollowFinal::No`, puts `FollowFinal::Yes`. The handler maps each `Err` through the concealment logic into `BatchItemResult { status, error }`: obstructed items share one read transaction (the logic of `answer_for_caller` / `Access::obstruction_answer`, not one transaction per item); the response never carries an `Obstruction`.
- [ ] **Step 4:** Tests pass; whole server `it`; `query_plans`.
- [ ] **Step 5: Lock count on stock Postgres (decision point).** The testkit Postgres runs stock settings (`max_locks_per_transaction = 64`, default `max_connections`). Measure, with two batches committing at the same moment (two tasks, a barrier before commit, `SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'` read from a third connection): (a) a realistic batch, 1,000 files of the npm fixture's shapes (`node_modules/<pkg>/…`, shared folders); (b) the worst case, 1,000 distinct paths 5 folders deep. Keep it as a test only for (a) fitting twice: `two_npm_like_batches_fit_stock_postgres`. Write both numbers in the commit message and the README "Running the server" (the setting a worst-case batch needs per concurrent writer). **If (a) does not fit twice with room, stop and report to the team lead** with the numbers; do not choose between a smaller `BATCH_MAX_ITEMS` and a documented `max_locks_per_transaction` yourself (owner's call).
- [ ] **Step 6: Commit** `feat(server): POST /v1/batch writes items in bulk, one result and one key per item`.

### Task 8: Remove `write-batch`; client `batch`; move every user

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs`, `wire.rs` (remove `WriteBatch*`, `WRITE_BATCH`)
- Modify: `crates/mindmount-server/src/store/batch/{mod.rs,write.rs}` (remove `write.rs`; keep shared helpers in `run.rs`), `api/batch.rs`, `api/mod.rs`, `openapi.rs`, `config.rs` (remove `write_batch_max_items`, `write_batch_max_bytes`; the default inline limit uses `DEFAULT_INLINE_MAX_BYTES`)
- Modify: `crates/mindmount-client/Cargo.toml` (reqwest `multipart`), `crates/mindmount-client/src/endpoints/batch.rs`, `crates/mindmount-client/src/transport.rs` (a send entry point that rebuilds the request per attempt; comments naming `write_batch`), `crates/mindmount-client/src/config.rs` (comments naming `write-batch`)
- Modify: users: `crates/mindmount-server/tests/{bench.rs,openapi.rs,it/batch.rs,it/errors.rs,it/scopes.rs,it/isolation.rs,it/client.rs,it/concurrency.rs}`, `crates/mindmount-mount/tests/it/{dirs.rs,prefetch.rs}`, `docker/mount-e2e/tests/{conftest.py,bench.py,test_behaviour.py}`, `docker/mount-bench/postgres-profile.conf` (comment), `README.md` (route list, keys, limits, lock count, performance table row; deploy notes: a reverse proxy's body limit must be at least 72 MiB, `BATCH_MAX_BYTES` + `BATCH_OVERHEAD_BYTES`, e.g. nginx `client_max_body_size 72m`), `docs/specs/2026-10-23-mindmount-server-design.md`
- Test: `crates/mindmount-server/tests/it/client.rs`

**Interfaces:**
- Produces (client): `pub struct BatchRequest { pub items: Vec<BatchItem>, pub bodies: Vec<(String, Bytes)> }`; `impl Client { pub async fn batch(&self, request: BatchRequest) -> Result<BatchResponse> }`. Retry: when every item has a key, retried on transient failures like a keyed `PUT` (`Call::queued(Retry::Yes)`); otherwise `Retry::NotStarted`. A multipart body is a stream, so `RequestBuilder::try_clone` gives `None` and today's transport would never retry it: add `Client::send_rebuilt(&self, build: impl Fn() -> RequestBuilder, call: Call) -> Result<Buffered>` in `transport.rs`, which builds a fresh request (a new `multipart::Form` from the cheap-to-clone `Bytes`) for each attempt and otherwise follows the existing retry rules; `batch` uses it.
- Produces (testkit/mount tests): a helper that writes many small files through `Client::batch` replaces `write_batch` in tests. mount-e2e's Python `write_batch` helper becomes `batch_put`, with a multipart encoder from the standard library (`uuid` boundary, `urllib`), chunked by 1,000 items.

- [ ] **Step 1: Failing test** `client_batch_round_trip` (puts and a delete, results in order, `inline_max_bytes` = 262144) and `client_batch_retries_a_keyed_batch_after_a_lost_answer` (behind the test proxy that drops the first answer: both items written once).
- [ ] **Step 2:** Run; fails.
- [ ] **Step 3:** Client method; then remove `write-batch` everywhere and move each user. `bench.rs` measures `batch 1000` and `batch 1000 deep` in place of the `write-batch` rows (README table row renamed).
- [ ] **Step 4:** `grep -rn "write-batch\|write_batch\|WriteBatch\|WRITE_BATCH" crates docker README.md docs/specs/2026-10-23-mindmount-server-design.md docs/specs/2026-10-24-mindmount-mount-design.md` → no output. Whole server `it`, mount `it`, `--test openapi`, CLI dependency check.
- [ ] **Step 5:** Alone on the box, time one 1,000-item batch in the server bench (`cargo test --release -p mindmount-server --test bench -- --ignored --nocapture`, the `batch 1000` rows) and note the p50 in the commit message. The cloud-like time per batch shows in Task 18's server time per route.
- [ ] **Step 6: Commit** `feat!: POST /v1/batch replaces write-batch; client batch`.

## Phase D: mount

### Task 9: The queue: entries, merge rules, caps (pure)

**Files:**
- Create: `crates/mindmount-mount/src/core/group_commit/mod.rs`, `queue.rs`
- Modify: `crates/mindmount-mount/src/config.rs` (`group_commit_window: Duration` default 10 ms, 0 allowed; `immediate_claim_names: NamePatterns` default `["*.lock"]`; both in `MountSettings` TOML as `group_commit_window_ms` and `immediate_claim_names`)
- Modify: `crates/mindmount-mount/src/names.rs` (a reusable glob list type if `RejectedNames` cannot be shared; name it `NamePatterns`)
- Test: unit tests in `queue.rs`; config tests in `config.rs`

**Interfaces:**
- Produces:
  - `pub(crate) enum Condition { None, IfMatch(ETag), MustNotExist }`
  - `pub(crate) enum EntryKind { Put { ino: Ino }, Delete }`
  - `pub(crate) struct Entry { path: FsPath, kind: EntryKind, condition: Condition, first_save: bool, key: Uuid, body_len: u64 }`
  - `pub(crate) struct Queue` with `fn push(&mut self, entry: Entry) -> Pushed` (`Pushed::Queued | Pushed::Dropped` for put-then-delete of a first save), `fn is_full(&self) -> bool` (`BATCH_MAX_ITEMS` entries or `BATCH_MAX_BYTES` of bodies), `fn take_batch(&mut self) -> Vec<Entry>` (in order; stops before an entry whose path is at, above or below one already taken; never more than the caps), `fn hides(&self, path: &FsPath) -> bool`, `fn len(&self) -> usize`, `fn entry_for(&self, path) -> Option<&Entry>`.
- [ ] **Step 1: Failing unit tests**, one per row of the §5 merge table (`delete_then_put_keeps_the_delete_base`, `put_then_delete_keeps_the_put_base`, `first_save_then_delete_drops_both`, `must_not_exist_survives_a_later_put`, `put_then_put_keeps_the_first_condition`), plus `take_batch_stops_before_a_nested_path`, `take_batch_respects_both_caps`, `a_queued_delete_hides_its_path`, `a_window_of_zero_is_accepted` (config), `immediate_claim_names_default_is_lock_files`.
- [ ] **Step 2:** Run (`cargo test -p mindmount-mount --lib group_commit`); they fail.
- [ ] **Step 3:** Implement. The in-flight rule ("takes its condition when the next batch is built") is the sender's job (the put half in Task 10, the delete half in Task 12); `Queue` only stores entries.
- [ ] **Step 4:** Pass. **Step 5: Commit** `feat(mount): the group-commit queue and its merge rules`.

### Task 10: The sender; saves through the queue; waits; status

**Files:**
- Create: `crates/mindmount-mount/src/core/group_commit/sender.rs`
- Modify: `crates/mindmount-mount/src/core/mod.rs` (`Inner.group_commit: GroupCommit`). The sender is started lazily by the first entry, with a one-line doc comment saying why (`MountCore::new` is not async and runs outside a runtime in some tests, where `tokio::spawn` panics), and holds a `Weak<Inner>`: it ends when the core is dropped or at `shutdown`, so the work folder is still removed on drop.
- Modify: `crates/mindmount-mount/src/core/write/release.rs` (`flush`, `fsync`, `release_write`), `write/upload.rs` (share the "apply a save result" code: `after_upload` and the `UploadOutcome` mapping become callable per item), `write/mod.rs` (`truncate_closed_file` waits first; append path waits first)
- Modify: `crates/mindmount-mount/src/remote.rs` (`Remote::batch`, `RequestKind::Batch` labelled `batch`)
- Modify: `crates/mindmount-mount/src/status.rs` (two lines), `crates/mindmount-mount/tests/common/mod.rs` (`settle`), `crates/mindmount-mount/tests/common/proxy.rs` (two new modes: `Hold`, a request held until the mode changes and then forwarded; `Answer(StatusCode)`, a canned status answered without forwarding, after reading the whole request so the client sees the status, not a reset)
- Modify: `crates/mindmount-mount/src/adapter.rs` only if `fsync` of a read handle needs routing (it already reaches `MountCore::fsync`)
- Test: `crates/mindmount-mount/tests/it/group_commit.rs` (new module, added to `main.rs`); existing tests in `write.rs`, `failures.rs`, `append.rs`, `namespace.rs`, `remote.rs` whose `Put` counts change

**Interfaces:**
- Consumes: Task 9 `Queue`; Task 8 `Client::batch`, `BatchResponse`.
- Produces: `impl MountCore { pub async fn send_queue_and_wait(&self) -> Result<(), Errno> }` (public: tests and shutdown use it); `pub(crate) struct GroupCommit` (queue + `Notify`s + in-flight count + known inline limit, starting at `DEFAULT_INLINE_MAX_BYTES`); `Harness::settle(&self)` in `tests/common/mod.rs` = `core.send_queue_and_wait().await.unwrap()`.

- [ ] **Step 1: Failing tests** (`group_commit.rs`):
  - `a_save_while_its_previous_save_is_in_flight_uses_the_new_etag` (hold the first batch with `Hold`, write and close the file again, release: two versions, no `ESTALE`; this is the put half of the in-flight rule of §5 "Merging entries");
  - `the_work_folder_is_removed_when_the_core_drops` (after a save through the queue);
  - `close_returns_before_the_save_and_the_mount_reads_the_buffer` (after `release`, `server_lacks` is true until `settle`; `read` on the mount returns the new bytes);
  - `many_closes_become_one_batch` (20 files closed, `settle`: 1 `Batch`, 0 `Put`);
  - `fsync_sends_the_queue_and_waits` (on a read handle of another file too);
  - `a_large_file_and_an_append_keep_the_direct_path` (one byte over the known limit: 1 `Put`; `>>`: 1 `Append`, and the queue is sent first);
  - `truncate_of_a_closed_file_waits_for_the_queue`;
  - `status_shows_the_queue` (`queued: 3`, `batch in flight: 0` before `settle`).
- [ ] **Step 2:** Run (`cargo test -p mindmount-mount --test it group_commit::`); they fail.
- [ ] **Step 3:** Implement §5 "What enters the queue" (saves only; deletes are Task 12), "The sender", "Waiting", "Holding the file", "Status", and the put half of the in-flight rule (a put whose previous save is in flight takes the in-flight result's ETag as its base when the next batch is built). The sender: wait for the first entry, then `group_commit_window` (skip when 0), `take_batch`, copy each put's buffer under its mount file lock (`buffer().upload_body()` in memory; files are ≤ the inline limit), send with no lock, apply each result under that file's mount file lock only. Every wait (`fsync`, append, truncate) runs with no mount file lock and no pass held.
- [ ] **Step 4:** Update the existing tests whose counts or timing assumed a `Put` per `close`: they call `h.settle().await` before checking the server or a second mount, and count `Batch`. Expect changes in `write.rs`, `failures.rs`, `append.rs`, `namespace.rs`, `remote.rs`, `dirs.rs`, `emptied_folders.rs`, `lookup.rs`, `prefetch.rs`, `read_small.rs`, `read_large.rs`, the separate `write_memory` binary, and status tests that list request kinds (a new `batch` kind). Do not weaken an assertion; change the operation it counts. **This rule applies to every later mount task (11–14).**
- [ ] **Step 5:** Tests pass; whole mount `it`; `cargo test -p mindmount-mount --test write_memory`; `cargo test -p mindmount-mount --lib`.
- [ ] **Step 6: Commit** `feat(mount): group commit: saves go to the server in batches`.

### Task 11: Group commit failures, lost answers, back-pressure, shutdown

**Files:**
- Modify: `crates/mindmount-mount/src/core/group_commit/sender.rs`, `crates/mindmount-mount/src/core/shutdown.rs`, `crates/mindmount-mount/src/core/file_table.rs` (kept error per inode)
- Test: `crates/mindmount-mount/tests/it/group_commit.rs`

**Interfaces:**
- Produces: a per-mount counter `HandleEpoch(u64)`, stamped on each handle at `open`/`create` and on a kept error when it is recorded; `FileTable::keep_error(ino, errno, at: HandleEpoch)`, `FileTable::take_error(ino, opened_at: HandleEpoch) -> Option<Errno>` (returns the error once, only to a handle opened before it).

- [ ] **Step 1: Failing tests** (`group_commit.rs`):
  - `a_rejected_put_reaches_the_errors_file_and_the_next_close` (precondition: the other mount wrote first: `ESTALE` on the next `fsync`, line in `errors`; a handle opened after the failure does not get it);
  - `a_too_large_put_is_sent_alone` (tenant limit lowered to 1 KiB through the admin API, a 2 KiB file: lands, 1 `Batch` + 1 `Put`);
  - `a_lost_answer_is_resent_with_the_same_keys` (behind the test proxy, `DropResponse` once; `fsync` gets `EIO` or `ETIMEDOUT`; the background retry lands each file once: server version 1, one audit row);
  - `a_whole_batch_refused_fails_every_item` (`Answer(400)`: each item `EIO`, an errors line per item, nothing resent);
  - `a_413_names_a_proxy_body_limit` (`Answer(413)`: each errors line contains `the request body is over a limit on the path to the server (a proxy body-size limit?)`);
  - `back_pressure_blocks_close_at_the_cap` (1,000 files queued behind a batch held with `Hold`, then 1,000 more: the next `release` waits until the held batch is let through);
  - `shutdown_sends_the_queue` (queued files are on the server after `shutdown`; with the proxy refusing, they are listed unsaved);
  - `a_lost_answer_whose_sha_differs_takes_the_older_result_as_base` (rule 4 per item: the proxy drops the answer, the file is written again before the retry: the newer bytes land, no `ESTALE`);
  - `a_whole_batch_401_fails_every_item` (`Answer(401)`: each item `EACCES`, as `errno_for` maps a single request's 401, an errors line each).
- [ ] **Step 2:** Run; they fail.
- [ ] **Step 3:** Implement §5 "Back-pressure", "Keys and lost answers", "A whole batch refused" (no fallback path; a `413` line names the proxy body limit), "Failures of one item", "Unmount and shutdown". A transport failure: entries go back to the front of the queue with their keys, waiters get the error, and the sender retries with exponential backoff (100 ms doubling, cap 5 s; named constants). A `flush` that finds the queue full lets go of its mount file lock and pass, waits for room, and starts again.
- [ ] **Step 4:** Existing tests per Task 10 Step 4; whole mount `it`.
- [ ] **Step 5: Commit** `feat(mount): group commit failures, back-pressure and shutdown`.

### Task 12: Deletes through the queue; the queue in the mount's view; lock order

**Files:**
- Modify: `crates/mindmount-mount/src/core/namespace.rs` (`unlink`: path pass, queue the delete, orphan, `Removed` at once; `rmdir`: local answer rule; `mkdir`/`rename` "name is free" checks see hides; `rename`: register root → wait for in-flight batch → send the queue and wait → lock set)
- Modify: `crates/mindmount-mount/src/core/lookup.rs`, `core/dir.rs` (listings leave hidden names out), `core/mod.rs` (`fetch_meta` answers absent for a hidden path without a request)
- Modify: `crates/mindmount-mount/src/core/rename_gate.rs` (if the drain needs a hook)
- Modify: `crates/mindmount-mount/src/core/group_commit/sender.rs` (deletes; in-flight condition rule; failed delete ends the hide and drops the path's record; folders hidden by `rmdir` come back with it)
- Test: `crates/mindmount-mount/tests/it/group_commit.rs`, `namespace.rs`, `emptied_folders.rs`

**Interfaces:**
- Consumes: Task 9, Task 10.
- Produces: `GroupCommit::hides(&self, path: &FsPath) -> bool` used by `fetch_meta` and listings; `GroupCommit::hide_folder(path)` for `rmdir`.

- [ ] **Step 1: Failing tests:**
  - `unlink_sends_nothing_until_the_batch` (10 server files: 0 `Delete`, 0 `Stat` after the first lookups; `settle`: 1 `Batch`; server lacks them);
  - `unlink_of_an_unsent_new_file_sends_nothing` (create, close, unlink, `settle`: 0 requests);
  - `rm_then_create_saves_a_new_version` (`rm f; echo x > f`: no `ESTALE`, server version goes up by one);
  - `rm_dir_then_mkdir_and_write_inside` (`rm a` (a file); `mkdir a`; `echo > a/x`: works, two batches);
  - `rm_r_of_a_server_tree_answers_rmdir_locally` (`opendir`+`unlink`s+`rmdir` of a 3-level tree: 0 requests before `settle`, then the tree is gone on the server; `rmdir` never `ENOTEMPTY`);
  - `a_failed_delete_shows_the_file_and_its_folders_again` (the other mount rewrites a file between `unlink` and `settle`: line in `errors`; `lookup` finds the file and the folders above it);
  - `rmdir_with_no_listing_sends_the_queue_and_waits`;
  - `a_rename_waits_for_the_queue_and_saves_land_at_the_new_path` (queue saves under `/d`, hold the batch answer with the proxy, `rename /d /e`, release: files at `/e` only, no deadlock within the test timeout);
  - `an_unlinked_open_file_is_never_recreated` (open, write, unlink, close: nothing at the path after `settle`).
- [ ] **Step 2:** Run; they fail.
- [ ] **Step 3:** Implement §5 "What enters the queue" (unlink), "Merging entries" (in-flight rule), "The queue in the mount's view", "Lock order". `unlink` takes `pass_for` before its mount file lock.
- [ ] **Step 4:** Tests pass; whole mount `it`.
- [ ] **Step 5: Commit** `feat(mount): deletes through the queue; the queue is what the mount shows`.

### Task 13: Exclusive create through the batch; the immediate-claim list

**Files:**
- Modify: `crates/mindmount-mount/src/core/write/open.rs` (`create`: exclusive create of a name not on `immediate_claim_names` is a local create marked "must not exist"; on the list, today's `create_exclusive`)
- Modify: `crates/mindmount-mount/src/buffer.rs` or the write state (the "must not exist" mark feeds `Condition::MustNotExist`)
- Test: `crates/mindmount-mount/tests/it/group_commit.rs`; `docker/mount-e2e/tests/test_behaviour.py`

- [ ] **Step 1: Failing tests:** core `an_exclusive_create_sends_one_put_in_a_batch` (0 `Put`, 1 `Batch` after `settle`); `an_exclusive_create_lost_to_another_mount_is_estale` (the other mount creates the name between create and `settle`: `ESTALE` on the next `fsync`, an `errors` line naming the exclusive create); `a_lock_file_claims_its_name_at_once` (`x.lock`: 1 `Put` at create, the second mount's exclusive create of it is `EEXIST`); `an_exclusive_create_replies_with_the_times_getattr_reports_later` (the reply's `mtime`/`ctime` equal `getattr`'s before and after the batch lands: pjdfstest's `create` uses `O_EXCL`, AGENTS.md). e2e: `test_two_mounts_race_for_a_lock_file` (two mounts, `O_CREAT|O_EXCL` on `.git/index.lock`-like name: exactly one `EEXIST`).
- [ ] **Step 2:** Run; fail. **Step 3:** Implement §6. **Step 4:** Pass; whole mount `it`.
- [ ] **Step 5: Commit** `feat(mount): exclusive create through the batch; lock files claim at once`.

### Task 14: New folders answer "not found" locally

**Files:**
- Modify: `crates/mindmount-mount/src/core/namespace.rs` (`mkdir` notes the time on the inode), `core/lookup.rs` (the local answer and its shorter kernel cache time), `crates/mindmount-mount/src/inodes.rs` (the note, carried by a rename), `core/dir.rs` (a listing fetch ends it)
- Test: `crates/mindmount-mount/tests/it/lookup.rs`

- [ ] **Step 1: Failing tests:** `lookups_in_a_new_folder_send_no_stat` (`mkdir d`, 50 lookups of new names: 0 `Stat`; `NotFound.cache_for` ≤ `negative_ttl` minus the time since `mkdir`); `the_note_ends_after_negative_ttl` (short config: a lookup after it sends a `Stat`); `a_listing_ends_the_note` (`opendir d` then a lookup: one `Stat`); `a_file_saved_here_is_found` (save in `d`, let the kernel entry expire: found, no false `ENOENT`); `the_note_moves_with_the_folder` (rename `d` to `e` within the time: lookups in `e` send no `Stat`); `mkdir_inside_a_new_folder_sends_no_stat` (`mkdir d; mkdir d/e`: 0 `Stat`).
- [ ] **Step 2:** Run; fail. **Step 3:** Implement §7. **Step 4:** Pass; whole mount `it`.
- [ ] **Step 5: Commit** `perf(mount): a new folder answers "not found" itself for a moment`.

### Task 15: Default rejected names

**Files:**
- Modify: `crates/mindmount-mount/src/names.rs` (`DEFAULT_REJECTED_NAMES` without `node_modules`, `.venv`, `venv`, `target`; `.git` stays until Task 18 decides), tests there
- Modify: `crates/mindmount-mount/tests/it/namespace.rs` (the test that expects `mkdir node_modules` to fail now uses a name still on the list, such as `__pycache__`), `docker/mount-e2e/` tests that expect `EPERM` for those names

- [ ] **Step 1:** Failing unit test `dependency_folders_are_allowed_by_default` (`node_modules`, `.venv`, `venv`, `target` → `Allowed`; `.git`, `__pycache__`, `*.swp` → `Rejected`). **Step 2:** fails. **Step 3:** change the list. **Step 4:** pass; mount `--lib` and the whole mount `it` binary.
- [ ] **Step 5: Commit** `feat(mount): allow node_modules, .venv, venv and target by default`.

## Phase E: docs, e2e, measurement

### Task 16: Docs

**Files:**
- Modify: `docs/specs/2026-10-24-mindmount-mount-design.md`: "Non-goals" (drop "queued writes"), "Configuration" (two settings), "Metadata" (negative answers in new folders; "Times of a pending change" for exclusive create), "Creating", "When uploads happen" (the queue), the request-count table, "Lock order" and the Concurrency model rules 1 and 3 as §5 amends them, "Lost saves" (keys per item, lasting failures), "Folders" (`rmdir` local answer, new folders), "Rejected names", "Status folder", shutdown.
- Modify: `README.md` "Mount" (same points, the two status lines), `docs/glossary.md` (**Save**, **Dirty file**: a save may wait in the queue after `close`).

- [ ] **Step 1:** Write. **Step 2:** `grep -n "queued writes\|only after a real" docs/specs/2026-10-24-mindmount-mount-design.md` → only the new wording. **Step 3: Commit** `docs: group commit, batches and new folders in the mount spec and README`.

### Task 17: Whole checks and mount-e2e

- [ ] **Step 1:** `docker/mount-e2e/tests/`: add `test_sync_of_a_read_handle_sends_the_queue` (write files on mount A, `sync <marker>` on a read-only fd, mount B sees them at once), `test_rm_r_and_recreate` (`rm -r` of a tree, `mkdir` of the same name, write inside), `test_rm_then_write_the_same_name` (`rm f; echo x > f`: no error, mount B reads `x` after `sync`); fix existing tests that read through the API or mount B right after writing on mount A (add a `sync` of a marker on mount A first); update request budgets in `bench.py` (a save is now part of a `batch`). pjdfstest: any change in `known-pjdfstest-failures.txt` gets a reason line; prefer fixing the behaviour.
- [ ] **Step 2:** One at a time: `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; the CLI dependency check (AGENTS.md); `cargo test --workspace`; `docker/mount-e2e/run.sh`. Expected: all clean/green; note any rerun of a known flake.
- [ ] **Step 3: Commit** `test(mount-e2e): group commit on a real mount`.

### Task 18: The "after" run, `.git`, follow-up issues

- [ ] **Step 1:** Alone on the box, one at a time: `run.sh --profile cloud-like`, `run.sh --profile local`, `run.sh --profile remote-mount`.
- [ ] **Step 2:** `run.sh compare <Task 2 run> <cloud-like after run>` → the gated table. For local and remote mount, the "before" is PR #46's run, labelled "history, old harness" (remote mount has 3 steps there).
- [ ] **Step 3:** `.git`: if the cloud-like `git clone` ratio is ≤ 5×, remove `.git` from `DEFAULT_REJECTED_NAMES` (update the Task 15 test and the docs from Task 16); otherwise keep it. When something changed, re-run only what it touches: the `names.rs` unit tests and mount `--lib`, `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, and the e2e tests that check rejected names (`docker/mount-e2e/run.sh -k rejected`, or the file holding them), then commit `feat(mount): allow .git by default`. The PR states the ratio either way.
- [ ] **Step 4:** For each missed gate, draft an issue text (title "Speed: <step> is <ratio>× in the cloud-like profile"; body: requests per route, server time per route, time until the counts settled, what dominates) in the run folder, and list the titles in the PR description. Open them on GitHub only with the go-ahead for the PR, in the same step.
- [ ] **Step 5:** The PR description (template sections) carries the before/after table, the other two profiles, the gate column, and the batch timing from Task 8.
