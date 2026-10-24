mod common;

use agent_fs_proto::api::{CreateLinkRequest, MoveRequest, MoveResponse};
use agent_fs_proto::path::FsPath;
use common::{
    Actor, JwtIssuer, TestApp, add_anchor, assert_carrier_invariant, count, etag_of, restrict,
};
use reqwest::Method;

const WRITER_SCOPE: &str = "fs:read fs:write";

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

fn move_body(from: &str, to: &str, overwrite: bool) -> MoveRequest {
    MoveRequest {
        from: p(from),
        to: p(to),
        overwrite,
        target_if_match: None,
    }
}

async fn move_as(actor: &Actor<'_>, from: &str, to: &str, overwrite: bool) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/move")
        .json(&move_body(from, to, overwrite))
        .send()
        .await
        .unwrap()
}

async fn mv(app: &TestApp, from: &str, to: &str, overwrite: bool) -> reqwest::Response {
    move_as(&app.root(), from, to, overwrite).await
}

async fn link(app: &TestApp, path: &str, target: &str, traverse: bool) {
    let body = CreateLinkRequest {
        path: p(path),
        target: p(target),
        traverse,
    };
    let created = app
        .root()
        .request(Method::POST, "/v1/links")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "link {path} -> {target}");
}

async fn text(actor: &Actor<'_>, path: &str) -> String {
    actor.get_file(path).await.text().await.unwrap()
}

#[tokio::test]
async fn renames_a_file_with_audit() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    let response = mv(&app, "/a.md", "/b/c.md", false).await;
    assert_eq!(response.status(), 200);
    let moved: MoveResponse = response.json().await.unwrap();
    assert_eq!(moved.moved, 1);
    assert_eq!(
        (moved.from.as_str(), moved.to.as_str()),
        ("/a.md", "/b/c.md")
    );
    assert_eq!(text(&app.root(), "/b/c.md").await, "x");
    assert_eq!(app.root().get_file("/a.md").await.status(), 404);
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
        app.root().put_text(file, "x").await;
    }
    app.make_carrier("/src/locked", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/dst", &[("user", "carol", true, true)])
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
    assert_eq!(
        app.user("carol")
            .get_file("/dst/moved/locked/c.md")
            .await
            .status(),
        404,
        "inner carrier kept"
    );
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

#[tokio::test]
async fn rejects_bad_moves() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a/x.md", "x").await;
    app.root().put_text("/b.md", "x").await;
    app.root().put_text("/c.md", "y").await;
    assert_eq!(mv(&app, "/a", "/a/inside", false).await.status(), 400);
    assert_eq!(mv(&app, "/b.md", "/b.md", true).await.status(), 400);
    assert_eq!(mv(&app, "/", "/z", false).await.status(), 400);
    assert_eq!(mv(&app, "/b.md", "/c.md", false).await.status(), 409);
    assert_eq!(
        mv(&app, "/a", "/c.md", true).await.status(),
        409,
        "overwrite is file onto file only"
    );
    assert_eq!(
        mv(&app, "/c.md", "/a", true).await.status(),
        409,
        "a folder is never overwritten"
    );
    assert_eq!(mv(&app, "/missing", "/z", false).await.status(), 404);
    assert_eq!(mv(&app, "/b.md", "/c.md", true).await.status(), 200);
    assert_eq!(text(&app.root(), "/c.md").await, "x");
    assert_eq!(app.root().get_file("/b.md").await.status(), 404);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn all_or_nothing_when_part_of_the_subtree_is_read_only() {
    let app = TestApp::spawn().await;
    app.root().put_text("/src/ok.md", "x").await;
    app.root().put_text("/src/ro/r.md", "x").await;
    app.make_carrier("/src/ro", &[("user", "alice", true, false)])
        .await;
    let response = move_as(&app.user("alice"), "/src", "/dst", false).await;
    assert_eq!(response.status(), 403);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path LIKE '/src/%'").await,
        3
    );
}

