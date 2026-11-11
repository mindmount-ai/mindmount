//! Background maintenance: version retention (`prune_versions`), the delete queue
//! (`object_deletes`) and idempotency key expiry (spec "Background jobs"). Only the instance
//! holding the leader lock runs them. Objects are never deleted by looking for what is
//! unreferenced: a released object is queued in `object_deletes` by the statement that
//! deletes its version, and the queue worker deletes it once due.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::pool::PoolConnection;
use sqlx::{PgConnection, Postgres};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::Instrument;

use crate::app::AppState;
use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext};
use crate::object_deletes::{QueueStats, delete_due_objects, queue_stats, release_stale_uploads};
use crate::store::ids::TenantId;
use crate::store::objects::delete_versions;

/// "agentfs1": the session advisory lock that elects the job runner.
const LEADER_LOCK_KEY: i64 = 0x6167_656E_7466_7331;
const SECS_PER_DAY: u64 = 86_400;
/// A pass in progress gets this long to finish when the server shuts down.
const JOBS_STOP_GRACE: Duration = Duration::from_secs(20);

/// Keeps the newest `$3` superseded versions of every file; older ones go once created
/// before `$4`, their objects queued after the grace `$2`. Only superseded rows are ranked
/// (`versions_kept`), so a current version is never a candidate and the pass reads the kept
/// rows only, not one row per file. The change log is the audit trail and is never pruned.
pub const PRUNE_VERSIONS_SQL: &str = delete_versions!(
    "id IN (SELECT ranked.id FROM (
        SELECT id, created_at,
               row_number() OVER (PARTITION BY node_id ORDER BY change_id DESC) AS newest_first
        FROM versions WHERE tenant_id = $1 AND superseded_at IS NOT NULL) ranked
     WHERE ranked.newest_first > $3 AND ranked.created_at < $4)"
);

pub const PRUNE_IDEMPOTENCY_SQL: &str =
    "DELETE FROM idempotency_keys WHERE tenant_id = $1 AND created_at < $2";

/// The lock is held for as long as the returned connection is.
pub async fn try_lead(db: &Db) -> AppResult<Option<PoolConnection<Postgres>>> {
    let mut conn = db.pool().acquire().await?;
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(LEADER_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .db("try_lead")?;
    Ok(acquired.then_some(conn))
}

/// Session locks survive transaction end. If the unlock fails, the connection is closed
/// instead of going back to the pool still holding the lock.
pub async fn release_lead(mut conn: PoolConnection<Postgres>) -> AppResult<()> {
    let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(LEADER_LOCK_KEY)
        .execute(&mut *conn)
        .await;
    if let Err(error) = unlocked {
        abandon_lead(conn).await;
        return Err(error).db("release_lead");
    }
    Ok(())
}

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

/// Deletes the non-current versions retention no longer keeps; returns how many.
/// `snapshot_retention_days = 0` keeps only the last `snapshot_keep_last` per file.
pub async fn prune_versions(state: &AppState, tenant: TenantId) -> AppResult<u64> {
    let settings = state.settings(tenant).await?;
    let retention = Duration::from_secs(u64::from(settings.snapshot_retention_days) * SECS_PER_DAY);
    let grace = state.config.jobs.object_delete_grace;
    let mut tx = state.db.tenant_tx(tenant).await?;
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let pruned: i64 = sqlx::query_scalar(PRUNE_VERSIONS_SQL)
        .bind(tenant)
        .bind(grace.as_secs_f64())
        .bind(i64::from(settings.snapshot_keep_last))
        .bind(cutoff)
        .fetch_one(&mut *tx)
        .await
        .db("prune_versions")?;
    tx.commit().await?;
    Ok(u64::try_from(pruned).unwrap_or(0))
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

/// One pass: every tenant, every job, then the delete queue gauges, summed over the tenants
/// whose jobs ran. One tenant's failure is logged and does not stop the others.
pub async fn run_once(state: &AppState) -> AppResult<()> {
    let tenants: Vec<TenantId> = sqlx::query_scalar("SELECT id FROM tenants")
        .fetch_all(state.db.pool())
        .await
        .db("list_tenants")?;
    let mut queue = QueueStats::default();
    for tenant in tenants {
        match run_for_tenant(state, tenant).await {
            Ok(stats) => queue = queue.merge(stats),
            Err(error) => {
                tracing::warn!(error = %error.report(), %tenant, "background jobs failed for a tenant");
            }
        }
    }
    queue.publish();
    Ok(())
}

/// Retention runs before the worker so the objects it releases are queued first; the queue's
/// stats are read last, after the worker emptied what it could. The jobs are independent: one
/// failing is logged and the others still run, and the tenant's pass then fails.
#[tracing::instrument(skip_all, fields(%tenant))]
async fn run_for_tenant(state: &AppState, tenant: TenantId) -> AppResult<QueueStats> {
    let jobs = &state.config.jobs;
    let mut outcome = TenantJobs::new(tenant);
    let pruned = outcome
        .check("prune_versions", prune_versions(state, tenant).await)
        .unwrap_or_default();
    let stale_uploads = outcome
        .check(
            "release_stale_uploads",
            release_stale_uploads(state, tenant).await,
        )
        .unwrap_or_default();
    let deletes = outcome
        .check(
            "delete_due_objects",
            delete_due_objects(state, tenant).await,
        )
        .unwrap_or_default();
    let keys = outcome
        .check(
            "prune_idempotency_keys",
            prune_idempotency_keys(state, tenant, jobs.idempotency_retention).await,
        )
        .unwrap_or_default();
    if pruned > 0 || stale_uploads > 0 || deletes.deleted > 0 || deletes.failed > 0 || keys > 0 {
        tracing::info!(
            pruned,
            stale_uploads,
            deleted_objects = deletes.deleted,
            failed_deletes = deletes.failed,
            keys,
            "background jobs"
        );
    }
    let stats = outcome.check("queue_stats", queue_stats(state, tenant).await);
    outcome.finish(stats)
}

/// The jobs of one tenant's pass that failed, each logged when it fails.
struct TenantJobs {
    tenant: TenantId,
    failed: Vec<&'static str>,
}

impl TenantJobs {
    fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            failed: Vec::new(),
        }
    }

    fn check<T>(&mut self, job: &'static str, result: AppResult<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(error = %error.report(), tenant = %self.tenant, job, "a background job failed");
                self.failed.push(job);
                None
            }
        }
    }

    /// `value` when every job succeeded; otherwise an error naming the failed jobs (each
    /// already logged with its cause).
    fn finish<T>(self, value: Option<T>) -> AppResult<T> {
        match value {
            Some(value) if self.failed.is_empty() => Ok(value),
            _ => Err(AppError::internal(format!(
                "background jobs failed: {}",
                self.failed.join(", ")
            ))),
        }
    }
}

