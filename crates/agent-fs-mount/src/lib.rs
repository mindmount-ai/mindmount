//! A FUSE mount of an agent-fs subtree. `core` holds all behaviour and has no FUSE types;
//! `adapter` and `runner` (Linux only) connect it to the kernel through `fuser`.

pub mod config;
pub mod names;
// pub mod errno;      // Task 2
// pub mod remote;     // Task 2
// pub mod notify;     // Task 3
// pub mod attr;       // Task 3
// pub mod inodes;     // Task 3
// pub mod meta;       // Task 3
// pub mod status;     // Task 3
// pub mod locks;      // Task 3
// pub mod workdir;    // Task 3
// pub mod content;    // Task 5
// pub mod buffer;     // Task 7
// pub mod prefetch;   // Task 11
// pub mod core;       // Task 3
// #[cfg(target_os = "linux")] pub mod adapter;  // Task 12
// #[cfg(target_os = "linux")] pub mod runner;   // Task 12

pub use config::{MountConfig, MountSettings};
