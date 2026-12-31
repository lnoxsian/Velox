use super::types::{Chunk, MAX_CONSECUTIVE_FLUSH_FAILURES, MAX_SERIALIZED_CHUNK_BYTES, ScrollbackError};
use ahash::AHashMap;
use bincode;
use log::{error, warn};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

pub const SCROLLBACK_WORKER_QUEUE_CAPACITY: usize = 64;
pub const SCROLLBACK_WRITER_POOL_THREADS: usize = 2;
pub const SCROLLBACK_POOL_MAX_QUEUED_JOBS: usize = 256;
pub const SCROLLBACK_POOL_MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(super) struct WrittenChunkMeta {
    pub(super) file_offset: u64,
    pub(super) byte_len: u32,
    pub(super) line_count: u32,
}

pub(super) struct InFlightChunk {
    pub(super) seq_id: u64,
    pub(super) chunk: Arc<Chunk>,
}

enum PoolJob {
    WriteChunk {
        seq_id: u64,
        generation: u64,
        chunk: Arc<Chunk>,
        est_bytes: usize,
    },
    Fence(SyncSender<()>),
}

impl PoolJob {
    fn est_bytes(&self) -> usize {
        match self {
            PoolJob::WriteChunk { est_bytes, .. } => *est_bytes,
            PoolJob::Fence(_) => 0,
        }
    }

    fn counts_toward_limit(&self) -> bool {
        matches!(self, PoolJob::WriteChunk { .. })
    }
}

pub(super) enum PoolEnqueueError {
    Full(Arc<Chunk>),
    Unavailable,
}

pub(super) enum WorkerResult {
    ChunkWritten {
        seq_id: u64,
        generation: u64,
        outcome: Result<WrittenChunkMeta, ScrollbackError>,
        failed_attempts: usize,
    },
}

struct StorageSlot {
    file: Option<File>,
    shared_generation: Arc<AtomicU64>,
    result_tx: mpsc::Sender<WorkerResult>,
    jobs: VecDeque<PoolJob>,
    busy: bool,
    in_ready_queue: bool,
    removed: bool,
    consecutive_failures: usize,
    last_generation: u64,
}

pub(super) struct PoolInner {
    slots: AHashMap<u64, StorageSlot>,
    ready_storages: VecDeque<u64>,
    #[cfg(test)]
    pub(super) queued_jobs: usize,
    #[cfg(not(test))]
    queued_jobs: usize,
    queued_bytes: usize,
    #[cfg(test)]
    pub(super) max_jobs: usize,
    #[cfg(not(test))]
    max_jobs: usize,
    max_bytes: usize,
    shutdown: bool,
}

impl PoolInner {
    fn drain_slot_jobs(&mut self, storage_id: u64) -> Option<bool> {
        let slot = self.slots.get_mut(&storage_id)?;
        let mut removed_jobs = 0usize;
        let mut removed_bytes = 0usize;
        while let Some(job) = slot.jobs.pop_front() {
            if job.counts_toward_limit() {
                removed_jobs = removed_jobs.saturating_add(1);
                removed_bytes = removed_bytes.saturating_add(job.est_bytes());
            }
        }
        self.queued_jobs = self.queued_jobs.saturating_sub(removed_jobs);
        self.queued_bytes = self.queued_bytes.saturating_sub(removed_bytes);
        Some(slot.busy)
    }
}

