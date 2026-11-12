//! Caps the server and the mount both read, so the two sides cannot disagree. They are not
//! server settings for the same reason.

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// The most items one `POST /v1/batch` may carry.
pub const BATCH_MAX_ITEMS: usize = 1_000;
/// The most bytes the put bodies of one batch may add up to.
pub const BATCH_MAX_BYTES: usize = 64 * MIB;
/// Room on top of `BATCH_MAX_BYTES` for the `items` part and the part headers.
pub const BATCH_OVERHEAD_BYTES: usize = 8 * MIB;
/// The inline limit of a tenant that has not set its own. The mount starts from it as its
/// guess of the tenant's limit, and adopts the value each batch answer carries.
pub const DEFAULT_INLINE_MAX_BYTES: usize = 256 * KIB;
