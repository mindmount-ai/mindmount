use mindmount_proto::api::{GlobRequest, GlobResponse, GrepLine, GrepRequest, TreeResponse};
use mindmount_proto::wire::{TreeQuery, routes};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

impl Client {
    /// The paths under `request.path` that match `request.pattern`, cut short as
    /// `truncated_reason` says. Retried on transient failures, within `search_timeout`.
    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        let builder = self.request(Method::POST, routes::GLOB).json(request);
        self.json(builder, Call::search(Retry::Yes)).await
    }

    /// A breadth-first walk under `query.path`, cut short as `truncated_reason` says. Retried
    /// on transient failures, within `search_timeout`.
    pub async fn tree(&self, query: &TreeQuery) -> Result<TreeResponse> {
        let builder = self.request(Method::GET, routes::TREE).query(query);
        self.json(builder, Call::search(Retry::Yes)).await
    }

    /// The matching lines or files, then the summary line. Retried on transient failures; each
    /// attempt reads the whole response.
    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        let builder = self.request(Method::POST, routes::GREP).json(request);
        self.ndjson(builder, Call::stall(Retry::Yes)).await
    }
}
