use crate::common;

use agent_fs_proto::api::{
    AclEntry, AclResponse, PrincipalType, ReadableIdsResponse, SetAclRequest,
};
use agent_fs_proto::path::FsPath;
use common::{Actor, JwtIssuer, TestApp, assert_carrier_invariant, count};
use reqwest::Method;

const ADMIN_SCOPE: &str = "fs:read fs:write fs:admin";

fn user(id: &str, write: bool) -> AclEntry {
    AclEntry {
        principal_type: PrincipalType::User,
        principal_id: id.into(),
        can_read: true,
        can_write: write,
    }
}

fn set_acl_body(path: &str, entries: Vec<AclEntry>) -> SetAclRequest {
    SetAclRequest {
        path: FsPath::parse(path).unwrap(),
        entries,
    }
}

async fn set_acl_as(actor: &Actor<'_>, path: &str, entries: Vec<AclEntry>) -> reqwest::Response {
    actor
        .request(Method::PUT, "/v1/acl")
        .json(&set_acl_body(path, entries))
        .send()
        .await
        .unwrap()
}

async fn set_acl(app: &TestApp, path: &str, entries: Vec<AclEntry>) -> reqwest::Response {
    set_acl_as(&app.root(), path, entries).await
}

async fn acl_query(actor: &Actor<'_>, method: Method, path: &str) -> reqwest::Response {
    actor
        .request(method, "/v1/acl")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}

async fn get_acl(app: &TestApp, path: &str) -> AclResponse {
    let response = acl_query(&app.root(), Method::GET, path).await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn restricting_a_folder_hides_existing_files_immediately() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 200);

    assert_eq!(
        set_acl(&app, "/team", vec![user("bob", true)])
            .await
            .status(),
        200
    );

    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);
    assert_eq!(app.user("bob").get_file("/team/x.md").await.status(), 200);
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn nested_overrides_survive_parent_changes_and_removal_restores_inheritance() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    app.root().put_text("/team/sub/y.md", "y").await;
    set_acl(&app, "/team", vec![user("bob", true)]).await;
    set_acl(&app, "/team/sub", vec![user("alice", true)]).await;
    set_acl(&app, "/team", vec![user("carol", true)]).await;
    assert_eq!(
        app.user("alice").get_file("/team/sub/y.md").await.status(),
        200
    );
    assert_eq!(
        app.user("carol").get_file("/team/sub/y.md").await.status(),
        404
    );
    assert_carrier_invariant(&app).await;

    let removed = acl_query(&app.root(), Method::DELETE, "/team").await;

    assert_eq!(removed.status(), 204);
    assert_eq!(
        app.user("dave").get_file("/team/x.md").await.status(),
        200,
        "back to tenant:*"
    );
    assert_eq!(
        app.user("dave").get_file("/team/sub/y.md").await.status(),
        404,
        "nested carrier kept"
    );
    assert_carrier_invariant(&app).await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/team'").await,
        0,
        "the unused anchor is removed"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'acl'").await,
        4,
        "one acl audit row per change"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'acl' AND old_acl_node_id IS NULL"
        )
        .await,
        0,
        "every acl row records the previous carrier"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'acl' AND path = '/team'
               AND old_acl_node_id = (SELECT id FROM nodes WHERE path = '/')"
        )
        .await,
        1,
        "the first change on /team replaced the root's carrier"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes
             WHERE op = 'policy' AND path = '/team' AND context->>'deleted' = 'true'"
        )
        .await,
        1,
        "the removed unused anchor is audited"
    );
}

