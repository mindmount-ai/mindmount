use std::sync::LazyLock;
use std::time::Duration;

use mindmount_proto::ids::{CarrierId, ChangeId, NodeId, OperationId};
use mindmount_proto::path::FsPath;
pub use mindmount_proto::types::ChangeOp;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::Caller;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::idempotency::{KeyColumns, KeyRecord, check_keys_recorded};
use crate::store::ids::{Sha256, TenantId};

/// A node's carrier before and after a change. Named fields, because `moved` and `acl` took
/// the two carriers in opposite orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarrierChange {
    pub from: CarrierId,
    pub to: CarrierId,
}

/// Shared by every audit row one request writes.
#[derive(Debug, Clone)]
pub struct RequestContext {
    pub operation_id: OperationId,
    pub actor: String,
    pub context: Option<serde_json::Value>,
    /// The caller's `Idempotency-Key`: the operation records its result under it.
    pub idempotency_key: Option<Uuid>,
}

impl RequestContext {
    pub fn new(caller: &Caller, context: Option<serde_json::Value>) -> Self {
        Self {
            operation_id: OperationId::new_v4(),
            actor: caller.principal.clone(),
            context,
            idempotency_key: None,
        }
    }

    pub fn with_idempotency_key(mut self, key: Option<Uuid>) -> Self {
        self.idempotency_key = key;
        self
    }

    /// This request with `fields` as its audit context, the caller's own context kept under
    /// `caller_context`.
    pub(crate) fn with_audit_fields(&self, fields: &impl AuditFields) -> AppResult<Self> {
        let context = AuditContext {
            fields,
            caller_context: self.context.clone(),
        };
        let context = serde_json::to_value(&context)
            .map_err(|error| AppError::internal_from("serializing an audit context", error))?;
        Ok(Self {
            context: Some(context),
            ..self.clone()
        })
    }
}

/// The operation-specific part of an audit row's `context`. Only structs implement it, so
/// the fields always serialize to a JSON object that `caller_context` can sit beside.
pub(crate) trait AuditFields: Serialize {}

/// What `changes.context` holds for an operation that records its own fields: those fields,
/// with the caller's own context under `caller_context`.
#[derive(Serialize, Deserialize)]
pub(crate) struct AuditContext<F> {
    #[serde(flatten)]
    pub fields: F,
    #[serde(default)]
    pub caller_context: Option<serde_json::Value>,
}

/// One row of the change log, before it is written.
pub struct ChangeRecord<'a> {
    /// The node the change is about; it may be gone when the log is read.
    pub node_id: NodeId,
    pub op: ChangeOp,
    /// The node's physical path after the change.
    pub path: &'a FsPath,
    /// For a move, the physical path before it.
    pub old_path: Option<&'a FsPath>,
    /// The node's carrier after the change; the log shows the row to callers who can read it.
    pub carrier_id: CarrierId,
    /// The carrier before the change: set for a move, and for an ACL or anchor change that
    /// moved the node to another carrier.
    pub old_carrier_id: Option<CarrierId>,
    /// For new content or a deleted file, the content's SHA-256.
    pub content_sha256: Option<Sha256>,
    /// With `content_sha256`, the content's size in bytes.
    pub size_bytes: Option<i64>,
}

impl<'a> ChangeRecord<'a> {
    /// A row with no move, carrier change or content.
    fn plain(op: ChangeOp, node_id: NodeId, path: &'a FsPath, carrier_id: CarrierId) -> Self {
        Self {
            node_id,
            op,
            path,
            old_path: None,
            carrier_id,
            old_carrier_id: None,
            content_sha256: None,
            size_bytes: None,
        }
    }

    /// New content for a file: `op` is `create`, `write`, `edit` or `restore`.
    pub fn content(
        op: ChangeOp,
        node_id: NodeId,
        path: &'a FsPath,
        carrier_id: CarrierId,
        content_sha256: Sha256,
        size_bytes: i64,
    ) -> Self {
        Self {
            content_sha256: Some(content_sha256),
            size_bytes: Some(size_bytes),
            ..Self::plain(op, node_id, path, carrier_id)
        }
    }

    /// A removed node, with the content it had (none for a folder).
    pub fn delete(
        node_id: NodeId,
        path: &'a FsPath,
        carrier_id: CarrierId,
        content_sha256: Option<Sha256>,
        size_bytes: Option<i64>,
    ) -> Self {
        Self {
            content_sha256,
            size_bytes,
            ..Self::plain(ChangeOp::Delete, node_id, path, carrier_id)
        }
    }

