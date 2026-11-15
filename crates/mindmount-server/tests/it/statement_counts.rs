//! The number of SQL statements an inline write runs, pinned so that file history cannot add
//! round trips to the hot path unnoticed, and the rule that an unversioned write names no
//! history table. Counted as the batch's statement counts are (`counted_statements`): the
//! transaction's opening and `COMMIT` are left out. The batch's own pins are in `batch.rs`
//! (`a_batch_without_links_runs_few_statements`).

use crate::common;

use common::{TestApp, counted_statements, reset_statements_of, spawn_counting, statements_of};
use mindmount_proto::wire::routes::BATCH;
use reqwest::Method;

/// Measured on speed-fast, 8aeac70, with the same counting rule.
const INLINE_OVERWRITE_STATEMENTS: i64 = 8;
/// Measured on speed-fast, 8aeac70, with the same counting rule.
const DELETE_STATEMENTS: i64 = 7;

/// Tables that only file history and large content write; an inline write without history
/// touches none of them.
const HISTORY_TABLES: [&str; 4] = [
    "versions",
    "folder_versions",
    "object_deletes",
    "object_uploads",
];

/// The statements `role` ran since the last reset: their count by the counting rule, and the
/// list, which must name no history table.
pub(crate) async fn counted_without_history(app: &TestApp, role: u32) -> i64 {
    let statements = statements_of(app, role).await;
    let listing = format!("{statements:#?}");
    for (statement, _) in &statements {
        for table in HISTORY_TABLES {
            assert!(
                !names_table(statement, table),
                "a statement names {table}: {statement}\n{listing}"
            );
        }
    }
    counted_statements(app, role).await
}

fn names_table(statement: &str, table: &str) -> bool {
    statement
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|word| word.eq_ignore_ascii_case(table))
}

#[tokio::test]
async fn an_inline_overwrite_runs_the_pinned_statements() {
    let (app, role) = spawn_counting().await;
    for path in ["/w.md", "/a.md"] {
        app.root().seed_text(path, "old").await;
    }
    // Warm-up: the first run on the connection may look up types first.
    assert_eq!(app.root().put_text("/w.md", "new").await.status(), 200);

    reset_statements_of(&app, role).await;
    assert_eq!(app.root().put_text("/a.md", "new").await.status(), 200);
    let counted = counted_without_history(&app, role).await;
    assert_eq!(
        counted,
        INLINE_OVERWRITE_STATEMENTS,
        "{:#?}",
        statements_of(&app, role).await
    );
}

#[tokio::test]
async fn an_inline_delete_runs_the_pinned_statements() {
    let (app, role) = spawn_counting().await;
    for path in ["/w.md", "/a.md"] {
        app.root().seed_text(path, "x").await;
    }
    assert_eq!(app.root().delete_file("/w.md").await.status(), 204);

    reset_statements_of(&app, role).await;
    assert_eq!(app.root().delete_file("/a.md").await.status(), 204);
    let counted = counted_without_history(&app, role).await;
    assert_eq!(
        counted,
        DELETE_STATEMENTS,
        "{:#?}",
        statements_of(&app, role).await
    );
}

/// A batch of new, replaced and deleted inline files outside every versioned folder names no
/// history table; `batch.rs` pins its count.
#[tokio::test]
async fn an_inline_batch_names_no_history_table() {
    let (app, role) = spawn_counting().await;
    for path in ["/old1.md", "/old2.md", "/gone.md"] {
        app.root().seed_text(path, "old").await;
    }
    let puts = ["/new1.md", "/new2.md", "/old1.md", "/old2.md"];
    let mut items: Vec<_> = puts
        .iter()
        .enumerate()
        .map(|(index, path)| {
            serde_json::json!({"op": "put", "path": path, "body": format!("b{index}")})
        })
        .collect();
    items.push(serde_json::json!({"op": "delete", "path": "/gone.md"}));
    let mut form = reqwest::multipart::Form::new().part(
        "items",
        reqwest::multipart::Part::text(serde_json::json!({ "items": items }).to_string())
            .mime_str("application/json")
            .unwrap(),
    );
    for index in 0..puts.len() {
        form = form.part(
            format!("b{index}"),
            reqwest::multipart::Part::bytes(format!("body {index}").into_bytes())
                .mime_str("application/octet-stream")
                .unwrap(),
        );
    }

    reset_statements_of(&app, role).await;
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
    assert_eq!(statuses, [201, 201, 200, 200, 204]);
    counted_without_history(&app, role).await;
}
