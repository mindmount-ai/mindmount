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
use agent_fs_proto::wire::routes;
use agent_fs_proto::wire::{
    ChangesQuery, GROUPS_HEADER, IDEMPOTENCY_KEY_HEADER, ListQuery, PRINCIPAL_HEADER, SCOPE_HEADER,
    StatQuery, TENANT_HEADER,
};
use bytes::Bytes;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;

/// Re-exported so callers can build streaming request bodies without their own reqwest dependency.
pub use reqwest;
pub use uuid::Uuid;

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
    /// The pause before each retry in turn: `delays`, then the last one forever.
    fn backoff(&self) -> impl Iterator<Item = Duration> + '_ {
        let last = self.delays.last().copied().unwrap_or_default();
        self.delays.iter().copied().chain(std::iter::repeat(last))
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

impl Retry {
    /// A write is sent again only with a key: a condition alone would turn a lost success into
    /// a false `412`, `404` or `409` on the retry.
    fn when_keyed(key: Option<Uuid>) -> Self {
        if key.is_some() { Self::Yes } else { Self::No }
    }
}

/// How long one attempt of a call may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deadline {
    /// The whole attempt within `request_timeout`.
    Metadata,
    /// The whole attempt within `request_timeout` plus `length` at the minimum upload rate;
    /// unbounded when the length is unknown.
    Upload { length: Option<u64> },
    /// The headers, and then each body chunk, within `stall_timeout`.
    Stall,
}

/// How an endpoint's request is sent: whether it is retried, and how long it may take.
#[derive(Debug, Clone, Copy)]
struct Call {
    retry: Retry,
    deadline: Deadline,
}

impl Call {
    fn metadata(retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Metadata,
        }
    }

    fn upload(length: Option<u64>, retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Upload { length },
        }
    }

    fn stall(retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Stall,
        }
    }
}

trait IdempotentExt {
    /// Names the operation with `key`, so that a retry after a lost response gets its result.
    fn idempotent(self, key: Option<Uuid>) -> Self;
}

impl IdempotentExt for RequestBuilder {
    fn idempotent(self, key: Option<Uuid>) -> Self {
        match key {
            Some(key) => self.header(IDEMPOTENCY_KEY_HEADER, key.to_string()),
            None => self,
        }
    }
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
    fn retry(&self) -> Retry {
        Retry::when_keyed(self.idempotency_key)
    }

    fn apply(&self, builder: RequestBuilder) -> RequestBuilder {
        let mut builder = match &self.condition {
            WriteCondition::None => builder,
            WriteCondition::IfMatch(tag) => builder.header(reqwest::header::IF_MATCH, tag),
            WriteCondition::IfAbsent => builder.header(reqwest::header::IF_NONE_MATCH, ANY_ETAG),
        }
        .idempotent(self.idempotency_key);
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

/// The token-file authentication of one call: every attempt carries the current token, and a
/// `401` reads the file again, once.
struct AuthState<'a> {
    token_file: Option<&'a TokenFile>,
    reloaded: bool,
    force_reload: bool,
}

impl<'a> AuthState<'a> {
    fn new(token_file: Option<&'a TokenFile>) -> Self {
        Self {
            token_file,
            reloaded: false,
            force_reload: false,
        }
    }

    /// Sets the token file's `Authorization` header on one attempt's request. `Client::request`
    /// already set any static credentials.
    fn apply(&mut self, request: &mut reqwest::Request) -> Result<()> {
        let Some(file) = self.token_file else {
            return Ok(());
        };
        let token = file.current(std::mem::take(&mut self.force_reload))?;
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| ClientError::InvalidToken)?;
        request.headers_mut().insert(AUTHORIZATION, value);
        Ok(())
    }

