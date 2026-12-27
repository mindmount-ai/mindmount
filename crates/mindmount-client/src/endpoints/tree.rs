use mindmount_proto::api::{
    DeleteFolderRequest, DeleteFolderResponse, MoveRequest, MoveResponse, SetExecutableRequest,
    SetMetadataRequest,
};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse};
use mindmount_proto::wire::routes;
use mindmount_proto::wire::{ListQuery, StatQuery};
use reqwest::Method;
use uuid::Uuid;

use crate::error::Result;
use crate::transport::{Call, Client, IdempotentExt, Retry};

impl Client {
    /// The entry at `path`. Retried on transient failures; `NotFound` when it is missing or
    /// hidden from the caller.
    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        let builder = self.request(Method::GET, routes::STAT).query(&StatQuery {
            path: path.clone(),
            at: None,
        });
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// One page of the folder's children, from `cursor` (the previous page's `next_cursor`).
    /// Retried on transient failures.
    pub async fn list(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let query = ListQuery {
            path: path.clone(),
            cursor: cursor.map(str::to_owned),
            limit,
            at: None,
        };
        let builder = self.request(Method::GET, routes::LIST).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Every entry of a folder, following `next_cursor` page by page. Retried like `list`.
    pub async fn list_all(&self, path: &FsPath) -> Result<Vec<EntryMeta>> {
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self.list(path, cursor.as_deref(), None).await?;
            entries.extend(page.entries);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    /// Moves `request.from` to `request.to`. Retried on transient failures only with
    /// `idempotency_key`.
    /// `AlreadyExists` when the destination exists without `overwrite`; `VersionConflict` when
    /// `target_if_match` no longer matches.
    pub async fn move_with(
        &self,
        request: &MoveRequest,
        idempotency_key: Option<Uuid>,
    ) -> Result<MoveResponse> {
        let builder = self
            .request(Method::POST, routes::MOVE)
            .json(request)
            .idempotent(idempotency_key);
        let call = Call::metadata(Retry::when_keyed(idempotency_key));
        self.json(builder, call).await
    }

    /// `move_with` without a target condition or a key: sent once.
    pub async fn move_path(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
    ) -> Result<MoveResponse> {
        let request = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match: None,
            executable: None,
        };
        self.move_with(&request, None).await
    }

    /// Deletes the folder and everything under it in one request. Sent once.
    pub async fn delete_folder(&self, path: &FsPath) -> Result<DeleteFolderResponse> {
        let request = DeleteFolderRequest { path: path.clone() };
        let builder = self
            .request(Method::POST, routes::DELETE_FOLDER)
            .json(&request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Replaces the entry's metadata. Sent once; `VersionConflict` when `if_version` no longer
    /// matches.
    pub async fn set_metadata(&self, request: &SetMetadataRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::PATCH, routes::METADATA).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Sets whether a file is executable. Setting it twice is setting it once, so it is retried.
    pub async fn set_executable(&self, request: &SetExecutableRequest) -> Result<EntryMeta> {
        let builder = self
            .request(Method::PATCH, routes::EXECUTABLE)
            .json(request);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
}
