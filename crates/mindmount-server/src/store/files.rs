use bytes::Bytes;
use futures::TryStreamExt;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use super::access::{Access, Need};
use super::audit::{ChangeRecord, RequestContext, record_changes};
use super::folder_versions::{AffectedFolders, FolderEnds, lock_folders, update_folders};
use super::idempotency::{KeyedOperation, KeyedOutcome, remember};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{LinkRow, LockedFile, NodeRow, delete_node, locked_file};
use super::object_queue::queue_dropped;
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use super::versions::{HistoryWrites, end_newest, record_version};
use super::write::{Locks, WriteSettings};
use crate::app::AppState;
use crate::chunks::manifest::{Manifest, load_node_manifest};
use crate::chunks::read::stream_range;
use crate::delta::BaseStored;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// A delete names a link at its path: links are removed through their own route.
pub(crate) const LINK_AT_PATH_MESSAGE: &str = "path is a link; use DELETE /v1/links";

pub const READ_CONTENT_SQL: &str =
    "SELECT content_bytes, content_text FROM nodes WHERE tenant_id = $1 AND id = $2";

/// The file's content when it is text, as opposed to its searchable text: by the read rule,
/// `content_text` is the content only when `content_bytes` and `chunk_ids` are both `NULL`.
/// `NULL` for any other row, so text extracted from a document never passes as its content.
/// Reads `n`, the `nodes` row.
pub const TEXT_CONTENT_SQL: &str =
    "CASE WHEN n.content_bytes IS NULL AND n.chunk_ids IS NULL THEN n.content_text END";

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

/// The content of a file kept in Postgres (`chunk_ids` is `NULL`), by the read rule: a
/// file's bytes are `content_bytes` if set, else its chunks if `chunk_ids` is set, else
/// `content_text`. `content_text` is the file's searchable text, which is its content only
/// when the other two are `NULL`; text extracted from a document never reaches a reader
/// through here, because such a file always has `content_bytes` or chunks.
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

/// A file's stored content in one primary-key read of its row: its manifest, or its inline
/// content. A read and a delta write's base both take it.
pub const READ_BASE_SQL: &str = "SELECT chunk_ids, content_blocks, size_bytes, \
     content_bytes, content_text FROM nodes WHERE tenant_id = $1 AND id = $2";

#[derive(sqlx::FromRow)]
struct BaseRow {
    chunk_ids: Option<Vec<uuid::Uuid>>,
    content_blocks: Option<Vec<u8>>,
    size_bytes: Option<i64>,
    content_bytes: Option<Vec<u8>>,
    content_text: Option<String>,
}

/// The stored content of the file `node_id`, by the read rule: its manifest when `chunk_ids`
/// is set, else `content_bytes`, else `content_text`.
pub async fn read_base(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_id: NodeId,
) -> AppResult<BaseStored> {
    let row: BaseRow = sqlx::query_as(READ_BASE_SQL)
        .bind(tenant)
        .bind(node_id)
        .fetch_one(&mut *conn)
        .await
        .db("read_base")?;
    if let Some(manifest) =
        Manifest::from_columns(row.chunk_ids, row.content_blocks, row.size_bytes)?
    {
        return Ok(BaseStored::Chunks(manifest));
    }
    match (row.content_bytes, row.content_text) {
        (Some(bytes), _) => Ok(BaseStored::Inline(Bytes::from(bytes))),
        (None, Some(text)) => Ok(BaseStored::Inline(Bytes::from(text))),
        (None, None) => Err(AppError::internal("file row has no content")),
    }
}

/// Current content as text: text kept in Postgres, or UTF-8 chunks no larger than
/// `max_blob_bytes` in all.
pub async fn read_text(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    node: &NodeRow,
    max_blob_bytes: u64,
) -> AppResult<String> {
    let Some(manifest) = load_node_manifest(conn, tenant, node.id).await? else {
        return match read_inline_content(conn, tenant, node.id).await? {
            InlineContent::Text(text) => Ok(text),
            InlineContent::Bytes(_) => Err(AppError::invalid_request("file is not UTF-8 text")),
        };
    };
    if manifest.size > max_blob_bytes {
        return Err(AppError::too_large(format!(
            "files above {max_blob_bytes} bytes cannot be edited"
        )));
    }
    let prefix = &state.config.blobs.prefix;
    let bytes: Vec<u8> = stream_range(state.blobs.clone(), prefix, tenant, &manifest, None)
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
    let settings = WriteSettings::from_config(&state.config);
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
                let mut dropped = Vec::new();
                delete_and_remember(
                    tx,
                    op,
                    &mut access,
                    resolved,
                    precondition,
                    &settings,
                    &mut dropped,
                )
                .await?;
                queue_dropped(tx, op.tenant, &dropped).await
            })
        },
    )
    .await
}

