//! Reading the past (spec 8): `?at=` on files, `stat` and `list`. A moment is a change id or
//! a time; what answers is what was at the path then, through the version whose state still
//! held. A point-in-time view of a folder is one level, and refused where history did not
//! cover the moment.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use chrono::{DateTime, Utc};
use mindmount_proto::api::{MoveRequest, PastEntry, PastListResponse};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::ids::ChangeId;
use mindmount_proto::types::{ChangeOp, NodeKind, VersionKind};
use mindmount_proto::wire::routes::{ANCHORS, LIST, STAT};
use reqwest::Method;

use super::invariant::{self, Model};
use super::policy::{history_inherit, history_off, history_on};
use super::write::{delete, large, same_minute, seed};
use crate::common::{self, Actor, TestApp, assert_refused, clock, p};
use crate::folders::delete_folder;

/// A non-admin who may read old content.
const VERSIONS_READER: &str = "fs:read fs:versions";

fn reader<'a>(app: &'a TestApp, principal: &str) -> Actor<'a> {
    app.user(principal).scope(VERSIONS_READER)
}

/// The tenant's newest change: the moment right after the last step.
async fn latest(app: &TestApp) -> i64 {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT max(id) FROM changes WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

async fn created_at(app: &TestApp, change: i64) -> DateTime<Utc> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT created_at FROM changes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(change)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

async fn read_at(actor: &Actor<'_>, path: &str, at: &str) -> reqwest::Response {
    actor
        .request(Method::GET, &Actor::file_url(path))
        .query(&[("at", at)])
        .send()
        .await
        .unwrap()
}

/// The body of `path` at `at`, read as root; it must answer 200.
async fn body_at(app: &TestApp, path: &str, at: impl ToString) -> String {
    let response = read_at(&app.root(), path, &at.to_string()).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{path}: {text}");
    text
}

async fn missing_at(app: &TestApp, path: &str, at: impl ToString) {
    let response = read_at(&app.root(), path, &at.to_string()).await;
    assert_refused(response, 404, ErrorCode::NotFound).await;
}

async fn stat_at(actor: &Actor<'_>, path: &str, at: &str) -> reqwest::Response {
    actor
        .request(Method::GET, STAT)
        .query(&[("path", path), ("at", at)])
        .send()
        .await
        .unwrap()
}

async fn list_at(
    actor: &Actor<'_>,
    path: &str,
    at: impl ToString,
    cursor: Option<&str>,
    limit: Option<usize>,
) -> reqwest::Response {
    let mut query = vec![("path", path.to_owned()), ("at", at.to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    if let Some(limit) = limit {
        query.push(("limit", limit.to_string()));
    }
    actor
        .request(Method::GET, LIST)
        .query(&query)
        .send()
        .await
        .unwrap()
}

/// One page of the view of `path` at `at`; it must answer 200.
async fn view(
    actor: &Actor<'_>,
    path: &str,
    at: impl ToString,
    cursor: Option<&str>,
    limit: Option<usize>,
) -> PastListResponse {
    let response = list_at(actor, path, at, cursor, limit).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn names(page: &PastListResponse) -> Vec<&str> {
    page.entries.iter().map(|entry| entry.path.name()).collect()
}

async fn move_file(app: &TestApp, from: &str, to: &str) {
    let request = MoveRequest {
        from: p(from),
        to: p(to),
        overwrite: false,
        target_if_match: None,
    };
    let response = app.root().move_path(&request).await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    invariant::check(app, None).await;
}

/// Two saves a test means as two versions: the next save starts a new minute.
async fn next_minute(app: &TestApp) {
    clock::age(app, 2).await;
}

#[tokio::test]
async fn a_file_reads_as_it_was_at_a_change_and_at_a_time() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let first = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "two").await;
    let second = latest(&app).await;
    model.holds("/docs/a.md", first, "one");
    model.holds("/docs/a.md", second, "two");
    model.ended("/docs/a.md", first - 1);
    invariant::check(&app, Some(&model)).await;

    let first_time = created_at(&app, first).await;
    assert_eq!(
        body_at(&app, "/docs/a.md", first_time.to_rfc3339()).await,
        "one"
    );
    let second_time = created_at(&app, second).await;
    assert_eq!(
        body_at(&app, "/docs/a.md", second_time.to_rfc3339()).await,
        "two"
    );
    let before = first_time - chrono::Duration::seconds(1);
    missing_at(&app, "/docs/a.md", before.to_rfc3339()).await;
    let alice = reader(&app, "alice");
    let response = read_at(&alice, "/docs/a.md", &first.to_string()).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "one");
}

#[tokio::test]
async fn a_reused_path_reads_the_file_that_was_there() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "first file").await;
    let first = latest(&app).await;
    delete(&app, "/docs/a.md").await;
    let deleted = latest(&app).await;
    seed(&app, "/docs/a.md", "second file").await;
    let second = latest(&app).await;
    model.holds("/docs/a.md", first, "first file");
    model.ended("/docs/a.md", deleted);
    model.holds("/docs/a.md", second, "second file");
    invariant::check(&app, Some(&model)).await;
}

