use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use mindmount_proto::wire::{
    GROUPS_HEADER, IDEMPOTENCY_KEY_HEADER, NOT_STARTED_HEADER, PRINCIPAL_HEADER, TENANT_HEADER,
};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::auth::{Auth, AuthState, TokenFile};
use crate::config::{ClientConfig, RetryPolicy};
use crate::error::{ClientError, Result};

/// Each pause is scaled by a random factor from this up to 1 ("equal jitter"), so clients that
/// lost the server at the same moment do not retry in lockstep.
const MIN_JITTER_FACTOR: f64 = 0.5;
/// An `f64` holds this many bits exactly.
const UNIT_BITS: u32 = 53;
/// The longest `Retry-After` a not-started retry waits, so a server cannot hold the caller.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);

impl RetryPolicy {
    /// The pause before each retry in turn: the `schedule`, each pause jittered.
    fn backoff(&self) -> impl Iterator<Item = Duration> + '_ {
        self.schedule().map(|pause| jittered(pause, random_unit()))
    }

    /// `delays`, then the last one forever.
    fn schedule(&self) -> impl Iterator<Item = Duration> + '_ {
        let last = self.delays.last().copied().unwrap_or_default();
        self.delays.iter().copied().chain(std::iter::repeat(last))
    }
}

/// `pause` scaled by `MIN_JITTER_FACTOR` at `unit` 0, up to all of it as `unit` nears 1.
fn jittered(pause: Duration, unit: f64) -> Duration {
    pause.mul_f64(MIN_JITTER_FACTOR + (1.0 - MIN_JITTER_FACTOR) * unit)
}

/// A random number in [0, 1). The client has no RNG crate: a v4 UUID's random bits come from
/// the OS generator, and its low `UNIT_BITS` bits are all random (the version and variant
/// bits lie above them).
fn random_unit() -> f64 {
    let (_, low) = Uuid::new_v4().as_u64_pair();
    let random_bits = low & ((1 << UNIT_BITS) - 1);
    random_bits as f64 / (1_u64 << UNIT_BITS) as f64
}

/// Whether a request should be sent again after a transient failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    Yes,
    No,
    /// Only after a `503` that says the request did not start (`NOT_STARTED_HEADER`), then
    /// after at least its `Retry-After`: for a write that cannot carry a key, which any other
    /// failure may have applied.
    NotStarted,
}

impl Retry {
    /// A write is sent again only with a key: a condition alone would turn a lost success into
    /// a false `412`, `404` or `409` on the retry.
    pub(crate) fn when_keyed(key: Option<Uuid>) -> Self {
        if key.is_some() { Self::Yes } else { Self::No }
    }
}

/// How long one attempt of a call may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deadline {
    /// The whole attempt within `request_timeout`.
    Metadata,
    /// The whole attempt within `search_timeout`.
    Search,
    /// The whole attempt within `request_timeout` plus `length` at the minimum upload rate.
    /// When the length is unknown, unbounded while the body is still being sent; then the
    /// answer within `queued_timeout` (`Client::send_streamed_upload`).
    Upload { length: Option<u64> },
    /// The headers, and then each body chunk, within `stall_timeout`.
    Stall,
    /// The whole attempt within `queued_timeout`: the server may hold the request until a
    /// slot frees.
    Queued,
}

/// How an endpoint's request is sent: whether it is retried, and how long it may take.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Call {
    retry: Retry,
    deadline: Deadline,
}

impl Call {
    pub(crate) fn metadata(retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Metadata,
        }
    }

    pub(crate) fn search(retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Search,
        }
    }

    pub(crate) fn upload(retry: Retry, length: Option<u64>) -> Self {
        Self {
            retry,
            deadline: Deadline::Upload { length },
        }
    }

    pub(crate) fn stall(retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Stall,
        }
    }

    pub(crate) fn queued(retry: Retry) -> Self {
        Self {
            retry,
            deadline: Deadline::Queued,
        }
    }
}

pub(crate) trait IdempotentExt {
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

/// A whole response, read inside the attempt that produced it.
pub(crate) struct Buffered {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Buffered {
    pub(crate) fn checked(self) -> Result<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        Err(ClientError::from_response(self.status, &self.body))
    }
}

/// What one attempt produced, as far as retrying is concerned.
pub(crate) trait Answer {
    fn status(&self) -> StatusCode;
    fn headers(&self) -> &HeaderMap;
}

impl Answer for Response {
    fn status(&self) -> StatusCode {
        Response::status(self)
    }

