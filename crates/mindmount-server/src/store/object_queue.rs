//! The delete queue of S3 objects (`object_deletes`). An object is queued only by the
//! transaction that removes the last reference to its key, so nothing deletes content by
//! inference and nothing lists the bucket.

use std::time::Duration;

use sqlx::PgConnection;

use super::advisory_locks::{LockClass, lock_class};
use crate::blobs::BlobKey;
use crate::config::Config;
use crate::error::{AppResult, DbContext};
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
     ON CONFLICT DO NOTHING";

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

/// Queues each of `keys` that no node and no version references any more, due after `grace`.
/// The caller has already removed or changed its own reference in this transaction, and adds
/// none: it holds no key lock yet, so this takes them (exactly two statements). The only way
/// a key that a node or a version referenced reaches the queue.
pub async fn release_keys(
    conn: &mut PgConnection,
    tenant: TenantId,
    keys: &[&BlobKey],
    grace: Duration,
) -> AppResult<()> {
    if keys.is_empty() {
        return Ok(());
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
) -> AppResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    sqlx::query(RELEASE_KEYS_SQL)
        .bind(tenant)
        .bind(key_names(keys))
        .bind(grace.as_secs_f64())
        .execute(&mut *conn)
        .await
        .db("release_keys")?;
    Ok(())
}
