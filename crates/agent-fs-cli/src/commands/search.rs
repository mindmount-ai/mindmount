use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_proto::api::{GlobRequest, GlobResponse, GrepLine, GrepOutput, GrepRequest};
use agent_fs_proto::path::FsPath;
use clap::Subcommand;
use serde::Serialize;

use super::Respond;
use crate::output::{Printer, Text};

#[derive(Subcommand)]
pub enum SearchCommand {
    /// Search file contents.
    Grep {
        pattern: String,
        path: FsPath,
        #[arg(short = 'i')]
        ignore_case: bool,
        #[arg(short = 'F')]
        fixed: bool,
        #[arg(short = 'l', conflicts_with = "count")]
        files_only: bool,
        #[arg(short = 'c')]
        count: bool,
        #[arg(long)]
        include: Option<String>,
    },
    /// Find paths by glob.
    Glob { pattern: String, path: FsPath },
}

/// `grep`'s lines, collected: the server's NDJSON lines in order, summary last.
#[derive(Serialize)]
#[serde(transparent)]
pub struct GrepResults(pub Vec<GrepLine>);

fn grep_output(files_only: bool, count: bool) -> GrepOutput {
    if count {
        GrepOutput::Count
    } else if files_only {
        GrepOutput::Files
    } else {
        GrepOutput::Lines
    }
}

impl Respond for SearchCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Grep {
                pattern,
                path,
                ignore_case,
                fixed,
                files_only,
                count,
                include,
            } => {
                let request = GrepRequest {
                    path,
                    pattern,
                    fixed,
                    case_insensitive: ignore_case,
                    include_glob: include,
                    output: grep_output(files_only, count),
                    context_lines: 0,
                    limit: None,
                };
                printer.print(&GrepResults(client.grep(&request).await?))
            }
            Self::Glob { pattern, path } => {
                let request = GlobRequest {
                    path,
                    pattern,
                    limit: None,
                };
                printer.print(&client.glob(&request).await?)
            }
        }
    }
}

impl Text for GrepResults {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for line in &self.0 {
            match line {
                GrepLine::Match {
                    path,
                    line_number,
                    line,
                    ..
                } => writeln!(out, "{path}:{line_number}:{line}")?,
                GrepLine::File {
                    path,
                    count: Some(n),
                } => writeln!(out, "{path}:{n}")?,
                GrepLine::File { path, count: None } => writeln!(out, "{path}")?,
                GrepLine::Summary {
                    truncated_reason: Some(reason),
                    ..
                } => eprintln!("results truncated: {reason:?}"),
                GrepLine::Summary { .. } => {}
            }
        }
        Ok(())
    }
}

impl Text for GlobResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for path in &self.paths {
            writeln!(out, "{path}")?;
        }
        if let Some(reason) = self.truncated_reason {
            eprintln!("results truncated: {reason:?}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::Cli;

    #[test]
    fn grep_files_only_conflicts_with_count() {
        let conflict = Cli::try_parse_from(["agent-fs", "grep", "-l", "-c", "x", "/"])
            .err()
            .expect("-l with -c is rejected");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(Cli::try_parse_from(["agent-fs", "grep", "-l", "x", "/"]).is_ok());
        assert!(Cli::try_parse_from(["agent-fs", "grep", "-c", "x", "/"]).is_ok());
    }
}