    fn headers(&self) -> &HeaderMap {
        Response::headers(self)
    }
}

impl Answer for Buffered {
    fn status(&self) -> StatusCode {
        self.status
    }

    fn headers(&self) -> &HeaderMap {
        &self.headers
    }
}

/// Whether `retry` lets `outcome` be sent again.
fn may_retry<T: Answer>(retry: Retry, outcome: &Result<T>) -> bool {
    match retry {
        Retry::Yes => is_transient(outcome),
        Retry::NotStarted => is_not_started(outcome),
        Retry::No => false,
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

/// A `503` the server marked as sent before the request started. Any other failure, a
/// timeout included, may come after the request was applied.
fn is_not_started<T: Answer>(outcome: &Result<T>) -> bool {
    outcome.as_ref().is_ok_and(|answer| {
        answer.status() == StatusCode::SERVICE_UNAVAILABLE
            && answer
                .headers()
                .get(NOT_STARTED_HEADER)
                .is_some_and(|value| value == "true")
    })
}

/// The answer's `Retry-After` in whole seconds, up to `MAX_RETRY_AFTER`. An HTTP date or a
/// malformed value is ignored.
fn retry_after<T: Answer>(outcome: &Result<T>) -> Option<Duration> {
    let seconds: u64 = outcome
        .as_ref()
        .ok()?
        .headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER))
}

/// The mindmount HTTP client. Reads and searches are retried on transient failures (a refused or
/// dropped connection, a timeout, a `5xx`) as `ClientConfig::retry` allows. A write is retried
/// only when it carries an idempotency key and its body can be sent again: a streamed body is
/// sent once. A write without a key is sent once: after a lost success, its retry would answer
/// with a false `404`, `409` or `412`. The exceptions are `edit` and an unkeyed `batch`, sent
/// again when the server says the request did not start. A non-success status is
/// `ClientError::Api`, with the server's `ApiError` body when it sent one.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    auth: Auth,
    pub(crate) token_file: Option<Arc<TokenFile>>,
    pub(crate) config: ClientConfig,
}

impl Client {
    /// A client with the default `ClientConfig`.
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Result<Self> {
        Self::with_config(base_url, auth, ClientConfig::default())
    }

