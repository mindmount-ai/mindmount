use crate::common;

use agent_fs_proto::wire::{CONTEXT_HEADER, EXTERNAL_KEY_HEADER, METADATA_HEADER};
use std::time::Duration;

use agent_fs_proto::types::EntryMeta;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Actor, TestApp, count, env};
use reqwest::Method;

#[tokio::test]
async fn creates_then_updates_with_versions_and_audit() {
    let app = TestApp::spawn().await;
    let created = app.root().put_text("/notes/a.md", "one").await;
    assert_eq!(created.status(), 201);
    let etag = created.headers()["etag"].to_str().unwrap().to_owned();
    let entry: EntryMeta = created.json().await.unwrap();
    assert_eq!(entry.version, Some(1));
    assert_eq!(entry.size_bytes, Some(3));
    assert_eq!(entry.media_type.as_deref(), Some("text/markdown"));

    let updated = app
        .root()
        .request(Method::PUT, &Actor::file_url("/notes/a.md"))
        .header("if-match", etag)
        .body("two!")
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    assert_eq!(updated.json::<EntryMeta>().await.unwrap().version, Some(2));

    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE path = '/notes/a.md'"
        )
        .await,
        2
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'create'").await,
        1
    );
}

#[tokio::test]
async fn preconditions_are_enforced() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    let create_only = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", "*")
        .body("y")
        .send()
        .await
        .unwrap();
    assert_eq!(create_only.status(), 412);
    let stale = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-match", format!("\"{}:99\"", uuid::Uuid::new_v4()))
        .body("y")
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 412);
}

#[tokio::test]
async fn structural_conflicts() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f.md", "x").await;
    let under_file = app.root().put_text("/f.md/child.md", "x").await;
    assert_eq!(under_file.status(), 409);
    assert_eq!(
        under_file.json::<serde_json::Value>().await.unwrap()["code"],
        "not_a_directory"
    );

    app.root().put_text("/dir/inner.md", "x").await;
    let over_folder = app.root().put_text("/dir", "x").await;
    assert_eq!(
        over_folder.json::<serde_json::Value>().await.unwrap()["code"],
        "is_a_directory"
    );
}

#[tokio::test]
async fn structural_errors_do_not_reveal_unreadable_files() {
    let app = TestApp::spawn().await;
    app.root().put_text("/secret.md", "x").await;
    app.db_make_carrier("/secret.md", &[("user", "bob", true, true)])
        .await;
    let hidden = app.user("alice").put_text("/secret.md/x.md", "x").await;
    assert_eq!(
        hidden.status(),
        404,
        "alice must not learn that /secret.md is a file"
    );
    let visible = app.user("bob").put_text("/secret.md/x.md", "x").await;
    assert_eq!(
        visible.json::<serde_json::Value>().await.unwrap()["code"],
        "not_a_directory"
    );
}

#[tokio::test]
async fn implicit_folders_with_only_unreadable_contents_are_not_revealed() {
    let app = TestApp::spawn().await;
    app.root().put_text("/d/hidden.md", "x").await;
    app.db_make_carrier("/d/hidden.md", &[("user", "bob", true, true)])
        .await;
    let hidden = app.user("alice").put_text("/d", "x").await;
    assert_eq!(
        hidden.status(),
        404,
        "alice must not learn that /d has contents"
    );
    let visible = app.user("bob").put_text("/d", "x").await;
    assert_eq!(
        visible.json::<serde_json::Value>().await.unwrap()["code"],
        "is_a_directory"
    );
}

#[tokio::test]
async fn url_paths_are_decoded_exactly_once() {
    let app = TestApp::spawn().await;
    assert_eq!(
        app.root()
            .put_text("/a%20b", "literal percent")
            .await
            .status(),
        201
    );
    assert_eq!(app.root().put_text("/a b", "space").await.status(), 201);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path IN ('/a%20b', '/a b')"
        )
        .await,
        2
    );

    let encoded_slash = app
        .root()
        .request(Method::PUT, "/v1/files/x%2Fy")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(encoded_slash.status(), 400);
    assert_eq!(
        encoded_slash.json::<serde_json::Value>().await.unwrap()["code"],
        "invalid_path"
    );
}

