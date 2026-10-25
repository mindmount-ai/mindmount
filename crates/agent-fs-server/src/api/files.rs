use std::sync::{Arc, Mutex, PoisonError};

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::etag;
use agent_fs_proto::wire::{CONTEXT_HEADER, EXTERNAL_KEY_HEADER, METADATA_HEADER};
use axum::body::Body;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{StreamExt, TryStreamExt};
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::headers::{
    byte_range, check_read_if_match, content_digest, content_length, entry_response, json_header,
    json_object_header, media_type_for, precondition, text_header,
};
use super::idempotency::{idempotency_key, or_replay, success_status};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, ByteRange};
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};
use crate::store::access::{Access, Need, check_requested_path};
use crate::store::audit::RequestContext;
use crate::store::blob_rows::blob_object_key;
use crate::store::external_key::validate_external_key;
use crate::store::files::{delete_file, read_inline_content};
use crate::store::history::visible_snapshot;
use crate::store::idempotency::KeyedOperation;
use crate::store::node::NodeRow;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, resolve};
use crate::store::write::{WriteKind, WriteRequest, commit_write, delete_orphaned_upload};

const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";
const FILES_URL_PREFIX: &str = "/v1/files/";

/// The raw tail is still percent-encoded. axum's `Path` extractor would decode it, and
/// `from_url_tail` decodes each segment again: `%2520` would become a space and `%2F` would
/// split a segment. Taking the tail from the URI keeps decoding to exactly once.
pub fn path_from_uri(uri: &Uri) -> AppResult<FsPath> {
    let tail = uri.path().strip_prefix(FILES_URL_PREFIX).unwrap_or("");
    FsPath::from_url_tail(tail).map_err(AppError::invalid_path)
}

/// Fails fast on access and structure problems before any bytes are uploaded. The write
/// transaction re-checks everything under locks.
async fn preflight_write(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<()> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant, caller);
    let below = access.node_below_free_path(&mut tx, &resolved).await?;
    access
        .check_file_write(&mut tx, &resolved, below.as_ref())
        .await?;
    tx.rollback().await?;
    Ok(())
}

#[utoipa::path(
    put, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change"), ("x-agent-fs-metadata" = Option<String>, Header, description = "JSON object stored as the file's metadata"), ("x-agent-fs-external-key" = Option<String>, Header, description = "Integrator key, unique per tenant"), ("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result")),
    request_body(content = Vec<u8>, description = "File content", content_type = "application/octet-stream"),
    responses((status = 200, description = "Replaced", body = agent_fs_proto::types::EntryMeta), (status = 201, description = "Created", body = agent_fs_proto::types::EntryMeta), (status = 409, body = agent_fs_proto::error::ApiError), (status = 412, body = agent_fs_proto::error::ApiError), (status = 413, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn put_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    caller.require_write()?;
    let path = path_from_uri(&uri)?;
    check_requested_path(&caller, &path)?;
    if path.is_root() {
        return Err(AppError::is_a_directory(&path));
    }
    let limits = &state.config.limits;
    if content_length(&headers).is_some_and(|len| len > limits.max_file_bytes) {
        return Err(AppError::too_large(format!(
            "file exceeds {} bytes",
            limits.max_file_bytes
        )));
    }
    let precondition = precondition(&headers)?;
    let metadata = json_object_header(&headers, METADATA_HEADER, limits.metadata_header_max_bytes)?;
    let context = json_header(&headers, CONTEXT_HEADER, limits.context_header_max_bytes)?;
    let external_key = text_header(&headers, EXTERNAL_KEY_HEADER)?;
    if let Some(key) = &external_key {
        validate_external_key(key)?;
    }
    let expected_digest = content_digest(&headers)?;
    let media_type = media_type_for(&headers, &path);
    let request =
        RequestContext::new(&caller, context).with_idempotency_key(idempotency_key(&headers)?);

    let tenant = state.tenant_id(&caller).await?;
    let written: AppResult<Response> = async {
        preflight_write(&state, tenant, &caller, &path).await?;
        let ingested = ingest(
            Box::pin(body.into_data_stream()),
            state.blobs.as_ref(),
            tenant,
            &ingest_limits(&state, tenant).await?,
            expected_digest,
            &state.upload_slots,
        )
        .await?;
        let write = WriteRequest {
            path: &path,
            content: &ingested,
            media_type,
            metadata,
            external_key,
            precondition,
            kind: WriteKind::Replace,
        };
        let outcome = commit_write(&state, tenant, &caller, &request, &write).await?;
        let response = entry_response(
            success_status(outcome.keyed_outcome()),
            outcome.entry(&path),
        );
        if let Some(orphan) = outcome.orphaned_upload {
            delete_orphaned_upload(state.blobs.clone(), orphan);
        }
        Ok(response)
    }
    .await;
    let operation = KeyedOperation::Put(&path);
    or_replay(&state, tenant, &caller, &request, operation, written).await
}

async fn ingest_limits(state: &AppState, tenant: Uuid) -> AppResult<IngestLimits> {
    let limits = &state.config.limits;
    Ok(IngestLimits {
        inline_max: state.settings(tenant).await?.inline_text_max_bytes,
        max_file_bytes: limits.max_file_bytes,
        part_bytes: limits.upload_part_bytes,
        key_prefix: state.config.blobs.prefix.clone(),
    })
}

/// How the body is delivered. Any value other than `presigned` is served directly.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Redirect {
    Presigned,
    #[serde(other)]
    Direct,
}

