//! The content invariant (spec 1 and "Testing"), checked after every step of every history
//! test. It reads the tables as their owner and the bucket directly, so it sees what the
//! server stored, not what it answers.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::{BTreeMap, BTreeSet};

use mindmount_proto::api::PastListResponse;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::NodeKind;
use mindmount_proto::wire::routes::LIST;
use uuid::Uuid;

use reqwest::Method;

use crate::common::{self, Actor, TestApp};

/// What a test knows the past held: for a path and a moment (a change id), the bytes a read
/// `?at=` returns, or nothing (a moment the model marks as ended answers `not_found`); and for
/// a folder and a moment, the entries its point-in-time view lists.
#[derive(Debug, Default)]
pub(crate) struct Model {
    reads: Vec<(String, i64, Option<Vec<u8>>)>,
    views: Vec<(String, i64, BTreeSet<ViewEntry>)>,
}

/// An entry of a point-in-time view: its name, and whether it is a folder.
pub(crate) type ViewEntry = (String, bool);

impl Model {
    /// A read of `path` at `change` returns `bytes`.
    pub(crate) fn holds(&mut self, path: &str, change: i64, bytes: impl AsRef<[u8]>) {
        self.reads
            .push((path.to_owned(), change, Some(bytes.as_ref().to_vec())));
    }

    /// A read of `path` at `change` answers `not_found`: nothing was there, or its state ended.
    pub(crate) fn ended(&mut self, path: &str, change: i64) {
        self.reads.push((path.to_owned(), change, None));
    }

    /// The view of `folder` at `change` (`list?at=`, every page) lists exactly `entries`.
    pub(crate) fn lists(&mut self, folder: &str, change: i64, entries: BTreeSet<ViewEntry>) {
        self.views.push((folder.to_owned(), change, entries));
    }
}

/// Every rule of the content invariant:
/// - every version still in its window, except a delete version, has its own content;
/// - every node and version that names one chunk id holds the same block hash for it: a
///   chunk is never copied without its block's hash;
/// - each object under the tenant prefix is held by a node or a version, pending, or queued
///   for delete; every chunk id a node or a version holds is in the bucket and not pending,
///   and may also be queued (by design: the delete worker checks a queued id against its
///   holders before it deletes);
/// - every live file whose folder is versioned now has a pointer naming its one version that
///   has not ended, and every version that has not ended is named by its live file's pointer
///   (a delete or a later change always ends it);
/// - every live folder whose parent is versioned now has one open folder row, newer than any
///   ended row of its path, and a folder with no entry left there has no open row;
/// - every read `?at=` and every view `list?at=` the model knows answers as the model says.
pub(crate) async fn check(app: &TestApp, model: Option<&Model>) {
    every_version_in_its_window_has_content(app).await;
    every_chunk_has_one_block_hash(app).await;
    common::bucket::assert_every_chunk_accounted_for(app).await;
    let state = State::read(app).await;
    every_versioned_file_points_at_its_current_version(&state);
    every_current_version_is_its_files_newest(&state);
    every_folder_with_a_versioned_parent_has_its_rows(&state);
    if let Some(model) = model {
        every_known_read_answers_as_the_model_says(app, model).await;
        every_known_view_lists_as_the_model_says(app, model).await;
    }
}

/// Each view the model knows, as root, page by page: exactly the model's entries.
async fn every_known_view_lists_as_the_model_says(app: &TestApp, model: &Model) {
    for (folder, change, expected) in &model.views {
        let mut listed = BTreeSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut query = vec![("path", folder.clone()), ("at", change.to_string())];
            query.extend(cursor.take().map(|cursor| ("cursor", cursor)));
            let response = app
                .root()
                .request(Method::GET, LIST)
                .query(&query)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let text = response.text().await.unwrap();
            assert_eq!(status, 200, "{folder} at {change}: {text}");
            let page: PastListResponse = serde_json::from_str(&text).unwrap();
            listed.extend(
                page.entries
                    .iter()
                    .map(|entry| (entry.path.name().to_owned(), entry.kind == NodeKind::Dir)),
            );
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(&listed, expected, "{folder} at {change}");
    }
}

/// Each read the model knows, as root: the model's bytes, or `not_found`.
async fn every_known_read_answers_as_the_model_says(app: &TestApp, model: &Model) {
    for (path, change, expected) in &model.reads {
        let response = app
            .root()
            .request(Method::GET, &Actor::file_url(path))
            .query(&[("at", change.to_string())])
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = response.bytes().await.unwrap();
        match expected {
            Some(bytes) => assert_eq!(
                (status, body.as_ref()),
                (200, bytes.as_slice()),
                "{path} at {change}"
            ),
            None => assert_eq!(status, 404, "{path} at {change}: {body:?}"),
        }
    }
}

/// A chunk id has one block hash wherever a manifest names it: manifests are copied whole.
async fn every_chunk_has_one_block_hash(app: &TestApp) {
    let tenant = app.tenant_id().await;
    let split: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM (
             SELECT u.id, substr(n.content_blocks, (u.at - 1)::int * 32 + 1, 32) AS hash
             FROM nodes n, unnest(n.chunk_ids) WITH ORDINALITY AS u(id, at)
             WHERE n.tenant_id = $1
             UNION ALL
             SELECT u.id, substr(v.content_blocks, (u.at - 1)::int * 32 + 1, 32)
             FROM versions v, unnest(v.chunk_ids) WITH ORDINALITY AS u(id, at)
             WHERE v.tenant_id = $1
         ) AS named
         GROUP BY id
         HAVING count(DISTINCT hash) > 1",
    )
    .bind(tenant)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    assert!(
        split.is_empty(),
        "chunks named with different block hashes: {split:?}"
    );
}

