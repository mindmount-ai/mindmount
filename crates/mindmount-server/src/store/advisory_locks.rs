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

/// What a two-integer advisory lock (`lock_class`) is taken on. Each class is the first
/// integer of the lock, so a key and a folder with the same name never share a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockClass {
    /// An S3 object key: every transaction that adds or removes a reference to it.
    Key = 1,
    /// A folder whose history rows a transaction starts or ends.
    Folder = 2,
}

/// `LOCK_IN_ORDER_SQL` for one class of exclusive locks: `unnest … WITH ORDINALITY` takes
/// them in array order, which `lock_class` sorts.
const LOCK_CLASS_IN_ORDER_SQL: &str =
    "SELECT count(pg_advisory_xact_lock($1, hashtext($2 || ':' || t.name)))
     FROM unnest($3::text[]) WITH ORDINALITY AS t(name, ord)";

/// Takes a transaction-scoped exclusive advisory lock on each of `names` in `class`, in one
/// statement. The names are sorted and deduplicated here, so every transaction that locks
/// several takes them in one global order and cannot deadlock on them. The two-integer form
/// `pg_advisory_xact_lock(class, hash)` is a key space that does not overlap the single-bigint
/// path locks of `lock_paths`. Nothing to lock runs no statement.
pub async fn lock_class(
    conn: &mut PgConnection,
    class: LockClass,
    tenant: TenantId,
    names: &[&str],
) -> AppResult<()> {
    let mut sorted: Vec<&str> = names.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return Ok(());
    }
    sqlx::query(LOCK_CLASS_IN_ORDER_SQL)
        .bind(class as i32)
        .bind(tenant.to_string())
        .bind(&sorted)
        .execute(&mut *conn)
        .await
        .db("lock_class")?;
    Ok(())
}
