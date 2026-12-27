use std::collections::HashMap;

use chrono::{DateTime, Utc};
use mindmount_proto::ids::{CarrierId, ChangeId, ETag, NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, PgConnection, Row};
use uuid::Uuid;

use crate::error::{AppResult, DbContext};
use crate::store::access::Perm;
use crate::store::ids::TenantId;
use mindmount_proto::content_hash::ContentHash;

/// Every node column except `content`, plus the link target's path, carrier and kind.
/// Content is fetched only when a file body is actually read.
pub const NODE_COLUMNS: &str = "n.id, n.path, n.kind, n.target_id, t.path AS target_path, \
     t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.content_hash, n.size_bytes, n.media_type, \
     n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, \
     n.history, n.history_window_days, n.history_since, n.history_until, n.executable";

/// `NODE_COLUMNS` for a file row just written by `INSERT INTO nodes AS n` or `UPDATE nodes n`
/// with `RETURNING`: a file is no link, so the link-target columns are `NULL` of their types,
/// and `NodeRow`'s `FromRow` reads the row unchanged. It saves the read-back of the rows.
pub const FILE_RETURNING: &str = "n.id, n.path, n.kind, n.target_id, NULL::text AS target_path, \
     NULL::uuid AS target_carrier, NULL::text AS target_kind, n.traverse, n.acl_node_id, \
     n.external_key, n.content_hash, n.size_bytes, n.media_type, \
     n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, \
     n.history, n.history_window_days, n.history_since, n.history_until, n.executable";

pub const NODE_FROM: &str =
    "nodes n LEFT JOIN nodes t ON t.tenant_id = n.tenant_id AND t.id = n.target_id";

/// The node a link points at, as much of it as deciding whether the link may be shown needs.
#[derive(Debug, Clone)]
pub struct LinkTarget {
    pub path: FsPath,
    pub carrier_id: CarrierId,
    pub kind: NodeKind,
}

/// An anchor's own history policy (`nodes.history` and its columns); every other node
/// inherits. An anchor keeps its history start and end whatever its state, so a point-in-time
/// view can still refuse a moment before the start or after the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryFlag {
    Inherit {
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    },
    On {
        window_days: u16,
        since: DateTime<Utc>,
    },
    Off {
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
    },
}

impl HistoryFlag {
    /// Whether the node sets a policy of its own (on or off) rather than inheriting one.
    pub fn is_set(&self) -> bool {
        !matches!(self, Self::Inherit { .. })
    }

    /// The history start and end the anchor keeps (an `on` anchor has no end).
    pub fn stamps(&self) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        match *self {
            Self::Inherit { since, until } | Self::Off { since, until } => (since, until),
            Self::On { since, .. } => (Some(since), None),
        }
    }
}

/// Read from the four history columns of `NODE_COLUMNS`, so a query that reads only those can
/// flatten it into its row.
impl<'r> FromRow<'r, PgRow> for HistoryFlag {
    fn from_row(row: &'r PgRow) -> sqlx::Result<Self> {
        history_flag(row)
    }
}

/// The history columns as stored. A row that breaks the `nodes_history_policy` check cannot
/// exist, so an `on` row always has its window and start.
fn history_flag(row: &PgRow) -> sqlx::Result<HistoryFlag> {
    let history: Option<bool> = row.try_get("history")?;
    let window_days: Option<i32> = row.try_get("history_window_days")?;
    let since: Option<DateTime<Utc>> = row.try_get("history_since")?;
    let until: Option<DateTime<Utc>> = row.try_get("history_until")?;
    Ok(
        match (
            history,
            window_days.and_then(|days| u16::try_from(days).ok()),
            since,
        ) {
            (Some(true), Some(window_days), Some(since)) => HistoryFlag::On { window_days, since },
            (Some(true), _, _) => {
                return Err(sqlx::Error::ColumnDecode {
                    index: "history".into(),
                    source: "an anchor with history on has no window or start".into(),
                });
            }
            (Some(false), _, since) => HistoryFlag::Off { since, until },
            (None, _, since) => HistoryFlag::Inherit { since, until },
        },
    )
}

