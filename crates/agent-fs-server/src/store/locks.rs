use std::collections::BTreeMap;

use agent_fs_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::AppResult;

/// The text hashed into the advisory lock key for `path` (`hashtextextended(key, 0)`).
pub fn lock_key(tenant: Uuid, path: &str) -> String {
    format!("{tenant}:{path}")
}

/// Takes transaction-scoped advisory locks in path order (ancestors before descendants),
/// so every writer acquires locks in one global order and cannot deadlock.
/// A path requested both ways is locked exclusively.
pub async fn lock_paths(
    conn: &mut PgConnection,
    tenant: Uuid,
    exclusive: &[FsPath],
    shared: &[FsPath],
) -> AppResult<()> {
    let mut wanted: BTreeMap<&str, bool> = BTreeMap::new();
    for path in shared {
        wanted.entry(path.as_str()).or_insert(false);
    }
    for path in exclusive {
        wanted.insert(path.as_str(), true);
    }
    for (path, is_exclusive) in wanted {
        let sql = if is_exclusive {
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))"
        } else {
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
        };
        sqlx::query(sql)
            .bind(lock_key(tenant, path))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
