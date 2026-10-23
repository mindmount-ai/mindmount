use agent_fs_proto::api::{GlobRequest, GlobResponse, GrepRequest};
use axum::Json;
use axum::extract::State;
use axum::response::Response;

use super::headers::ndjson;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::search::{glob, grep};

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
