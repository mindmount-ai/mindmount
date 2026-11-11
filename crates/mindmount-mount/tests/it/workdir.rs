use std::fs;

use mindmount_mount::workdir::{MOUNT_DIR_MARKER, MountDir};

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

#[cfg(unix)]
#[test]
fn a_prefixed_symlink_to_a_marked_folder_survives_with_its_target() {
    let parent = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let target = elsewhere.path().join("marked");
    fs::create_dir(&target).unwrap();
    fs::write(target.join(MOUNT_DIR_MARKER), b"").unwrap();
    let link = parent.path().join("mount-x");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(fs::symlink_metadata(&link).is_ok(), "the symlink survives");
    assert!(
        target.join(MOUNT_DIR_MARKER).exists(),
        "its target survives"
    );
}

#[test]
fn a_folder_still_being_created_is_untouched() {
    let parent = tempfile::tempdir().unwrap();
    let staging = parent.path().join(".creating-x");
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join(MOUNT_DIR_MARKER), b"").unwrap();
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(staging.join(MOUNT_DIR_MARKER).exists());
}

#[test]
fn a_marker_that_is_not_a_regular_file_is_not_ours() {
    let parent = tempfile::tempdir().unwrap();
    let odd = parent.path().join("mount-odd");
    fs::create_dir_all(odd.join(MOUNT_DIR_MARKER)).unwrap();
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(odd.join(MOUNT_DIR_MARKER).is_dir());
}

#[cfg(unix)]
#[test]
fn an_unremovable_leftover_does_not_block_a_new_mount() {
    use std::os::unix::fs::PermissionsExt;
    let parent = tempfile::tempdir().unwrap();
    let stale = parent.path().join("mount-stuck");
    fs::create_dir_all(stale.join("inner")).unwrap();
    fs::write(stale.join(MOUNT_DIR_MARKER), b"").unwrap();
    fs::write(stale.join("inner/file"), b"").unwrap();
    // Its inner folder cannot be emptied, like a leftover owned by another user.
    fs::set_permissions(stale.join("inner"), fs::Permissions::from_mode(0o555)).unwrap();
    let mount = MountDir::create(parent.path());
    fs::set_permissions(stale.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(mount.is_ok(), "{:?}", mount.err());
}

#[test]
fn a_mounts_folder_is_private_to_its_user() {
    use std::os::unix::fs::PermissionsExt;
    let parent = tempfile::tempdir().unwrap();
    let mount = MountDir::create(parent.path()).unwrap();
    let mode = fs::metadata(mount.path()).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o700,
        "cached tenant content is not for other users"
    );
}
