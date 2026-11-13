use axum::Json;
use axum::extract::State;
use mindmount_proto::api::ChangesResponse;
use mindmount_proto::types::ChangeOp;
use mindmount_proto::wire::ChangesQuery;

use super::extract::{ApiQuery, ReadScope, Tenant, parse_query_path};
use crate::app::AppState;
use crate::config::bounded;
use crate::error::AppResult;
use crate::openapi::error_responses::{BadRequest, NotFound};
use crate::openapi::params::QueryPath;
use crate::store::history::{ChangesFilter, list_changes};

const DEFAULT_CHANGES_LIMIT: usize = 100;
const MAX_CHANGES_LIMIT: usize = 1_000;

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
