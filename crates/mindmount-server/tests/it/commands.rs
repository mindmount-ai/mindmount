//! `mindmount-server`'s commands that need no API server: `keys`, `migrate`, `chunks`.

use crate::chunks::check::{delete_object, node_id, put_stray_object};
use crate::chunks::storage::{CHUNK, manifest_of, pattern, put_bytes};
use crate::common::TestApp;

use std::os::unix::fs::PermissionsExt;
use std::process::Output;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

/// How long a command may run before the test fails.
const COMMAND_LIMIT: Duration = Duration::from_secs(60);

/// Runs `mindmount-server`; the process is killed if the test stops waiting for it.
async fn mindmount_server(args: &[&str], env: &[(&str, &str)]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_mindmount-server"))
        .args(args)
        .envs(env.iter().copied())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(COMMAND_LIMIT, output)
        .await
        .unwrap_or_else(|_| panic!("mindmount-server {args:?} did not finish"))
        .expect("run mindmount-server")
}

#[tokio::test]
async fn keys_generate_writes_a_private_key_only_its_owner_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().to_str().unwrap();
    let generated = mindmount_server(&["keys", "generate", "--out", out], &[]).await;
    assert!(generated.status.success(), "{generated:?}");
    let mode = std::fs::metadata(dir.path().join("issuer.key"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn keys_generate_refuses_to_replace_keys_without_force() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().to_str().unwrap();
    assert!(
        mindmount_server(&["keys", "generate", "--out", out], &[])
            .await
            .status
            .success()
    );
    let original = std::fs::read(dir.path().join("issuer.key")).unwrap();

    let again = mindmount_server(&["keys", "generate", "--out", out], &[]).await;
    assert_eq!(again.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&again.stderr).contains("--force"));
    assert_eq!(
        std::fs::read(dir.path().join("issuer.key")).unwrap(),
        original
    );

    let forced = mindmount_server(&["keys", "generate", "--out", out, "--force"], &[]).await;
    assert!(forced.status.success(), "{forced:?}");
    assert_ne!(
        std::fs::read(dir.path().join("issuer.key")).unwrap(),
        original
    );
}

#[tokio::test]
async fn migrate_help_hides_the_database_url_from_the_environment() {
    let help = mindmount_server(
        &["migrate", "--help"],
        &[(
            "MINDMOUNT_MIGRATE_DATABASE_URL",
            "postgres://owner:s3cret-pw@db/mindmount",
        )],
    )
    .await;
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("MINDMOUNT_MIGRATE_DATABASE_URL"), "{text}");
    assert!(!text.contains("s3cret-pw"), "{text}");
}

/// `chunks check --tenant` for the app's tenant, with the app's database (the app role) and
/// object storage. The AWS credentials come from the test process's environment. Debug logs
/// are on (sqlx logs every statement): they must not reach stdout, which holds the result.
async fn chunks_check(app: &TestApp) -> Output {
    let tenant = app.tenant_id().await.to_string();
    let config = &app.state.config;
    let blobs = &config.blobs;
    let endpoint = blobs
        .endpoint_str()
        .expect("the test store has an endpoint");
    mindmount_server(
        &["chunks", "check", "--tenant", &tenant],
        &[
            ("MINDMOUNT_DATABASE_URL", &config.database_url),
            ("MINDMOUNT_AUTH_MODE", "none"),
            ("MINDMOUNT_BLOBS__BACKEND", "s3"),
            ("MINDMOUNT_BLOBS__BUCKET", &blobs.bucket),
            ("MINDMOUNT_BLOBS__REGION", &blobs.region),
            ("MINDMOUNT_BLOBS__ENDPOINT", endpoint),
            ("MINDMOUNT_BLOBS__FORCE_PATH_STYLE", "true"),
            ("MINDMOUNT_BLOBS__PREFIX", &blobs.prefix),
            ("RUST_LOG", "debug"),
        ],
    )
    .await
}

fn json_lines(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{line}: {error}")))
        .collect()
}

#[tokio::test]
async fn chunks_check_prints_json_lines_and_exits_1_on_a_finding() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;
    let (ids, _) = manifest_of(&app, "/a.bin").await;
    let gone = ids[0];
    delete_object(&app, gone).await;
    let stray = put_stray_object(&app).await;
    let node = node_id(&app, "/a.bin").await;

    let output = chunks_check(&app).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let tenant = app.tenant_id().await.to_string();
    assert_eq!(
        json_lines(&output),
        vec![
            json!({"tenant": tenant, "kind": "orphan", "chunk": stray, "holder": null}),
            json!({"tenant": tenant, "kind": "missing", "chunk": gone, "holder": {"node": node}}),
            json!({"tenants": 1, "listed": 2, "orphans": 1, "missing": 1, "queued": 0}),
        ]
    );
}

#[tokio::test]
async fn chunks_check_exits_0_when_clean() {
    let app = TestApp::spawn().await;
    put_bytes(&app, "/a.bin", pattern(CHUNK + 1)).await;

    let output = chunks_check(&app).await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!output.stderr.is_empty(), "the debug logs go to stderr");
    assert_eq!(
        json_lines(&output),
        vec![json!({"tenants": 1, "listed": 2, "orphans": 0, "missing": 0, "queued": 0})]
    );
}

#[tokio::test]
async fn chunks_check_exits_2_on_an_error() {
    let output = mindmount_server(
        &["chunks", "check"],
        &[
            (
                "MINDMOUNT_DATABASE_URL",
                "postgres://nobody@127.0.0.1:1/none",
            ),
            ("MINDMOUNT_AUTH_MODE", "none"),
            ("MINDMOUNT_BLOBS__BACKEND", "s3"),
            ("MINDMOUNT_BLOBS__BUCKET", "none"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Error"),
        "{output:?}"
    );
}