#[tokio::test]
async fn a_deleted_file_reads_at_a_moment_before_its_delete() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "kept").await;
    let before = latest(&app).await;
    delete(&app, "/docs/a.md").await;
    model.holds("/docs/a.md", before, "kept");
    model.ended("/docs/a.md", latest(&app).await);
    invariant::check(&app, Some(&model)).await;
    assert_refused(
        app.root().get_file("/docs/a.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
}

#[tokio::test]
async fn a_moment_after_a_state_ended_has_no_history() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let saved = latest(&app).await;
    history_off(&app, "/docs").await;
    seed(&app, "/docs/a.md", "two while off").await;
    model.holds("/docs/a.md", saved, "one");
    model.ended("/docs/a.md", latest(&app).await);

    history_on(&app, "/work", 30).await;
    seed(&app, "/work/b.md", "versioned").await;
    let created = latest(&app).await;
    move_file(&app, "/work/b.md", "/plain/b.md").await;
    let moved_out = latest(&app).await;
    seed(&app, "/plain/b.md", "changed outside").await;
    model.holds("/work/b.md", created, "versioned");
    model.ended("/work/b.md", moved_out);
    model.ended("/plain/b.md", moved_out);
    model.ended("/plain/b.md", latest(&app).await);
    invariant::check(&app, Some(&model)).await;
}

#[tokio::test]
async fn a_read_after_a_rename_returns_the_content_then() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    let created = latest(&app).await;
    move_file(&app, "/docs/a.md", "/docs/b.md").await;
    let renamed = latest(&app).await;
    seed(&app, "/docs/b.md", "two").await;
    let saved = latest(&app).await;
    model.holds("/docs/a.md", created, "one");
    model.ended("/docs/a.md", renamed);
    model.ended("/docs/b.md", created);
    model.holds("/docs/b.md", renamed, "one");
    model.holds("/docs/b.md", saved, "two");
    invariant::check(&app, Some(&model)).await;
}

async fn refused_view(actor: &Actor<'_>, path: &str, at: i64) -> ApiError {
    assert_refused(
        list_at(actor, path, at, None, None).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await
}

#[tokio::test]
async fn views_of_an_off_period_are_refused_and_older_reads_work() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a").await;
    let on = latest(&app).await;
    history_off(&app, "/docs").await;
    seed(&app, "/docs/b.md", "b").await;
    let off = latest(&app).await;
    model.holds("/docs/a.md", on, "a");
    model.ended("/docs/b.md", off);
    invariant::check(&app, Some(&model)).await;

    assert_eq!(
        names(&view(&app.root(), "/docs", on, None, None).await),
        ["a.md"]
    );
    let refused = refused_view(&app.root(), "/docs", off).await;
    assert!(
        refused.message.starts_with("history was off from "),
        "{}",
        refused.message
    );
    assert!(refused.message.contains("/docs"), "{}", refused.message);
}

