//! Versions on the write path (spec 5). A version holds its own content: a copy of the inline
//! bytes, or a copy of the live file's manifest (its chunks are shared, never copied in S3).
//! Every new version becomes the file's newest (`nodes.history_change_id`) and ends the one
//! before it.

use std::collections::HashMap;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::VersionKind;
use sqlx::PgConnection;

use super::history_policy::{HistoryPolicy, parent_path};
use super::node::LockedFile;
use super::object_queue::queue_dropped;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use mindmount_proto::content_hash::ContentHash;
use uuid::Uuid;

/// A version a change makes, as `record_versions` writes it.
#[derive(Debug, Clone)]
pub struct NewVersion<'a> {
    /// The change that starts it; also its key.
    pub change_id: ChangeId,
    pub node_id: NodeId,
    /// The file's path at that change.
    pub path: &'a FsPath,
    pub kind: VersionKind,
    /// The content's hash and size; `None` for a delete version.
    pub hash: Option<ContentHash>,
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
/// and points the node at it (not for a delete: the row is gone). Run after the node write,
/// under the node row lock the write holds: the chunk ids are copied from a held row.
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
        .bind(new.hash)
        .bind(new.size)
        .bind(i32::from(new.policy.window_days))
        .bind(new.policy.anchor_id)
        .bind(new.ends_at_start)
        .bind(new.previous)
        .fetch_one(&mut *conn)
        .await
        .db("record_version")?;
    if inserted == 0 {
        return Err(no_version_written());
    }
    Ok(())
}

fn no_version_written() -> AppError {
    AppError::internal("a version's file row was not found where its write left it")
}

/// The content a version copies from a node row `n`, by the read rule: inline bytes, or the
/// node's text as bytes, and none for a file in chunks (its manifest is copied instead). One
/// literal, so every statement that copies a node into a version states the rule once.
macro_rules! version_content_sql {
    () => {
        "CASE WHEN n.chunk_ids IS NULL
              THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END"
    };
}
pub(crate) use version_content_sql;

/// One statement: `previous` ends the version the node pointed at (`$12`) as of this change
/// if it is still current; `inserted` copies the node's content from its row (inline bytes,
/// or its manifest); `pointer` points the node at the new version. A version
/// that ends at its start (`$11`) is superseded by its own change.
const RECORD_VERSION_SQL: &str = concat!(
    "WITH previous AS (
         UPDATE versions SET superseded_by = $2,
                expires_at = now() + make_interval(days => window_days)
         WHERE tenant_id = $1 AND change_id = $12 AND superseded_by IS NULL
     ), inserted AS (
         INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               chunk_ids, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at, superseded_by, expires_at)
         SELECT $1, $2, $3, $4, $5, $6,
                ",
    version_content_sql!(),
    ",
                n.chunk_ids, n.content_blocks, $7, $8, $9, $10, now(),
                CASE WHEN $11 THEN $2::bigint END,
                CASE WHEN $11 THEN now() + make_interval(days => $9) END
         FROM nodes n
         WHERE n.tenant_id = $1 AND n.id = $3
         RETURNING change_id
     ), pointer AS (
         UPDATE nodes SET history_change_id = i.change_id
         FROM inserted i WHERE nodes.tenant_id = $1 AND nodes.id = $3
     )
     SELECT count(*) FROM inserted"
);

/// `RECORD_VERSION_SQL` for a delete version: no content, and no pointer (the row is gone).
const RECORD_DELETE_VERSION_SQL: &str = "WITH previous AS (
         UPDATE versions SET superseded_by = $2,
                expires_at = now() + make_interval(days => window_days)
         WHERE tenant_id = $1 AND change_id = $12 AND superseded_by IS NULL
     ), inserted AS (
         INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               chunk_ids, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at, superseded_by, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, NULL, NULL, NULL, $7, $8, $9, $10, now(),
                 CASE WHEN $11 THEN $2::bigint END,
                 CASE WHEN $11 THEN now() + make_interval(days => $9) END)
         RETURNING change_id
     )
     SELECT count(*) FROM inserted";

