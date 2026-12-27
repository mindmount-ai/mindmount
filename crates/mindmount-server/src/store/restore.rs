//! Restore (spec 9): what was at a path at a moment, written back as new versions. It never
//! rewrites history, so a restore can itself be undone. A file's content is reused, never
//! copied in S3: its version's key gains a reference, or its inline bytes are copied in the
//! write transaction, so a restore makes no S3 call.

use std::collections::HashMap;

use mindmount_proto::api::{AclEntry, RestoreRequest, RestoreResponse};
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use serde::Serialize;
use sqlx::PgConnection;

mod folder;
pub mod last_acl;

pub use folder::{FOLDER_CHANGED_SINCE_SQL, restore_folder};
use last_acl::LastAcls;

use super::access::{Access, check_requested_path};
use super::acl::grant;
use super::at::{self, VersionRow};
use super::audit::AuditFields;
use super::locking::{LockPath, Locked, with_locked_retry};
use super::media::guess_media_type;
use super::node::locked_file;
use super::object_queue::queue_dropped;
use super::operation::Operation;
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, Resolved, resolve};
use super::write::{WriteContent, WriteKind, WriteRequest, WriteSettings, write_and_remember};
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

/// What a restore change records about its source, beside the caller's own context.
#[derive(Serialize)]
struct RestoreAuditFields {
    source_node_id: NodeId,
    source_change_id: ChangeId,
}

impl AuditFields for RestoreAuditFields {}

/// Restores what was at `req.path` at `req.at`. The caller holds `fs:write` and
/// `fs:versions`. The source is found in a read transaction: the file whose version answers
/// for that moment (spec 8), which the caller must be able to read by the file's current
/// access (`file_visibility`); nothing there, or hidden, is `not_found`.
pub async fn restore(
    state: &AppState,
    op: &Operation,
    req: &RestoreRequest,
) -> AppResult<RestoreResponse> {
    if req.if_match.is_some() && req.if_unchanged_since.is_some() {
        return Err(AppError::invalid_request(
            "give if_match or if_unchanged_since, not both",
        ));
    }
    check_requested_path(&op.caller, &req.path)?;
    let (source, n) = answering_file(state, op, req).await?;
    match source {
        Some(source) => {
            let destination = req.to.as_ref().unwrap_or(&req.path);
            restore_file(state, op, &source, destination, req).await
        }
        None => restore_folder(state, op, &req.path, n, req).await,
    }
}

/// The moment `req.at` names, and the file version that answers at `req.path` then for this
/// caller; none when no file does (then the path is restored as a folder). A hidden file is
/// `not_found`.
async fn answering_file(
    state: &AppState,
    op: &Operation,
    req: &RestoreRequest,
) -> AppResult<(Option<VersionRow>, ChangeId)> {
    let tenant = op.tenant;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let max_hops = state.config.limits.links.max_link_hops;
    let resolved = resolve(&mut tx, tenant, &req.path, FollowFinal::Yes, max_hops).await?;
    let mut access = Access::new(tenant, &op.caller);
    access.check_route(&mut tx, &resolved).await?;
    let readable = access.readable(&mut tx).await?;
    let n = at::resolve(&mut tx, tenant, req.at).await?;
    let shown = &resolved.requested;
    let version =
        at::answering_version(&mut tx, tenant, &resolved.physical, shown, n, &readable).await?;
    tx.rollback().await?;
    Ok((version, n))
}

