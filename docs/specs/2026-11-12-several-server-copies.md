# Several server copies: design

**Status:** design pre-reviewed by the owner proxy in a brainstorming session, 2026-11-12;
awaiting the owner's review. Not implemented yet.
**Source:** initiative note `docs/product/initiatives/8-several-server-copies.md` (local, not in
the repository). Code facts are from `main` at `8e36aca`.

## Goal

Run two or more copies of `mindmount serve` behind a load balancer, on one Postgres database and
one bucket. No instance keeps state another instance needs, and a settings change reaches every
instance at once. A background job runs on one instance at a time while that instance holds the
job's lock; if the lock is lost early, two runs may overlap, which every job allows (see "Lost
lock"). A
load balancer can tell when an instance is ready for traffic and when it is going away.

This spec says "copies" in plain English; code, settings and docs say "instance", the word they
already use.

## Context

What already works with several instances (`main`):

- **Cross-request state is in Postgres.** Path locks are transaction-scoped advisory locks
  (`store/advisory_locks.rs`, `pg_advisory_xact_lock`), rows are locked with `FOR UPDATE`,
  idempotency keys are a table. Uploads stream within one request. Nothing is written to local
  disk. There are no rate limiters.
- **The tenant scope and the search time budget are transaction-local**
  (`set_config(…, true)` in `db.rs` and `store/budget.rs`).
- **`serve` never runs migrations**; the `migrate` command does, so instances starting together
  do not race.
- **The tenant-id cache** (`TenantRegistry::resolve`, `tenancy.rs`) never expires, but tenants
  are never deleted and creation is race-safe (`ON CONFLICT (external_id) DO NOTHING`), so it
  can never be wrong.
- **JWT keys:** each instance refreshes a JWKS every 600 s (`JWKS_REFRESH`, `auth/jwt.rs`) and
  fetches it again at once, at most every 30 s, when a token names an unknown key id. A key
  rotation heals by itself on every instance. Every instance needs the same issuer
  configuration.
- **Metrics** are counters and histograms only (`telemetry.rs`), so they add up across
  instances.

What breaks:

1. **No readiness check.** `/health` (`app.rs`, `health`) returns
   `{"status":"ok","auth_mode":…}` without touching the database, so a load balancer cannot use
   it to route traffic.
2. **Settings are cached per instance.** `TenantRegistry::settings` keeps each tenant's
   effective settings for 30 s (`SETTINGS_TTL`); `PUT /v1/tenant/settings` drops only the local
   copy (`invalidate_settings`). Another instance uses the old inline limit or retention for up
   to 30 s, the job runner included. Readers: `api/files.rs` (`ingest_limits`),
   `store/batch/write.rs`, `store/edit.rs`, `jobs.rs` (`prune_snapshots`).
3. **The orphan-object sweep is scheduled per instance.** `OrphanSweepSchedule` (`jobs.rs`) is
   in process memory and is decided before the job lock is tried. With N instances the sweep
   runs between 0 and N times per 6 h, and every restart lists the whole bucket again.
4. **The job lock is a session lock** (`pg_try_advisory_lock`, `try_lead`). It is the only
   session-level state the request and job code keeps, and it breaks behind PgBouncer in
   transaction mode, where a session is not one client.
5. **Limits are per instance** (`db_max_connections` 32, `large_upload_concurrency` 32,
   `buffered_body_concurrency` 8). That is right for what they guard, but N × 32 database
   connections can exceed Postgres `max_connections`, and nothing says so.

Two more facts matter for PgBouncer in transaction mode: sqlx sends the startup parameter
`extra_float_digits`, which PgBouncer refuses unless told to ignore it, and `migrate` takes
sqlx's own session advisory lock.

## Decisions