/// A restore's source version removed meanwhile (expiry or purge committed first):
/// `not_found`. `subject` names it: "the version" of a file, "a version" of a folder.
pub(crate) fn source_gone(subject: &str) -> AppError {
    AppError::new(
        ErrorCode::NotFound,
        format!("{subject} to restore is gone (its window passed or it was purged)"),
    )
}

/// Records every version of `rows` in one statement, after their node writes: each ends the
/// version its file pointed at if still current, copies its node's content from its row
/// (inline bytes, or its manifest; none for a delete), and becomes the file's newest (not a
/// delete: the row is gone). The caller holds every node row a version copies from. No
/// statement for no row.
pub async fn record_versions(
    conn: &mut PgConnection,
    tenant: TenantId,
    rows: &[NewVersion<'_>],
) -> AppResult<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let change_ids: Vec<ChangeId> = rows.iter().map(|row| row.change_id).collect();
    let node_ids: Vec<NodeId> = rows.iter().map(|row| row.node_id).collect();
    let paths: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
    let parents: Vec<&str> = rows.iter().map(|row| parent_path(row.path)).collect();
    let kinds: Vec<&str> = rows.iter().map(|row| row.kind.as_str()).collect();
    let hashes: Vec<Option<ContentHash>> = rows.iter().map(|row| row.hash).collect();
    let sizes: Vec<Option<i64>> = rows.iter().map(|row| row.size).collect();
    let windows: Vec<i32> = rows
        .iter()
        .map(|row| i32::from(row.policy.window_days))
        .collect();
    let policies: Vec<NodeId> = rows.iter().map(|row| row.policy.anchor_id).collect();
    let ends: Vec<bool> = rows.iter().map(|row| row.ends_at_start).collect();
    let previous: Vec<Option<ChangeId>> = rows.iter().map(|row| row.previous).collect();
    let inserted: i64 = sqlx::query_scalar(RECORD_VERSIONS_SQL)
        .bind(tenant)
        .bind(&change_ids)
        .bind(&node_ids)
        .bind(&paths)
        .bind(&parents)
        .bind(&kinds)
        .bind(&hashes)
        .bind(&sizes)
        .bind(&windows)
        .bind(&policies)
        .bind(&ends)
        .bind(&previous)
        .fetch_one(&mut *conn)
        .await
        .db("record_versions")?;
    if usize::try_from(inserted).ok() != Some(rows.len()) {
        return Err(no_version_written());
    }
    Ok(())
}

/// One statement: `previous` ends the version each file pointed at (`previous`) as of its
/// change if it is still current; `inserted` copies each node's content from its row (inline
/// bytes, or its manifest; nothing for a delete); `pointer` points each node
/// but a deleted one at its new version. A version that ends at its start (`ends`) is
/// superseded by its own change.
pub const RECORD_VERSIONS_SQL: &str = concat!(
    "WITH r AS (
         SELECT * FROM unnest($2::bigint[], $3::uuid[], $4::text[], $5::text[], $6::text[],
                              $7::bytea[], $8::bigint[], $9::int[], $10::uuid[], $11::bool[],
                              $12::bigint[])
             AS r(change_id, node_id, path, parent_path, kind, hash, size, window_days,
                  policy_node_id, ends, previous)
     ), previous AS (
         UPDATE versions v SET superseded_by = r.change_id,
                expires_at = now() + make_interval(days => v.window_days)
         FROM r
         WHERE v.tenant_id = $1 AND v.change_id = r.previous AND v.superseded_by IS NULL
     ), inserted AS (
         INSERT INTO versions (tenant_id, change_id, node_id, path, parent_path, kind, content,
                               chunk_ids, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at, superseded_by, expires_at)
         SELECT $1, r.change_id, r.node_id, r.path, r.parent_path, r.kind,
                ",
    version_content_sql!(),
    ",
                n.chunk_ids, n.content_blocks, r.hash, r.size, r.window_days,
                r.policy_node_id, now(),
                CASE WHEN r.ends THEN r.change_id END,
                CASE WHEN r.ends THEN now() + make_interval(days => r.window_days) END
         FROM r
         LEFT JOIN nodes n ON n.tenant_id = $1 AND n.id = r.node_id AND r.kind <> 'delete'
         WHERE r.kind = 'delete' OR n.id IS NOT NULL
         RETURNING change_id, node_id, kind
     ), pointer AS (
         UPDATE nodes SET history_change_id = i.change_id
         FROM inserted i
         WHERE nodes.tenant_id = $1 AND nodes.id = i.node_id AND i.kind <> 'delete'
     )
     SELECT count(*) FROM inserted"
);

