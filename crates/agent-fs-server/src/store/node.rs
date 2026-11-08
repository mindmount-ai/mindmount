use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, NodeKind, etag};
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, PgConnection, Row};
use uuid::Uuid;

use super::access::{Access, Need, Target};
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

/// Every node column except `content`, plus the link target's path, carrier and kind.
/// Content is fetched only when a file body is actually read.
pub const NODE_COLUMNS: &str = "n.id, n.path, n.kind, n.target_id, t.path AS target_path, \
     t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.blob_sha256, n.content_sha256, n.size_bytes, n.media_type, \
     n.version, n.snapshots, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at";

pub const NODE_FROM: &str =
    "nodes n LEFT JOIN nodes t ON t.tenant_id = n.tenant_id AND t.id = n.target_id";

/// Whether files below an anchor keep snapshots of their versions. The nearest anchor that
/// sets it decides; stored in `nodes.snapshots` as `NULL` (inherit), `true` or `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotPolicy {
    Inherit,
    On,
    Off,
}

impl From<Option<bool>> for SnapshotPolicy {
    fn from(stored: Option<bool>) -> Self {
        match stored {
            None => Self::Inherit,
            Some(true) => Self::On,
            Some(false) => Self::Off,
        }
    }
}

impl From<SnapshotPolicy> for Option<bool> {
    fn from(policy: SnapshotPolicy) -> Self {
        match policy {
            SnapshotPolicy::Inherit => None,
            SnapshotPolicy::On => Some(true),
            SnapshotPolicy::Off => Some(false),
        }
    }
}

/// The node a link points at, as much of it as deciding whether the link may be shown needs.
#[derive(Debug, Clone)]
pub struct LinkTarget {
    pub path: FsPath,
    pub carrier: Uuid,
    pub kind: NodeKind,
}

/// One row of `nodes` as `NODE_COLUMNS` loads it: everything but the content.
#[derive(Debug, Clone)]
pub struct NodeRow {
    pub id: Uuid,
    /// The physical path, as stored.
    pub path: String,
    pub kind: NodeKind,
    /// For a link, the node it points at.
    pub target_id: Option<Uuid>,
    /// The link's target, loaded with the link (`NODE_COLUMNS`); `None` for other nodes.
    pub target: Option<LinkTarget>,
    /// For a link, whether searches and tree walks go on into its target.
    pub traverse: Option<bool>,
    /// The carrier whose ACL entries govern the node; the node itself when it carries entries.
    pub acl_node_id: Uuid,
    /// The caller's key for the node, unique in the tenant; it moves with the node.
    pub external_key: Option<String>,
    /// For a blob file, the digest naming its blob; `None` for inline content.
    pub blob_sha256: Option<Vec<u8>>,
    /// For a file, the SHA-256 of its content.
    pub content_sha256: Option<Vec<u8>>,
    /// For a file, the content's length in bytes.
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    /// Starts at 1 and grows by one on every content or metadata write; with `id` it makes
    /// the ETag.
    pub version: i64,
    /// For an anchor, its snapshot policy; `Inherit` on every other node.
    pub snapshots: SnapshotPolicy,
    /// The caller's JSON object for the node.
    pub metadata: serde_json::Value,
    pub created_by: String,
    pub modified_by: String,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
}

impl<'r> FromRow<'r, PgRow> for NodeRow {
    fn from_row(row: &'r PgRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            path: row.try_get("path")?,
            kind: row.try_get("kind")?,
            target_id: row.try_get("target_id")?,
            target: link_target(row)?,
            traverse: row.try_get("traverse")?,
            acl_node_id: row.try_get("acl_node_id")?,
            external_key: row.try_get("external_key")?,
            blob_sha256: row.try_get("blob_sha256")?,
            content_sha256: row.try_get("content_sha256")?,
            size_bytes: row.try_get("size_bytes")?,
            media_type: row.try_get("media_type")?,
            version: row.try_get("version")?,
            snapshots: row.try_get::<Option<bool>, _>("snapshots")?.into(),
            metadata: row.try_get("metadata")?,
            created_by: row.try_get("created_by")?,
            modified_by: row.try_get("modified_by")?,
            created_at: row.try_get("created_at")?,
            modified_at: row.try_get("modified_at")?,
        })
    }
}

