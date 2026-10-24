use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use agent_fs_proto::types::parse_etag;
use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::ByteRange;
use crate::error::{AppError, AppResult};
use crate::store::audit::RequestContext;
use crate::store::files::{Precondition, guess_media_type};

pub const CONTEXT_HEADER: &str = "x-agent-fs-context";
pub const METADATA_HEADER: &str = "x-agent-fs-metadata";
pub const EXTERNAL_KEY_HEADER: &str = "x-agent-fs-external-key";
const CONTENT_DIGEST_HEADER: &str = "content-digest";
const GENERIC_BINARY: &str = "application/octet-stream";
const SHA256_DIGEST_PREFIX: &str = "sha-256=:";
const ANY_ETAG: &str = "*";
const NDJSON: &str = "application/x-ndjson";

/// The entry as JSON, with its `ETag` header.
pub fn entry_response(status: StatusCode, entry: EntryMeta) -> Response {
    let etag = entry
        .etag
        .as_deref()
        .and_then(|etag| HeaderValue::from_str(etag).ok());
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
            .map_err(|error| AppError::internal(error.to_string()))?;
        body.push(b'\n');
    }
    let mut response = body.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}

/// `?path=` for endpoints that address one path.
#[derive(Deserialize)]
pub struct PathQuery {
    pub path: String,
}

pub fn parse_query_path(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(AppError::invalid_path)
}

/// The audit context for a mutating request, from the optional context header.
pub fn request_context(
    state: &AppState,
    caller: &Caller,
    headers: &HeaderMap,
) -> AppResult<RequestContext> {
    let context = json_header(
        headers,
        CONTEXT_HEADER,
        state.config.limits.context_header_max_bytes,
    )?;
    Ok(RequestContext::new(caller, context))
}

/// RFC 9110 `If-Match` on a read: absent, `*`, or a list naming `tag` passes; anything else
/// is `412`. Callers run it after access checks, so a hidden file still answers `404`.
pub fn check_read_if_match(headers: &HeaderMap, tag: &str) -> AppResult<()> {
    let Some(value) = text_header(headers, header::IF_MATCH.as_str())? else {
        return Ok(());
    };
    let matches = value
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == ANY_ETAG || candidate == tag);
    if matches {
        Ok(())
    } else {
        Err(AppError::version_conflict("file changed since it was read"))
    }
}

pub fn text_header(headers: &HeaderMap, name: &str) -> AppResult<Option<String>> {
    headers
        .get(name)
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .map_err(|_| AppError::invalid_request(format!("{name} must be ASCII")))
        })
        .transpose()
}

pub fn precondition(headers: &HeaderMap) -> AppResult<Precondition> {
    if let Some(value) = text_header(headers, header::IF_NONE_MATCH.as_str())?
        && value.trim() == ANY_ETAG
    {
        return Ok(Precondition::CreateOnly);
    }
    match text_header(headers, header::IF_MATCH.as_str())? {
        None => Ok(Precondition::None),
        Some(value) => {
            let (node_id, version) = parse_etag(&value)
                .ok_or_else(|| AppError::invalid_request("malformed If-Match"))?;
            Ok(Precondition::IfMatch { node_id, version })
        }
    }
}

/// Header values carry base64 of UTF-8 JSON so that any characters survive proxies.
pub fn json_header(
    headers: &HeaderMap,
    name: &str,
    max_bytes: usize,
) -> AppResult<Option<serde_json::Value>> {
    let Some(raw) = text_header(headers, name)? else {
        return Ok(None);
    };
    let decoded = STANDARD
        .decode(raw.trim())
        .map_err(|_| AppError::invalid_request(format!("{name} must be base64")))?;
    if decoded.len() > max_bytes {
        return Err(AppError::too_large(format!(
            "{name} exceeds {max_bytes} bytes"
        )));
    }
    let value = serde_json::from_slice(&decoded)
        .map_err(|_| AppError::invalid_request(format!("{name} must be JSON")))?;
    Ok(Some(value))
}

/// A file's metadata is a JSON object; arrays and scalars are rejected.
pub fn json_object_header(
    headers: &HeaderMap,
    name: &str,
    max_bytes: usize,
) -> AppResult<Option<serde_json::Value>> {
    let value = json_header(headers, name, max_bytes)?;
    if value.as_ref().is_some_and(|value| !value.is_object()) {
        return Err(AppError::invalid_request(format!(
            "{name} must be a JSON object"
        )));
    }
    Ok(value)
}

/// RFC 9530 `Content-Digest: sha-256=:<base64>:`; other algorithms are ignored.
pub fn content_digest(headers: &HeaderMap) -> AppResult<Option<[u8; 32]>> {
    let Some(raw) = text_header(headers, CONTENT_DIGEST_HEADER)? else {
        return Ok(None);
    };
    for part in raw.split(',').map(str::trim) {
        if let Some(encoded) = part
            .strip_prefix(SHA256_DIGEST_PREFIX)
            .and_then(|rest| rest.strip_suffix(':'))
        {
            let bytes = STANDARD
                .decode(encoded)
                .map_err(|_| AppError::invalid_request("malformed Content-Digest"))?;
            let digest: [u8; 32] = bytes
                .try_into()
                .map_err(|_| AppError::invalid_request("sha-256 digest must be 32 bytes"))?;
            return Ok(Some(digest));
        }
    }
    Ok(None)
}

pub fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// Explicit Content-Type wins unless it is the generic binary type; otherwise guess from
/// the extension.
pub fn media_type_for(headers: &HeaderMap, path: &FsPath) -> Option<String> {
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or(value).trim().to_owned())
        .filter(|value| !value.is_empty() && value != GENERIC_BINARY);
    declared.or_else(|| guess_media_type(path))
}

/// One `bytes=` range. Anything else (multiple ranges, malformed, unsatisfiable) gives
/// `None`, and the full body is served, which HTTP permits.
pub fn byte_range(headers: &HeaderMap, size: u64) -> Option<ByteRange> {
    let spec = headers
        .get(header::RANGE)?
        .to_str()
        .ok()?
        .strip_prefix("bytes=")?;
    if spec.contains(',') || size == 0 {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end_inclusive) = match (start.trim(), end.trim()) {
        ("", suffix) => {
            let len: u64 = suffix.parse().ok()?;
            (size.saturating_sub(len), size - 1)
        }
        (start, "") => (start.parse().ok()?, size - 1),
        (start, end) => (start.parse().ok()?, end.parse::<u64>().ok()?.min(size - 1)),
    };
    (start <= end_inclusive && start < size).then_some(ByteRange {
        start,
        end_exclusive: end_inclusive + 1,
    })
}
