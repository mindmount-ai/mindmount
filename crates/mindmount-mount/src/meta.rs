use std::collections::HashMap;
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use crate::own_change_log::{ANSWER_WINDOW, OwnChangeLog};
use crate::prune_schedule::PruneSchedule;
use crate::remote::Fresh;

/// Server metadata per path, stamped with the time its request was *sent*. Keyed by the
/// path the mount asked for (a listing through a link shows entries at the requested path).
///
/// Newest answer wins: an answer is dropped when the record already held was asked for
/// later, or when this mount changed the path (or a folder renamed above it) after the
/// request was sent. Otherwise an answer generated before this mount's own save could roll
/// the record back to the older version.
///
/// A `404` is kept as an absence by the same rules (spec "A not found answer is kept for
/// 1 s"): a lookup, `mkdir`'s free-name check or `rename`'s target check right after it
/// asks nothing. `fresh` and `latest` never return one: their callers want what the server
/// has.
pub struct MetaCache {
    records: HashMap<FsPath, Record>,
    own_changes: OwnChangeLog,
    freshness: Duration,
    root: FsPath,
    prune_schedule: PruneSchedule,
}

/// A server answer and when its request was *sent*: the time an answer is compared by.
struct Record {
    answer: Answer,
    asked_at: Instant,
}

/// What the server answered about a path.
#[expect(
    clippy::large_enum_variant,
    reason = "almost every record is found: boxing it would add an allocation to each"
)]
enum Answer {
    Found(EntryMeta),
    /// `404`: the server has nothing at the path.
    Absent,
}

impl Record {
    /// The entry this record shows to `fresh` and `latest`; `None` for an absence.
    fn found(&self) -> Option<&EntryMeta> {
        match &self.answer {
            Answer::Found(meta) => Some(meta),
            Answer::Absent => None,
        }
    }
}

/// How far one of this mount's own changes reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The path itself.
    Path,
    /// The path and everything below it (a folder rename).
    Subtree,
}

impl MetaCache {
    pub fn new(freshness: Duration, root: FsPath) -> Self {
        Self {
            records: HashMap::new(),
            // A subtree read is as fresh as the metadata it answers with.
            own_changes: OwnChangeLog::new(freshness),
            freshness,
            root,
            prune_schedule: PruneSchedule::new(),
        }
    }

    /// How long a record is kept: no answer still in flight and no record a running listing
    /// just stored is dropped, whichever of the answer window and the freshness window is
    /// longer.
    fn record_retention(&self) -> Duration {
        ANSWER_WINDOW.max(self.freshness)
    }

    /// Drops records older than the retention (never the mount root's), when the schedule
    /// says it is due.
    fn prune(&mut self, now: Instant) {
        if !self.prune_schedule.is_due(self.records.len(), now) {
            return;
        }
        if let Some(oldest_kept) = now.checked_sub(self.record_retention()) {
            let root = &self.root;
            self.records
                .retain(|path, record| path == root || record.asked_at >= oldest_kept);
        }
        self.prune_schedule.pruned(self.records.len(), now);
    }

    /// Stores the server's answer to a request sent at `sent_at`, unless this mount knows
    /// something newer. Returns the record that wins: the answer, a newer record, or `None`
    /// when this mount changed the path since and holds no record of the result.
    pub fn put_at(
        &mut self,
        path: FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
    ) -> Option<EntryMeta> {
        if !self.is_outdated(&path, sent_at) {
            self.records.insert(
                path.clone(),
                Record {
                    answer: Answer::Found(meta.into_inner()),
                    asked_at: sent_at,
                },
            );
            self.drop_absences_above(&path, sent_at);
            self.prune(sent_at);
        }
        self.latest(&path).cloned()
    }

    /// A `404` answered to a request sent at `sent_at`: kept as an absence unless this mount
    /// knows something newer. Returns whether the absence stands.
    pub fn absent_at(&mut self, path: &FsPath, sent_at: Instant) -> bool {
        if self.is_outdated(path, sent_at) {
            return false;
        }
        let absence = Record {
            answer: Answer::Absent,
            asked_at: sent_at,
        };
        self.records.insert(path.clone(), absence);
        self.prune(sent_at);
        true
    }

    /// This mount changed `path` on the server at `at`, within `scope`: those records go,
    /// and answers to requests sent before `at` are dropped.
    pub fn own_change(&mut self, path: &FsPath, scope: Scope, at: Instant) {
        match scope {
            Scope::Path => {
                self.records.remove(path);
            }
            Scope::Subtree => self
                .records
                .retain(|record_path, _| !record_path.is_same_or_descendant_of(path)),
        }
        self.own_changes.note(path, scope, at);
    }

    /// Implicit folders above `path` may vanish or appear with its change at `at`: their
    /// records go, and answers about them sent before `at` are dropped.
    pub fn own_change_above(&mut self, path: &FsPath, at: Instant) {
        for ancestor in path.ancestors() {
            self.records.remove(&ancestor);
        }
        self.own_changes.note_folders_above(path, at);
    }

