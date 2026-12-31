use super::cache::{GlobalScrollbackCache, LocalChunkCache, get_global_scrollback_cache};
use super::types::{
    Chunk, ChunkIndex, MAX_CONSECUTIVE_FLUSH_FAILURES, MAX_PENDING_CHUNK_ROWS,
    MAX_SERIALIZED_CHUNK_BYTES, PersistenceState, SCROLLBACK_CHUNK_ROWS, ScrollbackError,
};
use super::writer_pool::{
    InFlightChunk, PoolEnqueueError, SCROLLBACK_WORKER_QUEUE_CAPACITY, ScrollbackWriterPool,
    WorkerResult, get_global_scrollback_writer_pool,
};
use crate::screen::cell::Cell;
use bincode;
use log::{error, warn};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use tempfile::tempfile;

static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);

pub struct ScrollbackStorage {
    pub(super) id: u64,
    pub(super) file: RefCell<File>,
    pub(super) chunks: Vec<ChunkIndex>,
    pub(crate) pending_chunk: Chunk,
    pub(super) in_flight_chunks: VecDeque<InFlightChunk>,
    pub(super) in_flight_lines: u64,
    pub(super) recycled_chunk: Option<Chunk>,
    pub(super) writer_pool: Option<Arc<ScrollbackWriterPool>>,
    pub(super) use_global_pool: bool,
    pub(super) writer_registered: bool,
    result_rx: Option<Receiver<WorkerResult>>,
    generation: u64,
    shared_generation: Arc<AtomicU64>,
    next_seq_id: u64,
    pub(super) local_cache: Arc<Mutex<LocalChunkCache>>,
    pub(super) global_cache: Arc<Mutex<GlobalScrollbackCache>>,
    tick_counter: Arc<AtomicU64>,
    serialize_buf: RefCell<Vec<u8>>,
    read_buf: RefCell<Vec<u8>>,
    pub(super) total_disk_lines: u64,
    pub(super) state: PersistenceState,
    pub(super) consecutive_failures: usize,
    pub(super) last_error: Option<String>,
}

impl Drop for ScrollbackStorage {
    fn drop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.shared_generation
            .store(self.generation, Ordering::Release);
        if self.writer_registered
            && let Some(ref pool) = self.writer_pool
        {
            pool.unregister_storage(self.id);
        }
        self.result_rx = None;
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
            writer_pool: None,
            use_global_pool: true,
            writer_registered: false,
            result_rx: None,
            generation: 0,
            shared_generation: Arc::new(AtomicU64::new(0)),
            next_seq_id: 1,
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

    /// Shrinks scratch I/O buffers without flushing the worker or locking `local_cache`.
    /// Used by `Scrollback::clear()` after the worker has already been fenced.
    pub(super) fn shrink_io_buffers_no_flush(&mut self) {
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

    pub fn trim_memory(&mut self) {
        self.flush_worker();
        if let Ok(mut cache) = self.local_cache.lock() {
            cache.clear();
        }
        self.shrink_io_buffers_no_flush();
    }

    pub(super) fn ensure_writer_registered(&mut self) -> bool {
        if self.writer_registered {
            return true;
        }
        let pool = match self.writer_pool.clone() {
            Some(p) => p,
            None if self.use_global_pool => match get_global_scrollback_writer_pool() {
                Some(p) => {
                    self.writer_pool = Some(Arc::clone(&p));
                    p
                }
                None => return false,
            },
            None => return false,
        };
        let cloned_file = match self.file.try_borrow().ok().and_then(|f| f.try_clone().ok()) {
            Some(f) => f,
            None => return false,
        };
        let (result_tx, result_rx) = mpsc::channel::<WorkerResult>();
        pool.register_storage(
            self.id,
            cloned_file,
            Arc::clone(&self.shared_generation),
            result_tx,
        );
        self.result_rx = Some(result_rx);
        self.writer_registered = true;
        true
    }

    fn enter_bounded_fallback(&mut self, reason: String) {
        self.state = PersistenceState::Disabled;
        self.last_error = Some(reason);
        self.generation = self.generation.wrapping_add(1);
        self.shared_generation
            .store(self.generation, Ordering::Release);
        if self.writer_registered
            && let Some(ref pool) = self.writer_pool
        {
            let _ = pool.cancel_storage(self.id);
        }
        self.cap_pending_and_in_flight_for_fallback();
    }

    fn apply_worker_result(&mut self, res: WorkerResult) {
        let WorkerResult::ChunkWritten {
            seq_id,
            generation,
            outcome,
            failed_attempts,
        } = res;

        if generation != self.generation {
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

                // Retain the failed chunk up to MAX_PENDING_CHUNK_ROWS so recent rows stay readable.
                self.in_flight_chunks.push_front(inf);
                self.in_flight_lines = self.in_flight_lines.saturating_add(inf_lines);

                if self.consecutive_failures >= MAX_CONSECUTIVE_FLUSH_FAILURES {
                    warn!(
                        "Infinite scrollback disk persistence disabled after {} consecutive failures: {}. \
                         Operating in bounded in-memory fallback mode.",
                        self.consecutive_failures, err
                    );
                    self.enter_bounded_fallback(err.to_string());
                } else {
                    self.cap_pending_and_in_flight_for_fallback();
                }
            }
        }
    }

    pub fn drain_completions(&mut self) {
        loop {
            let next_res = match self.result_rx.as_ref() {
                Some(rx) => rx.try_recv().ok(),
                None => break,
            };
            let Some(res) = next_res else {
                break;
            };
            self.apply_worker_result(res);
        }
    }

