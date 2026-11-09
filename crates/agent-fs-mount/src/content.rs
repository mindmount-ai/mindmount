use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::hash::Hash;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use agent_fs_proto::ids::{NodeId, Version};
use agent_fs_proto::types::EntryMeta;
use uuid::Uuid;

/// What a cached file holds: a whole version, or one range chunk of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentKey {
    pub node_id: NodeId,
    pub version: Version,
    pub chunk: Option<u64>,
}

impl ContentKey {
    pub fn whole(node_id: NodeId, version: Version) -> Self {
        Self {
            node_id,
            version,
            chunk: None,
        }
    }

    /// The whole version a record names. Only a record with both a node and a version names
    /// one (an implicit folder has neither), so only such a record can be cached.
    pub fn whole_of(meta: &EntryMeta) -> Option<Self> {
        meta.node_id
            .zip(meta.version)
            .map(|(node, version)| Self::whole(node, version))
    }

    pub fn chunk(node_id: NodeId, version: Version, index: u64) -> Self {
        Self {
            node_id,
            version,
            chunk: Some(index),
        }
    }

    fn file_name(&self) -> String {
        match self.chunk {
            None => format!("{}-{}-whole", self.node_id, self.version),
            Some(index) => format!("{}-{}-{index}", self.node_id, self.version),
        }
    }
}

/// Values by key, in order of last use.
struct Lru<K, V> {
    entries: HashMap<K, Used<V>>,
    /// The same keys by last use, oldest first: eviction finds its victim at once.
    by_last_use: BTreeMap<u64, K>,
    clock: u64,
}

struct Used<V> {
    value: V,
    last_use: u64,
}

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            by_last_use: BTreeMap::new(),
            clock: 0,
        }
    }
}

impl<K: Copy + Eq + Hash, V> Lru<K, V> {
    fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// The value of `key`, which becomes the most recently used.
    fn touch(&mut self, key: &K) -> Option<&V> {
        let tick = self.next_tick();
        let used = self.entries.get_mut(key)?;
        let previous = std::mem::replace(&mut used.last_use, tick);
        self.by_last_use.remove(&previous);
        self.by_last_use.insert(tick, *key);
        Some(&used.value)
    }

    /// Stores `value` as the most recently used; returns the value it replaced.
    fn insert(&mut self, key: K, value: V) -> Option<V> {
        let tick = self.next_tick();
        let replaced = self.entries.insert(
            key,
            Used {
                value,
                last_use: tick,
            },
        );
        if let Some(old) = &replaced {
            self.by_last_use.remove(&old.last_use);
        }
        self.by_last_use.insert(tick, key);
        replaced.map(|old| old.value)
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        let used = self.entries.remove(key)?;
        self.by_last_use.remove(&used.last_use);
        Some(used.value)
    }

    /// The least recently used key other than `keep`.
    fn oldest_except(&self, keep: &K) -> Option<K> {
        self.by_last_use.values().find(|key| *key != keep).copied()
    }

