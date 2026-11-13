use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use sqlx::PgConnection;

use super::access::{Readable, readable_carrier_ids};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::external_key::{ensure_external_key_free, external_key_violation};
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{NodeRow, fetch_node, locked_file};
use super::object_queue::{delete_grace, release_keys};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use super::settings;
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, BlobStore};
use crate::config::Config;
use crate::error::{AppError, AppResult, DbContext, error_chain};
use crate::ingest::{Ingested, Stored};
use crate::store::ids::{Sha256, TenantId};
use crate::store::operation::Operation;

/// One file write, as `commit_write` and `write_locked` take it.
pub struct WriteRequest<'a> {
    /// The requested path; links on the way and a link at the path are followed.
    pub path: &'a FsPath,
    /// The new content, already ingested (kept in Postgres or an uploaded blob).
    pub content: &'a Ingested,
    /// Replaces the stored media type; `None` keeps it (a new file then has none).
    pub media_type: Option<String>,
    /// Replaces the stored metadata object; `None` keeps it (a new file gets `{}`).
    pub metadata: Option<serde_json::Value>,
    /// Sets the external key; `None` keeps the stored one.
    pub external_key: Option<String>,
    /// What the file must be for the write to go ahead.
    pub precondition: Precondition,
    pub kind: WriteKind,
}

/// What a write does to a file, which decides its audit op and the operation a key it
/// carries is recorded under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    /// The body replaces the file, or creates it.
    Replace,
    /// The body is added to the end of the file.
    Append,
    /// A text edit of the file.
    Edit,
}

impl WriteKind {
    /// The audit op of a write that `created` the file or changed an existing one.
    pub fn change_op(self, created: bool) -> ChangeOp {
        match self {
            Self::Replace | Self::Append if created => ChangeOp::Create,
            Self::Replace | Self::Append => ChangeOp::Write,
            Self::Edit => ChangeOp::Edit,
        }
    }

    /// An append answers as a `PUT` does, but is keyed as its own operation.
    fn keyed_operation(self, requested: &FsPath) -> KeyedOperation<'_> {
        match self {
            Self::Append => KeyedOperation::Append(requested),
            Self::Replace | Self::Edit => KeyedOperation::Put(requested),
        }
    }
}

pub struct WriteOutcome {
    pub node: NodeRow,
    pub created: bool,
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
#[derive(sqlx::FromRow)]
struct NodeBelowRow {
    new_path: String,
    carrier_id: CarrierId,
    path: FsPath,
}

/// A node under a new file's path, preferring one the caller can read.
pub struct NodeBelow {
    pub carrier_id: CarrierId,
    pub path: FsPath,
}

/// For each new physical path with nodes under it, one such node. Bounds are computed in
/// Rust and passed as columns: under row-level security an index condition must compare
/// against a parameter or column, never an expression like `p || '/'`.
pub async fn nodes_below(
    conn: &mut PgConnection,
    tenant: TenantId,
    new_paths: &[&FsPath],
    readable: &Readable,
) -> AppResult<HashMap<String, NodeBelow>> {
    if new_paths.is_empty() {
        return Ok(HashMap::new());
    }
    let (lowers, uppers): (Vec<String>, Vec<String>) = new_paths
        .iter()
        .map(|path| path.descendant_bounds())
        .unzip();
    // Only orders the candidates: under `All` every node is readable, so none is preferred.
    let preferred: &[CarrierId] = match readable {
        Readable::All => &[],
        Readable::Only(ids) => ids.as_slice(),
    };
    let raw: Vec<&str> = new_paths.iter().map(|path| path.as_str()).collect();
    let rows: Vec<NodeBelowRow> = sqlx::query_as(
        "SELECT u.p AS new_path, d.acl_node_id AS carrier_id, d.path
         FROM unnest($2::text[], $3::text[], $4::text[]) AS u(p, lo, hi)
         CROSS JOIN LATERAL (
             SELECT n.acl_node_id, n.path FROM nodes n
             WHERE n.tenant_id = $1 AND n.path > u.lo AND n.path < u.hi
             ORDER BY n.acl_node_id = ANY($5::uuid[]) DESC LIMIT 1
         ) d",
    )
    .bind(tenant)
    .bind(&raw)
    .bind(&lowers)
    .bind(&uppers)
    .bind(preferred)
    .fetch_all(&mut *conn)
    .await
    .db("nodes_below")?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.new_path,
                NodeBelow {
                    carrier_id: row.carrier_id,
                    path: row.path,
                },
            )
        })
        .collect())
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
                if let Some(inline_max_bytes) =
                    over_inline_limit(tx, state, op.tenant, write.content).await?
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
    let outcome = write_locked(conn, op, write, resolved, settings.delete_grace).await?;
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
/// `object_key` is set, and a write sets the other two to NULL in the same statement.
struct StoredContent<'a> {
    /// Text kept in Postgres (`content_text`).
    text: Option<&'a str>,
    /// Binary bytes kept in Postgres (`content_bytes`).
    binary: Option<&'a [u8]>,
    /// This request's own upload, for content in S3.
    object_key: Option<&'a BlobKey>,
    sha: Sha256,
    size: i64,
}