#[tokio::test]
async fn a_view_before_the_history_start_is_refused_including_the_governing_anchor() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/early.md", "before history").await;
    let early = latest(&app).await;
    history_on(&app, "/docs", 30).await;
    let governing = refused_view(&app.root(), "/docs", early).await;
    assert!(
        governing.message.starts_with("history starts at ")
            && governing.message.ends_with(" under /docs"),
        "{}",
        governing.message
    );

    seed(&app, "/docs/sub/x.md", "x").await;
    let between = latest(&app).await;
    history_off(&app, "/docs/sub").await;
    history_on(&app, "/docs/sub", 30).await;
    seed(&app, "/docs/sub/y.md", "y").await;
    app.restrict("/docs/sub", "bob").await;
    invariant::check(&app, None).await;
    let below = refused_view(&app.root(), "/docs", between).await;
    assert!(
        below.message.ends_with(" under /docs/sub"),
        "{}",
        below.message
    );
    let hidden = refused_view(&reader(&app, "alice"), "/docs", between).await;
    assert!(
        !hidden.message.contains("/docs/sub"),
        "a folder alice cannot read is not named: {}",
        hidden.message
    );
    let now = latest(&app).await;
    assert_eq!(
        names(&view(&app.root(), "/docs", now, None, None).await),
        ["early.md", "sub"]
    );
}

async fn remove_anchor(app: &TestApp, path: &str) {
    let removed = app
        .root()
        .request(Method::DELETE, ANCHORS)
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);
}

/// The kept anchor row at `path`: (its own policy, history start set, history end set).
async fn anchor_row(app: &TestApp, path: &str) -> Option<(Option<bool>, bool, bool)> {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT history, history_since IS NOT NULL, history_until IS NOT NULL
         FROM nodes WHERE tenant_id = $1 AND path = $2",
    )
    .bind(tenant)
    .bind(path)
    .fetch_optional(app.owner_pool().await)
    .await
    .unwrap()
}

async fn anchor_stamps(
    app: &TestApp,
    path: &str,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT history_since, history_until FROM nodes WHERE tenant_id = $1 AND path = $2",
    )
    .bind(tenant)
    .bind(path)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_folder_whose_anchor_was_removed_keeps_its_view_until_the_removal() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a").await;
    let then = latest(&app).await;
    remove_anchor(&app, "/docs").await;
    model.holds("/docs/a.md", then, "a");
    invariant::check(&app, Some(&model)).await;
    seed(&app, "/docs/b.md", "b").await;
    let after = latest(&app).await;

    assert_eq!(
        anchor_row(&app, "/docs").await,
        Some((None, true, true)),
        "a removed anchor with history stamps stays as an inherit anchor"
    );
    let stamped = anchor_stamps(&app, "/docs").await;
    remove_anchor(&app, "/docs").await;
    invariant::check(&app, Some(&model)).await;
    assert_eq!(
        anchor_stamps(&app, "/docs").await,
        stamped,
        "a repeated removal changes nothing"
    );
    assert_eq!(
        names(&view(&app.root(), "/docs", then, None, None).await),
        ["a.md"]
    );
    let refused = refused_view(&app.root(), "/docs", after).await;
    assert!(
        refused.message.starts_with("history was off from ") && refused.message.contains("/docs"),
        "{}",
        refused.message
    );
    seed(&app, "/notes/n.md", "n").await;
    let never = refused_view(&app.root(), "/notes", latest(&app).await).await;
    assert_eq!(never.message, "no history is kept for /notes");
}

