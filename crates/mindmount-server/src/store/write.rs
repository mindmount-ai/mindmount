use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{CarrierId, ChangeId, ETag, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, Manifest as WireManifest, NodeKind, VersionKind};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use super::access::{Readable, readable_carrier_ids};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::external_key::{UNIQUE_VIOLATION, ensure_external_key_free, external_key_violation};
use super::folder_versions::{FolderEnds, affected_folders, lock_folders, update_folders};
use super::history_policy::HistoryPolicy;
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{LockedFile, NodeRow, fetch_node, locked_file};
use super::object_queue::{dropped_ids, queue_dropped};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use super::settings;
use super::versions::{
    MergeOutcome, NewVersion, end_newest, lock_source, record_version, try_merge,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::chunks::manifest::{Manifest, wire_manifest};
use crate::config::Config;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::{Ingested, Stored};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;
use mindmount_proto::content_hash::ContentHash;
use uuid::Uuid;

/// One file write, as `commit_write` and `write_locked` take it.
pub struct WriteRequest<'a> {
    /// The requested path; links on the way and a link at the path are followed.
    pub path: &'a FsPath,
    /// The new content: ingested from the request, or a version's own content (a restore).
    pub content: WriteContent<'a>,
    /// Replaces the stored media type; `None` keeps it (a new file then has none).
    pub media_type: Option<String>,
    /// Replaces the stored metadata object; `None` keeps it (a new file gets `{}`).
    pub metadata: Option<serde_json::Value>,
    /// Sets whether the file is executable; `None` keeps it (a new file is not).
    pub executable: Option<bool>,
    /// Sets the external key; `None` keeps the stored one.
    pub external_key: Option<String>,
    /// What the file must be for the write to go ahead.
    pub precondition: Precondition,
    pub kind: WriteKind,
    /// A new file is inserted with this id: a restore that brings a deleted file back
    /// (an undelete), so its versions continue. Ignored when the path holds a file.
    pub reinsert_node: Option<NodeId>,
    /// The answer carries the written file's manifest (`?manifest` on a `PUT`, a `PATCH` or
    /// a copy), and so does the answer recorded under the request's key.
    pub with_manifest: bool,
}

impl WriteRequest<'_> {
    /// The operation a key the write carries is recorded under.
    fn keyed_operation(&self) -> KeyedOperation<'_> {
        match self.content {
            WriteContent::Copied(copied) => KeyedOperation::Copy {
                from: copied.source,
                to: self.path,
                source_tag: copied.source_tag,
            },
            WriteContent::Ingested(_) | WriteContent::FromVersion(_) => {
                self.kind.keyed_operation(self.path)
            }
        }
    }
}

/// Where a write's content comes from.
#[derive(Debug, Clone, Copy)]
pub enum WriteContent<'a> {
    /// The request's body, already ingested (kept in Postgres or this request's own upload).
    Ingested(&'a Ingested),
    /// The content of the version this change started (a restore): in the write
    /// transaction, after the node lock, the version is locked `FOR SHARE` and re-read (gone:
    /// `not_found`), and its manifest is copied or its inline bytes are, whatever the current
    /// inline limit. No pending upload and no S3 call.
    FromVersion(ChangeId),
    /// A copy's source content, read from the source file's row, which the copy holds locked
    /// until it commits (`store::copy`). No pending upload and no S3 call.
    Copied(&'a CopiedContent<'a>),
}

/// What a copy writes: the source file's content, and the source as the copy named it.
#[derive(Debug)]
pub struct CopiedContent<'a> {
    pub source: &'a FsPath,
    /// The source's tag the copy was conditional on, if any.
    pub source_tag: Option<&'a ETag>,
    pub held: HeldContent,
}

/// What a write does to a file, which decides its audit op and the operation a key it
/// carries is recorded under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    /// The body replaces the file, or creates it.
    Replace,
    /// The result of a delta against the file's version (a delta write): a save, as `Replace`.
    Patch,
    /// A text edit of the file.
    Edit,
    /// The content a file had at a moment, written back (spec 9). Never merged into.
    Restore,
}

