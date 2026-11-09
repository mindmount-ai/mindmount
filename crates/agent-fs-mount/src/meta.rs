use std::collections::HashMap;
use std::time::{Duration, Instant};

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

use crate::own_change_log::{ANSWER_WINDOW, OwnChangeLog, PRUNE_AT, PRUNE_INTERVAL};
use crate::remote::Fresh;

/// Server metadata per path, stamped with the time its request was *sent*. Keyed by the
/// path the mount asked for (a listing through a link shows entries at the requested path).
///
/// Newest answer wins: an answer is dropped when the record already held was asked for
/// later, or when this mount changed the path (or a folder renamed above it) after the
/// request was sent. Otherwise an answer generated before this mount's own save could roll
/// the record back to the older version.
pub struct MetaCache {
    records: HashMap<FsPath, Record>,
    own_changes: OwnChangeLog,
    freshness: Duration,
    root: FsPath,
    last_prune: Instant,
    len_after_last_prune: usize,
}

/// A server record and when its request was *sent*: the time an answer is compared by.
struct Record {
    meta: EntryMeta,
    asked_at: Instant,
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
            last_prune: Instant::now(),
            len_after_last_prune: 0,
        }
    }

    /// How long a record is kept: no answer still in flight and no record a running listing
    /// just stored is dropped, whichever of the answer window and the freshness window is
    /// longer.
    fn record_retention(&self) -> Duration {
        ANSWER_WINDOW.max(self.freshness)
    }

    /// Drops records older than the retention (never the mount root's), as `own_changes`
    /// does: only above `PRUNE_AT` records, and when they doubled since the last prune or
    /// `PRUNE_INTERVAL` passed, so a bulk write never scans them on every store.
    fn prune(&mut self, now: Instant) {
        let len = self.records.len();
        if len <= PRUNE_AT {
            return;
        }
        let doubled = len >= self.len_after_last_prune.max(PRUNE_AT) * 2;
        let interval_passed = now.saturating_duration_since(self.last_prune) >= PRUNE_INTERVAL;
        if !doubled && !interval_passed {
            return;
        }
        if let Some(oldest_kept) = now.checked_sub(self.record_retention()) {
            let root = &self.root;
            self.records
                .retain(|path, record| path == root || record.asked_at >= oldest_kept);
        }
        self.last_prune = now;
        self.len_after_last_prune = self.records.len();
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
                    meta: meta.into_inner(),
                    asked_at: sent_at,
                },
            );
            self.prune(sent_at);
        }
        self.latest(&path).cloned()
    }

    /// A `404` answered to a request sent at `sent_at`: drops the record unless this mount
    /// knows something newer. Returns whether the absence stands.
    pub fn absent_at(&mut self, path: &FsPath, sent_at: Instant) -> bool {
        if self.is_outdated(path, sent_at) {
            return false;
        }
        self.records.remove(path);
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
            meta: meta.into_inner(),
            asked_at: at,
        };
        self.records.insert(path, record);
        self.prune(at);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.records.len()
    }

    pub(crate) fn own_changes(&self) -> &OwnChangeLog {
        &self.own_changes
    }

    /// A record younger than the freshness window.
    pub fn fresh(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records
            .get(path)
            .filter(|record| record.asked_at.elapsed() < self.freshness)
            .map(|record| &record.meta)
    }

    /// The last record, however old (`readlink`, log details).
    pub fn latest(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records.get(path).map(|record| &record.meta)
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
    use agent_fs_proto::ids::Version;
    use agent_fs_testkit::p;

    use super::*;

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
        cache.put_at(p("/recent"), record(Version::new(1)), inside);
        cache.put_at(p("/new"), record(Version::new(1)), now);
        assert_eq!(cache.len(), 3, "the root, the recent one and the new one");
        assert!(cache.latest(&p("/r")).is_some());
    }
}
