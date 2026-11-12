use std::collections::HashMap;

use mindmount_proto::api::{
    ReadBatchItem, ReadBatchLine, ReadBatchRequest, ReadBatchSummary, ReadBatchTarget,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::NodeId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::PgConnection;

use crate::app::AppState;
use crate::auth::Caller;
use crate::config::Limits;
use crate::error::{AppError, AppResult, DbContext};
use crate::store::access::{Access, Need, Perm, check_requested_path};
use crate::store::budget::{
    BudgetOutcome, limit_statement_time, ran_out_of_time, search_deadline, within_budget,
};
use crate::store::files::TEXT_CONTENT_SQL;
use crate::store::ids::TenantId;
use crate::store::ndjson::line_bytes;
use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use crate::store::resolver::{FollowFinal, Resolved, resolve, resolve_each};
use crate::store::sql_count;

/// Files fetched per query while walking a prefix.
const PREFIX_PAGE: usize = 200;

struct ResponseBudget {
    remaining_bytes: usize,
    remaining_lines: usize,
    complete: bool,
    /// The walk stopped because the search time budget ran out.
    out_of_time: bool,
}

impl ResponseBudget {
    fn new(limits: &Limits, max_bytes: Option<usize>) -> Self {
        Self {
            remaining_bytes: max_bytes
                .unwrap_or(limits.batch.read_batch_max_bytes)
                .min(limits.batch.read_batch_max_bytes),
            remaining_lines: limits.batch.batch_max_paths,
            complete: true,
            out_of_time: false,
        }
    }

    /// Stops the walk at the search time budget; the response reports itself incomplete.
    fn run_out_of_time(&mut self) {
        self.stop();
        self.out_of_time = true;
    }

    /// Stops the batch: the response reports itself incomplete.
    fn stop(&mut self) {
        self.complete = false;
    }

    /// Charges `line` at its serialized size. False once it no longer fits, by bytes or by
    /// count; the batch then stops. Empty and blob files still cost their whole line, so a
    /// prefix over many of them cannot grow the response without bound.
    fn take(&mut self, line: &ReadBatchLine) -> AppResult<bool> {
        let cost = line_bytes(line)?;
        if cost > self.remaining_bytes || self.remaining_lines == 0 {
            self.stop();
            return Ok(false);
        }
        self.remaining_bytes -= cost;
        self.remaining_lines -= 1;
        Ok(true)
    }
}

/// Reads many files from one snapshot, by `paths` (each item answers for itself) or under a
/// `prefix`, followed by a summary line. The caller must hold `fs:read`.
pub async fn read_batch(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    request: &ReadBatchRequest,
) -> AppResult<Vec<ReadBatchLine>> {
    let target = request
        .target()
        .map_err(|error| AppError::invalid_request(error.to_string()))?;
    if matches!(target, ReadBatchTarget::Paths(_)) && pages_subtree(request) {
        return Err(AppError::invalid_request(
            "cursor and include_links_and_anchors need prefix mode",
        ));
    }
    let limits = &state.config.limits;
    let mut budget = ResponseBudget::new(limits, request.max_bytes);
    let mut lines = match target {
        ReadBatchTarget::Paths(paths) => {
            if paths.len() > limits.batch.batch_max_paths {
                return Err(AppError::too_large(format!(
                    "at most {} paths per read-batch",
                    limits.batch.batch_max_paths
                )));
            }
            read_paths(
                state,
                tenant,
                caller,
                paths,
                request.inline_max_bytes,
                &mut budget,
            )
            .await?
        }
        ReadBatchTarget::Prefix(prefix) => {
            read_prefix(state, tenant, caller, request, prefix, &mut budget).await?
        }
    };
    // A walk that ran out of time before returning anything has no cursor to offer; the
    // reader retries instead of taking an empty answer for the end of the folder.
    if budget.out_of_time && last_item_path(&lines).is_none() {
        return Err(AppError::unavailable(
            "the read exceeded its time budget before returning anything; retry",
        ));
    }
    let next_cursor = match (target, budget.complete) {
        (ReadBatchTarget::Prefix(_), false) => match last_item_path(&lines) {
            Some(path) => Some(path),
            // A page that holds nothing cannot move the walk on. Readers from before paging
            // keep their empty, incomplete answer.
            None if pages_subtree(request) => {
                return Err(AppError::too_large(
                    "max_bytes is too small for the next entry",
                ));
            }
            None => None,
        },
        (ReadBatchTarget::Prefix(_), true) | (ReadBatchTarget::Paths(_), _) => None,
    };
    lines.push(ReadBatchLine::Summary(ReadBatchSummary {
        complete: budget.complete,
        next_cursor,
    }));
    Ok(lines)
}

/// Whether the request uses the resumable subtree read: a cursor, or links and anchors.
fn pages_subtree(request: &ReadBatchRequest) -> bool {
    request.cursor.is_some() || request.include_links_and_anchors
}

fn last_item_path(lines: &[ReadBatchLine]) -> Option<String> {
    lines.iter().rev().find_map(|line| match line {
        ReadBatchLine::Item(item) => Some(item.path.as_str().to_owned()),
        ReadBatchLine::Summary(_) => None,
    })
}

/// Whether inline content of `bytes` goes into the line under the request's cap.
fn inline_fits(bytes: usize, inline_max: Option<u64>) -> bool {
    inline_max.is_none_or(|max| bytes as u64 <= max)
}

fn failed_item(path: &FsPath, code: ErrorCode) -> ReadBatchLine {
    ReadBatchLine::Item(Box::new(ReadBatchItem {
        path: path.clone(),
        meta: None,
        content: None,
        error: Some(code),
    }))
}

/// The code an item reports for `error`. Item errors travel inside a 200 body, out of the
/// concealment middleware's reach, so an obstruction is decided here by the same rule. A
/// server error fails the whole batch.
async fn item_error_code(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    error: AppError,
) -> AppResult<ErrorCode> {
    if error.is_system_failure() {
        return Err(error);
    }
    let Some(obstruction) = &error.obstruction else {
        return Ok(error.code);
    };
    Ok(access
        .obstruction_answer(conn, obstruction)
        .await?
        .map_or(error.code, |answer| answer.code))
}

/// One requested path's outcome once the token's paths cover it: a resolution error, or
/// the route and the file itself, each answered as the single-file read would.
async fn read_item(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    resolved: AppResult<Resolved>,
) -> AppResult<Result<(NodeRow, Perm), ErrorCode>> {
    match readable_file(conn, access, resolved).await {
        Ok(file) => Ok(Ok(file)),
        Err(error) => Ok(Err(item_error_code(conn, access, error).await?)),
    }
}

/// The file at `resolved` with the caller's permission on it, as the single-file read checks
/// it.
async fn readable_file(
    conn: &mut PgConnection,
    access: &mut Access<'_>,
    resolved: AppResult<Resolved>,
) -> AppResult<(NodeRow, Perm)> {
    let resolved = resolved?;
    let (file, perm) = access
        .check_existing_file(conn, &resolved, Need::Read)
        .await?;
    Ok((file.clone(), perm))
}

/// Byte lengths of the text contents in Postgres among `ids` (`TEXT_CONTENT_SQL`); a file
/// whose content is not text in Postgres has none.
async fn inline_lengths(
    conn: &mut PgConnection,
    tenant: TenantId,
    ids: &[NodeId],
) -> AppResult<HashMap<NodeId, usize>> {
    let rows: Vec<(NodeId, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT n.id, octet_length({TEXT_CONTENT_SQL}) FROM nodes n
         WHERE n.tenant_id = $1 AND n.id = ANY($2) AND {TEXT_CONTENT_SQL} IS NOT NULL"
    )))
    .bind(tenant)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await
    .db("inline_lengths")?;
    Ok(rows
        .into_iter()
        .map(|(id, length)| (id, usize::try_from(length).unwrap_or(0)))
        .collect())
}