    pub fn moved(
        node_id: NodeId,
        old_path: &'a FsPath,
        path: &'a FsPath,
        carriers: CarrierChange,
    ) -> Self {
        Self {
            old_path: Some(old_path),
            old_carrier_id: Some(carriers.from),
            ..Self::plain(ChangeOp::Move, node_id, path, carriers.to)
        }
    }

    pub fn link(node_id: NodeId, path: &'a FsPath, carrier_id: CarrierId) -> Self {
        Self::plain(ChangeOp::Link, node_id, path, carrier_id)
    }

    pub fn unlink(node_id: NodeId, path: &'a FsPath, carrier_id: CarrierId) -> Self {
        Self::plain(ChangeOp::Unlink, node_id, path, carrier_id)
    }

    /// An ACL change that moved the node's carrier.
    pub fn acl(node_id: NodeId, path: &'a FsPath, carriers: CarrierChange) -> Self {
        Self {
            old_carrier_id: Some(carriers.from),
            ..Self::plain(ChangeOp::Acl, node_id, path, carriers.to)
        }
    }

    /// An anchor's snapshot policy or existence changed; `old_carrier_id` is set when its
    /// carrier changed too.
    pub fn policy(
        node_id: NodeId,
        path: &'a FsPath,
        carrier_id: CarrierId,
        old_carrier_id: Option<CarrierId>,
    ) -> Self {
        Self {
            old_carrier_id,
            ..Self::plain(ChangeOp::Policy, node_id, path, carrier_id)
        }
    }

    pub fn metadata(node_id: NodeId, path: &'a FsPath, carrier_id: CarrierId) -> Self {
        Self::plain(ChangeOp::Metadata, node_id, path, carrier_id)
    }
}

/// Writes one audit row in the request's operation. Returns the row's change id, which a
/// snapshot of the same write references.
pub async fn record_change(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    record: &ChangeRecord<'_>,
) -> AppResult<ChangeId> {
    sqlx::query_scalar(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, old_path, acl_node_id,
                              old_acl_node_id, content_sha256, size_bytes, actor, context)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING id",
    )
    .bind(tenant)
    .bind(request.operation_id)
    .bind(record.node_id)
    .bind(record.op)
    .bind(record.path.as_str())
    .bind(record.old_path.map(FsPath::as_str))
    .bind(record.carrier_id)
    .bind(record.old_carrier_id)
    .bind(record.content_sha256)
    .bind(record.size_bytes)
    .bind(&request.actor)
    .bind(&request.context)
    .fetch_one(&mut *conn)
    .await
    .db("record_change")
}

/// The columns of the `unnest` that writes audit rows, one entry per row.
struct ChangeColumns<'a> {
    node_ids: Vec<NodeId>,
    ops: Vec<ChangeOp>,
    paths: Vec<&'a str>,
    old_paths: Vec<Option<&'a str>>,
    carrier_ids: Vec<CarrierId>,
    old_carrier_ids: Vec<Option<CarrierId>>,
    content_sha256s: Vec<Option<Sha256>>,
    sizes: Vec<Option<i64>>,
}

impl<'a> ChangeColumns<'a> {
    fn new(records: &'a [ChangeRecord<'_>]) -> Self {
        Self {
            node_ids: records.iter().map(|r| r.node_id).collect(),
            ops: records.iter().map(|r| r.op).collect(),
            paths: records.iter().map(|r| r.path.as_str()).collect(),
            old_paths: records
                .iter()
                .map(|r| r.old_path.map(FsPath::as_str))
                .collect(),
            carrier_ids: records.iter().map(|r| r.carrier_id).collect(),
            old_carrier_ids: records.iter().map(|r| r.old_carrier_id).collect(),
            content_sha256s: records.iter().map(|r| r.content_sha256).collect(),
            sizes: records.iter().map(|r| r.size_bytes).collect(),
        }
    }
}

/// `record_changes`' insert: `$1` the tenant, `$2` the operation, `$3` the actor, `$4` the
/// context, `$5` to `$12` the columns. Rows go in item order (`ORDER BY position`), because
/// `changes.id` is an identity that readers take as the change order.
const INSERT_CHANGES_SQL: &str = "INSERT INTO changes (tenant_id, operation_id, node_id, op, path,
                              old_path, acl_node_id, old_acl_node_id, content_sha256, size_bytes,
                              actor, context)
     SELECT $1, $2, r.node_id, r.op, r.path, r.old_path, r.acl_node_id, r.old_acl_node_id,
            r.content_sha256, r.size_bytes, $3, $4
     FROM unnest($5::uuid[], $6::text[], $7::text[], $8::text[], $9::uuid[], $10::uuid[],
                 $11::bytea[], $12::bigint[])
          WITH ORDINALITY AS r(node_id, op, path, old_path, acl_node_id, old_acl_node_id,
                               content_sha256, size_bytes, position)
     ORDER BY r.position";

