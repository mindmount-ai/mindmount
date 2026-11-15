use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;

use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::{BATCH_MAX_BYTES, BATCH_MAX_ITEMS};
use uuid::Uuid;

use crate::attr::Ino;

/// What the server must find at the path for the entry to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Condition {
    None,
    IfMatch(ETag),
    /// An exclusive create: the path must not exist.
    MustNotExist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// Save the buffer of this inode.
    Put { ino: Ino },
    /// Delete the file at the path; `ino` is the unlinked inode a failure is kept on.
    Delete { ino: Option<Ino> },
}

impl Entry {
    pub fn is_delete(&self) -> bool {
        matches!(self.kind, EntryKind::Delete { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub path: FsPath,
    pub kind: EntryKind,
    pub condition: Condition,
    /// A put of a file that is not on the server yet.
    pub first_save: bool,
    /// Sent with the item so a lost answer can be replayed (spec "Keys and lost answers").
    pub key: Uuid,
    /// Size of the put body; 0 for a delete.
    pub body_len: u64,
    /// An attempt for this path went out and its answer was lost (spec "Keys and lost
    /// answers"): the server may hold what it asked for, so a first save is no longer one
    /// that "never reached the server".
    pub sent: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pushed {
    Queued,
    /// A put of a first save met its delete: the file never existed on the server, so
    /// neither is queued any more.
    Dropped,
    /// A delete met a put sent once already (its answer lost): the put's outcome decides
    /// the delete's base, so nothing was queued; the caller sends the queue and waits first.
    MustWait,
}

/// How a delete sent once (its answer lost) ended, for the put waiting behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeleteEnd {
    /// Applied (or the file was already gone): nothing is at the path.
    Done,
    /// Not applied: the file it was conditional on is still the base.
    Failed(Condition),
}

/// The entries waiting for the sender, at most one per path, in the order they were queued.
///
/// Why one per path: the server refuses a batch that names a path twice or nests paths, and a
/// later entry for a path supersedes the earlier one anyway.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    next_seq: u64,
    entries: BTreeMap<u64, Entry>,
    by_path: HashMap<FsPath, u64>,
    body_bytes: u64,
    /// Body bytes of the puts in `waiting`: counted against the byte cap like queued ones.
    waiting_bytes: u64,
    /// Queued deletes: lookups check for hides only while there are some.
    delete_count: usize,
    /// Puts that met a delete sent once already (its answer lost), with their order numbers:
    /// the server may have applied that delete, so neither its base nor "must not exist"
    /// is known until its replay is answered (`delete_ended`). Not sendable until then. A
    /// delete pushed during the replay merges into the put waiting there.
    waiting: HashMap<FsPath, (u64, Entry)>,
}

impl Queue {
    /// Queues `entry`, merging it into the queued entry for the same path (spec "Merging
    /// entries"). The merged entry keeps the first entry's condition and first-save flag,
    /// because the first is what the server has to be asked for; it stays where the first
    /// stood in the order.
    ///
    /// Keys: when the operation stays the same (put then put) the merged entry keeps the
    /// first key. A lost answer puts entries back in the queue with their keys, and the server
    /// may have recorded that key; the same key for the same operation on the same path
    /// replays safely. When the operation changes (delete then put, put then delete) the merged
    /// entry takes the new entry's key: the server may have recorded the first key for the
    /// other operation, and a key recorded for a delete cannot be reused for a put.
    ///
    /// An entry sent once already (its answer lost) never takes in an entry of the other
    /// operation: its outcome is not known, so neither is the base the new one needs. A put
    /// waits behind such a delete; a delete meeting such a put is refused (`MustWait`).
    pub fn push(&mut self, entry: Entry) -> Pushed {
        if self.waiting.contains_key(&entry.path) {
            // While the delete is being sent again nothing is queued for the path: any entry
            // merges into the one waiting (a delete too: a put plus a delete is a delete on
            // the put's base, which is that delete's answer).
            if !entry.is_delete() || !self.by_path.contains_key(&entry.path) {
                self.wait_behind_delete(entry);
                return Pushed::Queued;
            }
            // The delete is still queued: a new delete merges into it below, and supersedes
            // the put waiting there (whatever the queued delete's answer, that put plus this
            // delete leaves the queued delete's outcome).
            self.take_waiting(&entry.path);
        }
        let Some(&seq) = self.by_path.get(&entry.path) else {
            self.insert_new(entry);
            return Pushed::Queued;
        };
        let queued = &self.entries[&seq];
        let same_operation =
            std::mem::discriminant(&queued.kind) == std::mem::discriminant(&entry.kind);
        if queued.sent && !same_operation {
            if queued.is_delete() {
                self.wait_behind_delete(entry);
                return Pushed::Queued;
            }
            return Pushed::MustWait;
        }
        // Only a put that never went out is known not to be on the server.
        if queued.first_save && !queued.sent && entry.is_delete() {
            self.remove(seq);
            return Pushed::Dropped;
        }
        let merged = Entry {
            condition: queued.condition.clone(),
            first_save: queued.first_save,
            sent: queued.sent,
            key: if same_operation {
                queued.key
            } else {
                entry.key
            },
            ..entry
        };
        self.body_bytes = self.body_bytes - queued.body_len + merged.body_len;
        self.delete_count = self.delete_count - is_delete(queued) + is_delete(&merged);
        self.entries.insert(seq, merged);
        Pushed::Queued
    }

    /// A put meeting a delete sent once: it takes an order number now (waiters wait for it)
    /// and merges into an entry already waiting there: the newer buffer (or a delete, during
    /// the resend), the first key while the operation stays (never sent, so a new operation
    /// may take the new key).
    fn wait_behind_delete(&mut self, entry: Entry) {
        if let Some((_, waiting)) = self.waiting.get_mut(&entry.path) {
            if std::mem::discriminant(&waiting.kind) != std::mem::discriminant(&entry.kind) {
                waiting.key = entry.key;
            }
            self.waiting_bytes = self.waiting_bytes - waiting.body_len + entry.body_len;
            waiting.body_len = entry.body_len;
            waiting.kind = entry.kind;
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.waiting_bytes += entry.body_len;
        self.waiting.insert(entry.path.clone(), (seq, entry));
    }

    fn take_waiting(&mut self, path: &FsPath) -> Option<(u64, Entry)> {
        let taken = self.waiting.remove(path)?;
        self.waiting_bytes -= taken.1.body_len;
        Some(taken)
    }

    /// The delete of `path` sent once has its answer (spec "Merging entries", the in-flight
    /// rule): a put waiting behind it joins the queue at its own place, must not exist when
    /// the delete was applied, and takes the delete's base when it was not. A delete waiting
    /// there (a put, then a delete, during the resend) merges as put + delete: after an
    /// applied delete that put was a first save never sent, so neither is left; else it is
    /// a delete on the failed delete's base.
    pub fn delete_ended(&mut self, path: &FsPath, end: DeleteEnd) {
        let Some((seq, mut waiting)) = self.take_waiting(path) else {
            return;
        };
        debug_assert!(
            !self.by_path.contains_key(path),
            "an entry for the path waited behind the delete"
        );
        (waiting.condition, waiting.first_save) = match end {
            DeleteEnd::Done if waiting.is_delete() => return,
            DeleteEnd::Done => (Condition::MustNotExist, true),
            DeleteEnd::Failed(condition) => (condition, false),
        };
        waiting.sent = false;
        self.body_bytes += waiting.body_len;
        self.delete_count += is_delete(&waiting);
        self.by_path.insert(path.clone(), seq);
        self.entries.insert(seq, waiting);
    }

    /// An entry sent once already (its answer lost) is queued at or below `path`.
    pub fn sent_at_or_below(&self, path: &FsPath) -> bool {
        self.entries
            .values()
            .any(|entry| entry.sent && entry.path.is_same_or_descendant_of(path))
    }

    /// A full batch is waiting: the sender need not wait out its window, and a save that
    /// would add an entry or bytes waits for room (spec "Back-pressure").
    pub fn is_full(&self) -> bool {
        self.entries.len() >= BATCH_MAX_ITEMS
            || self.body_bytes + self.waiting_bytes >= BATCH_MAX_BYTES as u64
    }

    /// Removes and returns the next batch, in queue order. It ends before an entry whose
    /// path is at, above or below a path already taken (that entry starts the next batch),
    /// because the server refuses a nested batch, and before an entry that would pass a cap.
    /// A first entry is always taken, so a single large entry cannot block the queue. Each
    /// entry comes with its order number, for `put_back`.
    pub fn take_batch(&mut self) -> Vec<(u64, Entry)> {
        let mut taken: Vec<(u64, Entry)> = Vec::new();
        let mut taken_paths: BTreeSet<&str> = BTreeSet::new();
        let mut bytes = 0u64;
        for (&seq, entry) in &self.entries {
            let nested = nests_with_any(&taken_paths, &entry.path);
            let over_caps = !taken.is_empty()
                && (taken.len() >= BATCH_MAX_ITEMS
                    || bytes + entry.body_len > BATCH_MAX_BYTES as u64);
            if nested || over_caps {
                break;
            }
            bytes += entry.body_len;
            taken_paths.insert(entry.path.as_str());
            taken.push((seq, entry.clone()));
        }
        for (seq, _) in &taken {
            self.remove(*seq);
        }
        taken
    }

    /// Puts an entry taken by `take_batch` back at its order number `seq`, ahead of every
    /// entry queued since (spec "Keys and lost answers": it keeps its key and its place). An
    /// entry queued for its path meanwhile merges into it as `push` merges a newer entry.
    pub fn put_back(&mut self, seq: u64, mut entry: Entry) {
        entry.sent = true;
        self.restore(seq, entry);
    }

    /// Puts an entry taken by `take_batch` back at its order number `seq`, as it was: it never
    /// went out (the batch was cut at a cap after the copy), so it keeps its key and stays as
    /// sent or unsent as it was taken. An entry queued meanwhile merges into it.
    pub fn put_back_unsent(&mut self, seq: u64, entry: Entry) {
        self.restore(seq, entry);
    }

    fn restore(&mut self, seq: u64, entry: Entry) {
        debug_assert!(seq < self.next_seq, "only a taken entry goes back");
        let newer = self.by_path.get(&entry.path).copied();
        let newer = newer.map(|newer| self.remove(newer));
        self.body_bytes += entry.body_len;
        self.delete_count += is_delete(&entry);
        self.by_path.insert(entry.path.clone(), seq);
        self.entries.insert(seq, entry);
        if let Some(newer) = newer {
            // A delete queued meanwhile cannot meet a put sent once (`unlink` sends the queue
            // and waits first), so this merges or waits.
            let pushed = self.push(newer);
            debug_assert_ne!(pushed, Pushed::MustWait);
        }
    }

    /// A save of `body_len` bytes for `path` would add an entry, or bytes, to a full queue:
    /// it waits for room (spec "Back-pressure"). One merging into a queued entry at most as
    /// large adds nothing. Bytes count too because a queued file with no handle left holds
    /// its content in memory (spec "Holding the file"): files growing in their queued
    /// entries must not take that memory past the byte cap.
    pub fn is_full_for(&self, path: &FsPath, body_len: u64) -> bool {
        let queued = self.queued_or_waiting(path);
        self.is_full() && queued.is_none_or(|queued| body_len > queued.body_len)
    }

    /// A put for `path` is queued (or waiting) with a body smaller than `size`: the file grew
    /// after it was queued, and the queue does not count those bytes yet.
    pub fn queued_smaller_than(&self, path: &FsPath, size: u64) -> bool {
        self.queued_or_waiting(path)
            .is_some_and(|queued| !queued.is_delete() && queued.body_len < size)
    }

    /// The entry queued for `path`, or the one waiting there, saves on top of a server
    /// version (`If-Match`): the close that queued it waits for its answer (spec "When
    /// uploads happen").
    pub fn carries_if_match(&self, path: &FsPath) -> bool {
        self.queued_or_waiting(path)
            .is_some_and(|entry| matches!(entry.condition, Condition::IfMatch(_)))
    }

    /// A queued delete hides its path from lookups until its result is applied.
    pub fn hides(&self, path: &FsPath) -> bool {
        self.entry_for(path).is_some_and(Entry::is_delete)
    }

    pub fn len(&self) -> usize {
        self.entries.len() + self.waiting.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.waiting.is_empty()
    }

    /// The order number the next new entry gets: every entry queued so far has a lower one.
    /// A merged entry keeps its first number.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// The order number of the oldest entry still queued.
    pub fn first_seq(&self) -> Option<u64> {
        let waiting = self.waiting.values().map(|(seq, _)| *seq).min();
        let queued = self.entries.keys().next().copied();
        queued.into_iter().chain(waiting).min()
    }

    /// The put half of the in-flight rule (spec "Merging entries"): a put queued while the
    /// path's previous save was in flight replaces the version that save produced.
    pub fn rebase_put(&mut self, path: &FsPath, etag: ETag) {
        let Some(seq) = self.by_path.get(path) else {
            return;
        };
        let entry = self
            .entries
            .get_mut(seq)
            .expect("by_path names queued entries");
        if let EntryKind::Put { .. } = entry.kind {
            entry.condition = Condition::IfMatch(etag);
            entry.first_save = false;
        }
    }

    /// The delete half of the in-flight rule (spec "Merging entries"): a put queued while
    /// the path's delete was in flight, which succeeded, finds nothing there.
    pub fn after_delete(&mut self, path: &FsPath) {
        let Some(seq) = self.by_path.get(path) else {
            return;
        };
        let entry = self
            .entries
            .get_mut(seq)
            .expect("by_path names queued entries");
        if let EntryKind::Put { .. } = entry.kind {
            entry.condition = Condition::MustNotExist;
            entry.first_save = true;
        }
    }

    pub fn has_deletes(&self) -> bool {
        self.delete_count > 0
    }

    /// The paths of the queued deletes.
    pub fn deletes(&self) -> impl Iterator<Item = &FsPath> {
        self.entries
            .values()
            .filter(|entry| entry.is_delete())
            .map(|entry| &entry.path)
    }

    /// An entry is queued at `path` or below it.
    pub fn holds_at_or_below(&self, path: &FsPath) -> bool {
        self.by_path
            .keys()
            .chain(self.waiting.keys())
            .any(|queued| queued.is_same_or_descendant_of(path))
    }

    pub fn entry_for(&self, path: &FsPath) -> Option<&Entry> {
        self.by_path.get(path).map(|seq| &self.entries[seq])
    }

    /// The entry queued for `path`, else the one waiting there behind a delete sent once.
    fn queued_or_waiting(&self, path: &FsPath) -> Option<&Entry> {
        self.entry_for(path)
            .or_else(|| self.waiting.get(path).map(|(_, waiting)| waiting))
    }

    fn insert_new(&mut self, entry: Entry) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.body_bytes += entry.body_len;
        self.delete_count += is_delete(&entry);
        self.by_path.insert(entry.path.clone(), seq);
        self.entries.insert(seq, entry);
    }

    fn remove(&mut self, seq: u64) -> Entry {
        let entry = self.entries.remove(&seq).expect("seq is queued");
        self.by_path.remove(&entry.path);
        self.body_bytes -= entry.body_len;
        self.delete_count -= is_delete(&entry);
        entry
    }
}

/// How many of `lengths` (body sizes in queue order) one batch carries within the byte cap.
/// The first always goes, as in `Queue::take_batch`, so a single large body cannot block
/// the queue.
pub(crate) fn fitting_byte_cap(lengths: impl IntoIterator<Item = u64>) -> usize {
    let mut bytes = 0u64;
    let mut fitting = 0;
    for len in lengths {
        bytes = bytes.saturating_add(len);
        if fitting > 0 && bytes > BATCH_MAX_BYTES as u64 {
            break;
        }
        fitting += 1;
    }
    fitting
}

fn is_delete(entry: &Entry) -> usize {
    usize::from(entry.is_delete())
}

/// Whether `path` is at, above or below one of `taken`. Looks up each folder above `path`
/// and the first taken path at or after `path`'s child prefix: O(depth + log n), where
/// comparing against every taken path would make a 1,000-entry batch quadratic.
fn nests_with_any(taken: &BTreeSet<&str>, path: &FsPath) -> bool {
    if taken.is_empty() {
        return false;
    }
    if path.is_root() || taken.contains("/") {
        return true;
    }
    let raw = path.as_str();
    // Each `/` after the leading one ends a folder above `path`.
    let at_or_above = raw
        .match_indices('/')
        .skip(1)
        .any(|(end, _)| taken.contains(&raw[..end]))
        || taken.contains(raw);
    if at_or_above {
        return true;
    }
    let prefix = path.child_prefix();
    taken
        .range::<&str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .next()
        .is_some_and(|first| first.starts_with(&prefix))
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    fn etag(raw: &str) -> ETag {
        ETag::from(raw)
    }

    fn put(path: &str, condition: Condition, first_save: bool, body_len: u64) -> Entry {
        Entry {
            path: p(path),
            kind: EntryKind::Put { ino: Ino(7) },
            condition,
            first_save,
            key: Uuid::new_v4(),
            body_len,
            sent: false,
        }
    }

    fn delete(path: &str, base: &str) -> Entry {
        Entry {
            path: p(path),
            kind: EntryKind::Delete { ino: None },
            condition: Condition::IfMatch(etag(base)),
            first_save: false,
            key: Uuid::new_v4(),
            body_len: 0,
            sent: false,
        }
    }

    #[test]
    fn carries_if_match_for_an_edit_and_for_a_put_after_a_queued_delete() {
        let mut q = Queue::default();
        q.push(put("/edit", Condition::IfMatch(etag("\"b\"")), false, 3));
        assert!(q.carries_if_match(&p("/edit")));
        q.push(delete("/a", "\"b\""));
        q.push(put("/a", Condition::MustNotExist, true, 3));
        assert!(
            q.carries_if_match(&p("/a")),
            "the put took the delete's base"
        );
    }

    #[test]
    fn carries_if_match_is_false_for_a_new_file_and_for_no_entry() {
        let mut q = Queue::default();
        q.push(put("/new", Condition::MustNotExist, true, 3));
        assert!(!q.carries_if_match(&p("/new")));
        assert!(!q.carries_if_match(&p("/absent")));
    }

    #[test]
    fn delete_then_put_keeps_the_delete_base() {
        let mut q = Queue::default();
        q.push(delete("/a", "\"b\""));
        let new = put("/a", Condition::MustNotExist, true, 3);
        let new_key = new.key;
        assert_eq!(q.push(new), Pushed::Queued);
        let merged = q.entry_for(&p("/a")).unwrap();
        assert_eq!(merged.kind, EntryKind::Put { ino: Ino(7) });
        assert_eq!(merged.condition, Condition::IfMatch(etag("\"b\"")));
        assert!(!merged.first_save);
        assert_eq!(merged.key, new_key);
        assert_eq!((q.len(), q.hides(&p("/a"))), (1, false));
    }

    #[test]
    fn put_then_delete_keeps_the_put_base() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::IfMatch(etag("\"b\"")), false, 5));
        let new = delete("/a", "\"other\"");
        let new_key = new.key;
        assert_eq!(q.push(new), Pushed::Queued);
        let merged = q.entry_for(&p("/a")).unwrap();
        assert_eq!(merged.kind, EntryKind::Delete { ino: None });
        assert_eq!(merged.condition, Condition::IfMatch(etag("\"b\"")));
        assert_eq!(merged.key, new_key);
        assert_eq!(merged.body_len, 0);
    }

    #[test]
    fn first_save_then_delete_drops_both() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 5));
        assert_eq!(q.push(delete("/a", "\"x\"")), Pushed::Dropped);
        assert_eq!(q.len(), 0);
        assert!(!q.has_deletes());
        assert!(q.entry_for(&p("/a")).is_none());
        assert!(!q.is_full());
    }

    #[test]
    fn must_not_exist_survives_a_later_put() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 1));
        q.push(put("/a", Condition::None, false, 9));
        let merged = q.entry_for(&p("/a")).unwrap();
        assert_eq!(merged.condition, Condition::MustNotExist);
        assert!(merged.first_save);
        assert_eq!(merged.body_len, 9);
    }

    #[test]
    fn put_then_put_keeps_the_first_condition() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::IfMatch(etag("\"b\"")), false, 1));
        q.push(put("/a", Condition::IfMatch(etag("\"c\"")), false, 2));
        let merged = q.entry_for(&p("/a")).unwrap();
        assert_eq!(merged.condition, Condition::IfMatch(etag("\"b\"")));
        assert_eq!(merged.body_len, 2);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn a_merge_keeps_the_key_when_the_operation_stays_and_takes_the_new_one_when_it_changes() {
        let mut q = Queue::default();
        let first = put("/a", Condition::None, false, 1);
        let first_key = first.key;
        q.push(first);
        q.push(put("/a", Condition::None, false, 2));
        assert_eq!(q.entry_for(&p("/a")).unwrap().key, first_key);
        let del = delete("/a", "\"b\"");
        let del_key = del.key;
        q.push(del);
        assert_eq!(q.entry_for(&p("/a")).unwrap().key, del_key);
        q.push(put("/a", Condition::None, false, 2));
        assert_ne!(q.entry_for(&p("/a")).unwrap().key, del_key);
    }

    #[test]
    fn a_merged_entry_keeps_its_place_in_the_order() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::None, false, 1));
        q.push(put("/b", Condition::None, false, 1));
        q.push(put("/a", Condition::None, false, 2));
        let batch = q.take_batch();
        assert_eq!(batch[0].1.path, p("/a"));
        assert_eq!(batch[1].1.path, p("/b"));
    }

    #[test]
    fn a_put_back_entry_goes_first_with_its_key_and_a_newer_one_merges_into_it() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 1));
        q.push(put("/b", Condition::None, false, 1));
        let batch = q.take_batch();
        q.push(put("/c", Condition::None, false, 1));
        q.push(put("/a", Condition::IfMatch(etag("\"x\"")), false, 7));
        for (seq, entry) in batch.iter().cloned() {
            q.put_back(seq, entry);
        }
        assert_eq!(q.len(), 3);
        assert_eq!(q.first_seq(), Some(batch[0].0));
        let again = q.take_batch();
        let paths: Vec<_> = again.iter().map(|(_, e)| e.path.clone()).collect();
        assert_eq!(paths, [p("/a"), p("/b"), p("/c")]);
        let a = &again[0].1;
        assert_eq!(a.key, batch[0].1.key, "the lost answer's key");
        assert_eq!(a.condition, Condition::MustNotExist);
        assert_eq!(a.body_len, 7, "the newer buffer");
    }

    #[test]
    fn a_full_queue_has_room_only_for_a_merge() {
        let mut q = Queue::default();
        for i in 0..BATCH_MAX_ITEMS {
            q.push(put(&format!("/f{i}"), Condition::None, false, 1));
        }
        assert!(q.is_full_for(&p("/new"), 1));
        assert!(!q.is_full_for(&p("/f0"), 1));
    }

    /// A queued file with no handle left holds its content in memory (spec "Holding the
    /// file"), so the byte cap bounds that memory only if a file growing in its queued entry
    /// waits too.
    #[test]
    fn a_queue_full_of_bytes_has_room_only_for_a_merge_that_does_not_grow() {
        let mut q = Queue::default();
        let half = BATCH_MAX_BYTES as u64 / 2;
        q.push(put("/a", Condition::None, false, half));
        q.push(put("/b", Condition::None, false, half));
        assert!(q.is_full());
        assert!(q.is_full_for(&p("/new"), 0));
        assert!(!q.is_full_for(&p("/a"), half), "the same size adds nothing");
        assert!(!q.is_full_for(&p("/a"), 1), "a smaller body adds nothing");
        assert!(
            q.is_full_for(&p("/a"), half + 1),
            "a larger body adds bytes"
        );
    }

    #[test]
    fn a_put_waiting_behind_a_resent_delete_counts_against_the_byte_cap() {
        let mut q = Queue::default();
        let cap = BATCH_MAX_BYTES as u64;
        q.push(delete("/a", "\"b\""));
        let (seq, entry) = q.take_batch().remove(0);
        q.put_back(seq, entry);
        q.push(put("/a", Condition::MustNotExist, true, cap));
        let resend = q.take_batch();
        assert_eq!(
            resend.len(),
            1,
            "the delete's resend; the put waits behind it"
        );
        assert!(q.is_full(), "the waiting put's bytes count");
        assert!(q.is_full_for(&p("/a"), cap + 1));
        assert!(!q.is_full_for(&p("/a"), cap));
        q.push(put("/a", Condition::MustNotExist, true, 1));
        assert!(!q.is_full(), "the merged put's bytes replace the old ones");
        q.delete_ended(&p("/a"), DeleteEnd::Done);
        assert!(!q.is_full());
        assert_eq!(q.take_batch()[0].1.body_len, 1);
        assert!(q.is_empty());
    }

    #[test]
    fn take_batch_stops_before_a_nested_path() {
        let mut q = Queue::default();
        q.push(put("/d/a", Condition::None, false, 1));
        q.push(put("/e", Condition::None, false, 1));
        q.push(delete("/d", "\"x\""));
        q.push(put("/f", Condition::None, false, 1));
        let first: Vec<_> = q.take_batch().into_iter().map(|(_, e)| e.path).collect();
        assert_eq!(first, [p("/d/a"), p("/e")]);
        let second: Vec<_> = q.take_batch().into_iter().map(|(_, e)| e.path).collect();
        assert_eq!(second, [p("/d"), p("/f")]);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn take_batch_stops_before_a_path_below_a_taken_one() {
        let mut q = Queue::default();
        q.push(delete("/d", "\"x\""));
        q.push(put("/d/a", Condition::None, false, 1));
        assert_eq!(q.take_batch().len(), 1);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn take_batch_respects_both_caps() {
        let mut q = Queue::default();
        for i in 0..BATCH_MAX_ITEMS + 5 {
            q.push(put(&format!("/f{i}"), Condition::None, false, 1));
        }
        assert!(q.is_full());
        assert_eq!(q.take_batch().len(), BATCH_MAX_ITEMS);
        assert_eq!(q.len(), 5);
        assert!(!q.is_full());

        let mut q = Queue::default();
        let half = BATCH_MAX_BYTES as u64 / 2;
        q.push(put("/a", Condition::None, false, half));
        q.push(put("/b", Condition::None, false, half));
        q.push(put("/c", Condition::None, false, 1));
        assert!(q.is_full());
        assert_eq!(q.take_batch().len(), 2);
        assert_eq!(q.len(), 1);
        assert!(!q.is_full());
    }

    #[test]
    fn a_single_entry_over_the_byte_cap_is_still_taken() {
        let mut q = Queue::default();
        q.push(put(
            "/big",
            Condition::None,
            false,
            BATCH_MAX_BYTES as u64 + 1,
        ));
        assert_eq!(q.take_batch().len(), 1);
    }

    #[test]
    fn the_byte_cap_ends_a_batch_before_the_body_that_would_pass_it() {
        let cap = BATCH_MAX_BYTES as u64;
        let half = cap / 2;
        assert_eq!(fitting_byte_cap([]), 0);
        assert_eq!(fitting_byte_cap([1, 2, 3]), 3);
        assert_eq!(fitting_byte_cap([half, half]), 2, "exactly the cap");
        assert_eq!(fitting_byte_cap([half, half, 1, 0]), 2);
        assert_eq!(fitting_byte_cap([half, cap, 1]), 1);
        assert_eq!(fitting_byte_cap([cap + 1, 1]), 1, "the first always goes");
    }

    #[test]
    fn an_entry_put_back_unsent_keeps_its_place_and_key_and_stays_unsent() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 1));
        q.push(put("/b", Condition::None, false, 1));
        let batch = q.take_batch();
        q.push(put("/c", Condition::None, false, 1));
        q.push(put("/b", Condition::None, false, 9));
        for (seq, entry) in batch.iter().cloned() {
            q.put_back_unsent(seq, entry);
        }
        assert_eq!(q.first_seq(), Some(batch[0].0));
        assert!(!q.sent_at_or_below(&p("/")), "nothing was sent");
        let again = q.take_batch();
        let paths: Vec<_> = again.iter().map(|(_, e)| e.path.clone()).collect();
        assert_eq!(paths, [p("/a"), p("/b"), p("/c")]);
        assert_eq!(again[0].1.key, batch[0].1.key);
        assert_eq!(again[1].1.key, batch[1].1.key);
        assert_eq!(again[1].1.body_len, 9, "the newer buffer");
        assert!(again.iter().all(|(_, entry)| !entry.sent));
        // Never sent: a delete of the first save drops both.
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 1));
        let (seq, entry) = q.take_batch().remove(0);
        q.put_back_unsent(seq, entry);
        assert_eq!(q.push(delete("/a", "\"x\"")), Pushed::Dropped);
    }

    #[test]
    fn take_batch_tells_a_sibling_with_a_shared_prefix_from_a_child() {
        let mut q = Queue::default();
        q.push(put("/d-x", Condition::None, false, 1));
        q.push(put("/dx", Condition::None, false, 1));
        q.push(put("/d", Condition::None, false, 1));
        q.push(put("/d/a/b", Condition::None, false, 1));
        let first: Vec<_> = q.take_batch().into_iter().map(|(_, e)| e.path).collect();
        assert_eq!(first, [p("/d-x"), p("/dx"), p("/d")]);
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn take_batch_stops_before_the_root_and_after_it() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::None, false, 1));
        q.push(delete("/", "\"x\""));
        assert_eq!(q.take_batch().len(), 1);
        q.push(put("/b", Condition::None, false, 1));
        assert_eq!(q.take_batch().len(), 1, "the root nests with every path");
    }

    #[test]
    fn a_put_queued_during_a_send_takes_that_sends_version() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 1));
        q.push(delete("/b", "\"b\""));
        q.rebase_put(&p("/a"), etag("\"new\""));
        q.rebase_put(&p("/b"), etag("\"new\""));
        let a = q.entry_for(&p("/a")).unwrap();
        assert_eq!(a.condition, Condition::IfMatch(etag("\"new\"")));
        assert!(!a.first_save);
        let b = q.entry_for(&p("/b")).unwrap();
        assert_eq!(
            b.condition,
            Condition::IfMatch(etag("\"b\"")),
            "a delete keeps its base"
        );
    }

    #[test]
    fn order_numbers_track_what_is_still_queued() {
        let mut q = Queue::default();
        assert_eq!((q.next_seq(), q.first_seq()), (0, None));
        q.push(put("/a", Condition::None, false, 1));
        q.push(put("/b", Condition::None, false, 1));
        q.push(put("/a", Condition::None, false, 2));
        assert_eq!((q.next_seq(), q.first_seq()), (2, Some(0)));
        q.take_batch();
        assert_eq!((q.next_seq(), q.first_seq()), (2, None));
    }

    #[test]
    fn a_queued_delete_hides_its_path() {
        let mut q = Queue::default();
        q.push(delete("/a", "\"b\""));
        q.push(put("/c", Condition::None, false, 1));
        assert!(q.hides(&p("/a")));
        assert!(!q.hides(&p("/c")));
        assert!(q.has_deletes());
        q.push(put("/a", Condition::None, false, 1));
        assert!(!q.has_deletes(), "a put merged into the delete");
        assert!(!q.hides(&p("/zzz")));
    }

    /// Review rule: "an unlink of an unsent new file sends nothing" holds only for a put that
    /// never went out. One put back after a lost answer may have created the file, so the
    /// delete is neither dropped nor merged: its base is that put's outcome (`MustWait`).
    #[test]
    fn a_delete_after_a_lost_first_save_waits_for_it() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::MustNotExist, true, 5));
        let (seq, entry) = q.take_batch().remove(0);
        let key = entry.key;
        q.put_back(seq, entry);
        assert_eq!(q.push(delete("/a", "\"x\"")), Pushed::MustWait);
        let kept = q.entry_for(&p("/a")).unwrap();
        assert_eq!((kept.key, kept.sent, kept.is_delete()), (key, true, false));
        assert!(q.sent_at_or_below(&p("/")));
        assert!(!q.sent_at_or_below(&p("/b")));
    }

    /// Review fix: a put meeting a delete sent once waits for the delete's replay, then must
    /// not exist (applied) or takes the delete's base (failed).
    #[test]
    fn a_put_behind_a_sent_delete_waits_for_its_answer() {
        for (end, condition) in [
            (DeleteEnd::Done, Condition::MustNotExist),
            (
                DeleteEnd::Failed(Condition::IfMatch(etag("\"b\""))),
                Condition::IfMatch(etag("\"b\"")),
            ),
        ] {
            let mut q = Queue::default();
            q.push(delete("/a", "\"b\""));
            let (seq, entry) = q.take_batch().remove(0);
            q.put_back(seq, entry);
            assert_eq!(
                q.push(put("/a", Condition::MustNotExist, true, 3)),
                Pushed::Queued
            );
            q.push(put("/a", Condition::None, false, 4));
            assert_eq!(q.len(), 2);
            assert!(q.hides(&p("/a")), "the delete still hides");
            let batch = q.take_batch();
            assert_eq!(batch.len(), 1, "the waiting put is not sendable");
            assert_eq!(q.first_seq(), Some(1), "waiters wait for it");
            q.delete_ended(&p("/a"), end);
            let put = q.entry_for(&p("/a")).unwrap();
            assert_eq!(put.condition, condition);
            assert_eq!(put.body_len, 4, "the newer buffer");
            assert!(!put.is_delete() && !put.sent);
        }
    }

    /// Review fix: a put pushed while the sent delete's resend is in flight (no queued entry
    /// for the path) joins the put already waiting, so one entry results.
    #[test]
    fn a_put_during_the_resend_joins_the_waiting_put() {
        let mut q = Queue::default();
        q.push(delete("/a", "\"b\""));
        let (seq, entry) = q.take_batch().remove(0);
        q.put_back(seq, entry);
        let first = put("/a", Condition::MustNotExist, true, 3);
        let first_key = first.key;
        q.push(first);
        let resend = q.take_batch();
        assert_eq!(resend.len(), 1, "the delete's resend");
        assert_eq!(
            q.push(put("/a", Condition::MustNotExist, true, 7)),
            Pushed::Queued
        );
        assert_eq!(q.len(), 1, "one waiting put");
        q.delete_ended(&p("/a"), DeleteEnd::Done);
        assert_eq!(q.len(), 1);
        let batch = q.take_batch();
        assert_eq!(batch.len(), 1);
        let put = &batch[0].1;
        assert_eq!(
            (put.key, put.body_len),
            (first_key, 7),
            "first key, newer buffer"
        );
        assert_eq!(put.condition, Condition::MustNotExist);
        assert!(q.is_empty());
    }

    #[test]
    fn a_delete_supersedes_a_put_waiting_behind_a_sent_delete() {
        let mut q = Queue::default();
        q.push(delete("/a", "\"b\""));
        let (seq, entry) = q.take_batch().remove(0);
        q.put_back(seq, entry);
        q.push(put("/a", Condition::MustNotExist, true, 3));
        assert_eq!(q.push(delete("/a", "\"c\"")), Pushed::Queued);
        assert_eq!(q.len(), 1);
        q.delete_ended(&p("/a"), DeleteEnd::Done);
        assert!(q.entry_for(&p("/a")).unwrap().is_delete());
    }

    /// Review fix: a delete pushed while the sent delete's resend is in flight (no queued
    /// entry for the path) merges into the put waiting there, as put + delete merge, once the
    /// resend's answer says what that put was: a first save never sent (applied: nothing is
    /// left to send) or a new version of the file the delete failed on (its base).
    #[test]
    fn a_delete_during_the_resend_merges_into_the_waiting_put() {
        for (end, left) in [
            (DeleteEnd::Done, None),
            (
                DeleteEnd::Failed(Condition::IfMatch(etag("\"b\""))),
                Some(Condition::IfMatch(etag("\"b\""))),
            ),
        ] {
            let mut q = Queue::default();
            q.push(delete("/a", "\"b\""));
            let (seq, entry) = q.take_batch().remove(0);
            q.put_back(seq, entry);
            q.push(put("/a", Condition::MustNotExist, true, 3));
            assert_eq!(q.take_batch().len(), 1, "the delete's resend");
            assert_eq!(q.push(delete("/a", "\"c\"")), Pushed::Queued);
            assert_eq!(q.len(), 1, "one entry waits for the resend's answer");
            q.delete_ended(&p("/a"), end);
            match left {
                None => assert!(q.is_empty() && !q.has_deletes()),
                Some(condition) => {
                    assert_eq!(q.len(), 1);
                    let kept = q.entry_for(&p("/a")).unwrap();
                    assert!(kept.is_delete() && !kept.sent && !kept.first_save);
                    assert_eq!(kept.condition, condition);
                    assert!(q.hides(&p("/a")) && q.has_deletes());
                }
            }
        }
    }

    #[test]
    fn a_put_queued_during_a_delete_must_not_exist_once_it_succeeded() {
        let mut q = Queue::default();
        q.push(put("/a", Condition::IfMatch(etag("\"b\"")), false, 1));
        q.push(delete("/b", "\"b\""));
        q.after_delete(&p("/a"));
        q.after_delete(&p("/b"));
        let a = q.entry_for(&p("/a")).unwrap();
        assert_eq!(a.condition, Condition::MustNotExist);
        assert!(a.first_save);
        assert_eq!(q.deletes().cloned().collect::<Vec<_>>(), [p("/b")]);
        assert_eq!(
            q.entry_for(&p("/b")).unwrap().condition,
            Condition::IfMatch(etag("\"b\"")),
            "a delete keeps its base"
        );
    }
}
