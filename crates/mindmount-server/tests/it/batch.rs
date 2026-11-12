use crate::common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, count};
use futures::TryStreamExt;
use mindmount_proto::api::BatchResponse;
use mindmount_proto::api::{
    CreateLinkRequest, LookupRequest, LookupResponse, ReadBatchLine, ReadBatchRequest,
    TenantSettings, WriteBatchItem, WriteBatchRequest, WriteBatchResponse,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::{NodeId, Version};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};
use mindmount_proto::wire::{IDEMPOTENCY_KEY_HEADER, METADATA_HEADER, NOT_STARTED_HEADER};
use mindmount_server::blobs::tenant_blob_prefix;
use reqwest::Method;
use std::time::Duration;
use uuid::Uuid;

fn item(path: &str, content: &str) -> WriteBatchItem {
    WriteBatchItem {
        path: FsPath::parse(path).unwrap(),
        content: content.into(),
        media_type: None,
        external_key: None,
        metadata: None,
        if_version: None,
    }
}

async fn batch_as(actor: Actor<'_>, items: Vec<WriteBatchItem>) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/write-batch")
        .json(&WriteBatchRequest { items })
        .send()
        .await
        .unwrap()
}

async fn batch(app: &TestApp, items: Vec<WriteBatchItem>) -> reqwest::Response {
    batch_as(app.root(), items).await
}

async fn stat(app: &TestApp, path: &str) -> EntryMeta {
    app.root().stat(path).await.json().await.unwrap()
}

#[tokio::test]
async fn creates_and_updates_in_one_transaction() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/existing.md", "old").await;
    let response = batch(
        &app,
        vec![
            item("/kb/a.md", "a"),
            item("/kb/existing.md", "new"),
            item("/kb/deep/b.md", "b"),
        ],
    )
    .await;
    assert_eq!(response.status(), 200);
    let written: WriteBatchResponse = response.json().await.unwrap();
    assert_eq!(written.items.len(), 3);
    assert_eq!(written.items[0].path, FsPath::parse("/kb/a.md").unwrap());
    assert_eq!(written.items[1].version, Some(Version::new(2)));
    assert_eq!(
        app.root()
            .get_file("/kb/existing.md")
            .await
            .text()
            .await
            .unwrap(),
        "new"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path LIKE '/kb/%'").await,
        4
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(DISTINCT operation_id) FROM changes
             WHERE path IN ('/kb/a.md', '/kb/deep/b.md') OR (path = '/kb/existing.md' AND op = 'write')"
        )
        .await,
        1,
        "the batch's audit rows share one operation"
    );
}

#[tokio::test]
async fn any_failing_item_rolls_back_everything() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/x.md", "x").await;
    let mut stale = item("/x.md", "y");
    stale.if_version = Some(Version::new(9));
    let response = batch(&app, vec![item("/new.md", "n"), stale]).await;
    let error = common::assert_refused(response, 412, ErrorCode::VersionConflict).await;
    assert_eq!(error.item_index, Some(1));
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/new.md'").await,
        0
    );
}

#[tokio::test]
async fn validation_errors_name_the_item() {
    let app = TestApp::spawn().await;
    let response = batch(&app, vec![item("/a.md", "x"), item("/a.md/b.md", "y")]).await;
    let error = common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
    assert_eq!(error.item_index, Some(0));
    let response = batch(&app, vec![item("/d.md", "x"), item("/d.md", "y")]).await;
    let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(error.item_index, Some(1));
    let huge = "x".repeat(300 * 1024);
    let response = batch(&app, vec![item("/big.md", &huge)]).await;
    let error = common::assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.item_index, Some(0));
    let response = batch(&app, vec![item("/ok.md", "x"), item("/nul.md", "a\0b")]).await;
    let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(error.item_index, Some(1));
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await,
        0
    );
}

#[tokio::test]
async fn an_item_over_the_tenant_inline_limit_is_refused_with_its_index() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings {
        inline_max_bytes: Some(8),
        ..Default::default()
    };
    let saved = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);

    let response = batch(
        &app,
        vec![item("/ok.md", "ok"), item("/big.md", &"x".repeat(9))],
    )
    .await;
    let error = common::assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.item_index, Some(1));
    assert_eq!(error.message, "item content exceeds 8 bytes; use PUT");
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await,
        0
    );
}

#[tokio::test]
async fn external_keys_and_metadata_are_validated_per_item() {
    let app = TestApp::spawn().await;
    let mut empty_key = item("/k.md", "x");
    empty_key.external_key = Some(String::new());
    let mut long_key = item("/k.md", "x");
    long_key.external_key = Some("k".repeat(513));
    let mut array_metadata = item("/k.md", "x");
    array_metadata.metadata = Some(serde_json::json!([1, 2]));
    for invalid in [empty_key, long_key, array_metadata] {
        let response = batch(&app, vec![item("/ok.md", "x"), invalid]).await;
        let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
        assert_eq!(error.item_index, Some(1));
    }
    let mut big_metadata = item("/k.md", "x");
    big_metadata.metadata = Some(serde_json::json!({"k": "v".repeat(8 * 1024)}));
    let response = batch(&app, vec![big_metadata]).await;
    let error = common::assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.item_index, Some(0));
}

#[tokio::test]
async fn resolution_errors_name_the_item() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f.md", "x").await;
    let response = batch(&app, vec![item("/ok.md", "x"), item("/f.md/x.md", "y")]).await;
    let error = common::assert_refused(response, 409, ErrorCode::NotADirectory).await;
    assert_eq!(error.item_index, Some(1));
}

#[tokio::test]
async fn a_hidden_file_ancestor_is_not_found_at_the_item() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/f.md", "x").await;
    app.db_make_carrier("/p/f.md", &[("user", "bob", true, true)])
        .await;
    let response = batch_as(
        app.user("alice"),
        vec![item("/ok.md", "x"), item("/p/f.md/x", "y")],
    )
    .await;
    let error = common::assert_refused(response, 404, ErrorCode::NotFound).await;
    assert_eq!(error.item_index, Some(1));
}

#[tokio::test]
async fn hidden_content_below_a_new_path_is_not_found_at_the_item() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d.md/x", "x").await;
    app.db_make_carrier("/d.md/x", &[("user", "bob", true, true)])
        .await;
    let response = batch_as(
        app.user("alice"),
        vec![item("/ok.md", "x"), item("/d.md", "y")],
    )
    .await;
    let error = common::assert_refused(response, 404, ErrorCode::NotFound).await;
    assert_eq!(error.item_index, Some(1));
    let response = batch_as(app.user("bob"), vec![item("/d.md", "y")]).await;
    common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
}

#[tokio::test]
async fn folders_answer_like_a_put_does() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_insert_anchor("/anchored").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, false)])
        .await;
    for (folder, actor, status, code) in [
        ("/anchored", app.root(), 409, ErrorCode::IsADirectory),
        ("/vault", app.user("bob"), 409, ErrorCode::IsADirectory),
        ("/vault", app.user("alice"), 404, ErrorCode::NotFound),
    ] {
        let response = batch_as(actor, vec![item(folder, "x")]).await;
        let error = common::assert_refused(response, status, code).await;
        assert_eq!(error.item_index, Some(0), "{folder}");
    }
}

#[tokio::test]
async fn items_that_nest_through_a_link_are_rejected() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/target").await;
    app.root().seed_text("/target/existing.md", "x").await;
    let link = CreateLinkRequest {
        path: FsPath::parse("/alias").unwrap(),
        target: FsPath::parse("/target").unwrap(),
        traverse: false,
    };
    let created = app
        .root()
        .request(Method::POST, "/v1/links")
        .json(&link)
        .send()
        .await
        .unwrap();
    assert!(created.status().is_success());

    let response = batch(
        &app,
        vec![item("/alias/new", "a"), item("/target/new/child", "b")],
    )
    .await;
    let error = common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
    assert_eq!(error.item_index, Some(0));
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/target/new%'"
        )
        .await,
        0
    );

    let response = batch(
        &app,
        vec![item("/alias/same.md", "a"), item("/target/same.md", "b")],
    )
    .await;
    let error = common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(error.item_index, Some(1));
}

#[tokio::test]
async fn a_key_claimed_by_a_concurrent_write_is_an_external_key_conflict() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/seed.md", "x").await;
    let tenant = app.tenant_id().await;

    // A concurrent writer inserts the key without committing: the batch's precheck cannot see
    // it, and the batch's insert then waits on the unique index until the writer commits.
    let mut racer = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content_text, content_sha256, size_bytes, created_by, modified_by)
         SELECT tenant_id, '/other.md', 'file', id, 'src:race', 'x', sha256('x'::bytea), 1, 'racer', 'racer'
         FROM nodes WHERE path = '/'",
    )
    .execute(&mut *racer)
    .await
    .unwrap();
    let racer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *racer)
        .await
        .unwrap();
    let app_ref = &app;
    let commit_later = async move {
        common::wait_until_blocked_by(app_ref, racer_pid).await;
        racer.commit().await.unwrap();
    };
    let mut keyed = item("/kb/x.md", "x");
    keyed.external_key = Some("src:race".into());
    let (response, ()) = tokio::join!(
        batch(&app, vec![item("/kb/plain.md", "p"), keyed]),
        commit_later
    );

    let error = common::assert_refused(response, 409, ErrorCode::ExternalKeyConflict).await;
    assert_eq!(error.item_index, Some(1));
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path LIKE '/kb/%'").await,
        0
    );
}

#[tokio::test]
async fn external_keys_upsert_only_at_the_same_path() {
    let app = TestApp::spawn().await;
    let mut first = item("/kb/doc.md", "v1");
    first.external_key = Some("src:1".into());
    assert_eq!(batch(&app, vec![first.clone()]).await.status(), 200);
    first.content = "v2".into();
    assert_eq!(batch(&app, vec![first]).await.status(), 200);
    let mut moved = item("/kb/renamed.md", "v3");
    moved.external_key = Some("src:1".into());
    let response = batch(&app, vec![moved]).await;
    let error = common::assert_refused(response, 409, ErrorCode::ExternalKeyConflict).await;
    assert_eq!(error.item_index, Some(0));
}

const PARITY_MEDIA_TYPE: &str = "text/markdown";
const PARITY_METADATA: &str = r#"{"k":1}"#;
/// Not UTF-8, with a NUL byte: stored in `content_bytes`.
const PARITY_BINARY: &[u8] = &[0x00, 0x9f, 0x92, 0x96, 0xff];
const PARITY_BINARY_TWO: &[u8] = &[0xff, 0x00, 0x01];