/// The text contents in Postgres among `ids` (`TEXT_CONTENT_SQL`).
async fn inline_contents(
    conn: &mut PgConnection,
    tenant: TenantId,
    ids: &[NodeId],
) -> AppResult<HashMap<NodeId, String>> {
    let rows: Vec<(NodeId, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT n.id, {TEXT_CONTENT_SQL} FROM nodes n
         WHERE n.tenant_id = $1 AND n.id = ANY($2) AND {TEXT_CONTENT_SQL} IS NOT NULL"
    )))
    .bind(tenant)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await
    .db("inline_contents")?;
    Ok(rows.into_iter().collect())
}

/// A line the batch would emit next, before its content is fetched.
enum Candidate<'a> {
    Failed(FsPath, ErrorCode),
    Entry {
        shown: FsPath,
        node: &'a NodeRow,
        perm: Perm,
        /// Byte length of the content; `None` for a file whose content is not text in
        /// Postgres.
        text_length: Option<usize>,
    },
}

impl Candidate<'_> {
    /// No line is shorter than its raw path and content: JSON only adds framing and escapes.
    fn min_bytes(&self) -> usize {
        match self {
            Self::Failed(path, _) => path.as_str().len(),
            Self::Entry {
                shown, text_length, ..
            } => shown.as_str().len() + text_length.unwrap_or(0),
        }
    }

    fn inline_id(&self) -> Option<NodeId> {
        match self {
            Self::Entry {
                node,
                text_length: Some(_),
                ..
            } => Some(node.id),
            Self::Entry {
                text_length: None, ..
            }
            | Self::Failed(..) => None,
        }
    }

    fn into_line(self, contents: &mut HashMap<NodeId, String>) -> ReadBatchLine {
        match self {
            Self::Failed(path, code) => failed_item(&path, code),
            Self::Entry {
                shown, node, perm, ..
            } => ReadBatchLine::Item(Box::new(ReadBatchItem {
                meta: Some(node.to_entry(&shown, perm)),
                path: shown,
                content: contents.remove(&node.id),
                error: None,
            })),
        }
    }
}

