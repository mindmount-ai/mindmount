use crate::common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body as AxumBody;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::IntoResponse;
use bytes::Bytes;
use common::{ADMIN_SCOPES, READ_WRITE_SCOPES, TestApp, p};

use crate::history::invariant;
use mindmount_client::{
    Auth, BatchRequest, ChangesFilter, Client, ClientConfig, ClientError, FeedConnection, Fetched,
    RetryPolicy, SETTINGS_UPDATE_ATTEMPTS, Uuid, VersionsTarget, WriteCondition, WriteOptions,
};
use mindmount_proto::api::{
    AclEntry, BatchDelete, BatchItem, BatchPut, CreateLinkRequest, EditRequest, GlobRequest,
    GrepLine, GrepOutput, GrepRequest, HistorySetting, LookupRequest, MoveRequest, PrincipalType,
    PurgeRequest, ReadBatchRequest, RestoreRequest, SetAclRequest, SetMetadataRequest,
};
use mindmount_proto::content_hash::ContentHasher;
use mindmount_proto::delta::{DELTA_MAGIC, END, put_copy_command, put_literal_header};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::feed::{MountMessage, ServerMessage, close_code};
use mindmount_proto::ids::{ETag, Version};
use mindmount_proto::limits::DEFAULT_INLINE_MAX_BYTES;
use mindmount_proto::types::NodeKind;
use mindmount_proto::wire::NOT_STARTED_HEADER;
use mindmount_proto::wire::{At, TreeQuery};

fn client(app: &TestApp) -> Client {
    app.server.client()
}

/// Every deadline ends a call to a server that never answers; `edit` and `batch` use the
/// queued deadline.
#[tokio::test]
async fn metadata_and_stall_calls_time_out_on_a_silent_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = vec![];
        loop {
            held.push(listener.accept().await.unwrap());
        }
    });
    let config = ClientConfig {
        request_timeout: Duration::from_millis(200),
        stall_timeout: Duration::from_millis(200),
        search_timeout: Duration::from_millis(200),
        queued_timeout: Duration::from_millis(200),
        retry: RetryPolicy {
            attempts: 1,
            delays: vec![],
        },
        ..Default::default()
    };
    let fs =
        Client::with_config(format!("http://{addr}"), Auth::Bearer("t".into()), config).unwrap();
    let started = std::time::Instant::now();

    let edit = fs
        .edit(&EditRequest {
            path: p("/a.md"),
            old: "a".into(),
            new: "b".into(),
            replace_all: false,
            if_version: None,
        })
        .await;
    let glob = fs
        .glob(&GlobRequest {
            path: p("/"),
            pattern: "*".into(),
            limit: None,
        })
        .await;
    let changes = fs
        .changes(&p("/"), true, None, &ChangesFilter::default())
        .await;
    let batch = fs
        .batch(BatchRequest {
            items: vec![delete_item("/a.md", None)],
            bodies: vec![],
        })
        .await;
    let grep = fs
        .grep(&GrepRequest {
            path: p("/"),
            pattern: "x".into(),
            fixed: true,
            case_insensitive: false,
            include_glob: None,
            output: GrepOutput::Files,
            context_lines: 0,
            limit: None,
        })
        .await;

    assert!(matches!(edit, Err(ClientError::Timeout)), "{edit:?}");
    assert!(matches!(glob, Err(ClientError::Timeout)), "{glob:?}");
    assert!(matches!(changes, Err(ClientError::Timeout)), "{changes:?}");
    assert!(matches!(batch, Err(ClientError::Timeout)), "{batch:?}");
    assert!(matches!(grep, Err(ClientError::Timeout)), "{grep:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn round_trips_every_file_operation() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let created = fs
        .put(&p("/docs/a.md"), "hello world", Some("text/markdown"))
        .await
        .unwrap();
    assert_eq!(created.version, Some(Version::new(1)));
    assert_eq!(
        fs.read(&p("/docs/a.md")).await.unwrap().as_ref(),
        b"hello world"
    );
    assert_eq!(
        fs.stat(&p("/docs/a.md")).await.unwrap().size_bytes,
        Some(11)
    );
    assert_eq!(
        fs.list(&p("/docs"), None, None)
            .await
            .unwrap()
            .entries
            .len(),
        1
    );

    let edit = EditRequest {
        path: p("/docs/a.md"),
        old: "world".into(),
        new: "agents".into(),
        replace_all: false,
        if_version: None,
    };
    assert_eq!(fs.edit(&edit).await.unwrap().version, Some(Version::new(2)));
    fs.move_path(&p("/docs/a.md"), &p("/docs/b.md"), false)
        .await
        .unwrap();

    let globbed = fs
        .glob(&GlobRequest {
            path: p("/docs"),
            pattern: "*.md".into(),
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(globbed.paths, vec![p("/docs/b.md")]);
    let grep = GrepRequest {
        path: p("/docs"),
        pattern: "agents".into(),
        fixed: true,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Files,
        context_lines: 0,
        limit: None,
    };
    let lines = fs.grep(&grep).await.unwrap();
    assert!(matches!(&lines[0], GrepLine::File { path, .. } if *path == p("/docs/b.md")));
    assert!(
        fs.changes(&p("/docs"), true, None, &ChangesFilter::default())
            .await
            .unwrap()
            .changes
            .len()
            >= 3
    );

    fs.delete(&p("/docs/b.md")).await.unwrap();
    let missing = fs.read(&p("/docs/b.md")).await.unwrap_err();
    assert_eq!(missing.code(), Some(ErrorCode::NotFound));
}

/// The history calls against a real server: the version list by path and by node id, the
/// reads at a moment (`get_file_at`, `stat_at`, `list_at`, `list_all_at`), restore, the
/// anchors listing and purge, each change followed by the content invariant.
/// The client's methods for the routes beyond files, history and search.
#[tokio::test]
async fn round_trips_the_tree_lookup_acl_metadata_link_and_folder_operations() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    assert!(fs.readable_ids().await.unwrap().all);

    fs.put(&p("/t/a.md"), "a", None).await.unwrap();
    let written = fs.put(&p("/t/sub/b.md"), "b", None).await.unwrap();
    let tree = fs
        .tree(&TreeQuery {
            path: p("/t"),
            depth: None,
            per_dir: None,
            limit: None,
        })
        .await
        .unwrap();
    let walked: Vec<(&str, u32)> = tree
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.depth))
        .collect();
    assert_eq!(walked, [("/t/a.md", 1), ("/t/sub", 1), ("/t/sub/b.md", 2)]);
    assert!(tree.is_complete());

    let found = fs
        .lookup(&LookupRequest {
            node_ids: Some(vec![written.node_id.unwrap()]),
            external_keys: None,
        })
        .await
        .unwrap();
    assert_eq!(found.entries.len(), 1);
    assert_eq!(found.entries[0].path, p("/t/sub/b.md"));
    assert_eq!(found.entries[0].kind, NodeKind::File);

    fs.set_metadata(&SetMetadataRequest {
        path: p("/t/a.md"),
        metadata: serde_json::json!({"owner": "bob"}),
        if_version: None,
    })
    .await
    .unwrap();
    let meta = fs.stat(&p("/t/a.md")).await.unwrap().metadata.unwrap();
    assert_eq!(meta["owner"], "bob");

    let inherited = fs.acl(&p("/t/a.md")).await.unwrap();
    assert_eq!(inherited.carrier_path, p("/"));
    assert!(!inherited.explicit);
    assert_eq!(inherited.entries[0].principal_type, PrincipalType::Tenant);
    let set = fs
        .set_acl(&SetAclRequest {
            path: p("/t"),
            entries: vec![AclEntry {
                principal_type: PrincipalType::User,
                principal_id: "bob".into(),
                can_read: true,
                can_write: false,
            }],
        })
        .await
        .unwrap();
    assert!(set.explicit);
    assert_eq!(set.carrier_path, p("/t"));
    let bob = app.client_as("bob", &[]);
    assert_eq!(bob.read(&p("/t/a.md")).await.unwrap(), "a");
    let refused = bob.put(&p("/t/a.md"), "y", None).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden), "{refused:?}");
    fs.clear_acl(&p("/t")).await.unwrap();
    assert_eq!(fs.acl(&p("/t/a.md")).await.unwrap().carrier_path, p("/"));

    let anchor = fs.put_anchor(&p("/kept"), None, None).await.unwrap();
    assert!(!anchor.implicit);
    let link = fs
        .create_link(&CreateLinkRequest {
            path: p("/shortcut"),
            target: p("/t"),
            traverse: false,
        })
        .await
        .unwrap();
    assert_eq!(link.link_target, Some(p("/t")));
    assert_eq!(fs.read(&p("/shortcut/a.md")).await.unwrap(), "a");
    fs.delete_link(&p("/shortcut")).await.unwrap();
    fs.delete_anchor(&p("/kept")).await.unwrap();

    let deleted = fs.delete_folder(&p("/t")).await.unwrap();
    assert_eq!(deleted.deleted, 2);
    assert!(fs.list_all(&p("/")).await.unwrap().is_empty());
}

