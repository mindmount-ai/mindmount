use agent_fs_proto::api::{ChangesResponse, VersionsResponse};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::wire::routes;
use agent_fs_proto::wire::{ChangesQuery, VersionsQuery};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
    /// The file's snapshots, newest first. Empty when no anchor above it keeps snapshots.
    pub async fn versions(&self, path: &FsPath) -> Result<VersionsResponse> {
        let query = VersionsQuery {
            path: Some(path.as_str().to_owned()),
            node_id: None,
        };
        let builder = self.request(Method::GET, routes::VERSIONS).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn changes(
        &self,
        path: &FsPath,
        recursive: bool,
        limit: Option<usize>,
    ) -> Result<ChangesResponse> {
        let query = ChangesQuery {
            path: path.as_str().to_owned(),
            recursive,
            since: None,
            until: None,
            actor: None,
            op: None,
            cursor: None,
            limit,
        };
        let builder = self.request(Method::GET, routes::CHANGES).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
}
