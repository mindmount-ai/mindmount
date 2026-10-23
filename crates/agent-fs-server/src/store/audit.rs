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
}

impl RequestContext {
    pub fn new(caller: &Caller, context: Option<serde_json::Value>) -> Self {
        Self {
            operation_id: Uuid::new_v4(),
            actor: caller.principal.clone(),
            context,
        }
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
