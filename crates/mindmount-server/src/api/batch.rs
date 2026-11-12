use std::collections::HashMap;

use axum::Json;
use axum::extract::multipart::{Field, MultipartError, MultipartRejection};
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use mindmount_proto::api::{
    BatchItem, BatchItemResult, BatchItems, BatchResponse, LookupRequest, LookupResponse,
    ReadBatchRequest, WriteBatchRequest, WriteBatchResponse,
};
use mindmount_proto::limits::BATCH_MAX_BYTES;

use super::extract::{ApiJson, Mutation, ReadScope, Tenant};
use super::responses::ndjson;
use crate::app::{AppState, answers_for_caller};
use crate::error::{AppError, AppResult, Obstruction};
use crate::openapi::error_responses::{
    BadRequest, Conflict, PayloadTooLarge, Unavailable, UnavailableNotStarted,
};
use crate::openapi::params::ContextHeader;
use crate::store::access::check_requested_path;
use crate::store::batch::{
    ItemDone, check_batch_shape, check_item_count, lookup, read_batch, run_batch, write_batch,
};
use crate::store::operation::Operation;

/// The name of the part that holds the batch's item list, sent first.
const ITEMS_PART: &str = "items";

/// Puts and deletes, each answered as its single-file route would answer it, in one
/// transaction. Shape problems refuse the whole batch before any database work; anything
/// else is the item's own result.
#[utoipa::path(
    post, path = "/v1/batch",
    params(ContextHeader),
    request_body(content = BatchRequestForm, content_type = "multipart/form-data", description = "Part `items` first (JSON, `BatchItems`), then one `application/octet-stream` part per put body, named as its item's `body`"),
    responses((status = 200, body = mindmount_proto::api::BatchResponse), BadRequest, PayloadTooLarge, UnavailableNotStarted),
    tag = "batch"
)]
pub async fn batch_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    multipart: Result<Multipart, MultipartRejection>,
) -> AppResult<Json<BatchResponse>> {
    let multipart =
        multipart.map_err(|rejection| request_error(rejection.status(), rejection.body_text()))?;
    let (items, bodies) = read_batch_request(multipart).await?;
    check_batch_shape(&items, &bodies)?;
    let run = run_batch(&state, &op, &items, &bodies).await?;
    let results = conceal_per_item(&state, &op, run.results).await;
    Ok(Json(BatchResponse {
        inline_max_bytes: run.inline_max_bytes,
        items: results.into_iter().map(item_result).collect(),
    }))
}

/// The multipart body of a batch, as the OpenAPI document shows it.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)]
pub struct BatchRequestForm {
    #[schema(content_media_type = "application/json")]
    items: BatchItems,
    /// One part per put body, named as its item's `body`.
    #[schema(value_type = Option<Vec<u8>>, format = Binary, content_media_type = "application/octet-stream")]
    body: Option<Vec<u8>>,
}

/// The item list and the body parts by name. The `items` part comes first, and a list over
/// the item cap is refused before any body part is read; the put bodies are summed while
/// they are read, and reading stops at `BATCH_MAX_BYTES`. A part's content type and file
/// name are not checked: a part is known by its name alone.
async fn read_batch_request(
    mut multipart: Multipart,
) -> AppResult<(Vec<BatchItem>, HashMap<String, Bytes>)> {
    let items = match multipart.next_field().await.map_err(multipart_error)? {
        Some(field) if field.name() == Some(ITEMS_PART) => {
            let raw = field.bytes().await.map_err(multipart_error)?;
            serde_json::from_slice::<BatchItems>(&raw)
                .map_err(|error| AppError::invalid_request(format!("bad items part: {error}")))?
                .items
        }
        _ => {
            return Err(AppError::invalid_request(
                "the first part must be named items",
            ));
        }
    };
    check_item_count(items.len())?;
    let mut bodies = HashMap::new();
    let mut total = 0usize;
    while let Some(mut field) = multipart.next_field().await.map_err(multipart_error)? {
        let name = field
            .name()
            .ok_or_else(|| AppError::invalid_request("a part has no name"))?
            .to_owned();
        if name == ITEMS_PART || bodies.contains_key(&name) {
            return Err(AppError::invalid_request(format!(
                "the part name {name:?} is used twice"
            )));
        }
        let body = read_body_part(&mut field, &mut total).await?;
        bodies.insert(name, body);
    }
    Ok((items, bodies))
}

/// One body part, adding its size to `total`; `too_large` once `total` passes the cap.
async fn read_body_part(field: &mut Field<'_>, total: &mut usize) -> AppResult<Bytes> {
    let mut body = BytesMut::new();
    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
        *total = total.saturating_add(chunk.len());
        if *total > BATCH_MAX_BYTES {
            return Err(AppError::too_large(format!(
                "the put bodies of a batch add up to more than {BATCH_MAX_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

fn multipart_error(error: MultipartError) -> AppError {
    request_error(error.status(), error.body_text())
}

/// A malformed or oversized request body as the API's JSON error.
fn request_error(status: StatusCode, message: String) -> AppError {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return AppError::too_large(message);
    }
    AppError::invalid_request(message)
}

/// Item errors travel inside a 200, out of the concealment middleware's reach, so each one a
/// hidden node caused is decided here by the middleware's rule (`answers_for_caller`): the
/// error itself when the caller can see what is in the way, the answer their route gives
/// otherwise. The obstructed items share one read transaction; when it fails, they all
/// answer `not_found`, as the middleware does. No obstruction is left for the middleware.
async fn conceal_per_item(
    state: &AppState,
    op: &Operation,
    results: Vec<AppResult<ItemDone>>,
) -> Vec<AppResult<ItemDone>> {
    let obstructions: Vec<&Obstruction> = results
        .iter()
        .filter_map(|result| result.as_ref().err()?.obstruction.as_deref())
        .collect();
    if obstructions.is_empty() {
        return results;
    }
    let answers: Vec<Option<AppError>> =
        match answers_for_caller(state, op.tenant, &op.caller, &obstructions).await {
            Ok(answers) => answers,
            Err(error) => {
                tracing::warn!(
                    error = %error.report(),
                    "could not decide the batch items' obstruction answers; concealing"
                );
                obstructions
                    .iter()
                    .map(|obstruction| Some(obstruction.concealed()))
                    .collect()
            }
        };
    let mut answers = answers.into_iter();
    results
        .into_iter()
        .map(|result| match result {
            Err(mut error) => {
                let Some(obstruction) = error.obstruction.take() else {
                    return Err(error);
                };
                Err(match answers.next() {
                    Some(None) => error,
                    Some(Some(answer)) => answer,
                    None => obstruction.concealed(),
                })
            }
            done => done,
        })
        .collect()
}

/// One item's answer, its concealment settled (`conceal_per_item`).
fn item_result(result: AppResult<ItemDone>) -> BatchItemResult {
    let (status, entry, error) = match result {
        Ok(ItemDone::Created(entry)) => (StatusCode::CREATED, Some(entry), None),
        Ok(ItemDone::Replaced(entry)) => (StatusCode::OK, Some(entry), None),
        Ok(ItemDone::Deleted) => (StatusCode::NO_CONTENT, None, None),
        Err(error) => (error.status(), None, Some(error.into_item_error())),
    };
    BatchItemResult {
        status: status.as_u16(),
        entry,
        error,
    }
}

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
