use std::io;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use mindmount_client::{WriteCondition, reqwest};
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attr::{Entry, Fh, Ino, Kind, OpenMode, Opened, file_size};
use crate::buffer::{WriteBuffer, WriteState};
use crate::content::ContentKey;
use crate::core::virtual_node::refuse_virtual;
use crate::core::{Handle, MountCore, OwnChange, RecordOnFailure};
use crate::errno::{Errno, Op};
use crate::inodes::Origin;
use crate::locks::InodeGuard;

use super::RECORD_WITHOUT_ETAG;

impl MountCore {
    /// Spec "Creating": a create lives in this mount until its first save. An exclusive
    /// create (`O_EXCL`) is marked "must not exist", so its first save (in a batch) claims
    /// the name; a name created elsewhere meanwhile is found then (`ESTALE`). A name on the
    /// immediate-claim list (lock files) is claimed on the server at once instead, so two
    /// mounts racing for it see `EEXIST` at the create (spec "Exclusive create and the
    /// immediate-claim list").
    pub async fn create(
        &self,
        parent: Ino,
        name: &str,
        mode: OpenMode,
    ) -> Result<(Entry, Opened), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let claim_at_once = mode.exclusive && self.inner.config.immediate_claim_names.matches(name);
        // Held until the new file is in the table (spec "Lock order"), so a rename of a
        // folder above it never runs between resolving the parent's path and the create.
        let (_pass, path) = loop {
            let pass = self.pass_for(parent).await?;
            let parent_path = self.path_of(parent)?;
            self.check_create_name(&parent_path, name)?;
            self.check_parent_writable(&parent_path)?;
            let path = parent_path.join(name)?;
            // A claim of a name this mount's queued delete hides would find the old file
            // on the server: the delete goes first (spec "Waiting": holding nothing).
            if claim_at_once && self.inner.group_commit.hides(&path) {
                drop(pass);
                self.send_queue_and_wait().await?;
                continue;
            }
            break (pass, path);
        };

