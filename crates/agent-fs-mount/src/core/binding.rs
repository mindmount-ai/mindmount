use agent_fs_proto::path::FsPath;

use crate::attr::Ino;
use crate::errno::Errno;
use crate::inodes::{InodeTable, Origin};

use super::VirtualNode;

/// What an inode number stands for now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Binding {
    /// Named by `path` in the inode table.
    Live {
        path: FsPath,
        origin: Origin,
    },
    /// Unlinked or replaced while open: its handles keep working, nothing is uploaded, and
    /// its old path names another file or nothing.
    Orphaned,
    Virtual(VirtualNode),
    /// Never handed out by this mount.
    Unknown,
}

impl Binding {
    pub fn of(inodes: &InodeTable, ino: Ino) -> Self {
        if let Some(node) = VirtualNode::from_ino(ino) {
            return Self::Virtual(node);
        }
        match inodes.get(ino) {
            None => Self::Unknown,
            Some(inode) if inode.orphaned => Self::Orphaned,
            Some(inode) => Self::Live {
                path: inode.path.clone(),
                origin: inode.origin,
            },
        }
    }

    /// Whether `ino` is `Orphaned` in `inodes`, without building the binding.
    pub fn is_orphaned_in(inodes: &InodeTable, ino: Ino) -> bool {
        VirtualNode::from_ino(ino).is_none() && inodes.get(ino).is_some_and(|inode| inode.orphaned)
    }

    /// The origin of an inode still named by `path`: `ENOENT` if a rename or unlink that held
    /// its InodeLock first took the name away.
    pub fn origin_at(&self, path: &FsPath) -> Result<Origin, Errno> {
        match self {
            Self::Live { path: live, origin } if live == path => Ok(*origin),
            _ => Err(Errno::ENOENT),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::attr::{Kind, ROOT_INO, STATUS_FILE_INO};

    use super::*;

    const NEVER_HANDED_OUT: Ino = 9_999;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn a_named_inode_is_live_with_its_path_and_origin() {
        let mut inodes = InodeTable::new(FsPath::root());
        let ino = inodes.add_local(&p("/new.txt"), Kind::File, Origin::PendingCreate);
        assert_eq!(
            Binding::of(&inodes, ino),
            Binding::Live {
                path: p("/new.txt"),
                origin: Origin::PendingCreate,
            }
        );
        assert_eq!(
            Binding::of(&inodes, ROOT_INO),
            Binding::Live {
                path: FsPath::root(),
                origin: Origin::Server,
            }
        );
    }

    #[test]
    fn a_detached_inode_is_orphaned() {
        let mut inodes = InodeTable::new(FsPath::root());
        let ino = inodes.ino_for(&p("/a.txt"), Kind::File);
        inodes.detach(&p("/a.txt"));
        assert_eq!(Binding::of(&inodes, ino), Binding::Orphaned);
        assert!(Binding::is_orphaned_in(&inodes, ino));
        assert!(!Binding::is_orphaned_in(&inodes, ROOT_INO));
        assert!(!Binding::is_orphaned_in(&inodes, NEVER_HANDED_OUT));
    }

    #[test]
    fn virtual_and_unknown_inodes_are_told_apart() {
        let inodes = InodeTable::new(FsPath::root());
        assert_eq!(
            Binding::of(&inodes, STATUS_FILE_INO),
            Binding::Virtual(VirtualNode::StatusFile)
        );
        assert_eq!(Binding::of(&inodes, NEVER_HANDED_OUT), Binding::Unknown);
    }

    #[test]
    fn only_an_inode_still_named_by_the_path_has_an_origin_there() {
        let mut inodes = InodeTable::new(FsPath::root());
        let ino = inodes.ino_for(&p("/a.txt"), Kind::File);
        let live = Binding::of(&inodes, ino);
        assert_eq!(live.origin_at(&p("/a.txt")), Ok(Origin::Server));
        assert_eq!(live.origin_at(&p("/b.txt")), Err(Errno::ENOENT));
        inodes.detach(&p("/a.txt"));
        let orphan = Binding::of(&inodes, ino);
        assert_eq!(orphan.origin_at(&p("/a.txt")), Err(Errno::ENOENT));
        assert_eq!(Binding::Unknown.origin_at(&p("/a.txt")), Err(Errno::ENOENT));
    }
}
