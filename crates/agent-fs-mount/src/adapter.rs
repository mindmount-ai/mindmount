//! Linux only: `fuser::Filesystem` over `MountCore`. Every request that may reach the
//! server is moved onto a tokio task that calls the core and replies from that task
//! (fuser replies are `Send`), so a slow request never blocks another. Directory paging
//! and `releasedir` only touch memory and answer on the FUSE loop thread.

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use fuser::{
    BsdFileFlags, Errno as FuseErrno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, InitFlags, KernelConfig, LockOwner, Notifier, OpenFlags, RenameFlags,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use tokio::runtime::Handle;

use crate::attr::{Attr, Entry, Ino, Kind, Lookup, OpenMode, Opened, SetAttr};
use crate::core::MountCore;
use crate::errno::Errno;
use crate::notify::KernelNotifier;

const BLOCK_SIZE: u32 = 4096;
const SECTOR_BYTES: u64 = 512;
/// Every inode keeps generation 0: inode numbers are never reused within a mount.
const GENERATION: Generation = Generation(0);
/// `inval_inode` offset that drops attributes only (see `KernelNotifier`).
const ATTRIBUTES_ONLY: i64 = -1;
/// The inode number of a negative entry (FUSE caches "not found" for its TTL).
const NEGATIVE_INO: INodeNo = INodeNo(0);
/// Kernel read-ahead asked for at `init`. The kernel never raises it above the value it
/// offers (its block-device read-ahead, 128 KiB by default), so the offer is the usual cap.
const WANTED_MAX_READAHEAD: u32 = 4 * 1024 * 1024;
/// Kernel requests (read-ahead among them) in flight at once; every request is answered
/// from its own tokio task, and `Remote` bounds the requests to the server.
const MAX_BACKGROUND: u16 = 64;

pub struct AgentFs {
    core: MountCore,
    runtime: Handle,
}

impl AgentFs {
    pub fn new(core: MountCore, runtime: Handle) -> Self {
        Self { core, runtime }
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(task);
    }
}

/// The kernel side of `KernelNotifier`; the slot is filled once the session exists.
pub struct FuseNotifier(pub Arc<OnceLock<Notifier>>);

impl KernelNotifier for FuseNotifier {
    fn inval_inode(&self, ino: Ino) {
        if let Some(notifier) = self.0.get()
            && let Err(error) = notifier.inval_inode(INodeNo(ino), ATTRIBUTES_ONLY, 0)
        {
            tracing::debug!(%error, ino, "inval_inode");
        }
    }

    fn inval_entry(&self, parent: Ino, name: &str) {
        if let Some(notifier) = self.0.get()
            && let Err(error) = notifier.inval_entry(INodeNo(parent), OsStr::new(name))
        {
            tracing::debug!(%error, parent, name, "inval_entry");
        }
    }
}

fn fuse_errno(errno: Errno) -> FuseErrno {
    FuseErrno::from_i32(errno.0)
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    }
}

pub(crate) fn file_attr(attr: &Attr) -> FileAttr {
    FileAttr {
        ino: INodeNo(attr.ino),
        size: attr.size,
        blocks: attr.size.div_ceil(SECTOR_BYTES),
        atime: attr.mtime,
        mtime: attr.mtime,
        ctime: attr.mtime,
        crtime: attr.mtime,
        kind: file_type(attr.kind),
        perm: attr.perm,
        nlink: if attr.kind == Kind::Dir { 2 } else { 1 },
        uid: attr.uid,
        gid: attr.gid,
        rdev: 0,
        blksize: BLOCK_SIZE,
        flags: 0,
    }
}

/// A negative entry: inode 0 with a TTL makes the kernel cache "not found".
fn negative_attr() -> FileAttr {
    FileAttr {
        ino: NEGATIVE_INO,
        ..file_attr(&Attr {
            ino: 0,
            kind: Kind::File,
            size: 0,
            mtime: UNIX_EPOCH,
            perm: 0,
            uid: 0,
            gid: 0,
        })
    }
}

