//! A chunk's object key, derived from its id: no table stores keys.

use uuid::Uuid;

use crate::store::ids::TenantId;

/// The folder of a tenant's chunks under the key prefix.
const CHUNKS_FOLDER: &str = "chunks";

/// `{prefix}/tenants/{tenant}/chunks/{id}`, in object storage's canonical form, so the key a
/// listing returns is the key built here.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChunkKey(String);

impl ChunkKey {
    pub fn new(prefix: &str, tenant: TenantId, id: Uuid) -> Self {
        let raw = format!("{}/{id}", Self::folder(prefix, tenant));
        Self(object_store::path::Path::from(raw).to_string())
    }

    /// `{prefix}/tenants/{tenant}/chunks`, canonical: the prefix a listing of the tenant's
    /// chunks takes.
    pub fn folder(prefix: &str, tenant: TenantId) -> String {
        let raw = format!("{prefix}/tenants/{tenant}/{CHUNKS_FOLDER}");
        object_store::path::Path::from(raw).to_string()
    }

    /// The key a listing returned, as object storage wrote it.
    pub(crate) fn listed(location: String) -> Self {
        Self(location)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The chunk id the key ends with, for a key a listing returned; `None` for a key that is
    /// no chunk's.
    pub fn chunk_id(&self) -> Option<Uuid> {
        let (folder, id) = self.0.rsplit_once('/')?;
        if !folder.ends_with(CHUNKS_FOLDER) {
            return None;
        }
        Uuid::parse_str(id).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_canonical_and_under_the_tenant_prefix() {
        let tenant = TenantId::new_v4();
        let id = Uuid::new_v4();
        for prefix in ["mindmount", "a/b.c/d_e-1"] {
            let key = ChunkKey::new(prefix, tenant, id);
            let canonical = object_store::path::Path::from(key.as_str()).to_string();
            assert_eq!(canonical, key.as_str(), "{prefix}");
            assert_eq!(
                key.as_str(),
                format!("{prefix}/tenants/{tenant}/chunks/{id}"),
                "{prefix}"
            );
            assert_eq!(key.chunk_id(), Some(id), "{prefix}");
            assert_eq!(
                format!("{}/{id}", ChunkKey::folder(prefix, tenant)),
                key.as_str(),
                "{prefix}"
            );
        }
    }

    #[test]
    fn a_key_that_is_no_chunks_has_no_chunk_id() {
        let tenant = TenantId::new_v4();
        let id = Uuid::new_v4();
        let blob = ChunkKey(format!("mindmount/tenants/{tenant}/blobs/{id}"));
        assert_eq!(blob.chunk_id(), None);
        let not_an_id = ChunkKey(format!("mindmount/tenants/{tenant}/chunks/x"));
        assert_eq!(not_an_id.chunk_id(), None);
    }
}
