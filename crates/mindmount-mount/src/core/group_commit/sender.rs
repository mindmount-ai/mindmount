//! The sender: one task per mount sends the queue as batches, one batch in flight (spec "The
//! sender"). It holds a file's mount file lock only to copy the buffer and to apply the
//! result, never across the send, and it never takes a path pass.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use mindmount_client::BatchRequest;
use mindmount_proto::DEFAULT_INLINE_MAX_BYTES;
use mindmount_proto::api::{BatchItem, BatchPut};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::Instant;

use super::{Condition, Entry, EntryKind, Queue};
use crate::attr::Ino;
use crate::buffer::{GroupSend, PendingUpload, WriteState};
use crate::core::write::{Attempt, UploadOutcome, outcome_unknown};
use crate::core::{Binding, Inner, MountCore, log_failure_records};
use crate::errno::{Errno, LoggedOp, Op, errno_for};
use crate::locks::InodeGuard;
use crate::remote::{Fresh, RemoteResult};

/// `if_none_match` of a put whose path must not exist.
const IF_NONE_MATCH_ANY: &str = "*";
const DIRECT_SAVE_FAILED: &str =
    "the queued save, saved directly (too large for a batch, or a replay), failed";
const MISSING_RECORD: &str = "the batch answered a put without its record";
const DISCARDED_AFTER_QUEUED_SAVE: &str =
    "unsaved changes discarded: the queued save did not save them and no handle is left";

/// The queue, the sender's state, and what the mount knows of the tenant (spec "Mount: group
/// commit"). Owned by the core; the sender task shares only `Shared`, so dropping the core
/// ends it.
pub(crate) struct GroupCommit {
    shared: Arc<Shared>,
    started: AtomicBool,
    /// The tenant's inline limit as the last batch answer gave it: a save above it is
    /// uploaded directly.
    inline_limit: AtomicU64,
}

struct Shared {
    state: Mutex<SenderState>,
    /// Wakes the sender: an entry was queued, a waiter wants the queue sent, or the core
    /// was dropped.
    wake: Notify,
    /// Wakes waiters: a batch's results were applied.
    sent: Notify,
    /// Left-over direct saves running in their own tasks (`copy_put`), and their end.
    direct_saves: AtomicUsize,
    direct_saves_done: Notify,
}

/// Counts one running left-over direct save, until dropped.
struct DirectSaveRunning(Arc<Shared>);

impl Drop for DirectSaveRunning {
    fn drop(&mut self) {
        self.0.direct_saves.fetch_sub(1, Ordering::AcqRel);
        self.0.direct_saves_done.notify_waiters();
    }
}

#[derive(Default)]
struct SenderState {
    queue: Queue,
    in_flight: Option<InFlight>,
    /// When the oldest entry still queued was queued: the window runs from then.
    window_started: Option<Instant>,
    /// Waiters asked for every entry queued before this order number to go at once.
    send_now_before: u64,
    /// Batches whose request failed as a whole, and the last such failure.
    failed_batches: u64,
    last_failure: Option<Errno>,
    closed: bool,
}

struct InFlight {
    first_seq: u64,
    paths: Vec<FsPath>,
}

impl SenderState {
    /// Every entry queued before order number `seq` has been sent and its result applied.
    fn sent_before(&self, seq: u64) -> bool {
        let queued = self.queue.first_seq().is_some_and(|first| first < seq);
        let in_flight = self
            .in_flight
            .as_ref()
            .is_some_and(|batch| batch.first_seq < seq);
        !queued && !in_flight
    }

    /// A full batch is waiting, or a waiter wants the queue sent: no window.
    fn send_now(&self) -> bool {
        self.queue.is_full()
            || self
                .queue
                .first_seq()
                .is_some_and(|first| first < self.send_now_before)
    }
}

impl Default for GroupCommit {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                wake: Notify::new(),
                sent: Notify::new(),
                direct_saves: AtomicUsize::new(0),
                direct_saves_done: Notify::new(),
            }),
            started: AtomicBool::new(false),
            inline_limit: AtomicU64::new(DEFAULT_INLINE_MAX_BYTES as u64),
        }
    }
}

impl Drop for GroupCommit {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.wake.notify_one();
    }
}

