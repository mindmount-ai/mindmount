//! The check task (spec Design §3, "Check task"; decisions 5, 6 and 12): one per instance,
//! every `feed.check_interval`, while some connection has a subscription. A check reads, in
//! one read-only snapshot, the rows every tenant committed since the instance's last
//! snapshot, and turns them into each connection's lines. A check that fails changes nothing:
//! the next one retries from the same snapshot, and no cursor is sent in between.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use mindmount_proto::feed::{Line, RefuseReason, Refused};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::{Postgres, Transaction};

use crate::app::AppState;
use crate::auth::Caller;
use crate::db::scope_to_tenant;
use crate::error::{AppError, AppResult, DbContext};
use crate::feed::groups::{GroupAsk, GroupRead, read_groups};
use crate::feed::hub::{ConnectionId, Hub};
use crate::feed::lines::{CheckLines, ConnectionLines, FailedGroup, check_lines};
use crate::feed::matching::match_rows;
use crate::feed::rows::{
    CatchUp, FeedSnapshot, new_rows, open_check, tenant_rows_between, with_node_facts,
};
use crate::store::access::{Readable, paths_allow};
use crate::store::ids::TenantId;
use crate::store::node::{NodeRow, fetch_nodes_at};
use crate::store::stat::{StatRows, answer_loaded};
use crate::telemetry;

pub use crate::feed::lines::collapse;

/// A catch-up that would read more rows than this answers `start_over` (decision 10): the
/// limit bounds the work a mount away for long adds to the shared check.
pub const CATCH_UP_ROW_LIMIT: usize = 10_000;

/// A mount's `subscribe`, waiting for the next check.
#[derive(Debug, Clone)]
pub struct PendingSubscribe {
    pub conn: ConnectionId,
    pub folders: Vec<FsPath>,
    /// Where its catch-up starts.
    pub cursor: FeedSnapshot,
}

/// What one check gives the connections.
#[derive(Debug)]
pub struct CheckOutcome {
    /// The check's snapshot: the `cursor` to send, and the next check's start.
    pub snapshot: FeedSnapshot,
    /// When the snapshot was taken, for the cursor's `age_ms`.
    pub taken_at: Instant,
    /// Each connection's lines: a subscribe's catch-up lines first, then the check's. Send
    /// them before the connection's `confirmed`, and both before the `cursor`.
    pub lines: HashMap<ConnectionId, Vec<Line>>,
    /// Per subscribe: the folders now held and the folders refused.
    pub confirmed: Vec<(ConnectionId, Vec<FsPath>, Vec<Refused>)>,
    /// Connections that must start over. A start-over drops every folder of that connection,
    /// not only the subscribe's: the mount drops all its subscriptions and subscribes again.
    pub start_overs: Vec<ConnectionId>,
    /// Groups whose reads failed. Their connections got no lines and their folders are
    /// dropped from the hub; the check task answers them `start_over`, or closes them after
    /// repeated failures.
    pub failed_groups: Vec<FailedGroup>,
    /// Groups whose reads succeeded: their failure count starts over.
    pub groups_read: Vec<(TenantId, Caller)>,
    /// The read found more than `feed.check_row_limit` rows: nothing else was done, and every
    /// connection must start over from a fresh snapshot (this check's).
    pub over_limit: bool,
}

