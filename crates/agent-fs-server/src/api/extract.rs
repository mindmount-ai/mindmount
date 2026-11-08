//! Request extractors: the caller's tenant, the token scope a route needs, the audit context
//! of a mutation and the file path a URL names. Whether a token's scopes admit a request at
//! all is decided here and nowhere else. The storage layer answers per-node permissions (ACLs,
//! which it caps by the same scopes).
//!
//! Axum runs extractors in signature order, which is the order their errors win in.

use agent_fs_proto::path::FsPath;
use agent_fs_proto::wire::routes::FILES_PREFIX;
use axum::extract::{FromRequestParts, OriginalUri};
use axum::http::Uri;
use axum::http::request::Parts;
use serde::Deserialize;
use uuid::Uuid;

use super::headers::request_context;
use super::idempotency::idempotency_key;
use crate::app::AppState;
use crate::auth::{Caller, Identity};
use crate::error::{AppError, AppResult};
use crate::store::access::check_requested_path;
use crate::store::audit::RequestContext;
use crate::store::ids::TenantId;

/// The authenticated caller and the id of their tenant.
pub struct Tenant {
    pub id: TenantId,
    pub caller: Caller,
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
        } = Identity::from_request_parts(parts, state).await?;
        require(&caller)?;
        let id = state.tenant_id(&tenant_external_id).await?;
        Ok(Self { id, caller })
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

/// A change by a caller whose token holds `fs:write`, with its audit context.
pub struct Mutation {
    pub tenant: Tenant,
    pub ctx: RequestContext,
}

impl Mutation {
    async fn with_scope(
        parts: &mut Parts,
        state: &AppState,
        require: fn(&Caller) -> AppResult<()>,
    ) -> AppResult<Self> {
        let tenant = Tenant::with_scope(parts, state, require).await?;
        let ctx = request_context(state, &tenant.caller, &parts.headers)?;
        Ok(Self { tenant, ctx })
    }

    /// The same change, recorded under `key` so a retry can replay it.
    pub fn with_idempotency_key(self, key: Option<Uuid>) -> Self {
        Self {
            ctx: self.ctx.with_idempotency_key(key),
            ..self
        }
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

/// `?path=` for endpoints that address one path.
#[derive(Deserialize)]
pub struct PathQuery {
    pub path: String,
}

pub fn parse_query_path(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(AppError::invalid_path)
}
