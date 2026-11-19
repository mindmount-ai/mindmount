use mindmount_proto::ids::NodeId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use super::advisory_locks::lock_paths;
use super::anchors::{AnchorChange, AnchorRecord, audit_policy, insert_anchor};
use super::audit::{AuditFields, ChangeRecord, RequestContext, record_change};
use super::folder_versions::{AffectedFolders, affected_folders, lock_and_update_folders};
use super::locking::{LockPath, LockTarget, Locked, with_locked_retry};
use super::node::{delete_node, fetch_node, has_descendants};
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// A `link` row's own context fields.
#[derive(Serialize, Deserialize)]
pub(crate) struct LinkAuditFields {
    /// `None` only after a history read concealed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<FsPath>,
    pub traverse: bool,
}

impl AuditFields for LinkAuditFields {}

const INSERT_LINK_SQL: &str = "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
             VALUES ($1, $2, 'link', $3, $4, $5, $6, $6) RETURNING id";

/// The link path and the target, resolved and locked in one transaction.
struct LockedLink {
    link: Resolved,
    target: Resolved,
}

/// A link path and its target. Locks the link's physical path exclusively, and shared its
/// ancestors, the target's ancestors (so an ACL change above the target cannot give a new
/// anchor a stale carrier) and the target. An implicit target is locked exclusively instead,
/// so two creations cannot both create its anchor.
struct LockLink<'a> {
    path: &'a FsPath,
    target: &'a FsPath,
}

impl LockTarget for LockLink<'_> {
    type Locked = LockedLink;

    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<LockedLink>> {
        let first_target = resolve(conn, tenant, self.target, FollowFinal::Yes, max_hops).await?;
        let first_link = resolve(conn, tenant, self.path, FollowFinal::No, max_hops).await?;
        let materializes_anchor = first_target.node.is_none();
        let mut exclusive = vec![first_link.physical.clone()];
        let mut shared = first_link.physical.ancestors();
        shared.extend(first_target.physical.ancestors());
        if materializes_anchor {
            exclusive.push(first_target.physical.clone());
        } else {
            shared.push(first_target.physical.clone());
        }
        lock_paths(conn, tenant, &exclusive, &shared).await?;

        let target_resolved =
            resolve(conn, tenant, self.target, FollowFinal::Yes, max_hops).await?;
        let link_resolved = resolve(conn, tenant, self.path, FollowFinal::No, max_hops).await?;
        let moved = target_resolved.physical != first_target.physical
            || link_resolved.physical != first_link.physical;
        let target_unlocked = target_resolved.node.is_none() && !materializes_anchor;
        if moved || target_unlocked {
            return Ok(None);
        }
        Ok(Some(LockedLink {
            link: link_resolved,
            target: target_resolved,
        }))
    }
}

/// Creates a link at `path` to the final node behind `target`, anchoring an implicit target
/// folder. The caller must hold `fs:admin` and have passed `check_requested_path` on both.
pub async fn create_link(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    target: &FsPath,
    traverse: bool,
) -> AppResult<EntryMeta> {
    let lock = LockLink { path, target };
    with_locked_retry(
        state,
        op.tenant,
        lock,
        "the link change",
        |Locked { tx, resolved, .. }| Box::pin(create_link_locked(tx, op, traverse, resolved)),
    )
    .await
}

/// The link creation once both paths are locked. Errors name the requested paths.
async fn create_link_locked(
    conn: &mut PgConnection,
    op: &Operation,
    traverse: bool,
    locked: &LockedLink,
) -> AppResult<EntryMeta> {
    let LockedLink { link, target: goal } = locked;
    let path = &link.requested;
    let mut access = op.access();
    access.check_route(conn, link).await?;
    access.check_route(conn, goal).await?;

    if link.node.is_some() || has_descendants(conn, op.tenant, &link.physical).await? {
        return Err(AppError::already_exists(path));
    }
    if link.physical.is_same_or_descendant_of(&goal.physical) {
        return Err(
            AppError::invalid_request("a link cannot target one of its own ancestors").at(path),
        );
    }
    let (target_id, anchor_created) = target_node_id(conn, op.tenant, &op.ctx, goal).await?;

    let link_id: NodeId = sqlx::query_scalar(INSERT_LINK_SQL)
        .bind(op.tenant)
        .bind(link.physical.as_str())
        .bind(target_id)
        .bind(traverse)
        .bind(link.carrier_id)
        .bind(&op.ctx.principal)
        .fetch_one(&mut *conn)
        .await
        .db("create_link_locked")?;
    let audit = op.ctx.with_audit_fields(&LinkAuditFields {
        target: Some(goal.physical.clone()),
        traverse,
    })?;
    let change_id = record_change(
        conn,
        op.tenant,
        &audit,
        &ChangeRecord::link(link_id, &link.physical, link.carrier_id),
    )
    .await?;
    let mut folders = AffectedFolders::default();
    folders.add(&link.policies, &[&link.physical]);
    if anchor_created {
        folders.add(&goal.policies, &[&goal.physical]);
    }
    lock_and_update_folders(conn, op.tenant, change_id, &folders.into_vec()).await?;
    let node = fetch_node(conn, op.tenant, link_id).await?;
    Ok(node.to_entry_after_change(path))
}

/// The id of the node behind the link's target, and whether it was created. An implicit
/// folder (content below, no node) becomes an anchor, audited as created for the link; a
/// path with nothing there is `not_found`.
async fn target_node_id(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    goal: &Resolved,
) -> AppResult<(NodeId, bool)> {
    if let Some(node) = &goal.node {
        return Ok((node.id, false));
    }
    if !has_descendants(conn, tenant, &goal.physical).await? {
        return Err(AppError::not_found(&goal.requested));
    }
    let anchor_id = insert_anchor(
        conn,
        tenant,
        &goal.physical,
        goal.carrier_id,
        &request.principal,
    )
    .await?;
    audit_policy(
        conn,
        tenant,
        request,
        &AnchorRecord {
            anchor_id,
            physical: &goal.physical,
            carrier_id: goal.carrier_id,
            old_carrier_id: None,
        },
        AnchorChange::CreatedForLink,
    )
    .await?;
    Ok((anchor_id, true))
}

/// Removes the link at `path`; its target stays. The caller must hold `fs:admin` and have
/// passed `check_requested_path`.
pub async fn delete_link(state: &AppState, op: &Operation, path: &FsPath) -> AppResult<()> {
    let target = LockPath {
        path,
        follow: FollowFinal::No,
    };
    with_locked_retry(
        state,
        op.tenant,
        target,
        "the link change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                op.access().check_route(tx, resolved).await?;
                let link = match &resolved.node {
                    Some(node) if node.kind == NodeKind::Link => node,
                    Some(_) => return Err(AppError::invalid_request("path is not a link").at(path)),
                    None => return Err(AppError::not_found(path)),
                };
                delete_node(tx, op.tenant, link.id).await?;
                let change_id = record_change(
                    tx,
                    op.tenant,
                    &op.ctx,
                    &ChangeRecord::unlink(link.id, &resolved.physical, link.carrier_id),
                )
                .await?;
                let folders = affected_folders(resolved, &[&resolved.physical]);
                lock_and_update_folders(tx, op.tenant, change_id, &folders).await
            })
        },
    )
    .await
}
