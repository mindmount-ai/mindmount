use std::borrow::Cow;
use std::io::{self, Write};

use clap::Subcommand;
use mindmount_client::{Client, VersionsTarget};
use mindmount_proto::api::{
    ChangesResponse, PastEntry, PastListResponse, RestoreRequest, RestoreResponse, VersionsResponse,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{ChangeId, ETag};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::At;
use serde::Serialize;

use super::Respond;
use super::cat::CatFile;
use crate::output::{Differs, Escaped, Printer, Text, stdout_error};

#[derive(Subcommand)]
pub enum HistoryCommand {
    /// A file's versions, following renames; a folder's change log (or with -r, the log of
    /// everything below it).
    History {
        path: FsPath,
        #[arg(short = 'r')]
        recursive: bool,
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
        /// Only changes made under this principal (a filter lists the change log, also for a
        /// file).
        #[arg(long)]
        principal: Option<String>,
        /// Only changes done by this actor (a filter lists the change log, also for a file).
        #[arg(long)]
        actor: Option<String>,
    },
    /// Print a file as it was at a moment, or list a folder as it was.
    Show {
        path: FsPath,
        /// A change id or an RFC 3339 time.
        #[arg(long)]
        at: At,
    },
    /// Compare a file at a moment with its later self (default: now). Exit 0 same, 1 differ,
    /// 2 error.
    Diff {
        path: FsPath,
        #[arg(long)]
        at: At,
        /// The later moment (a change id or an RFC 3339 time); default: the file now.
        #[arg(long)]
        to: Option<At>,
    },
    /// Write what was at a path at a moment back, as new versions.
    Restore {
        path: FsPath,
        #[arg(long)]
        at: At,
        /// Restore to this path instead (default: the same path).
        #[arg(long)]
        to: Option<FsPath>,
        /// Replace a file that is there now; for a file only.
        #[arg(long)]
        overwrite: bool,
        /// Only while the file at the destination is at this ETag.
        #[arg(long, conflicts_with = "if_unchanged_since")]
        if_match: Option<String>,
        /// Only while nothing at the destination changed after this change.
        #[arg(long)]
        if_unchanged_since: Option<i64>,
    },
}

/// What `diff` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOutcome {
    Same,
    Differ,
}

impl Respond for HistoryCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::History {
                path,
                recursive,
                limit,
                principal,
                actor,
            } => {
                let filters = Filters {
                    principal: principal.as_deref(),
                    actor: actor.as_deref(),
                };
                history(client, printer, &path, recursive, limit, filters).await
            }
            Self::Show { path, at } => show(client, printer, &path, at).await,
            Self::Diff { path, at, to } => match diff(client, printer, &path, at, to).await? {
                DiffOutcome::Same => Ok(()),
                DiffOutcome::Differ => Err(Differs.into()),
            },
            Self::Restore {
                path,
                at,
                to,
                overwrite,
                if_match,
                if_unchanged_since,
            } => {
                let request = RestoreRequest {
                    path,
                    at,
                    to,
                    overwrite,
                    if_match: if_match.map(ETag::from),
                    if_unchanged_since: if_unchanged_since.map(ChangeId::new),
                };
                printer.print(&client.restore(&request).await?)
            }
        }
    }
}

/// The who filters of `history`.
#[derive(Clone, Copy)]
struct Filters<'a> {
    principal: Option<&'a str>,
    actor: Option<&'a str>,
}

/// A filter selects change-log rows, which versions cannot be filtered by, so any filter (or
/// `-r`) lists the change log.
fn lists_changes(recursive: bool, principal: Option<&str>, actor: Option<&str>) -> bool {
    recursive || principal.is_some() || actor.is_some()
}

/// Who did it: the principal, with `via` the actor when they differ.
fn who<'a>(principal: &'a str, actor: &str) -> Cow<'a, str> {
    if principal == actor {
        Cow::Borrowed(principal)
    } else {
        Cow::Owned(format!("{principal} via {actor}"))
    }
}

