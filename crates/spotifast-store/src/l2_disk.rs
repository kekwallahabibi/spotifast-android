//! On-disk L2 cache: compact binary files, CRC-32 integrity, atomic writes
//! and a strict byte budget with least-recently-used eviction.
//!
//! File layout (all integers little endian):
//!
//! ```text
//! [magic "SFST" 4][version u8 = 1][key_len u16][key bytes][data_len u32][data bytes][crc32 u32]
//! ```
//!
//! The CRC covers everything after the magic up to the checksum itself. Files
//! are named after a 128-bit hash of the key rendered as hex, so a hostile key
//! can never escape the cache directory. Writes go to a unique temporary file
//! in the same directory which is fsynced and then atomically renamed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::StoreError;

const MAGIC: [u8; 4] = *b"SFST";
const VERSION: u8 = 1;
const FILE_SUFFIX: &str = ".sfst";
const TMP_SUFFIX: &str = ".tmp";
/// magic + version + key_len + data_len + crc32
const HEADER_FIXED: usize = 4 + 1 + 2 + 4 + 4;

/// Snapshot of disk cache counters and occupancy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: u64,
    pub used_bytes: u64,
    pub max_bytes: u64,
    pub evictions: u64,
}

impl DiskCacheStats {
    /// Fraction of lookups served from disk (`0.0` when empty).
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

#[derive(Debug, Clone, Copy)]
struct EntryMeta {
    size: u64,
    last_used: u64,
}

#[derive(Default)]
struct DiskState {
    entries: HashMap<PathBuf, EntryMeta>,
    /// Entries that could be neither unlinked nor truncated: `get` treats
    /// them as misses so a failed purge can never serve stale data.
    blocked: HashSet<PathBuf>,
    used_bytes: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    clock: u64,
}

impl DiskState {
    fn load_from_disk(&mut self, dir: &Path, max_bytes: u64, cleanup_tmp: bool) {
        let Ok(read_dir) = fs::read_dir(dir) else {
            return;
        };
        let mut found: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !is_our_file_name(name) {
                continue;
            }
            if name.ends_with(TMP_SUFFIX) {
                // Leftover from an interrupted write: never a valid entry.
                // During a live rescan a temp file may still be written by
                // another instance, so only startup removes them.
                if cleanup_tmp {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_file() {
                    let mtime = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    found.push((path, metadata.len(), mtime));
                }
            }
        }
        // Oldest mtime first so it gets the smallest recency stamp.
        found.sort_by_key(|(_, _, mtime)| *mtime);
        for (order, (path, size, _)) in found.into_iter().enumerate() {
            self.entries.insert(
                path,
                EntryMeta {
                    size,
                    last_used: order as u64,
                },
            );
            self.used_bytes += size;
        }
        self.clock = self.entries.len() as u64;
        enforce_budget(self, max_bytes);
    }
}

/// Thread-safe disk cache.
pub struct L2DiskCache {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<DiskState>,
    tmp_counter: AtomicU64,
}

impl L2DiskCache {
    /// Opens (creating if needed) the cache directory with a strict byte budget.
    ///
    /// Existing entries beyond `max_bytes` are evicted oldest-first on open.
    pub fn open(dir: PathBuf, max_bytes: u64) -> Self {
        let _ = fs::create_dir_all(&dir);
        let mut state = DiskState::default();
        state.load_from_disk(&dir, max_bytes, true);
        Self {
            dir,
            max_bytes,
            state: Mutex::new(state),
            tmp_counter: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DiskState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Rebuilds the in-memory index from the directory.
    ///
    /// Needed when another instance changed the shared cache: files it wrote
    /// become visible and files it removed leave the budget accounting.
    pub fn rescan(&self) {
        let mut state = self.lock();
        *state = DiskState::default();
        state.load_from_disk(&self.dir, self.max_bytes, false);
    }

    /// Cache directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Configured byte budget.
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    fn path_for_key(&self, key: &str) -> PathBuf {
        self.dir.join(file_name_for_key(key))
    }

    fn tmp_path(&self, path: &Path, counter: u64) -> PathBuf {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("entry");
        self.dir.join(format!(
            "{name}.{}.{counter}{TMP_SUFFIX}",
            std::process::id()
        ))
    }

    /// Reads `key` from disk. Corrupt files are removed and reported as misses.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.path_for_key(key);
        let mut state = self.lock();
        if state.blocked.contains(&path) {
            // An earlier purge failed on this file: never serve it.
            state.misses += 1;
            return None;
        }
        state.clock += 1;
        let stamp = state.clock;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                state.misses += 1;
                return None;
            }
        };
        match decode_entry(key, &bytes) {
            Ok(data) => {
                state.hits += 1;
                if let Some(meta) = state.entries.get_mut(&path) {
                    meta.last_used = stamp;
                }
                Some(data)
            }
            Err(_) => {
                let _ = fs::remove_file(&path);
                if let Some(meta) = state.entries.remove(&path) {
                    state.used_bytes = state.used_bytes.saturating_sub(meta.size);
                }
                state.misses += 1;
                None
            }
        }
    }

