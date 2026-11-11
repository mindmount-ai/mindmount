#[cfg(any(test, feature = "test-seams"))]
use std::sync::Mutex;

use crate::attr::Ino;

/// Tells the kernel to drop what it cached. The adapter implements it over `fuser::Notifier`.
/// `inval_inode` drops *attributes only* (FUSE offset -1), which is safe to call while a
/// request for the same inode is in flight; cached pages are dropped by opening the file
/// without `FOPEN_KEEP_CACHE` (the kernel invalidates them on open).
pub trait KernelNotifier: Send + Sync {
    fn inval_inode(&self, ino: Ino);
}

pub struct NoopNotifier;

impl KernelNotifier for NoopNotifier {
    fn inval_inode(&self, _ino: Ino) {}
}

/// Test notifier: remembers every call.
#[cfg(any(test, feature = "test-seams"))]
#[derive(Default)]
pub struct RecordingNotifier {
    inodes: Mutex<Vec<Ino>>,
}

#[cfg(any(test, feature = "test-seams"))]
impl RecordingNotifier {
    pub fn invalidated_inodes(&self) -> Vec<Ino> {
        self.inodes.lock().unwrap().clone()
    }
}

#[cfg(any(test, feature = "test-seams"))]
impl KernelNotifier for RecordingNotifier {
    fn inval_inode(&self, ino: Ino) {
        self.inodes.lock().unwrap().push(ino);
    }
}
