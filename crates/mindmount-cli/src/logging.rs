//! The CLI's log lines.

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// Quiet by default: only warnings, plus the mount's own progress.
pub const DEFAULT_LOG_FILTER: &str = "warn,mindmount_mount=info";

const LOG_FORMAT_VAR: &str = "MINDMOUNT_LOG_FORMAT";

/// Logs to stderr, so log lines never mix into a command's output on stdout. The filter comes
/// from `RUST_LOG` when it parses, else `DEFAULT_LOG_FILTER`; `MINDMOUNT_LOG_FORMAT=json` (any
/// case) switches to JSON lines. A subscriber already installed is kept.
///
/// `_quiet_mount` is not used yet: the mount's quiet setting is wired in separately.
pub fn init(_quiet_mount: bool) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let json = std::env::var(LOG_FORMAT_VAR).is_ok_and(|value| value.eq_ignore_ascii_case("json"));
    let layer = fmt::layer().with_writer(std::io::stderr);
    let registry = tracing_subscriber::registry().with(filter);
    let _ = if json {
        registry.with(layer.json()).try_init()
    } else {
        registry.with(layer).try_init()
    };
}
