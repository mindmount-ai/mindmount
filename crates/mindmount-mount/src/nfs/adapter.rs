//! `NFSFileSystem` over `MountCore` (spec "The adapter"). NFS file ids are the core's inode
//! numbers, which are never reused during a mount. The vendored server runs every request
//! on its own tokio task, so a slow request never blocks another. Changes go through the
//! sessions (spec "Write sessions"): a file is saved when its writes go quiet, or before it
//! is renamed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use mindmount_nfs::nfs::{
    cookieverf3, fattr3, fileid3, filename3, nfspath3, nfsstat3, sattr3, set_size3,
};
use mindmount_nfs::vfs::{CreateHow, DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

use super::attrs::{fattr_of, whole_second};
use super::errors::{nfsstat_of, nfsstat_of_id};
use super::listings::Listings;
use super::sessions::Sessions;
use crate::attr::{Attr, Ino, Kind, Lookup, OpenMode, ROOT_INO};
use crate::core::{Binding, MountCore, ShutdownReport, VirtualNode};
use crate::errno::Errno;
use crate::shutdown_order::ShutdownCore;

/// The NFS backend's file system. Cheap to clone: the runner keeps one after giving one to
/// the listener.
#[derive(Clone)]
pub struct NfsMount {
    core: MountCore,
    sessions: Sessions,
    listings: Listings,
    renderings: Arc<Mutex<HashMap<Ino, Rendering>>>,
    /// How long a session, a listing snapshot or a read pass stays without a request.
    idle: Duration,
}

/// A virtual file's text, rendered at a `GETATTR` and served by the `READ`s that follow: the
/// client asks for attributes at each open, so the size it holds and the bytes agree. The
/// vendored server also asks for attributes before every `READ`, so while a read pass is
/// under way (a `READ` that did not reach the end, within the idle time) a `GETATTR` keeps
/// the text: the errors file is a ring buffer, and a new rendering would shift its lines
/// under the reader.
struct Rendering {
    text: Bytes,
    /// The last `READ` of an unfinished pass.
    reading_at: Option<Instant>,
}

impl NfsMount {
    /// `save_idle` is how long a session or a listing snapshot stays without a request.
    pub fn new(core: MountCore, save_idle: Duration) -> NfsMount {
        NfsMount {
            sessions: Sessions::new(core.clone(), save_idle),
            listings: Listings::new(save_idle),
            core,
            renderings: Arc::default(),
            idle: save_idle,
        }
    }

    /// The sessions, whose counters the tests read.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// Spec "Write sessions", "Shutdown": the core saves every live write and sends the
    /// queue, as on FUSE; then every session is released (nothing is left to save) and the
    /// listings dropped.
    pub async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        self.sessions.stop().await;
        let report = self.core.shutdown(deadline).await;
        self.sessions.release_all().await;
        self.listings.clear();
        report
    }

    /// The inode a file id names. One with no inode, or an orphaned one (a removed file or
    /// local folder, a path that changed kind), is a stale file handle, except a file
    /// deleted while open, until the client removes its silly-rename name.
    fn known(&self, id: fileid3) -> Result<Ino, nfsstat3> {
        let ino = Ino(id);
        match self.core.binding(ino) {
            Binding::Live { .. } | Binding::Virtual(_) => Ok(ino),
            Binding::Orphaned if self.sessions.is_held(ino) => Ok(ino),
            Binding::Orphaned | Binding::Unknown => Err(nfsstat3::NFS3ERR_STALE),
        }
    }

    /// The inode this mount knows at `name` in `folder`, and its kind, with no request: a
    /// file with a session was looked up before.
    fn known_child(&self, folder: Ino, name: &str) -> Option<(Ino, Kind)> {
        let path = self.core.child_path(folder, name).ok()?;
        let inodes = self.core.inner.inodes.lock();
        let ino = inodes.find(&path)?;
        Some((ino, inodes.get(ino)?.kind))
    }

    /// Spec "Deleting an open file": the client renamed `name` to `silly_name` because a
    /// program deleted it while open. The file is held (its sessions stay, its id keeps
    /// answering) and unlinked in the core, as `rm` of an open file on FUSE: a delete is
    /// queued and nothing of it is ever saved.
    async fn delete_open_file(
        &self,
        folder: Ino,
        name: &str,
        silly_folder: Ino,
        silly_name: &str,
    ) -> Result<(), nfsstat3> {
        let ino = match self.core.lookup(folder, name).await.map_err(nfsstat_of)? {
            Lookup::Found(entry) => entry.attr.ino,
            Lookup::NotFound { .. } => return Err(nfsstat3::NFS3ERR_NOENT),
        };
        self.sessions.hold(ino, silly_folder, silly_name).await;
        if let Err(errno) = self.core.unlink(folder, name).await {
            self.sessions.unhold(ino);
            return Err(nfsstat_of(errno));
        }
        Ok(())
    }

    /// `CREATE` of a name that exists: `UNCHECKED` opens the file for writing, cut to 0
    /// only when the request sets the size to 0; anything else is `NFS3ERR_EXIST`.
    async fn create_existing(&self, existing: Attr, how: CreateHow) -> Result<Attr, Errno> {
        let ino = existing.ino;
        match how {
            CreateHow::Unchecked(attrs) if existing.kind != Kind::Dir => match attrs.size {
                set_size3::size(0) => self.sessions.set_size(ino, 0).await,
                _ => {
                    self.sessions.open_write(ino).await?;
                    Ok(self.core.getattr(ino).await?.attr)
                }
            },
            _ => Err(Errno::EEXIST),
        }
    }

    /// The NFS attributes of `attr`, a folder's with its folder time.
    fn fattr(&self, attr: &Attr) -> fattr3 {
        let mut attr = *attr;
        if attr.kind == Kind::Dir {
            attr.mtime = self.folder_time(attr.ino, attr.mtime);
        }
        fattr_of(&attr)
    }

    /// Spec "What the client caches": the NFS client keeps a folder's names, its "not
    /// found" answers and its listing until the folder's modification time changes, not for
    /// `actimeo`. While the feed vouches for the folder, every change to its names reaches
    /// this mount, so the folder answers with the later of its own time (which this mount's
    /// changes move) and the last change of its names the mount saw: a time that stays put
    /// while nothing changes, so tools that compare folder times see none. Otherwise the
    /// mount would not learn of a name the client stopped asking for, so the folder answers
    /// with the current whole second and the client asks again after each `actimeo`. The
    /// status folder never changes.
    fn folder_time(&self, ino: Ino, mtime: SystemTime) -> SystemTime {
        if VirtualNode::from_ino(ino).is_some() {
            return mtime;
        }
        if !self.core.feed_vouches_for_folder(ino) {
            return whole_second(SystemTime::now());
        }
        self.core
            .names_changed_at(ino)
            .map_or(mtime, |changed| changed.max(mtime))
    }

    /// The text a `GETATTR` of a virtual file answers for: a new rendering, unless a read
    /// pass is under way.
    fn rendering_for_getattr(&self, file: VirtualNode) -> Bytes {
        let mut renderings = self.renderings.lock().unwrap();
        if let Some(kept) = renderings.get(&file.ino())
            && kept.reading_at.is_some_and(|at| at.elapsed() < self.idle)
        {
            return kept.text.clone();
        }
        let text = Bytes::from(self.core.render_virtual_file(file));
        renderings.insert(
            file.ino(),
            Rendering {
                text: text.clone(),
                reading_at: None,
            },
        );
        text
    }

    /// One `READ` of a virtual file from its kept text (a new rendering if none is kept). A
    /// `READ` short of the end keeps the pass going.
    fn read_virtual(&self, file: VirtualNode, offset: u64, count: u32) -> (Vec<u8>, bool) {
        let mut renderings = self.renderings.lock().unwrap();
        let rendering = renderings.entry(file.ino()).or_insert_with(|| Rendering {
            text: Bytes::from(self.core.render_virtual_file(file)),
            reading_at: None,
        });
        let (bytes, eof) = slice_of(&rendering.text, offset, count);
        rendering.reading_at = (!eof).then(Instant::now);
        (bytes, eof)
    }
}