#[tokio::test]
async fn round_trips_every_history_operation() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    fs.put_anchor(&p("/docs"), Some(HistorySetting::On), Some(30))
        .await
        .unwrap();
    invariant::check(&app, None).await;
    let created = fs.put(&p("/docs/a.md"), "one", None).await.unwrap();
    fs.put(&p("/docs/a.md"), "two!", None).await.unwrap();
    invariant::check(&app, None).await;

    let by_path = fs
        .versions(&VersionsTarget::Path(p("/docs/a.md")), None, None)
        .await
        .unwrap();
    assert_eq!(by_path.versions.len(), 2, "the create and the save");
    let first = At::Change(by_path.versions[1].change_id);
    assert_eq!(
        fs.get_file_at(&p("/docs/a.md"), first)
            .await
            .unwrap()
            .as_ref(),
        b"one"
    );
    let entry = fs.stat_at(&p("/docs/a.md"), first).await.unwrap();
    assert_eq!(entry.size_bytes, Some(3));
    assert_eq!(entry.change_id, Some(by_path.versions[1].change_id));
    let page = fs.list_at(&p("/docs"), first, None, None).await.unwrap();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.next_cursor, None);
    let all = fs.list_all_at(&p("/docs"), first).await.unwrap();
    assert_eq!(all, page.entries);

    let restored = fs
        .restore(&RestoreRequest {
            path: p("/docs/a.md"),
            at: first,
            to: Some(p("/docs/b.md")),
            overwrite: false,
            if_match: None,
            if_unchanged_since: None,
        })
        .await
        .unwrap();
    assert_eq!(restored.written, [p("/docs/b.md")]);
    invariant::check(&app, None).await;
    assert_eq!(fs.read(&p("/docs/b.md")).await.unwrap().as_ref(), b"one");

    fs.delete(&p("/docs/a.md")).await.unwrap();
    invariant::check(&app, None).await;
    let node_id = created.node_id.expect("a file has a node id");
    let by_node = fs
        .versions(&VersionsTarget::Node(node_id), None, None)
        .await
        .unwrap();
    assert_eq!(by_node.node_id, node_id);
    assert_eq!(
        by_node.versions.len(),
        3,
        "a deleted file keeps its versions"
    );

    let anchors = fs.anchors(&p("/"), None, None).await.unwrap();
    assert!(
        anchors
            .anchors
            .iter()
            .any(|anchor| anchor.path == p("/docs")),
        "{anchors:?}"
    );
    let dry_run = PurgeRequest {
        path: p("/docs"),
        before: None,
        dry_run: true,
    };
    let would = fs.purge(&dry_run).await.unwrap();
    assert!(would.versions > 0, "{would:?}");
    invariant::check(&app, None).await;
    let purged = fs
        .purge(&PurgeRequest {
            dry_run: false,
            ..dry_run
        })
        .await
        .unwrap();
    assert_eq!(purged, would);
    invariant::check(&app, None).await;
}

#[tokio::test]
async fn paths_with_reserved_characters_are_encoded_once() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let awkward = p("/notes/50% off #1 ?.md");
    fs.put(&awkward, "x", None).await.unwrap();
    assert_eq!(fs.read(&awkward).await.unwrap().as_ref(), b"x");
    assert_eq!(fs.stat(&awkward).await.unwrap().path, awkward);
    assert_eq!(
        fs.list(&p("/notes"), None, None).await.unwrap().entries[0].path,
        awkward
    );
}

#[tokio::test]
async fn list_all_follows_the_cursor_to_the_last_page() {
    let app = TestApp::spawn_with(|config| config.limits.listing.list_max = 2).await;
    let fs = client(&app);
    for i in 0..5 {
        fs.put(&p(&format!("/many/f{i}.md")), "x", None)
            .await
            .unwrap();
    }
    let first_page = fs.list(&p("/many"), None, None).await.unwrap();
    assert_eq!(first_page.entries.len(), 2);
    assert!(first_page.next_cursor.is_some());
    let names: Vec<String> = fs
        .list_all(&p("/many"))
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["f0.md", "f1.md", "f2.md", "f3.md", "f4.md"]);
}

#[tokio::test]
async fn api_errors_carry_the_server_error_body() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    match fs.stat(&p("/nope")).await.unwrap_err() {
        ClientError::Api {
            status,
            error: Some(body),
            ..
        } => {
            assert_eq!(status, 404);
            assert_eq!(body.code, ErrorCode::NotFound);
            assert!(!body.request_id.is_empty());
        }
        other => panic!("unexpected error {other:?}"),
    }
}