impl GroupCommit {
    pub fn inline_limit(&self) -> u64 {
        self.inline_limit.load(Ordering::Relaxed)
    }

    /// Queues `entry` and wakes the sender, starting it on the first entry.
    pub fn push(&self, entry: Entry, core: &MountCore) {
        {
            let mut state = self.shared.state.lock().unwrap();
            state.queue.push(entry);
            state.window_started.get_or_insert_with(Instant::now);
        }
        self.start_sender(core);
        self.shared.wake.notify_one();
    }

    /// Started by the first entry, not by `MountCore::new`: that is not async and runs
    /// outside a runtime in some tests, where `tokio::spawn` panics.
    fn start_sender(&self, core: &MountCore) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let window = core.inner.config.group_commit_window;
        tokio::spawn(run(
            self.shared.clone(),
            Arc::downgrade(&core.inner),
            window,
        ));
    }

    /// An entry for `path` is queued or in flight.
    pub fn holds(&self, path: &FsPath) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.queue.entry_for(path).is_some()
            || state
                .in_flight
                .as_ref()
                .is_some_and(|batch| batch.paths.contains(path))
    }

    /// The status file's two lines: entries queued, and items in the batch in flight.
    pub fn status(&self) -> (usize, usize) {
        let state = self.shared.state.lock().unwrap();
        let in_flight = state
            .in_flight
            .as_ref()
            .map_or(0, |batch| batch.paths.len());
        (state.queue.len(), in_flight)
    }

    /// Spec "Waiting": waits for the batch in flight, has what is queued now sent at once,
    /// and waits for its answer. A batch that failed as a whole meanwhile is the error.
    pub async fn send_and_wait(&self) -> Result<(), Errno> {
        let (target, failures_before) = {
            let mut state = self.shared.state.lock().unwrap();
            let target = state.queue.next_seq();
            if state.sent_before(target) {
                return Ok(());
            }
            state.send_now_before = state.send_now_before.max(target);
            (target, state.failed_batches)
        };
        self.shared.wake.notify_one();
        loop {
            let sent = self.shared.sent.notified();
            tokio::pin!(sent);
            // Registered before the check, so a batch applied in between still wakes it.
            sent.as_mut().enable();
            {
                let state = self.shared.state.lock().unwrap();
                if state.sent_before(target) {
                    return match state.last_failure {
                        Some(errno) if state.failed_batches > failures_before => Err(errno),
                        _ => Ok(()),
                    };
                }
            }
            sent.await;
        }
    }

    /// Nothing queued and no batch in flight.
    pub fn is_idle(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.queue.is_empty() && state.in_flight.is_none()
    }

    /// Waits for the left-over direct saves still running (shutdown: the core must not go
    /// with an upload half done and no record of it).
    pub async fn wait_for_direct_saves(&self) {
        loop {
            let done = self.shared.direct_saves_done.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            if self.shared.direct_saves.load(Ordering::Acquire) == 0 {
                return;
            }
            done.await;
        }
    }

    fn direct_save_started(&self) -> DirectSaveRunning {
        self.shared.direct_saves.fetch_add(1, Ordering::AcqRel);
        DirectSaveRunning(self.shared.clone())
    }

    /// Takes the next batch from the queue and marks it in flight.
    fn take_batch(&self) -> Vec<Entry> {
        let mut state = self.shared.state.lock().unwrap();
        let first_seq = state.queue.first_seq().unwrap_or(state.queue.next_seq());
        let batch = state.queue.take_batch();
        if state.queue.is_empty() {
            state.window_started = None;
        }
        state.in_flight = Some(InFlight {
            first_seq,
            paths: batch.iter().map(|entry| entry.path.clone()).collect(),
        });
        batch
    }

    /// The batch's results are applied: waiters may go on.
    fn finish_batch(&self, failure: Option<Errno>) {
        {
            let mut state = self.shared.state.lock().unwrap();
            state.in_flight = None;
            if let Some(errno) = failure {
                state.failed_batches += 1;
                state.last_failure = Some(errno);
            }
        }
        self.shared.sent.notify_waiters();
    }

    fn rebase_put(&self, path: &FsPath, etag: mindmount_proto::ids::ETag) {
        self.shared
            .state
            .lock()
            .unwrap()
            .queue
            .rebase_put(path, etag);
    }

    fn note_inline_limit(&self, limit: u64) {
        self.inline_limit.store(limit, Ordering::Relaxed);
    }
}