/// One check from `since`: each pending subscribe is registered and caught up from its
/// cursor to `since` (its lines go to that connection only), then the rows committed after
/// `since` become every subscribed connection's lines. On an error the hub is left as it was
/// and nothing is produced.
pub async fn run_once(
    state: &AppState,
    hub: &mut Hub,
    since: &FeedSnapshot,
    pending: Vec<PendingSubscribe>,
) -> AppResult<CheckOutcome> {
    // Just before the snapshot is taken: a cursor's age is never counted short.
    let started = Instant::now();
    let (mut tx, snapshot) = open_check(state.db.pool(), state.config.feed.check_statement_timeout)
        .await
        .map_err(|error| failed_check(started, error))?;
    let mut check = Check {
        state,
        snapshot: &snapshot,
        since,
        checked: Checked::default(),
        added: Vec::new(),
        views: HashMap::new(),
    };
    let ran = check.run(&mut tx, hub, pending).await;
    // Read-only: ending it either way only releases the snapshot and the tenant setting.
    telemetry::count_feed_statements(1);
    let ended = tx.rollback().await.db("end feed check");
    if let Err(error) = ran.and(ended) {
        for (conn, folders) in &check.added {
            hub.unsubscribe(*conn, folders);
        }
        return Err(failed_check(started, error));
    }
    let checked = check.checked;
    let outcome = checked.apply(hub, snapshot, started);
    telemetry::record_feed_check(started.elapsed().as_secs_f64(), outcome.rows_read);
    Ok(outcome.outcome)
}

/// `error` ended the check begun at `started`: it is recorded with its duration and reason.
fn failed_check(started: Instant, error: AppError) -> AppError {
    let failure = if error.is_statement_timeout() {
        telemetry::FeedCheckFailure::Timeout
    } else {
        telemetry::FeedCheckFailure::Error
    };
    telemetry::record_failed_feed_check(started.elapsed().as_secs_f64(), failure);
    error
}

/// One check while it runs.
struct Check<'a> {
    state: &'a AppState,
    snapshot: &'a FeedSnapshot,
    since: &'a FeedSnapshot,
    checked: Checked,
    /// Folders subscribed by this check, taken back if it fails.
    added: Vec<(ConnectionId, Vec<FsPath>)>,
    /// What each (tenant, caller) with a subscribe in this check sees of its folders, read
    /// once for all of them: ten connections of one caller subscribing together cost one
    /// read.
    views: HashMap<(TenantId, Caller), View>,
}

/// One (tenant, caller)'s reads for this check's subscribes: its readable carriers and the
/// stat of every folder its subscribes name, or the error's kind when they failed. The
/// answers are worked out at the first subscribe that needs them, with its tenant set.
enum View {
    Read {
        readable: Readable,
        loaded: StatRows,
        paths: Vec<FsPath>,
        /// The folders the stat shows.
        shown: Option<HashSet<FsPath>>,
    },
    Failed {
        sqlstate: String,
    },
}

/// What a check found, before it is applied to the hub.
#[derive(Default)]
struct Checked {
    lines: ConnectionLines,
    confirmed: Vec<(ConnectionId, Vec<FsPath>, Vec<Refused>)>,
    start_overs: Vec<ConnectionId>,
    endings: Vec<(ConnectionId, FsPath)>,
    failed_groups: Vec<FailedGroup>,
    groups_read: Vec<(TenantId, Caller)>,
    over_limit: bool,
    rows_read: usize,
}

struct Applied {
    outcome: CheckOutcome,
    rows_read: usize,
}