/// A newer server's new error code must not cost an older client the message (B-18).
#[tokio::test]
async fn an_error_with_an_unknown_code_keeps_its_message() {
    let (url, _) = stub(|_, _| {
        (
            StatusCode::CONFLICT,
            r#"{"code":"brand_new_code","message":"the newer reason","request_id":"r1"}"#.into(),
        )
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(1)).unwrap();
    let error = fs.stat(&p("/a")).await.unwrap_err();
    assert_eq!(error.status(), Some(409));
    assert_eq!(error.code(), None);
    assert!(error.to_string().contains("the newer reason"), "{error}");
    match error {
        ClientError::Api {
            unrecognized: Some(unrecognized),
            ..
        } => {
            assert_eq!(unrecognized.code, "brand_new_code");
            assert_eq!(unrecognized.request_id.as_deref(), Some("r1"));
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[tokio::test]
async fn an_unknown_code_without_a_request_id_keeps_its_message() {
    let (url, _) = stub(|_, _| {
        (
            StatusCode::CONFLICT,
            r#"{"code":"brand_new_code","message":"m"}"#.into(),
        )
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(1)).unwrap();
    let error = fs.stat(&p("/a")).await.unwrap_err();
    assert!(error.to_string().ends_with(": m"), "{error}");
    assert!(matches!(
        error,
        ClientError::Api { unrecognized: Some(ref u), .. } if u.request_id.is_none()
    ));
}

#[tokio::test]
async fn an_error_body_that_is_not_json_has_no_message() {
    let (url, _) = stub(|_, _| (StatusCode::BAD_GATEWAY, "<html>".into())).await;
    let fs = Client::with_config(url, open_auth(), fast_config(1)).unwrap();
    let error = fs.stat(&p("/a")).await.unwrap_err();
    assert!(error.to_string().contains("(no error body)"), "{error}");
}

type Responder = Arc<dyn Fn(usize, &HeaderMap) -> (StatusCode, String) + Send + Sync>;

/// Serves `app` on a local port and returns its URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A local server that records each request's `authorization` header and answers the
/// n-th request (0-based) with `respond(n, headers)`. Returns its URL and the recorded headers.
async fn stub(
    respond: impl Fn(usize, &HeaderMap) -> (StatusCode, String) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let respond: Responder = Arc::new(respond);
    let recorded = seen.clone();
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let respond = respond.clone();
        let recorded = recorded.clone();
        async move {
            let auth = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let index = {
                let mut seen = recorded.lock().unwrap();
                seen.push(auth);
                seen.len() - 1
            };
            respond(index, &headers)
        }
    });
    let url = serve(app).await;
    (url, seen)
}

fn open_auth() -> Auth {
    Auth::open("t")
}

fn fast_config(attempts: u32) -> ClientConfig {
    ClientConfig {
        retry: RetryPolicy {
            attempts,
            delays: vec![Duration::from_millis(1)],
        },
        ..ClientConfig::default()
    }
}

fn unavailable() -> (StatusCode, String) {
    (StatusCode::SERVICE_UNAVAILABLE, String::new())
}

#[tokio::test]
async fn reads_retry_transient_failures() {
    let (url, seen) = stub(|n, _| {
        if n < 2 {
            unavailable()
        } else {
            (StatusCode::OK, "ok".into())
        }
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"ok");
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn reads_give_up_after_the_attempt_limit() {
    let (url, seen) = stub(|_, _| unavailable()).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    let error = fs.read(&p("/a")).await.unwrap_err();
    assert_eq!(error.status(), Some(503));
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn client_errors_are_not_retried() {
    let (url, seen) = stub(|_, _| (StatusCode::NOT_FOUND, String::new())).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    assert_eq!(fs.read(&p("/a")).await.unwrap_err().status(), Some(404));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn unconditional_writes_are_not_retried() {
    let (url, seen) = stub(|_, _| unavailable()).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    assert_eq!(
        fs.put(&p("/a"), "x", None).await.unwrap_err().status(),
        Some(503)
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_slow_metadata_call_times_out() {
    let app = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        "late"
    });
    let url = serve(app).await;
    let config = ClientConfig {
        request_timeout: Duration::from_millis(100),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let started = std::time::Instant::now();
    let error = fs.stat(&p("/a")).await.unwrap_err();
    assert!(matches!(error, ClientError::Timeout), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn a_search_outlives_the_metadata_deadline() {
    let app = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        axum::Json(serde_json::json!({"paths": [], "complete": true, "truncated_reason": null}))
    });
    let url = serve(app).await;
    let config = ClientConfig {
        request_timeout: Duration::from_millis(100),
        search_timeout: Duration::from_secs(2),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let glob = fs
        .glob(&GlobRequest {
            path: p("/"),
            pattern: "*".into(),
            limit: None,
        })
        .await;
    assert!(glob.is_ok(), "{glob:?}");
}

fn small_edit() -> EditRequest {
    EditRequest {
        path: p("/a.md"),
        old: "a".into(),
        new: "b".into(),
        replace_all: false,
        if_version: None,
    }
}

fn entry_meta_json() -> serde_json::Value {
    serde_json::to_value(mindmount_proto::types::EntryMeta::implicit_dir(
        p("/a"),
        true,
    ))
    .unwrap()
}

/// A 503 `unavailable` answer, with `headers` on it.
fn unavailable_with(headers: &[(&'static str, &'static str)]) -> axum::response::Response {
    let body = axum::Json(serde_json::json!({
        "code": "unavailable",
        "message": "too many requests are buffering a body; retry",
        "request_id": "r",
    }));
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, body).into_response();
    for (name, value) in headers {
        response
            .headers_mut()
            .insert(*name, axum::http::HeaderValue::from_static(value));
    }
    response
}

/// Serves `respond(n)` for the n-th request (0-based); returns its URL and the request count.
async fn counting(
    respond: impl Fn(usize) -> axum::response::Response + Clone + Send + Sync + 'static,
) -> (String, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let app = Router::new().fallback(move || {
        let index = counter.fetch_add(1, Ordering::SeqCst);
        let respond = respond.clone();
        async move { respond(index) }
    });
    (serve(app).await, count)
}

/// A 503 that says the request did not start is sent again, even for an edit (sent once
/// otherwise); a plain 503 is not.
#[tokio::test]
async fn a_not_started_edit_is_sent_again() {
    let (url, count) = counting(|n| {
        if n < 2 {
            unavailable_with(&[(NOT_STARTED_HEADER, "true")])
        } else {
            axum::Json(entry_meta_json()).into_response()
        }
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    let edited = fs.edit(&small_edit()).await;
    assert!(edited.is_ok(), "{edited:?}");
    assert_eq!(count.load(Ordering::SeqCst), 3);

    let (url, count) = counting(|_| unavailable_with(&[])).await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    let error = fs.edit(&small_edit()).await.unwrap_err();
    assert_eq!(error.status(), Some(503));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// An edit may wait on the server for a buffered-body slot and an upload slot.
#[tokio::test]
async fn edit_may_wait_longer_than_a_metadata_call() {
    let app = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        axum::Json(entry_meta_json())
    });
    let url = serve(app).await;
    let config = ClientConfig {
        request_timeout: Duration::from_millis(100),
        queued_timeout: Duration::from_secs(1),
        // `stat` is retried: with more attempts its timeout would be sent again.
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let edited = fs.edit(&small_edit()).await;
    assert!(edited.is_ok(), "{edited:?}");
    let error = fs.stat(&p("/a.md")).await.unwrap_err();
    assert!(matches!(error, ClientError::Timeout), "{error:?}");
}

/// A not-started retry waits at least the server's `Retry-After`.
#[tokio::test]
async fn a_not_started_retry_waits_for_retry_after() {
    let (url, _) = counting(|n| {
        if n == 0 {
            unavailable_with(&[(NOT_STARTED_HEADER, "true"), ("retry-after", "1")])
        } else {
            axum::Json(entry_meta_json()).into_response()
        }
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(2)).unwrap();
    let started = std::time::Instant::now();
    let edited = fs.edit(&small_edit()).await;
    assert!(edited.is_ok(), "{edited:?}");
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
}

/// Every other retry keeps its backoff and ignores `Retry-After`, so the mount's retry timing
/// stays as documented.
#[tokio::test]
async fn a_plain_retry_ignores_retry_after() {
    let (url, _) = counting(|n| {
        if n == 0 {
            unavailable_with(&[("retry-after", "1")])
        } else {
            "ok".into_response()
        }
    })
    .await;
    let fs = Client::with_config(url, open_auth(), fast_config(2)).unwrap();
    let started = std::time::Instant::now();
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"ok");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
}

/// An edit that times out may have been applied, so it is not sent again (only an explicit
/// not-started 503 is).
#[tokio::test]
async fn an_edit_that_times_out_is_not_sent_again() {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let app = Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            axum::Json(entry_meta_json())
        }
    });
    let config = ClientConfig {
        queued_timeout: Duration::from_millis(200),
        ..fast_config(3)
    };
    let fs = Client::with_config(serve(app).await, open_auth(), config).unwrap();
    let error = fs.edit(&small_edit()).await.unwrap_err();
    assert!(matches!(error, ClientError::Timeout), "{error:?}");
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// A raw HTTP server that reads each request and closes the connection without answering.
/// Returns its URL and the number of connections served.
async fn closes_without_answering() -> (String, Arc<AtomicUsize>) {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut request = vec![0u8; 64 * 1024];
            let _ = socket.read(&mut request).await;
        }
    });
    (url, served)
}

/// An edit whose connection is closed before the answer may have been applied, so it is not
/// sent again.
#[tokio::test]
async fn an_edit_whose_connection_is_closed_is_not_sent_again() {
    let (url, served) = closes_without_answering().await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    let error = fs.edit(&small_edit()).await.unwrap_err();
    assert!(matches!(error, ClientError::Http(_)), "{error:?}");
    assert_eq!(served.load(Ordering::SeqCst), 1);
}

/// A token file path in the temp dir. The file is removed on drop, also when the test fails.
struct TokenFile(std::path::PathBuf);

impl TokenFile {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("mindmount-token-{}", uuid::Uuid::new_v4())))
    }
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn at_second(seconds_after_epoch: u64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + Duration::from_secs(seconds_after_epoch)
}

/// Writes `content` and sets the modification time explicitly, so a change is visible
/// whatever the clock granularity.
fn write_with_mtime(file: &std::path::Path, content: &str, modified: std::time::SystemTime) {
    std::fs::write(file, content).unwrap();
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

#[tokio::test]
async fn a_changed_token_file_is_read_again() {
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let token_file = TokenFile::new();
    let file = token_file.0.clone();
    let valid = issuer.token(&app.tenant, "agent", ADMIN_SCOPES, None);
    std::fs::write(&file, &valid).unwrap();
    let fs = Client::new(app.base_url.clone(), Auth::TokenFile(file.clone())).unwrap();
    fs.stat(&p("/")).await.unwrap();

    write_with_mtime(&file, "not-a-token", at_second(1));
    assert_eq!(fs.stat(&p("/")).await.unwrap_err().status(), Some(401));

    write_with_mtime(&file, &format!("{valid}\n"), at_second(2));
    fs.stat(&p("/")).await.unwrap();
}

#[tokio::test]
async fn a_401_reads_the_token_file_again_and_retries_once() {
    let (url, seen) =
        stub(
            |_, headers| match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                Some("Bearer new") => (StatusCode::OK, "ok".into()),
                _ => (StatusCode::UNAUTHORIZED, String::new()),
            },
        )
        .await;
    let token_file = TokenFile::new();
    let file = token_file.0.clone();
    std::fs::write(&file, "old").unwrap();
    let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    let fs = Client::with_config(url, Auth::TokenFile(file.clone()), fast_config(1)).unwrap();

    assert_eq!(fs.read(&p("/a")).await.unwrap_err().status(), Some(401));
    assert_eq!(*seen.lock().unwrap(), ["Bearer old", "Bearer old"]);

    // Same modification time: only the 401 can make the client read the file again.
    write_with_mtime(&file, "new", modified);
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"ok");
    assert_eq!(
        *seen.lock().unwrap(),
        ["Bearer old", "Bearer old", "Bearer old", "Bearer new"]
    );
}

/// How a broken connection fails after sending the response headers.
#[derive(Debug, Clone, Copy)]
enum Break {
    /// Close the connection: the body never arrives.
    Cut,
    /// Send nothing more: the body stalls.
    Stall,
}

/// A raw HTTP server. Each connection gets the headers of a `status` (such as `200 OK`) with a
/// 5-byte body; the first `broken` connections then break as `how` says, later ones send
/// `hello`. Returns the URL and the number of connections served.
async fn breaks_after_headers(
    broken: usize,
    how: Break,
    status: &'static str,
) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut request = vec![0u8; 64 * 1024];
                let _ = socket.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/octet-stream\r\n\
                     content-length: 5\r\nconnection: close\r\n\r\n"
                );
                let _ = socket.write_all(head.as_bytes()).await;
                if index < broken {
                    if let Break::Stall = how {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    return;
                }
                let _ = socket.write_all(b"hello").await;
            });
        }
    });
    (url, served)
}

