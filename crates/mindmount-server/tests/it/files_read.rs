use crate::common;

use common::{Actor, TestApp, etag_of};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::wire::TENANT_HEADER;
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
    app.root().seed_text("/a.md", "hello world").await;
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
    app.root().seed_text("/a.md", "inline body").await;
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let get = |path: &str| {
        no_redirect
            .get(app.url(&format!("{}?redirect=presigned", Actor::file_url(path))))
            .header(TENANT_HEADER, &app.tenant)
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
    app.root().seed_text("/a.md", "hello").await;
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
    common::assert_refused(
        app.root().get_file("/missing.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    app.db_make_carrier("/dir", &[("user", "bob", true, true)])
        .await;
    let folder = app.root().get_file("/dir").await;
    common::assert_refused(folder, 409, ErrorCode::IsADirectory).await;
    app.root().seed_text("/dir/x.md", "x").await;
    common::assert_refused(
        app.user("alice").get_file("/dir/x.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}

#[tokio::test]
async fn implicit_folders_are_a_directory_only_to_callers_who_can_see_below_them() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/shared", &[("user", "alice", true, false)])
        .await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.root().seed_text("/shared/sub/x.md", "x").await;
    app.root().seed_text("/private/sub/x.md", "x").await;

    let visible = app.user("alice").get_file("/shared/sub").await;
    common::assert_refused(visible, 409, ErrorCode::IsADirectory).await;
    let hidden = app.user("alice").get_file("/private/sub").await;
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    let head = app
        .user("alice")
        .request(Method::HEAD, &Actor::file_url("/shared/sub"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 409);
}

const SMALL_BINARY: [u8; 5] = [0x00, 0xff, 0x10, 0x80, 0x00];

async fn put_small_binary(app: &TestApp, path: &str) {
    let written = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(SMALL_BINARY.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(written.status(), 201);
}

async fn get_range(app: &TestApp, path: &str, range: &str) -> reqwest::Response {
    app.root()
        .request(Method::GET, &Actor::file_url(path))
        .header("range", range)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn small_binary_files_are_served_from_postgres() {
    let app = TestApp::spawn().await;
    put_small_binary(&app, "/b.bin").await;

    let stored = common::stored_content(&app, "/b.bin").await;
    assert_eq!(stored.content.as_deref(), Some(SMALL_BINARY.as_slice()));
    assert_eq!(stored.is_text, Some(false));
    assert!(!stored.in_object_storage);
    assert_eq!(common::count(&app, "SELECT count(*) FROM blobs").await, 0);

    let read = app.root().get_file("/b.bin").await;
    assert_eq!(read.status(), 200);
    assert_eq!(read.headers()["content-length"], "5");
    assert_eq!(read.bytes().await.unwrap().as_ref(), SMALL_BINARY);

    let presigned = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(app.url(&format!("{}?redirect=presigned", Actor::file_url("/b.bin"))))
        .header(TENANT_HEADER, &app.tenant)
        .send()
        .await
        .unwrap();
    assert_eq!(presigned.status(), 200);
    assert_eq!(presigned.bytes().await.unwrap().as_ref(), SMALL_BINARY);
}

#[tokio::test]
async fn small_binary_files_serve_ranges_and_head() {
    let app = TestApp::spawn().await;
    put_small_binary(&app, "/b.bin").await;
    assert_eq!(
        common::stored_content(&app, "/b.bin").await.is_text,
        Some(false)
    );

    let middle = get_range(&app, "/b.bin", "bytes=1-2").await;
    assert_eq!(middle.status(), 206);
    assert_eq!(middle.headers()["content-range"], "bytes 1-2/5");
    assert_eq!(middle.bytes().await.unwrap().as_ref(), [0xff, 0x10]);

    let first = get_range(&app, "/b.bin", "bytes=0-0").await;
    assert_eq!(first.status(), 206);
    assert_eq!(first.bytes().await.unwrap().as_ref(), [0x00]);

    let suffix = get_range(&app, "/b.bin", "bytes=-2").await;
    assert_eq!(suffix.status(), 206);
    assert_eq!(suffix.bytes().await.unwrap().as_ref(), [0x80, 0x00]);

    let past_the_end = get_range(&app, "/b.bin", "bytes=3-99").await;
    assert_eq!(past_the_end.status(), 206);
    assert_eq!(past_the_end.headers()["content-range"], "bytes 3-4/5");
    assert_eq!(past_the_end.bytes().await.unwrap().as_ref(), [0x80, 0x00]);

    let head = app
        .root()
        .request(Method::HEAD, &Actor::file_url("/b.bin"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], "5");
    assert!(head.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn reads_through_a_file_link() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/real.md", "target").await;
    app.db_insert_link("/alias.md", "/real.md", false).await;
    assert_eq!(
        app.root().get_file("/alias.md").await.text().await.unwrap(),
        "target"
    );
}

/// A folder link `<carrier_path>/l` to `/shared`, inheriting the carrier at `carrier_path`.
async fn link_to_shared(app: &TestApp, carrier_path: &str) {
    app.db_insert_link(&format!("{carrier_path}/l"), "/shared", true)
        .await;
}

/// `/shared/sub` is implicit and has a descendant alice can read.
async fn share_folder_with_alice(app: &TestApp) {
    app.db_make_carrier("/shared", &[("user", "alice", true, false)])
        .await;
    app.db_make_carrier("/shared/sub/d", &[("user", "alice", true, false)])
        .await;
}

#[tokio::test]
async fn a_hidden_link_never_reveals_a_folder_behind_it() {
    let app = TestApp::spawn().await;
    share_folder_with_alice(&app).await;
    app.db_make_carrier("/hid", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/pub", &[("user", "alice", true, false)])
        .await;
    link_to_shared(&app, "/hid").await;
    link_to_shared(&app, "/pub").await;

    let hidden = app.user("alice").get_file("/hid/l/sub").await;
    let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    assert_eq!(error.path.as_deref(), Some("/hid/l/sub"));

    let visible = app.user("alice").get_file("/pub/l/sub").await;
    let error = common::assert_refused(visible, 409, ErrorCode::IsADirectory).await;
    assert_eq!(error.path.as_deref(), Some("/pub/l/sub"));
}

#[tokio::test]
async fn a_hidden_link_outside_the_token_paths_answers_not_found() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    share_folder_with_alice(&app).await;
    app.db_make_carrier("/hid", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/pub", &[("user", "alice", true, false)])
        .await;
    link_to_shared(&app, "/hid").await;
    link_to_shared(&app, "/pub").await;
    let get = |token: String, path: &'static str| {
        let url = app.url(&Actor::file_url(path));
        let client = app.client.clone();
        async move { client.get(url).bearer_auth(token).send().await.unwrap() }
    };

    let narrow = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/hid"]));
    common::assert_refused(get(narrow, "/hid/l/sub").await, 404, ErrorCode::NotFound).await;
    let wide = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/pub", "/shared"]));
    common::assert_refused(get(wide, "/pub/l/sub").await, 409, ErrorCode::IsADirectory).await;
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
    let etag = etag_of(&app.root().put_text("/r.md", "0123456789").await);

    let current = read_with(&app, Method::GET, "/r.md", &[("if-match", etag.as_str())]).await;
    assert_eq!(current.status(), 200);
    let any = read_with(&app, Method::GET, "/r.md", &[("if-match", "*")]).await;
    assert_eq!(any.status(), 200);
    let ranged = read_with(
        &app,
        Method::GET,
        "/r.md",
        &[("if-match", etag.as_str()), ("range", "bytes=2-4")],
    )
    .await;
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.text().await.unwrap(), "234");

    app.root().seed_text("/r.md", "changed").await;
    for headers in [
        vec![("if-match", etag.as_str())],
        vec![("if-match", etag.as_str()), ("range", "bytes=0-1")],
    ] {
        let stale = read_with(&app, Method::GET, "/r.md", &headers).await;
        assert_eq!(stale.status(), 412, "{headers:?}");
        let error: ApiError = stale.json().await.unwrap();
        assert_eq!(error.code, ErrorCode::VersionConflict);
    }
    let stale_head = read_with(&app, Method::HEAD, "/r.md", &[("if-match", etag.as_str())]).await;
    assert_eq!(stale_head.status(), 412);
}

#[tokio::test]
async fn if_match_on_a_missing_or_hidden_file_answers_like_without_it() {
    let app = TestApp::spawn().await;
    let stale = "\"00000000-0000-0000-0000-000000000000:1\"";
    let missing = read_with(&app, Method::GET, "/nope.md", &[("if-match", stale)]).await;
    common::assert_refused(missing, 404, ErrorCode::NotFound).await;

    app.root().seed_text("/private/s.md", "x").await;
    app.restrict("/private", "bob").await;
    let hidden = app
        .user("alice")
        .request(Method::GET, &Actor::file_url("/private/s.md"))
        .header("if-match", stale)
        .send()
        .await
        .unwrap();
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
}

#[tokio::test]
async fn if_none_match_lists_weak_tags_and_any_answer_304() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/a.md", "x").await);
    for header in [
        etag.as_str().to_owned(),
        format!("W/{}", etag.as_str()),
        format!(r#""other", {}"#, etag.as_str()),
        "*".to_owned(),
    ] {
        let response = app
            .root()
            .request(Method::GET, &Actor::file_url("/a.md"))
            .header("if-none-match", &header)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 304, "If-None-Match: {header}");
    }
    let other = app
        .root()
        .request(Method::GET, &Actor::file_url("/a.md"))
        .header("if-none-match", r#""other""#)
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), 200);
}
