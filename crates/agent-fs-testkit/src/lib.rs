//! Shared test infrastructure: one Postgres + s3mock per test process, and in-process
//! agent-fs servers on random ports. Used by the server's and the mount's integration tests.

use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{
    AclEntry, CreateLinkRequest, PrincipalType, PutAnchorRequest, SetAclRequest,
};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::wire::TENANT_HEADER;
use agent_fs_proto::wire::routes::{ACL, ANCHORS, LINKS};
use agent_fs_server::app::{AppState, build_state, serve_on};
use agent_fs_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, DatabaseLimits, JobsConfig, Limits,
};
use reqwest::StatusCode;
use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, GenericImage, ImageExt};
use uuid::Uuid;

pub const BUCKET: &str = "agent-fs-test";
const APP_ROLE: &str = "agent_fs_test";
const APP_ROLE_PASSWORD: &str = "test";
const AWS_TEST_CREDENTIAL: &str = "test";
const AWS_TEST_REGION: &str = "us-east-1";
const POSTGRES_TAG: &str = "16-alpine";
const POSTGRES_PORT: u16 = 5432;
const POSTGRES_ADMIN_CREDENTIAL: &str = "postgres";
const S3_MOCK_IMAGE: &str = "adobe/s3mock";
const S3_MOCK_TAG: &str = "4.7.0";
const S3_MOCK_PORT: u16 = 9090;
const S3_READY_ATTEMPTS: u32 = 120;
const S3_READY_POLL_INTERVAL: Duration = Duration::from_millis(500);
const ENV_START_TIMEOUT: Duration = Duration::from_secs(180);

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
        set_aws_credentials();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let postgres = start_postgres().await;
                let s3 = start_s3_mock().await;
                CONTAINER_IDS
                    .lock()
                    .unwrap()
                    .extend([postgres.id().to_owned(), s3.id().to_owned()]);
                // SAFETY: `remove_containers` is a plain `extern "C" fn` with no captured state.
                unsafe { atexit(remove_containers) };
                let postgres_port = postgres
                    .get_host_port_ipv4(POSTGRES_PORT)
                    .await
                    .expect("pg port");
                let s3_port = s3.get_host_port_ipv4(S3_MOCK_PORT).await.expect("s3 port");
                let s3_endpoint = format!("http://127.0.0.1:{s3_port}");
                wait_for_http(&s3_endpoint).await;

                let admin_db_url = format!(
                    "postgres://{POSTGRES_ADMIN_CREDENTIAL}:{POSTGRES_ADMIN_CREDENTIAL}@127.0.0.1:{postgres_port}/postgres"
                );
                migrate_and_create_app_role(&admin_db_url).await;

                sender
                    .send(TestEnv {
                        app_db_url: format!(
                            "postgres://{APP_ROLE}:{APP_ROLE_PASSWORD}@127.0.0.1:{postgres_port}/postgres"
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
        receiver
            .recv_timeout(ENV_START_TIMEOUT)
            .expect("test environment did not start")
    })
}

fn set_aws_credentials() {
    // SAFETY: called once, before any test spawns S3 clients that read these variables.
    unsafe {
        std::env::set_var("AWS_ACCESS_KEY_ID", AWS_TEST_CREDENTIAL);
        std::env::set_var("AWS_SECRET_ACCESS_KEY", AWS_TEST_CREDENTIAL);
        std::env::set_var("AWS_REGION", AWS_TEST_REGION);
    }
}

async fn start_postgres() -> ContainerAsync<Postgres> {
    Postgres::default()
        .with_tag(POSTGRES_TAG)
        .start()
        .await
        .expect("postgres")
}

async fn start_s3_mock() -> ContainerAsync<GenericImage> {
    GenericImage::new(S3_MOCK_IMAGE, S3_MOCK_TAG)
        .with_exposed_port(S3_MOCK_PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_env_var("initialBuckets", BUCKET)
        .start()
        .await
        .expect("s3mock")
}

async fn migrate_and_create_app_role(admin_db_url: &str) {
    let admin = PgPool::connect(admin_db_url).await.expect("admin pool");
    agent_fs_server::db::MIGRATOR
        .run(&admin)
        .await
        .expect("migrations");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {APP_ROLE} LOGIN PASSWORD '{APP_ROLE_PASSWORD}' IN ROLE agent_fs_app"
    )))
    .execute(&admin)
    .await
    .expect("app role");
    admin.close().await;
}

async fn wait_for_http(url: &str) {
    let client = reqwest::Client::new();
    for _ in 0..S3_READY_ATTEMPTS {
        if client.get(url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(S3_READY_POLL_INTERVAL).await;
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
            region: AWS_TEST_REGION.into(),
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
#[derive(Clone)]
pub struct TestServer {
    pub base_url: String,
    pub tenant: String,
    pub state: AppState,
}

/// `FsPath::parse` for literals in tests.
pub fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

impl TestServer {
    pub async fn spawn() -> Self {
        Self::spawn_with(|_| {}).await
    }

    pub async fn spawn_with(customize: impl FnOnce(&mut Config)) -> Self {
        let mut config = test_config();
        customize(&mut config);
        let state = build_state(config).await.expect("state");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_on(listener, state.clone()));
        Self {
            base_url,
            tenant: format!("t-{}", Uuid::new_v4()),
            state,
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
        let auth = Auth::open(self.tenant.clone()).with_groups(groups.iter().copied());
        match principal {
            Some(principal) => auth.as_principal(principal),
            None => auth,
        }
    }

    async fn admin(
        &self,
        method: reqwest::Method,
        route: &str,
        body: serde_json::Value,
        expected_status: u16,
    ) {
        let request = format!("{method} {route} {body}");
        let response = reqwest::Client::new()
            .request(method, format!("{}{route}", self.base_url))
            .header(TENANT_HEADER, &self.tenant)
            .json(&body)
            .send()
            .await
            .unwrap_or_else(|error| panic!("{request}: {error}"));
        let status = response.status();
        assert_eq!(
            status.as_u16(),
            expected_status,
            "{request}: {}",
            response.text().await.unwrap()
        );
    }

    /// `entries`: (principal type, id, can_read, can_write).
    pub async fn set_acl(&self, path: &str, entries: &[(PrincipalType, &str, bool, bool)]) {
        let request = SetAclRequest {
            path: p(path),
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
            ACL,
            serde_json::to_value(request).unwrap(),
            StatusCode::OK.as_u16(),
        )
        .await;
    }

    /// Makes `path` readable and writable by `user` only.
    pub async fn restrict(&self, path: &str, user: &str) {
        self.set_acl(path, &[(PrincipalType::User, user, true, true)])
            .await;
    }

    /// Creates a link through `POST /v1/links` as root, which also materializes the target's
    /// anchor.
    pub async fn link(&self, path: &str, target: &str, traverse: bool) {
        let request = CreateLinkRequest {
            path: p(path),
            target: p(target),
            traverse,
        };
        self.admin(
            reqwest::Method::POST,
            LINKS,
            serde_json::to_value(request).unwrap(),
            StatusCode::CREATED.as_u16(),
        )
        .await;
    }

    pub async fn anchor(&self, path: &str) {
        let request = PutAnchorRequest {
            path: p(path),
            snapshots: None,
        };
        self.admin(
            reqwest::Method::PUT,
            ANCHORS,
            serde_json::to_value(request).unwrap(),
            StatusCode::OK.as_u16(),
        )
        .await;
    }
}
