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
use crate::tenancy::load_stored_settings;

const MIN_KEEP_LAST: u32 = 1;

pub async fn get_settings(
    State(state): State<AppState>,
    caller: Caller,
) -> AppResult<Json<TenantSettings>> {
    caller.require_admin()?;
    let tenant = state.tenant_id(&caller).await?;
    Ok(Json(load_stored_settings(&state.db, tenant).await?))
}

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
            body.snapshots,
        )
        .await?,
    ))
}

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
