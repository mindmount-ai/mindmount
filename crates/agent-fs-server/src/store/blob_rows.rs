use sqlx::PgConnection;

use crate::blobs::BlobKey;
use crate::error::{AppResult, DbContext};
use crate::store::ids::{Sha256, TenantId};

/// Writer side of the blob lifecycle. Must run inside the write transaction, before the node
/// row references the blob. The upsert locks the `blobs` row until commit, so the
/// unreferenced-blob sweep (`FOR UPDATE SKIP LOCKED`) can't collect it meanwhile.
pub async fn claim_blob(
    conn: &mut PgConnection,
    tenant: TenantId,
    sha256: &Sha256,
    uploaded_key: &BlobKey,
    size: i64,
) -> AppResult<BlobKey> {
    let key: String = sqlx::query_scalar(
        "INSERT INTO blobs (tenant_id, sha256, object_key, size_bytes) VALUES ($1, $2, $3, $4)
         ON CONFLICT (tenant_id, sha256) DO UPDATE SET last_used_at = now()
         RETURNING object_key",
    )
    .bind(tenant)
    .bind(sha256)
    .bind(uploaded_key.as_str())
    .bind(size)
    .fetch_one(&mut *conn)
    .await
    .db("claim_blob")?;
    Ok(BlobKey::from_stored(key))
}

pub async fn blob_object_key(
    conn: &mut PgConnection,
    tenant: TenantId,
    sha256: &Sha256,
) -> AppResult<BlobKey> {
    let key: String =
        sqlx::query_scalar("SELECT object_key FROM blobs WHERE tenant_id = $1 AND sha256 = $2")
            .bind(tenant)
            .bind(sha256)
            .fetch_one(&mut *conn)
            .await
            .db("blob_object_key")?;
    Ok(BlobKey::from_stored(key))
}
