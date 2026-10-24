//! Reading `Idempotency-Key` and replaying a recorded result to a retry.

use agent_fs_proto::api::MoveResponse;
use agent_fs_proto::error::ErrorCode;
use axum::Json;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::headers::{entry_response, text_header};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::audit::RequestContext;
use crate::store::idempotency::{KeyedOperation, Remembered, recall};

pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

/// What a retry gets when its first attempt already did the work: the precondition no
/// longer holds, the source is gone, or the created file exists.
const REPLAYABLE: [ErrorCode; 3] = [
    ErrorCode::VersionConflict,
    ErrorCode::NotFound,
    ErrorCode::AlreadyExists,
];

pub fn idempotency_key(headers: &HeaderMap) -> AppResult<Option<Uuid>> {
    text_header(headers, IDEMPOTENCY_KEY_HEADER)?
        .map(|raw| {
            Uuid::parse_str(raw.trim())
                .map_err(|_| AppError::invalid_request("Idempotency-Key must be a UUID"))
        })
        .transpose()
}

/// `outcome`, or the result recorded under the request's key for this same `operation` when
/// the operation failed the way a retry of a completed operation fails. Keys are looked up
/// only on that path, and only once the caller's access to every path it names is settled.
pub async fn or_replay(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    operation: KeyedOperation<'_>,
    outcome: AppResult<Response>,
) -> AppResult<Response> {
    let error = match outcome {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    if request.idempotency_key.is_none() || !REPLAYABLE.contains(&error.code) {
        return Err(error);
    }
    match recall(state, tenant, caller, request, operation).await? {
        Some(remembered) => replayed(remembered, operation),
        None => Err(error),
    }
}

/// The recorded answer as the operation first gave it: a `PUT`'s entry with its `ETag`
/// header, a move's result, or a delete's bare status.
fn replayed(remembered: Remembered, operation: KeyedOperation<'_>) -> AppResult<Response> {
    let Remembered { status, body } = remembered;
    Ok(match operation {
        KeyedOperation::Put(_) | KeyedOperation::Append(_) => {
            entry_response(status, stored_body(body)?)
        }
        KeyedOperation::Move { .. } => {
            (status, Json(stored_body::<MoveResponse>(body)?)).into_response()
        }
        KeyedOperation::Delete(_) => status.into_response(),
    })
}

fn stored_body<T: DeserializeOwned>(body: Option<serde_json::Value>) -> AppResult<T> {
    let body = body.ok_or_else(|| AppError::internal("recorded result has no body"))?;
    serde_json::from_value(body).map_err(|error| AppError::internal(error.to_string()))
}
