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
    BsdFileFlags, CopyFileRangeFlags, Errno as FuseErrno, FileAttr, FileHandle, FileType,
    Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, LockOwner, Notifier,
    OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use tokio::runtime::Handle;

use crate::attr::{
    Attr, BLOCK_SIZE, Entry, Fh, Ino, Kind, Lookup, OpenMode, Opened, SetAttr, is_executable,
};
use crate::core::MountCore;
use crate::errno::Errno;
use crate::notify::KernelNotifier;

impl From<INodeNo> for Ino {
    fn from(ino: INodeNo) -> Self {
        Self(ino.0)
    }
}

impl From<Ino> for INodeNo {
    fn from(ino: Ino) -> Self {
        Self(ino.0)
    }
}

impl From<FileHandle> for Fh {
    fn from(fh: FileHandle) -> Self {
        Self(fh.0)
    }
}

impl From<Fh> for FileHandle {
    fn from(fh: Fh) -> Self {
        Self(fh.0)
    }
}

impl From<Errno> for FuseErrno {
    fn from(errno: Errno) -> Self {
        FuseErrno::from_i32(errno.0)
    }
}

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

pub struct Mindmount {
    core: MountCore,
    runtime: Handle,
}

impl Mindmount {
    pub fn new(core: MountCore, runtime: Handle) -> Self {
        Self { core, runtime }
    }

    /// Runs `work` on a tokio task, with its own `MountCore`, and answers the kernel from
    /// that task. The closure itself runs on the FUSE loop thread before the task is spawned,
    /// which is why it may capture borrowed request arguments.
    fn respond<R, F>(&self, reply: R, work: impl FnOnce(MountCore) -> F)
    where
        R: Respond,
        F: Future<Output = Result<R::Value, Errno>> + Send + 'static,
    {
        let work = work(self.core.clone());
        self.runtime.spawn(async move { reply.send(work.await) });
    }
}

/// The kernel side of `KernelNotifier`; the slot is filled once the session exists.
pub struct FuseNotifier(pub Arc<OnceLock<Notifier>>);

impl KernelNotifier for FuseNotifier {
    fn inval_inode(&self, ino: Ino) {
        if let Some(notifier) = self.0.get()
            && let Err(error) = notifier.inval_inode(ino.into(), ATTRIBUTES_ONLY, 0)
        {
            tracing::debug!(%error, ino = ino.0, "inval_inode");
        }
    }

    fn inval_entry(&self, parent: Ino, name: &std::ffi::OsStr) {
        if let Some(notifier) = self.0.get()
            && let Err(error) = notifier.inval_entry(parent.into(), name)
        {
            tracing::debug!(%error, parent = parent.0, ?name, "inval_entry");
        }
    }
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
        ino: attr.ino.into(),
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
            ino: Ino(0),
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

/// A fuser reply and the one core value it answers with.
trait Respond: Send + 'static {
    type Value: Send + 'static;

    fn ok(self, value: Self::Value);
    fn err(self, errno: Errno);

    fn send(self, result: Result<Self::Value, Errno>)
    where
        Self: Sized,
    {
        match result {
            Ok(value) => self.ok(value),
            Err(errno) => self.err(errno),
        }
    }
}

impl Respond for ReplyEmpty {
    type Value = ();