/// The node row at `path` without the columns that name the node or the time it was written.
async fn stored_row(app: &TestApp, path: &str) -> serde_json::Value {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT to_jsonb(n) - ARRAY['id', 'path', 'name', 'created_at', 'modified_at']
         FROM nodes n WHERE n.path = $1",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// The audit rows of `path`, oldest first, without ids and times.
async fn audited(app: &TestApp, path: &str) -> serde_json::Value {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT jsonb_agg(jsonb_build_array(op, acl_node_id, encode(content_sha256, 'hex'),
                                            size_bytes, actor) ORDER BY id)
         FROM changes WHERE path = $1",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// The single-file and batch writes keep separate node statements (the batch's are
/// `unnest`-based), so a column one of them forgets shows up here: text and binary content,
/// created and then replaced.
#[tokio::test]
async fn a_batch_stores_the_same_rows_as_a_put() {
    let app = TestApp::spawn().await;
    for (name, body) in [("md", b"one".to_vec()), ("bin", PARITY_BINARY.to_vec())] {
        let created = app
            .root()
            .request(Method::PUT, &Actor::file_url(&format!("/put.{name}")))
            .header("content-type", PARITY_MEDIA_TYPE)
            .header(METADATA_HEADER, STANDARD.encode(PARITY_METADATA))
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 201);
    }
    let parity_put = |path: &str, body: &str| {
        let mut item = put_json(path, body);
        item["media_type"] = PARITY_MEDIA_TYPE.into();
        item
    };
    let mut first_md = parity_put("/batch.md", "md");
    first_md["metadata"] = serde_json::from_str(PARITY_METADATA).unwrap();
    let mut first_bin = parity_put("/batch.bin", "bin");
    first_bin["metadata"] = serde_json::from_str(PARITY_METADATA).unwrap();
    let form = BatchForm::new(items_json(vec![first_md, first_bin]))
        .part("md", "one")
        .part("bin", PARITY_BINARY);
    assert_eq!(
        item_statuses(send_batch(app.root(), form).await).await,
        [201, 201]
    );
    for name in ["md", "bin"] {
        assert_eq!(
            stored_row(&app, &format!("/put.{name}")).await,
            stored_row(&app, &format!("/batch.{name}")).await,
            "created {name}"
        );
    }

    app.root().seed_text("/put.md", "two").await;
    let replaced = app
        .root()
        .request(Method::PUT, &Actor::file_url("/put.bin"))
        .body(PARITY_BINARY_TWO)
        .send()
        .await
        .unwrap();
    assert_eq!(replaced.status(), 200);
    let form = BatchForm::new(items_json(vec![
        put_json("/batch.md", "md"),
        put_json("/batch.bin", "bin"),
    ]))
    .part("md", "two")
    .part("bin", PARITY_BINARY_TWO);
    assert_eq!(
        item_statuses(send_batch(app.root(), form).await).await,
        [200, 200]
    );
    for name in ["md", "bin"] {
        let path = format!("/put.{name}");
        let batched = format!("/batch.{name}");
        assert_eq!(
            stored_row(&app, &path).await,
            stored_row(&app, &batched).await,
            "replaced {name}: media type and metadata kept, version bumped"
        );
        assert_eq!(audited(&app, &path).await, audited(&app, &batched).await);
    }
}

/// The snapshots under `folder`: each file's name below it, its content and sizes, and
/// whether the row points at the file's node, carrier and audit row.
async fn snapshotted(app: &TestApp, folder: &str) -> serde_json::Value {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(
        "SELECT jsonb_agg(jsonb_build_array(
                    substr(c.path, length($1) + 1), convert_from(s.content, 'UTF8'),
                    s.blob_sha256 IS NULL,
                    encode(s.content_sha256, 'hex'), s.size_bytes,
                    s.node_id = c.node_id, s.acl_node_id = n.acl_node_id)
                ORDER BY c.path)
         FROM snapshots s
         JOIN changes c ON c.id = s.change_id
         JOIN nodes n ON n.id = s.node_id
         WHERE c.path LIKE $1 || '%'",
    )
    .bind(folder)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

/// A batch writes its snapshots in one statement; each row must still be the one a `PUT`
/// stores, and only for the items whose anchor keeps snapshots.
#[tokio::test]
async fn a_batch_stores_the_same_snapshots_as_puts() {
    let app = TestApp::spawn().await;
    app.anchor("/put", Some(true)).await;
    app.anchor("/batch", Some(true)).await;
    app.root().seed_text("/put/a.md", "alpha").await;
    app.root().seed_text("/put/b.md", "beta").await;
    let response = batch(
        &app,
        vec![
            item("/batch/a.md", "alpha"),
            item("/plain.md", "no snapshot"),
            item("/batch/b.md", "beta"),
        ],
    )
    .await;
    assert_eq!(response.status(), 200);
    let batched = snapshotted(&app, "/batch/").await;
    assert_eq!(batched.as_array().map(Vec::len), Some(2), "{batched}");
    assert_eq!(snapshotted(&app, "/put/").await, batched);
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 4);
}

#[tokio::test]
async fn acl_links_and_snapshots_apply_per_item() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/projects/p-1").await;
    app.root().seed_text("/projects/p-1/t.md", "x").await;
    let link = CreateLinkRequest {
        path: FsPath::parse("/team-root/p-1").unwrap(),
        target: FsPath::parse("/projects/p-1").unwrap(),
        traverse: true,
    };
    let created = app
        .root()
        .request(Method::POST, "/v1/links")
        .json(&link)
        .send()
        .await
        .unwrap();
    assert!(created.status().is_success());
    app.anchor("/kept", Some(true)).await;

    let response = batch(
        &app,
        vec![
            item("/team-root/p-1/new.md", "via link"),
            item("/kept/s.md", "snap"),
        ],
    )
    .await;
    assert_eq!(response.status(), 200);
    let written: WriteBatchResponse = response.json().await.unwrap();
    assert_eq!(
        written.items[0].path,
        FsPath::parse("/team-root/p-1/new.md").unwrap()
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/projects/p-1/new.md'"
        )
        .await,
        1
    );
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 1);
}

#[tokio::test]
async fn a_hidden_link_does_not_write_or_reveal_its_target() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/shared").await;
    app.root().seed_text("/shared/f.md", "keep me").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    app.db_insert_link("/private/file-alias.md", "/shared/f.md", false)
        .await;

    for path in ["/private/alias/f.md", "/private/file-alias.md"] {
        let response = batch_as(
            app.user("alice"),
            vec![item("/ok.md", "x"), item(path, "overwritten")],
        )
        .await;
        let error = common::assert_refused(response, 404, ErrorCode::NotFound).await;
        assert_eq!(error.item_index, Some(1), "{path}");
    }
    assert_eq!(
        stat(&app, "/shared/f.md").await.version,
        Some(Version::new(1))
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/ok.md'").await,
        0
    );
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_batches() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", READ_WRITE_SCOPES, Some(&["/a"]));
    for file in ["/a/f.md", "/b.md", "/outside/t.md"] {
        let written = app
            .client
            .put(app.url(&Actor::file_url(file)))
            .bearer_auth(&unrestricted)
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{file}");
    }
    app.db_insert_anchor("/outside").await;
    app.db_insert_link("/a/out", "/outside", true).await;

    let attempt = |path: &str| {
        app.client
            .post(app.url("/v1/write-batch"))
            .bearer_auth(&scoped)
            .json(&WriteBatchRequest {
                items: vec![item("/a/new.md", "x"), item(path, "y")],
            })
            .send()
    };
    for refused in ["/b.md", "/a/out/t.md", "/b.md/x"] {
        let response = attempt(refused).await.unwrap();
        let error = common::assert_refused(response, 403, ErrorCode::Forbidden).await;
        assert_eq!(error.item_index, Some(1), "{refused}");
    }
    assert_eq!(attempt("/a/f.md").await.unwrap().status(), 200);
    let untouched: EntryMeta = app
        .client
        .get(app.url("/v1/stat"))
        .query(&[("path", "/outside/t.md")])
        .bearer_auth(&unrestricted)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(untouched.version, Some(Version::new(1)));
}

#[tokio::test]
async fn handles_a_large_batch() {
    let app = TestApp::spawn().await;
    let items: Vec<_> = (0..500)
        .map(|i| item(&format!("/bulk/f{}/doc{i}.md", i % 37), "content"))
        .collect();
    let response = batch(&app, items).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await,
        500
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'create'").await,
        500
    );
}

#[tokio::test]
async fn an_edit_body_above_the_default_json_limit_reaches_the_app() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/e.md", "small").await;
    let body = serde_json::json!({
        "path": "/e.md",
        "old": "missing",
        "new": "x".repeat(3 * 1024 * 1024),
    });
    let response = app
        .root()
        .request(Method::POST, "/v1/edit")
        .json(&body)
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
}

fn paths_request(paths: &[&str]) -> ReadBatchRequest {
    ReadBatchRequest {
        paths: Some(paths.iter().map(|p| FsPath::parse(p).unwrap()).collect()),
        prefix: None,
        max_bytes: None,
        cursor: None,
        inline_max_bytes: None,
        include_links_and_anchors: false,
    }
}

fn prefix_request(prefix: &str, max_bytes: Option<usize>) -> ReadBatchRequest {
    ReadBatchRequest {
        paths: None,
        prefix: Some(FsPath::parse(prefix).unwrap()),
        max_bytes,
        cursor: None,
        inline_max_bytes: None,
        include_links_and_anchors: false,
    }
}

async fn read_batch_lines(response: reqwest::Response) -> Vec<ReadBatchLine> {
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/x-ndjson");
    response
        .text()
        .await
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn read_batch(actor: Actor<'_>, request: &ReadBatchRequest) -> Vec<ReadBatchLine> {
    let response = actor
        .request(Method::POST, "/v1/read-batch")
        .json(request)
        .send()
        .await
        .unwrap();
    read_batch_lines(response).await
}

/// The byte size of each item line of an unlimited read, newline included, as the budget
/// charges it.
async fn item_line_bytes(actor: Actor<'_>, request: &ReadBatchRequest) -> Vec<usize> {
    let response = actor
        .request(Method::POST, "/v1/read-batch")
        .json(request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let mut sizes: Vec<usize> = body.lines().map(|line| line.len() + 1).collect();
    sizes.pop().expect("the summary line");
    sizes
}

fn with_max_bytes(mut request: ReadBatchRequest, max_bytes: usize) -> ReadBatchRequest {
    request.max_bytes = Some(max_bytes);
    request
}

/// Each item's error code, `None` for an item that was read.
fn item_errors(lines: &[ReadBatchLine]) -> Vec<Option<ErrorCode>> {
    lines
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => Some(item.error),
            ReadBatchLine::Summary(_) => None,
        })
        .collect()
}

fn shown_paths(lines: &[ReadBatchLine]) -> Vec<&str> {
    lines
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => Some(item.path.as_str()),
            ReadBatchLine::Summary(_) => None,
        })
        .collect()
}

fn is_complete(lines: &[ReadBatchLine]) -> bool {
    match lines.last() {
        Some(ReadBatchLine::Summary(summary)) => summary.complete,
        _ => panic!("the last line is the summary"),
    }
}

#[tokio::test]
async fn read_batch_by_paths_reports_per_item_errors() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "alpha").await;
    app.root().seed_text("/d/x.md", "x").await;
    let blob = app
        .root()
        .request(Method::PUT, &Actor::file_url("/b.bin"))
        .body(vec![0xff_u8; 300_000])
        .send()
        .await
        .unwrap();
    assert!(blob.status().is_success());
    assert!(
        common::stored_content(&app, "/b.bin")
            .await
            .in_object_storage
    );
    let request = paths_request(&["/a.md", "/missing.md", "/b.bin", "/d"]);
    let lines = read_batch(app.root(), &request).await;
    let ReadBatchLine::Item(a) = &lines[0] else {
        panic!()
    };
    assert_eq!(a.content.as_deref(), Some("alpha"));
    assert_eq!(a.meta.as_ref().unwrap().version, Some(Version::new(1)));
    let ReadBatchLine::Item(missing) = &lines[1] else {
        panic!()
    };
    assert_eq!(missing.error, Some(ErrorCode::NotFound));
    assert_eq!(missing.path.as_str(), "/missing.md");
    let ReadBatchLine::Item(blob) = &lines[2] else {
        panic!()
    };
    assert!(blob.meta.is_some() && blob.content.is_none());
    let ReadBatchLine::Item(folder) = &lines[3] else {
        panic!()
    };
    assert_eq!(
        folder.error,
        Some(ErrorCode::IsADirectory),
        "implicit folder"
    );
    assert_eq!(lines.len(), 5);
    assert!(is_complete(&lines));
}

