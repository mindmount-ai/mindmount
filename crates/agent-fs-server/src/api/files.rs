use agent_fs_proto::path::FsPath;
use axum::Json;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use super::headers::{
    CONTEXT_HEADER, EXTERNAL_KEY_HEADER, METADATA_HEADER, content_digest, content_length,
    json_header, media_type_for, precondition, text_header,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, BlobStore};
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};
use crate::store::access::{Need, check};
use crate::store::audit::RequestContext;
use crate::store::files::{WriteRequest, commit_write};
use crate::store::resolver::{FollowFinal, resolve};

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