impl ShutdownCore for NfsMount {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        NfsMount::shutdown(self, deadline).await
    }
}

/// Spec "Deleting an open file": the names NFS clients give a file deleted while open.
/// Linux (`fs/nfs/dir.c`, `nfs_sillyrename`): `.nfs` then hex digits (the file id and a
/// counter). macOS (`nfs_vnops.c`, `nfs_sillyrename`): `.nfs.` then hex, `.`, hex.
pub(crate) fn is_silly_rename_name(name: &str) -> bool {
    let all_hex =
        |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit());
    if let Some(groups) = name.strip_prefix(".nfs.") {
        return groups
            .split_once('.')
            .is_some_and(|(first, second)| all_hex(first) && all_hex(second));
    }
    name.strip_prefix(".nfs").is_some_and(all_hex)
}

/// A virtual file (`/.mindmount/status`, `errors`); the status folder is served as any other.
fn virtual_file(ino: Ino) -> Option<VirtualNode> {
    VirtualNode::from_ino(ino).filter(|node| *node != VirtualNode::StatusDir)
}

/// Server names are UTF-8; a name that is not cannot exist there (as on FUSE).
fn name_of(name: &filename3) -> Result<&str, nfsstat3> {
    std::str::from_utf8(name).map_err(|_| nfsstat_of(Errno::EINVAL))
}