pub(super) struct ScrollbackWriterPool {
    #[cfg(test)]
    pub(super) inner: Mutex<PoolInner>,
    #[cfg(not(test))]
    inner: Mutex<PoolInner>,
    cond: Condvar,
    worker_handles: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl ScrollbackWriterPool {
    pub(super) fn new_with_limits(
        thread_count: usize,
        max_jobs: usize,
        max_bytes: usize,
    ) -> Option<Arc<Self>> {
        if thread_count == 0 {
            return None;
        }
        let pool = Arc::new(Self {
            inner: Mutex::new(PoolInner {
                slots: AHashMap::new(),
                ready_storages: VecDeque::new(),
                queued_jobs: 0,
                queued_bytes: 0,
                max_jobs,
                max_bytes,
                shutdown: false,
            }),
            cond: Condvar::new(),
            worker_handles: Mutex::new(Vec::new()),
        });

        let mut handles = Vec::with_capacity(thread_count);
        for idx in 0..thread_count {
            let pool_clone = Arc::clone(&pool);
            match thread::Builder::new()
                .name(format!("velox-scrollback-{idx}"))
                .spawn(move || scrollback_pool_worker_loop(pool_clone))
            {
                Ok(handle) => handles.push(handle),
                Err(e) => {
                    warn!("Failed to spawn scrollback pool worker {idx}: {}", e);
                }
            }
        }

        if handles.is_empty() {
            return None;
        }

        *pool
            .worker_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = handles;
        Some(pool)
    }

    pub(super) fn register_storage(
        &self,
        storage_id: u64,
        file: File,
        shared_generation: Arc<AtomicU64>,
        result_tx: mpsc::Sender<WorkerResult>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.shutdown {
            return;
        }
        let last_generation = shared_generation.load(Ordering::Acquire);
        inner.slots.insert(
            storage_id,
            StorageSlot {
                file: Some(file),
                shared_generation,
                result_tx,
                jobs: VecDeque::new(),
                busy: false,
                in_ready_queue: false,
                removed: false,
                consecutive_failures: 0,
                last_generation,
            },
        );
    }

    pub(super) fn try_enqueue_chunk(
        &self,
        storage_id: u64,
        seq_id: u64,
        generation: u64,
        chunk: Arc<Chunk>,
    ) -> Result<(), PoolEnqueueError> {
        let est_bytes = chunk.heap_bytes();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.shutdown {
            return Err(PoolEnqueueError::Unavailable);
        }
        let Some(slot) = inner.slots.get(&storage_id) else {
            return Err(PoolEnqueueError::Unavailable);
        };
        if slot.removed {
            return Err(PoolEnqueueError::Unavailable);
        }
        if inner.queued_jobs >= inner.max_jobs
            || inner.queued_bytes.saturating_add(est_bytes) > inner.max_bytes
        {
            return Err(PoolEnqueueError::Full(chunk));
        }

        let need_schedule = {
            let slot = inner.slots.get_mut(&storage_id).unwrap();
            slot.jobs.push_back(PoolJob::WriteChunk {
                seq_id,
                generation,
                chunk,
                est_bytes,
            });
            if !slot.busy && !slot.in_ready_queue {
                slot.in_ready_queue = true;
                true
            } else {
                false
            }
        };
        inner.queued_jobs = inner.queued_jobs.saturating_add(1);
        inner.queued_bytes = inner.queued_bytes.saturating_add(est_bytes);

        if need_schedule {
            inner.ready_storages.push_back(storage_id);
            drop(inner);
            self.cond.notify_one();
        }
        Ok(())
    }

    pub(super) fn enqueue_fence(&self, storage_id: u64, ack_tx: SyncSender<()>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.shutdown {
            return false;
        }
        let need_schedule = match inner.slots.get_mut(&storage_id) {
            Some(slot) if !slot.removed => {
                slot.jobs.push_back(PoolJob::Fence(ack_tx));
                if !slot.busy && !slot.in_ready_queue {
                    slot.in_ready_queue = true;
                    true
                } else {
                    false
                }
            }
            _ => return false,
        };
        if need_schedule {
            inner.ready_storages.push_back(storage_id);
            drop(inner);
            self.cond.notify_one();
        }
        true
    }

    /// Cancels all queued jobs for `storage_id`. Returns `true` if a worker is currently
    /// executing a write for `storage_id`.
    pub(super) fn cancel_storage(&self, storage_id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.drain_slot_jobs(storage_id).unwrap_or(false)
    }

    /// Unregisters `storage_id` non-blockingly. Any queued jobs are dropped immediately;
    /// if a worker is actively running a job for this storage, the slot is cleaned up
    /// when that job finishes.
    pub(super) fn unregister_storage(&self, storage_id: u64) {
        let mut dropped_file = None;
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(busy) = inner.drain_slot_jobs(storage_id) {
                if busy {
                    if let Some(slot) = inner.slots.get_mut(&storage_id) {
                        slot.removed = true;
                    }
                } else if let Some(mut slot) = inner.slots.remove(&storage_id) {
                    dropped_file = slot.file.take();
                }
            }
        }
        drop(dropped_file);
    }

    #[cfg(test)]
    pub(super) fn queued_jobs(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .queued_jobs
    }

    #[cfg(test)]
    pub(super) fn shutdown_and_join(&self) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.shutdown = true;
            inner.ready_storages.clear();
            inner.queued_jobs = 0;
            inner.queued_bytes = 0;
            for slot in inner.slots.values_mut() {
                slot.jobs.clear();
            }
        }
        self.cond.notify_all();
        let handles = std::mem::take(
            &mut *self
                .worker_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for handle in handles {
            let _ = handle.join();
        }
    }
}

static GLOBAL_SCROLLBACK_WRITER_POOL: OnceLock<Option<Arc<ScrollbackWriterPool>>> = OnceLock::new();

pub(super) fn get_global_scrollback_writer_pool() -> Option<Arc<ScrollbackWriterPool>> {
    GLOBAL_SCROLLBACK_WRITER_POOL
        .get_or_init(|| {
            ScrollbackWriterPool::new_with_limits(
                SCROLLBACK_WRITER_POOL_THREADS,
                SCROLLBACK_POOL_MAX_QUEUED_JOBS,
                SCROLLBACK_POOL_MAX_QUEUED_BYTES,
            )
        })
        .clone()
}

