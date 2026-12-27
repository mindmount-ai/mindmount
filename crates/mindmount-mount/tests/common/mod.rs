pub mod proxy;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mindmount_client::{
    Auth, BatchRequest, Client, ClientConfig, ClientError, RetryPolicy, reqwest,
};
use mindmount_mount::attr::{Ino, ROOT_INO};
use mindmount_mount::core::MountCore;
use mindmount_mount::errno::Errno;
use mindmount_mount::nfs::NfsMount;
use mindmount_mount::nfs::server::nfs::{fileid3, filename3};
use mindmount_mount::nfs::server::vfs::NFSFileSystem;
use mindmount_mount::notify::RecordingNotifier;
use mindmount_mount::remote::{RequestCounts, RequestKind};
use mindmount_mount::{Backend, EntryOwner, Lookup, MountConfig, OpenMode};
use mindmount_proto::BATCH_MAX_ITEMS;
use mindmount_proto::api::{BatchItem, BatchPut};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use mindmount_testkit::TestServer;

pub use mindmount_testkit::p;

pub fn write_mode() -> OpenMode {
    OpenMode {
        write: true,
        ..OpenMode::default()
    }
}

/// `>>`: append without reading.
pub fn append_mode() -> OpenMode {
    OpenMode {
        write: true,
        append: true,
        ..OpenMode::default()
    }
}

pub fn truncate_mode() -> OpenMode {
    OpenMode {
        write: true,
        truncate: true,
        ..OpenMode::default()
    }
}

/// `O_CREAT|O_EXCL`: the first save claims the name, or the create itself for a name on the
/// immediate-claim list (`*.lock`).
pub fn exclusive_mode() -> OpenMode {
    OpenMode {
        write: true,
        exclusive: true,
        ..OpenMode::default()
    }
}

/// A metadata freshness window short enough to wait past cheaply (the default is 1 s).
pub const SHORT_FRESHNESS: Duration = Duration::from_millis(250);
/// Past `SHORT_FRESHNESS` with room for a loaded box: the next lookup or getattr asks again.
pub const PAST_FRESHNESS: Duration = Duration::from_millis(500);

/// Past the default 1 s freshness with room for a loaded box: a record or a recent folder
/// listing taken before it answers nothing any more.
pub const PAST_DEFAULT_FRESHNESS: Duration = Duration::from_millis(1_200);

pub fn is_found(answer: &Lookup) -> bool {
    matches!(answer, Lookup::Found(_))
}

pub fn is_missing(answer: &Lookup) -> bool {
    matches!(answer, Lookup::NotFound { .. })
}

/// Gives the mount `SHORT_FRESHNESS`, for tests that wait for a record to expire.
pub fn short_freshness(config: &mut MountConfig) {
    config.metadata_freshness = SHORT_FRESHNESS;
}

const TEST_OWNER: EntryOwner = EntryOwner {
    uid: 1000,
    gid: 1001,
};

/// How long `wait_until` waits before it fails the test.
const WAIT_LIMIT: Duration = Duration::from_secs(5);
/// How often `wait_until` checks again.
const WAIT_POLL: Duration = Duration::from_millis(10);

/// Waits until `ready` holds. Fails the test, naming `what`, if it does not hold within
/// `WAIT_LIMIT`.
pub async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// How often `wait_for` checks again: its checks may send requests.
const WAIT_FOR_POLL: Duration = Duration::from_millis(20);

/// Waits until `ready` holds. Fails the test, naming `what`, if it does not hold within
/// `limit`.
pub async fn wait_for(what: &str, limit: Duration, mut ready: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !ready().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(WAIT_FOR_POLL).await;
    }
}

/// An NFS name.
pub fn nfs_name(text: &str) -> filename3 {
    text.as_bytes().into()
}

/// Mount-relative path → file id over NFS, looking up one name at a time like the client.
pub async fn nfs_lookup_path(mount: &NfsMount, path: &str) -> fileid3 {
    let mut id = mount.root_dir();
    for segment in p(path).segments() {
        id = mount.lookup(id, &nfs_name(segment)).await.unwrap();
    }
    id
}

/// A server, a `MountCore` over it, and helpers that drive the core the way the kernel
/// would: lookups one name at a time, then open/read/write/flush/release.
pub struct Harness {
    pub server: TestServer,
    pub core: MountCore,
    pub notifier: Arc<RecordingNotifier>,
    _cache: tempfile::TempDir,
}

impl Harness {
    pub async fn new() -> Self {
        Self::build(None, |_| {}).await
    }

    pub async fn with_config(customize: impl FnOnce(&mut MountConfig)) -> Self {
        Self::build(None, customize).await
    }

    pub async fn with_short_freshness() -> Self {
        Self::with_config(short_freshness).await
    }

    /// A mount on the `nfs` backend, with its default local-only names.
    pub async fn nfs() -> Self {
        Self::nfs_with(|_| {}).await
    }

