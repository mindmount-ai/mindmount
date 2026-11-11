use crate::attr::{ERRORS_FILE_INO, Ino, Kind, ROOT_INO, STATUS_DIR_INO, STATUS_FILE_INO};
use crate::errno::Errno;
use crate::names::STATUS_DIR_NAME;

const ERRORS_FILE_NAME: &str = "errors";
const STATUS_FILE_NAME: &str = "status";

/// The mount's own read-only entries, answered without a server: the status folder at the
/// root and the two files inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VirtualNode {
    StatusDir,
    /// `/.mindmount/errors`: the failures worth reading later.
    ErrorsFile,
    /// `/.mindmount/status`: one `key: value` per line, for people and health checks.
    StatusFile,
}

impl VirtualNode {
    /// The status folder's entries, in listing order.
    pub const STATUS_DIR_FILES: [VirtualNode; 2] =
        [VirtualNode::ErrorsFile, VirtualNode::StatusFile];

    pub fn from_ino(ino: Ino) -> Option<Self> {
        match ino {
            STATUS_DIR_INO => Some(Self::StatusDir),
            ERRORS_FILE_INO => Some(Self::ErrorsFile),
            STATUS_FILE_INO => Some(Self::StatusFile),
            _ => None,
        }
    }

    /// The virtual entry `name` names inside `parent`, if any.
    pub fn named(parent: Ino, name: &str) -> Option<Self> {
        match (parent, name) {
            (ROOT_INO, STATUS_DIR_NAME) => Some(Self::StatusDir),
            (STATUS_DIR_INO, ERRORS_FILE_NAME) => Some(Self::ErrorsFile),
            (STATUS_DIR_INO, STATUS_FILE_NAME) => Some(Self::StatusFile),
            _ => None,
        }
    }

    pub fn ino(self) -> Ino {
        match self {
            Self::StatusDir => STATUS_DIR_INO,
            Self::ErrorsFile => ERRORS_FILE_INO,
            Self::StatusFile => STATUS_FILE_INO,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::StatusDir => STATUS_DIR_NAME,
            Self::ErrorsFile => ERRORS_FILE_NAME,
            Self::StatusFile => STATUS_FILE_NAME,
        }
    }

    pub fn kind(self) -> Kind {
        match self {
            Self::StatusDir => Kind::Dir,
            Self::ErrorsFile | Self::StatusFile => Kind::File,
        }
    }
}

/// The status folder is read-only and its name is reserved at the root: nothing is created,
/// removed or renamed there.
pub(crate) fn refuse_virtual(parent: Ino, name: &str) -> Result<(), Errno> {
    match (parent, name) {
        (STATUS_DIR_INO, _) => Err(Errno::EROFS),
        (ROOT_INO, STATUS_DIR_NAME) => Err(Errno::EPERM),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use crate::attr::FIRST_DYNAMIC_INO;

    use super::*;

    const ALL: [VirtualNode; 3] = [
        VirtualNode::StatusDir,
        VirtualNode::ErrorsFile,
        VirtualNode::StatusFile,
    ];

    #[test]
    fn each_node_round_trips_through_its_inode_number() {
        for node in ALL {
            assert_eq!(VirtualNode::from_ino(node.ino()), Some(node));
        }
    }

    #[test]
    fn real_inodes_are_not_virtual() {
        assert_eq!(VirtualNode::from_ino(ROOT_INO), None);
        assert_eq!(VirtualNode::from_ino(FIRST_DYNAMIC_INO), None);
    }

    #[test]
    fn nodes_are_found_by_name_only_in_their_parent() {
        assert_eq!(
            VirtualNode::named(ROOT_INO, ".mindmount"),
            Some(VirtualNode::StatusDir)
        );
        assert_eq!(
            VirtualNode::named(STATUS_DIR_INO, "errors"),
            Some(VirtualNode::ErrorsFile)
        );
        assert_eq!(
            VirtualNode::named(STATUS_DIR_INO, "status"),
            Some(VirtualNode::StatusFile)
        );
        assert_eq!(VirtualNode::named(ROOT_INO, "status"), None);
        assert_eq!(VirtualNode::named(STATUS_DIR_INO, "real.txt"), None);
        assert_eq!(VirtualNode::named(FIRST_DYNAMIC_INO, ".mindmount"), None);
    }

    #[test]
    fn the_status_folder_takes_no_changes_and_its_name_is_reserved() {
        assert_eq!(refuse_virtual(STATUS_DIR_INO, "new.txt"), Err(Errno::EROFS));
        assert_eq!(refuse_virtual(STATUS_DIR_INO, "status"), Err(Errno::EROFS));
        assert_eq!(refuse_virtual(ROOT_INO, ".mindmount"), Err(Errno::EPERM));
        assert_eq!(refuse_virtual(ROOT_INO, "notes.md"), Ok(()));
        assert_eq!(refuse_virtual(FIRST_DYNAMIC_INO, ".mindmount"), Ok(()));
    }
}