/// The lines for `candidates`, in order, while each fits the budget at its serialized size.
/// Content is fetched, in one query, only for the candidates whose raw size still fits: the
/// lines past them cannot fit either.
async fn fill_lines(
    conn: &mut PgConnection,
    tenant: TenantId,
    candidates: Vec<Candidate<'_>>,
    budget: &mut ResponseBudget,
) -> AppResult<Vec<ReadBatchLine>> {
    let mut room = budget.remaining_bytes;
    let fitting = candidates
        .iter()
        .take_while(|candidate| match room.checked_sub(candidate.min_bytes()) {
            Some(left) => {
                room = left;
                true
            }
            None => false,
        })
        .count();
    let ids: Vec<NodeId> = candidates[..fitting]
        .iter()
        .filter_map(Candidate::inline_id)
        .collect();
    let mut contents = inline_contents(conn, tenant, &ids).await?;

    let total = candidates.len();
    let mut lines = Vec::with_capacity(fitting);
    for candidate in candidates.into_iter().take(fitting) {
        let line = candidate.into_line(&mut contents);
        if !budget.take(&line)? {
            return Ok(lines);
        }
        lines.push(line);
    }
    if fitting < total {
        budget.stop();
    }
    Ok(lines)
}

async fn read_paths(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    paths: &[FsPath],
    inline_max: Option<u64>,
    budget: &mut ResponseBudget,
) -> AppResult<Vec<ReadBatchLine>> {
    // The token's paths are checked before anything is resolved, so nothing stored on the
    // way can change an item's answer; only the allowed items are resolved.
    let allowed: Vec<Result<(), ErrorCode>> = paths
        .iter()
        .map(|path| check_requested_path(caller, path).map_err(|error| error.code))
        .collect();
    let to_resolve: Vec<FsPath> = paths
        .iter()
        .zip(&allowed)
        .filter(|(_, allowed)| allowed.is_ok())
        .map(|(path, _)| path.clone())
        .collect();
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let mut resolved = resolve_each(
        &mut tx,
        tenant,
        &to_resolve,
        state.config.limits.links.max_link_hops,
    )
    .await?
    .into_iter();
    let mut access = Access::new(tenant, caller);
    let mut outcomes = Vec::with_capacity(paths.len());
    for allowed in allowed {
        let outcome = match allowed {
            Err(code) => Err(code),
            Ok(()) => {
                let item = resolved
                    .next()
                    .ok_or_else(|| AppError::internal("no resolution for an allowed path"))?;
                read_item(&mut tx, &mut access, item).await?
            }
        };
        outcomes.push(outcome);
    }
    let file_ids: Vec<NodeId> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().map(|(node, _)| node.id))
        .collect();
    let lengths = inline_lengths(&mut tx, tenant, &file_ids).await?;

    let candidates = paths
        .iter()
        .zip(&outcomes)
        .map(|(path, outcome)| match outcome {
            Err(code) => Candidate::Failed(path.clone(), *code),
            Ok((node, perm)) => Candidate::Entry {
                shown: path.clone(),
                node,
                perm: *perm,
                text_length: lengths
                    .get(&node.id)
                    .copied()
                    .filter(|bytes| inline_fits(*bytes, inline_max)),
            },
        })
        .collect();
    let lines = fill_lines(&mut tx, tenant, candidates, budget).await?;
    tx.commit().await?;
    Ok(lines)
}

