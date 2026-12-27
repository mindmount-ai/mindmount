use std::sync::Arc;

use bytes::Bytes;
use mindmount_client::{WriteCondition, reqwest};
use mindmount_proto::content_hash::{ContentHash, ContentHasher};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attr::{Entry, Fh, Ino, Kind, OpenMode, Opened, file_size};
use crate::buffer::{WriteBuffer, WriteState};
use crate::core::file_table::ServedVersion;
use crate::core::virtual_node::refuse_virtual;
use crate::core::{Handle, MountCore, OwnChange, Placement, RecordOnFailure};
use crate::errno::{Errno, Op};
use crate::inodes::Origin;
use crate::locks::InodeGuard;
use crate::remote::PutFields;

impl MountCore {
    /// Spec "Creating": a create lives in this mount until its first save. An exclusive
    /// create (`O_EXCL`) is marked "must not exist", so its first save (in a batch) claims
    /// the name; a name created elsewhere meanwhile is found then (`ESTALE`). A name on the
    /// immediate-claim list (lock files) is claimed on the server at once instead, so two
    /// mounts racing for it see `EEXIST` at the create (spec "Exclusive create and the
    /// immediate-claim list"). A local-only name stays in this mount (spec "Local-only
    /// names").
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
            let placement = self.check_create_name(&parent_path, name)?;
            self.check_parent_writable(&parent_path)?;
            let path = parent_path.join(name)?;
            if placement == Placement::LocalOnly {
                return self.create_local_only(&path, mode).await;
            }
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
            let (state, record) = self.claim_now(&path, buffer, mode).await?;
            (state, Some(record))
        } else {
            let state = self.create_local(&path, buffer, mode.exclusive);
            self.set_new_file_executable(state.ino(), mode);
            (state, None)
        };
        let ino = state.ino();
        self.note_change_above(&path);
        // Installing a write state happens under the file's InodeLock (Concurrency model
        // rule 1), even though a new name rarely has one yet.
        let inode = self.lock_inode(ino).await;
        let served = state
            .base_etag()
            .zip(state.base_size())
            .map(|(etag, size)| ServedVersion {
                etag: etag.clone(),
                size,
            });
        self.inner.files.set_served(ino, served);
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
    /// server now, with its content hash, as every full upload sends. Its answer is the base
    /// of the next save and the record `create` answers with.
    async fn claim_now(
        &self,
        path: &FsPath,
        buffer: WriteBuffer,
        mode: OpenMode,
    ) -> Result<(WriteState, EntryMeta), Errno> {
        let meta = self
            .inner
            .remote
            .put(
                path,
                reqwest::Body::from(Bytes::new()),
                PutFields {
                    content_length: Some(0),
                    content_hash: Some(empty_content_hash()),
                    executable: Some(mode.executable && !self.inner.config.no_exec),
                },
                WriteCondition::IfAbsent,
                Uuid::new_v4(),
            )
            .await
            .map_err(|error| {
                self.remote_failure(Op::ExclusiveCreate, path, &error, RecordOnFailure::Keep)
            })?;
        let base_etag = meta.etag.clone();
        let record = meta.clone().into_inner();
        self.apply_own_change(path, OwnChange::Created { meta });
        let ino = self.inner.inodes.lock().ino_for(path, Kind::File);
        let state = WriteState::on_server(ino, buffer, base_etag, 0)
            .map_err(|error| self.buffer_failure(path, &error))?;
        Ok((state, record))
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
        self.refuse_server_local_only(ino)?;
        let inode = self.lock_inode(ino).await;
        let state = match self.joinable_write_state(&inode, mode).await? {
            Some(state) => state,
            None => self.new_write_state(&inode, mode).await?,
        };
        let fh = self.insert_write_handle(ino, state, mode);
        Ok(Opened::fresh(fh))
    }

    /// Joins the file's live write state, if any. A handle that holds the state's lock can
    /// mark it lost without the InodeLock (a hole read of a replaced base), so the state is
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
        self.join_write_state(inode, &mut guard, mode)?;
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

    /// Another handle on a file this mount already writes: it reads and writes the same
    /// partial buffer. The handle is counted only once the open succeeded, so a failed open
    /// never keeps the state alive.
    fn join_write_state(
        &self,
        inode: &InodeGuard,
        state: &mut WriteState,
        mode: OpenMode,
    ) -> Result<(), Errno> {
        debug_assert_eq!(inode.ino(), state.ino());
        if mode.truncate {
            self.truncate_buffer(inode, state, 0)?;
        }
        state.join_handle();
        Ok(())
    }

    /// The first write handle on a file in this mount: a partial buffer on the version this
    /// open saw, with nothing fetched (spec "Opening"); `O_TRUNC` keeps nothing of it. A
    /// readable handle makes the current version the base of the next save, as it shows
    /// the program that version; a write-only one keeps the version this mount last served.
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
        let buffer = self.new_buffer(&path)?;
        if mode.truncate {
            let base = self.base_version(ino, &meta);
            let (etag, size) = base.map_or((None, None), |base| (Some(base.etag), Some(base.size)));
            let mut state = WriteState::truncated(ino, buffer, etag, size);
            self.start_signature(&mut state);
            return Ok(self.install_write(inode, state));
        }
        // Its holes are read pinned to the base: the record must name a version.
        let current = ServedVersion {
            etag: self.etag_of(&path, &meta)?,
            size: file_size(&meta),
        };
        let base = if mode.read {
            self.inner.files.set_served(ino, Some(current.clone()));
            current
        } else {
            self.inner.files.served(ino).unwrap_or(current)
        };
        let state = WriteState::on_server(ino, buffer, Some(base.etag), base.size)
            .map_err(|error| self.buffer_failure(&path, &error))?;
        Ok(self.install_write(inode, state))
    }
}

/// The content hash of an empty file, which an immediate claim creates.
fn empty_content_hash() -> ContentHash {
    ContentHasher::new().finish().0
}
