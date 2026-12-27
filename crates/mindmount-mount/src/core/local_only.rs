//! Spec "Local-only names": entries whose name matches `local_only_names` (`.DS_Store`,
//! `._*`, `.Trashes`, ...), or that lie below a folder with such a name, live in this mount's
//! own work folder for the mount's life. They make no request, never enter the queue, and
//! appear in their folder's listings on this mount only. A file's content is the plain file
//! `local/<ino>`; a folder has no content on disk. The inode table is the only place their
//! paths live, so a rename of a folder above them carries them with no file moved.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use mindmount_proto::path::FsPath;

use crate::attr::{Attr, Entry, Fh, Ino, Kind, Lookup, OpenMode, Opened};
use crate::errno::Errno;
use crate::inodes::Origin;
use crate::names::segments_below_root;

use super::{Handle, MountCore};

/// The folder inside this mount's own work folder that holds local-only files' content.
pub(super) const LOCAL_DIR_NAME: &str = "local";

/// Where a new entry goes, by its name (`MountCore::check_create_name`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placement {
    /// The server, as any entry.
    Server,
    /// This mount only.
    LocalOnly,
}

impl MountCore {
    fn local_content_path(&self, ino: Ino) -> PathBuf {
        self.inner
            .work_dir
            .path()
            .join(LOCAL_DIR_NAME)
            .join(ino.0.to_string())
    }

    /// Whether this mount has local-only names at all. Without them (the FUSE default) no
    /// entry is ever local-only, so the checks below answer at once, with no lock.
    pub(super) fn keeps_local_only_names(&self) -> bool {
        !self.inner.config.local_only_names.is_empty()
    }

    /// Whether `ino` is a local-only entry (named or orphaned).
    pub(crate) fn is_local_only(&self, ino: Ino) -> bool {
        if !self.keeps_local_only_names() {
            return false;
        }
        self.inner
            .inodes
            .lock()
            .get(ino)
            .is_some_and(|inode| inode.origin == Origin::LocalOnly)
    }

    /// A server entry with a local-only name is never written (`EPERM`): this mount would
    /// never save it.
    pub(super) fn refuse_server_local_only(&self, ino: Ino) -> Result<(), Errno> {
        if !self.keeps_local_only_names() {
            return Ok(());
        }
        let path = {
            let inodes = self.inner.inodes.lock();
            match inodes.get(ino) {
                Some(inode) if inode.origin == Origin::Server && !inode.orphaned => {
                    inode.path.clone()
                }
                _ => return Ok(()),
            }
        };
        if self.has_local_only_name(&path) {
            return Err(Errno::EPERM);
        }
        Ok(())
    }

    /// Whether the server has an entry at `path`, not hidden by a queued delete: a local-only
    /// entry is never created over one. A fresh record answers yes; a path with neither a
    /// record nor a server inode answers no; both with no request (Finder's `.DS_Store`
    /// writes stay free). A server inode without a fresh record is asked about (`stat`): the
    /// entry may be gone since, and then the name is free.
    async fn server_has(&self, path: &FsPath) -> Result<bool, Errno> {
        if self.inner.group_commit.hides(path) {
            return Ok(false);
        }
        if self.inner.meta.lock().fresh(path).is_some() {
            return Ok(true);
        }
        let server_inode = self
            .inner
            .inodes
            .lock()
            .get_at(path)
            .is_some_and(|inode| inode.origin != Origin::LocalOnly);
        if !server_inode {
            return Ok(false);
        }
        Ok(self.fetch_meta(path).await?.is_some())
    }

