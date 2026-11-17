//! One tenant's lines (spec Design §3, check task steps 3, 5 and 6; decisions 2, 6 and 13).
//! Everything here runs inside the check's transaction under the tenant's row-level
//! security: the carrier filter reads the token's readable carriers, and each line's content
//! is what the stat code answers for the token, never a second rule written for the feed.

use std::collections::{HashMap, HashSet};

use mindmount_proto::feed::Line;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use sqlx::PgConnection;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::feed::check::carrier_statements;
use crate::feed::hub::{ConnectionId, Hub};
use crate::feed::matching::{Candidate, Side, TenantMatches};
use crate::store::access::{Readable, paths_allow, readable_carrier_ids};
use crate::store::ids::TenantId;
use crate::store::stat::stat_many;
use crate::telemetry;

/// More `entry` and `gone` lines than this for one folder in one check become one `relist`
/// (decision 13): one listing costs the mount less than hundreds of line updates.
pub const COLLAPSE_ABOVE: usize = 100;

/// Each connection's lines, in order: endings, then relists, then entries and gones in row
/// order.
pub type ConnectionLines = HashMap<ConnectionId, Vec<Line>>;

/// The lines `matches` give each of the tenant's connections in `hub`. Lines are built once
/// per caller, the whole caller (principal, groups, scopes and token paths), and copied to
/// each of its connections: ten mounts of one agent cost one stat, and an admin token's
/// answer never reaches another token of the same principal.
///
/// The tenant must be set on `conn` already.
pub async fn tenant_lines(
    state: &AppState,
    conn: &mut PgConnection,
    hub: &Hub,
    tenant: TenantId,
    matches: &TenantMatches,
) -> AppResult<ConnectionLines> {
    let mut lines = ConnectionLines::new();
    for (connection, folder, reason) in &matches.endings {
        lines.entry(*connection).or_default().push(Line::Ended {
            folder: folder.clone(),
            reason: *reason,
        });
    }
    for group in caller_groups(hub, tenant, matches) {
        let built = group_lines(state, conn, hub, tenant, &group, matches).await?;
        for line in built {
            let folder = line_folder(&line);
            for connection in hub.subscribers(tenant, &folder) {
                if group.conns.contains(connection) {
                    lines.entry(*connection).or_default().push(line.clone());
                }
            }
        }
    }
    Ok(lines)
}

/// The connections of one caller that subscribe a folder `matches` names.
struct CallerGroup<'h> {
    caller: &'h Caller,
    conns: HashSet<ConnectionId>,
}

fn caller_groups<'h>(
    hub: &'h Hub,
    tenant: TenantId,
    matches: &TenantMatches,
) -> Vec<CallerGroup<'h>> {
    let folders: HashSet<&FsPath> = matches
        .relists
        .iter()
        .chain(matches.candidates.iter().map(|candidate| &candidate.folder))
        .collect();
    let mut groups: HashMap<&Caller, HashSet<ConnectionId>> = HashMap::new();
    for folder in folders {
        for connection in hub.subscribers(tenant, folder) {
            groups
                .entry(hub.caller(*connection))
                .or_default()
                .insert(*connection);
        }
    }
    groups
        .into_iter()
        .map(|(caller, conns)| CallerGroup { caller, conns })
        .collect()
}

