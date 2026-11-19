#[allow(dead_code)] // only the it binary lists the bucket
pub mod bucket;
#[allow(dead_code)] // only the it binary ages recorded times
pub mod clock;
#[allow(dead_code)] // only some test binaries capture logs
pub mod logs;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;
use std::time::{Duration, Instant};

use mindmount_proto::api::{EditRequest, MoveRequest};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::TENANT_HEADER;
use mindmount_server::app::AppState;
use mindmount_server::auth::ROOT_PRINCIPAL;
use mindmount_server::config::Config;
use mindmount_server::store::ids::TenantId;
use reqwest::Method;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::OnceCell;
use uuid::Uuid;

#[allow(unused_imports)] // each test binary uses a different part of the re-exports
pub use mindmount_testkit::{
    ADMIN_SCOPES, JwtIssuer, READ_WRITE_SCOPES, TestServer, TokenSpec, env, p,
};

/// Owner SQL runs one statement or one transaction at a time.
pub const OWNER_POOL_MAX_CONNECTIONS: u32 = 1;

pub async fn app_pool() -> PgPool {
    PgPool::connect(&env().app_db_url).await.expect("app pool")
}

/// A `TestServer` plus a plain HTTP client; the server's fields and helpers are reachable
/// through `Deref`.
pub struct TestApp {
    pub server: TestServer,
    pub client: reqwest::Client,
    /// Connected on first use as the table owner, which bypasses row-level security. One per
    /// app, not per process: a connection dies with the test runtime that opened it.
    owner_pool: OnceCell<PgPool>,
}

impl Deref for TestApp {
    type Target = TestServer;

    fn deref(&self) -> &TestServer {
        &self.server
    }
}

impl TestApp {
    /// A server in JWT mode with a fresh signing key: the actors send tokens it signs.
    pub async fn spawn() -> Self {
        Self::spawn_with(|_| {}).await
    }

    pub async fn spawn_with(customize: impl FnOnce(&mut Config)) -> Self {
        Self::from_server(TestServer::spawn_with(customize).await)
    }

    /// A server whose state `customize` changes before it serves (a wrapped blob store).
    pub async fn spawn_with_state(customize: impl FnOnce(&mut AppState)) -> Self {
        Self::from_server(TestServer::spawn_with_state(customize).await)
    }

    /// A second instance on the same database and tenant, as a scaled-out deployment has.
    pub async fn spawn_instance(&self) -> Self {
        Self::from_server(self.server.spawn_instance().await)
    }

    /// A server in open mode, where only `root()` acts (no identity, only the tenant header).
    pub async fn spawn_open() -> Self {
        Self::from_server(TestServer::spawn_open().await)
    }

    pub fn from_server(server: TestServer) -> Self {
        Self {
            server,
            client: reqwest::Client::new(),
            owner_pool: OnceCell::new(),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Root in this test's tenant: `sub: root` with `fs:admin`, so the ACL does not apply. In
    /// open mode, no identity at all, which is root too.
    pub fn root(&self) -> Actor<'_> {
        if !self.is_signed() {
            return self.actor(Credential::Open);
        }
        self.claims(ROOT_PRINCIPAL, ADMIN_SCOPES)
    }

    /// `principal` with `fs:read fs:write`.
    pub fn user(&self, principal: &str) -> Actor<'_> {
        assert!(self.is_signed(), "open mode is root only");
        self.claims(principal, READ_WRITE_SCOPES)
    }

