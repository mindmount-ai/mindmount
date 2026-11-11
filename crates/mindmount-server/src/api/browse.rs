use axum::Json;
use axum::extract::State;
use mindmount_proto::types::{EntryMeta, ListResponse};
use mindmount_proto::wire::{ListQuery, StatQuery};

use super::extract::{ApiQuery, ReadScope, Tenant, parse_query_path};
use crate::app::AppState;
use crate::error::AppResult;
use crate::openapi::error_responses::{BadRequest, NotFound};
use crate::openapi::params::QueryPath;
use crate::store::access::check_requested_path;
use crate::store::listing::list_page;
use crate::store::stat::stat as stat_node;

/// Reports the node at `path`. A link in the final segment is reported itself (lstat), and
/// only when the caller can see its target; links before it are followed.
#[utoipa::path(
    get, path = "/v1/stat",
    params(QueryPath),
    responses((status = 200, body = mindmount_proto::types::EntryMeta), BadRequest, NotFound),
    tag = "browse"
)]
pub async fn stat(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    ApiQuery(query): ApiQuery<StatQuery<String>>,
) -> AppResult<Json<EntryMeta>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    Ok(Json(stat_node(&state, tenant, &caller, &path).await?))
}

#[utoipa::path(
    get, path = "/v1/list",
    params(QueryPath, ("cursor" = Option<String>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::types::ListResponse), BadRequest, NotFound),
    tag = "browse"
)]
pub async fn list(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    ApiQuery(query): ApiQuery<ListQuery<String>>,
) -> AppResult<Json<ListResponse>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let cursor = query.cursor.as_deref();
    Ok(Json(
        list_page(&state, tenant, &caller, &path, cursor, query.limit).await?,
    ))
}