#[tokio::test]
async fn read_batch_by_prefix_hides_unreadable_files_and_respects_the_budget() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root()
            .seed_text(&format!("/kb/f{i}.md"), "0123456789")
            .await;
    }
    app.root().seed_text("/kb/secret/s.md", "hidden").await;
    app.db_make_carrier("/kb/secret", &[("user", "bob", true, true)])
        .await;

    let lines = read_batch(app.user("alice"), &prefix_request("/kb", None)).await;
    assert_eq!(
        shown_paths(&lines),
        [
            "/kb/f0.md",
            "/kb/f1.md",
            "/kb/f2.md",
            "/kb/f3.md",
            "/kb/f4.md"
        ]
    );
    assert!(is_complete(&lines));

    let sizes = item_line_bytes(app.user("alice"), &prefix_request("/kb", None)).await;
    let two_lines = sizes[0] + sizes[1];
    let lines = read_batch(app.user("alice"), &prefix_request("/kb", Some(two_lines))).await;
    assert_eq!(lines.len(), 3, "2 entries + summary");
    assert!(!is_complete(&lines));
}

#[tokio::test]
async fn read_batch_charges_each_line_at_its_serialized_size() {
    let app = TestApp::spawn().await;
    let mut annotated = item("/m/a.md", "x");
    annotated.metadata = Some(serde_json::json!({ "note": "n".repeat(3_000) }));
    let quoted = item("/m/b.md", &"\"".repeat(1_000));
    assert_eq!(batch(&app, vec![annotated, quoted]).await.status(), 200);
    let by_paths = paths_request(&["/m/a.md", "/m/b.md"]);
    let sizes = item_line_bytes(app.root(), &by_paths).await;
    assert!(sizes[0] > 3_000, "the metadata counts");
    assert!(sizes[1] > 2_000, "the escaped quotes count");

    for request in [by_paths, prefix_request("/m", None)] {
        let both = with_max_bytes(request.clone(), sizes[0] + sizes[1]);
        let lines = read_batch(app.root(), &both).await;
        assert_eq!(shown_paths(&lines), ["/m/a.md", "/m/b.md"]);
        assert!(is_complete(&lines));

        let first = with_max_bytes(request.clone(), sizes[0] + sizes[1] - 1);
        let lines = read_batch(app.root(), &first).await;
        assert_eq!(shown_paths(&lines), ["/m/a.md"]);
        assert!(!is_complete(&lines));

        let none = with_max_bytes(request, sizes[0] - 1);
        let lines = read_batch(app.root(), &none).await;
        assert!(shown_paths(&lines).is_empty());
        assert!(!is_complete(&lines));
    }
}

#[tokio::test]
async fn empty_files_still_consume_the_budget_and_the_entry_cap() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 10).await;
    let items: Vec<_> = (0..20)
        .map(|i| item(&format!("/empty/e{i:02}.md"), ""))
        .collect();
    assert_eq!(batch(&app, items).await.status(), 200);

    let lines = read_batch(app.root(), &prefix_request("/empty", None)).await;
    assert_eq!(lines.len(), 11, "10 entries (the cap) + summary");
    assert!(!is_complete(&lines));

    let sizes = item_line_bytes(app.root(), &prefix_request("/empty", None)).await;
    let three_lines = sizes[..3].iter().sum();
    let lines = read_batch(app.root(), &prefix_request("/empty", Some(three_lines))).await;
    assert_eq!(lines.len(), 4, "3 empty entries + summary");
    assert!(!is_complete(&lines));
}

#[tokio::test]
async fn read_batch_rejects_ambiguous_and_oversized_requests() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 2).await;
    let both = ReadBatchRequest {
        paths: Some(vec![FsPath::parse("/a").unwrap()]),
        prefix: Some(FsPath::parse("/a").unwrap()),
        max_bytes: None,
        cursor: None,
        inline_max_bytes: None,
        include_links_and_anchors: false,
    };
    let neither = ReadBatchRequest {
        paths: None,
        prefix: None,
        max_bytes: None,
        cursor: None,
        inline_max_bytes: None,
        include_links_and_anchors: false,
    };
    for (request, status, code) in [
        (both, 400, ErrorCode::InvalidRequest),
        (neither, 400, ErrorCode::InvalidRequest),
        (paths_request(&["/a", "/b", "/c"]), 413, ErrorCode::TooLarge),
    ] {
        let response = app
            .root()
            .request(Method::POST, "/v1/read-batch")
            .json(&request)
            .send()
            .await
            .unwrap();
        common::assert_refused(response, status, code).await;
    }
}

#[tokio::test]
async fn prefix_through_an_unreadable_link_is_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/doc.md", "x").await;
    app.root().seed_text("/private/own.md", "x").await;
    app.db_insert_anchor("/shared").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", false).await;

    let request = prefix_request("/private/alias", None);
    let response = app
        .user("alice")
        .request(Method::POST, "/v1/read-batch")
        .json(&request)
        .send()
        .await
        .unwrap();
    // Alice can read /shared but not the link that leads there.
    common::assert_refused(response, 404, ErrorCode::NotFound).await;
    let lines = read_batch(app.user("bob"), &request).await;
    assert_eq!(shown_paths(&lines), ["/private/alias/doc.md"]);
}

#[tokio::test]
async fn prefix_mode_does_not_descend_into_links() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/own.md", "x").await;
    app.root().seed_text("/other/far.md", "x").await;
    app.db_insert_anchor("/other").await;
    app.db_insert_link("/kb/alias", "/other", true).await;
    let lines = read_batch(app.root(), &prefix_request("/kb", None)).await;
    assert_eq!(shown_paths(&lines), ["/kb/own.md"]);
}

#[tokio::test]
async fn a_hidden_link_is_not_found_in_paths_mode() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/shared").await;
    app.root().seed_text("/shared/f.md", "secret target").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    app.db_insert_link("/private/file-alias.md", "/shared/f.md", false)
        .await;
    let request = paths_request(&[
        "/private/alias/f.md",
        "/private/file-alias.md",
        "/private/alias/f.md/x",
    ]);
    let alice = read_batch(app.user("alice"), &request).await;
    assert_eq!(item_errors(&alice), [Some(ErrorCode::NotFound); 3]);
    let bob = read_batch(app.user("bob"), &request).await;
    assert_eq!(
        item_errors(&bob),
        [None, None, Some(ErrorCode::NotADirectory)]
    );
    assert_eq!(shown_paths(&bob)[1], "/private/file-alias.md");
}

#[tokio::test]
async fn item_errors_do_not_reveal_unreadable_files() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/private/secret.md", "x").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;

    let request = paths_request(&["/private/secret.md/x"]);
    assert_eq!(
        item_errors(&read_batch(app.user("alice"), &request).await),
        [Some(ErrorCode::NotFound)]
    );
    assert_eq!(
        item_errors(&read_batch(app.user("bob"), &request).await),
        [Some(ErrorCode::NotADirectory)]
    );
}

#[tokio::test]
async fn folders_with_only_unreadable_content_are_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/private/s.md", "x").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.root().seed_text("/implicit/s.md", "x").await;
    app.db_make_carrier("/implicit/s.md", &[("user", "bob", true, true)])
        .await;

    let request = paths_request(&["/private", "/implicit"]);
    assert_eq!(
        item_errors(&read_batch(app.user("alice"), &request).await),
        [Some(ErrorCode::NotFound); 2]
    );
    assert_eq!(
        item_errors(&read_batch(app.user("bob"), &request).await),
        [Some(ErrorCode::IsADirectory); 2]
    );
}

#[tokio::test]
async fn read_batch_keeps_the_tokens_paths_restriction() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", "fs:read", Some(&["/a", "/private"]));
    for file in ["/a/f.md", "/b.md", "/outside/t.md", "/private/own.md"] {
        let written = app
            .client
            .put(app.url(&Actor::file_url(file)))
            .bearer_auth(&unrestricted)
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{file}");
    }
    app.db_insert_anchor("/outside").await;
    app.db_insert_link("/a/out", "/outside", true).await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/hidden", "/outside", true)
        .await;

    let post = |request: ReadBatchRequest| {
        app.client
            .post(app.url("/v1/read-batch"))
            .bearer_auth(&scoped)
            .json(&request)
            .send()
    };
    let lines = read_batch_lines(
        post(paths_request(&[
            "/a/f.md",
            "/b.md",
            "/b.md/x",
            "/a/out/t.md",
            "/private/hidden/t.md",
        ]))
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(
        item_errors(&lines),
        [
            None,
            Some(ErrorCode::Forbidden),
            Some(ErrorCode::Forbidden),
            Some(ErrorCode::Forbidden),
            Some(ErrorCode::NotFound),
        ],
        "a hidden link to a target outside the paths is not_found, not forbidden"
    );

    for (prefix, status, code) in [
        ("/b.md", 403, ErrorCode::Forbidden),
        ("/a/out", 403, ErrorCode::Forbidden),
        ("/private/hidden", 404, ErrorCode::NotFound),
    ] {
        let response = post(prefix_request(prefix, None)).await.unwrap();
        common::assert_refused(response, status, code).await;
    }
    let lines = read_batch_lines(post(prefix_request("/a", None)).await.unwrap()).await;
    assert_eq!(shown_paths(&lines), ["/a/f.md"]);
}

#[tokio::test]
async fn a_read_batch_body_above_the_default_json_limit_reaches_the_app() {
    let app = TestApp::spawn().await;
    let folder = format!("/{}", "n".repeat(250)).repeat(11);
    let paths: Vec<String> = (0..1_000).map(|i| format!("{folder}/{i}.md")).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let lines = read_batch(app.root(), &paths_request(&paths)).await;
    assert_eq!(item_errors(&lines), vec![Some(ErrorCode::NotFound); 1_000]);
}

async fn lookup(actor: Actor<'_>, request: &LookupRequest) -> Vec<String> {
    let response = actor
        .request(Method::POST, "/v1/lookup")
        .json(request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let found: LookupResponse = response.json().await.unwrap();
    found
        .entries
        .into_iter()
        .map(|entry| entry.path.as_str().to_owned())
        .collect()
}

fn by_ids(ids: Vec<NodeId>) -> LookupRequest {
    LookupRequest {
        node_ids: Some(ids),
        external_keys: None,
    }
}

#[tokio::test]
async fn lookup_by_id_and_external_key_filters_unreadable() {
    let app = TestApp::spawn().await;
    let mut keyed = item("/kb/k.md", "x");
    keyed.external_key = Some("src:9".into());
    let written: WriteBatchResponse = batch(&app, vec![keyed, item("/private/p.md", "y")])
        .await
        .json()
        .await
        .unwrap();
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;

    let request = LookupRequest {
        node_ids: Some(
            written
                .items
                .iter()
                .map(|entry| entry.node_id.unwrap())
                .collect(),
        ),
        external_keys: Some(vec!["src:9".into()]),
    };
    assert_eq!(lookup(app.user("alice"), &request).await, ["/kb/k.md"]);
    assert_eq!(
        lookup(app.user("bob"), &request).await,
        ["/kb/k.md", "/private/p.md"]
    );
}

#[tokio::test]
async fn lookup_hides_links_that_are_or_lead_somewhere_hidden() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/f.md", "x").await;
    app.root().seed_text("/vault/v.md", "x").await;
    app.db_insert_anchor("/shared").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    app.db_insert_link("/open-to-vault", "/vault", true).await;
    app.db_insert_link("/open-to-shared", "/shared", true).await;
    let mut ids = Vec::new();
    for link in ["/private/alias", "/open-to-vault", "/open-to-shared"] {
        ids.push(stat(&app, link).await.node_id.unwrap());
    }
    assert_eq!(
        lookup(app.user("alice"), &by_ids(ids.clone())).await,
        ["/open-to-shared"]
    );
    assert_eq!(lookup(app.user("bob"), &by_ids(ids)).await.len(), 3);
}

