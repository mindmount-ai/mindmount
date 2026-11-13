use std::path::PathBuf;

use clap::{Args, Subcommand};
use mindmount_client::{Auth, Client};

use crate::output::Printer;

mod acl_entry;
mod admin;
mod cat;
mod files;
mod history;
mod search;
mod settings;

pub use admin::AdminCommand;
pub use files::FileCommand;
pub use history::HistoryCommand;
pub use search::SearchCommand;

const STDIN_MARKER: &str = "-";

/// An API command: sends its requests with `client` and hands its result to `printer`.
pub trait Respond {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()>;
}

/// The commands that talk to the file API. `respond` answers them with one client; nothing else
/// builds one.
#[derive(Subcommand)]
pub enum ApiCommand {
    #[command(flatten)]
    Admin(AdminCommand),
    #[command(flatten)]
    File(FileCommand),
    #[command(flatten)]
    Search(SearchCommand),
    #[command(flatten)]
    History(HistoryCommand),
}

impl ApiCommand {
    /// The usage rules clap cannot express, checked before anything runs.
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Admin(command) => command.check_usage(),
            Self::File(_) | Self::Search(_) | Self::History(_) => Ok(()),
        }
    }
}

impl ApiCommand {
    /// Only `diff` separates "different" (exit 1) from "failed" (exit 2).
    pub fn uses_diff_exit_codes(&self) -> bool {
        matches!(self, Self::History(HistoryCommand::Diff { .. }))
    }
}

impl Respond for ApiCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Admin(command) => command.respond(client, printer).await,
            Self::File(command) => command.respond(client, printer).await,
            Self::Search(command) => command.respond(client, printer).await,
            Self::History(command) => command.respond(client, printer).await,
        }
    }
}

#[derive(Args, Clone)]
pub struct Connection {
    #[arg(
        long,
        global = true,
        env = "MINDMOUNT_SERVER",
        default_value = "http://localhost:7070"
    )]
    pub server: String,
    /// Visible in process listings and shell history; prefer --token-file or MINDMOUNT_TOKEN.
    #[arg(long, global = true, env = "MINDMOUNT_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// A file holding the JWT, read again when it changes. Conflicts with --token (and
    /// MINDMOUNT_TOKEN).
    #[arg(
        long,
        global = true,
        env = "MINDMOUNT_TOKEN_FILE",
        conflicts_with = "token"
    )]
    pub token_file: Option<PathBuf>,
    /// Open mode only (no token): the tenant to act in.
    #[arg(
        long,
        global = true,
        env = "MINDMOUNT_TENANT",
        default_value = "default"
    )]
    pub tenant: String,
}

impl Connection {
    /// `--token-file` when given, else `--token`, else open mode in `--tenant`.
    pub fn auth(&self) -> Auth {
        match (&self.token_file, &self.token) {
            (Some(path), _) => Auth::TokenFile(path.clone()),
            (None, Some(token)) => Auth::Bearer(token.clone()),
            (None, None) => Auth::open(self.tenant.clone()),
        }
    }

    pub fn client(&self) -> anyhow::Result<Client> {
        Ok(Client::new(self.server.clone(), self.auth())?)
    }
}