#[tokio::test]
async fn file_level_acl_survives_overwrites_and_root_cannot_be_removed() {
    let app = TestApp::spawn().await;
    app.root().put_text("/secret.md", "x").await;
    set_acl(&app, "/secret.md", vec![user("bob", false)]).await;
    assert_eq!(app.user("alice").get_file("/secret.md").await.status(), 404);
    assert_eq!(
        app.user("bob").put_text("/secret.md", "y").await.status(),
        403
    );

    app.root().put_text("/secret.md", "z").await;
    assert_eq!(
        app.user("alice").get_file("/secret.md").await.status(),
        404,
        "overwriting a file that is its own carrier keeps its ACL"
    );
    assert_carrier_invariant(&app).await;

    assert_eq!(
        acl_query(&app.root(), Method::DELETE, "/secret.md")
            .await
            .status(),
        204
    );
    assert_eq!(app.user("alice").get_file("/secret.md").await.status(), 200);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/secret.md'").await,
        1,
        "a file is never removed with its ACL"
    );
    assert_carrier_invariant(&app).await;

    let root = acl_query(&app.root(), Method::DELETE, "/").await;
    assert_eq!(root.status(), 400);
    let not_a_carrier = acl_query(&app.root(), Method::DELETE, "/nothing").await;
    assert_eq!(not_a_carrier.status(), 400);
    let error: serde_json::Value = not_a_carrier.json().await.unwrap();
    assert_eq!(error["path"], "/nothing", "errors name the requested path");
}

#[tokio::test]
async fn get_acl_reports_explicit_and_inherited() {
    let app = TestApp::spawn().await;
    set_acl(&app, "/team", vec![user("bob", true)]).await;

    let inherited = get_acl(&app, "/team/a/b.md").await;
    assert!(!inherited.explicit);
    assert_eq!(inherited.carrier_path.as_str(), "/team");
    assert_eq!(inherited.path.as_str(), "/team/a/b.md");
    assert_eq!(inherited.entries, vec![user("bob", true)]);

    let explicit = get_acl(&app, "/team").await;
    assert!(explicit.explicit);
    assert_eq!(explicit.carrier_id, inherited.carrier_id);

    let root = get_acl(&app, "/").await;
    assert!(root.explicit);
    assert_eq!(
        root.entries,
        vec![AclEntry {
            principal_type: PrincipalType::Tenant,
            principal_id: "*".into(),
            can_read: true,
            can_write: true,
        }]
    );
}

#[tokio::test]
async fn acl_entries_are_capped() {
    let app = TestApp::spawn().await;
    let entries = |n: usize| (0..n).map(|i| user(&format!("u{i}"), false)).collect();

    let too_many = set_acl(&app, "/x", entries(1_001)).await;
    assert_eq!(too_many.status(), 413);
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/x'").await,
        0
    );

    assert_eq!(set_acl(&app, "/x", entries(1_000)).await.status(), 200);
    assert_eq!(
        count(&app, "SELECT count(*) FROM acl_entries").await,
        1_001,
        "the root's tenant entry and the 1,000 new ones"
    );
    assert_eq!(get_acl(&app, "/x").await.entries.len(), 1_000);
}

#[tokio::test]
async fn acl_changes_need_admin_and_validate_entries() {
    let app = TestApp::spawn().await;
    let forbidden = set_acl_as(&app.user("alice"), "/x", vec![user("a", true)]).await;
    assert_eq!(forbidden.status(), 403);
    assert_eq!(
        acl_query(&app.user("alice"), Method::GET, "/x")
            .await
            .status(),
        403
    );
    assert_eq!(
        acl_query(&app.user("alice"), Method::DELETE, "/x")
            .await
            .status(),
        403
    );

    let write_without_read = AclEntry {
        principal_type: PrincipalType::User,
        principal_id: "a".into(),
        can_read: false,
        can_write: true,
    };
    let tenant_not_star = AclEntry {
        principal_type: PrincipalType::Tenant,
        principal_id: "a".into(),
        can_read: true,
        can_write: false,
    };
    let invalid = [
        vec![write_without_read],
        vec![tenant_not_star],
        vec![user("", false)],
        vec![user(&"p".repeat(513), false)],
        vec![user("a\0b", false)],
        vec![user("a", true), user("a", false)],
    ];
    for entries in invalid {
        assert_eq!(
            set_acl(&app, "/x", entries.clone()).await.status(),
            400,
            "{entries:?}"
        );
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/x'").await,
        0
    );
}

