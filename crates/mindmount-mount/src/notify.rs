use std::ffi::OsStr;
#[cfg(any(test, feature = "test-seams"))]
use std::ffi::OsString;
#[cfg(any(test, feature = "test-seams"))]
use std::sync::Mutex;

use crate::attr::Ino;

/// Tells the kernel to drop what it cached. The adapter implements it over `fuser::Notifier`.
/// `inval_inode` drops *attributes only* (FUSE offset -1), which is safe to call while a
/// request for the same inode is in flight; cached pages are dropped by opening the file
/// without `FOPEN_KEEP_CACHE` (the kernel invalidates them on open). `inval_entry` drops the
/// kernel's name `name` in folder `parent`, found or not found: the kernel takes the folder's
/// lock for it, so a caller holds no mount lock and waits for no FUSE request meanwhile.
pub trait KernelNotifier: Send + Sync {
    fn inval_inode(&self, ino: Ino);
    fn inval_entry(&self, parent: Ino, name: &OsStr);
}

pub struct NoopNotifier;

impl KernelNotifier for NoopNotifier {
    fn inval_inode(&self, _ino: Ino) {}
    fn inval_entry(&self, _parent: Ino, _name: &OsStr) {}
}

/// Test notifier: remembers every call.
#[cfg(any(test, feature = "test-seams"))]
#[derive(Default)]
pub struct RecordingNotifier {
    inodes: Mutex<Vec<Ino>>,
    entries: Mutex<Vec<(Ino, OsString)>>,
}

#[cfg(any(test, feature = "test-seams"))]
impl RecordingNotifier {
    pub fn invalidated_inodes(&self) -> Vec<Ino> {
        self.inodes.lock().unwrap().clone()
    }

    pub fn invalidated_entries(&self) -> Vec<(Ino, OsString)> {
        self.entries.lock().unwrap().clone()
    }
}

#[cfg(any(test, feature = "test-seams"))]
impl KernelNotifier for RecordingNotifier {
    fn inval_inode(&self, ino: Ino) {
        self.inodes.lock().unwrap().push(ino);
    }

    fn inval_entry(&self, parent: Ino, name: &OsStr) {
        self.entries
            .lock()
            .unwrap()
            .push((parent, name.to_os_string()));
    }
}
