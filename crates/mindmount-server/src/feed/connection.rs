//! One feed websocket (spec Design §2, "The wire", and §3, "Connection lifetime"). The
//! connection writes `hello`, registers with the check task, then forwards the mount's
//! messages to the task and the task's frames to the mount, until it ends: at its age, at the
//! token's `exp`, at a drain, when its queue fills, at a protocol error, or when the mount
//! goes. Whatever ends it, the check task is told to drop it.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use mindmount_proto::feed::{GoingAwayReason, MountMessage, ServerMessage, close_code};
use mindmount_proto::path::{FsPath, MAX_PATH_BYTES};
use rand::RngExt;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::auth::Caller;
use crate::config::FeedConfig;
use crate::feed::hub::ConnectionId;
use crate::feed::rows::FeedSnapshot;
use crate::feed::task::{Admission, Command, Feed, Outbound, frame, queue};
use crate::store::ids::TenantId;
use crate::telemetry;

/// How long the closing frames may take to reach the mount, and its close to come back.
/// A mount that does not read gets no more time than this.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Room in a mount message for JSON around the folders and for the cursor.
const MESSAGE_OVERHEAD_BYTES: usize = 64 * 1024;
/// A path in JSON: quotes, a comma, and escapes (`"` and `\` take two bytes each).
const FOLDER_JSON_BYTES: usize = 2 * MAX_PATH_BYTES + 3;

/// The largest message a mount may send: a subscribe of `max_folders` of the longest paths.
/// A larger one ends the connection.
pub fn max_message_bytes(config: &FeedConfig) -> usize {
    config
        .max_folders
        .saturating_mul(FOLDER_JSON_BYTES)
        .saturating_add(MESSAGE_OVERHEAD_BYTES)
}

/// A connection the route accepted: who it serves, its `hello` cursor, and its place among
/// the instance's connections.
pub struct Accepted {
    pub tenant: TenantId,
    pub caller: Caller,
    /// The token's `exp`: the connection closes with 1008 then.
    pub expires_at: Option<SystemTime>,
    pub hello: FeedSnapshot,
    pub admission: Admission,
}

/// Why a connection ends, and so what it sends last.
enum End {
    /// The mount closed it, or the socket failed: nothing more to say.
    Gone,
    /// `going_away {reason}`, then the reason's close code.
    GoingAway(GoingAwayReason),
    /// The mount sent a message that is not one of the feed's: 1002.
    Protocol,
    /// The instance could not answer the mount (a database error, or this token's lines
    /// failed `GROUP_FAILURES_BEFORE_CLOSE` checks in a row): 1011.
    Failed,
}

impl End {
    fn close_code(&self) -> Option<u16> {
        match self {
            Self::Gone => None,
            Self::GoingAway(GoingAwayReason::Age | GoingAwayReason::Drain) => {
                Some(close_code::GOING_AWAY)
            }
            Self::GoingAway(GoingAwayReason::Token) => Some(close_code::POLICY),
            Self::GoingAway(GoingAwayReason::Slow) => Some(close_code::TRY_AGAIN_LATER),
            Self::Protocol => Some(close_code::PROTOCOL),
            Self::Failed => Some(close_code::INTERNAL),
        }
    }
}

/// The end the check task queued before it let go of a connection whose write is blocked:
/// `Failed` (1011) when it is there, `Slow` (1013) otherwise. The connection ends either way,
/// so the frames read past here are dropped.
fn closed_queue_end(queue: &mut mpsc::Receiver<Outbound>) -> End {
    while let Ok(item) = queue.try_recv() {
        if item == Outbound::Failed {
            return End::Failed;
        }
    }
    End::GoingAway(GoingAwayReason::Slow)
}

/// The check's `cursor`, serialized as it is written: `age_ms` counts from the snapshot to now,
/// the wait in the connection's queue and behind its earlier writes included (decision 8).
fn cursor_frame(cursor: String, taken_at: std::time::Instant) -> Utf8Bytes {
    let age_ms = u32::try_from(taken_at.elapsed().as_millis()).unwrap_or(u32::MAX);
    frame(&ServerMessage::Cursor { cursor, age_ms })
}

/// Serves one feed websocket until it ends.
pub async fn serve(state: AppState, socket: WebSocket, accepted: Accepted) {
    let conn = state.feed.connection_id();
    let registered = Registered {
        feed: state.feed.clone(),
        conn,
    };
    let Accepted {
        tenant,
        caller,
        expires_at,
        hello,
        admission,
    } = accepted;
    let mut connection = Connection {
        budget: Budget::new(&state.config.feed),
        state,
        socket,
        conn,
    };
    let end = connection.run(tenant, caller, expires_at, hello).await;
    // Out of the hub and out of the count before the close, which a slow mount may hold up.
    drop(registered);
    drop(admission);
    connection.close(end).await;
}

/// Tells the check task to drop the connection however it ends, a panic included.
struct Registered {
    feed: Arc<Feed>,
    conn: ConnectionId,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.feed.send(Command::Drop { conn: self.conn });
    }
}

