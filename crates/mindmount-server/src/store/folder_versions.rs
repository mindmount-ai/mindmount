//! When each folder existed while its parent was versioned (`folder_versions`), so a
//! point-in-time view of a folder reads only its direct children (spec 5, "Folder versions").
//! Folders stay implicit: a folder exists while any entry (a file, a link or an anchor) is
//! under it, and a folder has rows while the effective policy of its parent is on, whatever
//! its own policy.

use mindmount_proto::ids::ChangeId;
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use super::advisory_locks::{LockClass, lock_class};
use super::history_policy::{HistoryPolicy, parent_path};
use super::resolver::Resolved;
use crate::error::{AppResult, DbContext};
use crate::store::ids::TenantId;

/// A folder whose rows a change may start or end, with the policy of its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPolicy {
    pub path: FsPath,
    pub policy: HistoryPolicy,
}

/// The folders above `paths` (on `resolved`'s chain) whose parent is versioned now, each
/// with its parent's policy: the folders a change that adds or removes an entry at those
/// paths may start or end. Empty when no folder on the way has a versioned parent; the
/// write then runs no folder statement and takes no folder lock.
pub fn affected_folders(resolved: &Resolved, paths: &[&FsPath]) -> Vec<FolderPolicy> {
    let mut folders: Vec<FolderPolicy> = Vec::new();
    for path in paths {
        for folder in path.ancestors() {
            let Some(parent) = folder.parent() else {
                continue;
            };
            let Some(policy) = resolved.policies.at(&parent) else {
                continue;
            };
            if folders.iter().all(|known| known.path != folder) {
                folders.push(FolderPolicy {
                    path: folder,
                    policy,
                });
            }
        }
    }
    folders
}

/// Locks `folders` until the transaction ends, so two changes that each remove one of a
/// folder's last two entries (or a create racing the last delete) see each other's result:
/// the second probes after the first commits. Taken after the row locks and before the key
/// locks; nothing to lock runs no statement.
pub async fn lock_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    folders: &[&FsPath],
) -> AppResult<()> {
    let names: Vec<&str> = folders.iter().map(|folder| folder.as_str()).collect();
    lock_class(conn, LockClass::Folder, tenant, &names).await
}

/// Starts each folder that has an entry under it and no open row, and ends each open one
/// with none, as of the change `change`; one statement, run after the change's node writes
/// under the folders' locks. The probe is an index range probe that stops at the first
/// entry, never a count. Also reconciles, at turn-on, rows left open from an earlier period.
pub async fn update_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    change: ChangeId,
    folders: &[FolderPolicy],
) -> AppResult<()> {
    if folders.is_empty() {
        return Ok(());
    }
    let mut paths = Vec::with_capacity(folders.len());
    let mut parents = Vec::with_capacity(folders.len());
    let mut lowers = Vec::with_capacity(folders.len());
    let mut uppers = Vec::with_capacity(folders.len());
    let mut windows = Vec::with_capacity(folders.len());
    let mut policies = Vec::with_capacity(folders.len());
    for folder in folders {
        let (lower, upper) = folder.path.descendant_bounds();
        paths.push(folder.path.as_str());
        parents.push(parent_path(&folder.path));
        lowers.push(lower);
        uppers.push(upper);
        windows.push(i32::from(folder.policy.window_days));
        policies.push(folder.policy.anchor_id);
    }
    sqlx::query(UPDATE_FOLDERS_SQL)
        .bind(tenant)
        .bind(change)
        .bind(&paths)
        .bind(&parents)
        .bind(&lowers)
        .bind(&uppers)
        .bind(&windows)
        .bind(&policies)
        .execute(&mut *conn)
        .await
        .db("update_folders")?;
    Ok(())
}

/// Bounds are passed as columns: under row-level security an index condition must compare
/// with a parameter or a column (see `write::nodes_below`).
pub const UPDATE_FOLDERS_SQL: &str = "WITH f AS (
         SELECT f.path, f.parent_path, f.window_days, f.policy_node_id,
                EXISTS (SELECT 1 FROM nodes n
                        WHERE n.tenant_id = $1 AND n.path > f.lo AND n.path < f.hi
                        LIMIT 1) AS live,
                (SELECT o.change_id FROM folder_versions o
                 WHERE o.tenant_id = $1 AND o.path = f.path AND o.superseded_by IS NULL
                 LIMIT 1) AS open_change
         FROM unnest($3::text[], $4::text[], $5::text[], $6::text[], $7::int[], $8::uuid[])
             AS f(path, parent_path, lo, hi, window_days, policy_node_id)
     ), started AS (
         INSERT INTO folder_versions (tenant_id, path, parent_path, change_id, window_days,
                                      policy_node_id)
         SELECT $1, f.path, f.parent_path, $2, f.window_days, f.policy_node_id
         FROM f WHERE f.live AND f.open_change IS NULL
     )
     UPDATE folder_versions o
     SET superseded_by = $2, expires_at = now() + make_interval(days => o.window_days)
     FROM f
     WHERE o.tenant_id = $1 AND o.path = f.path AND o.change_id = f.open_change
       AND NOT f.live";
