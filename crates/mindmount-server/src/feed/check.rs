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
use crate::error::{AppResult, DbContext};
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
    let (mut tx, snapshot) = open_check(state.db.pool()).await?;
    let mut check = Check {
        state,
        snapshot: &snapshot,
        since,
        checked: Checked::default(),
        added: Vec::new(),
    };
    let ran = check.run(&mut tx, hub, pending).await;
    // Read-only: ending it either way only releases the snapshot and the tenant setting.
    telemetry::count_feed_statements(1);
    let ended = tx.rollback().await.db("end feed check");
    if let Err(error) = ran.and(ended) {
        for (conn, folders) in &check.added {
            hub.unsubscribe(*conn, folders);
        }
        return Err(error);
    }
    let checked = check.checked;
    let outcome = checked.apply(hub, snapshot, started);
    telemetry::record_feed_check(started.elapsed().as_secs_f64(), outcome.rows_read);
    Ok(outcome.outcome)
}

/// One check while it runs.
struct Check<'a> {
    state: &'a AppState,
    snapshot: &'a FeedSnapshot,
    since: &'a FeedSnapshot,
    checked: Checked,
    /// Folders subscribed by this check, taken back if it fails.
    added: Vec<(ConnectionId, Vec<FsPath>)>,
}

/// What a check found, before it is applied to the hub.
#[derive(Default)]
struct Checked {
    lines: ConnectionLines,
    confirmed: Vec<(ConnectionId, Vec<FsPath>, Vec<Refused>)>,
    start_overs: Vec<ConnectionId>,
    endings: Vec<(ConnectionId, FsPath)>,
    /// What each connection's caller may read at this check's snapshot, for the hub to
    /// remember once the check succeeded.
    readable: Vec<(ConnectionId, Readable)>,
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
        for subscribe in pending.into_iter().filter(|s| !s.folders.is_empty()) {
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
        self.checked.add(built);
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
        let readable = subscriber_readable(tx, tenant, &caller).await?;
        let sorted = self
            .sort_folders(tx, hub, readable.as_ref(), conn, &folders)
            .await?;
        if let Some(readable) = readable {
            self.checked.readable.push((conn, readable));
        }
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
        if let Some(before) = hub.remembered_readable(conn) {
            alone.remember_readable(conn, before.clone());
        }
        let matched = match_rows(&alone, &rows);
        let mut ended: HashSet<FsPath> = HashSet::new();
        if let Some(matches) = matched.per_tenant.get(&tenant) {
            let built = check_lines(self.state, tx, &alone, &[(tenant, matches)]).await?;
            // A folder held already and ended here leaves the hub with the check's endings.
            ended.extend(built.endings.iter().map(|(_, folder)| folder.clone()));
            let failed = !built.failed.is_empty();
            self.checked.add(built);
            if failed {
                // Not subscribed and not confirmed: the connection starts over.
                return Ok(());
            }
        }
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

    /// The subscribe's folders, accepted or refused (decision 6: a refusal never tells
    /// whether a folder the token cannot read exists). Refused: outside the token's paths, at
    /// or below a link (decision 4), or past `feed.max_folders`. A folder the connection holds
    /// already is accepted and does not count again.
    async fn sort_folders(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        hub: &Hub,
        readable: Option<&Readable>,
        conn: ConnectionId,
        folders: &[FsPath],
    ) -> AppResult<SortedFolders> {
        let mut sorted = SortedFolders::default();
        let Some((tenant, caller)) = hub.connection(conn) else {
            return Ok(sorted);
        };
        let mut seen: HashSet<&FsPath> = HashSet::new();
        let asked: Vec<&FsPath> = folders.iter().filter(|f| seen.insert(*f)).collect();
        let links = visible_links_on_the_way(tx, tenant, readable, &asked).await?;
        let mut held = hub.folders_of(conn).len();
        let max_folders = self.state.config.feed.max_folders;
        for folder in asked {
            let holds = hub.holds(conn, folder);
            let reason = if !paths_allow(caller, &[folder]) {
                Some(RefuseReason::OutsidePaths)
            } else if folder
                .ancestors_and_self()
                .iter()
                .any(|step| links.contains(step))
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
        Ok(sorted)
    }
}

#[derive(Default)]
struct SortedFolders {
    accepted: Vec<FsPath>,
    refused: Vec<Refused>,
}

/// What a subscriber's caller may read, read at every subscribe: the hub keeps it as what the
/// caller could read before a later change (`lines::ending_passes`), and it shows which links
/// on the way the caller can see. It goes through the groups' call, so a caller whose reads
/// fail (a value Postgres cannot take in its claims) fails only itself: `None`, and its lines
/// fail, and are counted, when they are built. No statement for a caller that bypasses the
/// ACL.
async fn subscriber_readable(
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
    caller: &Caller,
) -> AppResult<Option<Readable>> {
    if caller.bypasses_acl() {
        return Ok(Some(Readable::All));
    }
    let ask = GroupAsk {
        tenant,
        caller,
        paths: Vec::new(),
    };
    Ok(match read_groups(tx, &[ask]).await?.pop() {
        Some(GroupRead::Read { readable, .. }) => Some(readable),
        Some(GroupRead::Failed { .. }) | None => None,
    })
}

/// The links at or above any of `folders` that the caller can see (`readable`; none when its
/// carriers could not be read): their carrier is readable to it, or it bypasses the ACL. A link the caller cannot see is not refused: that
/// refusal would tell that it exists, where the stat route answers "not found". Such a folder
/// is accepted like any unreadable one and gets no lines; a grant that shows the link writes
/// an `acl` row at or above it, and any row about the link node ends the subscription. One
/// statement for the chains.
async fn visible_links_on_the_way(
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
    readable: Option<&Readable>,
    folders: &[&FsPath],
) -> AppResult<HashSet<FsPath>> {
    let Some(readable) = readable else {
        return Ok(HashSet::new());
    };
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
        self.readable.extend(built.readable);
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
        for (conn, readable) in self.readable {
            hub.remember_readable(conn, readable);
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