    /// Atomically writes `data` under `key`, evicting old entries if needed.
    pub fn put(&self, key: &str, data: &[u8]) -> Result<(), StoreError> {
        let encoded = encode_entry(key, data)?;
        let size = encoded.len() as u64;
        if size > self.max_bytes {
            // Can never fit the budget: store nothing rather than break the cap.
            return Ok(());
        }

        let path = self.path_for_key(key);
        let counter = self.tmp_counter.fetch_add(1, Ordering::Relaxed);
        let tmp = self.tmp_path(&path, counter);
        {
            let mut file = fs::File::create(&tmp).map_err(StoreError::from)?;
            if let Err(error) = file.write_all(&encoded).and_then(|()| file.sync_all()) {
                drop(file);
                let _ = fs::remove_file(&tmp);
                return Err(StoreError::from(error));
            }
        }
        if let Err(error) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::from(error));
        }

        let mut state = self.lock();
        state.clock += 1;
        let stamp = state.clock;
        // A fresh valid entry replaces any earlier unpurgeable one.
        state.blocked.remove(&path);
        if let Some(old) = state.entries.insert(
            path,
            EntryMeta {
                size,
                last_used: stamp,
            },
        ) {
            state.used_bytes = state.used_bytes.saturating_sub(old.size);
        }
        state.used_bytes = state.used_bytes.saturating_add(size);
        enforce_budget(&mut state, self.max_bytes);
        Ok(())
    }

    /// Counter and occupancy snapshot.
    pub fn stats(&self) -> DiskCacheStats {
        let state = self.lock();
        DiskCacheStats {
            hits: state.hits,
            misses: state.misses,
            entries: state.entries.len() as u64,
            used_bytes: state.used_bytes,
            max_bytes: self.max_bytes,
            evictions: state.evictions,
        }
    }

    /// Removes every cached file whose key starts with `prefix`.
    ///
    /// The directory is scanned (another instance may have written files this
    /// index does not know) and keys are read from file headers *outside* the
    /// state lock, so a per-frame `stats()` caller is never blocked behind
    /// cache-sized I/O. Only the removal itself re-locks.
    pub fn invalidate_prefix(&self, prefix: &str) {
        let mut candidates: HashSet<PathBuf> = {
            let state = self.lock();
            state.entries.keys().cloned().collect()
        };
        if let Ok(read_dir) = fs::read_dir(&self.dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                // Skip a concurrent writer's temporary file: it is not an
                // entry yet (load_from_disk skips it for the same reason).
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_our_file_name(name) && !name.ends_with(TMP_SUFFIX))
                {
                    candidates.insert(path);
                }
            }
        }
        let victims: Vec<PathBuf> = candidates
            .into_iter()
            .filter(|path| match entry_key_of_file(path) {
                Some(key) => key.starts_with(prefix),
                // Unreadable header: fail closed and purge it rather than
                // leaving a possibly stale entry readable.
                None => true,
            })
            .collect();
        if victims.is_empty() {
            return;
        }
        let mut state = self.lock();
        for path in victims {
            let purged = match fs::remove_file(&path) {
                Ok(()) => true,
                // Already gone (another instance) is success.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                // `get` reads the hashed path directly, so a surviving file
                // would still be served. A zero-length file fails
                // `decode_entry` and is treated (and retried) as a miss.
                Err(_) => fs::write(&path, b"").is_ok(),
            };
            if purged {
                state.blocked.remove(&path);
            } else {
                // Unpurgeable, indexed or not: `get` must treat it as a miss.
                state.blocked.insert(path.clone());
            }
            if let Some(meta) = state.entries.remove(&path) {
                if purged {
                    state.used_bytes = state.used_bytes.saturating_sub(meta.size);
                } else {
                    // Keep it indexed so the accounting stays truthful.
                    state.entries.insert(path, meta);
                }
            }
        }
    }

    /// Removes every cached file and resets counters.
    pub fn clear(&self) {
        let mut state = self.lock();
        if let Ok(read_dir) = fs::read_dir(&self.dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_our_file_name)
                {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        *state = DiskState::default();
    }
}

