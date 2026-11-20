//! What the FUSE and NFS runners share in their shutdown order.

use std::io;
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::core::{MountCore, ShutdownReport};

pub(crate) const FORCED_EXIT: &str = "forced exit: a second signal stopped the shutdown";

/// The part of `MountCore` the shutdown uses.
pub(crate) trait ShutdownCore {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport;
}

impl ShutdownCore for MountCore {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        MountCore::shutdown(self, deadline).await
    }
}

/// The runtime a runner serves the mount on.
pub(crate) fn mount_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("mindmount-mount")
        .build()
}

/// Logs a save pass's `ShutdownReport` as `pass`. A macro, so the line keeps the calling
/// runner's log target.
macro_rules! log_shutdown {
    ($report:expr, $pass:expr) => {{
        let report: &$crate::core::ShutdownReport = $report;
        tracing::info!(
            saved = report.saved,
            failed = report.failed.len(),
            "{}",
            $pass
        );
    }};
}
pub(crate) use log_shutdown;

/// `TerminationSignals`, or none (with a warning) when they cannot be listened to. A macro,
/// so the warning keeps the calling runner's log target.
macro_rules! termination_signals {
    () => {
        $crate::shutdown_order::TerminationSignals::listen().unwrap_or_else(|| {
            tracing::warn!("cannot listen for signals; running until unmounted");
            $crate::shutdown_order::TerminationSignals::NONE
        })
    };
}
pub(crate) use termination_signals;

/// SIGINT and SIGTERM.
pub(crate) trait Signals {
    async fn next(&mut self);
}

/// SIGTERM and SIGINT; with neither (`NONE`), the runner runs until unmounted.
pub(crate) struct TerminationSignals(Option<(Signal, Signal)>);

impl TerminationSignals {
    pub(crate) const NONE: Self = Self(None);

    /// Listens from now on; `None` when the signals cannot be listened to.
    pub(crate) fn listen() -> Option<Self> {
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(term), Ok(interrupt)) => Some(Self(Some((term, interrupt)))),
            _ => None,
        }
    }
}

impl Signals for TerminationSignals {
    async fn next(&mut self) {
        let Some((term, interrupt)) = &mut self.0 else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
}

/// Test fakes both runners' shutdown tests use.
#[cfg(test)]
pub(crate) mod fakes {
    use super::*;

    /// A core whose save never finishes: the server is gone and the deadline is far away.
    pub(crate) struct HangingCore;

    impl ShutdownCore for HangingCore {
        async fn shutdown(&self, _deadline: Duration) -> ShutdownReport {
            std::future::pending().await
        }
    }

    /// A runtime whose clock moves only when every task waits, so no real time passes.
    pub(crate) fn paused_clock() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
    }
}