impl WriteKind {
    /// The audit op of a write that `created` the file or changed an existing one.
    pub fn change_op(self, created: bool) -> ChangeOp {
        match self {
            Self::Replace | Self::Patch if created => ChangeOp::Create,
            Self::Replace | Self::Patch => ChangeOp::Write,
            Self::Edit => ChangeOp::Edit,
            Self::Restore => ChangeOp::Restore,
        }
    }

    /// A delta write answers as a `PUT` does, but is keyed as its own operation. A restore
    /// takes no idempotency key; it answers as a `PUT` would.
    fn keyed_operation(self, requested: &FsPath) -> KeyedOperation<'_> {
        match self {
            Self::Patch => KeyedOperation::Patch(requested),
            Self::Replace | Self::Edit | Self::Restore => KeyedOperation::Put(requested),
        }
    }
}

pub struct WriteOutcome {
    pub node: NodeRow,
    pub created: bool,
    /// The write's change.
    pub change_id: ChangeId,
    /// The written file's manifest, when the write asked for it (`with_manifest`).
    pub manifest: Option<WireManifest>,
}

/// A write's answer: its entry, and the written file's manifest when the request asked for
/// it. The handler answers it and a key records it, so a replay answers the same.
#[derive(Debug, Serialize, Deserialize)]
pub struct WrittenAnswer {
    #[serde(flatten)]
    pub meta: EntryMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<WireManifest>,
}

/// Who takes a write's folder locks, starts or ends its folders' rows and queues the chunk
/// ids it drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Locks {
    /// The write itself, in the lock order.
    Own,
    /// A folder restore, which took every node row, version and folder lock its files need
    /// before the first of them and updates the folder rows once after the last: the write
    /// takes none again and leaves the folder rows to it.
    Held,
}

impl WriteOutcome {
    /// A new file or a replaced one, as the handler answers it and a key records it.
    pub fn keyed_outcome(&self) -> KeyedOutcome {
        if self.created {
            KeyedOutcome::Created
        } else {
            KeyedOutcome::Updated
        }
    }

    /// The entry `PUT` answers, shown at the requested path.
    pub fn entry(&self, requested: &FsPath) -> EntryMeta {
        self.node.to_entry_after_change(requested)
    }

    /// The answer `PUT` gives: the entry at the requested path, and the manifest if asked.
    pub fn answer(&self, requested: &FsPath) -> WrittenAnswer {
        WrittenAnswer {
            meta: self.entry(requested),
            manifest: self.manifest.clone(),
        }
    }
}

/// What every write transaction takes from the configuration, read once per request.
#[derive(Debug, Clone, Copy)]
pub struct WriteSettings {
    /// How long a keyed write's result is replayed to a retry.
    pub idempotency_retention: Duration,
}

impl WriteSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            idempotency_retention: config.jobs.idempotency_retention,
        }
    }
}

/// A row of the `nodes_below` query: the new path it answers for and the node found below it.
/// Decoded from a column set (`nodes_below`) or from the batch prefetch's `jsonb`.
#[derive(sqlx::FromRow, serde::Deserialize)]
pub(crate) struct NodeBelowRow {
    new_path: String,
    carrier_id: CarrierId,
    path: FsPath,
}

impl NodeBelowRow {
    /// The new path and the node found below it.
    pub(crate) fn into_entry(self) -> (String, NodeBelow) {
        (
            self.new_path,
            NodeBelow {
                carrier_id: self.carrier_id,
                path: self.path,
            },
        )
    }
}

/// The paths, lower bounds and upper bounds `nodes_below_sql!` takes as `$2`, `$3` and `$4`.
pub(crate) fn below_bounds<'p>(
    new_paths: &[&'p FsPath],
) -> (Vec<&'p str>, Vec<String>, Vec<String>) {
    let raw = new_paths.iter().map(|path| path.as_str()).collect();
    let (lowers, uppers) = new_paths
        .iter()
        .map(|path| path.descendant_bounds())
        .unzip();
    (raw, lowers, uppers)
}

/// A node under a new file's path, preferring one the caller can read.
pub struct NodeBelow {
    pub carrier_id: CarrierId,
    pub path: FsPath,
}

