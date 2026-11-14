//! Reading the past (spec 8): what was at a path at a moment. A moment is a change id; a time
//! means the last change made at or before it. The version that answers for a node and a
//! moment N is its newest version started at or before N, and only while its state still
//! held at N (not ended, or ended by a later change). An ended state answers nothing: never
//! an older state shown as current.

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use mindmount_proto::api::{PastEntry, PastListResponse};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{ChangeOp, NodeKind, VersionKind};
use mindmount_proto::wire::At;
use sqlx::PgConnection;

use super::access::Readable;
use super::history::file_visibility;
use super::history_policy::parent_path;
use super::node::HistoryFlag;
use super::resolver::Resolved;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::{Sha256, TenantId};
use crate::store::sql_count;

/// A time names the last change made at or before it: one probe of `changes_created`, so
/// its cost does not grow with the changes made since.
pub const CHANGE_AT_TIME_SQL: &str = "SELECT id FROM changes
     WHERE tenant_id = $1 AND created_at <= $2 ORDER BY created_at DESC, id DESC LIMIT 1";

/// The time of a moment: that of the tenant's last change at or before it.
pub const MOMENT_TIME_SQL: &str = "SELECT created_at FROM changes
     WHERE tenant_id = $1 AND id <= $2 ORDER BY id DESC LIMIT 1";

/// The change id `at` names. A time before the tenant's first change is the moment before
/// everything (change id 0), where nothing answers.
pub async fn resolve(conn: &mut PgConnection, tenant: TenantId, at: At) -> AppResult<ChangeId> {
    match at {
        At::Change(id) => Ok(id),
        At::Time(time) => {
            let id: Option<ChangeId> = sqlx::query_scalar(CHANGE_AT_TIME_SQL)
                .bind(tenant)
                .bind(time)
                .fetch_optional(&mut *conn)
                .await
                .db("change_at_time")?;
            Ok(id.unwrap_or(ChangeId::new(0)))
        }
    }
}

/// The version that answers for a file at a moment, with its start change's op and actor.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VersionRow {
    pub change_id: ChangeId,
    pub node_id: NodeId,
    pub path: FsPath,
    pub kind: VersionKind,
    /// Its S3 content; `None` when its bytes are inline (`versions::read_inline_content`).
    pub object_key: Option<BlobKey>,
    pub content_sha256: Option<Sha256>,
    pub size_bytes: Option<i64>,
    pub updated_at: DateTime<Utc>,
    pub op: ChangeOp,
    pub actor: String,
}

impl VersionRow {
    pub fn to_entry(&self, shown: FsPath) -> PastEntry {
        PastEntry {
            path: shown,
            kind: NodeKind::File,
            node_id: Some(self.node_id),
            change_id: Some(self.change_id),
            version_kind: Some(self.kind),
            updated_at: Some(self.updated_at),
            actor: Some(self.actor.clone()),
            op: Some(self.op),
            size_bytes: self.size_bytes,
            content_sha256: self.content_sha256.map(|sha| sha.to_hex()),
        }
    }
}

/// The answering version at `$2` for moment `$3`: the nodes with a version at the path that
/// started by then (`versions_path`), each node's newest version by then (`versions_node`),
/// kept when its state still held, it is at the path, and it is not a delete.
pub const FILE_AT_SQL: &str = r#"
SELECT a.change_id, a.node_id, a.path, a.kind, a.object_key, a.content_sha256, a.size_bytes,
       a.updated_at, c.op, c.actor
FROM (
    SELECT answer.*
    FROM (SELECT DISTINCT node_id FROM versions
          WHERE tenant_id = $1 AND path = $2 AND change_id <= $3) candidate
    CROSS JOIN LATERAL (
        SELECT v.change_id, v.node_id, v.path, v.kind, v.object_key, v.content_sha256,
               v.size_bytes, v.updated_at, v.superseded_by
        FROM versions v
        WHERE v.tenant_id = $1 AND v.node_id = candidate.node_id AND v.change_id <= $3
        ORDER BY v.change_id DESC LIMIT 1
    ) answer
    WHERE answer.path = $2 AND answer.kind <> 'delete'
      AND (answer.superseded_by IS NULL OR answer.superseded_by > $3)
    ORDER BY answer.change_id DESC
    LIMIT 1
) a
JOIN changes c ON c.tenant_id = $1 AND c.id = a.change_id
"#;

