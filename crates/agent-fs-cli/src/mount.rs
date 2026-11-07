use std::path::PathBuf;

use agent_fs_client::{Auth, Client};
use agent_fs_mount::{MountConfig, MountSettings};
use agent_fs_proto::path::FsPath;
use anyhow::Context;

use crate::commands::{Connection, Run};

const DEFAULT_CACHE_DIR: &str = "/var/cache/agent-fs";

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
    /// JWT file, re-read when it changes and after a 401.
    #[arg(long, env = "AGENT_FS_TOKEN_FILE")]
    pub token_file: Option<PathBuf>,
    /// Owner shown for every entry (the workload's user); defaults to this process's user.
    #[arg(long, requires = "gid")]
    pub uid: Option<u32>,
    /// Group shown for every entry (with --uid); defaults to this process's group.
    #[arg(long, requires = "uid")]
    pub gid: Option<u32>,
    /// Parent of this mount's own work folder (content cache, write buffers). Several mounts
    /// may share it; only folders created by agent-fs mounts are ever removed.
    #[arg(long, default_value = DEFAULT_CACHE_DIR)]
    pub cache_dir: PathBuf,
    /// TOML tuning file (README "Mount settings").
    #[arg(long)]
    pub config: Option<PathBuf>,
}

impl Run for MountArgs {
    /// The runner builds and blocks on its own tokio runtime. `spawn_blocking` threads carry
    /// this runtime's context, where that panics, so use a plain thread.
    async fn run(self, connection: &Connection) -> anyhow::Result<()> {
        let connection = connection.clone();
        std::thread::spawn(move || run_blocking(&connection, self))
            .join()
            .map_err(|_| anyhow::anyhow!("the mount thread panicked"))?
    }
}

fn run_blocking(connection: &Connection, args: MountArgs) -> anyhow::Result<()> {
    let config = mount_config(connection, &args)?;
    let client = Client::new(connection.server.clone(), auth(connection, &args));
    agent_fs_mount::runner::run(&args.mountpoint, config, client).context("mount")
}

fn mount_config(connection: &Connection, args: &MountArgs) -> anyhow::Result<MountConfig> {
    let (process_uid, process_gid) = agent_fs_mount::runner::process_owner();
    let mut config = MountConfig::new(
        args.root.clone(),
        args.cache_dir.clone(),
        args.uid.unwrap_or(process_uid),
        args.gid.unwrap_or(process_gid),
    );
    config.read_only = args.read_only;
    config.server_label = connection.server.clone();
    config.token_file = args.token_file.clone();
    if let Some(path) = &args.config {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let settings: MountSettings =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.apply(settings).map_err(anyhow::Error::msg)?;
    }
    Ok(config)
}

/// A token file wins over `--token`; neither means open mode in `--tenant`.
fn auth(connection: &Connection, args: &MountArgs) -> Auth {
    match (&args.token_file, &connection.token) {
        (Some(file), _) => Auth::TokenFile(file.clone()),
        (None, Some(token)) => Auth::Bearer(token.clone()),
        (None, None) => Auth::open(connection.tenant.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        Connection {
            server: "http://fs:1".into(),
            token: Some("jwt".into()),
            tenant: "default".into(),
        }
    }

    fn args() -> MountArgs {
        MountArgs {
            mountpoint: "/mnt/fs".into(),
            root: FsPath::parse("/team").unwrap(),
            read_only: true,
            token_file: None,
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
        assert_eq!(config.uid, 1000);
        assert_eq!(config.gid, 2000);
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
    fn a_token_file_wins_over_a_token() {
        let with_file = MountArgs {
            token_file: Some("/run/token".into()),
            ..args()
        };
        assert!(matches!(
            auth(&connection(), &with_file),
            Auth::TokenFile(_)
        ));
        assert!(matches!(auth(&connection(), &args()), Auth::Bearer(_)));
        let open = Connection {
            token: None,
            ..connection()
        };
        assert!(matches!(auth(&open, &args()), Auth::Open { .. }));
    }
}
