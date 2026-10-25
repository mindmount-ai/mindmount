use std::io::Write;

use agent_fs_client::reqwest::Body;
use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{GlobRequest, GrepLine, GrepOutput, GrepRequest};
use agent_fs_proto::path::FsPath;
use clap::{Args, Subcommand};
use futures::StreamExt;
use tokio_util::io::ReaderStream;

mod keys;
mod migrate;
mod token;

pub use keys::KeysCommand;
pub use migrate::MigrateArgs;
pub use token::TokenCommand;

const STDIN_MARKER: &str = "-";

const DEV_KEYS_DIR: &str = "./dev-keys";
const DEV_ISSUER: &str = "agent-fs-dev";
const DEV_AUDIENCE: &str = "agent-fs";
const DEV_SCOPE: &str = "fs:read fs:write";
const DEV_TOKEN_TTL_SECONDS: u32 = 3600;

/// A subcommand that does its work with the connection options it was given.
pub trait Run {
    async fn run(self, connection: &Connection) -> anyhow::Result<()>;
}

#[derive(Args, Clone)]
pub struct Connection {
    #[arg(
        long,
        global = true,
        env = "AGENT_FS_SERVER",
        default_value = "http://localhost:7070"
    )]
    pub server: String,
    #[arg(long, global = true, env = "AGENT_FS_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Open mode only (no token): the tenant to act in.
    #[arg(
        long,
        global = true,
        env = "AGENT_FS_TENANT",
        default_value = "default"
    )]
    pub tenant: String,
}

impl Connection {
    pub fn client(&self) -> Client {
        let auth = match &self.token {
            Some(token) => Auth::Bearer(token.clone()),
            None => Auth::open(self.tenant.clone()),
        };
        Client::new(self.server.clone(), auth)
    }
}

#[derive(Subcommand)]
pub enum FileCommand {
    /// List a folder.
    Ls { path: FsPath },
    /// Print a file to stdout.
    Cat { path: FsPath },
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
    /// Show the change log.
    Log {
        path: FsPath,
        #[arg(short = 'r')]
        recursive: bool,
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
    },
}

fn grep_output(files_only: bool, count: bool) -> GrepOutput {
    if count {
        GrepOutput::Count
    } else if files_only {
        GrepOutput::Files
    } else {
        GrepOutput::Lines
    }
}

fn put_summary(path: &FsPath, version: Option<i64>) -> String {
    match version {
        Some(version) => format!("{path} (version {version})"),
        None => format!("{path} (version unknown)"),
    }
}

impl Run for FileCommand {
    async fn run(self, connection: &Connection) -> anyhow::Result<()> {
        let client = connection.client();
        let mut out = std::io::stdout().lock();
        match self {
            Self::Ls { path } => {
                for entry in client.list_all(&path).await? {
                    let kind = entry.kind.as_str();
                    let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
                    writeln!(out, "{kind}\t{size}\t{}", entry.name)?;
                }
            }
            Self::Cat { path } => {
                let mut stream = client.read_response(&path).await?.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    out.write_all(&chunk?)?;
                }
            }
            Self::Put { local, remote } => {
                let body = if local == STDIN_MARKER {
                    Body::wrap_stream(ReaderStream::new(tokio::io::stdin()))
                } else {
                    Body::wrap_stream(ReaderStream::new(tokio::fs::File::open(&local).await?))
                };
                let entry = client.put(&remote, body, None).await?;
                writeln!(out, "{}", put_summary(&entry.path, entry.version))?;
            }
            Self::Mv {
                from,
                to,
                overwrite,
            } => {
                let moved = client.move_path(&from, &to, overwrite).await?;
                writeln!(out, "moved {} node(s)", moved.moved)?;
            }
            Self::Rm { path } => client.delete(&path).await?,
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
                for line in client.grep(&request).await? {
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
            }
            Self::Glob { pattern, path } => {
                let request = GlobRequest {
                    path,
                    pattern,
                    limit: None,
                };
                for path in client.glob(&request).await?.paths {
                    writeln!(out, "{path}")?;
                }
            }
            Self::Log {
                path,
                recursive,
                limit,
            } => {
                let log = client.changes(&path, recursive, Some(limit)).await?;
                for change in log.changes {
                    let shown = change
                        .path
                        .map_or("<redacted>".into(), |path| path.to_string());
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{shown}",
                        change.created_at.to_rfc3339(),
                        change.actor,
                        change.op.as_str()
                    )?;
                }
                if log.next_cursor.is_some() {
                    eprintln!("more changes exist; raise -n or narrow the query");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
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

    #[test]
    fn a_path_argument_must_be_a_valid_fs_path() {
        assert!(Cli::try_parse_from(["agent-fs", "ls", "relative"]).is_err());
        assert!(Cli::try_parse_from(["agent-fs", "ls", "/a/../b"]).is_err());
    }

    #[test]
    fn put_shows_the_version_or_says_it_is_unknown() {
        let path = FsPath::parse("/a.md").unwrap();
        assert_eq!(put_summary(&path, Some(3)), "/a.md (version 3)");
        assert_eq!(put_summary(&path, None), "/a.md (version unknown)");
    }
}
