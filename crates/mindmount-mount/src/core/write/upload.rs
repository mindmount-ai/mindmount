use mindmount_client::{ClientError, WriteCondition};
use mindmount_proto::content_hash::ContentHash;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use uuid::Uuid;

use crate::attr::file_size;
use crate::buffer::{PendingUpload, WriteState};
use crate::content::ContentKey;
use crate::core::file_table::ServedVersion;
use crate::core::{Binding, MountCore, OwnChange, RecordOnFailure};
use crate::errno::{Errno, Op, errno_for, is_no_answer};
use crate::locks::InodeGuard;
use crate::remote::Fresh;

/// A commit sends at most this many requests: a replay of a lost upload plus the current
/// content (Concurrency model rule 4).
const MAX_UPLOADS_PER_COMMIT: usize = 2;

const SAVED_WITHOUT_ETAG: &str = "the save's answer has no ETag";
const EXCLUSIVE_CREATE_LOST: &str = "exclusive create lost: before its first save, the name was taken (or the file it replaces changed) elsewhere";

/// The response never arrived, so the server may or may not have applied the upload: keep
/// its key for the next commit (Concurrency model rule 4).
pub(in crate::core) fn outcome_unknown(error: &ClientError) -> bool {
    matches!(error, ClientError::Api { status, .. } if *status >= 500) || is_no_answer(error)
}

/// One upload request (a single request or a batch item): what it sent and how the server
/// answered.
pub(in crate::core) struct Attempt {
    pub result: Result<Fresh<EntryMeta>, ClientError>,
    /// The content hash of the body.
    pub sent_hash: ContentHash,
}

/// What an upload did to the file on the server.
pub(in crate::core) enum UploadOutcome {
    /// The server holds the buffer as `meta`'s version.
    Saved(Fresh<EntryMeta>),
    /// A retried whole-file upload was answered with the *earlier* attempt's recorded
    /// result: the buffer still needs saving, on top of it.
    ReplayedOlder(Fresh<EntryMeta>),
    /// The base version is gone (`ESTALE`): the save is lost.
    Conflict,
    /// The response never arrived: the key is kept for the next commit (rule 4).
    OutcomeUnknown(ClientError),
    /// The server did not apply it: kept dirty, the next flush or fsync tries again.
    Failed(ClientError),
}

impl Attempt {
    /// `retried`: the request reused the key of an upload whose outcome was unknown.
    pub fn outcome(self, retried: bool) -> UploadOutcome {
        match self.result {
            Ok(meta) => {
                let replayed_older = retried
                    && meta.content_hash.as_deref() != Some(self.sent_hash.to_hex().as_str());
                if replayed_older {
                    UploadOutcome::ReplayedOlder(meta)
                } else {
                    UploadOutcome::Saved(meta)
                }
            }
            Err(error) if errno_for(&error, Op::Save) == Errno::ESTALE => UploadOutcome::Conflict,
            Err(error) if outcome_unknown(&error) => UploadOutcome::OutcomeUnknown(error),
            Err(error) => UploadOutcome::Failed(error),
        }
    }
}

