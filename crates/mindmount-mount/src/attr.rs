use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};

use crate::names::{OUTSIDE_ROOT_DIR_NAME, STATUS_DIR_NAME};

/// An inode number the kernel knows a file by. Its own type, so an inode number is never
/// passed where a file handle or an offset is expected (all three are `u64` to fuser).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ino(pub u64);

/// An open file or folder handle this mount handed to the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fh(pub u64);

pub const ROOT_INO: Ino = Ino(1);
pub const STATUS_DIR_INO: Ino = Ino(2);
pub const ERRORS_FILE_INO: Ino = Ino(3);
pub const STATUS_FILE_INO: Ino = Ino(4);
pub const FIRST_DYNAMIC_INO: Ino = Ino(16);

pub const FILE_WRITABLE_MODE: u16 = 0o644;
pub const FILE_READ_ONLY_MODE: u16 = 0o444;
/// Added to a file's mode when it is executable: an `x` for every `r`.
pub const EXECUTABLE_BITS: u16 = 0o111;
/// The bit of a `chmod` or a create that makes a file executable: its owner's `x`.
const OWNER_EXECUTE: u32 = 0o100;
pub const DIR_WRITABLE_MODE: u16 = 0o755;
pub const DIR_READ_ONLY_MODE: u16 = 0o555;
pub const SYMLINK_MODE: u16 = 0o777;

/// The block size reported for every file and for the file system.
pub const BLOCK_SIZE: u32 = 4096;

