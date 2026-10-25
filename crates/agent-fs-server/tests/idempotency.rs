//! A write retried with its `Idempotency-Key` after a lost response gets the first attempt's
//! result instead of a precondition failure, and the write happens once.

mod common;

use agent_fs_proto::api::{MoveRequest, MoveResponse};
use agent_fs_proto::types::EntryMeta;
use agent_fs_proto::wire::IDEMPOTENCY_KEY_HEADER;
use common::{Actor, TestApp, count, etag_of, p, restrict};
use reqwest::{Method, RequestBuilder, Response};
use uuid::Uuid;

fn keyed(builder: RequestBuilder, key: Uuid) -> RequestBuilder {
    builder.header(IDEMPOTENCY_KEY_HEADER, key.to_string())
}

async fn put_if_match(
    actor: &Actor<'_>,
    path: &str,
    etag: &str,
    body: &str,
    key: Uuid,
) -> Response {
    keyed(
        actor
            .request(Method::PUT, &Actor::file_url(path))
            .header("if-match", etag)
            .body(body.to_owned()),
        key,
    )
    .send()
    .await
    .unwrap()
}

async fn delete_if_match(actor: &Actor<'_>, path: &str, etag: &str, key: Uuid) -> Response {
    keyed(
        actor
            .request(Method::DELETE, &Actor::file_url(path))
            .header("if-match", etag),
        key,
    )
    .send()
    .await
    .unwrap()
}

async fn move_keyed(actor: &Actor<'_>, from: &str, to: &str, key: Uuid) -> Response {
    move_with(actor, from, to, false, key).await
}

async fn move_with(
    actor: &Actor<'_>,
    from: &str,
    to: &str,
    overwrite: bool,
    key: Uuid,
) -> Response {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite,
        target_if_match: None,
    };
    keyed(actor.request(Method::POST, "/v1/move").json(&body), key)
        .send()
        .await
        .unwrap()
}

async fn put_keyed(actor: &Actor<'_>, path: &str, body: &str, key: Uuid) -> Response {
    keyed(
        actor
            .request(Method::PUT, &Actor::file_url(path))
            .body(body.to_owned()),
        key,
    )
    .send()
    .await
    .unwrap()
}

#[tokio::test]
async fn a_retried_unconditional_put_replays_the_first_result() {
    let app = TestApp::spawn().await;
    let key = Uuid::new_v4();
    let first = put_keyed(&app.root(), "/u.md", "x", key).await;
    assert_eq!(first.status(), 201);
    let retry = put_keyed(&app.root(), "/u.md", "x", key).await;
    assert_eq!(retry.status(), 201);
    assert_eq!(etag_of(&retry), etag_of(&first));
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/u.md'").await,
        1
    );
}

#[tokio::test]
async fn a_retried_overwriting_move_replays_the_move() {
    let app = TestApp::spawn().await;
    app.root().put_text("/src.md", "new").await;
    app.root().put_text("/dst.md", "old").await;
    let key = Uuid::new_v4();
    let first = move_with(&app.root(), "/src.md", "/dst.md", true, key).await;
    assert_eq!(first.status(), 200);
    let first: MoveResponse = first.json().await.unwrap();
    let retry = move_with(&app.root(), "/src.md", "/dst.md", true, key).await;
    assert_eq!(retry.status(), 200);
    let replayed: MoveResponse = retry.json().await.unwrap();
    assert_eq!((replayed.to, replayed.moved), (first.to, first.moved));
    let content = app.root().get_file("/dst.md").await.text().await.unwrap();
    assert_eq!(content, "new");
}

#[tokio::test]
async fn a_delete_key_reused_for_another_path_or_operation_is_refused() {
    let app = TestApp::spawn().await;
    let a = etag_of(&app.root().put_text("/a.md", "x").await);
    let b = etag_of(&app.root().put_text("/b.md", "x").await);
    let key = Uuid::new_v4();
    assert_eq!(
        delete_if_match(&app.root(), "/a.md", &a, key)
            .await
            .status(),
        204
    );

    let other_delete = delete_if_match(&app.root(), "/b.md", &b, key).await;
    assert_eq!(other_delete.status(), 412);
    assert_eq!(app.root().get_file("/b.md").await.status(), 200);

    let put = put_keyed(&app.root(), "/a.md", "y", key).await;
    assert_eq!(put.status(), 412);
    assert_eq!(app.root().get_file("/a.md").await.status(), 404);
}

