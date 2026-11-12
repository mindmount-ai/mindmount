use crate::common;

use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp, count};
use mindmount_proto::api::{EditRequest, SetMetadataRequest, TenantSettings};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::Version;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use reqwest::Method;

fn edit(
    path: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    if_version: Option<i64>,
) -> EditRequest {
    EditRequest {
        path: FsPath::parse(path).unwrap(),
        old: old.into(),
        new: new.into(),
        replace_all,
        if_version: if_version.map(Version::new),
    }
}

async fn send(actor: Actor<'_>, body: &EditRequest) -> reqwest::Response {
    actor.edit(body).await
}

#[tokio::test]
async fn replaces_exactly_one_occurrence() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "alpha beta gamma").await;
    let response = send(app.root(), &edit("/a.md", "beta", "BETA", false, None)).await;
    assert_eq!(response.status(), 200);
    assert!(response.headers().contains_key("etag"));
    assert_eq!(
        response.json::<EntryMeta>().await.unwrap().version,
        Some(Version::new(2))
    );
    assert_eq!(
        app.root().get_file("/a.md").await.text().await.unwrap(),
        "alpha BETA gamma"
    );
}

#[tokio::test]
async fn ambiguity_absence_and_stale_versions_fail() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x y x").await;
    common::assert_refused(
        send(app.root(), &edit("/a.md", "x", "z", false, None)).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        send(app.root(), &edit("/a.md", "nope", "z", false, None)).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        send(app.root(), &edit("/a.md", "", "z", false, None)).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        send(app.root(), &edit("/a.md", "y", "z", false, Some(99))).await,
        412,
        ErrorCode::VersionConflict,
    )
    .await;
    assert_eq!(
        send(app.root(), &edit("/a.md", "x", "z", true, Some(1)))
            .await
            .status(),
        200
    );
    assert_eq!(
        app.root().get_file("/a.md").await.text().await.unwrap(),
        "z y z"
    );
}

#[tokio::test]
async fn new_text_may_not_contain_nul() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "abc").await;
    let response = send(app.root(), &edit("/a.md", "b", "x\0y", false, None)).await;
    common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(
        app.root().get_file("/a.md").await.text().await.unwrap(),
        "abc"
    );
}

#[tokio::test]
async fn edits_blob_stored_text_and_audits_with_snapshot() {
    let app = TestApp::spawn().await;
    let settings = TenantSettings {
        inline_max_bytes: Some(8),
        ..Default::default()
    };
    app.root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    app.anchor("/kept", Some(true)).await;
    app.root()
        .seed_text("/kept/long.md", "a fairly long line of text")
        .await;

    assert_eq!(
        send(
            app.root(),
            &edit("/kept/long.md", "long", "short", false, None)
        )
        .await
        .status(),
        200
    );
    assert_eq!(
        app.root()
            .get_file("/kept/long.md")
            .await
            .text()
            .await
            .unwrap(),
        "a fairly short line of text"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'edit'").await,
        1
    );
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 2);
}

async fn put_bytes(app: &TestApp, path: &str, body: Vec<u8>) {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
}

#[tokio::test]
async fn binary_files_cannot_be_edited() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/b.bin", vec![0xff_u8; 300_000]).await;
    assert!(
        common::stored_content(&app, "/b.bin")
            .await
            .in_object_storage
    );
    let refused = common::assert_refused(
        send(app.root(), &edit("/b.bin", "x", "y", false, None)).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(refused.message, "file is not UTF-8 text");
}

#[tokio::test]
async fn small_binary_files_cannot_be_edited() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/b.bin", vec![0xff_u8, 0xfe, 0x00]).await;
    let stored = common::stored_content(&app, "/b.bin").await;
    assert!(!stored.in_object_storage);
    assert_eq!(stored.is_text, Some(false));
    let refused = common::assert_refused(
        send(app.root(), &edit("/b.bin", "x", "y", false, None)).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(refused.message, "file is not UTF-8 text");
}

