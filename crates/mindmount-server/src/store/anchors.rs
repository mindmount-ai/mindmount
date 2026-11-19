use mindmount_proto::api::{AnchorEntry, AnchorsResponse, HistorySetting};
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use serde::Serialize;
use sqlx::PgConnection;

use super::acl::{audit_carrier_removed, parent_carrier, unmake_carrier_locked};
use super::audit::{AuditFields, ChangeRecord, RequestContext, record_change};
use super::folder_versions::affected_folders;
use super::history_policy::{
    AppliedPolicyChange, PolicyChange, PolicySetting, apply_policy_change,
};
use super::locking::{LockPath, Locked, with_locked_retry};
use super::node::{HistoryFlag, delete_node, fetch_node};
use super::resolver::FollowFinal;
use crate::app::AppState;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// Creates a folder node at `physical` that inherits from `carrier_id`. Anchors exist to
/// hold an ACL, a history policy or history stamps (when the folder's history started or
/// ended), or to be a link target.
pub async fn insert_anchor(
    conn: &mut PgConnection,
    tenant: TenantId,
    physical: &FsPath,
    carrier_id: CarrierId,
    principal: &str,
) -> AppResult<NodeId> {
    sqlx::query_scalar(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, 'dir', $3, $4, $4) RETURNING id",
    )
    .bind(tenant)
    .bind(physical.as_str())
    .bind(carrier_id)
    .bind(principal)
    .fetch_one(&mut *conn)
    .await
    .db("insert_anchor")
}

/// What happened to an anchor, recorded in its `policy` audit row's context.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AnchorChange {
    /// Created, or its history policy set, by `PUT /v1/anchors`.
    Set(PolicySetting),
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
        let policy = match self {
            Self::Set(setting) => Some(PolicyAudit::of(setting)),
            Self::CreatedForLink | Self::CreatedForAcl | Self::Deleted => None,
        };
        let (created_for_link, created_for_acl, deleted) = match self {
            Self::Set(_) => (false, false, false),
            Self::CreatedForLink => (true, false, false),
            Self::CreatedForAcl => (false, true, false),
            Self::Deleted => (false, false, true),
        };
        AnchorAuditFields {
            created_for_link,
            created_for_acl,
            deleted,
            policy,
        }
    }
}

/// The history policy a `PUT /v1/anchors` set, as its audit row records it: `history` is
/// `"on"`, `"off"` or `null` (inherit), `window_days` is set only with `"on"`.
#[derive(Serialize)]
struct PolicyAudit {
    history: Option<HistorySetting>,
    window_days: Option<u16>,
}

impl PolicyAudit {
    fn of(setting: PolicySetting) -> Self {
        let (history, window_days) = match setting {
            PolicySetting::Inherit => (None, None),
            PolicySetting::On { window_days } => (Some(HistorySetting::On), Some(window_days)),
            PolicySetting::Off => (Some(HistorySetting::Off), None),
        };
        Self {
            history,
            window_days,
        }
    }
}

/// An anchor change as its `policy` row's context records it; the three flags are left out
/// when false.
#[derive(Serialize)]
struct AnchorAuditFields {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    created_for_link: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    created_for_acl: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    deleted: bool,
    #[serde(flatten)]
    policy: Option<PolicyAudit>,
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

/// One `policy` audit row for a created, changed or removed anchor; returns its change id.
pub(crate) async fn audit_policy(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    anchor: &AnchorRecord<'_>,
    change: AnchorChange,
) -> AppResult<ChangeId> {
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
    .await
}

/// Creates the anchor at `path` if there is none, and sets its history policy to `setting`
/// (spec 4). The caller must hold `fs:admin` and have passed `check_requested_path`.
pub async fn put_anchor(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    setting: PolicySetting,
) -> AppResult<EntryMeta> {
    let cap = state.config.limits.listing.max_subtree_nodes;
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
                let (anchor_id, created) = match &resolved.node {
                    Some(node) if node.kind != NodeKind::Dir => {
                        return Err(AppError::invalid_request("path is not a folder").at(path));
                    }
                    Some(node) => (node.id, false),
                    None => {
                        let id = insert_anchor(
                            tx,
                            op.tenant,
                            &resolved.physical,
                            resolved.carrier_id,
                            &op.ctx.principal,
                        )
                        .await?;
                        (id, true)
                    }
                };
                let anchor = fetch_node(tx, op.tenant, anchor_id).await?;
                let change_id = audit_policy(
                    tx,
                    op.tenant,
                    &op.ctx,
                    &AnchorRecord {
                        anchor_id,
                        physical: &resolved.physical,
                        carrier_id: anchor.carrier_id,
                        old_carrier_id: None,
                    },
                    AnchorChange::Set(setting),
                )
                .await?;
                let entry_folders = if created {
                    affected_folders(resolved, &[&resolved.physical])
                } else {
                    Vec::new()
                };
                let applied = AppliedPolicyChange {
                    change: PolicyChange::Set(setting),
                    change_id,
                    entry_folders,
                    cap,
                };
                apply_policy_change(tx, op.tenant, resolved, &anchor, applied).await?;
                Ok(anchor.to_entry_after_change(path))
            })
        },
    )
    .await
}