struct Connection {
    state: AppState,
    socket: WebSocket,
    conn: ConnectionId,
    budget: Budget,
}

/// What woke the connection.
enum Event {
    End(End),
    Queued(Option<Outbound>),
    Refilled,
    Received(Option<Result<Message, axum::Error>>),
}

impl Connection {
    async fn run(
        &mut self,
        tenant: TenantId,
        caller: Caller,
        expires_at: Option<SystemTime>,
        hello: FeedSnapshot,
    ) -> End {
        let config = &self.state.config.feed;
        let hello = ServerMessage::Hello {
            cursor: hello.as_str().to_owned(),
            max_folders: u32::try_from(config.max_folders).unwrap_or(u32::MAX),
            idle_secs: u32::try_from(config.idle.as_secs()).unwrap_or(u32::MAX),
        };
        let age_ends = Instant::now() + random_age(config);
        let token_ends = expires_at
            .map(|at| Instant::now() + at.duration_since(SystemTime::now()).unwrap_or_default());
        if self.write(frame(&hello)).await.is_err() {
            return End::Gone;
        }
        let (sender, mut queue) = queue();
        self.state.feed.send(Command::Register {
            conn: self.conn,
            tenant,
            caller,
            queue: sender,
        });
        let draining = self.state.feed.draining().clone();
        loop {
            let event = self
                .next_event(&mut queue, &draining, age_ends, token_ends)
                .await;
            let handled = match event {
                Event::End(end) => Err(end),
                Event::Queued(Some(Outbound::Frame(bytes))) => {
                    self.write_watched(bytes, &mut queue, &draining).await
                }
                Event::Queued(Some(Outbound::Cursor { cursor, taken_at })) => {
                    let bytes = cursor_frame(cursor, taken_at);
                    self.write_watched(bytes, &mut queue, &draining).await
                }
                Event::Queued(Some(Outbound::Slow)) => Err(End::GoingAway(GoingAwayReason::Slow)),
                Event::Queued(Some(Outbound::Failed)) => Err(End::Failed),
                // The check task stopped: the instance is going away.
                Event::Queued(None) => Err(End::GoingAway(GoingAwayReason::Drain)),
                Event::Refilled => Ok(()),
                Event::Received(message) => self.receive(message).await,
            };
            if let Err(end) = handled {
                return end;
            }
        }
    }

    async fn next_event(
        &mut self,
        queue: &mut mpsc::Receiver<Outbound>,
        draining: &CancellationToken,
        age_ends: Instant,
        token_ends: Option<Instant>,
    ) -> Event {
        self.budget.refresh(Instant::now());
        let spent = self.budget.is_spent();
        let refills_at = self.budget.refills_at;
        let token_expired = async {
            match token_ends {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = draining.cancelled() => Event::End(End::GoingAway(GoingAwayReason::Drain)),
            () = token_expired => Event::End(End::GoingAway(GoingAwayReason::Token)),
            () = sleep_until(age_ends) => Event::End(End::GoingAway(GoingAwayReason::Age)),
            item = queue.recv() => Event::Queued(item),
            () = sleep_until(refills_at), if spent => Event::Refilled,
            message = self.socket.recv(), if !spent => Event::Received(message),
        }
    }

    /// A frame of the check task. While the mount does not read, the write waits; meanwhile
    /// the check task may find the queue full and drop the connection (it sends `Slow` and
    /// lets go of the queue's sender), or the drain may start. Either ends the connection
    /// without waiting for the mount.
    async fn write_watched(
        &mut self,
        bytes: Utf8Bytes,
        queue: &mut mpsc::Receiver<Outbound>,
        draining: &CancellationToken,
    ) -> Result<(), End> {
        let look_again = self.state.config.feed.check_interval;
        let send = self.socket.send(Message::Text(bytes));
        tokio::pin!(send);
        loop {
            tokio::select! {
                biased;
                sent = &mut send => {
                    return match sent {
                        Ok(()) => {
                            telemetry::count_feed_frames(1);
                            Ok(())
                        }
                        Err(_) => Err(End::Gone),
                    };
                }
                () = draining.cancelled() => return Err(End::GoingAway(GoingAwayReason::Drain)),
                () = tokio::time::sleep(look_again) => {
                    if queue.is_closed() {
                        return Err(closed_queue_end(queue));
                    }
                }
            }
        }
    }

    /// A frame the connection says itself: only `hello`, before anything is queued, and the
    /// closing frames, which `close` bounds by `CLOSE_TIMEOUT`.
    async fn write(&mut self, bytes: Utf8Bytes) -> Result<(), End> {
        self.socket
            .send(Message::Text(bytes))
            .await
            .map_err(|_| End::Gone)?;
        telemetry::count_feed_frames(1);
        Ok(())
    }

    async fn receive(&mut self, message: Option<Result<Message, axum::Error>>) -> Result<(), End> {
        let text = match message {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => return Ok(()),
            Some(Ok(Message::Binary(_))) => return Err(End::Protocol),
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(End::Gone),
        };
        let Ok(message) = serde_json::from_str::<MountMessage>(text.as_str()) else {
            return Err(End::Protocol);
        };
        if names_too_many_folders(&message, &self.state.config.feed) {
            return Err(End::Protocol);
        }
        match message {
            MountMessage::Subscribe { folders, cursor } => {
                self.budget.spend(folders.len());
                self.subscribe(folders, &cursor).await
            }
            MountMessage::Unsubscribe { folders } => {
                self.budget.spend(folders.len());
                self.state.feed.send(Command::Unsubscribe {
                    conn: self.conn,
                    folders,
                });
                Ok(())
            }
        }
    }

    /// Queues the subscribe for the next check, or, when its cursor is not a snapshot, asks
    /// the check task for a `start_over` (decision 12) and queues nothing.
    async fn subscribe(&mut self, folders: Vec<FsPath>, cursor: &str) -> Result<(), End> {
        let parsed = FeedSnapshot::parse(self.state.db.pool(), cursor).await;
        let command = match parsed {
            Ok(Some(cursor)) => Command::Subscribe {
                conn: self.conn,
                folders,
                cursor,
            },
            Ok(None) => Command::StartOver { conn: self.conn },
            Err(error) => return Err(failed(error)),
        };
        self.state.feed.send(command);
        Ok(())
    }

    /// Says why the connection ends, if it can within `CLOSE_TIMEOUT`, then waits for the
    /// mount's close.
    async fn close(mut self, end: End) {
        let code = end.close_code();
        let closing = async {
            if let End::GoingAway(reason) = end {
                self.write(frame(&ServerMessage::GoingAway { reason }))
                    .await?;
            }
            if let Some(code) = code {
                let close = Message::Close(Some(CloseFrame {
                    code,
                    reason: Utf8Bytes::default(),
                }));
                self.socket.send(close).await.map_err(|_| End::Gone)?;
            }
            // Reading on sends the answer to a mount's close, and waits for the mount's
            // answer to ours.
            while let Some(Ok(_)) = self.socket.recv().await {}
            Ok::<(), End>(())
        };
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, closing).await;
    }
}

