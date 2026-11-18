//! The feed task (spec "5. The mount", "Feed task"; decisions 7 and 10): one per mount. It
//! connects, carries the mount's subscriptions over, applies what the server sends, and
//! reconnects. It holds no mount lock while it waits or calls the kernel.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use mindmount_client::{ClientError, FeedConnection};
use mindmount_proto::feed::{GoingAwayReason, MountMessage, ServerMessage, close_code};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::shared::{Feed, Link};
use super::state::in_messages;
use crate::core::{Inner, KernelCall, MountCore};
use crate::notify::KernelNotifier;

/// Opens one feed connection. The mount's own is `Client::open_feed`.
pub type OpenFeed = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<FeedConnection, ClientError>> + Send>>
        + Send
        + Sync,
>;

/// Subscribes and unsubscribes go out at most this often, batched: the server's check
/// interval (spec "Subscribing"), so one check takes each batch.
pub const SUBSCRIBE_INTERVAL: Duration = Duration::from_millis(250);
/// The first wait after a failed attempt; each further failure doubles it (decision 10).
pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest wait between two attempts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// The mount pings the server this often. An instance with no subscription sends no cursor, so
/// the pong is what tells an idle mount its connection is alive.
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// A connection that sends nothing for this long (no `hello`, no cursor, no pong) is taken as
/// lost: two pongs were missed, and it is also 40 times the server's 250 ms cursor interval, so
/// a busy server or a slow network does not trip it. A half-open socket (a cut with no close)
/// ends here. Sending a frame gets the same bound.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(2 * PING_INTERVAL.as_secs());
/// After a drain or a lost connection the mount waits a random time up to this, so the
/// mounts of an instance that went away do not all reconnect at once (decision 10).
pub const MAX_RECONNECT_SPREAD_MS: u64 = 1_000;

/// How a connection that had received `hello` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// `going_away {age}`, then close 1001: the connection reached its age limit, and the
    /// server expects the mount back at once.
    AgeLimit,
    /// A drain, a full queue (1013), a protocol error, or a socket error.
    Lost,
    /// Closed with 1011: the server could not build this token's lines, three checks in a row.
    /// The cause is likely to last, so it backs off like a failed attempt.
    ServerError,
    /// Closed with 1008 (`going_away {token}`): the token passed its `exp`. Until the mount
    /// has a new token, the server refuses it at the upgrade (401), and a token the server's
    /// clock still takes would be closed at once again: it backs off like a failed attempt.
    TokenExpired,
    /// Nothing arrived for `SILENCE_LIMIT`, or a ping or a send stalled that long: the
    /// network or the instance may still be unwell.
    Silent,
}

/// The reconnect delays of decision 10: none after the age limit, a random 0–1 s after any
/// other end, then exponential backoff from 1 s to 30 s while attempts fail. A silent end, a
/// 1011 close and a 1008 close count as failed attempts: each waits the current backoff and
/// doubles it, with no reset, plus the random spread. A path that keeps going silent, or a
/// token the server keeps failing or refusing, reconnects at most once every 30 s or so, the
/// mounts of one instance not all at once, and the server logs as rarely.
#[derive(Debug)]
pub struct Reconnect {
    next_backoff: Duration,
}

impl Default for Reconnect {
    fn default() -> Self {
        Self {
            next_backoff: FIRST_BACKOFF,
        }
    }
}

impl Reconnect {
    /// The wait before the first attempt after a connection that had received `hello` ended.
    /// The backoff starts over after the age limit and a lost connection.
    pub fn after_connection(&mut self, ended: Ended) -> Duration {
        match ended {
            Ended::Silent | Ended::ServerError | Ended::TokenExpired => {
                self.after_failure() + spread()
            }
            Ended::AgeLimit => {
                self.next_backoff = FIRST_BACKOFF;
                Duration::ZERO
            }
            Ended::Lost => {
                self.next_backoff = FIRST_BACKOFF;
                spread()
            }
        }
    }

