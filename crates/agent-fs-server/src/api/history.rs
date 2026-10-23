use agent_fs_proto::api::{ChangesResponse, RestoreRequest, VersionsResponse};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

use super::headers::{entry_response, parse_query_path, request_context};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::history::{ChangesFilter, list_changes, list_versions, restore};

const DEFAULT_CHANGES_LIMIT: usize = 100;
const MAX_CHANGES_LIMIT: usize = 1_000;

#[derive(Deserialize)]
pub struct ChangesQuery {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub op: Option<String>,
    pub cursor: Option<i64>,
    pub limit: Option<usize>,
}

pub async fn changes_handler(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<ChangesQuery>,
) -> AppResult<Json<ChangesResponse>> {
    let filter = ChangesFilter {
        path: parse_query_path(&query.path)?,
        recursive: query.recursive,
        since: query.since,
        until: query.until,
        actor: query.actor,
        op: query.op,
        cursor: query.cursor,
        limit: query
            .limit
            .unwrap_or(DEFAULT_CHANGES_LIMIT)
            .clamp(1, MAX_CHANGES_LIMIT),
    };
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(list_changes(&state, tenant, &caller, &filter).await?))
}

/// Exactly one of `path` and `node_id`; a deleted file is reached by its `node_id`.
#[derive(Deserialize)]
pub struct VersionsQuery {
    pub path: Option<String>,
    pub node_id: Option<Uuid>,
}

pub async fn versions_handler(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<VersionsQuery>,
) -> AppResult<Json<VersionsResponse>> {
    let path = query.path.as_deref().map(parse_query_path).transpose()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(
        list_versions(&state, tenant, &caller, path.as_ref(), query.node_id).await?,
    ))
}

pub async fn restore_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<RestoreRequest>,
) -> AppResult<Response> {
    let request = request_context(&state, &caller, &headers)?;
    let tenant = state.tenant_id(&caller).await?;
    let entry = restore(&state, tenant, &caller, &request, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}
