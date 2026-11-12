use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{Stream, StreamExt, TryStreamExt};
use mindmount_proto::ids::{ChangeId, ETag, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::{EXTERNAL_KEY_HEADER, METADATA_HEADER};
use serde::Deserialize;
use sqlx::{PgConnection, Postgres, Transaction};

use super::extract::{ApiQuery, FsPathParam, IdempotencyKey, Mutation, ReadScope, Tenant};
use super::headers::{
    byte_range, check_read_if_match, client_holds, content_digest, content_length,
    json_object_header, media_type_for, precondition,
};
use super::idempotency::{or_replay, success_status};
use super::responses::{entry_response, not_modified_response, redirect_response};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, ByteRange};
use crate::config::Limits;
use crate::error::{AppError, AppResult};
use crate::header_text::text_header;
use crate::ingest::{IngestLimits, Ingested, Stored, ingest, interrupted};
use crate::openapi::error_responses::{
    BadRequest, Conflict, NotFound, PayloadTooLarge, PreconditionFailed, Unavailable,
};
use crate::openapi::params::{ContextHeader, FilePath, IdempotencyHeader};
use crate::store::access::{Access, Need};
use crate::store::blob_rows::blob_object_key;
use crate::store::external_key::validate_external_key;
use crate::store::files::{InlineContent, delete_file, read_inline_content};
use crate::store::history::{SnapshotRow, visible_snapshot};
use crate::store::idempotency::KeyedOperation;
use crate::store::ids::{Sha256, TenantId};
use crate::store::node::NodeRow;
use crate::store::operation::Operation;
use crate::store::preconditions::Precondition;
use crate::store::resolver::{FollowFinal, Resolved, resolve};
use crate::store::settings;
use crate::store::write::{
    BufferedCommit, WriteKind, WriteOutcome, WriteRequest, commit_buffered_write, commit_write,
    delete_orphaned_upload,
};
use crate::tenancy::EffectiveSettings;

const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

/// Opens a read-only snapshot, resolves `path` in it (following a final link) and starts the
/// caller's access checks, which each caller then runs for its own need.
async fn resolve_in_read_tx<'t>(
    state: &AppState,
    tenant: TenantId,
    caller: &'t Caller,
    path: &FsPath,
) -> AppResult<(Transaction<'static, Postgres>, Resolved, Access<'t>)> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    Ok((tx, resolved, Access::new(tenant, caller)))
}

