use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use mindmount_proto::api::{PastEntry, PastListResponse};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::{At, ListQuery, StatQuery};

use super::extract::{ApiQuery, ReadScope, Tenant, parse_query_path};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::bounded;
use crate::error::{AppError, AppResult};
use crate::openapi::error_responses::{BadRequest, Forbidden, NotFound};
use crate::openapi::params::QueryPath;
use crate::store::access::{Access, check_requested_path};
use crate::store::at::{self as past, Page};
use crate::store::ids::TenantId;
use crate::store::listing::{DEFAULT_LIST_LIMIT, list_page};
use crate::store::resolver::{FollowFinal, resolve};
use crate::store::stat::stat as stat_node;

/// Reports the node at `path`. A link in the final segment is reported itself (lstat), and
/// only when the caller can see its target; links before it are followed. With `at`, the
/// entry as it was then (a `PastEntry`), which needs `fs:versions`.
#[utoipa::path(
    get, path = "/v1/stat",
    params(QueryPath, ("at" = Option<String>, Query, description = "A change id or an RFC 3339 time: the entry as it was then, as a PastEntry (needs fs:versions)")),
    responses((status = 200, body = mindmount_proto::types::EntryMeta), BadRequest, Forbidden, NotFound),
    tag = "browse"
)]
pub async fn stat(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
    ApiQuery(query): ApiQuery<StatQuery<String>>,
) -> AppResult<Response> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    if let Some(at) = query.at {
        let entry = stat_at(&state, tenant, &caller, &path, at).await?;
        return Ok(Json(entry).into_response());
    }
    Ok(Json(stat_node(&state, tenant, &caller, &path).await?).into_response())
}

#[utoipa::path(
    get, path = "/v1/list",
    params(QueryPath, ("cursor" = Option<String>, Query), ("limit" = Option<usize>, Query), ("at" = Option<String>, Query, description = "A change id or an RFC 3339 time: the point-in-time view of the folder, one level, as a PastListResponse (needs fs:versions)")),
    responses((status = 200, body = mindmount_proto::types::ListResponse), BadRequest, Forbidden, NotFound),
    tag = "browse"
)]
pub async fn list(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
    ApiQuery(query): ApiQuery<ListQuery<String>>,
) -> AppResult<Response> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let cursor = query.cursor.as_deref();
    if let Some(at) = query.at {
        let view = list_at(&state, tenant, &caller, &path, at, cursor, query.limit).await?;
        return Ok(Json(view).into_response());
    }
    let page = list_page(&state, tenant, &caller, &path, cursor, query.limit).await?;
    Ok(Json(page).into_response())
}

/// `stat` at a moment: the file that answers there, or the folder that was there.
async fn stat_at(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
    at: At,
) -> AppResult<PastEntry> {
    caller.require_versions()?;
    let max_hops = state.config.limits.links.max_link_hops;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, max_hops).await?;
    let mut access = Access::new(tenant, caller);
    access.check_route(&mut tx, &resolved).await?;
    let readable = access.readable(&mut tx).await?;
    let n = past::resolve(&mut tx, tenant, at).await?;
    let entry = past::entry_at(&mut tx, tenant, &resolved, n, &readable).await?;
    tx.rollback().await?;
    Ok(entry)
}

/// The point-in-time view of the folder at `path`. The folder is shown by its access
/// (`folder_shown`: the current carrier of its path while it is live, else the carrier
/// recorded when it ended); only then are the history refusals checked, so they never tell
/// a caller who may not see the folder anything about it.
async fn list_at(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
    at: At,
    cursor: Option<&str>,
    limit: Option<usize>,
) -> AppResult<PastListResponse> {
    caller.require_versions()?;
    if let Some(cursor) = cursor {
        FsPath::root()
            .join(cursor)
            .map_err(|_| AppError::invalid_request("cursor must be a single name"))?;
    }
    let limit = bounded(
        limit,
        DEFAULT_LIST_LIMIT,
        state.config.limits.listing.list_max,
    );
    let max_hops = state.config.limits.links.max_link_hops;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, max_hops).await?;
    let mut access = Access::new(tenant, caller);
    access.check_route(&mut tx, &resolved).await?;
    let readable = access.readable(&mut tx).await?;
    if !past::folder_shown(&mut tx, tenant, &resolved, &readable).await? {
        return Err(AppError::not_found(path));
    }
    let n = past::resolve(&mut tx, tenant, at).await?;
    past::check_view_period(&mut tx, tenant, &resolved, n, &readable).await?;
    let page = Page { cursor, limit };
    let view = past::view(&mut tx, tenant, &resolved, n, &readable, page).await?;
    tx.rollback().await?;
    Ok(view)
}
