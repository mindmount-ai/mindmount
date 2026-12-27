//! The random driver (spec "Testing"): seeded sequences of history steps run against a model
//! of what the past held, and the content invariant (`invariant::check`, with the model's
//! reads `?at=` and views `list?at=`) after every step. It is the net under the hand-written
//! tests: a failure prints the seed and its steps, and is a bug in the code that owns the
//! step, fixed there with a hand-written test.
//!
//! The model keeps its own versions and folder rows, made by the spec's rules from the content
//! the driver wrote; what a read or a view answers is worked out from them when the check
//! runs, so a later merge, expiry or purge changes the expected answer of an earlier moment.
//! Moments are the change ids at request boundaries; the changes of one request share the
//! request's last id, in the order they were made.
//!
//! "spec" names `docs/specs/2026-11-13-file-history.md`; "spec N" is its design section N.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::FutureExt;
use mindmount_proto::api::{
    MoveRequest, PastEntry, PurgeRequest, PurgeResponse, RestoreRequest, RestoreResponse,
};
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::At;
use mindmount_proto::wire::routes::{ANCHORS, HISTORY_PURGE, RESTORE, STAT, TENANT_SETTINGS};
use mindmount_server::expiry::run_expiry_pass;
use mindmount_server::store::folder_versions::{self, FolderEnds, FolderPolicy};
use mindmount_server::store::history_policy::HistoryPolicy;
use mindmount_server::store::ids::TenantId;
use mindmount_server::store::object_queue::{queue_dropped, run_delete_pass_for_tenant};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use reqwest::Method;
use serde_json::json;

use super::folders::Racer;
use super::invariant::{self, Model, ViewEntry};
use super::write::same_minute;
use crate::common::{self, ADMIN_SCOPES, Actor, TestApp, clock, p};
use crate::folders::delete_folder;

/// The seeds every `cargo test` runs.
const FIXED_SEEDS: [u64; 5] = [1, 2, 3, 4, 5];
const STEPS: usize = 60;
/// `MINDMOUNT_HISTORY_SEEDS=<n>` runs `n` more seeds, from `FIRST_EXTRA_SEED` on.
const SEEDS_VAR: &str = "MINDMOUNT_HISTORY_SEEDS";
const FIRST_EXTRA_SEED: u64 = 6;
/// How many extra seeds run at once.
const EXTRA_SEEDS_AT_ONCE: usize = 4;
const SEED_LIMIT: Duration = Duration::from_secs(300);
/// How long a step waits for a request or a pass it expects to finish.
const REQUEST_LIMIT: Duration = Duration::from_secs(20);

/// The tenant's inline limit: content over it is stored in S3. Small, so the checks read
/// little.
const INLINE_LIMIT: usize = 16;
const LARGE_BYTES: usize = 40;
const DAY_MINUTES: i64 = 24 * 60;
/// A clock move after which a save starts a new version rather than merging.
const NEXT_MINUTE: i64 = 2;
const MAX_WINDOW_DAYS: u16 = 3;
const MAX_AGE_DAYS: i64 = 2;

/// The folders the driver uses: two at the top, two names below each, three levels deep.
const TOPS: [&str; 2] = ["/v", "/w"];
const SUBS: [&str; 2] = ["a", "b"];
const MAX_DIR_DEPTH: usize = 3;
const NAMES: [&str; 3] = ["x.md", "y.md", "z.bin"];
/// At most this many files below a changed anchor get a read recorded at the change.
const POLICY_READS: usize = 6;

const ROOT: &str = "root";
const ALICE: &str = "alice";

/// The three variants of `Step::TwoSessions`, as `Driver::two_sessions` names them.
const RACES: [&str; 3] = [
    "last reference race",
    "two last deletes",
    "create racing the last delete",
];

/// How many times each step kind (and each race variant) ran.
type Ran = BTreeMap<String, usize>;

/// The fixed seeds run side by side, and together they run every step kind and every race
/// variant at least once: a kind that never runs tests nothing, so its weight is raised
/// rather than the check dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixed_seeds_run_every_step_kind() {
    let runs = futures::future::join_all(FIXED_SEEDS.iter().map(|seed| run_seed(*seed))).await;
    let mut ran = Ran::new();
    for run in runs {
        for (kind, count) in run {
            *ran.entry(kind).or_default() += count;
        }
    }
    let expected = WEIGHTS
        .iter()
        .map(|(step, _)| format!("{step:?}"))
        .chain(RACES.iter().map(|race| (*race).to_owned()));
    let missing: Vec<String> = expected.filter(|kind| !ran.contains_key(kind)).collect();
    assert!(missing.is_empty(), "never ran: {missing:?}; ran: {ran:?}");
}

/// Runs `MINDMOUNT_HISTORY_SEEDS` more seeds; run it with `--ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs the seeds named by MINDMOUNT_HISTORY_SEEDS"]
async fn seeds_from_the_environment() {
    let Ok(raw) = std::env::var(SEEDS_VAR) else {
        return;
    };
    let count: u64 = raw
        .parse()
        .unwrap_or_else(|_| panic!("{SEEDS_VAR} must be a number, got {raw:?}"));
    let seeds: Vec<u64> = (FIRST_EXTRA_SEED..FIRST_EXTRA_SEED + count).collect();
    for group in seeds.chunks(EXTRA_SEEDS_AT_ONCE) {
        futures::future::join_all(group.iter().map(|seed| run_seed(*seed))).await;
    }
}

/// Runs one seed under `SEED_LIMIT` and answers what it ran; a failure names the seed and
/// lists its steps.
async fn run_seed(seed: u64) -> Ran {
    let log = Arc::new(Mutex::new(Vec::new()));
    let run = AssertUnwindSafe(drive(seed, Arc::clone(&log))).catch_unwind();
    let failure = match tokio::time::timeout(SEED_LIMIT, run).await {
        Ok(Ok(ran)) => return ran,
        Ok(Err(panic)) => panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default(),
        Err(_) => format!("timed out after {SEED_LIMIT:?}"),
    };
    let steps = log.lock().unwrap().join("\n");
    panic!("history seed {seed} failed: {failure}\nsteps:\n{steps}");
}

async fn drive(seed: u64, log: Arc<Mutex<Vec<String>>>) -> Ran {
    let app = TestApp::spawn().await;
    let settings = app
        .root()
        .request(Method::PUT, TENANT_SETTINGS)
        .json(&json!({ "inline_max_bytes": INLINE_LIMIT }))
        .send()
        .await
        .unwrap();
    assert_eq!(settings.status(), 200, "setting the inline limit");
    let tenant = app.tenant_id().await;
    let mut driver = Driver {
        app: &app,
        tenant,
        rng: StdRng::seed_from_u64(seed),
        world: World::default(),
        log,
        step: 0,
        writes: 0,
        ran: Ran::new(),
    };
    for step in 0..STEPS {
        driver.step = step;
        if step == 0 {
            let window = driver.rng.random_range(1..=MAX_WINDOW_DAYS);
            let touched = driver.policy("/v", Change::On(window)).await;
            driver.record(&touched).await;
        } else {
            driver.random_step().await;
        }
        invariant::check(&app, Some(&driver.world.model())).await;
    }
    driver.ran
}

// ---------------------------------------------------------------------------------------
// Paths

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(cut) => &path[..cut],
    }
}

fn name(path: &str) -> &str {
    &path[path.rfind('/').map_or(0, |cut| cut + 1)..]
}

/// Strictly below `root`.
fn under(path: &str, root: &str) -> bool {
    path.len() > root.len()
        && path.starts_with(root)
        && (root == "/" || path.as_bytes()[root.len()] == b'/')
}

fn at_or_under(path: &str, root: &str) -> bool {
    path == root || under(path, root)
}

/// The folders above `path`, the root first.
fn ancestors(path: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = path;
    while current != "/" {
        current = parent(current);
        chain.push(current.to_owned());
    }
    chain.reverse();
    chain
}

fn depth(path: &str) -> usize {
    path.matches('/').count()
}

fn rebase(path: &str, from: &str, to: &str) -> String {
    format!("{to}{}", &path[from.len()..])
}

fn dirs() -> Vec<String> {
    let mut all = Vec::new();
    for top in TOPS {
        all.push(top.to_owned());
        for a in SUBS {
            all.push(format!("{top}/{a}"));
            for b in SUBS {
                all.push(format!("{top}/{a}/{b}"));
            }
        }
    }
    all
}

fn file_paths() -> Vec<String> {
    dirs()
        .iter()
        .flat_map(|dir| NAMES.iter().map(move |name| format!("{dir}/{name}")))
        .collect()
}

// ---------------------------------------------------------------------------------------
// The model

/// A file's content as the driver wrote it; `key` names its S3 object when it is large.
#[derive(Debug, Clone)]
struct Content {
    bytes: Vec<u8>,
    key: Option<u32>,
}

#[derive(Debug)]
struct File {
    node: u32,
    content: Content,
    /// The file's newest version (`nodes.history_change_id`).
    pointer: Option<usize>,
    /// The moment of the file's newest change: a baseline is keyed by it.
    last_change: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    On(u16),
    Off,
}

