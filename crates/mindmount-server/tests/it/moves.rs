use crate::common;
use crate::folders::{ALICE_WRITES, NO_WRITE_ABOVE};

use common::{Actor, READ_WRITE_SCOPES, TestApp, assert_carrier_invariant, count, etag_of, p};
use mindmount_proto::api::{MoveRequest, MoveResponse};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::ids::{ETag, NodeId};
use serde_json::{Value, json};

fn move_body(from: &str, to: &str, overwrite: bool) -> MoveRequest {
    MoveRequest {
        from: p(from),
        to: p(to),
        overwrite,
        target_if_match: None,
    }
}

async fn move_as(actor: &Actor<'_>, from: &str, to: &str, overwrite: bool) -> reqwest::Response {
    actor.move_path(&move_body(from, to, overwrite)).await
}

async fn mv(app: &TestApp, from: &str, to: &str, overwrite: bool) -> reqwest::Response {
    move_as(&app.root(), from, to, overwrite).await
}

async fn text(actor: &Actor<'_>, path: &str) -> String {
    actor.get_file(path).await.text().await.unwrap()
}

#[tokio::test]
async fn renames_a_file_with_audit() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x").await;
    let response = mv(&app, "/a.md", "/b/c.md", false).await;
    assert_eq!(response.status(), 200);
    let moved: MoveResponse = response.json().await.unwrap();
    assert_eq!(moved.moved, 1);
    assert_eq!(
        (moved.from.as_str(), moved.to.as_str()),
        ("/a.md", "/b/c.md")
    );
    assert_eq!(text(&app.root(), "/b/c.md").await, "x");
    common::assert_refused(app.root().get_file("/a.md").await, 404, ErrorCode::NotFound).await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'move' AND old_path = '/a.md' AND path = '/b/c.md'"
        )
        .await,
        1
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn folder_move_keeps_inner_carriers_and_rehomes_inherited_acls() {
    let app = TestApp::spawn().await;
    for file in ["/src/a.md", "/src/sub/b.md", "/src/locked/c.md"] {
        app.root().seed_text(file, "x").await;
    }
    app.db_make_carrier("/src/locked", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/dst", &[("user", "carol", true, true)])
        .await;
    let response = mv(&app, "/src", "/dst/moved", false).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<MoveResponse>().await.unwrap().moved,
        4,
        "3 files + the /src/locked anchor"
    );
    assert_eq!(
        app.user("carol").get_file("/dst/moved/a.md").await.status(),
        200,
        "inherited from destination"
    );
    // inner carrier kept
    common::assert_refused(
        app.user("carol").get_file("/dst/moved/locked/c.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        app.user("bob")
            .get_file("/dst/moved/locked/c.md")
            .await
            .status(),
        200
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'move' AND old_path LIKE '/src%' AND path LIKE '/dst/moved%'"
        )
        .await,
        4,
        "one move row per node"
    );
    assert_carrier_invariant(&app).await;
}