#[derive(sqlx::FromRow)]
struct PrefixRow {
    #[sqlx(flatten)]
    node: NodeRow,
    /// Byte length of the content; `None` for a file whose content is not text in Postgres
    /// and for other nodes.
    text_length: Option<i32>,
}

/// The node kinds a prefix walk returns: files, or with `include_links_and_anchors` also
/// links and anchors.
const FILE_KINDS: [NodeKind; 1] = [NodeKind::File];
const ALL_KINDS: [NodeKind; 3] = [NodeKind::File, NodeKind::Link, NodeKind::Dir];

/// The physical path a prefix walk continues after: the cursor, which must be a path below
/// the requested `prefix`, moved onto the prefix's `physical` path.
fn walk_start(cursor: Option<&str>, prefix: &FsPath, physical: &FsPath) -> AppResult<String> {
    let Some(raw) = cursor else {
        return Ok(physical.descendant_bounds().0);
    };
    let cursor = FsPath::parse(raw).map_err(AppError::invalid_path)?;
    if cursor == *prefix || !cursor.is_same_or_descendant_of(prefix) {
        return Err(AppError::invalid_request(
            "cursor must be a path under the prefix",
        ));
    }
    Ok(cursor.rebase(prefix, physical).as_str().to_owned())
}

/// Readable files under `prefix` in byte order, shown under the requested prefix, from after
/// the request's `cursor`; with `include_links_and_anchors`, also the links whose target is
/// visible and the readable anchors. Links below the prefix are not followed; those on the
/// way to it must be readable.
async fn read_prefix(
    state: &AppState,
    tenant: TenantId,
    caller: &Caller,
    request: &ReadBatchRequest,
    prefix: &FsPath,
    budget: &mut ResponseBudget,
) -> AppResult<Vec<ReadBatchLine>> {
    check_requested_path(caller, prefix)?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(
        &mut tx,
        tenant,
        prefix,
        FollowFinal::Yes,
        state.config.limits.links.max_link_hops,
    )
    .await?;
    let mut access = Access::new(tenant, caller);
    access.check_route(&mut tx, &resolved).await?;
    let mut after = walk_start(request.cursor.as_deref(), prefix, &resolved.physical)?;
    let (_, upper) = resolved.physical.descendant_bounds();
    let kinds: &[NodeKind] = if request.include_links_and_anchors {
        &ALL_KINDS
    } else {
        &FILE_KINDS
    };
    let readable = access.readable(&mut tx).await?;
    let deadline = search_deadline(&state.config.limits.search);
    let mut lines = Vec::new();
    loop {
        if limit_statement_time(&mut tx, deadline).await? == BudgetOutcome::Exceeded {
            budget.run_out_of_time();
            break;
        }
        let page = sqlx::query_as::<_, PrefixRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {NODE_COLUMNS},
                    octet_length({TEXT_CONTENT_SQL}) AS text_length
             FROM {NODE_FROM}
             WHERE n.tenant_id = $1 AND n.path > $2 AND n.path < $3 AND n.kind = ANY($6)
               AND ($4::uuid[] IS NULL OR n.acl_node_id = ANY($4))
             ORDER BY n.path LIMIT $5"
        )))
        .bind(tenant)
        .bind(&after)
        .bind(&upper)
        .bind(readable.sql_filter())
        .bind(sql_count(PREFIX_PAGE))
        .bind(kinds)
        .fetch_all(&mut *tx)
        .await;
        let Some(page) = within_budget(page)? else {
            budget.run_out_of_time();
            break;
        };
        let Some(last) = page.last() else { break };
        // Rows left out below (hidden links) still advance the walk; only a short page ends it.
        after = last.node.path.as_str().to_owned();
        let full_page = page.len() == PREFIX_PAGE;

        let page_lines = prefix_page_lines(
            &mut tx,
            tenant,
            &mut access,
            request,
            (&resolved.physical, prefix),
            &page,
            budget,
        )
        .await;
        match page_lines {
            Ok(page_lines) => lines.extend(page_lines),
            Err(error) if ran_out_of_time(&error) => {
                budget.run_out_of_time();
                break;
            }
            Err(error) => return Err(error),
        }
        if !budget.complete || !full_page {
            break;
        }
    }
    // After a statement timeout the transaction is aborted; a read has nothing to commit.
    tx.rollback().await?;
    Ok(lines)
}

