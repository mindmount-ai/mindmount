//! The sender: one task per mount sends the queue as batches, one batch in flight (spec "The
//! sender"). It holds a file's mount file lock only to copy the buffer and to apply the
//! result, never across the send, and it never takes a path pass.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use mindmount_client::{BatchRequest, ClientError};
use mindmount_proto::DEFAULT_INLINE_MAX_BYTES;
use mindmount_proto::api::{BatchDelete, BatchItem, BatchPut};
use mindmount_proto::content_hash::ContentHash;
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::Instant;

use super::queue::{DeleteEnd, Pushed, fitting_byte_cap};
use super::{Condition, Entry, EntryKind, Queue};
use crate::attr::Ino;
use crate::buffer::{GroupSend, PendingUpload, SaveKind, WriteState};
use crate::core::listings::ListingChange;
use crate::core::write::{Attempt, UploadOutcome, may_have_landed, outcome_unknown};
use crate::core::{Binding, Inner, MountCore, log_failure_records};
use crate::errno::{Errno, LoggedOp, Op, errno_for, is_not_found};
use crate::locks::InodeGuard;
use crate::meta::Scope;
use crate::remote::{Fresh, RemoteResult};

/// `if_none_match` of a put whose path must not exist.
const IF_NONE_MATCH_ANY: &str = "*";
const DIRECT_SAVE_FAILED: &str =
    "the queued save, saved directly (too large for a batch, or a replay), failed";
const DELETE_WITHOUT_BASE: &str = "a delete with no known base is never sent";
const DISCARDED_AFTER_QUEUED_SAVE: &str =
    "unsaved changes discarded: the queued save did not save them and no handle is left";
/// The errors line and log of a batch refused with `413` (spec "A whole batch refused"):
/// the sender keeps batches within the shared caps, so a proxy in front of the server is
/// the likely cause.
const PROXY_BODY_LIMIT: &str =
    "the request body is over a limit on the path to the server (a proxy body-size limit?)";
/// After a lost answer the sender sends the batch again after this delay, doubled after
/// each further loss up to `RETRY_MAX_DELAY` (spec "Keys and lost answers").
const RETRY_FIRST_DELAY: Duration = Duration::from_millis(100);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(5);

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
    /// Wakes saves waiting for room: a batch was taken from a full queue.
    room: Notify,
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
    /// Batches in a row whose answer was lost: the retry delay grows with them.
    lost_in_a_row: u32,
    closed: bool,
    /// Folders `rmdir` answered for locally, hidden until the deletes below them are applied
    /// (spec "The queue in the mount's view").
    hidden_folders: HashSet<FsPath>,
    /// Batches taken so far: names the batch in flight.
    batches_taken: u64,
}

/// How a batch's request ended.
enum BatchEnd {
    /// Answered (each item has its own result), or nothing to send.
    Answered,
    /// The answer never arrived: every item went back to the queue with its key.
    Lost(Errno),
    /// The server (or a proxy) refused the request as a whole: every item failed.
    Refused(Errno),
}

/// Why a batch request failed as a whole, when the server is known not to have applied it.
struct Refusal {
    errno: Errno,
    detail: String,
}

struct InFlight {
    /// Which batch this is (`SenderState::batches_taken`).
    number: u64,
    first_seq: u64,
    paths: Vec<FsPath>,
    /// The paths it deletes: hidden until their results are applied.
    deletes: HashSet<FsPath>,
    /// The paths it saves on top of a server version (`If-Match`): a close that finds its
    /// bytes in this batch waits for it, as for a queued one (`carries_if_match`).
    must_match: HashSet<FsPath>,
}

