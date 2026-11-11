//! The delete queue worker (spec "The delete queue"): deletes the objects whose rows in
//! `object_deletes` are due, one `DeleteObjects` call per batch, and backs off the keys that
//! failed. It also moves the pending rows of crashed uploads into the queue. Both run in the
//! jobs pass, per tenant, in tenant transactions, so row-level security applies.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};

use crate::app::AppState;
use crate::blobs::{BlobError, BlobKey, MAX_KEYS_PER_DELETE};
use crate::error::{AppResult, DbContext, error_chain};
use crate::jobs::database_cutoff;
use crate::store::ids::TenantId;

/// Due rows locked, and keys sent, per `DeleteObjects` call: S3's limit per call.
pub const DELETE_BATCH: usize = MAX_KEYS_PER_DELETE;
/// Pending uploads moved to the queue per statement, so one statement stays short.
const STALE_UPLOAD_BATCH: u64 = 1_000;
/// The longest a failed key waits for its next attempt.
const MAX_BACKOFF_SECS: f64 = 3_600.0;
/// 2^12 s already exceeds `MAX_BACKOFF_SECS`; capping the exponent keeps `power` finite for a
/// row that has failed for a long time.
const BACKOFF_EXPONENT_CAP: i32 = 12;
/// A row that failed more often than this is counted as failing and logged once.
pub const FAILING_AFTER_ATTEMPTS: i32 = 10;

pub const PENDING_GAUGE: &str = "agent_fs_object_deletes_pending";
pub const OLDEST_DUE_GAUGE: &str = "agent_fs_object_deletes_oldest_due_seconds";
pub const FAILING_GAUGE: &str = "agent_fs_object_deletes_failing";

/// Locks up to `$3` rows due by `$2`, oldest first. `SKIP LOCKED` keeps two instances from
/// deleting the same row should the jobs leader change mid-pass.
pub const LOCK_DUE_DELETES_SQL: &str = "SELECT object_key FROM object_deletes
     WHERE tenant_id = $1 AND next_attempt_at <= $2
     ORDER BY next_attempt_at LIMIT $3
     FOR UPDATE SKIP LOCKED";

/// Forgets the keys `$2` whose objects are gone.
pub const FORGET_DELETED_SQL: &str =
    "DELETE FROM object_deletes WHERE tenant_id = $1 AND object_key = ANY($2)";

/// Backs off each key of `$2` with its error from `$3`: the next attempt waits
/// `min(2^attempts s, $5 s)`, where `attempts` is the count before this failure (the right
/// side of `SET` reads the old row: 1 s, 2 s, 4 s, …) and the exponent is capped at `$4`.
/// Returns each key with its new count.
pub const BACK_OFF_SQL: &str = "UPDATE object_deletes d
     SET attempts = d.attempts + 1, last_error = f.error,
         next_attempt_at = now() + make_interval(
             secs => least(power(2.0::float8, least(d.attempts, $4)), $5))
     FROM unnest($2::text[], $3::text[]) AS f(object_key, error)
     WHERE d.tenant_id = $1 AND d.object_key = f.object_key
     RETURNING d.object_key, d.attempts";

/// Moves up to `$3` pending uploads whose last heartbeat is before `$2` to the queue, due after
/// the grace `$4` (seconds), in one statement. A row a commit is claiming is locked and skipped:
/// the commit then owns the key, or, if it rolls back, the next pass moves it. The locked keys
/// are collected into an array first, so the delete finds each row by primary key instead of
/// joining all of the tenant's pending rows.
pub const RELEASE_STALE_UPLOADS_SQL: &str = "WITH stale AS (
         DELETE FROM object_uploads WHERE tenant_id = $1 AND object_key = ANY(ARRAY(
             SELECT object_key FROM object_uploads
             WHERE tenant_id = $1 AND heartbeat_at < $2
             LIMIT $3 FOR UPDATE SKIP LOCKED))
         RETURNING object_key)
     INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
     SELECT $1, object_key, now() + make_interval(secs => $4), now() + make_interval(secs => $4)
     FROM stale";

