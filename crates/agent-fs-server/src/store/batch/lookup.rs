use agent_fs_proto::api::LookupRequest;
use agent_fs_proto::types::{EntryMeta, NodeKind};
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::{Access, link_target_visible, paths_allow};
use crate::store::external_key::validate_external_key;
use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow, stored_path};

#[derive(sqlx::FromRow)]
struct LookupRow {
    #[sqlx(flatten)]
    node: NodeRow,
    /// Carrier of a link's target; `None` for other nodes.
    target_carrier: Option<Uuid>,
    /// Kind of a link's target; `None` for other nodes.
    target_kind: Option<NodeKind>,
}

/// Nodes by id or external key, at their physical paths. A node is returned only when the
/// caller can read its carrier and the token's paths cover it; a link, only when its target
/// is visible (`link_target_visible`).
pub async fn lookup(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &LookupRequest,
) -> AppResult<Vec<EntryMeta>> {
    let ids = request.node_ids.as_deref().unwrap_or_default();
    let keys = request.external_keys.as_deref().unwrap_or_default();
    let max = state.config.limits.batch_max_paths;
    if ids.len() + keys.len() > max {
        return Err(AppError::too_large(format!(
            "at most {max} ids and keys per lookup"
        )));
    }
    for key in keys {
        validate_external_key(key)?;
    }
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut access = Access::new(tenant, caller);
    let readable = access.readable(&mut tx).await?;
    let rows: Vec<LookupRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS}, t.acl_node_id AS target_carrier, t.kind AS target_kind
         FROM {NODE_FROM}
         WHERE n.tenant_id = $1 AND (n.id = ANY($2) OR n.external_key = ANY($3))
           AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
         ORDER BY n.path"
    )))
    .bind(tenant)
    .bind(ids)
    .bind(keys)
    .bind(readable.as_deref())
    .fetch_all(&mut *tx)
    .await?;

    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let path = stored_path(&row.node.path)?;
        if !paths_allow(caller, &[&path]) {
            continue;
        }
        if row.node.target_id.is_some() {
            let (Some(carrier), Some(kind), Some(target)) = (
                row.target_carrier,
                row.target_kind,
                row.node.target_path.as_deref(),
            ) else {
                continue;
            };
            let visible = link_target_visible(
                &mut tx,
                tenant,
                caller,
                &stored_path(target)?,
                carrier,
                kind,
                readable.as_deref(),
            )
            .await?;
            if !visible {
                continue;
            }
        }
        let can_write = access.perm(&mut tx, row.node.acl_node_id).await?.write;
        entries.push(row.node.to_entry(&path, can_write));
    }
    tx.commit().await?;
    Ok(entries)
}