/// The running periodic loop, so shutdown can end it between passes.
pub struct JobsHandle {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl JobsHandle {
    /// Ends the loop after the pass in progress (at most `JOBS_STOP_GRACE`), then returns. An
    /// abandoned pass's leader session ends when the process exits, which releases the lock.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let abort = self.task.abort_handle();
        match tokio::time::timeout(JOBS_STOP_GRACE, self.task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "the background jobs loop ended abnormally"),
            Err(_) => {
                tracing::warn!("a background pass did not finish in time; abandoning it");
                abort.abort();
            }
        }
    }
}

/// The periodic loop, or `None` when jobs are disabled. Only `app::serve` starts it. The stop
/// signal is checked between passes only, so a running pass finishes and releases the lock.
pub fn spawn(state: AppState) -> Option<JobsHandle> {
    if !state.config.jobs.enabled {
        return None;
    }
    let (stop, mut stopped) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(state.config.jobs.interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                // The first tick is ready at once; a requested stop must never start a pass.
                biased;
                _ = stopped.changed() => return,
                _ = interval.tick() => {}
            }
            let pass_state = state.clone();
            let pass = async move { run_once(&pass_state).await }
                .instrument(tracing::info_span!("jobs_pass"));
            lead_pass(&state.db, pass).await;
        }
    });
    Some(JobsHandle { stop, task })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassOutcome {
    /// Another instance leads, or the lock could not be tried.
    NotLeader,
    Completed,
    /// The pass failed or panicked; the leader connection was closed.
    Failed,
}

/// Runs `pass` if this instance wins the leader lock. The pass runs in its own task, so a
/// panic ends the pass, not the periodic loop. After a failure or a panic the leader
/// connection may be in any state, so it is closed (which ends the session and its lock)
/// instead of going back to the pool.
pub async fn lead_pass(
    db: &Db,
    pass: impl Future<Output = AppResult<()>> + Send + 'static,
) -> PassOutcome {
    let leader = match try_lead(db).await {
        Ok(Some(leader)) => leader,
        Ok(None) => return PassOutcome::NotLeader,
        Err(error) => {
            tracing::warn!(error = %error.report(), "could not try the job leader lock");
            return PassOutcome::NotLeader;
        }
    };
    match tokio::spawn(pass).await {
        Ok(Ok(())) => {
            if let Err(error) = release_lead(leader).await {
                tracing::warn!(error = %error.report(), "failed to release the job leader lock");
            }
            PassOutcome::Completed
        }
        Ok(Err(error)) => {
            tracing::warn!(error = %error.report(), "background jobs failed");
            abandon_lead(leader).await;
            PassOutcome::Failed
        }
        Err(error) => {
            tracing::error!(%error, "background jobs panicked");
            abandon_lead(leader).await;
            PassOutcome::Failed
        }
    }
}

async fn abandon_lead(leader: PoolConnection<Postgres>) {
    if let Err(error) = leader.close().await {
        tracing::warn!(%error, "could not close the job leader connection");
    }
}