impl Check<'_> {
    async fn run(
        &mut self,
        tx: &mut Transaction<'static, Postgres>,
        hub: &mut Hub,
        pending: Vec<PendingSubscribe>,
    ) -> AppResult<()> {
        // A subscribe whose folders were all unsubscribed before its check, or that named
        // none, has nothing to catch up or confirm.
        let pending: Vec<PendingSubscribe> = pending
            .into_iter()
            .filter(|s| !s.folders.is_empty())
            .collect();
        self.read_views(tx, hub, &pending).await?;
        for subscribe in pending {
            self.subscribe(tx, hub, subscribe).await?;
        }
        let limit = self.state.config.feed.check_row_limit;
        let read = new_rows(tx, self.since, limit.saturating_add(1)).await?;
        self.checked.rows_read += read.len();
        if read.len() > limit {
            self.checked.over_limit = true;
            return Ok(());
        }
        let rows = with_node_facts(tx, read, |tenant| hub.has_tenant(tenant)).await?;
        let matched = match_rows(hub, &rows);
        let per_tenant: Vec<_> = matched
            .per_tenant
            .iter()
            .map(|(tenant, matches)| (*tenant, matches))
            .collect();
        let built = check_lines(self.state, tx, hub, &per_tenant).await?;
        // A folder this check confirmed and its own read then ended (the change came after
        // the instance's last snapshot) is not confirmed: the mount gets its `ended`, and
        // subscribes it again at its next use.
        let ended_now: HashSet<(ConnectionId, &FsPath)> = matched
            .per_tenant
            .values()
            .flat_map(|matches| &matches.endings)
            .map(|(conn, folder, _)| (*conn, folder))
            .chain(built.endings.iter().map(|(conn, folder)| (*conn, folder)))
            .collect();
        for (conn, folders, _) in &mut self.checked.confirmed {
            folders.retain(|folder| !ended_now.contains(&(*conn, folder)));
        }
        self.checked.add(built);
        for matches in matched.per_tenant.values() {
            let endings = matches.endings.iter();
            self.checked
                .endings
                .extend(endings.map(|(conn, folder, _)| (*conn, folder.clone())));
        }
        Ok(())
    }

    /// Registers a subscribe's accepted folders and queues its catch-up lines: the rows of
    /// its tenant from its cursor to `since`, matched to those folders only. A cursor between
    /// `since` and the check's snapshot (from another instance that checked later) needs no
    /// catch-up: the check's own read from `since` covers it. A cursor ahead of the check's
    /// snapshot, or a catch-up above the limit, is `start_over`.
    async fn subscribe(
        &mut self,
        tx: &mut Transaction<'static, Postgres>,
        hub: &mut Hub,
        subscribe: PendingSubscribe,
    ) -> AppResult<()> {
        let PendingSubscribe {
            conn,
            folders,
            cursor,
        } = subscribe;
        // A connection that closed before its check has nothing to subscribe.
        let Some((tenant, caller)) = hub.connection(conn) else {
            return Ok(());
        };
        let caller = caller.clone();
        if cursor.xmax() > self.snapshot.xmax() {
            self.checked.start_overs.push(conn);
            return Ok(());
        }
        telemetry::count_feed_statements(1);
        scope_to_tenant(tx, tenant).await?;
        let Some(sorted) = self.sort_folders(tx, hub, conn, &folders).await? else {
            // The caller's reads failed: a failed group, answered `start_over` (or closed
            // after repeated failures), as when its lines fail.
            return Ok(());
        };
        // A folder held already that the caller can no longer see leaves the hub: the
        // refusal tells the mount.
        let gone_from_view = sorted.refused.iter().filter(|refused| {
            refused.reason == RefuseReason::NotVisible && hub.holds(conn, &refused.path)
        });
        let gone_from_view: Vec<_> = gone_from_view.map(|r| (conn, r.path.clone())).collect();
        self.checked.endings.extend(gone_from_view);
        let rows = if cursor.xmax() > self.since.xmax() {
            Vec::new()
        } else {
            let read = tenant_rows_between(tx, tenant, &cursor, self.since, CATCH_UP_ROW_LIMIT);
            match read.await? {
                CatchUp::Rows(rows) => rows,
                CatchUp::StartOver => {
                    // It read one row past the limit to know.
                    self.checked.rows_read += CATCH_UP_ROW_LIMIT + 1;
                    self.checked.start_overs.push(conn);
                    return Ok(());
                }
            }
        };
        self.checked.rows_read += rows.len();

        let mut alone = Hub::new();
        alone.register(conn, tenant, caller);
        alone.subscribe(conn, &sorted.accepted);
        let matched = match_rows(&alone, &rows);
        let mut ended: HashSet<FsPath> = HashSet::new();
        if let Some(matches) = matched.per_tenant.get(&tenant) {
            ended.extend(matches.endings.iter().map(|(_, folder, _)| folder.clone()));
            let built = check_lines(self.state, tx, &alone, &[(tenant, matches)]).await?;
            ended.extend(built.endings.iter().map(|(_, folder)| folder.clone()));
            let failed = !built.failed.is_empty();
            self.checked.add(built);
            if failed {
                // Not subscribed and not confirmed: the connection starts over.
                return Ok(());
            }
        }
        // A folder held already and ended here leaves the hub with the check's endings.
        let held_and_ended = ended.iter().filter(|folder| hub.holds(conn, folder));
        let held_and_ended: Vec<_> = held_and_ended.map(|f| (conn, f.clone())).collect();
        self.checked.endings.extend(held_and_ended);
        let confirmed: Vec<FsPath> = sorted
            .accepted
            .into_iter()
            .filter(|folder| !ended.contains(folder))
            .collect();
        let new: Vec<FsPath> = confirmed
            .iter()
            .filter(|folder| !hub.holds(conn, folder))
            .cloned()
            .collect();
        hub.subscribe(conn, &new);
        self.added.push((conn, new));
        self.checked
            .confirmed
            .push((conn, confirmed, sorted.refused));
        Ok(())
    }

    /// The subscribe's folders, accepted or refused. Refused: outside the token's paths, not
    /// shown by the caller's stat, at or below a link the caller can see (decision 4), or past
    /// `feed.max_folders`. A folder the connection holds already is accepted and does not
    /// count again.
    ///
    /// "Not shown" (`not_visible`) is one answer for a folder that does not exist and one the
    /// caller cannot read (decision 6: a refusal never tells which). It is decided before
    /// `link`, as the stat route does: a path through a link whose carrier or target the
    /// caller cannot see answers "not found" there, so it gets `not_visible`; a folder through
    /// a link it can follow is refused `link`. So every confirmed subscriber could see its
    /// folder when it was confirmed, and an `ended` later names a path it already knew.
    ///
    /// The caller's readable carriers and the stat of the folders come from one call of the
    /// groups' function, so a caller whose reads fail fails only itself: `None`, after it is
    /// recorded as a failed group.
    async fn sort_folders(
        &mut self,
        tx: &mut Transaction<'static, Postgres>,
        hub: &Hub,
        conn: ConnectionId,
        folders: &[FsPath],
    ) -> AppResult<Option<SortedFolders>> {
        let mut sorted = SortedFolders::default();
        let Some((tenant, caller)) = hub.connection(conn) else {
            return Ok(Some(sorted));
        };
        let mut seen: HashSet<&FsPath> = HashSet::new();
        let asked: Vec<&FsPath> = folders.iter().filter(|f| seen.insert(*f)).collect();
        let Some(visible) = self
            .visible_folders(tx, tenant, caller, conn, &asked)
            .await?
        else {
            return Ok(None);
        };
        let mut held = hub.folders_of(conn).len();
        let max_folders = self.state.config.feed.max_folders;
        for folder in asked {
            let holds = hub.holds(conn, folder);
            let reason = if !paths_allow(caller, &[folder]) {
                Some(RefuseReason::OutsidePaths)
            } else if !visible.shown.contains(folder) {
                Some(RefuseReason::NotVisible)
            } else if folder
                .ancestors_and_self()
                .iter()
                .any(|step| visible.links.contains(step))
            {
                Some(RefuseReason::Link)
            } else if !holds && held >= max_folders {
                Some(RefuseReason::Limit)
            } else {
                None
            };
            match reason {
                Some(reason) => sorted.refused.push(Refused {
                    path: folder.clone(),
                    reason,
                }),
                None => {
                    held += usize::from(!holds);
                    sorted.accepted.push(folder.clone());
                }
            }
        }
        Ok(Some(sorted))
    }

    /// Reads, in one call of the groups' function, what each (tenant, caller) with a
    /// subscribe in `pending` sees: its readable carriers and the stat of all the folders its
    /// subscribes name.
    async fn read_views(
        &mut self,
        tx: &mut Transaction<'static, Postgres>,
        hub: &Hub,
        pending: &[PendingSubscribe],
    ) -> AppResult<()> {
        let mut folders: HashMap<(TenantId, &Caller), Vec<FsPath>> = HashMap::new();
        for subscribe in pending {
            if let Some((tenant, caller)) = hub.connection(subscribe.conn) {
                let paths = folders.entry((tenant, caller)).or_default();
                paths.extend(subscribe.folders.iter().cloned());
            }
        }
        let groups: Vec<((TenantId, &Caller), Vec<FsPath>)> = folders
            .into_iter()
            .map(|(group, mut paths)| {
                paths.sort();
                paths.dedup();
                (group, paths)
            })
            .collect();
        let asks: Vec<GroupAsk<'_>> = groups
            .iter()
            .map(|((tenant, caller), paths)| GroupAsk {
                tenant: *tenant,
                caller,
                paths: paths.clone(),
            })
            .collect();
        let reads = read_groups(tx, &asks).await?;
        for (((tenant, caller), paths), read) in groups.into_iter().zip(reads) {
            let view = match read {
                GroupRead::Read { readable, loaded } => View::Read {
                    readable,
                    loaded,
                    paths,
                    shown: None,
                },
                GroupRead::Failed { sqlstate } => View::Failed { sqlstate },
            };
            self.views.insert((tenant, caller.clone()), view);
        }
        Ok(())
    }

    /// What the caller sees of `folders`: the ones its stat shows, and the links on the way
    /// it can see. `None` when its group's reads failed (recorded as a
    /// failed group of this connection).
    async fn visible_folders(
        &mut self,
        tx: &mut Transaction<'static, Postgres>,
        tenant: TenantId,
        caller: &Caller,
        conn: ConnectionId,
        folders: &[&FsPath],
    ) -> AppResult<Option<Visible>> {
        let key = (tenant, caller.clone());
        let Some(view) = self.views.get_mut(&key) else {
            return Ok(None);
        };
        let (readable, shown) = match view {
            View::Failed { sqlstate } => {
                let sqlstate = sqlstate.clone();
                self.checked.failed_groups.push(FailedGroup {
                    tenant,
                    caller: caller.clone(),
                    conns: vec![conn],
                    sqlstate,
                });
                return Ok(None);
            }
            View::Read {
                readable,
                loaded,
                paths,
                shown,
            } => {
                if shown.is_none() {
                    let answers =
                        shown_folders(self.state, tx, tenant, caller, paths, loaded).await?;
                    *shown = Some(answers);
                }
                (readable.clone(), shown.clone().unwrap_or_default())
            }
        };
        let links = visible_links_on_the_way(tx, tenant, &readable, folders).await?;
        let shown = folders
            .iter()
            .filter(|folder| shown.contains(**folder))
            .map(|folder| (*folder).clone())
            .collect();
        Ok(Some(Visible { shown, links }))
    }
}

