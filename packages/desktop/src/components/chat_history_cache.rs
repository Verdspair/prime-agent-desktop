//! Bounded, thread-local data caches for long chat history rendering.
//!
//! Caches pure Rust artifacts only (ASTs, highlight ranges, rich output trees, strings).
//! Never caches `AnyElement` or other GPUI arena handles, which are freed at the end of each draw frame.
//! Uses FNV-1a 64 hashing and O(1) hash lookups so 500+ unchanged blocks do not re-parse Markdown or
//! re-run `serde_json` / Python literal parsing on every scroll repaint frame.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use crate::components::rich_value::{RichValue, StdoutAnalysis};

/// FNV-1a 64-bit hasher (fast for short keys and deterministic across runs).
#[derive(Default)]
pub(crate) struct FnvHasher(u64);

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 { 0xcbf29ce484222325 } else { self.0 };
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }
}

/// Fast 64-bit content hash over 8-byte lanes (much faster than byte-by-byte FNV in debug builds).
#[inline]
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    const K1: u64 = 0x9e3779b97f4a7c15;
    const K2: u64 = 0xbf58476d1ce4e5b9;
    let mut h = 0xcbf29ce484222325u64 ^ (bytes.len() as u64).wrapping_mul(K1);
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let arr: [u8; 8] = c.try_into().unwrap();
        let v = u64::from_le_bytes(arr);
        h ^= v.wrapping_mul(K1);
        h = h.rotate_left(27).wrapping_mul(K2).wrapping_add(0x165667b19e3779f9);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= (b as u64) << (i * 8);
        }
        h ^= tail.wrapping_mul(K2);
        h = h.rotate_left(23).wrapping_mul(K1);
    }
    h ^= h >> 31;
    h
}

/// Fast hasher type alias used by the map-backed caches.
pub(crate) type FnvBuildHasher = BuildHasherDefault<FnvHasher>;
type HashMapFnv<K, V> = HashMap<K, V, FnvBuildHasher>;

/// Cache statistics exposed for tests and diagnostics.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
}

impl CacheStats {
    #[allow(dead_code)]
    pub fn hit_rate(self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 { 0.0 } else { self.hits as f64 / total as f64 }
    }
}

struct ByteEntry<V> {
    value: Arc<V>,
    last_used: u64,
    weight: usize,
}

/// Bounded LRU cache keyed by exact string content, indexed by content hash + length bucket so lookups
/// hash the query once (8-byte lane hash) and only compare string bytes on hash bucket match.
pub(crate) struct StringKeyedCache<V> {
    map: HashMap<u64, Vec<(Arc<str>, ByteEntry<V>)>, FnvBuildHasher>,
    len: usize,
    max_entries: usize,
    max_total_weight: usize,
    total_weight: usize,
    clock: u64,
    hits: u64,
    misses: u64,
}

impl<V> StringKeyedCache<V> {
    pub fn new(max_entries: usize, max_total_weight: usize) -> Self {
        Self {
            map: HashMap::with_hasher(FnvBuildHasher::default()),
            len: 0,
            max_entries: max_entries.max(1),
            max_total_weight: max_total_weight.max(1),
            total_weight: 0,
            clock: 0,
            hits: 0,
            misses: 0,
        }
    }

    #[inline]
    fn key_hash(key: &str) -> u64 {
        // Bucket hash over length + first 256 bytes + last 256 bytes: O(1) per lookup even on 100KB messages.
        // Exact full-string equality is still checked on bucket match (`k == key`), so collisions never produce false hits.
        let b = key.as_bytes();
        let edge = b.len().min(256);
        let mut h = fnv1a64(&b[..edge]);
        if b.len() > edge {
            h ^= fnv1a64(&b[b.len() - edge..]).rotate_left(19);
        }
        h ^ (b.len() as u64).wrapping_mul(0x9e3779b97f4a7c15)
    }

    pub fn get(&mut self, key: &str) -> Option<Arc<V>> {
        self.clock += 1;
        let h = Self::key_hash(key);
        if let Some(bucket) = self.map.get_mut(&h) {
            for (k, e) in bucket.iter_mut() {
                if k.len() == key.len() && k.as_ref() == key {
                    e.last_used = self.clock;
                    self.hits += 1;
                    return Some(e.value.clone());
                }
            }
        }
        self.misses += 1;
        None
    }

    pub fn insert(&mut self, key: Arc<str>, value: Arc<V>, weight: usize) {
        if weight > self.max_total_weight {
            return;
        }
        self.clock += 1;
        let h = Self::key_hash(key.as_ref());
        let bucket = self.map.entry(h).or_insert_with(Vec::new);
        if let Some((_, e)) = bucket.iter_mut().find(|(k, _)| k.len() == key.len() && k.as_ref() == key.as_ref()) {
            self.total_weight = self.total_weight.saturating_sub(e.weight) + weight;
            e.weight = weight;
            e.last_used = self.clock;
            e.value = value;
        } else {
            bucket.push((key, ByteEntry { value, last_used: self.clock, weight }));
            self.len += 1;
            self.total_weight += weight;
        }
        self.evict_to_budget();
    }