/// A folder move inside one ACL area leaves every row's carrier alone: rewriting it would
/// write each row, and all its index entries, a second time.
#[tokio::test]
async fn a_move_inside_one_acl_area_does_not_rewrite_carriers() {
    let app = TestApp::spawn().await;
    for file in ["/src/a.md", "/src/sub/b.md"] {
        app.root().seed_text(file, "x").await;
    }
    // Every test of the binary shares one database: the log, the function and the trigger
    // are named after this test's tenant, fire for its rows only, and are dropped at the end.
    // The DDL takes the lock on `nodes` first, so it never waits on a partition while holding
    // another (a deadlock with the other tests' statements).
    let tenant = app.tenant_id().await;
    let name = format!("carrier_writes_{}", tenant.to_string().replace('-', ""));
    let pool = app.owner_pool().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE nodes IN ACCESS EXCLUSIVE MODE;
         CREATE TABLE {name} (node UUID);
         GRANT INSERT ON {name} TO PUBLIC;
         CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN INSERT INTO {name} VALUES (NEW.id); RETURN NEW; END $$;
         CREATE TRIGGER {name} AFTER UPDATE OF acl_node_id ON nodes
           FOR EACH ROW WHEN (NEW.tenant_id = '{tenant}') EXECUTE FUNCTION {name}();"
    )))
    .execute(pool)
    .await
    .unwrap();
    let response = mv(&app, "/src", "/dst", false).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<MoveResponse>().await.unwrap().moved,
        2,
        "the two files"
    );
    let rewritten: i64 =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {name}")))
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE nodes IN ACCESS EXCLUSIVE MODE;
         DROP TRIGGER {name} ON nodes; DROP FUNCTION {name}(); DROP TABLE {name};"
    )))
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(rewritten, 0, "no row names a new carrier");
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn rejects_bad_moves() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a/x.md", "x").await;
    app.root().seed_text("/b.md", "x").await;
    app.root().seed_text("/c.md", "y").await;
    let cases = [
        (
            "into itself",
            "/a",
            "/a/inside",
            false,
            400,
            ErrorCode::InvalidRequest,
        ),
        (
            "onto itself",
            "/b.md",
            "/b.md",
            true,
            400,
            ErrorCode::InvalidRequest,
        ),
        ("the root", "/", "/z", false, 400, ErrorCode::InvalidRequest),
        (
            "onto a file without overwrite",
            "/b.md",
            "/c.md",
            false,
            409,
            ErrorCode::AlreadyExists,
        ),
        (
            "overwrite is file onto file only",
            "/a",
            "/c.md",
            true,
            409,
            ErrorCode::AlreadyExists,
        ),
        (
            "a folder is never overwritten",
            "/c.md",
            "/a",
            true,
            409,
            ErrorCode::AlreadyExists,
        ),
        (
            "a missing source",
            "/missing",
            "/z",
            false,
            404,
            ErrorCode::NotFound,
        ),
    ];
    for (case, from, to, overwrite, status, code) in cases {
        let response = mv(&app, from, to, overwrite).await;
        let actual = response.status().as_u16();
        let error: ApiError = response.json().await.unwrap();
        assert_eq!(
            (actual, error.code),
            (status, code),
            "{case}: {}",
            error.message
        );
    }
    assert_eq!(text(&app.root(), "/b.md").await, "x", "nothing moved");
    assert_eq!(text(&app.root(), "/c.md").await, "y", "nothing moved");
}

#[tokio::test]
async fn an_overwriting_move_replaces_the_file() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/b.md", "x").await;
    app.root().seed_text("/c.md", "y").await;
    assert_eq!(mv(&app, "/b.md", "/c.md", true).await.status(), 200);
    assert_eq!(text(&app.root(), "/c.md").await, "x");
    common::assert_refused(app.root().get_file("/b.md").await, 404, ErrorCode::NotFound).await;
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn moving_over_a_large_file_queues_its_chunks() {
    let app = TestApp::spawn().await;
    crate::blobs::put_large(&app, "/big.bin", 1).await;
    let ids = crate::blobs::chunk_ids(&app, "/big.bin").await;
    app.root().seed_text("/small.md", "x").await;
    assert_eq!(mv(&app, "/small.md", "/big.bin", true).await.status(), 200);
    assert_eq!(text(&app.root(), "/big.bin").await, "x");
    assert_eq!(crate::blobs::queued(&app).await, ids);
}

#[tokio::test]
async fn all_or_nothing_when_part_of_the_subtree_is_read_only() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/src/ok.md", "x").await;
    app.root().seed_text("/src/ro/r.md", "x").await;
    app.db_make_carrier("/src/ro", &[("user", "alice", true, false)])
        .await;
    let response = move_as(&app.user("alice"), "/src", "/dst", false).await;
    common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path LIKE '/src/%'").await,
        3
    );
}

