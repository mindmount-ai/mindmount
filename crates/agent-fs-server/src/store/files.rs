use std::collections::HashMap;
use std::time::Duration;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use axum::http::StatusCode;
use futures::TryStreamExt;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{
    Need, Perm, PermCache, check, check_cached, check_carrier_cached, check_route_cached,
    folder_visibility, readable_carrier_ids,
};
use super::acl::stored_path;
use super::audit::{
    ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_change, record_snapshot,
};
use super::blob_rows::claim_blob;
use super::idempotency::{KeyedOperation, remember, to_json};
use super::locks::lock_paths;
use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, BlobStore};
use crate::error::{AppError, AppResult};
use crate::ingest::{Ingested, Stored};

/// The spec's limit on resolving again when a link or ancestor moved between resolve and lock.
pub(crate) const MAX_RESOLVE_ATTEMPTS: usize = 3;
/// Retries back off exponentially from this delay, capped by `MAX_RESOLVE_ATTEMPTS`.
const RESOLVE_RETRY_BASE_DELAY: Duration = Duration::from_millis(10);
const UNIQUE_VIOLATION: &str = "23505";
/// A violation names the partition's index, whose name Postgres derives from the partition
/// and its columns (`nodes_p7_tenant_id_external_key_idx`), not the parent's `nodes_external_key`.
const EXTERNAL_KEY_INDEX_MARKER: &str = "external_key";
/// Longer keys would exceed what the btree index on `external_key` can hold.
const MAX_EXTERNAL_KEY_BYTES: usize = 512;

/// The media type the file name's extension suggests, for writes that declare none.
pub fn guess_media_type(path: &FsPath) -> Option<String> {
    mime_guess::from_path(path.name())
        .first()
        .map(|mime| mime.essence_str().to_owned())
}

pub fn validate_external_key(key: &str) -> AppResult<()> {
    if key.is_empty() {
        return Err(AppError::invalid_request("external key must not be empty"));
    }
    if key.len() > MAX_EXTERNAL_KEY_BYTES {
        return Err(AppError::invalid_request(format!(
            "external key exceeds {MAX_EXTERNAL_KEY_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Whether `error` is the unique index on `external_key` rejecting a key another
/// transaction claimed after our precheck.
pub(crate) fn is_external_key_violation(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|db| {
        db.code().as_deref() == Some(UNIQUE_VIOLATION)
            && db
                .constraint()
                .is_some_and(|name| name.contains(EXTERNAL_KEY_INDEX_MARKER))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precondition {
    None,
    IfMatch {
        node_id: Uuid,
        version: i64,
    },
    CreateOnly,
    /// The target must exist at exactly this version.
    IfVersion(i64),
}

pub struct WriteRequest<'a> {
    pub path: &'a FsPath,
    pub content: &'a Ingested,
    pub media_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub external_key: Option<String>,
    pub precondition: Precondition,
    /// Audit op for both create and update; `None` means create/write.
    pub op_override: Option<ChangeOp>,
    /// The write is an append, so a key it carries is recorded as the append's.
    pub is_append: bool,
}

pub struct WriteOutcome {
    pub node: NodeRow,
    pub created: bool,
    /// Our uploaded object when an identical blob already existed; delete it after commit.
    pub orphaned_upload: Option<BlobKey>,
}

impl WriteOutcome {
    /// The status `PUT` answers: `201` for a new file, `200` for a replaced one.
    pub fn status(&self) -> StatusCode {
        if self.created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        }
    }

    /// The entry `PUT` answers, shown at the requested path.
    pub fn entry(&self, requested: &FsPath) -> EntryMeta {
        self.node.to_entry(requested, true)
    }
}

pub async fn fetch_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<NodeRow> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.id = $2"
    )))
    .bind(tenant)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?)
}

pub const HAS_DESCENDANTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3)";
pub const READ_CONTENT_SQL: &str = "SELECT content FROM nodes WHERE tenant_id = $1 AND id = $2";

pub async fn has_descendants(
    conn: &mut PgConnection,
    tenant: Uuid,
    path: &FsPath,
) -> AppResult<bool> {
    let (lower, upper) = path.descendant_bounds();
    Ok(sqlx::query_scalar(HAS_DESCENDANTS_SQL)
        .bind(tenant)
        .bind(lower)
        .bind(upper)
        .fetch_one(&mut *conn)
        .await?)
}

