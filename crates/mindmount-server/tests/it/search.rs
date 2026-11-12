use crate::common;

use common::{ADMIN_SCOPES, Actor, JwtIssuer, TestApp, p};
use mindmount_proto::api::{
    CreateLinkRequest, GlobRequest, GlobResponse, GrepLine, GrepOutput, GrepRequest,
    TruncatedReason,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use reqwest::Method;

async fn glob_response(actor: Actor<'_>, path: &str, pattern: &str) -> reqwest::Response {
    let body = GlobRequest {
        path: p(path),
        pattern: pattern.into(),
        limit: None,
    };
    actor
        .request(Method::POST, "/v1/glob")
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn glob(actor: Actor<'_>, path: &str, pattern: &str, limit: Option<usize>) -> GlobResponse {
    let body = GlobRequest {
        path: p(path),
        pattern: pattern.into(),
        limit,
    };
    let response = actor
        .request(Method::POST, "/v1/glob")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn strs(paths: &[FsPath]) -> Vec<&str> {
    paths.iter().map(FsPath::as_str).collect()
}

#[tokio::test]
async fn globs_with_star_and_double_star() {
    let app = TestApp::spawn().await;
    for f in [
        "/kb/a.md",
        "/kb/b.txt",
        "/kb/x/c.md",
        "/kb/x/y/d.md",
        "/other/e.md",
    ] {
        app.root().seed_text(f, "x").await;
    }
    assert_eq!(
        strs(&glob(app.root(), "/kb", "*.md", None).await.paths),
        vec!["/kb/a.md"]
    );
    assert_eq!(
        strs(&glob(app.root(), "/kb", "**/*.md", None).await.paths),
        vec!["/kb/a.md", "/kb/x/c.md", "/kb/x/y/d.md"]
    );
    assert_eq!(
        strs(&glob(app.root(), "/kb", "x/**/*.md", None).await.paths),
        vec!["/kb/x/c.md", "/kb/x/y/d.md"]
    );
    assert_eq!(
        strs(&glob(app.root(), "/", "**/d.md", None).await.paths),
        vec!["/kb/x/y/d.md"]
    );
}

#[tokio::test]
async fn follows_only_traversable_readable_links_with_virtual_paths() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/projects/p-1/t.md", "x").await;
    app.root().seed_text("/projects/p-2/t.md", "x").await;
    app.root().seed_text("/accounts/acme/info.md", "x").await;
    app.restrict("/projects/p-2", "bob").await;
    app.link("/me/p-1", "/projects/p-1", true).await;
    app.link("/me/p-2", "/projects/p-2", true).await;
    app.link("/me/acme", "/accounts/acme", false).await;
    let found = glob(app.user("alice"), "/me", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/me/p-1/t.md"]);
    assert!(found.is_complete());
}

#[tokio::test]
async fn link_cycles_terminate() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a/f.md", "x").await;
    app.root().seed_text("/b/g.md", "x").await;
    app.link("/a/to-b", "/b", true).await;
    app.link("/b/to-a", "/a", true).await;
    let found = glob(app.root(), "/a", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/a/f.md", "/a/to-b/g.md"]);
}

#[tokio::test]
async fn hides_unreadable_files_and_reports_truncation() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().seed_text(&format!("/kb/f{i}.md"), "x").await;
    }
    app.root().seed_text("/kb/secret/s.md", "x").await;
    app.restrict("/kb/secret", "bob").await;
    let found = glob(app.user("alice"), "/kb", "**/*.md", Some(3)).await;
    assert_eq!(
        strs(&found.paths),
        vec!["/kb/f0.md", "/kb/f1.md", "/kb/f2.md"]
    );
    assert!(!found.is_complete());
    assert_eq!(found.truncated_reason, Some(TruncatedReason::Limit));
}

#[tokio::test]
async fn an_unreadable_link_is_not_searchable_even_when_its_target_is_readable() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/doc.md", "x").await;
    app.root().seed_text("/private/own.md", "x").await;
    app.restrict("/private", "bob").await;
    app.link("/private/alias", "/shared", true).await;
    common::assert_refused(
        glob_response(app.user("alice"), "/private/alias", "**/*.md").await,
        404,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        strs(
            &glob(app.user("alice"), "/shared", "**/*.md", None)
                .await
                .paths
        ),
        vec!["/shared/doc.md"]
    );
}