#[tokio::test]
async fn acl_is_enforced_and_files_keep_their_own_acl() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    assert_eq!(
        app.user("alice")
            .put_text("/private/x.md", "x")
            .await
            .status(),
        404
    );
    assert_eq!(
        app.user("alice")
            .scope("fs:read")
            .put_text("/open.md", "x")
            .await
            .status(),
        403
    );

    app.root().put_text("/secret.md", "v1").await;
    app.db_make_carrier("/secret.md", &[("user", "bob", true, true)])
        .await;
    assert_eq!(
        app.user("bob").put_text("/secret.md", "v2").await.status(),
        200
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/secret.md' AND acl_node_id = id"
        )
        .await,
        1
    );
    assert_eq!(
        app.user("alice")
            .put_text("/secret.md", "v3")
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn binary_content_is_stored_once_per_hash() {
    let app = TestApp::spawn().await;
    let bytes = vec![0xff_u8; 300_000];
    for path in ["/bin/a.dat", "/bin/b.dat"] {
        let response = app
            .root()
            .request(Method::PUT, &Actor::file_url(path))
            .header("content-type", "application/octet-stream")
            .body(bytes.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
    }
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 1);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE blob_sha256 IS NOT NULL"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn snapshots_only_where_enabled() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/kept", &[("tenant", "*", true, true)])
        .await;
    app.owner_sql("UPDATE nodes SET snapshots = true WHERE tenant_id = $1 AND path = '/kept'")
        .await;
    app.root().put_text("/kept/a.md", "x").await;
    app.root().put_text("/other/b.md", "x").await;
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 1);
}

#[tokio::test]
async fn metadata_context_and_external_key_are_stored() {
    let app = TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/m.md"))
        .header(METADATA_HEADER, STANDARD.encode(r#"{"source":"drive"}"#))
        .header(CONTEXT_HEADER, STANDARD.encode(r#"{"session_id":"s-1"}"#))
        .header(EXTERNAL_KEY_HEADER, "drive:1")
        .body("x")
        .send()
        .await
        .unwrap();
    let entry: EntryMeta = response.json().await.unwrap();
    assert_eq!(entry.metadata.unwrap()["source"], "drive");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE context->>'session_id' = 's-1'"
        )
        .await,
        1
    );

    let clash = app
        .root()
        .request(Method::PUT, &Actor::file_url("/other.md"))
        .header(EXTERNAL_KEY_HEADER, "drive:1")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(
        clash.json::<serde_json::Value>().await.unwrap()["code"],
        "external_key_conflict"
    );
}

#[tokio::test]
async fn metadata_must_be_a_json_object() {
    let app = TestApp::spawn().await;
    for not_an_object in ["[1,2]", "\"text\"", "42", "null"] {
        let response = app
            .root()
            .request(Method::PUT, &Actor::file_url("/m.md"))
            .header(METADATA_HEADER, STANDARD.encode(not_an_object))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{not_an_object}");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_request",
            "{not_an_object}"
        );
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/m.md'").await,
        0
    );
}

/// The pre-insert lookup cannot see an uncommitted claim on the key, so the unique index
/// decides. The test holds such a claim open until the write is blocked on it.
#[tokio::test]
async fn a_concurrent_external_key_claim_is_a_conflict() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_uuid().await;
    let mut holder = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, created_by, modified_by)
         SELECT $1, '/held', 'dir', acl_node_id, 'drive:race', 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .bind(tenant)
    .execute(&mut *holder)
    .await
    .unwrap();

    let write = app
        .root()
        .request(Method::PUT, &Actor::file_url("/racer.md"))
        .header(EXTERNAL_KEY_HEADER, "drive:race")
        .body("x")
        .send();
    let write = tokio::spawn(write);
    wait_for_blocked_node_insert().await;
    holder.commit().await.unwrap();

    let response = write.await.unwrap().unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "external_key_conflict"
    );
}

