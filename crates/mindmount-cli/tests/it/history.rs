use crate::harness::{Fs, Ran};

/// A server with `/w` keeping history, as the admin of open mode.
async fn versioned() -> Fs {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/w", "--history", "on"])
        .await
        .assert_success();
    fs
}

async fn put(fs: &Fs, path: &str, bytes: &[u8]) {
    fs.run_stdin(&["put", "-", path], bytes)
        .await
        .assert_success();
}

/// The change ids of a file's versions, oldest first.
async fn change_ids(fs: &Fs, path: &str) -> Vec<String> {
    let json = fs
        .run(&["--json", "history", path])
        .await
        .assert_success()
        .json();
    let mut ids: Vec<String> = json["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| version["change_id"].to_string())
        .collect();
    ids.reverse();
    ids
}

/// `/w/a.md` as "one", then "two": two versions.
async fn a_file_with_two_versions(fs: &Fs) -> Vec<String> {
    put(fs, "/w/a.md", b"one\n").await;
    fs.run(&["edit", "/w/a.md", "--old", "one", "--new", "two"])
        .await
        .assert_success();
    let ids = change_ids(fs, "/w/a.md").await;
    assert_eq!(ids.len(), 2, "{ids:?}");
    ids
}

#[tokio::test]
async fn history_of_a_file_lists_versions() {
    let fs = versioned().await;
    let ids = a_file_with_two_versions(&fs).await;
    let text = fs
        .run(&["history", "/w/a.md"])
        .await
        .assert_success()
        .stdout;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with(&format!("{}\t", ids[1])), "{text}");
    assert!(lines[1].starts_with(&format!("{}\t", ids[0])), "{text}");
    assert!(lines[1].ends_with("\t/w/a.md"), "{text}");
    let limited = fs
        .run(&["--json", "history", "-n", "1", "/w/a.md"])
        .await
        .assert_success();
    assert_eq!(limited.json()["versions"].as_array().unwrap().len(), 1);
    assert!(limited.json()["next_cursor"].is_number());
    let noticed = fs
        .run(&["history", "-n", "1", "/w/a.md"])
        .await
        .assert_success();
    assert!(noticed.stderr.contains("-n"), "{}", noticed.stderr);
}

#[tokio::test]
async fn history_of_a_file_without_versions_says_so_on_stderr() {
    let fs = Fs::open().await;
    put(&fs, "/plain.md", b"never versioned\n").await;
    let ran = fs.run(&["history", "/plain.md"]).await.assert_success();
    assert_eq!(ran.stdout, "");
    assert_eq!(ran.stderr.trim_end(), "no versions for /plain.md");
    let json = fs
        .run(&["--json", "history", "/plain.md"])
        .await
        .assert_success();
    assert_eq!(json.json()["versions"], serde_json::json!([]));
}

#[tokio::test]
async fn history_of_a_folder_lists_changes() {
    let fs = versioned().await;
    a_file_with_two_versions(&fs).await;
    for (args, expected) in [
        (&["history", "/w"][..], &["policy"][..]),
        (&["history", "-r", "/w"], &["edit", "create", "policy"]),
    ] {
        let ran = fs.run(args).await.assert_success();
        let ops: Vec<&str> = ran
            .stdout
            .lines()
            .map(|line| line.split('\t').nth(2).unwrap())
            .collect();
        assert_eq!(ops, expected, "{args:?}: {}", ran.stdout);
    }
}

#[tokio::test]
async fn show_prints_a_file_and_lists_a_folder_at_a_moment() {
    let fs = versioned().await;
    let ids = a_file_with_two_versions(&fs).await;
    assert_eq!(
        fs.run(&["show", "/w/a.md", "--at", &ids[0]])
            .await
            .assert_success()
            .stdout,
        "one\n"
    );
    assert_eq!(
        fs.run(&["show", "/w/a.md", "--at", &ids[1]])
            .await
            .assert_success()
            .stdout,
        "two\n"
    );
    // The anchor itself has no folder row; it is listed all the same.
    assert_eq!(
        fs.run(&["show", "/w", "--at", &ids[0]])
            .await
            .assert_success()
            .stdout,
        "file\t4\ta.md\n"
    );
    put(&fs, "/w/d/n.md", b"nine\n").await;
    let created = change_ids(&fs, "/w/d/n.md").await;
    put(&fs, "/w/d/later.md", b"x").await;
    let listing = fs
        .run(&["show", "/w/d", "--at", &created[0]])
        .await
        .assert_success()
        .stdout;
    assert_eq!(listing, "file\t5\tn.md\n");
    let json = fs
        .run(&["--json", "show", "/w/d", "--at", &created[0]])
        .await
        .assert_success()
        .json();
    assert_eq!(json["entries"][0]["path"], "/w/d/n.md");
    let json = fs
        .run(&["--json", "show", "/w/a.md", "--at", &ids[0]])
        .await
        .assert_success()
        .json();
    assert_eq!(json["content"], "one\n");
    let bad = fs.run(&["show", "/w/a.md", "--at", "yesterday"]).await;
    assert_eq!(bad.code, 2, "{}", bad.stderr);
}

