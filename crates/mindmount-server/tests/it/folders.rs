use crate::common;

use common::{Actor, READ_WRITE_SCOPES, TestApp, assert_carrier_invariant, count, p};
use mindmount_proto::api::{
    AclEntry, DeleteFolderRequest, DeleteFolderResponse, MoveRequest, PrincipalType, SetAclRequest,
};
use mindmount_proto::error::ErrorCode;
use reqwest::Method;

/// The refusal of a move or delete of a folder with its own ACL without write access above it.
pub(crate) const NO_WRITE_ABOVE: &str = "moving or deleting a file or folder with its own ACL needs write access on the folder above it";
/// Alice's entry in an ACL that lets her read and write.
pub(crate) const ALICE_WRITES: (&str, &str, bool, bool) = ("user", "alice", true, true);

pub(crate) async fn delete_folder(actor: Actor<'_>, path: &str) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/delete-folder")
        .json(&DeleteFolderRequest { path: p(path) })
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn deletes_everything_under_the_folder() {
    let app = TestApp::spawn().await;
    for f in ["/d/a.md", "/d/b/c.md", "/keep.md"] {
        app.root().seed_text(f, "x").await;
    }
    let response = delete_folder(app.user("alice"), "/d").await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .json::<DeleteFolderResponse>()
            .await
            .unwrap()
            .deleted,
        2
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind = 'file'").await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'delete' AND path IN ('/d/a.md', '/d/b/c.md')
               AND content_hash IS NOT NULL AND size_bytes = 1"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(DISTINCT operation_id) FROM changes WHERE op = 'delete'"
        )
        .await,
        1
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn writers_delete_anchors_and_links_but_read_only_parts_block_everything() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/d/a.md", "x").await;
    app.root().seed_text("/real/r.md", "x").await;
    app.anchor("/d/kept", None).await;
    app.link("/d/ref", "/real", false).await;

    assert_eq!(delete_folder(app.user("alice"), "/d").await.status(), 200);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/d' OR path LIKE '/d/%'"
        )
        .await,
        0
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/real/r.md'").await,
        1,
        "the link's target is kept"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'unlink' AND path = '/d/ref'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'delete' AND path = '/d/kept'"
        )
        .await,
        1
    );

    app.root().seed_text("/e/a.md", "x").await;
    app.root().seed_text("/e/ro/b.md", "x").await;
    let acl = SetAclRequest {
        path: p("/e/ro"),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: "alice".into(),
            can_read: true,
            can_write: false,
        }],
    };
    let set = app
        .root()
        .request(Method::PUT, "/v1/acl")
        .json(&acl)
        .send()
        .await
        .unwrap();
    assert!(set.status().is_success());
    common::assert_refused(
        delete_folder(app.user("alice"), "/e").await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/e/a.md'").await,
        1
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn outside_links_into_the_folder_are_unlinked() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p-1/t.md", "x").await;
    app.link("/team-root/p-1", "/projects/p-1", true).await;
    app.link("/team-root/t.md", "/projects/p-1/t.md", false)
        .await;
    assert_eq!(delete_folder(app.root(), "/projects").await.status(), 200);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/team-root/%'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'unlink'
               AND path IN ('/team-root/p-1', '/team-root/t.md')"
        )
        .await,
        2
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn invalid_targets() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f.md", "x").await;
    app.root().seed_text("/real/r.md", "x").await;
    app.link("/ref", "/real", false).await;
    common::assert_refused(
        delete_folder(app.root(), "/").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_folder(app.root(), "/f.md").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_folder(app.root(), "/ref").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_folder(app.root(), "/missing").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind <> 'dir'").await,
        3
    );
}

#[tokio::test]
async fn hidden_targets_answer_not_found() {
    let app = TestApp::spawn().await;
    let bob_only = [("user", "bob", true, true)];
    app.root().seed_text("/secret.md", "x").await;
    app.db_make_carrier("/secret.md", &bob_only).await;
    app.root().seed_text("/implicit/inner/f.md", "x").await;
    app.db_make_carrier("/implicit/inner", &bob_only).await;
    app.root().seed_text("/anchored/f.md", "x").await;
    app.db_make_carrier("/anchored", &bob_only).await;
    app.root().seed_text("/target/sub/t.md", "x").await;
    app.db_insert_anchor("/target").await;
    app.db_insert_link("/hidden-dir/ref", "/target", true).await;
    app.db_make_carrier("/hidden-dir", &bob_only).await;
    let alice = || app.user("alice");

    let cases = [
        ("/secret.md", "a hidden file"),
        ("/implicit", "a folder whose content is all hidden"),
        ("/anchored", "an unreadable anchor"),
        ("/hidden-dir/ref", "a hidden link"),
        ("/hidden-dir/ref/sub", "a folder through a hidden link"),
    ];
    for (path, _case) in cases {
        common::assert_refused(delete_folder(alice(), path).await, 404, ErrorCode::NotFound).await;
    }
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op IN ('delete', 'unlink')"
        )
        .await,
        0
    );
    common::assert_refused(
        delete_folder(app.root(), "/secret.md").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_folder(app.root(), "/hidden-dir/ref").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(
        delete_folder(app.root(), "/hidden-dir/ref/sub")
            .await
            .status(),
        200
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/target/sub/t.md'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn tokens_keep_their_paths_restriction_on_folder_deletes() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let unrestricted = issuer.token(&app.tenant, "boss", READ_WRITE_SCOPES, None);
    let scoped = issuer.token(&app.tenant, "scoped", READ_WRITE_SCOPES, Some(&["/a"]));
    for file in ["/a/in/f.md", "/b/g.md", "/outside/sub/t.md"] {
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
        ("/b", "a folder outside paths"),
        ("/a/out/sub", "a folder through a link out of paths"),
    ];
    for (path, _case) in refused {
        common::assert_refused(
            delete_folder(app.with_token(&scoped), path).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'delete'").await,
        0
    );
    assert_eq!(
        delete_folder(app.with_token(&scoped), "/a/in")
            .await
            .status(),
        200
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/a/in/f.md'").await,
        0
    );
}

/// A subtree of exactly the cap is deleted and moved; one node more is refused whole,
/// before anything changes.
#[tokio::test]
async fn a_subtree_over_the_cap_is_too_large_to_delete_or_move() {
    let app = TestApp::spawn_with(|config| config.limits.listing.max_subtree_nodes = 3).await;
    for path in [
        "/small/a", "/small/b", "/small/c", "/big/a", "/big/b", "/big/c", "/big/d",
    ] {
        app.root().seed_text(path, "x").await;
    }
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path LIKE '/small/%'"
        )
        .await,
        3
    );

    let big_rows = || count(&app, "SELECT count(*) FROM nodes WHERE path LIKE '/big/%'");
    let too_large_message =
        "the folder holds more than 3 entries; delete or move it in smaller parts";

    let refused = delete_folder(app.root(), "/big").await;
    let error = common::assert_refused(refused, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.message, too_large_message);
    assert_eq!(big_rows().await, 4);

    let refused = app
        .root()
        .move_path(&MoveRequest {
            from: p("/big"),
            to: p("/moved"),
            overwrite: false,
            target_if_match: None,
            executable: None,
        })
        .await;
    let error = common::assert_refused(refused, 413, ErrorCode::TooLarge).await;
    assert_eq!(error.message, too_large_message);
    assert_eq!(big_rows().await, 4);
    assert_eq!(app.root().get_file("/moved/a").await.status(), 404);

    let moved = app
        .root()
        .move_path(&MoveRequest {
            from: p("/small"),
            to: p("/moved"),
            overwrite: false,
            target_if_match: None,
            executable: None,
        })
        .await;
    assert_eq!(moved.status(), 200);
    assert_eq!(delete_folder(app.root(), "/moved").await.status(), 200);
}

