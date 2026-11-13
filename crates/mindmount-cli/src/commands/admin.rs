//! Administration: links, ACLs, anchors and tenant settings (`fs:admin`, except
//! `acl readable`).

use std::io::{self, BufRead, IsTerminal, Write};

use clap::Subcommand;
use mindmount_client::Client;
use mindmount_proto::api::{
    AclResponse, AnchorsResponse, CreateLinkRequest, HistorySetting, PurgeRequest, PurgeResponse,
    ReadableIdsResponse, SetAclRequest, TenantSettings,
};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::At;

use super::Respond;
use super::acl_entry::{AclEntryArg, entry_line};
use super::settings::{DEFAULT_VALUE, SettingAssignment, SettingKey};
use crate::output::{Done, Escaped, Printer, Text};

#[derive(Subcommand)]
pub enum AdminCommand {
    /// Create a link (target first, as Unix ln), or delete one with -d.
    Ln {
        /// Let tree, glob and grep descend into the link.
        #[arg(long, conflicts_with = "delete")]
        traverse: bool,
        /// Delete the link at the one path given.
        #[arg(short = 'd', long = "delete")]
        delete: bool,
        /// `<target> <link>`, or `<link>` with -d.
        #[arg(required = true, num_args = 1..=2)]
        paths: Vec<FsPath>,
    },
    /// Read and change ACLs.
    Acl {
        #[command(subcommand)]
        command: AclCommand,
    },
    /// Make a folder an anchor, or remove one.
    Anchor {
        #[command(subcommand)]
        command: AnchorCommand,
    },
    /// Tenant settings.
    Settings {
        #[command(subcommand)]
        command: SettingsCommand,
    },
}

#[derive(Subcommand)]
pub enum AclCommand {
    /// Show the ACL that governs a path: its carrier and entries.
    Get { path: FsPath },
    /// Replace a path's entries (none: admin only), e.g. user:bob=rw group:eng=r tenant:*=r.
    Set {
        path: FsPath,
        entries: Vec<AclEntryArg>,
    },
    /// Remove a path's own entries: it inherits from its parent again.
    Clear { path: FsPath },
    /// The ACL carriers you can read.
    Readable,
}

#[derive(Subcommand)]
pub enum AnchorCommand {
    /// Create an anchor, or change its history policy.
    Set {
        path: FsPath,
        /// `inherit` takes the policy from the folder above, which also turns off an `on`.
        #[arg(long, required = true)]
        history: HistoryArg,
        /// Days a version is kept once its state ended (1 to 365; 30 if not given). With
        /// `--history on` only.
        #[arg(long)]
        window_days: Option<u16>,
    },
    /// Remove an anchor.
    Rm { path: FsPath },
    /// List the anchors at or below a path with their history policy and size.
    Ls { path: FsPath },
    /// Remove the past versions under a path (a file's present version is never removed).
    Purge {
        path: FsPath,
        /// Keep what started at or after this moment (a change id or an RFC 3339 time).
        #[arg(long)]
        before: Option<At>,
        /// Do not ask.
        #[arg(long)]
        yes: bool,
    },
}

/// `--history`'s three values; `inherit` is no setting on the wire.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum HistoryArg {
    On,
    Off,
    Inherit,
}

impl HistoryArg {
    fn setting(self) -> Option<HistorySetting> {
        match self {
            Self::On => Some(HistorySetting::On),
            Self::Off => Some(HistorySetting::Off),
            Self::Inherit => None,
        }
    }
}

#[derive(Subcommand)]
pub enum SettingsCommand {
    /// Show the tenant's overrides (unset: the server default applies).
    Get,
    /// Change only the named settings; key=default clears an override.
    Set {
        #[arg(required = true)]
        assignments: Vec<SettingAssignment>,
    },
}

/// What `ln` was asked to do, once its positional paths are checked against `-d`.
enum LinkAction<'a> {
    Create {
        target: &'a FsPath,
        link: &'a FsPath,
    },
    Delete {
        link: &'a FsPath,
    },
}

/// The rule clap cannot express: `-d` takes the one link to delete, otherwise `<target> <link>`.
fn link_action(delete: bool, paths: &[FsPath]) -> Result<LinkAction<'_>, &'static str> {
    match (delete, paths) {
        (true, [link]) => Ok(LinkAction::Delete { link }),
        (true, _) => Err("ln -d takes the one link to delete"),
        (false, [target, link]) => Ok(LinkAction::Create { target, link }),
        (false, _) => Err("ln takes <target> <link>"),
    }
}

impl AdminCommand {
    /// Rules clap cannot express. A violation is a usage error (exit 2).
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Ln { delete, paths, .. } => link_action(*delete, paths)
                .map(|_| ())
                .map_err(str::to_owned),
            _ => Ok(()),
        }
    }
}