#[tokio::test]
async fn a_body_cut_off_after_the_headers_is_retried() {
    let (url, served) = breaks_after_headers(2, Break::Cut, "200 OK").await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"hello");
    assert_eq!(served.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_body_that_stalls_after_the_headers_is_retried() {
    let (url, served) = breaks_after_headers(1, Break::Stall, "200 OK").await;
    let config = ClientConfig {
        stall_timeout: Duration::from_millis(200),
        ..fast_config(2)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    assert_eq!(fs.read(&p("/a")).await.unwrap().as_ref(), b"hello");
    assert_eq!(served.load(Ordering::SeqCst), 2);
}

/// A streamed read is the caller's to consume, so it is not retried; a chunk that does not
/// come within the stall timeout fails it instead of waiting forever (B-01).
#[tokio::test]
async fn a_streamed_read_that_stalls_after_the_headers_times_out() {
    let (url, _) = breaks_after_headers(1, Break::Stall, "200 OK").await;
    let config = ClientConfig {
        stall_timeout: Duration::from_millis(200),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let mut download = fs.read_response(&p("/a")).await.unwrap();
    let chunk = tokio::time::timeout(Duration::from_secs(2), download.chunk())
        .await
        .expect("the stall timeout ends the read");
    assert!(matches!(chunk, Err(ClientError::Timeout)), "{chunk:?}");
}

/// An error response whose body stalls is reported after the stall timeout.
#[tokio::test]
async fn an_error_body_that_stalls_is_given_up_after_the_stall_timeout() {
    let (url, _) = breaks_after_headers(1, Break::Stall, "500 Internal Server Error").await;
    let config = ClientConfig {
        stall_timeout: Duration::from_millis(200),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), fs.read_response(&p("/a")))
        .await
        .expect("the stall timeout ends the error body");
    assert_eq!(result.unwrap_err().status(), Some(500));
}

/// The stall timeout bounds each chunk, not the whole body: a body whose bytes come slower
/// than one stall timeout in total, but each well within it, is read to the end.
#[tokio::test]
async fn a_slow_but_live_download_is_not_cut() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const CHUNK_PAUSE: Duration = Duration::from_millis(120);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = vec![0u8; 64 * 1024];
        let _ = socket.read(&mut request).await;
        let head = "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\n\
                    content-length: 3\r\nconnection: close\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        for byte in [b"a", b"b", b"c"] {
            tokio::time::sleep(CHUNK_PAUSE).await;
            let _ = socket.write_all(byte).await;
            let _ = socket.flush().await;
        }
    });
    let config = ClientConfig {
        stall_timeout: Duration::from_millis(200),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let download = fs.read_response(&p("/a")).await.unwrap();
    assert_eq!(download.bytes().await.unwrap().as_ref(), b"abc");
}

