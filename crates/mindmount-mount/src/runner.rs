//! Linux only: mounts a `MountCore` with fuser and runs until SIGTERM/SIGINT or unmount.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use fuser::{MountOption, SessionACL};
use mindmount_client::Client;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::adapter::{FuseNotifier, Mindmount};
use crate::config::{EntryOwner, MountConfig};
use crate::core::{MountCore, ShutdownReport};

const FSNAME: &str = "mindmount";
/// Requests are dispatched to tokio at once, so one kernel-reading thread is enough.
const FUSE_LOOP_THREADS: usize = 1;
const UNMOUNT_HELPER: &str = "fusermount3";
/// After saving buffers, how long a signalled mount waits for its FUSE loop to end
/// (it ends once no process uses the detached mount any more).
const FUSE_LOOP_EXIT_WAIT: Duration = Duration::from_secs(5);
/// A mount still in use when it exits saves (or logs as unsaved) the writes made since
/// the first save pass, within this deadline, cut short so that the whole shutdown stays
/// within the flush deadline plus `FUSE_LOOP_EXIT_WAIT`.
const LATE_SAVE_DEADLINE: Duration = Duration::from_secs(2);
const FIRST_SAVE_PASS: &str = "flushed dirty buffers";
const LATE_SAVE_PASS: &str = "saved writes made after the first save pass";
const FORCED_EXIT: &str = "forced exit: a second signal stopped the shutdown";

/// The calling process's user and group (the default owner shown for entries).
pub fn process_owner() -> EntryOwner {
    // SAFETY: getuid/getgid cannot fail and have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    EntryOwner { uid, gid }
}

/// Mounts and blocks until a signal or an external unmount, then flushes dirty buffers.
/// Must be called outside any tokio runtime (it creates its own).
pub fn run(mountpoint: &Path, config: MountConfig, client: Client) -> io::Result<()> {
    clear_stale_mount(mountpoint)?;
    std::fs::create_dir_all(mountpoint)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("mindmount-mount")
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

    let filesystem = Mindmount::new(core.clone(), runtime.handle().clone());
    let session = fuser::Session::new(filesystem, mountpoint, &options)?;
    let _ = notifier_slot.set(session.notifier());
    // Started once the kernel session exists: its lines drop kernel caches.
    let feed = {
        let _context = runtime.enter();
        core.start_feed()
    };
    let (loop_ended, loop_end) = oneshot::channel::<()>();
    let fuse_loop = std::thread::Builder::new()
        .name("mindmount-fuse".into())
        .spawn(move || {
            let result = session.run();
            let _ = loop_ended.send(());
            result
        })?;
    tracing::info!(mountpoint = %mountpoint.display(), "mounted");

    let mut mounted = MountedSession {
        mountpoint,
        loop_end,
    };
    let ending = runtime.block_on(mounted.ending());
    let deadlines = Deadlines {
        flush: flush_deadline,
        signalled_at: Instant::now(),
    };
    let shutdown = runtime.block_on(shut_down_unless_forced(
        &core,
        &mut mounted,
        ending,
        deadlines,
        termination(),
    ));
    if matches!(shutdown, Shutdown::Completed(_)) {
        runtime.block_on(feed.stop());
    }
    match shutdown {
        Shutdown::Completed(FuseLoop::Ended) => fuse_loop
            .join()
            .map_err(|_| io::Error::other("the FUSE loop panicked"))?,
        Shutdown::Completed(FuseLoop::StillInUse) => {
            // Process exit closes /dev/fuse; the next start clears a stale mount.
            runtime.shutdown_background();
            Ok(())
        }
        Shutdown::Forced => {
            tracing::warn!(unsaved = core.dirty_buffer_count(), "{FORCED_EXIT}");
            runtime.shutdown_background();
            Err(io::Error::other(FORCED_EXIT))
        }
    }
}

/// What ended the mount's normal life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// SIGTERM or SIGINT.
    Signalled,
    /// Someone unmounted it; the FUSE loop has already ended.
    Unmounted,
}

