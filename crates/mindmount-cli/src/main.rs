#![expect(
    clippy::print_stdout,
    reason = "the local commands print their one-line result"
)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use commands::Respond;
use mindmount_server::config::Config;
use output::{Printer, Reported, StdoutClosed};

mod commands;
mod lifecycle;
#[cfg(all(feature = "mount", target_os = "linux"))]
mod mount;
mod output;

#[derive(Parser)]
#[command(name = "mindmount", about = "Multi-tenant file service for agents")]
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
        #[arg(long, env = "MINDMOUNT_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Apply database migrations. Use an owner role, not the server's role.
    Migrate(commands::MigrateArgs),
    #[command(flatten)]
    Api(commands::ApiCommand),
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
async fn main() -> ExitCode {
    let tracer_provider = match mindmount_server::telemetry::init_tracing() {
        Ok(provider) => provider,
        Err(error) => {
            eprintln!("Error: {error:?}");
            return ExitCode::FAILURE;
        }
    };
    let cli = Cli::parse();
    if let Command::Api(command) = &cli.command
        && let Err(message) = command.check_usage()
    {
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
    match cli.command {
        Command::Api(command) => respond(command, connection, cli.json).await,
        Command::Serve { config } => local_outcome(
            async { mindmount_server::app::serve(Config::load(config.as_deref())?).await }.await,
        ),
        Command::Migrate(args) => local_outcome(args.run().await),
        Command::Keys { command } => local_outcome(command.run().await),
        Command::Token { command } => local_outcome(command.run().await),
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => local_outcome(args.run(connection).await),
    }
}

/// An API command. Only this path builds a client: building one needs CA certificates, which a
/// box that only runs `serve` or `migrate` may lack.
async fn respond(
    command: commands::ApiCommand,
    connection: &commands::Connection,
    json: bool,
) -> ExitCode {
    let printer = Printer::new(json);
    let outcome = match connection.client() {
        Ok(client) => command.respond(&client, &printer).await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of stdout took what it wanted (`| head`): not a failure.
        Err(error) if error.is::<StdoutClosed>() => ExitCode::SUCCESS,
        Err(error) => {
            if !error.is::<Reported>() {
                printer.error(&error);
            }
            ExitCode::FAILURE
        }
    }
}

/// The outcome of a command that does not talk to the file API: errors print as before
/// (`Error: ...`).
fn local_outcome(result: anyhow::Result<()>) -> ExitCode {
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
        let cli = Cli::try_parse_from(["mindmount", "ls", "/", "--server", "http://fs:1"]).unwrap();
        assert_eq!(cli.connection.server, "http://fs:1");
    }

    #[cfg(all(feature = "mount", target_os = "linux"))]
    #[test]
    fn mount_takes_the_connection_after_the_mount_point() {
        let cli = Cli::try_parse_from([
            "mindmount",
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
        let invalid = Cli::try_parse_from(["mindmount", "mount", "/mnt/fs", "--root", "relative"])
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
                Cli::try_parse_from([&["mindmount", "mount", "/mnt/fs"][..], &lone[..]].concat())
                    .err()
                    .unwrap_or_else(|| panic!("{lone:?} alone was accepted"));
            assert_eq!(
                refused.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{lone:?}"
            );
        }
        let cli =
            Cli::try_parse_from(["mindmount", "mount", "/mnt/fs", "--uid", "1", "--gid", "2"])
                .unwrap();
        let Command::Mount(args) = cli.command else {
            panic!("parsed as another command");
        };
        assert_eq!((args.uid, args.gid), (Some(1), Some(2)));
    }
}
