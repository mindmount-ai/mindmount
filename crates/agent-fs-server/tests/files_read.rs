mod common;

use agent_fs_proto::error::{ApiError, ErrorCode};
use common::{Actor, TestApp, restrict};
use reqwest::Method;

#[tokio::test]
async fn reads_inline_text_with_headers() {
    let app = TestApp::spawn().await;
    let put = app.root().put_text("/a.md", "hello world").await;
    let etag = put.headers()["etag"].to_str().unwrap().to_owned();

    let response = app.root().get_file("/a.md").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["etag"], etag.as_str());
    assert_eq!(response.headers()["content-type"], "text/markdown");
    assert_eq!(response.headers()["content-length"], "11");
    assert_eq!(response.headers()["accept-ranges"], "bytes");
    assert_eq!(response.text().await.unwrap(), "hello world");

    let not_modified = app
        .root()
        .request(Method::GET, &Actor::file_url("/a.md"))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), 304);
}

#[tokio::test]
async fn serves_ranges_for_inline_and_blob_files() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "hello world").await;
    let partial = app
        .root()
        .request(Method::GET, &Actor::file_url("/a.md"))
        .header("range", "bytes=6-10")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(partial.headers()["content-range"], "bytes 6-10/11");
    assert_eq!(partial.text().await.unwrap(), "world");

    let data: Vec<u8> = (0..400_000_u32).map(|i| (i % 251) as u8).collect();
    app.root()
        .request(Method::PUT, &Actor::file_url("/b.bin"))
        .body(data.clone())
        .send()
        .await
        .unwrap();
    let full = app.root().get_file("/b.bin").await.bytes().await.unwrap();
    assert_eq!(full.as_ref(), data.as_slice());
    let tail = app
        .root()
        .request(Method::GET, &Actor::file_url("/b.bin"))
        .header("range", "bytes=-10")
        .send()
        .await
        .unwrap();
    assert_eq!(tail.status(), 206);
    assert_eq!(
        tail.bytes().await.unwrap().as_ref(),
        &data[data.len() - 10..]
    );
}

#[tokio::test]
async fn presigned_redirect_only_for_blobs() {
    let app = TestApp::spawn().await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/b.bin"))
        .body(vec![0xff_u8; 300_000])
        .send()
        .await
        .unwrap();
    app.root().put_text("/a.md", "inline body").await;
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let get = |path: &str| {
        no_redirect
            .get(app.url(&format!("{}?redirect=presigned", Actor::file_url(path))))
            .header("x-agent-fs-tenant", &app.tenant)
            .send()
    };
    let blob = get("/b.bin").await.unwrap();
    assert_eq!(blob.status(), 302);
    assert!(
        blob.headers()["location"]
            .to_str()
            .unwrap()
            .contains("X-Amz-Signature")
    );
    let inline = get("/a.md").await.unwrap();
    assert_eq!(inline.status(), 200);
    assert_eq!(inline.text().await.unwrap(), "inline body");
}

#[tokio::test]
async fn head_returns_headers_without_body() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "hello").await;
    let response = app
        .root()
        .request(Method::HEAD, &Actor::file_url("/a.md"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-length"], "5");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn missing_folder_and_unreadable_paths() {
    let app = TestApp::spawn().await;
    assert_eq!(app.root().get_file("/missing.md").await.status(), 404);
    app.make_carrier("/dir", &[("user", "bob", true, true)])
        .await;
    let folder = app.root().get_file("/dir").await;
    assert_eq!(folder.status(), 409);
    app.root().put_text("/dir/x.md", "x").await;
    assert_eq!(app.user("alice").get_file("/dir/x.md").await.status(), 404);
}

#[tokio::test]
async fn implicit_folders_are_a_directory_only_to_callers_who_can_see_below_them() {
    let app = TestApp::spawn().await;
    app.make_carrier("/shared", &[("user", "alice", true, false)])
        .await;
    app.make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.root().put_text("/shared/sub/x.md", "x").await;
    app.root().put_text("/private/sub/x.md", "x").await;

    let visible = app.user("alice").get_file("/shared/sub").await;
    assert_eq!(visible.status(), 409);
    let hidden = app.user("alice").get_file("/private/sub").await;
    assert_eq!(hidden.status(), 404);
    let head = app
        .user("alice")
        .request(Method::HEAD, &Actor::file_url("/shared/sub"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 409);
}

#[tokio::test]
async fn small_content_with_nul_round_trips() {
    let app = TestApp::spawn().await;
    let written = app
        .root()
        .request(Method::PUT, &Actor::file_url("/nul.bin"))
        .body(b"a\0b".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(written.status(), 201);
    let read = app.root().get_file("/nul.bin").await;
    assert_eq!(read.headers()["content-length"], "3");
    assert_eq!(read.bytes().await.unwrap().as_ref(), b"a\0b");
}

#[tokio::test]
async fn reads_through_a_file_link() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real.md", "target").await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/alias.md', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/real.md'), false,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    assert_eq!(
        app.root().get_file("/alias.md").await.text().await.unwrap(),
        "target"
    );
}

/// A folder link `<carrier_path>/l` to `/shared`, inheriting the carrier at `carrier_path`.
async fn link_to_shared(app: &TestApp, carrier_path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '{carrier_path}/l', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/shared'),
                true, id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '{carrier_path}'"
    ))
    .await;
}

