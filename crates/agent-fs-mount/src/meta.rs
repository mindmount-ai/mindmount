use std::collections::HashMap;
use std::time::{Duration, Instant};

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

/// How long this mount remembers one of its own changes: longer than any request can stay
/// in flight (client timeouts and retries), so an answer sent before the change is always
/// recognised as older.
const OWN_CHANGE_MEMORY: Duration = Duration::from_secs(120);
/// Forgotten own changes are not pruned below this many remembered.
const OWN_CHANGES_PRUNE_AT: usize = 1024;
/// Above `OWN_CHANGES_PRUNE_AT`, the map is pruned when it has doubled since the last
/// prune, or after this long, so a bulk write never scans it on every upload.
const OWN_CHANGES_PRUNE_INTERVAL: Duration = Duration::from_secs(1);

/// Server metadata per path, stamped with the time its request was *sent*. Keyed by the
/// path the mount asked for (a listing through a link shows entries at the requested path).
///
/// Newest answer wins: an answer is dropped when the record already held was asked for
/// later, or when this mount changed the path (or a folder renamed above it) after the
/// request was sent. Otherwise an answer generated before this mount's own save could roll
/// the record back to the older version.
pub struct MetaCache {
    records: HashMap<FsPath, (EntryMeta, Instant)>,
    own_changes: HashMap<FsPath, OwnChange>,
    last_prune: Instant,
    len_after_last_prune: usize,
    freshness: Duration,
}

#[derive(Debug, Clone, Copy)]
struct OwnChange {
    at: Instant,
    /// Everything below the path changed too (a folder rename).
    subtree: bool,
}

impl MetaCache {
    pub fn new(freshness: Duration) -> Self {
        Self {
            records: HashMap::new(),
            own_changes: HashMap::new(),
            last_prune: Instant::now(),
            len_after_last_prune: 0,
            freshness,
        }
    }

