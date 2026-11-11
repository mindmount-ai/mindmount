use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use mindmount_proto::api::{ChangesResponse, RestoreRequest, VersionsResponse};
use mindmount_proto::types::ChangeOp;
use mindmount_proto::wire::{ChangesQuery, VersionsQuery};

use super::extract::{ApiJson, ApiQuery, Mutation, ReadScope, Tenant, parse_query_path};
use super::responses::entry_response;
use crate::app::AppState;
use crate::config::bounded;
use crate::error::AppResult;
use crate::openapi::error_responses::{BadRequest, Conflict, NotFound};
use crate::openapi::params::{ContextHeader, QueryPath};
use crate::store::history::{ChangesFilter, VersionsPage, list_changes, list_versions, restore};

const DEFAULT_CHANGES_LIMIT: usize = 100;
const MAX_CHANGES_LIMIT: usize = 1_000;
const DEFAULT_VERSIONS_LIMIT: usize = 100;
const MAX_VERSIONS_LIMIT: usize = 1_000;

#[utoipa::path(
    get, path = "/v1/changes",
    params(QueryPath, ("recursive" = Option<bool>, Query), ("since" = Option<String>, Query, description = "RFC 3339 timestamp"), ("until" = Option<String>, Query, description = "RFC 3339 timestamp"), ("actor" = Option<String>, Query), ("op" = Option<ChangeOp>, Query), ("cursor" = Option<i64>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, body = mindmount_proto::api::ChangesResponse), BadRequest, NotFound, (status = 503, description = "The query ran out of the search time budget; narrow it and retry", body = mindmount_proto::error::ApiError)),
    tag = "history"
)]
pub async fn changes_handler(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    ApiQuery(query): ApiQuery<ChangesQuery<String>>,
) -> AppResult<Json<ChangesResponse>> {
    let filter = ChangesFilter {
        path: parse_query_path(&query.path)?,
        recursive: query.recursive,
        since: query.since,
        until: query.until,
        actor: query.actor,
        op: query.op,
        cursor: query.cursor,
        limit: bounded(query.limit, DEFAULT_CHANGES_LIMIT, MAX_CHANGES_LIMIT),
    };
    Ok(Json(list_changes(&state, tenant, &caller, &filter).await?))
}

#[utoipa::path(
    get, path = "/v1/versions",
    params(("path" = Option<String>, Query, description = "Exactly one of `path` and `node_id`"), ("node_id" = Option<String>, Query, format = Uuid), ("cursor" = Option<i64>, Query, description = "A previous page's `next_cursor`: versions older than that change"), ("limit" = Option<usize>, Query, description = "Page size: default 100, at most 1000")),
    responses((status = 200, body = mindmount_proto::api::VersionsResponse), BadRequest, NotFound),
    tag = "history"
)]
pub async fn versions_handler(
    State(state): State<AppState>,
    ReadScope(Tenant { id: tenant, caller }): ReadScope,
    ApiQuery(query): ApiQuery<VersionsQuery<String>>,
) -> AppResult<Json<VersionsResponse>> {
    let path = query.path.as_deref().map(parse_query_path).transpose()?;
    let page = VersionsPage {
        cursor: query.cursor,
        limit: bounded(query.limit, DEFAULT_VERSIONS_LIMIT, MAX_VERSIONS_LIMIT),
    };
    Ok(Json(
        list_versions(&state, tenant, &caller, path.as_ref(), query.node_id, &page).await?,
    ))
}

#[utoipa::path(
    post, path = "/v1/restore",
    params(ContextHeader),
    request_body = mindmount_proto::api::RestoreRequest,
    responses((status = 200, body = mindmount_proto::types::EntryMeta), (status = 400, description = "Restore in place, but the file has no current path the caller may use (set `path`), or the body is malformed or has an unknown field", body = mindmount_proto::error::ApiError), NotFound, Conflict, (status = 412, description = "In place: the file changed, or another file took its path, since the snapshot was read", body = mindmount_proto::error::ApiError)),
    tag = "history"
)]
pub async fn restore_handler(
    State(state): State<AppState>,
    Mutation(op): Mutation,
    ApiJson(body): ApiJson<RestoreRequest>,
) -> AppResult<Response> {
    let entry = restore(&state, &op, &body).await?;
    Ok(entry_response(StatusCode::OK, entry))
}