#[tokio::test]
async fn lookup_keeps_the_tokens_paths_restriction() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", "fs:read", Some(&["/a"]));
    for file in ["/a/f.md", "/b.md", "/outside/t.md"] {
        let written = app
            .client
            .put(app.url(&Actor::file_url(file)))
            .bearer_auth(&unrestricted)
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{file}");
    }
    app.db_insert_anchor("/outside").await;
    app.db_insert_link("/a/out", "/outside", true).await;
    let mut ids = Vec::new();
    for path in ["/a/f.md", "/b.md", "/a/out"] {
        let entry: EntryMeta = app
            .client
            .get(app.url("/v1/stat"))
            .query(&[("path", path)])
            .bearer_auth(&unrestricted)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        ids.push(entry.node_id.unwrap());
    }
    let found: LookupResponse = app
        .client
        .post(app.url("/v1/lookup"))
        .bearer_auth(&scoped)
        .json(&by_ids(ids))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let paths: Vec<&str> = found.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["/a/f.md"]);
}

#[tokio::test]
async fn lookup_rejects_too_many_ids_and_keys() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 2).await;
    let request = LookupRequest {
        node_ids: Some(vec![NodeId::new_v4(), NodeId::new_v4()]),
        external_keys: Some(vec!["k".into()]),
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/lookup")
        .json(&request)
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 413, ErrorCode::TooLarge).await;

    for key in [String::new(), "k".repeat(513)] {
        let request = LookupRequest {
            node_ids: None,
            external_keys: Some(vec![key]),
        };
        let response = app
            .root()
            .request(Method::POST, "/v1/lookup")
            .json(&request)
            .send()
            .await
            .unwrap();
        common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    }
}

#[tokio::test]
async fn read_batch_checks_the_token_paths_on_folder_items() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    for file in ["/a/d/f.md", "/b/f.md"] {
        let written = app
            .client
            .put(app.url(&Actor::file_url(file)))
            .bearer_auth(&unrestricted)
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{file}");
    }
    app.db_insert_anchor("/c").await;
    let scoped = issuer.token(&app.tenant, "scoped", "fs:read", Some(&["/a"]));
    let response = app
        .client
        .post(app.url("/v1/read-batch"))
        .bearer_auth(&scoped)
        .json(&paths_request(&["/a/d", "/b", "/c", "/missing"]))
        .send()
        .await
        .unwrap();
    let lines = read_batch_lines(response).await;
    assert_eq!(
        item_errors(&lines),
        [
            Some(ErrorCode::IsADirectory),
            Some(ErrorCode::Forbidden),
            Some(ErrorCode::Forbidden),
            Some(ErrorCode::Forbidden),
        ],
        "folders outside the paths answer like a missing path"
    );
}

fn subtree_request(
    prefix: &str,
    cursor: Option<&str>,
    inline_max: Option<u64>,
) -> ReadBatchRequest {
    ReadBatchRequest {
        paths: None,
        prefix: Some(FsPath::parse(prefix).unwrap()),
        max_bytes: None,
        cursor: cursor.map(str::to_owned),
        inline_max_bytes: inline_max,
        include_links_and_anchors: true,
    }
}

fn next_cursor(lines: &[ReadBatchLine]) -> Option<String> {
    lines.iter().find_map(|line| match line {
        ReadBatchLine::Summary(summary) => summary.next_cursor.clone(),
        ReadBatchLine::Item(_) => None,
    })
}

#[tokio::test]
async fn a_subtree_read_pages_through_everything_once_in_order() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 10).await;
    let mut expected = Vec::new();
    for i in 0..25 {
        let path = format!("/t/{:02}/f.md", i);
        app.root().seed_text(&path, "x").await;
        expected.push(path);
    }
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let lines = read_batch(
            app.root(),
            &subtree_request("/t", cursor.as_deref(), Some(0)),
        )
        .await;
        seen.extend(shown_paths(&lines).iter().map(|path| path.to_string()));
        cursor = next_cursor(&lines);
        if cursor.is_none() {
            assert!(is_complete(&lines));
            break;
        }
    }
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn a_subtree_read_caps_inline_content() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/c/small.md", "abc").await;
    app.root().seed_text("/c/large.md", &"z".repeat(100)).await;
    let lines = read_batch(app.root(), &subtree_request("/c", None, Some(10))).await;
    let items: Vec<_> = lines
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => {
                Some((item.path.as_str().to_owned(), item.content.clone()))
            }
            ReadBatchLine::Summary(_) => None,
        })
        .collect();
    assert_eq!(
        items,
        [
            ("/c/large.md".to_owned(), None),
            ("/c/small.md".to_owned(), Some("abc".to_owned()))
        ]
    );
    let metadata_only = read_batch(app.root(), &subtree_request("/c", None, Some(0))).await;
    assert!(metadata_only.iter().all(|line| match line {
        ReadBatchLine::Item(item) => item.content.is_none() && item.meta.is_some(),
        ReadBatchLine::Summary(_) => true,
    }));
}

/// The `(path, content)` of each item line.
fn item_contents(lines: &[ReadBatchLine]) -> Vec<(String, Option<String>)> {
    lines
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => {
                assert!(item.meta.is_some(), "{} has its meta", item.path.as_str());
                Some((item.path.as_str().to_owned(), item.content.clone()))
            }
            ReadBatchLine::Summary(_) => None,
        })
        .collect()
}

/// Read-batch content is a JSON string, so only text rows carry it; binary content kept in
/// Postgres answers like a blob file, with its meta only.
#[tokio::test]
async fn read_batch_leaves_out_binary_content() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/r/t.md", "text").await;
    app.root().seed_text("/r/b.bin", "soon binary").await;
    app.owner_sql(
        "UPDATE nodes SET content_text = NULL, content_bytes = '\\xff00'::bytea
         WHERE tenant_id = $1 AND path = '/r/b.bin'",
    )
    .await;
    let expected = [
        ("/r/b.bin".to_owned(), None),
        ("/r/t.md".to_owned(), Some("text".to_owned())),
    ];

    let by_paths = read_batch(app.root(), &paths_request(&["/r/b.bin", "/r/t.md"])).await;
    assert_eq!(item_contents(&by_paths), expected, "by paths");
    let by_prefix = read_batch(app.root(), &prefix_request("/r", None)).await;
    assert_eq!(item_contents(&by_prefix), expected, "by prefix");
}

#[tokio::test]
async fn the_inline_cap_applies_in_paths_mode_too() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/c/small.md", "abc").await;
    app.root().seed_text("/c/large.md", &"z".repeat(100)).await;
    let mut request = paths_request(&["/c/small.md", "/c/large.md"]);
    request.inline_max_bytes = Some(10);
    let contents: Vec<Option<String>> = read_batch(app.root(), &request)
        .await
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => Some(item.content.clone()),
            ReadBatchLine::Summary(_) => None,
        })
        .collect();
    assert_eq!(contents, [Some("abc".to_owned()), None]);
}

#[tokio::test]
async fn a_subtree_read_returns_visible_links_and_readable_anchors() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/own.md", "x").await;
    app.db_insert_anchor("/kb/empty").await;
    app.root().seed_text("/other/far.md", "x").await;
    app.db_insert_anchor("/other").await;
    app.db_insert_link("/kb/alias", "/other", true).await;
    app.root().seed_text("/secret/s.md", "x").await;
    app.restrict("/secret", "bob").await;
    app.db_insert_link("/kb/hidden-alias", "/secret", true)
        .await;

    let as_alice = read_batch(app.user("alice"), &subtree_request("/kb", None, None)).await;
    assert_eq!(
        shown_paths(&as_alice),
        ["/kb/alias", "/kb/empty", "/kb/own.md"],
        "the link to a hidden target is left out"
    );
    let kinds: Vec<NodeKind> = as_alice
        .iter()
        .filter_map(|line| match line {
            ReadBatchLine::Item(item) => item.meta.as_ref().map(|meta| meta.kind),
            ReadBatchLine::Summary(_) => None,
        })
        .collect();
    assert_eq!(kinds, [NodeKind::Link, NodeKind::Dir, NodeKind::File]);

    let files_only = read_batch(app.user("alice"), &prefix_request("/kb", None)).await;
    assert_eq!(shown_paths(&files_only), ["/kb/own.md"]);
}

#[tokio::test]
async fn a_subtree_read_skips_unreadable_anchors_but_not_readable_content_below() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/u/hidden/inner/f.md", "x").await;
    app.db_make_carrier("/u/hidden", &[("user", "bob", true, false)])
        .await;
    app.db_make_carrier("/u/hidden/inner", &[("user", "alice", true, false)])
        .await;
    let lines = read_batch(app.user("alice"), &subtree_request("/u", None, None)).await;
    assert_eq!(
        shown_paths(&lines),
        ["/u/hidden/inner", "/u/hidden/inner/f.md"]
    );
}

#[tokio::test]
async fn a_subtree_read_reports_write_access() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/ro/f.md", "x").await;
    app.db_make_carrier("/ro", &[("user", "alice", true, false)])
        .await;
    let lines = read_batch(app.user("alice"), &subtree_request("/ro", None, None)).await;
    match &lines[0] {
        ReadBatchLine::Item(item) => assert!(!item.meta.as_ref().unwrap().can_write),
        other => panic!("{other:?}"),
    }
    let lines = read_batch(app.root(), &subtree_request("/ro", None, None)).await;
    match &lines[0] {
        ReadBatchLine::Item(item) => assert!(item.meta.as_ref().unwrap().can_write),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_subtree_cursor_must_lie_under_the_prefix() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a/f.md", "x").await;
    for (cursor, code) in [
        ("/b/f.md", ErrorCode::InvalidRequest),
        ("/a", ErrorCode::InvalidRequest),
        ("not a path", ErrorCode::InvalidPath),
    ] {
        let response = app
            .root()
            .request(Method::POST, "/v1/read-batch")
            .json(&subtree_request("/a", Some(cursor), None))
            .send()
            .await
            .unwrap();
        common::assert_refused(response, 400, code).await;
    }
    let mut by_paths = paths_request(&["/a/f.md"]);
    by_paths.cursor = Some("/a/f.md".into());
    let mut with_links = paths_request(&["/a/f.md"]);
    with_links.include_links_and_anchors = true;
    for request in [by_paths, with_links] {
        let response = app
            .root()
            .request(Method::POST, "/v1/read-batch")
            .json(&request)
            .send()
            .await
            .unwrap();
        common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    }
}

#[tokio::test]
async fn a_subtree_cursor_resumes_after_a_path_that_is_gone() {
    let app = TestApp::spawn().await;
    for name in ["a", "b", "c"] {
        app.root().seed_text(&format!("/r/{name}.md"), "x").await;
    }
    app.root().delete_file("/r/b.md").await;
    let lines = read_batch(app.root(), &subtree_request("/r", Some("/r/b.md"), None)).await;
    assert_eq!(shown_paths(&lines), ["/r/c.md"]);
    assert!(is_complete(&lines));
    assert_eq!(next_cursor(&lines), None);
}