impl Respond for AdminCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Ln {
                traverse,
                delete,
                paths,
            } => match link_action(delete, &paths).map_err(|rule| anyhow::anyhow!(rule))? {
                LinkAction::Delete { link } => {
                    client.delete_link(link).await?;
                    printer.print(&Done::Unlinked(link.clone()))
                }
                LinkAction::Create { target, link } => {
                    let request = CreateLinkRequest {
                        path: link.clone(),
                        target: target.clone(),
                        traverse,
                    };
                    printer.print(&client.create_link(&request).await?)
                }
            },
            Self::Acl { command } => match command {
                AclCommand::Get { path } => printer.print(&client.acl(&path).await?),
                AclCommand::Set { path, entries } => {
                    let request = SetAclRequest {
                        path,
                        entries: entries.into_iter().map(|entry| entry.0).collect(),
                    };
                    printer.print(&client.set_acl(&request).await?)
                }
                AclCommand::Clear { path } => {
                    client.clear_acl(&path).await?;
                    printer.print(&Done::AclCleared(path))
                }
                AclCommand::Readable => printer.print(&client.readable_ids().await?),
            },
            Self::Anchor { command } => match command {
                AnchorCommand::Set {
                    path,
                    history,
                    window_days,
                } => printer.print(
                    &client
                        .put_anchor(&path, history.setting(), window_days)
                        .await?,
                ),
                AnchorCommand::Rm { path } => {
                    client.delete_anchor(&path).await?;
                    printer.print(&Done::AnchorRemoved(path))
                }
                AnchorCommand::Ls { path } => printer.print(&all_anchors(client, &path).await?),
                AnchorCommand::Purge { path, before, yes } => {
                    purge(client, printer, path, before, yes).await
                }
            },
            Self::Settings { command } => match command {
                SettingsCommand::Get => printer.print(&client.tenant_settings().await?),
                SettingsCommand::Set { assignments } => {
                    // A PUT replaces every setting, so start from the current ones: sending
                    // only the named keys would reset the rest. The write is conditional on the
                    // settings read, so another admin's change in between is re-read, not lost.
                    let settings = client
                        .update_tenant_settings(|settings| {
                            for assignment in &assignments {
                                assignment.apply(settings);
                            }
                        })
                        .await?;
                    printer.print(&settings)
                }
            },
        }
    }
}

/// Every anchor at or below `path`, following `next_cursor` page by page.
async fn all_anchors(client: &Client, path: &FsPath) -> anyhow::Result<AnchorsResponse> {
    let mut anchors = Vec::new();
    let mut cursor: Option<FsPath> = None;
    loop {
        let page = client.anchors(path, cursor.as_ref(), None).await?;
        anchors.extend(page.anchors);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => {
                return Ok(AnchorsResponse {
                    anchors,
                    next_cursor: None,
                });
            }
        }
    }
}

/// A purge cannot be undone, so it shows what would go and asks, unless `--yes`. Without a
/// terminal nobody can answer: it refuses instead of guessing.
async fn purge(
    client: &Client,
    printer: &Printer,
    path: FsPath,
    before: Option<At>,
    yes: bool,
) -> anyhow::Result<()> {
    let mut request = PurgeRequest {
        path,
        before,
        dry_run: true,
    };
    if !yes {
        let would = client.purge(&request).await?;
        let summary = format!(
            "{} under {} would be purged",
            Amount(would),
            Escaped(request.path.as_str())
        );
        let stdin = io::stdin();
        if !stdin.is_terminal() {
            anyhow::bail!("{summary}; refusing to purge without a terminal: pass --yes");
        }
        eprint!("{summary}. Continue? [y/N] ");
        io::stderr().flush().ok();
        if !confirmed(stdin.lock())? {
            anyhow::bail!("purge cancelled");
        }
    }
    request.dry_run = false;
    printer.print(&client.purge(&request).await?)
}

/// Whether the answer line is a yes.
fn confirmed(mut input: impl BufRead) -> io::Result<bool> {
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES"))
}

/// "1 version (5 bytes)".
struct Amount(PurgeResponse);

impl std::fmt::Display for Amount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let PurgeResponse { versions, bytes } = self.0;
        let plural = if versions == 1 { "" } else { "s" };
        write!(formatter, "{versions} version{plural} ({bytes} bytes)")
    }
}

impl Text for PurgeResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        let plural = if self.versions == 1 { "" } else { "s" };
        writeln!(
            out,
            "purged {} version{plural}, {} bytes",
            self.versions, self.bytes
        )
    }
}

impl Text for AnchorsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for anchor in &self.anchors {
            let policy = anchor.history.map_or("inherit", |setting| match setting {
                HistorySetting::On => "on",
                HistorySetting::Off => "off",
            });
            let window = anchor
                .window_days
                .map_or("-".into(), |days| days.to_string());
            let since = anchor
                .history_since
                .map_or("-".into(), |since| since.to_rfc3339());
            writeln!(
                out,
                "{}\t{policy}\t{window}\t{since}\t{}\t{}",
                Escaped(anchor.path.as_str()),
                anchor.versions,
                anchor.bytes_inline.saturating_add(anchor.bytes_object)
            )?;
        }
        Ok(())
    }
}

