use mindmount_proto::api::{ChangeEntry, ChangesResponse, VersionEntry, VersionsResponse};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{CarrierId, ChangeId, NodeId, OperationId};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::VersionKind;

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;

use super::access::{Access, Need, Readable, check_requested_path, paths_allow};
use super::audit::{AuditContext, ChangeOp};
use super::budget::{BudgetOutcome, limit_statement_time, search_deadline, within_budget};
use super::links::LinkAuditFields;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::{Sha256, TenantId};

/// `$11` is the caller's readable carriers (`NULL` = admin). The new side of a row is
/// visible when its recorded carrier is readable AND the node's current carrier is readable
/// when the node still exists. The old side of a move is visible when its recorded carrier
/// is readable. A row is returned when either side is visible; Rust redacts the other side
/// and applies the token's `paths`. `acl`, `policy` and `purge` rows are for admins only.
pub const CHANGES_SQL: &str = r#"
SELECT c.id, c.operation_id, c.node_id, c.op, c.path, c.old_path, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id AS current_acl,
       c.content_sha256, c.size_bytes, c.actor, c.context, c.created_at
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
        c.op NOT IN ('acl', 'policy', 'purge')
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

/// The carrier of each live node among `$2`: a live file's versions follow its current access.
pub const LIVE_CARRIERS_SQL: &str =
    "SELECT id, acl_node_id FROM nodes WHERE tenant_id = $1 AND id = ANY($2)";

/// For each node among `$2`, the folder its newest version was in: where a deleted file
/// was last.
pub const LAST_FOLDERS_SQL: &str = r#"
SELECT DISTINCT ON (node_id) node_id, parent_path
FROM versions
WHERE tenant_id = $1 AND node_id = ANY($2)
ORDER BY node_id, change_id DESC
"#;

/// The current carrier of each path: the carrier of the deepest node that exists on its
/// chain. `$2`, `$3` and `$4` are each path repeated once per step of its chain, the step,
/// and its depth; Rust computes them, since under row-level security an index condition must
/// compare against a parameter, never an expression on a column.
pub const PATH_CARRIERS_SQL: &str = r#"
SELECT DISTINCT ON (u.path) u.path, n.acl_node_id
FROM unnest($2::text[], $3::text[], $4::int4[]) AS u(path, step, depth)
JOIN nodes n ON n.tenant_id = $1 AND n.path = u.step
ORDER BY u.path, u.depth DESC
"#;

/// The paths a file's versions were written at, for the token's `paths`.
pub const VERSION_PATHS_SQL: &str =
    "SELECT DISTINCT path FROM versions WHERE tenant_id = $1 AND node_id = $2";

/// One page of a file's versions, newest first, at the paths in `$3` only (`NULL`: every
/// path): the filter is in the query, so a page never comes back short. Op, actor and start
/// time come from the start change.
pub const VERSIONS_SQL: &str = r#"
SELECT v.change_id, v.kind, c.op, v.path, c.created_at, v.updated_at, c.actor, v.size_bytes,
       v.content_sha256, (v.content IS NOT NULL OR v.object_key IS NOT NULL) AS has_content
FROM versions v
JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.change_id
WHERE v.tenant_id = $1 AND v.node_id = $2
  AND ($3::text[] IS NULL OR v.path = ANY($3))
  AND ($4::bigint IS NULL OR v.change_id < $4)
ORDER BY v.change_id DESC
LIMIT $5
"#;

/// The files among a set whose history the caller may see (spec 7, owner 2026-11-13): a file's
/// history follows the file's current access, as in Google Drive. Every version of a live
/// file shows to whoever can read the file now, wherever the version was written; a deleted
/// file's to whoever can read the folder it was in last. The carrier recorded when a version
/// was written is never checked.
#[derive(Debug, Clone, Default)]
pub struct VisibleFiles {
    /// Sorted, for `allows`.
    node_ids: Vec<NodeId>,
}

impl VisibleFiles {
    fn new(mut node_ids: Vec<NodeId>) -> Self {
        node_ids.sort_unstable();
        node_ids.dedup();
        Self { node_ids }
    }

    /// The bind value of a `node_id = ANY($n)` filter.
    pub fn node_ids(&self) -> &[NodeId] {
        &self.node_ids
    }

    pub fn allows(&self, node_id: NodeId) -> bool {
        self.node_ids.binary_search(&node_id).is_ok()
    }
}

/// `node_ids` filtered to the files whose history the caller may see (`VisibleFiles`). A node
/// with neither a live row nor a version is left out, whoever asks. The token's `paths` are
/// the caller's to apply to the paths an answer shows.
pub async fn file_visibility(
    conn: &mut PgConnection,
    tenant: TenantId,
    readable: &Readable,
    node_ids: &[NodeId],
) -> AppResult<VisibleFiles> {
    if node_ids.is_empty() {
        return Ok(VisibleFiles::default());
    }
    let live: Vec<(NodeId, CarrierId)> = sqlx::query_as(LIVE_CARRIERS_SQL)
        .bind(tenant)
        .bind(node_ids)
        .fetch_all(&mut *conn)
        .await
        .db("live_carriers")?;
    let deleted: Vec<NodeId> = node_ids
        .iter()
        .copied()
        .filter(|id| !live.iter().any(|(live_id, _)| live_id == id))
        .collect();
    let last_folders: Vec<(NodeId, FsPath)> = if deleted.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(LAST_FOLDERS_SQL)
            .bind(tenant)
            .bind(&deleted)
            .fetch_all(&mut *conn)
            .await
            .db("last_folders")?
    };
    let folders: Vec<&FsPath> = last_folders.iter().map(|(_, folder)| folder).collect();
    let folder_carriers = path_carriers(conn, tenant, &folders).await?;

    let mut visible: Vec<NodeId> = live
        .into_iter()
        .filter(|(_, carrier)| readable.allows(*carrier))
        .map(|(id, _)| id)
        .collect();
    visible.extend(
        last_folders
            .iter()
            .filter(|(_, folder)| {
                folder_carriers
                    .get(folder.as_str())
                    .is_some_and(|carrier| readable.allows(*carrier))
            })
            .map(|(id, _)| *id),
    );
    Ok(VisibleFiles::new(visible))
}

