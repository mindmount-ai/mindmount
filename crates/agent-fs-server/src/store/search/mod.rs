//! Searches under a folder and the folders its readable `traverse` links lead to. This module
//! finds the scopes; `glob` and `grep` scan them, and `tree` opens its root the same way.

pub mod glob;
pub mod grep;

pub use self::glob::glob;
pub use self::grep::grep;

use std::time::Instant;

use agent_fs_proto::ids::CarrierId;
use agent_fs_proto::path::{FsPath, MAX_PATH_BYTES};
use agent_fs_proto::types::NodeKind;
use globset::{GlobBuilder, GlobMatcher};
use sqlx::PgConnection;

use super::access::{Access, Readable, check_requested_path, paths_allow};
use super::budget::{BudgetOutcome, limit_statement_time, ran_out_of_time, within_budget};
use super::node::LinkTarget;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};
use crate::store::ids::TenantId;
use crate::store::sql_count;

/// Every scope of a search is a folder: links to files are never searched.
const SCOPE_KIND: NodeKind = NodeKind::Dir;

#[derive(Debug, Clone)]
pub struct SearchScope {
    pub physical: FsPath,
    pub virtual_path: FsPath,
    pub lo: String,
    pub hi: String,
}

pub(crate) struct SearchRoot<'a> {
    pub resolved: Resolved,
    /// The access check that opened the root, kept for the search's own checks.
    pub access: Access<'a>,
    /// The carriers the caller may read.
    pub readable: Readable,
}

/// Scopes reachable from the root through readable `traverse` links to folders, at most
/// `$8`. `lo`/`hi` are carried as columns so the probes compare `path` to columns, not
/// expressions (index rule under RLS).
///
/// Scopes the caller may not search are pruned here, so they are neither expanded nor
/// counted against the limit: a target outside the token's paths (`$9`..`$11`: each allowed
/// path with its descendant bounds; `NULL` for no restriction) is never entered, and the
/// final filter keeps a target only when `Access::target_visible` would show it (its carrier is
/// readable, or something below it is). A target hidden by that filter has no readable link
/// inside it, so nothing is reached through it. `Access::target_visible` still decides, in Rust.
pub const SCOPES_SQL: &str = r#"
WITH RECURSIVE scopes (phys, virt, lo, hi, target_carrier, depth) AS (
    SELECT $2::text COLLATE "C", $3::text COLLATE "C", $4::text COLLATE "C", $5::text COLLATE "C",
           NULL::uuid, 0
  UNION ALL
    SELECT t.path COLLATE "C",
           ((CASE WHEN s.virt = '/' THEN '' ELSE s.virt END)
             || (CASE WHEN s.phys = '/' THEN l.path ELSE substr(l.path, length(s.phys) + 1) END)) COLLATE "C",
           (t.path || '/') COLLATE "C",
           (t.path || '0') COLLATE "C",
           t.acl_node_id,
           s.depth + 1
    FROM scopes s
    CROSS JOIN LATERAL (
        SELECT l.path, l.target_id FROM nodes l
        WHERE l.tenant_id = $1 AND l.kind = 'link' AND l.traverse
          AND l.path > s.lo AND l.path < s.hi
          AND ($6::uuid[] IS NULL OR l.acl_node_id = ANY($6))
        OFFSET 0
    ) l
    JOIN nodes t ON t.tenant_id = $1 AND t.id = l.target_id AND t.kind = 'dir'
    WHERE s.depth < $7
      AND ($9::text[] IS NULL OR EXISTS (
            SELECT 1 FROM unnest($9::text[], $10::text[], $11::text[]) AS a(p, lo, hi)
            WHERE t.path = a.p OR (t.path > a.lo AND t.path < a.hi)))
) CYCLE phys SET is_cycle USING visited
SELECT s.phys AS physical, s.virt AS virtual_path, s.lo, s.hi, s.target_carrier FROM scopes s
WHERE NOT s.is_cycle
  AND (s.target_carrier IS NULL OR $6::uuid[] IS NULL OR s.target_carrier = ANY($6)
       OR EXISTS (SELECT 1 FROM nodes d
                  WHERE d.tenant_id = $1 AND d.path > s.lo AND d.path < s.hi
                    AND d.acl_node_id = ANY($6)))
LIMIT $8
"#;

/// A row of `SCOPES_SQL`: physical path, virtual path, bounds, and the link target's
/// carrier (`None` for the root).
#[derive(sqlx::FromRow)]
struct ScopeRow {
    physical: FsPath,
    virtual_path: String,
    lo: String,
    hi: String,
    target_carrier: Option<CarrierId>,
}

