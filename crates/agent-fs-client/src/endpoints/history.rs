use agent_fs_proto::api::{ChangesResponse, RestoreRequest, VersionsResponse};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use agent_fs_proto::wire::routes;
use agent_fs_proto::wire::{ChangesQuery, VersionsQuery};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
    /// The first page of the file's versions, newest first (at most `limit`, or the server's
    /// default): the current version, then the kept ones. Retried on transient failures.
    pub async fn versions(&self, path: &FsPath, limit: Option<usize>) -> Result<VersionsResponse> {
        let query = VersionsQuery {
            path: Some(path.clone()),
            node_id: None,
            cursor: None,
            limit,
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
            path: path.clone(),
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

    /// Copies version `change_id` into a new current version, at its file's path or
    /// `request.path`. Sent once.
    pub async fn restore(&self, request: &RestoreRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::RESTORE).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }
}