/// An off folder under an on one has had history since its parent's start, and records it:
/// a view before that start is refused, not answered with the files versioned since.
#[tokio::test]
async fn an_off_folder_under_an_on_one_keeps_the_start_it_inherited() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/sub/early.md", "before history").await;
    let early = latest(&app).await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/sub/on.md", "on").await;
    let on = latest(&app).await;
    history_off(&app, "/docs/sub").await;

    let refused = refused_view(&app.root(), "/docs/sub", early).await;
    assert!(
        refused.message.starts_with("history starts at ")
            && refused.message.ends_with(" under /docs/sub"),
        "{}",
        refused.message
    );
    assert_eq!(
        names(&view(&app.root(), "/docs/sub", on, None, None).await),
        ["early.md", "on.md"]
    );
}

/// A folder off for a while under an on parent, then back to inherit (`inherit`) or with
/// its anchor removed (`remove`): a view inside the off period is refused, since files
/// changed then have no versions; a view after it answers.
async fn an_off_period_ended_by(end: impl AsyncFnOnce(&TestApp)) {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/sub/a.md", "a").await;
    history_off(&app, "/docs/sub").await;
    seed(&app, "/docs/sub/b.md", "b").await;
    let off = latest(&app).await;
    end(&app).await;
    invariant::check(&app, None).await;
    seed(&app, "/docs/sub/c.md", "c").await;
    let back = latest(&app).await;

    let refused = refused_view(&app.root(), "/docs/sub", off).await;
    assert!(
        refused.message.starts_with("history starts at ")
            && refused.message.ends_with(" under /docs/sub"),
        "{}",
        refused.message
    );
    assert_eq!(
        names(&view(&app.root(), "/docs/sub", back, None, None).await),
        ["a.md", "b.md", "c.md"]
    );
}

#[tokio::test]
async fn an_off_period_ended_by_inherit_is_refused() {
    an_off_period_ended_by(async |app: &TestApp| history_inherit(app, "/docs/sub").await).await;
}

#[tokio::test]
async fn an_off_period_ended_by_removing_the_anchor_is_refused() {
    an_off_period_ended_by(async |app: &TestApp| {
        app.restrict("/docs/sub", "bob").await;
        invariant::check(app, None).await;
        remove_anchor(app, "/docs/sub").await;
        assert_eq!(
            anchor_row(app, "/docs/sub").await,
            Some((None, true, false)),
            "kept as an inherit anchor: history restarted, so its end is cleared"
        );
    })
    .await;
}

/// Removing the ACL of an anchor that has history stamps keeps the anchor, as its removal
/// does: a later view still finds the off period.
#[tokio::test]
async fn an_acl_removal_keeps_an_anchor_with_history_stamps() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    history_inherit(&app, "/docs").await;
    app.restrict("/docs", "bob").await;
    invariant::check(&app, None).await;
    let response = app
        .root()
        .request(Method::DELETE, "/v1/acl")
        .query(&[("path", "/docs")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    invariant::check(&app, None).await;
    assert_eq!(anchor_row(&app, "/docs").await, Some((None, true, true)));
}

#[tokio::test]
async fn list_at_shows_files_and_folders_as_they_were() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a then").await;
    seed(&app, "/docs/b.md", "b").await;
    seed(&app, "/docs/sub/deep/x.md", "x").await;
    seed(&app, "/docs/gone/y.md", "y").await;
    let then = latest(&app).await;
    delete(&app, "/docs/gone/y.md").await;
    delete(&app, "/docs/b.md").await;
    seed(&app, "/docs/later/z.md", "z").await;
    next_minute(&app).await;
    seed(&app, "/docs/a.md", "a now").await;
    let now = latest(&app).await;

    let first = view(&app.root(), "/docs", then, None, Some(2)).await;
    assert_eq!(names(&first), ["a.md", "b.md"]);
    let a = &first.entries[0];
    assert_eq!((a.kind, a.size_bytes), (NodeKind::File, Some(6)));
    assert_eq!(a.version_kind, Some(VersionKind::Create));
    let cursor = first.next_cursor.as_deref().expect("a second page");
    let second = view(&app.root(), "/docs", then, Some(cursor), Some(2)).await;
    assert_eq!(names(&second), ["gone", "sub"]);
    assert!(
        second
            .entries
            .iter()
            .all(|e| e.kind == NodeKind::Dir && e.node_id.is_none())
    );
    assert_eq!(second.next_cursor, None);

    let current = view(&app.root(), "/docs", now, None, None).await;
    assert_eq!(names(&current), ["a.md", "later", "sub"]);
    assert_eq!(current.entries[0].size_bytes, Some(5));
    assert_eq!(
        names(&view(&app.root(), "/docs/sub", then, None, None).await),
        ["deep"]
    );
}

