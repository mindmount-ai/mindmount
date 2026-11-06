use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_proto::api::ChangesResponse;
use agent_fs_proto::path::FsPath;
use clap::Subcommand;

use super::Respond;
use crate::output::{Printer, Text};

#[derive(Subcommand)]
pub enum HistoryCommand {
    /// Show the change log.
    Log {
        path: FsPath,
        #[arg(short = 'r')]
        recursive: bool,
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
    },
}

impl Respond for HistoryCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Log {
                path,
                recursive,
                limit,
            } => printer.print(&client.changes(&path, recursive, Some(limit)).await?),
        }
    }
}

impl Text for ChangesResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for change in &self.changes {
            let shown = change
                .path
                .as_ref()
                .map_or("<redacted>".into(), |path| path.to_string());
            writeln!(
                out,
                "{}\t{}\t{}\t{shown}",
                change.created_at.to_rfc3339(),
                change.actor,
                change.op.as_str()
            )?;
        }
        if self.next_cursor.is_some() {
            eprintln!("more changes exist; raise -n or narrow the query");
        }
        Ok(())
    }
}
