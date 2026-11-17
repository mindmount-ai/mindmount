//! Spec "Folder prefetch": the memory behind it. Lookup misses are counted per folder, one
//! caller at a time gets the ticket to list the folder, and a listing answers found / not found
//! / unknown while it is valid: one window after its request was sent, or longer while the
//! feed keeps the folder (spec "5. The mount", "Listings"; feed lines keep it up to date).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;
use tokio::sync::watch;

use crate::errno::Errno;
use crate::feed::{Feed, RecordFacts, Validity};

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
    /// Not in the folder; true for `left` from now: until the listing's window ends, or the
    /// feed's trust in it when the feed keeps it valid (`Validity::Feed`). `sent_at`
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
    /// A feed `relist` arrived: the next miss lists the folder at once (decision 13), until
    /// a listing that no line raced is installed.
    relist: bool,
    /// This mount last put an entry in the folder then that its listing did not name. A
    /// listing sent before it lacks that entry, and the feed never adds it: the line of an
    /// own save matches the record the save left, so it changes nothing.
    added_here_at: Option<Instant>,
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
    /// A feed line for a name in the folder arrived while the listing was in flight.
    raced: bool,
    /// Names a feed line left unknown (decision 5, "drops ... the name's place in the
    /// folder's listing"): the listing answers nothing about them.
    unknown: HashSet<String>,
}

impl Listed {
    fn new(sent_at: Instant, names: Vec<String>, covers: Covers, raced: bool) -> Self {
        Self {
            sent_at,
            names: names.into_iter().collect(),
            covers,
            raced,
            unknown: HashSet::new(),
        }
    }

    fn facts(&self) -> RecordFacts {
        RecordFacts {
            sent_at: self.sent_at,
            is_link: false,
            raced: self.raced,
        }
    }

    fn covers_name(&self, name: &str) -> bool {
        match &self.covers {
            Covers::All => true,
            Covers::UpTo(last) => name <= last.as_str(),
        }
    }
}

/// A complete listing the feed keeps valid: what `readdir` answers from with no request.
pub(crate) struct KeptListing {
    pub names: Vec<String>,
    pub validity: Validity,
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
            if !listed.raced {
                entry.relist = false;
            }
            entry.answer = Some(listed);
        }
    }

    /// The listing of `path`'s folder, to change by a feed line.
    fn listing_of_parent(&mut self, path: &FsPath) -> Option<&mut Listed> {
        let folder = path.parent()?;
        self.folders.get_mut(&folder)?.answer.as_mut()
    }
}

pub(crate) struct RecentListings {
    window: Duration,
    state: Arc<Mutex<State>>,
    feed: Arc<Feed>,
}

impl RecentListings {
    /// Listings with a feed of their own that never connects: each answers for `window`.
    #[cfg(test)]
    pub fn new(window: Duration) -> Self {
        Self::with_feed(Arc::new(Feed::new(window)))
    }

    /// Listings valid for the feed's freshness window, or longer while the feed keeps them.
    pub fn with_feed(feed: Arc<Feed>) -> Self {
        Self {
            window: feed.freshness(),
            state: Arc::default(),
            feed,
        }
    }

