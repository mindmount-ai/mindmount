use std::fmt;
use std::future::Future;
use std::ops::Range;
#[cfg(any(test, feature = "test-seams"))]
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use mindmount_client::{
    BatchRequest, Client, ClientError, Fetched, ReadBatchPage, WriteCondition, WriteOptions,
    reqwest,
};
use mindmount_proto::NodeId;
use mindmount_proto::api::{BatchItemResult, MoveRequest, ReadBatchRequest, SetExecutableRequest};
use mindmount_proto::content_hash::ContentHash;
#[cfg(any(test, feature = "test-seams"))]
use mindmount_proto::error::ApiError;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse, Manifest, WrittenWithManifest};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub type RemoteResult<T> = Result<T, ClientError>;

/// The server's list page size (spec: list pages of 1,000).
pub const LIST_PAGE_SIZE: usize = 1000;

/// A server answer. Only `Remote` makes one: the metadata cache stores only these, because
/// storing a record restarts its freshness, so a record read back from the cache must never
/// be stored as new.
#[derive(Debug, Clone)]
pub struct Fresh<T>(T);

impl<T> Fresh<T> {
    pub fn into_inner(self) -> T {
        self.0
    }

    /// A part of the answer is as fresh as the answer.
    pub(crate) fn map<U>(self, part: impl FnOnce(T) -> U) -> Fresh<U> {
        Fresh(part(self.0))
    }

    /// Test seam: a value standing in for a server answer.
    #[cfg(test)]
    pub(crate) fn assumed(value: T) -> Self {
        Self(value)
    }
}

impl<T> std::ops::Deref for Fresh<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl Fresh<EntryMeta> {
    /// The implicit folder at `path` that this answer, for an entry below it, implies exists.
    pub(crate) fn implied_folder(&self, path: &FsPath, can_write: bool) -> Fresh<EntryMeta> {
        Fresh(EntryMeta::implicit_dir(path.clone(), can_write))
    }
}

impl<T> Fresh<Option<T>> {
    pub(crate) fn transpose(self) -> Option<Fresh<T>> {
        self.0.map(Fresh)
    }
}

impl<T> IntoIterator for Fresh<Vec<T>> {
    type Item = Fresh<T>;
    type IntoIter = std::iter::Map<std::vec::IntoIter<T>, fn(T) -> Fresh<T>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().map(Fresh as fn(T) -> Fresh<T>)
    }
}

/// Declares every kind of server request once: the enum, its order, and its status-file label.
macro_rules! request_kinds {
    ($($kind:ident => $label:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum RequestKind {
            $($kind),*
        }

        impl RequestKind {
            /// Every kind, in the status file's order.
            pub const ALL: [RequestKind; [$($label),*].len()] = [$(RequestKind::$kind),*];

            /// The kind's name in the status file.
            pub fn label(self) -> &'static str {
                match self {
                    $(RequestKind::$kind => $label),*
                }
            }
        }
    };
}

request_kinds! {
    Stat => "stat",
    List => "list",
    Get => "get",
    Range => "range",
    Manifest => "manifest",
    Put => "put",
    Patch => "patch",
    Delete => "delete",
    Move => "move",
    SetExecutable => "chmod",
    Copy => "copy",
    ReadBatch => "read_batch",
    Batch => "batch",
}

const REQUEST_KIND_COUNT: usize = RequestKind::ALL.len();

/// Requests made so far, by kind (`RequestKind` discriminants index the counters).
#[derive(Debug, Default)]
struct Counters([AtomicU64; REQUEST_KIND_COUNT]);

