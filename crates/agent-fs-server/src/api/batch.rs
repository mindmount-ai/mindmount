use agent_fs_proto::api::{
    LookupRequest, LookupResponse, ReadBatchRequest, WriteBatchRequest, WriteBatchResponse,
};
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;

use super::headers::{ndjson, request_context};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::store::access::check_requested_path;
use crate::store::batch::{lookup, read_batch, write_batch};

#[utoipa::path(
    post, path = "/v1/write-batch",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::WriteBatchRequest,
    responses((status = 200, body = agent_fs_proto::api::WriteBatchResponse), (status = 409, body = agent_fs_proto::error::ApiError), (status = 413, body = agent_fs_proto::error::ApiError)),
    tag = "batch"
)]
pub async fn write_batch_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<WriteBatchRequest>,
) -> AppResult<Json<WriteBatchResponse>> {
    caller.require_write()?;
    for (index, item) in body.items.iter().enumerate() {
        check_requested_path(&caller, &item.path).map_err(|error| error.with_item_index(index))?;
    }
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    let items = write_batch(&state, tenant, &caller, &request, &body.items).await?;
    Ok(Json(WriteBatchResponse { items }))
}

/// One JSON line per item, then the summary, within the response budget.
#[utoipa::path(
    post, path = "/v1/read-batch",
    request_body = agent_fs_proto::api::ReadBatchRequest,
    responses((status = 200, description = "One JSON line per file, then a summary line", body = agent_fs_proto::api::ReadBatchLine, content_type = "application/x-ndjson"), (status = 400, body = agent_fs_proto::error::ApiError)),
    tag = "batch"
)]
pub async fn read_batch_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<ReadBatchRequest>,
) -> AppResult<Response> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    ndjson(&read_batch(&state, tenant, &caller, &body).await?)
}

#[utoipa::path(
    post, path = "/v1/lookup",
    request_body = agent_fs_proto::api::LookupRequest,
    responses((status = 200, body = agent_fs_proto::api::LookupResponse), (status = 400, body = agent_fs_proto::error::ApiError)),
    tag = "batch"
)]
pub async fn lookup_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<LookupRequest>,
) -> AppResult<Json<LookupResponse>> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    let entries = lookup(&state, tenant, &caller, &body).await?;
    Ok(Json(LookupResponse { entries }))
}