#[tokio::test]
async fn a_subtree_read_through_a_link_pages_with_shown_paths() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 2).await;
    for name in ["a", "b", "c"] {
        app.root().seed_text(&format!("/real/{name}.md"), "x").await;
    }
    app.db_insert_anchor("/real").await;
    app.db_insert_link("/via", "/real", true).await;
    let first = read_batch(app.root(), &subtree_request("/via", None, None)).await;
    assert_eq!(shown_paths(&first), ["/via/a.md", "/via/b.md"]);
    let cursor = next_cursor(&first).expect("a cut page has a cursor");
    assert_eq!(cursor, "/via/b.md");
    let rest = read_batch(app.root(), &subtree_request("/via", Some(&cursor), None)).await;
    assert_eq!(shown_paths(&rest), ["/via/c.md"]);
    assert_eq!(next_cursor(&rest), None);
}

#[tokio::test]
async fn a_subtree_read_too_small_for_one_entry_is_413() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a/f.md", "x").await;
    let mut request = subtree_request("/a", None, None);
    request.max_bytes = Some(5);
    let response = app
        .root()
        .request(Method::POST, "/v1/read-batch")
        .json(&request)
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 413, ErrorCode::TooLarge).await;
}

#[tokio::test]
async fn a_subtree_read_leaves_out_links_whose_target_is_outside_the_token_paths() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let token = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/kb"]));
    let admin = app.with_token(&issuer.admin_token(&app.tenant));
    for path in ["/kb/own.md", "/other/far.md"] {
        admin.seed_text(path, "x").await;
    }
    let link = CreateLinkRequest {
        path: FsPath::parse("/kb/alias").unwrap(),
        target: FsPath::parse("/other").unwrap(),
        traverse: true,
    };
    let created = admin
        .request(Method::POST, "/v1/links")
        .json(&link)
        .send()
        .await
        .unwrap();
    assert!(created.status().is_success(), "{}", created.status());

    let unrestricted = issuer.token(&app.tenant, "alice", "fs:read", None);
    let response = app
        .bearer(&unrestricted, Method::POST, "/v1/read-batch")
        .json(&subtree_request("/kb", None, None))
        .send()
        .await
        .unwrap();
    assert_eq!(
        shown_paths(&read_batch_lines(response).await),
        ["/kb/alias", "/kb/own.md"],
        "without a paths restriction the link is shown"
    );

    let response = app
        .bearer(&token, Method::POST, "/v1/read-batch")
        .json(&subtree_request("/kb", None, None))
        .send()
        .await
        .unwrap();
    assert_eq!(
        shown_paths(&read_batch_lines(response).await),
        ["/kb/own.md"]
    );
}

#[tokio::test]
async fn paging_a_subtree_under_concurrent_writes_stays_ordered_without_duplicates() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 7).await;
    for i in 0..40 {
        app.root().seed_text(&format!("/live/{i:03}.md"), "x").await;
    }
    let writer = async {
        for i in 0..40 {
            let actor = app.root();
            match i % 3 {
                0 => actor.put_text(&format!("/live/{i:03}.md"), "changed").await,
                1 => actor.delete_file(&format!("/live/{i:03}.md")).await,
                _ => actor.put_text(&format!("/live/{i:03}-new.md"), "y").await,
            };
        }
    };
    let reader = async {
        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let lines = read_batch(
                app.root(),
                &subtree_request("/live", cursor.as_deref(), None),
            )
            .await;
            assert!(matches!(lines.last(), Some(ReadBatchLine::Summary(_))));
            seen.extend(shown_paths(&lines).iter().map(|path| path.to_string()));
            cursor = next_cursor(&lines);
            if cursor.is_none() {
                return seen;
            }
        }
    };
    let ((), seen) = tokio::join!(writer, reader);
    assert!(!seen.is_empty());
    assert!(
        seen.windows(2)
            .all(|pair| pair[0].as_bytes() < pair[1].as_bytes()),
        "pages are in byte order with no path twice: {seen:?}"
    );
    for i in (0..40).filter(|i| i % 3 != 1) {
        let kept = format!("/live/{i:03}.md");
        assert_eq!(
            seen.iter().filter(|path| **path == kept).count(),
            1,
            "{kept} is never deleted, so paging must return it once: {seen:?}"
        );
    }
}

/// The wait for a buffered-body slot in this test: long enough for the "waits, then runs"
/// half, short enough that each refused attempt costs little.
const BUFFERED_BODY_WAIT: Duration = Duration::from_secs(2);
/// How long the waiting request waits before the slot frees, well inside the wait.
const HOLD_BEFORE_RELEASE: Duration = Duration::from_millis(300);