#[tokio::test]
async fn a_retried_put_replays_the_first_result_and_writes_once() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.root().put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();

    let first = put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    assert_eq!(first.status(), 200);
    let first_etag = etag_of(&first);
    let first_entry: EntryMeta = first.json().await.unwrap();

    let retry = put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    assert_eq!(retry.status(), 200);
    assert_eq!(etag_of(&retry), first_etag);
    let retry_entry: EntryMeta = retry.json().await.unwrap();
    assert_eq!(retry_entry.etag, first_entry.etag);
    assert_eq!(retry_entry.version, Some(2));
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE path = '/k.md'").await,
        2
    );
}

#[tokio::test]
async fn a_retried_exclusive_create_replays_201() {
    let app = TestApp::spawn().await;
    let key = Uuid::new_v4();
    let create = || {
        keyed(
            app.root()
                .request(Method::PUT, &Actor::file_url("/new.md"))
                .header("if-none-match", "*")
                .body("x"),
            key,
        )
        .send()
    };
    let first = create().await.unwrap();
    assert_eq!(first.status(), 201);
    let retry = create().await.unwrap();
    assert_eq!(retry.status(), 201);
    assert_eq!(etag_of(&retry), etag_of(&first));
}

#[tokio::test]
async fn a_retried_delete_replays_204() {
    let app = TestApp::spawn().await;
    let etag = etag_of(&app.root().put_text("/d.md", "x").await);
    let key = Uuid::new_v4();
    assert_eq!(
        delete_if_match(&app.root(), "/d.md", &etag, key)
            .await
            .status(),
        204
    );
    assert_eq!(
        delete_if_match(&app.root(), "/d.md", &etag, key)
            .await
            .status(),
        204
    );
    let without_key = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/d.md"))
        .send()
        .await
        .unwrap();
    assert_eq!(without_key.status(), 404);
}

#[tokio::test]
async fn a_retried_conditional_overwriting_move_replays_the_move() {
    let app = TestApp::spawn().await;
    app.root().put_text("/src.md", "new").await;
    app.root().put_text("/dst.md", "old").await;
    let target_etag = etag_of(&app.root().get_file("/dst.md").await);
    let body = MoveRequest {
        from: p("/src.md"),
        to: p("/dst.md"),
        overwrite: true,
        target_if_match: Some(target_etag),
    };
    let key = Uuid::new_v4();
    let send = || {
        keyed(
            app.root().request(Method::POST, "/v1/move").json(&body),
            key,
        )
        .send()
    };
    let first = send().await.unwrap();
    assert_eq!(first.status(), 200);
    let first: MoveResponse = first.json().await.unwrap();
    let retry = send().await.unwrap();
    assert_eq!(retry.status(), 200);
    let replayed: MoveResponse = retry.json().await.unwrap();
    assert_eq!((replayed.to, replayed.moved), (first.to, first.moved));
    let content = app.root().get_file("/dst.md").await.text().await.unwrap();
    assert_eq!(content, "new");
}

#[tokio::test]
async fn a_retried_move_replays_the_move() {
    let app = TestApp::spawn().await;
    app.root().put_text("/from.md", "x").await;
    let key = Uuid::new_v4();
    let first: MoveResponse = move_keyed(&app.root(), "/from.md", "/to.md", key)
        .await
        .json()
        .await
        .unwrap();
    let retry = move_keyed(&app.root(), "/from.md", "/to.md", key).await;
    assert_eq!(retry.status(), 200);
    let replayed: MoveResponse = retry.json().await.unwrap();
    assert_eq!((replayed.to, replayed.moved), (first.to, first.moved));
}

#[tokio::test]
async fn a_key_names_one_operation() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.root().put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();
    let first = put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    let first_etag = etag_of(&first);
    // An unconditional write that would succeed is refused and answered with the first result.
    let reused = keyed(
        app.root()
            .request(Method::PUT, &Actor::file_url("/k.md"))
            .body("v3"),
        key,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(reused.status(), 200);
    assert_eq!(etag_of(&reused), first_etag);
    let content = app.root().get_file("/k.md").await.text().await.unwrap();
    assert_eq!(content, "v2");
}

