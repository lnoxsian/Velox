use crate::screen::cell::{Cell, Color};
use bincode;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use tempfile::tempfile;

pub const SCROLLBACK_CHUNK_ROWS: usize = 512;
pub const CHUNK_CACHE_CAPACITY: usize = 4;
pub const MAX_CONSECUTIVE_FLUSH_FAILURES: usize = 3;
pub const MAX_SERIALIZED_CHUNK_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PENDING_CHUNK_ROWS: usize = SCROLLBACK_CHUNK_ROWS * 2;
pub const FALLBACK_IN_MEMORY_LIMIT: usize = 2000;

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
    pub access_tick: u64,
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);

pub const GLOBAL_SCROLLBACK_CACHE_MAX_CHUNKS: usize = 24;

/// Global LRU cache for deserialized disk chunks across all terminal panes.
pub struct GlobalScrollbackCache {
    chunks: Vec<GlobalCachedChunk>,
    max_chunks: usize,
    tick: u64,
}

struct GlobalCachedChunk {
    storage_id: u64,
    chunk_idx: usize,
    chunk: Arc<Chunk>,
    access_tick: u64,
}

impl GlobalScrollbackCache {
    pub fn new(max_chunks: usize) -> Self {
        Self {
            chunks: Vec::with_capacity(max_chunks),
            max_chunks,
            tick: 0,
        }
    }

    pub fn get(&mut self, storage_id: u64, chunk_idx: usize) -> Option<Arc<Chunk>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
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

    pub fn insert(&mut self, storage_id: u64, chunk_idx: usize, chunk: impl Into<Arc<Chunk>>) {
        let chunk = chunk.into();
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(c) = self
            .chunks
            .iter_mut()
            .find(|c| c.storage_id == storage_id && c.chunk_idx == chunk_idx)
        {
            c.chunk = chunk;
            c.access_tick = tick;
            return;
        }
        if self.chunks.len() >= self.max_chunks
            && let Some((oldest_idx, _)) = self
                .chunks
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.access_tick)
        {
            self.chunks.swap_remove(oldest_idx);
        }
        self.chunks.push(GlobalCachedChunk {
            storage_id,
            chunk_idx,
            chunk,
            access_tick: tick,
        });
    }

    pub fn invalidate_storage(&mut self, storage_id: u64) {
        self.chunks.retain(|c| c.storage_id != storage_id);
    }

    pub fn current_cached_chunks(&self) -> usize {
        self.chunks.len()
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.chunks.shrink_to_fit();
    }
}

static GLOBAL_SCROLLBACK_CACHE: OnceLock<Mutex<GlobalScrollbackCache>> = OnceLock::new();

pub fn get_global_scrollback_cache() -> &'static Mutex<GlobalScrollbackCache> {
    GLOBAL_SCROLLBACK_CACHE.get_or_init(|| {
        Mutex::new(GlobalScrollbackCache::new(
            GLOBAL_SCROLLBACK_CACHE_MAX_CHUNKS,
        ))
    })
}

pub fn clear_global_scrollback_cache() {
    if let Some(mutex) = GLOBAL_SCROLLBACK_CACHE.get()
        && let Ok(mut cache) = mutex.lock()
    {
        cache.clear();
    }
}

pub struct ScrollbackStorage {
    id: u64,
    file: RefCell<File>,
    chunks: Vec<ChunkIndex>,
    pub(crate) pending_chunk: Chunk,
    local_cache: RefCell<Vec<CachedChunk>>,
    tick_counter: RefCell<u64>,
    serialize_buf: RefCell<Vec<u8>>,
    read_buf: RefCell<Vec<u8>>,
    total_disk_lines: u64,
    state: PersistenceState,
    consecutive_failures: usize,
    last_error: Option<String>,
}

impl Drop for ScrollbackStorage {
    fn drop(&mut self) {
        if let Ok(mut global_cache) = get_global_scrollback_cache().lock() {
            global_cache.invalidate_storage(self.id);
        }
    }
}