pub(crate) fn fopen_flags(opened: &Opened) -> FopenFlags {
    let mut flags = FopenFlags::empty();
    if opened.keep_cache {
        flags |= FopenFlags::FOPEN_KEEP_CACHE;
    }
    if opened.direct_io {
        flags |= FopenFlags::FOPEN_DIRECT_IO;
    }
    flags
}

/// Server names are UTF-8; a name that is not cannot exist there.
fn name_of(name: &OsStr) -> Result<String, Errno> {
    name.to_str().map(str::to_owned).ok_or(Errno::EINVAL)
}

fn reply_empty(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(fuse_errno(errno)),
    }
}

fn reply_entry(reply: ReplyEntry, result: Result<Entry, Errno>) {
    match result {
        Ok(entry) => reply.entry(&entry.ttl, &file_attr(&entry.attr), GENERATION),
        Err(errno) => reply.error(fuse_errno(errno)),
    }
}

fn reply_attr(reply: ReplyAttr, result: Result<Entry, Errno>) {
    match result {
        Ok(entry) => reply.attr(&entry.ttl, &file_attr(&entry.attr)),
        Err(errno) => reply.error(fuse_errno(errno)),
    }
}

impl Filesystem for AgentFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if let Err(kernel_max) = config.set_max_readahead(WANTED_MAX_READAHEAD) {
            let _ = config.set_max_readahead(kernel_max);
        }
        let _ = config.set_max_background(MAX_BACKGROUND);
        config
            .add_capabilities(
                InitFlags::FUSE_ATOMIC_O_TRUNC
                    | InitFlags::FUSE_DO_READDIRPLUS
                    | InitFlags::FUSE_PARALLEL_DIROPS,
            )
            .map_err(|missing| {
                io::Error::other(format!("the kernel lacks FUSE capabilities {missing:?}"))
            })
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.lookup(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            match result {
                Ok(Lookup::Found(entry)) => {
                    reply.entry(&entry.ttl, &file_attr(&entry.attr), GENERATION)
                }
                Ok(Lookup::NotFound { cache_for }) if !cache_for.is_zero() => {
                    reply.entry(&cache_for, &negative_attr(), GENERATION)
                }
                Ok(Lookup::NotFound { .. }) => reply.error(fuse_errno(Errno::ENOENT)),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let core = self.core.clone();
        self.spawn(async move { reply_attr(reply, core.getattr(ino.0).await) });
    }

    /// Only the size is acted on; mode, owner and times are accepted and not stored.
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let core = self.core.clone();
        self.spawn(async move {
            let result = core.setattr(ino.0, fh.map(|f| f.0), SetAttr { size }).await;
            reply_attr(reply, result);
        });
    }

    /// Synthetic capacity (`MountCore::statfs`): memory only, answered on the loop thread.
    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let stats = self.core.statfs();
        reply.statfs(
            stats.blocks,
            stats.free_blocks,
            stats.free_blocks,
            stats.files,
            stats.free_files,
            stats.block_size,
            stats.name_max,
            stats.block_size,
        );
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.readlink(ino.0).await {
                Ok(text) => reply.data(text.as_bytes()),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.mkdir(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            reply_entry(reply, result);
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.unlink(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            reply_empty(reply, result);
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.rmdir(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            reply_empty(reply, result);
        });
    }

    /// Links are admin-managed (spec "Links").
    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        reply: ReplyEntry,
    ) {
        reply.error(fuse_errno(Errno::EPERM));
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(fuse_errno(Errno::EPERM));
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        reply.error(fuse_errno(Errno::EPERM));
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            return reply.error(fuse_errno(Errno::EINVAL));
        }
        let no_replace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let (core, name, newname) = (self.core.clone(), name_of(name), name_of(newname));
        self.spawn(async move {
            let result = match (name, newname) {
                (Ok(name), Ok(newname)) => {
                    core.rename(parent.0, &name, newparent.0, &newname, no_replace)
                        .await
                }
                (Err(errno), _) | (_, Err(errno)) => Err(errno),
            };
            reply_empty(reply, result);
        });
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.open(ino.0, OpenMode::from_flags(flags.0)).await {
                Ok(opened) => reply.opened(FileHandle(opened.fh), fopen_flags(&opened)),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let (core, name) = (self.core.clone(), name_of(name));
        let mode = OpenMode {
            write: true,
            ..OpenMode::from_flags(flags)
        };
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.create(parent.0, &name, mode).await,
                Err(errno) => Err(errno),
            };
            match result {
                Ok((entry, opened)) => reply.created(
                    &entry.ttl,
                    &file_attr(&entry.attr),
                    GENERATION,
                    FileHandle(opened.fh),
                    fopen_flags(&opened),
                ),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.read(fh.0, offset, size).await {
                Ok(bytes) => reply.data(&bytes),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let (core, data) = (self.core.clone(), Bytes::copy_from_slice(data));
        self.spawn(async move {
            match core.write(fh.0, offset, data).await {
                Ok(written) => reply.written(written),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let core = self.core.clone();
        self.spawn(async move { reply_empty(reply, core.flush(fh.0).await) });
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let core = self.core.clone();
        self.spawn(async move { reply_empty(reply, core.fsync(fh.0).await) });
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let core = self.core.clone();
        self.spawn(async move {
            core.release(fh.0).await;
            reply.ok();
        });
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.opendir(ino.0).await {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let result = self.core.readdir_each(fh.0, offset, |item| {
            reply.add(
                INodeNo(item.attr.ino),
                item.offset,
                file_type(item.attr.kind),
                &item.name,
            )
        });
        match result {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(fuse_errno(errno)),
        }
    }

    fn readdirplus(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let ttl = self.core.attr_ttl();
        let result = self.core.readdir_each(fh.0, offset, |item| {
            reply.add(
                INodeNo(item.attr.ino),
                item.offset,
                &item.name,
                &ttl,
                &file_attr(&item.attr),
                GENERATION,
            )
        });
        match result {
            Ok(()) => reply.ok(),
            Err(errno) => reply.error(fuse_errno(errno)),
        }
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.core.releasedir(fh.0);
        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_and_the_filesystem_can_move_to_tasks() {
        fn assert_send<T: Send + 'static>() {}
        assert_send::<ReplyEntry>();
        assert_send::<ReplyAttr>();
        assert_send::<ReplyData>();
        assert_send::<ReplyEmpty>();
        assert_send::<ReplyOpen>();
        assert_send::<ReplyCreate>();
        assert_send::<ReplyWrite>();
        fn assert_filesystem<T: Filesystem>() {}
        assert_filesystem::<AgentFs>();
    }

    #[test]
    fn attributes_convert() {
        let attr = Attr {
            ino: 42,
            kind: Kind::Dir,
            size: 0,
            mtime: UNIX_EPOCH,
            perm: 0o555,
            uid: 1000,
            gid: 1000,
        };
        let converted = file_attr(&attr);
        assert_eq!(
            (
                converted.ino,
                converted.kind,
                converted.perm,
                converted.nlink
            ),
            (INodeNo(42), FileType::Directory, 0o555, 2)
        );
    }

    #[test]
    fn open_flags_carry_cache_decisions() {
        let opened = Opened {
            fh: 1,
            keep_cache: true,
            direct_io: false,
        };
        assert_eq!(fopen_flags(&opened), FopenFlags::FOPEN_KEEP_CACHE);
    }

    #[test]
    fn errors_keep_their_number() {
        assert_eq!(fuse_errno(Errno::ESTALE).code(), libc::ESTALE);
        assert_eq!(fuse_errno(Errno::EPERM).code(), libc::EPERM);
    }
}
