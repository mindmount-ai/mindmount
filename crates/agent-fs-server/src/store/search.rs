use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_fs_proto::api::{GlobRequest, GlobResponse, TruncatedReason};
use agent_fs_proto::error::ErrorCode;
use agent_fs_proto::path::{FsPath, MAX_PATH_BYTES};
use globset::{GlobBuilder, GlobMatcher};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{
    PermCache, check_requested_path, folder_visibility, link_target_visible, paths_allow,
};
use super::acl::stored_path;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult};

/// Characters that make a glob segment non-literal (`\` escapes the next character).
const GLOB_CHARS: &[char] = &['*', '?', '[', '{', '\\'];
const SCAN_PAGE: i64 = 1_000;
const STATEMENT_TIMEOUT_SQLSTATE: &str = "57014";
/// Every scope of a search is a folder: links to files are never searched.
const SCOPE_KIND: &str = "dir";

#[derive(Debug, Clone)]
pub struct Scope {
    pub physical: FsPath,
    pub virtual_path: FsPath,
    pub lo: String,
    pub hi: String,
}

pub struct SearchRoot {
    pub resolved: Resolved,
    /// The carriers the caller may read (`None`: no filter).
    pub readable: Option<Arc<[Uuid]>>,
}

/// Scopes reachable from the root through readable `traverse` links to folders, at most
/// `$8`. `lo`/`hi` are carried as columns so the probes compare `path` to columns, not
/// expressions (index rule under RLS).
///
/// Scopes the caller may not search are pruned here, so they are neither expanded nor
/// counted against the limit: a target outside the token's paths (`$9`..`$11`: each allowed
/// path with its descendant bounds; `NULL` for no restriction) is never entered, and the
/// final filter keeps a target only when `link_target_visible` would show it (its carrier is
/// readable, or something below it is). A target hidden by that filter has no readable link
/// inside it, so nothing is reached through it. `link_target_visible` still decides, in Rust.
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
SELECT s.phys, s.virt, s.lo, s.hi, s.target_carrier FROM scopes s
WHERE NOT s.is_cycle
  AND (s.target_carrier IS NULL OR $6::uuid[] IS NULL OR s.target_carrier = ANY($6)
       OR EXISTS (SELECT 1 FROM nodes d
                  WHERE d.tenant_id = $1 AND d.path > s.lo AND d.path < s.hi
                    AND d.acl_node_id = ANY($6)))
LIMIT $8
"#;

/// One page of a scope's files, in path order. `$2` is a basename (answered from the
/// `(tenant_id, name, path)` index) or `NULL` for every file in the range.
const BASENAME_PAGE_SQL: &str = "SELECT path FROM nodes
    WHERE tenant_id = $1 AND name = $2 AND path > $3 AND path < $4
      AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
    ORDER BY path LIMIT $6";
const RANGE_PAGE_SQL: &str = "SELECT path FROM nodes
    WHERE tenant_id = $1 AND $2::text IS NULL AND path > $3 AND path < $4
      AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
    ORDER BY path LIMIT $6";

/// A row of `SCOPES_SQL`: physical path, virtual path, bounds, and the link target's
/// carrier (`None` for the root).
type ScopeRow = (String, String, String, String, Option<Uuid>);

/// Caps every following statement in this transaction at the time left in the search
/// budget, so a slow scan can't outlive it. `false` when the budget is already spent.
pub async fn limit_statement_time(conn: &mut PgConnection, deadline: Instant) -> AppResult<bool> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Ok(false);
    }
    let millis = left.as_millis().max(1).to_string();
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(millis)
        .execute(&mut *conn)
        .await?;
    Ok(true)
}

/// Tells a statement timeout (the budget ran out mid-query: `None`) apart from real errors.
/// After a timeout the transaction is aborted; the caller stops and rolls back.
pub fn within_budget<T>(result: Result<T, sqlx::Error>) -> AppResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_statement_timeout(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn is_statement_timeout(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == STATEMENT_TIMEOUT_SQLSTATE)
}

/// A statement timeout already turned into an `AppError` (a 503) by a shared helper.
fn ran_out_of_time(error: &AppError, deadline: Instant) -> bool {
    error.code == ErrorCode::Unavailable && Instant::now() >= deadline
}

