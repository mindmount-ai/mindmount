use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;
use uuid::Uuid;

use super::node::HistoryFlag;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use crate::store::sql_count;
use mindmount_proto::content_hash::ContentHash;

/// SQL: `column` is the subtree root `$2` or lies strictly between its descendant bounds `$3`
/// and `$4` (`FsPath::descendant_bounds`). The bounds are bound parameters, never expressions
/// like `$2 || '/'`: under row-level security an index condition must compare against a
/// parameter or a column.
macro_rules! in_subtree {
    ($column:literal) => {
        concat!(
            "(",
            $column,
            " = $2 OR (",
            $column,
            " > $3 AND ",
            $column,
            " < $4))"
        )
    };
}
pub(crate) use in_subtree;

/// A node at or under a subtree root, with what tree operations need to check and audit it.
#[derive(sqlx::FromRow)]
pub struct SubtreeRow {
    pub id: NodeId,
    pub path: FsPath,
    pub kind: NodeKind,
    #[sqlx(rename = "acl_node_id")]
    pub carrier_id: CarrierId,
    pub content_hash: Option<ContentHash>,
    pub size_bytes: Option<i64>,
    /// An anchor's own history policy: a move or delete evaluates the policy of every path
    /// in the subtree with the anchors inside it.
    #[sqlx(flatten)]
    pub history: HistoryFlag,
}

impl SubtreeRow {
    /// Whether the node has its own ACL.
    pub fn is_carrier(&self) -> bool {
        self.id.as_carrier() == self.carrier_id
    }
}

/// What a move or delete of a subtree reads back from each row it writes, under the row
/// lock that write takes: the file's newest version and, for a folder delete, the chunk ids
/// it drops (a move returns none: its rows keep their content).
#[derive(Debug, sqlx::FromRow)]
pub struct WrittenRow {
    pub id: NodeId,
    #[sqlx(default)]
    pub chunk_ids: Option<Vec<Uuid>>,
    pub history_change_id: Option<ChangeId>,
}

/// The root's own node, if any, and every node under it, in path order. A subtree of more
/// than `max_nodes` is refused (`too_large`) after reading one row past the cap: a delete or
/// move holds every row in memory and in one transaction.
pub async fn subtree(
    conn: &mut PgConnection,
    tenant: TenantId,
    root: &FsPath,
    max_nodes: usize,
) -> AppResult<Vec<SubtreeRow>> {
    let (lower, upper) = root.descendant_bounds();
    let rows: Vec<SubtreeRow> = sqlx::query_as(concat!(
        "SELECT id, path, kind, acl_node_id, content_hash, size_bytes, history,
                history_window_days, history_since, history_until FROM nodes
         WHERE tenant_id = $1 AND ",
        in_subtree!("path"),
        " ORDER BY path LIMIT $5"
    ))
    .bind(tenant)
    .bind(root.as_str())
    .bind(lower)
    .bind(upper)
    .bind(sql_count(max_nodes.saturating_add(1)))
    .fetch_all(&mut *conn)
    .await
    .db("subtree")?;
    if rows.len() > max_nodes {
        return Err(AppError::too_large(format!(
            "the folder holds more than {max_nodes} entries; delete or move it in smaller parts"
        )));
    }
    Ok(rows)
}
