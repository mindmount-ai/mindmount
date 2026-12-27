//! What a feed line does to the record the mount holds (spec decision 5, "A line never replaces
//! newer state").

use mindmount_proto::feed::Line;
use mindmount_proto::types::{EntryMeta, NodeKind};
use mindmount_proto::{NodeId, Version};

/// What the mount holds at a line's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// No record, and no listing of the folder that answers for the name.
    Nothing,
    /// A kept `404`.
    Absent,
    /// An entry; the fields a line is compared by.
    Entry {
        node_id: Option<NodeId>,
        version: Option<Version>,
        kind: NodeKind,
        size: Option<i64>,
        /// A file's flag, which has no version. A record without it counts as not executable.
        executable: bool,
    },
    /// A listing of the folder without the name.
    ListedWithout,
}

impl Held {
    pub fn entry(meta: &EntryMeta) -> Self {
        Self::Entry {
            node_id: meta.node_id,
            version: meta.version,
            kind: meta.kind,
            size: meta.size_bytes,
            executable: meta.executable.unwrap_or(false),
        }
    }
}

/// What the mount does with a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAction {
    /// The mount already holds this state, or a newer one of the same node.
    Ignore,
    /// Apply the line as its kind says.
    Apply,
    /// Drop the record and the name's place in the folder's listing: the path falls back to the
    /// 1 s rule, and its next use asks the server.
    Drop,
}