    /// Whether to send again after a `401`, with the token file read again: true at most once.
    fn reload_after_401(&mut self) -> bool {
        if self.token_file.is_none() || self.reloaded {
            return false;
        }
        self.reloaded = true;
        self.force_reload = true;
        true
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
            // `AuthState` sets the header, so that every attempt carries the current token.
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

    /// The total deadline `deadline` sets on each attempt, if any.
    fn total_timeout(&self, deadline: Deadline) -> Option<Duration> {
        match deadline {
            Deadline::Metadata => Some(self.config.request_timeout),
            Deadline::Upload { length } => {
                let rate = self.config.min_upload_bytes_per_sec.max(1);
                length
                    .map(|length| self.config.request_timeout + Duration::from_secs(length / rate))
            }
            Deadline::Stall => None,
        }
    }

    /// The deadline `deadline` sets for the response headers, if any.
    fn header_deadline(&self, deadline: Deadline) -> Option<Duration> {
        match deadline {
            Deadline::Stall => Some(self.config.stall_timeout),
            Deadline::Metadata | Deadline::Upload { .. } => None,
        }
    }

    /// Sends `builder` and reads the whole response inside each attempt: a connection that
    /// drops or stalls after the headers is retried like one that failed before them. A
    /// retried write is the same request, with the same `Idempotency-Key`.
    async fn send(&self, builder: RequestBuilder, call: Call) -> Result<Buffered> {
        let stall_timeout = self.config.stall_timeout;
        self.attempts(builder, call, |response: Response| async move {
            let status = response.status();
            let headers = response.headers().clone();
            let body = read_body(response, stall_timeout).await?;
            Ok(Buffered {
                status,
                headers,
                body,
            })
        })
        .await
    }

    /// The attempt loop: `finish` turns a response into the caller's answer within the
    /// attempt, so its failures are retried too. Retries transient failures when `call`
    /// allows and the body can be sent again, and reads the token file again once after a
    /// `401`.
    async fn attempts<T, F, Fut>(&self, builder: RequestBuilder, call: Call, finish: F) -> Result<T>
    where
        T: Answer,
        F: Fn(Response) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let builder = match self.total_timeout(call.deadline) {
            Some(timeout) => builder.timeout(timeout),
            None => builder,
        };
        let header_deadline = self.header_deadline(call.deadline);
        let mut pending = Some(builder.build()?);
        let replayable = pending
            .as_ref()
            .is_some_and(|request| request.try_clone().is_some());
        let retries = match (call.retry, replayable) {
            (Retry::Yes, true) => self.config.retry.attempts.saturating_sub(1),
            _ => 0,
        };
        let mut pauses = self
            .config
            .retry
            .backoff()
            .take(usize::try_from(retries).unwrap_or(usize::MAX));
        let mut auth = AuthState::new(self.token_file.as_deref());
        loop {
            let mut request = match (replayable, pending.as_ref()) {
                (true, Some(original)) => original.try_clone().expect("checked as replayable"),
                // A body that cannot be cloned is sent exactly once.
                _ => pending.take().expect("a one-shot request is sent once"),
            };
            auth.apply(&mut request)?;
            let outcome = match self.execute(request, header_deadline).await {
                Ok(response)
                    if response.status() == StatusCode::UNAUTHORIZED
                        && replayable
                        && auth.reload_after_401() =>
                {
                    continue;
                }
                Ok(response) => finish(response).await,
                Err(error) => Err(error),
            };
            if is_transient(&outcome)
                && let Some(pause) = pauses.next()
            {
                tokio::time::sleep(pause).await;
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

    async fn json<T: DeserializeOwned>(&self, builder: RequestBuilder, call: Call) -> Result<T> {
        let answer = self.send(builder, call).await?.checked()?;
        serde_json::from_slice(&answer.body).map_err(ClientError::Decode)
    }

    /// One value per line of the whole response.
    async fn ndjson<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        call: Call,
    ) -> Result<Vec<T>> {
        let answer = self.send(builder, call).await?.checked()?;
        parse_ndjson(&String::from_utf8_lossy(&answer.body))
    }

    fn file_url(path: &FsPath) -> String {
        format!("{}{}", routes::FILES_PREFIX, path.to_url_tail())
    }

    /// Uploads `body`; pass `Body::wrap_stream` to upload without buffering the file.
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
        let builder = opts.apply(self.request(Method::PUT, &Self::file_url(path)).body(body));
        self.json(builder, Call::upload(length, opts.retry())).await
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
        let idempotency_key = Some(idempotency_key);
        let builder = self
            .request(Method::POST, &format!("{}?append", Self::file_url(path)))
            .header(reqwest::header::IF_MATCH, if_match)
            .idempotent(idempotency_key)
            .body(bytes);
        let call = Call::upload(Some(resulting_size), Retry::when_keyed(idempotency_key));
        self.json(builder, call).await
    }

    pub async fn delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()> {
        let builder = opts.apply(self.request(Method::DELETE, &Self::file_url(path)));
        self.send(builder, Call::metadata(opts.retry()))
            .await?
            .checked()?;
        Ok(())
    }

    pub async fn move_with(
        &self,
        request: &MoveRequest,
        idempotency_key: Option<Uuid>,
    ) -> Result<MoveResponse> {
        let builder = self
            .request(Method::POST, routes::MOVE)
            .json(request)
            .idempotent(idempotency_key);
        let call = Call::metadata(Retry::when_keyed(idempotency_key));
        self.json(builder, call).await
    }

    /// The checked response, for streaming a file with `bytes_stream()`. Returns once the
    /// headers arrive; the body stream is the caller's and is not retried.
    pub async fn read_response(&self, path: &FsPath) -> Result<Response> {
        let builder = self.request(Method::GET, &Self::file_url(path));
        let response = self
            .attempts(builder, Call::stall(Retry::Yes), |response| async move {
                Ok(response)
            })
            .await?;
        Self::checked(response).await
    }

    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        let builder = self.request(Method::GET, routes::STAT).query(&StatQuery {
            path: path.as_str().to_owned(),
        });
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn list(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let query = ListQuery {
            path: path.as_str().to_owned(),
            cursor: cursor.map(str::to_owned),
            limit,
        };
        let builder = self.request(Method::GET, routes::LIST).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn delete(&self, path: &FsPath) -> Result<()> {
        self.delete_with(path, &WriteOptions::default()).await
    }

    /// The whole file. Read inside the retry boundary: a body cut off mid-way is retried.
    pub async fn read(&self, path: &FsPath) -> Result<Bytes> {
        let builder = self.request(Method::GET, &Self::file_url(path));
        Ok(self
            .send(builder, Call::stall(Retry::Yes))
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
        let answer = self.send(builder, Call::stall(Retry::Yes)).await?;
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
            .send(builder, Call::stall(Retry::Yes))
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
        let request = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match: None,
        };
        self.move_with(&request, None).await
    }

    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::EDIT).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        let builder = self.request(Method::POST, routes::GLOB).json(request);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        let builder = self.request(Method::POST, routes::GREP).json(request);
        self.ndjson(builder, Call::stall(Retry::Yes)).await
    }

