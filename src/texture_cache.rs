//! A byte- and entry-bounded LRU cache. Eviction keys let the UI release its
//! own paintable references too, so visible rows do not defeat the cache cap.

use std::collections::HashMap;

struct Entry<T> {
    value: T,
    bytes: usize,
    used: u64,
}
pub struct TextureCache<T> {
    entries: HashMap<String, Entry<T>>,
    bytes: usize,
    max_bytes: usize,
    max_entries: usize,
    clock: u64,
}

impl<T> Default for TextureCache<T> {
    fn default() -> Self {
        Self::new(64 * 1024 * 1024, 128)
    }
}

impl<T> TextureCache<T> {
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            max_bytes,
            max_entries,
            clock: 0,
        }
    }
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }
    pub fn get(&mut self, key: &str) -> Option<&T> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        entry.used = self.clock;
        Some(&entry.value)
    }
    pub fn insert(&mut self, key: String, value: T, bytes: usize) -> Vec<String> {
        self.clock += 1;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.bytes;
        }
        let mut evicted = Vec::new();
        if bytes > self.max_bytes || self.max_entries == 0 {
            evicted.push(key);
            return evicted;
        }
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                value,
                bytes,
                used: self.clock,
            },
        );
        while self.bytes > self.max_bytes || self.entries.len() > self.max_entries {
            let key = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
                .expect("overfull cache");
            self.bytes -= self.entries.remove(&key).expect("cached entry").bytes;
            evicted.push(key);
        }
        evicted
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eviction_respects_bytes_entries_and_recent_reads() {
        let mut cache = TextureCache::new(10, 2);
        cache.insert("a".into(), 1, 4);
        cache.insert("b".into(), 2, 4);
        assert_eq!(cache.get("a"), Some(&1));
        assert_eq!(cache.insert("c".into(), 3, 4), ["b"]);
        assert_eq!(cache.bytes, 8);
        assert_eq!(cache.insert("d".into(), 4, 7), ["a", "c"]);
        assert_eq!(cache.bytes, 7);
        assert_eq!(cache.insert("huge".into(), 5, 11), ["huge"]);
        assert!(!cache.contains_key("huge"));
        cache.insert("d".into(), 6, 2);
        assert_eq!(cache.bytes, 2);
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }
}
