use agent_fs_proto::api::{GlobRequest, GlobResponse, GrepLine, GrepRequest, TreeResponse};
use agent_fs_proto::wire::{TreeQuery, routes};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        let builder = self.request(Method::POST, routes::GLOB).json(request);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn tree(&self, query: &TreeQuery) -> Result<TreeResponse> {
        let builder = self.request(Method::GET, routes::TREE).query(query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        let builder = self.request(Method::POST, routes::GREP).json(request);
        self.ndjson(builder, Call::stall(Retry::Yes)).await
    }
}
