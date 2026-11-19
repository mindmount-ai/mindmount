//! Shared test infrastructure: one Postgres + RustFS (S3) per test process, and in-process
//! mindmount servers on random ports. Used by the server's and the mount's integration tests.

use std::process::Command;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use mindmount_client::{Auth, Client};
use mindmount_proto::api::{
    AclEntry, CreateLinkRequest, HistorySetting, PrincipalType, SetAclRequest,
};
use mindmount_proto::path::FsPath;
use mindmount_server::app::{AppState, build_state, serve_metrics_on, serve_on};
use mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, DatabaseLimits, FeedConfig,
    IssuerConfig, IssuerKeys, JobsConfig, Limits,
};
use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::core::{IntoContainerPort, Mount, WaitFor};
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{
    ContainerAsync, GenericImage, ImageExt, TestcontainersError,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const BUCKET: &str = "mindmount-test";
const APP_ROLE: &str = "mindmount_test";
const APP_ROLE_PASSWORD: &str = "test";
/// RustFS checks signatures, so the server's S3 client and the container share these.
const AWS_TEST_ACCESS_KEY: &str = "mindmounttest";
const AWS_TEST_SECRET_KEY: &str = "mindmounttestsecret";
const AWS_TEST_REGION: &str = "us-east-1";
/// The oldest Postgres mindmount supports, so tests never rely on anything newer.
const POSTGRES_TAG: &str = "17-alpine";
const POSTGRES_PORT: u16 = 5432;
const POSTGRES_ADMIN_CREDENTIAL: &str = "postgres";
const S3_IMAGE: &str = "rustfs/rustfs";
/// Pinned by digest, so a re-pushed tag cannot change the tests.
const S3_TAG: &str =
    "1.0.4@sha256:ed9210d6411d77ffceb70d94b964a3cb7d225983368bc25bebe01e995293dcc2";
const S3_PORT: u16 = 9000;
const S3_DATA_DIR: &str = "/data";
/// The tmpfs is owned by root and RustFS runs as its own user, so the mount is world-writable.
const TMPFS_WRITABLE_BY_ALL: i64 = 0o1777;
/// RustFS answers 503 until its storage is initialised.
const S3_NOT_READY: reqwest::StatusCode = reqwest::StatusCode::SERVICE_UNAVAILABLE;
/// Marks this process's containers, so a later run can remove those left by a killed one.
const OWNER_PID_LABEL: &str = "mindmount-testkit.pid";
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
    remove_orphaned_containers();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async move {
            let (postgres, s3) = tokio::join!(start_postgres(), start_s3());
            // Both are registered before either failure is reported, so the exit hook removes
            // whichever one did start.
            if let Ok(container) = &postgres {
                register_for_removal(container.id());
            }
            if let Ok(container) = &s3 {
                register_for_removal(container.id());
            }
            let postgres = postgres.expect("postgres");
            let s3 = s3.expect("s3 (RustFS)");
            let postgres_port = postgres
                .get_host_port_ipv4(POSTGRES_PORT)
                .await
                .expect("pg port");
            let s3_port = s3.get_host_port_ipv4(S3_PORT).await.expect("s3 port");
            let s3_endpoint = format!("http://127.0.0.1:{s3_port}");
            wait_for_s3(&s3_endpoint).await;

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

/// Removes containers this testkit started in a process that no longer runs. A normal exit
/// runs `remove_containers`, and SIGINT, SIGTERM or SIGQUIT reach the testcontainers watchdog;
/// only a hard kill (`kill -9`, a machine crash) leaves containers behind.
fn remove_orphaned_containers() {
    let Ok(output) = Command::new("docker")
        .args(["ps", "--all", "--filter"])
        .arg(format!("label={OWNER_PID_LABEL}"))
        .args(["--format", "{{.ID}} {{.Label \"mindmount-testkit.pid\"}}"])
        .output()
    else {
        return;
    };
    let listing = String::from_utf8_lossy(&output.stdout);
    let orphans: Vec<&str> = listing
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, pid)| !process_is_running(pid))
        .map(|(id, _)| id)
        .collect();
    if orphans.is_empty() {
        return;
    }
    let _ = Command::new("docker")
        .args(["rm", "--force", "--volumes"])
        .args(&orphans)
        .output();
}