/// The queue's size, how long its most overdue row has waited (0 when none is due), and how
/// many rows failed more than `$2` times.
pub const QUEUE_STATS_SQL: &str = "SELECT count(*),
            COALESCE(extract(epoch FROM now() - min(next_attempt_at)
                             FILTER (WHERE next_attempt_at <= now()))::float8, 0),
            count(*) FILTER (WHERE attempts > $2)
     FROM object_deletes WHERE tenant_id = $1";

/// What one worker run did for a tenant.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeletePass {
    /// Objects deleted (or already gone) whose rows went.
    pub deleted: u64,
    /// Keys that failed and were backed off.
    pub failed: u64,
}

/// The queue gauges' values, for one tenant or merged over all of them.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct QueueStats {
    pub pending: u64,
    pub oldest_due_seconds: f64,
    /// Rows past `FAILING_AFTER_ATTEMPTS`.
    pub failing: u64,
}

impl QueueStats {
    /// Counts add up; the oldest wait is the longest of either.
    pub fn merge(self, other: Self) -> Self {
        Self {
            pending: self.pending + other.pending,
            oldest_due_seconds: self.oldest_due_seconds.max(other.oldest_due_seconds),
            failing: self.failing + other.failing,
        }
    }

    pub fn publish(self) {
        metrics::gauge!(PENDING_GAUGE).set(self.pending as f64);
        metrics::gauge!(OLDEST_DUE_GAUGE).set(self.oldest_due_seconds);
        metrics::gauge!(FAILING_GAUGE).set(self.failing as f64);
    }
}

/// Moves the pending rows of uploads whose heartbeat stopped `jobs.upload_stale_after` ago to
/// the queue (spec "Uploads: pending rows", Crash); returns how many.
pub async fn release_stale_uploads(state: &AppState, tenant: TenantId) -> AppResult<u64> {
    let jobs = &state.config.jobs;
    let mut released = 0;
    loop {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let cutoff = database_cutoff(&mut tx, jobs.upload_stale_after).await?;
        let moved = sqlx::query(RELEASE_STALE_UPLOADS_SQL)
            .bind(tenant)
            .bind(cutoff)
            .bind(i64::try_from(STALE_UPLOAD_BATCH).unwrap_or(i64::MAX))
            .bind(jobs.object_delete_grace.as_secs_f64())
            .execute(&mut *tx)
            .await
            .db("release_stale_uploads")?
            .rows_affected();
        tx.commit().await?;
        released += moved;
        if moved < STALE_UPLOAD_BATCH {
            return Ok(released);
        }
    }
}

/// Deletes the tenant's due objects, `DELETE_BATCH` keys per call, until a batch is not full
/// or the whole call fails (storage is down: the next pass retries). Due means due when the
/// run starts (read in its first transaction), so a key backed off by this run waits for the
/// next one.
pub async fn delete_due_objects(state: &AppState, tenant: TenantId) -> AppResult<DeletePass> {
    let mut run_started = None;
    let mut pass = DeletePass::default();
    loop {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let cutoff = match run_started {
            Some(cutoff) => cutoff,
            None => *run_started.insert(database_cutoff(&mut tx, Duration::ZERO).await?),
        };
        let batch = delete_due_batch(state, tx, tenant, cutoff).await?;
        pass.deleted += batch.deleted;
        pass.failed += batch.failed;
        if !batch.full || batch.call_failed {
            return Ok(pass);
        }
    }
}

struct Batch {
    deleted: u64,
    failed: u64,
    full: bool,
    call_failed: bool,
}

