use std::collections::VecDeque;

pub const MAX_COMMAND_BLOCKS_FLOOR: usize = 1000;
pub const MAX_COMMAND_BLOCKS_CAP: usize = 10_000;
const REBASE_THRESHOLD: usize = 1_000_000;

/// Logical position within `0..scrollback.len() + grid.height`.
/// `col` may sit in `0..=grid.width` so exclusive `OSC 133;D` ends
/// after a full row remain distinct from the last character cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridAnchor {
    pub abs_row: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandBlockState {
    Prompt,
    Input,
    Output,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorSlot {
    PromptStart,
    InputStart,
    OutputStart,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorRef {
    pub block_idx: usize,
    pub slot: AnchorSlot,
    pub anchor: GridAnchor,
}

/// Durable record of a single shell command lifecycle from OSC 133 A/B/C/D.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandBlock {
    pub id: u64,
    pub prompt_start: Option<GridAnchor>,
    pub input_start: Option<GridAnchor>,
    pub output_start: Option<GridAnchor>,
    /// Exclusive end position recorded at `OSC 133;D`.
    pub end: Option<GridAnchor>,
    pub exit_code: Option<i32>,
    pub state: CommandBlockState,
}

impl CommandBlock {
    #[inline]
    pub fn has_any_anchor(&self) -> bool {
        self.prompt_start.is_some()
            || self.input_start.is_some()
            || self.output_start.is_some()
            || self.end.is_some()
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.state != CommandBlockState::Completed
    }

    #[inline]
    fn row_bounds(&self) -> Option<(usize, usize)> {
        let mut bounds: Option<(usize, usize)> = None;
        for a in [
            self.prompt_start,
            self.input_start,
            self.output_start,
            self.end,
        ]
        .into_iter()
        .flatten()
        {
            bounds = Some(match bounds {
                Some((mn, mx)) => (mn.min(a.abs_row), mx.max(a.abs_row)),
                None => (a.abs_row, a.abs_row),
            });
        }
        bounds
    }

    #[inline]
    fn get_slot_mut(&mut self, slot: AnchorSlot) -> &mut Option<GridAnchor> {
        match slot {
            AnchorSlot::PromptStart => &mut self.prompt_start,
            AnchorSlot::InputStart => &mut self.input_start,
            AnchorSlot::OutputStart => &mut self.output_start,
            AnchorSlot::End => &mut self.end,
        }
    }

    #[inline]
    fn resolve(&self, base_row: usize) -> Self {
        let sub = |opt: Option<GridAnchor>| {
            opt.and_then(|a| {
                a.abs_row
                    .checked_sub(base_row)
                    .map(|abs_row| GridAnchor {
                        abs_row,
                        col: a.col,
                    })
            })
        };
        Self {
            id: self.id,
            prompt_start: sub(self.prompt_start),
            input_start: sub(self.input_start),
            output_start: sub(self.output_start),
            end: sub(self.end),
            exit_code: self.exit_code,
            state: self.state,
        }
    }
}

/// Compact 16-byte sorted index entry for O(log P) prev/next prompt navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PromptEntry {
    raw_row: usize,
    id: u64,
}

/// Bounded, pane-local store of OSC 133 command blocks.
///
/// Performance invariants:
/// - All OSC 133 recording methods (`A`/`B`/`C`/`D`) are O(1) amortized with no full scans.
/// - Internal anchor rows are offset by `base_row` so `shift_up` is O(1) whenever
///   no anchor crosses the eviction boundary (matching `HyperlinkStore`).
/// - `prompt_index` is kept sorted by `(raw_row, id)` for O(log P) navigation via
///   `partition_point`; `blocks` is monotonic by `id` for O(log N) `block_by_id`.
#[derive(Debug, Clone)]
pub struct CommandBlockStore {
    blocks: VecDeque<CommandBlock>,
    prompt_index: VecDeque<PromptEntry>,
    base_row: usize,
    /// Sound lower bound on all stored anchor `raw_row`s (`<=` actual minimum).
    min_raw_row: Option<usize>,
    /// Sound upper bound on all stored anchor `raw_row`s (`>=` actual maximum).
    max_raw_row: Option<usize>,
    /// Sound upper bound on anchor `raw_row`s belonging to blocks that are NOT open
    /// `Prompt`/`Input` blocks (`output_start.is_some()` or `Completed`). Powers O(1)
    /// early-out for `CSI 0J` during interactive shell editing and Tab completion.
    non_prompt_max_raw_row: Option<usize>,
    next_id: u64,
    max_blocks: usize,
}

impl CommandBlockStore {
    pub fn new(scrollback_limit: usize) -> Self {
        let max_blocks = scrollback_limit
            .max(MAX_COMMAND_BLOCKS_FLOOR)
            .min(MAX_COMMAND_BLOCKS_CAP);
        Self {
            blocks: VecDeque::new(),
            prompt_index: VecDeque::new(),
            base_row: 0,
            min_raw_row: None,
            max_raw_row: None,
            non_prompt_max_raw_row: None,
            next_id: 1,
            max_blocks,
        }
    }

