use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{CarrierId, ETag, NodeId, Version};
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

crate::names::wire_names!(NodeKind, "node kind", {
    File => "file", Link => "link", Dir => "dir"
});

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
    /// An admin removed past versions; its row is for admins only.
    Purge,
}

crate::names::wire_names!(ChangeOp, "change op", {
    Create => "create", Write => "write", Edit => "edit", Move => "move", Delete => "delete",
    Link => "link", Unlink => "unlink", Acl => "acl", Policy => "policy",
    Restore => "restore", Metadata => "metadata", Purge => "purge",
});

/// What made a version of a file, as stored in `versions.kind`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "text", rename_all = "snake_case")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionKind {
    /// A `write`, `edit` or append of an existing file; later saves by the same principal and
    /// actor in the same minute merge into it.
    Save,
    Create,
    Restore,
    Move,
    /// The file was deleted; the version has no content and is ended by its own change.
    Delete,
    /// The file's content when history was turned on for it.
    Baseline,
}

crate::names::wire_names!(VersionKind, "version kind", {
    Save => "save", Create => "create", Restore => "restore", Move => "move",
    Delete => "delete", Baseline => "baseline",
});

/// Metadata for one entry: returned by `stat`, `list`, and every write.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryMeta {
    pub path: FsPath,
    pub name: String,
    pub kind: NodeKind,
    /// True for a folder that exists only because paths exist under it.
    pub implicit: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<uuid::Uuid>))]
    pub node_id: Option<NodeId>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub version: Option<Version>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub etag: Option<ETag>,
    /// The Dropbox content hash (`content_hash::ContentHash`), lowercase hex.
    pub content_hash: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub created_by: Option<String>,
    pub modified_at: Option<DateTime<Utc>>,
    pub modified_by: Option<String>,
    pub can_write: bool,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<uuid::Uuid>))]
    pub acl_id: Option<CarrierId>,
    pub link_target: Option<FsPath>,
    pub traverse: Option<bool>,
    pub metadata: Option<serde_json::Value>,
    /// Whether a file is executable. `None` for a folder, a link and a point-in-time read, and
    /// from a server that does not store it.
    pub executable: Option<bool>,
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
            content_hash: None,
            created_at: None,
            created_by: None,
            modified_at: None,
            modified_by: None,
            can_write,
            acl_id: None,
            link_target: None,
            traverse: None,
            metadata: None,
            executable: None,
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListResponse {
    pub entries: Vec<EntryMeta>,
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn version_kind_wire_strings_are_stable() {
        for (kind, wire) in [
            (VersionKind::Save, "save"),
            (VersionKind::Create, "create"),
            (VersionKind::Restore, "restore"),
            (VersionKind::Move, "move"),
            (VersionKind::Delete, "delete"),
            (VersionKind::Baseline, "baseline"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), serde_json::json!(wire));
            assert_eq!(
                serde_json::from_value::<VersionKind>(serde_json::json!(wire)).unwrap(),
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
            (ChangeOp::Purge, "purge"),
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

/// A file's chunks (chunked storage spec, section 4): chunk `i` covers bytes
/// `i * chunk_bytes` up to `min((i + 1) * chunk_bytes, size)`. A file within the inline limit
/// has no chunks.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub chunk_bytes: u64,
    pub size: u64,
    pub chunks: Vec<ManifestChunk>,
}

/// One chunk of a `Manifest`: its id, and its block hash (64 lowercase hex digits), the
/// content hash's block for that range.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestChunk {
    pub id: uuid::Uuid,
    pub hash: String,
}

/// A write's answer with `?manifest`: the entry, and the manifest of the content written.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WrittenWithManifest {
    #[serde(flatten)]
    pub meta: EntryMeta,
    pub manifest: Manifest,
}
