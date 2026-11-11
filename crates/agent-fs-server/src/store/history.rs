use std::time::Duration;

use agent_fs_proto::api::{
    ChangeEntry, ChangesResponse, RestoreRequest, VersionEntry, VersionsResponse,
};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::ids::{CarrierId, ChangeId, NodeId, OperationId, Version};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;

use super::access::{Access, Need, Readable, check_requested_path, paths_allow};
use super::audit::{AuditContext, ChangeOp};
use super::budget::{BudgetOutcome, limit_statement_time, search_deadline, within_budget};
use super::links::LinkAuditFields;
use super::media::guess_media_type;
use super::preconditions::Precondition;
use super::resolver::{FollowFinal, resolve};
use super::write::{WriteKind, WriteRequest, commit_write};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::{BlobKey, COPY_OBJECT_MAX_BYTES};
use crate::config::UPLOAD_HEARTBEAT;
use crate::error::{AppError, AppResult, DbContext};
use crate::ingest::{Ingested, Stored};
use crate::store::ids::{Sha256, TenantId};
use crate::store::objects::{abandon_upload, register_upload, with_heartbeat};
use crate::store::operation::Operation;

/// `$11` is the caller's readable carriers (`NULL` = admin). The new side of a row is
/// visible when its recorded carrier is readable AND the node's current carrier is readable
/// when the node still exists. The old side of a move is visible when its recorded carrier
/// is readable. A row is returned when either side is visible; Rust redacts the other side
/// and applies the token's `paths`. `acl` and `policy` rows are for admins only.
pub const CHANGES_SQL: &str = r#"
SELECT c.id, c.operation_id, c.node_id, c.op, c.path, c.old_path, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id AS current_acl,
       c.content_sha256, c.size_bytes, c.actor, c.context, c.created_at,
       EXISTS (SELECT 1 FROM versions v WHERE v.tenant_id = $1 AND v.change_id = c.id) AS has_snapshot
FROM changes c
LEFT JOIN nodes n ON n.tenant_id = c.tenant_id AND n.id = c.node_id
WHERE c.tenant_id = $1
  AND (c.path = $2 OR ($3 AND c.path > $4 AND c.path < $5)
       OR c.old_path = $2 OR ($3 AND c.old_path > $4 AND c.old_path < $5))
  AND ($6::timestamptz IS NULL OR c.created_at >= $6)
  AND ($7::timestamptz IS NULL OR c.created_at < $7)
  AND ($8::text IS NULL OR c.actor = $8)
  AND ($9::text IS NULL OR c.op = $9)
  AND ($10::bigint IS NULL OR c.id < $10)
  AND ($11::uuid[] IS NULL OR (
        c.op NOT IN ('acl', 'policy')
        AND ((c.acl_node_id = ANY($11) AND (n.id IS NULL OR n.acl_node_id = ANY($11)))
             OR (c.op = 'move' AND c.old_acl_node_id = ANY($11)))))
ORDER BY c.id DESC
LIMIT $12
"#;

pub struct ChangesFilter {
    pub path: FsPath,
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub op: Option<ChangeOp>,
    pub cursor: Option<ChangeId>,
    pub limit: usize,
}

#[derive(sqlx::FromRow)]
struct ChangeRow {
    id: ChangeId,
    operation_id: OperationId,
    node_id: NodeId,
    op: ChangeOp,
    path: FsPath,
    old_path: Option<FsPath>,
    #[sqlx(rename = "acl_node_id")]
    carrier_id: CarrierId,
    #[sqlx(rename = "old_acl_node_id")]
    old_carrier_id: Option<CarrierId>,
    current_acl: Option<CarrierId>,
    content_sha256: Option<Sha256>,
    size_bytes: Option<i64>,
    actor: String,
    context: Option<Value>,
    created_at: DateTime<Utc>,
    has_snapshot: bool,
}

