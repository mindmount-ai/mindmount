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
use crate::feed::matching::{Candidate, Ending, Side, TenantMatches};
use crate::store::access::{Readable, paths_allow};
use crate::store::ids::TenantId;
use crate::store::stat::{StatRows, answer_loaded};
use crate::telemetry;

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
    /// The subscriptions that end: each got its `ended` line.
    pub endings: Vec<(ConnectionId, FsPath)>,
    /// What each read group's connections may read now, for the hub to remember.
    pub readable: Vec<(ConnectionId, Readable)>,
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
/// An ending goes to a connection only when its caller could see the affected node before
/// the change or after it (`ending_passes`). `ended` must not tell a token about a path it
/// cannot read (decision 6). A connection that gets no ending keeps its subscription: a
/// node's readability depends on its carrier alone, so nothing it can see changed below the
/// row. A folder that ends for a connection gets nothing else from this check on it: the
/// mount drops what it held there.
pub async fn check_lines(
    state: &AppState,
    conn: &mut PgConnection,
    hub: &Hub,
    matched: &[(TenantId, &TenantMatches)],
) -> AppResult<CheckLines> {
    let mut out = CheckLines::default();
    let mut works: Vec<GroupWork<'_, '_>> = Vec::new();
    for (tenant, matches) in matched {
        for group in caller_groups(hub, *tenant, matches) {
            let work = GroupWork::new(hub, *tenant, group, matches);
            if !work.asked.is_empty() || !work.endings.is_empty() {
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
                let ended = work.endings_seen_by(hub, &readable);
                for (connection, folder, reason) in &ended {
                    out.lines.entry(*connection).or_default().push(Line::Ended {
                        folder: (*folder).clone(),
                        reason: *reason,
                    });
                }
                let built = work.lines(state, conn, &readable, &loaded).await?;
                for line in built {
                    let folder = line_folder(&line);
                    for connection in hub.subscribers(work.tenant, &folder) {
                        let ends_here = ended
                            .iter()
                            .any(|(ending, at, _)| ending == connection && **at == folder);
                        if work.group.conns.contains(connection) && !ends_here {
                            out.lines.entry(*connection).or_default().push(line.clone());
                        }
                    }
                }
                out.endings.extend(
                    ended
                        .into_iter()
                        .map(|(connection, folder, _)| (connection, folder.clone())),
                );
                out.readable.extend(
                    work.group
                        .conns
                        .iter()
                        .map(|connection| (*connection, readable.clone())),
                );
                out.read.push((work.tenant, work.group.caller.clone()));
            }
        }
    }
    Ok(out)
}