/// One row of `nodes` as `NODE_COLUMNS` loads it: everything but the content.
#[derive(Debug, Clone)]
pub struct NodeRow {
    pub id: NodeId,
    /// The physical path, as stored.
    pub path: FsPath,
    pub kind: NodeKind,
    /// For a link, the node it points at.
    pub target_id: Option<NodeId>,
    /// The link's target, loaded with the link (`NODE_COLUMNS`); `None` for other nodes.
    pub target: Option<LinkTarget>,
    /// For a link, whether searches and tree walks go on into its target.
    pub traverse: Option<bool>,
    /// The carrier whose ACL entries govern the node; the node itself when it carries entries.
    pub carrier_id: CarrierId,
    /// The caller's key for the node, unique in the tenant; it moves with the node.
    pub external_key: Option<String>,
    /// For a file, the content hash.
    pub content_hash: Option<ContentHash>,
    /// For a file, the content's length in bytes.
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    /// Starts at 1 and grows by one on every content or metadata write; with `id` it makes
    /// the ETag.
    pub version: Version,
    /// The caller's JSON object for the node.
    pub metadata: serde_json::Value,
    pub created_by: String,
    pub modified_by: String,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
    /// An anchor's history policy; `Inherit` for every other node.
    pub history: HistoryFlag,
    /// Whether a file is executable; `false` for every other node.
    pub executable: bool,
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
            carrier_id: row.try_get("acl_node_id")?,
            external_key: row.try_get("external_key")?,
            content_hash: row.try_get("content_hash")?,
            size_bytes: row.try_get("size_bytes")?,
            media_type: row.try_get("media_type")?,
            version: row.try_get("version")?,
            metadata: row.try_get("metadata")?,
            created_by: row.try_get("created_by")?,
            modified_by: row.try_get("modified_by")?,
            created_at: row.try_get("created_at")?,
            modified_at: row.try_get("modified_at")?,
            history: history_flag(row)?,
            executable: row.try_get("executable")?,
        })
    }
}

/// The target columns of `NODE_COLUMNS`, which the join sets exactly when the row is a link.
fn link_target(row: &PgRow) -> sqlx::Result<Option<LinkTarget>> {
    let path: Option<FsPath> = row.try_get("target_path")?;
    let carrier_id: Option<CarrierId> = row.try_get("target_carrier")?;
    let kind: Option<NodeKind> = row.try_get("target_kind")?;
    let (Some(path), Some(carrier_id), Some(kind)) = (path, carrier_id, kind) else {
        return Ok(None);
    };
    Ok(Some(LinkTarget {
        path,
        carrier_id,
        kind,
    }))
}

impl NodeRow {
    /// The recorded size in bytes. A file's size is written from an unsigned length that fits
    /// an `i64`, so it is never negative; `0` is for links and anchors, which have none.
    pub fn size(&self) -> u64 {
        self.size_bytes
            .map_or(0, |bytes| u64::try_from(bytes).unwrap_or(0))
    }

    pub fn is_carrier(&self) -> bool {
        self.carrier_id == self.id.as_carrier()
    }

    /// The entry shown at `shown_path` (virtual when reached through a link) to a caller with
    /// `perm` on the node's carrier.
    pub fn to_entry(&self, shown_path: &FsPath, perm: Perm) -> EntryMeta {
        self.entry(shown_path, perm.write)
    }

    /// The entry answered after a change the caller just made to the node. The change needed
    /// write access, so the entry says the caller can write.
    pub fn to_entry_after_change(&self, shown_path: &FsPath) -> EntryMeta {
        self.entry(shown_path, true)
    }

