//! Tenant isolation: a token for one tenant reaches nothing of another tenant through any
//! endpoint. The suite records every operation it probes and fails when a route registered in
//! `api::routes` has no probe.

use crate::common;
use crate::feed::connection::{FeedClient, Who, database_snapshot, is_confirmed, is_lines, xmax};

use mindmount_proto::wire::TENANT_HEADER;
use std::cell::RefCell;
use std::collections::BTreeSet;

use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, p, routed_operations};
use mindmount_proto::api::{
    AclEntry, AclResponse, AnchorsResponse, BatchResponse, ChangesResponse, CreateLinkRequest,
    DeleteFolderRequest, EditRequest, GlobRequest, GlobResponse, GrepLine, GrepOutput, GrepRequest,
    HistorySetting, LookupRequest, LookupResponse, MoveRequest, PrincipalType, PurgeResponse,
    PutAnchorRequest, ReadBatchLine, ReadBatchRequest, ReadableIdsResponse, SetAclRequest,
    SetMetadataRequest, TenantSettings, TreeResponse, VersionsResponse,
};
use mindmount_proto::delta::{DELTA_MAGIC, END};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::feed::ServerMessage;
use mindmount_proto::ids::CarrierId;
use mindmount_proto::types::{EntryMeta, ListResponse};
use mindmount_proto::wire::routes;
use mindmount_server::ingest::content_hash_of;
use reqwest::{Method, RequestBuilder, Response};
use uuid::Uuid;

const SUBJECT: &str = "agent";
const READER_SCOPE: &str = "fs:read";
const SECRET_PATH: &str = "/kept/secret.md";
const SECRET_TEXT: &str = "tenant A data";
const BLOB_PATH: &str = "/kept/big.bin";
const BLOB_SIZE: usize = 300_000;
const A_BLOB_FILL: u8 = 7;
const B_BLOB_FILL: u8 = 9;
const KEYED_PATH: &str = "/kept/keyed.md";
const EXTERNAL_KEY: &str = "src:shared";
const LINK_PATH: &str = "/me/kept";
const NEVER_EXISTED: &str = "/never-existed";
const SETTINGS_A: TenantSettings = TenantSettings {
    inline_max_bytes: Some(4096),
};

/// Requests as one tenant's token, remembering which routed operations were exercised.
struct Probe<'a> {
    app: &'a TestApp,
    token: String,
    covered: RefCell<BTreeSet<String>>,
}

impl Probe<'_> {
    fn request(&self, method: Method, route: &str, url_path: &str) -> RequestBuilder {
        self.covered
            .borrow_mut()
            .insert(format!("{method} {route}"));
        self.app.bearer(&self.token, method, url_path)
    }

    fn file(&self, method: Method, fs_path: &str) -> RequestBuilder {
        self.request(method, "/v1/files/{*path}", &Actor::file_url(fs_path))
    }
}

/// A batch of one put of `content` at `path` that holds `EXTERNAL_KEY`.
fn keyed_put(path: &str, content: &str) -> reqwest::multipart::Form {
    let items = serde_json::json!({"items": [
        {"op": "put", "path": path, "body": "b", "external_key": EXTERNAL_KEY}
    ]});
    let body = reqwest::multipart::Part::bytes(content.as_bytes().to_vec())
        .mime_str("application/octet-stream")
        .unwrap();
    reqwest::multipart::Form::new()
        .text("items", items.to_string())
        .part("b", body)
}

async fn sent(request: RequestBuilder) -> Response {
    request.send().await.unwrap()
}

async fn status_of(request: RequestBuilder) -> u16 {
    request.send().await.unwrap().status().as_u16()
}

async fn json_of<T: serde::de::DeserializeOwned>(request: RequestBuilder) -> T {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200, "{:?}", response.url().path());
    response.json().await.unwrap()
}

