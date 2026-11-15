use crate::common;

use common::TestApp;
use sqlx::{Connection, PgConnection};

const TERMINATE_WAIT_MS: i64 = 5_000;

/// The pool does not ping a connection before handing it out: a connection whose backend was
/// killed while idle fails the opening statement, which is sent once more on a fresh
/// connection. With one connection in the pool, the retry has to open a new one.
#[tokio::test]
async fn a_connection_lost_while_idle_is_replaced_once() {
    let app = TestApp::spawn_with(|config| config.limits.database.db_max_connections = 1).await;
    app.root().seed_text("/a.md", "x").await;

    let pool = app.state.db.pool();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await
        .unwrap();
    // The connection goes back to the pool in a background task; ending its backend before
    // that would let the pool find it dead on return and drop it, hiding what is tested.
    common::wait_until("the connection is back in the pool", async || {
        (pool.num_idle() == 1).then_some(())
    })
    .await;

    let mut owner = PgConnection::connect(&common::env().admin_db_url)
        .await
        .unwrap();
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, $2)")
        .bind(pid)
        .bind(TERMINATE_WAIT_MS)
        .fetch_one(&mut owner)
        .await
        .unwrap();
    assert!(ended, "backend {pid} did not exit");

    assert_eq!(app.root().stat("/a.md").await.status(), 200);
}
