use std::collections::HashMap;
use std::time::Duration;

use agent_fs_proto::ids::{CarrierId, NodeId};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind};
use sqlx::PgConnection;

use super::access::{Readable, readable_carrier_ids};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::external_key::{ensure_external_key_free, external_key_violation};
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{NodeRow, fetch_node, locked_version};
use super::objects::{NewVersion, claim_upload, insert_versions, retire_current_versions};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::{Ingested, Stored};
use crate::store::ids::{Sha256, TenantId, VersionId};
use crate::store::operation::Operation;

/// One file write, as `commit_write` and `write_locked` take it.
pub struct WriteRequest<'a> {
    /// The requested path; links on the way and a link at the path are followed.
    pub path: &'a FsPath,
    /// The new content, already ingested (inline text or an uploaded blob).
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
    /// A snapshot written back over the file, or to a new path.
    Restore,
}

impl WriteKind {
    /// The audit op of a write that `created` the file or changed an existing one.
    pub fn change_op(self, created: bool) -> ChangeOp {
        match self {
            Self::Replace | Self::Append if created => ChangeOp::Create,
            Self::Replace | Self::Append => ChangeOp::Write,
            Self::Edit => ChangeOp::Edit,
            Self::Restore => ChangeOp::Restore,
        }
    }

    /// An append answers as a `PUT` does, but is keyed as its own operation.
    fn keyed_operation(self, requested: &FsPath) -> KeyedOperation<'_> {
        match self {
            Self::Append => KeyedOperation::Append(requested),
            Self::Replace | Self::Edit | Self::Restore => KeyedOperation::Put(requested),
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
/// the content, its audit row and version, and the answer under the request's idempotency
/// key. The caller must hold `fs:write`.
pub async fn commit_write(
    state: &AppState,
    op: &Operation,
    write: &WriteRequest<'_>,
) -> AppResult<WriteOutcome> {
    let retention = state.config.jobs.idempotency_retention;
    let grace = state.config.jobs.object_delete_grace;
    let target = LockPath {
        path: write.path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the write",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let mut access = op.access();
                access.check_single_file_write(tx, resolved).await?;
                let outcome = write_locked(tx, op, write, resolved, grace).await?;
                remember_write(
                    tx, op.tenant, &op.ctx, &outcome, write.path, write.kind, retention,
                )
                .await?;
                Ok(outcome)
            })
        },
    )
    .await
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

/// The write's content as the node row and its version store it.
struct StoredContent<'a> {
    /// The new version's id, made here so that the node row can name it before the
    /// version row is inserted.
    version_id: VersionId,
    /// The text, for inline content; it lives on the node while the version is current.
    inline_text: Option<&'a str>,
    /// The uploaded object, for blob content; the new version owns it.
    object_key: Option<&'a BlobKey>,
    sha: Sha256,
    size: i64,
}

impl<'a> StoredContent<'a> {
    fn of(content: &'a Ingested) -> AppResult<Self> {
        let size = i64::try_from(content.size).map_err(|_| {
            AppError::too_large("file size does not fit in a signed 64-bit integer")
        })?;
        let (inline_text, object_key) = match &content.stored {
            Stored::Inline(text) => (Some(text.as_str()), None),
            Stored::Blob(uploaded) => (None, Some(uploaded)),
        };
        Ok(Self {
            version_id: VersionId::new_v4(),
            inline_text,
            object_key,
            sha: content.sha256,
            size,
        })
    }
}

/// The columns a new file's row is inserted with. The single-file and the batch insert both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const NEW_FILE_COLUMNS: &str = "tenant_id, path, kind, acl_node_id, external_key, \
     content, current_version_id, content_sha256, size_bytes, media_type, metadata, created_by, modified_by";

/// Updates the file `existing`, or inserts a new one at the physical path, with the write's
/// content and attributes and the content's version as its current one. Returns the node's id.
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
                "UPDATE nodes SET content = $3, current_version_id = $4, content_sha256 = $5, size_bytes = $6,
                        media_type = coalesce($7, media_type), metadata = coalesce($8, metadata),
                        external_key = coalesce($9, external_key),
                        version = version + 1, modified_by = $10, modified_at = now()
                 WHERE tenant_id = $1 AND id = $2 RETURNING id",
            )
            .bind(tenant)
            .bind(id)
            .bind(content.inline_text)
            .bind(content.version_id)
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
                 VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, coalesce($10, '{{}}'::jsonb), $11, $11)
                 RETURNING id"
            )))
            .bind(tenant)
            .bind(resolved.physical.as_str())
            .bind(resolved.carrier_id)
            .bind(&write.external_key)
            .bind(content.inline_text)
            .bind(content.version_id)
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

/// The write once its path is locked: the precondition, the node row, its audit row and its
/// new current version. The file's previous version is kept when its folder keeps versions,
/// and otherwise deleted with its object queued after `grace`. An uploaded object's pending
/// row is claimed by the new version; one already gone refuses the write (`claim_upload`).
pub(crate) async fn write_locked(
    conn: &mut PgConnection,
    op: &Operation,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    grace: Duration,
) -> AppResult<WriteOutcome> {
    let existing = match &resolved.node {
        Some(node) if node.kind != NodeKind::File => {
            return Err(AppError::is_a_directory(&resolved.requested));
        }
        Some(node) => Some((node.id, locked_version(conn, op.tenant, node.id).await?)),
        None => None,
    };
    write.precondition.check(existing)?;
    if existing.is_none() {
        reject_implicit_folder(conn, op.tenant, &op.caller, resolved).await?;
    }
    if let Some(key) = &write.external_key {
        ensure_external_key_free(conn, op.tenant, key, &resolved.physical).await?;
    }

    let content = StoredContent::of(write.content)?;
    if let Some((id, _)) = existing {
        let (kept, dropped) = if resolved.keeps_snapshots {
            (vec![id], Vec::new())
        } else {
            (Vec::new(), vec![id])
        };
        retire_current_versions(conn, op.tenant, &kept, &dropped, grace).await?;
    }
    let node_id = upsert_node(
        conn,
        op.tenant,
        &op.ctx,
        write,
        resolved,
        existing.map(|(id, _)| id),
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
            content.sha,
            content.size,
        ),
    )
    .await?;
    let version = NewVersion {
        id: content.version_id,
        node_id,
        change_id,
        carrier_id: node.carrier_id,
        object_key: content.object_key,
        content_sha256: content.sha,
        size_bytes: content.size,
    };
    if let Some(key) = content.object_key {
        claim_upload(conn, op.tenant, key).await?;
    }
    insert_versions(conn, op.tenant, &[version]).await?;
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
    })
}
