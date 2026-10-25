use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{etag, snapshot_etag};
use agent_fs_proto::wire::{EXTERNAL_KEY_HEADER, METADATA_HEADER};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{Stream, StreamExt, TryStreamExt};
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::extract::{FsPathParam, IdempotencyKey, Mutation, ReadScope, Tenant};
use super::headers::{
    byte_range, check_read_if_match, content_digest, content_length, entry_response,
    json_object_header, media_type_for, precondition, text_header,
};
use super::idempotency::{or_replay, success_status};
use crate::app::AppState;
use crate::blobs::{BlobKey, ByteRange};
use crate::config::Limits;
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};
use crate::store::access::{Access, Need};
use crate::store::blob_rows::blob_object_key;
use crate::store::external_key::validate_external_key;
use crate::store::files::{delete_file, read_inline_content};
use crate::store::history::{SnapshotRow, visible_snapshot};
use crate::store::idempotency::KeyedOperation;
use crate::store::node::NodeRow;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, resolve};
use crate::store::write::{WriteKind, WriteRequest, commit_write, delete_orphaned_upload};

const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

/// Fails fast on access and structure problems before any bytes are uploaded. The write
/// transaction re-checks everything under locks.
async fn preflight_write(state: &AppState, tenant: &Tenant, path: &FsPath) -> AppResult<()> {
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant.id, &tenant.caller);
    let below = access.node_below_free_path(&mut tx, &resolved).await?;
    access
        .check_file_write(&mut tx, &resolved, below.as_ref())
        .await?;
    tx.rollback().await?;
    Ok(())
}

/// `too_large` when a declared size is over the file size cap.
fn reject_oversize(declared_size: Option<u64>, max_file_bytes: u64) -> AppResult<()> {
    if declared_size.is_some_and(|size| size > max_file_bytes) {
        return Err(AppError::too_large(format!(
            "file exceeds {max_file_bytes} bytes"
        )));
    }
    Ok(())
}

/// A write's fields other than its content.
struct WriteFields {
    kind: WriteKind,
    precondition: Precondition,
    media_type: Option<String>,
    metadata: Option<serde_json::Value>,
    external_key: Option<String>,
    expected_digest: Option<[u8; 32]>,
}

impl WriteFields {
    /// A `PUT`'s fields, from its headers.
    fn for_put(headers: &HeaderMap, path: &FsPath, limits: &Limits) -> AppResult<Self> {
        let precondition = precondition(headers)?;
        let metadata =
            json_object_header(headers, METADATA_HEADER, limits.metadata_header_max_bytes)?;
        let external_key = text_header(headers, EXTERNAL_KEY_HEADER)?;
        if let Some(key) = &external_key {
            validate_external_key(key)?;
        }
        let expected_digest = content_digest(headers)?;
        Ok(Self {
            kind: WriteKind::Replace,
            precondition,
            media_type: media_type_for(headers, path),
            metadata,
            external_key,
            expected_digest,
        })
    }

    /// An append keeps everything but the content of the version it extends.
    fn for_append(base: AppendBase) -> Self {
        Self {
            kind: WriteKind::Append,
            precondition: Precondition::IfMatch {
                node_id: base.node_id,
                version: base.version,
            },
            media_type: None,
            metadata: None,
            external_key: None,
            expected_digest: None,
        }
    }
}

/// Stores `content` as the file's new content, commits the write and answers with the entry.
async fn ingest_and_commit<S, E>(
    state: &AppState,
    mutation: &Mutation,
    path: &FsPath,
    content: S,
    fields: WriteFields,
) -> AppResult<Response>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    let Tenant { id: tenant, caller } = &mutation.tenant;
    let ingested = ingest(
        content,
        state.blobs.as_ref(),
        *tenant,
        &ingest_limits(state, *tenant).await?,
        fields.expected_digest,
        &state.upload_slots,
    )
    .await?;
    let write = WriteRequest {
        path,
        content: &ingested,
        media_type: fields.media_type,
        metadata: fields.metadata,
        external_key: fields.external_key,
        precondition: fields.precondition,
        kind: fields.kind,
    };
    let outcome = commit_write(state, *tenant, caller, &mutation.ctx, &write).await?;
    let response = entry_response(success_status(outcome.keyed_outcome()), outcome.entry(path));
    if let Some(orphan) = outcome.orphaned_upload {
        delete_orphaned_upload(state.blobs.clone(), orphan);
    }
    Ok(response)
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
    mutation: Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    if path.is_root() {
        return Err(AppError::is_a_directory(&path));
    }
    let limits = &state.config.limits;
    reject_oversize(content_length(&headers), limits.max_file_bytes)?;
    let fields = WriteFields::for_put(&headers, &path, limits)?;
    let mutation = mutation.with_idempotency_key(key);
    let written = async {
        preflight_write(&state, &mutation.tenant, &path).await?;
        let content = Box::pin(body.into_data_stream());
        ingest_and_commit(&state, &mutation, &path, content, fields).await
    }
    .await;
    let Mutation { tenant, ctx } = &mutation;
    let operation = KeyedOperation::Put(&path);
    or_replay(&state, tenant.id, &tenant.caller, ctx, operation, written).await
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