    /// A client with `config`'s deadlines and retry policy.
    pub fn with_config(
        base_url: impl Into<String>,
        auth: Auth,
        config: ClientConfig,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .build()
            .map_err(ClientError::Build)?;
        let token_file = match &auth {
            Auth::TokenFile(path) => Some(Arc::new(TokenFile::new(path.clone()))),
            _ => None,
        };
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            auth,
            token_file,
            config,
        })
    }

    pub(crate) fn request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        let builder = self
            .http
            .request(method, format!("{}{}", self.base_url, path_and_query));
        match &self.auth {
            Auth::Bearer(token) => builder.bearer_auth(token),
            // `AuthState` sets the header, so that every attempt carries the current token.
            Auth::TokenFile(_) => builder,
            Auth::Open(identity) => {
                let mut builder = builder.header(TENANT_HEADER, &identity.tenant);
                if let Some(principal) = &identity.principal {
                    builder = builder.header(PRINCIPAL_HEADER, &principal.name);
                    if !principal.groups.is_empty() {
                        builder = builder.header(GROUPS_HEADER, principal.groups.join(","));
                    }
                }
                builder
            }
        }
    }

    /// The total deadline `deadline` sets on each attempt, if any.
    fn total_timeout(&self, deadline: Deadline) -> Option<Duration> {
        match deadline {
            Deadline::Metadata => Some(self.config.request_timeout),
            Deadline::Search => Some(self.config.search_timeout),
            Deadline::Upload { length } => {
                let rate = self.config.min_upload_bytes_per_sec.max(1);
                length
                    .map(|length| self.config.request_timeout + Duration::from_secs(length / rate))
            }
            Deadline::Queued => Some(self.config.queued_timeout),
            Deadline::Stall => None,
        }
    }

    /// How long each chunk of a response body may take to arrive.
    pub(crate) fn stall_timeout(&self) -> Duration {
        self.config.stall_timeout
    }

    /// The deadline `deadline` sets for the response headers, if any.
    fn header_deadline(&self, deadline: Deadline) -> Option<Duration> {
        match deadline {
            Deadline::Stall => Some(self.config.stall_timeout),
            Deadline::Metadata | Deadline::Search | Deadline::Upload { .. } | Deadline::Queued => {
                None
            }
        }
    }

    /// `send_unchecked`, then a non-success status becomes the server's error. The status is
    /// checked after the attempts: inside them a `5xx` must stay an answer, the one status
    /// `is_transient` retries.
    pub(crate) async fn send(&self, builder: RequestBuilder, call: Call) -> Result<Buffered> {
        self.send_unchecked(builder, call).await?.checked()
    }

    /// Sends `builder` and reads the whole response inside each attempt: a connection that
    /// drops or stalls after the headers is retried like one that failed before them. A
    /// retried write is the same request, with the same `Idempotency-Key`. Returns any status,
    /// for a caller that expects a non-success one (`304`).
    pub(crate) async fn send_unchecked(
        &self,
        builder: RequestBuilder,
        call: Call,
    ) -> Result<Buffered> {
        let stall_timeout = self.config.stall_timeout;
        self.attempts(builder, call, |response| buffered(response, stall_timeout))
            .await
    }

    /// `send`, for a body that cannot be cloned but can be built again (a multipart form of
    /// `Bytes`): `build` gives a fresh request for each attempt, which otherwise follows the
    /// same retry rules as a body that can be cloned.
    pub(crate) async fn send_rebuilt(
        &self,
        build: impl Fn() -> RequestBuilder,
        call: Call,
    ) -> Result<Buffered> {
        let stall_timeout = self.config.stall_timeout;
        let next = || {
            self.with_deadline(build(), call.deadline)
                .build()
                .map_err(Into::into)
        };
        self.attempt_loop(next, true, call, |response| {
            buffered(response, stall_timeout)
        })
        .await?
        .checked()
    }

    /// `builder` with the total deadline `deadline` sets on each attempt, if any.
    fn with_deadline(&self, builder: RequestBuilder, deadline: Deadline) -> RequestBuilder {
        match self.total_timeout(deadline) {
            Some(timeout) => builder.timeout(timeout),
            None => builder,
        }
    }

    /// The attempt loop: `finish` turns a response into the caller's answer within the
    /// attempt, so its failures are retried too. Retries the failures `call.retry` names when
    /// the body can be sent again, and reads the token file again once after a
    /// `401`.
    pub(crate) async fn attempts<T, F, Fut>(
        &self,
        builder: RequestBuilder,
        call: Call,
        finish: F,
    ) -> Result<T>
    where
        T: Answer,
        F: Fn(Response) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let original = self.with_deadline(builder, call.deadline).build()?;
        if original.try_clone().is_some() {
            let next = || Ok(original.try_clone().expect("checked as replayable"));
            return self.attempt_loop(next, true, call, finish).await;
        }
        // A body that cannot be cloned is sent exactly once.
        let mut once = Some(original);
        let next = || Ok(once.take().expect("a one-shot request is sent once"));
        self.attempt_loop(next, false, call, finish).await
    }

    /// The attempts themselves: `next` gives each attempt's request, and `replayable` says
    /// whether it can give more than one.
    async fn attempt_loop<T, F, Fut>(
        &self,
        mut next: impl FnMut() -> Result<reqwest::Request>,
        replayable: bool,
        call: Call,
        finish: F,
    ) -> Result<T>
    where
        T: Answer,
        F: Fn(Response) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let header_deadline = self.header_deadline(call.deadline);
        let retries = match (call.retry, replayable) {
            (Retry::Yes | Retry::NotStarted, true) => self.config.retry.attempts.saturating_sub(1),
            _ => 0,
        };
        let mut pauses = self
            .config
            .retry
            .backoff()
            .take(usize::try_from(retries).unwrap_or(usize::MAX));
        let mut auth = AuthState::new(self.token_file.as_deref());
        loop {
            let mut request = next()?;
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
            if may_retry(call.retry, &outcome)
                && let Some(backoff) = pauses.next()
            {
                // Only a not-started retry waits for `Retry-After`: every other retry keeps
                // its backoff, which the mount's retry timing is built on.
                let pause = match call.retry {
                    Retry::NotStarted => backoff.max(retry_after(&outcome).unwrap_or_default()),
                    Retry::Yes | Retry::No => backoff,
                };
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

    /// `response` if it succeeded, else the server's error. The error body is read under the
    /// stall timeout, so a server that stalls in it cannot hold the caller; an unread body
    /// reports as none.
    pub(crate) async fn checked(&self, response: Response) -> Result<Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let body = read_body(response, self.config.stall_timeout)
            .await
            .unwrap_or_default();
        Err(ClientError::from_response(status, &body))
    }

    /// Sends an upload of unknown length once, with no deadline while its body is being sent
    /// (a slow pipe is not cut), and then requires the answer within `queued_timeout` of
    /// `ended`, the body's end: the server may hold the upload until an upload slot frees,
    /// but a server that never answers cannot hold the caller. The answer's body then arrives
    /// chunk by chunk within `stall_timeout`. Not retried, since the body cannot be sent again.
    pub(crate) async fn send_streamed_upload<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        ended: oneshot::Receiver<()>,
    ) -> Result<T> {
        let mut request = builder.build()?;
        AuthState::new(self.token_file.as_deref()).apply(&mut request)?;
        let answer_deadline = async {
            // A dropped sender also means the body is over.
            let _ = ended.await;
            tokio::time::sleep(self.config.queued_timeout).await;
        };
        let response = tokio::select! {
            response = self.http.execute(request) => response?,
            () = answer_deadline => return Err(ClientError::Timeout),
        };
        let status = response.status();
        let headers = response.headers().clone();
        let body = read_body(response, self.config.stall_timeout).await?;
        let answer = Buffered {
            status,
            headers,
            body,
        }
        .checked()?;
        serde_json::from_slice(&answer.body).map_err(decode_error::<T>)
    }

    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        call: Call,
    ) -> Result<T> {
        let answer = self.send(builder, call).await?;
        serde_json::from_slice(&answer.body).map_err(decode_error::<T>)
    }

    /// One value per line of the whole response.
    pub(crate) async fn ndjson<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        call: Call,
    ) -> Result<Vec<T>> {
        let answer = self.send(builder, call).await?;
        parse_ndjson(&String::from_utf8_lossy(&answer.body))
    }
}

