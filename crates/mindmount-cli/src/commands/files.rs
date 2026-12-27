use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Subcommand;
use mindmount_client::reqwest::Body;
use mindmount_client::{Client, WriteOptions};
use mindmount_proto::api::{
    DeleteFolderResponse, EditRequest, LookupRequest, LookupResponse, MoveResponse,
    SetMetadataRequest, TreeResponse,
};
use mindmount_proto::content_hash::ContentHash;
use mindmount_proto::ids::{NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse, NodeKind};
use mindmount_proto::wire::TreeQuery;
use tokio_util::io::ReaderStream;

use super::{Respond, STDIN_MARKER};
use crate::output::{Done, Escaped, Printer, Text, Written, truncated_notice};

#[derive(Subcommand)]
pub enum FileCommand {
    /// List a folder.
    Ls { path: FsPath },
    /// Print files to stdout, one after the other.
    Cat {
        #[arg(required = true)]
        paths: Vec<FsPath>,
    },
    /// Upload a local file ("-" for stdin).
    Put { local: PathBuf, remote: FsPath },
    /// Move or rename.
    Mv {
        from: FsPath,
        to: FsPath,
        #[arg(long)]
        overwrite: bool,
    },
    /// Show an entry's metadata.
    Stat { path: FsPath },
    /// Walk a folder breadth-first.
    Tree {
        path: FsPath,
        /// How many levels to descend.
        #[arg(short = 'L')]
        depth: Option<u32>,
        /// Children listed per folder before it is cut.
        #[arg(long)]
        per_dir: Option<usize>,
        /// Entries in total.
        #[arg(short = 'n')]
        limit: Option<usize>,
    },
    /// Replace text in a file: once, or every occurrence with --all.
    Edit {
        path: FsPath,
        #[arg(long)]
        old: String,
        #[arg(long)]
        new: String,
        #[arg(long = "all")]
        replace_all: bool,
        /// Edit only while the file is at this version.
        #[arg(long)]
        if_version: Option<i64>,
    },
    /// Delete a file, or a folder and everything under it with -r.
    Rm {
        path: FsPath,
        #[arg(short = 'r')]
        recursive: bool,
    },
    /// Set an entry's metadata JSON (read it with `stat`).
    Meta {
        #[command(subcommand)]
        command: MetaCommand,
    },
    /// Find entries by node id or external key.
    #[command(group(clap::ArgGroup::new("by").required(true).multiple(true).args(["ids", "keys"])))]
    Lookup {
        #[arg(long = "id")]
        ids: Vec<NodeId>,
        #[arg(long = "key")]
        keys: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum MetaCommand {
    /// Replace the metadata JSON.
    Set {
        path: FsPath,
        /// Named `metadata`, not `json`: an argument id equal to the global `--json` flag's
        /// makes clap panic on access.
        #[arg(value_parser = parse_json, value_name = "JSON")]
        metadata: serde_json::Value,
        #[arg(long)]
        if_version: Option<i64>,
    },
}

/// The length to send for a local file: only a non-empty regular file's. A FIFO, a process
/// substitution (`/dev/fd/N`) or a device has no meaningful length, and a `/proc` file is a
/// regular file that reports 0 whatever it holds, so these are uploaded as stdin is, with an
/// unknown length; a truly empty file loses nothing by going that way. A file that grows
/// while it is sent is uploaded up to its length at open, as with `curl -T`.
fn known_length(metadata: &std::fs::Metadata) -> Option<u64> {
    (metadata.is_file() && metadata.len() > 0).then_some(metadata.len())
}

/// The content hash of the first `length` bytes of a local file (what its upload sends),
/// read once before the upload, so the server refuses a body that changed meanwhile. Read on
/// the blocking pool: it may be GiBs.
async fn local_content_hash(local: &Path, length: u64) -> anyhow::Result<ContentHash> {
    let path = local.to_owned();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path)?;
        crate::hash::hash_reader(io::Read::take(file, length))
    })
    .await?
    .with_context(|| format!("cannot hash local file {}", local.display()))
}