    pub fn new_dormant() -> Self {
        Self {
            blocks: VecDeque::new(),
            prompt_index: VecDeque::new(),
            base_row: 0,
            min_raw_row: None,
            max_raw_row: None,
            non_prompt_max_raw_row: None,
            next_id: 1,
            max_blocks: 0,
        }
    }

    #[inline]
    pub fn set_max_blocks(&mut self, max_blocks: usize) {
        self.max_blocks = max_blocks;
        self.enforce_capacity();
    }

    #[inline]
    pub fn max_blocks(&self) -> usize {
        self.max_blocks
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.prompt_index.clear();
        self.base_row = 0;
        self.min_raw_row = None;
        self.max_raw_row = None;
        self.non_prompt_max_raw_row = None;
    }

    #[inline]
    fn raw_anchor(&mut self, anchor: GridAnchor) -> GridAnchor {
        if self.base_row.checked_add(anchor.abs_row).is_none() {
            self.rebase();
        }
        let raw_row = self.base_row + anchor.abs_row;
        self.min_raw_row = Some(match self.min_raw_row {
            Some(m) => m.min(raw_row),
            None => raw_row,
        });
        self.max_raw_row = Some(match self.max_raw_row {
            Some(m) => m.max(raw_row),
            None => raw_row,
        });
        GridAnchor {
            abs_row: raw_row,
            col: anchor.col,
        }
    }

    #[inline]
    fn insert_prompt_entry(&mut self, entry: PromptEntry) {
        if self
            .prompt_index
            .back()
            .is_none_or(|b| (b.raw_row, b.id) <= (entry.raw_row, entry.id))
        {
            self.prompt_index.push_back(entry);
        } else {
            let idx = self
                .prompt_index
                .partition_point(|e| (e.raw_row, e.id) < (entry.raw_row, entry.id));
            self.prompt_index.insert(idx, entry);
        }
    }

    #[inline]
    fn remove_prompt_entry_front_or_scan(&mut self, id: u64) {
        if self.prompt_index.front().is_some_and(|e| e.id == id) {
            self.prompt_index.pop_front();
        } else {
            self.prompt_index.retain(|e| e.id != id);
        }
    }

    #[inline]
    fn remove_prompt_entry_back_or_scan(&mut self, id: u64) {
        if self.prompt_index.back().is_some_and(|e| e.id == id) {
            self.prompt_index.pop_back();
        } else {
            self.prompt_index.retain(|e| e.id != id);
        }
    }

    fn rebuild_prompt_index(&mut self) {
        self.prompt_index.clear();
        let mut sorted = true;
        let mut prev_key: Option<(usize, u64)> = None;
        for b in &self.blocks {
            if let Some(p) = b.prompt_start {
                let key = (p.abs_row, b.id);
                if prev_key.is_some_and(|pk| key < pk) {
                    sorted = false;
                }
                prev_key = Some(key);
                self.prompt_index.push_back(PromptEntry {
                    raw_row: p.abs_row,
                    id: b.id,
                });
            }
        }
        if !sorted {
            self.prompt_index
                .make_contiguous()
                .sort_unstable_by_key(|e| (e.raw_row, e.id));
        }
    }

    fn recompute_bounds(&mut self) {
        let mut min: Option<usize> = None;
        let mut max: Option<usize> = None;
        let mut non_prompt_max: Option<usize> = None;
        for b in &self.blocks {
            if let Some((bmin, bmax)) = b.row_bounds() {
                min = Some(match min {
                    Some(m) => m.min(bmin),
                    None => bmin,
                });
                max = Some(match max {
                    Some(m) => m.max(bmax),
                    None => bmax,
                });
                let is_open_prompt = matches!(
                    b.state,
                    CommandBlockState::Prompt | CommandBlockState::Input
                ) && b.output_start.is_none();
                if !is_open_prompt {
                    non_prompt_max = Some(match non_prompt_max {
                        Some(m) => m.max(bmax),
                        None => bmax,
                    });
                }
            }
        }
        self.min_raw_row = min;
        self.max_raw_row = max;
        self.non_prompt_max_raw_row = non_prompt_max;
        if self.blocks.is_empty() {
            self.base_row = 0;
        }
    }

    #[inline]
    fn prune_emptied_and_refresh(&mut self) {
        self.blocks.retain(|b| b.is_open() || b.has_any_anchor());
        self.recompute_bounds();
    }