    /// `nfs` with the mount's config adjusted by `customize` after the backend is chosen.
    pub async fn nfs_with(customize: impl FnOnce(&mut MountConfig)) -> Self {
        Self::with_config(|config| {
            config.use_backend(Backend::Nfs);
            customize(config);
        })
        .await
    }

    pub async fn as_user(principal: &str) -> Self {
        Self::build(Some(principal), |_| {}).await
    }

    pub async fn build(principal: Option<&str>, customize: impl FnOnce(&mut MountConfig)) -> Self {
        let server = TestServer::spawn().await;
        let client = match principal {
            Some(principal) => server.client_as(principal, &[]),
            None => server.client(),
        };
        Self::over(server, client, customize)
    }

    /// A second mount over the same server and tenant, as root (two-mount tests).
    pub fn second_mount(&self) -> Harness {
        self.second_mount_with(self.server.client())
    }

    /// A second mount over the same server and tenant, acting through `client`.
    pub fn second_mount_with(&self, client: Client) -> Harness {
        Self::over(self.server.clone(), client, |_| {})
    }

    /// A mount whose requests go through a breakable proxy, with 1 s timeouts and no client
    /// retries (so the mount's own retry rules are what the test sees).
    pub async fn behind_proxy() -> (Harness, proxy::Proxy) {
        Self::behind_proxy_with(|_| {}).await
    }

    /// `behind_proxy` with the mount's config adjusted by `customize`.
    pub async fn behind_proxy_with(
        customize: impl FnOnce(&mut MountConfig),
    ) -> (Harness, proxy::Proxy) {
        let server = TestServer::spawn().await;
        let proxy = proxy::Proxy::start(&server.base_url).await;
        let client =
            Client::with_config(proxy.url.clone(), server.root_auth(), no_retry_config()).unwrap();
        (Self::over(server, client, customize), proxy)
    }

