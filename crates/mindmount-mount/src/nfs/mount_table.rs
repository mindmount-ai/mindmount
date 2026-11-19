//! What is mounted at the mount point, read from the system's mount table only (spec "The
//! runner"): a `stat` of a dead loopback mount hangs until the soft timeout, so nothing here
//! touches the mount point itself.

use std::io;
use std::path::{Path, PathBuf};

use super::options::port_of_source;

/// One line of the mount table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// What is mounted: `127.0.0.1:/mindmount-<port>`, a device, a share.
    pub source: String,
    /// Where it is mounted.
    pub target: PathBuf,
    /// The file system type (`nfs`, `apfs`, `fuse.mindmount`).
    pub fstype: String,
}

/// What the mount table shows at a mount point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtMountPoint {
    Nothing,
    /// An NFS mount of this backend: from `127.0.0.1`, exported as `/mindmount-<port>`.
    LoopbackNfs {
        port: u16,
    },
    /// Anything else: someone's NFS or SMB share, a FUSE mount, a disk.
    Other {
        description: String,
    },
}

/// The mount on top at `mountpoint` (mounts stack; the table lists the newest last).
/// `mountpoint` must be absolute with its symlinks resolved, as the table lists it.
pub fn at_mount_point(entries: &[MountEntry], mountpoint: &Path) -> AtMountPoint {
    let Some(entry) = entries
        .iter()
        .rev()
        .find(|entry| entry.target == mountpoint)
    else {
        return AtMountPoint::Nothing;
    };
    let loopback_port = is_nfs(&entry.fstype)
        .then(|| port_of_source(&entry.source))
        .flatten();
    match loopback_port {
        Some(port) => AtMountPoint::LoopbackNfs { port },
        None => AtMountPoint::Other {
            description: format!("{} from {}", entry.fstype, entry.source),
        },
    }
}

/// Linux lists NFSv3 as `nfs`, macOS as `nfs`; `nfs4` is never this backend's, but its
/// source would not name a port either.
fn is_nfs(fstype: &str) -> bool {
    fstype.starts_with("nfs")
}

/// The mount table: `/proc/self/mountinfo` on Linux.
#[cfg(not(target_os = "macos"))]
pub fn read() -> io::Result<Vec<MountEntry>> {
    Ok(parse_mountinfo(&std::fs::read_to_string(
        "/proc/self/mountinfo",
    )?))
}

/// The mount table: `getmntinfo(MNT_NOWAIT)` on macOS, which answers from the kernel's
/// cached copy and so never waits on a dead NFS server.
#[cfg(target_os = "macos")]
pub fn read() -> io::Result<Vec<MountEntry>> {
    use std::sync::Mutex;

    /// `getmntinfo` returns a buffer of its own that the next call reuses.
    static GETMNTINFO: Mutex<()> = Mutex::new(());
    let _alone = GETMNTINFO
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut mounts: *mut libc::statfs = std::ptr::null_mut();
    // SAFETY: `mounts` is a valid out pointer; on success it points at `count` entries
    // owned by libc, valid until the next `getmntinfo` call, which the lock holds off.
    let count = unsafe { libc::getmntinfo(&mut mounts, libc::MNT_NOWAIT) };
    let Ok(count) = usize::try_from(count) else {
        return Err(io::Error::last_os_error());
    };
    if count == 0 || mounts.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: see above; the entries are read before the lock is released.
    let mounts = unsafe { std::slice::from_raw_parts(mounts, count) };
    Ok(mounts
        .iter()
        .map(|mount| {
            entry_of_names(
                &mount.f_mntfromname,
                &mount.f_mntonname,
                &mount.f_fstypename,
            )
        })
        .collect())
}

/// A macOS `statfs` entry's NUL-terminated `f_mntfromname`, `f_mntonname` and
/// `f_fstypename`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn entry_of_names(
    source: &[libc::c_char],
    target: &[libc::c_char],
    fstype: &[libc::c_char],
) -> MountEntry {
    MountEntry {
        source: c_name(source),
        target: PathBuf::from(c_name(target)),
        fstype: c_name(fstype),
    }
}

/// The bytes before the first NUL (all of them when there is none).
fn c_name(chars: &[libc::c_char]) -> String {
    // `c_char` is `i8` or `u8` by target; either way each is one byte of the name.
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&char| char != 0)
        .map(|char| u8::from_ne_bytes(char.to_ne_bytes()))
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `/proc/self/mountinfo` (proc(5)): `id parent major:minor root target options
/// [optional fields...] - fstype source super-options`. A line it cannot read is skipped.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines().filter_map(parse_mountinfo_line).collect()
}

fn parse_mountinfo_line(line: &str) -> Option<MountEntry> {
    const TARGET_FIELD: usize = 4;
    let (before, after) = line.split_once(" - ")?;
    let target = before.split(' ').nth(TARGET_FIELD)?;
    let mut after = after.split(' ');
    let fstype = after.next()?;
    let source = after.next()?;
    Some(MountEntry {
        source: unescape(source),
        target: PathBuf::from(unescape(target)),
        fstype: unescape(fstype),
    })
}

