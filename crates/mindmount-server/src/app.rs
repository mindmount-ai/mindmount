use anyhow::Context as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::{FromRequestParts, MatchedPath, Request, State};
use axum::http::header::HeaderName;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower_http::timeout::RequestBodyTimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::Span;
use uuid::Uuid;

use crate::auth::{Authenticate, Caller, Identity, build_authenticator};
use crate::blobs::{BlobStore, build_blob_store};
use crate::config::Config;
use crate::db::Db;
use crate::error::{AppError, AppResult, Obstruction, REQUEST_ID};
use crate::feed::task::Feed;
use crate::store::access::Access;
use crate::store::ids::TenantId;
use crate::tenancy::TenantRegistry;

const REQUEST_ID_HEADER: &str = "x-request-id";
/// Longer incoming ids are replaced: they are copied into every log line and error body.
const MAX_REQUEST_ID_BYTES: usize = 128;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Db,
    pub auth: Arc<dyn Authenticate>,
    pub tenants: Arc<TenantRegistry>,
    pub blobs: Arc<dyn BlobStore>,
    pub upload_slots: Arc<Semaphore>,
    pub buffered_bodies: Arc<Semaphore>,
    /// Set when shutdown starts; `/ready` and `Connection: close` read it.
    pub shutting_down: Arc<AtomicBool>,
    /// The change feed: the inbox of its check task and its last finished snapshot.
    pub feed: Arc<Feed>,
}

impl AppState {
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    pub async fn tenant_id(&self, external_id: &str) -> AppResult<TenantId> {
        self.tenants.resolve(&self.db, external_id).await
    }
}

impl FromRequestParts<AppState> for Identity {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // The concealment middleware, or an earlier extractor of this request, has usually
        // authenticated already, successfully or not; a token is verified once per request.
        if let Some(identity) = parts.extensions.get::<Identity>() {
            return Ok(identity.clone());
        }
        if let Some(failure) = parts.extensions.get::<AuthFailure>() {
            return Err(failure.0.clone());
        }
        let identity = state.auth.authenticate(&parts.headers).await?;
        parts.extensions.insert(identity.clone());
        Ok(identity)
    }
}

/// The concealment middleware's failed authentication, kept so the `Identity` extractor
/// answers with it instead of verifying the token again.
#[derive(Clone)]
struct AuthFailure(AppError);

pub async fn build_state(config: Config) -> anyhow::Result<AppState> {
    let db = Db::connect(
        &config.database_url,
        config.limits.database.db_max_connections,
    )
    .await?;
    let auth = build_authenticator(&config.auth).await?;
    let blobs = build_blob_store(&config.blobs, &config.limits.upload)?;
    crate::telemetry::metrics_handle();
    let upload_slots = Arc::new(Semaphore::new(
        config.limits.upload.large_upload_concurrency,
    ));
    let buffered_bodies = Arc::new(Semaphore::new(
        config.limits.batch.buffered_body_concurrency,
    ));
    Ok(AppState {
        config: Arc::new(config),
        db,
        auth,
        tenants: Arc::new(TenantRegistry::new()),
        blobs,
        upload_slots,
        buffered_bodies,
        shutting_down: Arc::new(AtomicBool::new(false)),
        feed: Arc::new(Feed::new()),
    })
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "status": "ok", "auth_mode": state.auth.mode().as_str() }))
}

/// Reads only the shutdown flag, never the database: a database outage must not take every
/// instance out of the load balancer, and `/health` already reports a running process.
async fn ready(State(state): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    if state.is_shutting_down() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "shutting_down" })),
        );
    }
    (StatusCode::OK, Json(json!({ "status": "ready" })))
}