#[tokio::test]
async fn a_hidden_link_inside_the_searched_folder_is_not_followed() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/shared/doc.md", "x").await;
    app.root().seed_text("/kb/sec/own.md", "x").await;
    app.root().seed_text("/kb/open.md", "x").await;
    app.restrict("/kb/sec", "bob").await;
    app.link("/kb/sec/alias", "/shared", true).await;
    let found = glob(app.user("alice"), "/kb", "**/*.md", None).await;
    assert_eq!(strs(&found.paths), vec!["/kb/open.md"]);
    let as_bob = glob(app.user("bob"), "/kb", "**/*.md", None).await;
    assert_eq!(
        strs(&as_bob.paths),
        vec!["/kb/open.md", "/kb/sec/alias/doc.md", "/kb/sec/own.md"]
    );
}

#[tokio::test]
async fn a_search_root_that_is_a_file_answers_by_visibility() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/mine.md", "x").await;
    app.root().seed_text("/vault/secret.md", "x").await;
    app.root().seed_text("/private/own.md", "x").await;
    app.restrict("/vault", "bob").await;
    app.restrict("/private", "bob").await;
    app.link("/private/to-file", "/kb/mine.md", true).await;
    let alice = || app.user("alice");
    for (path, status, code) in [
        ("/vault/secret.md", 404, ErrorCode::NotFound),
        ("/kb/mine.md", 409, ErrorCode::NotADirectory),
        ("/private/to-file", 404, ErrorCode::NotFound),
    ] {
        common::assert_refused(glob_response(alice(), path, "*").await, status, code).await;
    }
}

/// Hidden scopes are neither searched nor counted, so they can't push visible ones out or
/// reveal themselves through a `scopes` truncation.
#[tokio::test]
async fn hidden_scopes_do_not_count_against_the_scope_limit() {
    let app = TestApp::spawn_with(|config| config.limits.search.search_max_scopes = 3).await;
    app.root().seed_text("/kb/own.md", "x").await;
    for i in 0..4 {
        app.root()
            .seed_text(&format!("/vault/v{i}/s.md"), "x")
            .await;
        app.restrict(&format!("/vault/v{i}"), "bob").await;
        app.link(&format!("/kb/a-hidden-{i}"), &format!("/vault/v{i}"), true)
            .await;
    }
    for i in 0..2 {
        app.root().seed_text(&format!("/pub/p{i}/t.md"), "x").await;
        app.link(&format!("/kb/z-open-{i}"), &format!("/pub/p{i}"), true)
            .await;
    }
    let found = glob(app.user("alice"), "/kb", "**/*.md", None).await;
    assert_eq!(
        strs(&found.paths),
        vec!["/kb/own.md", "/kb/z-open-0/t.md", "/kb/z-open-1/t.md"]
    );
    assert!(found.is_complete(), "{:?}", found.truncated_reason);
}

#[tokio::test]
async fn scopes_outside_the_token_paths_do_not_count_against_the_scope_limit() {
    use mindmount_server::auth::{Caller, Scopes};

    let app = TestApp::spawn_with(|config| config.limits.search.search_max_scopes = 3).await;
    app.root().seed_text("/me/own.md", "x").await;
    for i in 0..4 {
        app.root().seed_text(&format!("/out/o{i}/s.md"), "x").await;
        app.link(&format!("/me/a-out-{i}"), &format!("/out/o{i}"), true)
            .await;
    }
    for i in 0..2 {
        app.root()
            .seed_text(&format!("/me/in/p{i}/t.md"), "x")
            .await;
        app.link(&format!("/me/z-in-{i}"), &format!("/me/in/p{i}"), true)
            .await;
    }
    let restricted = Caller {
        principal: "agent".into(),
        groups: Vec::new(),
        scopes: Scopes::parse("fs:read fs:admin"),
        paths: Some(vec![p("/me")]),
    };
    let request = GlobRequest {
        path: p("/me"),
        pattern: "*/t.md".into(),
        limit: None,
    };
    let tenant = app.tenant_id().await;
    let found = mindmount_server::store::search::glob(&app.state, tenant, &restricted, &request)
        .await
        .unwrap();
    assert_eq!(
        strs(&found.paths),
        vec!["/me/z-in-0/t.md", "/me/z-in-1/t.md"]
    );
    assert!(found.is_complete(), "{:?}", found.truncated_reason);
}

