use crate::screen::cell::{Cell, Color};
use ahash::AHashMap;
use bincode;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
#[cfg(not(unix))]
use std::io::Read;
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use tempfile::tempfile;

pub const SCROLLBACK_CHUNK_ROWS: usize = 512;
pub const CHUNK_CACHE_CAPACITY: usize = 4;
pub const MAX_CONSECUTIVE_FLUSH_FAILURES: usize = 3;
pub const MAX_SERIALIZED_CHUNK_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PENDING_CHUNK_ROWS: usize = SCROLLBACK_CHUNK_ROWS * 2;
pub const FALLBACK_IN_MEMORY_LIMIT: usize = 2000;
pub const SCROLLBACK_WORKER_QUEUE_CAPACITY: usize = 64;

#[derive(Debug)]
pub enum ScrollbackError {
    /// Temporary file creation failed
    TempfileCreation(std::io::Error),
    /// File seek operation failed
    Seek { offset: u64, source: std::io::Error },
    /// File write operation failed
    Write {
        bytes: usize,
        source: std::io::Error,
    },
    /// File read operation failed
    Read {
        offset: u64,
        bytes: usize,
        source: std::io::Error,
    },
    /// Chunk bincode serialization failed
    Serialization(bincode::Error),
    /// Chunk bincode deserialization failed
    Deserialization(bincode::Error),
    /// Serialized chunk size is zero or exceeds maximum allowed size
    OversizedChunk { size: usize, max: usize },
    /// Corrupted chunk metadata
    CorruptedMetadata(String),
    /// Storage file lock/borrow conflict
    BorrowConflict,
}

impl std::fmt::Display for ScrollbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TempfileCreation(e) => {
                write!(f, "Failed to create temporary scrollback file: {}", e)
            }
            Self::Seek { offset, source } => {
                write!(f, "Scrollback seek failed at offset {}: {}", offset, source)
            }
            Self::Write { bytes, source } => {
                write!(f, "Scrollback write failed ({} bytes): {}", bytes, source)
            }
            Self::Read {
                offset,
                bytes,
                source,
            } => write!(
                f,
                "Scrollback read failed ({} bytes at offset {}): {}",
                bytes, offset, source
            ),
            Self::Serialization(e) => write!(f, "Scrollback chunk serialization failed: {}", e),
            Self::Deserialization(e) => {
                write!(f, "Scrollback chunk deserialization failed: {}", e)
            }
            Self::OversizedChunk { size, max } => write!(
                f,
                "Scrollback chunk size {} exceeds maximum allowed limit {}",
                size, max
            ),
            Self::CorruptedMetadata(msg) => write!(f, "Scrollback metadata corruption: {}", msg),
            Self::BorrowConflict => write!(f, "Scrollback file buffer borrow conflict"),
        }
    }
}

