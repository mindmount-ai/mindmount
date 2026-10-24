use agent_fs_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::Caller;
use crate::error::AppResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOp {
    Create,
    Write,
    Edit,
    Move,
    Delete,
    Link,
    Unlink,
    Acl,
    Policy,
    Restore,
    Metadata,
}

impl ChangeOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Move => "move",
            Self::Delete => "delete",
            Self::Link => "link",
            Self::Unlink => "unlink",
            Self::Acl => "acl",
            Self::Policy => "policy",
            Self::Restore => "restore",
            Self::Metadata => "metadata",
        }
    }
}

/// Shared by every audit row one request writes.
#[derive(Debug, Clone)]
pub struct RequestContext {
    pub operation_id: Uuid,
    pub actor: String,
    pub context: Option<serde_json::Value>,
    /// The caller's `Idempotency-Key`: the operation records its result under it.
    pub idempotency_key: Option<Uuid>,
}

impl RequestContext {
    pub fn new(caller: &Caller, context: Option<serde_json::Value>) -> Self {
        Self {
            operation_id: Uuid::new_v4(),
            actor: caller.principal.clone(),
            context,
            idempotency_key: None,
        }
    }

    pub fn with_idempotency_key(mut self, key: Option<Uuid>) -> Self {
        self.idempotency_key = key;
        self
    }
}

pub struct ChangeRecord<'a> {
    pub node_id: Uuid,
    pub op: ChangeOp,
    pub path: &'a FsPath,
    pub old_path: Option<&'a FsPath>,
    pub acl_node_id: Uuid,
    pub old_acl_node_id: Option<Uuid>,
    pub content_sha256: Option<&'a [u8]>,
    pub size_bytes: Option<i64>,
}

pub async fn record_change(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    record: &ChangeRecord<'_>,
) -> AppResult<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, old_path, acl_node_id,
                              old_acl_node_id, content_sha256, size_bytes, actor, context)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING id",
    )
    .bind(tenant)
    .bind(request.operation_id)
    .bind(record.node_id)
    .bind(record.op.as_str())
    .bind(record.path.as_str())
    .bind(record.old_path.map(FsPath::as_str))
    .bind(record.acl_node_id)
    .bind(record.old_acl_node_id)
    .bind(record.content_sha256)
    .bind(record.size_bytes)
    .bind(&request.actor)
    .bind(&request.context)
    .fetch_one(&mut *conn)
    .await?)
}

/// Writes many audit rows of one request in a single statement. Returns each row's
/// `(node_id, change id)`.
pub async fn record_changes(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    records: &[ChangeRecord<'_>],
) -> AppResult<Vec<(Uuid, i64)>> {
    let node_ids: Vec<Uuid> = records.iter().map(|r| r.node_id).collect();
    let ops: Vec<&str> = records.iter().map(|r| r.op.as_str()).collect();
    let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
    let old_paths: Vec<Option<&str>> = records
        .iter()
        .map(|r| r.old_path.map(FsPath::as_str))
        .collect();
    let acl_node_ids: Vec<Uuid> = records.iter().map(|r| r.acl_node_id).collect();
    let old_acl_node_ids: Vec<Option<Uuid>> = records.iter().map(|r| r.old_acl_node_id).collect();
    let content_sha256s: Vec<Option<&[u8]>> = records.iter().map(|r| r.content_sha256).collect();
    let sizes: Vec<Option<i64>> = records.iter().map(|r| r.size_bytes).collect();
    Ok(sqlx::query_as(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, old_path, acl_node_id,
                              old_acl_node_id, content_sha256, size_bytes, actor, context)
         SELECT $1, $2, r.node_id, r.op, r.path, r.old_path, r.acl_node_id, r.old_acl_node_id,
                r.content_sha256, r.size_bytes, $3, $4
         FROM unnest($5::uuid[], $6::text[], $7::text[], $8::text[], $9::uuid[], $10::uuid[],
                     $11::bytea[], $12::bigint[])
              WITH ORDINALITY AS r(node_id, op, path, old_path, acl_node_id, old_acl_node_id,
                                   content_sha256, size_bytes, position)
         ORDER BY r.position
         RETURNING node_id, id",
    )
    .bind(tenant)
    .bind(request.operation_id)
    .bind(&request.actor)
    .bind(&request.context)
    .bind(&node_ids)
    .bind(&ops)
    .bind(&paths)
    .bind(&old_paths)
    .bind(&acl_node_ids)
    .bind(&old_acl_node_ids)
    .bind(&content_sha256s)
    .bind(&sizes)
    .fetch_all(&mut *conn)
    .await?)
}

pub struct SnapshotRecord<'a> {
    pub change_id: i64,
    pub node_id: Uuid,
    pub acl_node_id: Uuid,
    pub content: Option<&'a str>,
    pub blob_sha256: Option<&'a [u8]>,
    pub content_sha256: &'a [u8],
    pub size_bytes: i64,
}

pub async fn record_snapshot(
    conn: &mut PgConnection,
    tenant: Uuid,
    record: &SnapshotRecord<'_>,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content, blob_sha256,
                                content_sha256, size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(tenant)
    .bind(record.change_id)
    .bind(record.node_id)
    .bind(record.acl_node_id)
    .bind(record.content)
    .bind(record.blob_sha256)
    .bind(record.content_sha256)
    .bind(record.size_bytes)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
