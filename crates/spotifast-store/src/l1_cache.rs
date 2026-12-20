//! Thread-safe in-memory LRU cache with a strict byte budget and per-entry TTL.
//!
//! The cache is guarded by a single `Mutex`, uses an intrusive doubly linked
//! list over a slot arena for O(1) LRU bookkeeping, and counts both keys and
//! values against `max_bytes` so the budget is never exceeded.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Snapshot of cache counters and occupancy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: u64,
    pub used_bytes: u64,
    pub max_bytes: u64,
}

impl CacheStats {
    /// Fraction of lookups served from the cache (`0.0` when empty).
    pub fn hit_ratio(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }

    /// Hit ratio in percent.
    pub fn hit_pct(&self) -> f64 {
        self.hit_ratio() * 100.0
    }
}

struct Node {
    key: String,
    value: Vec<u8>,
    expires_at: Option<Instant>,
    prev: Option<usize>,
    next: Option<usize>,
}

struct Inner {
    map: HashMap<String, usize>,
    slots: Vec<Option<Node>>,
    free: Vec<usize>,
    /// Most recently used.
    head: Option<usize>,
    /// Least recently used.
    tail: Option<usize>,
    used_bytes: usize,
    hits: u64,
    misses: u64,
}

impl Inner {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            used_bytes: 0,
            hits: 0,
            misses: 0,
        }
    }

    fn node(&self, index: usize) -> &Node {
        self.slots[index].as_ref().expect("live LRU node")
    }

    fn unlink(&mut self, index: usize) {
        let (prev, next) = {
            let node = self.node(index);
            (node.prev, node.next)
        };
        match prev {
            Some(prev) => self.slots[prev].as_mut().expect("live node").next = next,
            None => self.head = next,
        }
        match next {
            Some(next) => self.slots[next].as_mut().expect("live node").prev = prev,
            None => self.tail = prev,
        }
        let node = self.slots[index].as_mut().expect("live node");
        node.prev = None;
        node.next = None;
    }

    fn push_front(&mut self, index: usize) {
        let old_head = self.head;
        {
            let node = self.slots[index].as_mut().expect("live node");
            node.prev = None;
            node.next = old_head;
        }
        if let Some(old_head) = old_head {
            self.slots[old_head].as_mut().expect("live node").prev = Some(index);
        } else {
            self.tail = Some(index);
        }
        self.head = Some(index);
    }

    fn move_to_front(&mut self, index: usize) {
        if self.head == Some(index) {
            return;
        }
        self.unlink(index);
        self.push_front(index);
    }

    fn remove(&mut self, index: usize) -> Node {
        self.unlink(index);
        let node = self.slots[index].take().expect("live node");
        self.map.remove(&node.key);
        self.used_bytes -= node.key.len() + node.value.len();
        self.free.push(index);
        node
    }

    fn purge_expired(&mut self, now: Instant) {
        let mut current = self.head;
        let mut expired = Vec::new();
        while let Some(index) = current {
            let node = self.node(index);
            current = node.next;
            if node.expires_at.is_some_and(|deadline| now >= deadline) {
                expired.push(index);
            }
        }
        for index in expired {
            self.remove(index);
        }
    }

    fn alloc(&mut self, node: Node) -> usize {
        if let Some(index) = self.free.pop() {
            self.slots[index] = Some(node);
            index
        } else {
            self.slots.push(Some(node));
            self.slots.len() - 1
        }
    }
}

/// Thread-safe LRU cache holding `Vec<u8>` values under a strict byte budget.
pub struct L1Cache {
    inner: Mutex<Inner>,
    max_bytes: usize,
}

