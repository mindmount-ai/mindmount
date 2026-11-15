use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind, VersionKind};
use sqlx::PgConnection;

use super::access::{Readable, readable_carrier_ids};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::external_key::{UNIQUE_VIOLATION, ensure_external_key_free, external_key_violation};
use super::folder_versions::{FolderEnds, affected_folders, lock_folders, update_folders};
use super::history_policy::HistoryPolicy;
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{LockedFile, NodeRow, fetch_node, locked_file};
use super::object_queue::{
    adopt_upload, delete_grace, lock_keys, release_keys, release_keys_locked,
};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use super::settings;
use super::versions::{
    MergeOutcome, NewVersion, end_newest, lock_source, record_version, try_merge, version_key,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::BlobKey;
use crate::config::Config;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::{Ingested, Stored, StoredObject};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;
use mindmount_proto::content_hash::{BlockHashes, ContentHash};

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
    /// Sets the external key; `None` keeps the stored one.
    pub external_key: Option<String>,
    /// What the file must be for the write to go ahead.
    pub precondition: Precondition,
    pub kind: WriteKind,
    /// A new file is inserted with this id: a restore that brings a deleted file back
    /// (an undelete), so its versions continue. Ignored when the path holds a file.
    pub reinsert_node: Option<NodeId>,
}

/// Where a write's content comes from.
#[derive(Debug, Clone, Copy)]
pub enum WriteContent<'a> {
    /// The request's body, already ingested (kept in Postgres or this request's own upload).
    Ingested(&'a Ingested),
    /// The content of the version this change started (a restore): in the write
    /// transaction, after the node lock, the version is locked `FOR SHARE` and re-read (gone:
    /// `not_found`), and its S3 key is reused or its inline bytes are copied, whatever the
    /// current inline limit. No pending upload and no S3 call.
    FromVersion(ChangeId),
}

/// What a write does to a file, which decides its audit op and the operation a key it
/// carries is recorded under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    /// The body replaces the file, or creates it.
    Replace,
    /// The body is added to the end of the file.
    Append,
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
            Self::Replace | Self::Append | Self::Patch if created => ChangeOp::Create,
            Self::Replace | Self::Append | Self::Patch => ChangeOp::Write,
            Self::Edit => ChangeOp::Edit,
            Self::Restore => ChangeOp::Restore,
        }
    }

    /// An append or a delta write answers as a `PUT` does, but is keyed as its own operation.
    /// A restore takes no idempotency key; it answers as a `PUT` would.
    fn keyed_operation(self, requested: &FsPath) -> KeyedOperation<'_> {
        match self {
            Self::Append => KeyedOperation::Append(requested),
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
}

/// Who takes a write's folder and key locks and starts or ends its folders' rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Locks {
    /// The write itself, in the lock order.
    Own,
    /// A folder restore, which took every node row, version, folder and key lock its files
    /// need before the first of them and updates the folder rows once after the last: the
    /// write takes none again, releases with `release_keys_locked` and leaves the folder rows
    /// to it.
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
}

/// What every write transaction takes from the configuration, read once per request.
#[derive(Debug, Clone, Copy)]
pub struct WriteSettings {
    /// How long a keyed write's result is replayed to a retry.
    pub idempotency_retention: Duration,
    /// How long an object whose last reference a write removes waits before it is deleted.
    pub delete_grace: Duration,
}

impl WriteSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            idempotency_retention: config.jobs.idempotency_retention,
            delete_grace: delete_grace(config),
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
/// `WriteOutcome::entry`, as the handler answers it).
async fn remember_write(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    outcome: &WriteOutcome,
    requested: &FsPath,
    kind: WriteKind,
    retention: Duration,
) -> AppResult<()> {
    if request.idempotency_key.is_none() {
        return Ok(());
    }
    let body = to_json(&outcome.entry(requested))?;
    let operation = kind.keyed_operation(requested);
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
                write_and_remember(tx, op, write, resolved, &settings).await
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
                write_and_remember(tx, op, write, resolved, &settings)
                    .await
                    .map(|outcome| BufferedCommit::Written(Box::new(outcome)))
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
    if matches!(content.stored, Stored::Blob(_)) || content.size == 0 {
        return Ok(None);
    }
    let limit = settings::effective(conn, tenant, &state.config.limits.tenant_defaults)
        .await?
        .inline_max_bytes;
    Ok((content.size > limit as u64).then_some(limit))
}

