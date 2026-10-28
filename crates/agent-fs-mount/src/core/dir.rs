use std::time::Instant;

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

use crate::attr::{Attr, DirItem, Ino, Kind, ROOT_INO};
use crate::errno::{Errno, Op, is_not_found};
use crate::inodes::Origin;
use crate::names::{STATUS_DIR_NAME, join_errno};
use crate::remote::Fresh;

use super::{MountCore, RecordOnFailure, VirtualNode};

impl MountCore {
    /// Lists the folder now (spec: each `opendir` re-lists) and keeps the result for
    /// `readdir`/`readdirplus`, which page through it by offset.
    pub async fn opendir(&self, ino: Ino) -> Result<u64, Errno> {
        let mut entries = if VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
            VirtualNode::STATUS_DIR_FILES
                .into_iter()
                .map(|node| (node.name().to_owned(), self.virtual_entry(node).attr))
                .collect()
        } else {
            self.folder_entries(ino).await?
        };
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        let dot = self.local_attr(ino, Kind::Dir, 0);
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

    /// Every item from `offset` on (tests and small listings; the adapter pages with
    /// `readdir_each`).
    pub fn readdir(&self, fh: u64, offset: u64) -> Result<Vec<DirItem>, Errno> {
        let mut items = Vec::new();
        self.readdir_each(fh, offset, |item| {
            items.push(item.clone());
            false
        })?;
        Ok(items)
    }

    /// Hands the items from `offset` on to `add` until it answers `true` (the kernel's
    /// reply buffer is full), so one call copies only what fits in one reply.
    pub fn readdir_each(
        &self,
        fh: u64,
        offset: u64,
        mut add: impl FnMut(&DirItem) -> bool,
    ) -> Result<(), Errno> {
        let dirs = self.inner.dirs.lock().unwrap();
        let items = dirs.get(&fh).ok_or(Errno::EBADF)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for item in items.iter().skip(start) {
            if add(item) {
                break;
            }
        }
        Ok(())
    }

    pub fn releasedir(&self, fh: u64) {
        self.inner.dirs.lock().unwrap().remove(&fh);
    }

    async fn folder_entries(&self, ino: Ino) -> Result<Vec<(String, Attr)>, Errno> {
        let (path, kind, origin) = {
            let inodes = self.inner.inodes.lock().unwrap();
            let inode = inodes.get(ino).ok_or(Errno::ENOENT)?;
            (inode.path.clone(), inode.kind, inode.origin)
        };
        if kind != Kind::Dir {
            return Err(Errno::ENOTDIR);
        }
        let local_only = origin == Origin::LocalFolder;
        let mut entries = if local_only {
            Vec::new()
        } else {
            self.prefetch_for_walk(&path).await;
            self.list_server_folder(&path).await?
        };
        if self.lists_anything_on_server(&path, &entries) {
            // The folder, and so every folder above it, holds something on the server now:
            // should another client empty them later, they vanish (spec "Folders").
            self.inner
                .inodes
                .lock()
                .unwrap()
                .forget_emptied_up_to(&path);
        }
        self.keep_emptied_children(&path, &entries);
        self.adopt_local_folders_on_server(&path, &entries);
        self.merge_local_children(&path, &mut entries);
        Ok(entries)
    }