/// The audit rows at `filter.path` (and below it when `recursive`), newest first. History
/// is stored at physical paths, so a path through a link answers with its target's rows.
/// The route is checked like any read, but the node need not exist: the history of deleted
/// paths stays queryable.
pub async fn list_changes(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    filter: &ChangesFilter,
) -> AppResult<ChangesResponse> {
    check_requested_path(caller, &filter.path)?;
    let limits = &state.config.limits;
    let deadline = search_deadline(&limits.search);
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        &filter.path,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant, caller);
    access.check_route(&mut tx, &resolved).await?;
    let readable = access.readable(&mut tx).await?;
    let (lower, upper) = resolved.physical.descendant_bounds();
    if limit_statement_time(&mut tx, deadline).await? == BudgetOutcome::Exceeded {
        tx.rollback().await?;
        return Err(change_log_out_of_time());
    }
    let rows: Result<Vec<ChangeRow>, sqlx::Error> = sqlx::query_as(CHANGES_SQL)
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(filter.recursive)
        .bind(lower)
        .bind(upper)
        .bind(filter.since)
        .bind(filter.until)
        .bind(&filter.actor)
        .bind(filter.op)
        .bind(filter.cursor)
        .bind(readable.sql_filter())
        .bind(
            i64::try_from(filter.limit)
                .unwrap_or(i64::MAX)
                .saturating_add(1),
        )
        .fetch_all(&mut *tx)
        .await;
    // Rollback also clears a transaction aborted by the statement timeout.
    tx.rollback().await?;
    let mut rows = within_budget(rows)?.ok_or_else(change_log_out_of_time)?;

    // The cursor follows the rows scanned, not the rows shown, so that a page whose rows
    // are all hidden below does not end the listing early.
    let has_more = rows.len() > filter.limit;
    rows.truncate(filter.limit);
    let next_cursor = rows.last().filter(|_| has_more).map(|row| row.id);

    let mut changes = Vec::with_capacity(rows.len());
    let scope = ChangeScope {
        path: &resolved.physical,
        recursive: filter.recursive,
    };
    for row in rows {
        if let Some(entry) = visible_entry(caller, &readable, &scope, row)? {
            changes.push(entry);
        }
    }
    Ok(ChangesResponse {
        changes,
        next_cursor,
    })
}

/// A recursive query over a huge tree can scan more of the log than the search time budget
/// allows. Unlike search, a page of the log cannot be partial, so the caller retries with a
/// narrower query (a time window, an actor, an op, or a smaller subtree).
fn change_log_out_of_time() -> AppError {
    AppError::unavailable(
        "the change log query ran out of its time budget; narrow it (since, until, actor, op or path) and retry",
    )
}

/// The queried physical path, and whether its descendants count too.
struct ChangeScope<'a> {
    path: &'a FsPath,
    recursive: bool,
}

impl ChangeScope<'_> {
    fn contains(&self, path: &FsPath) -> bool {
        path == self.path || (self.recursive && path.is_same_or_descendant_of(self.path))
    }
}

/// The row as the caller may see it, or `None` when no shown side lies in `scope`. A row
/// matched only by a hidden side would confirm what lies behind that side, so it is not
/// returned. A hidden side is redacted, along with the row's context (a writer's context
/// may name it), and a `link` row's target unless the caller may see it.
fn visible_entry(
    caller: &Caller,
    readable: &Readable,
    scope: &ChangeScope<'_>,
    row: ChangeRow,
) -> AppResult<Option<ChangeEntry>> {
    let can_read = |carrier_id: CarrierId| readable.allows(carrier_id);
    let path = row.path;
    let old_path = row.old_path;

    let show_path = can_read(row.carrier_id)
        && row.current_acl.is_none_or(can_read)
        && paths_allow(caller, &[&path]);
    let show_old_path = row.op == ChangeOp::Move
        && row.old_carrier_id.is_some_and(can_read)
        && old_path
            .as_ref()
            .is_some_and(|old| paths_allow(caller, &[old]));
    let shown_in_scope = (show_path && scope.contains(&path))
        || (show_old_path && old_path.as_ref().is_some_and(|old| scope.contains(old)));
    if !shown_in_scope {
        return Ok(None);
    }

    let redacted = !show_path || (old_path.is_some() && !show_old_path);
    let mut context = if redacted { None } else { row.context };
    if row.op == ChangeOp::Link {
        conceal_link_target(caller, &mut context)?;
    }
    Ok(Some(ChangeEntry {
        id: row.id,
        operation_id: row.operation_id,
        node_id: row.node_id,
        redacted,
        path: show_path.then_some(path),
        old_path: old_path.filter(|_| show_old_path),
        op: row.op,
        content_sha256: row.content_sha256.map(|sha| sha.to_hex()),
        size_bytes: row.size_bytes,
        actor: row.actor,
        context,
        created_at: row.created_at,
        has_snapshot: row.has_snapshot,
    }))
}

