//! When each folder existed while its parent was versioned (`folder_versions`), so a
//! point-in-time view of a folder reads only its direct children (spec 5, "Folder versions").
//! Folders stay implicit: a folder exists while any entry (a file, a link or an anchor) is
//! under it, and a folder has rows while the effective policy of its parent is on, whatever
//! its own policy.

use std::collections::BTreeSet;

use mindmount_proto::ids::ChangeId;
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use super::advisory_locks::{LockClass, lock_class};
use super::history_policy::{ChainPolicies, HistoryPolicy, parent_path, policies_above};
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
    let mut folders = AffectedFolders::default();
    folders.add(&resolved.policies, paths);
    folders.into_vec()
}

/// The folders a request may start or end, gathered from each side of it (the two paths of
/// a move, the links a delete removes), each folder once, with the first policy given for it.
#[derive(Debug, Default)]
pub struct AffectedFolders {
    seen: BTreeSet<FsPath>,
    folders: Vec<FolderPolicy>,
}

impl AffectedFolders {
    /// Adds the folders above `paths` whose parent `policies` versions.
    pub fn add(&mut self, policies: &ChainPolicies, paths: &[&FsPath]) {
        for path in paths {
            for folder in path.ancestors() {
                if self.seen.contains(&folder) {
                    continue;
                }
                let Some(parent) = folder.parent() else {
                    continue;
                };
                let Some(policy) = policies.at(&parent) else {
                    continue;
                };
                self.seen.insert(folder.clone());
                self.folders.push(FolderPolicy {
                    path: folder,
                    policy,
                });
            }
        }
    }

    /// Adds the folders above removed links, whose chains no resolver walked: one statement
    /// reads their policies, none when there is no link.
    pub async fn add_removed_links(
        &mut self,
        conn: &mut PgConnection,
        tenant: TenantId,
        links: &[&FsPath],
    ) -> AppResult<()> {
        if links.is_empty() {
            return Ok(());
        }
        let policies = policies_above(conn, tenant, links).await?;
        self.add(&policies, links);
        Ok(())
    }

    pub fn into_vec(self) -> Vec<FolderPolicy> {
        self.folders
    }
}

/// Locks `folders`, then starts and ends their rows as of `change`: for a change that adds
/// or removes an entry and takes no key lock (a link, an anchor). Nothing to do runs nothing.
pub async fn lock_and_update_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    change: ChangeId,
    folders: &[FolderPolicy],
) -> AppResult<()> {
    let paths: Vec<&FsPath> = folders.iter().map(|folder| &folder.path).collect();
    lock_folders(conn, tenant, &paths).await?;
    update_folders(conn, tenant, change, folders).await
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
/// An ended row records the folder's own carrier then (`ended_carrier`), which decides who
/// sees the folder in the past once it is gone.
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
/// with a parameter or a column (see `write::nodes_below`). An ending folder's own carrier
/// is that of the deepest node on its chain (the folder and the folders above it) as it was
/// before the request: a node there now, or one this request's operation deleted (its
/// recorded carrier) or moved away (its carrier before the move). The anchors a request
/// removes still count, so a restricted folder deleted with its open parent keeps its own
/// carrier; it is computed only for the rows that end.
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
     SET superseded_by = $2, expires_at = now() + make_interval(days => o.window_days),
         ended_carrier = (
             WITH chain AS (
                 SELECT '/' AS path
                 UNION ALL
                 SELECT left(f.path, s.i - 1) FROM generate_series(2, length(f.path)) AS s(i)
                 WHERE substr(f.path, s.i, 1) = '/'
                 UNION ALL
                 SELECT f.path
             ), operation AS (
                 SELECT operation_id FROM changes WHERE tenant_id = $1 AND id = $2
             )
             SELECT x.carrier FROM (
                 SELECT n.path, n.acl_node_id AS carrier FROM nodes n
                 WHERE n.tenant_id = $1 AND n.path IN (SELECT path FROM chain)
                 UNION ALL
                 SELECT c.path, c.acl_node_id FROM changes c
                 WHERE c.tenant_id = $1 AND c.path IN (SELECT path FROM chain)
                   AND c.op = 'delete' AND c.operation_id = (SELECT operation_id FROM operation)
                 UNION ALL
                 SELECT c.old_path, c.old_acl_node_id FROM changes c
                 WHERE c.tenant_id = $1 AND c.old_path IN (SELECT path FROM chain)
                   AND c.op = 'move' AND c.operation_id = (SELECT operation_id FROM operation)
             ) x
             ORDER BY length(x.path) DESC LIMIT 1)
     FROM f
     WHERE o.tenant_id = $1 AND o.path = f.path AND o.change_id = f.open_change
       AND NOT f.live";

/// Removes up to `limit` folder rows whose window passed (`expires_at < now()`, database
/// clock), oldest first; returns how many. They hold no content and no key, so nothing else
/// is locked; a row another transaction holds is skipped until the next pass.
pub async fn remove_expired(
    conn: &mut PgConnection,
    tenant: TenantId,
    limit: i64,
) -> AppResult<u64> {
    let removed = sqlx::query(REMOVE_EXPIRED_FOLDERS_SQL)
        .bind(tenant)
        .bind(limit)
        .execute(&mut *conn)
        .await
        .db("remove_expired_folders")?
        .rows_affected();
    Ok(removed)
}

/// The outer `expires_at` condition is the subquery's again: it keeps the delete on the
/// expiry index too, rather than on all of the tenant's rows.
pub const REMOVE_EXPIRED_FOLDERS_SQL: &str = "DELETE FROM folder_versions o
     WHERE o.tenant_id = $1 AND o.expires_at < now() AND (o.change_id, o.path) IN (
         SELECT e.change_id, e.path FROM folder_versions e
         WHERE e.tenant_id = $1 AND e.expires_at < now()
         ORDER BY e.expires_at LIMIT $2 FOR UPDATE SKIP LOCKED)";
