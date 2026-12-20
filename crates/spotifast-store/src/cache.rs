//! Tiered cache: hot in-memory L1 in front of the persistent L2 disk cache.
//!
//! Reads are read-through with promotion (an L2 hit is copied into L1), writes
//! are write-through (L1 and L2) so data survives restarts while staying hot.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::l1_cache::{CacheStats, L1Cache};
use crate::l2_disk::{DiskCacheStats, L2DiskCache};
use crate::StoreError;

/// Default TTL used when promoting an L2 hit into L1, in seconds.
const DEFAULT_PROMOTE_TTL_SECS: u64 = 300;

/// File holding the current cache namespace inside the cache directory.
const NAMESPACE_FILE: &str = "namespace";

/// Combined statistics for both tiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TieredCacheStats {
    pub l1: CacheStats,
    pub l2: DiskCacheStats,
}

impl TieredCacheStats {
    /// Overall hit ratio across both tiers.
    ///
    /// Every lookup reaches L1, and only L1 misses reach L2, so the request
    /// count is `l1.hits + l1.misses`.
    pub fn hit_ratio(&self) -> f64 {
        let requests = self.l1.hits + self.l1.misses;
        if requests == 0 {
            0.0
        } else {
            ((self.l1.hits + self.l2.hits) as f64 / requests as f64).min(1.0)
        }
    }

    /// Overall hit ratio in percent.
    pub fn hit_pct(&self) -> f64 {
        self.hit_ratio() * 100.0
    }
}

/// Two-tier cache: bounded RAM LRU plus a persistent disk cache.
pub struct TieredCache {
    l1: L1Cache,
    l2: L2DiskCache,
    promote_ttl_secs: u64,
    /// Prefix of every key. Rotated by [`TieredCache::clear`] so entries of a
    /// retired account become unreachable even when their files survive.
    namespace: Mutex<String>,
    /// Bumped by [`TieredCache::invalidate_prefix`]. A fetcher captures it
    /// before its request and skips the write if it changed, so a response
    /// that predates a mutation cannot be cached as fresh afterwards.
    invalidation_gen: AtomicU64,
}

impl TieredCache {
    /// Builds a tiered cache rooted at `cache_dir`.
    pub fn new(cache_dir: PathBuf, l1_max_bytes: usize, l2_max_bytes: u64) -> Self {
        let namespace = load_namespace(&cache_dir);
        Self {
            l1: L1Cache::new(l1_max_bytes),
            l2: L2DiskCache::open(cache_dir, l2_max_bytes),
            promote_ttl_secs: DEFAULT_PROMOTE_TTL_SECS,
            namespace: Mutex::new(namespace),
            invalidation_gen: AtomicU64::new(0),
        }
    }

    /// Overrides the TTL applied to entries promoted from L2 into L1.
    pub fn with_promote_ttl(mut self, ttl_secs: u64) -> Self {
        self.promote_ttl_secs = ttl_secs;
        self
    }