/// A file's size as its record states it; a missing or negative size reads as empty.
pub fn file_size(meta: &EntryMeta) -> u64 {
    meta.size_bytes
        .and_then(|size| u64::try_from(size).ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

impl Kind {
    pub fn of(meta: &EntryMeta) -> Kind {
        match meta.kind {
            NodeKind::File => Kind::File,
            NodeKind::Dir => Kind::Dir,
            NodeKind::Link => Kind::Symlink,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Attr {
    pub ino: Ino,
    pub kind: Kind,
    pub size: u64,
    pub mtime: SystemTime,
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry {
    pub attr: Attr,
    pub ttl: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lookup {
    Found(Entry),
    /// `cache_for` is the negative TTL; only a real `404` produces this.
    NotFound {
        cache_for: Duration,
    },
}

/// One `readdir` entry. `offset` is the cookie of the *next* entry (FUSE convention).
#[derive(Debug, Clone, PartialEq)]
pub struct DirItem {
    pub offset: u64,
    pub name: String,
    pub attr: Attr,
}

#[derive(Debug, Clone, Copy)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    /// `--read-only`: every entry shows without write bits.
    pub read_only: bool,
    /// `--no-exec`: no file shows as executable.
    pub no_exec: bool,
}

/// Whether a file with this mode is executable (spec "Executable files").
pub fn is_executable(mode: u32) -> bool {
    mode & OWNER_EXECUTE != 0
}

/// Never a setuid, setgid or sticky bit: a program runs as the user who starts it.
pub fn mode_for(kind: Kind, can_write: bool, executable: bool, owner: Owner) -> u16 {
    let writable = can_write && !owner.read_only;
    let execute = if executable && !owner.no_exec {
        EXECUTABLE_BITS
    } else {
        0
    };
    match (kind, writable) {
        (Kind::File, true) => FILE_WRITABLE_MODE | execute,
        (Kind::File, false) => FILE_READ_ONLY_MODE | execute,
        (Kind::Dir, true) => DIR_WRITABLE_MODE,
        (Kind::Dir, false) => DIR_READ_ONLY_MODE,
        (Kind::Symlink, _) => SYMLINK_MODE,
    }
}

pub fn mtime_of(meta: &EntryMeta) -> SystemTime {
    meta.modified_at
        .and_then(|t| u64::try_from(t.timestamp_millis()).ok())
        .map_or(UNIX_EPOCH, |ms| UNIX_EPOCH + Duration::from_millis(ms))
}

impl Attr {
    pub fn new(
        ino: Ino,
        kind: Kind,
        size: u64,
        mtime: SystemTime,
        can_write: bool,
        executable: bool,
        owner: Owner,
    ) -> Attr {
        Attr {
            ino,
            kind,
            size,
            mtime,
            perm: mode_for(kind, can_write, executable, owner),
            uid: owner.uid,
            gid: owner.gid,
        }
    }

    /// `link_text` is the symlink's `readlink` text; its length is the symlink's size.
    pub fn from_meta(ino: Ino, meta: &EntryMeta, link_text: Option<&str>, owner: Owner) -> Attr {
        let kind = Kind::of(meta);
        let size = match kind {
            Kind::File => file_size(meta),
            Kind::Symlink => link_text.map_or(0, |t| t.len() as u64),
            Kind::Dir => 0,
        };
        let executable = meta.executable.unwrap_or(false);
        Attr::new(
            ino,
            kind,
            size,
            mtime_of(meta),
            meta.can_write,
            executable,
            owner,
        )
    }
}

/// The parts of `open(2)` flags the mount acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenMode {
    pub read: bool,
    pub write: bool,
    pub truncate: bool,
    pub append: bool,
    pub exclusive: bool,
    /// A create's mode makes the new file executable; ignored when the file exists.
    pub executable: bool,
}

impl OpenMode {
    pub fn from_flags(flags: i32) -> Self {
        let access = flags & libc::O_ACCMODE;
        Self {
            read: access == libc::O_RDONLY || access == libc::O_RDWR,
            write: access == libc::O_WRONLY || access == libc::O_RDWR,
            truncate: flags & libc::O_TRUNC != 0,
            append: flags & libc::O_APPEND != 0,
            exclusive: flags & libc::O_EXCL != 0,
            executable: false,
        }
    }

    pub fn read_only() -> Self {
        Self {
            read: true,
            ..Self::default()
        }
    }
}

/// What `statfs` reports. The server has no fixed capacity, so the numbers are synthetic:
/// large enough that tools which check free space (`df`, installers) go ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatFs {
    pub blocks: u64,
    pub free_blocks: u64,
    pub block_size: u32,
    pub files: u64,
    pub free_files: u64,
    pub name_max: u32,
}

/// `setattr` changes the mount acts on: the size, and of the mode whether a file is executable.
/// The rest of the mode, owner and times are accepted and not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetAttr {
    pub size: Option<u64>,
    pub executable: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    pub fh: Fh,
    /// Keep the kernel page cache: the content is the version the kernel already holds.
    pub keep_cache: bool,
    /// Bypass the page cache (virtual files whose size changes between reads).
    pub direct_io: bool,
}

impl Opened {
    /// A handle whose content the kernel must read anew.
    pub fn fresh(fh: Fh) -> Self {
        Self::new(fh, false)
    }

    pub fn new(fh: Fh, keep_cache: bool) -> Self {
        Self {
            fh,
            keep_cache,
            direct_io: false,
        }
    }
}

/// The `readlink` text for a link at `link` pointing at `target`, always relative to the
/// link's folder. A target inside the mount root gets the path to it. A target outside the
/// root gets a path into the status folder, `[../…/].mindmount/outside-root/<target>`: an
/// absolute server path could resolve to an unrelated file on the host, and nothing is ever
/// found below the status folder, so the link always dangles (spec "Links").
pub fn link_text(link: &FsPath, target: &FsPath, root: &FsPath) -> String {
    let from: Vec<String> = link
        .parent()
        .map(|parent| parent.segments().map(str::to_owned).collect())
        .unwrap_or_default();
    if !target.is_same_or_descendant_of(root) {
        let depth_below_root = from.len().saturating_sub(root.segments().count());
        let mut parts: Vec<&str> = vec![".."; depth_below_root];
        parts.extend([STATUS_DIR_NAME, OUTSIDE_ROOT_DIR_NAME]);
        parts.extend(target.segments());
        return parts.join("/");
    }
    let to: Vec<&str> = target.segments().collect();
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(a, b)| a.as_str() == **b)
        .count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    #[test]
    fn link_text_is_relative_inside_the_root() {
        assert_eq!(link_text(&p("/l"), &p("/docs"), &FsPath::root()), "docs");
        assert_eq!(
            link_text(&p("/a/b/l"), &p("/a/x/y.md"), &FsPath::root()),
            "../x/y.md"
        );
        assert_eq!(link_text(&p("/r/a/l"), &p("/r/a/b"), &p("/r")), "b");
    }

    #[test]
    fn link_text_outside_the_root_dangles_in_the_status_folder() {
        assert_eq!(
            link_text(&p("/r/l"), &p("/elsewhere/x"), &p("/r")),
            ".mindmount/outside-root/elsewhere/x"
        );
        assert_eq!(
            link_text(&p("/r/a/b/l"), &p("/elsewhere/x"), &p("/r")),
            "../../.mindmount/outside-root/elsewhere/x"
        );
        // A root more than one segment deep counts only the levels below it.
        assert_eq!(
            link_text(&p("/a/b/c/l"), &p("/x"), &p("/a/b")),
            "../.mindmount/outside-root/x"
        );
    }

    #[test]
    fn open_mode_reads_the_flags() {
        let mode = OpenMode::from_flags(libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND);
        assert!(mode.write && mode.append && !mode.read && !mode.truncate);
        let mode = OpenMode::from_flags(libc::O_RDWR | libc::O_TRUNC | libc::O_EXCL);
        assert!(mode.read && mode.write && mode.truncate && mode.exclusive);
    }

    #[test]
    fn modes_follow_can_write_and_read_only() {
        let owner = Owner {
            uid: 1,
            gid: 1,
            read_only: false,
            no_exec: false,
        };
        assert_eq!(mode_for(Kind::File, true, false, owner), 0o644);
        assert_eq!(mode_for(Kind::File, false, false, owner), 0o444);
        assert_eq!(mode_for(Kind::Dir, false, false, owner), 0o555);
        let read_only = Owner {
            read_only: true,
            no_exec: false,
            ..owner
        };
        assert_eq!(mode_for(Kind::Dir, true, false, read_only), 0o555);
    }

    #[test]
    fn an_executable_file_has_an_x_for_every_r_and_nothing_more() {
        let owner = Owner {
            uid: 0,
            gid: 0,
            read_only: false,
            no_exec: false,
        };
        assert_eq!(mode_for(Kind::File, true, true, owner), 0o755);
        assert_eq!(mode_for(Kind::File, false, true, owner), 0o555);
        let no_exec = Owner {
            no_exec: true,
            ..owner
        };
        assert_eq!(mode_for(Kind::File, true, true, no_exec), 0o644);
        assert_eq!(mode_for(Kind::Dir, true, false, no_exec), 0o755);
        assert!(is_executable(0o6755) && !is_executable(0o4644) && !is_executable(0o011));
    }
}
