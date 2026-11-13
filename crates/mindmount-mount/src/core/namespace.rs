use mindmount_proto::api::MoveRequest;
use mindmount_proto::path::FsPath;
use uuid::Uuid;

use crate::attr::{Entry, Ino, Kind};
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::locks::InodeGuard;

use super::rename_plan::{RenameSource, RenameTarget, ReplacePlan, replace_plan};
use super::virtual_node::refuse_virtual;
use super::{MountCore, OwnChange, RecordOnFailure};

impl MountCore {
    /// Spec "Folders": one `stat` checks the name is free; the folder then exists only in
    /// this mount until a file is created inside it.
    pub async fn mkdir(&self, parent: Ino, name: &str) -> Result<Entry, Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        // Held until the folder is in the table (spec "Lock order").
        let _pass = self.pass_for(parent).await?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        self.check_parent_writable(&parent_path)?;
        let path = parent_path.join(name)?;
        if self.local_entry(&path).is_some()
            || self.fetch_meta(&path).await?.is_some()
            || self.keep_emptied_folder(&path).is_some()
        {
            return Err(Errno::EEXIST);
        }
        let ino = self
            .inner
            .inodes
            .lock()
            .add_local(&path, Kind::Dir, Origin::LocalFolder);
        Ok(self.entry(self.local_attr(ino, Kind::Dir, 0)))
    }

    /// Spec "Folders": a local empty folder is forgotten; a server folder with files is
    /// `ENOTEMPTY`; an anchor is managed through the API (`EPERM`).
    pub async fn rmdir(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let path = self.child_path(parent, name)?;
        let (known, origin, has_local_entries) = {
            let inodes = self.inner.inodes.lock();
            let ino = inodes.find(&path);
            (
                ino.is_some(),
                ino.and_then(|ino| inodes.get(ino))
                    .map(|inode| inode.origin),
                inodes.has_local_descendants(&path),
            )
        };
        if has_local_entries {
            return Err(Errno::ENOTEMPTY);
        }
        if origin == Some(Origin::LocalFolder) {
            self.inner.inodes.lock().remove_local(&path);
            return Ok(());
        }
        let Some(meta) = self.fetch_meta(&path).await? else {
            return self.forget_vanished_folder(&path, known);
        };
        if Kind::of(&meta) != Kind::Dir {
            return Err(Errno::ENOTDIR);
        }
        if meta.implicit {
            return Err(Errno::ENOTEMPTY);
        }
        let page = self
            .inner
            .remote
            .list_page(&path, None)
            .await
            .map_err(|error| {
                self.remote_failure(Op::RmdirCheck, &path, &error, RecordOnFailure::Keep)
            })?;
        if page.entries.is_empty() {
            Err(Errno::EPERM)
        } else {
            Err(Errno::ENOTEMPTY)
        }
    }

    /// `rmdir` of a folder the server no longer has: one this mount emptied (`rm -r`), or
    /// one the kernel still knows that was emptied elsewhere, is simply forgotten.
    fn forget_vanished_folder(&self, path: &FsPath, known: bool) -> Result<(), Errno> {
        let mut inodes = self.inner.inodes.lock();
        let emptied_here = inodes.take_emptied(path);
        if !emptied_here && !known {
            return Err(Errno::ENOENT);
        }
        inodes.detach(path);
        Ok(())
    }

    /// Spec "Folders": a `DELETE` with `If-Match` of the base ETag. Concurrency model rule 1:
    /// an upload of this file finishes first, so a new file is either still local (forgotten
    /// here) or on the server (deleted there) — never left behind.
    pub async fn unlink(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let path = self.child_path(parent, name)?;
        // A save of this file still queued or in flight lands first, holding no lock: a
        // pending create's first save would otherwise reach the server after its unlink.
        // While its save is sent again after a lost answer, the server may hold the file
        // already: the unlink fails and changes nothing (spec "Keys and lost answers").
        if self.inner.group_commit.holds(&path)
            && let Err(errno) = self.send_queue_and_wait().await
            && self.inner.group_commit.retrying_at_or_below(&path)
        {
            return Err(errno);
        }
        let ino = self.inner.inodes.lock().find(&path);
        // The file's InodeLock is held until the unlink is done (Concurrency model rule 1).
        let known = match ino {
            Some(ino) => {
                let inode = self.lock_inode(ino).await;
                let origin = self.binding(ino).origin_at(&path)?;
                Some((inode, origin))
            }
            None => None,
        };
        match &known {
            Some((_, Origin::LocalFolder)) => return Err(Errno::EISDIR),
            Some((inode, Origin::PendingCreate)) => {
                self.inner.inodes.lock().detach(&path);
                self.forget_orphaned_file(inode.ino());
                return Ok(());
            }
            Some((inode, Origin::Server)) => self.settle_pending_upload(inode).await?,
            None => {}
        }
        let Some(meta) = self.fetch_meta(&path).await? else {
            return Err(match self.keep_emptied_folder(&path) {
                Some(_) => Errno::EISDIR,
                None => Errno::ENOENT,
            });
        };
        if Kind::of(&meta) == Kind::Dir {
            return Err(Errno::EISDIR);
        }
        let base = match &known {
            Some((inode, _)) => self.base_etag_for(inode.ino(), meta.etag.as_ref()),
            None => meta.etag.clone(),
        };
        self.inner
            .remote
            .delete(&path, base, Uuid::new_v4())
            .await
            .map_err(|error| {
                self.remote_failure(Op::Delete, &path, &error, RecordOnFailure::Keep)
            })?;
        self.apply_own_change(&path, OwnChange::Removed);
        Ok(())
    }

    /// Spec "Rename": a server move; replacing a file is conditional on the target's base
    /// ETag; a destination that appeared since the mount looked fails with `ESTALE`.
    pub async fn rename(
        &self,
        parent: Ino,
        name: &str,
        new_parent: Ino,
        new_name: &str,
        no_replace: bool,
    ) -> Result<(), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        refuse_virtual(new_parent, new_name)?;
        let from = self.child_path(parent, name)?;
        let to_parent = self.path_of(new_parent)?;
        self.check_create_name(&to_parent, new_name)?;
        let to = to_parent.join(new_name)?;
        if from == to {
            return Ok(());
        }
        if to.is_same_or_descendant_of(&from) {
            return Err(Errno::EINVAL);
        }

        // Spec "Lock order": held until the inode table names the new paths, so a save or
        // create below `from` that starts after the lock set is computed waits for the move.
        let _root = self.inner.renames.begin_rename(&from).await;
        // Spec "Lock order": the queue is sent holding only the root, so no save is in
        // flight under a name that is about to change. A refused batch leaves its files
        // dirty, settled below like any other; saves sent again after a lost answer may be on
        // the server under the old name already, so the rename fails and changes nothing.
        if let Err(errno) = self.send_queue_and_wait().await {
            let group = &self.inner.group_commit;
            if group.retrying_at_or_below(&from) || group.retrying_at_or_below(&to) {
                return Err(errno);
            }
        }
        let (source_ino, target_ino) = {
            let inodes = self.inner.inodes.lock();
            (inodes.find(&from), inodes.find(&to))
        };
        // Concurrency model rule 1: both files' uploads finish first, and none starts until
        // the move and the inode table agree again. A folder rename also moves the files
        // being written below it, so their InodeLocks are taken too. All in ascending inode
        // order (rule 2).
        let locked: Vec<Ino> = source_ino
            .into_iter()
            .chain(target_ino)
            .chain(self.writers_below(&from))
            .collect();
        let inodes = self.lock_inodes(&locked).await;
        let known_source = source_ino
            .map(|ino| Ok::<_, Errno>((ino, self.binding(ino).origin_at(&from)?)))
            .transpose()?;
        for ino in &locked {
            self.settle_pending_upload(guard_of(&inodes, *ino)).await?;
        }
        let target = self.rename_target(&to).await?;
        if no_replace && target != RenameTarget::Free {
            return Err(Errno::EEXIST);
        }

        let source = self.resolve_rename_source(&from, known_source).await?;
        let request = self.move_request(&from, &to, replace_plan(source.kind(), target)?);
        let change = match source {
            RenameSource::LocalFolder => OwnChange::MovedLocalFolder { to },
            RenameSource::PendingCreate(ino) => {
                self.upload_pending_create(guard_of(&inodes, ino)).await?;
                self.move_on_server(&request).await?;
                OwnChange::Moved { to }
            }
            RenameSource::Server(_) => {
                self.move_on_server(&request).await?;
                OwnChange::Moved { to }
            }
        };
        self.apply_own_change(&from, change);
        Ok(())
    }

    /// What the source of a rename is once the locks are held: a local folder or a pending
    /// create is known from its inode, anything else from the server. A folder this mount
    /// emptied moves as the local folder it now is.
    async fn resolve_rename_source(
        &self,
        from: &FsPath,
        known: Option<(Ino, Origin)>,
    ) -> Result<RenameSource, Errno> {
        match known {
            Some((_, Origin::LocalFolder)) => Ok(RenameSource::LocalFolder),
            Some((ino, Origin::PendingCreate)) => Ok(RenameSource::PendingCreate(ino)),
            Some((_, Origin::Server)) | None => match self.fetch_meta(from).await? {
                Some(source) => Ok(RenameSource::Server(Kind::of(&source))),
                None => {
                    self.keep_emptied_folder(from).ok_or(Errno::ENOENT)?;
                    Ok(RenameSource::LocalFolder)
                }
            },
        }
    }

    /// An upload whose response was lost (Concurrency model rule 4) is settled before the
    /// file's name changes: its retry is matched to the request's path, so after a move or
    /// delete it would no longer replay and would fail as a false `ESTALE`.
    async fn settle_pending_upload(&self, inode: &InodeGuard) -> Result<(), Errno> {
        let Some(state) = self.write_state(inode.ino()) else {
            return Ok(());
        };
        let mut state = state.lock().await;
        if state.pending().is_none() {
            return Ok(());
        }
        self.commit(inode, &mut state).await
    }

    /// A file not uploaded yet (an editor's temp file) is uploaded before it is moved.
    async fn upload_pending_create(&self, inode: &InodeGuard) -> Result<(), Errno> {
        let state = self.write_state(inode.ino()).ok_or(Errno::ENOENT)?;
        self.commit(inode, &mut *state.lock().await).await
    }

    /// The server move for `plan`: replacing a file is conditional on that file's base ETag.
    fn move_request(&self, from: &FsPath, to: &FsPath, plan: ReplacePlan) -> MoveRequest {
        let (overwrite, target_if_match) = match plan {
            ReplacePlan::KeepTarget => (false, None),
            ReplacePlan::ReplaceFile { ino, etag } => match ino {
                Some(ino) => (true, self.base_etag_for(ino, etag.as_ref())),
                None => (true, etag),
            },
        };
        MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match,
        }
    }

    async fn move_on_server(&self, request: &MoveRequest) -> Result<(), Errno> {
        let result = self.inner.remote.move_path(request, Uuid::new_v4()).await;
        let Err(error) = result else {
            return Ok(());
        };
        let errno = match errno_for(&error, Op::Move) {
            // The destination appeared after the mount looked (spec "Rename").
            Errno::EEXIST if !request.overwrite => Errno::ESTALE,
            errno => errno,
        };
        let detail = format!("from {}: {error}", request.from);
        Err(self.log_failure(Op::Move, &request.to, errno, &detail))
    }

    /// Files with a write state at or below `folder`, other than `folder` itself.
    fn writers_below(&self, folder: &FsPath) -> Vec<Ino> {
        let writers = self.inner.files.written_files();
        let inodes = self.inner.inodes.lock();
        writers
            .into_iter()
            .filter(|ino| {
                inodes.get(*ino).is_some_and(|inode| {
                    !inode.orphaned
                        && inode.path != *folder
                        && inode.path.is_same_or_descendant_of(folder)
                })
            })
            .collect()
    }

    async fn rename_target(&self, to: &FsPath) -> Result<RenameTarget, Errno> {
        if let Some(entry) = self.local_entry(to) {
            return Ok(self.local_target(to, entry.attr.kind));
        }
        let Some(meta) = self.fetch_meta(to).await? else {
            return Ok(match self.keep_emptied_folder(to) {
                Some(_) => self.local_target(to, Kind::Dir),
                None => RenameTarget::Free,
            });
        };
        Ok(if Kind::of(&meta) == Kind::Dir {
            RenameTarget::Folder
        } else {
            RenameTarget::File {
                ino: self.inner.inodes.lock().find(to),
                etag: meta.etag,
            }
        })
    }

    fn local_target(&self, to: &FsPath, kind: Kind) -> RenameTarget {
        match kind {
            Kind::Dir => RenameTarget::LocalFolder {
                empty: !self.inner.inodes.lock().has_local_descendants(to),
            },
            Kind::File | Kind::Symlink => RenameTarget::LocalFile,
        }
    }
}

/// The guard `rename` took for `ino`, one of the inodes it locked.
fn guard_of(guards: &[InodeGuard], ino: Ino) -> &InodeGuard {
    guards
        .iter()
        .find(|guard| guard.ino() == ino)
        .expect("every locked inode has a guard")
}
