mod cache;
mod storage;
mod types;
mod writer_pool;

pub use cache::{
    GLOBAL_SCROLLBACK_CACHE_MAX_BYTES, GLOBAL_SCROLLBACK_CACHE_MAX_CHUNKS, GlobalScrollbackCache,
    clear_global_scrollback_cache, get_global_scrollback_cache,
};
pub use storage::ScrollbackStorage;
pub use types::{
    CHUNK_CACHE_CAPACITY, Chunk, ChunkIndex, FALLBACK_IN_MEMORY_LIMIT,
    MAX_CONSECUTIVE_FLUSH_FAILURES, MAX_PENDING_CHUNK_ROWS, MAX_SERIALIZED_CHUNK_BYTES,
    PersistenceState, Row, RowMeta, SCROLLBACK_CHUNK_ROWS, ScrollbackError,
    trim_trailing_blank_cells,
};
pub use writer_pool::{
    SCROLLBACK_POOL_MAX_QUEUED_BYTES, SCROLLBACK_POOL_MAX_QUEUED_JOBS,
    SCROLLBACK_WORKER_QUEUE_CAPACITY, SCROLLBACK_WRITER_POOL_THREADS,
};

#[cfg(test)]
use writer_pool::ScrollbackWriterPool;

use crate::screen::cell::{Cell, Color};
use log::{info, warn};
use std::collections::VecDeque;
use std::io::{Seek, SeekFrom};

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
            && storage.writer_registered
            && !storage.in_flight_chunks.is_empty()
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

    /// Iterates scrollback rows from `start_idx` to `end_idx` inclusive in chunk batches,
    /// passing each row's `(abs_row, cells, wrapped)` and decompressing each disk chunk once.
    pub fn for_each_row_with_wrapped(
        &self,
        start_idx: usize,
        end_idx: usize,
        mut f: impl FnMut(usize, &[Cell], bool),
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
                                if let Some((cells, wrapped)) =
                                    chunk.get_row_view(abs_y - chunk_start)
                                {
                                    f(abs_y, cells, wrapped);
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
                            if let Some((cells, wrapped)) =
                                inf.chunk.get_row_view(abs_y - chunk_base)
                            {
                                f(abs_y, cells, wrapped);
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
                    if let Some((cells, wrapped)) =
                        storage.pending_chunk.get_row_view(abs_y - pending_base)
                    {
                        f(abs_y, cells, wrapped);
                    }
                }
                cur = end_row + 1;
            }

            let hot_base = pending_end;
            if cur <= clamped_end && cur >= hot_base && !self.hot_rows.is_empty() {
                let start_hot = cur - hot_base;
                let end_hot = (clamped_end - hot_base).min(self.hot_rows.len() - 1);
                for h in start_hot..=end_hot {
                    let row = &self.hot_rows[h];
                    f(hot_base + h, &row.cells, row.wrapped);
                }
            }
            return;
        }

        if !self.hot_rows.is_empty() {
            let end_hot = clamped_end.min(self.hot_rows.len() - 1);
            for h in start_idx..=end_hot {
                let row = &self.hot_rows[h];
                f(h, &row.cells, row.wrapped);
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
                storage.shrink_io_buffers_no_flush();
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
    use std::sync::{Arc, mpsc};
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

    #[test]
    fn test_shared_writer_pool_fixed_threads_across_many_storages() {
        let pool = ScrollbackWriterPool::new_with_limits(
            SCROLLBACK_WRITER_POOL_THREADS,
            SCROLLBACK_POOL_MAX_QUEUED_JOBS,
            SCROLLBACK_POOL_MAX_QUEUED_BYTES,
        )
        .expect("pool creation");

        let mut storages: Vec<ScrollbackStorage> = (0..20)
            .map(|_| {
                let mut s = ScrollbackStorage::new().expect("storage");
                s.writer_pool = Some(Arc::clone(&pool));
                s.use_global_pool = false;
                s
            })
            .collect();

        for (sid, s) in storages.iter_mut().enumerate() {
            for r in 0..SCROLLBACK_CHUNK_ROWS {
                s.pending_chunk
                    .push_row(&[make_test_cell((b'A' + (sid % 26) as u8) as char, r as u8)], false);
            }
            assert!(s.enqueue_pending_chunk().is_ok());
        }

        for (sid, s) in storages.iter_mut().enumerate() {
            s.flush_worker();
            assert_eq!(s.total_disk_lines, SCROLLBACK_CHUNK_ROWS as u64);
            let ch = s
                .read_disk_row(0, 0, |cells, _| cells[0].character)
                .expect("row written by shared pool");
            assert_eq!(ch, (b'A' + (sid % 26) as u8) as char);
        }

        drop(storages);
        pool.shutdown_and_join();
    }

    #[test]
    fn test_enqueue_pending_chunk_nonblocking_when_pool_full() {
        // Pool with max_jobs = 1 so enqueueing a second chunk hits Full immediately
        let pool = ScrollbackWriterPool::new_with_limits(1, 1, SCROLLBACK_POOL_MAX_QUEUED_BYTES)
            .expect("pool creation");

        // Block the single worker thread by locking the slot's file? Even simpler:
        // fill the pool queue via a fake unregistered/stalled job directly in PoolInner.
        let (blocker_tx, blocker_rx) = mpsc::channel::<()>();
        let mut storage = ScrollbackStorage::new().expect("storage");
        storage.writer_pool = Some(Arc::clone(&pool));
        storage.use_global_pool = false;
        assert!(storage.ensure_writer_registered());

        // Pre-fill the pool's queued_jobs counter to max_jobs so try_enqueue_chunk returns Full
        {
            let mut inner = pool.inner.lock().unwrap();
            inner.queued_jobs = inner.max_jobs;
        }

        for r in 0..SCROLLBACK_CHUNK_ROWS {
            storage
                .pending_chunk
                .push_row(&[make_test_cell('Q', (r % 255) as u8)], false);
        }
        let t0 = std::time::Instant::now();
        let res = storage.enqueue_pending_chunk();
        assert!(res.is_err());
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(100),
            "enqueue_pending_chunk must never block when pool is full"
        );
        assert_eq!(storage.state(), PersistenceState::Disabled);
        assert!(storage.last_error().is_some());
        assert!(
            (storage.in_flight_lines as usize) + storage.pending_chunk.len()
                <= MAX_PENDING_CHUNK_ROWS
        );

        let _ = blocker_tx.send(());
        drop(blocker_rx);
        drop(storage);
        pool.shutdown_and_join();
    }

    #[test]
    fn test_enqueue_pending_chunk_no_sync_write_when_pool_unavailable() {
        let mut storage = ScrollbackStorage::new().expect("storage");
        storage.writer_pool = None;
        storage.use_global_pool = false;

        for _ in 0..SCROLLBACK_CHUNK_ROWS {
            storage.pending_chunk.push_row(&[make_test_cell('Z', 1)], false);
        }
        let res = storage.enqueue_pending_chunk();
        assert!(res.is_err());
        assert_eq!(storage.state(), PersistenceState::Disabled);
        assert_eq!(storage.total_disk_lines, 0, "must not write synchronously");
        assert_eq!(storage.file().borrow().metadata().unwrap().len(), 0);
        assert!(
            (storage.in_flight_lines as usize) + storage.pending_chunk.len()
                <= MAX_PENDING_CHUNK_ROWS
        );
    }

    #[test]
    fn test_storage_drop_cancels_queued_pool_jobs_nonblocking() {
        let pool = ScrollbackWriterPool::new_with_limits(
            SCROLLBACK_WRITER_POOL_THREADS,
            SCROLLBACK_POOL_MAX_QUEUED_JOBS,
            SCROLLBACK_POOL_MAX_QUEUED_BYTES,
        )
        .expect("pool creation");

        let mut doomed = ScrollbackStorage::new().expect("doomed");
        doomed.writer_pool = Some(Arc::clone(&pool));
        doomed.use_global_pool = false;

        for _ in 0..8 {
            for r in 0..SCROLLBACK_CHUNK_ROWS {
                doomed
                    .pending_chunk
                    .push_row(&[make_test_cell('D', (r % 255) as u8)], false);
            }
            let _ = doomed.enqueue_pending_chunk();
        }
        drop(doomed);

        // Another storage sharing the same pool must keep working cleanly
        let mut healthy = ScrollbackStorage::new().expect("healthy");
        healthy.writer_pool = Some(Arc::clone(&pool));
        healthy.use_global_pool = false;
        for _ in 0..SCROLLBACK_CHUNK_ROWS {
            healthy.pending_chunk.push_row(&[make_test_cell('H', 7)], false);
        }
        assert!(healthy.enqueue_pending_chunk().is_ok());
        healthy.flush_worker();
        assert_eq!(healthy.total_disk_lines, SCROLLBACK_CHUNK_ROWS as u64);
        assert_eq!(pool.queued_jobs(), 0);

        drop(healthy);
        pool.shutdown_and_join();
    }
}
