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

    fn dedup_resident_entries(&mut self) -> (Vec<ResidentEntry>, usize) {
        self.local_caches.retain(|(_, w)| w.strong_count() > 0);

        let mut index_by_key: AHashMap<(u64, usize), usize> =
            AHashMap::with_capacity(self.chunks.len() + self.local_caches.len() * 2);
        let mut entries: Vec<ResidentEntry> = Vec::with_capacity(self.chunks.len());

        for c in &self.chunks {
            let idx = entries.len();
            index_by_key.insert((c.storage_id, c.chunk_idx), idx);
            entries.push(ResidentEntry {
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
                if let Some(&idx) = index_by_key.get(&(*storage_id, lc.chunk_id)) {
                    let entry = &mut entries[idx];
                    entry.in_local = true;
                    entry.bytes = entry.bytes.max(lc.bytes);
                    entry.access_tick = entry.access_tick.max(lc.access_tick);
                } else {
                    let idx = entries.len();
                    index_by_key.insert((*storage_id, lc.chunk_id), idx);
                    entries.push(ResidentEntry {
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

        let total_bytes = entries.iter().map(|e| e.bytes).sum();
        (entries, total_bytes)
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

        let (mut entries, mut total_bytes) = self.dedup_resident_entries();
        let existing_bytes = entries
            .iter()
            .find(|e| (e.storage_id, e.chunk_idx) == incoming_key)
            .map_or(0, |e| e.bytes);
        let net_additional = incoming_bytes.saturating_sub(existing_bytes);

        while total_bytes.saturating_add(net_additional) > self.max_bytes {
            let Some((victim_pos, _)) = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| (e.storage_id, e.chunk_idx) != incoming_key)
                .min_by_key(|(_, e)| e.access_tick)
            else {
                break;
            };
            let victim = entries.swap_remove(victim_pos);
            total_bytes = total_bytes.saturating_sub(victim.bytes);
            self.evict_entry_everywhere(
                victim.storage_id,
                victim.chunk_idx,
                victim.in_global,
                victim.in_local,
            );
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
        if bytes <= self.max_bytes
            && self.evict_to_fit((storage_id, chunk_idx), bytes)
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

        if let Some(local_arc) = local_cache
            && let Ok(mut local) = local_arc.lock()
        {
            local.insert(
                chunk_idx,
                Arc::clone(&chunk),
                bytes,
                tick,
                CHUNK_CACHE_CAPACITY,
            );
        }

        if self.max_chunks == 0 {
            return;
        }

        if let Some(c) = self
            .chunks
            .iter_mut()
            .find(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)
        {
            c.chunk = chunk;
            c.bytes = bytes;
            c.access_tick = tick;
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
    }

    pub fn invalidate_storage(&mut self, storage_id: u64) {
        self.chunks.retain(|c| c.storage_id != storage_id);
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
    }

    pub fn current_cached_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// Returns the total deduplicated heap bytes currently pinned across the global cache
    /// and all live per-storage local caches.
    pub fn current_cached_bytes(&mut self) -> usize {
        self.dedup_resident_entries().1
    }

    #[inline(always)]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.chunks.shrink_to_fit();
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

