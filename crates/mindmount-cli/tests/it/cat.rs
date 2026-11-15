use crate::harness::Fs;

#[tokio::test]
async fn several_paths_print_in_order() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/a.md"], b"one\n")
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/b.md"], b"two\n")
        .await
        .assert_success();
    assert_eq!(
        fs.run(&["cat", "/a.md", "/b.md"])
            .await
            .assert_success()
            .stdout,
        "one\ntwo\n"
    );
    let json = fs
        .run(&["--json", "cat", "/a.md", "/b.md"])
        .await
        .assert_success()
        .json();
    assert_eq!(json[0]["content"], "one\n");
    assert_eq!(json[1]["path"], "/b.md");
    assert_eq!(json[1]["size_bytes"], 4);
    assert!(json[1]["etag"].is_string());
}

#[tokio::test]
async fn a_missing_path_is_reported_and_the_others_still_print() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/a.md"], b"one\n")
        .await
        .assert_success();
    let ran = fs.run(&["cat", "/missing.md", "/a.md"]).await;
    assert_eq!(ran.code, 1);
    assert_eq!(ran.stdout, "one\n");
    assert!(ran.stderr.starts_with("not_found: "), "{}", ran.stderr);
    let json = fs.run(&["--json", "cat", "/missing.md", "/a.md"]).await;
    assert_eq!(json.code, 1);
    assert_eq!(json.json().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn binary_content_is_base64_in_json() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/bin.dat"], &[0xff, 0x00, 0x10])
        .await
        .assert_success();
    let raw = fs.run(&["cat", "/bin.dat"]).await.assert_success();
    assert_eq!(raw.stdout_bytes, [0xff, 0x00, 0x10]);
    let json = fs
        .run(&["--json", "cat", "/bin.dat"])
        .await
        .assert_success()
        .json();
    assert_eq!(json["content_base64"], "/wAQ");
}