/// A file answers with its versions (an empty list says so on stderr: history was never on
/// for it, or its versions expired); a folder (or a path with none) with its change log.
async fn history(
    client: &Client,
    printer: &Printer,
    path: &FsPath,
    recursive: bool,
    limit: usize,
    filters: Filters<'_>,
) -> anyhow::Result<()> {
    if !lists_changes(recursive, filters.principal, filters.actor) {
        match client
            .versions(&VersionsTarget::Path(path.clone()), None, Some(limit))
            .await
        {
            Ok(versions) => {
                if versions.versions.is_empty() && versions.next_cursor.is_none() {
                    eprintln!("no versions for {}", Escaped(path.as_str()));
                }
                return printer.print(&versions);
            }
            Err(error) if is_not_a_file(&error) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let log = client
        .changes(
            path,
            recursive,
            Some(limit),
            filters.principal,
            filters.actor,
        )
        .await?;
    if log.changes.is_empty() && log.next_cursor.is_none() {
        eprintln!("no history for {}", Escaped(path.as_str()));
    }
    printer.print(&log)
}

/// A file is read first: a folder has no history of its own to stat (an anchor under an
/// unversioned parent has no folder row), so a path that is no file then is listed.
async fn show(client: &Client, printer: &Printer, path: &FsPath, at: At) -> anyhow::Result<()> {
    let bytes = match client.get_file_at(path, at).await {
        Ok(bytes) => bytes,
        Err(error) if is_not_a_file(&error) => {
            let entries = client.list_all_at(path, at).await?;
            return printer.print(&PastListResponse {
                entries,
                next_cursor: None,
            });
        }
        Err(error) => return Err(error.into()),
    };
    if printer.is_json() {
        return printer.print_json(&CatFile::new(path.clone(), None, None, &bytes));
    }
    io::stdout()
        .lock()
        .write_all(&bytes)
        .map_err(stdout_error)?;
    Ok(())
}

fn is_not_a_file(error: &mindmount_client::ClientError) -> bool {
    matches!(
        error.code(),
        Some(ErrorCode::NotFound | ErrorCode::IsADirectory)
    )
}

async fn diff(
    client: &Client,
    printer: &Printer,
    path: &FsPath,
    at: At,
    to: Option<At>,
) -> anyhow::Result<DiffOutcome> {
    let before = client.get_file_at(path, at).await?;
    let after = match to {
        Some(to) => client.get_file_at(path, to).await?,
        None => client.read(path).await?,
    };
    let report = DiffReport::compare(path, at, to, &before, &after);
    printer.print(&report)?;
    Ok(if report.differs {
        DiffOutcome::Differ
    } else {
        DiffOutcome::Same
    })
}

/// How a file compares with its later self. Binary is the upload rule: not UTF-8, or a NUL.
#[derive(Debug, Serialize)]
pub struct DiffReport {
    pub path: FsPath,
    pub from: String,
    pub to: String,
    pub differs: bool,
    pub binary: bool,
    /// The unified diff; absent when the files are the same or binary.
    pub diff: Option<String>,
}

const NOW: &str = "now";

fn as_text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

impl DiffReport {
    fn compare(path: &FsPath, at: At, to: Option<At>, before: &[u8], after: &[u8]) -> Self {
        let from = at.to_string();
        let to = to.map_or_else(|| NOW.to_owned(), |to| to.to_string());
        let differs = before != after;
        let texts = as_text(before).zip(as_text(after));
        let diff = texts.filter(|_| differs).map(|(before, after)| {
            // `a/w/x.md`, not `a//w/x.md`: the path's own slash separates.
            let name = path.as_str().trim_start_matches('/');
            similar::TextDiff::from_lines(before, after)
                .unified_diff()
                .header(&format!("a/{name}@{from}"), &format!("b/{name}@{to}"))
                .to_string()
        });
        Self {
            path: path.clone(),
            from,
            to,
            differs,
            binary: texts.is_none(),
            diff,
        }
    }
}

impl Text for DiffReport {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        if let Some(diff) = &self.diff {
            return out.write_all(diff.as_bytes());
        }
        if self.differs {
            let name = self.path.as_str().trim_start_matches('/');
            writeln!(
                out,
                "binary files differ: a/{name}@{} b/{name}@{}",
                self.from, self.to
            )?;
        }
        Ok(())
    }
}

fn shown(path: &FsPath) -> Escaped<'_> {
    Escaped(path.as_str())
}