fn parse_json(raw: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(raw).map_err(|error| format!("not JSON: {error}"))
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
            Self::Cat { paths } => super::cat::cat(client, printer, paths).await,
            Self::Put { local, remote } => {
                if local.as_os_str() == STDIN_MARKER {
                    let body = Body::wrap_stream(ReaderStream::new(tokio::io::stdin()));
                    return printer.print(&Written(client.put(&remote, body, None).await?));
                }
                let file = tokio::fs::File::open(&local)
                    .await
                    .with_context(|| format!("cannot open local file {}", local.display()))?;
                let metadata = file
                    .metadata()
                    .await
                    .with_context(|| format!("cannot read local file {}", local.display()))?;
                let body = Body::wrap_stream(ReaderStream::new(file));
                let written = match known_length(&metadata) {
                    Some(length) => {
                        let opts = WriteOptions {
                            content_length: Some(length),
                            content_hash: Some(local_content_hash(&local, length).await?),
                            ..WriteOptions::default()
                        };
                        client.put_with(&remote, body, &opts).await?
                    }
                    None => client.put(&remote, body, None).await?,
                };
                printer.print(&Written(written))
            }
            Self::Mv {
                from,
                to,
                overwrite,
            } => printer.print(&client.move_path(&from, &to, overwrite).await?),
            Self::Stat { path } => printer.print(&client.stat(&path).await?),
            Self::Tree {
                path,
                depth,
                per_dir,
                limit,
            } => {
                let query = TreeQuery {
                    path,
                    depth,
                    per_dir,
                    limit,
                };
                printer.print(&client.tree(&query).await?)
            }
            Self::Edit {
                path,
                old,
                new,
                replace_all,
                if_version,
            } => {
                let request = EditRequest {
                    path,
                    old,
                    new,
                    replace_all,
                    if_version: if_version.map(Version::new),
                };
                printer.print(&Written(client.edit(&request).await?))
            }
            Self::Rm {
                path,
                recursive: false,
            } => {
                client.delete(&path).await?;
                printer.print(&Done::Deleted(path))
            }
            Self::Rm {
                path,
                recursive: true,
            } => printer.print(&client.delete_folder(&path).await?),
            Self::Meta {
                command:
                    MetaCommand::Set {
                        path,
                        metadata,
                        if_version,
                    },
            } => {
                let request = SetMetadataRequest {
                    path,
                    metadata,
                    if_version: if_version.map(Version::new),
                };
                printer.print(&Written(client.set_metadata(&request).await?))
            }
            Self::Lookup { ids, keys } => {
                let request = LookupRequest {
                    node_ids: (!ids.is_empty()).then_some(ids),
                    external_keys: (!keys.is_empty()).then_some(keys),
                };
                printer.print(&client.lookup(&request).await?)
            }
        }
    }
}

impl Text for ListResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(
                out,
                "{}\t{size}\t{}",
                entry.kind,
                Escaped(entry.name.as_str())
            )?;
        }
        Ok(())
    }
}

impl Text for MoveResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "moved {} node(s)", self.moved)
    }
}

impl Text for EntryMeta {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "path\t{}", Escaped(self.path.as_str()))?;
        writeln!(out, "kind\t{}", self.kind)?;
        let optional: [(&str, Option<String>); 13] = [
            ("size_bytes", self.size_bytes.map(|v| v.to_string())),
            ("version", self.version.map(|v| v.to_string())),
            (
                "etag",
                self.etag.as_ref().map(|tag| tag.as_str().to_owned()),
            ),
            ("media_type", self.media_type.clone()),
            ("content_hash", self.content_hash.clone()),
            ("created_at", self.created_at.map(|t| t.to_rfc3339())),
            ("created_by", self.created_by.clone()),
            ("modified_at", self.modified_at.map(|t| t.to_rfc3339())),
            ("modified_by", self.modified_by.clone()),
            ("node_id", self.node_id.map(|id| id.to_string())),
            (
                "link_target",
                self.link_target.as_ref().map(ToString::to_string),
            ),
            ("executable", self.executable.map(|flag| flag.to_string())),
            ("metadata", self.metadata.as_ref().map(ToString::to_string)),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                writeln!(out, "{name}\t{}", Escaped(&value))?;
            }
        }
        writeln!(out, "implicit\t{}", self.implicit)?;
        writeln!(out, "can_write\t{}", self.can_write)
    }
}

const TREE_INDENT: &str = "  ";

impl Text for TreeResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let indent = TREE_INDENT.repeat(entry.depth.saturating_sub(1) as usize);
            let name = Escaped(entry.path.name());
            match (&entry.link_target, entry.kind) {
                (Some(target), _) => {
                    writeln!(out, "{indent}{name} -> {}", Escaped(target.as_str()))?
                }
                (None, NodeKind::Dir) => writeln!(out, "{indent}{name}/")?,
                (None, _) => writeln!(out, "{indent}{name}")?,
            }
        }
        Ok(())
    }

    fn notices(&self) -> Vec<String> {
        let cut_folders = self
            .more
            .iter()
            .map(|folder| format!("{}: more entries than --per-dir", Escaped(folder.as_str())));
        cut_folders
            .chain(self.truncated_reason.map(truncated_notice))
            .collect()
    }
}

