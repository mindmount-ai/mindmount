use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use mindmount_proto::ids::NodeId;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};

use crate::feed::line_rule::Held;
use crate::feed::{Feed, RecordFacts, Validity};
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
/// has. A found entry stored for a path drops older kept absences of the folders above it,
/// as the server had them when it had the entry.
///
/// A folder's record is kept for its attributes only through this mount's changes below it
/// (spec "A folder's attributes survive this mount's changes below it"): only `getattr`
/// reads it (`fresh_folder_attrs`), since this mount's own changes never make a folder stop
/// being one in its view. Every other reader sees no record, as the folder may have vanished
/// or appeared on the server.
///
/// Whether a record is still valid is the feed's trust check (`Feed::validity`): within
/// `metadata_freshness` of its request, or longer while the folder that holds it is
/// subscribed and the feed keeps it (spec "5. The mount", "One trust check").
pub struct MetaCache {
    records: HashMap<FsPath, Record>,
    /// How many of `records` are absences: `drop_absences_above` walks nothing while none is
    /// held. Kept by `insert_record`, `remove_record` and `prune`, the only writers.
    absences: usize,
    own_changes: OwnChangeLog,
    freshness: Duration,
    root: FsPath,
    prune_schedule: PruneSchedule,
    feed: Arc<Feed>,
    /// When this mount last saw a folder's names change: an entry appeared, vanished or
    /// became another entry (`insert_record`). The NFS backend's folder time (spec "What the
    /// client caches"). Never pruned: one time per folder that changed. `None` when nothing
    /// reads it (the FUSE backend).
    names_changed: Option<HashMap<FsPath, SystemTime>>,
}

/// A server answer and when its request was *sent*: the time an answer is compared by.
struct Record {
    answer: Answer,
    asked_at: Instant,
    /// A feed line covering the path arrived while its request was in flight: it may hold the
    /// state from before that line's change, so only the freshness window keeps it valid.
    raced: bool,
}

/// What the server answered about a path.
enum Answer {
    Found(EntryMeta),
    /// `404`: the server has nothing at the path.
    Absent,
    /// A folder's record from before this mount changed something below it: its attributes
    /// still hold, whether it is still on the server does not.
    FolderAttributes(EntryMeta),
}

impl Record {
    /// The entry this record shows to `fresh` and `latest`; `None` for an absence or a
    /// record kept for attributes only.
    fn found(&self) -> Option<&EntryMeta> {
        match &self.answer {
            Answer::Found(meta) => Some(meta),
            Answer::Absent | Answer::FolderAttributes(_) => None,
        }
    }

    /// Whether this is an answer about the path's existence; a record kept for attributes
    /// only is not, and gives way to any answer sent after the change that made it.
    fn is_answer(&self) -> bool {
        !matches!(self.answer, Answer::FolderAttributes(_))
    }

    fn is_absence(&self) -> bool {
        matches!(self.answer, Answer::Absent)
    }

    /// The entry this record says is at its path, as a name in its folder: its kind and node.
    /// `None` for an absence.
    fn identity(&self) -> Option<(NodeKind, Option<NodeId>)> {
        match &self.answer {
            Answer::Found(meta) | Answer::FolderAttributes(meta) => Some((meta.kind, meta.node_id)),
            Answer::Absent => None,
        }
    }

    fn facts(&self) -> RecordFacts {
        let is_link = match &self.answer {
            Answer::Found(meta) | Answer::FolderAttributes(meta) => meta.link_target.is_some(),
            Answer::Absent => false,
        };
        RecordFacts {
            sent_at: self.asked_at,
            is_link,
            raced: self.raced,
        }
    }
}

