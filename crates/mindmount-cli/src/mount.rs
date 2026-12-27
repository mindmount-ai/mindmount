use std::path::{Path, PathBuf};

use anyhow::Context;
use mindmount_client::Client;
use mindmount_mount::{Backend, EntryOwner, MountConfig, MountSettings, Os};
use mindmount_proto::path::FsPath;

use crate::commands::Connection;

/// The cache folder's parent on Linux.
const SYSTEM_CACHE_DIR: &str = "/var/cache/mindmount";
/// On macOS, under the user's home: a non-root user cannot write `/var/cache`.
const MACOS_CACHE_DIR_IN_HOME: &str = "Library/Caches/mindmount";
const NO_HOME: &str = "HOME is not set: pass --cache-dir";
const FUSE_LINUX_ONLY: &str = "the FUSE backend is Linux only; macOS uses --backend nfs";
/// Root may mount on any folder; anyone else only on their own (macOS's kernel rule).
const ROOT_UID: u32 = 0;

/// How the mount reaches the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum BackendArg {
    /// The kernel's FUSE (Linux only).
    Fuse,
    /// An NFS server inside this process, mounted over loopback with the system's NFS client.
    Nfs,
}

impl From<BackendArg> for Backend {
    fn from(backend: BackendArg) -> Backend {
        match backend {
            BackendArg::Fuse => Backend::Fuse,
            BackendArg::Nfs => Backend::Nfs,
        }
    }
}

#[derive(clap::Args)]
pub struct MountArgs {
    /// Where to mount (created if missing).
    pub mountpoint: PathBuf,
    /// The server path shown at the mount point.
    #[arg(long, default_value = "/")]
    pub root: FsPath,
    /// Refuse every write locally.
    #[arg(long)]
    pub read_only: bool,
    /// Show no file as executable, so `./script` is refused, for root too. It does not stop
    /// `bash script`.
    #[arg(long)]
    pub no_exec: bool,
    /// How the mount reaches the kernel [default: fuse on Linux, nfs on macOS].
    #[arg(long, value_enum)]
    pub backend: Option<BackendArg>,
    /// Owner shown for every entry (the workload's user); defaults to this process's user.
    #[arg(long, requires = "gid")]
    pub uid: Option<u32>,
    /// Group shown for every entry (with --uid); defaults to this process's group.
    #[arg(long, requires = "uid")]
    pub gid: Option<u32>,
    /// Parent of this mount's own work folder (content cache, write buffers). Several mounts
    /// may share it; only folders created by mindmount mounts are ever removed
    /// [default: /var/cache/mindmount on Linux, ~/Library/Caches/mindmount on macOS].
    #[arg(long)]
    pub cache_dir: Option<PathBuf>,
    /// TOML tuning file (docs/guide/mount.md, "Mount settings").
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Hide the mount's start, stop and save-report log lines (also `quiet = true` in --config).
    #[arg(short, long, env = "MINDMOUNT_QUIET", value_parser = clap::builder::BoolishValueParser::new())]
    pub quiet: bool,
}

impl MountArgs {
    /// The flag or the settings file's `quiet = true`.
    pub fn is_quiet(&self, settings: &MountSettings) -> bool {
        self.quiet || settings.quiet == Some(true)
    }

    /// The flag, or this system's default.
    fn backend(&self) -> Backend {
        self.backend
            .map_or(Backend::default_for(Os::current()), Backend::from)
    }

    /// The runner builds and blocks on its own tokio runtime. `spawn_blocking` threads carry
    /// this runtime's context, where that panics, so use a plain thread.
    pub async fn run(self, connection: &Connection, settings: MountSettings) -> anyhow::Result<()> {
        let connection = connection.clone();
        std::thread::spawn(move || run_blocking(&connection, self, settings))
            .join()
            .map_err(|_| anyhow::anyhow!("the mount thread panicked"))?
    }
}

fn run_blocking(
    connection: &Connection,
    args: MountArgs,
    settings: MountSettings,
) -> anyhow::Result<()> {
    let os = Os::current();
    let backend = args.backend();
    check_backend(os, backend).map_err(anyhow::Error::msg)?;
    let config = mount_config(connection, &args, settings, backend)?;
    let client = Client::new(connection.server.clone(), connection.auth())?;
    match backend {
        Backend::Nfs => run_nfs(os, &args.mountpoint, config, client),
        #[cfg(target_os = "linux")]
        Backend::Fuse => {
            mindmount_mount::runner::run(&args.mountpoint, config, client).context("mount")
        }
        #[cfg(not(target_os = "linux"))]
        Backend::Fuse => Err(anyhow::anyhow!(FUSE_LINUX_ONLY)),
    }
}

