//! Writing new chunks: each is registered as a pending upload (`object_uploads`) before its
//! first byte goes to object storage, then written with one plain `PUT`, a few at once. The
//! write that stores the chunks adopts them (removes their rows) in its transaction; a
//! request that ends otherwise queues them for deletion like any dropped id.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use sqlx::PgConnection;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::key::ChunkKey;
use crate::blobs::{BlobError, BlobStore};
use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::object_queue::queue_dropped;
use crate::telemetry;

/// How often a request's pending uploads are refreshed while it runs.
pub const UPLOAD_HEARTBEAT: Duration = Duration::from_secs(60);

/// Registers a batch of new chunk ids, before any of their bytes is written.
const REGISTER_UPLOADS_SQL: &str = "INSERT INTO object_uploads (tenant_id, chunk_id)
     SELECT $1, u.id FROM unnest($2::uuid[]) AS u(id)";
/// Refreshes every pending upload of a request in one statement.
pub const UPLOAD_HEARTBEAT_SQL: &str = "UPDATE object_uploads SET heartbeat_at = now()
     WHERE tenant_id = $1 AND chunk_id = ANY($2::uuid[])";
/// Removes a request's pending uploads, the rows still there.
pub const TAKE_UPLOADS_SQL: &str = "DELETE FROM object_uploads
     WHERE tenant_id = $1 AND chunk_id = ANY($2::uuid[])
     RETURNING chunk_id";

/// The pending uploads of one request: every chunk id it registered, used or not. While it
/// lives, one task refreshes all of their rows in one statement per beat (`heartbeat`); it
/// starts with the first batch, and later batches join its list without restarting its wait.
/// The write that stores the chunks removes the rows in its transaction (`adopt`) and then
/// calls `adopted`.
/// Dropped otherwise, it removes the rows and queues every id (`queue_dropped`) in one small
/// transaction, whatever the write's outcome: an id a committed write holds is queued
/// harmlessly, as the delete worker deletes only ids no row holds.
pub struct ChunkUploads {
    db: Db,
    tenant: TenantId,
    /// Shared with the heartbeat task.
    ids: Arc<Mutex<Vec<Uuid>>>,
    heartbeat_every: Duration,
    heartbeat: Option<AbortOnDropHandle<()>>,
    adopted: bool,
}

impl fmt::Debug for ChunkUploads {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkUploads")
            .field("ids", &self.ids())
            .field("adopted", &self.adopted)
            .finish_non_exhaustive()
    }
}

impl ChunkUploads {
    fn new(db: Db, tenant: TenantId, heartbeat_every: Duration) -> Self {
        Self {
            db,
            tenant,
            ids: Arc::default(),
            heartbeat_every,
            heartbeat: None,
            adopted: false,
        }
    }

    /// Every id registered, in order.
    pub fn ids(&self) -> Vec<Uuid> {
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Registers `ids` in one statement, in a short transaction on a pool connection, and adds
    /// them to the heartbeat's list (starting the heartbeat with the first batch). A request
    /// registers before any locked transaction of its own, so it never waits for a second
    /// connection while it holds locks. An edit ingests inside its locked transaction, but
    /// only content within the inline limit, which registers nothing: a larger edit uploads
    /// after its transaction ends (`edit::edit_file`).
    async fn register(&mut self, ids: &[Uuid]) -> AppResult<()> {
        let mut tx = self.db.tenant_tx(self.tenant).await?;
        sqlx::query(REGISTER_UPLOADS_SQL)
            .bind(self.tenant)
            .bind(ids)
            .execute(&mut *tx)
            .await
            .db("register_uploads")?;
        tx.commit().await?;
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(ids);
        if self.heartbeat.is_none() {
            let beats = heartbeat(
                self.db.clone(),
                self.tenant,
                self.ids.clone(),
                self.heartbeat_every,
            );
            self.heartbeat = Some(AbortOnDropHandle::new(tokio::spawn(beats)));
        }
        Ok(())
    }

    /// Removes every pending upload of the request in the write transaction that stores its
    /// chunks, before the row write that names them: the invariant's adder (b), each row
    /// locked by the delete. A row gone means the delete worker found the upload stale and
    /// queued it, so the write fails (retry): it may have deleted the object.
    pub async fn adopt(&self, conn: &mut PgConnection) -> AppResult<()> {
        let ids = self.ids();
        let taken: Vec<Uuid> = sqlx::query_scalar(TAKE_UPLOADS_SQL)
            .bind(self.tenant)
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await
            .db("adopt_uploads")?;
        if taken.len() == ids.len() {
            return Ok(());
        }
        Err(AppError::unavailable(
            "the upload expired before its write committed; retry",
        ))
    }

    /// The write that adopted the uploads committed: nothing is left to queue. Stops the
    /// heartbeat.
    pub fn adopted(mut self) {
        self.adopted = true;
    }
}

impl Drop for ChunkUploads {
    fn drop(&mut self) {
        self.heartbeat.take();
        let ids = self.ids();
        if self.adopted || ids.is_empty() {
            return;
        }
        let tenant = self.tenant;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(%tenant, "no runtime to queue an upload that did not commit; the delete worker queues it once it is stale");
            return;
        };
        let db = self.db.clone();
        runtime.spawn(async move {
            if let Err(error) = queue_unadopted(&db, tenant, &ids).await {
                tracing::warn!(error = %error.report(), %tenant, "could not queue an upload that did not commit; the delete worker queues it once it is stale");
            }
        });
    }
}