/// `response` read whole, every chunk within `stall_timeout`.
async fn buffered(response: Response, stall_timeout: Duration) -> Result<Buffered> {
    let status = response.status();
    let headers = response.headers().clone();
    let body = read_body(response, stall_timeout).await?;
    Ok(Buffered {
        status,
        headers,
        body,
    })
}

/// The whole body, where every chunk must arrive within `stall_timeout`.
pub(crate) async fn read_body(mut response: Response, stall_timeout: Duration) -> Result<Bytes> {
    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout(stall_timeout, response.chunk())
        .await
        .map_err(|_| ClientError::Timeout)??
    {
        body.extend_from_slice(&chunk);
    }
    Ok(body.into())
}

/// A `Decode` error for a body read as `T`. The type is named without module paths, so the
/// message stays short and does not leak crate layout.
pub(crate) fn decode_error<T>(source: serde_json::Error) -> ClientError {
    ClientError::Decode {
        what: short_type_name(std::any::type_name::<T>()),
        source,
    }
}

/// `type_name` with the module path dropped from every type it names, generic arguments
/// included: `alloc::vec::Vec<mindmount_proto::api::GrepLine>` becomes `Vec<GrepLine>`.
fn short_type_name(full: &str) -> String {
    let is_path_char = |c: char| c.is_alphanumeric() || c == '_' || c == ':';
    let mut short = String::with_capacity(full.len());
    let mut rest = full;
    while !rest.is_empty() {
        let path_len = rest.find(|c| !is_path_char(c)).unwrap_or(rest.len());
        if path_len == 0 {
            let punctuation_len = rest.chars().next().map_or(0, char::len_utf8);
            short.push_str(&rest[..punctuation_len]);
            rest = &rest[punctuation_len..];
            continue;
        }
        let (path, tail) = rest.split_at(path_len);
        short.push_str(path.rsplit("::").next().unwrap_or(path));
        rest = tail;
    }
    short
}