#[derive(Debug, Clone)]
struct Anchor {
    id: u32,
    setting: Option<Setting>,
    since: Option<i64>,
    until: Option<i64>,
}

/// A path's effective policy when it is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Policy {
    anchor: u32,
    window: u16,
    since: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Create,
    Save,
    Restore,
    Move,
    Baseline,
    Delete,
}

#[derive(Debug)]
struct Version {
    node: u32,
    path: String,
    kind: Kind,
    /// `None` for a delete version.
    content: Option<Content>,
    start: i64,
    /// Orders the versions one request makes.
    seq: u64,
    superseded: Option<i64>,
    /// The clock (`World::aged`) when it ended: it expires `window` days later.
    ended_age: i64,
    window: u16,
    policy: u32,
    actor: &'static str,
    /// The clock period of its last save: a save merges only within one.
    epoch: u32,
    removed: bool,
}

#[derive(Debug)]
struct FolderRow {
    path: String,
    start: i64,
    superseded: Option<i64>,
    ended_age: i64,
    window: u16,
    policy: u32,
    removed: bool,
}

type Anchors = BTreeMap<String, Anchor>;

/// The nearest anchor at or above `path` that sets a policy, when it is on.
fn policy_in(anchors: &Anchors, path: &str) -> Option<Policy> {
    let mut chain = ancestors(path);
    chain.push(path.to_owned());
    chain
        .iter()
        .rev()
        .find_map(|step| {
            anchors
                .get(step)
                .and_then(|anchor| Some((anchor, anchor.setting?)))
        })
        .and_then(|(anchor, setting)| match setting {
            Setting::On(window) => Some(Policy {
                anchor: anchor.id,
                window,
                since: anchor.since.expect("an anchor that is on has a start"),
            }),
            Setting::Off => None,
        })
}

/// The policy `path` inherits from the anchors above it.
fn inherited_in(anchors: &Anchors, path: &str) -> Option<Policy> {
    let mut above = anchors.clone();
    above.remove(path);
    policy_in(&above, path)
}

/// The folders a change at some paths may start or end: those above the paths whose parent
/// is versioned, each once, with the first policy given for it.
#[derive(Default)]
struct Affected {
    seen: BTreeSet<String>,
    folders: Vec<(String, Policy)>,
}

impl Affected {
    fn add(&mut self, anchors: &Anchors, paths: &[String]) {
        for path in paths {
            for folder in ancestors(path) {
                if folder == "/" || self.seen.contains(&folder) {
                    continue;
                }
                let Some(policy) = policy_in(anchors, parent(&folder)) else {
                    continue;
                };
                self.seen.insert(folder.clone());
                self.folders.push((folder, policy));
            }
        }
    }
}

/// What a folder restore does, as the model plans it.
#[derive(Debug)]
enum FolderPlan {
    NotFound,
    Taken,
    Run {
        deletes: Vec<String>,
        writes: Vec<(String, usize)>,
        /// The path, the source version, and whether the source file comes back as itself.
        returns: Vec<(String, usize, bool)>,
    },
}

/// What a file restore does, as the model plans it.
#[derive(Debug)]
enum FilePlan {
    NotFound,
    Taken,
    InPlace(usize),
    Create { version: usize, undelete: bool },
}

#[derive(Debug, Clone, Copy)]
enum Change {
    On(u16),
    Off,
    Inherit,
    Remove,
}

#[derive(Default)]
struct World {
    files: BTreeMap<String, File>,
    anchors: Anchors,
    versions: Vec<Version>,
    folders: Vec<FolderRow>,
    /// Minutes the clock was moved back in all.
    aged: i64,
    epoch: u32,
    seq: u64,
    next_id: u32,
    /// The clock at each moment.
    change_age: BTreeMap<i64, i64>,
    /// Reads `?at=` checked after every step.
    reads: BTreeSet<(String, i64)>,
    /// Views `list?at=` checked after every step; cleared when an anchor changes, since a
    /// view's period depends on the anchors.
    views: BTreeSet<(String, i64)>,
}

impl World {
    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn at(&mut self, n: i64) {
        let aged = self.aged;
        self.change_age.entry(n).or_insert(aged);
    }

    fn policy(&self, path: &str) -> Option<Policy> {
        policy_in(&self.anchors, path)
    }

    /// Whether any file or anchor is below `folder`.
    fn live(&self, folder: &str) -> bool {
        self.files
            .keys()
            .chain(self.anchors.keys())
            .any(|path| under(path, folder))
    }

    fn file_of(&self, node: u32) -> Option<(&String, &File)> {
        self.files.iter().find(|(_, file)| file.node == node)
    }

    fn pointers(&self) -> BTreeSet<usize> {
        self.files
            .values()
            .filter_map(|file| file.pointer)
            .collect()
    }

    /// How many live files and versions hold `key`.
    fn key_refs(&self, key: u32) -> usize {
        let files = self
            .files
            .values()
            .filter(|file| file.content.key == Some(key))
            .count();
        let versions = self
            .versions
            .iter()
            .filter(|version| !version.removed)
            .filter(|version| version.content.as_ref().and_then(|c| c.key) == Some(key))
            .count();
        files + versions
    }

    /// The node's newest version started by moment `n`.
    fn newest(&self, node: u32, n: i64) -> Option<usize> {
        (0..self.versions.len())
            .filter(|i| {
                let version = &self.versions[*i];
                !version.removed && version.node == node && version.start <= n
            })
            .max_by_key(|i| (self.versions[*i].start, self.versions[*i].seq))
    }

    /// Whether version `i` is a file's state that still held at `n`.
    fn holds_at(&self, i: usize, n: i64) -> bool {
        let version = &self.versions[i];
        version.kind != Kind::Delete && version.superseded.is_none_or(|end| end > n)
    }

    /// The version that answers a read of `path` at moment `n` (spec 8).
    fn answer(&self, path: &str, n: i64) -> Option<usize> {
        let nodes: BTreeSet<u32> = self
            .versions
            .iter()
            .filter(|v| !v.removed && v.path == path && v.start <= n)
            .map(|v| v.node)
            .collect();
        nodes
            .into_iter()
            .filter_map(|node| self.newest(node, n))
            .filter(|i| self.versions[*i].path == path && self.holds_at(*i, n))
            .max_by_key(|i| (self.versions[*i].start, self.versions[*i].seq))
    }

    fn read(&self, path: &str, n: i64) -> Option<Vec<u8>> {
        let version = &self.versions[self.answer(path, n)?];
        version
            .content
            .as_ref()
            .map(|content| content.bytes.clone())
    }

    /// Every file below `folder` at `n`, by its answering version.
    fn files_at(&self, n: i64, keep: impl Fn(&str) -> bool) -> BTreeMap<String, usize> {
        let nodes: BTreeSet<u32> = self
            .versions
            .iter()
            .filter(|v| !v.removed && v.start <= n)
            .map(|v| v.node)
            .collect();
        nodes
            .into_iter()
            .filter_map(|node| self.newest(node, n))
            .filter(|i| self.holds_at(*i, n) && keep(&self.versions[*i].path))
            .map(|i| (self.versions[i].path.clone(), i))
            .collect()
    }

    fn folder_open_at(&self, row: &FolderRow, n: i64) -> bool {
        !row.removed && row.start <= n && row.superseded.is_none_or(|end| end > n)
    }

    /// The point-in-time view of `folder` at `n`: its files and folders, one level.
    fn view(&self, folder: &str, n: i64) -> BTreeSet<ViewEntry> {
        let files = self.files_at(n, |path| parent(path) == folder);
        let mut entries: BTreeSet<ViewEntry> = files
            .keys()
            .map(|path| (name(path).to_owned(), false))
            .collect();
        entries.extend(
            self.folders
                .iter()
                .filter(|row| parent(&row.path) == folder && self.folder_open_at(row, n))
                .map(|row| (name(&row.path).to_owned(), true)),
        );
        entries
    }

    fn model(&self) -> Model {
        let mut model = Model::default();
        for (path, n) in &self.reads {
            match self.read(path, *n) {
                Some(bytes) => model.holds(path, *n, bytes),
                None => model.ended(path, *n),
            }
        }
        for (folder, n) in &self.views {
            model.lists(folder, *n, self.view(folder, *n));
        }
        model
    }

    // -- versions and folder rows

    fn end_version(&mut self, i: usize, n: i64) {
        let aged = self.aged;
        let version = &mut self.versions[i];
        if version.superseded.is_none() {
            version.superseded = Some(n);
            version.ended_age = aged;
        }
    }