    fn validity(&self, folder: &FsPath, listed: &Listed, now: Instant) -> Validity {
        self.feed.validity(&listed.facts(), Some(folder), now)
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
        let answered = entry.answer.as_ref().is_some_and(|listed| {
            self.feed
                .validity(&listed.facts(), Some(folder), now)
                .is_valid()
        });
        if answered {
            return Miss::Stat;
        }
        let counted = entry
            .last_miss
            .is_some_and(|at| now.saturating_duration_since(at) < window);
        if !counted && !made_here && !entry.relist {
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
    /// `sent_at`; `raced` when a feed line raced it. It replaces an older answer, never a newer
    /// one.
    pub fn record(
        &self,
        folder: &FsPath,
        sent_at: Instant,
        names: Vec<String>,
        covers: Covers,
        raced: bool,
    ) {
        let listed = Listed::new(sent_at, names, covers, raced);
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
        let name = path.name();
        if listed.unknown.contains(name) {
            return Answer::Unknown;
        }
        let validity = self.validity(&folder, listed, now);
        let left = match validity {
            Validity::Invalid => return Answer::Unknown,
            Validity::Feed { left } => left,
            Validity::Recent => {
                let age = now.saturating_duration_since(listed.sent_at);
                match self.window.checked_sub(age).filter(|left| !left.is_zero()) {
                    Some(left) => left,
                    None => return Answer::Unknown,
                }
            }
        };
        if listed.names.contains(name) {
            return Answer::Listed;
        }
        if !listed.covers_name(name) {
            return Answer::Unknown;
        }
        self.feed.count_trusted(validity);
        Answer::NotListed {
            left,
            sent_at: listed.sent_at,
        }
    }

    /// A feed line found `path` not in its folder's valid listing.
    pub fn lists_without(&self, path: &FsPath, now: Instant) -> bool {
        let Some(folder) = path.parent() else {
            return false;
        };
        let state = self.state.lock().unwrap();
        let Some(listed) = state.folders.get(&folder).and_then(|f| f.answer.as_ref()) else {
            return false;
        };
        let name = path.name();
        !listed.names.contains(name)
            && !listed.unknown.contains(name)
            && listed.covers_name(name)
            && self.validity(&folder, listed, now).is_valid()
    }

    /// The complete listing of `folder` that the feed keeps valid at `now`, with every name
    /// known: `readdir` answers from it with no request (spec "Listings").
    pub fn kept(&self, folder: &FsPath, now: Instant) -> Option<KeptListing> {
        let state = self.state.lock().unwrap();
        let listed = state.folders.get(folder)?.answer.as_ref()?;
        let complete = listed.covers == Covers::All && listed.unknown.is_empty();
        let validity = self.validity(folder, listed, now);
        let added_since = state.folders[folder]
            .added_here_at
            .is_some_and(|at| at >= listed.sent_at);
        if !complete || added_since || !validity.is_valid() {
            return None;
        }
        Some(KeptListing {
            names: listed.names.iter().cloned().collect(),
            validity,
        })
    }

    /// Whether some listing at or below `root` is refused because this mount added an entry
    /// under its folder after it was sent (`added_here`): the tree changed here since it was
    /// listed, and a walk of it would list those folders one by one.
    pub fn added_at_or_below(&self, root: &FsPath) -> bool {
        let state = self.state.lock().unwrap();
        state.folders.iter().any(|(folder, entry)| {
            folder.is_same_or_descendant_of(root)
                && entry
                    .answer
                    .as_ref()
                    .zip(entry.added_here_at)
                    .is_some_and(|(listed, added)| added >= listed.sent_at)
        })
    }

    /// Whether `folder` has a listing, valid or not (a request for it is a repeat).
    pub fn has_listing(&self, folder: &FsPath) -> bool {
        let state = self.state.lock().unwrap();
        state
            .folders
            .get(folder)
            .is_some_and(|entry| entry.answer.is_some())
    }

    /// The listing of `folder` sent at `sent_at`, if installed, was raced by a feed line. Called
    /// after the install: a line marked before it is seen here, one marked after it changed
    /// the installed listing.
    pub fn mark_raced(&self, folder: &FsPath, sent_at: Instant) {
        let mut state = self.state.lock().unwrap();
        if let Some(listed) = state
            .folders
            .get_mut(folder)
            .and_then(|entry| entry.answer.as_mut())
            .filter(|listed| listed.sent_at == sent_at)
        {
            listed.raced = true;
        }
    }

    /// A feed line applied an entry at `path`: its folder's listing names it.
    pub fn line_added(&self, path: &FsPath) {
        let mut state = self.state.lock().unwrap();
        if let Some(listed) = state.listing_of_parent(path) {
            listed.unknown.remove(path.name());
            listed.names.insert(path.name().to_owned());
        }
    }

    /// A feed line applied a `gone` at `path`: its folder's listing lacks it.
    pub fn line_removed(&self, path: &FsPath) {
        let mut state = self.state.lock().unwrap();
        if let Some(listed) = state.listing_of_parent(path) {
            listed.unknown.remove(path.name());
            listed.names.remove(path.name());
        }
    }

    /// A feed line dropped `path`'s record: its folder's listing answers nothing about it.
    pub fn line_unknown(&self, path: &FsPath) {
        let mut state = self.state.lock().unwrap();
        if let Some(listed) = state.listing_of_parent(path) {
            listed.names.remove(path.name());
            listed.unknown.insert(path.name().to_owned());
        }
    }

    /// An entry is now at `path`: this mount put it there (a save, a create, a move), or a
    /// feed line applied it (after `line_added` named it in its folder's listing). Every folder
    /// above it whose listing does not name the way down holds an entry its listing never had,
    /// so no listing of it sent before `at` is kept (`kept`). Lookups check this mount's changes
    /// against the listing's request time themselves (`Answer::NotListed`).
    pub fn added_here(&self, path: &FsPath, at: Instant) {
        let mut state = self.state.lock().unwrap();
        for entry in path.ancestors_and_self() {
            let Some(folder) = entry.parent() else {
                continue;
            };
            let names_it = state
                .folders
                .get(&folder)
                .and_then(|known| known.answer.as_ref())
                .is_some_and(|listed| listed.names.contains(entry.name()));
            if !names_it {
                let known = state.touch(&folder);
                known.added_here_at = known.added_here_at.max(Some(at));
            }
        }
    }

    /// A feed `relist` for `folder`: its listing goes, and its next miss lists it.
    pub fn relist(&self, folder: &FsPath) {
        let mut state = self.state.lock().unwrap();
        let entry = state.touch(folder);
        entry.answer = None;
        entry.relist = true;
    }

    /// A feed line ended or removed `path`: the listings of `path` and of every folder below
    /// it go. A listing in flight there is raced by the same line.
    pub fn forget_at_and_below(&self, path: &FsPath) {
        let mut state = self.state.lock().unwrap();
        for (folder, entry) in &mut state.folders {
            if folder.is_same_or_descendant_of(path) {
                entry.answer = None;
            }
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

    /// The listing was requested at `sent_at` and returned `names`; `raced` when a feed line
    /// raced it. Installed only if the folder was not forgotten while it was in flight.
    pub fn listed(self, sent_at: Instant, names: Vec<String>, covers: Covers, raced: bool) {
        let listed = Listed::new(sent_at, names, covers, raced);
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
        ticket.listed(t0, names(&["a"]), Covers::All, false);
        wait.done().await;
        assert_eq!(recent.answer(&p("/d/a"), t0), Answer::Listed);
    }

    #[test]
    fn a_listed_name_is_listed() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        two_misses(&recent, &p("/d"), t0).listed(t0, names(&["a", "b"]), Covers::All, false);
        assert_eq!(recent.answer(&p("/d/a"), t0), Answer::Listed);
    }

    #[test]
    fn a_listing_sent_before_an_own_add_it_lacks_is_not_kept() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let later = t0 + WINDOW / 4;
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All, false);
        recent.added_here(&p("/d/a"), later);
        assert!(
            recent.kept(&p("/d"), later).is_some(),
            "it names the way down"
        );
        recent.added_here(&p("/d/sub/new"), later);
        assert!(recent.kept(&p("/d"), later).is_none());
        recent.record(&p("/d"), later, names(&["a", "sub"]), Covers::All, false);
        assert!(
            recent.kept(&p("/d"), later).is_none(),
            "sent with the add, not after it"
        );
        let after = later + WINDOW / 4;
        recent.record(&p("/d"), after, names(&["a", "sub"]), Covers::All, false);
        assert!(recent.kept(&p("/d"), after).is_some());
    }

    #[test]
    fn a_name_not_listed_inside_the_range_is_not_listed_for_the_time_left() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(
            &p("/d"),
            t0,
            names(&["a", "c"]),
            Covers::UpTo("c".into()),
            false,
        );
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
        recent.record(&p("/d"), t0, names(&["Y"]), Covers::UpTo("Y".into()), false);
        assert_eq!(recent.answer(&p("/d/Z"), t0), Answer::Unknown);
        assert_eq!(
            recent.answer(&p("/d/a"), t0),
            Answer::Unknown,
            "Z < a in bytes"
        );
        recent.record(&p("/e"), t0, names(&["a"]), Covers::UpTo("a".into()), false);
        assert!(matches!(
            recent.answer(&p("/e/Z"), t0),
            Answer::NotListed { .. }
        ));
    }