#[derive(Deserialize, Default)]
pub struct ReadQuery {
    pub redirect: Option<Redirect>,
    /// Serve the snapshot this change took of the file now at the path.
    pub at_change: Option<i64>,
}

enum Payload {
    Headers,
    Inline(String),
    Blob(BlobKey),
    Redirect(String),
}

struct FileRead {
    node: NodeRow,
    payload: Payload,
    /// Bytes in the representation served: the inline text's own length, or the recorded
    /// size for a blob. Headers and ranges use this, never a separately read value.
    size: u64,
    range: Option<ByteRange>,
    /// The live file's `"{node_id}:{version}"`, or a snapshot's `"{node_id}:c{change_id}"`.
    etag: String,
}

/// What a read was asked for.
struct ReadRequest<'a> {
    path: &'a FsPath,
    headers: &'a HeaderMap,
    query: &'a ReadQuery,
    want_body: bool,
}

/// `304 Not Modified` when the client already holds `tag`.
fn not_modified(headers: &HeaderMap, tag: &str) -> Option<Response> {
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        != Some(tag)
    {
        return None;
    }
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(tag).expect("etag is ASCII"),
    );
    Some(response)
}

/// The body to serve for blob `sha`: the object, or a presigned URL when asked for one.
async fn blob_payload(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    sha: &[u8],
    query: &ReadQuery,
) -> AppResult<Payload> {
    let key = blob_object_key(conn, tenant, sha).await?;
    if query.redirect != Some(Redirect::Presigned) {
        return Ok(Payload::Blob(key));
    }
    let ttl = std::time::Duration::from_secs(state.config.limits.presign_ttl_secs);
    Ok(Payload::Redirect(state.blobs.presign_get(&key, ttl).await?))
}

/// Runs in one read-only snapshot (`tenant_read_tx`), so the version, size and content all
/// describe the same write even while another request overwrites the file.
async fn load_file(
    state: &AppState,
    caller: &Caller,
    request: &ReadRequest<'_>,
) -> AppResult<Result<FileRead, Response>> {
    caller.require_read()?;
    check_requested_path(caller, request.path)?;
    let tenant = state.tenant_id(caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        request.path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant, caller);
    let (node, _) = access
        .check_existing_file(&mut tx, &resolved, Need::Read)
        .await?;
    let read = match request.query.at_change {
        Some(change_id) => {
            load_snapshot_read(state, &mut tx, &mut access, node, change_id, request).await?
        }
        None => load_live_read(state, &mut tx, tenant, node, request).await?,
    };
    tx.rollback().await?;
    Ok(read)
}

