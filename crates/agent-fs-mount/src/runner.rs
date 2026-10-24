//! Linux only: mounts a `MountCore` with fuser and runs until SIGTERM/SIGINT or unmount.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use agent_fs_client::Client;
use fuser::{MountOption, SessionACL};
use tokio::signal::unix::{SignalKind, signal};

use crate::adapter::{AgentFs, FuseNotifier};
use crate::config::MountConfig;
use crate::core::MountCore;

const FSNAME: &str = "agent-fs";
/// Requests are dispatched to tokio at once, so one kernel-reading thread is enough.
const FUSE_LOOP_THREADS: usize = 1;
const STALE_MOUNT_HELPER: &str = "fusermount3";

/// The calling process's user and group (the default owner shown for entries).
pub fn process_owner() -> (u32, u32) {
    // SAFETY: getuid/getgid cannot fail and have no preconditions.
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// Mounts and blocks until a signal or an external unmount, then flushes dirty buffers.
/// Must be called outside any tokio runtime (it creates its own).
pub fn run(mountpoint: &Path, config: MountConfig, client: Client) -> io::Result<()> {
    clear_stale_mount(mountpoint)?;
    std::fs::create_dir_all(mountpoint)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("agent-fs-mount")
        .build()?;
    let notifier_slot = Arc::new(OnceLock::new());
    let flush_deadline = config.shutdown_flush_deadline;
    let options = session_config(config.read_only);
    let core = {
        let _context = runtime.enter();
        MountCore::new(
            config,
            client,
            Arc::new(FuseNotifier(notifier_slot.clone())),
        )?
    };

    let filesystem = AgentFs::new(core.clone(), runtime.handle().clone());
    let mut session = fuser::Session::new(filesystem, mountpoint, &options)?;
    let _ = notifier_slot.set(session.notifier());
    let mut unmounter = session.unmount_callable();
    let (loop_ended, ended) = tokio::sync::oneshot::channel::<()>();
    let fuse_loop = std::thread::Builder::new()
        .name("agent-fs-fuse".into())
        .spawn(move || {
            let result = session.run();
            let _ = loop_ended.send(());
            result
        })?;
    tracing::info!(mountpoint = %mountpoint.display(), "mounted");

    let signalled = runtime.block_on(async {
        tokio::select! {
            () = termination() => true,
            _ = ended => false,
        }
    });
    let report = runtime.block_on(core.shutdown(flush_deadline));
    tracing::info!(
        saved = report.saved,
        failed = report.failed.len(),
        "flushed dirty buffers"
    );
    if signalled {
        unmounter.unmount()?;
    }
    fuse_loop
        .join()
        .map_err(|_| io::Error::other("the FUSE loop panicked"))?
}

fn session_config(read_only: bool) -> fuser::Config {
    let mut options = fuser::Config::default();
    options.mount_options = vec![
        MountOption::FSName(FSNAME.into()),
        MountOption::Subtype(FSNAME.into()),
        MountOption::AutoUnmount,
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    if read_only {
        options.mount_options.push(MountOption::RO);
    }
    // allow_other: the workload runs as another user.
    options.acl = SessionACL::All;
    options.n_threads = Some(FUSE_LOOP_THREADS);
    options
}

async fn termination() {
    let (Ok(mut term), Ok(mut interrupt)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        tracing::warn!("cannot listen for signals; running until unmounted");
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = interrupt.recv() => {}
    }
}

/// A previous mount process died: its mount point answers ENOTCONN. Detach it lazily
/// (root), or ask `fusermount3 -u -z` (non-root).
fn clear_stale_mount(mountpoint: &Path) -> io::Result<()> {
    let Err(error) = std::fs::metadata(mountpoint) else {
        return Ok(());
    };
    if error.raw_os_error() != Some(libc::ENOTCONN) {
        return Ok(());
    }
    tracing::warn!(mountpoint = %mountpoint.display(), "clearing a stale mount");
    let path = CString::new(mountpoint.as_os_str().as_bytes())?;
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    if unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) } == 0 {
        return Ok(());
    }
    let status = std::process::Command::new(STALE_MOUNT_HELPER)
        .args(["-u", "-z"])
        .arg(mountpoint)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "could not clear the stale mount at {}",
            mountpoint.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_only_mount_asks_the_kernel_for_ro() {
        assert!(
            session_config(true)
                .mount_options
                .contains(&MountOption::RO)
        );
        assert!(
            !session_config(false)
                .mount_options
                .contains(&MountOption::RO)
        );
    }

    #[test]
    fn other_users_may_use_the_mount() {
        let options = session_config(false);
        assert_eq!(options.acl, SessionACL::All);
        assert!(options.mount_options.contains(&MountOption::AutoUnmount));
    }

    #[test]
    fn a_healthy_or_missing_mount_point_needs_no_clearing() {
        let folder = tempfile::tempdir().unwrap();
        clear_stale_mount(folder.path()).unwrap();
        clear_stale_mount(&folder.path().join("missing")).unwrap();
    }
}
