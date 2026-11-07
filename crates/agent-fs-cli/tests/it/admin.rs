use agent_fs_testkit::{ADMIN_SCOPES, READ_WRITE_SCOPES};

use crate::harness::Fs;

#[tokio::test]
async fn acl_lock_grant_and_clear_as_seen_by_a_user() {
    let (server, issuer) = Fs::jwt().await;
    let tenant = server.server.tenant.clone();
    let admin = server.as_token(issuer.token(&tenant, "admin", ADMIN_SCOPES, None));
    let bob = server.as_token(issuer.token(&tenant, "bob", READ_WRITE_SCOPES, None));
    admin
        .run_stdin(&["put", "-", "/secret/plan.md"], b"plan")
        .await
        .assert_success();
    assert_eq!(
        bob.run(&["cat", "/secret/plan.md"])
            .await
            .assert_success()
            .stdout,
        "plan"
    );

    admin.run(&["acl", "set", "/secret"]).await.assert_success();
    assert_eq!(bob.run(&["cat", "/secret/plan.md"]).await.code, 1);

    let granted = admin
        .run(&["acl", "set", "/secret", "user:bob=r"])
        .await
        .assert_success();
    assert_eq!(granted.stdout, "carrier\t/secret\texplicit\nuser:bob\tr\n");
    assert_eq!(
        bob.run(&["cat", "/secret/plan.md"])
            .await
            .assert_success()
            .stdout,
        "plan"
    );
    let refused = bob.run_stdin(&["put", "-", "/secret/plan.md"], b"x").await;
    assert_eq!(refused.code, 1);
    assert!(
        refused.stderr.starts_with("forbidden: "),
        "{}",
        refused.stderr
    );

    admin
        .run(&["acl", "clear", "/secret"])
        .await
        .assert_success();
    let inherited = admin
        .run(&["--json", "acl", "get", "/secret/plan.md"])
        .await
        .assert_success()
        .json();
    assert_eq!(inherited["carrier_path"], "/");
    bob.run_stdin(&["put", "-", "/secret/plan.md"], b"bob's")
        .await
        .assert_success();
    assert_eq!(
        bob.run(&["acl", "get", "/secret"]).await.code,
        1,
        "acl get needs fs:admin"
    );
    let forbidden = bob.run(&["--json", "acl", "get", "/secret"]).await;
    assert_eq!(forbidden.code, 1);
    let error: serde_json::Value = serde_json::from_str(&forbidden.stderr)
        .unwrap_or_else(|error| panic!("stderr is not JSON ({error}): {}", forbidden.stderr));
    assert_eq!(error["code"], "forbidden");
    assert_eq!(
        bob.run(&["acl", "readable"]).await.code,
        0,
        "acl readable needs only fs:read"
    );
}

#[tokio::test]
async fn a_bad_acl_entry_is_a_usage_error() {
    let fs = Fs::open().await;
    let ran = fs.run(&["acl", "set", "/x", "user:bob=w"]).await;
    assert_eq!(ran.code, 2);
    assert!(
        ran.stderr.contains("expected <principal>=<access>"),
        "{}",
        ran.stderr
    );
}

#[tokio::test]
async fn ln_creates_and_deletes_a_link() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/target/a.md"], b"x")
        .await
        .assert_success();
    let link = fs
        .run(&["--json", "ln", "/target", "/shortcut"])
        .await
        .assert_success()
        .json();
    assert_eq!(link["link_target"], "/target");
    assert_eq!(
        fs.run(&["cat", "/shortcut/a.md"])
            .await
            .assert_success()
            .stdout,
        "x"
    );
    let removed = fs
        .run(&["--json", "ln", "-d", "/shortcut"])
        .await
        .assert_success()
        .json();
    assert_eq!(removed, serde_json::json!({"unlinked": "/shortcut"}));
    assert_eq!(fs.run(&["ln", "/only-one"]).await.code, 2);
    assert_eq!(fs.run(&["ln", "-d", "/a", "/b"]).await.code, 2);
}

#[tokio::test]
async fn anchor_set_turns_snapshots_on() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"])
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"one")
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"two")
        .await
        .assert_success();
    let versions = fs
        .run(&["--json", "versions", "/n/p.md"])
        .await
        .assert_success()
        .json();
    assert!(!versions["versions"].as_array().unwrap().is_empty());
    let removed = fs
        .run(&["--json", "anchor", "rm", "/n"])
        .await
        .assert_success()
        .json();
    assert_eq!(removed, serde_json::json!({"anchor_removed": "/n"}));
}

#[tokio::test]
async fn settings_set_keeps_the_keys_it_was_not_given() {
    let fs = Fs::open().await;
    fs.run(&[
        "settings",
        "set",
        "snapshot_retention_days=365",
        "snapshot_keep_last=50",
    ])
    .await
    .assert_success();
    fs.run(&["settings", "set", "snapshot_keep_last=10"])
        .await
        .assert_success();
    let settings = fs
        .run(&["--json", "settings", "get"])
        .await
        .assert_success()
        .json();
    assert_eq!(settings["snapshot_retention_days"], 365);
    assert_eq!(settings["snapshot_keep_last"], 10);

    fs.run(&["settings", "set", "snapshot_retention_days=default"])
        .await
        .assert_success();
    let text = fs.run(&["settings", "get"]).await.assert_success().stdout;
    assert!(
        text.contains("snapshot_retention_days\tdefault\n"),
        "{text}"
    );
    assert!(text.contains("snapshot_keep_last\t10\n"), "{text}");
    assert_eq!(fs.run(&["settings", "set", "nope=1"]).await.code, 2);
}
