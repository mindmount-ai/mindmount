use crate::common;

use common::{Actor, TestApp, count};
use reqwest::Method;

#[tokio::test]
async fn deletes_a_file_and_audits_it() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    assert_eq!(app.root().delete_file("/a.md").await.status(), 204);
    assert_eq!(app.root().get_file("/a.md").await.status(), 404);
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
    app.root().put_text("/a.md", "x").await;
    let response = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/a.md"))
        .header("if-match", format!("\"{}:5\"", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 412);
}

#[tokio::test]
async fn folders_links_and_permissions() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/dir", &[("tenant", "*", true, true)])
        .await;
    assert_eq!(app.root().delete_file("/dir").await.status(), 409);

    app.root().put_text("/real.md", "x").await;
    app.db_insert_link("/alias.md", "/real.md", false).await;
    assert_eq!(app.root().delete_file("/alias.md").await.status(), 400);

    assert_eq!(
        app.user("alice")
            .scope("fs:read")
            .delete_file("/real.md")
            .await
            .status(),
        403
    );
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
    app.root().put_text("/conv/c1/t.md", "x").await;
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
    assert_eq!(app.root().delete_file("/nope.md").await.status(), 404);

    app.root().put_text("/secret/x.md", "x").await;
    app.db_make_carrier("/secret", &[("user", "bob", true, true)])
        .await;
    assert_eq!(
        app.user("alice").delete_file("/secret/x.md").await.status(),
        404
    );
    assert_eq!(app.user("alice").delete_file("/secret").await.status(), 404);
    assert_eq!(app.root().get_file("/secret/x.md").await.status(), 200);

    app.root().put_text("/folder/y.md", "y").await;
    assert_eq!(app.root().delete_file("/folder").await.status(), 409);
}
