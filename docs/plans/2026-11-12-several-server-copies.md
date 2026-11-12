# Several server copies Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let several instances of `mindmount serve` run on one Postgres and one bucket: no
settings cache, a job schedule in Postgres with a transaction-scoped job lock, `/ready` with a
shutdown drain, and a pool that works behind PgBouncer in transaction mode.

**Architecture:**
- Settings are read from `tenants` inside a transaction the request already has; the
  `TenantRegistry` settings cache goes.
- `jobs.rs` becomes a small scheduler: a `Job` is data (name, period, run function); each job has
  one loop per instance that calls `run_if_due` every 30 s; `run_if_due` holds
  `pg_try_advisory_xact_lock` in an open transaction while the run goes, and records the finish in
  `job_runs` before the lock is released.
- `serve_on` takes a `CancellationToken`. When it fires, the instance sets a shutting-down flag
  (`/ready` answers 503, responses carry `Connection: close`), the job loops stop, and after
  `shutdown_drain_secs` axum's graceful stop starts.

**Tech Stack:** Rust 2024, axum, sqlx 0.9 (Postgres 17+, row-level security), tokio,
tokio-util (`CancellationToken`, `AbortOnDropHandle`), figment config, testcontainers through
`mindmount-testkit`.

**Spec:** `docs/specs/2026-11-12-several-server-copies.md` (issue #41). Read it first; this plan
does not repeat its reasons.

## Global Constraints

- Pre-release: no compatibility code, no aliases. `jobs.interval_secs` is removed, not aliased.
- Postgres 17 is the minimum. New schema is a new migration: `migrations/0006_job_runs.sql`.
- Words: "instance" in code, docs, logs and settings; "Job lock" (glossary). Never "leader".
- Names fixed by the spec: table `job_runs (job TEXT PRIMARY KEY, last_finished_at TIMESTAMPTZ
  NOT NULL)`; jobs `maintenance` and `orphan_sweep`; settings `jobs.maintenance_interval_secs`
  (300), `jobs.orphan_sweep_interval_secs` (21,600), top-level `shutdown_drain_secs` (5, may be
  0, env `MINDMOUNT_SHUTDOWN_DRAIN_SECS`); constants `JOB_CHECK_INTERVAL` = 30 s,
  `JOBS_STOP_GRACE` = 20 s (exists); lock key `hashtextextended('mindmount.job:' || name, 0)`.
- `/ready`: `200 {"status":"ready"}`, or `503 {"status":"shutting_down"}`. It reads only the
  shutdown flag. `/health` is unchanged.
- No new metrics. Limits stay per instance.
- Tests: integration tests are modules of `crates/mindmount-server/tests/it/`; the new module is
  `instances.rs`. Each test that touches `job_runs` uses its own job names
  (`format!("test-{}", Uuid::new_v4())`), never `maintenance` or `orphan_sweep`.
- The box has 2 vCPU: one `cargo` command at a time, in the foreground of the worktree only;
  long runs in the background. Test ladder (AGENTS.md): filtered tests while building
  (`cargo test -p mindmount-server --test it <module>::`), the whole server `it` binary once per
  task, `--test query_plans` once (a migration changes), `cargo test --workspace`, fmt, clippy
  `-D warnings`, the mount-feature clippy and `cargo test -p mindmount-cli --features mount`
  before the PR.
- Commits: `type(scope): what changed`, staged by explicit path, ending with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **A request during the drain**: it must still succeed (the instance keeps serving) and carry
   `Connection: close`. Task 4 tests a `PUT` during the drain, not only `/ready`.
2. **A tenant whose settings row is `{}`** (never set): the read returns the operator defaults.
   Task 1 asserts it on a fresh tenant's first write.
3. **A job whose run panics**: the loop keeps going and the next attempt runs the job again.
   Task 2 tests a panicking run followed by a working one on the same instance.
4. **Shutdown while a long run is going**: `stop` returns within `JOBS_STOP_GRACE` and the
   aborted run does not record a finish. Task 3 tests it with a run that never ends.
5. **A write-batch item over the tenant's (lower) inline limit but under the ceiling**: refused
   with the same error and item index as today, after the locks. Task 1 tests it.

---

### Task 0: Baseline speed benchmark

Done by the controller before Task 1, on the unchanged branch:
`cargo test --release -p mindmount-server --test bench -- --ignored --nocapture`, output kept for
the PR (decision 4). No commit.

### Task 1: Tenant settings without a cache

**Files:**
- Modify: `crates/mindmount-server/src/tenancy.rs` (remove the settings map, `SETTINGS_TTL`,
  `settings()`, `invalidate_settings()`; keep `resolve` and `EffectiveSettings`)
- Modify: `crates/mindmount-server/src/store/settings.rs` (add `effective`; `put` no longer
  invalidates)
- Modify: `crates/mindmount-server/src/app.rs` (remove `AppState::settings`)
- Modify: `crates/mindmount-server/src/api/files.rs` (`preflight_write`, `load_for_append`,
  `ingest_and_commit`, `ingest_limits`)
- Modify: `crates/mindmount-server/src/store/edit.rs`, `crates/mindmount-server/src/store/batch/write.rs`,
  `crates/mindmount-server/src/jobs.rs` (`prune_snapshots`)
- Modify: `crates/mindmount-testkit/src/lib.rs` (`TestServer::spawn_instance`)
- Modify: `crates/mindmount-server/tests/common/mod.rs` (`TestApp::spawn_instance`)
- Create: `crates/mindmount-server/tests/it/instances.rs`; register it in `tests/it/main.rs`
- Test: `crates/mindmount-server/tests/it/instances.rs`, `tests/it/batch.rs`

**Interfaces:**
- Produces: `pub async fn effective(conn: &mut PgConnection, tenant: TenantId, defaults:
  &TenantDefaults) -> AppResult<EffectiveSettings>` in `store/settings.rs` (one statement:
  `SELECT settings FROM tenants WHERE id = $1`, decoded, then `EffectiveSettings::from_stored`).
- Produces: `pub async fn spawn_instance(&self) -> TestServer` on `TestServer` — a new
  `AppState` built from a clone of `self.state.config`, its own pool and listener, **the same
  `tenant` string**; and `pub async fn spawn_instance(&self) -> TestApp` on `TestApp` wrapping
  it. Implement by moving the body of `TestServer::spawn_with` into a private
  `async fn start(config: Config, tenant: String) -> TestServer`. Doc comment: not for a server
  from `spawn_jwt` (its public-key file is gone once `spawn_jwt` returns).
- `preflight_write(...) -> AppResult<EffectiveSettings>`; `load_for_append(...) ->
  AppResult<(NodeRow, Stored, EffectiveSettings)>`; `ingest_and_commit` gains a parameter
  `inline_max: usize`; `ingest_limits(state: &AppState, inline_max: usize) -> IngestLimits`
  (no longer async, no database).

- [ ] **Step 1: Write the failing tests** in `instances.rs`:

```rust
#[tokio::test]
async fn a_settings_change_on_one_instance_is_used_by_the_next_write_on_another() {
    let a = TestApp::spawn().await;
    let b = a.spawn_instance().await;
    b.root().put_text("/warm.md", "warm").await; // B reads the settings before the change
    put_settings(&a, json!({ "inline_max_bytes": 16 })).await; // via A
    b.root().put_text("/big.md", &"x".repeat(32)).await;
    assert!(
        common::stored_content(&b, "/big.md").await.in_object_storage,
        "B used A's new inline limit at once"
    );
}

#[tokio::test]
async fn a_retention_change_on_one_instance_is_used_by_a_run_on_another() {
    // anchor with snapshots on, three versions of one file;
    // warm-up: prune_snapshots(&b.state, tenant) once BEFORE the change (prunes 0), so the old
    // cache would hold the defaults; A sets snapshot_keep_last = 1 and
    // snapshot_retention_days = 0; prune_snapshots(&b.state, tenant) prunes 2 at once.
}
```

Use the helpers the existing modules use (`tests/it/settings.rs`, `tests/it/jobs.rs`
retention tests); add small private helpers in `instances.rs` where none exist. In
`tests/it/batch.rs` add:

```rust
#[tokio::test]
async fn an_item_over_the_tenant_inline_limit_is_refused_with_its_index() {
    // tenant inline_max_bytes = 8; write-batch with items ["ok", "x".repeat(9)]
    // -> 413 too_large, item_index 1, message "item content exceeds 8 bytes; use PUT",
    //    and neither file exists afterwards.
}
```

and a check that a fresh tenant's first `PUT` of a 300 KiB text file goes to S3 (the operator
default 256 KiB applies when `settings` is `{}`), unless an existing test already covers it.