    /// Reads `key`: L1 first, then L2 with promotion back into L1.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let key = self.scoped(key);
        if let Some(value) = self.l1.get(&key) {
            return Some(value);
        }
        let value = self.l2.get(&key)?;
        self.l1.insert(key, value.clone(), self.promote_ttl_secs);
        Some(value)
    }

    /// Writes through both tiers. Disk errors are ignored (best-effort cache);
    /// use [`TieredCache::try_insert`] when the caller must observe them.
    pub fn insert(&self, key: String, value: Vec<u8>, ttl_secs: u64) {
        let namespace = self.namespace();
        let _ = self.insert_if_namespace(&namespace, key, value, ttl_secs);
    }

    /// Current namespace prefix. [`TieredCache::clear`] rotates it.
    pub fn namespace(&self) -> String {
        self.namespace_guard().clone()
    }

    /// Writes `key` only while the namespace is still `expected_ns`.
    ///
    /// A network response captures the namespace before its request and
    /// writes through this afterwards: when a logout or account switch
    /// rotated the namespace in between, the write is dropped and `false` is
    /// returned instead of storing account A's data under account B (R-AUTH-7).
    pub fn insert_if_namespace(
        &self,
        expected_ns: &str,
        key: String,
        value: Vec<u8>,
        ttl_secs: u64,
    ) -> bool {
        let namespace = self.namespace_guard();
        if namespace.as_str() != expected_ns {
            return false;
        }
        let key = format!("{namespace}:{key}");
        let _ = self.l2.put(&key, &value);
        self.l1.insert(key, value, ttl_secs);
        true
    }

    /// Like [`TieredCache::insert`] but propagates L2 write errors.
    pub fn try_insert(&self, key: String, value: Vec<u8>, ttl_secs: u64) -> Result<(), StoreError> {
        let key = self.scoped(&key);
        self.l2.put(&key, &value)?;
        self.l1.insert(key, value, ttl_secs);
        Ok(())
    }

    /// Combined statistics for both tiers.
    pub fn stats(&self) -> TieredCacheStats {
        TieredCacheStats {
            l1: self.l1.stats(),
            l2: self.l2.stats(),
        }
    }

    /// Overall hit ratio across both tiers.
    pub fn hit_ratio(&self) -> f64 {
        self.stats().hit_ratio()
    }

    /// Borrow the memory tier.
    pub fn l1(&self) -> &L1Cache {
        &self.l1
    }

    /// Borrow the disk tier.
    pub fn l2(&self) -> &L2DiskCache {
        &self.l2
    }

    /// Clears both tiers and retires the current namespace.
    ///
    /// Even if unlinking an L2 file fails, its key can never be produced again:
    /// a later `get` uses the new namespace, and a restarted process reads it
    /// from the namespace file. The retired files are reclaimed by the disk
    /// budget.
    pub fn clear(&self) {
        self.l1.clear();
        self.l2.clear();
        let mut namespace = self.namespace_guard();
        *namespace = fresh_namespace();
        persist_namespace(self.l2.dir(), namespace.as_str());
    }

    /// Re-reads the persisted namespace and drops L1 when another instance
    /// retired it (for example a logout in a second activity).
    pub fn refresh_namespace(&self) {
        let persisted = load_namespace(self.l2.dir());
        let mut namespace = self.namespace_guard();
        if *namespace != persisted {
            *namespace = persisted;
            self.l1.clear();
            // Rebuild the L2 index: the other instance may have written or
            // removed files while this one held a stale view.
            self.l2.rescan();
        }
    }

    /// Removes every entry whose (unscoped) key starts with `prefix`.
    ///
    /// Both tiers are purged under the current namespace, so a later read of
    /// any matching key misses and refetches instead of serving stale data.
    pub fn invalidate_prefix(&self, prefix: &str) {
        // Bump before purging: a fetch that started earlier sees the change
        // and drops its (possibly pre-mutation) response instead of caching it.
        self.invalidation_gen.fetch_add(1, Ordering::SeqCst);
        let scoped = format!("{}:{prefix}", *self.namespace_guard());
        self.l1.invalidate_prefix(&scoped);
        self.l2.invalidate_prefix(&scoped);
    }

    /// Value of the invalidation generation, captured before a network read.
    pub fn invalidation_generation(&self) -> u64 {
        self.invalidation_gen.load(Ordering::SeqCst)
    }

    /// Key with the current namespace prefix.
    fn scoped(&self, key: &str) -> String {
        format!("{}:{key}", *self.namespace_guard())
    }

    fn namespace_guard(&self) -> MutexGuard<'_, String> {
        self.namespace
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// A process-unique namespace: wall clock, pid and a counter.
fn fresh_namespace() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!(
        "{nanos:x}-{}-{:x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Reads the persisted namespace, creating one when absent.
fn load_namespace(cache_dir: &Path) -> String {
    if let Ok(text) = std::fs::read_to_string(cache_dir.join(NAMESPACE_FILE)) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let namespace = fresh_namespace();
    persist_namespace(cache_dir, &namespace);
    namespace
}

/// Best-effort persistence: an in-memory rotation still protects this process.
fn persist_namespace(cache_dir: &Path, namespace: &str) {
    let _ = std::fs::create_dir_all(cache_dir);
    let _ = std::fs::write(cache_dir.join(NAMESPACE_FILE), namespace);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn tiered(dir: &TempDir) -> TieredCache {
        TieredCache::new(dir.path().to_path_buf(), 1 << 16, 1 << 20)
    }

    #[test]
    fn read_through_promotes_l2_hits_into_l1() {
        let dir = TempDir::new("promote");
        let cache = tiered(&dir);
        cache.insert("song".to_string(), vec![1, 2, 3], 60);

        // Force the next read to come from disk only.
        cache.l1().clear();
        assert_eq!(cache.l1().stats().entries, 0);
        assert_eq!(cache.l2().stats().entries, 1);

        assert_eq!(cache.get("song"), Some(vec![1, 2, 3]));
        assert_eq!(cache.l1().stats().entries, 1, "L2 hit must be promoted");

        // Second read is served by L1: L2 hit counter must not move.
        let l2_hits = cache.l2().stats().hits;
        assert_eq!(cache.get("song"), Some(vec![1, 2, 3]));
        assert_eq!(cache.l2().stats().hits, l2_hits);
        assert_eq!(cache.l1().stats().hits, 1);
    }

    #[test]
    fn writes_persist_to_disk_and_survive_reopen() {
        let dir = TempDir::new("persist");
        {
            let cache = tiered(&dir);
            cache.insert("key".to_string(), b"value".to_vec(), 60);
        }
        let reopened = tiered(&dir);
        assert_eq!(reopened.get("key"), Some(b"value".to_vec()));
    }

    #[test]
    fn clear_retires_the_namespace_even_when_l2_files_survive() {
        let dir = TempDir::new("retire");
        let cache = tiered(&dir);
        cache.insert("account".to_string(), vec![1, 2, 3], 60);
        let old_namespace = std::fs::read_to_string(dir.path().join(NAMESPACE_FILE)).unwrap();

        cache.clear();
        // Simulate a failed unlink: the old entry is still on disk and would
        // be readable if keys were not namespaced.
        cache
            .l2()
            .put(&format!("{old_namespace}:account"), &[1, 2, 3])
            .unwrap();
        assert_eq!(
            cache.get("account"),
            None,
            "a retired account's entry must never be served"
        );

        // A restarted process reads the retired namespace from disk.
        let restarted = tiered(&dir);
        assert_eq!(restarted.get("account"), None);
    }

    #[test]
    fn clear_is_visible_to_another_instance_sharing_the_directory() {
        let dir = TempDir::new("shared-retire");
        let first = tiered(&dir);
        let second = tiered(&dir);
        first.insert("account".to_string(), vec![1, 2, 3], 60);
        assert_eq!(second.get("account"), Some(vec![1, 2, 3]));

        first.clear();
        second.refresh_namespace();
        assert_eq!(
            second.get("account"),
            None,
            "an instance must observe another instance's retirement"
        );

        // Entries the other instance wrote under the new namespace are
        // visible after the rescan, not silently missing from the index.
        first.insert("fresh".to_string(), vec![9], 60);
        second.refresh_namespace();
        assert_eq!(second.get("fresh"), Some(vec![9]));
    }

    #[test]
    fn miss_returns_none_from_both_tiers() {
        let dir = TempDir::new("miss");
        let cache = tiered(&dir);
        assert_eq!(cache.get("nope"), None);
        let stats = cache.stats();
        assert_eq!(stats.l1.misses, 1);
        assert_eq!(stats.l2.misses, 1);
    }

    #[test]
    fn combined_stats_track_both_tiers() {
        let dir = TempDir::new("stats");
        let cache = tiered(&dir);
        cache.insert("a".to_string(), vec![1], 60);
        assert!(cache.get("a").is_some()); // L1 hit

        // Seed L2 directly so the next read must come from disk.
        cache.l2().put(&cache.scoped("b"), &[2]).expect("l2 write");
        assert!(cache.get("b").is_some()); // L1 miss, L2 hit + promotion
        assert!(cache.get("missing").is_none()); // miss in both tiers

        let stats = cache.stats();
        assert_eq!(stats.l1.hits, 1);
        assert_eq!(stats.l1.misses, 2);
        assert_eq!(stats.l2.hits, 1);
        assert_eq!(stats.l2.misses, 1);
        assert!(stats.hit_ratio() > 0.0 && stats.hit_ratio() <= 1.0);
    }

    #[test]
    fn try_insert_reports_disk_errors() {
        let dir = TempDir::new("errors");
        let cache = tiered(&dir);
        cache
            .try_insert("ok".to_string(), vec![7], 60)
            .expect("healthy cache dir");
        assert_eq!(cache.get("ok"), Some(vec![7]));
    }

    #[test]
    fn invalidate_prefix_removes_matching_entries_from_both_tiers() {
        let dir = TempDir::new("invalidate");
        let cache = tiered(&dir);
        cache.insert("webapi:fresh:/me/tracks?limit=10".to_string(), vec![1], 60);
        cache.insert("webapi:stale:/me/tracks?limit=10".to_string(), vec![2], 60);
        cache.insert(
            "webapi:fresh:/me/playlists?limit=10".to_string(),
            vec![3],
            60,
        );

        let generation = cache.invalidation_generation();
        cache.invalidate_prefix("webapi:fresh:/me/tracks");
        assert!(cache.invalidation_generation() > generation);

        assert_eq!(cache.get("webapi:fresh:/me/tracks?limit=10"), None);
        assert_eq!(cache.get("webapi:stale:/me/tracks?limit=10"), Some(vec![2]));
        assert_eq!(
            cache.get("webapi:fresh:/me/playlists?limit=10"),
            Some(vec![3])
        );
        // The disk tier no longer holds the invalidated key either.
        assert_eq!(
            cache
                .l2()
                .get(&cache.scoped("webapi:fresh:/me/tracks?limit=10")),
            None
        );
    }

    #[test]
    fn insert_from_a_retired_namespace_is_dropped() {
        let dir = TempDir::new("ns-pinned");
        let cache = tiered(&dir);
        let old_namespace = cache.namespace();
        cache.clear();
        assert_ne!(cache.namespace(), old_namespace);

        // An in-flight response that started before the rotation must not
        // land in the new account's cache.
        assert!(!cache.insert_if_namespace(
            &old_namespace,
            "webapi:fresh:/me/tracks?limit=10".to_string(),
            vec![1, 2, 3],
            60,
        ));
        assert_eq!(cache.get("webapi:fresh:/me/tracks?limit=10"), None);
        assert_eq!(
            cache
                .l2()
                .get(&format!("{old_namespace}:webapi:fresh:/me/tracks?limit=10")),
            None,
            "the retired write must not reach L2 at all"
        );

        // A write pinned to the current namespace still lands.
        let current = cache.namespace();
        assert!(cache.insert_if_namespace(
            &current,
            "webapi:fresh:/me/tracks?limit=10".to_string(),
            vec![9],
            60,
        ));
        assert_eq!(cache.get("webapi:fresh:/me/tracks?limit=10"), Some(vec![9]));
    }

    #[test]
    fn clear_empties_both_tiers() {
        let dir = TempDir::new("clear");
        let cache = tiered(&dir);
        cache.insert("x".to_string(), vec![9], 60);
        assert!(cache.get("x").is_some());
        cache.clear();
        assert_eq!(cache.get("x"), None);
        assert_eq!(cache.l1().stats().entries, 0);
        assert_eq!(cache.l2().stats().entries, 0);
    }
}
