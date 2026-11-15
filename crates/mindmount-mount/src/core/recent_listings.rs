//! Spec "Folder prefetch": the memory behind it. Lookup misses are counted per folder, one
//! caller at a time gets the ticket to list the folder, and a listing answers found / not found
//! / unknown for one window after its request was sent.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;
use tokio::sync::watch;

use crate::errno::Errno;

/// Folders remembered; the least recently touched folder with no listing in flight is dropped
/// past this. Only recent folders matter: everything here lives one window.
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
    /// Not in the folder; true until the listing's window ends, `left` from now. `sent_at`
    /// is when the listing's request was sent: a change of this mount's since then wins.
    NotListed {
        left: Duration,
        sent_at: Instant,
    },
    /// No answer: none, expired, or the name is past what the listing covered.
    Unknown,
}

#[derive(Default)]
struct Folder {
    /// Where the folder sits in `State::oldest_first`.
    number: Option<u64>,
    /// The last miss that counted towards a listing; none once the folder was listed or failed.
    last_miss: Option<Instant>,
    listing: Option<InFlight>,
    answer: Option<Listed>,
    /// This mount renamed or removed the folder then: a listing sent before it says nothing
    /// about the folder now, and is not installed.
    forgotten_at: Option<Instant>,
}

struct InFlight {
    id: u64,
    /// Dropping it wakes every `ListWait`; it holds the error of a listing that got no answer.
    wake: watch::Sender<Option<Errno>>,
}

struct Listed {
    sent_at: Instant,
    names: HashSet<String>,
    covers: Covers,
}

impl Listed {
    fn new(sent_at: Instant, names: Vec<String>, covers: Covers) -> Self {
        Self {
            sent_at,
            names: names.into_iter().collect(),
            covers,
        }
    }
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    next_number: u64,
    folders: HashMap<FsPath, Folder>,
    /// The folders in the order they were last touched, by `Folder::number`.
    oldest_first: BTreeMap<u64, FsPath>,
}

impl State {
    /// The entry for `folder`, created if missing and now the newest (left as it is when it
    /// already is). Room is made first by
    /// dropping the oldest folders with no listing in flight, so the map never passes the cap
    /// and a folder with a listing in flight is never dropped.
    fn touch(&mut self, folder: &FsPath) -> &mut Folder {
        if !self.folders.contains_key(folder) {
            self.make_room();
            self.folders.insert(folder.clone(), Folder::default());
        }
        let entry = self.folders.get_mut(folder).expect("inserted above");
        if entry
            .number
            .is_some_and(|number| number + 1 == self.next_number)
        {
            return entry;
        }
        let number = self.next_number;
        self.next_number += 1;
        if let Some(old) = entry.number.replace(number) {
            self.oldest_first.remove(&old);
        }
        self.oldest_first.insert(number, folder.clone());
        entry
    }

    fn make_room(&mut self) {
        while self.folders.len() >= REMEMBERED_FOLDERS {
            let Some((number, oldest)) = self
                .oldest_first
                .iter()
                .find(|(_, path)| self.folders[*path].listing.is_none())
                .map(|(number, path)| (*number, path.clone()))
            else {
                return;
            };
            self.oldest_first.remove(&number);
            self.folders.remove(&oldest);
        }
    }