/// SQL: for each new physical path with nodes under it, one such node, preferring one the
/// caller can read. `$1` the tenant, `$2` the paths, `$3` and `$4` their descendant bounds,
/// `$5` the readable carriers. A literal, so the batch's prefetch statement holds it
/// unchanged (`concat!`). Bounds are computed in Rust and passed as columns: under row-level
/// security an index condition must compare against a parameter or column, never an
/// expression like `p || '/'`.
macro_rules! nodes_below_sql {
    () => {
        "SELECT u.p AS new_path, d.acl_node_id AS carrier_id, d.path
         FROM unnest($2::text[], $3::text[], $4::text[]) AS u(p, lo, hi)
         CROSS JOIN LATERAL (
             SELECT n.acl_node_id, n.path FROM nodes n
             WHERE n.tenant_id = $1 AND n.path > u.lo AND n.path < u.hi
             ORDER BY n.acl_node_id = ANY($5::uuid[]) DESC LIMIT 1
         ) d"
    };
}
pub(crate) use nodes_below_sql;

/// For each new physical path with nodes under it, one such node (`nodes_below_sql!`).
pub async fn nodes_below(
    conn: &mut PgConnection,
    tenant: TenantId,
    new_paths: &[&FsPath],
    readable: &Readable,
) -> AppResult<HashMap<String, NodeBelow>> {
    if new_paths.is_empty() {
        return Ok(HashMap::new());
    }
    let (raw, lowers, uppers) = below_bounds(new_paths);
    let rows: Vec<NodeBelowRow> = sqlx::query_as(nodes_below_sql!())
        .bind(tenant)
        .bind(&raw)
        .bind(&lowers)
        .bind(&uppers)
        .bind(preferred_carriers(readable))
        .fetch_all(&mut *conn)
        .await
        .db("nodes_below")?;
    Ok(rows.into_iter().map(NodeBelowRow::into_entry).collect())
}

/// The carriers `nodes_below_sql!` prefers. Only orders the candidates: under `All` every
/// node is readable, so none is preferred.
pub(crate) fn preferred_carriers(readable: &Readable) -> &[CarrierId] {
    match readable {
        Readable::All => &[],
        Readable::Only(ids) => ids.as_slice(),
    }
}

/// `nodes_below` for one path.
pub async fn node_below(
    conn: &mut PgConnection,
    tenant: TenantId,
    path: &FsPath,
    readable: &Readable,
) -> AppResult<Option<NodeBelow>> {
    Ok(nodes_below(conn, tenant, &[path], readable)
        .await?
        .remove(path.as_str()))
}

/// A new file cannot sit where nodes exist below it. The error names a descendant, so it is
/// revealed only if the caller can read it; otherwise it carries the obstruction and the
/// concealment rule decides.
pub fn reject_nodes_below(
    resolved: &Resolved,
    below: Option<&NodeBelow>,
    readable: &Readable,
) -> AppResult<()> {
    let Some(node) = below else {
        return Ok(());
    };
    let error = AppError::is_a_directory(&resolved.requested);
    if readable.allows(node.carrier_id) {
        return Err(error);
    }
    Err(error.obstructed_by(resolved.obstruction(node.carrier_id, node.path.clone())))
}

/// Records, for a keyed request, the answer `PUT` gives (`WriteOutcome::keyed_outcome` and
/// `WriteOutcome::answer`, as the handler answers it).
async fn remember_write(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    outcome: &WriteOutcome,
    write: &WriteRequest<'_>,
    retention: Duration,
) -> AppResult<()> {
    if request.idempotency_key.is_none() {
        return Ok(());
    }
    let body = to_json(&outcome.answer(write.path))?;
    let operation = write.keyed_operation();
    remember(
        conn,
        tenant,
        request,
        operation,
        outcome.keyed_outcome(),
        Some(&body),
        retention,
    )
    .await
}

