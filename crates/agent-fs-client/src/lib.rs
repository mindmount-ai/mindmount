//! HTTP client for agent-fs. Paths are percent-encoded once, per segment, from the
//! unencoded `FsPath`; errors are the server's JSON `ApiError` body.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use agent_fs_proto::api::{
    ChangesResponse, EditRequest, GlobRequest, GlobResponse, GrepLine, GrepRequest, MoveRequest,
    MoveResponse, ReadBatchItem, ReadBatchLine, ReadBatchRequest, WriteBatchItem,
    WriteBatchRequest, WriteBatchResponse,
};
use agent_fs_proto::error::{ApiError, ErrorCode};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse};
use bytes::Bytes;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;

/// Re-exported so callers can build streaming request bodies without their own reqwest dependency.
pub use reqwest;
pub use uuid::Uuid;

const TENANT_HEADER: &str = "x-agent-fs-tenant";
const PRINCIPAL_HEADER: &str = "x-agent-fs-principal";
const GROUPS_HEADER: &str = "x-agent-fs-groups";
const SCOPE_HEADER: &str = "x-agent-fs-scope";

const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
const ANY_ETAG: &str = "*";

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(10);
/// An upload of known length may take `request_timeout` plus its length at this rate.
const DEFAULT_MIN_UPLOAD_BYTES_PER_SEC: u64 = 1024 * 1024;
const DEFAULT_RETRY_ATTEMPTS: u32 = 3;
const DEFAULT_RETRY_DELAYS_MS: [u64; 3] = [100, 400, 1_600];

/// How often, and after which pauses, a retryable request is sent again.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Total attempts, the first one included.
    pub attempts: u32,
    /// The pause before each retry; the last one repeats.
    pub delays: Vec<Duration>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_RETRY_ATTEMPTS,
            delays: DEFAULT_RETRY_DELAYS_MS
                .iter()
                .map(|ms| Duration::from_millis(*ms))
                .collect(),
        }
    }
}

impl RetryPolicy {
    /// The pause before retry number `retry` (1 for the first retry).
    fn delay_before(&self, retry: u32) -> Duration {
        let index = usize::try_from(retry.saturating_sub(1)).unwrap_or(usize::MAX);
        self.delays
            .get(index)
            .or(self.delays.last())
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Total deadline of a metadata call (stat, list, delete, move).
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
    /// A response that delivers no bytes for this long fails.
    pub stall_timeout: Duration,
    /// Sets an upload's deadline: `request_timeout` plus its length at this rate.
    pub min_upload_bytes_per_sec: u64,
    pub retry: RetryPolicy,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            min_upload_bytes_per_sec: DEFAULT_MIN_UPLOAD_BYTES_PER_SEC,
            retry: RetryPolicy::default(),
        }
    }
}

#[derive(Clone)]
pub enum Auth {
    Bearer(String),
    /// A JWT read from this file: again when the file changes, and after a `401`.
    TokenFile(PathBuf),
    /// Open mode (`AGENT_FS_AUTH_MODE=none`). Without a principal the server treats the caller as root.
    Open {
        tenant: String,
        principal: Option<String>,
        groups: Vec<String>,
        scope: Option<String>,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::TokenFile(path) => f.debug_tuple("TokenFile").field(path).finish(),
            Self::Open {
                tenant,
                principal,
                groups,
                scope,
            } => f
                .debug_struct("Open")
                .field("tenant", tenant)
                .field("principal", principal)
                .field("groups", groups)
                .field("scope", scope)
                .finish(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("agent-fs returned {status}: {}", error.as_ref().map_or("(no error body)", |e| e.message.as_str()))]
    Api {
        status: u16,
        error: Option<ApiError>,
    },
    #[error("request timed out")]
    Timeout,
    #[error(transparent)]
    Http(reqwest::Error),
    /// A line of a streamed (NDJSON) response that is not the expected JSON.
    #[error("malformed NDJSON line: {0}")]
    Decode(#[source] serde_json::Error),
    #[error("cannot read the token file: {0}")]
    TokenFile(#[source] std::io::Error),
    #[error("the token file does not hold a valid header value")]
    InvalidToken,
    #[error("the response has no {0} header")]
    MissingHeader(&'static str),
}

impl From<reqwest::Error> for ClientError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Http(error)
        }
    }
}

impl ClientError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Api {
                error: Some(error), ..
            } => Some(error.code),
            _ => None,
        }
    }

    /// The HTTP status of a server error response.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// A conditional read's outcome.
