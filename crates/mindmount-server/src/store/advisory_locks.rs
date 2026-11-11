use std::collections::BTreeMap;

use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use crate::error::{AppResult, DbContext};
use crate::store::ids::TenantId;

/// The text hashed into the advisory lock key for `path` (`hashtextextended(key, 0)`).
pub fn lock_key(tenant: TenantId, path: &str) -> String {
    format!("{tenant}:{path}")
}

/// Takes every lock in one statement, in the order of the arrays: `unnest … WITH ORDINALITY`
/// is a function scan that yields its rows in array order, and the aggregate evaluates the
/// lock function once per row as they arrive. An `ORDER BY` in the same query level would not
/// do: Postgres may evaluate a volatile target-list function before the sort.
const LOCK_IN_ORDER_SQL: &str = "SELECT count(CASE WHEN t.exclusive
                         THEN pg_advisory_xact_lock(hashtextextended(t.key, 0))
                         ELSE pg_advisory_xact_lock_shared(hashtextextended(t.key, 0)) END)
     FROM unnest($1::text[], $2::bool[]) WITH ORDINALITY AS t(key, exclusive, ord)";

/// Takes transaction-scoped advisory locks in path order (ancestors before descendants),
/// so every writer acquires locks in one global order and cannot deadlock. One database
/// round trip, however many paths. A path requested both ways is locked exclusively.
pub async fn lock_paths(
    conn: &mut PgConnection,
    tenant: TenantId,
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
    if wanted.is_empty() {
        return Ok(());
    }
    let (keys, modes): (Vec<String>, Vec<bool>) = wanted
        .into_iter()
        .map(|(path, is_exclusive)| (lock_key(tenant, path), is_exclusive))
        .unzip();
    sqlx::query(LOCK_IN_ORDER_SQL)
        .bind(keys)
        .bind(modes)
        .execute(&mut *conn)
        .await
        .db("lock_paths")?;
    Ok(())
}