/// The sender task. It holds the core only while a batch is built, sent and applied, so a
/// dropped core (and its work folder) goes once the batch in flight is done.
async fn run(shared: Arc<Shared>, core: Weak<Inner>, window: Duration) {
    while shared.wait_for_batch(window).await {
        let Some(inner) = core.upgrade() else {
            return;
        };
        MountCore { inner }.send_next_batch().await;
    }
}

impl Shared {
    /// Waits until a batch should go: the window since the oldest entry ended, a full batch
    /// is queued, or a waiter asked. False once the core is gone.
    async fn wait_for_batch(&self, window: Duration) -> bool {
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let deadline = {
                let state = self.state.lock().unwrap();
                if state.closed {
                    return false;
                }
                match state.window_started {
                    _ if state.queue.is_empty() => None,
                    _ if window.is_zero() || state.send_now() => return true,
                    Some(started) => Some(started + window),
                    None => return true,
                }
            };
            match deadline {
                None => woken.await,
                Some(deadline) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(deadline) => return true,
                        () = &mut woken => {}
                    }
                }
            }
        }
    }
}

/// What `copy_put` found for a queued file.
enum Copied {
    Put(CopiedPut),
    /// Dirty, and not for the batch: saved directly under the lock it holds.
    Direct(LeftOver),
    Nothing,
}

struct LeftOver {
    inode: InodeGuard,
    state: Arc<AsyncMutex<WriteState>>,
}

/// A put whose buffer was copied for the batch.
struct CopiedPut {
    entry: Entry,
    ino: Ino,
    path: FsPath,
    state: Arc<AsyncMutex<WriteState>>,
    body: Bytes,
    sha: String,
    send: GroupSend,
}

/// What the batch said about one put.
enum PutAnswer {
    /// Boxed: a record is far larger than the other variant.
    Item(Box<RemoteResult<Option<Fresh<EntryMeta>>>>),
    /// No result for this item: the batch failed as a whole, or its answer broke the
    /// protocol.
    Unanswered {
        errno: Errno,
        detail: String,
        outcome_unknown: bool,
    },
}

impl MountCore {
    async fn send_next_batch(&self) {
        let group = &self.inner.group_commit;
        let mut entries = group.take_batch();
        // A left-over file's lock is held while later files are copied: taken in ascending
        // inode order, like every holder of several (Concurrency model rule 2).
        entries.sort_by_key(|entry| match entry.kind {
            EntryKind::Put { ino } => Some(ino),
            EntryKind::Delete => None,
        });
        let mut puts = Vec::with_capacity(entries.len());
        let mut direct = Vec::new();
        for entry in entries {
            match entry.kind {
                EntryKind::Put { ino } => match self.copy_put(entry, ino).await {
                    Copied::Put(put) => puts.push(put),
                    Copied::Direct(left) => direct.push(left),
                    Copied::Nothing => {}
                },
                EntryKind::Delete => unreachable!("only saves are queued"),
            }
        }
        // Each in its own task, owning the mount file lock taken at copy time: a large upload
        // holds up only its own file, never the batch or the waiters on the queue. Later
        // savers of that file wait on its lock.
        for left in direct {
            let core = self.clone();
            let running = group.direct_save_started();
            tokio::spawn(async move {
                core.save_left_over(left.inode, left.state).await;
                drop(running);
            });
        }
        let failure = self.send_puts(puts).await;
        group.finish_batch(failure);
    }

