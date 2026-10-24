use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use uuid::Uuid;

/// What a cached file holds: a whole version, or one range chunk of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentKey {
    pub node_id: Uuid,
    pub version: i64,
    pub chunk: Option<u64>,
}

impl ContentKey {
    pub fn whole(node_id: Uuid, version: i64) -> Self {
        Self {
            node_id,
            version,
            chunk: None,
        }
    }

    pub fn chunk(node_id: Uuid, version: i64, index: u64) -> Self {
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

#[derive(Default)]
struct Index {
    entries: HashMap<ContentKey, (u64, u64)>, // (size, last use tick)
    /// The same entries by last use, oldest first: eviction finds its victim at once.
    by_last_use: BTreeMap<u64, ContentKey>,
    used: u64,
    clock: u64,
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
        self.index.lock().unwrap().entries.contains_key(key)
    }

    pub fn get(&self, key: &ContentKey) -> Option<File> {
        let mut index = self.index.lock().unwrap();
        index.clock += 1;
        let tick = index.clock;
        let (_, last_use) = index.entries.get_mut(key)?;
        let previous = std::mem::replace(last_use, tick);
        index.by_last_use.remove(&previous);
        index.by_last_use.insert(tick, *key);
        File::open(self.dir.join(key.file_name())).ok()
    }

    pub fn insert(&self, key: ContentKey, bytes: &[u8]) -> io::Result<File> {
        self.store(key, bytes.len() as u64, |file| file.write_all(bytes))
    }

    /// Copies `len` bytes of `source` from its start (a write buffer after an upload).
    pub fn insert_from(&self, key: ContentKey, source: &File, len: u64) -> io::Result<File> {
        let mut reader = source.try_clone()?;
        reader.seek(SeekFrom::Start(0))?;
        self.store(key, len, |file| {
            io::copy(&mut reader.take(len), file).map(|_| ())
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
        std::fs::rename(&temp, self.dir.join(key.file_name()))?;
        let mut index = self.index.lock().unwrap();
        index.clock += 1;
        let tick = index.clock;
        if let Some((old_size, old_tick)) = index.entries.insert(key, (size, tick)) {
            index.used -= old_size;
            index.by_last_use.remove(&old_tick);
        }
        index.by_last_use.insert(tick, key);
        index.used += size;
        self.evict(&mut index, &key);
        Ok(file)
    }

    fn evict(&self, index: &mut Index, keep: &ContentKey) {
        while index.used > self.capacity {
            let Some((&tick, &victim)) = index.by_last_use.iter().find(|(_, key)| *key != keep)
            else {
                return;
            };
            let Some((size, _)) = index.entries.remove(&victim) else {
                return;
            };
            index.by_last_use.remove(&tick);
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
    fn stores_and_returns_content_by_version() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 1024).unwrap();
        let node = Uuid::new_v4();
        cache.insert(ContentKey::whole(node, 1), b"one").unwrap();
        assert_eq!(
            read_all(cache.get(&ContentKey::whole(node, 1)).unwrap()),
            b"one"
        );
        assert!(cache.get(&ContentKey::whole(node, 2)).is_none());
    }

    #[test]
    fn evicts_the_least_recently_used_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 10).unwrap();
        let node = Uuid::new_v4();
        cache
            .insert(ContentKey::chunk(node, 1, 0), b"aaaa")
            .unwrap();
        cache
            .insert(ContentKey::chunk(node, 1, 1), b"bbbb")
            .unwrap();
        cache.get(&ContentKey::chunk(node, 1, 0)).unwrap(); // 0 is now the most recent
        cache
            .insert(ContentKey::chunk(node, 1, 2), b"cccc")
            .unwrap();
        assert!(cache.contains(&ContentKey::chunk(node, 1, 0)));
        assert!(!cache.contains(&ContentKey::chunk(node, 1, 1)));
        assert!(cache.used_bytes() <= 10);
        assert_eq!(cache.evictions(), 1);
    }

    #[test]
    fn an_entry_larger_than_the_cache_is_returned_but_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 2).unwrap();
        let key = ContentKey::whole(Uuid::new_v4(), 1);
        assert_eq!(read_all(cache.insert(key, b"large").unwrap()), b"large");
        assert!(!cache.contains(&key));
        assert_eq!(cache.used_bytes(), 0);
    }
}