/// What `try_merge` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    NotMerged,
    /// The save replaced the newest version's content; the chunk ids that version held
    /// before (none for inline content) left it.
    Merged {
        replaced_ids: Vec<Uuid>,
    },
}

/// Merges a save into the file's newest version when the merge rule holds (spec 5): the
/// version is current, a save started it, by `principal` through `actor`, in the same clock
/// minute (database clock, transaction start). The version's content copy, manifest, hash,
/// size and `updated_at` are replaced from the node row, which the save holds; run after the
/// node write, for a save of a file whose folder is versioned now (never a restore).
pub async fn try_merge(
    conn: &mut PgConnection,
    tenant: TenantId,
    node_id: NodeId,
    locked: &LockedFile,
    principal: &str,
    actor: &str,
) -> AppResult<MergeOutcome> {
    let Some(newest) = locked.history_change_id else {
        return Ok(MergeOutcome::NotMerged);
    };
    let merged: Option<Option<Vec<Uuid>>> = sqlx::query_scalar(MERGE_SQL)
        .bind(tenant)
        .bind(newest)
        .bind(principal)
        .bind(node_id)
        .bind(actor)
        .fetch_optional(&mut *conn)
        .await
        .db("try_merge")?;
    Ok(match merged {
        Some(replaced) => MergeOutcome::Merged {
            replaced_ids: replaced.unwrap_or_default(),
        },
        None => MergeOutcome::NotMerged,
    })
}

/// The merge rule is the `target` condition; the old chunk ids are read there, in the
/// statement that replaces them, under the version's row lock.
pub const MERGE_SQL: &str = concat!(
    "WITH target AS (
         SELECT v.change_id, v.chunk_ids AS old_ids FROM versions v
         JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
         WHERE v.tenant_id = $1 AND v.change_id = $2 AND v.node_id = $4
           AND v.superseded_by IS NULL AND v.kind = 'save'
           AND c.principal = $3 AND c.actor = $5
           AND date_trunc('minute', v.updated_at) = date_trunc('minute', now())
         FOR UPDATE OF v
     )
     UPDATE versions v
     SET content = ",
    version_content_sql!(),
    ",
         chunk_ids = n.chunk_ids, content_blocks = n.content_blocks,
         content_hash = n.content_hash,
         size_bytes = n.size_bytes, updated_at = now()
     FROM target t, nodes n
     WHERE v.tenant_id = $1 AND v.change_id = t.change_id AND n.tenant_id = $1 AND n.id = $4
     RETURNING t.old_ids"
);

/// A save that may merge into its file's newest version, for `try_merge_many`.
#[derive(Debug, Clone, Copy)]
pub struct MergeItem<'a> {
    pub node: NodeId,
    /// The file's newest version, as its row lock read it.
    pub newest: ChangeId,
    pub principal: &'a str,
    pub actor: &'a str,
}

