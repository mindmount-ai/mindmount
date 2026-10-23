use serde::{Deserialize, Serialize};

/// Stored per-tenant overrides; `None` means "use the server default".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantSettings {
    pub inline_text_max_bytes: Option<usize>,
    pub snapshot_retention_days: Option<u32>,
    pub snapshot_keep_last: Option<u32>,
}
