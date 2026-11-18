//! Server-side typed values: the resolved tenant and a `Content-Digest` digest.

use std::fmt;

use sha2::Digest;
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

/// The hyphenated UUID. Row-level security compares `mindmount.tenant` with this text, and
/// chunk keys and advisory lock keys embed it, so it must stay exactly `Uuid`'s form.
impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// A plain SHA-256 digest, as `Content-Digest` carries it (RFC 9530). A file's identity is
/// its content hash (`mindmount_proto::content_hash::ContentHash`), not this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256([u8; 32]);

impl Sha256 {
    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha2::Sha256::digest(bytes).into())
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Lowercase hex.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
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

    #[test]
    fn a_digest_prints_as_lowercase_hex() {
        assert_eq!(
            Sha256::of(b"x").to_hex(),
            "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881"
        );
    }
}