/// Merges each save into its file's newest version when the merge rule holds (spec 5), in one
/// statement: the version is current, a save started it, by the item's principal through its
/// actor, in the same clock minute (database clock, transaction start). The version's content
/// copy, manifest, hash, size and `updated_at` are replaced from the node row, which the caller
/// holds; run after the node writes, for saves of files whose folder is versioned now (never a
/// restore).
/// Returns the merged files, each with the chunk ids its version held before (which left
/// it). No statement for no item.
pub async fn try_merge_many(
    conn: &mut PgConnection,
    tenant: TenantId,
    items: &[MergeItem<'_>],
) -> AppResult<HashMap<NodeId, Vec<Uuid>>> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let newest: Vec<ChangeId> = items.iter().map(|item| item.newest).collect();
    let nodes: Vec<NodeId> = items.iter().map(|item| item.node).collect();
    let principals: Vec<&str> = items.iter().map(|item| item.principal).collect();
    let actors: Vec<&str> = items.iter().map(|item| item.actor).collect();
    let merged: Vec<(NodeId, Option<Vec<Uuid>>)> = sqlx::query_as(MERGE_MANY_SQL)
        .bind(tenant)
        .bind(&newest)
        .bind(&nodes)
        .bind(&principals)
        .bind(&actors)
        .fetch_all(&mut *conn)
        .await
        .db("try_merge_many")?;
    Ok(merged
        .into_iter()
        .map(|(node, ids)| (node, ids.unwrap_or_default()))
        .collect())
}

/// The merge rule is the `target` condition, per item; the old chunk ids are read there, in
/// the statement that replaces them, under the version's row lock.
pub const MERGE_MANY_SQL: &str = concat!(
    "WITH m AS (
         SELECT * FROM unnest($2::bigint[], $3::uuid[], $4::text[], $5::text[])
                       AS m(newest, node_id, principal, actor)
     ), target AS (
         SELECT v.change_id, v.node_id, v.chunk_ids AS old_ids FROM m
         JOIN versions v ON v.tenant_id = $1 AND v.change_id = m.newest AND v.node_id = m.node_id
         JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
         WHERE v.superseded_by IS NULL AND v.kind = 'save'
           AND c.principal = m.principal AND c.actor = m.actor
           AND date_trunc('minute', v.updated_at) = date_trunc('minute', now())
         FOR UPDATE OF v
     )
     UPDATE versions v
     SET content = ",
    version_content_sql!(),
    ",
         chunk_ids = n.chunk_ids, content_blocks = n.content_blocks,
         content_hash = n.content_hash,
         size_bytes = n.size_bytes, updated_at = now()
     FROM target t, nodes n
     WHERE v.tenant_id = $1 AND v.change_id = t.change_id AND n.tenant_id = $1
       AND n.id = t.node_id
     RETURNING t.node_id, t.old_ids"
);

/// A file whose newest version a change ends, for `end_newest_many`.
#[derive(Debug, Clone, Copy)]
pub struct Ending {
    pub node: NodeId,
    /// The file's newest version, as its row lock read it; `None`: nothing to end.
    pub newest: Option<ChangeId>,
    /// The change that ends it.
    pub ending: ChangeId,
}

/// The history statements of a change set: the versions it records and the newest versions
/// it ends. `record` writes each list in one statement, none for an empty one.
#[derive(Debug, Default)]
pub struct HistoryWrites<'a> {
    pub versions: Vec<NewVersion<'a>>,
    pub endings: Vec<Ending>,
}

impl<'a> HistoryWrites<'a> {
    /// A file the change `change_id` deletes (or a move replaces) at `path`: where `policy`
    /// versions that path now, a delete version, ended by its own change; elsewhere the end
    /// of the file's newest version (`newest`, as its row lock read it).
    pub fn delete(
        &mut self,
        change_id: ChangeId,
        node_id: NodeId,
        path: &'a FsPath,
        policy: Option<&'a HistoryPolicy>,
        newest: Option<ChangeId>,
    ) {
        match policy {
            Some(policy) => self.versions.push(NewVersion {
                change_id,
                node_id,
                path,
                kind: VersionKind::Delete,
                hash: None,
                size: None,
                policy,
                ends_at_start: true,
                previous: newest,
            }),
            None => self.end(node_id, newest, change_id),
        }
    }

    /// The end of a file's newest version (`newest`) by the change `ending`.
    pub fn end(&mut self, node: NodeId, newest: Option<ChangeId>, ending: ChangeId) {
        self.endings.push(Ending {
            node,
            newest,
            ending,
        });
    }

