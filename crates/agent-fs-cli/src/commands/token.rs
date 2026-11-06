use std::path::PathBuf;

use agent_fs_server::auth::dev::{TokenRequest, mint_token};
use clap::{Args, Subcommand};

use super::{Connection, DEV_AUDIENCE, DEV_ISSUER, DEV_SCOPE, DEV_TOKEN_TTL_SECONDS, Run};

#[derive(Subcommand)]
pub enum TokenCommand {
    /// Print a signed JWT.
    Mint {
        #[command(flatten)]
        args: MintArgs,
    },
}

#[derive(Args)]
pub struct MintArgs {
    #[arg(long)]
    key: PathBuf,
    #[arg(long, default_value = DEV_ISSUER)]
    issuer: String,
    #[arg(long, default_value = DEV_AUDIENCE)]
    audience: String,
    #[arg(long)]
    tenant: String,
    #[arg(long)]
    sub: String,
    #[arg(long, value_delimiter = ',')]
    groups: Vec<String>,
    #[arg(long, default_value = DEV_SCOPE)]
    scope: String,
    #[arg(long, value_delimiter = ',')]
    paths: Option<Vec<String>>,
    #[arg(long, default_value_t = DEV_TOKEN_TTL_SECONDS)]
    ttl: u32,
}

impl Run for TokenCommand {
    async fn run(self, _connection: &Connection) -> anyhow::Result<()> {
        let Self::Mint { args } = self;
        let request = TokenRequest {
            issuer: args.issuer,
            audience: args.audience,
            tenant: args.tenant,
            subject: args.sub,
            groups: args.groups,
            scope: args.scope,
            paths: args.paths,
            expires_at: chrono::Utc::now().timestamp() + i64::from(args.ttl),
        };
        println!(
            "{}",
            mint_token(&std::fs::read_to_string(args.key)?, &request)?
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::TokenCommand;
    use crate::{Cli, Command};

    /// `token mint --tenant` shares its id with the global `--tenant`: clap keeps the
    /// subcommand's own argument (and copies the value up to the unused connection).
    #[test]
    fn mint_keeps_its_own_tenant() {
        let cli = Cli::try_parse_from([
            "agent-fs", "token", "mint", "--key", "k", "--tenant", "acme", "--sub", "s",
        ])
        .unwrap();
        let Command::Token {
            command: TokenCommand::Mint { args },
        } = cli.command
        else {
            panic!("parsed as another command");
        };
        assert_eq!(args.tenant, "acme");
    }

    #[test]
    fn mint_rejects_a_ttl_that_does_not_fit_a_u32() {
        let too_long = (u64::from(u32::MAX) + 1).to_string();
        assert!(
            Cli::try_parse_from([
                "agent-fs", "token", "mint", "--key", "k", "--tenant", "t", "--sub", "s", "--ttl",
                &too_long,
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "agent-fs", "token", "mint", "--key", "k", "--tenant", "t", "--sub", "s", "--ttl",
                "-1",
            ])
            .is_err()
        );
    }
}