#[tokio::test]
async fn links_follow_moved_targets_and_cannot_end_inside_them() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p-1/t.md", "hi").await;
    app.link("/team-root/p-1", "/projects/p-1", true).await;
    assert_eq!(
        mv(&app, "/projects/p-1", "/archive/p-1", false)
            .await
            .status(),
        200
    );
    assert_eq!(text(&app.root(), "/team-root/p-1/t.md").await, "hi");

    // link would sit inside its target
    common::assert_refused(
        mv(&app, "/team-root", "/archive/p-1/team-root", false).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(
        app.root().get_file("/team-root/p-1/t.md").await.status(),
        200,
        "rolled back"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/archive/p-1/team-root%'"
        )
        .await,
        0
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn rejects_a_move_whose_rebased_paths_get_too_long() {
    let app = TestApp::spawn().await;
    let deep = format!("/a{}", format!("/{}", "x".repeat(250)).repeat(15));
    app.root().seed_text(&format!("{deep}/f.md"), "x").await;
    let destination = format!("/{}/{}", "y".repeat(250), "z".repeat(250));
    let response = mv(&app, "/a", &destination, false).await;
    common::assert_refused(response, 400, ErrorCode::InvalidPath).await;
    assert_eq!(
        app.root().get_file(&format!("{deep}/f.md")).await.status(),
        200,
        "nothing moved"
    );
}

#[tokio::test]
async fn a_writer_moves_a_folder_that_contains_a_link() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/real/doc.md", "hi").await;
    app.root().seed_text("/work/notes.md", "x").await;
    app.link("/work/ref", "/real", false).await;

    let response = move_as(&app.user("alice"), "/work", "/archive/work", false).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        text(&app.user("alice"), "/archive/work/ref/doc.md").await,
        "hi"
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn hidden_sources_and_destinations_answer_not_found() {
    let app = TestApp::spawn().await;
    let bob_only = [("user", "bob", true, true)];
    app.root().seed_text("/mine.md", "x").await;
    app.root().seed_text("/implicit/inner/f.md", "x").await;
    app.db_make_carrier("/implicit/inner", &bob_only).await;
    app.root().seed_text("/anchored/f.md", "x").await;
    app.db_make_carrier("/anchored", &bob_only).await;
    app.root().seed_text("/target/t.md", "x").await;
    app.db_insert_anchor("/target").await;
    app.db_insert_link("/hidden-dir/ref", "/target", true).await;
    app.db_make_carrier("/hidden-dir", &bob_only).await;
    app.root().seed_text("/secret.md", "x").await;
    app.db_make_carrier("/secret.md", &bob_only).await;
    let alice = app.user("alice");

    let cases = [
        (
            "/implicit",
            "/moved",
            "a folder whose content is all hidden",
        ),
        ("/anchored", "/moved", "an unreadable anchor"),
        ("/hidden-dir/ref", "/moved", "through a hidden link"),
        (
            "/hidden-dir/ref/t.md",
            "/moved.md",
            "through a hidden link to a file",
        ),
        (
            "/hidden-dir/ref",
            "/hidden-dir/ref/x",
            "into itself through a hidden link",
        ),
        (
            "/mine.md",
            "/implicit",
            "onto a folder whose content is all hidden",
        ),
        ("/mine.md", "/anchored", "onto an unreadable anchor"),
        ("/mine.md", "/hidden-dir/ref/x.md", "into a hidden link"),
        ("/mine.md", "/secret.md", "onto a hidden file"),
    ];
    for (from, to, _case) in cases {
        for overwrite in [false, true] {
            common::assert_refused(
                move_as(&alice, from, to, overwrite).await,
                404,
                ErrorCode::NotFound,
            )
            .await;
        }
    }
    for to in ["/implicit", "/anchored", "/secret.md"] {
        // exists for a caller who can see it
        common::assert_refused(
            mv(&app, "/mine.md", to, false).await,
            409,
            ErrorCode::AlreadyExists,
        )
        .await;
    }
    assert_eq!(text(&app.user("bob"), "/secret.md").await, "x");
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'move'").await,
        0
    );
}