impl Counters {
    fn record(&self, kind: RequestKind) {
        self.0[kind as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> RequestCounts {
        RequestCounts(self.0.each_ref().map(|count| count.load(Ordering::Relaxed)))
    }
}

/// Request counts by kind, read with `counts[RequestKind::Stat]`.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub struct RequestCounts([u64; REQUEST_KIND_COUNT]);

impl RequestCounts {
    pub fn total(&self) -> u64 {
        self.0.iter().sum()
    }

    /// Requests made since `earlier`.
    pub fn since(&self, earlier: &RequestCounts) -> RequestCounts {
        RequestCounts(std::array::from_fn(|kind| self.0[kind] - earlier.0[kind]))
    }
}

impl std::ops::Index<RequestKind> for RequestCounts {
    type Output = u64;

    fn index(&self, kind: RequestKind) -> &u64 {
        &self.0[kind as usize]
    }
}

/// `stat=1 list=0 … batch=0 total=1`: the status file's `requests:` line.
impl fmt::Display for RequestCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for kind in RequestKind::ALL {
            write!(f, "{}={} ", kind.label(), self[kind])?;
        }
        write!(f, "total={}", self.total())
    }
}

impl fmt::Debug for RequestCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(RequestKind::ALL.map(|kind| (kind.label(), self[kind])))
            .finish()
    }
}

/// When the server last answered, and when and how a request last failed. Timestamps are
/// formatted only when shown.
#[derive(Debug, Clone, Default)]
pub struct Health {
    pub last_success: Option<Moment>,
    pub last_failure: Option<Failure>,
}

/// A point in time: monotonic to order events, wall-clock to show them.
#[derive(Debug, Clone, Copy)]
pub struct Moment {
    pub at: Instant,
    pub wall: DateTime<Utc>,
}

