//! `PATCH /v1/files/{path}`: a delta write. The body is a librsync delta against the version
//! `If-Match` names; the result is stored and committed as a `PUT` of it would be (large-file
//! writes spec, "The server's delta write").

use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use futures::{StreamExt, TryStreamExt};
use mindmount_proto::ids::{NodeId, Version};
use mindmount_proto::path::FsPath;

use super::extract::{FsPathParam, IdempotencyKey, Mutation};
use super::files::{resolve_in_read_tx, written_response};
use super::headers::{content_digest, content_hash, precondition};
use super::idempotency::or_replay;
use crate::app::AppState;
use crate::delta::{BaseContent, apply_delta};
use crate::error::{AppError, AppResult};
use crate::ingest::{ExpectedContent, IngestLimits, interrupted};
use crate::openapi::error_responses::{
    BadRequest, Conflict, NotFound, PayloadTooLarge, PreconditionFailed, Unavailable,
    UnprocessableContent,
};
use crate::openapi::params::{ContextHeader, FilePath, IdempotencyHeader};
use crate::store::access::Need;
use crate::store::files::read_base;
use crate::store::idempotency::KeyedOperation;
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::settings;
use crate::store::write::{WriteContent, WriteKind, WriteRequest, commit_write};
use crate::tenancy::EffectiveSettings;

/// Loads the file under the caller's write checks, compares it with their `If-Match`, and
/// reads its stored content in one read of its row, all in one read transaction that ends
/// before any byte of the body is read.
pub(crate) async fn load_base(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    if_match: (NodeId, Version),
) -> AppResult<(BaseContent, EffectiveSettings)> {
    let (mut tx, resolved, mut access) =
        resolve_in_read_tx(state, op.tenant, &op.caller, path).await?;
    let (node, _) = access
        .check_existing_file(&mut tx, &resolved, Need::Write)
        .await?;
    if (node.id, node.version) != if_match {
        return Err(AppError::changed_since_read());
    }
    let node = node.clone();
    let stored = read_base(&mut tx, op.tenant, node.id).await?;
    let settings =
        settings::effective(&mut tx, op.tenant, &state.config.limits.tenant_defaults).await?;
    tx.rollback().await?;
    Ok((BaseContent { node, stored }, settings))
}

/// Applies the delta to the base and commits the result under the base's `If-Match`: a write
/// that lands meanwhile makes the commit `412`, and the new upload is queued.
async fn write_delta(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    if_match: (NodeId, Version),
    body: Body,
    expected: ExpectedContent,
) -> AppResult<Response> {
    let (base, settings) = load_base(state, op, path, if_match).await?;
    let limits = IngestLimits::new(&state.config, settings.inline_max_bytes);
    let delta = body.into_data_stream().map_err(interrupted).boxed();
    let mut ingested = apply_delta(state, op.tenant, &base, delta, &limits, expected).await?;
    let (node_id, version) = if_match;
    let write = WriteRequest {
        path,
        content: WriteContent::Ingested(&ingested),
        media_type: None,
        metadata: None,
        external_key: None,
        precondition: Precondition::IfMatch { node_id, version },
        kind: WriteKind::Patch,
        reinsert_node: None,
    };
    let outcome = commit_write(state, op, &write).await?;
    ingested.adopted();
    Ok(written_response(path, outcome))
}

#[utoipa::path(
    patch, path = "/v1/files/{path}",
    params(FilePath, ("if-match" = String, Header, description = "Required: the version the delta applies to"), ("x-mindmount-content-hash" = Option<String>, Header, description = "The content hash the result must have (lowercase hex); `422 content_mismatch` otherwise"), ("content-digest" = Option<String>, Header, description = "RFC 9530 `sha-256` of the request body (the delta)"), IdempotencyHeader, ContextHeader),
    request_body(content = Vec<u8>, description = "A librsync delta against the `If-Match` version", content_type = "application/octet-stream"),
    responses((status = 200, description = "Written", body = mindmount_proto::types::EntryMeta), BadRequest, NotFound, Conflict, PreconditionFailed, PayloadTooLarge, UnprocessableContent, Unavailable),
    tag = "files"
)]
pub async fn patch_file(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    let Precondition::IfMatch { node_id, version } = precondition(&headers)? else {
        return Err(AppError::invalid_request("PATCH needs If-Match"));
    };
    let expected = ExpectedContent {
        digest: content_digest(&headers)?,
        hash: content_hash(&headers)?,
    };
    let op = op.with_idempotency_key(key);
    let written = write_delta(&state, &op, &path, (node_id, version), body, expected).await;
    or_replay(&state, &op, KeyedOperation::Patch(&path), written).await
}
