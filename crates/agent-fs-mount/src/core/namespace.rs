use agent_fs_proto::ids::ETag;
use agent_fs_proto::path::FsPath;
use uuid::Uuid;

use crate::attr::{Entry, Ino, Kind};
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::locks::InodeGuard;
use crate::names::join_errno;

use super::rename_plan::{RenameTarget, ReplacePlan, replace_plan};
use super::virtual_node::refuse_virtual;
use super::{MountCore, OwnChange, RecordOnFailure};

impl MountCore {
    /// Spec "Folders": one `stat` checks the name is free; the folder then exists only in
    /// this mount until a file is created inside it.
    pub async fn mkdir(&self, parent: Ino, name: &str) -> Result<Entry, Errno> {
        self.check_writable_mount()?;
        refuse_virtual(parent, name)?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;
        if self.local_entry(&path).is_some()
            || self.fetch_meta(&path).await?.is_some()
            || self.keep_emptied_folder(&path).is_some()
        {
            return Err(Errno::EEXIST);
        }
        let ino =
            self.inner
                .inodes
                .lock()
                .unwrap()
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
            let inodes = self.inner.inodes.lock().unwrap();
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
            self.inner.inodes.lock().unwrap().remove_local(&path);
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
        let mut inodes = self.inner.inodes.lock().unwrap();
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
        let ino = self.inner.inodes.lock().unwrap().find(&path);
        let inode = match ino {
            Some(ino) => Some(self.lock_inode(ino).await),
            None => None,
        };
        let origin = match ino {
            Some(ino) => Some(self.binding(ino).origin_at(&path)?),
            None => None,
        };
        match origin {
            Some(Origin::LocalFolder) => return Err(Errno::EISDIR),
            Some(Origin::PendingCreate) => {
                self.inner.inodes.lock().unwrap().detach(&path);
                self.forget_orphaned_file(ino.expect("an origin comes from a known inode"));
                return Ok(());
            }
            Some(Origin::Server) | None => {}
        }
        if let Some(inode) = &inode {
            self.settle_pending_upload(inode).await?;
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
        let base = match ino {
            Some(ino) => self.base_etag_for(ino, meta.etag.as_ref()),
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
        let to = to_parent.join(new_name).map_err(join_errno)?;
        if from == to {
            return Ok(());
        }
        if to.is_same_or_descendant_of(&from) {
            return Err(Errno::EINVAL);
        }

        let (source_ino, target_ino) = {
            let inodes = self.inner.inodes.lock().unwrap();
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
        let source_origin = match source_ino {
            Some(ino) => Some(self.binding(ino).origin_at(&from)?),
            None => None,
        };
        for ino in &locked {
            self.settle_pending_upload(guard_of(&inodes, *ino)).await?;
        }
        let target = self.rename_target(&to).await?;
        if no_replace && target != RenameTarget::Free {
            return Err(Errno::EEXIST);
        }

        let (source_origin, source_kind) = self.resolve_rename_source(&from, source_origin).await?;
        let (overwrite, target_if_match) = match replace_plan(source_kind, target)? {
            ReplacePlan::KeepTarget => (false, None),
            ReplacePlan::ReplaceFile { ino, etag } => {
                let base = match ino {
                    Some(ino) => self.base_etag_for(ino, etag.as_ref()),
                    None => etag,
                };
                (true, base)
            }
        };

        if source_origin == Some(Origin::PendingCreate) {
            let source = source_ino.expect("an origin comes from a known inode");
            self.upload_pending_create(guard_of(&inodes, source))
                .await?;
        }
        if source_origin != Some(Origin::LocalFolder) {
            self.move_on_server(&from, &to, overwrite, target_if_match)
                .await?;
        }
        let change = if source_origin == Some(Origin::LocalFolder) {
            OwnChange::MovedLocalFolder { to }
        } else {
            OwnChange::Moved { to }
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
        origin: Option<Origin>,
    ) -> Result<(Option<Origin>, Kind), Errno> {
        match origin {
            Some(Origin::LocalFolder) => Ok((origin, Kind::Dir)),
            Some(Origin::PendingCreate) => Ok((origin, Kind::File)),
            Some(Origin::Server) | None => match self.fetch_meta(from).await? {
                Some(source) => Ok((origin, Kind::of(&source))),
                None => {
                    self.keep_emptied_folder(from).ok_or(Errno::ENOENT)?;
                    Ok((Some(Origin::LocalFolder), Kind::Dir))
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

    async fn move_on_server(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
        target_if_match: Option<ETag>,
    ) -> Result<(), Errno> {
        let result = self
            .inner
            .remote
            .move_path(from, to, overwrite, target_if_match, Uuid::new_v4())
            .await;
        let Err(error) = result else {
            return Ok(());
        };
        let errno = match errno_for(&error, Op::Move) {
            // The destination appeared after the mount looked (spec "Rename").
            Errno::EEXIST if !overwrite => Errno::ESTALE,
            errno => errno,
        };
        Err(self.log_failure(Op::Move, to, errno, &format!("from {from}: {error}")))
    }

    /// Files with a write state at or below `folder`, other than `folder` itself.
    fn writers_below(&self, folder: &FsPath) -> Vec<Ino> {
        let writers = self.inner.files.written_files();
        let inodes = self.inner.inodes.lock().unwrap();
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
                ino: self.inner.inodes.lock().unwrap().find(to),
                etag: meta.etag,
            }
        })
    }

    fn local_target(&self, to: &FsPath, kind: Kind) -> RenameTarget {
        match kind {
            Kind::Dir => RenameTarget::LocalFolder {
                empty: !self.inner.inodes.lock().unwrap().has_local_descendants(to),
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
