//! Versions on the write path (spec 5). A version holds its own content: a copy of the inline
//! bytes, or the same S3 key as the live file had (never an S3 copy). Every new version
//! becomes the file's newest (`nodes.history_change_id`) and ends the one before it.

use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::VersionKind;
use sqlx::PgConnection;

use super::history_policy::{HistoryPolicy, parent_path};
use super::node::LockedFile;
use super::object_queue::release_keys;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;
use mindmount_proto::content_hash::ContentHash;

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
                               object_key, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at, superseded_by, expires_at)
         SELECT $1, $2, $3, $4, $5, $6,
                CASE WHEN n.object_key IS NULL
                     THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END,
                n.object_key, n.content_blocks, $7, $8, $9, $10, now(),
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
                               object_key, content_blocks, content_hash, size_bytes,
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
/// (inline bytes, or the S3 key; none for a delete), and becomes the file's newest (not a
/// delete: the row is gone). The caller holds the locks of every key a row copies (`lock_keys`)
/// and the statement copies a key only if it is not queued; if one was queued meanwhile,
/// nothing is written and the change fails with `unavailable`. No statement for no row.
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
        return Err(content_released());
    }
    Ok(())
}

/// One statement: `previous` ends the version each file pointed at (`previous`) as of its
/// change if it is still current; `inserted` copies each node's content from its row (inline
/// bytes, or the key if it is not queued; nothing for a delete); `pointer` points each node
/// but a deleted one at its new version. A version that ends at its start (`ends`) is
/// superseded by its own change.
pub const RECORD_VERSIONS_SQL: &str = "WITH r AS (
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
                               object_key, content_blocks, content_hash, size_bytes,
                               window_days, policy_node_id, updated_at, superseded_by, expires_at)
         SELECT $1, r.change_id, r.node_id, r.path, r.parent_path, r.kind,
                CASE WHEN n.object_key IS NULL
                     THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END,
                n.object_key, n.content_blocks, r.hash, r.size, r.window_days,
                r.policy_node_id, now(),
                CASE WHEN r.ends THEN r.change_id END,
                CASE WHEN r.ends THEN now() + make_interval(days => r.window_days) END
         FROM r
         LEFT JOIN nodes n ON n.tenant_id = $1 AND n.id = r.node_id AND r.kind <> 'delete'
         WHERE r.kind = 'delete'
            OR (n.id IS NOT NULL AND (n.object_key IS NULL OR NOT EXISTS (
                SELECT 1 FROM object_deletes d
                WHERE d.tenant_id = $1 AND d.object_key = n.object_key)))
         RETURNING change_id, node_id, kind
     ), pointer AS (
         UPDATE nodes SET history_change_id = i.change_id
         FROM inserted i
         WHERE nodes.tenant_id = $1 AND nodes.id = i.node_id AND i.kind <> 'delete'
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
         object_key = n.object_key, content_blocks = n.content_blocks,
         content_hash = n.content_hash,
         size_bytes = n.size_bytes, updated_at = now()
     FROM target t, nodes n
     WHERE v.tenant_id = $1 AND v.change_id = t.change_id AND n.tenant_id = $1 AND n.id = $4
       AND (n.object_key IS NULL OR NOT EXISTS (
           SELECT 1 FROM object_deletes d WHERE d.tenant_id = $1 AND d.object_key = n.object_key))
     RETURNING t.old_key";

/// A save that may merge into its file's newest version, for `try_merge_many`.
#[derive(Debug, Clone, Copy)]
pub struct MergeItem<'a> {
    pub node: NodeId,
    /// The file's newest version, as its row lock read it.
    pub newest: ChangeId,
    pub actor: &'a str,
}

/// Merges each save into its file's newest version when the merge rule holds (spec 5), in one
/// statement: the version is current, a save started it, by the item's actor, in the same
/// clock minute (database clock, transaction start). The version's content copy, key, hash,
/// size and `updated_at` are replaced from the node row; run after the node writes, for saves
/// of files whose folder is versioned now (never a restore). When a node's new content is in
/// S3, the caller holds its key lock. Returns the merged files, each with the key its version
/// held before (which lost a reference). No statement for no item.
pub async fn try_merge_many(
    conn: &mut PgConnection,
    tenant: TenantId,
    items: &[MergeItem<'_>],
) -> AppResult<HashMap<NodeId, Option<BlobKey>>> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let newest: Vec<ChangeId> = items.iter().map(|item| item.newest).collect();
    let nodes: Vec<NodeId> = items.iter().map(|item| item.node).collect();
    let actors: Vec<&str> = items.iter().map(|item| item.actor).collect();
    let merged: Vec<(NodeId, Option<BlobKey>)> = sqlx::query_as(MERGE_MANY_SQL)
        .bind(tenant)
        .bind(&newest)
        .bind(&nodes)
        .bind(&actors)
        .fetch_all(&mut *conn)
        .await
        .db("try_merge_many")?;
    Ok(merged.into_iter().collect())
}

