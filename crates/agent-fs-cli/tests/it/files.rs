use crate::harness::Fs;

#[tokio::test]
async fn stat_and_meta_set() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/a.md"], b"x")
        .await
        .assert_success();
    let set = fs
        .run(&["meta", "set", "/a.md", r#"{"owner":"bob"}"#])
        .await
        .assert_success();
    assert!(set.stdout.starts_with("/a.md (version"), "{}", set.stdout);
    let text = fs.run(&["stat", "/a.md"]).await.assert_success().stdout;
    assert!(text.contains("metadata\t{\"owner\":\"bob\"}"), "{text}");
    let json = fs
        .run(&["--json", "stat", "/a.md"])
        .await
        .assert_success()
        .json();
    assert_eq!(json["metadata"]["owner"], "bob");
    assert_eq!(fs.run(&["meta", "set", "/a.md", "not json"]).await.code, 2);
}

#[tokio::test]
async fn tree_text_and_json() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/t/a.md"], b"a")
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/t/sub/b.md"], b"b")
        .await
        .assert_success();
    assert_eq!(
        fs.run(&["tree", "/t"]).await.assert_success().stdout,
        "a.md\nsub/\n  b.md\n"
    );
    let json = fs
        .run(&["--json", "tree", "-L", "1", "/t"])
        .await
        .assert_success()
        .json();
    assert_eq!(json["entries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn rm_r_deletes_a_folder_in_one_request() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/d/a.md"], b"a")
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/d/e/b.md"], b"b")
        .await
        .assert_success();
    assert_eq!(
        fs.run(&["rm", "/d"]).await.code,
        1,
        "plain rm refuses a folder"
    );
    assert_eq!(
        fs.run(&["rm", "-r", "/d"]).await.assert_success().stdout,
        "deleted 2 file(s)\n"
    );
    assert_eq!(fs.run(&["ls", "/"]).await.assert_success().stdout, "");
}

#[tokio::test]
async fn edit_replaces_text() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/e.md"], b"a a")
        .await
        .assert_success();
    fs.run(&["edit", "/e.md", "--old", "a", "--new", "b", "--all"])
        .await
        .assert_success();
    assert_eq!(
        fs.run(&["cat", "/e.md"]).await.assert_success().stdout,
        "b b"
    );
}

#[tokio::test]
async fn lookup_by_id() {
    let fs = Fs::open().await;
    let put = fs
        .run_stdin(&["--json", "put", "-", "/l.md"], b"x")
        .await
        .assert_success()
        .json();
    let id = put["node_id"].as_str().unwrap().to_owned();
    let found = fs
        .run(&["lookup", "--id", &id])
        .await
        .assert_success()
        .stdout;
    assert_eq!(found, "file\t1\t/l.md\n");
    assert_eq!(
        fs.run(&["lookup"]).await.code,
        2,
        "--id or --key is required"
    );
}

#[tokio::test]
async fn versions_and_restore() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"])
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"first")
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"second")
        .await
        .assert_success();
    let versions = fs
        .run(&["--json", "versions", "/n/p.md"])
        .await
        .assert_success()
        .json();
    let all = versions["versions"].as_array().unwrap();
    let oldest = all.last().unwrap()["change_id"].to_string();
    assert_eq!(
        fs.run(&["versions", "/n/p.md"])
            .await
            .assert_success()
            .stdout
            .lines()
            .count(),
        all.len()
    );
    fs.run(&["restore", &oldest]).await.assert_success();
    assert_eq!(
        fs.run(&["cat", "/n/p.md"]).await.assert_success().stdout,
        "first"
    );
}

#[tokio::test]
async fn versions_with_more_print_a_notice() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"])
        .await
        .assert_success();
    for body in [b"first".as_slice(), b"second"] {
        fs.run_stdin(&["put", "-", "/n/p.md"], body)
            .await
            .assert_success();
    }
    let listed = fs
        .run(&["versions", "/n/p.md", "-n", "1"])
        .await
        .assert_success();
    assert_eq!(listed.stdout.lines().count(), 1);
    assert!(
        listed.stderr.contains("more versions exist"),
        "{}",
        listed.stderr
    );
}
