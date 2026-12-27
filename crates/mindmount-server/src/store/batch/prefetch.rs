//! What a batch's checks read before its write, in one statement: each read was its own round
//! trip, and a batch's cost is mostly its round trips.

use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::ids::{CarrierId, NodeId};
use mindmount_proto::path::FsPath;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{AppError, AppResult, DbContext};
use crate::store::access::Readable;
use crate::store::idempotency::{RecordedKeys, RecordedRow};
use crate::store::ids::TenantId;
use crate::store::node::LockedFile;
use crate::store::write::{
    NodeBelow, NodeBelowRow, below_bounds, nodes_below_sql, preferred_carriers,
};

const BELOW: &str = "below";
const LOCKED: &str = "locked";
const KEY: &str = "key";
const LINK: &str = "link";

/// The batch's reads, one CTE each, every row tagged with its kind and carried as `jsonb`:
/// - `below`: the `nodes_below_sql!` statement unchanged (`$1` to `$5`);
/// - `locked`: each file in `$6` as `locked_file` reads one (its version, chunk ids and
///   newest version in its history), row-locked as `locked_file` locks one. The final
///   `SELECT` reads the CTE, so its rows are locked;
/// - `recalled`: the keys in `$7` recorded within the retention `$8`. The cutoff is a scalar
///   sub-select, so under row-level security the `idempotency_keys` index still applies; a
///   key recorded for another caller, operation or paths is returned too, since it is taken;
/// - `links`: the links to the files in `$9`, which the foreign-key cascade removes with them.
///
/// An empty array reads nothing, so one statement serves every batch.
pub const BATCH_PREFETCH_SQL: &str = concat!(
    "WITH below AS (",
    nodes_below_sql!(),
    "),
     locked AS (
         SELECT id, version, chunk_ids, history_change_id, moved_in_tags, moved_in_version
         FROM nodes
         WHERE tenant_id = $1 AND id = ANY($6::uuid[]) FOR UPDATE
     ),
     recalled AS (
         SELECT key, principal, operation, paths, status AS outcome, body FROM idempotency_keys
         WHERE tenant_id = $1 AND key = ANY($7::uuid[])
           AND created_at > (SELECT now() - $8::interval)
     ),
     links AS (
         SELECT id, path, acl_node_id, target_id FROM nodes
         WHERE tenant_id = $1 AND target_id = ANY($9::uuid[])
     )
     SELECT 'below' AS kind, to_jsonb(below) AS payload FROM below
     UNION ALL SELECT 'locked', to_jsonb(locked) FROM locked
     UNION ALL SELECT 'key', to_jsonb(recalled) FROM recalled
     UNION ALL SELECT 'link', to_jsonb(links) FROM links"
);

/// What the statement reads for.
pub(super) struct PrefetchInput<'a> {
    /// The physical paths of the new files, whose nodes below are read.
    pub new_paths: &'a [&'a FsPath],
    /// The caller's readable carriers: a node below they can read is preferred.
    pub readable: &'a Readable,
    /// The files that are read and row-locked.
    pub lock_ids: &'a [NodeId],
    /// The idempotency keys the items carry.
    pub keys: &'a [Uuid],
    /// How long a recorded key is replayed.
    pub retention: Duration,
    /// The files the deletes reach, whose links are read.
    pub deleted_ids: &'a [NodeId],
}

/// What the statement read.
pub(super) struct PrefetchRows {
    /// For each new physical path with nodes under it, one such node.
    pub below: HashMap<String, NodeBelow>,
    /// Each file in `lock_ids`, as it was locked.
    pub locked: HashMap<NodeId, LockedFile>,
    pub recorded: RecordedKeys,
    pub links: Vec<LinkToFile>,
}

/// A link removed with the file it targets.
#[derive(Clone, Deserialize)]
pub(super) struct LinkToFile {
    pub id: NodeId,
    pub path: FsPath,
    pub acl_node_id: CarrierId,
    pub target_id: NodeId,
}

/// A row of the `locked` CTE.
#[derive(Deserialize)]
struct LockedRow {
    id: NodeId,
    #[serde(flatten)]
    file: LockedFile,
}

/// Runs `BATCH_PREFETCH_SQL` once and sorts its rows by kind.
pub(super) async fn prefetch_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    input: &PrefetchInput<'_>,
) -> AppResult<PrefetchRows> {
    let (raw, lowers, uppers) = below_bounds(input.new_paths);
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(BATCH_PREFETCH_SQL)
        .bind(tenant)
        .bind(&raw)
        .bind(&lowers)
        .bind(&uppers)
        .bind(preferred_carriers(input.readable))
        .bind(input.lock_ids)
        .bind(input.keys)
        .bind(input.retention)
        .bind(input.deleted_ids)
        .fetch_all(&mut *conn)
        .await
        .db("batch_prefetch")?;

    let mut below = HashMap::new();
    let mut locked = HashMap::new();
    let mut recorded = Vec::new();
    let mut links = Vec::new();
    for (kind, payload) in rows {
        match kind.as_str() {
            BELOW => {
                let (new_path, node) = decode::<NodeBelowRow>(payload)?.into_entry();
                below.insert(new_path, node);
            }
            LOCKED => {
                let row: LockedRow = decode(payload)?;
                locked.insert(row.id, row.file);
            }
            KEY => recorded.push(decode::<RecordedRow>(payload)?),
            LINK => links.push(decode(payload)?),
            _ => {
                return Err(AppError::internal(format!(
                    "the batch prefetch returned a row of kind {kind}"
                )));
            }
        }
    }
    Ok(PrefetchRows {
        below,
        locked,
        recorded: RecordedKeys::from_rows(recorded),
        links,
    })
}

fn decode<T: DeserializeOwned>(payload: serde_json::Value) -> AppResult<T> {
    serde_json::from_value(payload)
        .map_err(|error| AppError::internal_from("decoding a batch prefetch row", error))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tags in the statement are the ones the rows are sorted by.
    #[test]
    fn the_statement_tags_rows_with_the_decoded_kinds() {
        for kind in [BELOW, LOCKED, KEY, LINK] {
            assert!(
                BATCH_PREFETCH_SQL.contains(&format!("SELECT '{kind}'")),
                "{kind}"
            );
        }
    }
}
