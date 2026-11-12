# Several server copies: design

**Status:** design approved by the owner proxy in a brainstorming session, 2026-11-12; not
implemented yet.
**Source:** initiative note `docs/product/initiatives/8-several-server-copies.md` (local, not in
the repository). Code facts are from `main` at `8e36aca`.

## Goal

Run two or more copies of `mindmount serve` behind a load balancer, on one Postgres database and
one bucket. No instance keeps state another instance needs, a settings change reaches every
instance at once, and a background job never runs on two instances at the same time. A load
balancer can tell when an instance is ready for traffic and when it is going away.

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

1. **No readiness check.** `/health` (`app.rs`, `health`) returns `{"status":"ok"}` without
   touching the database, so a load balancer cannot use it to route traffic.
2. **Settings are cached per instance.** `TenantRegistry::settings` keeps each tenant's
   effective settings for 30 s (`SETTINGS_TTL`); `PUT /v1/tenant/settings` drops only the local
   copy (`invalidate_settings`). Another instance uses the old inline limit or retention for up
   to 30 s, the job runner included. Readers: `api/files.rs` (`ingest_limits`),
   `store/batch/write.rs`, `store/edit.rs`, `jobs.rs` (`prune_snapshots`).
3. **The orphan-object sweep is scheduled per instance.** `OrphanSweepSchedule` (`jobs.rs`) is
   in process memory and is decided before the job lock is tried. With N instances the sweep
   runs between 0 and N times per 6 h, and every restart lists the whole bucket again.
4. **The job lock is a session lock** (`pg_try_advisory_lock`, `try_lead`). It is the only
   session-level state the server keeps, and it breaks behind PgBouncer in transaction mode,
   where a session is not one client.
5. **Limits are per instance** (`db_max_connections` 32, `large_upload_concurrency` 32,
   `buffered_body_concurrency` 8). That is right for what they guard, but N × 32 database
   connections can exceed Postgres `max_connections`, and nothing says so.

## Decisions

| # | Decision | Reason |
|---|---|---|
| 1 | Support direct Postgres and PgBouncer 1.21+ in transaction mode (`max_prepared_statements` set). | The only code change is the job lock, which becomes transaction-scoped. That removes the last session state, so one code path serves both setups. sqlx's named prepared statements need PgBouncer 1.21+ with `max_prepared_statements`. |
| 2 | Each background job has its own transaction-scoped advisory lock and a row in a new `job_runs` table, written in the lock's transaction. | Keeps today's advisory-lock pattern and the "never twice" property, and puts the schedule in Postgres, so it is shared and survives restarts. A lease row without a held lock (rejected) lets a long run overlap the next one. A row lock held for the run (rejected) takes a transaction id and holds back vacuum for the whole run. |
| 3 | Both jobs (maintenance and orphan sweep) use the same mechanism, one row each. | No special case for the 5-minute pass. The delete queue of the file-history work will be a third job on the same path. |
| 4 | Remove the tenant settings cache; read the row where it is used, inside a transaction the request already has. | Deleting the mechanism beats tuning it: a change is seen by every instance at once. The read is one primary-key lookup in a transaction that is open anyway. A shorter TTL (rejected) keeps a window; `LISTEN/NOTIFY` (rejected) needs a session connection, which breaks decision 1. |
| 5 | `/health` stays liveness; a new `/ready` checks the database and shutdown. S3 is not checked. | A database outage must not make an orchestrator restart every instance. S3 is shared by every instance, so it cannot pick a better one; failing readiness on it would also stop small files, which live in Postgres. Probing S3 on every check costs a request with no decision behind it. |
| 6 | On shutdown, `/ready` fails first, the instance keeps serving for `shutdown_drain_secs` (default 5), then stops as today. | The load balancer needs one probe interval to stop sending traffic. Probe intervals differ by deployment, so it is a setting. |
| 7 | Limits stay per instance; the README gives the sizing rule. | Each limit guards a resource of one instance (memory, its pool, its S3 parts). A cluster-wide count needs a shared counter and a round trip per request. |
| 8 | No new metrics; every instance is scraped. | Request metrics already add up. Logs and `job_runs.last_finished_at` show which job ran. A job-run counter is a named follow-up (non-goals). |
| 9 | A copy checks for due jobs every 30 s (a constant); job periods are settings named for their job. `jobs.interval_secs` goes. | With a shared schedule, a check every 300 s lets a 300-s period drift up to 600 s. The try-lock makes simultaneous checks cheap (a loser skips after one round trip), so no jitter. Clean break, no alias. |
| 10 | Tests run two instances in the server `it` binary; no mount e2e change and no PgBouncer container. | Every `TestApp` already shares one Postgres and one RustFS, so a second instance costs nothing. The mount cannot tell which instance answers. The transaction-scoped lock and the README cover PgBouncer. |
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

No row-level security: the rows are not tenant data. No seed rows: a job with no row is due.

**Jobs.** A job is data: `Job { name: &'static str, interval: Duration, run: fn(&AppState) ->
future of AppResult<()> }`. `serve` schedules two:

| Job | Runs, per tenant, in order | Period |
|---|---|---|
| `maintenance` | snapshot retention, unreferenced-blob sweep, idempotency-key prune | `jobs.maintenance_interval_secs` (300) |
| `orphan_sweep` | orphan-object sweep | `jobs.orphan_sweep_interval_secs` (21,600) |

The per-tenant functions (`prune_snapshots`, `sweep_unreferenced_blobs`,
`prune_idempotency_keys`, `sweep_orphan_objects`) are unchanged. As today, one tenant's failure
is logged and does not stop the others.

**One attempt** (`run_if_due(state, job)`), every `JOB_CHECK_INTERVAL` (30 s, a named constant)
for each job in turn:

1. Begin a transaction on one pooled connection (the lock connection).
2. `SELECT pg_try_advisory_xact_lock(hashtextextended('mindmount.job:' || $1, 0))`. Not won:
   roll back; another instance is running the job.
3. Won: `SELECT last_finished_at <= now() - make_interval(secs => $2) FROM job_runs WHERE
   job = $1` on the database clock. No row, or `true`: due. Otherwise roll back.
4. Due: run the job. It uses other pooled connections, not the lock connection.
5. The run returned `Ok`: `INSERT INTO job_runs (job, last_finished_at) VALUES ($1,
   clock_timestamp()) ON CONFLICT (job) DO UPDATE SET last_finished_at = EXCLUDED.last_finished_at`,
   then commit. `clock_timestamp()`, not `now()`, because `now()` is the transaction's start.
6. The run returned an error (the tenant list could not be read) or panicked: close the lock
   connection instead of returning it to the pool, as `abandon_lead` does today. The row is
   unchanged, so the job is due again at the next check.

A run counts as finished even when some tenants failed: their errors are logged, and the next
run tries them again. The run itself goes in its own task, as `lead_pass` does today, so a panic
ends the run and not the loop.

**Why the lock transaction is safe to hold.** It takes only an advisory lock until step 5, so it
has no transaction id and holds back no vacuum. In READ COMMITTED it holds no snapshot between
statements. Behind PgBouncer in transaction mode it pins one server connection for the run.
An operator `idle_in_transaction_session_timeout` shorter than a run ends the lock transaction;
the commit at step 5 then fails, the row stays unchanged, and the job runs again at the next
check. Every job is safe to repeat, so this is an accepted limit, stated in the README.

**The two jobs together.** They have separate locks, so two instances may run them at the same
time, as one instance's pass already could. That is safe: the orphan sweep deletes only objects
older than `jobs.orphan_grace_secs` (24 h) that no `blobs` row names, and the unreferenced sweep
deletes rows first and objects after.

**Shutdown.** `JobsHandle::stop` ends the loop between attempts. A run in progress gets
`JOBS_STOP_GRACE` (20 s), then is aborted; its lock connection is dropped, so the transaction
ends without the update and the job stays due for another instance.

**`jobs.enabled = false`** keeps an instance from running jobs; the other instances still run
them.

**Removed:** the session lock (`LEADER_LOCK_KEY`, `try_lead`, `release_lead`, `lead_pass`,
`PassOutcome`), `OrphanSweepSchedule`, `PassPlan`, `run_pass`, and the setting
`jobs.interval_secs` (`ConfigError::ZeroJobInterval` becomes the same check on
`jobs.maintenance_interval_secs`). `run_once` stays as a test helper that runs both jobs' work
once without the schedule. Config files ignore unknown keys today, so an old
`jobs.interval_secs` is simply ignored; there are no installs to warn.

### 2. Tenant settings without a cache

`TenantRegistry` keeps only the tenant-id cache. `SETTINGS_TTL`, the settings map and
`invalidate_settings` go. `AppState::settings(tenant)` becomes `settings::effective(conn, tenant,
defaults)`, a read on a connection the caller passes in:

| Reader | Where it reads |
|---|---|
| `PUT` and append (`api/files.rs`) | in `preflight_write`'s read transaction, which then returns the settings to `ingest_limits` |
| Edit (`store/edit.rs`) | in the edit's write transaction, before the edit is applied |
| Write-batch (`store/batch/write.rs`) | in the batch's write transaction; item validation against the inline limit moves after the read |
| Snapshot retention (`jobs.rs`, `prune_snapshots`) | in its own transaction, once per tenant per run |

So no request gets an extra round trip; each read is a primary-key lookup on `tenants`. The
speed benchmark (`cargo test --release -p mindmount-server --test bench`) is run before and
after, and the PR states both numbers.

### 3. Readiness and shutdown

- **`/health`** is unchanged: liveness. It answers while the process runs.
- **`/ready`** (new, outside `/v1`, unauthenticated, on the API port):
  - `200 {"status":"ready"}` when `SELECT 1` on the pool succeeds within `READY_DB_TIMEOUT`
    (2 s, a constant) and the instance is not shutting down.
  - Otherwise `503 {"status":"not_ready","failed":"database"}` or
    `{"status":"not_ready","failed":"shutting_down"}`. When both apply, it reports
    `shutting_down`, which is checked first and needs no database call.