/// Whether the FUSE loop ended before the process exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FuseLoop {
    Ended,
    /// A process still uses the detached mount; exit does not wait for it.
    StillInUse,
}

/// How the shutdown ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shutdown {
    /// Every step ran.
    Completed(FuseLoop),
    /// A second signal cut it short.
    Forced,
}

#[derive(Debug, Clone, Copy)]
struct Deadlines {
    /// The configured deadline of the first save pass.
    flush: Duration,
    /// When the shutdown started (a signal or an external unmount).
    signalled_at: Instant,
}

impl Deadlines {
    /// The late save pass gets what is left of the shutdown budget (flush deadline plus
    /// the loop wait), at most `LATE_SAVE_DEADLINE`. It always runs: with no time left it
    /// still logs every file it cannot save.
    fn late_budget(&self) -> Duration {
        Self::late_budget_after(self.flush, self.signalled_at.elapsed())
    }

    /// The late pass's budget once `elapsed` has passed since a shutdown with this `flush`
    /// deadline started.
    fn late_budget_after(flush: Duration, elapsed: Duration) -> Duration {
        LATE_SAVE_DEADLINE.min((flush + FUSE_LOOP_EXIT_WAIT).saturating_sub(elapsed))
    }
}

/// The part of `MountCore` the shutdown uses.
trait ShutdownCore {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport;
}

impl ShutdownCore for MountCore {
    async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        MountCore::shutdown(self, deadline).await
    }
}

/// The mounted FUSE session as the shutdown sees it.
trait Session {
    /// Lazy unmount: new lookups stop, open descriptors keep working and their
    /// close-time flush still saves. A failure is logged, not returned.
    fn detach_lazily(&mut self);
    /// Whether the FUSE loop ends within `wait`.
    async fn loop_ends_within(&mut self, wait: Duration) -> bool;
}

struct MountedSession<'a> {
    mountpoint: &'a Path,
    loop_end: oneshot::Receiver<()>,
}

impl MountedSession<'_> {
    async fn ending(&mut self) -> Ending {
        tokio::select! {
            () = termination() => Ending::Signalled,
            _ = &mut self.loop_end => Ending::Unmounted,
        }
    }
}

impl Session for MountedSession<'_> {
    fn detach_lazily(&mut self) {
        if let Err(error) = detach(self.mountpoint) {
            tracing::error!(%error, mountpoint = %self.mountpoint.display(), "could not detach the mount");
        }
    }

    /// Runs inside the runtime: a tokio timer built outside one panics ("no reactor running").
    async fn loop_ends_within(&mut self, wait: Duration) -> bool {
        tokio::time::timeout(wait, &mut self.loop_end).await.is_ok()
    }
}

/// Detaches a signalled mount, saves the open files, waits a bounded time for the FUSE
/// loop, and, when the mount is still in use, saves the writes made since the first pass.
async fn shut_down(
    core: &impl ShutdownCore,
    session: &mut impl Session,
    ending: Ending,
    deadlines: Deadlines,
) -> FuseLoop {
    if ending == Ending::Signalled {
        session.detach_lazily();
    }
    save_open_files(core, deadlines.flush).await;
    let fuse_loop = wait_for_fuse_loop(session, ending).await;
    if fuse_loop == FuseLoop::StillInUse {
        save_late_writes(core, deadlines.late_budget()).await;
    }
    fuse_loop
}

/// `shut_down`, unless `second_signal` comes first: an operator who signals again does not
/// want to wait out the deadlines (up to the flush deadline plus 5 s) for a dead server.
async fn shut_down_unless_forced(
    core: &impl ShutdownCore,
    session: &mut impl Session,
    ending: Ending,
    deadlines: Deadlines,
    second_signal: impl Future<Output = ()>,
) -> Shutdown {
    tokio::select! {
        fuse_loop = shut_down(core, session, ending, deadlines) => Shutdown::Completed(fuse_loop),
        () = second_signal => Shutdown::Forced,
    }
}

/// Uploads every dirty buffer within the configured deadline.
async fn save_open_files(core: &impl ShutdownCore, flush: Duration) {
    log_shutdown(&core.shutdown(flush).await, FIRST_SAVE_PASS);
}

