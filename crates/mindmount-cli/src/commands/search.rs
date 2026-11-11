use std::io::{self, Write};

use clap::Subcommand;
use mindmount_client::Client;
use mindmount_proto::api::{GlobRequest, GlobResponse, GrepLine, GrepOutput, GrepRequest};
use mindmount_proto::path::FsPath;
use serde::Serialize;

use super::Respond;
use crate::output::{Escaped, Printer, Text, truncated_notice};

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
                } => writeln!(out, "{}:{line_number}:{line}", Escaped(path.as_str()))?,
                GrepLine::File {
                    path,
                    count: Some(n),
                } => writeln!(out, "{}:{n}", Escaped(path.as_str()))?,
                GrepLine::File { path, count: None } => {
                    writeln!(out, "{}", Escaped(path.as_str()))?
                }
                GrepLine::Summary { .. } => {}
            }
        }
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|line| match line {
                GrepLine::Summary {
                    truncated_reason: Some(reason),
                    ..
                } => Some(truncated_notice(*reason)),
                _ => None,
            })
            .collect()
    }
}

impl Text for GlobResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for path in &self.paths {
            writeln!(out, "{}", Escaped(path.as_str()))?;
        }
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        self.truncated_reason
            .map(truncated_notice)
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use mindmount_proto::api::TruncatedReason;
    use mindmount_testkit::p;
    use serde_json::json;

    use super::*;
    use crate::commands::ApiCommand;
    use crate::output::tests::{assert_json_round_trip, noticed, printed, printed_json};
    use crate::{Cli, Command};

    fn summary() -> GrepLine {
        GrepLine::Summary {
            complete: true,
            truncated_reason: None,
            skipped_blob_files: 0,
            files_scanned: 2,
        }
    }

    /// The output `grep` asks the server for, given its command line.
    fn requested_output(args: &[&str]) -> GrepOutput {
        let cli = Cli::try_parse_from(args).unwrap();
        let Command::Api(ApiCommand::Search(SearchCommand::Grep {
            files_only, count, ..
        })) = cli.command
        else {
            panic!("parsed as another command");
        };
        grep_output(files_only, count)
    }

    #[test]
    fn grep_files_only_conflicts_with_count() {
        let conflict = Cli::try_parse_from(["mindmount", "grep", "-l", "-c", "x", "/"])
            .err()
            .expect("-l with -c is rejected");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn grep_flags_choose_the_output() {
        assert_eq!(
            requested_output(&["mindmount", "grep", "x", "/"]),
            GrepOutput::Lines
        );
        assert_eq!(
            requested_output(&["mindmount", "grep", "-l", "x", "/"]),
            GrepOutput::Files
        );
        assert_eq!(
            requested_output(&["mindmount", "grep", "-c", "x", "/"]),
            GrepOutput::Count
        );
    }

    #[test]
    fn grep_prints_matching_lines_counts_or_paths() {
        let lines = GrepResults(vec![
            GrepLine::Match {
                path: p("/w/a.md"),
                line_number: 3,
                line: "needle one".into(),
                context: false,
            },
            GrepLine::Match {
                path: p("/w/b.md"),
                line_number: 1,
                line: "a needle".into(),
                context: false,
            },
            summary(),
        ]);
        assert_eq!(
            printed(false, &lines),
            "/w/a.md:3:needle one\n/w/b.md:1:a needle\n"
        );
        let counts = GrepResults(vec![
            GrepLine::File {
                path: p("/w/a.md"),
                count: Some(2),
            },
            summary(),
        ]);
        assert_eq!(printed(false, &counts), "/w/a.md:2\n");
        let files = GrepResults(vec![
            GrepLine::File {
                path: p("/w/a.md"),
                count: None,
            },
            summary(),
        ]);
        assert_eq!(printed(false, &files), "/w/a.md\n");
    }

    #[test]
    fn glob_prints_one_path_per_line() {
        let found = GlobResponse::new(vec![p("/w/a.md"), p("/w/sub/b.md")], None);
        assert_eq!(printed(false, &found), "/w/a.md\n/w/sub/b.md\n");
    }

    #[test]
    fn truncation_is_a_stderr_notice_in_text_mode_only() {
        let found = GlobResponse::new(vec![p("/w/a.md")], Some(TruncatedReason::Limit));
        assert_eq!(printed(false, &found), "/w/a.md\n");
        assert_eq!(noticed(false, &found), "results truncated: limit\n");
        assert_eq!(noticed(true, &found), "");

        let lines = GrepResults(vec![GrepLine::summary(Some(TruncatedReason::Time), 0, 1)]);
        assert_eq!(printed(false, &lines), "");
        assert_eq!(noticed(false, &lines), "results truncated: time\n");
        assert_eq!(noticed(false, &GrepResults(vec![summary()])), "");
    }

    #[test]
    fn search_commands_keep_their_json_contract() {
        let grep_wire = json!([
            {"type": "match", "path": "/w/a.md", "line_number": 3, "line": "needle",
             "context": false},
            {"type": "file", "path": "/w/a.md", "count": 2},
            {"type": "file", "path": "/w/b.md", "count": null},
            {"type": "summary", "complete": true, "truncated_reason": null,
             "skipped_blob_files": 1, "files_scanned": 4}
        ]);
        let lines: Vec<GrepLine> = serde_json::from_value(grep_wire.clone()).unwrap();
        assert_eq!(printed_json(&GrepResults(lines)), grep_wire, "grep");
        assert_json_round_trip::<GlobResponse>(
            "glob",
            json!({"paths": ["/w/a.md"], "complete": true, "truncated_reason": null}),
        );
    }
}
