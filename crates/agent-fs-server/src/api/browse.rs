use agent_fs_proto::types::{EntryMeta, ListResponse};
use agent_fs_proto::wire::{ListQuery, StatQuery};
use axum::Json;
use axum::extract::{Query, State};

use super::extract::{ReadScope, Tenant};
use super::headers::parse_query_path;
use crate::app::AppState;
use crate::error::AppResult;
use crate::store::access::check_requested_path;
use crate::store::listing::list_page;
use crate::store::node::stat as stat_node;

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
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    Query(query): Query<StatQuery>,
) -> AppResult<Json<EntryMeta>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    Ok(Json(stat_node(&state, tenant, &caller, &path).await?))
}

#[utoipa::path(
    get, path = "/v1/list",
    params(("path" = String, Query, description = "Absolute path"), ("cursor" = Option<String>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = agent_fs_proto::types::ListResponse), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "browse"
)]
pub async fn list(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<ListResponse>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let cursor = query.cursor.as_deref();
    Ok(Json(
        list_page(&state, tenant, &caller, &path, cursor, query.limit).await?,
    ))
}
