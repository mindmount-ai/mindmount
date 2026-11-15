use std::collections::HashMap;
use std::time::Duration;

use mindmount_proto::path::FsPath;
use tokio::task::JoinSet;

use crate::attr::Ino;
use crate::errno::{Errno, LoggedOp};

use super::{InstalledWrite, MountCore};

const NOT_SAVED_DETAIL: &str = "not saved before shutdown";
const DEADLINE_PASSED: &str = "the deadline passed";
const STILL_QUEUED: &str = "still queued when the deadline passed (the batch was not answered)";
const REFUSED: &str = "refused (its batch was refused as a whole; not sent again)";
const SAVE_PANICKED: &str = "the save panicked";
const DELETE_STILL_QUEUED: &str =
    "not deleted before shutdown: still queued or unanswered when the deadline passed";

/// What `shutdown` did: how many buffers it uploaded, and the files it could not save or
/// delete (each also logged).
#[derive(Debug, Default)]
pub struct ShutdownReport {
    pub saved: usize,
    pub failed: Vec<FsPath>,
}

enum Saved {
    Uploaded,
    NothingToSave,
    /// Its queued save was not sent in time; never saved beside the queue.
    StillQueued,
    /// Its batch was refused and it has not changed since (spec "A whole batch refused").
    Refused,
}

impl MountCore {
    /// Uploads every dirty buffer within `deadline` (spec: SIGTERM or unmount). The queue
    /// goes first, batch after batch (spec "Unmount and shutdown"); then the saves the queue
    /// does not take run at once, so one slow file does not use up the deadline of the others
    /// (the `Remote` in-flight limit still bounds them). Files it cannot save, queued ones
    /// included, are logged and listed in the report; their buffers stay in place unless the
    /// server rejected the save.
    pub async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        let until = tokio::time::Instant::now() + deadline;
        self.send_queue_until(until).await;
        // Files too large for a batch are saved directly in their own tasks. One still
        // running at the deadline holds its file's lock, so the save below records it.
        let _ =
            tokio::time::timeout_at(until, self.inner.group_commit.wait_for_direct_saves()).await;
        let mut saves = JoinSet::new();
        let mut file_of_task = HashMap::new();
        // Lost buffers were discarded and reported when their save was rejected.
        for (ino, write) in self.inner.files.live_writes() {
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
                Ok((task, Ok(Ok(Saved::StillQueued)))) => {
                    self.record_unsaved(file_of_task[&task], STILL_QUEUED, &mut report);
                }
                Ok((task, Ok(Ok(Saved::Refused)))) => {
                    self.record_unsaved(file_of_task[&task], REFUSED, &mut report);
                }
                Ok((task, Ok(Err(errno)))) => {
                    let cause = format!("the save failed with {}", errno.name());
                    self.record_unsaved(file_of_task[&task], &cause, &mut report);
                }
                Ok((task, Err(_elapsed))) => {
                    self.record_unsaved(file_of_task[&task], DEADLINE_PASSED, &mut report);
                }
                Err(panicked) => {
                    self.record_unsaved(file_of_task[&panicked.id()], SAVE_PANICKED, &mut report);
                }
            }
        }
        for path in self.inner.group_commit.unsent_deletes() {
            self.inner
                .errors
                .record(LoggedOp::Shutdown, &path, Errno::EIO, DELETE_STILL_QUEUED);
            report.failed.push(path);
        }
        // The report says what is not saved: a retry landing later would make it untrue.
        self.inner.group_commit.close();
        report
    }

    /// Has the sender send the queue until it is empty or `until` passes. A batch whose
    /// answer was lost is back in the queue and sent again, so a failed wait waits again.
    async fn send_queue_until(&self, until: tokio::time::Instant) {
        loop {
            let sent = tokio::time::timeout_at(until, self.send_queue_and_wait()).await;
            if sent.is_err() || self.inner.group_commit.is_idle() {
                return;
            }
        }
    }

    /// Takes a path pass and then the InodeLock first, like `flush` (spec "Lock order",
    /// Concurrency model rule 1), so it waits for a rename above the file and for an
    /// in-flight flush of the same file instead of racing them. An unlinked or replaced file
    /// is never uploaded (spec "Writing"), so its buffer is not a save.
    async fn save_for_shutdown(&self, ino: Ino, write: &InstalledWrite) -> Result<Saved, Errno> {
        let _pass = self.pass_for(ino).await?;
        let inode = self.lock_inode(ino).await;
        if self.is_orphaned(ino) {
            return Ok(Saved::NothingToSave);
        }
        let mut state = write.state.lock().await;
        if state.in_group_commit() && !self.inner.group_commit.is_idle() {
            return Ok(Saved::StillQueued);
        }
        if state.is_refused() {
            return Ok(Saved::Refused);
        }
        let was_dirty = state.is_dirty();
        self.commit(&inode, &mut state).await?;
        Ok(if was_dirty {
            Saved::Uploaded
        } else {
            Saved::NothingToSave
        })
    }

    fn record_unsaved(&self, ino: Ino, cause: &str, report: &mut ShutdownReport) {
        let path = self.path_for_log(ino);
        let detail = format!("{NOT_SAVED_DETAIL}: {cause}");
        self.inner
            .errors
            .record(LoggedOp::Shutdown, &path, Errno::EIO, &detail);
        report.failed.push(path);
    }
}