    /// Enqueues the accumulated `pending_chunk` onto the shared bounded writer pool
    /// without blocking the UI thread. If the pool is unavailable or saturated, shifts
    /// cleanly into bounded in-memory fallback without performing synchronous disk I/O.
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

        if !self.ensure_writer_registered() {
            let reason =
                "Scrollback writer pool unavailable; using bounded in-memory fallback".to_string();
            warn!("{}", reason);
            self.enter_bounded_fallback(reason.clone());
            return Err(ScrollbackError::CorruptedMetadata(reason));
        }

        if self.in_flight_chunks.len() >= SCROLLBACK_WORKER_QUEUE_CAPACITY {
            let reason =
                "Scrollback per-pane queue full; using bounded in-memory fallback".to_string();
            warn!("{}", reason);
            let replacement = self.recycled_chunk.take().unwrap_or_else(Chunk::empty);
            let full_chunk = std::mem::replace(&mut self.pending_chunk, replacement);
            let line_count = full_chunk.len() as u64;
            let seq_id = self.next_seq_id;
            self.next_seq_id = self.next_seq_id.wrapping_add(1);
            self.in_flight_chunks.push_back(InFlightChunk {
                seq_id,
                chunk: Arc::new(full_chunk),
            });
            self.in_flight_lines = self.in_flight_lines.saturating_add(line_count);
            self.enter_bounded_fallback(reason.clone());
            return Err(ScrollbackError::CorruptedMetadata(reason));
        }

        let replacement = self.recycled_chunk.take().unwrap_or_else(Chunk::empty);
        let full_chunk = std::mem::replace(&mut self.pending_chunk, replacement);
        let line_count = full_chunk.len() as u64;
        let chunk_arc = Arc::new(full_chunk);

        let seq_id = self.next_seq_id;
        self.next_seq_id = self.next_seq_id.wrapping_add(1);
        let generation = self.generation;

        let enqueue_res = self
            .writer_pool
            .as_ref()
            .expect("writer pool initialized")
            .try_enqueue_chunk(self.id, seq_id, generation, Arc::clone(&chunk_arc));

        match enqueue_res {
            Ok(()) => {
                self.in_flight_chunks.push_back(InFlightChunk {
                    seq_id,
                    chunk: chunk_arc,
                });
                self.in_flight_lines = self.in_flight_lines.saturating_add(line_count);
                Ok(())
            }
            Err(PoolEnqueueError::Full(returned)) => {
                let reason =
                    "Scrollback writer pool queue full; using bounded in-memory fallback"
                        .to_string();
                warn!("{}", reason);
                self.in_flight_chunks.push_back(InFlightChunk {
                    seq_id,
                    chunk: returned,
                });
                self.in_flight_lines = self.in_flight_lines.saturating_add(line_count);
                self.enter_bounded_fallback(reason.clone());
                Err(ScrollbackError::CorruptedMetadata(reason))
            }
            Err(PoolEnqueueError::Unavailable) => {
                let reason =
                    "Scrollback writer pool unavailable; using bounded in-memory fallback"
                        .to_string();
                self.in_flight_chunks.push_back(InFlightChunk {
                    seq_id,
                    chunk: chunk_arc,
                });
                self.in_flight_lines = self.in_flight_lines.saturating_add(line_count);
                self.enter_bounded_fallback(reason.clone());
                Err(ScrollbackError::CorruptedMetadata(reason))
            }
        }
    }

    /// Waits until all queued background chunk writes finish and applies their completions.
    pub fn flush_worker(&mut self) {
        self.drain_completions();
        if !self.writer_registered
            || self.state == PersistenceState::Disabled
            || self.in_flight_chunks.is_empty()
        {
            return;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let send_ok = self
            .writer_pool
            .as_ref()
            .is_some_and(|pool| pool.enqueue_fence(self.id, ack_tx));
        if send_ok {
            let _ = ack_rx.recv();
        }
        self.drain_completions();
    }

    pub(super) fn cancel_and_fence_worker(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.shared_generation
            .store(self.generation, Ordering::Release);
        if self.writer_registered
            && let Some(ref pool) = self.writer_pool
        {
            let busy = pool.cancel_storage(self.id);
            if busy {
                let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                if pool.enqueue_fence(self.id, ack_tx) {
                    let _ = ack_rx.recv();
                }
            }
        }
        self.drain_completions();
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

    fn next_tick(&self) -> u64 {
        self.tick_counter.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn find_disk_chunk_index(&self, index: usize) -> Option<usize> {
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

    pub(super) fn with_disk_chunk<R>(&self, chunk_idx: usize, f: impl FnOnce(&Chunk) -> R) -> Option<R> {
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

        // Release read buffer only if it grew past 2 MiB (normal 512-row chunks are ~655 KiB).
        if read_buf.capacity() > 2 * 1024 * 1024 {
            *read_buf = Vec::new();
        }
        drop(read_buf);

        let result = f(&chunk);
        let arc_chunk = Arc::new(chunk);

        // 4. Insert into global cache and local cache under the aggregate byte budget
        if let Ok(mut global_cache) = self.global_cache.lock() {
            global_cache.insert_for_storage(self.id, chunk_idx, arc_chunk, &self.local_cache);
        }

        Some(result)
    }

    pub(super) fn with_disk_row_slice<R>(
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

