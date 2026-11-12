//! Background maintenance: snapshot retention and the two blob sweeps (spec "Blob lifecycle",
//! "Background jobs"). Only the instance holding the leader lock runs them.

use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use futures::stream::TryChunksError;
use futures::{StreamExt, TryStreamExt};
use sqlx::pool::PoolConnection;
use sqlx::{PgConnection, Postgres};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::Instrument;

use crate::app::AppState;
use crate::blobs::{BlobKey, tenant_blob_prefix};
use crate::db::Db;
use crate::error::{AppResult, DbContext, error_chain};
use crate::store::ids::{Sha256, TenantId};
use crate::store::settings;
use crate::store::sql_count;

/// "mindmnt1" (ASCII bytes): the session advisory lock that elects the job runner.
const LEADER_LOCK_KEY: i64 = 0x6D69_6E64_6D6E_7431;
const SWEEP_BATCH: usize = 1_000;
const ORPHAN_CHECK_CHUNK: usize = 1_000;
const SECS_PER_DAY: u64 = 86_400;
/// A pass in progress gets this long to finish when the server shuts down.
const JOBS_STOP_GRACE: Duration = Duration::from_secs(20);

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

/// Which jobs one pass runs.
#[derive(Debug, Clone, Copy)]
pub struct PassPlan {
    /// The orphan-object sweep lists the whole bucket prefix, so it runs only on the passes
    /// its own interval (`jobs.orphan_sweep_interval_secs`) allows.
    pub sweep_orphans: bool,
}

/// Every tenant, every job. One tenant's failure is logged and does not stop the others.
pub async fn run_once(state: &AppState) -> AppResult<()> {
    run_pass(
        state,
        PassPlan {
            sweep_orphans: true,
        },
    )
    .await
}

/// Every tenant, the jobs `plan` names. One tenant's failure is logged and does not stop the
/// others.
pub async fn run_pass(state: &AppState, plan: PassPlan) -> AppResult<()> {
    let tenants: Vec<TenantId> = sqlx::query_scalar("SELECT id FROM tenants")
        .fetch_all(state.db.pool())
        .await
        .db("list_tenants")?;
    for tenant in tenants {
        if let Err(error) = run_for_tenant(state, tenant, plan).await {
            tracing::warn!(error = %error.report(), %tenant, "background jobs failed for a tenant");
        }
    }
    Ok(())
}

/// Pruning runs first, so blobs it frees are collected once their grace period has passed.
#[tracing::instrument(skip_all, fields(%tenant))]
async fn run_for_tenant(state: &AppState, tenant: TenantId, plan: PassPlan) -> AppResult<()> {
    let jobs = &state.config.jobs;
    let pruned = prune_snapshots(state, tenant).await?;
    let swept = sweep_unreferenced_blobs(state, tenant, jobs.unreferenced_grace).await?;
    let orphans = if plan.sweep_orphans {
        sweep_orphan_objects(state, tenant, jobs.orphan_grace).await?
    } else {
        0
    };
    let keys = prune_idempotency_keys(state, tenant, jobs.idempotency_retention).await?;
    if pruned > 0 || swept > 0 || orphans > 0 || keys > 0 {
        tracing::info!(pruned, swept, orphans, keys, "background jobs");
    }
    Ok(())
}

/// When the orphan-object sweep runs: at most once per `interval`, on the first pass due.
struct OrphanSweepSchedule {
    interval: Duration,
    last: Option<Instant>,
}

impl OrphanSweepSchedule {
    /// Whether a pass starting at `now` sweeps orphans; a `true` answer counts as a sweep.
    fn due(&mut self, now: Instant) -> bool {
        let due = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= self.interval);
        if due {
            self.last = Some(now);
        }
        due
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
        let mut orphan_schedule = OrphanSweepSchedule {
            interval: state.config.jobs.orphan_sweep_interval,
            last: None,
        };
        loop {
            tokio::select! {
                // The first tick is ready at once; a requested stop must never start a pass.
                biased;
                _ = stopped.changed() => return,
                _ = interval.tick() => {}
            }
            let plan = PassPlan {
                sweep_orphans: orphan_schedule.due(Instant::now()),
            };
            let pass_state = state.clone();
            let pass = async move { run_pass(&pass_state, plan).await }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_orphan_sweep_runs_once_per_interval() {
        let start = Instant::now();
        let mut schedule = OrphanSweepSchedule {
            interval: Duration::from_secs(60),
            last: None,
        };
        assert!(schedule.due(start));
        assert!(!schedule.due(start + Duration::from_secs(59)));
        assert!(schedule.due(start + Duration::from_secs(60)));
        assert!(!schedule.due(start + Duration::from_secs(61)));
    }
}
