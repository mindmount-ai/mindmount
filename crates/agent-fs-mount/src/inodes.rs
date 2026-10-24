use std::collections::{BTreeSet, HashMap};

use agent_fs_proto::path::FsPath;

use crate::attr::{Attr, FIRST_DYNAMIC_INO, Ino, Kind, ROOT_INO};

/// Where an inode's truth lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// On the server (or believed to be).
    Server,
    /// `mkdir` in this mount; nothing on the server yet (spec "Folders").
    LocalFolder,
    /// A plain create not uploaded yet (spec "Creating").
    PendingCreate,
}

#[derive(Debug, Clone)]
pub struct Inode {
    pub path: FsPath,
    pub kind: Kind,
    pub origin: Origin,
    /// Unlinked or replaced while open: handles keep working, nothing is uploaded.
    pub orphaned: bool,
    /// The attributes last reported for this inode: an orphan answers `getattr` with them,
    /// since its path names another file or nothing.
    pub last_attr: Option<Attr>,
}

/// Inode numbers ↔ server paths. Inodes live for the mount's lifetime (`forget` is
/// ignored); a rename moves the path, so open handles follow the file.
pub struct InodeTable {
    by_ino: HashMap<Ino, Inode>,
    by_path: HashMap<FsPath, Ino>,
    local: BTreeSet<FsPath>,
    next: Ino,
}

impl InodeTable {
    pub fn new(root: FsPath) -> Self {
        let mut table = Self {
            by_ino: HashMap::new(),
            by_path: HashMap::new(),
            local: BTreeSet::new(),
            next: FIRST_DYNAMIC_INO,
        };
        table.by_path.insert(root.clone(), ROOT_INO);
        table.by_ino.insert(
            ROOT_INO,
            Inode {
                path: root,
                kind: Kind::Dir,
                origin: Origin::Server,
                orphaned: false,
                last_attr: None,
            },
        );
        table
    }

    /// The inode for a path, created on first sight. Updates the kind (a path can change
    /// from file to folder remotely).
    pub fn ino_for(&mut self, path: &FsPath, kind: Kind) -> Ino {
        if let Some(&ino) = self.by_path.get(path) {
            if let Some(inode) = self.by_ino.get_mut(&ino) {
                inode.kind = kind;
            }
            return ino;
        }
        let ino = self.next;
        self.next += 1;
        self.by_path.insert(path.clone(), ino);
        self.by_ino.insert(
            ino,
            Inode {
                path: path.clone(),
                kind,
                origin: Origin::Server,
                orphaned: false,
                last_attr: None,
            },
        );
        ino
    }