/// `REMEMBER_SQL` for many keyed operations of one path each, in one statement, numbered after
/// `INSERT_CHANGES_SQL`'s parameters and sharing its `$1` tenant and `$3` actor: `$13` the
/// keys, `$14` the operation names, `$15` the paths, `$16` the outcomes, `$17` the bodies,
/// `$18` the retention as an interval. A key recorded after the cutoff updates nothing. The
/// cutoff is computed here from the database's `now()`, as a scalar sub-select (row-level
/// security index rule), which saves the round trip of `database_cutoff`.
const REMEMBER_KEYS_SQL: &str = "INSERT INTO idempotency_keys
     (tenant_id, key, actor, operation, paths, status, body)
 SELECT $1, r.key, $3, r.operation, ARRAY[r.path], r.status, r.body
 FROM unnest($13::uuid[], $14::text[], $15::text[], $16::smallint[], $17::jsonb[])
      AS r(key, operation, path, status, body)
 ON CONFLICT (tenant_id, key) DO UPDATE
   SET actor = EXCLUDED.actor, operation = EXCLUDED.operation, paths = EXCLUDED.paths,
       status = EXCLUDED.status, body = EXCLUDED.body, created_at = now()
   WHERE idempotency_keys.created_at <= (SELECT now() - $18::interval)";

/// Writes many audit rows of one request in a single statement. Returns each row's
/// `(node_id, change id)`.
pub async fn record_changes(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    records: &[ChangeRecord<'_>],
) -> AppResult<Vec<(NodeId, ChangeId)>> {
    let columns = ChangeColumns::new(records);
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{INSERT_CHANGES_SQL} RETURNING node_id, id"
    )))
    .bind(tenant)
    .bind(request.operation_id)
    .bind(&request.actor)
    .bind(&request.context)
    .bind(&columns.node_ids)
    .bind(&columns.ops)
    .bind(&columns.paths)
    .bind(&columns.old_paths)
    .bind(&columns.carrier_ids)
    .bind(&columns.old_carrier_ids)
    .bind(&columns.content_sha256s)
    .bind(&columns.sizes)
    .fetch_all(&mut *conn)
    .await
    .db("record_changes")
}

/// The statement of `record_changes_and_keys`: the audit rows insert (`$1` to `$12`) and
/// `REMEMBER_KEYS_SQL` (`$13` to `$18`) as the two parts of one statement, so neither rule is
/// written twice. Each row returned carries the count of key rows written.
pub static CHANGES_AND_KEYS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH keys AS ({REMEMBER_KEYS_SQL} RETURNING 1),
              written AS ({INSERT_CHANGES_SQL} RETURNING node_id, id)
         SELECT node_id, id, (SELECT count(*) FROM keys) AS keys_written FROM written"
    )
});