/// What `GroupCommit::queue_delete` did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeleteQueued {
    /// Queued, alone or merged into the path's queued entry.
    Queued,
    /// It met the unsent first save of the path: neither is sent.
    Dropped,
    /// Nothing of the file is on the server or queued: nothing to delete.
    Nothing,
    /// The batch in flight carries this path: its result decides the delete's condition, so
    /// the caller waits for it (holding nothing) and starts again.
    InFlight,
    /// A save of the path sent once (its answer lost) is queued: nothing was queued; the
    /// caller sends the queue and waits (holding nothing), then starts again.
    AfterTheQueue,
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

    /// A delete of `path` is queued or in the batch in flight.
    fn deleting(&self, path: &FsPath) -> bool {
        self.queue.hides(path)
            || self
                .in_flight
                .as_ref()
                .is_some_and(|batch| batch.deletes.contains(path))
    }

    /// A delete is queued or in flight.
    fn deletes_anything(&self) -> bool {
        self.queue.has_deletes()
            || self
                .in_flight
                .as_ref()
                .is_some_and(|batch| !batch.deletes.is_empty())
    }

    /// A delete at or below `folder` is queued or in flight.
    fn deleting_at_or_below(&self, folder: &FsPath) -> bool {
        if !self.deletes_anything() {
            return false;
        }
        let in_flight = self.in_flight.as_ref().is_some_and(|batch| {
            batch
                .deletes
                .iter()
                .any(|path| path.is_same_or_descendant_of(folder))
        });
        in_flight
            || self
                .queue
                .deletes()
                .any(|path| path.is_same_or_descendant_of(folder))
    }

    /// A folder hide ends once no delete below it is queued or in flight: the server agrees.
    fn end_finished_folder_hides(&mut self) {
        if self.hidden_folders.is_empty() {
            return;
        }
        let mut pending: HashSet<FsPath> = HashSet::new();
        let in_flight = self.in_flight.iter().flat_map(|batch| batch.deletes.iter());
        for path in self.queue.deletes().chain(in_flight) {
            pending.extend(path.ancestors());
        }
        self.hidden_folders
            .retain(|folder| pending.contains(folder));
    }

    /// The sender stopped and has no batch in flight: what is still queued is never sent.
    fn stopped(&self) -> Option<Result<(), Errno>> {
        if !self.closed || self.in_flight.is_some() {
            return None;
        }
        Some(if self.queue.is_empty() {
            Ok(())
        } else {
            Err(Errno::EIO)
        })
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
                room: Notify::new(),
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

    /// Queues `entry` and wakes the sender, starting it on the first entry. A put below a
    /// folder `rmdir` hid makes that folder exist again: its hide ends.
    pub fn push(&self, entry: Entry, core: &MountCore) {
        {
            let mut state = self.shared.state.lock().unwrap();
            if !state.hidden_folders.is_empty() {
                let path = &entry.path;
                state
                    .hidden_folders
                    .retain(|folder| !path.is_same_or_descendant_of(folder));
            }
            state.queue.push(entry);
            state.window_started.get_or_insert_with(Instant::now);
        }
        self.start_sender(core);
        self.shared.wake.notify_one();
    }

    /// Spec "What enters the queue": queues a delete of `path` with `condition`, unless the
    /// batch in flight carries the path. `on_server`: the file may be on the server (else
    /// only a queued save of it is cancelled). From `unlink`, under the file's mount file lock
    /// and a path pass, so no save of the path joins the queue meanwhile.
    pub fn queue_delete(
        &self,
        path: &FsPath,
        ino: Option<Ino>,
        condition: Condition,
        on_server: bool,
        core: &MountCore,
    ) -> DeleteQueued {
        let pushed = {
            let mut state = self.shared.state.lock().unwrap();
            let in_flight = state
                .in_flight
                .as_ref()
                .is_some_and(|batch| batch.paths.contains(path));
            if in_flight {
                return DeleteQueued::InFlight;
            }
            if !on_server && state.queue.entry_for(path).is_none() {
                return DeleteQueued::Nothing;
            }
            let pushed = state.queue.push(Entry {
                path: path.clone(),
                kind: EntryKind::Delete { ino },
                condition,
                first_save: false,
                key: uuid::Uuid::new_v4(),
                body_len: 0,
                sent: false,
            });
            if state.queue.is_empty() {
                state.window_started = None;
            } else {
                state.window_started.get_or_insert_with(Instant::now);
            }
            pushed
        };
        if pushed == Pushed::MustWait {
            return DeleteQueued::AfterTheQueue;
        }
        if pushed == Pushed::Dropped {
            // The room a dropped entry leaves may be what a save waits for.
            self.shared.room.notify_waiters();
            return DeleteQueued::Dropped;
        }
        self.start_sender(core);
        self.shared.wake.notify_one();
        DeleteQueued::Queued
    }

    /// Spec "The queue in the mount's view": `path` is absent to every check this mount
    /// makes, without a request: a delete of it (or of a file above it, which leaves nothing
    /// below) is queued or in flight, or a folder above it (or itself) was removed by a local
    /// `rmdir` whose deletes are not applied yet.
    pub fn hides(&self, path: &FsPath) -> bool {
        let state = self.shared.state.lock().unwrap();
        if state.deleting(path) {
            return true;
        }
        if path.is_root() || (state.hidden_folders.is_empty() && !state.deletes_anything()) {
            return false;
        }
        path.ancestors()
            .iter()
            .any(|above| state.hidden_folders.contains(above) || state.deleting(above))
            || state.hidden_folders.contains(path)
    }

    /// See `Queue::queued_smaller_than`.
    pub fn queued_smaller_than(&self, path: &FsPath, size: u64) -> bool {
        self.shared
            .state
            .lock()
            .unwrap()
            .queue
            .queued_smaller_than(path, size)
    }

    /// A save of `path` on top of a server version (`If-Match`) is queued, waiting, or in the
    /// batch in flight (see `Queue::carries_if_match`).
    pub fn carries_if_match(&self, path: &FsPath) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.queue.carries_if_match(path)
            || state
                .in_flight
                .as_ref()
                .is_some_and(|batch| batch.must_match.contains(path))
    }

    /// An entry is queued at `path` or below it.
    pub fn holds_at_or_below(&self, path: &FsPath) -> bool {
        self.shared
            .state
            .lock()
            .unwrap()
            .queue
            .holds_at_or_below(path)
    }

    /// A delete at or below `folder` is queued or in flight: the server still lists what this
    /// mount removed there.
    pub fn deletes_at_or_below(&self, folder: &FsPath) -> bool {
        self.shared
            .state
            .lock()
            .unwrap()
            .deleting_at_or_below(folder)
    }

    /// Spec "The queue in the mount's view": a folder `rmdir` answered for locally is hidden
    /// like a queued delete until the deletes below it are applied. With none left, the server
    /// already agrees and nothing is hidden.
    pub fn hide_folder(&self, folder: &FsPath) {
        let mut state = self.shared.state.lock().unwrap();
        if state.deleting_at_or_below(folder) {
            state.hidden_folders.insert(folder.clone());
        }
    }

    /// A delete at `path` failed: the folders above it that a local `rmdir` hid show again,
    /// with the file.
    fn show_folders_above(&self, path: &FsPath) {
        let mut state = self.shared.state.lock().unwrap();
        state
            .hidden_folders
            .retain(|folder| !path.is_same_or_descendant_of(folder));
    }

    /// Waits until the batch in flight now, if any, has its results applied. Holds no lock
    /// and no pass: the sender needs them to apply it.
    pub async fn wait_for_in_flight(&self) {
        let Some(number) = self.in_flight_number() else {
            return;
        };
        loop {
            let sent = self.shared.sent.notified();
            tokio::pin!(sent);
            sent.as_mut().enable();
            if self.in_flight_number() != Some(number) {
                return;
            }
            sent.await;
        }
    }

    fn in_flight_number(&self) -> Option<u64> {
        let state = self.shared.state.lock().unwrap();
        state.in_flight.as_ref().map(|batch| batch.number)
    }

    /// The deletes still queued or in flight (shutdown: they are reported as not sent).
    pub fn unsent_deletes(&self) -> Vec<FsPath> {
        let state = self.shared.state.lock().unwrap();
        let in_flight = state
            .in_flight
            .iter()
            .flat_map(|batch| batch.deletes.iter());
        state.queue.deletes().chain(in_flight).cloned().collect()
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
    /// and waits for its answer. A batch that fails as a whole meanwhile ends the wait with
    /// its error (spec "Keys and lost answers": a lost answer's entries stay queued, and
    /// the sender tries again in the background).
    pub async fn send_and_wait(&self) -> Result<(), Errno> {
        let (target, failures_before) = {
            let mut state = self.shared.state.lock().unwrap();
            let target = state.queue.next_seq();
            if let Some(stopped) = state.stopped() {
                return stopped;
            }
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
                if state.failed_batches > failures_before {
                    return Err(state.last_failure.unwrap_or(Errno::EIO));
                }
                if let Some(stopped) = state.stopped() {
                    return stopped;
                }
                if state.sent_before(target) {
                    return Ok(());
                }
            }
            sent.await;
        }
    }

    /// Entries at or below `path` are being sent again after a lost answer: the server may
    /// hold them under this path already, so a rename or unlink there waits for them.
    pub fn retrying_at_or_below(&self, path: &FsPath) -> bool {
        let state = self.shared.state.lock().unwrap();
        let in_flight = state.in_flight.as_ref().is_some_and(|batch| {
            batch
                .paths
                .iter()
                .any(|sent| sent.is_same_or_descendant_of(path))
        });
        // An entry put back stays queued after a later batch was answered (a retry cut
        // short by the nesting rule or a cap), when the run of losses already ended.
        state.queue.sent_at_or_below(path)
            || (state.lost_in_a_row > 0 && (in_flight || state.queue.holds_at_or_below(path)))
    }

    /// The sender stops for good (`shutdown` reported what it could not send): nothing more
    /// is queued, and waits end at once, a save waiting for room too.
    pub fn close(&self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.wake.notify_one();
        self.shared.sent.notify_waiters();
        self.shared.room.notify_waiters();
    }

    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// A save of `body_len` bytes for `path` would add an entry, or bytes, to a full queue
    /// (spec "Back-pressure"). Never once the sender is closed: nothing would make room.
    pub fn is_full_for(&self, path: &FsPath, body_len: u64) -> bool {
        let state = self.shared.state.lock().unwrap();
        !state.closed && state.queue.is_full_for(path, body_len)
    }

    /// Waits until a save of `body_len` bytes for `path` finds room in the queue. The caller holds no mount file
    /// lock and no pass: the sender needs them to take and apply the batch that makes room.
    pub async fn wait_for_room(&self, path: &FsPath, body_len: u64) {
        loop {
            let room = self.shared.room.notified();
            tokio::pin!(room);
            room.as_mut().enable();
            if !self.is_full_for(path, body_len) {
                return;
            }
            room.await;
        }
    }

    /// Nothing queued (or the sender stopped) and no batch in flight.
    pub fn is_idle(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        (state.queue.is_empty() || state.closed) && state.in_flight.is_none()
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

    /// Takes the next batch from the queue, each entry with its order number, and marks it
    /// in flight.
    fn take_batch(&self) -> Vec<(u64, Entry)> {
        let batch = {
            let mut state = self.shared.state.lock().unwrap();
            let first_seq = state.queue.first_seq().unwrap_or(state.queue.next_seq());
            let batch = state.queue.take_batch();
            if state.queue.is_empty() {
                state.window_started = None;
            }
            state.batches_taken += 1;
            state.in_flight = Some(InFlight {
                number: state.batches_taken,
                first_seq,
                paths: batch.iter().map(|(_, entry)| entry.path.clone()).collect(),
                deletes: batch
                    .iter()
                    .filter(|(_, entry)| entry.is_delete())
                    .map(|(_, entry)| entry.path.clone())
                    .collect(),
                must_match: batch
                    .iter()
                    .filter(|(_, entry)| {
                        !entry.is_delete() && matches!(entry.condition, Condition::IfMatch(_))
                    })
                    .map(|(_, entry)| entry.path.clone())
                    .collect(),
            });
            batch
        };
        self.shared.room.notify_waiters();
        batch
    }

    /// The batch's results are applied: waiters may go on. Returns how long the sender waits
    /// before it sends again after a lost answer.
    fn finish_batch(&self, end: BatchEnd) -> Option<Duration> {
        let retry = {
            let mut state = self.shared.state.lock().unwrap();
            state.in_flight = None;
            state.end_finished_folder_hides();
            let failure = match end {
                BatchEnd::Answered => None,
                BatchEnd::Lost(errno) | BatchEnd::Refused(errno) => Some(errno),
            };
            if let Some(errno) = failure {
                state.failed_batches += 1;
                state.last_failure = Some(errno);
            }
            match end {
                BatchEnd::Lost(_) => {
                    state.lost_in_a_row = state.lost_in_a_row.saturating_add(1);
                    Some(retry_delay(state.lost_in_a_row))
                }
                BatchEnd::Answered | BatchEnd::Refused(_) => {
                    state.lost_in_a_row = 0;
                    None
                }
            }
        };
        self.shared.sent.notify_waiters();
        retry
    }

    /// The first loss of a run of lost answers: each item gets a line then, not on every
    /// retry of a lasting failure.
    fn first_loss(&self) -> bool {
        self.shared.state.lock().unwrap().lost_in_a_row == 0
    }

    /// Spec "Keys and lost answers": an entry goes back to its place with its key.
    fn put_back(&self, seq: u64, entry: Entry) {
        let mut state = self.shared.state.lock().unwrap();
        state.queue.put_back(seq, entry);
        state.window_started.get_or_insert_with(Instant::now);
    }

    /// An entry of the batch being built goes back to its place as it was taken (see
    /// `Queue::put_back_unsent`), and is no longer counted in flight.
    fn put_back_unsent(&self, seq: u64, entry: Entry) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(batch) = state.in_flight.as_mut() {
            batch.paths.retain(|path| *path != entry.path);
            batch.deletes.remove(&entry.path);
            batch.must_match.remove(&entry.path);
        }
        state.queue.put_back_unsent(seq, entry);
        state.window_started.get_or_insert_with(Instant::now);
    }

    /// A delete of `path` has its answer: the in-flight rule for a put queued behind it.
    fn delete_ended(&self, path: &FsPath, end: DeleteEnd) {
        let mut state = self.shared.state.lock().unwrap();
        if end == DeleteEnd::Done {
            state.queue.after_delete(path);
        }
        state.queue.delete_ended(path, end);
        if !state.queue.is_empty() {
            state.window_started.get_or_insert_with(Instant::now);
        }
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
/// dropped core (and its work folder) goes once the batch in flight is done. After a lost
/// answer it sends again once the retry delay is over, window or not.
async fn run(shared: Arc<Shared>, core: Weak<Inner>, window: Duration) {
    let mut retry_after = None;
    loop {
        match retry_after.take() {
            Some(delay) => {
                tokio::time::sleep(delay).await;
                if shared.is_closed() {
                    return;
                }
            }
            None if shared.wait_for_batch(window).await => {}
            None => return,
        }
        let Some(inner) = core.upgrade() else {
            return;
        };
        retry_after = MountCore { inner }.send_next_batch().await;
    }
}

/// `RETRY_FIRST_DELAY` doubled for each lost answer in a row after the first, capped.
fn retry_delay(lost_in_a_row: u32) -> Duration {
    let doublings = lost_in_a_row.saturating_sub(1).min(u32::BITS - 1);
    RETRY_FIRST_DELAY
        .saturating_mul(1u32 << doublings)
        .min(RETRY_MAX_DELAY)
}

impl Shared {
    fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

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
    /// Boxed: a copy is far larger than the other variants.
    Put(Box<CopiedPut>),
    /// Dirty, and not for the batch: saved directly under the lock it holds.
    Direct(LeftOver),
    Nothing,
}

struct LeftOver {
    inode: InodeGuard,
    state: Arc<AsyncMutex<WriteState>>,
}

/// One item of the batch being sent.
enum Item {
    /// Boxed: a copy is far larger than a delete.
    Put(Box<CopiedPut>),
    /// `seq`: its order number in the queue, where a lost answer puts it back.
    Delete { seq: u64, entry: Entry },
}

impl Item {
    fn seq(&self) -> u64 {
        match self {
            Item::Put(put) => put.seq,
            Item::Delete { seq, .. } => *seq,
        }
    }

    fn body_len(&self) -> u64 {
        match self {
            Item::Put(put) => put.body.len() as u64,
            Item::Delete { .. } => 0,
        }
    }

    fn path(&self) -> &FsPath {
        match self {
            Item::Put(put) => &put.path,
            Item::Delete { entry, .. } => &entry.path,
        }
    }
}

/// A put whose buffer was copied for the batch.
struct CopiedPut {
    /// Its order number in the queue: a lost answer puts it back there.
    seq: u64,
    entry: Entry,
    ino: Ino,
    path: FsPath,
    state: Arc<AsyncMutex<WriteState>>,
    body: Bytes,
    hash: ContentHash,
    /// A new file's flag, once the server is known to store it.
    executable: Option<bool>,
    send: GroupSend,
}

impl MountCore {
    /// Sends one batch and applies its results. Returns the retry delay after a lost answer.
    async fn send_next_batch(&self) -> Option<Duration> {
        let group = &self.inner.group_commit;
        let mut entries = group.take_batch();
        // A left-over file's lock is held while later files are copied: taken in ascending
        // inode order, like every holder of several (Concurrency model rule 2).
        entries.sort_by_key(|(_, entry)| match entry.kind {
            EntryKind::Put { ino } => Some(ino),
            EntryKind::Delete { .. } => None,
        });
        let mut items = Vec::with_capacity(entries.len());
        let mut direct = Vec::new();
        for (seq, entry) in entries {
            match entry.kind {
                EntryKind::Put { ino } => match self.copy_put(seq, entry, ino).await {
                    Copied::Put(put) => items.push(Item::Put(put)),
                    Copied::Direct(left) => direct.push(left),
                    Copied::Nothing => {}
                },
                // Only a delete merged into a put sent once could lack a base, and the queue
                // refuses that merge (`Pushed::MustWait`): never sent unconditionally.
                EntryKind::Delete { .. } if entry.condition == Condition::MustNotExist => {
                    self.delete_failed(&entry, Errno::EIO, DELETE_WITHOUT_BASE);
                }
                EntryKind::Delete { .. } => items.push(Item::Delete { seq, entry }),
            }
        }
        for left in direct {
            self.spawn_direct_save(left.inode, left.state);
        }
        let items = self.keep_within_byte_cap(items).await;
        let end = self.send_items(items).await;
        group.finish_batch(end)
    }

    /// The queue sized the batch by the bodies as they were at flush; a file written since
    /// was copied as it is now, so the copies are summed again. From the item that would pass
    /// the byte cap on, in queue order, the items go back to their places unsent, with their
    /// keys, for the next batch.
    async fn keep_within_byte_cap(&self, mut items: Vec<Item>) -> Vec<Item> {
        items.sort_by_key(Item::seq);
        let fitting = fitting_byte_cap(items.iter().map(Item::body_len));
        let group = &self.inner.group_commit;
        for item in items.split_off(fitting) {
            match item {
                Item::Put(put) => {
                    let _inode = self.lock_inode(put.ino).await;
                    let mut state = put.state.lock().await;
                    state.finish_group_send(put.send);
                    state.mark_queued();
                    let entry = Entry {
                        body_len: put.body.len() as u64,
                        ..put.entry
                    };
                    group.put_back_unsent(put.seq, entry);
                }
                Item::Delete { seq, entry } => group.put_back_unsent(seq, entry),
            }
        }
        items
    }

    /// Saves a file directly in its own task, owning the mount file lock taken for it: a
    /// large upload holds up only its own file, never the batch or the waiters on the queue.
    /// Later savers of that file wait on its lock.
    fn spawn_direct_save(&self, inode: InodeGuard, state: Arc<AsyncMutex<WriteState>>) {
        let core = self.clone();
        let running = self.inner.group_commit.direct_save_started();
        tokio::spawn(async move {
            core.save_left_over(inode, state).await;
            drop(running);
        });
    }

    /// Copies a queued file's buffer under its mount file lock, its holes fetched first (a
    /// batch item is the whole file; a flush fetched them already, so this sends a request
    /// only for a file queued another way, such as a save at release). A dirty file the batch may not carry (grown past the
    /// inline limit, an upload of unknown outcome to replay) is saved directly instead, still
    /// under that lock: never dropped. A hole read that fails fails the file's save: kept for
    /// its handles, as a failed item's error is.
    async fn copy_put(&self, seq: u64, entry: Entry, ino: Ino) -> Copied {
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
        // A refused buffer is not sent again until it changes (spec "A whole batch refused").
        if !state.is_dirty() || state.is_refused() {
            self.let_go_if_unheld(&mut state, &shared);
            return Copied::Nothing;
        }
        let executable = self.new_file_executable(ino);
        let server_knows_executable = self.server_knows_executable();
        // An older server refuses a whole batch for the field; it ignores a `PUT`'s header. Only
        // for a free name: a save that also replaces a deleted file has the delete's condition,
        // which a `PUT` here does not send. That file was seen, so its server is known.
        let needs_a_put = executable == Some(true)
            && !server_knows_executable
            && entry.condition == Condition::MustNotExist;
        if needs_a_put || !self.may_queue(&state) {
            replay_lost_key(&mut state, &entry);
            drop(state);
            return Copied::Direct(LeftOver {
                inode,
                state: shared,
            });
        }
        let len = state.size();
        if let Err(errno) = self.fill_holes(Some(&inode), &mut state, 0..len).await {
            self.keep_save_error(ino, errno);
            self.discard_if_unheld(&mut state, &shared, &path, errno);
            return Copied::Nothing;
        }
        let (body, hash) = match state.buffer().bytes_and_hash().await {
            Ok(copied) => copied,
            Err(error) => {
                self.buffer_failure(&path, &error);
                self.let_go_if_unheld(&mut state, &shared);
                return Copied::Nothing;
            }
        };
        let send = state.start_group_send(entry.key);
        drop(state);
        Copied::Put(Box::new(CopiedPut {
            seq,
            entry,
            ino,
            path,
            state: shared,
            body,
            hash,
            executable: executable.filter(|_| server_knows_executable),
            send,
        }))
    }

    /// A direct save of a file the batch does not carry (or refused as too large), under
    /// the mount file lock taken for it and alongside the batch. Its failure gets a line, as
    /// a save at release does, and is kept for the file's handles.
    async fn save_left_over(&self, inode: InodeGuard, shared: Arc<AsyncMutex<WriteState>>) {
        let mut state = shared.lock().await;
        if let Err(errno) = self.commit(&inode, &mut state).await {
            self.keep_save_error(inode.ino(), errno);
            if !log_failure_records(errno) {
                let path = self.path_for_log(inode.ino());
                self.inner
                    .errors
                    .record(LoggedOp::Release, &path, errno, DIRECT_SAVE_FAILED);
            }
        }
        self.let_go_if_unheld(&mut state, &shared);
    }

    /// Spec "Failures of one item": the error goes to the next `fsync` or `close` of a
    /// handle opened before now. With no handle open none ever could: nothing is kept.
    fn keep_save_error(&self, ino: Ino, errno: Errno) {
        if !self.has_open_handle(ino) {
            return;
        }
        let files = &self.inner.files;
        files.keep_error(ino, errno, files.next_epoch());
    }

    /// Sends the batch holding no lock, then applies each result: a put's under that file's
    /// mount file lock only, a delete's under none (it has no file left in this mount).
    async fn send_items(&self, items: Vec<Item>) -> BatchEnd {
        if items.is_empty() {
            return BatchEnd::Answered;
        }
        let mut request = BatchRequest {
            items: Vec::with_capacity(items.len()),
            bodies: Vec::with_capacity(items.len()),
        };
        for (index, item) in items.iter().enumerate() {
            match item {
                Item::Put(put) => {
                    let part = index.to_string();
                    request.items.push(batch_put(put, part.clone()));
                    request.bodies.push((part, put.body.clone()));
                }
                Item::Delete { entry, .. } => request.items.push(batch_delete(entry)),
            }
        }
        let sent = items.len();
        match self.inner.remote.batch(request).await {
            Ok(answer) if answer.items.len() == sent => {
                self.inner
                    .group_commit
                    .note_inline_limit(answer.inline_max_bytes);
                let mut unknown = None;
                for (item, result) in items.into_iter().zip(answer.items) {
                    match item {
                        Item::Put(put) => self.apply_put(*put, result).await,
                        Item::Delete { seq, entry } => {
                            unknown = self.apply_delete(seq, entry, result).or(unknown);
                        }
                    }
                }
                // A delete put back with its key is sent again after the retry delay, and its
                // waiters get the error, as after a lost answer.
                unknown.map_or(BatchEnd::Answered, BatchEnd::Lost)
            }
            // An answer that breaks the protocol says nothing of what the server applied.
            Ok(answer) => {
                let detail = format!(
                    "a batch of {sent} items was answered with {} results",
                    answer.items.len()
                );
                self.put_back_all(items, Errno::EIO, &detail).await
            }
            Err(error) => match refusal(&error) {
                None => {
                    let errno = errno_for(&error, Op::Save);
                    self.put_back_all(items, errno, &error.to_string()).await
                }
                Some(refused) => {
                    tracing::warn!(%error, items = sent, "a batch was refused: {}", refused.detail);
                    for item in items {
                        match item {
                            Item::Put(put) => self.apply_refused(*put, &refused).await,
                            Item::Delete { entry, .. } => {
                                self.delete_failed(&entry, refused.errno, &refused.detail)
                            }
                        }
                    }
                    BatchEnd::Refused(refused.errno)
                }
            },
        }
    }

    /// Spec "Keys and lost answers": the server may or may not have applied the batch, so
    /// every item goes back to the queue with its key, ahead of what was queued since; the
    /// next send replays it (Concurrency model rule 4, item by item). A put-back delete keeps
    /// hiding its path.
    async fn put_back_all(&self, items: Vec<Item>, errno: Errno, detail: &str) -> BatchEnd {
        let group = &self.inner.group_commit;
        let first_loss = group.first_loss();
        for item in items {
            if first_loss {
                let op = match item {
                    Item::Put(_) => Op::Save,
                    Item::Delete { .. } => Op::Delete,
                };
                self.log_failure(op, item.path(), errno, detail);
            }
            match item {
                Item::Put(put) => {
                    let _inode = self.lock_inode(put.ino).await;
                    let mut state = put.state.lock().await;
                    state.finish_group_send(put.send);
                    state.mark_queued();
                    group.put_back(put.seq, put.entry);
                }
                Item::Delete { seq, entry } => group.put_back(seq, entry),
            }
        }
        BatchEnd::Lost(errno)
    }

    /// Applies a delete's result (spec "The queue in the mount's view"). Done (or the file
    /// already gone): the server agrees with what this mount showed; the records of the path
    /// and the folders above, which may have vanished with it, go. A put queued for the path
    /// meanwhile finds nothing there (the in-flight rule). Outcome unknown (its own `5xx`):
    /// back in the queue with its key, as a put keeps its key; returns that error. Failed:
    /// the file shows again.
    fn apply_delete(
        &self,
        seq: u64,
        entry: Entry,
        result: RemoteResult<Option<Fresh<EntryMeta>>>,
    ) -> Option<Errno> {
        let path = &entry.path;
        match result {
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {}
            Err(error) if outcome_unknown(&error) => {
                let group = &self.inner.group_commit;
                let errno = errno_for(&error, Op::Delete);
                if group.first_loss() {
                    self.log_failure(Op::Delete, path, errno, &error.to_string());
                }
                group.put_back(seq, entry);
                return Some(errno);
            }
            Err(error) => {
                let errno = errno_for(&error, Op::Delete);
                self.delete_failed(&entry, errno, &error.to_string());
                return None;
            }
        }
        {
            let mut meta = self.inner.meta.lock();
            let at = std::time::Instant::now();
            meta.own_change(path, Scope::Path, at);
            meta.own_change_above(path, at);
        }
        self.inner.prefetcher.invalidate(path);
        self.inner.group_commit.delete_ended(path, DeleteEnd::Done);
        None
    }

    /// Spec "Failures of one item": a failed delete gets a line, and the mount never claims
    /// it happened: the hide ends with the delete leaving the batch, the path's record goes
    /// so the server's file shows again, and so do the folders above it that a local `rmdir`
    /// hid, forgotten or noted as emptied. The error is kept for the handles still open on
    /// the unlinked file. A put waiting behind the delete takes its base.
    fn delete_failed(&self, entry: &Entry, errno: Errno, detail: &str) {
        let path = &entry.path;
        self.inner
            .errors
            .record(LoggedOp::Request(Op::Delete), path, errno, detail);
        if let EntryKind::Delete { ino: Some(ino) } = entry.kind {
            self.keep_save_error(ino, errno);
        }
        self.inner.meta.lock().invalidate(path);
        self.inner.inodes.lock().forget_emptied_up_to(path);
        self.listings_changed(ListingChange::DeleteRefused(path.clone()));
        self.inner.group_commit.show_folders_above(path);
        self.inner.prefetcher.invalidate(path);
        let end = DeleteEnd::Failed(entry.condition.clone());
        self.inner.group_commit.delete_ended(path, end);
    }

    /// Spec "A whole batch refused": the item fails, with a line naming the refusal, and is
    /// not sent again by the sender. The buffer stays dirty for its handles' next save.
    async fn apply_refused(&self, put: CopiedPut, refused: &Refusal) {
        let _inode = self.lock_inode(put.ino).await;
        let mut state = put.state.lock().await;
        state.finish_group_send(put.send);
        state.mark_refused(put.send);
        self.inner.errors.record(
            LoggedOp::Request(Op::Save),
            &put.path,
            refused.errno,
            &refused.detail,
        );
        self.keep_save_error(put.ino, refused.errno);
        self.discard_if_unheld(&mut state, &put.state, &put.path, refused.errno);
    }

    /// Applies one put's result as a direct save does (spec "The sender"). A buffer that
    /// changed during the send was saved older than it is: it stays dirty, and the version
    /// just made is its base. A put refused as too large is saved at once as a single `PUT`.
    async fn apply_put(&self, put: CopiedPut, item: RemoteResult<Option<Fresh<EntryMeta>>>) {
        let inode = self.lock_inode(put.ino).await;
        let mut state = put.state.lock().await;
        let changed = state.finish_group_send(put.send);
        if state.is_lost() {
            self.let_go_if_unheld(&mut state, &put.state);
            return;
        }
        let result = match item {
            Ok(Some(meta)) => Ok(meta),
            Ok(None) => {
                // The server applied something it did not describe: its key is replayed.
                state.start_upload(PendingUpload {
                    key: put.send.key,
                    sent_len: put.send.sent_len,
                    kind: SaveKind::Put,
                    with_manifest: false,
                });
                let errno = self.server_breach(Op::Save, &put.path);
                self.keep_save_error(put.ino, errno);
                self.discard_if_unheld(&mut state, &put.state, &put.path, errno);
                return;
            }
            Err(error) if is_too_large(&error) => {
                replay_lost_key(&mut state, &put.entry);
                drop(state);
                self.spawn_direct_save(inode, put.state);
                return;
            }
            Err(error) => Err(error),
        };
        let attempt = Attempt {
            result,
            sent_hash: Some(put.hash),
            kind: SaveKind::Put,
            manifest: None,
        };
        // Any item may be a put back after a lost answer, sent again with its key: an answer
        // for other bytes than these is that earlier attempt's (rule 4).
        let outcome = match attempt.outcome(true) {
            UploadOutcome::Saved(meta) if changed => {
                UploadOutcome::ReplayedOlder(meta, SaveKind::Put)
            }
            outcome => outcome,
        };
        if let UploadOutcome::OutcomeUnknown(_) = outcome {
            state.start_upload(PendingUpload {
                key: put.send.key,
                sent_len: put.send.sent_len,
                kind: SaveKind::Put,
                with_manifest: false,
            });
        }
        let new_etag = match &outcome {
            UploadOutcome::Saved(meta) | UploadOutcome::ReplayedOlder(meta, _) => meta.etag.clone(),
            _ => None,
        };
        let result = self
            .apply_upload_outcome(&mut state, &put.path, outcome, None)
            .await;
        if let Some(etag) = new_etag {
            self.inner.group_commit.rebase_put(&put.entry.path, etag);
        }
        match result {
            Ok(()) => {
                self.save_again_if_replayed(&mut state, put.seq, changed);
                self.let_go_if_unheld(&mut state, &put.state);
            }
            Err(errno) => {
                self.keep_save_error(put.ino, errno);
                self.discard_if_unheld(&mut state, &put.state, &put.path, errno);
            }
        }
    }

    /// An older attempt's result became the base of a buffer still to save (spec "Keys and
    /// lost answers": one more save): queued again at the same place, so whoever waits for
    /// this entry waits for that save too. A buffer written since the copy waits for its
    /// handle's next flush, unless no handle is left.
    fn save_again_if_replayed(&self, state: &mut WriteState, seq: u64, changed: bool) {
        let unsaved = state.is_dirty() && state.has_unqueued_changes();
        if !unsaved || (changed && state.has_handles()) {
            return;
        }
        let Some(entry) = self.save_entry(state) else {
            return;
        };
        state.mark_queued();
        self.inner.group_commit.put_back(seq, entry);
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

/// Spec "Keys and lost answers": an entry sent once, its answer lost, may be applied under its
/// key already, so the direct save it gets instead replays that key (the server replays a
/// batch's key for a single `PUT` of the same path). A new key on the old base would meet the
/// version that attempt made: a false `ESTALE`, and the buffer lost.
fn replay_lost_key(state: &mut WriteState, entry: &Entry) {
    if entry.sent && state.pending().is_none() {
        state.start_upload(PendingUpload {
            key: entry.key,
            sent_len: entry.body_len,
            kind: SaveKind::Put,
            with_manifest: false,
        });
    }
}

/// A delete conditional on its base (none when the record named no version).
fn batch_delete(entry: &Entry) -> BatchItem {
    let if_match = match &entry.condition {
        Condition::IfMatch(etag) => Some(etag.clone()),
        Condition::None => None,
        Condition::MustNotExist => unreachable!("never sent: see `send_next_batch`"),
    };
    BatchItem::Delete(BatchDelete {
        path: entry.path.clone(),
        if_match,
        key: Some(entry.key),
    })
}

fn batch_put(put: &CopiedPut, body: String) -> BatchItem {
    let (if_match, if_none_match) = match &put.entry.condition {
        Condition::None => (None, None),
        Condition::IfMatch(etag) => (Some(etag.clone()), None),
        Condition::MustNotExist => (None, Some(IF_NONE_MATCH_ANY.to_owned())),
    };
    BatchItem::Put(BatchPut {
        executable: put.executable,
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

/// A batch request the server is known not to have applied (spec "A whole batch refused"),
/// or `None` for a lost answer (no answer, a `5xx`, or a `2xx` that cannot be read, which
/// proves the batch landed). A `400` or `413` is `EIO` whatever a single request's would
/// be: the sender, not the program, made the request. A `401` or `403` (or a token the
/// mount cannot send) fails each item as the single request would.
fn refusal(error: &ClientError) -> Option<Refusal> {
    if may_have_landed(error) {
        return None;
    }
    let (errno, detail) = match error {
        ClientError::Api { status: 413, .. } => (Errno::EIO, PROXY_BODY_LIMIT.to_owned()),
        ClientError::Api { status: 400, .. } => (Errno::EIO, error.to_string()),
        _ => (errno_for(error, Op::Save), error.to_string()),
    };
    Some(Refusal { errno, detail })
}

/// An item over the tenant's inline limit (spec "Failures of one item": sent at once as a
/// single `PUT`).
fn is_too_large(error: &ClientError) -> bool {
    error.code() == Some(ErrorCode::TooLarge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::offline_core;
    use mindmount_testkit::p;

    fn delete_entry(path: &str) -> Entry {
        Entry {
            path: p(path),
            kind: EntryKind::Delete { ino: None },
            condition: Condition::IfMatch(mindmount_proto::ids::ETag::from("\"b\"")),
            first_save: false,
            key: uuid::Uuid::new_v4(),
            body_len: 0,
            sent: false,
        }
    }

    /// Review fix: an entry put back after a lost answer is still queued after a later batch
    /// was answered (the retry was cut short by the nesting rule or a cap): a rename or
    /// unlink at or above it still waits for it.
    #[test]
    fn a_sent_entry_still_queued_blocks_unlink_after_the_run_of_losses_ended() {
        let group = GroupCommit::default();
        {
            let mut state = group.shared.state.lock().unwrap();
            state.queue.push(Entry {
                kind: EntryKind::Put { ino: Ino(7) },
                condition: Condition::MustNotExist,
                first_save: true,
                ..delete_entry("/d/a")
            });
            let (seq, entry) = state.queue.take_batch().remove(0);
            state.queue.put_back(seq, entry);
            state.lost_in_a_row = 0;
        }
        assert!(group.retrying_at_or_below(&p("/d")));
        assert!(group.retrying_at_or_below(&p("/d/a")));
        assert!(!group.retrying_at_or_below(&p("/e")));
    }

    /// Review fix: a delete answered with a `5xx` of its own follows the put rule: outcome
    /// unknown, back in the queue with its key.
    #[tokio::test]
    async fn a_delete_answered_with_a_5xx_goes_back_with_its_key() {
        let cache = tempfile::tempdir().unwrap();
        let core = offline_core(&cache);
        let group = &core.inner.group_commit;
        let entry = delete_entry("/f");
        group.shared.state.lock().unwrap().queue.push(entry.clone());
        let (seq, taken) = group.take_batch().remove(0);
        let unavailable = ClientError::Api {
            status: 503,
            error: None,
            unrecognized: None,
        };
        assert_eq!(
            core.apply_delete(seq, taken, Err(unavailable)),
            Some(Errno::EIO)
        );
        let (back, hidden) = {
            let state = group.shared.state.lock().unwrap();
            let back = state.queue.entry_for(&p("/f")).cloned();
            (back, state.queue.hides(&p("/f")))
        };
        let back = back.expect("put back");
        assert_eq!((back.key, back.sent, hidden), (entry.key, true, true));
    }

    /// The batch twin of a single save's rule: a `2xx` whose body cannot be read proves the
    /// batch landed, so it is no refusal. Every put keeps its key and is sent again, and the
    /// replay answers as the first request did.
    #[test]
    fn a_batch_answered_2xx_with_an_unreadable_body_is_not_refused() {
        let unreadable = ClientError::Decode {
            what: "BatchResponse".to_owned(),
            source: serde_json::from_str::<u8>("not json").unwrap_err(),
        };
        assert!(refusal(&unreadable).is_none(), "keeps every key");
        let missing_header = ClientError::MissingHeader("etag");
        assert!(refusal(&missing_header).is_none(), "keeps every key");
    }

    /// A save blocked on back-pressure when shutdown closes the sender goes on: nothing will
    /// make room any more, and it must not wait forever.
    #[tokio::test]
    async fn close_ends_a_wait_for_room() {
        let group = Arc::new(GroupCommit::default());
        {
            let mut state = group.shared.state.lock().unwrap();
            for i in 0..mindmount_proto::BATCH_MAX_ITEMS {
                state.queue.push(delete_entry(&format!("/f{i}")));
            }
        }
        assert!(group.is_full_for(&p("/new"), 0));
        let waiting = tokio::spawn({
            let group = group.clone();
            async move { group.wait_for_room(&p("/new"), 0).await }
        });
        tokio::task::yield_now().await;
        group.close();
        assert!(!group.is_full_for(&p("/new"), 0), "closed: nothing waits");
        let ended = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert!(ended.is_ok(), "the wait for room ended at close");
    }

    #[test]
    fn the_retry_delay_doubles_up_to_its_cap() {
        assert_eq!(retry_delay(1), RETRY_FIRST_DELAY);
        assert_eq!(retry_delay(2), RETRY_FIRST_DELAY * 2);
        assert_eq!(retry_delay(3), RETRY_FIRST_DELAY * 4);
        assert_eq!(
            retry_delay(7),
            RETRY_MAX_DELAY,
            "100 ms × 64 is past the cap"
        );
        assert_eq!(retry_delay(u32::MAX), RETRY_MAX_DELAY);
    }
}