/// With the cap at one, a write-batch whose body is still arriving holds the only slot.
/// Another buffered-body request waits for it: it runs when the slot frees within the wait,
/// and is told to retry when the wait runs out.
#[tokio::test]
async fn buffered_body_requests_wait_for_a_slot_then_are_unavailable() {
    let app = TestApp::spawn_with(|config| {
        config.limits.batch.buffered_body_concurrency = 1;
        config.limits.batch.buffered_body_wait = BUFFERED_BODY_WAIT;
    })
    .await;
    let (sender, body) =
        futures::channel::mpsc::unbounded::<Result<bytes::Bytes, std::io::Error>>();
    sender
        .unbounded_send(Ok(bytes::Bytes::from_static(br#"{"items":["#)))
        .unwrap();
    let holding = tokio::spawn(
        app.root()
            .request(Method::POST, "/v1/write-batch")
            .header("content-type", "application/json")
            .body(reqwest::Body::wrap_stream(body))
            .send(),
    );
    let small_batch = serde_json::json!({"items": [{"path": "/small.md", "content": "x"}]});

    // The wait runs out (an edit shares the cap with write-batch): 503 with Retry-After (this also proves the holder has the slot).
    let refused = common::wait_until("a second write-batch is refused", async || {
        let response = app
            .root()
            .request(Method::POST, "/v1/edit")
            .json(&serde_json::json!({"path": "/small.md", "old": "a", "new": "b"}))
            .send()
            .await
            .unwrap();
        (response.status() == 503).then_some(response)
    })
    .await;
    assert!(refused.headers().contains_key("retry-after"));
    common::assert_refused(refused, 503, ErrorCode::Unavailable).await;

    // The slot frees within the wait: the waiting request runs.
    let waiting = tokio::spawn(
        app.root()
            .request(Method::POST, "/v1/write-batch")
            .json(&small_batch)
            .send(),
    );
    tokio::time::sleep(HOLD_BEFORE_RELEASE).await;
    drop(sender);
    let _ = holding.await;
    let response = waiting.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
}

/// The cap answers before the handler runs, and says so: a client may send it again.
#[tokio::test]
async fn the_buffered_body_cap_says_the_request_did_not_start() {
    let app = TestApp::spawn_with(|config| {
        config.limits.batch.buffered_body_concurrency = 1;
        config.limits.batch.buffered_body_wait = BUFFERED_BODY_WAIT;
    })
    .await;
    let (sender, body) =
        futures::channel::mpsc::unbounded::<Result<bytes::Bytes, std::io::Error>>();
    sender
        .unbounded_send(Ok(bytes::Bytes::from_static(br#"{"items":["#)))
        .unwrap();
    let holding = tokio::spawn(
        app.root()
            .request(Method::POST, "/v1/write-batch")
            .header("content-type", "application/json")
            .body(reqwest::Body::wrap_stream(body))
            .send(),
    );

    let refused = common::wait_until("an edit is refused", async || {
        let response = app
            .root()
            .request(Method::POST, "/v1/edit")
            .json(&serde_json::json!({"path": "/small.md", "old": "a", "new": "b"}))
            .send()
            .await
            .unwrap();
        (response.status() == 503).then_some(response)
    })
    .await;
    let not_started = refused
        .headers()
        .get(NOT_STARTED_HEADER)
        .and_then(|value| value.to_str().ok());
    assert_eq!(not_started, Some("true"));
    common::assert_refused(refused, 503, ErrorCode::Unavailable).await;

    let waiting = tokio::spawn(
        app.root()
            .request(Method::POST, "/v1/write-batch")
            .json(&serde_json::json!({"items": [{"path": "/small.md", "content": "x"}]}))
            .send(),
    );
    tokio::time::sleep(HOLD_BEFORE_RELEASE).await;
    drop(sender);
    let _ = holding.await;
    let response = waiting.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    assert!(!response.headers().contains_key(NOT_STARTED_HEADER));
}

/// A prefix read never returns a path a client cannot parse.
#[tokio::test]
async fn a_prefix_read_through_a_long_link_leaves_out_too_long_paths() {
    let app = TestApp::spawn().await;
    let long = format!("/{}", vec!["s".repeat(250); 16].join("/"));
    let link = format!("{long}/l");
    app.db_insert_anchor("/x").await;
    for name in ["a.md".to_owned(), "n".repeat(200), "z.md".to_owned()] {
        app.root().seed_text(&format!("/x/{name}"), "x").await;
    }
    app.db_insert_link(&link, "/x", true).await;

    let lines = read_batch(app.root(), &prefix_request(&link, None)).await;
    assert_eq!(
        shown_paths(&lines),
        [format!("{link}/a.md"), format!("{link}/z.md")]
    );
    assert!(is_complete(&lines));
}

/// With no time left, a prefix read that has returned nothing yet says so instead of
/// walking without a bound.
#[tokio::test]
async fn a_prefix_read_out_of_time_answers_unavailable() {
    let app = TestApp::spawn_with(|config| {
        config.limits.search.search_time_budget = Duration::ZERO;
    })
    .await;
    app.root().seed_text("/p/a.md", "a").await;
    let response = app
        .root()
        .request(Method::POST, "/v1/read-batch")
        .json(&prefix_request("/p", None))
        .send()
        .await
        .unwrap();
    assert!(response.headers().contains_key("retry-after"));
    common::assert_refused(response, 503, ErrorCode::Unavailable).await;
}

// `POST /v1/batch`: multipart in (an `items` part, then one part per put body), JSON out.

const BATCH_ROUTE: &str = "/v1/batch";

/// A batch request: the raw `items` part (`None` leaves it out) and the body parts, in order.
struct BatchForm {
    items: Option<String>,
    parts: Vec<(String, Vec<u8>)>,
}

impl BatchForm {
    fn new(items: serde_json::Value) -> Self {
        Self {
            items: Some(items.to_string()),
            parts: Vec::new(),
        }
    }

    fn part(mut self, name: &str, body: impl Into<Vec<u8>>) -> Self {
        self.parts.push((name.to_owned(), body.into()));
        self
    }

    fn into_form(self) -> reqwest::multipart::Form {
        let mut form = reqwest::multipart::Form::new();
        if let Some(items) = self.items {
            let part = reqwest::multipart::Part::text(items)
                .mime_str("application/json")
                .unwrap();
            form = form.part("items", part);
        }
        for (name, body) in self.parts {
            let part = reqwest::multipart::Part::bytes(body)
                .mime_str("application/octet-stream")
                .unwrap();
            form = form.part(name, part);
        }
        form
    }
}

async fn send_batch(actor: Actor<'_>, form: BatchForm) -> reqwest::Response {
    actor
        .request(Method::POST, BATCH_ROUTE)
        .multipart(form.into_form())
        .send()
        .await
        .unwrap()
}

/// A shape refusal: what is wrong, the request, and the answer it gets.
struct ShapeCase {
    what: &'static str,
    form: BatchForm,
    status: u16,
    code: ErrorCode,
}

fn put_json(path: &str, body: &str) -> serde_json::Value {
    serde_json::json!({"op": "put", "path": path, "body": body})
}

fn delete_json(path: &str) -> serde_json::Value {
    serde_json::json!({"op": "delete", "path": path})
}

fn items_json(items: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({ "items": items })
}

fn shape_cases() -> Vec<ShapeCase> {
    use serde_json::json;
    let invalid = |what, form| ShapeCase {
        what,
        form,
        status: 400,
        code: ErrorCode::InvalidRequest,
    };
    let too_large = |what, form| ShapeCase {
        what,
        form,
        status: 413,
        code: ErrorCode::TooLarge,
    };
    let half = mindmount_proto::BATCH_MAX_BYTES / 2;
    vec![
        invalid(
            "no items part",
            BatchForm {
                items: None,
                parts: vec![("a".into(), b"a".to_vec())],
            },
        ),
        invalid(
            "items not JSON",
            BatchForm {
                items: Some("not json".into()),
                parts: Vec::new(),
            },
        ),
        invalid("an empty list", BatchForm::new(items_json(vec![]))),
        invalid(
            "a put without its part",
            BatchForm::new(items_json(vec![put_json("/a.md", "a")])),
        ),
        invalid(
            "a part no item names",
            BatchForm::new(items_json(vec![put_json("/a.md", "a")]))
                .part("a", "a")
                .part("b", "b"),
        ),
        invalid(
            "a part name used twice",
            BatchForm::new(items_json(vec![put_json("/a.md", "a")]))
                .part("a", "a")
                .part("a", "again"),
        ),
        invalid(
            "if_match with if_none_match",
            BatchForm::new(items_json(vec![json!({
                "op": "put", "path": "/a.md", "body": "a",
                "if_match": "\"00000000-0000-0000-0000-000000000000:1\"",
                "if_none_match": "*",
            })]))
            .part("a", "a"),
        ),
        invalid(
            "if_none_match other than *",
            BatchForm::new(items_json(vec![json!({
                "op": "put", "path": "/a.md", "body": "a", "if_none_match": "\"x\"",
            })]))
            .part("a", "a"),
        ),
        invalid(
            "the same path twice",
            BatchForm::new(items_json(vec![delete_json("/a.md"), delete_json("/a.md")])),
        ),
        invalid(
            "a path above another item",
            BatchForm::new(items_json(vec![
                delete_json("/a"),
                put_json("/a/b.md", "b"),
            ]))
            .part("b", "b"),
        ),
        invalid(
            "the root",
            BatchForm::new(items_json(vec![delete_json("/")])),
        ),
        too_large(
            "one item over the item cap",
            BatchForm::new(items_json(
                (0..=mindmount_proto::BATCH_MAX_ITEMS)
                    .map(|i| delete_json(&format!("/f{i}.md")))
                    .collect(),
            )),
        ),
        too_large(
            "bodies one byte over the byte cap",
            BatchForm::new(items_json(vec![
                put_json("/a.md", "a"),
                put_json("/b.md", "b"),
            ]))
            .part("a", vec![b'a'; half])
            .part("b", vec![b'b'; half + 1]),
        ),
    ]
}

#[tokio::test]
async fn the_request_shape_is_refused_before_any_work() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/keep.md", "k").await;
    let changes_before = count(&app, "SELECT count(*) FROM changes").await;
    for case in shape_cases() {
        let response = send_batch(app.root(), case.form).await;
        let actual = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(actual, case.status, "{}: {text}", case.what);
        let error: mindmount_proto::error::ApiError = serde_json::from_str(&text)
            .unwrap_or_else(|parse| panic!("{}: not an error body ({parse}): {text}", case.what));
        assert_eq!(error.code, case.code, "{}: {text}", case.what);
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes").await,
        changes_before,
        "a refused batch changes nothing"
    );
}

#[tokio::test]
async fn a_token_without_fs_write_is_forbidden() {
    let app = TestApp::spawn().await;
    let form = BatchForm::new(items_json(vec![put_json("/a.md", "a")])).part("a", "a");
    let response = send_batch(app.user("agent").scope("fs:read"), form).await;
    common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await,
        0
    );
}

#[tokio::test]
async fn a_valid_batch_is_accepted() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/old.md", "old").await;
    let form = BatchForm::new(items_json(vec![
        put_json("/new.md", "n"),
        delete_json("/old.md"),
    ]))
    .part("n", "new content");
    let response = send_batch(app.root(), form).await;
    assert_eq!(response.status(), 200);
    let answer: mindmount_proto::api::BatchResponse = response.json().await.unwrap();
    let statuses: Vec<u16> = answer.items.iter().map(|item| item.status).collect();
    assert_eq!(statuses, [201, 204]);
    let entry = answer.items[0]
        .entry
        .as_ref()
        .expect("a put answers its entry");
    assert_eq!(entry.path, FsPath::parse("/new.md").unwrap());
    assert!(answer.items[1].entry.is_none() && answer.items[1].error.is_none());
    assert_eq!(
        answer.inline_max_bytes,
        mindmount_proto::DEFAULT_INLINE_MAX_BYTES as u64
    );
    assert_eq!(
        app.root().get_file("/new.md").await.text().await.unwrap(),
        "new content"
    );
    assert_eq!(app.root().get_file("/old.md").await.status(), 404);
}

/// The statuses and error codes a batch answered, item by item.
async fn item_outcomes(response: reqwest::Response) -> Vec<(u16, Option<ErrorCode>)> {
    assert_eq!(response.status(), 200);
    let answer: mindmount_proto::api::BatchResponse = response.json().await.unwrap();
    answer
        .items
        .iter()
        .map(|item| (item.status, item.error.as_ref().map(|error| error.code)))
        .collect()
}

#[tokio::test]
async fn a_delete_and_a_put_through_a_link_to_the_same_file_refuse_the_later() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "a").await;
    app.db_insert_link("/l", "/a.md", true).await;
    let form = BatchForm::new(items_json(vec![delete_json("/a.md"), put_json("/l", "n")]))
        .part("n", "new");
    let outcomes = item_outcomes(send_batch(app.root(), form).await).await;
    assert_eq!(
        outcomes,
        [(204, None), (400, Some(ErrorCode::InvalidRequest))]
    );
    assert_eq!(app.root().get_file("/a.md").await.status(), 404);
}

#[tokio::test]
async fn two_puts_that_reach_one_new_file_refuse_the_later() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/dir").await;
    app.db_insert_link("/l", "/dir", true).await;
    let form = BatchForm::new(items_json(vec![
        put_json("/dir/x.md", "first"),
        put_json("/l/x.md", "second"),
    ]))
    .part("first", "first")
    .part("second", "second");
    let outcomes = item_outcomes(send_batch(app.root(), form).await).await;
    assert_eq!(
        outcomes,
        [(201, None), (400, Some(ErrorCode::InvalidRequest))]
    );
    assert_eq!(
        app.root().get_file("/dir/x.md").await.text().await.unwrap(),
        "first"
    );
}

#[tokio::test]
async fn two_puts_that_nest_through_a_link_refuse_the_later() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/dir").await;
    app.db_insert_link("/l", "/dir", true).await;
    let form = BatchForm::new(items_json(vec![
        put_json("/dir/x", "file"),
        put_json("/l/x/y.md", "below"),
    ]))
    .part("file", "file")
    .part("below", "below");
    let outcomes = item_outcomes(send_batch(app.root(), form).await).await;
    assert_eq!(
        outcomes,
        [(201, None), (409, Some(ErrorCode::IsADirectory))]
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/dir/x/%'"
        )
        .await,
        0
    );
}

