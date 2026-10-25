use std::path::PathBuf;

use agent_fs_server::config::Config;
use clap::{Parser, Subcommand};
use commands::Run;

mod commands;
mod lifecycle;
#[cfg(all(feature = "mount", target_os = "linux"))]
mod mount;

#[derive(Parser)]
#[command(name = "agent-fs", about = "Multi-tenant file service for agents")]
struct Cli {
    #[command(flatten)]
    connection: commands::Connection,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the API server.
    Serve {
        #[arg(long, env = "AGENT_FS_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Apply database migrations. Use an owner role, not the server's role.
    Migrate(commands::MigrateArgs),
    #[command(flatten)]
    File(commands::FileCommand),
    /// Development key pairs.
    Keys {
        #[command(subcommand)]
        command: commands::KeysCommand,
    },
    /// Development tokens.
    Token {
        #[command(subcommand)]
        command: commands::TokenCommand,
    },
    /// Mount a server folder as a local folder (Linux, FUSE).
    #[cfg(all(feature = "mount", target_os = "linux"))]
    Mount(mount::MountArgs),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let tracer_provider = agent_fs_server::telemetry::init_tracing()?;
    let cli = Cli::parse();
    let result = run(cli).await;
    if let Some(provider) = tracer_provider
        && let Err(error) = provider.shutdown()
    {
        tracing::warn!(%error, "could not flush traces on exit");
    }
    result
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let connection = &cli.connection;
    match cli.command {
        Command::Serve { config } => {
            agent_fs_server::app::serve(Config::load(config.as_deref())?).await
        }
        Command::Migrate(args) => args.run(connection).await,
        Command::File(command) => command.run(connection).await,
        Command::Keys { command } => command.run(connection).await,
        Command::Token { command } => command.run(connection).await,
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => args.run(connection).await,
    }
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::Cli;
    #[cfg(all(feature = "mount", target_os = "linux"))]
    use super::Command;

    #[test]
    fn cli_definition_is_valid() {
        super::Cli::command().debug_assert();
    }

    #[test]
    fn connection_options_follow_the_subcommand() {
        let cli = Cli::try_parse_from(["agent-fs", "ls", "/", "--server", "http://fs:1"]).unwrap();
        assert_eq!(cli.connection.server, "http://fs:1");
    }

    #[cfg(all(feature = "mount", target_os = "linux"))]
    #[test]
    fn mount_takes_the_connection_after_the_mount_point() {
        let cli = Cli::try_parse_from([
            "agent-fs",
            "mount",
            "/mnt/fs",
            "--server",
            "http://fs:1",
            "--read-only",
        ])
        .unwrap();
        assert_eq!(cli.connection.server, "http://fs:1");
        let Command::Mount(args) = cli.command else {
            panic!("parsed as another command");
        };
        assert!(args.read_only);
        assert_eq!(args.root.as_str(), "/");
    }

    #[cfg(all(feature = "mount", target_os = "linux"))]
    #[test]
    fn mount_root_must_be_a_valid_fs_path() {
        let invalid = Cli::try_parse_from(["agent-fs", "mount", "/mnt/fs", "--root", "relative"])
            .err()
            .expect("a relative root is rejected");
        assert_eq!(invalid.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(invalid.exit_code(), 2);
    }

    #[cfg(all(feature = "mount", target_os = "linux"))]
    #[test]
    fn mount_owner_needs_both_uid_and_gid() {
        assert!(Cli::try_parse_from(["agent-fs", "mount", "/mnt/fs", "--uid", "1000"]).is_err());
        assert!(Cli::try_parse_from(["agent-fs", "mount", "/mnt/fs", "--gid", "1000"]).is_err());
        assert!(
            Cli::try_parse_from(["agent-fs", "mount", "/mnt/fs", "--uid", "1", "--gid", "2"])
                .is_ok()
        );
    }
}
