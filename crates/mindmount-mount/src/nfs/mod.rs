//! The NFS backend (spec "The adapter", macOS mount): `NfsMount` serves `MountCore` through
//! the vendored NFSv3 server, which the system's NFS client mounts over loopback. Built on
//! every Unix target, Linux included, so it is tested where FUSE is.

mod adapter;
pub mod attrs;
pub mod errors;
pub mod folder_times;
mod listings;
pub mod mount_table;
mod open_files;
pub mod options;
pub mod runner;
pub mod sessions;

pub use adapter::NfsMount;
pub use mindmount_nfs as server;
