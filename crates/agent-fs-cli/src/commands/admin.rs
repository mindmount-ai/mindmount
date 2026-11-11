//! Administration: links, ACLs, anchors and tenant settings (`fs:admin`, except
//! `acl readable`).

use std::io::{self, Write};

use agent_fs_client::Client;
use agent_fs_proto::api::{
    AclResponse, CreateLinkRequest, PutAnchorRequest, ReadableIdsResponse, SetAclRequest,
    TenantSettings,
};
use agent_fs_proto::path::FsPath;
use clap::{Subcommand, ValueEnum};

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
    /// Make a folder an anchor (to keep versions), or remove one.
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
    /// Create or update an anchor.
    Set {
        path: FsPath,
        #[arg(long, value_enum, default_value_t = Snapshots::Inherit)]
        snapshots: Snapshots,
    },
    /// Remove an anchor.
    Rm { path: FsPath },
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

/// An anchor's version policy for its subtree: on keeps non-current versions, off keeps none.
#[derive(Clone, Copy, ValueEnum)]
pub enum Snapshots {
    On,
    Off,
    Inherit,
}

impl Snapshots {
    fn policy(self) -> Option<bool> {
        match self {
            Self::On => Some(true),
            Self::Off => Some(false),
            Self::Inherit => None,
        }
    }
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
                AnchorCommand::Set { path, snapshots } => {
                    let request = PutAnchorRequest {
                        path,
                        snapshots: snapshots.policy(),
                    };
                    printer.print(&client.put_anchor(&request).await?)
                }
                AnchorCommand::Rm { path } => {
                    client.delete_anchor(&path).await?;
                    printer.print(&Done::AnchorRemoved(path))
                }
            },
            Self::Settings { command } => match command {
                SettingsCommand::Get => printer.print(&client.tenant_settings().await?),
                SettingsCommand::Set { assignments } => {
                    // A PUT replaces every setting, so start from the current ones: sending
                    // only the named keys would reset the rest, and a reset retention can
                    // let the next pruning delete versions. The write is conditional on the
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
    use agent_fs_proto::types::EntryMeta;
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
    fn settings_get_lists_the_three_keys_in_order() {
        let settings = TenantSettings {
            inline_text_max_bytes: Some(1024),
            snapshot_retention_days: None,
            snapshot_keep_last: Some(5),
        };
        assert_eq!(
            crate::output::tests::printed(false, &settings),
            "inline_text_max_bytes\t1024\nsnapshot_retention_days\tdefault\nsnapshot_keep_last\t5\n"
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
            json!({
                "inline_text_max_bytes": 1024,
                "snapshot_retention_days": 30,
                "snapshot_keep_last": 5
            }),
        );
    }
}