#[tokio::test]
async fn list_at_filters_file_visibility_in_the_query() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    for name in ["a1", "a2", "a3", "b1", "b2", "b3"] {
        seed(&app, &format!("/docs/{name}.md"), name).await;
    }
    for hidden in ["a1", "a2", "a3"] {
        app.restrict(&format!("/docs/{hidden}.md"), "bob").await;
        invariant::check(&app, None).await;
    }
    let now = latest(&app).await;
    let page = view(&reader(&app, "alice"), "/docs", now, None, Some(3)).await;
    assert_eq!(names(&page), ["b1.md", "b2.md", "b3.md"]);
    assert_eq!(page.next_cursor, None);
    let bob = view(&reader(&app, "bob"), "/docs", now, None, Some(3)).await;
    assert_eq!(names(&bob), ["a1.md", "a2.md", "a3.md"]);
}

/// More hidden deleted files than one page scans: the page stops short with a cursor, and
/// the next pages reach the visible files.
#[tokio::test]
async fn hidden_deleted_files_ahead_of_visible_ones_keep_the_pages_going() {
    const HIDDEN: usize = 25;
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let hidden: Vec<String> = (0..HIDDEN).map(|i| format!("/docs/h{i:02}.md")).collect();
    for path in &hidden {
        seed(&app, path, "secret").await;
    }
    seed(&app, "/docs/v1.md", "v1").await;
    seed(&app, "/docs/v2.md", "v2").await;
    let then = latest(&app).await;
    for path in &hidden {
        app.restrict(path, "bob").await;
        delete(&app, path).await;
    }

    let alice = reader(&app, "alice");
    let mut shown = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = view(&alice, "/docs", then, cursor.as_deref(), Some(1)).await;
        pages += 1;
        assert!(page.entries.len() <= 1);
        shown.extend(page.entries.iter().map(|e| e.path.name().to_owned()));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(shown, ["v1.md", "v2.md"]);
    assert!(pages >= 3, "the scan cap ended a page early: {pages} pages");
    let root = view(&app.root(), "/docs", then, None, Some(100)).await;
    assert_eq!(
        root.entries.len(),
        HIDDEN + 2,
        "an admin sees the deleted files"
    );
}

/// A restricted folder deleted with its files, its subfolder and a link elsewhere to one of
/// its files: once its carrier is gone, only admins see the folder or its files at a moment
/// (team lead, 2026-11-13). A folder deleted in an open folder stays visible.
#[tokio::test]
async fn a_deleted_restricted_folder_hides_itself_and_its_files_at_a_moment() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    app.restrict("/docs/team", "bob").await;
    seed(&app, "/docs/team/plan.md", "plan").await;
    seed(&app, "/docs/team/sub/deep.md", "deep").await;
    seed(&app, "/docs/pub/note.md", "note").await;
    app.link("/links/plan", "/docs/team/plan.md", false).await;
    invariant::check(&app, None).await;
    let then = latest(&app).await;
    let removed = delete_folder(app.root(), "/docs/team").await;
    assert_eq!(removed.status(), 200);
    invariant::check(&app, None).await;
    delete(&app, "/docs/pub/note.md").await;
    let at = then.to_string();

    for user in ["alice", "bob"] {
        let actor = reader(&app, user);
        let hidden = read_at(&actor, "/docs/team/plan.md", &at).await;
        assert_refused(hidden, 404, ErrorCode::NotFound).await;
        assert_eq!(
            names(&view(&actor, "/docs", then, None, None).await),
            ["pub"],
            "{user}"
        );
        assert_refused(
            stat_at(&actor, "/docs/team", &at).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
        assert_refused(
            list_at(&actor, "/docs/team", then, None, None).await,
            404,
            ErrorCode::NotFound,
        )
        .await;
        let open = read_at(&actor, "/docs/pub/note.md", &at).await;
        assert_eq!(
            open.status(),
            200,
            "a file deleted in an open folder stays visible"
        );
        assert_eq!(
            past_entry(&actor, "/docs/pub", then).await,
            PastEntry::folder(p("/docs/pub"))
        );
        assert_eq!(
            names(&view(&actor, "/docs/pub", then, None, None).await),
            ["note.md"]
        );
    }
    assert_eq!(body_at(&app, "/docs/team/plan.md", then).await, "plan");
    assert_eq!(
        names(&view(&app.root(), "/docs", then, None, None).await),
        ["pub", "team"]
    );
    assert_eq!(
        past_entry(&app.root(), "/docs/team", then).await,
        PastEntry::folder(p("/docs/team"))
    );
    assert_eq!(
        names(&view(&app.root(), "/docs/team", then, None, None).await),
        ["plan.md", "sub"]
    );
}

