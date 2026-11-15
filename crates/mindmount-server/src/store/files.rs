use std::time::Duration;

use futures::TryStreamExt;
use mindmount_proto::ids::NodeId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::{Access, Need};
use super::audit::{ChangeRecord, RequestContext, record_changes};
use super::blob_rows::blob_object_key;
use super::idempotency::{KeyedOperation, KeyedOutcome, remember};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{LinkRow, NodeRow, delete_node, locked_version};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// A delete names a link at its path: links are removed through their own route.
pub(crate) const LINK_AT_PATH_MESSAGE: &str = "path is a link; use DELETE /v1/links";

pub const READ_CONTENT_SQL: &str =
    "SELECT content_bytes, content_text FROM nodes WHERE tenant_id = $1 AND id = $2";

/// The file's content when it is text, as opposed to its searchable text: by the read rule,
/// `content_text` is the content only when `content_bytes` and `blob_sha256` are both `NULL`.
/// `NULL` for any other row, so text extracted from a document never passes as its content.
/// Reads `n`, the `nodes` row.
pub const TEXT_CONTENT_SQL: &str =
    "CASE WHEN n.content_bytes IS NULL AND n.blob_sha256 IS NULL THEN n.content_text END";

/// A file's content kept in Postgres: the original bytes of a binary file, or the text of a
/// text file.
#[derive(Debug)]
pub enum InlineContent {
    Bytes(Vec<u8>),
    Text(String),
}

impl InlineContent {
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Text(text) => text.into_bytes(),
        }
    }
}

/// The content of a file kept in Postgres (`blob_sha256` is `NULL`), by the read rule: a
/// file's bytes are `content_bytes` if set, else the S3 blob if `blob_sha256` is set, else
/// `content_text`. `content_text` is the file's searchable text, which is its content only
/// when the other two are `NULL`; text extracted from a document never reaches a reader
/// through here, because such a file always has `content_bytes` or a blob.
pub async fn read_inline_content(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_id: NodeId,
) -> AppResult<InlineContent> {
    let (bytes, text): (Option<Vec<u8>>, Option<String>) = sqlx::query_as(READ_CONTENT_SQL)
        .bind(tenant)
        .bind(node_id)
        .fetch_one(&mut *conn)
        .await
        .db("read_inline_content")?;
    match (bytes, text) {
        (Some(bytes), _) => Ok(InlineContent::Bytes(bytes)),
        (None, Some(text)) => Ok(InlineContent::Text(text)),
        (None, None) => Err(AppError::internal("file row has no content in Postgres")),
    }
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
        return match read_inline_content(conn, tenant, node.id).await? {
            InlineContent::Text(text) => Ok(text),
            InlineContent::Bytes(_) => Err(AppError::invalid_request("file is not UTF-8 text")),
        };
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
                delete_and_remember(tx, op, &mut access, resolved, precondition, retention).await
            })
        },
    )
    .await
}

/// `delete_file` under locks the caller holds on `resolved` (resolved without following a
/// link at the path): the access check, the precondition, the delete, and the answer under
/// the operation's idempotency key.
pub(crate) async fn delete_and_remember(
    conn: &mut PgConnection,
    op: &Operation,
    access: &mut Access<'_>,
    resolved: &Resolved,
    precondition: Precondition,
    retention: Duration,
) -> AppResult<()> {
    if resolved
        .node
        .as_ref()
        .is_some_and(|node| node.kind == NodeKind::Link)
    {
        access.check(conn, resolved, Need::Write).await?;
        return Err(AppError::invalid_request(LINK_AT_PATH_MESSAGE));
    }
    let (node, _) = access
        .check_existing_file(conn, resolved, Need::Write)
        .await?;
    let version = locked_version(conn, op.tenant, node.id).await?;
    precondition.check(Some((node.id, version)))?;
    delete_file_locked(conn, op.tenant, &op.ctx, node, &resolved.physical).await?;
    remember(
        conn,
        op.tenant,
        &op.ctx,
        KeyedOperation::Delete(&resolved.requested),
        KeyedOutcome::Deleted,
        None,
        retention,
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