/// The connections of one caller that subscribe a folder `matches` names, or that a row may
/// end.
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
    let ending = matches.endings.iter().map(|ending| &ending.conn);
    for connection in folders
        .into_iter()
        .flat_map(|folder| hub.subscribers(tenant, folder))
        .chain(ending)
    {
        groups
            .entry(hub.caller(*connection))
            .or_default()
            .insert(*connection);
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
    /// Candidates in the group's folders that the token's paths allow; the carrier filter
    /// comes after the read.
    candidates: Vec<&'m Candidate>,
    /// The endings of the group's connections; the carrier filter comes after the read.
    endings: Vec<&'m Ending>,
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
        let candidates: Vec<&Candidate> = matches
            .candidates
            .iter()
            .filter(|candidate| in_group(&candidate.folder))
            .filter(|candidate| paths_allow(group.caller, &[&candidate.path]))
            .collect();
        let endings: Vec<&Ending> = matches
            .endings
            .iter()
            .filter(|ending| group.conns.contains(&ending.conn))
            .collect();
        let mut asked: Vec<FsPath> = Vec::new();
        let mut seen: HashSet<&FsPath> = HashSet::new();
        for path in relists
            .iter()
            .copied()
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
            candidates,
            endings,
            asked,
        }
    }

    /// The endings the caller may be told, the first per (connection, folder) in row order.
    /// `now` is what the caller may read now; what it could read before this check's changes
    /// is what the hub remembers of each connection.
    fn endings_seen_by(
        &self,
        hub: &Hub,
        now: &Readable,
    ) -> Vec<(ConnectionId, &'m FsPath, EndReason)> {
        let mut seen: HashSet<(ConnectionId, &FsPath)> = HashSet::new();
        self.endings
            .iter()
            .filter(|ending| ending_passes(ending, now, hub.remembered_readable(ending.conn)))
            .filter(|ending| seen.insert((ending.conn, &ending.folder)))
            .map(|ending| (ending.conn, &ending.folder, ending.reason))
            .collect()
    }

    /// Relists of the folders the caller's stat shows, then an `entry` or `gone` for each
    /// candidate that passes the carrier filter, once per (folder, path), collapsed per
    /// folder.
    async fn lines(
        &self,
        state: &AppState,
        conn: &mut PgConnection,
        readable: &Readable,
        loaded: &StatRows,
    ) -> AppResult<Vec<Line>> {
        let shown = self.visible_entries(state, conn, loaded).await?;
        let mut lines: Vec<Line> = self
            .relists
            .iter()
            .filter(|folder| shown.get(**folder).is_some_and(Option::is_some))
            .map(|folder| Line::Relist {
                folder: (*folder).clone(),
            })
            .collect();
        let mut seen: HashSet<(&FsPath, &FsPath)> = HashSet::new();
        let passed = self
            .candidates
            .iter()
            .filter(|candidate| carriers_pass(readable, candidate))
            .filter(|candidate| seen.insert((&candidate.folder, &candidate.path)));
        for candidate in passed {
            let path = candidate.path.clone();
            lines.push(match shown.get(&candidate.path).cloned().flatten() {
                Some(meta) => Line::Entry { path, meta },
                None => Line::Gone { path },
            });
        }
        Ok(collapse(lines, COLLAPSE_ABOVE))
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

/// Whether a token may be told that a row ends its subscription: it could see the affected
/// node before the change or after it. That is, its caller can read the row's carrier, its
/// old carrier or the node's carrier now (`now`), or could read one of them at the last read
/// of its carriers on this instance (`before`).
///
/// The last read matters for an ACL edited in place: a revoke on an existing carrier keeps
/// the carrier, so the token that lost access reads none of the row's carriers now, yet must
/// hear of it. When the instance has no earlier read of the token's carriers (a test that
/// fills the hub by hand; every subscribe reads them), an in-place access change is told, so
/// a token that may have lost access is never left trusting what it held.
fn ending_passes(ending: &Ending, now: &Readable, before: Option<&Readable>) -> bool {
    let row = &ending.row;
    let can_read = |readable: &Readable| {
        readable.allows(row.carrier)
            || row.old_carrier.is_some_and(|old| readable.allows(old))
            || row
                .current_carrier
                .is_some_and(|current| readable.allows(current))
    };
    let edited_in_place =
        ending.reason == EndReason::AccessChanged && row.old_carrier == Some(row.carrier);
    can_read(now) || before.map_or(edited_in_place, can_read)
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
    #[test]
    fn an_ending_needs_one_of_the_rows_carriers_readable_now_or_at_the_last_read() {
        use crate::feed::hub::ConnectionId;
        use crate::feed::matching::RowCarriers;
        use crate::store::access::CarrierIds;
        use mindmount_proto::ids::NodeId;

        let [open, closed] = [NodeId::new_v4().as_carrier(), NodeId::new_v4().as_carrier()];
        let readable = Readable::Only(CarrierIds::from(vec![open]));
        let nothing = Readable::Only(CarrierIds::from(Vec::new()));
        let ending = |reason, carrier, old_carrier, current_carrier| Ending {
            conn: ConnectionId(1),
            folder: p("/p"),
            reason,
            row: RowCarriers {
                carrier,
                old_carrier,
                current_carrier,
            },
        };
        let access =
            |carrier, old, current| ending(EndReason::AccessChanged, carrier, old, current);
        let passes = |ending: &Ending, before| ending_passes(ending, &readable, before);
        assert!(passes(&access(open, None, None), None), "after");
        assert!(passes(&access(closed, Some(open), None), None), "before");
        assert!(passes(&access(closed, None, Some(open)), None), "now");
        assert!(!passes(
            &access(closed, Some(closed), Some(closed)),
            Some(&nothing)
        ));
        assert!(!passes(&access(closed, None, None), None));
        assert!(ending_passes(
            &access(closed, None, None),
            &Readable::All,
            Some(&nothing)
        ));

        let edited_in_place = access(closed, Some(closed), Some(closed));
        let could_read = Readable::Only(CarrierIds::from(vec![closed]));
        assert!(passes(&edited_in_place, Some(&could_read)), "a revoke");
        assert!(!passes(&edited_in_place, Some(&nothing)), "never could");
        assert!(passes(&edited_in_place, None), "not known: told");
        let link_in_place = ending(EndReason::Link, closed, Some(closed), Some(closed));
        assert!(
            !passes(&link_in_place, None),
            "only access changes fall back"
        );
    }
}
