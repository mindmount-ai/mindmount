use std::time::Instant;

use globset::GlobMatcher;
use mindmount_proto::api::{GlobRequest, GlobResponse, TruncatedReason};
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use super::{
    SearchRoot, SearchScope, budgeted_scopes, matcher, open_search_root, relative_base, to_relative,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::bounded;
use crate::error::AppResult;
use crate::store::budget::{BudgetOutcome, limit_statement_time, search_deadline, within_budget};
use crate::store::ids::TenantId;
use crate::store::sql_count;

/// Characters that make a glob segment non-literal (`\` escapes the next character).
const GLOB_CHARS: &[char] = &['*', '?', '[', '{', '\\'];
const SCAN_PAGE: usize = 1_000;

/// One page of a scope's files, in path order. `$2` is a basename (answered from the
/// `(tenant_id, name, path)` index) or `NULL` for every file in the range.
pub const BASENAME_PAGE_SQL: &str = "SELECT path FROM nodes
    WHERE tenant_id = $1 AND name = $2 AND path > $3 AND path < $4
      AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
    ORDER BY path LIMIT $6";
pub const RANGE_PAGE_SQL: &str = "SELECT path FROM nodes
    WHERE tenant_id = $1 AND $2::text IS NULL AND path > $3 AND path < $4
      AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
    ORDER BY path LIMIT $6";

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

/// scope can't contain matches.
fn narrowed_bounds(
    scope: &SearchScope,
    base: &str,
    literal: &[String],
) -> Option<(String, String)> {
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

/// What `glob` looks for in every scope.
struct GlobQuery<'a> {
    matcher: GlobMatcher,
    /// The pattern's leading literal folders, which narrow each scope's range.
    literal: Vec<String>,
    /// The name of a `**/<name>` pattern, answered from the basename index.
    basename: Option<&'a str>,
    page_sql: &'static str,
    limit: usize,
}

/// Adds one scope's matches to `matches`, page by page, stopping once the scope has given one
/// more than the limit (enough to tell that the results were cut). False when the time budget
/// ran out.
async fn glob_scope(
    conn: &mut PgConnection,
    root: &SearchRoot<'_>,
    scope: &SearchScope,
    query: &GlobQuery<'_>,
    deadline: Instant,
    matches: &mut Vec<FsPath>,
) -> AppResult<bool> {
    let requested = &root.resolved.requested;
    let base = relative_base(scope, requested);
    let Some((lo, hi)) = narrowed_bounds(scope, &base, &query.literal) else {
        return Ok(true);
    };
    let mut scope_matches = 0;
    let mut after = lo;
    loop {
        if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
            return Ok(false);
        }
        let page: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(query.page_sql)
            .bind(root.access.tenant)
            .bind(query.basename)
            .bind(&after)
            .bind(&hi)
            .bind(root.readable.sql_filter())
            .bind(sql_count(SCAN_PAGE))
            .fetch_all(&mut *conn)
            .await;
        let Some(page) = within_budget(page)? else {
            return Ok(false);
        };
        let Some(last) = page.last() else {
            return Ok(true);
        };
        after = last.clone();
        let full_page = page.len() == SCAN_PAGE;
        for physical in page {
            let relative = to_relative(&physical, scope, &base)?;
            if !query.matcher.is_match(&relative) {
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
        if !full_page || scope_matches > query.limit {
            return Ok(true);
        }
    }
}

/// Files under `request.path` (following readable `traverse` links) whose path relative to
/// it matches the pattern, as sorted virtual paths.
pub async fn glob(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    request: &GlobRequest,
) -> AppResult<GlobResponse> {
    let limits = &state.config.limits;
    let limit = bounded(
        request.limit,
        limits.search.glob_default,
        limits.search.glob_max,
    );
    let basename = basename_only(&request.pattern);
    let query = GlobQuery {
        matcher: matcher(&request.pattern)?,
        literal: literal_prefix(&request.pattern),
        basename,
        page_sql: if basename.is_some() {
            BASENAME_PAGE_SQL
        } else {
            RANGE_PAGE_SQL
        },
        limit,
    };
    let deadline = search_deadline(&limits.search);

    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut root = open_search_root(
        &mut tx,
        tenant,
        caller,
        &request.path,
        limits.links.max_link_hops,
    )
    .await?;
    let mut matches: Vec<FsPath> = Vec::new();
    let (scopes, mut reason) = match budgeted_scopes(&mut tx, &mut root, limits, deadline).await? {
        Some((scopes, truncated)) => (scopes, truncated.then_some(TruncatedReason::Scopes)),
        None => (Vec::new(), Some(TruncatedReason::Time)),
    };
    for scope in &scopes {
        if !glob_scope(&mut tx, &root, scope, &query, deadline, &mut matches).await? {
            reason = Some(TruncatedReason::Time);
            break;
        }
    }
    tx.rollback().await?;

    matches.sort();
    matches.dedup();
    if matches.len() > limit {
        matches.truncate(limit);
        reason = reason.or(Some(TruncatedReason::Limit));
    }
    Ok(GlobResponse::new(matches, reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::search::tests::scope;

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
}