#[tokio::test]
async fn a_key_reused_for_another_path_is_refused_without_a_replay() {
    let app = TestApp::spawn().await;
    let alice = app.user("alice");
    let base = etag_of(&alice.put_text("/private/k.md", "v1").await);
    let key = Uuid::new_v4();
    assert_eq!(
        put_if_match(&alice, "/private/k.md", &base, "v2", key)
            .await
            .status(),
        200
    );
    restrict(&app, "/private", "bob").await;
    let elsewhere = keyed(
        alice
            .request(Method::PUT, &Actor::file_url("/open.md"))
            .body("x"),
        key,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(elsewhere.status(), 412);
    assert_eq!(app.root().get_file("/open.md").await.status(), 404);

    let moved = move_keyed(&alice, "/open.md", "/moved.md", key).await;
    assert_eq!(moved.status(), 404);
}

#[tokio::test]
async fn another_principal_or_tenant_never_replays_a_key() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.user("alice").put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();
    assert_eq!(
        put_if_match(&app.user("alice"), "/k.md", &base, "v2", key)
            .await
            .status(),
        200
    );
    assert_eq!(
        put_if_match(&app.user("bob"), "/k.md", &base, "v2", key)
            .await
            .status(),
        412
    );

    let other = TestApp::spawn().await;
    other.root().put_text("/k.md", "v1").await;
    assert_eq!(
        put_if_match(&other.root(), "/k.md", &base, "v2", key)
            .await
            .status(),
        412
    );
}

#[tokio::test]
async fn a_replay_never_answers_for_a_put_the_caller_can_no_longer_see() {
    let app = TestApp::spawn().await;
    let alice = app.user("alice");
    let base = etag_of(&alice.put_text("/private/k.md", "v1").await);
    let key = Uuid::new_v4();
    assert_eq!(
        put_if_match(&alice, "/private/k.md", &base, "v2", key)
            .await
            .status(),
        200
    );
    restrict(&app, "/private", "bob").await;
    let retry = put_if_match(&alice, "/private/k.md", &base, "v2", key).await;
    assert_eq!(retry.status(), 404);
    assert!(retry.headers().get("etag").is_none());
}

#[tokio::test]
async fn a_replay_never_answers_for_a_delete_the_caller_can_no_longer_see() {
    let app = TestApp::spawn().await;
    let alice = app.user("alice");
    let etag = etag_of(&alice.put_text("/private/d.md", "x").await);
    app.root().put_text("/private/other.md", "x").await;
    let key = Uuid::new_v4();
    assert_eq!(
        delete_if_match(&alice, "/private/d.md", &etag, key)
            .await
            .status(),
        204
    );
    restrict(&app, "/private", "bob").await;
    assert_eq!(
        delete_if_match(&alice, "/private/d.md", &etag, key)
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn a_replay_never_answers_for_a_move_the_caller_can_no_longer_see() {
    let app = TestApp::spawn().await;
    let alice = app.user("alice");
    alice.put_text("/private/a.md", "x").await;
    let key = Uuid::new_v4();
    assert_eq!(
        move_keyed(&alice, "/private/a.md", "/private/b.md", key)
            .await
            .status(),
        200
    );
    restrict(&app, "/private", "bob").await;
    assert_eq!(
        move_keyed(&alice, "/private/a.md", "/private/b.md", key)
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn an_expired_key_is_not_replayed() {
    let app = TestApp::spawn().await;
    let base = etag_of(&app.root().put_text("/k.md", "v1").await);
    let key = Uuid::new_v4();
    put_if_match(&app.root(), "/k.md", &base, "v2", key).await;
    app.owner_sql(
        "UPDATE idempotency_keys SET created_at = now() - interval '2 days' WHERE tenant_id = $1",
    )
    .await;
    assert_eq!(
        put_if_match(&app.root(), "/k.md", &base, "v2", key)
            .await
            .status(),
        412
    );
}

#[tokio::test]
async fn a_malformed_key_is_rejected() {
    let app = TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/k.md"))
        .header(IDEMPOTENCY_KEY_HEADER, "not-a-uuid")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}
