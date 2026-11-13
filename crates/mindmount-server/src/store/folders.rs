use std::collections::{HashMap, HashSet};
use std::time::Duration;

use mindmount_proto::api::DeleteFolderResponse;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{NodeKind, VersionKind};
use sqlx::PgConnection;

use super::access::{Access, Need, Target};
use super::audit::{ChangeRecord, RequestContext, record_changes};
use super::folder_versions::{AffectedFolders, lock_folders, update_folders};
use super::history_policy::{HistoryPolicy, subtree_anchors};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::LinkRow;
use super::object_queue::{delete_grace, release_keys};
use super::resolver::{FollowFinal, Resolved};
use super::subtree::{SubtreeRow, WrittenRow, in_subtree, subtree};
use super::versions::{Ending, NewVersion, end_newest_many, record_versions};
use crate::app::AppState;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// `(id, path, carrier)` of every link whose target sits in a subtree. Driven by the
/// `(tenant_id, path)` range on the target side, then `nodes_target`. `$2` is the subtree
/// root, `$3`/`$4` its descendant bounds.
pub const LINKS_INTO_SUBTREE_SQL: &str = concat!(
    "SELECT l.id, l.path, l.acl_node_id FROM nodes t
 JOIN nodes l ON l.tenant_id = t.tenant_id AND l.target_id = t.id
 WHERE t.tenant_id = $1 AND ",
    in_subtree!("t.path")
);

/// Decides, in the concealment order, whether the caller may delete the folder at
/// `resolved`. Both branches check the route first (token paths, links on the way). A file
/// or link the caller cannot read, or a folder they cannot see, does not exist for them;
/// only a visible target gets a structural error.
async fn check_folder_target(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    resolved: &Resolved,
) -> AppResult<()> {
    match access.classify_target(conn, resolved, Need::Read).await? {
        Target::Entry(node, _) => {
            return Err(AppError::invalid_request(if node.kind == NodeKind::Link {
                "path is a link; use DELETE /v1/links"
            } else {
                "path is a file; use DELETE /v1/files"
            }));
        }
        Target::Hidden => return Err(AppError::not_found(&resolved.requested)),
        Target::Folder(_) => {}
    }
    if resolved.physical.is_root() {
        return Err(AppError::invalid_request("the root cannot be deleted"));
    }
    Ok(())
}

/// Links outside the subtree that point into it. The cascade removes them with their
/// targets, so they are collected first for the audit.
async fn links_into_from_outside(
    conn: &mut PgConnection,
    tenant: TenantId,
    root: &FsPath,
    rows: &[SubtreeRow],
) -> AppResult<Vec<LinkRow>> {
    let (lower, upper) = root.descendant_bounds();
    let links: Vec<LinkRow> = sqlx::query_as(LINKS_INTO_SUBTREE_SQL)
        .bind(tenant)
        .bind(root.as_str())
        .bind(&lower)
        .bind(&upper)
        .fetch_all(&mut *conn)
        .await
        .db("links_into_from_outside")?;
    let inside: HashSet<NodeId> = rows.iter().map(|row| row.id).collect();
    Ok(links
        .into_iter()
        .filter(|link| !inside.contains(&link.id))
        .collect())
}

/// Deletes the subtree's rows; returns each one's S3 key and newest version.
async fn delete_subtree(
    conn: &mut PgConnection,
    tenant: TenantId,
    root: &FsPath,
) -> AppResult<HashMap<NodeId, WrittenRow>> {
    let (lower, upper) = root.descendant_bounds();
    let deleted: Vec<WrittenRow> = sqlx::query_as(concat!(
        "DELETE FROM nodes WHERE tenant_id = $1 AND ",
        in_subtree!("path"),
        " RETURNING id, object_key, history_change_id"
    ))
    .bind(tenant)
    .bind(root.as_str())
    .bind(&lower)
    .bind(&upper)
    .fetch_all(&mut *conn)
    .await
    .db("delete_subtree")?;
    Ok(deleted.into_iter().map(|row| (row.id, row)).collect())
}

/// `delete` for every deleted file or folder node, `unlink` for every removed link; returns
/// each node's change.
async fn record_folder_delete(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    rows: &[SubtreeRow],
    outside_links: &[LinkRow],
) -> AppResult<HashMap<NodeId, ChangeId>> {
    let inside = rows.iter().map(|row| match row.kind {
        NodeKind::Link => ChangeRecord::unlink(row.id, &row.path, row.carrier_id),
        NodeKind::File | NodeKind::Dir => ChangeRecord::delete(
            row.id,
            &row.path,
            row.carrier_id,
            row.content_sha256,
            row.size_bytes,
        ),
    });
    let outside = outside_links
        .iter()
        .map(|link| ChangeRecord::unlink(link.id, &link.path, link.carrier_id));
    let records: Vec<ChangeRecord<'_>> = inside.chain(outside).collect();
    Ok(record_changes(conn, tenant, request, &records)
        .await?
        .into_iter()
        .collect())
}

