//! Delta writes: a file's new content built from its current version (the base) and a
//! librsync delta (large-file writes spec, "The applier"). The delta format and its decoder
//! are `mindmount_proto::delta`; this module applies a decoded delta to a stored base.

mod apply;
mod part_copy;
mod plan;
mod rehash;

pub use apply::{BaseContent, BaseStored, PART_COPY_MIN_BASE_BYTES, apply_delta};
