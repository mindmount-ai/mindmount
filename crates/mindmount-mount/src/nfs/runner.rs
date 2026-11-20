//! Serves a `MountCore` over NFS on loopback and mounts it with the system's NFS client
//! (spec "The runner"), until a signal or an external `umount`. The shutdown keeps the FUSE
//! runner's order: unmount, save every open file, save what came in meanwhile, stop.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use mindmount_client::Client;
use mindmount_nfs::tcp::{NFSTcp, NFSTcpListener};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::mount_table::{self, AtMountPoint};
use super::options::{LOOPBACK, export_name, mount_options, mount_source};
use super::{NfsMount, open_files};
use crate::config::{MountConfig, Os};
use crate::core::{MountCore, ShutdownReport};
use crate::feed::FeedTask;
use crate::notify::NoopNotifier;
use crate::shutdown_order::ShutdownCore;

/// How often the runner looks for its mount in the mount table: an `umount` does not
/// always send the MOUNT protocol's `UMNT`, so the table is the only sure sign.
const MOUNT_TABLE_POLL: Duration = Duration::from_secs(1);
/// How many times, a poll apart, the runner looks for its new mount in the table.
const LISTED_CHECKS: usize = 3;
/// How often a signalled runner tries again to unmount a busy macOS mount.
const BUSY_RETRY: Duration = Duration::from_secs(1);
/// `umount -f` of a dead or busy NFS mount can hang.
const FORCED_UNMOUNT_LIMIT: Duration = Duration::from_secs(5);
/// How long a bounded command is left between checks of whether it ended.
const BOUNDED_COMMAND_POLL: Duration = Duration::from_millis(20);
/// A loopback port that is not listening refuses at once; this only bounds a strange host.
const PORT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const MOUNT_NFS: &str = "/sbin/mount_nfs";
const MACOS_UMOUNT: &str = "/sbin/umount";
const LINUX_MOUNT: &str = "mount";
const LINUX_UMOUNT: &str = "umount";
/// Where Linux distributions install the NFS mount helper (`nfs-common`, `nfs-utils`).
const LINUX_NFS_HELPERS: [&str; 2] = ["/sbin/mount.nfs", "/usr/sbin/mount.nfs"];
/// How `mount` (util-linux) and the kernel say that the caller may not mount.
const PERMISSION_DENIED: [&str; 3] = ["Operation not permitted", "only root", "must be superuser"];
/// How macOS's `umount` says that programs still use the mount (`EBUSY`).
const BUSY: &str = "Resource busy";
const MOUNT_IN_USE: &str =
    "the mount is in use; close the programs using it, or press Ctrl-C again";
const FIRST_SAVE_PASS: &str = "saved open files";
const LATE_SAVE_PASS: &str = "saved writes made during the first save pass";
const FORCED_EXIT: &str = "forced exit: a second signal stopped the shutdown";
const SERVER_STOPPED: &str = "the NFS server stopped; the mount was unmounted";