    /// A new version, which ends the file's previous newest one if that is still current.
    #[allow(clippy::too_many_arguments)]
    fn push_version(
        &mut self,
        node: u32,
        path: &str,
        kind: Kind,
        content: Option<Content>,
        policy: Policy,
        ends_at_start: bool,
        previous: Option<usize>,
        actor: &'static str,
        n: i64,
    ) -> usize {
        if let Some(previous) = previous {
            self.end_version(previous, n);
        }
        self.seq += 1;
        self.versions.push(Version {
            node,
            path: path.to_owned(),
            kind,
            content,
            start: n,
            seq: self.seq,
            superseded: ends_at_start.then_some(n),
            ended_age: self.aged,
            window: policy.window,
            policy: policy.anchor,
            actor,
            epoch: self.epoch,
            removed: false,
        });
        self.versions.len() - 1
    }

    /// Ends the newest version of the file at `path` and clears its pointer: a change of a
    /// file whose folder is not versioned now.
    fn end_newest(&mut self, path: &str, n: i64) {
        let pointer = self
            .files
            .get_mut(path)
            .and_then(|file| file.pointer.take());
        if let Some(i) = pointer {
            self.end_version(i, n);
        }
    }

    /// Starts each affected folder with an entry and no open row, ends each open one with no
    /// entry.
    fn reconcile(&mut self, folders: Vec<(String, Policy)>, n: i64) {
        for (folder, policy) in folders {
            let live = self.live(&folder);
            let open = self
                .folders
                .iter()
                .position(|row| !row.removed && row.path == folder && row.superseded.is_none());
            match (live, open) {
                (true, None) => self.folders.push(FolderRow {
                    path: folder,
                    start: n,
                    superseded: None,
                    ended_age: self.aged,
                    window: policy.window,
                    policy: policy.anchor,
                    removed: false,
                }),
                (false, Some(i)) => {
                    self.folders[i].superseded = Some(n);
                    self.folders[i].ended_age = self.aged;
                }
                _ => {}
            }
        }
    }

    fn merges(&self, i: usize, actor: &str) -> bool {
        let version = &self.versions[i];
        !version.removed
            && version.kind == Kind::Save
            && version.superseded.is_none()
            && version.actor == actor
            && version.epoch == self.epoch
    }

    /// Whether a save of `path` by `actor` now could merge into its newest version.
    fn may_merge(&self, path: &str, actor: &str) -> bool {
        self.policy(path).is_some()
            && self
                .files
                .get(path)
                .and_then(|file| file.pointer)
                .is_some_and(|i| self.merges(i, actor))
    }

    // -- changes

    fn save(&mut self, path: &str, content: Content, actor: &'static str, n: i64) {
        self.at(n);
        let policy = self.policy(path);
        let Some(file) = self.files.get_mut(path) else {
            let node = self.id();
            let pointer = policy.map(|policy| {
                let copy = Some(content.clone());
                self.push_version(
                    node,
                    path,
                    Kind::Create,
                    copy,
                    policy,
                    false,
                    None,
                    actor,
                    n,
                )
            });
            self.files.insert(
                path.to_owned(),
                File {
                    node,
                    content,
                    pointer,
                    last_change: n,
                },
            );
            let mut affected = Affected::default();
            affected.add(&self.anchors, &[path.to_owned()]);
            self.reconcile(affected.folders, n);
            return;
        };
        let same = file.content.bytes == content.bytes;
        file.content = content.clone();
        file.last_change = n;
        let (node, pointer) = (file.node, file.pointer);
        match policy {
            Some(_) if same => {}
            Some(policy) => {
                if let Some(i) = pointer.filter(|i| self.merges(*i, actor)) {
                    self.versions[i].content = Some(content);
                    self.versions[i].epoch = self.epoch;
                    return;
                }
                let i = self.push_version(
                    node,
                    path,
                    Kind::Save,
                    Some(content),
                    policy,
                    false,
                    pointer,
                    actor,
                    n,
                );
                self.files.get_mut(path).unwrap().pointer = Some(i);
            }
            None => self.end_newest(path, n),
        }
    }

    /// Deletes the file at `root`, or the folder and everything under it.
    fn delete(&mut self, root: &str, n: i64) {
        self.at(n);
        let before = self.anchors.clone();
        let files: Vec<String> = self
            .files
            .keys()
            .filter(|path| at_or_under(path, root))
            .cloned()
            .collect();
        let anchors: Vec<String> = self
            .anchors
            .keys()
            .filter(|path| at_or_under(path, root))
            .cloned()
            .collect();
        for path in &files {
            let file = self.files.remove(path).unwrap();
            match policy_in(&before, path) {
                Some(policy) => {
                    self.push_version(
                        file.node,
                        path,
                        Kind::Delete,
                        None,
                        policy,
                        true,
                        file.pointer,
                        ROOT,
                        n,
                    );
                }
                None => {
                    if let Some(i) = file.pointer {
                        self.end_version(i, n);
                    }
                }
            }
        }
        for path in &anchors {
            self.anchors.remove(path);
        }
        let mut paths: Vec<String> = files.into_iter().chain(anchors).collect();
        paths.push(root.to_owned());
        let mut affected = Affected::default();
        affected.add(&before, &paths);
        self.reconcile(affected.folders, n);
    }

    /// Moves the file or folder at `from` to `to`, anchors inside included.
    fn move_path(&mut self, from: &str, to: &str, n: i64) {
        self.at(n);
        let before = self.anchors.clone();
        let moved_anchors: Vec<String> = before
            .keys()
            .filter(|path| at_or_under(path, from))
            .cloned()
            .collect();
        let mut after = before.clone();
        for path in &moved_anchors {
            let anchor = after.remove(path).unwrap();
            after.insert(rebase(path, from, to), anchor);
        }
        let moved_files: Vec<String> = self
            .files
            .keys()
            .filter(|path| at_or_under(path, from))
            .cloned()
            .collect();
        for old in &moved_files {
            let new = rebase(old, from, to);
            let mut file = self.files.remove(old).unwrap();
            let content = Some(file.content.clone());
            match (policy_in(&after, &new), policy_in(&before, old)) {
                (Some(policy), _) => {
                    let i = self.push_version(
                        file.node,
                        &new,
                        Kind::Move,
                        content,
                        policy,
                        false,
                        file.pointer,
                        ROOT,
                        n,
                    );
                    file.pointer = Some(i);
                }
                (None, Some(policy)) => {
                    let i = self.push_version(
                        file.node,
                        &new,
                        Kind::Move,
                        content,
                        policy,
                        true,
                        file.pointer,
                        ROOT,
                        n,
                    );
                    file.pointer = Some(i);
                }
                // Spec 8: a version answers only while its state still held; the file is
                // no longer at the version's path.
                (None, None) => {
                    if let Some(i) = file.pointer.take() {
                        self.end_version(i, n);
                    }
                }
            }
            file.last_change = n;
            self.files.insert(new, file);
        }
        self.anchors = after;
        let mut old_paths: Vec<String> =
            moved_files.iter().chain(&moved_anchors).cloned().collect();
        old_paths.push(from.to_owned());
        let mut new_paths: Vec<String> = old_paths
            .iter()
            .map(|path| rebase(path, from, to))
            .collect();
        new_paths.push(to.to_owned());
        let mut affected = Affected::default();
        affected.add(&before, &old_paths);
        affected.add(&self.anchors, &new_paths);
        self.reconcile(affected.folders, n);
    }

    /// Writes a version's content over the live file at `path`, as a restore.
    fn write_restored(&mut self, path: &str, content: Content, n: i64) {
        let policy = self.policy(path);
        let file = self.files.get_mut(path).unwrap();
        let same = file.content.bytes == content.bytes;
        file.content = content.clone();
        file.last_change = n;
        let (node, pointer) = (file.node, file.pointer);
        match policy {
            Some(_) if same => {}
            Some(policy) => {
                let i = self.push_version(
                    node,
                    path,
                    Kind::Restore,
                    Some(content),
                    policy,
                    false,
                    pointer,
                    ROOT,
                    n,
                );
                self.files.get_mut(path).unwrap().pointer = Some(i);
            }
            None => self.end_newest(path, n),
        }
    }

    /// Brings a version's content back at the free `path`: as the source file itself when it
    /// is gone (`node`), else as a new file.
    fn return_restored(&mut self, path: &str, content: Content, node: Option<u32>, n: i64) {
        let node = node.unwrap_or_else(|| self.id());
        let pointer = self.policy(path).map(|policy| {
            let copy = Some(content.clone());
            self.push_version(
                node,
                path,
                Kind::Restore,
                copy,
                policy,
                false,
                None,
                ROOT,
                n,
            )
        });
        self.files.insert(
            path.to_owned(),
            File {
                node,
                content,
                pointer,
                last_change: n,
            },
        );
    }

    fn plan_file_restore(&self, source: &str, at: i64, to: &str, overwrite: bool) -> FilePlan {
        let Some(version) = self.answer(source, at) else {
            return FilePlan::NotFound;
        };
        let node = self.versions[version].node;
        match self.files.get(to) {
            Some(file) if file.node != node && !overwrite => FilePlan::Taken,
            Some(_) => FilePlan::InPlace(version),
            None => FilePlan::Create {
                version,
                undelete: self.file_of(node).is_none(),
            },
        }
    }

