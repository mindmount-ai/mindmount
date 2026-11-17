//! Delta writes: a file's new content built from its current version (the base) and a
//! librsync delta (large-file writes spec, "The applier"). The delta format and its decoder
//! are `mindmount_proto::delta`; this module applies a decoded delta to a stored base.

mod apply;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the delta's block builder takes these hashes up next"
    )
)]
mod rehash;

pub use apply::{BaseContent, BaseStored, apply_delta};
