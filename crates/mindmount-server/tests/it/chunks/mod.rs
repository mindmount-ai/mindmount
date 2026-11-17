//! Chunked storage (spec `docs/specs/2026-11-17-chunked-storage.md`).

mod delta;
mod races;
mod release;
pub(crate) mod storage;
mod unused;
