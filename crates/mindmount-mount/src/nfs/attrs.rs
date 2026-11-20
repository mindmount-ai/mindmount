//! The core's attributes as NFSv3 attributes.

use std::time::{SystemTime, UNIX_EPOCH};

use mindmount_nfs::nfs::{fattr3, ftype3, nfstime3, specdata3};

use crate::attr::{Attr, Kind};

/// What every file answers as its file system id: one mount, one file system.
const FSID: u64 = 0;

/// As FUSE's `file_attr`: every time is the modification time, a folder has two links and
/// anything else one, and the file id is the inode number. A folder's time is the current
/// whole second (see `folder_time`).
pub fn fattr_of(attr: &Attr) -> fattr3 {
    fattr_at(attr, SystemTime::now())
}

/// `fattr_of` with the clock given.
fn fattr_at(attr: &Attr, now: SystemTime) -> fattr3 {
    let time = match attr.kind {
        Kind::Dir => folder_time(now),
        Kind::File | Kind::Symlink => nfstime_of(attr.mtime),
    };
    fattr3 {
        ftype: ftype_of(attr.kind),
        mode: u32::from(attr.perm),
        nlink: if attr.kind == Kind::Dir { 2 } else { 1 },
        uid: attr.uid,
        gid: attr.gid,
        size: attr.size,
        used: attr.size,
        rdev: specdata3::default(),
        fsid: FSID,
        fileid: attr.ino.0,
        atime: time,
        mtime: time,
        ctime: time,
    }
}

/// The NFS client keeps a folder's names, its "not found" answers and its listing until the
/// folder's modification time changes, not for `actimeo`; a server folder's time never
/// changes (folders made through the API have none). So a folder answers with the current
/// whole second: each time the client checks a folder again after `actimeo` it sees a change
/// and asks again, as FUSE's 1 s TTL does, and the replies within one second agree.
fn folder_time(now: SystemTime) -> nfstime3 {
    nfstime3 {
        nseconds: 0,
        ..nfstime_of(now)
    }
}

fn ftype_of(kind: Kind) -> ftype3 {
    match kind {
        Kind::File => ftype3::NF3REG,
        Kind::Dir => ftype3::NF3DIR,
        Kind::Symlink => ftype3::NF3LNK,
    }
}

/// NFSv3 times are unsigned 32-bit seconds: a time before 1970 shows as 1970, one past 2106
/// as the last second NFSv3 can carry.
fn nfstime_of(time: SystemTime) -> nfstime3 {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    nfstime3 {
        seconds: u32::try_from(since_epoch.as_secs()).unwrap_or(u32::MAX),
        nseconds: since_epoch.subsec_nanos(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::attr::Ino;

    fn attr(kind: Kind) -> Attr {
        Attr {
            ino: Ino(42),
            kind,
            size: 1234,
            mtime: UNIX_EPOCH + Duration::new(1_700_000_000, 5),
            perm: 0o644,
            uid: 1000,
            gid: 1001,
        }
    }

    #[test]
    fn a_file_converts_as_on_fuse() {
        let nfs = fattr_of(&attr(Kind::File));
        assert!(matches!(nfs.ftype, ftype3::NF3REG));
        assert_eq!(nfs.fileid, 42);
        assert_eq!((nfs.mode, nfs.nlink), (0o644, 1));
        assert_eq!((nfs.uid, nfs.gid, nfs.size), (1000, 1001, 1234));
        for time in [nfs.atime, nfs.mtime, nfs.ctime] {
            assert_eq!((time.seconds, time.nseconds), (1_700_000_000, 5));
        }
    }

    #[test]
    fn a_folder_answers_with_the_current_whole_second() {
        let now = UNIX_EPOCH + Duration::new(1_800_000_000, 750_000_000);
        let nfs = fattr_at(&attr(Kind::Dir), now);
        for time in [nfs.atime, nfs.mtime, nfs.ctime] {
            assert_eq!((time.seconds, time.nseconds), (1_800_000_000, 0));
        }
        let file = fattr_at(&attr(Kind::File), now);
        assert_eq!(
            (file.mtime.seconds, file.mtime.nseconds),
            (1_700_000_000, 5)
        );
    }

    #[test]
    fn a_folder_has_two_links() {
        let nfs = fattr_of(&attr(Kind::Dir));
        assert!(matches!(nfs.ftype, ftype3::NF3DIR));
        assert_eq!(nfs.nlink, 2);
        assert!(matches!(
            fattr_of(&attr(Kind::Symlink)).ftype,
            ftype3::NF3LNK
        ));
    }

    #[test]
    fn times_outside_nfs_range_are_clamped() {
        let before_1970 = UNIX_EPOCH - Duration::from_secs(10);
        assert_eq!(nfstime_of(before_1970).seconds, 0);
        let far = UNIX_EPOCH + Duration::from_secs(u64::from(u32::MAX) + 10);
        assert_eq!(nfstime_of(far).seconds, u32::MAX);
    }
}
