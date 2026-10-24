use std::time::{Duration, Instant};

use agent_fs_proto::path::FsPath;

use crate::attr::Ino;
use crate::errno::Errno;

use super::{InstalledWrite, MountCore};

const NOT_SAVED_DETAIL: &str = "not saved before shutdown";

#[derive(Debug, Default)]
pub struct ShutdownReport {
    pub saved: usize,
    pub failed: Vec<FsPath>,
}

enum Saved {
    Uploaded,
    NothingToSave,
}

impl MountCore {
    /// Uploads every dirty buffer within `deadline` (spec: SIGTERM or unmount). Files it
    /// cannot save are logged and listed in the report; their buffers stay in place.
    pub async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        let until = Instant::now() + deadline;
        let mut report = ShutdownReport::default();
        for (ino, write) in self.live_writes() {
            let remaining = until.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.save_for_shutdown(ino, &write)).await {
                Ok(Ok(Saved::Uploaded)) => report.saved += 1,
                Ok(Ok(Saved::NothingToSave)) => {}
                Ok(Err(_)) | Err(_) => self.record_unsaved(ino, &mut report),
            }
        }
        report
    }

    /// Lost buffers were discarded and reported when their save was rejected.
    fn live_writes(&self) -> Vec<(Ino, InstalledWrite)> {
        self.inner
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(ino, file)| Some((*ino, file.write.clone()?)))
            .filter(|(_, write)| !write.facts.is_lost())
            .collect()
    }

    /// Takes the InodeLock first, like `flush` (Concurrency model rule 1), so it waits for an
    /// in-flight flush of the same file instead of racing it.
    async fn save_for_shutdown(&self, ino: Ino, write: &InstalledWrite) -> Result<Saved, Errno> {
        let _inode = self.lock_inode(ino).await;
        let mut state = write.state.lock().await;
        let was_dirty = state.dirty;
        self.commit(&mut state).await?;
        Ok(if was_dirty {
            Saved::Uploaded
        } else {
            Saved::NothingToSave
        })
    }

    fn record_unsaved(&self, ino: Ino, report: &mut ShutdownReport) {
        let path = self.path_of(ino).unwrap_or_else(|_| FsPath::root());
        self.inner
            .errors
            .record("shutdown", &path, Errno::EIO, NOT_SAVED_DETAIL);
        report.failed.push(path);
    }
}
