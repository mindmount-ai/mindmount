use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mindmount_proto::api::ReadBatchItem;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};

use crate::feed::RecordFacts;
use crate::remote::Fresh;

/// After a subtree read is abandoned or fails, walks under that root list folder by folder
/// for this long instead of asking again at every `opendir`.
pub const SUBTREE_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// A snapshot's folders while it is built, each with its entries by name (an anchor then
/// replaces an implicit folder of the same name).
type FolderEntries = HashMap<FsPath, BTreeMap<String, Fresh<EntryMeta>>>;

/// Spots a recursive walk from the sequence of `opendir` calls.
pub struct RecursiveDetector {
    window: Duration,
    min_run: usize,
    run: Option<Run>,
}

/// The walk being watched: its root, the `opendir`s seen in it, and when the last one came.
struct Run {
    root: FsPath,
    opendirs: usize,
    last_at: Instant,
}

impl RecursiveDetector {
    pub fn new(window: Duration, min_run: usize) -> Self {
        Self {
            window,
            min_run,
            run: None,
        }
    }

    /// Records an `opendir` of `path`; returns the walk's root once the walk is long enough.
    pub fn observe(&mut self, path: &FsPath, now: Instant) -> Option<FsPath> {
        if let Some(run) = &mut self.run
            && now.duration_since(run.last_at) <= self.window
            && *path != run.root
            && path.is_same_or_descendant_of(&run.root)
        {
            run.opendirs += 1;
            run.last_at = now;
            return (run.opendirs >= self.min_run).then(|| run.root.clone());
        }
        self.run = Some(Run {
            root: path.clone(),
            opendirs: 1,
            last_at: now,
        });
        None
    }
}

/// Every entry below `root` at one moment, grouped by folder, in name order.
pub struct SubtreeSnapshot {
    pub root: FsPath,
    taken: Instant,
    /// A feed line inside the subtree arrived while it was read: only the freshness window
    /// keeps it valid.
    pub raced: bool,
    folders: HashMap<FsPath, Vec<Fresh<EntryMeta>>>,
    /// Folders this mount changed since the read: they are listed again, the rest of the
    /// snapshot stays usable.
    stale: Mutex<StaleFolders>,
}

#[derive(Default)]
struct StaleFolders {
    folders: HashSet<FsPath>,
    subtrees: Vec<FsPath>,
}

impl SubtreeSnapshot {
    /// `items` are `read-batch` prefix entries (files, links, anchors) answered at `taken`
    /// (the time the first request was sent). Implicit folders are derived from paths and
    /// inherit `root_can_write`; the next plain listing of a folder corrects its permissions.
    pub fn build(
        root: FsPath,
        root_can_write: bool,
        items: Vec<Fresh<ReadBatchItem>>,
        taken: Instant,
    ) -> Self {
        let mut folders = FolderEntries::new();
        folders.entry(root.clone()).or_default();
        for item in items {
            let path = item.path.clone();
            let Some(meta) = item.map(|item| item.meta).transpose() else {
                continue;
            };
            if path == root || !path.is_same_or_descendant_of(&root) {
                continue;
            }
            if meta.kind == NodeKind::Dir {
                folders.entry(path.clone()).or_default();
            }
            insert_with_ancestors(&mut folders, &root, &path, meta, root_can_write);
        }
        let folders = folders
            .into_iter()
            .map(|(path, children)| (path, children.into_values().collect()))
            .collect();
        Self {
            root,
            taken,
            raced: false,
            folders,
            stale: Mutex::default(),
        }
    }

    /// The folders the read found, the root included.
    pub fn folders(&self) -> impl Iterator<Item = &FsPath> {
        self.folders.keys()
    }

    /// When the server answered: every entry is exactly this old.
    pub fn taken(&self) -> Instant {
        self.taken
    }

    /// What the trust check needs: the read was sent at `taken`.
    pub fn facts(&self) -> RecordFacts {
        RecordFacts {
            sent_at: self.taken,
            is_link: false,
            raced: self.raced,
        }
    }

    pub fn covers(&self, path: &FsPath) -> bool {
        path.is_same_or_descendant_of(&self.root)
    }

    /// The entries of `folder`, or `None` when `folder` is not a folder in the snapshot or
    /// was changed since.
    pub fn children(&self, folder: &FsPath) -> Option<&[Fresh<EntryMeta>]> {
        if self.is_stale(folder) {
            return None;
        }
        self.folders.get(folder).map(Vec::as_slice)
    }