#[tokio::test]
async fn an_unconditional_write_is_not_retried_after_a_cut_body() {
    let (url, served) = breaks_after_headers(1, Break::Cut, "200 OK").await;
    let fs = Client::with_config(url, open_auth(), fast_config(3)).unwrap();
    let error = fs.put(&p("/a"), "x", None).await.unwrap_err();
    assert!(matches!(error, ClientError::Http(_)), "{error:?}");
    assert_eq!(served.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_upload_may_take_longer_than_the_stall_timeout_to_be_answered() {
    let app = Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        axum::Json(mindmount_proto::types::EntryMeta::implicit_dir(
            p("/a"),
            true,
        ))
    });
    let url = serve(app).await;
    let config = ClientConfig {
        stall_timeout: Duration::from_millis(200),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let started = std::time::Instant::now();
    fs.put(&p("/a"), "x", None).await.unwrap();
    assert!(started.elapsed() > Duration::from_millis(500));
}

/// A raw HTTP server that reads a request's head and its chunked body up to the last chunk,
/// then answers nothing for 5 s. Returns its URL.
async fn answers_nothing_after_the_body() -> String {
    use tokio::io::AsyncReadExt;
    const LAST_CHUNK: &[u8] = b"0\r\n\r\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut received = Vec::new();
        let mut buffer = [0u8; 4096];
        while !received.ends_with(LAST_CHUNK) {
            match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => received.extend_from_slice(&buffer[..read]),
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    url
}

/// An upload of unknown length (stdin) has no total deadline, but once its body has ended
/// the answer must come within `queued_timeout` (B-02).
#[tokio::test]
async fn an_upload_of_unknown_length_times_out_when_no_answer_follows_its_end() {
    let url = answers_nothing_after_the_body().await;
    let config = ClientConfig {
        queued_timeout: Duration::from_millis(200),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let body = reqwest::Body::wrap_stream(futures::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"hello"),
    )]));
    let put = tokio::time::timeout(Duration::from_secs(2), fs.put(&p("/a"), body, None))
        .await
        .expect("the answer deadline after the body ends");
    assert!(matches!(put, Err(ClientError::Timeout)), "{put:?}");
}

/// After its body ends, an upload of unknown length may wait for its answer longer than
/// `request_timeout`: the server may hold it until an upload slot frees.
#[tokio::test]
async fn an_upload_of_unknown_length_may_wait_for_an_upload_slot() {
    let app = Router::new().fallback(|_body: axum::body::Bytes| async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        axum::Json(entry_meta_json())
    });
    let config = ClientConfig {
        request_timeout: Duration::from_millis(100),
        queued_timeout: Duration::from_secs(2),
        ..fast_config(1)
    };
    let fs = Client::with_config(serve(app).await, open_auth(), config).unwrap();
    let body = reqwest::Body::wrap_stream(futures::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"hello"),
    )]));
    let put = fs.put(&p("/a"), body, None).await;
    assert!(put.is_ok(), "{put:?}");
}

/// The answer deadline of an upload of unknown length starts when its body ends: a body that
/// pauses for longer than `request_timeout` (a slow pipe into `put -`) is sent to its end.
#[tokio::test]
async fn a_slow_stream_upload_is_not_cut_before_its_end() {
    use futures::StreamExt;
    let app = Router::new().fallback(|body: axum::body::Bytes| async move {
        if body.as_ref() != b"hello" {
            return StatusCode::BAD_REQUEST.into_response();
        }
        axum::Json(mindmount_proto::types::EntryMeta::implicit_dir(
            p("/a"),
            true,
        ))
        .into_response()
    });
    let url = serve(app).await;
    let config = ClientConfig {
        request_timeout: Duration::from_millis(200),
        ..fast_config(1)
    };
    let fs = Client::with_config(url, open_auth(), config).unwrap();
    let parts = [(Duration::ZERO, "he"), (Duration::from_millis(400), "llo")];
    let body = futures::stream::iter(parts).then(|(pause, part)| async move {
        tokio::time::sleep(pause).await;
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(part.as_bytes()))
    });
    fs.put(&p("/a"), reqwest::Body::wrap_stream(body), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn conditional_and_ranged_reads() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let etag = fs
        .put(&p("/c.txt"), "0123456789", None)
        .await
        .unwrap()
        .etag
        .unwrap();

    let unchanged = fs
        .get_if_changed(&p("/c.txt"), Some(&etag), None)
        .await
        .unwrap();
    assert!(matches!(unchanged, Fetched::NotModified), "{unchanged:?}");
    match fs.get_if_changed(&p("/c.txt"), None, None).await.unwrap() {
        Fetched::Content { bytes, etag: tag } => {
            assert_eq!(bytes.as_ref(), b"0123456789");
            assert_eq!(tag, etag);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        fs.read_range(&p("/c.txt"), 2..5, &etag)
            .await
            .unwrap()
            .as_ref(),
        b"234"
    );
    assert!(
        fs.read_range(&p("/c.txt"), 20..30, &etag)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fs.read_range(&p("/c.txt"), 3..3, &etag)
            .await
            .unwrap()
            .is_empty()
    );

    fs.put(&p("/c.txt"), "changed", None).await.unwrap();
    let stale = fs.read_range(&p("/c.txt"), 0..2, &etag).await.unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::VersionConflict));
}

fn if_match(tag: &ETag) -> WriteOptions {
    WriteOptions {
        condition: WriteCondition::IfMatch(tag.clone()),
        ..WriteOptions::default()
    }
}

#[tokio::test]
async fn conditional_writes_report_conflicts() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let first = fs.put(&p("/w.md"), "v1", None).await.unwrap();
    let etag = first.etag.unwrap();

    let second = fs
        .put_with(&p("/w.md"), "v2".into(), &if_match(&etag))
        .await
        .unwrap();
    assert_eq!(second.version, Some(Version::new(2)));
    let stale = fs
        .put_with(&p("/w.md"), "v3".into(), &if_match(&etag))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Some(ErrorCode::VersionConflict));
    let exists = fs
        .put_with(
            &p("/w.md"),
            "v3".into(),
            &WriteOptions {
                condition: WriteCondition::IfAbsent,
                ..WriteOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(exists.code(), Some(ErrorCode::VersionConflict));

    let current = second.etag.unwrap();
    let mut delta = DELTA_MAGIC.to_vec();
    put_copy_command(&mut delta, 0, 2);
    put_literal_header(&mut delta, 1);
    delta.extend_from_slice(b"+");
    delta.push(END);
    let patched = fs
        .patch(&p("/w.md"), delta.into(), 3, &current, None, Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(fs.read(&p("/w.md")).await.unwrap().as_ref(), b"v2+");

    let stale_delete = fs
        .delete_with(&p("/w.md"), &if_match(&current))
        .await
        .unwrap_err();
    assert_eq!(stale_delete.code(), Some(ErrorCode::VersionConflict));
    fs.put(&p("/tmp.md"), "new", None).await.unwrap();
    let replace = MoveRequest {
        from: p("/tmp.md"),
        to: p("/w.md"),
        overwrite: true,
        target_if_match: patched.etag.clone(),
        executable: None,
    };
    fs.move_with(&replace, None).await.unwrap();
    assert_eq!(fs.read(&p("/w.md")).await.unwrap().as_ref(), b"new");
}

/// How the first response to a `method` request is lost.
#[derive(Debug, Clone, Copy)]
enum Loss {
    /// Answered with `502` instead.
    Status,
    /// The real status and headers arrive, then the connection is cut before the body.
    CutBody,
}

/// Forwards every request to `upstream`, except that the first request with `method` is
/// forwarded (so the server applies it) and its response is then lost as `loss` says.
/// Returns the URL and the number of `method` requests seen.
async fn lossy_proxy(upstream: String, method: Method, loss: Loss) -> (String, Arc<AtomicUsize>) {
    let lost = Arc::new(AtomicUsize::new(0));
    let counter = lost.clone();
    let http = reqwest::Client::new();
    let app = Router::new().fallback(move |request: Request| {
        let (upstream, http, counter, method) = (
            upstream.clone(),
            http.clone(),
            counter.clone(),
            method.clone(),
        );
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut forward =
                http.request(parts.method.clone(), format!("{upstream}{}", parts.uri));
            for (name, value) in &parts.headers {
                if name != "host" {
                    forward = forward.header(name, value);
                }
            }
            let response = forward.body(body).send().await.unwrap();
            let first = parts.method == method && counter.fetch_add(1, Ordering::SeqCst) == 0;
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.unwrap();
            let body = match (first, loss) {
                (true, Loss::Status) => return StatusCode::BAD_GATEWAY.into_response(),
                // The headers (with the real content-length) go out, then the body fails,
                // so the server-side connection is aborted mid-response.
                (true, Loss::CutBody) => AxumBody::from_stream(futures::stream::once(async {
                    Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other("response cut"))
                })),
                (false, _) => AxumBody::from(bytes),
            };
            let mut answer = (status, body).into_response();
            *answer.headers_mut() = headers;
            answer
        }
    });
    let url = serve(app).await;
    (url, lost)
}

