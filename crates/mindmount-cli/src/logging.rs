//! The CLI's log lines.

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// Quiet by default: only warnings, plus the mount's own progress.
pub const DEFAULT_LOG_FILTER: &str = "warn,mindmount_mount=info";

const LOG_FORMAT_VAR: &str = "MINDMOUNT_LOG_FORMAT";

/// A quiet mount hides its info lines: only warnings.
pub const QUIET_MOUNT_FILTER: &str = "warn";

/// `RUST_LOG` replaces the filter whole when it parses; an invalid one is ignored.
pub fn log_filter(rust_log: Option<&str>, quiet_mount: bool) -> EnvFilter {
    rust_log
        .and_then(|directives| EnvFilter::try_new(directives).ok())
        .unwrap_or_else(|| {
            EnvFilter::new(if quiet_mount {
                QUIET_MOUNT_FILTER
            } else {
                DEFAULT_LOG_FILTER
            })
        })
}

/// Logs to stderr, so log lines never mix into a command's output on stdout. The filter comes
/// from `RUST_LOG` when it parses, else `QUIET_MOUNT_FILTER` for a quiet mount or
/// `DEFAULT_LOG_FILTER`; `MINDMOUNT_LOG_FORMAT=json` (any case) switches to JSON lines. A
/// subscriber already installed is kept.
pub fn init(quiet_mount: bool) {
    let filter = log_filter(std::env::var("RUST_LOG").ok().as_deref(), quiet_mount);
    let json = std::env::var(LOG_FORMAT_VAR).is_ok_and(|value| value.eq_ignore_ascii_case("json"));
    let layer = fmt::layer().with_writer(std::io::stderr);
    let registry = tracing_subscriber::registry().with(filter);
    let _ = if json {
        registry.with(layer.json()).try_init()
    } else {
        registry.with(layer).try_init()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(directives: &str) -> String {
        EnvFilter::new(directives).to_string()
    }

    #[test]
    fn rust_log_replaces_the_filter_whole() {
        assert_eq!(log_filter(Some("debug"), true).to_string(), shown("debug"));
    }

    #[test]
    fn a_quiet_mount_logs_warnings_only() {
        assert_eq!(
            log_filter(None, true).to_string(),
            shown(QUIET_MOUNT_FILTER)
        );
    }

    #[test]
    fn otherwise_the_default_keeps_the_mounts_info_lines() {
        assert_eq!(
            log_filter(None, false).to_string(),
            shown(DEFAULT_LOG_FILTER)
        );
    }

    #[test]
    fn an_invalid_rust_log_falls_back_to_the_default() {
        assert_eq!(
            log_filter(Some("=="), true).to_string(),
            shown(QUIET_MOUNT_FILTER)
        );
        assert_eq!(
            log_filter(Some("=="), false).to_string(),
            shown(DEFAULT_LOG_FILTER)
        );
    }
}