    #[inline]
    fn enforce_capacity(&mut self) {
        while self.blocks.len() > self.max_blocks {
            if let Some(old) = self.blocks.pop_front()
                && old.prompt_start.is_some()
            {
                self.remove_prompt_entry_front_or_scan(old.id);
            }
        }
        // `min_raw_row` and `max_raw_row` remain sound lower/upper bounds after `pop_front`
        // (removing a block can only tighten `[min, max]`). Avoid scanning all blocks here;
        // exact bounds are refreshed lazily when `shift_up` or an invalidation actually triggers.
        if self.blocks.is_empty() {
            self.min_raw_row = None;
            self.max_raw_row = None;
            self.non_prompt_max_raw_row = None;
            self.base_row = 0;
        }
    }

    #[inline]
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    pub fn rebase(&mut self) {
        if self.base_row == 0 {
            return;
        }
        let base = self.base_row;
        self.base_row = 0;
        let sub = |opt: &mut Option<GridAnchor>| {
            *opt = opt.and_then(|a| {
                a.abs_row.checked_sub(base).map(|abs_row| GridAnchor {
                    abs_row,
                    col: a.col,
                })
            });
        };
        for b in &mut self.blocks {
            sub(&mut b.prompt_start);
            sub(&mut b.input_start);
            sub(&mut b.output_start);
            sub(&mut b.end);
        }
        self.prune_emptied_and_refresh();
        self.rebuild_prompt_index();
    }

    /// Shifts all stored anchors up by `evicted` rows on scrollback eviction.
    /// Runs in O(1) whenever `base_row + evicted <= min_raw_row`.
    /// Open blocks stay alive until closed so a later `OSC 133;D` never corrupts a neighbor.
    pub fn shift_up(&mut self, evicted: usize) {
        if evicted == 0 {
            return;
        }
        if self.blocks.is_empty() {
            self.base_row = 0;
            self.min_raw_row = None;
            self.max_raw_row = None;
            self.non_prompt_max_raw_row = None;
            return;
        }
        if self.base_row.checked_add(evicted).is_none() {
            self.rebase();
        }
        self.base_row += evicted;

        if self.min_raw_row.is_some_and(|m| m < self.base_row) {
            let cutoff = self.base_row;
            let clear_old = |opt: &mut Option<GridAnchor>| {
                if opt.is_some_and(|a| a.abs_row < cutoff) {
                    *opt = None;
                }
            };
            for b in &mut self.blocks {
                clear_old(&mut b.prompt_start);
                clear_old(&mut b.input_start);
                clear_old(&mut b.output_start);
                clear_old(&mut b.end);
            }
            while self
                .prompt_index
                .front()
                .is_some_and(|e| e.raw_row < cutoff)
            {
                self.prompt_index.pop_front();
            }
            self.prune_emptied_and_refresh();
        }

        if self.base_row >= REBASE_THRESHOLD {
            self.rebase();
        }
    }

    /// Records `OSC 133;A` (prompt start) in O(1) amortized time.
    /// When `resize_redraw` is true (active prompt cleared/rewound during a resize burst),
    /// updates the open prompt block in place instead of appending a duplicate record.
    #[inline]
    pub fn record_prompt_start(&mut self, anchor: GridAnchor, resize_redraw: bool) {
        if self.max_blocks == 0 {
            return;
        }
        let raw = self.raw_anchor(anchor);
        if resize_redraw
            && let Some(last) = self.blocks.back_mut()
            && last.is_open()
            && last.output_start.is_none()
        {
            let last_id = last.id;
            let had_prompt = last.prompt_start.is_some();
            last.prompt_start = Some(raw);
            last.input_start = None;
            last.state = CommandBlockState::Prompt;
            if had_prompt {
                self.remove_prompt_entry_back_or_scan(last_id);
            }
            self.insert_prompt_entry(PromptEntry {
                raw_row: raw.abs_row,
                id: last_id,
            });
            return;
        }

        if let Some(last) = self.blocks.back()
            && last.state == CommandBlockState::Prompt
            && last.input_start.is_none()
            && last.output_start.is_none()
            && last.prompt_start == Some(raw)
        {
            return;
        }

        let id = self.alloc_id();
        self.blocks.push_back(CommandBlock {
            id,
            prompt_start: Some(raw),
            input_start: None,
            output_start: None,
            end: None,
            exit_code: None,
            state: CommandBlockState::Prompt,
        });
        self.insert_prompt_entry(PromptEntry {
            raw_row: raw.abs_row,
            id,
        });
        self.enforce_capacity();
    }

    /// Records `OSC 133;B` (command input start) in O(1) time.
    #[inline]
    pub fn record_input_start(&mut self, anchor: GridAnchor) {
        if self.max_blocks == 0 {
            return;
        }
        let raw = self.raw_anchor(anchor);
        match self.blocks.back_mut() {
            Some(last) if last.is_open() && last.output_start.is_none() => {
                last.input_start = Some(raw);
                last.state = CommandBlockState::Input;
            }
            Some(last) if last.is_open() && last.output_start.is_some() => {
                // Out-of-order B while command output is active: ignore to avoid corruption.
            }
            _ => {
                let id = self.alloc_id();
                self.blocks.push_back(CommandBlock {
                    id,
                    prompt_start: None,
                    input_start: Some(raw),
                    output_start: None,
                    end: None,
                    exit_code: None,
                    state: CommandBlockState::Input,
                });
                self.enforce_capacity();
            }
        }
    }

