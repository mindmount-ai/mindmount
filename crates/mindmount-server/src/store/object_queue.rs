//! The delete queue of chunks (`object_deletes`) and its worker. Every transaction that takes
//! chunk ids out of its rows queues them (`queue_dropped`), whether or not another row still
//! holds them, with no lock; the worker deletes an id's object only once the unused-chunk
//! check (`chunks::release`) finds that no row holds it. Only the check command
//! (`chunks::check`) lists the bucket.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use super::sql_count;
use crate::app::AppState;
use crate::blobs::BlobError;
use crate::chunks::key::ChunkKey;
use crate::chunks::release::check_claimed;
use crate::db::Db;
use crate::error::{AppResult, DbContext, error_chain};
use crate::store::ids::TenantId;

/// The least time between queueing a chunk and deleting its object, so that a read that
/// started before its file changed still finds it.
pub const OBJECT_DELETE_GRACE: Duration = Duration::from_secs(3_600);

/// Queues each id of `$2` once, due after `$3` seconds from the statement's clock. An id
/// already queued is due at the later of its time and the new one, so the last drop of an id
/// always gets the full grace. The ids are inserted in id order, so every remover and the
/// worker lock queue rows in one order (`DO UPDATE` locks an existing row); `DISTINCT`,
/// because `ON CONFLICT DO UPDATE` cannot touch one row twice in a statement.
/// `clock_timestamp()`, not `now()`: a remover whose transaction started before the worker's
/// claim still moves a claimed row past its claimed time.
pub const QUEUE_DROPPED_SQL: &str =
    "INSERT INTO object_deletes (tenant_id, chunk_id, next_attempt_at)
     SELECT $1, d.id, clock_timestamp() + make_interval(secs => $3)
     FROM (SELECT DISTINCT u.id FROM unnest($2::uuid[]) AS u(id)) d
     ORDER BY d.id
     ON CONFLICT (tenant_id, chunk_id) DO UPDATE
         SET next_attempt_at = greatest(object_deletes.next_attempt_at,
                                        EXCLUDED.next_attempt_at)";

/// Queues `ids`, the chunk ids leaving the caller's rows, due after `OBJECT_DELETE_GRACE`: the
/// only way an id reaches the queue. One statement, run once at the end of the caller's
/// transaction (after its last row lock), so the queue rows are locked last and in one order.
/// An id another row still holds is queued anyway: the delete worker checks every id before
/// deleting its object and drops the row of one still held.
///
/// This is safe because the check is monotone. Invariant: a chunk id enters a manifest only
/// (a) by copying it from a row the transaction holds locked `FOR SHARE` or `FOR UPDATE` (a
/// save its node, a restore its source version, a baseline or a version row its node, a delta
/// write the node whose version it checks), or (b) by adopting the transaction's own pending
/// upload (its `object_uploads` rows, locked by the delete). So once no committed row holds an
/// id, no row ever will again, and an object the check found unused can be deleted whenever
/// the worker gets to it. A later dedup by hash would add ids from no held row: it must bring
/// its own lock.
pub async fn queue_dropped(
    conn: &mut PgConnection,
    tenant: TenantId,
    ids: &[Uuid],
) -> AppResult<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(QUEUE_DROPPED_SQL)
        .bind(tenant)
        .bind(ids)
        .bind(OBJECT_DELETE_GRACE.as_secs_f64())
        .execute(&mut *conn)
        .await
        .db("queue_dropped")?;
    Ok(())
}

/// The ids of `old` that `new` does not hold: what a row change drops (as sets).
pub fn dropped_ids<'a>(old: &'a [Uuid], new: &'a [Uuid]) -> impl Iterator<Item = Uuid> + 'a {
    old.iter().copied().filter(move |id| !new.contains(id))
}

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
/// `power` far from overflow however many attempts a chunk has failed.
const DELETE_BACKOFF_MAX_DOUBLINGS: i32 = 6;

/// Removes up to `$3` pending uploads not refreshed for `$2` seconds. A row a write is
/// adopting is locked by it and skipped: it is gone once that write commits.
pub const TAKE_STALE_UPLOADS_SQL: &str = "DELETE FROM object_uploads u
     WHERE u.tenant_id = $1 AND u.chunk_id IN (
         SELECT s.chunk_id FROM object_uploads s
         WHERE s.tenant_id = $1 AND s.heartbeat_at < now() - make_interval(secs => $2)
         LIMIT $3 FOR UPDATE SKIP LOCKED)
     RETURNING u.chunk_id";

