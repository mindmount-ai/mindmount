use crate::common;

use agent_fs_proto::error::ErrorCode;

use common::{Actor, TestApp, count};
use reqwest::Method;

#[tokio::test]
async fn deletes_a_file_and_audits_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x").await;
    assert_eq!(app.root().delete_file("/a.md").await.status(), 204);
    common::assert_refused(app.root().get_file("/a.md").await, 404, ErrorCode::NotFound).await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'delete' AND content_sha256 IS NOT NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn stale_if_match_is_rejected() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x").await;
    let response = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/a.md"))
        .header("if-match", format!("\"{}:5\"", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 412, ErrorCode::VersionConflict).await;
}

#[tokio::test]
async fn deleting_folders_links_and_link_targets() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/dir", &[("tenant", "*", true, true)])
        .await;
    common::assert_refused(
        app.root().delete_file("/dir").await,
        409,
        ErrorCode::IsADirectory,
    )
    .await;

    app.root().seed_text("/real.md", "x").await;
    app.db_insert_link("/alias.md", "/real.md", false).await;
    common::assert_refused(
        app.root().delete_file("/alias.md").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;

    assert_eq!(app.root().delete_file("/real.md").await.status(), 204);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/alias.md'").await,
        0
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'unlink' AND path = '/alias.md'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn deleting_through_a_folder_link_removes_the_target_file() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/conv/c1/t.md", "x").await;
    app.db_make_carrier("/conv/c1", &[("tenant", "*", true, true)])
        .await;
    app.db_insert_link("/me/c1", "/conv/c1", true).await;
    assert_eq!(app.root().delete_file("/me/c1/t.md").await.status(), 204);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/conv/c1/t.md'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn missing_and_hidden_paths_answer_not_found() {
    let app = TestApp::spawn().await;
    common::assert_refused(
        app.root().delete_file("/nope.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    app.root().seed_text("/secret/x.md", "x").await;
    app.db_make_carrier("/secret", &[("user", "bob", true, true)])
        .await;
    common::assert_refused(
        app.user("alice").delete_file("/secret/x.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        app.user("alice").delete_file("/secret").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(app.root().get_file("/secret/x.md").await.status(), 200);

    app.root().seed_text("/folder/y.md", "y").await;
    common::assert_refused(
        app.root().delete_file("/folder").await,
        409,
        ErrorCode::IsADirectory,
    )
    .await;
}
