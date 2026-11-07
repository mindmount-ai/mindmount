use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::path::FsPath;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "text", rename_all = "snake_case")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    File,
    Link,
    /// An anchor row, or an implicit folder in listings (`implicit = true`).
    Dir,
}

impl NodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Link => "link",
            Self::Dir => "dir",
        }
    }
}

/// What an audit row records, as stored in `changes.op` and returned by `GET /v1/changes`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "text", rename_all = "snake_case")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// Metadata for one entry: returned by `stat`, `list`, and every write.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryMeta {
    pub path: FsPath,
    pub name: String,
    pub kind: NodeKind,
    /// True for a folder that exists only because paths exist under it.
    pub implicit: bool,
    pub node_id: Option<Uuid>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    pub version: Option<i64>,
    pub etag: Option<String>,
    /// Lowercase hex.
    pub content_sha256: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub created_by: Option<String>,
    pub modified_at: Option<DateTime<Utc>>,
    pub modified_by: Option<String>,
    pub can_write: bool,
    pub acl_id: Option<Uuid>,
    pub link_target: Option<FsPath>,
    pub traverse: Option<bool>,
    pub metadata: Option<serde_json::Value>,
}

impl EntryMeta {
    pub fn implicit_dir(path: FsPath, can_write: bool) -> Self {
        Self {
            name: path.name().to_owned(),
            path,
            kind: NodeKind::Dir,
            implicit: true,
            node_id: None,
            size_bytes: None,
            media_type: None,
            version: None,
            etag: None,
            content_sha256: None,
            created_at: None,
            created_by: None,
            modified_at: None,
            modified_by: None,
            can_write,
            acl_id: None,
            link_target: None,
            traverse: None,
            metadata: None,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListResponse {
    pub entries: Vec<EntryMeta>,
    pub next_cursor: Option<String>,
}

pub fn etag(node_id: Uuid, version: i64) -> String {
    format!("\"{node_id}:{version}\"")
}

/// The ETag of the snapshot `change_id` took of node `node_id`. The `c` keeps it distinct
/// from every live `etag`, so a conditional write never accepts it.
pub fn snapshot_etag(node_id: Uuid, change_id: i64) -> String {
    format!("\"{node_id}:c{change_id}\"")
}

pub fn parse_etag(raw: &str) -> Option<(Uuid, i64)> {
    let inner = raw.trim().strip_prefix('"')?.strip_suffix('"')?;
    let (id, version) = inner.split_once(':')?;
    Some((Uuid::parse_str(id).ok()?, version.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etag_round_trips() {
        let id = Uuid::new_v4();
        let tag = etag(id, 7);
        assert_eq!(tag, format!("\"{id}:7\""));
        assert_eq!(parse_etag(&tag), Some((id, 7)));
        assert_eq!(parse_etag("W/\"x\""), None);
        assert_eq!(parse_etag("\"not-a-uuid:1\""), None);
    }

    #[test]
    fn node_kind_wire_strings_are_stable() {
        for (kind, wire) in [
            (NodeKind::File, "file"),
            (NodeKind::Link, "link"),
            (NodeKind::Dir, "dir"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<NodeKind>(serde_json::json!(wire)).unwrap(),
                kind
            );
            assert_eq!(kind.as_str(), wire);
        }
    }

    #[test]
    fn change_op_wire_strings_are_stable() {
        for (op, wire) in [
            (ChangeOp::Create, "create"),
            (ChangeOp::Write, "write"),
            (ChangeOp::Edit, "edit"),
            (ChangeOp::Move, "move"),
            (ChangeOp::Delete, "delete"),
            (ChangeOp::Link, "link"),
            (ChangeOp::Unlink, "unlink"),
            (ChangeOp::Acl, "acl"),
            (ChangeOp::Policy, "policy"),
            (ChangeOp::Restore, "restore"),
            (ChangeOp::Metadata, "metadata"),
        ] {
            assert_eq!(serde_json::to_value(op).unwrap(), serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<ChangeOp>(serde_json::json!(wire)).unwrap(),
                op
            );
            assert_eq!(op.as_str(), wire);
        }
    }
}
