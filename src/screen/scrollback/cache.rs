use super::types::{Chunk, CHUNK_CACHE_CAPACITY};
use ahash::AHashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub(super) struct CachedChunk {
    pub(super) chunk_id: usize,
    pub(super) chunk: Arc<Chunk>,
    pub(super) bytes: usize,
    pub(super) access_tick: u64,
}

pub(super) struct LocalChunkCache {
    pub(super) entries: Vec<CachedChunk>,
}

impl LocalChunkCache {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(super) fn get(&mut self, chunk_id: usize, tick: u64) -> Option<Arc<Chunk>> {
        if let Some(entry) = self.entries.iter_mut().find(|c| c.chunk_id == chunk_id) {
            entry.access_tick = tick;
            return Some(Arc::clone(&entry.chunk));
        }
        None
    }

    fn insert(
        &mut self,
        chunk_id: usize,
        chunk: Arc<Chunk>,
        bytes: usize,
        tick: u64,
        max_entries: usize,
    ) {
        if max_entries == 0 {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|c| c.chunk_id == chunk_id) {
            entry.chunk = chunk;
            entry.bytes = bytes;
            entry.access_tick = tick;
            return;
        }
        while self.entries.len() >= max_entries {
            if let Some((oldest_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.access_tick)
            {
                self.entries.swap_remove(oldest_idx);
            } else {
                break;
            }
        }
        self.entries.push(CachedChunk {
            chunk_id,
            chunk,
            bytes,
            access_tick: tick,
        });
    }

    fn remove(&mut self, chunk_id: usize) {
        if let Some(pos) = self.entries.iter().position(|c| c.chunk_id == chunk_id) {
            self.entries.swap_remove(pos);
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    pub(super) fn total_bytes(&self) -> usize {
        self.entries.iter().map(|c| c.bytes).sum()
    }
}

pub const GLOBAL_SCROLLBACK_CACHE_MAX_CHUNKS: usize = 24;
pub const GLOBAL_SCROLLBACK_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;

struct ResidentEntry {
    storage_id: u64,
    chunk_idx: usize,
    bytes: usize,
    access_tick: u64,
    in_global: bool,
    in_local: bool,
}

/// Global LRU cache for deserialized disk chunks across all terminal panes,
/// enforcing a deduplicated aggregate byte ceiling across both global and per-storage caches.
pub struct GlobalScrollbackCache {
    chunks: Vec<GlobalCachedChunk>,
    local_caches: Vec<(u64, Weak<Mutex<LocalChunkCache>>)>,
    scratch_index: AHashMap<(u64, usize), usize>,
    scratch_entries: Vec<ResidentEntry>,
    resident_bytes_upper_bound: usize,
    max_chunks: usize,
    max_bytes: usize,
    shared_tick: Arc<AtomicU64>,
}

struct GlobalCachedChunk {
    storage_id: u64,
    chunk_idx: usize,
    chunk: Arc<Chunk>,
    bytes: usize,
    access_tick: u64,
}

impl GlobalScrollbackCache {
    pub fn new(max_chunks: usize) -> Self {
        Self::with_limits(max_chunks, GLOBAL_SCROLLBACK_CACHE_MAX_BYTES)
    }

    pub fn with_byte_budget(max_bytes: usize) -> Self {
        Self::with_limits(GLOBAL_SCROLLBACK_CACHE_MAX_CHUNKS, max_bytes)
    }

    pub fn with_limits(max_chunks: usize, max_bytes: usize) -> Self {
        Self {
            chunks: Vec::with_capacity(max_chunks.min(64)),
            local_caches: Vec::new(),
            scratch_index: AHashMap::new(),
            scratch_entries: Vec::new(),
            resident_bytes_upper_bound: 0,
            max_chunks,
            max_bytes,
            shared_tick: Arc::new(AtomicU64::new(1)),
        }
    }

    fn next_tick(&self) -> u64 {
        self.shared_tick.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn shared_tick_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared_tick)
    }

    fn register_local(&mut self, storage_id: u64, local: &Arc<Mutex<LocalChunkCache>>) {
        self.local_caches.retain(|(_, w)| w.strong_count() > 0);
        if !self.local_caches.iter().any(|(id, _)| *id == storage_id) {
            self.local_caches.push((storage_id, Arc::downgrade(local)));
        }
    }

    fn dedup_resident_entries_into_scratch(&mut self) -> usize {
        self.local_caches.retain(|(_, w)| w.strong_count() > 0);
        self.scratch_index.clear();
        self.scratch_entries.clear();

        for c in &self.chunks {
            let idx = self.scratch_entries.len();
            self.scratch_index
                .insert((c.storage_id, c.chunk_idx), idx);
            self.scratch_entries.push(ResidentEntry {
                storage_id: c.storage_id,
                chunk_idx: c.chunk_idx,
                bytes: c.bytes,
                access_tick: c.access_tick,
                in_global: true,
                in_local: false,
            });
        }

        for (storage_id, weak_local) in &self.local_caches {
            let Some(local_arc) = weak_local.upgrade() else {
                continue;
            };
            let Ok(local) = local_arc.lock() else {
                continue;
            };
            for lc in &local.entries {
                if let Some(&idx) = self.scratch_index.get(&(*storage_id, lc.chunk_id)) {
                    let entry = &mut self.scratch_entries[idx];
                    entry.in_local = true;
                    entry.bytes = entry.bytes.max(lc.bytes);
                    entry.access_tick = entry.access_tick.max(lc.access_tick);
                } else {
                    let idx = self.scratch_entries.len();
                    self.scratch_index
                        .insert((*storage_id, lc.chunk_id), idx);
                    self.scratch_entries.push(ResidentEntry {
                        storage_id: *storage_id,
                        chunk_idx: lc.chunk_id,
                        bytes: lc.bytes,
                        access_tick: lc.access_tick,
                        in_global: false,
                        in_local: true,
                    });
                }
            }
        }

        let total_bytes = self.scratch_entries.iter().map(|e| e.bytes).sum();
        self.resident_bytes_upper_bound = total_bytes;
        total_bytes
    }

    fn evict_entry_everywhere(&mut self, storage_id: u64, chunk_idx: usize, in_global: bool, in_local: bool) {
        if in_global
            && let Some(pos) = self
                .chunks
                .iter()
                .position(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)
        {
            self.chunks.swap_remove(pos);
        }
        if in_local
            && let Some((_, weak_local)) = self.local_caches.iter().find(|(id, _)| *id == storage_id)
            && let Some(local_arc) = weak_local.upgrade()
            && let Ok(mut local) = local_arc.lock()
        {
            local.remove(chunk_idx);
        }
    }

    fn evict_to_fit(&mut self, incoming_key: (u64, usize), incoming_bytes: usize) -> bool {
        if incoming_bytes > self.max_bytes {
            return false;
        }
        // Fast path: skip locking every pane's local cache when the upper bound easily fits.
        if self.resident_bytes_upper_bound.saturating_add(incoming_bytes) <= self.max_bytes {
            return true;
        }

        let mut total_bytes = self.dedup_resident_entries_into_scratch();
        let existing_bytes = self
            .scratch_index
            .get(&incoming_key)
            .map_or(0, |&idx| self.scratch_entries[idx].bytes);
        let net_additional = incoming_bytes.saturating_sub(existing_bytes);

        if total_bytes.saturating_add(net_additional) > self.max_bytes {
            // Sort once (O(E log E)) instead of scanning linearly per victim (O(E²)).
            self.scratch_entries
                .sort_unstable_by_key(|e| e.access_tick);
            let mut victims: Vec<(u64, usize, bool, bool, usize)> = Vec::new();
            for e in &self.scratch_entries {
                if total_bytes.saturating_add(net_additional) <= self.max_bytes {
                    break;
                }
                if (e.storage_id, e.chunk_idx) == incoming_key {
                    continue;
                }
                total_bytes = total_bytes.saturating_sub(e.bytes);
                victims.push((e.storage_id, e.chunk_idx, e.in_global, e.in_local, e.bytes));
            }
            for (storage_id, chunk_idx, in_global, in_local, _) in victims {
                self.evict_entry_everywhere(storage_id, chunk_idx, in_global, in_local);
            }
            self.resident_bytes_upper_bound = total_bytes;
        }

        total_bytes.saturating_add(net_additional) <= self.max_bytes
    }

    pub fn get(&mut self, storage_id: u64, chunk_idx: usize) -> Option<Arc<Chunk>> {
        let tick = self.next_tick();
        if let Some(c) = self
            .chunks
            .iter_mut()
            .find(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)
        {
            c.access_tick = tick;
            return Some(Arc::clone(&c.chunk));
        }
        None
    }

    pub(super) fn get_and_pin_local(
        &mut self,
        storage_id: u64,
        chunk_idx: usize,
        local_cache: &Arc<Mutex<LocalChunkCache>>,
    ) -> Option<Arc<Chunk>> {
        self.register_local(storage_id, local_cache);
        let tick = self.next_tick();
        let (chunk, bytes) = {
            let c = self
                .chunks
                .iter_mut()
                .find(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)?;
            c.access_tick = tick;
            (Arc::clone(&c.chunk), c.bytes)
        };
        // Chunk is already resident in `self.chunks`; pinning the shared Arc into
        // `local_cache` adds 0 deduplicated heap bytes, so skip `evict_to_fit`.
        if bytes <= self.max_bytes
            && let Ok(mut local) = local_cache.lock()
        {
            local.insert(
                chunk_idx,
                Arc::clone(&chunk),
                bytes,
                tick,
                CHUNK_CACHE_CAPACITY,
            );
        }
        Some(chunk)
    }

    pub fn insert(&mut self, storage_id: u64, chunk_idx: usize, chunk: impl Into<Arc<Chunk>>) {
        let chunk = chunk.into();
        self.insert_inner(storage_id, chunk_idx, chunk, None);
    }

    pub(super) fn insert_for_storage(
        &mut self,
        storage_id: u64,
        chunk_idx: usize,
        chunk: Arc<Chunk>,
        local_cache: &Arc<Mutex<LocalChunkCache>>,
    ) {
        self.register_local(storage_id, local_cache);
        self.insert_inner(storage_id, chunk_idx, chunk, Some(local_cache));
    }

    fn insert_inner(
        &mut self,
        storage_id: u64,
        chunk_idx: usize,
        chunk: Arc<Chunk>,
        local_cache: Option<&Arc<Mutex<LocalChunkCache>>>,
    ) {
        let tick = self.next_tick();
        let bytes = chunk.heap_bytes();

        if !self.evict_to_fit((storage_id, chunk_idx), bytes) {
            // Chunk alone exceeds the aggregate byte ceiling: do not pin it in either cache.
            if let Some(pos) = self
                .chunks
                .iter()
                .position(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)
            {
                self.chunks.swap_remove(pos);
            }
            if let Some(local_arc) = local_cache
                && let Ok(mut local) = local_arc.lock()
            {
                local.remove(chunk_idx);
            }
            return;
        }

        let inserted_local = if let Some(local_arc) = local_cache
            && let Ok(mut local) = local_arc.lock()
        {
            local.insert(
                chunk_idx,
                Arc::clone(&chunk),
                bytes,
                tick,
                CHUNK_CACHE_CAPACITY,
            );
            true
        } else {
            false
        };

        if self.max_chunks == 0 {
            if inserted_local {
                self.resident_bytes_upper_bound =
                    self.resident_bytes_upper_bound.saturating_add(bytes);
            }
            return;
        }

        if let Some(c) = self
            .chunks
            .iter_mut()
            .find(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)
        {
            let added = bytes.saturating_sub(c.bytes);
            c.chunk = chunk;
            c.bytes = bytes;
            c.access_tick = tick;
            self.resident_bytes_upper_bound = self.resident_bytes_upper_bound.saturating_add(added);
            return;
        }

        while self.chunks.len() >= self.max_chunks {
            if let Some((oldest_idx, _)) = self
                .chunks
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.access_tick)
            {
                self.chunks.swap_remove(oldest_idx);
            } else {
                break;
            }
        }

        self.chunks.push(GlobalCachedChunk {
            storage_id,
            chunk_idx,
            chunk,
            bytes,
            access_tick: tick,
        });
        self.resident_bytes_upper_bound = self.resident_bytes_upper_bound.saturating_add(bytes);
    }

    pub fn invalidate_storage(&mut self, storage_id: u64) {
        let mut removed_bytes = 0usize;
        self.chunks.retain(|c| {
            if c.storage_id == storage_id {
                removed_bytes = removed_bytes.saturating_add(c.bytes);
                false
            } else {
                true
            }
        });
        if let Some(pos) = self
            .local_caches
            .iter()
            .position(|(id, _)| *id == storage_id)
        {
            let (_, weak_local) = self.local_caches.swap_remove(pos);
            if let Some(local_arc) = weak_local.upgrade()
                && let Ok(mut local) = local_arc.lock()
            {
                local.clear();
            }
        }
        // Only subtract bytes removed from `self.chunks` so we never double-subtract a chunk
        // that lived in both global and local caches (keeping the upper bound sound).
        self.resident_bytes_upper_bound = self
            .resident_bytes_upper_bound
            .saturating_sub(removed_bytes);
    }

    pub fn current_cached_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// Returns the total deduplicated heap bytes currently pinned across the global cache
    /// and all live per-storage local caches.
    pub fn current_cached_bytes(&mut self) -> usize {
        self.dedup_resident_entries_into_scratch()
    }

    #[inline(always)]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.chunks.shrink_to_fit();
        self.scratch_index.clear();
        self.scratch_index.shrink_to_fit();
        self.scratch_entries.clear();
        self.scratch_entries.shrink_to_fit();
        self.resident_bytes_upper_bound = 0;
        self.local_caches.retain(|(_, w)| w.strong_count() > 0);
        for (_, weak_local) in &self.local_caches {
            if let Some(local_arc) = weak_local.upgrade()
                && let Ok(mut local) = local_arc.lock()
            {
                local.clear();
            }
        }
    }
}

