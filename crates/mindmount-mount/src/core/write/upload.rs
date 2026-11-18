use mindmount_client::{ClientError, WriteCondition};
use mindmount_proto::content_hash::ContentHash;
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, Manifest};
use uuid::Uuid;

use crate::attr::file_size;
use crate::buffer::{PendingUpload, SaveKind, SignatureSlot, WriteState};
use crate::content::ContentKey;
use crate::core::file_table::ServedVersion;
use crate::core::write::delta::{
    RangeDelta, SaveChoice, choose_save, range_delta, range_delta_body,
};
use crate::core::write::rewrite::{Rewrite, RewriteDelta, delta_body};
use crate::core::{Binding, MountCore, OwnChange, RecordOnFailure};
use crate::errno::{Errno, Op, errno_for, is_no_answer};
use crate::locks::InodeGuard;
use crate::remote::{Fresh, RemoteResult};

/// A commit sends at most this many requests: a replay of a lost upload plus the current
/// content (Concurrency model rule 4).
const MAX_UPLOADS_PER_COMMIT: usize = 2;

const REWRITE_DELTA_MISMATCH: &str = "mount bug: a rewrite delta built other content than its expected content hash; saved by a full upload instead";
const SAVED_WITHOUT_ETAG: &str = "the save's answer has no ETag";
const EXCLUSIVE_CREATE_LOST: &str = "exclusive create lost: before its first save, the name was taken (or the file it replaces changed) elsewhere";

/// The response never arrived, so the server may or may not have applied the upload: keep
/// its key for the next commit (Concurrency model rule 4).
pub(in crate::core) fn outcome_unknown(error: &ClientError) -> bool {
    matches!(error, ClientError::Api { status, .. } if *status >= 500) || is_no_answer(error)
}

/// The write may be on the server: its answer never arrived (`outcome_unknown`), or a `2xx`
/// arrived that could not be read, which proves it landed. Either way its key is kept.
pub(in crate::core) fn may_have_landed(error: &ClientError) -> bool {
    outcome_unknown(error)
        || matches!(
            error,
            ClientError::Decode { .. } | ClientError::MissingHeader(_)
        )
}

/// One upload request (a single request or a batch item): what it sent and how the server
/// answered.
pub(in crate::core) struct Attempt {
    pub result: Result<Fresh<EntryMeta>, ClientError>,
    /// The content hash of the file it sent: a full upload's. A range delta sends none.
    pub sent_hash: Option<ContentHash>,
    pub kind: SaveKind,
    /// The written version's manifest, when the save asked for it (a large file).
    pub manifest: Option<Manifest>,
}

/// What an upload did to the file on the server.
pub(in crate::core) enum UploadOutcome {
    /// The server holds the buffer as `meta`'s version.
    Saved(Fresh<EntryMeta>),
    /// A retried upload of `SaveKind` was answered with what may be the *earlier* attempt's
    /// recorded result (another content hash than sent, or none sent): the buffer still
    /// needs saving, on top of it.
    ReplayedOlder(Fresh<EntryMeta>, SaveKind),
    /// The base version is gone (`ESTALE`): the save is lost.
    Conflict,
    /// The response never arrived, or a `2xx` could not be read (`may_have_landed`): the key
    /// is kept for the next commit (rule 4).
    OutcomeUnknown(ClientError),
    /// The server did not apply it: kept dirty, the next flush or fsync tries again.
    Failed(ClientError),
}

impl Attempt {
    /// `retried`: the request reused the key of an upload whose outcome was unknown.
    pub fn outcome(self, retried: bool) -> UploadOutcome {
        match self.result {
            Ok(meta) => {
                let answered = meta.content_hash.as_deref();
                let these_bytes = self
                    .sent_hash
                    .is_some_and(|sent| answered == Some(sent.to_hex().as_str()));
                if retried && !these_bytes {
                    UploadOutcome::ReplayedOlder(meta, self.kind)
                } else {
                    UploadOutcome::Saved(meta)
                }
            }
            Err(error) if errno_for(&error, Op::Save) == Errno::ESTALE => UploadOutcome::Conflict,
            Err(error) if may_have_landed(&error) => UploadOutcome::OutcomeUnknown(error),
            Err(error) => UploadOutcome::Failed(error),
        }
    }
}

/// A save's answer with `?manifest`, split into the record's result and the manifest.
fn split_manifest(
    answer: RemoteResult<(Fresh<EntryMeta>, Manifest)>,
) -> (Result<Fresh<EntryMeta>, ClientError>, Option<Manifest>) {
    match answer {
        Ok((meta, manifest)) => (Ok(meta), Some(manifest)),
        Err(error) => (Err(error), None),
    }
}