#[tokio::test]
async fn a_link_inside_its_hidden_target_answers_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p-1/open/f.md", "x").await;
    app.link("/team-root/p-1", "/projects/p-1", true).await;
    app.db_make_carrier("/projects/p-1", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/projects/p-1/open", &[("user", "alice", true, true)])
        .await;

    let alice = app.user("alice");
    // the link's target is hidden from alice
    common::assert_refused(
        move_as(&alice, "/team-root", "/projects/p-1/open/x", false).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        mv(&app, "/team-root", "/projects/p-1/open/x", false).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/team-root/p-1'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_read_only_destination_refuses_moves() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/mine.md", "x").await;
    app.root().seed_text("/src/a.md", "x").await;
    app.root().seed_text("/ro/f.md", "old").await;
    app.db_make_carrier("/ro", &[("user", "alice", true, false)])
        .await;
    let alice = app.user("alice");
    // a writable subtree into a read-only folder
    common::assert_refused(
        move_as(&alice, "/src", "/ro/src", false).await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    // overwriting a readable file alice cannot write
    common::assert_refused(
        move_as(&alice, "/mine.md", "/ro/f.md", true).await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(text(&alice, "/ro/f.md").await, "old");
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op IN ('move', 'delete')"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_moves() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", READ_WRITE_SCOPES, Some(&["/a"]));
    for file in ["/a/f.md", "/a/g.md", "/b.md", "/outside/t.md"] {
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

    let refused = [
        ("/b.md", "/a/b.md", "source outside"),
        ("/a/f.md", "/c.md", "destination outside"),
        ("/a/f.md", "/b.md/x", "destination outside behind a file"),
        (
            "/a/out/t.md",
            "/a/t.md",
            "source through a link out of paths",
        ),
        (
            "/a/f.md",
            "/a/out/f.md",
            "destination through a link out of paths",
        ),
    ];
    let scoped_actor = app.with_token(&scoped);
    for (from, to, _case) in refused {
        common::assert_refused(
            move_as(&scoped_actor, from, to, false).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'move'").await,
        0
    );
    assert_eq!(
        move_as(&scoped_actor, "/a/f.md", "/a/moved.md", false)
            .await
            .status(),
        200
    );
    assert_carrier_invariant(&app).await;
}

async fn conditional_move(
    actor: Actor<'_>,
    from: &str,
    to: &str,
    overwrite: bool,
    target_if_match: Option<&str>,
) -> reqwest::Response {
    let body = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite,
        target_if_match: target_if_match.map(ETag::from),
    };
    actor.move_path(&body).await
}

#[tokio::test]
async fn a_matching_target_condition_replaces_the_target() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/tmp.md", "new").await;
    let target = etag_of(&app.root().put_text("/doc.md", "old").await);
    let moved = conditional_move(
        app.root(),
        "/tmp.md",
        "/doc.md",
        true,
        Some(target.as_str()),
    )
    .await;
    assert_eq!(moved.status(), 200);
    assert_eq!(text(&app.root(), "/doc.md").await, "new");
}

#[tokio::test]
async fn a_stale_target_condition_is_412_and_moves_nothing() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/tmp.md", "new").await;
    let target = etag_of(&app.root().put_text("/doc.md", "old").await);
    app.root().seed_text("/doc.md", "someone else").await;
    let moved = conditional_move(
        app.root(),
        "/tmp.md",
        "/doc.md",
        true,
        Some(target.as_str()),
    )
    .await;
    common::assert_refused(moved, 412, ErrorCode::VersionConflict).await;
    assert_eq!(text(&app.root(), "/doc.md").await, "someone else");
    assert_eq!(app.root().get_file("/tmp.md").await.status(), 200);
}

#[tokio::test]
async fn a_target_condition_on_a_free_destination_is_412() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/tmp.md", "new").await;
    let tag = "\"00000000-0000-0000-0000-000000000000:1\"";
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(tag)).await;
    common::assert_refused(moved, 412, ErrorCode::VersionConflict).await;
}

#[tokio::test]
async fn a_target_condition_needs_overwrite_and_a_valid_tag() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/tmp.md", "new").await;
    let target = etag_of(&app.root().put_text("/doc.md", "old").await);
    let without_overwrite = conditional_move(
        app.root(),
        "/tmp.md",
        "/doc.md",
        false,
        Some(target.as_str()),
    )
    .await;
    common::assert_refused(without_overwrite, 400, ErrorCode::InvalidRequest).await;
    let malformed = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some("x")).await;
    common::assert_refused(malformed, 400, ErrorCode::InvalidRequest).await;
}

