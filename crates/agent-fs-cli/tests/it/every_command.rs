//! Every API command once in text and once with `--json` (the spec's "Testing" rule).

use crate::harness::Fs;

/// What a command's text form prints on success.
#[derive(Clone, Copy, PartialEq)]
enum TextOut {
    /// A record or more, e.g. `ls` or a write's `<path> (version N)`.
    Records,
    /// Nothing, as Unix `rm` (the `Done` results).
    Empty,
}

/// Mode-dependent arguments: `{m}` becomes `text` or `json`, so a command that changes the
/// tree acts on its own paths in each mode.
const MODE: &str = "{m}";

/// One command of the table: its arguments, its stdin and its text output.
struct Case {
    args: Vec<String>,
    stdin: &'static [u8],
    text: TextOut,
}

fn case(args: &[&str], text: TextOut) -> Case {
    Case {
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        stdin: b"",
        text,
    }
}

fn with_stdin(args: &[&str], stdin: &'static [u8]) -> Case {
    Case {
        stdin,
        ..case(args, TextOut::Records)
    }
}

#[tokio::test]
async fn every_command_runs_in_text_and_json() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/w", "--snapshots", "on"])
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", "/w/a.md"], b"needle one\n")
        .await
        .assert_success();
    let put = fs
        .run_stdin(&["--json", "put", "-", "/w/a.md"], b"needle two\n")
        .await
        .assert_success()
        .json();
    let node_id = put["node_id"].as_str().unwrap().to_owned();
    let versions = fs
        .run(&["--json", "versions", "/w/a.md"])
        .await
        .assert_success()
        .json();
    let oldest = versions["versions"].as_array().unwrap().last().unwrap()["change_id"].to_string();

    use TextOut::{Empty, Records};
    let cases = [
        with_stdin(&["put", "-", "/w/{m}.md"], b"one\n"),
        case(&["ls", "/w"], Records),
        case(&["cat", "/w/a.md"], Records),
        case(&["stat", "/w/a.md"], Records),
        case(&["tree", "/w"], Records),
        case(
            &["edit", "/w/{m}.md", "--old", "one", "--new", "two"],
            Records,
        ),
        case(&["meta", "set", "/w/{m}.md", r#"{"k":1}"#], Records),
        case(&["lookup", "--id", &node_id], Records),
        case(&["grep", "needle", "/w"], Records),
        case(&["glob", "**/*.md", "/w"], Records),
        case(&["log", "-r", "/w"], Records),
        case(&["versions", "/w/a.md"], Records),
        case(&["restore", &oldest, "--to", "/w/restored-{m}.md"], Records),
        case(&["mv", "/w/{m}.md", "/w/{m}-moved.md"], Records),
        case(&["rm", "/w/{m}-moved.md"], Empty),
        with_stdin(&["put", "-", "/rr-{m}/a.md"], b"x"),
        case(&["rm", "-r", "/rr-{m}"], Records),
        case(&["ln", "/w", "/link-{m}"], Records),
        case(&["ln", "-d", "/link-{m}"], Empty),
        case(&["acl", "set", "/w/acl-{m}", "user:bob=rw"], Records),
        case(&["acl", "get", "/w/acl-{m}"], Records),
        case(&["acl", "clear", "/w/acl-{m}"], Empty),
        case(&["acl", "readable"], Records),
        case(&["anchor", "set", "/w/inherit-{m}"], Records),
        case(
            &["anchor", "set", "/w/off-{m}", "--snapshots", "off"],
            Records,
        ),
        case(&["anchor", "rm", "/w/inherit-{m}"], Empty),
        case(&["settings", "set", "snapshot_keep_last=5"], Records),
        case(&["settings", "get"], Records),
    ];
    for case in &cases {
        for mode in ["text", "json"] {
            let mut args: Vec<String> = case
                .args
                .iter()
                .map(|arg| arg.replace(MODE, mode))
                .collect();
            if mode == "json" {
                args.insert(0, "--json".to_owned());
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let ran = fs.run_stdin(&args, case.stdin).await;
            assert_eq!(ran.code, 0, "{args:?}\nstderr: {}", ran.stderr);
            if mode == "json" {
                ran.json();
            } else {
                assert_eq!(
                    ran.stdout.is_empty(),
                    case.text == Empty,
                    "{args:?} printed {:?}",
                    ran.stdout
                );
            }
        }
    }

    let restored = fs
        .run(&["cat", "/w/restored-text.md"])
        .await
        .assert_success();
    assert_eq!(
        restored.stdout, "needle one\n",
        "restore --to wrote the snapshot"
    );
    fs.run(&["anchor", "set", "/w/kept"]).await.assert_success();
    assert_eq!(
        version_count(&fs, "/w/kept/f.md").await,
        2,
        "an anchor without --snapshots inherits /w's \"on\": the old version is kept"
    );
    assert_eq!(
        version_count(&fs, "/w/off-text/f.md").await,
        1,
        "\"off\" keeps only the current version"
    );
}

/// Writes `path` twice and counts its versions.
async fn version_count(fs: &Fs, path: &str) -> usize {
    fs.run_stdin(&["put", "-", path], b"1")
        .await
        .assert_success();
    fs.run_stdin(&["put", "-", path], b"2")
        .await
        .assert_success();
    let versions = fs
        .run(&["--json", "versions", path])
        .await
        .assert_success()
        .json();
    versions["versions"].as_array().unwrap().len()
}

#[tokio::test]
async fn an_if_version_mismatch_is_the_servers_conflict() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/c.md"], b"a")
        .await
        .assert_success();
    let args = [
        "edit",
        "/c.md",
        "--old",
        "a",
        "--new",
        "b",
        "--if-version",
        "999",
    ];
    let ran = fs.run(&args).await;
    assert_eq!(ran.code, 1);
    assert!(
        ran.stderr.starts_with("version_conflict: "),
        "{}",
        ran.stderr
    );
    let json = fs.run(&[&["--json"][..], &args[..]].concat()).await;
    assert_eq!(json.code, 1);
    let error: serde_json::Value = serde_json::from_str(&json.stderr).unwrap();
    assert_eq!(error["code"], "version_conflict");
    assert_eq!(fs.run(&["cat", "/c.md"]).await.assert_success().stdout, "a");
}

#[tokio::test]
async fn put_names_a_local_file_it_cannot_open() {
    let fs = Fs::open().await;
    let ran = fs.run(&["put", "/no/such/local.txt", "/x.md"]).await;
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.contains("/no/such/local.txt"), "{}", ran.stderr);
}
