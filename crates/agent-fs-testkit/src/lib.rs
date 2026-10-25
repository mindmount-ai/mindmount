//! Shared test infrastructure: one Postgres + s3mock per test process, and in-process
//! agent-fs servers on random ports. Used by the server's and the mount's integration tests.

use agent_fs_proto::wire::TENANT_HEADER;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{
    AclEntry, CreateLinkRequest, PrincipalType, PutAnchorRequest, SetAclRequest,
};
use agent_fs_proto::path::FsPath;
use agent_fs_server::app::{build_state, serve_on};
use agent_fs_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, DatabaseLimits, JobsConfig, Limits,
};
use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{GenericImage, ImageExt};
use uuid::Uuid;

pub const BUCKET: &str = "agent-fs-test";
const APP_ROLE_PASSWORD: &str = "test";

pub struct TestEnv {
    pub admin_db_url: String,
    pub app_db_url: String,
    pub s3_endpoint: String,
    pub bucket: String,
}

static ENV: OnceLock<TestEnv> = OnceLock::new();
static CONTAINER_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}

/// testcontainers 0.27 has no reaper, and the containers live in a task that never ends, so
/// nothing drops them. Remove them when the test process exits normally.
extern "C" fn remove_containers() {
    let ids = CONTAINER_IDS
        .lock()
        .map(|ids| ids.clone())
        .unwrap_or_default();
    let _ = Command::new("docker")
        .args(["rm", "--force", "--volumes"])
        .args(&ids)
        .output();
}

/// Containers live on a dedicated thread with its own runtime, so every `#[tokio::test]`
/// runtime can share them safely. They are removed by `remove_containers` on exit.
pub fn env() -> &'static TestEnv {
    ENV.get_or_init(|| {
        // SAFETY: called once, before any test spawns S3 clients that read these variables.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
            std::env::set_var("AWS_REGION", "us-east-1");
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let postgres = Postgres::default().with_tag("16-alpine").start().await.expect("postgres");
                let s3 = GenericImage::new("adobe/s3mock", "4.7.0")
                    .with_exposed_port(9090.tcp())
                    .with_wait_for(WaitFor::Nothing)
                    .with_env_var("initialBuckets", BUCKET)
                    .start()
                    .await
                    .expect("s3mock");
                CONTAINER_IDS
                    .lock()
                    .unwrap()
                    .extend([postgres.id().to_owned(), s3.id().to_owned()]);
                // SAFETY: `remove_containers` is a plain `extern "C" fn` with no captured state.
                unsafe { atexit(remove_containers) };
                let pg_port = postgres.get_host_port_ipv4(5432).await.expect("pg port");
                let s3_port = s3.get_host_port_ipv4(9090).await.expect("s3 port");
                let s3_endpoint = format!("http://127.0.0.1:{s3_port}");
                wait_for_http(&s3_endpoint).await;

                let admin_db_url = format!("postgres://postgres:postgres@127.0.0.1:{pg_port}/postgres");
                let admin = PgPool::connect(&admin_db_url).await.expect("admin pool");
                agent_fs_server::db::MIGRATOR.run(&admin).await.expect("migrations");
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "CREATE ROLE agent_fs_test LOGIN PASSWORD '{APP_ROLE_PASSWORD}' IN ROLE agent_fs_app"
                )))
                .execute(&admin)
                .await
                .expect("app role");
                admin.close().await;

                sender
                    .send(TestEnv {
                        app_db_url: format!(
                            "postgres://agent_fs_test:{APP_ROLE_PASSWORD}@127.0.0.1:{pg_port}/postgres"
                        ),
                        admin_db_url,
                        s3_endpoint,
                        bucket: BUCKET.to_owned(),
                    })
                    .expect("send env");
                let _keep_alive = (postgres, s3);
                std::future::pending::<()>().await;
            });
        });
        receiver.recv_timeout(Duration::from_secs(180)).expect("test environment did not start")
    })
}