/// Opens the folder a search starts from, in the concealment order: the token's `paths` on
/// the requested path, the route (links on the way, `paths` on the physical path), then the
/// folder's visibility. Only then may a file there be reported as `not_a_directory`.
pub(crate) async fn open_search_root<'a>(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &'a Caller,
    path: &FsPath,
    max_hops: u8,
) -> AppResult<SearchRoot<'a>> {
    check_requested_path(caller, path)?;
    let resolved = resolve(conn, tenant, path, FollowFinal::Yes, max_hops).await?;
    let mut access = Access::new(tenant, caller);
    access
        .folder_visibility(conn, &resolved)
        .await?
        .ok_or_else(|| AppError::not_found(path))?;
    if let Some(file) = resolved
        .node
        .as_ref()
        .filter(|node| node.kind == NodeKind::File)
    {
        let obstruction = resolved.obstruction(file.carrier_id, resolved.physical.clone());
        return Err(AppError::not_a_directory(path).obstructed_by(obstruction));
    }
    let readable = access.readable(conn).await?;
    Ok(SearchRoot {
        resolved,
        access,
        readable,
    })
}

async fn load_scope_rows(
    conn: &mut PgConnection,
    root: &SearchRoot<'_>,
    limits: &Limits,
) -> Result<Vec<ScopeRow>, sqlx::Error> {
    let (lo, hi) = root.resolved.physical.descendant_bounds();
    let allowed = root.access.caller.paths.as_deref().map(allowed_bounds);
    let (allowed_paths, allowed_lows, allowed_highs) = match allowed {
        Some((paths, lows, highs)) => (Some(paths), Some(lows), Some(highs)),
        None => (None, None, None),
    };
    sqlx::query_as(SCOPES_SQL)
        .bind(root.access.tenant)
        .bind(root.resolved.physical.as_str())
        .bind(root.resolved.requested.as_str())
        .bind(lo)
        .bind(hi)
        .bind(root.readable.sql_filter())
        .bind(limits.search.search_link_depth)
        .bind(sql_count(limits.search.search_max_scopes.saturating_add(1)))
        .bind(allowed_paths)
        .bind(allowed_lows)
        .bind(allowed_highs)
        .fetch_all(&mut *conn)
        .await
}

/// The token's allowed paths with their descendant bounds, as `SCOPES_SQL` takes them.
fn allowed_bounds(allowed: &[FsPath]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut paths = Vec::with_capacity(allowed.len());
    let mut lows = Vec::with_capacity(allowed.len());
    let mut highs = Vec::with_capacity(allowed.len());
    for path in allowed {
        let (lo, hi) = path.descendant_bounds();
        paths.push(path.as_str().to_owned());
        lows.push(lo);
        highs.push(hi);
    }
    (paths, lows, highs)
}

/// Whether one scope may be searched on its own, or the time budget ran out first.
enum ScopeVerdict {
    Allowed,
    Dropped,
    OutOfTime,
}

/// A scope is allowed when its paths lie inside the token's `paths` and its link's target is
/// visible.
async fn scope_verdict(
    conn: &mut PgConnection,
    root: &mut SearchRoot<'_>,
    scope: &SearchScope,
    target_carrier: Option<CarrierId>,
    deadline: Instant,
) -> AppResult<ScopeVerdict> {
    if !paths_allow(root.access.caller, &[&scope.physical, &scope.virtual_path]) {
        return Ok(ScopeVerdict::Dropped);
    }
    // The root, which `open_search_root` already checked.
    let Some(carrier_id) = target_carrier else {
        return Ok(ScopeVerdict::Allowed);
    };
    if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
        return Ok(ScopeVerdict::OutOfTime);
    }
    let target = LinkTarget {
        path: scope.physical.clone(),
        carrier_id,
        kind: SCOPE_KIND,
    };
    match root.access.target_visible(conn, &target).await {
        Ok(true) => Ok(ScopeVerdict::Allowed),
        Ok(false) => Ok(ScopeVerdict::Dropped),
        Err(error) if ran_out_of_time(&error) => Ok(ScopeVerdict::OutOfTime),
        Err(error) => Err(error),
    }
}

