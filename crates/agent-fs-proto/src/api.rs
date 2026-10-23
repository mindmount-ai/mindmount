use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::path::FsPath;

/// Stored per-tenant overrides; `None` means "use the server default".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantSettings {
    pub inline_text_max_bytes: Option<usize>,
    pub snapshot_retention_days: Option<u32>,
    pub snapshot_keep_last: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalType {
    User,
    Group,
    Tenant,
}

impl PrincipalType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
            Self::Tenant => "tenant",
        }
    }

    pub fn from_stored(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "group" => Some(Self::Group),
            "tenant" => Some(Self::Tenant),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclEntry {
    pub principal_type: PrincipalType,
    pub principal_id: String,
    pub can_read: bool,
    pub can_write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetAclRequest {
    pub path: FsPath,
    pub entries: Vec<AclEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclResponse {
    pub path: FsPath,
    pub carrier_path: FsPath,
    pub carrier_id: Uuid,
    /// True when `path` itself is the carrier.
    pub explicit: bool,
    pub entries: Vec<AclEntry>,
}

/// Describes the ACL only: the token's `paths` restriction still applies on top of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadableIdsResponse {
    /// True for admin/root callers: no ACL filter applies.
    pub all: bool,
    pub ids: Vec<Uuid>,
}