impl Moment {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            wall: Utc::now(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Failure {
    pub when: Moment,
    pub error: String,
}

impl Health {
    /// The last request reached the server. False before any request.
    pub fn is_reachable(&self) -> bool {
        match (&self.last_success, &self.last_failure) {
            (Some(success), Some(failure)) => success.at >= failure.when.at,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// The last request failed to reach the server (not merely "never contacted").
    pub fn is_known_down(&self) -> bool {
        self.last_failure.is_some() && !self.is_reachable()
    }
}

/// A batch's answer: the tenant's inline limit, and one result per item in request order
/// (`None` for an item answered without a record, a delete).
#[derive(Debug)]
pub struct BatchAnswer {
    pub inline_max_bytes: u64,
    pub items: Vec<RemoteResult<Option<Fresh<EntryMeta>>>>,
}

/// A write's answer with `?manifest`: its record, fresh, and the manifest.
fn written(answer: WrittenWithManifest) -> (Fresh<EntryMeta>, Manifest) {
    (Fresh(answer.meta), answer.manifest)
}

fn item_result(item: BatchItemResult) -> RemoteResult<Option<Fresh<EntryMeta>>> {
    if (200..300).contains(&item.status) {
        return Ok(item.entry.map(Fresh));
    }
    Err(ClientError::Api {
        status: item.status,
        error: item.error,
        unrecognized: None,
    })
}

/// Where a `Hold` stops a request.
#[cfg(any(test, feature = "test-seams"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldPoint {
    /// Before the request is sent (a slow server).
    BeforeSend,
    /// After its answer arrived (an answer delayed in transit).
    AfterAnswer,
    /// The request is sent and applied, and its answer is lost (a timeout) until released.
    LoseAnswer,
    /// The request is sent and applied, and answered with this HTTP status until released.
    AnswerStatus(u16),
}

/// Test seam: holds requests of one kind until released, so tests can pause a request
/// mid-operation to check the Concurrency model's interleavings. Only built for tests.
#[cfg(any(test, feature = "test-seams"))]
pub struct Hold {
    kind: RequestKind,
    point: HoldPoint,
    open: tokio::sync::watch::Sender<bool>,
    entered: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-seams"))]
impl Hold {
    /// Returns once a request is waiting at the hold.
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    /// Lets every held request (and every later one) through.
    pub fn release(&self) {
        // Stored even with no request waiting (`send` drops the value then).
        self.open.send_replace(true);
    }

    /// Whether `hold` loses this answer: it does until released.
    fn loses_answer(hold: Option<&Hold>) -> bool {
        let Some(hold) = hold.filter(|hold| hold.point == HoldPoint::LoseAnswer) else {
            return false;
        };
        // Wakes only a test waiting now: a stored permit would let a later `entered` return
        // before any request reached the hold again.
        hold.entered.notify_waiters();
        !*hold.open.borrow()
    }

    /// The HTTP error `hold` answers instead of the server's answer, until released.
    fn replaced_status(hold: Option<&Hold>) -> Option<u16> {
        let hold = hold?;
        let HoldPoint::AnswerStatus(status) = hold.point else {
            return None;
        };
        (!*hold.open.borrow()).then_some(status)
    }

    /// Waits for the release when `hold` stops requests at `point`.
    async fn pass_if_at(hold: Option<&Hold>, point: HoldPoint) {
        let Some(hold) = hold.filter(|hold| hold.point == point) else {
            return;
        };
        let mut open = hold.open.subscribe();
        hold.entered.notify_one();
        let _ = open.wait_for(|open| *open).await;
    }
}

pub struct Remote {
    client: Client,
    permits: Semaphore,
    counters: Counters,
    health: Mutex<Health>,
    #[cfg(any(test, feature = "test-seams"))]
    hold: Mutex<Option<Arc<Hold>>>,
    #[cfg(any(test, feature = "test-seams"))]
    refusal: Mutex<Option<Refusal>>,
    #[cfg(any(test, feature = "test-seams"))]
    next_manifest: Mutex<Option<Manifest>>,
}

/// Test seam: the next request of `kind` is answered with this error without being sent.
#[cfg(any(test, feature = "test-seams"))]
struct Refusal {
    kind: RequestKind,
    status: u16,
    error: ApiError,
}

/// What a `PUT` says about its body and the file.
#[derive(Debug, Clone, Copy, Default)]
pub struct PutFields {
    /// Must be set for a streamed body: its upload deadline comes from it.
    pub content_length: Option<u64>,
    /// The hash of the body, checked by the server (`422` on a mismatch).
    pub content_hash: Option<ContentHash>,
    /// A new file's flag; `None` keeps the one the file has.
    pub executable: Option<bool>,
}

impl Remote {
    pub fn new(client: Client, max_in_flight: usize) -> Self {
        Self {
            client,
            permits: Semaphore::new(max_in_flight),
            counters: Counters::default(),
            health: Mutex::new(Health::default()),
            #[cfg(any(test, feature = "test-seams"))]
            hold: Mutex::new(None),
            #[cfg(any(test, feature = "test-seams"))]
            refusal: Mutex::new(None),
            #[cfg(any(test, feature = "test-seams"))]
            next_manifest: Mutex::new(None),
        }
    }

    /// Test seam: requests of `kind` wait (holding their in-flight permit, like requests to
    /// a slow server) until the returned hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn hold(&self, kind: RequestKind) -> Arc<Hold> {
        self.install_hold(kind, HoldPoint::BeforeSend)
    }

    /// Test seam: requests of `kind` are sent, and their answers wait until the returned
    /// hold is released (an answer delayed in transit).
    #[cfg(any(test, feature = "test-seams"))]
    pub fn hold_answers(&self, kind: RequestKind) -> Arc<Hold> {
        self.install_hold(kind, HoldPoint::AfterAnswer)
    }

    /// Test seam: requests of `kind` are sent and applied, and their answers are lost (a
    /// timeout) until the returned hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn lose_answers(&self, kind: RequestKind) -> Arc<Hold> {
        self.install_hold(kind, HoldPoint::LoseAnswer)
    }

    /// Test seam: requests of `kind` are sent and applied, and answered with the HTTP error
    /// `status` until the returned hold is released.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn answer_status(&self, kind: RequestKind, status: u16) -> Arc<Hold> {
        self.install_hold(kind, HoldPoint::AnswerStatus(status))
    }

    /// Test seam: the next request of `kind` is not sent, and is answered with the HTTP error
    /// `status` carrying `error` (a server refusal the test server would not give).
    #[cfg(any(test, feature = "test-seams"))]
    pub fn refuse_next(&self, kind: RequestKind, status: u16, error: ApiError) {
        *self.refusal.lock().unwrap() = Some(Refusal {
            kind,
            status,
            error,
        });
    }

    /// Test seam: the next manifest request is sent, and answered with `manifest` instead of
    /// the server's (a manifest the test server would not give).
    #[cfg(any(test, feature = "test-seams"))]
    pub fn replace_next_manifest(&self, manifest: Manifest) {
        *self.next_manifest.lock().unwrap() = Some(manifest);
    }

    /// The refusal waiting for a request of `kind`, taken.
    #[cfg(any(test, feature = "test-seams"))]
    fn take_refusal(&self, kind: RequestKind) -> Option<ClientError> {
        let mut refusal = self.refusal.lock().unwrap();
        if refusal.as_ref()?.kind != kind {
            return None;
        }
        let refusal = refusal.take()?;
        Some(ClientError::Api {
            status: refusal.status,
            error: Some(refusal.error),
            unrecognized: None,
        })
    }

    #[cfg(any(test, feature = "test-seams"))]
    fn install_hold(&self, kind: RequestKind, point: HoldPoint) -> Arc<Hold> {
        let (open, _) = tokio::sync::watch::channel(false);
        let hold = Arc::new(Hold {
            kind,
            point,
            open,
            entered: tokio::sync::Notify::new(),
        });
        *self.hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    /// The hold not released yet for requests of `kind`, if any.
    #[cfg(any(test, feature = "test-seams"))]
    fn active_hold(&self, kind: RequestKind) -> Option<Arc<Hold>> {
        self.hold
            .lock()
            .unwrap()
            .clone()
            .filter(|hold| hold.kind == kind && !*hold.open.borrow())
    }

    async fn call<T>(
        &self,
        kind: RequestKind,
        request: impl Future<Output = RemoteResult<T>>,
    ) -> RemoteResult<T> {
        let _permit = self
            .permits
            .acquire()
            .await
            .expect("the semaphore is never closed");
        self.counters.record(kind);
        #[cfg(any(test, feature = "test-seams"))]
        if let Some(refused) = self.take_refusal(kind) {
            let result = Err(refused);
            self.record(&result);
            return result;
        }
        #[cfg(any(test, feature = "test-seams"))]
        let hold = self.active_hold(kind);
        #[cfg(any(test, feature = "test-seams"))]
        Hold::pass_if_at(hold.as_deref(), HoldPoint::BeforeSend).await;
        let result = request.await;
        #[cfg(any(test, feature = "test-seams"))]
        Hold::pass_if_at(hold.as_deref(), HoldPoint::AfterAnswer).await;
        #[cfg(any(test, feature = "test-seams"))]
        let result = if Hold::loses_answer(hold.as_deref()) {
            Err(ClientError::Timeout)
        } else if let Some(status) = Hold::replaced_status(hold.as_deref()) {
            Err(ClientError::Api {
                status,
                error: None,
                unrecognized: None,
            })
        } else {
            result
        };
        self.record(&result);
        result
    }

    /// Any HTTP answer below 500 proves the server is reachable.
    fn record<T>(&self, result: &RemoteResult<T>) {
        let mut health = self.health.lock().unwrap();
        match result {
            Ok(_)
            | Err(ClientError::Api {
                status: 0..=499, ..
            }) => health.last_success = Some(Moment::now()),
            Err(error) => {
                health.last_failure = Some(Failure {
                    when: Moment::now(),
                    error: error.to_string(),
                });
            }
        }
    }

    /// The client every request goes through; the change feed connects with it too.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn counts(&self) -> RequestCounts {
        self.counters.snapshot()
    }

    pub fn health(&self) -> Health {
        self.health.lock().unwrap().clone()
    }

    pub async fn stat(&self, path: &FsPath) -> RemoteResult<Fresh<EntryMeta>> {
        self.call(RequestKind::Stat, self.client.stat(path))
            .await
            .map(Fresh)
    }

    pub async fn list_page(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
    ) -> RemoteResult<Fresh<ListResponse>> {
        self.call(
            RequestKind::List,
            self.client.list(path, cursor, Some(LIST_PAGE_SIZE)),
        )
        .await
        .map(Fresh)
    }

    pub async fn get_if_changed(
        &self,
        path: &FsPath,
        if_none_match: Option<&ETag>,
        if_match: Option<&ETag>,
    ) -> RemoteResult<Fetched> {
        self.call(
            RequestKind::Get,
            self.client.get_if_changed(path, if_none_match, if_match),
        )
        .await
    }

    pub async fn read_range(
        &self,
        path: &FsPath,
        range: Range<u64>,
        if_match: &ETag,
    ) -> RemoteResult<Bytes> {
        self.call(
            RequestKind::Range,
            self.client.read_range(path, range, if_match),
        )
        .await
    }

    /// The version's manifest (`GET ?manifest`), pinned to it with `If-Match`.
    pub async fn manifest(&self, path: &FsPath, if_match: &ETag) -> RemoteResult<Manifest> {
        let answer = self
            .call(RequestKind::Manifest, self.client.manifest(path, if_match))
            .await;
        #[cfg(any(test, feature = "test-seams"))]
        if let Some(replaced) = self.next_manifest.lock().unwrap().take() {
            return answer.map(|_| replaced);
        }
        answer
    }

    pub async fn put(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        sent: PutFields,
        condition: WriteCondition,
        key: Uuid,
    ) -> RemoteResult<Fresh<EntryMeta>> {
        let options = WriteOptions {
            condition,
            idempotency_key: Some(key),
            media_type: None,
            content_length: sent.content_length,
            content_hash: sent.content_hash,
            executable: sent.executable,
        };
        self.call(RequestKind::Put, self.client.put_with(path, body, &options))
            .await
            .map(Fresh)
    }

    /// `put`, answered with the written version's manifest too (`?manifest`).
    pub async fn put_with_manifest(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        sent: PutFields,
        condition: WriteCondition,
        key: Uuid,
    ) -> RemoteResult<(Fresh<EntryMeta>, Manifest)> {
        let options = WriteOptions {
            condition,
            idempotency_key: Some(key),
            media_type: None,
            content_length: sent.content_length,
            content_hash: sent.content_hash,
            executable: sent.executable,
        };
        self.call(
            RequestKind::Put,
            self.client.put_with_manifest(path, body, &options),
        )
        .await
        .map(written)
    }

    /// A copy of `source` (at `source_if_match`) to `dest` by reference, with no body,
    /// answered with the written version's manifest. `condition` guards `dest`; the key lets
    /// the client retry a transient failure.
    pub async fn copy(
        &self,
        source: &FsPath,
        source_if_match: &ETag,
        dest: &FsPath,
        condition: WriteCondition,
        key: Uuid,
        executable: Option<bool>,
    ) -> RemoteResult<(Fresh<EntryMeta>, Manifest)> {
        let options = WriteOptions {
            condition,
            idempotency_key: Some(key),
            executable,
            ..WriteOptions::default()
        };
        self.call(
            RequestKind::Copy,
            self.client
                .copy(source, Some(source_if_match), dest, &options),
        )
        .await
        .map(written)
    }

    /// A delta write (`PATCH`) onto `if_match`, building a `result_len`-byte file. The body
    /// is a stream, sent once: a lost answer is retried by the next commit with the same
    /// key.
    pub async fn patch(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        result_len: u64,
        if_match: &ETag,
        expected_hash: Option<ContentHash>,
        key: Uuid,
    ) -> RemoteResult<Fresh<EntryMeta>> {
        self.call(
            RequestKind::Patch,
            self.client
                .patch(path, body, result_len, if_match, expected_hash, key),
        )
        .await
        .map(Fresh)
    }

    /// `patch`, answered with the written version's manifest too (`?manifest`).
    pub async fn patch_with_manifest(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        result_len: u64,
        if_match: &ETag,
        expected_hash: Option<ContentHash>,
        key: Uuid,
    ) -> RemoteResult<(Fresh<EntryMeta>, Manifest)> {
        self.call(
            RequestKind::Patch,
            self.client
                .patch_with_manifest(path, body, result_len, if_match, expected_hash, key),
        )
        .await
        .map(written)
    }

    pub async fn delete(
        &self,
        path: &FsPath,
        if_match: Option<ETag>,
        key: Uuid,
    ) -> RemoteResult<()> {
        let condition = if_match.map_or(WriteCondition::None, WriteCondition::IfMatch);
        let options = WriteOptions {
            condition,
            idempotency_key: Some(key),
            ..WriteOptions::default()
        };
        self.call(RequestKind::Delete, self.client.delete_with(path, &options))
            .await
    }

    /// `POST /v1/batch`. Each item's answer becomes what its single-file request would have
    /// returned: its record, or its error.
    pub async fn batch(&self, request: BatchRequest) -> RemoteResult<BatchAnswer> {
        let response = self
            .call(RequestKind::Batch, self.client.batch(request))
            .await?;
        Ok(BatchAnswer {
            inline_max_bytes: response.inline_max_bytes,
            items: response.items.into_iter().map(item_result).collect(),
        })
    }

    pub async fn move_path(&self, request: &MoveRequest, key: Uuid) -> RemoteResult<()> {
        self.call(RequestKind::Move, self.client.move_with(request, Some(key)))
            .await
            .map(|_| ())
    }

    /// Sets whether the file `node_id` at `path` is executable.
    pub async fn set_executable(
        &self,
        path: &FsPath,
        executable: bool,
        node_id: Option<NodeId>,
    ) -> RemoteResult<Fresh<EntryMeta>> {
        let request = SetExecutableRequest {
            path: path.clone(),
            executable,
            node_id,
        };
        self.call(
            RequestKind::SetExecutable,
            self.client.set_executable(&request),
        )
        .await
        .map(Fresh)
    }

    pub async fn read_batch_page(
        &self,
        prefix: &FsPath,
        cursor: Option<String>,
        inline_max_bytes: u64,
    ) -> RemoteResult<Fresh<ReadBatchPage>> {
        let request = ReadBatchRequest {
            cursor,
            inline_max_bytes: Some(inline_max_bytes),
            include_links_and_anchors: true,
            ..ReadBatchRequest::prefix(prefix.clone())
        };
        self.call(
            RequestKind::ReadBatch,
            self.client.read_batch_page(&request),
        )
        .await
        .map(Fresh)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn moment_after(earlier: Moment) -> Moment {
        Moment {
            at: earlier.at + Duration::from_millis(1),
            ..earlier
        }
    }

    fn failure_at(when: Moment) -> Failure {
        Failure {
            when,
            error: "connection refused".into(),
        }
    }

    #[test]
    fn the_status_line_lists_every_kind_in_order_then_the_total() {
        let counters = Counters::default();
        counters.record(RequestKind::Move);
        counters.record(RequestKind::Move);
        counters.record(RequestKind::ReadBatch);
        assert_eq!(
            counters.snapshot().to_string(),
            "stat=0 list=0 get=0 range=0 manifest=0 put=0 patch=0 delete=0 move=2 chmod=0 copy=0 read_batch=1 batch=0 total=3"
        );
    }

    #[test]
    fn counts_since_subtract_kind_by_kind() {
        let counters = Counters::default();
        counters.record(RequestKind::Stat);
        let before = counters.snapshot();
        counters.record(RequestKind::Stat);
        counters.record(RequestKind::Put);
        let since = counters.snapshot().since(&before);
        assert_eq!((since[RequestKind::Stat], since[RequestKind::Put]), (1, 1));
        assert_eq!(since.total(), 2);
    }

    #[test]
    fn the_latest_outcome_decides_reachability() {
        let mut health = Health::default();
        assert!(
            !health.is_reachable() && !health.is_known_down(),
            "never contacted"
        );
        let first = Moment::now();
        health.last_failure = Some(failure_at(first));
        assert!(health.is_known_down());
        let second = moment_after(first);
        health.last_success = Some(second);
        assert!(health.is_reachable() && !health.is_known_down());
        health.last_failure = Some(failure_at(moment_after(second)));
        assert!(health.is_known_down());
    }
}
