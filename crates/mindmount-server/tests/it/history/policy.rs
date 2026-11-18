//! The history policy on anchors (spec 4): on, off, inherit and removal, the history start
//! and end, the baselines and resumes of files that become versioned, and the window.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use chrono::{DateTime, Utc};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::wire::routes::ANCHORS;
use reqwest::Method;
use serde_json::json;

use super::invariant;
use super::write::{VersionRow, large, seed, versions_at};
use crate::blobs::chunk_ids;
use crate::common::{self, TestApp, assert_refused};

/// Sends `PUT /v1/anchors` with `body` as root.
pub(crate) async fn put_policy(app: &TestApp, body: serde_json::Value) -> reqwest::Response {
    app.root()
        .request(Method::PUT, ANCHORS)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// Asserts the policy change succeeded, then checks the invariant.
async fn expect_ok(app: &TestApp, response: reqwest::Response) {
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{status} {text}");
    invariant::check(app, None).await;
}

/// Turns history on at `path` with a window of `days`.
pub(crate) async fn history_on(app: &TestApp, path: &str, days: u16) {
    expect_ok(
        app,
        put_policy(
            app,
            json!({"path": path, "history": "on", "window_days": days}),
        )
        .await,
    )
    .await;
}

pub(crate) async fn history_off(app: &TestApp, path: &str) {
    expect_ok(
        app,
        put_policy(app, json!({"path": path, "history": "off"})).await,
    )
    .await;
}

pub(crate) async fn history_inherit(app: &TestApp, path: &str) {
    expect_ok(
        app,
        put_policy(app, json!({"path": path, "history": null})).await,
    )
    .await;
}

async fn remove_anchor(app: &TestApp, path: &str) {
    let response = app
        .root()
        .request(Method::DELETE, ANCHORS)
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    expect_ok(app, response).await;
}

/// An anchor's history start and end.
async fn stamps(app: &TestApp, path: &str) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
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

/// The folder rows of `path`: (change id, ended).
pub(crate) async fn folder_rows(app: &TestApp, path: &str) -> Vec<(i64, bool)> {
    let tenant = app.tenant_id().await;
    sqlx::query_as(
        "SELECT change_id, superseded_by IS NOT NULL FROM folder_versions
         WHERE tenant_id = $1 AND path = $2 ORDER BY change_id",
    )
    .bind(tenant)
    .bind(path)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap()
}

pub(crate) async fn version_count(app: &TestApp) -> i64 {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar("SELECT count(*) FROM versions WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(app.owner_pool().await)
        .await
        .unwrap()
}

fn only(versions: &[VersionRow]) -> &VersionRow {
    assert_eq!(versions.len(), 1, "{versions:?}");
    &versions[0]
}

#[tokio::test]
async fn turning_history_on_makes_a_baseline_for_each_file() {
    let app = TestApp::spawn().await;
    seed(&app, "/docs/a.md", "alpha").await;
    seed(&app, "/docs/sub/b.md", "beta").await;
    large(&app, "/docs/big.bin", 1).await;
    seed(&app, "/other.md", "elsewhere").await;
    invariant::check(&app, None).await;

    history_on(&app, "/docs", 7).await;
    let a = versions_at(&app, "/docs/a.md").await;
    let a = only(&a);
    assert_eq!(
        (a.kind.as_str(), a.content.as_deref()),
        ("baseline", Some(&b"alpha"[..]))
    );
    assert_eq!((a.window_days, a.superseded_by), (7, None));
    let b = versions_at(&app, "/docs/sub/b.md").await;
    assert_eq!(only(&b).content.as_deref(), Some(&b"beta"[..]));
    let big = versions_at(&app, "/docs/big.bin").await;
    let big = only(&big);
    assert_eq!(big.content, None);
    assert_eq!(
        big.chunk_set(),
        Some(chunk_ids(&app, "/docs/big.bin").await),
        "the same chunks, no copy"
    );
    assert!(versions_at(&app, "/other.md").await.is_empty());
    let sub = folder_rows(&app, "/docs/sub").await;
    assert_eq!(sub.len(), 1, "a start row for the folder: {sub:?}");
    assert!(!sub[0].1, "still open");
    assert!(
        folder_rows(&app, "/docs").await.is_empty(),
        "the root is not versioned"
    );
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn turning_on_over_the_cap_is_too_large() {
    let app = TestApp::spawn_with(|config| config.limits.listing.max_subtree_nodes = 3).await;
    for name in ["a", "b", "c", "d"] {
        seed(&app, &format!("/docs/{name}.md"), name).await;
    }
    let refused = put_policy(&app, json!({"path": "/docs", "history": "on"})).await;
    let error = assert_refused(refused, 413, ErrorCode::TooLarge).await;
    invariant::check(&app, None).await;
    assert!(error.message.contains("per subfolder"), "{}", error.message);
    assert_eq!(version_count(&app).await, 0);
    invariant::check(&app, None).await;

    history_on(&app, "/docs/sub", 30).await;
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn inherit_or_removal_of_an_off_anchor_versions_its_files() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    history_off(&app, "/docs/off").await;
    history_off(&app, "/docs/gone").await;
    seed(&app, "/docs/off/a.md", "a").await;
    seed(&app, "/docs/gone/b.md", "b").await;
    assert_eq!(version_count(&app).await, 0, "off folders keep no versions");
    invariant::check(&app, None).await;

    history_inherit(&app, "/docs/off").await;
    assert_eq!(
        only(&versions_at(&app, "/docs/off/a.md").await).kind,
        "baseline"
    );
    invariant::check(&app, None).await;

    remove_anchor(&app, "/docs/gone").await;
    assert_eq!(
        only(&versions_at(&app, "/docs/gone/b.md").await).kind,
        "baseline"
    );
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn an_override_under_an_on_folder_keeps_its_history_start() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/sub/a.md", "a").await;
    common::clock::age(&app, 5).await;
    invariant::check(&app, None).await;
    let (since, _) = stamps(&app, "/docs").await;

    history_on(&app, "/docs/sub", 7).await;
    assert_eq!(stamps(&app, "/docs/sub").await, (since, None));
    assert_eq!(version_count(&app).await, 1, "still versioned: no baseline");
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn turning_off_sets_history_until_and_inherit_under_an_unset_parent_counts_as_off() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    let (since, until) = stamps(&app, "/docs").await;
    assert!(since.is_some() && until.is_none());
    history_off(&app, "/docs").await;
    let (kept, ended) = stamps(&app, "/docs").await;
    assert_eq!(kept, since, "turning off keeps the start");
    assert!(ended.is_some(), "turning off ends history");

    history_on(&app, "/notes", 30).await;
    history_inherit(&app, "/notes").await;
    let (_, ended) = stamps(&app, "/notes").await;
    assert!(ended.is_some(), "inherit under an unset parent is off");

    common::clock::age(&app, 1).await;
    invariant::check(&app, None).await;
    history_on(&app, "/docs", 30).await;
    let (restarted, cleared) = stamps(&app, "/docs").await;
    assert!(restarted > since, "a new start");
    assert_eq!(cleared, None, "the next start clears the end");
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn a_bad_window_or_window_without_on_is_invalid() {
    let app = TestApp::spawn().await;
    for body in [
        json!({"path": "/docs", "history": "on", "window_days": 0}),
        json!({"path": "/docs", "history": "on", "window_days": 366}),
        json!({"path": "/docs", "history": "off", "window_days": 7}),
        json!({"path": "/docs", "history": null, "window_days": 7}),
    ] {
        assert_refused(put_policy(&app, body).await, 400, ErrorCode::InvalidRequest).await;
        invariant::check(&app, None).await;
    }
}

#[tokio::test]
async fn the_policy_row_records_history_and_window() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 7).await;
    history_off(&app, "/docs").await;
    history_inherit(&app, "/docs").await;
    let tenant = app.tenant_id().await;
    let contexts: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT context FROM changes WHERE tenant_id = $1 AND op = 'policy' AND path = '/docs'
         ORDER BY id",
    )
    .bind(tenant)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    let recorded: Vec<(serde_json::Value, serde_json::Value)> = contexts
        .iter()
        .map(|context| (context["history"].clone(), context["window_days"].clone()))
        .collect();
    assert_eq!(
        recorded,
        [
            (json!("on"), json!(7)),
            (json!("off"), json!(null)),
            (json!(null), json!(null)),
        ]
    );
    assert!(
        contexts
            .iter()
            .all(|context| context.get("history").is_some())
    );
}

#[tokio::test]
async fn a_window_change_updates_the_versions_the_anchor_made() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/a.md", "one").await;
    seed(&app, "/docs/a.md", "two").await;
    history_on(&app, "/docs", 3).await;
    let versions = versions_at(&app, "/docs/a.md").await;
    assert!(
        versions.iter().all(|version| version.window_days == 3),
        "{versions:?}"
    );
    let tenant = app.tenant_id().await;
    let expiry_matches: bool = sqlx::query_scalar(
        "SELECT bool_and(v.expires_at = c.created_at + make_interval(days => 3))
         FROM versions v JOIN changes c ON c.tenant_id = v.tenant_id AND c.id = v.superseded_by
         WHERE v.tenant_id = $1",
    )
    .bind(tenant)
    .fetch_one(app.owner_pool().await)
    .await
    .unwrap();
    assert!(expiry_matches);
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn turning_history_on_again_resumes_an_unchanged_file_and_baselines_a_changed_one() {
    let app = TestApp::spawn().await;
    history_on(&app, "/docs", 30).await;
    seed(&app, "/docs/kept.md", "kept").await;
    seed(&app, "/docs/changed.md", "one").await;
    history_off(&app, "/docs").await;
    seed(&app, "/docs/changed.md", "two").await;
    invariant::check(&app, None).await;

    history_on(&app, "/docs", 30).await;
    let kept = versions_at(&app, "/docs/kept.md").await;
    assert_eq!(
        (only(&kept).kind.as_str(), only(&kept).superseded_by),
        ("create", None),
        "nothing changed it: its version is resumed"
    );
    let changed = versions_at(&app, "/docs/changed.md").await;
    let kinds: Vec<&str> = changed
        .iter()
        .map(|version| version.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        ["create", "baseline"],
        "changed while off: a baseline"
    );
    assert_eq!(changed[1].content.as_deref(), Some(&b"two"[..]));
    invariant::check(&app, None).await;
}