    /// Copies a queued file's buffer under its mount file lock. A dirty file the batch may
    /// not carry (grown past the inline limit, an append buffer, an upload of unknown outcome
    /// to replay) is saved directly instead, still under that lock: never dropped.
    async fn copy_put(&self, entry: Entry, ino: Ino) -> Copied {
        let inode = self.lock_inode(ino).await;
        let Some(write) = self.inner.files.live_write(ino) else {
            return Copied::Nothing;
        };
        let shared = write.state;
        let mut state = shared.lock().await;
        state.leave_queue();
        let path = match self.binding(ino) {
            Binding::Live { path, .. } => path,
            // Unlinked or replaced while queued: never recreate it (spec "Writing").
            Binding::Orphaned | Binding::Virtual(_) | Binding::Unknown => {
                state.mark_clean();
                self.let_go_if_unheld(&mut state, &shared);
                return Copied::Nothing;
            }
        };
        if !state.is_dirty() {
            self.let_go_if_unheld(&mut state, &shared);
            return Copied::Nothing;
        }
        if !self.may_queue(&state) {
            drop(state);
            return Copied::Direct(LeftOver {
                inode,
                state: shared,
            });
        }
        let (body, sha) = match state.buffer().bytes_and_sha256().await {
            Ok(copied) => copied,
            Err(error) => {
                self.buffer_failure(&path, &error);
                self.let_go_if_unheld(&mut state, &shared);
                return Copied::Nothing;
            }
        };
        let send = state.start_group_send(entry.key);
        drop(state);
        Copied::Put(CopiedPut {
            entry,
            ino,
            path,
            state: shared,
            body,
            sha,
            send,
        })
    }

    /// A direct save of a file the batch does not carry, under the mount file lock taken at
    /// copy time and alongside the batch. Its failure gets a line, as a save at release does.
    async fn save_left_over(&self, inode: InodeGuard, shared: Arc<AsyncMutex<WriteState>>) {
        let mut state = shared.lock().await;
        if let Err(errno) = self.commit(&inode, &mut state).await
            && !log_failure_records(errno)
        {
            let path = self.path_for_log(inode.ino());
            self.inner
                .errors
                .record(LoggedOp::Release, &path, errno, DIRECT_SAVE_FAILED);
        }
        self.let_go_if_unheld(&mut state, &shared);
    }

    /// Sends the batch holding no lock, then applies each result under that file's mount
    /// file lock only. Returns the error of a batch that failed as a whole.
    async fn send_puts(&self, puts: Vec<CopiedPut>) -> Option<Errno> {
        if puts.is_empty() {
            return None;
        }
        let mut request = BatchRequest {
            items: Vec::with_capacity(puts.len()),
            bodies: Vec::with_capacity(puts.len()),
        };
        for (index, put) in puts.iter().enumerate() {
            let part = index.to_string();
            request.items.push(batch_put(put, part.clone()));
            request.bodies.push((part, put.body.clone()));
        }
        let sent = puts.len();
        let answers: Vec<PutAnswer> = match self.inner.remote.batch(request).await {
            Ok(answer) if answer.items.len() == sent => {
                self.inner
                    .group_commit
                    .note_inline_limit(answer.inline_max_bytes);
                answer
                    .items
                    .into_iter()
                    .map(|item| PutAnswer::Item(Box::new(item)))
                    .collect()
            }
            Ok(answer) => {
                let detail = format!(
                    "a batch of {sent} items was answered with {} results",
                    answer.items.len()
                );
                batch_failed(sent, Errno::EIO, &detail, true)
            }
            Err(error) => batch_failed(
                sent,
                errno_for(&error, Op::Save),
                &error.to_string(),
                outcome_unknown(&error),
            ),
        };
        let failure = match answers.first() {
            Some(PutAnswer::Unanswered { errno, .. }) => Some(*errno),
            _ => None,
        };
        for (put, answer) in puts.into_iter().zip(answers) {
            self.apply_put(put, answer).await;
        }
        failure
    }

