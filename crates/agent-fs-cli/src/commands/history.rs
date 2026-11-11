use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_proto::api::{ChangesResponse, RestoreRequest, VersionsResponse};
use agent_fs_proto::ids::{ChangeId, Version};
use agent_fs_proto::path::FsPath;
use clap::Subcommand;

use super::Respond;
use crate::output::{Escaped, Printer, Text, Written};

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
    /// List a file's current version and its kept ones, newest first.
    Versions {
        path: FsPath,
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
    },
    /// Copy a version back as the new current one, at its file's path or --to.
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
            Self::Versions { path, limit } => {
                printer.print(&client.versions(&path, Some(limit)).await?)
            }
            Self::Restore {
                change_id,
                to,
                if_version,
            } => {
                let request = RestoreRequest {
                    change_id: ChangeId::new(change_id),
                    path: to,
                    if_version: if_version.map(Version::new),
                };
                printer.print(&Written(client.restore(&request).await?))
            }
        }
    }
}

// `-n` above the server's page cap of 1000 still gets 1000, so the notice says so.
const CHANGES_NOTICE: &str =
    "more changes exist; raise -n (the server returns at most 1000) or narrow the query";
const VERSIONS_NOTICE: &str = "more versions exist; raise -n (the server returns at most 1000)";

impl Text for ChangesResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for change in &self.changes {
            let shown = change.path.as_ref().map_or("<redacted>".into(), |path| {
                Escaped(path.as_str()).to_string()
            });
            writeln!(
                out,
                "{}\t{}\t{}\t{shown}",
                change.created_at.to_rfc3339(),
                Escaped(change.actor.as_str()),
                change.op
            )?;
        }
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        match self.next_cursor {
            Some(_) => vec![CHANGES_NOTICE.to_owned()],
            None => Vec::new(),
        }
    }
}

impl Text for VersionsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for version in &self.versions {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}",
                version.change_id,
                version.op,
                version.created_at.to_rfc3339(),
                Escaped(version.actor.as_str()),
                version.size_bytes
            )?;
        }
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        match self.next_cursor {
            Some(_) => vec![VERSIONS_NOTICE.to_owned()],
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use agent_fs_client::Uuid;
    use agent_fs_proto::api::{ChangeEntry, VersionEntry};
    use agent_fs_proto::ids::{NodeId, OperationId};
    use agent_fs_proto::types::ChangeOp;
    use chrono::{DateTime, Utc};
    use serde_json::json;

    use super::*;
    use crate::output::tests::{ID_1, ID_2, assert_json_round_trip, noticed, printed};

    const AT: &str = "2026-01-02T03:04:05Z";
    /// `AT` as `to_rfc3339` prints it.
    const AT_PRINTED: &str = "2026-01-02T03:04:05+00:00";

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(AT)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// A change by `actor`; `path: None` is a change the caller may not see.
    fn change(actor: &str, op: ChangeOp, path: Option<&str>) -> ChangeEntry {
        ChangeEntry {
            id: ChangeId::new(1),
            operation_id: OperationId::new(Uuid::nil()),
            node_id: NodeId::new(Uuid::nil()),
            op,
            path: path.map(|raw| FsPath::parse(raw).unwrap()),
            old_path: None,
            redacted: path.is_none(),
            content_sha256: None,
            size_bytes: None,
            actor: actor.to_owned(),
            context: None,
            created_at: at(),
            has_snapshot: false,
        }
    }

    fn version(change_id: i64, op: ChangeOp, size_bytes: i64) -> VersionEntry {
        VersionEntry {
            change_id: ChangeId::new(change_id),
            op,
            created_at: at(),
            actor: "ann".to_owned(),
            size_bytes,
            content_sha256: "abc".to_owned(),
        }
    }

    #[test]
    fn log_prints_time_actor_op_and_path_or_redacted() {
        let log = ChangesResponse {
            changes: vec![
                change("ann", ChangeOp::Write, Some("/w/a.md")),
                change("bob", ChangeOp::Delete, None),
            ],
            next_cursor: None,
        };
        assert_eq!(
            printed(false, &log),
            format!("{AT_PRINTED}\tann\twrite\t/w/a.md\n{AT_PRINTED}\tbob\tdelete\t<redacted>\n")
        );
    }

    #[test]
    fn log_says_on_stderr_when_more_changes_exist() {
        let page = |next_cursor| ChangesResponse {
            changes: vec![],
            next_cursor,
        };
        assert_eq!(
            noticed(false, &page(Some(ChangeId::new(8)))),
            "more changes exist; raise -n (the server returns at most 1000) or narrow the query\n"
        );
        assert_eq!(noticed(false, &page(None)), "");
    }

    #[test]
    fn versions_print_change_op_time_actor_and_size() {
        let versions = VersionsResponse {
            node_id: NodeId::new(Uuid::nil()),
            versions: vec![
                version(42, ChangeOp::Write, 5),
                version(7, ChangeOp::Create, 3),
            ],
            next_cursor: None,
        };
        assert_eq!(
            printed(false, &versions),
            format!("42\twrite\t{AT_PRINTED}\tann\t5\n7\tcreate\t{AT_PRINTED}\tann\t3\n")
        );
    }

    #[test]
    fn versions_say_on_stderr_when_more_versions_exist() {
        let page = |next_cursor| VersionsResponse {
            node_id: NodeId::new(Uuid::nil()),
            versions: vec![],
            next_cursor,
        };
        assert_eq!(
            noticed(false, &page(Some(ChangeId::new(8)))),
            "more versions exist; raise -n (the server returns at most 1000)\n"
        );
        assert_eq!(noticed(false, &page(None)), "");
    }

    #[test]
    fn history_commands_keep_their_json_contract() {
        assert_json_round_trip::<ChangesResponse>(
            "log",
            json!({
                "changes": [{
                    "id": 9, "operation_id": ID_1, "node_id": ID_2, "op": "move",
                    "path": "/w/b.md", "old_path": "/w/a.md", "redacted": false,
                    "content_sha256": "ab12", "size_bytes": 5, "actor": "ann",
                    "context": {"run": "r1"}, "created_at": AT, "has_snapshot": true
                }],
                "next_cursor": 8
            }),
        );
        assert_json_round_trip::<VersionsResponse>(
            "versions",
            json!({
                "node_id": ID_1,
                "versions": [{
                    "change_id": 42, "op": "write", "created_at": AT, "actor": "ann",
                    "size_bytes": 5, "content_sha256": "ab12"
                }],
                "next_cursor": null
            }),
        );
    }
}