/// One caller's lines: relists of the folders its stat shows, then an `entry` or `gone` for
/// each candidate that passes the carrier and token-path filter, collapsed per folder.
async fn group_lines(
    state: &AppState,
    conn: &mut PgConnection,
    hub: &Hub,
    tenant: TenantId,
    group: &CallerGroup<'_>,
    matches: &TenantMatches,
) -> AppResult<Vec<Line>> {
    let in_group = |folder: &FsPath| {
        hub.subscribers(tenant, folder)
            .iter()
            .any(|connection| group.conns.contains(connection))
    };
    let relists: Vec<&FsPath> = matches.relists.iter().filter(|f| in_group(f)).collect();
    let candidates: Vec<&Candidate> = matches
        .candidates
        .iter()
        .filter(|candidate| in_group(&candidate.folder))
        .collect();
    let passed = passing_candidates(conn, tenant, group.caller, &candidates).await?;

    let mut asked: Vec<FsPath> = Vec::new();
    let mut seen: HashSet<&FsPath> = HashSet::new();
    for path in relists
        .iter()
        .copied()
        .chain(passed.iter().map(|c| &c.path))
    {
        if seen.insert(path) {
            asked.push(path.clone());
        }
    }
    let shown = visible_entries(state, conn, tenant, group.caller, &asked).await?;

    let mut lines: Vec<Line> = relists
        .into_iter()
        .filter(|folder| shown.get(*folder).is_some_and(Option::is_some))
        .map(|folder| Line::Relist {
            folder: folder.clone(),
        })
        .collect();
    for candidate in passed {
        let path = candidate.path.clone();
        lines.push(match shown.get(&candidate.path).cloned().flatten() {
            Some(meta) => Line::Entry { path, meta },
            None => Line::Gone { path },
        });
    }
    Ok(collapse(lines, COLLAPSE_ABOVE))
}

/// The candidates the caller may hear about, once per (folder, path): a path passes when any
/// of its rows passes. The readable carriers are read here, once per caller and check, so an
/// `acl` row needs no extra step.
async fn passing_candidates<'c>(
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    candidates: &[&'c Candidate],
) -> AppResult<Vec<&'c Candidate>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    telemetry::count_feed_statements(carrier_statements(caller));
    let readable = readable_carrier_ids(conn, tenant, caller).await?;
    let mut seen: HashSet<(&FsPath, &FsPath)> = HashSet::new();
    Ok(candidates
        .iter()
        .copied()
        .filter(|candidate| paths_allow(caller, &[&candidate.path]))
        .filter(|candidate| carriers_pass(&readable, candidate))
        .filter(|candidate| seen.insert((&candidate.folder, &candidate.path)))
        .collect())
}

/// The `GET /v1/changes` rule (`store/history.rs`): the new path when the row's carrier and
/// the node's current carrier (while it exists) are readable, the old path when the row's old
/// carrier is.
fn carriers_pass(readable: &Readable, candidate: &Candidate) -> bool {
    let row = candidate.row;
    match candidate.side {
        Side::New => {
            readable.allows(row.carrier)
                && row
                    .current_carrier
                    .is_none_or(|current| readable.allows(current))
        }
        Side::Old => row.old_carrier.is_some_and(|old| readable.allows(old)),
    }
}

/// What the stat answers the caller for each path: the entry, or `None` where it answers an
/// error about the path (not found, a file on the way). A failure of the database fails the
/// check.
async fn visible_entries(
    state: &AppState,
    conn: &mut PgConnection,
    tenant: TenantId,
    caller: &Caller,
    paths: &[FsPath],
) -> AppResult<HashMap<FsPath, Option<EntryMeta>>> {
    // One statement for paths with no link on their chain; a path through a link counts as one.
    telemetry::count_feed_statements(usize::from(!paths.is_empty()));
    let answers = stat_many(state, conn, tenant, caller, paths).await?;
    let mut shown = HashMap::with_capacity(answers.len());
    for (path, answer) in answers {
        let entry = match answer {
            Ok(meta) => Some(meta),
            Err(error) if error.status().is_client_error() => None,
            Err(error) => return Err(error),
        };
        shown.insert(path, entry);
    }
    Ok(shown)
}

/// The subscribed folder a line is for: an entry's or gone's parent, a relist's or an
/// ending's own folder.
fn line_folder(line: &Line) -> FsPath {
    match line {
        Line::Entry { path, .. } | Line::Gone { path } => {
            path.parent().unwrap_or_else(FsPath::root)
        }
        Line::Relist { folder } | Line::Ended { folder, .. } => folder.clone(),
    }
}

/// The folder of an `entry` or `gone` line; `None` for the other kinds, which never collapse.
fn content_folder(line: &Line) -> Option<FsPath> {
    match line {
        Line::Entry { path, .. } | Line::Gone { path } => path.parent(),
        Line::Relist { .. } | Line::Ended { .. } => None,
    }
}