    /// A mount over `server` through `client`, its config adjusted by `customize`.
    pub fn over(
        server: TestServer,
        client: Client,
        customize: impl FnOnce(&mut MountConfig),
    ) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let mut config = MountConfig::new(FsPath::root(), cache.path().join("mount"), TEST_OWNER);
        customize(&mut config);
        let notifier = Arc::new(RecordingNotifier::default());
        let core = MountCore::new(config, client, notifier.clone()).unwrap();
        Self {
            server,
            core,
            notifier,
            _cache: cache,
        }
    }

    /// Root client for seeding and checking through the API.
    pub fn api(&self) -> Client {
        self.server.client()
    }

    pub async fn put(&self, path: &str, content: impl Into<reqwest::Body>) -> EntryMeta {
        self.api().put(&p(path), content, None).await.unwrap()
    }

    /// Writes many small files through `POST /v1/batch`, `BATCH_MAX_ITEMS` per batch, and
    /// fails unless each one is created.
    pub async fn put_many(&self, files: Vec<(FsPath, String)>) {
        for chunk in files.chunks(BATCH_MAX_ITEMS) {
            let mut request = BatchRequest {
                items: Vec::with_capacity(chunk.len()),
                bodies: Vec::with_capacity(chunk.len()),
            };
            for (index, (path, content)) in chunk.iter().enumerate() {
                let part = index.to_string();
                request.items.push(BatchItem::Put(BatchPut {
                    executable: None,
                    path: path.clone(),
                    body: part.clone(),
                    if_match: None,
                    if_none_match: None,
                    key: None,
                    media_type: None,
                    metadata: None,
                    external_key: None,
                }));
                request.bodies.push((part, Bytes::from(content.clone())));
            }
            let answer = self.api().batch(request).await.unwrap();
            assert!(
                answer.items.iter().all(|item| item.status == 201),
                "every put creates its file: {:?}",
                answer.items.iter().find(|item| item.status != 201)
            );
        }
    }

    pub async fn server_bytes(&self, path: &str) -> Vec<u8> {
        self.api().read(&p(path)).await.unwrap().to_vec()
    }

    /// Whether the server has nothing at `path`: a 404, not any other failure.
    pub async fn server_lacks(&self, path: &str) -> bool {
        matches!(
            self.api().stat(&p(path)).await,
            Err(ClientError::Api { status: 404, .. })
        )
    }

    /// Sends the mount's queued saves and waits for their answers (spec "Waiting"), and for
    /// the direct saves of files a batch could not carry: a test that checks the server after
    /// `close` settles first.
    pub async fn settle(&self) {
        self.core.send_queue_and_wait().await.unwrap();
        self.core.wait_for_direct_saves().await;
    }

    pub fn counts(&self) -> RequestCounts {
        self.core.request_counts()
    }

    /// Requests since `before` that carry file bytes: puts, deltas and batches.
    pub fn bodies_sent(&self, before: &RequestCounts) -> u64 {
        let used = self.counts().since(before);
        used[RequestKind::Put] + used[RequestKind::Patch] + used[RequestKind::Batch]
    }

    /// The NFS backend over this mount's core, saving a file after `save_idle` with no write.
    pub fn nfs_mount(&self, save_idle: Duration) -> NfsMount {
        NfsMount::new(self.core.clone(), save_idle)
    }

    /// Waits until at least `ranges` ranged GETs were sent since `before` and no range fetch
    /// is in flight: the read-ahead those reads started has finished.
    pub async fn wait_for_read_ahead(&self, before: &RequestCounts, ranges: u64) {
        wait_until("the read-ahead", || {
            self.counts().since(before)[RequestKind::Range] >= ranges
                && self.core.range_fetches_in_flight() == 0
        })
        .await;
    }

    /// Mount-relative path → inode, looking up one name at a time like the kernel.
    pub async fn try_ino(&self, path: &str) -> Result<Option<Ino>, Errno> {
        let mut ino = ROOT_INO;
        for name in p(path).segments() {
            match self.core.lookup(ino, name).await? {
                Lookup::Found(entry) => ino = entry.attr.ino,
                Lookup::NotFound { .. } => return Ok(None),
            }
        }
        Ok(Some(ino))
    }

    pub async fn ino(&self, path: &str) -> Ino {
        self.try_ino(path)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{path} not found"))
    }

    /// open(O_RDONLY) + read to EOF in 128 KiB requests (the kernel's usual size) + release.
    pub async fn read_file(&self, path: &str) -> Result<Vec<u8>, Errno> {
        let ino = self.ino(path).await;
        let opened = self.core.open(ino, OpenMode::read_only()).await?;
        let mut out = Vec::new();
        loop {
            let chunk = self
                .core
                .read(opened.fh, out.len() as u64, 128 * 1024)
                .await;
            match chunk {
                Ok(bytes) if bytes.is_empty() => break,
                Ok(bytes) => out.extend_from_slice(&bytes),
                Err(errno) => {
                    self.core.release(opened.fh).await;
                    return Err(errno);
                }
            }
        }
        self.core.release(opened.fh).await;
        Ok(out)
    }

    /// The mount's content cache files as (name, disk inode): a rewrite changes the inode.
    pub fn cached_content_files(&self) -> Vec<(String, u64)> {
        use std::os::unix::fs::MetadataExt;
        let mut files: Vec<(String, u64)> = std::fs::read_dir(self.core.work_dir().join("content"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, entry.metadata().unwrap().ino())
            })
            .collect();
        files.sort();
        files
    }

    /// The names `readdir` lists for the folder `ino`.
    pub async fn names_in(&self, ino: Ino) -> Vec<String> {
        let fh = self.core.opendir(ino).await.unwrap();
        let names = self
            .core
            .readdir(fh, 0)
            .unwrap()
            .into_iter()
            .map(|item| item.name)
            .collect();
        self.core.releasedir(fh);
        names
    }

    pub async fn names_at(&self, folder: &str) -> Vec<String> {
        self.names_in(self.ino(folder).await).await
    }

    pub async fn status_text(&self) -> String {
        use mindmount_mount::attr::STATUS_FILE_INO;
        let opened = self
            .core
            .open(STATUS_FILE_INO, OpenMode::read_only())
            .await
            .unwrap();
        let bytes = self.core.read(opened.fh, 0, 64 * 1024).await.unwrap();
        self.core.release(opened.fh).await;
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    pub async fn parent_and_name(&self, path: &str) -> (Ino, String) {
        let path = p(path);
        let parent = self.ino(path.parent().unwrap().as_str()).await;
        (parent, path.name().to_owned())
    }

    /// Python `open(path, "w").write(data)`: create (or truncate), one write, close.
    pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<(), Errno> {
        let fh = match self.try_ino(path).await? {
            Some(ino) => self.core.open(ino, truncate_mode()).await?.fh,
            None => {
                let (parent, name) = self.parent_and_name(path).await;
                self.core.create(parent, &name, write_mode()).await?.1.fh
            }
        };
        let result = async {
            self.core
                .write(fh, 0, bytes::Bytes::copy_from_slice(data))
                .await?;
            self.core.flush(fh).await
        }
        .await;
        self.core.release(fh).await;
        result
    }
}

/// 1 s timeouts and a single attempt: failures reach the test at once.
pub fn no_retry_config() -> ClientConfig {
    ClientConfig {
        request_timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_millis(500),
        stall_timeout: Duration::from_secs(1),
        search_timeout: Duration::from_secs(1),
        queued_timeout: Duration::from_secs(1),
        min_upload_bytes_per_sec: 1 << 20,
        retry: RetryPolicy {
            attempts: 1,
            delays: vec![],
        },
    }
}

/// A core whose server port refuses connections, with a short timeout and no retries. Its
/// cache folder is removed when this is dropped.
pub struct UnreachableCore {
    pub core: MountCore,
    _cache: tempfile::TempDir,
}

pub fn unreachable_core() -> UnreachableCore {
    let client =
        Client::with_config("http://127.0.0.1:9", Auth::open("t"), no_retry_config()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let core = MountCore::new(
        MountConfig::new(FsPath::root(), cache.path().join("mount"), TEST_OWNER),
        client,
        Arc::new(RecordingNotifier::default()),
    )
    .unwrap();
    UnreachableCore {
        core,
        _cache: cache,
    }
}
