use std::fs;

use agent_fs_mount::workdir::{MOUNT_DIR_MARKER, MountDir};

#[test]
fn two_mounts_share_a_cache_folder_without_touching_each_other() {
    let parent = tempfile::tempdir().unwrap();
    let first = MountDir::create(parent.path()).unwrap();
    fs::write(first.path().join("buffer"), b"unsaved").unwrap();
    let second = MountDir::create(parent.path()).unwrap();
    assert_ne!(first.path(), second.path());
    assert_eq!(
        fs::read(first.path().join("buffer")).unwrap(),
        b"unsaved",
        "the live mount's files survive"
    );
}

#[test]
fn unrelated_files_and_unmarked_folders_survive() {
    let parent = tempfile::tempdir().unwrap();
    fs::write(parent.path().join("notes.txt"), b"keep").unwrap();
    fs::create_dir(parent.path().join("mount-not-ours")).unwrap();
    fs::write(parent.path().join("mount-not-ours/data"), b"keep").unwrap();
    fs::create_dir(parent.path().join("other")).unwrap();
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(parent.path().join("notes.txt").exists());
    assert!(parent.path().join("mount-not-ours/data").exists());
    assert!(parent.path().join("other").exists());
}

#[test]
fn a_crashed_mounts_marked_unlocked_folder_is_removed() {
    let parent = tempfile::tempdir().unwrap();
    let stale = parent.path().join("mount-crashed");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join(MOUNT_DIR_MARKER), b"").unwrap(); // marker, but nobody holds its lock
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(!stale.exists());
}

#[test]
fn a_mount_removes_its_own_folder_when_dropped() {
    let parent = tempfile::tempdir().unwrap();
    let mount = MountDir::create(parent.path()).unwrap();
    let path = mount.path().to_owned();
    drop(mount);
    assert!(!path.exists());
    assert!(parent.path().exists(), "the shared parent is never removed");
}