/// During the drain every response asks its client to close the connection, so keep-alive
/// connections move to another instance instead of staying on one that is about to stop. A
/// feed upgrade accepted just before the drain keeps its `Connection: upgrade`; the feed
/// itself says `going_away` at once.
async fn close_when_shutting_down(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    if state.is_shutting_down() && response.status() != StatusCode::SWITCHING_PROTOCOLS {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// Reuses an incoming `x-request-id` of at most `MAX_REQUEST_ID_BYTES` or makes one; error
/// bodies read it from the task-local. A made id is also set on the request, so the request
/// span (`request_span`) records it.
async fn request_id(mut request: Request, next: Next) -> Response {
    let incoming = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|id| id.len() <= MAX_REQUEST_ID_BYTES)
        .map(str::to_owned);
    let id = match incoming {
        Some(id) => id,
        None => {
            let id = Uuid::new_v4().to_string();
            request.headers_mut().insert(
                HeaderName::from_static(REQUEST_ID_HEADER),
                HeaderValue::from_str(&id).expect("a UUID is a valid header value"),
            );
            id
        }
    };
    let mut response = REQUEST_ID.scope(id.clone(), next.run(request)).await;
    if let Ok(value) = HeaderValue::from_str(&id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    response
}

/// A structural error (a file where a folder was expected) names a node the caller may not
/// be allowed to see. The caller gets the answer the route they asked about would give
/// (`obstruction_answer`); when that cannot be decided, the path does not exist for them.
///
/// The caller is authenticated here and the outcome left in the request extensions, where
/// the `Identity` extractor finds it, so a token is verified once per request: an identity,
/// or an `AuthFailure` the extractor answers with. A route without the extractor (`/health`)
/// ignores a failure.
async fn conceal_obstructions(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let identity = match state.auth.authenticate(request.headers()).await {
        Ok(identity) => {
            request.extensions_mut().insert(identity.clone());
            Some(identity)
        }
        Err(error) => {
            request.extensions_mut().insert(AuthFailure(error));
            None
        }
    };
    let response = next.run(request).await;
    let Some(obstruction) = response.extensions().get::<Obstruction>().cloned() else {
        return response;
    };
    let Some(identity) = identity else {
        return obstruction.concealed().into_response();
    };
    match answer_for_caller(&state, &identity, &obstruction).await {
        Ok(None) => response,
        Ok(Some(answer)) => answer.into_response(),
        Err(error) => concealed_after_failure(&obstruction, &error),
    }
}

/// The answer could not be decided (a database outage, a pool timeout). The safe answer is
/// `not_found`, but without this line an outage would read as a run of 404s.
fn concealed_after_failure(obstruction: &Obstruction, error: &AppError) -> Response {
    tracing::warn!(error = %error.report(), "could not decide the obstruction answer; concealing");
    obstruction.concealed().into_response()
}

async fn answer_for_caller(
    state: &AppState,
    identity: &Identity,
    obstruction: &Obstruction,
) -> AppResult<Option<AppError>> {
    let tenant = state.tenant_id(&identity.tenant_external_id).await?;
    let answers = answers_for_caller(state, tenant, &identity.caller, &[obstruction]).await?;
    Ok(answers.into_iter().next().flatten())
}

/// `Access::obstruction_answer` for each of `obstructions`, in one read transaction: what
/// the concealment middleware decides for one request, and the batch handler for each of
/// its items.
pub(crate) async fn answers_for_caller(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    obstructions: &[&Obstruction],
) -> AppResult<Vec<Option<AppError>>> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut access = Access::new(tenant, caller);
    let mut answers = Vec::with_capacity(obstructions.len());
    for obstruction in obstructions {
        answers.push(access.obstruction_answer(&mut tx, obstruction).await?);
    }
    Ok(answers)
}

/// Runs inside `request_id`, which has set the header by then. The requested URI is not
/// recorded: it names file paths and query values. `record_route` fills in the route
/// template once the request is routed.
fn request_span(request: &Request) -> Span {
    let request_id = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    tracing::info_span!(
        "request",
        method = %request.method(),
        route = tracing::field::Empty,
        tenant = tracing::field::Empty,
        request_id,
    )
}

/// A `route_layer`, so `MatchedPath` is set; runs inside the request span.
async fn record_route(request: Request, next: Next) -> Response {
    if let Some(route) = request.extensions().get::<MatchedPath>() {
        Span::current().record("route", route.as_str());
    }
    next.run(request).await
}

/// Layers run outermost first: request id, request span, then on every route the span's
/// route template (`record_route`) and obstruction concealment. On the `/v1` routes, request
/// metrics (labelled by route template) wrap the concealment, so the public metrics count the
/// status the caller saw, never a concealed one.
pub fn router(state: AppState) -> Router {
    let conceal = middleware::from_fn_with_state(state.clone(), conceal_obstructions);
    let api = crate::api::routes(&state)
        .route("/v1/openapi.json", get(crate::openapi::openapi_json))
        .route_layer(conceal.clone())
        .route_layer(middleware::from_fn(crate::telemetry::track_requests))
        .route_layer(middleware::from_fn(record_route));
    let operations = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route_layer(conceal)
        .route_layer(middleware::from_fn(record_route));
    Router::new()
        .merge(operations)
        .merge(api)
        // The timeout restarts on every body frame: it cuts a client that stopped sending,
        // never a long upload that keeps sending.
        .layer(RequestBodyTimeoutLayer::new(
            state.config.limits.upload.body_idle_timeout,
        ))
        .layer(TraceLayer::new_for_http().make_span_with(request_span))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            close_when_shutting_down,
        ))
        .layer(middleware::from_fn(request_id))
        .with_state(state)
}

