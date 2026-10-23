use agent_fs_proto::api::{
    LookupRequest, LookupResponse, ReadBatchRequest, WriteBatchRequest, WriteBatchResponse,
};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};

use super::headers::request_context;
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::check_requested_path;
use crate::store::batch::{lookup, read_batch, write_batch};

const NDJSON: &str = "application/x-ndjson";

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

/// One JSON line per item, then the summary. The lines are assembled in memory up to the
/// response budget and sent as one body; the wire format allows streaming them later.
pub async fn read_batch_handler(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<ReadBatchRequest>,
) -> AppResult<Response> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    let lines = read_batch(&state, tenant, &caller, &body).await?;
    let mut ndjson = Vec::new();
    for line in &lines {
        serde_json::to_writer(&mut ndjson, line)
            .map_err(|error| AppError::internal(error.to_string()))?;
        ndjson.push(b'\n');
    }
    let mut response = ndjson.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}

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
