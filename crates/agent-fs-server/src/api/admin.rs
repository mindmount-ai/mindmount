use agent_fs_proto::api::{
    AclResponse, CreateLinkRequest, PutAnchorRequest, ReadableIdsResponse, SetAclRequest,
    TenantSettings,
};
use agent_fs_proto::types::EntryMeta;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;

use super::extract::{AdminMutation, AdminScope, Mutation, ReadScope, Tenant};
use super::headers::{PathQuery, parse_query_path};
use crate::app::AppState;
use crate::error::{AppError, AppResult};
use crate::store::access::check_requested_path;
use crate::store::acl::{get_acl, remove_acl, set_acl};
use crate::store::anchors::{delete_anchor, put_anchor};
use crate::store::links::{create_link, delete_link};
use crate::store::node::SnapshotPolicy;
use crate::store::settings as tenant_settings;
use crate::tenancy;

#[utoipa::path(
    get, path = "/v1/tenant/settings",
    responses((status = 200, body = agent_fs_proto::api::TenantSettings), (status = 403, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn get_settings(
    State(state): State<AppState>,
    AdminScope(Tenant { id: tenant, .. }): AdminScope,
) -> AppResult<Json<TenantSettings>> {
    Ok(Json(tenant_settings::get(&state.db, tenant).await?))
}

#[utoipa::path(
    put, path = "/v1/tenant/settings",
    request_body = agent_fs_proto::api::TenantSettings,
    responses((status = 200, body = agent_fs_proto::api::TenantSettings), (status = 400, body = agent_fs_proto::error::ApiError), (status = 403, body = agent_fs_proto::error::ApiError)),
    tag = "admin"
)]
pub async fn put_settings(
    State(state): State<AppState>,
    AdminScope(Tenant { id: tenant, .. }): AdminScope,
    body: Result<Json<TenantSettings>, JsonRejection>,
) -> AppResult<Json<TenantSettings>> {
    let Json(settings) = body.map_err(|rejection| {
        AppError::invalid_request(format!("invalid settings: {}", rejection.body_text()))
    })?;
    tenant_settings::put(&state, tenant, &settings).await?;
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
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Json(body): Json<SetAclRequest>,
) -> AppResult<Json<AclResponse>> {
    check_requested_path(&caller, &body.path)?;
    Ok(Json(
        set_acl(&state, tenant, &caller, &ctx, &body.path, &body.entries).await?,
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
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    remove_acl(&state, tenant, &caller, &ctx, &path).await?;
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
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Json(body): Json<PutAnchorRequest>,
) -> AppResult<Json<EntryMeta>> {
    check_requested_path(&caller, &body.path)?;
    Ok(Json(
        put_anchor(
            &state,
            tenant,
            &caller,
            &ctx,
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
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    delete_anchor(&state, tenant, &caller, &ctx, &path).await?;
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
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Json(body): Json<CreateLinkRequest>,
) -> AppResult<(StatusCode, Json<EntryMeta>)> {
    check_requested_path(&caller, &body.path)?;
    check_requested_path(&caller, &body.target)?;
    let entry = create_link(
        &state,
        tenant,
        &caller,
        &ctx,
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
    AdminMutation(Mutation {
        tenant: Tenant { id: tenant, caller },
        ctx,
    }): AdminMutation,
    Query(query): Query<PathQuery>,
) -> AppResult<StatusCode> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    delete_link(&state, tenant, &caller, &ctx, &path).await?;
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
    AdminScope(Tenant { id: tenant, caller }): AdminScope,
    Query(query): Query<PathQuery>,
) -> AppResult<Json<AclResponse>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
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
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
) -> AppResult<Json<ReadableIdsResponse>> {
    Ok(Json(
        tenancy::readable_ids(&state.db, tenant, &caller).await?,
    ))
}
