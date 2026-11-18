//! The check task and its delivery (spec Design §3). The task owns the hub alone: feed
//! connections send it commands through an inbox, and it sends each connection its frames
//! through that connection's bounded queue. Nothing ever waits on the hub while a check talks
//! to the database, and no outcome is shared that a slow connection could miss.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::extract::ws::Utf8Bytes;
use mindmount_proto::feed::{Line, ServerMessage};
use mindmount_proto::path::FsPath;
use sqlx::PgPool;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::AppResult;
use crate::feed::check::{CheckOutcome, PendingSubscribe, run_once};
use crate::feed::hub::{ConnectionId, Hub};
use crate::feed::rows::FeedSnapshot;
use crate::store::ids::TenantId;
use crate::telemetry;

/// Messages a connection's queue holds (decision 10). A connection that falls this far
/// behind is closed with 1013 and reconnects; the catch-up covers what it missed.
pub const SEND_QUEUE_MESSAGES: usize = 1_000;

/// A (tenant, caller) group whose reads fail this many checks in a row has its connections
/// closed with 1011 instead of answered `start_over` again. A cause that lasts would otherwise
/// repeat start_over, subscribe, catch-up and failure every check interval; the mount backs off
/// after a 1011 (1 s doubling to 30 s), which slows its reconnects and this instance's logs. Three
/// gives a passing cause (a lock, a restart) two retries first.
pub const GROUP_FAILURES_BEFORE_CLOSE: u32 = 3;

/// After this many failed checks in a row the instance takes a fresh snapshot and every
/// connection starts over, once per streak of failures. One failure is retried from the same
/// snapshot, which loses nothing; but a check that keeps failing (a backlog past the statement
/// timeout) would retry with more rows each time and never send a cursor again.
pub const FAILED_CHECKS_BEFORE_RESTART: u32 = 2;

/// What a feed connection asks of the check task. Commands are applied in order at the start
/// of the next check.
#[derive(Debug)]
pub enum Command {
    /// A new connection, before its first subscribe. `queue` comes from [`queue`], and it is
    /// the queue's only sender: the connection keeps no clone. The queue keeps its last place
    /// for the end the task decides (`Outbound::Slow` or `Outbound::Failed`); and the connection learns that
    /// the task dropped it when this sender is gone. What the connection sends itself
    /// (`hello`, `going_away`, a close) it writes to the socket directly; everything after
    /// `hello` that the task decides comes through the queue, in order.
    Register {
        conn: ConnectionId,
        tenant: TenantId,
        caller: Caller,
        queue: mpsc::Sender<Outbound>,
    },
    /// A mount's `subscribe`, with its cursor already parsed.
    Subscribe {
        conn: ConnectionId,
        folders: Vec<FsPath>,
        cursor: FeedSnapshot,
    },
    Unsubscribe {
        conn: ConnectionId,
        folders: Vec<FsPath>,
    },
    /// The mount sent a cursor that is not a snapshot. Like a check's start-over, the
    /// connection's folders and pending subscribes are dropped, and `start_over` is queued
    /// after what the queue holds already.
    StartOver { conn: ConnectionId },
    /// The connection closed; its queue is dropped.
    Drop { conn: ConnectionId },
}

/// One item of a connection's queue.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// A serialized `ServerMessage`, sent as one text frame. The bytes are shared: a frame
    /// serialized once is queued on every connection that gets it.
    Frame(Utf8Bytes),
    /// The check's `cursor`, serialized by the connection just before it writes it: its
    /// `age_ms` is the time since `taken_at` then, so the wait in this queue behind the
    /// check's other frames, and behind a slow write, is part of it (decision 8).
    Cursor { cursor: String, taken_at: Instant },
    /// The queue was full: the connection is dropped from the hub and gets nothing more. Close
    /// it with 1013 (`close_code::TRY_AGAIN_LATER`).
    Slow,
    /// This connection's lines failed `GROUP_FAILURES_BEFORE_CLOSE` checks in a row: it is
    /// dropped from the hub. Close it with 1011 (`close_code::INTERNAL`).
    Failed,
}

/// A connection's queue. It holds one item more than `SEND_QUEUE_MESSAGES`, the room for the
/// end the task decides (`Outbound::Slow` when the messages fill it, `Outbound::Failed`), so an
/// end always fits. The sender goes to the check task in `Command::Register` and is never
/// cloned: another sender could take the place kept for the end, and would keep the queue open
/// after the task dropped the connection.
pub fn queue() -> (mpsc::Sender<Outbound>, mpsc::Receiver<Outbound>) {
    mpsc::channel(SEND_QUEUE_MESSAGES + 1)
}

