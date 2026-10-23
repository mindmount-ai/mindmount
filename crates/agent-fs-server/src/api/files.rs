use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::etag;
use axum::Json;
use axum::body::Body;
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use uuid::Uuid;

use super::headers::{
    CONTEXT_HEADER, EXTERNAL_KEY_HEADER, METADATA_HEADER, byte_range, content_digest,
    content_length, json_header, media_type_for, precondition, text_header,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, BlobStore, ByteRange};
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};
use crate::store::access::{Need, OUTSIDE_PATHS, check, check_traversed_links, paths_allow};
use crate::store::audit::RequestContext;
use crate::store::files::{
    WriteRequest, blob_object_key, commit_write, has_readable_descendant, read_inline_content,
};
use crate::store::node::NodeRow;
use crate::store::resolver::{FollowFinal, Resolved, resolve};

const PRESIGNED_REDIRECT: &str = "presigned";
const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";
const FILES_URL_PREFIX: &str = "/v1/files/";
/// Longer keys would exceed what the btree index on `external_key` can hold.
const MAX_EXTERNAL_KEY_BYTES: usize = 512;

/// The raw tail is still percent-encoded. axum's `Path` extractor would decode it, and
/// `from_url_tail` decodes each segment again: `%2520` would become a space and `%2F` would
/// split a segment. Taking the tail from the URI keeps decoding to exactly once.
pub fn path_from_uri(uri: &Uri) -> AppResult<FsPath> {
    let tail = uri.path().strip_prefix(FILES_URL_PREFIX).unwrap_or("");
    FsPath::from_url_tail(tail).map_err(AppError::invalid_path)
}

fn validate_external_key(key: Option<String>) -> AppResult<Option<String>> {
    match key {
        Some(key) if key.is_empty() => Err(AppError::invalid_request(format!(
            "{EXTERNAL_KEY_HEADER} must not be empty"
        ))),
        Some(key) if key.len() > MAX_EXTERNAL_KEY_BYTES => Err(AppError::invalid_request(format!(
            "{EXTERNAL_KEY_HEADER} exceeds {MAX_EXTERNAL_KEY_BYTES} bytes"
        ))),
        _ => Ok(key),
    }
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
    check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
    if resolved
        .node
        .as_ref()
        .is_some_and(|node| node.kind != "file")
    {
        return Err(AppError::is_a_directory(path));
    }
    tx.rollback().await?;
    Ok(())
}

/// The commit reused an identical blob, so the object this request uploaded is unreferenced.
fn delete_orphaned_upload(blobs: std::sync::Arc<dyn BlobStore>, orphan: BlobKey) {
    tokio::spawn(async move {
        if let Err(error) = blobs.delete(&orphan).await {
            tracing::warn!(
                %error,
                key = orphan.as_str(),
                "failed to delete duplicate upload; the orphan sweep will remove it"
            );
        }
    });
}

pub async fn put_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    caller.require_write()?;
    let path = path_from_uri(&uri)?;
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
    let metadata = json_header(&headers, METADATA_HEADER, limits.metadata_header_max_bytes)?;
    let context = json_header(&headers, CONTEXT_HEADER, limits.context_header_max_bytes)?;
    let external_key = validate_external_key(text_header(&headers, EXTERNAL_KEY_HEADER)?)?;
    let expected_digest = content_digest(&headers)?;
    let media_type = media_type_for(&headers, &path);

    let tenant = state.tenant_id(&caller).await?;
    preflight_write(&state, tenant, &caller, &path).await?;

    let ingest_limits = IngestLimits {
        inline_max: limits.inline_text_max_bytes,
        max_file_bytes: limits.max_file_bytes,
        part_bytes: limits.upload_part_bytes,
        key_prefix: state.config.blobs.prefix.clone(),
    };
    let ingested = ingest(
        Box::pin(body.into_data_stream()),
        state.blobs.as_ref(),
        tenant,
        &ingest_limits,
        expected_digest,
        &state.upload_slots,
    )
    .await?;

    let request = RequestContext::new(&caller, context);
    let write = WriteRequest {
        path: &path,
        content: &ingested,
        media_type,
        metadata,
        external_key,
        precondition,
    };
    let outcome = commit_write(&state, tenant, &caller, &request, &write).await?;
    if let Some(orphan) = outcome.orphaned_upload {
        delete_orphaned_upload(state.blobs.clone(), orphan);
    }

    let entry = outcome.node.to_entry(&path, true);
    let status = if outcome.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut response = (status, Json(&entry)).into_response();
    if let Some(etag) = entry
        .etag
        .as_deref()
        .and_then(|etag| HeaderValue::from_str(etag).ok())
    {
        response.headers_mut().insert(header::ETAG, etag);
    }
    Ok(response)
}