pub(crate) fn no_history(path: &FsPath) -> AppError {
    AppError::new(
        ErrorCode::NotFound,
        format!("no history for {path} at that moment"),
    )
}

/// The file at the physical `path` at moment `n`, when the caller may see its history
/// (`file_visibility`: the file that answers, by its current access, never the old path).
/// Nothing there and hidden both answer `not_found`, naming `shown`.
pub async fn answering_version(
    conn: &mut PgConnection,
    tenant: TenantId,
    path: &FsPath,
    shown: &FsPath,
    n: ChangeId,
    readable: &Readable,
) -> AppResult<Option<VersionRow>> {
    let Some(version) = sqlx::query_as::<_, VersionRow>(FILE_AT_SQL)
        .bind(tenant)
        .bind(path.as_str())
        .bind(n)
        .fetch_optional(&mut *conn)
        .await
        .db("file_at")?
    else {
        return Ok(None);
    };
    let visible = file_visibility(conn, tenant, readable, &[version.node_id]).await?;
    if !visible.allows(version.node_id) {
        return Err(no_history(shown));
    }
    Ok(Some(version))
}

/// The file at `path` at moment `n`, or `not_found`.
pub async fn file_at(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    n: ChangeId,
    readable: &Readable,
) -> AppResult<VersionRow> {
    let shown = &resolved.requested;
    answering_version(conn, tenant, &resolved.physical, shown, n, readable)
        .await?
        .ok_or_else(|| no_history(shown))
}

/// Whether a folder row of `$3` (in `$2`) was open at moment `$4`.
pub const FOLDER_AT_SQL: &str = "SELECT EXISTS (
     SELECT 1 FROM folder_versions
     WHERE tenant_id = $1 AND parent_path = $2 AND path = $3 AND change_id <= $4
       AND (superseded_by IS NULL OR superseded_by > $4))";

/// `stat` at a moment: the file that answers there, or else the folder that was there (the
/// root always is), shown by the current access of its path.
pub async fn entry_at(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    n: ChangeId,
    readable: &Readable,
) -> AppResult<PastEntry> {
    let shown = &resolved.requested;
    let physical = &resolved.physical;
    if let Some(version) = answering_version(conn, tenant, physical, shown, n, readable).await? {
        return Ok(version.to_entry(shown.clone()));
    }
    if !folder_at(conn, tenant, physical, n).await?
        || !folder_shown(conn, tenant, resolved, readable).await?
    {
        return Err(no_history(shown));
    }
    Ok(PastEntry::folder(shown.clone()))
}

/// Whether the folder `physical` was there at moment `n` by its folder rows (the root always
/// is). A folder whose parent was not versioned has no rows.
pub async fn folder_at(
    conn: &mut PgConnection,
    tenant: TenantId,
    physical: &FsPath,
    n: ChangeId,
) -> AppResult<bool> {
    if physical.is_root() {
        return Ok(true);
    }
    sqlx::query_scalar(FOLDER_AT_SQL)
        .bind(tenant)
        .bind(parent_path(physical))
        .bind(physical.as_str())
        .bind(n)
        .fetch_one(&mut *conn)
        .await
        .db("folder_at")
}

/// A file of a folder's whole point-in-time view (`view_all`): its answering version.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ViewFile {
    pub change_id: ChangeId,
    pub node_id: NodeId,
    pub path: FsPath,
    pub content_sha256: Option<Sha256>,
}

/// Every file under the folder bounds `$2`..`$3` at moment `$4`, at most `$5`: the nodes
/// with a version there that started by then (`versions_path`, a range over the subtree),
/// each node's newest version by then (`versions_node`), kept when its state still held, it
/// is under the folder, and it is not a delete. It reads the subtree's versions up to the
/// moment, so only a restore (bounded by its caps) runs it.
pub const VIEW_ALL_SQL: &str = r#"
SELECT a.change_id, a.node_id, a.path, a.content_sha256
FROM (SELECT DISTINCT node_id FROM versions
      WHERE tenant_id = $1 AND path > $2 AND path < $3 AND change_id <= $4) candidate
CROSS JOIN LATERAL (
    SELECT v.change_id, v.node_id, v.path, v.kind, v.content_sha256, v.superseded_by
    FROM versions v
    WHERE v.tenant_id = $1 AND v.node_id = candidate.node_id AND v.change_id <= $4
    ORDER BY v.change_id DESC LIMIT 1
) a
WHERE a.path > $2 AND a.path < $3 AND a.kind <> 'delete'
  AND (a.superseded_by IS NULL OR a.superseded_by > $4)
