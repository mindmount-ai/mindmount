//! A check's lines (spec Design §3, check task steps 3, 5 and 6; decisions 2, 6 and 13).
//! Everything here runs inside the check's transaction under each tenant's row-level
//! security: the carrier filter reads the token's readable carriers, and each line's content
//! is what the stat code answers for the token, never a second rule written for the feed.

use std::collections::{HashMap, HashSet};

use mindmount_proto::feed::{EndReason, Line};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use sqlx::PgConnection;

use crate::app::AppState;
use crate::auth::Caller;
use crate::db::scope_to_tenant;
use crate::error::AppResult;
use crate::feed::groups::{GroupAsk, GroupRead, read_groups};
use crate::feed::hub::{ConnectionId, Hub};
use crate::feed::matching::{Candidate, Side, TenantMatches};
use crate::store::access::{Readable, paths_allow};
use crate::store::ids::TenantId;
use crate::store::stat::{StatRows, answer_loaded};
use crate::telemetry;
use mindmount_proto::ids::CarrierId;

/// More `entry` and `gone` lines than this for one folder in one check become one `relist`
/// (decision 13): one listing costs the mount less than hundreds of line updates.
pub const COLLAPSE_ABOVE: usize = 100;

/// Each connection's lines, in order: endings, then relists, then entries and gones in row
/// order.
pub type ConnectionLines = HashMap<ConnectionId, Vec<Line>>;

/// A (tenant, caller) group whose reads failed in a check: its connections start over (or
/// are closed after repeated failures, `feed::task`); the other groups are unaffected.
#[derive(Debug, Clone)]
pub struct FailedGroup {
    pub tenant: TenantId,
    pub caller: Caller,
    pub conns: Vec<ConnectionId>,
    /// The error's kind (SQLSTATE), for the log; never a path or row data.
    pub sqlstate: String,
}

/// What a check's matches give the connections.
#[derive(Debug, Default)]
pub struct CheckLines {
    pub lines: ConnectionLines,
    /// Subscriptions ended because the caller's stat no longer shows the folder a `relist`
    /// was for: each got its `ended {access_changed}`.
    pub endings: Vec<(ConnectionId, FsPath)>,
    pub failed: Vec<FailedGroup>,
    /// The groups whose reads succeeded.
    pub read: Vec<(TenantId, Caller)>,
}

