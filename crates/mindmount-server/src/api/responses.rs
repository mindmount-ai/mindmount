//! Response builders shared by the handlers.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mindmount_proto::ids::ETag;
use mindmount_proto::types::EntryMeta;
use serde::Serialize;

use crate::error::{AppError, AppResult};

const NDJSON: &str = "application/x-ndjson";

/// The entry as JSON, with its `ETag` header.
pub fn entry_response(status: StatusCode, entry: EntryMeta) -> Response {
    let etag = entry
        .etag
        .as_ref()
        .and_then(|etag| HeaderValue::from_str(etag.as_str()).ok());
    let mut response = (status, Json(entry)).into_response();
    if let Some(etag) = etag {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

/// One JSON line per item. The lines are assembled in memory (their producers bound the
/// total size) and sent as one body; the wire format allows streaming them later.
pub fn ndjson<T: Serialize>(lines: &[T]) -> AppResult<Response> {
    let mut body = Vec::new();
    for line in lines {
        serde_json::to_writer(&mut body, line)
            .map_err(|error| AppError::internal_from("writing an NDJSON line", error))?;
        body.push(b'\n');
    }
    let mut response = body.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}

/// `304 Not Modified` for a client that already holds `etag`.
pub fn not_modified_response(etag: &ETag) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(etag.as_str()).expect("etag is ASCII"),
    );
    response
}

/// `302 Found` to `url`.
pub fn redirect_response(url: &str) -> AppResult<Response> {
    let mut response = StatusCode::FOUND.into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(url)
            .map_err(|_| AppError::internal("presigned url is not a valid header"))?,
    );
    Ok(response)
}
