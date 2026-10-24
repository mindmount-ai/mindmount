#![allow(dead_code)]

use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{GenericImage, ImageExt};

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

pub async fn app_pool() -> PgPool {
    PgPool::connect(&env().app_db_url).await.expect("app pool")
}

use agent_fs_proto::api::{AclEntry, CreateLinkRequest, PrincipalType, SetAclRequest};
use agent_fs_proto::path::FsPath;
use agent_fs_server::app::{AppState, build_state, serve_on};
use agent_fs_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use agent_fs_server::config::{
    AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, IssuerConfig, JobsConfig, Limits,
};
use reqwest::Method;
use uuid::Uuid;

/// Test binaries run many apps at once against one Postgres (`max_connections` 100), so each
/// app gets a small pool.
const TEST_DB_MAX_CONNECTIONS: u32 = 8;

pub struct TestApp {
    pub base_url: String,
    pub client: reqwest::Client,
    pub tenant: String,
    pub state: AppState,
}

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
            db_max_connections: TEST_DB_MAX_CONNECTIONS,
            ..Limits::default()
        },
        jobs: JobsConfig {
            enabled: false,
            ..JobsConfig::default()
        },
    }
}

impl TestApp {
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
            client: reqwest::Client::new(),
            tenant: format!("t-{}", Uuid::new_v4()),
            state,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Root in this test's tenant (open mode, no identity headers).
    pub fn root(&self) -> Actor<'_> {
        Actor {
            app: self,
            principal: None,
            groups: None,
            scope: None,
        }
    }

    pub fn user(&self, principal: &str) -> Actor<'_> {
        Actor {
            app: self,
            principal: Some(principal.to_owned()),
            groups: None,
            scope: None,
        }
    }

    pub async fn tenant_uuid(&self) -> Uuid {
        self.state
            .tenants
            .resolve(&self.state.db, &self.tenant)
            .await
            .unwrap()
    }

    /// Runs `sql` as the table owner, which bypasses row-level security. `$1` is this test's
    /// tenant UUID.
    pub async fn owner_sql(&self, sql: &str) {
        let tenant = self.tenant_uuid().await;
        let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    /// Owner SQL without parameters (`ANALYZE`, DDL).
    pub async fn owner_raw(&self, sql: &'static str) {
        let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    /// Makes `path` an ACL carrier with `entries` and repoints inheriting descendants,
    /// as Plan 2's `PUT /v1/acl` does. Creates a dir anchor if no node exists at `path`.
    pub async fn make_carrier(&self, path: &str, entries: &[(&str, &str, bool, bool)]) {
        let tenant = self.tenant_uuid().await;
        let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
        let fs_path = FsPath::parse(path).unwrap();
        let (lower, upper) = fs_path.descendant_bounds();
        let ancestors: Vec<String> = fs_path
            .ancestors_and_self()
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();
        let mut tx = pool.begin().await.unwrap();
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM nodes WHERE tenant_id = $1 AND path = $2")
                .bind(tenant)
                .bind(path)
                .fetch_optional(&mut *tx)
                .await
                .unwrap();
        let previous_carrier: Uuid = sqlx::query_scalar(
            "SELECT acl_node_id FROM nodes WHERE tenant_id = $1 AND path = ANY($2)
             ORDER BY length(path) DESC LIMIT 1",
        )
        .bind(tenant)
        .bind(&ancestors)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let carrier = match existing {
            Some(id) => {
                sqlx::query("UPDATE nodes SET acl_node_id = id WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant)
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                id
            }
            None => {
                let id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
                     VALUES ($1, $2, $3, 'dir', $2, 'test', 'test')",
                )
                .bind(tenant)
                .bind(id)
                .bind(path)
                .execute(&mut *tx)
                .await
                .unwrap();
                id
            }
        };
        sqlx::query(
            "UPDATE nodes SET acl_node_id = $2
             WHERE tenant_id = $1 AND path > $3 AND path < $4 AND acl_node_id = $5",
        )
        .bind(tenant)
        .bind(carrier)
        .bind(&lower)
        .bind(&upper)
        .bind(previous_carrier)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
            .bind(tenant)
            .bind(carrier)
            .execute(&mut *tx)
            .await
            .unwrap();
        for (principal_type, principal_id, read, write) in entries {
            sqlx::query(
                "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
                 VALUES ($1, $2, $3, $4, $5, $6, 'test')",
            )
            .bind(tenant)
            .bind(carrier)
            .bind(principal_type)
            .bind(principal_id)
            .bind(read)
            .bind(write)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        pool.close().await;
    }
}

impl TestApp {
    /// A link at `path` to the node at `target`, inheriting the carrier of its nearest
    /// existing ancestor.
    pub async fn add_link(&self, path: &str, target: &str, traverse: bool) {
        let ancestors: Vec<String> = FsPath::parse(path)
            .unwrap()
            .ancestors_and_self()
            .iter()
            .map(|p| format!("'{}'", p.as_str()))
            .collect();
        self.owner_sql(&format!(
            "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
             SELECT $1, '{path}', 'link', t.id, {traverse},
                    (SELECT acl_node_id FROM nodes WHERE tenant_id = $1 AND path = ANY(ARRAY[{ancestors}])
                     ORDER BY length(path) DESC LIMIT 1),
                    't', 't'
             FROM nodes t WHERE t.tenant_id = $1 AND t.path = '{target}'",
            ancestors = ancestors.join(", ")
        ))
        .await;
    }
}

const JWT_ISSUER: &str = "agent-fs-test-issuer";
const JWT_AUDIENCE: &str = "agent-fs-test";
const JWT_TTL_SECS: i64 = 3600;

/// Signs tokens that a TestApp spawned with `spawn_jwt` accepts.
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
                expires_at: chrono::Utc::now().timestamp() + JWT_TTL_SECS,
            },
        )
        .expect("mint token")
    }
}

