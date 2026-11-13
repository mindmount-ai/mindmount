//! Versions on the write path (spec 5). A version holds its own content: a copy of the inline
//! bytes, or the same S3 key as the live file had (never an S3 copy). Every new version
//! becomes the file's newest (`nodes.history_change_id`) and ends the one before it.

use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::VersionKind;
use sqlx::PgConnection;

use super::history_policy::{HistoryPolicy, parent_path};
use super::node::LockedFile;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::{Sha256, TenantId};

/// A version a change makes, as `record_version` writes it.
#[derive(Debug, Clone)]
pub struct NewVersion<'a> {
    /// The change that starts it; also its key.
    pub change_id: ChangeId,
    pub node_id: NodeId,
    /// The file's path at that change.
    pub path: &'a FsPath,
    pub kind: VersionKind,
    /// The content's hash and size; `None` for a delete version.
    pub sha: Option<Sha256>,
    pub size: Option<i64>,
    /// The policy at its own path (a move out: the source's).
    pub policy: &'a HistoryPolicy,
    /// Ended by its own change: a delete, or a move out of versioned folders.
    pub ends_at_start: bool,
    /// The file's newest version before this change (the pointer it held), ended by it.
    pub previous: Option<ChangeId>,
}

/// Records `new` in one statement: ends the previous newest version if it is still current,
/// inserts the version with a copy of the node's content from its row (none for a delete),
/// and points the node at it (not for a delete: the row is gone). Run after the node write.
/// When the node's content is in S3, the caller holds the key's lock (`lock_keys`), and the
/// statement copies the key only if it is not queued; otherwise nothing is written and the
/// change fails with `unavailable`.
pub async fn record_version(
    conn: &mut PgConnection,
    tenant: TenantId,
    new: &NewVersion<'_>,
) -> AppResult<()> {
    let sql = if new.kind == VersionKind::Delete {
        RECORD_DELETE_VERSION_SQL
    } else {
        RECORD_VERSION_SQL
    };
    let inserted: i64 = sqlx::query_scalar(sql)
        .bind(tenant)
        .bind(new.change_id)
        .bind(new.node_id)
        .bind(new.path.as_str())
        .bind(parent_path(new.path))
        .bind(new.kind)
        .bind(new.sha)
        .bind(new.size)
        .bind(i32::from(new.policy.window_days))
        .bind(new.policy.anchor_id)
        .bind(new.ends_at_start)
        .bind(new.previous)
        .fetch_one(&mut *conn)
        .await
        .db("record_version")?;
    if inserted == 0 {
        return Err(content_released());
    }
    Ok(())
}

fn content_released() -> AppError {
    AppError::unavailable("the file's content was released while its version was written; retry")
}

/// One statement: `previous` ends the version the node pointed at (`$12`) as of this change
/// if it is still current; `inserted` copies the node's content from its row (inline bytes,
/// or the key if it is not queued); `pointer` points the node at the new version. A version
/// that ends at its start (`$11`) is superseded by its own change.
const RECORD_VERSION_SQL: &str = "WITH previous AS (
         UPDATE versions SET superseded_by = $2,
                expires_at = now() + make_interval(days => window_days)
         WHERE tenant_id = $1 AND change_id = $12 AND superseded_by IS NULL
     ), inserted AS (
         INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               object_key, content_sha256, size_bytes, window_days,
                               policy_node_id, updated_at, superseded_by, expires_at)
         SELECT $1, $2, $3, $4, $5, $6,
                CASE WHEN n.object_key IS NULL
                     THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END,
                n.object_key, $7, $8, $9, $10, now(),
                CASE WHEN $11 THEN $2::bigint END,
                CASE WHEN $11 THEN now() + make_interval(days => $9) END
         FROM nodes n
         WHERE n.tenant_id = $1 AND n.id = $3
           AND (n.object_key IS NULL OR NOT EXISTS (
               SELECT 1 FROM object_deletes d
               WHERE d.tenant_id = $1 AND d.object_key = n.object_key))
         RETURNING change_id
     ), pointer AS (
         UPDATE nodes SET history_change_id = i.change_id
         FROM inserted i WHERE nodes.tenant_id = $1 AND nodes.id = $3
     )
     SELECT count(*) FROM inserted";

/// `RECORD_VERSION_SQL` for a delete version: no content, and no pointer (the row is gone).
const RECORD_DELETE_VERSION_SQL: &str = "WITH previous AS (
         UPDATE versions SET superseded_by = $2,
                expires_at = now() + make_interval(days => window_days)
         WHERE tenant_id = $1 AND change_id = $12 AND superseded_by IS NULL
     ), inserted AS (
         INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               object_key, content_sha256, size_bytes, window_days,
                               policy_node_id, updated_at, superseded_by, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, NULL, NULL, $7, $8, $9, $10, now(),
                 CASE WHEN $11 THEN $2::bigint END,
                 CASE WHEN $11 THEN now() + make_interval(days => $9) END)
         RETURNING change_id
     )
     SELECT count(*) FROM inserted";

