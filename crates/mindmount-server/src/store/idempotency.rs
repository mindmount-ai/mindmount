//! Results of keyed writes, replayed to a retry whose first attempt already succeeded.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use mindmount_proto::path::FsPath;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, Need};
use super::audit::RequestContext;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult, DbContext};
use crate::jobs::database_cutoff;
use crate::store::ids::TenantId;
use crate::store::operation::Operation;

/// `$8` is the retention cutoff (`database_cutoff`). A key recorded at or before it is past
/// retention: `recall` no longer replays it, so it is free and names this operation. A key
/// recorded after it updates nothing, and the operation is refused.
pub const REMEMBER_SQL: &str = "INSERT INTO idempotency_keys
     (tenant_id, key, actor, operation, paths, status, body)
 VALUES ($1, $2, $3, $4, $5, $6, $7)
 ON CONFLICT (tenant_id, key) DO UPDATE
   SET actor = EXCLUDED.actor, operation = EXCLUDED.operation, paths = EXCLUDED.paths,
       status = EXCLUDED.status, body = EXCLUDED.body, created_at = now()
   WHERE idempotency_keys.created_at <= $8";

/// `$6` is the oldest `created_at` still replayed, computed first and bound (row-level
/// security index rule).
pub const RECALL_SQL: &str = "SELECT status AS outcome, body FROM idempotency_keys
 WHERE tenant_id = $1 AND key = $2 AND actor = $3 AND operation = $4 AND paths = $5
   AND created_at > $6";

/// `RECALL_SQL` for many keys at once, whatever operation each names: `$2` the keys, `$3` the
/// oldest `created_at` still replayed. A key recorded for another caller, operation or paths
/// is returned too, since it is taken.
pub const RECALL_KEYS_SQL: &str = "SELECT key, actor, operation, paths, status AS outcome, body
 FROM idempotency_keys
 WHERE tenant_id = $1 AND key = ANY($2) AND created_at > $3";

/// `REMEMBER_SQL` for many keyed operations of one path each, in one statement: `$2` the
/// keys, `$4` the operation names, `$5` the paths, `$6` the outcomes, `$7` the bodies, `$8`
/// the retention cutoff. A key recorded after the cutoff updates nothing.
pub const REMEMBER_KEYS_SQL: &str = "INSERT INTO idempotency_keys
     (tenant_id, key, actor, operation, paths, status, body)
 SELECT $1, r.key, $3, r.operation, ARRAY[r.path], r.status, r.body
 FROM unnest($2::uuid[], $4::text[], $5::text[], $6::smallint[], $7::jsonb[])
      AS r(key, operation, path, status, body)
 ON CONFLICT (tenant_id, key) DO UPDATE
   SET actor = EXCLUDED.actor, operation = EXCLUDED.operation, paths = EXCLUDED.paths,
       status = EXCLUDED.status, body = EXCLUDED.body, created_at = now()
   WHERE idempotency_keys.created_at <= $8";