/// The target columns of `NODE_COLUMNS`, which the join sets exactly when the row is a link.
fn link_target(row: &PgRow) -> sqlx::Result<Option<LinkTarget>> {
    let path: Option<String> = row.try_get("target_path")?;
    let carrier: Option<Uuid> = row.try_get("target_carrier")?;
    let kind: Option<NodeKind> = row.try_get("target_kind")?;
    let (Some(path), Some(carrier), Some(kind)) = (path, carrier, kind) else {
        return Ok(None);
    };
    let path = FsPath::parse(&path).map_err(|error| sqlx::Error::ColumnDecode {
        index: "target_path".to_owned(),
        source: Box::new(error),
    })?;
    Ok(Some(LinkTarget {
        path,
        carrier,
        kind,
    }))
}

impl NodeRow {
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
            link_target: self.target.as_ref().map(|target| target.path.clone()),
            traverse: self.traverse,
            metadata: Some(self.metadata.clone()),
        }
    }
}

pub(crate) fn stored_path(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(|_| AppError::internal("invalid stored path"))
}

/// A `SELECT` of `NODE_COLUMNS` over the tenant's (`$1`) nodes. `condition` follows the tenant
/// filter and may end with `ORDER BY` or `LIMIT`.
pub(crate) fn select_nodes(condition: &str) -> String {
    format!("SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND {condition}")
}

/// The node rows at the stored paths in `$2`, with their link targets.
pub fn nodes_at_paths_sql() -> String {
    select_nodes("n.path = ANY($2)")
}

/// The node row `id`; an error when it does not exist.
pub async fn fetch_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<NodeRow> {
    Ok(
        sqlx::query_as(sqlx::AssertSqlSafe(select_nodes("n.id = $2")))
            .bind(tenant)
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The node rows with the ids in `ids`, in no order; an id with no row is left out.
pub(crate) async fn fetch_nodes(
    conn: &mut PgConnection,
    tenant: Uuid,
    ids: &[Uuid],
) -> AppResult<Vec<NodeRow>> {
    Ok(
        sqlx::query_as(sqlx::AssertSqlSafe(select_nodes("n.id = ANY($2)")))
            .bind(tenant)
            .bind(ids)
            .fetch_all(&mut *conn)
            .await?,
    )
}

/// The node rows at `paths` (stored physical paths), in no order; a path with no row is left
/// out.
pub(crate) async fn fetch_nodes_at(
    conn: &mut PgConnection,
    tenant: Uuid,
    paths: &[String],
) -> AppResult<Vec<NodeRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(nodes_at_paths_sql()))
        .bind(tenant)
        .bind(paths)
        .fetch_all(&mut *conn)
        .await?)
}

/// Deletes one node row. Links that target it go with it through the foreign-key cascade;
/// the caller audits both.
pub(crate) async fn delete_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<()> {
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// A link removed with the node or subtree it targets: what its `unlink` audit row needs.
#[derive(sqlx::FromRow)]
pub(crate) struct LinkRow {
    pub id: Uuid,
    pub path: String,
    pub acl_node_id: Uuid,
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

/// The node's current version, row-locked (`FOR UPDATE`) so that it cannot change before the
/// transaction ends. Preconditions compare against it.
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

/// The entry for the node at `path`. A link in the final segment is reported itself (lstat),
/// and only when the caller can see its target; links before it are followed.
pub async fn stat(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EntryMeta> {
    let max_hops = state.config.limits.links.max_link_hops;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::No, max_hops).await?;
    let mut access = Access::new(tenant, caller);
    let entry = match access
        .classify_target(&mut tx, &resolved, Need::Read)
        .await?
    {
        Target::Entry(link, _) if link.kind == NodeKind::Link => {
            let target_perm = access
                .link_target_perm(&mut tx, link)
                .await?
                .ok_or_else(|| AppError::not_found(path))?;
            link.to_entry(path, target_perm.write)
        }
        Target::Entry(file, perm) => file.to_entry(path, perm.write),
        // An anchor the caller cannot read shows exactly as `list` shows it: an implicit
        // folder.
        Target::Folder(perm) => match &resolved.node {
            Some(anchor) if perm.read => anchor.to_entry(path, perm.write),
            _ => EntryMeta::implicit_dir(path.clone(), perm.write),
        },
        Target::Hidden => return Err(AppError::not_found(path)),
    };
    tx.commit().await?;
    Ok(entry)
}