    /// Keeps `listed` unless the folder was forgotten after its request was sent, or a
    /// newer answer is there.
    fn install(&mut self, folder: &FsPath, listed: Listed) {
        let entry = self.touch(folder);
        if entry.forgotten_at.is_some_and(|at| listed.sent_at < at) {
            return;
        }
        if entry
            .answer
            .as_ref()
            .is_none_or(|a| a.sent_at <= listed.sent_at)
        {
            entry.answer = Some(listed);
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
    /// A miss while the folder holds a fresh answer is a name past what that answer covers:
    /// listing the same first page again could never answer it, so it is stat'ed.
    ///
    /// Spec "A missing folder answers not found": a miss in a folder `made_here` (this mount
    /// made it) lists it at once. The server most likely lacks the folder, and its listing's
    /// `404` answers every name for a window at the cost of the one stat it replaces.
    pub fn note_miss(&self, folder: &FsPath, now: Instant, made_here: bool) -> Miss {
        let mut state = self.state.lock().unwrap();
        let id = state.next_ticket;
        let window = self.window;
        let entry = state.touch(folder);
        if let Some(listing) = &entry.listing {
            return Miss::Wait(ListWait(listing.wake.subscribe()));
        }
        let answered = entry
            .answer
            .as_ref()
            .is_some_and(|listed| now.saturating_duration_since(listed.sent_at) < window);
        if answered {
            return Miss::Stat;
        }
        let counted = entry
            .last_miss
            .is_some_and(|at| now.saturating_duration_since(at) < window);
        if !counted && !made_here {
            entry.last_miss = Some(now);
            return Miss::Stat;
        }
        let (wake, _) = watch::channel(None);
        entry.listing = Some(InFlight { id, wake });
        state.next_ticket += 1;
        Miss::List(ListTicket {
            state: Arc::clone(&self.state),
            folder: folder.clone(),
            id,
        })
    }

    /// A complete listing of `folder` (an opendir, a snapshot) whose request was sent at
    /// `sent_at`. It replaces an older answer, never a newer one.
    pub fn record(&self, folder: &FsPath, sent_at: Instant, names: Vec<String>, covers: Covers) {
        let listed = Listed::new(sent_at, names, covers);
        self.state.lock().unwrap().install(folder, listed);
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
            Answer::NotListed {
                left,
                sent_at: listed.sent_at,
            }
        } else {
            Answer::Unknown
        }
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.state.lock().unwrap().folders.len()
    }

    /// This mount renamed or removed `folder`: what is known about it is dropped, a listing
    /// in flight is cut loose (its waiters wake and stat), and a listing sent before now is
    /// not installed when it returns.
    pub fn forget(&self, folder: &FsPath) {
        let mut state = self.state.lock().unwrap();
        let entry = state.touch(folder);
        entry.last_miss = None;
        entry.listing = None;
        entry.answer = None;
        entry.forgotten_at = Some(Instant::now());
    }
}

/// The right to list one folder. Reporting nothing (a dropped ticket) counts as a failure, so a
/// cancelled lookup never leaves waiters stuck.
pub(crate) struct ListTicket {
    state: Arc<Mutex<State>>,
    folder: FsPath,
    id: u64,
}

impl ListTicket {
    /// This ticket's listing, unless a `forget` cut it loose.
    fn flight<'a>(&self, state: &'a State) -> Option<&'a InFlight> {
        state
            .folders
            .get(&self.folder)
            .and_then(|f| f.listing.as_ref())
            .filter(|l| l.id == self.id)
    }

    fn in_flight(&self, state: &State) -> bool {
        self.flight(state).is_some()
    }

    /// The listing was requested at `sent_at` and returned `names`. Installed only if the
    /// folder was not forgotten while it was in flight.
    pub fn listed(self, sent_at: Instant, names: Vec<String>, covers: Covers) {
        let listed = Listed::new(sent_at, names, covers);
        let mut state = self.state.lock().unwrap();
        if self.in_flight(&state) {
            state.install(&self.folder, listed);
        }
        // The drop of `self` ends the flight and wakes the waiters.
    }

    /// The listing failed with an answer (an HTTP error): misses count from zero, and waiters
    /// stat.
    pub fn failed(self) {}

    /// The listing got no answer (`errno::is_no_answer`): misses count from zero, and waiters
    /// fail with `errno` without a request of their own. A stat would only wait for the same
    /// timeout again.
    pub fn got_no_answer(self, errno: Errno) {
        let state = self.state.lock().unwrap();
        if let Some(listing) = self.flight(&state) {
            listing.wake.send_replace(Some(errno));
        }
        // The drop of `self` ends the flight and wakes the waiters.
    }
}

impl Drop for ListTicket {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        if !self.in_flight(&state) {
            return;
        }
        if let Some(entry) = state.folders.get_mut(&self.folder) {
            entry.listing = None;
            entry.last_miss = None;
        }
    }
}

/// Waits for the folder's listing to end, however it ended.
pub(crate) struct ListWait(watch::Receiver<Option<Errno>>);

impl ListWait {
    /// The error of a listing that got no answer; `None` for any other end.
    pub async fn done(mut self) -> Option<Errno> {
        let _ = self.0.changed().await;
        *self.0.borrow()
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
        assert!(matches!(recent.note_miss(folder, at, false), Miss::Stat));
        match recent.note_miss(folder, at, false) {
            Miss::List(ticket) => ticket,
            _ => panic!("the second miss should list"),
        }
    }

    #[test]
    fn the_first_miss_stats() {
        let recent = RecentListings::new(WINDOW);
        assert!(matches!(
            recent.note_miss(&p("/d"), Instant::now(), false),
            Miss::Stat
        ));
    }

