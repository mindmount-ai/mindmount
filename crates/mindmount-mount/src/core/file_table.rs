//! Per-file facts the mount remembers between opens: the version it served, the version the
//! kernel may hold, the cached whole version, and the file's write state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use mindmount_proto::ids::ETag;

use crate::attr::Ino;
use crate::buffer::{WriteFacts, WriteState};
use crate::content::ContentKey;

/// A whole version in the content cache, with its ETag (for If-None-Match).
#[derive(Clone)]
pub(crate) struct CachedWhole {
    pub key: ContentKey,
    pub etag: ETag,
}

/// A file's write state, with the facts that are read without its lock.
#[derive(Clone)]
pub(crate) struct InstalledWrite {
    pub state: Arc<tokio::sync::Mutex<WriteState>>,
    pub facts: Arc<WriteFacts>,
}

/// What the kernel may hold for a file, compared with the version just served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KernelCopy {
    /// No version was served before: the kernel holds nothing of this file from this mount.
    Unknown,
    /// The version just served: its pages and size are still good.
    Current,
    /// Another version: its attributes and pages are outdated.
    Outdated,
}

/// A version this mount saved, and when its content changed here.
struct SavedChange {
    etag: ETag,
    changed_at: SystemTime,
}

#[derive(Default)]
struct FileState {
    /// ETag of the content this mount last served for the file: the base of a later save.
    served_etag: Option<ETag>,
    /// The whole version whose pages and size the kernel may hold for this inode.
    kernel_version: Option<ContentKey>,
    /// The whole version cached on disk for this inode.
    cached: Option<CachedWhole>,
    /// The version this mount's own save produced, with the time of the change it saved.
    saved_change: Option<SavedChange>,
    /// This mount's pending changes to the file, shared by every write handle on it
    /// (Concurrency model rules 1 and 3).
    write: Option<InstalledWrite>,
}

/// Per-file facts by inode, behind one lock that is never held while another is taken.
#[derive(Default)]
pub(crate) struct FileTable {
    files: Mutex<HashMap<Ino, FileState>>,
}

impl FileTable {
    /// Records that the program was served version `key` with `etag` (the base of a later
    /// save), and says whether the kernel's copy is still that version.
    pub fn note_served(&self, ino: Ino, key: ContentKey, etag: &ETag) -> KernelCopy {
        let version = ContentKey::whole(key.node_id, key.version);
        let previous = {
            let mut files = self.files.lock().unwrap();
            let file = files.entry(ino).or_default();
            file.served_etag = Some(etag.clone());
            file.kernel_version.replace(version)
        };
        match previous {
            None => KernelCopy::Unknown,
            Some(previous) if previous == version => KernelCopy::Current,
            Some(_) => KernelCopy::Outdated,
        }
    }

    /// A save based on `etag` is the next one: the content this mount shows is that version.
    pub fn set_served_etag(&self, ino: Ino, etag: Option<ETag>) {
        self.files
            .lock()
            .unwrap()
            .entry(ino)
            .or_default()
            .served_etag = etag;
    }

    /// This mount just saved version `version` (with `etag`) from the kernel's own pages, so
    /// they already hold it.
    pub fn note_saved_from_kernel(
        &self,
        ino: Ino,
        etag: Option<ETag>,
        version: Option<ContentKey>,
    ) {
        let mut files = self.files.lock().unwrap();
        let file = files.entry(ino).or_default();
        file.served_etag = etag;
        file.kernel_version = version;
    }

    /// This mount's save produced version `etag` from a change made at `changed_at`.
    pub fn remember_saved_change(&self, ino: Ino, etag: ETag, changed_at: SystemTime) {
        self.files
            .lock()
            .unwrap()
            .entry(ino)
            .or_default()
            .saved_change = Some(SavedChange { etag, changed_at });
    }

    /// When the content of version `etag` changed, if this mount's own save produced it.
    pub fn saved_change_at(&self, ino: Ino, etag: Option<&ETag>) -> Option<SystemTime> {
        let files = self.files.lock().unwrap();
        let saved = files.get(&ino)?.saved_change.as_ref()?;
        (Some(&saved.etag) == etag).then_some(saved.changed_at)
    }

    /// The ETag of the content this mount last served for the file.
    pub fn base_etag(&self, ino: Ino) -> Option<ETag> {
        self.files
            .lock()
            .unwrap()
            .get(&ino)
            .and_then(|file| file.served_etag.clone())
    }

    /// Remembers `key` (with its ETag) as the whole version last cached for the file.
    pub fn set_cached(&self, ino: Ino, key: ContentKey, etag: ETag) {
        self.files.lock().unwrap().entry(ino).or_default().cached = Some(CachedWhole { key, etag });
    }

    /// The whole version last cached for the file (the content cache may have evicted it).
    pub fn cached(&self, ino: Ino) -> Option<CachedWhole> {
        self.files.lock().unwrap().get(&ino)?.cached.clone()
    }

    /// Makes `write` the file's write state, replacing any earlier one.
    pub fn install_write(&self, ino: Ino, write: InstalledWrite) {
        self.files.lock().unwrap().entry(ino).or_default().write = Some(write);
    }

    /// The file's write state, unless its last save was rejected.
    pub fn live_write(&self, ino: Ino) -> Option<InstalledWrite> {
        let files = self.files.lock().unwrap();
        let write = files.get(&ino)?.write.as_ref()?;
        (!write.facts.is_lost()).then(|| write.clone())
    }