/// A batch's answer, which is a 200 whenever the batch was read.
async fn batch_answer(response: reqwest::Response) -> BatchResponse {
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

async fn item_statuses(response: reqwest::Response) -> Vec<u16> {
    batch_answer(response)
        .await
        .items
        .iter()
        .map(|item| item.status)
        .collect()
}

async fn set_inline_limit(app: &TestApp, bytes: usize) {
    let settings = TenantSettings {
        inline_max_bytes: Some(bytes),
        ..Default::default()
    };
    let saved = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
}

fn keyed(mut item: serde_json::Value, key: Uuid) -> serde_json::Value {
    item["key"] = key.to_string().into();
    item
}

#[tokio::test]
async fn a_path_outside_the_token_paths_is_its_own_result() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", READ_WRITE_SCOPES, Some(&["/a"]));
    for file in ["/a/f.md", "/b.md", "/outside/t.md"] {
        let written = app
            .with_token(&unrestricted)
            .request(Method::PUT, &Actor::file_url(file))
            .body("x")
            .send()
            .await
            .unwrap();
        assert!(written.status().is_success(), "{file}");
    }
    app.db_insert_anchor("/outside").await;
    app.db_insert_link("/a/out", "/outside", true).await;

    let form = BatchForm::new(items_json(vec![
        put_json("/a/new.md", "new"),
        put_json("/b.md", "b"),
        put_json("/a/out/t.md", "through"),
        delete_json("/c.md"),
    ]))
    .part("new", "n")
    .part("b", "b")
    .part("through", "t");
    let outcomes = item_outcomes(send_batch(app.with_token(&scoped), form).await).await;
    assert_eq!(
        outcomes,
        [
            (201, None),
            (403, Some(ErrorCode::Forbidden)),
            (403, Some(ErrorCode::Forbidden)),
            (403, Some(ErrorCode::Forbidden)),
        ]
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/a/new.md'").await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path IN ('/b.md', '/outside/t.md') AND version = 1"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn puts_and_deletes_in_one_batch() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/old.md", "old").await;
    app.root().seed_text("/keep.md", "v1").await;
    let binary: &[u8] = &[0x00, 0x9f, 0x92, 0x96, 0xff, b'a'];
    let form = BatchForm::new(items_json(vec![
        put_json("/text.md", "text"),
        put_json("/bin/b.bin", "bin"),
        put_json("/keep.md", "keep"),
        delete_json("/old.md"),
    ]))
    .part("text", "hello")
    .part("bin", binary)
    .part("keep", "v2");
    let answer = batch_answer(send_batch(app.root(), form).await).await;
    let statuses: Vec<u16> = answer.items.iter().map(|item| item.status).collect();
    assert_eq!(statuses, [201, 201, 200, 204]);
    let replaced = answer.items[2].entry.as_ref().expect("a put has its entry");
    assert_eq!(replaced.version, Some(Version::new(2)));
    assert_eq!(replaced.path, FsPath::parse("/keep.md").unwrap());

    for (path, expected) in [
        ("/text.md", b"hello".as_slice()),
        ("/bin/b.bin", binary),
        ("/keep.md", b"v2".as_slice()),
    ] {
        let read = app.root().get_file(path).await;
        assert_eq!(read.status(), 200, "{path}");
        assert_eq!(read.bytes().await.unwrap().as_ref(), expected, "{path}");
    }
    assert_eq!(app.root().get_file("/old.md").await.status(), 404);
}

#[tokio::test]
async fn one_rejected_item_leaves_the_others_written() {
    let app = TestApp::spawn().await;
    set_inline_limit(&app, 8).await;
    let stale = app.root().put_text("/stale.md", "v1").await;
    let stale_etag = stale.headers()["etag"].to_str().unwrap().to_owned();
    app.root().seed_text("/stale.md", "v2").await;
    app.db_make_carrier("/ro", &[("user", "alice", true, false)])
        .await;
    app.root().seed_text("/dir/x.md", "x").await;
    app.root().seed_text("/target.md", "t").await;
    app.db_insert_link("/lnk", "/target.md", false).await;
    app.root().seed_text("/gone.md", "g").await;

    let mut conditional = put_json("/stale.md", "stale");
    conditional["if_match"] = stale_etag.into();
    let form = BatchForm::new(items_json(vec![
        put_json("/ok.md", "ok"),
        conditional,
        put_json("/ro/f.md", "ro"),
        put_json("/dir", "dir"),
        put_json("/big.md", "big"),
        delete_json("/lnk"),
        delete_json("/gone.md"),
    ]))
    .part("ok", "ok")
    .part("stale", "s")
    .part("ro", "r")
    .part("dir", "d")
    .part("big", "x".repeat(9));
    let outcomes = item_outcomes(send_batch(app.user("alice"), form).await).await;
    assert_eq!(
        outcomes,
        [
            (201, None),
            (412, Some(ErrorCode::VersionConflict)),
            (403, Some(ErrorCode::Forbidden)),
            (409, Some(ErrorCode::IsADirectory)),
            (413, Some(ErrorCode::TooLarge)),
            (400, Some(ErrorCode::InvalidRequest)),
            (204, None),
        ]
    );
    assert_eq!(
        app.root().get_file("/ok.md").await.text().await.unwrap(),
        "ok"
    );
    assert_eq!(
        app.root().get_file("/stale.md").await.text().await.unwrap(),
        "v2"
    );
    assert_eq!(app.root().get_file("/gone.md").await.status(), 404);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path IN ('/ro/f.md', '/dir', '/big.md')"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path IN ('/lnk', '/target.md')"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn a_hidden_item_answers_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/f.md", "x").await;
    app.db_make_carrier("/p/f.md", &[("user", "bob", true, true)])
        .await;
    app.root().seed_text("/d.md/hidden-below", "x").await;
    app.db_make_carrier("/d.md/hidden-below", &[("user", "bob", true, true)])
        .await;
    let form = || {
        BatchForm::new(items_json(vec![
            put_json("/ok.md", "ok"),
            put_json("/p/f.md/x", "under"),
            put_json("/d.md", "over"),
        ]))
        .part("ok", "ok")
        .part("under", "u")
        .part("over", "o")
    };

    let response = send_batch(app.user("alice"), form()).await;
    let text = response.text().await.unwrap();
    assert!(!text.contains("hidden-below"), "{text}");
    let answer: BatchResponse = serde_json::from_str(&text).unwrap();
    let outcomes: Vec<(u16, Option<ErrorCode>, Option<String>)> = answer
        .items
        .iter()
        .map(|item| {
            let error = item.error.as_ref();
            (
                item.status,
                error.map(|error| error.code),
                error.and_then(|error| error.path.clone()),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            (201, None, None),
            (404, Some(ErrorCode::NotFound), Some("/p/f.md/x".to_owned())),
            (404, Some(ErrorCode::NotFound), Some("/d.md".to_owned())),
        ]
    );

    // Bob can read what is in the way, so his items name it, as his single `PUT` would.
    let outcomes = item_outcomes(send_batch(app.user("bob"), form()).await).await;
    assert_eq!(
        outcomes,
        [
            (200, None),
            (409, Some(ErrorCode::NotADirectory)),
            (409, Some(ErrorCode::IsADirectory)),
        ]
    );
}

#[tokio::test]
async fn a_recorded_key_replays_its_item() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/gone.md", "g").await;
    let (put_key, delete_key) = (Uuid::new_v4(), Uuid::new_v4());
    let first_items = || {
        vec![
            keyed(put_json("/k.md", "k"), put_key),
            keyed(delete_json("/gone.md"), delete_key),
        ]
    };
    let first = batch_answer(
        send_batch(
            app.root(),
            BatchForm::new(items_json(first_items())).part("k", "one"),
        )
        .await,
    )
    .await;
    assert_eq!(
        first
            .items
            .iter()
            .map(|item| item.status)
            .collect::<Vec<_>>(),
        [201, 204]
    );

    let mut retried = first_items();
    retried.push(put_json("/new.md", "new"));
    let again = batch_answer(
        send_batch(
            app.root(),
            BatchForm::new(items_json(retried))
                .part("k", "one")
                .part("new", "n"),
        )
        .await,
    )
    .await;
    assert_eq!(
        again.items[..2],
        first.items[..],
        "replayed as first answered"
    );
    assert_eq!(again.items[2].status, 201);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/k.md'").await,
        1
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/new.md'").await,
        1
    );
}

#[tokio::test]
async fn a_key_from_a_batch_replays_for_a_single_put() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/gone.md", "g").await;
    let (put_key, delete_key) = (Uuid::new_v4(), Uuid::new_v4());
    let form = BatchForm::new(items_json(vec![
        keyed(put_json("/k.md", "k"), put_key),
        keyed(delete_json("/gone.md"), delete_key),
    ]))
    .part("k", "one");
    let answer = batch_answer(send_batch(app.root(), form).await).await;
    let entry = answer.items[0].entry.clone().unwrap();

    let put = app
        .root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(IDEMPOTENCY_KEY_HEADER, put_key.to_string())
        .body("one")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);
    assert_eq!(put.json::<EntryMeta>().await.unwrap(), entry);
    let delete = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/gone.md"))
        .header(IDEMPOTENCY_KEY_HEADER, delete_key.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 204);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/k.md'").await,
        1
    );
}

#[tokio::test]
async fn a_key_from_a_put_replays_in_a_batch() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/gone.md", "g").await;
    let (put_key, delete_key) = (Uuid::new_v4(), Uuid::new_v4());
    let put = app
        .root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(IDEMPOTENCY_KEY_HEADER, put_key.to_string())
        .body("one")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);
    let entry: EntryMeta = put.json().await.unwrap();
    let delete = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/gone.md"))
        .header(IDEMPOTENCY_KEY_HEADER, delete_key.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), 204);

    let form = BatchForm::new(items_json(vec![
        keyed(put_json("/k.md", "k"), put_key),
        keyed(delete_json("/gone.md"), delete_key),
    ]))
    .part("k", "one");
    let answer = batch_answer(send_batch(app.root(), form).await).await;
    assert_eq!(answer.items[0].status, 201, "{:?}", answer.items[0]);
    assert_eq!(answer.items[0].entry.as_ref(), Some(&entry));
    assert_eq!(answer.items[1].status, 204, "{:?}", answer.items[1]);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/k.md'").await,
        1
    );
}

#[tokio::test]
async fn a_clash_found_late_falls_back_per_item() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/seed.md", "x").await;
    let tenant = app.tenant_id().await;
    let recorded_key = Uuid::new_v4();
    let form = BatchForm::new(items_json(vec![keyed(
        put_json("/kb/keyed.md", "keyed"),
        recorded_key,
    )]))
    .part("keyed", "k");
    let recorded = batch_answer(send_batch(app.root(), form).await).await;
    assert_eq!(recorded.items[0].status, 201);

    // A concurrent writer inserts the key without committing: the batch's checks cannot see
    // it, and the batch's insert then waits on the unique index until the writer commits.
    let mut racer = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content_text, content_sha256, size_bytes, created_by, modified_by)
         SELECT tenant_id, '/other.md', 'file', id, 'src:race', 'x', sha256('x'::bytea), 1, 'racer', 'racer'
         FROM nodes WHERE path = '/'",
    )
    .execute(&mut *racer)
    .await
    .unwrap();
    let racer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *racer)
        .await
        .unwrap();
    let app_ref = &app;
    let commit_later = async move {
        common::wait_until_blocked_by(app_ref, racer_pid).await;
        racer.commit().await.unwrap();
    };
    let mut claimed = put_json("/kb/x.md", "x");
    claimed["external_key"] = "src:race".into();
    let form = BatchForm::new(items_json(vec![
        put_json("/kb/plain.md", "plain"),
        claimed,
        put_json("/kb/after.md", "after"),
        delete_json("/kb/missing.md"),
        keyed(put_json("/kb/keyed.md", "keyed"), recorded_key),
    ]))
    .part("plain", "p")
    .part("x", "x")
    .part("after", "a")
    .part("keyed", "k");
    let (response, ()) = tokio::join!(send_batch(app.root(), form), commit_later);

    let answer = batch_answer(response).await;
    let outcomes: Vec<(u16, Option<ErrorCode>)> = answer
        .items
        .iter()
        .map(|item| (item.status, item.error.as_ref().map(|error| error.code)))
        .collect();
    assert_eq!(
        outcomes,
        [
            (201, None),
            (409, Some(ErrorCode::ExternalKeyConflict)),
            (201, None),
            (404, Some(ErrorCode::NotFound)),
            (201, None),
        ],
        "an item refused at check time and a replayed one keep their answers"
    );
    assert_eq!(
        answer.items[4], recorded.items[0],
        "replayed as first answered"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE path = '/kb/keyed.md'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path IN ('/kb/plain.md', '/kb/after.md')"
        )
        .await,
        2
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/kb/x.md'").await,
        0
    );
}

#[tokio::test]
async fn each_item_is_its_own_change() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    app.root().seed_text("/kept/w.md", "w1").await;
    app.root().seed_text("/d.md", "d").await;
    app.db_insert_link("/to-d", "/d.md", false).await;
    let changes_before = count(&app, "SELECT count(*) FROM changes").await;
    let snapshots_before = count(&app, "SELECT count(*) FROM snapshots").await;
    let form = BatchForm::new(items_json(vec![
        put_json("/kept/c.md", "c"),
        put_json("/kept/w.md", "w"),
        delete_json("/d.md"),
        put_json("/plain.md", "plain"),
    ]))
    .part("c", "c1")
    .part("w", "w2")
    .part("plain", "p");
    assert_eq!(
        item_statuses(send_batch(app.root(), form).await).await,
        [201, 200, 204, 201]
    );
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT path, op::text FROM changes ORDER BY id OFFSET $1")
            .bind(changes_before)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    let rows: Vec<(&str, &str)> = rows.iter().map(|(p, o)| (p.as_str(), o.as_str())).collect();
    assert_eq!(
        rows,
        [
            ("/kept/c.md", "create"),
            ("/kept/w.md", "write"),
            ("/d.md", "delete"),
            ("/to-d", "unlink"),
            ("/plain.md", "create"),
        ]
    );
    drop(tx);
    assert_eq!(
        count(&app, "SELECT count(*) FROM snapshots").await - snapshots_before,
        2,
        "one snapshot for each put under the snapshot anchor"
    );
    assert_eq!(
        snapshotted(&app, "/kept/").await.as_array().map(Vec::len),
        Some(3)
    );
}

#[tokio::test]
async fn the_answer_carries_the_tenant_inline_limit() {
    let app = TestApp::spawn().await;
    set_inline_limit(&app, 1024).await;
    let form = BatchForm::new(items_json(vec![put_json("/a.md", "a")])).part("a", "a");
    let answer = batch_answer(send_batch(app.root(), form).await).await;
    assert_eq!(answer.inline_max_bytes, 1024);
}

#[tokio::test]
async fn a_batch_touches_no_s3() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/gone.md", "g").await;
    let at_the_limit = vec![0xff_u8; mindmount_proto::DEFAULT_INLINE_MAX_BYTES];
    let form = BatchForm::new(items_json(vec![
        put_json("/big.bin", "big"),
        put_json("/small.md", "small"),
        delete_json("/gone.md"),
    ]))
    .part("big", at_the_limit)
    .part("small", "s");
    assert_eq!(
        item_statuses(send_batch(app.root(), form).await).await,
        [201, 201, 204]
    );
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 0);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE blob_sha256 IS NOT NULL"
        )
        .await,
        0
    );
    let tenant = app.tenant_id().await;
    let any_age = std::time::SystemTime::now() + Duration::from_secs(3_600);
    let objects: Vec<_> = app
        .state
        .blobs
        .list_older_than(
            &tenant_blob_prefix(&app.state.config.blobs.prefix, tenant),
            any_age,
        )
        .try_collect()
        .await
        .unwrap();
    assert!(objects.is_empty(), "{objects:?}");
}

