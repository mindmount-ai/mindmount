use crate::common;

use mindmount_proto::api::{GrepLine, GrepOutput, GrepRequest, TenantSettings};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::Version;
use mindmount_proto::wire::{
    CONTEXT_HEADER, EXTERNAL_KEY_HEADER, IDEMPOTENCY_KEY_HEADER, METADATA_HEADER,
};
use mindmount_server::blobs::{BlobKey, tenant_blob_prefix};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Actor, TestApp, count};
use futures::{StreamExt, TryStreamExt};
use mindmount_proto::types::EntryMeta;
use reqwest::Method;
use std::time::{Duration, SystemTime};

#[tokio::test]
async fn creates_then_updates_with_versions_and_audit() {
    let app = TestApp::spawn().await;
    let created = app.root().put_text("/notes/a.md", "one").await;
    assert_eq!(created.status(), 201);
    let etag = created.headers()["etag"].to_str().unwrap().to_owned();
    let entry: EntryMeta = created.json().await.unwrap();
    assert_eq!(entry.version, Some(Version::new(1)));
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
    assert_eq!(
        updated.json::<EntryMeta>().await.unwrap().version,
        Some(Version::new(2))
    );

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
    app.root().seed_text("/a.md", "x").await;
    let create_only = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", "*")
        .body("y")
        .send()
        .await
        .unwrap();
    common::assert_refused(create_only, 412, ErrorCode::VersionConflict).await;
    let stale = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-match", format!("\"{}:99\"", uuid::Uuid::new_v4()))
        .body("y")
        .send()
        .await
        .unwrap();
    common::assert_refused(stale, 412, ErrorCode::VersionConflict).await;
}

#[tokio::test]
async fn structural_conflicts() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f.md", "x").await;
    let under_file = app.root().put_text("/f.md/child.md", "x").await;
    assert_eq!(under_file.status(), 409);
    assert_eq!(
        under_file.json::<serde_json::Value>().await.unwrap()["code"],
        "not_a_directory"
    );

    app.root().seed_text("/dir/inner.md", "x").await;
    let over_folder = app.root().put_text("/dir", "x").await;
    assert_eq!(
        over_folder.json::<serde_json::Value>().await.unwrap()["code"],
        "is_a_directory"
    );
}

