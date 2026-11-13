use std::io::{self, Write};

use clap::Subcommand;
use mindmount_client::Client;
use mindmount_proto::api::ChangesResponse;
use mindmount_proto::path::FsPath;

use super::Respond;
use crate::output::{Escaped, Printer, Text};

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

// `-n` above the server's page cap of 1000 still gets 1000, so the notice says so.
const CHANGES_NOTICE: &str =
    "more changes exist; raise -n (the server returns at most 1000) or narrow the query";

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

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use mindmount_client::Uuid;
    use mindmount_proto::api::ChangeEntry;
    use mindmount_proto::ids::{ChangeId, NodeId, OperationId};
    use mindmount_proto::types::ChangeOp;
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
    fn history_commands_keep_their_json_contract() {
        assert_json_round_trip::<ChangesResponse>(
            "log",
            json!({
                "changes": [{
                    "id": 9, "operation_id": ID_1, "node_id": ID_2, "op": "move",
                    "path": "/w/b.md", "old_path": "/w/a.md", "redacted": false,
                    "content_sha256": "ab12", "size_bytes": 5, "actor": "ann",
                    "context": {"run": "r1"}, "created_at": AT
                }],
                "next_cursor": 8
            }),
        );
    }
}
