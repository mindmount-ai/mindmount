use std::io;

use mindmount_client::ClientError;
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::path::PathError;

/// An error number for the kernel. Values come from `libc`, so they are right on each target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub i32);

macro_rules! errnos {
    ($($name:ident),* $(,)?) => {
        impl Errno {
            $(pub const $name: Errno = Errno(libc::$name);)*

            pub fn name(self) -> &'static str {
                $(if self == Self::$name { return stringify!($name); })*
                "EUNKNOWN"
            }
        }
    };
}

errnos!(
    ENOENT,
    EACCES,
    EEXIST,
    ENOTDIR,
    EISDIR,
    ENOTEMPTY,
    EINVAL,
    ENAMETOOLONG,
    EFBIG,
    EIO,
    ETIMEDOUT,
    ESTALE,
    EROFS,
    EPERM,
    ELOOP,
    EBADF,
    ENOSPC,
    EXDEV,
    EOPNOTSUPP,
    EMFILE,
    ENFILE,
);

/// What the mount was doing; decides what a `412` means, and names the failure in the
/// error log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Lookup,
    /// A whole-file `GET` (conditional on `If-None-Match` at most).
    Fetch,
    List,
    /// The listing that tells `rmdir` whether a folder is empty.
    RmdirCheck,
    /// A version-pinned read (`If-Match` on `GET`).
    Read,
    /// A version-pinned read into a write buffer.
    Load,
    /// An upload conditional on the base ETag.
    Save,
    /// An `O_EXCL` create (`If-None-Match: *`).
    ExclusiveCreate,
    Delete,
    Move,
    /// Whether a file is executable (`chmod`).
    SetExecutable,
}

impl Op {
    /// The operation's name in the error log.
    pub fn label(self) -> &'static str {
        match self {
            Op::Lookup => "stat",
            Op::Fetch => "fetch",
            Op::List => "list",
            Op::RmdirCheck => "rmdir",
            Op::Read => "read",
            Op::Load => "load",
            Op::Save => "save",
            Op::ExclusiveCreate => "create",
            Op::Delete => "delete",
            Op::Move => "rename",
            Op::SetExecutable => "chmod",
        }
    }
}

/// What a line in the error log is about: a request (`Op`), or the mount's own work, which
/// never maps a server answer. The labels are the errors file's operation column, which
/// scripts read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoggedOp {
    Request(Op),
    /// A write buffer on this mount's own disk.
    Buffer,
    /// A write through a handle released lately.
    Write,
    /// The last close of a write handle.
    Release,
    /// The save pass when the mount stops.
    Shutdown,
}

impl LoggedOp {
    pub fn label(self) -> &'static str {
        match self {
            LoggedOp::Request(op) => op.label(),
            LoggedOp::Buffer => "buffer",
            LoggedOp::Write => "write",
            LoggedOp::Release => "release",
            LoggedOp::Shutdown => "shutdown",
        }
    }
}

impl From<Op> for LoggedOp {
    fn from(op: Op) -> Self {
        LoggedOp::Request(op)
    }
}

/// Maps a client error to an error number (spec "Errors and failures").
pub fn errno_for(error: &ClientError, op: Op) -> Errno {
    match error {
        ClientError::Timeout => Errno::ETIMEDOUT,
        ClientError::Api { status, error, .. } => api_errno(*status, error.as_ref(), op),
        // The token file is unreadable or holds no usable token: the mount cannot act.
        ClientError::TokenFile(_) | ClientError::InvalidToken => Errno::EACCES,
        // The feed's errors never answer a file operation; listed so every error maps.
        ClientError::Http(_)
        | ClientError::Build(_)
        | ClientError::Decode { .. }
        | ClientError::MissingHeader(_)
        | ClientError::Feed(_)
        | ClientError::FeedClosed { .. }
        | ClientError::FeedProtocol => Errno::EIO,
    }
}

