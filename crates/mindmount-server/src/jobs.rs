//! Background jobs: the history expiry pass and the idempotency-key prune (spec "Background
//! jobs"), and the delete worker (`object_queue::run_delete_pass`). Each job runs on one
//! instance at a time, behind its job lock, and its schedule is the `job_runs` table, shared
//! by every instance.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use sqlx::PgConnection;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use crate::app::AppState;
use crate::config::JobsConfig;
use crate::db::Db;
use crate::error::{AppResult, DbContext, error_chain};
use crate::expiry::{ExpiryPass, run_expiry_pass};
use crate::store::ids::TenantId;
use crate::store::object_queue::run_delete_pass;

/// How often each instance asks whether a job is due. With the schedule shared, a longer
/// check would let a job's period drift by up to one check; a check that loses the lock costs
/// one round trip.
pub const JOB_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// A run in progress gets this long to finish when the server shuts down.
pub const JOBS_STOP_GRACE: Duration = Duration::from_secs(20);
const MAINTENANCE_JOB: &str = "maintenance";
/// Empties the delete queue and queues stale pending uploads (`object_queue`).
const OBJECT_DELETES_JOB: &str = "object_deletes";

/// Transaction-scoped, so it goes with the lock transaction's commit or rollback, and works
/// behind a pooler in transaction mode.
const TRY_JOB_LOCK_SQL: &str =
    "SELECT pg_try_advisory_xact_lock(hashtextextended('mindmount.job:' || $1, 0))";
/// On the database clock, so instances whose clocks differ agree on when a job is due.
const JOB_RECENTLY_FINISHED_SQL: &str =
    "SELECT last_finished_at > now() - make_interval(secs => $2) FROM job_runs WHERE job = $1";
const RECORD_FINISH_SQL: &str = "INSERT INTO job_runs (job, last_finished_at) VALUES ($1, now())
     ON CONFLICT (job) DO UPDATE SET last_finished_at = EXCLUDED.last_finished_at";

pub const PRUNE_IDEMPOTENCY_SQL: &str =
    "DELETE FROM idempotency_keys WHERE tenant_id = $1 AND created_at < $2";

/// `now() - grace` on the database clock, which also stamps `created_at`.
/// Bound as a parameter, never computed inline (row-level security index rule).
pub(crate) async fn database_cutoff(
    conn: &mut PgConnection,
    grace: Duration,
) -> AppResult<DateTime<Utc>> {
    let cutoff = sqlx::query_scalar("SELECT now() - make_interval(secs => $1)")
        .bind(grace.as_secs_f64())
        .fetch_one(conn)
        .await
        .db("database_cutoff")?;
    Ok(cutoff)
}

/// Deletes idempotency results older than `retention`; returns how many.
pub async fn prune_idempotency_keys(
    state: &AppState,
    tenant: TenantId,
    retention: Duration,
) -> AppResult<u64> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let pruned = sqlx::query(PRUNE_IDEMPOTENCY_SQL)
        .bind(tenant)
        .bind(cutoff)
        .execute(&mut *tx)
        .await
        .db("prune_idempotency_keys")?
        .rows_affected();
    tx.commit().await?;
    Ok(pruned)
}

/// A job's run. It owns its `AppState` clone, so it can go into its own task.
pub type JobRun = Arc<dyn Fn(AppState) -> BoxFuture<'static, AppResult<()>> + Send + Sync>;

/// A background job: its run is due once `interval` has passed since its last finish.
#[derive(Clone)]
pub struct Job {
    pub name: String,
    pub interval: Duration,
    pub run: JobRun,
}

/// Why an attempt did or did not run the job, for tests and logs; the loop treats `Busy` and
/// `NotDue` the same (skip).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome {
    /// Another instance holds the job lock.
    Busy,
    /// The job finished less than its interval ago.
    NotDue,
    Finished,
    /// The run failed or panicked, or its finish could not be recorded; the job stays due.
    Failed,
}

/// The jobs `serve` schedules.
pub fn default_jobs(config: &JobsConfig) -> Vec<Job> {
    vec![
        Job {
            name: MAINTENANCE_JOB.to_owned(),
            interval: config.maintenance_interval,
            run: Arc::new(|state| async move { run_maintenance(&state).await }.boxed()),
        },
        Job {
            name: OBJECT_DELETES_JOB.to_owned(),
            interval: config.object_delete_interval,
            run: Arc::new(|state| async move { run_delete_pass(&state).await.map(|_| ()) }.boxed()),
        },
    ]
}

/// Runs `job` if this instance wins its lock and the job is due. The lock is held by a
/// transaction on its own pooled connection for the whole run; the run uses other connections.
///
/// The finish is recorded outside the lock transaction, before it commits: the next instance
/// to win the lock sees it, and a run whose lock connection ended early still records it
/// (spec "Lost lock"). A failed or panicking run rolls back, which frees the lock and leaves
/// the job due. Dropping the attempt aborts the run and drops the lock transaction unrecorded.
///
/// `Err` only when the lock transaction cannot be used: begun, locked or checked.
pub async fn run_if_due(state: &AppState, job: &Job) -> AppResult<JobOutcome> {
    attempt(state, job)
        .instrument(tracing::info_span!("job", job = %job.name))
        .await
}

