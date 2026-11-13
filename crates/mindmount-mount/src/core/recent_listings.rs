//! Spec "Folder prefetch": the memory behind it. Lookup misses are counted per folder, one
//! caller at a time gets the ticket to list the folder, and a listing answers found / not found
//! / unknown for one window after its request was sent.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;
use tokio::sync::watch;

/// Folders remembered; folders whose misses and answer have all expired are dropped past this.
/// Only recent folders matter: everything here lives one window.
const REMEMBERED_FOLDERS: usize = 4_096;

/// What a listing covers: every name of the folder, or the names up to the last one it holds
/// (a page of a longer listing), in byte order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Covers {
    All,
    UpTo(String),
}

/// What a lookup miss in a folder should do next.
pub(crate) enum Miss {
    /// Ask the server about the one path.
    Stat,
    /// This caller lists the folder and reports the result on the ticket.
    List(ListTicket),
    /// Another caller is listing the folder: wait, then ask `answer` again.
    Wait(ListWait),
}

/// What the recent listing of a path's folder says about the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Listed,
    /// Not in the folder; true until the listing's window ends, `left` from now.
    NotListed {
        left: Duration,
    },
    /// No answer: none, expired, or the name is past what the listing covered.
    Unknown,
}

#[derive(Default)]
struct Folder {
    /// The last miss that counted towards a listing; none once the folder was listed or failed.
    last_miss: Option<Instant>,
    listing: Option<InFlight>,
    answer: Option<Listed>,
}

struct InFlight {
    id: u64,
    /// Dropping it wakes every `ListWait`.
    _wake: watch::Sender<()>,
}

struct Listed {
    sent_at: Instant,
    names: HashSet<String>,
    covers: Covers,
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    folders: HashMap<FsPath, Folder>,
}

impl Folder {
    fn is_expired(&self, now: Instant, window: Duration) -> bool {
        let over = |at: Instant| now.saturating_duration_since(at) >= window;
        self.listing.is_none()
            && self.last_miss.is_none_or(over)
            && self.answer.as_ref().is_none_or(|a| over(a.sent_at))
    }
}

impl State {
    fn install(&mut self, folder: &FsPath, listed: Listed, now: Instant, window: Duration) {
        let entry = self.folders.entry(folder.clone()).or_default();
        if entry
            .answer
            .as_ref()
            .is_none_or(|a| a.sent_at <= listed.sent_at)
        {
            entry.answer = Some(listed);
        }
        self.sweep(now, window);
    }

    fn sweep(&mut self, now: Instant, window: Duration) {
        if self.folders.len() > REMEMBERED_FOLDERS {
            self.folders.retain(|_, f| !f.is_expired(now, window));
        }
    }
}

pub(crate) struct RecentListings {
    window: Duration,
    state: Arc<Mutex<State>>,
}

impl RecentListings {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            state: Arc::default(),
        }
    }

    /// A lookup in `folder` found nothing in the caches. The first miss (or the first after
    /// the last one is a window old) is stat'ed; the second within the window lists the folder.
    pub fn note_miss(&self, folder: &FsPath, now: Instant) -> Miss {
        let mut state = self.state.lock().unwrap();
        let id = state.next_ticket;
        let window = self.window;
        let entry = state.folders.entry(folder.clone()).or_default();
        if let Some(listing) = &entry.listing {
            return Miss::Wait(ListWait(listing._wake.subscribe()));
        }
        let counted = entry
            .last_miss
            .is_some_and(|at| now.saturating_duration_since(at) < window);
        if !counted {
            entry.last_miss = Some(now);
            state.sweep(now, window);
            return Miss::Stat;
        }
        let (wake, _) = watch::channel(());
        entry.listing = Some(InFlight { id, _wake: wake });
        state.next_ticket += 1;
        Miss::List(ListTicket {
            state: Arc::clone(&self.state),
            window,
            folder: folder.clone(),
            id,
        })
    }

    /// A complete listing of `folder` (an opendir, a snapshot) whose request was sent at
    /// `sent_at`. It replaces an older answer, never a newer one.
    pub fn record(&self, folder: &FsPath, sent_at: Instant, names: Vec<String>, covers: Covers) {
        let listed = Listed {
            sent_at,
            names: names.into_iter().collect(),
            covers,
        };
        let mut state = self.state.lock().unwrap();
        state.install(folder, listed, sent_at, self.window);
    }

    pub fn answer(&self, path: &FsPath, now: Instant) -> Answer {
        let Some(folder) = path.parent() else {
            return Answer::Unknown;
        };
        let state = self.state.lock().unwrap();
        let Some(listed) = state.folders.get(&folder).and_then(|f| f.answer.as_ref()) else {
            return Answer::Unknown;
        };
        let age = now.saturating_duration_since(listed.sent_at);
        let Some(left) = self.window.checked_sub(age).filter(|left| !left.is_zero()) else {
            return Answer::Unknown;
        };
        let name = path.name();
        if listed.names.contains(name) {
            return Answer::Listed;
        }
        let inside = match &listed.covers {
            Covers::All => true,
            Covers::UpTo(last) => name <= last.as_str(),
        };
        if inside {
            Answer::NotListed { left }
        } else {
            Answer::Unknown
        }
    }

    /// This mount renamed or removed `folder`: nothing recent is known about it.
    pub fn forget(&self, folder: &FsPath) {
        self.state.lock().unwrap().folders.remove(folder);
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.state.lock().unwrap().folders.len()
    }
}

