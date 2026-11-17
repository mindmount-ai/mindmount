use std::collections::HashMap;
use std::sync::LazyLock;

use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, PgConnection, Row};

use super::access::{Access, Need, Perm, Target, decide_target, principal_match};
use super::node::{NodeRow, nodes_at_paths_by_key_sql, nodes_at_paths_sql};
use super::resolver::{FollowFinal, Resolved, resolve, resolve_loaded};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::ids::TenantId;

/// Everything the stats of several paths without links need, in one statement: the rows of
/// every path's chain (`$2`, their union) with the caller's (`$3`, `$4`) permission on each
/// row's carrier, and for each requested path (`$5`, with its `descendant_bounds` in `$6` and
/// `$7`) whether a node below it is readable to the caller, or exists at all when the caller
/// bypasses the ACL (`$8`). That last value, an array in the order of `$5`, is `NULL` for a
/// path whose own row is a file or a link: its answer then never depends on it (it is
/// answered from its own carrier). A path below a file or a link gets the look below, which its
/// answer ignores (an error, or a link to follow). The token's scopes are applied in Rust, as
/// `carrier_perm` applies them.
///
/// Linear in the paths, for a check's burst of thousands of new entries: the chain's files
/// and links are gathered once into one JSON object (an uncorrelated subquery, so it runs
/// once whatever the plan) and each path is a key lookup in it, never a scan of the chain per
/// path; and the array is carried by one row only, never copied into every row. Neither a
/// join nor an index probe per path stays linear under every estimate: a join became a nested
/// loop over the chain, and a probe a scan of all of a large tenant's rows in a generic plan.
pub static STAT_SQL: LazyLock<String> = LazyLock::new(|| stat_sql(&nodes_at_paths_sql()));

/// `STAT_SQL` as the change feed runs it, a generic plan for many tenants in one call
/// (`feed::groups`): the chain's link targets are read by key (`nodes_at_paths_by_key_sql`), so
/// the plan reads what it answers whatever the tenant's size.
pub static FEED_STAT_SQL: LazyLock<String> =
    LazyLock::new(|| stat_sql(&nodes_at_paths_by_key_sql()));

/// The stat statement over `chain`, the statement of the chain's node rows (`$1`, `$2`).
fn stat_sql(chain: &str) -> String {
    format!(
        "WITH chain AS ({chain})
         SELECT chain.*,
                coalesce(perm.can_read, false) AS can_read,
                coalesce(perm.can_write, false) AS can_write,
                CASE WHEN row_number() OVER () = 1 THEN below.readable_below END
                    AS readable_below
         FROM chain
         LEFT JOIN LATERAL (
             SELECT bool_or(a.can_read) AS can_read, bool_or(a.can_write) AS can_write
             FROM acl_entries a
             WHERE a.tenant_id = $1 AND a.acl_node_id = chain.acl_node_id AND {principal}
         ) perm ON true
         CROSS JOIN (
             SELECT ARRAY(
                 SELECT CASE WHEN NOT coalesce((
                            SELECT jsonb_object_agg(c.path, true) FROM chain c
                            WHERE c.kind <> 'dir') ? t.target, false)
                        THEN EXISTS (
                            SELECT 1 FROM nodes d
                            WHERE d.tenant_id = $1 AND d.path > t.lo AND d.path < t.hi
                              AND ($8 OR d.acl_node_id IN (
                                  SELECT r.acl_node_id FROM acl_entries r
                                  WHERE r.tenant_id = $1 AND r.can_read AND {principal})))
                        END
                 FROM unnest($5::text[], $6::text[], $7::text[]) WITH ORDINALITY
                      AS t(target, lo, hi, at)
                 ORDER BY t.at
             ) AS readable_below
         ) below",
        principal = principal_match(3, 4),
    )
}

/// What `STAT_SQL` loaded, with the token's scopes applied.
pub struct StatRows {
    nodes: HashMap<FsPath, NodeRow>,
    perms: HashMap<CarrierId, Perm>,
    /// Per requested path, in order; `None` when the statement did not look (see `STAT_SQL`).
    readable_below: Vec<Option<bool>>,
}

impl StatRows {
    /// Reads `STAT_SQL`'s rows for `paths` requested paths (rows of `FEED_STAT_SQL` read the
    /// same; other columns are ignored).
    pub fn decode(rows: &[PgRow], caller: &Caller, paths: usize) -> AppResult<Self> {
        let bypass = caller.bypasses_acl();
        let mut loaded = Self {
            nodes: HashMap::with_capacity(rows.len()),
            perms: HashMap::with_capacity(rows.len()),
            readable_below: vec![None; paths],
        };
        // One row carries the array, computed once for all paths; the others hold NULL.
        let mut carried: Option<Vec<Option<bool>>> = None;
        for row in rows {
            carried = row.try_get("readable_below").db("fetch_stat_rows")?;
            if carried.is_some() {
                break;
            }
        }
        if let Some(readable_below) = carried {
            loaded.readable_below = readable_below
                .into_iter()
                .map(|below| below.map(|below| below && (bypass || caller.scopes.read)))
                .collect();
        }
        for row in rows {
            let node = NodeRow::from_row(row).db("fetch_stat_rows")?;
            let (read, write): (bool, bool) = (
                row.try_get("can_read").db("fetch_stat_rows")?,
                row.try_get("can_write").db("fetch_stat_rows")?,
            );
            let perm = Perm::capped_by_scopes(caller, read, write);
            loaded.perms.insert(node.carrier_id, perm);
            loaded.nodes.insert(node.path.clone(), node);
        }
        Ok(loaded)
    }