#[tokio::test]
async fn implicit_folders_with_only_unreadable_contents_are_not_revealed() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d/hidden.md", "x").await;
    app.db_make_carrier("/d/hidden.md", &[("user", "bob", true, true)])
        .await;
    let hidden = app.user("alice").put_text("/d", "x").await;
    // Alice must not learn that /d has contents.
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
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
    common::assert_refused(
        app.user("alice").put_text("/private/x.md", "x").await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    app.root().seed_text("/secret.md", "v1").await;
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
    common::assert_refused(
        app.user("alice").put_text("/secret.md", "v3").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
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
async fn a_tenant_without_settings_uses_the_operator_inline_limit() {
    let app = TestApp::spawn().await;
    assert_eq!(
        app.root()
            .put_text("/small.md", &"x".repeat(1024))
            .await
            .status(),
        201
    );
    assert!(
        !common::stored_content(&app, "/small.md")
            .await
            .in_object_storage
    );
    let response = app
        .root()
        .put_text("/large.md", &"x".repeat(300 * 1024))
        .await;
    assert_eq!(response.status(), 201);
    assert!(
        common::stored_content(&app, "/large.md")
            .await
            .in_object_storage
    );
}

#[tokio::test]
async fn an_empty_file_is_stored_as_text() {
    let app = TestApp::spawn().await;
    let response = app.root().put_text("/empty.md", "").await;
    assert_eq!(response.status(), 201);
    let stored = common::stored_content(&app, "/empty.md").await;
    assert_eq!(stored.text.as_deref(), Some(""));
    assert_eq!(stored.bytes, None);
    assert!(!stored.in_object_storage);
}

/// The paths a grep for `pattern` under `/` matches, and its count of skipped files.
async fn grep_root(app: &TestApp, pattern: &str) -> (Vec<String>, u64) {
    let request = GrepRequest {
        path: common::p("/"),
        pattern: pattern.into(),
        fixed: true,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Files,
        context_lines: 0,
        limit: None,
    };
    let response = app
        .root()
        .request(Method::POST, "/v1/grep")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut paths = Vec::new();
    let mut skipped = None;
    for line in response.text().await.unwrap().lines() {
        match serde_json::from_str(line).unwrap() {
            GrepLine::File { path, .. } => paths.push(path.to_string()),
            GrepLine::Summary { skipped_files, .. } => skipped = Some(skipped_files),
            other => panic!("unexpected grep line {other:?}"),
        }
    }
    (paths, skipped.expect("grep ends with a summary"))
}

/// The storage column a write is expected to land in.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Column {
    Text,
    Bytes,
    Blob,
}

#[tokio::test]
async fn the_storage_column_follows_each_write() {
    const INLINE_LIMIT: usize = 16;
    let app = TestApp::spawn().await;
    let settings = TenantSettings {
        inline_max_bytes: Some(INLINE_LIMIT),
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
    let binary_needle = [0xff, b'n', b'e', b'e', b'd', b'l', b'e'];
    let large_needle = format!("needle{}", "x".repeat(INLINE_LIMIT));
    let writes: [(&[u8], Column); 5] = [
        (b"needle", Column::Text),
        (&binary_needle, Column::Bytes),
        (b"needle", Column::Text),
        (large_needle.as_bytes(), Column::Blob),
        (b"needle", Column::Text),
    ];
    for (body, column) in writes {
        let response = app
            .root()
            .request(Method::PUT, &Actor::file_url("/k.dat"))
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let stored = common::stored_content(&app, "/k.dat").await;
        let in_text = stored.text.as_deref().map(str::as_bytes);
        let in_bytes = stored.bytes.as_deref();
        match column {
            Column::Text => assert_eq!(
                (in_text, in_bytes, stored.in_object_storage),
                (Some(body), None, false)
            ),
            Column::Bytes => assert_eq!(
                (in_text, in_bytes, stored.in_object_storage),
                (None, Some(body), false)
            ),
            Column::Blob => assert_eq!(
                (in_text, in_bytes, stored.in_object_storage),
                (None, None, true)
            ),
        }
        let expected = if column == Column::Text {
            (vec!["/k.dat".to_owned()], 0)
        } else {
            (vec![], 1)
        };
        assert_eq!(grep_root(&app, "needle").await, expected, "{column:?}");
    }
}

#[tokio::test]
async fn snapshots_only_where_enabled() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/kept", &[("tenant", "*", true, true)])
        .await;
    app.owner_sql("UPDATE nodes SET snapshots = true WHERE tenant_id = $1 AND path = '/kept'")
        .await;
    app.root().seed_text("/kept/a.md", "x").await;
    app.root().seed_text("/other/b.md", "x").await;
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
    let tenant = app.tenant_id().await;
    let mut holder = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, created_by, modified_by)
         SELECT $1, '/held', 'dir', acl_node_id, 'drive:race', 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .bind(tenant)
    .execute(&mut *holder)
    .await
    .unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();

    let write = app
        .root()
        .request(Method::PUT, &Actor::file_url("/racer.md"))
        .header(EXTERNAL_KEY_HEADER, "drive:race")
        .body("x")
        .send();
    let write = tokio::spawn(write);
    common::wait_until_blocked_by(&app, holder_pid).await;
    holder.commit().await.unwrap();

    let response = write.await.unwrap().unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "external_key_conflict"
    );
}

#[tokio::test]
async fn writes_through_a_folder_link_land_at_the_target() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p-1/seed.md", "x").await;
    app.db_insert_anchor("/projects/p-1").await;
    app.db_insert_link("/me/p-1", "/projects/p-1", true).await;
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

/// `/shared` holds the file `f.md`; `/me/l` links to `/shared` and inherits the carrier of its
/// nearest node: `/me` when the test made it a carrier, else the root.
async fn link_to_shared_file(app: &TestApp) {
    app.db_insert_anchor("/shared").await;
    app.db_insert_file("/shared/f.md").await;
    app.db_insert_link("/me/l", "/shared", true).await;
}