/// Locks one batch of due rows, deletes their objects in one call, and in the same
/// transaction forgets the deleted keys and backs off the failed ones.
async fn delete_due_batch(
    state: &AppState,
    mut tx: Transaction<'static, Postgres>,
    tenant: TenantId,
    cutoff: DateTime<Utc>,
) -> AppResult<Batch> {
    let keys: Vec<BlobKey> = sqlx::query_scalar(LOCK_DUE_DELETES_SQL)
        .bind(tenant)
        .bind(cutoff)
        .bind(i64::try_from(DELETE_BATCH).unwrap_or(i64::MAX))
        .fetch_all(&mut *tx)
        .await
        .db("lock_due_deletes")?;
    if keys.is_empty() {
        return Ok(Batch {
            deleted: 0,
            failed: 0,
            full: false,
            call_failed: false,
        });
    }
    let (deleted, failed, call_failed) = match state.blobs.delete_many(&keys).await {
        Ok(results) => {
            let (deleted, failed) = split_results(&keys, results);
            (deleted, failed, false)
        }
        Err(error) => {
            let message = error_chain(&error);
            let failed = keys.iter().map(|key| (key, message.clone())).collect();
            (Vec::new(), failed, true)
        }
    };
    forget_deleted(&mut tx, tenant, &deleted).await?;
    let backed_off = back_off(&mut tx, tenant, &failed).await?;
    tx.commit().await?;
    warn_newly_failing(&failed, &backed_off);
    Ok(Batch {
        deleted: deleted.len() as u64,
        failed: failed.len() as u64,
        full: keys.len() == DELETE_BATCH,
        call_failed,
    })
}

/// The keys deleted, and the keys that failed with their error text. `error_chain` names
/// keys, never credentials.
fn split_results(
    keys: &[BlobKey],
    results: Vec<Result<(), BlobError>>,
) -> (Vec<&BlobKey>, Vec<(&BlobKey, String)>) {
    let mut deleted = Vec::new();
    let mut failed = Vec::new();
    for (key, result) in keys.iter().zip(results) {
        match result {
            Ok(()) => deleted.push(key),
            Err(error) => failed.push((key, error_chain(&error))),
        }
    }
    (deleted, failed)
}

async fn forget_deleted(
    conn: &mut PgConnection,
    tenant: TenantId,
    deleted: &[&BlobKey],
) -> AppResult<()> {
    if deleted.is_empty() {
        return Ok(());
    }
    let keys: Vec<&str> = deleted.iter().map(|key| key.as_str()).collect();
    sqlx::query(FORGET_DELETED_SQL)
        .bind(tenant)
        .bind(&keys)
        .execute(&mut *conn)
        .await
        .db("forget_deleted_objects")?;
    Ok(())
}

/// Backs off the failed keys; returns each key's new attempt count.
async fn back_off(
    conn: &mut PgConnection,
    tenant: TenantId,
    failed: &[(&BlobKey, String)],
) -> AppResult<Vec<(String, i32)>> {
    if failed.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<&str> = failed.iter().map(|(key, _)| key.as_str()).collect();
    let errors: Vec<&str> = failed.iter().map(|(_, error)| error.as_str()).collect();
    let backed_off = sqlx::query_as(BACK_OFF_SQL)
        .bind(tenant)
        .bind(&keys)
        .bind(&errors)
        .bind(BACKOFF_EXPONENT_CAP)
        .bind(MAX_BACKOFF_SECS)
        .fetch_all(&mut *conn)
        .await
        .db("back_off_deletes")?;
    Ok(backed_off)
}

/// One warning per row, when it first passes `FAILING_AFTER_ATTEMPTS`; the failing gauge
/// keeps counting it after that.
fn warn_newly_failing(failed: &[(&BlobKey, String)], backed_off: &[(String, i32)]) {
    for (key, attempts) in backed_off {
        if *attempts != FAILING_AFTER_ATTEMPTS + 1 {
            continue;
        }
        let error = failed
            .iter()
            .find(|(failed_key, _)| failed_key.as_str() == key)
            .map_or("", |(_, error)| error.as_str());
        tracing::warn!(key, attempts, error, "an object delete keeps failing");
    }
}

/// The tenant's queue gauges' values.
pub async fn queue_stats(state: &AppState, tenant: TenantId) -> AppResult<QueueStats> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let (pending, oldest_due_seconds, failing): (i64, f64, i64) = sqlx::query_as(QUEUE_STATS_SQL)
        .bind(tenant)
        .bind(FAILING_AFTER_ATTEMPTS)
        .fetch_one(&mut *tx)
        .await
        .db("queue_stats")?;
    tx.commit().await?;
    Ok(QueueStats {
        pending: u64::try_from(pending).unwrap_or(0),
        oldest_due_seconds,
        failing: u64::try_from(failing).unwrap_or(0),
    })
}
