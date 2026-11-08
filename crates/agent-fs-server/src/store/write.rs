use std::collections::HashMap;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, Need, readable_carrier_ids};
use super::audit::{
    ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_change, record_snapshot,
};
use super::blob_rows::claim_blob;
use super::external_key::{ensure_external_key_free, external_key_violation};
use super::idempotency::{KeyedOperation, KeyedOutcome, remember, to_json};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{NodeRow, fetch_node, locked_version, stored_path};
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, BlobStore};
use crate::error::{AppError, AppResult};
use crate::ingest::{Ingested, Stored};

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
    /// Our uploaded object when an identical blob already existed; delete it after commit.
    pub orphaned_upload: Option<BlobKey>,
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
        self.node.to_entry(requested, true)
    }
}

fn is_readable(readable: Option<&[Uuid]>, carrier: Uuid) -> bool {
    readable.is_none_or(|ids| ids.contains(&carrier))
}

impl Access<'_> {
    /// `check_file_write` for a single path: looks up the node below a free path itself,
    /// where a batch looks them up for all its paths at once.
    pub async fn check_single_file_write(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
    ) -> AppResult<()> {
        let below = self.node_below_free_path(conn, resolved).await?;
        self.check_file_write(conn, resolved, below.as_ref()).await
    }

    /// For a free path, a node below it (`node_below`), as `check_file_write` takes it.
    async fn node_below_free_path(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
    ) -> AppResult<Option<NodeBelow>> {
        if resolved.node.is_some() {
            return Ok(None);
        }
        let readable = self.readable(conn).await?;
        node_below(conn, self.tenant, &resolved.physical, readable.as_deref()).await
    }

    /// Writes need a file or a free path. A folder the caller can see is `is_a_directory`
    /// whatever their write access, as a read answers it; an anchor they cannot see is
    /// `not_found`. `below` is a node under a free path (`node_below_free_path`), if any;
    /// one the caller cannot see is left to `reject_nodes_below`.
    pub async fn check_file_write(
        &mut self,
        conn: &mut PgConnection,
        resolved: &Resolved,
        below: Option<&NodeBelow>,
    ) -> AppResult<()> {
        match &resolved.node {
            Some(node) if node.kind == NodeKind::File => {
                self.check(conn, resolved, Need::Write).await?;
                Ok(())
            }
            Some(_) => Err(match self.folder_visibility(conn, resolved).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            }),
            None => {
                self.check_route(conn, resolved).await?;
                let readable = self.readable(conn).await?;
                if below.is_some_and(|node| is_readable(readable.as_deref(), node.carrier)) {
                    return Err(AppError::is_a_directory(&resolved.requested));
                }
                self.check_carrier(conn, resolved, Need::Write).await?;
                Ok(())
            }
        }
    }
}

/// A node under a new file's path, preferring one the caller can read.
pub struct NodeBelow {
    pub carrier: Uuid,
    pub path: FsPath,
}

/// For each new physical path with nodes under it, one such node. Bounds are computed in
/// Rust and passed as columns: under row-level security an index condition must compare
/// against a parameter or column, never an expression like `p || '/'`.
pub async fn nodes_below(
    conn: &mut PgConnection,
    tenant: Uuid,
    new_paths: &[&FsPath],
    readable: Option<&[Uuid]>,
) -> AppResult<HashMap<String, NodeBelow>> {
    if new_paths.is_empty() {
        return Ok(HashMap::new());
    }
    let (lowers, uppers): (Vec<String>, Vec<String>) = new_paths
        .iter()
        .map(|path| path.descendant_bounds())
        .unzip();
    let raw: Vec<&str> = new_paths.iter().map(|path| path.as_str()).collect();
    let rows: Vec<(String, Uuid, String)> = sqlx::query_as(
        "SELECT u.p, d.acl_node_id, d.path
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
    .bind(readable.unwrap_or_default())
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|(new_path, carrier, path)| {
            Ok((
                new_path,
                NodeBelow {
                    carrier,
                    path: stored_path(&path)?,
                },
            ))
        })
        .collect()
}

/// `nodes_below` for one path.
pub async fn node_below(
    conn: &mut PgConnection,
    tenant: Uuid,
    path: &FsPath,
    readable: Option<&[Uuid]>,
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
    readable: Option<&[Uuid]>,
) -> AppResult<()> {
    let Some(node) = below else {
        return Ok(());
    };
    let error = AppError::is_a_directory(&resolved.requested);
    if is_readable(readable, node.carrier) {
        return Err(error);
    }
    Err(error.obstructed_by(resolved.obstruction(node.carrier, node.path.clone())))
}

/// Records, for a keyed request, the answer `PUT` gives (`WriteOutcome::keyed_outcome` and
/// `WriteOutcome::entry`, as the handler answers it).
async fn remember_write(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    outcome: &WriteOutcome,
    requested: &FsPath,
    kind: WriteKind,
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
    )
    .await
}

