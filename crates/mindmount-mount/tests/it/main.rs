//! The integration tests as one test binary. Each test binary starts its own Postgres
//! and S3 containers, so one binary per file spent most of the run starting containers.

#[path = "../common/mod.rs"]
mod common;

mod append;
mod chunk_cache;
mod copy;
mod delta;
mod dirs;
mod emptied_folders;
mod executable;
mod failures;
mod feed;
mod folder_prefetch;
mod group_commit;
mod local_only;
mod lookup;
mod namespace;
mod nfs_read;
mod nfs_write;
mod partial;
mod prefetch;
mod read_large;
mod read_small;
mod remote;
mod rewrite;
mod who_did_what;
mod workdir;
mod write;
