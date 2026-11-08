//! Server-side typed values: the resolved tenant (and, from N5, a content digest).

use std::fmt;

use uuid::Uuid;

/// A tenant's row id, resolved once per request from the external id the token names
/// (`TenantRegistry::resolve`). Every tenant-scoped query, transaction and key takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct TenantId(Uuid);

impl TenantId {
    pub const fn new(id: Uuid) -> Self {
        Self(id)
    }

    /// The id of a tenant this process creates.
    pub fn new_v4() -> Self {
        Self(Uuid::new_v4())
    }
}

/// The hyphenated UUID. Row-level security compares `agent_fs.tenant` with this text, and
/// blob keys and advisory lock keys embed it, so it must stay exactly `Uuid`'s form.
impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_id_prints_as_its_uuid() {
        let id = Uuid::new_v4();
        assert_eq!(TenantId::new(id).to_string(), id.to_string());
    }
}