/// Checks the mount table at `mountpoint` (spec "The runner", start-up), clears a stale
/// mount of a dead process, and creates the folder. Returns the mount point as the kernel
/// will list it. The CLI calls it before its own checks of the folder: touching a dead
/// loopback mount hangs until the soft timeout.
pub fn prepare(mountpoint: &Path) -> io::Result<PathBuf> {
    let os = Os::current();
    let mountpoint = as_listed(mountpoint)?;
    let at = mount_table::at_mount_point(&mount_table::read()?, &mountpoint);
    match start_decision(at, &mountpoint, port_answers) {
        Start::Go => {}
        Start::ClearStale => {
            tracing::warn!(mountpoint = %mountpoint.display(), "clearing a stale mount");
            let output = run_bounded(
                unmount_command(os, UnmountKind::Forced, &mountpoint),
                FORCED_UNMOUNT_LIMIT,
            )?;
            if !output.status.success() {
                return Err(io::Error::other(format!(
                    "could not clear the stale mount at {}: {}",
                    mountpoint.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
        Start::Refuse(message) => return Err(io::Error::other(message)),
    }
    std::fs::create_dir_all(&mountpoint)?;
    // Nothing is mounted there now, so the folder can be touched. The mount command
    // resolves the whole path (a symlink as the last name, `..`, another case on APFS), and
    // the table lists that spelling.
    mountpoint.canonicalize()
}

/// Mounts and blocks until a signal or an external unmount, then saves the open files.
/// Must be called outside any tokio runtime (it creates its own).
pub fn run(mountpoint: &Path, config: MountConfig, client: Client) -> io::Result<()> {
    let os = Os::current();
    let mountpoint = prepare(mountpoint)?;
    open_files::raise(os);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("mindmount-mount")
        .build()?;
    let flush_deadline = config.shutdown_flush_deadline;
    let save_idle = config.nfs_save_idle;
    let attr_ttl = config.attr_ttl;
    let read_only = config.read_only;
    let core = {
        let _context = runtime.enter();
        // NFS has no push invalidation: the client's attribute cache expires on its own.
        MountCore::new(config, client, Arc::new(NoopNotifier))?
    };
    let nfs = NfsMount::new(core.clone(), save_idle);

    let outcome = runtime.block_on(async {
        // Before the mount exists: a signal from then on goes through the shutdown order
        // rather than killing the process under a live mount.
        let mut signals = TerminationSignals::new();
        let feed = core.start_feed();
        let mut listener = NFSTcpListener::bind(&format!("{LOOPBACK}:0"), nfs.clone()).await?;
        let port = listener.get_listen_port();
        listener.with_export_name(export_name(port));
        let (server_stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(listener.handle_until(async {
            let _ = stopped.await;
        }));
        let mut mount = LoopbackMount {
            os,
            mountpoint: mountpoint.clone(),
            port,
            options: mount_options(os, port, attr_ttl, read_only),
            feed: Some(feed),
            server_stop: Some(server_stop),
            server: Some(server),
        };
        mount_and_serve(&nfs, &mut mount, &mut signals, flush_deadline).await
    });
    match outcome? {
        Outcome::Completed => Ok(()),
        Outcome::ServerStopped => Err(io::Error::other(SERVER_STOPPED)),
        Outcome::NotListed => Err(io::Error::other(format!(
            "mounted, but the mount table does not list it at {}",
            mountpoint.display()
        ))),
        Outcome::Forced => {
            tracing::warn!(unsaved = core.dirty_buffer_count(), "{FORCED_EXIT}");
            runtime.shutdown_background();
            Err(io::Error::other(FORCED_EXIT))
        }
    }
}

/// How the runner ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Every shutdown step ran.
    Completed,
    /// The NFS server ended on its own; every shutdown step ran after it.
    ServerStopped,
    /// A second signal cut the shutdown short.
    Forced,
    /// The mount command succeeded but the table never listed the mount where the runner
    /// looks: it was unmounted again rather than left without a server once the runner,
    /// taking it for unmounted, stopped.
    NotListed,
}

/// What a signalled unmount found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unmount {
    /// Unmounted, or failed in a way that waiting does not fix (logged).
    Done,
    /// macOS refused: programs still use the mount (`EBUSY`).
    Busy,
}

/// A second signal came while the runner waited.
struct SecondSignal;

/// The mounted file system and its server, as the runner sees them.
trait Mounted {
    /// Runs the mount command, once the server listens.
    async fn mount(&mut self) -> io::Result<()>;
    /// Whether the mount table lists this mount at the mount point.
    fn listed(&self) -> bool;
    /// Unmounts at a signal: lazily on Linux (as the FUSE runner detaches), plainly on
    /// macOS, which refuses while programs use the mount. The client sends its dirty pages
    /// meanwhile, and the server takes them.
    async fn unmount(&mut self) -> Unmount;
    /// After a second signal: `umount -f` on macOS, bounded, so no dead mount is left
    /// behind; on Linux `umount -l` only while the table still lists the mount (no unmount
    /// ran yet), since a first unmount already detached it.
    async fn force_unmount(&mut self);
    /// Completes once the mount left the mount table.
    async fn left_the_table(&mut self);
    /// Completes once the mount left the mount table, or the NFS server ended on its own
    /// (otherwise it ends only at `stop_serving`), and says which.
    async fn ended(&mut self) -> Ending;
    /// Stops the change feed and the server.
    async fn stop_serving(&mut self);
}

/// SIGINT and SIGTERM.
trait Signals {
    async fn next(&mut self);
}

/// Mounts, confirms the table lists the mount, then serves until stopped. Signals that
/// come while the mount command runs are counted, not lost: one leads to the normal
/// shutdown once the mount is up, two force exit.
async fn mount_and_serve(
    core: &impl ShutdownCore,
    mount: &mut impl Mounted,
    signals: &mut impl Signals,
    flush: Duration,
) -> io::Result<Outcome> {
    let signalled = match mount_counting_signals(mount, signals).await {
        Ok(count) => count,
        Err(error) => {
            mount.stop_serving().await;
            return Err(error);
        }
    };
    if !confirm_listed(mount).await {
        let _ = mount.unmount().await;
        mount.stop_serving().await;
        return Ok(Outcome::NotListed);
    }
    Ok(match signalled {
        0 => serve_until_stopped(core, mount, signals, flush).await,
        1 => shut_down(core, mount, signals, flush, Ending::Signalled).await,
        _ => {
            mount.force_unmount().await;
            Outcome::Forced
        }
    })
}

/// The mount command's result, and how many signals came while it ran. The command is
/// never cut short: it may already have mounted.
async fn mount_counting_signals(
    mount: &mut impl Mounted,
    signals: &mut impl Signals,
) -> io::Result<usize> {
    let mut count = 0;
    let mounting = mount.mount();
    tokio::pin!(mounting);
    loop {
        tokio::select! {
            result = &mut mounting => return result.map(|()| count),
            () = signals.next() => count += 1,
        }
    }
}

/// Whether the table lists the mount within a few looks.
async fn confirm_listed(mount: &impl Mounted) -> bool {
    for _ in 1..LISTED_CHECKS {
        if mount.listed() {
            return true;
        }
        tokio::time::sleep(MOUNT_TABLE_POLL).await;
    }
    mount.listed()
}

/// What ended the mount's normal life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// SIGTERM or SIGINT.
    Signalled,
    /// Someone unmounted it.
    Unmounted,
    /// The NFS server ended on its own: the mount would answer nothing, so it goes as at
    /// a signal.
    ServerEnded,
}

/// Serves until a signal, an external unmount or the server's end, then shuts down.
async fn serve_until_stopped(
    core: &impl ShutdownCore,
    mount: &mut impl Mounted,
    signals: &mut impl Signals,
    flush: Duration,
) -> Outcome {
    let ending = tokio::select! {
        () = signals.next() => Ending::Signalled,
        ending = mount.ended() => ending,
    };
    match shut_down(core, mount, signals, flush, ending).await {
        Outcome::Completed if ending == Ending::ServerEnded => Outcome::ServerStopped,
        outcome => outcome,
    }
}

/// The shutdown order: unmount (unless someone else did), save every open file within
/// `flush`, save what came in meanwhile within what is left of it, stop the feed and the
/// server. A second signal at any step forces exit; by the last step the mount is gone, so
/// nothing is left to force.
async fn shut_down(
    core: &impl ShutdownCore,
    mount: &mut impl Mounted,
    signals: &mut impl Signals,
    flush: Duration,
    ending: Ending,
) -> Outcome {
    if ending != Ending::Unmounted && unmount_unless_forced(mount, signals).await.is_err() {
        mount.force_unmount().await;
        return Outcome::Forced;
    }
    tokio::select! {
        () = save_open_files(core, flush) => {}
        () = signals.next() => {
            mount.force_unmount().await;
            return Outcome::Forced;
        }
    }
    tokio::select! {
        () = mount.stop_serving() => Outcome::Completed,
        () = signals.next() => Outcome::Forced,
    }
}

/// Unmounts; a busy mount keeps being served and is tried again until it unmounts, someone
/// unmounts it, or a second signal comes. The unmount command itself is not waited out
/// either: a macOS `umount` pushing dirty pages to a slow server can take long.
async fn unmount_unless_forced(
    mount: &mut impl Mounted,
    signals: &mut impl Signals,
) -> Result<(), SecondSignal> {
    let mut told = false;
    loop {
        let answer = tokio::select! {
            answer = mount.unmount() => answer,
            () = signals.next() => return Err(SecondSignal),
        };
        if answer == Unmount::Done {
            return Ok(());
        }
        if !told {
            tracing::warn!("{MOUNT_IN_USE}");
            told = true;
        }
        tokio::select! {
            () = signals.next() => return Err(SecondSignal),
            () = mount.left_the_table() => return Ok(()),
            () = tokio::time::sleep(BUSY_RETRY) => {}
        }
    }
}

/// The core's shutdown, as on FUSE: every write session saved within `flush`, then a late
/// pass for sessions that `WRITE`s arriving during the first one opened, within what is
/// left. The late pass always runs: with no time left it still logs every unsaved file.
async fn save_open_files(core: &impl ShutdownCore, flush: Duration) {
    let started = Instant::now();
    log_shutdown(&core.shutdown(flush).await, FIRST_SAVE_PASS);
    let left = flush.saturating_sub(started.elapsed());
    log_shutdown(&core.shutdown(left).await, LATE_SAVE_PASS);
}

fn log_shutdown(report: &ShutdownReport, pass: &str) {
    tracing::info!(saved = report.saved, failed = report.failed.len(), "{pass}");
}

/// What the start-up does about the mount table's entry at the mount point.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Start {
    Go,
    /// A loopback NFS mount whose server is gone: a dead process's.
    ClearStale,
    Refuse(String),
}

fn start_decision(
    at: AtMountPoint,
    mountpoint: &Path,
    port_answers: impl FnOnce(u16) -> bool,
) -> Start {
    match at {
        AtMountPoint::Nothing => Start::Go,
        AtMountPoint::LoopbackNfs { port } if port_answers(port) => {
            Start::Refuse(format!("already mounted at {}", mountpoint.display()))
        }
        AtMountPoint::LoopbackNfs { .. } => Start::ClearStale,
        AtMountPoint::Other { description } => Start::Refuse(format!(
            "{} is already a mount point: {description}",
            mountpoint.display()
        )),
    }
}

/// Whether a server listens on this loopback port.
fn port_answers(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, PORT_PROBE_TIMEOUT).is_ok()
}

/// The absolute path with its parent's symlinks resolved, as the mount table lists a mount
/// point (macOS's `/tmp` is `/private/tmp`). The mount point itself is never touched.
fn as_listed(mountpoint: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(mountpoint)?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(path);
    };
    match parent.canonicalize() {
        Ok(parent) => Ok(parent.join(name)),
        // No parent yet: nothing can be mounted there.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error),
    }
}

