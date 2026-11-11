//! Versions own content (issue #28): one object per version, the old version kept or deleted
//! at overwrite by the folder's policy, deletes and retention queueing objects, and restore
//! copying into a new object. Every test ends with `assert_references_intact`.

use crate::common;

use std::path::Path;

use agent_fs_proto::api::{
    DeleteFolderRequest, MoveRequest, RestoreRequest, TenantSettings, VersionsResponse,
};
use agent_fs_proto::ids::NodeId;
use agent_fs_proto::types::EntryMeta;
use agent_fs_server::blobs::BlobKey;
use agent_fs_server::jobs::prune_versions;
use agent_fs_server::store::files::READ_CONTENT_SQL;
use agent_fs_server::store::listing::{
    EXISTING_FOLDERS_SQL, LIST_CHILDREN_SQL, READABLE_DESCENDANTS_SQL,
};
use agent_fs_server::store::node::{
    HAS_DESCENDANTS_SQL, NODE_COLUMNS, NODE_FROM, nodes_at_paths_sql,
};
use agent_fs_server::store::search::SCOPES_SQL;
use agent_fs_server::store::search::glob::{BASENAME_PAGE_SQL, RANGE_PAGE_SQL};
use agent_fs_server::store::search::grep::GREP_PAGE_SQL;
use common::{Actor, TestApp, assert_references_intact, count, object_owner, p};
use reqwest::Method;

/// Above the default inline limit (256 KiB), so the content is stored as an object.
const BLOB_BYTES: usize = 300_000;
/// `jobs.object_delete_grace_secs`'s default.
const DELETE_GRACE_SECS: &str = "3600";

/// Writes `BLOB_BYTES` copies of `fill` to `path` as a blob.
async fn put_blob(app: &TestApp, path: &str, fill: u8) -> EntryMeta {
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url(path))
        .header("content-type", "application/octet-stream")
        .body(vec![fill; BLOB_BYTES])
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "writing {path}: {status} {text}");
    serde_json::from_str(&text).unwrap()
}

fn node_of(entry: &EntryMeta) -> NodeId {
    entry.node_id.expect("a file entry names its node")
}

/// The object keys of `node`'s versions, oldest first; NULL (inline) versions are left out.
async fn version_keys(app: &TestApp, node: NodeId) -> Vec<String> {
    app.owner_texts(&format!(
        "SELECT object_key FROM versions
         WHERE tenant_id = $1 AND node_id = '{node}' AND object_key IS NOT NULL
         ORDER BY change_id"
    ))
    .await
}

async fn version_rows(app: &TestApp, node: NodeId) -> usize {
    app.owner_texts(&format!(
        "SELECT id::text FROM versions WHERE tenant_id = $1 AND node_id = '{node}'"
    ))
    .await
    .len()
}

/// The keys queued in this tenant's `object_deletes`.
async fn queued_keys(app: &TestApp) -> Vec<String> {
    app.owner_texts("SELECT object_key FROM object_deletes WHERE tenant_id = $1")
        .await
}

async fn in_bucket(app: &TestApp, key: &str) -> bool {
    app.state
        .blobs
        .head(&BlobKey::from_stored(key.to_owned()))
        .await
        .unwrap()
        .is_some()
}