/// What `try_merge` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    NotMerged,
    /// The save replaced the newest version's content; the key that version held before, if
    /// any, lost a reference.
    Merged {
        replaced_key: Option<BlobKey>,
    },
}

/// Merges a save into the file's newest version when the merge rule holds (spec 5): the
/// version is current, a save started it, by `actor`, in the same clock minute (database
/// clock, transaction start). The version's content copy, key, hash, size and `updated_at`
/// are replaced from the node row; run after the node write, for a save of a file whose
/// folder is versioned now (never a restore). When the node's new content is in S3, the
/// caller holds its key lock.
pub async fn try_merge(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_id: NodeId,
    locked: &LockedFile,
    actor: &str,
) -> AppResult<MergeOutcome> {
    let Some(newest) = locked.history_change_id else {
        return Ok(MergeOutcome::NotMerged);
    };
    let merged: Option<Option<BlobKey>> = sqlx::query_scalar(MERGE_SQL)
        .bind(tenant)
        .bind(newest)
        .bind(actor)
        .bind(node_id)
        .fetch_optional(&mut *conn)
        .await
        .db("try_merge")?;
    Ok(match merged {
        Some(replaced_key) => MergeOutcome::Merged { replaced_key },
        None => MergeOutcome::NotMerged,
    })
}

/// The merge rule is the `target` condition; the old key is read there, in the statement
/// that replaces it. A key that was queued meanwhile is never copied: no merge then.
pub const MERGE_SQL: &str = "WITH target AS (
         SELECT v.change_id, v.object_key AS old_key FROM versions v
         JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
         WHERE v.tenant_id = $1 AND v.change_id = $2 AND v.node_id = $4
           AND v.superseded_by IS NULL AND v.kind = 'save' AND c.actor = $3
           AND date_trunc('minute', v.updated_at) = date_trunc('minute', now())
         FOR UPDATE OF v
     )
     UPDATE versions v
     SET content = CASE WHEN n.object_key IS NULL
                        THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END,
         object_key = n.object_key, content_sha256 = n.content_sha256,
         size_bytes = n.size_bytes, updated_at = now()
     FROM target t, nodes n
     WHERE v.tenant_id = $1 AND v.change_id = t.change_id AND n.tenant_id = $1 AND n.id = $4
       AND (n.object_key IS NULL OR NOT EXISTS (
           SELECT 1 FROM object_deletes d WHERE d.tenant_id = $1 AND d.object_key = n.object_key))
     RETURNING t.old_key";

/// Ends the file's newest version as of the change `ending` and clears its pointer: a
/// content change or a delete of a file whose folder is no longer versioned, so the version
/// stops answering for later moments. No statement when the pointer is not set.
pub async fn end_newest(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_id: NodeId,
    locked: &LockedFile,
    ending: ChangeId,
) -> AppResult<()> {
    let Some(newest) = locked.history_change_id else {
        return Ok(());
    };
    sqlx::query(
        "WITH ended AS (
             UPDATE versions SET superseded_by = $3,
                    expires_at = now() + make_interval(days => window_days)
             WHERE tenant_id = $1 AND change_id = $2 AND superseded_by IS NULL
         )
         UPDATE nodes SET history_change_id = NULL WHERE tenant_id = $1 AND id = $4",
    )
    .bind(tenant)
    .bind(newest)
    .bind(ending)
    .bind(node_id)
    .execute(&mut *conn)
    .await
    .db("end_newest")?;
    Ok(())
}

/// The key the version `change_id` holds, read ahead of the key locks of a write that adds
/// a reference, so a merge's replaced key is locked with the rest.
pub async fn version_key(
    conn: &mut PgConnection,
    tenant: TenantId,
    change_id: ChangeId,
) -> AppResult<Option<BlobKey>> {
    let key: Option<Option<BlobKey>> = sqlx::query_scalar(
        "SELECT object_key FROM versions WHERE tenant_id = $1 AND change_id = $2",
    )
    .bind(tenant)
    .bind(change_id)
    .fetch_optional(&mut *conn)
    .await
    .db("version_key")?;
    Ok(key.flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The merge rule is one `WHERE` in `MERGE_SQL`; integration tests run it. Each of its
    /// parts is named here so that dropping one fails at once.
    #[test]
    fn the_merge_rule_names_every_condition() {
        for condition in [
            "v.change_id = $2",
            "v.superseded_by IS NULL",
            "v.kind = 'save'",
            "c.actor = $3",
            "date_trunc('minute', v.updated_at) = date_trunc('minute', now())",
        ] {
            assert!(MERGE_SQL.contains(condition), "{condition}");
        }
    }
}
