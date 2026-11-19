use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mindmount_proto::api::{
    AclResponse, AnchorsResponse, CreateLinkRequest, PutAnchorRequest, ReadableIdsResponse,
    SetAclRequest, TenantSettings,
};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::{AnchorsQuery, PathQuery};

use super::extract::{
    AdminMutation, AdminScope, ApiJson, ApiQuery, Mutation, ReadScope, Tenant, parse_query_path,
};
use super::headers::if_match_passes;
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::bounded;
use crate::error::{AppError, AppResult};
use crate::openapi::error_responses::{
    BadRequest, Conflict, Forbidden, NotFound, PreconditionFailed,
};
use crate::openapi::params::{ContextHeader, QueryPath};
use crate::store::access::check_requested_path;
use crate::store::acl::{get_acl, get_readable_ids, remove_acl, set_acl};
use crate::store::anchors::{AnchorsPage, delete_anchor, list_anchors, put_anchor};
use crate::store::history_policy::PolicySetting;
use crate::store::links::{create_link, delete_link};
use crate::store::settings as tenant_settings;

/// Settings apply to every path, so they address the root: a token limited to some `paths`
/// may not read or change them (spec, scope table: `fs:admin` never bypasses `paths`).
fn check_whole_tenant(caller: &Caller) -> AppResult<()> {
    check_requested_path(caller, &FsPath::root())
}

#[utoipa::path(
    get, path = "/v1/tenant/settings",
    responses((status = 200, body = mindmount_proto::api::TenantSettings, headers(("etag" = String, description = "The settings' tag, for If-Match on a PUT"))), Forbidden),
    tag = "admin"
)]
pub async fn get_settings(
    State(state): State<AppState>,
    AdminScope(Tenant {
        id: tenant, caller, ..
    }): AdminScope,
) -> AppResult<Response> {
    check_whole_tenant(&caller)?;
    Ok(settings_response(
        tenant_settings::get(&state.db, tenant).await?,
    ))
}

#[utoipa::path(
    put, path = "/v1/tenant/settings",
    params(("if-match" = Option<String>, Header, description = "Store only if the settings still have this ETag; 412 otherwise")),
    request_body = mindmount_proto::api::TenantSettings,
    responses((status = 200, body = mindmount_proto::api::TenantSettings, headers(("etag" = String, description = "The stored settings' tag"))), BadRequest, Forbidden, PreconditionFailed),
    tag = "admin"
)]
pub async fn put_settings(
    State(state): State<AppState>,
    AdminScope(Tenant {
        id: tenant, caller, ..
    }): AdminScope,
    headers: HeaderMap,
    ApiJson(settings): ApiJson<TenantSettings>,
) -> AppResult<Response> {
    check_whole_tenant(&caller)?;
    let swap_from = if headers.contains_key(header::IF_MATCH) {
        let (current, stored) = tenant_settings::get_stored(&state.db, tenant).await?;
        if !if_match_passes(&headers, &tenant_settings::settings_etag(&current))? {
            return Err(AppError::settings_changed_since_read());
        }
        Some(stored)
    } else {
        None
    };
    tenant_settings::put(
        &state,
        tenant,
        &caller.principal,
        &settings,
        swap_from.as_ref(),
    )
    .await?;
    Ok(settings_response(settings))
}

/// The settings as JSON, with the `ETag` a later `PUT` names in `If-Match`.
fn settings_response(settings: TenantSettings) -> Response {
    let etag = tenant_settings::settings_etag(&settings);
    let mut response = Json(settings).into_response();
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(etag.as_str()).expect("a settings tag is ASCII"),
    );
    response
}

#[utoipa::path(
    put, path = "/v1/acl",
    params(ContextHeader),
    request_body = mindmount_proto::api::SetAclRequest,
    responses((status = 200, body = mindmount_proto::api::AclResponse), BadRequest, Forbidden, NotFound),
    tag = "admin"
)]
pub async fn put_acl(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiJson(body): ApiJson<SetAclRequest>,
) -> AppResult<Json<AclResponse>> {
    check_requested_path(&op.caller, &body.path)?;
    Ok(Json(set_acl(&state, &op, &body.path, &body.entries).await?))
}

#[utoipa::path(
    delete, path = "/v1/acl",
    params(QueryPath, ContextHeader),
    responses((status = 204, description = "The path inherits its ACL again"), BadRequest, Forbidden, NotFound),
    tag = "admin"
)]
pub async fn delete_acl(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiQuery(query): ApiQuery<PathQuery<String>>,
) -> AppResult<StatusCode> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&op.caller, &path)?;
    remove_acl(&state, &op, &path).await?;
    Ok(StatusCode::NO_CONTENT)
}