/// Fails fast on access and structure problems before any bytes are uploaded, and returns the
/// tenant's settings as of now. The write transaction re-checks everything under locks.
async fn preflight_write(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EffectiveSettings> {
    let (mut tx, resolved, mut access) = resolve_in_read_tx(state, tenant, caller, path).await?;
    access.check_single_file_write(&mut tx, &resolved).await?;
    let settings =
        settings::effective(&mut tx, tenant, &state.config.limits.tenant_defaults).await?;
    tx.rollback().await?;
    Ok(settings)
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
    expected_digest: Option<Sha256>,
}

impl WriteFields {
    /// A `PUT`'s fields, from its headers.
    fn for_put(headers: &HeaderMap, path: &FsPath, limits: &Limits) -> AppResult<Self> {
        let precondition = precondition(headers)?;
        let metadata = json_object_header(
            headers,
            METADATA_HEADER,
            limits.metadata.metadata_header_max_bytes,
        )?;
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

    /// The write of `content` at `path` with these fields.
    fn into_request<'a>(self, path: &'a FsPath, content: &'a Ingested) -> WriteRequest<'a> {
        WriteRequest {
            path,
            content,
            media_type: self.media_type,
            metadata: self.metadata,
            external_key: self.external_key,
            precondition: self.precondition,
            kind: self.kind,
        }
    }

    /// The fields of a write not committed, to write its content again. The digest was
    /// checked when the content was first read, so it is not checked again.
    fn from_request(write: WriteRequest<'_>) -> Self {
        Self {
            kind: write.kind,
            precondition: write.precondition,
            media_type: write.media_type,
            metadata: write.metadata,
            external_key: write.external_key,
            expected_digest: None,
        }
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
async fn ingest_and_commit<S>(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    content: S,
    fields: WriteFields,
    inline_max: usize,
) -> AppResult<Response>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let ingested = ingest(
        content,
        state.blobs.as_ref(),
        op.tenant,
        &ingest_limits(state, inline_max),
        fields.expected_digest,
        &state.upload_slots,
    )
    .await?;
    let write = fields.into_request(path, &ingested);
    match commit_write(state, op, &write).await {
        Ok(outcome) => Ok(written_response(state, path, outcome)),
        Err(error) => Err(delete_refused_upload(state, error, &ingested)),
    }
}

/// A `PUT` whose declared length is within the inline-limit ceiling (`max_inline_setting`)
/// resolves its path once: its body is read into memory, and the write transaction runs the
/// checks a preflight would and reads the tenant's inline limit, under the locks. A body over
/// that limit is uploaded from memory once the transaction has ended, then committed again:
/// no object storage call runs while the path locks are held.
async fn put_buffered<S>(
    state: &AppState,
    op: &Operation,
    path: &FsPath,
    content: S,
    fields: WriteFields,
) -> AppResult<Response>
where
    S: Stream<Item = AppResult<Bytes>> + Unpin,
{
    let ceiling = state.config.limits.tenant_defaults.max_inline_setting;
    let buffered = ingest(
        content,
        state.blobs.as_ref(),
        op.tenant,
        &ingest_limits(state, ceiling),
        fields.expected_digest,
        &state.upload_slots,
    )
    .await?;
    let write = fields.into_request(path, &buffered);
    let inline_max_bytes = match commit_buffered_write(state, op, &write).await {
        Ok(BufferedCommit::Written(outcome)) => return Ok(written_response(state, path, *outcome)),
        Ok(BufferedCommit::OverInlineLimit { inline_max_bytes }) => inline_max_bytes,
        Err(error) => return Err(delete_refused_upload(state, error, &buffered)),
    };
    let fields = WriteFields::from_request(write);
    let bytes = match buffered.stored {
        Stored::Text(text) => Bytes::from(text),
        Stored::Bytes(bytes) => bytes,
        Stored::Blob(_) => {
            return Err(AppError::internal(
                "content in object storage was reported over the inline limit",
            ));
        }
    };
    let content = stream::iter([Ok(bytes)]);
    ingest_and_commit(state, op, path, content, fields, inline_max_bytes).await
}

/// The answer to a committed write; an upload the commit did not use (an identical blob
/// already existed) is deleted.
fn written_response(state: &AppState, path: &FsPath, outcome: WriteOutcome) -> Response {
    let response = entry_response(success_status(outcome.keyed_outcome()), outcome.entry(path));
    if let Some(orphan) = outcome.orphaned_upload {
        delete_orphaned_upload(state.blobs.clone(), orphan);
    }
    response
}

/// Deletes this request's upload after a refusal (4xx), which rolled the transaction back, so
/// no row references it. After a 5xx the commit may have succeeded: leave it to the sweep.
fn delete_refused_upload(state: &AppState, error: AppError, content: &Ingested) -> AppError {
    if !error.is_system_failure()
        && let Stored::Blob(key) = &content.stored
    {
        delete_orphaned_upload(state.blobs.clone(), key.clone());
    }
    error
}

#[utoipa::path(
    put, path = "/v1/files/{path}",
    params(FilePath, ContextHeader, ("x-mindmount-metadata" = Option<String>, Header, description = "JSON object stored as the file's metadata"), ("x-mindmount-external-key" = Option<String>, Header, description = "Integrator key, unique per tenant"), IdempotencyHeader, ("if-none-match" = Option<String>, Header, description = "Only `*`: create only; never with `If-Match`")),
    request_body(content = Vec<u8>, description = "File content", content_type = "application/octet-stream"),
    responses((status = 200, description = "Replaced", body = mindmount_proto::types::EntryMeta), (status = 201, description = "Created", body = mindmount_proto::types::EntryMeta), BadRequest, Conflict, PreconditionFailed, PayloadTooLarge, Unavailable),
    tag = "files"
)]
pub async fn put_file(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    if path.is_root() {
        return Err(AppError::is_a_directory(&path));
    }
    let limits = &state.config.limits;
    reject_oversize(content_length(&headers), limits.upload.max_file_bytes)?;
    let fields = WriteFields::for_put(&headers, &path, limits)?;
    let op = op.with_idempotency_key(key);
    let fits_in_memory = content_length(&headers)
        .is_some_and(|length| length <= limits.tenant_defaults.max_inline_setting as u64);
    let written = async {
        let content = Box::pin(body.into_data_stream().map_err(interrupted));
        if fits_in_memory {
            return put_buffered(&state, &op, &path, content, fields).await;
        }
        let settings = preflight_write(&state, op.tenant, &op.caller, &path).await?;
        ingest_and_commit(
            &state,
            &op,
            &path,
            content,
            fields,
            settings.inline_max_bytes,
        )
        .await
    }
    .await;
    or_replay(&state, &op, KeyedOperation::Put(&path), written).await
}

fn ingest_limits(state: &AppState, inline_max: usize) -> IngestLimits {
    IngestLimits::new(&state.config, inline_max)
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
    pub at_change: Option<ChangeId>,
}

/// Which content of the file at a path a read serves.
enum ReadTarget<'a> {
    Live(&'a FsPath),
    /// The snapshot that change `change_id` took of the file now at `path`.
    Snapshot {
        path: &'a FsPath,
        change_id: ChangeId,
    },
}

impl<'a> ReadTarget<'a> {
    fn new(path: &'a FsPath, at_change: Option<ChangeId>) -> Self {
        match at_change {
            Some(change_id) => Self::Snapshot { path, change_id },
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
    Inline(Bytes),
    Blob(BlobKey),
    Redirect(String),
}

enum FileRead {
    Content(Box<FileContent>),
    /// The client already holds the representation with this ETag.
    NotModified {
        etag: ETag,
    },
}

struct FileContent {
    node: NodeRow,
    payload: Payload,
    /// Bytes in the representation served: the inline content's own length, or the recorded
    /// size for a blob. Headers and ranges use this, never a separately read value.
    size: u64,
    range: Option<ByteRange>,
    /// The live file's `ETag::current`, or a snapshot's `ETag::snapshot`.
    etag: ETag,
}

/// Where the bytes of a read are stored.
enum StoredBody {
    /// The live file's content in Postgres, loaded only when the body is served.
    LiveInline(NodeId),
    Inline(Bytes),
    Blob(Sha256),
    /// A snapshot row that holds neither content nor a blob.
    Missing,
}

/// What a read serves, known before any content loads, so a conditional request loads none.
struct ContentSource {
    etag: ETag,
    recorded_size: u64,
    body: StoredBody,
}

impl ContentSource {
    /// The live file's bytes by the read rule: `content_bytes` if set, else the S3 blob if
    /// `blob_sha256` is set, else `content_text`. A file never has both `content_bytes` and a
    /// blob, so checking the blob first here and the two Postgres columns in
    /// `read_inline_content` follows the same order. `content_text` is the searchable text,
    /// served as the content only when the other two are `NULL`.
    fn from_node(node: &NodeRow) -> Self {
        Self {
            etag: ETag::current(node.id, node.version),
            recorded_size: node.size(),
            body: match &node.blob_sha256 {
                None => StoredBody::LiveInline(node.id),
                Some(sha) => StoredBody::Blob(*sha),
            },
        }
    }

    fn from_snapshot(snapshot: SnapshotRow) -> Self {
        let recorded_size = snapshot.size();
        let body = match (snapshot.content, snapshot.blob_sha256) {
            (Some(bytes), _) => StoredBody::Inline(Bytes::from(bytes)),
            (None, Some(sha)) => StoredBody::Blob(sha),
            (None, None) => StoredBody::Missing,
        };
        Self {
            etag: ETag::snapshot(snapshot.node_id, snapshot.change_id),
            recorded_size,
            body,
        }
    }
}

/// The body to serve for blob `sha`: the object, or a presigned URL when asked for one.
async fn blob_payload(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    sha: &Sha256,
    redirect: Option<Redirect>,
) -> AppResult<Payload> {
    let key = blob_object_key(conn, tenant, sha).await?;
    if redirect != Some(Redirect::Presigned) {
        return Ok(Payload::Blob(key));
    }
    let ttl = state.config.limits.upload.presign_ttl;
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
    let (mut tx, resolved, mut access) =
        resolve_in_read_tx(state, tenant.id, &tenant.caller, target.path()).await?;
    let (node, _) = access
        .check_existing_file(&mut tx, &resolved, Need::Read)
        .await?;
    let source = match target {
        ReadTarget::Live(_) => ContentSource::from_node(node),
        ReadTarget::Snapshot { path, change_id } => {
            snapshot_source(&mut tx, &mut access, node, path, change_id).await?
        }
    };
    let read = build_read(state, &mut tx, tenant.id, node.clone(), source, options).await?;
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
    change_id: ChangeId,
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
    tenant: TenantId,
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
    if client_holds(options.headers, &etag) {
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
    tenant: TenantId,
    body: StoredBody,
    recorded_size: u64,
    redirect: Option<Redirect>,
) -> AppResult<(Payload, u64)> {
    let bytes = match body {
        StoredBody::LiveInline(node_id) => Bytes::from(
            read_inline_content(conn, tenant, node_id)
                .await?
                .into_bytes(),
        ),
        StoredBody::Inline(bytes) => bytes,
        StoredBody::Blob(sha) => {
            let payload = blob_payload(state, conn, tenant, &sha, redirect).await?;
            return Ok((payload, recorded_size));
        }
        StoredBody::Missing => return Err(AppError::internal("snapshot has no content")),
    };
    let size = bytes.len() as u64;
    Ok((Payload::Inline(bytes), size))
}

fn file_headers(response: &mut Response, content: &FileContent) {
    let size = content.size;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    };
    set(headers, header::ETAG, content.etag.as_str());
    set(
        headers,
        header::CONTENT_TYPE,
        content
            .node
            .media_type
            .as_deref()
            .unwrap_or(DEFAULT_MEDIA_TYPE),
    );
    set(headers, header::ACCEPT_RANGES, "bytes");
    match content.range {
        Some(range) => {
            set(
                headers,
                header::CONTENT_LENGTH,
                &(range.end_exclusive - range.start).to_string(),
            );
            set(
                headers,
                header::CONTENT_RANGE,
                &format!("bytes {}-{}/{size}", range.start, range.end_exclusive - 1),
            );
        }
        None => set(headers, header::CONTENT_LENGTH, &size.to_string()),
    }
}

/// `byte_range` clamps to `size`, which for inline content is its own length, so the slice
/// is always in bounds. The bytes are moved into the body, not copied.
#[expect(
    clippy::cast_possible_truncation,
    reason = "`byte_range` clamps both ends to the inline content's length, a `usize`"
)]
fn inline_body(bytes: Bytes, range: Option<ByteRange>) -> Bytes {
    match range {
        Some(range) => bytes.slice(range.start as usize..range.end_exclusive as usize),
        None => bytes,
    }
}

/// The `GET` response: the content (or its range), or a redirect to it.
async fn body_response(state: &AppState, mut content: FileContent) -> AppResult<Response> {
    let status = if content.range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    // `file_headers` reads no payload, so the payload can be taken out and consumed.
    let mut response = match std::mem::replace(&mut content.payload, Payload::Headers) {
        Payload::Redirect(url) => return redirect_response(&url),
        Payload::Inline(bytes) => (status, inline_body(bytes, content.range)).into_response(),
        Payload::Blob(key) => (
            status,
            Body::from_stream(state.blobs.get(&key, content.range).await?),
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
    params(FilePath, ("redirect" = Option<String>, Query, description = "`presigned` for a short-lived S3 URL"), ("at_change" = Option<i64>, Query, description = "Read the snapshot this change took of the file"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise"), ("if-none-match" = Option<String>, Header, description = "One tag, a list, weak tags or `*`; 304 when any names the current version")),
    responses((status = 200, description = "File content"), (status = 206, description = "The requested range"), (status = 302, description = "Redirect to a presigned URL"), (status = 304, description = "Not modified"), BadRequest, PreconditionFailed, NotFound),
    tag = "files"
)]
pub async fn get_file(
    State(state): State<AppState>,
    FsPathParam(path): FsPathParam,
    ReadScope(tenant): ReadScope,
    ApiQuery(query): ApiQuery<ReadQuery>,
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
    params(FilePath, ("at_change" = Option<i64>, Query, description = "Read the snapshot this change took of the file"), ("if-match" = Option<String>, Header, description = "Serve only this version (ETag); 412 otherwise"), ("if-none-match" = Option<String>, Header, description = "One tag, a list, weak tags or `*`; 304 when any names the current version")),
    responses((status = 200, description = "File headers"), (status = 304, description = "Not modified"), BadRequest, PreconditionFailed, NotFound),
    tag = "files"
)]
pub async fn head_file(
    State(state): State<AppState>,
    FsPathParam(path): FsPathParam,
    ReadScope(tenant): ReadScope,
    ApiQuery(query): ApiQuery<ReadQuery>,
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
    params(FilePath, ContextHeader, IdempotencyHeader, ("if-none-match" = Option<String>, Header, description = "Only `*`: create only; never with `If-Match`")),
    responses((status = 204, description = "Deleted"), BadRequest, NotFound, PreconditionFailed),
    tag = "files"
)]
pub async fn delete_file_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
) -> AppResult<Response> {
    let precondition = precondition(&headers)?;
    let op = op.with_idempotency_key(key);
    let deleted = delete_file(&state, &op, &path, precondition)
        .await
        .map(|()| StatusCode::NO_CONTENT.into_response());
    or_replay(&state, &op, KeyedOperation::Delete(&path), deleted).await
}

#[derive(Deserialize, Default)]
pub struct AppendQuery {
    /// Present (with any value, or none) on an append.
    pub append: Option<String>,
}

/// The version an append was asked to extend.
#[derive(Clone, Copy)]
struct AppendBase {
    node_id: NodeId,
    version: Version,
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
    op: &Operation,
    path: &FsPath,
    base: AppendBase,
) -> AppResult<(NodeRow, Stored, EffectiveSettings)> {
    let (mut tx, resolved, mut access) =
        resolve_in_read_tx(state, op.tenant, &op.caller, path).await?;
    let (node, _) = access
        .check_existing_file(&mut tx, &resolved, Need::Write)
        .await?;
    if (node.id, node.version) != (base.node_id, base.version) {
        return Err(AppError::changed_since_read());
    }
    let content = match &node.blob_sha256 {
        None => match read_inline_content(&mut tx, op.tenant, node.id).await? {
            InlineContent::Text(text) => Stored::Text(text),
            InlineContent::Bytes(bytes) => Stored::Bytes(Bytes::from(bytes)),
        },
        Some(sha) => Stored::Blob(blob_object_key(&mut tx, op.tenant, sha).await?),
    };
    let settings =
        settings::effective(&mut tx, op.tenant, &state.config.limits.tenant_defaults).await?;
    tx.rollback().await?;
    Ok((node.clone(), content, settings))
}

/// Streams the current content. A failed read is the storage's `AppError`, so `ingest`
/// reports it as it is, not as an interrupted upload.
fn current_content_stream(
    state: &AppState,
    content: Stored,
) -> BoxStream<'static, AppResult<Bytes>> {
    match content {
        Stored::Text(text) => stream::once(async move { Ok(Bytes::from(text)) }).boxed(),
        Stored::Bytes(bytes) => stream::once(async move { Ok(bytes) }).boxed(),
        Stored::Blob(key) => {
            let blobs = state.blobs.clone();
            stream::once(async move {
                match blobs.get(&key, None).await.map_err(AppError::from) {
                    Ok(object) => object.map_err(AppError::from).boxed(),
                    Err(error) => stream::once(async move { Err(error) }).boxed(),
                }
            })
            .flatten()
            .boxed()
        }
    }
}

