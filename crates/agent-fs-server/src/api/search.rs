use agent_fs_proto::api::{GlobRequest, GlobResponse, GrepRequest, TreeResponse};
use axum::Json;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;

use super::headers::{ndjson, parse_query_path};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::search::{glob, grep};
use crate::store::tree::tree;

#[derive(Deserialize)]
pub struct TreeQuery {
    pub path: String,
    pub depth: Option<u32>,
    pub per_dir: Option<usize>,
    pub limit: Option<usize>,
}

#[utoipa::path(
    post, path = "/v1/glob",
    request_body = agent_fs_proto::api::GlobRequest,
    responses((status = 200, body = agent_fs_proto::api::GlobResponse), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "search"
)]
pub async fn glob_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<GlobRequest>,
) -> AppResult<Json<GlobResponse>> {
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(glob(&state, tenant, &caller, &body).await?))
}

/// Matching lines (or files) as NDJSON, ending with the summary line.
#[utoipa::path(
    post, path = "/v1/grep",
    request_body = agent_fs_proto::api::GrepRequest,
    responses((status = 200, description = "One JSON line per result, then a summary line", body = agent_fs_proto::api::GrepLine, content_type = "application/x-ndjson"), (status = 400, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "search"
)]
pub async fn grep_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<GrepRequest>,
) -> AppResult<Response> {
    let tenant = state.tenant_id(&caller).await?;
    ndjson(&grep(&state, tenant, &caller, &body).await?)
}

#[utoipa::path(
    get, path = "/v1/tree",
    params(("path" = String, Query, description = "Absolute path"), ("depth" = Option<u32>, Query), ("per_dir" = Option<usize>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = agent_fs_proto::api::TreeResponse), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "search"
)]
pub async fn tree_handler(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<TreeQuery>,
) -> AppResult<Json<TreeResponse>> {
    let limits = &state.config.limits;
    let path = parse_query_path(&query.path)?;
    let depth = query
        .depth
        .unwrap_or(limits.tree_default_depth)
        .min(limits.tree_max_depth)
        .max(1);
    let per_dir = query
        .per_dir
        .unwrap_or(limits.tree_per_dir)
        .min(limits.list_max)
        .max(1);
    let limit = query
        .limit
        .unwrap_or(limits.tree_max_entries)
        .min(limits.tree_max_entries)
        .max(1);
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(
        tree(&state, tenant, &caller, &path, depth, per_dir, limit).await?,
    ))
}