fn through(proxy: &str, app: &TestApp) -> Client {
    Client::with_config(proxy.to_owned(), app.root_auth(), fast_config(3)).unwrap()
}

#[tokio::test]
async fn a_lost_write_response_is_answered_by_the_retry() {
    let app = TestApp::spawn().await;
    let direct = client(&app);
    let etag = direct
        .put(&p("/l.md"), "v1", None)
        .await
        .unwrap()
        .etag
        .unwrap();

    let (proxy, lost) = lossy_proxy(app.base_url.clone(), Method::PUT, Loss::Status).await;
    let fs = through(&proxy, &app);
    let options = WriteOptions {
        condition: WriteCondition::IfMatch(etag),
        idempotency_key: Some(Uuid::new_v4()),
        ..WriteOptions::default()
    };
    let written = fs
        .put_with(&p("/l.md"), "v2".into(), &options)
        .await
        .unwrap();
    assert_eq!(written.version, Some(Version::new(2)));
    assert_eq!(lost.load(Ordering::SeqCst), 2);

    let (proxy, _) = lossy_proxy(app.base_url.clone(), Method::PATCH, Loss::Status).await;
    let fs = through(&proxy, &app);
    let mut delta = DELTA_MAGIC.to_vec();
    put_copy_command(&mut delta, 0, 2);
    put_literal_header(&mut delta, 1);
    delta.extend_from_slice(b"!");
    delta.push(END);
    let mut hasher = ContentHasher::new();
    hasher.update(b"v2!");
    let patched = fs
        .patch(
            &p("/l.md"),
            delta.into(),
            3,
            written.etag.as_ref().unwrap(),
            Some(hasher.finish().0),
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert_eq!(patched.version, Some(Version::new(3)));
    assert_eq!(direct.read(&p("/l.md")).await.unwrap().as_ref(), b"v2!");

    let (proxy, _) = lossy_proxy(app.base_url.clone(), Method::DELETE, Loss::Status).await;
    let fs = through(&proxy, &app);
    let delete = WriteOptions {
        condition: WriteCondition::IfMatch(patched.etag.unwrap()),
        idempotency_key: Some(Uuid::new_v4()),
        ..WriteOptions::default()
    };
    fs.delete_with(&p("/l.md"), &delete).await.unwrap();
}

/// Task 1's retry boundary includes the body: the headers of a committed write arrive, the
/// body does not, and the retry (same key) gets the first result instead of a conflict.
#[tokio::test]
async fn a_keyed_write_whose_response_body_is_cut_is_answered_by_the_retry() {
    let app = TestApp::spawn().await;
    let direct = client(&app);
    let etag = direct
        .put(&p("/c.md"), "v1", None)
        .await
        .unwrap()
        .etag
        .unwrap();
    let (proxy, seen) = lossy_proxy(app.base_url.clone(), Method::PUT, Loss::CutBody).await;
    let fs = through(&proxy, &app);
    let options = WriteOptions {
        condition: WriteCondition::IfMatch(etag),
        idempotency_key: Some(Uuid::new_v4()),
        ..WriteOptions::default()
    };
    let written = fs
        .put_with(&p("/c.md"), "v2".into(), &options)
        .await
        .unwrap();
    assert_eq!(
        written.version,
        Some(Version::new(2)),
        "the replayed first result"
    );
    assert_eq!(seen.load(Ordering::SeqCst), 2, "sent twice, applied once");
    assert_eq!(direct.read(&p("/c.md")).await.unwrap().as_ref(), b"v2");
}

#[tokio::test]
async fn a_keyed_move_whose_response_is_lost_is_answered_by_the_retry() {
    let app = TestApp::spawn().await;
    let direct = client(&app);
    direct.put(&p("/m-src.md"), "new", None).await.unwrap();
    direct.put(&p("/m-dst.md"), "old", None).await.unwrap();
    let (proxy, seen) = lossy_proxy(app.base_url.clone(), Method::POST, Loss::Status).await;
    let fs = through(&proxy, &app);
    let request = MoveRequest {
        from: p("/m-src.md"),
        to: p("/m-dst.md"),
        overwrite: true,
        target_if_match: None,
        executable: None,
    };
    let moved = fs.move_with(&request, Some(Uuid::new_v4())).await.unwrap();
    assert_eq!(moved.to, p("/m-dst.md"));
    assert_eq!(seen.load(Ordering::SeqCst), 2, "sent twice, applied once");
    assert_eq!(direct.read(&p("/m-dst.md")).await.unwrap().as_ref(), b"new");
}

/// A put of `content` at `path`, its body part named after the item's place in the batch.
fn put_item(path: &str, part: &str, key: Option<Uuid>) -> BatchItem {
    BatchItem::Put(BatchPut {
        executable: None,
        path: p(path),
        body: part.to_owned(),
        if_match: None,
        if_none_match: Some("*".to_owned()),
        key,
        media_type: None,
        metadata: None,
        external_key: None,
    })
}

fn delete_item(path: &str, key: Option<Uuid>) -> BatchItem {
    BatchItem::Delete(BatchDelete {
        path: p(path),
        if_match: None,
        key,
    })
}

#[tokio::test]
async fn client_batch_round_trip() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    fs.put(&p("/gone.md"), "old", None).await.unwrap();

    let answer = fs
        .batch(BatchRequest {
            items: vec![
                put_item("/a.md", "0", None),
                delete_item("/gone.md", None),
                put_item("/dir/b.bin", "2", None),
            ],
            bodies: vec![
                ("0".to_owned(), Bytes::from_static(b"alpha")),
                ("2".to_owned(), Bytes::from_static(&[0, 1, 2])),
            ],
        })
        .await
        .unwrap();

    assert_eq!(answer.inline_max_bytes, DEFAULT_INLINE_MAX_BYTES as u64);
    let statuses: Vec<u16> = answer.items.iter().map(|item| item.status).collect();
    assert_eq!(statuses, [201, 204, 201]);
    let paths: Vec<_> = answer
        .items
        .iter()
        .filter_map(|item| item.entry.as_ref().map(|entry| entry.path.clone()))
        .collect();
    assert_eq!(paths, [p("/a.md"), p("/dir/b.bin")]);
    assert_eq!(fs.read(&p("/a.md")).await.unwrap().as_ref(), b"alpha");
    assert_eq!(fs.read(&p("/dir/b.bin")).await.unwrap().as_ref(), [0, 1, 2]);
    assert!(matches!(
        fs.stat(&p("/gone.md")).await,
        Err(error) if error.code() == Some(ErrorCode::NotFound)
    ));
}