    /// Whether a loaded row is a link: some path may then resolve hop by hop, which reads
    /// the database again.
    pub fn has_link(&self) -> bool {
        self.nodes.values().any(is_link)
    }

    /// The loaded rows on `path`'s chain: what `resolve_loaded` reads for that path alone.
    fn chain_of(&self, path: &FsPath) -> HashMap<FsPath, NodeRow> {
        path.ancestors_and_self()
            .into_iter()
            .filter_map(|step| self.nodes.get(&step).map(|node| (step, node.clone())))
            .collect()
    }
}

/// `STAT_SQL`'s path parameters for `paths`: the union of their chains (`$2`), the paths
/// (`$5`) and their descendant bounds (`$6`, `$7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatInputs {
    pub chain: Vec<String>,
    pub targets: Vec<String>,
    pub below_lo: Vec<String>,
    pub below_hi: Vec<String>,
}

impl StatInputs {
    pub fn of(paths: &[FsPath]) -> Self {
        let mut chain: Vec<String> = paths
            .iter()
            .flat_map(FsPath::ancestors_and_self)
            .map(|step| step.as_str().to_owned())
            .collect();
        chain.sort_unstable();
        chain.dedup();
        let targets = paths.iter().map(|path| path.as_str().to_owned()).collect();
        let (below_lo, below_hi) = paths.iter().map(FsPath::descendant_bounds).unzip();
        Self {
            chain,
            targets,
            below_lo,
            below_hi,
        }
    }
}

async fn fetch_stat_rows(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    paths: &[FsPath],
) -> AppResult<StatRows> {
    let inputs = StatInputs::of(paths);
    let rows = sqlx::query(sqlx::AssertSqlSafe(STAT_SQL.as_str()))
        .bind(tenant)
        .bind(&inputs.chain)
        .bind(&caller.principal)
        .bind(&caller.groups)
        .bind(&inputs.targets)
        .bind(&inputs.below_lo)
        .bind(&inputs.below_hi)
        .bind(caller.bypasses_acl())
        .fetch_all(&mut *conn)
        .await
        .db("fetch_stat_rows")?;
    StatRows::decode(&rows, caller, paths.len())
}

/// The entry for the node at `path`. A link in the final segment is reported itself (lstat),
/// and only when the caller can see its target; links before it are followed.
///
/// It is `stat_many` of one path, so the stat route and the change feed answer by one rule.
pub async fn stat(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
) -> AppResult<EntryMeta> {
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let answers = stat_many(state, &mut tx, tenant, caller, std::slice::from_ref(path)).await;
    // A read-only transaction: every answer, an error included, ends it with a commit.
    tx.commit().await?;
    let (_, answer) = answers?
        .pop()
        .ok_or_else(|| AppError::internal("stat_many answered no path"))?;
    answer
}

/// The stat answer of each of `paths`, in order, read inside the caller's transaction: what
/// `GET /v1/stat` would answer for each, its errors included. A failure that is not about one
/// path (the database) fails the whole call.
///
/// Without a link on a path's chain, one statement (`STAT_SQL`) for all paths loads
/// everything the answers need; a path with a link on its chain resolves hop by hop as other
/// reads do.
pub async fn stat_many(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    paths: &[FsPath],
) -> AppResult<Vec<(FsPath, AppResult<EntryMeta>)>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let loaded = fetch_stat_rows(conn, tenant, caller, paths).await?;
    answer_loaded(state, conn, tenant, caller, paths, &loaded).await
}

/// The stat answers of `paths` from what `STAT_SQL` (or `FEED_STAT_SQL`) loaded for them. A
/// path with a link on its chain resolves hop by hop on `conn`, which must be scoped to the
/// tenant then (`StatRows::has_link`).
pub async fn answer_loaded(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    paths: &[FsPath],
    loaded: &StatRows,
) -> AppResult<Vec<(FsPath, AppResult<EntryMeta>)>> {
    let mut answers = Vec::with_capacity(paths.len());
    for (path, readable_below) in paths.iter().zip(&loaded.readable_below) {
        let answer = match stat_loaded(conn, tenant, caller, path, loaded, *readable_below).await {
            Some(answer) => answer,
            None => stat_through_links(state, conn, tenant, caller, path).await,
        };
        answers.push((path.clone(), answer));
    }
    Ok(answers)
}

/// The answer for `path` from what `STAT_SQL` loaded; `None` when a link on its chain must be
/// followed.
async fn stat_loaded(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
    loaded: &StatRows,
    readable_below: Option<bool>,
) -> Option<AppResult<EntryMeta>> {
    let resolved = match resolve_loaded(path, loaded.chain_of(path), FollowFinal::No) {
        Ok(Some(resolved)) if !resolved.node.as_ref().is_some_and(is_link) => resolved,
        Ok(_) => return None,
        Err(error) => return Some(Err(error)),
    };
    Some(
        entry_of_loaded(
            conn,
            tenant,
            caller,
            path,
            &resolved,
            loaded,
            readable_below,
        )
        .await,
    )
}

async fn entry_of_loaded(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    path: &FsPath,
    resolved: &Resolved,
    loaded: &StatRows,
    readable_below: Option<bool>,
) -> AppResult<EntryMeta> {
    // No link on the way, so the route check asks the database nothing.
    Access::new(tenant, caller)
        .check_route(conn, resolved)
        .await?;
    let perm = *loaded
        .perms
        .get(&resolved.carrier_id)
        .ok_or_else(|| AppError::internal("the carrier is not on the chain"))?;
    let target = decide_target(resolved, perm, readable_below, Need::Read)?;
    shown_entry(path, resolved, target)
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