    /// This mount changed `changed`: its parent, every folder above it (an implicit folder
    /// can vanish from its own parent) and everything below it are listed again.
    pub fn invalidate(&self, changed: &FsPath) {
        let mut stale = self.stale.lock().unwrap();
        stale
            .folders
            .extend(changed.ancestors().into_iter().filter(|a| self.covers(a)));
        if self.folders.contains_key(changed) {
            stale.subtrees.push(changed.clone());
        }
    }

    /// A feed line arrived for a name in `folder` (spec "Subtree snapshot": a line drops its
    /// folder); with `below`, for `folder` itself as a whole, so everything below goes too.
    pub fn drop_folder(&self, folder: &FsPath, below: bool) {
        let mut stale = self.stale.lock().unwrap();
        stale.folders.insert(folder.clone());
        if below {
            stale.subtrees.push(folder.clone());
        }
    }

    fn is_stale(&self, folder: &FsPath) -> bool {
        let stale = self.stale.lock().unwrap();
        stale.folders.contains(folder)
            || stale
                .subtrees
                .iter()
                .any(|subtree| folder.is_same_or_descendant_of(subtree))
    }
}

fn insert_with_ancestors(
    folders: &mut FolderEntries,
    root: &FsPath,
    path: &FsPath,
    meta: Fresh<EntryMeta>,
    can_write: bool,
) {
    let Some(parent) = path.parent() else { return };
    insert_implicit_folders(folders, root, &parent, &meta, can_write);
    // The entry itself: an anchor replaces an implicit folder of the same name.
    folders
        .entry(parent)
        .or_default()
        .insert(path.name().to_owned(), meta);
}

/// Lists every folder from `folder` up to `root` in its parent, as an implicit folder
/// implied by `answer`, until one is already listed.
fn insert_implicit_folders(
    folders: &mut FolderEntries,
    root: &FsPath,
    folder: &FsPath,
    answer: &Fresh<EntryMeta>,
    can_write: bool,
) {
    let mut child = folder.clone();
    while &child != root {
        let Some(parent) = child.parent() else { return };
        let siblings = folders.entry(parent.clone()).or_default();
        let name = child.name().to_owned();
        if siblings.contains_key(&name) {
            return;
        }
        siblings.insert(name, answer.implied_folder(&child, can_write));
        child = parent;
    }
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;
    use crate::test_support::file_item;

    #[test]
    fn a_walk_into_one_folder_triggers_after_three_opendirs() {
        let mut detector = RecursiveDetector::new(Duration::from_secs(2), 3);
        let now = Instant::now();
        assert_eq!(detector.observe(&p("/tree"), now), None);
        assert_eq!(detector.observe(&p("/tree/a"), now), None);
        assert_eq!(detector.observe(&p("/tree/a/b"), now), Some(p("/tree")));
        assert_eq!(detector.observe(&p("/tree/c"), now), Some(p("/tree")));
    }

    #[test]
    fn sibling_listings_and_slow_walks_do_not_trigger() {
        let mut detector = RecursiveDetector::new(Duration::from_secs(2), 3);
        let now = Instant::now();
        for folder in ["/a", "/b", "/c", "/d"] {
            assert_eq!(detector.observe(&p(folder), now), None);
        }
        detector.observe(&p("/t"), now);
        detector.observe(&p("/t/a"), now + Duration::from_secs(3));
        assert_eq!(
            detector.observe(&p("/t/a/b"), now + Duration::from_secs(3)),
            None
        );
    }

    #[test]
    fn the_snapshot_derives_implicit_folders_in_name_order() {
        let snapshot = SubtreeSnapshot::build(
            p("/tree"),
            true,
            vec![
                file_item("/tree/b/x.txt"),
                file_item("/tree/a/y/z.txt"),
                file_item("/tree/top.txt"),
            ],
            Instant::now(),
        );
        let names = |folder: &str| -> Vec<String> {
            snapshot
                .children(&p(folder))
                .unwrap()
                .iter()
                .map(|m| m.name.clone())
                .collect()
        };
        assert_eq!(names("/tree"), ["a", "b", "top.txt"]);
        assert_eq!(names("/tree/a"), ["y"]);
        assert_eq!(names("/tree/a/y"), ["z.txt"]);
        assert!(snapshot.children(&p("/tree/top.txt")).is_none());
    }
}