    /// Applies one put's result as a direct save does (spec "The sender"). A buffer that
    /// changed during the send was saved older than it is: it stays dirty, and the version
    /// just made is its base.
    async fn apply_put(&self, put: CopiedPut, answer: PutAnswer) {
        let _inode = self.lock_inode(put.ino).await;
        let mut state = put.state.lock().await;
        let changed = state.finish_group_send(put.send);
        if state.is_lost() {
            self.let_go_if_unheld(&mut state, &put.state);
            return;
        }
        let result = match answer {
            PutAnswer::Item(item) => match *item {
                Ok(Some(meta)) => Ok(meta),
                Err(error) => Err(error),
                Ok(None) => {
                    self.apply_unanswered(&put, &mut state, Errno::EIO, MISSING_RECORD, true);
                    return;
                }
            },
            PutAnswer::Unanswered {
                errno,
                detail,
                outcome_unknown,
            } => {
                self.apply_unanswered(&put, &mut state, errno, &detail, outcome_unknown);
                return;
            }
        };
        let sent_len = put.send.sent_len;
        let attempt = Attempt {
            result,
            sent_len,
            sent_sha: Some(put.sha.clone()),
        };
        let outcome = match attempt.outcome(false) {
            UploadOutcome::Saved(meta) if changed => UploadOutcome::ReplayedOlder(meta),
            outcome => outcome,
        };
        if let UploadOutcome::OutcomeUnknown(_) = outcome {
            state.start_upload(PendingUpload {
                key: put.send.key,
                sent_len,
            });
        }
        let new_etag = match &outcome {
            UploadOutcome::Saved(meta) | UploadOutcome::ReplayedOlder(meta) => meta.etag.clone(),
            _ => None,
        };
        let result = self
            .apply_upload_outcome(&mut state, &put.path, outcome, sent_len)
            .await;
        if let Some(etag) = new_etag {
            self.inner.group_commit.rebase_put(&put.entry.path, etag);
        }
        match result {
            Ok(()) => self.let_go_if_unheld(&mut state, &put.state),
            Err(errno) => self.discard_if_unheld(&mut state, &put.state, &put.path, errno),
        }
    }

    /// A put the batch gave no result for. Its key stays pending when the server may have
    /// applied it, so the next save replays it (Concurrency model rule 4).
    fn apply_unanswered(
        &self,
        put: &CopiedPut,
        state: &mut WriteState,
        errno: Errno,
        detail: &str,
        outcome_unknown: bool,
    ) {
        if outcome_unknown {
            state.start_upload(PendingUpload {
                key: put.send.key,
                sent_len: put.send.sent_len,
            });
        }
        self.log_failure(Op::Save, &put.path, errno, detail);
        self.discard_if_unheld(state, &put.state, &put.path, errno);
    }

    /// No handle is left to save what a failed queued save kept: the change is discarded,
    /// with a line unless the failure already wrote one.
    fn discard_if_unheld(
        &self,
        state: &mut WriteState,
        shared: &Arc<AsyncMutex<WriteState>>,
        path: &FsPath,
        errno: Errno,
    ) {
        if state.is_lost() {
            state.leave_queue();
        }
        if state.has_handles() || state.in_group_commit() {
            return;
        }
        if state.is_dirty() && !log_failure_records(errno) {
            self.inner
                .errors
                .record(LoggedOp::Release, path, errno, DISCARDED_AFTER_QUEUED_SAVE);
        }
        self.let_go_if_unheld(state, shared);
    }

    /// Spec "Holding the file": a queued file's write state outlives its last release; the
    /// sender lets go of it once its result is applied and no handle is left.
    fn let_go_if_unheld(&self, state: &mut WriteState, shared: &Arc<AsyncMutex<WriteState>>) {
        // A rejected save's state is never sent again: an entry queued for it is moot.
        if state.is_lost() {
            state.leave_queue();
        }
        if state.has_handles() || state.in_group_commit() {
            return;
        }
        self.let_go_of_write(state.ino(), shared);
    }
}

fn batch_put(put: &CopiedPut, body: String) -> BatchItem {
    let (if_match, if_none_match) = match &put.entry.condition {
        Condition::None => (None, None),
        Condition::IfMatch(etag) => (Some(etag.clone()), None),
        Condition::MustNotExist => (None, Some(IF_NONE_MATCH_ANY.to_owned())),
    };
    BatchItem::Put(BatchPut {
        path: put.path.clone(),
        body,
        if_match,
        if_none_match,
        key: Some(put.entry.key),
        media_type: None,
        metadata: None,
        external_key: None,
    })
}

fn batch_failed(items: usize, errno: Errno, detail: &str, outcome_unknown: bool) -> Vec<PutAnswer> {
    (0..items)
        .map(|_| PutAnswer::Unanswered {
            errno,
            detail: detail.to_owned(),
            outcome_unknown,
        })
        .collect()
}
