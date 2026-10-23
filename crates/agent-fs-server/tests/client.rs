mod common;

use agent_fs_client::{Auth, Client, ClientError};
use agent_fs_proto::api::{EditRequest, GlobRequest, GrepLine, GrepOutput, GrepRequest};
use agent_fs_proto::error::ErrorCode;
use common::{TestApp, p};

fn client(app: &TestApp) -> Client {
    Client::new(
        app.base_url.clone(),
        Auth::Open {
            tenant: app.tenant.clone(),
            principal: None,
            groups: vec![],
            scope: None,
        },
    )
}

#[tokio::test]
async fn round_trips_every_file_operation() {
    let app = TestApp::spawn().await;
    let fs = client(&app);
    let created = fs
        .put(&p("/docs/a.md"), "hello world", Some("text/markdown"))
        .await
        .unwrap();
    assert_eq!(created.version, Some(1));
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
    assert_eq!(fs.edit(&edit).await.unwrap().version, Some(2));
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
        fs.changes(&p("/docs"), true, None)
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
    let app = TestApp::spawn_with(|config| config.limits.list_max = 2).await;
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
        } => {
            assert_eq!(status, 404);
            assert_eq!(body.code, ErrorCode::NotFound);
            assert!(!body.request_id.is_empty());
        }
        other => panic!("unexpected error {other:?}"),
    }
}
