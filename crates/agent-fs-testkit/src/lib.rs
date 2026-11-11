//! Shared test infrastructure: one Postgres + s3mock per test process, and in-process
//! agent-fs servers on random ports. Used by the server's and the mount's integration tests.

use std::process::Command;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use agent_fs_client::{Auth, Client};
use agent_fs_proto::api::{
    AclEntry, CreateLinkRequest, PrincipalType, PutAnchorRequest, SetAclRequest,
};
use agent_fs_proto::path::FsPath;
use agent_fs_server::app::{AppState, build_state, serve_metrics_on, serve_on};
use agent_fs_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use agent_fs_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, DatabaseLimits, IssuerConfig,
    IssuerKeys, JobsConfig, Limits,
};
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
/// One readiness probe may not use up the whole start-up budget.
const S3_READY_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const ENV_START_TIMEOUT: Duration = Duration::from_secs(180);

pub struct TestEnv {
    pub admin_db_url: String,
    pub app_db_url: String,
    pub s3_endpoint: String,
    pub bucket: String,
}

static ENV: OnceLock<Result<TestEnv, String>> = OnceLock::new();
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
    if ids.is_empty() {
        return;
    }
    let _ = Command::new("docker")
        .args(["rm", "--force", "--volumes"])
        .args(&ids)
        .output();
}

/// Containers live on a dedicated thread with its own runtime, so every `#[tokio::test]`
/// runtime can share them safely. They are removed by `remove_containers` on exit.
pub fn env() -> &'static TestEnv {
    started(&ENV, start_env)
}

/// `OnceLock::get_or_init` does not remember a panic, so a failed start is kept as an `Err`:
/// every later test fails at once instead of starting its own containers.
fn started<T>(cell: &OnceLock<Result<T, String>>, start: impl FnOnce() -> Result<T, String>) -> &T {
    match cell.get_or_init(start) {
        Ok(value) => value,
        Err(reason) => panic!("test environment did not start: {reason}"),
    }
}

fn start_env() -> Result<TestEnv, String> {
    set_aws_credentials();
    // Registered before anything starts, so a container that starts is removed even when
    // the next one fails.
    // SAFETY: `remove_containers` is a plain `extern "C" fn` with no captured state.
    unsafe { atexit(remove_containers) };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async move {
            let postgres = start_postgres().await;
            register_for_removal(postgres.id());
            let s3 = start_s3_mock().await;
            register_for_removal(s3.id());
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
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => format!("no answer within {ENV_START_TIMEOUT:?}"),
            RecvTimeoutError::Disconnected => {
                "the start-up thread panicked; its message is printed above".to_owned()
            }
        })
}

fn register_for_removal(id: &str) {
    CONTAINER_IDS.lock().unwrap().push(id.to_owned());
}

fn set_aws_credentials() {
    // SAFETY: not guaranteed. `set_var` is undefined behaviour while another thread reads or
    // writes any environment variable, and this runs inside the first test that needs the
    // environment while libtest may run other tests. Accepted in test code: it runs once,
    // before this process builds an S3 client, and the risk is a rare crash of a test run.
    // Passing the credentials explicitly needs a test-only seam in the server's
    // `S3BlobStore`, which reads them through `AmazonS3Builder::from_env`.
    unsafe {
        std::env::set_var("AWS_ACCESS_KEY_ID", AWS_TEST_CREDENTIAL);
        std::env::set_var("AWS_SECRET_ACCESS_KEY", AWS_TEST_CREDENTIAL);
        std::env::set_var("AWS_REGION", AWS_TEST_REGION);
    }
}

/// Which Postgres settings the containerized database runs with. `Default` is the testkit's
/// fast test database (the image's `-c fsync=off`), so earlier benchmark reports stay
/// comparable. `Production` mirrors `bench/mount/postgres.production.conf` with fsync on, so a
/// bench measures what an operator sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostgresProfile {
    Default,
    Production,
}

const PROFILE_VARIABLE: &str = "BENCH_PG_PROFILE";
// Outside this crate, and `.dockerignore` leaves `bench` out of the build context: an image that
// builds the testkit must add this file.
const PRODUCTION_PROFILE: &str = include_str!("../../../bench/mount/postgres.production.conf");
/// work_mem 16 MB parallel hashes use `/dev/shm`, which Docker limits to 64 MB by default.
const PRODUCTION_SHM_BYTES: u64 = 256 * 1024 * 1024;

