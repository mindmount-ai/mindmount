//! This mount's own changes on the server, logged with when they happened.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;

use crate::meta::Scope;
use crate::prune_schedule::PruneSchedule;

/// How long an own change outdates server answers sent before it: longer than any request
/// can stay in flight (client timeouts and retries), so an answer sent before the change is
/// always recognised as older.
pub(crate) const ANSWER_WINDOW: Duration = Duration::from_secs(120);

/// What this mount changed, and when. It answers two questions: is a server answer sent at
/// `t` older than an own change (`changed_since`), and which paths changed since a subtree
/// read was sent (`changes_since`).
pub(crate) struct OwnChangeLog {
    noted: HashMap<FsPath, Noted>,
    /// A subtree read older than this is expired (the metadata freshness window).
    subtree_window: Duration,
    latest_change: Option<Instant>,
    prune_schedule: PruneSchedule,
}

#[derive(Debug, Clone, Copy)]
struct Noted {
    /// The latest note: a change of the path, or of something below it that can make an
    /// implicit folder at the path appear or vanish.
    at: Instant,
    /// Once a change reached the subtree, later notes of the path keep reaching it.
    scope: Scope,
    /// The latest change of the path itself.
    changed_at: Option<Instant>,
}

impl OwnChangeLog {
    pub fn new(subtree_window: Duration) -> Self {
        Self {
            noted: HashMap::new(),
            subtree_window,
            latest_change: None,
            prune_schedule: PruneSchedule::new(),
        }
    }

    /// This mount changed `path`, within `scope`, at `at`. A note never moves a time back:
    /// two changes stamped in one order may be noted in the other.
    pub fn note(&mut self, path: &FsPath, scope: Scope, at: Instant) {
        self.latest_change = self.latest_change.max(Some(at));
        self.record(path, scope, at, Some(at));
    }

    /// Implicit folders above `path` may have appeared or vanished with its change at `at`.
    pub fn note_folders_above(&mut self, path: &FsPath, at: Instant) {
        for ancestor in path.ancestors() {
            self.record(&ancestor, Scope::Path, at, None);
        }
    }

    /// Whether this mount changed `path`, or a subtree above it, after `t`.
    pub fn changed_since(&self, path: &FsPath, t: Instant) -> bool {
        let noted_after = |noted: &FsPath| self.noted.get(noted).filter(|noted| noted.at > t);
        noted_after(path).is_some()
            || path.ancestors().iter().any(|ancestor| {
                noted_after(ancestor).is_some_and(|noted| noted.scope == Scope::Subtree)
            })
    }

    /// Whether this mount changed `path` itself (not merely something below it), or a
    /// subtree above it, after `t`. A subtree above counts by the time of its own change (a
    /// move), not by its latest note: a change elsewhere below a moved folder leaves `path`
    /// as it was, and a listing that takes it for removed loses names the server still has.
    pub fn path_changed_since(&self, path: &FsPath, t: Instant) -> bool {
        let changed_after = |noted: &Noted| noted.changed_at.is_some_and(|changed| changed > t);
        self.noted.get(path).is_some_and(changed_after)
            || path.ancestors().iter().any(|ancestor| {
                self.noted
                    .get(ancestor)
                    .is_some_and(|noted| noted.scope == Scope::Subtree && changed_after(noted))
            })
    }

    /// The paths this mount changed at or after `t`, as a subtree read sees them: it looks
    /// back one subtree window from the latest change, since a read taken before that has
    /// expired.
    pub fn changes_since(&self, t: Instant) -> impl Iterator<Item = &FsPath> {
        let window_start = self
            .latest_change
            .and_then(|latest| latest.checked_sub(self.subtree_window));
        self.noted
            .iter()
            .filter(move |(_, noted)| {
                noted.changed_at.is_some_and(|changed| {
                    changed >= t && window_start.is_none_or(|start| changed > start)
                })
            })
            .map(|(path, _)| path)
    }

    fn record(&mut self, path: &FsPath, scope: Scope, at: Instant, changed_at: Option<Instant>) {
        let earlier = self.noted.get(path);
        let scope = if earlier.is_some_and(|noted| noted.scope == Scope::Subtree) {
            Scope::Subtree
        } else {
            scope
        };
        let changed_at = changed_at.max(earlier.and_then(|noted| noted.changed_at));
        let noted_at = earlier.map_or(at, |noted| noted.at.max(at));
        self.noted.insert(
            path.clone(),
            Noted {
                at: noted_at,
                scope,
                changed_at,
            },
        );
        self.prune(at);
    }

