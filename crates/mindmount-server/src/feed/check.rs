//! The check task (spec Design §3, "Check task"; decisions 5, 6 and 12): one per instance,
//! every `feed.check_interval`, while some connection has a subscription. A check reads, in
//! one read-only snapshot, the rows every tenant committed since the instance's last
//! snapshot, and turns them into each connection's lines. A check that fails changes nothing:
//! the next one retries from the same snapshot, and no cursor is sent in between.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use mindmount_proto::feed::{Line, RefuseReason, Refused};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use sqlx::{Postgres, Transaction};
use tokio::sync::{Mutex, MutexGuard, broadcast};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::auth::Caller;
use crate::db::scope_to_tenant;
use crate::error::{AppResult, DbContext};
use crate::feed::hub::{ConnectionId, Hub};
use crate::feed::lines::{ConnectionLines, tenant_lines};
use crate::feed::matching::match_rows;
use crate::feed::rows::{CatchUp, FeedSnapshot, new_rows, open_check, tenant_rows_between};
use crate::store::access::paths_allow;
use crate::store::ids::TenantId;
use crate::store::node::fetch_nodes_at;
use crate::telemetry;

pub use crate::feed::lines::collapse;

/// A catch-up that would read more rows than this answers `start_over` (decision 10): the
/// limit bounds the work a mount away for long adds to the shared check.
pub const CATCH_UP_ROW_LIMIT: usize = 10_000;

/// Outcomes a connection may fall behind by before it misses one.
const OUTCOME_CHANNEL_CAPACITY: usize = 16;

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
    /// Connections that must start over; the hub holds none of their folders any more.
    pub start_overs: Vec<ConnectionId>,
}

/// The instance's feed, shared by the check task and the feed connections.
pub struct Feed {
    shared: Mutex<FeedState>,
    outcomes: broadcast::Sender<Arc<CheckOutcome>>,
}

#[derive(Debug, Default)]
pub struct FeedState {
    pub hub: Hub,
    /// The last finished check's snapshot; `None` while no connection has a subscription
    /// (decision 12).
    pub snapshot: Option<FeedSnapshot>,
    pub pending: Vec<PendingSubscribe>,
}

impl Default for Feed {
    fn default() -> Self {
        Self::new()
    }
}

impl Feed {
    pub fn new() -> Self {
        let (outcomes, _) = broadcast::channel(OUTCOME_CHANNEL_CAPACITY);
        Self {
            shared: Mutex::new(FeedState::default()),
            outcomes,
        }
    }

    /// The hub, the snapshot and the pending subscribes. A check holds the lock while it
    /// runs, so they never change under it.
    pub async fn lock(&self) -> MutexGuard<'_, FeedState> {
        self.shared.lock().await
    }

    /// Every successful check's outcome, from now on.
    pub fn outcomes(&self) -> broadcast::Receiver<Arc<CheckOutcome>> {
        self.outcomes.subscribe()
    }
}

/// Starts the check task; it stops when `stop` is cancelled. The next check starts one
/// interval after the last one started, or at once when that one took longer; checks never
/// overlap.
pub fn spawn(state: AppState, stop: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(state.config.feed.check_interval);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                _ = ticks.tick() => {}
            }
            check_step(&state).await;
        }
    })
}

async fn check_step(state: &AppState) {
    let mut shared = state.feed.lock().await;
    if shared.hub.is_empty() && shared.pending.is_empty() {
        shared.snapshot = None;
        return;
    }
    let since = match shared.snapshot.clone() {
        Some(snapshot) => snapshot,
        None => match FeedSnapshot::current(state.db.pool()).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(error = %error.report(), "could not start the feed check");
                return;
            }
        },
    };
    let pending = shared.pending.clone();
    let checked = run_once(state, &mut shared.hub, &since, pending).await;
    match checked {
        Ok(outcome) => {
            shared.pending.clear();
            shared.snapshot = (!shared.hub.is_empty()).then(|| outcome.snapshot.clone());
            telemetry::set_feed_size(
                shared.hub.connection_count(),
                shared.hub.subscription_count(),
            );
            // No receiver means no connection to send to.
            let _ = state.feed.outcomes.send(Arc::new(outcome));
        }
        Err(error) => {
            tracing::warn!(error = %error.report(), "the feed check failed; the next one retries from the same snapshot");
        }
    }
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
        for subscribe in pending {
            self.subscribe(tx, hub, subscribe).await?;
        }
        let rows = new_rows(tx, self.since).await?;
        self.checked.rows_read += rows.len();
        let matched = match_rows(hub, &rows);
        for (tenant, matches) in &matched.per_tenant {
            scope_to_tenant(tx, *tenant).await?;
            let lines = tenant_lines(self.state, tx, hub, *tenant, matches).await?;
            self.checked.add_lines(lines);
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
        scope_to_tenant(tx, tenant).await?;
        let sorted = self
            .sort_folders(tx, hub, tenant, &caller, conn, &folders)
            .await?;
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
            let lines = tenant_lines(self.state, tx, &alone, tenant, matches).await?;
            self.checked.add_lines(lines);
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
        tenant: TenantId,
        caller: &Caller,
        conn: ConnectionId,
        folders: &[FsPath],
    ) -> AppResult<SortedFolders> {
        let mut sorted = SortedFolders::default();
        let mut seen: HashSet<&FsPath> = HashSet::new();
        let asked: Vec<&FsPath> = folders.iter().filter(|f| seen.insert(*f)).collect();
        let links = links_on_the_way(tx, tenant, &asked).await?;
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

/// The links at or above any of `folders`, in one statement. The tenant is set on `tx`.
async fn links_on_the_way(
    tx: &mut Transaction<'static, Postgres>,
    tenant: TenantId,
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
    let nodes = fetch_nodes_at(tx, tenant, &chain).await?;
    Ok(nodes
        .into_iter()
        .filter(|node| node.kind == NodeKind::Link)
        .map(|node| node.path)
        .collect())
}

impl Checked {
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
        for conn in &self.start_overs {
            let held = hub.folders_of(*conn);
            hub.unsubscribe(*conn, &held);
            lines.remove(conn);
        }
        let lines: HashMap<ConnectionId, Vec<Line>> = lines
            .into_iter()
            .map(|(conn, lines)| (conn, collapse(lines, crate::feed::lines::COLLAPSE_ABOVE)))
            .filter(|(_, lines)| !lines.is_empty())
            .collect();
        count_lines(&lines);
        telemetry::count_feed_start_overs(self.start_overs.len());
        Applied {
            outcome: CheckOutcome {
                snapshot,
                taken_at,
                lines,
                confirmed: self.confirmed,
                start_overs: self.start_overs,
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
