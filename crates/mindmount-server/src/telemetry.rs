use std::sync::OnceLock;
use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

use crate::store::ids::TenantId;

const REQUESTS_TOTAL: &str = "mindmount_http_requests_total";
const REQUEST_DURATION: &str = "mindmount_http_request_duration_seconds";
const OBJECT_DELETE_FAILURES: &str = "mindmount_object_delete_failures_total";
const OBJECT_BYTES_WRITTEN: &str = "mindmount_object_bytes_written_total";
const OBJECT_REQUESTS: &str = "mindmount_object_requests_total";
const HISTORY_VERSIONS: &str = "mindmount_history_versions";
const HISTORY_BYTES: &str = "mindmount_history_bytes";
const FEED_CONNECTIONS: &str = "mindmount_feed_connections";
const FEED_FOLDERS: &str = "mindmount_feed_folders";
const FEED_LINES: &str = "mindmount_feed_lines_total";
const FEED_FRAMES: &str = "mindmount_feed_frames_total";
const FEED_START_OVERS: &str = "mindmount_feed_start_overs_total";
const FEED_CHECK_DURATION: &str = "mindmount_feed_check_seconds";
const FEED_CHECK_FAILURES: &str = "mindmount_feed_check_failures_total";
const FEED_GROUP_FAILURES: &str = "mindmount_feed_group_failures_total";
const FEED_ROWS_READ: &str = "mindmount_feed_rows_read_total";
const FEED_STATEMENTS: &str = "mindmount_feed_statements_total";
const FEED_CATCH_UPS: &str = "mindmount_feed_catch_ups_total";
/// A check with no changes takes about a millisecond and one past the interval (250 ms) is
/// late, so the buckets are finer at the low end than the request buckets: fine enough
/// around the 2 ms and 20 ms budgets that the benchmark's median and p99 read close to them.
const FEED_CHECK_BUCKETS: [f64; 20] = [
    0.000_25, 0.000_5, 0.000_75, 0.001, 0.001_5, 0.002, 0.003, 0.004, 0.005, 0.007_5, 0.01, 0.015,
    0.02, 0.03, 0.05, 0.075, 0.1, 0.25, 0.5, 1.0,
];
const DURATION_BUCKETS: [f64; 11] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0,
];
const OTLP_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
const LOG_FORMAT_ENV: &str = "MINDMOUNT_LOG_FORMAT";
const JSON_LOG_FORMAT: &str = "json";
const DEFAULT_LOG_FILTER: &str = "info";
const SERVICE_NAME: &str = "mindmount";
const UNMATCHED_ROUTE: &str = "unmatched";
const OTHER_METHOD: &str = "other";

static METRICS: OnceLock<PrometheusHandle> = OnceLock::new();

/// Installs the global recorder on first use (once per process, so many test servers can share it).
pub fn metrics_handle() -> &'static PrometheusHandle {
    METRICS.get_or_init(|| {
        PrometheusBuilder::new()
            .set_buckets_for_metric(Matcher::Full(REQUEST_DURATION.into()), &DURATION_BUCKETS)
            .expect("valid buckets")
            .set_buckets_for_metric(
                Matcher::Full(FEED_CHECK_DURATION.into()),
                &FEED_CHECK_BUCKETS,
            )
            .expect("valid buckets")
            .install_recorder()
            .expect("install metrics recorder")
    })
}

/// Must run as a `route_layer`, after routing, so `MatchedPath` is available: the route
/// template, not the requested path, is the label.
pub async fn track_requests(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| UNMATCHED_ROUTE.to_owned(), |p| p.as_str().to_owned());
    let method = method_label(request.method());
    let started = Instant::now();
    let response = next.run(request).await;
    let labels = [
        ("method", method.to_owned()),
        ("route", route),
        ("status", response.status().as_u16().to_string()),
    ];
    metrics::counter!(REQUESTS_TOTAL, &labels).increment(1);
    metrics::histogram!(REQUEST_DURATION, &labels).record(started.elapsed().as_secs_f64());
    response
}

/// A fixed label set: any token is a valid HTTP method, and the 405 answer for one is
/// counted too, so labelling the raw method would let unauthenticated callers mint series.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::PUT => "PUT",
        Method::POST => "POST",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        _ => OTHER_METHOD,
    }
}

/// Counts S3 deletes of the delete worker that failed and will be tried again.
pub fn count_object_delete_failures(failures: usize) {
    if failures > 0 {
        metrics::counter!(OBJECT_DELETE_FAILURES).increment(failures as u64);
    }
}

/// Counts chunk bytes this server uploaded to object storage, when each chunk's `PUT` is
/// sent, so a benchmark can tell a delta write from a full upload. Bytes are only ever
/// uploaded (no copy inside the store), so the one label is `how="uploaded"`.
pub fn record_uploaded_bytes(bytes: u64) {
    metrics::counter!(OBJECT_BYTES_WRITTEN, "how" => "uploaded").increment(bytes);
}

/// The kind of an object-storage request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectRequest {
    Put,
    Get,
    Delete,
}

impl ObjectRequest {
    fn label(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Get => "get",
            Self::Delete => "delete",
        }
    }
}

/// Counts requests sent to object storage, labelled by kind, for the "per save" reports.
pub fn count_object_requests(op: ObjectRequest, requests: usize) {
    if requests > 0 {
        metrics::counter!(OBJECT_REQUESTS, "op" => op.label()).increment(requests as u64);
    }
}

/// The tenant's history size: its versions, and the logical bytes they hold (inline bytes
/// plus each chunked version's size; chunks shared between versions count once per version). Labelled by tenant only: a per-folder label would make unbounded series.
pub fn set_history_size(tenant: TenantId, versions: i64, bytes: i64) {
    let labels = [("tenant", tenant.to_string())];
    metrics::gauge!(HISTORY_VERSIONS, &labels).set(versions as f64);
    metrics::gauge!(HISTORY_BYTES, &labels).set(bytes as f64);
}

