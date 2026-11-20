//! Which folders the mount subscribed, on which connection and from which cursor (spec "5. The
//! mount", "Subscribing"; decisions 5, 7 and 12).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use mindmount_proto::feed::{EndReason, RefuseReason, Refused};
use mindmount_proto::path::FsPath;

/// `subscribes` with no message naming more than `max_folders` folders: a larger one is split
/// into several from the same cursor, which the server treats as one (its subscribes from one
/// cursor merge).
pub fn in_messages(subscribes: Vec<Subscribe>, max_folders: usize) -> Vec<Subscribe> {
    let size = max_folders.max(1);
    subscribes
        .into_iter()
        .flat_map(|(cursor, folders)| {
            folders
                .chunks(size)
                .map(|part| (cursor.clone(), part.to_vec()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Folders subscribed at once, until `hello` names the server's `max_folders`.
pub const DEFAULT_MAX_FOLDERS: usize = 2_000;
/// A subscription ends this long after its folder's last use, until `hello` names the server's
/// `idle_secs`.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(20);

/// The ping round trips a connection keeps; the largest bounds a cursor's time on the network.
/// Several, so one fast ping after a slow one does not shrink the margin while the network may
/// still be slow.
pub const ROUND_TRIPS_KEPT: usize = 4;

/// A folder refused `not_visible` is subscribed again at a use this long after the refusal,
/// not sooner. A folder this mount just created may reach the server's subscribe before its
/// create commits (the server confirms only folders the token's stat shows): it must not stay
/// untrusted for good, yet a folder the token cannot see is asked about at most once per
/// second, about one freshness window, at no more cost than the 1 s rule's own stats.
pub const NOT_VISIBLE_RETRY: Duration = Duration::from_secs(1);

/// One `subscribe` message: the cursor its catch-up starts from, and its folders.
pub type Subscribe = (String, Vec<FsPath>);

/// Where a folder's subscription stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderStatus {
    /// Waiting to be sent, or sent and not yet confirmed.
    Requested,
    /// The connection `connection` confirmed it after its catch-up: every row after the
    /// folder's trust cursor reached the mount through that connection.
    Confirmed { connection: u64 },
    /// The server refused it; it stays on the 1 s rule until its use starts afresh (it went
    /// idle or was dropped, and is used again).
    Refused,
    /// The server refused it `not_visible` at `since`: missing or unreadable for this token.
    /// It stays on the 1 s rule, and a use `NOT_VISIBLE_RETRY` after `since` subscribes it
    /// again.
    NotVisible { since: Instant },
}

impl FolderStatus {
    /// Refused either way: the server does not hold it, and it gets no `subscribe` until it
    /// is used afresh (or, `NotVisible`, again after `NOT_VISIBLE_RETRY`).
    fn is_refused(self) -> bool {
        matches!(self, Self::Refused | Self::NotVisible { .. })
    }
}

/// One folder's subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderFeed {
    /// The cursor the mount held at the folder's first use since its subscription began
    /// (decision 5): its catch-up starts there at the latest.
    pub trust_cursor: String,
    /// When the mount received `trust_cursor`: an answer to a request sent after this read a
    /// state no older than the cursor's snapshot.
    pub trust_cursor_at: Instant,
    pub status: FolderStatus,
    pub last_use: Instant,
    /// Names this run of the folder's trust: a new number whenever its trust starts again
    /// from a new cursor (a new subscription, a `start_over`, a use after `not_visible`), so a
    /// reader can tell that changes in between may have reached it as no line.
    pub trust_run: u64,
}

/// One websocket connection's feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionFeed {
    pub id: u64,
    /// The last cursor received on this connection (`hello` or `cursor`): folders confirmed
    /// here have every row up to it, so they resubscribe from it after a reconnect.
    pub last_cursor: Option<String>,
    /// When the snapshot of the last `cursor` message was taken, at the latest: its arrival −
    /// `age_ms` − the longest the message may have spent on the network (`max_network_delay`,
    /// decision 8). `age_ms` covers the server's side, up to the write; the network time is
    /// the mount's to bound. `None` until the first `cursor` message.
    pub last_snapshot_at: Option<Instant>,
    /// The round trip of the websocket connect (TCP, TLS and the upgrade).
    pub connect_round_trip: Duration,
    /// The round trips of the last `ROUND_TRIPS_KEPT` pings, oldest first.
    pub ping_round_trips: VecDeque<Duration>,
    /// When the oldest ping not yet answered was sent, if one is: its round trip is at least as
    /// long as it has been out, one longer than the 5 s between pings included.
    pub ping_in_flight_since: Option<Instant>,
}

impl ConnectionFeed {
    fn new(id: u64) -> Self {
        Self {
            id,
            last_cursor: None,
            last_snapshot_at: None,
            connect_round_trip: Duration::ZERO,
            ping_round_trips: VecDeque::with_capacity(ROUND_TRIPS_KEPT),
            ping_in_flight_since: None,
        }
    }

    /// An upper bound, at `at`, on the time a message spent on the network: the largest of the
    /// last pings' round trips (the connect's round trip before the first pong), or how long
    /// the oldest unanswered ping has been out, if that is longer.
    pub fn max_network_delay(&self, at: Instant) -> Duration {
        let measured = self
            .ping_round_trips
            .iter()
            .copied()
            .max()
            .unwrap_or(self.connect_round_trip);
        let in_flight = self
            .ping_in_flight_since
            .map_or(Duration::ZERO, |since| at.saturating_duration_since(since));
        measured.max(in_flight)
    }
}

/// A cursor the mount received, and when.
#[derive(Debug, Clone)]
struct HeldCursor {
    cursor: String,
    received_at: Instant,
}

/// The feed state of one mount: its connections and its folder subscriptions, the folders in
/// least-recently-used order.
///
/// A folder first used before any `hello` has no trust cursor yet: it waits in `unstarted`
/// and is subscribed when `hello` arrives, with `hello`'s cursor as its trust cursor. Answers
/// sent before then are trusted only within `metadata_freshness`, since `hello` arrived after
/// them.
#[derive(Debug)]
pub struct FeedState {
    pub current: Option<ConnectionFeed>,
    /// The connection before `current`, during a reconnect: folders confirmed on it stay
    /// trusted until `metadata_freshness` (default 1 s) after its last cursor's snapshot, never
    /// longer (decision 7).
    pub previous: Option<ConnectionFeed>,
    /// `metadata_freshness`: an answer younger than this is valid with or without the feed.
    freshness: Duration,
    max_folders: usize,
    idle: Duration,
    /// The latest cursor the mount received on any connection: a folder's trust cursor at its
    /// first use.
    cursor: Option<HeldCursor>,
    folders: HashMap<FsPath, Folder>,
    /// `folders` by use number, the least recently used first.
    oldest_first: BTreeMap<u64, FsPath>,
    next_number: u64,
    /// Folders used before any `hello`, with their last use.
    unstarted: HashMap<FsPath, Instant>,
}

#[derive(Debug)]
struct Folder {
    feed: FolderFeed,
    /// Its place in `oldest_first`.
    number: u64,
    /// A `subscribe` naming it went out: the server knows it, so dropping it sends
    /// `unsubscribe`.
    sent: bool,
    /// `subscribe` messages naming it that the current connection has not answered yet. Only
    /// the answer to the last one confirms it, while the folder stays subscribed. The count
    /// goes with the folder: a folder dropped (idle or least recently used) and used again
    /// starts at 0, so an answer to its old `subscribe` still in flight can confirm the new
    /// one up to one check early. Keeping counts past the drop is worse: the server sends no
    /// answer for a subscribe whose unsubscribe it handled first, and the folder would never
    /// be confirmed again on this connection.
    unanswered: u32,
}

impl Folder {
    /// Its trust starts again from `cursor`, received at `at`, as run `run`: no answer sent
    /// before is trusted, and it is subscribed again. Every new trust cursor starts a new run
    /// (spec "What the client caches").
    fn restart_trust(&mut self, cursor: String, at: Instant, run: u64) {
        self.feed.trust_cursor = cursor;
        self.feed.trust_cursor_at = at;
        self.feed.trust_run = run;
        self.feed.status = FolderStatus::Requested;
        self.sent = false;
        self.unanswered = 0;
    }
}

impl FeedState {
    /// `freshness` is the mount's `metadata_freshness`.
    pub fn new(freshness: Duration) -> Self {
        Self {
            current: None,
            previous: None,
            freshness,
            max_folders: DEFAULT_MAX_FOLDERS,
            idle: DEFAULT_IDLE,
            cursor: None,
            folders: HashMap::new(),
            oldest_first: BTreeMap::new(),
            next_number: 0,
            unstarted: HashMap::new(),
        }
    }

    /// The most folders one subscribe or unsubscribe message may name: the server's
    /// `max_folders` (the default until `hello`). The server ends a connection whose message
    /// names more than twice that, and a resubscribe of every tracked folder can.
    pub fn max_folders(&self) -> usize {
        self.max_folders
    }

    pub fn freshness(&self) -> Duration {
        self.freshness
    }

    pub fn folder(&self, folder: &FsPath) -> Option<&FolderFeed> {
        self.folders.get(folder).map(|folder| &folder.feed)
    }

    /// The connection `id`, when it is the current or the previous one.
    pub fn connection(&self, id: u64) -> Option<&ConnectionFeed> {
        [self.current.as_ref(), self.previous.as_ref()]
            .into_iter()
            .flatten()
            .find(|connection| connection.id == id)
    }

    /// The mount used `folder` at `now`. True when the use starts its subscription, so the
    /// folder must be sent: its trust cursor is the cursor the mount holds now.
    pub fn subscribe_on_use(&mut self, folder: &FsPath, now: Instant) -> bool {
        if self.folders.contains_key(folder) {
            let cursor = self.cursor.clone();
            return self.use_again(folder, cursor.as_ref(), now);
        }
        let Some(cursor) = self.cursor.clone() else {
            return self.unstarted.insert(folder.clone(), now).is_none();
        };
        self.start(folder.clone(), &cursor, now);
        true
    }

    /// The folders to subscribe that were not sent yet, as one batch with the oldest trust
    /// cursor among them: one catch-up from there is exact for all of them.
    pub fn take_subscribes(&mut self) -> Vec<Subscribe> {
        let mut paths = Vec::new();
        let mut oldest: Option<(Instant, String)> = None;
        for (path, folder) in &mut self.folders {
            if folder.sent || folder.feed.status != FolderStatus::Requested {
                continue;
            }
            folder.sent = true;
            folder.unanswered += 1;
            paths.push(path.clone());
            let feed = &folder.feed;
            if oldest
                .as_ref()
                .is_none_or(|(at, _)| feed.trust_cursor_at < *at)
            {
                oldest = Some((feed.trust_cursor_at, feed.trust_cursor.clone()));
            }
        }
        let Some((_, cursor)) = oldest else {
            return Vec::new();
        };
        paths.sort();
        vec![(cursor, paths)]
    }

    /// Drops the folders idle for `idle_secs`, then the least recently used past
    /// `max_folders`. Returns those the server knows, to `unsubscribe`.
    pub fn due_unsubscribes(&mut self, now: Instant) -> Vec<FsPath> {
        let idle = self.idle;
        self.unstarted
            .retain(|_, last_use| now.saturating_duration_since(*last_use) < idle);
        let mut dropped = Vec::new();
        while let Some((_, path)) = self.oldest_first.first_key_value() {
            let folder = &self.folders[path];
            let is_idle = now.saturating_duration_since(folder.feed.last_use) >= idle;
            if !is_idle && self.folders.len() <= self.max_folders {
                break;
            }
            let (_, path) = self.oldest_first.pop_first().expect("checked above");
            let folder = self.folders.remove(&path).expect("indexed folder");
            if folder.sent && !folder.feed.status.is_refused() {
                dropped.push(path);
            }
        }
        dropped
    }

    /// A new connection `new_id` opened. Returns the `subscribe` messages that carry the
    /// mount's set over (decision 7):
    /// - a folder confirmed on the connection before resubscribes from that connection's
    ///   last cursor, and keeps its trust cursor: the rows up to it arrived there;
    /// - every other folder (only requested, or confirmed on a connection no longer known)
    ///   resubscribes in one message from the earliest-arrived trust cursor among them, as its
    ///   catch-up never ran here. One catch-up from there is as exact as one per cursor: that
    ///   cursor arrived before every trusted request in those folders.
    ///
    /// Folders stay confirmed on the old connection, trusted until `metadata_freshness` after
    /// its last cursor's snapshot, until the new connection confirms them.
    pub fn on_reconnect(&mut self, new_id: u64) -> Vec<Subscribe> {
        let old = self.current.replace(ConnectionFeed::new(new_id));
        // A connection lost before its `hello` holds nothing; the one before it still does.
        if let Some(old) = old.filter(|old| old.last_cursor.is_some()) {
            self.previous = Some(old);
        }
        let last_cursor = self
            .previous
            .as_ref()
            .and_then(|previous| Some((previous.id, previous.last_cursor.clone()?)));
        let mut caught_up = Vec::new();
        let mut not_caught_up = Vec::new();
        let mut oldest: Option<(Instant, String)> = None;
        for (path, folder) in &mut self.folders {
            let feed = &folder.feed;
            folder.unanswered = 0;
            match (feed.status, &last_cursor) {
                (FolderStatus::Refused | FolderStatus::NotVisible { .. }, _) => continue,
                (FolderStatus::Confirmed { connection }, Some((previous, _)))
                    if connection == *previous =>
                {
                    caught_up.push(path.clone());
                }
                _ => {
                    not_caught_up.push(path.clone());
                    if oldest
                        .as_ref()
                        .is_none_or(|(at, _)| feed.trust_cursor_at < *at)
                    {
                        oldest = Some((feed.trust_cursor_at, feed.trust_cursor.clone()));
                    }
                }
            }
            folder.sent = true;
            folder.unanswered = 1;
        }
        let groups = [
            last_cursor.map(|(_, cursor)| cursor).zip(Some(caught_up)),
            oldest.map(|(_, cursor)| cursor).zip(Some(not_caught_up)),
        ];
        groups
            .into_iter()
            .flatten()
            .filter(|(_, paths)| !paths.is_empty())
            .map(|(cursor, mut paths)| {
                paths.sort();
                (cursor, paths)
            })
            .collect()
    }

    /// `hello` arrived on the current connection: its cursor is the mount's, and the
    /// server's limits apply. Folders used before any `hello` start with this cursor.
    pub fn on_hello(&mut self, cursor: String, max_folders: u32, idle_secs: u32, now: Instant) {
        self.max_folders = max_folders as usize;
        self.idle = Duration::from_secs(idle_secs.into());
        if let Some(current) = &mut self.current {
            current.last_cursor = Some(cursor.clone());
        }
        self.hold(cursor, now);
    }

    /// A `cursor` message read at `now`, its check's first frame being read at the same time.
    pub fn on_cursor(&mut self, cursor: String, age: Duration, now: Instant) {
        self.on_cursor_read(cursor, age, now, now);
    }

    /// A `cursor` message that arrived at `arrived_at` (when the connection read its check's
    /// first frame, `FeedConnection::message_arrived_at`) and was read at `read_at`; the server
    /// took its snapshot `age` before it wrote it. The snapshot time counts from the arrival,
    /// not from after this mount handled the frames before it, and also subtracts an upper
    /// bound on the message's time on the network (`ConnectionFeed::max_network_delay`), so
    /// neither stretches trust past `metadata_freshness` after the real snapshot. The cursor is
    /// held as received at `read_at`: a request sent after then read a state no older than its
    /// snapshot.
    pub fn on_cursor_read(
        &mut self,
        cursor: String,
        age: Duration,
        arrived_at: Instant,
        read_at: Instant,
    ) {
        if let Some(current) = &mut self.current {
            current.last_cursor = Some(cursor.clone());
            let before_arrival = age + current.max_network_delay(arrived_at);
            // No instant that far back: no trust rather than trust counted from a later time.
            current.last_snapshot_at = arrived_at.checked_sub(before_arrival);
        }
        self.hold(cursor, read_at);
    }

    /// The current connection opened after a connect round trip of `round_trip`.
    pub fn on_connect_round_trip(&mut self, round_trip: Duration) {
        if let Some(current) = &mut self.current {
            current.connect_round_trip = round_trip;
        }
    }

    /// The ping not yet answered on the current connection was sent at `since` (`None`: every
    /// ping was answered).
    pub fn on_ping_in_flight(&mut self, since: Option<Instant>) {
        if let Some(current) = &mut self.current {
            current.ping_in_flight_since = since;
        }
    }

    /// A pong on the current connection ended a ping round trip of `round_trip`.
    pub fn on_ping_round_trip(&mut self, round_trip: Duration) {
        if let Some(current) = &mut self.current {
            if current.ping_round_trips.len() == ROUND_TRIPS_KEPT {
                current.ping_round_trips.pop_front();
            }
            current.ping_round_trips.push_back(round_trip);
        }
    }

    /// A `confirmed` message arrived on the current connection at `now`.
    pub fn on_confirmed(&mut self, confirmed: &[FsPath], refused: &[Refused], now: Instant) {
        let Some(connection) = self.current.as_ref().map(|current| current.id) else {
            return;
        };
        let refusal = |refused: &Refused| match refused.reason {
            RefuseReason::NotVisible => FolderStatus::NotVisible { since: now },
            RefuseReason::Link | RefuseReason::OutsidePaths | RefuseReason::Limit => {
                FolderStatus::Refused
            }
        };
        let statuses = confirmed
            .iter()
            .map(|path| (path, FolderStatus::Confirmed { connection }))
            .chain(
                refused
                    .iter()
                    .map(|refused| (&refused.path, refusal(refused))),
            );
        for (path, status) in statuses {
            // A folder the mount dropped, or one with a later `subscribe` still unanswered
            // (see `Folder::unanswered`).
            let Some(folder) = self.folders.get_mut(path) else {
                continue;
            };
            if folder.unanswered == 0 {
                continue;
            }
            folder.unanswered -= 1;
            if folder.unanswered == 0 {
                folder.feed.status = status;
            }
        }
    }

    /// `start_over` arrived: every folder's trust cursor becomes `cursor`, so no answer sent
    /// before it is trusted again, and every folder is subscribed again from it (decision 7).
    /// Refused folders stay refused.
    pub fn on_start_over(&mut self, cursor: String, now: Instant) {
        if let Some(current) = &mut self.current {
            current.last_cursor = Some(cursor.clone());
        }
        for folder in self.folders.values_mut() {
            if folder.feed.status.is_refused() {
                continue;
            }
            folder.restart_trust(cursor.clone(), now, take_next(&mut self.next_number));
        }
        self.hold(cursor, now);
    }

    /// A `relist` line for `folder` arrived at `now`: answers there sent before it may miss
    /// changes the line stands for, so they fall back to the freshness window. Moving the
    /// trust point forward only narrows trust; the catch-up cursor stays the folder's own.
    pub fn on_relist(&mut self, folder: &FsPath, now: Instant) {
        if let Some(folder) = self.folders.get_mut(folder) {
            folder.feed.trust_cursor_at = folder.feed.trust_cursor_at.max(now);
        }
    }

    /// An `ended` line for `folder`. After `link` the folder stays on the freshness window
    /// until its use starts afresh, like a refused one (decision 4). After `access_changed`
    /// its subscription is gone, and its next use subscribes it again (decision 6).
    pub fn on_ended(&mut self, folder: &FsPath, reason: EndReason) {
        match reason {
            EndReason::Link => {
                if let Some(folder) = self.folders.get_mut(folder) {
                    folder.feed.status = FolderStatus::Refused;
                    // An answer to a subscribe still in flight must not confirm it after the
                    // ending (the server leaves such a folder out of `confirmed` too).
                    folder.unanswered = 0;
                }
            }
            EndReason::AccessChanged => {
                if let Some(removed) = self.folders.remove(folder) {
                    self.oldest_first.remove(&removed.number);
                }
            }
        }
    }

    /// The cursor the mount holds now and when it arrived: the trust cursor of a folder whose
    /// use starts now, kept by a caller whose use began now and is recorded later.
    pub fn held_cursor(&self) -> Option<(String, Instant)> {
        self.cursor
            .as_ref()
            .map(|held| (held.cursor.clone(), held.received_at))
    }

    /// `subscribe_on_use` for a use that began when the mount held `held` (a subtree read
    /// records the folders it found once its pages are in). Without a held cursor the use
    /// waits for `hello` like any other.
    pub fn subscribe_since(
        &mut self,
        folder: &FsPath,
        held: Option<&(String, Instant)>,
        now: Instant,
    ) -> bool {
        let Some((cursor, received_at)) = held else {
            return self.subscribe_on_use(folder, now);
        };
        let held = HeldCursor {
            cursor: cursor.clone(),
            received_at: *received_at,
        };
        if self.folders.contains_key(folder) {
            return self.use_again(folder, Some(&held), now);
        }
        self.start(folder.clone(), &held, now);
        true
    }

    /// Folders subscribed, requested or refused (not those waiting for `hello`).
    pub fn folder_count(&self) -> usize {
        self.folders.len()
    }

    /// The mount now holds `cursor`; folders waiting for a first cursor start with it.
    fn hold(&mut self, cursor: String, now: Instant) {
        let held = HeldCursor {
            cursor,
            received_at: now,
        };
        let mut unstarted: Vec<_> = self.unstarted.drain().collect();
        unstarted.sort_by_key(|(_, last_use)| *last_use);
        for (path, last_use) in unstarted {
            self.start(path, &held, last_use);
        }
        self.cursor = Some(held);
    }

    fn start(&mut self, path: FsPath, cursor: &HeldCursor, now: Instant) {
        let number = self.next_number();
        self.oldest_first.insert(number, path.clone());
        let trust_run = self.next_number();
        let feed = FolderFeed {
            trust_cursor: cursor.cursor.clone(),
            trust_cursor_at: cursor.received_at,
            status: FolderStatus::Requested,
            last_use: now,
            trust_run,
        };
        self.folders.insert(
            path,
            Folder {
                feed,
                number,
                sent: false,
                unanswered: 0,
            },
        );
    }

    /// A use of a folder the mount has: true when it must be sent again, a folder refused
    /// `not_visible` at least `NOT_VISIBLE_RETRY` ago. Its use starts afresh from `cursor`.
    fn use_again(&mut self, path: &FsPath, cursor: Option<&HeldCursor>, now: Instant) -> bool {
        self.touch(path, now);
        let folder = self.folders.get_mut(path).expect("caller checked");
        let FolderStatus::NotVisible { since } = folder.feed.status else {
            return false;
        };
        let Some(cursor) = cursor else {
            return false;
        };
        if now.saturating_duration_since(since) < NOT_VISIBLE_RETRY {
            return false;
        }
        let run = self.next_number();
        let folder = self.folders.get_mut(path).expect("caller checked");
        folder.restart_trust(cursor.cursor.clone(), cursor.received_at, run);
        true
    }

    fn touch(&mut self, path: &FsPath, now: Instant) {
        let number = self.next_number();
        let folder = self.folders.get_mut(path).expect("caller checked");
        self.oldest_first.remove(&folder.number);
        self.oldest_first.insert(number, path.clone());
        folder.number = number;
        folder.feed.last_use = folder.feed.last_use.max(now);
    }

    fn next_number(&mut self) -> u64 {
        take_next(&mut self.next_number)
    }
}

/// The number after `counter`'s, which it becomes.
fn take_next(counter: &mut u64) -> u64 {
    *counter += 1;
    *counter
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// A feed on connection 1 that received `hello` at `at`.
    #[test]
    fn a_large_subscribe_is_split_into_messages_of_at_most_max_folders() {
        let folders: Vec<FsPath> = (0..5)
            .map(|index| FsPath::parse(&format!("/f{index}")).unwrap())
            .collect();
        let split = in_messages(vec![("c".to_owned(), folders.clone())], 2);
        let sizes: Vec<usize> = split.iter().map(|(_, part)| part.len()).collect();
        assert_eq!(sizes, [2, 2, 1]);
        assert!(split.iter().all(|(cursor, _)| cursor == "c"));
        let rejoined: Vec<FsPath> = split.into_iter().flat_map(|(_, part)| part).collect();
        assert_eq!(rejoined, folders);
        assert!(in_messages(Vec::new(), 2).is_empty());
    }

    fn started(max_folders: u32, at: Instant) -> FeedState {
        let mut feed = FeedState::new(SECOND);
        feed.on_reconnect(1);
        feed.on_hello("hello".into(), max_folders, 20, at);
        feed
    }

    #[test]
    fn the_first_use_records_the_trust_cursor() {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        feed.on_cursor("c1".into(), Duration::ZERO, t0 + ms(100));
        let a = path("/a");

        assert!(feed.subscribe_on_use(&a, t0 + ms(200)));
        feed.on_cursor("c2".into(), Duration::ZERO, t0 + ms(300));
        assert!(!feed.subscribe_on_use(&a, t0 + ms(400)));

        let folder = feed.folder(&a).unwrap();
        assert_eq!(folder.trust_cursor, "c1");
        assert_eq!(folder.trust_cursor_at, t0 + ms(100));
        assert_eq!(folder.status, FolderStatus::Requested);
        assert_eq!(folder.last_use, t0 + ms(400));
    }

    #[test]
    fn a_use_before_hello_is_subscribed_with_hellos_cursor() {
        let t0 = Instant::now();
        let mut feed = FeedState::new(SECOND);
        let a = path("/a");

        assert!(feed.subscribe_on_use(&a, t0));
        assert!(!feed.subscribe_on_use(&a, t0 + ms(10)));
        assert!(feed.folder(&a).is_none());
        assert!(feed.take_subscribes().is_empty());

        assert!(feed.on_reconnect(1).is_empty());
        feed.on_hello("hello".into(), 2_000, 20, t0 + ms(100));

        let folder = feed.folder(&a).unwrap();
        assert_eq!(folder.trust_cursor, "hello");
        assert_eq!(folder.trust_cursor_at, t0 + ms(100));
        assert_eq!(feed.take_subscribes(), vec![("hello".into(), vec![a])]);
    }

    #[test]
    fn a_batch_carries_its_oldest_trust_cursor() {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        let (a, b) = (path("/a"), path("/b"));
        feed.on_cursor("c1".into(), Duration::ZERO, t0 + ms(100));
        feed.subscribe_on_use(&b, t0 + ms(150));
        feed.on_cursor("c2".into(), Duration::ZERO, t0 + ms(200));
        feed.subscribe_on_use(&a, t0 + ms(250));

        assert_eq!(feed.take_subscribes(), vec![("c1".into(), vec![a, b])]);
        assert!(feed.take_subscribes().is_empty());
    }

    #[test]
    fn idle_folders_end_after_20s() {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        let (a, b, never_sent) = (path("/a"), path("/b"), path("/c"));
        feed.subscribe_on_use(&a, t0);
        feed.subscribe_on_use(&b, t0 + Duration::from_secs(10));
        feed.take_subscribes();
        feed.subscribe_on_use(&never_sent, t0 + Duration::from_secs(10));

        assert!(feed.due_unsubscribes(t0 + ms(19_999)).is_empty());
        assert_eq!(
            feed.due_unsubscribes(t0 + Duration::from_secs(20)),
            vec![a.clone()]
        );
        assert!(feed.folder(&a).is_none());
        assert_eq!(feed.due_unsubscribes(t0 + Duration::from_secs(30)), vec![b]);
        assert!(feed.folder(&never_sent).is_none());
        assert!(feed.take_subscribes().is_empty());
    }

    #[test]
    fn the_least_recently_used_folder_goes_past_max_folders() {
        let t0 = Instant::now();
        let mut feed = started(2, t0);
        let (a, b, c) = (path("/a"), path("/b"), path("/c"));
        feed.subscribe_on_use(&a, t0);
        feed.subscribe_on_use(&b, t0 + ms(1));
        feed.subscribe_on_use(&c, t0 + ms(2));
        feed.subscribe_on_use(&a, t0 + ms(3));
        feed.take_subscribes();

        assert_eq!(feed.due_unsubscribes(t0 + ms(4)), vec![b.clone()]);
        assert!(feed.folder(&b).is_none());
        assert!(feed.folder(&a).is_some() && feed.folder(&c).is_some());
    }

    #[test]
    fn start_over_resets_every_trust_cursor() {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        let (a, b) = (path("/a"), path("/b"));
        feed.subscribe_on_use(&a, t0);
        feed.take_subscribes();
        feed.on_confirmed(std::slice::from_ref(&a), &[], t0);
        feed.on_cursor("c1".into(), Duration::ZERO, t0 + ms(100));
        feed.subscribe_on_use(&b, t0 + ms(150));

        feed.on_start_over("fresh".into(), t0 + ms(200));

        for folder in [&a, &b] {
            let folder = feed.folder(folder).unwrap();
            assert_eq!(folder.trust_cursor, "fresh");
            assert_eq!(folder.trust_cursor_at, t0 + ms(200));
            assert_eq!(folder.status, FolderStatus::Requested);
        }
        assert_eq!(feed.take_subscribes(), vec![("fresh".into(), vec![a, b])]);
    }

    #[test]
    fn a_reconnect_resubscribes_confirmed_folders_from_the_last_cursor_and_the_rest_in_one_message()
    {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        let (a, b, c) = (path("/a"), path("/b"), path("/c"));
        feed.on_cursor("c1".into(), Duration::ZERO, t0 + ms(100));
        feed.subscribe_on_use(&b, t0 + ms(150));
        feed.on_cursor("c2".into(), Duration::ZERO, t0 + ms(200));
        feed.subscribe_on_use(&c, t0 + ms(250));
        feed.subscribe_on_use(&a, t0 + ms(260));
        feed.take_subscribes();
        feed.on_confirmed(std::slice::from_ref(&a), &[], t0);
        feed.on_cursor("c3".into(), Duration::ZERO, t0 + ms(300));

        assert_eq!(
            feed.on_reconnect(2),
            vec![("c3".into(), vec![a.clone()]), ("c1".into(), vec![b, c])]
        );
        assert_eq!(
            feed.folder(&a).unwrap().status,
            FolderStatus::Confirmed { connection: 1 }
        );
        assert!(feed.take_subscribes().is_empty());
    }

    /// A folder refused `not_visible` stays on the 1 s rule, is not resent on a use within
    /// `NOT_VISIBLE_RETRY`, and a later use subscribes it again from the cursor held then.
    #[test]
    fn a_not_visible_folder_is_subscribed_again_at_a_use_a_second_later() {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        let a = path("/a");
        feed.subscribe_on_use(&a, t0);
        assert_eq!(
            feed.take_subscribes(),
            vec![("hello".into(), vec![a.clone()])]
        );
        let refused = Refused {
            path: a.clone(),
            reason: RefuseReason::NotVisible,
        };
        feed.on_confirmed(&[], &[refused], t0 + ms(100));
        assert_eq!(
            feed.folder(&a).unwrap().status,
            FolderStatus::NotVisible {
                since: t0 + ms(100)
            }
        );
        feed.on_cursor("c1".into(), Duration::ZERO, t0 + ms(200));

        assert!(!feed.subscribe_on_use(&a, t0 + ms(1_099)));
        assert!(
            feed.take_subscribes().is_empty(),
            "within a second: not again"
        );
        assert!(
            feed.on_reconnect(2).is_empty(),
            "not carried over a reconnect"
        );
        assert!(
            feed.due_unsubscribes(t0 + ms(1_099)).is_empty(),
            "the server holds none"
        );

        assert!(feed.subscribe_on_use(&a, t0 + ms(1_100)));
        assert_eq!(feed.take_subscribes(), vec![("c1".into(), vec![a.clone()])]);
        assert_eq!(feed.folder(&a).unwrap().trust_cursor_at, t0 + ms(200));
    }

    /// An `ended {link}` for a folder whose subscribe is unanswered: the answer, when it
    /// comes, does not confirm it.
    #[test]
    fn an_answer_after_a_link_ending_does_not_confirm_the_folder() {
        let t0 = Instant::now();
        let mut feed = started(2_000, t0);
        let a = path("/a");
        feed.subscribe_on_use(&a, t0);
        feed.take_subscribes();
        feed.on_ended(&a, EndReason::Link);
        feed.on_confirmed(std::slice::from_ref(&a), &[], t0 + ms(100));
        assert_eq!(feed.folder(&a).unwrap().status, FolderStatus::Refused);
    }
}