    /// Both questions are answered from one log, so it keeps a change for the longer window.
    fn retention(&self) -> Duration {
        ANSWER_WINDOW.max(self.subtree_window)
    }

    fn prune(&mut self, now: Instant) {
        if !self.prune_schedule.is_due(self.noted.len(), now) {
            return;
        }
        let retention = self.retention();
        self.noted
            .retain(|_, noted| now.duration_since(noted.at) < retention);
        self.prune_schedule.pruned(self.noted.len(), now);
    }
}

#[cfg(test)]
#[expect(
    clippy::unchecked_time_subtraction,
    reason = "test instants start at or after Instant::now(), far from the clock's origin"
)]
mod tests {
    use mindmount_testkit::p;

    use super::*;
    use crate::prune_schedule::PRUNE_AT;

    const SUBTREE_WINDOW: Duration = Duration::from_secs(1);

    fn changes(log: &OwnChangeLog, since: Instant) -> Vec<String> {
        let mut paths: Vec<String> = log
            .changes_since(since)
            .map(|path| path.as_str().to_owned())
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn a_change_below_a_folder_is_not_a_change_of_the_folder_itself() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let before = Instant::now();
        let at = before + Duration::from_millis(10);
        log.note(&p("/d/f"), Scope::Path, at);
        log.note_folders_above(&p("/d/f"), at);
        assert!(log.changed_since(&p("/d"), before));
        assert!(!log.path_changed_since(&p("/d"), before));
        assert!(log.path_changed_since(&p("/d/f"), before));
        log.note(&p("/e"), Scope::Subtree, at);
        assert!(
            log.path_changed_since(&p("/e/x"), before),
            "a subtree above"
        );
    }