/// The instance's feed: the inbox of its check task and its last finished snapshot.
pub struct Feed {
    inbox: mpsc::UnboundedSender<Command>,
    task: Mutex<Option<CheckTask>>,
    snapshot: Arc<watch::Sender<Option<FeedSnapshot>>>,
    /// The connections this instance serves now, against `feed.max_connections`.
    open: Arc<AtomicUsize>,
    next_connection: AtomicU64,
    /// Cancelled when the instance starts to drain: every connection says `going_away`.
    draining: CancellationToken,
}

/// A place among the instance's `feed.max_connections`, given back when dropped.
#[derive(Debug)]
pub struct Admission {
    open: Arc<AtomicUsize>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Default for Feed {
    fn default() -> Self {
        Self::new()
    }
}

impl Feed {
    pub fn new() -> Self {
        let (inbox, commands) = mpsc::unbounded_channel();
        let snapshot = Arc::new(watch::Sender::new(None));
        let task = CheckTask {
            inbox: commands,
            snapshot: snapshot.clone(),
            hub: Hub::new(),
            queues: HashMap::new(),
            pending: Vec::new(),
            start_overs: Vec::new(),
            group_failures: HashMap::new(),
            failed_checks: 0,
        };
        Self {
            inbox,
            task: Mutex::new(Some(task)),
            snapshot,
            open: Arc::new(AtomicUsize::new(0)),
            next_connection: AtomicU64::new(0),
            draining: CancellationToken::new(),
        }
    }

    /// A place for one more connection, or `None` at `max` (0 refuses every connection).
    pub fn admit(&self, max: usize) -> Option<Admission> {
        let before = self.open.fetch_add(1, Ordering::Relaxed);
        // Dropped at once when refused, which gives the place back.
        let admission = Admission {
            open: self.open.clone(),
        };
        (before < max).then_some(admission)
    }

    /// The connections that hold an admission now.
    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::Relaxed)
    }

    /// A new id, unique on this instance.
    pub fn connection_id(&self) -> ConnectionId {
        ConnectionId(self.next_connection.fetch_add(1, Ordering::Relaxed))
    }

    /// Starts the drain: every connection, open now or later, sends `going_away {drain}`
    /// and closes with 1001.
    pub fn start_drain(&self) {
        self.draining.cancel();
    }

    /// Cancelled once the drain started.
    pub fn draining(&self) -> &CancellationToken {
        &self.draining
    }

    /// Queues a command for the next check. After the task stopped, it is dropped.
    pub fn send(&self, command: Command) {
        let _ = self.inbox.send(command);
    }

    /// The check task, once: `spawn` takes it, or a test that drives checks itself.
    pub fn take_task(&self) -> Option<CheckTask> {
        self.task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// The cursor `hello` carries (decision 12): the last finished check's snapshot, or, when
    /// the instance has none, the database's snapshot now, which becomes its starting one.
    pub async fn hello_cursor(&self, pool: &PgPool) -> AppResult<FeedSnapshot> {
        if let Some(held) = self.snapshot.borrow().clone() {
            return Ok(held);
        }
        let current = FeedSnapshot::current(pool).await?;
        let mut chosen = current.clone();
        self.snapshot.send_if_modified(|held| match held {
            Some(other) => {
                chosen = other.clone();
                false
            }
            None => {
                *held = Some(current);
                true
            }
        });
        Ok(chosen)
    }
}

/// The check task's own state: the hub, every connection's queue, and the subscribes waiting
/// for a check.
pub struct CheckTask {
    inbox: mpsc::UnboundedReceiver<Command>,
    snapshot: Arc<watch::Sender<Option<FeedSnapshot>>>,
    hub: Hub,
    queues: HashMap<ConnectionId, mpsc::Sender<Outbound>>,
    /// In arrival order; a failed check keeps them, ahead of later ones.
    pending: Vec<PendingSubscribe>,
    /// Connections that sent an unparsable cursor, to answer `start_over`.
    start_overs: Vec<ConnectionId>,
    /// Consecutive failed checks of each (tenant, caller) group that has connections.
    group_failures: HashMap<(TenantId, Caller), u32>,
    /// Checks failed in a row.
    failed_checks: u32,
}