    fn evict_to_budget(&mut self) {
        while self.len > self.max_entries || self.total_weight > self.max_total_weight {
            // Find globally oldest (bucket_hash, key_string) pair.
            let mut best: Option<(u64, u64, Arc<str>, usize)> = None;
            for (bh, bucket) in self.map.iter() {
                for (k, e) in bucket.iter() {
                    if best.as_ref().map(|(_, t, _, _)| e.last_used < *t).unwrap_or(true) {
                        best = Some((*bh, e.last_used, k.clone(), e.weight));
                    }
                }
            }
            let Some((bh, _, oldest_key, _)) = best else { break; };
            if let Some(bucket) = self.map.get_mut(&bh) {
                if let Some(pos) = bucket.iter().position(|(k, _)| k == &oldest_key) {
                    let (_, rem) = bucket.remove(pos);
                    self.total_weight = self.total_weight.saturating_sub(rem.weight);
                    self.len -= 1;
                }
                if bucket.is_empty() { self.map.remove(&bh); }
            }
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> CacheStats {
        CacheStats { hits: self.hits, misses: self.misses, entries: self.len }
    }
}

/// Bounded LRU cache keyed by `(content_hash, byte_len)` for large inputs that should not be copied into the key.
pub(crate) struct ContentKeyedCache<V> {
    map: HashMapFnv<(u64, usize), ByteEntry<V>>,
    max_entries: usize,
    max_total_weight: usize,
    total_weight: usize,
    clock: u64,
    hits: u64,
    misses: u64,
}

impl<V> ContentKeyedCache<V> {
    pub fn new(max_entries: usize, max_total_weight: usize) -> Self {
        Self {
            map: HashMap::with_hasher(FnvBuildHasher::default()),
            max_entries: max_entries.max(1),
            max_total_weight: max_total_weight.max(1),
            total_weight: 0,
            clock: 0,
            hits: 0,
            misses: 0,
        }
    }

    #[inline]
    pub fn key_for(text: &str) -> (u64, usize) {
        (fnv1a64(text.as_bytes()), text.len())
    }

    pub fn get(&mut self, key: (u64, usize)) -> Option<Arc<V>> {
        self.clock += 1;
        if let Some(e) = self.map.get_mut(&key) {
            e.last_used = self.clock;
            self.hits += 1;
            Some(e.value.clone())
        } else {
            self.misses += 1;
            None
        }
    }

    pub fn insert(&mut self, key: (u64, usize), value: Arc<V>, weight: usize) {
        if weight > self.max_total_weight {
            return;
        }
        self.clock += 1;
        if let Some(mut old) = self.map.remove(&key) {
            self.total_weight = self.total_weight.saturating_sub(old.weight);
            old.weight = weight;
            old.last_used = self.clock;
            old.value = value;
            self.total_weight += weight;
            self.map.insert(key, old);
        } else {
            self.map.insert(key, ByteEntry { value, last_used: self.clock, weight });
            self.total_weight += weight;
        }
        self.evict_to_budget();
    }

    fn evict_to_budget(&mut self) {
        while self.map.len() > self.max_entries || self.total_weight > self.max_total_weight {
            let Some((oldest_key, _)) = self.map.iter().min_by_key(|(_, e)| e.last_used) else {
                break;
            };
            let k = *oldest_key;
            if let Some(rem) = self.map.remove(&k) {
                self.total_weight = self.total_weight.saturating_sub(rem.weight);
            }
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> CacheStats {
        CacheStats { hits: self.hits, misses: self.misses, entries: self.map.len() }
    }
}

/// Cached `RichValue` for a `result` string (`is_structured` + tree).
pub(crate) struct RichResultCache {
    inner: ContentKeyedCache<RichValue>,
}

impl RichResultCache {
    pub fn get_or_parse(&mut self, result: &str) -> Arc<RichValue> {
        let key = ContentKeyedCache::<RichValue>::key_for(result);
        if let Some(hit) = self.inner.get(key) {
            return hit;
        }
        let rv = Arc::new(RichValue::from_text_repr(result));
        self.inner.insert(key, rv.clone(), result.len().max(256) * 4);
        rv
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> CacheStats { self.inner.stats() }
    pub fn new(max_entries: usize, max_total_weight: usize) -> Self {
        Self { inner: ContentKeyedCache::new(max_entries, max_total_weight) }
    }
}

/// Cached `StdoutAnalysis` for a `stdout` string. Stored as `Arc` so render never deep-clones `RichValue` trees.
pub(crate) struct StdoutAnalysisCache {
    inner: ContentKeyedCache<StdoutAnalysis>,
}

impl StdoutAnalysisCache {
    pub fn get_or_analyze(&mut self, stdout: &str) -> Arc<StdoutAnalysis> {
        let key = ContentKeyedCache::<StdoutAnalysis>::key_for(stdout);
        if let Some(hit) = self.inner.get(key) {
            return hit;
        }
        let analysis = Arc::new(crate::components::rich_value::analyze_stdout(stdout));
        self.inner.insert(key, analysis.clone(), stdout.len().max(256) * 4);
        analysis
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> CacheStats { self.inner.stats() }
    pub fn new(max_entries: usize, max_total_weight: usize) -> Self {
        Self { inner: ContentKeyedCache::new(max_entries, max_total_weight) }
    }
}

thread_local! {
    static STDOUT_CACHE: RefCell<StdoutAnalysisCache> =
        RefCell::new(StdoutAnalysisCache::new(256, 32 * 1024 * 1024));
    static RICH_RESULT_CACHE: RefCell<RichResultCache> =
        RefCell::new(RichResultCache::new(256, 32 * 1024 * 1024));
}

/// Thread-local entry point used by `cards::code_cell_card` for output analysis (with cache stats counters).
pub(crate) fn analyze_stdout_cached(stdout: &str) -> Arc<StdoutAnalysis> {
    STDOUT_CACHE.with(|c| c.borrow_mut().get_or_analyze(stdout))
}

pub(crate) fn rich_result_cached(result: &str) -> Arc<RichValue> {
    RICH_RESULT_CACHE.with(|c| c.borrow_mut().get_or_parse(result))
}

#[allow(dead_code)]
pub(crate) fn stdout_cache_stats() -> CacheStats {
    STDOUT_CACHE.with(|c| c.borrow().stats())
}

#[allow(dead_code)]
pub(crate) fn rich_result_cache_stats() -> CacheStats {
    RICH_RESULT_CACHE.with(|c| c.borrow().stats())
}

/// Clear rich-output caches (used by benchmarks to measure uncached baseline vs cached steady-state).
#[allow(dead_code)]
pub(crate) fn clear_rich_caches_for_test() {
    STDOUT_CACHE.with(|c| *c.borrow_mut() = StdoutAnalysisCache::new(256, 32 * 1024 * 1024));
    RICH_RESULT_CACHE.with(|c| *c.borrow_mut() = RichResultCache::new(256, 32 * 1024 * 1024));
}

/// Tiny refcounted string intern cache for per-frame event closures that capture long immutable text
/// (e.g. right-click context menu closures on assistant messages) without deep-copying the text every frame.
struct RcTextCache {
    map: HashMapFnv<(u64, usize), (Arc<str>, u64)>,
    clock: u64,
    max_entries: usize,
}

impl RcTextCache {
    fn new(max_entries: usize) -> Self {
        Self { map: HashMap::with_hasher(FnvBuildHasher::default()), clock: 0, max_entries }
    }

    fn get(&mut self, text: &str) -> Arc<str> {
        self.clock += 1;
        let key = (fnv1a64(text.as_bytes()), text.len());
        if let Some((arc, last)) = self.map.get_mut(&key) {
            *last = self.clock;
            return arc.clone();
        }
        if self.map.len() >= self.max_entries {
            let oldest = self.map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| *k);
            if let Some(k) = oldest { self.map.remove(&k); }
        }
        let arc: Arc<str> = Arc::from(text);
        self.map.insert(key, (arc.clone(), self.clock));
        arc
    }
}

thread_local! {
    static CLOSURE_TEXT_CACHE: RefCell<RcTextCache> = RefCell::new(RcTextCache::new(512));
}

/// Get an `Arc<str>` handle for a block text with O(len) hashing and O(1) `Arc` clone, avoiding per-frame `String` copies.
pub(crate) fn shared_block_text(text: &str) -> Arc<str> {
    CLOSURE_TEXT_CACHE.with(|c| c.borrow_mut().get(text))
}


thread_local! {
    static CODE_SUMMARY_CACHE: RefCell<ContentKeyedCache<(String, usize)>> =
        RefCell::new(ContentKeyedCache::new(512, 16 * 1024 * 1024));
}

/// Cached `(code_summary, non_empty_lines)` for a code cell. `code` content + fallback flags determine the output exactly.
pub(crate) fn code_summary_and_lines_cached(code: &str, status: &str, has_output: bool, code_default: bool) -> Arc<(String, usize)> {
    let mut h = fnv1a64(code.as_bytes());
    for &b in status.as_bytes().iter().chain(&[if has_output { 1u8 } else { 0u8 }, if code_default { 1u8 } else { 0u8 }]) {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let key = (h, code.len());
    CODE_SUMMARY_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if let Some(hit) = cache.get(key) { return hit; }
        let summary = crate::components::cards::code_cell_code_summary(code, has_output, status);
        let non_empty = if code_default { 0 } else { code.lines().filter(|l| !l.trim().is_empty()).count() };
        let weight = code.len().min(1024 * 1024).max(128) * 2;
        let entry = Arc::new((summary, non_empty));
        cache.insert(key, entry.clone(), weight);
        entry
    })
}
