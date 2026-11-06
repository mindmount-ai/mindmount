use agent_fs_proto::api::{AclResponse, ReadableIdsResponse, TenantSettings};
use agent_fs_proto::path::FsPath;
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
    pub async fn acl(&self, path: &FsPath) -> Result<AclResponse> {
        let builder = self
            .request(Method::GET, routes::ACL)
            .query(&path_query(path));
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn readable_ids(&self) -> Result<ReadableIdsResponse> {
        let builder = self.request(Method::GET, routes::READABLE_IDS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn tenant_settings(&self) -> Result<TenantSettings> {
        let builder = self.request(Method::GET, routes::TENANT_SETTINGS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
}