/// Which unmount a command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnmountKind {
    /// At a signal: lazy on Linux, plain on macOS.
    Signalled,
    /// A stale mount at start-up, or a second signal: lazy on Linux, forced on macOS.
    Forced,
}

fn unmount_command(os: Os, kind: UnmountKind, mountpoint: &Path) -> Command {
    let (program, flag) = match (os, kind) {
        (Os::Linux, _) => (LINUX_UMOUNT, Some("-l")),
        (Os::MacOs, UnmountKind::Signalled) => (MACOS_UMOUNT, None),
        (Os::MacOs, UnmountKind::Forced) => (MACOS_UMOUNT, Some("-f")),
    };
    let mut command = Command::new(program);
    command.args(flag).arg(mountpoint);
    command
}

fn mount_command(os: Os, options: &str, source: &str, mountpoint: &Path) -> Command {
    let mut command = match os {
        Os::MacOs => Command::new(MOUNT_NFS),
        Os::Linux => {
            let mut command = Command::new(LINUX_MOUNT);
            command.args(["-t", "nfs"]);
            command
        }
    };
    command.args(["-o", options, source]).arg(mountpoint);
    command
}

/// What a failed mount prints, with what is missing on Linux: the privilege
/// (`CAP_SYS_ADMIN`: there are no rootless NFS mounts) or the `mount.nfs` helper.
fn mount_failure(os: Os, stderr: &str, helper_installed: bool) -> String {
    let stderr = stderr.trim();
    match os {
        Os::MacOs => format!("mount_nfs failed: {stderr}"),
        Os::Linux => {
            let mut message = format!("mount -t nfs failed: {stderr}");
            if PERMISSION_DENIED.iter().any(|text| stderr.contains(text)) {
                message.push_str("; needs root or CAP_SYS_ADMIN");
            }
            if !helper_installed {
                message.push_str("; install nfs-common (mount.nfs)");
            }
            message
        }
    }
}