async fn ndjson_of<T: serde::de::DeserializeOwned>(response: Response) -> Vec<T> {
    assert_eq!(response.status(), 200);
    response
        .text()
        .await
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// What tenant A holds, captured to prove that nothing of it changed afterwards.
struct TenantAState {
    secret: EntryMeta,
    keyed: EntryMeta,
    blob: EntryMeta,
    carrier_ids: Vec<CarrierId>,
    change_count: usize,
}

async fn seed_tenant_a(a: &Probe<'_>) -> TenantAState {
    let anchor = PutAnchorRequest {
        path: p("/kept"),
        history: Some(HistorySetting::On),
        window_days: Some(30),
    };
    let status = status_of(
        a.request(Method::PUT, "/v1/anchors", "/v1/anchors")
            .json(&anchor),
    )
    .await;
    assert_eq!(status, 200);
    let secret: EntryMeta = a
        .file(Method::PUT, SECRET_PATH)
        .header("content-type", "text/markdown")
        .body(SECRET_TEXT)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let blob: EntryMeta = a
        .file(Method::PUT, BLOB_PATH)
        .body(vec![A_BLOB_FILL; BLOB_SIZE])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let written: BatchResponse = json_of(
        a.request(Method::POST, "/v1/batch", "/v1/batch")
            .multipart(keyed_put(KEYED_PATH, "keyed")),
    )
    .await;
    let link = CreateLinkRequest {
        path: p(LINK_PATH),
        target: p("/kept"),
        traverse: true,
    };
    let status = status_of(
        a.request(Method::POST, "/v1/links", "/v1/links")
            .json(&link),
    )
    .await;
    assert_eq!(status, 201);
    let acl = SetAclRequest {
        path: p("/kept"),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: SUBJECT.into(),
            can_read: true,
            can_write: true,
        }],
    };
    let acl: AclResponse = json_of(a.request(Method::PUT, "/v1/acl", "/v1/acl").json(&acl)).await;
    let _: TenantSettings = json_of(
        a.request(Method::PUT, "/v1/tenant/settings", "/v1/tenant/settings")
            .json(&SETTINGS_A),
    )
    .await;
    let root_acl: AclResponse = json_of(
        a.request(Method::GET, "/v1/acl", "/v1/acl")
            .query(&[("path", "/")]),
    )
    .await;
    let changes = changes_of(a).await;
    TenantAState {
        secret,
        keyed: written.items[0]
            .entry
            .clone()
            .expect("the keyed put's entry"),
        blob,
        carrier_ids: vec![acl.carrier_id, root_acl.carrier_id],
        change_count: changes.changes.len(),
    }
}

fn versions_of(probe: &Probe<'_>, query: &[(&str, String)]) -> RequestBuilder {
    probe
        .request(Method::GET, "/v1/versions", "/v1/versions")
        .query(query)
}