/// Writes under the locks and records the answer under the request's idempotency key. The
/// caller has checked the caller's access to `resolved`.
pub(crate) async fn write_and_remember(
    conn: &mut PgConnection,
    op: &Operation,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    settings: &WriteSettings,
) -> AppResult<WriteOutcome> {
    let outcome =
        write_locked(conn, op, write, resolved, settings.delete_grace, Locks::Own).await?;
    remember_write(
        conn,
        op.tenant,
        &op.ctx,
        &outcome,
        write.path,
        write.kind,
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
/// `object` is set, and a write sets the other two to NULL in the same statement.
struct StoredContent<'a> {
    /// Text kept in Postgres (`content_text`).
    text: Option<&'a str>,
    /// Binary bytes kept in Postgres (`content_bytes`).
    binary: Option<&'a [u8]>,
    /// This request's own upload, or the object a restore reuses, for content in S3.
    object: Option<&'a StoredObject>,
    /// The object's block hashes, packed as `content_blocks` stores them.
    blocks: Option<Vec<u8>>,
    hash: ContentHash,
    size: i64,
}

impl StoredContent<'_> {
    fn object_key(&self) -> Option<&BlobKey> {
        self.object.map(|object| &object.key)
    }
}

/// The columns `content` is stored in. An upload is always its own object: identical content
/// is never shared.
fn stored_content(content: &Ingested) -> AppResult<StoredContent<'_>> {
    let size = i64::try_from(content.size)
        .map_err(|_| AppError::too_large("file size does not fit in a signed 64-bit integer"))?;
    Ok(columns(&content.stored, content.hash, size))
}

fn columns(stored: &Stored, hash: ContentHash, size: i64) -> StoredContent<'_> {
    let (text, binary, object) = match stored {
        Stored::Text(text) => (Some(text.as_str()), None, None),
        Stored::Bytes(bytes) => (None, Some(bytes.as_ref()), None),
        Stored::Blob(object) => (None, None, Some(object)),
    };
    StoredContent {
        text,
        binary,
        object,
        blocks: object.map(|object| object.blocks.to_packed()),
        hash,
        size,
    }
}

/// A version's content as a restore writes it back: its object, or its inline bytes stored
/// as the upload rule stores them (text or binary), whatever the current inline limit.
struct RestoredContent {
    stored: Stored,
    hash: ContentHash,
    size: i64,
}

impl RestoredContent {
    /// Locks the version `change_id` `FOR SHARE` and reads its content (`versions::lock_source`).
    async fn lock(
        conn: &mut PgConnection,
        tenant: TenantId,
        change_id: ChangeId,
    ) -> AppResult<Self> {
        let source = lock_source(conn, tenant, change_id).await?;
        let (Some(hash), Some(size)) = (source.content_hash, source.size_bytes) else {
            return Err(AppError::internal("a restored version has no hash or size"));
        };
        let stored = match (source.object_key, source.content_blocks, source.content) {
            (Some(key), Some(packed), _) => Stored::Blob(StoredObject {
                key,
                size: u64::try_from(size)
                    .map_err(|_| AppError::internal("a restored version has a negative size"))?,
                hash,
                blocks: BlockHashes::from_packed(&packed).map_err(|error| {
                    AppError::internal(format!("a restored version's block hashes: {error}"))
                })?,
            }),
            (None, None, Some(bytes)) => Stored::inline(bytes),
            _ => return Err(AppError::internal("a restored version has no content")),
        };
        Ok(Self { stored, hash, size })
    }
}

/// A write's content once it is known: the request's, or a locked version's.
enum Content<'a> {
    Ingested(&'a Ingested),
    Restored(RestoredContent),
}