fn file_node(resolved: &Resolved) -> Option<&NodeRow> {
    resolved.node.as_ref().filter(|node| node.kind == "file")
}

fn is_readable(readable: Option<&[Uuid]>, carrier: Uuid) -> bool {
    readable.is_none_or(|ids| ids.contains(&carrier))
}

/// Reads and deletes need a file at the path. Anything else is a folder to callers who can
/// see one there (`folder_visibility`), and does not exist for everyone else. Errors name
/// the requested path, never the physical one.
pub async fn check_existing_file(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
) -> AppResult<NodeRow> {
    let (file, _) = check_existing_file_cached(
        conn,
        tenant,
        caller,
        resolved,
        need,
        &mut PermCache::default(),
    )
    .await?;
    Ok(file)
}

/// `check_existing_file` with permissions cached across a request, returning the caller's
/// permission on the file as well.
pub async fn check_existing_file_cached(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
    cache: &mut PermCache,
) -> AppResult<(NodeRow, Perm)> {
    let Some(file) = file_node(resolved) else {
        return Err(
            match folder_visibility(conn, tenant, caller, resolved, cache).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            },
        );
    };
    let perm = check_cached(conn, tenant, caller, resolved, need, cache).await?;
    Ok((file.clone(), perm))
}

/// Writes need a file or a free path. A folder the caller can see is `is_a_directory`
/// whatever their write access, as a read answers it; an anchor they cannot see is
/// `not_found`. Nodes below a free path that the caller cannot see are left to
/// `reject_nodes_below`.
pub async fn check_file_write(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<()> {
    let mut cache = PermCache::default();
    let below = match &resolved.node {
        Some(_) => None,
        None => {
            let readable = cache.readable(conn, tenant, caller).await?;
            node_below(conn, tenant, &resolved.physical, readable.as_deref()).await?
        }
    };
    check_file_write_cached(conn, tenant, caller, resolved, below.as_ref(), &mut cache).await
}

/// `check_file_write` with permissions cached across a request. `below` is a node under a
/// free path (`node_below`), if any.
pub async fn check_file_write_cached(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    below: Option<&NodeBelow>,
    cache: &mut PermCache,
) -> AppResult<()> {
    match &resolved.node {
        Some(node) if node.kind == "file" => {
            check_cached(conn, tenant, caller, resolved, Need::Write, cache).await?;
            Ok(())
        }
        Some(_) => Err(
            match folder_visibility(conn, tenant, caller, resolved, cache).await? {
                Some(_) => AppError::is_a_directory(&resolved.requested),
                None => AppError::not_found(&resolved.requested),
            },
        ),
        None => {
            check_route_cached(conn, tenant, caller, resolved, cache).await?;
            let readable = cache.readable(conn, tenant, caller).await?;
            if below.is_some_and(|node| is_readable(readable.as_deref(), node.carrier)) {
                return Err(AppError::is_a_directory(&resolved.requested));
            }
            check_carrier_cached(conn, tenant, caller, resolved, Need::Write, cache).await?;
            Ok(())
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

pub async fn blob_object_key(
    conn: &mut PgConnection,
    tenant: Uuid,
    sha256: &[u8],
) -> AppResult<BlobKey> {
    let key: String =
        sqlx::query_scalar("SELECT object_key FROM blobs WHERE tenant_id = $1 AND sha256 = $2")
            .bind(tenant)
            .bind(sha256)
            .fetch_one(&mut *conn)
            .await?;
    Ok(BlobKey::from_stored(key))
}

/// Resolve, lock the physical path (exclusive) and its ancestors (shared), and resolve again.
/// Returns `None` when the physical path changed in between; the caller retries in a fresh
/// transaction.
pub async fn resolve_and_lock(
    conn: &mut PgConnection,
    tenant: Uuid,
    path: &FsPath,
    follow_final: FollowFinal,
    max_hops: u8,
) -> AppResult<Option<Resolved>> {
    let first = resolve(conn, tenant, path, follow_final, max_hops).await?;
    lock_paths(
        conn,
        tenant,
        std::slice::from_ref(&first.physical),
        &first.physical.ancestors(),
    )
    .await?;
    let locked = resolve(conn, tenant, path, follow_final, max_hops).await?;
    Ok((locked.physical == first.physical).then_some(locked))
}

/// The pause before resolve attempt `attempt`: none before the first, then doubling from
/// `RESOLVE_RETRY_BASE_DELAY`.
fn resolve_retry_delay(attempt: usize) -> Duration {
    match attempt.checked_sub(1) {
        None => Duration::ZERO,
        Some(retry) => RESOLVE_RETRY_BASE_DELAY * 2u32.pow(retry as u32),
    }
}

pub(crate) async fn wait_before_attempt(attempt: usize) {
    if attempt > 0 {
        tokio::time::sleep(resolve_retry_delay(attempt)).await;
    }
}

/// Records, for a keyed request, the answer `PUT` gives (`WriteOutcome::status` and
/// `WriteOutcome::entry`, as the handler answers it).
async fn remember_write(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    outcome: &WriteOutcome,
    requested: &FsPath,
    is_append: bool,
) -> AppResult<()> {
    if request.idempotency_key.is_none() {
        return Ok(());
    }
    let body = to_json(&outcome.entry(requested))?;
    let operation = if is_append {
        KeyedOperation::Append(requested)
    } else {
        KeyedOperation::Put(requested)
    };
    remember(
        conn,
        tenant,
        request,
        operation,
        outcome.status(),
        Some(&body),
    )
    .await
}

pub async fn commit_write(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    write: &WriteRequest<'_>,
) -> AppResult<WriteOutcome> {
    let max_hops = state.config.limits.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) =
            resolve_and_lock(&mut tx, tenant, write.path, FollowFinal::Yes, max_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        check_file_write(&mut tx, tenant, caller, &resolved).await?;
        let outcome = write_locked(&mut tx, tenant, caller, request, write, &resolved).await?;
        remember_write(
            &mut tx,
            tenant,
            request,
            &outcome,
            write.path,
            write.is_append,
        )
        .await?;
        tx.commit().await?;
        return Ok(outcome);
    }
    Err(AppError::unavailable(
        "the path kept changing during the write; retry",
    ))
}

pub(crate) async fn locked_version(
    conn: &mut PgConnection,
    tenant: Uuid,
    id: Uuid,
) -> AppResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT version FROM nodes WHERE tenant_id = $1 AND id = $2 FOR UPDATE")
            .bind(tenant)
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

fn check_precondition(precondition: Precondition, existing: Option<(Uuid, i64)>) -> AppResult<()> {
    match (precondition, existing) {
        (Precondition::CreateOnly, Some(_)) => {
            Err(AppError::version_conflict("file already exists"))
        }
        (Precondition::IfMatch { .. }, None) => {
            Err(AppError::version_conflict("file does not exist"))
        }
        (Precondition::IfMatch { node_id, version }, Some((id, current)))
            if node_id != id || version != current =>
        {
            Err(AppError::version_conflict("file changed since it was read"))
        }
        (Precondition::IfVersion(_), None) => {
            Err(AppError::version_conflict("file does not exist"))
        }
        (Precondition::IfVersion(expected), Some((_, current))) if expected != current => {
            Err(AppError::version_conflict("file changed since it was read"))
        }
        _ => Ok(()),
    }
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

async fn ensure_external_key_free(
    conn: &mut PgConnection,
    tenant: Uuid,
    key: &str,
    physical: &FsPath,
) -> AppResult<()> {
    let holder: Option<String> =
        sqlx::query_scalar("SELECT path FROM nodes WHERE tenant_id = $1 AND external_key = $2")
            .bind(tenant)
            .bind(key)
            .fetch_optional(&mut *conn)
            .await?;
    match holder {
        Some(path) if path != physical.as_str() => Err(AppError::external_key_conflict(key)),
        _ => Ok(()),
    }
}

/// `ensure_external_key_free` cannot see a concurrent writer's uncommitted claim; the unique
/// index then rejects ours.
fn external_key_violation(error: sqlx::Error, key: Option<&str>) -> AppError {
    match key {
        Some(key) if is_external_key_violation(&error) => AppError::external_key_conflict(key),
        _ => error.into(),
    }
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
        Some(node) if node.kind != "file" => {
            return Err(AppError::is_a_directory(&resolved.requested));
        }
        Some(node) => Some((node.id, locked_version(conn, tenant, node.id).await?)),
        None => None,
    };
    check_precondition(write.precondition, existing)?;
    if existing.is_none() {
        reject_implicit_folder(conn, tenant, caller, resolved).await?;
    }
    if let Some(key) = &write.external_key {
        ensure_external_key_free(conn, tenant, key, &resolved.physical).await?;
    }

    let sha = write.content.sha256.as_slice();
    let size = i64::try_from(write.content.size)
        .map_err(|_| AppError::too_large("file size does not fit in a signed 64-bit integer"))?;
    let (inline_text, blob_sha, orphaned_upload) = match &write.content.stored {
        Stored::Inline(text) => (Some(text.as_str()), None, None),
        Stored::Blob(uploaded) => {
            let used = claim_blob(conn, tenant, sha, uploaded, size).await?;
            let orphan = (used != *uploaded).then(|| uploaded.clone());
            (None, Some(sha), orphan)
        }
    };

    let node_id: Uuid = match existing {
        Some((id, _)) => sqlx::query_scalar(
            "UPDATE nodes SET content = $3, blob_sha256 = $4, content_sha256 = $5, size_bytes = $6,
                    media_type = coalesce($7, media_type), metadata = coalesce($8, metadata),
                    external_key = coalesce($9, external_key),
                    version = version + 1, modified_by = $10, modified_at = now()
             WHERE tenant_id = $1 AND id = $2 RETURNING id",
        )
        .bind(tenant)
        .bind(id)
        .bind(inline_text)
        .bind(blob_sha)
        .bind(sha)
        .bind(size)
        .bind(&write.media_type)
        .bind(&write.metadata)
        .bind(&write.external_key)
        .bind(&request.actor)
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| external_key_violation(error, write.external_key.as_deref()))?,
        None => sqlx::query_scalar(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, blob_sha256,
                                content_sha256, size_bytes, media_type, metadata, created_by, modified_by)
             VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, coalesce($10, '{}'::jsonb), $11, $11)
             RETURNING id",
        )
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(resolved.carrier_id)
        .bind(&write.external_key)
        .bind(inline_text)
        .bind(blob_sha)
        .bind(sha)
        .bind(size)
        .bind(&write.media_type)
        .bind(&write.metadata)
        .bind(&request.actor)
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| external_key_violation(error, write.external_key.as_deref()))?,
    };

    let node = fetch_node(conn, tenant, node_id).await?;
    let change_id = record_change(
        conn,
        tenant,
        request,
        &ChangeRecord {
            node_id,
            op: write.op_override.unwrap_or(if existing.is_some() {
                ChangeOp::Write
            } else {
                ChangeOp::Create
            }),
            path: &resolved.physical,
            old_path: None,
            acl_node_id: node.acl_node_id,
            old_acl_node_id: None,
            content_sha256: Some(sha),
            size_bytes: Some(size),
        },
    )
    .await?;
    if resolved.snapshots {
        record_snapshot(
            conn,
            tenant,
            &SnapshotRecord {
                change_id,
                node_id,
                acl_node_id: node.acl_node_id,
                content: inline_text,
                blob_sha256: blob_sha,
                content_sha256: sha,
                size_bytes: size,
            },
        )
        .await?;
    }
    Ok(WriteOutcome {
        node,
        created: existing.is_none(),
        orphaned_upload,
    })
}

