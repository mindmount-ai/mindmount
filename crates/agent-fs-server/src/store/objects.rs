//! Version rows and the delete queue: a file's versions own its content, and
//! a version row is deleted only through `delete_versions!`, which queues the row's object
//! for deletion in the same statement. So each object key is in exactly one table at every
//! commit, and nothing ever looks for what is unreferenced.

use std::time::Duration;

use agent_fs_proto::ids::{CarrierId, ChangeId, NodeId};
use sqlx::PgConnection;

use crate::blobs::BlobKey;
use crate::db::Db;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::{Sha256, TenantId, VersionId};

/// SQL: deletes the tenant's (`$1`) version rows that match `condition` and queues each
/// deleted row's object in `object_deletes`, due one grace (`$2`, seconds) after the release
/// so that reads and presigned URLs in flight keep their object. The condition's own
/// parameters start at `$3`. The statement answers how many version rows it deleted.
///
/// The only statement that deletes version rows (`versions::only_delete_versions_deletes_version_rows`
/// scans the sources for any other): releasing an object any other way would leak it.
macro_rules! delete_versions {
    ($condition:literal) => {
        concat!(
            "WITH released AS (DELETE FROM versions WHERE tenant_id = $1 AND ",
            $condition,
            " RETURNING object_key),
 queued AS (INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
            SELECT $1, object_key, now() + make_interval(secs => $2), now() + make_interval(secs => $2)
            FROM released WHERE object_key IS NOT NULL)
 SELECT count(*) FROM released"
        )
    };
}
pub(crate) use delete_versions;

/// Keeps the current version of each node in `$2` before the node is overwritten: marks it
/// superseded (retention then sees it) and moves the node's inline text into it, so the text
/// has one home at a time. A blob version's `content` stays NULL, because a blob node's
/// `content` is NULL.
pub const KEEP_CURRENT_VERSIONS_SQL: &str = "UPDATE versions v SET content = n.content, superseded_at = now()
     FROM nodes n
     WHERE n.tenant_id = $1 AND n.id = ANY($2) AND v.tenant_id = $1 AND v.id = n.current_version_id";

/// Deletes the current version of each node in `$3`, before the node is overwritten.
pub const DROP_CURRENT_VERSIONS_SQL: &str = delete_versions!(
    "id IN (SELECT current_version_id FROM nodes WHERE tenant_id = $1 AND id = ANY($3))"
);

/// Deletes every version of the files in `$3`, current included.
pub const DELETE_FILE_VERSIONS_SQL: &str = delete_versions!("node_id = ANY($3)");

/// The object of version `$2`, by primary key: the one lookup a blob read adds to the read
/// path (spec decision 3).
pub const VERSION_OBJECT_KEY_SQL: &str =
    "SELECT object_key FROM versions WHERE tenant_id = $1 AND id = $2";

/// A file version a write creates. It becomes the node's current version in the same
/// transaction (`nodes.current_version_id = id`).
pub struct NewVersion<'a> {
    pub id: VersionId,
    pub node_id: NodeId,
    /// The `changes` row of the write.
    pub change_id: ChangeId,
    /// The node's carrier at the write; history visibility checks it.
    pub carrier_id: CarrierId,
    /// The uploaded object, for blob content; `None` for inline content.
    pub object_key: Option<&'a BlobKey>,
    pub content_sha256: Sha256,
    pub size_bytes: i64,
}

