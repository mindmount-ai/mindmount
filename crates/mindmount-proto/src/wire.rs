//! The HTTP wire contract shared by the server and its clients: header names, routes and
//! query-string shapes.
//!
//! The `?path=` query structs take the path's type as a parameter. A client builds them with
//! `FsPath` (the default), so it sends only valid paths. The server reads them with `String`,
//! so an invalid `?path=` reaches the handler and answers `invalid_path` as JSON, where axum
//! would reject the whole query with plain text.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::{ChangeId, NodeId};
use crate::path::FsPath;
use crate::types::ChangeOp;

pub const TENANT_HEADER: &str = "x-mindmount-tenant";
pub const METADATA_HEADER: &str = "x-mindmount-metadata";
/// `true` or `false`: whether the written file is executable. Without it the file keeps its flag.
pub const EXECUTABLE_HEADER: &str = "x-mindmount-executable";
pub const EXTERNAL_KEY_HEADER: &str = "x-mindmount-external-key";
pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
/// The content hash (`content_hash`, lowercase hex) the written file must have: the server
/// stores nothing and answers `422 content_mismatch` when it does not.
pub const CONTENT_HASH_HEADER: &str = "x-mindmount-content-hash";
/// `true` on a `503` the server sent before the handler started: the request did nothing, so
/// a client may send it again even when it is not idempotent.
pub const NOT_STARTED_HEADER: &str = "x-mindmount-not-started";
/// On a `PUT` with no body: copy the file at this path (percent-encoded, as in a file URL,
/// with its leading `/`) to the request's path, by reference (chunked storage spec, section 5).
pub const COPY_SOURCE_HEADER: &str = "x-mindmount-copy-source";
/// With `COPY_SOURCE_HEADER`: the source's ETag; the copy answers `412` once the source
/// changed.
pub const COPY_SOURCE_IF_MATCH_HEADER: &str = "x-mindmount-copy-source-if-match";
/// The query flag (`?manifest`) asking a file read for the file's manifest instead of its
/// bytes, and a `PUT` or `PATCH` for the written file's manifest beside its entry.
pub const MANIFEST_QUERY: &str = "manifest";

pub mod routes {
    /// Prefix of a file URL; the percent-encoded file path follows it.
    pub const FILES_PREFIX: &str = "/v1/files/";
    /// The server-side pattern matching every URL under [`FILES_PREFIX`].
    pub const FILES_PATTERN: &str = "/v1/files/{*path}";
    pub const STAT: &str = "/v1/stat";
    pub const LIST: &str = "/v1/list";
    pub const GLOB: &str = "/v1/glob";
    pub const GREP: &str = "/v1/grep";
    pub const TREE: &str = "/v1/tree";
    pub const CHANGES: &str = "/v1/changes";
    /// The change feed: a websocket upgrade. Its messages are in [`crate::feed`].
    pub const FEED: &str = "/v1/feed";
    pub const VERSIONS: &str = "/v1/versions";
    pub const RESTORE: &str = "/v1/restore";
    pub const HISTORY_PURGE: &str = "/v1/history/purge";
    pub const TENANT_SETTINGS: &str = "/v1/tenant/settings";
    pub const ACL: &str = "/v1/acl";
    pub const READABLE_IDS: &str = "/v1/acl/readable-ids";
    pub const ANCHORS: &str = "/v1/anchors";
    pub const LINKS: &str = "/v1/links";
    pub const EDIT: &str = "/v1/edit";
    pub const METADATA: &str = "/v1/metadata";
    pub const EXECUTABLE: &str = "/v1/executable";
    pub const MOVE: &str = "/v1/move";
    pub const DELETE_FOLDER: &str = "/v1/delete-folder";
    pub const BATCH: &str = "/v1/batch";
    pub const READ_BATCH: &str = "/v1/read-batch";
    pub const LOOKUP: &str = "/v1/lookup";
}

/// A moment in a tenant's past (`?at=`): a change id, or a time, which means the last change
/// made at or before it. From there, change ids order everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Change(ChangeId),
    Time(DateTime<Utc>),
}

/// `at` is neither a change id nor an RFC 3339 time.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("at must be a change id or an RFC 3339 time, got {0:?}")]
pub struct InvalidAt(String);

impl FromStr for At {
    type Err = InvalidAt;

    /// All digits: a change id. Anything else: an RFC 3339 time.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidAt(raw.to_owned());
        if !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()) {
            let id = raw.parse::<i64>().map_err(|_| invalid())?;
            return Ok(Self::Change(ChangeId::new(id)));
        }
        DateTime::parse_from_rfc3339(raw)
            .map(|time| Self::Time(time.with_timezone(&Utc)))
            .map_err(|_| invalid())
    }
}

impl fmt::Display for At {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Change(id) => write!(f, "{id}"),
            Self::Time(time) => f.write_str(&time.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
        }
    }
}

impl Serialize for At {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for At {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// `GET /v1/stat`; with `at`, the entry as it was then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatQuery<P = FsPath> {
    pub path: P,
    pub at: Option<At>,
}

/// `GET /v1/list`; with `at`, the point-in-time view of the folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListQuery<P = FsPath> {
    pub path: P,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    pub at: Option<At>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesQuery<P = FsPath> {
    pub path: P,
    #[serde(default)]
    pub recursive: bool,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub principal: Option<String>,
    pub actor: Option<String>,
    pub op: Option<ChangeOp>,
    pub cursor: Option<ChangeId>,
    pub limit: Option<usize>,
}

/// `GET /v1/versions`: the versions of the file now at `path`, or of the file `node_id` (a
/// deleted one too); exactly one of the two. Continues before `cursor` (the `next_cursor` of
/// the previous page). A readable file with no versions answers an empty list by `path`; by
/// `node_id`, a file whose history the caller may not see, or that never existed, answers
/// `not_found`, so the two look the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionsQuery<P = FsPath> {
    pub path: Option<P>,
    pub node_id: Option<NodeId>,
    pub cursor: Option<ChangeId>,
    pub limit: Option<usize>,
}

