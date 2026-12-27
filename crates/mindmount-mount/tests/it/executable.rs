//! Executable files on a mount (`docs/specs/2026-12-27-executable-files.md`): what shows, what
//! `chmod` and a create store, and what a rename over a file does to the flag.

use std::time::Duration;

use mindmount_mount::attr::{Ino, OpenMode, ROOT_INO, SetAttr};
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_proto::api::PrincipalType;
use mindmount_testkit::p;

use crate::common::{Harness, exclusive_mode, wait_for, write_mode};
use crate::feed::feed_mount;

const CHMOD_X: SetAttr = SetAttr {
    size: None,
    executable: Some(true),
};
const CHMOD_NO_X: SetAttr = SetAttr {
    size: None,
    executable: Some(false),
};

fn executable_mode() -> OpenMode {
    OpenMode {
        executable: true,
        ..write_mode()
    }
}

async fn perm(h: &Harness, path: &str) -> u16 {
    let ino = h.ino(path).await;
    h.core.getattr(ino).await.unwrap().attr.perm
}

/// The flag as the server has it.
async fn stored(h: &Harness, path: &str) -> Option<bool> {
    h.api().stat(&p(path)).await.unwrap().executable
}

/// Creates `name` in the root as a program does: create with the mode, write, close.
async fn create(h: &Harness, name: &str, mode: OpenMode) -> Ino {
    let (entry, opened) = h.core.create(ROOT_INO, name, mode).await.unwrap();
    h.core
        .write(opened.fh, 0, b"#!/bin/sh".as_slice().into())
        .await
        .unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    entry.attr.ino
}

#[tokio::test]
async fn chmod_is_stored_and_shows_on_another_mount_without_a_new_version() {
    let h = Harness::new().await;
    let before = h.put("/run", "x").await;
    assert_eq!(perm(&h, "/run").await, 0o644);

    let ino = h.ino("/run").await;
    let shown = h.core.setattr(ino, None, CHMOD_X).await.unwrap();
    assert_eq!(shown.attr.perm, 0o755);
    assert_eq!(h.api().stat(&p("/run")).await.unwrap().etag, before.etag);
    assert_eq!(perm(&h.second_mount(), "/run").await, 0o755);

    let sent = h.counts()[RequestKind::SetExecutable];
    h.core.setattr(ino, None, CHMOD_X).await.unwrap();
    assert_eq!(h.counts()[RequestKind::SetExecutable], sent, "no change");
    h.core.setattr(ino, None, CHMOD_NO_X).await.unwrap();
    assert_eq!(stored(&h, "/run").await, Some(false));
    let folder = h.core.setattr(ROOT_INO, None, CHMOD_X).await.unwrap();
    assert_eq!(folder.attr.perm, 0o755, "a folder keeps its mode");
}

/// The first executable file goes alone: only an answer with the flag proves that the server
/// takes the field in a batch, and an older one would refuse the whole batch.
#[tokio::test]
async fn a_new_files_mode_is_part_of_its_first_save() {
    let h = Harness::new().await;
    create(&h, "first", executable_mode()).await;
    assert_eq!(perm(&h, "/first").await, 0o755, "before it is saved");
    h.settle().await;
    h.core.wait_for_direct_saves().await;
    assert_eq!(h.counts()[RequestKind::Batch], 0);
    assert_eq!(stored(&h, "/first").await, Some(true));

    create(&h, "second", executable_mode()).await;
    create(&h, "plain", write_mode()).await;
    h.settle().await;
    assert!(h.counts()[RequestKind::Batch] > 0);
    assert_eq!(h.counts()[RequestKind::Put], 1, "only the first alone");
    assert_eq!(stored(&h, "/second").await, Some(true));
    assert_eq!(stored(&h, "/plain").await, Some(false));
    assert_eq!(h.counts()[RequestKind::SetExecutable], 0);
    assert_eq!(perm(&h, "/second").await, 0o755, "after it is saved");
}

#[tokio::test]
async fn chmod_before_the_first_save_joins_it_and_during_it_follows_it() {
    let h = Harness::new().await;
    h.put("/seed", "x").await;
    h.ino("/seed").await;
    let queued = create(&h, "queued", write_mode()).await;
    let shown = h.core.setattr(queued, None, CHMOD_X).await.unwrap();
    assert_eq!(shown.attr.perm, 0o755);
    h.settle().await;
    assert_eq!(stored(&h, "/queued").await, Some(true));
    assert_eq!(h.counts()[RequestKind::SetExecutable], 0);

    let hold = h.core.hold_requests(RequestKind::Batch);
    let sending = create(&h, "sending", write_mode()).await;
    let queue = async { h.core.send_queue_and_wait().await };
    let chmod = async {
        hold.entered().await;
        let change = h.core.setattr(sending, None, CHMOD_X);
        let release = async { hold.release() };
        tokio::join!(change, release).0
    };
    let (sent, changed) = tokio::join!(queue, chmod);
    sent.unwrap();
    assert_eq!(changed.unwrap().attr.perm, 0o755);
    assert_eq!(stored(&h, "/sending").await, Some(true));
}

