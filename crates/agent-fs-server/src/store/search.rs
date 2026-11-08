use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use agent_fs_proto::api::{
    GlobRequest, GlobResponse, GrepLine, GrepOutput, GrepRequest, TruncatedReason,
};
use agent_fs_proto::path::{FsPath, MAX_PATH_BYTES};
use agent_fs_proto::types::NodeKind;
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::literal::{ExtractKind, Extractor};
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Access, check_requested_path, paths_allow};
use super::budget::{
    BudgetOutcome, limit_statement_time, ran_out_of_time, search_deadline, within_budget,
};
use super::ndjson::line_bytes;
use super::node::{LinkTarget, stored_path};
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::{Limits, bounded};
use crate::error::{AppError, AppResult};

/// Characters that make a glob segment non-literal (`\` escapes the next character).
const GLOB_CHARS: &[char] = &['*', '?', '[', '{', '\\'];
const SCAN_PAGE: i64 = 1_000;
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
pub const BASENAME_PAGE_SQL: &str = "SELECT path FROM nodes
    WHERE tenant_id = $1 AND name = $2 AND path > $3 AND path < $4
      AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
    ORDER BY path LIMIT $6";
pub const RANGE_PAGE_SQL: &str = "SELECT path FROM nodes
    WHERE tenant_id = $1 AND $2::text IS NULL AND path > $3 AND path < $4
      AND kind = 'file' AND ($5::uuid[] IS NULL OR acl_node_id = ANY($5))
    ORDER BY path LIMIT $6";

/// A row of `SCOPES_SQL`: physical path, virtual path, bounds, and the link target's
/// carrier (`None` for the root).
type ScopeRow = (String, String, String, String, Option<Uuid>);