- [ ] **Step 2: Run them to see the cross-instance tests fail**

Run: `cargo test -p mindmount-server --test it instances::` (and `batch::an_item_over`)
Expected: the two cross-instance tests FAIL (B uses its cached settings for up to 30 s); the
batch test may already pass (it pins today's behaviour).

- [ ] **Step 3: Implement**
  - `settings::effective` as in Interfaces. `tenants` has no row-level security, so a tenant
    transaction reads it.
  - PUT: `preflight_write` reads the settings in its read transaction and returns them.
  - Append: `load_for_append` does the same.
  - Edit: read inside the `with_locked_retry` closure on `tx`, before `apply_edit`.
  - Write-batch: `validate_items` checks against
    `state.config.limits.tenant_defaults.max_inline_setting` (the ceiling) before any lock;
    `write_locked_batch` reads the settings on its `tx` first and refuses an item whose content
    is longer than `inline_max_bytes` with the existing error (`too_large`, "item content exceeds
    {n} bytes; use PUT", `with_item_index`), before writing anything. Keep one function for the
    message so both checks share it; `{n}` is the limit that check used (the ceiling before the
    locks, the tenant's limit after). Accepted change: an item over the tenant's limit but under
    the ceiling is now reported after the shape checks of the whole batch (a duplicate path at a
    later index wins); the PR says so.
  - Fix the comment of `store::settings::put` ("drops the cached copy").
  - `prune_snapshots`: read on its own `tx`.
  - Delete the cache and `AppState::settings`; `store::settings::put` no longer touches
    `state.tenants`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p mindmount-server --test it instances::` then `... settings::`,
`... batch::`, `... edit::`, `... append::`, `... jobs::retention`
Expected: PASS. Then the whole binary once: `cargo test -p mindmount-server --test it`.

- [ ] **Step 5: Commit**

`refactor(server): read tenant settings in the request's transaction, no cache`

### Task 2: Job schedule in Postgres, `run_if_due` and the job loops

**Files:**
- Create: `migrations/0006_job_runs.sql`
- Modify: `crates/mindmount-server/src/jobs.rs`
- Modify: `crates/mindmount-server/Cargo.toml` (`tokio-util = { workspace = true, features =
  ["rt"] }` for `AbortOnDropHandle`; `CancellationToken` needs no feature)
- Test: `crates/mindmount-server/tests/it/instances.rs`, `tests/it/jobs.rs`, `tests/it/schema.rs`

**Interfaces:**
- Produces in `jobs.rs`:

```rust
pub const JOB_CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub const JOBS_STOP_GRACE: Duration = Duration::from_secs(20); // now pub
pub type JobRun = Arc<dyn Fn(AppState) -> BoxFuture<'static, AppResult<()>> + Send + Sync>;
#[derive(Clone)]
pub struct Job { pub name: String, pub interval: Duration, pub run: JobRun }
/// Why an attempt did or did not run the job, for tests and logs; the loop treats `Busy` and
/// `NotDue` the same (skip).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome { Busy, NotDue, Finished, Failed }
pub async fn run_if_due(state: &AppState, job: &Job) -> AppResult<JobOutcome>;
pub async fn run_maintenance(state: &AppState) -> AppResult<()>;   // every tenant: run_for_tenant
pub async fn run_for_tenant(state: &AppState, tenant: TenantId) -> AppResult<()>; // now pub:
                     // prune snapshots, unreferenced sweep, idempotency prune; logs "background jobs"
pub async fn run_orphan_sweep(state: &AppState) -> AppResult<()>;  // every tenant: orphan sweep
pub fn default_jobs(config: &JobsConfig) -> Vec<Job>;              // "maintenance", "orphan_sweep"
pub fn spawn(state: AppState) -> Option<JobsHandle>;               // None when jobs.enabled is false
pub fn spawn_jobs(state: AppState, jobs: Vec<Job>) -> JobsHandle;
```

  `Job.name` is a `String` (not the spec's `&'static str`) so tests can use unique names; Task 6
  updates the spec text.

  `run_if_due` follows the spec's "One attempt" steps 1–6: begin a transaction on the pool; try
  the lock (not won: roll back, `Busy`); `SELECT last_finished_at > now() - make_interval(secs =>
  $2) FROM job_runs WHERE job = $1` (a row with `true`: roll back, `NotDue`); spawn the run with
  `tokio::spawn` wrapped in `AbortOnDropHandle`, so dropping the attempt aborts the run; `Ok` →
  `RECORD_FINISH_SQL` on the pool (not the lock transaction), then commit the lock transaction
  (a commit error is logged, the outcome is still `Finished`); `RECORD_FINISH_SQL` fails → log,
  roll back, `Failed` (the job stays due; running it again is safe); run `Err` or panic → log,
  roll back (ignore a rollback error), `Failed`. The run goes inside
  `info_span!("job", job = %job.name)`. `Err` is returned only when the transaction or the lock
  query fails. The SQL strings are private `const`s (`TRY_JOB_LOCK_SQL`,
  `JOB_RECENTLY_FINISHED_SQL`, `RECORD_FINISH_SQL`): no other module, test or `query_plans`
  reads them (they are primary-key lookups on a table of a few rows). The orphan sweep isolates tenants like maintenance does (a tenant's error
  is logged, the others go on).

  `default_jobs` uses `config.interval` for `maintenance` in this task (Task 3 renames it) and
  `config.orphan_sweep_interval` for `orphan_sweep`. `spawn_jobs` starts one task per job; each
  loops on `tokio::time::interval(JOB_CHECK_INTERVAL)` with `MissedTickBehavior::Delay` and a
  `watch` stop signal checked before each attempt (biased `select!`, as today); an attempt's
  `Err` is logged as a warning. `JobsHandle::stop(self)`: signal every loop, wait for all with
  one `JOBS_STOP_GRACE` timeout, then abort the ones left (dropping `run_if_due` aborts the run
  task and rolls back the lock transaction).

  Removed: `LEADER_LOCK_KEY`, `try_lead`, `release_lead`, `lead_pass`, `abandon_lead`,
  `PassOutcome`, `PassPlan`, `run_pass`, `run_once`, `OrphanSweepSchedule` and its unit test.

  No test calls `jobs::spawn` with jobs enabled or runs `run_maintenance` / `run_orphan_sweep`
  over every tenant: those touch every tenant in the shared test database and race tests that
  count snapshots or blobs. Tests use `spawn_jobs` / `run_if_due` with their own jobs, and
  `run_for_tenant` for their own tenant.

- [ ] **Step 1: Write the failing tests** in `instances.rs`. `job(name, run)` is a local helper
  building a `Job` with a 1-hour interval. A run that must behave differently on its first call
  branches on a shared call counter (only call 0 waits or fails). `lock_holder_sql` is a local
  constant:
  `SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1 AND ((classid::bigint
  << 32) | objid::bigint) = hashtextextended('mindmount.job:' || $1, 0)`, run on
  `app.state.db.pool()` (the app role may end its own backends).

```rust
#[tokio::test]
async fn two_instances_run_a_due_job_once() {
    // run: counter += 1, then sleep 300 ms. join!(run_if_due(&a.state, &job), run_if_due(&b.state, &job))
    // -> counter == 1; outcomes are one Finished and one of Busy / NotDue;
    //    job_runs has one row for the name.
}
#[tokio::test]
async fn a_job_that_just_finished_is_not_due_on_any_instance() {
    // a runs it once (Finished, counter 1); then a, and b = a.spawn_instance().await (a new
    // AppState, as after a restart) -> NotDue; counter == 1.
}
#[tokio::test]
async fn a_run_whose_lock_connection_is_killed_still_records_its_finish() {
    // call 0 waits on a Notify, later calls return at once.
    // spawn a's run_if_due; wait_until lock_holder_sql returns a pid;
    // SELECT pg_terminate_backend(pid, 5000) (waits for the backend to exit);
    // b's run_if_due -> Finished (the overlap the spec accepts); notify a's run;
    // a's outcome -> Finished; counter == 2; job_runs has the row.
}
#[tokio::test]
async fn a_failed_or_panicking_run_leaves_the_job_due_and_frees_the_lock() {
    // Err and panic take different paths in run_if_due (the run's Err vs the task's JoinError),
    // so both are here, side by side. call 0 returns Err, call 1 panics, later calls Ok.
    // a -> Failed, no row; a -> Failed again, no row; b -> Finished, row present.
}
```

In `jobs.rs` (it): replace `a_failed_or_panicking_pass_gives_up_the_lead` and
`only_one_instance_leads` by nothing (the instances.rs tests cover them); remove
`LEADER_LOCK_TESTS`. Rewrite
`a_job_pass_logs_inside_its_pass_and_tenant_spans` as
`a_job_run_logs_inside_its_job_and_tenant_spans`: a `Job` with a unique name whose run calls
`run_for_tenant(&state, own_tenant)`; the log contains `job{job=`, `run_for_tenant{tenant=` and
`background jobs`. Replace `stopping_the_jobs_loop_ends_it` with
`stopping_the_job_loops_ends_them` (`spawn_jobs` with one quick job of a unique name; `stop()`
returns within 10 s) and `stopping_ends_a_long_run_without_recording_it` (a run that never
ends; once `lock_holder_sql` shows the lock held, `stop()` returns within `JOBS_STOP_GRACE` +
5 s; then `wait_until` another instance's `run_if_due` with a quick run for the same name
returns `Finished`, which shows the lock transaction was dropped). `disabled_jobs_start_nothing`
stays. In `schema.rs` (or wherever grants are tested) add that the app role can `INSERT` and
`UPDATE` `job_runs`.

- [ ] **Step 2: Run to see them fail** (`cargo test -p mindmount-server --test it instances::`):
compile errors (no `run_if_due`).

- [ ] **Step 3: Implement** the migration (`0006_job_runs.sql`: the table from the spec and
  `GRANT SELECT, INSERT, UPDATE ON job_runs TO mindmount_app;`) and `jobs.rs` as in Interfaces.

- [ ] **Step 4: Run the tests**: `instances::`, `jobs::`, `schema::`; then the whole `it`
binary; then `cargo test -p mindmount-server --test query_plans` (new migration; AGENTS.md).
Expected: PASS.

- [ ] **Step 5: Commit** `feat(server): keep the job schedule in Postgres behind a job lock`

### Task 3: Rename the maintenance period and set the connection floor

**Files:**
- Modify: `crates/mindmount-server/src/config.rs` (`JobsConfig`, `ConfigError`, tests)
- Modify: `crates/mindmount-server/src/jobs.rs` (`default_jobs`)

**Interfaces:**
- `JobsConfig.interval` becomes `maintenance_interval` (`#[serde(rename =
  "maintenance_interval_secs")]`, default 300 s). `ConfigError::ZeroJobInterval` message:
  `"jobs.maintenance_interval_secs must be at least 1"`; the doc comment gives the new reason
  (a zero period would run the job at every check).
- New `ConfigError::TooFewConnectionsForJobs`, message `"limits.database.db_max_connections must
  be at least 3 when jobs.enabled is true"`, from `const MIN_DB_CONNECTIONS_WITH_JOBS: u32 = 3`
  with a doc comment giving the reason (each of the two jobs holds one lock connection for its
  whole run, and they can run at the same time; a run needs one more for its queries). Checked
  in `Config::validate` (`config.rs`, after `self.jobs.validate()`), since it spans two
  sections.

- [ ] **Step 1: Write the failing tests** in `config.rs`: `a_zero_maintenance_interval_is_rejected`
  (env `MINDMOUNT_JOBS__MAINTENANCE_INTERVAL_SECS=0`, error contains
  `jobs.maintenance_interval_secs`), replacing `a_zero_job_interval_is_rejected`; update
  `todays_config_keys_still_load` to `maintenance_interval_secs = 7` and
  `config.jobs.maintenance_interval`; `too_few_connections_for_jobs_are_rejected`
  (`MINDMOUNT_LIMITS__DATABASE__DB_MAX_CONNECTIONS=2` with jobs enabled is refused, the error
  names both keys; `2` with `MINDMOUNT_JOBS__ENABLED=false` loads; `3` with jobs enabled loads).
  Check the testkit `test_config` (pool 8, jobs disabled) still validates.
- [ ] **Step 2: Run** `cargo test -p mindmount-server --lib config::`: compile error.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `--lib config::`, then the whole `it` binary. PASS.
- [ ] **Step 5: Commit** `refactor(server): name the maintenance job's period`

### Task 4: `/ready`, the shutdown drain and `Connection: close`

**Files:**
- Modify: `crates/mindmount-server/src/app.rs`, `crates/mindmount-server/src/config.rs`
- Modify: `crates/mindmount-testkit/src/lib.rs` (+ its `Cargo.toml`: tokio-util)
- Modify: `crates/mindmount-server/tests/it/concealment.rs`: `with_counting_authenticator`
  builds a `TestServer` literal and calls `serve_on`; the literal gains a new token and the same
  token goes to `serve_on`
- Modify: `mindmount.example.toml` (it lists the top-level keys: add `shutdown_drain_secs = 5`)
- Test: `crates/mindmount-server/tests/it/instances.rs`, `tests/it/health.rs`, `config.rs` unit

**Interfaces:**
- `Config.shutdown_drain: Duration` (`#[serde(rename = "shutdown_drain_secs", default =
  "default_shutdown_drain", deserialize_with = "duration_from_secs")]`, default 5 s), shown in
  `Debug`. Testkit `test_config()` sets `Duration::ZERO`.
- `AppState.shutting_down: Arc<AtomicBool>`, with `pub fn is_shutting_down(&self) -> bool`.
- `pub async fn serve_on(listener: TcpListener, state: AppState, shutdown: CancellationToken)
  -> anyhow::Result<()>`: graceful-shutdown future = `async move { shutdown.cancelled_owned()
  .await; flag.store(true); sleep(drain).await }` (axum needs a `'static` future and runs it in
  its own task, so the flag is set the moment the token fires; axum keeps accepting connections
  until the future completes).
- `serve(config)`: one `CancellationToken`; a task cancels it on `shutdown_signal()`; another
  task waits on it and stops the jobs (`JobsHandle::stop`), so the job loops stop when the drain
  starts; `serve` awaits that task after `serve_on` returns.
- Route `GET /ready` beside `/health` (same layers): `200 {"status":"ready"}` or
  `503 {"status":"shutting_down"}`.
- A middleware on the whole router (inside `request_id`) adds `connection: close` to every
  response while `is_shutting_down()`.
- Testkit: `TestServer` gains `shutdown: CancellationToken` and `pub fn shut_down(&self)`.

- [ ] **Step 1: Write the failing tests**
  - `instances.rs`:
    - `ready_turns_503_when_shutdown_starts_and_health_stays_200`: `/ready` 200 `ready`;
      `a.server.shut_down()`; `/ready` 503 `{"status":"shutting_down"}` (use
      `common::wait_until` for the flag); `/health` still 200 on A (A is spawned with
      `shutdown_drain = 60 s`, so it still listens; the runtime ends with the test, nothing
      waits for the drain); B's `/ready` stays 200.
    - `a_request_during_the_drain_succeeds_and_closes_the_connection`: A with
      `shutdown_drain = 60 s`; `shut_down`; a `PUT` of a small file answers 201/200 and its
      response has `connection: close`.
  - `config.rs`: `shutdown_drain_secs_defaults_to_5_and_reads_its_env_var`
    (`MINDMOUNT_SHUTDOWN_DRAIN_SECS=0` loads as zero).

- [ ] **Step 2: Run to see them fail** (compile errors / 404 on `/ready`).
- [ ] **Step 3: Implement** as in Interfaces.
- [ ] **Step 4: Run** `instances::`, `health::`, `concealment::`, `--lib config::`, then the
  whole `it` binary. PASS.
- [ ] **Step 5: Commit** `feat(server): /ready and a drain before shutdown`

### Task 5: Pool without `extra_float_digits`

**Files:**
- Modify: `crates/mindmount-server/src/db.rs` (`Db::connect`)
- Test: `crates/mindmount-server/tests/it/health.rs` (next to the role tests)

**Interfaces:** `Db::connect(url, max_connections)` keeps its signature; it parses
`PgConnectOptions::from_str(url)?`, applies `.extra_float_digits(None)`, and uses
`PgPoolOptions::connect_with`.

- [ ] **Step 1: Failing test** `the_pool_sends_no_extra_float_digits`: on `app.state.db`,
  `SHOW extra_float_digits` returns `"1"` (the server default), not `"2"` (sqlx's start-up
  value).
- [ ] **Step 2: Run**, expect FAIL with `"2"`.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `health::`, then the whole `it` binary. PASS.
- [ ] **Step 5: Commit** `fix(server): send no start-up parameter PgBouncer refuses`

### Task 6: Docs

**Files:**
- Modify: `README.md` (operations: the jobs item, a new "Several instances" item, the
  `MINDMOUNT_JOBS__*` and a `MINDMOUNT_SHUTDOWN_DRAIN_SECS` row, `/ready` next to `/health`)
- Modify: `docs/specs/2026-10-23-mindmount-server-design.md` ("Server properties", "Limits",
  "Background jobs")
- Modify: doc comments in `jobs.rs`, `config.rs` ("per instance"), comments in `tests/it/jobs.rs`
- Modify: `docs/specs/2026-11-12-several-server-copies.md`: Status line (implemented, this
  plan); bring it in line with the plan where they differ: `Job.name` is a `String`, `serve_on`
  takes a `CancellationToken`, `run_once` is gone (tests use `run_for_tenant`), `query_plans`
  was run (AGENTS.md requires it after a migration)

Content: exactly the README items of the spec, section 7, and the "Lost lock" accepted limit
(name `idle_in_transaction_session_timeout`, `transaction_timeout`, PgBouncer
`idle_transaction_timeout`: set them longer than the longest job run, or accept the overlap);
the two sizing rules of section 4, plus the floor from Task 3 (with jobs enabled,
`db_max_connections` is at least 3: one lock connection for each of the two jobs, which can run
at the same time, plus one for a run's queries);
PgBouncer 1.21+ transaction mode with
`max_prepared_statements`, `migrate` directly; the time budget of section 3.

- [ ] **Step 1:** `grep -rn -i "jobs\.interval_secs\|INTERVAL_SECS\b\|SETTINGS_TTL\|invalidate_settings\|cached copy\|leader\|elects the runner" README.md
  docs/specs/2026-10-23-mindmount-server-design.md docs/glossary.md mindmount.example.toml crates`
  lists every place (`docs/plans/` and older specs' revision records are history and stay out
  of the check). Check that `MINDMOUNT_JOBS__INTERVAL_SECS` hits only the README row being
  replaced.
- [ ] **Step 2:** Edit them. Re-run the grep: no hits.
- [ ] **Step 3: Commit** `docs: run several server instances`

### Task 7: Verification and the benchmark after

Done by the controller: `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`;
`cargo clippy --locked --workspace --all-targets --features mindmount-cli/mount -- -D
warnings`; `cargo test --workspace`; `cargo test --locked -p mindmount-cli --features mount`;
`cargo test -p mindmount-server --test query_plans`; the speed benchmark again; one manual run
through PgBouncer (throwaway containers with their own compose project: Postgres 17, PgBouncer
1.21+ in transaction mode with `max_prepared_statements = 100`; `mindmount migrate` against
Postgres directly, `mindmount serve` through PgBouncer with `jobs.maintenance_interval_secs`
small; a `PUT`, `GET`, settings `PUT`, write-batch, and a log line that the maintenance job
finished; then `down -v`). Results go in the PR.
