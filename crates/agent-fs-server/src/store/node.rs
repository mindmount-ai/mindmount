use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind, etag};
use chrono::{DateTime, Utc};
use uuid::Uuid;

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
    pub kind: String,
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
    pub fn kind(&self) -> NodeKind {
        match self.kind.as_str() {
            "file" => NodeKind::File,
            "link" => NodeKind::Link,
            _ => NodeKind::Dir,
        }
    }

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
            kind: self.kind(),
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
