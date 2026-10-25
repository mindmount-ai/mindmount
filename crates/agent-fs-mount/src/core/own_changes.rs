//! This mount's own changes on the server, applied to every cache in one fixed order.

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

use super::MountCore;
use crate::attr::Ino;
use crate::meta::Scope;

/// A change this mount just made on the server (or, for a local folder, only here).
pub(crate) enum OwnChange {
    /// An exclusive create: the empty file is on the server now.
    Created { meta: EntryMeta },
    /// An upload of the file's content.
    Wrote { meta: EntryMeta },
    /// The file was deleted on the server.
    Removed,
    /// The path and everything below it moved to `to` on the server.
    Moved { to: FsPath },
    /// A folder that exists only in this mount was renamed to `to`.
    MovedLocalFolder { to: FsPath },
}

impl OwnChange {
    /// Implicit folders above a created, removed or moved path may appear or vanish with it;
    /// an upload changes only the file.
    fn reaches_folders_above(&self) -> bool {
        !matches!(self, Self::Wrote { .. })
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
    /// inodes, metadata, the folders above, subtree reads, then the file table.
    pub(crate) fn apply_own_change(&self, path: &FsPath, change: OwnChange) {
        let changed: Vec<FsPath> = std::iter::once(path.clone())
            .chain(change.destination().cloned())
            .collect();
        let reaches_folders_above = change.reaches_folders_above();
        let orphaned = self.apply_to_inodes(path, &change);
        {
            let mut meta = self.inner.meta.lock().unwrap();
            match change {
                OwnChange::Created { meta: record } | OwnChange::Wrote { meta: record } => {
                    meta.put_own(path.clone(), record);
                }
                OwnChange::Removed => {
                    meta.own_change(path, Scope::Path);
                }
                OwnChange::Moved { .. } | OwnChange::MovedLocalFolder { .. } => {
                    for moved in &changed {
                        meta.own_change(moved, Scope::Subtree);
                    }
                }
            }
            if reaches_folders_above {
                for changed_path in &changed {
                    for ancestor in changed_path.ancestors() {
                        meta.own_change(&ancestor, Scope::Path);
                    }
                }
            }
        }
        for changed_path in &changed {
            self.invalidate_snapshots(changed_path);
        }
        if let Some(ino) = orphaned {
            self.forget_orphaned_file(ino);
        }
    }

    /// Returns the inode the change orphaned, if any.
    fn apply_to_inodes(&self, path: &FsPath, change: &OwnChange) -> Option<Ino> {
        match change {
            OwnChange::Created { meta } | OwnChange::Wrote { meta } => {
                self.inner.inodes.lock().unwrap().mark_on_server(path);
                // Assigns the inode and remembers the attributes an orphan reports later.
                self.attr_of(path, meta);
                None
            }
            OwnChange::Removed => self.inner.inodes.lock().unwrap().detach(path),
            OwnChange::Moved { to } => {
                let mut inodes = self.inner.inodes.lock().unwrap();
                // The server now has `to`, so a folder made by `mkdir` above it exists there
                // too and must be listed from the server (else the moved entry is hidden).
                inodes.mark_on_server(to);
                inodes.rename(path, to)
            }
            OwnChange::MovedLocalFolder { to } => {
                self.inner.inodes.lock().unwrap().rename(path, to)
            }
        }
    }

    /// This mount changed `path`: a subtree read taken before the change would hide it.
    /// A snapshot rooted at or below `path` is dropped; one that covers `path` keeps
    /// answering for every folder the change did not touch.
    fn invalidate_snapshots(&self, path: &FsPath) {
        let freshness = self.inner.config.metadata_freshness;
        let mut snapshots = self.inner.snapshots.lock().unwrap();
        snapshots
            .published
            .retain(|snapshot| !snapshot.root.is_same_or_descendant_of(path));
        for snapshot in snapshots
            .published
            .iter()
            .filter(|snapshot| snapshot.covers(path))
        {
            snapshot.invalidate(path);
        }
        snapshots
            .own_changes
            .retain(|(at, _)| at.elapsed() < freshness);
        snapshots
            .own_changes
            .push((std::time::Instant::now(), path.clone()));
    }
}
