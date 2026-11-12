//! Background maintenance: snapshot retention and the two blob sweeps (spec "Blob lifecycle",
//! "Background jobs"). Each job runs on one instance at a time, behind its job lock, and its
//! schedule is the `job_runs` table, shared by every instance.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::TryChunksError;
use futures::{StreamExt, TryStreamExt};
use sqlx::PgConnection;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use crate::app::AppState;
use crate::blobs::{BlobKey, tenant_blob_prefix};
use crate::config::JobsConfig;
use crate::error::{AppResult, DbContext, error_chain};
use crate::store::ids::{Sha256, TenantId};
use crate::store::settings;
use crate::store::sql_count;

const SWEEP_BATCH: usize = 1_000;
const ORPHAN_CHECK_CHUNK: usize = 1_000;
const SECS_PER_DAY: u64 = 86_400;
/// How often each instance asks whether a job is due. With the schedule shared, a longer
/// check would let a job's period drift by up to one check; a check that loses the lock costs
/// one round trip.
pub const JOB_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// A run in progress gets this long to finish when the server shuts down.
pub const JOBS_STOP_GRACE: Duration = Duration::from_secs(20);
const MAINTENANCE_JOB: &str = "maintenance";
const ORPHAN_SWEEP_JOB: &str = "orphan_sweep";

/// Transaction-scoped, so it goes with the lock transaction's commit or rollback, and works
/// behind a pooler in transaction mode.
const TRY_JOB_LOCK_SQL: &str =
    "SELECT pg_try_advisory_xact_lock(hashtextextended('mindmount.job:' || $1, 0))";
/// On the database clock, so instances whose clocks differ agree on when a job is due.
const JOB_RECENTLY_FINISHED_SQL: &str =
    "SELECT last_finished_at > now() - make_interval(secs => $2) FROM job_runs WHERE job = $1";
const RECORD_FINISH_SQL: &str = "INSERT INTO job_runs (job, last_finished_at) VALUES ($1, now())
     ON CONFLICT (job) DO UPDATE SET last_finished_at = EXCLUDED.last_finished_at";

/// Locks candidates without waiting: a row a writer is claiming (`claim_blob`) or restore is
/// touching (`touch_snapshot_blob`) is skipped, not collected.
pub const LOCK_UNREFERENCED_SQL: &str = "SELECT b.sha256 FROM blobs b
     WHERE b.tenant_id = $1 AND b.last_used_at < $2
       AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.blob_sha256 = b.sha256)
       AND NOT EXISTS (SELECT 1 FROM snapshots s WHERE s.tenant_id = $1 AND s.blob_sha256 = b.sha256)
     LIMIT $3
     FOR UPDATE SKIP LOCKED";

/// A fresh statement snapshot re-checks the grace and the references on the locked rows, so a
/// claim or a reference committed between the scan and the lock keeps the blob.
pub const DELETE_LOCKED_SQL: &str = "DELETE FROM blobs b
     WHERE b.tenant_id = $1 AND b.sha256 = ANY($2) AND b.last_used_at < $3
       AND NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.blob_sha256 = b.sha256)
       AND NOT EXISTS (SELECT 1 FROM snapshots s WHERE s.tenant_id = $1 AND s.blob_sha256 = b.sha256)
     RETURNING b.object_key";

/// Keeps the newest `$3` snapshots of every file; older ones go once created before `$2`.
/// The change log is the audit trail and is never pruned.
pub const PRUNE_SNAPSHOTS_SQL: &str = "DELETE FROM snapshots s
     USING (SELECT change_id,
                   row_number() OVER (PARTITION BY node_id ORDER BY change_id DESC) AS newest_first
            FROM snapshots WHERE tenant_id = $1) ranked
     WHERE s.tenant_id = $1 AND s.change_id = ranked.change_id
       AND ranked.newest_first > $3 AND s.created_at < $2";

pub const PRUNE_IDEMPOTENCY_SQL: &str =
    "DELETE FROM idempotency_keys WHERE tenant_id = $1 AND created_at < $2";

/// `now() - grace` on the database clock, which also stamps `last_used_at` and `created_at`.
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