/// A `link` row records its target's physical path, which `stat`, `list` and `tree` hide
/// unless the target is visible. Without the target's current state at hand, it is kept
/// only for callers who bypass the ACL, and only inside the token's `paths`.
fn conceal_link_target(caller: &Caller, context: &mut Option<Value>) -> AppResult<()> {
    let Some(stored) = context.take() else {
        return Ok(());
    };
    let mut read: AuditContext<LinkAuditFields> = serde_json::from_value(stored)
        .map_err(|error| AppError::internal_from("reading a link row's context", error))?;
    let shown = caller.bypasses_acl()
        && read
            .fields
            .target
            .as_ref()
            .is_some_and(|target| paths_allow(caller, &[target]));
    if !shown {
        read.fields.target = None;
    }
    *context = Some(
        serde_json::to_value(read)
            .map_err(|error| AppError::internal_from("writing a link row's context", error))?,
    );
    Ok(())
}

/// A file version, current or kept: the content one change wrote, with where and under which
/// carrier it was written.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct KeptVersion {
    pub change_id: ChangeId,
    pub node_id: NodeId,
    /// The node's carrier when the version was written.
    #[sqlx(rename = "acl_node_id")]
    pub carrier_id: CarrierId,
    pub recorded_path: FsPath,
    /// The inline text: a kept version's own, or the node's for the current version.
    pub content: Option<String>,
    /// The object, for blob content.
    pub object_key: Option<BlobKey>,
    pub content_sha256: Sha256,
    pub size_bytes: i64,
    /// The node's carrier now; `None` once the node is deleted.
    pub current_acl: Option<CarrierId>,
}

impl KeptVersion {
    /// The size the version recorded; never negative (see `NodeRow::size`).
    pub fn size(&self) -> u64 {
        u64::try_from(self.size_bytes).unwrap_or(0)
    }
}

/// The version change `$2` wrote. The current version's inline text lives on its node, so it
/// is read from there.
pub const VERSION_SQL: &str = "
SELECT v.change_id, v.node_id, v.acl_node_id, c.path AS recorded_path,
       coalesce(v.content, CASE WHEN n.current_version_id = v.id THEN n.content END) AS content,
       v.object_key, v.content_sha256, v.size_bytes, n.acl_node_id AS current_acl
FROM versions v
JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
LEFT JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id
WHERE v.tenant_id = $1 AND v.change_id = $2";

/// `$3` is the caller's readable carriers (`NULL` = admin). Visibility follows the history
/// rule of `CHANGES_SQL`: the recorded carrier, and the current one while the node exists.
/// `$4` is the cursor (versions older than that change) and `$5` the page size.
pub const VERSIONS_SQL: &str = "
SELECT v.change_id, c.op, c.path AS recorded_path, v.created_at, c.actor, v.size_bytes,
       v.content_sha256
FROM versions v
JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
LEFT JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id
WHERE v.tenant_id = $1 AND v.node_id = $2
  AND ($3::uuid[] IS NULL OR (v.acl_node_id = ANY($3) AND (n.id IS NULL OR n.acl_node_id = ANY($3))))
  AND ($4::bigint IS NULL OR v.change_id < $4)
ORDER BY v.change_id DESC
LIMIT $5";

const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

/// Names no path: a change id says nothing about where the caller looked.
fn change_not_found() -> AppError {
    AppError::new(ErrorCode::NotFound, "change not found")
}

/// Whether the token's `paths` cover where the version was written. Applies to `fs:admin`
/// too: admin bypasses the ACL, never `paths`.
fn recorded_path_allowed(caller: &Caller, recorded_path: &FsPath) -> bool {
    paths_allow(caller, &[recorded_path])
}

/// The version change `change_id` wrote, or `None` when it does not exist or the caller may
/// not see it: its recorded path lies outside the token's `paths`, or its recorded carrier,
/// or the node's current carrier, is unreadable. A recorded carrier that no longer exists is
/// readable to `fs:admin` only.
pub(crate) async fn visible_version(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    change_id: ChangeId,
) -> AppResult<Option<KeptVersion>> {
    let version: Option<KeptVersion> = sqlx::query_as(VERSION_SQL)
        .bind(access.tenant)
        .bind(change_id)
        .fetch_optional(&mut *conn)
        .await
        .db("visible_version")?;
    let Some(version) = version else {
        return Ok(None);
    };
    if !recorded_path_allowed(access.caller, &version.recorded_path) {
        return Ok(None);
    }
    if !access.can_read(conn, version.carrier_id).await? {
        return Ok(None);
    }
    if let Some(current) = version.current_acl
        && !access.can_read(conn, current).await?
    {
        return Ok(None);
    }
    Ok(Some(version))
}