/// The right to list one folder. Reporting nothing (a dropped ticket) counts as a failure, so a
/// cancelled lookup never leaves waiters stuck.
pub(crate) struct ListTicket {
    state: Arc<Mutex<State>>,
    window: Duration,
    folder: FsPath,
    id: u64,
}

impl ListTicket {
    /// The listing was requested at `sent_at` and returned `names`.
    pub fn listed(self, sent_at: Instant, names: Vec<String>, covers: Covers) {
        let listed = Listed {
            sent_at,
            names: names.into_iter().collect(),
            covers,
        };
        let mut state = self.state.lock().unwrap();
        state.install(&self.folder, listed, sent_at, self.window);
        // The drop of `self` ends the flight and wakes the waiters.
    }

    /// The listing failed: misses count from zero, and waiters stat.
    pub fn failed(self) {}
}

impl Drop for ListTicket {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.folders.get_mut(&self.folder)
            && entry.listing.as_ref().is_some_and(|l| l.id == self.id)
        {
            entry.listing = None;
            entry.last_miss = None;
        }
    }
}

/// Waits for the folder's listing to end, however it ended.
pub(crate) struct ListWait(watch::Receiver<()>);

impl ListWait {
    pub async fn done(mut self) {
        let _ = self.0.changed().await;
    }
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    const WINDOW: Duration = Duration::from_secs(1);

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    fn two_misses(recent: &RecentListings, folder: &FsPath, at: Instant) -> ListTicket {
        assert!(matches!(recent.note_miss(folder, at), Miss::Stat));
        match recent.note_miss(folder, at) {
            Miss::List(ticket) => ticket,
            _ => panic!("the second miss should list"),
        }
    }

    #[test]
    fn the_first_miss_stats() {
        let recent = RecentListings::new(WINDOW);
        assert!(matches!(
            recent.note_miss(&p("/d"), Instant::now()),
            Miss::Stat
        ));
    }