/// A link path under `/s` whose length, plus `/l2`, passes the 4,096-byte path limit.
fn link_path_at_the_length_limit() -> String {
    let mut path = String::from("/s");
    while path.len() + 202 < 4_094 {
        path.push('/');
        path.push_str(&"a".repeat(200));
    }
    let tail = 4_094 - path.len() - 1;
    format!("{path}/{}", "b".repeat(tail))
}

/// When the scope query returned more rows than the limit, scopes were left unfetched even
/// if some fetched ones were dropped afterwards (here, one whose virtual path is too long to
/// name), so the search is partial.
#[tokio::test]
async fn scopes_cut_by_the_query_limit_mark_the_search_partial() {
    let app = TestApp::spawn_with(|config| config.limits.search.search_max_scopes = 2).await;
    app.root().seed_text("/t/x.md", "x").await;
    app.root().seed_text("/u/y.md", "x").await;
    let long_link = link_path_at_the_length_limit();
    assert_eq!(long_link.len(), 4_094);
    app.link(&long_link, "/t", true).await;
    app.link("/t/l2", "/u", true).await;

    // Scopes: `/s`, `/t` through the long link, and `/u` through `/t/l2`, whose virtual path
    // is past the limit. Three rows for a limit of two; the third is dropped in Rust.
    let found = glob(app.root(), "/s", "**/*.md", None).await;
    assert!(!found.is_complete());
    assert_eq!(found.truncated_reason, Some(TruncatedReason::Scopes));
}

#[tokio::test]
async fn a_spent_time_budget_returns_partial_results() {
    let app = TestApp::spawn_with(|config| {
        config.limits.search.search_time_budget = std::time::Duration::ZERO
    })
    .await;
    app.root().seed_text("/kb/a.md", "x").await;
    let found = glob(app.root(), "/kb", "**/*.md", None).await;
    assert!(!found.is_complete());
    assert_eq!(found.truncated_reason, Some(TruncatedReason::Time));
}

#[tokio::test]
async fn a_statement_timeout_counts_as_an_exhausted_budget() {
    use mindmount_server::store::budget::{BudgetOutcome, limit_statement_time, within_budget};
    use std::time::{Duration, Instant};

    let app = TestApp::spawn().await;
    let mut tx = app
        .state
        .db
        .tenant_read_tx(app.tenant_id().await)
        .await
        .unwrap();
    assert_eq!(
        limit_statement_time(&mut tx, Instant::now() + Duration::from_millis(20))
            .await
            .unwrap(),
        BudgetOutcome::Within
    );
    let slept = sqlx::query("SELECT pg_sleep(1)").execute(&mut *tx).await;
    assert!(within_budget(slept).unwrap().is_none());
    tx.rollback().await.unwrap();
}

