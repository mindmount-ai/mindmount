use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use serde::Serialize;
use sqlx::PgConnection;

use super::acl::{audit_carrier_removed, parent_carrier, unmake_carrier_locked};
use super::audit::{AuditFields, ChangeRecord, RequestContext, record_change};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{SnapshotPolicy, delete_node, fetch_node};
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// Creates a folder node at `physical` that inherits from `carrier_id`. Anchors exist to
/// hold a snapshot policy, an ACL, or to be a link target.
pub async fn insert_anchor(
    conn: &mut PgConnection,
    tenant: TenantId,
    physical: &FsPath,
    carrier_id: CarrierId,
    snapshots: SnapshotPolicy,
    actor: &str,
) -> AppResult<NodeId> {
    sqlx::query_scalar(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, snapshots, created_by, modified_by)
         VALUES ($1, $2, 'dir', $3, $4, $5, $5) RETURNING id",
    )
    .bind(tenant)
    .bind(physical.as_str())
    .bind(carrier_id)
    .bind(Option::<bool>::from(snapshots))
    .bind(actor)
    .fetch_one(&mut *conn)
    .await
    .db("insert_anchor")
}

/// What happened to an anchor, recorded in its `policy` audit row's context.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AnchorChange {
    /// Created or updated by `PUT /v1/anchors`.
    Set { snapshots: SnapshotPolicy },
    /// Created to be the target of a new link.
    CreatedForLink,
    /// Created by `PUT /v1/acl` on a path with no node.
    CreatedForAcl,
    /// Removed, by `DELETE /v1/anchors` or as an unused former carrier.
    Deleted,
}

impl AnchorChange {
    /// The audit fields that say what happened to the anchor.
    fn fields(self) -> AnchorAuditFields {
        let (snapshots, created_for_link, created_for_acl, deleted) = match self {
            Self::Set { snapshots } => (Option::<bool>::from(snapshots), false, false, false),
            Self::CreatedForLink => (None, true, false, false),
            Self::CreatedForAcl => (None, false, true, false),
            Self::Deleted => (None, false, false, true),
        };
        AnchorAuditFields {
            snapshots,
            created_for_link,
            created_for_acl,
            deleted,
        }
    }
}

/// An anchor change as its `policy` row's context records it; the three flags are left out
/// when false.
#[derive(Serialize)]
struct AnchorAuditFields {
    snapshots: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    created_for_link: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    created_for_acl: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    deleted: bool,
}

impl AuditFields for AnchorAuditFields {}

/// The anchor at `physical` after the change: its id and carrier, and its carrier before
/// (`None` when the change kept it).
pub(crate) struct AnchorRecord<'a> {
    pub anchor_id: NodeId,
    pub physical: &'a FsPath,
    pub carrier_id: CarrierId,
    pub old_carrier_id: Option<CarrierId>,
}

/// One `policy` audit row for a created, changed or removed anchor.
pub(crate) async fn audit_policy(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    anchor: &AnchorRecord<'_>,
    change: AnchorChange,
) -> AppResult<()> {
    let request = request.with_audit_fields(&change.fields())?;
    record_change(
        conn,
        tenant,
        &request,
        &ChangeRecord::policy(
            anchor.anchor_id,
            anchor.physical,
            anchor.carrier_id,
            anchor.old_carrier_id,
        ),
    )
    .await?;
    Ok(())
}

/// Creates the anchor at `path`, or sets its snapshot policy. The caller must hold
/// `fs:admin` and have passed `check_requested_path`.
pub async fn put_anchor(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    snapshots: SnapshotPolicy,
) -> AppResult<EntryMeta> {
    let target = LockPath {
        path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the anchor change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_route(tx, resolved).await?;
                let anchor_id = match &resolved.node {
                    Some(node) if node.kind != NodeKind::Dir => {
                        return Err(AppError::invalid_request("path is not a folder").at(path));
                    }
                    Some(node) => {
                        sqlx::query(
                            "UPDATE nodes SET snapshots = $3, modified_by = $4, modified_at = now()
                     WHERE tenant_id = $1 AND id = $2",
                        )
                        .bind(op.tenant)
                        .bind(node.id)
                        .bind(Option::<bool>::from(snapshots))
                        .bind(&op.ctx.actor)
                        .execute(&mut *tx)
                        .await
                        .db("put_anchor")?;
                        node.id
                    }
                    None => {
                        insert_anchor(
                            tx,
                            op.tenant,
                            &resolved.physical,
                            resolved.carrier_id,
                            snapshots,
                            &op.ctx.actor,
                        )
                        .await?
                    }
                };
                let anchor = fetch_node(tx, op.tenant, anchor_id).await?;
                audit_policy(
                    tx,
                    op.tenant,
                    &op.ctx,
                    &AnchorRecord {
                        anchor_id,
                        physical: &resolved.physical,
                        carrier_id: anchor.carrier_id,
                        old_carrier_id: None,
                    },
                    AnchorChange::Set { snapshots },
                )
                .await?;
                Ok(anchor.to_entry_after_change(path))
            })
        },
    )
    .await
}

/// Removes the anchor at `path`; a carrier anchor's nodes fall back to the parent carrier
/// first. The caller must hold `fs:admin` and have passed `check_requested_path`.
pub async fn delete_anchor(state: &AppState, op: &Operation, path: &FsPath) -> AppResult<()> {
    let max_hops = state.config.limits.links.max_link_hops;
    let target = LockPath {
        path,
        follow: FollowFinal::Yes,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the anchor change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_route(tx, resolved).await?;
                if resolved.physical.is_root() {
                    return Err(
                        AppError::invalid_request("the root anchor cannot be removed").at(path),
                    );
                }
                let anchor = resolved
                    .node
                    .as_ref()
                    .filter(|node| node.kind == NodeKind::Dir)
                    .ok_or_else(|| AppError::invalid_request("path is not an anchor").at(path))?;
                if is_link_target(tx, op.tenant, anchor.id).await? {
                    return Err(AppError::invalid_request(
                        "links point at this anchor; delete them first",
                    )
                    .at(path));
                }
                let parent = parent_carrier(tx, op.tenant, &resolved.physical, max_hops).await?;
                if anchor.is_carrier() {
                    unmake_carrier_locked(tx, op.tenant, anchor, parent).await?;
                    audit_carrier_removed(
                        tx,
                        op.tenant,
                        &op.ctx,
                        anchor,
                        &resolved.physical,
                        parent,
                    )
                    .await?;
                }
                delete_node(tx, op.tenant, anchor.id).await?;
                audit_policy(
                    tx,
                    op.tenant,
                    &op.ctx,
                    &AnchorRecord {
                        anchor_id: anchor.id,
                        physical: &resolved.physical,
                        carrier_id: parent,
                        old_carrier_id: Some(anchor.carrier_id),
                    },
                    AnchorChange::Deleted,
                )
                .await?;
                Ok(())
            })
        },
    )
    .await
}

async fn is_link_target(
    conn: &mut PgConnection,
    tenant: TenantId,
    node: NodeId,
) -> AppResult<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND target_id = $2)",
    )
    .bind(tenant)
    .bind(node)
    .fetch_one(&mut *conn)
    .await
    .db("is_link_target")
}