ORDER BY a.path
LIMIT $5
"#;

/// The scalar subquery for one folder's own carrier recorded when its newest folder row ended
/// (`folder_versions_parent`), while that carrier's node exists; `NULL` otherwise. `$parent`
/// and `$path` are the SQL expressions of the folder's parent and path; `$1` is the tenant.
/// A macro, not a function, so the statements that use it stay `const` text. Not used by
/// `PAST_FOLDERS_SQL`, which reads it only for a folder not live now, in a lateral join.
macro_rules! ended_carrier_sql {
    ($parent:literal, $path:literal) => {
        concat!(
            "(SELECT newest.ended_carrier
        FROM (SELECT e.ended_carrier FROM folder_versions e
              WHERE e.tenant_id = $1 AND e.parent_path = ",
            $parent,
            " AND e.path = ",
            $path,
            "
              ORDER BY e.change_id DESC LIMIT 1) newest
        WHERE EXISTS (SELECT 1 FROM nodes z
                      WHERE z.tenant_id = $1 AND z.id = newest.ended_carrier))"
        )
    };
}

/// For each folder in `$2` (parents `$3`, descendant bounds `$4`, `$5`): whether it has live
/// entries now, and its own carrier recorded when its newest folder row ended, while that
/// carrier's node exists (as `FOLDER_CARRIERS_SQL`, for many folders).
pub const FOLDERS_CARRIERS_SQL: &str = concat!(
    "
SELECT f.path,
       EXISTS (SELECT 1 FROM (SELECT n.path FROM nodes n
                              WHERE n.tenant_id = $1 AND n.path > f.lo
                              ORDER BY n.path LIMIT 1) first
               WHERE first.path < f.hi) AS live,
       ",
    ended_carrier_sql!("f.parent", "f.path"),
    " AS ended_carrier
FROM unnest($2::text[], $3::text[], $4::text[], $5::text[]) AS f(path, parent, lo, hi)
"
);

/// The point-in-time view of `folder` at moment `n`, its whole subtree (spec 9: a folder
/// restore), with the files the caller sees: each by `file_visibility` (its current access),
/// and none under a folder that is gone now unless the caller reads that folder's own
/// carrier recorded when it ended (fail closed: no row or a gone carrier hides it from all
/// but admins), as a one-level view shows a gone folder. A folder live now hides nothing
/// itself: its files are decided by their own access. More than `max_files` files is
/// `too_large`.
pub async fn view_all(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    n: ChangeId,
    readable: &Readable,
    max_files: usize,
) -> AppResult<Vec<ViewFile>> {
    let folder = &resolved.physical;
    let (lower, upper) = folder.descendant_bounds();
    let files: Vec<ViewFile> = sqlx::query_as(VIEW_ALL_SQL)
        .bind(tenant)
        .bind(&lower)
        .bind(&upper)
        .bind(n)
        .bind(sql_count(max_files.saturating_add(1)))
        .fetch_all(&mut *conn)
        .await
        .db("view_all")?;
    if files.len() > max_files {
        // No count: it would include files the caller may not see.
        return Err(AppError::too_large(format!(
            "{} held too many files then for one restore; restore each subfolder on its own",
            resolved.requested
        )));
    }
    let ids: Vec<NodeId> = files.iter().map(|file| file.node_id).collect();
    let visible = file_visibility(conn, tenant, readable, &ids).await?;
    let files: Vec<ViewFile> = files
        .into_iter()
        .filter(|file| visible.allows(file.node_id))
        .collect();
    if matches!(readable, Readable::All) {
        return Ok(files);
    }
    let hidden = hidden_gone_folders(conn, tenant, folder, &files, readable).await?;
    Ok(files
        .into_iter()
        .filter(|file| {
            !file
                .path
                .ancestors()
                .iter()
                .any(|above| hidden.contains(above))
        })
        .collect())
}

