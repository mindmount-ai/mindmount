//! Commands that need no server: `keys`, `migrate --help`.

use std::os::unix::fs::PermissionsExt;
use std::process::Output;

use tokio::process::Command;

async fn agent_fs(args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agent-fs"))
        .args(args)
        .envs(env.iter().copied())
        .output()
        .await
        .expect("run agent-fs")
}

#[tokio::test]
async fn keys_generate_writes_a_private_key_only_its_owner_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().to_str().unwrap();
    let generated = agent_fs(&["keys", "generate", "--out", out], &[]).await;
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
        agent_fs(&["keys", "generate", "--out", out], &[])
            .await
            .status
            .success()
    );
    let original = std::fs::read(dir.path().join("issuer.key")).unwrap();

    let again = agent_fs(&["keys", "generate", "--out", out], &[]).await;
    assert_eq!(again.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&again.stderr).contains("--force"));
    assert_eq!(
        std::fs::read(dir.path().join("issuer.key")).unwrap(),
        original
    );

    let forced = agent_fs(&["keys", "generate", "--out", out, "--force"], &[]).await;
    assert!(forced.status.success(), "{forced:?}");
    assert_ne!(
        std::fs::read(dir.path().join("issuer.key")).unwrap(),
        original
    );
}

#[tokio::test]
async fn migrate_help_hides_the_database_url_from_the_environment() {
    let help = agent_fs(
        &["migrate", "--help"],
        &[(
            "AGENT_FS_MIGRATE_DATABASE_URL",
            "postgres://owner:s3cret-pw@db/agent_fs",
        )],
    )
    .await;
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("AGENT_FS_MIGRATE_DATABASE_URL"), "{text}");
    assert!(!text.contains("s3cret-pw"), "{text}");
}