/// Opens the folder a search starts from, in the concealment order: the token's `paths` on
/// the requested path, the route (links on the way, `paths` on the physical path), then the
/// folder's visibility. Only then may a file there be reported as `not_a_directory`.
pub(crate) async fn open_search_root<'a>(
    conn: &mut PgConnection,
    tenant: Uuid,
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
        let obstruction = resolved.obstruction(file.acl_node_id, resolved.physical.clone());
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
        .bind(root.readable.as_deref())
        .bind(limits.search.search_link_depth)
        .bind(limits.search.search_max_scopes.saturating_add(1) as i64)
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
    target_carrier: Option<Uuid>,
    deadline: Instant,
) -> AppResult<ScopeVerdict> {
    if !paths_allow(root.access.caller, &[&scope.physical, &scope.virtual_path]) {
        return Ok(ScopeVerdict::Dropped);
    }
    // The root, which `open_search_root` already checked.
    let Some(carrier) = target_carrier else {
        return Ok(ScopeVerdict::Allowed);
    };
    if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
        return Ok(ScopeVerdict::OutOfTime);
    }
    let target = LinkTarget {
        path: scope.physical.clone(),
        carrier,
        kind: SCOPE_KIND,
    };
    match root.access.target_visible(conn, &target).await {
        Ok(true) => Ok(ScopeVerdict::Allowed),
        Ok(false) => Ok(ScopeVerdict::Dropped),
        Err(error) if ran_out_of_time(&error, deadline) => Ok(ScopeVerdict::OutOfTime),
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
    for (phys, virt, lo, hi, target_carrier) in rows {
        let physical = stored_path(&phys)?;
        // A virtual path past the length limit cannot be named, nor can anything under it.
        let Ok(virtual_path) = FsPath::parse(&virt) else {
            continue;
        };
        let scope = SearchScope {
            physical,
            virtual_path,
            lo,
            hi,
        };
        match scope_verdict(conn, root, &scope, target_carrier, deadline).await? {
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

/// `physical` (a path inside `scope`) relative to the search root.
fn to_relative(physical: &str, scope: &SearchScope, base: &str) -> String {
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
            .bind(root.readable.as_deref())
            .bind(SCAN_PAGE)
            .fetch_all(&mut *conn)
            .await;
        let Some(page) = within_budget(page)? else {
            return Ok(false);
        };
        let Some(last) = page.last() else {
            return Ok(true);
        };
        after = last.clone();
        let full_page = page.len() as i64 == SCAN_PAGE;
        for physical in page {
            let relative = to_relative(&physical, scope, &base);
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
    tenant: Uuid,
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

const MAX_PREFILTER_LITERALS: usize = 16;
const MIN_PREFILTER_LITERAL_BYTES: usize = 2;
/// Candidate files fetched per query. Each holds at most the tenant's inline text limit
/// (at most `max_inline_text_setting`, 1 MiB by default), which bounds a page's size.
const GREP_PAGE: i64 = 32;
/// The longest line `grep` returns. A longer line is cut and ends with `CUT_LINE_MARK`.
const MAX_GREP_LINE_BYTES: usize = 4 * 1024;
const CUT_LINE_MARK: &str = "…";
/// Room kept in the response budget for the summary line.
const SUMMARY_RESERVE_BYTES: usize = 256;
/// The `LIKE` escape character (Postgres' default).
const LIKE_ESCAPE: char = '\\';

/// One page of a scope's candidate files, in path order: blob files (`content` is `NULL`,
/// counted and never read) and inline files containing one of the `LIKE` patterns in `$5`
/// (`NULL`: no pre-filter).
///
/// Case-insensitive searches compare against `lower(… COLLATE "C")`, which folds ASCII
/// only, matching the ASCII-lowercased literals. `translate` first maps the Kelvin sign and
/// the long s, the only non-ASCII characters Rust's case folding turns into ASCII letters
/// (`k` and `s`). `LIKE ANY` evaluates the folded content once per row.
pub const GREP_PAGE_SQL: &str = r#"SELECT path, content FROM nodes
    WHERE tenant_id = $1 AND path > $2 AND path < $3 AND kind = 'file'
      AND ($4::uuid[] IS NULL OR acl_node_id = ANY($4))
      AND (content IS NULL OR $5::text[] IS NULL
           OR (CASE WHEN $6 THEN lower(translate(content, U&'\212A\017F', 'ks') COLLATE "C")
                    ELSE content COLLATE "C" END) LIKE ANY($5::text[]))
    ORDER BY path LIMIT $7"#;

/// Literals at least one of which every match contains, or `None` when no safe pre-filter
/// exists. Prefix and suffix sets are both tried, keeping the set whose shortest literal is
/// longest (it filters best). Case-insensitive literals are ASCII-lowercased; a non-ASCII
/// one disables the pre-filter, since SQL folds ASCII only. So does a literal with a NUL,
/// which Postgres text cannot hold (no stored text contains one either).
pub fn required_literals(pattern: &str, case_insensitive: bool) -> Option<Vec<String>> {
    let hir = ParserBuilder::new().build().parse(pattern).ok()?;
    [ExtractKind::Prefix, ExtractKind::Suffix]
        .into_iter()
        .filter_map(|kind| {
            let seq = Extractor::new().kind(kind).extract(&hir);
            let literals = seq.literals()?;
            if literals.is_empty() || literals.len() > MAX_PREFILTER_LITERALS {
                return None;
            }
            let mut unique = BTreeSet::new();
            for literal in literals {
                let text = std::str::from_utf8(literal.as_bytes()).ok()?;
                if text.len() < MIN_PREFILTER_LITERAL_BYTES
                    || text.contains('\0')
                    || (case_insensitive && !text.is_ascii())
                {
                    return None;
                }
                unique.insert(if case_insensitive {
                    text.to_ascii_lowercase()
                } else {
                    text.to_owned()
                });
            }
            Some(unique.into_iter().collect::<Vec<_>>())
        })
        .max_by_key(|set| set.iter().map(String::len).min().unwrap_or(0))
}

/// A `LIKE` pattern matching any text that contains `literal`.
fn contains_pattern(literal: &str) -> String {
    let mut pattern = String::with_capacity(literal.len() + 2);
    pattern.push('%');
    for c in literal.chars() {
        if matches!(c, '%' | '_' | LIKE_ESCAPE) {
            pattern.push(LIKE_ESCAPE);
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

fn build_regex(pattern: &str, case_insensitive: bool, size_limit: usize) -> AppResult<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .size_limit(size_limit)
        .build()
        .map_err(|e| AppError::invalid_request(format!("invalid regex: {e}")))
}

struct IncludeFilter {
    matcher: GlobMatcher,
    on_path: bool,
}

impl IncludeFilter {
    fn new(glob: &str) -> AppResult<Self> {
        Ok(Self {
            matcher: matcher(glob)?,
            on_path: glob.contains('/'),
        })
    }

    fn accepts(&self, relative: &str) -> bool {
        let target = if self.on_path {
            relative
        } else {
            relative.rsplit('/').next().unwrap_or(relative)
        };
        self.matcher.is_match(target)
    }
}

struct LineHit<'a> {
    line_number: u64,
    line: &'a str,
    context: bool,
}

impl<'a> LineHit<'a> {
    fn new(index: usize, line: &'a str, context: bool) -> Self {
        Self {
            line_number: index as u64 + 1,
            line,
            context,
        }
    }
}

struct FileHits<'a> {
    lines: Vec<LineHit<'a>>,
    /// The file matches on a line past `max_matches`.
    more_matches: bool,
}

/// The first `max_matches` matching lines, with up to `context` lines around them; context
/// lines are flagged and never repeated. Reading stops at the first match past
/// `max_matches`, and each line is matched once, so the work per file is linear.
fn line_hits<'a>(
    content: &'a str,
    regex: &Regex,
    context: usize,
    max_matches: usize,
) -> FileHits<'a> {
    let mut lines = Vec::new();
    let mut before: VecDeque<(usize, &str)> = VecDeque::with_capacity(context);
    let mut matched = 0;
    let mut after_left = 0;
    for (index, line) in content.lines().enumerate() {
        let is_match = regex.is_match(line);
        if is_match && matched == max_matches {
            return FileHits {
                lines,
                more_matches: true,
            };
        }
        if is_match {
            lines.extend(before.drain(..).map(|(i, l)| LineHit::new(i, l, true)));
            lines.push(LineHit::new(index, line, false));
            matched += 1;
            after_left = context;
        } else if after_left > 0 {
            lines.push(LineHit::new(index, line, true));
            after_left -= 1;
        } else if context > 0 {
            if before.len() == context {
                before.pop_front();
            }
            before.push_back((index, line));
        }
    }
    FileHits {
        lines,
        more_matches: false,
    }
}

/// `line`, cut at a character boundary to at most `MAX_GREP_LINE_BYTES` (plus the mark).
fn display_line(line: &str) -> String {
    if line.len() <= MAX_GREP_LINE_BYTES {
        return line.to_owned();
    }
    let mut end = MAX_GREP_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CUT_LINE_MARK}", &line[..end])
}

/// What to look for, and how to report it.
struct GrepQuery {
    regex: Regex,
    include: Option<IncludeFilter>,
    /// `LIKE` patterns for the SQL pre-filter; `None` reads every inline file.
    prefilter: Option<Vec<String>>,
    case_insensitive: bool,
    output: GrepOutput,
    context: usize,
    limit: usize,
    max_scan_bytes: u64,
}

/// The response being built, and why it stopped early.
struct GrepRun {
    lines: Vec<GrepLine>,
    hits: usize,
    response_bytes_left: usize,
    files_scanned: u64,
    skipped_blob_files: u64,
    bytes_scanned: u64,
    reason: Option<TruncatedReason>,
}

impl GrepRun {
    /// Adds `line` if it fits the response budget. False once it doesn't: the search stops.
    fn push(&mut self, line: GrepLine) -> AppResult<bool> {
        let cost = line_bytes(&line)?;
        if cost > self.response_bytes_left {
            return Ok(self.stop(TruncatedReason::Bytes));
        }
        self.response_bytes_left -= cost;
        self.lines.push(line);
        Ok(true)
    }

    /// Stops the search for `reason`. An earlier reason (`scopes`, found before the scan)
    /// is kept, as in `glob`.
    fn stop(&mut self, reason: TruncatedReason) -> bool {
        self.reason.get_or_insert(reason);
        false
    }

    fn finish(mut self) -> Vec<GrepLine> {
        self.lines.push(GrepLine::summary(
            self.reason,
            self.skipped_blob_files,
            self.files_scanned,
        ));
        self.lines
    }

    /// Appends this file's output. False once the search must stop: the limit is reached
    /// with matches left over, or the response budget is spent.
    fn emit_file(&mut self, query: &GrepQuery, path: &FsPath, content: &str) -> AppResult<bool> {
        match query.output {
            GrepOutput::Lines => {
                let remaining = query.limit - self.hits;
                let found = line_hits(content, &query.regex, query.context, remaining);
                for hit in found.lines {
                    let line = GrepLine::Match {
                        path: path.clone(),
                        line_number: hit.line_number,
                        line: display_line(hit.line),
                        context: hit.context,
                    };
                    if !self.push(line)? {
                        return Ok(false);
                    }
                    if !hit.context {
                        self.hits += 1;
                    }
                }
                if found.more_matches {
                    return Ok(self.stop(TruncatedReason::Limit));
                }
                Ok(true)
            }
            GrepOutput::Files | GrepOutput::Count => {
                let mut matching = content.lines().filter(|l| query.regex.is_match(l));
                let count = match query.output {
                    GrepOutput::Count => matching.count(),
                    _ => usize::from(matching.next().is_some()),
                };
                if count == 0 {
                    return Ok(true);
                }
                if self.hits == query.limit {
                    return Ok(self.stop(TruncatedReason::Limit));
                }
                self.hits += 1;
                let count = (query.output == GrepOutput::Count).then_some(count as u64);
                self.push(GrepLine::File {
                    path: path.clone(),
                    count,
                })
            }
        }
    }
}

/// Searches one scope's files, page by page. False once the search must stop.
async fn grep_scope(
    conn: &mut PgConnection,
    tenant: Uuid,
    root: &SearchRoot<'_>,
    scope: &SearchScope,
    query: &GrepQuery,
    deadline: Instant,
    run: &mut GrepRun,
) -> AppResult<bool> {
    let base = relative_base(scope, &root.resolved.requested);
    let mut after = scope.lo.clone();
    loop {
        if limit_statement_time(conn, deadline).await? == BudgetOutcome::Exceeded {
            return Ok(run.stop(TruncatedReason::Time));
        }
        let page: Result<Vec<(String, Option<String>)>, sqlx::Error> =
            sqlx::query_as(GREP_PAGE_SQL)
                .bind(tenant)
                .bind(&after)
                .bind(&scope.hi)
                .bind(root.readable.as_deref())
                .bind(query.prefilter.as_deref())
                .bind(query.case_insensitive)
                .bind(GREP_PAGE)
                .fetch_all(&mut *conn)
                .await;
        let Some(page) = within_budget(page)? else {
            return Ok(run.stop(TruncatedReason::Time));
        };
        let Some((last, _)) = page.last() else {
            return Ok(true);
        };
        after = last.clone();
        let full_page = page.len() as i64 == GREP_PAGE;
        for (physical, content) in page {
            let relative = to_relative(&physical, scope, &base);
            if query
                .include
                .as_ref()
                .is_some_and(|f| !f.accepts(&relative))
            {
                continue;
            }
            let Some(content) = content else {
                run.skipped_blob_files += 1;
                continue;
            };
            // A virtual path past the length limit cannot be named.
            let Some(shown) = root.resolved.requested.join_relative(&relative) else {
                continue;
            };
            run.files_scanned += 1;
            run.bytes_scanned += content.len() as u64;
            if query.prefilter.is_none() && run.bytes_scanned > query.max_scan_bytes {
                return Ok(run.stop(TruncatedReason::Bytes));
            }
            if !run.emit_file(query, &shown, &content)? {
                return Ok(false);
            }
        }
        if !full_page {
            return Ok(true);
        }
    }
}

/// Lines (or files) under `request.path`, following readable `traverse` links, that match
/// the pattern. Only inline files are read; the last line is always the summary.
pub async fn grep(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &GrepRequest,
) -> AppResult<Vec<GrepLine>> {
    let limits = &state.config.limits;
    let pattern = if request.fixed {
        regex::escape(&request.pattern)
    } else {
        request.pattern.clone()
    };
    let query = GrepQuery {
        regex: build_regex(
            &pattern,
            request.case_insensitive,
            limits.search.regex_size_limit,
        )?,
        include: request
            .include_glob
            .as_deref()
            .map(IncludeFilter::new)
            .transpose()?,
        prefilter: required_literals(&pattern, request.case_insensitive)
            .map(|literals| literals.iter().map(|l| contains_pattern(l)).collect()),
        case_insensitive: request.case_insensitive,
        output: request.output,
        context: request.context_lines.min(limits.search.grep_max_context) as usize,
        limit: bounded(
            request.limit,
            limits.search.grep_default,
            limits.search.grep_max,
        ),
        max_scan_bytes: limits.search.grep_max_scan_bytes,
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
    let (scopes, reason) = match budgeted_scopes(&mut tx, &mut root, limits, deadline).await? {
        Some((scopes, truncated)) => (scopes, truncated.then_some(TruncatedReason::Scopes)),
        None => (Vec::new(), Some(TruncatedReason::Time)),
    };
    let mut run = GrepRun {
        lines: Vec::new(),
        hits: 0,
        response_bytes_left: limits
            .batch
            .read_batch_max_bytes
            .saturating_sub(SUMMARY_RESERVE_BYTES),
        files_scanned: 0,
        skipped_blob_files: 0,
        bytes_scanned: 0,
        reason,
    };
    for scope in &scopes {
        if !grep_scope(&mut tx, tenant, &root, scope, &query, deadline, &mut run).await? {
            break;
        }
    }
    tx.rollback().await?;
    Ok(run.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn scope(physical: &str, virtual_path: &str) -> SearchScope {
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
    fn extracts_required_literals() {
        // Small classes are expanded: "error: 0" … "error: 9". All share the required prefix.
        let found = required_literals("error: [0-9]+", false).unwrap();
        assert!(
            !found.is_empty() && found.iter().all(|l| l.starts_with("error: ")),
            "{found:?}"
        );
        let either = required_literals("foo.*bar", false).unwrap();
        assert!(either == vec!["foo".to_string()] || either == vec!["bar".to_string()]);
        assert_eq!(required_literals("(alpha|beta)x", false).unwrap().len(), 2);
    }

    #[test]
    fn refuses_unsafe_prefilters() {
        assert!(required_literals(r"\d{4}", false).is_none());
        assert!(required_literals("a|bc", false).is_none(), "1-byte literal");
        assert!(
            required_literals("ab\\x00cd", false).is_none(),
            "Postgres text cannot hold a NUL"
        );
        assert!(
            required_literals("Ünïcode", true).is_none(),
            "non-ASCII with case folding"
        );
        assert_eq!(
            required_literals("Hello", true).unwrap(),
            vec!["hello".to_string()]
        );
    }

    /// `(pattern, case_insensitive, texts the regex matches)`. The prefilter is sound only if
    /// each such text contains one of the required literals.
    const PREFILTER_CASES: [(&str, bool, &[&str]); 5] = [
        (
            "error: [0-9]+",
            false,
            &["error: 0", "x error: 42 y", "error: 9999"],
        ),
        ("foo.*bar", false, &["foobar", "foo and bar", "xxfoo-bar!"]),
        ("(alpha|beta)x", false, &["alphax", "betax", "-betax-"]),
        ("Hello", true, &["hello", "HELLO world", "say HeLlO"]),
        ("needle", false, &["needle", "a needle in"]),
    ];

    #[test]
    fn every_text_the_regex_matches_contains_a_required_literal() {
        for (pattern, case_insensitive, texts) in PREFILTER_CASES {
            let literals = required_literals(pattern, case_insensitive)
                .unwrap_or_else(|| panic!("{pattern} has a prefilter"));
            let regex = RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .build()
                .unwrap();
            for text in texts {
                assert!(regex.is_match(text), "{pattern} matches {text:?}");
                let haystack = if case_insensitive {
                    text.to_ascii_lowercase()
                } else {
                    (*text).to_owned()
                };
                assert!(
                    literals
                        .iter()
                        .any(|literal| haystack.contains(literal.as_str())),
                    "{pattern}: {text:?} contains none of {literals:?}"
                );
            }
        }
    }

    #[test]
    fn line_hits_stops_once_enough_matches_are_found() {
        let regex = regex::Regex::new("a").unwrap();
        let content = "a\n".repeat(200_000);
        let found = line_hits(&content, &regex, 0, 2);
        assert_eq!(found.lines.len(), 2);
        assert!(found.more_matches);
        let all = line_hits("a\nb\na", &regex, 0, 2);
        assert_eq!(all.lines.len(), 2);
        assert!(!all.more_matches);
    }

    #[test]
    fn line_hits_flags_context_and_never_repeats_a_line() {
        let regex = regex::Regex::new("m").unwrap();
        let found = line_hits("a\nm1\nb\nm2\nc\nd", &regex, 1, 10);
        let numbered: Vec<(u64, bool)> = found
            .lines
            .iter()
            .map(|hit| (hit.line_number, hit.context))
            .collect();
        assert_eq!(
            numbered,
            vec![(1, true), (2, false), (3, true), (4, false), (5, true)]
        );
    }

    #[test]
    fn display_line_cuts_long_lines_at_a_char_boundary() {
        assert_eq!(display_line("short"), "short");
        let long = "é".repeat(MAX_GREP_LINE_BYTES);
        let cut = display_line(&long);
        assert!(cut.ends_with(CUT_LINE_MARK));
        assert!(cut.len() <= MAX_GREP_LINE_BYTES + CUT_LINE_MARK.len());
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
