//! The delete queue of S3 objects (`object_deletes`) and the pending uploads
//! (`object_uploads`). An object is queued only by the transaction that removes the last
//! reference to its key, or because its upload never committed; nothing deletes content by
//! inference and nothing lists the bucket.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::PgConnection;
use tokio_util::task::AbortOnDropHandle;

use super::advisory_locks::{LockClass, lock_class};
use crate::app::AppState;
use crate::blobs::{BlobError, BlobKey};
use crate::config::Config;
use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext, error_chain};
use crate::store::ids::TenantId;

/// The least time between queueing an object and deleting it, so that a read that started
/// before its file changed still finds it.
pub const OBJECT_DELETE_GRACE: Duration = Duration::from_secs(3_600);

/// Queues every key, due after the grace. A key already queued keeps its row.
pub const QUEUE_DELETE_SQL: &str =
    "INSERT INTO object_deletes (tenant_id, object_key, next_attempt_at)
     SELECT $1, k.key, now() + make_interval(secs => $3) FROM unnest($2::text[]) AS k(key)
     ON CONFLICT DO NOTHING";

/// Queues the keys that no node and no version references any more. Run after the key
/// locks, so its snapshot sees every reference committed by a transaction that held them.
pub const RELEASE_KEYS_SQL: &str =
    "INSERT INTO object_deletes (tenant_id, object_key, next_attempt_at)
     SELECT $1, k.key, now() + make_interval(secs => $3) FROM unnest($2::text[]) AS k(key)
     WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.tenant_id = $1 AND n.object_key = k.key)
       AND NOT EXISTS (SELECT 1 FROM versions v WHERE v.tenant_id = $1 AND v.object_key = k.key)
     ON CONFLICT DO NOTHING
     RETURNING object_key";

/// How long a queued object waits before it is deleted: the larger of `OBJECT_DELETE_GRACE`
/// and the presigned URL lifetime, so a URL handed out before the drop works until it expires.
pub fn delete_grace(config: &Config) -> Duration {
    OBJECT_DELETE_GRACE.max(config.limits.upload.presign_ttl)
}

fn key_names<'k>(keys: &[&'k BlobKey]) -> Vec<&'k str> {
    keys.iter().map(|key| key.as_str()).collect()
}

/// Queues `keys` for deletion after `grace`, whatever references them. Only for keys no node
/// or version has ever referenced (a pending upload that never committed); a key that lost a
/// reference goes through `release_keys`.
pub async fn queue_delete(
    conn: &mut PgConnection,
    tenant: TenantId,
    keys: &[&BlobKey],
    grace: Duration,
) -> AppResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    sqlx::query(QUEUE_DELETE_SQL)
        .bind(tenant)
        .bind(key_names(keys))
        .bind(grace.as_secs_f64())
        .execute(&mut *conn)
        .await
        .db("queue_delete")?;
    Ok(())
}

/// Locks `keys` until the transaction ends. Every transaction that adds or removes a
/// reference to a key takes it, so two removers of the last two references cannot both see
/// the other's row (a leak), and a remover cannot queue a key an adder is referencing (a
/// loss): the second runs its check after the first commits.
pub async fn lock_keys(
    conn: &mut PgConnection,
    tenant: TenantId,
    keys: &[&BlobKey],
) -> AppResult<()> {
    lock_class(conn, LockClass::Key, tenant, &key_names(keys)).await
}

/// Queues each of `keys` that no node and no version references any more, due after `grace`,
/// and returns the keys it queued (a key already queued is not among them). The caller has
/// already removed or changed its own reference in this transaction, and adds none: it holds
/// no key lock yet, so this takes them (exactly two statements). The only way a key that a
/// node or a version referenced reaches the queue.
pub async fn release_keys(
    conn: &mut PgConnection,
    tenant: TenantId,
    keys: &[&BlobKey],
    grace: Duration,
) -> AppResult<Vec<BlobKey>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    lock_keys(conn, tenant, keys).await?;
    release_keys_locked(conn, tenant, keys, grace).await
}