#[tokio::test]
async fn readable_ids_endpoint() {
    let app = TestApp::spawn().await;
    set_acl(&app, "/team", vec![user("bob", true)]).await;

    let bob: ReadableIdsResponse = app
        .user("bob")
        .request(Method::GET, "/v1/acl/readable-ids")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!bob.all);
    assert_eq!(bob.ids.len(), 2);

    let root: ReadableIdsResponse = app
        .root()
        .request(Method::GET, "/v1/acl/readable-ids")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(root.all);

    let no_read = app
        .user("bob")
        .scope("fs:write")
        .request(Method::GET, "/v1/acl/readable-ids")
        .send()
        .await
        .unwrap();
    assert_eq!(no_read.status(), 403);
}

#[tokio::test]
async fn acl_through_a_link_applies_to_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    app.db_insert_anchor("/team").await;
    app.db_insert_link("/shortcut", "/team", true).await;

    let response: AclResponse = set_acl(&app, "/shortcut", vec![user("bob", true)])
        .await
        .json()
        .await
        .unwrap();

    assert_eq!(response.path.as_str(), "/shortcut");
    assert_eq!(response.carrier_path.as_str(), "/team");
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 404);
    assert_carrier_invariant(&app).await;
}

/// A non-admin gets the same answer whatever is stored on the way, and an admin (who
/// bypasses the ACL) can manage the ACL through a link others cannot see.
#[tokio::test]
async fn hidden_links_do_not_change_the_answer() {
    let app = TestApp::spawn().await;
    app.root().put_text("/team/x.md", "x").await;
    app.make_carrier("/hidden", &[("user", "bob", true, true)])
        .await;
    app.db_insert_anchor("/team").await;
    app.db_insert_link("/hidden/l", "/team", true).await;
    let alice = app.user("alice");

    for method in [Method::GET, Method::DELETE] {
        let through_link = acl_query(&alice, method.clone(), "/hidden/l/x.md").await;
        let missing = acl_query(&alice, method, "/nowhere/x.md").await;
        assert_eq!(through_link.status(), 403);
        assert_eq!(missing.status(), 403);
    }
    let through_link = set_acl_as(&alice, "/hidden/l", vec![user("alice", true)]).await;
    assert_eq!(through_link.status(), 403);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE path = '/team' AND id = acl_node_id"
        )
        .await,
        0,
        "nothing changed"
    );

    let admin = app.user("ops").scope(ADMIN_SCOPE);
    assert_eq!(
        set_acl_as(&admin, "/hidden/l", vec![user("carol", true)])
            .await
            .status(),
        200
    );
    let inherited: AclResponse = acl_query(&admin, Method::GET, "/hidden/l/x.md")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(inherited.carrier_path.as_str(), "/team");
    assert_eq!(inherited.entries, vec![user("carol", true)]);
    assert_carrier_invariant(&app).await;
}

async fn status_with_token(
    app: &TestApp,
    token: &str,
    method: Method,
    path: &str,
) -> reqwest::StatusCode {
    let builder = app.client.request(method.clone(), app.url("/v1/acl"));
    let builder = if method == Method::PUT {
        builder.json(&set_acl_body(path, vec![user("bob", true)]))
    } else {
        builder.query(&[("path", path)])
    };
    builder.bearer_auth(token).send().await.unwrap().status()
}

async fn put_with_token(app: &TestApp, token: &str, path: &str) {
    let response = app
        .client
        .put(app.url(&Actor::file_url(path)))
        .bearer_auth(token)
        .body("x")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{path}");
}