/// `visible_version`, answering `not_found` when there is none to show.
async fn load_version(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    change_id: ChangeId,
) -> AppResult<KeptVersion> {
    visible_version(conn, access, change_id)
        .await?
        .ok_or_else(change_not_found)
}

#[derive(sqlx::FromRow)]
struct VersionRow {
    change_id: ChangeId,
    op: ChangeOp,
    recorded_path: FsPath,
    created_at: DateTime<Utc>,
    actor: String,
    size_bytes: i64,
    content_sha256: Sha256,
}

/// One page of `GET /v1/versions`: versions older than `cursor`, at most `limit` of them.
pub struct VersionsPage {
    pub cursor: Option<ChangeId>,
    pub limit: usize,
}

/// The versions of the file at `path`, or of the node `node_id`, newest first, one `page` at
/// a time: the current version and the kept ones. A deleted file's versions went with it.
/// Versions the caller may not see are left out.
pub async fn list_versions(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: Option<&FsPath>,
    node_id: Option<NodeId>,
    page: &VersionsPage,
) -> AppResult<VersionsResponse> {
    if let Some(path) = path {
        check_requested_path(caller, path)?;
    }
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut access = Access::new(tenant, caller);
    let node_id = match (path, node_id) {
        (Some(path), None) => {
            let resolved = resolve(
                &mut tx,
                tenant,
                path,
                FollowFinal::Yes,
                state.config.limits.links.max_link_hops,
            )
            .await?;
            let (file, _) = access
                .check_existing_file(&mut tx, &resolved, Need::Read)
                .await?;
            file.id
        }
        (None, Some(id)) => id,
        _ => {
            return Err(AppError::invalid_request(
                "set exactly one of path or node_id",
            ));
        }
    };
    let readable = access.readable(&mut tx).await?;
    // By node id, a node whose versions are all hidden must answer like an unknown one. So
    // every page looks past versions hidden by the token's `paths` until one is visible: an
    // empty page, or a cursor over hidden rows, would confirm that the node exists. When none
    // is visible, an unknown node answers 404 without a cursor and an empty last page with
    // one, and so does this node.
    let conceal_node = path.is_none();
    let mut cursor = page.cursor;
    let response = loop {
        let mut rows: Vec<VersionRow> = sqlx::query_as(VERSIONS_SQL)
            .bind(tenant)
            .bind(node_id)
            .bind(readable.sql_filter())
            .bind(cursor)
            .bind(
                i64::try_from(page.limit)
                    .unwrap_or(i64::MAX)
                    .saturating_add(1),
            )
            .fetch_all(&mut *tx)
            .await
            .db("list_versions")?;

        // The cursor follows the rows scanned, not the rows shown, as in `list_changes`.
        let has_more = rows.len() > page.limit;
        rows.truncate(page.limit);
        let next_cursor = rows.last().filter(|_| has_more).map(|row| row.change_id);
        let versions: Vec<VersionEntry> = rows
            .into_iter()
            .filter(|row| recorded_path_allowed(caller, &row.recorded_path))
            .map(VersionEntry::from)
            .collect();
        if versions.is_empty() && conceal_node {
            match next_cursor {
                Some(next) => {
                    cursor = Some(next);
                    continue;
                }
                None if page.cursor.is_none() => {
                    break Err(AppError::new(ErrorCode::NotFound, "file not found"));
                }
                None => {}
            }
        }
        break Ok(VersionsResponse {
            node_id,
            versions,
            next_cursor,
        });
    };
    tx.rollback().await?;
    response
}

impl From<VersionRow> for VersionEntry {
    fn from(row: VersionRow) -> Self {
        VersionEntry {
            change_id: row.change_id,
            op: row.op,
            created_at: row.created_at,
            actor: row.actor,
            size_bytes: row.size_bytes,
            content_sha256: row.content_sha256.to_hex(),
        }
    }
}

