use crate::common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Harness, no_retry_config, p};
use mindmount_client::{Auth, Client, ClientError};
use mindmount_mount::remote::{Remote, RequestKind};
use mindmount_testkit::TestServer;

#[tokio::test]
async fn counts_requests_and_records_health() {
    let server = TestServer::spawn().await;
    server.client().put(&p("/a.txt"), "hi", None).await.unwrap();
    let remote = Remote::new(server.client(), 8);

    remote.stat(&p("/a.txt")).await.unwrap();
    assert!(matches!(
        remote.stat(&p("/missing")).await,
        Err(ClientError::Api { status: 404, .. })
    ));
    remote.list_page(&p("/"), None).await.unwrap();

    let counts = remote.counts();
    assert_eq!(
        (
            counts[RequestKind::Stat],
            counts[RequestKind::List],
            counts.total()
        ),
        (2, 1, 3)
    );
    assert!(
        remote.health().is_reachable(),
        "a 404 still proves the server is reachable"
    );
}

#[tokio::test]
async fn an_unreachable_server_is_reported_and_fails_fast() {
    // Nothing listens on this port: connection refused.
    let client =
        Client::with_config("http://127.0.0.1:9", Auth::open("t"), no_retry_config()).unwrap();
    let remote = Remote::new(client, 8);
    let started = Instant::now();
    let refused = remote.stat(&p("/a")).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        matches!(refused, Err(ClientError::Http(_))),
        "a refused connection: {refused:?}"
    );
    assert!(remote.health().is_known_down());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn releases_its_permit_after_every_request() {
    /// Ten local stats finish well within this; a request that kept its permit blocks the
    /// others past it.
    const ALL_REQUESTS_FINISH: Duration = Duration::from_secs(5);
    // One permit, ten concurrent requests (some failing): they only all finish if each request,
    // successful or not, gives its permit back.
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
    let all_finish = async {
        for task in tasks {
            task.await.unwrap();
        }
    };
    tokio::time::timeout(ALL_REQUESTS_FINISH, all_finish)
        .await
        .expect("a request kept its permit");
    assert_eq!(remote.counts()[RequestKind::Stat], 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_mount_never_has_more_than_max_in_flight_requests_outstanding() {
    const MAX_IN_FLIGHT: usize = 2;
    const LOOKUPS: usize = 5;
    let h = Harness::with_config(|c| c.max_in_flight = MAX_IN_FLIGHT).await;
    // One lookup per folder: each is the first miss there, so each sends a stat (a second miss
    // in one folder would list it instead).
    let mut folders = Vec::new();
    for i in 0..LOOKUPS {
        h.put(&format!("/d{i}/kept"), "x").await;
    }
    for i in 0..LOOKUPS {
        folders.push(h.ino(&format!("/d{i}")).await);
    }
    // Held requests keep their permit, like requests to a slow server.
    let hold = h.core.hold_requests(RequestKind::Stat);
    let before = h.counts();
    let lookups: Vec<_> = folders
        .into_iter()
        .map(|folder| {
            let core = h.core.clone();
            tokio::spawn(async move { core.lookup(folder, "missing").await })
        })
        .collect();
    hold.entered().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        h.counts().since(&before)[RequestKind::Stat],
        MAX_IN_FLIGHT as u64,
        "the other lookups wait for a permit"
    );
    hold.release();
    for lookup in lookups {
        lookup.await.unwrap().unwrap();
    }
    assert_eq!(h.counts().since(&before)[RequestKind::Stat], LOOKUPS as u64);
}
