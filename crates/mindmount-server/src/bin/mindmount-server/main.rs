#![expect(
    clippy::print_stdout,
    reason = "the commands print their one-line result"
)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;

use clap::{Parser, Subcommand};
use mindmount_server::config::Config;
use mindmount_server::telemetry::{LogOutput, init_tracing};

mod chunks;
mod keys;
mod migrate;
mod token;

/// `--version`: the package version and the commit it was built from. Release builds set
/// `MINDMOUNT_COMMIT`; other builds say `unknown`.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let commit = option_env!("MINDMOUNT_COMMIT").unwrap_or("unknown");
    format!("{} (commit {commit})", env!("CARGO_PKG_VERSION"))
});

#[derive(Parser)]
#[command(
    name = "mindmount-server",
    version = VERSION.as_str(),
    about = "The mindmount server: run it and administer it"
)]
struct Cli {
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
    Migrate(migrate::MigrateArgs),
    /// Development key pairs.
    Keys {
        #[command(subcommand)]
        command: keys::KeysCommand,
    },
    /// Development tokens.
    Token {
        #[command(subcommand)]
        command: token::TokenCommand,
    },
    /// Check chunk objects against the database. Exits 2, not 1, on an error.
    Chunks {
        #[command(subcommand)]
        command: chunks::ChunksCommand,
    },
}

impl Command {
    /// `chunks check` prints its result on stdout, so its logs go to stderr.
    fn log_output(&self) -> LogOutput {
        match self {
            Self::Chunks { .. } => LogOutput::Stderr,
            _ => LogOutput::Stdout,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let tracer_provider = match init_tracing(cli.command.log_output()) {
        Ok(provider) => provider,
        Err(error) => {
            eprintln!("Error: {error:?}");
            return ExitCode::FAILURE;
        }
    };
    let code = run(cli.command).await;
    if let Some(provider) = tracer_provider
        && let Err(error) = provider.shutdown()
    {
        tracing::warn!(%error, "could not flush traces on exit");
    }
    code
}

async fn run(command: Command) -> ExitCode {
    match command {
        Command::Serve { config } => outcome(serve(config).await),
        Command::Migrate(args) => outcome(args.run().await),
        Command::Keys { command } => outcome(command.run().await),
        Command::Token { command } => outcome(command.run().await),
        // Exit 1 means a finding there, so its errors exit 2.
        Command::Chunks { command } => command.run().await,
    }
}

async fn serve(config: Option<PathBuf>) -> anyhow::Result<()> {
    mindmount_server::app::serve(Config::load(config.as_deref())?).await
}

/// Errors print as `Error: ...` and exit 1.
fn outcome(result: anyhow::Result<()>) -> ExitCode {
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
    use clap::CommandFactory;

    use super::Cli;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