    /// Records `OSC 133;C` (command output start) in O(1) time.
    #[inline]
    pub fn record_output_start(&mut self, anchor: GridAnchor) {
        if self.max_blocks == 0 {
            return;
        }
        let raw = self.raw_anchor(anchor);
        let mut new_non_prompt_max = raw.abs_row;
        match self.blocks.back_mut() {
            Some(last) if last.is_open() && last.output_start.is_none() => {
                if let Some((_, bmax)) = last.row_bounds() {
                    new_non_prompt_max = new_non_prompt_max.max(bmax);
                }
                last.output_start = Some(raw);
                last.state = CommandBlockState::Output;
            }
            Some(last) if last.is_open() && last.output_start.is_some() => {
                // Duplicate C before D: preserve the original output start.
                return;
            }
            _ => {
                let id = self.alloc_id();
                self.blocks.push_back(CommandBlock {
                    id,
                    prompt_start: None,
                    input_start: None,
                    output_start: Some(raw),
                    end: None,
                    exit_code: None,
                    state: CommandBlockState::Output,
                });
                self.enforce_capacity();
            }
        }
        self.non_prompt_max_raw_row = Some(match self.non_prompt_max_raw_row {
            Some(m) => m.max(new_non_prompt_max),
            None => new_non_prompt_max,
        });
    }

    /// Records `OSC 133;D[;exit_code]` (command finished) in O(1) time.
    /// Stray or duplicate `D` markers with no open block are ignored.
    #[inline]
    pub fn record_command_end(&mut self, anchor: GridAnchor, exit_code: Option<i32>) {
        if self.max_blocks == 0 || !self.blocks.back().is_some_and(|b| b.is_open()) {
            return;
        }
        let raw = self.raw_anchor(anchor);
        let mut new_non_prompt_max = raw.abs_row;
        if let Some(last) = self.blocks.back_mut()
            && last.is_open()
        {
            if let Some((_, bmax)) = last.row_bounds() {
                new_non_prompt_max = new_non_prompt_max.max(bmax);
            }
            last.end = Some(raw);
            last.exit_code = exit_code;
            last.state = CommandBlockState::Completed;
            self.non_prompt_max_raw_row = Some(match self.non_prompt_max_raw_row {
                Some(m) => m.max(new_non_prompt_max),
                None => new_non_prompt_max,
            });
        }
    }

    /// Invalidates anchors at or after `cutoff` (for `CSI 0J` erase to end of display).
    /// Runs in O(1) whenever `non_prompt_max_raw_row < base_row + cutoff.abs_row` (no rebase or scan).
    /// Open `Prompt`/`Input` blocks (`output_start.is_none()`) are preserved because shells
    /// (fish/zsh/bash) emit `CSI 0J` to repaint the active command line during editing and
    /// Tab completion without re-emitting `OSC 133;A`.
    /// Exclusive `end` anchors are invalidated only when strictly after `cutoff`.
    pub fn invalidate_after(&mut self, cutoff: GridAnchor) {
        if self.blocks.is_empty() {
            return;
        }
        let Some(raw_row) = self.base_row.checked_add(cutoff.abs_row) else {
            return;
        };
        if self.non_prompt_max_raw_row.is_none_or(|m| m < raw_row) {
            return;
        }
        let raw_cutoff = GridAnchor {
            abs_row: raw_row,
            col: cutoff.col,
        };
        let mut changed = false;
        let check_inclusive = |opt: &mut Option<GridAnchor>, changed: &mut bool| {
            if opt.is_some_and(|a| a >= raw_cutoff) {
                *opt = None;
                *changed = true;
            }
        };
        for b in &mut self.blocks {
            if matches!(b.state, CommandBlockState::Prompt | CommandBlockState::Input)
                && b.output_start.is_none()
            {
                continue;
            }
            check_inclusive(&mut b.prompt_start, &mut changed);
            check_inclusive(&mut b.input_start, &mut changed);
            check_inclusive(&mut b.output_start, &mut changed);
            if b.end.is_some_and(|a| a > raw_cutoff) {
                b.end = None;
                changed = true;
            }
        }
        if changed {
            self.prune_emptied_and_refresh();
            self.rebuild_prompt_index();
        }
    }

