//! `mindmount-server`'s commands that need no API server: `keys`, `migrate`.

use std::os::unix::fs::PermissionsExt;
use std::process::Output;

use tokio::process::Command;

async fn mindmount_server(args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mindmount-server"))
        .args(args)
        .envs(env.iter().copied())
        .output()
        .await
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

/// Its own prefix, so the rule does not touch the other tests' objects.
const LIFECYCLE_PREFIX: &str = "server-lifecycle-test";

/// The aws client the lifecycle rule goes through reaches S3 (s3mock), reads the rules and
/// writes them; the second run reads back the rule the first one wrote.
#[tokio::test]
async fn migrate_installs_the_s3_lifecycle_rule() {
    // Starts the containers and puts the test S3 credentials in this process's environment,
    // which the child process inherits.
    let env = mindmount_testkit::env();
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("server.toml");
    std::fs::write(
        &config,
        format!(
            "database_url = \"{database}\"\n\
             [auth]\nmode = \"none\"\n\
             [blobs]\nbackend = \"s3\"\nbucket = \"{bucket}\"\nendpoint = \"{endpoint}\"\n\
             force_path_style = true\nprefix = \"{LIFECYCLE_PREFIX}\"\n",
            database = env.app_db_url,
            bucket = env.bucket,
            endpoint = env.s3_endpoint,
        ),
    )
    .unwrap();
    let args = [
        "migrate",
        "--database-url",
        env.admin_db_url.as_str(),
        "--s3-lifecycle",
        "--config",
        config.to_str().unwrap(),
    ];
    let installed = format!(
        "lifecycle rule installed on s3://{}/{LIFECYCLE_PREFIX}/",
        env.bucket
    );

    for run in ["first", "second"] {
        let output = mindmount_server(&args, &[]).await;
        assert!(output.status.success(), "{run} run: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&installed), "{run} run: {stdout}");
    }
}