fn secret_node_query(a: &TenantAState) -> [(&'static str, String); 1] {
    [("node_id", a.secret.node_id.unwrap().to_string())]
}

async fn changes_of(probe: &Probe<'_>) -> ChangesResponse {
    json_of(
        probe
            .request(Method::GET, "/v1/changes", "/v1/changes")
            .query(&[("path", "/"), ("recursive", "true"), ("limit", "1000")]),
    )
    .await
}

/// Every read and every write aimed at tenant A's nodes, ids and keys, as tenant B. B's tenant
/// is empty, so each one must answer as if A's data did not exist.
async fn probe_reads_and_mutations(b: &Probe<'_>, a: &TenantAState) {
    for path in [SECRET_PATH, "/me/kept/secret.md"] {
        // GET {path}
        common::assert_refused(
            sent(b.file(Method::GET, path)).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
        assert_eq!(
            status_of(b.file(Method::HEAD, path)).await,
            404,
            "HEAD {path}"
        );
        // GET {path} with If-Match
        common::assert_refused(
            sent(b.file(Method::GET, path).header("if-match", "*")).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
    }
    let presigned = b.request(
        Method::GET,
        "/v1/files/{*path}",
        &format!("{}?redirect=presigned", Actor::file_url(BLOB_PATH)),
    );
    let presigned = presigned.send().await.unwrap();
    assert!(presigned.headers().get("location").is_none());
    // no presigned URL for A's blob
    common::assert_refused(presigned, 404, ErrorCode::NotFound).await;
    common::assert_refused(
        sent(b.file(Method::DELETE, SECRET_PATH)).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let delta = [&DELTA_MAGIC[..], &[END]].concat();
    let patch = b
        .file(Method::PATCH, SECRET_PATH)
        .header("if-match", a.secret.etag.as_ref().unwrap().as_str())
        .body(delta);
    // a delta against A's file
    common::assert_refused(sent(patch).await, 404, ErrorCode::NotFound).await;

    let stat = b
        .request(Method::GET, "/v1/stat", "/v1/stat")
        .query(&[("path", SECRET_PATH)]);
    common::assert_refused(sent(stat).await, 404, ErrorCode::NotFound).await;
    let root: ListResponse = json_of(
        b.request(Method::GET, "/v1/list", "/v1/list")
            .query(&[("path", "/")]),
    )
    .await;
    assert!(root.entries.is_empty(), "{:?}", root.entries);
    let kept = b
        .request(Method::GET, "/v1/list", "/v1/list")
        .query(&[("path", "/kept")]);
    common::assert_refused(sent(kept).await, 404, ErrorCode::NotFound).await;
    let tree: TreeResponse = json_of(
        b.request(Method::GET, "/v1/tree", "/v1/tree")
            .query(&[("path", "/")]),
    )
    .await;
    assert!(tree.entries.is_empty(), "{:?}", tree.entries);

    let glob = GlobRequest {
        path: p("/"),
        pattern: "**/*".into(),
        limit: None,
    };
    let globbed: GlobResponse =
        json_of(b.request(Method::POST, "/v1/glob", "/v1/glob").json(&glob)).await;
    assert!(globbed.paths.is_empty(), "{:?}", globbed.paths);
    let grep = GrepRequest {
        path: p("/"),
        pattern: "tenant".into(),
        fixed: true,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::default(),
        context_lines: 0,
        limit: None,
    };
    let lines: Vec<GrepLine> = ndjson_of(
        b.request(Method::POST, "/v1/grep", "/v1/grep")
            .json(&grep)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        matches!(
            lines.as_slice(),
            [GrepLine::Summary {
                files_scanned: 0,
                ..
            }]
        ),
        "{lines:?}"
    );

    let by_paths = ReadBatchRequest {
        paths: Some(vec![p(SECRET_PATH), p("/me/kept/secret.md")]),
        prefix: None,
        max_bytes: None,
        cursor: None,
        inline_max_bytes: None,
        include_links_and_anchors: false,
    };
    let lines: Vec<ReadBatchLine> = ndjson_of(
        b.request(Method::POST, "/v1/read-batch", "/v1/read-batch")
            .json(&by_paths)
            .send()
            .await
            .unwrap(),
    )
    .await;
    for line in &lines {
        if let ReadBatchLine::Item(item) = line {
            assert!(item.content.is_none() && item.meta.is_none(), "{item:?}");
        }
    }
    let by_prefix = ReadBatchRequest {
        paths: None,
        prefix: Some(p("/kept")),
        max_bytes: None,
        cursor: None,
        inline_max_bytes: None,
        include_links_and_anchors: false,
    };
    let lines: Vec<ReadBatchLine> = ndjson_of(
        b.request(Method::POST, "/v1/read-batch", "/v1/read-batch")
            .json(&by_prefix)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        matches!(lines.as_slice(), [ReadBatchLine::Summary(_)]),
        "{lines:?}"
    );
    let subtree = ReadBatchRequest {
        paths: None,
        prefix: Some(p("/kept")),
        max_bytes: None,
        cursor: Some("/kept/a".into()),
        inline_max_bytes: Some(0),
        include_links_and_anchors: true,
    };
    let lines: Vec<ReadBatchLine> = ndjson_of(
        b.request(Method::POST, "/v1/read-batch", "/v1/read-batch")
            .json(&subtree)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(
        lines
            .iter()
            .all(|line| matches!(line, ReadBatchLine::Summary(_))),
        "{lines:?}"
    );

    let lookup = LookupRequest {
        node_ids: Some(vec![
            a.secret.node_id.unwrap(),
            a.keyed.node_id.unwrap(),
            a.blob.node_id.unwrap(),
        ]),
        external_keys: Some(vec![EXTERNAL_KEY.into()]),
    };
    let found: LookupResponse = json_of(
        b.request(Method::POST, "/v1/lookup", "/v1/lookup")
            .json(&lookup),
    )
    .await;
    assert!(found.entries.is_empty(), "{:?}", found.entries);

    let changes = changes_of(b).await;
    assert!(changes.changes.is_empty(), "{:?}", changes.changes);

    // GET /v1/versions, by A's path and by A's node id
    common::assert_refused(
        sent(versions_of(b, &[("path", SECRET_PATH.to_owned())])).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        sent(versions_of(b, &secret_node_query(a))).await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    // POST /v1/restore of A's path, at any moment
    let restore = serde_json::json!({"path": SECRET_PATH, "at": i64::MAX.to_string()});
    common::assert_refused(
        sent(
            b.request(Method::POST, "/v1/restore", "/v1/restore")
                .json(&restore),
        )
        .await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    let edit = EditRequest {
        path: p(SECRET_PATH),
        old: "tenant".into(),
        new: "stolen".into(),
        replace_all: false,
        if_version: None,
    };
    common::assert_refused(
        sent(b.request(Method::POST, "/v1/edit", "/v1/edit").json(&edit)).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let metadata = SetMetadataRequest {
        path: p(SECRET_PATH),
        metadata: serde_json::json!({"stolen": true}),
        if_version: None,
    };
    let patched = b
        .request(Method::PATCH, "/v1/metadata", "/v1/metadata")
        .json(&metadata);
    common::assert_refused(sent(patched).await, 404, ErrorCode::NotFound).await;
    let moved = MoveRequest {
        from: p("/kept"),
        to: p("/taken"),
        overwrite: false,
        target_if_match: None,
    };
    common::assert_refused(
        sent(b.request(Method::POST, "/v1/move", "/v1/move").json(&moved)).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let conditional = MoveRequest {
        from: p("/kept/secret.md"),
        to: p(SECRET_PATH),
        overwrite: true,
        target_if_match: Some(
            a.secret
                .etag
                .clone()
                .expect("the seeded secret has an ETag"),
        ),
    };
    // a conditional replace of A's file
    common::assert_refused(
        sent(
            b.request(Method::POST, "/v1/move", "/v1/move")
                .json(&conditional),
        )
        .await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    let folder = DeleteFolderRequest { path: p("/kept") };
    let deleted = b
        .request(Method::POST, "/v1/delete-folder", "/v1/delete-folder")
        .json(&folder);
    common::assert_refused(sent(deleted).await, 404, ErrorCode::NotFound).await;

    let cross_link = CreateLinkRequest {
        path: p("/into-a"),
        target: p("/kept"),
        traverse: true,
    };
    let linked = b
        .request(Method::POST, "/v1/links", "/v1/links")
        .json(&cross_link);
    // a link target never resolves in another tenant
    common::assert_refused(sent(linked).await, 404, ErrorCode::NotFound).await;
    let unlinked = b
        .request(Method::DELETE, "/v1/links", "/v1/links")
        .query(&[("path", LINK_PATH)]);
    common::assert_refused(sent(unlinked).await, 404, ErrorCode::NotFound).await;
    for route in ["/v1/anchors", "/v1/acl"] {
        let removed = |path: &str| {
            b.request(Method::DELETE, route, route)
                .query(&[("path", path)])
        };
        let kept =
            common::assert_refused(sent(removed("/kept")).await, 400, ErrorCode::InvalidRequest)
                .await;
        let never = common::assert_refused(
            sent(removed(NEVER_EXISTED)).await,
            400,
            ErrorCode::InvalidRequest,
        )
        .await;
        assert_eq!(
            kept.message, never.message,
            "DELETE {route} answers as for a path B never had"
        );
    }

    let acl: AclResponse = json_of(
        b.request(Method::GET, "/v1/acl", "/v1/acl")
            .query(&[("path", "/kept")]),
    )
    .await;
    assert!(!a.carrier_ids.contains(&acl.carrier_id), "{acl:?}");
    assert_eq!(acl.carrier_path, p("/"));

    let anchors: AnchorsResponse = json_of(
        b.request(Method::GET, "/v1/anchors", "/v1/anchors")
            .query(&[("path", "/")]),
    )
    .await;
    let paths: Vec<&str> = anchors.anchors.iter().map(|a| a.path.as_str()).collect();
    assert_eq!(paths, ["/"], "B lists only its own root, never A's /kept");

    let purged: PurgeResponse = json_of(
        b.request(Method::POST, "/v1/history/purge", "/v1/history/purge")
            .json(&serde_json::json!({"path": "/"})),
    )
    .await;
    assert_eq!(
        purged,
        PurgeResponse::default(),
        "B's purge of its own root removes none of A's versions"
    );

    let settings: TenantSettings =
        json_of(b.request(Method::GET, "/v1/tenant/settings", "/v1/tenant/settings")).await;
    assert_eq!(settings, TenantSettings::default());
    let items = serde_json::json!({"items": [{"op": "delete", "path": SECRET_PATH}]});
    let form = reqwest::multipart::Form::new().text("items", items.to_string());
    let answer: BatchResponse = json_of(
        b.request(Method::POST, "/v1/batch", "/v1/batch")
            .multipart(form),
    )
    .await;
    assert_eq!(answer.items[0].status, 404, "B cannot delete A's file");
}

/// Tenant B writes at the same paths and keys as A. Each write lands in B's tenant; an
/// external key A holds does not conflict.
async fn write_same_names_in_b(b: &Probe<'_>) {
    let put = b
        .file(Method::PUT, SECRET_PATH)
        .header("content-type", "text/markdown")
        .body("tenant B data");
    assert_eq!(status_of(put).await, 201);
    let anchor = PutAnchorRequest {
        path: p("/kept"),
        history: None,
        window_days: None,
    };
    assert_eq!(
        status_of(
            b.request(Method::PUT, "/v1/anchors", "/v1/anchors")
                .json(&anchor)
        )
        .await,
        200
    );
    let written: BatchResponse = json_of(
        b.request(Method::POST, "/v1/batch", "/v1/batch")
            .multipart(keyed_put("/elsewhere.md", "b")),
    )
    .await;
    assert_eq!(written.items[0].status, 201, "the key is free in tenant B");
    let acl = SetAclRequest {
        path: p("/kept"),
        entries: vec![],
    };
    assert_eq!(
        status_of(b.request(Method::PUT, "/v1/acl", "/v1/acl").json(&acl)).await,
        200
    );
    let settings = TenantSettings {
        inline_max_bytes: Some(2048),
    };
    let put_settings = b
        .request(Method::PUT, "/v1/tenant/settings", "/v1/tenant/settings")
        .json(&settings);
    assert_eq!(status_of(put_settings).await, 200);
}

/// Nothing tenant A holds changed: content, keys, links, ACL, settings and history.
async fn assert_tenant_a_intact(a: &Probe<'_>, before: &TenantAState) {
    let text = a
        .file(Method::GET, SECRET_PATH)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(text, SECRET_TEXT);
    let through_link = a
        .file(Method::GET, "/me/kept/secret.md")
        .send()
        .await
        .unwrap();
    assert_eq!(through_link.status(), 200);
    let lookup = LookupRequest {
        node_ids: None,
        external_keys: Some(vec![EXTERNAL_KEY.into()]),
    };
    let found: LookupResponse = json_of(
        a.request(Method::POST, "/v1/lookup", "/v1/lookup")
            .json(&lookup),
    )
    .await;
    assert_eq!(found.entries.len(), 1);
    assert_eq!(found.entries[0].node_id, before.keyed.node_id);
    let acl: AclResponse = json_of(
        a.request(Method::GET, "/v1/acl", "/v1/acl")
            .query(&[("path", "/kept")]),
    )
    .await;
    assert!(acl.explicit && acl.entries.len() == 1, "{acl:?}");
    let by_node = LookupRequest {
        node_ids: Some(vec![before.secret.node_id.unwrap()]),
        external_keys: None,
    };
    let found: LookupResponse = json_of(
        a.request(Method::POST, "/v1/lookup", "/v1/lookup")
            .json(&by_node),
    )
    .await;
    assert_eq!(
        found.entries.len(),
        1,
        "control: A finds its own node by id"
    );
    let settings: TenantSettings =
        json_of(a.request(Method::GET, "/v1/tenant/settings", "/v1/tenant/settings")).await;
    assert_eq!(settings, SETTINGS_A);
    assert!(before.change_count > 0);
    assert_eq!(changes_of(a).await.changes.len(), before.change_count);
    let versions: VersionsResponse = json_of(versions_of(a, &secret_node_query(before))).await;
    assert!(
        !versions.versions.is_empty(),
        "control: A lists its own file's versions"
    );
}

/// The object key of a file whose content is `fill` repeated, in `tenant`.
async fn object_key(app: &TestApp, tenant: &str, fill: u8) -> String {
    let tenant = app
        .state
        .tenants
        .resolve(&app.state.db, tenant)
        .await
        .unwrap();
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let key = sqlx::query_scalar(
        "SELECT object_key FROM nodes WHERE content_hash = $1 AND object_key IS NOT NULL",
    )
    .bind(content_hash_of(&vec![fill; BLOB_SIZE]))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    key
}

/// Follows `?redirect=presigned` by hand: the redirect must name `expected_key`, and the
/// presigned URL must serve `fill` bytes.
async fn assert_presigned_serves(probe: &Probe<'_>, expected_key: &str, fill: u8) {
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let url = probe.app.url(&format!(
        "{}?redirect=presigned",
        Actor::file_url(BLOB_PATH)
    ));
    let response = no_redirect
        .get(url)
        .bearer_auth(&probe.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    assert!(
        location.contains(expected_key),
        "{location} does not name {expected_key}"
    );
    let body = reqwest::get(&location)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(body.len() == BLOB_SIZE && body.iter().all(|byte| *byte == fill));
}

/// Once B owns nodes at A's paths, path resolution succeeds in B: A's blob must still be out
/// of reach, while A keeps reaching it.
async fn probe_names_b_now_owns(a: &Probe<'_>, b: &Probe<'_>, b_tenant: &str) {
    let put = b
        .file(Method::PUT, BLOB_PATH)
        .body(vec![B_BLOB_FILL; BLOB_SIZE]);
    assert_eq!(status_of(put).await, 201);
    let a_key = object_key(a.app, &a.app.tenant, A_BLOB_FILL).await;
    let b_key = object_key(b.app, b_tenant, B_BLOB_FILL).await;
    assert_ne!(a_key, b_key);
    assert_presigned_serves(b, &b_key, B_BLOB_FILL).await;
    assert_presigned_serves(a, &a_key, A_BLOB_FILL).await;
}

/// B's feed, subscribed to the names A writes in, gets no line when A writes there: the
/// cursor after A's write arrives with nothing before it.
async fn probe_feed(a: &Probe<'_>, b: &Probe<'_>) {
    b.covered
        .borrow_mut()
        .insert(format!("{} {}", Method::GET, routes::FEED));
    let mut feed = FeedClient::open(b.app, Who::Bearer(&b.token)).await;
    let cursor = feed.hello().await;
    feed.subscribe(&["/", "/kept"], &cursor).await;
    feed.until(is_confirmed).await;
    assert_eq!(
        status_of(a.file(Method::PUT, "/kept/feed-probe.md").body("a")).await,
        201
    );
    let written = database_snapshot(a.app).await;
    let got = feed
        .until(|message| {
            matches!(message, ServerMessage::Cursor { cursor, .. } if xmax(cursor) >= xmax(&written))
        })
        .await;
    assert!(!got.iter().any(is_lines), "B's feed got A's lines: {got:?}");
}

#[tokio::test]
async fn another_tenant_reaches_nothing_through_any_endpoint() {
    let (app, jwt) = TestApp::spawn_jwt().await;
    let probe = |tenant: &str, scope: &str| Probe {
        app: &app,
        token: jwt.token(tenant, SUBJECT, scope, None),
        covered: RefCell::new(BTreeSet::new()),
    };
    let a = probe(&app.tenant, ADMIN_SCOPES);
    let before = seed_tenant_a(&a).await;

    let other_tenant = format!("other-{}", Uuid::new_v4());
    let b = probe(&other_tenant, ADMIN_SCOPES);
    probe_reads_and_mutations(&b, &before).await;
    let b_reader = probe(&other_tenant, READER_SCOPE);
    let ids: ReadableIdsResponse =
        json_of(b_reader.request(Method::GET, "/v1/acl/readable-ids", "/v1/acl/readable-ids"))
            .await;
    assert!(!ids.all);
    assert!(!ids.ids.is_empty(), "B's reader sees B's own root carrier");
    assert!(
        ids.ids.iter().all(|id| !before.carrier_ids.contains(id)),
        "{:?} shares a carrier with {:?}",
        ids.ids,
        before.carrier_ids
    );
    let a_reader = probe(&app.tenant, READER_SCOPE);
    let ids: ReadableIdsResponse =
        json_of(a_reader.request(Method::GET, "/v1/acl/readable-ids", "/v1/acl/readable-ids"))
            .await;
    assert!(
        ids.ids.contains(&before.carrier_ids[0]),
        "control: A's reader sees /kept"
    );
    write_same_names_in_b(&b).await;
    probe_names_b_now_owns(&a, &b, &other_tenant).await;
    assert_tenant_a_intact(&a, &before).await;
    // Last: A's write here would change what `assert_tenant_a_intact` counts.
    probe_feed(&a, &b).await;

    let mut covered = b.covered.into_inner();
    covered.extend(b_reader.covered.into_inner());
    let missing: Vec<_> = routed_operations().difference(&covered).cloned().collect();
    assert!(
        missing.is_empty(),
        "routes without an isolation probe: {missing:?}"
    );
}

#[tokio::test]
async fn the_route_list_is_read_from_the_router() {
    let operations = routed_operations();
    for expected in [
        "GET /v1/files/{*path}",
        "HEAD /v1/files/{*path}",
        "PATCH /v1/files/{*path}",
        "PATCH /v1/metadata",
        "DELETE /v1/acl",
    ] {
        assert!(operations.contains(expected), "{operations:?}");
    }
    assert_eq!(operations.len(), 33, "{operations:?}");
}

#[tokio::test]
async fn jwt_tenant_cannot_be_overridden_by_headers() {
    let (app, jwt): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let a = jwt.token(&app.tenant, SUBJECT, ADMIN_SCOPES, None);
    let b = jwt.token(
        &format!("other-{}", Uuid::new_v4()),
        SUBJECT,
        ADMIN_SCOPES,
        None,
    );
    assert_eq!(
        app.with_token(&a).put_text("/x.md", "a").await.status(),
        201
    );

    let sneaky = app
        .bearer(&b, Method::GET, &Actor::file_url("/x.md"))
        .header(TENANT_HEADER, &app.tenant)
        .send()
        .await
        .unwrap();
    common::assert_refused(sneaky, 404, ErrorCode::NotFound).await;
    let unauthenticated = app
        .client
        .get(app.url(&Actor::file_url("/x.md")))
        .header(TENANT_HEADER, &app.tenant)
        .send()
        .await
        .unwrap();
    common::assert_refused(unauthenticated, 401, ErrorCode::Unauthenticated).await;
}
