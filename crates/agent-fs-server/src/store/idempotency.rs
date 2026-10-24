//! Results of keyed writes, replayed to a retry whose first attempt already succeeded.

use std::time::Duration;

use agent_fs_proto::path::FsPath;
use axum::http::StatusCode;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, check};
use super::audit::RequestContext;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::jobs::database_cutoff;

pub const REMEMBER_SQL: &str = "INSERT INTO idempotency_keys (tenant_id, key, actor, status, body)
 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (tenant_id, key) DO NOTHING";

/// `$4` is the oldest `created_at` still replayed, computed first and bound (row-level
/// security index rule).
pub const RECALL_SQL: &str = "SELECT status, body FROM idempotency_keys
 WHERE tenant_id = $1 AND key = $2 AND actor = $3 AND created_at > $4";

pub fn to_json<T: Serialize>(value: &T) -> AppResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|error| AppError::internal(error.to_string()))
}

/// Records the answer to the operation `request` carries a key for, in the operation's
/// transaction. A key that is already recorded refuses the operation (rolling it back), so
/// that its handler replays the first result: one key names one operation.
pub async fn remember(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    status: StatusCode,
    body: Option<&serde_json::Value>,
) -> AppResult<()> {
    let Some(key) = request.idempotency_key else {
        return Ok(());
    };
    let inserted = sqlx::query(REMEMBER_SQL)
        .bind(tenant)
        .bind(key)
        .bind(&request.actor)
        .bind(status.as_u16() as i16)
        .bind(body)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    if inserted == 0 {
        return Err(AppError::version_conflict("idempotency key already used"));
    }
    Ok(())
}

/// A recorded answer: its status, and its JSON body if it had one.
pub struct Remembered {
    pub status: StatusCode,
    pub body: Option<serde_json::Value>,
}

/// The paths a replayed answer names, resolved the way the operation resolved them.
pub struct Revealed<'a> {
    pub paths: &'a [&'a FsPath],
    pub follow: FollowFinal,
}

/// The result `request`'s caller recorded under its key within `retention`, provided the
/// caller still has write access to every path the result names. Access is settled first,
/// so a replay never answers where the operation itself would now answer `not_found` or
/// `forbidden`.
pub async fn recall(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    revealed: &Revealed<'_>,
) -> AppResult<Option<Remembered>> {
    let Some(key) = request.idempotency_key else {
        return Ok(None);
    };
    let retention = Duration::from_secs(state.config.jobs.idempotency_retention_secs);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    if !still_writable(state, &mut tx, tenant, caller, revealed).await {
        tx.rollback().await?;
        return Ok(None);
    }
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let row: Option<(i16, Option<serde_json::Value>)> = sqlx::query_as(RECALL_SQL)
        .bind(tenant)
        .bind(key)
        .bind(&request.actor)
        .bind(cutoff)
        .fetch_optional(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(row.map(|(status, body)| Remembered {
        status: StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK),
        body,
    }))
}

/// Whether the caller passes the route and write checks on every revealed path. Any failure
/// means no replay, so the operation's own error stands rather than this check's.
async fn still_writable(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    revealed: &Revealed<'_>,
) -> bool {
    let max_hops = state.config.limits.max_link_hops;
    for path in revealed.paths {
        let Ok(resolved) = resolve(conn, tenant, path, revealed.follow, max_hops).await else {
            return false;
        };
        if check(conn, tenant, caller, &resolved, Need::Write)
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}