/// One value per non-blank line.
fn parse_ndjson<T: DeserializeOwned>(text: &str) -> Result<Vec<T>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(decode_error::<T>))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mindmount_proto::api::GrepLine;

    use super::*;

    #[test]
    fn a_malformed_ndjson_line_is_a_decode_error_naming_the_type() {
        let parsed = parse_ndjson::<GrepLine>("{\"kind\":\n");
        assert!(
            matches!(parsed, Err(ClientError::Decode { .. })),
            "{parsed:?}"
        );
        let error = parsed.unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("cannot decode the response as GrepLine: "),
            "{error}"
        );
        assert_eq!(error.code(), None);
    }

    #[test]
    fn a_body_that_is_not_json_is_not_called_ndjson() {
        let decoded = serde_json::from_slice::<u32>(b"<html>").map_err(decode_error::<u32>);
        assert!(!decoded.unwrap_err().to_string().contains("NDJSON"));
    }

    #[test]
    fn a_type_name_loses_its_module_paths_inside_generics_too() {
        assert_eq!(
            short_type_name("mindmount_proto::api::EntryMeta"),
            "EntryMeta"
        );
        assert_eq!(
            short_type_name("alloc::vec::Vec<mindmount_proto::api::GrepLine>"),
            "Vec<GrepLine>"
        );
        assert_eq!(
            short_type_name("(u32, alloc::string::String)"),
            "(u32, String)"
        );
        assert_eq!(short_type_name("u32"), "u32");
    }

    /// Clients that failed at the same moment must not retry in lockstep: each pause is a
    /// random part, from half to all, of its delay.
    #[test]
    fn backoff_varies_between_runs() {
        let policy = RetryPolicy {
            attempts: 4,
            delays: vec![Duration::from_millis(100), Duration::from_millis(400)],
        };
        let delays = [100, 400, 400].map(Duration::from_millis);
        let runs: Vec<Vec<Duration>> = (0..20)
            .map(|_| policy.backoff().take(delays.len()).collect())
            .collect();
        for pauses in &runs {
            for (pause, delay) in pauses.iter().zip(delays) {
                assert!(
                    *pause >= delay / 2 && *pause <= delay,
                    "{pause:?} for a {delay:?} delay"
                );
            }
        }
        assert!(
            runs.iter().any(|pauses| *pauses != runs[0]),
            "every run paused the same: {:?}",
            runs[0]
        );
    }

    fn answer_with_retry_after(value: &str) -> Result<Buffered> {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, value.parse().unwrap());
        Ok(Buffered {
            status: StatusCode::SERVICE_UNAVAILABLE,
            headers,
            body: Bytes::new(),
        })
    }

    #[test]
    fn retry_after_takes_whole_seconds_up_to_the_cap() {
        let parsed = |value| retry_after(&answer_with_retry_after(value));
        assert_eq!(parsed("2"), Some(Duration::from_secs(2)));
        assert_eq!(parsed("3600"), Some(MAX_RETRY_AFTER));
        assert_eq!(parsed("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parsed("soon"), None);
    }

    #[test]
    fn the_schedule_repeats_the_last_delay() {
        let policy = RetryPolicy {
            attempts: 5,
            delays: vec![Duration::from_millis(1), Duration::from_millis(2)],
        };
        let pauses: Vec<_> = policy.schedule().take(4).collect();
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

    #[test]
    fn jitter_keeps_a_pause_between_half_and_all_of_it() {
        let pause = Duration::from_millis(400);
        let shortest = jittered(pause, 0.0);
        assert!(
            shortest.abs_diff(pause / 2) < Duration::from_micros(1),
            "{shortest:?}"
        );
        assert!(jittered(pause, 0.999_999) <= pause);
        for _ in 0..1_000 {
            let unit = random_unit();
            assert!((0.0..1.0).contains(&unit), "{unit}");
        }
    }

    /// The headers `request` puts on a request for `auth`, sorted by name. A token file's
    /// header is set per attempt by `AuthState`, not here.
    fn sent_headers(auth: Auth) -> Vec<(String, String)> {
        let request = Client::new("http://x", auth)
            .unwrap()
            .request(Method::GET, "/")
            .build()
            .unwrap();
        let mut headers: Vec<_> = request
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        headers
    }

    #[test]
    fn each_auth_mode_sends_its_headers() {
        let cases = [
            ("open as root", Auth::open("t"), vec![(TENANT_HEADER, "t")]),
            (
                "open as a principal in groups",
                Auth::open_as("t", "ann", &["a", "b"]),
                vec![
                    (GROUPS_HEADER, "a,b"),
                    (PRINCIPAL_HEADER, "ann"),
                    (TENANT_HEADER, "t"),
                ],
            ),
            (
                "bearer",
                Auth::Bearer("tok".into()),
                vec![("authorization", "Bearer tok")],
            ),
            (
                "token file",
                Auth::TokenFile(PathBuf::from("/no/such/token")),
                vec![],
            ),
        ];
        for (name, auth, expected) in cases {
            let expected: Vec<(String, String)> = expected
                .into_iter()
                .map(|(header, value)| (header.to_owned(), value.to_owned()))
                .collect();
            assert_eq!(sent_headers(auth), expected, "{name}");
        }
    }
}