fn process_is_running(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .map_or(true, |output| output.status.success())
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
        std::env::set_var("AWS_ACCESS_KEY_ID", AWS_TEST_ACCESS_KEY);
        std::env::set_var("AWS_SECRET_ACCESS_KEY", AWS_TEST_SECRET_KEY);
        std::env::set_var("AWS_REGION", AWS_TEST_REGION);
    }
}

async fn start_postgres() -> Result<ContainerAsync<Postgres>, TestcontainersError> {
    Postgres::default()
        .with_tag(POSTGRES_TAG)
        // No password check at login: every test server opens its own pool, and the SCRAM
        // key derivation (4096 SHA-256 rounds, in an unoptimised build) per connection was
        // the largest single CPU cost of the server tests. The container is local and
        // short-lived.
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // `with_cmd` replaces the module's `-c fsync=off`, so it is repeated. The statement
        // statistics let a test count the statements one request runs.
        .with_cmd([
            "-c",
            "fsync=off",
            "-c",
            "shared_preload_libraries=pg_stat_statements",
        ])
        .with_label(OWNER_PID_LABEL, std::process::id().to_string())
        .start()
        .await
}

async fn start_s3() -> Result<ContainerAsync<GenericImage>, TestcontainersError> {
    GenericImage::new(S3_IMAGE, S3_TAG)
        .with_exposed_port(S3_PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_entrypoint("sh")
        // RustFS serves every folder under its data directory as a bucket, so the bucket is a
        // folder made before the server starts.
        .with_cmd([
            "-c".to_owned(),
            format!("mkdir -p {S3_DATA_DIR}/{BUCKET} && exec /entrypoint.sh rustfs"),
        ])
        // Objects live in memory: tests never need them after the container goes, and disk
        // writes made RustFS slower per request than an in-memory S3 stand-in.
        .with_mount(Mount::tmpfs_mount(S3_DATA_DIR).with_mode(TMPFS_WRITABLE_BY_ALL))
        .with_env_var("RUSTFS_ACCESS_KEY", AWS_TEST_ACCESS_KEY)
        .with_env_var("RUSTFS_SECRET_KEY", AWS_TEST_SECRET_KEY)
        .with_label(OWNER_PID_LABEL, std::process::id().to_string())
        .start()
        .await
}

async fn migrate_and_create_app_role(admin_db_url: &str) {
    let admin = PgPool::connect(admin_db_url).await.expect("admin pool");
    mindmount_server::db::MIGRATOR
        .run(&admin)
        .await
        .expect("migrations");
    // Test setup, not a migration: deployments do not need the extension.
    sqlx::raw_sql("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .execute(&admin)
        .await
        .expect("pg_stat_statements");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {APP_ROLE} LOGIN PASSWORD '{APP_ROLE_PASSWORD}' IN ROLE mindmount_app"
    )))
    .execute(&admin)
    .await
    .expect("app role");
    let last_slot = FAULT_SLOTS - 1;
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        FAULTS_SQL.replace(LAST_SLOT_MARK, &last_slot.to_string()),
    ))
    .execute(&admin)
    .await
    .expect("fault triggers");
    admin.close().await;
}

/// How many faults can be armed at once in one test database.
pub const FAULT_SLOTS: u32 = 64;
/// Where `FAULTS_SQL` takes the last slot number.
const LAST_SLOT_MARK: &str = "{last_slot}";

/// Test-only fault injection, installed once here, before any test uses the database, so no
/// test runs DDL on a shared table (its lock would queue behind other tests' sessions). A row
/// of `test_faults` arms a fault for one tenant: the trigger on that table raises `sqlstate`
/// on the first `failures` rows written by `op`. The firings are counted by the slot's
/// sequence, which a failed transaction does not roll back. `mindmount-server`'s
/// `tests/it/faults.rs` arms and disarms them; nothing of this is in the server's migrations.
const FAULTS_SQL: &str = "
CREATE TABLE test_faults (
    tenant_id UUID NOT NULL,
    table_name TEXT NOT NULL,
    op TEXT NOT NULL,
    sqlstate TEXT NOT NULL,
    failures BIGINT NOT NULL,
    slot INTEGER NOT NULL UNIQUE,
    PRIMARY KEY (tenant_id, table_name, op)
);
CREATE SEQUENCE test_fault_slots;
DO $$ BEGIN
    FOR slot IN 0..{last_slot} LOOP
        EXECUTE format('CREATE SEQUENCE test_fault_firings_%s', slot);
    END LOOP;