#[tokio::test]
async fn a_target_condition_on_a_hidden_destination_answers_like_without_it() {
    let app = TestApp::spawn().await;
    app.user("alice").seed_text("/mine/tmp.md", "new").await;
    let hidden = etag_of(&app.root().put_text("/private/doc.md", "old").await);
    app.restrict("/private", "bob").await;
    let plain = conditional_move(
        app.user("alice"),
        "/mine/tmp.md",
        "/private/doc.md",
        true,
        None,
    )
    .await;
    let conditional = conditional_move(
        app.user("alice"),
        "/mine/tmp.md",
        "/private/doc.md",
        true,
        Some(hidden.as_str()),
    )
    .await;
    common::assert_refused(plain, 404, ErrorCode::NotFound).await;
    common::assert_refused(conditional, 404, ErrorCode::NotFound).await;
}

#[tokio::test]
async fn moving_a_folder_with_its_own_acl_needs_write_access_above_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/a/f.md", "x").await;
    app.root().seed_text("/home/h.md", "x").await;
    app.db_make_carrier("/projects", &[]).await;
    app.db_make_carrier("/projects/a", &[ALICE_WRITES]).await;
    app.db_make_carrier("/home", &[ALICE_WRITES]).await;
    let alice = app.user("alice");

    let refused = common::assert_refused(
        move_as(&alice, "/projects/a", "/home/a", false).await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(refused.message, NO_WRITE_ABOVE);
    assert_eq!(text(&alice, "/projects/a/f.md").await, "x");
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'move'").await,
        0
    );

    app.db_make_carrier("/projects", &[ALICE_WRITES]).await;
    assert_eq!(
        move_as(&alice, "/projects/a", "/home/a", false)
            .await
            .status(),
        200
    );
    assert_eq!(own_acl(&app, "/home/a").await.unwrap().len(), 1);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn a_folder_with_its_own_acl_moves_inside_a_writable_folder() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/a/own/f.md", "x").await;
    app.db_make_carrier("/projects", &[]).await;
    app.db_make_carrier("/projects/a", &[ALICE_WRITES]).await;
    app.db_make_carrier("/projects/a/own", &[ALICE_WRITES])
        .await;
    assert_eq!(
        move_as(
            &app.user("alice"),
            "/projects/a/own",
            "/projects/a/renamed",
            false
        )
        .await
        .status(),
        200
    );
    assert_eq!(own_acl(&app, "/projects/a/renamed").await.unwrap().len(), 1);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn moving_a_plain_folder_holding_folders_with_their_own_acl_needs_write_access_above_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/lock/mid/one/f.md", "x").await;
    app.root().seed_text("/home/h.md", "x").await;
    app.db_make_carrier("/lock", &[]).await;
    app.db_make_carrier("/lock/mid/one", &[ALICE_WRITES]).await;
    app.db_make_carrier("/home", &[ALICE_WRITES]).await;
    let refused = common::assert_refused(
        move_as(&app.user("alice"), "/lock/mid", "/home/mid", false).await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(refused.message, NO_WRITE_ABOVE);
}

/// The ACL entries the node at `path` carries itself, `granted_by` and `created_at` included,
/// or `None` when it has no ACL of its own.
async fn own_acl(app: &TestApp, path: &str) -> Option<Vec<Value>> {
    let entries: Option<Value> = sqlx::query_scalar(
        "SELECT coalesce((SELECT jsonb_agg(to_jsonb(e) - 'acl_node_id'
                                           ORDER BY e.principal_type, e.principal_id)
                          FROM acl_entries e
                          WHERE e.tenant_id = n.tenant_id AND e.acl_node_id = n.id), '[]')
         FROM nodes n WHERE n.tenant_id = $1 AND n.path = $2 AND n.acl_node_id = n.id",
    )
    .bind(app.tenant_id().await)
    .bind(path)
    .fetch_optional(app.owner_pool().await)
    .await
    .unwrap();
    entries.map(|entries| entries.as_array().unwrap().clone())
}