/// The merge rule is the `target` condition, per item; the old key is read there, in the
/// statement that replaces it. A key that was queued meanwhile is never copied: no merge then.
pub const MERGE_MANY_SQL: &str = "WITH m AS (
         SELECT * FROM unnest($2::bigint[], $3::uuid[], $4::text[]) AS m(newest, node_id, actor)
     ), target AS (
         SELECT v.change_id, v.node_id, v.object_key AS old_key FROM m
         JOIN versions v ON v.tenant_id = $1 AND v.change_id = m.newest AND v.node_id = m.node_id
         JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
         WHERE v.superseded_by IS NULL AND v.kind = 'save' AND c.actor = m.actor
           AND date_trunc('minute', v.updated_at) = date_trunc('minute', now())
         FOR UPDATE OF v
     )
     UPDATE versions v
     SET content = CASE WHEN n.object_key IS NULL
                        THEN coalesce(n.content_bytes, convert_to(n.content_text, 'UTF8')) END,
         object_key = n.object_key, content_blocks = n.content_blocks,
         content_hash = n.content_hash,
         size_bytes = n.size_bytes, updated_at = now()
     FROM target t, nodes n
     WHERE v.tenant_id = $1 AND v.change_id = t.change_id AND n.tenant_id = $1
       AND n.id = t.node_id
       AND (n.object_key IS NULL OR NOT EXISTS (
           SELECT 1 FROM object_deletes d WHERE d.tenant_id = $1 AND d.object_key = n.object_key))
     RETURNING t.node_id, t.old_key";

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

/// What `release` removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Released {
    /// Versions removed.
    pub count: u64,
    /// The content they held: inline bytes, plus the size of each S3 key (a key that several
    /// versions share counts once per version).
    pub bytes: u64,
    /// The size of the objects queued for deletion: the keys no node and no version
    /// references any more.
    pub bytes_queued: u64,
}

impl Released {
    pub fn add(&mut self, other: Self) {
        self.count += other.count;
        self.bytes += other.bytes;
        self.bytes_queued += other.bytes_queued;
    }
}

/// A removed version, as `RELEASE_VERSIONS_SQL` returns it.
#[derive(sqlx::FromRow)]
struct RemovedVersion {
    object_key: Option<BlobKey>,
    bytes: i64,
}

/// Removes `versions` for expiry and purge (spec 6): their rows (inline bytes go with them),
/// the pointer of a live file that names one (a moved-out file whose window passed), then
/// `release_keys` for their keys, which queues only a key that no node and no other version
/// references. Every version holds its own content, so removing any of them never touches
/// another's. The caller holds the rows: the node rows, then the version rows; the key locks
/// come last, inside `release_keys`.
pub async fn release(
    conn: &mut PgConnection,
    tenant: TenantId,
    versions: &[ChangeId],
    grace: Duration,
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
    let mut key_sizes: HashMap<&BlobKey, u64> = HashMap::new();
    let mut bytes = 0;
    for version in &removed {
        let size = u64::try_from(version.bytes).unwrap_or_default();
        bytes += size;
        if let Some(key) = &version.object_key {
            key_sizes.insert(key, size);
        }
    }
    let keys: Vec<&BlobKey> = key_sizes.keys().copied().collect();
    let queued = release_keys(conn, tenant, &keys, grace).await?;
    Ok(Released {
        count: removed.len() as u64,
        bytes,
        bytes_queued: queued.iter().filter_map(|key| key_sizes.get(key)).sum(),
    })
}

/// Deletes the versions `$2` and clears each live file's pointer that names one of them
/// (found by the version's node, under the node row lock the caller holds). Returns each
/// removed version's key and its content size: the inline bytes, or the object's size.
pub const RELEASE_VERSIONS_SQL: &str = "WITH removed AS (
         DELETE FROM versions
         WHERE tenant_id = $1 AND change_id = ANY($2::bigint[])
         RETURNING change_id, node_id, object_key,
                   CASE WHEN object_key IS NULL THEN coalesce(octet_length(content), 0)::bigint
                        ELSE coalesce(size_bytes, 0) END AS bytes
     ), cleared AS (
         UPDATE nodes n SET history_change_id = NULL
         FROM removed r
         WHERE n.tenant_id = $1 AND n.id = r.node_id AND n.history_change_id = r.change_id
     )
     SELECT object_key, bytes FROM removed";

/// The content a restore writes back: a version's key with its block hashes, or its own
/// inline bytes.
#[derive(Debug, sqlx::FromRow)]
pub struct SourceVersion {
    pub object_key: Option<BlobKey>,
    pub content_blocks: Option<Vec<u8>>,
    pub content: Option<Vec<u8>>,
    pub content_hash: Option<ContentHash>,
    pub size_bytes: Option<i64>,
}

/// Locks a restore's source version `FOR SHARE` and reads its content. Held to the end of
/// the write, so expiry (`SKIP LOCKED`) skips the row and purge waits for it while the
/// restore adds its reference to the key.
pub const LOCK_SOURCE_VERSION_SQL: &str =
    "SELECT object_key, content_blocks, content, content_hash,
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
/// is read through its key instead.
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
            "c.actor = $3",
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
            "c.actor = m.actor",
            "date_trunc('minute', v.updated_at) = date_trunc('minute', now())",
        ] {
            assert!(MERGE_MANY_SQL.contains(condition), "{condition}");
        }
    }
}
