//! Per-file facts the mount remembers between opens: the version it served, the version the
//! kernel may hold, the cached whole version, and the file's write state.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use mindmount_proto::ids::{ETag, NodeId, Version};

use crate::attr::Ino;
use crate::buffer::{WriteFacts, WriteState};
use crate::content::ContentKey;
use crate::errno::Errno;

/// A point in this mount's order of opens and failures: each handle is stamped when it is
/// opened, each kept error when it is recorded. A kept error goes only to a handle opened
/// before it (spec "Failures of one item"): a program that opens the file afterwards never
/// wrote what failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HandleEpoch(u64);

/// A failed save no program has been told of yet.
#[derive(Debug, Clone, Copy)]
struct KeptError {
    errno: Errno,
    at: HandleEpoch,
}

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

/// A version this mount served or saved: the base of a later save (spec "The base ETag"),
/// with its size from the same record as its ETag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServedVersion {
    pub etag: ETag,
    pub size: u64,
}

/// A version of a file: what the kernel's pages and size are of.
pub(crate) type FileVersion = (NodeId, Version);

/// A version this mount saved, and when its content changed here.
struct SavedChange {
    etag: ETag,
    changed_at: SystemTime,
}

#[derive(Default)]
struct FileState {
    /// The version this mount last served for the file: the base of a later save.
    served: Option<ServedVersion>,
    /// The version whose pages and size the kernel may hold for this inode.
    kernel_version: Option<FileVersion>,
    /// The whole version cached on disk for this inode.
    cached: Option<CachedWhole>,
    /// The version this mount's own save produced, with the time of the change it saved.
    saved_change: Option<SavedChange>,
    /// This mount's pending changes to the file, shared by every write handle on it
    /// (Concurrency model rules 1 and 3).
    write: Option<InstalledWrite>,
    /// A save that failed after its `close` returned (a queued save), for the next `fsync`
    /// or `close` of a handle opened before the failure.
    kept_error: Option<KeptError>,
}

/// Per-file facts by inode, behind one lock that is never held while another is taken.
#[derive(Default)]
pub(crate) struct FileTable {
    files: Mutex<HashMap<Ino, FileState>>,
    epoch: AtomicU64,
}

impl FileTable {
    /// The next point in the order of opens and failures; each call gets a later one.
    pub fn next_epoch(&self) -> HandleEpoch {
        HandleEpoch(self.epoch.fetch_add(1, Ordering::Relaxed))
    }

    /// Keeps `errno` for the file until a handle opened before `at` takes it. A later
    /// failure replaces an earlier one not yet taken: one error per file is reported.
    pub fn keep_error(&self, ino: Ino, errno: Errno, at: HandleEpoch) {
        self.files
            .lock()
            .unwrap()
            .entry(ino)
            .or_default()
            .kept_error = Some(KeptError { errno, at });
    }

    /// Drops the file's kept error: no handle that could take it is left.
    pub fn drop_kept_error(&self, ino: Ino) {
        if let Some(file) = self.files.lock().unwrap().get_mut(&ino) {
            file.kept_error = None;
        }
    }

    /// The file's kept error, once, for a handle opened at `opened_at`: none for a handle
    /// opened after the failure, which leaves it for an older one.
    pub fn take_error(&self, ino: Ino, opened_at: HandleEpoch) -> Option<Errno> {
        let mut files = self.files.lock().unwrap();
        let file = files.get_mut(&ino)?;
        let kept = file.kept_error.filter(|kept| opened_at < kept.at)?;
        file.kept_error = None;
        Some(kept.errno)
    }

    /// Records that the program was served `version` (the base of a later save), and says
    /// whether the kernel's copy is still that version. The version is given apart from any
    /// cache key: a large file's ranges are keyed by chunk, which names no version.
    pub fn note_served(&self, ino: Ino, version: FileVersion, served: ServedVersion) -> KernelCopy {
        let previous = {
            let mut files = self.files.lock().unwrap();
            let file = files.entry(ino).or_default();
            file.served = Some(served);
            file.kernel_version.replace(version)
        };
        match previous {
            None => KernelCopy::Unknown,
            Some(previous) if previous == version => KernelCopy::Current,
            Some(_) => KernelCopy::Outdated,
        }
    }

    /// A save based on `served` is the next one: the content this mount shows is that
    /// version.
    pub fn set_served(&self, ino: Ino, served: Option<ServedVersion>) {
        self.files.lock().unwrap().entry(ino).or_default().served = served;
    }