impl L1Cache {
    /// Creates an empty cache that never holds more than `max_bytes` bytes.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::new()),
            max_bytes,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The configured byte budget.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Looks up `key`, refreshing its LRU position. Expired entries count as misses.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let mut inner = self.lock();
        let now = Instant::now();
        let Some(&index) = inner.map.get(key) else {
            inner.misses += 1;
            return None;
        };
        let expired = inner
            .node(index)
            .expires_at
            .is_some_and(|deadline| now >= deadline);
        if expired {
            inner.remove(index);
            inner.misses += 1;
            return None;
        }
        inner.move_to_front(index);
        inner.hits += 1;
        Some(inner.node(index).value.clone())
    }

    /// Inserts or replaces `key`.
    ///
    /// `ttl_secs == 0` means the entry never expires. A value larger than the
    /// whole byte budget is not stored (there is no way to respect the budget).
    pub fn insert(&self, key: String, value: Vec<u8>, ttl_secs: u64) {
        let expires_at = if ttl_secs == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(ttl_secs))
        };
        self.insert_with_expiry(key, value, expires_at);
    }

    fn insert_with_expiry(&self, key: String, value: Vec<u8>, expires_at: Option<Instant>) {
        let mut inner = self.lock();
        let now = Instant::now();
        inner.purge_expired(now);

        if let Some(&index) = inner.map.get(&key) {
            inner.remove(index);
        }

        let cost = key.len() + value.len();
        if cost > self.max_bytes {
            return;
        }
        while inner.used_bytes + cost > self.max_bytes {
            let Some(tail) = inner.tail else { break };
            inner.remove(tail);
        }

        let index = inner.alloc(Node {
            key: key.clone(),
            value,
            expires_at,
            prev: None,
            next: None,
        });
        inner.map.insert(key, index);
        inner.push_front(index);
        inner.used_bytes += cost;
    }

    /// Counter and occupancy snapshot. Expired entries are purged first.
    pub fn stats(&self) -> CacheStats {
        let mut inner = self.lock();
        inner.purge_expired(Instant::now());
        CacheStats {
            hits: inner.hits,
            misses: inner.misses,
            entries: inner.map.len() as u64,
            used_bytes: inner.used_bytes as u64,
            max_bytes: self.max_bytes as u64,
        }
    }

    /// Drops every entry whose key starts with `prefix`.
    ///
    /// Used to invalidate a whole Web API resource (all pages and TTL
    /// classes) after a mutation, without knowing the exact keys.
    pub fn invalidate_prefix(&self, prefix: &str) {
        let mut inner = self.lock();
        let victims: Vec<usize> = inner
            .map
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(_, index)| *index)
            .collect();
        for index in victims {
            inner.remove(index);
        }
    }

    /// Drops every entry and resets counters.
    pub fn clear(&self) {
        let mut inner = self.lock();
        *inner = Inner::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn insert_get_and_miss_accounting() {
        let cache = L1Cache::new(1024);
        cache.insert("a".to_string(), vec![1, 2, 3], 0);
        assert_eq!(cache.get("a"), Some(vec![1, 2, 3]));
        assert_eq!(cache.get("missing"), None);

        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.used_bytes, 4); // 1 key byte + 3 value bytes
        assert_eq!(stats.max_bytes, 1024);
        assert!((stats.hit_ratio() - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn replacing_a_key_does_not_grow_occupancy() {
        let cache = L1Cache::new(1024);
        cache.insert("key".to_string(), vec![0; 10], 0);
        cache.insert("key".to_string(), vec![0; 5], 0);
        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.used_bytes, 8);
        assert_eq!(cache.get("key").map(|v| v.len()), Some(5));
    }

    #[test]
    fn strict_byte_cap_evicts_least_recently_used() {
        let cache = L1Cache::new(30);
        cache.insert("a".to_string(), vec![0; 10], 0); // cost 11
        cache.insert("b".to_string(), vec![0; 10], 0); // cost 11, total 22
        assert_eq!(cache.get("a"), Some(vec![0; 10])); // a is now most recent
        cache.insert("c".to_string(), vec![0; 10], 0); // cost 11 -> must evict b

        assert!(cache.get("b").is_none(), "LRU entry b must be evicted");
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());

        let stats = cache.stats();
        assert!(stats.used_bytes <= 30);
        assert_eq!(stats.entries, 2);
    }

    #[test]
    fn eviction_keeps_occupancy_under_cap_for_many_inserts() {
        let cache = L1Cache::new(100);
        for i in 0..200u32 {
            cache.insert(format!("key-{i}"), vec![i as u8; 7], 0);
            assert!(cache.stats().used_bytes <= 100);
        }
        assert!(cache.stats().entries as usize >= 1);
    }

    #[test]
    fn oversize_value_is_not_stored() {
        let cache = L1Cache::new(8);
        cache.insert("too-big".to_string(), vec![0; 64], 0);
        assert!(cache.get("too-big").is_none());
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn ttl_expires_entries() {
        let cache = L1Cache::new(1024);
        cache.insert("short".to_string(), vec![1], 1);
        assert_eq!(cache.get("short"), Some(vec![1]));
        std::thread::sleep(Duration::from_millis(1_050));
        assert_eq!(cache.get("short"), None);
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn zero_ttl_never_expires() {
        let cache = L1Cache::new(1024);
        cache.insert("forever".to_string(), vec![1], 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(cache.get("forever"), Some(vec![1]));
    }

    #[test]
    fn expired_entries_are_purged_from_stats() {
        let cache = L1Cache::new(1024);
        cache.insert_with_expiry("gone".to_string(), vec![1, 2], Some(Instant::now()));
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.used_bytes, 0);
    }

    #[test]
    fn clear_resets_entries_and_counters() {
        let cache = L1Cache::new(1024);
        cache.insert("a".to_string(), vec![1], 0);
        assert!(cache.get("a").is_some());
        cache.clear();
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 0);
        assert_eq!(stats.used_bytes, 0);
        assert!(cache.get("a").is_none());
    }

    #[test]
    fn concurrent_access_is_safe_and_consistent() {
        // Large enough that no eviction races can remove a key between its
        // insert and get; eviction itself is covered by dedicated tests.
        let cache = Arc::new(L1Cache::new(1 << 20));
        let mut handles = Vec::new();
        for thread in 0..4u32 {
            let cache = Arc::clone(&cache);
            handles.push(std::thread::spawn(move || {
                for i in 0..250u32 {
                    let key = format!("t{thread}-k{i}");
                    cache.insert(key.clone(), vec![i as u8; 4], 0);
                    assert_eq!(cache.get(&key), Some(vec![i as u8; 4]));
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread");
        }
        let stats = cache.stats();
        assert!(stats.used_bytes <= 1 << 20);
        assert_eq!(stats.entries, 1_000);
        assert_eq!(stats.hits, 1_000);
    }
}
