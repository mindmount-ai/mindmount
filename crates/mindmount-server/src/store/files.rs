use futures::TryStreamExt;
use mindmount_proto::ids::NodeId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::Need;
use super::audit::{ChangeRecord, RequestContext, record_changes};
use super::blob_rows::blob_object_key;
use super::idempotency::{KeyedOperation, KeyedOutcome, remember};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{LinkRow, NodeRow, delete_node, locked_version};
use super::preconditions::Precondition;
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

pub const READ_CONTENT_SQL: &str =
    "SELECT content, content_is_text FROM nodes WHERE tenant_id = $1 AND id = $2";

/// A file's content kept in Postgres, with whether the upload rule found it to be text.
#[derive(Debug, sqlx::FromRow)]
pub struct InlineContent {
    #[sqlx(rename = "content")]
    pub bytes: Vec<u8>,
    #[sqlx(rename = "content_is_text")]
    pub is_text: bool,
}

pub async fn read_inline_content(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_id: NodeId,
) -> AppResult<InlineContent> {
    sqlx::query_as(READ_CONTENT_SQL)
        .bind(tenant)
        .bind(node_id)
        .fetch_one(&mut *conn)
        .await
        .db("read_inline_content")
}

/// Current content as text: text kept in Postgres, or a UTF-8 blob no larger than
/// `max_blob_bytes`.
pub async fn read_text(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    node: &NodeRow,
    max_blob_bytes: u64,
) -> AppResult<String> {
    let Some(sha) = &node.blob_sha256 else {
        let content = read_inline_content(conn, tenant, node.id).await?;
        if !content.is_text {
            return Err(AppError::invalid_request("file is not UTF-8 text"));
        }
        // The upload rule checked the bytes before setting the flag; a row that breaks this
        // is a server fault, never a panic.
        return String::from_utf8(content.bytes)
            .map_err(|_| AppError::internal("a text row holds bytes that are not UTF-8"));
    };
    if node.size() > max_blob_bytes {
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
    op: &Operation,
    path: &FsPath,
    precondition: Precondition,
) -> AppResult<()> {
    let retention = state.config.jobs.idempotency_retention;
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
                let version = locked_version(tx, op.tenant, node.id).await?;
                precondition.check(Some((node.id, version)))?;
                delete_file_locked(tx, op.tenant, &op.ctx, node, &resolved.physical).await?;
                let keyed = KeyedOperation::Delete(path);
                remember(
                    tx,
                    op.tenant,
                    &op.ctx,
                    keyed,
                    KeyedOutcome::Deleted,
                    None,
                    retention,
                )
                .await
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
    tenant: TenantId,
    request: &RequestContext,
    node: &NodeRow,
    physical: &FsPath,
) -> AppResult<()> {
    let links: Vec<LinkRow> = sqlx::query_as(
        "SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2",
    )
    .bind(tenant)
    .bind(node.id)
    .fetch_all(&mut *conn)
    .await
    .db("delete_file_locked")?;
    delete_node(conn, tenant, node.id).await?;
    let deleted = ChangeRecord::delete(
        node.id,
        physical,
        node.carrier_id,
        node.content_sha256,
        node.size_bytes,
    );
    let unlinked = links
        .iter()
        .map(|link| ChangeRecord::unlink(link.id, &link.path, link.carrier_id));
    let records: Vec<ChangeRecord<'_>> = std::iter::once(deleted).chain(unlinked).collect();
    record_changes(conn, tenant, request, &records).await?;
    Ok(())
}