/// Writes `write` in one locked transaction: the route and write checks, the precondition,
/// the content, its audit row, and the answer under the request's idempotency
/// key. The caller must hold `fs:write`.
pub async fn commit_write(
    state: &AppState,
    op: &Operation,
    write: &WriteRequest<'_>,
) -> AppResult<WriteOutcome> {
    let settings = WriteSettings::from_config(&state.config);
    with_locked_retry(
        state,
        op.tenant,
        write_target(write),
        "the write",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_single_file_write(tx, resolved).await?;
                let mut dropped = Vec::new();
                let outcome =
                    write_and_remember(tx, op, write, resolved, &settings, &mut dropped).await?;
                queue_dropped(tx, op.tenant, &dropped).await?;
                Ok(outcome)
            })
        },
    )
    .await
}

/// What `commit_buffered_write` did.
pub enum BufferedCommit {
    /// Boxed: a written outcome is large, the other answer is a number.
    Written(Box<WriteOutcome>),
    /// The content is inline but over the tenant's inline limit, as read under the locks.
    /// Nothing was written. The caller uploads the content and commits it with
    /// `commit_write`, so no object storage call runs while the path locks are held.
    OverInlineLimit { inline_max_bytes: usize },
}

/// `commit_write` for content held inline against the ceiling `max_inline_setting` rather
/// than the tenant's own inline limit, which nobody has read yet: the transaction reads it
/// after the access checks, under the locks. A small `PUT` thus resolves its path once, with
/// no read-only transaction before its body is read.
pub async fn commit_buffered_write(
    state: &AppState,
    op: &Operation,
    write: &WriteRequest<'_>,
) -> AppResult<BufferedCommit> {
    let settings = WriteSettings::from_config(&state.config);
    with_locked_retry(
        state,
        op.tenant,
        write_target(write),
        "the write",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_single_file_write(tx, resolved).await?;
                if let WriteContent::Ingested(content) = write.content
                    && let Some(inline_max_bytes) =
                        over_inline_limit(tx, state, op.tenant, content).await?
                {
                    // Nothing is written yet: the commit that follows ends the transaction
                    // as a rollback would, and releases the locks.
                    return Ok(BufferedCommit::OverInlineLimit { inline_max_bytes });
                }
                let mut dropped = Vec::new();
                let outcome =
                    write_and_remember(tx, op, write, resolved, &settings, &mut dropped).await?;
                queue_dropped(tx, op.tenant, &dropped).await?;
                Ok(BufferedCommit::Written(Box::new(outcome)))
            })
        },
    )
    .await
}

/// The paths a single-file write locks: its own, following a link at the path.
fn write_target<'a>(write: &WriteRequest<'a>) -> LockPath<'a> {
    LockPath {
        path: write.path,
        follow: FollowFinal::Yes,
    }
}

/// The tenant's inline limit when inline `content` is over it. Content in object storage, or
/// empty, is within any limit and needs no settings read.
async fn over_inline_limit(
    conn: &mut PgConnection,
    state: &AppState,
    tenant: TenantId,
    content: &Ingested,
) -> AppResult<Option<usize>> {
    if matches!(content.stored, Stored::Chunks(_)) || content.size == 0 {
        return Ok(None);
    }
    let limit = settings::effective(conn, tenant, &state.config.limits.tenant_defaults)
        .await?
        .inline_max_bytes;
    Ok((content.size > limit as u64).then_some(limit))
}

/// Writes under the locks and records the answer under the request's idempotency key. The
/// caller has checked the caller's access to `resolved`, and queues `dropped` at the end of
/// its transaction (`queue_dropped`).
pub(crate) async fn write_and_remember(
    conn: &mut PgConnection,
    op: &Operation,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    settings: &WriteSettings,
    dropped: &mut Vec<Uuid>,
) -> AppResult<WriteOutcome> {
    let outcome = write_locked(conn, op, write, resolved, Locks::Own, dropped).await?;
    remember_write(
        conn,
        op.tenant,
        &op.ctx,
        &outcome,
        write,
        settings.idempotency_retention,
    )
    .await?;
    Ok(outcome)
}

