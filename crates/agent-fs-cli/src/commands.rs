use std::io::Write;

use agent_fs_client::reqwest::Body;
use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{GlobRequest, GrepLine, GrepOutput, GrepRequest};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::NodeKind;
use clap::{Args, Subcommand};
use futures::StreamExt;
use tokio_util::io::ReaderStream;

const STDIN_MARKER: &str = "-";

#[derive(Args)]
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
            None => Auth::Open {
                tenant: self.tenant.clone(),
                principal: None,
                groups: vec![],
                scope: None,
            },
        };
        Client::new(self.server.clone(), auth)
    }
}

#[derive(Subcommand)]
pub enum FileCommand {
    /// List a folder.
    Ls { path: String },
    /// Print a file to stdout.
    Cat { path: String },
    /// Upload a local file ("-" for stdin).
    Put { local: String, remote: String },
    /// Move or rename.
    Mv {
        from: String,
        to: String,
        #[arg(long)]
        overwrite: bool,
    },
    /// Delete a file.
    Rm { path: String },
    /// Search file contents.
    Grep {
        pattern: String,
        path: String,
        #[arg(short = 'i')]
        ignore_case: bool,
        #[arg(short = 'F')]
        fixed: bool,
        #[arg(short = 'l')]
        files_only: bool,
        #[arg(short = 'c')]
        count: bool,
        #[arg(long)]
        include: Option<String>,
    },
    /// Find paths by glob.
    Glob { pattern: String, path: String },
    /// Show the change log.
    Log {
        path: String,
        #[arg(short = 'r')]
        recursive: bool,
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
    },
}

fn fs_path(raw: &str) -> anyhow::Result<FsPath> {
    FsPath::parse(raw).map_err(|e| anyhow::anyhow!("{raw}: {e}"))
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

pub async fn run(connection: &Connection, command: FileCommand) -> anyhow::Result<()> {
    let client = connection.client();
    let mut out = std::io::stdout().lock();
    match command {
        FileCommand::Ls { path } => {
            for entry in client.list_all(&fs_path(&path)?).await? {
                let kind = match entry.kind {
                    NodeKind::File => "file",
                    NodeKind::Link => "link",
                    NodeKind::Dir => "dir",
                };
                let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
                writeln!(out, "{kind}\t{size}\t{}", entry.name)?;
            }
        }
        FileCommand::Cat { path } => {
            let mut stream = client.read_response(&fs_path(&path)?).await?.bytes_stream();
            while let Some(chunk) = stream.next().await {
                out.write_all(&chunk?)?;
            }
        }
        FileCommand::Put { local, remote } => {
            let body = if local == STDIN_MARKER {
                Body::wrap_stream(ReaderStream::new(tokio::io::stdin()))
            } else {
                Body::wrap_stream(ReaderStream::new(tokio::fs::File::open(&local).await?))
            };
            let entry = client.put(&fs_path(&remote)?, body, None).await?;
            writeln!(
                out,
                "{} (version {})",
                entry.path,
                entry.version.unwrap_or(0)
            )?;
        }
        FileCommand::Mv {
            from,
            to,
            overwrite,
        } => {
            let moved = client
                .move_path(&fs_path(&from)?, &fs_path(&to)?, overwrite)
                .await?;
            writeln!(out, "moved {} node(s)", moved.moved)?;
        }
        FileCommand::Rm { path } => client.delete(&fs_path(&path)?).await?,
        FileCommand::Grep {
            pattern,
            path,
            ignore_case,
            fixed,
            files_only,
            count,
            include,
        } => {
            let request = GrepRequest {
                path: fs_path(&path)?,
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
                        complete: false,
                        truncated_reason,
                        ..
                    } => eprintln!("results truncated: {truncated_reason:?}"),
                    GrepLine::Summary { .. } => {}
                }
            }
        }
        FileCommand::Glob { pattern, path } => {
            let request = GlobRequest {
                path: fs_path(&path)?,
                pattern,
                limit: None,
            };
            for path in client.glob(&request).await?.paths {
                writeln!(out, "{path}")?;
            }
        }
        FileCommand::Log {
            path,
            recursive,
            limit,
        } => {
            let log = client
                .changes(&fs_path(&path)?, recursive, Some(limit))
                .await?;
            for change in log.changes {
                let shown = change
                    .path
                    .map_or("<redacted>".into(), |path| path.to_string());
                writeln!(
                    out,
                    "{}\t{}\t{}\t{shown}",
                    change.created_at.to_rfc3339(),
                    change.actor,
                    change.op
                )?;
            }
            if log.next_cursor.is_some() {
                eprintln!("more changes exist; raise -n or narrow the query");
            }
        }
    }
    Ok(())
}