impl TestApp {
    /// A TestApp in JWT mode with a fresh signing key. Set up data with `owner_sql` and
    /// `make_carrier`; the open-mode `Actor` helpers do not authenticate here.
    pub async fn spawn_jwt() -> (Self, JwtIssuer) {
        let keys = generate_keypair();
        let public_key_file =
            std::env::temp_dir().join(format!("agent-fs-test-{}.pem", Uuid::new_v4()));
        std::fs::write(&public_key_file, &keys.public_pem).expect("write public key");
        let app = Self::spawn_with(|config| {
            config.auth = AuthConfig {
                mode: AuthMode::Jwt,
                issuers: vec![IssuerConfig {
                    issuer: JWT_ISSUER.to_owned(),
                    audience: JWT_AUDIENCE.to_owned(),
                    jwks_url: None,
                    public_key_file: Some(public_key_file.clone()),
                    hs256_secret_env: None,
                }],
                allow_hs256: false,
            };
        })
        .await;
        let _ = std::fs::remove_file(&public_key_file);
        (
            app,
            JwtIssuer {
                private_pem: keys.private_pem,
            },
        )
    }
}

pub struct Actor<'a> {
    app: &'a TestApp,
    principal: Option<String>,
    groups: Option<String>,
    scope: Option<String>,
}

