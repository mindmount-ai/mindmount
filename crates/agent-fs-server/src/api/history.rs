use agent_fs_proto::api::ChangesResponse;
use axum::Json;
use axum::extract::{Query, State};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::headers::parse_query_path;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::history::{ChangesFilter, list_changes};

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