    /// The wait after an attempt that failed: refused, unreachable, or ended before `hello`.
    pub fn after_failure(&mut self) -> Duration {
        let wait = self.next_backoff;
        self.next_backoff = (wait * 2).min(MAX_BACKOFF);
        wait
    }
}

/// A random wait up to `MAX_RECONNECT_SPREAD_MS`.
fn spread() -> Duration {
    let random = Uuid::new_v4().as_u64_pair().1;
    Duration::from_millis(random % (MAX_RECONNECT_SPREAD_MS + 1))
}

/// The running feed task. Dropping it stops the task without a close frame; `stop` closes the
/// connection with 1000 first.
pub struct FeedTask {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl FeedTask {
    /// Closes the connection (1000, the mount unmounts) and waits for the task to end.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for FeedTask {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// How a connection's session ended.
enum Outcome {
    Stopped,
    /// The connection ended; `connected` is whether `hello` arrived on it.
    Ended {
        connected: bool,
        ended: Ended,
    },
}

/// What woke the session.
enum Event {
    Stop,
    Message(Option<Result<ServerMessage, ClientError>>),
    Flush,
    Ping,
    /// The silence deadline as it stood when the wait began passed.
    Silence,
}

/// Starts the task. It holds the core weakly: once the core is gone, the task ends.
pub(crate) fn spawn(
    core: Weak<Inner>,
    feed: Arc<Feed>,
    notifier: Arc<dyn KernelNotifier>,
    open: OpenFeed,
) -> FeedTask {
    let (stop, stopped) = watch::channel(false);
    let runner = Runner {
        core,
        feed,
        notifier,
        open,
        stopped,
        connection: 0,
    };
    FeedTask {
        stop,
        task: Some(tokio::spawn(runner.run())),
    }
}

struct Runner {
    core: Weak<Inner>,
    feed: Arc<Feed>,
    notifier: Arc<dyn KernelNotifier>,
    open: OpenFeed,
    stopped: watch::Receiver<bool>,
    /// The id of the last connection opened.
    connection: u64,
}

impl Runner {
    async fn run(mut self) {
        let mut reconnect = Reconnect::default();
        let mut wait = Duration::ZERO;
        loop {
            if self.wait_or_stop(wait).await {
                return;
            }
            let attempt = tokio::select! {
                biased;
                _ = self.stopped.changed() => return,
                attempt = (self.open)() => attempt,
            };
            let connection = match attempt {
                Ok(connection) => connection,
                Err(error) => {
                    let refused = error.status() == Some(503);
                    tracing::debug!(%error, "the change feed did not open");
                    self.feed.set_link(if refused {
                        Link::Refused
                    } else {
                        Link::Reconnecting
                    });
                    wait = reconnect.after_failure();
                    continue;
                }
            };
            self.connection += 1;
            let outcome = self.session(connection).await;
            self.feed.set_link(Link::Reconnecting);
            wait = match outcome {
                Outcome::Stopped => return,
                Outcome::Ended {
                    connected: true,
                    ended,
                } => reconnect.after_connection(ended),
                Outcome::Ended {
                    connected: false, ..
                } => reconnect.after_failure(),
            };
        }
    }

    /// Waits `wait`; true when the task was stopped meanwhile.
    async fn wait_or_stop(&mut self, wait: Duration) -> bool {
        if *self.stopped.borrow() {
            return true;
        }
        tokio::select! {
            biased;
            _ = self.stopped.changed() => true,
            () = tokio::time::sleep(wait) => false,
        }
    }