async fn wait_for_http(url: &str) {
    let client = reqwest::Client::new();
    for _ in 0..120 {
        if client.get(url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{url} did not become ready");
}

/// Many servers share one Postgres (`max_connections` 100), so each gets a small pool.
const TEST_DB_MAX_CONNECTIONS: u32 = 8;

pub fn test_config() -> Config {
    let env = env();
    Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        database_url: env.app_db_url.clone(),
        auth: AuthConfig {
            mode: AuthMode::None,
            issuers: vec![],
            allow_hs256: false,
        },
        blobs: BlobConfig {
            backend: BlobBackend::S3,
            bucket: env.bucket.clone(),
            region: "us-east-1".into(),
            endpoint: Some(env.s3_endpoint.clone()),
            force_path_style: true,
            prefix: "agent-fs".into(),
        },
        limits: Limits {
            database: DatabaseLimits {
                db_max_connections: TEST_DB_MAX_CONNECTIONS,
            },
            ..Limits::default()
        },
        jobs: JobsConfig {
            enabled: false,
            ..JobsConfig::default()
        },
    }
}

/// An in-process server in open auth mode with a fresh tenant.
pub struct TestServer {
    pub base_url: String,
    pub tenant: String,
}

impl TestServer {
    pub async fn spawn() -> Self {
        let state = build_state(test_config()).await.expect("state");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_on(listener, state));
        Self {
            base_url,
            tenant: format!("t-{}", Uuid::new_v4()),
        }
    }

    /// Root in this tenant: no identity headers, so the ACL does not apply.
    pub fn client(&self) -> Client {
        Client::new(self.base_url.clone(), self.open_auth(None, &[]))
    }

    pub fn client_as(&self, principal: &str, groups: &[&str]) -> Client {
        Client::new(
            self.base_url.clone(),
            self.open_auth(Some(principal), groups),
        )
    }

    pub fn open_auth(&self, principal: Option<&str>, groups: &[&str]) -> Auth {
        Auth::Open {
            tenant: self.tenant.clone(),
            principal: principal.map(str::to_owned),
            groups: groups.iter().map(|g| (*g).to_owned()).collect(),
            scope: None,
        }
    }

    async fn admin(&self, method: reqwest::Method, route: &str, body: serde_json::Value) {
        let response = reqwest::Client::new()
            .request(method, format!("{}{route}", self.base_url))
            .header(TENANT_HEADER, &self.tenant)
            .json(&body)
            .send()
            .await
            .expect("admin request");
        assert!(
            response.status().is_success(),
            "{route}: {}",
            response.text().await.unwrap()
        );
    }

    /// `entries`: (principal type, id, can_read, can_write).
    pub async fn set_acl(&self, path: &str, entries: &[(PrincipalType, &str, bool, bool)]) {
        let request = SetAclRequest {
            path: FsPath::parse(path).unwrap(),
            entries: entries
                .iter()
                .map(|(principal_type, id, can_read, can_write)| AclEntry {
                    principal_type: *principal_type,
                    principal_id: (*id).to_owned(),
                    can_read: *can_read,
                    can_write: *can_write,
                })
                .collect(),
        };
        self.admin(
            reqwest::Method::PUT,
            "/v1/acl",
            serde_json::to_value(request).unwrap(),
        )
        .await;
    }

    pub async fn link(&self, path: &str, target: &str) {
        let request = CreateLinkRequest {
            path: FsPath::parse(path).unwrap(),
            target: FsPath::parse(target).unwrap(),
            traverse: false,
        };
        self.admin(
            reqwest::Method::POST,
            "/v1/links",
            serde_json::to_value(request).unwrap(),
        )
        .await;
    }

    pub async fn anchor(&self, path: &str) {
        let request = PutAnchorRequest {
            path: FsPath::parse(path).unwrap(),
            snapshots: None,
        };
        self.admin(
            reqwest::Method::PUT,
            "/v1/anchors",
            serde_json::to_value(request).unwrap(),
        )
        .await;
    }
}
