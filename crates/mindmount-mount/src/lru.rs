//! A map that knows the order in which its keys were last used.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

/// Values by key, in order of last use.
pub(crate) struct Lru<K, V> {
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
    pub fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// The value of `key`, which becomes the most recently used.
    pub fn touch(&mut self, key: &K) -> Option<&V> {
        let tick = self.next_tick();
        let used = self.entries.get_mut(key)?;
        let previous = std::mem::replace(&mut used.last_use, tick);
        self.by_last_use.remove(&previous);
        self.by_last_use.insert(tick, *key);
        Some(&used.value)
    }

    /// Stores `value` as the most recently used; returns the value it replaced.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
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

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let used = self.entries.remove(key)?;
        self.by_last_use.remove(&used.last_use);
        Some(used.value)
    }

    /// The least recently used key other than `keep`.
    pub fn oldest_except(&self, keep: &K) -> Option<K> {
        self.by_last_use.values().find(|key| *key != keep).copied()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn next_tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