struct ActiveJobGuard<'a> {
    pool: &'a ScrollbackWriterPool,
    storage_id: u64,
    file: Option<File>,
    consecutive_failures: usize,
    last_generation: u64,
}

impl Drop for ActiveJobGuard<'_> {
    fn drop(&mut self) {
        let mut dropped_file = None;
        let mut notify = false;
        {
            let mut inner = self.pool.inner.lock().unwrap_or_else(|p| p.into_inner());
            let shutdown = inner.shutdown;
            let should_remove = if let Some(slot) = inner.slots.get_mut(&self.storage_id) {
                slot.file = self.file.take();
                slot.busy = false;
                slot.consecutive_failures = self.consecutive_failures;
                slot.last_generation = self.last_generation;
                if slot.removed {
                    true
                } else {
                    if !slot.jobs.is_empty() && !slot.in_ready_queue && !shutdown {
                        slot.in_ready_queue = true;
                        inner.ready_storages.push_back(self.storage_id);
                        notify = true;
                    }
                    false
                }
            } else {
                false
            };
            if should_remove && let Some(mut slot) = inner.slots.remove(&self.storage_id) {
                dropped_file = slot.file.take();
            }
        }
        drop(dropped_file);
        if notify {
            self.pool.cond.notify_one();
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

    if serialize_buf.capacity() > 2 * 1024 * 1024 {
        *serialize_buf = Vec::new();
    }

    Ok(WrittenChunkMeta {
        file_offset: offset,
        byte_len,
        line_count,
    })
}

fn scrollback_pool_worker_loop(pool: Arc<ScrollbackWriterPool>) {
    let mut serialize_buf = Vec::new();

    loop {
        let next_work = {
            let mut inner = pool.inner.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if inner.shutdown {
                    return;
                }
                let Some(storage_id) = inner.ready_storages.pop_front() else {
                    inner = pool.cond.wait(inner).unwrap_or_else(|p| p.into_inner());
                    continue;
                };
                let (job, file, shared_gen, result_tx, consecutive_failures, last_generation) = {
                    let Some(slot) = inner.slots.get_mut(&storage_id) else {
                        continue;
                    };
                    slot.in_ready_queue = false;
                    if slot.removed || slot.busy {
                        continue;
                    }
                    let Some(job) = slot.jobs.pop_front() else {
                        continue;
                    };
                    let Some(file) = slot.file.take() else {
                        continue;
                    };
                    slot.busy = true;
                    (
                        job,
                        file,
                        Arc::clone(&slot.shared_generation),
                        slot.result_tx.clone(),
                        slot.consecutive_failures,
                        slot.last_generation,
                    )
                };
                if job.counts_toward_limit() {
                    inner.queued_jobs = inner.queued_jobs.saturating_sub(1);
                    inner.queued_bytes = inner.queued_bytes.saturating_sub(job.est_bytes());
                }
                break (
                    storage_id,
                    job,
                    file,
                    shared_gen,
                    result_tx,
                    consecutive_failures,
                    last_generation,
                );
            }
        };

        let (
            storage_id,
            job,
            file,
            shared_generation,
            result_tx,
            consecutive_failures,
            last_generation,
        ) = next_work;

        let mut guard = ActiveJobGuard {
            pool: &pool,
            storage_id,
            file: Some(file),
            consecutive_failures,
            last_generation,
        };

        match job {
            PoolJob::Fence(ack_tx) => {
                let _ = ack_tx.send(());
            }
            PoolJob::WriteChunk {
                seq_id,
                generation,
                chunk,
                ..
            } => {
                if generation != guard.last_generation {
                    guard.consecutive_failures = 0;
                    guard.last_generation = generation;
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
                    let file_ref = guard.file.as_mut().expect("active job holds file");
                    match serialize_and_write_chunk(&chunk, &mut serialize_buf, file_ref) {
                        Ok(meta) => {
                            guard.consecutive_failures = 0;
                            break Ok(meta);
                        }
                        Err(err) => {
                            failed_attempts += 1;
                            guard.consecutive_failures =
                                guard.consecutive_failures.saturating_add(1);
                            let retryable_io = matches!(
                                err,
                                ScrollbackError::Seek { .. } | ScrollbackError::Write { .. }
                            );
                            if retryable_io
                                && guard.consecutive_failures < MAX_CONSECUTIVE_FLUSH_FAILURES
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

                let _ = result_tx.send(WorkerResult::ChunkWritten {
                    seq_id,
                    generation,
                    outcome,
                    failed_attempts,
                });
            }
        }
    }
}

