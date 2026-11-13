use crate::common;

use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, assert_carrier_invariant, count};
use mindmount_proto::api::{AclEntry, PrincipalType, PutAnchorRequest, SetAclRequest};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use reqwest::Method;

fn anchor_body(path: &str) -> PutAnchorRequest {
    PutAnchorRequest {
        path: FsPath::parse(path).unwrap(),
        history: None,
        window_days: None,
    }
}

async fn put_anchor(app: &TestApp, path: &str) -> reqwest::Response {
    app.root()
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor_body(path))
        .send()
        .await
        .unwrap()
}

async fn delete_anchor(app: &TestApp, path: &str) -> reqwest::Response {
    app.root()
        .request(Method::DELETE, "/v1/anchors")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}

/// Anchors at `path`, with the policy rows written there.
async fn anchor_rows(app: &TestApp, path: &str) -> (i64, i64) {
    let tenant = app.tenant_id().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE path = $1 AND kind = 'dir'),
                (SELECT count(*) FROM changes WHERE op = 'policy' AND path = $1)",
    )
    .bind(path)
    .fetch_one(&mut *tx)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_put_anchor_makes_an_explicit_folder_once() {
    let app = TestApp::spawn().await;
    let created = put_anchor(&app, "/notes").await;
    assert_eq!(created.status(), 200);
    assert!(!created.json::<EntryMeta>().await.unwrap().implicit);
    assert_eq!(put_anchor(&app, "/notes").await.status(), 200);
    assert_eq!(anchor_rows(&app, "/notes").await, (1, 2));
    assert_carrier_invariant(&app).await;
}

#[tokio::test]
async fn deleting_a_carrier_anchor_restores_inheritance() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/team/x.md", "x").await;
    let acl = SetAclRequest {
        path: FsPath::parse("/team").unwrap(),
        entries: vec![AclEntry {
            principal_type: PrincipalType::User,
            principal_id: "bob".into(),
            can_read: true,
            can_write: true,
        }],
    };
    app.root()
        .request(Method::PUT, "/v1/acl")
        .json(&acl)
        .send()
        .await
        .unwrap();
    common::assert_refused(
        app.user("alice").get_file("/team/x.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;

    assert_eq!(delete_anchor(&app, "/team").await.status(), 204);
    assert_eq!(app.user("alice").get_file("/team/x.md").await.status(), 200);
    assert_carrier_invariant(&app).await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes
             WHERE op = 'acl' AND path = '/team' AND context->'acl_entries' = '[]'::jsonb
               AND acl_node_id = (SELECT id FROM nodes WHERE path = '/')
               AND old_acl_node_id IS NOT NULL
               AND old_acl_node_id <> (SELECT id FROM nodes WHERE path = '/')"
        )
        .await,
        1,
        "removing the carrier writes an acl row"
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes
             WHERE op = 'policy' AND path = '/team'
               AND context = '{\"deleted\": true, \"caller_context\": null}'::jsonb"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn anchor_changes_write_policy_audit_rows() {
    let app = TestApp::spawn().await;
    assert_eq!(put_anchor(&app, "/notes").await.status(), 200);
    assert_eq!(put_anchor(&app, "/notes").await.status(), 200);
    assert_eq!(delete_anchor(&app, "/notes").await.status(), 204);

    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM changes WHERE op = 'policy' AND path = '/notes'"
        )
        .await,
        3
    );
    for (sql, expected, what) in [
        (
            "SELECT count(*) FROM changes
             WHERE op = 'policy' AND context =
                 '{\"caller_context\": null, \"history\": null, \"window_days\": null}'::jsonb",
            2,
            "set",
        ),
        (
            "SELECT count(*) FROM changes WHERE op = 'policy' AND context->>'deleted' = 'true'",
            1,
            "delete",
        ),
    ] {
        assert_eq!(count(&app, sql).await, expected, "{what}");
    }
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes WHERE op = 'acl'").await,
        0,
        "the anchor was never a carrier"
    );
}

#[tokio::test]
async fn invalid_anchor_operations() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/f.md", "x").await;
    common::assert_refused(
        put_anchor(&app, "/f.md").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_anchor(&app, "/").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_anchor(&app, "/f.md").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    common::assert_refused(
        delete_anchor(&app, "/missing").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
}

#[tokio::test]
async fn an_anchor_with_links_cannot_be_deleted() {
    let app = TestApp::spawn().await;
    app.db_insert_anchor("/team").await;
    app.db_insert_link("/l", "/team", true).await;
    common::assert_refused(
        delete_anchor(&app, "/team").await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/team'").await,
        1
    );
}

#[tokio::test]
async fn anchor_changes_through_a_link_apply_to_the_target() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/team/x.md", "x").await;
    app.db_insert_anchor("/team").await;
    app.db_make_carrier("/hidden", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/hidden/l", "/team", true).await;

    let denied = app
        .user("alice")
        .request(Method::PUT, "/v1/anchors")
        .json(&anchor_body("/hidden/l"))
        .send()
        .await
        .unwrap();
    common::assert_refused(denied, 403, ErrorCode::Forbidden).await;
    assert_eq!(anchor_rows(&app, "/team").await, (1, 0), "nothing changed");

    assert_eq!(put_anchor(&app, "/hidden/l").await.status(), 200);
    assert_eq!(anchor_rows(&app, "/team").await, (1, 1));
    assert_eq!(anchor_rows(&app, "/hidden/l").await, (0, 0));
    assert_carrier_invariant(&app).await;
}

/// `method` on `/v1/anchors` for `path` as `actor`.
async fn anchor_request(actor: &Actor<'_>, method: Method, path: &str) -> reqwest::Response {
    let builder = actor.request(method.clone(), "/v1/anchors");
    let builder = if method == Method::PUT {
        builder.json(&anchor_body(path))
    } else {
        builder.query(&[("path", path)])
    };
    builder.send().await.unwrap()
}

#[tokio::test]
async fn admin_tokens_keep_their_paths_restriction_on_anchors() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let scoped = issuer.token(&app.tenant, "scoped", ADMIN_SCOPES, Some(&["/a"]));
    app.db_insert_anchor("/secret").await;
    let unrestricted = issuer.token(&app.tenant, "boss", ADMIN_SCOPES, None);
    app.with_token(&unrestricted)
        .seed_text("/secret/f.md", "x")
        .await;
    app.db_insert_link("/a/out", "/secret", true).await;

    let scoped_actor = app.with_token(&scoped);
    for path in ["/secret", "/secret/f.md/x", "/a/out", "/b"] {
        for method in [Method::PUT, Method::DELETE] {
            common::assert_refused(
                anchor_request(&scoped_actor, method, path).await,
                403,
                ErrorCode::Forbidden,
            )
            .await;
        }
    }
    assert_eq!(
        anchor_rows(&app, "/secret").await,
        (1, 0),
        "nothing outside the paths changed"
    );
    assert_eq!(
        count(&app, "SELECT count(*) FROM nodes WHERE path = '/b'").await,
        0
    );

    assert_eq!(
        anchor_request(&scoped_actor, Method::PUT, "/a/inside")
            .await
            .status(),
        200
    );
    assert_eq!(
        anchor_request(&scoped_actor, Method::DELETE, "/a/inside")
            .await
            .status(),
        204
    );
    assert_carrier_invariant(&app).await;
}
