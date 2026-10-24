//! A FUSE mount of an agent-fs subtree. `core` holds all behaviour and has no FUSE types;
//! `adapter` and `runner` (Linux only) connect it to the kernel through `fuser`.

#[cfg(target_os = "linux")]
pub mod adapter;
pub mod attr;
pub mod buffer;
pub mod config;
pub mod content;
pub mod core;
pub mod errno;
pub mod inodes;
pub mod locks;
pub mod meta;
pub mod names;
pub mod notify;
pub mod prefetch;
pub mod remote;
#[cfg(target_os = "linux")]
pub mod runner;
pub mod status;
pub mod workdir;

pub use attr::{Attr, DirItem, Entry, Ino, Kind, Lookup, OpenMode, Opened, SetAttr, StatFs};
pub use config::{MountConfig, MountSettings};
pub use core::{MountCore, ShutdownReport};
pub use errno::Errno;
