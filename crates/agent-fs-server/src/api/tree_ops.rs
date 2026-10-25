use agent_fs_proto::api::{
    DeleteFolderRequest, DeleteFolderResponse, EditRequest, MoveRequest, MoveResponse,
    SetMetadataRequest,
};
use agent_fs_proto::types::parse_etag;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::headers::{entry_response, request_context};
use super::idempotency::{idempotency_key, or_replay};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::check_requested_path;
use crate::store::edit::{edit_file, set_metadata};
use crate::store::folders::delete_folder;
use crate::store::idempotency::KeyedOperation;
use crate::store::moves::{MoveOptions, move_path};
use crate::store::preconditions::Precondition;

fn target_condition(body: &MoveRequest) -> AppResult<Precondition> {
    let Some(tag) = body.target_if_match.as_deref() else {
        return Ok(Precondition::None);
    };
    if !body.overwrite {
        return Err(AppError::invalid_request(
            "target_if_match needs overwrite: true",
        ));
    }
    parse_etag(tag)
        .map(|(node_id, version)| Precondition::IfMatch { node_id, version })
        .ok_or_else(|| AppError::invalid_request("malformed target_if_match"))
}

#[utoipa::path(
    post, path = "/v1/move",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change"), ("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result")),
    request_body = agent_fs_proto::api::MoveRequest,
    responses((status = 200, body = agent_fs_proto::api::MoveResponse), (status = 404, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError), (status = 412, body = agent_fs_proto::error::ApiError)),
    tag = "tree"
)]
pub async fn move_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<MoveRequest>,
) -> AppResult<Response> {
    caller.require_write()?;
    check_requested_path(&caller, &body.from)?;
    check_requested_path(&caller, &body.to)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?
        .with_idempotency_key(idempotency_key(&headers)?);
    let options = MoveOptions {
        overwrite: body.overwrite,
        target_precondition: target_condition(&body)?,
    };
    let moved = move_path(
        &state, tenant, &caller, &request, &body.from, &body.to, options,
    )
    .await
    .map(|response: MoveResponse| Json(response).into_response());
    let operation = KeyedOperation::Move {
        from: &body.from,
        to: &body.to,
    };
    or_replay(&state, tenant, &caller, &request, operation, moved).await
}

#[utoipa::path(
    post, path = "/v1/delete-folder",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::DeleteFolderRequest,
    responses((status = 200, body = agent_fs_proto::api::DeleteFolderResponse), (status = 404, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError)),
    tag = "tree"
)]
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

#[utoipa::path(
    post, path = "/v1/edit",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::EditRequest,
    responses((status = 200, body = agent_fs_proto::types::EntryMeta), (status = 404, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError), (status = 413, body = agent_fs_proto::error::ApiError)),
    tag = "tree"
)]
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
    Ok(entry_response(StatusCode::OK, entry))
}

#[utoipa::path(
    patch, path = "/v1/metadata",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::SetMetadataRequest,
    responses((status = 200, body = agent_fs_proto::types::EntryMeta), (status = 404, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError)),
    tag = "tree"
)]
pub async fn metadata_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<SetMetadataRequest>,
) -> AppResult<Response> {
    caller.require_write()?;
    check_requested_path(&caller, &body.path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    let entry = set_metadata(&state, tenant, &caller, &request, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}