/// Which content of the file at a path a read serves.
enum ReadTarget<'a> {
    Live(&'a FsPath),
    /// The snapshot that change `version` took of the file now at `path`.
    Snapshot {
        path: &'a FsPath,
        version: i64,
    },
}

impl<'a> ReadTarget<'a> {
    fn new(path: &'a FsPath, at_change: Option<i64>) -> Self {
        match at_change {
            Some(version) => Self::Snapshot { path, version },
            None => Self::Live(path),
        }
    }

    fn path(&self) -> &'a FsPath {
        match self {
            Self::Live(path) | Self::Snapshot { path, .. } => path,
        }
    }
}

/// How a read is asked for, apart from what it reads.
struct ReadOptions<'a> {
    headers: &'a HeaderMap,
    redirect: Option<Redirect>,
    want_body: bool,
}

enum Payload {
    Headers,
    Inline(String),
    Blob(BlobKey),
    Redirect(String),
}

enum FileRead {
    Content(Box<FileContent>),
    /// The client already holds the representation with this ETag.
    NotModified {
        etag: String,
    },
}

struct FileContent {
    node: NodeRow,
    payload: Payload,
    /// Bytes in the representation served: the inline text's own length, or the recorded
    /// size for a blob. Headers and ranges use this, never a separately read value.
    size: u64,
    range: Option<ByteRange>,
    /// The live file's `etag`, or a snapshot's `snapshot_etag`.
    etag: String,
}

/// Where the bytes of a read are stored.
enum StoredBody {
    /// The live file's inline text, loaded only when the body is served.
    LiveInline(Uuid),
    Inline(String),
    Blob(Vec<u8>),
    /// A snapshot row that holds neither text nor a blob.
    Missing,
}

/// What a read serves, known before any content loads, so a conditional request loads none.
struct ContentSource {
    etag: String,
    recorded_size: u64,
    body: StoredBody,
}

impl ContentSource {
    fn from_node(node: &NodeRow) -> Self {
        Self {
            etag: etag(node.id, node.version),
            recorded_size: node.size_bytes.unwrap_or(0) as u64,
            body: match &node.blob_sha256 {
                None => StoredBody::LiveInline(node.id),
                Some(sha) => StoredBody::Blob(sha.clone()),
            },
        }
    }

    fn from_snapshot(snapshot: SnapshotRow) -> Self {
        let body = match (snapshot.content, snapshot.blob_sha256) {
            (Some(text), _) => StoredBody::Inline(text),
            (None, Some(sha)) => StoredBody::Blob(sha),
            (None, None) => StoredBody::Missing,
        };
        Self {
            etag: snapshot_etag(snapshot.node_id, snapshot.change_id),
            recorded_size: snapshot.size_bytes as u64,
            body,
        }
    }
}

/// Whether the client already holds `tag`, so the read answers `304 Not Modified`.
fn holds_current(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(tag)
}

/// The body to serve for blob `sha`: the object, or a presigned URL when asked for one.
async fn blob_payload(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    sha: &[u8],
    redirect: Option<Redirect>,
) -> AppResult<Payload> {
    let key = blob_object_key(conn, tenant, sha).await?;
    if redirect != Some(Redirect::Presigned) {
        return Ok(Payload::Blob(key));
    }
    let ttl = std::time::Duration::from_secs(state.config.limits.presign_ttl_secs);
    Ok(Payload::Redirect(state.blobs.presign_get(&key, ttl).await?))
}

/// Runs in one read-only snapshot (`tenant_read_tx`), so the version, size and content all
/// describe the same write even while another request overwrites the file.
async fn read_file(
    state: &AppState,
    tenant: &Tenant,
    target: ReadTarget<'_>,
    options: &ReadOptions<'_>,
) -> AppResult<FileRead> {
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        target.path(),
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant.id, &tenant.caller);
    let (node, _) = access
        .check_existing_file(&mut tx, &resolved, Need::Read)
        .await?;
    let source = match target {
        ReadTarget::Live(_) => ContentSource::from_node(&node),
        ReadTarget::Snapshot { path, version } => {
            snapshot_source(&mut tx, &mut access, &node, path, version).await?
        }
    };
    let read = build_read(state, &mut tx, tenant.id, node, source, options).await?;
    tx.rollback().await?;
    Ok(read)
}