/// The folders of `paths` the caller's stat shows: the stat route's own answer, so "not
/// found" and "cannot read" are one. The tenant must be set.
async fn shown_folders(
    state: &AppState,
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
    caller: &Caller,
    paths: &[FsPath],
    loaded: &StatRows,
) -> AppResult<HashSet<FsPath>> {
    if loaded.has_link() {
        // The hops through a link; the tenant is set already.
        telemetry::count_feed_statements(1);
    }
    let answers = answer_loaded(state, tx, tenant, caller, paths, loaded).await?;
    let mut shown = HashSet::new();
    for (path, answer) in answers {
        match answer {
            Ok(_) => {
                shown.insert(path);
            }
            Err(error) if error.status().is_client_error() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(shown)
}

#[derive(Default)]
struct SortedFolders {
    accepted: Vec<FsPath>,
    refused: Vec<Refused>,
}

/// What a caller sees of a subscribe's folders.
struct Visible {
    /// The folders its stat shows.
    shown: HashSet<FsPath>,
    /// The links at or above them that it can see.
    links: HashSet<FsPath>,
}

/// The links at or above any of `folders` that the caller can see (`readable`): their
/// carrier is readable to it, or it bypasses the ACL. A link the caller cannot see is not
/// refused `link`: that would tell that it exists. Its stat answers "not found" through it,
/// so such a folder is refused `not_visible` like any unreadable one. One statement for the
/// chains.
async fn visible_links_on_the_way(
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
    readable: &Readable,
    folders: &[&FsPath],
) -> AppResult<HashSet<FsPath>> {
    let mut chain: Vec<String> = folders
        .iter()
        .flat_map(|folder| folder.ancestors_and_self())
        .map(|step| step.as_str().to_owned())
        .collect();
    if chain.is_empty() {
        return Ok(HashSet::new());
    }
    chain.sort_unstable();
    chain.dedup();
    telemetry::count_feed_statements(1);
    let links: Vec<NodeRow> = fetch_nodes_at(tx, tenant, &chain)
        .await?
        .into_iter()
        .filter(|node| node.kind == NodeKind::Link)
        .collect();
    Ok(links
        .into_iter()
        .filter(|link| readable.allows(link.carrier_id))
        .map(|link| link.path)
        .collect())
}

impl Checked {
    fn add(&mut self, built: CheckLines) {
        self.add_lines(built.lines);
        self.endings.extend(built.endings);
        self.failed_groups.extend(built.failed);
        self.groups_read.extend(built.read);
    }

    fn add_lines(&mut self, lines: ConnectionLines) {
        for (conn, mut more) in lines {
            self.lines.entry(conn).or_default().append(&mut more);
        }
    }

    /// Applies the endings and the start-overs to the hub, and collapses each connection's
    /// lines: a folder's lines are counted over the whole check, its catch-up included.
    fn apply(self, hub: &mut Hub, snapshot: FeedSnapshot, taken_at: Instant) -> Applied {
        for (conn, folder) in &self.endings {
            hub.unsubscribe(*conn, std::slice::from_ref(folder));
        }
        let mut lines = self.lines;
        let failed = self.failed_groups.iter().flat_map(|group| &group.conns);
        for conn in self.start_overs.iter().chain(failed) {
            hub.unsubscribe_all(*conn);
            lines.remove(conn);
        }
        let lines: HashMap<ConnectionId, Vec<Line>> = lines
            .into_iter()
            .map(|(conn, lines)| (conn, collapse(lines, crate::feed::lines::COLLAPSE_ABOVE)))
            .filter(|(_, lines)| !lines.is_empty())
            .collect();
        count_lines(&lines);
        Applied {
            outcome: CheckOutcome {
                snapshot,
                taken_at,
                lines,
                confirmed: self.confirmed,
                start_overs: self.start_overs,
                failed_groups: self.failed_groups,
                groups_read: self.groups_read,
                over_limit: self.over_limit,
            },
            rows_read: self.rows_read,
        }
    }
}

fn count_lines(lines: &HashMap<ConnectionId, Vec<Line>>) {
    let (mut entries, mut gones, mut relists, mut endings) = (0, 0, 0, 0);
    for line in lines.values().flatten() {
        match line {
            Line::Entry { .. } => entries += 1,
            Line::Gone { .. } => gones += 1,
            Line::Relist { .. } => relists += 1,
            Line::Ended { .. } => endings += 1,
        }
    }
    telemetry::count_feed_lines("entry", entries);
    telemetry::count_feed_lines("gone", gones);
    telemetry::count_feed_lines("relist", relists);
    telemetry::count_feed_lines("ended", endings);
}
