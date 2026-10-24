use std::sync::Mutex;

use crate::attr::Ino;

/// Tells the kernel to drop what it cached. The adapter implements it over `fuser::Notifier`.
/// `inval_inode` drops *attributes only* (FUSE offset -1), which is safe to call while a
/// request for the same inode is in flight; cached pages are dropped by opening the file
/// without `FOPEN_KEEP_CACHE` (the kernel invalidates them on open).
pub trait KernelNotifier: Send + Sync {
    fn inval_inode(&self, ino: Ino);
    fn inval_entry(&self, parent: Ino, name: &str);
}

pub struct NoopNotifier;

impl KernelNotifier for NoopNotifier {
    fn inval_inode(&self, _ino: Ino) {}
    fn inval_entry(&self, _parent: Ino, _name: &str) {}
}

/// Test notifier: remembers every call.
#[derive(Default)]
pub struct RecordingNotifier {
    inodes: Mutex<Vec<Ino>>,
    entries: Mutex<Vec<(Ino, String)>>,
}

impl RecordingNotifier {
    pub fn invalidated_inodes(&self) -> Vec<Ino> {
        self.inodes.lock().unwrap().clone()
    }

    pub fn invalidated_entries(&self) -> Vec<(Ino, String)> {
        self.entries.lock().unwrap().clone()
    }
}

impl KernelNotifier for RecordingNotifier {
    fn inval_inode(&self, ino: Ino) {
        self.inodes.lock().unwrap().push(ino);
    }

    fn inval_entry(&self, parent: Ino, name: &str) {
        self.entries.lock().unwrap().push((parent, name.to_owned()));
    }
}
