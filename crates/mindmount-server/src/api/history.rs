use axum::Json;
use axum::extract::State;
use mindmount_proto::api::{
    ChangesResponse, PurgeRequest, PurgeResponse, RestoreRequest, RestoreResponse, VersionsResponse,
};
use mindmount_proto::types::ChangeOp;
use mindmount_proto::wire::{ChangesQuery, VersionsQuery};

use super::extract::{
    AdminMutation, ApiJson, ApiQuery, HistoryScope, Mutation, RestoreMutation, Tenant,
    parse_query_path,
};
use crate::app::AppState;
use crate::config::bounded;
use crate::error::{AppError, AppResult};
use crate::openapi::error_responses::{
    BadRequest, Conflict, Forbidden, NotFound, PayloadTooLarge, PreconditionFailed, Unavailable,
};
use crate::openapi::params::QueryPath;
use crate::store::access::check_requested_path;
use crate::store::history::{
    ChangesFilter, VersionsFilter, VersionsOf, list_changes, list_versions,
};
use crate::store::purge::purge;
use crate::store::restore::restore;

const DEFAULT_CHANGES_LIMIT: usize = 100;
const MAX_CHANGES_LIMIT: usize = 1_000;
const DEFAULT_VERSIONS_LIMIT: usize = 100;
const MAX_VERSIONS_LIMIT: usize = 1_000;

#[utoipa::path(
    get, path = "/v1/changes",
    params(QueryPath, ("recursive" = Option<bool>, Query), ("since" = Option<String>, Query, description = "RFC 3339 timestamp"), ("until" = Option<String>, Query, description = "RFC 3339 timestamp"), ("principal" = Option<String>, Query), ("actor" = Option<String>, Query), ("op" = Option<ChangeOp>, Query), ("cursor" = Option<i64>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::api::ChangesResponse), BadRequest, Forbidden, NotFound, (status = 503, description = "The query ran out of the search time budget; narrow it and retry", body = mindmount_proto::error::ApiError)),
    tag = "history"
)]
pub async fn changes_handler(
    State(state): State<AppState>,
    HistoryScope(Tenant {
        id: tenant, caller, ..
    }): HistoryScope,
    ApiQuery(query): ApiQuery<ChangesQuery<String>>,
) -> AppResult<Json<ChangesResponse>> {
    let filter = ChangesFilter {
        path: parse_query_path(&query.path)?,
        recursive: query.recursive,
        since: query.since,
        until: query.until,
        principal: query.principal,
        actor: query.actor,
        op: query.op,
        cursor: query.cursor,
        limit: bounded(query.limit, DEFAULT_CHANGES_LIMIT, MAX_CHANGES_LIMIT),
    };
    Ok(Json(list_changes(&state, tenant, &caller, &filter).await?))
}

#[utoipa::path(
    get, path = "/v1/versions",
    params(("path" = Option<String>, Query, description = "The file now at this path; or give node_id"), ("node_id" = Option<uuid::Uuid>, Query, description = "A file by id, a deleted one too; or give path"), ("cursor" = Option<i64>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::api::VersionsResponse), BadRequest, Forbidden, NotFound),
    tag = "history"
)]
pub async fn versions_handler(
    State(state): State<AppState>,
    HistoryScope(Tenant {
        id: tenant, caller, ..
    }): HistoryScope,
    ApiQuery(query): ApiQuery<VersionsQuery<String>>,
) -> AppResult<Json<VersionsResponse>> {
    let file = match (query.path, query.node_id) {
        (Some(path), None) => VersionsOf::Path(parse_query_path(&path)?),
        (None, Some(node_id)) => VersionsOf::Node(node_id),
        _ => return Err(AppError::invalid_request("give either path or node_id")),
    };
    let filter = VersionsFilter {
        file,
        cursor: query.cursor,
        limit: bounded(query.limit, DEFAULT_VERSIONS_LIMIT, MAX_VERSIONS_LIMIT),
    };
    Ok(Json(list_versions(&state, tenant, &caller, &filter).await?))
}

#[utoipa::path(
    post, path = "/v1/restore",
        request_body = mindmount_proto::api::RestoreRequest,
    responses((status = 200, body = mindmount_proto::api::RestoreResponse), BadRequest, Forbidden, NotFound, Conflict, PreconditionFailed, Unavailable),
    tag = "history"
)]
pub async fn restore_handler(
    State(state): State<AppState>,
    RestoreMutation(Mutation(op)): RestoreMutation,
    ApiJson(body): ApiJson<RestoreRequest>,
) -> AppResult<Json<RestoreResponse>> {
    Ok(Json(restore(&state, &op, &body).await?))
}

/// Removes the past under a path: never a file's present version, never an open folder row.
#[utoipa::path(
    post, path = "/v1/history/purge",
        request_body = mindmount_proto::api::PurgeRequest,
    responses((status = 200, body = mindmount_proto::api::PurgeResponse), BadRequest, Forbidden, NotFound, PayloadTooLarge),
    tag = "history"
)]
pub async fn purge_handler(
    State(state): State<AppState>,
    AdminMutation(Mutation(op)): AdminMutation,
    ApiJson(body): ApiJson<PurgeRequest>,
) -> AppResult<Json<PurgeResponse>> {
    check_requested_path(&op.caller, &body.path)?;
    Ok(Json(purge(&state, &op, &body).await?))
}