#[derive(sqlx::FromRow)]
struct LinkToFile {
    id: Uuid,
    path: String,
    acl_node_id: Uuid,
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
    let max_hops = state.config.limits.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) =
            resolve_and_lock(&mut tx, tenant, path, FollowFinal::No, max_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        if resolved
            .node
            .as_ref()
            .is_some_and(|node| node.kind == "link")
        {
            check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
            return Err(AppError::invalid_request(
                "path is a link; use DELETE /v1/links",
            ));
        }
        let node = check_existing_file(&mut tx, tenant, caller, &resolved, Need::Write).await?;
        let version = locked_version(&mut tx, tenant, node.id).await?;
        check_precondition(precondition, Some((node.id, version)))?;
        delete_file_locked(&mut tx, tenant, request, &node, &resolved.physical).await?;
        let operation = KeyedOperation::Delete(path);
        remember(
            &mut tx,
            tenant,
            request,
            operation,
            StatusCode::NO_CONTENT,
            None,
        )
        .await?;
        tx.commit().await?;
        return Ok(());
    }
    Err(AppError::unavailable(
        "the path kept changing during the delete; retry",
    ))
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
        let link_path =
            FsPath::parse(&link.path).map_err(|_| AppError::internal("invalid stored path"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_retries_back_off_exponentially() {
        let delays: Vec<u128> = (0..MAX_RESOLVE_ATTEMPTS)
            .map(|attempt| resolve_retry_delay(attempt).as_millis())
            .collect();
        assert_eq!(delays, vec![0, 10, 20]);
    }
}