impl Text for RestoreResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for (label, paths) in [
            ("written", &self.written),
            ("returned", &self.returned),
            ("deleted", &self.deleted),
        ] {
            for path in paths {
                writeln!(out, "{label}\t{}", shown(path))?;
            }
        }
        Ok(())
    }
}

impl Text for PastListResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(
                out,
                "{}\t{size}\t{}",
                entry.kind,
                Escaped(entry_name(entry))
            )?;
        }
        Ok(())
    }
}

fn entry_name(entry: &PastEntry) -> &str {
    entry.path.name()
}

// A page is capped by the server, so a bigger `-n` still gets the cap.
const VERSIONS_NOTICE: &str = "more versions exist; raise -n (the server caps a page)";

impl Text for VersionsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for version in &self.versions {
            let size = version.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{size}\t{}",
                version.change_id,
                version.created_at.to_rfc3339(),
                Escaped(&who(&version.principal, &version.actor)),
                version.kind,
                shown(&version.path)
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
                Escaped(&who(&change.principal, &change.actor)),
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
    fn change(principal: &str, actor: &str, op: ChangeOp, path: Option<&str>) -> ChangeEntry {
        ChangeEntry {
            id: ChangeId::new(1),
            operation_id: OperationId::new(Uuid::nil()),
            node_id: NodeId::new(Uuid::nil()),
            op,
            path: path.map(|raw| FsPath::parse(raw).unwrap()),
            old_path: None,
            redacted: path.is_none(),
            content_hash: None,
            size_bytes: None,
            principal: principal.to_owned(),
            actor: actor.to_owned(),
            context: None,
            created_at: at(),
        }
    }

    #[test]
    fn history_prints_time_actor_op_and_path_or_redacted() {
        let log = ChangesResponse {
            changes: vec![
                change("ann", "ann", ChangeOp::Write, Some("/w/a.md")),
                change("bob", "bob", ChangeOp::Delete, None),
                change("ann", "bot", ChangeOp::Edit, Some("/w/b.md")),
            ],
            next_cursor: None,
        };
        assert_eq!(
            printed(false, &log),
            format!(
                "{AT_PRINTED}\tann\twrite\t/w/a.md\n{AT_PRINTED}\tbob\tdelete\t<redacted>\n{AT_PRINTED}\tann via bot\tedit\t/w/b.md\n"
            )
        );
    }

    #[test]
    fn who_prints_one_name_or_principal_via_actor() {
        assert_eq!(who("alice", "alice"), "alice");
        assert_eq!(who("alice", "claude-code"), "alice via claude-code");
    }

    #[test]
    fn a_filter_lists_the_change_log() {
        assert!(lists_changes(false, None, Some("bot")));
        assert!(lists_changes(false, Some("ann"), None));
        assert!(lists_changes(true, None, None));
        assert!(!lists_changes(false, None, None));
    }

    #[test]
    fn history_says_on_stderr_when_more_changes_exist() {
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
            "history",
            json!({
                "changes": [{
                    "id": 9, "operation_id": ID_1, "node_id": ID_2, "op": "move",
                    "path": "/w/b.md", "old_path": "/w/a.md", "redacted": false,
                    "content_hash": "ab12", "size_bytes": 5, "principal": "ann", "actor": "ann",
                    "context": {"run": "r1"}, "created_at": AT
                }],
                "next_cursor": 8
            }),
        );
    }
}
