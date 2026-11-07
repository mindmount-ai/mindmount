use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_proto::api::{ChangesResponse, RestoreRequest, VersionsResponse};
use agent_fs_proto::path::FsPath;
use clap::Subcommand;

use super::Respond;
use crate::output::{Printer, Text, Written};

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
    /// List a file's snapshots, newest first (needs an anchor with snapshots on).
    Versions { path: FsPath },
    /// Write a snapshot back, to its file's path or --to.
    Restore {
        change_id: i64,
        #[arg(long)]
        to: Option<FsPath>,
        /// Restore only while the destination is at this version.
        #[arg(long)]
        if_version: Option<i64>,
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
            Self::Versions { path } => printer.print(&client.versions(&path).await?),
            Self::Restore {
                change_id,
                to,
                if_version,
            } => {
                let request = RestoreRequest {
                    change_id,
                    path: to,
                    if_version,
                };
                printer.print(&Written(client.restore(&request).await?))
            }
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

impl Text for VersionsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for version in &self.versions {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}",
                version.change_id,
                version.op.as_str(),
                version.created_at.to_rfc3339(),
                version.actor,
                version.size_bytes
            )?;
        }
        Ok(())
    }
}