/// Writes version `body.change_id` to `body.path`, or over the file's current path, through
/// the locked write path (`commit_write`), which checks write access at the destination. A
/// blob version is copied into a new object first: the restored version owns its own, and
/// the kept version keeps its.
pub async fn restore(
    state: &AppState,
    op: &Operation,
    body: &RestoreRequest,
) -> AppResult<EntryMeta> {
    if let Some(path) = &body.path {
        check_requested_path(&op.caller, path)?;
    }
    let mut tx = state.db.tenant_read_tx(op.tenant).await?;
    let version = load_version(&mut tx, &mut op.access(), body.change_id).await?;
    // In place, the write is bound to the node read here: a file that takes the path before
    // the write commits is never overwritten (version conflict instead).
    let (destination, precondition) = match &body.path {
        Some(path) => (path.clone(), Precondition::if_version(body.if_version)),
        None => {
            let (path, version_now) =
                current_location(&mut tx, op.tenant, &op.caller, version.node_id).await?;
            let precondition = Precondition::IfMatch {
                node_id: version.node_id,
                version: body.if_version.unwrap_or(version_now),
            };
            (path, precondition)
        }
    };
    tx.rollback().await?;

    let grace = state.config.jobs.object_delete_grace;
    let stored = match (&version.content, &version.object_key) {
        (Some(text), _) => Stored::Inline(text.clone()),
        (None, Some(kept)) => {
            Stored::Blob(copy_version_object(state, op.tenant, &version, kept, grace).await?)
        }
        (None, None) => return Err(AppError::internal("version has no content")),
    };
    let size = u64::try_from(version.size_bytes)
        .map_err(|error| AppError::internal_from("reading a version size", error))?;
    let content = Ingested {
        stored,
        sha256: version.content_sha256,
        size,
    };
    let write = WriteRequest {
        path: &destination,
        content: &content,
        // Versions keep no media type: an explicit destination gets the one its name
        // suggests, and a restore in place keeps the file's own.
        media_type: body.path.as_ref().and_then(guess_media_type),
        metadata: None,
        external_key: None,
        precondition,
        kind: WriteKind::Restore,
    };
    let outcome = match commit_write(state, op, &write).await {
        Ok(outcome) => outcome,
        Err(error) => {
            // As for an upload: a refusal rolled back, so the copy is still pending; after a
            // 5xx the commit may have happened.
            if !error.is_system_failure()
                && let Stored::Blob(copy) = &content.stored
            {
                abandon_upload(&state.db, op.tenant, copy, grace).await;
            }
            return Err(error);
        }
    };
    Ok(outcome.node.to_entry_after_change(&destination))
}

/// Copies a kept version's object into a new one, server-side. Restore never shares an
/// object: each version owns its own, so deleting one never takes another's content. A
/// missing source is an internal error, not `not_found`: a version released after it was
/// read keeps its object for the delete grace, so a missing object breaks that rule. The
/// copy is a pending upload until the write claims it; a failed copy queues its key at once,
/// and a copy whose pending row expired is abandoned (see `with_heartbeat`).
async fn copy_version_object(
    state: &AppState,
    tenant: TenantId,
    version: &KeptVersion,
    kept: &BlobKey,
    grace: Duration,
) -> AppResult<BlobKey> {
    if version.size() > COPY_OBJECT_MAX_BYTES {
        return Err(AppError::too_large(format!(
            "restoring a version above {} GiB needs multipart copy, not available yet",
            COPY_OBJECT_MAX_BYTES / BYTES_PER_GIB
        )));
    }
    let copy = BlobKey::for_new_blob(&state.config.blobs.prefix, tenant);
    register_upload(&state.db, tenant, &copy).await?;
    let copied = with_heartbeat(&state.db, tenant, &copy, UPLOAD_HEARTBEAT, async {
        state.blobs.copy(kept, &copy).await.map_err(AppError::from)
    })
    .await;
    if let Err(error) = copied {
        abandon_upload(&state.db, tenant, &copy, grace).await;
        return Err(error);
    }
    Ok(copy)
}

/// A node's current path and version.
#[derive(sqlx::FromRow)]
struct CurrentLocation {
    path: FsPath,
    version: Version,
}

