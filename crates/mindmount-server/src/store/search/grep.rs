use std::collections::{BTreeSet, VecDeque};
use std::time::Instant;

use globset::GlobMatcher;
use mindmount_proto::api::{GrepLine, GrepOutput, GrepRequest, TruncatedReason};
use mindmount_proto::path::FsPath;
use regex::{Regex, RegexBuilder};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::literal::{ExtractKind, Extractor};
use sqlx::PgConnection;

use super::{
    SearchRoot, SearchScope, budgeted_scopes, matcher, open_search_root, relative_base, to_relative,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::config::bounded;
use crate::error::{AppError, AppResult};
use crate::store::budget::{BudgetOutcome, limit_statement_time, search_deadline, within_budget};
use crate::store::ids::TenantId;
use crate::store::ndjson::line_bytes;
use crate::store::sql_count;

const MAX_PREFILTER_LITERALS: usize = 16;
const MIN_PREFILTER_LITERAL_BYTES: usize = 2;
/// Candidate files fetched per query. Each holds at most the tenant's inline limit
/// (`inline_max_bytes`, at most `max_inline_setting`, 1 MiB by default), which bounds a
/// page's size.
const GREP_PAGE: usize = 32;
/// The longest line `grep` returns. A longer line is cut and ends with `CUT_LINE_MARK`.
const MAX_GREP_LINE_BYTES: usize = 4 * 1024;
const CUT_LINE_MARK: &str = "…";
/// Room kept in the response budget for the summary line.
const SUMMARY_RESERVE_BYTES: usize = 256;
/// The `LIKE` escape character (Postgres' default).
const LIKE_ESCAPE: char = '\\';

/// The text grep can search for a file of `nodes n`: its content when the upload rule
/// found it to be text, else `NULL` (binary content, or content in S3), which grep counts
/// in the summary and never reads. `convert_from` cannot fail: only the upload rule sets
/// the flag, after checking the bytes. Text extracted from documents later plugs in here.
macro_rules! searchable_text_sql {
    () => {
        "CASE WHEN n.content_is_text THEN convert_from(n.content, 'UTF8') END"
    };
}
/// The fragment as a `const`, for naming it elsewhere. `GREP_PAGE_SQL` is built from the same
/// `searchable_text_sql!` macro (`concat!` needs a literal, so it cannot use this const).
pub const SEARCHABLE_TEXT_SQL: &str = searchable_text_sql!();

/// A row of `GREP_PAGE_SQL`; `text` is `NULL` for a file with no searchable text.
#[derive(sqlx::FromRow)]
struct GrepRow {
    path: String,
    text: Option<String>,
}

/// One page of a scope's candidate files, in path order: files with no searchable text
/// (`text` is `NULL`, counted and never read) and files whose text contains one of the
/// `LIKE` patterns in `$5` (`NULL`: no pre-filter).
///
/// The searchable text is computed once per row in a `LATERAL` subquery; its `OFFSET 0`
/// keeps the planner from pulling the subquery up and decompressing the content again for
/// the filter and the select list (the same fence the scope scan uses).
///
/// Case-insensitive searches compare against `lower(… COLLATE "C")`, which folds ASCII
/// only, matching the ASCII-lowercased literals. `translate` first maps the Kelvin sign and
/// the long s, the only non-ASCII characters Rust's case folding turns into ASCII letters
/// (`k` and `s`). `LIKE ANY` evaluates the folded text once per row.
pub const GREP_PAGE_SQL: &str = concat!(
    r#"SELECT n.path, s.text
    FROM nodes n CROSS JOIN LATERAL (SELECT "#,
    searchable_text_sql!(),
    r#" AS text OFFSET 0) s
    WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3 AND n.kind = 'file'
      AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
      AND (s.text IS NULL OR $5::text[] IS NULL
           OR (CASE WHEN $6 THEN lower(translate(s.text, U&'\212A\017F', 'ks') COLLATE "C")
                    ELSE s.text COLLATE "C" END) LIKE ANY($5::text[]))
    ORDER BY n.path LIMIT $7"#
);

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
    skipped_files: u64,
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
            self.skipped_files,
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
            GrepOutput::Files => {
                if !content.lines().any(|line| query.regex.is_match(line)) {
                    return Ok(true);
                }
                self.record_file_hit(query, path, None)
            }
            GrepOutput::Count => {
                let count = content
                    .lines()
                    .filter(|line| query.regex.is_match(line))
                    .count();
                if count == 0 {
                    return Ok(true);
                }
                self.record_file_hit(query, path, Some(count as u64))
            }
        }
    }

    /// Adds `path` as a matching file. False once the limit is reached with matches left
    /// over, or the response budget is spent.
    fn record_file_hit(
        &mut self,
        query: &GrepQuery,
        path: &FsPath,
        count: Option<u64>,
    ) -> AppResult<bool> {
        if self.hits == query.limit {
            return Ok(self.stop(TruncatedReason::Limit));
        }
        self.hits += 1;
        self.push(GrepLine::File {
            path: path.clone(),
            count,
        })
    }
}

/// Searches one scope's files, page by page. False once the search must stop.
async fn grep_scope(
    conn: &mut PgConnection,
    tenant: TenantId,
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
        let page: Result<Vec<GrepRow>, sqlx::Error> = sqlx::query_as(GREP_PAGE_SQL)
            .bind(tenant)
            .bind(&after)
            .bind(&scope.hi)
            .bind(root.readable.sql_filter())
            .bind(query.prefilter.as_deref())
            .bind(query.case_insensitive)
            .bind(sql_count(GREP_PAGE))
            .fetch_all(&mut *conn)
            .await;
        let Some(page) = within_budget(page)? else {
            return Ok(run.stop(TruncatedReason::Time));
        };
        let Some(last) = page.last() else {
            return Ok(true);
        };
        after = last.path.clone();
        let full_page = page.len() == GREP_PAGE;
        for GrepRow {
            path: physical,
            text,
        } in page
        {
            let relative = to_relative(&physical, scope, &base)?;
            if query
                .include
                .as_ref()
                .is_some_and(|f| !f.accepts(&relative))
            {
                continue;
            }
            let Some(text) = text else {
                run.skipped_files += 1;
                continue;
            };
            // A virtual path past the length limit cannot be named.
            let Some(shown) = root.resolved.requested.join_relative(&relative) else {
                continue;
            };
            run.files_scanned += 1;
            run.bytes_scanned += text.len() as u64;
            if query.prefilter.is_none() && run.bytes_scanned > query.max_scan_bytes {
                return Ok(run.stop(TruncatedReason::Bytes));
            }
            if !run.emit_file(query, &shown, &text)? {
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
    tenant: TenantId,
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
        skipped_files: 0,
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
}