impl Text for DeleteFolderResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "deleted {} file(s)", self.deleted)
    }
}

impl Text for LookupResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(
                out,
                "{}\t{size}\t{}",
                entry.kind,
                Escaped(entry.path.as_str())
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::api::TruncatedReason;
    use serde_json::json;

    use super::*;
    use crate::output::tests::{assert_json_round_trip, entry_wire, noticed};

    #[test]
    fn only_a_regular_file_has_a_known_length() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"hello").unwrap();
        assert_eq!(known_length(&file.as_file().metadata().unwrap()), Some(5));
        let device = std::fs::metadata("/dev/null").unwrap();
        assert_eq!(known_length(&device), None);
        let empty = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(known_length(&empty.as_file().metadata().unwrap()), None);
    }

    /// A `/proc` file is a regular file that reports a length of 0 whatever it holds.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_proc_file_has_no_known_length() {
        let status = std::fs::metadata("/proc/self/status").unwrap();
        assert!(status.is_file());
        assert_eq!(known_length(&status), None);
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

    #[test]
    fn a_listing_escapes_control_characters_in_names() {
        let mut file = EntryMeta::implicit_dir(FsPath::parse("/d/a").unwrap(), true);
        file.kind = NodeKind::File;
        file.size_bytes = Some(1);
        file.name = "x\n/etc/passwd".into();
        let listing = ListResponse {
            entries: vec![file],
            next_cursor: None,
        };
        assert_eq!(
            crate::output::tests::printed(false, &listing),
            "file\t1\tx\\n/etc/passwd\n"
        );
    }

    #[test]
    fn stat_prints_one_field_per_line_and_skips_unset_ones() {
        let mut entry = EntryMeta::implicit_dir(FsPath::parse("/d").unwrap(), true);
        entry.implicit = false;
        let text = crate::output::tests::printed(false, &entry);
        assert!(text.starts_with("path\t/d\nkind\tdir\n"), "{text}");
        assert!(!text.contains("version"), "{text}");
    }

    #[test]
    fn tree_indents_by_depth_and_marks_folders() {
        let tree: TreeResponse = serde_json::from_value(serde_json::json!({
            "entries": [
                {"path": "/t/a.md", "kind": "file", "implicit": false, "depth": 1,
                 "link_target": null, "size_bytes": 1},
                {"path": "/t/sub", "kind": "dir", "implicit": true, "depth": 1,
                 "link_target": null, "size_bytes": null},
                {"path": "/t/sub/b.md", "kind": "file", "implicit": false, "depth": 2,
                 "link_target": null, "size_bytes": 1}
            ],
            "more": [], "complete": true, "truncated_reason": null
        }))
        .unwrap();
        assert_eq!(
            crate::output::tests::printed(false, &tree),
            "a.md\nsub/\n  b.md\n"
        );
    }

    #[test]
    fn tree_notes_cut_folders_and_truncation_on_stderr() {
        let tree = TreeResponse::new(
            vec![],
            vec![FsPath::parse("/t/sub").unwrap()],
            Some(TruncatedReason::Bytes),
        );
        assert_eq!(crate::output::tests::printed(false, &tree), "");
        assert_eq!(
            noticed(false, &tree),
            "/t/sub: more entries than --per-dir\nresults truncated: bytes\n"
        );
    }

    #[test]
    fn file_commands_keep_their_json_contract() {
        assert_json_round_trip::<EntryMeta>("stat", entry_wire());
        assert_json_round_trip::<ListResponse>(
            "ls",
            json!({"entries": [entry_wire()], "next_cursor": null}),
        );
        assert_json_round_trip::<MoveResponse>(
            "mv",
            json!({"from": "/a.md", "to": "/b.md", "moved": 1}),
        );
        assert_json_round_trip::<TreeResponse>(
            "tree",
            json!({
                "entries": [
                    {"path": "/t/sub", "kind": "dir", "implicit": true, "depth": 1,
                     "link_target": null, "size_bytes": null},
                    {"path": "/t/l", "kind": "link", "implicit": false, "depth": 1,
                     "link_target": "/x", "size_bytes": null}
                ],
                "more": ["/t/sub"],
                "complete": true,
                "truncated_reason": null
            }),
        );
        assert_json_round_trip::<DeleteFolderResponse>("rm -r", json!({"deleted": 2}));
        assert_json_round_trip::<LookupResponse>("lookup", json!({"entries": [entry_wire()]}));
    }
}