/// The kernel writes a space, tab, newline or backslash in a field as `\` and three octal
/// digits.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let octal = bytes
            .get(at + 1..at + 4)
            .filter(|_| bytes[at] == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                at += 4;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
22 1 259:1 / / rw,relatime shared:1 - ext4 /dev/root rw,discard
25 22 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
112 22 0:51 / /mnt/team rw,nosuid,nodev,relatime shared:60 - fuse.mindmount mindmount rw,user_id=0,group_id=0,default_permissions,allow_other
130 22 0:57 / /mnt/agent\\040work rw,relatime shared:70 - nfs 127.0.0.1:/mindmount-40123 rw,vers=3,rsize=1048576,wsize=1048576,namlen=255,soft,nolock,noacl,proto=tcp,timeo=600,retrans=2,sec=sys,mountaddr=127.0.0.1,mountvers=3,mountport=40123,mountproto=tcp,local_lock=all,addr=127.0.0.1
131 22 0:58 / /mnt/share rw,relatime shared:71 - nfs4 fileserver:/exports/share rw,vers=4.2
";

    #[test]
    fn mountinfo_finds_a_loopback_nfs_mount_and_its_port() {
        let entries = parse_mountinfo(MOUNTINFO);
        assert_eq!(entries.len(), 5);
        assert_eq!(
            entries[3],
            MountEntry {
                source: "127.0.0.1:/mindmount-40123".into(),
                target: "/mnt/agent work".into(),
                fstype: "nfs".into(),
            }
        );
        assert_eq!(
            at_mount_point(&entries, Path::new("/mnt/agent work")),
            AtMountPoint::LoopbackNfs { port: 40123 }
        );
    }

    #[test]
    fn mountinfo_reports_other_mounts() {
        let entries = parse_mountinfo(MOUNTINFO);
        assert_eq!(
            at_mount_point(&entries, Path::new("/mnt/team")),
            AtMountPoint::Other {
                description: "fuse.mindmount from mindmount".into()
            }
        );
        assert_eq!(
            at_mount_point(&entries, Path::new("/mnt/share")),
            AtMountPoint::Other {
                description: "nfs4 from fileserver:/exports/share".into()
            }
        );
        // The newest mount at a point is the one on top.
        let stacked = parse_mountinfo(
            "140 112 0:60 / /mnt/team rw - nfs 127.0.0.1:/mindmount-5000 rw\n\
             141 140 0:61 / /mnt/team rw - tmpfs tmpfs rw\n",
        );
        assert_eq!(
            at_mount_point(&stacked, Path::new("/mnt/team")),
            AtMountPoint::Other {
                description: "tmpfs from tmpfs".into()
            }
        );
    }

    #[test]
    fn mountinfo_with_nothing_mounted() {
        let entries = parse_mountinfo(MOUNTINFO);
        assert_eq!(
            at_mount_point(&entries, Path::new("/mnt/empty")),
            AtMountPoint::Nothing
        );
        // A folder under a mount is not the mount.
        assert_eq!(
            at_mount_point(&entries, Path::new("/mnt/team/sub")),
            AtMountPoint::Nothing
        );
        assert!(parse_mountinfo("").is_empty());
        assert!(parse_mountinfo("not a mountinfo line\n").is_empty());
    }

    /// A NUL-terminated name in a fixed `c_char` array, as `statfs` holds it.
    fn c_array<const N: usize>(name: &str) -> [libc::c_char; N] {
        let mut array = [0; N];
        for (slot, byte) in array.iter_mut().zip(name.bytes()) {
            *slot = libc::c_char::from_ne_bytes([byte]);
        }
        array
    }

    #[test]
    fn macos_entries_find_a_loopback_nfs_mount() {
        let entries = [
            entry_of_names(
                &c_array::<1024>("/dev/disk3s1s1"),
                &c_array::<1024>("/"),
                &c_array::<16>("apfs"),
            ),
            entry_of_names(
                &c_array::<1024>("//nas/share"),
                &c_array::<1024>("/Volumes/share"),
                &c_array::<16>("smbfs"),
            ),
            entry_of_names(
                &c_array::<1024>("127.0.0.1:/mindmount-49152"),
                &c_array::<1024>("/Users/me/team"),
                &c_array::<16>("nfs"),
            ),
        ];
        assert_eq!(entries[2].source, "127.0.0.1:/mindmount-49152");
        assert_eq!(entries[2].target, Path::new("/Users/me/team"));
        assert_eq!(
            at_mount_point(&entries, Path::new("/Users/me/team")),
            AtMountPoint::LoopbackNfs { port: 49152 }
        );
        assert_eq!(
            at_mount_point(&entries, Path::new("/Volumes/share")),
            AtMountPoint::Other {
                description: "smbfs from //nas/share".into()
            }
        );
        assert_eq!(
            at_mount_point(&entries, Path::new("/Users/me/other")),
            AtMountPoint::Nothing
        );
    }
}