/// A folder delete as its history step needs it, once its rows are deleted and audited.
struct FolderDeleteHistory<'a> {
    resolved: &'a Resolved,
    rows: &'a [SubtreeRow],
    outside_links: &'a [LinkRow],
    deleted: &'a HashMap<NodeId, WrittenRow>,
    changes: &'a HashMap<NodeId, ChangeId>,
}

/// The history statements of a folder delete (spec 5), in the lock order: the folder locks,
/// then one statement for the delete versions of the files versioned now, one to end the
/// newest version of the others, one for the folders (those inside, those above, and those
/// of the links elsewhere that went with their targets), and last one release of every key
/// the subtree held. A delete adds no key reference, so it takes no key lock up front. Each
/// path's policy is evaluated with the anchors inside the subtree.
async fn record_folder_delete_history(
    conn: &mut PgConnection,
    tenant: TenantId,
    history: &FolderDeleteHistory<'_>,
    delete_grace: Duration,
) -> AppResult<()> {
    let FolderDeleteHistory {
        resolved,
        rows,
        outside_links,
        deleted,
        changes,
    } = *history;
    let policies = resolved.policies.with(subtree_anchors(rows, None));
    let mut planned: Vec<(&SubtreeRow, &WrittenRow, ChangeId, Option<HistoryPolicy>)> = Vec::new();
    for row in rows.iter().filter(|row| row.kind == NodeKind::File) {
        let written = deleted
            .get(&row.id)
            .ok_or_else(|| AppError::internal("a deleted file was not returned"))?;
        let change_id = *changes
            .get(&row.id)
            .ok_or_else(|| AppError::internal("a deleted file has no change"))?;
        planned.push((row, written, change_id, policies.at(&row.path)));
    }
    let versions: Vec<NewVersion<'_>> = planned
        .iter()
        .filter_map(|(row, written, change_id, policy)| {
            Some(NewVersion {
                change_id: *change_id,
                node_id: row.id,
                path: &row.path,
                kind: VersionKind::Delete,
                sha: None,
                size: None,
                policy: policy.as_ref()?,
                ends_at_start: true,
                previous: written.history_change_id,
            })
        })
        .collect();
    let endings: Vec<Ending> = planned
        .iter()
        .filter(|(.., policy)| policy.is_none())
        .map(|(row, written, change_id, _)| Ending {
            node: row.id,
            newest: written.history_change_id,
            ending: *change_id,
        })
        .collect();

    let mut folders = AffectedFolders::default();
    let paths: Vec<&FsPath> = rows
        .iter()
        .map(|row| &row.path)
        .chain([&resolved.physical])
        .collect();
    folders.add(&policies, &paths);
    let link_paths: Vec<&FsPath> = outside_links.iter().map(|link| &link.path).collect();
    folders.add_removed_links(conn, tenant, &link_paths).await?;
    let folders = folders.into_vec();
    let folder_paths: Vec<&FsPath> = folders.iter().map(|folder| &folder.path).collect();
    lock_folders(conn, tenant, &folder_paths).await?;
    record_versions(conn, tenant, &versions).await?;
    end_newest_many(conn, tenant, &endings).await?;
    // The folders end with a change of the subtree, never the unlink of a link elsewhere:
    // a point-in-time view shows a gone folder by the carrier its ending change records.
    let last_inside = rows.iter().filter_map(|row| changes.get(&row.id)).max();
    if let Some(&last) = last_inside {
        update_folders(conn, tenant, last, &folders).await?;
    }
    let keys: Vec<&BlobKey> = deleted
        .values()
        .filter_map(|row| row.object_key.as_ref())
        .collect();
    release_keys(conn, tenant, &keys, delete_grace).await?;
    Ok(())
}

/// Deletes the folder at `path` and everything under it in one transaction, all or nothing:
/// the caller needs write access on every carrier in the subtree. Links elsewhere that point
/// into it go with it, and the content in S3 is released in the same transaction. The caller
/// must hold `fs:write` and have passed `check_requested_path`.
pub async fn delete_folder(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
) -> AppResult<DeleteFolderResponse> {
    let target = LockPath {
        path,
        follow: FollowFinal::No,
    };
    let delete_grace = delete_grace(&state.config);
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the delete",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let mut access = op.access();
                check_folder_target(tx, &mut access, resolved).await?;
                let max_nodes = state.config.limits.listing.max_subtree_nodes;
                let rows = subtree(tx, op.tenant, &resolved.physical, max_nodes).await?;
                access.check_subtree_writable(tx, &rows).await?;

                let outside_links =
                    links_into_from_outside(tx, op.tenant, &resolved.physical, &rows).await?;
                let deleted = delete_subtree(tx, op.tenant, &resolved.physical).await?;
                let changes =
                    record_folder_delete(tx, op.tenant, &op.ctx, &rows, &outside_links).await?;
                let history = FolderDeleteHistory {
                    resolved,
                    rows: &rows,
                    outside_links: &outside_links,
                    deleted: &deleted,
                    changes: &changes,
                };
                record_folder_delete_history(tx, op.tenant, &history, delete_grace).await?;
                let deleted = rows.iter().filter(|row| row.kind == NodeKind::File).count();
                Ok(DeleteFolderResponse {
                    deleted: deleted as u64,
                })
            })
        },
    )
    .await
}