async fn versions_at(app: &TestApp, path: &str) -> VersionsResponse {
    let response = app
        .root()
        .request(Method::GET, "/v1/versions")
        .query(&[("path", path)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn two_writes_of_identical_bytes_make_two_objects() {
    let app = TestApp::spawn().await;
    let a = put_blob(&app, "/a.bin", b'x').await;
    let b = put_blob(&app, "/b.bin", b'x').await;

    let a_keys = version_keys(&app, node_of(&a)).await;
    let b_keys = version_keys(&app, node_of(&b)).await;
    assert_eq!((a_keys.len(), b_keys.len()), (1, 1));
    assert_ne!(
        a_keys[0], b_keys[0],
        "identical bytes still get their own object"
    );
    assert!(in_bucket(&app, &a_keys[0]).await);
    assert!(in_bucket(&app, &b_keys[0]).await);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn an_overwrite_outside_a_versioned_folder_queues_the_old_object() {
    let app = TestApp::spawn().await;
    let first = put_blob(&app, "/a.bin", b'1').await;
    let old_key = version_keys(&app, node_of(&first)).await.remove(0);
    put_blob(&app, "/a.bin", b'2').await;

    assert_eq!(version_rows(&app, node_of(&first)).await, 1);
    assert_eq!(object_owner(&app, &old_key).await, Some("object_deletes"));
    let timing = app
        .owner_texts(&format!(
            "SELECT extract(epoch FROM delete_after - enqueued_at)::bigint::text || ' '
                    || (next_attempt_at = delete_after)::text
             FROM object_deletes WHERE tenant_id = $1 AND object_key = '{old_key}'"
        ))
        .await;
    assert_eq!(timing, [format!("{DELETE_GRACE_SECS} true")]);
    assert!(
        in_bucket(&app, &old_key).await,
        "the object stays until the worker deletes it after the grace"
    );
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn an_overwrite_in_a_versioned_folder_keeps_the_old_text() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = app.root().seed_text("/kept/a.md", "v1").await;
    app.root().seed_text("/kept/a.md", "v2").await;
    let node = node_of(&first);

    let contents = app
        .owner_texts(&format!(
            "SELECT coalesce(content, '<none>') FROM versions
             WHERE tenant_id = $1 AND node_id = '{node}' ORDER BY change_id"
        ))
        .await;
    assert_eq!(
        contents,
        ["v1", "<none>"],
        "the old text moved into its row"
    );
    let first_change = app
        .owner_texts(&format!(
            "SELECT min(change_id)::text FROM versions WHERE tenant_id = $1 AND node_id = '{node}'"
        ))
        .await
        .remove(0);
    let old = app
        .root()
        .request(
            Method::GET,
            &format!("{}?at_change={first_change}", Actor::file_url("/kept/a.md")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 200);
    assert_eq!(old.text().await.unwrap(), "v1");
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn an_overwrite_in_a_versioned_folder_keeps_the_old_object() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;

    let keys = version_keys(&app, node_of(&first)).await;
    assert_eq!(keys.len(), 2);
    assert!(queued_keys(&app).await.is_empty());
    for key in &keys {
        assert_eq!(object_owner(&app, key).await, Some("versions"));
    }
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn retention_deletes_old_versions_never_the_current_and_queues_them() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let settings = TenantSettings {
        inline_text_max_bytes: None,
        snapshot_retention_days: Some(0),
        snapshot_keep_last: Some(1),
    };
    let saved = app
        .root()
        .request(Method::PUT, "/v1/tenant/settings")
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert!(saved.status().is_success());
    let mut written = Vec::new();
    for fill in b'1'..=b'5' {
        written.push(put_blob(&app, "/kept/a.bin", fill).await);
    }
    let node = node_of(&written[0]);
    let keys = version_keys(&app, node).await;
    assert_eq!(keys.len(), 5);
    let changes_before = count(&app, "SELECT count(*) FROM changes").await;

    let pruned = prune_versions(&app.state, app.tenant_id().await)
        .await
        .unwrap();

    assert_eq!(pruned, 3, "one kept version and the current one stay");
    assert_eq!(version_keys(&app, node).await, keys[3..]);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    let mut oldest = keys[..3].to_vec();
    oldest.sort();
    assert_eq!(queued, oldest);
    assert_eq!(
        count(&app, "SELECT count(*) FROM changes").await,
        changes_before,
        "the change log is never pruned"
    );
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_file_delete_queues_all_its_versions() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;
    let mut keys = version_keys(&app, node_of(&first)).await;

    assert_eq!(app.root().delete_file("/kept/a.bin").await.status(), 204);

    assert_eq!(version_rows(&app, node_of(&first)).await, 0);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    keys.sort();
    assert_eq!(queued, keys);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_move_overwrite_queues_the_replaced_files_versions() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let replaced = put_blob(&app, "/kept/dst.bin", b'1').await;
    put_blob(&app, "/kept/dst.bin", b'2').await;
    let mut replaced_keys = version_keys(&app, node_of(&replaced)).await;
    let moved = put_blob(&app, "/src.bin", b'3').await;
    let moved_keys = version_keys(&app, node_of(&moved)).await;

    let body = MoveRequest {
        from: p("/src.bin"),
        to: p("/kept/dst.bin"),
        overwrite: true,
        target_if_match: None,
    };
    assert_eq!(app.root().move_path(&body).await.status(), 200);

    assert_eq!(version_rows(&app, node_of(&replaced)).await, 0);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    replaced_keys.sort();
    assert_eq!(queued, replaced_keys);
    assert_eq!(object_owner(&app, &moved_keys[0]).await, Some("versions"));
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn a_folder_delete_queues_every_files_objects() {
    const FILES: u8 = 10;
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    for file in 0..FILES {
        let path = format!("/kept/d/{file}.bin");
        put_blob(&app, &path, file).await;
        put_blob(&app, &path, file + FILES).await;
    }
    let mut keys = app
        .owner_texts("SELECT object_key FROM versions WHERE tenant_id = $1")
        .await;
    assert_eq!(keys.len(), 2 * usize::from(FILES));

    let deleted = app
        .root()
        .request(Method::POST, "/v1/delete-folder")
        .json(&DeleteFolderRequest { path: p("/kept/d") })
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);

    assert_eq!(count(&app, "SELECT count(*) FROM versions").await, 0);
    let mut queued = queued_keys(&app).await;
    queued.sort();
    keys.sort();
    assert_eq!(queued, keys);
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn restore_copies_into_a_new_object_and_a_new_current_version() {
    let app = TestApp::spawn().await;
    app.anchor("/kept", Some(true)).await;
    let first = put_blob(&app, "/kept/a.bin", b'1').await;
    put_blob(&app, "/kept/a.bin", b'2').await;
    let node = node_of(&first);
    let first_key = version_keys(&app, node).await.remove(0);
    let first_change = versions_at(&app, "/kept/a.bin")
        .await
        .versions
        .last()
        .unwrap()
        .change_id;

    let restored = app
        .root()
        .request(Method::POST, "/v1/restore")
        .json(&RestoreRequest {
            change_id: first_change,
            path: None,
            if_version: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(restored.status(), 200);

    let keys = version_keys(&app, node).await;
    assert_eq!(keys.len(), 3);
    let current_key = keys.last().unwrap();
    assert_ne!(current_key, &first_key, "restore copies into a new object");
    assert_eq!(object_owner(&app, &first_key).await, Some("versions"));
    let body = app
        .root()
        .get_file("/kept/a.bin")
        .await
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), vec![b'1'; BLOB_BYTES].as_slice());
    assert_references_intact(&app).await;
}

#[tokio::test]
async fn versions_lists_the_current_version_outside_any_policy() {
    let app = TestApp::spawn().await;
    app.root().seed_text("/a.md", "only").await;

    assert_eq!(versions_at(&app, "/a.md").await.versions.len(), 1);
    assert_references_intact(&app).await;
}

/// Spec decision 3: `stat`, `list`, `glob`, `grep` and an inline read gain no join.
#[test]
fn the_browse_statements_never_read_versions() {
    let statements = [
        ("NODE_COLUMNS", NODE_COLUMNS.to_owned()),
        ("NODE_FROM", NODE_FROM.to_owned()),
        ("nodes_at_paths_sql", nodes_at_paths_sql()),
        ("HAS_DESCENDANTS_SQL", HAS_DESCENDANTS_SQL.to_owned()),
        ("LIST_CHILDREN_SQL", LIST_CHILDREN_SQL.to_owned()),
        ("EXISTING_FOLDERS_SQL", EXISTING_FOLDERS_SQL.to_owned()),
        (
            "READABLE_DESCENDANTS_SQL",
            READABLE_DESCENDANTS_SQL.to_owned(),
        ),
        ("SCOPES_SQL", SCOPES_SQL.to_owned()),
        ("BASENAME_PAGE_SQL", BASENAME_PAGE_SQL.to_owned()),
        ("RANGE_PAGE_SQL", RANGE_PAGE_SQL.to_owned()),
        ("GREP_PAGE_SQL", GREP_PAGE_SQL.to_owned()),
        ("READ_CONTENT_SQL", READ_CONTENT_SQL.to_owned()),
    ];
    for (name, sql) in statements {
        assert!(!sql.contains("versions"), "{name} reads versions: {sql}");
    }
}

/// Spec decision 2: a version row deleted any other way would release its object without
/// queueing it.
#[test]
fn only_delete_versions_deletes_version_rows() {
    let pattern =
        regex::Regex::new(r"(?i)(delete\s+from|truncate)\s+(only\s+)?(\w+\.)?versions(_p\d+)?\b")
            .unwrap();
    let src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let mut found = Vec::new();
    let mut pending = vec![src.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let relative = path.strip_prefix(src).unwrap().display().to_string();
                found.extend(pattern.find_iter(&source).map(|_| relative.clone()));
            }
        }
    }
    assert_eq!(found, ["store/objects.rs"]);
}