/// The server refused the content: it does not have the expected content hash.
fn is_content_mismatch(result: &Result<Fresh<EntryMeta>, ClientError>) -> bool {
    is_refused_with(result, ErrorCode::ContentMismatch)
}

/// The server refused a delta for holding more COPY commands than it accepts.
fn is_delta_too_complex(result: &Result<Fresh<EntryMeta>, ClientError>) -> bool {
    is_refused_with(result, ErrorCode::DeltaTooComplex)
}

fn is_refused_with(result: &Result<Fresh<EntryMeta>, ClientError>, code: ErrorCode) -> bool {
    matches!(
        result,
        Err(ClientError::Api { error: Some(error), .. }) if error.code == code
    )
}

impl MountCore {
    /// Saves a dirty buffer, conditional on the base ETag (spec "When uploads happen"), under
    /// the file's InodeLock (Concurrency model rule 1): a full upload or a range delta
    /// (`choose_save`). An upload whose response was lost keeps its key (`SaveStatus::OutcomeUnknown`),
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

    /// One save: the whole buffer, its holes fetched first, or a range delta, which copies
    /// the holes from the base on the server and so fetches nothing (spec "Saving").
    async fn upload_once(&self, state: &mut WriteState, path: &FsPath) -> Result<(), Errno> {
        let retrying = state.pending();
        let key = retrying.map_or_else(Uuid::new_v4, |pending| pending.key);
        let inline_max = Some(self.inner.group_commit.inline_limit());
        let mut attempt = match choose_save(state, inline_max) {
            SaveChoice::Full => self.send_full(state, path, key, None).await?,
            SaveChoice::RangeDelta(delta) => self.send_range_delta(state, path, delta, key).await?,
            SaveChoice::Rewrite => match self.rewrite_delta(state, path).await? {
                Rewrite::Delta(delta) => {
                    let attempt = self.send_rewrite_delta(state, path, delta, key).await?;
                    self.full_upload_if_mismatched(state, path, key, attempt)
                        .await?
                }
                // A pending `PATCH` is resent as one: its signature was cancelled meanwhile.
                Rewrite::NoSignature if retrying.is_some() => {
                    let delta = range_delta(state);
                    self.send_range_delta(state, path, delta, key).await?
                }
                Rewrite::NoSignature => self.send_full(state, path, key, None).await?,
                Rewrite::HalfTheFile { hash } => {
                    self.send_full(state, path, key, Some(hash)).await?
                }
            },
        };
        // A full upload after a refused delta used a new key: not a retry.
        let retried = retrying.is_some_and(|pending| pending.kind == attempt.kind);
        let manifest = attempt.manifest.take();
        let outcome = attempt.outcome(retried);
        if let (Some(pending), UploadOutcome::ReplayedOlder(meta, _)) = (retrying, &outcome) {
            tracing::debug!(
                key = %pending.key,
                kind = ?pending.kind,
                sent_len = pending.sent_len,
                answered_len = file_size(meta),
                "a retried save's answer may be the earlier attempt's: one more save follows"
            );
        }
        self.apply_upload_outcome(state, path, outcome, manifest)
            .await
    }