    /// Every entry of a server folder, page by page, recording metadata (READDIRPLUS).
    pub(crate) async fn list_server_folder(
        &self,
        path: &FsPath,
    ) -> Result<Vec<(String, Attr)>, Errno> {
        if let Some(snapshot) = self.inner.prefetcher.fresh_snapshot(path)
            && let Some(children) = snapshot.children(path)
        {
            return self.entries_from_snapshot(path, children, snapshot.taken());
        }
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let sent_at = Instant::now();
            let page = match self.inner.remote.list_page(path, cursor.as_deref()).await {
                Ok(page) => page,
                // A folder removed remotely lists as empty instead of failing `ls`.
                Err(error) if is_not_found(&error) => return Ok(entries),
                Err(error) => {
                    return Err(self.remote_failure(Op::List, path, &error, RecordOnFailure::Keep));
                }
            };
            let next_cursor = page.next_cursor.clone();
            for meta in page.map(|page| page.entries) {
                if self.is_status_folder(path, &meta.name) {
                    continue;
                }
                let child = path.join(&meta.name).map_err(join_errno)?;
                entries.push((meta.name.clone(), self.record_meta(&child, meta, sent_at)));
            }
            match next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn entries_from_snapshot(
        &self,
        path: &FsPath,
        children: &[Fresh<EntryMeta>],
        taken: Instant,
    ) -> Result<Vec<(String, Attr)>, Errno> {
        let mut entries = Vec::with_capacity(children.len());
        for meta in children.iter().cloned() {
            if self.is_status_folder(path, &meta.name) {
                continue;
            }
            let child = path.join(&meta.name).map_err(join_errno)?;
            entries.push((meta.name.clone(), self.record_meta(&child, meta, taken)));
        }
        Ok(entries)
    }

    fn is_status_folder(&self, folder: &FsPath, name: &str) -> bool {
        folder == &self.inner.config.root && name == STATUS_DIR_NAME
    }

    /// A listing is complete: a folder this mount emptied that is missing from it has
    /// vanished and is kept as a local folder (spec "Folders"); one listed with a record
    /// stored is on the server, so its note goes. A listed one without a record was answered
    /// before this mount's own change, which may have emptied it since: the note stays.
    fn keep_emptied_children(&self, folder: &FsPath, entries: &[(String, Attr)]) {
        let noted = self.inner.inodes.lock().unwrap().emptied_children(folder);
        for child in noted {
            if !entries.iter().any(|(name, _)| name == child.name()) {
                self.keep_emptied_folder(&child);
                continue;
            }
            if self.has_record(&child) {
                self.inner
                    .inodes
                    .lock()
                    .unwrap()
                    .forget_emptied_up_to(&child);
            }
        }
    }

    /// A listed entry whose record was stored was answered after this mount's own changes
    /// (an outdated answer is not stored), so it is on the server now.
    fn has_record(&self, path: &FsPath) -> bool {
        self.inner.meta.lock().unwrap().latest(path).is_some()
    }

    fn lists_anything_on_server(&self, folder: &FsPath, entries: &[(String, Attr)]) -> bool {
        entries
            .iter()
            .any(|(name, _)| folder.join(name).is_ok_and(|child| self.has_record(&child)))
    }

    /// A local folder the listing shows as a server folder (another client wrote inside it)
    /// is listed from the server from now on, so their files show up.
    fn adopt_local_folders_on_server(&self, folder: &FsPath, entries: &[(String, Attr)]) {
        let locals = self.inner.inodes.lock().unwrap().local_children(folder);
        for ino in locals {
            let Ok(child) = self.path_of(ino) else {
                continue;
            };
            let listed_as_folder = entries
                .iter()
                .any(|(name, attr)| name == child.name() && attr.kind == Kind::Dir);
            if listed_as_folder && self.has_record(&child) {
                self.inner
                    .inodes
                    .lock()
                    .unwrap()
                    .mark_folder_on_server(&child);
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
        if ino == ROOT_INO || VirtualNode::from_ino(ino) == Some(VirtualNode::StatusDir) {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agent_fs_testkit::TestServer;

    use crate::config::MountConfig;
    use crate::notify::RecordingNotifier;

    use super::*;

    struct Fixture {
        server: TestServer,
        core: MountCore,
        _cache: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let server = TestServer::spawn().await;
        let cache = tempfile::tempdir().unwrap();
        let config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        let core = MountCore::new(
            config,
            server.client(),
            Arc::new(RecordingNotifier::default()),
        )
        .unwrap();
        Fixture {
            server,
            core,
            _cache: cache,
        }
    }

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn add_local(core: &MountCore, path: &str, kind: Kind, origin: Origin) -> Ino {
        core.inner
            .inodes
            .lock()
            .unwrap()
            .add_local(&p(path), kind, origin)
    }

    async fn listed(core: &MountCore, ino: Ino) -> Vec<DirItem> {
        let fh = core.opendir(ino).await.unwrap();
        core.readdir(fh, 0).unwrap()
    }

    async fn folder_ino(f: &Fixture, path: &str) -> Ino {
        let meta = f.core.fetch_meta(&p(path)).await.unwrap().unwrap();
        f.core.attr_of(&p(path), &meta).ino
    }

    #[tokio::test]
    async fn local_names_sort_in_among_server_names() {
        let f = fixture().await;
        f.server.client().put(&p("/d/a"), "x", None).await.unwrap();
        f.server.client().put(&p("/d/c"), "x", None).await.unwrap();
        let d = folder_ino(&f, "/d").await;
        add_local(&f.core, "/d/b", Kind::File, Origin::PendingCreate);
        let names: Vec<String> = listed(&f.core, d)
            .await
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, [".", "..", "a", "b", "c"]);
    }

    #[tokio::test]
    async fn a_server_name_wins_over_a_local_entry_of_the_same_name() {
        let f = fixture().await;
        f.server
            .client()
            .put(&p("/d/a"), "xyz", None)
            .await
            .unwrap();
        let d = folder_ino(&f, "/d").await;
        add_local(&f.core, "/d/a", Kind::File, Origin::PendingCreate);
        let items = listed(&f.core, d).await;
        let a: Vec<&DirItem> = items.iter().filter(|i| i.name == "a").collect();
        assert_eq!(a.len(), 1);
        assert_eq!(
            a[0].attr.size, 3,
            "the server's record, not the empty local one"
        );
    }

    #[tokio::test]
    async fn a_local_folder_lists_only_local_children_without_asking_the_server() {
        let f = fixture().await;
        let folder = add_local(&f.core, "/new", Kind::Dir, Origin::LocalFolder);
        add_local(&f.core, "/new/file", Kind::File, Origin::PendingCreate);
        add_local(&f.core, "/new/sub", Kind::Dir, Origin::LocalFolder);
        let before = f.core.request_counts();
        let items = listed(&f.core, folder).await;
        let seen: Vec<(&str, Kind)> = items
            .iter()
            .map(|i| (i.name.as_str(), i.attr.kind))
            .collect();
        assert_eq!(
            seen,
            [
                (".", Kind::Dir),
                ("..", Kind::Dir),
                ("file", Kind::File),
                ("sub", Kind::Dir)
            ]
        );
        assert_eq!(f.core.request_counts().since(&before).total(), 0);
    }

    #[tokio::test]
    async fn the_hidden_status_folder_gets_no_inode() {
        let f = fixture().await;
        f.server
            .client()
            .put(&p("/.agent-fs/real.txt"), "x", None)
            .await
            .unwrap();
        listed(&f.core, ROOT_INO).await;
        assert_eq!(
            f.core.inner.inodes.lock().unwrap().find(&p("/.agent-fs")),
            None
        );
    }

    #[tokio::test]
    async fn readdir_each_stops_when_the_reply_is_full() {
        let f = fixture().await;
        for name in ["a", "b", "c"] {
            f.server
                .client()
                .put(&p(&format!("/d/{name}")), "x", None)
                .await
                .unwrap();
        }
        let fh = f.core.opendir(folder_ino(&f, "/d").await).await.unwrap();
        let mut seen = Vec::new();
        f.core
            .readdir_each(fh, 1, |item| {
                seen.push(item.name.clone());
                seen.len() == 2
            })
            .unwrap();
        assert_eq!(seen, ["..", "a"]);
        assert_eq!(
            f.core.readdir_each(fh + 1, 0, |_| false).unwrap_err(),
            Errno::EBADF
        );
    }

    #[tokio::test]
    async fn opendir_on_a_file_is_not_a_directory() {
        let f = fixture().await;
        f.server.client().put(&p("/f"), "x", None).await.unwrap();
        let file = folder_ino(&f, "/f").await;
        let before = f.core.request_counts();
        assert_eq!(f.core.opendir(file).await.unwrap_err(), Errno::ENOTDIR);
        assert_eq!(f.core.request_counts().since(&before).total(), 0);
    }
}