    /// Records the versions, then ends the newest versions, after the node writes.
    pub async fn record(&self, conn: &mut PgConnection, tenant: TenantId) -> AppResult<()> {
        record_versions(conn, tenant, &self.versions).await?;
        end_newest_many(conn, tenant, &self.endings).await
    }
}

/// `end_newest_many`'s statement: `$2` the newest versions, `$3` the changes that end them,
/// `$4` their files.
pub const END_NEWEST_MANY_SQL: &str = "WITH e AS (
         SELECT * FROM unnest($2::bigint[], $3::bigint[], $4::uuid[])
             AS e(newest, ending, node_id)
     ), ended AS (
         UPDATE versions v SET superseded_by = e.ending,
                expires_at = now() + make_interval(days => v.window_days)
         FROM e WHERE v.tenant_id = $1 AND v.change_id = e.newest AND v.superseded_by IS NULL
     )
     UPDATE nodes n SET history_change_id = NULL
     FROM e WHERE n.tenant_id = $1 AND n.id = e.node_id";

/// Ends each file's newest version as of its change and clears its pointer, in one statement:
/// a content change, a delete or a move of a file whose folder is no longer versioned, so the
/// version stops answering for later moments. No statement when no item has a pointer. A
/// deleted file's pointer went with its row.
pub async fn end_newest_many(
    conn: &mut PgConnection,
    tenant: TenantId,
    items: &[Ending],
) -> AppResult<()> {
    let (newest, (endings, nodes)): (Vec<ChangeId>, (Vec<ChangeId>, Vec<NodeId>)) = items
        .iter()
        .filter_map(|item| Some((item.newest?, (item.ending, item.node))))
        .unzip();
    if newest.is_empty() {
        return Ok(());
    }
    sqlx::query(END_NEWEST_MANY_SQL)
        .bind(tenant)
        .bind(&newest)
        .bind(&endings)
        .bind(&nodes)
        .execute(&mut *conn)
        .await
        .db("end_newest_many")?;
    Ok(())
}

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

/// What `release` removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Released {
    /// Versions removed.
    pub count: u64,
    /// The logical bytes they held: inline bytes, plus each chunked version's size (chunks
    /// that several versions share count once per version). What a release frees in object
    /// storage is known only when the delete worker deletes.
    pub bytes: u64,
}

impl Released {
    pub fn add(&mut self, other: Self) {
        self.count += other.count;
        self.bytes += other.bytes;
    }
}

/// A removed version, as `RELEASE_VERSIONS_SQL` returns it.
#[derive(sqlx::FromRow)]
struct RemovedVersion {
    chunk_ids: Option<Vec<Uuid>>,
    bytes: i64,
}

/// Removes `versions` for expiry and purge (spec 6): their rows (inline bytes go with them),
/// the pointer of a live file that names one (a moved-out file whose window passed), then
/// queues every chunk id they held (`queue_dropped`: one statement, no cap and no lock),
/// whether or not another row still holds it, since the delete worker checks. The caller
/// holds the rows: the node rows, then the version rows; the queue rows come last.
pub async fn release(
    conn: &mut PgConnection,
    tenant: TenantId,
    versions: &[ChangeId],
) -> AppResult<Released> {
    if versions.is_empty() {
        return Ok(Released::default());
    }
    let removed: Vec<RemovedVersion> = sqlx::query_as(RELEASE_VERSIONS_SQL)
        .bind(tenant)
        .bind(versions)
        .fetch_all(&mut *conn)
        .await
        .db("release_versions")?;
    let released = Released {
        count: removed.len() as u64,
        bytes: removed
            .iter()
            .map(|version| u64::try_from(version.bytes).unwrap_or_default())
            .sum(),
    };
    let dropped: Vec<Uuid> = removed
        .into_iter()
        .filter_map(|version| version.chunk_ids)
        .flatten()
        .collect();
    queue_dropped(conn, tenant, &dropped).await?;
    Ok(released)
}