    #[test]
    fn a_change_below_a_moved_folder_is_not_a_change_of_its_other_paths() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let before = Instant::now();
        let moved_at = before + Duration::from_millis(10);
        let removed_at = moved_at + Duration::from_millis(10);
        log.note(&p("/e"), Scope::Subtree, moved_at);
        log.note(&p("/e/x"), Scope::Path, removed_at);
        log.note_folders_above(&p("/e/x"), removed_at);
        assert!(!log.path_changed_since(&p("/e/sub/a"), moved_at));
        assert!(log.path_changed_since(&p("/e/sub/a"), before), "the move");
        assert!(log.path_changed_since(&p("/e/x"), moved_at));
    }

    #[test]
    fn a_path_change_outdates_only_that_path_and_only_before_it() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let before = Instant::now();
        let at = before + Duration::from_millis(10);
        log.note(&p("/d/f"), Scope::Path, at);
        assert!(log.changed_since(&p("/d/f"), before));
        assert!(!log.changed_since(&p("/d/f"), at), "not after the change");
        assert!(!log.changed_since(&p("/d/f/x"), before));
        assert!(!log.changed_since(&p("/d"), before));
    }

    #[test]
    fn a_subtree_change_outdates_everything_below_it() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let before = Instant::now();
        let at = before + Duration::from_millis(10);
        log.note(&p("/d"), Scope::Subtree, at);
        assert!(log.changed_since(&p("/d/x/y"), before));
        assert!(!log.changed_since(&p("/d/x/y"), at));
        assert!(!log.changed_since(&p("/e/x"), before));
    }

    #[test]
    fn a_later_path_change_keeps_the_subtree_reach() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let before = Instant::now();
        log.note(&p("/d"), Scope::Subtree, before + Duration::from_millis(10));
        log.note(&p("/d"), Scope::Path, before + Duration::from_millis(20));
        assert!(log.changed_since(&p("/d/x"), before + Duration::from_millis(15)));
    }

    #[test]
    fn folders_above_a_change_are_outdated_but_not_changes_themselves() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let before = Instant::now();
        let at = before + Duration::from_millis(10);
        log.note(&p("/a/b/f"), Scope::Path, at);
        log.note_folders_above(&p("/a/b/f"), at);
        assert!(log.changed_since(&p("/a"), before));
        assert!(log.changed_since(&p("/a/b"), before));
        assert!(!log.changed_since(&p("/a/c"), before));
        assert_eq!(changes(&log, before), ["/a/b/f"]);
    }

    #[test]
    fn changes_since_lists_the_changes_at_or_after_a_moment() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let first = Instant::now();
        let second = first + Duration::from_millis(10);
        log.note(&p("/a"), Scope::Path, first);
        log.note(&p("/b"), Scope::Subtree, second);
        assert_eq!(changes(&log, first), ["/a", "/b"]);
        assert_eq!(changes(&log, second), ["/b"]);
        assert!(changes(&log, second + Duration::from_millis(1)).is_empty());
    }

    #[test]
    fn subtree_reads_look_back_one_window_from_the_latest_change() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let first = Instant::now();
        log.note(&p("/a"), Scope::Path, first);
        log.note(&p("/b"), Scope::Path, first + SUBTREE_WINDOW / 2);
        assert_eq!(changes(&log, first), ["/a", "/b"]);
        let after_the_window = first + SUBTREE_WINDOW + Duration::from_millis(1);
        log.note(&p("/c"), Scope::Path, after_the_window);
        assert_eq!(changes(&log, first), ["/b", "/c"]);
        assert!(
            log.changed_since(&p("/a"), first - Duration::from_millis(1)),
            "a metadata answer still sees it"
        );
    }

    #[test]
    fn a_note_stamped_earlier_never_moves_a_time_back() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        log.note(&p("/a/f"), Scope::Path, later);
        log.note_folders_above(&p("/a/f"), later);
        log.note(&p("/a/g"), Scope::Path, earlier);
        log.note_folders_above(&p("/a/g"), earlier);
        log.note(&p("/a/f"), Scope::Path, earlier);
        let between = earlier + Duration::from_millis(5);
        assert!(
            log.changed_since(&p("/a"), between),
            "the folder keeps the later note"
        );
        assert!(
            log.changed_since(&p("/a/f"), between),
            "the path keeps the later note"
        );
        assert_eq!(log.latest_change, Some(later));
        assert_eq!(changes(&log, between), ["/a/f"]);
    }

    /// Puts `count` changes noted at `at` into the log, without pruning.
    fn noted_at(log: &mut OwnChangeLog, prefix: &str, count: usize, at: Instant) {
        for i in 0..count {
            let noted = Noted {
                at,
                scope: Scope::Path,
                changed_at: Some(at),
            };
            log.noted.insert(p(&format!("/{prefix}{i}")), noted);
        }
    }

    #[test]
    fn the_prune_keeps_changes_inside_the_retention() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let now = Instant::now() + ANSWER_WINDOW + Duration::from_secs(10);
        let outside = now - ANSWER_WINDOW - Duration::from_secs(1);
        let inside = now - ANSWER_WINDOW + Duration::from_secs(1);
        noted_at(&mut log, "old", PRUNE_AT, outside);
        noted_at(&mut log, "recent", PRUNE_AT, inside);
        log.note(&p("/new"), Scope::Path, now);
        assert_eq!(log.noted.len(), PRUNE_AT + 1, "only the old ones go");
        assert!(log.changed_since(&p("/recent0"), outside));
    }

    #[test]
    fn the_retention_is_the_longer_window() {
        let long_subtree_window = ANSWER_WINDOW * 2;
        let mut log = OwnChangeLog::new(long_subtree_window);
        let now = Instant::now() + long_subtree_window + Duration::from_secs(10);
        let older_than_answers = now - ANSWER_WINDOW - Duration::from_secs(1);
        noted_at(&mut log, "kept", 2 * PRUNE_AT, older_than_answers);
        log.note(&p("/new"), Scope::Path, now);
        assert_eq!(
            log.noted.len(),
            2 * PRUNE_AT + 1,
            "inside the subtree window"
        );
    }

    #[test]
    fn forgotten_changes_are_not_scanned_on_every_change() {
        let mut log = OwnChangeLog::new(SUBTREE_WINDOW);
        let now = Instant::now() + ANSWER_WINDOW + Duration::from_secs(10);
        let forgotten = now - ANSWER_WINDOW - Duration::from_secs(1);
        noted_at(&mut log, "old", 2 * PRUNE_AT, forgotten);
        log.note(&p("/a"), Scope::Path, now);
        assert_eq!(log.noted.len(), 1, "the first change prunes");

        noted_at(&mut log, "live", PRUNE_AT, now);
        noted_at(&mut log, "late", 5, forgotten);
        let before = log.noted.len();
        log.note(&p("/b"), Scope::Path, now);
        assert_eq!(
            log.noted.len(),
            before + 1,
            "no second scan within the interval"
        );
    }
}
