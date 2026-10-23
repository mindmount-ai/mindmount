use std::collections::HashSet;

use agent_fs_proto::api::DeleteFolderResponse;
use agent_fs_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, check, folder_visibility, readable_carrier_ids};
use super::acl::stored_path;
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_changes};
use super::files::{MAX_RESOLVE_ATTEMPTS, resolve_and_lock, wait_before_attempt};
use super::resolver::{FollowFinal, Resolved};
use super::subtree::{SubtreeRow, check_subtree_writable, subtree};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

/// `(id, path, carrier)` of every link whose target sits in a subtree. Driven by the
/// `(tenant_id, path)` range on the target side, then `nodes_target`. `$2` is the subtree
/// root, `$3`/`$4` its descendant bounds.
const LINKS_INTO_SUBTREE_SQL: &str = "SELECT l.id, l.path, l.acl_node_id FROM nodes t
 JOIN nodes l ON l.tenant_id = t.tenant_id AND l.target_id = t.id
 WHERE t.tenant_id = $1 AND (t.path = $2 OR (t.path > $3 AND t.path < $4))";

#[derive(sqlx::FromRow)]
struct LinkRow {
    id: Uuid,
    path: String,
    acl_node_id: Uuid,
}

/// Decides, in the concealment order, whether the caller may delete the folder at
/// `resolved`. Both branches check the route first (token paths, links on the way). A file
/// or link the caller cannot read, or a folder they cannot see, does not exist for them;
/// only a visible target gets a structural error.
async fn check_folder_target(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<()> {
    if let Some(node) = resolved.node.as_ref().filter(|node| node.kind != "dir") {
        check(conn, tenant, caller, resolved, Need::Read).await?;
        return Err(AppError::invalid_request(if node.kind == "link" {
            "path is a link; use DELETE /v1/links"
        } else {
            "path is a file; use DELETE /v1/files"
        }));
    }
    let readable = readable_carrier_ids(conn, tenant, caller).await?;
    if folder_visibility(conn, tenant, caller, resolved, readable.as_deref())
        .await?
        .is_none()
    {
        return Err(AppError::not_found(&resolved.requested));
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
    tenant: Uuid,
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
        .await?;
    let inside: HashSet<Uuid> = rows.iter().map(|row| row.id).collect();
    Ok(links
        .into_iter()
        .filter(|link| !inside.contains(&link.id))
        .collect())
}

async fn delete_subtree(conn: &mut PgConnection, tenant: Uuid, root: &FsPath) -> AppResult<()> {
    let (lower, upper) = root.descendant_bounds();
    sqlx::query(
        "DELETE FROM nodes WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4))",
    )
    .bind(tenant)
    .bind(root.as_str())
    .bind(&lower)
    .bind(&upper)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `delete` for every deleted file or folder node, `unlink` for every removed link.
async fn record_folder_delete(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    rows: &[SubtreeRow],
    outside_links: &[LinkRow],
) -> AppResult<()> {
    let row_paths = rows
        .iter()
        .map(|row| stored_path(&row.path))
        .collect::<AppResult<Vec<_>>>()?;
    let link_paths = outside_links
        .iter()
        .map(|link| stored_path(&link.path))
        .collect::<AppResult<Vec<_>>>()?;
    let inside = rows.iter().zip(&row_paths).map(|(row, path)| ChangeRecord {
        node_id: row.id,
        op: if row.kind == "link" {
            ChangeOp::Unlink
        } else {
            ChangeOp::Delete
        },
        path,
        old_path: None,
        acl_node_id: row.acl_node_id,
        old_acl_node_id: None,
        content_sha256: row.content_sha256.as_deref(),
        size_bytes: row.size_bytes,
    });
    let outside = outside_links
        .iter()
        .zip(&link_paths)
        .map(|(link, path)| ChangeRecord {
            node_id: link.id,
            op: ChangeOp::Unlink,
            path,
            old_path: None,
            acl_node_id: link.acl_node_id,
            old_acl_node_id: None,
            content_sha256: None,
            size_bytes: None,
        });
    let records: Vec<ChangeRecord<'_>> = inside.chain(outside).collect();
    record_changes(conn, tenant, request, &records).await?;
    Ok(())
}

/// Deletes the folder at `path` and everything under it in one transaction, all or nothing:
/// the caller needs write access on every carrier in the subtree. Links elsewhere that point
/// into it go with it. The caller must hold `fs:write` and have passed
/// `check_requested_path`.
pub async fn delete_folder(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
) -> AppResult<DeleteFolderResponse> {
    let max_hops = state.config.limits.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) =
            resolve_and_lock(&mut tx, tenant, path, FollowFinal::No, max_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        check_folder_target(&mut tx, tenant, caller, &resolved).await?;
        let rows = subtree(&mut tx, tenant, &resolved.physical).await?;
        check_subtree_writable(&mut tx, tenant, caller, &rows).await?;

        let outside_links =
            links_into_from_outside(&mut tx, tenant, &resolved.physical, &rows).await?;
        delete_subtree(&mut tx, tenant, &resolved.physical).await?;
        record_folder_delete(&mut tx, tenant, request, &rows, &outside_links).await?;
        tx.commit().await?;
        let deleted = rows.iter().filter(|row| row.kind == "file").count();
        return Ok(DeleteFolderResponse {
            deleted: deleted as u64,
        });
    }
    Err(AppError::unavailable(
        "the path kept changing during the delete; retry",
    ))
}