    /// Invalidates active-screen anchors at or before `cutoff` (for `CSI 1J` erase
    /// from start of display to cursor). Runs in O(1) whenever no anchor reaches
    /// `history_len` (no rebase or scan). Scrollback rows `< history_len` are preserved.
    pub fn invalidate_screen_before(&mut self, history_len: usize, cutoff: GridAnchor) {
        if self.blocks.is_empty() {
            return;
        }
        let Some(raw_history) = self.base_row.checked_add(history_len) else {
            return;
        };
        if self.max_raw_row.is_none_or(|m| m < raw_history) {
            return;
        }
        let raw_cutoff = GridAnchor {
            abs_row: self.base_row.saturating_add(cutoff.abs_row),
            col: cutoff.col,
        };
        let mut changed = false;
        let check_inclusive = |opt: &mut Option<GridAnchor>, changed: &mut bool| {
            if opt.is_some_and(|a| a.abs_row >= raw_history && a <= raw_cutoff) {
                *opt = None;
                *changed = true;
            }
        };
        for b in &mut self.blocks {
            check_inclusive(&mut b.prompt_start, &mut changed);
            check_inclusive(&mut b.input_start, &mut changed);
            check_inclusive(&mut b.output_start, &mut changed);
            if b.end.is_some_and(|a| {
                (a.abs_row > raw_history || (a.abs_row == raw_history && a.col > 0))
                    && a <= raw_cutoff
            }) {
                b.end = None;
                changed = true;
            }
        }
        if changed {
            self.prune_emptied_and_refresh();
            self.rebuild_prompt_index();
        }
    }

    /// Snapshots only anchors inside the reflow window (`abs_row >= start_idx`), skipping
    /// the frozen cold-history prefix entirely in O(1) when `max_raw_row < base_row + start_idx`.
    /// Returned anchors carry logical `abs_row` coordinates (`raw_row - base_row`).
    pub fn snapshot_window_anchors_for_reflow(&mut self, start_idx: usize) -> Vec<AnchorRef> {
        if self.blocks.is_empty() {
            return Vec::new();
        }
        if let Some(raw_start) = self.base_row.checked_add(start_idx)
            && self.max_raw_row.is_none_or(|m| m < raw_start)
        {
            return Vec::new();
        }
        let raw_start = self.base_row.saturating_add(start_idx);
        let base = self.base_row;
        let mut refs = Vec::new();
        let push_if_in_window = |refs: &mut Vec<AnchorRef>,
                                 block_idx: usize,
                                 slot: AnchorSlot,
                                 opt: Option<GridAnchor>| {
            if let Some(a) = opt
                && a.abs_row >= raw_start
                && let Some(abs_row) = a.abs_row.checked_sub(base)
            {
                refs.push(AnchorRef {
                    block_idx,
                    slot,
                    anchor: GridAnchor {
                        abs_row,
                        col: a.col,
                    },
                });
            }
        };
        for (block_idx, b) in self.blocks.iter().enumerate() {
            push_if_in_window(&mut refs, block_idx, AnchorSlot::PromptStart, b.prompt_start);
            push_if_in_window(&mut refs, block_idx, AnchorSlot::InputStart, b.input_start);
            push_if_in_window(&mut refs, block_idx, AnchorSlot::OutputStart, b.output_start);
            push_if_in_window(&mut refs, block_idx, AnchorSlot::End, b.end);
        }
        refs
    }

    /// Commits remapped window anchors back into the store after reflow.
    pub fn apply_reflowed_window_anchors(
        &mut self,
        refs: &[AnchorRef],
        mapped: &[Option<GridAnchor>],
        evicted: usize,
    ) {
        debug_assert_eq!(refs.len(), mapped.len());
        if self.base_row != 0 {
            // Rebase cold-prefix anchors before writing logical rows from `mapped`.
            let base = self.base_row;
            self.base_row = 0;
            let sub = |opt: &mut Option<GridAnchor>| {
                *opt = opt.and_then(|a| {
                    a.abs_row.checked_sub(base).map(|abs_row| GridAnchor {
                        abs_row,
                        col: a.col,
                    })
                });
            };
            for b in &mut self.blocks {
                sub(&mut b.prompt_start);
                sub(&mut b.input_start);
                sub(&mut b.output_start);
                sub(&mut b.end);
            }
        }
        if evicted > 0 {
            // When eviction occurred during finite-scrollback reflow, cold prefix is empty
            // (start_idx == 0); `mapped` already has `checked_sub(evicted)` applied.
            let _ = evicted;
        }
        for (r, &new_anchor) in refs.iter().zip(mapped.iter()) {
            if let Some(block) = self.blocks.get_mut(r.block_idx) {
                *block.get_slot_mut(r.slot) = new_anchor;
            }
        }
        self.prune_emptied_and_refresh();
        self.rebuild_prompt_index();
    }

    /// Returns all blocks with resolved logical coordinates (oldest to newest).
    pub fn blocks(&self) -> Vec<CommandBlock> {
        self.blocks.iter().map(|b| b.resolve(self.base_row)).collect()
    }

