#![allow(dead_code)]

use agent_fs_proto::wire::{GROUPS_HEADER, PRINCIPAL_HEADER, SCOPE_HEADER, TENANT_HEADER};
use sqlx::PgPool;

pub use agent_fs_testkit::{env, test_config};

pub async fn app_pool() -> PgPool {
    PgPool::connect(&env().app_db_url).await.expect("app pool")
}

use agent_fs_proto::api::{AclEntry, CreateLinkRequest, PrincipalType, SetAclRequest};
use agent_fs_proto::path::FsPath;
use agent_fs_server::app::{AppState, build_state, serve_on};
use agent_fs_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use agent_fs_server::config::{AuthConfig, AuthMode, Config, IssuerConfig};
use reqwest::Method;
use uuid::Uuid;

pub struct TestApp {
    pub base_url: String,
    pub client: reqwest::Client,
    pub tenant: String,
    pub state: AppState,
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
            .header(TENANT_HEADER, &self.app.tenant);
        if let Some(principal) = &self.principal {
            builder = builder.header(PRINCIPAL_HEADER, principal);
        }
        if let Some(groups) = &self.groups {
            builder = builder.header(GROUPS_HEADER, groups);
        }
        if let Some(scope) = &self.scope {
            builder = builder.header(SCOPE_HEADER, scope);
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

/// The router cannot list its routes, so they are read from the `api::routes` source, with
/// each `routes::NAME` resolved against the proto's route constants.
const API_ROUTES_SOURCE: &str = include_str!("../../src/api/mod.rs");
const ROUTE_CONSTANTS_SOURCE: &str = include_str!("../../../agent-fs-proto/src/wire.rs");

/// One `.route(..)` registration: its path and the source of its method handlers.
pub struct RouteBlock {
    pub path: String,
    pub methods_source: &'static str,
}

pub fn route_blocks() -> Vec<RouteBlock> {
    let constant = regex::Regex::new(r#"pub const ([A-Z_]+): &str = "(/[^"]+)";"#).unwrap();
    let paths: std::collections::BTreeMap<_, _> = constant
        .captures_iter(ROUTE_CONSTANTS_SOURCE)
        .map(|captures| (captures[1].to_owned(), captures[2].to_owned()))
        .collect();
    let route_start = regex::Regex::new(r"\.route\(\s*routes::([A-Z_]+)").unwrap();
    let starts: Vec<_> = route_start.captures_iter(API_ROUTES_SOURCE).collect();
    starts
        .iter()
        .enumerate()
        .map(|(index, captures)| {
            let end = starts
                .get(index + 1)
                .map_or(API_ROUTES_SOURCE.len(), |next| next.get(0).unwrap().start());
            RouteBlock {
                path: paths[&captures[1]].clone(),
                methods_source: &API_ROUTES_SOURCE[captures.get(0).unwrap().end()..end],
            }
        })
        .collect()
}

/// `METHOD /route` for every method route registered in `api::routes`.
pub fn routed_operations() -> std::collections::BTreeSet<String> {
    let method_call = regex::Regex::new(r"(?:^|[\s(.])(get|head|put|post|delete|patch)\(").unwrap();
    let mut operations = std::collections::BTreeSet::new();
    for route in route_blocks() {
        for method in method_call.captures_iter(route.methods_source) {
            operations.insert(format!("{} {}", method[1].to_uppercase(), route.path));
        }
    }
    operations
}
