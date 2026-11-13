//! Reading the past (spec 8): what was at a path at a moment. A moment is a change id; a time
//! means the last change made at or before it. The version that answers for a node and a
//! moment N is its newest version started at or before N, and only while its state still
//! held at N (not ended, or ended by a later change). An ended state answers nothing: never
//! an older state shown as current.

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

/// A time names the last change made at or before it.
pub const CHANGE_AT_TIME_SQL: &str = "SELECT id FROM changes
     WHERE tenant_id = $1 AND created_at <= $2 ORDER BY id DESC LIMIT 1";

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
    let was_folder = physical.is_root()
        || sqlx::query_scalar(FOLDER_AT_SQL)
            .bind(tenant)
            .bind(parent_path(physical))
            .bind(physical.as_str())
            .bind(n)
            .fetch_one(&mut *conn)
            .await
            .db("folder_at")?;
    if !was_folder || !readable.allows(resolved.carrier_id) {
        return Err(no_history(shown));
    }
    Ok(PastEntry::folder(shown.clone()))
}

/// One batch of the files directly in folder `$2` at moment `$3`: the next `$5` distinct
/// paths after `$4` that had a version there by then (`versions_parent`), each with its
/// answering version, if any. A live file the caller may not read (`$6`, `NULL` for every
/// carrier) answers nothing here, so the filter is in the query; a deleted file answers with
/// `live` false, for `file_visibility`. One row per scanned path, so the caller knows how far
/// the batch reached.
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

/// The folders directly in folder `$2` at moment `$3` after `$4`, at most `$5`: their
/// `folder_versions` rows by `parent_path` (`folder_versions_parent`) that started by then
/// and had not ended. Each is shown by the current carrier of its path: the node there, else
/// the folder's (`$7`); `$6` is the caller's readable carriers, `NULL` for every carrier.
pub const PAST_FOLDERS_SQL: &str = r#"
SELECT DISTINCT f.path
FROM folder_versions f
LEFT JOIN LATERAL (
    SELECT x.acl_node_id FROM nodes x WHERE x.tenant_id = $1 AND x.path = f.path LIMIT 1
) n ON true
WHERE f.tenant_id = $1 AND f.parent_path = $2 AND f.path > $4 AND f.change_id <= $3
  AND (f.superseded_by IS NULL OR f.superseded_by > $3)
  AND ($6::uuid[] IS NULL OR coalesce(n.acl_node_id, $7) = ANY($6))
ORDER BY f.path
LIMIT $5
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

/// How many pages' worth of paths one `list?at=` request scans at most while hidden deleted
/// files keep its page from filling; past that it answers with what it found and a cursor.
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
/// deeper rows. Pages stay full without collecting every candidate: live files are filtered
/// in the query, deleted ones per batch through `file_visibility`, and batches are scanned
/// until the page fills or `SCAN_CAP_PAGES` pages' worth of paths were read; then the page
/// may be short, with `next_cursor` set.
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
    let folders: Vec<FsPath> = sqlx::query_scalar(PAST_FOLDERS_SQL)
        .bind(tenant)
        .bind(folder.as_str())
        .bind(n)
        .bind(&after)
        .bind(sql_count(wanted))
        .bind(readable.sql_filter())
        .bind(resolved.carrier_id)
        .fetch_all(&mut *conn)
        .await
        .db("past_folders")?;
    let folders_reached = (folders.len() == wanted)
        .then(|| folders.last().cloned())
        .flatten();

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

/// The visible files directly in `folder` at `n` after `after`, scanned in batches until
/// `wanted` are found, the folder ends, or the scan cap is reached. Also returns the last
/// path scanned when the folder did not end: the list is complete only up to it.
async fn past_files(
    conn: &mut PgConnection,
    tenant: TenantId,
    folder: &FsPath,
    n: ChangeId,
    readable: &Readable,
    after: &str,
    wanted: usize,
) -> AppResult<(Vec<VersionRow>, Option<FsPath>)> {
    let cap = SCAN_CAP_PAGES * wanted;
    let mut after = after.to_owned();
    let mut found = Vec::new();
    let mut scanned = 0;
    loop {
        let batch = wanted.min(cap - scanned);
        let rows: Vec<ScannedPath> = sqlx::query_as(PAST_FILES_SQL)
            .bind(tenant)
            .bind(folder.as_str())
            .bind(n)
            .bind(&after)
            .bind(sql_count(batch))
            .bind(readable.sql_filter())
            .fetch_all(&mut *conn)
            .await
            .db("past_files")?;
        let ended = rows.len() < batch;
        scanned += rows.len();
        let last = rows.last().map(|row| row.scanned.clone());
        let answers: Vec<(VersionRow, bool)> =
            rows.into_iter().filter_map(ScannedPath::answer).collect();
        let deleted: Vec<NodeId> = answers
            .iter()
            .filter(|(_, live)| !live)
            .map(|(version, _)| version.node_id)
            .collect();
        let visible = file_visibility(conn, tenant, readable, &deleted).await?;
        found.extend(
            answers
                .into_iter()
                .filter(|(version, live)| *live || visible.allows(version.node_id))
                .map(|(version, _)| version),
        );
        if ended {
            return Ok((found, None));
        }
        let last = last.expect("a full batch has rows");
        if found.len() >= wanted || scanned >= cap {
            return Ok((found, Some(last)));
        }
        after = last.as_str().to_owned();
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