/// The snapshot `change_id` of `node`, the file now at `path`. A snapshot of any other node
/// (an earlier file at the same path) is `not_found`, as is one the caller may not see.
async fn snapshot_source(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    node: &NodeRow,
    path: &FsPath,
    change_id: i64,
) -> AppResult<ContentSource> {
    let snapshot = visible_snapshot(conn, access, change_id)
        .await?
        .filter(|snapshot| snapshot.node_id == node.id)
        .ok_or_else(|| AppError::not_found(path))?;
    Ok(ContentSource::from_snapshot(snapshot))
}

/// Applies the conditional headers to `source`, then loads what the read serves.
async fn build_read(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    node: NodeRow,
    source: ContentSource,
    options: &ReadOptions<'_>,
) -> AppResult<FileRead> {
    let ContentSource {
        etag,
        recorded_size,
        body,
    } = source;
    check_read_if_match(options.headers, &etag)?;
    if holds_current(options.headers, &etag) {
        return Ok(FileRead::NotModified { etag });
    }
    let (payload, size) = if options.want_body {
        load_payload(state, conn, tenant, body, recorded_size, options.redirect).await?
    } else {
        (Payload::Headers, recorded_size)
    };
    let range = byte_range(options.headers, size);
    Ok(FileRead::Content(Box::new(FileContent {
        node,
        payload,
        size,
        range,
        etag,
    })))
}

/// The payload of `body` and the size of what it serves.
async fn load_payload(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    body: StoredBody,
    recorded_size: u64,
    redirect: Option<Redirect>,
) -> AppResult<(Payload, u64)> {
    let text = match body {
        StoredBody::LiveInline(node_id) => read_inline_content(conn, tenant, node_id).await?,
        StoredBody::Inline(text) => text,
        StoredBody::Blob(sha) => {
            let payload = blob_payload(state, conn, tenant, &sha, redirect).await?;
            return Ok((payload, recorded_size));
        }
        StoredBody::Missing => return Err(AppError::internal("snapshot has no content")),
    };
    let size = text.len() as u64;
    Ok((Payload::Inline(text), size))
}

fn not_modified_response(etag: &str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(etag).expect("etag is ASCII"),
    );
    response
}

fn redirect_response(url: &str) -> AppResult<Response> {
    let mut response = StatusCode::FOUND.into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(url)
            .map_err(|_| AppError::internal("presigned url is not a valid header"))?,
    );
    Ok(response)
}