/// The default restore destination: where the version's node lives now, at the version read
/// here. A file moved outside the token's `paths` needs an explicit destination: the version
/// itself is visible to the caller either way.
async fn current_location(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    node_id: NodeId,
) -> AppResult<(FsPath, Version)> {
    let current: Option<CurrentLocation> =
        sqlx::query_as("SELECT path, version FROM nodes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(node_id)
            .fetch_optional(&mut *conn)
            .await
            .db("current_location")?;
    let no_current_path = || AppError::invalid_request("the file has no current path; set path");
    let CurrentLocation { path, version } = current.ok_or_else(no_current_path)?;
    if !paths_allow(caller, &[&path]) {
        return Err(no_current_path());
    }
    Ok((path, version))
}

#[cfg(test)]
mod tests {
    use crate::store::access::CarrierIds;

    use serde_json::json;

    use uuid::Uuid;

    use super::*;
    use crate::auth::Scopes;

    fn alice() -> Caller {
        Caller {
            principal: "alice".into(),
            groups: Vec::new(),
            scopes: Scopes::parse("fs:read"),
            paths: None,
        }
    }

    /// A move from `/team/x.md` (carrier `team`) to `/pub/x.md` (carrier `public`).
    fn move_row(public: CarrierId, team: CarrierId) -> ChangeRow {
        ChangeRow {
            id: ChangeId::new(1),
            operation_id: OperationId::new(Uuid::nil()),
            node_id: NodeId::new(Uuid::nil()),
            op: ChangeOp::Move,
            path: FsPath::parse("/pub/x.md").unwrap(),
            old_path: Some(FsPath::parse("/team/x.md").unwrap()),
            carrier_id: public,
            old_carrier_id: Some(team),
            current_acl: None,
            content_sha256: None,
            size_bytes: None,
            actor: "w".into(),
            context: Some(json!({"note": "from /team"})),
            created_at: Utc::now(),
            has_snapshot: false,
        }
    }

    #[test]
    fn a_link_rows_context_round_trips_through_its_type() {
        let written = AuditContext {
            fields: LinkAuditFields {
                target: Some(FsPath::parse("/t").unwrap()),
                traverse: true,
            },
            caller_context: Some(json!({ "note": "n" })),
        };
        let stored = serde_json::to_value(&written).unwrap();
        assert_eq!(
            stored,
            json!({ "target": "/t", "traverse": true, "caller_context": { "note": "n" } })
        );
        let read: AuditContext<LinkAuditFields> = serde_json::from_value(stored).unwrap();
        assert_eq!(read.fields.target, Some(FsPath::parse("/t").unwrap()));
    }

    #[test]
    fn a_hidden_side_is_redacted_with_the_context() {
        let (public, team) = (CarrierId::new_v4(), CarrierId::new_v4());
        let pub_path = FsPath::parse("/pub").unwrap();
        let scope = ChangeScope {
            path: &pub_path,
            recursive: true,
        };
        let entry = visible_entry(
            &alice(),
            &Readable::Only(CarrierIds::from(vec![public])),
            &scope,
            move_row(public, team),
        )
        .unwrap()
        .expect("the shown side is in scope");
        assert!(entry.redacted);
        assert_eq!(entry.path, Some(FsPath::parse("/pub/x.md").unwrap()));
        assert_eq!(entry.old_path, None);
        assert_eq!(entry.context, None);
    }

    #[test]
    fn a_row_matched_only_by_its_hidden_side_is_not_returned() {
        let (public, team) = (CarrierId::new_v4(), CarrierId::new_v4());
        let team_path = FsPath::parse("/team").unwrap();
        let scope = ChangeScope {
            path: &team_path,
            recursive: true,
        };
        let entry = visible_entry(
            &alice(),
            &Readable::Only(CarrierIds::from(vec![public])),
            &scope,
            move_row(public, team),
        )
        .unwrap();
        assert!(entry.is_none());
    }

    #[test]
    fn a_caller_who_reads_both_sides_sees_the_whole_row() {
        let (public, team) = (CarrierId::new_v4(), CarrierId::new_v4());
        let team_path = FsPath::parse("/team").unwrap();
        let scope = ChangeScope {
            path: &team_path,
            recursive: true,
        };
        let entry = visible_entry(
            &Caller::root(),
            &Readable::All,
            &scope,
            move_row(public, team),
        )
        .unwrap()
        .expect("the old side is in scope");
        assert!(!entry.redacted);
        assert_eq!(entry.old_path, Some(FsPath::parse("/team/x.md").unwrap()));
        assert_eq!(entry.context, Some(json!({"note": "from /team"})));
    }
}