/// The folders strictly between `folder` and `files` that are gone now and that the caller
/// may not see (`folder_shown` for a gone folder).
async fn hidden_gone_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    files: &[ViewFile],
    readable: &Readable,
) -> AppResult<HashSet<FsPath>> {
    let between: BTreeSet<FsPath> = files
        .iter()
        .flat_map(|file| file.path.ancestors())
        .filter(|above| above != folder && above.is_same_or_descendant_of(folder))
        .collect();
    if between.is_empty() {
        return Ok(HashSet::new());
    }
    let paths: Vec<&str> = between.iter().map(FsPath::as_str).collect();
    let parents: Vec<&str> = between.iter().map(parent_path).collect();
    let (lowers, uppers): (Vec<String>, Vec<String>) =
        between.iter().map(FsPath::descendant_bounds).unzip();
    let rows: Vec<(FsPath, bool, Option<CarrierId>)> = sqlx::query_as(FOLDERS_CARRIERS_SQL)
        .bind(tenant)
        .bind(&paths)
        .bind(&parents)
        .bind(&lowers)
        .bind(&uppers)
        .fetch_all(&mut *conn)
        .await
        .db("folders_carriers")?;
    Ok(rows
        .into_iter()
        .filter(|(_, live, carrier)| !live && !carrier.is_some_and(|c| readable.allows(c)))
        .map(|(path, _, _)| path)
        .collect())
}

/// For a folder of `$2` at `$3` (`$4`, `$5`: its descendant bounds): whether it has live
/// entries now, and the folder's own carrier recorded when its newest folder row ended
/// (`ended_carrier`), when that carrier's node still exists.
///
/// "Has live entries" reads the first node path after the lower bound in `nodes_path` order
/// and compares it with the upper bound. A plain range test with `LIMIT 1` let the planner
/// pick a scan of the whole table on some `ANALYZE` samples, betting it would stop early.
/// `FOLDERS_CARRIERS_SQL` and `PAST_FOLDERS_SQL` test descendants the same way.
/// Under row-level security only a leakproof condition may go into an index lookup, and
/// text `||` is not leakproof: a bound must reach the comparison already built (a
/// parameter, or a column of a `MATERIALIZED` CTE, as `scanned` in `PAST_FOLDERS_SQL`),
/// never as `path || '/'` in place: a merged subquery would put the `||` back.
pub const FOLDER_CARRIERS_SQL: &str = concat!(
    "
SELECT EXISTS (SELECT 1 FROM (SELECT n.path FROM nodes n
                              WHERE n.tenant_id = $1 AND n.path > $4
                              ORDER BY n.path LIMIT 1) first
               WHERE first.path < $5) AS live,
       ",
    ended_carrier_sql!("$2", "$3"),
    " AS ended_carrier
"
);

/// Whether the caller sees the folder `resolved` in a point-in-time view (spec 7, team lead,
/// 2026-11-13): while it is live now, by the current carrier of its path; once it is gone,
/// by its own carrier recorded when its newest folder row ended while that carrier's node
/// exists, and by admins only after that. A gone folder is shown by its own past
/// access, never by the folder it was in: a restricted folder deleted with its files stays
/// hidden.
pub async fn folder_shown(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    readable: &Readable,
) -> AppResult<bool> {
    if matches!(readable, Readable::All) {
        return Ok(true);
    }
    let folder = &resolved.physical;
    if folder.is_root() || resolved.node.is_some() {
        return Ok(readable.allows(resolved.carrier_id));
    }
    let (lower, upper) = folder.descendant_bounds();
    let (live, ended_carrier): (bool, Option<CarrierId>) = sqlx::query_as(FOLDER_CARRIERS_SQL)
        .bind(tenant)
        .bind(parent_path(folder))
        .bind(folder.as_str())
        .bind(lower)
        .bind(upper)
        .fetch_one(&mut *conn)
        .await
        .db("folder_carriers")?;
    Ok(if live {
        readable.allows(resolved.carrier_id)
    } else {
        ended_carrier.is_some_and(|carrier| readable.allows(carrier))
    })
}

/// One batch of the files directly in folder `$2` at moment `$3`: the next `$5` distinct
/// paths after `$4` that had a version there by then (`versions_parent`), each with its
/// answering version, if any. A live file the caller may not read (`$6`, `NULL` for every
/// carrier) answers nothing here, so the filter is in the query; a deleted file answers with
/// `live` false, for `file_visibility`. One row per scanned path, so the caller knows how far
/// the batch reached; a hidden live file is a scanned path too, and counts toward the scan
/// cap like a hidden deleted one.
pub const PAST_FILES_SQL: &str = r#"
WITH scanned AS (
    SELECT DISTINCT v.path FROM versions v
    WHERE v.tenant_id = $1 AND v.parent_path = $2 AND v.path > $4 AND v.change_id <= $3
    ORDER BY v.path
    LIMIT $5
)
SELECT s.path AS scanned, a.change_id, a.node_id, a.path, a.kind, a.object_key,
       a.content_sha256, a.size_bytes, a.updated_at, a.op, a.actor, a.live