/// A new file cannot sit where nodes exist below it. The error names a descendant, so it is
/// revealed only if the caller can read one: prefer a readable descendant, and otherwise let
/// the concealment middleware answer `not_found`.
async fn reject_implicit_folder(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<()> {
    let readable = readable_carrier_ids(conn, tenant, caller).await?;
    let below = node_below(conn, tenant, &resolved.physical, &readable).await?;
    reject_nodes_below(resolved, below.as_ref(), &readable)
}

/// The write's content as the node row stores it: exactly one of `text`, `binary` and
/// `chunks` is set, and a write sets the other two to NULL in the same statement.
struct StoredContent<'a> {
    /// Text kept in Postgres (`content_text`).
    text: Option<&'a str>,
    /// Binary bytes kept in Postgres (`content_bytes`).
    binary: Option<&'a [u8]>,
    /// This request's own chunks, or the manifest a restore copies, for content in S3.
    chunks: Option<&'a Manifest>,
    /// The chunks' block hashes, packed as `content_blocks` stores them.
    blocks: Option<Vec<u8>>,
    hash: ContentHash,
    size: i64,
}

impl StoredContent<'_> {
    fn chunk_ids(&self) -> Option<&[Uuid]> {
        self.chunks.map(|manifest| manifest.ids.as_slice())
    }
}

/// The columns `content` is stored in. An upload is always its own chunks: identical content
/// is never shared.
fn stored_content(content: &Ingested) -> AppResult<StoredContent<'_>> {
    let size = i64::try_from(content.size)
        .map_err(|_| AppError::too_large("file size does not fit in a signed 64-bit integer"))?;
    Ok(columns(&content.stored, content.hash, size))
}

fn columns(stored: &Stored, hash: ContentHash, size: i64) -> StoredContent<'_> {
    let (text, binary, chunks) = match stored {
        Stored::Text(text) => (Some(text.as_str()), None, None),
        Stored::Bytes(bytes) => (None, Some(bytes.as_ref()), None),
        Stored::Chunks(manifest) => (None, None, Some(manifest)),
    };
    StoredContent {
        text,
        binary,
        chunks,
        blocks: chunks.map(|manifest| manifest.blocks.to_packed()),
        hash,
        size,
    }
}

/// Content read from a row the write's transaction holds locked: a restore's source version
/// (its manifest, or its inline bytes stored as the upload rule stores them, text or binary,
/// whatever the current inline limit), or a copy's source file (its manifest, bytes or text,
/// as that row stores them).
#[derive(Debug)]
pub struct HeldContent {
    pub stored: Stored,
    pub hash: ContentHash,
    pub size: i64,
}

impl HeldContent {
    fn columns(&self) -> StoredContent<'_> {
        columns(&self.stored, self.hash, self.size)
    }

    /// Locks the version `change_id` `FOR SHARE` and reads its content (`versions::lock_source`):
    /// the row its chunk ids are copied from stays locked until the write commits.
    async fn lock(
        conn: &mut PgConnection,
        tenant: TenantId,
        change_id: ChangeId,
    ) -> AppResult<Self> {
        let source = lock_source(conn, tenant, change_id).await?;
        let (Some(hash), Some(size)) = (source.content_hash, source.size_bytes) else {
            return Err(AppError::internal("a restored version has no hash or size"));
        };
        let manifest = Manifest::from_columns(source.chunk_ids, source.content_blocks, Some(size))?;
        let stored = match (manifest, source.content) {
            (Some(manifest), _) => Stored::Chunks(manifest),
            (None, Some(bytes)) => Stored::inline(bytes),
            (None, None) => return Err(AppError::internal("a restored version has no content")),
        };
        Ok(Self { stored, hash, size })
    }
}

/// A write's content once it is known: the request's, a locked version's, or a copy's.
enum Content<'a> {
    Ingested(&'a Ingested),
    Restored(HeldContent),
    Copied(&'a HeldContent),
}

impl Content<'_> {
    fn columns(&self) -> AppResult<StoredContent<'_>> {
        match self {
            Self::Ingested(ingested) => stored_content(ingested),
            Self::Restored(held) => Ok(held.columns()),
            Self::Copied(held) => Ok(held.columns()),
        }
    }
}

