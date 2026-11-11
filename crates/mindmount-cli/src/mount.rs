use std::path::PathBuf;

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
    /// TOML tuning file (README "Mount settings").
    #[arg(long)]
    pub config: Option<PathBuf>,
}

impl MountArgs {
    /// The runner builds and blocks on its own tokio runtime. `spawn_blocking` threads carry
    /// this runtime's context, where that panics, so use a plain thread.
    pub async fn run(self, connection: &Connection) -> anyhow::Result<()> {
        let connection = connection.clone();
        std::thread::spawn(move || run_blocking(&connection, self))
            .join()
            .map_err(|_| anyhow::anyhow!("the mount thread panicked"))?
    }
}

fn run_blocking(connection: &Connection, args: MountArgs) -> anyhow::Result<()> {
    let config = mount_config(connection, &args)?;
    let client = Client::new(connection.server.clone(), connection.auth())?;
    mindmount_mount::runner::run(&args.mountpoint, config, client).context("mount")
}

fn mount_config(connection: &Connection, args: &MountArgs) -> anyhow::Result<MountConfig> {
    let process = mindmount_mount::runner::process_owner();
    let owner = EntryOwner {
        uid: args.uid.unwrap_or(process.uid),
        gid: args.gid.unwrap_or(process.gid),
    };
    let mut config = MountConfig::new(args.root.clone(), args.cache_dir.clone(), owner);
    config.read_only = args.read_only;
    config.server_label = connection.server.clone();
    config.token_file = connection.token_file.clone();
    if let Some(path) = &args.config {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let settings: MountSettings =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.apply(settings)?;
    }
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
        }
    }

    #[test]
    fn flags_build_the_mount_config() {
        let config = mount_config(&connection(), &args()).unwrap();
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
        let config = mount_config(
            &connection(),
            &MountArgs {
                config: Some(good),
                ..args()
            },
        )
        .unwrap();
        assert_eq!(config.attr_ttl, std::time::Duration::from_millis(500));

        let bad = folder.path().join("bad.toml");
        std::fs::write(&bad, "attr_ttl = 5\n").unwrap();
        let refused = mount_config(
            &connection(),
            &MountArgs {
                config: Some(bad),
                ..args()
            },
        )
        .expect_err("an unknown key is refused");
        assert!(
            format!("{refused:#}").contains("unknown field `attr_ttl`"),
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
        let config = mount_config(&with_file, &args()).unwrap();
        assert_eq!(config.token_file, Some("/run/token".into()));
        assert!(matches!(with_file.auth(), Auth::TokenFile(_)));
    }
}