    /// One page, in path order, of a subtree read: `ReadBatchRequest::prefix` with
    /// `include_links_and_anchors`, continued by `cursor` (the previous page's `next_cursor`).
    /// A page that cannot hold even one entry within `max_bytes` fails with `413`.
    pub async fn read_batch_page(&self, request: &ReadBatchRequest) -> Result<ReadBatchPage> {
        let builder = self.request(Method::POST, routes::READ_BATCH).json(request);
        let lines: Vec<ReadBatchLine> = self.ndjson(builder, Call::stall(Retry::Yes)).await?;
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
        let query = ChangesQuery {
            path: path.as_str().to_owned(),
            recursive,
            since: None,
            until: None,
            actor: None,
            op: None,
            cursor: None,
            limit,
        };
        let builder = self.request(Method::GET, routes::CHANGES).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn write_batch(&self, items: Vec<WriteBatchItem>) -> Result<WriteBatchResponse> {
        let builder = self
            .request(Method::POST, routes::WRITE_BATCH)
            .json(&WriteBatchRequest { items });
        self.json(builder, Call::metadata(Retry::No)).await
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

    #[test]
    fn backoff_repeats_the_last_delay() {
        let policy = RetryPolicy {
            attempts: 5,
            delays: vec![Duration::from_millis(1), Duration::from_millis(2)],
        };
        let pauses: Vec<_> = policy.backoff().take(4).collect();
        assert_eq!(pauses, [1, 2, 2, 2].map(Duration::from_millis));
    }

    #[test]
    fn backoff_without_delays_does_not_pause() {
        let policy = RetryPolicy {
            attempts: 3,
            delays: Vec::new(),
        };
        let pauses: Vec<_> = policy.backoff().take(2).collect();
        assert_eq!(pauses, [Duration::ZERO; 2]);
    }
}
