//! The core's error numbers as NFSv3 status codes.

use mindmount_nfs::nfs::nfsstat3;

use crate::errno::Errno;

/// What the log says when the mount runs out of file descriptors: the program only sees
/// `EIO`, so the log names the cause.
const OUT_OF_FILE_DESCRIPTORS: &str =
    "too many open files: a request failed with EIO; raise the open-files limit (ulimit -n)";

/// The nearest NFSv3 status for a core error. Anything without its own status is an I/O
/// error, which the client passes to the program as `EIO`; running out of file descriptors
/// is logged too.
pub fn nfsstat_of(errno: Errno) -> nfsstat3 {
    if errno == Errno::EMFILE || errno == Errno::ENFILE {
        tracing::error!(error = errno.name(), "{OUT_OF_FILE_DESCRIPTORS}");
    }
    const TABLE: [(Errno, nfsstat3); 15] = [
        (Errno::ENOENT, nfsstat3::NFS3ERR_NOENT),
        (Errno::EEXIST, nfsstat3::NFS3ERR_EXIST),
        (Errno::ENOTDIR, nfsstat3::NFS3ERR_NOTDIR),
        (Errno::EISDIR, nfsstat3::NFS3ERR_ISDIR),
        (Errno::ENOTEMPTY, nfsstat3::NFS3ERR_NOTEMPTY),
        (Errno::EACCES, nfsstat3::NFS3ERR_ACCES),
        (Errno::EPERM, nfsstat3::NFS3ERR_PERM),
        (Errno::EROFS, nfsstat3::NFS3ERR_ROFS),
        (Errno::ENAMETOOLONG, nfsstat3::NFS3ERR_NAMETOOLONG),
        (Errno::EFBIG, nfsstat3::NFS3ERR_FBIG),
        (Errno::ENOSPC, nfsstat3::NFS3ERR_NOSPC),
        (Errno::ESTALE, nfsstat3::NFS3ERR_STALE),
        (Errno::EXDEV, nfsstat3::NFS3ERR_XDEV),
        (Errno::EINVAL, nfsstat3::NFS3ERR_INVAL),
        (Errno::EOPNOTSUPP, nfsstat3::NFS3ERR_NOTSUPP),
    ];
    TABLE
        .iter()
        .find(|(known, _)| *known == errno)
        .map_or(nfsstat3::NFS3ERR_IO, |(_, status)| *status)
}

/// For a request on a file id rather than a name: an object that is gone has a stale file
/// handle (the client then looks the name up again), not a missing name.
pub(crate) fn nfsstat_of_id(errno: Errno) -> nfsstat3 {
    if errno == Errno::ENOENT {
        nfsstat3::NFS3ERR_STALE
    } else {
        nfsstat_of(errno)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_core_error_has_its_nfs_status() {
        let expected = [
            (Errno::ENOENT, nfsstat3::NFS3ERR_NOENT),
            (Errno::EEXIST, nfsstat3::NFS3ERR_EXIST),
            (Errno::ENOTDIR, nfsstat3::NFS3ERR_NOTDIR),
            (Errno::EISDIR, nfsstat3::NFS3ERR_ISDIR),
            (Errno::ENOTEMPTY, nfsstat3::NFS3ERR_NOTEMPTY),
            (Errno::EACCES, nfsstat3::NFS3ERR_ACCES),
            (Errno::EPERM, nfsstat3::NFS3ERR_PERM),
            (Errno::EROFS, nfsstat3::NFS3ERR_ROFS),
            (Errno::ENAMETOOLONG, nfsstat3::NFS3ERR_NAMETOOLONG),
            (Errno::EFBIG, nfsstat3::NFS3ERR_FBIG),
            (Errno::ENOSPC, nfsstat3::NFS3ERR_NOSPC),
            (Errno::ESTALE, nfsstat3::NFS3ERR_STALE),
            (Errno::EXDEV, nfsstat3::NFS3ERR_XDEV),
            (Errno::EINVAL, nfsstat3::NFS3ERR_INVAL),
            (Errno::EOPNOTSUPP, nfsstat3::NFS3ERR_NOTSUPP),
            (Errno::EIO, nfsstat3::NFS3ERR_IO),
            (Errno::ETIMEDOUT, nfsstat3::NFS3ERR_IO),
            (Errno::ELOOP, nfsstat3::NFS3ERR_IO),
            (Errno::EBADF, nfsstat3::NFS3ERR_IO),
            (Errno::EMFILE, nfsstat3::NFS3ERR_IO),
            (Errno::ENFILE, nfsstat3::NFS3ERR_IO),
        ];
        for (errno, status) in expected {
            assert_eq!(nfsstat_of(errno), status, "{}", errno.name());
        }
    }

    #[test]
    fn a_gone_object_by_file_id_is_stale() {
        assert_eq!(nfsstat_of_id(Errno::ENOENT), nfsstat3::NFS3ERR_STALE);
        assert_eq!(nfsstat_of_id(Errno::EACCES), nfsstat3::NFS3ERR_ACCES);
    }
}