fn file_headers(response: &mut Response, content: &FileContent) {
    let size = content.size;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: String| {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    };
    set(headers, header::ETAG, content.etag.clone());
    set(
        headers,
        header::CONTENT_TYPE,
        content
            .node
            .media_type
            .clone()
            .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_owned()),
    );
    set(headers, header::ACCEPT_RANGES, "bytes".to_owned());
    match content.range {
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

/// The `GET` response: the content (or its range), or a redirect to it.
async fn body_response(state: &AppState, content: FileContent) -> AppResult<Response> {
    let status = if content.range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut response = match &content.payload {
        Payload::Redirect(url) => return redirect_response(url),
        Payload::Inline(text) => (status, inline_body(text, content.range)).into_response(),
        Payload::Blob(key) => (
            status,
            Body::from_stream(state.blobs.get(key, content.range).await?),
        )
            .into_response(),
        Payload::Headers => status.into_response(),
    };
    file_headers(&mut response, &content);
    Ok(response)
}

/// The `HEAD` response: the whole file's headers, whatever range was asked for.
fn headers_response(mut content: FileContent) -> Response {
    content.range = None;
    let mut response = StatusCode::OK.into_response();
    file_headers(&mut response, &content);
    response
}

#[utoipa::path(
    get, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("redirect" = Option<String>, Query, description = "`presigned` for a short-lived S3 URL"), ("at_change" = Option<i64>, Query, description = "Read the snapshot this change took of the file"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise")),
    responses((status = 200, description = "File content"), (status = 206, description = "The requested range"), (status = 302, description = "Redirect to a presigned URL"), (status = 304, description = "Not modified"), (status = 412, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn get_file(
    State(state): State<AppState>,
    FsPathParam(path): FsPathParam,
    ReadScope(tenant): ReadScope,
    Query(query): Query<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let options = ReadOptions {
        headers: &headers,
        redirect: query.redirect,
        want_body: true,
    };
    let target = ReadTarget::new(&path, query.at_change);
    match read_file(&state, &tenant, target, &options).await? {
        FileRead::Content(content) => body_response(&state, *content).await,
        FileRead::NotModified { etag } => Ok(not_modified_response(&etag)),
    }
}

#[utoipa::path(
    head, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("at_change" = Option<i64>, Query, description = "Read the snapshot this change took of the file"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise")),
    responses((status = 200, description = "File headers"), (status = 304, description = "Not modified"), (status = 412, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn head_file(
    State(state): State<AppState>,
    FsPathParam(path): FsPathParam,
    ReadScope(tenant): ReadScope,
    Query(query): Query<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let options = ReadOptions {
        headers: &headers,
        redirect: query.redirect,
        want_body: false,
    };
    let target = ReadTarget::new(&path, query.at_change);
    match read_file(&state, &tenant, target, &options).await? {
        FileRead::Content(content) => Ok(headers_response(*content)),
        FileRead::NotModified { etag } => Ok(not_modified_response(&etag)),
    }
}

#[utoipa::path(
    delete, path = "/v1/files/{path}",
    params(("path" = String, Path, description = "File path without the leading slash, percent-encoded per segment"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change"), ("idempotency-key" = Option<String>, Header, description = "UUID naming this operation; a retry with the same key gets the first attempt's result")),
    responses((status = 204, description = "Deleted"), (status = 404, body = agent_fs_proto::error::ApiError), (status = 412, body = agent_fs_proto::error::ApiError)),
    tag = "files"
)]
pub async fn delete_file_handler(
    State(state): State<AppState>,
    Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }: Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
) -> AppResult<Response> {
    let precondition = precondition(&headers)?;
    let request = ctx.with_idempotency_key(key);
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
    tenant: &Tenant,
    path: &FsPath,
    base: AppendBase,
) -> AppResult<(NodeRow, CurrentContent)> {
    let mut tx = state.db.tenant_read_tx(tenant.id).await?;
    let resolved = resolve(
        &mut tx,
        tenant.id,
        path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let (node, _) = Access::new(tenant.id, &tenant.caller)
        .check_existing_file(&mut tx, &resolved, Need::Write)
        .await?;
    if (node.id, node.version) != (base.node_id, base.version) {
        return Err(AppError::version_conflict("file changed since it was read"));
    }
    let content = match &node.blob_sha256 {
        None => CurrentContent::Inline(read_inline_content(&mut tx, tenant.id, node.id).await?),
        Some(sha) => CurrentContent::Blob(blob_object_key(&mut tx, tenant.id, sha).await?),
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
    mutation: &Mutation,
    append: AppendRequest<'_>,
) -> AppResult<Response> {
    let AppendRequest {
        path,
        base,
        suffix,
        suffix_length,
    } = append;
    let (node, current) = load_for_append(state, &mutation.tenant, path, base).await?;
    let current_size = u64::try_from(node.size_bytes.unwrap_or(0)).unwrap_or(0);
    reject_oversize(
        suffix_length.map(|length| current_size.saturating_add(length)),
        state.config.limits.max_file_bytes,
    )?;
    let current_failure = Arc::new(Mutex::new(None));
    let head = current_content_stream(state, current, current_failure.clone());
    let tail = suffix.into_data_stream().map_err(|error| error.to_string());
    let content = Box::pin(head.chain(tail));
    let fields = WriteFields::for_append(base);
    ingest_and_commit(state, mutation, path, content, fields)
        .await
        .map_err(|error| {
            // Only a failed read of the current content sets `current_failure`, and that
            // fails the ingest, so it is the cause of this error.
            let current_error = current_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            current_error.unwrap_or(error)
        })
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
    mutation: Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    Query(query): Query<AppendQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    if query.append.is_none() {
        return Err(AppError::invalid_request("POST on a file needs ?append"));
    }
    let Precondition::IfMatch { node_id, version } = precondition(&headers)? else {
        return Err(AppError::invalid_request("append needs If-Match"));
    };
    let mutation = mutation.with_idempotency_key(key);
    let append = AppendRequest {
        path: &path,
        base: AppendBase { node_id, version },
        suffix: body,
        suffix_length: content_length(&headers),
    };
    let appended = append_to(&state, &mutation, append).await;
    let Mutation { tenant, ctx } = &mutation;
    let operation = KeyedOperation::Append(&path);
    or_replay(&state, tenant.id, &tenant.caller, ctx, operation, appended).await
}