/// A row of `RECALL_SQL`: the stored outcome code and the recorded body.
#[derive(sqlx::FromRow)]
struct RecalledRow {
    outcome: i16,
    body: Option<serde_json::Value>,
}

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

    /// The one path of an operation that names one, as a batch item does.
    fn single_path(&self) -> AppResult<&FsPath> {
        match *self {
            Self::Put(path) | Self::Append(path) | Self::Delete(path) => Ok(path),
            Self::Move { .. } => Err(AppError::internal("a move names two paths")),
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

/// How a keyed operation succeeded, which decides the answer a retry is replayed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyedOutcome {
    /// A new file, answered with its entry.
    Created,
    /// A changed file or a move, answered with its entry or the move's result.
    Updated,
    /// A removed file, answered without a body.
    Deleted,
}

/// The `status` column holds the HTTP status each outcome answers with.
const STORED_CREATED: i16 = 201;
const STORED_UPDATED: i16 = 200;
const STORED_DELETED: i16 = 204;

impl KeyedOutcome {
    fn stored(self) -> i16 {
        match self {
            Self::Created => STORED_CREATED,
            Self::Updated => STORED_UPDATED,
            Self::Deleted => STORED_DELETED,
        }
    }

    fn from_stored(stored: i16) -> AppResult<Self> {
        match stored {
            STORED_CREATED => Ok(Self::Created),
            STORED_UPDATED => Ok(Self::Updated),
            STORED_DELETED => Ok(Self::Deleted),
            _ => Err(AppError::internal(format!(
                "stored status {stored} is invalid"
            ))),
        }
    }
}

pub fn to_json<T: Serialize>(value: &T) -> AppResult<serde_json::Value> {
    serde_json::to_value(value)
        .map_err(|error| AppError::internal_from("encoding a value as JSON", error))
}

/// Records the answer to `keyed`, which `request` carries a key for, in the operation's
/// transaction. A key recorded within `retention` refuses the operation (rolling it back), so
/// that its handler replays the first result: one key names one operation. A key past
/// `retention` that the prune job has not deleted yet is replaced.
pub async fn remember(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    keyed: KeyedOperation<'_>,
    outcome: KeyedOutcome,
    body: Option<&serde_json::Value>,
    retention: Duration,
) -> AppResult<()> {
    let Some(key) = request.idempotency_key else {
        return Ok(());
    };
    let cutoff = database_cutoff(&mut *conn, retention).await?;
    let recorded = sqlx::query(REMEMBER_SQL)
        .bind(tenant)
        .bind(key)
        .bind(&request.actor)
        .bind(keyed.name())
        .bind(keyed.stored_paths())
        .bind(outcome.stored())
        .bind(body)
        .bind(cutoff)
        .execute(&mut *conn)
        .await
        .db("remember")?
        .rows_affected();
    if recorded == 0 {
        return Err(AppError::version_conflict("idempotency key already used"));
    }
    Ok(())
}

/// One keyed operation of a batch, as `remember_keys` records it: an operation on one path.
pub struct KeyRecord<'a> {
    pub key: Uuid,
    pub keyed: KeyedOperation<'a>,
    pub outcome: KeyedOutcome,
    pub body: Option<serde_json::Value>,
}

/// `remember` for many keyed operations of one request in one statement. A key recorded
/// within `retention` (by another request meanwhile) refuses them all, as `remember` refuses
/// one; the caller then records them one by one.
pub async fn remember_keys(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    records: &[KeyRecord<'_>],
    cutoff: DateTime<Utc>,
) -> AppResult<()> {
    if records.is_empty() {
        return Ok(());
    }
    let columns = KeyColumns::new(records)?;
    let recorded = sqlx::query(REMEMBER_KEYS_SQL)
        .bind(tenant)
        .bind(&columns.keys)
        .bind(&request.actor)
        .bind(&columns.operations)
        .bind(&columns.paths)
        .bind(&columns.outcomes)
        .bind(&columns.bodies)
        .bind(cutoff)
        .execute(&mut *conn)
        .await
        .db("remember_keys")?
        .rows_affected();
    check_keys_recorded(recorded, records.len())
}

/// The columns of `REMEMBER_KEYS_SQL`'s `unnest`, one entry per key.
pub struct KeyColumns<'a> {
    pub keys: Vec<Uuid>,
    pub operations: Vec<&'a str>,
    pub paths: Vec<&'a str>,
    pub outcomes: Vec<i16>,
    pub bodies: Vec<Option<&'a serde_json::Value>>,
}

impl<'a> KeyColumns<'a> {
    pub fn new(records: &'a [KeyRecord<'_>]) -> AppResult<Self> {
        Ok(Self {
            keys: records.iter().map(|record| record.key).collect(),
            operations: records.iter().map(|record| record.keyed.name()).collect(),
            paths: records
                .iter()
                .map(|record| record.keyed.single_path().map(FsPath::as_str))
                .collect::<AppResult<_>>()?,
            outcomes: records
                .iter()
                .map(|record| record.outcome.stored())
                .collect(),
            bodies: records.iter().map(|record| record.body.as_ref()).collect(),
        })
    }
}

/// A key recorded within retention is left as it is, so fewer rows written than keys means
/// another request used one first.
pub fn check_keys_recorded(recorded: u64, expected: usize) -> AppResult<()> {
    if recorded != expected as u64 {
        return Err(AppError::version_conflict("idempotency key already used"));
    }
    Ok(())
}

/// A row of `RECALL_KEYS_SQL`.
#[derive(sqlx::FromRow)]
struct RecordedRow {
    key: Uuid,
    actor: String,
    operation: String,
    paths: Vec<String>,
    outcome: i16,
    body: Option<serde_json::Value>,
}

