//! Reading `Idempotency-Key` and replaying a recorded result to a retry.

use agent_fs_proto::api::MoveResponse;
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use axum::Json;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use super::headers::{entry_response, text_header};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::audit::RequestContext;
use crate::store::idempotency::{Remembered, Revealed, recall};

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

/// `outcome`, or the result recorded under the request's key when the operation failed the
/// way a retry of a completed operation fails. Keys are looked up only on that path, and only
/// once the caller's access to every path in `revealed` is settled.
pub async fn or_replay(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    revealed: &Revealed<'_>,
    outcome: AppResult<Response>,
) -> AppResult<Response> {
    let error = match outcome {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    if request.idempotency_key.is_none() || !REPLAYABLE.contains(&error.code) {
        return Err(error);
    }
    let replay = recall(state, tenant, caller, request, revealed)
        .await?
        .and_then(|remembered| replayed(remembered, revealed));
    replay.ok_or(error)
}

/// The recorded answer as the operation first gave it: an entry with its `ETag` header, a
/// move's result, or the bare status. `None` when the answer names a path outside
/// `revealed` (a key reused for another path), whose access was not checked.
fn replayed(remembered: Remembered, revealed: &Revealed<'_>) -> Option<Response> {
    let status = remembered.status;
    let Some(body) = remembered.body else {
        return Some(status.into_response());
    };
    let named = |path: &FsPath| revealed.paths.contains(&path);
    if let Ok(entry) = serde_json::from_value::<EntryMeta>(body.clone()) {
        return named(&entry.path).then(|| entry_response(status, entry));
    }
    let moved = serde_json::from_value::<MoveResponse>(body).ok()?;
    (named(&moved.from) && named(&moved.to)).then(|| (status, Json(moved)).into_response())
}