async fn attempt(state: &AppState, job: &Job) -> AppResult<JobOutcome> {
    let mut lock = state.db.pool().begin().await?;
    let won: bool = sqlx::query_scalar(TRY_JOB_LOCK_SQL)
        .bind(&job.name)
        .fetch_one(&mut *lock)
        .await
        .db("try_job_lock")?;
    if !won {
        lock.rollback().await?;
        return Ok(JobOutcome::Busy);
    }
    let recently_finished: Option<bool> = sqlx::query_scalar(JOB_RECENTLY_FINISHED_SQL)
        .bind(&job.name)
        .bind(job.interval.as_secs_f64())
        .fetch_optional(&mut *lock)
        .await
        .db("job_recently_finished")?;
    if recently_finished == Some(true) {
        lock.rollback().await?;
        return Ok(JobOutcome::NotDue);
    }

    // Its own task, so a panic ends the run, not the loop.
    let span = tracing::Span::current();
    let run = job.run.clone();
    let run_state = state.clone();
    let ran = AbortOnDropHandle::new(tokio::spawn(
        async move { run(run_state).await }.instrument(span),
    ))
    .await;
    match ran {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(error = %error.report(), "the job run failed");
            let _ = lock.rollback().await;
            return Ok(JobOutcome::Failed);
        }
        Err(error) => {
            tracing::error!(%error, "the job run panicked");
            let _ = lock.rollback().await;
            return Ok(JobOutcome::Failed);
        }
    }
    let recorded = sqlx::query(RECORD_FINISH_SQL)
        .bind(&job.name)
        .execute(state.db.pool())
        .await;
    if let Err(error) = recorded {
        tracing::warn!(error = %error_chain(&error), "could not record the job's finish; it stays due");
        let _ = lock.rollback().await;
        return Ok(JobOutcome::Failed);
    }
    if let Err(error) = lock.commit().await {
        tracing::warn!(error = %error_chain(&error), "could not commit the job lock transaction");
    }
    Ok(JobOutcome::Finished)
}

/// Every tenant: history expiry and the idempotency-key prune. One tenant's failure is logged and does not stop the
/// others.
pub async fn run_maintenance(state: &AppState) -> AppResult<()> {
    for tenant in list_tenants(&state.db).await? {
        if let Err(error) = run_for_tenant(state, tenant).await {
            tracing::warn!(error = %error.report(), %tenant, "background jobs failed for a tenant");
        }
    }
    Ok(())
}

/// Every tenant's id. `tenants` has no row-level security: the app role reads all of it.
pub async fn list_tenants(db: &Db) -> AppResult<Vec<TenantId>> {
    let tenants = sqlx::query_scalar("SELECT id FROM tenants")
        .fetch_all(db.pool())
        .await
        .db("list_tenants")?;
    Ok(tenants)
}

/// The tenant's history expiry pass (which also sets its history gauges), then the
/// idempotency-key prune. Both always run: a failed expiry must not leave the keys to grow.
/// Each failure is logged; the first one is returned.
#[tracing::instrument(skip_all, fields(%tenant))]
pub async fn run_for_tenant(state: &AppState, tenant: TenantId) -> AppResult<()> {
    let expiry = run_expiry_pass(state, tenant).await;
    match &expiry {
        Ok(expired) if *expired != ExpiryPass::default() => tracing::info!(
            versions = expired.removed,
            folder_rows = expired.folder_rows,
            "history expiry"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(error = %error.report(), "history expiry failed"),
    }
    let retention = state.config.jobs.idempotency_retention;
    let prune = prune_idempotency_keys(state, tenant, retention).await;
    match &prune {
        Ok(keys) if *keys > 0 => tracing::info!(keys, "background jobs"),
        Ok(_) => {}
        Err(error) => tracing::warn!(error = %error.report(), "idempotency-key prune failed"),
    }
    expiry?;
    prune?;
    Ok(())
}

/// The running job loops, so shutdown can end them.
pub struct JobsHandle {
    stop: watch::Sender<bool>,
    loops: JoinSet<()>,
}

impl JobsHandle {
    /// No new attempt starts once this is called. Runs in progress get `JOBS_STOP_GRACE`
    /// together; the loops still going then are aborted, which aborts their runs and drops
    /// their lock transactions unrecorded, so the jobs stay due for another instance.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        let ended = tokio::time::timeout(JOBS_STOP_GRACE, async {
            while let Some(ended) = self.loops.join_next().await {
                if let Err(error) = ended {
                    tracing::warn!(%error, "a job loop ended abnormally");
                }
            }
        })
        .await;
        if ended.is_err() {
            tracing::warn!("a job run did not finish in time; aborting it");
            self.loops.shutdown().await;
        }
    }
}

/// The job loops, or `None` when jobs are disabled on this instance (the other instances
/// still run them). Only `app::serve` starts them.
pub fn spawn(state: AppState) -> Option<JobsHandle> {
    if !state.config.jobs.enabled {
        return None;
    }
    let jobs = default_jobs(&state.config.jobs);
    Some(spawn_jobs(state, jobs))
}

/// One loop per job, so a long run of one job never delays another.
pub fn spawn_jobs(state: AppState, jobs: Vec<Job>) -> JobsHandle {
    let (stop, stopped) = watch::channel(false);
    let mut loops = JoinSet::new();
    for job in jobs {
        loops.spawn(job_loop(state.clone(), job, stopped.clone()));
    }
    JobsHandle { stop, loops }
}

/// A check that comes while a run is still going waits for it (`MissedTickBehavior::Delay`).
async fn job_loop(state: AppState, job: Job, mut stopped: watch::Receiver<bool>) {
    let mut checks = tokio::time::interval(JOB_CHECK_INTERVAL);
    checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            // The first tick is ready at once; a requested stop must never start an attempt.
            biased;
            _ = stopped.changed() => return,
            _ = checks.tick() => {}
        }
        if let Err(error) = run_if_due(&state, &job).await {
            tracing::warn!(error = %error.report(), job = %job.name, "could not try a job");
        }
    }
}
