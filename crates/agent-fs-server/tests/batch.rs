mod common;

use agent_fs_proto::api::{
    CreateLinkRequest, PutAnchorRequest, WriteBatchItem, WriteBatchRequest, WriteBatchResponse,
};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;
use common::{Actor, JwtIssuer, TestApp, add_anchor, count};
use reqwest::Method;

const WRITER_SCOPE: &str = "fs:read fs:write";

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

async fn error_of(response: reqwest::Response) -> (u16, String, Option<u64>) {
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap();
    (
        status,
        body["code"].as_str().unwrap().to_owned(),
        body["item_index"].as_u64(),
    )
}

async fn stat(app: &TestApp, path: &str) -> EntryMeta {
    app.root()
        .request(Method::GET, "/v1/stat")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn creates_and_updates_in_one_transaction() {
    let app = TestApp::spawn().await;
    app.root().put_text("/kb/existing.md", "old").await;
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
    assert_eq!(written.items[1].version, Some(2));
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
    app.root().put_text("/x.md", "x").await;
    let mut stale = item("/x.md", "y");
    stale.if_version = Some(9);
    let (status, code, index) =
        error_of(batch(&app, vec![item("/new.md", "n"), stale]).await).await;
    assert_eq!(
        (status, code.as_str(), index),
        (412, "version_conflict", Some(1))
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/new.md'").await,
        0
    );
}

#[tokio::test]
async fn validation_errors_name_the_item() {
    let app = TestApp::spawn().await;
    let (_, code, index) =
        error_of(batch(&app, vec![item("/a.md", "x"), item("/a.md/b.md", "y")]).await).await;
    assert_eq!((code.as_str(), index), ("is_a_directory", Some(0)));
    let (_, code, index) =
        error_of(batch(&app, vec![item("/d.md", "x"), item("/d.md", "y")]).await).await;
    assert_eq!((code.as_str(), index), ("invalid_request", Some(1)));
    let huge = "x".repeat(300 * 1024);
    let (status, _, index) = error_of(batch(&app, vec![item("/big.md", &huge)]).await).await;
    assert_eq!((status, index), (413, Some(0)));
    let (status, code, index) =
        error_of(batch(&app, vec![item("/ok.md", "x"), item("/nul.md", "a\0b")]).await).await;
    assert_eq!(
        (status, code.as_str(), index),
        (400, "invalid_request", Some(1))
    );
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
        let (status, code, index) =
            error_of(batch(&app, vec![item("/ok.md", "x"), invalid]).await).await;
        assert_eq!(
            (status, code.as_str(), index),
            (400, "invalid_request", Some(1))
        );
    }
    let mut big_metadata = item("/k.md", "x");
    big_metadata.metadata = Some(serde_json::json!({"k": "v".repeat(8 * 1024)}));
    let (status, _, index) = error_of(batch(&app, vec![big_metadata]).await).await;
    assert_eq!((status, index), (413, Some(0)));
}

#[tokio::test]
async fn resolution_errors_name_the_item() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f.md", "x").await;
    let (status, code, index) =
        error_of(batch(&app, vec![item("/ok.md", "x"), item("/f.md/x.md", "y")]).await).await;
    assert_eq!(
        (status, code.as_str(), index),
        (409, "not_a_directory", Some(1))
    );
}

#[tokio::test]
async fn a_hidden_file_ancestor_is_not_found_at_the_item() {
    let app = TestApp::spawn().await;
    app.root().put_text("/p/f.md", "x").await;
    app.make_carrier("/p/f.md", &[("user", "bob", true, true)])
        .await;
    let (status, code, index) = error_of(
        batch_as(
            app.user("alice"),
            vec![item("/ok.md", "x"), item("/p/f.md/x", "y")],
        )
        .await,
    )
    .await;
    assert_eq!((status, code.as_str(), index), (404, "not_found", Some(1)));
}

#[tokio::test]
async fn hidden_content_below_a_new_path_is_not_found_at_the_item() {
    let app = TestApp::spawn().await;
    app.root().put_text("/d.md/x", "x").await;
    app.make_carrier("/d.md/x", &[("user", "bob", true, true)])
        .await;
    let (status, code, index) = error_of(
        batch_as(
            app.user("alice"),
            vec![item("/ok.md", "x"), item("/d.md", "y")],
        )
        .await,
    )
    .await;
    assert_eq!((status, code.as_str(), index), (404, "not_found", Some(1)));
    let (status, code, _) =
        error_of(batch_as(app.user("bob"), vec![item("/d.md", "y")]).await).await;
    assert_eq!((status, code.as_str()), (409, "is_a_directory"));
}