/// Removes the pending uploads' rows still there and queues every id, in one transaction.
async fn queue_unadopted(db: &Db, tenant: TenantId, ids: &[Uuid]) -> AppResult<()> {
    let mut tx = db.tenant_tx(tenant).await?;
    sqlx::query(TAKE_UPLOADS_SQL)
        .bind(tenant)
        .bind(ids)
        .execute(&mut *tx)
        .await
        .db("take_unadopted_uploads")?;
    queue_dropped(&mut tx, tenant, ids).await?;
    tx.commit().await?;
    Ok(())
}

/// Refreshes the pending uploads' `heartbeat_at` every `every`, in one statement for all of
/// `ids` as they are at that beat (batches registered meanwhile join the list), until none of
/// their rows is left (adopted or queued). A failed refresh is logged and tried again at the
/// next beat: the rows go stale only after `UPLOAD_STALE_AFTER` without one.
pub async fn heartbeat(db: Db, tenant: TenantId, ids: Arc<Mutex<Vec<Uuid>>>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let current = ids.lock().unwrap_or_else(PoisonError::into_inner).clone();
        match refresh_uploads(&db, tenant, &current).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(error = %error.report(), %tenant, "could not refresh pending uploads");
            }
        }
    }
}

/// Whether any row was still there to refresh.
async fn refresh_uploads(db: &Db, tenant: TenantId, ids: &[Uuid]) -> AppResult<bool> {
    let mut tx = db.tenant_tx(tenant).await?;
    let refreshed = sqlx::query(UPLOAD_HEARTBEAT_SQL)
        .bind(tenant)
        .bind(ids)
        .execute(&mut *tx)
        .await
        .db("refresh_uploads")?
        .rows_affected();
    tx.commit().await?;
    Ok(refreshed > 0)
}

/// Writes whole chunks to object storage in order, at most `in_flight` `PUT`s at once. Ids
/// are registered `in_flight` at a time (one for a last chunk that needs a new batch), one
/// statement each, before the first chunk that takes one is written. An id of a batch that
/// the content does not use (it ended on a chunk boundary) is adopted with the rest and never
/// written.
pub struct ChunkWriter {
    blobs: Arc<dyn BlobStore>,
    prefix: String,
    tenant: TenantId,
    in_flight: usize,
    uploads: ChunkUploads,
    /// Registered ids no chunk took yet.
    spare: std::vec::IntoIter<Uuid>,
    /// The manifest's ids so far, in order: the chunks written and the ones kept.
    written: Vec<Uuid>,
    puts: JoinSet<Result<(), BlobError>>,
}

impl ChunkWriter {
    pub fn new(
        db: &Db,
        blobs: Arc<dyn BlobStore>,
        prefix: &str,
        tenant: TenantId,
        in_flight: usize,
        heartbeat_every: Duration,
    ) -> Self {
        Self {
            blobs,
            prefix: prefix.to_owned(),
            tenant,
            in_flight: in_flight.max(1),
            uploads: ChunkUploads::new(db.clone(), tenant, heartbeat_every),
            spare: Vec::new().into_iter(),
            written: Vec::new(),
            puts: JoinSet::new(),
        }
    }

    /// Starts the `PUT` of the next chunk once a slot is free, or answers the error of a
    /// `PUT` already failed. `last`: no chunk follows.
    pub async fn write(&mut self, chunk: Bytes, last: bool) -> AppResult<()> {
        let id = match self.spare.next() {
            Some(id) => id,
            None => {
                let size = if last { 1 } else { self.in_flight };
                let batch: Vec<Uuid> = (0..size).map(|_| Uuid::new_v4()).collect();
                self.uploads.register(&batch).await?;
                self.spare = batch.into_iter();
                self.spare
                    .next()
                    .ok_or_else(|| AppError::internal("a registered batch of chunk ids is empty"))?
            }
        };
        while self.puts.len() >= self.in_flight {
            self.join_one().await?;
        }
        let (blobs, key) = (
            self.blobs.clone(),
            ChunkKey::new(&self.prefix, self.tenant, id),
        );
        self.puts.spawn(async move {
            let len = chunk.len() as u64;
            blobs.put(&key, chunk).await?;
            telemetry::record_uploaded_bytes(len);
            Ok(())
        });
        self.written.push(id);
        Ok(())
    }

    /// The next chunk is one the content already holds (a delta's base chunk at the same
    /// position): its id goes in the manifest, and nothing is registered or written.
    pub fn keep(&mut self, id: Uuid) {
        self.written.push(id);
    }

    /// Waits for every `PUT`; answers the chunks' ids in order and their pending uploads.
    pub async fn finish(mut self) -> AppResult<(Vec<Uuid>, ChunkUploads)> {
        while !self.puts.is_empty() {
            self.join_one().await?;
        }
        Ok((self.written, self.uploads))
    }

    async fn join_one(&mut self) -> AppResult<()> {
        match self.puts.join_next().await {
            Some(Ok(put)) => Ok(put?),
            Some(Err(join)) => Err(AppError::internal_from("a chunk upload task", join)),
            None => Ok(()),
        }
    }
}