/// What a key means for an operation that carries it.
pub enum KeyState {
    /// Not recorded within retention: the operation records it.
    Free,
    /// Recorded for this same operation by the same caller: its answer.
    Recorded(Remembered),
    /// Recorded for something else: the operation is refused, as `remember` refuses it.
    Taken,
}

/// The keys recorded within retention among those a batch carries, read in one query.
#[derive(Default)]
pub struct RecordedKeys {
    rows: HashMap<Uuid, RecordedRow>,
}

impl RecordedKeys {
    /// What `key` means for `actor`'s `keyed` operation.
    pub fn state(&self, key: Uuid, actor: &str, keyed: KeyedOperation<'_>) -> AppResult<KeyState> {
        let Some(row) = self.rows.get(&key) else {
            return Ok(KeyState::Free);
        };
        let same = row.actor == actor
            && row.operation == keyed.name()
            && row.paths == keyed.stored_paths();
        if !same {
            return Ok(KeyState::Taken);
        }
        Ok(KeyState::Recorded(Remembered {
            outcome: KeyedOutcome::from_stored(row.outcome)?,
            body: row.body.clone(),
        }))
    }
}

/// The rows of `keys` recorded after `cutoff` (`database_cutoff` of the retention). The
/// caller decides access first, as `recall` does, before it answers with a recorded result.
pub async fn recall_keys(
    conn: &mut PgConnection,
    tenant: TenantId,
    keys: &[Uuid],
    cutoff: DateTime<Utc>,
) -> AppResult<RecordedKeys> {
    if keys.is_empty() {
        return Ok(RecordedKeys::default());
    }
    let rows: Vec<RecordedRow> = sqlx::query_as(RECALL_KEYS_SQL)
        .bind(tenant)
        .bind(keys)
        .bind(cutoff)
        .fetch_all(&mut *conn)
        .await
        .db("recall_keys")?;
    Ok(RecordedKeys {
        rows: rows.into_iter().map(|row| (row.key, row)).collect(),
    })
}

/// A recorded answer: how the operation succeeded, and its JSON body if it had one.
pub struct Remembered {
    pub outcome: KeyedOutcome,
    pub body: Option<serde_json::Value>,
}

/// The result `op`'s caller recorded under its key for this same `keyed` operation within the
/// retention window, provided the caller still has write access to every path it names.
/// Access is settled first, so a replay never answers where the operation itself would now
/// answer `not_found` or `forbidden`.
pub async fn recall(
    state: &AppState,
    op: &Operation,
    keyed: KeyedOperation<'_>,
) -> AppResult<Option<Remembered>> {
    let Some(key) = op.ctx.idempotency_key else {
        return Ok(None);
    };
    let retention = state.config.jobs.idempotency_retention;
    let mut tx = state.db.tenant_read_tx(op.tenant).await?;
    if !still_writable(state, &mut tx, op.tenant, &op.caller, keyed).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let cutoff = database_cutoff(&mut tx, retention).await?;
    let row: Option<RecalledRow> = sqlx::query_as(RECALL_SQL)
        .bind(op.tenant)
        .bind(key)
        .bind(&op.ctx.actor)
        .bind(keyed.name())
        .bind(keyed.stored_paths())
        .bind(cutoff)
        .fetch_optional(&mut *tx)
        .await
        .db("recall")?;
    tx.rollback().await?;
    row.map(|row| {
        Ok(Remembered {
            outcome: KeyedOutcome::from_stored(row.outcome)?,
            body: row.body,
        })
    })
    .transpose()
}

/// Whether the caller passes the route and write checks on every path `keyed` names. An
/// access answer (`forbidden`, `not_found`, a structural or link error) means no replay, so
/// the operation's own error stands; a system failure propagates, so a retry stays possible.
async fn still_writable(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    keyed: KeyedOperation<'_>,
) -> AppResult<bool> {
    let max_hops = state.config.limits.links.max_link_hops;
    let mut access = Access::new(tenant, caller);
    for path in keyed.paths() {
        match check_writable(conn, &mut access, path, keyed.follow_final(), max_hops).await {
            Ok(()) => {}
            Err(error) if error.is_system_failure() => return Err(error),
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}

/// The route and write checks on one path of a keyed operation.
async fn check_writable(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    path: &FsPath,
    follow: FollowFinal,
    max_hops: u8,
) -> AppResult<()> {
    let resolved = resolve(conn, access.tenant, path, follow, max_hops).await?;
    access.check(conn, &resolved, Need::Write).await?;
    Ok(())
}
