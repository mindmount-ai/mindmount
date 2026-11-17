//! Response builders shared by the handlers.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mindmount_proto::ids::ETag;
use mindmount_proto::types::{EntryMeta, Manifest};
use serde::Serialize;

use crate::error::{AppError, AppResult};
use crate::store::write::WrittenAnswer;

const NDJSON: &str = "application/x-ndjson";

/// The entry as JSON, with its `ETag` header.
pub fn entry_response(status: StatusCode, entry: EntryMeta) -> Response {
    let etag = entry.etag.clone();
    tagged_json(status, &entry, etag.as_ref())
}

/// A write's answer as JSON (its entry, and its manifest if asked), with the entry's `ETag`
/// header.
pub fn written_answer_response(status: StatusCode, answer: &WrittenAnswer) -> Response {
    tagged_json(status, answer, answer.meta.etag.as_ref())
}

/// A file's manifest as JSON, with the `ETag` of the version it describes.
pub fn manifest_response(manifest: &Manifest, etag: &ETag) -> Response {
    tagged_json(StatusCode::OK, manifest, Some(etag))
}

fn tagged_json<T: Serialize>(status: StatusCode, body: &T, etag: Option<&ETag>) -> Response {
    let mut response = (status, Json(body)).into_response();
    if let Some(etag) = etag.and_then(|etag| HeaderValue::from_str(etag.as_str()).ok()) {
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