#[tokio::test]
async fn structural_errors_through_an_unreadable_link_are_not_revealed() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/me", &[("user", "bob", true, true)])
        .await;
    link_to_shared_file(&app).await;

    let hidden = app.user("alice").put_text("/me/l/f.md/x", "x").await;
    // Alice can read /shared/f.md but not the link that leads to it.
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
    let visible = app.user("bob").put_text("/me/l/f.md/x", "x").await;
    assert_eq!(
        visible.json::<serde_json::Value>().await.unwrap()["code"],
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

/// Heavy: run with `cargo test -p mindmount-server --test it files_write:: -- --ignored`.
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

const IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// A body that stops sending is cut after the idle timeout; one that pauses for less, more
/// than once, is stored.
#[tokio::test]
async fn a_stalled_upload_body_is_cut_after_the_idle_timeout() {
    let app =
        TestApp::spawn_with(|config| config.limits.upload.body_idle_timeout = IDLE_TIMEOUT).await;
    let first = futures::stream::once(async {
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"start"))
    });
    let stalled = first.chain(futures::stream::pending());
    let request = app
        .root()
        .request(Method::PUT, &Actor::file_url("/stalled.md"))
        .body(reqwest::Body::wrap_stream(stalled));
    let response = tokio::time::timeout(Duration::from_secs(10), request.send())
        .await
        .expect("the server ends a stalled upload");
    let error = common::assert_refused(response.unwrap(), 400, ErrorCode::InvalidRequest).await;
    assert!(error.message.contains("upload interrupted"), "{error:?}");

    let pause = IDLE_TIMEOUT / 10;
    let slow = futures::stream::iter(["a", "b", "c"]).then(move |part| async move {
        tokio::time::sleep(pause).await;
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(part.as_bytes()))
    });
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/slow.md"))
        .body(reqwest::Body::wrap_stream(slow))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
}

#[tokio::test]
async fn a_write_with_an_if_none_match_tag_or_both_conditions_is_refused() {
    let app = TestApp::spawn().await;
    let etag = common::etag_of(&app.root().put_text("/a.md", "x").await);
    let tagged = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", etag.as_str())
        .body("y")
        .send()
        .await
        .unwrap();
    common::assert_refused(tagged, 400, ErrorCode::InvalidRequest).await;
    let both = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", "*")
        .header("if-match", etag.as_str())
        .body("y")
        .send()
        .await
        .unwrap();
    common::assert_refused(both, 400, ErrorCode::InvalidRequest).await;
    assert_eq!(
        app.root().get_file("/a.md").await.text().await.unwrap(),
        "x"
    );
}

/// A body over the default inline limit, so it always goes to object storage.
const BLOB_BODY: &[u8] = &[0xff; 256 * 1024 + 1];

/// Every object stored under the app's tenant, however new.
async fn stored_objects(app: &TestApp) -> Vec<BlobKey> {
    let tenant = app.tenant_id().await;
    let any_age = SystemTime::now() + Duration::from_secs(3_600);
    app.state
        .blobs
        .list_older_than(
            &tenant_blob_prefix(&app.state.config.blobs.prefix, tenant),
            any_age,
        )
        .try_collect()
        .await
        .unwrap()
}

/// A blob-sized PUT refused by its precondition rolls back; its upload is deleted.
#[tokio::test]
async fn the_upload_of_a_refused_write_is_deleted() {
    let app = TestApp::spawn().await;
    let first = app.root().put_text("/x.bin", "one").await;
    assert_eq!(first.status(), 201);
    let stale = first.headers()["etag"].to_str().unwrap().to_owned();
    assert_eq!(app.root().put_text("/x.bin", "two").await.status(), 200);

    let refused = app
        .root()
        .request(Method::PUT, &Actor::file_url("/x.bin"))
        .header("if-match", stale)
        .body(BLOB_BODY.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 412);

    common::wait_until("the refused upload is deleted", async || {
        stored_objects(&app).await.is_empty().then_some(())
    })
    .await;
}

