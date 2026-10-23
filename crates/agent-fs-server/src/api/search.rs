use agent_fs_proto::api::{GlobRequest, GlobResponse};
use axum::Json;
use axum::extract::State;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::search::glob;

pub async fn glob_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<GlobRequest>,
) -> AppResult<Json<GlobResponse>> {
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(glob(&state, tenant, &caller, &body).await?))
}
