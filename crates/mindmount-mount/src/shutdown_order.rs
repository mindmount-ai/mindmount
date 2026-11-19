//! What the FUSE and NFS runners share in their shutdown order.

use std::time::Duration;

use crate::core::{MountCore, ShutdownReport};

/// The part of `MountCore` the shutdown uses.
pub(crate) trait ShutdownCore {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport;
}

impl ShutdownCore for MountCore {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        MountCore::shutdown(self, deadline).await
    }
}