    pub fn add_local(&mut self, path: &FsPath, kind: Kind, origin: Origin) -> Ino {
        let ino = self.ino_for(path, kind);
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.origin = origin;
            inode.orphaned = false;
        }
        self.local.insert(path.clone());
        ino
    }

    pub fn get(&self, ino: Ino) -> Option<&Inode> {
        self.by_ino.get(&ino)
    }

    pub fn find(&self, path: &FsPath) -> Option<Ino> {
        self.by_path.get(path).copied()
    }

    pub fn remember_attr(&mut self, attr: Attr) {
        if let Some(inode) = self.by_ino.get_mut(&attr.ino) {
            inode.last_attr = Some(attr);
        }
    }

    /// The path now exists on the server, and so do its local ancestor folders (implicitly).
    pub fn mark_on_server(&mut self, path: &FsPath) {
        for candidate in path.ancestors_and_self() {
            if self.local.remove(&candidate)
                && let Some(ino) = self.by_path.get(&candidate)
                && let Some(inode) = self.by_ino.get_mut(ino)
            {
                inode.origin = Origin::Server;
            }
        }
    }

    /// Local entries (empty folders, pending creates) directly inside `parent`.
    pub fn local_children(&self, parent: &FsPath) -> Vec<Ino> {
        self.local
            .iter()
            .filter(|path| path.parent().as_ref() == Some(parent))
            .filter_map(|path| self.by_path.get(path).copied())
            .collect()
    }

    pub fn has_local_descendants(&self, folder: &FsPath) -> bool {
        self.local
            .iter()
            .any(|path| path != folder && path.is_same_or_descendant_of(folder))
    }

    /// Moves `from` and everything below it to `to`. Returns the inode that was at `to`,
    /// now orphaned (a replaced open file keeps its handles, spec "Writing"); everything
    /// that was below a replaced folder is orphaned too.
    pub fn rename(&mut self, from: &FsPath, to: &FsPath) -> Option<Ino> {
        if from == to {
            return None;
        }
        let replaced = self.detach_replaced(to, from);
        let moved: Vec<(FsPath, Ino)> = self
            .by_path
            .iter()
            .filter(|(path, _)| path.is_same_or_descendant_of(from))
            .map(|(path, ino)| (path.clone(), *ino))
            .collect();
        for (old, ino) in moved {
            let new = old.rebase(from, to);
            self.by_path.remove(&old);
            if self.local.remove(&old) {
                self.local.insert(new.clone());
            }
            self.by_path.insert(new.clone(), ino);
            if let Some(inode) = self.by_ino.get_mut(&ino) {
                inode.path = new;
            }
        }
        replaced
    }

    /// Detaches `target` and every path below it, except `moving` and what lies below it.
    /// Returns the inode that was at `target`.
    fn detach_replaced(&mut self, target: &FsPath, moving: &FsPath) -> Option<Ino> {
        let replaced: Vec<FsPath> = self
            .by_path
            .keys()
            .filter(|path| {
                path.is_same_or_descendant_of(target) && !path.is_same_or_descendant_of(moving)
            })
            .cloned()
            .collect();
        let mut target_ino = None;
        for path in replaced {
            let ino = self.detach(&path);
            if &path == target {
                target_ino = ino;
            }
        }
        target_ino
    }

    /// Unmaps `path`; the inode is kept as an orphan for its open handles.
    pub fn detach(&mut self, path: &FsPath) -> Option<Ino> {
        let ino = self.by_path.remove(path)?;
        self.local.remove(path);
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.orphaned = true;
        }
        Some(ino)
    }

    /// Forgets a local folder entirely (`rmdir` of an empty local folder).
    pub fn remove_local(&mut self, path: &FsPath) {
        if let Some(ino) = self.by_path.remove(path) {
            self.by_ino.remove(&ino);
        }
        self.local.remove(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn inodes_are_stable_per_path() {
        let mut table = InodeTable::new(FsPath::root());
        let a = table.ino_for(&p("/a"), Kind::File);
        assert_eq!(table.ino_for(&p("/a"), Kind::File), a);
        assert!(a >= FIRST_DYNAMIC_INO);
        assert_eq!(table.find(&FsPath::root()), Some(ROOT_INO));
    }

    #[test]
    fn rename_moves_a_subtree_and_orphans_the_replaced_target() {
        let mut table = InodeTable::new(FsPath::root());
        let dir = table.ino_for(&p("/d"), Kind::Dir);
        let child = table.ino_for(&p("/d/x"), Kind::File);
        let target = table.ino_for(&p("/e"), Kind::Dir);
        assert_eq!(table.rename(&p("/d"), &p("/e")), Some(target));
        assert_eq!(table.find(&p("/e")), Some(dir));
        assert_eq!(table.find(&p("/e/x")), Some(child));
        assert_eq!(table.get(child).unwrap().path, p("/e/x"));
        assert!(table.get(target).unwrap().orphaned);
    }

    #[test]
    fn rename_over_a_folder_orphans_everything_below_it() {
        let mut table = InodeTable::new(FsPath::root());
        let moved = table.ino_for(&p("/d"), Kind::Dir);
        let target = table.ino_for(&p("/e"), Kind::Dir);
        let stale_child = table.ino_for(&p("/e/old.txt"), Kind::File);
        table.add_local(&p("/e/local"), Kind::Dir, Origin::LocalFolder);
        assert_eq!(table.rename(&p("/d"), &p("/e")), Some(target));
        assert_eq!(table.find(&p("/e")), Some(moved));
        assert_eq!(table.find(&p("/e/old.txt")), None);
        assert_eq!(table.find(&p("/e/local")), None);
        assert!(table.get(stale_child).unwrap().orphaned);
        assert!(table.local_children(&p("/e")).is_empty());
    }

    #[test]
    fn rename_onto_itself_changes_nothing() {
        let mut table = InodeTable::new(FsPath::root());
        let dir = table.ino_for(&p("/d"), Kind::Dir);
        let child = table.ino_for(&p("/d/x"), Kind::File);
        assert_eq!(table.rename(&p("/d"), &p("/d")), None);
        assert_eq!(table.find(&p("/d")), Some(dir));
        assert_eq!(table.find(&p("/d/x")), Some(child));
        assert!(!table.get(dir).unwrap().orphaned);
    }

    #[test]
    fn local_folders_turn_into_server_folders_when_a_file_lands_inside() {
        let mut table = InodeTable::new(FsPath::root());
        let out = table.add_local(&p("/out"), Kind::Dir, Origin::LocalFolder);
        assert_eq!(table.local_children(&FsPath::root()), vec![out]);
        table.mark_on_server(&p("/out/a.txt"));
        assert_eq!(table.get(out).unwrap().origin, Origin::Server);
        assert!(table.local_children(&FsPath::root()).is_empty());
    }
}
