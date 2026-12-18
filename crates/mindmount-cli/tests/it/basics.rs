//! The commands that existed before `--json`, and the exit codes.

use crate::harness::Fs;

#[tokio::test]
async fn put_ls_cat_mv_rm_keep_their_text_output() {
    let fs = Fs::open().await;
    let put = fs
        .run_stdin(&["put", "-", "/d/a.md"], b"hello")
        .await
        .assert_success();
    assert_eq!(put.stdout, "/d/a.md (version 1)\n");
    let ls = fs.run(&["ls", "/d"]).await.assert_success();
    assert_eq!(ls.stdout, "file\t5\ta.md\n");
    assert_eq!(
        fs.run(&["cat", "/d/a.md"]).await.assert_success().stdout,
        "hello"
    );
    let moved = fs.run(&["mv", "/d/a.md", "/d/b.md"]).await.assert_success();
    assert_eq!(moved.stdout, "moved 1 node(s)\n");
    let removed = fs.run(&["rm", "/d/b.md"]).await.assert_success();
    assert_eq!(removed.stdout, "");
}

#[tokio::test]
async fn every_existing_command_prints_json_with_the_flag() {
    let fs = Fs::open().await;
    let put = fs
        .run_stdin(&["--json", "put", "-", "/j/a.md"], b"needle")
        .await
        .assert_success();
    assert_eq!(put.json()["path"], "/j/a.md");
    assert_eq!(
        fs.run(&["--json", "ls", "/j"])
            .await
            .assert_success()
            .json()["entries"][0]["name"],
        "a.md"
    );
    let grep = fs
        .run(&["--json", "grep", "needle", "/j"])
        .await
        .assert_success()
        .json();
    assert!(
        grep.as_array()
            .unwrap()
            .iter()
            .any(|line| line["type"] == "match")
    );
    let glob = fs
        .run(&["--json", "glob", "*.md", "/j"])
        .await
        .assert_success()
        .json();
    assert_eq!(glob["paths"][0], "/j/a.md");
    let log = fs
        .run(&["--json", "history", "-r", "/j"])
        .await
        .assert_success()
        .json();
    assert_eq!(log["changes"][0]["op"], "create");
    let moved = fs
        .run(&["--json", "mv", "/j/a.md", "/j/b.md"])
        .await
        .assert_success()
        .json();
    assert_eq!(moved["moved"], 1);
    let removed = fs
        .run(&["--json", "rm", "/j/b.md"])
        .await
        .assert_success()
        .json();
    assert_eq!(removed, serde_json::json!({"deleted": "/j/b.md"}));
}

#[tokio::test]
async fn a_request_error_exits_1_with_the_server_code() {
    let fs = Fs::open().await;
    let text = fs.run(&["rm", "/missing.md"]).await;
    assert_eq!(text.code, 1);
    assert!(text.stderr.starts_with("not_found: "), "{}", text.stderr);
    let json = fs.run(&["--json", "rm", "/missing.md"]).await;
    assert_eq!(json.code, 1);
    let error: serde_json::Value = serde_json::from_str(json.stderr.trim()).unwrap();
    assert_eq!(error["code"], "not_found");
}

#[tokio::test]
async fn a_usage_error_exits_2_with_clap_text_even_with_json() {
    let fs = Fs::open().await;
    let ran = fs.run(&["--json", "ls", "relative"]).await;
    assert_eq!(ran.code, 2);
    assert!(serde_json::from_str::<serde_json::Value>(&ran.stderr).is_err());
}

/// `mindmount ls / | head -1`: the reader closing stdout early is not a failure, as with Unix
/// tools. `cat` of two paths stops at the first write instead of reporting each path.
#[tokio::test]
async fn a_closed_stdout_ends_the_command_quietly() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/d/a.md"], b"hello")
        .await
        .assert_success();
    let commands: [&[&str]; 3] = [
        &["ls", "/d"],
        &["cat", "/d/a.md", "/d/a.md"],
        &["--json", "cat", "/d/a.md"],
    ];
    for args in commands {
        let ran = fs.run_with_stdout_closed(args).await;
        assert_eq!((ran.code, ran.stderr.as_str()), (0, ""), "{args:?}");
    }
}

/// A path that already failed keeps the exit code at 1 when a later path meets a closed stdout:
/// ending quietly there would hide the failure.
#[tokio::test]
async fn a_closed_stdout_after_a_failed_path_still_exits_1() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/d/a.md"], b"hello")
        .await
        .assert_success();
    let ran = fs
        .run_with_stdout_closed(&["cat", "/d/missing.md", "/d/a.md"])
        .await;
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.starts_with("not_found: "), "{}", ran.stderr);
}

/// A token in a file stays out of argv and shell history (B-22).
#[tokio::test]
async fn a_token_file_authenticates() {
    use std::io::Write;

    let fs = Fs::signed().await;
    let token = fs
        .server
        .issuer()
        .token(&fs.server.tenant, "ann", "fs:read fs:write", None);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(token.as_bytes()).unwrap();
    let path = file.path().to_str().unwrap();

    fs.run_stdin(&["--token-file", path, "put", "-", "/t.txt"], b"x")
        .await
        .assert_success();
    let ls = fs
        .run(&["--token-file", path, "ls", "/"])
        .await
        .assert_success();
    assert!(ls.stdout.contains("t.txt"), "{}", ls.stdout);
}

#[tokio::test]
async fn token_and_token_file_conflict() {
    let fs = Fs::open().await;
    let ran = fs
        .run(&["--token", "x", "--token-file", "/nope", "ls", "/"])
        .await;
    assert_eq!(ran.code, 2, "{}", ran.stderr);
    assert!(ran.stderr.contains("--token-file"), "{}", ran.stderr);
}

#[test]
fn version_names_the_build_version_and_the_commit() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mindmount"))
        .arg("--version")
        .output()
        .expect("run mindmount --version");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("utf-8");
    // The build script's version, never the `0.0.0` placeholder in Cargo.toml: a release's
    // version, a `git describe` of this checkout, or `0.0.0-dev`.
    let version = env!("MINDMOUNT_BUILD_VERSION");
    assert_ne!(version, env!("CARGO_PKG_VERSION"));
    assert!(!version.starts_with('v'), "{version}");
    assert_eq!(
        stdout,
        format!(
            "mindmount {version} (commit {})\n",
            env!("MINDMOUNT_BUILD_COMMIT")
        )
    );
}
