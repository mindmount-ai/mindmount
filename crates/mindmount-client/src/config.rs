use std::time::Duration;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Above the server's default 10 s search budget, so a search that runs out of budget
/// returns its truncated result instead of timing out here.
const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Above the server's default waits for a buffered-body slot (10 s) and an upload slot
/// (30 s), so an edit or write-batch the server holds gets its answer, a `503` included.
const DEFAULT_QUEUED_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(10);
/// An upload of known length may take `request_timeout` plus its length at this rate.
const DEFAULT_MIN_UPLOAD_BYTES_PER_SEC: u64 = 1024 * 1024;
const DEFAULT_RETRY_ATTEMPTS: u32 = 3;
const DEFAULT_RETRY_DELAYS_MS: [u64; 3] = [100, 400, 1_600];

/// How often, and after which pauses, a retryable request is sent again.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Total attempts, the first one included.
    pub attempts: u32,
    /// The pause before each retry; the last one repeats.
    pub delays: Vec<Duration>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_RETRY_ATTEMPTS,
            delays: DEFAULT_RETRY_DELAYS_MS
                .iter()
                .map(|ms| Duration::from_millis(*ms))
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Total deadline of a metadata call (stat, list, delete, move).
    pub request_timeout: Duration,
    /// Total deadline of a search (glob, tree, changes). Must exceed the server's
    /// `search_time_budget_ms`.
    pub search_timeout: Duration,
    /// Total deadline of an edit or write-batch, which the server may hold until a slot
    /// frees; also how long an upload of unknown length may wait for its answer after its
    /// body ends.
    pub queued_timeout: Duration,
    pub connect_timeout: Duration,
    /// A response that delivers no bytes for this long fails.
    pub stall_timeout: Duration,
    /// Sets an upload's deadline: `request_timeout` plus its length at this rate.
    pub min_upload_bytes_per_sec: u64,
    pub retry: RetryPolicy,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            search_timeout: DEFAULT_SEARCH_TIMEOUT,
            queued_timeout: DEFAULT_QUEUED_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            min_upload_bytes_per_sec: DEFAULT_MIN_UPLOAD_BYTES_PER_SEC,
            retry: RetryPolicy::default(),
        }
    }
}
