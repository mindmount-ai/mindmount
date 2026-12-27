//! Copies by reference (chunked storage spec, section 5): the file at one path written to
//! another through the write path, with the source's content. A large source's manifest
//! (`chunk_ids`, `content_blocks`) is copied as it is, with no object-storage call; an inline
//! source's bytes or text are copied in Postgres.

use mindmount_proto::content_hash::ContentHash;
use mindmount_proto::ids::{ETag, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::Need;
use super::advisory_locks::lock_paths;
use super::idempotency::KeyedOperation;
use super::locking::{LockTarget, Locked, with_locked_retry};
use super::node::{MovedIn, locked_file};
use super::object_queue::queue_dropped;
use super::operation::Operation;
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved, resolve};
use super::write::{
    CopiedContent, HeldContent, WriteContent, WriteKind, WriteOutcome, WriteRequest, WriteSettings,
    write_and_remember,
};
use crate::app::AppState;
use crate::chunks::manifest::Manifest;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::Stored;
use crate::store::ids::TenantId;

/// A copy of the file at `source` to `destination`, with the destination's write fields.
pub struct CopyRequest<'a> {
    /// The requested source path; links on the way and a link at the path are followed, as
    /// a read follows them.
    pub source: &'a FsPath,
    /// The source's tag (`x-mindmount-copy-source-if-match`), a current-version tag: the copy
    /// answers `412` once the source is at another version.
    pub source_if_match: Option<ETag>,
    /// The content hash the copied content must have (`x-mindmount-content-hash`).
    pub expected_hash: Option<ContentHash>,
    /// The requested destination path; written through a link as a `PUT` is.
    pub destination: &'a FsPath,
    pub media_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub executable: Option<bool>,
    pub external_key: Option<String>,
    /// What the destination must be for the copy to go ahead.
    pub precondition: Precondition,
    /// The answer carries the written file's manifest (`?manifest`).
    pub with_manifest: bool,
}

impl CopyRequest<'_> {
    /// The operation a key the copy carries is recorded under: its destination, its source
    /// and the source's tag, since the body is empty.
    pub fn keyed_operation(&self) -> KeyedOperation<'_> {
        KeyedOperation::Copy {
            from: self.source,
            to: self.destination,
            source_tag: self.source_if_match.as_ref(),
        }
    }

    /// The destination's write of `content`.
    fn write<'c>(&'c self, content: &'c CopiedContent<'c>) -> WriteRequest<'c> {
        WriteRequest {
            path: self.destination,
            content: WriteContent::Copied(content),
            media_type: self.media_type.clone(),
            metadata: self.metadata.clone(),
            executable: self.executable,
            external_key: self.external_key.clone(),
            precondition: self.precondition,
            kind: WriteKind::Replace,
            reinsert_node: None,
            with_manifest: self.with_manifest,
        }
    }
}

/// Copies under the locks of both paths, in one transaction: the caller must read the source
/// and write the destination. A source that is missing or that the caller cannot read is
/// `not_found`, the same answer; a folder is `is_a_directory`, as a write of one is. The source
/// row is held `FOR SHARE` until the copy commits (spec section 2: adders hold their source
/// row), so a save of the source, an `UPDATE`, waits; its chunk ids are copied from that row.
/// The rest (history, the change row, the key, the answer) is the write path's.
pub async fn commit_copy(
    state: &AppState,
    op: &Operation,
    copy: &CopyRequest<'_>,
) -> AppResult<WriteOutcome> {
    let settings = WriteSettings::from_config(&state.config);
    let target = LockCopy {
        source: copy.source,
        destination: copy.destination,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the copy",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let LockedCopy {
                    source,
                    destination,
                } = resolved;
                let mut access = op.access();
                access.check_single_file_write(tx, destination).await?;
                let (source_node, _) = access.check_existing_file(tx, source, Need::Read).await?;
                let occupant = destination
                    .node
                    .as_ref()
                    .filter(|node| node.kind == NodeKind::File)
                    .map(|node| node.id);
                let held = lock_rows(tx, op.tenant, occupant, source_node.id, source).await?;
                if let Some(tag) = &copy.source_if_match
                    && *tag != ETag::current(source_node.id, held.version)
                    && !held.moved_in.names(held.version, tag)
                {
                    return Err(AppError::changed_since_read());
                }
                if copy
                    .expected_hash
                    .is_some_and(|hash| hash != held.content.hash)
                {
                    return Err(AppError::content_mismatch());
                }
                let content = CopiedContent {
                    source: copy.source,
                    source_tag: copy.source_if_match.as_ref(),
                    held: held.content,
                };
                let write = copy.write(&content);
                let mut dropped = Vec::new();
                let outcome =
                    write_and_remember(tx, op, &write, destination, &settings, &mut dropped)
                        .await?;
                queue_dropped(tx, op.tenant, &dropped).await?;
                Ok(outcome)
            })
        },
    )
    .await
}

/// Both paths of a copy, resolved and locked in one transaction.
struct LockedCopy {
    source: Resolved,
    destination: Resolved,
}

/// Both paths of a copy: the destination's physical path exclusive, the source's shared, and
/// the ancestors of both shared, in one call so that the global lock order holds. A copy onto
/// its own source locks that path exclusively.
struct LockCopy<'a> {
    source: &'a FsPath,
    destination: &'a FsPath,
}

