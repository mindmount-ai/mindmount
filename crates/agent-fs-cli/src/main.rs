use std::path::PathBuf;

use agent_fs_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use agent_fs_server::config::Config;
use clap::{Parser, Subcommand};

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
    Migrate {
        #[arg(long, env = "AGENT_FS_MIGRATE_DATABASE_URL")]
        database_url: String,
        /// Also install the abort-incomplete-multipart-uploads lifecycle rule (needs --config).
        #[arg(long, requires = "config")]
        s3_lifecycle: bool,
        #[arg(long, env = "AGENT_FS_CONFIG")]
        config: Option<PathBuf>,
    },
    #[command(flatten)]
    File(commands::FileCommand),
    /// Development key pairs.
    Keys {
        #[command(subcommand)]
        command: KeysCommand,
    },
    /// Development tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Mount a server folder as a local folder (Linux, FUSE).
    #[cfg(all(feature = "mount", target_os = "linux"))]
    Mount(mount::MountArgs),
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Write issuer.key (private) and issuer.pub (public) Ed25519 PEM files.
    Generate {
        #[arg(long, default_value = "./dev-keys")]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Print a signed JWT.
    Mint {
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value = "agent-fs-dev")]
        issuer: String,
        #[arg(long, default_value = "agent-fs")]
        audience: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        sub: String,
        #[arg(long, value_delimiter = ',')]
        groups: Vec<String>,
        #[arg(long, default_value = "fs:read fs:write")]
        scope: String,
        #[arg(long, value_delimiter = ',')]
        paths: Option<Vec<String>>,
        #[arg(long, default_value_t = 3600)]
        ttl: i64,
    },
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
    match cli.command {
        Command::Serve { config } => {
            agent_fs_server::app::serve(Config::load(config.as_deref())?).await
        }
        Command::File(command) => commands::run(&cli.connection, command).await,
        // The runner builds and blocks on its own tokio runtime. `spawn_blocking` threads
        // carry this runtime's context, where that panics, so use a plain thread.
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => {
            let connection = cli.connection;
            std::thread::spawn(move || mount::run(&connection, args))
                .join()
                .map_err(|_| anyhow::anyhow!("the mount thread panicked"))?
        }
        Command::Migrate {
            database_url,
            s3_lifecycle,
            config,
        } => {
            let pool = sqlx::PgPool::connect(&database_url).await?;
            agent_fs_server::db::MIGRATOR.run(&pool).await?;
            println!("migrations applied");
            if s3_lifecycle {
                let config = Config::load(config.as_deref())?;
                lifecycle::ensure_abort_incomplete_rule(&config.blobs).await?;
                println!(
                    "lifecycle rule installed on s3://{}/{}/",
                    config.blobs.bucket, config.blobs.prefix
                );
            }
            Ok(())
        }
        Command::Keys {
            command: KeysCommand::Generate { out },
        } => {
            std::fs::create_dir_all(&out)?;
            let pair = generate_keypair();
            std::fs::write(out.join("issuer.key"), pair.private_pem)?;
            std::fs::write(out.join("issuer.pub"), pair.public_pem)?;
            println!("wrote {0}/issuer.key and {0}/issuer.pub", out.display());
            Ok(())
        }
        Command::Token {
            command:
                TokenCommand::Mint {
                    key,
                    issuer,
                    audience,
                    tenant,
                    sub,
                    groups,
                    scope,
                    paths,
                    ttl,
                },
        } => {
            let request = TokenRequest {
                issuer,
                audience,
                tenant,
                subject: sub,
                groups,
                scope,
                paths,
                expires_at: chrono::Utc::now().timestamp() + ttl,
            };
            println!("{}", mint_token(&std::fs::read_to_string(key)?, &request)?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{Cli, Command, TokenCommand};

    #[test]
    fn cli_definition_is_valid() {
        super::Cli::command().debug_assert();
    }

    #[test]
    fn connection_options_follow_the_subcommand() {
        let cli = Cli::try_parse_from(["agent-fs", "ls", "/", "--server", "http://fs:1"]).unwrap();
        assert_eq!(cli.connection.server, "http://fs:1");
    }

    /// `token mint --tenant` shares its id with the global `--tenant`: clap keeps the
    /// subcommand's own argument (and copies the value up to the unused connection).
    #[test]
    fn token_mint_keeps_its_own_tenant() {
        let cli = Cli::try_parse_from([
            "agent-fs", "token", "mint", "--key", "k", "--tenant", "acme", "--sub", "s",
        ])
        .unwrap();
        let Command::Token {
            command: TokenCommand::Mint { tenant, .. },
        } = cli.command
        else {
            panic!("parsed as another command");
        };
        assert_eq!(tenant, "acme");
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
        assert_eq!(args.root, "/");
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
