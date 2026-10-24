use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Every mount's own folder is `<cache_dir>/mount-<random>`.
pub const MOUNT_DIR_PREFIX: &str = "mount-";
/// Present in every folder a mount created; also the file the mount keeps locked.
pub const MOUNT_DIR_MARKER: &str = ".agent-fs-mount";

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
        let staging = parent.join(format!(".creating-{id}"));
        std::fs::create_dir(&staging)?;
        let lock = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(staging.join(MOUNT_DIR_MARKER))?;
        lock.try_lock().map_err(io::Error::other)?;
        let path = parent.join(format!("{MOUNT_DIR_PREFIX}{id}"));
        std::fs::rename(&staging, &path)?;
        Ok(Self { path, _lock: lock })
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

/// A sibling is removed only if its name has our prefix, it is a real folder (not a
/// symlink), it carries the marker, and no live mount holds the marker's lock.
fn remove_abandoned(parent: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(MOUNT_DIR_PREFIX) || !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(marker) = OpenOptions::new()
            .write(true)
            .open(entry.path().join(MOUNT_DIR_MARKER))
        else {
            continue; // no marker: not ours
        };
        if marker.try_lock().is_ok() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}
