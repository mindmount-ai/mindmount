//! Results of keyed writes, replayed to a retry whose first attempt already succeeded.

use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use serde::{Deserialize, Serialize};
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
     (tenant_id, key, principal, operation, paths, status, body)
 VALUES ($1, $2, $3, $4, $5, $6, $7)
 ON CONFLICT (tenant_id, key) DO UPDATE
   SET principal = EXCLUDED.principal, operation = EXCLUDED.operation, paths = EXCLUDED.paths,
       status = EXCLUDED.status, body = EXCLUDED.body, created_at = now()
   WHERE idempotency_keys.created_at <= $8";

/// `$6` is the oldest `created_at` still replayed, computed first and bound (row-level
/// security index rule).
pub const RECALL_SQL: &str = "SELECT status AS outcome, body FROM idempotency_keys
 WHERE tenant_id = $1 AND key = $2 AND principal = $3 AND operation = $4 AND paths = $5
   AND created_at > $6";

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
    /// A delta write: answers as a `PUT` does, but a `PUT` reusing its key is another
    /// operation.
    Patch(&'a FsPath),
    Delete(&'a FsPath),
    Move {
        from: &'a FsPath,
        to: &'a FsPath,
    },
    /// A copy by reference to `to`. Its body is empty, so what it copies is part of the
    /// operation: the source and the source's tag (`x-mindmount-copy-source-if-match`), both
    /// recorded with the paths. Another source under the same key is another operation.
    Copy {
        from: &'a FsPath,
        to: &'a FsPath,
        source_tag: Option<&'a ETag>,
    },
}

impl KeyedOperation<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Put(_) => "put",
            Self::Patch(_) => "patch",
            Self::Delete(_) => "delete",
            Self::Move { .. } => "move",
            Self::Copy { .. } => "copy",
        }
    }

    pub fn paths(&self) -> Vec<&FsPath> {
        match *self {
            Self::Put(path) | Self::Patch(path) | Self::Delete(path) => vec![path],
            Self::Move { from, to } | Self::Copy { from, to, .. } => vec![from, to],
        }
    }

    /// The paths the operation writes, which a replay needs write access to: a copy only
    /// reads its source.
    fn written_paths(&self) -> Vec<&FsPath> {
        match *self {
            Self::Copy { to, .. } => vec![to],
            _ => self.paths(),
        }
    }

    /// The one path of an operation that names one, as a batch item does.
    fn single_path(&self) -> AppResult<&FsPath> {
        match *self {
            Self::Put(path) | Self::Patch(path) | Self::Delete(path) => Ok(path),
            Self::Move { .. } | Self::Copy { .. } => {
                Err(AppError::internal("a move or a copy names two paths"))
            }
        }
    }

    /// A `PUT` or a delta write writes through a final link; a delete or move acts on the
    /// link itself.
    fn follow_final(&self) -> FollowFinal {
        match self {
            Self::Put(_) | Self::Patch(_) | Self::Copy { .. } => FollowFinal::Yes,
            Self::Delete(_) | Self::Move { .. } => FollowFinal::No,
        }
    }

    /// The `paths` column: the paths the operation names, and for a copy its source's tag
    /// after them, so that a replay answers only the same copy.
    fn stored_paths(&self) -> Vec<String> {
        let paths = self
            .paths()
            .into_iter()
            .map(|path| path.as_str().to_owned());
        let source_tag = match self {
            Self::Copy { source_tag, .. } => source_tag.map(|tag| tag.as_str().to_owned()),
            _ => None,
        };
        paths.chain(source_tag).collect()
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
        .bind(&request.principal)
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

/// One keyed operation of a batch, as `record_changes_and_keys` records it: an operation on one path.
pub struct KeyRecord<'a> {
    pub key: Uuid,
    pub keyed: KeyedOperation<'a>,
    pub outcome: KeyedOutcome,
    pub body: Option<serde_json::Value>,
}

/// The columns of the keys insert of `CHANGES_AND_KEYS_SQL`, one entry per key.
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

/// A key recorded within retention, as the batch's prefetch statement reads it: who recorded
/// it, for which operation and paths, and the answer.
#[derive(Deserialize)]
pub(crate) struct RecordedRow {
    key: Uuid,
    principal: String,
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
    /// The keys among `rows`, which are recorded within retention. A key recorded for
    /// another caller, operation or paths is among them too, since it is taken. The caller
    /// decides access first, as `recall` does, before it answers with a recorded result.
    pub(crate) fn from_rows(rows: impl IntoIterator<Item = RecordedRow>) -> Self {
        Self {
            rows: rows.into_iter().map(|row| (row.key, row)).collect(),
        }
    }

    /// What `key` means for `principal`'s `keyed` operation.
    pub fn state(
        &self,
        key: Uuid,
        principal: &str,
        keyed: KeyedOperation<'_>,
    ) -> AppResult<KeyState> {
        let Some(row) = self.rows.get(&key) else {
            return Ok(KeyState::Free);
        };
        let same = row.principal == principal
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
        .bind(&op.ctx.principal)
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
    for path in keyed.written_paths() {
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