    fn restore_file(&mut self, plan: &FilePlan, to: &str, n: i64) {
        self.at(n);
        let content = |world: &Self, i: usize| world.versions[i].content.clone().unwrap();
        match *plan {
            FilePlan::InPlace(version) => self.write_restored(to, content(self, version), n),
            FilePlan::Create { version, undelete } => {
                let node = undelete.then_some(self.versions[version].node);
                self.return_restored(to, content(self, version), node, n);
                let mut affected = Affected::default();
                affected.add(&self.anchors, &[to.to_owned()]);
                self.reconcile(affected.folders, n);
            }
            FilePlan::NotFound | FilePlan::Taken => {}
        }
    }

    /// The folder restore of `folder` at `at` as the server plans it (spec 9, "Folder").
    fn plan_folder_restore(&self, folder: &str, at: i64) -> FolderPlan {
        let was_folder = folder == "/"
            || self
                .folders
                .iter()
                .any(|row| row.path == folder && self.folder_open_at(row, at));
        let is_folder = self.anchors.contains_key(folder) || self.live(folder);
        if !was_folder && !is_folder {
            return FolderPlan::NotFound;
        }
        let view = self.files_at(at, |path| under(path, folder));
        if view.is_empty() && !was_folder {
            return FolderPlan::NotFound;
        }
        let deletes: Vec<String> = self
            .files
            .keys()
            .filter(|path| under(path, folder) && !view.contains_key(*path))
            .filter(|path| self.policy(path).is_some())
            .cloned()
            .collect();
        let deleted_nodes: BTreeSet<u32> =
            deletes.iter().map(|path| self.files[path].node).collect();
        let stays = |path: &str| !deletes.iter().any(|deleted| deleted == path);
        let mut writes = Vec::new();
        let mut returns = Vec::new();
        for (path, version) in &view {
            let content = self.versions[*version].content.as_ref().unwrap();
            if let Some(file) = self.files.get(path) {
                if file.content.bytes == content.bytes {
                    continue;
                }
                if self.policy(path).is_none() {
                    return FolderPlan::Taken;
                }
                writes.push((path.clone(), *version));
                continue;
            }
            if self.anchors.contains_key(path) {
                return FolderPlan::Taken;
            }
            let below = self
                .files
                .keys()
                .chain(self.anchors.keys())
                .any(|other| under(other, path) && stays(other));
            let above = ancestors(path)
                .iter()
                .any(|step| under(step, folder) && self.files.contains_key(step) && stays(step));
            if below || above {
                return FolderPlan::Taken;
            }
            let node = self.versions[*version].node;
            let undelete = self.file_of(node).is_none() || deleted_nodes.contains(&node);
            returns.push((path.clone(), *version, undelete));
        }
        FolderPlan::Run {
            deletes,
            writes,
            returns,
        }
    }

    fn restore_folder(&mut self, plan: &FolderPlan, n: i64) {
        self.at(n);
        let FolderPlan::Run {
            deletes,
            writes,
            returns,
        } = plan
        else {
            return;
        };
        for path in deletes {
            let file = self.files.remove(path).unwrap();
            let policy = self.policy(path).unwrap();
            self.push_version(
                file.node,
                path,
                Kind::Delete,
                None,
                policy,
                true,
                file.pointer,
                ROOT,
                n,
            );
        }
        for (path, version) in writes {
            let content = self.versions[*version].content.clone().unwrap();
            self.write_restored(path, content, n);
        }
        for (path, version, undelete) in returns {
            let content = self.versions[*version].content.clone().unwrap();
            let node = undelete.then_some(self.versions[*version].node);
            self.return_restored(path, content, node, n);
        }
        let paths: Vec<String> = deletes
            .iter()
            .cloned()
            .chain(returns.iter().map(|(path, ..)| path.clone()))
            .collect();
        let mut affected = Affected::default();
        affected.add(&self.anchors, &paths);
        self.reconcile(affected.folders, n);
    }

    /// A policy change at the anchor `path` (spec 4).
    fn change_policy(&mut self, path: &str, change: Change, n: i64) {
        self.at(n);
        let before_anchors = self.anchors.clone();
        let before = policy_in(&before_anchors, path);
        let inherited = inherited_in(&before_anchors, path);
        let stamped = self
            .anchors
            .get(path)
            .is_some_and(|anchor| anchor.since.is_some() || anchor.until.is_some());
        let setting = match change {
            Change::On(window) => Some(Some(Setting::On(window))),
            Change::Off => Some(Some(Setting::Off)),
            Change::Inherit => Some(None),
            Change::Remove if stamped => Some(None),
            Change::Remove => None,
        };
        let mut entry = Affected::default();
        let after = match setting {
            Some(setting) => {
                if !self.anchors.contains_key(path) {
                    let id = self.id();
                    let anchor = Anchor {
                        id,
                        setting: None,
                        since: None,
                        until: None,
                    };
                    self.anchors.insert(path.to_owned(), anchor);
                    entry.add(&before_anchors, &[path.to_owned()]);
                }
                let after_on = match setting {
                    Some(Setting::On(_)) => true,
                    Some(Setting::Off) => false,
                    None => inherited.is_some(),
                };
                let anchor = self.anchors.get_mut(path).unwrap();
                match (before, after_on) {
                    (None, true) => (anchor.since, anchor.until) = (Some(n), None),
                    (Some(before), false) => {
                        (anchor.since, anchor.until) = (Some(before.since), Some(n));
                    }
                    (Some(before), true) if matches!(setting, Some(Setting::On(_))) => {
                        (anchor.since, anchor.until) = (Some(before.since), None);
                    }
                    _ => {}
                }
                anchor.setting = setting;
                match setting {
                    Some(Setting::On(window)) => Some(Policy {
                        anchor: anchor.id,
                        window,
                        since: anchor.since.unwrap(),
                    }),
                    Some(Setting::Off) => None,
                    None => inherited,
                }
            }
            None => {
                self.anchors.remove(path);
                entry.add(&before_anchors, &[path.to_owned()]);
                inherited
            }
        };
        if let (None, Some(after)) = (before, after) {
            self.version_newly_governed(path, &before_anchors, after);
        }
        self.reconcile(entry.folders, n);
        if let (None, Some(after)) = (before, after) {
            let region = self.region_folders(path, after);
            self.reconcile(region, n);
        }
        let own = self.anchors.get(path).map(|anchor| anchor.id);
        if let (Some(before), Some(after)) = (before, after)
            && Some(before.anchor) == own
            && Some(after.anchor) == own
            && before.window != after.window
        {
            self.change_window(after.anchor, after.window);
        }
    }

    /// Resumes or baselines every file below `anchor` that its change made versioned.
    fn version_newly_governed(&mut self, anchor: &str, before: &Anchors, policy: Policy) {
        let paths: Vec<String> = self
            .files
            .keys()
            .filter(|path| under(path, anchor))
            .filter(|path| policy_in(before, path).is_none() && self.policy(path).is_some())
            .cloned()
            .collect();
        for path in paths {
            let file = &self.files[&path];
            let (node, last_change, pointer) = (file.node, file.last_change, file.pointer);
            let content = file.content.clone();
            if let Some(i) = pointer.filter(|i| self.versions[*i].start == last_change) {
                let version = &mut self.versions[i];
                version.superseded = None;
                version.window = policy.window;
                version.policy = policy.anchor;
                continue;
            }
            if let Some(i) = pointer
                && self.versions[i].superseded.is_none()
            {
                self.versions[i].superseded = Some(last_change);
                self.versions[i].ended_age = self.change_age[&last_change];
            }
            self.seq += 1;
            self.versions.push(Version {
                node,
                path: path.clone(),
                kind: Kind::Baseline,
                content: Some(content),
                start: last_change,
                seq: self.seq,
                superseded: None,
                ended_age: 0,
                window: policy.window,
                policy: policy.anchor,
                actor: ROOT,
                epoch: self.epoch,
                removed: false,
            });
            self.files.get_mut(&path).unwrap().pointer = Some(self.versions.len() - 1);
        }
    }

    /// The folders whose parent a turn-on at `anchor` made versioned: those above entries
    /// below the anchor, and those with an open row left from an earlier period.
    fn region_folders(&self, anchor: &str, policy: Policy) -> Vec<(String, Policy)> {
        let nested: Vec<&String> = self
            .anchors
            .iter()
            .filter(|(path, a)| under(path, anchor) && a.setting.is_some())
            .map(|(path, _)| path)
            .collect();
        let governs = |path: &str| {
            at_or_under(path, anchor) && !nested.iter().any(|inner| at_or_under(path, inner))
        };
        let mut folders: BTreeSet<String> = self
            .files
            .keys()
            .chain(self.anchors.keys())
            .filter(|path| under(path, anchor))
            .flat_map(|path| ancestors(path))
            .filter(|folder| under(folder, anchor))
            .collect();
        folders.extend(
            self.folders
                .iter()
                .filter(|row| !row.removed && row.superseded.is_none() && under(&row.path, anchor))
                .map(|row| row.path.clone()),
        );
        folders
            .into_iter()
            .filter(|folder| governs(parent(folder)))
            .map(|folder| (folder, policy))
            .collect()
    }