    /// This mount just saved version `version` (`served`) from the kernel's own pages, so
    /// they already hold it.
    pub fn note_saved_from_kernel(
        &self,
        ino: Ino,
        served: Option<ServedVersion>,
        version: Option<FileVersion>,
    ) {
        let mut files = self.files.lock().unwrap();
        let file = files.entry(ino).or_default();
        file.served = served;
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

    /// Forgets the version this mount saved: the file changed since in another way (a
    /// move), so the server's time describes it.
    pub fn forget_saved_change(&self, ino: Ino) {
        if let Some(file) = self.files.lock().unwrap().get_mut(&ino) {
            file.saved_change = None;
        }
    }

    /// When the content of version `etag` changed, if this mount's own save produced it.
    pub fn saved_change_at(&self, ino: Ino, etag: Option<&ETag>) -> Option<SystemTime> {
        let files = self.files.lock().unwrap();
        let saved = files.get(&ino)?.saved_change.as_ref()?;
        (Some(&saved.etag) == etag).then_some(saved.changed_at)
    }

    /// The version this mount last served for the file.
    pub fn served(&self, ino: Ino) -> Option<ServedVersion> {
        self.files
            .lock()
            .unwrap()
            .get(&ino)
            .and_then(|file| file.served.clone())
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

    /// Forgets the file, unless a write state still needs its facts. A kept error stays
    /// for the handles still open on it (a failed first save of a file that is gone).
    pub fn forget_unless_written(&self, ino: Ino) {
        let mut files = self.files.lock().unwrap();
        let Some(file) = files.get_mut(&ino).filter(|file| file.write.is_none()) else {
            return;
        };
        match file.kept_error {
            Some(kept) => {
                *file = FileState {
                    kept_error: Some(kept),
                    ..FileState::default()
                }
            }
            None => {
                files.remove(&ino);
            }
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
    use uuid::Uuid;

    use crate::buffer::WriteBuffer;

    use super::*;

    const INO: Ino = Ino(7);

    fn key(version: Version) -> ContentKey {
        ContentKey::whole(NodeId::new(Uuid::nil()), version)
    }

    fn of(version: Version) -> FileVersion {
        (NodeId::new(Uuid::nil()), version)
    }

    fn served(etag: &str) -> ServedVersion {
        ServedVersion {
            etag: ETag::from(etag),
            size: 3,
        }
    }

    fn installed(dir: &tempfile::TempDir) -> InstalledWrite {
        let buffer = WriteBuffer::new(dir.path()).unwrap();
        let state = WriteState::on_server(INO, buffer, None, 0).unwrap();
        InstalledWrite {
            facts: state.facts(),
            state: Arc::new(tokio::sync::Mutex::new(state)),
        }
    }

    #[test]
    fn the_first_version_served_finds_no_kernel_copy() {
        let table = FileTable::default();
        assert_eq!(
            table.note_served(INO, of(Version::new(1)), served("e1")),
            KernelCopy::Unknown
        );
    }

    #[test]
    fn serving_the_same_version_again_keeps_the_kernel_copy() {
        let table = FileTable::default();
        table.note_served(INO, of(Version::new(1)), served("e1"));
        assert_eq!(
            table.note_served(INO, of(Version::new(1)), served("e1")),
            KernelCopy::Current
        );
    }

    #[test]
    fn serving_another_version_outdates_the_kernel_copy() {
        let table = FileTable::default();
        table.note_served(INO, of(Version::new(1)), served("e1"));
        assert_eq!(
            table.note_served(INO, of(Version::new(2)), served("e2")),
            KernelCopy::Outdated
        );
    }

    #[test]
    fn the_base_is_the_last_version_served() {
        let table = FileTable::default();
        assert_eq!(table.served(INO), None);
        table.note_served(INO, of(Version::new(1)), served("e1"));
        assert_eq!(table.served(INO), Some(served("e1")));
        table.set_served(INO, Some(served("e2")));
        assert_eq!(table.served(INO), Some(served("e2")));
    }

    #[test]
    fn a_save_from_the_kernels_pages_makes_them_current() {
        let table = FileTable::default();
        table.note_served(INO, of(Version::new(1)), served("e1"));
        table.note_saved_from_kernel(INO, Some(served("e2")), Some(of(Version::new(2))));
        assert_eq!(table.served(INO), Some(served("e2")));
        assert_eq!(
            table.note_served(INO, of(Version::new(2)), served("e2")),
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
    fn a_kept_error_goes_once_and_only_to_a_handle_opened_before_it() {
        let table = FileTable::default();
        let before = table.next_epoch();
        table.keep_error(INO, Errno::ESTALE, table.next_epoch());
        let after = table.next_epoch();
        assert_eq!(table.take_error(INO, after), None);
        assert_eq!(table.take_error(INO, before), Some(Errno::ESTALE));
        assert_eq!(table.take_error(INO, before), None, "returned once");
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