FROM scanned s
LEFT JOIN LATERAL (
    SELECT answer.change_id, answer.node_id, answer.path, answer.kind, answer.object_key,
           answer.content_sha256, answer.size_bytes, answer.updated_at, c.op, c.actor,
           n.id IS NOT NULL AS live
    FROM (SELECT DISTINCT w.node_id FROM versions w
          WHERE w.tenant_id = $1 AND w.path = s.path AND w.change_id <= $3) candidate
    CROSS JOIN LATERAL (
        SELECT x.change_id, x.node_id, x.path, x.kind, x.object_key, x.content_sha256,
               x.size_bytes, x.updated_at, x.superseded_by
        FROM versions x
        WHERE x.tenant_id = $1 AND x.node_id = candidate.node_id AND x.change_id <= $3
        ORDER BY x.change_id DESC LIMIT 1
    ) answer
    JOIN changes c ON c.tenant_id = $1 AND c.id = answer.change_id
    LEFT JOIN nodes n ON n.tenant_id = $1 AND n.id = answer.node_id
    WHERE answer.path = s.path AND answer.kind <> 'delete'
      AND (answer.superseded_by IS NULL OR answer.superseded_by > $3)
      AND (n.id IS NULL OR $6::uuid[] IS NULL OR n.acl_node_id = ANY($6))
    ORDER BY answer.change_id DESC
    LIMIT 1
) a ON true
ORDER BY s.path
"#;

/// One batch of the folders directly in folder `$2` at moment `$3`: the next `$5` distinct
/// paths after `$4` with a `folder_versions` row (by `parent_path`, `folder_versions_parent`)
/// that started by then and had not ended, each with whether the caller sees it
/// (`folder_shown`, in the query): a folder live now by the current carrier of its path (the
/// node there, else the listed folder's `$7`); a gone one by its own carrier recorded when its
/// newest row ended, while that carrier's node exists. `$6` is the caller's
/// readable carriers, `NULL` for every carrier. One row per scanned path, as for files.
pub const PAST_FOLDERS_SQL: &str = r#"
WITH scanned AS MATERIALIZED (
    SELECT DISTINCT f.path, (f.path || '/') COLLATE "C" AS lo, (f.path || '0') COLLATE "C" AS hi
    FROM folder_versions f
    WHERE f.tenant_id = $1 AND f.parent_path = $2 AND f.path > $4 AND f.change_id <= $3
      AND (f.superseded_by IS NULL OR f.superseded_by > $3)
    ORDER BY f.path
    LIMIT $5
)
SELECT s.path,
       $6::uuid[] IS NULL OR coalesce(coalesce(live.carrier, ended.carrier) = ANY($6), false)
           AS shown
FROM scanned s
CROSS JOIN LATERAL (
    SELECT coalesce(
        (SELECT x.acl_node_id FROM nodes x
         WHERE x.tenant_id = $1 AND x.path = s.path LIMIT 1),
        (SELECT $7::uuid FROM (SELECT y.path FROM nodes y
                               WHERE y.tenant_id = $1 AND y.path > s.lo
                               ORDER BY y.path LIMIT 1) first
         WHERE first.path < s.hi)
    ) AS carrier
) live
LEFT JOIN LATERAL (
    SELECT newest.ended_carrier AS carrier
    FROM (SELECT e.ended_carrier FROM folder_versions e
          WHERE e.tenant_id = $1 AND e.parent_path = $2 AND e.path = s.path
          ORDER BY e.change_id DESC LIMIT 1) newest
    WHERE live.carrier IS NULL
      AND EXISTS (SELECT 1 FROM nodes z WHERE z.tenant_id = $1 AND z.id = newest.ended_carrier)
) ended ON true
ORDER BY s.path
"#;

/// A row of `PAST_FILES_SQL`: a scanned path, and its answering version's columns when one
/// answers there for the caller.
#[derive(sqlx::FromRow)]
struct ScannedPath {
    scanned: FsPath,
    change_id: Option<ChangeId>,
    node_id: Option<NodeId>,
    path: Option<FsPath>,
    kind: Option<VersionKind>,
    object_key: Option<BlobKey>,
    content_sha256: Option<Sha256>,
    size_bytes: Option<i64>,
    updated_at: Option<DateTime<Utc>>,
    op: Option<ChangeOp>,
    actor: Option<String>,
    live: Option<bool>,
}