/// `release_keys` for a caller that already holds the locks of `keys` (`lock_keys`), taken
/// with the keys it adds, ahead of its first history statement.
pub async fn release_keys_locked(
    conn: &mut PgConnection,
    tenant: TenantId,
    keys: &[&BlobKey],
    grace: Duration,
) -> AppResult<Vec<BlobKey>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let queued = sqlx::query_scalar(RELEASE_KEYS_SQL)
        .bind(tenant)
        .bind(key_names(keys))
        .bind(grace.as_secs_f64())
        .fetch_all(&mut *conn)
        .await
        .db("release_keys")?;
    Ok(queued)
}

/// How often a pending upload's row is refreshed while its request runs.
pub const UPLOAD_HEARTBEAT: Duration = Duration::from_secs(60);
/// A pending upload whose row was not refreshed for this long belongs to a request that
/// ended without its cleanup (a crash); the delete worker queues it.
pub const UPLOAD_STALE_AFTER: Duration = Duration::from_secs(15 * 60);
/// How long a claimed row is the claiming worker's: no other pass picks it up meanwhile.
pub const DELETE_CLAIM_LEASE: Duration = Duration::from_secs(5 * 60);
/// Rows per claim and per stale-upload move: one S3 `DeleteObjects` call takes up to 1,000.
pub const DELETE_BATCH: usize = 1_000;
/// The first retry of a failed delete waits this long; each failure doubles it.
const DELETE_BACKOFF_BASE: Duration = Duration::from_secs(60);
/// The longest wait between two attempts of a failed delete.
const DELETE_BACKOFF_CAP: Duration = Duration::from_secs(3_600);
/// 2^6 minutes passes the cap, so more doublings change nothing; bounding them keeps
/// `power` far from overflow however many attempts a key has failed.
const DELETE_BACKOFF_MAX_DOUBLINGS: i32 = 6;

const REGISTER_UPLOAD_SQL: &str =
    "INSERT INTO object_uploads (tenant_id, object_key) VALUES ($1, $2)";
const UPLOAD_HEARTBEAT_SQL: &str =
    "UPDATE object_uploads SET heartbeat_at = now() WHERE tenant_id = $1 AND object_key = $2";
/// Removes the pending upload's row, if it is still there.
const TAKE_UPLOAD_SQL: &str =
    "DELETE FROM object_uploads WHERE tenant_id = $1 AND object_key = $2 RETURNING object_key";

/// Removes up to `$3` pending uploads not refreshed for `$2` seconds. A row a write is
/// adopting is locked by it and skipped: it is gone once that write commits.
pub const TAKE_STALE_UPLOADS_SQL: &str = "DELETE FROM object_uploads u
     WHERE u.tenant_id = $1 AND u.object_key IN (
         SELECT s.object_key FROM object_uploads s
         WHERE s.tenant_id = $1 AND s.heartbeat_at < now() - make_interval(secs => $2)
         LIMIT $3 FOR UPDATE SKIP LOCKED)
     RETURNING u.object_key";

/// Claims up to `$3` due rows by moving their next attempt `$2` seconds ahead. Rows another
/// pass holds are skipped, and a claimed row is not due again until its lease ends.
pub const CLAIM_DUE_DELETES_SQL: &str = "UPDATE object_deletes d
     SET next_attempt_at = now() + make_interval(secs => $2)
     WHERE d.tenant_id = $1 AND d.object_key IN (
         SELECT q.object_key FROM object_deletes q
         WHERE q.tenant_id = $1 AND q.next_attempt_at <= now()
         ORDER BY q.next_attempt_at LIMIT $3 FOR UPDATE SKIP LOCKED)
     RETURNING d.object_key";

const FORGET_DELETED_SQL: &str =
    "DELETE FROM object_deletes WHERE tenant_id = $1 AND object_key = ANY($2)";