/// The delete and the create reach the server as one save of the old file.
#[tokio::test]
async fn a_file_made_again_does_not_take_the_old_ones_flag() {
    let h = Harness::new().await;
    create(&h, "tool", executable_mode()).await;
    h.settle().await;
    h.core.wait_for_direct_saves().await;
    assert_eq!(stored(&h, "/tool").await, Some(true));
    h.core.unlink(ROOT_INO, "tool").await.unwrap();
    create(&h, "tool", write_mode()).await;
    assert_eq!(perm(&h, "/tool").await, 0o644);
    h.settle().await;
    assert_eq!(stored(&h, "/tool").await, Some(false));
}

#[tokio::test]
async fn a_rename_over_a_file_brings_the_moved_files_flag() {
    let h = Harness::new().await;
    h.put("/script", "old").await;
    let script = h.ino("/script").await;
    h.core.setattr(script, None, CHMOD_X).await.unwrap();
    let rename = async |from: &str| {
        let renamed = h.core.rename(ROOT_INO, from, ROOT_INO, "script", false);
        renamed.await.unwrap();
    };
    // `sed -i`: a temp file with the script's mode, renamed over it.
    let temp = create(&h, "sed1", write_mode()).await;
    h.core.setattr(temp, None, CHMOD_X).await.unwrap();
    rename("sed1").await;
    assert_eq!(perm(&h, "/script").await, 0o755);
    assert_eq!(stored(&h, "/script").await, Some(true));

    create(&h, "plain", write_mode()).await;
    rename("plain").await;
    assert_eq!(perm(&h, "/script").await, 0o644);
    assert_eq!(stored(&h, "/script").await, Some(false));
}

#[tokio::test]
async fn a_mount_without_execution_shows_no_flag_and_changes_none() {
    let h = Harness::with_config(|config| config.no_exec = true).await;
    h.put("/script", "old").await;
    let request = serde_json::from_value(serde_json::json!({
        "path": "/script", "executable": true
    }));
    h.api().set_executable(&request.unwrap()).await.unwrap();

    assert_eq!(perm(&h, "/script").await, 0o644);
    let script = h.ino("/script").await;
    h.core.setattr(script, None, CHMOD_NO_X).await.unwrap();
    create(&h, "temp", write_mode()).await;
    let renamed = h.core.rename(ROOT_INO, "temp", ROOT_INO, "script", false);
    renamed.await.unwrap();
    assert_eq!(h.server_bytes("/script").await, b"#!/bin/sh");
    assert_eq!(stored(&h, "/script").await, Some(true), "still, for others");

    create(&h, "new", executable_mode()).await;
    assert_eq!(perm(&h, "/new").await, 0o644);
    h.settle().await;
    assert_eq!(stored(&h, "/new").await, Some(false));
}

#[tokio::test]
async fn an_exclusive_claim_and_an_unlinked_file_have_the_flag_too() {
    let h = Harness::new().await;
    let claim = OpenMode {
        executable: true,
        ..exclusive_mode()
    };
    let (entry, opened) = h.core.create(ROOT_INO, "x.lock", claim).await.unwrap();
    assert_eq!(entry.attr.perm, 0o755);
    assert_eq!(stored(&h, "/x.lock").await, Some(true));
    h.core.unlink(ROOT_INO, "x.lock").await.unwrap();
    h.settle().await;
    let open_still = h.core.setattr(entry.attr.ino, Some(opened.fh), CHMOD_NO_X);
    assert_eq!(open_still.await.unwrap().attr.perm, 0o644);
    assert!(h.server_lacks("/x.lock").await);
}

#[tokio::test]
async fn a_user_without_write_access_cannot_change_the_flag() {
    let h = Harness::as_user("alice").await;
    h.put("/s/run", "x").await;
    h.server
        .set_acl("/s", &[(PrincipalType::User, "alice", true, false)])
        .await;
    let ino = h.ino("/s/run").await;
    let refused = h.core.setattr(ino, None, CHMOD_X).await;
    assert_eq!(refused.unwrap_err(), Errno::EACCES);
    assert_eq!(stored(&h, "/s/run").await, Some(false));
}

