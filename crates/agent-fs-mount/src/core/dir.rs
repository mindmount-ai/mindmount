use std::time::SystemTime;

use agent_fs_proto::path::FsPath;

use crate::attr::{
    Attr, DirItem, ERRORS_FILE_INO, Ino, Kind, ROOT_INO, STATUS_DIR_INO, STATUS_FILE_INO,
};
use crate::errno::{Errno, Op, errno_for, is_not_found};
use crate::inodes::Origin;
use crate::names::{STATUS_DIR_NAME, join_errno};

use super::MountCore;
use super::lookup::{ERRORS_FILE_NAME, STATUS_FILE_NAME};

impl MountCore {
    /// Lists the folder now (spec: each `opendir` re-lists) and keeps the result for
    /// `readdir`/`readdirplus`, which page through it by offset.
    pub async fn opendir(&self, ino: Ino) -> Result<u64, Errno> {
        let mut entries = if ino == STATUS_DIR_INO {
            vec![
                (
                    ERRORS_FILE_NAME.to_owned(),
                    self.virtual_entry(ERRORS_FILE_INO).attr,
                ),
                (
                    STATUS_FILE_NAME.to_owned(),
                    self.virtual_entry(STATUS_FILE_INO).attr,
                ),
            ]
        } else {
            self.folder_entries(ino).await?
        };
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        let dot = Attr::new(ino, Kind::Dir, 0, SystemTime::now(), true, self.owner());
        let dotdot = Attr {
            ino: self.parent_ino(ino),
            ..dot
        };
        let items = [(".".to_owned(), dot), ("..".to_owned(), dotdot)]
            .into_iter()
            .chain(entries)
            .enumerate()
            .map(|(index, (name, attr))| DirItem {
                offset: index as u64 + 1,
                name,
                attr,
            })
            .collect();
        let fh = self.new_fh();
        self.inner.dirs.lock().unwrap().insert(fh, items);
        Ok(fh)
    }

    pub fn readdir(&self, fh: u64, offset: u64) -> Result<Vec<DirItem>, Errno> {
        let dirs = self.inner.dirs.lock().unwrap();
        let items = dirs.get(&fh).ok_or(Errno::EBADF)?;
        Ok(items.iter().skip(offset as usize).cloned().collect())
    }

    pub fn releasedir(&self, fh: u64) {
        self.inner.dirs.lock().unwrap().remove(&fh);
    }

    async fn folder_entries(&self, ino: Ino) -> Result<Vec<(String, Attr)>, Errno> {
        let path = self.path_of(ino)?;
        let local_only = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .get(ino)
            .map(|inode| inode.origin)
            == Some(Origin::LocalFolder);
        let mut entries = if local_only {
            Vec::new()
        } else {
            self.list_server_folder(&path).await?
        };
        if ino == ROOT_INO {
            entries.retain(|(name, _)| name != STATUS_DIR_NAME);
        }
        self.merge_local_children(&path, &mut entries);
        Ok(entries)
    }

    /// Every entry of a server folder, page by page, recording metadata (READDIRPLUS).
    pub(crate) async fn list_server_folder(
        &self,
        path: &FsPath,
    ) -> Result<Vec<(String, Attr)>, Errno> {
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = match self.inner.remote.list_page(path, cursor.as_deref()).await {
                Ok(page) => page,
                // A folder removed remotely lists as empty instead of failing `ls`.
                Err(error) if is_not_found(&error) => return Ok(entries),
                Err(error) => {
                    return Err(self.log_failure(
                        "list",
                        path,
                        errno_for(&error, Op::List),
                        &error.to_string(),
                    ));
                }
            };
            for meta in page.entries {
                let child = path.join(&meta.name).map_err(join_errno)?;
                entries.push((meta.name.clone(), self.record_meta(&child, meta)));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn merge_local_children(&self, path: &FsPath, entries: &mut Vec<(String, Attr)>) {
        let locals = self.inner.inodes.lock().unwrap().local_children(path);
        for ino in locals {
            let Ok(child) = self.path_of(ino) else {
                continue;
            };
            if entries.iter().any(|(name, _)| name == child.name()) {
                continue;
            }
            if let Some(entry) = self.local_entry(&child) {
                entries.push((child.name().to_owned(), entry.attr));
            }
        }
    }

    fn parent_ino(&self, ino: Ino) -> Ino {
        if ino == ROOT_INO || ino == STATUS_DIR_INO {
            return ROOT_INO;
        }
        let inodes = self.inner.inodes.lock().unwrap();
        inodes
            .get(ino)
            .and_then(|inode| inode.path.parent())
            .and_then(|parent| inodes.find(&parent))
            .unwrap_or(ROOT_INO)
    }
}