    /// O(log N) lookup by monotonic block ID.
    #[inline]
    pub fn block_by_id(&self, id: u64) -> Option<CommandBlock> {
        self.blocks
            .binary_search_by_key(&id, |b| b.id)
            .ok()
            .map(|idx| self.blocks[idx].resolve(self.base_row))
    }

    #[inline]
    pub fn last_block(&self) -> Option<CommandBlock> {
        self.blocks.back().map(|b| b.resolve(self.base_row))
    }

    /// O(1) prompt index summary `(count, min_abs_row, max_abs_row)` without allocating.
    #[inline]
    pub fn prompt_stats(&self) -> (usize, Option<usize>, Option<usize>) {
        let count = self.prompt_index.len();
        let min_row = self
            .prompt_index
            .front()
            .and_then(|e| e.raw_row.checked_sub(self.base_row));
        let max_row = self
            .prompt_index
            .back()
            .and_then(|e| e.raw_row.checked_sub(self.base_row));
        (count, min_row, max_row)
    }

    /// O(log P) lookup for the most recent block with a valid `prompt_start` strictly above `ref_abs_row`.
    #[inline]
    pub fn prev_prompt_before(&self, ref_abs_row: usize) -> Option<(u64, usize)> {
        let idx = match self.base_row.checked_add(ref_abs_row) {
            Some(raw_ref) => self.prompt_index.partition_point(|e| e.raw_row < raw_ref),
            None => self.prompt_index.len(),
        };
        let e = self.prompt_index.get(idx.checked_sub(1)?)?;
        let abs_row = e.raw_row.checked_sub(self.base_row)?;
        Some((e.id, abs_row))
    }

    /// O(log P) lookup for the earliest block with a valid `prompt_start` strictly below `ref_abs_row`.
    #[inline]
    pub fn next_prompt_after(&self, ref_abs_row: usize) -> Option<(u64, usize)> {
        let raw_ref = self.base_row.checked_add(ref_abs_row)?;
        let idx = self.prompt_index.partition_point(|e| e.raw_row <= raw_ref);
        let e = self.prompt_index.get(idx)?;
        let abs_row = e.raw_row.checked_sub(self.base_row)?;
        Some((e.id, abs_row))
    }
}

