use std::collections::HashMap;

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
    Need, PermCache, Target, carrier_perm, check_requested_path, classify_target, folder_visibility,
};
use crate::store::links::link_target_perm;
use crate::store::listing::{ChildNode, list_children, visible_children};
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
#[utoipa::path(
    get, path = "/v1/stat",
    params(("path" = String, Query, description = "Absolute path")),
    responses((status = 200, body = agent_fs_proto::types::EntryMeta), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "browse"
)]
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
    let mut cache = PermCache::default();
    let entry =
        match classify_target(&mut tx, tenant, &caller, &resolved, Need::Read, &mut cache).await? {
            Target::Entry(link, _) if link.kind == "link" => {
                let target_perm = link_target_perm(&mut tx, tenant, &caller, link)
                    .await?
                    .ok_or_else(|| AppError::not_found(&path))?;
                link.to_entry(&path, target_perm.write)
            }
            Target::Entry(file, perm) => file.to_entry(&path, perm.write),
            // An anchor the caller cannot read shows exactly as `list` shows it: an implicit
            // folder.
            Target::Folder(perm) => match &resolved.node {
                Some(anchor) if perm.read => anchor.to_entry(&path, perm.write),
                _ => EntryMeta::implicit_dir(path, perm.write),
            },
            Target::Hidden => return Err(AppError::not_found(&path)),
        };
    tx.commit().await?;
    Ok(Json(entry))
}

#[utoipa::path(
    get, path = "/v1/list",
    params(("path" = String, Query, description = "Absolute path"), ("cursor" = Option<String>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = agent_fs_proto::types::ListResponse), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "browse"
)]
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
    let mut cache = PermCache::default();
    let folder_writable = folder_visibility(&mut tx, tenant, &caller, &resolved, &mut cache)
        .await?
        .ok_or_else(|| AppError::not_found(&path))?
        .write;
    let readable = cache.readable(&mut tx, tenant, &caller).await?;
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

    let visible = visible_children(
        &mut tx,
        tenant,
        &caller,
        &resolved.physical,
        &children,
        readable.as_deref(),
    )
    .await?;
    let mut writable_by_carrier: HashMap<Uuid, bool> = HashMap::new();
    let mut entries = Vec::with_capacity(visible.len());
    for child in &visible {
        let shown = path.join(&child.name).map_err(AppError::invalid_path)?;
        let (row, effective_carrier) = match &child.node {
            ChildNode::Implicit { unreadable_anchor } => {
                entries.push(EntryMeta::implicit_dir(
                    shown,
                    folder_writable && !unreadable_anchor,
                ));
                continue;
            }
            ChildNode::Node(row) => (row, row.acl_node_id),
            ChildNode::Link {
                row,
                target_carrier,
                ..
            } => (row, *target_carrier),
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
