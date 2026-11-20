//! The feed state every cache of the mount reads, and the feed task writes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;

use super::in_flight::{Asks, InFlight, InFlightGuard};
use super::state::{FeedState, FolderStatus};
use super::trust::{self, RecordFacts};

/// Where the feed connection stands, as the status file shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Connecting, or waiting to connect again after a lost connection or a failed attempt.
    Reconnecting,
    /// `hello` arrived on the current connection.
    Connected,
    /// The server answered the last attempt `503`: it serves no feed now (draining, at its
    /// connection cap, or `feed.max_connections = 0`).
    Refused,
}

impl Link {
    pub fn label(self) -> &'static str {
        match self {
            Link::Reconnecting => "reconnecting",
            Link::Connected => "connected",
            Link::Refused => "refused",
        }
    }
}

/// Whether a cached answer may still be used, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validity {
    Invalid,
    /// Its request was sent within `metadata_freshness`.
    Recent,
    /// Older, and kept valid by the feed for `left` more: a kernel cache of the answer must
    /// end by then (`trust::feed_trust_left`).
    Feed {
        left: Duration,
    },
}

impl Validity {
    pub fn is_valid(self) -> bool {
        self != Validity::Invalid
    }
}

/// What the status file shows about the feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedReport {
    pub link: Link,
    pub folders: usize,
    /// Time since the snapshot of the last `cursor` message; `None` before the first.
    pub cursor_age: Option<Duration>,
    pub trusted_answers: u64,
    pub repeat_requests: u64,
}

/// The mount's feed: its state, the requests in flight that lines can race, and its counters.
/// The state's lock is a leaf: nothing else is locked while it is held, so any cache may
/// consult it under its own lock.
pub struct Feed {
    state: Mutex<FeedState>,
    in_flight: InFlight,
    link: Mutex<Link>,
    trusted_answers: AtomicU64,
    repeat_requests: AtomicU64,
    lines: AtomicU64,
}

impl Feed {
    /// `freshness` is the mount's `metadata_freshness`.
    pub fn new(freshness: Duration) -> Self {
        Self {
            state: Mutex::new(FeedState::new(freshness)),
            in_flight: InFlight::default(),
            link: Mutex::new(Link::Reconnecting),
            trusted_answers: AtomicU64::new(0),
            repeat_requests: AtomicU64::new(0),
            lines: AtomicU64::new(0),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, FeedState> {
        self.state.lock().unwrap()
    }

    pub fn freshness(&self) -> Duration {
        self.state().freshness()
    }

    /// The trust check (`trust::is_valid`, with the time the feed's trust has left) for an answer cached in `folder` (the folder that
    /// holds its path; `None` for a path with no folder in the mount, which only the freshness
    /// window covers).
    pub fn validity(
        &self,
        record: &RecordFacts,
        folder: Option<&FsPath>,
        now: Instant,
    ) -> Validity {
        let state = self.state();
        if now.saturating_duration_since(record.sent_at) < state.freshness() {
            return Validity::Recent;
        }
        let feed_folder = folder.and_then(|folder| state.folder(folder));
        match trust::feed_trust_left(record, feed_folder, &state, now) {
            Some(left) => Validity::Feed { left },
            None => Validity::Invalid,
        }
    }

    /// Whether every change to `folder`'s names reaches this mount as a line at `now`: the
    /// feed keeps an answer asked now valid, and one `metadata_freshness` has passed since
    /// the folder's trust cursor, so no answer from before it (which no line would correct)
    /// is still valid. The NFS backend's folder time rests on it (spec "What the client
    /// caches").
    /// Returns the folder's trust run (`FolderFeed::trust_run`) when it does.
    pub fn vouches_for(&self, folder: &FsPath, now: Instant) -> Option<u64> {
        let state = self.state();
        let feed_folder = state.folder(folder)?;
        if now.saturating_duration_since(feed_folder.trust_cursor_at) < state.freshness() {
            return None;
        }
        let asked_now = RecordFacts {
            sent_at: now,
            is_link: false,
            raced: false,
        };
        trust::feed_trust_left(&asked_now, Some(feed_folder), &state, now)?;
        Some(feed_folder.trust_run)
    }

    /// The mount used `folder` now: its subscription starts or stays (spec "Subscribing").
    pub fn use_folder(&self, folder: &FsPath) {
        self.state().subscribe_on_use(folder, Instant::now());
    }

    /// The mount used `path`: the folder that holds it is used.
    pub fn use_parent(&self, path: &FsPath) {
        if let Some(folder) = path.parent() {
            self.use_folder(&folder);
        }
    }

    pub fn is_subscribed(&self, folder: &FsPath) -> bool {
        self.state().folder(folder).is_some()
    }

    pub fn is_confirmed(&self, folder: &FsPath) -> bool {
        self.state()
            .folder(folder)
            .is_some_and(|folder| matches!(folder.status, FolderStatus::Confirmed { .. }))
    }

    pub fn track(&self, asks: Asks) -> InFlightGuard {
        self.in_flight.track(asks)
    }

    pub fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }

    /// An answer was used past the freshness window because the feed kept it valid.
    pub fn count_trusted(&self, validity: Validity) {
        if matches!(validity, Validity::Feed { .. }) {
            self.trusted_answers.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A request went out for a path in a confirmed folder whose answer the mount had held: a
    /// repeat the feed did not save (the measure of the 1% goal).
    pub fn count_repeat(&self) {
        self.repeat_requests.fetch_add(1, Ordering::Relaxed);
    }

    /// A `lines` message was applied, with `count` lines.
    pub fn count_lines(&self, count: u64) {
        self.lines.fetch_add(count, Ordering::Relaxed);
    }

    /// Lines received so far (a test waits for a line with it).
    pub fn lines_received(&self) -> u64 {
        self.lines.load(Ordering::Relaxed)
    }

    pub fn set_link(&self, link: Link) {
        *self.link.lock().unwrap() = link;
    }

    pub fn report(&self, now: Instant) -> FeedReport {
        let link = *self.link.lock().unwrap();
        let state = self.state();
        let cursor_age = state
            .current
            .as_ref()
            .and_then(|current| current.last_snapshot_at)
            .map(|snapshot_at| now.saturating_duration_since(snapshot_at));
        FeedReport {
            link,
            folders: state.folder_count(),
            cursor_age,
            trusted_answers: self.trusted_answers.load(Ordering::Relaxed),
            repeat_requests: self.repeat_requests.load(Ordering::Relaxed),
        }
    }
}