/// A mount still in use does not block exit.
async fn wait_for_fuse_loop(session: &mut impl Session, ending: Ending) -> FuseLoop {
    // After an external unmount the loop has ended and its finished oneshot must not be
    // polled again.
    let ended = ending == Ending::Unmounted || session.loop_ends_within(FUSE_LOOP_EXIT_WAIT).await;
    if ended {
        tracing::info!("the FUSE loop ended");
        return FuseLoop::Ended;
    }
    tracing::warn!(
        wait = ?FUSE_LOOP_EXIT_WAIT,
        "the mount is still in use; exiting without waiting for it"
    );
    FuseLoop::StillInUse
}

/// Descriptors still open may have written since the first save pass: save those writes
/// now, or log each one as not saved.
async fn save_late_writes(core: &impl ShutdownCore, budget: Duration) {
    log_shutdown(&core.shutdown(budget).await, LATE_SAVE_PASS);
}

fn log_shutdown(report: &ShutdownReport, pass: &str) {
    tracing::info!(saved = report.saved, failed = report.failed.len(), "{pass}");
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
    use std::cell::RefCell;
    use std::rc::Rc;

    const FLUSH: Duration = Duration::from_secs(20);

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Event {
        Detach,
        Save(Duration),
        Wait(Duration),
    }

    type Events = Rc<RefCell<Vec<Event>>>;

    struct FakeCore(Events);

    impl ShutdownCore for FakeCore {
        async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
            self.0.borrow_mut().push(Event::Save(deadline));
            ShutdownReport::default()
        }
    }

    /// A core whose save never finishes: the server is gone and the deadline is far away.
    struct HangingCore;

    impl ShutdownCore for HangingCore {
        async fn shutdown(&self, _deadline: Duration) -> ShutdownReport {
            std::future::pending().await
        }
    }

    struct FakeSession {
        events: Events,
        loop_ends: bool,
    }

    impl Session for FakeSession {
        fn detach_lazily(&mut self) {
            self.events.borrow_mut().push(Event::Detach);
        }

        async fn loop_ends_within(&mut self, wait: Duration) -> bool {
            self.events.borrow_mut().push(Event::Wait(wait));
            self.loop_ends
        }
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// Runs `shut_down` against fakes, `signalled_ago` after the shutdown started (on a
    /// paused clock, so no real time passes), and returns its outcome and the calls it made.
    fn shut_down_with_fakes(
        ending: Ending,
        loop_ends: bool,
        signalled_ago: Duration,
    ) -> (FuseLoop, Vec<Event>) {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut session = FakeSession {
            events: events.clone(),
            loop_ends,
        };
        let paused_clock = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let outcome = paused_clock.block_on(async {
            let deadlines = Deadlines {
                flush: FLUSH,
                signalled_at: Instant::now(),
            };
            tokio::time::advance(signalled_ago).await;
            shut_down(&core, &mut session, ending, deadlines).await
        });
        let calls = events.borrow().clone();
        (outcome, calls)
    }

    #[test]
    fn a_signal_detaches_then_saves_then_waits_for_the_loop() {
        let (outcome, calls) = shut_down_with_fakes(Ending::Signalled, true, Duration::ZERO);
        assert_eq!(outcome, FuseLoop::Ended);
        assert_eq!(
            calls,
            [
                Event::Detach,
                Event::Save(FLUSH),
                Event::Wait(FUSE_LOOP_EXIT_WAIT)
            ]
        );
    }

    #[test]
    fn an_external_unmount_only_saves() {
        let (outcome, calls) = shut_down_with_fakes(Ending::Unmounted, false, Duration::ZERO);
        assert_eq!(outcome, FuseLoop::Ended);
        assert_eq!(calls, [Event::Save(FLUSH)]);
    }

    #[test]
    fn a_mount_still_in_use_saves_late_writes_after_the_wait() {
        let (outcome, calls) = shut_down_with_fakes(Ending::Signalled, false, Duration::ZERO);
        assert_eq!(outcome, FuseLoop::StillInUse);
        assert_eq!(
            calls,
            [
                Event::Detach,
                Event::Save(FLUSH),
                Event::Wait(FUSE_LOOP_EXIT_WAIT),
                Event::Save(LATE_SAVE_DEADLINE)
            ]
        );
    }

    #[test]
    fn the_late_pass_gets_only_what_is_left_of_the_budget() {
        let (_, calls) = shut_down_with_fakes(Ending::Signalled, false, Duration::from_secs(24));
        let Some(&Event::Save(late)) = calls.last() else {
            panic!("no late save pass: {calls:?}");
        };
        assert!(late <= Duration::from_secs(1), "late budget {late:?}");
        assert!(late > Duration::ZERO, "late budget {late:?}");
    }

    #[test]
    fn the_late_budget_never_runs_past_the_flush_deadline_plus_the_loop_wait() {
        for seconds in [0, 3, 22, 24, 25, 40] {
            let elapsed = Duration::from_secs(seconds);
            let budget = Deadlines::late_budget_after(FLUSH, elapsed);
            assert!(budget <= LATE_SAVE_DEADLINE, "{seconds}s: {budget:?}");
            let ends_at = elapsed + budget;
            assert!(
                ends_at <= (FLUSH + FUSE_LOOP_EXIT_WAIT).max(elapsed),
                "{seconds}s: {budget:?}"
            );
        }
        assert_eq!(
            Deadlines::late_budget_after(FLUSH, Duration::from_secs(3)),
            LATE_SAVE_DEADLINE
        );
        assert_eq!(
            Deadlines::late_budget_after(FLUSH, Duration::from_secs(40)),
            Duration::ZERO
        );
    }

    #[test]
    fn a_second_signal_cuts_a_hanging_shutdown_short() {
        let events = Events::default();
        let mut session = FakeSession {
            events: events.clone(),
            loop_ends: true,
        };
        let paused_clock = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let outcome = paused_clock.block_on(async {
            let deadlines = Deadlines {
                flush: FLUSH,
                signalled_at: Instant::now(),
            };
            let second_signal = tokio::time::sleep(Duration::from_secs(1));
            shut_down_unless_forced(
                &HangingCore,
                &mut session,
                Ending::Signalled,
                deadlines,
                second_signal,
            )
            .await
        });
        assert_eq!(outcome, Shutdown::Forced);
        assert_eq!(*events.borrow(), [Event::Detach]);
    }

    #[test]
    fn without_a_second_signal_the_shutdown_completes() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut session = FakeSession {
            events: events.clone(),
            loop_ends: true,
        };
        let outcome = test_runtime().block_on(async {
            let deadlines = Deadlines {
                flush: FLUSH,
                signalled_at: Instant::now(),
            };
            shut_down_unless_forced(
                &core,
                &mut session,
                Ending::Signalled,
                deadlines,
                std::future::pending(),
            )
            .await
        });
        assert_eq!(outcome, Shutdown::Completed(FuseLoop::Ended));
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
    fn waiting_for_a_busy_loop_times_out() {
        let (_still_running, loop_end) = oneshot::channel::<()>();
        let mut session = MountedSession {
            mountpoint: Path::new("/unused"),
            loop_end,
        };
        let wait = Duration::from_millis(50);
        let started = Instant::now();
        assert!(!test_runtime().block_on(session.loop_ends_within(wait)));
        assert!(started.elapsed() >= wait);
    }

    #[test]
    fn waiting_for_a_finished_loop_returns_at_once() {
        let (loop_ended, loop_end) = oneshot::channel::<()>();
        loop_ended.send(()).unwrap();
        let mut session = MountedSession {
            mountpoint: Path::new("/unused"),
            loop_end,
        };
        assert!(test_runtime().block_on(session.loop_ends_within(Duration::from_secs(5))));
    }

    #[test]
    fn a_healthy_or_missing_mount_point_needs_no_clearing() {
        let folder = tempfile::tempdir().unwrap();
        clear_stale_mount(folder.path()).unwrap();
        clear_stale_mount(&folder.path().join("missing")).unwrap();
    }
}
