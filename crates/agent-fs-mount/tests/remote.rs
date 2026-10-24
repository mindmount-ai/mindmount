use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_fs_client::{Auth, Client, ClientConfig, RetryPolicy};
use agent_fs_mount::remote::Remote;
use agent_fs_proto::path::FsPath;
use agent_fs_testkit::TestServer;

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

#[tokio::test]
async fn counts_requests_and_records_health() {
    let server = TestServer::spawn().await;
    server.client().put(&p("/a.txt"), "hi", None).await.unwrap();
    let remote = Remote::new(server.client(), 8);

    remote.stat(&p("/a.txt")).await.unwrap();
    assert!(remote.stat(&p("/missing")).await.is_err());
    remote.list_page(&p("/"), None).await.unwrap();

    let counts = remote.counts();
    assert_eq!((counts.stat, counts.list, counts.total()), (2, 1, 3));
    assert!(
        remote.health().reachable,
        "a 404 still proves the server is reachable"
    );
}

#[tokio::test]
async fn an_unreachable_server_is_reported_and_fails_fast() {
    // Nothing listens on this port: connection refused.
    let config = ClientConfig {
        request_timeout: Duration::from_secs(2),
        connect_timeout: Duration::from_secs(1),
        stall_timeout: Duration::from_secs(2),
        min_upload_bytes_per_sec: 1 << 20,
        retry: RetryPolicy {
            attempts: 1,
            delays: vec![],
        },
    };
    let client = Client::with_config(
        "http://127.0.0.1:9",
        Auth::Open {
            tenant: "t".into(),
            principal: None,
            groups: vec![],
            scope: None,
        },
        config,
    );
    let remote = Remote::new(client, 8);
    let started = Instant::now();
    assert!(remote.stat(&p("/a")).await.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!remote.health().reachable);
}

#[tokio::test]
async fn releases_its_permit_after_every_request() {
    // One permit, ten concurrent requests (some failing): they only all finish if each request,
    // successful or not, gives its permit back. The in-flight cap itself is tested with
    // `Remote::hold` (Task 7).
    let server = TestServer::spawn().await;
    server.client().put(&p("/a.txt"), "hi", None).await.unwrap();
    let remote = Arc::new(Remote::new(server.client(), 1));
    let tasks: Vec<_> = (0..10)
        .map(|i| {
            let remote = remote.clone();
            tokio::spawn(async move {
                let path = if i % 2 == 0 {
                    p("/a.txt")
                } else {
                    p("/missing")
                };
                remote.stat(&path).await.is_ok()
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(remote.counts().stat, 10);
}
