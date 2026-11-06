use std::collections::HashSet;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::Access;
use crate::error::{AppError, AppResult};

/// A node at or under a subtree root, with what tree operations need to check and audit it.
#[derive(sqlx::FromRow)]
pub struct SubtreeRow {
    pub id: Uuid,
    pub path: String,
    pub kind: NodeKind,
    pub acl_node_id: Uuid,
    pub content_sha256: Option<Vec<u8>>,
    pub size_bytes: Option<i64>,
}

/// The root's own node, if any, and every node under it, in path order.
pub async fn subtree(
    conn: &mut PgConnection,
    tenant: Uuid,
    root: &FsPath,
) -> AppResult<Vec<SubtreeRow>> {
    let (lower, upper) = root.descendant_bounds();
    Ok(sqlx::query_as(
        "SELECT id, path, kind, acl_node_id, content_sha256, size_bytes FROM nodes
         WHERE tenant_id = $1 AND (path = $2 OR (path > $3 AND path < $4)) ORDER BY path",
    )
    .bind(tenant)
    .bind(root.as_str())
    .bind(lower)
    .bind(upper)
    .fetch_all(&mut *conn)
    .await?)
}

impl Access<'_> {
    /// All or nothing: the caller must be able to write every carrier the subtree's nodes
    /// use.
    pub async fn check_subtree_writable(
        &mut self,
        conn: &mut PgConnection,
        rows: &[SubtreeRow],
    ) -> AppResult<()> {
        let carriers: HashSet<Uuid> = rows.iter().map(|row| row.acl_node_id).collect();
        for carrier in carriers {
            if !self.perm(conn, carrier).await?.write {
                return Err(AppError::forbidden("part of the subtree is not writable"));
            }
        }
        Ok(())
    }
}