#[tokio::test]
async fn diff_exits_0_when_same_1_when_different_2_on_error() {
    let fs = versioned().await;
    let ids = a_file_with_two_versions(&fs).await;
    let same = fs
        .run(&["diff", "/w/a.md", "--at", &ids[1], "--to", &ids[1]])
        .await;
    assert_eq!(
        (same.code, same.stdout.as_str()),
        (0, ""),
        "{}",
        same.stderr
    );
    let live_same = fs.run(&["diff", "/w/a.md", "--at", &ids[1]]).await;
    assert_eq!(live_same.code, 0, "{}", live_same.stderr);

    let differ = fs.run(&["diff", "/w/a.md", "--at", &ids[0]]).await;
    assert_eq!(differ.code, 1, "{}", differ.stderr);
    let expected = format!(
        "--- a/w/a.md@{}\n+++ b/w/a.md@now\n@@ -1 +1 @@\n-one\n+two\n",
        ids[0]
    );
    assert_eq!(differ.stdout, expected, "{}", differ.stderr);
    let between = fs
        .run(&["diff", "/w/a.md", "--at", &ids[0], "--to", &ids[1]])
        .await;
    assert_eq!(between.code, 1);
    assert!(
        between.stdout.contains(&format!("+++ b/w/a.md@{}", ids[1])),
        "{}",
        between.stdout
    );

    let missing = fs.run(&["diff", "/w/missing.md", "--at", &ids[0]]).await;
    assert_eq!(missing.code, 2, "{}", missing.stderr);
    assert!(missing.stderr.contains("not_found"), "{}", missing.stderr);
    // Only `diff` has the three-way exit code.
    assert_eq!(fs.run(&["cat", "/w/missing.md"]).await.code, 1);
}

#[tokio::test]
async fn diff_of_binary_files_says_binary_files_differ() {
    let fs = versioned().await;
    put(&fs, "/w/b.bin", b"a\0b").await;
    put(&fs, "/w/b.bin", b"c\0d").await;
    let ids = change_ids(&fs, "/w/b.bin").await;
    let ran = fs.run(&["diff", "/w/b.bin", "--at", &ids[0]]).await;
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert!(
        ran.stdout.starts_with("binary files differ"),
        "{}",
        ran.stdout
    );
    let same = fs
        .run(&["diff", "/w/b.bin", "--at", &ids[0], "--to", &ids[0]])
        .await;
    assert_eq!(same.code, 0, "{}", same.stderr);
}