    /// Every write state whose last save was not rejected.
    pub fn live_writes(&self) -> Vec<(Ino, InstalledWrite)> {
        self.files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(ino, file)| Some((*ino, file.write.clone()?)))
            .filter(|(_, write)| !write.facts.is_lost())
            .collect()
    }

    /// Files with a write state, a rejected one included.
    pub fn written_files(&self) -> Vec<Ino> {
        self.files
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, file)| file.write.is_some())
            .map(|(ino, _)| *ino)
            .collect()
    }

    /// Drops the file's write state if it is still `state` (a newer one belongs to other
    /// handles); returns whether it was.
    pub fn uninstall_write(&self, ino: Ino, state: &Arc<tokio::sync::Mutex<WriteState>>) -> bool {
        let mut files = self.files.lock().unwrap();
        let Some(file) = files.get_mut(&ino) else {
            return false;
        };
        let installed = file
            .write
            .as_ref()
            .is_some_and(|write| Arc::ptr_eq(&write.state, state));
        if installed {
            file.write = None;
        }
        installed
    }

    /// Forgets the file, unless a write state still needs its facts.
    pub fn forget_unless_written(&self, ino: Ino) {
        let mut files = self.files.lock().unwrap();
        if files.get(&ino).is_some_and(|file| file.write.is_none()) {
            files.remove(&ino);
        }
    }

    /// Whether any facts are kept for the file.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn tracks(&self, ino: Ino) -> bool {
        self.files.lock().unwrap().contains_key(&ino)
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::ids::{NodeId, Version};
    use uuid::Uuid;

    use crate::buffer::WriteBuffer;

    use super::*;

    const INO: Ino = Ino(7);

    fn key(version: Version) -> ContentKey {
        ContentKey::whole(NodeId::new(Uuid::nil()), version)
    }

    fn installed(dir: &tempfile::TempDir) -> InstalledWrite {
        let state = WriteState::on_server(INO, WriteBuffer::new(dir.path()).unwrap(), None);
        InstalledWrite {
            facts: state.facts(),
            state: Arc::new(tokio::sync::Mutex::new(state)),
        }
    }

    #[test]
    fn the_first_version_served_finds_no_kernel_copy() {
        let table = FileTable::default();
        assert_eq!(
            table.note_served(INO, key(Version::new(1)), &ETag::from("e1")),
            KernelCopy::Unknown
        );
    }

    #[test]
    fn serving_the_same_version_again_keeps_the_kernel_copy() {
        let table = FileTable::default();
        table.note_served(INO, key(Version::new(1)), &ETag::from("e1"));
        let chunk = ContentKey::chunk(NodeId::new(Uuid::nil()), Version::new(1), 3);
        assert_eq!(
            table.note_served(INO, chunk, &ETag::from("e1")),
            KernelCopy::Current
        );
    }

    #[test]
    fn serving_another_version_outdates_the_kernel_copy() {
        let table = FileTable::default();
        table.note_served(INO, key(Version::new(1)), &ETag::from("e1"));
        assert_eq!(
            table.note_served(INO, key(Version::new(2)), &ETag::from("e2")),
            KernelCopy::Outdated
        );
    }

    #[test]
    fn the_base_etag_is_the_last_one_served() {
        let table = FileTable::default();
        assert_eq!(table.base_etag(INO), None);
        table.note_served(INO, key(Version::new(1)), &ETag::from("e1"));
        assert_eq!(table.base_etag(INO), Some(ETag::from("e1")));
        table.set_served_etag(INO, Some(ETag::from("e2")));
        assert_eq!(table.base_etag(INO), Some(ETag::from("e2")));
    }

    #[test]
    fn a_save_from_the_kernels_pages_makes_them_current() {
        let table = FileTable::default();
        table.note_served(INO, key(Version::new(1)), &ETag::from("e1"));
        table.note_saved_from_kernel(INO, Some(ETag::from("e2")), Some(key(Version::new(2))));
        assert_eq!(table.base_etag(INO), Some(ETag::from("e2")));
        assert_eq!(
            table.note_served(INO, key(Version::new(2)), &ETag::from("e2")),
            KernelCopy::Current
        );
    }

    #[test]
    fn set_cached_remembers_the_cached_whole_version() {
        let table = FileTable::default();
        assert!(table.cached(INO).is_none());
        table.set_cached(INO, key(Version::new(3)), ETag::from("e3"));
        let cached = table.cached(INO).expect("cached");
        assert_eq!(
            (cached.key, cached.etag.as_str()),
            (key(Version::new(3)), "e3")
        );
    }

    #[test]
    fn a_lost_write_is_not_live() {
        let dir = tempfile::tempdir().unwrap();
        let table = FileTable::default();
        let write = installed(&dir);
        table.install_write(INO, write.clone());
        assert!(table.live_write(INO).is_some());
        assert_eq!(table.live_writes().len(), 1);
        write.state.try_lock().unwrap().mark_lost();
        assert!(table.live_write(INO).is_none());
        assert!(table.live_writes().is_empty());
        assert_eq!(table.written_files(), [INO], "still written");
    }

    #[test]
    fn only_the_installed_state_is_uninstalled() {
        let dir = tempfile::tempdir().unwrap();
        let table = FileTable::default();
        let (older, newer) = (installed(&dir), installed(&dir));
        table.install_write(INO, newer.clone());
        assert!(!table.uninstall_write(INO, &older.state));
        assert!(table.live_write(INO).is_some());
        assert!(table.uninstall_write(INO, &newer.state));
        assert!(table.live_write(INO).is_none());
    }

    #[test]
    fn a_file_is_forgotten_only_without_a_write_state() {
        let dir = tempfile::tempdir().unwrap();
        let table = FileTable::default();
        let write = installed(&dir);
        table.install_write(INO, write.clone());
        table.forget_unless_written(INO);
        assert!(table.tracks(INO));
        table.uninstall_write(INO, &write.state);
        table.forget_unless_written(INO);
        assert!(!table.tracks(INO));
    }
}