/// A valid record that answers whether its path exists.
pub enum Cached<'a> {
    Found(&'a EntryMeta),
    Absent,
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
    /// A cache with a feed of its own that never connects: records follow `freshness` only.
    #[cfg(test)]
    pub fn new(freshness: Duration, root: FsPath) -> Self {
        Self::with_feed(root, Arc::new(Feed::new(freshness)), true)
    }

    /// `note_names_changes`: whether `names_changed_at` is kept (`MountConfig::note_folder_changes`).
    pub fn with_feed(root: FsPath, feed: Arc<Feed>, note_names_changes: bool) -> Self {
        let freshness = feed.freshness();
        Self {
            records: HashMap::new(),
            absences: 0,
            // A subtree read is as fresh as the metadata it answers with.
            own_changes: OwnChangeLog::new(freshness),
            freshness,
            root,
            prune_schedule: PruneSchedule::new(),
            feed,
            names_changed: note_names_changes.then(HashMap::new),
        }
    }

    /// How long a record is kept: no answer still in flight and no record a running listing
    /// just stored is dropped, whichever of the answer window and the freshness window is
    /// longer.
    fn record_retention(&self) -> Duration {
        ANSWER_WINDOW.max(self.freshness)
    }

    /// Drops records older than the retention (never the mount root's, nor those in a
    /// subscribed folder, which the feed may keep valid), when the schedule says it is due.
    fn prune(&mut self, now: Instant) {
        if !self.prune_schedule.is_due(self.records.len(), now) {
            return;
        }
        if let Some(oldest_kept) = now.checked_sub(self.record_retention()) {
            let root = &self.root;
            let absences = &mut self.absences;
            let feed = self.feed.state();
            let subscribed = |path: &FsPath| {
                path.parent()
                    .is_some_and(|folder| feed.folder(&folder).is_some())
            };
            self.records.retain(|path, record| {
                let keep = path == root || record.asked_at >= oldest_kept || subscribed(path);
                if !keep && record.is_absence() {
                    *absences -= 1;
                }
                keep
            });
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
            self.insert_record(
                path.clone(),
                Record {
                    answer: Answer::Found(meta.into_inner()),
                    asked_at: sent_at,
                    raced: false,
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
            raced: false,
        };
        self.insert_record(path.clone(), absence);
        self.prune(sent_at);
        true
    }

    /// `put_at` for a request a feed line raced (`raced`): the answer, if it is stored, stays
    /// valid only within the freshness window.
    pub fn put_answer(
        &mut self,
        path: FsPath,
        meta: Fresh<EntryMeta>,
        sent_at: Instant,
        raced: bool,
    ) -> Option<EntryMeta> {
        let winner = self.put_at(path.clone(), meta, sent_at);
        if raced {
            self.mark_raced(&path, sent_at);
        }
        winner
    }

    /// `absent_at` for a request a feed line raced (`raced`), as `put_answer`.
    pub fn absent_answer(&mut self, path: &FsPath, sent_at: Instant, raced: bool) -> bool {
        let stands = self.absent_at(path, sent_at);
        if stands && raced {
            self.mark_raced(path, sent_at);
        }
        stands
    }

    /// The record at `path`, if it is the answer to the request sent at `sent_at`, is raced.
    fn mark_raced(&mut self, path: &FsPath, sent_at: Instant) {
        if let Some(record) = self.records.get_mut(path)
            && record.asked_at == sent_at
        {
            record.raced = true;
        }
    }

    /// What a feed line for `path` finds held here, for the line rule. `None`: this mount
    /// changed the path, or a folder above it, within the answer window and holds no answer
    /// about it, so a line built before that change could undo it (an own delete, then a line
    /// with the entry it removed): the line must only drop.
    pub fn held_for_line(&self, path: &FsPath, now: Instant) -> Option<Held> {
        match self.records.get(path).map(|record| &record.answer) {
            Some(Answer::Found(meta)) => return Some(Held::entry(meta)),
            Some(Answer::Absent) => return Some(Held::Absent),
            Some(Answer::FolderAttributes(_)) => return None,
            None => {}
        }
        let window_start = now.checked_sub(ANSWER_WINDOW);
        let changed_here =
            window_start.is_none_or(|start| self.own_changes.changed_since(path, start));
        (!changed_here).then_some(Held::Nothing)
    }

    /// A feed `entry` line applied at `now`: the record of `path`, as of its arrival.
    pub fn put_line(&mut self, path: FsPath, meta: EntryMeta, now: Instant) {
        self.drop_absences_above(&path, now);
        let record = Record {
            answer: Answer::Found(meta),
            asked_at: now,
            raced: false,
        };
        self.insert_record(path, record);
        self.prune(now);
    }

    /// A feed `gone` line applied at `now`: `path` is kept as absent, and nothing below it is
    /// held any more.
    pub fn absent_line(&mut self, path: &FsPath, now: Instant) {
        self.drop_below(path);
        let record = Record {
            answer: Answer::Absent,
            asked_at: now,
            raced: false,
        };
        self.insert_record(path.clone(), record);
        self.prune(now);
    }

    /// Drops every record strictly below `path`.
    pub fn drop_below(&mut self, path: &FsPath) {
        let absences = &mut self.absences;
        self.records.retain(|record_path, record| {
            let keep = record_path == path || !record_path.is_same_or_descendant_of(path);
            if !keep && record.is_absence() {
                *absences -= 1;
            }
            keep
        });
    }

    /// Drops the record at `path` and every record below it.
    pub fn drop_at_and_below(&mut self, path: &FsPath) {
        self.drop_below(path);
        self.remove_record(path);
    }

    /// Whether any answer about `path` is held, valid or not.
    pub fn has_answer(&self, path: &FsPath) -> bool {
        self.records.get(path).is_some_and(Record::is_answer)
    }

    /// This mount changed `path` on the server at `at`, within `scope`: those records go,
    /// and answers to requests sent before `at` are dropped.
    pub fn own_change(&mut self, path: &FsPath, scope: Scope, at: Instant) {
        match scope {
            Scope::Path => self.remove_record(path),
            Scope::Subtree => {
                let absences = &mut self.absences;
                self.records.retain(|record_path, record| {
                    let keep = !record_path.is_same_or_descendant_of(path);
                    if !keep && record.is_absence() {
                        *absences -= 1;
                    }
                    keep
                });
            }
        }
        self.own_changes.note(path, scope, at);
    }

    /// Implicit folders above `path` may vanish or appear with its change at `at`: their
    /// records stop answering whether they exist (a folder's is kept for its attributes
    /// only, with its own time), and answers about them sent before `at` are dropped.
    pub fn own_change_above(&mut self, path: &FsPath, at: Instant) {
        for ancestor in path.ancestors() {
            let Some(record) = self.records.get_mut(&ancestor) else {
                continue;
            };
            if let Answer::Found(meta) = &record.answer {
                if meta.kind != NodeKind::Dir {
                    self.remove_record(&ancestor);
                    continue;
                }
                let Answer::Found(meta) = std::mem::replace(&mut record.answer, Answer::Absent)
                else {
                    unreachable!("matched above");
                };
                record.answer = Answer::FolderAttributes(meta);
            } else if record.is_absence() {
                self.remove_record(&ancestor);
            }
        }
        self.own_changes.note_folders_above(path, at);
    }

    /// The record of this mount's own change at `at`, from the server's answer to it.
    pub fn put_own(&mut self, path: FsPath, meta: Fresh<EntryMeta>, at: Instant) {
        self.own_change(&path, Scope::Path, at);
        let record = Record {
            answer: Answer::Found(meta.into_inner()),
            asked_at: at,
            raced: false,
        };
        self.drop_absences_above(&path, at);
        self.insert_record(path, record);
        self.prune(at);
    }

    /// The server had `path` at `found_at`, so it had every folder above it: an absence of
    /// one asked for before then is wrong (`mkdir`'s free-name check, then a file saved or
    /// found inside). One asked for later stands: the folder vanished since.
    fn drop_absences_above(&mut self, path: &FsPath, found_at: Instant) {
        if self.absences == 0 {
            return;
        }
        for folder in path.ancestors() {
            let older_absence = self
                .records
                .get(&folder)
                .is_some_and(|record| record.is_absence() && record.asked_at <= found_at);
            if older_absence {
                self.remove_record(&folder);
            }
        }
    }

    /// The only writer of `records` besides `remove_record` and `prune`. A record whose entry
    /// differs from the one held (or appears where none was held) changes its folder's names;
    /// an absence where nothing was held changes nothing anyone was told.
    fn insert_record(&mut self, path: FsPath, record: Record) {
        if self.names_changed.is_some()
            && self.records.get(&path).and_then(Record::identity) != record.identity()
            && let Some(folder) = path.parent()
        {
            self.note_names_changed(folder);
        }
        self.absences += usize::from(record.is_absence());
        if let Some(replaced) = self.records.insert(path, record) {
            self.absences -= usize::from(replaced.is_absence());
        }
    }

    fn remove_record(&mut self, path: &FsPath) {
        if let Some(removed) = self.records.remove(path) {
            self.absences -= usize::from(removed.is_absence());
        }
    }

    /// `folder`'s names may have changed now, in a way no record shows (a feed line whose
    /// change the mount could not apply, or a relist).
    pub fn note_names_changed(&mut self, folder: FsPath) {
        if let Some(names_changed) = &mut self.names_changed {
            names_changed.insert(folder, SystemTime::now());
        }
    }

    /// When this mount last saw `folder`'s names change (`insert_record`).
    pub fn names_changed_at(&self, folder: &FsPath) -> Option<SystemTime> {
        self.names_changed.as_ref()?.get(folder).copied()
    }

    pub(crate) fn own_changes(&self) -> &OwnChangeLog {
        &self.own_changes
    }

    /// A valid record.
    pub fn fresh(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.fresh_record(path).and_then(Record::found)
    }

    /// The server answered `404` for `path` and the answer is valid: the time that absence
    /// has left, so a kernel cache of it never outlives it. One the feed keeps valid has the
    /// feed's trust left: if no cursor renews it, the feed may have stopped.
    pub fn fresh_absent(&self, path: &FsPath) -> Option<Duration> {
        let (record, validity) = self.valid_record(path)?;
        if !record.is_absence() {
            return None;
        }
        Some(match validity {
            Validity::Feed { left } => left,
            Validity::Recent | Validity::Invalid => {
                self.freshness.saturating_sub(record.asked_at.elapsed())
            }
        })
    }

    /// A valid record that says whether `path` exists, and why it is valid.
    pub fn cached(&self, path: &FsPath) -> Option<(Cached<'_>, Validity)> {
        let (record, validity) = self.valid_record(path)?;
        let cached = match &record.answer {
            Answer::Found(meta) => Cached::Found(meta),
            Answer::Absent => Cached::Absent,
            Answer::FolderAttributes(_) => return None,
        };
        Some((cached, validity))
    }

    fn fresh_record(&self, path: &FsPath) -> Option<&Record> {
        self.valid_record(path).map(|(record, _)| record)
    }

    fn valid_record(&self, path: &FsPath) -> Option<(&Record, Validity)> {
        let record = self.records.get(path)?;
        let folder = path.parent();
        let validity = self
            .feed
            .validity(&record.facts(), folder.as_ref(), Instant::now());
        validity.is_valid().then_some((record, validity))
    }

    /// A folder record kept for attributes only (`own_change_above`), younger than the
    /// freshness window: what `getattr` answers when there is no fresh record.
    pub fn fresh_folder_attrs(&self, path: &FsPath) -> Option<&EntryMeta> {
        match &self.fresh_record(path)?.answer {
            Answer::FolderAttributes(meta) => Some(meta),
            Answer::Found(_) | Answer::Absent => None,
        }
    }

    /// The last record, however old (`readlink`, log details).
    pub fn latest(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records.get(path).and_then(Record::found)
    }

    /// The record is wrong (the server said so): it goes, and the next use asks again.
    pub fn invalidate(&mut self, path: &FsPath) {
        self.remove_record(path);
    }

    fn is_outdated(&self, path: &FsPath, sent_at: Instant) -> bool {
        let newer_record = self
            .records
            .get(path)
            .is_some_and(|record| record.is_answer() && record.asked_at > sent_at);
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
    fn names_change_when_an_entry_appears_or_vanishes_not_when_it_is_updated() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let folder = FsPath::root();
        cache.absent_at(&p("/f"), Instant::now());
        assert_eq!(
            cache.names_changed_at(&folder),
            None,
            "nothing held was absent"
        );

        cache.put_at(p("/f"), record(Version::new(1)), Instant::now());
        let appeared = cache.names_changed_at(&folder).expect("the entry appeared");
        cache.put_at(p("/f"), record(Version::new(2)), Instant::now());
        assert_eq!(
            cache.names_changed_at(&folder),
            Some(appeared),
            "the same entry"
        );

        cache.absent_at(&p("/f"), Instant::now());
        assert!(
            cache.names_changed_at(&folder) > Some(appeared),
            "the entry vanished"
        );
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
        assert!(cache.fresh_absent(&p("/f")).is_some());
        assert!(cache.fresh_absent(&p("/g")).is_none());
        std::thread::sleep(freshness + Duration::from_millis(10));
        assert!(cache.fresh_absent(&p("/f")).is_none());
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
        assert!(cache.fresh_absent(&p("/f")).is_some());
    }

    #[test]
    fn an_older_absence_never_replaces_a_newer_answer() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let earlier = Instant::now();
        let later = earlier + Duration::from_millis(10);
        cache.put_at(p("/f"), record(Version::new(1)), later);
        assert!(!cache.absent_at(&p("/f"), earlier));
        assert!(cache.fresh_absent(&p("/f")).is_none());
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
        assert!(cache.fresh_absent(&p("/f")).is_none());
    }

    #[test]
    fn own_change_above_drops_absences_of_the_folders_above() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.absent_at(&p("/a"), sent);
        cache.absent_at(&p("/a/b"), sent);
        cache.absent_at(&p("/a/c"), sent);
        cache.own_change_above(&p("/a/b/f"), Instant::now());
        assert!(cache.fresh_absent(&p("/a")).is_none());
        assert!(cache.fresh_absent(&p("/a/b")).is_none());
        assert!(
            cache.fresh_absent(&p("/a/c")).is_some(),
            "not above the change"
        );
    }

    #[test]
    fn a_subtree_change_drops_absences_below() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let sent = Instant::now();
        cache.absent_at(&p("/d/x"), sent);
        cache.absent_at(&p("/e/x"), sent);
        cache.own_change(&p("/d"), Scope::Subtree, Instant::now());
        assert!(cache.fresh_absent(&p("/d/x")).is_none());
        assert!(cache.fresh_absent(&p("/e/x")).is_some());
    }

    #[test]
    fn invalidate_drops_an_absence() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.absent_at(&p("/f"), Instant::now());
        cache.invalidate(&p("/f"));
        assert!(cache.fresh_absent(&p("/f")).is_none());
    }

    #[test]
    fn put_own_replaces_an_absence() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.absent_at(&p("/f"), Instant::now());
        cache.put_own(p("/f"), record(Version::new(2)), Instant::now());
        assert!(cache.fresh_absent(&p("/f")).is_none());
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
            cache.fresh_absent(&p("/a")).is_none(),
            "asked before the entry below"
        );
        assert!(
            cache.fresh_absent(&p("/a/b")).is_some(),
            "asked after: it vanished since"
        );
        cache.put_own(
            p("/a/b/g"),
            record(Version::new(1)),
            later + Duration::from_millis(5),
        );
        assert!(cache.fresh_absent(&p("/a/b")).is_none());
    }

    fn file(version: Version) -> Fresh<EntryMeta> {
        let mut meta = EntryMeta::implicit_dir(p("/f"), true);
        meta.kind = NodeKind::File;
        meta.implicit = false;
        meta.version = Some(version);
        Fresh::assumed(meta)
    }

    #[test]
    fn own_change_above_keeps_folder_records_for_attributes_only() {
        let freshness = Duration::from_millis(50);
        let mut cache = MetaCache::new(freshness, FsPath::root());
        cache.put_at(p("/a"), record(Version::new(1)), Instant::now());
        cache.put_at(p("/a/b"), record(Version::new(2)), Instant::now());
        cache.put_at(p("/a/b/f"), file(Version::new(3)), Instant::now());
        cache.own_change_above(&p("/a/b/f"), Instant::now());
        for path in [p("/a"), p("/a/b")] {
            assert!(cache.fresh(&path).is_none(), "{path:?}");
            assert!(cache.latest(&path).is_none(), "{path:?}");
            assert!(cache.fresh_absent(&path).is_none(), "{path:?}");
        }
        assert_eq!(
            version(cache.fresh_folder_attrs(&p("/a/b")).cloned()),
            Some(Version::new(2))
        );
        assert!(cache.fresh_folder_attrs(&p("/a")).is_some());
        assert!(
            cache.fresh_folder_attrs(&p("/a/b/f")).is_none(),
            "not above the change"
        );
        std::thread::sleep(freshness + Duration::from_millis(10));
        assert!(cache.fresh_folder_attrs(&p("/a/b")).is_none());
    }

    #[test]
    fn only_a_folder_record_is_kept_for_attributes() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.put_at(p("/a"), file(Version::new(1)), Instant::now());
        cache.own_change_above(&p("/a/f"), Instant::now());
        assert!(cache.fresh_folder_attrs(&p("/a")).is_none());
        assert!(cache.latest(&p("/a")).is_none());
    }

    #[test]
    fn a_fresh_record_is_not_one_kept_for_attributes() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        cache.put_at(p("/a"), record(Version::new(1)), Instant::now());
        assert!(cache.fresh_folder_attrs(&p("/a")).is_none());
    }

    #[test]
    fn a_change_of_the_folder_itself_drops_it() {
        for scope in [Scope::Path, Scope::Subtree] {
            let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
            cache.put_at(p("/a"), record(Version::new(1)), Instant::now());
            cache.own_change_above(&p("/a/f"), Instant::now());
            cache.own_change(&p("/a"), scope, Instant::now());
            assert!(cache.fresh_folder_attrs(&p("/a")).is_none(), "{scope:?}");
        }
    }

    #[test]
    fn a_newer_answer_replaces_an_attributes_only_record() {
        let mut cache = MetaCache::new(Duration::from_secs(1), FsPath::root());
        let before = Instant::now();
        cache.put_at(p("/a"), record(Version::new(1)), before);
        let change = before + Duration::from_millis(10);
        cache.own_change_above(&p("/a/f"), change);
        assert_eq!(
            cache.put_at(
                p("/a"),
                record(Version::new(2)),
                before + Duration::from_millis(5)
            ),
            None,
            "sent before the change: outdated"
        );
        assert!(cache.fresh_folder_attrs(&p("/a")).is_some());
        assert_eq!(
            version(cache.put_at(
                p("/a"),
                record(Version::new(3)),
                change + Duration::from_millis(5)
            )),
            Some(Version::new(3))
        );
        assert!(cache.fresh_folder_attrs(&p("/a")).is_none());
        assert_eq!(
            version(cache.fresh(&p("/a")).cloned()),
            Some(Version::new(3))
        );
        cache.own_change_above(&p("/a/g"), change + Duration::from_millis(20));
        assert!(
            cache.absent_at(&p("/a"), change + Duration::from_millis(25)),
            "a 404 sent after the change stands"
        );
        assert!(cache.fresh_folder_attrs(&p("/a")).is_none());
    }
}