/// The columns a new file's row is inserted with. The single-file and the batch insert both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const NEW_FILE_COLUMNS: &str = "tenant_id, path, kind, acl_node_id, external_key, \
     content_text, content_bytes, chunk_ids, content_blocks, content_hash, size_bytes, \
     media_type, metadata, created_by, modified_by, executable";

/// The columns an existing file's row is updated in, in the order of the values each update
/// gives (`SET ({REPLACED_FILE_COLUMNS}) = (...)`). The single-file and the batch update both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const REPLACED_FILE_COLUMNS: &str = "content_text, content_bytes, chunk_ids, \
     content_blocks, content_hash, size_bytes, media_type, metadata, external_key, version, modified_by, \
     modified_at, executable";

/// The update of an existing file's content and attributes; `upsert_node` ends it.
fn update_file_sql() -> String {
    format!(
        "UPDATE nodes SET ({REPLACED_FILE_COLUMNS})
             = ($3, $4, $5, $6, $7, $8, coalesce($9, media_type), coalesce($10, metadata),
                coalesce($11, external_key), version + 1, $12, now(),
                coalesce($13, executable))
         WHERE tenant_id = $1 AND id = $2"
    )
}

/// Inserts a restored file: with `$14`, the deleted file's own id (an undelete), whose version
/// number restarts above every one it had (each was set by one of its changes, so the newest
/// change id bounds them), so a tag from before its delete never names it.
const INSERT_RESTORED_FILE_SQL: &str = "INSERT INTO nodes (id, version, NEW_FILE_COLUMNS)
     SELECT coalesce($14::uuid, gen_random_uuid()),
            coalesce((SELECT max(c.id) + 1 FROM changes c
                      WHERE c.tenant_id = $1 AND c.node_id = $14::uuid), 1),
            $1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, $10, $11, coalesce($12, '{}'::jsonb),
            $13, $13, false
     RETURNING id";

/// A deleted file brought back at two paths at once: the second insert of its id. `nodes` is
/// partitioned, so the key's name is the partition's (`nodes_p<N>_pkey`).
fn already_restored(error: sqlx::Error) -> AppError {
    let id_taken = error.as_database_error().is_some_and(|db| {
        db.code().as_deref() == Some(UNIQUE_VIOLATION)
            && db.constraint().is_some_and(|name| name.ends_with("_pkey"))
    });
    if id_taken {
        return AppError::new(
            ErrorCode::AlreadyExists,
            "the deleted file was restored meanwhile",
        );
    }
    AppError::from_db("insert_restored_file", error)
}

/// Updates the file `existing`, or inserts a new one at the physical path, with the write's
/// content and attributes. Returns the node's id. A restore inserts a deleted file with its
/// own id.
async fn upsert_node(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    existing: Option<NodeId>,
    content: &StoredContent<'_>,
) -> AppResult<NodeId> {
    let restoring = matches!(write.content, WriteContent::FromVersion(_));
    if let (None, true) = (existing, restoring) {
        return insert_restored(conn, tenant, request, write, resolved, content).await;
    }
    let written: Result<Option<NodeId>, sqlx::Error> = match existing {
        Some(id) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "{} RETURNING id",
                update_file_sql()
            )))
            .bind(tenant)
            .bind(id)
            .bind(content.text)
            .bind(content.binary)
            .bind(content.chunk_ids())
            .bind(&content.blocks)
            .bind(content.hash)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&write.external_key)
            .bind(&request.principal)
            .bind(write.executable)
            .fetch_optional(&mut *conn)
            .await
        }
        None => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "INSERT INTO nodes ({NEW_FILE_COLUMNS})
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, $10, $11,
                         coalesce($12, '{{}}'::jsonb), $13, $13, coalesce($14, false))
                 RETURNING id"
            )))
            .bind(tenant)
            .bind(resolved.physical.as_str())
            .bind(resolved.carrier_id)
            .bind(&write.external_key)
            .bind(content.text)
            .bind(content.binary)
            .bind(content.chunk_ids())
            .bind(&content.blocks)
            .bind(content.hash)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&request.principal)
            .bind(write.executable)
            .fetch_optional(&mut *conn)
            .await
        }
    };
    written
        .map_err(|error| {
            external_key_violation("upsert_node", error, write.external_key.as_deref())
        })?
        .ok_or_else(|| AppError::internal("the file's row was not written"))
}

