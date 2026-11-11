#[allow(dead_code)] // only some test binaries capture logs
pub mod logs;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;
use std::time::{Duration, Instant};

use agent_fs_proto::api::{EditRequest, MoveRequest};
use agent_fs_proto::error::{ApiError, ErrorCode};
use agent_fs_proto::ids::ETag;
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use agent_fs_proto::wire::{PRINCIPAL_HEADER, SCOPE_HEADER, TENANT_HEADER};
use agent_fs_server::blobs::tenant_blob_prefix;
use agent_fs_server::config::Config;
use agent_fs_server::store::ids::TenantId;
use reqwest::Method;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::OnceCell;
use uuid::Uuid;

#[allow(unused_imports)] // each test binary uses a different part of the re-exports
pub use agent_fs_testkit::{ADMIN_SCOPES, JwtIssuer, READ_WRITE_SCOPES, TestServer, env, p};

/// Owner SQL runs one statement or one transaction at a time.
const OWNER_POOL_MAX_CONNECTIONS: u32 = 1;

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
    pub async fn spawn() -> Self {
        Self::spawn_with(|_| {}).await
    }

    pub async fn spawn_with(customize: impl FnOnce(&mut Config)) -> Self {
        Self::from_server(TestServer::spawn_with(customize).await)
    }

    /// A TestApp in JWT mode with a fresh signing key. The open-mode `root()` and `user()`
    /// actors do not authenticate here: set data up through an admin token or the `db_*`
    /// helpers.
    pub async fn spawn_jwt() -> (Self, JwtIssuer) {
        let (server, issuer) = TestServer::spawn_jwt().await;
        (Self::from_server(server), issuer)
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

    /// Root in this test's tenant (open mode, no identity headers).
    pub fn root(&self) -> Actor<'_> {
        Actor {
            app: self,
            principal: None,
            scope: None,
            bearer: None,
        }
    }

    pub fn user(&self, principal: &str) -> Actor<'_> {
        Actor {
            app: self,
            principal: Some(principal.to_owned()),
            scope: None,
            bearer: None,
        }
    }

    /// The caller `token` names (JWT mode, see `spawn_jwt`).
    pub fn with_token(&self, token: &str) -> Actor<'_> {
        Actor {
            app: self,
            principal: None,
            scope: None,
            bearer: Some(token.to_owned()),
        }
    }

    /// A request authenticated with `token` (JWT mode, see `spawn_jwt`).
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

    async fn owner_pool(&self) -> &PgPool {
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

    /// Runs `sql` as the table owner and returns its first column as text, one entry per row.
    /// `$1` is this test's tenant UUID.
    pub async fn owner_texts(&self, sql: &str) -> Vec<String> {
        let tenant = self.tenant_id().await;
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(tenant)
            .fetch_all(self.owner_pool().await)
            .await
            .unwrap()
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

    /// A one-byte file (`x`) that inherits the root's carrier, written directly with its
    /// current version row: no audit row, so the version is not listed.
    pub async fn db_insert_file(&self, path: &str) {
        let tenant = self.tenant_id().await;
        sqlx::query(
            "WITH file AS (
                 INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256,
                                    size_bytes, current_version_id, created_by, modified_by)
                 SELECT $1, $2, 'file', acl_node_id, 'x', sha256('x'::bytea), 1, gen_random_uuid(),
                        't', 't'
                 FROM nodes WHERE tenant_id = $1 AND path = '/'
                 RETURNING id, acl_node_id, current_version_id)
             INSERT INTO versions (tenant_id, id, node_id, change_id, acl_node_id, content_sha256,
                                   size_bytes)
             SELECT $1, current_version_id, id, nextval('changes_id_seq'), acl_node_id,
                    sha256('x'::bytea), 1
             FROM file",
        )
        .bind(tenant)
        .bind(path)
        .execute(self.owner_pool().await)
        .await
        .unwrap();
    }
}

