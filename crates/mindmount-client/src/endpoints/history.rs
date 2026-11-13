use mindmount_proto::api::ChangesResponse;
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::ChangesQuery;
use mindmount_proto::wire::routes;
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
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
}