/// Reads `BENCH_PG_PROFILE`: unset means `Default`. A typo panics instead of silently
/// benchmarking the wrong database.
pub fn postgres_profile() -> PostgresProfile {
    match std::env::var(PROFILE_VARIABLE).as_deref() {
        Err(_) | Ok("default") => PostgresProfile::Default,
        Ok("production") => PostgresProfile::Production,
        Ok(other) => panic!("{PROFILE_VARIABLE}={other:?}; allowed values: default, production"),
    }
}

impl PostgresProfile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Production => "production",
        }
    }

    /// The `(setting, value)` pairs the profile sets; none for `Default`.
    pub fn settings(self) -> Vec<(&'static str, &'static str)> {
        match self {
            Self::Default => Vec::new(),
            Self::Production => parse_profile(PRODUCTION_PROFILE),
        }
    }
}

/// The settings a profile can change, so the default profile prints the same `SHOW`s as the
/// production one and the two reports line up.
pub fn profile_setting_names() -> Vec<&'static str> {
    parse_profile(PRODUCTION_PROFILE)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Plain `key = value` lines; `#` starts a comment, also after a value.
fn parse_profile(text: &'static str) -> Vec<(&'static str, &'static str)> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect()
}

/// `None` keeps the image's own command. `with_cmd` replaces that command entirely, so the
/// production list is explicit and leaves out `-c fsync=off`.
fn postgres_args(profile: PostgresProfile) -> Option<Vec<String>> {
    match profile {
        PostgresProfile::Default => None,
        PostgresProfile::Production => Some(
            profile
                .settings()
                .into_iter()
                .flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={value}")])
                .collect(),
        ),
    }
}

async fn start_postgres() -> ContainerAsync<Postgres> {
    let profile = postgres_profile();
    let image = Postgres::default().with_tag(POSTGRES_TAG);
    let Some(args) = postgres_args(profile) else {
        return image.start().await.expect("postgres");
    };
    image
        .with_cmd(args)
        .with_shm_size(PRODUCTION_SHM_BYTES)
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
    let client = reqwest::Client::builder()
        .timeout(S3_READY_REQUEST_TIMEOUT)
        .build()
        .expect("the readiness client builds");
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
        metrics_listen_addr: "127.0.0.1:0".parse().unwrap(),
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
            endpoint: Some(env.s3_endpoint.parse().expect("the S3 endpoint is a URL")),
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
    /// `/metrics` is on its own listener, not on `base_url`.
    pub metrics_base_url: String,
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
        let metrics_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_base_url = format!("http://{}", metrics_listener.local_addr().unwrap());
        tokio::spawn(serve_metrics_on(metrics_listener));
        Self {
            metrics_base_url,
            base_url,
            tenant: format!("t-{}", Uuid::new_v4()),
            state,
        }
    }

    pub fn metrics_url(&self, path: &str) -> String {
        format!("{}{path}", self.metrics_base_url)
    }

    /// Root in this tenant: no identity headers, so the ACL does not apply.
    pub fn client(&self) -> Client {
        Client::new(self.base_url.clone(), Auth::open(self.tenant.clone()))
            .expect("the HTTP client builds")
    }

    pub fn client_as(&self, principal: &str, groups: &[&str]) -> Client {
        Client::new(
            self.base_url.clone(),
            Auth::open_as(self.tenant.clone(), principal, groups),
        )
        .expect("the HTTP client builds")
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
        self.client()
            .set_acl(&request)
            .await
            .unwrap_or_else(|error| panic!("set_acl {path}: {error}"));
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
        self.client()
            .create_link(&request)
            .await
            .unwrap_or_else(|error| panic!("link {path} -> {target}: {error}"));
    }

    /// Anchors `path` as root; `snapshots` as in `PutAnchorRequest` (`None` inherits).
    pub async fn anchor(&self, path: &str, snapshots: Option<bool>) {
        let request = PutAnchorRequest {
            path: p(path),
            snapshots,
        };
        self.client()
            .put_anchor(&request)
            .await
            .unwrap_or_else(|error| panic!("anchor {path}: {error}"));
    }
}

pub const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";
pub const READ_WRITE_SCOPES: &str = "fs:read fs:write";

const JWT_ISSUER: &str = "agent-fs-test-issuer";
const JWT_AUDIENCE: &str = "agent-fs-test";
const JWT_TTL_SECS: i64 = 3600;
const JWT_ADMIN_SUBJECT: &str = "setup";

/// Signs tokens that a server spawned with `TestServer::spawn_jwt` accepts.
pub struct JwtIssuer {
    private_pem: String,
}