    fn change_window(&mut self, anchor: u32, window: u16) {
        let change_age = &self.change_age;
        for version in self.versions.iter_mut().filter(|v| v.policy == anchor) {
            version.window = window;
            if let Some(end) = version.superseded {
                version.ended_age = change_age[&end];
            }
        }
        for row in self.folders.iter_mut().filter(|row| row.policy == anchor) {
            row.window = window;
            if let Some(end) = row.superseded {
                row.ended_age = change_age[&end];
            }
        }
    }

    /// The expiry pass: what it removes, versions and folder rows.
    fn expire(&mut self) -> (u64, u64) {
        let aged = self.aged;
        let expired = |superseded: Option<i64>, ended_age: i64, window: u16| {
            superseded.is_some() && aged - ended_age >= i64::from(window) * DAY_MINUTES
        };
        let mut versions = 0;
        for i in 0..self.versions.len() {
            let v = &self.versions[i];
            if v.removed || !expired(v.superseded, v.ended_age, v.window) {
                continue;
            }
            self.remove_version(i);
            versions += 1;
        }
        let mut rows = 0;
        for row in &mut self.folders {
            if !row.removed && expired(row.superseded, row.ended_age, row.window) {
                row.removed = true;
                rows += 1;
            }
        }
        (versions, rows)
    }

    fn remove_version(&mut self, i: usize) {
        self.versions[i].removed = true;
        for file in self.files.values_mut() {
            if file.pointer == Some(i) {
                file.pointer = None;
            }
        }
    }

    /// A purge of `root`'s past: what it removes, versions and their bytes.
    fn purge(&mut self, root: &str, before: Option<i64>) -> (u64, u64) {
        let pointers = self.pointers();
        let current: BTreeMap<u32, &String> = self
            .files
            .iter()
            .map(|(path, file)| (file.node, path))
            .collect();
        let chosen: Vec<usize> = (0..self.versions.len())
            .filter(|i| {
                let v = &self.versions[*i];
                let here = at_or_under(&v.path, root)
                    || current
                        .get(&v.node)
                        .is_some_and(|path| at_or_under(path, root));
                !v.removed
                    && here
                    && before.is_none_or(|bound| v.start < bound)
                    && !pointers.contains(i)
            })
            .collect();
        let bytes = chosen
            .iter()
            .filter_map(|i| self.versions[*i].content.as_ref())
            .map(|content| content.bytes.len() as u64)
            .sum();
        for i in &chosen {
            self.remove_version(*i);
        }
        for row in &mut self.folders {
            let here = at_or_under(parent(&row.path), root) || row.path == root;
            if !row.removed
                && row.superseded.is_some()
                && here
                && before.is_none_or(|bound| row.start < bound)
            {
                row.removed = true;
            }
        }
        (chosen.len() as u64, bytes)
    }

    /// An owner session deleted the file at `path` as of `ending`, its own delete change, out
    /// of band: its row went and its current version ended, with no delete version. The
    /// session commits everything at once, so `ending` is a moment like a request's last
    /// change.
    fn racer_delete(&mut self, path: &str, ending: i64) {
        self.at(ending);
        let file = self.files.remove(path).unwrap();
        for i in 0..self.versions.len() {
            if !self.versions[i].removed && self.versions[i].node == file.node {
                self.end_version(i, ending);
            }
        }
    }

    fn racer_end_folder(&mut self, folder: &str, ending: i64) {
        let aged = self.aged;
        for row in &mut self.folders {
            if !row.removed && row.path == folder && row.superseded.is_none() {
                row.superseded = Some(ending);
                row.ended_age = aged;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// The driver

#[derive(Debug, Clone, Copy)]
enum Step {
    SaveSmall,
    SaveLarge,
    SameHash,
    MergeSameActor,
    PairOtherActor,
    NewFolder,
    MoveFile,
    RenameOver,
    MoveFolder,
    DeleteFile,
    DeleteFolder,
    RestoreHere,
    RestoreElsewhere,
    RestoreFolder,
    On,
    Off,
    Inherit,
    Remove,
    Window,
    AgeDays,
    AgeMinutes,
    Expire,
    PurgeBefore,
    PurgePath,
    DeleteWorker,
    TwoSessions,
}

const WEIGHTS: [(Step, u32); 26] = [
    (Step::SaveSmall, 12),
    (Step::SaveLarge, 5),
    (Step::SameHash, 3),
    (Step::MergeSameActor, 4),
    (Step::PairOtherActor, 4),
    (Step::NewFolder, 3),
    (Step::MoveFile, 7),
    (Step::RenameOver, 5),
    (Step::MoveFolder, 3),
    (Step::DeleteFile, 5),
    (Step::DeleteFolder, 2),
    (Step::RestoreHere, 5),
    (Step::RestoreElsewhere, 3),
    (Step::RestoreFolder, 4),
    (Step::On, 5),
    (Step::Off, 2),
    (Step::Inherit, 1),
    (Step::Remove, 2),
    (Step::Window, 2),
    (Step::AgeDays, 3),
    (Step::AgeMinutes, 2),
    (Step::Expire, 3),
    (Step::PurgeBefore, 1),
    (Step::PurgePath, 2),
    (Step::DeleteWorker, 1),
    (Step::TwoSessions, 11),
];

struct Driver<'a> {
    app: &'a TestApp,
    tenant: TenantId,
    rng: StdRng,
    world: World,
    log: Arc<Mutex<Vec<String>>>,
    step: usize,
    /// Content written so far; each write's content is new.
    writes: u32,
    /// What ran, by step kind and race variant.
    ran: Ran,
}

/// The file paths a step changed: each gets a read recorded at the step's moment, and its
/// folder a view.
type Touched = Vec<String>;

impl Driver<'_> {
    fn note(&self, what: String) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{:>2}: {what}", self.step));
    }

    async fn latest(&self) -> i64 {
        sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM changes WHERE tenant_id = $1")
            .bind(self.tenant)
            .fetch_one(self.app.owner_pool().await)
            .await
            .unwrap()
    }

    fn actor(&self, actor: &str) -> Actor<'_> {
        match actor {
            ROOT => self.app.root(),
            other => self.app.user(other).scope(ADMIN_SCOPES),
        }
    }

    fn count(&mut self, kind: String) {
        *self.ran.entry(kind).or_default() += 1;
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        items.choose(&mut self.rng).cloned()
    }

    fn small(&mut self) -> Content {
        self.writes += 1;
        Content {
            bytes: format!("s{}", self.writes).into_bytes(),
            key: None,
        }
    }

    fn large(&mut self) -> Content {
        self.writes += 1;
        let fill = u8::try_from(self.writes % 251).unwrap();
        Content {
            bytes: vec![fill; LARGE_BYTES],
            key: Some(self.world.id()),
        }
    }

    fn existing_files(&self) -> Vec<String> {
        self.world.files.keys().cloned().collect()
    }

    fn free_files(&self) -> Vec<String> {
        file_paths()
            .into_iter()
            .filter(|path| !self.world.files.contains_key(path))
            .collect()
    }

    /// Folders that exist now: an anchor, or entries below.
    fn existing_folders(&self) -> Vec<String> {
        dirs()
            .into_iter()
            .filter(|dir| self.world.anchors.contains_key(dir) || self.world.live(dir))
            .collect()
    }

    async fn random_step(&mut self) {
        let total: u32 = WEIGHTS.iter().map(|(_, weight)| weight).sum();
        loop {
            let mut roll = self.rng.random_range(0..total);
            let step = WEIGHTS
                .iter()
                .find(|(_, weight)| {
                    let hit = roll < *weight;
                    roll = roll.saturating_sub(*weight);
                    hit
                })
                .map(|(step, _)| *step)
                .unwrap();
            if let Some(touched) = self.run(step).await {
                self.count(format!("{step:?}"));
                self.record(&touched).await;
                return;
            }
        }
    }

