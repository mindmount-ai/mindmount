use agent_fs_proto::api::{
    DeleteFolderRequest, DeleteFolderResponse, EditRequest, MoveRequest, MoveResponse,
};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};

use super::headers::request_context;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::access::check_requested_path;
use crate::store::edit::edit_file;
use crate::store::folders::delete_folder;
use crate::store::moves::move_path;

pub async fn move_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<MoveRequest>,
) -> AppResult<Json<MoveResponse>> {
    caller.require_write()?;
    check_requested_path(&caller, &body.from)?;
    check_requested_path(&caller, &body.to)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(
        move_path(
            &state,
            tenant,
            &caller,
            &request,
            &body.from,
            &body.to,
            body.overwrite,
        )
        .await?,
    ))
}

pub async fn delete_folder_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<DeleteFolderRequest>,
) -> AppResult<Json<DeleteFolderResponse>> {
    caller.require_write()?;
    check_requested_path(&caller, &body.path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(
        delete_folder(&state, tenant, &caller, &request, &body.path).await?,
    ))
}

pub async fn edit_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<EditRequest>,
) -> AppResult<Response> {
    caller.require_write()?;
    check_requested_path(&caller, &body.path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    let entry = edit_file(&state, tenant, &caller, &request, &body).await?;
    let etag = entry
        .etag
        .as_deref()
        .and_then(|etag| HeaderValue::from_str(etag).ok());
    let mut response = Json(entry).into_response();
    if let Some(etag) = etag {
        response.headers_mut().insert(header::ETAG, etag);
    }
    Ok(response)
}