#[tokio::test]
async fn links_follow_moved_targets_and_cannot_end_inside_them() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/t.md", "hi").await;
    link(&app, "/team-root/p-1", "/projects/p-1", true).await;
    assert_eq!(
        mv(&app, "/projects/p-1", "/archive/p-1", false)
            .await
            .status(),
        200
    );
    assert_eq!(text(&app.root(), "/team-root/p-1/t.md").await, "hi");

    assert_eq!(
        mv(&app, "/team-root", "/archive/p-1/team-root", false)
            .await
            .status(),
        400,
        "link would sit inside its target"
    );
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
async fn overwriting_a_file_that_is_its_own_carrier_inherits_the_destination_folder() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "new").await;
    app.root().put_text("/dst/f.md", "old").await;
    app.make_carrier("/dst", &[("user", "carol", true, true)])
        .await;
    app.make_carrier("/dst/f.md", &[("user", "bob", true, true)])
        .await;
    assert_eq!(mv(&app, "/a.md", "/dst/f.md", true).await.status(), 200);
    assert_eq!(text(&app.user("carol"), "/dst/f.md").await, "new");
    assert_eq!(
        app.user("bob").get_file("/dst/f.md").await.status(),
        404,
        "the replaced file's entries are gone"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'delete' AND path = '/dst/f.md'"
        )
        .await,
        1
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn rejects_a_move_whose_rebased_paths_get_too_long() {
    let app = TestApp::spawn().await;
    let deep = format!("/a{}", format!("/{}", "x".repeat(250)).repeat(15));
    app.root().put_text(&format!("{deep}/f.md"), "x").await;
    let destination = format!("/{}/{}", "y".repeat(250), "z".repeat(250));
    let response = mv(&app, "/a", &destination, false).await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        app.root().get_file(&format!("{deep}/f.md")).await.status(),
        200,
        "nothing moved"
    );
}

#[tokio::test]
async fn a_writer_moves_a_folder_that_contains_a_link() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real/doc.md", "hi").await;
    app.root().put_text("/work/notes.md", "x").await;
    link(&app, "/work/ref", "/real", false).await;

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
    app.root().put_text("/mine.md", "x").await;
    app.root().put_text("/implicit/inner/f.md", "x").await;
    app.make_carrier("/implicit/inner", &bob_only).await;
    app.root().put_text("/anchored/f.md", "x").await;
    app.make_carrier("/anchored", &bob_only).await;
    app.root().put_text("/target/t.md", "x").await;
    add_anchor(&app, "/target").await;
    app.add_link("/hidden-dir/ref", "/target", true).await;
    app.make_carrier("/hidden-dir", &bob_only).await;
    app.root().put_text("/secret.md", "x").await;
    app.make_carrier("/secret.md", &bob_only).await;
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
    for (from, to, case) in cases {
        for overwrite in [false, true] {
            assert_eq!(
                move_as(&alice, from, to, overwrite).await.status(),
                404,
                "{case} (overwrite: {overwrite})"
            );
        }
    }
    for to in ["/implicit", "/anchored", "/secret.md"] {
        assert_eq!(
            mv(&app, "/mine.md", to, false).await.status(),
            409,
            "{to} exists for a caller who can see it"
        );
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
    app.root().put_text("/projects/p-1/open/f.md", "x").await;
    link(&app, "/team-root/p-1", "/projects/p-1", true).await;
    app.make_carrier("/projects/p-1", &[("user", "bob", true, true)])
        .await;
    app.make_carrier("/projects/p-1/open", &[("user", "alice", true, true)])
        .await;

    let alice = app.user("alice");
    assert_eq!(
        move_as(&alice, "/team-root", "/projects/p-1/open/x", false)
            .await
            .status(),
        404,
        "the link's target is hidden from alice"
    );
    assert_eq!(
        mv(&app, "/team-root", "/projects/p-1/open/x", false)
            .await
            .status(),
        400
    );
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
async fn overwrite_needs_write_access_on_the_carrier_the_file_ends_up_with() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "new").await;
    app.root().put_text("/dst/f.md", "old").await;
    app.make_carrier("/dst", &[("user", "carol", true, true)])
        .await;
    app.make_carrier("/dst/f.md", &[("user", "alice", true, true)])
        .await;
    assert_eq!(
        move_as(&app.user("alice"), "/a.md", "/dst/f.md", true)
            .await
            .status(),
        403,
        "the moved file would inherit /dst, which alice cannot write"
    );
    assert_eq!(text(&app.root(), "/a.md").await, "new");
    assert_eq!(text(&app.user("alice"), "/dst/f.md").await, "old");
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
async fn a_read_only_destination_refuses_moves() {
    let app = TestApp::spawn().await;
    app.root().put_text("/mine.md", "x").await;
    app.root().put_text("/src/a.md", "x").await;
    app.root().put_text("/ro/f.md", "old").await;
    app.make_carrier("/ro", &[("user", "alice", true, false)])
        .await;
    let alice = app.user("alice");
    assert_eq!(
        move_as(&alice, "/src", "/ro/src", false).await.status(),
        403,
        "a writable subtree into a read-only folder"
    );
    assert_eq!(
        move_as(&alice, "/mine.md", "/ro/f.md", true).await.status(),
        403,
        "overwriting a readable file alice cannot write"
    );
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

async fn move_with_token(app: &TestApp, token: &str, from: &str, to: &str) -> reqwest::StatusCode {
    app.client
        .post(app.url("/v1/move"))
        .bearer_auth(token)
        .json(&move_body(from, to, false))
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_moves() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", WRITER_SCOPE, None);
    let scoped = issuer.token(&app.tenant, "scoped", WRITER_SCOPE, Some(&["/a"]));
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
    add_anchor(&app, "/outside").await;
    app.add_link("/a/out", "/outside", true).await;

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
    for (from, to, case) in refused {
        assert_eq!(
            move_with_token(&app, &scoped, from, to).await,
            403,
            "{case}"
        );
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'move'").await,
        0
    );
    assert_eq!(
        move_with_token(&app, &scoped, "/a/f.md", "/a/moved.md").await,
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
        target_if_match: target_if_match.map(str::to_owned),
    };
    actor
        .request(Method::POST, "/v1/move")
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_matching_target_condition_replaces_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let target = etag_of(&app.root().put_text("/doc.md", "old").await);
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(&target)).await;
    assert_eq!(moved.status(), 200);
    assert_eq!(text(&app.root(), "/doc.md").await, "new");
}