    /// Runs `step`; `None` when it does not apply now.
    async fn run(&mut self, step: Step) -> Option<Touched> {
        match step {
            Step::SaveSmall => self.save_step(false).await,
            Step::SaveLarge => self.save_step(true).await,
            Step::SameHash => self.same_hash().await,
            Step::MergeSameActor => self.pair(ROOT).await,
            Step::PairOtherActor => self.pair(ALICE).await,
            Step::NewFolder => self.new_folder().await,
            Step::MoveFile => self.move_file().await,
            Step::RenameOver => self.rename_over().await,
            Step::MoveFolder => self.move_folder().await,
            Step::DeleteFile => self.delete_file().await,
            Step::DeleteFolder => self.delete_folder().await,
            Step::RestoreHere => self.restore_here().await,
            Step::RestoreElsewhere => self.restore_elsewhere().await,
            Step::RestoreFolder => self.restore_folder().await,
            Step::On => {
                let dir = self.pick(&dirs())?;
                let window = self.rng.random_range(1..=MAX_WINDOW_DAYS);
                Some(self.policy(&dir, Change::On(window)).await)
            }
            Step::Off => {
                let dir = self.pick(&dirs())?;
                Some(self.policy(&dir, Change::Off).await)
            }
            Step::Inherit => {
                let anchors: Vec<String> = self.world.anchors.keys().cloned().collect();
                let dir = self.pick(&anchors)?;
                Some(self.policy(&dir, Change::Inherit).await)
            }
            Step::Remove => {
                let anchors: Vec<String> = self.world.anchors.keys().cloned().collect();
                let dir = self.pick(&anchors)?;
                Some(self.policy(&dir, Change::Remove).await)
            }
            Step::Window => {
                let on: Vec<(String, u16)> = self
                    .world
                    .anchors
                    .iter()
                    .filter_map(|(path, anchor)| match anchor.setting {
                        Some(Setting::On(window)) => Some((path.clone(), window)),
                        _ => None,
                    })
                    .collect();
                let (dir, window) = self.pick(&on)?;
                let other = window % MAX_WINDOW_DAYS + 1;
                Some(self.policy(&dir, Change::On(other)).await)
            }
            Step::AgeDays => {
                let days = self.rng.random_range(1..=MAX_AGE_DAYS);
                self.note(format!("clock {days} days on"));
                self.age(days * DAY_MINUTES).await;
                Some(Vec::new())
            }
            Step::AgeMinutes => {
                self.note(format!("clock {NEXT_MINUTE} minutes on"));
                self.age(NEXT_MINUTE).await;
                Some(Vec::new())
            }
            Step::Expire => Some(self.expire().await),
            Step::PurgeBefore => self.purge_before().await,
            Step::PurgePath => self.purge_path().await,
            Step::DeleteWorker => {
                self.note("delete worker pass".into());
                let pass = tokio::time::timeout(
                    REQUEST_LIMIT,
                    run_delete_pass_for_tenant(&self.app.state, self.tenant),
                )
                .await
                .expect("the delete pass finishes")
                .unwrap();
                assert_eq!(pass.failed, 0, "{pass:?}");
                Some(Vec::new())
            }
            Step::TwoSessions => self.two_sessions().await,
        }
    }

    /// Records a read of each touched path at the step's moment, a view of its folder when
    /// that folder is versioned now, and checks the live files there.
    async fn record(&mut self, touched: &Touched) {
        let n = self.latest().await;
        self.world.at(n);
        for path in touched {
            self.world.reads.insert((path.clone(), n));
            let folder = parent(path);
            if folder != "/" && self.world.policy(folder).is_some() {
                self.world.views.insert((folder.to_owned(), n));
            }
            self.check_live(path).await;
        }
    }

    async fn check_live(&self, path: &str) {
        let response = self.app.root().get_file(path).await;
        let status = response.status().as_u16();
        let body = response.bytes().await.unwrap();
        match self.world.files.get(path) {
            Some(file) => assert_eq!(
                (status, body.as_ref()),
                (200, file.content.bytes.as_slice()),
                "live {path}"
            ),
            None => assert_eq!(status, 404, "live {path}: {body:?}"),
        }
    }

    async fn age(&mut self, minutes: i64) {
        clock::age(self.app, minutes).await;
        self.world.aged += minutes;
        self.world.epoch += 1;
    }

    /// Moves the clock when a save by `actor` could merge, so the save starts a version.
    async fn no_merge(&mut self, path: &str, actor: &str) {
        if self.world.may_merge(path, actor) {
            self.note(format!(
                "clock {NEXT_MINUTE} minutes on, so the next save does not merge"
            ));
            self.age(NEXT_MINUTE).await;
        }
    }