async fn load_live_read(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    node: NodeRow,
    request: &ReadRequest<'_>,
) -> AppResult<Result<FileRead, Response>> {
    let tag = etag(node.id, node.version);
    check_read_if_match(request.headers, &tag)?;
    if let Some(response) = not_modified(request.headers, &tag) {
        return Ok(Err(response));
    }
    let recorded_size = node.size_bytes.unwrap_or(0) as u64;
    let (payload, size) = match (&node.blob_sha256, request.want_body) {
        (_, false) => (Payload::Headers, recorded_size),
        (None, true) => {
            let text = read_inline_content(conn, tenant, node.id).await?;
            let size = text.len() as u64;
            (Payload::Inline(text), size)
        }
        (Some(sha), true) => (
            blob_payload(state, conn, tenant, sha, request.query).await?,
            recorded_size,
        ),
    };
    let range = byte_range(request.headers, size);
    Ok(Ok(FileRead {
        node,
        payload,
        size,
        range,
        etag: tag,
    }))
}

/// The snapshot `change_id` of `node`, the file now at the path. A snapshot of any other
/// node (an earlier file at the same path) is `not_found`, as is one the caller may not see.
/// The ETag is known before any content loads, so a conditional request loads none.
async fn load_snapshot_read(
    state: &AppState,
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    node: NodeRow,
    change_id: i64,
    request: &ReadRequest<'_>,
) -> AppResult<Result<FileRead, Response>> {
    let tenant = access.tenant;
    let snapshot = visible_snapshot(conn, access, change_id)
        .await?
        .filter(|snapshot| snapshot.node_id == node.id)
        .ok_or_else(|| AppError::not_found(request.path))?;
    let tag = format!("\"{}:c{change_id}\"", node.id);
    check_read_if_match(request.headers, &tag)?;
    if let Some(response) = not_modified(request.headers, &tag) {
        return Ok(Err(response));
    }
    let recorded_size = snapshot.size_bytes as u64;
    let (payload, size) = match (request.want_body, snapshot.content, &snapshot.blob_sha256) {
        (false, _, _) => (Payload::Headers, recorded_size),
        (true, Some(text), _) => {
            let size = text.len() as u64;
            (Payload::Inline(text), size)
        }
        (true, None, Some(sha)) => (
            blob_payload(state, conn, tenant, sha, request.query).await?,
            recorded_size,
        ),
        (true, None, None) => return Err(AppError::internal("snapshot has no content")),
    };
    let range = byte_range(request.headers, size);
    Ok(Ok(FileRead {
        node,
        payload,
        size,
        range,
        etag: tag,
    }))
}

fn file_headers(response: &mut Response, read: &FileRead, range: Option<ByteRange>) {
    let size = read.size;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: String| {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    };
    set(headers, header::ETAG, read.etag.clone());
    set(
        headers,
        header::CONTENT_TYPE,
        read.node
            .media_type
            .clone()
            .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_owned()),
    );
    set(headers, header::ACCEPT_RANGES, "bytes".to_owned());
    match range {
        Some(range) => {
            set(
                headers,
                header::CONTENT_LENGTH,
                (range.end_exclusive - range.start).to_string(),
            );
            set(
                headers,
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{size}", range.start, range.end_exclusive - 1),
            );
        }
        None => set(headers, header::CONTENT_LENGTH, size.to_string()),
    }
}

/// `byte_range` clamps to `size`, which for inline content is the text's own length, so
/// the slice is always in bounds.
fn inline_body(text: &str, range: Option<ByteRange>) -> bytes::Bytes {
    let bytes = bytes::Bytes::copy_from_slice(text.as_bytes());
    match range {
        Some(range) => bytes.slice(range.start as usize..range.end_exclusive as usize),
        None => bytes,
    }
}

