//! Results of keyed writes, replayed to a retry whose first attempt already succeeded.

use std::time::Duration;

use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::FsPath;
use axum::http::StatusCode;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, Need};
use super::audit::RequestContext;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::jobs::database_cutoff;

pub const REMEMBER_SQL: &str = "INSERT INTO idempotency_keys
     (tenant_id, key, actor, operation, paths, status, body)
 VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (tenant_id, key) DO NOTHING";

/// `$6` is the oldest `created_at` still replayed, computed first and bound (row-level
/// security index rule).
pub const RECALL_SQL: &str = "SELECT status, body FROM idempotency_keys
 WHERE tenant_id = $1 AND key = $2 AND actor = $3 AND operation = $4 AND paths = $5
   AND created_at > $6";

/// Errors that mean the system could not answer, not that the caller lacks access: they
/// propagate from the replay's access check instead of silently refusing the replay.
const SYSTEM_ERRORS: [ErrorCode; 2] = [ErrorCode::Internal, ErrorCode::Unavailable];

/// A keyed operation and the paths it names. A result is replayed only to a retry of the
/// same operation on the same paths.
#[derive(Debug, Clone, Copy)]
pub enum KeyedOperation<'a> {
    Put(&'a FsPath),
    /// Answers as a `PUT` does, but a `PUT` reusing its key is another operation.
    Append(&'a FsPath),
    Delete(&'a FsPath),
    Move {
        from: &'a FsPath,
        to: &'a FsPath,
    },
}

impl KeyedOperation<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Put(_) => "put",
            Self::Append(_) => "append",
            Self::Delete(_) => "delete",
            Self::Move { .. } => "move",
        }
    }

    pub fn paths(&self) -> Vec<&FsPath> {
        match *self {
            Self::Put(path) | Self::Append(path) | Self::Delete(path) => vec![path],
            Self::Move { from, to } => vec![from, to],
        }
    }

    /// A `PUT` or append writes through a final link; a delete or move acts on the link itself.
    fn follow_final(&self) -> FollowFinal {
        match self {
            Self::Put(_) | Self::Append(_) => FollowFinal::Yes,
            Self::Delete(_) | Self::Move { .. } => FollowFinal::No,
        }
    }

    fn stored_paths(&self) -> Vec<String> {
        self.paths()
            .into_iter()
            .map(|path| path.as_str().to_owned())
            .collect()
    }
}

pub fn to_json<T: Serialize>(value: &T) -> AppResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|error| AppError::internal(error.to_string()))
}

/// Records the answer to `operation`, which `request` carries a key for, in the operation's
/// transaction. A key that is already recorded refuses the operation (rolling it back), so
/// that its handler replays the first result: one key names one operation.
pub async fn remember(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    operation: KeyedOperation<'_>,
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
        .bind(operation.name())
        .bind(operation.stored_paths())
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

/// The result `request`'s caller recorded under its key for this same `operation` within the
/// retention window, provided the caller still has write access to every path it names.
/// Access is settled first, so a replay never answers where the operation itself would now
/// answer `not_found` or `forbidden`.
pub async fn recall(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    operation: KeyedOperation<'_>,
) -> AppResult<Option<Remembered>> {
    let Some(key) = request.idempotency_key else {
        return Ok(None);
    };
    let retention = Duration::from_secs(state.config.jobs.idempotency_retention_secs);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    if !still_writable(state, &mut tx, tenant, caller, operation).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let row: Option<(i16, Option<serde_json::Value>)> = sqlx::query_as(RECALL_SQL)
        .bind(tenant)
        .bind(key)
        .bind(&request.actor)
        .bind(operation.name())
        .bind(operation.stored_paths())
        .bind(cutoff)
        .fetch_optional(&mut *tx)
        .await?;
    tx.rollback().await?;
    row.map(|(status, body)| {
        let status = u16::try_from(status)
            .ok()
            .and_then(|status| StatusCode::from_u16(status).ok())
            .ok_or_else(|| AppError::internal(format!("stored status {status} is invalid")))?;
        Ok(Remembered { status, body })
    })
    .transpose()
}

/// Whether the caller passes the route and write checks on every path `operation` names. An
/// access answer (`forbidden`, `not_found`, a structural or link error) means no replay, so
/// the operation's own error stands; a system failure propagates, so a retry stays possible.
async fn still_writable(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    operation: KeyedOperation<'_>,
) -> AppResult<bool> {
    let max_hops = state.config.limits.max_link_hops;
    let mut access = Access::new(tenant, caller);
    for path in operation.paths() {
        let checked = match resolve(conn, tenant, path, operation.follow_final(), max_hops).await {
            Ok(resolved) => access.check(conn, &resolved, Need::Write).await.map(|_| ()),
            Err(error) => Err(error),
        };
        match checked {
            Ok(()) => {}
            Err(error) if SYSTEM_ERRORS.contains(&error.code) => return Err(error),
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}