/// Inserts `versions` in one statement. `content` stays NULL: a current version's inline
/// text lives on its node until an overwrite that keeps the version moves it in.
pub async fn insert_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    versions: &[NewVersion<'_>],
) -> AppResult<()> {
    if versions.is_empty() {
        return Ok(());
    }
    let ids: Vec<VersionId> = versions.iter().map(|v| v.id).collect();
    let node_ids: Vec<NodeId> = versions.iter().map(|v| v.node_id).collect();
    let change_ids: Vec<ChangeId> = versions.iter().map(|v| v.change_id).collect();
    let carrier_ids: Vec<CarrierId> = versions.iter().map(|v| v.carrier_id).collect();
    let object_keys: Vec<Option<&str>> = versions
        .iter()
        .map(|v| v.object_key.map(BlobKey::as_str))
        .collect();
    let shas: Vec<Sha256> = versions.iter().map(|v| v.content_sha256).collect();
    let sizes: Vec<i64> = versions.iter().map(|v| v.size_bytes).collect();
    sqlx::query(
        "INSERT INTO versions (tenant_id, id, node_id, change_id, acl_node_id, object_key,
                               content_sha256, size_bytes)
         SELECT $1, u.id, u.node_id, u.change_id, u.acl_node_id, u.object_key, u.sha, u.size
         FROM unnest($2::uuid[], $3::uuid[], $4::bigint[], $5::uuid[], $6::text[], $7::bytea[],
                     $8::bigint[])
              AS u(id, node_id, change_id, acl_node_id, object_key, sha, size)",
    )
    .bind(tenant)
    .bind(&ids)
    .bind(&node_ids)
    .bind(&change_ids)
    .bind(&carrier_ids)
    .bind(&object_keys)
    .bind(&shas)
    .bind(&sizes)
    .execute(&mut *conn)
    .await
    .db("insert_versions")?;
    Ok(())
}

/// Retires the current versions of files about to be overwritten. Must run **before** their
/// node rows change: it reads each node's current version and inline text. A `kept` node's
/// version stays as a superseded version (its inline text moves in); a `dropped` node's is
/// deleted and its object queued after `grace`. An empty list costs no round trip.
pub async fn retire_current_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    kept: &[NodeId],
    dropped: &[NodeId],
    grace: Duration,
) -> AppResult<()> {
    if !kept.is_empty() {
        sqlx::query(KEEP_CURRENT_VERSIONS_SQL)
            .bind(tenant)
            .bind(kept)
            .execute(&mut *conn)
            .await
            .db("keep_current_versions")?;
    }
    if !dropped.is_empty() {
        sqlx::query_scalar::<_, i64>(DROP_CURRENT_VERSIONS_SQL)
            .bind(tenant)
            .bind(grace.as_secs_f64())
            .bind(dropped)
            .fetch_one(&mut *conn)
            .await
            .db("drop_current_versions")?;
    }
    Ok(())
}

/// Deletes every version of the files `node_ids`, current included, and queues their
/// objects after `grace`. Runs before or with the node rows' delete. An empty list costs
/// no round trip.
pub async fn delete_file_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_ids: &[NodeId],
    grace: Duration,
) -> AppResult<()> {
    if node_ids.is_empty() {
        return Ok(());
    }
    sqlx::query_scalar::<_, i64>(DELETE_FILE_VERSIONS_SQL)
        .bind(tenant)
        .bind(grace.as_secs_f64())
        .bind(node_ids)
        .fetch_one(&mut *conn)
        .await
        .db("delete_file_versions")?;
    Ok(())
}

/// The object of blob version `id`. A missing row, or one without an object, breaks the
/// rule that a blob node's current version owns its object: an internal error.
pub async fn version_object_key(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: VersionId,
) -> AppResult<BlobKey> {
    let key: Option<Option<String>> = sqlx::query_scalar(VERSION_OBJECT_KEY_SQL)
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .db("version_object_key")?;
    key.flatten()
        .map(BlobKey::from_stored)
        .ok_or_else(|| AppError::internal("a blob version has no object"))
}

/// Records `key` as an upload in flight, in its own short transaction, before the first
/// byte is sent: an upload that never commits is then still owned, and is released or goes
/// stale instead of leaking (spec "Uploads: pending rows, no listing").
pub async fn register_upload(db: &Db, tenant: TenantId, key: &BlobKey) -> AppResult<()> {
    let mut tx = db.tenant_tx(tenant).await?;
    sqlx::query("INSERT INTO object_uploads (tenant_id, object_key) VALUES ($1, $2)")
        .bind(tenant)
        .bind(key)
        .execute(&mut *tx)
        .await
        .db("register_upload")?;
    tx.commit().await?;
    Ok(())
}