/// Deleting an open folder with a restricted folder inside: the restricted folder ended with
/// its own carrier, so the readers of the open one never see its name; its open parent stays
/// visible (team lead, 2026-11-13).
#[tokio::test]
async fn a_restricted_folder_deleted_with_its_open_parent_keeps_its_own_carrier() {
    let app = TestApp::spawn().await;
    history_on(&app, "/area", 30).await;
    app.restrict("/area/docs/team", "bob").await;
    invariant::check(&app, None).await;
    seed(&app, "/area/docs/team/plan.md", "plan").await;
    seed(&app, "/area/docs/pub/note.md", "note").await;
    let then = latest(&app).await;
    let removed = delete_folder(app.root(), "/area/docs").await;
    assert_eq!(removed.status(), 200);
    invariant::check(&app, None).await;
    let at = then.to_string();

    let alice = reader(&app, "alice");
    assert_eq!(
        names(&view(&alice, "/area/docs", then, None, None).await),
        ["pub"]
    );
    assert_refused(
        stat_at(&alice, "/area/docs/team", &at).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        past_entry(&alice, "/area/docs/pub", then).await,
        PastEntry::folder(p("/area/docs/pub"))
    );
    assert_eq!(
        names(&view(&app.root(), "/area/docs", then, None, None).await),
        ["pub", "team"]
    );
}

/// A folder delete that removes a link elsewhere ends the link's folder with that folder's
/// own carrier, not the deleted folder's: a hidden folder never shows by the change that
/// ended it (team lead, 2026-11-13).
#[tokio::test]
async fn a_link_folder_ended_by_a_delete_elsewhere_keeps_its_own_carrier() {
    let app = TestApp::spawn().await;
    history_on(&app, "/area", 30).await;
    app.restrict("/area/secret", "bob").await;
    invariant::check(&app, None).await;
    seed(&app, "/area/pub/file.md", "file").await;
    app.link("/area/secret/links/l", "/area/pub/file.md", false)
        .await;
    invariant::check(&app, None).await;
    let then = latest(&app).await;
    let removed = delete_folder(app.root(), "/area/pub").await;
    assert_eq!(removed.status(), 200);
    invariant::check(&app, None).await;
    let at = then.to_string();

    let alice = reader(&app, "alice");
    assert_refused(
        stat_at(&alice, "/area/secret/links", &at).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        past_entry(&alice, "/area/pub", then).await,
        PastEntry::folder(p("/area/pub")),
        "a folder ended in an open folder stays visible"
    );
    for allowed in [reader(&app, "bob"), app.root()] {
        assert_eq!(
            past_entry(&allowed, "/area/secret/links", then).await,
            PastEntry::folder(p("/area/secret/links"))
        );
    }
}

