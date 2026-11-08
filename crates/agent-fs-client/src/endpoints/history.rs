use agent_fs_proto::api::{ChangesResponse, RestoreRequest, VersionsResponse};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use agent_fs_proto::wire::routes;
use agent_fs_proto::wire::{ChangesQuery, VersionsQuery};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
    /// The file's snapshots, newest first. Empty when no anchor above it keeps snapshots.
    /// Retried on transient failures.
    pub async fn versions(&self, path: &FsPath) -> Result<VersionsResponse> {
        let query = VersionsQuery {
            path: Some(path.as_str().to_owned()),
            node_id: None,
        };
        let builder = self.request(Method::GET, routes::VERSIONS).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// One page of the change log for `path` (its subtree with `recursive`), newest first.
    /// Retried on transient failures, within `search_timeout`.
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
        self.json(builder, Call::search(Retry::Yes)).await
    }

    /// Writes a snapshot back (`change_id`), to its file's path or `request.path`. Sent once.
    pub async fn restore(&self, request: &RestoreRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::RESTORE).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }
}
