//! A FUSE mount of an mindmount subtree. `core` holds all behaviour and has no FUSE types;
//! `adapter` and `runner` (Linux only) connect it to the kernel through `fuser`.

#[cfg(target_os = "linux")]
pub(crate) mod adapter;
pub mod attr;
pub(crate) mod buffer;
pub(crate) mod config;
pub(crate) mod content;
pub mod core;
pub mod errno;
pub mod feed;
pub(crate) mod inodes;
pub(crate) mod locks;
pub(crate) mod lru;
pub(crate) mod meta;
pub mod names;
pub mod notify;
pub(crate) mod own_change_log;
pub(crate) mod prefetch;
pub(crate) mod prune_schedule;
pub(crate) mod ranges;
pub mod remote;
#[cfg(target_os = "linux")]
pub mod runner;
pub(crate) mod signature;
pub(crate) mod status;
#[cfg(test)]
mod test_support;
pub mod workdir;

pub use attr::{Attr, DirItem, Entry, Ino, Kind, Lookup, OpenMode, Opened, SetAttr, StatFs};
pub use config::{
    Backend, ConfigError, DEFAULT_NFS_SAVE_IDLE, EntryOwner, MountConfig, MountSettings, Os,
};
pub use content::{RANGE_BYTES, RANGES_PER_CHUNK};
pub use core::{MountCore, ShutdownReport};
pub use errno::Errno;
