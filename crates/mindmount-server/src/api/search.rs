use axum::Json;
use axum::extract::State;
use axum::response::Response;
use mindmount_proto::api::{GlobRequest, GlobResponse, GrepRequest, TreeResponse};
use mindmount_proto::wire::TreeQuery;

use super::extract::{ApiJson, ApiQuery, ReadScope, Tenant, parse_query_path};
use super::responses::ndjson;
use crate::app::AppState;
use crate::config::bounded;
use crate::error::AppResult;
use crate::openapi::error_responses::{BadRequest, NotFound};
use crate::openapi::params::QueryPath;
use crate::store::search::{glob, grep};
use crate::store::tree::tree;

#[utoipa::path(
    post, path = "/v1/glob",
    request_body = mindmount_proto::api::GlobRequest,
    responses((status = 200, body = mindmount_proto::api::GlobResponse), BadRequest, NotFound),
    tag = "search"
)]
pub async fn glob_handler(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
    ApiJson(body): ApiJson<GlobRequest>,
) -> AppResult<Json<GlobResponse>> {
    Ok(Json(glob(&state, tenant, &caller, &body).await?))
}

/// Matching lines (or files) as NDJSON, ending with the summary line.
#[utoipa::path(
    post, path = "/v1/grep",
    request_body = mindmount_proto::api::GrepRequest,
    responses((status = 200, description = "One JSON line per result, then a summary line", body = mindmount_proto::api::GrepLine, content_type = "application/x-ndjson"), BadRequest, NotFound),
    tag = "search"
)]
pub async fn grep_handler(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
    ApiJson(body): ApiJson<GrepRequest>,
) -> AppResult<Response> {
    ndjson(&grep(&state, tenant, &caller, &body).await?)
}

#[utoipa::path(
    get, path = "/v1/tree",
    params(QueryPath, ("depth" = Option<u32>, Query), ("per_dir" = Option<usize>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::api::TreeResponse), BadRequest, NotFound),
    tag = "search"
)]
pub async fn tree_handler(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
    ApiQuery(query): ApiQuery<TreeQuery<String>>,
) -> AppResult<Json<TreeResponse>> {
    let listing = &state.config.limits.listing;
    let path = parse_query_path(&query.path)?;
    let depth = bounded(
        query.depth,
        listing.tree_default_depth,
        listing.tree_max_depth,
    );
    let per_dir = bounded(query.per_dir, listing.tree_per_dir, listing.list_max);
    let limit = bounded(
        query.limit,
        listing.tree_max_entries,
        listing.tree_max_entries,
    );
    Ok(Json(
        tree(&state, tenant, &caller, &path, depth, per_dir, limit).await?,
    ))
}