pub struct Actor<'a> {
    app: &'a TestApp,
    principal: Option<String>,
    scope: Option<String>,
    /// A JWT (JWT mode, see `TestApp::spawn_jwt`). It is the whole identity, so no open-mode
    /// header is sent with it.
    bearer: Option<String>,
}

impl Actor<'_> {
    pub fn scope(mut self, scope: &str) -> Self {
        self.scope = Some(scope.to_owned());
        self
    }

    pub fn request(&self, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        let builder = self.app.client.request(method, self.app.url(url_path));
        if let Some(token) = &self.bearer {
            return builder.bearer_auth(token);
        }
        let mut builder = builder.header(TENANT_HEADER, &self.app.tenant);
        if let Some(principal) = &self.principal {
            builder = builder.header(PRINCIPAL_HEADER, principal);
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
const ROUTE_CONSTANTS_SOURCE: &str = include_str!("../../../agent-fs-proto/src/wire.rs");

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

/// Waits until some backend waits on a lock held by `blocker_pid`, the test's own blocking
/// transaction. Unlike a statement-text probe, this cannot see a waiter of another test that
/// runs at the same time (`pg_stat_activity` lists every session of the role).
pub async fn wait_until_blocked_by(app: &TestApp, blocker_pid: i32) {
    let what = format!("a statement blocked by backend {blocker_pid}");
    wait_until(&what, async || {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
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

/// The table that holds object `key` in this test's tenant, if any: `versions`,
/// `object_uploads` or `object_deletes`.
#[allow(dead_code)] // each test binary uses a different part of the helpers
pub async fn object_owner(app: &TestApp, key: &str) -> Option<&'static str> {
    let tenant = app.tenant_id().await;
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT 'versions' FROM versions WHERE tenant_id = $1 AND object_key = $2
         UNION ALL SELECT 'object_uploads' FROM object_uploads WHERE tenant_id = $1 AND object_key = $2
         UNION ALL SELECT 'object_deletes' FROM object_deletes WHERE tenant_id = $1 AND object_key = $2
         LIMIT 1",
    )
    .bind(tenant)
    .bind(key)
    .fetch_optional(app.owner_pool().await)
    .await
    .unwrap();
    ["versions", "object_uploads", "object_deletes"]
        .into_iter()
        .find(|table| owner.as_deref() == Some(*table))
}

/// The ownership rules of versions and objects, checked as the table owner in this test's
/// tenant. Each query names the rows that break its rule.
#[allow(dead_code)] // each test binary uses a different part of the helpers
const REFERENCE_CHECKS: [(&str, &str); 6] = [
    (
        "an object key is in two of versions, object_uploads and object_deletes",
        "SELECT object_key FROM (
             SELECT object_key FROM versions WHERE tenant_id = $1 AND object_key IS NOT NULL
             UNION ALL SELECT object_key FROM object_uploads WHERE tenant_id = $1
             UNION ALL SELECT object_key FROM object_deletes WHERE tenant_id = $1) keys
         GROUP BY object_key HAVING count(*) > 1",
    ),
    (
        "a file's current_version_id names no version row of that file, or one holding text",
        "SELECT n.path FROM nodes n
         LEFT JOIN versions v ON v.tenant_id = n.tenant_id AND v.id = n.current_version_id
         WHERE n.tenant_id = $1 AND n.kind = 'file'
           AND (v.id IS NULL OR v.node_id <> n.id OR v.content IS NOT NULL)",
    ),
    (
        "a version's node does not exist or is not a file (no foreign key guards it)",
        "SELECT v.id::text FROM versions v
         LEFT JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id
         WHERE v.tenant_id = $1 AND (n.id IS NULL OR n.kind <> 'file')",
    ),
    (
        "a version's superseded_at is not NULL exactly when it is its file's current version",
        "SELECT v.id::text FROM versions v
         LEFT JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id
         WHERE v.tenant_id = $1
           AND (v.superseded_at IS NULL) <> (n.current_version_id IS NOT DISTINCT FROM v.id)",
    ),
    (
        "a non-current version holds neither an object nor text",
        "SELECT v.id::text FROM versions v
         LEFT JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id
         WHERE v.tenant_id = $1 AND n.current_version_id IS DISTINCT FROM v.id
           AND v.object_key IS NULL AND v.content IS NULL",
    ),
    (
        "a file's content is NULL but its current version has no object, or the reverse",
        "SELECT n.path FROM nodes n
         JOIN versions v ON v.tenant_id = n.tenant_id AND v.id = n.current_version_id
         WHERE n.tenant_id = $1 AND n.kind = 'file'
           AND (n.content IS NULL) <> (v.object_key IS NOT NULL)",
    ),
];

/// Asserts the ownership invariant (spec "The invariant and its guard"): each object key in
/// at most one owner table, every version belonging to an existing file, every file's current
/// version present, textless and not superseded, every kept version superseded and holding
/// its content, and a file's inline text present exactly when its current version has no
/// object.
#[allow(dead_code)] // each test binary uses a different part of the helpers
pub async fn assert_references_intact(app: &TestApp) {
    for (rule, sql) in REFERENCE_CHECKS {
        let broken = app.owner_texts(sql).await;
        assert!(broken.is_empty(), "{rule}: {broken:?}");
    }
    assert_bucket_matches_owners(app).await;
}

/// Every object in the bucket under this tenant's prefix has an owner row, and every key a
/// version or a pending upload owns has its object. Keys in `object_deletes` may be gone
/// already. Only tests list the bucket: the server never does (spec "Uploads: pending rows,
/// no listing").
#[allow(dead_code)] // each test binary uses a different part of the helpers
async fn assert_bucket_matches_owners(app: &TestApp) {
    let stored = bucket_keys(app).await;
    let queued: BTreeSet<String> = app
        .owner_texts("SELECT object_key FROM object_deletes WHERE tenant_id = $1")
        .await
        .into_iter()
        .collect();
    let held: BTreeSet<String> = app
        .owner_texts(
            "SELECT object_key FROM versions WHERE tenant_id = $1 AND object_key IS NOT NULL
             UNION ALL SELECT object_key FROM object_uploads WHERE tenant_id = $1",
        )
        .await
        .into_iter()
        .collect();
    let unowned: Vec<&String> = stored
        .iter()
        .filter(|key| !held.contains(*key) && !queued.contains(*key))
        .collect();
    assert!(
        unowned.is_empty(),
        "objects without an owner row: {unowned:?}"
    );
    let missing: Vec<&String> = held.difference(&stored).collect();
    assert!(
        missing.is_empty(),
        "owned keys without an object: {missing:?}"
    );
}

/// The keys stored under this test's tenant prefix, listed through a client of its own: the
/// server's `BlobStore` has no listing.
#[allow(dead_code)] // each test binary uses a different part of the helpers
async fn bucket_keys(app: &TestApp) -> BTreeSet<String> {
    use futures::TryStreamExt;
    use object_store::ObjectStore;

    let blobs = &app.state.config.blobs;
    let mut builder = object_store::aws::AmazonS3Builder::from_env()
        .with_bucket_name(&blobs.bucket)
        .with_region(&blobs.region)
        .with_virtual_hosted_style_request(!blobs.force_path_style)
        .with_allow_http(true);
    if let Some(endpoint) = blobs.endpoint_str() {
        builder = builder.with_endpoint(endpoint);
    }
    let bucket = builder.build().expect("a listing client");
    let prefix = tenant_blob_prefix(&blobs.prefix, app.tenant_id().await);
    bucket
        .list(Some(&object_store::path::Path::from(prefix)))
        .map_ok(|object| object.location.to_string())
        .try_collect()
        .await
        .expect("listing the tenant's objects")
}