/// The multipart body is built again for the retry, and the keys answer it with the first
/// results: each file is written once, and its `if_none_match` does not fail the retry.
#[tokio::test]
async fn client_batch_retries_a_keyed_batch_after_a_lost_answer() {
    let app = TestApp::spawn().await;
    let (proxy, seen) = lossy_proxy(app.base_url.clone(), Method::POST, Loss::Status).await;
    let fs = through(&proxy, &app);

    let answer = fs
        .batch(BatchRequest {
            items: vec![
                put_item("/k1.md", "0", Some(Uuid::new_v4())),
                put_item("/k2.md", "1", Some(Uuid::new_v4())),
            ],
            bodies: vec![
                ("0".to_owned(), Bytes::from_static(b"one")),
                ("1".to_owned(), Bytes::from_static(b"two")),
            ],
        })
        .await
        .unwrap();

    assert_eq!(seen.load(Ordering::SeqCst), 2, "sent twice");
    for (item, path) in answer.items.iter().zip(["/k1.md", "/k2.md"]) {
        assert_eq!(item.status, 201, "{item:?}");
        let entry = item.entry.as_ref().unwrap();
        assert_eq!(entry.version, Some(Version::new(1)), "{path} written once");
    }
    let direct = client(&app);
    assert_eq!(direct.read(&p("/k1.md")).await.unwrap().as_ref(), b"one");
    assert_eq!(direct.read(&p("/k2.md")).await.unwrap().as_ref(), b"two");
}

/// A lost answer may hide a write, and an item without a key cannot be answered by a retry:
/// such a batch is sent once.
#[tokio::test]
async fn a_batch_with_an_unkeyed_item_is_not_sent_again_after_a_lost_answer() {
    let app = TestApp::spawn().await;
    let (proxy, seen) = lossy_proxy(app.base_url.clone(), Method::POST, Loss::Status).await;
    let fs = through(&proxy, &app);

    let sent = fs
        .batch(BatchRequest {
            items: vec![
                put_item("/u1.md", "0", Some(Uuid::new_v4())),
                put_item("/u2.md", "1", None),
            ],
            bodies: vec![
                ("0".to_owned(), Bytes::from_static(b"one")),
                ("1".to_owned(), Bytes::from_static(b"two")),
            ],
        })
        .await;

    assert!(
        matches!(sent, Err(ClientError::Api { status: 502, .. })),
        "{sent:?}"
    );
    assert_eq!(seen.load(Ordering::SeqCst), 1, "sent once");
}

fn subtree_page_request(prefix: &str, max_bytes: Option<usize>) -> ReadBatchRequest {
    ReadBatchRequest {
        max_bytes,
        inline_max_bytes: Some(0),
        include_links_and_anchors: true,
        ..ReadBatchRequest::prefix(p(prefix))
    }
}

#[tokio::test]
async fn subtree_pages_follow_the_cursor() {
    let app = TestApp::spawn_with(|config| config.limits.batch.batch_max_paths = 4).await;
    let fs = client(&app);
    for i in 0..10 {
        fs.put(&p(&format!("/s/{i}.md")), "x", None).await.unwrap();
    }
    let mut request = subtree_page_request("/s", None);
    let mut paths = Vec::new();
    loop {
        let page = fs.read_batch_page(&request).await.unwrap();
        paths.extend(page.items.iter().map(|item| item.path.as_str().to_owned()));
        match page.next_cursor {
            Some(cursor) => request.cursor = Some(cursor),
            None => break,
        }
    }
    assert_eq!(paths.len(), 10);
    assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
}

/// Each request's method and `If-Match` header, in order.
type MethodsAndIfMatch = Arc<Mutex<Vec<(Method, Option<String>)>>>;

/// Another admin's change between our read and our write is kept: we read again and
/// re-apply our own key (B-21, Review Focus 5).
#[tokio::test]
async fn update_tenant_settings_reapplies_its_change_after_a_conflict() {
    let seen: MethodsAndIfMatch = Arc::default();
    let recorded = seen.clone();
    let app = Router::new().fallback(move |request: Request| {
        let recorded = recorded.clone();
        async move {
            let method = request.method().clone();
            let if_match = request
                .headers()
                .get("if-match")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let earlier_of_this_method = {
                let mut seen = recorded.lock().unwrap();
                let earlier = seen.iter().filter(|(seen, _)| *seen == method).count();
                seen.push((method.clone(), if_match));
                earlier
            };
            match (method, earlier_of_this_method) {
                (Method::GET, 0) => ([("etag", "\"settings-1\"")], "{}").into_response(),
                (Method::GET, _) => {
                    ([("etag", "\"settings-2\"")], r#"{"inline_max_bytes":7}"#).into_response()
                }
                (Method::PUT, 0) => (
                    StatusCode::PRECONDITION_FAILED,
                    axum::Json(serde_json::json!({
                        "code": "version_conflict",
                        "message": "settings changed since they were read",
                        "request_id": "r",
                    })),
                )
                    .into_response(),
                (Method::PUT, _) => {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    ([("etag", "\"settings-3\"")], body).into_response()
                }
                _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            }
        }
    });
    let fs = Client::with_config(serve(app).await, open_auth(), fast_config(1)).unwrap();

    // The change is applied again to what the second read returned.
    let settings = fs
        .update_tenant_settings(|settings| {
            settings.inline_max_bytes = Some(settings.inline_max_bytes.unwrap_or(0) + 1);
        })
        .await
        .unwrap();

    assert_eq!(
        settings,
        mindmount_proto::api::TenantSettings {
            inline_max_bytes: Some(8),
        }
    );
    let methods: Vec<Method> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert_eq!(
        methods,
        [Method::GET, Method::PUT, Method::GET, Method::PUT]
    );
    let last_if_match = seen.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(last_if_match.as_deref(), Some("\"settings-2\""));
}

/// Settings that change under every write make the update give up after
/// `SETTINGS_UPDATE_ATTEMPTS` rounds of one read and one write each, with the conflict.
#[tokio::test]
async fn update_tenant_settings_gives_up_after_its_attempts() {
    let seen: Arc<Mutex<Vec<Method>>> = Arc::default();
    let recorded = seen.clone();
    let app = Router::new().fallback(move |method: Method| {
        recorded.lock().unwrap().push(method.clone());
        async move {
            if method == Method::GET {
                return ([("etag", "\"settings-1\"")], "{}").into_response();
            }
            (
                StatusCode::PRECONDITION_FAILED,
                axum::Json(serde_json::json!({
                    "code": "version_conflict",
                    "message": "settings changed since they were read",
                    "request_id": "r",
                })),
            )
                .into_response()
        }
    });
    let fs = Client::with_config(serve(app).await, open_auth(), fast_config(1)).unwrap();

    let error = fs
        .update_tenant_settings(|settings| settings.inline_max_bytes = Some(30))
        .await
        .unwrap_err();

    assert_eq!(error.code(), Some(ErrorCode::VersionConflict), "{error:?}");
    let methods = seen.lock().unwrap().clone();
    let count = |wanted: Method| methods.iter().filter(|m| **m == wanted).count();
    let rounds = SETTINGS_UPDATE_ATTEMPTS as usize;
    assert_eq!(count(Method::GET), rounds, "{methods:?}");
    assert_eq!(count(Method::PUT), rounds, "{methods:?}");
}

async fn hello_of(feed: &mut FeedConnection) -> ServerMessage {
    tokio::time::timeout(Duration::from_secs(30), feed.next())
        .await
        .expect("waited for hello")
        .expect("the feed has a first message")
        .expect("the first message parses")
}

fn assert_hello(message: &ServerMessage) {
    assert!(
        matches!(message, ServerMessage::Hello { cursor, .. } if !cursor.is_empty()),
        "{message:?}"
    );
}

#[tokio::test]
async fn the_client_opens_a_feed_and_gets_hello_with_each_auth_mode() {
    // Open mode.
    let app = TestApp::spawn_open().await;
    let mut feed = client(&app).open_feed().await.unwrap();
    assert_hello(&hello_of(&mut feed).await);
    feed.send(MountMessage::Unsubscribe { folders: vec![] })
        .await
        .unwrap();
    feed.close(close_code::NORMAL).await;

    // A bearer token, and a token file.
    let app = TestApp::spawn().await;
    let issuer = app.issuer();
    let token = issuer.token(&app.tenant, "alice", READ_WRITE_SCOPES, None);
    let fs = Client::new(app.base_url.clone(), Auth::Bearer(token.clone())).unwrap();
    assert_hello(&hello_of(&mut fs.open_feed().await.unwrap()).await);

    let token_file = TokenFile::new();
    std::fs::write(&token_file.0, format!("{token}\n")).unwrap();
    let fs = Client::new(app.base_url.clone(), Auth::TokenFile(token_file.0.clone())).unwrap();
    assert_hello(&hello_of(&mut fs.open_feed().await.unwrap()).await);

    // A bad token is a 401 before the upgrade.
    let fs = Client::new(app.base_url.clone(), Auth::Bearer("nope".into())).unwrap();
    assert_eq!(fs.open_feed().await.err().unwrap().status(), Some(401));
}

#[tokio::test]
async fn a_refused_feed_is_a_503_unavailable() {
    let closed = TestApp::spawn_with(|config| config.feed.max_connections = 0).await;
    let error = client(&closed).open_feed().await.err().unwrap();
    assert_eq!(error.status(), Some(503), "{error:?}");
    assert_eq!(error.code(), Some(ErrorCode::Unavailable));
}

/// A ping is answered by the server's pong, which `next` reads without returning it and which
/// refreshes `last_heard`: a mount with no subscriptions (and so no cursors) still hears its
/// server.
#[tokio::test]
async fn a_ping_is_answered_and_the_pong_refreshes_last_heard() {
    const QUIET: Duration = Duration::from_millis(500);
    let app = TestApp::spawn().await;
    let mut feed = client(&app).open_feed().await.unwrap();
    let hello = tokio::time::timeout(QUIET * 10, feed.next())
        .await
        .expect("hello arrives");
    assert!(matches!(hello, Some(Ok(ServerMessage::Hello { .. }))));
    let after_hello = feed.last_heard();
    tokio::time::sleep(Duration::from_millis(50)).await;
    feed.ping().await.unwrap();
    // No subscription, so no message comes: `next` reads the pong and keeps waiting.
    assert!(
        tokio::time::timeout(QUIET, feed.next()).await.is_err(),
        "a pong is not a message"
    );
    assert!(feed.last_heard() > after_hello, "the pong was heard");
}

/// The feed exposes the network's round trip: the connect's (TCP and the upgrade) and each
/// ping's, from the ping sent to its pong read. A server that answers the upgrade and the ping
/// late shows both delays.
#[tokio::test]
async fn the_feed_measures_the_connect_and_ping_round_trips() {
    use futures::StreamExt;

    const UPGRADE_DELAY: Duration = Duration::from_millis(150);
    const PONG_DELAY: Duration = Duration::from_millis(200);
    const QUIET: Duration = Duration::from_millis(600);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(UPGRADE_DELAY).await;
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        // The ping waits unread; reading it sends tungstenite's pong with its payload.
        tokio::time::sleep(PONG_DELAY).await;
        while let Some(Ok(_)) = socket.next().await {}
    });
    let fs = Client::new(format!("http://{addr}"), Auth::open("t")).unwrap();
    let mut feed = fs.open_feed().await.unwrap();
    assert!(
        feed.connect_round_trip() >= UPGRADE_DELAY,
        "{:?}",
        feed.connect_round_trip()
    );
    assert!(feed.take_ping_round_trips().is_empty(), "no ping yet");

    feed.ping().await.unwrap();
    assert!(
        tokio::time::timeout(QUIET, feed.next()).await.is_err(),
        "a pong is not a message"
    );
    let round_trips = feed.take_ping_round_trips();
    assert_eq!(round_trips.len(), 1, "{round_trips:?}");
    assert!(round_trips[0] >= PONG_DELAY, "{round_trips:?}");
    assert!(
        feed.take_ping_round_trips().is_empty(),
        "each is taken once"
    );
}