/// The scopes the caller may search, at most `max_scopes`, and whether some were cut; `None`
/// when the time budget ran out. A scope is dropped when it is not allowed on its own, and
/// so is every scope reached through a dropped one, since its virtual path would name the
/// links inside it.
async fn visible_scopes(
    conn: &mut PgConnection,
    root: &mut SearchRoot<'_>,
    rows: Vec<ScopeRow>,
    max_scopes: usize,
    deadline: Instant,
) -> AppResult<Option<(Vec<SearchScope>, bool)>> {
    // The query stops at `max_scopes + 1` rows: more than `max_scopes` means some scopes were
    // never fetched, even if rows dropped below leave fewer than that.
    let rows_fetched = rows.len();
    let mut allowed: Vec<SearchScope> = Vec::new();
    let mut dropped: Vec<FsPath> = Vec::new();
    for row in rows {
        // A virtual path past the length limit cannot be named, nor can anything under it.
        let Ok(virtual_path) = FsPath::parse(&row.virtual_path) else {
            continue;
        };
        let scope = SearchScope {
            physical: row.physical,
            virtual_path,
            lo: row.lo,
            hi: row.hi,
        };
        match scope_verdict(conn, root, &scope, row.target_carrier, deadline).await? {
            ScopeVerdict::OutOfTime => return Ok(None),
            ScopeVerdict::Allowed => allowed.push(scope),
            ScopeVerdict::Dropped => dropped.push(scope.virtual_path),
        }
    }
    let mut kept: Vec<SearchScope> = allowed
        .into_iter()
        .filter(|scope| {
            !dropped
                .iter()
                .any(|gone| scope.virtual_path.is_same_or_descendant_of(gone))
        })
        .collect();
    let truncated = rows_fetched > max_scopes || kept.len() > max_scopes;
    kept.truncate(max_scopes);
    Ok(Some((kept, truncated)))
}

/// The search scopes under the time budget, and whether some were cut. `None` when the
/// budget ran out first.
async fn budgeted_scopes(
    conn: &mut PgConnection,
    root: &mut SearchRoot<'_>,
    limits: &Limits,
    deadline: Instant,
) -> AppResult<Option<(Vec<SearchScope>, bool)>> {
    if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
        return Ok(None);
    }
    let rows = load_scope_rows(conn, root, limits).await;
    let Some(rows) = within_budget(rows)? else {
        return Ok(None);
    };
    visible_scopes(conn, root, rows, limits.search.search_max_scopes, deadline).await
}

/// The path of `scope`'s virtual root relative to the search root ("" for the root scope).
fn relative_base(scope: &SearchScope, root: &FsPath) -> String {
    if scope.virtual_path == *root {
        return String::new();
    }
    let virt = scope.virtual_path.as_str();
    virt.strip_prefix(root.child_prefix().as_str())
        .unwrap_or(virt)
        .to_owned()
}

/// Narrows the physical scan range using the pattern's literal prefix. `None` means the
/// `physical` (a path inside `scope`) relative to the search root.
fn to_relative(physical: &str, scope: &SearchScope, base: &str) -> AppResult<String> {
    let suffix = physical
        .strip_prefix(scope.physical.child_prefix().as_str())
        .ok_or_else(|| AppError::internal("a scanned path lies outside its search scope"))?;
    Ok(if base.is_empty() {
        suffix.to_owned()
    } else {
        format!("{base}/{suffix}")
    })
}

fn matcher(pattern: &str) -> AppResult<GlobMatcher> {
    if pattern.len() > MAX_PATH_BYTES {
        return Err(AppError::invalid_request(format!(
            "glob pattern is longer than {MAX_PATH_BYTES} bytes"
        )));
    }
    Ok(GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| AppError::invalid_request(format!("invalid glob: {e}")))?
        .compile_matcher())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    pub(super) fn scope(physical: &str, virtual_path: &str) -> SearchScope {
        let physical = p(physical);
        let (lo, hi) = physical.descendant_bounds();
        SearchScope {
            physical,
            virtual_path: p(virtual_path),
            lo,
            hi,
        }
    }

    #[test]
    fn relative_base_names_a_scope_from_the_search_root() {
        let root = p("/a");
        assert_eq!(relative_base(&scope("/a", "/a"), &root), "");
        assert_eq!(relative_base(&scope("/b", "/a/to-b"), &root), "to-b");
        assert_eq!(relative_base(&scope("/c", "/a/x/sub"), &root), "x/sub");
        assert_eq!(relative_base(&scope("/c", "/x"), &FsPath::root()), "x");
    }

    #[test]
    fn to_relative_prefixes_the_scope_base() {
        assert_eq!(
            to_relative("/x/c.md", &scope("/", "/"), "").unwrap(),
            "x/c.md"
        );
        assert_eq!(
            to_relative("/b/g.md", &scope("/b", "/a/to-b"), "to-b").unwrap(),
            "to-b/g.md"
        );
    }

    #[test]
    fn to_relative_refuses_a_path_outside_its_scope() {
        assert!(to_relative("/other/c.md", &scope("/b", "/a/to-b"), "to-b").is_err());
    }
}