#[tokio::test]
async fn restore_prints_written_returned_and_deleted() {
    let fs = versioned().await;
    let ids = a_file_with_two_versions(&fs).await;

    // The file itself is written in place; no overwrite needed.
    let in_place = fs
        .run(&["restore", "/w/a.md", "--at", &ids[0]])
        .await
        .assert_success();
    assert_eq!(in_place.stdout, "written\t/w/a.md\n");
    assert_eq!(
        fs.run(&["cat", "/w/a.md"]).await.assert_success().stdout,
        "one\n"
    );

    // Another file now holds the path: taken, unless --overwrite.
    fs.run(&["rm", "/w/a.md"]).await.assert_success();
    put(&fs, "/w/a.md", b"new\n").await;
    let taken = fs.run(&["restore", "/w/a.md", "--at", &ids[0]]).await;
    assert_eq!(taken.code, 1);
    assert!(taken.stderr.contains("already_exists"), "{}", taken.stderr);
    let written = fs
        .run(&["restore", "/w/a.md", "--at", &ids[0], "--overwrite"])
        .await
        .assert_success();
    assert_eq!(written.stdout, "written\t/w/a.md\n");
    assert_eq!(
        fs.run(&["cat", "/w/a.md"]).await.assert_success().stdout,
        "one\n"
    );

    put(&fs, "/w/later.md", b"x").await;
    let folder = fs
        .run(&["restore", "/w", "--at", &ids[1]])
        .await
        .assert_success();
    assert!(
        folder.stdout.contains("deleted\t/w/later.md\n"),
        "{}",
        folder.stdout
    );

    fs.run(&["rm", "/w/a.md"]).await.assert_success();
    let returned = fs
        .run(&["--json", "restore", "/w/a.md", "--at", &ids[0]])
        .await
        .assert_success()
        .json();
    assert_eq!(returned["returned"][0], "/w/a.md");

    let both = fs
        .run(&[
            "restore",
            "/w/a.md",
            "--at",
            &ids[0],
            "--if-match",
            "\"x\"",
            "--if-unchanged-since",
            "1",
        ])
        .await;
    assert_eq!(both.code, 2, "{}", both.stderr);
}

#[tokio::test]
async fn anchor_set_history_and_ls() {
    let fs = Fs::open().await;
    let bare = fs.run(&["anchor", "set", "/w"]).await;
    assert_eq!(bare.code, 2, "{}", bare.stderr);
    assert!(bare.stderr.contains("--history"), "{}", bare.stderr);

    fs.run(&[
        "anchor",
        "set",
        "/w",
        "--history",
        "on",
        "--window-days",
        "7",
    ])
    .await
    .assert_success();
    fs.run(&["anchor", "set", "/w/sub", "--history", "off"])
        .await
        .assert_success();
    fs.run(&["anchor", "set", "/w/inh", "--history", "inherit"])
        .await
        .assert_success();
    let ls = fs.run(&["anchor", "ls", "/w"]).await.assert_success();
    let rows: Vec<Vec<&str>> = ls
        .stdout
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    assert_eq!(rows.len(), 3, "{}", ls.stdout);
    assert_eq!(rows[0][..3], ["/w", "on", "7"], "{}", ls.stdout);
    assert_eq!(rows[1][..3], ["/w/inh", "inherit", "-"], "{}", ls.stdout);
    assert_eq!(rows[2][..3], ["/w/sub", "off", "-"], "{}", ls.stdout);
    let json = fs
        .run(&["--json", "anchor", "ls", "/w"])
        .await
        .assert_success()
        .json();
    assert_eq!(json["anchors"][0]["history"], "on");
    assert_eq!(json["anchors"][0]["window_days"], 7);
}

fn refused_without_a_terminal(ran: &Ran) {
    assert_eq!(ran.code, 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("--yes"), "{}", ran.stderr);
}

#[tokio::test]
async fn anchor_purge_asks_and_refuses_without_a_terminal_unless_yes() {
    let fs = versioned().await;
    a_file_with_two_versions(&fs).await;

    let refused = fs.run(&["anchor", "purge", "/w"]).await;
    refused_without_a_terminal(&refused);
    assert!(refused.stderr.contains("1 version"), "{}", refused.stderr);
    assert_eq!(change_ids(&fs, "/w/a.md").await.len(), 2);

    let purged = fs
        .run(&["--json", "anchor", "purge", "/w", "--yes"])
        .await
        .assert_success()
        .json();
    assert_eq!(purged["versions"], 1);
    assert_eq!(change_ids(&fs, "/w/a.md").await.len(), 1);
    let text = fs
        .run(&["anchor", "purge", "/w", "--yes", "--before", "1"])
        .await
        .assert_success();
    assert_eq!(text.stdout, "purged 0 versions, 0 bytes\n");
}

#[tokio::test]
async fn the_removed_commands_are_gone() {
    let fs = Fs::open().await;
    for args in [
        &["log", "/w"][..],
        &["versions", "/w/a.md"],
        &["cat", "--at", "1", "/w/a.md"],
        &["anchor", "set", "/w", "--snapshots"],
        &["anchor", "set", "/w", "--history", "on", "--snapshots"],
    ] {
        let ran = fs.run(args).await;
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.stderr);
        assert!(ran.stderr.starts_with("error:"), "{args:?}: {}", ran.stderr);
    }
}