/// Rows first, in one transaction; objects only after the commit. A failed object delete
/// leaves an orphan for `sweep_orphan_objects`.
pub async fn sweep_unreferenced_blobs(
    state: &AppState,
    tenant: TenantId,
    grace: Duration,
) -> AppResult<usize> {
    let mut swept = 0;
    loop {
        let (keys, locked) = delete_unreferenced_batch(state, tenant, grace).await?;
        swept += keys.len();
        for key in keys {
            let key = BlobKey::from_stored(key);
            if let Err(error) = state.blobs.delete(&key).await {
                tracing::warn!(error = %error_chain(&error), key = key.as_str(), "object delete failed; the orphan sweep will retry");
            }
        }
        if locked < SWEEP_BATCH {
            return Ok(swept);
        }
    }
}

/// Returns the deleted rows' object keys and how many rows were locked.
async fn delete_unreferenced_batch(
    state: &AppState,
    tenant: TenantId,
    grace: Duration,
) -> AppResult<(Vec<String>, usize)> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let cutoff = database_cutoff(&mut tx, grace).await?;
    let locked: Vec<Sha256> = sqlx::query_scalar(LOCK_UNREFERENCED_SQL)
        .bind(tenant)
        .bind(cutoff)
        .bind(sql_count(SWEEP_BATCH))
        .fetch_all(&mut *tx)
        .await
        .db("delete_unreferenced_batch")?;
    if locked.is_empty() {
        tx.rollback().await?;
        return Ok((Vec::new(), 0));
    }
    let keys: Vec<String> = sqlx::query_scalar(DELETE_LOCKED_SQL)
        .bind(tenant)
        .bind(&locked)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await
        .db("delete_unreferenced_batch")?;
    tx.commit().await?;
    Ok((keys, locked.len()))
}

/// Objects under the tenant's blob prefix with no `blobs` row: uploads whose write never
/// committed, or objects whose delete failed after their row was swept. Returns how many
/// were deleted; an object whose delete fails is logged and left for the next pass.
///
/// The listing is checked `ORPHAN_CHECK_CHUNK` keys at a time as it arrives, so memory stays
/// bounded. If it fails partway, the keys already received are still checked and swept before
/// the error is returned; the next pass lists from the start again.
pub async fn sweep_orphan_objects(
    state: &AppState,
    tenant: TenantId,
    grace: Duration,
) -> AppResult<usize> {
    let prefix = tenant_blob_prefix(&state.config.blobs.prefix, tenant);
    let older_than = SystemTime::now()
        .checked_sub(grace)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut chunks = state
        .blobs
        .list_older_than(&prefix, older_than)
        .try_chunks(ORPHAN_CHECK_CHUNK);
    let mut deleted = 0;
    while let Some(chunk) = chunks.next().await {
        let (keys, listing_error) = match chunk {
            Ok(keys) => (keys, None),
            Err(TryChunksError(received, error)) => (received, Some(error)),
        };
        match sweep_orphan_chunk(state, tenant, &keys).await {
            Ok(swept) => deleted += swept,
            Err(error) => {
                // Only the check's error is returned, so the listing's (the root cause) is
                // logged here.
                if let Some(listing_error) = &listing_error {
                    tracing::warn!(error = %error_chain(listing_error), %tenant, "the orphan listing failed partway");
                }
                warn_orphan_sweep_stopped(tenant, deleted);
                return Err(error);
            }
        }
        if let Some(error) = listing_error {
            warn_orphan_sweep_stopped(tenant, deleted);
            return Err(error.into());
        }
    }
    Ok(deleted)
}

/// A failed sweep returns only its error; the objects it already deleted are logged here.
fn warn_orphan_sweep_stopped(tenant: TenantId, deleted: usize) {
    tracing::warn!(%tenant, deleted, "the orphan sweep stopped early");
}