    /// The record of this mount's own change at `at`, from the server's answer to it.
    pub fn put_own(&mut self, path: FsPath, meta: Fresh<EntryMeta>, at: Instant) {
        self.own_change(&path, Scope::Path, at);
        let record = Record {
            answer: Answer::Found(meta.into_inner()),
            asked_at: at,
        };
        self.drop_absences_above(&path, at);
        self.records.insert(path, record);
        self.prune(at);
    }

    /// The server had `path` at `found_at`, so it had every folder above it: an absence of
    /// one asked for before then is wrong (`mkdir`'s free-name check, then a file saved or
    /// found inside). One asked for later stands: the folder vanished since.
    fn drop_absences_above(&mut self, path: &FsPath, found_at: Instant) {
        for folder in path.ancestors() {
            let older_absence = self.records.get(&folder).is_some_and(|record| {
                matches!(record.answer, Answer::Absent) && record.asked_at <= found_at
            });
            if older_absence {
                self.records.remove(&folder);
            }
        }
    }

    pub(crate) fn own_changes(&self) -> &OwnChangeLog {
        &self.own_changes
    }

    /// A record younger than the freshness window.
    pub fn fresh(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.fresh_record(path).and_then(Record::found)
    }

    /// The server answered `404` for `path` within the freshness window.
    pub fn fresh_absent(&self, path: &FsPath) -> bool {
        self.fresh_record(path)
            .is_some_and(|record| matches!(record.answer, Answer::Absent))
    }

    fn fresh_record(&self, path: &FsPath) -> Option<&Record> {
        self.records
            .get(path)
            .filter(|record| record.asked_at.elapsed() < self.freshness)
    }

    /// The last record, however old (`readlink`, log details).
    pub fn latest(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records.get(path).and_then(Record::found)
    }

    /// The record is wrong (the server said so): it goes, and the next use asks again.
    pub fn invalidate(&mut self, path: &FsPath) {
        self.records.remove(path);
    }

    fn is_outdated(&self, path: &FsPath, sent_at: Instant) -> bool {
        let newer_record = self
            .records
            .get(path)
            .is_some_and(|record| record.asked_at > sent_at);
        newer_record || self.own_changes.changed_since(path, sent_at)
    }
}

#[cfg(test)]
#[expect(
    clippy::unchecked_time_subtraction,
    reason = "test instants start at or after Instant::now(), far from the clock's origin"
)]
mod tests {
    use mindmount_proto::ids::Version;
    use mindmount_testkit::p;

    use super::*;
    use crate::prune_schedule::PRUNE_AT;

    fn record(version: Version) -> Fresh<EntryMeta> {
        let mut meta = EntryMeta::implicit_dir(p("/f"), true);
        meta.version = Some(version);
        Fresh::assumed(meta)
    }

    fn version(meta: Option<EntryMeta>) -> Option<Version> {
        meta.and_then(|meta| meta.version)
    }