#[derive(Debug)]
pub enum Fetched {
    /// The client's copy (its `If-None-Match` tag) is current.
    NotModified,
    Content {
        bytes: Bytes,
        etag: String,
    },
}

/// One page of a subtree read, in path order.
#[derive(Debug, Clone)]
pub struct ReadBatchPrefixRequest {
    pub prefix: FsPath,
    /// `next_cursor` of the previous page; `None` starts at the beginning.
    pub cursor: Option<String>,
    /// Inline content larger than this is left out; `0` returns metadata only.
    pub inline_max_bytes: u64,
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ReadBatchPage {
    pub items: Vec<ReadBatchItem>,
    /// `None` once the subtree is complete.
    pub next_cursor: Option<String>,
}

/// Whether a request should be sent again after a transient failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Yes,
    No,
}

/// The precondition a write carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WriteCondition {
    #[default]
    None,
    /// The file must still be at this ETag.
    IfMatch(String),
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
}

impl WriteOptions {
    /// A write is sent again only with a key: a condition alone would turn a lost success into
    /// a false `412` or `404` on the retry.
    fn retry(&self) -> Retry {
        if self.idempotency_key.is_some() {
            Retry::Yes
        } else {
            Retry::No
        }
    }

    fn apply(&self, mut builder: RequestBuilder) -> RequestBuilder {
        builder = match &self.condition {
            WriteCondition::None => builder,
            WriteCondition::IfMatch(tag) => builder.header(reqwest::header::IF_MATCH, tag),
            WriteCondition::IfAbsent => builder.header(reqwest::header::IF_NONE_MATCH, ANY_ETAG),
        };
        if let Some(key) = self.idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY_HEADER, key.to_string());
        }
        if let Some(media_type) = &self.media_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, media_type);
        }
        if let Some(length) = self.content_length {
            builder = builder.header(reqwest::header::CONTENT_LENGTH, length);
        }
        builder
    }
}

/// The token last read from an `Auth::TokenFile`, and the file time it was read at.
#[derive(Default)]
struct CachedToken {
    token: String,
    modified: Option<SystemTime>,
}

struct TokenFile {
    path: PathBuf,
    cached: Mutex<CachedToken>,
}

impl std::fmt::Debug for TokenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenFile")
            .field("path", &self.path)
            .finish()
    }
}

impl TokenFile {
    /// The current token: read again when the file changed, or always when `force`. The file
    /// is a few hundred bytes, so the blocking read stays short.
    fn current(&self, force: bool) -> Result<String> {
        let modified = std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .map_err(ClientError::TokenFile)?;
        let mut cached = self.cached.lock().expect("token cache lock");
        if force || cached.modified != Some(modified) {
            let token = std::fs::read_to_string(&self.path).map_err(ClientError::TokenFile)?;
            *cached = CachedToken {
                token: token.trim().to_owned(),
                modified: Some(modified),
            };
        }
        Ok(cached.token.clone())
    }
}

/// A whole response, read inside the attempt that produced it.
struct Buffered {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Buffered {
    fn checked(self) -> Result<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        Err(ClientError::Api {
            status: self.status.as_u16(),
            error: serde_json::from_slice(&self.body).ok(),
        })
    }
}

/// What one attempt produced, as far as retrying is concerned.
trait Answer {
    fn status(&self) -> StatusCode;
}

impl Answer for Response {
    fn status(&self) -> StatusCode {
        Response::status(self)
    }
}

impl Answer for Buffered {
    fn status(&self) -> StatusCode {
        self.status
    }
}

