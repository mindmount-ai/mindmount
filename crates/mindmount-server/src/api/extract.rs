//! Request extractors: JSON bodies and query strings, the caller's tenant, the token scope a
//! route needs, the audit context of a mutation and the file path a URL names. Whether a
//! token's scopes admit a request at all is decided here and nowhere else. The storage layer
//! answers per-node permissions (ACLs, which it caps by the same scopes).
//!
//! Axum runs extractors in signature order, which is the order their errors win in.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{FromRequest, FromRequestParts, OriginalUri, Query, Request};
use axum::http::request::Parts;
use axum::http::{StatusCode, Uri};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::routes::FILES_PREFIX;
use uuid::Uuid;

use super::headers::request_context;
use super::idempotency::idempotency_key;
use crate::app::AppState;
use crate::auth::{Caller, Identity};
use crate::error::{AppError, AppResult};
use crate::store::access::check_requested_path;
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// A JSON request body. axum's `Json` answers a malformed or oversized body in plain text
/// with its own statuses (415, 422, ...); clients read `code` and `request_id` from every
/// error, so a rejection becomes the API's JSON error: `too_large` for a body over the
/// route's limit, `invalid_request` for anything else.
pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(request: Request, state: &S) -> AppResult<Self> {
        let Json(value) = Json::<T>::from_request(request, state)
            .await
            .map_err(|rejection| rejection_error(rejection.status(), rejection.body_text()))?;
        Ok(Self(value))
    }
}

/// A query string, rejected as the API's JSON error for the same reason as `ApiJson`.
pub struct ApiQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    Query<T>: FromRequestParts<S, Rejection = QueryRejection>,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> AppResult<Self> {
        let Query(value) = Query::<T>::from_request_parts(parts, state)
            .await
            .map_err(|rejection| rejection_error(rejection.status(), rejection.body_text()))?;
        Ok(Self(value))
    }
}

fn rejection_error(status: StatusCode, message: String) -> AppError {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return AppError::too_large(message);
    }
    AppError::invalid_request(message)
}

/// The authenticated caller, the id of their tenant, and who acted for the caller.
pub struct Tenant {
    pub id: TenantId,
    pub caller: Caller,
    /// Recorded, never checked: see `Identity::actor`.
    pub actor: String,
}

impl Tenant {
    /// Authenticates, runs `require` (a scope check) on the caller, then resolves the tenant.
    async fn with_scope(
        parts: &mut Parts,
        state: &AppState,
        require: fn(&Caller) -> AppResult<()>,
    ) -> AppResult<Self> {
        let Identity {
            tenant_external_id,
            caller,
            actor,
            ..
        } = Identity::from_request_parts(parts, state).await?;
        require(&caller)?;
        let id = state.tenant_id(&tenant_external_id).await?;
        tracing::Span::current().record("tenant", tracing::field::display(id));
        Ok(Self { id, caller, actor })
    }
}

/// A caller whose token holds `fs:read`.
pub struct ReadScope(pub Tenant);

impl FromRequestParts<AppState> for ReadScope {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Tenant::with_scope(parts, state, Caller::require_read)
            .await
            .map(Self)
    }
}

/// A caller whose token may read history (`fs:history`, or a scope that implies it).
pub struct HistoryScope(pub Tenant);

impl FromRequestParts<AppState> for HistoryScope {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Tenant::with_scope(parts, state, Caller::require_history)
            .await
            .map(Self)
    }
}

/// A caller whose token may read old content (`fs:versions`, or `fs:admin`).
pub struct VersionsScope(pub Tenant);

impl FromRequestParts<AppState> for VersionsScope {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Tenant::with_scope(parts, state, Caller::require_versions)
            .await
            .map(Self)
    }
}

/// A caller whose token holds `fs:admin`, on a route that records no audit context.
pub struct AdminScope(pub Tenant);

impl FromRequestParts<AppState> for AdminScope {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Tenant::with_scope(parts, state, Caller::require_admin)
            .await
            .map(Self)
    }
}

/// A change by a caller whose token holds `fs:write`: the store operation it starts.
pub struct Mutation(pub Operation);

impl Mutation {
    async fn with_scope(
        parts: &mut Parts,
        state: &AppState,
        require: fn(&Caller) -> AppResult<()>,
    ) -> AppResult<Self> {
        let Tenant { id, caller, .. } = Tenant::with_scope(parts, state, require).await?;
        let ctx = request_context(state, &caller, &parts.headers)?;
        Ok(Self(Operation {
            tenant: id,
            caller,
            ctx,
        }))
    }
}

impl FromRequestParts<AppState> for Mutation {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Self::with_scope(parts, state, Caller::require_write).await
    }
}

/// A change that needs `fs:admin` (ACLs, anchors, links).
pub struct AdminMutation(pub Mutation);

impl FromRequestParts<AppState> for AdminMutation {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Mutation::with_scope(parts, state, Caller::require_admin)
            .await
            .map(Self)
    }
}

/// A restore: it writes (`fs:write`) old content (`fs:versions`).
pub struct RestoreMutation(pub Mutation);

impl FromRequestParts<AppState> for RestoreMutation {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Mutation::with_scope(parts, state, |caller| {
            caller.require_write()?;
            caller.require_versions()
        })
        .await
        .map(Self)
    }
}

/// The optional `Idempotency-Key`, on the routes that replay a retried operation. Other
/// routes ignore the header, so it is not part of `Mutation`.
pub struct IdempotencyKey(pub Option<Uuid>);

impl FromRequestParts<AppState> for IdempotencyKey {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _state: &AppState) -> AppResult<Self> {
        idempotency_key(&parts.headers).map(Self)
    }
}

/// The file path in a `/v1/files/{path}` URL, inside the token's `paths`.
pub struct FsPathParam(pub FsPath);

impl FromRequestParts<AppState> for FsPathParam {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        let Identity { caller, .. } = Identity::from_request_parts(parts, state).await?;
        let OriginalUri(uri) = OriginalUri::from_request_parts(parts, state)
            .await
            .unwrap_or_else(|never| match never {});
        let path = path_from_uri(&uri)?;
        check_requested_path(&caller, &path)?;
        Ok(Self(path))
    }
}

/// The raw tail is still percent-encoded. axum's `Path` extractor would decode it, and
/// `from_url_tail` decodes each segment again: `%2520` would become a space and `%2F` would
/// split a segment. Taking the tail from the URI keeps decoding to exactly once.
fn path_from_uri(uri: &Uri) -> AppResult<FsPath> {
    let tail = uri.path().strip_prefix(FILES_PREFIX).unwrap_or("");
    FsPath::from_url_tail(tail).map_err(AppError::invalid_path)
}

pub fn parse_query_path(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(AppError::invalid_path)
}