#[tokio::test]
async fn a_stale_target_condition_is_412_and_moves_nothing() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let target = etag_of(&app.root().put_text("/doc.md", "old").await);
    app.root().put_text("/doc.md", "someone else").await;
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(&target)).await;
    assert_eq!(moved.status(), 412);
    assert_eq!(text(&app.root(), "/doc.md").await, "someone else");
    assert_eq!(app.root().get_file("/tmp.md").await.status(), 200);
}

#[tokio::test]
async fn a_target_condition_on_a_free_destination_is_412() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let tag = "\"00000000-0000-0000-0000-000000000000:1\"";
    let moved = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some(tag)).await;
    assert_eq!(moved.status(), 412);
}

#[tokio::test]
async fn a_target_condition_needs_overwrite_and_a_valid_tag() {
    let app = TestApp::spawn().await;
    app.root().put_text("/tmp.md", "new").await;
    let target = etag_of(&app.root().put_text("/doc.md", "old").await);
    let without_overwrite =
        conditional_move(app.root(), "/tmp.md", "/doc.md", false, Some(&target)).await;
    assert_eq!(without_overwrite.status(), 400);
    let malformed = conditional_move(app.root(), "/tmp.md", "/doc.md", true, Some("x")).await;
    assert_eq!(malformed.status(), 400);
}

#[tokio::test]
async fn a_target_condition_on_a_hidden_destination_answers_like_without_it() {
    let app = TestApp::spawn().await;
    app.user("alice").put_text("/mine/tmp.md", "new").await;
    let hidden = etag_of(&app.root().put_text("/private/doc.md", "old").await);
    restrict(&app, "/private", "bob").await;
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
        Some(&hidden),
    )
    .await;
    assert_eq!(plain.status(), 404);
    assert_eq!(conditional.status(), 404);
}
