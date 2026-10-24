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
const UNMOUNT_HELPER: &str = "fusermount3";
/// After saving buffers, how long a signalled mount waits for its FUSE loop to end
/// (it ends once no process uses the detached mount any more).
const FUSE_LOOP_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// A mount still in use when it exits saves (or logs as unsaved) the writes made since
/// the first save pass, within this deadline, cut short so that the whole shutdown stays
/// within the flush deadline plus `FUSE_LOOP_EXIT_WAIT`.
const LATE_SAVE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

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
    let session = fuser::Session::new(filesystem, mountpoint, &options)?;
    let _ = notifier_slot.set(session.notifier());
    let (loop_ended, mut ended) = tokio::sync::oneshot::channel::<()>();
    let fuse_loop = std::thread::Builder::new()
        .name("agent-fs-fuse".into())
        .spawn(move || {
            let result = session.run();
            let _ = loop_ended.send(());
            result
        })?;
    tracing::info!(mountpoint = %mountpoint.display(), "mounted");

    let ending = runtime.block_on(async {
        tokio::select! {
            () = termination() => Ending::Signalled,
            _ = &mut ended => Ending::Unmounted,
        }
    });
    let signalled_at = std::time::Instant::now();
    for step in shutdown_steps(ending) {
        match step {
            Step::Detach => {
                if let Err(error) = detach(mountpoint) {
                    tracing::error!(%error, mountpoint = %mountpoint.display(), "could not detach the mount");
                }
            }
            Step::SaveBuffers => {
                let report = runtime.block_on(core.shutdown(flush_deadline));
                tracing::info!(
                    saved = report.saved,
                    failed = report.failed.len(),
                    "flushed dirty buffers"
                );
            }
            Step::AwaitLoop => {
                // A finished oneshot must not be polled again.
                let finished = ending == Ending::Unmounted
                    || loop_ended_within(&runtime, &mut ended, FUSE_LOOP_EXIT_WAIT);
                if !finished {
                    // Process exit closes /dev/fuse; the next start clears a stale mount.
                    tracing::warn!(
                        wait = ?FUSE_LOOP_EXIT_WAIT,
                        "the mount is still in use; exiting without waiting for it"
                    );
                    // Descriptors still open may have written since the save pass: save
                    // those writes now, or log each one as not saved.
                    let late_deadline = late_save_deadline(flush_deadline, signalled_at.elapsed());
                    let report = runtime.block_on(core.shutdown(late_deadline));
                    tracing::info!(
                        saved = report.saved,
                        failed = report.failed.len(),
                        "saved writes made after the first save pass"
                    );
                    runtime.shutdown_background();
                    return Ok(());
                }
                tracing::info!("the FUSE loop ended");
            }
        }
    }
    fuse_loop
        .join()
        .map_err(|_| io::Error::other("the FUSE loop panicked"))?
}

/// The late save pass gets what is left of the shutdown budget (flush deadline plus the
/// loop wait), at most `LATE_SAVE_DEADLINE`. It always runs: with no time left it still
/// logs every file it cannot save.
fn late_save_deadline(
    flush_deadline: std::time::Duration,
    since_signal: std::time::Duration,
) -> std::time::Duration {
    LATE_SAVE_DEADLINE.min((flush_deadline + FUSE_LOOP_EXIT_WAIT).saturating_sub(since_signal))
}

/// Waits at most `wait` for the FUSE loop to report its end. The timer is created inside
/// the runtime: a tokio timer built outside one panics ("no reactor running").
fn loop_ended_within(
    runtime: &tokio::runtime::Runtime,
    ended: &mut tokio::sync::oneshot::Receiver<()>,
    wait: std::time::Duration,
) -> bool {
    runtime.block_on(async { tokio::time::timeout(wait, ended).await.is_ok() })
}

/// What ended the mount's normal life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// SIGTERM or SIGINT.
    Signalled,
    /// Someone unmounted it; the FUSE loop has already ended.
    Unmounted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Lazy unmount: new lookups stop, open descriptors keep working and their
    /// close-time flush still saves.
    Detach,
    /// Upload every dirty buffer within the configured deadline.
    SaveBuffers,
    /// Wait a bounded time for the FUSE loop; a mount still in use does not block exit.
    AwaitLoop,
}

fn shutdown_steps(ending: Ending) -> &'static [Step] {
    match ending {
        Ending::Signalled => &[Step::Detach, Step::SaveBuffers, Step::AwaitLoop],
        Ending::Unmounted => &[Step::SaveBuffers, Step::AwaitLoop],
    }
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

/// A previous mount process died: its mount point answers ENOTCONN.
fn clear_stale_mount(mountpoint: &Path) -> io::Result<()> {
    let Err(error) = std::fs::metadata(mountpoint) else {
        return Ok(());
    };
    if error.raw_os_error() != Some(libc::ENOTCONN) {
        return Ok(());
    }
    tracing::warn!(mountpoint = %mountpoint.display(), "clearing a stale mount");
    detach(mountpoint)
}

/// Unmounts lazily: directly (root), or through `fusermount3 -u -z` (non-root).
fn detach(mountpoint: &Path) -> io::Result<()> {
    let path = CString::new(mountpoint.as_os_str().as_bytes())?;
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    if unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) } == 0 {
        return Ok(());
    }
    let status = std::process::Command::new(UNMOUNT_HELPER)
        .args(["-u", "-z"])
        .arg(mountpoint)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "could not detach the mount at {}",
            mountpoint.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_late_save_pass_fits_in_the_shutdown_budget() {
        let flush = Duration::from_secs(20);
        assert_eq!(
            late_save_deadline(flush, Duration::from_secs(3)),
            LATE_SAVE_DEADLINE
        );
        assert_eq!(
            late_save_deadline(flush, Duration::from_secs(24)),
            Duration::from_secs(1)
        );
        assert_eq!(
            late_save_deadline(flush, Duration::from_secs(40)),
            Duration::ZERO
        );
    }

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
    fn a_signal_detaches_before_saving_and_waits_last() {
        assert_eq!(
            shutdown_steps(Ending::Signalled),
            [Step::Detach, Step::SaveBuffers, Step::AwaitLoop]
        );
    }

    #[test]
    fn an_external_unmount_only_saves() {
        assert_eq!(
            shutdown_steps(Ending::Unmounted),
            [Step::SaveBuffers, Step::AwaitLoop]
        );
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn waiting_for_a_busy_loop_outside_a_runtime_times_out_without_panicking() {
        let runtime = test_runtime();
        let (_still_running, mut ended) = tokio::sync::oneshot::channel::<()>();
        let wait = std::time::Duration::from_millis(50);
        let started = std::time::Instant::now();
        assert!(!loop_ended_within(&runtime, &mut ended, wait));
        assert!(started.elapsed() >= wait);
    }

    #[test]
    fn waiting_for_a_finished_loop_returns_at_once() {
        let runtime = test_runtime();
        let (loop_ended, mut ended) = tokio::sync::oneshot::channel::<()>();
        loop_ended.send(()).unwrap();
        assert!(loop_ended_within(
            &runtime,
            &mut ended,
            std::time::Duration::from_secs(5)
        ));
    }

    #[test]
    fn a_healthy_or_missing_mount_point_needs_no_clearing() {
        let folder = tempfile::tempdir().unwrap();
        clear_stale_mount(folder.path()).unwrap();
        clear_stale_mount(&folder.path().join("missing")).unwrap();
    }
}
