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

pub async fn glob_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<GlobRequest>,
) -> AppResult<Json<GlobResponse>> {
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(glob(&state, tenant, &caller, &body).await?))
}

/// Matching lines (or files) as NDJSON, ending with the summary line.
pub async fn grep_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<GrepRequest>,
) -> AppResult<Response> {
    let tenant = state.tenant_id(&caller).await?;
    ndjson(&grep(&state, tenant, &caller, &body).await?)
}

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
