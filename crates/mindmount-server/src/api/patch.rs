//! `PATCH /v1/files/{path}`: a delta write. The body is a librsync delta against the version
//! `If-Match` names; the result is stored and committed as a `PUT` of it would be (large-file
//! writes spec, "The server's delta write").

use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt, TryStreamExt};
use mindmount_proto::ids::{ETag, NodeId, Version};
use mindmount_proto::path::FsPath;

use super::extract::{ApiQuery, FsPathParam, IdempotencyKey, Mutation};
use super::files::{WriteFields, WriteQuery, commit_ingested, manifest_flag, resolve_in_read_tx};
use super::headers::{content_hash, precondition};
use super::idempotency::or_replay;
use crate::app::AppState;
use crate::delta::{BaseContent, apply_delta};
use crate::error::{AppError, AppResult};
use crate::ingest::{ExpectedContent, IngestLimits, interrupted};
use crate::openapi::error_responses::{
    BadRequest, Conflict, NotFound, PayloadTooLarge, PreconditionFailed, Unavailable,
    UnprocessableContent,
};
use crate::openapi::params::{FilePath, IdempotencyHeader};
use crate::store::access::Need;
use crate::store::files::read_base;
use crate::store::idempotency::KeyedOperation;
use crate::store::node::moved_in_tags;
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::settings;
use crate::tenancy::EffectiveSettings;

/// A delta write refused or replayed before its body is read (a `412`, a committed key's
/// recorded answer, a bad header) is answered while the client is still sending. hyper then
/// closes the connection with the body unread, and a close with unread bytes resets it, which
/// can wipe out the answer on its way (a proxy that forwards the whole body before reading
/// the answer, a large body in flight); a mount retrying a lost answer would never hear it. So
/// the rest of the body is read and dropped before the answer, at most this much...
const EARLY_ANSWER_DRAIN_MAX_BYTES: usize = 8 * 1024 * 1024;
/// ...and for at most this long: bounded, so a client cannot hold the server. Past either the
/// answer goes anyway.
const EARLY_ANSWER_DRAIN_MAX_TIME: Duration = Duration::from_secs(5);

/// The request body, shared by the delta reader and the drain after the answer is decided.
#[derive(Clone)]
struct SharedBody(Arc<Mutex<BodyDataStream>>);

impl SharedBody {
    fn new(body: Body) -> Self {
        Self(Arc::new(Mutex::new(body.into_data_stream())))
    }

    fn delta_stream(&self) -> BoxStream<'static, AppResult<Bytes>> {
        self.clone().map_err(interrupted).boxed()
    }

    /// Reads and drops what is left of the body, within the drain's bounds. A body read to
    /// its end already costs one poll.
    async fn drain(mut self) {
        let read_rest = async {
            let mut read = 0;
            while read < EARLY_ANSWER_DRAIN_MAX_BYTES {
                match self.next().await {
                    Some(Ok(chunk)) => read += chunk.len(),
                    Some(Err(_)) | None => return,
                }
            }
        };
        let _ = tokio::time::timeout(EARLY_ANSWER_DRAIN_MAX_TIME, read_rest).await;
    }
}

impl Stream for SharedBody {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .poll_next_unpin(cx)
    }
}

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
    let node = node.clone();
    if (node.id, node.version) != if_match {
        let sent = ETag::current(if_match.0, if_match.1);
        if !moved_in_tags(&mut tx, op.tenant, node.id)
            .await?
            .contains(&sent)
        {
            return Err(AppError::changed_since_read());
        }
    }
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
    delta: BoxStream<'static, AppResult<Bytes>>,
    expected: ExpectedContent,
    with_manifest: bool,
) -> AppResult<Response> {
    let (base, settings) = load_base(state, op, path, if_match).await?;
    let limits = IngestLimits::new(&state.config, settings.inline_max_bytes);
    let ingested = apply_delta(state, op.tenant, &base, delta, &limits, expected).await?;
    let (node_id, version) = if_match;
    let fields = WriteFields::for_patch(node_id, version).answering_manifest(with_manifest);
    commit_ingested(state, op, path, ingested, fields).await
}

#[utoipa::path(
    patch, path = "/v1/files/{path}",
    params(FilePath, ("if-match" = String, Header, description = "Required: the version the delta applies to"), ("manifest" = Option<bool>, Query, description = "Answer the written file's manifest too (`WrittenWithManifest`)"), ("x-mindmount-content-hash" = Option<String>, Header, description = "The content hash the result must have (lowercase hex); `422 content_mismatch` otherwise"), IdempotencyHeader),
    request_body(content = Vec<u8>, description = "A librsync delta against the `If-Match` version", content_type = "application/octet-stream"),
    responses((status = 200, description = "Written: the entry, with `?manifest` a `WrittenWithManifest`", body = crate::openapi::bodies::WrittenBody), BadRequest, NotFound, Conflict, PreconditionFailed, PayloadTooLarge, UnprocessableContent, Unavailable),
    tag = "files"
)]
pub async fn patch_file(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    ApiQuery(query): ApiQuery<WriteQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    let body = SharedBody::new(body);
    let answer = async {
        let with_manifest = manifest_flag(query.manifest.as_deref())?;
        let Precondition::IfMatch { node_id, version } = precondition(&headers)? else {
            return Err(AppError::invalid_request("PATCH needs If-Match"));
        };
        let expected = ExpectedContent {
            hash: content_hash(&headers)?,
        };
        let op = op.with_idempotency_key(key);
        let delta = body.delta_stream();
        let if_match = (node_id, version);
        let written =
            write_delta(&state, &op, &path, if_match, delta, expected, with_manifest).await;
        or_replay(&state, &op, KeyedOperation::Patch(&path), written).await
    }
    .await;
    body.drain().await;
    answer
}
