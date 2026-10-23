mod common;

use agent_fs_proto::api::{
    AclEntry, CreateLinkRequest, DeleteFolderRequest, DeleteFolderResponse, PrincipalType,
    PutAnchorRequest, SetAclRequest,
};
use agent_fs_proto::path::FsPath;
use common::{Actor, JwtIssuer, TestApp, add_anchor, assert_carrier_invariant, count};
use reqwest::{Method, StatusCode};

const WRITER_SCOPE: &str = "fs:read fs:write";

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

async fn delete_folder(actor: Actor<'_>, path: &str) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/delete-folder")
        .json(&DeleteFolderRequest { path: p(path) })
        .send()
        .await
        .unwrap()
}

async fn delete_folder_with_token(app: &TestApp, token: &str, path: &str) -> StatusCode {
    app.client
        .post(app.url("/v1/delete-folder"))
        .bearer_auth(token)
        .json(&DeleteFolderRequest { path: p(path) })
        .send()
        .await
        .unwrap()
        .status()
}

async fn create_link(app: &TestApp, path: &str, target: &str, traverse: bool) {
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

#[tokio::test]
async fn deletes_everything_under_the_folder() {
    let app = TestApp::spawn().await;
    for f in ["/d/a.md", "/d/b/c.md", "/keep.md"] {
        app.root().put_text(f, "x").await;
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
               AND content_sha256 IS NOT NULL AND size_bytes = 1"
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
    app.root().put_text("/d/a.md", "x").await;
    app.root().put_text("/real/r.md", "x").await;
    let anchor = PutAnchorRequest {
        path: p("/d/kept"),
        snapshots: Some(true),
    };
    let anchored = app
        .root()
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor)
        .send()
        .await
        .unwrap();
    assert!(anchored.status().is_success());
    create_link(&app, "/d/ref", "/real", false).await;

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

    app.root().put_text("/e/a.md", "x").await;
    app.root().put_text("/e/ro/b.md", "x").await;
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
    assert_eq!(delete_folder(app.user("alice"), "/e").await.status(), 403);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/e/a.md'").await,
        1
    );
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn outside_links_into_the_folder_are_unlinked() {
    let app = TestApp::spawn().await;
    app.root().put_text("/projects/p-1/t.md", "x").await;
    create_link(&app, "/team-root/p-1", "/projects/p-1", true).await;
    create_link(&app, "/team-root/t.md", "/projects/p-1/t.md", false).await;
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
    app.root().put_text("/f.md", "x").await;
    app.root().put_text("/real/r.md", "x").await;
    create_link(&app, "/ref", "/real", false).await;
    assert_eq!(delete_folder(app.root(), "/").await.status(), 400);
    assert_eq!(delete_folder(app.root(), "/f.md").await.status(), 400);
    assert_eq!(delete_folder(app.root(), "/ref").await.status(), 400);
    assert_eq!(delete_folder(app.root(), "/missing").await.status(), 404);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE kind <> 'dir'").await,
        3
    );
}

#[tokio::test]
async fn hidden_targets_answer_not_found() {
    let app = TestApp::spawn().await;
    let bob_only = [("user", "bob", true, true)];
    app.root().put_text("/secret.md", "x").await;
    app.make_carrier("/secret.md", &bob_only).await;
    app.root().put_text("/implicit/inner/f.md", "x").await;
    app.make_carrier("/implicit/inner", &bob_only).await;
    app.root().put_text("/anchored/f.md", "x").await;
    app.make_carrier("/anchored", &bob_only).await;
    app.root().put_text("/target/sub/t.md", "x").await;
    add_anchor(&app, "/target").await;
    app.add_link("/hidden-dir/ref", "/target", true).await;
    app.make_carrier("/hidden-dir", &bob_only).await;
    let alice = || app.user("alice");

    let cases = [
        ("/secret.md", "a hidden file"),
        ("/implicit", "a folder whose content is all hidden"),
        ("/anchored", "an unreadable anchor"),
        ("/hidden-dir/ref", "a hidden link"),
        ("/hidden-dir/ref/sub", "a folder through a hidden link"),
    ];
    for (path, case) in cases {
        assert_eq!(delete_folder(alice(), path).await.status(), 404, "{case}");
    }
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op IN ('delete', 'unlink')"
        )
        .await,
        0
    );
    assert_eq!(delete_folder(app.root(), "/secret.md").await.status(), 400);
    assert_eq!(
        delete_folder(app.root(), "/hidden-dir/ref").await.status(),
        400
    );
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
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", WRITER_SCOPE, None);
    let scoped = issuer.token(&app.tenant, "scoped", WRITER_SCOPE, Some(&["/a"]));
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
    add_anchor(&app, "/outside").await;
    app.add_link("/a/out", "/outside", true).await;

    let refused = [
        ("/b", "a folder outside paths"),
        ("/a/out/sub", "a folder through a link out of paths"),
    ];
    for (path, case) in refused {
        assert_eq!(
            delete_folder_with_token(&app, &scoped, path).await,
            403,
            "{case}"
        );
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'delete'").await,
        0
    );
    assert_eq!(delete_folder_with_token(&app, &scoped, "/a/in").await, 200);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/a/in/f.md'").await,
        0
    );
}