fn nfs_helper_installed() -> bool {
    LINUX_NFS_HELPERS
        .iter()
        .any(|helper| Path::new(helper).exists())
}

/// What a signalled unmount's command answered.
fn unmount_outcome(os: Os, mountpoint: &Path, result: io::Result<Output>) -> Unmount {
    let error = match result {
        Ok(output) if output.status.success() => return Unmount::Done,
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        Err(error) => error.to_string(),
    };
    if os == Os::MacOs && error.contains(BUSY) {
        return Unmount::Busy;
    }
    tracing::error!(%error, mountpoint = %mountpoint.display(), "could not unmount");
    Unmount::Done
}

/// Runs `command`, killing it after `limit`.
fn run_bounded(mut command: Command, limit: Duration) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = std::time::Instant::now() + limit;
    while child.try_wait()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{} did not finish within {limit:?}",
                    command.get_program().display()
                ),
            ));
        }
        std::thread::sleep(BOUNDED_COMMAND_POLL);
    }
    child.wait_with_output()
}

/// A command run off the runtime's workers, which keep serving the NFS requests the
/// command causes (a mount's first `GETATTR`, an unmount's dirty pages).
async fn output_off_the_runtime(mut command: Command) -> io::Result<Output> {
    tokio::task::spawn_blocking(move || command.output())
        .await
        .map_err(io::Error::other)?
}

struct LoopbackMount {
    os: Os,
    mountpoint: PathBuf,
    port: u16,
    options: String,
    feed: Option<FeedTask>,
    server_stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<io::Result<()>>>,
}

impl Mounted for LoopbackMount {
    /// `mount_nfs` (macOS) or `mount -t nfs` (Linux).
    async fn mount(&mut self) -> io::Result<()> {
        let source = mount_source(self.port);
        let command = mount_command(self.os, &self.options, &source, &self.mountpoint);
        let stderr = match output_off_the_runtime(command).await {
            Ok(output) if output.status.success() => {
                tracing::info!(mountpoint = %self.mountpoint.display(), port = self.port, "mounted");
                return Ok(());
            }
            Ok(output) => String::from_utf8_lossy(&output.stderr).into_owned(),
            Err(error) => error.to_string(),
        };
        Err(io::Error::other(mount_failure(
            self.os,
            &stderr,
            nfs_helper_installed(),
        )))
    }

    fn listed(&self) -> bool {
        listed(&self.mountpoint, self.port)
    }

    async fn unmount(&mut self) -> Unmount {
        let command = unmount_command(self.os, UnmountKind::Signalled, &self.mountpoint);
        let result = output_off_the_runtime(command).await;
        unmount_outcome(self.os, &self.mountpoint, result)
    }

    async fn force_unmount(&mut self) {
        if self.os == Os::Linux && !self.listed() {
            return;
        }
        let command = unmount_command(self.os, UnmountKind::Forced, &self.mountpoint);
        let result =
            tokio::task::spawn_blocking(move || run_bounded(command, FORCED_UNMOUNT_LIMIT))
                .await
                .map_err(io::Error::other)
                .flatten();
        match result {
            Ok(output) if output.status.success() => {
                tracing::warn!("forced unmount: writes the NFS client had not sent are lost");
            }
            Ok(output) => tracing::error!(
                error = %String::from_utf8_lossy(&output.stderr).trim(),
                "the forced unmount failed"
            ),
            Err(error) => tracing::error!(%error, "the forced unmount failed"),
        }
    }

    async fn left_the_table(&mut self) {
        left_the_table(&self.mountpoint, self.port).await;
    }

    async fn ended(&mut self) -> Ending {
        tokio::select! {
            () = left_the_table(&self.mountpoint, self.port) => Ending::Unmounted,
            () = server_ended(&mut self.server) => Ending::ServerEnded,
        }
    }

