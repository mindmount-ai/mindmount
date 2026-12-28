use std::time::{Instant, SystemTime};

use mindmount_proto::api::MoveRequest;
use mindmount_proto::path::FsPath;
use uuid::Uuid;

use crate::attr::{Entry, Ino, Kind};
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::locks::InodeGuard;

use super::group_commit::{Condition, DeleteQueued};
use super::listings::ListingChange;
use super::read::ReadSource;
use super::rename_plan::{RenameSource, RenameTarget, ReplacePlan, replace_plan};
use super::virtual_node::refuse_virtual;
use super::{Handle, MountCore, OwnChange, Placement, RecordOnFailure};

impl MountCore {
    /// Spec "Folders": one `stat` checks the name is free; the folder then exists only in
    /// this mount until a file is created inside it. A local-only name sends nothing.
    pub async fn mkdir(&self, parent: Ino, name: &str) -> Result<Entry, Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        // Held until the folder is in the table (spec "Lock order").
        let _pass = self.pass_for(parent).await?;
        let parent_path = self.path_of(parent)?;
        let placement = self.check_create_name(&parent_path, name)?;
        self.check_parent_writable(&parent_path)?;
        let path = parent_path.join(name)?;
        if placement == Placement::LocalOnly {
            return self.mkdir_local_only(&path).await;
        }
        if self.local_entry(&path).is_some() {
            return Err(Errno::EEXIST);
        }
        // Inside a new folder, or one a recent listing lacks the name in, the server is known
        // not to have the name: no `stat`. Free of queued saves too: both check the queue for
        // an entry at or below it. A folder this mount emptied and keeps still takes the name,
        // as it does for `lookup`.
        let known_absent =
            self.absent_in_new_folder(&path).is_some() || self.not_listed_here(&path).is_some();
        let on_server = !known_absent && self.fetch_meta(&path).await?.is_some();
        if on_server || self.keep_emptied_folder(&path).is_some() {
            return Err(Errno::EEXIST);
        }
        let ino = {
            let mut inodes = self.inner.inodes.lock();
            let ino = inodes.add_local(&path, Kind::Dir, Origin::LocalFolder);
            inodes.note_created(ino, Instant::now() + self.inner.config.negative_ttl);
            inodes.note_change_in(&path, SystemTime::now());
            ino
        };
        self.note_change_above(&path);
        Ok(self.entry(self.local_attr(ino, Kind::Dir, 0)))
    }

    /// Spec "Folders": a local empty folder is forgotten; a server folder with files is
    /// `ENOTEMPTY`; an anchor is managed through the API (`EPERM`). Spec "The queue in the
    /// mount's view": a server folder whose last listing this mount emptied (`rm -r`) is
    /// forgotten at once and nothing is sent; any other sends the queue and waits first. A
    /// local-only folder is answered here (spec "Local-only names").
    pub async fn rmdir(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let path = self.child_path(parent, name)?;
        if let Some(removed) = self.rmdir_local_only(&path) {
            return removed;
        }
        let (known, origin, has_local_entries) = self.folder_facts(&path);
        if has_local_entries {
            return Err(Errno::ENOTEMPTY);
        }
        if origin == Some(Origin::LocalFolder) {
            self.inner.inodes.lock().remove_local(&path);
            self.listings_changed(ListingChange::Removed(path.clone()));
            self.note_change_above(&path);
            return Ok(());
        }
        if self.inner.group_commit.hides(&path) {
            return Err(Errno::ENOENT);
        }
        if self.inner.listings.all_removed(&path) {
            self.forget_folder(&path);
            self.inner.group_commit.hide_folder(&path);
            return Ok(());
        }
        // Holding nothing: the sender needs the locks. While entries below are sent again
        // after a lost answer the server may still hold them: the wait's error is the answer
        // (as for rename and unlink). Otherwise the check below finds what is left.
        if let Err(errno) = self.send_queue_and_wait().await
            && self.inner.group_commit.retrying_at_or_below(&path)
        {
            return Err(errno);
        }
        let (known_now, _, has_local_entries) = self.folder_facts(&path);
        let known = known || known_now;
        if has_local_entries {
            return Err(Errno::ENOTEMPTY);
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

    /// Whether this mount knows `path`, its origin, and whether it holds local entries (or
    /// folders it emptied) below it.
    fn folder_facts(&self, path: &FsPath) -> (bool, Option<Origin>, bool) {
        let inodes = self.inner.inodes.lock();
        let ino = inodes.find(path);
        (
            ino.is_some(),
            ino.and_then(|ino| inodes.get(ino))
                .map(|inode| inode.origin),
            inodes.has_local_descendants(path),
        )
    }

    /// `rmdir` of a folder the server no longer has: one this mount emptied (`rm -r`), or
    /// one the kernel still knows that was emptied elsewhere, is simply forgotten.
    fn forget_vanished_folder(&self, path: &FsPath, known: bool) -> Result<(), Errno> {
        let emptied_here = self.inner.inodes.lock().take_emptied(path);
        if !emptied_here && !known {
            return Err(Errno::ENOENT);
        }
        self.forget_folder(path);
        Ok(())
    }

    /// A folder removed by `rmdir`: out of the inode table and its parent's listing.
    fn forget_folder(&self, path: &FsPath) {
        {
            let mut inodes = self.inner.inodes.lock();
            inodes.take_emptied(path);
            inodes.detach(path);
        }
        self.inner.meta.lock().invalidate(path);
        self.listings_changed(ListingChange::FolderForgotten(path.clone()));
        self.note_change_above(path);
    }

    /// Spec "What enters the queue": the file is checked as before (a fresh record or one
    /// `stat`), then a delete conditional on its base is queued, its name hidden, its inode
    /// orphaned (open handles keep their buffer) and the change applied here at once. A
    /// file whose first save is queued and not sent yet sends nothing at all. A local-only
    /// file is removed here; a server entry with a local-only name is an ordinary delete.
    pub async fn unlink(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        loop {
            // Spec "Lock order": the pass before the mount file lock.
            let (_pass, path) = self.pass_for_child(parent, name).await?;
            let group = &self.inner.group_commit;
            // While its save is sent again after a lost answer, the server may hold the file
            // already: the unlink fails and changes nothing (spec "Keys and lost answers").
            if group.retrying_at_or_below(&path) {
                drop(_pass);
                self.send_queue_and_wait().await?;
                continue;
            }
            match self.unlink_at(&path).await? {
                Unlinked::Done => {
                    self.note_change_above(&path);
                    return Ok(());
                }
                // The batch in flight carries the file: its result is the delete's base.
                Unlinked::InFlight => {
                    drop(_pass);
                    group.wait_for_in_flight().await;
                }
                // A save of it sent once is queued: its outcome is the delete's base.
                Unlinked::AfterTheQueue => {
                    drop(_pass);
                    self.send_queue_and_wait().await?;
                }
            }
        }
    }

    /// `unlink` under its path pass. The file's mount file lock is held until the delete
    /// is queued (Concurrency model rule 1).
    async fn unlink_at(&self, path: &FsPath) -> Result<Unlinked, Errno> {
        let ino = self.inner.inodes.lock().find(path);
        let known = match ino {
            Some(ino) => {
                let inode = self.lock_inode(ino).await;
                let origin = self.binding(ino).origin_at(path)?;
                Some((inode, origin))
            }
            None => None,
        };
        let group = &self.inner.group_commit;
        match &known {
            Some((_, Origin::LocalFolder)) => return Err(Errno::EISDIR),
            Some((inode, Origin::LocalOnly)) => {
                self.unlink_local_only(path, inode.ino())?;
                return Ok(Unlinked::Done);
            }
            Some((inode, Origin::PendingCreate)) => {
                // Only a queued save of it (or of the server file it replaced) is on its way.
                let ino = Some(inode.ino());
                let queued = group.queue_delete(path, ino, Condition::None, false, self);
                if let Some(wait) = Unlinked::waits(&queued) {
                    return Ok(wait);
                }
                self.leave_queue_after_unlink(inode).await;
                if queued == DeleteQueued::Queued {
                    self.apply_own_change(path, OwnChange::Removed);
                } else {
                    self.inner.inodes.lock().detach(path);
                    self.forget_orphaned_file(inode.ino());
                }
                return Ok(Unlinked::Done);
            }
            Some((inode, Origin::Server)) => {
                self.settle_pending_upload(inode).await?;
                self.fetch_holes_before_orphaning(inode).await;
            }
            None => {}
        }
        let Some(meta) = self.meta_for_unlink(path).await? else {
            return Err(match self.keep_emptied_folder(path) {
                Some(_) => Errno::EISDIR,
                None => Errno::ENOENT,
            });
        };
        if Kind::of(&meta) == Kind::Dir {
            return Err(Errno::EISDIR);
        }
        if let Some(folder) = path.parent() {
            self.check_parent_writable(&folder)?;
        }
        let base = match &known {
            Some((inode, _)) => self.base_etag_for(inode.ino(), meta.etag.as_ref()),
            None => meta.etag.clone(),
        };
        let condition = base.map_or(Condition::None, Condition::IfMatch);
        let ino = known.as_ref().map(|(inode, _)| inode.ino());
        let queued = group.queue_delete(path, ino, condition, true, self);
        if let Some(wait) = Unlinked::waits(&queued) {
            return Ok(wait);
        }
        if let Some((inode, _)) = &known {
            self.leave_queue_after_unlink(inode).await;
        }
        self.apply_own_change(path, OwnChange::Removed);
        Ok(Unlinked::Done)
    }

    /// The file's queued save became its delete (or was dropped with it): its write state
    /// is no longer in the queue, and goes once no handle holds it. Open handles keep their
    /// buffer, never saved again (spec "Writing").
    async fn leave_queue_after_unlink(&self, inode: &InodeGuard) {
        let Some(shared) = self.write_state(inode.ino()) else {
            return;
        };
        let mut state = shared.lock().await;
        state.leave_queue();
        if state.has_handles() || state.in_group_commit() {
            return;
        }
        drop(state);
        self.inner.files.uninstall_write(inode.ino(), &shared);
    }

    /// Spec "Rename": a server move; replacing a file is conditional on the target's base
    /// ETag; a destination that appeared since the mount looked fails with `ESTALE`. A rename
    /// with a local-only side is answered here (spec "Local-only names").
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
        let placement = self.check_create_name(&to_parent, new_name)?;
        let to = to_parent.join(new_name)?;
        if from == to {
            return Ok(());
        }
        if to.is_same_or_descendant_of(&from) {
            return Err(Errno::EINVAL);
        }
        if let Some(renamed) = self
            .rename_local_only(&from, &to, placement, no_replace)
            .await
        {
            return renamed;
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
        if let Some(ino) = target_ino {
            self.fetch_holes_before_orphaning(guard_of(&inodes, ino))
                .await;
        }

        let source = self.resolve_rename_source(&from, known_source).await?;
        let mut request = self.move_request(&from, &to, replace_plan(source.kind(), target)?);
        let change = match source {
            RenameSource::LocalFolder => OwnChange::MovedLocalFolder { to: to.clone() },
            RenameSource::PendingCreate(ino) => {
                self.upload_pending_create(guard_of(&inodes, ino)).await?;
                request.executable = self.executable_for_move(&request).await?;
                self.move_on_server(&request).await?;
                OwnChange::Moved { to: to.clone() }
            }
            RenameSource::Server(_) => {
                request.executable = self.executable_for_move(&request).await?;
                self.move_on_server(&request).await?;
                OwnChange::Moved { to: to.clone() }
            }
        };
        let moved = matches!(change, OwnChange::Moved { .. });
        self.apply_own_change(&from, change);
        // A move is a change of the moved entry: a file shows the server's time of the
        // move, not that of the content this mount saved before; a folder, the move's.
        let moved_ino = {
            let mut inodes = self.inner.inodes.lock();
            inodes.note_change_in(&to, SystemTime::now());
            inodes.find(&to)
        };
        if moved && let Some(ino) = moved_ino {
            self.inner.files.forget_saved_change(ino);
        }
        self.note_change_above(&from);
        self.note_change_above(&to);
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
            // `rename` moves a local-only entry before it gets here.
            Some((_, Origin::LocalOnly)) => Err(Errno::EXDEV),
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
    pub(super) async fn settle_pending_upload(&self, inode: &InodeGuard) -> Result<(), Errno> {
        let Some(state) = self.write_state(inode.ino()) else {
            return Ok(());
        };
        let mut state = state.lock().await;
        if state.pending().is_none() {
            return Ok(());
        }
        self.commit(inode, &mut state).await
    }

    /// Mount spec, "Buffers belong to the inode": the handles on a file this mount is about to
    /// unlink or replace keep reading it, but its holes could no longer be read by path once
    /// the name is gone or names another file. So they are fetched now, under the InodeLock,
    /// when some open handle can read the buffer: an orphan is never saved, so for write-only
    /// handles (a log a daemon appends to) nothing would ever read them. A failure is logged
    /// by the fill and does not stop the unlink or rename: the orphan's handles meet it at
    /// their next read (`ESTALE` once the state is lost).
    async fn fetch_holes_before_orphaning(&self, inode: &InodeGuard) {
        let ino = inode.ino();
        let Some(state) = self.write_state(ino) else {
            return;
        };
        if !self.buffer_has_reader(ino) {
            return;
        }
        let mut state = state.lock().await;
        let len = state.size();
        if let Err(errno) = self.fill_holes(Some(inode), &mut state, 0..len).await {
            tracing::debug!(?errno, ino = ?inode.ino(), "holes not fetched before the name went");
        }
    }

    /// An open handle reads `ino`'s write state: a readable write handle, or a read-only
    /// handle opened while the state existed (Concurrency model rule 3). Found by a scan of
    /// the handle table, so no count has to follow every open and release.
    fn buffer_has_reader(&self, ino: Ino) -> bool {
        self.inner.handles.any(|handle| match handle {
            Handle::Write {
                ino: of, readable, ..
            } => *of == ino && *readable,
            Handle::Read {
                ino: of,
                source: ReadSource::Buffer(_),
                ..
            } => *of == ino,
            Handle::Read { .. } | Handle::Virtual(_) | Handle::LocalOnly { .. } => false,
        })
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
            executable: None,
        }
    }

    /// The flag a rename over a file sends: that of the moved file, as on a local disk. `None`
    /// keeps the replaced file's: for any other move, on a `--no-exec` mount, which shows no
    /// flag for a program to copy, and for a server that does not store it.
    async fn executable_for_move(&self, request: &MoveRequest) -> Result<Option<bool>, Errno> {
        if !request.overwrite || self.inner.config.no_exec {
            return Ok(None);
        }
        Ok(self.existing_meta(&request.from).await?.executable)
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

/// How `unlink_at` ended.
enum Unlinked {
    Done,
    /// The batch in flight carries the file: wait for it and start again.
    InFlight,
    /// A save of the file sent once is queued: send the queue, wait, and start again.
    AfterTheQueue,
}

impl Unlinked {
    /// The wait a delete the queue did not take asks for.
    fn waits(queued: &DeleteQueued) -> Option<Self> {
        match queued {
            DeleteQueued::InFlight => Some(Self::InFlight),
            DeleteQueued::AfterTheQueue => Some(Self::AfterTheQueue),
            DeleteQueued::Queued | DeleteQueued::Dropped | DeleteQueued::Nothing => None,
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