/// A message may name this many times `max_folders`. A subscribe past `max_folders` is
/// answered folder by folder with `limit`, so a mount that is slightly over still gets its
/// refusals; the factor only ends a message made to cost work.
const MESSAGE_FOLDERS_FACTOR: usize = 2;

/// Whether a mount message names more than `MESSAGE_FOLDERS_FACTOR` times `max_folders`
/// folders, which ends the connection with a protocol error. The budget and the check task
/// would otherwise work on every folder before any limit applies.
fn names_too_many_folders(message: &MountMessage, config: &FeedConfig) -> bool {
    let named = match message {
        MountMessage::Subscribe { folders, .. } | MountMessage::Unsubscribe { folders } => {
            folders.len()
        }
    };
    named > config.max_folders.saturating_mul(MESSAGE_FOLDERS_FACTOR)
}

fn failed(error: crate::error::AppError) -> End {
    tracing::warn!(error = %error.report(), "a feed connection could not answer its mount");
    End::Failed
}

/// A random age between the two settings, so connections opened together do not all
/// reconnect together.
fn random_age(config: &FeedConfig) -> Duration {
    rand::rng().random_range(config.connection_age_min..=config.connection_age_max)
}

/// What one connection may put in the check task's inbox, which is unbounded: about
/// `max_folders` folders per check interval. A connection past it stops reading its socket
/// until the next interval, so a mount that sends too fast is slowed, not refused.
struct Budget {
    full: usize,
    left: usize,
    window: Duration,
    refills_at: Instant,
}

impl Budget {
    fn new(config: &FeedConfig) -> Self {
        let full = config.max_folders.max(1);
        Self {
            full,
            left: full,
            window: config.check_interval,
            refills_at: Instant::now() + config.check_interval,
        }
    }

    fn refresh(&mut self, now: Instant) {
        if now >= self.refills_at {
            self.left = self.full;
            self.refills_at = now + self.window;
        }
    }

    fn is_spent(&self) -> bool {
        self.left == 0
    }

    /// A message counts as one folder at least.
    fn spend(&mut self, folders: usize) {
        self.left = self.left.saturating_sub(folders.max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscribe(folders: usize) -> MountMessage {
        MountMessage::Subscribe {
            folders: vec![FsPath::root(); folders],
            cursor: String::new(),
        }
    }

    fn config(max_folders: usize) -> FeedConfig {
        FeedConfig {
            max_folders,
            ..FeedConfig::default()
        }
    }

    #[test]
    fn a_message_naming_up_to_twice_max_folders_is_accepted_and_one_more_is_not() {
        assert!(!names_too_many_folders(&subscribe(6), &config(3)));
        assert!(names_too_many_folders(&subscribe(7), &config(3)));
        let unsubscribe = MountMessage::Unsubscribe {
            folders: vec![FsPath::root(); 7],
        };
        assert!(names_too_many_folders(&unsubscribe, &config(3)));
    }
}