    /// One connection, from `hello` to its end.
    async fn session(&mut self, mut connection: FeedConnection) -> Outcome {
        let resubscribes = {
            let mut state = self.feed.state();
            let resubscribes = state.on_reconnect(self.connection);
            state.on_connect_round_trip(connection.connect_round_trip());
            resubscribes
        };
        let hello = tokio::select! {
            biased;
            _ = self.stopped.changed() => Event::Stop,
            message = tokio::time::timeout(SILENCE_LIMIT, connection.next()) => {
                Event::Message(message.unwrap_or(None))
            }
        };
        let Event::Message(hello) = hello else {
            connection.close(close_code::NORMAL).await;
            return Outcome::Stopped;
        };
        match hello {
            Some(Ok(ServerMessage::Hello {
                cursor,
                max_folders,
                idle_secs,
            })) => {
                self.feed
                    .state()
                    .on_hello(cursor, max_folders, idle_secs, Instant::now());
                self.feed.set_link(Link::Connected);
            }
            Some(Ok(other)) => {
                tracing::warn!(?other, "the change feed did not start with hello");
                return self.protocol_error(connection, false).await;
            }
            Some(Err(error)) => return self.failed(connection, error, None, false).await,
            None => return lost(false),
        }
        let max_folders = self.feed.state().max_folders();
        for (cursor, folders) in in_messages(resubscribes, max_folders) {
            let subscribe = MountMessage::Subscribe { folders, cursor };
            if let Err(ended) = send(&mut connection, subscribe).await {
                return Outcome::Ended {
                    connected: true,
                    ended,
                };
            }
        }
        let mut going_away = None;
        let mut next_flush = tokio::time::Instant::now();
        let mut next_ping = tokio::time::Instant::now() + PING_INTERVAL;
        loop {
            // Every frame `next` reads, a pong included, moves this deadline.
            let silent_at = connection.last_heard() + SILENCE_LIMIT;
            let event = tokio::select! {
                biased;
                _ = self.stopped.changed() => Event::Stop,
                message = connection.next() => Event::Message(message),
                () = tokio::time::sleep_until(silent_at) => Event::Silence,
                () = tokio::time::sleep_until(next_ping) => Event::Ping,
                () = tokio::time::sleep_until(next_flush) => Event::Flush,
            };
            match event {
                Event::Silence => {
                    if connection.last_heard() + SILENCE_LIMIT > tokio::time::Instant::now() {
                        continue;
                    }
                    tracing::debug!("the change feed went silent");
                    return Outcome::Ended {
                        connected: true,
                        ended: Ended::Silent,
                    };
                }
                Event::Ping => {
                    let pinged = tokio::time::timeout(SILENCE_LIMIT, connection.ping()).await;
                    if let Err(ended) = sent(pinged) {
                        return Outcome::Ended {
                            connected: true,
                            ended,
                        };
                    }
                    next_ping = tokio::time::Instant::now() + PING_INTERVAL;
                }
                Event::Stop => {
                    connection.close(close_code::NORMAL).await;
                    return Outcome::Stopped;
                }
                Event::Flush => {
                    if let Err(ended) = self.flush(&mut connection).await {
                        return Outcome::Ended {
                            connected: true,
                            ended,
                        };
                    }
                    next_flush = tokio::time::Instant::now() + SUBSCRIBE_INTERVAL;
                }
                Event::Message(None) => return lost(true),
                Event::Message(Some(Err(error))) => {
                    return self.failed(connection, error, going_away, true).await;
                }
                Event::Message(Some(Ok(message))) => {
                    // A pong read before this message bounds its time on the network (`on_cursor`).
                    self.note_round_trips(&mut connection);
                    let arrived_at = connection.message_arrived_at();
                    if let ServerMessage::GoingAway { reason } = message {
                        going_away = Some(reason);
                        continue;
                    }
                    let Some(core) = self.core.upgrade().map(|inner| MountCore { inner }) else {
                        connection.close(close_code::NORMAL).await;
                        return Outcome::Stopped;
                    };
                    let start_over = matches!(message, ServerMessage::StartOver { .. });
                    let calls = self.apply(&core, message, arrived_at);
                    drop(core);
                    self.call_kernel(calls).await;
                    if start_over {
                        // Every folder is subscribed again from the new cursor, after a random
                        // 0–1 s: an instance that starts every connection over is not met by
                        // all its mounts at once. Nothing is listed here; a folder is listed
                        // when it is used.
                        next_flush = tokio::time::Instant::now() + spread();
                    }
                }
            }
        }
    }

