use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

pub(super) const UNIQUE_VIOLATION: &str = "23505";
/// A violation names the partition's index, whose name Postgres derives from the partition
/// and its columns (`nodes_p7_tenant_id_external_key_idx`), not the parent's `nodes_external_key`.
const EXTERNAL_KEY_INDEX_MARKER: &str = "external_key";
/// Longer keys would exceed what the btree index on `external_key` can hold.
const MAX_EXTERNAL_KEY_BYTES: usize = 512;

pub fn validate_external_key(key: &str) -> AppResult<()> {
    if key.is_empty() {
        return Err(AppError::invalid_request("external key must not be empty"));
    }
    if key.len() > MAX_EXTERNAL_KEY_BYTES {
        return Err(AppError::invalid_request(format!(
            "external key exceeds {MAX_EXTERNAL_KEY_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Whether `error` is the unique index on `external_key` rejecting a key another
/// transaction claimed after our precheck.
pub(crate) fn is_external_key_violation(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|db| {
        db.code().as_deref() == Some(UNIQUE_VIOLATION)
            && db
                .constraint()
                .is_some_and(|name| name.contains(EXTERNAL_KEY_INDEX_MARKER))
    })
}

pub(super) async fn ensure_external_key_free(
    conn: &mut PgConnection,
    tenant: TenantId,
    key: &str,
    physical: &FsPath,
) -> AppResult<()> {
    let holder: Option<String> =
        sqlx::query_scalar("SELECT path FROM nodes WHERE tenant_id = $1 AND external_key = $2")
            .bind(tenant)
            .bind(key)
            .fetch_optional(&mut *conn)
            .await
            .db("ensure_external_key_free")?;
    match holder {
        Some(path) if path != physical.as_str() => Err(AppError::external_key_conflict(key)),
        _ => Ok(()),
    }
}

/// `ensure_external_key_free` cannot see a concurrent writer's uncommitted claim; the unique
/// index then rejects ours.
pub(super) fn external_key_violation(
    operation: &'static str,
    error: sqlx::Error,
    key: Option<&str>,
) -> AppError {
    match key {
        Some(key) if is_external_key_violation(&error) => AppError::external_key_conflict(key),
        _ => AppError::from_db(operation, error),
    }
}
