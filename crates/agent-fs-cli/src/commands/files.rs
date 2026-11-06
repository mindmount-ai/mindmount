use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_client::reqwest::Body;
use agent_fs_proto::api::MoveResponse;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::ListResponse;
use clap::Subcommand;
use tokio_util::io::ReaderStream;

use super::{Respond, STDIN_MARKER};
use crate::output::{Done, Printer, Text, Written};

#[derive(Subcommand)]
pub enum FileCommand {
    /// List a folder.
    Ls { path: FsPath },
    /// Print files to stdout, one after the other ("--at" reads a snapshot of one file).
    Cat {
        #[arg(required = true)]
        paths: Vec<FsPath>,
        /// A change id from `versions`: print the snapshot that change took.
        #[arg(long)]
        at: Option<i64>,
    },
    /// Upload a local file ("-" for stdin).
    Put { local: String, remote: FsPath },
    /// Move or rename.
    Mv {
        from: FsPath,
        to: FsPath,
        #[arg(long)]
        overwrite: bool,
    },
    /// Delete a file.
    Rm { path: FsPath },
}

impl Respond for FileCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Ls { path } => {
                let entries = client.list_all(&path).await?;
                printer.print(&ListResponse {
                    entries,
                    next_cursor: None,
                })
            }
            Self::Cat { paths, at } => super::cat::cat(client, printer, paths, at).await,
            Self::Put { local, remote } => {
                let body = if local == STDIN_MARKER {
                    Body::wrap_stream(ReaderStream::new(tokio::io::stdin()))
                } else {
                    Body::wrap_stream(ReaderStream::new(tokio::fs::File::open(&local).await?))
                };
                printer.print(&Written(client.put(&remote, body, None).await?))
            }
            Self::Mv {
                from,
                to,
                overwrite,
            } => printer.print(&client.move_path(&from, &to, overwrite).await?),
            Self::Rm { path } => {
                client.delete(&path).await?;
                printer.print(&Done::Deleted(path))
            }
        }
    }
}

impl FileCommand {
    /// Rules clap cannot express. A violation is a usage error (exit 2).
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Cat { paths, at: Some(_) } if paths.len() > 1 => {
                Err("--at takes one path: a change id names a version of one file".into())
            }
            _ => Ok(()),
        }
    }
}

impl Text for ListResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(out, "{}\t{size}\t{}", entry.kind.as_str(), entry.name)?;
        }
        Ok(())
    }
}

impl Text for MoveResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "moved {} node(s)", self.moved)
    }
}

#[cfg(test)]
mod tests {
    use agent_fs_proto::types::{EntryMeta, NodeKind};
    use clap::Parser;

    use super::*;
    use crate::Cli;

    #[test]
    fn a_path_argument_must_be_a_valid_fs_path() {
        assert!(Cli::try_parse_from(["agent-fs", "ls", "relative"]).is_err());
        assert!(Cli::try_parse_from(["agent-fs", "ls", "/a/../b"]).is_err());
    }

    #[test]
    fn ls_prints_kind_size_and_name() {
        let mut file = EntryMeta::implicit_dir(FsPath::parse("/d/a.md").unwrap(), true);
        file.kind = NodeKind::File;
        file.size_bytes = Some(3);
        let dir = EntryMeta::implicit_dir(FsPath::parse("/d/sub").unwrap(), true);
        let listing = ListResponse {
            entries: vec![file, dir],
            next_cursor: None,
        };
        assert_eq!(
            crate::output::tests::printed(false, &listing),
            "file\t3\ta.md\ndir\t-\tsub\n"
        );
    }
}
