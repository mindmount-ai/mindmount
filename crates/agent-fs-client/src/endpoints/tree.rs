use agent_fs_proto::api::{MoveRequest, MoveResponse};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse};
use agent_fs_proto::wire::routes;
use agent_fs_proto::wire::{ListQuery, StatQuery};
use reqwest::Method;
use uuid::Uuid;

use crate::error::Result;
use crate::transport::{Call, Client, IdempotentExt, Retry};

impl Client {
    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        let builder = self.request(Method::GET, routes::STAT).query(&StatQuery {
            path: path.as_str().to_owned(),
        });
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn list(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let query = ListQuery {
            path: path.as_str().to_owned(),
            cursor: cursor.map(str::to_owned),
            limit,
        };
        let builder = self.request(Method::GET, routes::LIST).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Every entry of a folder, following `next_cursor` page by page.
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
        };
        self.move_with(&request, None).await
    }
}
