#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use agent_fs_client::{Auth, Client, ClientConfig, RetryPolicy, reqwest};
use agent_fs_mount::attr::{Ino, ROOT_INO};
use agent_fs_mount::core::MountCore;
use agent_fs_mount::errno::Errno;
use agent_fs_mount::notify::RecordingNotifier;
use agent_fs_mount::remote::RequestCounts;
use agent_fs_mount::{Lookup, MountConfig};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use agent_fs_testkit::TestServer;

pub fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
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

    pub async fn as_user(principal: &str) -> Self {
        Self::build(Some(principal), |_| {}).await
    }

    pub async fn build(principal: Option<&str>, customize: impl FnOnce(&mut MountConfig)) -> Self {
        Self::over(TestServer::spawn().await, principal, customize)
    }

    /// A second mount over the same server and tenant (two-mount tests).
    pub fn second_mount(&self) -> Harness {
        let server = TestServer {
            base_url: self.server.base_url.clone(),
            tenant: self.server.tenant.clone(),
        };
        Self::over(server, None, |_| {})
    }

    fn over(
        server: TestServer,
        principal: Option<&str>,
        customize: impl FnOnce(&mut MountConfig),
    ) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let mut config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        customize(&mut config);
        let client = match principal {
            Some(principal) => server.client_as(principal, &[]),
            None => server.client(),
        };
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

    pub async fn server_bytes(&self, path: &str) -> Vec<u8> {
        self.api().read(&p(path)).await.unwrap().to_vec()
    }

    pub fn counts(&self) -> RequestCounts {
        self.core.request_counts()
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

    pub async fn parent_and_name(&self, path: &str) -> (Ino, String) {
        let path = p(path);
        let parent = self.ino(path.parent().unwrap().as_str()).await;
        (parent, path.name().to_owned())
    }
}

/// A core whose server port refuses connections, with a short timeout and no retries.
pub fn unreachable_core() -> MountCore {
    let config = ClientConfig {
        request_timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_millis(500),
        stall_timeout: Duration::from_secs(1),
        min_upload_bytes_per_sec: 1 << 20,
        retry: RetryPolicy {
            attempts: 1,
            delays: vec![],
        },
    };
    let client = Client::with_config(
        "http://127.0.0.1:9",
        Auth::Open {
            tenant: "t".into(),
            principal: None,
            groups: vec![],
            scope: None,
        },
        config,
    );
    let cache = std::env::temp_dir().join(format!("agent-fs-mount-{}", uuid::Uuid::new_v4()));
    MountCore::new(
        MountConfig::new(FsPath::root(), cache, 1000, 1000),
        client,
        Arc::new(RecordingNotifier::default()),
    )
    .unwrap()
}