#[derive(Deserialize, Default)]
pub struct ReadQuery {
    pub redirect: Option<String>,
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
    /// Bytes in the representation served: the inline text's own length, or the node's size
    /// for a blob. Headers and ranges use this, never a separately read value.
    size: u64,
    range: Option<ByteRange>,
}

/// A path with no node but nodes below it is a folder to every caller who can see one of
/// those nodes, and does not exist for everyone else. Links and token paths are checked
/// first so that a hidden link never reveals what lies behind it; errors name the requested
/// path, never the physical one.
async fn missing_node_error(
    conn: &mut sqlx::PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
) -> AppResult<AppError> {
    if !paths_allow(caller, &[&resolved.requested]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    check_traversed_links(conn, tenant, caller, resolved).await?;
    if !paths_allow(caller, &[&resolved.physical]) {
        return Err(AppError::forbidden(OUTSIDE_PATHS));
    }
    if has_readable_descendant(conn, tenant, caller, &resolved.physical).await? {
        return Ok(AppError::is_a_directory(&resolved.requested));
    }
    Ok(AppError::not_found(&resolved.requested))
}

/// Runs in one read-only snapshot (`tenant_read_tx`), so the version, size and content all
/// describe the same write even while another request overwrites the file.
async fn load_file(
    state: &AppState,
    caller: &Caller,
    path: &FsPath,
    headers: &HeaderMap,
    query: &ReadQuery,
    want_body: bool,
) -> AppResult<Result<FileRead, Response>> {
    caller.require_read()?;
    let tenant = state.tenant_id(caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    let Some(node) = resolved.node.clone() else {
        return Err(missing_node_error(&mut tx, tenant, caller, &resolved).await?);
    };
    check(&mut tx, tenant, caller, &resolved, Need::Read).await?;
    if node.kind != "file" {
        return Err(AppError::is_a_directory(path));
    }
    let tag = etag(node.id, node.version);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(tag.as_str())
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(
            header::ETAG,
            HeaderValue::from_str(&tag).expect("etag is ASCII"),
        );
        return Ok(Err(response));
    }
    let recorded_size = node.size_bytes.unwrap_or(0) as u64;
    let (payload, size) = match (&node.blob_sha256, want_body) {
        (_, false) => (Payload::Headers, recorded_size),
        (None, true) => {
            let text = read_inline_content(&mut tx, tenant, node.id).await?;
            let size = text.len() as u64;
            (Payload::Inline(text), size)
        }
        (Some(sha), true) => {
            let key = blob_object_key(&mut tx, tenant, sha).await?;
            if query.redirect.as_deref() == Some(PRESIGNED_REDIRECT) {
                let ttl = std::time::Duration::from_secs(state.config.limits.presign_ttl_secs);
                (
                    Payload::Redirect(state.blobs.presign_get(&key, ttl).await?),
                    recorded_size,
                )
            } else {
                (Payload::Blob(key), recorded_size)
            }
        }
    };
    tx.commit().await?;
    let range = byte_range(headers, size);
    Ok(Ok(FileRead {
        node,
        payload,
        size,
        range,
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
    set(headers, header::ETAG, etag(read.node.id, read.node.version));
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

pub async fn get_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = path_from_uri(&uri)?;
    let read = match load_file(&state, &caller, &path, &headers, &query, true).await? {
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

pub async fn head_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = path_from_uri(&uri)?;
    let read = match load_file(
        &state,
        &caller,
        &path,
        &headers,
        &ReadQuery::default(),
        false,
    )
    .await?
    {
        Ok(read) => read,
        Err(not_modified) => return Ok(not_modified),
    };
    let mut response = StatusCode::OK.into_response();
    file_headers(&mut response, &read, None);
    Ok(response)
}