    async fn stop_serving(&mut self) {
        if let Some(feed) = self.feed.take() {
            feed.stop().await;
        }
        if let Some(stop) = self.server_stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            match server.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::error!(%error, "the NFS server failed"),
                Err(error) => tracing::error!(%error, "the NFS server task failed"),
            }
        }
    }
}

/// Whether this server's mount is the one at the mount point. An unreadable table counts as
/// listed: the runner keeps serving rather than stop under a live mount.
fn listed(mountpoint: &Path, port: u16) -> bool {
    match mount_table::read() {
        Ok(entries) => {
            mount_table::at_mount_point(&entries, mountpoint) == AtMountPoint::LoopbackNfs { port }
        }
        Err(error) => {
            tracing::warn!(%error, "cannot read the mount table");
            true
        }
    }
}

async fn left_the_table(mountpoint: &Path, port: u16) {
    loop {
        tokio::time::sleep(MOUNT_TABLE_POLL).await;
        if !listed(mountpoint, port) {
            return;
        }
    }
}

/// Completes once the server task ends, logging why, and takes it; pending without one.
async fn server_ended(server: &mut Option<JoinHandle<io::Result<()>>>) {
    let Some(task) = server.as_mut() else {
        return std::future::pending().await;
    };
    let result = task.await;
    *server = None;
    match result {
        Ok(Ok(())) => tracing::error!("the NFS server stopped; unmounting"),
        Ok(Err(error)) => tracing::error!(%error, "the NFS server failed; unmounting"),
        Err(error) => tracing::error!(%error, "the NFS server task failed; unmounting"),
    }
}

struct TerminationSignals(Option<(Signal, Signal)>);

impl TerminationSignals {
    fn new() -> Self {
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(term), Ok(interrupt)) => Self(Some((term, interrupt))),
            _ => {
                tracing::warn!("cannot listen for signals; running until unmounted");
                Self(None)
            }
        }
    }
}

impl Signals for TerminationSignals {
    async fn next(&mut self) {
        let Some((term, interrupt)) = &mut self.0 else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::ffi::OsStr;
    use std::rc::Rc;

    use tokio::sync::mpsc;

    use super::*;

    const FLUSH: Duration = Duration::from_secs(20);

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Event {
        Mount,
        Unmount,
        ForceUnmount,
        Save(Duration),
        Stop,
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

    struct FakeMount {
        events: Events,
        /// What each unmount answers, in turn; `Done` once they run out.
        unmounts: VecDeque<Unmount>,
        /// Whether someone unmounted it (it is not in the mount table).
        left: bool,
        /// Whether the table lists it once mounted.
        listed: bool,
        /// Whether the mount command fails.
        mount_fails: bool,
        /// How long the mount and each unmount command take.
        mount_takes: Duration,
        unmount_takes: Duration,
        /// Whether stopping the feed and the server never finishes.
        stop_hangs: bool,
        /// Whether the server ends on its own.
        server_ends: bool,
    }

    impl FakeMount {
        fn new(events: &Events) -> Self {
            FakeMount {
                events: events.clone(),
                unmounts: VecDeque::new(),
                left: false,
                listed: true,
                mount_fails: false,
                mount_takes: Duration::ZERO,
                unmount_takes: Duration::ZERO,
                stop_hangs: false,
                server_ends: false,
            }
        }
    }

    impl Mounted for FakeMount {
        async fn mount(&mut self) -> io::Result<()> {
            self.events.borrow_mut().push(Event::Mount);
            tokio::time::sleep(self.mount_takes).await;
            if self.mount_fails {
                return Err(io::Error::other("mount -t nfs failed: refused"));
            }
            Ok(())
        }

        fn listed(&self) -> bool {
            self.listed
        }

        async fn unmount(&mut self) -> Unmount {
            self.events.borrow_mut().push(Event::Unmount);
            tokio::time::sleep(self.unmount_takes).await;
            self.unmounts.pop_front().unwrap_or(Unmount::Done)
        }

        async fn force_unmount(&mut self) {
            self.events.borrow_mut().push(Event::ForceUnmount);
        }

        async fn left_the_table(&mut self) {
            if !self.left {
                std::future::pending::<()>().await;
            }
        }

        async fn ended(&mut self) -> Ending {
            if std::mem::take(&mut self.server_ends) {
                return Ending::ServerEnded;
            }
            self.left_the_table().await;
            Ending::Unmounted
        }

        async fn stop_serving(&mut self) {
            self.events.borrow_mut().push(Event::Stop);
            if self.stop_hangs {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Signals sent through a channel; none pending while the sender lives.
    struct FakeSignals(mpsc::UnboundedReceiver<()>);

    impl Signals for FakeSignals {
        async fn next(&mut self) {
            if self.0.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
        }
    }

    fn queued_signals(count: usize) -> (mpsc::UnboundedSender<()>, FakeSignals) {
        let (send, receive) = mpsc::unbounded_channel();
        for _ in 0..count {
            send.send(()).unwrap();
        }
        (send, FakeSignals(receive))
    }

    /// The program and arguments of a command.
    fn command_line(command: &Command) -> Vec<&OsStr> {
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .collect()
    }

    /// A runtime whose clock moves only when every task waits, so no real time passes.
    fn paused_clock() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
    }

    #[test]
    fn a_signal_unmounts_then_saves_then_stops() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut mount = FakeMount::new(&events);
        let (_sender, mut signals) = queued_signals(1);
        let outcome =
            paused_clock().block_on(serve_until_stopped(&core, &mut mount, &mut signals, FLUSH));
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(
            *events.borrow(),
            [
                Event::Unmount,
                Event::Save(FLUSH),
                Event::Save(FLUSH),
                Event::Stop
            ]
        );
    }

    #[test]
    fn an_external_umount_only_saves() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut mount = FakeMount {
            left: true,
            ..FakeMount::new(&events)
        };
        let (_sender, mut signals) = queued_signals(0);
        let outcome =
            paused_clock().block_on(serve_until_stopped(&core, &mut mount, &mut signals, FLUSH));
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(
            *events.borrow(),
            [Event::Save(FLUSH), Event::Save(FLUSH), Event::Stop]
        );
    }

    #[test]
    fn a_server_that_ends_unmounts_then_saves_then_stops() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut mount = FakeMount {
            server_ends: true,
            ..FakeMount::new(&events)
        };
        let (_sender, mut signals) = queued_signals(0);
        let outcome =
            paused_clock().block_on(serve_until_stopped(&core, &mut mount, &mut signals, FLUSH));
        assert_eq!(outcome, Outcome::ServerStopped);
        assert_eq!(
            *events.borrow(),
            [
                Event::Unmount,
                Event::Save(FLUSH),
                Event::Save(FLUSH),
                Event::Stop
            ]
        );
    }

    #[test]
    fn the_late_pass_gets_what_is_left_of_the_flush_deadline() {
        struct SlowCore(Events);
        impl ShutdownCore for SlowCore {
            async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
                self.0.borrow_mut().push(Event::Save(deadline));
                tokio::time::sleep(Duration::from_secs(15)).await;
                ShutdownReport::default()
            }
        }
        let events = Events::default();
        let core = SlowCore(events.clone());
        paused_clock().block_on(save_open_files(&core, FLUSH));
        assert_eq!(
            *events.borrow(),
            [Event::Save(FLUSH), Event::Save(Duration::from_secs(5))]
        );
    }