fn enforce_budget(state: &mut DiskState, max_bytes: u64) {
    while state.used_bytes > max_bytes {
        let Some(victim) = state
            .entries
            .iter()
            .min_by_key(|(_, meta)| meta.last_used)
            .map(|(path, _)| path.clone())
        else {
            break;
        };
        let meta = state.entries.remove(&victim).expect("entry just selected");
        state.used_bytes = state.used_bytes.saturating_sub(meta.size);
        state.evictions += 1;
        let _ = fs::remove_file(&victim);
    }
}

/// True only for file names this cache writes: 32 hex characters plus suffix.
fn is_our_file_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() <= 32 || bytes[32] != b'.' {
        return false;
    }
    bytes[..32].iter().all(u8::is_ascii_hexdigit)
}

/// 128-bit key hash (two FNV-1a variants) rendered as hex.
fn file_name_for_key(key: &str) -> String {
    fn fnv1a(seed: u64, data: &[u8]) -> u64 {
        let mut hash = seed;
        for &byte in data {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    let first = fnv1a(0xcbf2_9ce4_8422_2325, key.as_bytes());
    let second = fnv1a(0x9e37_79b9_7f4a_7c15 ^ first, key.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(32 + FILE_SUFFIX.len());
    for byte in first.to_le_bytes().into_iter().chain(second.to_le_bytes()) {
        name.push(HEX[usize::from(byte >> 4)] as char);
        name.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    name.push_str(FILE_SUFFIX);
    name
}

fn encode_entry(key: &str, data: &[u8]) -> Result<Vec<u8>, StoreError> {
    let key_len = u16::try_from(key.len())
        .map_err(|_| StoreError::Corrupt(format!("cache key too long: {}", key.len())))?;
    let data_len = u32::try_from(data.len())
        .map_err(|_| StoreError::Corrupt(format!("cache value too large: {}", data.len())))?;

    let mut out = Vec::with_capacity(HEADER_FIXED + key.len() + data.len());
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(data);
    let crc = spotifast_crypto::crc32::crc32_ieee(&out[4..]);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Reads the key stored in an entry file's header without loading its payload.
fn entry_key_of_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 7];
    file.read_exact(&mut header).ok()?;
    if header[..4] != MAGIC || header[4] != VERSION {
        return None;
    }
    let key_len = usize::from(u16::from_le_bytes([header[5], header[6]]));
    let mut key = vec![0u8; key_len];
    file.read_exact(&mut key).ok()?;
    String::from_utf8(key).ok()
}

fn decode_entry(expected_key: &str, bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
    if bytes.len() < HEADER_FIXED {
        return Err(StoreError::Corrupt("cache file too short".to_string()));
    }
    if bytes[..4] != MAGIC {
        return Err(StoreError::Corrupt("bad cache magic".to_string()));
    }
    if bytes[4] != VERSION {
        return Err(StoreError::Corrupt(format!(
            "unsupported cache version {}",
            bytes[4]
        )));
    }
    let key_len = usize::from(u16::from_le_bytes([bytes[5], bytes[6]]));
    let key_end = 7 + key_len;
    if bytes.len() < key_end + 4 + 4 {
        return Err(StoreError::Corrupt("cache file truncated".to_string()));
    }
    let key = std::str::from_utf8(&bytes[7..key_end])
        .map_err(|_| StoreError::Corrupt("invalid UTF-8 cache key".to_string()))?;
    if key != expected_key {
        return Err(StoreError::Corrupt(
            "cache key does not match hashed file name".to_string(),
        ));
    }
    let data_len = u32::from_le_bytes([
        bytes[key_end],
        bytes[key_end + 1],
        bytes[key_end + 2],
        bytes[key_end + 3],
    ]) as usize;
    let data_start = key_end + 4;
    let data_end = data_start
        .checked_add(data_len)
        .ok_or_else(|| StoreError::Corrupt("cache length overflow".to_string()))?;
    if bytes.len() != data_end + 4 {
        return Err(StoreError::Corrupt(
            "cache file length mismatch".to_string(),
        ));
    }
    let stored_crc = u32::from_le_bytes([
        bytes[data_end],
        bytes[data_end + 1],
        bytes[data_end + 2],
        bytes[data_end + 3],
    ]);
    let actual_crc = spotifast_crypto::crc32::crc32_ieee(&bytes[4..data_end]);
    if stored_crc != actual_crc {
        return Err(StoreError::Corrupt(format!(
            "CRC mismatch: stored {stored_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }
    Ok(bytes[data_start..data_end].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::sync::Arc;

    fn open_cache(dir: &TempDir, max_bytes: u64) -> L2DiskCache {
        L2DiskCache::open(dir.path().to_path_buf(), max_bytes)
    }

    fn disk_files(cache: &L2DiskCache) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(cache.dir())
            .expect("read cache dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        files
    }

    #[test]
    fn put_get_roundtrip_and_miss() {
        let dir = TempDir::new("roundtrip");
        let cache = open_cache(&dir, 1 << 20);
        assert_eq!(cache.get("missing"), None);
        cache.put("alpha", b"hello world").expect("put");
        assert_eq!(cache.get("alpha"), Some(b"hello world".to_vec()));

        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.entries, 1);
        assert!(stats.used_bytes > 0);
        assert_eq!(stats.max_bytes, 1 << 20);
    }

    #[test]
    fn file_has_magic_and_version_header() {
        let dir = TempDir::new("header");
        let cache = open_cache(&dir, 1 << 20);
        cache.put("k", b"v").expect("put");
        let path = cache.path_for_key("k");
        let bytes = fs::read(path).expect("read cache file");
        assert_eq!(&bytes[..4], b"SFST");
        assert_eq!(bytes[4], 1);
    }

    #[test]
    fn persists_across_reopen() {
        let dir = TempDir::new("reopen");
        {
            let cache = open_cache(&dir, 1 << 20);
            cache.put("persisted", &[1, 2, 3, 4]).expect("put");
        }
        let reopened = open_cache(&dir, 1 << 20);
        assert_eq!(reopened.get("persisted"), Some(vec![1, 2, 3, 4]));
        assert_eq!(reopened.stats().entries, 1);
    }

    #[test]
    fn corrupt_data_is_rejected_and_removed() {
        let dir = TempDir::new("crc");
        let cache = open_cache(&dir, 1 << 20);
        cache.put("key", b"payload").expect("put");
        let path = cache.path_for_key("key");
        let mut bytes = fs::read(&path).expect("read");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff; // corrupt CRC
        fs::write(&path, &bytes).expect("write corrupt");
        assert_eq!(cache.get("key"), None);
        assert!(!path.exists(), "corrupt file must be removed");
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn corrupt_payload_is_rejected() {
        let dir = TempDir::new("payload");
        let cache = open_cache(&dir, 1 << 20);
        cache.put("key", b"payload").expect("put");
        let path = cache.path_for_key("key");
        let mut bytes = fs::read(&path).expect("read");
        let index = bytes.len() - 8; // inside data, before CRC
        bytes[index] ^= 0x01;
        fs::write(&path, &bytes).expect("write corrupt");
        assert_eq!(cache.get("key"), None);
    }

    #[test]
    fn bad_magic_and_truncation_are_rejected() {
        let dir = TempDir::new("magic");
        let cache = open_cache(&dir, 1 << 20);

        cache.put("magic", b"data").expect("put");
        let path = cache.path_for_key("magic");
        let mut bytes = fs::read(&path).expect("read");
        bytes[0] = b'X';
        fs::write(&path, &bytes).expect("write corrupt");
        assert_eq!(cache.get("magic"), None);

        cache.put("short", b"data").expect("put");
        let path = cache.path_for_key("short");
        let bytes = fs::read(&path).expect("read");
        fs::write(&path, &bytes[..3]).expect("write truncated");
        assert_eq!(cache.get("short"), None);
    }

    #[test]
    fn atomic_write_leaves_no_temp_files() {
        let dir = TempDir::new("atomic");
        let cache = open_cache(&dir, 1 << 20);
        for i in 0..20 {
            cache.put(&format!("key-{i}"), &[i as u8; 32]).expect("put");
        }
        for path in disk_files(&cache) {
            let name = path.file_name().and_then(|n| n.to_str()).expect("name");
            assert!(name.ends_with(FILE_SUFFIX), "unexpected file {name}");
            assert!(is_our_file_name(name));
        }
    }

    #[test]
    fn strict_byte_cap_evicts_oldest() {
        let dir = TempDir::new("evict");
        let cache = open_cache(&dir, 150);
        cache.put("k0", &[0u8; 40]).expect("put");
        cache.put("k1", &[1u8; 40]).expect("put");
        cache.put("k2", &[2u8; 40]).expect("put");

        let stats = cache.stats();
        assert!(
            stats.used_bytes <= 150,
            "used {} exceeds cap",
            stats.used_bytes
        );
        assert!(stats.evictions >= 1);
        assert_eq!(cache.get("k0"), None, "oldest entry must be evicted");
        assert_eq!(cache.get("k2"), Some(vec![2u8; 40]));
    }

    #[test]
    fn reopen_enforces_reduced_budget() {
        let dir = TempDir::new("reopen-evict");
        {
            let cache = open_cache(&dir, 1 << 20);
            for i in 0..8 {
                cache.put(&format!("k{i}"), &[i as u8; 20]).expect("put");
            }
            assert_eq!(cache.stats().entries, 8);
        }
        let cache = open_cache(&dir, 120);
        let stats = cache.stats();
        assert!(stats.used_bytes <= 120);
        assert!(stats.entries < 8);
    }

    #[test]
    fn oversize_entry_is_not_stored() {
        let dir = TempDir::new("oversize");
        let cache = open_cache(&dir, 32);
        cache.put("big", &[0u8; 128]).expect("put");
        assert_eq!(cache.get("big"), None);
        assert_eq!(cache.stats().entries, 0);
        assert!(disk_files(&cache).is_empty());
    }

    #[test]
    fn hostile_keys_never_escape_the_cache_dir() {
        let dir = TempDir::new("traversal");
        let cache = open_cache(&dir, 1 << 20);
        let hostile = ["../../evil", "/etc/passwd", "a/b/c", "..\\..\\win", ""];
        for key in hostile {
            cache.put(key, b"safe").expect("put");
            assert_eq!(cache.get(key), Some(b"safe".to_vec()));
        }
        for path in disk_files(&cache) {
            assert_eq!(path.parent(), Some(cache.dir()));
            let name = path.file_name().and_then(|n| n.to_str()).expect("name");
            assert!(is_our_file_name(name), "unexpected file name {name}");
        }
    }

    #[test]
    fn distinct_keys_get_distinct_files() {
        let dir = TempDir::new("distinct");
        let cache = open_cache(&dir, 1 << 20);
        cache.put("one", b"1").expect("put");
        cache.put("two", b"2").expect("put");
        assert_ne!(cache.path_for_key("one"), cache.path_for_key("two"));
        assert_eq!(cache.stats().entries, 2);
    }

    #[test]
    fn clear_removes_files_and_resets_stats() {
        let dir = TempDir::new("clear");
        let cache = open_cache(&dir, 1 << 20);
        cache.put("a", b"1").expect("put");
        cache.put("b", b"2").expect("put");
        assert!(cache.get("a").is_some());
        cache.clear();
        assert!(disk_files(&cache).is_empty());
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.used_bytes, 0);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 0);
        assert_eq!(cache.get("a"), None);
    }

    #[test]
    fn concurrent_puts_and_gets() {
        let dir = TempDir::new("concurrent");
        let cache = Arc::new(open_cache(&dir, 1 << 20));
        let mut handles = Vec::new();
        for thread in 0..4u32 {
            let cache = Arc::clone(&cache);
            handles.push(std::thread::spawn(move || {
                for i in 0..25u32 {
                    let key = format!("t{thread}-k{i}");
                    let value = vec![i as u8; 16];
                    cache.put(&key, &value).expect("put");
                    assert_eq!(cache.get(&key), Some(value));
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread");
        }
        assert_eq!(cache.stats().entries, 100);
        let stats = cache.stats();
        assert!(stats.used_bytes <= 1 << 20);
    }
}