/// `GET /v1/anchors`: the anchors at or below `path`, in path order, continuing after
/// `cursor` (the `next_cursor` of the previous page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchorsQuery<P = FsPath> {
    pub path: P,
    pub cursor: Option<P>,
    pub limit: Option<usize>,
}

/// The `?path=` query of the routes that take only a path (`GET /v1/acl`, the `DELETE`s of
/// `/v1/acl`, `/v1/anchors` and `/v1/links`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathQuery<P = FsPath> {
    pub path: P,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeQuery<P = FsPath> {
    pub path: P,
    pub depth: Option<u32>,
    pub per_dir: Option<usize>,
    pub limit: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(query: impl Serialize) -> String {
        serde_urlencoded::to_string(query).unwrap()
    }

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    /// Every field set, against a literal query string. The server's OpenAPI query parameters
    /// are hand-written strings (`api/search.rs`, `api/browse.rs`), so a renamed field would
    /// desync them without this pin.
    #[test]
    fn every_query_field_has_its_wire_name() {
        let cases = [
            (
                "stat",
                encoded(StatQuery {
                    path: path("/a b"),
                    at: Some(At::Change(ChangeId::new(9))),
                }),
                "path=%2Fa+b&at=9",
            ),
            ("path", encoded(PathQuery { path: path("/a") }), "path=%2Fa"),
            (
                "anchors",
                encoded(AnchorsQuery {
                    path: path("/a"),
                    cursor: Some(path("/a/b")),
                    limit: Some(5),
                }),
                "path=%2Fa&cursor=%2Fa%2Fb&limit=5",
            ),
            (
                "list",
                encoded(ListQuery {
                    path: path("/a"),
                    cursor: Some("c1".into()),
                    limit: Some(5),
                    at: Some(At::Time(at("2026-01-02T03:04:05Z"))),
                }),
                "path=%2Fa&cursor=c1&limit=5&at=2026-01-02T03%3A04%3A05Z",
            ),
            (
                "list without its options",
                encoded(ListQuery {
                    path: path("/a"),
                    cursor: None,
                    limit: None,
                    at: None,
                }),
                "path=%2Fa",
            ),
            (
                "tree",
                encoded(TreeQuery {
                    path: path("/a"),
                    depth: Some(2),
                    per_dir: Some(3),
                    limit: Some(4),
                }),
                "path=%2Fa&depth=2&per_dir=3&limit=4",
            ),
            (
                "changes",
                encoded(ChangesQuery {
                    path: path("/a"),
                    recursive: true,
                    since: Some(at("2026-01-02T03:04:05Z")),
                    until: Some(at("2026-01-02T04:05:06Z")),
                    principal: Some("ann".into()),
                    actor: Some("bot".into()),
                    op: Some(ChangeOp::Write),
                    cursor: Some(ChangeId::new(7)),
                    limit: Some(10),
                }),
                "path=%2Fa&recursive=true&since=2026-01-02T03%3A04%3A05Z\
                 &until=2026-01-02T04%3A05%3A06Z&principal=ann&actor=bot&op=write&cursor=7&limit=10",
            ),
            (
                "versions",
                encoded(VersionsQuery {
                    path: Some(path("/a")),
                    node_id: Some(NodeId::new(uuid::Uuid::nil())),
                    cursor: Some(ChangeId::new(7)),
                    limit: Some(10),
                }),
                "path=%2Fa&node_id=00000000-0000-0000-0000-000000000000&cursor=7&limit=10",
            ),
        ];
        for (name, actual, expected) in cases {
            assert_eq!(actual, expected, "{name}");
        }
    }

    #[test]
    fn changes_query_encodes_its_time_range_and_op() {
        let query = ChangesQuery {
            path: path("/a"),
            recursive: false,
            since: Some(at("2026-01-02T03:04:05Z")),
            until: Some(at("2026-01-02T03:04:06.5Z")),
            principal: None,
            actor: None,
            op: Some(ChangeOp::Delete),
            cursor: None,
            limit: None,
        };
        assert_eq!(
            serde_urlencoded::to_string(query).unwrap(),
            "path=%2Fa&recursive=false&since=2026-01-02T03%3A04%3A05Z&until=2026-01-02T03%3A04%3A06.500Z&op=delete"
        );
    }

    #[test]
    fn at_is_a_change_id_when_all_digits_else_a_time() {
        assert_eq!("42".parse(), Ok(At::Change(ChangeId::new(42))));
        assert_eq!(
            "2026-11-13T10:00:00+02:00".parse(),
            Ok(At::Time(at("2026-11-13T08:00:00Z")))
        );
        for bad in [
            "",
            "-1",
            "4 2",
            "yesterday",
            "2026-11-13",
            "99999999999999999999",
        ] {
            assert!(bad.parse::<At>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn at_round_trips_through_its_text() {
        for raw in ["7", "2026-01-02T03:04:05.250Z"] {
            let parsed: At = raw.parse().unwrap();
            assert_eq!(parsed.to_string(), raw);
        }
    }
}
