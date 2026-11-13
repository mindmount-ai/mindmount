//! Moves the database's recorded times back, so a test sees what happens once time passes
//! without waiting for it.

use super::TestApp;

/// Every time a history or delete-queue rule compares with `now()`, in the app's tenant.
const AGED_COLUMNS: [(&str, &[&str]); 6] = [
    ("changes", &["created_at"]),
    ("versions", &["updated_at", "expires_at"]),
    ("folder_versions", &["expires_at"]),
    ("nodes", &["history_since", "history_until"]),
    ("object_deletes", &["next_attempt_at"]),
    ("object_uploads", &["heartbeat_at"]),
];

/// Shifts every recorded time of the app's tenant `minutes` into the past, as the table owner.
pub async fn age(app: &TestApp, minutes: i64) {
    let statements: Vec<String> = AGED_COLUMNS
        .iter()
        .map(|(table, columns)| {
            let set: Vec<String> = columns
                .iter()
                .map(|column| format!("{column} = {column} - make_interval(mins => $2)"))
                .collect();
            format!("UPDATE {table} SET {} WHERE tenant_id = $1", set.join(", "))
        })
        .collect();
    let tenant = app.tenant_id().await;
    let minutes = i32::try_from(minutes).expect("an age in minutes fits an integer");
    let mut tx = app.owner_pool().await.begin().await.unwrap();
    for statement in statements {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .bind(tenant)
            .bind(minutes)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}