    fn entry(&self, shown_path: &FsPath, can_write: bool) -> EntryMeta {
        EntryMeta {
            path: shown_path.clone(),
            name: shown_path.name().to_owned(),
            kind: self.kind,
            implicit: false,
            node_id: Some(self.id),
            size_bytes: self.size_bytes,
            media_type: self.media_type.clone(),
            version: Some(self.version),
            etag: Some(ETag::current(self.id, self.version)),
            content_hash: self.content_hash.map(|sha| sha.to_hex()),
            created_at: Some(self.created_at),
            created_by: Some(self.created_by.clone()),
            modified_at: Some(self.modified_at),
            modified_by: Some(self.modified_by.clone()),
            can_write,
            acl_id: Some(self.carrier_id),
            link_target: self.target.as_ref().map(|target| target.path.clone()),
            traverse: self.traverse,
            metadata: Some(self.metadata.clone()),
            executable: (self.kind == NodeKind::File).then_some(self.executable),
        }
    }
}

/// A node row for unit tests, with placeholder values for everything a test does not set.
#[cfg(test)]
pub(crate) fn test_node(path: &str, kind: NodeKind, carrier_id: CarrierId) -> NodeRow {
    NodeRow {
        id: NodeId::new_v4(),
        path: FsPath::parse(path).unwrap(),
        kind,
        target_id: None,
        target: None,
        traverse: None,
        carrier_id,
        external_key: None,
        content_hash: None,
        size_bytes: None,
        media_type: None,
        version: Version::new(1),
        metadata: serde_json::Value::Null,
        created_by: "t".into(),
        modified_by: "t".into(),
        created_at: Utc::now(),
        modified_at: Utc::now(),
        history: HistoryFlag::Inherit {
            since: None,
            until: None,
        },
        executable: false,
    }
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

/// `NODE_FROM` with each link's target read by one primary-key probe of the tenant (`$1`).
/// `OFFSET 0` keeps the probe a probe: as a generic plan, which does not know the tenant, the
/// planner could otherwise hash all of a large tenant's nodes to join one target.
const NODE_FROM_BY_KEY: &str = "nodes n LEFT JOIN LATERAL (
         SELECT t.path, t.acl_node_id, t.kind FROM nodes t
         WHERE t.tenant_id = $1 AND t.id = n.target_id OFFSET 0) t ON true";

/// `nodes_at_paths_sql` for statements that run as generic plans: the same rows, with the
/// link targets read by key (`NODE_FROM_BY_KEY`).
pub fn nodes_at_paths_by_key_sql() -> String {
    format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM_BY_KEY} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    )
}

/// The node row `id`; an error when it does not exist.
pub async fn fetch_node(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: NodeId,
) -> AppResult<NodeRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(select_nodes("n.id = $2")))
        .bind(tenant)
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .db("fetch_node")
}

/// The node rows at `paths` (stored physical paths), in no order; a path with no row is left
/// out.
pub(crate) async fn fetch_nodes_at(
    conn: &mut PgConnection,
    tenant: TenantId,
    paths: &[String],
) -> AppResult<Vec<NodeRow>> {
    sqlx::query_as(sqlx::AssertSqlSafe(nodes_at_paths_sql()))
        .bind(tenant)
        .bind(paths)
        .fetch_all(&mut *conn)
        .await
        .db("fetch_nodes_at")
}

/// Deletes one node row. Links that target it go with it through the foreign-key cascade;
/// the caller audits both.
pub(crate) async fn delete_node(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: NodeId,
) -> AppResult<()> {
    sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *conn)
        .await
        .db("delete_node")?;
    Ok(())
}

/// A link removed with the node or subtree it targets: what its `unlink` audit row needs.
#[derive(sqlx::FromRow)]
pub(crate) struct LinkRow {
    pub id: NodeId,
    pub path: FsPath,
    #[sqlx(rename = "acl_node_id")]
    pub carrier_id: CarrierId,
}

pub const HAS_DESCENDANTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3)";

pub async fn has_descendants(
    conn: &mut PgConnection,
    tenant: TenantId,
    path: &FsPath,
) -> AppResult<bool> {
    let (lower, upper) = path.descendant_bounds();
    sqlx::query_scalar(HAS_DESCENDANTS_SQL)
        .bind(tenant)
        .bind(lower)
        .bind(upper)
        .fetch_one(&mut *conn)
        .await
        .db("has_descendants")
}

