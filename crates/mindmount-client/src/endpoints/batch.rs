use mindmount_proto::api::{
    LookupRequest, LookupResponse, ReadBatchItem, ReadBatchLine, ReadBatchRequest, WriteBatchItem,
    WriteBatchRequest, WriteBatchResponse,
};
use mindmount_proto::wire::routes;
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

#[derive(Debug, Clone, PartialEq)]
pub struct ReadBatchPage {
    pub items: Vec<ReadBatchItem>,
    /// `None` once the subtree is complete.
    pub next_cursor: Option<String>,
}

impl Client {
    /// The entries with these node ids or external keys, at their physical paths. Retried on
    /// transient failures.
    pub async fn lookup(&self, request: &LookupRequest) -> Result<LookupResponse> {
        let builder = self.request(Method::POST, routes::LOOKUP).json(request);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// One page, in path order, of a subtree read: `ReadBatchRequest::prefix` with
    /// `include_links_and_anchors`, continued by `cursor` (the previous page's `next_cursor`).
    /// A page that cannot hold even one entry within `max_bytes` fails with `413`.
    /// Retried on transient failures.
    pub async fn read_batch_page(&self, request: &ReadBatchRequest) -> Result<ReadBatchPage> {
        let builder = self.request(Method::POST, routes::READ_BATCH).json(request);
        let lines: Vec<ReadBatchLine> = self.ndjson(builder, Call::stall(Retry::Yes)).await?;
        let mut page = ReadBatchPage {
            items: Vec::new(),
            next_cursor: None,
        };
        for line in lines {
            match line {
                ReadBatchLine::Item(item) => page.items.push(*item),
                ReadBatchLine::Summary(summary) => page.next_cursor = summary.next_cursor,
            }
        }
        Ok(page)
    }

    /// Writes every item or none, in one transaction. It carries no idempotency key, so it is
    /// sent again only when the server says it did not start. The server may hold it until a
    /// slot frees, so it waits up to `queued_timeout`.
    pub async fn write_batch(&self, items: Vec<WriteBatchItem>) -> Result<WriteBatchResponse> {
        let builder = self
            .request(Method::POST, routes::WRITE_BATCH)
            .json(&WriteBatchRequest { items });
        self.json(builder, Call::queued(Retry::NotStarted)).await
    }
}