/// Replaces the `entry` and `gone` lines of each folder that has more than `limit` of them by
/// one `relist` of the folder, where its first such line was; a folder that has a `relist`
/// already keeps only that one. Other lines stay in place.
pub fn collapse(lines: Vec<Line>, limit: usize) -> Vec<Line> {
    let mut counts: HashMap<FsPath, usize> = HashMap::new();
    let mut relisted: HashSet<FsPath> = HashSet::new();
    for line in &lines {
        if let Line::Relist { folder } = line {
            relisted.insert(folder.clone());
        } else if let Some(folder) = content_folder(line) {
            *counts.entry(folder).or_default() += 1;
        }
    }
    let over: HashSet<FsPath> = counts
        .into_iter()
        .filter(|(_, count)| *count > limit)
        .map(|(folder, _)| folder)
        .collect();
    if over.is_empty() {
        return lines;
    }
    let mut collapsed = Vec::with_capacity(lines.len());
    for line in lines {
        match content_folder(&line) {
            Some(folder) if over.contains(&folder) => {
                if relisted.insert(folder.clone()) {
                    collapsed.push(Line::Relist { folder });
                }
            }
            _ => collapsed.push(line),
        }
    }
    collapsed
}

#[cfg(test)]
mod tests {
    use mindmount_proto::feed::EndReason;

    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn collapse_turns_more_than_the_limit_of_one_folders_lines_into_a_relist() {
        let gone = |at: &str| Line::Gone { path: p(at) };
        let lines = vec![
            Line::Ended {
                folder: p("/e"),
                reason: EndReason::Link,
            },
            gone("/a/1"),
            gone("/b/1"),
            gone("/a/2"),
            gone("/a/3"),
        ];
        let collapsed = collapse(lines.clone(), 2);
        assert_eq!(
            collapsed,
            [
                lines[0].clone(),
                Line::Relist { folder: p("/a") },
                gone("/b/1"),
            ]
        );
        assert_eq!(collapse(lines.clone(), 3), lines, "at the limit, kept");

        let relisted_already = vec![Line::Relist { folder: p("/a") }, gone("/a/1"), gone("/a/2")];
        assert_eq!(
            collapse(relisted_already, 1),
            [Line::Relist { folder: p("/a") }]
        );
    }

    #[test]
    fn the_new_side_needs_the_rows_and_the_nodes_carrier_the_old_side_its_old_carrier() {
        use crate::feed::matching::RowCarriers;
        use crate::store::access::CarrierIds;
        use mindmount_proto::ids::NodeId;

        let [open, closed] = [NodeId::new_v4().as_carrier(), NodeId::new_v4().as_carrier()];
        let readable = Readable::Only(CarrierIds::from(vec![open]));
        let candidate = |side, carrier, old_carrier, current_carrier| Candidate {
            path: p("/p/f"),
            folder: p("/p"),
            side,
            row: RowCarriers {
                carrier,
                old_carrier,
                current_carrier,
            },
        };
        assert!(carriers_pass(
            &readable,
            &candidate(Side::New, open, None, Some(open))
        ));
        assert!(
            carriers_pass(&readable, &candidate(Side::New, open, None, None)),
            "gone"
        );
        assert!(!carriers_pass(
            &readable,
            &candidate(Side::New, open, None, Some(closed))
        ));
        assert!(!carriers_pass(
            &readable,
            &candidate(Side::New, closed, None, Some(open))
        ));
        assert!(carriers_pass(
            &readable,
            &candidate(Side::Old, closed, Some(open), Some(closed))
        ));
        assert!(!carriers_pass(
            &readable,
            &candidate(Side::Old, open, Some(closed), Some(open))
        ));
        assert!(!carriers_pass(
            &readable,
            &candidate(Side::Old, open, None, Some(open))
        ));
        assert!(carriers_pass(
            &Readable::All,
            &candidate(Side::Old, closed, Some(closed), None)
        ));
    }
}