    #[test]
    fn an_answer_asked_for_before_the_record_held_is_dropped() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        cache.put_at(p("/f"), record(Version::new(2)), later);
        assert_eq!(
            version(cache.put_at(p("/f"), record(Version::new(1)), earlier)),
            Some(Version::new(2))
        );
        assert_eq!(
            version(cache.put_at(p("/f"), record(Version::new(3)), later)),
            Some(Version::new(3))
        );
    }

    #[test]
    fn an_answer_sent_before_an_own_change_is_dropped() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.put_own(p("/f"), record(Version::new(8)), Instant::now());
        assert_eq!(
            version(cache.put_at(p("/f"), record(Version::new(7)), sent)),
            Some(Version::new(8))
        );
        assert!(!cache.absent_at(&p("/f"), sent));
        cache.own_change(&p("/g"), Scope::Path, Instant::now());
        assert_eq!(cache.put_at(p("/g"), record(Version::new(1)), sent), None);
        assert!(cache.latest(&p("/g")).is_none());
    }

    #[test]
    fn a_folder_rename_outdates_answers_for_everything_below_it() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.put_at(p("/d/x"), record(Version::new(1)), sent);
        cache.own_change(&p("/d"), Scope::Subtree, Instant::now());
        assert!(cache.latest(&p("/d/x")).is_none());
        assert_eq!(cache.put_at(p("/d/x"), record(Version::new(1)), sent), None);
        cache.own_change(&p("/e"), Scope::Path, Instant::now());
        assert_eq!(
            version(cache.put_at(p("/e/y"), record(Version::new(1)), sent)),
            Some(Version::new(1))
        );
    }

    #[test]
    fn a_change_outdates_answers_about_the_folders_above_it() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.put_at(p("/a"), record(Version::new(1)), sent);
        cache.own_change_above(&p("/a/b/f"), Instant::now());
        assert!(cache.latest(&p("/a")).is_none());
        assert_eq!(cache.put_at(p("/a/b"), record(Version::new(1)), sent), None);
        assert_eq!(
            version(cache.put_at(p("/a/b/f"), record(Version::new(1)), sent)),
            Some(Version::new(1))
        );
    }

    #[test]
    fn records_older_than_the_retention_are_pruned() {
        let mut cache = MetaCache::new(Duration::from_secs(1), p("/r"));
        let now = Instant::now() + ANSWER_WINDOW + Duration::from_secs(10);
        let outside = now - ANSWER_WINDOW - Duration::from_secs(1);
        let inside = now - ANSWER_WINDOW + Duration::from_secs(1);
        cache.put_at(p("/r"), record(Version::new(1)), outside);
        for i in 0..PRUNE_AT {
            cache.put_at(p(&format!("/old{i}")), record(Version::new(1)), outside);
        }
        cache.absent_at(&p("/old-absent"), outside);
        cache.put_at(p("/recent"), record(Version::new(1)), inside);
        cache.put_at(p("/new"), record(Version::new(1)), now);
        assert_eq!(
            cache.records.len(),
            3,
            "the root, the recent one and the new one"
        );
        assert!(cache.latest(&p("/r")).is_some());
    }

    #[test]
    fn an_absence_is_fresh_for_the_window() {
        let freshness = Duration::from_millis(50);
        let mut cache = MetaCache::new(freshness, FsPath::root());
        assert!(cache.absent_at(&p("/f"), Instant::now()));
        assert!(cache.fresh_absent(&p("/f")));
        assert!(!cache.fresh_absent(&p("/g")));
        std::thread::sleep(freshness + Duration::from_millis(10));
        assert!(!cache.fresh_absent(&p("/f")));
    }

    #[test]
    fn an_absence_is_never_fresh_or_latest() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.put_at(p("/f"), record(Version::new(1)), Instant::now());
        cache.absent_at(&p("/f"), Instant::now());
        assert!(cache.fresh(&p("/f")).is_none());
        assert!(cache.latest(&p("/f")).is_none());
    }

    #[test]
    fn an_older_answer_never_replaces_a_newer_absence() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        assert!(cache.absent_at(&p("/f"), later));
        assert_eq!(
            cache.put_at(p("/f"), record(Version::new(1)), earlier),
            None
        );
        assert!(cache.fresh_absent(&p("/f")));
    }

    #[test]
    fn an_older_absence_never_replaces_a_newer_answer() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        cache.put_at(p("/f"), record(Version::new(1)), later);
        assert!(!cache.absent_at(&p("/f"), earlier));
        assert!(!cache.fresh_absent(&p("/f")));
        assert_eq!(
            version(cache.latest(&p("/f")).cloned()),
            Some(Version::new(1))
        );
    }

    #[test]
    fn own_change_drops_an_absence() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.absent_at(&p("/f"), Instant::now());
        cache.own_change(&p("/f"), Scope::Path, Instant::now());
        assert!(!cache.fresh_absent(&p("/f")));
    }

    #[test]
    fn own_change_above_drops_absences_of_the_folders_above() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.absent_at(&p("/a"), sent);
        cache.absent_at(&p("/a/b"), sent);
        cache.absent_at(&p("/a/c"), sent);
        cache.own_change_above(&p("/a/b/f"), Instant::now());
        assert!(!cache.fresh_absent(&p("/a")));
        assert!(!cache.fresh_absent(&p("/a/b")));
        assert!(cache.fresh_absent(&p("/a/c")), "not above the change");
    }

    #[test]
    fn a_subtree_change_drops_absences_below() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.absent_at(&p("/d/x"), sent);
        cache.absent_at(&p("/e/x"), sent);
        cache.own_change(&p("/d"), Scope::Subtree, Instant::now());
        assert!(!cache.fresh_absent(&p("/d/x")));
        assert!(cache.fresh_absent(&p("/e/x")));
    }

    #[test]
    fn invalidate_drops_an_absence() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.absent_at(&p("/f"), Instant::now());
        cache.invalidate(&p("/f"));
        assert!(!cache.fresh_absent(&p("/f")));
    }

    #[test]
    fn put_own_replaces_an_absence() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.absent_at(&p("/f"), Instant::now());
        cache.put_own(p("/f"), record(Version::new(2)), Instant::now());
        assert!(!cache.fresh_absent(&p("/f")));
        assert_eq!(
            version(cache.fresh(&p("/f")).cloned()),
            Some(Version::new(2))
        );
    }

    #[test]
    fn a_found_entry_drops_older_absences_of_the_folders_above() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        cache.absent_at(&p("/a"), earlier);
        cache.absent_at(&p("/a/b"), later);
        cache.put_at(
            p("/a/b/f"),
            record(Version::new(1)),
            later - Duration::from_millis(5),
        );
        assert!(
            !cache.fresh_absent(&p("/a")),
            "asked before the entry below"
        );
        assert!(
            cache.fresh_absent(&p("/a/b")),
            "asked after: it vanished since"
        );
        cache.put_own(
            p("/a/b/g"),
            record(Version::new(1)),
            later + Duration::from_millis(5),
        );
        assert!(!cache.fresh_absent(&p("/a/b")));
    }
}