#[utoipa::path(
    get, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("redirect" = Option<String>, Query, description = "`presigned` for a short-lived S3 URL"), ("at_change" = Option<i64>, Query, description = "Read the snapshot this change took of the file"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise")),
    responses((status = 200, description = "File content"), (status = 206, description = "The requested range"), (status = 302, description = "Redirect to a presigned URL"), (status = 304, description = "Not modified"), (status = 412, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn get_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = path_from_uri(&uri)?;
    let request = ReadRequest {
        path: &path,
        headers: &headers,
        query: &query,
        want_body: true,
    };
    let read = match load_file(&state, &caller, &request).await? {
        Ok(read) => read,
        Err(not_modified) => return Ok(not_modified),
    };
    let status = if read.range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut response = match &read.payload {
        Payload::Redirect(url) => {
            let mut response = StatusCode::FOUND.into_response();
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(url)
                    .map_err(|_| AppError::internal("presigned url is not a valid header"))?,
            );
            return Ok(response);
        }
        Payload::Inline(text) => (status, inline_body(text, read.range)).into_response(),
        Payload::Blob(key) => (
            status,
            Body::from_stream(state.blobs.get(key, read.range).await?),
        )
            .into_response(),
        Payload::Headers => status.into_response(),
    };
    file_headers(&mut response, &read, read.range);
    Ok(response)
}

#[utoipa::path(
    head, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("at_change" = Option<i64>, Query, description = "Read the snapshot this change took of the file"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise")),
    responses((status = 200, description = "File headers"), (status = 304, description = "Not modified"), (status = 412, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn head_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = path_from_uri(&uri)?;
    let request = ReadRequest {
        path: &path,
        headers: &headers,
        query: &query,
        want_body: false,
    };
    let read = match load_file(&state, &caller, &request).await? {
        Ok(read) => read,
        Err(not_modified) => return Ok(not_modified),
    };
    let mut response = StatusCode::OK.into_response();
    file_headers(&mut response, &read, None);
    Ok(response)
}

#[utoipa::path(
    delete, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change"), ("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result")),
    responses((status = 204, description = "Deleted"), (status = 404, body = agent_fs_proto::error::ApiError), (status = 412, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn delete_file_handler(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> AppResult<Response> {
    caller.require_write()?;
    let path = path_from_uri(&uri)?;
    check_requested_path(&caller, &path)?;
    let context = json_header(
        &headers,
        CONTEXT_HEADER,
        state.config.limits.context_header_max_bytes,
    )?;
    let precondition = precondition(&headers)?;
    let request =
        RequestContext::new(&caller, context).with_idempotency_key(idempotency_key(&headers)?);
    let tenant = state.tenant_id(&caller).await?;
    let deleted = delete_file(&state, tenant, &caller, &request, &path, precondition)
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response());
    let operation = KeyedOperation::Delete(&path);
    or_replay(&state, tenant, &caller, &request, operation, deleted).await
}

#[derive(Deserialize, Default)]
pub struct AppendQuery {
    /// Present (with any value, or none) on an append.
    pub append: Option<String>,
}

/// The file's content as it is now.
enum CurrentContent {
    Inline(String),
    Blob(BlobKey),
}

/// The version an append was asked to extend.
#[derive(Clone, Copy)]
struct AppendBase {
    node_id: Uuid,
    version: i64,
}

struct AppendRequest<'a> {
    path: &'a FsPath,
    base: AppendBase,
    suffix: Body,
    suffix_length: Option<u64>,
}

/// Loads the file under the caller's write checks and compares it with their `If-Match`
/// before any byte is read. The read transaction ends before the caller streams anything.
async fn load_for_append(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
    base: AppendBase,
) -> AppResult<(NodeRow, CurrentContent)> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let (node, _) = Access::new(tenant, caller)
        .check_existing_file(&mut tx, &resolved, Need::Write)
        .await?;
    if (node.id, node.version) != (base.node_id, base.version) {
        return Err(AppError::version_conflict("file changed since it was read"));
    }
    let content = match &node.blob_sha256 {
        None => CurrentContent::Inline(read_inline_content(&mut tx, tenant, node.id).await?),
        Some(sha) => CurrentContent::Blob(blob_object_key(&mut tx, tenant, sha).await?),
    };
    tx.rollback().await?;
    Ok((node, content))
}

/// Streams the current content, remembering the first failure in `failure`: `ingest` reports
/// any stream error as a client upload error (400), which a storage fault is not.
fn current_content_stream(
    state: &AppState,
    content: CurrentContent,
    failure: Arc<Mutex<Option<AppError>>>,
) -> BoxStream<'static, Result<Bytes, String>> {
    let remember = move |error: AppError| {
        let message = error.to_string();
        *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        message
    };
    match content {
        CurrentContent::Inline(text) => stream::once(async move { Ok(Bytes::from(text)) }).boxed(),
        CurrentContent::Blob(key) => {
            let blobs = state.blobs.clone();
            stream::once(async move {
                let object = blobs.get(&key, None).await.map_err(AppError::from);
                match object {
                    Ok(object) => object.map_err(AppError::from).boxed(),
                    Err(error) => stream::once(async move { Err(error) }).boxed(),
                }
            })
            .flatten()
            .map_err(remember)
            .boxed()
        }
    }
}

/// Writes the current content followed by the request's body, as a `PUT` of the whole would.
async fn append_to(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    append: AppendRequest<'_>,
) -> AppResult<Response> {
    let AppendRequest {
        path,
        base,
        suffix,
        suffix_length,
    } = append;
    let (node, current) = load_for_append(state, tenant, caller, path, base).await?;
    let max_file_bytes = state.config.limits.max_file_bytes;
    let current_size = u64::try_from(node.size_bytes.unwrap_or(0)).unwrap_or(0);
    if suffix_length.is_some_and(|length| current_size.saturating_add(length) > max_file_bytes) {
        return Err(AppError::too_large(format!(
            "file exceeds {max_file_bytes} bytes"
        )));
    }
    let current_failure = Arc::new(Mutex::new(None));
    let head = current_content_stream(state, current, current_failure.clone());
    let tail = suffix.into_data_stream().map_err(|error| error.to_string());
    let ingested = ingest(
        Box::pin(head.chain(tail)),
        state.blobs.as_ref(),
        tenant,
        &ingest_limits(state, tenant).await?,
        None,
        &state.upload_slots,
    )
    .await;
    let ingested = match ingested {
        Ok(ingested) => ingested,
        Err(error) => {
            let current_error = current_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            return Err(current_error.unwrap_or(error));
        }
    };
    let write = WriteRequest {
        path,
        content: &ingested,
        media_type: None,
        metadata: None,
        external_key: None,
        precondition: Precondition::IfMatch {
            node_id: base.node_id,
            version: base.version,
        },
        kind: WriteKind::Append,
    };
    let outcome = commit_write(state, tenant, caller, request, &write).await?;
    let response = entry_response(success_status(outcome.keyed_outcome()), outcome.entry(path));
    if let Some(orphan) = outcome.orphaned_upload {
        delete_orphaned_upload(state.blobs.clone(), orphan);
    }
    Ok(response)
}

#[utoipa::path(
    post, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("append" = String, Query, description = "Required flag: add the body to the end of the file"), ("if-match" = String, Header, description = "Required: the version the body is appended to"), ("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body(content = Vec<u8>, description = "Bytes to append", content_type = "application/octet-stream"),
    responses((status = 200, description = "Appended", body = agent_fs_proto::types::EntryMeta), (status = 400, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError), (status = 412, body = agent_fs_proto::error::ApiError), (status = 413, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn append_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<AppendQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    caller.require_write()?;
    if query.append.is_none() {
        return Err(AppError::invalid_request("POST on a file needs ?append"));
    }
    let path = path_from_uri(&uri)?;
    check_requested_path(&caller, &path)?;
    let Precondition::IfMatch { node_id, version } = precondition(&headers)? else {
        return Err(AppError::invalid_request("append needs If-Match"));
    };
    let context = json_header(
        &headers,
        CONTEXT_HEADER,
        state.config.limits.context_header_max_bytes,
    )?;
    let request =
        RequestContext::new(&caller, context).with_idempotency_key(idempotency_key(&headers)?);
    let tenant = state.tenant_id(&caller).await?;
    let append = AppendRequest {
        path: &path,
        base: AppendBase { node_id, version },
        suffix: body,
        suffix_length: content_length(&headers),
    };
    let appended = append_to(&state, tenant, &caller, &request, append).await;
    let operation = KeyedOperation::Append(&path);
    or_replay(&state, tenant, &caller, &request, operation, appended).await
}
