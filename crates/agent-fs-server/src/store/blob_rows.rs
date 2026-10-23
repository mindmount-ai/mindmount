use sqlx::PgConnection;
use uuid::Uuid;

use crate::blobs::BlobKey;
use crate::error::AppResult;

/// Writer side of the blob lifecycle. Must run inside the write transaction, before the node
/// row references the blob. The upsert locks the `blobs` row until commit, so the
/// unreferenced-blob sweep (`FOR UPDATE SKIP LOCKED`) can't collect it meanwhile.
pub async fn claim_blob(
    conn: &mut PgConnection,
    tenant: Uuid,
    sha256: &[u8],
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
    .await?;
    Ok(BlobKey::from_stored(key))
}