async fn wait_for_blocked_node_insert() {
    let admin = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    for _ in 0..200 {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE wait_event_type = 'Lock' AND query LIKE '%INSERT INTO nodes%' AND query LIKE '%external_key%'",
        )
        .fetch_one(&admin)
        .await
        .unwrap();
        if blocked > 0 {
            admin.close().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the write never blocked on the held external key");
}

#[tokio::test]
async fn writes_through_a_folder_link_land_at_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/seed.md", "x").await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '/projects/p-1', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/me/p-1', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/projects/p-1'), true,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    assert_eq!(
        app.root().put_text("/me/p-1/new.md", "x").await.status(),
        201
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/projects/p-1/new.md'"
        )
        .await,
        1
    );
}

/// `/shared` holds the file `f.md`; `/me/l` links to `/shared` and inherits `link_carrier`'s ACL
/// (the root's when `None`).
async fn link_to_shared_file(app: &TestApp, link_carrier: Option<&str>) {
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '/shared', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '/shared/f.md', 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    let carrier_path = link_carrier.unwrap_or("/");
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/me/l', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/shared'), true,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '{carrier_path}'"
    ))
    .await;
}

#[tokio::test]
async fn structural_errors_through_an_unreadable_link_are_not_revealed() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/me", &[("user", "bob", true, true)])
        .await;
    link_to_shared_file(&app, Some("/me")).await;

    let hidden = app.user("alice").put_text("/me/l/f.md/x", "x").await;
    assert_eq!(
        hidden.status(),
        404,
        "alice can read /shared/f.md but not the link that leads to it"
    );
    let visible = app.user("bob").put_text("/me/l/f.md/x", "x").await;
    assert_eq!(
        visible.json::<serde_json::Value>().await.unwrap()["code"],
        "not_a_directory"
    );
}

#[tokio::test]
async fn structural_errors_outside_the_token_paths_are_not_revealed() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    link_to_shared_file(&app, None).await;
    let put_as = |paths: Option<&[&str]>| {
        app.client
            .put(app.url(&Actor::file_url("/me/l/f.md/x")))
            .bearer_auth(issuer.token(&app.tenant, "carol", "fs:read fs:write", paths))
            .body("x")
            .send()
    };

    let restricted = put_as(Some(&["/me"])).await.unwrap();
    let restricted: serde_json::Value = restricted.json().await.unwrap();
    assert_eq!(
        restricted["code"], "forbidden",
        "the readable link leads outside the token's paths, as it would to a free path"
    );
    let unrestricted = put_as(None).await.unwrap();
    assert_eq!(
        unrestricted.json::<serde_json::Value>().await.unwrap()["code"],
        "not_a_directory"
    );
}

#[tokio::test]
async fn external_keys_are_validated() {
    const MAX_EXTERNAL_KEY_BYTES: usize = 512;
    let app = TestApp::spawn().await;
    let put_with_key = |path: &'static str, key: String| {
        app.root()
            .request(Method::PUT, &Actor::file_url(path))
            .header(EXTERNAL_KEY_HEADER, key)
            .body("x")
            .send()
    };

    for invalid in [String::new(), "k".repeat(MAX_EXTERNAL_KEY_BYTES + 1)] {
        let response = put_with_key("/invalid.md", invalid).await.unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_request"
        );
    }
    let longest = put_with_key("/longest.md", "k".repeat(MAX_EXTERNAL_KEY_BYTES))
        .await
        .unwrap();
    assert_eq!(longest.status(), 201);
}

/// Heavy: run with `cargo test -p agent-fs-server --test it files_write:: -- --ignored`.
#[tokio::test]
#[ignore = "uploads 1 GiB"]
async fn one_gib_upload_keeps_memory_bounded() {
    let app = TestApp::spawn().await;
    let before = memory_stats::memory_stats().unwrap().physical_mem;
    let chunk = bytes::Bytes::from(vec![7_u8; 1024 * 1024]);
    let body =
        futures::stream::iter((0..1024).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/big.bin"))
        .body(reqwest::Body::wrap_stream(body))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let after = memory_stats::memory_stats().unwrap().physical_mem;
    assert!(
        after.saturating_sub(before) < 256 * 1024 * 1024,
        "grew by {} bytes",
        after.saturating_sub(before)
    );
}
