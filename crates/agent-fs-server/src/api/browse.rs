use std::collections::HashMap;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse};
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use uuid::Uuid;

use super::headers::parse_query_path;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::{
    Need, carrier_perm, check, check_requested_path, folder_visibility, paths_allow,
    readable_carrier_ids,
};
use crate::store::links::link_target_perm;
use crate::store::listing::list_children;
use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use crate::store::resolver::{FollowFinal, resolve};

const DEFAULT_LIST_LIMIT: usize = 100;

#[derive(Deserialize)]
pub struct StatQuery {
    pub path: String,
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub path: String,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// Reports the node at `path`. A link in the final segment is reported itself (lstat), and
/// only when the caller can see its target; links before it are followed.
pub async fn stat(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<StatQuery>,
) -> AppResult<Json<EntryMeta>> {
    caller.require_read()?;
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let tenant = state.tenant_id(&caller).await?;
    let max_hops = state.config.limits.max_link_hops;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, &path, FollowFinal::No, max_hops).await?;
    if let Some(link) = resolved.node.as_ref().filter(|node| node.kind == "link") {
        check(&mut tx, tenant, &caller, &resolved, Need::Read).await?;
        let target_perm = link_target_perm(&mut tx, tenant, &caller, link, max_hops)
            .await?
            .ok_or_else(|| AppError::not_found(&path))?;
        tx.commit().await?;
        return Ok(Json(link.to_entry(&path, target_perm.write)));
    }
    if let Some(file) = resolved.node.as_ref().filter(|node| node.kind == "file") {
        let perm = check(&mut tx, tenant, &caller, &resolved, Need::Read).await?;
        return Ok(Json(file.to_entry(&path, perm.write)));
    }
    let readable = readable_carrier_ids(&mut tx, tenant, &caller).await?;
    let perm = folder_visibility(&mut tx, tenant, &caller, &resolved, readable.as_deref())
        .await?
        .ok_or_else(|| AppError::not_found(&path))?;
    tx.commit().await?;
    // An anchor the caller cannot read shows exactly as `list` shows it: an implicit folder.
    Ok(Json(match &resolved.node {
        Some(anchor) if perm.read => anchor.to_entry(&path, perm.write),
        _ => EntryMeta::implicit_dir(path, perm.write),
    }))
}

pub async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<ListResponse>> {
    caller.require_read()?;
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    if let Some(cursor) = &query.cursor {
        path.join(cursor)
            .map_err(|_| AppError::invalid_request("cursor must be a single name"))?;
    }
    let limit = query
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .min(state.config.limits.list_max)
        .max(1);
    let tenant = state.tenant_id(&caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        &path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let readable = readable_carrier_ids(&mut tx, tenant, &caller).await?;
    let folder_writable =
        folder_visibility(&mut tx, tenant, &caller, &resolved, readable.as_deref())
            .await?
            .ok_or_else(|| AppError::not_found(&path))?
            .write;
    if let Some(file) = resolved.node.as_ref().filter(|node| node.kind == "file") {
        let obstruction = resolved.obstruction(file.acl_node_id, resolved.physical.clone());
        return Err(AppError::not_a_directory(&path).obstructed_by(obstruction));
    }

    let mut children = list_children(
        &mut tx,
        tenant,
        &resolved.physical,
        readable.as_deref(),
        query.cursor.as_deref(),
        limit,
    )
    .await?;
    let has_more = children.len() > limit;
    children.truncate(limit);

    let child_prefix = resolved.physical.child_prefix();
    let child_paths: Vec<String> = children
        .iter()
        .map(|child| format!("{child_prefix}{}", child.name))
        .collect();
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    )))
    .bind(tenant)
    .bind(&child_paths)
    .fetch_all(&mut *tx)
    .await?;
    // The rows all sit directly under the listed folder, so their names are unique. A child
    // listed as implicit can still have a row: an anchor the caller cannot read.
    let rows: HashMap<String, NodeRow> = rows
        .into_iter()
        .map(|row| (row.path.rsplit('/').next().unwrap_or("").to_owned(), row))
        .collect();

    let target_ids: Vec<Uuid> = rows.values().filter_map(|row| row.target_id).collect();
    let target_carriers: HashMap<Uuid, Uuid> = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, acl_node_id FROM nodes WHERE tenant_id = $1 AND id = ANY($2)",
    )
    .bind(tenant)
    .bind(&target_ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();

    let mut writable_by_carrier: HashMap<Uuid, bool> = HashMap::new();
    let mut entries = Vec::with_capacity(children.len());
    for child in &children {
        let shown = path.join(&child.name).map_err(AppError::invalid_path)?;
        let row = rows.get(&child.name);
        if child.explicit_kind.is_none() {
            let is_unreadable_anchor = row.is_some();
            entries.push(EntryMeta::implicit_dir(
                shown,
                folder_writable && !is_unreadable_anchor,
            ));
            continue;
        }
        let Some(row) = row else {
            continue;
        };
        // A link is listed only when its target is readable and inside the token's paths:
        // its `link_target` would otherwise reveal a path the caller may not see.
        let effective_carrier = match row.target_id {
            Some(target) => {
                let target_path = row
                    .target_path
                    .as_deref()
                    .and_then(|raw| FsPath::parse(raw).ok());
                if !target_path.is_some_and(|target| paths_allow(&caller, &[&target])) {
                    continue;
                }
                let Some(&carrier) = target_carriers.get(&target) else {
                    continue;
                };
                if !readable.as_ref().is_none_or(|ids| ids.contains(&carrier)) {
                    continue;
                }
                carrier
            }
            None => row.acl_node_id,
        };
        let can_write = match writable_by_carrier.get(&effective_carrier) {
            Some(&writable) => writable,
            None => {
                let writable = carrier_perm(&mut tx, tenant, &caller, effective_carrier)
                    .await?
                    .write;
                writable_by_carrier.insert(effective_carrier, writable);
                writable
            }
        };
        entries.push(row.to_entry(&shown, can_write));
    }
    tx.commit().await?;
    let next_cursor = has_more
        .then(|| children.last().map(|child| child.name.clone()))
        .flatten();
    Ok(Json(ListResponse {
        entries,
        next_cursor,
    }))
}