    /// Stores the server's answer to a request sent at `sent_at`, unless this mount knows
    /// something newer. Returns the record that wins: the answer, a newer record, or `None`
    /// when this mount changed the path since and holds no record of the result.
    pub fn put_at(&mut self, path: FsPath, meta: EntryMeta, sent_at: Instant) -> Option<EntryMeta> {
        if !self.is_outdated(&path, sent_at) {
            self.records.insert(path.clone(), (meta, sent_at));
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

    /// This mount just changed `path` on the server (and everything below it when
    /// `subtree`): its records go, and answers to requests sent before now are dropped.
    pub fn own_change(&mut self, path: &FsPath, subtree: bool) -> Instant {
        let now = Instant::now();
        if subtree {
            self.records
                .retain(|record, _| !record.is_same_or_descendant_of(path));
        } else {
            self.records.remove(path);
        }
        let subtree = subtree || self.own_changes.get(path).is_some_and(|c| c.subtree);
        self.own_changes
            .insert(path.clone(), OwnChange { at: now, subtree });
        self.prune_own_changes(now);
        now
    }

    fn prune_own_changes(&mut self, now: Instant) {
        let len = self.own_changes.len();
        if len <= OWN_CHANGES_PRUNE_AT {
            return;
        }
        let doubled = len >= self.len_after_last_prune.max(OWN_CHANGES_PRUNE_AT) * 2;
        let interval_passed = now.duration_since(self.last_prune) >= OWN_CHANGES_PRUNE_INTERVAL;
        if !doubled && !interval_passed {
            return;
        }
        self.own_changes
            .retain(|_, change| now.duration_since(change.at) < OWN_CHANGE_MEMORY);
        self.last_prune = now;
        self.len_after_last_prune = self.own_changes.len();
    }

    /// The record of this mount's own change, from the server's answer to it.
    pub fn put_own(&mut self, path: FsPath, meta: EntryMeta) {
        let at = self.own_change(&path, false);
        self.records.insert(path, (meta, at));
    }

    /// A record younger than the freshness window.
    pub fn fresh(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records
            .get(path)
            .filter(|(_, at)| at.elapsed() < self.freshness)
            .map(|(meta, _)| meta)
    }

    /// The last record, however old (`readlink`, log details).
    pub fn latest(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records.get(path).map(|(meta, _)| meta)
    }

    /// The record is wrong (the server said so): it goes, and the next use asks again.
    pub fn invalidate(&mut self, path: &FsPath) {
        self.records.remove(path);
    }

    fn is_outdated(&self, path: &FsPath, sent_at: Instant) -> bool {
        let newer_record = self.records.get(path).is_some_and(|(_, at)| *at > sent_at);
        let changed_since = |change: Option<&OwnChange>, exact: bool| {
            change.is_some_and(|change| change.at > sent_at && (exact || change.subtree))
        };
        newer_record
            || changed_since(self.own_changes.get(path), true)
            || path
                .ancestors()
                .iter()
                .any(|ancestor| changed_since(self.own_changes.get(ancestor), false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn record(version: i64) -> EntryMeta {
        let mut meta = EntryMeta::implicit_dir(p("/f"), true);
        meta.version = Some(version);
        meta
    }

    fn version(meta: Option<EntryMeta>) -> Option<i64> {
        meta.and_then(|meta| meta.version)
    }

    #[test]
    fn an_answer_asked_for_before_the_record_held_is_dropped() {
        let mut cache = MetaCache::new(Duration::from_secs(1));
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        cache.put_at(p("/f"), record(2), later);
        assert_eq!(version(cache.put_at(p("/f"), record(1), earlier)), Some(2));
        assert_eq!(version(cache.put_at(p("/f"), record(3), later)), Some(3));
    }

    #[test]
    fn an_answer_sent_before_an_own_change_is_dropped() {
        let mut cache = MetaCache::new(Duration::from_secs(1));
        let sent = Instant::now();
        cache.put_own(p("/f"), record(8));
        assert_eq!(version(cache.put_at(p("/f"), record(7), sent)), Some(8));
        assert!(!cache.absent_at(&p("/f"), sent));
        cache.own_change(&p("/g"), false);
        assert_eq!(cache.put_at(p("/g"), record(1), sent), None);
        assert!(cache.latest(&p("/g")).is_none());
    }

    #[test]
    fn a_folder_rename_outdates_answers_for_everything_below_it() {
        let mut cache = MetaCache::new(Duration::from_secs(1));
        let sent = Instant::now();
        cache.put_at(p("/d/x"), record(1), sent);
        cache.own_change(&p("/d"), true);
        assert!(cache.latest(&p("/d/x")).is_none());
        assert_eq!(cache.put_at(p("/d/x"), record(1), sent), None);
        cache.own_change(&p("/e"), false);
        assert_eq!(version(cache.put_at(p("/e/y"), record(1), sent)), Some(1));
    }

    fn forgotten(path: &str) -> (FsPath, OwnChange) {
        let long_ago = Instant::now() - OWN_CHANGE_MEMORY - Duration::from_secs(1);
        (
            p(path),
            OwnChange {
                at: long_ago,
                subtree: false,
            },
        )
    }

    #[test]
    fn forgotten_own_changes_are_not_scanned_on_every_change() {
        let mut cache = MetaCache::new(Duration::from_secs(1));
        cache
            .own_changes
            .extend((0..2 * OWN_CHANGES_PRUNE_AT).map(|i| forgotten(&format!("/old{i}"))));
        cache.own_change(&p("/a"), false);
        assert_eq!(cache.own_changes.len(), 1, "the first change prunes");

        let live = cache.own_changes[&p("/a")];
        cache
            .own_changes
            .extend((0..OWN_CHANGES_PRUNE_AT).map(|i| (p(&format!("/live{i}")), live)));
        cache
            .own_changes
            .extend((0..5).map(|i| forgotten(&format!("/late{i}"))));
        let before = cache.own_changes.len();
        cache.own_change(&p("/b"), false);
        assert_eq!(
            cache.own_changes.len(),
            before + 1,
            "no second scan within the interval"
        );
    }
}