impl Actor<'_> {
    pub fn groups(mut self, groups: &str) -> Self {
        self.groups = Some(groups.to_owned());
        self
    }

    pub fn scope(mut self, scope: &str) -> Self {
        self.scope = Some(scope.to_owned());
        self
    }

    pub fn request(&self, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        let mut builder = self
            .app
            .client
            .request(method, self.app.url(url_path))
            .header("x-agent-fs-tenant", &self.app.tenant);
        if let Some(principal) = &self.principal {
            builder = builder.header("x-agent-fs-principal", principal);
        }
        if let Some(groups) = &self.groups {
            builder = builder.header("x-agent-fs-groups", groups);
        }
        if let Some(scope) = &self.scope {
            builder = builder.header("x-agent-fs-scope", scope);
        }
        builder
    }

    pub fn file_url(fs_path: &str) -> String {
        format!(
            "/v1/files/{}",
            FsPath::parse(fs_path).unwrap().to_url_tail()
        )
    }

    pub async fn put_text(&self, fs_path: &str, body: &str) -> reqwest::Response {
        self.request(Method::PUT, &Self::file_url(fs_path))
            .header("content-type", "text/markdown")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    pub async fn get_file(&self, fs_path: &str) -> reqwest::Response {
        self.request(Method::GET, &Self::file_url(fs_path))
            .send()
            .await
            .unwrap()
    }

    pub async fn delete_file(&self, fs_path: &str) -> reqwest::Response {
        self.request(Method::DELETE, &Self::file_url(fs_path))
            .send()
            .await
            .unwrap()
    }
}

/// The response's `ETag` header.
pub fn etag_of(response: &reqwest::Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_owned()
}

/// Runs a `SELECT count(*)` query in the app's tenant, under row-level security.
pub async fn count(app: &TestApp, sql: &'static str) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

/// Invariant 6: every node's `acl_node_id` is itself (a carrier) or its deepest carrier
/// ancestor.
pub async fn assert_carrier_invariant(app: &TestApp) {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as("SELECT id, path, acl_node_id FROM nodes")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let carriers: std::collections::HashMap<&str, Uuid> = rows
        .iter()
        .filter(|(id, _, carrier)| id == carrier)
        .map(|(id, path, _)| (path.as_str(), *id))
        .collect();
    for (id, path, carrier) in &rows {
        if id == carrier {
            continue;
        }
        let expected = FsPath::parse(path)
            .unwrap()
            .ancestors()
            .iter()
            .rev()
            .find_map(|ancestor| carriers.get(ancestor.as_str()).copied())
            .expect("the root is always a carrier");
        assert_eq!(*carrier, expected, "{path} points at the wrong carrier");
    }
}

/// A dir anchor under the root that inherits the root's carrier, so that links can target it.
pub async fn add_anchor(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '{path}', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

pub const ADMIN_SCOPES: &str = "fs:read fs:write fs:admin";

impl TestApp {
    /// A request authenticated with `token` (JWT mode, see `spawn_jwt`).
    pub fn bearer(&self, token: &str, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.url(url_path))
            .bearer_auth(token)
    }
}

pub fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

/// Creates a link through `POST /v1/links` as root, which also materializes the target's
/// anchor.
pub async fn link(app: &TestApp, path: &str, target: &str, traverse: bool) {
    let body = CreateLinkRequest {
        path: p(path),
        target: p(target),
        traverse,
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/links")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
}

/// Makes `path` readable and writable by `user` only.
pub async fn restrict(app: &TestApp, path: &str, user: &str) {
    let body = SetAclRequest {
        path: p(path),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: user.into(),
            can_read: true,
            can_write: true,
        }],
    };
    let response = app
        .root()
        .request(Method::PUT, "/v1/acl")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

/// Inserts `count` neighbour tenants in the same hash partition as `$1`, each with a root
/// node. Hash partitions are shared by many tenants, so a tenant under test needs neighbours.
pub fn neighbour_roots_sql(count: i64) -> String {
    format!(
        "WITH remainder AS (
             SELECT r FROM generate_series(0, 31) r
             WHERE satisfies_hash_partition('nodes'::regclass, 32, r, $1::uuid)),
         neighbour AS (
             SELECT c.u
             FROM (SELECT gen_random_uuid() AS u FROM generate_series(1, 10000)) c, remainder
             WHERE satisfies_hash_partition('nodes'::regclass, 32, remainder.r, c.u)
             LIMIT {count})
         INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         SELECT u, u, '/', 'dir', u, 's', 's' FROM neighbour"
    )
}