impl JwtIssuer {
    pub fn token(
        &self,
        tenant: &str,
        subject: &str,
        scope: &str,
        paths: Option<&[&str]>,
    ) -> String {
        self.token_expiring_at(tenant, subject, scope, paths, unix_now() + JWT_TTL_SECS)
    }

    /// A token that expired an hour ago, signed like a valid one.
    pub fn expired_token(&self, tenant: &str, subject: &str, scope: &str) -> String {
        self.token_expiring_at(tenant, subject, scope, None, unix_now() - JWT_TTL_SECS)
    }

    /// An unrestricted admin token, for setting data up in JWT mode.
    pub fn admin_token(&self, tenant: &str) -> String {
        self.token(tenant, JWT_ADMIN_SUBJECT, ADMIN_SCOPES, None)
    }

    fn token_expiring_at(
        &self,
        tenant: &str,
        subject: &str,
        scope: &str,
        paths: Option<&[&str]>,
        expires_at: i64,
    ) -> String {
        mint_token(
            &self.private_pem,
            &TokenRequest {
                issuer: JWT_ISSUER.to_owned(),
                audience: JWT_AUDIENCE.to_owned(),
                tenant: tenant.to_owned(),
                subject: subject.to_owned(),
                groups: Vec::new(),
                scope: scope.to_owned(),
                paths: paths.map(|paths| paths.iter().map(|p| (*p).to_owned()).collect()),
                expires_at,
            },
        )
        .expect("mint token")
    }
}

fn unix_now() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

/// A file removed when dropped, so a panicking test leaves nothing behind.
struct RemovedOnDrop(std::path::PathBuf);

impl Drop for RemovedOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl TestServer {
    /// A server in JWT mode with a fresh signing key, and the issuer whose tokens it accepts.
    pub async fn spawn_jwt() -> (Self, JwtIssuer) {
        let keys = generate_keypair();
        let public_key = RemovedOnDrop(
            std::env::temp_dir().join(format!("agent-fs-test-{}.pem", Uuid::new_v4())),
        );
        std::fs::write(&public_key.0, &keys.public_pem).expect("write public key");
        let server = Self::spawn_with(|config| {
            config.auth = AuthConfig {
                mode: AuthMode::Jwt,
                issuers: vec![IssuerConfig {
                    issuer: JWT_ISSUER.to_owned(),
                    audience: JWT_AUDIENCE.to_owned(),
                    keys: IssuerKeys::PublicKeyFile(public_key.0.clone()),
                }],
                allow_hs256: false,
            };
        })
        .await;
        (
            server,
            JwtIssuer {
                private_pem: keys.private_pem,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{PostgresProfile, parse_profile, postgres_args, profile_setting_names, started};

    #[test]
    fn a_failed_start_is_not_tried_again() {
        let cell = OnceLock::new();
        let attempts = AtomicU32::new(0);
        let failing_start = || {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err::<(), _>("no docker".to_owned())
        };
        for _ in 0..2 {
            let outcome = catch_unwind(AssertUnwindSafe(|| started(&cell, failing_start)));
            let message = *outcome
                .expect_err("a failed start fails the test")
                .downcast::<String>()
                .expect("a formatted panic message");
            assert!(message.contains("no docker"), "{message}");
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1, "started once");
    }

    #[test]
    fn the_production_profile_sets_the_gate_values() {
        let settings = PostgresProfile::Production.settings();
        assert!(
            settings.contains(&("shared_buffers", "1GB")),
            "{settings:?}"
        );
        assert!(settings.contains(&("max_locks_per_transaction", "256")));
        assert!(settings.contains(&("synchronous_commit", "on")));
    }

    #[test]
    fn the_default_profile_changes_nothing() {
        assert!(PostgresProfile::Default.settings().is_empty());
    }

    #[test]
    fn the_default_profile_prints_the_production_setting_names() {
        assert!(profile_setting_names().contains(&"shared_buffers"));
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let text = "# x\n\na = b # trailing\n  # indented\nc=d\n";
        assert_eq!(parse_profile(text), vec![("a", "b"), ("c", "d")]);
    }

    #[test]
    fn the_production_command_has_no_fsync_off() {
        assert_eq!(postgres_args(PostgresProfile::Default), None);
        let args = postgres_args(PostgresProfile::Production).expect("a command");
        assert!(!args.iter().any(|arg| arg.contains("fsync")), "{args:?}");
        assert!(args.contains(&"shared_buffers=1GB".to_owned()), "{args:?}");
    }
}