/// Counts a failed attempt and moves the next one by the backoff: `$3` seconds doubled per
/// earlier attempt, at most `$4` seconds.
const BACK_OFF_SQL: &str = "UPDATE object_deletes
     SET attempts = attempts + 1,
         next_attempt_at = now() + make_interval(secs => least($4,
             $3 * power(2.0::float8, least(attempts, $5)::float8)))
     WHERE tenant_id = $1 AND object_key = ANY($2)
     RETURNING object_key, attempts";

/// An upload in progress, registered in `object_uploads` before its first byte
/// (`register_upload`). While it lives, a task refreshes the row every `UPLOAD_HEARTBEAT`.
/// The write that stores the key removes the row in its transaction (`adopt_upload`) and
/// then calls `adopted`. Dropped otherwise, it moves the key from `object_uploads` to the
/// delete queue in one small transaction, whatever the write's outcome: a write that did
/// commit already removed the row, so nothing is queued.
pub struct UploadGuard {
    db: Db,
    tenant: TenantId,
    key: BlobKey,
    heartbeat: Option<AbortOnDropHandle<()>>,
    adopted: bool,
    /// Set when the write found the row gone (`adopt_upload`): the worker queued the key, and
    /// may have deleted the object before a slow `finish` created it, so the drop queues the
    /// key again.
    expired: AtomicBool,
}

impl fmt::Debug for UploadGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadGuard")
            .field("key", &self.key)
            .field("adopted", &self.adopted)
            .finish_non_exhaustive()
    }
}

impl UploadGuard {
    /// The write that adopted the upload committed: its row is gone and nothing is left to
    /// queue. Stops the heartbeat.
    pub fn adopted(mut self) {
        self.adopted = true;
    }

    /// The write could not adopt the upload: its row was already gone.
    pub fn expired(&self) {
        self.expired.store(true, Ordering::Relaxed);
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        self.heartbeat.take();
        if self.adopted {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(tenant = %self.tenant, "no runtime to queue an upload that did not commit; the delete worker queues it once it is stale");
            return;
        };
        let (db, tenant, key) = (self.db.clone(), self.tenant, self.key.clone());
        let expired = self.expired.load(Ordering::Relaxed);
        runtime.spawn(async move {
            if let Err(error) = queue_unadopted_upload(&db, tenant, &key, expired).await {
                tracing::warn!(error = %error.report(), %tenant, "could not queue an upload that did not commit; the delete worker queues it once it is stale");
            }
        });
    }
}

/// Registers the upload of `key` in its own short transaction, before its first byte goes
/// to S3, and starts its heartbeat. The connection is taken before any locked transaction
/// of the request, so a request never waits for a second connection while it holds locks.
pub async fn register_upload(db: &Db, tenant: TenantId, key: &BlobKey) -> AppResult<UploadGuard> {
    let mut tx = db.tenant_tx(tenant).await?;
    sqlx::query(REGISTER_UPLOAD_SQL)
        .bind(tenant)
        .bind(key)
        .execute(&mut *tx)
        .await
        .db("register_upload")?;
    tx.commit().await?;
    let beats = heartbeat(db.clone(), tenant, key.clone(), UPLOAD_HEARTBEAT);
    Ok(UploadGuard {
        db: db.clone(),
        tenant,
        key: key.clone(),
        heartbeat: Some(AbortOnDropHandle::new(tokio::spawn(beats))),
        adopted: false,
        expired: AtomicBool::new(false),
    })
}

/// Refreshes the pending upload's `heartbeat_at` every `every`, until its row is gone
/// (adopted by its write, or queued). A failed refresh is logged and tried again at the
/// next beat: the row goes stale only after `UPLOAD_STALE_AFTER` without one.
pub async fn heartbeat(db: Db, tenant: TenantId, key: BlobKey, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        match refresh_upload(&db, tenant, &key).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(error = %error.report(), %tenant, "could not refresh a pending upload");
            }
        }
    }
}

/// Whether the row was still there to refresh.
async fn refresh_upload(db: &Db, tenant: TenantId, key: &BlobKey) -> AppResult<bool> {
    let mut tx = db.tenant_tx(tenant).await?;
    let refreshed = sqlx::query(UPLOAD_HEARTBEAT_SQL)
        .bind(tenant)
        .bind(key)
        .execute(&mut *tx)
        .await
        .db("refresh_upload")?
        .rows_affected();
    tx.commit().await?;
    Ok(refreshed > 0)
}