/// `/shared/sub` is implicit and has a descendant alice can read.
async fn share_folder_with_alice(app: &TestApp) {
    app.make_carrier("/shared", &[("user", "alice", true, false)])
        .await;
    app.make_carrier("/shared/sub/d", &[("user", "alice", true, false)])
        .await;
}

#[tokio::test]
async fn a_hidden_link_never_reveals_a_folder_behind_it() {
    let app = TestApp::spawn().await;
    share_folder_with_alice(&app).await;
    app.make_carrier("/hid", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/pub", &[("user", "alice", true, false)])
        .await;
    link_to_shared(&app, "/hid").await;
    link_to_shared(&app, "/pub").await;

    let hidden = app.user("alice").get_file("/hid/l/sub").await;
    assert_eq!(hidden.status(), 404);
    let body: serde_json::Value = hidden.json().await.unwrap();
    assert_eq!(body["path"], "/hid/l/sub");

    let visible = app.user("alice").get_file("/pub/l/sub").await;
    assert_eq!(visible.status(), 409);
    let body: serde_json::Value = visible.json().await.unwrap();
    assert_eq!(body["path"], "/pub/l/sub");
}

#[tokio::test]
async fn a_hidden_link_outside_the_token_paths_answers_not_found() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    share_folder_with_alice(&app).await;
    app.make_carrier("/hid", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/pub", &[("user", "alice", true, false)])
        .await;
    link_to_shared(&app, "/hid").await;
    link_to_shared(&app, "/pub").await;
    let get = |token: String, path: &'static str| {
        let url = app.url(&Actor::file_url(path));
        let client = app.client.clone();
        async move { client.get(url).bearer_auth(token).send().await.unwrap() }
    };

    let narrow = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/hid"]));
    assert_eq!(get(narrow, "/hid/l/sub").await.status(), 404);
    let wide = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/pub", "/shared"]));
    assert_eq!(get(wide, "/pub/l/sub").await.status(), 409);
}

fn etag_header(response: &reqwest::Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_owned()
}

async fn read_with(
    app: &TestApp,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
) -> reqwest::Response {
    let mut builder = app.root().request(method, &Actor::file_url(path));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.send().await.unwrap()
}

#[tokio::test]
async fn if_match_on_a_read_serves_only_the_version_it_names() {
    let app = TestApp::spawn().await;
    let etag = etag_header(&app.root().put_text("/r.md", "0123456789").await);

    let current = read_with(&app, Method::GET, "/r.md", &[("if-match", &etag)]).await;
    assert_eq!(current.status(), 200);
    let any = read_with(&app, Method::GET, "/r.md", &[("if-match", "*")]).await;
    assert_eq!(any.status(), 200);
    let ranged = read_with(
        &app,
        Method::GET,
        "/r.md",
        &[("if-match", &etag), ("range", "bytes=2-4")],
    )
    .await;
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.text().await.unwrap(), "234");

    app.root().put_text("/r.md", "changed").await;
    for headers in [
        vec![("if-match", etag.as_str())],
        vec![("if-match", etag.as_str()), ("range", "bytes=0-1")],
    ] {
        let stale = read_with(&app, Method::GET, "/r.md", &headers).await;
        assert_eq!(stale.status(), 412, "{headers:?}");
        let error: ApiError = stale.json().await.unwrap();
        assert_eq!(error.code, ErrorCode::VersionConflict);
    }
    let stale_head = read_with(&app, Method::HEAD, "/r.md", &[("if-match", &etag)]).await;
    assert_eq!(stale_head.status(), 412);
}

#[tokio::test]
async fn if_match_on_a_missing_or_hidden_file_answers_like_without_it() {
    let app = TestApp::spawn().await;
    let stale = "\"00000000-0000-0000-0000-000000000000:1\"";
    let missing = read_with(&app, Method::GET, "/nope.md", &[("if-match", stale)]).await;
    assert_eq!(missing.status(), 404);

    app.root().put_text("/private/s.md", "x").await;
    restrict(&app, "/private", "bob").await;
    let hidden = app
        .user("alice")
        .request(Method::GET, &Actor::file_url("/private/s.md"))
        .header("if-match", stale)
        .send()
        .await
        .unwrap();
    assert_eq!(hidden.status(), 404);
}
