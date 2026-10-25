use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use axum::http::StatusCode;
use futures::TryStreamExt;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, Need};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::blob_rows::blob_object_key;
use super::idempotency::{KeyedOperation, remember};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{NodeRow, locked_version, stored_path};
use super::preconditions::Precondition;
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

pub const READ_CONTENT_SQL: &str = "SELECT content FROM nodes WHERE tenant_id = $1 AND id = $2";

pub async fn read_inline_content(
    conn: &mut PgConnection,
    tenant: Uuid,
    node_id: Uuid,
) -> AppResult<String> {
    Ok(sqlx::query_scalar(READ_CONTENT_SQL)
        .bind(tenant)
        .bind(node_id)
        .fetch_one(&mut *conn)
        .await?)
}

#[derive(sqlx::FromRow)]
struct LinkToFile {
    id: Uuid,
    path: String,
    acl_node_id: Uuid,
}

/// Current content as text: inline, or a UTF-8 blob no larger than `max_blob_bytes`.
pub async fn read_text(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    node: &NodeRow,
    max_blob_bytes: u64,
) -> AppResult<String> {
    let Some(sha) = &node.blob_sha256 else {
        return read_inline_content(conn, tenant, node.id).await;
    };
    if node.size_bytes.unwrap_or(0) as u64 > max_blob_bytes {
        return Err(AppError::too_large(format!(
            "files above {max_blob_bytes} bytes cannot be edited"
        )));
    }
    let key = blob_object_key(conn, tenant, sha).await?;
    let bytes: Vec<u8> = state
        .blobs
        .get(&key, None)
        .await?
        .map_ok(|chunk| chunk.to_vec())
        .try_concat()
        .await?;
    String::from_utf8(bytes).map_err(|_| AppError::invalid_request("file is not UTF-8 text"))
}

/// Deletes the file at `path` (following links on the way, never a link at the path itself).
/// The links that targeted it go with it through the foreign-key cascade; each is audited as
/// an `unlink`.
pub async fn delete_file(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    precondition: Precondition,
) -> AppResult<()> {
    let target = LockPath {
        path,
        follow: FollowFinal::No,
    };
    with_locked_retry(
        state,
        tenant,
        target,
        "the delete",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let mut access = Access::new(tenant, caller);
                if resolved
                    .node
                    .as_ref()
                    .is_some_and(|node| node.kind == NodeKind::Link)
                {
                    access.check(tx, resolved, Need::Write).await?;
                    return Err(AppError::invalid_request(
                        "path is a link; use DELETE /v1/links",
                    ));
                }
                let (node, _) = access
                    .check_existing_file(tx, resolved, Need::Write)
                    .await?;
                let version = locked_version(tx, tenant, node.id).await?;
                precondition.check(Some((node.id, version)))?;
                delete_file_locked(tx, tenant, request, &node, &resolved.physical).await?;
                let operation = KeyedOperation::Delete(path);
                remember(tx, tenant, request, operation, StatusCode::NO_CONTENT, None).await
            })
        },
    )
    .await
}

/// Deletes one file row and audits `delete`, plus `unlink` for every link that targeted it
/// (the foreign-key cascade removes those links). The caller holds the path locks and has
/// checked access and preconditions.
pub async fn delete_file_locked(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    node: &NodeRow,
    physical: &FsPath,
) -> AppResult<()> {
    let links: Vec<LinkToFile> = sqlx::query_as(
        "SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2",
    )
    .bind(tenant)
    .bind(node.id)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(node.id)
        .execute(&mut *conn)
        .await?;
    record_change(
        conn,
        tenant,
        request,
        &ChangeRecord {
            node_id: node.id,
            op: ChangeOp::Delete,
            path: physical,
            old_path: None,
            acl_node_id: node.acl_node_id,
            old_acl_node_id: None,
            content_sha256: node.content_sha256.as_deref(),
            size_bytes: node.size_bytes,
        },
    )
    .await?;
    for link in &links {
        let link_path = stored_path(&link.path)?;
        record_change(
            conn,
            tenant,
            request,
            &ChangeRecord {
                node_id: link.id,
                op: ChangeOp::Unlink,
                path: &link_path,
                old_path: None,
                acl_node_id: link.acl_node_id,
                old_acl_node_id: None,
                content_sha256: None,
                size_bytes: None,
            },
        )
        .await?;
    }
    Ok(())
}