/// The files of an `npm ci` under `root`, in the npm fixture's shapes: 100 packages in one
/// `node_modules`, each with files at its top and in a `lib` folder.
fn npm_like_paths(root: &str) -> Vec<String> {
    const PACKAGES: usize = 100;
    let per_package = mindmount_proto::BATCH_MAX_ITEMS / PACKAGES;
    (0..PACKAGES)
        .flat_map(|package| {
            (0..per_package).map(move |file| {
                let folder = if file % 2 == 0 { "" } else { "lib/" };
                format!("{root}/node_modules/pkg-{package}/{folder}f{file}.js")
            })
        })
        .collect()
}

/// A put of `paths`, one byte each; the first carries `key`.
fn many_puts(paths: &[String], key: Uuid) -> BatchForm {
    let items = paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let put = put_json(path, &index.to_string());
            if index == 0 { keyed(put, key) } else { put }
        })
        .collect();
    paths
        .iter()
        .enumerate()
        .fold(BatchForm::new(items_json(items)), |form, (index, _)| {
            form.part(&index.to_string(), "x")
        })
}

/// A lower bound of what Postgres's shared lock table holds: `max_locks_per_transaction ×
/// (max_connections + max_prepared_transactions)`. Postgres also counts the autovacuum and
/// background workers and the WAL senders, so the real table is somewhat larger.
async fn lock_table_size(admin: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT current_setting('max_locks_per_transaction')::bigint
              * (current_setting('max_connections')::bigint
                 + current_setting('max_prepared_transactions')::bigint)",
    )
    .fetch_one(admin)
    .await
    .unwrap()
}

/// The advisory locks held while batches, one under each of `roots`, are all about to
/// commit. A transaction holds the key of each batch's first item uncommitted, so each batch
/// waits at its last statement (recording the keys) with every path lock taken; the count is
/// read then, and the holder rolls back so the batches finish.
async fn advisory_locks_of_batches(
    app: &TestApp,
    admin: &sqlx::PgPool,
    roots: &[&str],
    paths_of: fn(&str) -> Vec<String>,
) -> i64 {
    let tenant = app.tenant_id().await;
    let keys: Vec<Uuid> = roots.iter().map(|_| Uuid::new_v4()).collect();
    let mut holder = app.state.db.tenant_tx(tenant).await.unwrap();
    for key in &keys {
        sqlx::query(
            "INSERT INTO idempotency_keys (tenant_id, key, actor, operation, paths, status)
             VALUES ($1, $2, 'holder', 'put', ARRAY['/holder'], 201)",
        )
        .bind(tenant)
        .bind(key)
        .execute(&mut *holder)
        .await
        .unwrap();
    }
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let batches = roots
        .iter()
        .zip(&keys)
        .map(|(root, key)| send_batch(app.root(), many_puts(&paths_of(root), *key)));
    let measure_then_release = async {
        common::wait_until("every batch waiting on the key holder", async || {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(admin)
            .await
            .unwrap();
            (usize::try_from(waiting) == Ok(roots.len())).then_some(())
        })
        .await;
        let advisory: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'")
                .fetch_one(admin)
                .await
                .unwrap();
        holder.rollback().await.unwrap();
        advisory
    };
    let (responses, advisory) =
        tokio::join!(futures::future::join_all(batches), measure_then_release);
    for response in responses {
        let statuses = item_statuses(response).await;
        assert!(statuses.iter().all(|status| *status == 201), "{statuses:?}");
    }
    advisory
}

/// Two realistic 1,000-file batches committing at once fit the stock Postgres lock table
/// (`max_locks_per_transaction` 64) with room: together they use at most half of it.
#[tokio::test]
#[expect(clippy::print_stdout, reason = "reports the measured lock count")]
async fn two_npm_like_batches_fit_stock_postgres() {
    let app = TestApp::spawn().await;
    let admin = sqlx::PgPool::connect(&common::env().admin_db_url)
        .await
        .unwrap();
    let table = lock_table_size(&admin).await;
    let advisory = advisory_locks_of_batches(&app, &admin, &["/one", "/two"], npm_like_paths).await;
    println!("two npm-like batches: {advisory} advisory locks; lock table {table}");
    assert!(
        advisory * 2 <= table,
        "{advisory} advisory locks in a lock table of {table}"
    );
    admin.close().await;
}

/// A batch of puts, each `(path, external key)`, with one-byte bodies.
fn keyed_puts(items: &[(&str, Option<&str>)]) -> BatchForm {
    let json = items
        .iter()
        .enumerate()
        .map(|(index, (path, external_key))| {
            let mut put = put_json(path, &index.to_string());
            if let Some(external_key) = external_key {
                put["external_key"] = (*external_key).into();
            }
            put
        })
        .collect();
    items
        .iter()
        .enumerate()
        .fold(BatchForm::new(items_json(json)), |form, (index, _)| {
            form.part(&index.to_string(), "x")
        })
}

/// The path holding each external key, by key.
async fn key_paths(app: &TestApp) -> Vec<(String, String)> {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_as(
        "SELECT external_key, path FROM nodes WHERE external_key IS NOT NULL ORDER BY external_key",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap()
}

#[tokio::test]
async fn an_external_key_belongs_to_one_path() {
    let app = TestApp::spawn().await;
    let first = keyed_puts(&[("/a.md", Some("src:1"))]);
    assert_eq!(
        item_statuses(send_batch(app.root(), first).await).await,
        [201]
    );

    let elsewhere = keyed_puts(&[("/b.md", Some("src:1")), ("/c.md", None)]);
    assert_eq!(
        item_outcomes(send_batch(app.root(), elsewhere).await).await,
        [(409, Some(ErrorCode::ExternalKeyConflict)), (201, None)]
    );
    let again = keyed_puts(&[("/a.md", Some("src:1"))]);
    assert_eq!(
        item_statuses(send_batch(app.root(), again).await).await,
        [200]
    );
    assert_eq!(
        key_paths(&app).await,
        [("src:1".to_owned(), "/a.md".to_owned())]
    );
}

#[tokio::test]
async fn earlier_items_free_external_keys_for_later_ones() {
    let app = TestApp::spawn().await;
    let seeded = keyed_puts(&[
        ("/old.md", Some("src:old")),
        ("/renamed.md", Some("src:before")),
        ("/x.md", Some("src:x")),
    ]);
    assert_eq!(
        item_statuses(send_batch(app.root(), seeded).await).await,
        [201, 201, 201]
    );

    // A delete frees its file's key for a later put; a put that changes a file's key frees
    // the old one. A put before the delete that frees its key is refused, as if sent alone.
    let json = vec![
        delete_json("/old.md"),
        with_key(put_json("/new.md", "new"), "src:old"),
        with_key(put_json("/renamed.md", "renamed"), "src:after"),
        with_key(put_json("/took.md", "took"), "src:before"),
        with_key(put_json("/y.md", "y"), "src:x"),
        delete_json("/x.md"),
    ];
    let form = BatchForm::new(items_json(json))
        .part("new", "n")
        .part("renamed", "r")
        .part("took", "t")
        .part("y", "y");
    assert_eq!(
        item_outcomes(send_batch(app.root(), form).await).await,
        [
            (204, None),
            (201, None),
            (200, None),
            (201, None),
            (409, Some(ErrorCode::ExternalKeyConflict)),
            (204, None),
        ]
    );
    let expected: Vec<(String, String)> = [
        ("src:after", "/renamed.md"),
        ("src:before", "/took.md"),
        ("src:old", "/new.md"),
    ]
    .iter()
    .map(|(key, path)| ((*key).to_owned(), (*path).to_owned()))
    .collect();
    assert_eq!(key_paths(&app).await, expected);
}

fn with_key(mut put: serde_json::Value, external_key: &str) -> serde_json::Value {
    put["external_key"] = external_key.into();
    put
}

#[tokio::test]
async fn two_items_with_one_key_refuse_the_later() {
    let app = TestApp::spawn().await;
    let key = Uuid::new_v4();
    let form = BatchForm::new(items_json(vec![
        keyed(put_json("/a.md", "a"), key),
        keyed(put_json("/b.md", "b"), key),
    ]))
    .part("a", "a")
    .part("b", "b");
    assert_eq!(
        item_outcomes(send_batch(app.root(), form).await).await,
        [(201, None), (412, Some(ErrorCode::VersionConflict))]
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/b.md'").await,
        0
    );
}

#[tokio::test]
async fn a_key_used_for_another_operation_or_path_is_refused() {
    let app = TestApp::spawn().await;
    let (batch_key, put_key) = (Uuid::new_v4(), Uuid::new_v4());
    let form =
        BatchForm::new(items_json(vec![keyed(put_json("/a.md", "a"), batch_key)])).part("a", "a");
    assert_eq!(
        item_statuses(send_batch(app.root(), form).await).await,
        [201]
    );
    let put = app
        .root()
        .request(Method::PUT, &Actor::file_url("/p.md"))
        .header(IDEMPOTENCY_KEY_HEADER, put_key.to_string())
        .body("p")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);

    let form = BatchForm::new(items_json(vec![
        keyed(put_json("/b.md", "b"), batch_key),
        keyed(delete_json("/a.md"), batch_key),
        keyed(put_json("/q.md", "q"), put_key),
        keyed(delete_json("/p.md"), put_key),
    ]))
    .part("b", "b")
    .part("q", "q");
    let refused = (412, Some(ErrorCode::VersionConflict));
    assert_eq!(
        item_outcomes(send_batch(app.root(), form).await).await,
        [refused, refused, refused, refused]
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path IN ('/a.md', '/p.md', '/b.md', '/q.md')"
        )
        .await,
        2
    );
}

/// As `PUT` does, a put checks its precondition before the nodes below a new path: an
/// `if_match` on a free path is 412 even when an unreadable node sits below it.
#[tokio::test]
async fn a_precondition_answers_before_hidden_nodes_below() {
    let app = TestApp::spawn().await;
    let other = app.root().seed_text("/other.md", "o").await;
    app.root().seed_text("/d.md/hidden-below", "x").await;
    app.db_make_carrier("/d.md/hidden-below", &[("user", "bob", true, true)])
        .await;
    let mut conditional = put_json("/d.md", "d");
    conditional["if_match"] = serde_json::to_value(other.etag.unwrap()).unwrap();
    let form = BatchForm::new(items_json(vec![conditional])).part("d", "d");
    assert_eq!(
        item_outcomes(send_batch(app.user("alice"), form).await).await,
        [(412, Some(ErrorCode::VersionConflict))]
    );
    let single = app
        .user("alice")
        .request(Method::PUT, &Actor::file_url("/d.md"))
        .header("if-match", other_etag_header(&app).await)
        .body("d")
        .send()
        .await
        .unwrap();
    assert_eq!(single.status(), 412, "the single PUT answers the same");
}

async fn other_etag_header(app: &TestApp) -> String {
    let entry: EntryMeta = app.root().stat("/other.md").await.json().await.unwrap();
    entry.etag.unwrap().as_str().to_owned()
}