/// Converts a completed block's half-open `[output_start, end)` range into inclusive
/// `Selection` bounds `((start_x, start_y), (end_x, end_y))`.
/// Returns `None` if the block is incomplete, missing either boundary, empty, or out of range.
pub fn output_inclusive_bounds(
    block: &CommandBlock,
    grid_width: usize,
    total_lines: usize,
) -> Option<((usize, usize), (usize, usize))> {
    if block.state != CommandBlockState::Completed || grid_width == 0 || total_lines == 0 {
        return None;
    }
    let (Some(c), Some(d)) = (block.output_start, block.end) else {
        return None;
    };
    if c.abs_row >= total_lines {
        return None;
    }
    if d.abs_row > total_lines || (d.abs_row == total_lines && d.col > 0) {
        return None;
    }
    if d <= c {
        return None;
    }

    let (start_row, start_col) = if c.col >= grid_width {
        (c.abs_row.checked_add(1)?, 0)
    } else {
        (c.abs_row, c.col)
    };
    if start_row >= total_lines {
        return None;
    }

    let (end_row, end_col) = if d.col > 0 {
        (d.abs_row, (d.col - 1).min(grid_width - 1))
    } else {
        if d.abs_row == 0 {
            return None;
        }
        (d.abs_row - 1, grid_width - 1)
    };

    if (start_row, start_col) > (end_row, end_col) || end_row >= total_lines {
        return None;
    }

    Some(((start_col, start_row), (end_col, end_row)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(abs_row: usize, col: usize) -> GridAnchor {
        GridAnchor { abs_row, col }
    }

    #[test]
    fn test_normal_lifecycle_and_duplicate_out_of_order_guards() {
        let mut store = CommandBlockStore::new(100);
        store.record_prompt_start(a(0, 0), false);
        store.record_input_start(a(0, 2));
        store.record_output_start(a(1, 0));
        // Out-of-order B and duplicate C while running must not corrupt block.
        store.record_input_start(a(2, 5));
        store.record_output_start(a(3, 0));
        store.record_command_end(a(4, 0), Some(0));
        // Duplicate D must not overwrite exit code or end.
        store.record_command_end(a(9, 0), Some(99));

        let b = store.last_block().unwrap();
        assert_eq!(b.prompt_start, Some(a(0, 0)));
        assert_eq!(b.input_start, Some(a(0, 2)));
        assert_eq!(b.output_start, Some(a(1, 0)));
        assert_eq!(b.end, Some(a(4, 0)));
        assert_eq!(b.exit_code, Some(0));
        assert_eq!(b.state, CommandBlockState::Completed);
    }

    #[test]
    fn test_missing_markers_and_stray_start() {
        let mut store = CommandBlockStore::new(100);
        store.record_command_end(a(0, 0), Some(1));
        assert!(store.is_empty());

        store.record_input_start(a(1, 0));
        store.record_command_end(a(2, 0), Some(0));
        assert_eq!(store.len(), 1);
        assert_eq!(store.last_block().unwrap().prompt_start, None);
        assert_eq!(store.last_block().unwrap().input_start, Some(a(1, 0)));

        store.record_output_start(a(3, 0));
        store.record_prompt_start(a(5, 0), false);
        let blocks = store.blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1].state, CommandBlockState::Output);
        assert_eq!(blocks[1].end, None);
        assert_eq!(blocks[2].state, CommandBlockState::Prompt);
    }

    #[test]
    fn test_shift_up_partial_and_full_eviction_and_rebase() {
        let mut store = CommandBlockStore::new(100);
        store.record_prompt_start(a(0, 0), false);
        store.record_output_start(a(1, 0));
        store.record_command_end(a(5, 0), Some(0));

        store.shift_up(2);
        let b = store.last_block().unwrap();
        assert_eq!(b.prompt_start, None);
        assert_eq!(b.output_start, None);
        assert_eq!(b.end, Some(a(3, 0)));
        assert_eq!(output_inclusive_bounds(&b, 80, 24), None);

        store.shift_up(4);
        assert!(store.is_empty());

        // Active Output block whose start anchors are evicted stays open to absorb D.
        store.record_prompt_start(a(0, 0), false);
        store.record_output_start(a(1, 0));
        store.shift_up(5);
        assert_eq!(store.len(), 1);
        assert_eq!(store.last_block().unwrap().output_start, None);
        store.record_command_end(a(2, 0), Some(130));
        let finished = store.last_block().unwrap();
        assert_eq!(finished.state, CommandBlockState::Completed);
        assert_eq!(finished.exit_code, Some(130));
        assert_eq!(finished.end, Some(a(2, 0)));
        assert_eq!(output_inclusive_bounds(&finished, 80, 24), None);

        // Rebase across REBASE_THRESHOLD preserves relative rows.
        store.clear();
        store.record_prompt_start(a(REBASE_THRESHOLD + 12, 3), false);
        store.shift_up(REBASE_THRESHOLD + 10);
        assert_eq!(store.base_row, 0);
        assert_eq!(store.last_block().unwrap().prompt_start, Some(a(2, 3)));
    }

    #[test]
    fn test_bounded_capacity() {
        let mut store = CommandBlockStore::new(100);
        store.set_max_blocks(3);
        for i in 0..5 {
            store.record_prompt_start(a(i * 2, 0), false);
            store.record_command_end(a(i * 2 + 1, 0), Some(i as i32));
        }
        let blocks = store.blocks();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].exit_code, Some(2));
        assert_eq!(blocks[2].exit_code, Some(4));
    }

    #[test]
    fn test_output_inclusive_bounds_edges() {
        let mut block = CommandBlock {
            id: 1,
            prompt_start: Some(a(0, 0)),
            input_start: Some(a(0, 2)),
            output_start: Some(a(1, 0)),
            end: Some(a(1, 0)),
            exit_code: Some(0),
            state: CommandBlockState::Completed,
        };
        assert_eq!(output_inclusive_bounds(&block, 80, 24), None);

        block.end = Some(a(1, 3));
        assert_eq!(output_inclusive_bounds(&block, 80, 24), Some(((0, 1), (2, 1))));

        block.end = Some(a(2, 0));
        assert_eq!(output_inclusive_bounds(&block, 80, 24), Some(((0, 1), (79, 1))));

        block.end = Some(a(1, 80));
        assert_eq!(output_inclusive_bounds(&block, 80, 24), Some(((0, 1), (79, 1))));

        block.state = CommandBlockState::Output;
        assert_eq!(output_inclusive_bounds(&block, 80, 24), None);
    }

    #[test]
    fn test_prompt_index_binary_search_and_consistency() {
        let mut store = CommandBlockStore::new(100);
        store.set_max_blocks(4);

        store.record_prompt_start(a(2, 0), false); // id 1
        store.record_command_end(a(3, 0), Some(0));
        store.record_prompt_start(a(5, 0), false); // id 2
        store.record_command_end(a(6, 0), Some(0));
        store.record_prompt_start(a(5, 4), false); // id 3 (same row as id 2)
        store.record_prompt_start(a(10, 0), false); // id 4

        assert_eq!(store.prompt_stats(), (4, Some(2), Some(10)));
        assert_eq!(store.prev_prompt_before(10), Some((3, 5)));
        assert_eq!(store.next_prompt_after(2), Some((2, 5)));
        assert_eq!(store.block_by_id(2).unwrap().prompt_start, Some(a(5, 0)));

        // Resize redraw updates back entry in place without scanning.
        store.record_prompt_start(a(8, 0), true);
        assert_eq!(store.prompt_stats(), (4, Some(2), Some(8)));
        assert_eq!(store.prev_prompt_before(9), Some((4, 8)));

        // Out-of-order insertion + capacity eviction of id 1.
        store.record_prompt_start(a(1, 0), false); // id 5
        assert_eq!(store.len(), 4);
        assert_eq!(store.block_by_id(1), None);
        assert_eq!(store.prompt_stats(), (4, Some(1), Some(8)));
        assert_eq!(store.next_prompt_after(0), Some((5, 1)));
        assert_eq!(store.prev_prompt_before(8), Some((3, 5)));

        // Eviction + rebase keeps prompt_index aligned.
        store.shift_up(3);
        assert_eq!(store.prompt_stats(), (3, Some(2), Some(5)));
        assert_eq!(store.next_prompt_after(0), Some((2, 2)));
        store.rebase();
        assert_eq!(store.prompt_stats(), (3, Some(2), Some(5)));
        assert_eq!(store.prev_prompt_before(5), Some((3, 2)));
    }

    #[test]
    fn test_csi0j_redraw_preserves_open_prompt_block_but_invalidates_completed() {
        let mut store = CommandBlockStore::new(100);
        store.record_prompt_start(a(0, 0), false);
        store.record_output_start(a(1, 0));
        store.record_command_end(a(2, 0), Some(0));

        // Open Input block at row 2 (fish emits \r\x1b[J to redraw prompt/input during editing).
        store.record_prompt_start(a(2, 0), false);
        store.record_input_start(a(2, 12));
        store.invalidate_after(a(2, 0));

        let blocks = store.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].prompt_start, Some(a(2, 0)));
        assert_eq!(blocks[1].input_start, Some(a(2, 12)));
        assert_eq!(store.prev_prompt_before(10), Some((2, 2)));

        // Output block at/after cutoff still invalidates erased anchors.
        store.record_output_start(a(3, 0));
        store.invalidate_after(a(3, 0));
        assert_eq!(store.last_block().unwrap().output_start, None);
        assert_eq!(store.last_block().unwrap().prompt_start, Some(a(2, 0)));

        // Completed block at/after cutoff is invalidated and removed from prompt_index.
        store.record_command_end(a(4, 0), Some(0));
        store.invalidate_after(a(2, 0));
        assert_eq!(store.len(), 1);
        assert_eq!(store.prompt_stats(), (1, Some(0), Some(0)));
        assert_eq!(store.prev_prompt_before(10), Some((1, 0)));
    }

    #[test]
    fn test_o1_early_out_bounds_and_window_reflow_snapshot() {
        let mut store = CommandBlockStore::new(100);
        store.set_max_blocks(3);
        for i in 0..5 {
            store.record_prompt_start(a(i * 10, 0), false);
            store.record_command_end(a(i * 10 + 2, 0), Some(i as i32));
        }
        // Blocks left: rows 20..22, 30..32, 40..42.
        store.shift_up(5);
        assert_eq!(store.base_row, 5);
        // Logical rows are now 15..17, 25..27, 35..37.
        // invalidate_after beyond max_raw_row is O(1) and must NOT rebase.
        store.invalidate_after(a(40, 0));
        assert_eq!(store.base_row, 5);
        // invalidate_screen_before strictly above max_raw_row is O(1) and must NOT rebase.
        store.invalidate_screen_before(40, a(45, 0));
        assert_eq!(store.base_row, 5);
        // Window snapshot starting at 30 skips cold-prefix blocks 15..17 and 25..27.
        let win = store.snapshot_window_anchors_for_reflow(30);
        assert_eq!(win.len(), 2);
        assert_eq!(win[0].anchor, a(35, 0));
        assert_eq!(win[1].anchor, a(37, 0));
        // Window snapshot past all blocks allocates nothing and returns empty.
        assert!(store.snapshot_window_anchors_for_reflow(100).is_empty());
    }

    #[test]
    fn test_invalidate_after_o1_early_out_via_non_prompt_max() {
        let mut store = CommandBlockStore::new(100);
        store.record_prompt_start(a(0, 0), false);
        store.record_output_start(a(1, 0));
        store.record_command_end(a(3, 0), Some(0));
        // Open active prompt sits above non_prompt_max_raw_row (3).
        store.record_prompt_start(a(10, 0), false);
        store.record_input_start(a(10, 2));
        assert_eq!(store.non_prompt_max_raw_row, Some(3));

        // CSI 0J at the active prompt row (10) hits the O(1) early-out and preserves everything.
        store.invalidate_after(a(10, 2));
        assert_eq!(store.len(), 2);
        assert_eq!(store.last_block().unwrap().prompt_start, Some(a(10, 0)));

        // CSI 0J covering the completed command's output (row 2) still invalidates strictly.
        store.invalidate_after(a(2, 0));
        let first = &store.blocks()[0];
        assert_eq!(first.prompt_start, Some(a(0, 0)));
        assert_eq!(first.end, None);
    }
}