    /// Hands the ping round trips the connection measured, and its ping in flight, to the feed
    /// state.
    fn note_round_trips(&self, connection: &mut FeedConnection) {
        let round_trips = connection.take_ping_round_trips();
        let mut state = self.feed.state();
        for round_trip in round_trips {
            state.on_ping_round_trip(round_trip);
        }
        state.on_ping_in_flight(connection.ping_in_flight_since());
    }

    /// Applies one message that arrived at `arrived_at` (`FeedConnection::message_arrived_at`:
    /// when its check's first frame was read); returns the kernel calls its
    /// lines need, made with no lock held.
    fn apply(
        &self,
        core: &MountCore,
        message: ServerMessage,
        arrived_at: Instant,
    ) -> Vec<KernelCall> {
        let now = Instant::now();
        match message {
            ServerMessage::Lines { lines } => {
                let calls = lines
                    .iter()
                    .flat_map(|line| core.apply_feed_line(line, now))
                    .collect();
                self.feed.count_lines(lines.len() as u64);
                calls
            }
            ServerMessage::Confirmed { folders, refused } => {
                self.feed.state().on_confirmed(&folders, &refused, now);
                Vec::new()
            }
            ServerMessage::Cursor { cursor, age_ms } => {
                let age = Duration::from_millis(age_ms.into());
                // Counted from when its check's first frame was read, not from after this mount
                // handled the frames before it.
                self.feed
                    .state()
                    .on_cursor_read(cursor, age, arrived_at, now);
                Vec::new()
            }
            ServerMessage::StartOver { cursor } => {
                self.feed.state().on_start_over(cursor, now);
                Vec::new()
            }
            ServerMessage::Hello { .. } => {
                tracing::debug!("the change feed sent hello again; ignored");
                Vec::new()
            }
            // Taken by the session loop before `apply`.
            ServerMessage::GoingAway { .. } => Vec::new(),
        }
    }

    /// The kernel takes a folder's lock for `inval_entry`, and a FUSE request in that folder
    /// may be waiting on the mount: the calls run on a blocking thread, with no mount lock held
    /// (spec "Kernel").
    async fn call_kernel(&self, calls: Vec<KernelCall>) {
        if calls.is_empty() {
            return;
        }
        let notifier = Arc::clone(&self.notifier);
        let _ = tokio::task::spawn_blocking(move || {
            for call in calls {
                match call {
                    KernelCall::Entry { parent, name } => notifier.inval_entry(parent, &name),
                    KernelCall::Inode(ino) => notifier.inval_inode(ino),
                }
            }
        })
        .await;
    }

    /// Sends the subscribes and unsubscribes that are due; how the connection ended when a
    /// send failed or stalled.
    async fn flush(&self, connection: &mut FeedConnection) -> Result<(), Ended> {
        let (unsubscribe, subscribes, max_folders) = {
            let mut state = self.feed.state();
            let unsubscribe = state.due_unsubscribes(Instant::now());
            (unsubscribe, state.take_subscribes(), state.max_folders())
        };
        for folders in unsubscribe.chunks(max_folders.max(1)) {
            let message = MountMessage::Unsubscribe {
                folders: folders.to_vec(),
            };
            send(connection, message).await?;
        }
        for (cursor, folders) in in_messages(subscribes, max_folders) {
            let message = MountMessage::Subscribe { folders, cursor };
            send(connection, message).await?;
        }
        Ok(())
    }