/// Writes the current content followed by the request's body, as a `PUT` of the whole would.
async fn append_to(
    state: &AppState,
    op: &Operation,
    append: AppendRequest<'_>,
) -> AppResult<Response> {
    let AppendRequest {
        path,
        base,
        suffix,
        suffix_length,
    } = append;
    let (node, current, settings) = load_for_append(state, op, path, base).await?;
    let current_size = node.size();
    reject_oversize(
        suffix_length.map(|length| current_size.saturating_add(length)),
        state.config.limits.upload.max_file_bytes,
    )?;
    let head = current_content_stream(state, current);
    let tail = suffix.into_data_stream().map_err(interrupted);
    let content = Box::pin(head.chain(tail));
    let fields = WriteFields::for_append(base);
    ingest_and_commit(state, op, path, content, fields, settings.inline_max_bytes).await
}

#[utoipa::path(
    post, path = "/v1/files/{path}",
    params(FilePath, ("append" = String, Query, description = "Required flag: add the body to the end of the file"), ("if-match" = String, Header, description = "Required: the version the body is appended to"), IdempotencyHeader, ContextHeader),
    request_body(content = Vec<u8>, description = "Bytes to append", content_type = "application/octet-stream"),
    responses((status = 200, description = "Appended", body = mindmount_proto::types::EntryMeta), BadRequest, NotFound, Conflict, PreconditionFailed, PayloadTooLarge, Unavailable),
    tag = "files"
)]
pub async fn append_file(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    FsPathParam(path): FsPathParam,
    IdempotencyKey(key): IdempotencyKey,
    ApiQuery(query): ApiQuery<AppendQuery>,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    if query.append.is_none() {
        return Err(AppError::invalid_request("POST on a file needs ?append"));
    }
    let Precondition::IfMatch { node_id, version } = precondition(&headers)? else {
        return Err(AppError::invalid_request("append needs If-Match"));
    };
    let op = op.with_idempotency_key(key);
    let append = AppendRequest {
        path: &path,
        base: AppendBase { node_id, version },
        suffix: body,
        suffix_length: content_length(&headers),
    };
    let appended = append_to(&state, &op, append).await;
    or_replay(&state, &op, KeyedOperation::Append(&path), appended).await
}