/// Deletes the versions `$2` and clears each live file's pointer that names one of them
/// (found by the version's node, under the node row lock the caller holds). Returns each
/// removed version's chunk ids and its logical size: the inline bytes, or the file's size.
pub const RELEASE_VERSIONS_SQL: &str = "WITH removed AS (
         DELETE FROM versions
         WHERE tenant_id = $1 AND change_id = ANY($2::bigint[])
         RETURNING change_id, node_id, chunk_ids,
                   CASE WHEN chunk_ids IS NULL THEN coalesce(octet_length(content), 0)::bigint
                        ELSE coalesce(size_bytes, 0) END AS bytes
     ), cleared AS (
         UPDATE nodes n SET history_change_id = NULL
         FROM removed r
         WHERE n.tenant_id = $1 AND n.id = r.node_id AND n.history_change_id = r.change_id
     )
     SELECT chunk_ids, bytes FROM removed";

/// The content a restore writes back: a version's manifest (its chunk ids and block hashes),
/// or its own inline bytes.
#[derive(Debug, sqlx::FromRow)]
pub struct SourceVersion {
    pub chunk_ids: Option<Vec<Uuid>>,
    pub content_blocks: Option<Vec<u8>>,
    pub content: Option<Vec<u8>>,
    pub content_hash: Option<ContentHash>,
    pub size_bytes: Option<i64>,
}

/// Locks a restore's source version `FOR SHARE` and reads its content. Held to the end of
/// the write, so expiry (`SKIP LOCKED`) skips the row and purge waits for it while the
/// restore copies its chunk ids: the invariant's held row.
pub const LOCK_SOURCE_VERSION_SQL: &str = "SELECT chunk_ids, content_blocks, content, content_hash,
            size_bytes
     FROM versions WHERE tenant_id = $1 AND change_id = $2 AND kind <> 'delete'
     FOR SHARE";

/// The version `change_id` as a restore writes it back, locked `FOR SHARE` until the
/// transaction ends. Run after the destination's node row lock (the lock order). A version
/// removed meanwhile (expiry or purge committed first) answers `not_found`.
pub async fn lock_source(
    conn: &mut PgConnection,
    tenant: TenantId,
    change_id: ChangeId,
) -> AppResult<SourceVersion> {
    let source: Option<SourceVersion> = sqlx::query_as(LOCK_SOURCE_VERSION_SQL)
        .bind(tenant)
        .bind(change_id)
        .fetch_optional(&mut *conn)
        .await
        .db("lock_source_version")?;
    source.ok_or_else(|| source_gone("the version"))
}

/// A version's own inline bytes, by its start change.
pub const READ_VERSION_CONTENT_SQL: &str =
    "SELECT content FROM versions WHERE tenant_id = $1 AND change_id = $2";

/// The inline bytes a version holds, for a read at a moment. A version whose content is in S3
/// is read through its manifest instead.
pub async fn read_inline_content(
    conn: &mut PgConnection,
    tenant: TenantId,
    change_id: ChangeId,
) -> AppResult<Vec<u8>> {
    let content: Option<Option<Vec<u8>>> = sqlx::query_scalar(READ_VERSION_CONTENT_SQL)
        .bind(tenant)
        .bind(change_id)
        .fetch_optional(&mut *conn)
        .await
        .db("read_version_content")?;
    content
        .flatten()
        .ok_or_else(|| AppError::internal("version row has no content in Postgres"))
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
            "c.principal = $3",
            "c.actor = $5",
            "date_trunc('minute', v.updated_at) = date_trunc('minute', now())",
        ] {
            assert!(MERGE_SQL.contains(condition), "{condition}");
        }
    }

    /// The batch merge states the same rule, per item.
    #[test]
    fn the_batch_merge_rule_names_every_condition() {
        for condition in [
            "v.change_id = m.newest",
            "v.superseded_by IS NULL",
            "v.kind = 'save'",
            "c.principal = m.principal",
            "c.actor = m.actor",
            "date_trunc('minute', v.updated_at) = date_trunc('minute', now())",
        ] {
            assert!(MERGE_MANY_SQL.contains(condition), "{condition}");
        }
    }
}