impl ScannedPath {
    /// The answering version, and whether its file is live.
    fn answer(self) -> Option<(VersionRow, bool)> {
        Some((
            VersionRow {
                change_id: self.change_id?,
                node_id: self.node_id?,
                path: self.path?,
                kind: self.kind?,
                object_key: self.object_key,
                content_sha256: self.content_sha256,
                size_bytes: self.size_bytes,
                updated_at: self.updated_at?,
                op: self.op?,
                actor: self.actor?,
            },
            self.live?,
        ))
    }
}

/// How many pages' worth of paths one `list?at=` request scans at most, for files and for
/// folders each, while hidden entries keep its page from filling; past that it answers with
/// what it found and a cursor.
const SCAN_CAP_PAGES: usize = 10;

/// A page of a point-in-time view: the entries after the name `cursor`, at most `limit`.
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    pub cursor: Option<&'a str>,
    pub limit: usize,
}

/// The point-in-time view of the folder `resolved` at moment `n`, one level (spec 8): the
/// files directly in it through their answering versions (by `parent_path`) and the folders
/// directly in it through their folder rows, never the subtree and no folder derived from
/// deeper rows. Pages stay full without collecting every candidate: live files and folders
/// are filtered in the query, deleted files per batch through `file_visibility`, and batches
/// are scanned until the page fills or `SCAN_CAP_PAGES` pages' worth of paths were read; then
/// the page may be short, with `next_cursor` set.
pub async fn view(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    n: ChangeId,
    readable: &Readable,
    page: Page<'_>,
) -> AppResult<PastListResponse> {
    let folder = &resolved.physical;
    let prefix = folder.child_prefix();
    let after = match page.cursor {
        Some(cursor) => format!("{prefix}{cursor}"),
        None => prefix.clone(),
    };
    let wanted = page.limit + 1;
    let (files, files_reached) =
        past_files(conn, tenant, folder, n, readable, &after, wanted).await?;
    let (folders, folders_reached) =
        past_folders(conn, tenant, resolved, n, readable, &after, wanted).await?;

    // Each list is complete only up to where it stopped; past the nearer of the two stops,
    // an entry of the other list may still be missing.
    let reached = match (files_reached, folders_reached) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let mut entries: Vec<(FsPath, Option<VersionRow>)> = files
        .into_iter()
        .map(|version| (version.path.clone(), Some(version)))
        .chain(folders.into_iter().map(|path| (path, None)))
        .filter(|(path, _)| reached.as_ref().is_none_or(|stop| path <= stop))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let next_cursor_path = if entries.len() > page.limit {
        entries.truncate(page.limit);
        entries.last().map(|(path, _)| path.clone())
    } else {
        reached
    };
    let shown = &resolved.requested;
    let past = entries
        .into_iter()
        .filter_map(|(path, version)| {
            let child = shown.join(path.name()).ok()?;
            Some(match version {
                Some(version) => version.to_entry(child),
                None => PastEntry::folder(child),
            })
        })
        .collect();
    Ok(PastListResponse {
        entries: past,
        next_cursor: next_cursor_path.map(|path| path.name().to_owned()),
    })
}

/// One scanned batch: how many paths it read, the last one, and the entries the caller sees.
struct Batch<T> {
    scanned: usize,
    last: Option<FsPath>,
    found: Vec<T>,
}

/// Scans batches of at most `wanted` paths until `wanted` entries are found, the folder
/// ends, or `SCAN_CAP_PAGES` × `wanted` paths were read.
struct Scan<T> {
    wanted: usize,
    cap: usize,
    scanned: usize,
    after: String,
    found: Vec<T>,
}

impl<T> Scan<T> {
    fn new(after: &str, wanted: usize) -> Self {
        Self {
            wanted,
            cap: SCAN_CAP_PAGES * wanted,
            scanned: 0,
            after: after.to_owned(),
            found: Vec::new(),
        }
    }

    /// The size of the next batch.
    fn size(&self) -> usize {
        self.wanted.min(self.cap - self.scanned)
    }

    /// Takes a batch of `size` paths; once the scan stops, returns what it found and the last
    /// path scanned when the folder did not end: the entries are complete only up to it.
    fn take(&mut self, size: usize, batch: Batch<T>) -> Option<(Vec<T>, Option<FsPath>)> {
        self.scanned += batch.scanned;
        self.found.extend(batch.found);
        let Some(last) = batch.last.filter(|_| batch.scanned == size) else {
            return Some((std::mem::take(&mut self.found), None));
        };
        if self.found.len() >= self.wanted || self.scanned >= self.cap {
            return Some((std::mem::take(&mut self.found), Some(last)));
        }
        self.after = last.as_str().to_owned();
        None
    }
}