const DEFAULT_ANCHORS_LIMIT: usize = 100;

/// The anchors at or below `path`, with their history policy and history size.
#[utoipa::path(
    get, path = "/v1/anchors",
    params(QueryPath, ("cursor" = Option<String>, Query, description = "The `next_cursor` of the previous page"), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::api::AnchorsResponse), BadRequest, Forbidden),
    tag = "admin"
)]
pub async fn list_anchors_handler(
    State(state): State<AppState>,
    AdminScope(Tenant {
        id: tenant, caller, ..
    }): AdminScope,
    ApiQuery(query): ApiQuery<AnchorsQuery<String>>,
) -> AppResult<Json<AnchorsResponse>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    let cursor = query.cursor.as_deref().map(parse_query_path).transpose()?;
    let page = AnchorsPage {
        path: &path,
        cursor: cursor.as_ref(),
        limit: bounded(
            query.limit,
            DEFAULT_ANCHORS_LIMIT,
            state.config.limits.listing.list_max,
        ),
    };
    Ok(Json(list_anchors(&state, tenant, page).await?))
}

#[utoipa::path(
    put, path = "/v1/anchors",
    params(ContextHeader),
    request_body = mindmount_proto::api::PutAnchorRequest,
    responses((status = 200, body = mindmount_proto::types::EntryMeta), BadRequest, Forbidden, Conflict),
    tag = "admin"
)]
pub async fn put_anchor_handler(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiJson(body): ApiJson<PutAnchorRequest>,
) -> AppResult<Json<EntryMeta>> {
    check_requested_path(&op.caller, &body.path)?;
    let setting = PolicySetting::from_request(body.history, body.window_days)?;
    Ok(Json(put_anchor(&state, &op, &body.path, setting).await?))
}

#[utoipa::path(
    delete, path = "/v1/anchors",
    params(QueryPath, ContextHeader),
    responses((status = 204, description = "Anchor removed; one with a history start or end stays as an inherit anchor, its ACL and policy cleared"), BadRequest, Forbidden, NotFound),
    tag = "admin"
)]
pub async fn delete_anchor_handler(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiQuery(query): ApiQuery<PathQuery<String>>,
) -> AppResult<StatusCode> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&op.caller, &path)?;
    delete_anchor(&state, &op, &path).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post, path = "/v1/links",
    params(ContextHeader),
    request_body = mindmount_proto::api::CreateLinkRequest,
    responses((status = 201, body = mindmount_proto::types::EntryMeta), BadRequest, Forbidden, Conflict),
    tag = "admin"
)]
pub async fn create_link_handler(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiJson(body): ApiJson<CreateLinkRequest>,
) -> AppResult<(StatusCode, Json<EntryMeta>)> {
    check_requested_path(&op.caller, &body.path)?;
    check_requested_path(&op.caller, &body.target)?;
    let entry = create_link(&state, &op, &body.path, &body.target, body.traverse).await?;
    Ok((StatusCode::CREATED, Json(entry)))
}

#[utoipa::path(
    delete, path = "/v1/links",
    params(QueryPath, ContextHeader),
    responses((status = 204, description = "Link removed"), BadRequest, Forbidden, NotFound),
    tag = "admin"
)]
pub async fn delete_link_handler(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiQuery(query): ApiQuery<PathQuery<String>>,
) -> AppResult<StatusCode> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&op.caller, &path)?;
    delete_link(&state, &op, &path).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get, path = "/v1/acl",
    params(QueryPath),
    responses((status = 200, body = mindmount_proto::api::AclResponse), BadRequest, Forbidden, NotFound),
    tag = "admin"
)]
pub async fn read_acl(
    State(state): State<AppState>,
    AdminScope(Tenant {
        id: tenant, caller, ..
    }): AdminScope,
    ApiQuery(query): ApiQuery<PathQuery<String>>,
) -> AppResult<Json<AclResponse>> {
    let path = parse_query_path(&query.path)?;
    check_requested_path(&caller, &path)?;
    Ok(Json(get_acl(&state, tenant, &caller, &path).await?))
}

/// The carriers the caller can read, narrowed to the token's `paths` when it has them.
#[utoipa::path(
    get, path = "/v1/acl/readable-ids",
    responses((status = 200, body = mindmount_proto::api::ReadableIdsResponse), Forbidden),
    tag = "admin"
)]
pub async fn readable_ids(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
) -> AppResult<Json<ReadableIdsResponse>> {
    Ok(Json(get_readable_ids(&state, tenant, &caller).await?))
}