/// The current carrier of each of `paths` (`PATH_CARRIERS_SQL`), keyed by path.
async fn path_carriers(
    conn: &mut PgConnection,
    tenant: TenantId,
    paths: &[&FsPath],
) -> AppResult<HashMap<String, CarrierId>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let mut owners = Vec::new();
    let mut steps = Vec::new();
    let mut depths = Vec::new();
    for path in paths {
        for (depth, step) in path.ancestors_and_self().iter().enumerate() {
            owners.push(path.as_str());
            steps.push(step.as_str().to_owned());
            depths.push(i32::try_from(depth).unwrap_or(i32::MAX));
        }
    }
    let carriers: Vec<(String, CarrierId)> = sqlx::query_as(PATH_CARRIERS_SQL)
        .bind(tenant)
        .bind(&owners)
        .bind(&steps)
        .bind(&depths)
        .fetch_all(&mut *conn)
        .await
        .db("path_carriers")?;
    Ok(carriers.into_iter().collect())
}

/// Whose versions `GET /v1/versions` lists.
pub enum VersionsOf {
    /// The file now at this path.
    Path(FsPath),
    /// A file by id, a deleted one too.
    Node(NodeId),
}

pub struct VersionsFilter {
    pub file: VersionsOf,
    pub cursor: Option<ChangeId>,
    pub limit: usize,
}

#[derive(sqlx::FromRow)]
struct VersionListRow {
    change_id: ChangeId,
    kind: VersionKind,
    op: ChangeOp,
    path: FsPath,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    actor: String,
    size_bytes: Option<i64>,
    content_sha256: Option<Sha256>,
    has_content: bool,
}

fn no_versions() -> AppError {
    AppError::new(ErrorCode::NotFound, "no versions of that file")
}

/// One file's versions, newest first, following its renames, when the caller may see the
/// file's history (`file_visibility`), at the paths inside the token's `paths`. A path names
/// the file there now, which the caller must be able to read; a node id may name a deleted
/// file, and answers `not_found` when the file's history is hidden or nothing of it is
/// inside the token's `paths`.
pub async fn list_versions(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    filter: &VersionsFilter,
) -> AppResult<VersionsResponse> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let node_id = match &filter.file {
        VersionsOf::Path(path) => {
            check_requested_path(caller, path)?;
            let max_hops = state.config.limits.links.max_link_hops;
            let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, max_hops).await?;
            let mut access = Access::new(tenant, caller);
            let (file, _) = access
                .check_existing_file(&mut tx, &resolved, Need::Read)
                .await?;
            file.id
        }
        VersionsOf::Node(node_id) => {
            let readable = Access::new(tenant, caller).readable(&mut tx).await?;
            let visible = file_visibility(&mut tx, tenant, &readable, &[*node_id]).await?;
            if !visible.allows(*node_id) {
                return Err(no_versions());
            }
            *node_id
        }
    };
    let inside_paths: Option<Vec<String>> = match &caller.paths {
        None => None,
        Some(_) => {
            let written_at: Vec<FsPath> = sqlx::query_scalar(VERSION_PATHS_SQL)
                .bind(tenant)
                .bind(node_id)
                .fetch_all(&mut *tx)
                .await
                .db("version_paths")?;
            Some(
                written_at
                    .into_iter()
                    .filter(|path| paths_allow(caller, &[path]))
                    .map(|path| path.as_str().to_owned())
                    .collect(),
            )
        }
    };
    if matches!(filter.file, VersionsOf::Node(_))
        && inside_paths.as_ref().is_some_and(Vec::is_empty)
    {
        return Err(no_versions());
    }
    let mut rows: Vec<VersionListRow> = sqlx::query_as(VERSIONS_SQL)
        .bind(tenant)
        .bind(node_id)
        .bind(inside_paths)
        .bind(filter.cursor)
        .bind(
            i64::try_from(filter.limit)
                .unwrap_or(i64::MAX)
                .saturating_add(1),
        )
        .fetch_all(&mut *tx)
        .await
        .db("list_versions")?;
    tx.rollback().await?;

    let has_more = rows.len() > filter.limit;
    rows.truncate(filter.limit);
    let next_cursor = rows.last().filter(|_| has_more).map(|row| row.change_id);
    Ok(VersionsResponse {
        node_id,
        versions: rows.into_iter().map(VersionEntry::from).collect(),
        next_cursor,
    })
}

impl From<VersionListRow> for VersionEntry {
    fn from(row: VersionListRow) -> Self {
        Self {
            change_id: row.change_id,
            kind: row.kind,
            op: row.op,
            path: row.path,
            created_at: row.created_at,
            updated_at: row.updated_at,
            actor: row.actor,
            size_bytes: row.size_bytes,
            content_sha256: row.content_sha256.map(|sha| sha.to_hex()),
            has_content: row.has_content,
        }
    }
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