/// Starts the check task; it stops when `stop` is cancelled. The next check starts one
/// interval after the last one started, or at once when that one took longer; checks never
/// overlap.
pub fn spawn(state: AppState, stop: CancellationToken) -> JoinHandle<()> {
    let Some(mut task) = state.feed.take_task() else {
        tracing::error!("the feed check task was started twice; the second does nothing");
        return tokio::spawn(async {});
    };
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(state.config.feed.check_interval);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                _ = ticks.tick() => {}
            }
            task.check(&state).await;
        }
    })
}

impl CheckTask {
    pub fn hub(&self) -> &Hub {
        &self.hub
    }

    /// Applies every command waiting in the inbox, in order.
    pub fn drain(&mut self) {
        while let Ok(command) = self.inbox.try_recv() {
            self.apply(command);
        }
        self.record_size();
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::Register {
                conn,
                tenant,
                caller,
                queue,
            } => {
                self.hub.register(conn, tenant, caller);
                self.queues.insert(conn, queue);
            }
            Command::Subscribe {
                conn,
                folders,
                cursor,
            } => self.add_pending(conn, folders, cursor),
            Command::Unsubscribe { conn, folders } => {
                self.hub.unsubscribe(conn, &folders);
                let dropped: HashSet<&FsPath> = folders.iter().collect();
                for pending in self.pending.iter_mut().filter(|p| p.conn == conn) {
                    pending.folders.retain(|folder| !dropped.contains(folder));
                }
                self.pending.retain(|pending| !pending.folders.is_empty());
            }
            Command::StartOver { conn } => {
                if !self.queues.contains_key(&conn) {
                    return;
                }
                self.hub.unsubscribe_all(conn);
                self.pending.retain(|pending| pending.conn != conn);
                self.start_overs.push(conn);
            }
            Command::Drop { conn } => self.drop_connection(conn),
        }
    }

    /// Subscribes of one connection from one cursor merge into one, so they cost one
    /// catch-up.
    fn add_pending(&mut self, conn: ConnectionId, folders: Vec<FsPath>, cursor: FeedSnapshot) {
        if !self.queues.contains_key(&conn) {
            return;
        }
        let same = self
            .pending
            .iter_mut()
            .find(|pending| pending.conn == conn && pending.cursor == cursor);
        match same {
            Some(pending) => pending.folders.extend(folders),
            None => self.pending.push(PendingSubscribe {
                conn,
                folders,
                cursor,
            }),
        }
    }

    fn drop_connection(&mut self, conn: ConnectionId) {
        self.hub.drop_connection(conn);
        self.queues.remove(&conn);
        self.pending.retain(|pending| pending.conn != conn);
        self.start_overs.retain(|asked| *asked != conn);
    }

    /// Answers the start-overs asked for: the instance's snapshot, or a fresh one when it has
    /// none, which becomes its snapshot (decision 12). When none can be taken, they wait for
    /// the next step.
    async fn answer_start_overs(&mut self, state: &AppState) {
        if self.start_overs.is_empty() {
            return;
        }
        let held = self.snapshot.borrow().clone();
        let cursor = match held {
            Some(snapshot) => snapshot,
            None => match FeedSnapshot::current(state.db.pool()).await {
                Ok(snapshot) => {
                    self.snapshot.send_replace(Some(snapshot.clone()));
                    snapshot
                }
                Err(error) => {
                    tracing::warn!(error = %error.report(), "could not take a start_over cursor");
                    return;
                }
            },
        };
        let start_over = frame(&ServerMessage::StartOver {
            cursor: cursor.as_str().to_owned(),
        });
        let asked = std::mem::take(&mut self.start_overs);
        telemetry::count_feed_start_overs(asked.len());
        for conn in asked {
            let Some(queue) = self.queues.get(&conn) else {
                continue;
            };
            if let Pushed::Dropped = push(queue, Outbound::Frame(start_over.clone())) {
                self.drop_connection(conn);
            }
        }
        self.record_size();
    }

    fn record_size(&self) {
        telemetry::set_feed_size(self.hub.connection_count(), self.hub.subscription_count());
    }

    /// One step of the task: the inbox, then a check while some connection has a
    /// subscription or a subscribe waits. A failed check sends nothing and keeps the pending
    /// subscribes; the next one retries from the same snapshot.
    pub async fn check(&mut self, state: &AppState) {
        self.drain();
        self.answer_start_overs(state).await;
        if self.hub.is_empty() && self.pending.is_empty() {
            self.snapshot.send_if_modified(|held| held.take().is_some());
            return;
        }
        let held = self.snapshot.borrow().clone();
        let since = match held {
            Some(snapshot) => snapshot,
            None => match FeedSnapshot::current(state.db.pool()).await {
                Ok(snapshot) => {
                    self.snapshot.send_replace(Some(snapshot.clone()));
                    snapshot
                }
                Err(error) => {
                    tracing::warn!(error = %error.report(), "could not start the feed check");
                    return;
                }
            },
        };
        let pending = self.pending.clone();
        match run_once(state, &mut self.hub, &since, pending).await {
            Ok(outcome) if outcome.over_limit => {
                self.failed_checks = 0;
                tracing::warn!(
                    limit = state.config.feed.check_row_limit,
                    "the feed check is over its row limit; every connection starts over"
                );
                self.restart(state, Some(outcome.snapshot)).await;
            }
            Ok(outcome) => {
                self.failed_checks = 0;
                self.pending.clear();
                let start_overs = self.weigh_failures(&outcome);
                let kept = (!self.hub.is_empty()).then(|| outcome.snapshot.clone());
                self.snapshot.send_replace(kept);
                self.deliver(&outcome, &start_overs);
                self.record_size();
            }
            Err(error) => {
                self.failed_checks = self.failed_checks.saturating_add(1);
                // Once per streak of failures: restarting at every further failure would start
                // every connection over each time its resubscribe failed, a storm that feeds
                // the failure. The streak ends with a successful check.
                if self.failed_checks != FAILED_CHECKS_BEFORE_RESTART {
                    tracing::warn!(error = %error.report(), failed_checks = self.failed_checks, "the feed check failed; the next one retries from the same snapshot");
                    return;
                }
                tracing::warn!(error = %error.report(), "the feed check failed again; every connection starts over");
                self.restart(state, None).await;
            }
        }
    }

    /// Every connection starts over from a fresh snapshot (`fresh`, or the database's now):
    /// its folders and pending subscribes are dropped and it gets `start_over`. The mount drops
    /// its trust, subscribes again after a random 0–1 s and lists only on use. When no snapshot
    /// can be taken, nothing changes, and the streak counts one failure short of a restart:
    /// the next failed check tries again. Left at the restart count, the streak would pass it
    /// and never restart, and its checks would fail on with no cursor.
    async fn restart(&mut self, state: &AppState, fresh: Option<FeedSnapshot>) {
        let fresh = match fresh {
            Some(snapshot) => snapshot,
            None => match FeedSnapshot::current(state.db.pool()).await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    tracing::warn!(error = %error.report(), "could not take a fresh feed snapshot");
                    self.failed_checks = FAILED_CHECKS_BEFORE_RESTART - 1;
                    return;
                }
            },
        };
        self.pending.clear();
        self.snapshot.send_replace(Some(fresh));
        let conns: Vec<ConnectionId> = self.queues.keys().copied().collect();
        for conn in conns {
            self.hub.unsubscribe_all(conn);
            if !self.start_overs.contains(&conn) {
                self.start_overs.push(conn);
            }
        }
        self.answer_start_overs(state).await;
    }

    /// Counts each group's consecutive failed checks: a group read again starts over at 0, a
    /// group with no connection left is forgotten. A group counts once per check, even when
    /// its catch-up and the check's read both failed. A failed group's connections are
    /// answered `start_over` (returned), or, at `GROUP_FAILURES_BEFORE_CLOSE`, every
    /// connection of the group is closed with 1011. Each failure is logged once, with the
    /// tenant and the error's kind only.
    fn weigh_failures(&mut self, outcome: &CheckOutcome) -> HashSet<ConnectionId> {
        for (tenant, caller) in &outcome.groups_read {
            self.group_failures.remove(&(*tenant, caller.clone()));
        }
        let mut start_overs = HashSet::new();
        let mut counted: HashSet<(TenantId, &Caller)> = HashSet::new();
        for group in &outcome.failed_groups {
            if !counted.insert((group.tenant, &group.caller)) {
                start_overs.extend(group.conns.iter().copied());
                continue;
            }
            tracing::warn!(tenant = %group.tenant, sqlstate = %group.sqlstate, "a feed group's reads failed");
            let key = (group.tenant, group.caller.clone());
            let failures = self.group_failures.entry(key.clone()).or_default();
            *failures += 1;
            if *failures < GROUP_FAILURES_BEFORE_CLOSE {
                start_overs.extend(group.conns.iter().copied());
                continue;
            }
            self.group_failures.remove(&key);
            for conn in self.hub.connections_of(group.tenant, &group.caller) {
                if let Some(queue) = self.queues.get(&conn) {
                    end(queue, Outbound::Failed);
                }
                self.drop_connection(conn);
            }
        }
        let hub = &self.hub;
        self.group_failures
            .retain(|(tenant, caller), _| !hub.connections_of(*tenant, caller).is_empty());
        start_overs
    }

    /// Queues each connection's frames: its lines (catch-up lines first), its `confirmed`,
    /// a `start_over`, then the check's `cursor`. A `lines` frame is serialized once per
    /// caller and list of lines; the `cursor` is serialized by each connection as it writes it
    /// (`Outbound::Cursor`). A connection whose queue is full gets `Slow` and is dropped; one
    /// whose queue is gone is dropped silently.
    fn deliver(&mut self, outcome: &CheckOutcome, failed: &HashSet<ConnectionId>) {
        let cursor = Outbound::Cursor {
            cursor: outcome.snapshot.as_str().to_owned(),
            taken_at: outcome.taken_at,
        };
        let mut start_overs: HashSet<ConnectionId> = outcome.start_overs.iter().copied().collect();
        start_overs.extend(failed);
        // Counted here, once each: an over-limit check counts its start-overs in `restart`.
        telemetry::count_feed_start_overs(start_overs.len());
        let mut lines_frames: HashMap<&Caller, Vec<(&[Line], Utf8Bytes)>> = HashMap::new();
        let mut dropped = Vec::new();
        for (conn, queue) in &self.queues {
            let mut frames = Vec::new();
            if let (Some(lines), Some((_, caller))) =
                (outcome.lines.get(conn), self.hub.connection(*conn))
            {
                frames.push(Outbound::Frame(lines_frame(
                    &mut lines_frames,
                    caller,
                    lines,
                )));
            }
            for (_, folders, refused) in outcome.confirmed.iter().filter(|c| c.0 == *conn) {
                frames.push(Outbound::Frame(frame(&ServerMessage::Confirmed {
                    folders: folders.clone(),
                    refused: refused.clone(),
                })));
            }
            if start_overs.contains(conn) {
                frames.push(Outbound::Frame(frame(&ServerMessage::StartOver {
                    cursor: outcome.snapshot.as_str().to_owned(),
                })));
            }
            frames.push(cursor.clone());
            for item in frames {
                if let Pushed::Dropped = push(queue, item) {
                    dropped.push(*conn);
                    break;
                }
            }
        }
        for conn in dropped {
            self.drop_connection(conn);
        }
    }
}