/// Writes `source`'s content to `destination` as a `restore` change, through the write path
/// (so the version rules apply; a restore is never merged into). Under the destination's
/// locks: a file there other than the source is a conflict unless `overwrite` is set;
/// `if_match` guards that file, and `if_unchanged_since` refuses when anything changed at
/// the destination after that change. A deleted source restored to a free path comes back
/// as itself, with its node id (an undelete); a live source restored elsewhere is a copy with
/// a new node. The change's context names the source file and version. A deleted source gets its
/// last ACL back (`LastAcls`); at another path than its own, one it inherited stays behind.
pub async fn restore_file(
    state: &AppState,
    op: &Operation,
    source: &VersionRow,
    destination: &FsPath,
    req: &RestoreRequest,
) -> AppResult<RestoreResponse> {
    check_requested_path(&op.caller, destination)?;
    let precondition = match &req.if_match {
        None => Precondition::None,
        Some(tag) => tag
            .current_version()
            .map(|(node_id, version)| Precondition::IfMatch { node_id, version })
            .ok_or_else(|| AppError::invalid_request("malformed if_match"))?,
    };
    let fields = RestoreAuditFields {
        source_node_id: source.node_id,
        source_change_id: source.change_id,
    };
    let op = &Operation {
        ctx: op.ctx.with_audit_fields(&fields)?,
        ..op.clone()
    };
    let settings = WriteSettings::from_config(&state.config);
    let target = LockPath {
        path: destination,
        follow: FollowFinal::Yes,
    };
    let returned = with_locked_retry(
        state,
        op.tenant,
        target,
        "the restore",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_single_file_write(tx, resolved).await?;
                if let Some(since) = req.if_unchanged_since
                    && changed_since(tx, op.tenant, &resolved.physical, since).await?
                {
                    return Err(AppError::version_conflict(format!(
                        "{} changed after change {since}",
                        resolved.requested
                    )));
                }
                let occupant = resolved
                    .node
                    .as_ref()
                    .filter(|node| node.kind == NodeKind::File)
                    .map(|node| node.id);
                if occupant.is_some_and(|id| id != source.node_id) && !req.overwrite {
                    return Err(AppError::already_exists(&resolved.requested));
                }
                let source_live = lock_node_rows(tx, op.tenant, occupant, source.node_id).await?;
                let undelete = occupant.is_none() && !source_live;
                let own_acl = if undelete {
                    let moved = req.to.is_some() && resolved.physical != source.path;
                    own_acl_of(tx, op.tenant, source.node_id, resolved.carrier_id, moved).await?
                } else {
                    None
                };
                let above = resolved.carrier_id;
                let own_carrier = own_acl.as_ref().map(|_| Resolved {
                    carrier_id: source.node_id.as_carrier(),
                    ..resolved.clone()
                });
                let resolved = own_carrier.as_ref().unwrap_or(resolved);
                let write = WriteRequest {
                    path: destination,
                    content: WriteContent::FromVersion(source.change_id),
                    media_type: occupant
                        .is_none()
                        .then(|| guess_media_type(&resolved.physical))
                        .flatten(),
                    metadata: None,
                    executable: None,
                    external_key: None,
                    precondition,
                    kind: WriteKind::Restore,
                    reinsert_node: undelete.then_some(source.node_id),
                    with_manifest: false,
                };
                let mut dropped = Vec::new();
                write_and_remember(tx, op, &write, resolved, &settings, &mut dropped).await?;
                if let Some(entries) = own_acl {
                    let carrier = source.node_id.as_carrier();
                    grant(tx, op, carrier, &resolved.physical, above, &entries).await?;
                }
                queue_dropped(tx, op.tenant, &dropped).await?;
                Ok(undelete)
            })
        },
    )
    .await?;
    let shown = vec![destination.clone()];
    Ok(if returned {
        RestoreResponse {
            returned: shown,
            ..RestoreResponse::default()
        }
    } else {
        RestoreResponse {
            written: shown,
            ..RestoreResponse::default()
        }
    })
}

/// The ACL of its own that the deleted `file` comes back with under the carrier `above`; `None`
/// when it inherits. `moved`: the caller named another path for it.
async fn own_acl_of(
    conn: &mut PgConnection,
    tenant: TenantId,
    file: NodeId,
    above: CarrierId,
    moved: bool,
) -> AppResult<Option<Vec<AclEntry>>> {
    let mut last = LastAcls::of(conn, tenant, &[file], &HashMap::new()).await?;
    if moved && last.inherited_from(file).is_some() {
        return Ok(None);
    }
    last.load_entries(conn, tenant, [(file, above)], []).await?;
    Ok(last.own_acl(file, above).map(<[AclEntry]>::to_vec))
}

/// The node-row step of a restore, before its source version is locked (the lock order).
/// When the source file is live and is not the destination file, its row is locked
/// `FOR SHARE` too: a save or a move of the source holds its row and then updates the version
/// this restore holds `FOR SHARE`, so the rows come first in the lock order (node rows, then
/// versions). The destination's row (`FOR UPDATE`, as the write takes it again)
/// and the source's are taken in node-id order, so two copies in opposite directions cannot
/// deadlock either. Returns whether the source file is live.
async fn lock_node_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    destination: Option<NodeId>,
    source: NodeId,
) -> AppResult<bool> {
    if destination == Some(source) {
        // The write locks it `FOR UPDATE` before the version.
        return Ok(true);
    }
    let mut ids: Vec<NodeId> = destination.into_iter().chain([source]).collect();
    ids.sort();
    let mut source_live = false;
    for id in ids {
        if id == source {
            source_live = lock_source_node(conn, tenant, source).await?;
        } else {
            locked_file(conn, tenant, id).await?;
        }
    }
    Ok(source_live)
}

/// Locks the source file's row `FOR SHARE`; `false` when the file is gone.
async fn lock_source_node(
    conn: &mut PgConnection,
    tenant: TenantId,
    node: NodeId,
) -> AppResult<bool> {
    let row: Option<NodeId> =
        sqlx::query_scalar("SELECT id FROM nodes WHERE tenant_id = $1 AND id = $2 FOR SHARE")
            .bind(tenant)
            .bind(node)
            .fetch_optional(&mut *conn)
            .await
            .db("restore_lock_source_node")?;
    Ok(row.is_some())
}

/// Whether any change at `path`, or away from it (a move out), came after `since`
/// (`changes_path`, `changes_old_path`).
async fn changed_since(
    conn: &mut PgConnection,
    tenant: TenantId,
    path: &FsPath,
    since: ChangeId,
) -> AppResult<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM changes WHERE tenant_id = $1 AND path = $2 AND id > $3)
             OR EXISTS (SELECT 1 FROM changes
                        WHERE tenant_id = $1 AND old_path = $2 AND id > $3)",
    )
    .bind(tenant)
    .bind(path.as_str())
    .bind(since)
    .fetch_one(&mut *conn)
    .await
    .db("restore_changed_since")
}