    #[test]
    fn a_second_miss_within_the_window_lists() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        assert!(matches!(recent.note_miss(&p("/d"), t0, false), Miss::Stat));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW / 2, false),
            Miss::List(_)
        ));
        assert!(
            matches!(recent.note_miss(&p("/e"), t0, false), Miss::Stat),
            "per folder"
        );
    }

    #[test]
    fn a_miss_after_the_window_starts_over() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        assert!(matches!(recent.note_miss(&p("/d"), t0, false), Miss::Stat));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW, false),
            Miss::Stat
        ));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW + WINDOW / 2, false),
            Miss::List(_)
        ));
    }

    #[test]
    fn misses_while_listing_wait() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let _ticket = two_misses(&recent, &p("/d"), t0);
        assert!(matches!(
            recent.note_miss(&p("/d"), t0, false),
            Miss::Wait(_)
        ));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0 + WINDOW * 5, false),
            Miss::Wait(_)
        ));
    }

    #[tokio::test]
    async fn a_failed_listing_wakes_waiters_and_starts_over() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0, false) else {
            panic!("should wait");
        };
        ticket.failed();
        assert_eq!(wait.done().await, None, "waiters stat");
        assert_eq!(recent.answer(&p("/d/x"), t0), Answer::Unknown);
        assert!(
            matches!(recent.note_miss(&p("/d"), t0, false), Miss::Stat),
            "from zero"
        );
    }

    #[tokio::test]
    async fn a_listing_without_an_answer_gives_waiters_its_error_and_starts_over() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0, false) else {
            panic!("should wait");
        };
        ticket.got_no_answer(Errno::ETIMEDOUT);
        assert_eq!(wait.done().await, Some(Errno::ETIMEDOUT));
        assert_eq!(recent.answer(&p("/d/x"), t0), Answer::Unknown);
        assert!(
            matches!(recent.note_miss(&p("/d"), t0, false), Miss::Stat),
            "from zero"
        );
    }

    #[tokio::test]
    async fn a_dropped_ticket_counts_as_failed() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0, false) else {
            panic!("should wait");
        };
        drop(ticket);
        wait.done().await;
        assert!(matches!(recent.note_miss(&p("/d"), t0, false), Miss::Stat));
    }

    #[tokio::test]
    async fn a_listed_ticket_wakes_waiters_with_the_answer() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let Miss::Wait(wait) = recent.note_miss(&p("/d"), t0, false) else {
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
                left: WINDOW * 3 / 4,
                sent_at: t0,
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
    fn a_miss_past_a_fresh_page_stats_without_listing_again() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        two_misses(&recent, &p("/d"), t0).listed(t0, names(&["a"]), Covers::UpTo("a".into()));
        assert_eq!(recent.answer(&p("/d/b"), t0), Answer::Unknown);
        for _ in 0..3 {
            assert!(matches!(recent.note_miss(&p("/d"), t0, false), Miss::Stat));
        }
        let expired = t0 + WINDOW;
        assert!(matches!(
            recent.note_miss(&p("/d"), expired, false),
            Miss::Stat
        ));
        assert!(
            matches!(recent.note_miss(&p("/d"), expired, false), Miss::List(_)),
            "once the answer ends, misses count again"
        );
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
    fn the_map_stays_within_the_cap_and_keeps_a_listing_in_flight() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let _ticket = two_misses(&recent, &p("/flying"), t0);
        for i in 0..=REMEMBERED_FOLDERS + 10 {
            recent.record(&p(&format!("/d{i}")), t0, Vec::new(), Covers::All);
            assert!(recent.remembered() <= REMEMBERED_FOLDERS);
        }
        assert!(matches!(
            recent.note_miss(&p("/flying"), t0, false),
            Miss::Wait(_)
        ));
        assert_eq!(
            recent.answer(&p("/d0/x"), t0),
            Answer::Unknown,
            "oldest dropped"
        );
        let newest = p(&format!("/d{}/x", REMEMBERED_FOLDERS + 10));
        assert!(matches!(
            recent.answer(&newest, t0),
            Answer::NotListed { .. }
        ));
    }

    #[test]
    fn a_miss_in_a_local_folder_lists_at_once_and_others_wait() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let Miss::List(_ticket) = recent.note_miss(&p("/d"), t0, true) else {
            panic!("the first miss in a local folder lists");
        };
        assert!(matches!(
            recent.note_miss(&p("/d"), t0, true),
            Miss::Wait(_)
        ));
        assert!(matches!(
            recent.note_miss(&p("/d"), t0, false),
            Miss::Wait(_)
        ));
    }

    #[test]
    fn a_listing_in_flight_across_a_forget_is_not_installed() {
        let recent = RecentListings::new(WINDOW);
        let sent = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), sent);
        recent.forget(&p("/d"));
        ticket.listed(sent, names(&["a"]), Covers::All);
        assert_eq!(recent.answer(&p("/d/a"), sent), Answer::Unknown);
    }

    #[test]
    fn a_record_sent_before_a_forget_is_not_installed() {
        let recent = RecentListings::new(WINDOW);
        let sent = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        recent.forget(&p("/d"));
        recent.record(&p("/d"), sent, names(&["a"]), Covers::All);
        assert_eq!(recent.answer(&p("/d/a"), sent), Answer::Unknown);
        let after = Instant::now();
        recent.record(&p("/d"), after, names(&["a"]), Covers::All);
        assert_eq!(recent.answer(&p("/d/a"), after), Answer::Listed);
    }

    #[test]
    fn a_stale_ticket_keeps_the_newer_answer() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let later = t0 + WINDOW / 4;
        recent.record(&p("/d"), later, names(&["new"]), Covers::All);
        ticket.listed(t0, names(&["old"]), Covers::All);
        assert_eq!(recent.answer(&p("/d/new"), later), Answer::Listed);
        assert!(matches!(
            recent.answer(&p("/d/old"), later),
            Answer::NotListed { .. }
        ));
    }
}
