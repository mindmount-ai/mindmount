//! A FUSE mount of an agent-fs subtree. `core` holds all behaviour and has no FUSE types;
//! `adapter` and `runner` (Linux only) connect it to the kernel through `fuser`.

pub mod attr;
pub mod config;
pub mod content;
pub mod errno;
pub mod inodes;
pub mod locks;
pub mod meta;
pub mod names;
pub mod notify;
pub mod remote;
pub mod status;
pub mod workdir;
// pub mod buffer;     // Task 7
// pub mod prefetch;   // Task 11
pub mod core;
// #[cfg(target_os = "linux")] pub mod adapter;  // Task 12
// #[cfg(target_os = "linux")] pub mod runner;   // Task 12

pub use attr::{Attr, DirItem, Entry, Ino, Kind, Lookup, OpenMode, Opened};
pub use config::{MountConfig, MountSettings};
pub use core::MountCore;
pub use errno::Errno;