/// The visible files directly in `folder` at `n` after `after`, scanned in batches (`Scan`).
async fn past_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    n: ChangeId,
    readable: &Readable,
    after: &str,
    wanted: usize,
) -> AppResult<(Vec<VersionRow>, Option<FsPath>)> {
    let mut scan = Scan::new(after, wanted);
    loop {
        let size = scan.size();
        let rows: Vec<ScannedPath> = sqlx::query_as(PAST_FILES_SQL)
            .bind(tenant)
            .bind(folder.as_str())
            .bind(n)
            .bind(&scan.after)
            .bind(sql_count(size))
            .bind(readable.sql_filter())
            .fetch_all(&mut *conn)
            .await
            .db("past_files")?;
        let scanned = rows.len();
        let last = rows.last().map(|row| row.scanned.clone());
        let answers: Vec<(VersionRow, bool)> =
            rows.into_iter().filter_map(ScannedPath::answer).collect();
        let deleted: Vec<NodeId> = answers
            .iter()
            .filter(|(_, live)| !live)
            .map(|(version, _)| version.node_id)
            .collect();
        let visible = file_visibility(conn, tenant, readable, &deleted).await?;
        let found = answers
            .into_iter()
            .filter(|(version, live)| *live || visible.allows(version.node_id))
            .map(|(version, _)| version)
            .collect();
        let batch = Batch {
            scanned,
            last,
            found,
        };
        if let Some(done) = scan.take(size, batch) {
            return Ok(done);
        }
    }
}

/// The folders directly in `resolved` at `n` after `after` that the caller sees, scanned in
/// batches (`Scan`).
async fn past_folders(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    n: ChangeId,
    readable: &Readable,
    after: &str,
    wanted: usize,
) -> AppResult<(Vec<FsPath>, Option<FsPath>)> {
    let mut scan = Scan::new(after, wanted);
    loop {
        let size = scan.size();
        let rows: Vec<(FsPath, bool)> = sqlx::query_as(PAST_FOLDERS_SQL)
            .bind(tenant)
            .bind(resolved.physical.as_str())
            .bind(n)
            .bind(&scan.after)
            .bind(sql_count(size))
            .bind(readable.sql_filter())
            .bind(resolved.carrier_id)
            .fetch_all(&mut *conn)
            .await
            .db("past_folders")?;
        let batch = Batch {
            scanned: rows.len(),
            last: rows.last().map(|(path, _)| path.clone()),
            found: rows
                .into_iter()
                .filter(|(_, shown)| *shown)
                .map(|(path, _)| path)
                .collect(),
        };
        if let Some(done) = scan.take(size, batch) {
            return Ok(done);
        }
    }
}

/// The anchors on a chain, with their policy and history stamps.
pub const CHAIN_ANCHORS_SQL: &str = "SELECT id, path, acl_node_id, history,
            history_window_days, history_since, history_until
     FROM nodes WHERE tenant_id = $1 AND path = ANY($2) AND kind = 'dir'";

/// An anchor below `$2`..`$3` whose history is on now and started after the moment `$4`
/// (`NULL`: before everything), through `nodes_history_on`.
pub const LATER_START_BELOW_SQL: &str = "SELECT path, acl_node_id, history_since
     FROM nodes
     WHERE tenant_id = $1 AND path > $2 AND path < $3 AND history IS TRUE
       AND ($4::timestamptz IS NULL OR history_since > $4)
     ORDER BY path LIMIT 1";