    /// The connection failed with `error`. A message the mount cannot read closes it with
    /// 1002; a close right after `going_away {age}` is the age limit; anything else is a lost
    /// connection (spec "Error handling").
    async fn failed(
        &self,
        connection: FeedConnection,
        error: ClientError,
        going_away: Option<GoingAwayReason>,
        connected: bool,
    ) -> Outcome {
        match error {
            ClientError::Decode { .. } | ClientError::FeedProtocol => {
                tracing::warn!(%error, "the change feed sent a message the mount cannot read");
                self.protocol_error(connection, connected).await
            }
            ClientError::FeedClosed { code } => {
                // Answers the server's close frame, so the closing handshake completes.
                connection.close(close_code::NORMAL).await;
                let age_limit = code == Some(close_code::GOING_AWAY)
                    && going_away == Some(GoingAwayReason::Age);
                if age_limit {
                    Outcome::Ended {
                        connected,
                        ended: Ended::AgeLimit,
                    }
                } else if code == Some(close_code::INTERNAL) {
                    Outcome::Ended {
                        connected,
                        ended: Ended::ServerError,
                    }
                } else if code == Some(close_code::POLICY) {
                    Outcome::Ended {
                        connected,
                        ended: Ended::TokenExpired,
                    }
                } else {
                    lost(connected)
                }
            }
            error => {
                tracing::debug!(%error, "the change feed connection ended");
                lost(connected)
            }
        }
    }

    async fn protocol_error(&self, connection: FeedConnection, connected: bool) -> Outcome {
        connection.close(close_code::PROTOCOL).await;
        lost(connected)
    }
}

/// Sends `message` within `SILENCE_LIMIT`; how the connection ended when it could not.
async fn send(connection: &mut FeedConnection, message: MountMessage) -> Result<(), Ended> {
    sent(tokio::time::timeout(SILENCE_LIMIT, connection.send(message)).await)
}

/// A send or a ping bounded by `SILENCE_LIMIT`: one that stalled that long is a silent end,
/// which backs off (the network or the instance may be unwell); a socket error is a lost
/// connection.
fn sent<E>(result: Result<Result<(), E>, tokio::time::error::Elapsed>) -> Result<(), Ended> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(Ended::Lost),
        Err(_) => Err(Ended::Silent),
    }
}

fn lost(connected: bool) -> Outcome {
    Outcome::Ended {
        connected,
        ended: Ended::Lost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_age_limit_reconnects_at_once_and_anything_else_within_a_second() {
        let mut reconnect = Reconnect::default();
        assert_eq!(reconnect.after_connection(Ended::AgeLimit), Duration::ZERO);
        for _ in 0..20 {
            assert!(reconnect.after_connection(Ended::Lost) <= Duration::from_secs(1));
        }
    }

    #[test]
    fn failures_back_off_from_1s_to_30s_and_a_connection_starts_over() {
        let mut reconnect = Reconnect::default();
        let waits: Vec<u64> = (0..7)
            .map(|_| reconnect.after_failure().as_secs())
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
        reconnect.after_connection(Ended::AgeLimit);
        assert_eq!(reconnect.after_failure(), FIRST_BACKOFF);
    }

    /// A 1011 close, a 1008 close and a silent end each double the backoff, with no reset,
    /// plus the random 0–1 s.
    #[test]
    fn server_error_token_expiry_and_silence_double_the_backoff_with_a_spread() {
        for ended in [Ended::ServerError, Ended::TokenExpired, Ended::Silent] {
            let mut reconnect = Reconnect::default();
            let waits: Vec<u64> = (0..7)
                .map(|_| reconnect.after_connection(ended).as_millis())
                .map(|millis| u64::try_from(millis).unwrap())
                .collect();
            for (wait, backoff) in waits.iter().zip([1, 2, 4, 8, 16, 30, 30]) {
                let least = backoff * 1_000;
                assert!(
                    (least..=least + MAX_RECONNECT_SPREAD_MS).contains(wait),
                    "{ended:?}: {waits:?}"
                );
            }
            assert!(reconnect.after_connection(Ended::Lost) <= Duration::from_secs(1));
            assert_eq!(reconnect.after_failure(), FIRST_BACKOFF);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_send_or_ping_is_a_silent_end_and_a_socket_error_a_lost_one() {
        let stalled =
            tokio::time::timeout(SILENCE_LIMIT, std::future::pending::<Result<(), ()>>()).await;
        assert_eq!(sent::<()>(Ok(Ok(()))), Ok(()));
        assert_eq!(sent(Ok(Err(()))), Err(Ended::Lost));
        assert_eq!(sent(stalled), Err(Ended::Silent));
    }
}
