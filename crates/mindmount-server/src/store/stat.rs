use std::collections::HashMap;
use std::sync::LazyLock;

use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use sqlx::{FromRow, PgConnection, Row};

use super::access::{Access, Need, Perm, Target, decide_target, principal_match};
use super::node::{NodeRow, nodes_at_paths_sql};
use super::resolver::{FollowFinal, Resolved, resolve, resolve_loaded};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

/// Everything a stat without links needs, in one statement: the rows of the path's chain
/// (`$2`) with the caller's (`$3`, `$4`) permission on each row's carrier, and whether a
/// node below the path (`$5`, `$6`, `descendant_bounds`) is readable to the caller, or
/// exists at all when the caller bypasses the ACL (`$7`). That last value is `NULL` when the
/// chain holds a file or a link: the answer then never depends on it (a file or link at the
/// path is answered from its own carrier, one on the way is an error or a link to follow).
/// The token's scopes are applied in Rust, as `carrier_perm` applies them.
pub static STAT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH chain AS ({chain})
         SELECT chain.*,
                coalesce(perm.can_read, false) AS can_read,
                coalesce(perm.can_write, false) AS can_write,
                below.readable_below
         FROM chain
         LEFT JOIN LATERAL (
             SELECT bool_or(a.can_read) AS can_read, bool_or(a.can_write) AS can_write
             FROM acl_entries a
             WHERE a.tenant_id = $1 AND a.acl_node_id = chain.acl_node_id AND {principal}
         ) perm ON true
         CROSS JOIN (
             SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM chain c WHERE c.kind <> 'dir') THEN
                 EXISTS (SELECT 1 FROM nodes d
                         WHERE d.tenant_id = $1 AND d.path > $5 AND d.path < $6
                           AND ($7 OR d.acl_node_id IN (
                               SELECT r.acl_node_id FROM acl_entries r
                               WHERE r.tenant_id = $1 AND r.can_read AND {principal})))
             END AS readable_below
         ) below",
        chain = nodes_at_paths_sql(),
        principal = principal_match(3, 4),
    )
});

/// What `STAT_SQL` loaded, with the token's scopes applied.
struct StatRows {
    nodes: HashMap<FsPath, NodeRow>,
    perms: HashMap<CarrierId, Perm>,
    /// `None` when the statement did not look (see `STAT_SQL`).
    readable_below: Option<bool>,
}

async fn fetch_stat_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<StatRows> {
    let chain: Vec<String> = path
        .ancestors_and_self()
        .iter()
        .map(|step| step.as_str().to_owned())
        .collect();
    let (below_lo, below_hi) = path.descendant_bounds();
    let bypass = caller.bypasses_acl();
    let rows = sqlx::query(sqlx::AssertSqlSafe(STAT_SQL.as_str()))
        .bind(tenant)
        .bind(&chain)
        .bind(&caller.principal)
        .bind(&caller.groups)
        .bind(below_lo)
        .bind(below_hi)
        .bind(bypass)
        .fetch_all(&mut *conn)
        .await
        .db("fetch_stat_rows")?;

    let mut loaded = StatRows {
        nodes: HashMap::with_capacity(rows.len()),
        perms: HashMap::with_capacity(rows.len()),
        readable_below: None,
    };
    // Every row carries the same value: the statement computes it once for the whole chain.
    if let Some(first) = rows.first() {
        let readable_below: Option<bool> = first.try_get("readable_below").db("fetch_stat_rows")?;
        loaded.readable_below = readable_below.map(|below| below && (bypass || caller.scopes.read));
    }
    for row in rows {
        let node = NodeRow::from_row(&row).db("fetch_stat_rows")?;
        let (read, write): (bool, bool) = (
            row.try_get("can_read").db("fetch_stat_rows")?,
            row.try_get("can_write").db("fetch_stat_rows")?,
        );
        let perm = Perm {
            read: bypass || (read && caller.scopes.read),
            write: bypass || (write && caller.scopes.write),
        };
        loaded.perms.insert(node.carrier_id, perm);
        loaded.nodes.insert(node.path.clone(), node);
    }
    Ok(loaded)
}

/// The entry for the node at `path`. A link in the final segment is reported itself (lstat),
/// and only when the caller can see its target; links before it are followed.
///
/// Without a link on the chain, one statement (`STAT_SQL`) loads everything the answer
/// needs; with one, the stat resolves hop by hop as other reads do.
pub async fn stat(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EntryMeta> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let answer = stat_in(state, &mut tx, tenant, caller, path).await;
    // A read-only transaction: every answer, an error included, ends it with a commit.
    tx.commit().await?;
    answer
}

/// The stat's answer, read inside the caller's transaction.
async fn stat_in(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EntryMeta> {
    let loaded = fetch_stat_rows(conn, tenant, caller, path).await?;
    let Some(resolved) = resolve_loaded(path, loaded.nodes, FollowFinal::No)?
        .filter(|resolved| !resolved.node.as_ref().is_some_and(is_link))
    else {
        return stat_through_links(state, conn, tenant, caller, path).await;
    };
    // No link on the way, so the route check asks the database nothing.
    Access::new(tenant, caller)
        .check_route(conn, &resolved)
        .await?;
    let perm = *loaded
        .perms
        .get(&resolved.carrier_id)
        .ok_or_else(|| AppError::internal("the carrier is not on the chain"))?;
    let target = decide_target(&resolved, perm, loaded.readable_below, Need::Read)?;
    shown_entry(path, &resolved, target)
}

fn is_link(node: &NodeRow) -> bool {
    node.kind == NodeKind::Link
}

/// The stat of a path with a link on its chain: resolved hop by hop, and a final link shown
/// only when the caller can see its target.
async fn stat_through_links(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EntryMeta> {
    let max_hops = state.config.limits.links.max_link_hops;
    let resolved = resolve(conn, tenant, path, FollowFinal::No, max_hops).await?;
    let mut access = Access::new(tenant, caller);
    match access.classify_target(conn, &resolved, Need::Read).await? {
        Target::Entry(link, _) if is_link(link) => {
            let target_perm = access
                .link_target_perm(conn, link)
                .await?
                .ok_or_else(|| AppError::not_found(path))?;
            Ok(link.to_entry(path, target_perm))
        }
        target => shown_entry(path, &resolved, target),
    }
}

/// The entry for a file or folder target, shown at `path`.
fn shown_entry(path: &FsPath, resolved: &Resolved, target: Target<'_>) -> AppResult<EntryMeta> {
    Ok(match target {
        Target::Entry(node, perm) => node.to_entry(path, perm),
        // An anchor the caller cannot read shows exactly as `list` shows it: an implicit
        // folder.
        Target::Folder(perm) => match &resolved.node {
            Some(anchor) if perm.read => anchor.to_entry(path, perm),
            _ => EntryMeta::implicit_dir(path.clone(), perm.write),
        },
        Target::Hidden => return Err(AppError::not_found(path)),
    })
}
