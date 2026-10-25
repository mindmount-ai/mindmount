use agent_fs_proto::api::{
    DeleteFolderRequest, DeleteFolderResponse, EditRequest, MoveRequest, MoveResponse,
    SetMetadataRequest,
};
use agent_fs_proto::types::parse_etag;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::extract::{IdempotencyKey, Mutation, Tenant};
use super::idempotency::or_replay;
use super::responses::entry_response;
use crate::app::AppState;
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
    Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }: Mutation,
    IdempotencyKey(key): IdempotencyKey,
    Json(body): Json<MoveRequest>,
) -> AppResult<Response> {
    check_requested_path(&caller, &body.from)?;
    check_requested_path(&caller, &body.to)?;
    let request = ctx.with_idempotency_key(key);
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
    Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }: Mutation,
    Json(body): Json<DeleteFolderRequest>,
) -> AppResult<Json<DeleteFolderResponse>> {
    check_requested_path(&caller, &body.path)?;
    Ok(Json(
        delete_folder(&state, tenant, &caller, &ctx, &body.path).await?,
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
    Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }: Mutation,
    Json(body): Json<EditRequest>,
) -> AppResult<Response> {
    check_requested_path(&caller, &body.path)?;
    let entry = edit_file(&state, tenant, &caller, &ctx, &body).await?;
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
    Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }: Mutation,
    Json(body): Json<SetMetadataRequest>,
) -> AppResult<Response> {
    check_requested_path(&caller, &body.path)?;
    let entry = set_metadata(&state, tenant, &caller, &ctx, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}
