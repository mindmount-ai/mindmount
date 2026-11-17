//! Chunked storage (spec `docs/specs/2026-11-17-chunked-storage.md`): a file over the inline
//! limit is a list of 4 MiB chunks, each its own object, shared by every node and version that
//! holds its id.

pub mod release;