impl Content<'_> {
    fn columns(&self) -> AppResult<StoredContent<'_>> {
        match self {
            Self::Ingested(ingested) => stored_content(ingested),
            Self::Restored(restored) => Ok(columns(&restored.stored, restored.hash, restored.size)),
        }
    }

    /// The key a restore reuses: a new reference to an object other rows reference.
    fn reused_key(&self) -> Option<&BlobKey> {
        match self {
            Self::Restored(RestoredContent {
                stored: Stored::Blob(object),
                ..
            }) => Some(&object.key),
            _ => None,
        }
    }
}

/// The columns a new file's row is inserted with. The single-file and the batch insert both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const NEW_FILE_COLUMNS: &str = "tenant_id, path, kind, acl_node_id, external_key, \
     content_text, content_bytes, object_key, content_blocks, content_hash, size_bytes, \
     media_type, metadata, created_by, modified_by";

/// The columns an existing file's row is updated in, in the order of the values each update
/// gives (`SET ({REPLACED_FILE_COLUMNS}) = (...)`). The single-file and the batch update both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const REPLACED_FILE_COLUMNS: &str = "content_text, content_bytes, object_key, \
     content_blocks, content_hash, size_bytes, media_type, metadata, external_key, version, modified_by, \
     modified_at";

/// The update of an existing file's content and attributes; `upsert_node` ends it.
fn update_file_sql() -> String {
    format!(
        "UPDATE nodes SET ({REPLACED_FILE_COLUMNS})
             = ($3, $4, $5, $6, $7, $8, coalesce($9, media_type), coalesce($10, metadata),
                coalesce($11, external_key), version + 1, $12, now())
         WHERE tenant_id = $1 AND id = $2"
    )
}

/// A restore's node write adds a reference to a key other rows hold: under the key lock, it
/// writes only while the key is not queued.
const KEY_NOT_QUEUED: &str = "NOT EXISTS (
     SELECT 1 FROM object_deletes d WHERE d.tenant_id = $1 AND d.object_key = $KEY::text)";

/// Inserts a restored file: with `$14`, the deleted file's own id (an undelete), whose version
/// number restarts above every one it had (each was set by one of its changes, so the newest
/// change id bounds them), so a tag from before its delete never names it.
const INSERT_RESTORED_FILE_SQL: &str = "INSERT INTO nodes (id, version, NEW_FILE_COLUMNS)
     SELECT coalesce($14::uuid, gen_random_uuid()),
            coalesce((SELECT max(c.id) + 1 FROM changes c
                      WHERE c.tenant_id = $1 AND c.node_id = $14::uuid), 1),
            $1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, $10, $11, coalesce($12, '{}'::jsonb),
            $13, $13
     WHERE $7::text IS NULL OR KEY_NOT_QUEUED
     RETURNING id";

fn key_not_queued(key_param: &str) -> String {
    KEY_NOT_QUEUED.replace("$KEY", key_param)
}

