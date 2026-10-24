use std::collections::HashMap;
use std::time::Duration;

use agent_fs_proto::path::FsPath;
use tokio::task::JoinSet;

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
    /// Uploads every dirty buffer within `deadline` (spec: SIGTERM or unmount). The saves
    /// run at once, so one slow file does not use up the deadline of the others (the
    /// `Remote` in-flight limit still bounds them). Files it cannot save are logged and
    /// listed in the report; their buffers stay in place.
    pub async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        let until = tokio::time::Instant::now() + deadline;
        let mut saves = JoinSet::new();
        let mut file_of_task = HashMap::new();
        for (ino, write) in self.live_writes() {
            let core = self.clone();
            let task = saves.spawn(async move {
                tokio::time::timeout_at(until, core.save_for_shutdown(ino, &write)).await
            });
            file_of_task.insert(task.id(), ino);
        }
        let mut report = ShutdownReport::default();
        while let Some(joined) = saves.join_next_with_id().await {
            match joined {
                Ok((_, Ok(Ok(Saved::Uploaded)))) => report.saved += 1,
                Ok((_, Ok(Ok(Saved::NothingToSave)))) => {}
                Ok((task, Ok(Err(_)) | Err(_))) => {
                    self.record_unsaved(file_of_task[&task], &mut report);
                }
                Err(panicked) => {
                    self.record_unsaved(file_of_task[&panicked.id()], &mut report);
                }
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
    /// in-flight flush of the same file instead of racing it. An unlinked or replaced file
    /// is never uploaded (spec "Writing"), so its buffer is not a save.
    async fn save_for_shutdown(&self, ino: Ino, write: &InstalledWrite) -> Result<Saved, Errno> {
        let _inode = self.lock_inode(ino).await;
        if self.is_orphaned(ino) {
            return Ok(Saved::NothingToSave);
        }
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