#[tokio::test]
async fn folders_answer_like_a_read_does() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d/x.md", "x").await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_insert_anchor("/anchored").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;

    // Root sees all three as folders.
    for folder in ["/d", "/anchored", "/vault"] {
        let response = send(app.root(), &edit(folder, "x", "y", false, None)).await;
        common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
    }
    let hidden = send(app.user("alice"), &edit("/vault", "x", "y", false, None)).await;
    let missing = send(app.user("alice"), &edit("/nothing", "x", "y", false, None)).await;
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    common::assert_refused(missing, 404, ErrorCode::NotFound).await;
}

#[tokio::test]
async fn an_edit_that_would_grow_past_the_cap_is_rejected_before_allocating() {
    let app = TestApp::spawn_with(|config| config.limits.upload.edit_blob_max_bytes = 1_000).await;
    app.root().seed_text("/a.md", &"a".repeat(600)).await;
    let response = send(app.root(), &edit("/a.md", "a", "bb", true, None)).await;
    common::assert_refused(response, 413, ErrorCode::TooLarge).await;
    assert_eq!(
        app.root().get_file("/a.md").await.text().await.unwrap(),
        "a".repeat(600),
        "unchanged"
    );
    assert_eq!(
        send(app.root(), &edit("/a.md", "aa", "b", true, None))
            .await
            .status(),
        200,
        "shrinking is fine"
    );
}

#[tokio::test]
async fn an_edit_follows_a_link_like_a_write() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/real.md", "one two").await;
    app.db_insert_link("/alias.md", "/real.md", false).await;
    let response = send(app.root(), &edit("/alias.md", "two", "2", false, None)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        app.root().get_file("/real.md").await.text().await.unwrap(),
        "one 2"
    );
}

#[tokio::test]
async fn a_hidden_link_neither_edits_nor_reveals_its_target() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/f.md", "keep me").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    app.db_insert_link("/private/file-alias.md", "/shared/f.md", false)
        .await;

    for path in ["/private/alias/f.md", "/private/file-alias.md"] {
        let body = edit(path, "keep", "lose", false, None);
        let response = send(app.user("alice"), &body).await;
        common::assert_refused(response, 404, ErrorCode::NotFound).await;
    }
    assert_eq!(
        app.root()
            .get_file("/shared/f.md")
            .await
            .text()
            .await
            .unwrap(),
        "keep me"
    );
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_edits() {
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
            .post(app.url("/v1/edit"))
            .bearer_auth(&scoped)
            .json(&edit(path, "x", "y", false, None))
            .send()
    };
    for refused in ["/b.md", "/a/out/t.md", "/b.md/x"] {
        let response = attempt(refused).await.unwrap();
        common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    }
    assert_eq!(attempt("/a/f.md").await.unwrap().status(), 200);
    let untouched = app
        .client
        .get(app.url(&Actor::file_url("/outside/t.md")))
        .bearer_auth(&unrestricted)
        .send()
        .await
        .unwrap();
    assert_eq!(untouched.text().await.unwrap(), "x");
}

fn set_metadata(
    path: &str,
    metadata: serde_json::Value,
    if_version: Option<i64>,
) -> SetMetadataRequest {
    SetMetadataRequest {
        path: FsPath::parse(path).unwrap(),
        metadata,
        if_version: if_version.map(Version::new),
    }
}

async fn patch_metadata(actor: Actor<'_>, body: &SetMetadataRequest) -> reqwest::Response {
    actor
        .request(Method::PATCH, "/v1/metadata")
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn stat(app: &TestApp, path: &str) -> EntryMeta {
    app.root().stat(path).await.json().await.unwrap()
}

#[tokio::test]
async fn metadata_patch_replaces_bumps_version_and_audits() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/m.md", "x").await;
    let body = set_metadata("/m.md", serde_json::json!({"tags": ["a"]}), Some(1));
    let response = patch_metadata(app.root(), &body).await;
    assert_eq!(response.status(), 200);
    assert!(response.headers().contains_key("etag"));
    let entry: EntryMeta = response.json().await.unwrap();
    assert_eq!(entry.version, Some(Version::new(2)));
    assert_eq!(entry.metadata.unwrap()["tags"][0], "a");
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'metadata'").await,
        1
    );

    common::assert_refused(
        patch_metadata(app.root(), &body).await,
        412,
        ErrorCode::VersionConflict,
    )
    .await;
}

