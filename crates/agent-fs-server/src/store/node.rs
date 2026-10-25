use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind, etag};
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{AppError, AppResult};

/// Every node column except `content`, plus the link target's path. Content is fetched only
/// when a file body is actually read.
pub const NODE_COLUMNS: &str = "n.id, n.path, n.kind, n.target_id, t.path AS target_path, n.traverse, \
     n.acl_node_id, n.external_key, n.blob_sha256, n.content_sha256, n.size_bytes, n.media_type, \
     n.version, n.snapshots, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at";

pub const NODE_FROM: &str =
    "nodes n LEFT JOIN nodes t ON t.tenant_id = n.tenant_id AND t.id = n.target_id";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NodeRow {
    pub id: Uuid,
    pub path: String,
    pub kind: NodeKind,
    pub target_id: Option<Uuid>,
    pub target_path: Option<String>,
    pub traverse: Option<bool>,
    pub acl_node_id: Uuid,
    pub external_key: Option<String>,
    pub blob_sha256: Option<Vec<u8>>,
    pub content_sha256: Option<Vec<u8>>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    pub version: i64,
    pub snapshots: Option<bool>,
    pub metadata: serde_json::Value,
    pub created_by: String,
    pub modified_by: String,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
}

impl NodeRow {
    pub fn fs_path(&self) -> FsPath {
        FsPath::parse(&self.path).expect("stored paths are valid")
    }

    pub fn is_carrier(&self) -> bool {
        self.acl_node_id == self.id
    }

    /// `shown_path` is the path the caller asked for (virtual when reached through a link).
    pub fn to_entry(&self, shown_path: &FsPath, can_write: bool) -> EntryMeta {
        EntryMeta {
            path: shown_path.clone(),
            name: shown_path.name().to_owned(),
            kind: self.kind,
            implicit: false,
            node_id: Some(self.id),
            size_bytes: self.size_bytes,
            media_type: self.media_type.clone(),
            version: Some(self.version),
            etag: Some(etag(self.id, self.version)),
            content_sha256: self.content_sha256.as_deref().map(hex::encode),
            created_at: Some(self.created_at),
            created_by: Some(self.created_by.clone()),
            modified_at: Some(self.modified_at),
            modified_by: Some(self.modified_by.clone()),
            can_write,
            acl_id: Some(self.acl_node_id),
            link_target: self
                .target_path
                .as_deref()
                .and_then(|p| FsPath::parse(p).ok()),
            traverse: self.traverse,
            metadata: Some(self.metadata.clone()),
        }
    }
}

pub(crate) fn stored_path(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(|_| AppError::internal("invalid stored path"))
}

pub async fn fetch_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<NodeRow> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.id = $2"
    )))
    .bind(tenant)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?)
}

pub const HAS_DESCENDANTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3)";

pub async fn has_descendants(
    conn: &mut PgConnection,
    tenant: Uuid,
    path: &FsPath,
) -> AppResult<bool> {
    let (lower, upper) = path.descendant_bounds();
    Ok(sqlx::query_scalar(HAS_DESCENDANTS_SQL)
        .bind(tenant)
        .bind(lower)
        .bind(upper)
        .fetch_one(&mut *conn)
        .await?)
}

pub(crate) async fn locked_version(
    conn: &mut PgConnection,
    tenant: Uuid,
    id: Uuid,
) -> AppResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT version FROM nodes WHERE tenant_id = $1 AND id = $2 FOR UPDATE")
            .bind(tenant)
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
    )
}
