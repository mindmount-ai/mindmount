use agent_fs_proto::api::ChangesResponse;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::wire::ChangesQuery;
use agent_fs_proto::wire::routes;
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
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
