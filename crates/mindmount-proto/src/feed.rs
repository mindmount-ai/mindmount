//! The messages of the change feed websocket (`GET /v1/feed`), as JSON text frames.
//!
//! A message carries its variant in `type`, a [`Line`] in `kind`. A cursor is an opaque
//! string to the mount: it only hands back the one the server sent.

use serde::{Deserialize, Serialize};

use crate::path::FsPath;
use crate::types::EntryMeta;

/// What the server sends to a mount.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Sent first. `cursor` is the point to subscribe from.
    Hello {
        cursor: String,
        max_folders: u32,
        idle_secs: u32,
    },
    /// One check's lines for this mount, in row order.
    Lines { lines: Vec<Line> },
    /// Sent after the catch-up lines of a `subscribe`.
    Confirmed {
        folders: Vec<FsPath>,
        refused: Vec<Refused>,
    },
    /// The heartbeat after a successful check, after its lines. `age_ms` runs from taking the
    /// snapshot to sending, so the mount counts its trust window from the snapshot.
    Cursor { cursor: String, age_ms: u32 },
    /// The mount drops all trust and every subscription, and subscribes again from `cursor`.
    StartOver { cursor: String },
    /// The connection ends now; the mount reconnects.
    GoingAway { reason: GoingAwayReason },
}

/// What a mount sends to the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MountMessage {
    /// Subscribe these folders, catching up from `cursor`.
    Subscribe {
        folders: Vec<FsPath>,
        cursor: String,
    },
    /// The mount dropped these folders.
    Unsubscribe { folders: Vec<FsPath> },
}

/// One change for a subscribed folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
// Most lines are entries, so boxing `meta` would add an allocation per line to save space in the rare rest.
#[allow(clippy::large_enum_variant)]
pub enum Line {
    /// `meta` is what `GET /v1/stat` returns for this token.
    Entry { path: FsPath, meta: EntryMeta },
    /// Stat would answer not found.
    Gone { path: FsPath },
    /// The folder's cache can no longer be patched line by line: list it again.
    Relist { folder: FsPath },
    /// The subscription ended.
    Ended { folder: FsPath, reason: EndReason },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub path: FsPath,
    pub reason: RefuseReason,
}

/// Never a reason that tells a caller whether a path it cannot read exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefuseReason {
    Link,
    OutsidePaths,
    Limit,
    /// The token's stat does not show the folder: it does not exist, or the token cannot
    /// read it. One answer for both, so a refusal never tells which.
    NotVisible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Link,
    AccessChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoingAwayReason {
    Age,
    Drain,
    Token,
    Slow,
}

/// Websocket close codes of the feed.
pub mod close_code {
    /// The mount unmounts.
    pub const NORMAL: u16 = 1000;
    /// A drain or the connection's age limit.
    pub const GOING_AWAY: u16 = 1001;
    /// A message that is not a feed message: from the mount, the server closes with it; from
    /// the server, the mount does. A message over the size limit, or a frame that is not
    /// valid UTF-8, breaks the socket instead, and no close frame can follow.
    pub const PROTOCOL: u16 = 1002;
    /// The token passed its `exp`, after `going_away {token}`. The mount backs off as after a
    /// failed attempt.
    pub const POLICY: u16 = 1008;
    /// RFC 6455 "internal error": a database error kept the server from answering a
    /// `subscribe` cursor, or the connection's (tenant, caller) group failed three checks in a
    /// row. No `going_away` comes before it; the mount backs off as after a failed attempt.
    pub const INTERNAL: u16 = 1011;
    /// The connection's send queue is full.
    pub const TRY_AGAIN_LATER: u16 = 1013;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn check<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(
        value: T,
        expected: serde_json::Value,
    ) {
        assert_eq!(serde_json::to_value(&value).unwrap(), expected);
        assert_eq!(serde_json::from_value::<T>(expected).unwrap(), value);
    }

    #[test]
    fn feed_messages_have_the_spec_json() {
        check(
            ServerMessage::Hello {
                cursor: "10:12:10".into(),
                max_folders: 2000,
                idle_secs: 20,
            },
            json!({"type":"hello","cursor":"10:12:10","max_folders":2000,"idle_secs":20}),
        );
        check(
            ServerMessage::Cursor {
                cursor: "10:12:10".into(),
                age_ms: 3,
            },
            json!({"type":"cursor","cursor":"10:12:10","age_ms":3}),
        );
        check(
            ServerMessage::StartOver {
                cursor: "5:5:".into(),
            },
            json!({"type":"start_over","cursor":"5:5:"}),
        );
        check(
            ServerMessage::GoingAway {
                reason: GoingAwayReason::Slow,
            },
            json!({"type":"going_away","reason":"slow"}),
        );
        check(
            ServerMessage::Confirmed {
                folders: vec![path("/a")],
                refused: vec![
                    Refused {
                        path: path("/b"),
                        reason: RefuseReason::OutsidePaths,
                    },
                    Refused {
                        path: path("/c"),
                        reason: RefuseReason::Limit,
                    },
                    Refused {
                        path: path("/d"),
                        reason: RefuseReason::Link,
                    },
                ],
            },
            json!({"type":"confirmed","folders":["/a"],"refused":[
                {"path":"/b","reason":"outside_paths"},
                {"path":"/c","reason":"limit"},
                {"path":"/d","reason":"link"}]}),
        );
        check(
            MountMessage::Subscribe {
                folders: vec![path("/a")],
                cursor: "1:2:".into(),
            },
            json!({"type":"subscribe","folders":["/a"],"cursor":"1:2:"}),
        );
        check(
            MountMessage::Unsubscribe {
                folders: vec![path("/a")],
            },
            json!({"type":"unsubscribe","folders":["/a"]}),
        );

        let gone = Line::Gone { path: path("/a/b") };
        check(gone.clone(), json!({"kind":"gone","path":"/a/b"}));
        check(
            Line::Relist { folder: path("/a") },
            json!({"kind":"relist","folder":"/a"}),
        );
        check(
            Line::Ended {
                folder: path("/a"),
                reason: EndReason::AccessChanged,
            },
            json!({"kind":"ended","folder":"/a","reason":"access_changed"}),
        );
        let meta = EntryMeta::implicit_dir(path("/a"), true);
        let entry = Line::Entry {
            path: path("/a"),
            meta: meta.clone(),
        };
        check(
            entry.clone(),
            json!({"kind":"entry","path":"/a","meta":serde_json::to_value(&meta).unwrap()}),
        );
        check(
            ServerMessage::Lines {
                lines: vec![entry, gone],
            },
            json!({"type":"lines","lines":[
                {"kind":"entry","path":"/a","meta":serde_json::to_value(&meta).unwrap()},
                {"kind":"gone","path":"/a/b"}]}),
        );
        for (reason, name) in [
            (GoingAwayReason::Age, "age"),
            (GoingAwayReason::Drain, "drain"),
            (GoingAwayReason::Token, "token"),
        ] {
            check(reason, json!(name));
        }
        check(EndReason::Link, json!("link"));
    }

    #[test]
    fn unknown_message_type_is_rejected() {
        assert!(serde_json::from_str::<MountMessage>(r#"{"type":"hello"}"#).is_err());
    }
}
