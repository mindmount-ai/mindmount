use std::fs::{DirEntry, File, OpenOptions};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Every mount's own folder is `<cache_dir>/mount-<random>`.
pub const MOUNT_DIR_PREFIX: &str = "mount-";
/// Present in every folder a mount created; also the file the mount keeps locked.
pub const MOUNT_DIR_MARKER: &str = ".mindmount-mount";
/// A mount's folder is built under this name, then renamed to its `mount-` name.
const STAGING_PREFIX: &str = ".creating-";
/// A mount's folder holds cached tenant content and unsaved writes: its owner only. The
/// shared parent keeps the umask, since mounts of other users may share it.
const MOUNT_DIR_MODE: u32 = 0o700;

/// This mount's own folder under the shared cache folder (plan "Concurrency model" rule 5).
/// Holds an exclusive lock on its marker for the mount's lifetime; removes itself on drop.
pub struct MountDir {
    path: PathBuf,
    _lock: File,
}

impl MountDir {
    /// Creates `parent` if needed, removes leftovers of crashed mounts (marked and
    /// unlocked), then creates and locks this mount's folder. Never touches anything else.
    pub fn create(parent: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        remove_abandoned(parent)?;
        // Build under a name without the prefix, then rename: a sibling's cleanup can never
        // see a marked folder before its marker is locked. The lock survives the rename.
        let id = uuid::Uuid::new_v4().simple().to_string();
        let staging = parent.join(format!("{STAGING_PREFIX}{id}"));
        std::fs::DirBuilder::new()
            .mode(MOUNT_DIR_MODE)
            .create(&staging)?;
        let path = parent.join(format!("{MOUNT_DIR_PREFIX}{id}"));
        match lock_and_publish(&staging, &path) {
            Ok(lock) => Ok(Self { path, _lock: lock }),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                Err(error)
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for MountDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn lock_and_publish(staging: &Path, path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(staging.join(MOUNT_DIR_MARKER))?;
    lock.try_lock().map_err(io::Error::other)?;
    std::fs::rename(staging, path)?;
    Ok(lock)
}

/// A sibling is removed only if its name has our prefix, it is a real folder (not a
/// symlink), it carries the marker as a regular file, and no live mount holds the marker's
/// lock. A leftover that cannot be inspected or removed is skipped: it must not stop this
/// mount from starting. Only an unreadable `parent` is an error.
fn remove_abandoned(parent: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(parent)? {
        let result = entry.and_then(|entry| remove_if_abandoned(&entry));
        if let Err(error) = result
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                target: "mindmount_mount",
                "skipping a leftover mount folder in {}: {error}",
                parent.display()
            );
        }
    }
    Ok(())
}

fn remove_if_abandoned(entry: &DirEntry) -> io::Result<()> {
    let name = entry.file_name();
    if !name.to_string_lossy().starts_with(MOUNT_DIR_PREFIX) || !entry.file_type()?.is_dir() {
        return Ok(());
    }
    let marker_path = entry.path().join(MOUNT_DIR_MARKER);
    match std::fs::symlink_metadata(&marker_path) {
        Ok(metadata) if metadata.is_file() => {}
        _ => return Ok(()), // no marker: not ours
    }
    // `flock` works on a read-only descriptor.
    let marker = File::open(&marker_path)?;
    if marker.try_lock().is_ok() {
        std::fs::remove_dir_all(entry.path())?;
    }
    Ok(())
}
