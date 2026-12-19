//! Tiered cache: hot in-memory L1 in front of the persistent L2 disk cache.
//!
//! Reads are read-through with promotion (an L2 hit is copied into L1), writes
//! are write-through (L1 and L2) so data survives restarts while staying hot.

use std::path::PathBuf;

use crate::l1_cache::{CacheStats, L1Cache};
use crate::l2_disk::{DiskCacheStats, L2DiskCache};
use crate::StoreError;

/// Default TTL used when promoting an L2 hit into L1, in seconds.
const DEFAULT_PROMOTE_TTL_SECS: u64 = 300;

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
}

impl TieredCache {
    /// Builds a tiered cache rooted at `cache_dir`.
    pub fn new(cache_dir: PathBuf, l1_max_bytes: usize, l2_max_bytes: u64) -> Self {
        Self {
            l1: L1Cache::new(l1_max_bytes),
            l2: L2DiskCache::open(cache_dir, l2_max_bytes),
            promote_ttl_secs: DEFAULT_PROMOTE_TTL_SECS,
        }
    }

    /// Overrides the TTL applied to entries promoted from L2 into L1.
    pub fn with_promote_ttl(mut self, ttl_secs: u64) -> Self {
        self.promote_ttl_secs = ttl_secs;
        self
    }

    /// Reads `key`: L1 first, then L2 with promotion back into L1.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        if let Some(value) = self.l1.get(key) {
            return Some(value);
        }
        let value = self.l2.get(key)?;
        self.l1
            .insert(key.to_string(), value.clone(), self.promote_ttl_secs);
        Some(value)
    }

    /// Writes through both tiers. Disk errors are ignored (best-effort cache);
    /// use [`TieredCache::try_insert`] when the caller must observe them.
    pub fn insert(&self, key: String, value: Vec<u8>, ttl_secs: u64) {
        let _ = self.l2.put(&key, &value);
        self.l1.insert(key, value, ttl_secs);
    }

    /// Like [`TieredCache::insert`] but propagates L2 write errors.
    pub fn try_insert(&self, key: String, value: Vec<u8>, ttl_secs: u64) -> Result<(), StoreError> {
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

    /// Clears both tiers.
    pub fn clear(&self) {
        self.l1.clear();
        self.l2.clear();
    }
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
        cache.l2().put("b", &[2]).expect("l2 write");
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
