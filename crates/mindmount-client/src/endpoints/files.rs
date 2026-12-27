use std::ops::Range;
use std::time::Duration;

use bytes::Bytes;
use mindmount_proto::api::EditRequest;
use mindmount_proto::content_hash::ContentHash;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, Manifest, WrittenWithManifest};
use mindmount_proto::wire::{
    CONTENT_HASH_HEADER, COPY_SOURCE_HEADER, COPY_SOURCE_IF_MATCH_HEADER, EXECUTABLE_HEADER,
    MANIFEST_QUERY, routes,
};
use reqwest::header::HeaderMap;
use reqwest::{Method, Response, StatusCode};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::body_end::BodyEnd;
use crate::error::{ClientError, Result};
use crate::transport::{Call, Client, IdempotentExt, Retry, read_body};

const ANY_ETAG: &str = "*";

/// A conditional read's outcome.
#[derive(Debug, PartialEq)]
pub enum Fetched {
    /// The client's copy (its `If-None-Match` tag) is current.
    NotModified,
    Content {
        bytes: Bytes,
        etag: ETag,
    },
}

/// The precondition a write carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WriteCondition {
    #[default]
    None,
    /// The file must still be at this ETag.
    IfMatch(ETag),
    /// The file must not exist yet.
    IfAbsent,
}

#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    pub condition: WriteCondition,
    /// Names the operation, so that a retry after a lost response gets its result.
    pub idempotency_key: Option<Uuid>,
    pub media_type: Option<String>,
    /// The body's length, when the body is a stream: sent as `Content-Length`, and it sets the
    /// upload deadline.
    pub content_length: Option<u64>,
    /// The content hash the written file must have: sent as `x-mindmount-content-hash`, so
    /// the server stores nothing (`422 content_mismatch`) when the body arrived changed.
    pub content_hash: Option<ContentHash>,
    /// Whether the written file is executable; `None` keeps the flag it has.
    pub executable: Option<bool>,
}

impl WriteOptions {
    fn retry(&self) -> Retry {
        Retry::when_keyed(self.idempotency_key)
    }

    fn apply(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = match &self.condition {
            WriteCondition::None => builder,
            WriteCondition::IfMatch(tag) => builder.header(reqwest::header::IF_MATCH, tag.as_str()),
            WriteCondition::IfAbsent => builder.header(reqwest::header::IF_NONE_MATCH, ANY_ETAG),
        }
        .idempotent(self.idempotency_key);
        if let Some(executable) = self.executable {
            builder = builder.header(EXECUTABLE_HEADER, executable.to_string());
        }
        if let Some(media_type) = &self.media_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, media_type);
        }
        if let Some(length) = self.content_length {
            builder = builder.header(reqwest::header::CONTENT_LENGTH, length);
        }
        if let Some(hash) = &self.content_hash {
            builder = builder.header(CONTENT_HASH_HEADER, hash.to_hex());
        }
        builder
    }
}

/// A file's body as it streams in. Every chunk must arrive within the stall timeout: a server
/// that stops mid-body would otherwise hold the caller forever.
#[derive(Debug)]
pub struct Download {
    response: Response,
    stall_timeout: Duration,
}

impl Download {
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    /// The next chunk, or `None` at the end of the body; `Timeout` when it does not come
    /// within the stall timeout.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let chunk = tokio::time::timeout(self.stall_timeout, self.response.chunk())
            .await
            .map_err(|_| ClientError::Timeout)?;
        Ok(chunk?)
    }

    /// The rest of the body, each chunk within the stall timeout.
    pub async fn bytes(self) -> Result<Bytes> {
        read_body(self.response, self.stall_timeout).await
    }
}

fn file_url(path: &FsPath) -> String {
    format!("{}{}", routes::FILES_PREFIX, path.to_url_tail())
}

/// The file's URL with `?manifest`: a read answers the manifest, a write adds it to its answer.
fn manifest_url(path: &FsPath) -> String {
    format!("{}?{MANIFEST_QUERY}", file_url(path))
}

/// The copy-source header's value: the path percent-encoded as in a file URL, with its `/`.
fn copy_source_value(path: &FsPath) -> String {
    format!("/{}", path.to_url_tail())
}

/// The `Range` header value for the non-empty `range`; HTTP byte ranges end inclusively.
fn range_header(range: &Range<u64>) -> String {
    format!("bytes={}-{}", range.start, range.end - 1)
}

impl Client {
    /// Uploads `body`; pass `Body::wrap_stream` to upload without buffering the file.
    /// Sent once: it carries no key.
    pub async fn put(
        &self,
        path: &FsPath,
        body: impl Into<reqwest::Body>,
        content_type: Option<&str>,
    ) -> Result<EntryMeta> {
        let opts = WriteOptions {
            media_type: content_type.map(str::to_owned),
            ..WriteOptions::default()
        };
        self.put_with(path, body.into(), &opts).await
    }