| # | Decision | Reason |
|---|---|---|
| 1 | Support direct Postgres and PgBouncer 1.21+ in transaction mode (`max_prepared_statements` set) for `serve`. `migrate` connects to Postgres directly. | The job lock becomes transaction-scoped and the pool stops sending `extra_float_digits` (Postgres 12+ already prints floats exactly by default), so one code path serves both setups. sqlx's named prepared statements need PgBouncer 1.21+ with `max_prepared_statements`. `migrate` runs once per rollout and uses sqlx's session lock, so it does not need the pooler. The implementation PR records one manual run through PgBouncer. |
| 2 | Each background job has its own transaction-scoped advisory lock and a row in a new `job_runs` table, written while the lock is held. | Keeps today's advisory-lock pattern (Postgres job runners such as GoodJob use advisory locks too) and puts the schedule in Postgres, so it is shared and survives restarts. A lease row without a held lock (rejected) lets a long run overlap the next one. A row lock held for the run (rejected) takes a transaction id and holds back vacuum for the whole run. |
| 3 | Both jobs (maintenance and orphan sweep) use the same mechanism, one row each. | No special case for the 5-minute pass. The delete queue of the file-history work will be a third job on the same path. A job is two values and a function, with no registry or trait. |
| 4 | Remove the tenant settings cache; read the row where it is used, inside a transaction the request already has. | Deleting the mechanism beats tuning it: a change is seen by every instance at once. The read is one primary-key statement in a transaction that is open anyway. A shorter TTL (rejected) keeps a window; `LISTEN/NOTIFY` (rejected) needs a session connection, which breaks decision 1. |
| 5 | `/health` stays liveness; a new `/ready` checks the database and shutdown. S3 is not checked. | Readiness fails only when the instance can serve nothing. Without the database every request fails; without S3 only large-file content fails, while metadata, search and small files (in Postgres) still work. A database outage must not make an orchestrator restart every instance, so liveness does not check it. |
| 6 | On shutdown, `/ready` fails first, the instance keeps serving for `shutdown_drain_secs` (default 5), then stops as today. | The usual Kubernetes pattern: the load balancer needs one probe interval to stop sending traffic. Probe intervals differ by deployment, so it is a setting. |
| 7 | Limits stay per instance; the README gives the sizing rules. | Each limit guards a resource of one instance (memory, its pool, its S3 parts). A cluster-wide count needs a shared counter and a round trip per request. |
| 8 | No new metrics; every instance is scraped. | Request metrics already add up. Logs and `job_runs.last_finished_at` show which job ran. A job-run counter is a named follow-up (non-goals). |
| 9 | Each instance checks for due jobs every 30 s (a constant); job periods are settings named for their job. `jobs.interval_secs` goes. | With a shared schedule, a check every 300 s lets a 300-s period drift up to 600 s. The try-lock makes simultaneous checks cheap (a loser skips after one round trip), so no jitter. Clean break, no alias. |
| 10 | Tests run two instances in the server `it` binary; no mount e2e change and no PgBouncer container. | Every test server already shares one Postgres and one RustFS, so a second instance costs nothing. The mount cannot tell which instance answers. The manual PgBouncer run (decision 1) and the README cover the pooler. |
| 11 | Words: "instance" in code and docs (an industry term); the glossary's "Leader lock" becomes "Job lock". | No rename across the code and no new internal term. There is no leader any more: each job has its own lock. |

## Design

### 1. Job schedule in Postgres

**Schema (new migration, next free number, for example `0005_job_runs.sql`):**

```sql
CREATE TABLE job_runs (
    job              TEXT PRIMARY KEY,
    last_finished_at TIMESTAMPTZ NOT NULL
);
GRANT SELECT, INSERT, UPDATE ON job_runs TO mindmount_app;
```

No row-level security: the rows are not tenant data, and no existing table holds state that is
not a tenant's. No seed rows: a job with no row is due.

**Jobs.** A job is data:

```rust
pub type JobRun = Arc<dyn Fn(AppState) -> BoxFuture<'static, AppResult<()>> + Send + Sync>;
pub struct Job { pub name: &'static str, pub interval: Duration, pub run: JobRun }
```