/// The feeds this instance serves and the folders they subscribe.
pub fn set_feed_size(connections: usize, folders: usize) {
    metrics::gauge!(FEED_CONNECTIONS).set(connections as f64);
    metrics::gauge!(FEED_FOLDERS).set(folders as f64);
}

/// One finished feed check: its duration and the `changes` rows it read, the catch-ups'
/// included.
pub fn record_feed_check(seconds: f64, rows_read: usize) {
    metrics::histogram!(FEED_CHECK_DURATION, "outcome" => "ok").record(seconds);
    metrics::counter!(FEED_ROWS_READ).increment(rows_read as u64);
}

/// Why a feed check failed: its statement ran past the check's statement timeout, or another
/// error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedCheckFailure {
    Timeout,
    Error,
}

impl FeedCheckFailure {
    fn label(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Error => "error",
        }
    }
}

/// One (tenant, Caller) group whose reads failed in a check that went on: its connections
/// start over, the other groups get their lines.
pub fn count_feed_group_failure(failure: FeedCheckFailure) {
    metrics::counter!(FEED_GROUP_FAILURES, "reason" => failure.label()).increment(1);
}

/// One failed feed check: counted by reason, and its duration in the same histogram as the
/// finished checks (`outcome="failed"`), so the check times and the check rate count every
/// check. A failed check that is left out reads as fast checks and a lower rate.
pub fn record_failed_feed_check(seconds: f64, failure: FeedCheckFailure) {
    metrics::histogram!(FEED_CHECK_DURATION, "outcome" => "failed").record(seconds);
    metrics::counter!(FEED_CHECK_FAILURES, "reason" => failure.label()).increment(1);
}

/// Statements the feed sent to Postgres: a check's, its catch-ups' and a feed's opening
/// snapshot. A stat through a link counts as one statement.
pub fn count_feed_statements(statements: usize) {
    metrics::counter!(FEED_STATEMENTS).increment(statements as u64);
}

/// One catch-up read: a subscribe's rows from its cursor, inside a check.
pub fn count_feed_catch_up() {
    metrics::counter!(FEED_CATCH_UPS).increment(1);
}

/// Lines queued for mounts, by kind (`entry`, `gone`, `relist`, `ended`).
pub fn count_feed_lines(kind: &'static str, lines: usize) {
    if lines > 0 {
        metrics::counter!(FEED_LINES, "kind" => kind).increment(lines as u64);
    }
}

/// Frames sent to mounts.
pub fn count_feed_frames(frames: usize) {
    metrics::counter!(FEED_FRAMES).increment(frames as u64);
}

pub fn count_feed_start_overs(start_overs: usize) {
    if start_overs > 0 {
        metrics::counter!(FEED_START_OVERS).increment(start_overs as u64);
    }
}

pub async fn render_metrics() -> String {
    metrics_handle().render()
}

/// Where console logs go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogOutput {
    /// The server's logs.
    Stdout,
    /// A command whose stdout is its result (`chunks check` prints JSON lines there).
    Stderr,
}

impl LogOutput {
    fn writer(self) -> BoxMakeWriter {
        match self {
            Self::Stdout => BoxMakeWriter::new(std::io::stdout),
            Self::Stderr => BoxMakeWriter::new(std::io::stderr),
        }
    }
}

/// Console logs always, to `output` (JSON when `MINDMOUNT_LOG_FORMAT=json`); OTLP traces when
/// `OTEL_EXPORTER_OTLP_ENDPOINT` is set. The caller shuts the returned provider down on exit
/// to flush spans.
pub fn init_tracing(output: LogOutput) -> anyhow::Result<Option<SdkTracerProvider>> {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let json_logs = std::env::var(LOG_FORMAT_ENV)
        .is_ok_and(|format| format.eq_ignore_ascii_case(JSON_LOG_FORMAT));
    let provider = match std::env::var_os(OTLP_ENDPOINT_ENV) {
        Some(_) => Some(otlp_tracer_provider()?),
        None => None,
    };
    let otel_layer = provider
        .as_ref()
        .map(|provider| tracing_opentelemetry::layer().with_tracer(provider.tracer(SERVICE_NAME)));
    tracing_subscriber::registry()
        .with(filter)
        .with(json_logs.then(|| fmt::layer().json().with_writer(output.writer())))
        .with((!json_logs).then(|| fmt::layer().with_writer(output.writer())))
        .with(otel_layer)
        .init();
    Ok(provider)
}

/// The exporter reads its endpoint and headers from the standard `OTEL_EXPORTER_OTLP_*` vars.
fn otlp_tracer_provider() -> anyhow::Result<SdkTracerProvider> {
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()?;
    Ok(SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(Resource::builder().with_service_name(SERVICE_NAME).build())
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_check_is_counted_by_reason_and_timed_with_the_finished_ones() {
        let handle = metrics_handle();
        record_failed_feed_check(1.2, FeedCheckFailure::Timeout);
        record_failed_feed_check(0.01, FeedCheckFailure::Error);
        record_feed_check(0.01, 0);
        let text = handle.render();
        for expected in [
            "mindmount_feed_check_failures_total{reason=\"timeout\"} ",
            "mindmount_feed_check_failures_total{reason=\"error\"} ",
            "mindmount_feed_check_seconds_bucket{outcome=\"failed\",le=\"+Inf\"} ",
            "mindmount_feed_check_seconds_bucket{outcome=\"ok\",le=\"+Inf\"} ",
        ] {
            assert!(text.contains(expected), "{expected} missing from:\n{text}");
        }
    }
}