#[tokio::test]
async fn folders_answer_like_a_put_does() {
    let app = TestApp::spawn().await;
    app.root().put_text("/vault/s.md", "x").await;
    add_anchor(&app, "/anchored").await;
    app.make_carrier("/vault", &[("user", "bob", true, false)])
        .await;
    for (folder, actor, expected) in [
        ("/anchored", app.root(), 409),
        ("/vault", app.user("bob"), 409),
        ("/vault", app.user("alice"), 404),
    ] {
        let (status, _, index) = error_of(batch_as(actor, vec![item(folder, "x")]).await).await;
        assert_eq!((status, index), (expected, Some(0)), "{folder}");
    }
}

#[tokio::test]
async fn items_that_nest_through_a_link_are_rejected() {
    let app = TestApp::spawn().await;
    add_anchor(&app, "/target").await;
    app.root().put_text("/target/existing.md", "x").await;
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

    let (status, code, index) = error_of(
        batch(
            &app,
            vec![item("/alias/new", "a"), item("/target/new/child", "b")],
        )
        .await,
    )
    .await;
    assert_eq!(
        (status, code.as_str(), index),
        (409, "is_a_directory", Some(0))
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/target/new%'"
        )
        .await,
        0
    );

    let (status, code, index) = error_of(
        batch(
            &app,
            vec![item("/alias/same.md", "a"), item("/target/same.md", "b")],
        )
        .await,
    )
    .await;
    assert_eq!(
        (status, code.as_str(), index),
        (400, "invalid_request", Some(1))
    );
}

#[tokio::test]
async fn a_key_claimed_by_a_concurrent_write_is_an_external_key_conflict() {
    let app = TestApp::spawn().await;
    app.root().put_text("/seed.md", "x").await;
    let tenant = app.tenant_uuid().await;

    // A concurrent writer inserts the key without committing: the batch's precheck cannot see
    // it, and the batch's insert then waits on the unique index until the writer commits.
    let mut racer = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT tenant_id, '/other.md', 'file', id, 'src:race', 'x', sha256('x'::bytea), 1, 'racer', 'racer'
         FROM nodes WHERE path = '/'",
    )
    .execute(&mut *racer)
    .await
    .unwrap();
    let commit_later = async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        racer.commit().await.unwrap();
    };
    let mut keyed = item("/kb/x.md", "x");
    keyed.external_key = Some("src:race".into());
    let (response, ()) = tokio::join!(
        batch(&app, vec![item("/kb/plain.md", "p"), keyed]),
        commit_later
    );

    let (status, code, index) = error_of(response).await;
    assert_eq!(
        (status, code.as_str(), index),
        (409, "external_key_conflict", Some(1))
    );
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
    let (status, code, index) = error_of(batch(&app, vec![moved]).await).await;
    assert_eq!(
        (status, code.as_str(), index),
        (409, "external_key_conflict", Some(0))
    );
}

#[tokio::test]
async fn acl_links_and_snapshots_apply_per_item() {
    let app = TestApp::spawn().await;
    add_anchor(&app, "/projects/p-1").await;
    app.root().put_text("/projects/p-1/t.md", "x").await;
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
    let anchor = PutAnchorRequest {
        path: FsPath::parse("/kept").unwrap(),
        snapshots: Some(true),
    };
    app.root()
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor)
        .send()
        .await
        .unwrap();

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

    let reader = batch_as(app.user("alice").scope("fs:read"), vec![item("/r.md", "x")]).await;
    assert_eq!(reader.status(), 403);
}

#[tokio::test]
async fn a_hidden_link_does_not_write_or_reveal_its_target() {
    let app = TestApp::spawn().await;
    add_anchor(&app, "/shared").await;
    app.root().put_text("/shared/f.md", "keep me").await;
    app.make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.add_link("/private/alias", "/shared", true).await;
    app.add_link("/private/file-alias.md", "/shared/f.md", false)
        .await;

    for path in ["/private/alias/f.md", "/private/file-alias.md"] {
        let (status, code, index) = error_of(
            batch_as(
                app.user("alice"),
                vec![item("/ok.md", "x"), item(path, "overwritten")],
            )
            .await,
        )
        .await;
        assert_eq!(
            (status, code.as_str(), index),
            (404, "not_found", Some(1)),
            "{path}"
        );
    }
    assert_eq!(stat(&app, "/shared/f.md").await.version, Some(1));
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/ok.md'").await,
        0
    );
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_batches() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", WRITER_SCOPE, None);
    let scoped = issuer.token(&app.tenant, "scoped", WRITER_SCOPE, Some(&["/a"]));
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
    add_anchor(&app, "/outside").await;
    app.add_link("/a/out", "/outside", true).await;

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
        let (status, code, index) = error_of(attempt(refused).await.unwrap()).await;
        assert_eq!(
            (status, code.as_str(), index),
            (403, "forbidden", Some(1)),
            "{refused}"
        );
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
    assert_eq!(untouched.version, Some(1));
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
    app.root().put_text("/e.md", "small").await;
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
    let (status, code, _) = error_of(response).await;
    assert_eq!((status, code.as_str()), (400, "invalid_request"));
}
