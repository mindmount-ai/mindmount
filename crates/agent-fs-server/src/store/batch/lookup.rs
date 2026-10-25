use agent_fs_proto::api::LookupRequest;
use agent_fs_proto::types::EntryMeta;
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::{Access, paths_allow};
use crate::store::external_key::validate_external_key;
use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow, stored_path};

/// Nodes by id or external key, at their physical paths. A node is returned only when the
/// caller can read its carrier and the token's paths cover it; a link, only when its target
/// is visible (`Access::can_see_target`).
pub async fn lookup(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &LookupRequest,
) -> AppResult<Vec<EntryMeta>> {
    let ids = request.node_ids.as_deref().unwrap_or_default();
    let keys = request.external_keys.as_deref().unwrap_or_default();
    let max = state.config.limits.batch.batch_max_paths;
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
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS}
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
        let path = stored_path(&row.path)?;
        if !paths_allow(caller, &[&path]) || !access.can_see_target(&mut tx, &row).await? {
            continue;
        }
        let can_write = access.perm(&mut tx, row.acl_node_id).await?.write;
        entries.push(row.to_entry(&path, can_write));
    }
    tx.commit().await?;
    Ok(entries)
}
