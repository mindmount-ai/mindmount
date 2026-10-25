use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, Perm, link_target_visible};
use super::acl::stored_path;
use super::anchors::{AnchorChange, AnchorRecord, audit_policy, insert_anchor};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, record_change};
use super::files::{fetch_node, has_descendants};
use super::locking::{LockPath, LockTarget, Locked, with_locked_retry};
use super::locks::lock_paths;
use super::node::NodeRow;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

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
        tenant: Uuid,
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
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    target: &FsPath,
    traverse: bool,
) -> AppResult<EntryMeta> {
    let lock = LockLink { path, target };
    with_locked_retry(
        state,
        tenant,
        lock,
        "the link change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                let LockedLink { link, target: goal } = resolved;
                let mut access = Access::new(tenant, caller);
                access.check_route(tx, link).await?;
                access.check_route(tx, goal).await?;

                if link.node.is_some() || has_descendants(tx, tenant, &link.physical).await? {
                    return Err(AppError::already_exists(path));
                }
                if link.physical.is_same_or_descendant_of(&goal.physical) {
                    return Err(AppError::invalid_request(
                        "a link cannot target one of its own ancestors",
                    )
                    .at(path));
                }
                let target_id = match &goal.node {
                    Some(node) => node.id,
                    None if has_descendants(tx, tenant, &goal.physical).await? => {
                        let anchor_id = insert_anchor(
                            tx,
                            tenant,
                            &goal.physical,
                            goal.carrier_id,
                            None,
                            &request.actor,
                        )
                        .await?;
                        audit_policy(
                            tx,
                            tenant,
                            request,
                            &AnchorRecord {
                                anchor_id,
                                physical: &goal.physical,
                                acl_node_id: goal.carrier_id,
                                old_acl_node_id: None,
                            },
                            AnchorChange::CreatedForLink,
                        )
                        .await?;
                        anchor_id
                    }
                    None => return Err(AppError::not_found(target)),
                };

                let link_id: Uuid = sqlx::query_scalar(INSERT_LINK_SQL)
                    .bind(tenant)
                    .bind(link.physical.as_str())
                    .bind(target_id)
                    .bind(traverse)
                    .bind(link.carrier_id)
                    .bind(&request.actor)
                    .fetch_one(&mut *tx)
                    .await?;
                let audit = RequestContext {
                    context: Some(json!({
                        "target": goal.physical,
                        "traverse": traverse,
                        "caller_context": request.context,
                    })),
                    ..request.clone()
                };
                record_change(
                    tx,
                    tenant,
                    &audit,
                    &ChangeRecord {
                        node_id: link_id,
                        op: ChangeOp::Link,
                        path: &link.physical,
                        old_path: None,
                        acl_node_id: link.carrier_id,
                        old_acl_node_id: None,
                        content_sha256: None,
                        size_bytes: None,
                    },
                )
                .await?;
                let node = fetch_node(tx, tenant, link_id).await?;
                Ok(node.to_entry(path, true))
            })
        },
    )
    .await
}

/// Removes the link at `path`; its target stays. The caller must hold `fs:admin` and have
/// passed `check_requested_path`.
pub async fn delete_link(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
) -> AppResult<()> {
    let target = LockPath {
        path,
        follow: FollowFinal::No,
    };
    with_locked_retry(
        state,
        tenant,
        target,
        "the link change",
        |Locked { tx, resolved, .. }| {
            Box::pin(async move {
                Access::new(tenant, caller)
                    .check_route(tx, resolved)
                    .await?;
                let link = match &resolved.node {
                    Some(node) if node.kind == NodeKind::Link => node.clone(),
                    Some(_) => return Err(AppError::invalid_request("path is not a link").at(path)),
                    None => return Err(AppError::not_found(path)),
                };
                sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant)
                    .bind(link.id)
                    .execute(&mut *tx)
                    .await?;
                record_change(
                    tx,
                    tenant,
                    request,
                    &ChangeRecord {
                        node_id: link.id,
                        op: ChangeOp::Unlink,
                        path: &resolved.physical,
                        old_path: None,
                        acl_node_id: link.acl_node_id,
                        old_acl_node_id: None,
                        content_sha256: None,
                        size_bytes: None,
                    },
                )
                .await?;
                Ok(())
            })
        },
    )
    .await
}

impl Access<'_> {
    /// The caller's permission on a link's target, or `None` when the link must stay hidden
    /// (`link_target_visible`). A folder target seen only through readable content below it
    /// grants nothing on its own node.
    pub async fn link_target_perm(
        &mut self,
        conn: &mut PgConnection,
        link: &NodeRow,
    ) -> AppResult<Option<Perm>> {
        let target_id = link
            .target_id
            .ok_or_else(|| AppError::internal("link without a target"))?;
        let target = fetch_node(conn, self.tenant, target_id).await?;
        let readable = self.readable(conn).await?;
        let visible = link_target_visible(
            conn,
            self.tenant,
            self.caller,
            &stored_path(&target.path)?,
            target.acl_node_id,
            target.kind,
            readable.as_deref(),
        )
        .await?;
        if !visible {
            return Ok(None);
        }
        let perm = self.perm(conn, target.acl_node_id).await?;
        Ok(Some(Perm {
            read: perm.read,
            write: perm.read && perm.write,
        }))
    }
}