    fn claims(&self, principal: &str, scope: &str) -> Actor<'_> {
        self.actor(Credential::Claims {
            principal: principal.to_owned(),
            scope: scope.to_owned(),
            act: None,
        })
    }

    fn actor(&self, credential: Credential) -> Actor<'_> {
        Actor {
            app: self,
            credential,
        }
    }

    /// The caller `token` names, sent as it is: the token is the whole identity, so `.act()`
    /// and `.scope()` are refused.
    pub fn with_token(&self, token: &str) -> Actor<'_> {
        self.actor(Credential::Token(token.to_owned()))
    }

    /// A request authenticated with `token`.
    pub fn bearer(&self, token: &str, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        self.with_token(token).request(method, url_path)
    }

    pub async fn tenant_id(&self) -> TenantId {
        self.state
            .tenants
            .resolve(&self.state.db, &self.tenant)
            .await
            .unwrap()
    }

    pub async fn owner_pool(&self) -> &PgPool {
        self.owner_pool
            .get_or_init(|| async {
                PgPoolOptions::new()
                    .max_connections(OWNER_POOL_MAX_CONNECTIONS)
                    .connect(&env().admin_db_url)
                    .await
                    .expect("owner pool")
            })
            .await
    }

    /// Runs `sql` as the table owner, which bypasses row-level security. `$1` is this test's
    /// tenant UUID.
    pub async fn owner_sql(&self, sql: &str) {
        let tenant = self.tenant_id().await;
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(tenant)
            .execute(self.owner_pool().await)
            .await
            .unwrap();
    }

    /// Owner SQL without parameters (`ANALYZE`, DDL).
    #[allow(dead_code)] // used by the query_plans and bench binaries
    pub async fn owner_raw(&self, sql: &'static str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(self.owner_pool().await)
            .await
            .unwrap();
    }

    /// Makes `path` an ACL carrier with `entries` and repoints inheriting descendants,
    /// as `PUT /v1/acl` does. Creates a dir anchor if no node exists at `path`.
    ///
    /// This writes the rows directly because tests need carriers the API refuses: under a
    /// file, over an existing file, with a read-only grant and no write.
    pub async fn db_make_carrier(&self, path: &str, entries: &[(&str, &str, bool, bool)]) {
        let tenant = self.tenant_id().await;
        let pool = self.owner_pool().await;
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
        let carrier_id = match existing {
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
        .bind(carrier_id)
        .bind(&lower)
        .bind(&upper)
        .bind(previous_carrier)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
            .bind(tenant)
            .bind(carrier_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        for (principal_type, principal_id, read, write) in entries {
            sqlx::query(
                "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
                 VALUES ($1, $2, $3, $4, $5, $6, 'test')",
            )
            .bind(tenant)
            .bind(carrier_id)
            .bind(principal_type)
            .bind(principal_id)
            .bind(read)
            .bind(write)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    /// A link at `path` to the node at `target`, inheriting the carrier of its nearest
    /// existing ancestor. Written directly, so the target's anchor must already exist.
    pub async fn db_insert_link(&self, path: &str, target: &str, traverse: bool) {
        let tenant = self.tenant_id().await;
        let ancestors: Vec<String> = p(path)
            .ancestors_and_self()
            .iter()
            .map(|ancestor| ancestor.as_str().to_owned())
            .collect();
        let pool = self.owner_pool().await;
        sqlx::query(
            "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
             SELECT $1, $2, 'link', t.id, $3,
                    (SELECT acl_node_id FROM nodes WHERE tenant_id = $1 AND path = ANY($4)
                     ORDER BY length(path) DESC LIMIT 1),
                    't', 't'
             FROM nodes t WHERE t.tenant_id = $1 AND t.path = $5",
        )
        .bind(tenant)
        .bind(path)
        .bind(traverse)
        .bind(&ancestors)
        .bind(target)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A dir anchor that inherits the root's carrier, so that links can target it. Does
    /// nothing when a node already exists at `path`.
    pub async fn db_insert_anchor(&self, path: &str) {
        let tenant = self.tenant_id().await;
        sqlx::query(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
             SELECT $1, $2, 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'
             ON CONFLICT DO NOTHING",
        )
        .bind(tenant)
        .bind(path)
        .execute(self.owner_pool().await)
        .await
        .unwrap();
    }

    /// A one-byte file (`x`) that inherits the root's carrier, written directly: no audit row,
    /// no version history.
    pub async fn db_insert_file(&self, path: &str) {
        let tenant = self.tenant_id().await;
        sqlx::query(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash, size_bytes, created_by, modified_by)
             SELECT $1, $2, 'file', acl_node_id, 'x', sha256('x'::bytea), 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
        )
        .bind(tenant)
        .bind(path)
        .execute(self.owner_pool().await)
        .await
        .unwrap();
    }
}

/// Why `.scope()` and `.act()` refuse an actor whose token is not minted for it.
const NOT_MINTED: &str = "scope and act set a minted token's claims: \
    open mode is root only, and a given token is the whole identity";

/// How an `Actor` authenticates.
enum Credential {
    /// Open mode: no identity, only the tenant header (root).
    Open,
    /// A token given to `with_token`, sent as it is.
    Token(String),
    /// A token minted per request for these claims.
    Claims {
        principal: String,
        scope: String,
        act: Option<String>,
    },
}

/// One caller. Each request carries its `Credential`.
pub struct Actor<'a> {
    app: &'a TestApp,
    credential: Credential,
}

impl Actor<'_> {
    pub fn scope(mut self, scope: &str) -> Self {
        let Credential::Claims { scope: claimed, .. } = &mut self.credential else {
            panic!("{NOT_MINTED}");
        };
        *claimed = scope.to_owned();
        self
    }

    /// Acts through `name`: the token's `act` claim.
    pub fn act(mut self, name: &str) -> Self {
        let Credential::Claims { act, .. } = &mut self.credential else {
            panic!("{NOT_MINTED}");
        };
        *act = Some(name.to_owned());
        self
    }

    pub fn request(&self, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        let builder = self.app.client.request(method, self.app.url(url_path));
        match &self.credential {
            Credential::Open => builder.header(TENANT_HEADER, &self.app.tenant),
            Credential::Token(token) => builder.bearer_auth(token),
            Credential::Claims {
                principal,
                scope,
                act,
            } => builder.bearer_auth(self.app.issuer().token_for(
                &self.app.tenant,
                &TokenSpec {
                    act: act.as_deref(),
                    ..TokenSpec::new(principal, scope)
                },
            )),
        }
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

    /// Writes `body` for a test's arrange step: a refused write fails the test here, with the
    /// server's answer, not later with a confusing status.
    pub async fn seed_text(&self, fs_path: &str, body: &str) -> EntryMeta {
        let response = self.put_text(fs_path, body).await;
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "seeding {fs_path}: {status} {text}");
        serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("seeding {fs_path}: {error}: {text}"))
    }

    pub async fn stat(&self, fs_path: &str) -> reqwest::Response {
        self.request(Method::GET, "/v1/stat")
            .query(&[("path", fs_path)])
            .send()
            .await
            .unwrap()
    }

    pub async fn move_path(&self, request: &MoveRequest) -> reqwest::Response {
        self.request(Method::POST, "/v1/move")
            .json(request)
            .send()
            .await
            .unwrap()
    }

    pub async fn edit(&self, request: &EditRequest) -> reqwest::Response {
        self.request(Method::POST, "/v1/edit")
            .json(request)
            .send()
            .await
            .unwrap()
    }
}

