//! Reading `Idempotency-Key` and replaying a recorded result to a retry.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use mindmount_proto::api::MoveResponse;
use mindmount_proto::error::ErrorCode;
use mindmount_proto::wire::IDEMPOTENCY_KEY_HEADER;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::responses::written_answer_response;
use crate::app::AppState;
use crate::error::{AppError, AppResult};
use crate::header_text::text_header;
use crate::store::idempotency::{KeyedOperation, KeyedOutcome, Remembered, recall};
use crate::store::operation::Operation;

/// What a retry gets when its first attempt already did the work: the precondition no
/// longer holds, the source is gone, or the created file exists.
const REPLAYABLE: [ErrorCode; 3] = [
    ErrorCode::VersionConflict,
    ErrorCode::NotFound,
    ErrorCode::AlreadyExists,
];

/// The status a successful operation answers with, first time and on replay.
pub fn success_status(outcome: KeyedOutcome) -> StatusCode {
    match outcome {
        KeyedOutcome::Created => StatusCode::CREATED,
        KeyedOutcome::Updated => StatusCode::OK,
        KeyedOutcome::Deleted => StatusCode::NO_CONTENT,
    }
}

pub fn idempotency_key(headers: &HeaderMap) -> AppResult<Option<Uuid>> {
    text_header(headers, IDEMPOTENCY_KEY_HEADER)?
        .map(|raw| {
            Uuid::parse_str(raw.trim())
                .map_err(|_| AppError::invalid_request("Idempotency-Key must be a UUID"))
        })
        .transpose()
}

/// `outcome`, or the result recorded under the request's key for this same `keyed` operation
/// when the operation failed the way a retry of a completed operation fails. Keys are looked
/// up only on that path, and only once the caller's access to every path it names is
/// settled.
pub async fn or_replay(
    state: &AppState,
    op: &Operation,
    keyed: KeyedOperation<'_>,
    outcome: AppResult<Response>,
) -> AppResult<Response> {
    let error = match outcome {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    if op.ctx.idempotency_key.is_none() || !REPLAYABLE.contains(&error.code) {
        return Err(error);
    }
    match recall(state, op, keyed).await? {
        Some(remembered) => replayed(remembered, keyed),
        None => Err(error),
    }
}

/// The recorded answer as the operation first gave it: a write's entry (with its manifest
/// when it was asked for) and its `ETag` header, a move's result, or a delete's bare status.
fn replayed(remembered: Remembered, keyed: KeyedOperation<'_>) -> AppResult<Response> {
    let Remembered { outcome, body } = remembered;
    let status = success_status(outcome);
    Ok(match keyed {
        KeyedOperation::Put(_) | KeyedOperation::Patch(_) | KeyedOperation::Copy { .. } => {
            written_answer_response(status, &stored_body(body)?)
        }
        KeyedOperation::Move { .. } => {
            (status, Json(stored_body::<MoveResponse>(body)?)).into_response()
        }
        KeyedOperation::Delete(_) => status.into_response(),
    })
}

fn stored_body<T: DeserializeOwned>(body: Option<serde_json::Value>) -> AppResult<T> {
    let body = body.ok_or_else(|| AppError::internal("recorded result has no body"))?;
    serde_json::from_value(body)
        .map_err(|error| AppError::internal_from("decoding a recorded result", error))
}
