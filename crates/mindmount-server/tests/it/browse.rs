use crate::common;

use common::{Actor, JwtIssuer, READ_WRITE_SCOPES, TestApp};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse, NodeKind};
use reqwest::Method;

async fn list(actor: &Actor<'_>, path: &str, cursor: Option<&str>, limit: usize) -> ListResponse {
    let mut query = vec![("path", path.to_owned()), ("limit", limit.to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    let response = actor
        .request(Method::GET, "/v1/list")
        .query(&query)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "{}",
        response.text().await.unwrap_or_default()
    );
    response.json().await.unwrap()
}

async fn browse(actor: &Actor<'_>, route: &str, path: &str) -> reqwest::Response {
    actor
        .request(Method::GET, route)
        .query(&[("path", path)])
        .send()
        .await
        .unwrap()
}

fn names(listing: &ListResponse) -> Vec<String> {
    listing.entries.iter().map(|e| e.name.clone()).collect()
}

#[tokio::test]
async fn lists_files_and_implicit_folders_in_byte_order() {
    let app = TestApp::spawn().await;
    for path in ["/b.md", "/a/x.md", "/a/y/z.md", "/a.txt", "/C.md"] {
        app.root().seed_text(path, "x").await;
    }
    let root = list(&app.root(), "/", None, 100).await;
    assert_eq!(names(&root), vec!["C.md", "a", "a.txt", "b.md"]);
    let folder = root.entries.iter().find(|e| e.name == "a").unwrap();
    assert!(folder.implicit);
    assert_eq!(folder.kind, NodeKind::Dir);
    assert_eq!(
        names(&list(&app.root(), "/a", None, 100).await),
        vec!["x.md", "y"]
    );
}

#[tokio::test]
async fn anchor_with_children_is_listed_once() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/p/a/inner.md", "x").await;
    app.root().seed_text("/p/a.txt", "x").await;
    app.db_make_carrier("/p/a", &[("tenant", "*", true, true)])
        .await;
    let listing = list(&app.root(), "/p", None, 100).await;
    assert_eq!(names(&listing), vec!["a", "a.txt"]);
    assert!(!listing.entries[0].implicit, "the anchor row is explicit");
}

#[tokio::test]
async fn paginates_without_duplicates() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().seed_text(&format!("/d/f{i}.md"), "x").await;
    }
    app.root().seed_text("/d/f2/deeper.md", "x").await;
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list(&app.root(), "/d", cursor.as_deref(), 2).await;
        seen.extend(names(&page));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(
        seen,
        vec!["f0.md", "f1.md", "f2", "f2.md", "f3.md", "f4.md"]
    );
}

#[tokio::test]
async fn hides_unreadable_content_and_shows_folders_on_the_way_to_readable_content() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/private/s.md", "x").await;
    app.root().seed_text("/team/projects/p1/t.md", "x").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/team", &[]).await;
    app.db_make_carrier("/team/projects/p1", &[("user", "alice", true, true)])
        .await;

    let alice = app.user("alice");
    let root = list(&alice, "/", None, 100).await;
    assert_eq!(names(&root), vec!["team"]);
    assert_eq!(
        names(&list(&alice, "/team", None, 100).await),
        vec!["projects"]
    );
    assert_eq!(
        names(&list(&alice, "/team/projects", None, 100).await),
        vec!["p1"]
    );

    let anchor = browse(&alice, "/v1/stat", "/team").await;
    assert_eq!(
        anchor.status(),
        200,
        "an anchor on the way to readable content"
    );
    let anchor: EntryMeta = anchor.json().await.unwrap();
    assert_eq!(
        anchor,
        EntryMeta::implicit_dir(FsPath::parse("/team").unwrap(), false),
        "an unreadable anchor shows nothing of its own node, exactly as list shows it"
    );

    let readable_anchor: EntryMeta = browse(&alice, "/v1/stat", "/team/projects/p1")
        .await
        .json()
        .await
        .unwrap();
    assert!(!readable_anchor.implicit);
    assert!(readable_anchor.node_id.is_some());
    assert!(readable_anchor.can_write);
    common::assert_refused(
        browse(&alice, "/v1/stat", "/private").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        browse(&alice, "/v1/list", "/private").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}