/// The insert of a restored file (`INSERT_RESTORED_FILE_SQL`).
async fn insert_restored(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    content: &StoredContent<'_>,
) -> AppResult<NodeId> {
    let sql = INSERT_RESTORED_FILE_SQL.replace("NEW_FILE_COLUMNS", NEW_FILE_COLUMNS);
    let inserted: Option<NodeId> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(resolved.carrier_id)
        .bind(&write.external_key)
        .bind(content.text)
        .bind(content.binary)
        .bind(content.chunk_ids())
        .bind(&content.blocks)
        .bind(content.hash)
        .bind(content.size)
        .bind(&write.media_type)
        .bind(&write.metadata)
        .bind(&request.principal)
        .bind(write.reinsert_node)
        .fetch_optional(&mut *conn)
        .await
        .map_err(already_restored)?;
    inserted.ok_or_else(|| AppError::internal("the restored file's row was not written"))
}

/// Writes the file under the locks the caller holds. New content in S3 is this request's own
/// chunks, whose pending uploads are adopted before the node write; for a restore, the
/// manifest of its source version, which the write locks `FOR SHARE` after the node row (the
/// lock order: node row, version rows, folder locks) and holds until it commits; or, for a
/// copy, the manifest of its source file, whose row the copy already holds. The chunk
/// ids the write takes out of the file's row (and out of a version a save merges into) go to
/// `dropped`, which the caller queues at the end of its transaction.
pub(crate) async fn write_locked(
    conn: &mut PgConnection,
    op: &Operation,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    locks: Locks,
    dropped: &mut Vec<Uuid>,
) -> AppResult<WriteOutcome> {
    let existing = match &resolved.node {
        Some(node) if node.kind != NodeKind::File => {
            return Err(AppError::is_a_directory(&resolved.requested));
        }
        Some(node) => Some((node.id, locked_file(conn, op.tenant, node.id).await?)),
        None => None,
    };
    write
        .precondition
        .check(existing.as_ref().map(|(id, locked)| (*id, locked)))?;
    if existing.is_none() {
        reject_implicit_folder(conn, op.tenant, &op.caller, resolved).await?;
    }
    if let Some(key) = &write.external_key {
        ensure_external_key_free(conn, op.tenant, key, &resolved.physical).await?;
    }

    let source = match write.content {
        WriteContent::Ingested(ingested) => Content::Ingested(ingested),
        WriteContent::FromVersion(change_id) => {
            Content::Restored(HeldContent::lock(conn, op.tenant, change_id).await?)
        }
        WriteContent::Copied(copied) => Content::Copied(&copied.held),
    };
    let content = source.columns()?;
    let manifest = write
        .with_manifest
        .then(|| written_manifest(&content))
        .transpose()?;
    if let Content::Ingested(ingested) = &source
        && let Some(upload) = &ingested.upload
    {
        upload.adopt(conn).await?;
    }
    let node_id = upsert_node(
        conn,
        op.tenant,
        &op.ctx,
        write,
        resolved,
        existing.as_ref().map(|(id, _)| *id),
        &content,
    )
    .await?;

    let node = fetch_node(conn, op.tenant, node_id).await?;
    let change_id = record_change(
        conn,
        op.tenant,
        &op.ctx,
        &ChangeRecord::content(
            write.kind.change_op(existing.is_none()),
            node_id,
            &resolved.physical,
            node.carrier_id,
            content.hash,
            content.size,
        ),
    )
    .await?;
    let written = WrittenFile {
        node_id,
        change_id,
        previous: existing.as_ref().map(|(_, locked)| locked),
        same_content: resolved
            .node
            .as_ref()
            .is_some_and(|old| old.content_hash == Some(content.hash)),
        new_ids: content.chunk_ids().unwrap_or_default(),
        hash: content.hash,
        size: content.size,
        kind: write.kind,
        locks,
    };
    record_history(conn, op, resolved, &written, dropped).await?;
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
        change_id,
        manifest,
    })
}