/// A restore found the key it reuses queued: its source went meanwhile.
fn reused_key_queued() -> AppError {
    AppError::unavailable("the restored content was released meanwhile; retry")
}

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
/// content and attributes. Returns the node's id. A restore writes only while the key it
/// reuses is not queued, and inserts a deleted file with its own id.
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
            let guard = if restoring {
                format!(" AND ($5::text IS NULL OR {})", key_not_queued("$5"))
            } else {
                String::new()
            };
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "{}{guard} RETURNING id",
                update_file_sql()
            )))
            .bind(tenant)
            .bind(id)
            .bind(content.text)
            .bind(content.binary)
            .bind(content.object_key())
            .bind(&content.blocks)
            .bind(content.hash)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&write.external_key)
            .bind(&request.actor)
            .fetch_optional(&mut *conn)
            .await
        }
        None => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "INSERT INTO nodes ({NEW_FILE_COLUMNS})
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, $10, $11,
                         coalesce($12, '{{}}'::jsonb), $13, $13)
                 RETURNING id"
            )))
            .bind(tenant)
            .bind(resolved.physical.as_str())
            .bind(resolved.carrier_id)
            .bind(&write.external_key)
            .bind(content.text)
            .bind(content.binary)
            .bind(content.object_key())
            .bind(&content.blocks)
            .bind(content.hash)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&request.actor)
            .fetch_optional(&mut *conn)
            .await
        }
    };
    written
        .map_err(|error| {
            external_key_violation("upsert_node", error, write.external_key.as_deref())
        })?
        .ok_or_else(|| match restoring {
            true => reused_key_queued(),
            false => AppError::internal("the file's row was not written"),
        })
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
    let sql = INSERT_RESTORED_FILE_SQL
        .replace("NEW_FILE_COLUMNS", NEW_FILE_COLUMNS)
        .replace("KEY_NOT_QUEUED", &key_not_queued("$7"));
    let inserted: Option<NodeId> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(resolved.carrier_id)
        .bind(&write.external_key)
        .bind(content.text)
        .bind(content.binary)
        .bind(content.object_key())
        .bind(&content.blocks)
        .bind(content.hash)
        .bind(content.size)
        .bind(&write.media_type)
        .bind(&write.metadata)
        .bind(&request.actor)
        .bind(write.reinsert_node)
        .fetch_optional(&mut *conn)
        .await
        .map_err(already_restored)?;
    inserted.ok_or_else(reused_key_queued)
}

/// Writes the file under the locks the caller holds. New content in S3 is this request's own
/// pending upload, adopted before the node write, or, for a restore, the key of its source
/// version, which the write locks `FOR SHARE` after the node row and, when it reuses a key,
/// takes the folder and key locks for before the node write adds the reference (the lock
/// order: node row, version rows, folder locks, key locks), unless the caller holds them
/// (`Locks::Held`). Content it replaces that is in S3 is released in the same transaction,
/// queued after `delete_grace` once nothing references it.
pub(crate) async fn write_locked(
    conn: &mut PgConnection,
    op: &Operation,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    delete_grace: Duration,
    locks: Locks,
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
        .check(existing.as_ref().map(|(id, locked)| (*id, locked.version)))?;
    if existing.is_none() {
        reject_implicit_folder(conn, op.tenant, &op.caller, resolved).await?;
    }
    if let Some(key) = &write.external_key {
        ensure_external_key_free(conn, op.tenant, key, &resolved.physical).await?;
    }

    let source = match write.content {
        WriteContent::Ingested(ingested) => Content::Ingested(ingested),
        WriteContent::FromVersion(change_id) => {
            Content::Restored(RestoredContent::lock(conn, op.tenant, change_id).await?)
        }
    };
    let content = source.columns()?;
    let keys_locked = match (locks, source.reused_key()) {
        (Locks::Held, _) => true,
        (Locks::Own, Some(key)) => {
            let old_key = existing
                .as_ref()
                .and_then(|(_, locked)| locked.object_key.as_ref());
            lock_ahead_of_reuse(conn, op.tenant, resolved, existing.is_none(), key, old_key)
                .await?;
            true
        }
        (Locks::Own, None) => false,
    };
    if let (Content::Ingested(ingested), Some(key)) = (&source, content.object_key()) {
        let adopted = adopt_upload(conn, op.tenant, key).await;
        if adopted.is_err()
            && let Some(upload) = &ingested.upload
        {
            upload.expired();
        }
        adopted?;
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
        new_key: content.object_key(),
        hash: content.hash,
        size: content.size,
        kind: write.kind,
        keys_locked,
        locks,
    };
    record_history(conn, op, resolved, &written, delete_grace).await?;
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
        change_id,
    })
}

/// A file write as its history step needs it, once the node row and its change are written.
struct WrittenFile<'a> {
    node_id: NodeId,
    change_id: ChangeId,
    /// The file as the write locked it; `None` for a new file.
    previous: Option<&'a LockedFile>,
    /// The new content has the old content's hash.
    same_content: bool,
    /// The write's own upload, or the key a restore reuses, for content in S3.
    new_key: Option<&'a BlobKey>,
    hash: ContentHash,
    size: i64,
    kind: WriteKind,
    /// The folder and key locks were taken before the node write (`lock_ahead_of_reuse`),
    /// or by the caller.
    keys_locked: bool,
    locks: Locks,
}