/// The runner checks the mount table and creates the folder before anything touches it (a
/// dead loopback mount hangs whoever does); then the folder's owner is checked.
fn run_nfs(os: Os, mountpoint: &Path, config: MountConfig, client: Client) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let mountpoint = mindmount_mount::nfs::runner::prepare(mountpoint).context("mount")?;
    let owner_uid = std::fs::metadata(&mountpoint)
        .with_context(|| format!("reading {}", mountpoint.display()))?
        .uid();
    check_owner(
        os,
        owner_uid,
        mindmount_mount::process_owner().uid,
        &mountpoint,
    )
    .map_err(anyhow::Error::msg)?;
    mindmount_mount::nfs::runner::run(&mountpoint, config, client).context("mount")
}

/// FUSE is Linux only; macOS has no FUSE of its own to rely on.
pub fn check_backend(os: Os, backend: Backend) -> Result<(), String> {
    if os == Os::MacOs && backend == Backend::Fuse {
        return Err(FUSE_LINUX_ONLY.into());
    }
    Ok(())
}

/// The `--cache-dir` default: `~/Library/Caches/mindmount` on macOS, `/var/cache/mindmount`
/// on Linux. macOS without a home has no folder a user can write by default.
fn default_cache_dir(os: Os, home: Option<&Path>) -> Result<PathBuf, String> {
    match (os, home) {
        (Os::Linux, _) => Ok(PathBuf::from(SYSTEM_CACHE_DIR)),
        (Os::MacOs, Some(home)) => Ok(home.join(MACOS_CACHE_DIR_IN_HOME)),
        (Os::MacOs, None) => Err(NO_HOME.into()),
    }
}

/// macOS's kernel lets a user other than root mount only onto a folder that user owns;
/// saying so first beats `mount_nfs`'s bare "Operation not permitted".
fn check_owner(os: Os, owner_uid: u32, uid: u32, path: &Path) -> Result<(), String> {
    if os == Os::MacOs && uid != ROOT_UID && owner_uid != uid {
        return Err(format!(
            "the mount point must be a folder you own: {}",
            path.display()
        ));
    }
    Ok(())
}