fn is_transient<T: Answer>(outcome: &Result<T>) -> bool {
    match outcome {
        Ok(answer) => answer.status().is_server_error(),
        // Refused or reset, timed out (headers late or a body that stalled), or a body cut
        // off after the headers.
        Err(ClientError::Timeout) => true,
        Err(ClientError::Http(error)) => {
            error.is_connect() || error.is_request() || error.is_body() || error.is_decode()
        }
        Err(_) => false,
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    auth: Auth,
    token_file: Option<Arc<TokenFile>>,
    config: ClientConfig,
}

impl Client {
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Self {
        Self::with_config(base_url, auth, ClientConfig::default())
    }

    pub fn with_config(base_url: impl Into<String>, auth: Auth, config: ClientConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .build()
            .expect("the HTTP client builds with default TLS settings");
        let token_file = match &auth {
            Auth::TokenFile(path) => Some(Arc::new(TokenFile {
                path: path.clone(),
                cached: Mutex::new(CachedToken::default()),
            })),
            _ => None,
        };
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            auth,
            token_file,
            config,
        }
    }

    fn request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        let builder = self
            .http
            .request(method, format!("{}{}", self.base_url, path_and_query));
        match &self.auth {
            Auth::Bearer(token) => builder.bearer_auth(token),
            // `send` sets the header, so that every attempt carries the current token.
            Auth::TokenFile(_) => builder,
            Auth::Open {
                tenant,
                principal,
                groups,
                scope,
            } => {
                let mut builder = builder.header(TENANT_HEADER, tenant);
                if let Some(principal) = principal {
                    builder = builder.header(PRINCIPAL_HEADER, principal);
                }
                if !groups.is_empty() {
                    builder = builder.header(GROUPS_HEADER, groups.join(","));
                }
                if let Some(scope) = scope {
                    builder = builder.header(SCOPE_HEADER, scope);
                }
                builder
            }
        }
    }

    /// A request for a metadata call, bounded by `request_timeout`.
    fn metadata_request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        self.request(method, path_and_query)
            .timeout(self.config.request_timeout)
    }

    /// The deadline for an upload of `length` bytes; none when the length is unknown.
    fn upload_timeout(&self, length: Option<u64>) -> Option<Duration> {
        let rate = self.config.min_upload_bytes_per_sec.max(1);
        length.map(|length| self.config.request_timeout + Duration::from_secs(length / rate))
    }

    /// Sends `builder` and reads the whole response inside each attempt: a connection that
    /// drops or stalls after the headers is retried like one that failed before them. A
    /// retried write is the same request, with the same `Idempotency-Key`.
    async fn send_buffered(&self, builder: RequestBuilder, retry: Retry) -> Result<Buffered> {
        self.send_buffered_within(builder, retry, None).await
    }

    /// Like `send_buffered`, and the headers must also arrive within `header_deadline`.
    async fn send_buffered_within(
        &self,
        builder: RequestBuilder,
        retry: Retry,
        header_deadline: Option<Duration>,
    ) -> Result<Buffered> {
        let stall_timeout = self.config.stall_timeout;
        self.attempts(
            builder,
            retry,
            header_deadline,
            |response: Response| async move {
                let status = response.status();
                let headers = response.headers().clone();
                let body = read_body(response, stall_timeout).await?;
                Ok(Buffered {
                    status,
                    headers,
                    body,
                })
            },
        )
        .await
    }

    /// Returns once the headers arrive; the body stream is the caller's and is not retried.
    /// Only for `read_response`.
    async fn send(
        &self,
        builder: RequestBuilder,
        retry: Retry,
        header_deadline: Option<Duration>,
    ) -> Result<Response> {
        self.attempts(
            builder,
            retry,
            header_deadline,
            |response: Response| async move { Ok(response) },
        )
        .await
    }

    /// The attempt loop: `finish` turns a response into the caller's answer within the
    /// attempt, so its failures are retried too. Retries transient failures when `retry`
    /// allows and the body can be sent again, and reads the token file again once after a
    /// `401`.
    async fn attempts<T, F, Fut>(
        &self,
        builder: RequestBuilder,
        retry: Retry,
        header_deadline: Option<Duration>,
        finish: F,
    ) -> Result<T>
    where
        T: Answer,
        F: Fn(Response) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut pending = Some(builder.build()?);
        let replayable = pending
            .as_ref()
            .is_some_and(|request| request.try_clone().is_some());
        let attempts = match (retry, replayable) {
            (Retry::Yes, true) => self.config.retry.attempts.max(1),
            _ => 1,
        };
        let mut attempt = 1;
        let mut reloaded_token = false;
        let mut force_reload = false;
        loop {
            let mut request = match (replayable, pending.as_ref()) {
                (true, Some(original)) => original.try_clone().expect("checked as replayable"),
                // A body that cannot be cloned is sent exactly once.
                _ => pending.take().expect("a one-shot request is sent once"),
            };
            if let Some(file) = &self.token_file {
                let token = file.current(force_reload)?;
                let value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| ClientError::InvalidToken)?;
                request.headers_mut().insert(AUTHORIZATION, value);
            }
            force_reload = false;
            let outcome = match self.execute(request, header_deadline).await {
                Ok(response)
                    if response.status() == StatusCode::UNAUTHORIZED
                        && self.token_file.is_some()
                        && replayable
                        && !reloaded_token =>
                {
                    reloaded_token = true;
                    force_reload = true;
                    continue;
                }
                Ok(response) => finish(response).await,
                Err(error) => Err(error),
            };
            if attempt < attempts && is_transient(&outcome) {
                tokio::time::sleep(self.config.retry.delay_before(attempt)).await;
                attempt += 1;
                continue;
            }
            return outcome;
        }
    }

    /// Sends one request and returns at the response headers, which must arrive within
    /// `header_deadline` when given.
    async fn execute(
        &self,
        request: reqwest::Request,
        header_deadline: Option<Duration>,
    ) -> Result<Response> {
        let sent = self.http.execute(request);
        match header_deadline {
            Some(deadline) => tokio::time::timeout(deadline, sent)
                .await
                .map_err(|_| ClientError::Timeout)?,
            None => sent.await,
        }
        .map_err(ClientError::from)
    }

    async fn checked(response: Response) -> Result<Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        Err(ClientError::Api {
            status,
            error: response.json().await.ok(),
        })
    }

    async fn json<T: DeserializeOwned>(&self, builder: RequestBuilder, retry: Retry) -> Result<T> {
        let answer = self.send_buffered(builder, retry).await?.checked()?;
        serde_json::from_slice(&answer.body).map_err(ClientError::Decode)
    }

    /// One value per line of the whole response; the headers must arrive within
    /// `header_deadline` when given.
    async fn ndjson<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        retry: Retry,
        header_deadline: Option<Duration>,
    ) -> Result<Vec<T>> {
        let answer = self
            .send_buffered_within(builder, retry, header_deadline)
            .await?
            .checked()?;
        parse_ndjson(&String::from_utf8_lossy(&answer.body))
    }

    fn file_url(path: &FsPath) -> String {
        format!("/v1/files/{}", path.to_url_tail())
    }

    /// Uploads `body`; pass `Body::wrap_stream` to upload without buffering the file.
    pub async fn put(
        &self,
        path: &FsPath,
        body: impl Into<reqwest::Body>,
        content_type: Option<&str>,
    ) -> Result<EntryMeta> {
        let body: reqwest::Body = body.into();
        let length = body.as_bytes().map(|bytes| bytes.len() as u64);
        let mut builder = self.request(Method::PUT, &Self::file_url(path)).body(body);
        if let Some(content_type) = content_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        if let Some(timeout) = self.upload_timeout(length) {
            builder = builder.timeout(timeout);
        }
        self.json(builder, Retry::No).await
    }

    /// Uploads `body` under `opts`. A streamed body (`Body::wrap_stream`) is sent once; a
    /// `Bytes` body is retried when the write is conditional or keyed.
    pub async fn put_with(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        opts: &WriteOptions,
    ) -> Result<EntryMeta> {
        let length = opts
            .content_length
            .or_else(|| body.as_bytes().map(|bytes| bytes.len() as u64));
        let mut builder = opts.apply(self.request(Method::PUT, &Self::file_url(path)).body(body));
        if let Some(timeout) = self.upload_timeout(length) {
            builder = builder.timeout(timeout);
        }
        self.json(builder, opts.retry()).await
    }

    /// Adds `bytes` to the end of the version `if_match` names, a file of `base_size` bytes.
    /// The server rewrites the whole file, so the deadline covers `base_size + bytes.len()`,
    /// not just the new bytes.
    pub async fn append(
        &self,
        path: &FsPath,
        bytes: Bytes,
        base_size: u64,
        if_match: &str,
        idempotency_key: Uuid,
    ) -> Result<EntryMeta> {
        let resulting_size = base_size.saturating_add(bytes.len() as u64);
        let mut builder = self
            .request(Method::POST, &format!("{}?append", Self::file_url(path)))
            .header(reqwest::header::IF_MATCH, if_match)
            .header(IDEMPOTENCY_KEY_HEADER, idempotency_key.to_string())
            .body(bytes);
        if let Some(timeout) = self.upload_timeout(Some(resulting_size)) {
            builder = builder.timeout(timeout);
        }
        self.json(builder, Retry::Yes).await
    }

    pub async fn delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()> {
        let builder = opts.apply(self.metadata_request(Method::DELETE, &Self::file_url(path)));
        self.send_buffered(builder, opts.retry()).await?.checked()?;
        Ok(())
    }

    /// Retried only with a key: a keyless retry of a move that succeeded would answer `404` or
    /// `409`.
    pub async fn move_with(
        &self,
        request: &MoveRequest,
        idempotency_key: Option<Uuid>,
    ) -> Result<MoveResponse> {
        let mut builder = self
            .metadata_request(Method::POST, "/v1/move")
            .json(request);
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY_HEADER, key.to_string());
        }
        let retry = if idempotency_key.is_some() {
            Retry::Yes
        } else {
            Retry::No
        };
        self.json(builder, retry).await
    }

    /// The checked response, for streaming a file with `bytes_stream()`.
    pub async fn read_response(&self, path: &FsPath) -> Result<Response> {
        Self::checked(
            self.send(
                self.request(Method::GET, &Self::file_url(path)),
                Retry::Yes,
                Some(self.config.stall_timeout),
            )
            .await?,
        )
        .await
    }

    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        let builder = self
            .metadata_request(Method::GET, "/v1/stat")
            .query(&[("path", path.as_str())]);
        self.json(builder, Retry::Yes).await
    }

    pub async fn list(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let mut query = vec![("path", path.as_str().to_owned())];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let builder = self.metadata_request(Method::GET, "/v1/list").query(&query);
        self.json(builder, Retry::Yes).await
    }

    pub async fn delete(&self, path: &FsPath) -> Result<()> {
        let builder = self.metadata_request(Method::DELETE, &Self::file_url(path));
        self.send_buffered(builder, Retry::No).await?.checked()?;
        Ok(())
    }

    /// The whole file. Read inside the retry boundary: a body cut off mid-way is retried.
    pub async fn read(&self, path: &FsPath) -> Result<Bytes> {
        let builder = self.request(Method::GET, &Self::file_url(path));
        Ok(self
            .send_buffered_within(builder, Retry::Yes, Some(self.config.stall_timeout))
            .await?
            .checked()?
            .body)
    }

    /// The whole file unless `if_none_match` still names its current version.
    pub async fn get_if_changed(
        &self,
        path: &FsPath,
        if_none_match: Option<&str>,
    ) -> Result<Fetched> {
        let mut builder = self.request(Method::GET, &Self::file_url(path));
        if let Some(tag) = if_none_match {
            builder = builder.header(reqwest::header::IF_NONE_MATCH, tag);
        }
        // Buffered: a body cut off mid-way is retried.
        let answer = self
            .send_buffered_within(builder, Retry::Yes, Some(self.config.stall_timeout))
            .await?;
        if answer.status == StatusCode::NOT_MODIFIED {
            return Ok(Fetched::NotModified);
        }
        let answer = answer.checked()?;
        let etag = answer
            .headers
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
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
        range: std::ops::Range<u64>,
        if_match: &str,
    ) -> Result<Bytes> {
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        let builder = self
            .request(Method::GET, &Self::file_url(path))
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", range.start, range.end - 1),
            )
            .header(reqwest::header::IF_MATCH, if_match);
        let answer = self
            .send_buffered_within(builder, Retry::Yes, Some(self.config.stall_timeout))
            .await?
            .checked()?;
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

    pub async fn move_path(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
    ) -> Result<MoveResponse> {
        let body = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match: None,
        };
        let builder = self.metadata_request(Method::POST, "/v1/move").json(&body);
        self.json(builder, Retry::No).await
    }

    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta> {
        self.json(
            self.metadata_request(Method::POST, "/v1/edit")
                .json(request),
            Retry::No,
        )
        .await
    }

    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        self.json(
            self.metadata_request(Method::POST, "/v1/glob")
                .json(request),
            Retry::Yes,
        )
        .await
    }

    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        self.ndjson(
            self.request(Method::POST, "/v1/grep").json(request),
            Retry::Yes,
            Some(self.config.stall_timeout),
        )
        .await
    }

    /// One page of files, links and readable anchors under `request.prefix`. A page that
    /// cannot hold even one entry within `max_bytes` fails with `413`.
    pub async fn read_batch_page(&self, request: &ReadBatchPrefixRequest) -> Result<ReadBatchPage> {
        let body = ReadBatchRequest {
            paths: None,
            prefix: Some(request.prefix.clone()),
            max_bytes: request
                .max_bytes
                .map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX)),
            cursor: request.cursor.clone(),
            inline_max_bytes: Some(request.inline_max_bytes),
            include_links_and_anchors: true,
        };
        let builder = self.request(Method::POST, "/v1/read-batch").json(&body);
        let lines: Vec<ReadBatchLine> = self
            .ndjson(builder, Retry::Yes, Some(self.config.stall_timeout))
            .await?;
        let mut page = ReadBatchPage {
            items: Vec::new(),
            next_cursor: None,
        };
        for line in lines {
            match line {
                ReadBatchLine::Item(item) => page.items.push(*item),
                ReadBatchLine::Summary(summary) => page.next_cursor = summary.next_cursor,
            }
        }
        Ok(page)
    }

    /// Every entry of a folder, following `next_cursor` page by page.
    pub async fn list_all(&self, path: &FsPath) -> Result<Vec<EntryMeta>> {
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self.list(path, cursor.as_deref(), None).await?;
            entries.extend(page.entries);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    pub async fn changes(
        &self,
        path: &FsPath,
        recursive: bool,
        limit: Option<usize>,
    ) -> Result<ChangesResponse> {
        let mut query = vec![
            ("path", path.as_str().to_owned()),
            ("recursive", recursive.to_string()),
        ];
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let builder = self
            .metadata_request(Method::GET, "/v1/changes")
            .query(&query);
        self.json(builder, Retry::Yes).await
    }

    pub async fn write_batch(&self, items: Vec<WriteBatchItem>) -> Result<WriteBatchResponse> {
        let builder = self
            .metadata_request(Method::POST, "/v1/write-batch")
            .json(&WriteBatchRequest { items });
        self.json(builder, Retry::No).await
    }
}

/// The whole body, where every chunk must arrive within `stall_timeout`.
async fn read_body(mut response: Response, stall_timeout: Duration) -> Result<Bytes> {
    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout(stall_timeout, response.chunk())
        .await
        .map_err(|_| ClientError::Timeout)??
    {
        body.extend_from_slice(&chunk);
    }
    Ok(body.into())
}

/// One value per non-blank line.
fn parse_ndjson<T: DeserializeOwned>(text: &str) -> Result<Vec<T>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(ClientError::Decode))
        .collect()
}

#[cfg(test)]
mod tests {
    use agent_fs_proto::api::GrepLine;

    use super::*;

    #[test]
    fn a_malformed_ndjson_line_is_a_decode_error() {
        let parsed = parse_ndjson::<GrepLine>("{\"kind\":\n");
        assert!(matches!(parsed, Err(ClientError::Decode(_))), "{parsed:?}");
        let error = parsed.unwrap_err();
        assert!(
            error.to_string().contains("malformed NDJSON line"),
            "{error}"
        );
        assert_eq!(error.code(), None);
    }
}