impl ScrollbackStorage {
    pub fn new() -> Option<Self> {
        let id = NEXT_STORAGE_ID.fetch_add(1, Ordering::Relaxed);
        match tempfile() {
            Ok(f) => Some(Self::init_with_file(id, f)),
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

    fn init_with_file(id: u64, file: File) -> Self {
        Self {
            id,
            file: RefCell::new(file),
            chunks: Vec::new(),
            pending_chunk: Chunk::empty(),
            local_cache: RefCell::new(Vec::new()),
            tick_counter: RefCell::new(0),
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
        Self::init_with_file(id, file)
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
        if let Ok(mut cache) = self.local_cache.try_borrow_mut() {
            cache.clear();
            cache.shrink_to_fit();
        }
        if let Ok(mut buf) = self.serialize_buf.try_borrow_mut() {
            buf.clear();
            buf.shrink_to_fit();
        }
        if let Ok(mut buf) = self.read_buf.try_borrow_mut() {
            buf.clear();
            buf.shrink_to_fit();
        }
        if self.pending_chunk.is_empty() {
            self.pending_chunk.cells.shrink_to_fit();
            self.pending_chunk.rows.shrink_to_fit();
        }
    }

    pub fn flush_pending_chunk(&mut self) -> Result<(), ScrollbackError> {
        if self.pending_chunk.is_empty() {
            return Ok(());
        }

        if self.state == PersistenceState::Disabled {
            return Err(ScrollbackError::CorruptedMetadata(
                "Disk persistence is disabled".to_string(),
            ));
        }

        let line_count = match u32::try_from(self.pending_chunk.len()) {
            Ok(count) => count,
            Err(_) => {
                let err = ScrollbackError::CorruptedMetadata(format!(
                    "Pending chunk length {} exceeds u32::MAX",
                    self.pending_chunk.len()
                ));
                self.record_flush_failure(&err);
                return Err(err);
            }
        };

        let first_line = self.total_disk_lines;

        if self.serialize_buf.try_borrow_mut().is_err() {
            let err = ScrollbackError::BorrowConflict;
            self.record_flush_failure(&err);
            return Err(err);
        }
        let mut serialize_buf = self.serialize_buf.borrow_mut();
        serialize_buf.clear();

        if let Err(e) = bincode::serialize_into(&mut *serialize_buf, &self.pending_chunk) {
            drop(serialize_buf);
            let err = ScrollbackError::Serialization(e);
            error!("Failed to serialize scrollback chunk: {}", err);
            self.record_flush_failure(&err);
            return Err(err);
        }

        let serialized_len = serialize_buf.len();
        if serialized_len == 0 || serialized_len > MAX_SERIALIZED_CHUNK_BYTES {
            drop(serialize_buf);
            let err = ScrollbackError::OversizedChunk {
                size: serialized_len,
                max: MAX_SERIALIZED_CHUNK_BYTES,
            };
            error!("Scrollback chunk serialization invalid size: {}", err);
            self.record_flush_failure(&err);
            return Err(err);
        }

        let byte_len = match u32::try_from(serialized_len) {
            Ok(len) => len,
            Err(_) => {
                drop(serialize_buf);
                let err = ScrollbackError::OversizedChunk {
                    size: serialized_len,
                    max: u32::MAX as usize,
                };
                self.record_flush_failure(&err);
                return Err(err);
            }
        };

        if self.file.try_borrow_mut().is_err() {
            drop(serialize_buf);
            let err = ScrollbackError::BorrowConflict;
            self.record_flush_failure(&err);
            return Err(err);
        }
        let mut file = self.file.borrow_mut();

        let offset = match file.seek(SeekFrom::End(0)) {
            Ok(off) => off,
            Err(e) => {
                drop(file);
                drop(serialize_buf);
                let err = ScrollbackError::Seek {
                    offset: 0,
                    source: e,
                };
                error!("Failed to seek to end of scrollback file: {}", err);
                self.record_flush_failure(&err);
                return Err(err);
            }
        };

        if let Err(e) = file.write_all(&serialize_buf) {
            drop(file);
            drop(serialize_buf);
            let err = ScrollbackError::Write {
                bytes: serialized_len,
                source: e,
            };
            error!("Failed to write scrollback chunk to disk: {}", err);
            self.record_flush_failure(&err);
            return Err(err);
        }

        drop(file);
        // Release serialization buffer if it grew past 256 KiB
        if serialize_buf.capacity() > 256 * 1024 {
            *serialize_buf = Vec::new();
        }
        drop(serialize_buf);

        // Success: record index, advance total disk lines, clear pending
        self.chunks.push(ChunkIndex {
            first_line,
            line_count,
            file_offset: offset,
            byte_len,
        });
        self.total_disk_lines = self.total_disk_lines.saturating_add(line_count as u64);
        self.pending_chunk.clear();
        self.consecutive_failures = 0;

        Ok(())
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

        // Cap pending_chunk to MAX_PENDING_CHUNK_ROWS to prevent unbounded memory growth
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

    fn next_tick(&self) -> u64 {
        let mut tick = self.tick_counter.borrow_mut();
        *tick = tick.wrapping_add(1);
        *tick
    }

    fn with_disk_row_slice<R>(
        &self,
        chunk_idx: usize,
        row_offset: usize,
        f: impl FnOnce(&[Cell], bool) -> R,
    ) -> Option<R> {
        let tick = self.next_tick();

        // 1. Check in-memory local chunk cache
        {
            let mut cache = self.local_cache.borrow_mut();
            if let Some(pos) = cache.iter().position(|c| c.chunk_id == chunk_idx) {
                cache[pos].access_tick = tick;
                let (cells, wrapped) = cache[pos].chunk.get_row_view(row_offset)?;
                return Some(f(cells, wrapped));
            }
        }

        // 2. Check global LRU chunk cache
        if let Ok(mut global_cache) = get_global_scrollback_cache().lock()
            && let Some(chunk) = global_cache.get(self.id, chunk_idx)
        {
            let (cells, wrapped) = chunk.get_row_view(row_offset)?;
            let result = f(cells, wrapped);
            let mut cache = self.local_cache.borrow_mut();
            if cache.len() >= CHUNK_CACHE_CAPACITY
                && let Some((oldest_idx, _)) =
                    cache.iter().enumerate().min_by_key(|(_, c)| c.access_tick)
            {
                cache.swap_remove(oldest_idx);
            }
            cache.push(CachedChunk {
                chunk_id: chunk_idx,
                chunk,
                access_tick: tick,
            });
            return Some(result);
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

        if let Err(e) = file.read_exact(&mut read_buf[..needed_len]) {
            error!(
                "Scrollback read_exact failed ({} bytes at offset {}) for chunk {}: {}",
                needed_len, chunk_meta.file_offset, chunk_idx, e
            );
            return None;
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
        let result = f(cells, wrapped);
        let arc_chunk = Arc::new(chunk);

        // 4. Insert into global cache and local cache
        if let Ok(mut global_cache) = get_global_scrollback_cache().lock() {
            global_cache.insert(self.id, chunk_idx, Arc::clone(&arc_chunk));
        }

        let mut cache = self.local_cache.borrow_mut();
        if cache.len() >= CHUNK_CACHE_CAPACITY
            && let Some((oldest_idx, _)) =
                cache.iter().enumerate().min_by_key(|(_, c)| c.access_tick)
        {
            cache.swap_remove(oldest_idx);
        }
        cache.push(CachedChunk {
            chunk_id: chunk_idx,
            chunk: arc_chunk,
            access_tick: tick,
        });

        // Release read buffer if it grew past 256 KiB
        if read_buf.capacity() > 256 * 1024 {
            *read_buf = Vec::new();
        }

        Some(result)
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
        self.storage.as_mut()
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
                        if let Err(e) = storage.flush_pending_chunk() {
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
                        if let Err(e) = storage.flush_pending_chunk() {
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
            let pending_len = storage.pending_chunk.len();

            if index < total_disk {
                // O(1) Fast-Path: when chunks have uniform SCROLLBACK_CHUNK_ROWS sizing
                let guessed_idx = index / SCROLLBACK_CHUNK_ROWS;
                let chunk_idx = if let Some(chunk) = storage.chunks.get(guessed_idx) {
                    let start = chunk.first_line as usize;
                    let end = start.saturating_add(chunk.line_count as usize);
                    if index >= start && index < end {
                        guessed_idx
                    } else {
                        // Fallback to binary search for non-uniform chunks
                        match storage.chunks.binary_search_by(|c| {
                            let s = c.first_line as usize;
                            let e = s.saturating_add(c.line_count as usize);
                            if index < s {
                                std::cmp::Ordering::Greater
                            } else if index >= e {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        }) {
                            Ok(idx) => idx,
                            Err(_) => return None,
                        }
                    }
                } else {
                    match storage.chunks.binary_search_by(|c| {
                        let s = c.first_line as usize;
                        let e = s.saturating_add(c.line_count as usize);
                        if index < s {
                            std::cmp::Ordering::Greater
                        } else if index >= e {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    }) {
                        Ok(idx) => idx,
                        Err(_) => return None,
                    }
                };

                let chunk = storage.chunks.get(chunk_idx)?;
                let row_offset = index.saturating_sub(chunk.first_line as usize);
                return storage.with_disk_row_slice(chunk_idx, row_offset, f);
            } else if index < total_disk.saturating_add(pending_len) {
                let pending_idx = index.saturating_sub(total_disk);
                let (cells, wrapped) = storage.pending_chunk.get_row_view(pending_idx)?;
                return Some(f(cells, wrapped));
            } else {
                let hot_idx = index.saturating_sub(total_disk).saturating_sub(pending_len);
                return self.hot_rows.get(hot_idx).map(|r| f(&r.cells, r.wrapped));
            }
        }

        self.hot_rows.get(index).map(|r| f(&r.cells, r.wrapped))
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
                storage.pending_chunk.clear();
                storage.pending_chunk.cells.shrink_to_fit();
                storage.pending_chunk.rows.shrink_to_fit();
                storage.chunks.clear();
                storage.local_cache.borrow_mut().clear();
                storage.trim_memory();
                if let Ok(mut global_cache) = get_global_scrollback_cache().lock() {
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
                let has_disk_or_pending = self
                    .storage
                    .as_ref()
                    .is_some_and(|s| s.total_disk_lines > 0 || !s.pending_chunk.is_empty());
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

        let total_disk = storage.total_disk_lines as usize;
        let pending_len = storage.pending_chunk.len();

        if keep_len >= total_disk + pending_len {
            let hot_keep = keep_len - (total_disk + pending_len);
            if let Some(pool) = recycled.as_deref_mut() {
                pool.extend(self.hot_rows.drain(hot_keep..));
            } else {
                self.hot_rows.truncate(hot_keep);
            }
            return;
        }

        if let Some(pool) = recycled.as_deref_mut() {
            pool.extend(self.hot_rows.drain(..));
        } else {
            self.hot_rows.clear();
        }

        if keep_len >= total_disk {
            let pending_keep = keep_len - total_disk;
            if pending_keep == 0 {
                storage.pending_chunk.clear();
            } else if pending_keep < storage.pending_chunk.rows.len() {
                let cell_end = storage.pending_chunk.rows[pending_keep].start as usize;
                storage.pending_chunk.rows.truncate(pending_keep);
                storage.pending_chunk.cells.truncate(cell_end);
            }
            return;
        }

        // keep_len < total_disk: drop disk chunks at or beyond keep_len,
        // copying any partial prefix of the boundary chunk back into pending_chunk.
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
                for r in 0..keep_in_chunk {
                    if let Some(row) =
                        storage.with_disk_row_slice(cut_chunk_idx, r, |cells, wrapped| Row {
                            cells: cells.to_vec(),
                            wrapped,
                        })
                    {
                        copied.push(row);
                    }
                }
                for row in copied {
                    storage.pending_chunk.push_row(&row.cells, row.wrapped);
                }
            }

            storage.chunks.truncate(cut_chunk_idx);
            storage.total_disk_lines = boundary.first_line;
            storage
                .local_cache
                .borrow_mut()
                .retain(|c| c.chunk_id < cut_chunk_idx);
            if let Ok(mut global_cache) = get_global_scrollback_cache().lock() {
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

    /// Number of rows currently resident in RAM (hot rows + pending chunk + cache).
    pub fn resident_row_count(&self) -> usize {
        let hot = self.hot_rows.len();
        let pending = self.storage.as_ref().map_or(0, |s| s.pending_chunk.len());
        let cached: usize = self.storage.as_ref().map_or(0, |s| {
            s.local_cache.borrow().iter().map(|c| c.chunk.len()).sum()
        });
        hot + pending + cached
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
}
