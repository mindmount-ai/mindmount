use std::path::PathBuf;

use anyhow::Context;
use clap::{Args, Subcommand};
use mindmount_proto::path::FsPath;
use mindmount_server::auth::dev::{TokenRequest, mint_token};

use super::{DEV_AUDIENCE, DEV_ISSUER, DEV_SCOPE, DEV_TOKEN_TTL_SECONDS};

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
    paths: Option<Vec<FsPath>>,
    #[arg(long, default_value_t = DEV_TOKEN_TTL_SECONDS)]
    ttl: u32,
}

impl TokenCommand {
    pub async fn run(self) -> anyhow::Result<()> {
        let Self::Mint { args } = self;
        let key = std::fs::read_to_string(&args.key)
            .with_context(|| format!("reading the signing key {}", args.key.display()))?;
        let request = TokenRequest {
            issuer: args.issuer,
            audience: args.audience,
            tenant: args.tenant,
            subject: args.sub,
            groups: args.groups,
            scope: args.scope,
            paths: args
                .paths
                .map(|paths| paths.iter().map(|path| path.as_str().to_owned()).collect()),
            expires_at: chrono::Utc::now().timestamp() + i64::from(args.ttl),
        };
        println!("{}", mint_token(&key, &request)?);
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
            "mindmount",
            "token",
            "mint",
            "--key",
            "k",
            "--tenant",
            "acme",
            "--sub",
            "s",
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
    fn mint_refuses_a_relative_path_at_parse_time() {
        let refused = Cli::try_parse_from([
            "mindmount",
            "token",
            "mint",
            "--key",
            "k",
            "--tenant",
            "t",
            "--sub",
            "s",
            "--paths",
            "relative/dir",
        ])
        .err()
        .expect("a relative path is refused");
        assert_eq!(refused.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[tokio::test]
    async fn a_missing_key_file_is_named_in_the_error() {
        let cli = Cli::try_parse_from([
            "mindmount",
            "token",
            "mint",
            "--key",
            "/no/such/issuer.key",
            "--tenant",
            "t",
            "--sub",
            "s",
        ])
        .unwrap();
        let Command::Token { command } = cli.command else {
            panic!("parsed as another command");
        };
        let error = command.run().await.unwrap_err();
        assert!(
            format!("{error:#}").contains("/no/such/issuer.key"),
            "{error:#}"
        );
    }

    #[test]
    fn mint_rejects_a_ttl_that_does_not_fit_a_u32() {
        let too_long = format!("--ttl={}", u64::from(u32::MAX) + 1);
        for ttl in [too_long.as_str(), "--ttl=-1"] {
            let refused = Cli::try_parse_from([
                "mindmount",
                "token",
                "mint",
                "--key",
                "k",
                "--tenant",
                "t",
                "--sub",
                "s",
                ttl,
            ])
            .err()
            .unwrap_or_else(|| panic!("{ttl} was accepted"));
            assert_eq!(
                refused.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{ttl}"
            );
        }
    }
}