/// Writes `write` in one locked transaction: the route and write checks, the precondition,
/// the content, its audit row and snapshot, and the answer under the request's idempotency
/// key. The caller must hold `fs:write`.
pub async fn commit_write(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    write: &WriteRequest<'_>,
) -> AppResult<WriteOutcome> {
    let target = LockPath {
        path: write.path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        tenant,
        target,
        "the write",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let mut access = Access::new(tenant, caller);
                access.check_single_file_write(tx, resolved).await?;
                let outcome = write_locked(tx, tenant, caller, request, write, resolved).await?;
                remember_write(tx, tenant, request, &outcome, write.path, write.kind).await?;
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
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<()> {
    let readable = readable_carrier_ids(conn, tenant, caller).await?;
    let below = node_below(conn, tenant, &resolved.physical, readable.as_deref()).await?;
    reject_nodes_below(resolved, below.as_ref(), readable.as_deref())
}

/// The write's content as the node row stores it.
struct StoredContent<'a> {
    /// The text, for inline content.
    inline_text: Option<&'a str>,
    /// The claimed blob's digest, for blob content.
    blob_sha: Option<&'a [u8]>,
    sha: &'a [u8],
    size: i64,
    /// Our upload, when an identical blob already existed; deleted after commit.
    orphaned_upload: Option<BlobKey>,
}

/// Claims the blob of blob content (an identical existing blob wins); inline content needs
/// nothing stored yet.
async fn store_content<'a>(
    conn: &mut PgConnection,
    tenant: Uuid,
    content: &'a Ingested,
) -> AppResult<StoredContent<'a>> {
    let sha = content.sha256.as_slice();
    let size = i64::try_from(content.size)
        .map_err(|_| AppError::too_large("file size does not fit in a signed 64-bit integer"))?;
    let (inline_text, blob_sha, orphaned_upload) = match &content.stored {
        Stored::Inline(text) => (Some(text.as_str()), None, None),
        Stored::Blob(uploaded) => {
            let used = claim_blob(conn, tenant, sha, uploaded, size).await?;
            let orphan = (used != *uploaded).then(|| uploaded.clone());
            (None, Some(sha), orphan)
        }
    };
    Ok(StoredContent {
        inline_text,
        blob_sha,
        sha,
        size,
        orphaned_upload,
    })
}

/// The columns a new file's row is inserted with. The single-file and the batch insert both
/// use it, so neither forgets one; `batch::a_batch_stores_the_same_rows_as_a_put` checks that
/// the two agree on the values too.
pub(crate) const NEW_FILE_COLUMNS: &str = "tenant_id, path, kind, acl_node_id, external_key, \
     content, blob_sha256, content_sha256, size_bytes, media_type, metadata, created_by, modified_by";

/// Updates the file `existing`, or inserts a new one at the physical path, with the write's
/// content and attributes. Returns the node's id.
async fn upsert_node(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
    existing: Option<Uuid>,
    content: &StoredContent<'_>,
) -> AppResult<Uuid> {
    let written: Result<Uuid, sqlx::Error> = match existing {
        Some(id) => {
            sqlx::query_scalar(
                "UPDATE nodes SET content = $3, blob_sha256 = $4, content_sha256 = $5, size_bytes = $6,
                        media_type = coalesce($7, media_type), metadata = coalesce($8, metadata),
                        external_key = coalesce($9, external_key),
                        version = version + 1, modified_by = $10, modified_at = now()
                 WHERE tenant_id = $1 AND id = $2 RETURNING id",
            )
            .bind(tenant)
            .bind(id)
            .bind(content.inline_text)
            .bind(content.blob_sha)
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
            .bind(content.blob_sha)
            .bind(content.sha)
            .bind(content.size)
            .bind(&write.media_type)
            .bind(&write.metadata)
            .bind(&request.actor)
            .fetch_one(&mut *conn)
            .await
        }
    };
    written.map_err(|error| external_key_violation(error, write.external_key.as_deref()))
}

pub(crate) async fn write_locked(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
) -> AppResult<WriteOutcome> {
    let existing = match &resolved.node {
        Some(node) if node.kind != NodeKind::File => {
            return Err(AppError::is_a_directory(&resolved.requested));
        }
        Some(node) => Some((node.id, locked_version(conn, tenant, node.id).await?)),
        None => None,
    };
    write.precondition.check(existing)?;
    if existing.is_none() {
        reject_implicit_folder(conn, tenant, caller, resolved).await?;
    }
    if let Some(key) = &write.external_key {
        ensure_external_key_free(conn, tenant, key, &resolved.physical).await?;
    }

    let content = store_content(conn, tenant, write.content).await?;
    let node_id = upsert_node(
        conn,
        tenant,
        request,
        write,
        resolved,
        existing.map(|(id, _)| id),
        &content,
    )
    .await?;

    let node = fetch_node(conn, tenant, node_id).await?;
    let change_id = record_change(
        conn,
        tenant,
        request,
        &ChangeRecord::content(
            write.kind.change_op(existing.is_none()),
            node_id,
            &resolved.physical,
            node.acl_node_id,
            content.sha,
            content.size,
        ),
    )
    .await?;
    if resolved.keeps_snapshots {
        record_snapshot(
            conn,
            tenant,
            &SnapshotRecord {
                change_id,
                node_id,
                acl_node_id: node.acl_node_id,
                content: content.inline_text,
                blob_sha256: content.blob_sha,
                content_sha256: content.sha,
                size_bytes: content.size,
            },
        )
        .await?;
    }
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
        orphaned_upload: content.orphaned_upload,
    })
}

/// The commit reused an identical blob, so the object this request uploaded is unreferenced.
pub(crate) fn delete_orphaned_upload(blobs: std::sync::Arc<dyn BlobStore>, orphan: BlobKey) {
    tokio::spawn(async move {
        if let Err(error) = blobs.delete(&orphan).await {
            tracing::warn!(
                %error,
                key = orphan.as_str(),
                "failed to delete duplicate upload; the orphan sweep will remove it"
            );
        }
    });
}