/// Refreshes the pending row of `key` and answers whether it still exists. A fixed stale age
/// cannot cover a large upload from a slow client, so a running upload proves it is alive
/// instead.
pub async fn heartbeat_upload(db: &Db, tenant: TenantId, key: &BlobKey) -> AppResult<bool> {
    let mut tx = db.tenant_tx(tenant).await?;
    let refreshed = sqlx::query(
        "UPDATE object_uploads SET heartbeat_at = now() WHERE tenant_id = $1 AND object_key = $2",
    )
    .bind(tenant)
    .bind(key)
    .execute(&mut *tx)
    .await
    .db("heartbeat_upload")?
    .rows_affected();
    tx.commit().await?;
    Ok(refreshed == 1)
}

/// Runs `work` while refreshing the pending row of `key` every `every`, the first time one
/// `every` after the start. The heartbeat runs beside `work`, never pausing it.
///
/// A heartbeat that finds the row gone stops `work` (it is dropped) and answers
/// `unavailable`: the stale-upload pass took the row and may already have queued the key, so
/// finishing would create an object no table owns once the queue's delete has run. A
/// heartbeat that fails is only a warning: the row may still be there, and if it goes stale
/// the next heartbeat or the commit's claim refuses the upload.
pub async fn with_heartbeat<T>(
    db: &Db,
    tenant: TenantId,
    key: &BlobKey,
    every: Duration,
    work: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    let expired = async {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            match heartbeat_upload(db, tenant, key).await {
                Ok(true) => {}
                Ok(false) => {
                    return AppError::unavailable("the upload expired before it finished; retry");
                }
                Err(error) => {
                    tracing::warn!(error = %error.report(), "an upload heartbeat failed");
                }
            }
        }
    };
    tokio::select! {
        output = work => output,
        error = expired => Err(error),
    }
}

/// Moves the pending row of `key` to the delete queue, due after `grace`, in one statement.
/// It queues the key only if the row was still pending: a key the stale-upload pass already
/// queued, or a commit claimed, is left to its owner.
pub async fn release_upload(
    db: &Db,
    tenant: TenantId,
    key: &BlobKey,
    grace: Duration,
) -> AppResult<()> {
    let mut tx = db.tenant_tx(tenant).await?;
    sqlx::query(
        "WITH released AS (DELETE FROM object_uploads WHERE tenant_id = $1 AND object_key = $2
                           RETURNING object_key)
         INSERT INTO object_deletes (tenant_id, object_key, delete_after, next_attempt_at)
         SELECT $1, object_key, now() + make_interval(secs => $3), now() + make_interval(secs => $3)
         FROM released",
    )
    .bind(tenant)
    .bind(key)
    .bind(grace.as_secs_f64())
    .execute(&mut *tx)
    .await
    .db("release_upload")?;
    tx.commit().await?;
    Ok(())
}

/// `release_upload` for a request that ends without committing. A failed release is a
/// warning, not the request's error: the row goes stale and the stale-upload pass queues it.
pub async fn abandon_upload(db: &Db, tenant: TenantId, key: &BlobKey, grace: Duration) {
    if let Err(error) = release_upload(db, tenant, key, grace).await {
        tracing::warn!(error = %error.report(), "releasing an abandoned upload failed; it goes stale instead");
    }
}

/// Deletes the pending row of `key` inside the write transaction that makes a version own
/// the key. No row means the upload went stale and its key is already queued (plan
/// decision 6): committing it would give the key two owners, so the write is refused.
pub async fn claim_upload(
    conn: &mut PgConnection,
    tenant: TenantId,
    key: &BlobKey,
) -> AppResult<()> {
    let claimed =
        sqlx::query("DELETE FROM object_uploads WHERE tenant_id = $1 AND object_key = $2")
            .bind(tenant)
            .bind(key)
            .execute(&mut *conn)
            .await
            .db("claim_upload")?
            .rows_affected();
    if claimed == 0 {
        return Err(AppError::unavailable(
            "the upload expired before it was committed; retry",
        ));
    }
    Ok(())
}