/// Up to `count` bytes of `bytes` from `offset`, and whether they reach its end.
fn slice_of(bytes: &Bytes, offset: u64, count: u32) -> (Vec<u8>, bool) {
    let start = usize::try_from(offset).map_or(bytes.len(), |start| start.min(bytes.len()));
    let end = start
        .saturating_add(usize::try_from(count).unwrap_or(usize::MAX))
        .min(bytes.len());
    (bytes[start..end].to_vec(), end == bytes.len())
}

#[async_trait]
impl NFSFileSystem for NfsMount {
    /// `ReadOnly` with `--read-only`, so `ACCESS` masks the write bits.
    fn capabilities(&self) -> VFSCapabilities {
        if self.core.inner.config.read_only {
            VFSCapabilities::ReadOnly
        } else {
            VFSCapabilities::ReadWrite
        }
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_INO.0
    }

    /// `.` and `..` answer from the inode table: the core looks up real names only.
    /// A held file's silly-rename name answers with the file.
    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let folder = self.known(dirid)?;
        match name_of(filename)? {
            "." => Ok(dirid),
            ".." => Ok(self.core.parent_ino(folder).0),
            name if let Some(held) = self.sessions.held_at(folder, name) => Ok(held.0),
            name => match self.core.lookup(folder, name).await.map_err(nfsstat_of)? {
                Lookup::Found(entry) => Ok(entry.attr.ino.0),
                Lookup::NotFound { .. } => Err(nfsstat3::NFS3ERR_NOENT),
            },
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let ino = self.known(id)?;
        let mut attr = self.core.getattr(ino).await.map_err(nfsstat_of_id)?.attr;
        if let Some(file) = virtual_file(ino) {
            attr.size = self.rendering_for_getattr(file).len() as u64;
        }
        Ok(self.fattr(&attr))
    }

