use mindmount_proto::ids::ETag;

use crate::attr::{Ino, Kind};
use crate::errno::Errno;

/// What `rename` found at the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RenameTarget {
    Free,
    File {
        ino: Option<Ino>,
        etag: Option<ETag>,
    },
    Folder,
    /// A new file that exists only in this mount (not uploaded yet). The server has nothing
    /// at that name as far as this mount knows, so the move must not overwrite one.
    LocalFile,
    /// A folder that exists only in this mount; `rename` may replace it while it is empty.
    LocalFolder {
        empty: bool,
    },
}

/// What the server move does to the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplacePlan {
    /// Nothing on the server is replaced: a destination that appeared after the mount
    /// looked fails the move.
    KeepTarget,
    /// The move replaces the server file at the destination, conditional on its base ETag.
    ReplaceFile {
        ino: Option<Ino>,
        etag: Option<ETag>,
    },
}

/// What `rename` moves, resolved once its locks are held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenameSource {
    /// A folder that exists only in this mount (made by `mkdir`, or emptied here): moved
    /// in the inode table, with no server move.
    LocalFolder,
    /// A file not uploaded yet: uploaded first, then moved on the server.
    PendingCreate(Ino),
    /// An entry the server has, of this kind.
    Server(Kind),
}

impl RenameSource {
    pub fn kind(&self) -> Kind {
        match self {
            RenameSource::LocalFolder => Kind::Dir,
            RenameSource::PendingCreate(_) => Kind::File,
            RenameSource::Server(kind) => *kind,
        }
    }
}

/// Spec "Rename": whether a source of `source_kind` may take the destination's name, and
/// how. A symlink moves like a file.
pub(crate) fn replace_plan(source_kind: Kind, target: RenameTarget) -> Result<ReplacePlan, Errno> {
    let source_is_dir = source_kind == Kind::Dir;
    match target {
        RenameTarget::Free => Ok(ReplacePlan::KeepTarget),
        RenameTarget::LocalFolder { .. } if !source_is_dir => Err(Errno::EISDIR),
        RenameTarget::LocalFolder { empty: false } => Err(Errno::ENOTEMPTY),
        RenameTarget::LocalFolder { empty: true } => Ok(ReplacePlan::KeepTarget),
        RenameTarget::Folder if source_is_dir => Err(Errno::ENOTEMPTY),
        RenameTarget::Folder => Err(Errno::EISDIR),
        RenameTarget::File { .. } | RenameTarget::LocalFile if source_is_dir => Err(Errno::ENOTDIR),
        // The local file is orphaned by the inode rename; if another mount created the name
        // meanwhile, the move fails and the rename is `ESTALE`.
        RenameTarget::LocalFile => Ok(ReplacePlan::KeepTarget),
        RenameTarget::File { ino, etag } => Ok(ReplacePlan::ReplaceFile { ino, etag }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET_INO: Ino = Ino(40);

    fn server_file() -> RenameTarget {
        RenameTarget::File {
            ino: Some(TARGET_INO),
            etag: Some(ETag::from("\"n:3\"")),
        }
    }

    fn replaces_server_file() -> ReplacePlan {
        ReplacePlan::ReplaceFile {
            ino: Some(TARGET_INO),
            etag: Some(ETag::from("\"n:3\"")),
        }
    }

    #[test]
    fn anything_moves_onto_a_free_name() {
        for kind in [Kind::File, Kind::Dir, Kind::Symlink] {
            assert_eq!(
                replace_plan(kind, RenameTarget::Free),
                Ok(ReplacePlan::KeepTarget)
            );
        }
    }

    #[test]
    fn a_file_replaces_a_server_file_conditionally() {
        assert_eq!(
            replace_plan(Kind::File, server_file()),
            Ok(replaces_server_file())
        );
        assert_eq!(
            replace_plan(Kind::Symlink, server_file()),
            Ok(replaces_server_file())
        );
    }

    #[test]
    fn a_file_takes_the_name_of_a_local_file_without_replacing_on_the_server() {
        assert_eq!(
            replace_plan(Kind::File, RenameTarget::LocalFile),
            Ok(ReplacePlan::KeepTarget)
        );
    }

    #[test]
    fn a_file_onto_a_folder_is_eisdir() {
        for target in [
            RenameTarget::Folder,
            RenameTarget::LocalFolder { empty: true },
            RenameTarget::LocalFolder { empty: false },
        ] {
            assert_eq!(replace_plan(Kind::File, target), Err(Errno::EISDIR));
        }
    }

    #[test]
    fn a_folder_replaces_only_an_empty_local_folder() {
        assert_eq!(
            replace_plan(Kind::Dir, RenameTarget::LocalFolder { empty: true }),
            Ok(ReplacePlan::KeepTarget)
        );
    }

    #[test]
    fn a_folder_onto_a_local_folder_with_entries_is_enotempty() {
        assert_eq!(
            replace_plan(Kind::Dir, RenameTarget::LocalFolder { empty: false }),
            Err(Errno::ENOTEMPTY)
        );
    }

    #[test]
    fn a_folder_onto_a_server_folder_is_enotempty() {
        assert_eq!(
            replace_plan(Kind::Dir, RenameTarget::Folder),
            Err(Errno::ENOTEMPTY)
        );
    }

    #[test]
    fn a_folder_onto_a_file_is_enotdir() {
        assert_eq!(replace_plan(Kind::Dir, server_file()), Err(Errno::ENOTDIR));
        assert_eq!(
            replace_plan(Kind::Dir, RenameTarget::LocalFile),
            Err(Errno::ENOTDIR)
        );
    }

    #[test]
    fn a_rename_source_knows_its_kind() {
        assert_eq!(RenameSource::LocalFolder.kind(), Kind::Dir);
        assert_eq!(RenameSource::PendingCreate(TARGET_INO).kind(), Kind::File);
        assert_eq!(RenameSource::Server(Kind::Symlink).kind(), Kind::Symlink);
    }
}