#[tokio::test]
async fn metadata_must_be_an_object_within_the_size_limit() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/m.md", "x").await;
    for not_an_object in [
        serde_json::json!([1]),
        serde_json::json!("text"),
        serde_json::json!(null),
    ] {
        let body = set_metadata("/m.md", not_an_object, None);
        common::assert_refused(
            patch_metadata(app.root(), &body).await,
            400,
            ErrorCode::InvalidRequest,
        )
        .await;
    }
    let huge = set_metadata(
        "/m.md",
        serde_json::json!({"blob": "x".repeat(100_000)}),
        None,
    );
    common::assert_refused(
        patch_metadata(app.root(), &huge).await,
        413,
        ErrorCode::TooLarge,
    )
    .await;
    assert_eq!(
        stat(&app, "/m.md").await.version,
        Some(Version::new(1)),
        "rejected patches change nothing"
    );
}

#[tokio::test]
async fn metadata_patch_through_a_link_changes_the_target() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/m.md", "x").await;
    app.db_insert_link("/alias.md", "/m.md", false).await;
    let body = set_metadata("/alias.md", serde_json::json!({"k": 1}), None);
    assert_eq!(patch_metadata(app.root(), &body).await.status(), 200);
    assert_eq!(stat(&app, "/m.md").await.metadata.unwrap()["k"], 1);
}

#[tokio::test]
async fn metadata_patch_on_folders_answers_like_a_read_does() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d/x.md", "x").await;
    app.root().seed_text("/vault/s.md", "x").await;
    app.db_insert_anchor("/anchored").await;
    app.db_make_carrier("/vault", &[("user", "bob", true, true)])
        .await;

    for folder in ["/d", "/anchored", "/vault"] {
        let body = set_metadata(folder, serde_json::json!({}), None);
        let response = patch_metadata(app.root(), &body).await;
        common::assert_refused(response, 409, ErrorCode::IsADirectory).await;
    }
    for path in ["/vault", "/nothing"] {
        let body = set_metadata(path, serde_json::json!({}), None);
        let response = patch_metadata(app.user("alice"), &body).await;
        common::assert_refused(response, 404, ErrorCode::NotFound).await;
    }
}

#[tokio::test]
async fn a_hidden_link_does_not_patch_or_reveal_its_target() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/f.md", "keep me").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/private/alias", "/shared", true).await;
    app.db_insert_link("/private/file-alias.md", "/shared/f.md", false)
        .await;

    for path in ["/private/alias/f.md", "/private/file-alias.md"] {
        let body = set_metadata(path, serde_json::json!({"k": 1}), None);
        let response = patch_metadata(app.user("alice"), &body).await;
        common::assert_refused(response, 404, ErrorCode::NotFound).await;
    }
    assert_eq!(
        stat(&app, "/shared/f.md").await.version,
        Some(Version::new(1))
    );
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_metadata_patches() {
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
            .patch(app.url("/v1/metadata"))
            .bearer_auth(&scoped)
            .json(&set_metadata(path, serde_json::json!({"k": 1}), None))
            .send()
    };
    for refused in ["/b.md", "/a/out/t.md", "/b.md/x"] {
        let response = attempt(refused).await.unwrap();
        common::assert_refused(response, 403, ErrorCode::Forbidden).await;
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

/// The upload rule flags only valid UTF-8 as text; a row that breaks that is a server fault,
/// so the edit answers `500` and never panics.
#[tokio::test]
async fn edit_answers_500_for_a_text_row_that_is_not_utf8() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "alpha").await;
    app.owner_sql(
        "UPDATE nodes SET content = '\\xff'::bytea WHERE tenant_id = $1 AND path = '/a.md'",
    )
    .await;
    let response = send(app.root(), &edit("/a.md", "alpha", "beta", false, None)).await;
    assert_eq!(response.status(), 500);
}