    #[test]
    fn a_second_miss_within_the_window_lists() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        assert!(matches!(recent.note_miss(&p("/d"), t0), Miss::Stat));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW / 2),
            Miss::List(_)
        ));
        assert!(
            matches!(recent.note_miss(&p("/e"), t0), Miss::Stat),
            "per folder"
        );
    }

    #[test]
    fn a_miss_after_the_window_starts_over() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        assert!(matches!(recent.note_miss(&p("/d"), t0), Miss::Stat));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW),
            Miss::Stat
        ));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW + WINDOW / 2),
            Miss::List(_)
        ));
    }

    #[test]
    fn misses_while_listing_wait() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let _ticket = two_misses(&recent, &p("/d"), t0);
        assert!(matches!(recent.note_miss(&p("/d"), t0), Miss::Wait(_)));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW * 5),
            Miss::Wait(_)
        ));
    }

    #[tokio::test]
    async fn a_failed_listing_wakes_waiters_and_starts_over() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0) else {
            panic!("should wait");
        };
        ticket.failed();
        wait.done().await;
        assert_eq!(recent.answer(&p("/d/x"), t0), Answer::Unknown);
        assert!(
            matches!(recent.note_miss(&p("/d"), t0), Miss::Stat),
            "from zero"
        );
    }

    #[tokio::test]
    async fn a_dropped_ticket_counts_as_failed() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0) else {
            panic!("should wait");
        };
        drop(ticket);
        wait.done().await;
        assert!(matches!(recent.note_miss(&p("/d"), t0), Miss::Stat));
    }

    #[tokio::test]
    async fn a_listed_ticket_wakes_waiters_with_the_answer() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0) else {
            panic!("should wait");
        };
        ticket.listed(t0, names(&["a"]), Covers::All);
        wait.done().await;
        assert_eq!(recent.answer(&p("/d/a"), t0), Answer::Listed);
    }

    #[test]
    fn a_listed_name_is_listed() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        two_misses(&recent, &p("/d"), t0).listed(t0, names(&["a", "b"]), Covers::All);
        assert_eq!(recent.answer(&p("/d/a"), t0), Answer::Listed);
    }

    #[test]
    fn a_name_not_listed_inside_the_range_is_not_listed_for_the_time_left() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["a", "c"]), Covers::UpTo("c".into()));
        assert_eq!(
            recent.answer(&p("/d/b"), t0 + WINDOW / 4),
            Answer::NotListed {
                left: WINDOW * 3 / 4
            }
        );
    }

    #[test]
    fn a_name_past_the_last_listed_one_is_unknown() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["Y"]), Covers::UpTo("Y".into()));
        assert_eq!(recent.answer(&p("/d/Z"), t0), Answer::Unknown);
        assert_eq!(
            recent.answer(&p("/d/a"), t0),
            Answer::Unknown,
            "Z < a in bytes"
        );
        recent.record(&p("/e"), t0, names(&["a"]), Covers::UpTo("a".into()));
        assert!(matches!(
            recent.answer(&p("/e/Z"), t0),
            Answer::NotListed { .. }
        ));
    }

    #[test]
    fn a_complete_listing_covers_every_name() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All);
        assert!(matches!(
            recent.answer(&p("/d/zzz"), t0),
            Answer::NotListed { .. }
        ));
    }

    #[test]
    fn an_answer_ends_one_window_after_its_request_was_sent() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All);
        let almost = t0 + Duration::from_millis(999);
        assert_eq!(recent.answer(&p("/d/a"), almost), Answer::Listed);
        assert_eq!(recent.answer(&p("/d/a"), t0 + WINDOW), Answer::Unknown);
        assert_eq!(recent.answer(&p("/d/b"), t0 + WINDOW), Answer::Unknown);
    }

    #[test]
    fn an_older_listing_never_replaces_a_newer_one() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let later = t0 + WINDOW / 2;
        recent.record(&p("/d"), later, names(&["new"]), Covers::All);
        recent.record(&p("/d"), t0, names(&["old"]), Covers::All);
        assert_eq!(recent.answer(&p("/d/new"), later), Answer::Listed);
        assert!(matches!(
            recent.answer(&p("/d/old"), later),
            Answer::NotListed { .. }
        ));
        recent.record(
            &p("/d"),
            later + WINDOW / 4,
            names(&["newest"]),
            Covers::All,
        );
        assert_eq!(recent.answer(&p("/d/newest"), later), Answer::Listed);
    }

    #[test]
    fn forget_drops_the_answer() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All);
        recent.forget(&p("/d"));
        assert_eq!(recent.answer(&p("/d/a"), t0), Answer::Unknown);
    }

    #[test]
    fn expired_folders_are_dropped_past_the_cap() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        for i in 0..=REMEMBERED_FOLDERS {
            recent.record(&p(&format!("/d{i}")), t0, Vec::new(), Covers::All);
        }
        assert_eq!(
            recent.remembered(),
            REMEMBERED_FOLDERS + 1,
            "none expired yet"
        );
        recent.record(&p("/fresh"), t0 + WINDOW * 2, Vec::new(), Covers::All);
        assert_eq!(recent.remembered(), 1);
    }
}