/// A file row as a writer holds it: locked (`FOR UPDATE`) until the transaction ends, so
/// none of these can change meanwhile.
#[derive(Debug, Clone, sqlx::FromRow, serde::Deserialize)]
pub struct LockedFile {
    /// The current version; preconditions compare against it.
    pub version: Version,
    /// The chunk ids of content in S3 (none for inline content), which a write that replaces
    /// or deletes the content drops.
    pub chunk_ids: Option<Vec<Uuid>>,
    /// The file's newest version in its history, if any.
    pub history_change_id: Option<ChangeId>,
    #[sqlx(flatten)]
    #[serde(flatten)]
    pub moved_in: MovedIn,
}

impl LockedFile {
    /// Whether the current-version tag of `node_id` at `version` names the content of this
    /// file, whose id is `id`: its own tag, or one that came with its content.
    pub fn is_named_by(&self, id: NodeId, node_id: NodeId, version: Version) -> bool {
        (id, self.version) == (node_id, version)
            || self
                .moved_in
                .names(self.version, &ETag::current(node_id, version))
    }
}

/// The tags of the files renamed over a file, which name its content until its next write
/// (`store::rename_over`).
#[derive(Debug, Clone, Default, sqlx::FromRow, serde::Deserialize)]
pub struct MovedIn {
    #[sqlx(rename = "moved_in_tags")]
    #[serde(rename = "moved_in_tags")]
    tags: Option<Vec<String>>,
    /// The version of the file that took the content.
    #[sqlx(rename = "moved_in_version")]
    #[serde(rename = "moved_in_version")]
    version: Option<Version>,
}

impl MovedIn {
    /// The tags that count while the file is at `current`.
    pub fn tags_at(&self, current: Version) -> &[String] {
        match &self.tags {
            Some(tags) if self.version == Some(current) => tags,
            _ => &[],
        }
    }

    pub fn names(&self, current: Version, tag: &ETag) -> bool {
        self.tags_at(current)
            .iter()
            .any(|moved| moved == tag.as_str())
    }
}

/// The tags besides its own that name the current content of the file `id` (`MovedIn`). Reads
/// ask only once a tag they were sent is not the file's own.
pub(crate) async fn moved_in_tags(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: NodeId,
) -> AppResult<Vec<ETag>> {
    let tags: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT moved_in_tags FROM nodes
         WHERE tenant_id = $1 AND id = $2 AND moved_in_version = version",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .db("moved_in_tags")?
    .flatten();
    Ok(tags
        .unwrap_or_default()
        .into_iter()
        .map(ETag::from)
        .collect())
}

/// Locks the file `id` and reads what a writer needs from it, in the one statement the write
/// path runs anyway.
pub(crate) async fn locked_file(
    conn: &mut PgConnection,
    tenant: TenantId,
    id: NodeId,
) -> AppResult<LockedFile> {
    sqlx::query_as(
        "SELECT version, chunk_ids, history_change_id, moved_in_tags, moved_in_version FROM nodes
         WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(&mut *conn)
    .await
    .db("locked_file")
}

/// A file row `locked_files` locked.
#[derive(sqlx::FromRow)]
struct LockedRow {
    id: NodeId,
    #[sqlx(flatten)]
    file: LockedFile,
}

/// Locks the rows `ids` `FOR UPDATE` as `locked_file` does, in node-id order, in one statement
/// (the sort runs below the lock, so the rows are locked in that order): a folder restore's
/// files and the sources of the files it returns. An id with no row is left out. No
/// statement for no id.
pub(crate) async fn locked_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    ids: &[NodeId],
) -> AppResult<HashMap<NodeId, LockedFile>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<LockedRow> = sqlx::query_as(
        "SELECT id, version, chunk_ids, history_change_id, moved_in_tags, moved_in_version FROM nodes
         WHERE tenant_id = $1 AND id = ANY($2) ORDER BY id FOR UPDATE",
    )
    .bind(tenant)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await
    .db("restore_lock_rows")?;
    Ok(rows.into_iter().map(|row| (row.id, row.file)).collect())
}
