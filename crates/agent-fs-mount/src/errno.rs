use agent_fs_client::ClientError;
use agent_fs_proto::error::{ApiError, ErrorCode};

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
);

/// What the mount was doing; decides what a `412` means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Lookup,
    List,
    /// A version-pinned read (`If-Match` on `GET`).
    Read,
    /// An upload or append conditional on the base ETag.
    Save,
    /// An `O_EXCL` create (`If-None-Match: *`).
    ExclusiveCreate,
    Delete,
    Move,
}

/// Maps a client error to an error number (spec "Errors and failures").
pub fn errno_for(error: &ClientError, op: Op) -> Errno {
    match error {
        ClientError::Timeout => Errno::ETIMEDOUT,
        ClientError::Http(e) if e.is_timeout() => Errno::ETIMEDOUT,
        ClientError::Api { status, error } => api_errno(*status, error.as_ref(), op),
        // The token file is unreadable or holds no usable token: the mount cannot act.
        ClientError::TokenFile(_) | ClientError::InvalidToken => Errno::EACCES,
        ClientError::Http(_) | ClientError::Decode(_) | ClientError::MissingHeader(_) => Errno::EIO,
    }
}

fn api_errno(status: u16, error: Option<&ApiError>, op: Op) -> Errno {
    let conflict = || match op {
        Op::ExclusiveCreate => Errno::EEXIST,
        Op::Read | Op::Save | Op::Delete | Op::Move => Errno::ESTALE,
        Op::Lookup | Op::List => Errno::EIO,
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
        Some(ErrorCode::Unavailable | ErrorCode::Internal) => Errno::EIO,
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

pub fn is_version_conflict(error: &ClientError) -> bool {
    matches!(error, ClientError::Api { status: 412, .. })
        || error.code() == Some(ErrorCode::VersionConflict)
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
                redacted: None,
            }),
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

    #[test]
    fn only_a_real_404_is_absence() {
        assert!(is_not_found(&api(404, Some(ErrorCode::NotFound))));
        assert!(!is_not_found(&api(503, None)));
        assert!(!is_not_found(&ClientError::Timeout));
    }

    #[test]
    fn names_are_printable() {
        assert_eq!(Errno::ESTALE.name(), "ESTALE");
        assert_eq!(Errno(-1).name(), "EUNKNOWN");
    }
}
