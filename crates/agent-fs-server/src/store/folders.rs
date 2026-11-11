use std::collections::HashSet;

use agent_fs_proto::api::DeleteFolderResponse;
use agent_fs_proto::ids::NodeId;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::{Access, Need, Target};
use super::audit::{ChangeRecord, RequestContext, record_changes};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::LinkRow;
use super::objects::delete_file_versions;
use super::resolver::{FollowFinal, Resolved};
use super::subtree::{SubtreeRow, in_subtree, subtree};
use crate::app::AppState;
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

async fn delete_subtree(conn: &mut PgConnection, tenant: TenantId, root: &FsPath) -> AppResult<()> {
    let (lower, upper) = root.descendant_bounds();
    sqlx::query(concat!(
        "DELETE FROM nodes WHERE tenant_id = $1 AND ",
        in_subtree!("path")
    ))
    .bind(tenant)
    .bind(root.as_str())
    .bind(&lower)
    .bind(&upper)
    .execute(&mut *conn)
    .await
    .db("delete_subtree")?;
    Ok(())
}

/// `delete` for every deleted file or folder node, `unlink` for every removed link.
async fn record_folder_delete(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    rows: &[SubtreeRow],
    outside_links: &[LinkRow],
) -> AppResult<()> {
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
    record_changes(conn, tenant, request, &records).await?;
    Ok(())
}

/// Deletes the folder at `path` and everything under it in one transaction, all or nothing:
/// the caller needs write access on every carrier in the subtree. Every version of its files
/// goes too, their objects queued for deletion. Links elsewhere that point into it go with
/// it. The caller must hold `fs:write` and have passed `check_requested_path`.
pub async fn delete_folder(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
) -> AppResult<DeleteFolderResponse> {
    let grace = state.config.jobs.object_delete_grace;
    let target = LockPath {
        path,
        follow: FollowFinal::No,
    };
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
                let files: Vec<NodeId> = rows
                    .iter()
                    .filter(|row| row.kind == NodeKind::File)
                    .map(|row| row.id)
                    .collect();
                delete_file_versions(tx, op.tenant, &files, grace).await?;
                delete_subtree(tx, op.tenant, &resolved.physical).await?;
                record_folder_delete(tx, op.tenant, &op.ctx, &rows, &outside_links).await?;
                Ok(DeleteFolderResponse {
                    deleted: files.len() as u64,
                })
            })
        },
    )
    .await
}
