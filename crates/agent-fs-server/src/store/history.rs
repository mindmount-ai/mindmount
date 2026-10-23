use agent_fs_proto::api::{ChangeEntry, ChangesResponse};
use agent_fs_proto::path::FsPath;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::access::{check_requested_path, check_route, paths_allow, readable_carrier_ids};
use super::acl::stored_path;
use super::audit::ChangeOp;
use super::resolver::{FollowFinal, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;

/// `$11` is the caller's readable carriers (`NULL` = admin). The new side of a row is
/// visible when its recorded carrier is readable AND the node's current carrier is readable
/// when the node still exists. The old side of a move is visible when its recorded carrier
/// is readable. A row is returned when either side is visible; Rust redacts the other side
/// and applies the token's `paths`. `acl` and `policy` rows are for admins only.
pub const CHANGES_SQL: &str = r#"
SELECT c.id, c.operation_id, c.node_id, c.op, c.path, c.old_path, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id AS current_acl,
       c.content_sha256, c.size_bytes, c.actor, c.context, c.created_at,
       EXISTS (SELECT 1 FROM snapshots s WHERE s.tenant_id = c.tenant_id AND s.change_id = c.id) AS has_snapshot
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

/// The context field of a `link` row that names the target's physical path.
const LINK_TARGET_FIELD: &str = "target";

pub struct ChangesFilter {
    pub path: FsPath,
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub op: Option<String>,
    pub cursor: Option<i64>,
    pub limit: usize,
}

#[derive(sqlx::FromRow)]
struct ChangeRow {
    id: i64,
    operation_id: Uuid,
    node_id: Uuid,
    op: String,
    path: String,
    old_path: Option<String>,
    acl_node_id: Uuid,
    old_acl_node_id: Option<Uuid>,
    current_acl: Option<Uuid>,
    content_sha256: Option<Vec<u8>>,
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
    tenant: Uuid,
    caller: &Caller,
    filter: &ChangesFilter,
) -> AppResult<ChangesResponse> {
    caller.require_read()?;
    check_requested_path(caller, &filter.path)?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        &filter.path,
        FollowFinal::Yes,
        state.config.limits.max_link_hops,
    )
    .await?;
    check_route(&mut tx, tenant, caller, &resolved).await?;
    let readable = readable_carrier_ids(&mut tx, tenant, caller).await?;
    let (lower, upper) = resolved.physical.descendant_bounds();
    let mut rows: Vec<ChangeRow> = sqlx::query_as(CHANGES_SQL)
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(filter.recursive)
        .bind(lower)
        .bind(upper)
        .bind(filter.since)
        .bind(filter.until)
        .bind(&filter.actor)
        .bind(&filter.op)
        .bind(filter.cursor)
        .bind(readable.as_deref())
        .bind(
            i64::try_from(filter.limit)
                .unwrap_or(i64::MAX)
                .saturating_add(1),
        )
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;

    // The cursor follows the rows scanned, not the rows shown, so that a page whose rows
    // are all hidden below does not end the listing early.
    let has_more = rows.len() > filter.limit;
    rows.truncate(filter.limit);
    let next_cursor = rows.last().filter(|_| has_more).map(|row| row.id);

    let mut changes = Vec::with_capacity(rows.len());
    let scope = Scope {
        path: &resolved.physical,
        recursive: filter.recursive,
    };
    for row in rows {
        if let Some(entry) = visible_entry(caller, readable.as_deref(), &scope, row)? {
            changes.push(entry);
        }
    }
    Ok(ChangesResponse {
        changes,
        next_cursor,
    })
}

/// The queried physical path, and whether its descendants count too.
struct Scope<'a> {
    path: &'a FsPath,
    recursive: bool,
}

impl Scope<'_> {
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
    readable: Option<&[Uuid]>,
    scope: &Scope<'_>,
    row: ChangeRow,
) -> AppResult<Option<ChangeEntry>> {
    let can_read = |carrier: Uuid| readable.is_none_or(|ids| ids.contains(&carrier));
    let path = stored_path(&row.path)?;
    let old_path = row.old_path.as_deref().map(stored_path).transpose()?;

    let show_path = can_read(row.acl_node_id)
        && row.current_acl.is_none_or(can_read)
        && paths_allow(caller, &[&path]);
    let show_old_path = row.op == ChangeOp::Move.as_str()
        && row.old_acl_node_id.is_some_and(can_read)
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
    if row.op == ChangeOp::Link.as_str() {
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
        content_sha256: row.content_sha256.as_deref().map(hex::encode),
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
    let Some(Value::Object(fields)) = context else {
        return Ok(());
    };
    let Some(target) = fields.get(LINK_TARGET_FIELD) else {
        return Ok(());
    };
    let target = target.as_str().map(stored_path).transpose()?;
    let shown =
        caller.bypasses_acl() && target.is_some_and(|target| paths_allow(caller, &[&target]));
    if !shown {
        fields.remove(LINK_TARGET_FIELD);
    }
    Ok(())
}