        let buffer = self.new_buffer(&path)?;
        let (state, server_record) = if claim_at_once {
            let (state, record) = self.claim_now(&path, buffer).await?;
            (state, Some(record))
        } else {
            (self.create_local(&path, buffer, mode.exclusive), None)
        };
        let ino = state.ino();
        self.note_change_above(&path);
        // Installing a write state happens under the file's InodeLock (Concurrency model
        // rule 1), even though a new name rarely has one yet.
        let inode = self.lock_inode(ino).await;
        self.inner
            .files
            .set_served_etag(ino, state.base_etag().cloned());
        let state = self.install_write(&inode, state);
        let fh = self.insert_write_handle(ino, state, mode);
        // The kernel caches this answer: it carries the times later `getattr`s report.
        let attr = match server_record {
            Some(record) => self.attr_of(&path, &record),
            None => {
                let mut attr = self.local_attr(ino, Kind::File, 0);
                self.show_unsaved_write(&mut attr);
                attr
            }
        };
        Ok((self.entry(attr), Opened::fresh(fh)))
    }

    /// An immediate claim: a `PUT` with `If-None-Match: *` creates the empty file on the
    /// server now. Its answer is the base of the next save and the record `create` answers
    /// with.
    async fn claim_now(
        &self,
        path: &FsPath,
        buffer: WriteBuffer,
    ) -> Result<(WriteState, EntryMeta), Errno> {
        let meta = self
            .inner
            .remote
            .put(
                path,
                reqwest::Body::from(Bytes::new()),
                Some(0),
                WriteCondition::IfAbsent,
                Uuid::new_v4(),
                None,
            )
            .await
            .map_err(|error| {
                self.remote_failure(Op::ExclusiveCreate, path, &error, RecordOnFailure::Keep)
            })?;
        let base_etag = meta.etag.clone();
        let record = meta.clone().into_inner();
        self.apply_own_change(path, OwnChange::Created { meta });
        let ino = self.inner.inodes.lock().ino_for(path, Kind::File);
        Ok((WriteState::on_server(ino, buffer, base_etag), record))
    }

    /// An empty, dirty file that only this mount knows until its first upload; `exclusive`
    /// marks it as an exclusive create, for the line a lost claim writes.
    fn create_local(&self, path: &FsPath, buffer: WriteBuffer, exclusive: bool) -> WriteState {
        let ino = self
            .inner
            .inodes
            .lock()
            .add_local(path, Kind::File, Origin::PendingCreate);
        if exclusive {
            WriteState::exclusive_create(ino, buffer)
        } else {
            WriteState::plain_create(ino, buffer)
        }
    }

    /// Spec "Writing": every write handle on a file in this mount shares one buffer. The
    /// InodeLock makes "is there a buffer? if not, load one and install it" one step, so two
    /// opens can never build two buffers (Concurrency model rule 1). A lost state counts as
    /// none: the new handle starts from the server.
    pub(crate) async fn open_for_write(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        self.check_writable_mount()?;
        let inode = self.lock_inode(ino).await;
        let state = match self.joinable_write_state(&inode, mode).await? {
            Some(state) => state,
            None => self.new_write_state(&inode, mode).await?,
        };
        let fh = self.insert_write_handle(ino, state, mode);
        Ok(Opened::fresh(fh))
    }

    /// Joins the file's live write state, if any. A handle that holds the state's lock can
    /// mark it lost without the InodeLock (a failed switch to whole-file), so the state is
    /// checked again once its lock is ours.
    async fn joinable_write_state(
        &self,
        inode: &InodeGuard,
        mode: OpenMode,
    ) -> Result<Option<Arc<AsyncMutex<WriteState>>>, Errno> {
        let Some(state) = self.write_state(inode.ino()) else {
            return Ok(None);
        };
        let mut guard = state.lock().await;
        if guard.is_lost() {
            return Ok(None);
        }
        self.join_write_state(inode, &mut guard, mode).await?;
        drop(guard);
        Ok(Some(state))
    }

    fn insert_write_handle(
        &self,
        ino: Ino,
        state: Arc<AsyncMutex<WriteState>>,
        mode: OpenMode,
    ) -> Fh {
        self.insert_handle(Handle::Write {
            ino,
            state,
            readable: mode.read,
            opened_at: self.inner.files.next_epoch(),
        })
    }

    /// Another handle on a file this mount already writes. The handle is counted only once
    /// the open succeeded, so a failed open never keeps the state alive.
    async fn join_write_state(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        mode: OpenMode,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino());
        if mode.truncate {
            self.truncate_buffer(inode, state, 0).await?;
        } else if mode.read {
            // The InodeLock is held, so an append with an unknown result is settled here the
            // way `truncate_buffer` settles it; `switch_to_whole` would refuse it with `EIO`.
            // A lost whole-file save is not: its buffer already holds everything.
            if state.is_appending() && state.pending().is_some() {
                self.commit(inode, state).await?;
            }
            self.switch_to_whole(state).await?;
        }
        state.join_handle();
        Ok(())
    }

    /// The first write handle on a file in this mount: `O_TRUNC` starts empty, a write-only
    /// `O_APPEND` keeps only the appended bytes, and anything else loads the version this open
    /// saw. A readable handle makes that version the base of the next save.
    async fn new_write_state(
        &self,
        inode: &InodeGuard,
        mode: OpenMode,
    ) -> Result<Arc<AsyncMutex<WriteState>>, Errno> {
        let ino = inode.ino();
        let path = self.path_of(ino)?;
        let meta = self.existing_meta(&path).await?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::ELOOP),
            Kind::File => {}
        }
        let base_etag = self.base_etag_for(ino, meta.etag.as_ref());
        let mut buffer = self.new_buffer(&path)?;
        if mode.truncate {
            let state = WriteState::truncated(ino, buffer, base_etag);
            return Ok(self.install_write(inode, state));
        }
        if mode.append && !mode.read {
            // An append is conditional on its base, so a record without a version cannot be
            // appended to.
            let Some(base_etag) = base_etag else {
                return Err(self.log_failure(Op::Append, &path, Errno::EIO, RECORD_WITHOUT_ETAG));
            };
            let state = WriteState::appending(ino, buffer, file_size(&meta), base_etag);
            return Ok(self.install_write(inode, state));
        }
        // Pinned to the version this open saw (`meta`), never the whole file in memory.
        let etag = self.etag_of(&path, &meta)?;
        self.load_into(&path, &etag, file_size(&meta), &mut buffer)
            .await?;
        if !mode.read {
            return Ok(self.install_write(inode, WriteState::on_server(ino, buffer, base_etag)));
        }
        // A readable handle shows the program this version: the mount (one actor) has read
        // it, so it is the base of the next save.
        self.inner.files.set_served_etag(ino, Some(etag.clone()));
        Ok(self.install_write(inode, WriteState::on_server(ino, buffer, Some(etag))))
    }

    /// Fills `buffer` with the first `len` bytes of version `etag`: from the content cache when
    /// that version is cached, else as version-pinned ranges of `range_chunk_bytes` (1 MiB)
    /// written straight to the temp file — memory stays bounded whatever the file size
    /// (Concurrency model rule 6). A version that changed meanwhile, or a range answered with
    /// another length than asked, fails with `ESTALE`.
    pub(crate) async fn load_into(
        &self,
        path: &FsPath,
        etag: &ETag,
        len: u64,
        buffer: &mut WriteBuffer,
    ) -> Result<(), Errno> {
        let local = |error: io::Error| self.buffer_failure(path, &error);
        buffer.set_len(0).map_err(local)?;
        if len == 0 {
            return Ok(());
        }
        if let Some((node, version)) = etag.current_version()
            && let Some(file) = self.inner.content.get(&ContentKey::whole(node, version))
        {
            return buffer.append_file(file, len).await.map_err(local);
        }
        let step = self.inner.config.range_chunk_bytes;
        let mut start = 0;
        while start < len {
            let end = (start + step).min(len);
            let chunk = self
                .inner
                .remote
                .read_range(path, start..end, etag)
                .await
                .map_err(|error| {
                    self.remote_failure(Op::Load, path, &error, RecordOnFailure::DropIfStale)
                })?;
            if let Err(mismatch) = check_range_answer(&(start..end), chunk.len()) {
                self.inner.meta.lock().invalidate(path);
                return Err(self.log_failure(
                    Op::Load,
                    path,
                    Errno::ESTALE,
                    &format!(
                        "range {start}..{end} answered {} bytes, expected {}",
                        mismatch.received, mismatch.expected
                    ),
                ));
            }
            buffer.write_at(start, &chunk).map_err(local)?;
            start = end;
        }
        Ok(())
    }
}

/// A range answer whose length is not the length asked for.
struct RangeMismatch {
    expected: u64,
    received: u64,
}

/// A range answer must be exactly the bytes asked for: any other length means the version is
/// not the size the buffer expects, so its bytes would land at the wrong offsets.
fn check_range_answer(requested: &Range<u64>, received: usize) -> Result<(), RangeMismatch> {
    let expected = requested.end - requested.start;
    match u64::try_from(received) {
        Ok(received) if received == expected => Ok(()),
        Ok(received) => Err(RangeMismatch { expected, received }),
        Err(_) => Err(RangeMismatch {
            expected,
            received: u64::MAX,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_answer_of_another_length_is_stale() {
        assert!(check_range_answer(&(0..10), 10).is_ok());
        let short = check_range_answer(&(1_048_576..2_097_152), 4).unwrap_err();
        assert_eq!((short.expected, short.received), (1_048_576, 4));
        assert!(check_range_answer(&(0..10), 11).is_err());
    }
}
