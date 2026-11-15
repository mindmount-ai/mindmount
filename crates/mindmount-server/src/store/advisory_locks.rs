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
macro_rules! lock_in_order_sql {
    () => {
        "SELECT count(CASE WHEN t.exclusive
                         THEN pg_advisory_xact_lock(hashtextextended(t.key, 0))
                         ELSE pg_advisory_xact_lock_shared(hashtextextended(t.key, 0)) END)
     FROM unnest($1::text[], $2::bool[]) WITH ORDINALITY AS t(key, exclusive, ord)"
    };
}

const LOCK_IN_ORDER_SQL: &str = lock_in_order_sql!();

/// `LOCK_IN_ORDER_SQL` and the tenant's stored settings in one round trip. The lock count is
/// one row whatever the arrays hold, so the join returns one row. The settings row is read
/// before the statement waits on the locks, not under them. That is fine: `settings::put`
/// takes no path lock, so waiting never protected the settings, and the read is still in the
/// batch's transaction.
pub const LOCK_PATHS_READING_SETTINGS_SQL: &str = concat!(
    "SELECT tenant.settings FROM (",
    lock_in_order_sql!(),
    ") AS locked(taken) CROSS JOIN tenants tenant WHERE tenant.id = $3"
);

/// Takes transaction-scoped advisory locks in path order (ancestors before descendants),
/// so every writer acquires locks in one global order and cannot deadlock. One database
/// round trip, however many paths. A path requested both ways is locked exclusively.
pub async fn lock_paths(
    conn: &mut PgConnection,
    tenant: TenantId,
    exclusive: &[FsPath],
    shared: &[FsPath],
) -> AppResult<()> {
    let (keys, modes) = keys_in_order(tenant, exclusive, shared);
    if keys.is_empty() {
        return Ok(());
    }
    sqlx::query(LOCK_IN_ORDER_SQL)
        .bind(keys)
        .bind(modes)
        .execute(&mut *conn)
        .await
        .db("lock_paths")?;
    Ok(())
}

/// What a two-integer advisory lock (`lock_class`) is taken on. Each class is the first
/// integer of the lock, so a key and a folder with the same name never share a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockClass {
    /// An S3 object key: every transaction that adds or removes a reference to it.
    Key = 1,
    /// A folder whose history rows a transaction starts or ends.
    Folder = 2,
}

/// Takes one class of exclusive locks in the order of the integers locked: the subquery
/// hashes each name, drops repeated hashes and sorts them, and the aggregate takes each lock
/// as its row arrives. A subquery with `DISTINCT` and `ORDER BY` is never merged into the
/// outer query, so the sort runs before any lock (unlike an `ORDER BY` beside the lock call,
/// see `LOCK_IN_ORDER_SQL`).
const LOCK_CLASS_IN_ORDER_SQL: &str = "SELECT count(pg_advisory_xact_lock($1, h.hash))
     FROM (SELECT DISTINCT hashtext($2 || ':' || t.name) AS hash
           FROM unnest($3::text[]) AS t(name)
           ORDER BY hash) h";

/// Takes a transaction-scoped exclusive advisory lock on each of `names` in `class`, in one
/// statement. The locks are taken in the order of the integer each is taken on (the class and
/// the name's hash), with each integer once, so every transaction that locks several takes
/// them in one global order and cannot deadlock on them, even when two names share a hash.
/// The two-integer form `pg_advisory_xact_lock(class, hash)` is a key space that does not
/// overlap the single-bigint path locks of `lock_paths`. Nothing to lock runs no statement.
pub async fn lock_class(
    conn: &mut PgConnection,
    class: LockClass,
    tenant: TenantId,
    names: &[&str],
) -> AppResult<()> {
    if names.is_empty() {
        return Ok(());
    }
    sqlx::query(LOCK_CLASS_IN_ORDER_SQL)
        .bind(class as i32)
        .bind(tenant.to_string())
        .bind(names)
        .execute(&mut *conn)
        .await
        .db("lock_class")?;
    Ok(())
}

/// `lock_paths`, and the tenant's stored settings read in the same statement: a write that
/// needs both saves a round trip.
pub async fn lock_paths_reading_settings(
    conn: &mut PgConnection,
    tenant: TenantId,
    exclusive: &[FsPath],
    shared: &[FsPath],
) -> AppResult<serde_json::Value> {
    let (keys, modes) = keys_in_order(tenant, exclusive, shared);
    sqlx::query_scalar(LOCK_PATHS_READING_SETTINGS_SQL)
        .bind(keys)
        .bind(modes)
        .bind(tenant)
        .fetch_one(&mut *conn)
        .await
        .db("lock_paths_reading_settings")
}

/// The lock keys and their modes in path order (ancestors before descendants); a path
/// requested both ways is exclusive.
fn keys_in_order(
    tenant: TenantId,
    exclusive: &[FsPath],
    shared: &[FsPath],
) -> (Vec<String>, Vec<bool>) {
    let mut wanted: BTreeMap<&str, bool> = BTreeMap::new();
    for path in shared {
        wanted.entry(path.as_str()).or_insert(false);
    }
    for path in exclusive {
        wanted.insert(path.as_str(), true);
    }
    wanted
        .into_iter()
        .map(|(path, is_exclusive)| (lock_key(tenant, path), is_exclusive))
        .unzip()
}