    async fn put(&mut self, path: &str, content: Content, actor: &'static str) {
        let builder = self
            .actor(actor)
            .request(Method::PUT, &Actor::file_url(path));
        let response = match content.key {
            Some(_) => builder.body(content.bytes.clone()),
            None => builder
                .header("content-type", "text/markdown")
                .body(content.bytes.clone()),
        }
        .send()
        .await
        .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "save {path}: {status} {text}");
        let n = self.latest().await;
        self.world.save(path, content, actor, n);
    }

    fn describe(content: &Content) -> String {
        match content.key {
            Some(_) => format!("large({})", content.bytes[0]),
            None => String::from_utf8_lossy(&content.bytes).into_owned(),
        }
    }

    async fn save_step(&mut self, large: bool) -> Option<Touched> {
        let existing = self.existing_files();
        let path = if !existing.is_empty() && self.rng.random_bool(0.7) {
            self.pick(&existing)?
        } else {
            self.pick(&file_paths())?
        };
        let content = if large { self.large() } else { self.small() };
        self.note(format!("save {path} {}", Self::describe(&content)));
        self.no_merge(&path, ROOT).await;
        self.put(&path, content, ROOT).await;
        Some(vec![path])
    }

    async fn same_hash(&mut self) -> Option<Touched> {
        let path = self.pick(&self.existing_files())?;
        let mut content = self.world.files[&path].content.clone();
        if content.key.is_some() {
            content.key = Some(self.world.id());
        }
        self.note(format!("save {path} again with the same content"));
        self.put(&path, content, ROOT).await;
        Some(vec![path])
    }

    /// Two saves of one file in one minute: by root twice (they merge when the file is
    /// versioned), or by root and then `second`.
    async fn pair(&mut self, second: &'static str) -> Option<Touched> {
        let versioned: Vec<String> = self
            .world
            .files
            .keys()
            .filter(|path| self.world.policy(path).is_some())
            .cloned()
            .collect();
        let path = self.pick(&versioned)?;
        let first = self.small();
        let then = if self.rng.random_bool(0.5) {
            self.large()
        } else {
            self.small()
        };
        self.note(format!(
            "save {path} {} as root, then {} as {second}, in one minute",
            Self::describe(&first),
            Self::describe(&then)
        ));
        self.no_merge(&path, ROOT).await;
        same_minute(self.app).await;
        // The pair must share a minute: the invariant is checked after it, not between.
        self.put(&path, first, ROOT).await;
        let between = self.latest().await;
        self.world.reads.insert((path.clone(), between));
        self.put(&path, then, second).await;
        Some(vec![path])
    }

    async fn new_folder(&mut self) -> Option<Touched> {
        let fresh: Vec<String> = file_paths()
            .into_iter()
            .filter(|path| {
                let folder = parent(path);
                !self.world.live(folder) && !self.world.anchors.contains_key(folder)
            })
            .collect();
        let path = self.pick(&fresh)?;
        let content = self.small();
        self.note(format!(
            "save {path} {}: the first file in its folder",
            Self::describe(&content)
        ));
        self.put(&path, content, ROOT).await;
        Some(vec![path])
    }

    async fn move_request(&self, from: &str, to: &str, overwrite: bool) {
        let request = MoveRequest {
            from: p(from),
            to: p(to),
            overwrite,
            target_if_match: None,
            executable: None,
        };
        let response = self.app.root().move_path(&request).await;
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, 200, "move {from} to {to}: {text}");
    }

    async fn move_file(&mut self) -> Option<Touched> {
        let from = self.pick(&self.existing_files())?;
        let to = self.pick(&self.free_files())?;
        self.note(format!("move {from} to {to}"));
        self.move_request(&from, &to, false).await;
        let n = self.latest().await;
        self.world.move_path(&from, &to, n);
        Some(vec![from, to])
    }

    /// A file renamed over another: a save of the one replaced, then a delete of the one moved.
    async fn rename_over(&mut self) -> Option<Touched> {
        let from = self.pick(&self.existing_files())?;
        let others: Vec<String> = self
            .existing_files()
            .into_iter()
            .filter(|path| *path != from)
            .collect();
        let to = self.pick(&others)?;
        self.note(format!("rename {from} over {to}"));
        self.no_merge(&to, ROOT).await;
        self.move_request(&from, &to, true).await;
        let saved: i64 = sqlx::query_scalar(
            "SELECT max(id) FROM changes WHERE tenant_id = $1 AND path = $2 AND op = 'write'",
        )
        .bind(self.tenant)
        .bind(&to)
        .fetch_one(self.app.owner_pool().await)
        .await
        .unwrap();
        let content = self.world.files[&from].content.clone();
        self.world.save(&to, content, ROOT, saved);
        let deleted = self.latest().await;
        self.world.delete(&from, deleted);
        Some(vec![from, to])
    }

    /// How many levels the entries below `folder` reach.
    fn reach(&self, folder: &str) -> usize {
        let files = self
            .world
            .files
            .keys()
            .filter(|path| under(path, folder))
            .map(|path| depth(parent(path)) - depth(folder));
        let anchors = self
            .world
            .anchors
            .keys()
            .filter(|path| under(path, folder))
            .map(|path| depth(path) - depth(folder));
        files.chain(anchors).max().unwrap_or(0)
    }

    async fn move_folder(&mut self) -> Option<Touched> {
        let from = self.pick(&self.existing_folders())?;
        let reach = self.reach(&from);
        let targets: Vec<String> = dirs()
            .into_iter()
            .filter(|dir| {
                !self.world.live(dir)
                    && !self.world.anchors.contains_key(dir)
                    && !at_or_under(dir, &from)
                    && depth(dir) + reach <= MAX_DIR_DEPTH
            })
            .collect();
        let to = self.pick(&targets)?;
        let old: Vec<String> = self
            .world
            .files
            .keys()
            .filter(|path| under(path, &from))
            .cloned()
            .collect();
        let moves_anchor = self
            .world
            .anchors
            .keys()
            .any(|path| at_or_under(path, &from));
        self.note(format!("move folder {from} to {to}"));
        self.move_request(&from, &to, false).await;
        let n = self.latest().await;
        self.world.move_path(&from, &to, n);
        if moves_anchor {
            self.world.views.clear();
        }
        let new = old
            .iter()
            .map(|path| rebase(path, &from, &to))
            .collect::<Vec<_>>();
        Some(old.into_iter().chain(new).collect())
    }

    async fn delete_file(&mut self) -> Option<Touched> {
        let path = self.pick(&self.existing_files())?;
        self.note(format!("delete {path}"));
        let response = self.app.root().delete_file(&path).await;
        assert!(
            response.status().is_success(),
            "delete {path}: {}",
            response.status()
        );
        let n = self.latest().await;
        self.world.delete(&path, n);
        Some(vec![path])
    }

    async fn delete_folder(&mut self) -> Option<Touched> {
        let folder = self.pick(&self.existing_folders())?;
        let files: Vec<String> = self
            .world
            .files
            .keys()
            .filter(|path| under(path, &folder))
            .cloned()
            .collect();
        let deletes_anchor = self
            .world
            .anchors
            .keys()
            .any(|path| at_or_under(path, &folder));
        self.note(format!("delete folder {folder}"));
        let response = delete_folder(self.app.root(), &folder).await;
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, 200, "delete folder {folder}: {text}");
        let n = self.latest().await;
        self.world.delete(&folder, n);
        if deletes_anchor {
            self.world.views.clear();
        }
        Some(files)
    }

    /// A recorded moment at which a file answers at its path.
    fn past_file(&mut self) -> Option<(String, i64)> {
        let known: Vec<(String, i64)> = self
            .world
            .reads
            .iter()
            .filter(|(path, n)| self.world.answer(path, *n).is_some())
            .cloned()
            .collect();
        self.pick(&known)
    }

    async fn post_restore(&self, request: &RestoreRequest) -> (u16, String) {
        let response = self
            .app
            .root()
            .request(Method::POST, RESTORE)
            .json(request)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.text().await.unwrap())
    }

    fn restore_request(path: &str, at: i64, to: Option<&str>, overwrite: bool) -> RestoreRequest {
        RestoreRequest {
            path: p(path),
            at: At::Change(ChangeId::new(at)),
            to: to.map(p),
            overwrite,
            if_match: None,
            if_unchanged_since: None,
        }
    }

    async fn restore_file(&mut self, path: &str, at: i64, to: &str, overwrite: bool) {
        let plan = self.world.plan_file_restore(path, at, to, overwrite);
        let request = Self::restore_request(path, at, (to != path).then_some(to), overwrite);
        let (status, text) = self.post_restore(&request).await;
        let to_path = vec![p(to)];
        match plan {
            FilePlan::NotFound => assert_eq!(status, 404, "{text}"),
            FilePlan::Taken => assert_eq!(status, 409, "{text}"),
            FilePlan::InPlace(_) | FilePlan::Create { .. } => {
                assert_eq!(status, 200, "{text}");
                let answer: RestoreResponse = serde_json::from_str(&text).unwrap();
                let returned = matches!(plan, FilePlan::Create { undelete: true, .. });
                let expected = if returned {
                    (Vec::new(), to_path)
                } else {
                    (to_path, Vec::new())
                };
                assert_eq!((answer.written, answer.returned), expected, "{text}");
                let n = self.latest().await;
                self.world.restore_file(&plan, to, n);
            }
        }
    }

    async fn restore_here(&mut self) -> Option<Touched> {
        let (path, at) = self.past_file()?;
        let overwrite = self.rng.random_bool(0.5);
        self.note(format!("restore {path} at {at} (overwrite: {overwrite})"));
        self.restore_file(&path, at, &path, overwrite).await;
        Some(vec![path])
    }

    async fn restore_elsewhere(&mut self) -> Option<Touched> {
        let (path, at) = self.past_file()?;
        let to = self.pick(&self.free_files())?;
        self.note(format!("restore {path} at {at} to {to}"));
        self.restore_file(&path, at, &to, false).await;
        Some(vec![path, to])
    }

    async fn restore_folder(&mut self) -> Option<Touched> {
        let views: Vec<(String, i64)> = self.world.views.iter().cloned().collect();
        let (folder, at) = self.pick(&views)?;
        self.note(format!("restore folder {folder} at {at}"));
        let plan = self.world.plan_folder_restore(&folder, at);
        let (status, text) = self
            .post_restore(&Self::restore_request(&folder, at, None, false))
            .await;
        let FolderPlan::Run {
            deletes,
            writes,
            returns,
        } = &plan
        else {
            let expected = if matches!(plan, FolderPlan::Taken) {
                409
            } else {
                404
            };
            assert_eq!(status, expected, "{plan:?}: {text}");
            return Some(Vec::new());
        };
        assert_eq!(status, 200, "{plan:?}: {text}");
        let answer: RestoreResponse = serde_json::from_str(&text).unwrap();
        let shown = |paths: Vec<&String>| {
            let mut paths: Vec<FsPath> = paths.into_iter().map(|path| p(path)).collect();
            paths.sort();
            paths
        };
        assert_eq!(
            (answer.written, answer.returned, answer.deleted),
            (
                shown(writes.iter().map(|(path, _)| path).collect()),
                shown(returns.iter().map(|(path, ..)| path).collect()),
                shown(deletes.iter().collect()),
            ),
            "{plan:?}"
        );
        let touched: Touched = deletes
            .iter()
            .chain(writes.iter().map(|(path, _)| path))
            .chain(returns.iter().map(|(path, ..)| path))
            .cloned()
            .collect();
        let n = self.latest().await;
        self.world.restore_folder(&plan, n);
        Some(touched)
    }

    /// A policy change at `dir`; returns some files below it, whose reads it may change.
    async fn policy(&mut self, dir: &str, change: Change) -> Touched {
        self.note(format!("history {change:?} at {dir}"));
        let response = match change {
            Change::On(window) => {
                self.put_policy(json!({"path": dir, "history": "on", "window_days": window}))
            }
            Change::Off => self.put_policy(json!({"path": dir, "history": "off"})),
            Change::Inherit => self.put_policy(json!({"path": dir, "history": null})),
            Change::Remove => self
                .app
                .root()
                .request(Method::DELETE, ANCHORS)
                .query(&[("path", dir)]),
        }
        .send()
        .await
        .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(
            status.is_success(),
            "history {change:?} at {dir}: {status} {text}"
        );
        let n = self.latest().await;
        self.world.change_policy(dir, change, n);
        self.world.views.clear();
        let below: Vec<String> = self
            .world
            .files
            .keys()
            .filter(|path| under(path, dir))
            .cloned()
            .collect();
        let mut touched = Vec::new();
        for _ in 0..POLICY_READS {
            touched.extend(self.pick(&below));
        }
        touched.sort();
        touched.dedup();
        touched
    }

    fn put_policy(&self, body: serde_json::Value) -> reqwest::RequestBuilder {
        self.app.root().request(Method::PUT, ANCHORS).json(&body)
    }

    async fn expire(&mut self) -> Touched {
        self.note("expiry pass".into());
        let pass =
            tokio::time::timeout(REQUEST_LIMIT, run_expiry_pass(&self.app.state, self.tenant))
                .await
                .expect("the expiry pass finishes")
                .unwrap();
        let (versions, rows) = self.world.expire();
        assert_eq!(
            (pass.removed, pass.folder_rows),
            (versions, rows),
            "{pass:?}"
        );
        Vec::new()
    }

    async fn purge(&mut self, path: &str, before: Option<i64>) {
        let request = PurgeRequest {
            path: p(path),
            before: before.map(|bound| At::Change(ChangeId::new(bound))),
            dry_run: false,
        };
        let response = self
            .app
            .root()
            .request(Method::POST, HISTORY_PURGE)
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, 200, "purge {path}: {text}");
        let answer: PurgeResponse = serde_json::from_str(&text).unwrap();
        let (versions, bytes) = self.world.purge(path, before);
        assert_eq!(
            (answer.versions, answer.bytes),
            (versions, bytes),
            "purge {path}"
        );
        // The purge's own row names the file at `path`, so it is that file's newest change.
        let n = self.latest().await;
        self.world.at(n);
        if let Some(file) = self.world.files.get_mut(path) {
            file.last_change = n;
        }
    }

    async fn purge_before(&mut self) -> Option<Touched> {
        let moments: Vec<i64> = self.world.change_age.keys().copied().collect();
        let bound = self.pick(&moments)? + 1;
        let path = self.pick(&TOPS)?.to_owned();
        self.note(format!("purge {path} before {bound}"));
        self.purge(&path, Some(bound)).await;
        Some(Vec::new())
    }

    async fn purge_path(&mut self) -> Option<Touched> {
        let mut paths: Vec<String> = dirs();
        paths.extend(self.world.files.keys().cloned());
        let path = self.pick(&paths)?;
        self.note(format!("purge {path}"));
        self.purge(&path, None).await;
        Some(Vec::new())
    }

    async fn two_sessions(&mut self) -> Option<Touched> {
        let race = self.rng.random_range(0..RACES.len());
        let touched = match race {
            0 => self.last_reference_race().await,
            1 => self.two_last_deletes().await,
            _ => self.create_racing_the_last_delete().await,
        }?;
        self.count(RACES[race].to_owned());
        Some(touched)
    }

    /// An owner session removes the last reference of a key (a version that alone holds it)
    /// and queues the key, and holds; a restore of that version, the adder, waits for it and
    /// then finds its source gone.
    async fn last_reference_race(&mut self) -> Option<Touched> {
        let pointers = self.world.pointers();
        let candidates: Vec<usize> = (0..self.world.versions.len())
            .filter(|i| {
                let v = &self.world.versions[*i];
                let key = v.content.as_ref().and_then(|content| content.key);
                !v.removed
                    && !pointers.contains(i)
                    && key.is_some_and(|key| self.world.key_refs(key) == 1)
                    && self.world.answer(&v.path, v.start) == Some(*i)
            })
            .collect();
        let version = self.pick(&candidates)?;
        let (path, at, node) = {
            let v = &self.world.versions[version];
            (v.path.clone(), v.start, v.node)
        };
        let to = match self.world.files.get(&path) {
            Some(file) if file.node != node => self.pick(&self.free_files())?,
            _ => path.clone(),
        };
        self.note(format!(
            "an owner session removes the version of {path} at {at}, the last reference of \
             its key, while a restore of it to {to} waits"
        ));
        let stat = self
            .app
            .root()
            .request(Method::GET, STAT)
            .query(&[("path", path.as_str()), ("at", &at.to_string())])
            .send()
            .await
            .unwrap();
        assert_eq!(stat.status(), 200, "stat {path} at {at}");
        let entry: PastEntry = stat.json().await.unwrap();
        let change = entry.change_id.expect("a file's entry names its version");
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT chunk_ids FROM versions WHERE tenant_id = $1 AND change_id = $2",
        )
        .bind(self.tenant)
        .bind(change)
        .fetch_one(self.app.owner_pool().await)
        .await
        .unwrap();

        let mut owner = self.app.owner_pool().await.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *owner)
            .await
            .unwrap();
        sqlx::query("DELETE FROM versions WHERE tenant_id = $1 AND change_id = $2")
            .bind(self.tenant)
            .bind(change)
            .execute(&mut *owner)
            .await
            .unwrap();
        queue_dropped(&mut owner, self.tenant, &ids).await.unwrap();
        let request = Self::restore_request(&path, at, (to != path).then_some(to.as_str()), false);
        let adder = spawn(
            self.app
                .root()
                .request(Method::POST, RESTORE)
                .json(&request),
        );
        common::wait_until_blocked_by(self.app, pid).await;
        owner.commit().await.unwrap();
        let response = finished(adder).await;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(status, 404, "the restore's source went first: {text}");
        self.world.remove_version(version);
        Some(vec![path, to])
    }

    /// The owner session's delete of `path`: the `delete` change a delete writes (a deleted
    /// file's history follows the carrier it records), then the row, the folder's lock and
    /// the end of the file's current version as of that change, as a delete ends it. Answers
    /// the change's id.
    async fn delete_out_of_band(&self, racer: &mut Racer, path: &str, folder: &str) -> i64 {
        let ending: i64 = sqlx::query_scalar(
            "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id,
                                  principal, actor)
             SELECT tenant_id, gen_random_uuid(), id, 'delete', path, acl_node_id, 'owner', 'owner'
             FROM nodes WHERE tenant_id = $1 AND path = $2
             RETURNING id",
        )
        .bind(self.tenant)
        .bind(path)
        .fetch_one(&mut *racer.owner)
        .await
        .unwrap();
        racer.delete_and_lock(self.app, path, folder, ending).await;
        ending
    }

    /// The folders whose parent is versioned and whose only entries are files directly in
    /// them: `count` of them, the first one small (an owner session deletes it).
    fn folders_with_files(&self, count: usize) -> Vec<(String, Vec<String>)> {
        dirs()
            .into_iter()
            .filter(|dir| self.world.policy(parent(dir)).is_some())
            .filter(|dir| !self.world.anchors.keys().any(|path| under(path, dir)))
            .filter_map(|dir| {
                let mut files: Vec<String> = self
                    .world
                    .files
                    .keys()
                    .filter(|path| under(path, &dir))
                    .cloned()
                    .collect();
                if files.len() != count || files.iter().any(|path| parent(path) != dir) {
                    return None;
                }
                files.sort_by_key(|path| self.world.files[path].content.key.is_some());
                let small = self.world.files[&files[0]].content.key.is_none();
                small.then_some((dir, files))
            })
            .collect()
    }

    /// Two sessions delete the last two files of a folder at once: an owner session deletes
    /// one and holds the folder's lock; the API's delete of the other waits for it, then sees
    /// both gone and ends the folder.
    async fn two_last_deletes(&mut self) -> Option<Touched> {
        let (folder, files) = self.pick(&self.folders_with_files(2))?;
        let (first, second) = (&files[0], &files[1]);
        self.note(format!(
            "an owner session deletes {first} and holds {folder}'s lock while {second} is deleted"
        ));
        let mut racer = Racer::start(self.app).await;
        let ending = self.delete_out_of_band(&mut racer, first, &folder).await;
        let delete = spawn(
            self.app
                .root()
                .request(Method::DELETE, &Actor::file_url(second)),
        );
        common::wait_until_blocked_by(self.app, racer.pid).await;
        racer.owner.commit().await.unwrap();
        let response = finished(delete).await;
        assert!(response.status().is_success(), "{}", response.status());
        self.world.racer_delete(first, ending);
        let n = self.latest().await;
        self.world.delete(second, n);
        Some(files)
    }

    /// A create races the last delete of a folder: an owner session deletes the folder's
    /// only file, ends its row and holds its lock; the API's create in the folder waits for
    /// it, then starts the folder again.
    async fn create_racing_the_last_delete(&mut self) -> Option<Touched> {
        let (folder, files) = self.pick(&self.folders_with_files(1))?;
        let last = &files[0];
        let created = format!(
            "{folder}/{}",
            NAMES.iter().find(|name| !last.ends_with(*name)).unwrap()
        );
        let policy = self.world.policy(parent(&folder)).unwrap();
        let anchor = self
            .world
            .anchors
            .iter()
            .find(|(_, anchor)| anchor.id == policy.anchor)
            .map(|(path, _)| path.clone())
            .unwrap();
        self.note(format!(
            "an owner session deletes {last}, the last file of {folder}, and holds its lock \
             while {created} is created"
        ));
        let (anchor_id, since): (NodeId, DateTime<Utc>) = sqlx::query_as(
            "SELECT id, history_since FROM nodes WHERE tenant_id = $1 AND path = $2",
        )
        .bind(self.tenant)
        .bind(&anchor)
        .fetch_one(self.app.owner_pool().await)
        .await
        .unwrap();
        let content = self.small();
        let mut racer = Racer::start(self.app).await;
        let ending = self.delete_out_of_band(&mut racer, last, &folder).await;
        let folder_policy = FolderPolicy {
            path: p(&folder),
            policy: HistoryPolicy {
                anchor_id,
                window_days: policy.window,
                since,
            },
        };
        folder_versions::update_folders(
            &mut racer.owner,
            self.tenant,
            ChangeId::new(ending),
            &[folder_policy],
            FolderEnds::NONE_REMOVED,
        )
        .await
        .unwrap();
        let create = spawn(
            self.app
                .root()
                .request(Method::PUT, &Actor::file_url(&created))
                .header("content-type", "text/markdown")
                .body(content.bytes.clone()),
        );
        common::wait_until_blocked_by(self.app, racer.pid).await;
        racer.owner.commit().await.unwrap();
        let response = finished(create).await;
        assert!(response.status().is_success(), "{}", response.status());
        self.world.racer_delete(last, ending);
        self.world.racer_end_folder(&folder, ending);
        let n = self.latest().await;
        self.world.save(&created, content, ROOT, n);
        Some(vec![last.clone(), created])
    }
}

fn spawn(request: reqwest::RequestBuilder) -> tokio::task::JoinHandle<reqwest::Response> {
    tokio::spawn(async move { request.send().await.unwrap() })
}

async fn finished(task: tokio::task::JoinHandle<reqwest::Response>) -> reqwest::Response {
    tokio::time::timeout(REQUEST_LIMIT, task)
        .await
        .expect("the request finishes once the owner session commits")
        .unwrap()
}
