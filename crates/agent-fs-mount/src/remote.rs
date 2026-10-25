use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_fs_client::{
    Client, ClientError, Fetched, ReadBatchPage, WriteCondition, WriteOptions, reqwest,
};
use agent_fs_proto::api::{MoveRequest, ReadBatchRequest};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse};
use bytes::Bytes;
use chrono::{DateTime, Utc};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Stat,
    List,
    Get,
    Range,
    Put,
    Append,
    Delete,
    Move,
    ReadBatch,
}

#[derive(Debug, Default)]
struct Counters {
    stat: AtomicU64,
    list: AtomicU64,
    get: AtomicU64,
    range: AtomicU64,
    put: AtomicU64,
    append: AtomicU64,
    delete: AtomicU64,
    moves: AtomicU64,
    read_batch: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RequestCounts {
    pub stat: u64,
    pub list: u64,
    pub get: u64,
    pub range: u64,
    pub put: u64,
    pub append: u64,
    pub delete: u64,
    pub moves: u64,
    pub read_batch: u64,
}

impl RequestCounts {
    pub fn total(&self) -> u64 {
        self.stat
            + self.list
            + self.get
            + self.range
            + self.put
            + self.append
            + self.delete
            + self.moves
            + self.read_batch
    }

    /// Requests made since `earlier`.
    pub fn since(&self, earlier: &RequestCounts) -> RequestCounts {
        RequestCounts {
            stat: self.stat - earlier.stat,
            list: self.list - earlier.list,
            get: self.get - earlier.get,
            range: self.range - earlier.range,
            put: self.put - earlier.put,
            append: self.append - earlier.append,
            delete: self.delete - earlier.delete,
            moves: self.moves - earlier.moves,
            read_batch: self.read_batch - earlier.read_batch,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Health {
    pub reachable: bool,
    pub last_success: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// When the last failure happened (monotonic, for "failed just now" checks).
    pub failed_at: Option<std::time::Instant>,
}

/// Holds requests of one kind until released — lets tests pause a request mid-operation to
/// check the Concurrency model's interleavings. Production mounts never create one.
pub struct Hold {
    kind: RequestKind,
    /// Hold the answer once it arrived, instead of the request before it is sent.
    answers: bool,
    open: tokio::sync::watch::Sender<bool>,
    entered: tokio::sync::Notify,
}

impl Hold {
    /// Returns once a request is waiting at the hold.
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    /// Lets every held request (and every later one) through.
    pub fn release(&self) {
        let _ = self.open.send(true);
    }

    async fn pass(&self) {
        let mut open = self.open.subscribe();
        self.entered.notify_one();
        let _ = open.wait_for(|open| *open).await;
    }
}

pub struct Remote {
    client: Client,
    permits: Semaphore,
    counters: Counters,
    health: Mutex<Health>,
    hold: Mutex<Option<Arc<Hold>>>,
}

impl Remote {
    pub fn new(client: Client, max_in_flight: usize) -> Self {
        Self {
            client,
            permits: Semaphore::new(max_in_flight),
            counters: Counters::default(),
            health: Mutex::new(Health::default()),
            hold: Mutex::new(None),
        }
    }

    /// Test seam: requests of `kind` wait (holding their in-flight permit, like requests to
    /// a slow server) until the returned hold is released.
    pub fn hold(&self, kind: RequestKind) -> Arc<Hold> {
        self.install_hold(kind, false)
    }

    /// Test seam: requests of `kind` are sent, and their answers wait until the returned
    /// hold is released (an answer delayed in transit).
    pub fn hold_answers(&self, kind: RequestKind) -> Arc<Hold> {
        self.install_hold(kind, true)
    }

    fn install_hold(&self, kind: RequestKind, answers: bool) -> Arc<Hold> {
        let (open, _) = tokio::sync::watch::channel(false);
        let hold = Arc::new(Hold {
            kind,
            answers,
            open,
            entered: tokio::sync::Notify::new(),
        });
        *self.hold.lock().unwrap() = Some(hold.clone());
        hold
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
        self.counter(kind).fetch_add(1, Ordering::Relaxed);
        let hold = self
            .hold
            .lock()
            .unwrap()
            .clone()
            .filter(|hold| hold.kind == kind && !*hold.open.borrow());
        if let Some(hold) = hold.as_ref().filter(|hold| !hold.answers) {
            hold.pass().await;
        }
        let result = request.await;
        if let Some(hold) = hold.as_ref().filter(|hold| hold.answers) {
            hold.pass().await;
        }
        self.record(&result);
        result
    }

    fn counter(&self, kind: RequestKind) -> &AtomicU64 {
        let c = &self.counters;
        match kind {
            RequestKind::Stat => &c.stat,
            RequestKind::List => &c.list,
            RequestKind::Get => &c.get,
            RequestKind::Range => &c.range,
            RequestKind::Put => &c.put,
            RequestKind::Append => &c.append,
            RequestKind::Delete => &c.delete,
            RequestKind::Move => &c.moves,
            RequestKind::ReadBatch => &c.read_batch,
        }
    }

    /// Any HTTP answer below 500 proves the server is reachable.
    fn record<T>(&self, result: &RemoteResult<T>) {
        let mut health = self.health.lock().unwrap();
        match result {
            Ok(_)
            | Err(ClientError::Api {
                status: 0..=499, ..
            }) => {
                health.reachable = true;
                health.last_success = Some(Utc::now());
            }
            Err(error) => {
                health.reachable = false;
                health.last_error = Some(format!("{} {error}", Utc::now().to_rfc3339()));
                health.failed_at = Some(std::time::Instant::now());
            }
        }
    }

    pub fn counts(&self) -> RequestCounts {
        let c = &self.counters;
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        RequestCounts {
            stat: load(&c.stat),
            list: load(&c.list),
            get: load(&c.get),
            range: load(&c.range),
            put: load(&c.put),
            append: load(&c.append),
            delete: load(&c.delete),
            moves: load(&c.moves),
            read_batch: load(&c.read_batch),
        }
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
        if_none_match: Option<&str>,
    ) -> RemoteResult<Fetched> {
        self.call(
            RequestKind::Get,
            self.client.get_if_changed(path, if_none_match),
        )
        .await
    }

    pub async fn read_range(
        &self,
        path: &FsPath,
        range: Range<u64>,
        if_match: &str,
    ) -> RemoteResult<Bytes> {
        self.call(
            RequestKind::Range,
            self.client.read_range(path, range, if_match),
        )
        .await
    }

    /// `content_length` must be set for a streamed body (its upload deadline comes from it).
    pub async fn put(
        &self,
        path: &FsPath,
        body: reqwest::Body,
        content_length: Option<u64>,
        condition: WriteCondition,
        key: Uuid,
    ) -> RemoteResult<Fresh<EntryMeta>> {
        let options = WriteOptions {
            condition,
            idempotency_key: Some(key),
            media_type: None,
            content_length,
        };
        self.call(RequestKind::Put, self.client.put_with(path, body, &options))
            .await
            .map(Fresh)
    }

    pub async fn append(
        &self,
        path: &FsPath,
        bytes: Bytes,
        base_size: u64,
        if_match: &str,
        key: Uuid,
    ) -> RemoteResult<Fresh<EntryMeta>> {
        self.call(
            RequestKind::Append,
            self.client.append(path, bytes, base_size, if_match, key),
        )
        .await
        .map(Fresh)
    }

    pub async fn delete(
        &self,
        path: &FsPath,
        if_match: Option<String>,
        key: Uuid,
    ) -> RemoteResult<()> {
        let condition = if_match.map_or(WriteCondition::None, WriteCondition::IfMatch);
        let options = WriteOptions {
            condition,
            idempotency_key: Some(key),
            media_type: None,
            content_length: None,
        };
        self.call(RequestKind::Delete, self.client.delete_with(path, &options))
            .await
    }

    pub async fn move_path(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
        target_if_match: Option<String>,
        key: Uuid,
    ) -> RemoteResult<()> {
        let request = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
            target_if_match,
        };
        self.call(
            RequestKind::Move,
            self.client.move_with(&request, Some(key)),
        )
        .await
        .map(|_| ())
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
