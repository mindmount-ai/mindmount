use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use commands::Respond;
use output::{Differs, Printer, Reported, StdoutClosed};

mod commands;
mod hash;
mod logging;
#[cfg(unix)]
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
    #[command(flatten)]
    Api(commands::ApiCommand),
    /// Print the content hash of local files (`-` is standard input), as the server
    /// computes it: one line per file, `<hash>  <file>`.
    Hash(hash::HashArgs),
    /// Mount a server folder as a local folder.
    #[cfg(unix)]
    Mount(mount::MountArgs),
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Api(command) => {
            if let Err(message) = command.check_usage() {
                Cli::command()
                    .error(clap::error::ErrorKind::ArgumentConflict, message)
                    .exit();
            }
            logging::init(false);
            respond(command, &cli.connection, cli.json).await
        }
        Command::Hash(args) => local_outcome(args.run()),
        #[cfg(unix)]
        Command::Mount(args) => {
            // Settings come first: `--quiet` can also be set in the config file.
            let settings = match mount::read_settings(args.config.as_deref()) {
                Ok(settings) => settings,
                Err(error) => return local_outcome(Err(error)),
            };
            logging::init(args.is_quiet(&settings));
            local_outcome(args.run(&cli.connection, settings).await)
        }
    }
}

/// `diff` exits 0 when the files are the same and 1 when they differ, so a failure is 2.
const DIFF_ERROR_EXIT: u8 = 2;

/// An API command. Only this path builds a client: building one needs CA certificates, and
/// `mount` builds its own.
async fn respond(
    command: commands::ApiCommand,
    connection: &commands::Connection,
    json: bool,
) -> ExitCode {
    let printer = Printer::new(json);
    let failure_code = if command.uses_diff_exit_codes() {
        DIFF_ERROR_EXIT
    } else {
        1
    };
    let outcome = match connection.client() {
        Ok(client) => command.respond(&client, &printer).await,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of stdout took what it wanted (`| head`): not a failure.
        Err(error) if error.is::<StdoutClosed>() => ExitCode::SUCCESS,
        Err(error) if error.is::<Differs>() => ExitCode::FAILURE,
        Err(error) => {
            if !error.is::<Reported>() {
                printer.error(&error);
            }
            ExitCode::from(failure_code)
        }
    }
}

/// The outcome of a command that does not talk to the file API through `respond` (`hash`,
/// `mount`): errors print as `Error: ...`.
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
    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn mount_takes_quiet_by_flag() {
        for (flags, expected) in [
            (&["-q"][..], true),
            (&["--quiet"][..], true),
            (&[][..], false),
        ] {
            let cli = Cli::try_parse_from([&["mindmount", "mount", "/mnt/fs"][..], flags].concat())
                .unwrap();
            let Command::Mount(args) = cli.command else {
                panic!("parsed as another command");
            };
            assert_eq!(args.quiet, expected, "{flags:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn mount_root_must_be_a_valid_fs_path() {
        let invalid = Cli::try_parse_from(["mindmount", "mount", "/mnt/fs", "--root", "relative"])
            .err()
            .expect("a relative root is rejected");
        assert_eq!(invalid.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(invalid.exit_code(), 2);
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn mount_takes_a_backend() {
        use super::mount::BackendArg;

        for (flags, expected) in [
            (&["--backend", "nfs"][..], Some(BackendArg::Nfs)),
            (&["--backend", "fuse"][..], Some(BackendArg::Fuse)),
            (&[][..], None),
        ] {
            let cli = Cli::try_parse_from([&["mindmount", "mount", "/mnt/fs"][..], flags].concat())
                .unwrap();
            let Command::Mount(args) = cli.command else {
                panic!("parsed as another command");
            };
            assert_eq!(args.backend, expected, "{flags:?}");
        }
        let refused = Cli::try_parse_from(["mindmount", "mount", "/mnt/fs", "--backend", "smb"])
            .err()
            .expect("an unknown backend is refused");
        assert_eq!(refused.kind(), clap::error::ErrorKind::InvalidValue);
    }
}