/// Opens the folder a search starts from, in the concealment order: the token's `paths` on
/// the requested path, the route (links on the way, `paths` on the physical path), then the
/// folder's visibility. Only then may a file there be reported as `not_a_directory`.
pub async fn open_search_root(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    path: &FsPath,
    max_hops: u8,
) -> AppResult<SearchRoot> {
    check_requested_path(caller, path)?;
    let resolved = resolve(conn, tenant, path, FollowFinal::Yes, max_hops).await?;
    let mut cache = PermCache::default();
    folder_visibility(conn, tenant, caller, &resolved, &mut cache)
        .await?
        .ok_or_else(|| AppError::not_found(path))?;
    if let Some(file) = resolved.node.as_ref().filter(|node| node.kind == "file") {
        let obstruction = resolved.obstruction(file.acl_node_id, resolved.physical.clone());
        return Err(AppError::not_a_directory(path).obstructed_by(obstruction));
    }
    let readable = cache.readable(conn, tenant, caller).await?;
    Ok(SearchRoot { resolved, readable })
}

async fn load_scope_rows(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    root: &SearchRoot,
    limits: &Limits,
) -> Result<Vec<ScopeRow>, sqlx::Error> {
    let (lo, hi) = root.resolved.physical.descendant_bounds();
    let allowed = caller.paths.as_deref().map(allowed_bounds);
    let (allowed_paths, allowed_lows, allowed_highs) = match allowed {
        Some((paths, lows, highs)) => (Some(paths), Some(lows), Some(highs)),
        None => (None, None, None),
    };
    sqlx::query_as(SCOPES_SQL)
        .bind(tenant)
        .bind(root.resolved.physical.as_str())
        .bind(root.resolved.requested.as_str())
        .bind(lo)
        .bind(hi)
        .bind(root.readable.as_deref())
        .bind(limits.search_link_depth)
        .bind(limits.search_max_scopes.saturating_add(1) as i64)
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

/// Whether one scope may be searched on its own: its paths lie inside the token's `paths`,
/// and its link's target is visible. `None` when the time budget ran out.
async fn scope_allowed(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    root: &SearchRoot,
    scope: &Scope,
    target_carrier: Option<Uuid>,
    deadline: Instant,
) -> AppResult<Option<bool>> {
    if !paths_allow(caller, &[&scope.physical, &scope.virtual_path]) {
        return Ok(Some(false));
    }
    // The root, which `open_search_root` already checked.
    let Some(carrier) = target_carrier else {
        return Ok(Some(true));
    };
    if !limit_statement_time(conn, deadline).await? {
        return Ok(None);
    }
    let visible = link_target_visible(
        conn,
        tenant,
        caller,
        &scope.physical,
        carrier,
        SCOPE_KIND,
        root.readable.as_deref(),
    )
    .await;
    match visible {
        Err(error) if ran_out_of_time(&error, deadline) => Ok(None),
        visible => visible.map(Some),
    }
}

/// The scopes the caller may search, at most `max_scopes`, and whether some were cut; `None`
/// when the time budget ran out. A scope is dropped when it is not allowed on its own, and
/// so is every scope reached through a dropped one, since its virtual path would name the
/// links inside it.
async fn visible_scopes(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    root: &SearchRoot,
    rows: Vec<ScopeRow>,
    max_scopes: usize,
    deadline: Instant,
) -> AppResult<Option<(Vec<Scope>, bool)>> {
    let mut allowed: Vec<Scope> = Vec::new();
    let mut dropped: Vec<FsPath> = Vec::new();
    for (phys, virt, lo, hi, target_carrier) in rows {
        let physical = stored_path(&phys)?;
        // A virtual path past the length limit cannot be named, nor can anything under it.
        let Ok(virtual_path) = FsPath::parse(&virt) else {
            continue;
        };
        let scope = Scope {
            physical,
            virtual_path,
            lo,
            hi,
        };
        match scope_allowed(conn, tenant, caller, root, &scope, target_carrier, deadline).await? {
            None => return Ok(None),
            Some(true) => allowed.push(scope),
            Some(false) => dropped.push(scope.virtual_path),
        }
    }
    let mut kept: Vec<Scope> = allowed
        .into_iter()
        .filter(|scope| {
            !dropped
                .iter()
                .any(|gone| scope.virtual_path.is_same_or_descendant_of(gone))
        })
        .collect();
    let truncated = kept.len() > max_scopes;
    kept.truncate(max_scopes);
    Ok(Some((kept, truncated)))
}

/// The search scopes under the time budget, and whether some were cut. `None` when the
/// budget ran out first.
pub async fn budgeted_scopes(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    root: &SearchRoot,
    limits: &Limits,
    deadline: Instant,
) -> AppResult<Option<(Vec<Scope>, bool)>> {
    if !limit_statement_time(conn, deadline).await? {
        return Ok(None);
    }
    let rows = load_scope_rows(conn, tenant, caller, root, limits).await;
    let Some(rows) = within_budget(rows)? else {
        return Ok(None);
    };
    visible_scopes(
        conn,
        tenant,
        caller,
        root,
        rows,
        limits.search_max_scopes,
        deadline,
    )
    .await
}

/// The leading folder segments of a pattern that contain no glob characters.
pub fn literal_prefix(pattern: &str) -> Vec<String> {
    let segments: Vec<&str> = pattern.split('/').collect();
    segments
        .iter()
        .take(segments.len().saturating_sub(1))
        .take_while(|segment| !segment.contains(GLOB_CHARS))
        .map(|segment| (*segment).to_owned())
        .collect()
}

/// `**/<name>` with a literal name: answered from the basename index.
fn basename_only(pattern: &str) -> Option<&str> {
    let name = pattern.strip_prefix("**/")?;
    (!name.contains('/') && !name.contains(GLOB_CHARS)).then_some(name)
}

/// The path of `scope`'s virtual root relative to the search root ("" for the root scope).
fn relative_base(scope: &Scope, root: &FsPath) -> String {
    if scope.virtual_path == *root {
        return String::new();
    }
    let virt = scope.virtual_path.as_str();
    virt.strip_prefix(root.child_prefix().as_str())
        .unwrap_or(virt)
        .to_owned()
}

/// Narrows the physical scan range using the pattern's literal prefix. `None` means the
/// scope can't contain matches.
fn narrowed_bounds(scope: &Scope, base: &str, literal: &[String]) -> Option<(String, String)> {
    let whole_scope = || Some((scope.lo.clone(), scope.hi.clone()));
    if literal.is_empty() {
        return whole_scope();
    }
    let literal_path = literal.join("/");
    let inside = if base.is_empty() {
        literal_path
    } else if let Some(rest) = literal_path.strip_prefix(&format!("{base}/")) {
        rest.to_owned()
    } else if base == literal_path || base.starts_with(&format!("{literal_path}/")) {
        return whole_scope();
    } else {
        return None;
    };
    Some(scope.physical.join_relative(&inside)?.descendant_bounds())
}

/// `physical` (a path inside `scope`) relative to the search root.
fn to_relative(physical: &str, scope: &Scope, base: &str) -> String {
    let suffix = if scope.physical.is_root() {
        &physical[1..]
    } else {
        &physical[scope.physical.as_str().len() + 1..]
    };
    if base.is_empty() {
        suffix.to_owned()
    } else {
        format!("{base}/{suffix}")
    }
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

/// Files under `request.path` (following readable `traverse` links) whose path relative to
/// it matches the pattern, as sorted virtual paths.
pub async fn glob(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &GlobRequest,
) -> AppResult<GlobResponse> {
    caller.require_read()?;
    let limits = &state.config.limits;
    let limit = request
        .limit
        .unwrap_or(limits.glob_default)
        .min(limits.glob_max)
        .max(1);
    let matcher = matcher(&request.pattern)?;
    let literal = literal_prefix(&request.pattern);
    let basename = basename_only(&request.pattern);
    let page_sql = if basename.is_some() {
        BASENAME_PAGE_SQL
    } else {
        RANGE_PAGE_SQL
    };
    let deadline = Instant::now() + Duration::from_millis(limits.search_time_budget_ms);

    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let root =
        open_search_root(&mut tx, tenant, caller, &request.path, limits.max_link_hops).await?;
    let requested = &root.resolved.requested;
    let mut matches: Vec<FsPath> = Vec::new();
    let (scopes, mut reason) =
        match budgeted_scopes(&mut tx, tenant, caller, &root, limits, deadline).await? {
            Some((scopes, truncated)) => (scopes, truncated.then_some(TruncatedReason::Scopes)),
            None => (Vec::new(), Some(TruncatedReason::Time)),
        };

    'scopes: for scope in &scopes {
        let base = relative_base(scope, requested);
        let Some((lo, hi)) = narrowed_bounds(scope, &base, &literal) else {
            continue;
        };
        let mut scope_matches = 0;
        let mut after = lo;
        loop {
            if !limit_statement_time(&mut tx, deadline).await? {
                reason = Some(TruncatedReason::Time);
                break 'scopes;
            }
            let page: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(page_sql)
                .bind(tenant)
                .bind(basename)
                .bind(&after)
                .bind(&hi)
                .bind(root.readable.as_deref())
                .bind(SCAN_PAGE)
                .fetch_all(&mut *tx)
                .await;
            let Some(page) = within_budget(page)? else {
                reason = Some(TruncatedReason::Time);
                break 'scopes;
            };
            let Some(last) = page.last() else { break };
            after = last.clone();
            let full_page = page.len() as i64 == SCAN_PAGE;
            for physical in page {
                let relative = to_relative(&physical, scope, &base);
                if !matcher.is_match(&relative) {
                    continue;
                }
                // A virtual path past the length limit cannot be named.
                let Some(found) = requested.join_relative(&relative) else {
                    continue;
                };
                matches.push(found);
                scope_matches += 1;
            }
            // One more than the limit is enough to tell that the results were cut.
            if !full_page || scope_matches > limit {
                break;
            }
        }
    }
    tx.rollback().await?;

    matches.sort();
    matches.dedup();
    if matches.len() > limit {
        matches.truncate(limit);
        reason = reason.or(Some(TruncatedReason::Limit));
    }
    Ok(GlobResponse {
        paths: matches,
        complete: reason.is_none(),
        truncated_reason: reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn scope(physical: &str, virtual_path: &str) -> Scope {
        let physical = p(physical);
        let (lo, hi) = physical.descendant_bounds();
        Scope {
            physical,
            virtual_path: p(virtual_path),
            lo,
            hi,
        }
    }

    #[test]
    fn literal_prefix_stops_at_the_first_glob_segment() {
        assert_eq!(literal_prefix("x/**/*.md"), vec!["x"]);
        assert_eq!(literal_prefix("x/sub/*.md"), vec!["x", "sub"]);
        assert!(literal_prefix("**/d.md").is_empty());
        assert!(literal_prefix("*.md").is_empty());
        assert!(literal_prefix("a\\*/b.md").is_empty());
    }

    #[test]
    fn basename_only_takes_a_literal_name_under_double_star() {
        assert_eq!(basename_only("**/d.md"), Some("d.md"));
        assert_eq!(basename_only("**/*.md"), None);
        assert_eq!(basename_only("**/x/d.md"), None);
        assert_eq!(basename_only("x/**/d.md"), None);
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
    fn narrowed_bounds_follow_the_literal_prefix() {
        let literal = literal_prefix("x/**/*.md");
        let root_scope = scope("/kb", "/kb");
        assert_eq!(
            narrowed_bounds(&root_scope, "", &literal),
            Some(("/kb/x/".to_owned(), "/kb/x0".to_owned()))
        );
        // A scope at the literal prefix, or below it, is scanned whole.
        let at_prefix = scope("/t", "/kb/x");
        assert_eq!(
            narrowed_bounds(&at_prefix, "x", &literal),
            Some(("/t/".to_owned(), "/t0".to_owned()))
        );
        let below_prefix = scope("/t", "/kb/x/sub");
        assert_eq!(
            narrowed_bounds(&below_prefix, "x/sub", &literal),
            Some(("/t/".to_owned(), "/t0".to_owned()))
        );
        // A scope above the prefix is narrowed to the rest of it.
        let deep = literal_prefix("to-b/y/*.md");
        let above_prefix = scope("/b", "/kb/to-b");
        assert_eq!(
            narrowed_bounds(&above_prefix, "to-b", &deep),
            Some(("/b/y/".to_owned(), "/b/y0".to_owned()))
        );
        // A scope beside the prefix can't match.
        let beside = scope("/b", "/kb/to-b");
        assert_eq!(narrowed_bounds(&beside, "to-b", &literal), None);
        assert_eq!(
            narrowed_bounds(&beside, "to-b", &[]),
            Some(("/b/".to_owned(), "/b0".to_owned()))
        );
    }

    #[test]
    fn to_relative_prefixes_the_scope_base() {
        assert_eq!(to_relative("/x/c.md", &scope("/", "/"), ""), "x/c.md");
        assert_eq!(
            to_relative("/b/g.md", &scope("/b", "/a/to-b"), "to-b"),
            "to-b/g.md"
        );
    }
}
