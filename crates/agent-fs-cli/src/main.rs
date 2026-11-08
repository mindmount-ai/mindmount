use std::path::PathBuf;
use std::process::ExitCode;

use agent_fs_server::config::Config;
use clap::{CommandFactory, Parser, Subcommand};
use commands::Respond;
use output::{Printer, Reported};

mod commands;
mod lifecycle;
#[cfg(all(feature = "mount", target_os = "linux"))]
mod mount;
mod output;

#[derive(Parser)]
#[command(name = "agent-fs", about = "Multi-tenant file service for agents")]
struct Cli {
    #[command(flatten)]
    connection: commands::Connection,
    /// Print API results as JSON (the server's response shape) instead of text.
    #[arg(long, global = true)]
    json: bool,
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
    Admin(commands::AdminCommand),
    #[command(flatten)]
    File(commands::FileCommand),
    #[command(flatten)]
    Search(commands::SearchCommand),
    #[command(flatten)]
    History(commands::HistoryCommand),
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

impl Command {
    fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::File(command) => command.check_usage(),
            Self::Admin(command) => command.check_usage(),
            _ => Ok(()),
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let tracer_provider = match agent_fs_server::telemetry::init_tracing() {
        Ok(provider) => provider,
        Err(error) => {
            eprintln!("Error: {error:?}");
            return ExitCode::FAILURE;
        }
    };
    let cli = Cli::parse();
    if let Err(message) = cli.command.check_usage() {
        Cli::command()
            .error(clap::error::ErrorKind::ArgumentConflict, message)
            .exit();
    }
    let code = run(cli).await;
    if let Some(provider) = tracer_provider
        && let Err(error) = provider.shutdown()
    {
        tracing::warn!(%error, "could not flush traces on exit");
    }
    code
}

async fn run(cli: Cli) -> ExitCode {
    let connection = &cli.connection;
    let printer = Printer::new(cli.json);
    // Each API arm builds its own client, so a local command never builds one: building
    // one needs CA certificates, which a box that only runs `serve` or `migrate` may lack.
    let result = match cli.command {
        Command::File(command) => command.respond(&connection.client(), &printer).await,
        Command::Search(command) => command.respond(&connection.client(), &printer).await,
        Command::History(command) => command.respond(&connection.client(), &printer).await,
        Command::Admin(command) => command.respond(&connection.client(), &printer).await,
        other => return run_local(other, connection).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !error.is::<Reported>() {
                printer.error(&error);
            }
            ExitCode::FAILURE
        }
    }
}

/// The commands that do not talk to the file API: errors print as before (`Error: ...`).
async fn run_local(
    command: Command,
    // Only `mount` reads the connection, and it exists only on Linux with the feature on.
    #[cfg_attr(
        not(all(feature = "mount", target_os = "linux")),
        allow(unused_variables)
    )]
    connection: &commands::Connection,
) -> ExitCode {
    let result = match command {
        Command::Serve { config } => {
            async { agent_fs_server::app::serve(Config::load(config.as_deref())?).await }.await
        }
        Command::Migrate(args) => args.run().await,
        Command::Keys { command } => command.run().await,
        Command::Token { command } => command.run().await,
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => args.run(connection).await,
        Command::File(_) | Command::Search(_) | Command::History(_) | Command::Admin(_) => {
            unreachable!("API commands are dispatched by `run`")
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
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
        for lone in [["--uid", "1000"], ["--gid", "1000"]] {
            let refused =
                Cli::try_parse_from([&["agent-fs", "mount", "/mnt/fs"][..], &lone[..]].concat())
                    .err()
                    .unwrap_or_else(|| panic!("{lone:?} alone was accepted"));
            assert_eq!(
                refused.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{lone:?}"
            );
        }
        let cli = Cli::try_parse_from(["agent-fs", "mount", "/mnt/fs", "--uid", "1", "--gid", "2"])
            .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("parsed as another command");
        };
        assert_eq!((args.uid, args.gid), (Some(1), Some(2)));
    }
}
