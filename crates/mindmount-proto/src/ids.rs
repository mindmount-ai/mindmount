//! Typed ids. Each wraps the value the wire and the database carry (a UUID or a 64-bit
//! integer) and serializes as that value, so the JSON stays the same; the type keeps one id
//! from being passed where another is expected. None derives `ToSchema`: a wire field names
//! its old type with `schema(value_type = ..)`, so the OpenAPI document does not change.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        #[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
        pub struct $name(Uuid);

        impl $name {
            pub const fn new(id: Uuid) -> Self {
                Self(id)
            }

            /// A fresh random id, for a row this process creates.
            pub fn new_v4() -> Self {
                Self(Uuid::new_v4())
            }
        }

        impl From<$name> for Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        /// The hyphenated UUID: ETags, lock keys and cache file names embed it.
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(raw).map(Self)
            }
        }
    };
}

macro_rules! counter_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        #[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
        pub struct $name(i64);

        impl $name {
            pub const fn new(value: i64) -> Self {
                Self(value)
            }

            pub const fn get(self) -> i64 {
                self.0
            }
        }

        /// The decimal number: ETags and cache file names embed it.
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

uuid_id!(
    /// A node: a file, link or anchor row. It stays the same across moves.
    NodeId
);
uuid_id!(
    /// A node whose ACL entries govern itself and the nodes that inherit from it
    /// (`acl_node_id`). Every carrier is a node; the conversions say where one is used as the
    /// other.
    CarrierId
);
uuid_id!(
    /// One request's change: every audit row the request writes shares it.
    OperationId
);
counter_id!(
    /// One row of the change log.
    ChangeId
);
counter_id!(
    /// A node's version: 1 at creation, one more on every content or metadata write.
    Version
);

impl NodeId {
    /// This node as a carrier: it carries ACL entries, or it is the carrier a link is
    /// checked against.
    pub const fn as_carrier(self) -> CarrierId {
        CarrierId(self.0)
    }
}

impl CarrierId {
    /// The node that carries the entries.
    pub const fn node(self) -> NodeId {
        NodeId(self.0)
    }
}

/// An entity tag as the server sends it (`ETag`) and takes it (`If-Match`): the quoted
/// `"<node>:<version>"` of a file's current version.
/// A client compares tags and never reads them, so any text is a tag; `current_version` is
/// the one reading, for the server and for the mount's cache keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ETag(String);

/// How many hex digits of a version's content hash its tag carries.
const VERSION_TAG_HASH_DIGITS: usize = 8;

impl ETag {
    pub fn current(node_id: NodeId, version: Version) -> Self {
        Self(format!("\"{node_id}:{version}\""))
    }

    /// The tag of a version of a file read at a moment: `"<node>:c<change>:<hash prefix>"`.
    /// The version's start change names it, and the first 8 hex digits of its content's hash
    /// tell its contents apart, since a merge into the version replaces them.
    pub fn version(node_id: NodeId, change_id: ChangeId, sha_hex: &str) -> Self {
        let prefix = sha_hex.get(..VERSION_TAG_HASH_DIGITS).unwrap_or(sha_hex);
        Self(format!("\"{node_id}:c{change_id}:{prefix}\""))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The node and version a current-version tag names; `None` for a weak tag, or text
    /// this server did not make.
    pub fn current_version(&self) -> Option<(NodeId, Version)> {
        let inner = self.0.trim().strip_prefix('"')?.strip_suffix('"')?;
        let (id, version) = inner.split_once(':')?;
        Some((id.parse().ok()?, Version(version.parse().ok()?)))
    }
}

impl From<String> for ETag {
    fn from(raw: String) -> Self {
        Self(raw)
    }
}

impl From<&str> for ETag {
    fn from(raw: &str) -> Self {
        Self(raw.to_owned())
    }
}

impl fmt::Display for ETag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ID: &str = "00000000-0000-0000-0000-000000000007";

    fn node() -> NodeId {
        ID.parse().unwrap()
    }

    #[test]
    fn ids_serialize_as_their_inner_value() {
        assert_eq!(serde_json::to_value(node()).unwrap(), json!(ID));
        assert_eq!(serde_json::from_value::<NodeId>(json!(ID)).unwrap(), node());
        assert_eq!(serde_json::to_value(Version::new(7)).unwrap(), json!(7));
        assert_eq!(
            serde_json::from_value::<ChangeId>(json!(42)).unwrap(),
            ChangeId::new(42)
        );
        assert_eq!(
            serde_json::to_value(ETag::from("\"x\"")).unwrap(),
            json!("\"x\"")
        );
    }

    #[test]
    fn display_is_the_inner_value() {
        assert_eq!(node().to_string(), ID);
        assert_eq!(node().as_carrier().to_string(), ID);
        assert_eq!(Version::new(7).to_string(), "7");
        assert_eq!(ChangeId::new(-1).to_string(), "-1");
    }

    #[test]
    fn a_carrier_is_the_same_node() {
        assert_eq!(node().as_carrier().node(), node());
        assert_eq!(Uuid::from(node().as_carrier()), Uuid::from(node()));
    }

    #[test]
    fn a_version_tag_names_the_change_and_the_hash_prefix() {
        let id = node();
        let tag = ETag::version(id, ChangeId::new(12), "abcdef0123456789");
        assert_eq!(tag.as_str(), format!("\"{id}:c12:abcdef01\""));
        assert_eq!(tag.current_version(), None, "not a current-version tag");
    }

    #[test]
    fn etag_round_trips() {
        let id = NodeId::new_v4();
        let tag = ETag::current(id, Version::new(7));
        assert_eq!(tag.as_str(), format!("\"{id}:7\""));
        assert_eq!(tag.current_version(), Some((id, Version::new(7))));
        assert_eq!(
            ETag::from(format!(" {tag} ")).current_version(),
            Some((id, Version::new(7)))
        );
        assert_eq!(ETag::from("W/\"x\"").current_version(), None);
        assert_eq!(ETag::from("\"not-a-uuid:1\"").current_version(), None);
    }
}