    /// `create` of a local-only name. A server entry with the name is never written (`EPERM`,
    /// or `EEXIST` for an exclusive create); a local-only file already there is opened.
    pub(super) async fn create_local_only(
        &self,
        path: &FsPath,
        mode: OpenMode,
    ) -> Result<(Entry, Opened), Errno> {
        if self.server_has(path).await? {
            return Err(if mode.exclusive {
                Errno::EEXIST
            } else {
                Errno::EPERM
            });
        }
        // Found or added under one lock, so two exclusive creates cannot both succeed.
        let (ino, created) = {
            let mut inodes = self.inner.inodes.lock();
            let existing = inodes.find(path).and_then(|ino| {
                let inode = inodes.get(ino)?;
                (inode.origin == Origin::LocalOnly).then_some((ino, inode.kind))
            });
            match existing {
                Some(_) if mode.exclusive => return Err(Errno::EEXIST),
                Some((_, Kind::Dir)) => return Err(Errno::EISDIR),
                Some((ino, _)) => (ino, false),
                None => (inodes.add_local(path, Kind::File, Origin::LocalOnly), true),
            }
        };
        let truncate = created || mode.truncate;
        let file = self.open_local_content(ino, path, truncate)?;
        let fh = self.insert_handle(Handle::LocalOnly {
            ino,
            file: Arc::new(file),
        });
        if created {
            self.set_new_file_executable(ino, mode);
            self.note_change_above(path);
        }
        let attr = self.local_only_attr(ino, Kind::File);
        Ok((self.entry(attr), Opened::fresh(fh)))
    }

    /// `mkdir` of a local-only name: no `stat` unless a server inode is there, as for
    /// `create`.
    pub(super) async fn mkdir_local_only(&self, path: &FsPath) -> Result<Entry, Errno> {
        if self.server_has(path).await? {
            return Err(Errno::EEXIST);
        }
        let ino = {
            let mut inodes = self.inner.inodes.lock();
            let taken = inodes
                .get_at(path)
                .is_some_and(|inode| inode.origin != Origin::Server);
            if taken {
                return Err(Errno::EEXIST);
            }
            let ino = inodes.add_local(path, Kind::Dir, Origin::LocalOnly);
            inodes.note_change_in(path, SystemTime::now());
            ino
        };
        self.note_change_above(path);
        Ok(self.entry(self.local_attr(ino, Kind::Dir, 0)))
    }

    /// A name in a local-only folder that has no local entry is absent: the server has
    /// nothing below a name it does not have.
    pub(super) fn lookup_in_local_only_folder(&self, path: &FsPath) -> Option<Lookup> {
        if !self.keeps_local_only_names() {
            return None;
        }
        let folder = path.parent()?;
        let in_local_only = self
            .inner
            .inodes
            .lock()
            .get_at(&folder)
            .is_some_and(|inode| inode.origin == Origin::LocalOnly);
        in_local_only.then_some(Lookup::NotFound {
            cache_for: self.inner.config.negative_ttl,
        })
    }

    /// A local-only entry's attributes: a file's size and time from its content on disk.
    pub(super) fn local_only_attr(&self, ino: Ino, kind: Kind) -> Attr {
        if kind != Kind::File {
            return self.local_attr(ino, kind, 0);
        }
        match std::fs::metadata(self.local_content_path(ino)) {
            Ok(meta) => {
                let mtime = meta.modified().unwrap_or_else(|_| SystemTime::now());
                let executable = self.inner.inodes.lock().is_executable(ino);
                Attr::new(ino, kind, meta.len(), mtime, true, executable, self.owner())
            }
            Err(_) => self.local_attr(ino, kind, 0),
        }
    }

    /// `open` of a local-only file: its content, read and written in place. `O_TRUNC` empties
    /// it. A folder is `EISDIR`; an unlinked file's content is gone (`ENOENT`).
    pub(super) fn open_local_only(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        if mode.write || mode.truncate {
            self.check_writable_mount()?;
        }
        let kind = self.inner.inodes.lock().get(ino).ok_or(Errno::ENOENT)?.kind;
        if kind == Kind::Dir {
            return Err(Errno::EISDIR);
        }
        let file = self.existing_local_content(ino)?;
        if mode.truncate {
            file.set_len(0)
                .map_err(|error| self.local_failure(ino, &error))?;
        }
        let fh = self.insert_handle(Handle::LocalOnly {
            ino,
            file: Arc::new(file),
        });
        Ok(Opened::fresh(fh))
    }