- **Shutdown.** On SIGTERM or Ctrl-C (`shutdown_signal`), the instance marks itself as shutting
  down (an `AtomicBool` in `AppState`), so `/ready` fails. It keeps serving for
  `shutdown_drain_secs` (new setting, default 5, may be 0), then starts today's graceful stop:
  no new connections, in-flight requests finish, then jobs stop. The README says the drain
  should be longer than the load balancer's probe interval.

`/health` is not in the OpenAPI document today; `/ready` is not either. Both are listed in the
README next to `/metrics`.

### 4. Limits

No code change. Doc comments in `config.rs` and the README say "per instance". The README gives
the rule: N instances × `limits.database.db_max_connections`, plus room for `migrate` and admin
sessions, must stay at or below Postgres `max_connections`; otherwise put PgBouncer in front.
Each instance's job attempts hold one more pooled connection during a run (the lock
connection), taken from the same pool.

### 5. Metrics

No change. Every instance serves its own `/metrics` on `metrics_listen_addr`; the README says to
scrape every instance (Prometheus adds the `instance` label).

### 6. Words and docs

- `docs/glossary.md`: "Leader lock" becomes **Job lock**: "the transaction-scoped advisory lock
  one instance holds while it runs a background job, so a job never runs on two instances at
  once". The "Lock" entry lists "Job lock". (Done in this spec's commit.)
- `README.md`, operations: a "Several instances" item: the same config and JWT issuers on every
  instance; `migrate` once before starting new code; the connection sizing rule; PgBouncer
  1.21+ in transaction mode with `max_prepared_statements`; the
  `idle_in_transaction_session_timeout` limit; `/ready` and `shutdown_drain_secs`; scrape every
  instance. The jobs item and the `MINDMOUNT_JOBS__*` row use the new settings.
- `docs/specs/2026-10-23-mindmount-server-design.md`: "Background jobs" (the job lock and
  `job_runs`), "Server properties" (`/ready`), "Limits" (per instance).
- `jobs.rs` module doc and the "Blob lifecycle" wording that says "leader lock".
- `docs/plans/` and the revision records of older specs are historical record and are not
  rewritten.

## Error handling

| Case | Result |
|---|---|
| Database unreachable | `/ready` 503 `database`; `/health` 200; job attempts fail to begin and are logged; the next check tries again |
| Instance shutting down | `/ready` 503 `shutting_down` for `shutdown_drain_secs`, then the listener closes |
| Job run fails as a whole or panics | Logged; lock connection closed; job due again at the next check |
| Some tenants fail in a run | Logged per tenant; the run counts as finished |
| Lock transaction killed (`idle_in_transaction_session_timeout`, network) | The commit fails and is logged; the job runs again at the next check |
| `jobs.maintenance_interval_secs` or `jobs.orphan_sweep_interval_secs` is 0 | Config error at start, as today |

## Testing

**Unit (no Docker):** config defaults and validation for `jobs.maintenance_interval_secs`,
`jobs.orphan_sweep_interval_secs` and `shutdown_drain_secs`; the `/ready` answer for each state
(ready, database failed, shutting down, both).

**Integration (`mindmount-server` `tests/it`):** a new module `copies.rs` starts two instances
(two `AppState`s and servers over the shared `TestEnv`). Each test uses its own job names, so
tests in the binary do not race on `job_runs`.

- A settings `PUT` on instance A is used by the next write on instance B (the inline limit) and
  by a retention run on B.
- Two instances race `run_if_due` for one due job: the job body runs once, `last_finished_at`
  is set once. A job not due is skipped by both.
- A new `AppState` (a restarted instance) does not run a job that finished within its period.
- A run whose lock connection is closed mid-run leaves the row unchanged; the other instance
  runs the job at its next attempt.
- `/ready` is 200; 503 `database` on an instance whose pool points at an unreachable database;
  503 `shutting_down` after shutdown starts; `/health` is 200 in every case.

`jobs.rs` (existing module): the tests of `lead_pass`, `try_lead` and the session lock move to
the new scheduler (a failed or panicking run leaves the job due; `spawn` returns `None` when
jobs are disabled). `settings.rs` is unchanged and must still pass: on one instance a change
was already seen by the next request.

**Other binaries:** `--test query_plans` (new SQL on `job_runs`; the settings read is a
primary-key lookup); the speed benchmark before and after (decision 4).

**Mount:** behaviour unchanged; no new tests.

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

- Two instances on one database pass `copies.rs`: settings are seen at once, a job runs once
  per period whatever the number of instances, a restart does not re-run a finished job, and
  `/ready` reports each state.
- No code or current doc mentions the leader lock, `jobs.interval_secs` or a settings TTL
  (`docs/plans/` and older specs' revision records excepted).
- The PR states the speed benchmark numbers before and after removing the settings cache.
- `cargo test --workspace` and `--test query_plans` pass.