impl MountCore {
    /// Uploads a dirty buffer whole, conditional on the base ETag (spec "When uploads
    /// happen"), under the file's InodeLock (Concurrency model rule 1): its holes are fetched
    /// first. An upload whose response was lost keeps its key (`SaveStatus::OutcomeUnknown`),
    /// and the next commit reuses it (rule 4). A buffer a refused batch carried, unchanged
    /// since, is `EIO`.
    pub(crate) async fn commit(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino());
        state.ensure_live()?;
        // Spec "A whole batch refused": no second path for the content a batch carried.
        if state.is_refused() {
            return Err(Errno::EIO);
        }
        for _ in 0..MAX_UPLOADS_PER_COMMIT {
            if !state.is_dirty() {
                return Ok(());
            }
            let path = match self.binding(state.ino()) {
                Binding::Live { path, .. } => path,
                // Unlinked or replaced while open: never recreate it (spec "Writing").
                Binding::Orphaned => {
                    state.mark_clean();
                    return Ok(());
                }
                Binding::Virtual(_) | Binding::Unknown => return Err(Errno::ENOENT),
            };
            self.upload_once(state, &path).await?;
        }
        Ok(())
    }

    /// One upload of the whole buffer.
    async fn upload_once(&self, state: &mut WriteState, path: &FsPath) -> Result<(), Errno> {
        let retrying = state.pending();
        let len = state.size();
        self.fill_from_base(state, 0..len).await?;
        let key = retrying.map_or_else(Uuid::new_v4, |pending| pending.key);
        let condition = state.base().condition();
        let attempt = self.send_whole(state, path, condition, key).await?;
        let outcome = attempt.outcome(retrying.is_some());
        self.apply_upload_outcome(state, path, outcome).await
    }

    /// Applies what an upload did, under the file's InodeLock: a direct upload's and a batch
    /// item's results take the same path (spec "The sender").
    pub(in crate::core) async fn apply_upload_outcome(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        outcome: UploadOutcome,
    ) -> Result<(), Errno> {
        match outcome {
            UploadOutcome::Saved(meta) => self.after_upload(state, path, meta, true),
            UploadOutcome::ReplayedOlder(meta) => {
                self.after_upload(state, path, meta, false)?;
                state.mark_unsaved_after_replay();
                Ok(())
            }
            UploadOutcome::Conflict => {
                state.mark_lost();
                let detail = self.conflict_detail(path, state.base_etag()).await;
                if state.is_exclusive_create() {
                    let detail = format!("{EXCLUSIVE_CREATE_LOST}; {detail}");
                    return Err(self.log_failure(
                        Op::ExclusiveCreate,
                        path,
                        Errno::ESTALE,
                        &detail,
                    ));
                }
                Err(self.log_failure(Op::Save, path, Errno::ESTALE, &detail))
            }
            UploadOutcome::OutcomeUnknown(error) => {
                Err(self.remote_failure(Op::Save, path, &error, RecordOnFailure::Keep))
            }
            UploadOutcome::Failed(error) => {
                state.upload_not_applied();
                Err(self.remote_failure(Op::Save, path, &error, RecordOnFailure::Keep))
            }
        }
    }

    /// Uploads the whole buffer on `condition` (see `SaveBase::condition`). The key is
    /// recorded as pending before the request, so a lost answer is retried with it (rule 4).
    async fn send_whole(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        condition: WriteCondition,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let (body, hash) = state
            .buffer()
            .upload_body()
            .await
            .map_err(|error| self.buffer_failure(path, &error))?;
        state.start_upload(PendingUpload { key });
        let result = self
            .inner
            .remote
            .put(path, body, Some(state.size()), condition, key, Some(hash))
            .await;
        Ok(Attempt {
            result,
            sent_hash: hash,
        })
    }

    /// The save's answer `meta` becomes the buffer's base (`WriteState::rebase`, spec
    /// "Saving"). `buffer_is_this_version`: false when the server replayed an older attempt,
    /// so neither the content cache nor the kernel's pages hold `meta`'s version. An answer
    /// that names no version leaves nothing a later save or hole read could be pinned to: the
    /// save is shown (it happened), and the state is lost, so this call fails with `EIO`
    /// (logged) and every later one on these handles with `ESTALE`.
    fn after_upload(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        meta: Fresh<EntryMeta>,
        buffer_is_this_version: bool,
    ) -> Result<(), Errno> {
        let changed_at = state.facts().unsaved_change_at();
        state.mark_saved();
        let Some(etag) = meta.etag.clone() else {
            state.mark_lost();
            self.apply_own_change(path, OwnChange::Wrote { meta });
            return Err(self.log_failure(Op::Save, path, Errno::EIO, SAVED_WITHOUT_ETAG));
        };
        let size = file_size(&meta);
        state.rebase(etag.clone(), size);
        let version = ContentKey::whole_of(&meta);
        let served = ServedVersion { etag, size };
        if buffer_is_this_version {
            self.cache_saved(state, &meta);
            if let Some(changed_at) = changed_at {
                self.inner.files.remember_saved_change(
                    state.ino(),
                    served.etag.clone(),
                    changed_at,
                );
            }
            self.inner
                .files
                .note_saved_from_kernel(state.ino(), Some(served), version);
        } else {
            self.inner.files.set_served(state.ino(), Some(served));
        }
        self.apply_own_change(path, OwnChange::Wrote { meta });
        Ok(())
    }

    /// Keeps a just-saved small file in the content cache, so the next open needs no `GET`.
    /// A file above `whole_file_max_bytes` is read by ranges, never as a cached whole copy.
    /// The copy runs detached on the blocking pool: the save publishes its new record with
    /// no await in between (an await there lets a `getattr` answer the old times). A change
    /// to the buffer during the copy leaves the version uncached.
    fn cache_saved(&self, state: &WriteState, meta: &EntryMeta) {
        let len = state.buffer().len();
        let fits =
            len <= self.inner.config.whole_file_max_bytes && len <= self.inner.content.capacity();
        let (Some(key), Some(etag)) = (ContentKey::whole_of(meta), &meta.etag) else {
            return;
        };
        if !fits {
            return;
        }
        let source = match state.buffer().try_clone() {
            Ok(source) => source,
            Err(error) => {
                tracing::debug!(%error, ?key, "caching a saved file failed");
                return;
            }
        };
        let (core, ino, etag, facts) = (self.clone(), state.ino(), etag.clone(), state.facts());
        let saved = facts.changes();
        tokio::task::spawn_blocking(move || {
            let unchanged = || facts.changes() == saved;
            let content = &core.inner.content;
            let cached = match source.file() {
                Some(file) => content.insert_from(key, file, len, unchanged),
                // Bytes held in memory never change: a change moves them to a new temp file.
                None => source
                    .read_all()
                    .and_then(|bytes| content.insert(key, &bytes)),
            };
            match cached {
                Ok(_) => core.inner.files.set_cached(ino, key, etag),
                Err(error) => tracing::debug!(%error, ?key, "caching a saved file failed"),
            }
        });
    }

    /// For the error log: base and current versions, and who changed the file when.
    async fn conflict_detail(&self, path: &FsPath, base: Option<&ETag>) -> String {
        let base = base.map_or("none", ETag::as_str);
        match self.inner.remote.stat(path).await {
            Ok(current) => {
                let current = current.into_inner();
                format!(
                    "base={base} current={} by={} at={}",
                    current.etag.as_ref().map_or("", ETag::as_str),
                    current.modified_by.unwrap_or_default(),
                    current
                        .modified_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default()
                )
            }
            Err(_) => format!("base={base} current=unknown"),
        }
    }
}