/// Removes the anchor at `path`; a carrier anchor's nodes fall back to the parent carrier
/// first. An anchor with a history start or end keeps its row as an inherit anchor with those
/// stamps (its ACL and policy cleared), so a later point-in-time view still finds the period
/// its history did not cover. The caller must hold `fs:admin` and have passed
/// `check_requested_path`.
pub async fn delete_anchor(state: &AppState, op: &Operation, path: &FsPath) -> AppResult<()> {
    let max_hops = state.config.limits.links.max_link_hops;
    let cap = state.config.limits.listing.max_subtree_nodes;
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
                let (since, until) = anchor.history.stamps();
                let keeps_stamps = since.is_some() || until.is_some();
                if !keeps_stamps {
                    delete_node(tx, op.tenant, anchor.id).await?;
                }
                let change_id = audit_policy(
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
                let applied = if keeps_stamps {
                    AppliedPolicyChange {
                        change: PolicyChange::Set(PolicySetting::Inherit),
                        change_id,
                        entry_folders: Vec::new(),
                        cap,
                    }
                } else {
                    AppliedPolicyChange {
                        change: PolicyChange::Remove,
                        change_id,
                        entry_folders: affected_folders(resolved, &[&resolved.physical]),
                        cap,
                    }
                };
                apply_policy_change(tx, op.tenant, resolved, anchor, applied).await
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

/// One page of `GET /v1/anchors`.
#[derive(Debug, Clone, Copy)]
pub struct AnchorsPage<'a> {
    /// The anchors at or below it, physically (links are not followed: a link is no anchor).
    pub path: &'a FsPath,
    /// Continue after this anchor's path.
    pub cursor: Option<&'a FsPath>,
    pub limit: usize,
}

/// The anchors at or below `$2` (`$3`, `$4`: its descendant bounds), after the cursor `$5`,
/// in path order, each with the size of the versions its policy made: one aggregate per
/// anchor through `versions_policy`. Computed when asked (an admin request).
pub const LIST_ANCHORS_SQL: &str = "SELECT n.path, n.history, n.history_window_days,
            n.history_since, n.history_until, s.versions, s.bytes_inline, s.bytes_object
     FROM nodes n
     CROSS JOIN LATERAL (
         SELECT count(*) AS versions,
                coalesce(sum(octet_length(v.content)), 0)::bigint AS bytes_inline,
                coalesce(sum(v.size_bytes) FILTER (WHERE v.chunk_ids IS NOT NULL), 0)::bigint
                    AS bytes_object
         FROM versions v WHERE v.tenant_id = $1 AND v.policy_node_id = n.id) s
     WHERE n.tenant_id = $1 AND n.kind = 'dir'
       AND (n.path = $2 OR (n.path > $3 AND n.path < $4))
       AND n.path > $5
     ORDER BY n.path LIMIT $6";

#[derive(sqlx::FromRow)]
struct AnchorRow {
    path: FsPath,
    #[sqlx(flatten)]
    history: HistoryFlag,
    versions: i64,
    bytes_inline: i64,
    bytes_object: i64,
}

impl AnchorRow {
    fn into_entry(self) -> AnchorEntry {
        let (history, window_days, history_since, history_until) = match self.history {
            HistoryFlag::Inherit { since, until } => (None, None, since, until),
            HistoryFlag::On { window_days, since } => (
                Some(HistorySetting::On),
                Some(window_days),
                Some(since),
                None,
            ),
            HistoryFlag::Off { since, until } => (Some(HistorySetting::Off), None, since, until),
        };
        let count = |value: i64| u64::try_from(value).unwrap_or_default();
        AnchorEntry {
            path: self.path,
            history,
            window_days,
            history_since,
            history_until,
            versions: count(self.versions),
            bytes_inline: count(self.bytes_inline),
            bytes_object: count(self.bytes_object),
        }
    }
}

/// The anchors at or below `page.path` with their history policy and history size (spec 4,
/// `GET /v1/anchors`). The caller must hold `fs:admin` and have passed `check_requested_path`.
pub async fn list_anchors(
    state: &AppState,
    tenant: TenantId,
    page: AnchorsPage<'_>,
) -> AppResult<AnchorsResponse> {
    let (lower, upper) = page.path.descendant_bounds();
    let after = page.cursor.map_or("", FsPath::as_str);
    let fetch = i64::try_from(page.limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut rows: Vec<AnchorRow> = sqlx::query_as(LIST_ANCHORS_SQL)
        .bind(tenant)
        .bind(page.path.as_str())
        .bind(lower)
        .bind(upper)
        .bind(after)
        .bind(fetch)
        .fetch_all(&mut *tx)
        .await
        .db("list_anchors")?;
    tx.commit().await?;
    let has_more = rows.len() > page.limit;
    rows.truncate(page.limit);
    let anchors: Vec<AnchorEntry> = rows.into_iter().map(AnchorRow::into_entry).collect();
    let next_cursor = has_more
        .then(|| anchors.last().map(|entry| entry.path.clone()))
        .flatten();
    Ok(AnchorsResponse {
        anchors,
        next_cursor,
    })
}