/// Writes the audit rows of one request and the idempotency keys of its items in one
/// statement, which saves a round trip over `record_changes` then a separate write of the keys. Returns
/// each row's `(node_id, change id)`. A key recorded within `retention` is left as it is, and
/// then the request is refused, as `remember` refuses it; the statement computes the
/// cutoff itself. With no keys it is `record_changes`.
pub async fn record_changes_and_keys(
    conn: &mut PgConnection,
    tenant: TenantId,
    request: &RequestContext,
    records: &[ChangeRecord<'_>],
    keys: &[KeyRecord<'_>],
    retention: Duration,
) -> AppResult<Vec<(NodeId, ChangeId)>> {
    if keys.is_empty() {
        return record_changes(conn, tenant, request, records).await;
    }
    let columns = ChangeColumns::new(records);
    let key_columns = KeyColumns::new(keys)?;
    let rows: Vec<(NodeId, ChangeId, i64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(CHANGES_AND_KEYS_SQL.as_str()))
            .bind(tenant)
            .bind(request.operation_id)
            .bind(&request.actor)
            .bind(&request.context)
            .bind(&columns.node_ids)
            .bind(&columns.ops)
            .bind(&columns.paths)
            .bind(&columns.old_paths)
            .bind(&columns.carrier_ids)
            .bind(&columns.old_carrier_ids)
            .bind(&columns.content_sha256s)
            .bind(&columns.sizes)
            .bind(&key_columns.keys)
            .bind(&key_columns.operations)
            .bind(&key_columns.paths)
            .bind(&key_columns.outcomes)
            .bind(&key_columns.bodies)
            .bind(retention)
            .fetch_all(&mut *conn)
            .await
            .db("record_changes_and_keys")?;
    let written = rows.first().map_or(0, |(_, _, count)| *count);
    check_keys_recorded(written.cast_unsigned(), keys.len())?;
    Ok(rows
        .into_iter()
        .map(|(node, change, _)| (node, change))
        .collect())
}

pub struct SnapshotRecord<'a> {
    pub change_id: ChangeId,
    pub node_id: NodeId,
    pub carrier_id: CarrierId,
    /// The original bytes, text or binary, for content kept in Postgres.
    pub content: Option<&'a [u8]>,
    pub blob_sha256: Option<Sha256>,
    pub content_sha256: Sha256,
    pub size_bytes: i64,
}

pub async fn record_snapshot(
    conn: &mut PgConnection,
    tenant: TenantId,
    record: &SnapshotRecord<'_>,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content,
                                blob_sha256, content_sha256, size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(tenant)
    .bind(record.change_id)
    .bind(record.node_id)
    .bind(record.carrier_id)
    .bind(record.content)
    .bind(record.blob_sha256)
    .bind(record.content_sha256)
    .bind(record.size_bytes)
    .execute(&mut *conn)
    .await
    .db("record_snapshot")?;
    Ok(())
}

/// Writes many snapshots of one request in a single statement; none when `records` is empty,
/// so a batch outside any snapshot policy costs no round trip.
pub async fn record_snapshots(
    conn: &mut PgConnection,
    tenant: TenantId,
    records: &[SnapshotRecord<'_>],
) -> AppResult<()> {
    if records.is_empty() {
        return Ok(());
    }
    let change_ids: Vec<ChangeId> = records.iter().map(|r| r.change_id).collect();
    let node_ids: Vec<NodeId> = records.iter().map(|r| r.node_id).collect();
    let carrier_ids: Vec<CarrierId> = records.iter().map(|r| r.carrier_id).collect();
    let contents: Vec<Option<&[u8]>> = records.iter().map(|r| r.content).collect();
    let blob_sha256s: Vec<Option<Sha256>> = records.iter().map(|r| r.blob_sha256).collect();
    let content_sha256s: Vec<Sha256> = records.iter().map(|r| r.content_sha256).collect();
    let sizes: Vec<i64> = records.iter().map(|r| r.size_bytes).collect();
    sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content,
                                blob_sha256, content_sha256, size_bytes)
         SELECT $1, r.change_id, r.node_id, r.acl_node_id, r.content, r.blob_sha256,
                r.content_sha256, r.size_bytes
         FROM unnest($2::bigint[], $3::uuid[], $4::uuid[], $5::bytea[], $6::bytea[],
                     $7::bytea[], $8::bigint[])
              AS r(change_id, node_id, acl_node_id, content, blob_sha256, content_sha256,
                   size_bytes)",
    )
    .bind(tenant)
    .bind(&change_ids)
    .bind(&node_ids)
    .bind(&carrier_ids)
    .bind(&contents)
    .bind(&blob_sha256s)
    .bind(&content_sha256s)
    .bind(&sizes)
    .execute(&mut *conn)
    .await
    .db("record_snapshots")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[derive(Serialize)]
    struct Probe {
        target: &'static str,
    }
    impl AuditFields for Probe {}

    #[derive(Serialize)]
    struct Deleted {
        deleted: bool,
    }
    impl AuditFields for Deleted {}

    #[test]
    fn audit_fields_keep_the_callers_context_beside_them() {
        let request = RequestContext {
            operation_id: OperationId::new_v4(),
            actor: "alice".to_owned(),
            context: Some(json!({ "ticket": 7 })),
            idempotency_key: None,
        };
        let audited = request.with_audit_fields(&Probe { target: "/t" }).unwrap();
        assert_eq!(
            audited.context,
            Some(json!({ "target": "/t", "caller_context": { "ticket": 7 } }))
        );
        assert_eq!(audited.operation_id, request.operation_id);

        let without = RequestContext {
            context: None,
            ..request
        };
        assert_eq!(
            without
                .with_audit_fields(&Deleted { deleted: true })
                .unwrap()
                .context,
            Some(json!({ "deleted": true, "caller_context": null }))
        );
    }
}