/// Claims up to `$3` due rows by moving their next attempt `$2` seconds ahead, and returns
/// each one's new time. Rows another pass holds are skipped, and a claimed row is not due
/// again until its lease ends.
pub const CLAIM_DUE_DELETES_SQL: &str = "UPDATE object_deletes d
     SET next_attempt_at = now() + make_interval(secs => $2)
     WHERE d.tenant_id = $1 AND d.chunk_id IN (
         SELECT q.chunk_id FROM object_deletes q
         WHERE q.tenant_id = $1 AND q.next_attempt_at <= now()
         ORDER BY q.next_attempt_at LIMIT $3 FOR UPDATE SKIP LOCKED)
     RETURNING d.chunk_id, d.next_attempt_at";

/// Locks the claimed rows still there, in chunk-id order (the order every remover locks
/// queue rows in), before `SETTLE_SQL` changes them.
pub const LOCK_CLAIMED_SQL: &str = "SELECT chunk_id FROM object_deletes
     WHERE tenant_id = $1 AND chunk_id = ANY($2::uuid[])
     ORDER BY chunk_id FOR UPDATE";

/// Removes the row of each claimed id `$2` (claimed at `$3`) whose object was deleted (`$4`),
/// and of each other one still at its claimed time: an id still held, or one checked before a
/// re-queue moved its row, keeps a re-queued row. Failed deletes are not in `$2`. The rows are
/// found by key (`chunk_id = ANY`), each one's claimed time and outcome by its position in
/// `$2`: as a join with the arrays, the planner read all of the tenant's queue rows.
pub const SETTLE_SQL: &str = "DELETE FROM object_deletes d
     WHERE d.tenant_id = $1 AND d.chunk_id = ANY($2::uuid[])
       AND (($4::bool[])[array_position($2::uuid[], d.chunk_id)]
            OR d.next_attempt_at = ($3::timestamptz[])[array_position($2::uuid[], d.chunk_id)])";

/// Counts a failed attempt and moves the next one by the backoff: `$3` seconds doubled per
/// earlier attempt, at most `$4` seconds. Each row is found by key (`chunk_id = ANY`).
pub const BACK_OFF_SQL: &str = "UPDATE object_deletes
     SET attempts = attempts + 1,
         next_attempt_at = now() + make_interval(secs => least($4,
             $3 * power(2.0::float8, least(attempts, $5)::float8)))
     WHERE tenant_id = $1 AND chunk_id = ANY($2)
     RETURNING chunk_id, attempts";

/// A row the worker claimed: its id and the time the claim set, which a re-queue moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Claimed {
    #[sqlx(rename = "chunk_id")]
    pub id: Uuid,
    pub next_attempt_at: DateTime<Utc>,
}

/// What one run of the delete worker did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeletePass {
    /// Objects deleted, or found already gone.
    pub deleted: usize,
    /// Objects whose delete failed, or claimed ids whose check failed; each is tried again.
    pub failed: usize,
    /// Claimed ids the check found still held (or re-queued): no object deleted.
    pub held: usize,
    /// Pending uploads found stale and queued.
    pub stale_uploads: usize,
}

