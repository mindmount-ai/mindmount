use agent_fs_proto::api::{
    AclResponse, CreateLinkRequest, PutAnchorRequest, ReadableIdsResponse, SetAclRequest,
    TenantSettings,
};
use agent_fs_proto::types::EntryMeta;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};

use super::headers::{PathQuery, parse_query_path, request_context};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::{check_requested_path, readable_carrier_ids};
use crate::store::acl::{get_acl, readable_carriers_within_paths, remove_acl, set_acl};
use crate::store::anchors::{delete_anchor, put_anchor};
use crate::store::links::{create_link, delete_link};
use crate::store::node::SnapshotPolicy;
use crate::tenancy::load_stored_settings;

const MIN_KEEP_LAST: u32 = 1;

#[utoipa::path(
    get, path = "/v1/tenant/settings",
    responses((status = 200, body = agent_fs_proto::api::TenantSettings), (status = 403, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn get_settings(
    State(state): State<AppState>,
    caller: Caller,
) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(load_stored_settings(&state.db, tenant).await?))
}

#[utoipa::path(
    put, path = "/v1/tenant/settings",
    request_body = agent_fs_proto::api::TenantSettings,
    responses((status = 200, body = agent_fs_proto::api::TenantSettings), (status = 400, body = agent_fs_proto::error::ApiError), (status = 403, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn put_settings(
    State(state): State<AppState>,
    caller: Caller,
    body: Result<Json<TenantSettings>, JsonRejection>,
) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let Json(settings) = body.map_err(|rejection| {
        AppError::invalid_request(format!("invalid settings: {}", rejection.body_text()))
    })?;
    let limits = &state.config.limits;
    if settings
        .inline_text_max_bytes
        .is_some_and(|bytes| bytes > limits.max_inline_text_setting)
    {
        return Err(AppError::invalid_request(format!(
            "inline_text_max_bytes must be at most {}",
            limits.max_inline_text_setting
        )));
    }
    if settings
        .snapshot_keep_last
        .is_some_and(|keep| keep < MIN_KEEP_LAST)
    {
        return Err(AppError::invalid_request(
            "snapshot_keep_last must be at least 1",
        ));
    }
    let tenant = state.tenant_id(&caller).await?;
    let stored =
        serde_json::to_value(&settings).map_err(|error| AppError::internal(error.to_string()))?;
    sqlx::query("UPDATE tenants SET settings = $2 WHERE id = $1")
        .bind(tenant)
        .bind(stored)
        .execute(state.db.pool())
        .await?;
    state.tenants.invalidate_settings(tenant);
    Ok(Json(settings))
}

#[utoipa::path(
    put, path = "/v1/acl",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::SetAclRequest,
    responses((status = 200, body = agent_fs_proto::api::AclResponse), (status = 403, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn put_acl(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<SetAclRequest>,
) -> AppResult<Json<AclResponse>> {
    caller.require_admin()?;
    check_requested_path(&caller, &body.path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(
        set_acl(&state, tenant, &caller, &request, &body.path, &body.entries).await?,
    ))
}

#[utoipa::path(
    delete, path = "/v1/acl",
    params(("path" = String, Query, description = "Absolute path"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    responses((status = 204, description = "The path inherits its ACL again"), (status = 403, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn delete_acl(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    caller.require_admin()?;
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    remove_acl(&state, tenant, &caller, &request, &path).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    put, path = "/v1/anchors",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::PutAnchorRequest,
    responses((status = 200, body = agent_fs_proto::types::EntryMeta), (status = 403, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn put_anchor_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<PutAnchorRequest>,
) -> AppResult<Json<EntryMeta>> {
    caller.require_admin()?;
    check_requested_path(&caller, &body.path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    Ok(Json(
        put_anchor(
            &state,
            tenant,
            &caller,
            &request,
            &body.path,
            SnapshotPolicy::from(body.snapshots),
        )
        .await?,
    ))
}

#[utoipa::path(
    delete, path = "/v1/anchors",
    params(("path" = String, Query, description = "Absolute path"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    responses((status = 204, description = "Anchor removed"), (status = 403, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn delete_anchor_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    caller.require_admin()?;
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    delete_anchor(&state, tenant, &caller, &request, &path).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post, path = "/v1/links",
    params(("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    request_body = agent_fs_proto::api::CreateLinkRequest,
    responses((status = 201, body = agent_fs_proto::types::EntryMeta), (status = 403, body = agent_fs_proto::error::ApiError), (status = 409, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn create_link_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<CreateLinkRequest>,
) -> AppResult<(StatusCode, Json<EntryMeta>)> {
    caller.require_admin()?;
    check_requested_path(&caller, &body.path)?;
    check_requested_path(&caller, &body.target)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    let entry = create_link(
        &state,
        tenant,
        &caller,
        &request,
        &body.path,
        &body.target,
        body.traverse,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

#[utoipa::path(
    delete, path = "/v1/links",
    params(("path" = String, Query, description = "Absolute path"), ("x-agent-fs-context" = Option<String>, Header, description = "JSON audit context recorded with the change")),
    responses((status = 204, description = "Link removed"), (status = 403, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn delete_link_handler(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    caller.require_admin()?;
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = request_context(&state, &caller, &headers)?;
    delete_link(&state, tenant, &caller, &request, &path).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get, path = "/v1/acl",
    params(("path" = String, Query, description = "Absolute path")),
    responses((status = 200, body = agent_fs_proto::api::AclResponse), (status = 403, body = agent_fs_proto::error::ApiError), (status = 404, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn read_acl(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<PathQuery>,
) -> AppResult<Json<AclResponse>> {
    caller.require_admin()?;
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(get_acl(&state, tenant, &caller, &path).await?))
}

/// The carriers the caller can read, narrowed to the token's `paths` when it has them.
#[utoipa::path(
    get, path = "/v1/acl/readable-ids",
    responses((status = 200, body = agent_fs_proto::api::ReadableIdsResponse), (status = 403, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn readable_ids(
    State(state): State<AppState>,
    caller: Caller,
) -> AppResult<Json<ReadableIdsResponse>> {
    caller.require_read()?;
    let tenant = state.tenant_id(&caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, &caller).await?;
    let response = match (&caller.paths, readable) {
        (None, None) => ReadableIdsResponse {
            all: true,
            ids: Vec::new(),
            paths: None,
        },
        (None, Some(ids)) => ReadableIdsResponse {
            all: false,
            ids,
            paths: None,
        },
        (Some(allowed), readable) => ReadableIdsResponse {
            all: false,
            ids: readable_carriers_within_paths(&mut tx, tenant, readable.as_deref(), allowed)
                .await?,
            paths: Some(allowed.clone()),
        },
    };
    tx.commit().await?;
    Ok(Json(response))
}