/// `delete_file` under locks the caller holds on `resolved` (resolved without following a
/// link at the path): the access check, the precondition, the delete, and the answer under
/// the operation's idempotency key. The file's chunk ids go to `dropped`, which the caller
/// queues at the end of its transaction.
pub(crate) async fn delete_and_remember(
    conn: &mut PgConnection,
    op: &Operation,
    access: &mut Access<'_>,
    resolved: &Resolved,
    precondition: Precondition,
    settings: &WriteSettings,
    dropped: &mut Vec<uuid::Uuid>,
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
    access.check_file_removable(conn, node).await?;
    let locked = locked_file(conn, op.tenant, node.id).await?;
    precondition.check(Some((node.id, &locked)))?;
    let deleted = DeletedFile {
        node,
        resolved,
        locked: &locked,
    };
    delete_file_locked(conn, op.tenant, &op.ctx, &deleted, Locks::Own, dropped).await?;
    remember(
        conn,
        op.tenant,
        &op.ctx,
        KeyedOperation::Delete(&resolved.requested),
        KeyedOutcome::Deleted,
        None,
        settings.idempotency_retention,
    )
    .await
}

/// A file a delete removes, as its caller locked it (`locked_file`).
pub struct DeletedFile<'a> {
    pub node: &'a NodeRow,
    /// Where the file is stored (`physical`, which the audit row names), with the history
    /// policy there.
    pub resolved: &'a Resolved,
    /// The row as the caller locked it: its chunk ids and its newest version.
    pub locked: &'a LockedFile,
}

/// What `delete_file_rows` removed: the file's `delete` change, and the links that targeted
/// it, which the foreign-key cascade removed with it.
struct DeletedRows {
    change_id: ChangeId,
    links: Vec<LinkRow>,
}

impl DeletedRows {
    fn link_paths(&self) -> Vec<&FsPath> {
        self.links.iter().map(|link| &link.path).collect()
    }
}

/// Deletes one file row and audits `delete`, plus `unlink` for every link that targeted it
/// (the foreign-key cascade removes those links). No history statement: the caller runs
/// those after its other row writes.
async fn delete_file_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    node: &NodeRow,
    physical: &FsPath,
) -> AppResult<DeletedRows> {
    let links: Vec<LinkRow> = sqlx::query_as(
        "SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2",
    )
    .bind(tenant)
    .bind(node.id)
    .fetch_all(&mut *conn)
    .await
    .db("delete_file_rows")?;
    delete_node(conn, tenant, node.id).await?;
    let delete = ChangeRecord::delete(
        node.id,
        physical,
        node.carrier_id,
        node.content_hash,
        node.size_bytes,
    );
    let unlinked = links
        .iter()
        .map(|link| ChangeRecord::unlink(link.id, &link.path, link.carrier_id));
    let records: Vec<ChangeRecord<'_>> = std::iter::once(delete).chain(unlinked).collect();
    let changes = record_changes(conn, tenant, request, &records).await?;
    let change_id = changes
        .iter()
        .find(|(id, _)| *id == node.id)
        .map(|(_, change)| *change)
        .ok_or_else(|| AppError::internal("the delete recorded no change for its file"))?;
    Ok(DeletedRows { change_id, links })
}

/// Deletes one file (`delete_file_rows`). In a folder versioned now a delete version is
/// recorded, elsewhere the file's newest version is ended; the folders the file or a removed
/// link was the last entry of end. The file's chunk ids go to `dropped`, which the caller
/// queues at the end of its transaction, whatever else holds them. The caller holds the path
/// locks and the row lock, and has checked access and preconditions. Under `Locks::Held` (a
/// folder restore) the caller holds the folder locks too and updates the folder rows itself,
/// those of removed links included. Returns the file's `delete` change.
pub(crate) async fn delete_file_locked(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    deleted: &DeletedFile<'_>,
    locks: Locks,
    dropped: &mut Vec<uuid::Uuid>,
) -> AppResult<ChangeId> {
    let DeletedFile {
        node,
        resolved,
        locked,
    } = *deleted;
    let rows = delete_file_rows(conn, tenant, request, node, &resolved.physical).await?;
    record_delete_history(conn, tenant, deleted, &rows, locks).await?;
    dropped.extend(locked.chunk_ids.iter().flatten().copied());
    Ok(rows.change_id)
}

/// The history statements of a file delete, after its change rows: a delete version in a
/// folder versioned now, else the end of the file's newest version; and the end of the
/// folders the file or a removed link was the last entry of, under their locks.
async fn record_delete_history(
    conn: &mut PgConnection,
    tenant: TenantId,
    deleted: &DeletedFile<'_>,
    rows: &DeletedRows,
    locks: Locks,
) -> AppResult<()> {
    let DeletedFile {
        node,
        resolved,
        locked,
    } = *deleted;
    let mut folders = AffectedFolders::default();
    if locks == Locks::Own {
        folders.add(&resolved.policies, &[&resolved.physical]);
        folders
            .add_removed_links(conn, tenant, &rows.link_paths())
            .await?;
    }
    let folders = folders.into_vec();
    lock_folders(conn, tenant, &folders).await?;
    let mut history = HistoryWrites::default();
    history.delete(
        rows.change_id,
        node.id,
        &resolved.physical,
        resolved.history.as_ref(),
        locked.history_change_id,
    );
    match history.versions.first() {
        Some(version) => record_version(conn, tenant, version).await?,
        None => end_newest(conn, tenant, node.id, locked, rows.change_id).await?,
    }
    update_folders(
        conn,
        tenant,
        rows.change_id,
        &folders,
        FolderEnds::NONE_REMOVED,
    )
    .await
}