    /// Uploads `body` under `opts`. A streamed body (`Body::wrap_stream`) is sent once; a
    /// `Bytes` body is retried when the write is keyed. A body of known length is answered
    /// within its length deadline; one of unknown length within `queued_timeout` after it
    /// ends, since the server may hold it until an upload slot frees.
    pub async fn put_with(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        opts: &WriteOptions,
    ) -> Result<EntryMeta> {
        self.put_to(&file_url(path), body, opts).await
    }

    /// `put_with`, answering the written file's manifest beside its entry (`?manifest`).
    pub async fn put_with_manifest(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        opts: &WriteOptions,
    ) -> Result<WrittenWithManifest> {
        self.put_to(&manifest_url(path), body, opts).await
    }

    async fn put_to<T: DeserializeOwned>(
        &self,
        url: &str,
        body: reqwest::Body,
        opts: &WriteOptions,
    ) -> Result<T> {
        let length = opts
            .content_length
            .or_else(|| body.as_bytes().map(|bytes| bytes.len() as u64));
        let request = self.request(Method::PUT, url);
        if length.is_none() {
            let (body, ended) = BodyEnd::new(body);
            let builder = opts.apply(request.body(reqwest::Body::wrap(body)));
            return self.send_streamed_upload(builder, ended).await;
        }
        let builder = opts.apply(request.body(body));
        self.json(builder, Call::upload(opts.retry(), length)).await
    }

    /// Applies the librsync delta `body` to the version `if_match` names (a delta write). The
    /// server writes the whole result, so the deadline covers its `result_len` bytes, not
    /// just the delta's. `expected_hash`, when given, is the content hash the result must have
    /// (`ContentMismatch` otherwise). Always keyed: a `Bytes` body is retried on transient
    /// failures and a retry of a committed write gets its answer; a streamed body is sent
    /// once. `VersionConflict` once the file is no longer at `if_match`.
    pub async fn patch(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        result_len: u64,
        if_match: &ETag,
        expected_hash: Option<ContentHash>,
        key: Uuid,
    ) -> Result<EntryMeta> {
        let delta = Delta {
            body,
            result_len,
            if_match,
            expected_hash,
            key,
        };
        self.patch_to(&file_url(path), delta).await
    }

    /// `patch`, answering the written file's manifest beside its entry (`?manifest`).
    pub async fn patch_with_manifest(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        result_len: u64,
        if_match: &ETag,
        expected_hash: Option<ContentHash>,
        key: Uuid,
    ) -> Result<WrittenWithManifest> {
        let delta = Delta {
            body,
            result_len,
            if_match,
            expected_hash,
            key,
        };
        self.patch_to(&manifest_url(path), delta).await
    }

    async fn patch_to<T: DeserializeOwned>(&self, url: &str, delta: Delta<'_>) -> Result<T> {
        let Delta {
            body,
            result_len,
            if_match,
            expected_hash,
            key,
        } = delta;
        let mut builder = self
            .request(Method::PATCH, url)
            .header(reqwest::header::IF_MATCH, if_match.as_str())
            .idempotent(Some(key))
            .body(body);
        if let Some(hash) = expected_hash {
            builder = builder.header(CONTENT_HASH_HEADER, hash.to_hex());
        }
        let call = Call::upload(Retry::Yes, Some(result_len));
        self.json(builder, call).await
    }

    /// The manifest of the version `if_match` names: its chunks in order, or none for a file
    /// within the inline limit. `VersionConflict` once the file changed.
    pub async fn manifest(&self, path: &FsPath, if_match: &ETag) -> Result<Manifest> {
        let builder = self
            .request(Method::GET, &manifest_url(path))
            .header(reqwest::header::IF_MATCH, if_match.as_str());
        self.json(builder, Call::stall(Retry::Yes)).await
    }

    /// Copies the file at `source` to `dest` by reference, with no body: the server copies the
    /// source's manifest, or its inline content, and answers the entry and manifest of `dest`.
    /// `opts.condition` guards `dest`; `source_if_match` guards the source
    /// (`VersionConflict` once it changed). `NotFound` when the source is missing or not
    /// readable. Retried on transient failures only with `opts.idempotency_key`.
    pub async fn copy(
        &self,
        source: &FsPath,
        source_if_match: Option<&ETag>,
        dest: &FsPath,
        opts: &WriteOptions,
    ) -> Result<WrittenWithManifest> {
        let mut builder = opts.apply(
            self.request(Method::PUT, &manifest_url(dest))
                .header(COPY_SOURCE_HEADER, copy_source_value(source)),
        );
        if let Some(tag) = source_if_match {
            builder = builder.header(COPY_SOURCE_IF_MATCH_HEADER, tag.as_str());
        }
        self.json(builder, Call::metadata(opts.retry())).await
    }

    /// Deletes the file under `opts.condition`. Retried on transient failures only with
    /// `opts.idempotency_key`; `VersionConflict` when the condition fails.
    pub async fn delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()> {
        let builder = opts.apply(self.request(Method::DELETE, &file_url(path)));
        self.send(builder, Call::metadata(opts.retry())).await?;
        Ok(())
    }