    /// Applies what an upload did, under the file's InodeLock: a direct upload's and a batch
    /// item's results take the same path (spec "The sender"). `manifest`: the saved
    /// version's, when the save asked for it (a batch item never does).
    pub(in crate::core) async fn apply_upload_outcome(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        outcome: UploadOutcome,
        manifest: Option<Manifest>,
    ) -> Result<(), Errno> {
        match outcome {
            UploadOutcome::Saved(meta) => self.after_upload(state, path, meta, None, manifest),
            UploadOutcome::ReplayedOlder(meta, kind) => {
                self.after_upload(state, path, meta, Some(kind), manifest)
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

    /// A full upload: the holes fetched first, then the whole buffer on the base.
    /// `known_hash`: the buffer's content hash, when a rewrite's diff computed it already.
    async fn send_full(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        key: Uuid,
        known_hash: Option<ContentHash>,
    ) -> Result<Attempt, Errno> {
        let len = state.size();
        self.fill_from_base(state, 0..len).await?;
        let condition = state.base().condition();
        self.send_whole(state, path, condition, key, known_hash)
            .await
    }

    /// Sends a rewrite delta onto the base (`If-Match`) with the expected content hash, from
    /// its temp file. The key is recorded as pending, with its kind, before the request.
    async fn send_rewrite_delta(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        delta: RewriteDelta,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let if_match = state
            .base_etag()
            .cloned()
            .expect("a rewrite delta is chosen only onto a known base version");
        let body = delta_body(&delta).map_err(|error| self.buffer_failure(path, &error))?;
        let result_len = state.size();
        let with_manifest = self.manifest_flag(state, key, result_len);
        state.start_upload(PendingUpload {
            key,
            sent_len: result_len,
            kind: SaveKind::Patch,
            with_manifest,
        });
        let remote = &self.inner.remote;
        let (result, manifest) = if with_manifest {
            split_manifest(
                remote
                    .patch_with_manifest(path, body, result_len, &if_match, Some(delta.hash), key)
                    .await,
            )
        } else {
            let answer = remote
                .patch(path, body, result_len, &if_match, Some(delta.hash), key)
                .await;
            (answer, None)
        };
        Ok(Attempt {
            result,
            sent_hash: Some(delta.hash),
            kind: SaveKind::Patch,
            manifest,
        })
    }

    /// A rewrite delta refused with `422 delta_too_complex` (too many COPY commands) is sent
    /// as one full upload. One refused with `422 content_mismatch` built other bytes than the buffer:
    /// a bug in the mount's diff, logged with the base and the expected hash. Nothing was
    /// stored, so the file is saved by one full upload on the same base, under a new key, and
    /// the signature is dropped. Any other answer is returned as it is.
    async fn full_upload_if_mismatched(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        key: Uuid,
        attempt: Attempt,
    ) -> Result<Attempt, Errno> {
        if is_delta_too_complex(&attempt.result) {
            // Nothing was stored: the same content goes as one full upload, under a new key.
            state.upload_not_applied();
            *state.signature_slot() = SignatureSlot::None;
            return self
                .send_full(state, path, Uuid::new_v4(), attempt.sent_hash)
                .await;
        }
        if !is_content_mismatch(&attempt.result) {
            return Ok(attempt);
        }
        state.upload_not_applied();
        *state.signature_slot() = SignatureSlot::None;
        let detail = format!(
            "{REWRITE_DELTA_MISMATCH}: base={} expected_hash={} key={key}",
            state.base_etag().map_or("none", ETag::as_str),
            attempt
                .sent_hash
                .map(|hash| hash.to_hex())
                .unwrap_or_default(),
        );
        self.inner
            .errors
            .record(Op::Save.into(), path, Errno::EIO, &detail);
        self.send_full(state, path, Uuid::new_v4(), attempt.sent_hash)
            .await
    }

    /// Uploads the whole buffer on `condition` (see `SaveBase::condition`). The key is
    /// recorded as pending before the request, so a lost answer is retried with it (rule 4).
    /// `known_hash`: as for `send_full`.
    async fn send_whole(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        condition: WriteCondition,
        key: Uuid,
        known_hash: Option<ContentHash>,
    ) -> Result<Attempt, Errno> {
        let (body, hash) = state
            .buffer()
            .upload_body(known_hash)
            .await
            .map_err(|error| self.buffer_failure(path, &error))?;
        let len = state.size();
        let with_manifest = self.manifest_flag(state, key, len);
        state.start_upload(PendingUpload {
            key,
            sent_len: len,
            kind: SaveKind::Put,
            with_manifest,
        });
        let remote = &self.inner.remote;
        let (result, manifest) = if with_manifest {
            split_manifest(
                remote
                    .put_with_manifest(path, body, Some(len), condition, key, Some(hash))
                    .await,
            )
        } else {
            let answer = remote
                .put(path, body, Some(len), condition, key, Some(hash))
                .await;
            (answer, None)
        };
        Ok(Attempt {
            result,
            sent_hash: Some(hash),
            kind: SaveKind::Put,
            manifest,
        })
    }

    /// Sends the buffer's range delta onto its base (`If-Match`), streamed from the buffer,
    /// with no expected content hash: it copies exactly what was written (spec decision 1).
    /// The key is recorded as pending, with its kind, before the request.
    async fn send_range_delta(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        delta: RangeDelta,
        key: Uuid,
    ) -> Result<Attempt, Errno> {
        let if_match = state
            .base_etag()
            .cloned()
            .expect("a range delta is chosen only onto a known base version");
        let body = range_delta_body(state).map_err(|error| self.buffer_failure(path, &error))?;
        let (remote, len) = (&self.inner.remote, delta.result_len);
        let with_manifest = self.manifest_flag(state, key, len);
        state.start_upload(PendingUpload {
            key,
            sent_len: len,
            kind: SaveKind::Patch,
            with_manifest,
        });
        let (result, manifest) = if with_manifest {
            split_manifest(
                remote
                    .patch_with_manifest(path, body, len, &if_match, None, key)
                    .await,
            )
        } else {
            (
                remote.patch(path, body, len, &if_match, None, key).await,
                None,
            )
        };
        Ok(Attempt {
            result,
            sent_hash: None,
            kind: SaveKind::Patch,
            manifest,
        })
    }

    /// A save of a file over `whole_file_max_bytes` asks for the written version's manifest:
    /// the file is read by ranges, and the save warms them (`warm`).
    pub(in crate::core) fn wants_manifest(&self, result_len: u64) -> bool {
        result_len > self.inner.config.whole_file_max_bytes
    }

    /// Whether a save under `key` asks for the manifest. A retry sends the flag its key was
    /// first sent with: the server replays the first answer as it was given, so a retry that
    /// adds `?manifest` would get an answer without one (server spec, "Files"). A new key
    /// decides by the file's size (`wants_manifest`).
    fn manifest_flag(&self, state: &WriteState, key: Uuid, result_len: u64) -> bool {
        match state.pending() {
            Some(pending) if pending.key == key => pending.with_manifest,
            _ => self.wants_manifest(result_len),
        }
    }

    /// The save's answer `meta` becomes the buffer's base (`WriteState::rebase`, spec
    /// "Saving"). `replayed`: the kind of a retried request whose answer may be an older
    /// attempt's (`WriteState::rebase_after_replay`), so neither the content cache nor the
    /// kernel's pages hold `meta`'s version (its `manifest` is kept all the same: it
    /// describes that version). A large file's save warms the ranges it holds (`warm`). An
    /// answer
    /// that names no version leaves nothing a later save or hole read could be pinned to: the
    /// save is shown (it happened), and the state is lost, so this call fails with `EIO`
    /// (logged) and every later one on these handles with `ESTALE`.
    fn after_upload(
        &self,
        state: &mut WriteState,
        path: &FsPath,
        meta: Fresh<EntryMeta>,
        replayed: Option<SaveKind>,
        manifest: Option<Manifest>,
    ) -> Result<(), Errno> {
        let changed_at = state.facts().unsaved_change_at();
        state.mark_saved();
        let Some(etag) = meta.etag.clone() else {
            state.mark_lost();
            self.apply_own_change(path, OwnChange::Wrote { meta });
            return Err(self.log_failure(Op::Save, path, Errno::EIO, SAVED_WITHOUT_ETAG));
        };
        let size = file_size(&meta);
        let version = meta.node_id.zip(meta.version);
        let saved_layout = manifest.and_then(|manifest| self.keep_saved_manifest(&meta, manifest));
        let served = ServedVersion {
            etag: etag.clone(),
            size,
        };
        if let Some(kind) = replayed {
            state.rebase_after_replay(etag, size, kind);
            self.inner.files.set_served(state.ino(), Some(served));
        } else {
            // Planned on the base the buffer's holes are of, before the rebase.
            let warm = saved_layout.map(|layout| self.plan_warm(state, &layout));
            state.rebase(etag, size);
            match warm {
                Some(plan) => self.warm_saved(state, plan),
                None => self.cache_saved(state, &meta),
            }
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
        }
        self.apply_own_change(path, OwnChange::Wrote { meta });
        Ok(())
    }

    /// Keeps a just-saved small file in the content cache, so the next open needs no `GET`.
    /// A file above `whole_file_max_bytes` is read by ranges, never as a cached whole copy.
    /// The copy runs detached on the blocking pool: the save publishes its new record with
    /// no await in between (an await there lets a `getattr` answer the old times). A change
    /// to the buffer during the copy leaves the version uncached. A buffer with holes (a
    /// range delta copied them on the server) does not hold the version: not cached.
    fn cache_saved(&self, state: &WriteState, meta: &EntryMeta) {
        let len = state.buffer().len();
        let fits =
            len <= self.inner.config.whole_file_max_bytes && len <= self.inner.content.capacity();
        if !state.holes_in(0..len).is_empty() {
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn failed_put(error: ClientError) -> Attempt {
        Attempt {
            result: Err(error),
            sent_hash: None,
            kind: SaveKind::Put,
            manifest: None,
        }
    }

    /// A `2xx` proves the save landed, so an answer that cannot be read keeps the key, as a
    /// lost one does: a new key on the old base would meet the version it made.
    #[test]
    fn an_unreadable_success_answer_is_an_unknown_outcome() {
        let unreadable = serde_json::from_str::<u32>("<html>").unwrap_err();
        let errors = [
            ClientError::Decode {
                what: "EntryMeta".to_owned(),
                source: unreadable,
            },
            ClientError::MissingHeader("ETag"),
        ];
        for error in errors {
            let shown = error.to_string();
            assert!(
                matches!(
                    failed_put(error).outcome(false),
                    UploadOutcome::OutcomeUnknown(_)
                ),
                "{shown}"
            );
        }
    }
}