async fn every_version_in_its_window_has_content(app: &TestApp) {
    let tenant = app.tenant_id().await;
    let empty: Vec<i64> = sqlx::query_scalar(
        "SELECT change_id FROM versions
         WHERE tenant_id = $1 AND kind <> 'delete' AND content IS NULL AND chunk_ids IS NULL
           AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(tenant)
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    assert!(empty.is_empty(), "versions with no content: {empty:?}");
}

#[derive(sqlx::FromRow)]
struct NodeState {
    id: Uuid,
    path: String,
    kind: String,
    history: Option<bool>,
    history_change_id: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct VersionState {
    change_id: i64,
    node_id: Uuid,
    superseded_by: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct FolderRow {
    path: String,
    change_id: i64,
    superseded_by: Option<i64>,
}

/// The tenant's rows, read in one transaction.
struct State {
    nodes: Vec<NodeState>,
    versions: BTreeMap<i64, VersionState>,
    folders: Vec<FolderRow>,
    /// Anchors that set a policy: path → on.
    policies: BTreeMap<String, bool>,
}

impl State {
    async fn read(app: &TestApp) -> Self {
        let tenant = app.tenant_id().await;
        let mut tx = app.owner_pool().await.begin().await.unwrap();
        let nodes: Vec<NodeState> = sqlx::query_as(
            "SELECT id, path, kind, history, history_change_id FROM nodes WHERE tenant_id = $1",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let versions: Vec<VersionState> = sqlx::query_as(
            "SELECT change_id, node_id, superseded_by FROM versions WHERE tenant_id = $1",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let folders: Vec<FolderRow> = sqlx::query_as(
            "SELECT path, change_id, superseded_by FROM folder_versions WHERE tenant_id = $1",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let policies = nodes
            .iter()
            .filter(|node| node.kind == "dir")
            .filter_map(|node| node.history.map(|on| (node.path.clone(), on)))
            .collect();
        Self {
            nodes,
            versions: versions
                .into_iter()
                .map(|version| (version.change_id, version))
                .collect(),
            folders,
            policies,
        }
    }

    /// Whether `path`'s effective policy is on: its nearest anchor that sets one.
    fn versioned(&self, path: &FsPath) -> bool {
        path.ancestors_and_self()
            .iter()
            .rev()
            .find_map(|step| self.policies.get(step.as_str()))
            .copied()
            .unwrap_or(false)
    }
}

fn every_versioned_file_points_at_its_current_version(state: &State) {
    for node in state.nodes.iter().filter(|node| node.kind == "file") {
        if !state.versioned(&FsPath::parse(&node.path).unwrap()) {
            continue;
        }
        let current: Vec<i64> = state
            .versions
            .values()
            .filter(|version| version.node_id == node.id && version.superseded_by.is_none())
            .map(|version| version.change_id)
            .collect();
        assert_eq!(
            node.history_change_id.map(|pointer| vec![pointer]),
            Some(current.clone()),
            "{}: the pointer must name the file's one current version (current: {current:?})",
            node.path
        );
    }
}

fn every_current_version_is_its_files_newest(state: &State) {
    let pointers: BTreeMap<Uuid, Option<i64>> = state
        .nodes
        .iter()
        .map(|node| (node.id, node.history_change_id))
        .collect();
    for version in state.versions.values() {
        if version.superseded_by.is_some() {
            continue;
        }
        assert_eq!(
            pointers.get(&version.node_id),
            Some(&Some(version.change_id)),
            "version {} has not ended, but its file is gone or points elsewhere",
            version.change_id
        );
    }
}

fn every_folder_with_a_versioned_parent_has_its_rows(state: &State) {
    let live: BTreeSet<String> = state
        .nodes
        .iter()
        .flat_map(|node| FsPath::parse(&node.path).unwrap().ancestors())
        .filter(|folder| !folder.is_root())
        .map(|folder| folder.as_str().to_owned())
        .collect();
    let mut rows: BTreeMap<&str, Vec<&FolderRow>> = BTreeMap::new();
    for row in &state.folders {
        rows.entry(row.path.as_str()).or_default().push(row);
    }
    let checked: BTreeSet<&str> = live
        .iter()
        .map(String::as_str)
        .chain(rows.keys().copied())
        .collect();
    for folder in checked {
        let path = FsPath::parse(folder).unwrap();
        if !state.versioned(&path.parent().unwrap()) {
            continue;
        }
        let of_folder = rows.get(folder).map(Vec::as_slice).unwrap_or_default();
        let open: Vec<i64> = of_folder
            .iter()
            .filter(|row| row.superseded_by.is_none())
            .map(|row| row.change_id)
            .collect();
        if !live.contains(folder) {
            assert!(
                open.is_empty(),
                "{folder} has no entry but open rows {open:?}"
            );
            continue;
        }
        assert_eq!(
            open.len(),
            1,
            "{folder} has an entry: one open row, got {open:?}"
        );
        let newest_ended = of_folder
            .iter()
            .filter(|row| row.superseded_by.is_some())
            .map(|row| row.change_id)
            .max();
        assert!(
            newest_ended.is_none_or(|ended| ended < open[0]),
            "{folder}: an ended row is newer than the open one"
        );
    }
}