/// A restore that reuses a key adds a reference with its node write, so it takes, before it,
/// the locks of the folders a new file starts and of every key it adds or releases, in the
/// lock order; `record_history` then takes none again.
async fn lock_ahead_of_reuse(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    created: bool,
    reused: &BlobKey,
    old_key: Option<&BlobKey>,
) -> AppResult<()> {
    if created {
        let folders = affected_folders(resolved, &[&resolved.physical]);
        lock_folders(conn, tenant, &folders).await?;
    }
    let keys: Vec<&BlobKey> = std::iter::once(reused).chain(old_key).collect();
    lock_keys(conn, tenant, &keys).await
}

/// The history statements of a single-file write, after its node write and change row
/// (spec 5): in a folder versioned now, a new version or a merge into the newest one (a save
/// with the old content's hash makes neither); elsewhere, the end of the file's newest
/// version if it has one; then the rows of the folders a new file starts, and last the
/// release of the keys that lost a reference. Locks first, in the lock order: the folders,
/// then, when the write adds a key reference, every key it adds or releases. Unversioned
/// inline writes whose path has no folder with a versioned parent run nothing here.
async fn record_history(
    conn: &mut PgConnection,
    op: &Operation,
    resolved: &Resolved,
    written: &WrittenFile<'_>,
    delete_grace: Duration,
) -> AppResult<()> {
    let tenant = op.tenant;
    let created = written.previous.is_none();
    let folders = if created && written.locks == Locks::Own {
        affected_folders(resolved, &[&resolved.physical])
    } else {
        Vec::new()
    };
    let old_key = written
        .previous
        .and_then(|locked| locked.object_key.as_ref());
    let versioned = resolved
        .history
        .as_ref()
        .filter(|_| created || !written.same_content);
    let adds_key = written.keys_locked || (versioned.is_some() && written.new_key.is_some());
    let may_merge = written.kind != WriteKind::Restore;
    let newest_key = match written.previous.and_then(|locked| locked.history_change_id) {
        Some(newest) if adds_key && may_merge => version_key(conn, tenant, newest).await?,
        _ => None,
    };

    if !written.keys_locked {
        lock_folders(conn, tenant, &folders).await?;
    }
    if adds_key && !written.keys_locked {
        let touched: Vec<&BlobKey> = written
            .new_key
            .into_iter()
            .chain(old_key)
            .chain(newest_key.as_ref())
            .collect();
        lock_keys(conn, tenant, &touched).await?;
    }

    let replaced_key = match versioned {
        Some(policy) => version_write(conn, op, resolved, written, policy).await?,
        None => {
            if let Some(locked) = written.previous
                && resolved.history.is_none()
            {
                end_newest(conn, tenant, written.node_id, locked, written.change_id).await?;
            }
            None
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

    let mut released: Vec<&BlobKey> = old_key.into_iter().collect();
    if let Some(key) = &replaced_key
        && !released.contains(&key)
    {
        released.push(key);
    }
    if adds_key {
        release_keys_locked(conn, tenant, &released, delete_grace).await?;
    } else {
        release_keys(conn, tenant, &released, delete_grace).await?;
    }
    Ok(())
}

/// The version of a write in a folder versioned now: a merge into the file's newest version
/// when the merge rule holds (never for a restore), else a new version (a create, a save or a
/// restore) with a copy of the new content. Returns the key a merge replaced, which lost a reference.
async fn version_write(
    conn: &mut PgConnection,
    op: &Operation,
    resolved: &Resolved,
    written: &WrittenFile<'_>,
    policy: &HistoryPolicy,
) -> AppResult<Option<BlobKey>> {
    if let Some(locked) = written.previous
        && written.kind != WriteKind::Restore
        && let MergeOutcome::Merged { replaced_key } =
            try_merge(conn, op.tenant, written.node_id, locked, &op.ctx.actor).await?
    {
        return Ok(replaced_key);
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
    Ok(None)
}