impl LockTarget for LockCopy<'_> {
    type Locked = LockedCopy;

    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<LockedCopy>> {
        let first_source = resolve(conn, tenant, self.source, FollowFinal::Yes, max_hops).await?;
        let first_destination =
            resolve(conn, tenant, self.destination, FollowFinal::Yes, max_hops).await?;
        let mut shared = first_source.physical.ancestors();
        shared.push(first_source.physical.clone());
        shared.extend(first_destination.physical.ancestors());
        let exclusive = std::slice::from_ref(&first_destination.physical);
        lock_paths(conn, tenant, exclusive, &shared).await?;
        let source = resolve(conn, tenant, self.source, FollowFinal::Yes, max_hops).await?;
        let destination =
            resolve(conn, tenant, self.destination, FollowFinal::Yes, max_hops).await?;
        let changed = source.physical != first_source.physical
            || destination.physical != first_destination.physical;
        Ok((!changed).then_some(LockedCopy {
            source,
            destination,
        }))
    }
}

/// The source's content, read from its row while the copy holds it.
pub(super) struct HeldSource {
    version: Version,
    moved_in: MovedIn,
    pub content: HeldContent,
}

/// The node-row step of a copy, before the write: the destination's file row
/// (`FOR UPDATE`, as the write takes it again) and the source's (`FOR SHARE`), in node-id
/// order, as a restore takes them, so two copies in opposite directions cannot deadlock on
/// them. A copy onto its own source holds that one row `FOR UPDATE`, which the write takes
/// next: a `FOR SHARE` first would make the write upgrade its own lock.
async fn lock_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    destination: Option<NodeId>,
    source: NodeId,
    source_path: &Resolved,
) -> AppResult<HeldSource> {
    if destination == Some(source) {
        return lock_source(
            conn,
            tenant,
            source,
            source_path,
            LOCK_SOURCE_FOR_UPDATE_SQL,
        )
        .await;
    }
    if let Some(id) = destination.filter(|id| *id < source) {
        locked_file(conn, tenant, id).await?;
    }
    let held = lock_source(conn, tenant, source, source_path, LOCK_SOURCE_FOR_SHARE_SQL).await?;
    if let Some(id) = destination.filter(|id| *id > source) {
        locked_file(conn, tenant, id).await?;
    }
    Ok(held)
}

/// The columns of a copy's source row, locked by the clause given.
macro_rules! lock_source_sql {
    ($lock:literal) => {
        concat!(
            "SELECT version, chunk_ids, content_blocks, content_bytes, content_text, \
                    content_hash, size_bytes, moved_in_tags, moved_in_version
             FROM nodes WHERE tenant_id = $1 AND id = $2 AND kind = 'file' ",
            $lock
        )
    };
}

/// A copy's source row, held until the copy commits: a save of the source waits for it.
pub const LOCK_SOURCE_FOR_SHARE_SQL: &str = lock_source_sql!("FOR SHARE");
/// The source row of a copy onto itself, which the write then updates, or of a rename over
/// another file, which then deletes it.
pub const LOCK_SOURCE_FOR_UPDATE_SQL: &str = lock_source_sql!("FOR UPDATE");

#[derive(sqlx::FromRow)]
struct SourceRow {
    version: Version,
    #[sqlx(flatten)]
    moved_in: MovedIn,
    chunk_ids: Option<Vec<Uuid>>,
    content_blocks: Option<Vec<u8>>,
    content_bytes: Option<Vec<u8>>,
    content_text: Option<String>,
    content_hash: Option<ContentHash>,
    size_bytes: Option<i64>,
}

/// Locks the source row with `sql` and reads its content as it is stored: its manifest, its
/// bytes or its text (the column it is in, so its searchable text comes along). The source's
/// path lock keeps the row in place, so a row gone is an internal error, answered as
/// `not_found` all the same.
pub(super) async fn lock_source(
    conn: &mut PgConnection,
    tenant: TenantId,
    source: NodeId,
    source_path: &Resolved,
    sql: &'static str,
) -> AppResult<HeldSource> {
    let row: Option<SourceRow> = sqlx::query_as(sql)
        .bind(tenant)
        .bind(source)
        .fetch_optional(&mut *conn)
        .await
        .db("lock_copy_source")?;
    let row = row.ok_or_else(|| AppError::not_found(&source_path.requested))?;
    let (Some(hash), Some(size)) = (row.content_hash, row.size_bytes) else {
        return Err(AppError::internal("a copied file has no hash or size"));
    };
    let manifest = Manifest::from_columns(row.chunk_ids, row.content_blocks, Some(size))?;
    let stored = match (manifest, row.content_bytes, row.content_text) {
        (Some(manifest), _, _) => Stored::Chunks(manifest),
        (None, Some(bytes), _) => Stored::Bytes(bytes.into()),
        (None, None, Some(text)) => Stored::Text(text),
        (None, None, None) => return Err(AppError::internal("a copied file has no content")),
    };
    Ok(HeldSource {
        version: row.version,
        moved_in: row.moved_in,
        content: HeldContent { stored, hash, size },
    })
}
