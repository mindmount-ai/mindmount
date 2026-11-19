//! `NFSFileSystem` over `MountCore` (spec "The adapter"). NFS file ids are the core's inode
//! numbers, which are never reused during a mount. The vendored server runs every request
//! on its own tokio task, so a slow request never blocks another.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use mindmount_nfs::nfs::{cookieverf3, fattr3, fileid3, filename3, nfspath3, nfsstat3, sattr3};
use mindmount_nfs::vfs::{CreateHow, DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

use super::attrs::fattr_of;
use super::errors::{nfsstat_of, nfsstat_of_id};
use super::listings::Listings;
use super::sessions::Sessions;
use crate::attr::{Ino, Lookup, ROOT_INO};
use crate::core::{Binding, MountCore, VirtualNode};
use crate::errno::Errno;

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

    /// The read sessions, whose counters the tests read.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// The inode a file id names. One with no inode, or an orphaned one (a removed file or
    /// local folder, a path that changed kind), is a stale file handle.
    fn known(&self, id: fileid3) -> Result<Ino, nfsstat3> {
        let ino = Ino(id);
        match self.core.binding(ino) {
            Binding::Live { .. } | Binding::Virtual(_) => Ok(ino),
            Binding::Orphaned | Binding::Unknown => Err(nfsstat3::NFS3ERR_STALE),
        }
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

    /// What answers a change request until the backend writes: the trait asks for `ROFS` on a
    /// read-only file system.
    fn refuse_change(&self) -> nfsstat3 {
        if self.core.inner.config.read_only {
            nfsstat3::NFS3ERR_ROFS
        } else {
            nfsstat3::NFS3ERR_NOTSUPP
        }
    }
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
    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let folder = self.known(dirid)?;
        match name_of(filename)? {
            "." => Ok(dirid),
            ".." => Ok(self.core.parent_ino(folder).0),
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
        Ok(fattr_of(&attr))
    }

    async fn setattr(&self, _id: fileid3, _setattr: sattr3) -> Result<fattr3, nfsstat3> {
        Err(self.refuse_change())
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

    async fn write(&self, _id: fileid3, _offset: u64, _data: &[u8]) -> Result<fattr3, nfsstat3> {
        Err(self.refuse_change())
    }

    async fn create(
        &self,
        _dirid: fileid3,
        _filename: &filename3,
        _how: CreateHow,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(self.refuse_change())
    }

    async fn mkdir(
        &self,
        _dirid: fileid3,
        _dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(self.refuse_change())
    }

    async fn remove(&self, _dirid: fileid3, _filename: &filename3) -> Result<(), nfsstat3> {
        Err(self.refuse_change())
    }

    async fn rename(
        &self,
        _from_dirid: fileid3,
        _from_filename: &filename3,
        _to_dirid: fileid3,
        _to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        Err(self.refuse_change())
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
                attr: fattr_of(&item.attr),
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
