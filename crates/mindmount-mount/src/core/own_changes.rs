//! One command that applies this mount's own change to every cache in a fixed order.

use std::time::Instant;

use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use super::MountCore;
use crate::attr::{Ino, Kind};
use crate::meta::Scope;
use crate::remote::Fresh;

/// A change this mount just made on the server (or, for a local folder, only here).
pub(crate) enum OwnChange {
    /// An exclusive create: the empty file is on the server now.
    Created { meta: Fresh<EntryMeta> },
    /// An upload of the file's content.
    Wrote { meta: Fresh<EntryMeta> },
    /// The file was deleted on the server.
    Removed,
    /// The path and everything below it moved to `to` on the server.
    Moved { to: FsPath },
    /// A folder that exists only in this mount was renamed to `to`.
    MovedLocalFolder { to: FsPath },
}

/// What a change does to the folder listings `rmdir` answers from.
enum ChangeKind {
    Added(FsPath),
    Removed,
}

impl OwnChange {
    /// Implicit folders above a created, removed or moved path may appear or vanish with it;
    /// an upload changes only the file.
    fn reaches_folders_above(&self) -> bool {
        !matches!(self, Self::Wrote { .. })
    }

    /// A server delete or move takes an entry out of the server folders above it; a local
    /// folder's rename changes nothing there.
    fn may_empty_folders_above(&self) -> bool {
        matches!(self, Self::Removed | Self::Moved { .. })
    }

    fn destination(&self) -> Option<&FsPath> {
        match self {
            Self::Moved { to } | Self::MovedLocalFolder { to } => Some(to),
            Self::Created { .. } | Self::Wrote { .. } | Self::Removed => None,
        }
    }
}

impl MountCore {
    /// Brings every cache up to date with this mount's own change of `path`, in one order:
    /// inodes, metadata, the folders above, subtree reads, then the file table. The change is
    /// logged under the metadata lock before published subtree reads are invalidated: a
    /// subtree read installed in between finds it in the log (`SubtreePrefetcher::install`).
    /// Folders the change may have emptied are noted after their records are dropped, so a
    /// record from before the change drops the note (`fetch_meta`) only if it was read just
    /// before that.
    pub(crate) fn apply_own_change(&self, path: &FsPath, change: OwnChange) {
        let destination = change.destination().cloned();
        let changed: Vec<FsPath> = std::iter::once(path.clone())
            .chain(destination.clone())
            .collect();
        let may_empty_folders = change.may_empty_folders_above();
        let moves_a_folder = destination.is_some() && self.is_folder_here(path);
        let change_kind = match &change {
            OwnChange::Removed => ChangeKind::Removed,
            OwnChange::Created { .. } | OwnChange::Wrote { .. } => ChangeKind::Added(path.clone()),
            OwnChange::Moved { to } | OwnChange::MovedLocalFolder { to } => {
                ChangeKind::Added(to.clone())
            }
        };
        let orphaned = self.apply_to_inodes(path, &change);
        self.apply_to_meta(path, change, &changed);
        if may_empty_folders {
            self.inner
                .inodes
                .lock()
                .note_emptied_above(path, destination.as_ref());
        }
        for changed_path in &changed {
            self.inner.prefetcher.invalidate(changed_path);
        }
        // Spec "Folder prefetch": what a recent listing said about either folder describes
        // neither now. Forgotten after the move took effect, so a listing sent before it is
        // never installed.
        if moves_a_folder {
            for changed_path in &changed {
                self.inner.recent_listings.forget(changed_path);
            }
        }
        // A folder listed before this change may hold an entry its listing never had.
        match &change_kind {
            ChangeKind::Added(added) => self.inner.listings.added(added),
            ChangeKind::Removed => self.inner.listings.removed(path),
        }
        if let Some(ino) = orphaned {
            self.forget_orphaned_file(ino);
        }
    }

    /// Whether this mount knows `path` as a folder, by its inode or else its last record.
    fn is_folder_here(&self, path: &FsPath) -> bool {
        let inode_kind = {
            let inodes = self.inner.inodes.lock();
            inodes
                .find(path)
                .and_then(|ino| inodes.get(ino))
                .map(|inode| inode.kind)
        };
        let kind = inode_kind.or_else(|| self.inner.meta.lock().latest(path).map(Kind::of));
        kind == Some(Kind::Dir)
    }

    /// Records and logs the change (and the folders above it) under one metadata lock.
    fn apply_to_meta(&self, path: &FsPath, change: OwnChange, changed: &[FsPath]) {
        let reaches_folders_above = change.reaches_folders_above();
        let mut meta = self.inner.meta.lock();
        // Stamped under the lock, so changes are logged in the order of their times.
        let at = Instant::now();
        match change {
            OwnChange::Created { meta: record } | OwnChange::Wrote { meta: record } => {
                meta.put_own(path.clone(), record, at);
            }
            OwnChange::Removed => meta.own_change(path, Scope::Path, at),
            OwnChange::Moved { .. } | OwnChange::MovedLocalFolder { .. } => {
                for moved in changed {
                    meta.own_change(moved, Scope::Subtree, at);
                }
            }
        }
        if reaches_folders_above {
            for changed_path in changed {
                meta.own_change_above(changed_path, at);
            }
        }
    }

    /// Returns the inode the change orphaned, if any.
    fn apply_to_inodes(&self, path: &FsPath, change: &OwnChange) -> Option<Ino> {
        match change {
            OwnChange::Created { meta } | OwnChange::Wrote { meta } => {
                self.inner.inodes.lock().mark_on_server(path);
                // Assigns the inode and remembers the attributes an orphan reports later.
                self.attr_of(path, meta);
                None
            }
            OwnChange::Removed => self.inner.inodes.lock().detach(path),
            OwnChange::Moved { to } => {
                let mut inodes = self.inner.inodes.lock();
                // The server now has `to`, so a folder made by `mkdir` above it exists there
                // too and must be listed from the server (else the moved entry is hidden).
                inodes.mark_on_server(to);
                inodes.rename(path, to)
            }
            OwnChange::MovedLocalFolder { to } => self.inner.inodes.lock().rename(path, to),
        }
    }
}