    #[test]
    fn a_complete_listing_covers_every_name() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All, false);
        assert!(matches!(
            recent.answer(&p("/d/zzz"), t0),
            Answer::NotListed { .. }
        ));
    }

    #[test]
    fn an_answer_ends_one_window_after_its_request_was_sent() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All, false);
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
        recent.record(&p("/d"), later, names(&["new"]), Covers::All, false);
        recent.record(&p("/d"), t0, names(&["old"]), Covers::All, false);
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
            false,
        );
        assert_eq!(recent.answer(&p("/d/newest"), later), Answer::Listed);
    }

    #[test]
    fn a_miss_past_a_fresh_page_stats_without_listing_again() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        two_misses(&recent, &p("/d"), t0).listed(
            t0,
            names(&["a"]),
            Covers::UpTo("a".into()),
            false,
        );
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
        recent.record(&p("/d"), t0, names(&["a"]), Covers::All, false);
        recent.forget(&p("/d"));
        assert_eq!(recent.answer(&p("/d/a"), t0), Answer::Unknown);
    }

    #[test]
    fn the_map_stays_within_the_cap_and_keeps_a_listing_in_flight() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let _ticket = two_misses(&recent, &p("/flying"), t0);
        for i in 0..=REMEMBERED_FOLDERS + 10 {
            recent.record(&p(&format!("/d{i}")), t0, Vec::new(), Covers::All, false);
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
        ticket.listed(sent, names(&["a"]), Covers::All, false);
        assert_eq!(recent.answer(&p("/d/a"), sent), Answer::Unknown);
    }

    #[test]
    fn a_record_sent_before_a_forget_is_not_installed() {
        let recent = RecentListings::new(WINDOW);
        let sent = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        recent.forget(&p("/d"));
        recent.record(&p("/d"), sent, names(&["a"]), Covers::All, false);
        assert_eq!(recent.answer(&p("/d/a"), sent), Answer::Unknown);
        let after = Instant::now();
        recent.record(&p("/d"), after, names(&["a"]), Covers::All, false);
        assert_eq!(recent.answer(&p("/d/a"), after), Answer::Listed);
    }

    #[test]
    fn a_stale_ticket_keeps_the_newer_answer() {
        let recent = RecentListings::new(WINDOW);
        let t0 = Instant::now();
        let ticket = two_misses(&recent, &p("/d"), t0);
        let later = t0 + WINDOW / 4;
        recent.record(&p("/d"), later, names(&["new"]), Covers::All, false);
        ticket.listed(t0, names(&["old"]), Covers::All, false);
        assert_eq!(recent.answer(&p("/d/new"), later), Answer::Listed);
        assert!(matches!(
            recent.answer(&p("/d/old"), later),
            Answer::NotListed { .. }
        ));
    }
}
