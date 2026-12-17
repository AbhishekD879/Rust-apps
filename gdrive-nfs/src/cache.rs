//! Small building blocks: a byte-bounded LRU cache for file chunks, and per-key async locks
//! so that concurrent requests for the same thing share one backend call.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// (file id, content stamp, chunk index). The stamp changes when the file changes,
/// so stale chunks are never served; they just age out.
pub type ChunkKey = (u64, u64, u64);

/// LRU cache of downloaded chunks, bounded by total bytes.
pub struct ChunkCache {
    map: HashMap<ChunkKey, (Bytes, u64)>,
    order: BTreeMap<u64, ChunkKey>,
    tick: u64,
    bytes: usize,
    cap: usize,
}

impl ChunkCache {
    pub fn new(cap: usize) -> Self {
        ChunkCache { map: HashMap::new(), order: BTreeMap::new(), tick: 0, bytes: 0, cap }
    }

    pub fn get(&mut self, k: &ChunkKey) -> Option<Bytes> {
        let (data, t) = self.map.get_mut(k)?;
        self.order.remove(t);
        self.tick += 1;
        *t = self.tick;
        self.order.insert(self.tick, *k);
        Some(data.clone())
    }

    pub fn contains(&self, k: &ChunkKey) -> bool {
        self.map.contains_key(k)
    }

    pub fn put(&mut self, k: ChunkKey, data: Bytes) {
        if data.len() > self.cap {
            return;
        }
        self.remove(&k);
        while self.bytes + data.len() > self.cap {
            let Some((_, old)) = self.order.pop_first() else { break };
            if let Some((d, _)) = self.map.remove(&old) {
                self.bytes -= d.len();
            }
        }
        self.tick += 1;
        self.bytes += data.len();
        self.order.insert(self.tick, k);
        self.map.insert(k, (data, self.tick));
    }

    fn remove(&mut self, k: &ChunkKey) {
        if let Some((d, t)) = self.map.remove(k) {
            self.order.remove(&t);
            self.bytes -= d.len();
        }
    }

    /// Drop every cached chunk of one file.
    pub fn remove_file(&mut self, id: u64) {
        let keys: Vec<ChunkKey> = self.map.keys().filter(|k| k.0 == id).copied().collect();
        for k in keys {
            self.remove(&k);
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Per-key async locks. Entries are removed when nobody holds or waits for them,
/// so the map does not grow over time.
pub struct KeyedLocks<K: Eq + Hash + Clone> {
    map: Mutex<HashMap<K, Arc<AsyncMutex<()>>>>,
}

pub struct KeyedGuard<'a, K: Eq + Hash + Clone> {
    owner: &'a KeyedLocks<K>,
    key: K,
    lock: Arc<AsyncMutex<()>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl<K: Eq + Hash + Clone> Default for KeyedLocks<K> {
    fn default() -> Self {
        KeyedLocks { map: Mutex::new(HashMap::new()) }
    }
}

impl<K: Eq + Hash + Clone> KeyedLocks<K> {
    pub async fn lock(&self, key: K) -> KeyedGuard<'_, K> {
        let lock = self.map.lock().unwrap().entry(key.clone()).or_default().clone();
        let guard = lock.clone().lock_owned().await;
        KeyedGuard { owner: self, key, lock, guard: Some(guard) }
    }

    pub fn is_locked(&self, key: &K) -> bool {
        self.map.lock().unwrap().contains_key(key)
    }

    #[cfg(test)]
    pub fn active(&self) -> usize {
        self.map.lock().unwrap().len()
    }
}

impl<K: Eq + Hash + Clone> Drop for KeyedGuard<'_, K> {
    fn drop(&mut self) {
        self.guard.take();
        let mut map = self.owner.map.lock().unwrap();
        // Only the map's copy and ours are left: nobody is waiting, so forget the key.
        if Arc::strong_count(&self.lock) <= 2 {
            map.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_respects_byte_budget_and_order() {
        let mut c = ChunkCache::new(10);
        c.put((1, 0, 0), Bytes::from_static(b"aaaa"));
        c.put((1, 0, 1), Bytes::from_static(b"bbbb"));
        assert!(c.get(&(1, 0, 0)).is_some()); // touch chunk 0, so chunk 1 is now oldest
        c.put((2, 0, 0), Bytes::from_static(b"cccc"));
        assert!(c.contains(&(1, 0, 0)));
        assert!(!c.contains(&(1, 0, 1)));
        assert!(c.bytes() <= 10);
        c.remove_file(1);
        assert!(!c.contains(&(1, 0, 0)));
        assert_eq!(c.bytes(), 4);
    }

    #[test]
    fn oversized_chunk_is_not_cached() {
        let mut c = ChunkCache::new(3);
        c.put((1, 0, 0), Bytes::from_static(b"toolong"));
        assert_eq!(c.bytes(), 0);
    }

    #[tokio::test]
    async fn keyed_locks_clean_up() {
        let locks: KeyedLocks<u64> = KeyedLocks::default();
        {
            let _a = locks.lock(1).await;
            assert!(locks.is_locked(&1));
        }
        assert_eq!(locks.active(), 0);
        let locks = Arc::new(locks);
        let mut handles = Vec::new();
        for _ in 0..50 {
            let l = locks.clone();
            handles.push(tokio::spawn(async move {
                let _g = l.lock(7).await;
                tokio::task::yield_now().await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(locks.active(), 0);
    }
}
