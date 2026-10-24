use std::time::SystemTime;

use agent_fs_proto::path::FsPath;
use uuid::Uuid;

use crate::attr::{Attr, Entry, Ino, Kind, ROOT_INO, STATUS_DIR_INO};
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::names::{STATUS_DIR_NAME, join_errno};

use super::MountCore;

/// What `rename` found at the destination.
enum Target {
    Free,
    File {
        ino: Option<Ino>,
        etag: Option<String>,
    },
    Folder,
    /// A new file that exists only in this mount (not uploaded yet). The server has nothing
    /// at that name as far as this mount knows, so the move must not overwrite one.
    LocalFile,
    /// A folder that exists only in this mount; `rename` may replace it while it is empty.
    LocalFolder {
        empty: bool,
    },
}

impl MountCore {
    /// Spec "Folders": one `stat` checks the name is free; the folder then exists only in
    /// this mount until a file is created inside it.
    pub async fn mkdir(&self, parent: Ino, name: &str) -> Result<Entry, Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;
        if self.local_entry(&path).is_some() || self.fetch_meta(&path).await?.is_some() {
            return Err(Errno::EEXIST);
        }
        let ino =
            self.inner
                .inodes
                .lock()
                .unwrap()
                .add_local(&path, Kind::Dir, Origin::LocalFolder);
        Ok(self.entry(Attr::new(
            ino,
            Kind::Dir,
            0,
            SystemTime::now(),
            true,
            self.owner(),
        )))
    }

    /// Spec "Folders": a local empty folder is forgotten; a server folder with files is
    /// `ENOTEMPTY`; an anchor is managed through the API (`EPERM`).
    pub async fn rmdir(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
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
        let meta = match self.fetch_meta(&path).await? {
            Some(meta) => meta,
            // The last file below an implicit folder was just deleted (`rm -r`).
            None if known => {
                self.inner.inodes.lock().unwrap().detach(&path);
                return Ok(());
            }
            None => return Err(Errno::ENOENT),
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
                self.log_failure(
                    "rmdir",
                    &path,
                    errno_for(&error, Op::List),
                    &error.to_string(),
                )
            })?;
        if page.entries.is_empty() {
            Err(Errno::EPERM)
        } else {
            Err(Errno::ENOTEMPTY)
        }
    }

    /// Spec "Folders": a `DELETE` with `If-Match` of the base ETag. Concurrency model rule 1:
    /// an upload of this file finishes first, so a new file is either still local (forgotten
    /// here) or on the server (deleted there) — never left behind.
    pub async fn unlink(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
        let path = self.child_path(parent, name)?;
        let ino = self.inner.inodes.lock().unwrap().find(&path);
        let _inode = match ino {
            Some(ino) => Some(self.lock_inode(ino).await),
            None => None,
        };
        let origin = match ino {
            Some(ino) => Some(self.attached_origin(ino, &path)?),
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
        if let Some(ino) = ino {
            self.settle_pending_upload(ino).await?;
        }
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
        if Kind::of(&meta) == Kind::Dir {
            return Err(Errno::EISDIR);
        }
        let base = match ino {
            Some(ino) => self.base_etag_for(ino, meta.etag.as_deref()),
            None => meta.etag.clone(),
        };
        self.inner
            .remote
            .delete(&path, base, Uuid::new_v4())
            .await
            .map_err(|error| {
                let errno = errno_for(&error, Op::Delete);
                self.log_failure("unlink", &path, errno, &error.to_string())
            })?;
        let removed = self.inner.inodes.lock().unwrap().detach(&path);
        if let Some(removed) = removed {
            self.forget_orphaned_file(removed);
        }
        self.inner.meta.lock().unwrap().own_change(&path, false);
        self.invalidate_ancestors(&path);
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
        self.refuse_virtual(parent, name)?;
        self.refuse_virtual(new_parent, new_name)?;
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
        let _inodes = self.lock_inodes(&locked).await;
        let source_origin = match source_ino {
            Some(ino) => Some(self.attached_origin(ino, &from)?),
            None => None,
        };
        for ino in &locked {
            self.settle_pending_upload(*ino).await?;
        }
        let target = self.rename_target(&to).await?;
        if no_replace && !matches!(target, Target::Free) {
            return Err(Errno::EEXIST);
        }

        let source_is_dir = match source_origin {
            Some(Origin::LocalFolder) => true,
            Some(Origin::PendingCreate) => false,
            Some(Origin::Server) | None => {
                let source = self.fetch_meta(&from).await?.ok_or(Errno::ENOENT)?;
                Kind::of(&source) == Kind::Dir
            }
        };
        let (overwrite, target_if_match) = match target {
            Target::Free => (false, None),
            Target::LocalFolder { .. } if !source_is_dir => return Err(Errno::EISDIR),
            Target::LocalFolder { empty: false } => return Err(Errno::ENOTEMPTY),
            Target::LocalFolder { empty: true } => (false, None),
            Target::Folder if source_is_dir => return Err(Errno::ENOTEMPTY),
            Target::Folder => return Err(Errno::EISDIR),
            Target::File { .. } | Target::LocalFile if source_is_dir => {
                return Err(Errno::ENOTDIR);
            }
            // The local file is orphaned by the inode rename below; if another mount created
            // the name meanwhile, the move fails and the rename is `ESTALE`.
            Target::LocalFile => (false, None),
            Target::File { ino, etag } => {
                let base = match ino {
                    Some(ino) => self.base_etag_for(ino, etag.as_deref()),
                    None => etag,
                };
                (true, base)
            }
        };

        match source_origin {
            Some(Origin::LocalFolder) => {}
            Some(Origin::PendingCreate) => {
                self.upload_pending_create(source_ino).await?;
                self.move_on_server(&from, &to, overwrite, target_if_match)
                    .await?;
            }
            Some(Origin::Server) | None => {
                self.move_on_server(&from, &to, overwrite, target_if_match)
                    .await?;
            }
        }
        let replaced = {
            let mut inodes = self.inner.inodes.lock().unwrap();
            if source_origin != Some(Origin::LocalFolder) {
                // The server now has `to`, so a folder made by `mkdir` above it exists there
                // too and must be listed from the server (else the moved entry is hidden).
                inodes.mark_on_server(&to);
            }
            inodes.rename(&from, &to)
        };
        if let Some(replaced) = replaced {
            self.forget_orphaned_file(replaced);
        }
        {
            let mut meta = self.inner.meta.lock().unwrap();
            meta.own_change(&from, true);
            meta.own_change(&to, true);
        }
        self.invalidate_ancestors(&from);
        self.invalidate_ancestors(&to);
        Ok(())
    }

    /// An upload whose response was lost (Concurrency model rule 4) is settled before the
    /// file's name changes: its retry is matched to the request's path, so after a move or
    /// delete it would no longer replay and would fail as a false `ESTALE`. The caller holds
    /// the file's InodeLock, as `commit` requires.
    async fn settle_pending_upload(&self, ino: Ino) -> Result<(), Errno> {
        let Some(state) = self.write_state(ino) else {
            return Ok(());
        };
        let mut state = state.lock().await;
        if state.pending.is_none() {
            return Ok(());
        }
        self.commit(&mut state).await
    }

    /// A file not uploaded yet (an editor's temp file) is uploaded before it is moved. The
    /// caller (`rename`) holds its InodeLock, as `commit` requires.
    async fn upload_pending_create(&self, ino: Option<Ino>) -> Result<(), Errno> {
        let state = ino
            .and_then(|ino| self.write_state(ino))
            .ok_or(Errno::ENOENT)?;
        self.commit(&mut *state.lock().await).await
    }

    async fn move_on_server(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
        target_if_match: Option<String>,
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
        Err(self.log_failure("rename", to, errno, &format!("from {from}: {error}")))
    }

    /// Files with a write state at or below `folder`, other than `folder` itself.
    fn writers_below(&self, folder: &FsPath) -> Vec<Ino> {
        let writers: Vec<Ino> = self
            .inner
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, file)| file.write.is_some())
            .map(|(ino, _)| *ino)
            .collect();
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

    /// The origin of `ino`, once its InodeLock is held: `ENOENT` if a rename or unlink that
    /// held the lock first took it away from `path`.
    fn attached_origin(&self, ino: Ino, path: &FsPath) -> Result<Origin, Errno> {
        let inodes = self.inner.inodes.lock().unwrap();
        match inodes.get(ino) {
            Some(inode) if !inode.orphaned && inode.path == *path => Ok(inode.origin),
            _ => Err(Errno::ENOENT),
        }
    }

    async fn rename_target(&self, to: &FsPath) -> Result<Target, Errno> {
        if let Some(entry) = self.local_entry(to) {
            return Ok(match entry.attr.kind {
                Kind::Dir => Target::LocalFolder {
                    empty: !self.inner.inodes.lock().unwrap().has_local_descendants(to),
                },
                _ => Target::LocalFile,
            });
        }
        Ok(match self.fetch_meta(to).await? {
            None => Target::Free,
            Some(meta) if Kind::of(&meta) == Kind::Dir => Target::Folder,
            Some(meta) => Target::File {
                ino: self.inner.inodes.lock().unwrap().find(to),
                etag: meta.etag,
            },
        })
    }

    /// The status folder is read-only and its name is reserved at the root.
    pub(crate) fn refuse_virtual(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        match (parent, name) {
            (STATUS_DIR_INO, _) => Err(Errno::EROFS),
            (ROOT_INO, STATUS_DIR_NAME) => Err(Errno::EPERM),
            _ => Ok(()),
        }
    }
}