/// The `lines` frame for `lines`, serialized once for equal lines of one caller: connections
/// of one caller with the same folders share the bytes.
fn lines_frame<'o>(
    cache: &mut HashMap<&'o Caller, Vec<(&'o [Line], Utf8Bytes)>>,
    caller: &'o Caller,
    lines: &'o [Line],
) -> Utf8Bytes {
    let built = cache.entry(caller).or_default();
    if let Some((_, bytes)) = built.iter().find(|(held, _)| *held == lines) {
        return bytes.clone();
    }
    let bytes = frame(&ServerMessage::Lines {
        lines: lines.to_vec(),
    });
    built.push((lines, bytes.clone()));
    bytes
}

/// One serialized message, as the text frame a connection sends.
pub(crate) fn frame(message: &ServerMessage) -> Utf8Bytes {
    // Feed messages hold only strings, numbers and paths: serializing them cannot fail.
    Utf8Bytes::from(serde_json::to_string(message).unwrap_or_default())
}

enum Pushed {
    Sent,
    /// Full (it got `Slow`) or gone: drop the connection.
    Dropped,
}

fn push(queue: &mpsc::Sender<Outbound>, item: Outbound) -> Pushed {
    // The last place is kept for an end.
    if queue.capacity() <= 1 {
        end(queue, Outbound::Slow);
        return Pushed::Dropped;
    }
    match queue.try_send(item) {
        Ok(()) => Pushed::Sent,
        Err(TrySendError::Full(_)) => {
            end(queue, Outbound::Slow);
            Pushed::Dropped
        }
        Err(TrySendError::Closed(_)) => Pushed::Dropped,
    }
}

/// Queues the end of a connection in the place `push` keeps free: a frame never takes the
/// last place, so the end fits unless the connection was ended already or is gone.
fn end(queue: &mpsc::Sender<Outbound>, how: Outbound) {
    let _ = queue.try_send(how);
}
