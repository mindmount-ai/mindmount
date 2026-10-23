#![allow(dead_code)]

use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{GenericImage, ImageExt};

pub const BUCKET: &str = "agent-fs-test";
const APP_ROLE_PASSWORD: &str = "test";

pub struct TestEnv {
    pub admin_db_url: String,
    pub app_db_url: String,
    pub s3_endpoint: String,
    pub bucket: String,
}

static ENV: OnceLock<TestEnv> = OnceLock::new();
static CONTAINER_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}

/// testcontainers 0.27 has no reaper, and the containers live in a task that never ends, so
/// nothing drops them. Remove them when the test process exits normally.
extern "C" fn remove_containers() {
    let ids = CONTAINER_IDS
        .lock()
        .map(|ids| ids.clone())
        .unwrap_or_default();
    let _ = Command::new("docker")
        .args(["rm", "--force", "--volumes"])
        .args(&ids)
        .output();
}

/// Containers live on a dedicated thread with its own runtime, so every `#[tokio::test]`
/// runtime can share them safely. They are removed by `remove_containers` on exit.
pub fn env() -> &'static TestEnv {
    ENV.get_or_init(|| {
        // SAFETY: called once, before any test spawns S3 clients that read these variables.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
            std::env::set_var("AWS_REGION", "us-east-1");
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let postgres = Postgres::default().with_tag("16-alpine").start().await.expect("postgres");
                let s3 = GenericImage::new("adobe/s3mock", "4.7.0")
                    .with_exposed_port(9090.tcp())
                    .with_wait_for(WaitFor::Nothing)
                    .with_env_var("initialBuckets", BUCKET)
                    .start()
                    .await
                    .expect("s3mock");
                CONTAINER_IDS
                    .lock()
                    .unwrap()
                    .extend([postgres.id().to_owned(), s3.id().to_owned()]);
                // SAFETY: `remove_containers` is a plain `extern "C" fn` with no captured state.
                unsafe { atexit(remove_containers) };
                let pg_port = postgres.get_host_port_ipv4(5432).await.expect("pg port");
                let s3_port = s3.get_host_port_ipv4(9090).await.expect("s3 port");
                let s3_endpoint = format!("http://127.0.0.1:{s3_port}");
                wait_for_http(&s3_endpoint).await;

                let admin_db_url = format!("postgres://postgres:postgres@127.0.0.1:{pg_port}/postgres");
                let admin = PgPool::connect(&admin_db_url).await.expect("admin pool");
                agent_fs_server::db::MIGRATOR.run(&admin).await.expect("migrations");
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "CREATE ROLE agent_fs_test LOGIN PASSWORD '{APP_ROLE_PASSWORD}' IN ROLE agent_fs_app"
                )))
                .execute(&admin)
                .await
                .expect("app role");
                admin.close().await;

                sender
                    .send(TestEnv {
                        app_db_url: format!(
                            "postgres://agent_fs_test:{APP_ROLE_PASSWORD}@127.0.0.1:{pg_port}/postgres"
                        ),
                        admin_db_url,
                        s3_endpoint,
                        bucket: BUCKET.to_owned(),
                    })
                    .expect("send env");
                let _keep_alive = (postgres, s3);
                std::future::pending::<()>().await;
            });
        });
        receiver.recv_timeout(Duration::from_secs(180)).expect("test environment did not start")
    })
}

async fn wait_for_http(url: &str) {
    let client = reqwest::Client::new();
    for _ in 0..120 {
        if client.get(url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{url} did not become ready");
}

pub async fn app_pool() -> PgPool {
    PgPool::connect(&env().app_db_url).await.expect("app pool")
}