#[tokio::test]
async fn links_are_listed_only_when_the_target_is_readable() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p1/t.md", "x").await;
    app.root().seed_text("/projects/p2/t.md", "x").await;
    app.db_make_carrier("/projects/p1", &[("user", "alice", true, true)])
        .await;
    app.db_make_carrier("/projects/p2", &[("user", "bob", true, true)])
        .await;
    app.db_insert_link("/me/p1", "/projects/p1", true).await;
    app.db_insert_link("/me/p2", "/projects/p2", true).await;

    let listing = list(&app.user("alice"), "/me", None, 100).await;
    assert_eq!(names(&listing), vec!["p1"]);
    assert_eq!(listing.entries[0].kind, NodeKind::Link);
    assert_eq!(
        listing.entries[0].link_target.as_ref().unwrap().as_str(),
        "/projects/p1"
    );

    let through = list(&app.user("alice"), "/me/p1", None, 100).await;
    assert_eq!(
        through.entries[0].path.as_str(),
        "/me/p1/t.md",
        "virtual path is kept"
    );
}

async fn all_pages(actor: &Actor<'_>, path: &str, limit: usize) -> Vec<String> {
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list(actor, path, cursor.as_deref(), limit).await;
        seen.extend(names(&page));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return seen,
        }
    }
}

/// Bytes below `/` sort before it, so `notes-1.md`…`notes.md` come before the rows of the
/// folder `notes/` in the index. With enough such siblings the walk stops before reaching
/// `notes/`; the folder must still appear, first and exactly once.
#[tokio::test]
async fn folders_that_prefix_a_sibling_name_are_never_skipped() {
    let app = TestApp::spawn().await;
    for path in [
        "/n/notes/x.md",
        "/n/notes-1.md",
        "/n/notes-2.md",
        "/n/notes-3.md",
        "/n/notes-4.md",
        "/n/notes.md",
    ] {
        app.root().seed_text(path, "x").await;
    }
    let expected = vec![
        "notes",
        "notes-1.md",
        "notes-2.md",
        "notes-3.md",
        "notes-4.md",
        "notes.md",
    ];
    for limit in 1..=3 {
        assert_eq!(
            all_pages(&app.root(), "/n", limit).await,
            expected,
            "limit {limit}"
        );
    }

    for path in ["/s/a!", "/s/a#", "/s/a$", "/s/a%", "/s/a/x"] {
        app.root().seed_text(path, "x").await;
    }
    assert_eq!(
        all_pages(&app.root(), "/s", 1).await,
        vec!["a", "a!", "a#", "a$", "a%"]
    );

    for path in [
        "/q/a/x",
        "/q/a-b/x",
        "/q/a-b-c/x",
        "/q/a-b-c-d.md",
        "/q/z1",
        "/q/z2",
    ] {
        app.root().seed_text(path, "x").await;
    }
    assert_eq!(
        all_pages(&app.root(), "/q", 1).await,
        vec!["a", "a-b", "a-b-c", "a-b-c-d.md", "z1", "z2"]
    );

    for path in [
        "/h/notes/x.md",
        "/h/notes-1.md",
        "/h/notes-2.md",
        "/h/notes.md",
    ] {
        app.root().seed_text(path, "x").await;
    }
    app.db_make_carrier("/h/notes", &[("user", "bob", true, true)])
        .await;
    for limit in 1..=2 {
        assert_eq!(
            all_pages(&app.user("alice"), "/h", limit).await,
            vec!["notes-1.md", "notes-2.md", "notes.md"],
            "a displaced folder with nothing readable below it stays hidden (limit {limit})"
        );
    }
}

async fn link_folder(app: &TestApp, link: &str, target: &str) {
    app.db_insert_anchor(target).await;
    app.db_insert_link(link, target, true).await;
}

#[tokio::test]
async fn listing_through_an_unreadable_link_is_not_found() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/doc.md", "x").await;
    app.db_make_carrier("/private", &[("user", "bob", true, true)])
        .await;
    link_folder(&app, "/private/alias", "/shared").await;

    let alice = app.user("alice");
    assert_eq!(
        names(&list(&alice, "/shared", None, 100).await),
        vec!["doc.md"]
    );
    let hidden = browse(&alice, "/v1/list", "/private/alias").await;
    // A link alice cannot read must not work, even to readable content.
    common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
}

#[tokio::test]
async fn links_to_targets_outside_the_token_paths_are_not_listed() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    let admin = app.with_token(&issuer.admin_token(&app.tenant));
    admin.seed_text("/me/target/a.md", "x").await;
    admin.seed_text("/projects/p1/t.md", "x").await;
    link_folder(&app, "/me/in", "/me/target").await;
    link_folder(&app, "/me/out", "/projects/p1").await;

    let reader = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/me"]));
    let listing = list(&app.with_token(&reader), "/me", None, 100).await;
    assert_eq!(names(&listing), vec!["in", "target"]);
}