/// The one line rule: what a line does to what the mount holds at its path (decision 5, "A
/// line never replaces newer state"). In order:
/// 1. **`relist` and `ended` are applied**: they are about the folder's subscription, not about
///    one record.
/// 2. **A line that matches what the mount holds is ignored**: an `entry` with the same node,
///    version, kind and size, or a `gone` where an absence or a listing without the name is
///    held. This covers the mount's own changes, with no mount id.
/// 3. **An `entry` for the held node at a lower or equal version is ignored**: the mount holds
///    newer state, such as its own save v6 acknowledged before a v5 line arrives.
///    With another executable flag at the same version it drops the record: the flag has no
///    version, so nothing tells which state is newer.
/// 4. **An `entry` for the held node at a higher version, or any line where nothing is held,
///    is applied.** Where nothing is held the line can be older than the server only by
///    changes committed after its check, and those arrive as lines of the next check.
/// 5. **Every other line drops the record**: another node, a `gone` where an entry is held,
///    an `entry` where an absence or a listing without the name is held. A line is built at
///    check time, and an answer or the mount's own save can land after that and before the
///    line. Versions order the states of one node only, and a delete and re-create is a new
///    node, so nothing tells which state is newer. A dropped record costs one request and is never wrong.
pub fn decide(held: &Held, line: &Line) -> LineAction {
    let meta = match line {
        Line::Relist { .. } | Line::Ended { .. } => return LineAction::Apply,
        Line::Entry { meta, .. } => Some(meta),
        Line::Gone { .. } => None,
    };
    match (held, meta) {
        (Held::Absent | Held::ListedWithout, None) => LineAction::Ignore,
        (Held::Entry { .. }, Some(meta)) if *held == Held::entry(meta) => LineAction::Ignore,
        (
            Held::Entry {
                node_id: Some(node_id),
                version: Some(held_version),
                executable,
                ..
            },
            Some(EntryMeta {
                node_id: Some(line_node),
                version: Some(line_version),
                executable: line_executable,
                ..
            }),
        ) if line_node == node_id => {
            if line_version == held_version && line_executable.unwrap_or(false) != *executable {
                LineAction::Drop
            } else if line_version <= held_version {
                LineAction::Ignore
            } else {
                LineAction::Apply
            }
        }
        (Held::Nothing, _) => LineAction::Apply,
        _ => LineAction::Drop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindmount_proto::path::FsPath;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn file(node_id: NodeId, version: i64, size: i64) -> EntryMeta {
        let mut meta = EntryMeta::implicit_dir(path("/p/f"), true);
        meta.kind = NodeKind::File;
        meta.implicit = false;
        meta.node_id = Some(node_id);
        meta.version = Some(Version::new(version));
        meta.size_bytes = Some(size);
        meta
    }

    fn entry_line(meta: &EntryMeta) -> Line {
        Line::Entry {
            path: meta.path.clone(),
            meta: meta.clone(),
        }
    }

    fn gone_line() -> Line {
        Line::Gone { path: path("/p/f") }
    }

    #[test]
    fn a_matching_line_is_ignored() {
        let held = file(NodeId::new_v4(), 3, 10);
        assert_eq!(
            decide(&Held::entry(&held), &entry_line(&held)),
            LineAction::Ignore
        );
        let implicit = EntryMeta::implicit_dir(path("/p/d"), true);
        assert_eq!(
            decide(&Held::entry(&implicit), &entry_line(&implicit)),
            LineAction::Ignore
        );
        assert_eq!(decide(&Held::Absent, &gone_line()), LineAction::Ignore);
        assert_eq!(
            decide(&Held::ListedWithout, &gone_line()),
            LineAction::Ignore
        );
    }

    #[test]
    fn another_flag_at_the_same_version_drops_the_record() {
        let held = file(NodeId::new_v4(), 3, 10);
        let with_flag = |executable| {
            let mut meta = held.clone();
            meta.executable = executable;
            meta
        };
        let on = with_flag(Some(true));
        for (known, sent) in [(&held, &on), (&on, &held), (&with_flag(Some(false)), &on)] {
            assert_eq!(
                decide(&Held::entry(known), &entry_line(sent)),
                LineAction::Drop
            );
        }
        assert_eq!(
            decide(&Held::entry(&held), &entry_line(&with_flag(Some(false)))),
            LineAction::Ignore,
            "a server that leaves the flag out says the same"
        );
    }

    #[test]
    fn an_older_or_equal_version_of_the_held_node_is_ignored() {
        let node = NodeId::new_v4();
        let own_save = Held::entry(&file(node, 6, 60));
        assert_eq!(
            decide(&own_save, &entry_line(&file(node, 5, 50))),
            LineAction::Ignore
        );
        assert_eq!(
            decide(&own_save, &entry_line(&file(node, 6, 61))),
            LineAction::Ignore
        );
    }

    #[test]
    fn a_newer_version_of_the_held_node_is_applied() {
        let node = NodeId::new_v4();
        assert_eq!(
            decide(
                &Held::entry(&file(node, 5, 50)),
                &entry_line(&file(node, 6, 60))
            ),
            LineAction::Apply
        );
    }

    #[test]
    fn a_line_for_a_path_with_no_record_is_applied() {
        assert_eq!(
            decide(&Held::Nothing, &entry_line(&file(NodeId::new_v4(), 1, 1))),
            LineAction::Apply
        );
        assert_eq!(decide(&Held::Nothing, &gone_line()), LineAction::Apply);
    }

    #[test]
    fn a_line_for_another_node_drops_the_record() {
        // The file was deleted and written again: the mount holds its own save (node B, version
        // 1), then a line about the old node A arrives at a higher version. Versions order one
        // node only, so A's version says nothing about B.
        let written_again = Held::entry(&file(NodeId::new_v4(), 1, 10));
        assert_eq!(
            decide(&written_again, &entry_line(&file(NodeId::new_v4(), 7, 10))),
            LineAction::Drop
        );
    }

    #[test]
    fn a_gone_where_an_entry_is_held_drops() {
        let held = Held::entry(&file(NodeId::new_v4(), 2, 5));
        assert_eq!(decide(&held, &gone_line()), LineAction::Drop);
    }

    #[test]
    fn a_gone_for_an_implicit_child_drops() {
        let implicit = EntryMeta::implicit_dir(path("/p/f"), true);
        assert_eq!(
            decide(&Held::entry(&implicit), &gone_line()),
            LineAction::Drop
        );
    }

    #[test]
    fn an_entry_where_an_absence_or_a_listing_without_the_name_is_held_drops() {
        let line = entry_line(&file(NodeId::new_v4(), 1, 1));
        assert_eq!(decide(&Held::Absent, &line), LineAction::Drop);
        assert_eq!(decide(&Held::ListedWithout, &line), LineAction::Drop);
    }

    #[test]
    fn folder_lines_are_always_applied() {
        let held = Held::entry(&file(NodeId::new_v4(), 2, 5));
        let relist = Line::Relist {
            folder: path("/p/f"),
        };
        let ended = Line::Ended {
            folder: path("/p/f"),
            reason: mindmount_proto::feed::EndReason::AccessChanged,
        };
        assert_eq!(decide(&held, &relist), LineAction::Apply);
        assert_eq!(decide(&Held::Absent, &ended), LineAction::Apply);
    }
}