impl Text for AclResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        let origin = if self.explicit {
            "explicit"
        } else {
            "inherited"
        };
        writeln!(
            out,
            "carrier\t{}\t{origin}",
            Escaped(self.carrier_path.as_str())
        )?;
        for entry in &self.entries {
            writeln!(out, "{}", entry_line(entry))?;
        }
        Ok(())
    }
}

impl Text for ReadableIdsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        if self.all {
            return writeln!(out, "all");
        }
        for id in &self.ids {
            writeln!(out, "{id}")?;
        }
        for path in self.paths.iter().flatten() {
            writeln!(out, "path\t{}", Escaped(path.as_str()))?;
        }
        Ok(())
    }
}

impl Text for TenantSettings {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for key in SettingKey::ALL {
            let shown = key.read(self).unwrap_or_else(|| DEFAULT_VALUE.into());
            writeln!(out, "{}\t{shown}", key.as_str())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::types::EntryMeta;

    #[test]
    fn only_a_yes_confirms_a_purge() {
        for (answer, expected) in [
            ("y\n", true),
            ("Yes\n", true),
            ("n\n", false),
            ("\n", false),
            ("", false),
        ] {
            assert_eq!(
                confirmed(answer.as_bytes()).unwrap(),
                expected,
                "{answer:?}"
            );
        }
    }
    use serde_json::json;

    use super::*;
    use crate::output::tests::{ID_1, assert_json_round_trip, entry_wire};

    #[test]
    fn link_action_states_the_ln_rule_once() {
        let a = FsPath::parse("/a").unwrap();
        let b = FsPath::parse("/b").unwrap();
        assert!(matches!(
            link_action(false, &[a.clone(), b.clone()]),
            Ok(LinkAction::Create { .. })
        ));
        assert!(matches!(
            link_action(true, std::slice::from_ref(&a)),
            Ok(LinkAction::Delete { .. })
        ));
        assert_eq!(
            link_action(false, std::slice::from_ref(&a)).err(),
            Some("ln takes <target> <link>")
        );
        assert_eq!(
            link_action(true, &[a, b]).err(),
            Some("ln -d takes the one link to delete")
        );
    }

    #[test]
    fn acl_get_names_the_carrier_and_lists_entries() {
        let acl: AclResponse = serde_json::from_value(serde_json::json!({
            "path": "/s/a.md", "carrier_path": "/s",
            "carrier_id": "00000000-0000-0000-0000-000000000001", "explicit": false,
            "entries": [{"principal_type": "user", "principal_id": "bob",
                         "can_read": true, "can_write": false}]
        }))
        .unwrap();
        assert_eq!(
            crate::output::tests::printed(false, &acl),
            "carrier\t/s\tinherited\nuser:bob\tr\n"
        );
    }

    #[test]
    fn acl_readable_prints_one_record_per_line() {
        let readable: ReadableIdsResponse = serde_json::from_value(serde_json::json!({
            "all": false,
            "ids": ["00000000-0000-0000-0000-000000000001"],
            "paths": ["/a b", "/c"]
        }))
        .unwrap();
        assert_eq!(
            crate::output::tests::printed(false, &readable),
            "00000000-0000-0000-0000-000000000001\npath\t/a b\npath\t/c\n"
        );
    }

    #[test]
    fn settings_get_lists_each_key() {
        let set = TenantSettings {
            inline_max_bytes: Some(1024),
        };
        assert_eq!(
            crate::output::tests::printed(false, &set),
            "inline_max_bytes\t1024\n"
        );
        assert_eq!(
            crate::output::tests::printed(false, &TenantSettings::default()),
            "inline_max_bytes\tdefault\n"
        );
    }

    #[test]
    fn admin_commands_keep_their_json_contract() {
        let mut link = entry_wire();
        link["kind"] = json!("link");
        link["link_target"] = json!("/target");
        link["traverse"] = json!(false);
        assert_json_round_trip::<EntryMeta>("ln", link);
        let mut anchor = entry_wire();
        anchor["kind"] = json!("dir");
        assert_json_round_trip::<EntryMeta>("anchor set", anchor);
        assert_json_round_trip::<AclResponse>(
            "acl get, acl set",
            json!({
                "path": "/s/a.md", "carrier_path": "/s", "carrier_id": ID_1, "explicit": false,
                "entries": [{"principal_type": "group", "principal_id": "eng",
                             "can_read": true, "can_write": true}]
            }),
        );
        assert_json_round_trip::<ReadableIdsResponse>(
            "acl readable",
            json!({"all": false, "ids": [ID_1], "paths": ["/a"]}),
        );
        assert_json_round_trip::<TenantSettings>(
            "settings get, settings set",
            json!({ "inline_max_bytes": 1024 }),
        );
    }
}