    fn next_tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

#[derive(Default)]
struct Index {
    /// Each cached file's size.
    sizes: Lru<ContentKey, u64>,
    used: u64,
    /// Entries removed to make room, ever: unchanged means everything stored is still here.
    evictions: u64,
}

/// A bounded on-disk LRU of file content keyed by (node id, version[, chunk]). Content for
/// a key never changes, so a hit needs no validation. Evicted files that are still open
/// keep working (unlinked inodes stay readable on Unix).
pub struct ContentCache {
    dir: PathBuf,
    capacity: u64,
    index: Mutex<Index>,
}

impl ContentCache {
    pub fn new(dir: PathBuf, capacity: u64) -> io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            capacity,
            index: Mutex::new(Index::default()),
        })
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn used_bytes(&self) -> u64 {
        self.index.lock().unwrap().used
    }

    /// How many entries were ever evicted. If this has not changed since some content was
    /// stored, that content is still cached.
    pub fn evictions(&self) -> u64 {
        self.index.lock().unwrap().evictions
    }

    pub fn contains(&self, key: &ContentKey) -> bool {
        self.index.lock().unwrap().sizes.contains(key)
    }

    /// The cached file of `key`. An entry whose file cannot be opened is dropped, so the next
    /// read fetches the content again instead of missing it forever. The file is opened under
    /// the index lock, which `store` and `evict` also hold while they rename or unlink.
    pub fn get(&self, key: &ContentKey) -> Option<File> {
        let mut index = self.index.lock().unwrap();
        index.sizes.touch(key)?;
        let path = self.dir.join(key.file_name());
        match File::open(&path) {
            Ok(file) => Some(file),
            Err(_) => {
                if let Some(size) = index.sizes.remove(key) {
                    index.used -= size;
                }
                // A file that exists but cannot be opened would otherwise stay on disk uncounted.
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    pub fn insert(&self, key: ContentKey, bytes: &[u8]) -> io::Result<File> {
        self.store(key, bytes.len() as u64, |file| file.write_all(bytes))
    }

    /// Copies `len` bytes of `source` from its start (a write buffer after an upload). The
    /// source may change during the copy: `still_current` is asked after it, and when false
    /// nothing is cached, so `key` never names bytes of another version.
    pub fn insert_from(
        &self,
        key: ContentKey,
        source: &File,
        len: u64,
        still_current: impl FnOnce() -> bool,
    ) -> io::Result<File> {
        let mut reader = source.try_clone()?;
        reader.seek(SeekFrom::Start(0))?;
        self.store(key, len, |file| {
            io::copy(&mut reader.take(len), file)?;
            if still_current() {
                Ok(())
            } else {
                Err(io::Error::other("the source changed while it was copied"))
            }
        })
    }

    fn store(
        &self,
        key: ContentKey,
        size: u64,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<File> {
        let temp = self.dir.join(format!(".tmp-{}", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&temp)?;
        if let Err(error) = write(&mut file).and_then(|()| file.seek(SeekFrom::Start(0))) {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        if size > self.capacity {
            // Too big to keep: hand out the (unlinked) file without caching it.
            std::fs::remove_file(&temp)?;
            return Ok(file);
        }
        let mut index = self.index.lock().unwrap();
        // Under the index lock: a concurrent `evict` of the same key unlinks its file under this
        // lock too, so it cannot remove the file renamed in here after the insert below.
        std::fs::rename(&temp, self.dir.join(key.file_name()))?;
        if let Some(old_size) = index.sizes.insert(key, size) {
            index.used -= old_size;
        }
        index.used += size;
        self.evict(&mut index, &key);
        Ok(file)
    }

    fn evict(&self, index: &mut Index, keep: &ContentKey) {
        while index.used > self.capacity {
            let Some(victim) = index.sizes.oldest_except(keep) else {
                return;
            };
            let Some(size) = index.sizes.remove(&victim) else {
                return;
            };
            index.used -= size;
            index.evictions += 1;
            let _ = std::fs::remove_file(self.dir.join(victim.file_name()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(mut file: File) -> Vec<u8> {
        let mut out = Vec::new();
        file.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn the_lru_gives_up_its_oldest_entry_first() {
        let mut lru = Lru::default();
        lru.insert('a', 1);
        lru.insert('b', 2);
        lru.insert('c', 3);
        assert_eq!(lru.oldest_except(&'z'), Some('a'));
        assert_eq!(lru.oldest_except(&'a'), Some('b'));
        assert_eq!(lru.remove(&'a'), Some(1));
        assert_eq!(lru.oldest_except(&'z'), Some('b'));
    }

    #[test]
    fn touching_or_reinserting_makes_an_entry_the_newest() {
        let mut lru = Lru::default();
        lru.insert('a', 1);
        lru.insert('b', 2);
        assert_eq!(lru.touch(&'a'), Some(&1));
        assert_eq!(lru.oldest_except(&'z'), Some('b'));
        assert_eq!(lru.insert('b', 20), Some(2));
        assert_eq!(lru.oldest_except(&'z'), Some('a'));
        assert_eq!(lru.touch(&'m'), None);
        assert!(lru.contains(&'b'));
    }

    #[test]
    fn stores_and_returns_content_by_version() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 1024).unwrap();
        let node = NodeId::new_v4();
        cache
            .insert(ContentKey::whole(node, Version::new(1)), b"one")
            .unwrap();
        assert_eq!(
            read_all(
                cache
                    .get(&ContentKey::whole(node, Version::new(1)))
                    .unwrap()
            ),
            b"one"
        );
        assert!(
            cache
                .get(&ContentKey::whole(node, Version::new(2)))
                .is_none()
        );
    }

    /// An index entry whose file is gone (the rename race, or anything that removes the file)
    /// must not stay cached: the next read fetches the content again.
    #[test]
    fn an_entry_whose_file_is_gone_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 1024).unwrap();
        let key = ContentKey::whole(NodeId::new_v4(), Version::new(1));
        cache.insert(key, b"one").unwrap();
        std::fs::remove_file(dir.path().join("c").join(key.file_name())).unwrap();

        assert!(cache.get(&key).is_none());
        assert!(!cache.contains(&key), "a later read fetches it again");
        assert_eq!(cache.used_bytes(), 0);
    }

    /// A saved file is copied while its write handles may still change it: a copy that saw a
    /// change is not cached under the saved version's key.
    #[test]
    fn a_copy_whose_source_changed_meanwhile_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 1024).unwrap();
        let mut source = tempfile::tempfile_in(dir.path()).unwrap();
        source.write_all(b"saved").unwrap();
        let changed = ContentKey::whole(NodeId::new_v4(), Version::new(1));
        let current = ContentKey::whole(NodeId::new_v4(), Version::new(1));

        assert!(cache.insert_from(changed, &source, 5, || false).is_err());
        cache.insert_from(current, &source, 5, || true).unwrap();

        assert!(!cache.contains(&changed));
        assert_eq!(read_all(cache.get(&current).unwrap()), b"saved");
        assert_eq!(cache.used_bytes(), 5);
    }

    #[test]
    fn evicts_the_least_recently_used_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 10).unwrap();
        let node = NodeId::new_v4();
        cache
            .insert(ContentKey::chunk(node, Version::new(1), 0), b"aaaa")
            .unwrap();
        cache
            .insert(ContentKey::chunk(node, Version::new(1), 1), b"bbbb")
            .unwrap();
        cache
            .get(&ContentKey::chunk(node, Version::new(1), 0))
            .unwrap(); // 0 is now the most recent
        cache
            .insert(ContentKey::chunk(node, Version::new(1), 2), b"cccc")
            .unwrap();
        assert!(cache.contains(&ContentKey::chunk(node, Version::new(1), 0)));
        assert!(!cache.contains(&ContentKey::chunk(node, Version::new(1), 1)));
        assert!(cache.used_bytes() <= 10);
        assert_eq!(cache.evictions(), 1);
    }

    #[test]
    fn an_entry_larger_than_the_cache_is_returned_but_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 2).unwrap();
        let key = ContentKey::whole(NodeId::new_v4(), Version::new(1));
        assert_eq!(read_all(cache.insert(key, b"large").unwrap()), b"large");
        assert!(!cache.contains(&key));
        assert_eq!(cache.used_bytes(), 0);
    }
}