async fn link_with_token(app: &TestApp, token: &str, path: &str, target: &str) {
    let body = CreateLinkRequest {
        path: p(path),
        target: p(target),
        traverse: true,
    };
    let response = app
        .client
        .post(app.url("/v1/links"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{path}");
}

async fn glob_with_token(app: &TestApp, token: &str, path: &str) -> reqwest::Response {
    let body = GlobRequest {
        path: p(path),
        pattern: "**/*.md".into(),
        limit: None,
    };
    app.client
        .post(app.url("/v1/glob"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// `/me/out` leads to `/a`, outside the token's paths, and `/a/back` leads back into `/me`.
/// The second hop names a link inside `/a`, so it must stay hidden as well.
#[tokio::test]
async fn a_paths_token_sees_no_scope_outside_its_paths_nor_reached_through_one() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let admin = issuer.admin_token(&app.tenant);
    for file in ["/me/f.md", "/me/z/h.md", "/a/g.md"] {
        app.with_token(&admin).seed_text(file, "x").await;
    }
    link_with_token(&app, &admin, "/me/out", "/a").await;
    link_with_token(&app, &admin, "/a/back", "/me/z").await;
    let narrow = issuer.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/me"]));

    let response = glob_with_token(&app, &narrow, "/me").await;
    assert_eq!(response.status(), 200);
    let found: GlobResponse = response.json().await.unwrap();
    assert_eq!(strs(&found.paths), vec!["/me/f.md", "/me/z/h.md"]);

    for outside in ["/a", "/me/out"] {
        let response = glob_with_token(&app, &narrow, outside).await;
        common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    }
}

fn grep_request(path: &str, pattern: &str) -> GrepRequest {
    GrepRequest {
        path: p(path),
        pattern: pattern.into(),
        fixed: false,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Lines,
        context_lines: 0,
        limit: None,
    }
}

fn parse_ndjson(body: &str) -> Vec<GrepLine> {
    body.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn grep_response(actor: Actor<'_>, request: &GrepRequest) -> reqwest::Response {
    actor
        .request(Method::POST, "/v1/grep")
        .json(request)
        .send()
        .await
        .unwrap()
}

async fn grep(actor: Actor<'_>, request: &GrepRequest) -> Vec<GrepLine> {
    let response = grep_response(actor, request).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/x-ndjson",
        "grep answers in NDJSON"
    );
    parse_ndjson(&response.text().await.unwrap())
}

fn matches(lines: &[GrepLine]) -> Vec<(String, u64, String)> {
    lines
        .iter()
        .filter_map(|line| match line {
            GrepLine::Match {
                path,
                line_number,
                line,
                context: false,
            } => Some((path.to_string(), *line_number, line.clone())),
            _ => None,
        })
        .collect()
}

fn matched_paths(lines: &[GrepLine]) -> Vec<String> {
    matches(lines)
        .into_iter()
        .map(|(path, _, _)| path)
        .collect()
}

fn summary(lines: &[GrepLine]) -> (bool, Option<TruncatedReason>, u64) {
    match lines.last().unwrap() {
        GrepLine::Summary {
            complete,
            truncated_reason,
            skipped_files,
            ..
        } => (*complete, *truncated_reason, *skipped_files),
        other => panic!("last line must be the summary, got {other:?}"),
    }
}

fn files_scanned(lines: &[GrepLine]) -> u64 {
    match lines.last().unwrap() {
        GrepLine::Summary { files_scanned, .. } => *files_scanned,
        other => panic!("last line must be the summary, got {other:?}"),
    }
}

#[tokio::test]
async fn finds_lines_with_numbers_literal_and_regex() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/kb/a.md", "intro\nerror: 42 failed\nok")
        .await;
    app.root().seed_text("/kb/b.md", "year 2024\nnothing").await;
    let literal = grep(app.root(), &grep_request("/kb", "error: [0-9]+")).await;
    assert_eq!(
        matches(&literal),
        vec![("/kb/a.md".into(), 2, "error: 42 failed".into())]
    );
    assert_eq!(files_scanned(&literal), 1, "the pre-filter drops b.md");
    let no_literal = grep(app.root(), &grep_request("/kb", r"\d{4}")).await;
    assert_eq!(
        matches(&no_literal),
        vec![("/kb/b.md".into(), 1, "year 2024".into())]
    );
    assert_eq!(summary(&no_literal), (true, None, 0));
    assert_eq!(files_scanned(&no_literal), 2, "no pre-filter");
}

#[tokio::test]
async fn honours_flags_outputs_and_context() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/kb/a.md", "one\nHELLO a.b\nthree\nhello axb")
        .await;
    app.root().seed_text("/kb/c.txt", "hello").await;

    let mut ci = grep_request("/kb", "hello");
    ci.case_insensitive = true;
    ci.include_glob = Some("*.md".into());
    assert_eq!(matches(&grep(app.root(), &ci).await).len(), 2);

    let mut fixed = grep_request("/kb", "a.b");
    fixed.fixed = true;
    assert_eq!(
        matches(&grep(app.root(), &fixed).await),
        vec![("/kb/a.md".into(), 2, "HELLO a.b".into())]
    );

    let mut counted = grep_request("/kb", "hello");
    counted.output = GrepOutput::Count;
    let counted = grep(app.root(), &counted).await;
    assert!(counted.iter().any(|l| matches!(
        l,
        GrepLine::File { path, count: Some(1) } if path.as_str() == "/kb/a.md"
    )));

    let mut files = grep_request("/kb", "hello");
    files.output = GrepOutput::Files;
    let listed = grep(app.root(), &files).await;
    assert_eq!(listed.len(), 3, "two files + summary: {listed:?}");
    assert!(
        listed
            .iter()
            .all(|l| !matches!(l, GrepLine::File { count: Some(_), .. }))
    );

    let mut context = grep_request("/kb", "three");
    context.context_lines = 1;
    let with_context = grep(app.root(), &context).await;
    assert_eq!(with_context.len(), 4, "before + match + after + summary");
}

#[tokio::test]
async fn grep_follows_traversable_links_and_skips_blobs_and_hidden_files() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/projects/p-1/t.md", "pricing tiers")
        .await;
    app.root()
        .seed_text("/projects/secret/s.md", "pricing secret")
        .await;
    app.restrict("/projects/secret", "bob").await;
    app.link("/me/p-1", "/projects/p-1", true).await;
    let blob = app
        .root()
        .request(Method::PUT, &Actor::file_url("/me/blob.bin"))
        .body(vec![0xff_u8; 300_000])
        .send()
        .await
        .unwrap();
    assert!(blob.status().is_success());
    assert!(
        common::stored_content(&app, "/me/blob.bin")
            .await
            .in_object_storage
    );
    let found = grep(app.user("alice"), &grep_request("/me", "pricing")).await;
    assert_eq!(
        matches(&found),
        vec![("/me/p-1/t.md".into(), 1, "pricing tiers".into())]
    );
    assert_eq!(summary(&found), (true, None, 1));

    let mut only_markdown = grep_request("/me", "pricing");
    only_markdown.include_glob = Some("*.md".into());
    let filtered = grep(app.user("alice"), &only_markdown).await;
    assert_eq!(summary(&filtered), (true, None, 0), "the blob is not *.md");

    let everything = grep(app.user("alice"), &grep_request("/projects", "pricing")).await;
    assert_eq!(matches(&everything).len(), 1, "secret file is hidden");
}

fn listed_files(lines: &[GrepLine]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| match line {
            GrepLine::File { path, .. } => Some(path.to_string()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn grep_summary_names_skipped_files() {
    let app = TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/kb/b.bin"))
        .body(b"pricing\0tiers".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);

    let response = grep_response(app.root(), &grep_request("/kb", "pricing")).await;
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    let last: serde_json::Value = serde_json::from_str(body.lines().last().unwrap()).unwrap();
    assert_eq!(last["skipped_files"], 1);
}

#[tokio::test]
async fn grep_skips_small_binary_files_and_counts_them() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/t.md", "pricing tiers").await;
    app.root().seed_text("/kb/u.md", "Pricing plans").await;
    let mut not_text = b"\xff".to_vec();
    not_text.extend_from_slice(b"pricing");
    for (path, body) in [
        ("/kb/b.bin", b"pricing\0tiers".to_vec()),
        ("/kb/c.bin", not_text),
    ] {
        let response = app
            .root()
            .request(Method::PUT, &Actor::file_url(path))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        assert_eq!(
            common::stored_content(&app, path).await.is_text,
            Some(false)
        );
    }

    let exact = grep(app.root(), &grep_request("/kb", "pricing")).await;
    assert_eq!(matched_paths(&exact), vec!["/kb/t.md"]);
    assert_eq!(summary(&exact), (true, None, 2));

    let mut any_case = grep_request("/kb", "pricing");
    any_case.case_insensitive = true;
    let found = grep(app.root(), &any_case).await;
    assert_eq!(matched_paths(&found), vec!["/kb/t.md", "/kb/u.md"]);
    assert_eq!(summary(&found).2, 2);

    for output in [GrepOutput::Files, GrepOutput::Count] {
        let mut listed = any_case.clone();
        listed.output = output;
        let lines = grep(app.root(), &listed).await;
        assert_eq!(
            listed_files(&lines),
            vec!["/kb/t.md", "/kb/u.md"],
            "{output:?}"
        );
        assert_eq!(summary(&lines).2, 2, "{output:?}");
    }
}

#[tokio::test]
async fn grep_truncates_at_the_limit_and_rejects_bad_regex() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/kb/many.md", &"hit\n".repeat(10))
        .await;
    let mut limited = grep_request("/kb", "hit");
    limited.limit = Some(3);
    let found = grep(app.root(), &limited).await;
    assert_eq!(matches(&found).len(), 3);
    assert_eq!(summary(&found), (false, Some(TruncatedReason::Limit), 0));

    let mut exact = grep_request("/kb", "hit");
    exact.limit = Some(10);
    assert_eq!(summary(&grep(app.root(), &exact).await), (true, None, 0));

    common::assert_refused(
        grep_response(app.root(), &grep_request("/kb", "(unclosed")).await,
        400,
        ErrorCode::InvalidRequest,
    )
    .await;
}

#[tokio::test]
async fn case_insensitive_prefilter_keeps_unicode_folds_onto_ascii() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/kb/kelvin.md", "\u{212A}iss me")
        .await;
    let mut ci = grep_request("/kb", "kiss");
    ci.case_insensitive = true;
    assert_eq!(
        matches(&grep(app.root(), &ci).await),
        vec![("/kb/kelvin.md".into(), 1, "\u{212A}iss me".into())]
    );
}

#[tokio::test]
async fn a_long_matching_line_is_cut_to_a_bounded_size() {
    let app = TestApp::spawn().await;
    let long_line = format!("needle {}", "x".repeat(20_000));
    app.root().seed_text("/kb/long.md", &long_line).await;
    let found = matches(&grep(app.root(), &grep_request("/kb", "needle")).await);
    assert_eq!(found.len(), 1);
    let line = &found[0].2;
    assert!(line.starts_with("needle "));
    assert!(line.ends_with('…'), "a cut line is marked");
    assert!(line.len() < 5_000, "{} bytes", line.len());
}

#[tokio::test]
async fn grep_stops_at_the_response_byte_budget() {
    const BUDGET: usize = 4_096;
    let app = TestApp::spawn_with(|config| config.limits.batch.read_batch_max_bytes = BUDGET).await;
    let text = format!("needle {}\n", "y".repeat(1_000)).repeat(3);
    for i in 0..10 {
        app.root().seed_text(&format!("/kb/f{i}.md"), &text).await;
    }
    let response = app
        .root()
        .request(Method::POST, "/v1/grep")
        .json(&grep_request("/kb", "needle"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.len() <= BUDGET, "{} bytes", body.len());
    let lines = parse_ndjson(&body);
    assert!(!matches(&lines).is_empty());
    assert_eq!(summary(&lines), (false, Some(TruncatedReason::Bytes), 0));
}

#[tokio::test]
async fn grep_with_a_spent_time_budget_returns_a_partial_summary() {
    let app = TestApp::spawn_with(|config| {
        config.limits.search.search_time_budget = std::time::Duration::ZERO
    })
    .await;
    app.root().seed_text("/kb/a.md", "needle").await;
    let found = grep(app.root(), &grep_request("/kb", "needle")).await;
    assert_eq!(found.len(), 1, "summary only");
    assert_eq!(summary(&found), (false, Some(TruncatedReason::Time), 0));
}

#[tokio::test]
async fn a_grep_root_that_is_a_file_answers_by_visibility() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/mine.md", "x").await;
    app.root().seed_text("/vault/secret.md", "x").await;
    app.root().seed_text("/private/own.md", "x").await;
    app.restrict("/vault", "bob").await;
    app.restrict("/private", "bob").await;
    app.link("/private/to-file", "/kb/mine.md", true).await;
    let alice = || app.user("alice");
    let at = |path: &str| grep_request(path, "x");
    for (path, status, code) in [
        ("/vault/secret.md", 404, ErrorCode::NotFound),
        ("/kb/mine.md", 409, ErrorCode::NotADirectory),
        ("/private/to-file", 404, ErrorCode::NotFound),
    ] {
        common::assert_refused(grep_response(alice(), &at(path)).await, status, code).await;
    }
}

#[tokio::test]
async fn grep_does_not_follow_a_hidden_link_inside_the_searched_folder() {
    let app = TestApp::spawn().await;
    app.root()
        .seed_text("/shared/doc.md", "needle shared")
        .await;
    app.root().seed_text("/kb/sec/own.md", "needle own").await;
    app.root().seed_text("/kb/open.md", "needle open").await;
    app.restrict("/kb/sec", "bob").await;
    app.link("/kb/sec/alias", "/shared", true).await;
    let as_alice = grep(app.user("alice"), &grep_request("/kb", "needle")).await;
    assert_eq!(matched_paths(&as_alice), vec!["/kb/open.md"]);
    let as_bob = grep(app.user("bob"), &grep_request("/kb", "needle")).await;
    assert_eq!(
        matched_paths(&as_bob),
        vec!["/kb/open.md", "/kb/sec/own.md", "/kb/sec/alias/doc.md"]
    );
}

/// `/me/out` leads to `/a`, outside the token's paths, and `/a/back` leads back into `/me`.
#[tokio::test]
async fn a_paths_token_greps_nothing_outside_its_paths() {
    let (app, issuer): (TestApp, JwtIssuer) = TestApp::spawn_jwt().await;
    let admin = issuer.admin_token(&app.tenant);
    for file in ["/me/f.md", "/me/z/h.md", "/a/g.md"] {
        app.with_token(&admin).seed_text(file, "needle").await;
    }
    link_with_token(&app, &admin, "/me/out", "/a").await;
    link_with_token(&app, &admin, "/a/back", "/me/z").await;
    let narrow = issuer.token(&app.tenant, "agent", ADMIN_SCOPES, Some(&["/me"]));
    let grep_with_token = |path: &str| {
        app.client
            .post(app.url("/v1/grep"))
            .bearer_auth(&narrow)
            .json(&grep_request(path, "needle"))
            .send()
    };

    let response = grep_with_token("/me").await.unwrap();
    assert_eq!(response.status(), 200);
    let found = parse_ndjson(&response.text().await.unwrap());
    assert_eq!(matched_paths(&found), vec!["/me/f.md", "/me/z/h.md"]);

    for outside in ["/a", "/me/out"] {
        let response = grep_with_token(outside).await.unwrap();
        common::assert_refused(response, 403, ErrorCode::Forbidden).await;
    }
}

#[tokio::test]
async fn a_nul_in_the_pattern_searches_without_a_prefilter() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/a.md", "abcd").await;
    let escaped = grep(app.root(), &grep_request("/kb", r"ab\x00cd")).await;
    assert!(matches(&escaped).is_empty());
    assert_eq!(summary(&escaped), (true, None, 0));

    let mut fixed = grep_request("/kb", "ab\u{0}cd");
    fixed.fixed = true;
    let literal = grep(app.root(), &fixed).await;
    assert!(matches(&literal).is_empty());
    assert_eq!(summary(&literal), (true, None, 0));
}

/// The upload rule flags only valid UTF-8 as text; a row that breaks that is a server fault,
/// so grep answers `500` and never panics.
#[tokio::test]
async fn grep_answers_500_for_a_text_row_that_is_not_utf8() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/kb/a.md", "needle").await;
    app.owner_sql(
        "UPDATE nodes SET content = '\\xff'::bytea WHERE tenant_id = $1 AND path = '/kb/a.md'",
    )
    .await;
    let response = grep_response(app.root(), &grep_request("/kb", "needle")).await;
    assert_eq!(response.status(), 500);
    assert_eq!(app.root().stat("/kb/a.md").await.status(), 200);
}