END $$;
CREATE FUNCTION test_fault() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public AS $$
DECLARE
    row_tenant UUID;
    fault test_faults;
BEGIN
    IF TG_OP = 'DELETE' THEN row_tenant := OLD.tenant_id; ELSE row_tenant := NEW.tenant_id; END IF;
    SELECT * INTO fault FROM test_faults
    WHERE tenant_id = row_tenant AND table_name = TG_ARGV[0] AND op = TG_OP;
    IF FOUND AND nextval(format('test_fault_firings_%s', fault.slot)) <= fault.failures THEN
        RAISE EXCEPTION 'raised by test' USING ERRCODE = fault.sqlstate;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER test_fault AFTER INSERT OR UPDATE OR DELETE ON nodes
    FOR EACH ROW EXECUTE FUNCTION test_fault('nodes');
CREATE TRIGGER test_fault AFTER INSERT OR UPDATE OR DELETE ON versions
    FOR EACH ROW EXECUTE FUNCTION test_fault('versions');
";

async fn wait_for_s3(url: &str) {
    let client = reqwest::Client::builder()
        .timeout(S3_READY_REQUEST_TIMEOUT)
        .build()
        .expect("the readiness client builds");
    for _ in 0..S3_READY_ATTEMPTS {
        if client
            .get(url)
            .send()
            .await
            .is_ok_and(|response| response.status() != S3_NOT_READY)
        {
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
            prefix: "mindmount".into(),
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
        feed: FeedConfig::default(),
        shutdown_drain: Duration::ZERO,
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
    /// Starts the server's shutdown, as a signal does.
    pub shutdown: CancellationToken,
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
        Self::start(config, format!("t-{}", Uuid::new_v4())).await
    }

    /// A server whose state `customize` changes before it serves, so a test can wrap a part
    /// of it, such as the blob store.
    pub async fn spawn_with_state(customize: impl FnOnce(&mut AppState)) -> Self {
        let mut state = build_state(test_config()).await.expect("state");
        customize(&mut state);
        Self::serve_state(state, format!("t-{}", Uuid::new_v4())).await
    }

    /// Another instance of this server: its own state, pool and listeners over the same
    /// database and tenant. Not for a server from `spawn_jwt`: its public-key file is gone
    /// once `spawn_jwt` returns.
    pub async fn spawn_instance(&self) -> Self {
        Self::start(Config::clone(&self.state.config), self.tenant.clone()).await
    }

    async fn start(config: Config, tenant: String) -> Self {
        let state = build_state(config).await.expect("state");
        Self::serve_state(state, tenant).await
    }

    async fn serve_state(state: AppState, tenant: String) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let shutdown = CancellationToken::new();
        tokio::spawn(serve_on(listener, state.clone(), shutdown.clone()));
        let metrics_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_base_url = format!("http://{}", metrics_listener.local_addr().unwrap());
        tokio::spawn(serve_metrics_on(metrics_listener));
        Self {
            metrics_base_url,
            base_url,
            tenant,
            state,
            shutdown,
        }
    }

    pub fn shut_down(&self) {
        self.shutdown.cancel();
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

    /// Anchors `path` as root with the given history policy (`None` inherits it, which resets
    /// an anchor that was `on`).
    pub async fn anchor(&self, path: &str, history: Option<HistorySetting>) {
        self.client()
            .put_anchor(&p(path), history, None)
            .await
            .unwrap_or_else(|error| panic!("anchor {path}: {error}"));
    }
}

pub const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";
pub const READ_WRITE_SCOPES: &str = "fs:read fs:write";

const JWT_ISSUER: &str = "mindmount-test-issuer";
const JWT_AUDIENCE: &str = "mindmount-test";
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

    /// A token whose `exp` is `secs` from now, for what a server does when it runs out.
    pub fn token_expiring_in(&self, tenant: &str, subject: &str, scope: &str, secs: i64) -> String {
        self.token_expiring_at(tenant, subject, scope, None, unix_now() + secs)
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
                act: None,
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
            std::env::temp_dir().join(format!("mindmount-test-{}.pem", Uuid::new_v4())),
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

    use super::started;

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
}
