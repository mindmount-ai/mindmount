use std::collections::HashMap;
use std::time::{Duration, Instant};

use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::EntryMeta;

/// Server metadata per path, with the time it was fetched. Keyed by the path the mount
/// asked for (a listing through a link shows entries at the requested path).
pub struct MetaCache {
    records: HashMap<FsPath, (EntryMeta, Instant)>,
    freshness: Duration,
}

impl MetaCache {
    pub fn new(freshness: Duration) -> Self {
        Self {
            records: HashMap::new(),
            freshness,
        }
    }

    pub fn put(&mut self, path: FsPath, meta: EntryMeta) {
        self.records.insert(path, (meta, Instant::now()));
    }

    /// Stores a record that was received from the server at `received`, so it goes stale
    /// when the answer it came from does.
    pub fn put_at(&mut self, path: FsPath, meta: EntryMeta, received: Instant) {
        self.records.insert(path, (meta, received));
    }

    /// A record younger than the freshness window.
    pub fn fresh(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records
            .get(path)
            .filter(|(_, at)| at.elapsed() < self.freshness)
            .map(|(meta, _)| meta)
    }

    /// The last record, however old (`readlink`, log details).
    pub fn latest(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records.get(path).map(|(meta, _)| meta)
    }

    pub fn invalidate(&mut self, path: &FsPath) {
        self.records.remove(path);
    }

    pub fn invalidate_subtree(&mut self, root: &FsPath) {
        self.records
            .retain(|path, _| !path.is_same_or_descendant_of(root));
    }
}