    /// `truncate(2)` of a local-only file, through the handle `fh` when the call names one on
    /// it (an unlinked file has no content on disk any more), else on its content.
    pub(super) fn truncate_local_only(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        size: u64,
    ) -> Result<(), Errno> {
        let file = match fh.map(|fh| self.handle(fh)) {
            Some(Ok(Handle::LocalOnly { ino: of, file })) if of == ino => file,
            _ => Arc::new(self.existing_local_content(ino)?),
        };
        file.set_len(size)
            .map_err(|error| self.local_failure(ino, &error))
    }

    /// A local-only file's content on disk, open for reading and writing.
    fn existing_local_content(&self, ino: Ino) -> Result<File, Errno> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.local_content_path(ino))
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => Errno::ENOENT,
                _ => self.local_failure(ino, &error),
            })
    }

    /// `unlink` of a local-only file: out of the inode table, its content removed. Open
    /// handles keep their unlinked file.
    pub(super) fn unlink_local_only(&self, path: &FsPath, ino: Ino) -> Result<(), Errno> {
        let removed = {
            let mut inodes = self.inner.inodes.lock();
            if inodes.get(ino).is_some_and(|inode| inode.kind == Kind::Dir) {
                return Err(Errno::EISDIR);
            }
            inodes.detach(path)
        };
        self.remove_local_content(removed.as_slice());
        Ok(())
    }

    /// `rmdir` of a local-only folder, answered here; `None` for any other path. A folder
    /// holding entries is `ENOTEMPTY`, as anywhere.
    pub(super) fn rmdir_local_only(&self, path: &FsPath) -> Option<Result<(), Errno>> {
        let mut inodes = self.inner.inodes.lock();
        let kind = inodes
            .get_at(path)
            .filter(|inode| inode.origin == Origin::LocalOnly)?
            .kind;
        if kind != Kind::Dir {
            return Some(Err(Errno::ENOTDIR));
        }
        if inodes.has_local_descendants(path) {
            return Some(Err(Errno::ENOTEMPTY));
        }
        inodes.remove_local(path);
        drop(inodes);
        self.note_change_above(path);
        Some(Ok(()))
    }

    /// `rename` where either side is local-only, answered here; `None` when neither is.
    /// Within the local-only side it moves the inodes. Across the boundary it is `EXDEV`, so
    /// `mv` and Finder copy, then delete. A server entry with a local-only name is never
    /// renamed, nor replaced (`EPERM`).
    pub(super) async fn rename_local_only(
        &self,
        from: &FsPath,
        to: &FsPath,
        to_placement: Placement,
        no_replace: bool,
    ) -> Option<Result<(), Errno>> {
        let source = self
            .inner
            .inodes
            .lock()
            .get_at(from)
            .map(|inode| (inode.origin, inode.kind));
        let to_local_only = to_placement == Placement::LocalOnly;
        // The kernel looks a source up before it renames it: no inode, no entry.
        let Some((origin, kind)) = source else {
            let ours = to_local_only || self.has_local_only_name(from);
            return ours.then_some(Err(Errno::ENOENT));
        };
        match origin {
            Origin::LocalOnly if to_local_only => {
                Some(self.move_local_only(from, to, kind, no_replace).await)
            }
            Origin::LocalOnly => Some(Err(Errno::EXDEV)),
            _ if self.has_local_only_name(from) => Some(Err(Errno::EPERM)),
            _ if !to_local_only => None,
            _ => Some(match self.server_has(to).await {
                Ok(true) => Err(Errno::EPERM),
                Ok(false) => Err(Errno::EXDEV),
                Err(errno) => Err(errno),
            }),
        }
    }

    /// Moves the local-only entry `from` (of `kind`) to `to`, replacing a local-only entry
    /// there as `rename(2)` does. A server entry at `to` is never replaced (`EPERM`).
    async fn move_local_only(
        &self,
        from: &FsPath,
        to: &FsPath,
        kind: Kind,
        no_replace: bool,
    ) -> Result<(), Errno> {
        if self.server_has(to).await? {
            return Err(Errno::EPERM);
        }
        let replaced = {
            let mut inodes = self.inner.inodes.lock();
            let target = inodes
                .get_at(to)
                .filter(|inode| inode.origin == Origin::LocalOnly)
                .map(|inode| inode.kind);
            match target {
                None => {}
                Some(_) if no_replace => return Err(Errno::EEXIST),
                Some(Kind::Dir) if kind != Kind::Dir => return Err(Errno::EISDIR),
                Some(target_kind) if target_kind != Kind::Dir && kind == Kind::Dir => {
                    return Err(Errno::ENOTDIR);
                }
                Some(Kind::Dir) if inodes.has_local_descendants(to) => {
                    return Err(Errno::ENOTEMPTY);
                }
                Some(_) => {}
            }
            inodes.rename(from, to)
        };
        self.remove_local_content(replaced.as_slice());
        self.note_change_above(from);
        self.note_change_above(to);
        Ok(())
    }

    /// `path`'s name, or a folder above it below the mount root, is a local-only name.
    fn has_local_only_name(&self, path: &FsPath) -> bool {
        let config = &self.inner.config;
        segments_below_root(&config.root, path)
            .any(|segment| config.local_only_names.matches(segment))
    }

    /// Opens a local-only file's content, creating it if needed; `truncate` empties it.
    fn open_local_content(&self, ino: Ino, path: &FsPath, truncate: bool) -> Result<File, Errno> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(truncate)
            .open(self.local_content_path(ino))
            .map_err(|error| self.buffer_failure(path, &error))
    }

    /// `write` through a local-only handle.
    pub(super) fn write_local_only(
        &self,
        ino: Ino,
        file: &File,
        offset: u64,
        data: &Bytes,
    ) -> Result<(), Errno> {
        file.write_all_at(data, offset)
            .map_err(|error| self.local_failure(ino, &error))
    }

    /// `read` through a local-only handle.
    pub(super) fn read_local_only(
        &self,
        ino: Ino,
        file: &File,
        offset: u64,
        size: u32,
    ) -> Result<Bytes, Errno> {
        super::read::read_at(file, offset, size).map_err(|error| self.local_failure(ino, &error))
    }

    fn local_failure(&self, ino: Ino, error: &io::Error) -> Errno {
        self.buffer_failure(&self.path_for_log(ino), error)
    }

    /// A server entry appeared at `path`: where a local-only entry has the name, the
    /// server's wins and the local one, with everything below it, is dropped.
    pub(super) fn server_entry_wins(&self, path: &FsPath) {
        if !self.keeps_local_only_names() {
            return;
        }
        let dropped = self.inner.inodes.lock().drop_local_only_at(path);
        self.remove_local_content(&dropped);
    }

    /// The server no longer has the folder `folder`: the local-only entries below it go
    /// with it.
    pub(super) fn drop_local_only_below(&self, folder: &FsPath) {
        if !self.keeps_local_only_names() {
            return;
        }
        let dropped = self.inner.inodes.lock().drop_local_only_below(folder);
        self.remove_local_content(&dropped);
    }

    /// Removes the content of local-only files that left the inode table. Their open
    /// handles keep reading and writing the unlinked file.
    pub(super) fn remove_local_content(&self, inos: &[Ino]) {
        for ino in inos {
            match std::fs::remove_file(self.local_content_path(*ino)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => tracing::debug!(?error, ?ino, "local-only content not removed"),
            }
        }
    }
}
