use std::path::{Path, PathBuf};

use anyhow::Context;
use mindmount_client::Client;
use mindmount_mount::{EntryOwner, MountConfig, MountSettings};
use mindmount_proto::path::FsPath;

use crate::commands::Connection;

const DEFAULT_CACHE_DIR: &str = "/var/cache/mindmount";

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
    /// Owner shown for every entry (the workload's user); defaults to this process's user.
    #[arg(long, requires = "gid")]
    pub uid: Option<u32>,
    /// Group shown for every entry (with --uid); defaults to this process's group.
    #[arg(long, requires = "uid")]
    pub gid: Option<u32>,
    /// Parent of this mount's own work folder (content cache, write buffers). Several mounts
    /// may share it; only folders created by mindmount mounts are ever removed.
    #[arg(long, default_value = DEFAULT_CACHE_DIR)]
    pub cache_dir: PathBuf,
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
    let config = mount_config(connection, &args, settings)?;
    let client = Client::new(connection.server.clone(), connection.auth())?;
    mindmount_mount::runner::run(&args.mountpoint, config, client).context("mount")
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
) -> anyhow::Result<MountConfig> {
    let process = mindmount_mount::runner::process_owner();
    let owner = EntryOwner {
        uid: args.uid.unwrap_or(process.uid),
        gid: args.gid.unwrap_or(process.gid),
    };
    let mut config = MountConfig::new(args.root.clone(), args.cache_dir.clone(), owner);
    config.read_only = args.read_only;
    config.server_label = connection.server.clone();
    config.token_file = connection.token_file.clone();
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
            uid: Some(1000),
            gid: Some(2000),
            cache_dir: DEFAULT_CACHE_DIR.into(),
            config: None,
            quiet: false,
        }
    }

    #[test]
    fn flags_build_the_mount_config() {
        let config = mount_config(&connection(), &args(), MountSettings::default()).unwrap();
        assert_eq!(config.root.as_str(), "/team");
        assert!(config.read_only);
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
        let config = mount_config(&connection(), &args(), settings).unwrap();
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
        let config = mount_config(&with_file, &args(), MountSettings::default()).unwrap();
        assert_eq!(config.token_file, Some("/run/token".into()));
        assert!(matches!(with_file.auth(), Auth::TokenFile(_)));
    }
}
