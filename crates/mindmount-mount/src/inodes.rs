use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant, SystemTime};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;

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
    /// An entry with a local-only name, or below a folder with one: it lives in this mount's
    /// work folder for the mount's life and never reaches the server (spec "Local-only
    /// names").
    LocalOnly,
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
    /// A folder this mount created: until then, a name in it that the mount does not know is
    /// absent without asking the server (spec "New folders answer not found locally"). It
    /// belongs to the inode, so a rename of the folder carries it.
    pub names_known_until: Option<Instant>,
    /// A folder: when this mount last created, removed or renamed an entry in it, or made
    /// it. The server gives an implicit folder no time, and a folder flips between local
    /// and server while its first file's save is queued: without this its time would jump
    /// at an unrelated moment (spec "Times of a pending change").
    pub changed_here: Option<SystemTime>,
    /// The last lookup of the path answered "not found", which the kernel may remember: a
    /// folder deleted elsewhere keeps its inode here.
    pub answered_absent: bool,
    /// Whether a file the server does not have (new, local-only or deleted) is executable. A
    /// new file's first save carries it.
    pub executable: bool,
}

/// Inode numbers ↔ server paths. Inodes live for the mount's lifetime (`forget` is
/// ignored) and their numbers are never reused; a rename moves the path, so open handles
/// follow the file. A path that changes kind gets a new number: the kernel treats a number
/// that comes back with another type as corruption, and the old inode stays an orphan for
/// its handles.
pub struct InodeTable {
    by_ino: HashMap<Ino, Inode>,
    by_path: HashMap<FsPath, Ino>,
    local: BTreeSet<FsPath>,
    /// Server folders this mount's own unlink or rename may have emptied (spec "Folders"):
    /// one the server no longer has is kept as a local folder instead of vanishing.
    emptied_by_this_mount: BTreeSet<FsPath>,
    /// Server folders the server reports as another kind, kept as local folders while an
    /// unsaved file lies below them (`ino_for`). Numbers, so a rename does not lose them.
    kept_for_pending: BTreeSet<Ino>,
    next: Ino,
}