The run owns its `AppState` clone, so it can go into its own task, and a test can pass a closure
that counts calls or waits on a barrier. `serve` schedules two jobs:

| Job | Runs, per tenant, in order | Period |
|---|---|---|
| `maintenance` | snapshot retention, unreferenced-blob sweep, idempotency-key prune | `jobs.maintenance_interval_secs` (300) |
| `orphan_sweep` | orphan-object sweep | `jobs.orphan_sweep_interval_secs` (21,600) |

The per-tenant functions (`prune_snapshots`, `sweep_unreferenced_blobs`,
`prune_idempotency_keys`, `sweep_orphan_objects`) are unchanged. As today, one tenant's failure
is logged and does not stop the others. A run logs inside a `job` span with the field
`job = <name>`, and each tenant inside it as today (`run_for_tenant`).

**Loops.** `jobs::spawn(state)` starts one loop task per job (`jobs::spawn_jobs(state, jobs)`
takes the list, so tests pass their own). A long orphan sweep never delays maintenance on the
same instance. Each loop calls `run_if_due` every `JOB_CHECK_INTERVAL` (30 s, a named constant);
a check that comes while a run is still going waits for it (`MissedTickBehavior::Delay`, as
today).

**One attempt** (`run_if_due(state, job)`):

1. Begin a transaction on one pooled connection (the lock connection).
2. `SELECT pg_try_advisory_xact_lock(hashtextextended('mindmount.job:' || $1, 0))`. Not won:
   roll back; another instance is running the job.
3. Won: `SELECT last_finished_at <= now() - make_interval(secs => $2) FROM job_runs WHERE
   job = $1` on the database clock. No row, or `true`: due. Otherwise roll back.
4. Due: start the run in its own task (`tokio::spawn`, so a panic ends the run, not the loop).
   It uses other pooled connections, not the lock connection.
5. The run returned `Ok`: record the finish with one statement on the pool, outside the lock
   transaction: `INSERT INTO job_runs (job, last_finished_at) VALUES ($1, now()) ON CONFLICT
   (job) DO UPDATE SET last_finished_at = EXCLUDED.last_finished_at`. Then commit the lock
   transaction, which releases the lock. The finish is recorded before the lock goes, so the
   next instance to take the lock sees it.
6. The run returned an error (the tenant list could not be read) or panicked: log it and roll
   back. The rollback releases the lock; the row is unchanged, so the job is due again at the
   next check.

A run counts as finished even when some tenants failed: their errors are logged, and the next
run tries them again.

**Why the lock transaction is safe to hold.** It takes only an advisory lock and writes nothing,
so it has no transaction id and holds back no vacuum. In READ COMMITTED it holds no snapshot
between statements. Behind PgBouncer in transaction mode it pins one server connection for the
run. The server does not override the operator's timeouts on it.

