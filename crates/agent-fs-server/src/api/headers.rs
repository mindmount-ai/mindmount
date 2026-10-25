//! Request header parsing.

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::parse_etag;
use agent_fs_proto::wire::CONTEXT_HEADER;
use axum::http::{HeaderMap, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::ByteRange;
use crate::error::{AppError, AppResult};
use crate::store::audit::RequestContext;
use crate::store::media::guess_media_type;
use crate::store::preconditions::Precondition;

const CONTENT_DIGEST_HEADER: &str = "content-digest";
const GENERIC_BINARY: &str = "application/octet-stream";
const SHA256_DIGEST_PREFIX: &str = "sha-256=:";
const ANY_ETAG: &str = "*";

/// The audit context for a mutating request, from the optional context header.
pub fn request_context(
    state: &AppState,
    caller: &Caller,
    headers: &HeaderMap,
) -> AppResult<RequestContext> {
    let context = json_header(
        headers,
        CONTEXT_HEADER,
        state.config.limits.metadata.context_header_max_bytes,
    )?;
    Ok(RequestContext::new(caller, context))
}

/// RFC 9110 `If-Match`: `*` (a list holding `*` counts as `*`), or a list of entity tags.
enum IfMatch {
    Any,
    Tags(Vec<String>),
}

impl IfMatch {
    fn parse(headers: &HeaderMap) -> AppResult<Option<Self>> {
        let Some(value) = text_header(headers, header::IF_MATCH.as_str())? else {
            return Ok(None);
        };
        let tags: Vec<String> = value.split(',').map(|tag| tag.trim().to_owned()).collect();
        if tags.iter().any(|tag| tag == ANY_ETAG) {
            return Ok(Some(Self::Any));
        }
        Ok(Some(Self::Tags(tags)))
    }

    fn matches(&self, tag: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Tags(tags) => tags.iter().any(|candidate| candidate == tag),
        }
    }

    /// A write is conditional on exactly one live version, so `*`, a list, or a snapshot's
    /// tag is malformed.
    fn as_precondition(&self) -> AppResult<Precondition> {
        let malformed = || AppError::invalid_request("malformed If-Match");
        let Self::Tags(tags) = self else {
            return Err(malformed());
        };
        let [tag] = tags.as_slice() else {
            return Err(malformed());
        };
        let (node_id, version) = parse_etag(tag).ok_or_else(malformed)?;
        Ok(Precondition::IfMatch { node_id, version })
    }
}

/// `If-Match` on a read: absent, or naming `tag` (or `*`), passes; anything else is `412`.
/// Callers run it after access checks, so a hidden file still answers `404`.
pub fn check_read_if_match(headers: &HeaderMap, tag: &str) -> AppResult<()> {
    match IfMatch::parse(headers)? {
        Some(if_match) if !if_match.matches(tag) => Err(AppError::changed_since_read()),
        _ => Ok(()),
    }
}

/// Whether the client's `If-None-Match` names `tag`, so a read answers `304 Not Modified`.
pub fn client_holds(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(tag)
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
    match IfMatch::parse(headers)? {
        None => Ok(Precondition::None),
        Some(if_match) => if_match.as_precondition(),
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

#[cfg(test)]
mod tests {
    use agent_fs_proto::error::ErrorCode;
    use agent_fs_proto::types::{etag, snapshot_etag};
    use axum::http::HeaderValue;
    use uuid::Uuid;

    use super::*;

    fn with_if_match(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_MATCH, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn a_read_passes_on_any_listed_tag_or_a_star() {
        let tag = etag(Uuid::new_v4(), 3);
        assert!(check_read_if_match(&HeaderMap::new(), &tag).is_ok());
        assert!(check_read_if_match(&with_if_match(&format!("\"x\", {tag}")), &tag).is_ok());
        assert!(check_read_if_match(&with_if_match("\"x\", *"), &tag).is_ok());
        let stale = check_read_if_match(&with_if_match("\"x\""), &tag).unwrap_err();
        assert_eq!(stale.code, ErrorCode::VersionConflict);
    }

    #[test]
    fn a_write_needs_exactly_one_live_tag() {
        let node_id = Uuid::new_v4();
        let live = etag(node_id, 4);
        assert!(matches!(
            precondition(&with_if_match(&format!(" {live} "))),
            Ok(Precondition::IfMatch { node_id: id, version: 4 }) if id == node_id
        ));
        for malformed in [
            "*".to_owned(),
            format!("{live}, {live}"),
            snapshot_etag(node_id, 9),
        ] {
            let error = precondition(&with_if_match(&malformed)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{malformed}");
        }
    }
}
