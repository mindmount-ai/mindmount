use axum::Json;
use axum::extract::State;
use axum::response::Response;
use mindmount_proto::api::{
    LookupRequest, LookupResponse, ReadBatchRequest, WriteBatchRequest, WriteBatchResponse,
};

use super::extract::{ApiJson, Mutation, ReadScope, Tenant};
use super::responses::ndjson;
use crate::app::AppState;
use crate::error::AppResult;
use crate::openapi::error_responses::{
    BadRequest, Conflict, PayloadTooLarge, Unavailable, UnavailableNotStarted,
};
use crate::openapi::params::ContextHeader;
use crate::store::access::check_requested_path;
use crate::store::batch::{lookup, read_batch, write_batch};

#[utoipa::path(
    post, path = "/v1/write-batch",
    params(ContextHeader),
    request_body = mindmount_proto::api::WriteBatchRequest,
    responses((status = 200, body = mindmount_proto::api::WriteBatchResponse), BadRequest, Conflict, PayloadTooLarge, UnavailableNotStarted),
    tag = "batch"
)]
pub async fn write_batch_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    ApiJson(body): ApiJson<WriteBatchRequest>,
) -> AppResult<Json<WriteBatchResponse>> {
    for (index, item) in body.items.iter().enumerate() {
        check_requested_path(&op.caller, &item.path)
            .map_err(|error| error.with_item_index(index))?;
    }
    let items = write_batch(&state, &op, &body.items).await?;
    Ok(Json(WriteBatchResponse { items }))
}

/// One JSON line per item, then the summary, within the response budget.
#[utoipa::path(
    post, path = "/v1/read-batch",
    request_body = mindmount_proto::api::ReadBatchRequest,
    responses((status = 200, description = "One JSON line per file, then a summary line", body = mindmount_proto::api::ReadBatchLine, content_type = "application/x-ndjson"), BadRequest, Unavailable),
    tag = "batch"
)]
pub async fn read_batch_handler(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    ApiJson(body): ApiJson<ReadBatchRequest>,
) -> AppResult<Response> {
    ndjson(&read_batch(&state, tenant, &caller, &body).await?)
}

#[utoipa::path(
    post, path = "/v1/lookup",
    request_body = mindmount_proto::api::LookupRequest,
    responses((status = 200, body = mindmount_proto::api::LookupResponse), BadRequest),
    tag = "batch"
)]
pub async fn lookup_handler(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    ApiJson(body): ApiJson<LookupRequest>,
) -> AppResult<Json<LookupResponse>> {
    let entries = lookup(&state, tenant, &caller, &body).await?;
    Ok(Json(LookupResponse { entries }))
}