/// Whether this transaction removed the pending upload's row.
async fn take_upload(conn: &mut PgConnection, tenant: TenantId, key: &BlobKey) -> AppResult<bool> {
    let taken: Option<String> = sqlx::query_scalar(TAKE_UPLOAD_SQL)
        .bind(tenant)
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .db("take_upload")?;
    Ok(taken.is_some())
}

/// Removes the pending upload of `key` in the write transaction that stores the key, before
/// its node write. Its row gone means the delete worker already queued the key, so the write
/// fails (retry): a live file never names a queued key.
pub async fn adopt_upload(
    conn: &mut PgConnection,
    tenant: TenantId,
    key: &BlobKey,
) -> AppResult<()> {
    if take_upload(conn, tenant, key).await? {
        return Ok(());
    }
    Err(AppError::unavailable(
        "the upload expired before its write committed; retry",
    ))
}

/// Moves an upload whose write did not commit from `object_uploads` to the delete queue. A
/// row already gone queues nothing (the write may have committed), unless the write saw it
/// gone (`expired`): then the key is queued again, as an object a slow `finish` created after
/// the worker deleted it would otherwise have no owner; a key still queued keeps its row. No
/// presigned URL was ever handed out for it, so it waits only `OBJECT_DELETE_GRACE`.
async fn queue_unadopted_upload(
    db: &Db,
    tenant: TenantId,
    key: &BlobKey,
    expired: bool,
) -> AppResult<()> {
    let mut tx = db.tenant_tx(tenant).await?;
    if take_upload(&mut tx, tenant, key).await? || expired {
        queue_delete(&mut tx, tenant, &[key], OBJECT_DELETE_GRACE).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// What one run of the delete worker did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeletePass {
    /// Objects deleted, or found already gone.
    pub deleted: usize,
    /// Objects whose delete failed; each waits for its backoff.
    pub failed: usize,
    /// Pending uploads found stale and queued.
    pub stale_uploads: usize,
}

impl DeletePass {
    fn add(&mut self, other: Self) {
        self.deleted += other.deleted;
        self.failed += other.failed;
        self.stale_uploads += other.stale_uploads;
    }

    fn did_anything(self) -> bool {
        self != Self::default()
    }
}

/// The delete worker over every tenant. One tenant's failure is logged and does not stop
/// the others.
pub async fn run_delete_pass(state: &AppState) -> AppResult<DeletePass> {
    let mut total = DeletePass::default();
    for tenant in crate::jobs::list_tenants(state).await? {
        match run_delete_pass_for_tenant(state, tenant).await {
            Ok(pass) => total.add(pass),
            Err(error) => {
                tracing::warn!(error = %error.report(), %tenant, "the delete worker failed for a tenant");
            }
        }
    }
    if total.did_anything() {
        tracing::info!(?total, "delete worker");
    }
    Ok(total)
}

/// Queues the tenant's stale pending uploads, then deletes its due objects in batches of
/// `DELETE_BATCH`. Each batch is claimed in a short transaction that commits, deleted from S3
/// with no transaction open, and settled in a second transaction: done rows are removed,
/// failed ones back off. Safe to run twice: "not found" counts as deleted.
pub async fn run_delete_pass_for_tenant(
    state: &AppState,
    tenant: TenantId,
) -> AppResult<DeletePass> {
    let mut pass = DeletePass {
        stale_uploads: queue_stale_uploads(&state.db, tenant).await?,
        ..DeletePass::default()
    };
    loop {
        let claimed = claim_due_deletes(&state.db, tenant).await?;
        if claimed.is_empty() {
            break;
        }
        let (done, failed) = split_results(state.blobs.delete_many(&claimed).await);
        settle_deletes(&state.db, tenant, &done, failed).await?;
        pass.deleted += done.len();
        pass.failed += claimed.len() - done.len();
        if claimed.len() < DELETE_BATCH {
            break;
        }
    }
    Ok(pass)
}

/// Moves pending uploads not refreshed for `UPLOAD_STALE_AFTER` to the delete queue, in
/// batches; returns how many.
async fn queue_stale_uploads(db: &Db, tenant: TenantId) -> AppResult<usize> {
    let mut moved = 0;
    loop {
        let mut tx = db.tenant_tx(tenant).await?;
        let stale: Vec<BlobKey> = sqlx::query_scalar(TAKE_STALE_UPLOADS_SQL)
            .bind(tenant)
            .bind(UPLOAD_STALE_AFTER.as_secs_f64())
            .bind(batch_limit())
            .fetch_all(&mut *tx)
            .await
            .db("take_stale_uploads")?;
        let keys: Vec<&BlobKey> = stale.iter().collect();
        queue_delete(&mut tx, tenant, &keys, OBJECT_DELETE_GRACE).await?;
        tx.commit().await?;
        moved += stale.len();
        if stale.len() < DELETE_BATCH {
            return Ok(moved);
        }
    }
}

fn batch_limit() -> i64 {
    i64::try_from(DELETE_BATCH).unwrap_or(i64::MAX)
}

/// Claims up to `DELETE_BATCH` due rows of the tenant for `DELETE_CLAIM_LEASE`, in a
/// transaction that commits before any S3 call.
pub async fn claim_due_deletes(db: &Db, tenant: TenantId) -> AppResult<Vec<BlobKey>> {
    let mut tx = db.tenant_tx(tenant).await?;
    let claimed = sqlx::query_scalar(CLAIM_DUE_DELETES_SQL)
        .bind(tenant)
        .bind(DELETE_CLAIM_LEASE.as_secs_f64())
        .bind(batch_limit())
        .fetch_all(&mut *tx)
        .await
        .db("claim_due_deletes")?;
    tx.commit().await?;
    Ok(claimed)
}

/// The keys deleted, and the error of each key that was not.
fn split_results(
    results: Vec<(BlobKey, Result<(), BlobError>)>,
) -> (Vec<BlobKey>, HashMap<BlobKey, BlobError>) {
    let mut done = Vec::new();
    let mut failed = HashMap::new();
    for (key, result) in results {
        match result {
            Ok(()) => done.push(key),
            Err(error) => {
                failed.insert(key, error);
            }
        }
    }
    (done, failed)
}

/// Removes the rows of `done` and backs off the rows of `failed`, in one transaction. Each
/// failure is logged with its attempt count and counted.
async fn settle_deletes(
    db: &Db,
    tenant: TenantId,
    done: &[BlobKey],
    failed: HashMap<BlobKey, BlobError>,
) -> AppResult<()> {
    let mut tx = db.tenant_tx(tenant).await?;
    if !done.is_empty() {
        let keys: Vec<&BlobKey> = done.iter().collect();
        sqlx::query(FORGET_DELETED_SQL)
            .bind(tenant)
            .bind(key_names(&keys))
            .execute(&mut *tx)
            .await
            .db("forget_deleted")?;
    }
    let mut attempts: Vec<(BlobKey, i32)> = Vec::new();
    if !failed.is_empty() {
        let keys: Vec<&BlobKey> = failed.keys().collect();
        attempts = sqlx::query_as(BACK_OFF_SQL)
            .bind(tenant)
            .bind(key_names(&keys))
            .bind(DELETE_BACKOFF_BASE.as_secs_f64())
            .bind(DELETE_BACKOFF_CAP.as_secs_f64())
            .bind(DELETE_BACKOFF_MAX_DOUBLINGS)
            .fetch_all(&mut *tx)
            .await
            .db("back_off_deletes")?;
    }
    tx.commit().await?;
    for (key, attempts) in &attempts {
        if let Some(error) = failed.get(key) {
            tracing::warn!(error = %error_chain(error), %tenant, attempts, "an object delete failed; it is retried after a backoff");
        }
    }
    crate::telemetry::count_object_delete_failures(failed.len());
    Ok(())
}