impl DeletePass {
    fn add(&mut self, other: Self) {
        self.deleted += other.deleted;
        self.failed += other.failed;
        self.held += other.held;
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
    for tenant in crate::jobs::list_tenants(&state.db).await? {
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

/// Queues the tenant's stale pending uploads, then works through its due rows in batches of
/// `DELETE_BATCH`, each in three short transactions with no transaction open across an S3
/// call: claim (`claim_due_deletes`), check (`check_claimed`), then S3 `DeleteObjects` for the
/// ids the check kept, and settle (`settle_claimed`). A failed check leaves its batch claimed
/// until the lease ends, counts it as failed and ends the pass for the tenant. Safe to run
/// twice: "not found" counts as deleted.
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
        let unused = match check_claimed(&state.db, tenant, &claimed).await {
            Ok(unused) => unused,
            Err(error) => {
                tracing::warn!(error = %error.report(), %tenant, "the unused-chunk check failed; its batch is tried again once the claim's lease ends");
                pass.failed += claimed.len();
                crate::telemetry::count_object_delete_failures(claimed.len());
                break;
            }
        };
        let (deleted, failed) = delete_objects(state, tenant, &unused).await;
        pass.deleted += deleted.len();
        pass.failed += failed.len();
        pass.held += claimed.len() - unused.len();
        settle_claimed(&state.db, tenant, &claimed, &deleted, failed).await?;
        if claimed.len() < DELETE_BATCH {
            break;
        }
    }
    Ok(pass)
}

/// Deletes the objects of `ids` (one S3 `DeleteObjects` per 1,000); answers the ids deleted
/// and the error of each that was not.
async fn delete_objects(
    state: &AppState,
    tenant: TenantId,
    ids: &[Uuid],
) -> (Vec<Uuid>, HashMap<Uuid, BlobError>) {
    let mut deleted = Vec::new();
    let mut failed = HashMap::new();
    if ids.is_empty() {
        return (deleted, failed);
    }
    let prefix = &state.config.blobs.prefix;
    let keys: Vec<ChunkKey> = ids
        .iter()
        .map(|id| ChunkKey::new(prefix, tenant, *id))
        .collect();
    for (key, result) in state.blobs.delete_many(&keys).await {
        let Some(id) = key.chunk_id() else {
            continue;
        };
        match result {
            Ok(()) => deleted.push(id),
            Err(error) => {
                failed.insert(id, error);
            }
        }
    }
    (deleted, failed)
}

/// Moves pending uploads not refreshed for `UPLOAD_STALE_AFTER` to the delete queue, in
/// batches; returns how many.
async fn queue_stale_uploads(db: &Db, tenant: TenantId) -> AppResult<usize> {
    let mut moved = 0;
    loop {
        let mut tx = db.tenant_tx(tenant).await?;
        let stale: Vec<Uuid> = sqlx::query_scalar(TAKE_STALE_UPLOADS_SQL)
            .bind(tenant)
            .bind(UPLOAD_STALE_AFTER.as_secs_f64())
            .bind(sql_count(DELETE_BATCH))
            .fetch_all(&mut *tx)
            .await
            .db("take_stale_uploads")?;
        queue_dropped(&mut tx, tenant, &stale).await?;
        tx.commit().await?;
        moved += stale.len();
        if stale.len() < DELETE_BATCH {
            return Ok(moved);
        }
    }
}

/// Claims up to `DELETE_BATCH` due rows of the tenant for `DELETE_CLAIM_LEASE`, in a
/// transaction that commits before the check and any S3 call.
pub async fn claim_due_deletes(db: &Db, tenant: TenantId) -> AppResult<Vec<Claimed>> {
    let mut tx = db.tenant_tx(tenant).await?;
    let claimed = sqlx::query_as(CLAIM_DUE_DELETES_SQL)
        .bind(tenant)
        .bind(DELETE_CLAIM_LEASE.as_secs_f64())
        .bind(sql_count(DELETE_BATCH))
        .fetch_all(&mut *tx)
        .await
        .db("claim_due_deletes")?;
    tx.commit().await?;
    Ok(claimed)
}

/// Settles a checked batch in one transaction: locks its rows in chunk-id order, removes
/// the rows of the ids in `deleted` (their objects are gone) and of every other claimed id
/// still at its claimed time, and backs off the rows of `failed`, whose objects stay. A row
/// a remover re-queued after the check keeps its new time. Each failure is logged with its
/// attempt count and counted.
pub async fn settle_claimed(
    db: &Db,
    tenant: TenantId,
    claimed: &[Claimed],
    deleted: &[Uuid],
    failed: HashMap<Uuid, BlobError>,
) -> AppResult<()> {
    let settled: Vec<&Claimed> = claimed
        .iter()
        .filter(|row| !failed.contains_key(&row.id))
        .collect();
    let ids: Vec<Uuid> = settled.iter().map(|row| row.id).collect();
    let claimed_at: Vec<DateTime<Utc>> = settled.iter().map(|row| row.next_attempt_at).collect();
    let was_deleted: Vec<bool> = settled
        .iter()
        .map(|row| deleted.contains(&row.id))
        .collect();
    let mut tx = db.tenant_tx(tenant).await?;
    let all: Vec<Uuid> = claimed.iter().map(|row| row.id).collect();
    sqlx::query(LOCK_CLAIMED_SQL)
        .bind(tenant)
        .bind(&all)
        .execute(&mut *tx)
        .await
        .db("lock_claimed")?;
    sqlx::query(SETTLE_SQL)
        .bind(tenant)
        .bind(&ids)
        .bind(&claimed_at)
        .bind(&was_deleted)
        .execute(&mut *tx)
        .await
        .db("settle_claimed")?;
    let mut attempts: Vec<(Uuid, i32)> = Vec::new();
    if !failed.is_empty() {
        let failed_ids: Vec<Uuid> = failed.keys().copied().collect();
        attempts = sqlx::query_as(BACK_OFF_SQL)
            .bind(tenant)
            .bind(&failed_ids)
            .bind(DELETE_BACKOFF_BASE.as_secs_f64())
            .bind(DELETE_BACKOFF_CAP.as_secs_f64())
            .bind(DELETE_BACKOFF_MAX_DOUBLINGS)
            .fetch_all(&mut *tx)
            .await
            .db("back_off_deletes")?;
    }
    tx.commit().await?;
    for (id, attempts) in &attempts {
        if let Some(error) = failed.get(id) {
            tracing::warn!(error = %error_chain(error), %tenant, chunk = %id, attempts, "a chunk delete failed; it is retried after a backoff");
        }
    }
    crate::telemetry::count_object_delete_failures(failed.len());
    Ok(())
}
