use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use mindmount_proto::api::{
    DeleteFolderRequest, DeleteFolderResponse, EditRequest, MoveRequest, MoveResponse,
    SetExecutableRequest, SetMetadataRequest,
};

use super::extract::{ApiJson, IdempotencyKey, Mutation};
use super::idempotency::or_replay;
use super::responses::entry_response;
use crate::app::AppState;
use crate::error::{AppError, AppResult};
use crate::openapi::error_responses::{
    BadRequest, Conflict, NotFound, PayloadTooLarge, PreconditionFailed, UnavailableNotStarted,
};
use crate::openapi::params::IdempotencyHeader;
use crate::store::access::check_requested_path;
use crate::store::edit::{edit_file, set_executable, set_metadata};
use crate::store::folders::delete_folder;
use crate::store::idempotency::KeyedOperation;
use crate::store::moves::{MoveOptions, move_path};
use crate::store::preconditions::Precondition;

fn target_condition(body: &MoveRequest) -> AppResult<Precondition> {
    let Some(tag) = body.target_if_match.as_ref() else {
        return Ok(Precondition::None);
    };
    if !body.overwrite {
        return Err(AppError::invalid_request(
            "target_if_match needs overwrite: true",
        ));
    }
    tag.current_version()
        .map(|(node_id, version)| Precondition::IfMatch { node_id, version })
        .ok_or_else(|| AppError::invalid_request("malformed target_if_match"))
}

#[utoipa::path(
    post, path = "/v1/move",
    params(IdempotencyHeader),
    request_body = mindmount_proto::api::MoveRequest,
    responses((status = 200, body = mindmount_proto::api::MoveResponse), BadRequest, NotFound, Conflict, PreconditionFailed, PayloadTooLarge),
    tag = "tree"
)]
pub async fn move_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(body): ApiJson<MoveRequest>,
) -> AppResult<Response> {
    check_requested_path(&op.caller, &body.from)?;
    check_requested_path(&op.caller, &body.to)?;
    let op = op.with_idempotency_key(key);
    let options = MoveOptions {
        overwrite: body.overwrite,
        executable: body.executable,
        target_precondition: target_condition(&body)?,
    };
    let moved = move_path(&state, &op, &body.from, &body.to, options)
        .await
        .map(|response: MoveResponse| Json(response).into_response());
    let keyed = KeyedOperation::Move {
        from: &body.from,
        to: &body.to,
    };
    or_replay(&state, &op, keyed, moved).await
}

#[utoipa::path(
    post, path = "/v1/delete-folder",
    request_body = mindmount_proto::api::DeleteFolderRequest,
    responses((status = 200, body = mindmount_proto::api::DeleteFolderResponse), BadRequest, NotFound, Conflict, PayloadTooLarge),
    tag = "tree"
)]
pub async fn delete_folder_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    ApiJson(body): ApiJson<DeleteFolderRequest>,
) -> AppResult<Json<DeleteFolderResponse>> {
    check_requested_path(&op.caller, &body.path)?;
    Ok(Json(delete_folder(&state, &op, &body.path).await?))
}

#[utoipa::path(
    post, path = "/v1/edit",
    request_body = mindmount_proto::api::EditRequest,
    responses((status = 200, body = mindmount_proto::types::EntryMeta), BadRequest, NotFound, Conflict, PayloadTooLarge, UnavailableNotStarted),
    tag = "tree"
)]
pub async fn edit_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    ApiJson(body): ApiJson<EditRequest>,
) -> AppResult<Response> {
    check_requested_path(&op.caller, &body.path)?;
    let entry = edit_file(&state, &op, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}

#[utoipa::path(
    patch, path = "/v1/metadata",
    request_body = mindmount_proto::api::SetMetadataRequest,
    responses((status = 200, body = mindmount_proto::types::EntryMeta), BadRequest, NotFound, Conflict),
    tag = "tree"
)]
pub async fn metadata_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    ApiJson(body): ApiJson<SetMetadataRequest>,
) -> AppResult<Response> {
    check_requested_path(&op.caller, &body.path)?;
    let entry = set_metadata(&state, &op, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}

/// Sets whether a file is executable. Its version and ETag stay.
#[utoipa::path(
    patch, path = "/v1/executable",
    request_body = mindmount_proto::api::SetExecutableRequest,
    responses((status = 200, body = mindmount_proto::types::EntryMeta), BadRequest, NotFound, Conflict),
    tag = "tree"
)]
pub async fn executable_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    ApiJson(body): ApiJson<SetExecutableRequest>,
) -> AppResult<Response> {
    check_requested_path(&op.caller, &body.path)?;
    let entry = set_executable(&state, &op, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}