/// The response's `ETag` header.
pub fn etag_of(response: &reqwest::Response) -> ETag {
    ETag::from(response.headers()["etag"].to_str().unwrap())
}

/// Runs a `SELECT count(*)` query in the app's tenant, under row-level security.
pub async fn count(app: &TestApp, sql: &'static str) -> i64 {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

/// Where a file's current content lives, read from its row.
#[derive(Debug)]
pub struct StoredContent {
    /// `content_text`: the content of a text file kept in Postgres.
    pub text: Option<String>,
    /// `content_bytes`: the bytes of a binary file kept in Postgres.
    pub bytes: Option<Vec<u8>>,
    pub in_object_storage: bool,
}

/// The storage columns of the file at `path`, read under row-level security.
pub async fn stored_content(app: &TestApp, path: &str) -> StoredContent {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let (text, bytes, in_object_storage) = sqlx::query_as(
        "SELECT content_text, content_bytes, chunk_ids IS NOT NULL FROM nodes WHERE path = $1",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    StoredContent {
        text,
        bytes,
        in_object_storage,
    }
}

/// Invariant 6: every node's `acl_node_id` is itself (a carrier) or its deepest carrier
/// ancestor.
pub async fn assert_carrier_invariant(app: &TestApp) {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as("SELECT id, path, acl_node_id FROM nodes")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let carriers: HashMap<&str, Uuid> = rows
        .iter()
        .filter(|(id, _, carrier_id)| id == carrier_id)
        .map(|(id, path, _)| (path.as_str(), *id))
        .collect();
    for (id, path, carrier_id) in &rows {
        if id == carrier_id {
            continue;
        }
        let expected = FsPath::parse(path)
            .unwrap()
            .ancestors()
            .iter()
            .rev()
            .find_map(|ancestor| carriers.get(ancestor.as_str()).copied())
            .expect("the root is always a carrier");
        assert_eq!(*carrier_id, expected, "{path} points at the wrong carrier");
    }
}

/// Inserts `count` neighbour tenants in the same hash partition as `$1`, each with a root
/// node. Hash partitions are shared by many tenants, so a tenant under test needs neighbours.
#[allow(dead_code)] // used by the query_plans and bench binaries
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
const ROUTE_CONSTANTS_SOURCE: &str = include_str!("../../../mindmount-proto/src/wire.rs");

/// One `.route(..)` registration: its path and the source of its method handlers.
pub struct RouteBlock {
    pub path: String,
    pub methods_source: &'static str,
}

pub fn route_blocks() -> Vec<RouteBlock> {
    let constant = regex::Regex::new(r#"pub const ([A-Z_]+): &str = "(/[^"]+)";"#).unwrap();
    let paths: BTreeMap<_, _> = constant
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
pub fn routed_operations() -> BTreeSet<String> {
    let method_call = regex::Regex::new(r"(?:^|[\s(.])(get|head|put|post|delete|patch)\(").unwrap();
    let mut operations = BTreeSet::new();
    for route in route_blocks() {
        for method in method_call.captures_iter(route.methods_source) {
            operations.insert(format!("{} {}", method[1].to_uppercase(), route.path));
        }
    }
    operations
}

/// How often `wait_until` asks again, and how long it asks before failing the test.
const WAIT_POLL: Duration = Duration::from_millis(10);
const WAIT_LIMIT: Duration = Duration::from_secs(20);

/// Asks `ready` until it returns `Some`, and fails the test after `WAIT_LIMIT` naming `what`.
pub async fn wait_until<T>(what: &str, mut ready: impl AsyncFnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = ready().await {
            return value;
        }
        assert!(
            started.elapsed() < WAIT_LIMIT,
            "waited {WAIT_LIMIT:?} for {what}"
        );
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// Waits until a server backend (a session of the app role, which this probe uses too) waits
/// on a lock held by `blocker_pid`, the test's own blocking transaction. Unlike a
/// statement-text probe, this cannot see a waiter of another test that runs at the same time
/// (`pg_stat_activity` lists every session), and an owner session queued behind the blocker
/// does not count.
pub async fn wait_until_blocked_by(app: &TestApp, blocker_pid: i32) {
    let what = format!("a statement blocked by backend {blocker_pid}");
    wait_until(&what, async || {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE usename = session_user AND $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(blocker_pid)
        .fetch_one(app.state.db.pool())
        .await
        .unwrap();
        (waiting > 0).then_some(())
    })
    .await;
}

/// Asserts a refusal by its status and the error body's `code`, and returns the body so the
/// caller can check its `path`, `message` or `item_index`. The body is in every failure
/// message. A `HEAD` answer has no body: check only its status.
pub async fn assert_refused(response: reqwest::Response, status: u16, code: ErrorCode) -> ApiError {
    let actual = response.status().as_u16();
    let text = response.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    let error: ApiError = serde_json::from_str(&text)
        .unwrap_or_else(|parse| panic!("not an error body ({parse}): {text}"));
    assert_eq!(error.code, code, "{text}");
    error
}

/// The statements one role ran since its statistics were reset, with their call counts.
#[allow(dead_code)] // only some test binaries count statements
pub async fn statements_of(app: &TestApp, role: u32) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT query, calls FROM pg_stat_statements WHERE userid = $1::oid ORDER BY query",
    )
    .bind(i64::from(role))
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}

/// The statements `role` ran since the last reset, without a transaction's opening and
/// `COMMIT`.
#[allow(dead_code)] // only some test binaries count statements
pub async fn counted_statements(app: &TestApp, role: u32) -> i64 {
    statements_of(app, role)
        .await
        .iter()
        .filter(|(query, _)| !opens_or_commits(query))
        .map(|(_, calls)| calls)
        .sum()
}

/// A part of a transaction's opening statement, or its `COMMIT`: the counting rule leaves
/// them out.
#[allow(dead_code)] // only some test binaries count statements
pub fn opens_or_commits(query: &str) -> bool {
    query.starts_with("BEGIN")
        || query.starts_with("SELECT set_config")
        || query.starts_with("SET LOCAL plan_cache_mode")
        || query == "COMMIT"
}

#[allow(dead_code)] // only some test binaries count statements
pub async fn reset_statements_of(app: &TestApp, role: u32) {
    sqlx::query("SELECT pg_stat_statements_reset($1::oid)")
        .bind(i64::from(role))
        .execute(app.owner_pool().await)
        .await
        .unwrap();
}

/// A login role of its own, so that the statement statistics hold only this test's server's
/// statements. Returns its database URL and its oid.
#[allow(dead_code)] // only some test binaries count statements
pub async fn counting_role() -> (String, u32) {
    let admin = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let role = format!("stat_count_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role} LOGIN IN ROLE mindmount_app"
    )))
    .execute(&admin)
    .await
    .unwrap();
    let oid: i64 = sqlx::query_scalar("SELECT oid::int8 FROM pg_roles WHERE rolname = $1")
        .bind(&role)
        .fetch_one(&admin)
        .await
        .unwrap();
    admin.close().await;
    let mut url = reqwest::Url::parse(&env().app_db_url).unwrap();
    url.set_username(&role).unwrap();
    url.set_password(None).unwrap();
    (url.to_string(), u32::try_from(oid).unwrap())
}

/// A server on its own counting role (`counting_role`) and its oid.
#[allow(dead_code)] // only some test binaries count statements
pub async fn spawn_counting() -> (TestApp, u32) {
    let (database_url, role) = counting_role().await;
    (spawn_counting_on(database_url).await, role)
}

/// A server on `database_url`, the URL of a counting role. It has one connection, so the
/// warm-up requests prepare what the counted ones run.
#[allow(dead_code)] // only some test binaries count statements
pub async fn spawn_counting_on(database_url: String) -> TestApp {
    TestApp::spawn_with(|config| {
        config.database_url = database_url;
        config.limits.database.db_max_connections = 1;
    })
    .await
}

/// Makes `pg_stat_statements` count how often `database_url`'s role plans each statement
/// (`plans`). Off by default for its cost; set for the role before its server connects.
#[allow(dead_code)] // only some test binaries count statements
pub async fn track_planning_of(database_url: &str) {
    let role = reqwest::Url::parse(database_url)
        .unwrap()
        .username()
        .to_owned();
    let admin = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER ROLE {role} SET pg_stat_statements.track_planning = on"
    )))
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;
}

/// The statements one role planned since its statistics were reset, with their plan counts.
#[allow(dead_code)] // only some test binaries count statements
pub async fn plans_of(app: &TestApp, role: u32) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT query, plans FROM pg_stat_statements WHERE userid = $1::oid ORDER BY query",
    )
    .bind(i64::from(role))
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}