/// A retried large PUT whose first attempt committed gets the replay; the retry's own
/// upload is deleted and the committed object stays.
#[tokio::test]
async fn a_replayed_large_put_deletes_its_own_upload() {
    let app = TestApp::spawn().await;
    let key = uuid::Uuid::new_v4().to_string();
    let put = async || {
        app.root()
            .request(Method::PUT, &Actor::file_url("/x.bin"))
            .header(IDEMPOTENCY_KEY_HEADER, key.as_str())
            .body(BLOB_BODY.to_vec())
            .send()
            .await
            .unwrap()
    };
    let first = put().await;
    assert_eq!(first.status(), 201);
    let replayed = put().await;
    assert_eq!(replayed.status(), 201, "the retry gets the replay");
    assert_eq!(
        replayed.headers()["etag"],
        first.headers()["etag"],
        "the replay names the first attempt's version"
    );

    common::wait_until("one object is left", async || {
        (stored_objects(&app).await.len() == 1).then_some(())
    })
    .await;
    let read = app.root().get_file("/x.bin").await;
    assert_eq!(read.bytes().await.unwrap().as_ref(), BLOB_BODY);
}

/// A `PUT` whose body arrives as a stream, so it carries no `Content-Length`.
async fn put_streamed(actor: Actor<'_>, path: &str, body: &'static [u8]) -> reqwest::Response {
    let chunks = futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from_static(body))]);
    actor
        .request(Method::PUT, &Actor::file_url(path))
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await
        .unwrap()
}

/// An error answer without its request id, which differs per request.
async fn refusal(response: reqwest::Response) -> (u16, serde_json::Value) {
    let status = response.status().as_u16();
    let mut body: serde_json::Value = response.json().await.unwrap();
    body.as_object_mut().unwrap().remove("request_id");
    (status, body)
}

/// A small `PUT` with a length checks access in its write transaction; it answers exactly as
/// a `PUT` without a length, which checks access before reading the body.
#[tokio::test]
async fn a_small_put_refused_by_access_answers_as_before() {
    let app = TestApp::spawn().await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.root().seed_text("/read-only.md", "x").await;
    app.db_make_carrier("/read-only.md", &[("user", "alice", true, false)])
        .await;

    for (path, status) in [("/private/x.md", 404), ("/read-only.md", 403)] {
        let small = refusal(app.user("alice").put_text(path, "y").await).await;
        let streamed = refusal(put_streamed(app.user("alice"), path, b"y").await).await;
        assert_eq!(small.0, status, "{path}: {small:?}");
        assert_eq!(small, streamed, "{path}");
    }
}

/// A tenant whose inline limit is below the ceiling: a small `PUT` over it lands in object
/// storage, and no upload is left behind.
#[tokio::test]
async fn a_small_put_over_a_lowered_tenant_limit_lands_in_s3() {
    const INLINE_LIMIT: usize = 1024;
    let app = TestApp::spawn().await;
    let settings = TenantSettings {
        inline_max_bytes: Some(INLINE_LIMIT),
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

    let body = "x".repeat(2 * INLINE_LIMIT);
    let created = app.root().put_text("/two-kib.md", &body).await;
    assert_eq!(created.status(), 201);
    let read = app.root().get_file("/two-kib.md").await;
    assert_eq!(read.text().await.unwrap(), body);
    assert!(
        common::stored_content(&app, "/two-kib.md")
            .await
            .in_object_storage
    );
    assert_eq!(stored_objects(&app).await.len(), 1);
}

/// A `PUT` without a length is refused before its body is read: the answer comes while the
/// body is still open.
#[tokio::test]
async fn a_put_without_length_keeps_its_preflight() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/read-only.md", "x").await;
    app.db_make_carrier("/read-only.md", &[("user", "alice", true, false)])
        .await;
    let (sender, body) =
        futures::channel::mpsc::unbounded::<Result<bytes::Bytes, std::io::Error>>();
    sender
        .unbounded_send(Ok(bytes::Bytes::from_static(b"never finished")))
        .unwrap();
    let refused = tokio::time::timeout(
        Duration::from_secs(10),
        app.user("alice")
            .request(Method::PUT, &Actor::file_url("/read-only.md"))
            .body(reqwest::Body::wrap_stream(body))
            .send(),
    )
    .await
    .expect("refused before the body ends")
    .unwrap();
    common::assert_refused(refused, 403, ErrorCode::Forbidden).await;
    drop(sender);
}
