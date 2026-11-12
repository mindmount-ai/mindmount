use bytes::Bytes;
use mindmount_proto::api::{
    BatchItem, BatchItems, BatchResponse, LookupRequest, LookupResponse, ReadBatchItem,
    ReadBatchLine, ReadBatchRequest,
};
use mindmount_proto::wire::routes;
use reqwest::multipart::{Form, Part};
use reqwest::{Body, Method};

use crate::error::Result;
use crate::transport::{Call, Client, Retry, decode_error};

/// The part that carries a batch's item list, sent first.
const ITEMS_PART: &str = "items";
const JSON_MEDIA_TYPE: &str = "application/json";
const BODY_MEDIA_TYPE: &str = "application/octet-stream";

/// A `POST /v1/batch`: the items, and the body of each put under the part name its item
/// gives in `BatchPut::body`.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchRequest {
    pub items: Vec<BatchItem>,
    pub bodies: Vec<(String, Bytes)>,
}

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

    /// Puts and deletes in one request, each answered as its single-file route would answer
    /// it, in request order. A batch whose every item has a key is retried on transient
    /// failures, like a keyed `PUT`; one with an unkeyed item is sent again only when the
    /// server says it did not start. The multipart body is a stream that cannot be cloned, so
    /// each attempt builds it again from the bodies' `Bytes`. The server may hold the batch
    /// until a slot frees, so it waits up to `queued_timeout`.
    pub async fn batch(&self, request: BatchRequest) -> Result<BatchResponse> {
        let retry = if request.items.iter().all(|item| item.key().is_some()) {
            Retry::Yes
        } else {
            Retry::NotStarted
        };
        let items = Bytes::from(
            serde_json::to_vec(&BatchItems {
                items: request.items,
            })
            .expect("batch items always serialize to JSON"),
        );
        let bodies = request.bodies;
        let build = || {
            let mut form = Form::new().part(ITEMS_PART, bytes_part(&items, JSON_MEDIA_TYPE));
            for (name, body) in &bodies {
                form = form.part(name.clone(), bytes_part(body, BODY_MEDIA_TYPE));
            }
            self.request(Method::POST, routes::BATCH).multipart(form)
        };
        let answer = self.send_rebuilt(build, Call::queued(retry)).await?;
        serde_json::from_slice(&answer.body).map_err(decode_error::<BatchResponse>)
    }
}

/// A part that shares `bytes` instead of copying them, with its length known so the form
/// keeps a `Content-Length`.
fn bytes_part(bytes: &Bytes, media_type: &str) -> Part {
    Part::stream_with_length(Body::from(bytes.clone()), bytes.len() as u64)
        .mime_str(media_type)
        .expect("a constant, valid media type")
}