#[tokio::test]
async fn a_read_only_mount_refuses_a_change_of_the_flag_but_no_other_chmod() {
    let h = Harness::with_config(|config| config.read_only = true).await;
    h.put("/run", "x").await;
    let ino = h.ino("/run").await;
    let refused = h.core.setattr(ino, None, CHMOD_X).await;
    assert_eq!(refused.unwrap_err(), Errno::EROFS);
    h.core.setattr(ino, None, CHMOD_NO_X).await.unwrap();
}

#[tokio::test]
async fn another_clients_chmod_shows_through_the_feed() {
    let (h, _feed) = feed_mount().await;
    h.put("/p/run", "x").await;
    let folder = h.ino("/p").await;
    h.names_in(folder).await;
    crate::feed::wait_confirmed(&h, "/p").await;
    assert_eq!(perm(&h, "/p/run").await, 0o644);
    let other = h.second_mount();
    let ino = other.ino("/p/run").await;
    other.core.setattr(ino, None, CHMOD_X).await.unwrap();
    wait_for(
        "the other mount's chmod",
        crate::feed::FEED_LIMIT,
        async || perm(&h, "/p/run").await == 0o755,
    )
    .await;
}

/// The save's answer was made before the `chmod` and still says "not executable".
#[tokio::test]
async fn a_save_answered_after_a_chmod_does_not_undo_it_here() {
    let h = Harness::new().await;
    h.put("/run", "old").await;
    let ino = h.ino("/run").await;
    let hold = h.core.hold_answers(RequestKind::Batch);
    let save = async {
        h.write_file("/run", b"new").await.unwrap();
        h.core.send_queue_and_wait().await
    };
    let chmod = async {
        hold.entered().await;
        let release = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            hold.release();
        };
        tokio::join!(h.core.setattr(ino, None, CHMOD_X), release).0
    };
    let (sent, changed) = tokio::join!(save, chmod);
    sent.unwrap();
    changed.unwrap();
    assert_eq!(stored(&h, "/run").await, Some(true));
    assert_eq!(perm(&h, "/run").await, 0o755);
}

#[tokio::test]
async fn chmod_of_a_folder_emptied_here_succeeds() {
    let h = Harness::new().await;
    h.put("/d/f", "x").await;
    let folder = h.ino("/d").await;
    h.ino("/d/f").await;
    h.core.unlink(folder, "f").await.unwrap();
    h.settle().await;
    h.core.setattr(folder, None, CHMOD_NO_X).await.unwrap();
}

/// A server from before executable files refuses the field, and a refused batch loses what no
/// program has open.
#[tokio::test]
async fn an_older_server_still_gets_every_save_and_rename() {
    let (h, proxy) = Harness::behind_proxy().await;
    proxy.act_as_older_server();
    let new_content = b"#!/bin/sh";
    create(&h, "new", executable_mode()).await;
    h.settle().await;
    h.core.wait_for_direct_saves().await;
    assert_eq!(h.server_bytes("/new").await, new_content);

    // The delete and the create are one save of the old file.
    h.put("/tool", "old").await;
    h.ino("/tool").await;
    h.core.unlink(ROOT_INO, "tool").await.unwrap();
    create(&h, "tool", executable_mode()).await;
    h.settle().await;
    h.core.wait_for_direct_saves().await;
    assert_eq!(h.server_bytes("/tool").await, new_content);

    h.put("/target", "old").await;
    h.ino("/target").await;
    let moved = h.core.rename(ROOT_INO, "new", ROOT_INO, "target", false);
    moved.await.unwrap();
    assert_eq!(h.server_bytes("/target").await, new_content);
    let ino = h.ino("/target").await;
    h.core.setattr(ino, None, CHMOD_X).await.unwrap();
    assert_eq!(h.core.error_log_text(), "");
}

#[tokio::test]
async fn an_unmount_right_after_a_copy_saves_the_flag() {
    let h = Harness::new().await;
    create(&h, "copy", executable_mode()).await;
    h.core.shutdown(Duration::from_secs(10)).await;
    assert_eq!(stored(&h, "/copy").await, Some(true));
}

#[tokio::test]
async fn two_mounts_changing_the_flag_at_once_agree_afterwards() {
    let h = Harness::new().await;
    h.put("/run", "x").await;
    let other = h.second_mount();
    let (here, there) = (h.ino("/run").await, other.ino("/run").await);
    let (a, b) = tokio::join!(
        h.core.setattr(here, None, CHMOD_X),
        other.core.setattr(there, None, CHMOD_X)
    );
    a.unwrap();
    b.unwrap();
    let (a, b) = tokio::join!(
        h.core.setattr(here, None, CHMOD_NO_X),
        other.core.setattr(there, None, CHMOD_NO_X)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(stored(&h, "/run").await, Some(false));
    assert_eq!(perm(&h, "/run").await, 0o644);
    assert_eq!(perm(&other, "/run").await, 0o644);
}