    /// Deletes the file whatever its version. Sent once.
    pub async fn delete(&self, path: &FsPath) -> Result<()> {
        self.delete_with(path, &WriteOptions::default()).await
    }

    /// A streamed read of the file: returns at the headers; read the body with
    /// `Download::chunk` or `Download::bytes`, each chunk within the stall timeout. Not
    /// retried once returned.
    pub async fn read_response(&self, path: &FsPath) -> Result<Download> {
        self.stream_from(&file_url(path)).await
    }

    async fn stream_from(&self, url: &str) -> Result<Download> {
        let builder = self.request(Method::GET, url);
        let response = self
            .attempts(builder, Call::stall(Retry::Yes), |response| async move {
                Ok(response)
            })
            .await?;
        Ok(Download {
            response: self.checked(response).await?,
            stall_timeout: self.stall_timeout(),
        })
    }

    /// The whole file. Read inside the retry boundary: a body cut off mid-way is retried.
    pub async fn read(&self, path: &FsPath) -> Result<Bytes> {
        let builder = self.request(Method::GET, &file_url(path));
        Ok(self.send(builder, Call::stall(Retry::Yes)).await?.body)
    }

    /// The whole file unless `if_none_match` still names its current version. With `if_match`,
    /// only the version it names: `412` (`VersionConflict`) once the file changed.
    pub async fn get_if_changed(
        &self,
        path: &FsPath,
        if_none_match: Option<&ETag>,
        if_match: Option<&ETag>,
    ) -> Result<Fetched> {
        let mut builder = self.request(Method::GET, &file_url(path));
        if let Some(tag) = if_none_match {
            builder = builder.header(reqwest::header::IF_NONE_MATCH, tag.as_str());
        }
        if let Some(tag) = if_match {
            builder = builder.header(reqwest::header::IF_MATCH, tag.as_str());
        }
        // Buffered: a body cut off mid-way is retried.
        let answer = self
            .send_unchecked(builder, Call::stall(Retry::Yes))
            .await?;
        if answer.status == StatusCode::NOT_MODIFIED {
            return Ok(Fetched::NotModified);
        }
        let answer = answer.checked()?;
        let etag = answer
            .headers
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(ETag::from)
            .ok_or(ClientError::MissingHeader("ETag"))?;
        Ok(Fetched::Content {
            bytes: answer.body,
            etag,
        })
    }

    /// Bytes `range` of the version `if_match` names; `412` (`VersionConflict`) once the file
    /// changed. A range past the end returns the bytes that exist, possibly none; one starting at
    /// or past the end downloads the whole body to return an empty slice, so callers clamp to the
    /// size they know.
    pub async fn read_range(
        &self,
        path: &FsPath,
        range: Range<u64>,
        if_match: &ETag,
    ) -> Result<Bytes> {
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        let builder = self
            .request(Method::GET, &file_url(path))
            .header(reqwest::header::RANGE, range_header(&range))
            .header(reqwest::header::IF_MATCH, if_match.as_str());
        let answer = self.send(builder, Call::stall(Retry::Yes)).await?;
        let partial = answer.status == StatusCode::PARTIAL_CONTENT;
        let bytes = answer.body;
        if partial {
            return Ok(bytes);
        }
        // The server answers a range it cannot satisfy with the whole body.
        let length = bytes.len() as u64;
        let start = usize::try_from(range.start.min(length)).unwrap_or(usize::MAX);
        let end = usize::try_from(range.end.min(length)).unwrap_or(usize::MAX);
        Ok(bytes.slice(start..end))
    }

    /// Replaces `request.old` with `request.new` in the file. An edit is not idempotent, so it
    /// is sent again only when the server says it did not start. The server may hold it until
    /// a slot frees, so it waits up to `queued_timeout`. `VersionConflict` when `if_version`
    /// no longer matches.
    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::EDIT).json(request);
        self.json(builder, Call::queued(Retry::NotStarted)).await
    }
}

/// A delta write's request, apart from where it goes.
struct Delta<'a> {
    body: reqwest::Body,
    result_len: u64,
    if_match: &'a ETag,
    expected_hash: Option<ContentHash>,
    key: Uuid,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_header_names_the_last_byte_inclusively() {
        assert_eq!(range_header(&(0..10)), "bytes=0-9");
    }

    #[test]
    fn the_manifest_url_adds_the_flag_to_the_encoded_path() {
        let path = FsPath::parse("/a b/c.bin").unwrap();
        assert_eq!(manifest_url(&path), "/v1/files/a%20b/c.bin?manifest");
    }

    #[test]
    fn the_copy_source_is_encoded_as_in_a_file_url() {
        let path = FsPath::parse("/a b/c%.bin").unwrap();
        assert_eq!(copy_source_value(&path), "/a%20b/c%25.bin");
    }
}
