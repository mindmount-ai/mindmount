//! The number of SQL statements an inline write runs, pinned so that later work on file
//! history cannot add round trips to the hot path unnoticed.

use crate::common;

use common::TestApp;
use common::logs::Logs;
use mindmount_proto::wire::routes::BATCH;
use reqwest::Method;

/// Measured on speed-fast, a39f3e2.
const INLINE_OVERWRITE_STATEMENTS: usize = 9;
/// Measured on speed-fast, a39f3e2.
const BATCH_STATEMENTS: usize = 12;
/// Measured on speed-fast, a39f3e2.
const DELETE_STATEMENTS: usize = 8;

/// Tables that only file history and large content write; an inline write without history
/// touches none of them.
const HISTORY_TABLES: [&str; 4] = [
    "versions",
    "folder_versions",
    "object_deletes",
    "object_uploads",
];

/// sqlx looks a type up in `pg_type` the first time a connection meets it, so whether the
/// lookup runs depends on which pooled connection served the request, not on the server.
const TYPE_LOOKUP: &str = "summary=\"SELECT pg_type.oid";

/// The SQL statements the server ran while `logs` was capturing, one log line each.
fn statements(logs: &Logs) -> Vec<String> {
    logs.text()
        .lines()
        .filter(|line| line.contains("sqlx::query") && !line.contains(TYPE_LOOKUP))
        .map(str::to_owned)
        .collect()
}

fn assert_statements(logs: &Logs, expected: usize) {
    let statements = statements(logs);
    let listing = statements.join("\n");
    assert_eq!(statements.len(), expected, "{listing}");
    for statement in &statements {
        for table in HISTORY_TABLES {
            assert!(
                !names_table(statement, table),
                "a statement names {table}: {statement}"
            );
        }
    }
}

fn names_table(statement: &str, table: &str) -> bool {
    statement
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|word| word.eq_ignore_ascii_case(table))
}

#[tokio::test]
async fn an_inline_overwrite_runs_the_pinned_statements() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "old").await;
    let (_guard, logs) = common::logs::capture();
    assert_eq!(app.root().put_text("/a.md", "new").await.status(), 200);
    assert_statements(&logs, INLINE_OVERWRITE_STATEMENTS);
}

#[tokio::test]
async fn an_inline_batch_runs_the_pinned_statements() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/old1.md", "old").await;
    app.root().seed_text("/old2.md", "old").await;
    let paths = ["/new1.md", "/new2.md", "/new3.md", "/old1.md", "/old2.md"];
    let items: Vec<_> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| serde_json::json!({"op": "put", "path": path, "body": format!("b{index}")}))
        .collect();
    let mut form = reqwest::multipart::Form::new().part(
        "items",
        reqwest::multipart::Part::text(serde_json::json!({ "items": items }).to_string())
            .mime_str("application/json")
            .unwrap(),
    );
    for index in 0..paths.len() {
        form = form.part(
            format!("b{index}"),
            reqwest::multipart::Part::bytes(format!("body {index}").into_bytes())
                .mime_str("application/octet-stream")
                .unwrap(),
        );
    }
    let (_guard, logs) = common::logs::capture();
    let response = app
        .root()
        .request(Method::POST, BATCH)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let answer: mindmount_proto::api::BatchResponse = response.json().await.unwrap();
    let statuses: Vec<u16> = answer.items.iter().map(|item| item.status).collect();
    assert_eq!(statuses, [201, 201, 201, 200, 200]);
    assert_statements(&logs, BATCH_STATEMENTS);
}

#[tokio::test]
async fn an_inline_delete_runs_the_pinned_statements() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "x").await;
    let (_guard, logs) = common::logs::capture();
    assert_eq!(app.root().delete_file("/a.md").await.status(), 204);
    assert_statements(&logs, DELETE_STATEMENTS);
}
