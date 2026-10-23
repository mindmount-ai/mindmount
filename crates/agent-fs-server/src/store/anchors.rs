use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::check_route;
use super::acl::{audit_carrier_removed, parent_carrier, unmake_carrier_locked};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{MAX_RESOLVE_ATTEMPTS, fetch_node, resolve_and_lock, wait_before_attempt};
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

/// Creates a folder node at `physical` that inherits from `acl_node_id`. Anchors exist to
/// hold a snapshot policy, an ACL, or to be a link target.
pub async fn insert_anchor(
    conn: &mut PgConnection,
    tenant: Uuid,
    physical: &FsPath,
    acl_node_id: Uuid,
    snapshots: Option<bool>,
    actor: &str,
) -> AppResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, snapshots, created_by, modified_by)
         VALUES ($1, $2, 'dir', $3, $4, $5, $5) RETURNING id",
    )
    .bind(tenant)
    .bind(physical.as_str())
    .bind(acl_node_id)
    .bind(snapshots)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await?)
}

/// What happened to an anchor, recorded in its `policy` audit row's context.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AnchorChange {
    /// Created or updated by `PUT /v1/anchors`.
    Set { snapshots: Option<bool> },
    /// Created to be the target of a new link.
    CreatedForLink,
    /// Removed, by `DELETE /v1/anchors` or as an unused former carrier.
    Deleted,
}

impl AnchorChange {
    fn context(self, caller_context: &Option<serde_json::Value>) -> serde_json::Value {
        match self {
            Self::Set { snapshots } => {
                json!({ "snapshots": snapshots, "caller_context": caller_context })
            }
            Self::CreatedForLink => {
                json!({ "snapshots": null, "created_for_link": true, "caller_context": caller_context })
            }
            Self::Deleted => {
                json!({ "snapshots": null, "deleted": true, "caller_context": caller_context })
            }
        }
    }
}

/// The anchor at `physical` after the change: its id and carrier, and its carrier before
/// (`None` when the change kept it).
pub(crate) struct AnchorRecord<'a> {
    pub anchor_id: Uuid,
    pub physical: &'a FsPath,
    pub acl_node_id: Uuid,
    pub old_acl_node_id: Option<Uuid>,
}

/// One `policy` audit row for a created, changed or removed anchor.
pub(crate) async fn audit_policy(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    anchor: &AnchorRecord<'_>,
    change: AnchorChange,
) -> AppResult<()> {
    let request = RequestContext {
        context: Some(change.context(&request.context)),
        ..request.clone()
    };
    record_change(
        conn,
        tenant,
        &request,
        &ChangeRecord {
            node_id: anchor.anchor_id,
            op: ChangeOp::Policy,
            path: anchor.physical,
            old_path: None,
            acl_node_id: anchor.acl_node_id,
            old_acl_node_id: anchor.old_acl_node_id,
            content_sha256: None,
            size_bytes: None,
        },
    )
    .await?;
    Ok(())
}

/// Creates the anchor at `path`, or sets its snapshot policy. The caller must hold
/// `fs:admin` and have passed `check_requested_path`.
pub async fn put_anchor(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    snapshots: Option<bool>,
) -> AppResult<EntryMeta> {
    let max_hops = state.config.limits.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) =
            resolve_and_lock(&mut tx, tenant, path, FollowFinal::Yes, max_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        check_route(&mut tx, tenant, caller, &resolved).await?;
        let anchor_id = match &resolved.node {
            Some(node) if node.kind != "dir" => {
                return Err(AppError::invalid_request("path is not a folder").at(path));
            }
            Some(node) => {
                sqlx::query(
                    "UPDATE nodes SET snapshots = $3, modified_by = $4, modified_at = now()
                     WHERE tenant_id = $1 AND id = $2",
                )
                .bind(tenant)
                .bind(node.id)
                .bind(snapshots)
                .bind(&request.actor)
                .execute(&mut *tx)
                .await?;
                node.id
            }
            None => {
                insert_anchor(
                    &mut tx,
                    tenant,
                    &resolved.physical,
                    resolved.carrier_id,
                    snapshots,
                    &request.actor,
                )
                .await?
            }
        };
        let anchor = fetch_node(&mut tx, tenant, anchor_id).await?;
        audit_policy(
            &mut tx,
            tenant,
            request,
            &AnchorRecord {
                anchor_id,
                physical: &resolved.physical,
                acl_node_id: anchor.acl_node_id,
                old_acl_node_id: None,
            },
            AnchorChange::Set { snapshots },
        )
        .await?;
        tx.commit().await?;
        return Ok(anchor.to_entry(path, true));
    }
    Err(AppError::unavailable(
        "the path kept changing during the anchor change; retry",
    ))
}

/// Removes the anchor at `path`; a carrier anchor's nodes fall back to the parent carrier
/// first. The caller must hold `fs:admin` and have passed `check_requested_path`.
pub async fn delete_anchor(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
) -> AppResult<()> {
    let max_hops = state.config.limits.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) =
            resolve_and_lock(&mut tx, tenant, path, FollowFinal::Yes, max_hops).await?
        else {
            tx.rollback().await?;
            continue;
        };
        check_route(&mut tx, tenant, caller, &resolved).await?;
        if resolved.physical.is_root() {
            return Err(AppError::invalid_request("the root anchor cannot be removed").at(path));
        }
        let anchor = resolved
            .node
            .clone()
            .filter(|node| node.kind == "dir")
            .ok_or_else(|| AppError::invalid_request("path is not an anchor").at(path))?;
        if is_link_target(&mut tx, tenant, anchor.id).await? {
            return Err(
                AppError::invalid_request("links point at this anchor; delete them first").at(path),
            );
        }
        let parent = parent_carrier(&mut tx, tenant, &resolved.physical, max_hops).await?;
        if anchor.is_carrier() {
            unmake_carrier_locked(&mut tx, tenant, &anchor, parent).await?;
            audit_carrier_removed(
                &mut tx,
                tenant,
                request,
                &anchor,
                &resolved.physical,
                parent,
            )
            .await?;
        }
        sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(anchor.id)
            .execute(&mut *tx)
            .await?;
        audit_policy(
            &mut tx,
            tenant,
            request,
            &AnchorRecord {
                anchor_id: anchor.id,
                physical: &resolved.physical,
                acl_node_id: parent,
                old_acl_node_id: Some(anchor.acl_node_id),
            },
            AnchorChange::Deleted,
        )
        .await?;
        tx.commit().await?;
        return Ok(());
    }
    Err(AppError::unavailable(
        "the path kept changing during the anchor change; retry",
    ))
}

async fn is_link_target(conn: &mut PgConnection, tenant: Uuid, node: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND target_id = $2)",
    )
    .bind(tenant)
    .bind(node)
    .fetch_one(&mut *conn)
    .await?)
}