#[tokio::test]
async fn deleting_a_folder_with_its_own_acl_needs_write_access_above_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/a/f.md", "x").await;
    app.db_make_carrier("/projects", &[]).await;
    app.db_make_carrier("/projects/a", &[ALICE_WRITES]).await;

    let refused = common::assert_refused(
        delete_folder(app.user("alice"), "/projects/a").await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(refused.message, NO_WRITE_ABOVE);
    assert_eq!(
        app.user("alice")
            .get_file("/projects/a/f.md")
            .await
            .status(),
        200,
        "the file and Alice's entry are kept"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'delete'").await,
        0
    );

    app.db_make_carrier("/projects", &[ALICE_WRITES]).await;
    assert_eq!(
        delete_folder(app.user("alice"), "/projects/a")
            .await
            .status(),
        200
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn a_plain_folder_holding_folders_with_their_own_acl_needs_write_access_above_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/lock/mid/one/f.md", "x").await;
    app.db_make_carrier("/lock", &[]).await;
    app.db_make_carrier("/lock/mid/one", &[ALICE_WRITES]).await;

    let refused = common::assert_refused(
        delete_folder(app.user("alice"), "/lock/mid").await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(refused.message, NO_WRITE_ABOVE);
    assert_eq!(
        app.user("alice")
            .get_file("/lock/mid/one/f.md")
            .await
            .status(),
        200
    );
}

#[tokio::test]
async fn folders_inside_a_writable_folder_are_deleted_as_before() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/a/plain/f.md", "x").await;
    app.root().seed_text("/projects/a/own/f.md", "x").await;
    app.db_make_carrier("/projects", &[]).await;
    app.db_make_carrier("/projects/a", &[ALICE_WRITES]).await;
    app.db_make_carrier("/projects/a/own", &[ALICE_WRITES])
        .await;

    for folder in ["/projects/a/plain", "/projects/a/own"] {
        assert_eq!(
            delete_folder(app.user("alice"), folder).await.status(),
            200,
            "{folder}"
        );
    }
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn a_folder_with_an_empty_acl_is_deleted_by_admins_only() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/a/f.md", "x").await;
    app.db_make_carrier("/projects/a", &[]).await;

    common::assert_refused(
        delete_folder(app.user("alice"), "/projects/a").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(delete_folder(app.root(), "/projects/a").await.status(), 200);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn a_history_anchor_needs_no_write_access_above_it() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/a/h/f.md", "x").await;
    app.anchor("/projects/a/h", None).await;
    app.db_make_carrier("/projects", &[]).await;
    app.db_make_carrier("/projects/a", &[ALICE_WRITES]).await;

    assert_eq!(
        delete_folder(app.user("alice"), "/projects/a/h")
            .await
            .status(),
        200
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn a_closed_root_protects_top_level_folders() {
    let app = TestApp::spawn().await;
    for folder in ["/team", "/other"] {
        app.root().seed_text(&format!("{folder}/f.md"), "x").await;
        app.db_make_carrier(folder, &[ALICE_WRITES]).await;
    }
    let alice = || app.user("alice");
    assert_eq!(
        delete_folder(alice(), "/other").await.status(),
        200,
        "a new tenant's root lets everyone write"
    );

    app.db_make_carrier("/", &[]).await;
    assert_eq!(alice().get_file("/team/f.md").await.status(), 200);
    alice().seed_text("/team/new.md", "x").await;
    let refused = common::assert_refused(
        delete_folder(alice(), "/team").await,
        403,
        ErrorCode::Forbidden,
    )
    .await;
    assert_eq!(refused.message, NO_WRITE_ABOVE);
    assert_carrier_invariant(&app).await;
}
