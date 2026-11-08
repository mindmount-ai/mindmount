use agent_fs_proto::api::{
    AclResponse, CreateLinkRequest, PutAnchorRequest, ReadableIdsResponse, SetAclRequest,
    TenantSettings,
};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use agent_fs_proto::wire::{PathQuery, routes};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

fn path_query(path: &FsPath) -> PathQuery {
    PathQuery {
        path: path.as_str().to_owned(),
    }
}

impl Client {
    /// The ACL that governs `path`: its nearest carrier and that carrier's entries.
    /// Retried on transient failures.
    pub async fn acl(&self, path: &FsPath) -> Result<AclResponse> {
        let builder = self
            .request(Method::GET, routes::ACL)
            .query(&path_query(path));
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// The ACL carriers the caller may read (`all` for an unrestricted admin). Retried on
    /// transient failures.
    pub async fn readable_ids(&self) -> Result<ReadableIdsResponse> {
        let builder = self.request(Method::GET, routes::READABLE_IDS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// The tenant's stored overrides; `None` is the server default. Retried on transient failures.
    pub async fn tenant_settings(&self) -> Result<TenantSettings> {
        let builder = self.request(Method::GET, routes::TENANT_SETTINGS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Replaces the entries of `request.path`, making it a carrier. Sent once.
    pub async fn set_acl(&self, request: &SetAclRequest) -> Result<AclResponse> {
        let builder = self.request(Method::PUT, routes::ACL).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the path's own entries: it inherits from its parent again. Sent once.
    pub async fn clear_acl(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::ACL, path).await
    }

    /// Makes `request.path` an anchor with its snapshot policy. Sent once.
    pub async fn put_anchor(&self, request: &PutAnchorRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::PUT, routes::ANCHORS).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the anchor at `path`. Sent once.
    pub async fn delete_anchor(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::ANCHORS, path).await
    }

    /// Creates a link at `request.path` to `request.target`. Sent once; `AlreadyExists` when the
    /// path is taken.
    pub async fn create_link(&self, request: &CreateLinkRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::LINKS).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the link at `path`, not its target. Sent once.
    pub async fn delete_link(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::LINKS, path).await
    }

    /// Replaces every setting: a field left `None` reverts to the server default. Sent once.
    pub async fn set_tenant_settings(&self, settings: &TenantSettings) -> Result<TenantSettings> {
        let builder = self
            .request(Method::PUT, routes::TENANT_SETTINGS)
            .json(settings);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    async fn delete_by_path(&self, route: &str, path: &FsPath) -> Result<()> {
        let builder = self.request(Method::DELETE, route).query(&path_query(path));
        self.send(builder, Call::metadata(Retry::No)).await?;
        Ok(())
    }
}