static GLOBAL_SCROLLBACK_CACHE: OnceLock<Arc<Mutex<GlobalScrollbackCache>>> = OnceLock::new();

pub fn get_global_scrollback_cache() -> &'static Arc<Mutex<GlobalScrollbackCache>> {
    GLOBAL_SCROLLBACK_CACHE.get_or_init(|| {
        Arc::new(Mutex::new(GlobalScrollbackCache::new(
            GLOBAL_SCROLLBACK_CACHE_MAX_CHUNKS,
        )))
    })
}

pub fn clear_global_scrollback_cache() {
    if let Some(mutex) = GLOBAL_SCROLLBACK_CACHE.get()
        && let Ok(mut cache) = mutex.lock()
    {
        cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::cell::{Cell, CellFlags, Color};

    fn make_chunk_of_width(cols: usize) -> Arc<Chunk> {
        let mut chunk = Chunk::empty();
        let fg = Color {
            r: 255,
            g: 255,
            b: 255,
        };
        let bg = Color { r: 0, g: 0, b: 0 };
        let row = vec![Cell::new('a', fg, bg, CellFlags::empty()); cols];
        chunk.push_row(&row, false);
        Arc::new(chunk)
    }

    #[test]
    fn test_global_cache_hit_and_eviction_respect_byte_budget() {
        let c0 = make_chunk_of_width(16);
        let chunk_bytes = c0.heap_bytes();
        assert!(chunk_bytes > 0);
        let mut cache = GlobalScrollbackCache::with_limits(16, chunk_bytes * 2);
        let local = Arc::new(Mutex::new(LocalChunkCache::new()));

        cache.insert_for_storage(1, 0, Arc::clone(&c0), &local);
        cache.insert_for_storage(1, 1, make_chunk_of_width(16), &local);
        assert_eq!(cache.current_cached_chunks(), 2);
        assert!(cache.current_cached_bytes() <= chunk_bytes * 2);

        // Global hit pins into local cache without evicting existing entries.
        let hit = cache.get_and_pin_local(1, 0, &local);
        assert!(hit.is_some());
        assert_eq!(cache.current_cached_chunks(), 2);
        assert!(cache.current_cached_bytes() <= chunk_bytes * 2);

        // Third chunk triggers LRU eviction; oldest un-touched chunk (1, 1) is evicted.
        cache.insert_for_storage(1, 2, make_chunk_of_width(16), &local);
        assert_eq!(cache.current_cached_chunks(), 2);
        assert!(cache.current_cached_bytes() <= chunk_bytes * 2);
        assert!(cache.get(1, 0).is_some());
        assert!(cache.get(1, 2).is_some());
        assert!(cache.get(1, 1).is_none());

        cache.invalidate_storage(1);
        assert_eq!(cache.current_cached_chunks(), 0);
        assert_eq!(cache.current_cached_bytes(), 0);
    }

    #[test]
    fn test_global_cache_max_chunks_zero_enforces_local_byte_budget() {
        let c0 = make_chunk_of_width(16);
        let chunk_bytes = c0.heap_bytes();
        assert!(chunk_bytes > 0);
        let mut cache = GlobalScrollbackCache::with_limits(0, chunk_bytes * 2);
        let local = Arc::new(Mutex::new(LocalChunkCache::new()));

        cache.insert_for_storage(1, 0, Arc::clone(&c0), &local);
        cache.insert_for_storage(1, 1, make_chunk_of_width(16), &local);
        cache.insert_for_storage(1, 2, make_chunk_of_width(16), &local);

        assert_eq!(cache.current_cached_chunks(), 0);
        assert!(
            cache.current_cached_bytes() <= chunk_bytes * 2,
            "local cache bytes {} exceeded budget {}",
            cache.current_cached_bytes(),
            chunk_bytes * 2
        );
    }
}