    #[test]
    fn a_busy_macos_unmount_keeps_serving() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut mount = FakeMount {
            unmounts: VecDeque::from([Unmount::Busy; 100]),
            ..FakeMount::new(&events)
        };
        let (_sender, mut signals) = queued_signals(1);
        let still_serving = paused_clock().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(30),
                serve_until_stopped(&core, &mut mount, &mut signals, FLUSH),
            )
            .await
        });
        assert!(
            still_serving.is_err(),
            "the runner stopped: {still_serving:?}"
        );
        let calls = events.borrow();
        assert!(calls.len() > 1, "a busy mount is tried again: {calls:?}");
        assert!(
            calls.iter().all(|call| *call == Event::Unmount),
            "{calls:?}"
        );
    }

    #[test]
    fn a_busy_mount_shuts_down_once_it_unmounts() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let mut mount = FakeMount {
            unmounts: VecDeque::from([Unmount::Busy, Unmount::Busy]),
            ..FakeMount::new(&events)
        };
        let (_sender, mut signals) = queued_signals(1);
        let outcome =
            paused_clock().block_on(serve_until_stopped(&core, &mut mount, &mut signals, FLUSH));
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(
            *events.borrow(),
            [
                Event::Unmount,
                Event::Unmount,
                Event::Unmount,
                Event::Save(FLUSH),
                Event::Save(FLUSH),
                Event::Stop
            ]
        );
    }

    /// Runs `serve_until_stopped` with one signal at once and a second one 1 s later.
    fn serve_with_a_second_signal(core: &impl ShutdownCore, mount: &mut FakeMount) -> Outcome {
        let (sender, mut signals) = queued_signals(1);
        paused_clock().block_on(async {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                sender.send(()).unwrap();
            });
            serve_until_stopped(core, mount, &mut signals, FLUSH).await
        })
    }

    #[test]
    fn a_second_signal_forces_exit() {
        // While a busy mount waits.
        let events = Events::default();
        let mut mount = FakeMount {
            unmounts: VecDeque::from([Unmount::Busy; 100]),
            ..FakeMount::new(&events)
        };
        let outcome = serve_with_a_second_signal(&FakeCore(events.clone()), &mut mount);
        assert_eq!(outcome, Outcome::Forced);
        let calls = events.borrow();
        assert_eq!(calls.first(), Some(&Event::Unmount), "{calls:?}");
        assert_eq!(calls.last(), Some(&Event::ForceUnmount), "{calls:?}");
        assert!(
            !calls
                .iter()
                .any(|call| matches!(call, Event::Save(_) | Event::Stop))
        );
        drop(calls);

        // While a save hangs.
        let events = Events::default();
        let mut mount = FakeMount::new(&events);
        let outcome = serve_with_a_second_signal(&HangingCore, &mut mount);
        assert_eq!(outcome, Outcome::Forced);
        assert_eq!(*events.borrow(), [Event::Unmount, Event::ForceUnmount]);
    }

    /// Runs `mount_and_serve` against fakes with `signals` sent first.
    fn mount_and_serve_with_fakes(
        mount: &mut FakeMount,
        events: &Events,
        signals: usize,
    ) -> io::Result<Outcome> {
        let core = FakeCore(events.clone());
        let (_sender, mut signals) = queued_signals(signals);
        paused_clock().block_on(mount_and_serve(&core, mount, &mut signals, FLUSH))
    }

    #[test]
    fn a_mount_serves_until_unmounted() {
        let events = Events::default();
        let mut mount = FakeMount {
            left: true,
            ..FakeMount::new(&events)
        };
        let outcome = mount_and_serve_with_fakes(&mut mount, &events, 0).unwrap();
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(
            *events.borrow(),
            [
                Event::Mount,
                Event::Save(FLUSH),
                Event::Save(FLUSH),
                Event::Stop
            ]
        );
    }

    #[test]
    fn a_failed_mount_stops_serving() {
        let events = Events::default();
        let mut mount = FakeMount {
            mount_fails: true,
            ..FakeMount::new(&events)
        };
        let error = mount_and_serve_with_fakes(&mut mount, &events, 0).unwrap_err();
        assert_eq!(error.to_string(), "mount -t nfs failed: refused");
        assert_eq!(*events.borrow(), [Event::Mount, Event::Stop]);
    }

    #[test]
    fn a_mount_the_table_does_not_list_is_unmounted_and_refused() {
        let events = Events::default();
        let mut mount = FakeMount {
            listed: false,
            ..FakeMount::new(&events)
        };
        let outcome = mount_and_serve_with_fakes(&mut mount, &events, 0).unwrap();
        assert_eq!(outcome, Outcome::NotListed);
        assert_eq!(
            *events.borrow(),
            [Event::Mount, Event::Unmount, Event::Stop]
        );
    }

    #[test]
    fn a_signal_while_mounting_shuts_down_in_order() {
        let events = Events::default();
        let mut mount = FakeMount {
            mount_takes: Duration::from_secs(1),
            ..FakeMount::new(&events)
        };
        let outcome = mount_and_serve_with_fakes(&mut mount, &events, 1).unwrap();
        assert_eq!(outcome, Outcome::Completed);
        assert_eq!(
            *events.borrow(),
            [
                Event::Mount,
                Event::Unmount,
                Event::Save(FLUSH),
                Event::Save(FLUSH),
                Event::Stop
            ]
        );
    }

    #[test]
    fn two_signals_while_mounting_force_exit() {
        let events = Events::default();
        let mut mount = FakeMount {
            mount_takes: Duration::from_secs(1),
            ..FakeMount::new(&events)
        };
        let outcome = mount_and_serve_with_fakes(&mut mount, &events, 2).unwrap();
        assert_eq!(outcome, Outcome::Forced);
        assert_eq!(*events.borrow(), [Event::Mount, Event::ForceUnmount]);
    }

    #[test]
    fn a_second_signal_during_the_unmount_command_forces_exit() {
        let events = Events::default();
        let core = FakeCore(events.clone());
        let unmount_takes = Duration::from_secs(60);
        let mut mount = FakeMount {
            unmount_takes,
            ..FakeMount::new(&events)
        };
        let (sender, mut signals) = queued_signals(1);
        let (outcome, took) = paused_clock().block_on(async {
            let started = Instant::now();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                sender.send(()).unwrap();
            });
            let outcome = serve_until_stopped(&core, &mut mount, &mut signals, FLUSH).await;
            (outcome, started.elapsed())
        });
        assert_eq!(outcome, Outcome::Forced);
        assert!(took < unmount_takes, "waited out the unmount: {took:?}");
        assert_eq!(*events.borrow(), [Event::Unmount, Event::ForceUnmount]);
    }

    #[test]
    fn a_second_signal_while_stopping_forces_exit() {
        let events = Events::default();
        let mut mount = FakeMount {
            stop_hangs: true,
            ..FakeMount::new(&events)
        };
        let outcome = serve_with_a_second_signal(&FakeCore(events.clone()), &mut mount);
        assert_eq!(outcome, Outcome::Forced);
        // The mount is gone by then: nothing to force.
        assert_eq!(
            *events.borrow(),
            [
                Event::Unmount,
                Event::Save(FLUSH),
                Event::Save(FLUSH),
                Event::Stop
            ]
        );
    }

    #[test]
    fn the_prepared_mount_point_is_spelled_as_the_kernel_lists_it() {
        let folder = tempfile::tempdir().unwrap();
        let real = folder.path().canonicalize().unwrap();
        let target = real.join("team");
        std::fs::create_dir(&target).unwrap();
        let link = real.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(prepare(&link).unwrap(), target);
        assert_eq!(prepare(&target.join("sub/..")).unwrap(), target);
        let created = real.join("new");
        assert_eq!(prepare(&created).unwrap(), created);
        assert!(created.is_dir());
    }

    #[test]
    fn a_stale_loopback_mount_is_cleared_at_start() {
        let mountpoint = Path::new("/mnt/team");
        let decision = start_decision(
            AtMountPoint::LoopbackNfs { port: 40123 },
            mountpoint,
            |port| {
                assert_eq!(port, 40123);
                false
            },
        );
        assert_eq!(decision, Start::ClearStale);
        assert_eq!(
            command_line(&unmount_command(Os::Linux, UnmountKind::Forced, mountpoint)),
            ["umount", "-l", "/mnt/team"]
        );
        assert_eq!(
            command_line(&unmount_command(Os::MacOs, UnmountKind::Forced, mountpoint)),
            ["/sbin/umount", "-f", "/mnt/team"]
        );
        assert_eq!(
            start_decision(AtMountPoint::Nothing, mountpoint, |_| unreachable!()),
            Start::Go
        );
    }

    #[test]
    fn a_live_loopback_mount_is_refused() {
        let decision = start_decision(
            AtMountPoint::LoopbackNfs { port: 40123 },
            Path::new("/mnt/team"),
            |_| true,
        );
        assert_eq!(
            decision,
            Start::Refuse("already mounted at /mnt/team".into())
        );
    }

    #[test]
    fn another_mount_is_refused() {
        let decision = start_decision(
            AtMountPoint::Other {
                description: "smbfs from //nas/share".into(),
            },
            Path::new("/mnt/team"),
            |_| unreachable!("only a loopback mount's port is probed"),
        );
        assert_eq!(
            decision,
            Start::Refuse("/mnt/team is already a mount point: smbfs from //nas/share".into())
        );
    }

    #[test]
    fn a_port_answers_only_while_listening() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_answers(port));
        drop(listener);
        assert!(!port_answers(port));
    }

    #[test]
    fn mount_and_unmount_commands_per_os() {
        let mountpoint = Path::new("/mnt/team");
        assert_eq!(
            command_line(&mount_command(
                Os::MacOs,
                "vers=3",
                "127.0.0.1:/mindmount-1",
                mountpoint
            )),
            [
                "/sbin/mount_nfs",
                "-o",
                "vers=3",
                "127.0.0.1:/mindmount-1",
                "/mnt/team"
            ]
        );
        assert_eq!(
            command_line(&mount_command(
                Os::Linux,
                "vers=3",
                "127.0.0.1:/mindmount-1",
                mountpoint
            )),
            [
                "mount",
                "-t",
                "nfs",
                "-o",
                "vers=3",
                "127.0.0.1:/mindmount-1",
                "/mnt/team"
            ]
        );
        assert_eq!(
            command_line(&unmount_command(
                Os::Linux,
                UnmountKind::Signalled,
                mountpoint
            )),
            ["umount", "-l", "/mnt/team"]
        );
        assert_eq!(
            command_line(&unmount_command(
                Os::MacOs,
                UnmountKind::Signalled,
                mountpoint
            )),
            ["/sbin/umount", "/mnt/team"]
        );
    }

    #[test]
    fn mount_failures_say_what_is_missing() {
        assert_eq!(
            mount_failure(
                Os::MacOs,
                "mount_nfs: can't mount: Permission denied\n",
                false
            ),
            "mount_nfs failed: mount_nfs: can't mount: Permission denied"
        );
        assert_eq!(
            mount_failure(Os::Linux, "mount.nfs: Operation not permitted\n", true),
            "mount -t nfs failed: mount.nfs: Operation not permitted; needs root or CAP_SYS_ADMIN"
        );
        assert_eq!(
            mount_failure(Os::Linux, "mount: /mnt/team: bad option\n", false),
            "mount -t nfs failed: mount: /mnt/team: bad option; install nfs-common (mount.nfs)"
        );
        assert_eq!(
            mount_failure(Os::Linux, "mount: connection refused", true),
            "mount -t nfs failed: mount: connection refused"
        );
    }

    #[test]
    fn only_a_macos_ebusy_counts_as_busy() {
        let failed = |stderr: &str| {
            Command::new("sh")
                .args(["-c", &format!("echo '{stderr}' >&2; exit 1")])
                .output()
        };
        let mountpoint = Path::new("/mnt/team");
        let busy = "umount(/mnt/team): Resource busy -- try 'diskutil unmount'";
        assert_eq!(
            unmount_outcome(Os::MacOs, mountpoint, failed(busy)),
            Unmount::Busy
        );
        assert_eq!(
            unmount_outcome(Os::Linux, mountpoint, failed(busy)),
            Unmount::Done
        );
        assert_eq!(
            unmount_outcome(Os::MacOs, mountpoint, failed("not currently mounted")),
            Unmount::Done
        );
    }

    #[test]
    fn a_bounded_command_is_killed_at_its_limit() {
        let mut sleeper = Command::new("sleep");
        sleeper.arg("5");
        let error = run_bounded(sleeper, Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let mut quick = Command::new("sh");
        quick.args(["-c", "echo gone >&2"]);
        let output = run_bounded(quick, Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stderr), "gone\n");
    }

    #[test]
    fn the_mount_point_is_named_as_the_table_lists_it() {
        let folder = tempfile::tempdir().unwrap();
        let real = folder.path().canonicalize().unwrap();
        let link = real.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(as_listed(&link.join("team")).unwrap(), real.join("team"));
        let missing = real.join("no/such/team");
        assert_eq!(as_listed(&missing).unwrap(), missing);
    }
}
