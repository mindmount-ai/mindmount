use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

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

/// A raw HTTP server for one request: it records the request head, reads the body in either
/// framing (`content-length` bytes or chunks up to the last one), then answers `200` with an
/// entry's JSON. Returns its URL and the head, once the request has been answered.
async fn records_one_request_head() -> (String, tokio::task::JoinHandle<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const HEAD_END: &[u8] = b"\r\n\r\n";
    const LAST_CHUNK: &[u8] = b"0\r\n\r\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut buffer = [0u8; 4096];
        let head_len = loop {
            if let Some(at) = received.windows(HEAD_END.len()).position(|w| w == HEAD_END) {
                break at + HEAD_END.len();
            }
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "the connection closed inside the request head");
            received.extend_from_slice(&buffer[..read]);
        };
        let head = String::from_utf8_lossy(&received[..head_len]).to_lowercase();
        let content_length = head.lines().find_map(|line| {
            line.strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap())
        });
        let body_complete = |body: &[u8]| match content_length {
            Some(length) => body.len() >= length,
            None => body.ends_with(LAST_CHUNK),
        };
        while !body_complete(&received[head_len..]) {
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "the connection closed inside the request body");
            received.extend_from_slice(&buffer[..read]);
        }
        let entry = EntryMeta::implicit_dir(FsPath::parse("/r.txt").unwrap(), true);
        let json = serde_json::to_string(&entry).unwrap();
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{json}",
            json.len()
        );
        socket.write_all(answer.as_bytes()).await.unwrap();
        head
    });
    (url, served)
}

/// A local file has a known length: `put` sends it as `Content-Length`, which also gives the
/// upload its deadline (B-02).
#[tokio::test]
async fn put_of_a_local_file_sends_its_length() {
    let local = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(local.path(), b"hello").unwrap();
    let (url, served) = records_one_request_head().await;
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_mindmount"))
        .env_remove("MINDMOUNT_TOKEN")
        .env_remove("MINDMOUNT_SERVER")
        .env_remove("MINDMOUNT_TENANT")
        .env_remove("MINDMOUNT_TOKEN_FILE")
        .args(["--server", &url, "put"])
        .arg(local.path())
        .arg("/r.txt")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let head = served.await.unwrap();
    assert!(head.contains("\r\ncontent-length: 5\r\n"), "{head}");
}

/// A `/proc` file reports a length of 0 whatever it holds: `put` sends it as stdin is, so
/// its content is stored rather than an empty file.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn put_of_a_proc_file_stores_its_content() {
    let fs = Fs::open().await;
    fs.run(&["put", "/proc/self/status", "/status.txt"])
        .await
        .assert_success();
    let stored = fs
        .run(&["cat", "/status.txt"])
        .await
        .assert_success()
        .stdout;
    assert!(stored.contains("Name:"), "{stored:?}");
}

/// The Dropbox content hash of an empty file: SHA-256 of nothing.
const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// rclone's vector for 4,194,305 bytes of `A`: one byte past the first block.
const TWO_BLOCK_HASH: &str = "8f553da8d00d0bf509d8470e242888be33019c20c0544811f5b2b89e98360b92";
const TWO_BLOCK_BYTES: usize = 4_194_305;

/// Runs the binary with no server: `hash` reads only local files.
async fn run_local(args: &[&std::ffi::OsStr], stdin: &[u8]) -> std::process::Output {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mindmount"))
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin).await.unwrap();
    drop(input);
    child.wait_with_output().await.unwrap()
}

/// `mindmount hash` prints `<hash>  <name>` per file, as `sha256sum` lays it out; `-` is
/// standard input.
#[tokio::test]
async fn hash_prints_sha256sum_layout() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    let two_blocks = dir.path().join("two-blocks");
    std::fs::write(&empty, b"").unwrap();
    std::fs::write(&two_blocks, vec![b'A'; TWO_BLOCK_BYTES]).unwrap();
    let output = run_local(
        &[
            "hash".as_ref(),
            empty.as_os_str(),
            two_blocks.as_os_str(),
            "-".as_ref(),
        ],
        b"",
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "{EMPTY_HASH}  {}\n{TWO_BLOCK_HASH}  {}\n{EMPTY_HASH}  -\n",
            empty.display(),
            two_blocks.display()
        )
    );

    let missing = dir.path().join("missing");
    let output = run_local(&["hash".as_ref(), missing.as_os_str()], b"").await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "a file that cannot be read fails"
    );
}

/// `put` of a local file hashes it first and sends the hash, so the server refuses a body
/// that changed on the way (`422`).
#[tokio::test]
async fn put_sends_the_content_hash_header() {
    let local = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(local.path(), vec![b'A'; TWO_BLOCK_BYTES]).unwrap();
    let (url, served) = records_one_request_head().await;
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_mindmount"))
        .env_remove("MINDMOUNT_TOKEN")
        .env_remove("MINDMOUNT_SERVER")
        .env_remove("MINDMOUNT_TENANT")
        .env_remove("MINDMOUNT_TOKEN_FILE")
        .args(["--server", &url, "put"])
        .arg(local.path())
        .arg("/r.txt")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let head = served.await.unwrap();
    assert!(
        head.contains(&format!(
            "\r\nx-mindmount-content-hash: {TWO_BLOCK_HASH}\r\n"
        )),
        "{head}"
    );

    let (url, served) = records_one_request_head().await;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mindmount"))
        .env_remove("MINDMOUNT_TOKEN")
        .env_remove("MINDMOUNT_SERVER")
        .env_remove("MINDMOUNT_TENANT")
        .env_remove("MINDMOUNT_TOKEN_FILE")
        .args(["--server", &url, "put", "-", "/r.txt"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    assert!(child.wait().await.unwrap().success());
    let head = served.await.unwrap();
    assert!(
        !head.contains("x-mindmount-content-hash"),
        "stdin is not hashed first: {head}"
    );

    let fs = Fs::open().await;
    let put = fs
        .run(&[
            "--json",
            "put",
            &local.path().to_string_lossy(),
            "/file.txt",
        ])
        .await
        .assert_success();
    assert_eq!(
        put.json()["content_hash"],
        TWO_BLOCK_HASH,
        "the server agrees"
    );
}
