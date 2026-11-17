//! Chunked storage (spec `docs/specs/2026-11-17-chunked-storage.md`).

pub(crate) mod check;
mod copy;
mod delta;
mod manifest_route;
mod races;
mod release;
pub(crate) mod storage;
mod unused;