/// The lines `matched` give each connection in `hub`. Lines are built once per caller, the
/// whole caller (principal, groups, scopes and token paths), and copied to each of its
/// connections: ten mounts of one agent cost one stat, and an admin token's answer never
/// reaches another token of the same principal. Every group's reads go to the database in
/// one call (`feed::groups`); a group whose reads fail is reported in `failed` and gets no
/// lines, and the others get theirs.
///
/// A `relist` goes only to a caller whose stat shows the folder. A connection that holds a
/// folder its caller's stat no longer shows gets `ended {access_changed}` for it instead, and
/// is unsubscribed: it was confirmed, so it could see the folder, and its view changed.
pub async fn check_lines(
    state: &AppState,
    conn: &mut PgConnection,
    hub: &Hub,
    matched: &[(TenantId, &TenantMatches)],
) -> AppResult<CheckLines> {
    let mut out = CheckLines::default();
    let mut works: Vec<GroupWork<'_, '_>> = Vec::new();
    // A folder that ends for a connection gets nothing else on it from this check: the
    // mount drops what it held there.
    let mut ended: HashSet<(ConnectionId, FsPath)> = HashSet::new();
    for (tenant, matches) in matched {
        for (connection, folder, reason) in &matches.endings {
            ended.insert((*connection, folder.clone()));
            out.lines.entry(*connection).or_default().push(Line::Ended {
                folder: folder.clone(),
                reason: *reason,
            });
        }
        for group in caller_groups(hub, *tenant, matches) {
            let work = GroupWork::new(hub, *tenant, group, matches);
            if !work.asked.is_empty() {
                works.push(work);
            }
        }
    }
    let asks: Vec<GroupAsk<'_>> = works
        .iter()
        .map(|work| GroupAsk {
            tenant: work.tenant,
            caller: work.group.caller,
            paths: work.asked.clone(),
        })
        .collect();
    let reads = read_groups(conn, &asks).await?;
    for (work, read) in works.iter().zip(reads) {
        match read {
            GroupRead::Failed { sqlstate } => {
                let mut conns: Vec<ConnectionId> = work.group.conns.iter().copied().collect();
                conns.sort_unstable();
                out.failed.push(FailedGroup {
                    tenant: work.tenant,
                    caller: work.group.caller.clone(),
                    conns,
                    sqlstate,
                });
            }
            GroupRead::Read { readable, loaded } => {
                let (built, out_of_view) = work.lines(state, conn, &readable, &loaded).await?;
                for folder in out_of_view {
                    for connection in hub.subscribers(work.tenant, &folder) {
                        let key = (*connection, folder.clone());
                        if !work.group.conns.contains(connection) || ended.contains(&key) {
                            continue;
                        }
                        out.lines.entry(*connection).or_default().push(Line::Ended {
                            folder: folder.clone(),
                            reason: EndReason::AccessChanged,
                        });
                        out.endings.push(key.clone());
                        ended.insert(key);
                    }
                }
                for line in built {
                    let folder = line_folder(&line);
                    for connection in hub.subscribers(work.tenant, &folder) {
                        if work.group.conns.contains(connection)
                            && !ended.contains(&(*connection, folder.clone()))
                        {
                            out.lines.entry(*connection).or_default().push(line.clone());
                        }
                    }
                }
                out.read.push((work.tenant, work.group.caller.clone()));
            }
        }
    }
    Ok(out)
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
        .chain(matches.guarded_relists.iter().map(|(folder, _)| folder))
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

/// One caller's share of a tenant's matches, and the paths its stat asks for.
struct GroupWork<'h, 'm> {
    tenant: TenantId,
    group: CallerGroup<'h>,
    relists: Vec<&'m FsPath>,
    /// Relists for a caller that can read the carrier (`TenantMatches::guarded_relists`).
    guarded_relists: Vec<(&'m FsPath, CarrierId)>,
    /// Candidates in the group's folders that the token's paths allow; the carrier filter
    /// comes after the read.
    candidates: Vec<&'m Candidate>,
    /// The relist folders, then the candidates' paths, each once.
    asked: Vec<FsPath>,
}

impl<'h, 'm> GroupWork<'h, 'm> {
    fn new(
        hub: &Hub,
        tenant: TenantId,
        group: CallerGroup<'h>,
        matches: &'m TenantMatches,
    ) -> Self {
        let in_group = |folder: &FsPath| {
            hub.subscribers(tenant, folder)
                .iter()
                .any(|connection| group.conns.contains(connection))
        };
        let relists: Vec<&FsPath> = matches.relists.iter().filter(|f| in_group(f)).collect();
        let guarded_relists: Vec<(&FsPath, CarrierId)> = matches
            .guarded_relists
            .iter()
            .filter(|(folder, _)| in_group(folder) && !relists.contains(&folder))
            .map(|(folder, carrier)| (folder, *carrier))
            .collect();
        let candidates: Vec<&Candidate> = matches
            .candidates
            .iter()
            .filter(|candidate| in_group(&candidate.folder))
            .filter(|candidate| paths_allow(group.caller, &[&candidate.path]))
            .collect();
        let mut asked: Vec<FsPath> = Vec::new();
        let mut seen: HashSet<&FsPath> = HashSet::new();
        // The candidates' folders too: a held folder its caller can no longer see (deleted,
        // moved away) is ended with its lines (`lines`).
        for path in relists
            .iter()
            .copied()
            .chain(guarded_relists.iter().map(|(folder, _)| *folder))
            .chain(candidates.iter().map(|c| &c.folder))
            .chain(candidates.iter().map(|c| &c.path))
        {
            if seen.insert(path) {
                asked.push(path.clone());
            }
        }
        Self {
            tenant,
            group,
            relists,
            guarded_relists,
            candidates,
            asked,
        }
    }

    /// Relists of the folders the caller's stat shows, then an `entry` or `gone` for each
    /// candidate that passes the carrier filter, once per (folder, path), collapsed per
    /// folder; and the held folders its stat no longer shows, to end: a relist folder, or a
    /// folder with a line that passed the filter (it was deleted or moved away, which writes
    /// no access row). A guarded relist counts only for a caller that can read its carrier.
    async fn lines(
        &self,
        state: &AppState,
        conn: &mut PgConnection,
        readable: &Readable,
        loaded: &StatRows,
    ) -> AppResult<(Vec<Line>, Vec<FsPath>)> {
        let shown = self.visible_entries(state, conn, loaded).await?;
        let is_shown = |folder: &FsPath| shown.get(folder).is_some_and(Option::is_some);
        let readable_guarded = self
            .guarded_relists
            .iter()
            .filter(|(_, carrier)| readable.allows(*carrier))
            .map(|(folder, _)| *folder);
        let mut relisted: HashSet<&FsPath> = HashSet::new();
        let (shown_relists, mut out_of_view): (Vec<&FsPath>, Vec<&FsPath>) = self
            .relists
            .iter()
            .copied()
            .chain(readable_guarded)
            .filter(|folder| relisted.insert(*folder))
            .partition(|folder| is_shown(folder));
        let mut lines: Vec<Line> = shown_relists
            .into_iter()
            .map(|folder| Line::Relist {
                folder: folder.clone(),
            })
            .collect();
        let mut seen: HashSet<(&FsPath, &FsPath)> = HashSet::new();
        let passed = self
            .candidates
            .iter()
            .filter(|candidate| carriers_pass(readable, candidate))
            .filter(|candidate| seen.insert((&candidate.folder, &candidate.path)));
        for candidate in passed {
            let folder = &candidate.folder;
            if !is_shown(folder) && !out_of_view.contains(&folder) {
                out_of_view.push(folder);
            }
            let path = candidate.path.clone();
            lines.push(match shown.get(&candidate.path).cloned().flatten() {
                Some(meta) => Line::Entry { path, meta },
                None => Line::Gone { path },
            });
        }
        let out_of_view = out_of_view.into_iter().cloned().collect();
        Ok((collapse(lines, COLLAPSE_ABOVE), out_of_view))
    }

    /// What the stat answers the caller for each asked path: the entry, or `None` where it
    /// answers an error about the path (not found, a file on the way). A path through a link
    /// resolves hop by hop under the tenant, which is set for it first; a failure of the
    /// database there fails the check.
    async fn visible_entries(
        &self,
        state: &AppState,
        conn: &mut PgConnection,
        loaded: &StatRows,
    ) -> AppResult<HashMap<FsPath, Option<EntryMeta>>> {
        if loaded.has_link() {
            // The tenant setting, and the hops; a path through a link counts as one.
            telemetry::count_feed_statements(2);
            scope_to_tenant(conn, self.tenant).await?;
        }
        let caller = self.group.caller;
        let answers = answer_loaded(state, conn, self.tenant, caller, &self.asked, loaded).await?;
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