#[derive(sqlx::FromRow)]
struct ChainAnchor {
    id: NodeId,
    path: FsPath,
    acl_node_id: CarrierId,
    #[sqlx(flatten)]
    flag: HistoryFlag,
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn starts_later(since: DateTime<Utc>, folder: &str) -> AppError {
    AppError::invalid_request(format!("history starts at {} under {folder}", stamp(since)))
}

fn off_from(until: DateTime<Utc>, folder: &str) -> AppError {
    AppError::invalid_request(format!(
        "history was off from {} under {folder}",
        stamp(until)
    ))
}

/// Refuses a point-in-time view of `resolved` at `n` that history did not cover (spec 8), so
/// a view is never partial: before the history start of the anchor that governs the folder
/// now, of an anchor between it and the folder, or of any anchor below the folder whose
/// history is on now; inside an off period an anchor between them kept; after the history
/// end of the governing anchor when history is off there now; or at all when the governing
/// anchor is not on now and has no history end (history was never on). Run after the access
/// check. A
/// folder is named only when the caller can read its anchor; otherwise the message names the
/// requested folder.
pub async fn check_view_period(
    conn: &mut PgConnection,
    tenant: TenantId,
    resolved: &Resolved,
    n: ChangeId,
    readable: &Readable,
) -> AppResult<()> {
    let moment: Option<DateTime<Utc>> = sqlx::query_scalar(MOMENT_TIME_SQL)
        .bind(tenant)
        .bind(n)
        .fetch_optional(&mut *conn)
        .await
        .db("moment_time")?;
    let before = |since: DateTime<Utc>| moment.is_none_or(|moment| moment < since);
    let requested = resolved.requested.as_str();
    let named = |anchor: &ChainAnchor| {
        if readable.allows(anchor.acl_node_id) {
            anchor.path.as_str().to_owned()
        } else {
            requested.to_owned()
        }
    };
    let chain: Vec<String> = resolved
        .physical
        .ancestors_and_self()
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect();
    let mut anchors: Vec<ChainAnchor> = sqlx::query_as(CHAIN_ANCHORS_SQL)
        .bind(tenant)
        .bind(&chain)
        .fetch_all(&mut *conn)
        .await
        .db("chain_anchors")?;
    anchors.sort_by(|a, b| b.path.cmp(&a.path));

    let Some(policy) = resolved.history else {
        let governing = anchors.iter().find(|anchor| match anchor.flag {
            HistoryFlag::On { .. } | HistoryFlag::Off { .. } => true,
            HistoryFlag::Inherit { until, .. } => until.is_some(),
        });
        let stamps = governing.and_then(|anchor| match anchor.flag {
            HistoryFlag::Off { since, until } | HistoryFlag::Inherit { since, until } => {
                until.map(|until| (anchor, since, until))
            }
            HistoryFlag::On { .. } => None,
        });
        let Some((anchor, since, until)) = stamps else {
            return Err(AppError::invalid_request(format!(
                "no history is kept for {requested}"
            )));
        };
        if moment.is_some_and(|moment| moment > until) {
            return Err(off_from(until, &named(anchor)));
        }
        if let Some(since) = since.filter(|since| before(*since)) {
            return Err(starts_later(since, &named(anchor)));
        }
        return Ok(());
    };

    let governing = anchors
        .iter()
        .position(|anchor| anchor.id == policy.anchor_id);
    if before(policy.since) {
        let folder = governing.map_or_else(|| requested.to_owned(), |at| named(&anchors[at]));
        return Err(starts_later(policy.since, &folder));
    }
    // The anchors between the governing one and the folder inherit its policy now, but each
    // keeps the stamps of its own past: a start after the moment, or an end before it that no
    // start on the way down (by the moment) followed, means history did not cover the folder
    // then.
    let chain = governing.map_or(&anchors[..0], |at| &anchors[..=at]);
    for (index, anchor) in chain.iter().enumerate().take(chain.len().saturating_sub(1)) {
        let (since, until) = anchor.flag.stamps();
        if let Some(since) = since.filter(|since| before(*since)) {
            return Err(starts_later(since, &named(anchor)));
        }
        let Some(until) = until.filter(|until| moment.is_some_and(|moment| moment > *until)) else {
            continue;
        };
        let restarted = chain[index..]
            .iter()
            .filter_map(|above| above.flag.stamps().0)
            .any(|since| since > until && !before(since));
        if !restarted {
            return Err(off_from(until, &named(anchor)));
        }
    }
    let (lower, upper) = resolved.physical.descendant_bounds();
    let later: Option<(FsPath, CarrierId, DateTime<Utc>)> = sqlx::query_as(LATER_START_BELOW_SQL)
        .bind(tenant)
        .bind(lower)
        .bind(upper)
        .bind(moment)
        .fetch_optional(&mut *conn)
        .await
        .db("later_start_below")?;
    if let Some((path, carrier, since)) = later {
        let folder = if readable.allows(carrier) {
            path.as_str().to_owned()
        } else {
            format!("a folder inside {requested}")
        };
        return Err(starts_later(since, &folder));
    }
    Ok(())
}