async fn node_id(app: &TestApp, path: &str) -> NodeId {
    sqlx::query_scalar("SELECT id FROM nodes WHERE tenant_id = $1 AND path = $2")
        .bind(app.tenant_id().await)
        .bind(path)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

/// The `op` rows of the change log since `after`, oldest first: id, path and context.
async fn changes_after(app: &TestApp, after: i64, op: &str) -> Vec<(i64, String, Option<Value>)> {
    sqlx::query_as(
        "SELECT id, path, context FROM changes
         WHERE tenant_id = $1 AND id > $2 AND op = $3 ORDER BY id",
    )
    .bind(app.tenant_id().await)
    .bind(after)
    .bind(op)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}

const LAST_CHANGE: &str = "SELECT coalesce(max(id), 0) FROM changes";
const CAROL_READS: (&str, &str, bool, bool) = ("user", "carol", true, false);
const BOB_READS: (&str, &str, bool, bool) = ("user", "bob", true, false);

/// `/wide/f` with `/wide/tmp` beside it, both under the open root.
async fn app_with_a_file_and_its_new_content() -> TestApp {
    let app = TestApp::spawn().await;
    app.root().seed_text("/wide/f", "old").await;
    app.root().seed_text("/wide/tmp", "new").await;
    app
}

async fn assert_hidden(app: &TestApp, user: &str, path: &str) {
    common::assert_refused(
        app.user(user).get_file(path).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}

#[tokio::test]
async fn overwriting_a_file_with_its_own_acl_keeps_that_acl() {
    let app = app_with_a_file_and_its_new_content().await;
    app.db_make_carrier("/wide/f", &[ALICE_WRITES, CAROL_READS])
        .await;
    let acl = own_acl(&app, "/wide/f").await;

    let alice = app.user("alice");
    let moved = move_as(&alice, "/wide/tmp", "/wide/f", true).await;
    assert_eq!(moved.status(), 200);
    assert_eq!(text(&alice, "/wide/f").await, "new");
    assert_eq!(text(&app.user("carol"), "/wide/f").await, "new");
    assert_hidden(&app, "bob", "/wide/f").await;
    assert_eq!(own_acl(&app, "/wide/f").await, acl);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn an_empty_acl_stays_empty_after_an_overwrite() {
    let app = app_with_a_file_and_its_new_content().await;
    app.db_make_carrier("/wide/f", &[]).await;

    let moved = mv(&app, "/wide/tmp", "/wide/f", true).await;
    assert_eq!(moved.status(), 200);
    assert_hidden(&app, "alice", "/wide/f").await;
    assert_eq!(own_acl(&app, "/wide/f").await, Some(Vec::new()));
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn the_replaced_files_acl_wins_over_the_moved_files_own() {
    let app = app_with_a_file_and_its_new_content().await;
    app.db_make_carrier("/wide/tmp", &[ALICE_WRITES, BOB_READS])
        .await;
    app.db_make_carrier("/wide/f", &[ALICE_WRITES, CAROL_READS])
        .await;
    let acl = own_acl(&app, "/wide/f").await;
    let before = count(&app, LAST_CHANGE).await;

    let moved = move_as(&app.user("alice"), "/wide/tmp", "/wide/f", true).await;
    assert_eq!(moved.status(), 200);
    assert_eq!(text(&app.user("carol"), "/wide/f").await, "new");
    assert_hidden(&app, "bob", "/wide/f").await;
    assert_eq!(own_acl(&app, "/wide/f").await, acl);

    // The moved file's own ACL did change, so the log says so, before the move.
    let acl_rows = changes_after(&app, before, "acl").await;
    let [(acl_change, path, Some(context))] = acl_rows.as_slice() else {
        panic!("one acl row with a context: {acl_rows:?}");
    };
    assert_eq!(path, "/wide/tmp");
    assert_eq!(
        context["acl_entries"],
        json!([
            {"principal_type": "user", "principal_id": "alice", "can_read": true, "can_write": true},
            {"principal_type": "user", "principal_id": "carol", "can_read": true, "can_write": false},
        ])
    );
    let moves = changes_after(&app, before, "move").await;
    assert!(*acl_change < moves[0].0);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn a_moved_files_own_acl_stays_over_a_file_without_one() {
    let app = app_with_a_file_and_its_new_content().await;
    app.db_make_carrier("/wide/tmp", &[ALICE_WRITES]).await;
    let acl = own_acl(&app, "/wide/tmp").await;
    let before = count(&app, LAST_CHANGE).await;

    let moved = move_as(&app.user("alice"), "/wide/tmp", "/wide/f", true).await;
    assert_eq!(moved.status(), 200);
    assert_hidden(&app, "bob", "/wide/f").await;
    assert_eq!(own_acl(&app, "/wide/f").await, acl);
    assert_eq!(changes_after(&app, before, "acl").await, []);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn the_log_names_the_file_an_acl_was_kept_from() {
    let app = app_with_a_file_and_its_new_content().await;
    app.db_make_carrier("/wide/f", &[ALICE_WRITES]).await;
    let replaced = node_id(&app, "/wide/f").await;
    let before = count(&app, LAST_CHANGE).await;

    let moved = move_as(&app.user("alice"), "/wide/tmp", "/wide/f", true).await;
    assert_eq!(moved.status(), 200);
    let contexts = async |op| -> Vec<Option<Value>> {
        let rows = changes_after(&app, before, op).await;
        rows.into_iter().map(|(_, _, context)| context).collect()
    };
    assert_eq!(
        contexts("move").await,
        [Some(json!({"acl_kept_from": replaced}))]
    );
    assert_eq!(contexts("delete").await, [None]);
    assert_eq!(contexts("acl").await, []);
}

#[tokio::test]
async fn replacing_a_file_with_its_own_acl_needs_write_access_on_its_folder() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/dst/f", "old").await;
    app.root().seed_text("/plain", "new").await;
    app.root().seed_text("/own", "new").await;
    app.db_make_carrier("/dst", &[("user", "alice", true, false)])
        .await;
    app.db_make_carrier("/dst/f", &[ALICE_WRITES, CAROL_READS])
        .await;
    app.db_make_carrier("/own", &[ALICE_WRITES]).await;
    let acls = (own_acl(&app, "/dst/f").await, own_acl(&app, "/own").await);
    let before = count(&app, LAST_CHANGE).await;

    let alice = app.user("alice");
    for from in ["/plain", "/own"] {
        common::assert_refused(
            move_as(&alice, from, "/dst/f", true).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
        assert_eq!(text(&alice, from).await, "new");
        assert_eq!(text(&alice, "/dst/f").await, "old");
    }
    let after = (own_acl(&app, "/dst/f").await, own_acl(&app, "/own").await);
    assert_eq!(after, acls);
    assert_eq!(count(&app, LAST_CHANGE).await, before, "nothing is logged");
}

#[tokio::test]
async fn a_stale_condition_leaves_both_acls() {
    let app = app_with_a_file_and_its_new_content().await;
    app.db_make_carrier("/wide/tmp", &[ALICE_WRITES]).await;
    app.db_make_carrier("/wide/f", &[ALICE_WRITES, CAROL_READS])
        .await;
    let stale = etag_of(&app.root().get_file("/wide/f").await);
    app.root().seed_text("/wide/f", "someone else").await;
    let acls = (
        own_acl(&app, "/wide/f").await,
        own_acl(&app, "/wide/tmp").await,
    );

    let moved = conditional_move(
        app.user("alice"),
        "/wide/tmp",
        "/wide/f",
        true,
        Some(stale.as_str()),
    )
    .await;
    common::assert_refused(moved, 412, ErrorCode::VersionConflict).await;
    let after = (
        own_acl(&app, "/wide/f").await,
        own_acl(&app, "/wide/tmp").await,
    );
    assert_eq!(after, acls);
}