/// Reads the `--config` file; no file means the defaults.
pub fn read_settings(path: Option<&Path>) -> anyhow::Result<MountSettings> {
    let Some(path) = path else {
        return Ok(MountSettings::default());
    };
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn mount_config(
    connection: &Connection,
    args: &MountArgs,
    settings: MountSettings,
    backend: Backend,
) -> anyhow::Result<MountConfig> {
    let process = mindmount_mount::process_owner();
    let owner = EntryOwner {
        uid: args.uid.unwrap_or(process.uid),
        gid: args.gid.unwrap_or(process.gid),
    };
    let cache_dir = match &args.cache_dir {
        Some(cache_dir) => cache_dir.clone(),
        None => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            default_cache_dir(Os::current(), home.as_deref()).map_err(anyhow::Error::msg)?
        }
    };
    let mut config = MountConfig::new(args.root.clone(), cache_dir, owner);
    config.read_only = args.read_only;
    config.no_exec = args.no_exec;
    config.server_label = connection.server.clone();
    config.token_file = connection.token_file.clone();
    // Before `apply`, so a `local_only_names` setting wins over the backend's default.
    config.use_backend(backend);
    config.apply(settings)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindmount_client::Auth;

    fn connection() -> Connection {
        Connection {
            server: "http://fs:1".into(),
            token: Some("jwt".into()),
            token_file: None,
            tenant: "default".into(),
        }
    }

    fn args() -> MountArgs {
        MountArgs {
            mountpoint: "/mnt/fs".into(),
            root: FsPath::parse("/team").unwrap(),
            read_only: true,
            no_exec: true,
            uid: Some(1000),
            gid: Some(2000),
            backend: None,
            cache_dir: Some(SYSTEM_CACHE_DIR.into()),
            config: None,
            quiet: false,
        }
    }

    #[test]
    fn flags_build_the_mount_config() {
        let config = mount_config(
            &connection(),
            &args(),
            MountSettings::default(),
            Backend::Fuse,
        )
        .unwrap();
        assert_eq!(config.root.as_str(), "/team");
        assert!(config.read_only);
        assert!(config.no_exec);
        assert_eq!(
            config.owner,
            EntryOwner {
                uid: 1000,
                gid: 2000
            }
        );
        assert_eq!(config.server_label, "http://fs:1");
    }

    #[test]
    fn a_settings_file_tunes_the_config_and_rejects_unknown_keys() {
        let folder = tempfile::tempdir().unwrap();
        let good = folder.path().join("good.toml");
        std::fs::write(&good, "attr_ttl_ms = 500\n").unwrap();
        let settings = read_settings(Some(&good)).unwrap();
        let config = mount_config(&connection(), &args(), settings, Backend::Fuse).unwrap();
        assert_eq!(config.attr_ttl, std::time::Duration::from_millis(500));

        let bad = folder.path().join("bad.toml");
        std::fs::write(&bad, "attr_ttl = 5\n").unwrap();
        let refused = read_settings(Some(&bad)).expect_err("an unknown key is refused");
        assert!(
            format!("{refused:#}").contains("unknown field `attr_ttl`"),
            "{refused:#}"
        );
    }

    #[test]
    fn quiet_comes_from_the_flag_or_the_settings_file() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("quiet.toml");
        std::fs::write(&file, "quiet = true\n").unwrap();
        let settings = read_settings(Some(&file)).unwrap();
        assert!(args().is_quiet(&settings));

        let flagged = MountArgs {
            quiet: true,
            ..args()
        };
        assert!(flagged.is_quiet(&MountSettings::default()));
        assert!(!args().is_quiet(&MountSettings::default()));
    }

    #[test]
    fn an_unreadable_settings_file_is_named() {
        let refused = read_settings(Some(Path::new("/no/such/mount.toml"))).unwrap_err();
        assert!(
            format!("{refused:#}").contains("/no/such/mount.toml"),
            "{refused:#}"
        );
    }

    #[test]
    fn a_connection_token_file_reaches_the_mount_config() {
        let with_file = Connection {
            token: None,
            token_file: Some("/run/token".into()),
            ..connection()
        };
        let config =
            mount_config(&with_file, &args(), MountSettings::default(), Backend::Fuse).unwrap();
        assert_eq!(config.token_file, Some("/run/token".into()));
        assert!(matches!(with_file.auth(), Auth::TokenFile(_)));
    }

    #[test]
    fn macos_refuses_the_fuse_backend() {
        assert_eq!(
            check_backend(Os::MacOs, Backend::Fuse),
            Err("the FUSE backend is Linux only; macOS uses --backend nfs".into())
        );
        assert_eq!(check_backend(Os::MacOs, Backend::Nfs), Ok(()));
        assert_eq!(check_backend(Os::Linux, Backend::Fuse), Ok(()));
        assert_eq!(check_backend(Os::Linux, Backend::Nfs), Ok(()));
    }

    #[test]
    fn cache_dir_default_per_os() {
        let home = Path::new("/Users/agent");
        assert_eq!(
            default_cache_dir(Os::MacOs, Some(home)),
            Ok("/Users/agent/Library/Caches/mindmount".into())
        );
        assert_eq!(
            default_cache_dir(Os::Linux, Some(home)),
            Ok("/var/cache/mindmount".into())
        );
        assert_eq!(
            default_cache_dir(Os::Linux, None),
            Ok("/var/cache/mindmount".into())
        );
        assert_eq!(
            default_cache_dir(Os::MacOs, None),
            Err("HOME is not set: pass --cache-dir".into())
        );
        let flagged = MountArgs {
            cache_dir: Some("/tmp/cache".into()),
            ..args()
        };
        let config = mount_config(
            &connection(),
            &flagged,
            MountSettings::default(),
            Backend::Nfs,
        )
        .unwrap();
        assert_eq!(config.cache_dir, Path::new("/tmp/cache"));
    }

    #[test]
    fn owner_check_refuses_a_folder_of_another_user() {
        let path = Path::new("/Users/other/team");
        assert_eq!(
            check_owner(Os::MacOs, 502, 501, path),
            Err("the mount point must be a folder you own: /Users/other/team".into())
        );
        assert_eq!(check_owner(Os::MacOs, 501, 501, path), Ok(()));
        assert_eq!(check_owner(Os::MacOs, 502, ROOT_UID, path), Ok(()));
        assert_eq!(check_owner(Os::Linux, 502, 501, path), Ok(()));
    }

    #[test]
    fn nfs_backend_uses_the_macos_names() {
        let nfs = mount_config(
            &connection(),
            &args(),
            MountSettings::default(),
            Backend::Nfs,
        )
        .unwrap();
        assert!(nfs.note_folder_changes);
        assert!(nfs.local_only_names.matches(".DS_Store"));
        assert!(nfs.local_only_names.matches("._notes.md"));
        let fuse = mount_config(
            &connection(),
            &args(),
            MountSettings::default(),
            Backend::Fuse,
        )
        .unwrap();
        assert!(!fuse.note_folder_changes);
        assert!(!fuse.local_only_names.matches(".DS_Store"));
    }
}
