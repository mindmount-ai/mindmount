//! Delta writes: a file's new content built from its current version (the base) and a
//! librsync delta (large-file writes spec, "The applier"; chunked storage spec §3, "A delta
//! write"). The delta format and its decoder are `mindmount_proto::delta`; this module applies
//! a decoded delta to a stored base.

mod apply;
mod blocks;

pub use apply::{BaseContent, BaseStored, DeltaReader, Span, apply_delta};
pub use blocks::{BlockPlanner, BlockStep};