impl InodeTable {
    pub fn new(root: FsPath) -> Self {
        let mut table = Self {
            by_ino: HashMap::new(),
            by_path: HashMap::new(),
            local: BTreeSet::new(),
            emptied_by_this_mount: BTreeSet::new(),
            kept_for_pending: BTreeSet::new(),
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
                names_known_until: None,
                changed_here: None,
                answered_absent: false,
                executable: false,
            },
        );
        table
    }

    /// The inode for a path, created on first sight. A path that changed kind remotely
    /// (a file replaced by a folder, or the reverse) is detached with everything below it
    /// and gets a new number; the root keeps its number whatever it reports. A local entry
    /// (a local folder, a pending create) keeps its inode and kind whatever the server
    /// reports: local entries win, and a conflict surfaces at its save instead of silently
    /// orphaning unsaved data. For the same reason a server folder with an unsaved file below
    /// it that the server now reports as another kind is kept, with the folders down to that
    /// file, as local folders: the file stays readable by name, to be copied elsewhere.
    /// They are handed back to the server once no unsaved file is left below them.
    pub fn ino_for(&mut self, path: &FsPath, kind: Kind) -> Ino {
        if let Some(&ino) = self.by_path.get(path)
            && let Some(inode) = self.by_ino.get(&ino)
        {
            if inode.origin != Origin::Server {
                return ino;
            }
            let folder_turned_other =
                ino != ROOT_INO && inode.kind == Kind::Dir && kind != Kind::Dir;
            if folder_turned_other && self.has_pending_create_below(path) {
                self.keep_for_pending(path);
                return ino;
            }
        }
        self.ino_of_kind(path, kind)
    }

    /// Pending creates below `folder`. Empty local folders hold no data, so they do not
    /// count: the server's file may replace them.
    fn pending_creates_below(&self, folder: &FsPath) -> Vec<FsPath> {
        self.local
            .iter()
            .filter(|path| *path != folder && path.is_same_or_descendant_of(folder))
            .filter(|path| self.origin_at(path) == Some(Origin::PendingCreate))
            .cloned()
            .collect()
    }

    fn has_pending_create_below(&self, folder: &FsPath) -> bool {
        !self.pending_creates_below(folder).is_empty()
    }

    fn origin_at(&self, path: &FsPath) -> Option<Origin> {
        let ino = self.by_path.get(path)?;
        self.by_ino.get(ino).map(|inode| inode.origin)
    }

    /// Makes `folder`, and every server folder between it and a pending create below it,
    /// a local folder kept for that file.
    fn keep_for_pending(&mut self, folder: &FsPath) {
        for pending in self.pending_creates_below(folder) {
            for ancestor in pending.ancestors() {
                if !ancestor.is_same_or_descendant_of(folder) {
                    continue;
                }
                if let Some(&ino) = self.by_path.get(&ancestor)
                    && let Some(inode) = self.by_ino.get_mut(&ino)
                    && inode.origin == Origin::Server
                {
                    inode.origin = Origin::LocalFolder;
                    self.local.insert(ancestor);
                    self.kept_for_pending.insert(ino);
                }
            }
        }
    }

    /// A kept folder with no pending create left below it (saved, moved out, released or
    /// removed) is the server's again: its next lookup or listing shows what the server has
    /// there. One that stopped being a local folder otherwise needs no keeping either.
    fn hand_back_kept_folders(&mut self) {
        if self.kept_for_pending.is_empty() {
            return;
        }
        let kept: Vec<Ino> = self.kept_for_pending.iter().copied().collect();
        for ino in kept {
            let path = match self.by_ino.get(&ino) {
                Some(inode) if inode.origin == Origin::LocalFolder && !inode.orphaned => {
                    inode.path.clone()
                }
                _ => {
                    self.kept_for_pending.remove(&ino);
                    continue;
                }
            };
            if self.has_pending_create_below(&path) {
                continue;
            }
            self.kept_for_pending.remove(&ino);
            self.local.remove(&path);
            if let Some(inode) = self.by_ino.get_mut(&ino) {
                inode.origin = Origin::Server;
            }
        }
    }

    /// The inode of `path` with `kind`: an inode of another kind is detached with everything
    /// below it, and the path gets a new number.
    fn ino_of_kind(&mut self, path: &FsPath, kind: Kind) -> Ino {
        if let Some(&ino) = self.by_path.get(path) {
            if let Some(inode) = self.by_ino.get_mut(&ino)
                && (inode.kind == kind || ino == ROOT_INO)
            {
                inode.kind = kind;
                return ino;
            }
            self.detach_subtree(path);
        }
        let ino = self.next;
        self.next.0 += 1;
        self.by_path.insert(path.clone(), ino);
        self.by_ino.insert(
            ino,
            Inode {
                path: path.clone(),
                kind,
                origin: Origin::Server,
                orphaned: false,
                last_attr: None,
                names_known_until: None,
                changed_here: None,
                answered_absent: false,
                executable: false,
            },
        );
        ino
    }

    pub fn add_local(&mut self, path: &FsPath, kind: Kind, origin: Origin) -> Ino {
        let ino = self.ino_of_kind(path, kind);
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.origin = origin;
            inode.orphaned = false;
            inode.answered_absent = false;
            inode.executable = false;
        }
        self.local.insert(path.clone());
        ino
    }

    /// Notes that this mount just created the folder `ino`: until `until` it knows every name
    /// in it.
    pub fn note_created(&mut self, ino: Ino, until: Instant) {
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.names_known_until = Some(until);
        }
    }

    /// This mount changed what `folder` holds at `at` (or made it).
    pub fn note_change_in(&mut self, folder: &FsPath, at: SystemTime) {
        if let Some(ino) = self.by_path.get(folder)
            && let Some(inode) = self.by_ino.get_mut(ino)
        {
            inode.changed_here = Some(at);
        }
    }

    /// The server's listing counts from now on.
    pub fn end_note(&mut self, ino: Ino) {
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.names_known_until = None;
        }
    }

    /// How long `folder`'s note still holds, when `child` has no inode: the name is absent.
    pub fn absent_for(&self, folder: &FsPath, child: &FsPath, now: Instant) -> Option<Duration> {
        let inode = self.by_ino.get(self.by_path.get(folder)?)?;
        let until = inode.names_known_until?;
        if self.by_path.contains_key(child) {
            return None;
        }
        until
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
    }

    pub fn get(&self, ino: Ino) -> Option<&Inode> {
        self.by_ino.get(&ino)
    }

    pub fn find(&self, path: &FsPath) -> Option<Ino> {
        self.by_path.get(path).copied()
    }

    /// The inode bound to `path`.
    pub fn get_at(&self, path: &FsPath) -> Option<&Inode> {
        self.find(path).and_then(|ino| self.get(ino))
    }

    pub fn remember_attr(&mut self, attr: Attr) {
        if let Some(inode) = self.by_ino.get_mut(&attr.ino) {
            inode.last_attr = Some(attr);
        }
    }

    /// The path now exists on the server, and so do its local ancestor folders (implicitly).
    pub fn mark_on_server(&mut self, path: &FsPath) {
        for candidate in path.ancestors_and_self() {
            self.emptied_by_this_mount.remove(&candidate);
            if self.local.remove(&candidate)
                && let Some(ino) = self.by_path.get(&candidate)
                && let Some(inode) = self.by_ino.get_mut(ino)
            {
                inode.origin = Origin::Server;
            }
        }
        self.hand_back_kept_folders();
    }

    /// This mount removed `path` from the server, or moved it to `moved_to`: every folder
    /// above it, up to the mount root, may have lost its last entry, except the folders above
    /// `moved_to`, which hold it now.
    pub fn note_emptied_above(&mut self, path: &FsPath, moved_to: Option<&FsPath>) {
        let root = &self.by_ino[&ROOT_INO].path;
        let folders: Vec<FsPath> = path
            .ancestors()
            .into_iter()
            .filter(|folder| folder != root && folder.is_same_or_descendant_of(root))
            .filter(|folder| moved_to.is_none_or(|to| !to.is_same_or_descendant_of(folder)))
            .collect();
        self.emptied_by_this_mount.extend(folders);
    }

    #[cfg(test)]
    fn is_noted_emptied(&self, folder: &FsPath) -> bool {
        self.emptied_by_this_mount.contains(folder)
    }

    /// Sets whether a file only this mount has is executable.
    pub fn set_executable(&mut self, ino: Ino, executable: bool) {
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.executable = executable;
        }
    }

    pub fn is_executable(&self, ino: Ino) -> bool {
        self.by_ino.get(&ino).is_some_and(|inode| inode.executable)
    }

    /// Notes what a lookup of `path` answered.
    pub fn note_answer(&mut self, path: &FsPath, found: bool) {
        if let Some(ino) = self.by_path.get(path)
            && let Some(inode) = self.by_ino.get_mut(ino)
        {
            inode.answered_absent = !found;
        }
    }

    /// Whether the kernel's name for `path` still leads to the folder this mount has there,
    /// after the server reported `on_server` at it (`None`: nothing). It does for a folder the
    /// server has, and for one only this mount has or keeps because it emptied it.
    pub fn still_names_folder(&self, path: &FsPath, on_server: Option<NodeKind>) -> bool {
        let Some(inode) = self.get_at(path) else {
            return false;
        };
        if inode.kind != Kind::Dir || inode.answered_absent {
            return false;
        }
        inode.origin != Origin::Server
            || match on_server {
                Some(kind) => kind == NodeKind::Dir,
                None => self.emptied_by_this_mount.contains(path),
            }
    }

    /// Drops the note on `folder`; returns whether there was one.
    pub fn take_emptied(&mut self, folder: &FsPath) -> bool {
        self.emptied_by_this_mount.remove(folder)
    }

    /// A folder at or above `path` is noted as emptied by this mount.
    pub fn has_emptied_up_to(&self, path: &FsPath) -> bool {
        !self.emptied_by_this_mount.is_empty()
            && path
                .ancestors_and_self()
                .iter()
                .any(|candidate| self.emptied_by_this_mount.contains(candidate))
    }

    /// The server has `path`, so it has every folder above it too: none needs keeping.
    pub fn forget_emptied_up_to(&mut self, path: &FsPath) {
        for candidate in path.ancestors_and_self() {
            self.emptied_by_this_mount.remove(&candidate);
        }
    }

    /// Folders noted as emptied that lie directly inside `parent`.
    pub fn emptied_children(&self, parent: &FsPath) -> Vec<FsPath> {
        self.emptied_by_this_mount
            .iter()
            .filter(|path| path.parent().as_ref() == Some(parent))
            .cloned()
            .collect()
    }

    /// A local folder exists on the server too (another client wrote inside it).
    pub fn mark_folder_on_server(&mut self, folder: &FsPath) {
        let Some(inode) = self
            .by_path
            .get(folder)
            .and_then(|ino| self.by_ino.get_mut(ino))
        else {
            return;
        };
        if inode.origin != Origin::LocalFolder {
            return;
        }
        inode.origin = Origin::Server;
        self.local.remove(folder);
    }

    /// Local entries (empty folders, pending creates, local-only entries) directly inside
    /// `parent`.
    pub fn local_children(&self, parent: &FsPath) -> Vec<Ino> {
        self.local
            .iter()
            .filter(|path| path.parent().as_ref() == Some(parent))
            .filter_map(|path| self.by_path.get(path).copied())
            .collect()
    }

    /// Local entries, or folders this mount emptied (which it keeps), below `folder`.
    pub fn has_local_descendants(&self, folder: &FsPath) -> bool {
        self.local
            .iter()
            .chain(&self.emptied_by_this_mount)
            .any(|path| path != folder && path.is_same_or_descendant_of(folder))
    }

    /// Detaches the local-only entry at `path` and everything below it: a server entry
    /// with that name appeared, and the server's wins. Returns the detached inodes.
    pub fn drop_local_only_at(&mut self, path: &FsPath) -> Vec<Ino> {
        if self.origin_at(path) != Some(Origin::LocalOnly) {
            return Vec::new();
        }
        let below: Vec<FsPath> = self
            .local
            .iter()
            .filter(|local| local.is_same_or_descendant_of(path))
            .cloned()
            .collect();
        below
            .iter()
            .filter_map(|local| self.detach(local))
            .collect()
    }

    /// Detaches the local-only entries below `folder`, which the server no longer has.
    /// Returns the detached inodes.
    pub fn drop_local_only_below(&mut self, folder: &FsPath) -> Vec<Ino> {
        let below: Vec<FsPath> = self
            .local
            .iter()
            .filter(|path| *path != folder && path.is_same_or_descendant_of(folder))
            .filter(|path| self.origin_at(path) == Some(Origin::LocalOnly))
            .cloned()
            .collect();
        below.iter().filter_map(|path| self.detach(path)).collect()
    }

    /// Server folders directly inside `parent` with local-only entries below them.
    pub fn server_folders_holding_local_only(&self, parent: &FsPath) -> BTreeSet<FsPath> {
        self.local
            .iter()
            .filter(|path| self.origin_at(path) == Some(Origin::LocalOnly))
            .filter_map(|path| {
                path.ancestors()
                    .into_iter()
                    .find(|ancestor| ancestor.parent().as_ref() == Some(parent))
            })
            .filter(|folder| self.origin_at(folder) == Some(Origin::Server))
            .collect()
    }

    /// Moves `from` and everything below it to `to`. Returns the inode that was at `to`,
    /// now orphaned (a replaced open file keeps its handles, spec "Writing"); everything
    /// that was below a replaced folder is orphaned too.
    pub fn rename(&mut self, from: &FsPath, to: &FsPath) -> Option<Ino> {
        if from == to {
            return None;
        }
        let replaced = self.detach_replaced(to, from);
        self.move_emptied_notes(from, to);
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
        self.hand_back_kept_folders();
        replaced
    }

    /// Notes at or below `to` named folders that were just replaced, and `from` itself just
    /// moved, so it exists; those below `from` now lie below `to`.
    fn move_emptied_notes(&mut self, from: &FsPath, to: &FsPath) {
        self.emptied_by_this_mount
            .retain(|folder| folder != from && !folder.is_same_or_descendant_of(to));
        let moved: Vec<FsPath> = self
            .emptied_by_this_mount
            .iter()
            .filter(|folder| folder.is_same_or_descendant_of(from))
            .cloned()
            .collect();
        for folder in moved {
            self.emptied_by_this_mount.remove(&folder);
            self.emptied_by_this_mount.insert(folder.rebase(from, to));
        }
    }

    /// Detaches `top` and every path below it.
    fn detach_subtree(&mut self, top: &FsPath) {
        let below: Vec<FsPath> = self
            .by_path
            .keys()
            .filter(|path| path.is_same_or_descendant_of(top))
            .cloned()
            .collect();
        for path in below {
            self.detach(&path);
        }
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
        self.hand_back_kept_folders();
        Some(ino)
    }

    /// Forgets a local folder entirely (`rmdir` of an empty local folder).
    pub fn remove_local(&mut self, path: &FsPath) {
        if let Some(ino) = self.by_path.remove(path) {
            self.by_ino.remove(&ino);
        }
        self.local.remove(path);
        self.emptied_by_this_mount.remove(path);
        self.hand_back_kept_folders();
    }
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    #[test]
    fn inodes_are_stable_per_path() {
        let mut table = InodeTable::new(FsPath::root());
        let a = table.ino_for(&p("/a"), Kind::File);
        assert_eq!(table.ino_for(&p("/a"), Kind::File), a);
        assert!(a >= FIRST_DYNAMIC_INO);
        assert_eq!(table.find(&FsPath::root()), Some(ROOT_INO));
    }

    #[test]
    fn a_path_that_changes_kind_gets_a_new_inode() {
        let mut table = InodeTable::new(FsPath::root());
        let file = table.ino_for(&p("/a"), Kind::File);
        let dir = table.ino_for(&p("/a"), Kind::Dir);
        assert_ne!(dir, file);
        let old = table.get(file).unwrap();
        assert!(old.orphaned);
        assert_eq!(old.kind, Kind::File);
        assert_eq!(table.find(&p("/a")), Some(dir));
        assert_eq!(table.ino_for(&p("/a"), Kind::Dir), dir);
    }

    #[test]
    fn a_folder_that_becomes_a_file_orphans_its_children() {
        let mut table = InodeTable::new(FsPath::root());
        table.ino_for(&p("/a"), Kind::Dir);
        let child = table.ino_for(&p("/a/x"), Kind::File);
        table.ino_for(&p("/a"), Kind::File);
        assert_eq!(table.find(&p("/a/x")), None);
        assert!(table.get(child).unwrap().orphaned);
    }

    #[test]
    fn a_local_entry_keeps_its_inode_whatever_the_server_reports() {
        let mut table = InodeTable::new(FsPath::root());
        let folder = table.add_local(&p("/d"), Kind::Dir, Origin::LocalFolder);
        let below = table.add_local(&p("/d/f"), Kind::File, Origin::PendingCreate);
        assert_eq!(table.ino_for(&p("/d"), Kind::File), folder);
        assert_eq!(table.ino_for(&p("/d/f"), Kind::Dir), below);
        assert_eq!(table.get(folder).unwrap().kind, Kind::Dir);
        assert!(!table.get(below).unwrap().orphaned);
        assert_eq!(table.find(&p("/d/f")), Some(below));
    }

    #[test]
    fn a_server_folder_with_local_entries_below_is_kept_as_a_local_folder() {
        let mut table = InodeTable::new(FsPath::root());
        let folder = table.ino_for(&p("/d"), Kind::Dir);
        let below = table.add_local(&p("/d/f"), Kind::File, Origin::PendingCreate);
        assert_eq!(table.ino_for(&p("/d"), Kind::File), folder);
        let kept = table.get(folder).unwrap();
        assert_eq!((kept.kind, kept.origin), (Kind::Dir, Origin::LocalFolder));
        assert_eq!(table.find(&p("/d/f")), Some(below));
        assert_eq!(table.local_children(&FsPath::root()), [folder]);
    }

    #[test]
    fn a_server_folder_with_only_a_local_folder_below_changes_kind() {
        let mut table = InodeTable::new(FsPath::root());
        let folder = table.ino_for(&p("/d"), Kind::Dir);
        table.add_local(&p("/d/sub"), Kind::Dir, Origin::LocalFolder);
        assert_ne!(table.ino_for(&p("/d"), Kind::File), folder);
        assert!(table.get(folder).unwrap().orphaned);
    }

    #[test]
    fn the_folders_down_to_a_pending_create_are_kept_and_handed_back_once_it_goes() {
        let mut table = InodeTable::new(FsPath::root());
        let folder = table.ino_for(&p("/d"), Kind::Dir);
        let middle = table.ino_for(&p("/d/e"), Kind::Dir);
        table.add_local(&p("/d/e/f"), Kind::File, Origin::PendingCreate);
        assert_eq!(table.ino_for(&p("/d"), Kind::File), folder);
        assert_eq!(table.local_children(&p("/d")), [middle]);
        assert_eq!(table.get(middle).unwrap().origin, Origin::LocalFolder);

        table.detach(&p("/d/e/f"));
        for ino in [folder, middle] {
            assert_eq!(table.get(ino).unwrap().origin, Origin::Server);
        }
        assert!(table.local_children(&FsPath::root()).is_empty());
        assert_ne!(table.ino_for(&p("/d"), Kind::File), folder);
    }

    #[test]
    fn the_root_keeps_its_number() {
        let mut table = InodeTable::new(FsPath::root());
        assert_eq!(table.ino_for(&FsPath::root(), Kind::File), ROOT_INO);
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
    fn notes_cover_every_folder_above_a_removed_path_except_the_root() {
        let mut table = InodeTable::new(p("/mnt"));
        table.note_emptied_above(&p("/mnt/a/b/f"), None);
        assert!(table.is_noted_emptied(&p("/mnt/a")));
        assert!(table.is_noted_emptied(&p("/mnt/a/b")));
        assert!(!table.is_noted_emptied(&p("/mnt")));
        assert!(!table.is_noted_emptied(&p("/")));
        assert!(!table.is_noted_emptied(&p("/mnt/a/b/f")));
        assert_eq!(table.emptied_children(&p("/mnt/a")), vec![p("/mnt/a/b")]);
    }

    #[test]
    fn a_path_on_the_server_drops_the_notes_on_it_and_above_it() {
        let mut table = InodeTable::new(FsPath::root());
        table.note_emptied_above(&p("/a/b/c/f"), None);
        table.forget_emptied_up_to(&p("/a/b"));
        assert!(!table.is_noted_emptied(&p("/a")));
        assert!(!table.is_noted_emptied(&p("/a/b")));
        assert!(table.is_noted_emptied(&p("/a/b/c")));
    }

    #[test]
    fn a_move_notes_only_the_folders_it_left() {
        let mut table = InodeTable::new(FsPath::root());
        table.note_emptied_above(&p("/a/b/f"), Some(&p("/a/c/f")));
        assert!(table.is_noted_emptied(&p("/a/b")));
        assert!(!table.is_noted_emptied(&p("/a")));
    }

    #[test]
    fn a_local_folder_listed_on_the_server_becomes_a_server_folder() {
        let mut table = InodeTable::new(FsPath::root());
        let folder = table.add_local(&p("/d"), Kind::Dir, Origin::LocalFolder);
        let file = table.add_local(&p("/f"), Kind::File, Origin::PendingCreate);
        table.mark_folder_on_server(&p("/d"));
        table.mark_folder_on_server(&p("/f"));
        assert_eq!(table.get(folder).unwrap().origin, Origin::Server);
        assert_eq!(table.local_children(&FsPath::root()), vec![file]);
    }

    #[test]
    fn a_file_landing_inside_clears_the_notes_above_it() {
        let mut table = InodeTable::new(FsPath::root());
        table.note_emptied_above(&p("/a/b/f"), None);
        table.note_emptied_above(&p("/c/f"), None);
        table.mark_on_server(&p("/a/b/g"));
        assert!(!table.is_noted_emptied(&p("/a")));
        assert!(!table.is_noted_emptied(&p("/a/b")));
        assert!(table.is_noted_emptied(&p("/c")));
    }

    #[test]
    fn a_folder_rename_moves_the_notes_below_it_and_drops_the_replaced_ones() {
        let mut table = InodeTable::new(FsPath::root());
        table.ino_for(&p("/d"), Kind::Dir);
        table.note_emptied_above(&p("/d/x/f"), None);
        table.note_emptied_above(&p("/e/y/f"), None);
        table.rename(&p("/d"), &p("/e"));
        assert!(table.is_noted_emptied(&p("/e/x")));
        assert!(!table.is_noted_emptied(&p("/e")));
        assert!(!table.is_noted_emptied(&p("/d")));
        assert!(!table.is_noted_emptied(&p("/d/x")));
        assert!(!table.is_noted_emptied(&p("/e/y")));
    }

    #[test]
    fn removing_a_local_folder_forgets_its_note() {
        let mut table = InodeTable::new(FsPath::root());
        table.note_emptied_above(&p("/a/f"), None);
        table.add_local(&p("/a"), Kind::Dir, Origin::LocalFolder);
        table.remove_local(&p("/a"));
        assert!(!table.is_noted_emptied(&p("/a")));
    }

    #[test]
    fn a_folder_with_an_emptied_folder_below_it_is_not_empty() {
        let mut table = InodeTable::new(FsPath::root());
        table.note_emptied_above(&p("/a/b/f"), None);
        assert!(table.has_local_descendants(&p("/a")));
        assert!(!table.has_local_descendants(&p("/a/b")));
        assert!(table.take_emptied(&p("/a/b")));
        assert!(!table.take_emptied(&p("/a/b")));
        assert!(!table.has_local_descendants(&p("/a")));
    }

    #[test]
    fn local_only_entries_drop_where_the_server_wins_or_their_folder_went() {
        let mut table = InodeTable::new(FsPath::root());
        table.ino_for(&p("/d"), Kind::Dir);
        let ds_store = table.add_local(&p("/d/.DS_Store"), Kind::File, Origin::LocalOnly);
        let trashes = table.add_local(&p("/d/.Trashes"), Kind::Dir, Origin::LocalOnly);
        let trashed = table.add_local(&p("/d/.Trashes/x"), Kind::File, Origin::LocalOnly);
        table.add_local(&p("/new"), Kind::Dir, Origin::LocalFolder);
        table.add_local(&p("/new/._a"), Kind::File, Origin::LocalOnly);
        assert_eq!(
            table.server_folders_holding_local_only(&FsPath::root()),
            BTreeSet::from([p("/d")]),
            "a local folder is not the server's to remove"
        );

        assert_eq!(
            table.drop_local_only_at(&p("/d/.Trashes")),
            [trashes, trashed]
        );
        assert!(
            table.drop_local_only_at(&p("/d")).is_empty(),
            "a server folder"
        );
        assert_eq!(table.drop_local_only_below(&p("/d")), [ds_store]);
        assert!(table.get(ds_store).unwrap().orphaned);
        assert!(table.local_children(&p("/d")).is_empty());
        assert!(table.find(&p("/new/._a")).is_some());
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