/// A message's arrival is when its check's first frame was read: a cursor read 2 s after the
/// `lines` frame before it (the mount was busy with the lines) arrived when the lines did. A
/// cursor ends the check's burst; the next frame starts another.
#[tokio::test]
async fn a_cursor_arrives_when_its_checks_first_frame_was_read() {
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    const BUSY: Duration = Duration::from_secs(2);
    let lines = r#"{"type":"lines","lines":[]}"#;
    let cursor = r#"{"type":"cursor","cursor":"c","age_ms":0}"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        for text in [lines, cursor, lines, cursor] {
            socket.send(Message::text(text)).await.unwrap();
        }
        // Kept open until the client is done.
        tokio::time::sleep(BUSY * 3).await;
    });
    let fs = Client::new(format!("http://{addr}"), Auth::open("t")).unwrap();
    let mut feed = fs.open_feed().await.unwrap();

    feed.next().await.unwrap().unwrap();
    let first_burst = feed.message_arrived_at();
    tokio::time::sleep(BUSY).await;
    let read = feed.next().await.unwrap().unwrap();
    assert!(matches!(read, ServerMessage::Cursor { .. }), "{read:?}");
    assert_eq!(feed.message_arrived_at(), first_burst);

    feed.next().await.unwrap().unwrap();
    let second_burst = feed.message_arrived_at();
    assert!(
        second_burst >= first_burst + BUSY,
        "a new burst after the cursor"
    );
    feed.next().await.unwrap().unwrap();
    assert_eq!(feed.message_arrived_at(), second_burst);
}

/// Pings the server never answers: the round trip under way counts from the oldest of them,
/// so a later ping does not make a slow network look fast.
#[tokio::test]
async fn an_unanswered_ping_counts_from_the_oldest() {
    const BETWEEN: Duration = Duration::from_millis(100);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // Never reads, so no pong is sent.
        let _socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let fs = Client::new(format!("http://{addr}"), Auth::open("t")).unwrap();
    let mut feed = fs.open_feed().await.unwrap();
    assert_eq!(feed.ping_in_flight_since(), None);

    let before_first = std::time::Instant::now();
    feed.ping().await.unwrap();
    tokio::time::sleep(BETWEEN).await;
    let before_second = std::time::Instant::now();
    feed.ping().await.unwrap();
    let since = feed.ping_in_flight_since().expect("a ping is unanswered");
    assert!(since >= before_first && since < before_second, "{since:?}");
}

/// A server that says hello, then closes with 1013 and a frame that is not a message.
#[tokio::test]
async fn a_close_frame_ends_the_feed_with_its_code_and_a_bad_frame_is_an_error() {
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        socket
            .send(Message::text("{\"type\":\"nonsense\"}"))
            .await
            .unwrap();
        socket
            .send(Message::Close(Some(CloseFrame {
                code: close_code::TRY_AGAIN_LATER.into(),
                reason: "".into(),
            })))
            .await
            .unwrap();
        let _ = socket.flush().await;
    });
    let fs = Client::new(format!("http://{addr}"), Auth::open("t")).unwrap();
    let mut feed = fs.open_feed().await.unwrap();

    let bad = feed.next().await.unwrap().unwrap_err();
    assert!(matches!(bad, ClientError::Decode { .. }), "{bad:?}");
    let closed = feed.next().await.unwrap().unwrap_err();
    assert_eq!(closed.feed_close_code(), Some(close_code::TRY_AGAIN_LATER));
    assert!(feed.next().await.is_none());
}