fn api_errno(status: u16, error: Option<&ApiError>, op: Op) -> Errno {
    let conflict = || match op {
        Op::ExclusiveCreate => Errno::EEXIST,
        Op::Read | Op::Load | Op::Save | Op::Delete | Op::Move | Op::SetExecutable => Errno::ESTALE,
        Op::Lookup | Op::Fetch | Op::List | Op::RmdirCheck => Errno::EIO,
    };
    match error.map(|e| e.code) {
        Some(ErrorCode::NotFound) => Errno::ENOENT,
        Some(ErrorCode::Forbidden | ErrorCode::Unauthenticated) => Errno::EACCES,
        Some(ErrorCode::AlreadyExists | ErrorCode::ExternalKeyConflict) => Errno::EEXIST,
        Some(ErrorCode::NotADirectory) => Errno::ENOTDIR,
        Some(ErrorCode::IsADirectory) => Errno::EISDIR,
        Some(ErrorCode::LinkLoop) => Errno::ELOOP,
        Some(ErrorCode::TooLarge) => Errno::EFBIG,
        Some(ErrorCode::InvalidPath | ErrorCode::InvalidRequest) => Errno::EINVAL,
        Some(ErrorCode::VersionConflict) => conflict(),
        Some(
            ErrorCode::ContentMismatch
            | ErrorCode::DeltaTooComplex
            | ErrorCode::Unavailable
            | ErrorCode::Internal,
        ) => Errno::EIO,
        None => match status {
            404 => Errno::ENOENT,
            401 | 403 => Errno::EACCES,
            409 => Errno::EEXIST,
            412 => conflict(),
            413 => Errno::EFBIG,
            400 => Errno::EINVAL,
            _ => Errno::EIO,
        },
    }
}

/// A real `404`: the only error that may be cached as absence.
pub fn is_not_found(error: &ClientError) -> bool {
    matches!(error, ClientError::Api { status: 404, .. })
}

/// The request got no HTTP answer: it timed out, or the connection failed. Any other request
/// to an unreachable or hung server fails the same way.
pub fn is_no_answer(error: &ClientError) -> bool {
    matches!(error, ClientError::Timeout | ClientError::Http(_))
}

/// A name that cannot become a path: too long is `ENAMETOOLONG`, any other invalid name
/// (`.`/`..`, NUL, empty, ...) is `EINVAL`. Every variant is listed, so a new one must be
/// placed here.
impl From<PathError> for Errno {
    fn from(error: PathError) -> Self {
        match error {
            PathError::TooLong | PathError::TooDeep | PathError::SegmentTooLong => {
                Errno::ENAMETOOLONG
            }
            PathError::NotAbsolute
            | PathError::EmptySegment
            | PathError::DotSegment
            | PathError::Nul
            | PathError::TrailingSlash
            | PathError::BadEncoding
            | PathError::SlashInSegment => Errno::EINVAL,
        }
    }
}