    /// The size goes through the file's write session; mode, owner and times are accepted
    /// and not stored, as on FUSE (git's `0444` object files write normally).
    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let ino = self.known(id)?;
        if self.core.inner.config.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let attr = match setattr.size {
            set_size3::size(size) => self.sessions.set_size(ino, size).await,
            set_size3::Void => self.core.getattr(ino).await.map(|entry| entry.attr),
        };
        Ok(self.fattr(&attr.map_err(nfsstat_of_id)?))
    }

    /// A short read is the end of the file: the core fills every read up to the end.
    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let ino = self.known(id)?;
        if let Some(file) = virtual_file(ino) {
            return Ok(self.read_virtual(file, offset, count));
        }
        let bytes = self
            .sessions
            .read(ino, offset, count)
            .await
            .map_err(nfsstat_of_id)?;
        let eof = u64::try_from(bytes.len()).is_ok_and(|len| len < u64::from(count));
        Ok((bytes.to_vec(), eof))
    }

    /// Through the file's write session (spec "Write sessions").
    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let ino = self.known(id)?;
        let attr = self
            .sessions
            .write(ino, offset, Bytes::copy_from_slice(data))
            .await
            .map_err(nfsstat_of_id)?;
        Ok(self.fattr(&attr))
    }

    /// Spec "`CREATE`": the name is looked up first, as the kernel does before a FUSE
    /// `create`. A new name is the core's `create` (`O_EXCL` for `EXCLUSIVE`, so the
    /// immediate-claim list works as on Linux), and its handle becomes the file's write
    /// session.
    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        how: CreateHow,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let folder = self.known(dirid)?;
        let name = name_of(filename)?;
        let attr = match self.core.lookup(folder, name).await.map_err(nfsstat_of)? {
            Lookup::Found(existing) => self.create_existing(existing.attr, how).await,
            Lookup::NotFound { .. } => {
                let mode = OpenMode {
                    write: true,
                    exclusive: matches!(how, CreateHow::Exclusive),
                    ..OpenMode::default()
                };
                match self.core.create(folder, name, mode).await {
                    Ok((entry, opened)) => {
                        self.sessions.adopt(entry.attr.ino, opened.fh).await;
                        Ok(entry.attr)
                    }
                    Err(errno) => Err(errno),
                }
            }
        };
        let attr = attr.map_err(nfsstat_of)?;
        Ok((attr.ino.0, self.fattr(&attr)))
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let folder = self.known(dirid)?;
        let entry = self
            .core
            .mkdir(folder, name_of(dirname)?)
            .await
            .map_err(nfsstat_of)?;
        Ok((entry.attr.ino.0, self.fattr(&entry.attr)))
    }

    /// `REMOVE` and `RMDIR`: the core's `unlink`, or `rmdir` for a folder, then the file's
    /// sessions are released with no save (the core discards an unlinked file's buffer). A
    /// held file's silly-rename name is only released: the file was unlinked at the rename.
    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = name_of(filename)?;
        // Before the folder's check: after `rm -rf` of the folder around an open file, the
        // folder is gone when the client removes the file's silly-rename name at its close.
        if let Some(held) = self.sessions.held_at(Ino(dirid), name) {
            self.sessions.release(held).await;
            return Ok(());
        }
        let folder = self.known(dirid)?;
        let known = self.known_child(folder, name);
        let removed = match self.core.unlink(folder, name).await {
            Err(Errno::EISDIR) => self.core.rmdir(folder, name).await,
            unlinked => unlinked,
        };
        removed.map_err(nfsstat_of)?;
        if let Some((ino, _)) = known {
            self.sessions.release(ino).await;
        }
        Ok(())
    }

    /// Spec "`RENAME`": the source is saved first (its write session closed; for a folder,
    /// the sessions below it), so `write tmp; rename tmp target` saves and then renames, as
    /// on Linux. A replaced target's sessions are released with no save: its inode is an
    /// orphan, and its id answers `NFS3ERR_STALE`. A silly-rename target is the client
    /// deleting an open file.
    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let from_folder = self.known(from_dirid)?;
        let to_folder = self.known(to_dirid)?;
        let (from, to) = (name_of(from_filename)?, name_of(to_filename)?);
        if is_silly_rename_name(to) {
            return self
                .delete_open_file(from_folder, from, to_folder, to)
                .await;
        }
        let source = self.known_child(from_folder, from);
        match source {
            Some((_, Kind::Dir)) => {
                if let Ok(path) = self.core.child_path(from_folder, from) {
                    self.sessions.save_below(&path).await;
                }
            }
            Some((ino, _)) => self.sessions.save(ino).await,
            None => {}
        }
        let replaced = self.known_child(to_folder, to);
        self.core
            .rename(from_folder, from, to_folder, to, false)
            .await
            .map_err(nfsstat_of)?;
        if let Some((target, _)) = replaced
            && source.is_none_or(|(ino, _)| ino != target)
        {
            self.sessions.release(target).await;
        }
        Ok(())
    }

    /// Spec "Listings": pages of a snapshot, the core's offsets as cookies, `.` and `..`
    /// included as the core lists them.
    async fn readdir(
        &self,
        dirid: fileid3,
        cookie: u64,
        verifier: cookieverf3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let folder = self.known(dirid)?;
        let page = self
            .listings
            .page(&self.core, folder, cookie, verifier, max_entries)
            .await
            .map_err(nfsstat_of_id)?;
        let entries = page
            .items
            .into_iter()
            .map(|item| DirEntry {
                fileid: item.attr.ino.0,
                attr: self.fattr(&item.attr),
                name: item.name.into_bytes().into(),
                cookie: item.offset,
            })
            .collect();
        Ok(ReadDirResult {
            entries,
            end: page.end,
            verifier: page.verifier,
        })
    }

    /// Symlinks cannot be created, as on FUSE (`EPERM`).
    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_PERM)
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        let ino = self.known(id)?;
        let target = self.core.readlink(ino).await.map_err(nfsstat_of_id)?;
        Ok(target.into_bytes().into())
    }
}

#[cfg(test)]
mod tests {
    use super::is_silly_rename_name;

    #[test]
    fn linux_silly_rename_names_are_recognised() {
        // `nfs_sillyrename`: ".nfs%0*llx%0*x", the file id then a counter, zero-padded.
        assert!(is_silly_rename_name(".nfs0000000000000001000000a1"));
        assert!(is_silly_rename_name(".nfs000000000012d68700000003"));
        // Older kernels printed shorter hex.
        assert!(is_silly_rename_name(".nfs1b2c"));
    }

    #[test]
    fn macos_silly_rename_names_are_recognised() {
        // `nfs_sillyrename`: ".nfs.%08x.%04x".
        assert!(is_silly_rename_name(".nfs.00000001.04d2"));
        assert!(is_silly_rename_name(".nfs.0012abcd.ffff"));
    }

    #[test]
    fn other_names_are_not_silly_renames() {
        for name in [
            ".nfs",
            ".nfs.",
            ".nfsrc",
            ".nfs12g4",
            ".nfs.0001",
            ".nfs.0001.",
            ".nfs..04d2",
            ".nfs.00000001.04d2.1",
            ".nfs.zz.11",
            "nfs0001",
            "a.nfs0001",
            ".NFS0001",
        ] {
            assert!(!is_silly_rename_name(name), "{name}");
        }
    }
}