/// The columns `content` is stored in. An upload is always its own object: identical content
/// is never shared.
fn stored_content(content: &Ingested) -> AppResult<StoredContent<'_>> {
    let size = i64::try_from(content.size)
        .map_err(|_| AppError::too_large("file size does not fit in a signed 64-bit integer"))?;
    let (text, binary, object_key) = match &content.stored {
        Stored::Text(text) => (Some(text.as_str()), None, None),
        Stored::Bytes(bytes) => (None, Some(bytes.as_ref()), None),
        Stored::Blob(key) => (None, None, Some(key)),
    };
    Ok(StoredContent {
        text,
        binary,
        object_key,
        sha: content.sha256,
        size,
    })
}

/// The columns a new file's row is inserted with. The single-file and the batch insert both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const NEW_FILE_COLUMNS: &str = "tenant_id, path, kind, acl_node_id, external_key, \
     content_text, content_bytes, object_key, content_sha256, size_bytes, media_type, metadata, \
     created_by, modified_by";

/// Updates the file `existing`, or inserts a new one at the physical path, with the write's
/// content and attributes. Returns the node's id.
async fn upsert_node(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    existing: Option<NodeId>,
    content: &StoredContent<'_>,
) -> AppResult<NodeId> {
    let written: Result<NodeId, sqlx::Error> = match existing {
        Some(id) => {
            sqlx::query_scalar(
                "UPDATE nodes SET content_text = $3, content_bytes = $4, object_key = $5,
                        content_sha256 = $6, size_bytes = $7,
                        media_type = coalesce($8, media_type), metadata = coalesce($9, metadata),
                        external_key = coalesce($10, external_key),
                        version = version + 1, modified_by = $11, modified_at = now()
                 WHERE tenant_id = $1 AND id = $2 RETURNING id",
            )
            .bind(tenant)
            .bind(id)
            .bind(content.text)
            .bind(content.binary)
            .bind(content.object_key)
            .bind(content.sha)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&write.external_key)
            .bind(&request.actor)
            .fetch_one(&mut *conn)
            .await
        }
        None => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "INSERT INTO nodes ({NEW_FILE_COLUMNS})
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, $10,
                         coalesce($11, '{{}}'::jsonb), $12, $12)
                 RETURNING id"
            )))
            .bind(tenant)
            .bind(resolved.physical.as_str())
            .bind(resolved.carrier_id)
            .bind(&write.external_key)
            .bind(content.text)
            .bind(content.binary)
            .bind(content.object_key)
            .bind(content.sha)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&request.actor)
            .fetch_one(&mut *conn)
            .await
        }
    };
    written.map_err(|error| {
        external_key_violation("upsert_node", error, write.external_key.as_deref())
    })
}

/// Writes the file under the locks the caller holds. Content it replaces that is in S3 is
/// released in the same transaction, queued after `delete_grace` once nothing references it.
pub(crate) async fn write_locked(
    conn: &mut PgConnection,
    op: &Operation,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    delete_grace: Duration,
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

    let content = stored_content(write.content)?;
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
    if let Some(replaced) = existing
        .as_ref()
        .and_then(|(_, locked)| locked.object_key.as_ref())
    {
        release_keys(conn, op.tenant, &[replaced], delete_grace).await?;
    }

    let node = fetch_node(conn, op.tenant, node_id).await?;
    record_change(
        conn,
        op.tenant,
        &op.ctx,
        &ChangeRecord::content(
            write.kind.change_op(existing.is_none()),
            node_id,
            &resolved.physical,
            node.carrier_id,
            content.sha,
            content.size,
        ),
    )
    .await?;
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
    })
}

/// Deletes the upload of a refused write, which rolled back, so no row references it. The key
/// is this request's own (`for_new_blob`), so no other write can point at it.
pub(crate) fn delete_orphaned_upload(blobs: std::sync::Arc<dyn BlobStore>, upload: BlobKey) {
    tokio::spawn(async move {
        if let Err(error) = blobs.delete(&upload).await {
            tracing::warn!(
                error = %error_chain(&error),
                key = upload.as_str(),
                "failed to delete the upload of a refused write; the object stays in storage"
            );
        }
    });
}