/// `/metrics` is unauthenticated operational data, so it is a router of its own, served on
/// `metrics_listen_addr` and never on the API port.
pub fn metrics_router() -> Router {
    Router::new()
        .route("/metrics", get(crate::telemetry::render_metrics))
        .layer(middleware::from_fn(request_id))
}

pub async fn serve_metrics_on(listener: TcpListener) -> anyhow::Result<()> {
    axum::serve(listener, metrics_router()).await?;
    Ok(())
}

/// Serves until `shutdown` is cancelled, then keeps serving for `shutdown_drain` with `/ready`
/// answering 503, so a load balancer stops routing here before the listener closes. axum needs
/// a `'static` future and runs it in its own task, so the flag is set the moment the token fires.
/// The feed's check task runs as long as the server serves; at the start of the drain every
/// feed says `going_away {drain}` and closes, so its mount reconnects to another instance.
pub async fn serve_on(
    listener: TcpListener,
    state: AppState,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let flag = state.shutting_down.clone();
    let feed = state.feed.clone();
    let drain = state.config.shutdown_drain;
    let checks_stop = CancellationToken::new();
    let checks = crate::feed::task::spawn(state.clone(), checks_stop.clone());
    let served = axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            shutdown.cancelled_owned().await;
            flag.store(true, Ordering::Relaxed);
            feed.start_drain();
            tokio::time::sleep(drain).await;
        })
        .await;
    checks_stop.cancel();
    if let Err(error) = checks.await {
        tracing::error!(%error, "the feed check task failed");
    }
    served?;
    Ok(())
}

pub async fn serve(config: Config) -> anyhow::Result<()> {
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("binding listen_addr {}", config.listen_addr))?;
    let metrics_listener = TcpListener::bind(config.metrics_listen_addr)
        .await
        .with_context(|| format!("binding metrics_listen_addr {}", config.metrics_listen_addr))?;
    tracing::info!(addr = %config.listen_addr, metrics_addr = %config.metrics_listen_addr, "mindmount listening");
    let state = build_state(config).await?;
    warn_if_isolation_is_bypassed(&state.db).await;
    let jobs = crate::jobs::spawn(state.clone());
    let shutdown = CancellationToken::new();
    let signalled = shutdown.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        signalled.cancel();
    });
    let jobs_stopped = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown.cancelled().await;
            if let Some(jobs) = jobs {
                jobs.stop().await;
            }
        }
    });
    let metrics = tokio::spawn(async move {
        if let Err(error) = serve_metrics_on(metrics_listener).await {
            tracing::error!(%error, "the metrics listener stopped");
        }
    });
    let served = serve_on(listener, state, shutdown.clone()).await;
    // A listener failure ends `serve_on` without a signal; the jobs must stop then too.
    shutdown.cancel();
    metrics.abort();
    if let Err(error) = jobs_stopped.await {
        tracing::error!(%error, "stopping the jobs failed");
    }
    served
}

async fn warn_if_isolation_is_bypassed(db: &Db) {
    let isolation = match db.role_isolation().await {
        Ok(isolation) => isolation,
        Err(error) => {
            tracing::warn!(%error, "could not check whether the database role bypasses row-level security");
            return;
        }
    };
    let reasons = isolation.bypass_reasons();
    if reasons.is_empty() {
        return;
    }
    tracing::warn!(
        reasons = %reasons.join(", "),
        "the database role bypasses row-level security: tenant isolation is not enforced by the database"
    );
}

/// Ctrl-C, or SIGTERM from a process manager such as Kubernetes.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                return;
            }
            Err(error) => tracing::warn!(%error, "could not listen for SIGTERM"),
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::StatusCode;
    use mindmount_proto::ids::CarrierId;
    use mindmount_proto::path::FsPath;

    use super::*;

    const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_starts_a_graceful_shutdown() {
        let mut shutdown = Box::pin(shutdown_signal());
        assert!(
            futures::poll!(&mut shutdown).is_pending(),
            "the first poll registers the signal handlers"
        );
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        tokio::time::timeout(SHUTDOWN_WAIT, shutdown)
            .await
            .expect("SIGTERM ends the wait for shutdown");
    }

    #[test]
    fn a_failed_obstruction_answer_is_logged_and_the_caller_sees_not_found() {
        let path = FsPath::parse("/a/b/c").unwrap();
        let obstruction = Obstruction {
            requested: path.clone(),
            link_carriers: vec![CarrierId::new_v4()],
            physical: path.clone(),
            node_carrier: CarrierId::new_v4(),
            path,
            item_index: None,
        };
        let failure = AppError::from(sqlx::Error::PoolTimedOut);
        let (response, log) =
            crate::log_capture::capture_logs(|| concealed_after_failure(&obstruction, &failure));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(log.contains("concealing"), "{log}");
        assert!(log.contains("database"), "{log}");
    }
}