/// The lines for one page of a prefix walk, in order, while they fit the budget.
/// `(physical, prefix)` is the walked physical path and the prefix it is shown under.
async fn prefix_page_lines(
    conn: &mut PgConnection,
    tenant: TenantId,
    access: &mut Access<'_>,
    request: &ReadBatchRequest,
    (physical, prefix): (&FsPath, &FsPath),
    page: &[PrefixRow],
    budget: &mut ResponseBudget,
) -> AppResult<Vec<ReadBatchLine>> {
    let mut candidates = Vec::with_capacity(page.len());
    for row in page {
        // The walk returns only readable files and anchors; a link also needs its target.
        if !access.can_see_target(conn, &row.node).await? {
            continue;
        }
        // A path too long to parse is left out, as in `tree`; the walk advances by the
        // physical path, so nothing after it is skipped.
        let Ok(shown) = row.node.path.try_rebase(physical, prefix) else {
            continue;
        };
        let perm = access.perm(conn, row.node.carrier_id).await?;
        candidates.push(Candidate::Entry {
            shown,
            node: &row.node,
            perm,
            text_length: row
                .text_length
                .map(|bytes| usize::try_from(bytes).unwrap_or(0))
                .filter(|bytes| inline_fits(*bytes, request.inline_max_bytes)),
        });
    }
    fill_lines(conn, tenant, candidates, budget).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn walk_start_moves_the_cursor_onto_the_physical_prefix() {
        let (prefix, physical) = (p("/link"), p("/target"));
        assert_eq!(walk_start(None, &prefix, &physical).unwrap(), "/target/");
        assert_eq!(
            walk_start(Some("/link/b/c.md"), &prefix, &physical).unwrap(),
            "/target/b/c.md"
        );
    }

    #[test]
    fn walk_start_refuses_a_cursor_that_is_not_below_the_prefix() {
        let (prefix, physical) = (p("/link"), p("/target"));
        for (cursor, code) in [
            ("/link", ErrorCode::InvalidRequest),
            ("/other/x", ErrorCode::InvalidRequest),
            ("/linked/x", ErrorCode::InvalidRequest),
            ("no-leading-slash", ErrorCode::InvalidPath),
        ] {
            let error = walk_start(Some(cursor), &prefix, &physical).unwrap_err();
            assert_eq!(error.code, code, "{cursor}");
        }
    }
}