impl std::error::Error for ScrollbackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TempfileCreation(e)
            | Self::Seek { source: e, .. }
            | Self::Write { source: e, .. }
            | Self::Read { source: e, .. } => Some(e),
            Self::Serialization(e) | Self::Deserialization(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceState {
    Active,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub wrapped: bool,
}

impl std::ops::Deref for Row {
    type Target = Vec<Cell>;
    fn deref(&self) -> &Self::Target {
        &self.cells
    }
}

impl std::ops::DerefMut for Row {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.cells
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowMeta {
    pub start: u32,
    pub len: u32,
    pub wrapped: bool,
}

/// Contiguous memory storage for a chunk of serialized scrollback rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub cells: Vec<Cell>,
    pub rows: Vec<RowMeta>,
}

impl Chunk {
    pub fn new() -> Self {
        Self {
            cells: Vec::with_capacity(SCROLLBACK_CHUNK_ROWS * 80),
            rows: Vec::with_capacity(SCROLLBACK_CHUNK_ROWS),
        }
    }

    /// Creates a zero-capacity chunk without upfront heap allocation.
    pub fn empty() -> Self {
        Self {
            cells: Vec::new(),
            rows: Vec::new(),
        }
    }

    pub fn push_row(&mut self, cells: &[Cell], wrapped: bool) {
        let Ok(start) = u32::try_from(self.cells.len()) else {
            return;
        };
        let Ok(len) = u32::try_from(cells.len()) else {
            return;
        };
        if start.checked_add(len).is_none() {
            return;
        }
        self.cells.extend_from_slice(cells);
        self.rows.push(RowMeta {
            start,
            len,
            wrapped,
        });
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn clear(&mut self) {
        self.cells.clear();
        self.rows.clear();
    }

    /// Approximate heap memory footprint of this chunk's backing buffers in bytes.
    #[inline(always)]
    pub fn heap_bytes(&self) -> usize {
        self.cells
            .capacity()
            .saturating_mul(std::mem::size_of::<Cell>())
            .saturating_add(
                self.rows
                    .capacity()
                    .saturating_mul(std::mem::size_of::<RowMeta>()),
            )
    }

    #[inline(always)]
    pub fn get_row_view(&self, row_offset: usize) -> Option<(&[Cell], bool)> {
        let meta = self.rows.get(row_offset)?;
        let start = meta.start as usize;
        let len = meta.len as usize;
        let end = start.checked_add(len)?;
        if start > self.cells.len() || end > self.cells.len() {
            return None;
        }
        Some((&self.cells[start..end], meta.wrapped))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkIndex {
    pub first_line: u64,
    pub line_count: u32,
    pub file_offset: u64,
    pub byte_len: u32,
}

struct CachedChunk {
    pub chunk_id: usize,
    pub chunk: Arc<Chunk>,
    pub bytes: usize,
    pub access_tick: u64,
}

struct LocalChunkCache {
    entries: Vec<CachedChunk>,
}

impl LocalChunkCache {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn get(&mut self, chunk_id: usize, tick: u64) -> Option<Arc<Chunk>> {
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

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    fn total_bytes(&self) -> usize {
        self.entries.iter().map(|c| c.bytes).sum()
    }
}

static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);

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

    fn shared_tick_handle(&self) -> Arc<AtomicU64> {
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

    fn get_and_pin_local(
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

    fn insert_for_storage(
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

#[derive(Debug, Clone, Copy)]
struct WrittenChunkMeta {
    file_offset: u64,
    byte_len: u32,
    line_count: u32,
}

struct InFlightChunk {
    seq_id: u64,
    chunk: Arc<Chunk>,
}

enum WorkerCmd {
    WriteChunk {
        seq_id: u64,
        generation: u64,
        chunk: Arc<Chunk>,
    },
    Fence(SyncSender<()>),
}

enum WorkerResult {
    ChunkWritten {
        seq_id: u64,
        generation: u64,
        outcome: Result<WrittenChunkMeta, ScrollbackError>,
        failed_attempts: usize,
    },
}

struct ScrollbackWorker {
    cmd_tx: Option<SyncSender<WorkerCmd>>,
    result_rx: Receiver<WorkerResult>,
    generation: u64,
    shared_generation: Arc<AtomicU64>,
    next_seq_id: u64,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl Drop for ScrollbackWorker {
    fn drop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.shared_generation
            .store(self.generation, Ordering::Release);
        self.cmd_tx.take();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Serializes `chunk` with bincode and appends it to `file`, shrinking oversized scratch buffers.
fn serialize_and_write_chunk(
    chunk: &Chunk,
    serialize_buf: &mut Vec<u8>,
    file: &mut File,
) -> Result<WrittenChunkMeta, ScrollbackError> {
    let line_count = u32::try_from(chunk.len()).map_err(|_| {
        ScrollbackError::CorruptedMetadata(format!(
            "Pending chunk length {} exceeds u32::MAX",
            chunk.len()
        ))
    })?;

    serialize_buf.clear();
    bincode::serialize_into(&mut *serialize_buf, chunk).map_err(|e| {
        let err = ScrollbackError::Serialization(e);
        error!("Failed to serialize scrollback chunk: {}", err);
        err
    })?;

    let serialized_len = serialize_buf.len();
    if serialized_len == 0 || serialized_len > MAX_SERIALIZED_CHUNK_BYTES {
        let err = ScrollbackError::OversizedChunk {
            size: serialized_len,
            max: MAX_SERIALIZED_CHUNK_BYTES,
        };
        error!("Scrollback chunk serialization invalid size: {}", err);
        return Err(err);
    }

    let byte_len = u32::try_from(serialized_len).map_err(|_| ScrollbackError::OversizedChunk {
        size: serialized_len,
        max: u32::MAX as usize,
    })?;

    let offset = file.seek(SeekFrom::End(0)).map_err(|e| {
        let err = ScrollbackError::Seek {
            offset: 0,
            source: e,
        };
        error!("Failed to seek to end of scrollback file: {}", err);
        err
    })?;

    file.write_all(serialize_buf).map_err(|e| {
        let err = ScrollbackError::Write {
            bytes: serialized_len,
            source: e,
        };
        error!("Failed to write scrollback chunk to disk: {}", err);
        err
    })?;

    if serialize_buf.capacity() > 256 * 1024 {
        *serialize_buf = Vec::new();
    }

    Ok(WrittenChunkMeta {
        file_offset: offset,
        byte_len,
        line_count,
    })
}

fn scrollback_worker_loop(
    mut file: File,
    cmd_rx: Receiver<WorkerCmd>,
    result_tx: mpsc::Sender<WorkerResult>,
    shared_generation: Arc<AtomicU64>,
) {
    let mut serialize_buf = Vec::new();
    let mut consecutive_failures = 0usize;
    let mut last_generation = shared_generation.load(Ordering::Acquire);

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCmd::Fence(ack_tx) => {
                let _ = ack_tx.send(());
            }
            WorkerCmd::WriteChunk {
                seq_id,
                generation,
                chunk,
            } => {
                if generation != last_generation {
                    consecutive_failures = 0;
                    last_generation = generation;
                }
                if generation != shared_generation.load(Ordering::Acquire) {
                    continue;
                }

                let mut failed_attempts = 0usize;
                let outcome = loop {
                    if generation != shared_generation.load(Ordering::Acquire) {
                        break Err(ScrollbackError::CorruptedMetadata(
                            "Scrollback generation superseded".to_string(),
                        ));
                    }
                    match serialize_and_write_chunk(&chunk, &mut serialize_buf, &mut file) {
                        Ok(meta) => {
                            consecutive_failures = 0;
                            break Ok(meta);
                        }
                        Err(err) => {
                            failed_attempts += 1;
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            let retryable_io = matches!(
                                err,
                                ScrollbackError::Seek { .. } | ScrollbackError::Write { .. }
                            );
                            if retryable_io
                                && consecutive_failures < MAX_CONSECUTIVE_FLUSH_FAILURES
                                && generation == shared_generation.load(Ordering::Acquire)
                            {
                                continue;
                            }
                            break Err(err);
                        }
                    }
                };

                // Drop chunk Arc before notifying UI thread so Arc::try_unwrap can recycle it.
                drop(chunk);

                if generation != shared_generation.load(Ordering::Acquire) {
                    continue;
                }

                if result_tx
                    .send(WorkerResult::ChunkWritten {
                        seq_id,
                        generation,
                        outcome,
                        failed_attempts,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

pub struct ScrollbackStorage {
    id: u64,
    file: RefCell<File>,
    chunks: Vec<ChunkIndex>,
    pub(crate) pending_chunk: Chunk,
    in_flight_chunks: VecDeque<InFlightChunk>,
    in_flight_lines: u64,
    recycled_chunk: Option<Chunk>,
    worker: Option<ScrollbackWorker>,
    local_cache: Arc<Mutex<LocalChunkCache>>,
    global_cache: Arc<Mutex<GlobalScrollbackCache>>,
    tick_counter: Arc<AtomicU64>,
    serialize_buf: RefCell<Vec<u8>>,
    read_buf: RefCell<Vec<u8>>,
    total_disk_lines: u64,
    state: PersistenceState,
    consecutive_failures: usize,
    last_error: Option<String>,
}

impl Drop for ScrollbackStorage {
    fn drop(&mut self) {
        self.worker.take();
        if let Ok(mut global_cache) = self.global_cache.lock() {
            global_cache.invalidate_storage(self.id);
        }
    }
}

impl ScrollbackStorage {
    pub fn new() -> Option<Self> {
        let id = NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed);
        match tempfile() {
            Ok(f) => Some(Self::init_with_file_and_cache(
                id,
                f,
                Arc::clone(get_global_scrollback_cache()),
            )),
            Err(e) => {
                warn!(
                    "Failed to create temporary file for infinite scrollback persistence: {}. \
                     Operating in bounded in-memory fallback mode.",
                    e
                );
                None
            }
        }
    }

    fn init_with_file_and_cache(
        id: u64,
        file: File,
        global_cache: Arc<Mutex<GlobalScrollbackCache>>,
    ) -> Self {
        let tick_counter = global_cache
            .lock()
            .map_or_else(|_| Arc::new(AtomicU64::new(1)), |c| c.shared_tick_handle());
        Self {
            id,
            file: RefCell::new(file),
            chunks: Vec::new(),
            pending_chunk: Chunk::empty(),
            in_flight_chunks: VecDeque::new(),
            in_flight_lines: 0,
            recycled_chunk: None,
            worker: None,
            local_cache: Arc::new(Mutex::new(LocalChunkCache::new())),
            global_cache,
            tick_counter,
            serialize_buf: RefCell::new(Vec::new()),
            read_buf: RefCell::new(Vec::new()),
            total_disk_lines: 0,
            state: PersistenceState::Active,
            consecutive_failures: 0,
            last_error: None,
        }
    }

    /// Creates a new storage instance backed by the specified file handle.
    /// Useful for testing custom storage sinks (such as `/dev/full` or custom mock files).
    pub fn with_file(file: File) -> Self {
        let id = NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed);
        Self::init_with_file_and_cache(id, file, Arc::clone(get_global_scrollback_cache()))
    }

    /// Creates a new storage instance backed by the specified file handle and cache coordinator.
    /// Useful for testing aggregate byte-budget behavior across multiple isolated storages.
    pub fn with_file_and_cache(
        file: File,
        global_cache: Arc<Mutex<GlobalScrollbackCache>>,
    ) -> Self {
        let id = NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed);
        Self::init_with_file_and_cache(id, file, global_cache)
    }

    /// Creates a temporary-file storage instance attached to a specific cache coordinator.
    pub fn new_with_cache(global_cache: Arc<Mutex<GlobalScrollbackCache>>) -> Option<Self> {
        let id = NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed);
        match tempfile() {
            Ok(f) => Some(Self::init_with_file_and_cache(id, f, global_cache)),
            Err(_) => None,
        }
    }

    /// Total heap bytes currently pinned in this storage's local chunk cache.
    pub fn local_cached_bytes(&self) -> usize {
        self.local_cache
            .lock()
            .map_or(0, |cache| cache.total_bytes())
    }

    /// Access the underlying storage file handle.
    pub fn file(&self) -> &RefCell<File> {
        &self.file
    }

    /// Mutable reference to recorded chunk metadata entries.
    pub fn chunks_mut(&mut self) -> &mut Vec<ChunkIndex> {
        &mut self.chunks
    }

    /// Slice view of recorded chunk metadata entries.
    pub fn chunks(&self) -> &[ChunkIndex] {
        &self.chunks
    }

    /// Reads a row directly from disk chunk storage without hitting hot rows.
    pub fn read_disk_row<R>(
        &self,
        chunk_idx: usize,
        row_offset: usize,
        f: impl FnOnce(&[Cell], bool) -> R,
    ) -> Option<R> {
        self.with_disk_row_slice(chunk_idx, row_offset, f)
    }

    #[inline(always)]
    pub fn state(&self) -> PersistenceState {
        self.state
    }

    #[inline(always)]
    pub fn is_active(&self) -> bool {
        self.state == PersistenceState::Active
    }

    #[inline(always)]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn trim_memory(&mut self) {
        self.flush_worker();
        if let Ok(mut cache) = self.local_cache.lock() {
            cache.clear();
        }
        if let Ok(mut buf) = self.serialize_buf.try_borrow_mut() {
            buf.clear();
            buf.shrink_to_fit();
        }
        if let Ok(mut buf) = self.read_buf.try_borrow_mut() {
            buf.clear();
            buf.shrink_to_fit();
        }
        self.recycled_chunk = None;
        if self.pending_chunk.is_empty() {
            self.pending_chunk.cells.shrink_to_fit();
            self.pending_chunk.rows.shrink_to_fit();
        }
    }

    fn ensure_worker(&mut self) -> bool {
        if self.worker.is_some() {
            return true;
        }
        let cloned_file = match self.file.try_borrow().ok().and_then(|f| f.try_clone().ok()) {
            Some(f) => f,
            None => return false,
        };
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCmd>(SCROLLBACK_WORKER_QUEUE_CAPACITY);
        let (result_tx, result_rx) = mpsc::channel::<WorkerResult>();
        let shared_generation = Arc::new(AtomicU64::new(0));
        let worker_gen = Arc::clone(&shared_generation);

        match thread::Builder::new()
            .name("velox-scrollback".to_string())
            .spawn(move || scrollback_worker_loop(cloned_file, cmd_rx, result_tx, worker_gen))
        {
            Ok(join_handle) => {
                self.worker = Some(ScrollbackWorker {
                    cmd_tx: Some(cmd_tx),
                    result_rx,
                    generation: 0,
                    shared_generation,
                    next_seq_id: 1,
                    join_handle: Some(join_handle),
                });
                true
            }
            Err(e) => {
                warn!(
                    "Failed to spawn scrollback worker thread ({}); falling back to synchronous flush",
                    e
                );
                false
            }
        }
    }

    fn apply_worker_result(&mut self, res: WorkerResult) {
        let WorkerResult::ChunkWritten {
            seq_id,
            generation,
            outcome,
            failed_attempts,
        } = res;

        let current_gen = self.worker.as_ref().map_or(0, |w| w.generation);
        if generation != current_gen {
            return;
        }

        let Some(inf) = self.in_flight_chunks.pop_front() else {
            return;
        };
        if inf.seq_id != seq_id {
            // Requeue and skip out-of-order completion cleanly without panicking.
            self.in_flight_chunks.push_front(inf);
            return;
        }
        let inf_lines = inf.chunk.len() as u64;
        self.in_flight_lines = self.in_flight_lines.saturating_sub(inf_lines);

        match outcome {
            Ok(meta) => {
                let first_line = self.total_disk_lines;
                self.chunks.push(ChunkIndex {
                    first_line,
                    line_count: meta.line_count,
                    file_offset: meta.file_offset,
                    byte_len: meta.byte_len,
                });
                self.total_disk_lines = self.total_disk_lines.saturating_add(meta.line_count as u64);
                self.consecutive_failures = 0;

                if self.recycled_chunk.is_none()
                    && let Ok(mut recycled) = Arc::try_unwrap(inf.chunk)
                {
                    recycled.clear();
                    if recycled.cells.capacity() <= 64 * 1024 {
                        self.recycled_chunk = Some(recycled);
                    }
                }
            }
            Err(err) => {
                self.consecutive_failures = self
                    .consecutive_failures
                    .saturating_add(failed_attempts.max(1))
                    .min(MAX_CONSECUTIVE_FLUSH_FAILURES);
                self.last_error = Some(err.to_string());

                if self.consecutive_failures >= MAX_CONSECUTIVE_FLUSH_FAILURES {
                    self.state = PersistenceState::Disabled;
                    warn!(
                        "Infinite scrollback disk persistence disabled after {} consecutive failures: {}. \
                         Operating in bounded in-memory fallback mode.",
                        self.consecutive_failures, err
                    );
                    if let Some(worker) = self.worker.as_mut() {
                        worker.generation = worker.generation.wrapping_add(1);
                        worker
                            .shared_generation
                            .store(worker.generation, Ordering::Release);
                    }
                    // Retain the failed chunk up to MAX_PENDING_CHUNK_ROWS so recent rows stay readable.
                    self.in_flight_chunks.push_front(inf);
                    self.in_flight_lines = self.in_flight_lines.saturating_add(inf_lines);
                    self.cap_pending_and_in_flight_for_fallback();
                } else {
                    // Retain failed chunk in memory up to fallback budget rather than silently dropping it.
                    self.in_flight_chunks.push_front(inf);
                    self.in_flight_lines = self.in_flight_lines.saturating_add(inf_lines);
                    self.cap_pending_and_in_flight_for_fallback();
                }
            }
        }
    }

    pub fn drain_completions(&mut self) {
        loop {
            let next_res = match self.worker.as_ref() {
                Some(w) => w.result_rx.try_recv().ok(),
                None => break,
            };
            let Some(res) = next_res else {
                break;
            };
            self.apply_worker_result(res);
        }
    }

    fn wait_one_completion(&mut self) -> bool {
        let next_res = match self.worker.as_ref() {
            Some(w) => w.result_rx.recv().ok(),
            None => return false,
        };
        if let Some(res) = next_res {
            self.apply_worker_result(res);
            self.drain_completions();
            true
        } else {
            false
        }
    }

    fn send_cmd_with_backpressure(&mut self, mut cmd: WorkerCmd) -> bool {
        loop {
            self.drain_completions();
            if self.state == PersistenceState::Disabled
                && matches!(cmd, WorkerCmd::WriteChunk { .. })
            {
                return false;
            }
            let send_res = match self.worker.as_ref().and_then(|w| w.cmd_tx.as_ref()) {
                Some(tx) => tx.try_send(cmd),
                None => return false,
            };
            match send_res {
                Ok(()) => return true,
                Err(TrySendError::Full(returned)) => {
                    cmd = returned;
                    if !self.wait_one_completion() {
                        return false;
                    }
                }
                Err(TrySendError::Disconnected(_)) => {
                    return false;
                }
            }
        }
    }

    /// Enqueues the accumulated `pending_chunk` to the bounded worker queue without blocking
    /// unless the queue has reached `SCROLLBACK_WORKER_QUEUE_CAPACITY`.
    pub fn enqueue_pending_chunk(&mut self) -> Result<(), ScrollbackError> {
        self.drain_completions();
        if self.pending_chunk.is_empty() {
            return Ok(());
        }

        if self.state == PersistenceState::Disabled {
            self.cap_pending_and_in_flight_for_fallback();
            return Err(ScrollbackError::CorruptedMetadata(
                "Disk persistence is disabled".to_string(),
            ));
        }

        if !self.ensure_worker() {
            return self.flush_pending_chunk_sync();
        }

        let replacement = self.recycled_chunk.take().unwrap_or_else(Chunk::empty);
        let full_chunk = std::mem::replace(&mut self.pending_chunk, replacement);
        let line_count = full_chunk.len() as u64;
        let chunk_arc = Arc::new(full_chunk);

        let (seq_id, generation) = {
            let worker = self.worker.as_mut().expect("worker initialized");
            let seq = worker.next_seq_id;
            worker.next_seq_id = worker.next_seq_id.wrapping_add(1);
            (seq, worker.generation)
        };

        self.in_flight_chunks.push_back(InFlightChunk {
            seq_id,
            chunk: Arc::clone(&chunk_arc),
        });
        self.in_flight_lines = self.in_flight_lines.saturating_add(line_count);

        let cmd = WorkerCmd::WriteChunk {
            seq_id,
            generation,
            chunk: chunk_arc,
        };
        if self.send_cmd_with_backpressure(cmd) {
            Ok(())
        } else if self.state == PersistenceState::Disabled {
            self.cap_pending_and_in_flight_for_fallback();
            Err(ScrollbackError::CorruptedMetadata(
                self.last_error
                    .clone()
                    .unwrap_or_else(|| "Disk persistence is disabled".to_string()),
            ))
        } else {
            if let Some(popped) = self.in_flight_chunks.pop_back() {
                self.in_flight_lines = self.in_flight_lines.saturating_sub(popped.chunk.len() as u64);
                self.pending_chunk = Arc::try_unwrap(popped.chunk).unwrap_or_else(|a| (*a).clone());
            }
            let err = ScrollbackError::CorruptedMetadata(
                "Scrollback background worker disconnected".to_string(),
            );
            self.record_flush_failure(&err);
            Err(err)
        }
    }

    /// Waits until all queued background chunk writes finish and applies their completions.
    pub fn flush_worker(&mut self) {
        self.drain_completions();
        if self.worker.is_none()
            || self.state == PersistenceState::Disabled
            || self.in_flight_chunks.is_empty()
        {
            return;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let send_ok = self
            .worker
            .as_ref()
            .and_then(|w| w.cmd_tx.as_ref())
            .is_some_and(|tx| tx.send(WorkerCmd::Fence(ack_tx)).is_ok());
        if send_ok {
            let _ = ack_rx.recv();
        }
        self.drain_completions();
    }

    fn cancel_and_fence_worker(&mut self) {
        if let Some(worker) = self.worker.as_mut() {
            worker.generation = worker.generation.wrapping_add(1);
            worker
                .shared_generation
                .store(worker.generation, Ordering::Release);
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let send_ok = self
            .worker
            .as_ref()
            .and_then(|w| w.cmd_tx.as_ref())
            .is_some_and(|tx| tx.send(WorkerCmd::Fence(ack_tx)).is_ok());
        if send_ok {
            let _ = ack_rx.recv();
        }
        self.drain_completions();
    }

    fn flush_pending_chunk_sync(&mut self) -> Result<(), ScrollbackError> {
        if self.pending_chunk.is_empty() {
            return Ok(());
        }

        if self.state == PersistenceState::Disabled {
            return Err(ScrollbackError::CorruptedMetadata(
                "Disk persistence is disabled".to_string(),
            ));
        }

        let first_line = self.total_disk_lines;

        if self.serialize_buf.try_borrow_mut().is_err() {
            let err = ScrollbackError::BorrowConflict;
            self.record_flush_failure(&err);
            return Err(err);
        }
        if self.file.try_borrow_mut().is_err() {
            let err = ScrollbackError::BorrowConflict;
            self.record_flush_failure(&err);
            return Err(err);
        }

        let mut serialize_buf = self.serialize_buf.borrow_mut();
        let mut file = self.file.borrow_mut();
        let meta = match serialize_and_write_chunk(&self.pending_chunk, &mut serialize_buf, &mut file)
        {
            Ok(meta) => meta,
            Err(err) => {
                drop(file);
                drop(serialize_buf);
                self.record_flush_failure(&err);
                return Err(err);
            }
        };
        drop(file);
        drop(serialize_buf);

        self.chunks.push(ChunkIndex {
            first_line,
            line_count: meta.line_count,
            file_offset: meta.file_offset,
            byte_len: meta.byte_len,
        });
        self.total_disk_lines = self.total_disk_lines.saturating_add(meta.line_count as u64);
        self.pending_chunk.clear();
        self.consecutive_failures = 0;

        Ok(())
    }

    pub fn flush_pending_chunk(&mut self) -> Result<(), ScrollbackError> {
        self.enqueue_pending_chunk()?;
        self.flush_worker();
        if self.state == PersistenceState::Disabled {
            return Err(ScrollbackError::CorruptedMetadata(
                self.last_error
                    .clone()
                    .unwrap_or_else(|| "Disk persistence is disabled".to_string()),
            ));
        }
        Ok(())
    }

    fn cap_pending_and_in_flight_for_fallback(&mut self) {
        while (self.in_flight_lines as usize).saturating_add(self.pending_chunk.len())
            > MAX_PENDING_CHUNK_ROWS
        {
            if let Some(oldest) = self.in_flight_chunks.pop_front() {
                self.in_flight_lines = self.in_flight_lines.saturating_sub(oldest.chunk.len() as u64);
            } else {
                break;
            }
        }
        if self.pending_chunk.rows.len() > MAX_PENDING_CHUNK_ROWS {
            let excess = self.pending_chunk.rows.len() - MAX_PENDING_CHUNK_ROWS;
            if excess < self.pending_chunk.rows.len() {
                let removed_cells = self.pending_chunk.rows[excess].start as usize;
                self.pending_chunk.rows.drain(..excess);
                self.pending_chunk.cells.drain(..removed_cells);
                let shift = removed_cells as u32;
                for meta in &mut self.pending_chunk.rows {
                    meta.start = meta.start.saturating_sub(shift);
                }
            } else {
                self.pending_chunk.clear();
            }
        }
    }

    fn record_flush_failure(&mut self, err: &ScrollbackError) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_error = Some(err.to_string());

        if self.consecutive_failures >= MAX_CONSECUTIVE_FLUSH_FAILURES {
            self.state = PersistenceState::Disabled;
            warn!(
                "Infinite scrollback disk persistence disabled after {} consecutive failures: {}. \
                 Operating in bounded in-memory fallback mode.",
                self.consecutive_failures, err
            );
        }

        self.cap_pending_and_in_flight_for_fallback();
    }

    fn next_tick(&self) -> u64 {
        self.tick_counter.fetch_add(1, Ordering::Relaxed)
    }

    fn find_disk_chunk_index(&self, index: usize) -> Option<usize> {
        let guessed_idx = index / SCROLLBACK_CHUNK_ROWS;
        if let Some(chunk) = self.chunks.get(guessed_idx) {
            let start = chunk.first_line as usize;
            let end = start.saturating_add(chunk.line_count as usize);
            if index >= start && index < end {
                return Some(guessed_idx);
            }
        }
        self.chunks
            .binary_search_by(|c| {
                let s = c.first_line as usize;
                let e = s.saturating_add(c.line_count as usize);
                if index < s {
                    std::cmp::Ordering::Greater
                } else if index >= e {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()
    }

    fn with_disk_chunk<R>(&self, chunk_idx: usize, f: impl FnOnce(&Chunk) -> R) -> Option<R> {
        let tick = self.next_tick();

        // 1. Check in-memory local chunk cache (lock released before invoking `f`)
        let local_hit = self
            .local_cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(chunk_idx, tick));
        if let Some(chunk) = local_hit {
            return Some(f(&chunk));
        }

        // 2. Check global LRU chunk cache (locks released before invoking `f`)
        let global_hit = self
            .global_cache
            .lock()
            .ok()
            .and_then(|mut gc| gc.get_and_pin_local(self.id, chunk_idx, &self.local_cache));
        if let Some(chunk) = global_hit {
            return Some(f(&chunk));
        }

        // 3. Cache miss: Read chunk from disk using reusable buffer
        let chunk_meta = match self.chunks.get(chunk_idx) {
            Some(meta) => *meta,
            None => {
                error!(
                    "Scrollback chunk index {} out of range (total chunks: {})",
                    chunk_idx,
                    self.chunks.len()
                );
                return None;
            }
        };

        let needed_len = chunk_meta.byte_len as usize;
        if needed_len == 0 || needed_len > MAX_SERIALIZED_CHUNK_BYTES {
            error!(
                "Corrupted scrollback chunk {} metadata: byte length {} invalid (max: {})",
                chunk_idx, needed_len, MAX_SERIALIZED_CHUNK_BYTES
            );
            return None;
        }

        let mut read_buf = match self.read_buf.try_borrow_mut() {
            Ok(buf) => buf,
            Err(_) => {
                error!(
                    "Borrow conflict accessing scrollback read buffer for chunk {}",
                    chunk_idx
                );
                return None;
            }
        };

        if read_buf.len() < needed_len {
            read_buf.resize(needed_len, 0);
        }

        #[cfg(unix)]
        {
            let file = match self.file.try_borrow() {
                Ok(f) => f,
                Err(_) => {
                    error!(
                        "Borrow conflict accessing scrollback file for chunk {}",
                        chunk_idx
                    );
                    return None;
                }
            };
            if let Err(e) = file.read_exact_at(&mut read_buf[..needed_len], chunk_meta.file_offset)
            {
                error!(
                    "Scrollback read_exact_at failed ({} bytes at offset {}) for chunk {}: {}",
                    needed_len, chunk_meta.file_offset, chunk_idx, e
                );
                return None;
            }
        }

        #[cfg(not(unix))]
        {
            let mut file = match self.file.try_borrow_mut() {
                Ok(f) => f,
                Err(_) => {
                    error!(
                        "Borrow conflict accessing scrollback file for chunk {}",
                        chunk_idx
                    );
                    return None;
                }
            };
            if let Err(e) = file.seek(SeekFrom::Start(chunk_meta.file_offset)) {
                error!(
                    "Scrollback seek failed at offset {} for chunk {}: {}",
                    chunk_meta.file_offset, chunk_idx, e
                );
                return None;
            }
            if let Err(e) = file.read_exact(&mut read_buf[..needed_len]) {
                error!(
                    "Scrollback read_exact failed ({} bytes at offset {}) for chunk {}: {}",
                    needed_len, chunk_meta.file_offset, chunk_idx, e
                );
                return None;
            }
        }

        let chunk: Chunk = match bincode::deserialize(&read_buf[..needed_len]) {
            Ok(c) => c,
            Err(e) => {
                error!(
                    "Scrollback chunk {} deserialization failed: {}",
                    chunk_idx, e
                );
                return None;
            }
        };

        let result = f(&chunk);
        let arc_chunk = Arc::new(chunk);

        // 4. Insert into global cache and local cache under the aggregate byte budget
        if let Ok(mut global_cache) = self.global_cache.lock() {
            global_cache.insert_for_storage(self.id, chunk_idx, arc_chunk, &self.local_cache);
        }

        // Release read buffer if it grew past 256 KiB
        if read_buf.capacity() > 256 * 1024 {
            *read_buf = Vec::new();
        }

        Some(result)
    }

    fn with_disk_row_slice<R>(
        &self,
        chunk_idx: usize,
        row_offset: usize,
        f: impl FnOnce(&[Cell], bool) -> R,
    ) -> Option<R> {
        self.with_disk_chunk(chunk_idx, |chunk| {
            let (cells, wrapped) = match chunk.get_row_view(row_offset) {
                Some(view) => view,
                None => {
                    error!(
                        "Scrollback chunk {} row offset {} out of bounds (chunk rows: {})",
                        chunk_idx,
                        row_offset,
                        chunk.rows.len()
                    );
                    return None;
                }
            };
            Some(f(cells, wrapped))
        })?
    }
}

#[inline(always)]
pub fn trim_trailing_blank_cells(cells: &[Cell], default_bg: Option<Color>) -> &[Cell] {
    let mut len = cells.len();
    if let Some(bg) = default_bg {
        while len > 0 && cells[len - 1].is_blank_with_bg(bg) {
            len -= 1;
        }
    } else {
        while len > 0
            && cells[len - 1].character == ' '
            && cells[len - 1].flags.is_empty()
            && cells[len - 1].underline_color.is_none()
        {
            len -= 1;
        }
    }
    &cells[..len]
}

pub struct Scrollback {
    pub max_lines: usize,
    pub infinite: bool,
    pub default_bg: Option<Color>,
    hot_rows: VecDeque<Row>,
    storage: Option<ScrollbackStorage>,
    persistence_state: PersistenceState,
    last_error: Option<String>,
}

impl Scrollback {
    pub fn new(max_lines: usize, infinite: bool) -> Self {
        let (storage, persistence_state, last_error) = if infinite {
            match ScrollbackStorage::new() {
                Some(s) => (Some(s), PersistenceState::Active, None),
                None => (
                    None,
                    PersistenceState::Disabled,
                    Some("Failed to create temporary file for scrollback persistence".to_string()),
                ),
            }
        } else {
            (None, PersistenceState::Disabled, None)
        };

        Self {
            max_lines,
            infinite,
            default_bg: None,
            hot_rows: VecDeque::new(),
            storage,
            persistence_state,
            last_error,
        }
    }

    /// Initializes a scrollback buffer with a pre-configured storage engine.
    pub fn with_storage(max_lines: usize, storage: ScrollbackStorage) -> Self {
        Self {
            max_lines,
            infinite: true,
            default_bg: None,
            hot_rows: VecDeque::new(),
            persistence_state: storage.state,
            last_error: storage.last_error.clone(),
            storage: Some(storage),
        }
    }

    /// Remaps colors of hot resident rows when a live theme reload occurs.
    pub fn remap_colors(
        &mut self,
        old_theme: &crate::theme::theme::Theme,
        new_theme: &crate::theme::theme::Theme,
    ) {
        self.default_bg = Some(new_theme.default_bg);
        let old_fg = old_theme.default_fg;
        let old_bg = old_theme.default_bg;
        let new_fg = new_theme.default_fg;
        let new_bg = new_theme.default_bg;

        for row in &mut self.hot_rows {
            for cell in &mut row.cells {
                if cell.foreground == old_fg {
                    cell.foreground = new_fg;
                } else {
                    for i in 0..16 {
                        if cell.foreground == old_theme.ansi_colors[i] {
                            cell.foreground = new_theme.ansi_colors[i];
                            break;
                        }
                    }
                }

                if cell.background == old_bg {
                    cell.background = new_bg;
                } else {
                    for i in 0..16 {
                        if cell.background == old_theme.ansi_colors[i] {
                            cell.background = new_theme.ansi_colors[i];
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Mutable access to the underlying storage instance.
    pub fn storage_mut(&mut self) -> Option<&mut ScrollbackStorage> {
        if let Some(storage) = self.storage.as_mut() {
            storage.drain_completions();
            if storage.state() == PersistenceState::Disabled {
                self.persistence_state = PersistenceState::Disabled;
                if let Some(err) = storage.last_error() {
                    self.last_error = Some(err.to_string());
                }
            }
        }
        self.storage.as_mut()
    }

    /// Waits for all queued background scrollback chunk writes to complete and commits their state.
    pub fn flush(&mut self) {
        if let Some(storage) = self.storage.as_mut() {
            storage.flush_worker();
            if storage.state() == PersistenceState::Disabled {
                self.persistence_state = PersistenceState::Disabled;
                if let Some(err) = storage.last_error() {
                    self.last_error = Some(err.to_string());
                }
            }
        }
    }

    #[inline(always)]
    fn sync_storage_completions(&mut self) {
        if let Some(storage) = self.storage.as_mut()
            && storage.worker.is_some()
        {
            storage.drain_completions();
            if storage.state() == PersistenceState::Disabled {
                self.persistence_state = PersistenceState::Disabled;
                if let Some(err) = storage.last_error() {
                    self.last_error = Some(err.to_string());
                }
            }
        }
    }

    #[inline(always)]
    pub fn persistence_state(&self) -> PersistenceState {
        self.persistence_state
    }

    #[inline(always)]
    pub fn is_persistence_disabled(&self) -> bool {
        self.persistence_state == PersistenceState::Disabled
    }

    #[inline(always)]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Releases local cache entries and shrinks memory capacity.
    pub fn trim_memory(&mut self) {
        if let Some(storage) = self.storage.as_mut() {
            storage.trim_memory();
        }
        for row in &mut self.hot_rows {
            if row.cells.capacity() > row.cells.len() + 32 {
                row.cells.shrink_to_fit();
            }
        }
        self.hot_rows.shrink_to_fit();
    }

    pub fn push_line(&mut self, cells: &[Cell], wrapped: bool) {
        self.push_line_inner(cells, wrapped, None);
    }

    /// Pushes a line into scrollback while recycling `Row` allocations from `recycled`
    /// to avoid heap allocation churn during terminal resize/reflow.
    pub fn push_line_recycled(&mut self, cells: &[Cell], wrapped: bool, recycled: &mut Vec<Row>) {
        self.push_line_inner(cells, wrapped, Some(recycled));
    }

    fn push_line_inner(&mut self, cells: &[Cell], wrapped: bool, mut recycled: Option<&mut Vec<Row>>) {
        if self.max_lines == 0 && !self.infinite {
            return;
        }

        let target_cells = if wrapped {
            cells
        } else {
            trim_trailing_blank_cells(cells, self.default_bg)
        };

        if self.infinite && self.persistence_state == PersistenceState::Active {
            self.sync_storage_completions();
        }

        let is_storage_active = self.infinite
            && self.persistence_state == PersistenceState::Active
            && self.storage.as_ref().is_some_and(|s| s.is_active());

        let make_row = |recycled: &mut Option<&mut Vec<Row>>| -> Row {
            if let Some(mut r) = recycled.as_deref_mut().and_then(|pool| pool.pop()) {
                r.cells.clear();
                r.cells.extend_from_slice(target_cells);
                if r.cells.capacity() > target_cells.len().max(80) * 2 {
                    r.cells.shrink_to_fit();
                }
                r.wrapped = wrapped;
                r
            } else {
                Row {
                    cells: target_cells.to_vec(),
                    wrapped,
                }
            }
        };

        if is_storage_active {
            if self.max_lines == 0 {
                // Directly accumulate in pending chunk when hot RAM buffer limit is 0
                if let Some(storage) = self.storage.as_mut() {
                    storage.pending_chunk.push_row(target_cells, wrapped);
                    if storage.pending_chunk.len() >= SCROLLBACK_CHUNK_ROWS {
                        if let Err(e) = storage.enqueue_pending_chunk() {
                            if storage.state() == PersistenceState::Disabled {
                                self.persistence_state = PersistenceState::Disabled;
                                self.last_error = Some(e.to_string());
                            }
                        }
                    }
                }
                return;
            }

            if self.hot_rows.len() >= self.max_lines {
                let mut oldest = self.hot_rows.pop_front().unwrap();
                if let Some(storage) = self.storage.as_mut() {
                    storage
                        .pending_chunk
                        .push_row(&oldest.cells, oldest.wrapped);
                    if storage.pending_chunk.len() >= SCROLLBACK_CHUNK_ROWS {
                        if let Err(e) = storage.enqueue_pending_chunk() {
                            if storage.state() == PersistenceState::Disabled {
                                self.persistence_state = PersistenceState::Disabled;
                                self.last_error = Some(e.to_string());
                            }
                        }
                    }
                }
                // Recycle the popped row's allocation instead of dropping and reallocating
                oldest.cells.clear();
                oldest.cells.extend_from_slice(target_cells);
                if oldest.cells.capacity() > target_cells.len().max(80) * 2 {
                    oldest.cells.shrink_to_fit();
                }
                oldest.wrapped = wrapped;
                self.hot_rows.push_back(oldest);
            } else {
                let row = make_row(&mut recycled);
                self.hot_rows.push_back(row);
            }
        } else {
            // Finite mode OR Bounded Fallback mode (when infinite storage disabled/failed)
            let limit = if self.max_lines == 0 {
                FALLBACK_IN_MEMORY_LIMIT
            } else {
                self.max_lines
            };

            if self.hot_rows.len() >= limit
                && let Some(mut reused) = self.hot_rows.pop_front()
            {
                reused.cells.clear();
                reused.cells.extend_from_slice(target_cells);
                if reused.cells.capacity() > target_cells.len().max(80) * 2 {
                    reused.cells.shrink_to_fit();
                }
                reused.wrapped = wrapped;
                self.hot_rows.push_back(reused);
                return;
            }
            let row = make_row(&mut recycled);
            self.hot_rows.push_back(row);
        }
    }

    pub fn len(&self) -> usize {
        let storage_lines = self.storage.as_ref().map_or(0, |s| {
            s.total_disk_lines
                .saturating_add(s.in_flight_lines)
                .saturating_add(s.pending_chunk.len() as u64) as usize
        });
        storage_lines.saturating_add(self.hot_rows.len())
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Access row by reference slice without allocating a heap Row.
    pub fn with_row_slice<R>(&self, index: usize, f: impl FnOnce(&[Cell], bool) -> R) -> Option<R> {
        if let Some(storage) = &self.storage {
            let total_disk = storage.total_disk_lines as usize;
            let in_flight_len = storage.in_flight_lines as usize;
            let pending_len = storage.pending_chunk.len();

            if index < total_disk {
                let chunk_idx = storage.find_disk_chunk_index(index)?;
                let chunk = storage.chunks.get(chunk_idx)?;
                let row_offset = index.saturating_sub(chunk.first_line as usize);
                return storage.with_disk_row_slice(chunk_idx, row_offset, f);
            } else if index < total_disk.saturating_add(in_flight_len) {
                let mut rem = index.saturating_sub(total_disk);
                for inf in &storage.in_flight_chunks {
                    let len = inf.chunk.len();
                    if rem < len {
                        let (cells, wrapped) = inf.chunk.get_row_view(rem)?;
                        return Some(f(cells, wrapped));
                    }
                    rem -= len;
                }
                return None;
            } else if index < total_disk.saturating_add(in_flight_len).saturating_add(pending_len)
            {
                let pending_idx = index
                    .saturating_sub(total_disk)
                    .saturating_sub(in_flight_len);
                let (cells, wrapped) = storage.pending_chunk.get_row_view(pending_idx)?;
                return Some(f(cells, wrapped));
            } else {
                let hot_idx = index
                    .saturating_sub(total_disk)
                    .saturating_sub(in_flight_len)
                    .saturating_sub(pending_len);
                return self.hot_rows.get(hot_idx).map(|r| f(&r.cells, r.wrapped));
            }
        }

        self.hot_rows.get(index).map(|r| f(&r.cells, r.wrapped))
    }

    /// Iterates sequentially across `[start_idx..=end_idx]`, locking/deserializing each
    /// disk chunk once instead of once per row.
    pub fn for_each_row_in_range(
        &self,
        start_idx: usize,
        end_idx: usize,
        mut f: impl FnMut(usize, &[Cell]),
    ) {
        if start_idx > end_idx {
            return;
        }
        let total_len = self.len();
        if start_idx >= total_len {
            return;
        }
        let clamped_end = end_idx.min(total_len.saturating_sub(1));

        if let Some(storage) = &self.storage {
            let total_disk = storage.total_disk_lines as usize;
            let in_flight_len = storage.in_flight_lines as usize;
            let pending_len = storage.pending_chunk.len();
            let mut cur = start_idx;

            if cur < total_disk {
                let disk_end = clamped_end.min(total_disk - 1);
                if let Some(mut chunk_idx) = storage.find_disk_chunk_index(cur) {
                    while cur <= disk_end {
                        let Some(meta) = storage.chunks.get(chunk_idx).copied() else {
                            break;
                        };
                        let chunk_start = meta.first_line as usize;
                        let chunk_lines = meta.line_count as usize;
                        if chunk_lines == 0 {
                            chunk_idx += 1;
                            continue;
                        }
                        let chunk_end = chunk_start.saturating_add(chunk_lines - 1);
                        let range_end = disk_end.min(chunk_end);
                        let loaded = storage.with_disk_chunk(chunk_idx, |chunk| {
                            for abs_y in cur..=range_end {
                                if let Some((cells, _)) = chunk.get_row_view(abs_y - chunk_start) {
                                    f(abs_y, cells);
                                }
                            }
                        });
                        if loaded.is_none() {
                            break;
                        }
                        cur = range_end + 1;
                        chunk_idx += 1;
                    }
                }
            }

            if cur <= clamped_end && cur < total_disk.saturating_add(in_flight_len) {
                let mut chunk_base = total_disk;
                for inf in &storage.in_flight_chunks {
                    let len = inf.chunk.len();
                    let chunk_end = chunk_base.saturating_add(len);
                    if cur < chunk_end && cur <= clamped_end {
                        let end_row = clamped_end.min(chunk_end - 1);
                        for abs_y in cur..=end_row {
                            if let Some((cells, _)) = inf.chunk.get_row_view(abs_y - chunk_base) {
                                f(abs_y, cells);
                            }
                        }
                        cur = end_row + 1;
                    }
                    chunk_base = chunk_end;
                    if cur > clamped_end {
                        break;
                    }
                }
            }

            let pending_base = total_disk.saturating_add(in_flight_len);
            let pending_end = pending_base.saturating_add(pending_len);
            if cur <= clamped_end && cur >= pending_base && cur < pending_end {
                let end_row = clamped_end.min(pending_end - 1);
                for abs_y in cur..=end_row {
                    if let Some((cells, _)) =
                        storage.pending_chunk.get_row_view(abs_y - pending_base)
                    {
                        f(abs_y, cells);
                    }
                }
                cur = end_row + 1;
            }

            let hot_base = pending_end;
            if cur <= clamped_end && cur >= hot_base && !self.hot_rows.is_empty() {
                let start_hot = cur - hot_base;
                let end_hot = (clamped_end - hot_base).min(self.hot_rows.len() - 1);
                for h in start_hot..=end_hot {
                    f(hot_base + h, &self.hot_rows[h].cells);
                }
            }
            return;
        }

        if !self.hot_rows.is_empty() {
            let end_hot = clamped_end.min(self.hot_rows.len() - 1);
            for h in start_idx..=end_hot {
                f(h, &self.hot_rows[h].cells);
            }
        }
    }

    /// Iterates scrollback rows from `end_idx` down to `start_idx` in chunk batches,
    /// decompressing each disk chunk at most once. Returning `false` from `f` stops early.
    pub fn for_each_row_with_wrapped_rev(
        &self,
        start_idx: usize,
        end_idx: usize,
        mut f: impl FnMut(usize, &[Cell], bool) -> bool,
    ) {
        if start_idx > end_idx {
            return;
        }
        let total_len = self.len();
        if start_idx >= total_len {
            return;
        }
        let clamped_end = end_idx.min(total_len.saturating_sub(1));

        if let Some(storage) = &self.storage {
            let total_disk = storage.total_disk_lines as usize;
            let in_flight_len = storage.in_flight_lines as usize;
            let pending_len = storage.pending_chunk.len();
            let pending_base = total_disk.saturating_add(in_flight_len);
            let pending_end = pending_base.saturating_add(pending_len);
            let hot_base = pending_end;

            if clamped_end >= hot_base && !self.hot_rows.is_empty() {
                let start_hot = start_idx.saturating_sub(hot_base);
                let end_hot = (clamped_end - hot_base).min(self.hot_rows.len() - 1);
                for h in (start_hot..=end_hot).rev() {
                    if !f(hot_base + h, &self.hot_rows[h].cells, self.hot_rows[h].wrapped) {
                        return;
                    }
                }
            }

            if pending_len > 0 && clamped_end >= pending_base && start_idx < pending_end {
                let p_start = start_idx.saturating_sub(pending_base);
                let p_end = (clamped_end - pending_base).min(pending_len - 1);
                for r in (p_start..=p_end).rev() {
                    if let Some((cells, wrapped)) = storage.pending_chunk.get_row_view(r)
                        && !f(pending_base + r, cells, wrapped)
                    {
                        return;
                    }
                }
            }

            if in_flight_len > 0 && clamped_end >= total_disk && start_idx < pending_base {
                let mut inf_end = pending_base;
                for inf in storage.in_flight_chunks.iter().rev() {
                    let len = inf.chunk.len();
                    if len == 0 {
                        continue;
                    }
                    let inf_base = inf_end.saturating_sub(len);
                    if clamped_end >= inf_base && start_idx < inf_end {
                        let r_start = start_idx.saturating_sub(inf_base);
                        let r_end = (clamped_end - inf_base).min(len - 1);
                        for r in (r_start..=r_end).rev() {
                            if let Some((cells, wrapped)) = inf.chunk.get_row_view(r)
                                && !f(inf_base + r, cells, wrapped)
                            {
                                return;
                            }
                        }
                    }
                    inf_end = inf_base;
                    if inf_end <= start_idx {
                        break;
                    }
                }
            }

            if total_disk > 0 && start_idx < total_disk {
                let disk_end = clamped_end.min(total_disk - 1);
                if let Some(mut chunk_idx) = storage.find_disk_chunk_index(disk_end) {
                    loop {
                        let Some(meta) = storage.chunks.get(chunk_idx).copied() else {
                            break;
                        };
                        let chunk_start = meta.first_line as usize;
                        let chunk_lines = meta.line_count as usize;
                        if chunk_lines > 0 {
                            let chunk_end = chunk_start.saturating_add(chunk_lines - 1);
                            if disk_end >= chunk_start && start_idx <= chunk_end {
                                let r_start = start_idx.saturating_sub(chunk_start);
                                let r_end = disk_end.min(chunk_end) - chunk_start;
                                let mut keep_going = true;
                                let loaded = storage.with_disk_chunk(chunk_idx, |chunk| {
                                    for r in (r_start..=r_end).rev() {
                                        if let Some((cells, wrapped)) = chunk.get_row_view(r)
                                            && !f(chunk_start + r, cells, wrapped)
                                        {
                                            keep_going = false;
                                            break;
                                        }
                                    }
                                });
                                if loaded.is_none() || !keep_going {
                                    break;
                                }
                            }
                        }
                        if chunk_idx == 0 || chunk_start <= start_idx {
                            break;
                        }
                        chunk_idx -= 1;
                    }
                }
            }
            return;
        }

        if !self.hot_rows.is_empty() {
            let end_hot = clamped_end.min(self.hot_rows.len() - 1);
            for h in (start_idx..=end_hot).rev() {
                if !f(h, &self.hot_rows[h].cells, self.hot_rows[h].wrapped) {
                    return;
                }
            }
        }
    }

    pub fn get_row(&self, index: usize) -> Option<Row> {
        self.with_row_slice(index, |cells, wrapped| Row {
            cells: cells.to_vec(),
            wrapped,
        })
    }

    pub fn copy_row_to_slice(&self, index: usize, dest: &mut [Cell], default_cell: Cell) -> bool {
        self.with_row_slice(index, |cells, _| {
            let copy_len = cells.len().min(dest.len());
            dest[..copy_len].copy_from_slice(&cells[..copy_len]);
            if copy_len < dest.len() {
                dest[copy_len..].fill(default_cell);
            }
            true
        })
        .unwrap_or(false)
    }

    pub fn clear(&mut self) {
        self.hot_rows.clear();
        self.hot_rows.shrink_to_fit();
        if self.infinite {
            if self.persistence_state == PersistenceState::Disabled || self.storage.is_none() {
                if let Some(new_storage) = ScrollbackStorage::new() {
                    self.storage = Some(new_storage);
                    self.persistence_state = PersistenceState::Active;
                    self.last_error = None;
                }
            } else if let Some(storage) = self.storage.as_mut() {
                storage.cancel_and_fence_worker();
                storage.in_flight_chunks.clear();
                storage.in_flight_lines = 0;
                storage.recycled_chunk = None;
                storage.pending_chunk.clear();
                storage.pending_chunk.cells.shrink_to_fit();
                storage.pending_chunk.rows.shrink_to_fit();
                storage.chunks.clear();
                if let Ok(mut cache) = storage.local_cache.lock() {
                    cache.clear();
                }
                storage.trim_memory();
                if let Ok(mut global_cache) = storage.global_cache.lock() {
                    global_cache.invalidate_storage(storage.id);
                }
                storage.total_disk_lines = 0;
                storage.consecutive_failures = 0;
                storage.last_error = None;
                if let Ok(mut file) = storage.file.try_borrow_mut() {
                    let _ = file.set_len(0);
                    let _ = file.seek(SeekFrom::Start(0));
                }
            }
        } else if let Some(storage) = self.storage.as_mut() {
            storage.cancel_and_fence_worker();
            storage.in_flight_chunks.clear();
            storage.in_flight_lines = 0;
            storage.recycled_chunk = None;
            storage.pending_chunk.clear();
            storage.pending_chunk.cells.shrink_to_fit();
            storage.pending_chunk.rows.shrink_to_fit();
            storage.chunks.clear();
            storage.trim_memory();
            storage.total_disk_lines = 0;
        }
    }

    /// Attempts to recover or re-enable disk persistence if it was previously disabled.
    pub fn try_recover_persistence(&mut self) -> Result<(), ScrollbackError> {
        if !self.infinite {
            return Ok(());
        }

        match ScrollbackStorage::new() {
            Some(new_storage) => {
                self.storage = Some(new_storage);
                self.persistence_state = PersistenceState::Active;
                self.last_error = None;
                info!("Infinite scrollback disk persistence recovered with new storage file");
                Ok(())
            }
            None => {
                let err = ScrollbackError::TempfileCreation(std::io::Error::other(
                    "Recovery failed: unable to allocate new temporary file",
                ));
                self.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Clears only the active hot RAM buffer and pending chunk without truncating cold disk chunks.
    pub fn clear_hot(&mut self) {
        self.hot_rows.clear();
        if let Some(storage) = self.storage.as_mut() {
            storage.pending_chunk.clear();
        }
    }

    /// Truncates the scrollback buffer so that only the oldest `keep_len` rows remain.
    pub fn truncate(&mut self, keep_len: usize) {
        self.truncate_inner(keep_len, None);
    }

    /// Truncates scrollback to `keep_len` while retaining `hot_rows` capacity and moving
    /// truncated `Row` buffers into `recycled` for zero-allocation reflow reuse.
    pub fn truncate_for_reflow(&mut self, keep_len: usize, recycled: &mut Vec<Row>) {
        self.truncate_inner(keep_len, Some(recycled));
    }

    fn truncate_inner(&mut self, keep_len: usize, mut recycled: Option<&mut Vec<Row>>) {
        if keep_len == 0 {
            if let Some(pool) = recycled.as_deref_mut() {
                pool.extend(self.hot_rows.drain(..));
                let has_disk_or_pending = self.storage.as_ref().is_some_and(|s| {
                    s.total_disk_lines > 0 || s.in_flight_lines > 0 || !s.pending_chunk.is_empty()
                });
                if has_disk_or_pending {
                    self.clear();
                }
            } else {
                self.clear();
            }
            return;
        }
        if keep_len >= self.len() {
            return;
        }

        let Some(storage) = self.storage.as_mut() else {
            if let Some(pool) = recycled.as_deref_mut() {
                pool.extend(self.hot_rows.drain(keep_len..));
            } else {
                self.hot_rows.truncate(keep_len);
            }
            return;
        };

        storage.drain_completions();
        let total_disk = storage.total_disk_lines as usize;
        let in_flight_len = storage.in_flight_lines as usize;
        let pending_len = storage.pending_chunk.len();

        if keep_len >= total_disk + in_flight_len + pending_len {
            let hot_keep = keep_len - (total_disk + in_flight_len + pending_len);
            if let Some(pool) = recycled.as_deref_mut() {
                pool.extend(self.hot_rows.drain(hot_keep..));
            } else {
                self.hot_rows.truncate(hot_keep);
            }
            if storage.state() == PersistenceState::Disabled {
                self.persistence_state = PersistenceState::Disabled;
                self.last_error = storage.last_error.clone();
            }
            return;
        }

        if let Some(pool) = recycled.as_deref_mut() {
            pool.extend(self.hot_rows.drain(..));
        } else {
            self.hot_rows.clear();
        }

        if keep_len >= total_disk + in_flight_len {
            let pending_keep = keep_len - (total_disk + in_flight_len);
            if pending_keep == 0 {
                storage.pending_chunk.clear();
            } else if pending_keep < storage.pending_chunk.rows.len() {
                let cell_end = storage.pending_chunk.rows[pending_keep].start as usize;
                storage.pending_chunk.rows.truncate(pending_keep);
                storage.pending_chunk.cells.truncate(cell_end);
            }
            if storage.state() == PersistenceState::Disabled {
                self.persistence_state = PersistenceState::Disabled;
                self.last_error = storage.last_error.clone();
            }
            return;
        }

        // keep_len < total_disk + in_flight_len: wait for in-flight writes to settle
        // before slicing disk/in-flight chunks.
        storage.flush_worker();
        if storage.state() == PersistenceState::Disabled {
            self.persistence_state = PersistenceState::Disabled;
            self.last_error = storage.last_error.clone();
        }

        let total_disk = storage.total_disk_lines as usize;
        if keep_len >= total_disk {
            let rel_keep = keep_len - total_disk;
            // Handle any retained failed chunks in in_flight_chunks (when Disabled) plus pending_chunk
            let mut rem = rel_keep;
            let mut keep_chunks = 0usize;
            for inf in &storage.in_flight_chunks {
                if rem >= inf.chunk.len() {
                    rem -= inf.chunk.len();
                    keep_chunks += 1;
                } else {
                    break;
                }
            }
            if keep_chunks < storage.in_flight_chunks.len() {
                let partial_chunk = storage.in_flight_chunks[keep_chunks].chunk.clone();
                storage.in_flight_chunks.truncate(keep_chunks);
                storage.in_flight_lines = storage
                    .in_flight_chunks
                    .iter()
                    .map(|c| c.chunk.len() as u64)
                    .sum();
                storage.pending_chunk.clear();
                for r in 0..rem {
                    if let Some((cells, wrapped)) = partial_chunk.get_row_view(r) {
                        storage.pending_chunk.push_row(cells, wrapped);
                    }
                }
            } else if rem == 0 {
                storage.pending_chunk.clear();
            } else if rem < storage.pending_chunk.rows.len() {
                let cell_end = storage.pending_chunk.rows[rem].start as usize;
                storage.pending_chunk.rows.truncate(rem);
                storage.pending_chunk.cells.truncate(cell_end);
            }
            return;
        }

        // keep_len < total_disk: drop disk chunks at or beyond keep_len,
        // copying any partial prefix of the boundary chunk back into pending_chunk.
        storage.in_flight_chunks.clear();
        storage.in_flight_lines = 0;
        storage.pending_chunk.clear();
        let target = keep_len as u64;
        let mut cut_chunk_idx = storage.chunks.len();
        for (idx, chunk) in storage.chunks.iter().enumerate() {
            if chunk.first_line + (chunk.line_count as u64) > target {
                cut_chunk_idx = idx;
                break;
            }
        }

        if cut_chunk_idx < storage.chunks.len() {
            let boundary = storage.chunks[cut_chunk_idx];
            let keep_in_chunk = target.saturating_sub(boundary.first_line) as usize;
            if keep_in_chunk > 0 {
                let mut copied = Vec::with_capacity(keep_in_chunk);
                let mut missing = false;
                for r in 0..keep_in_chunk {
                    if let Some(row) =
                        storage.with_disk_row_slice(cut_chunk_idx, r, |cells, wrapped| Row {
                            cells: cells.to_vec(),
                            wrapped,
                        })
                    {
                        copied.push(row);
                    } else {
                        missing = true;
                        break;
                    }
                }
                if missing {
                    warn!(
                        "Scrollback truncate aborted partial disk copy at chunk {} (disk error/corruption)",
                        cut_chunk_idx
                    );
                    storage.state = PersistenceState::Disabled;
                    return;
                }
                for row in copied {
                    storage.pending_chunk.push_row(&row.cells, row.wrapped);
                }
            }

            storage.chunks.truncate(cut_chunk_idx);
            storage.total_disk_lines = boundary.first_line;
            if let Ok(mut cache) = storage.local_cache.lock() {
                cache.entries.retain(|c| c.chunk_id < cut_chunk_idx);
            }
            if let Ok(mut global_cache) = storage.global_cache.lock() {
                global_cache.invalidate_storage(storage.id);
            }
            let new_file_len = storage
                .chunks
                .last()
                .map_or(0, |c| c.file_offset + c.byte_len as u64);
            if let Ok(mut file) = storage.file.try_borrow_mut() {
                let _ = file.set_len(new_file_len);
                let _ = file.seek(SeekFrom::Start(new_file_len));
            }
        }
    }

    /// Number of rows currently resident in RAM (hot rows + pending chunk + in-flight + cache).
    pub fn resident_row_count(&self) -> usize {
        let hot = self.hot_rows.len();
        let pending = self.storage.as_ref().map_or(0, |s| s.pending_chunk.len());
        let in_flight = self
            .storage
            .as_ref()
            .map_or(0, |s| s.in_flight_lines as usize);
        let cached: usize = self.storage.as_ref().map_or(0, |s| {
            s.local_cache
                .lock()
                .map_or(0, |c| c.entries.iter().map(|e| e.chunk.len()).sum())
        });
        hot + pending + in_flight + cached
    }

    /// Heap bytes currently pinned in this scrollback's per-storage local chunk cache.
    pub fn cached_bytes(&self) -> usize {
        self.storage.as_ref().map_or(0, |s| s.local_cached_bytes())
    }

    /// Number of rows committed to disk.
    pub fn disk_rows(&self) -> u64 {
        self.storage.as_ref().map_or(0, |s| s.total_disk_lines)
    }

    /// Total number of chunk index entries.
    pub fn chunk_count(&self) -> usize {
        self.storage.as_ref().map_or(0, |s| s.chunks.len())
    }
}

impl Default for Scrollback {
    fn default() -> Self {
        Self::new(2000, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::cell::{Cell, CellFlags, Color};

    fn make_test_cell(ch: char, fg_r: u8) -> Cell {
        let mut cell = Cell::new(
            ch,
            Color {
                r: fg_r,
                g: 200,
                b: 100,
            },
            Color {
                r: 10,
                g: 20,
                b: 30,
            },
            CellFlags::BOLD | CellFlags::UNDERLINE,
        );
        cell.underline_color = None;
        cell
    }

    #[test]
    fn test_infinite_scrollback_chunk_flushing_and_bounded_ram() {
        let mut scrollback = Scrollback::new(100, true);

        // Push 1,500 rows. (With hot limit 100 and chunk size 512, this will produce 2 flushed disk chunks)
        for i in 0..1500 {
            let ch = (b'A' + (i % 26) as u8) as char;
            let cell = make_test_cell(ch, (i % 256) as u8);
            scrollback.push_line(&[cell], i % 2 == 0);
        }

        scrollback.flush();
        assert_eq!(scrollback.len(), 1500);
        assert_eq!(scrollback.chunk_count(), 2);
        assert_eq!(scrollback.disk_rows(), 1024);

        // RAM resident rows must be strictly bounded:
        // hot_rows (100) + pending_chunk (1500 - 100 - 1024 = 376) + cache (0) = 476 rows
        assert!(scrollback.resident_row_count() <= 100 + SCROLLBACK_CHUNK_ROWS);

        // Retrieve row 0 (from first disk chunk)
        let row_0 = scrollback.get_row(0).expect("Row 0 should exist");
        assert_eq!(row_0.cells[0].character, 'A');
        assert!(row_0.wrapped);
        assert_eq!(row_0.cells[0].flags, CellFlags::BOLD | CellFlags::UNDERLINE);

        // Retrieve row 512 (from second disk chunk)
        let row_512 = scrollback.get_row(512).expect("Row 512 should exist");
        let expected_ch = (b'A' + (512 % 26) as u8) as char;
        assert_eq!(row_512.cells[0].character, expected_ch);
        assert!(row_512.wrapped);

        // Retrieve row 1499 (from hot RAM)
        let row_1499 = scrollback.get_row(1499).expect("Row 1499 should exist");
        let expected_ch_1499 = (b'A' + (1499 % 26) as u8) as char;
        assert_eq!(row_1499.cells[0].character, expected_ch_1499);
        assert!(!row_1499.wrapped);
    }

    #[test]
    fn test_infinite_scrollback_cache_behavior() {
        let mut scrollback = Scrollback::new(50, true);

        for _ in 0..1200 {
            let cell = make_test_cell('X', 255);
            scrollback.push_line(&[cell], false);
        }

        scrollback.flush();
        assert_eq!(scrollback.chunk_count(), 2);

        // Repeated reads from chunk 0 should hit the cache without error
        for _ in 0..10 {
            let row = scrollback.get_row(10).unwrap();
            assert_eq!(row.cells[0].character, 'X');
        }

        // Read from chunk 1
        let row_chunk1 = scrollback.get_row(600).unwrap();
        assert_eq!(row_chunk1.cells[0].character, 'X');
    }

    #[test]
    fn test_infinite_scrollback_clear() {
        let mut scrollback = Scrollback::new(50, true);

        for i in 0..2000 {
            let cell = make_test_cell('C', (i % 255) as u8);
            scrollback.push_line(&[cell], false);
        }

        scrollback.flush();
        assert_eq!(scrollback.len(), 2000);
        assert!(scrollback.chunk_count() > 0);

        scrollback.clear();

        assert_eq!(scrollback.len(), 0);
        assert!(scrollback.is_empty());
        assert_eq!(scrollback.resident_row_count(), 0);
        assert_eq!(scrollback.disk_rows(), 0);
        assert_eq!(scrollback.chunk_count(), 0);
    }

    #[test]
    fn test_finite_scrollback_mode() {
        let mut scrollback = Scrollback::new(10, false);

        for i in 0..25 {
            let cell = make_test_cell((b'0' + (i % 10) as u8) as char, 255);
            scrollback.push_line(&[cell], false);
        }

        assert_eq!(scrollback.len(), 10);
        assert_eq!(scrollback.disk_rows(), 0);
        assert_eq!(scrollback.chunk_count(), 0);

        // The oldest row in 10-line buffer should be line 15 ('5')
        let row_0 = scrollback.get_row(0).unwrap();
        assert_eq!(row_0.cells[0].character, '5');

        // The newest row should be line 24 ('4')
        let row_9 = scrollback.get_row(9).unwrap();
        assert_eq!(row_9.cells[0].character, '4');
    }

    #[test]
    fn test_scrollback_limit_zero() {
        // Finite mode with limit 0 -> no scrollback
        let mut finite_zero = Scrollback::new(0, false);
        finite_zero.push_line(&[make_test_cell('A', 255)], false);
        assert_eq!(finite_zero.len(), 0);

        // Infinite mode with limit 0 -> disk accumulation
        let mut infinite_zero = Scrollback::new(0, true);
        for _ in 0..600 {
            infinite_zero.push_line(&[make_test_cell('Z', 255)], false);
        }
        infinite_zero.flush();
        assert_eq!(infinite_zero.len(), 600);
        assert_eq!(infinite_zero.chunk_count(), 1);
        assert_eq!(infinite_zero.disk_rows(), 512);
        assert_eq!(infinite_zero.get_row(0).unwrap().cells[0].character, 'Z');
    }

    #[test]
    fn test_copy_row_to_slice_zero_allocation() {
        let mut scrollback = Scrollback::new(10, false);
        let default_cell = make_test_cell(' ', 0);
        let cell_a = make_test_cell('A', 255);
        let cell_b = make_test_cell('B', 255);

        scrollback.push_line(&[cell_a, cell_b], false);

        let mut target_slice = vec![default_cell; 5];
        let copied = scrollback.copy_row_to_slice(0, &mut target_slice, default_cell);
        assert!(copied);
        assert_eq!(target_slice[0].character, 'A');
        assert_eq!(target_slice[1].character, 'B');
        assert_eq!(target_slice[2].character, ' ');
    }

    #[test]
    fn test_for_each_row_with_wrapped_rev_covers_hot_pending_and_disk_in_order() {
        let mut sb = Scrollback::new(0, true);
        for i in 0..600u32 {
            let ch = char::from_u32(('A' as u32) + (i % 26)).unwrap();
            sb.push_line(&[make_test_cell(ch, 255)], i % 2 == 1);
        }
        let mut seen = Vec::new();
        sb.for_each_row_with_wrapped_rev(500, 599, |idx, cells, wrapped| {
            seen.push((idx, cells[0].character, wrapped));
            true
        });
        assert_eq!(seen.len(), 100);
        assert_eq!(seen[0].0, 599);
        assert_eq!(seen[99].0, 500);
        for (pos, &(idx, ch, wrapped)) in seen.iter().enumerate() {
            let expected_idx = 599 - pos;
            let expected_ch = char::from_u32(('A' as u32) + (expected_idx as u32 % 26)).unwrap();
            assert_eq!(idx, expected_idx);
            assert_eq!(ch, expected_ch);
            assert_eq!(wrapped, expected_idx % 2 == 1);
        }
    }
}