/// `fs:admin` bypasses the ACL but not the token's `paths`: the requested and the physical
/// path must both be inside them, even when a file obstructs the route.
#[tokio::test]
async fn admin_tokens_keep_their_paths_restriction() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPE, None);
    let scoped = issuer.token(&app.tenant, "scoped", ADMIN_SCOPE, Some(&["/a"]));
    put_with_token(&app, &unrestricted, "/a/in.md").await;
    put_with_token(&app, &unrestricted, "/secret/f.md").await;
    app.db_insert_anchor("/secret").await;
    app.db_insert_link("/a/out", "/secret", true).await;
    app.db_insert_link("/a/to-file", "/secret/f.md", true).await;

    let outside = [
        "/secret",
        "/secret/f.md/x",
        "/a/out",
        "/a/out/f.md",
        "/a/to-file/x",
    ];
    for path in outside {
        for method in [Method::PUT, Method::GET, Method::DELETE] {
            assert_eq!(
                status_with_token(&app, &scoped, method.clone(), path).await,
                403,
                "{method} {path}"
            );
        }
    }
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM nodes WHERE id = acl_node_id AND path <> '/'"
        )
        .await,
        0,
        "nothing outside the paths became a carrier"
    );

    for (method, expected) in [
        (Method::PUT, 200),
        (Method::GET, 200),
        (Method::DELETE, 204),
    ] {
        assert_eq!(
            status_with_token(&app, &scoped, method.clone(), "/a/in.md").await,
            expected,
            "{method}"
        );
    }

    assert_carrier_invariant(&app).await;
}

async fn readable_ids_with_token(app: &TestApp, token: &str) -> ReadableIdsResponse {
    let response = app
        .client
        .get(app.url("/v1/acl/readable-ids"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn carrier_id_with_token(app: &TestApp, token: &str, path: &str) -> uuid::Uuid {
    let response = app
        .client
        .get(app.url("/v1/acl"))
        .query(&[("path", path)])
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    response.json::<AclResponse>().await.unwrap().carrier_id
}

fn sorted(mut ids: Vec<uuid::Uuid>) -> Vec<uuid::Uuid> {
    ids.sort();
    ids
}

/// A carrier on or above an allowed prefix governs content inside it, and one below it lies
/// inside it; a carrier elsewhere is left out, and the prefixes are echoed for the rest.
#[tokio::test]
async fn readable_ids_respect_the_token_paths() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPE, None);
    for (path, entries) in [
        ("/a", vec![user("reader", false)]),
        ("/a/sub", vec![user("reader", false)]),
        ("/b", vec![user("reader", false)]),
    ] {
        let response = app
            .client
            .put(app.url("/v1/acl"))
            .json(&set_acl_body(path, entries))
            .bearer_auth(&unrestricted)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
    let mut ids = std::collections::HashMap::new();
    for path in ["/", "/a", "/a/sub", "/b"] {
        ids.insert(path, carrier_id_with_token(&app, &unrestricted, path).await);
    }
    let in_scope = sorted(vec![ids["/"], ids["/a"], ids["/a/sub"]]);

    let scoped_admin = issuer.token(&app.tenant, "scoped", ADMIN_SCOPE, Some(&["/a"]));
    let admin = readable_ids_with_token(&app, &scoped_admin).await;
    assert!(!admin.all);
    assert_eq!(sorted(admin.ids), in_scope);
    assert_eq!(admin.paths, Some(vec![FsPath::parse("/a").unwrap()]));

    let scoped_reader = issuer.token(&app.tenant, "reader", "fs:read", Some(&["/a"]));
    let reader = readable_ids_with_token(&app, &scoped_reader).await;
    assert!(!reader.all);
    assert_eq!(sorted(reader.ids), in_scope, "/b is outside the paths");

    let reader_everywhere = issuer.token(&app.tenant, "reader", "fs:read", None);
    let everywhere = readable_ids_with_token(&app, &reader_everywhere).await;
    assert_eq!(
        sorted(everywhere.ids),
        sorted(vec![ids["/"], ids["/a"], ids["/a/sub"], ids["/b"]])
    );
    assert_eq!(everywhere.paths, None);

    let admin_everywhere = readable_ids_with_token(&app, &unrestricted).await;
    assert!(admin_everywhere.all);
}