/// The manifest of the content a write stores: its chunks, or none for inline content.
fn written_manifest(content: &StoredContent<'_>) -> AppResult<WireManifest> {
    let size = u64::try_from(content.size)
        .map_err(|_| AppError::internal("a written file has a negative size"))?;
    Ok(wire_manifest(content.chunks, size))
}

/// A file write as its history step needs it, once the node row and its change are written.
struct WrittenFile<'a> {
    node_id: NodeId,
    change_id: ChangeId,
    /// The file as the write locked it; `None` for a new file.
    previous: Option<&'a LockedFile>,
    /// The new content has the old content's hash.
    same_content: bool,
    /// The chunk ids the file holds now (none for inline content).
    new_ids: &'a [Uuid],
    hash: ContentHash,
    size: i64,
    kind: WriteKind,
    locks: Locks,
}

/// The history statements of a single-file write, after its node write and change row
/// (spec 5): in a folder versioned now, a new version or a merge into the newest one (a save
/// with the old content's hash makes neither); elsewhere, the end of the file's newest
/// version if it has one; then the rows of the folders a new file starts, under their locks.
/// Last, the chunk ids the file's row dropped, and those a merge took out of the version, go
/// to `dropped`. Unversioned inline writes whose path has no folder with a versioned parent
/// run nothing here.
async fn record_history(
    conn: &mut PgConnection,
    op: &Operation,
    resolved: &Resolved,
    written: &WrittenFile<'_>,
    dropped: &mut Vec<Uuid>,
) -> AppResult<()> {
    let tenant = op.tenant;
    let created = written.previous.is_none();
    let folders = if created && written.locks == Locks::Own {
        affected_folders(resolved, &[&resolved.physical])
    } else {
        Vec::new()
    };
    let versioned = resolved
        .history
        .as_ref()
        .filter(|_| created || !written.same_content);

    lock_folders(conn, tenant, &folders).await?;
    let merged_out = match versioned {
        Some(policy) => version_write(conn, op, resolved, written, policy).await?,
        None => {
            if let Some(locked) = written.previous
                && resolved.history.is_none()
            {
                end_newest(conn, tenant, written.node_id, locked, written.change_id).await?;
            }
            Vec::new()
        }
    };
    update_folders(
        conn,
        tenant,
        written.change_id,
        &folders,
        FolderEnds::NONE_REMOVED,
    )
    .await?;

    let old_ids = written
        .previous
        .and_then(|locked| locked.chunk_ids.as_deref())
        .unwrap_or_default();
    dropped.extend(dropped_ids(old_ids, written.new_ids));
    dropped.extend(dropped_ids(&merged_out, written.new_ids));
    Ok(())
}

/// The version of a write in a folder versioned now: a merge into the file's newest version
/// when the merge rule holds (never for a restore), else a new version (a create, a save or a
/// restore) with a copy of the new content. Returns the chunk ids a merge took out of the
/// version (none otherwise).
async fn version_write(
    conn: &mut PgConnection,
    op: &Operation,
    resolved: &Resolved,
    written: &WrittenFile<'_>,
    policy: &HistoryPolicy,
) -> AppResult<Vec<Uuid>> {
    if let Some(locked) = written.previous
        && written.kind != WriteKind::Restore
        && let MergeOutcome::Merged { replaced_ids } =
            try_merge(conn, op.tenant, written.node_id, locked, &op.ctx).await?
    {
        return Ok(replaced_ids);
    }
    let kind = match (written.kind, written.previous) {
        (WriteKind::Restore, _) => VersionKind::Restore,
        (_, Some(_)) => VersionKind::Save,
        (_, None) => VersionKind::Create,
    };
    let new = NewVersion {
        change_id: written.change_id,
        node_id: written.node_id,
        path: &resolved.physical,
        kind,
        hash: Some(written.hash),
        size: Some(written.size),
        policy,
        ends_at_start: false,
        previous: written.previous.and_then(|locked| locked.history_change_id),
    };
    record_version(conn, op.tenant, &new).await?;
    Ok(Vec::new())
}