/// A restricted folder deleted while history was off: turning history on again ends its
/// left-open row without knowing its carrier then, so only admins see it (team lead,
/// 2026-11-13, fail closed).
#[tokio::test]
async fn a_folder_row_ended_at_turn_on_is_admins_only() {
    let app = TestApp::spawn().await;
    history_on(&app, "/area", 30).await;
    app.restrict("/area/docs/team", "bob").await;
    invariant::check(&app, None).await;
    seed(&app, "/area/docs/team/plan.md", "plan").await;
    seed(&app, "/area/docs/pub.md", "pub").await;
    let then = latest(&app).await;
    history_off(&app, "/area").await;
    let removed = delete_folder(app.root(), "/area/docs/team").await;
    assert_eq!(removed.status(), 200);
    invariant::check(&app, None).await;
    history_on(&app, "/area", 30).await;
    let at = then.to_string();

    // The restart refuses a view at that moment for everyone; `stat` of the folder needs no
    // history start, so it is where the folder's carrier decides.
    refused_view(&app.root(), "/area/docs", then).await;
    let alice = reader(&app, "alice");
    assert_refused(
        stat_at(&alice, "/area/docs/team", &at).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_refused(
        stat_at(&reader(&app, "bob"), "/area/docs/team", &at).await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        past_entry(&alice, "/area/docs", then).await,
        PastEntry::folder(p("/area/docs"))
    );
    assert_eq!(
        past_entry(&app.root(), "/area/docs/team", then).await,
        PastEntry::folder(p("/area/docs/team"))
    );
}

async fn past_entry(actor: &Actor<'_>, path: &str, at: i64) -> PastEntry {
    let response = stat_at(actor, path, &at.to_string()).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn stat_at_answers_the_entry_as_it_was() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/sub/a.md", "one").await;
    let created = latest(&app).await;
    next_minute(&app).await;
    seed(&app, "/docs/sub/a.md", "four").await;
    let saved = latest(&app).await;

    let then = past_entry(&app.root(), "/docs/sub/a.md", created).await;
    assert_eq!(then.kind, NodeKind::File);
    assert_eq!(then.change_id, Some(ChangeId::new(created)));
    assert_eq!(then.version_kind, Some(VersionKind::Create));
    assert_eq!(then.op, Some(ChangeOp::Create));
    assert_eq!(then.size_bytes, Some(3));
    assert_eq!(then.actor.as_deref(), Some("root"));
    assert_eq!(then.content_sha256.as_ref().map(String::len), Some(64));
    let now = past_entry(&app.root(), "/docs/sub/a.md", saved).await;
    assert_eq!(
        (now.version_kind, now.op),
        (Some(VersionKind::Save), Some(ChangeOp::Write))
    );
    assert_eq!(now.size_bytes, Some(4));
    assert_eq!(now.node_id, then.node_id);

    let folder = past_entry(&app.root(), "/docs/sub", created).await;
    assert_eq!(folder, PastEntry::folder(p("/docs/sub")));
    let nothing = stat_at(&app.root(), "/docs/sub/a.md", &(created - 1).to_string()).await;
    assert_refused(nothing, 404, ErrorCode::NotFound).await;
}

#[tokio::test]
async fn the_etag_of_an_at_read_changes_with_a_merge() {
    let app = TestApp::spawn().await;
    let mut model = Model::default();
    history_on(&app, "/docs", 30).await;
    let node_id = app
        .root()
        .seed_text("/docs/a.md", "one")
        .await
        .node_id
        .unwrap();
    invariant::check(&app, None).await;
    next_minute(&app).await;
    same_minute(&app).await;
    seed(&app, "/docs/a.md", "two").await;
    let saved = latest(&app).await;
    let before = read_at(&app.root(), "/docs/a.md", &saved.to_string()).await;
    let tag = common::etag_of(&before);
    assert!(
        tag.as_str().starts_with(&format!("\"{node_id}:c{saved}:")),
        "{tag}"
    );
    seed(&app, "/docs/a.md", "three").await;
    model.holds("/docs/a.md", saved, "three");
    invariant::check(&app, Some(&model)).await;

    let after = read_at(&app.root(), "/docs/a.md", &saved.to_string()).await;
    let merged_tag = common::etag_of(&after);
    assert_ne!(tag, merged_tag, "a merge changes the version's tag");
    let unchanged = app
        .root()
        .request(Method::GET, &Actor::file_url("/docs/a.md"))
        .query(&[("at", saved.to_string())])
        .header("if-none-match", merged_tag.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(unchanged.status(), 304);
    let stale = app
        .root()
        .request(Method::GET, &Actor::file_url("/docs/a.md"))
        .query(&[("at", saved.to_string())])
        .header("if-match", tag.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 412);
}

#[tokio::test]
async fn at_reads_need_fs_versions() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "a").await;
    let now = latest(&app).await.to_string();
    for scope in ["fs:read", "fs:read fs:history"] {
        let actor = app.user("alice").scope(scope);
        assert_refused(
            read_at(&actor, "/docs/a.md", &now).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
        assert_refused(
            stat_at(&actor, "/docs/a.md", &now).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
        assert_refused(
            list_at(&actor, "/docs", &now, None, None).await,
            403,
            ErrorCode::Forbidden,
        )
        .await;
        assert_eq!(
            actor.get_file("/docs/a.md").await.status(),
            200,
            "without at"
        );
    }
    let alice = reader(&app, "alice");
    assert_eq!(read_at(&alice, "/docs/a.md", &now).await.status(), 200);
    assert_eq!(stat_at(&alice, "/docs/a.md", &now).await.status(), 200);
    assert_eq!(
        list_at(&alice, "/docs", &now, None, None).await.status(),
        200
    );
}

#[tokio::test]
async fn range_and_presigned_work_at_a_moment() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    large(&app, "/docs/big.bin", 1).await;
    let first = latest(&app).await;
    large(&app, "/docs/big.bin", 2).await;
    seed(&app, "/docs/small.md", "0123456789").await;
    let small = latest(&app).await;

    let ranged = app
        .root()
        .request(Method::GET, &Actor::file_url("/docs/big.bin"))
        .query(&[("at", first.to_string())])
        .header("range", "bytes=0-3")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), 206);
    assert_eq!(ranged.bytes().await.unwrap().as_ref(), [1, 1, 1, 1]);
    let presigned = app
        .root()
        .request(Method::GET, &Actor::file_url("/docs/big.bin"))
        .query(&[("at", first.to_string()), ("redirect", "presigned".into())])
        .send()
        .await
        .unwrap();
    assert_eq!(
        presigned.status(),
        200,
        "the redirect is followed to the object"
    );
    assert!(
        !presigned.url().path().starts_with("/v1/files"),
        "served from object storage: {}",
        presigned.url()
    );
    let old = presigned.bytes().await.unwrap();
    assert!(!old.is_empty() && old.iter().all(|byte| *byte == 1));
    let ranged_inline = app
        .root()
        .request(Method::GET, &Actor::file_url("/docs/small.md"))
        .query(&[("at", small.to_string())])
        .header("range", "bytes=2-4")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged_inline.status(), 206);
    assert_eq!(ranged_inline.text().await.unwrap(), "234");
}

#[tokio::test]
async fn a_bad_at_is_invalid_request() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/a.md", "a").await;
    for bad in ["yesterday", "-1", "2026-11-13"] {
        assert_refused(
            read_at(&app.root(), "/docs/a.md", bad).await,
            400,
            ErrorCode::InvalidRequest,
        )
        .await;
        assert_refused(
            stat_at(&app.root(), "/docs/a.md", bad).await,
            400,
            ErrorCode::InvalidRequest,
        )
        .await;
        assert_refused(
            list_at(&app.root(), "/docs", bad, None, None).await,
            400,
            ErrorCode::InvalidRequest,
        )
        .await;
    }
}