    fn ok(self, (): ()) {
        ReplyEmpty::ok(self);
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyAttr {
    type Value = Entry;

    fn ok(self, entry: Entry) {
        self.attr(&entry.ttl, &file_attr(&entry.attr));
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

/// `mkdir` answers with `Lookup::Found`, so one impl covers every entry reply.
impl Respond for ReplyEntry {
    type Value = Lookup;

    fn ok(self, lookup: Lookup) {
        match lookup {
            Lookup::Found(entry) => self.entry(&entry.ttl, &file_attr(&entry.attr), GENERATION),
            Lookup::NotFound { cache_for } if !cache_for.is_zero() => {
                self.entry(&cache_for, &negative_attr(), GENERATION)
            }
            Lookup::NotFound { .. } => self.err(Errno::ENOENT),
        }
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyData {
    type Value = Bytes;

    fn ok(self, bytes: Bytes) {
        self.data(&bytes);
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyOpen {
    type Value = Opened;

    fn ok(self, opened: Opened) {
        self.opened(opened.fh.into(), fopen_flags(&opened));
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyWrite {
    type Value = u32;

    fn ok(self, written: u32) {
        self.written(written);
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyCreate {
    type Value = (Entry, Opened);

    fn ok(self, (entry, opened): (Entry, Opened)) {
        self.created(
            &entry.ttl,
            &file_attr(&entry.attr),
            GENERATION,
            opened.fh.into(),
            fopen_flags(&opened),
        );
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyDirectory {
    type Value = ();

    fn ok(self, (): ()) {
        ReplyDirectory::ok(self);
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Respond for ReplyDirectoryPlus {
    type Value = ();

    fn ok(self, (): ()) {
        ReplyDirectoryPlus::ok(self);
    }
    fn err(self, errno: Errno) {
        self.error(errno.into());
    }
}

impl Filesystem for Mindmount {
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
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.lookup(parent.into(), &name?).await
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.respond(
            reply,
            move |core| async move { core.getattr(ino.into()).await },
        );
    }

    /// Acts on the size and on the mode's executable bit; owner and times are accepted and not
    /// stored.
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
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
        let executable = mode.map(is_executable);
        self.respond(reply, move |core| async move {
            core.setattr(ino.into(), fh.map(Fh::from), SetAttr { size, executable })
                .await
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
        self.respond(reply, move |core| async move {
            core.readlink(ino.into()).await.map(Bytes::from)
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
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.mkdir(parent.into(), &name?).await.map(Lookup::Found)
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.unlink(parent.into(), &name?).await
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name_of(name);
        self.respond(reply, move |core| async move {
            core.rmdir(parent.into(), &name?).await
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
        reply.err(Errno::EPERM);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.err(Errno::EPERM);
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
        reply.err(Errno::EPERM);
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
            return reply.err(Errno::EINVAL);
        }
        let no_replace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let (name, newname) = (name_of(name), name_of(newname));
        self.respond(reply, move |core| async move {
            core.rename(
                parent.into(),
                &name?,
                newparent.into(),
                &newname?,
                no_replace,
            )
            .await
        });
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        self.respond(reply, move |core| async move {
            core.open(ino.into(), OpenMode::from_flags(flags.0)).await
        });
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        permissions: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let name = name_of(name);
        let mode = OpenMode {
            write: true,
            executable: is_executable(permissions),
            ..OpenMode::from_flags(flags)
        };
        self.respond(reply, move |core| async move {
            core.create(parent.into(), &name?, mode).await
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
        self.respond(reply, move |core| async move {
            core.read(fh.into(), offset, size).await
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
        let data = Bytes::copy_from_slice(data);
        self.respond(reply, move |core| async move {
            core.write(fh.into(), offset, data).await
        });
    }

    /// Chunked-storage spec, "6. The mount": a whole-file copy is one copy request by
    /// reference; every other call is `EOPNOTSUPP`, so the kernel copies it through read and
    /// write. Never `ENOSYS`, which would turn copies off for the connection.
    fn copy_file_range(
        &self,
        _req: &Request,
        ino_in: INodeNo,
        fh_in: FileHandle,
        offset_in: u64,
        ino_out: INodeNo,
        fh_out: FileHandle,
        offset_out: u64,
        len: u64,
        _flags: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        self.respond(reply, move |core| async move {
            core.copy_file_range(
                ino_in.into(),
                fh_in.into(),
                offset_in,
                ino_out.into(),
                fh_out.into(),
                offset_out,
                len,
            )
            .await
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
        self.respond(
            reply,
            move |core| async move { core.flush(fh.into()).await },
        );
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.respond(
            reply,
            move |core| async move { core.fsync(fh.into()).await },
        );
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
        self.respond(reply, move |core| async move {
            core.release(fh.into()).await;
            Ok(())
        });
    }

    /// A directory handle carries no cache decision: `Opened::fresh` sends no open flags.
    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.respond(reply, move |core| async move {
            core.opendir(ino.into()).await.map(Opened::fresh)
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
        let result = self.core.readdir_each(fh.into(), offset, |item| {
            reply.add(
                item.attr.ino.into(),
                item.offset,
                file_type(item.attr.kind),
                &item.name,
            )
        });
        reply.send(result);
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
        let result = self.core.readdir_each(fh.into(), offset, |item| {
            reply.add(
                item.attr.ino.into(),
                item.offset,
                &item.name,
                &ttl,
                &file_attr(&item.attr),
                GENERATION,
            )
        });
        reply.send(result);
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.core.releasedir(fh.into());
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
        assert_filesystem::<Mindmount>();
    }

    #[test]
    fn attributes_convert() {
        let attr = Attr {
            ino: Ino(42),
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
        let opened = Opened::new(Fh(1), true);
        assert_eq!(fopen_flags(&opened), FopenFlags::FOPEN_KEEP_CACHE);
    }

    #[test]
    fn a_directory_handle_opens_without_flags() {
        assert_eq!(fopen_flags(&Opened::fresh(Fh(7))), FopenFlags::empty());
    }

    #[test]
    fn a_direct_io_handle_opens_with_direct_io() {
        let opened = Opened {
            direct_io: true,
            ..Opened::fresh(Fh(3))
        };
        assert_eq!(fopen_flags(&opened), FopenFlags::FOPEN_DIRECT_IO);
    }
}