/// A failure of this mount's own disk keeps the system's error number (`ENOSPC` stays
/// `ENOSPC`); an error without one is `EIO`.
impl From<&io::Error> for Errno {
    fn from(error: &io::Error) -> Self {
        error.raw_os_error().map_or(Errno::EIO, Errno)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(status: u16, code: Option<ErrorCode>) -> ClientError {
        ClientError::Api {
            status,
            error: code.map(|code| ApiError {
                code,
                message: String::new(),
                path: None,
                request_id: String::new(),
                item_index: None,
            }),
            unrecognized: None,
        }
    }

    #[test]
    fn maps_the_spec_table() {
        let cases = [
            (
                api(404, Some(ErrorCode::NotFound)),
                Op::Lookup,
                Errno::ENOENT,
            ),
            (
                api(403, Some(ErrorCode::Forbidden)),
                Op::Save,
                Errno::EACCES,
            ),
            (
                api(401, Some(ErrorCode::Unauthenticated)),
                Op::Lookup,
                Errno::EACCES,
            ),
            (
                api(412, Some(ErrorCode::VersionConflict)),
                Op::Save,
                Errno::ESTALE,
            ),
            (
                api(412, Some(ErrorCode::VersionConflict)),
                Op::Read,
                Errno::ESTALE,
            ),
            (
                api(412, Some(ErrorCode::VersionConflict)),
                Op::Move,
                Errno::ESTALE,
            ),
            (
                api(412, Some(ErrorCode::VersionConflict)),
                Op::ExclusiveCreate,
                Errno::EEXIST,
            ),
            (
                api(409, Some(ErrorCode::NotADirectory)),
                Op::Save,
                Errno::ENOTDIR,
            ),
            (
                api(409, Some(ErrorCode::IsADirectory)),
                Op::Save,
                Errno::EISDIR,
            ),
            (
                api(409, Some(ErrorCode::AlreadyExists)),
                Op::Move,
                Errno::EEXIST,
            ),
            (
                api(400, Some(ErrorCode::InvalidPath)),
                Op::Save,
                Errno::EINVAL,
            ),
            (api(413, Some(ErrorCode::TooLarge)), Op::Save, Errno::EFBIG),
            (
                api(503, Some(ErrorCode::Unavailable)),
                Op::Lookup,
                Errno::EIO,
            ),
            (api(502, None), Op::Lookup, Errno::EIO),
            (api(412, None), Op::Save, Errno::ESTALE),
            (ClientError::Timeout, Op::Lookup, Errno::ETIMEDOUT),
        ];
        for (error, op, expected) in cases {
            assert_eq!(errno_for(&error, op), expected, "{error:?} during {op:?}");
        }
    }

    /// Ops split only to log under their own name map errors like the op they came from.
    #[test]
    fn split_ops_map_like_their_origin() {
        let errors = [
            api(412, Some(ErrorCode::VersionConflict)),
            api(412, None),
            api(404, Some(ErrorCode::NotFound)),
            api(503, None),
        ];
        let splits = [
            (Op::Fetch, Op::Lookup),
            (Op::RmdirCheck, Op::List),
            (Op::Load, Op::Read),
        ];
        for error in &errors {
            for (split, origin) in splits {
                assert_eq!(
                    errno_for(error, split),
                    errno_for(error, origin),
                    "{split:?}"
                );
            }
        }
    }

    /// The `/.mindmount/errors` file and its readers depend on these names.
    #[test]
    fn labels_are_the_logged_operation_names() {
        let cases = [
            (Op::Lookup, "stat"),
            (Op::Fetch, "fetch"),
            (Op::List, "list"),
            (Op::RmdirCheck, "rmdir"),
            (Op::Read, "read"),
            (Op::Load, "load"),
            (Op::Save, "save"),
            (Op::ExclusiveCreate, "create"),
            (Op::Delete, "delete"),
            (Op::Move, "rename"),
        ];
        for (op, label) in cases {
            assert_eq!(op.label(), label, "{op:?}");
        }
        let own_work = [
            (LoggedOp::Buffer, "buffer"),
            (LoggedOp::Write, "write"),
            (LoggedOp::Release, "release"),
            (LoggedOp::Shutdown, "shutdown"),
        ];
        for (op, label) in own_work {
            assert_eq!(op.label(), label, "{op:?}");
        }
        assert_eq!(LoggedOp::from(Op::Save).label(), "save");
    }

    #[test]
    fn only_a_real_404_is_absence() {
        assert!(is_not_found(&api(404, Some(ErrorCode::NotFound))));
        assert!(!is_not_found(&api(503, None)));
        assert!(!is_not_found(&ClientError::Timeout));
    }

    #[test]
    fn only_a_timeout_or_a_transport_error_is_no_answer() {
        assert!(is_no_answer(&ClientError::Timeout));
        assert!(!is_no_answer(&api(503, None)));
        assert!(!is_no_answer(&api(404, Some(ErrorCode::NotFound))));
    }

    #[test]
    fn names_are_printable() {
        assert_eq!(Errno::ESTALE.name(), "ESTALE");
        assert_eq!(Errno(-1).name(), "EUNKNOWN");
    }

    #[test]
    fn long_and_invalid_joins_map_to_errnos() {
        use mindmount_proto::path::FsPath;
        let error = FsPath::root().join(&"x".repeat(256)).unwrap_err();
        assert_eq!(Errno::from(error), Errno::ENAMETOOLONG);
        let error = FsPath::root().join("..").unwrap_err();
        assert_eq!(Errno::from(error), Errno::EINVAL);
    }

    #[test]
    fn local_disk_errors_keep_their_number() {
        let full = io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(Errno::from(&full), Errno::ENOSPC);
        assert_eq!(Errno::from(&io::Error::other("no number")), Errno::EIO);
    }
}