**Lost lock.** The lock transaction can end before the run does: the connection breaks, or an
operator timeout ends it (`idle_in_transaction_session_timeout`, `transaction_timeout`,
PgBouncer's `idle_transaction_timeout`, a network device that drops idle TCP connections). The
run goes on, and another instance can take the lock at its next check and start the same job, so
two runs may overlap until the first one ends. That is safe: every job is safe to repeat and to
run twice at once (the sweeps lock rows with `SKIP LOCKED`, deletes of rows and objects are
idempotent, the prunes are plain `DELETE`s). The finish is recorded outside the lock
transaction (step 5), so a run longer than such a timeout still records it and the job does not
start again at every check. The README names these timeouts as an accepted limit: set them
longer than the longest job run, or accept the overlap.

**The two jobs together.** They have separate locks, so they may run at the same time, on one
instance or two. That is safe for the reasons above: the orphan sweep deletes only objects older
than `jobs.orphan_grace_secs` (24 h) that no `blobs` row names, and the unreferenced sweep
deletes rows first and objects after.

**Shutdown.** When shutdown starts (section 3), the job loops stop at once: no new attempt
starts during the drain. A run in progress gets `JOBS_STOP_GRACE` (20 s) from then, then is
aborted; its lock transaction is dropped without the update, so the job stays due for another
instance.

**`jobs.enabled = false`** keeps an instance from running jobs; the other instances still run
them.

**Removed:** the session lock (`LEADER_LOCK_KEY`, `try_lead`, `release_lead`, `lead_pass`,
`abandon_lead`, `PassOutcome`), `OrphanSweepSchedule`, `PassPlan`, `run_pass`, and the setting
`jobs.interval_secs`. `ConfigError::ZeroJobInterval` checks `jobs.maintenance_interval_secs`
instead, with a new reason: a zero period would run the job at every check. `run_once` stays as
a test helper that runs both jobs' work once without the schedule. Config files ignore unknown
keys today, so an old `jobs.interval_secs` is simply ignored; there are no installs to warn.

### 2. Tenant settings without a cache

`TenantRegistry` keeps only the tenant-id cache. `SETTINGS_TTL`, the settings map and
`invalidate_settings` go. `AppState::settings(tenant)` becomes `settings::effective(conn, tenant,
defaults)`, a read on a connection the caller passes in (`tenants` has no row-level security, so
a tenant transaction can read it):

| Reader | Where it reads |
|---|---|
| `PUT` (`api/files.rs`) | in `preflight_write`'s read transaction; `preflight_write` returns the `EffectiveSettings` |
| Append (`api/files.rs`) | in `load_for_append`'s read transaction, which returns them with what it loads |
| Both | `ingest_and_commit` takes the settings from its caller; `ingest_limits` no longer reads |
| Edit (`store/edit.rs`) | in the edit's write transaction, before the edit is applied |
| Write-batch (`store/batch/write.rs`) | `validate_items` keeps its checks before any lock, using the ceiling `limits.tenant_defaults.max_inline_text_setting`; the exact check against the tenant's inline limit runs in the batch's write transaction |
| Snapshot retention (`jobs.rs`, `prune_snapshots`) | in its own transaction, once per tenant per run |

So every write runs one more statement, a primary-key lookup on `tenants`, inside a transaction
it opens anyway: no new transaction and no new connection. The speed benchmark
(`cargo test --release -p mindmount-server --test bench -- --ignored --nocapture`) is run before
and after, and the PR states both numbers.

### 3. Readiness and shutdown

- **`/health`** is unchanged: liveness. It answers while the process runs.
- **`/ready`** (new, outside `/v1`, unauthenticated, on the API port):
  - `200 {"status":"ready"}` when the database check passes and the instance is not shutting
    down.
  - Otherwise `503 {"status":"not_ready","failed":"database"}` or
    `{"status":"not_ready","failed":"shutting_down"}`. When both apply, it reports
    `shutting_down`, which is checked first and needs no database call.
  - **The database check** runs `SELECT 1` on a probe pool of one connection
    (`READY_POOL_CONNECTIONS = 1`), separate from the request pool, with
    `tokio::time::timeout(READY_DB_TIMEOUT)` (2 s) around both the acquire and the query. A
    request pool that is fully in use under load therefore does not make every instance
    not-ready at once; the probe still answers whether this instance reaches Postgres.
- **Shutdown trigger.** `serve_on(listener, state, shutdown)` takes the shutdown as a future;
  `serve` passes `shutdown_signal()` (SIGTERM or Ctrl-C), and tests pass their own, so one test
  server can shut down without a signal to the whole test process.
- **Shutdown steps.** When the trigger fires: the instance marks itself as shutting down (an
  `AtomicBool` in `AppState`), so `/ready` fails; the job loops stop (section 1); every response
  carries `Connection: close`, so keep-alive clients (an L4 load balancer, the mount's HTTP
  pool) reconnect, through the load balancer, to another instance. After
  `shutdown_drain_secs` (new top-level setting, env `MINDMOUNT_SHUTDOWN_DRAIN_SECS`, default 5,
  may be 0) today's graceful stop starts: no new connections, in-flight requests finish.
- **Time budget** (README): the drain, plus the longest in-flight request, must fit in the
  orchestrator's grace period (Kubernetes: `terminationGracePeriodSeconds`, 30 s by default). A
  running job's 20 s overlaps the drain, since it starts at the same moment.

`/health` is not in the OpenAPI document today; `/ready` is not either. Both are listed in the
README next to `/metrics`.

### 4. Limits

No code change. Doc comments in `config.rs` and the README say "per instance". The README gives
two sizing rules for N instances:

- **Connections:** N × (`limits.database.db_max_connections` + 1 probe connection), plus room for
  `migrate` and admin sessions, must stay at or below Postgres `max_connections`; otherwise put
  PgBouncer in front. A job run's lock connection comes from the request pool.
- **Lock table:** the existing `max_locks_per_transaction` rule (README, deep write-batches) is
  for the batches running at once across all instances, so its peak grows with N. PgBouncer does
  not change it.

### 5. Metrics

No change. Every instance serves its own `/metrics` on `metrics_listen_addr`; the README says to
scrape every instance (Prometheus adds the `instance` label).

### 6. Pool and PgBouncer

- Every pool (the request pool, the probe pool and the test-only lazy pool) is built from one
  `PgConnectOptions` builder in `db.rs` that sets `extra_float_digits(None)`, so no pool sends
  a startup parameter PgBouncer would refuse. Postgres 12+ already prints floats exactly by default.
- README: `serve` may connect through PgBouncer 1.21+ in transaction mode with
  `max_prepared_statements` set; `migrate` connects to Postgres directly (it takes a session
  advisory lock); PgBouncer's `idle_transaction_timeout` and the Postgres timeouts on idle or
  long transactions belong to the accepted limit in "Lost lock".

### 7. Words and docs

- `docs/glossary.md`: "Leader lock" becomes **Job lock**: "the transaction-scoped advisory lock
  one server instance holds while it runs a background job, so a job runs on one instance at
  a time while the lock holds". The "Lock" entry lists "Job lock" and no longer calls every lock
  short-lived. (Done in this spec's commits.)
- `README.md`, operations: a "Several instances" item: the same config and JWT issuers on every
  instance; `migrate` once, directly, before starting new code; the two sizing rules; PgBouncer;
  `/ready`, `shutdown_drain_secs` and the time budget; scrape every instance. The jobs item
  ("elects the runner") and the `MINDMOUNT_JOBS__*` row use the new settings.
- `docs/specs/2026-10-23-mindmount-server-design.md`: "Background jobs" ("the one instance that
  holds a Postgres advisory lock" becomes the job lock and `job_runs`), "Server properties"
  (`/ready`), "Limits" (per instance).
- `jobs.rs` module and function docs, and the comments in `tests/it/jobs.rs`, that speak of the
  leader lock.
- `docs/plans/` and the revision records of older specs are historical record and are not
  rewritten.

## Error handling

| Case | Result |
|---|---|
| Database unreachable | `/ready` 503 `database`; `/health` 200; job attempts fail to begin and are logged; the next check tries again |
| Request pool fully in use | `/ready` still 200 (separate probe connection) |
| Instance shutting down | `/ready` 503 `shutting_down` and `Connection: close` for `shutdown_drain_secs`, then the listener closes |
| Job run fails as a whole or panics | Logged; the lock transaction rolls back; the job is due again at the next check |
| Some tenants fail in a run | Logged per tenant; the run counts as finished |
| Lock transaction ends before the run (connection lost, operator timeout) | The run goes on and records its finish; another instance may start the same job meanwhile (safe overlap) |
| `jobs.maintenance_interval_secs` or `jobs.orphan_sweep_interval_secs` is 0 | Config error at start, as today |

## Testing

**Unit (no Docker):** config defaults and validation for `jobs.maintenance_interval_secs`,
`jobs.orphan_sweep_interval_secs` and `shutdown_drain_secs` (top-level, and its environment
variable); the `/ready` answer for each state (ready, database failed, shutting down, both).

**Test kit:** `TestServer::spawn_instance(&self)` starts a second instance (its own `AppState`,
pool and listener) on the same `TestEnv` and the **same tenant**, and every test server gets its
own shutdown trigger (`TestServer::shut_down`). An unreachable-database instance is built with a
lazy pool (`Db::connect_lazy`, test use only), since `Db::connect` fails at once on a bad URL.

**Integration (`mindmount-server` `tests/it`):** a new module `instances.rs` with two instances.
Each test uses its own job names (through `spawn_jobs` / `run_if_due`), so tests in the binary do
not race on `job_runs`, and no test runs the real `maintenance` or `orphan_sweep` loop.

- A settings `PUT` on instance A is used by the next write on instance B (the inline limit) and
  by a retention run on B.
- Two instances race `run_if_due` for one due job: the job body runs once, `last_finished_at`
  is set once. A job not due is skipped by both.
- A new instance (a restart) does not run a job that finished within its period.
- A run whose lock connection is killed mid-run (`pg_terminate_backend` from the admin
  connection) still records its finish when it ends, so the job is not due again; while it
  runs, the other instance may take the lock and start the job.
- A run that fails leaves the row unchanged and releases the lock; the other instance runs the
  job at its next attempt.
- `/ready` is 200; 200 while the request pool is fully held; 503 `database` on the
  unreachable-database instance; 503 `shutting_down` after `shut_down`; `/health` is 200 in
  every case. A response during the drain carries `Connection: close`.

`jobs.rs` (existing module): the tests of `lead_pass`, `try_lead` and the session lock move to
the new scheduler (a failed or panicking run leaves the job due and releases the lock; `spawn`
returns `None` when jobs are disabled; stopping the loops ends them). The span test asserts the
`job` span. `settings.rs` is unchanged and must still pass: on one instance a change was already
seen by the next request.

**Other:** the speed benchmark before and after (decision 4). `query_plans` gains nothing (the
settings SQL is unchanged, `job_runs` is a primary-key table of a few rows), so it is not part
of this work. One manual run of the server `it` settings and job tests, or the playground,
through a throwaway PgBouncer container in transaction mode, recorded in the PR (decision 1).

**Mount:** behaviour unchanged; no new tests.

## Open for the owner

The owner proxy marked these as the owner's call. The spec uses the default shown.

- **Drain delay:** a setting, `shutdown_drain_secs` (default), or a fixed constant.
- **Words:** "instance" in code and docs with "Job lock" in the glossary (default), or "copy".
- **Lost lock:** accept a possible overlap and document the timeouts (default), or keep the lock
  with a heartbeat and `SET LOCAL` timeouts of 0 in the lock transaction, which bounds the
  overlap to one check but overrides the operator's timeouts.
- **Probe pool:** `/ready` on its own one-connection pool (default), or on the request pool, so
  an instance with a fully used pool counts as not ready.

## Non-goals

- Cluster-wide limits or rate limits.
- A job metric. Named follow-up: `mindmount_job_runs_total{job, outcome}`, when someone wants to
  alert on job failures.
- `LISTEN/NOTIFY` or any other push between instances.
- S3 in the readiness check.
- A PgBouncer container in the test kit, or a mount e2e run with several servers.
- Leader election for anything other than background jobs.
- The delete queue of the file-history work (it will be a third job on this mechanism).

## Done when

- Two instances on one database pass `instances.rs`: settings are seen at once, a job runs once
  per period whatever the number of instances, a restart does not re-run a finished job, a lost
  lock still records the finish, and `/ready` reports each state.
- No code or current doc mentions the leader lock, `jobs.interval_secs` or a settings TTL
  (`docs/plans/` and older specs' revision records excepted).
- The PR states the speed benchmark numbers before and after removing the settings cache, and
  the manual PgBouncer run.
- `cargo test --workspace` passes.