#[tokio::test]
async fn stat_reports_files_implicit_folders_and_missing_paths() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/s/f.md", "abc").await;
    let root = app.root();
    let file: EntryMeta = browse(&root, "/v1/stat", "/s/f.md")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(file.size_bytes, Some(3));
    assert!(file.can_write);
    let folder: EntryMeta = browse(&root, "/v1/stat", "/s").await.json().await.unwrap();
    assert!(folder.implicit);
    common::assert_refused(
        browse(&root, "/v1/stat", "/nope").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    common::assert_refused(
        browse(&root, "/v1/list", "/nope").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}

/// What one `stat` answers: the status and, for a 200, the entry's kind, `implicit` and
/// `can_write`.
#[derive(Debug, PartialEq)]
struct StatAnswer {
    status: u16,
    entry: Option<(NodeKind, bool, bool)>,
}

async fn stat_answer(actor: &Actor<'_>, path: &str) -> StatAnswer {
    let response = browse(actor, "/v1/stat", path).await;
    let status = response.status().as_u16();
    if status != 200 {
        return refused(status);
    }
    let entry: EntryMeta = response.json().await.unwrap();
    found(entry.kind, entry.implicit, entry.can_write)
}

fn found(kind: NodeKind, implicit: bool, can_write: bool) -> StatAnswer {
    StatAnswer {
        status: 200,
        entry: Some((kind, implicit, can_write)),
    }
}

fn refused(status: u16) -> StatAnswer {
    StatAnswer {
        status,
        entry: None,
    }
}

/// Guards the answers of `stat` for every kind of path, whatever the queries behind them.
#[tokio::test]
async fn stat_answers_for_each_kind_of_path() {
    let (app, issuer) = TestApp::spawn_jwt().await;
    let admin = app.with_token(&issuer.admin_token(&app.tenant));
    for path in [
        "/docs/a.md",
        "/secret.md",
        "/team/t.md",
        "/locked/open/x.md",
    ] {
        admin.seed_text(path, "x").await;
    }
    app.db_make_carrier("/secret.md", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/team", &[("user", "alice", true, true)])
        .await;
    app.db_make_carrier("/locked", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/locked/open/x.md", &[("user", "alice", true, true)])
        .await;
    app.db_insert_link("/links/team", "/team", true).await;

    let alice_token = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, None);
    let docs_only_token = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, Some(&["/docs"]));
    let alice = app.with_token(&alice_token);
    let docs_only = app.with_token(&docs_only_token);
    let cases: [(&str, &Actor<'_>, &str, StatAnswer); 15] = [
        (
            "a file",
            &alice,
            "/docs/a.md",
            found(NodeKind::File, false, true),
        ),
        (
            "a file the caller cannot read",
            &alice,
            "/secret.md",
            refused(404),
        ),
        (
            "an anchor",
            &alice,
            "/team",
            found(NodeKind::Dir, false, true),
        ),
        (
            "an unreadable anchor with a readable file below",
            &alice,
            "/locked",
            found(NodeKind::Dir, true, false),
        ),
        (
            "an implicit folder",
            &alice,
            "/docs",
            found(NodeKind::Dir, true, true),
        ),
        (
            "a missing name in a folder",
            &alice,
            "/docs/nope.md",
            refused(404),
        ),
        (
            "a missing name in a missing folder",
            &alice,
            "/nope/x.md",
            refused(404),
        ),
        ("a name below a file", &alice, "/docs/a.md/x", refused(409)),
        (
            "a name below a file the caller cannot read",
            &alice,
            "/secret.md/x",
            refused(404),
        ),
        (
            "an ancestor of the token's paths",
            &docs_only,
            "/",
            refused(403),
        ),
        (
            "a path outside the token's paths",
            &docs_only,
            "/team",
            refused(403),
        ),
        (
            "a link as the final entry",
            &alice,
            "/links/team",
            found(NodeKind::Link, false, true),
        ),
        (
            "a path through a link",
            &alice,
            "/links/team/t.md",
            found(NodeKind::File, false, true),
        ),
        ("the root", &alice, "/", found(NodeKind::Dir, false, true)),
        (
            "a file as an fs:admin caller",
            &admin,
            "/secret.md",
            found(NodeKind::File, false, true),
        ),
    ];
    let mut wrong = Vec::new();
    for (case, actor, path, expected) in cases {
        let actual = stat_answer(actor, path).await;
        if actual != expected {
            wrong.push(format!(
                "{case} ({path}): {actual:?}, expected {expected:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The statements one role ran since its statistics were reset, with their call counts.
async fn statements_of(app: &TestApp, role: u32) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT query, calls FROM pg_stat_statements WHERE userid = $1::oid ORDER BY query",
    )
    .bind(i64::from(role))
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}

async fn reset_statements_of(app: &TestApp, role: u32) {
    sqlx::query("SELECT pg_stat_statements_reset($1::oid)")
        .bind(i64::from(role))
        .execute(app.owner_pool().await)
        .await
        .unwrap();
}

/// A login role of its own, so that the statement statistics hold only this test's server's
/// statements. Returns its database URL and its oid.
async fn counting_role() -> (String, u32) {
    let admin = sqlx::PgPool::connect(&common::env().admin_db_url)
        .await
        .unwrap();
    let role = format!("stat_count_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role} LOGIN IN ROLE mindmount_app"
    )))
    .execute(&admin)
    .await
    .unwrap();
    let oid: i64 = sqlx::query_scalar("SELECT oid::int8 FROM pg_roles WHERE rolname = $1")
        .bind(&role)
        .fetch_one(&admin)
        .await
        .unwrap();
    admin.close().await;
    let mut url = reqwest::Url::parse(&common::env().app_db_url).unwrap();
    url.set_username(&role).unwrap();
    url.set_password(None).unwrap();
    (url.to_string(), u32::try_from(oid).unwrap())
}

/// A stat with no link on the path reads the tables in one statement, inside the read
/// transaction: `BEGIN` with the tenant setting, the statement, `COMMIT`.
#[tokio::test]
async fn a_stat_without_links_runs_one_query() {
    let (database_url, role) = counting_role().await;
    let app = TestApp::spawn_with(|config| {
        config.database_url = database_url;
        // One connection, so the warm-up request below prepares what the counted one runs.
        config.limits.database.db_max_connections = 1;
    })
    .await;
    app.root().seed_text("/f.md", "x").await;
    app.root().seed_text("/implicit/x.md", "x").await;
    app.db_make_carrier("/anchor", &[("tenant", "*", true, true)])
        .await;

    let alice = app.user("alice");
    let mut wrong = Vec::new();
    for path in ["/f.md", "/anchor", "/implicit", "/implicit/missing.md"] {
        // The first run of a statement on a connection may look up types first.
        browse(&alice, "/v1/stat", path).await;
        reset_statements_of(&app, role).await;
        browse(&alice, "/v1/stat", path).await;
        let statements = statements_of(&app, role).await;
        let calls_of = |matches: &dyn Fn(&str) -> bool| -> i64 {
            statements
                .iter()
                .filter(|(query, _)| matches(query))
                .map(|(_, calls)| calls)
                .sum()
        };
        let reads_tables = |query: &str| query.contains("nodes") || query.contains("acl_entries");
        let begins = |query: &str| query.starts_with("BEGIN");
        let sets_tenant = |query: &str| query.starts_with("SELECT set_config");
        let commits = |query: &str| query == "COMMIT";
        let others = statements
            .iter()
            .filter(|(query, _)| {
                !(reads_tables(query) || begins(query) || sets_tenant(query) || commits(query))
            })
            .count();
        let counts = (
            calls_of(&reads_tables),
            calls_of(&begins),
            calls_of(&sets_tenant),
            calls_of(&commits),
            others,
        );
        if counts != (1, 1, 1, 1, 0) {
            wrong.push(format!(
                "{path}: (table reads, BEGIN, set_config, COMMIT, others) = {counts:?}:\n{statements:#?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// `/shared` is unreadable to alice except for `/shared/d`, so only the descendant fallback
/// makes it visible. `/hid/l` and `/pub/l` both link to it; alice can read only `/pub`.
async fn hidden_and_visible_links_to_a_partly_shared_folder(app: &TestApp) {
    app.db_insert_file("/shared/d/f.md").await;
    app.db_make_carrier("/shared", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/shared/d", &[("user", "alice", true, false)])
        .await;
    app.db_make_carrier("/hid", &[("user", "bob", true, true)])
        .await;
    app.db_make_carrier("/pub", &[("user", "alice", true, false)])
        .await;
    app.db_insert_link("/hid/l", "/shared", true).await;
    app.db_insert_link("/pub/l", "/shared", true).await;
}

#[tokio::test]
async fn a_hidden_link_never_reveals_a_folder_with_readable_content() {
    let app = TestApp::spawn().await;
    hidden_and_visible_links_to_a_partly_shared_folder(&app).await;
    let alice = app.user("alice");

    for route in ["/v1/list", "/v1/stat"] {
        let hidden = browse(&alice, route, "/hid/l").await;
        let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
        assert_eq!(error.path.as_deref(), Some("/hid/l"), "{route}");

        let visible = browse(&alice, route, "/pub/l").await;
        assert_eq!(visible.status(), 200, "{route}");
    }
    assert_eq!(names(&list(&alice, "/pub/l", None, 100).await), vec!["d"]);
}

#[tokio::test]
async fn a_hidden_link_outside_the_token_paths_answers_not_found() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    hidden_and_visible_links_to_a_partly_shared_folder(&app).await;
    let narrow = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/hid"]));
    let wide = issuer.token(&app.tenant, "alice", "fs:read", Some(&["/pub", "/shared"]));

    for route in ["/v1/list", "/v1/stat"] {
        let hidden = browse(&app.with_token(&narrow), route, "/hid/l").await;
        let error = common::assert_refused(hidden, 404, ErrorCode::NotFound).await;
        assert_eq!(error.path.as_deref(), Some("/hid/l"), "{route}");

        let visible = browse(&app.with_token(&wide), route, "/pub/l").await;
        assert_eq!(visible.status(), 200, "{route}");
    }
}

/// A link at a 4018-byte path to `/x`, which holds `a.md`, `z.md` and a 200-byte name
/// between them. Shown through the link, `a.md` and `z.md` fit in 4096 bytes; the long
/// name does not. Returns the link's path and the long name.
async fn long_link_folder(app: &TestApp) -> (String, String) {
    let long = format!("/{}", vec!["s".repeat(250); 16].join("/"));
    let link = format!("{long}/l");
    let long_name = "n".repeat(200);
    app.db_insert_anchor("/x").await;
    for name in ["a.md", long_name.as_str(), "z.md"] {
        app.root().seed_text(&format!("/x/{name}"), "x").await;
    }
    app.db_insert_link(&link, "/x", true).await;
    (link, long_name)
}

fn shown_paths(listing: &ListResponse) -> Vec<String> {
    listing
        .entries
        .iter()
        .map(|e| e.path.as_str().to_owned())
        .collect()
}

/// A child whose shown path would pass the length limit is left out, as `tree` does; the
/// rest of the folder lists, and paging still reaches the end.
#[tokio::test]
async fn a_folder_through_a_long_link_lists_without_its_too_long_children() {
    let app = TestApp::spawn().await;
    let (link, long_name) = long_link_folder(&app).await;
    let (a, z) = (format!("{link}/a.md"), format!("{link}/z.md"));

    let first = list(&app.root(), &link, None, 1).await;
    assert_eq!(shown_paths(&first), std::slice::from_ref(&a));
    assert_eq!(first.next_cursor.as_deref(), Some("a.md"));
    let skipped = list(&app.root(), &link, Some("a.md"), 1).await;
    assert!(skipped.entries.is_empty(), "the long child is left out");
    assert_eq!(skipped.next_cursor.as_deref(), Some(long_name.as_str()));
    let last = list(&app.root(), &link, Some(&long_name), 1).await;
    assert_eq!(shown_paths(&last), std::slice::from_ref(&z));
    assert_eq!(last.next_cursor, None);

    let whole = list(&app.root(), &link, None, 100).await;
    assert_eq!(shown_paths(&whole), [a, z]);
}

/// The cursor is a name; its validity does not depend on how long the listed path is.
#[tokio::test]
async fn a_cursor_under_a_long_path_is_accepted() {
    let app = TestApp::spawn().await;
    let (link, long_name) = long_link_folder(&app).await;
    let page = list(&app.root(), &link, Some(&long_name), 100).await;
    assert_eq!(shown_paths(&page), [format!("{link}/z.md")]);

    let response = app
        .root()
        .request(Method::GET, "/v1/list")
        .query(&[("path", "/"), ("cursor", "a/b")])
        .send()
        .await
        .unwrap();
    common::assert_refused(response, 400, ErrorCode::InvalidRequest).await;
}