/// Deletes the keys in `chunk` that no `blobs` row names; returns how many.
async fn sweep_orphan_chunk(
    state: &AppState,
    tenant: TenantId,
    chunk: &[BlobKey],
) -> AppResult<usize> {
    if chunk.is_empty() {
        return Ok(0);
    }
    let keys: Vec<&str> = chunk.iter().map(BlobKey::as_str).collect();
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let known: Vec<String> = sqlx::query_scalar(
        "SELECT object_key FROM blobs WHERE tenant_id = $1 AND object_key = ANY($2)",
    )
    .bind(tenant)
    .bind(&keys)
    .fetch_all(&mut *tx)
    .await
    .db("sweep_orphan_objects")?;
    tx.rollback().await?;
    // Both sides in canonical form: a listing names keys the way object storage does.
    let known: HashSet<String> = known
        .into_iter()
        .map(|key| BlobKey::from_stored(key).canonical())
        .collect();
    let mut deleted = 0;
    for key in chunk.iter().filter(|key| !known.contains(&key.canonical())) {
        match state.blobs.delete(key).await {
            Ok(()) => deleted += 1,
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), key = key.as_str(), "orphan delete failed; the next pass will retry");
            }
        }
    }
    Ok(deleted)
}

/// `snapshot_retention_days = 0` keeps only the last `snapshot_keep_last` per file.
pub async fn prune_snapshots(state: &AppState, tenant: TenantId) -> AppResult<u64> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let settings =
        settings::effective(&mut tx, tenant, &state.config.limits.tenant_defaults).await?;
    let retention = Duration::from_secs(u64::from(settings.snapshot_retention_days) * SECS_PER_DAY);
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let pruned = sqlx::query(PRUNE_SNAPSHOTS_SQL)
        .bind(tenant)
        .bind(cutoff)
        .bind(i64::from(settings.snapshot_keep_last))
        .execute(&mut *tx)
        .await
        .db("prune_snapshots")?
        .rows_affected();
    tx.commit().await?;
    Ok(pruned)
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
            name: ORPHAN_SWEEP_JOB.to_owned(),
            interval: config.orphan_sweep_interval,
            run: Arc::new(|state| async move { run_orphan_sweep(&state).await }.boxed()),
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

/// Every tenant: snapshot retention, unreferenced-blob sweep, idempotency-key prune. One
/// tenant's failure is logged and does not stop the others.
pub async fn run_maintenance(state: &AppState) -> AppResult<()> {
    for tenant in list_tenants(state).await? {
        if let Err(error) = run_for_tenant(state, tenant).await {
            tracing::warn!(error = %error.report(), %tenant, "background jobs failed for a tenant");
        }
    }
    Ok(())
}

/// Every tenant: the orphan-object sweep. One tenant's failure is logged and does not stop the
/// others.
pub async fn run_orphan_sweep(state: &AppState) -> AppResult<()> {
    for tenant in list_tenants(state).await? {
        if let Err(error) = sweep_orphans_for_tenant(state, tenant).await {
            tracing::warn!(error = %error.report(), %tenant, "the orphan sweep failed for a tenant");
        }
    }
    Ok(())
}

async fn list_tenants(state: &AppState) -> AppResult<Vec<TenantId>> {
    let tenants = sqlx::query_scalar("SELECT id FROM tenants")
        .fetch_all(state.db.pool())
        .await
        .db("list_tenants")?;
    Ok(tenants)
}

/// Pruning runs first, so blobs it frees are collected once their grace period has passed.
#[tracing::instrument(skip_all, fields(%tenant))]
pub async fn run_for_tenant(state: &AppState, tenant: TenantId) -> AppResult<()> {
    let jobs = &state.config.jobs;
    let pruned = prune_snapshots(state, tenant).await?;
    let swept = sweep_unreferenced_blobs(state, tenant, jobs.unreferenced_grace).await?;
    let keys = prune_idempotency_keys(state, tenant, jobs.idempotency_retention).await?;
    if pruned > 0 || swept > 0 || keys > 0 {
        tracing::info!(pruned, swept, keys, "background jobs");
    }
    Ok(())
}

#[tracing::instrument(skip_all, fields(%tenant))]
async fn sweep_orphans_for_tenant(state: &AppState, tenant: TenantId) -> AppResult<()> {
    let orphans = sweep_orphan_objects(state, tenant, state.config.jobs.orphan_grace).await?;
    if orphans > 0 {
        tracing::info!(orphans, "background jobs");
    }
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
