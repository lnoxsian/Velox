use crate::screen::cell::{Cell, CellFlags};
use crate::screen::grid::Grid;

impl Grid {
    fn resize_height_only(&mut self, new_h: usize, default_cell: Cell) {
        let old_h = self.height;
        let w = self.width;
        if new_h > old_h {
            self.cells.resize(w * new_h, default_cell);
            self.row_wrapped.resize(new_h, false);
        } else {
            let push_count = (self.cursor.y + 1).saturating_sub(new_h).min(old_h);
            for y in 0..push_count {
                self.push_row_to_scrollback(y);
            }
            if push_count > 0 && push_count < old_h {
                let keep_rows = (old_h - push_count).min(new_h);
                self.cells
                    .copy_within(push_count * w..(push_count + keep_rows) * w, 0);
                self.row_wrapped
                    .copy_within(push_count..push_count + keep_rows, 0);
            }
            self.cells.truncate(w * new_h);
            self.row_wrapped.truncate(new_h);
            self.cursor.y = self
                .cursor
                .y
                .saturating_sub(push_count)
                .min(new_h.saturating_sub(1));
        }
        self.height = new_h;
        if let Some(graphics) = &mut self.graphics {
            graphics.drop_below(self.scrollback.len() + new_h);
        }
        self.scroll_region_top = 0;
        self.scroll_region_bottom = new_h.saturating_sub(1);
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
        self.cursor.x = self.cursor.x.min(w.saturating_sub(1));
        self.damage.resize(new_h);
        self.damage.mark_all();
    }

    pub fn resize(&mut self, cols: u32, rows: u32) {
        let (new_w, new_h) = crate::screen::grid::clamp_grid_dimensions(cols as usize, rows as usize);

        if new_w == self.width && new_h == self.height {
            return;
        }

        self.normalize_row_offset();
        self.selection.clear();

        let default_cell = Cell::new(' ', self.default_fg, self.default_bg, CellFlags::empty());

        let old_w = self.width;
        let old_h = self.height;

        if new_w == old_w && self.cells.len() == old_w * old_h && self.row_wrapped.len() == old_h {
            self.resize_height_only(new_h, default_cell);
            return;
        }

        let len = self.scrollback.len();
        let reflow_window = self.scrollback.max_lines.max(1000);
        let start_idx = len.saturating_sub(reflow_window);
        let scrollback_count = len - start_idx;
        let cmd_anchor_refs = self
            .command_blocks
            .snapshot_window_anchors_for_reflow(start_idx);
        // Images follow the row they start on; their column stays fixed.
        let image_anchors = self
            .graphics
            .as_ref()
            .map_or_else(Vec::new, |g| g.anchors_from(start_idx));
        // Blank rows underneath an image must survive, or later text would slide over it.
        let mut image_rows = Vec::new();
        if let Some(graphics) = self.graphics.as_ref().filter(|g| g.has_placements()) {
            image_rows.resize(scrollback_count + old_h, false);
            for placement in graphics.placements() {
                let rows = graphics.rows(placement);
                let clamp = |row: i64| {
                    (row - start_idx as i64).clamp(0, image_rows.len() as i64) as usize
                };
                let covered = clamp(rows.start)..clamp(rows.end);
                image_rows[covered].fill(true);
            }
        }

        let mut last_used_y = self.cursor.y;
        let mut has_content = false;
        for y in (0..old_h).rev() {
            let start = y * old_w;
            let end = start + old_w;
            if end <= self.cells.len() {
                let row_cells = &self.cells[start..end];
                if row_cells.iter().any(|c| {
                    c.character != ' ' || !c.flags.is_empty() || c.background != self.default_bg
                }) {
                    last_used_y = last_used_y.max(y);
                    has_content = true;
                    break;
                }
            }
        }
        for r in &cmd_anchor_refs {
            if r.anchor.abs_row >= len {
                let grid_y = (r.anchor.abs_row - len).min(old_h.saturating_sub(1));
                last_used_y = last_used_y.max(grid_y);
            }
        }
        if let Some(row) = image_rows.iter().rposition(|&covered| covered) {
            last_used_y = last_used_y.max(row.saturating_sub(scrollback_count));
        }
        if len == 0
            && !has_content
            && self.cursor.x == 0
            && self.cursor.y == 0
            && self.active_prompt_start_abs_row.is_none_or(|r| r == 0)
            && self.resize_anchor_abs_row.is_none_or(|r| r == 0)
            && cmd_anchor_refs.is_empty()
            && image_rows.is_empty()
        {
            let needed = new_w.saturating_mul(new_h);
            self.cells.resize(needed, default_cell);
            self.cells.fill(default_cell);
            self.row_wrapped.resize(new_h, false);
            self.row_wrapped.fill(false);
            self.width = new_w;
            self.height = new_h;
            self.scroll_region_top = 0;
            self.scroll_region_bottom = new_h.saturating_sub(1);
            self.row_offset = 0;
            self.scroll_offset = 0;
            self.tab_stops.resize(new_w);
            self.damage.resize(new_h);
            self.damage.mark_all();
            return;
        }
        let active_grid_rows = last_used_y.min(old_h.saturating_sub(1)) + 1;
        let total_input_rows = scrollback_count + active_grid_rows;

        let old_cursor_row_idx = scrollback_count + self.cursor.y;
        let old_cursor_col = self.cursor.x;

        struct AnchorTracker {
            row_target: Option<usize>,
            log_idx: Option<usize>,
            reflowed_row: usize,
            found: bool,
        }
        impl AnchorTracker {
            fn new(abs_row: Option<usize>, start_idx: usize) -> Self {
                Self {
                    row_target: abs_row.and_then(|r| r.checked_sub(start_idx)),
                    log_idx: None,
                    reflowed_row: 0,
                    found: false,
                }
            }
            fn finish(&self, start_idx: usize, evicted: usize) -> Option<usize> {
                if self.found {
                    (start_idx + self.reflowed_row).checked_sub(evicted)
                } else {
                    None
                }
            }
        }

        let mut anchors = [
            AnchorTracker::new(self.active_prompt_start_abs_row, start_idx),
            AnchorTracker::new(self.resize_anchor_abs_row, start_idx),
        ];

        struct CmdAnchorTracker {
            ref_idx: usize,
            row_target: Option<usize>,
            orig_col: usize,
            log_idx: usize,
            log_cell_idx: usize,
            matched_log: bool,
            resolved: bool,
            is_exclusive_end: bool,
            new_row: usize,
            new_col: usize,
        }
        let mut cmd_trackers: Vec<CmdAnchorTracker> =
            Vec::with_capacity(cmd_anchor_refs.len() + image_anchors.len());
        let mut cmd_by_row: Vec<usize> = Vec::new();
        // Image anchors are appended after the command anchors: `ref_idx` indexes both lists.
        let anchor_positions = cmd_anchor_refs
            .iter()
            .map(|r| {
                let is_exclusive_end = r.slot == crate::screen::command_block::AnchorSlot::End;
                (r.anchor.abs_row, r.anchor.col, is_exclusive_end)
            })
            .chain(image_anchors.iter().map(|&(_, abs_row)| (abs_row, 0, false)));
        for (ref_idx, (abs_row, col, is_exclusive_end)) in anchor_positions.enumerate() {
            let rel_row = abs_row.saturating_sub(start_idx);
            let row_target =
                (abs_row >= start_idx && rel_row < total_input_rows).then_some(rel_row);
            let idx = cmd_trackers.len();
            cmd_trackers.push(CmdAnchorTracker {
                ref_idx,
                row_target,
                orig_col: col,
                log_idx: 0,
                log_cell_idx: 0,
                matched_log: false,
                resolved: false,
                is_exclusive_end,
                new_row: 0,
                new_col: 0,
            });
            if row_target.is_some() {
                cmd_by_row.push(idx);
            }
        }
        cmd_by_row.sort_unstable_by_key(|&i| cmd_trackers[i].row_target.unwrap_or(usize::MAX));
        let mut cmd_row_cursor = 0usize;

        struct LogicalLineSpan {
            start: usize,
            len: usize,
            hard_break: bool,
        }

        let est_input_cells = total_input_rows
            .saturating_mul(old_w.min(48))
            .max(active_grid_rows.saturating_mul(old_w));
        let mut all_logical_cells: Vec<Cell> = Vec::with_capacity(est_input_cells);
        let mut logical_spans: Vec<LogicalLineSpan> = Vec::with_capacity(total_input_rows);

        let mut cursor_logical_line_idx: usize = 0;
        let mut cursor_logical_cell_idx: usize = 0;
        let mut cursor_found = false;
        let mut blank_cursor_col: Option<usize> = None;
        let mut active_screen_start_log_idx: Option<usize> = None;

        let mut current_line_start = 0;
        let mut consecutive_empty_count = 0;

        let mut process_row = |row_idx: usize, cells: &[Cell], wrapped: bool| {
            if active_screen_start_log_idx.is_none() && row_idx == scrollback_count {
                active_screen_start_log_idx = Some(logical_spans.len());
            }
            let mut is_anchored_row = image_rows.get(row_idx).copied().unwrap_or(false);
            for anchor in &mut anchors {
                if anchor.row_target == Some(row_idx) {
                    is_anchored_row = true;
                    if anchor.log_idx.is_none() {
                        anchor.log_idx = Some(logical_spans.len());
                    }
                }
            }

            let start_len = all_logical_cells.len() - current_line_start;
            while cmd_row_cursor < cmd_by_row.len() {
                let t_idx = cmd_by_row[cmd_row_cursor];
                let target = cmd_trackers[t_idx].row_target.unwrap_or(usize::MAX);
                if target < row_idx {
                    cmd_row_cursor += 1;
                    continue;
                }
                if target > row_idx {
                    break;
                }
                is_anchored_row = true;
                let tracker = &mut cmd_trackers[t_idx];
                tracker.log_idx = logical_spans.len();
                tracker.log_cell_idx = start_len + tracker.orig_col;
                tracker.matched_log = true;
                cmd_row_cursor += 1;
            }

            let last_non_default = cells
                .iter()
                .rposition(|cell| {
                    cell.character != ' '
                        || !cell.flags.is_empty()
                        || cell.background != self.default_bg
                })
                .map_or(0, |i| i + 1);
            let keep_len = if wrapped {
                if last_non_default == 0 && start_len == 0 && row_idx != old_cursor_row_idx {
                    0
                } else {
                    cells.len()
                }
            } else if row_idx == old_cursor_row_idx {
                if last_non_default == 0 && start_len == 0 {
                    blank_cursor_col = Some(old_cursor_col);
                    0
                } else {
                    last_non_default.max(old_cursor_col + 1)
                }
            } else {
                last_non_default
            };
            all_logical_cells.extend_from_slice(&cells[..keep_len.min(cells.len())]);

            if !cursor_found && row_idx == old_cursor_row_idx {
                cursor_logical_line_idx = logical_spans.len();
                cursor_logical_cell_idx = if blank_cursor_col.is_some() {
                    start_len
                } else {
                    start_len + old_cursor_col.min(cells.len())
                };
                cursor_found = true;
            }

            if !wrapped {
                let current_len = all_logical_cells.len() - current_line_start;
                let is_empty = current_len == 0;
                let is_cursor_row = row_idx == old_cursor_row_idx;

                if is_empty && !is_cursor_row && !is_anchored_row && row_idx >= scrollback_count {
                    consecutive_empty_count += 1;
                } else {
                    consecutive_empty_count = 0;
                }

                if consecutive_empty_count <= 1 {
                    logical_spans.push(LogicalLineSpan {
                        start: current_line_start,
                        len: current_len,
                        hard_break: true,
                    });
                    current_line_start = all_logical_cells.len();
                } else {
                    all_logical_cells.truncate(current_line_start);
                }
            }
        };

        if start_idx < len {
            self.scrollback
                .for_each_row_with_wrapped(start_idx, len - 1, |i, cells, wrapped| {
                    process_row(i - start_idx, cells, wrapped);
                });
        }

        for y in 0..active_grid_rows {
            let start = y * old_w;
            let end = start + old_w;
            if end <= self.cells.len() {
                let wrapped = self.row_wrapped.get(y).copied().unwrap_or(false);
                process_row(scrollback_count + y, &self.cells[start..end], wrapped);
            }
        }

        let trailing_len = all_logical_cells.len() - current_line_start;
        if trailing_len > 0 || logical_spans.is_empty() {
            if active_screen_start_log_idx.is_none() && total_input_rows == scrollback_count {
                active_screen_start_log_idx = Some(logical_spans.len());
            }
            if !cursor_found {
                cursor_logical_line_idx = logical_spans.len();
                cursor_logical_cell_idx = trailing_len + old_cursor_col;
            }
            logical_spans.push(LogicalLineSpan {
                start: current_line_start,
                len: trailing_len,
                hard_break: false,
            });
        }

        #[derive(Clone, Copy)]
        struct ReflowedRow {
            start: usize,
            len: usize,
            wrapped: bool,
        }

        let est_reflow_cells = all_logical_cells.len().max(new_w.saturating_mul(new_h));
        let mut reflowed_cells: Vec<Cell> = Vec::with_capacity(est_reflow_cells);
        let mut reflowed_rows: Vec<ReflowedRow> = Vec::with_capacity(logical_spans.len() + 16);
        let mut new_cursor_row_idx: usize = 0;
        let mut new_cursor_col: usize = 0;
        let mut new_cursor_found = false;
        let mut active_screen_start_reflowed_row_idx: usize = 0;
        let mut active_reflowed_found = false;

        let active_log_target = active_screen_start_log_idx.unwrap_or(0);
        let mut current_chunk_start = 0;
        let mut cmd_by_log: Vec<usize> = cmd_trackers
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.matched_log.then_some(i))
            .collect();
        cmd_by_log.sort_unstable_by_key(|&i| {
            let t = &cmd_trackers[i];
            (t.log_idx, t.log_cell_idx)
        });
        let mut cmd_log_cursor = 0usize;

        for (log_idx, log_span) in logical_spans.iter().enumerate() {
            if !active_reflowed_found && log_idx == active_log_target {
                active_screen_start_reflowed_row_idx = reflowed_rows.len();
                active_reflowed_found = true;
            }
            for anchor in &mut anchors {
                if !anchor.found && anchor.log_idx == Some(log_idx) {
                    anchor.reflowed_row = reflowed_rows.len();
                    anchor.found = true;
                }
            }

            while cmd_log_cursor < cmd_by_log.len()
                && cmd_trackers[cmd_by_log[cmd_log_cursor]].log_idx < log_idx
            {
                cmd_log_cursor += 1;
            }
            let log_cmd_start = cmd_log_cursor;
            let mut log_cmd_end = log_cmd_start;
            while log_cmd_end < cmd_by_log.len()
                && cmd_trackers[cmd_by_log[log_cmd_end]].log_idx == log_idx
            {
                log_cmd_end += 1;
            }
            let mut cur_cmd = log_cmd_start;

            let cells = &all_logical_cells[log_span.start..log_span.start + log_span.len];

            if cells.is_empty() {
                if !new_cursor_found && log_idx == cursor_logical_line_idx {
                    new_cursor_row_idx = reflowed_rows.len();
                    new_cursor_col = blank_cursor_col.unwrap_or(0).min(new_w.saturating_sub(1));
                    new_cursor_found = true;
                }
                while cur_cmd < log_cmd_end {
                    let t = &mut cmd_trackers[cmd_by_log[cur_cmd]];
                    t.new_row = reflowed_rows.len();
                    t.new_col = 0;
                    t.resolved = true;
                    cur_cmd += 1;
                }
                cmd_log_cursor = log_cmd_end;
                reflowed_rows.push(ReflowedRow {
                    start: reflowed_cells.len(),
                    len: 0,
                    wrapped: !log_span.hard_break,
                });
                current_chunk_start = reflowed_cells.len();
                continue;
            }

            let start_reflowed_count = reflowed_rows.len();
            let mut i = 0;

            while i < cells.len() {
                let cell = cells[i];
                let is_wide = cell.flags.contains(CellFlags::WIDE);

                if is_wide && (reflowed_cells.len() - current_chunk_start) + 2 > new_w {
                    if new_w < 2 {
                        if !new_cursor_found
                            && log_idx == cursor_logical_line_idx
                            && i == cursor_logical_cell_idx
                        {
                            new_cursor_row_idx = reflowed_rows.len();
                            new_cursor_col = 0;
                            new_cursor_found = true;
                        }
                        while cur_cmd < log_cmd_end
                            && cmd_trackers[cmd_by_log[cur_cmd]].log_cell_idx <= i
                        {
                            let t = &mut cmd_trackers[cmd_by_log[cur_cmd]];
                            t.new_row = reflowed_rows.len();
                            t.new_col = 0;
                            t.resolved = true;
                            cur_cmd += 1;
                        }
                        let row_start = reflowed_cells.len();
                        reflowed_cells.extend(std::iter::repeat_n(cell, new_w));
                        reflowed_rows.push(ReflowedRow {
                            start: row_start,
                            len: new_w,
                            wrapped: true,
                        });
                        current_chunk_start = reflowed_cells.len();
                        if i + 1 < cells.len()
                            && cells[i + 1].flags.contains(CellFlags::WIDE_CONTINUATION)
                        {
                            i += 1;
                            while cur_cmd < log_cmd_end
                                && cmd_trackers[cmd_by_log[cur_cmd]].log_cell_idx <= i
                            {
                                let t = &mut cmd_trackers[cmd_by_log[cur_cmd]];
                                t.new_row = reflowed_rows.len().saturating_sub(1);
                                t.new_col = 0;
                                t.resolved = true;
                                cur_cmd += 1;
                            }
                        }
                        i += 1;
                        continue;
                    }
                    let cur_len = reflowed_cells.len() - current_chunk_start;
                    let pad = new_w.saturating_sub(cur_len);
                    reflowed_cells.extend(std::iter::repeat_n(default_cell, pad));
                    reflowed_rows.push(ReflowedRow {
                        start: current_chunk_start,
                        len: cur_len + pad,
                        wrapped: true,
                    });
                    current_chunk_start = reflowed_cells.len();
                    continue;
                }

                if !new_cursor_found
                    && log_idx == cursor_logical_line_idx
                    && i == cursor_logical_cell_idx
                {
                    new_cursor_row_idx = reflowed_rows.len();
                    new_cursor_col = reflowed_cells.len() - current_chunk_start;
                    new_cursor_found = true;
                }
                while cur_cmd < log_cmd_end
                    && cmd_trackers[cmd_by_log[cur_cmd]].log_cell_idx <= i
                {
                    let t = &mut cmd_trackers[cmd_by_log[cur_cmd]];
                    t.new_row = reflowed_rows.len();
                    t.new_col = reflowed_cells.len() - current_chunk_start;
                    t.resolved = true;
                    cur_cmd += 1;
                }

                reflowed_cells.push(cell);
                if is_wide
                    && i + 1 < cells.len()
                    && cells[i + 1].flags.contains(CellFlags::WIDE_CONTINUATION)
                {
                    i += 1;
                    while cur_cmd < log_cmd_end
                        && cmd_trackers[cmd_by_log[cur_cmd]].log_cell_idx <= i
                    {
                        let t = &mut cmd_trackers[cmd_by_log[cur_cmd]];
                        t.new_row = reflowed_rows.len();
                        t.new_col = reflowed_cells.len() - current_chunk_start;
                        t.resolved = true;
                        cur_cmd += 1;
                    }
                    reflowed_cells.push(cells[i]);
                }

                i += 1;

                let cur_len = reflowed_cells.len() - current_chunk_start;
                if cur_len >= new_w {
                    let is_last = i >= cells.len();
                    let wrapped = if is_last { !log_span.hard_break } else { true };
                    reflowed_rows.push(ReflowedRow {
                        start: current_chunk_start,
                        len: cur_len,
                        wrapped,
                    });
                    current_chunk_start = reflowed_cells.len();
                }
            }

            if !new_cursor_found && log_idx == cursor_logical_line_idx {
                let chunk_len = reflowed_cells.len() - current_chunk_start;
                if chunk_len == 0 && !reflowed_rows.is_empty() {
                    new_cursor_row_idx = reflowed_rows.len() - 1;
                    new_cursor_col = new_w.saturating_sub(1);
                } else {
                    new_cursor_row_idx = reflowed_rows.len();
                    new_cursor_col = chunk_len.min(new_w.saturating_sub(1));
                }
                new_cursor_found = true;
            }
            if cur_cmd < log_cmd_end {
                let chunk_len = reflowed_cells.len() - current_chunk_start;
                while cur_cmd < log_cmd_end {
                    let t = &mut cmd_trackers[cmd_by_log[cur_cmd]];
                    if chunk_len == 0 && !reflowed_rows.is_empty() {
                        if t.is_exclusive_end {
                            t.new_row = reflowed_rows.len() - 1;
                            t.new_col = new_w;
                        } else {
                            t.new_row = reflowed_rows.len() - 1;
                            t.new_col = new_w.saturating_sub(1);
                        }
                    } else {
                        let extra = t.log_cell_idx.saturating_sub(cells.len());
                        t.new_row = reflowed_rows.len();
                        t.new_col = (chunk_len + extra).min(new_w);
                    }
                    t.resolved = true;
                    cur_cmd += 1;
                }
            }
            cmd_log_cursor = log_cmd_end;

            let chunk_len = reflowed_cells.len() - current_chunk_start;
            if chunk_len > 0 {
                let chunk = &reflowed_cells[current_chunk_start..];
                let is_all_spaces = chunk.iter().all(|c| {
                    c.character == ' ' && c.flags.is_empty() && c.background == self.default_bg
                });
                let cursor_in_this_chunk =
                    log_idx == cursor_logical_line_idx && new_cursor_row_idx >= reflowed_rows.len();
                let cmd_in_this_chunk = cmd_by_log[log_cmd_start..log_cmd_end]
                    .iter()
                    .any(|&idx| cmd_trackers[idx].new_row >= reflowed_rows.len());
                if is_all_spaces
                    && reflowed_rows.len() > start_reflowed_count
                    && !cursor_in_this_chunk
                    && !cmd_in_this_chunk
                {
                    reflowed_cells.truncate(current_chunk_start);
                    if let Some(last_w) = reflowed_rows.last_mut() {
                        last_w.wrapped = !log_span.hard_break;
                    }
                } else {
                    reflowed_rows.push(ReflowedRow {
                        start: current_chunk_start,
                        len: chunk_len,
                        wrapped: !log_span.hard_break,
                    });
                    current_chunk_start = reflowed_cells.len();
                }
            } else if reflowed_rows.len() == start_reflowed_count {
                reflowed_rows.push(ReflowedRow {
                    start: reflowed_cells.len(),
                    len: 0,
                    wrapped: !log_span.hard_break,
                });
                current_chunk_start = reflowed_cells.len();
            }
        }

        if !active_reflowed_found {
            active_screen_start_reflowed_row_idx = reflowed_rows.len();
        }

        if !new_cursor_found {
            new_cursor_row_idx = reflowed_rows.len().saturating_sub(1);
            new_cursor_col = 0;
        }

        let total_rows = reflowed_rows.len();

        let grid_start = if total_rows == 0 {
            0
        } else {
            active_screen_start_reflowed_row_idx
                .min(total_rows - 1)
                .max(new_cursor_row_idx.saturating_sub(new_h - 1))
        };

        let mut recycled_rows = Vec::with_capacity(scrollback_count);
        self.scrollback
            .truncate_for_reflow(start_idx, &mut recycled_rows);
        for row in &reflowed_rows[..grid_start] {
            let row_slice = &reflowed_cells[row.start..row.start + row.len];
            self.scrollback
                .push_line_recycled(row_slice, row.wrapped, &mut recycled_rows);
        }

        let mut new_grid_cells = std::mem::take(&mut self.cells);
        new_grid_cells.clear();
        let needed_grid_cells = new_w.saturating_mul(new_h);
        if new_grid_cells.capacity() < needed_grid_cells {
            new_grid_cells.reserve(needed_grid_cells - new_grid_cells.capacity());
        }

        let mut new_row_wrapped = std::mem::take(&mut self.row_wrapped);
        new_row_wrapped.clear();
        if new_row_wrapped.capacity() < new_h {
            new_row_wrapped.reserve(new_h - new_row_wrapped.capacity());
        }

        for y in 0..new_h {
            let row_idx = grid_start + y;
            if row_idx < total_rows {
                let row = reflowed_rows[row_idx];
                let copy_len = row.len.min(new_w);
                new_grid_cells
                    .extend_from_slice(&reflowed_cells[row.start..row.start + copy_len]);
                if copy_len < new_w {
                    new_grid_cells.extend(std::iter::repeat_n(default_cell, new_w - copy_len));
                }
                new_row_wrapped.push(row.wrapped);
            } else {
                new_grid_cells.extend(std::iter::repeat_n(default_cell, new_w));
                new_row_wrapped.push(false);
            }
        }

        self.cells = new_grid_cells;
        self.row_wrapped = new_row_wrapped;
        self.width = new_w;
        self.height = new_h;
        self.scroll_region_top = 0;
        self.scroll_region_bottom = new_h.saturating_sub(1);
        self.row_offset = 0;
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());

        let evicted = (start_idx + grid_start).saturating_sub(self.scrollback.len());
        self.active_prompt_start_abs_row = anchors[0].finish(start_idx, evicted);
        self.resize_anchor_abs_row = anchors[1].finish(start_idx, evicted);
        if !cmd_anchor_refs.is_empty() {
            let mut mapped: Vec<Option<crate::screen::command_block::GridAnchor>> =
                vec![None; cmd_anchor_refs.len()];
            for t in cmd_trackers.iter().take(cmd_anchor_refs.len()) {
                if t.resolved {
                    mapped[t.ref_idx] = (start_idx + t.new_row).checked_sub(evicted).map(
                        |abs_row| crate::screen::command_block::GridAnchor {
                            abs_row,
                            col: t.new_col.min(new_w),
                        },
                    );
                }
            }
            self.command_blocks
                .apply_reflowed_window_anchors(&cmd_anchor_refs, &mapped, evicted);
        } else if evicted > 0 {
            self.command_blocks.shift_up(evicted);
        }
        if evicted > 0 {
            self.hyperlinks.shift_up(evicted);
        }
        if let Some(graphics) = &mut self.graphics {
            let moves = cmd_trackers[cmd_anchor_refs.len()..]
                .iter()
                .zip(&image_anchors)
                .filter(|(t, _)| t.resolved)
                .map(|(t, &(placement, old_row))| (placement, old_row, start_idx + t.new_row));
            graphics.apply_reflow(moves, evicted, self.scrollback.len() + new_h);
        }

        self.tab_stops.resize(new_w);

        self.cursor.x = new_cursor_col.min(new_w.saturating_sub(1));
        self.cursor.y = if new_cursor_row_idx >= grid_start {
            (new_cursor_row_idx - grid_start).min(new_h.saturating_sub(1))
        } else {
            0
        };

        self.damage.resize(new_h);
        self.damage.mark_all();

        debug_assert_eq!(self.cells.len(), self.width.saturating_mul(self.height));
        debug_assert_eq!(self.row_wrapped.len(), self.height);
    }
}

#[cfg(test)]
mod tests {
    use crate::terminal::terminal::Terminal;

    #[test]
    fn test_reflow_narrow_inspection() {
        let mut term = Terminal::new(80, 24);
        for i in 0..30 {
            term.feed(format!("line {:02} some text here that is quite long and definitely exceeds 40 characters\r\n", i).as_bytes());
        }
        term.feed(b"user@host:~$ ");

        // Step by step narrowing from 80 down to 40, then back up to 80, then down to 40
        for _ in 0..3 {
            for w in (40..80).rev() {
                term.resize(w, 24);
            }
            for w in 41..=80 {
                term.resize(w, 24);
            }
        }
        for w in (40..80).rev() {
            term.resize(w, 24);
        }

        assert!(!term.grid.scrollback.is_empty());

        // Verify that in the visible grid, every line is distinct and non-duplicated
        let mut non_empty_rows: Vec<String> = Vec::new();
        for y in 0..24 {
            let row: String = (0..40)
                .map(|x| term.grid.cells[y * 40 + x].character)
                .collect();
            let trimmed = row.trim_end().to_string();
            if !trimmed.is_empty() {
                non_empty_rows.push(trimmed);
            }
        }
        for i in 1..non_empty_rows.len() {
            assert_ne!(
                non_empty_rows[i - 1],
                non_empty_rows[i],
                "Consecutive duplicated row detected: {:?}",
                non_empty_rows[i]
            );
        }
    }

    #[test]
    fn test_reflow_width_one_with_wide_characters() {
        let mut term = Terminal::new(80, 24);
        term.feed("🌟 Hello 世界 🚀\r\n".as_bytes());
        // Resize down to width 1: must complete immediately without infinite hang
        term.resize(1, 10);
        assert_eq!(term.grid.width, 1);
        assert_eq!(term.grid.height, 10);
    }

    #[test]
    fn test_reflow_infinite_scrollback_beyond_window_does_not_duplicate() {
        let mut config = crate::config::defaults::default_config();
        config.window.scrollback_limit = Some(200);
        config.window.infinite_scrollback = Some(true);
        let mut term = Terminal::with_config(80, 24, &config);

        // Push 1600 unique lines so disk chunks (512*2=1024), pending chunk, and hot_rows are all populated
        for i in 0..1600 {
            term.feed(format!("ROW-{:04}: alpha beta gamma delta\r\n", i).as_bytes());
        }
        let initial_len = term.grid.scrollback.len();
        assert!(initial_len > 1000);

        // Narrow to 20 columns and back to 80 columns
        term.resize(20, 24);
        term.resize(80, 24);

        // Verify each ROW-XXXX across scrollback + active grid appears strictly once in ascending order
        let mut seen = Vec::new();
        let mut collect_row = |text: &str| {
            if let Some(rest) = text.trim_end().strip_prefix("ROW-")
                && let Some(num_str) = rest.split(':').next()
                && let Ok(num) = num_str.parse::<usize>()
            {
                seen.push(num);
            }
        };
        for idx in 0..term.grid.scrollback.len() {
            term.grid.scrollback.with_row_slice(idx, |cells, _| {
                let text: String = cells.iter().map(|c| c.character).collect();
                collect_row(&text);
            });
        }
        for y in 0..term.grid.height {
            let start = y * term.grid.width;
            let end = start + term.grid.width;
            let text: String = term.grid.cells[start..end]
                .iter()
                .map(|c| c.character)
                .collect();
            collect_row(&text);
        }
        assert_eq!(seen.len(), 1600, "No rows should be lost or duplicated");
        for (expected, actual) in seen.iter().enumerate() {
            assert_eq!(*actual, expected, "Row order/uniqueness mismatch at {}", expected);
        }
    }

    #[test]
    fn test_reflow_pending_wrap_cursor_stays_at_line_end() {
        let mut term = Terminal::new(80, 10);
        let line = "A".repeat(80);
        term.feed(line.as_bytes());
        assert_eq!(term.grid.cursor.x, 80);
        assert_eq!(term.grid.cursor.y, 0);

        term.resize(40, 10);
        assert_eq!(term.grid.cursor.y, 1);
        assert_eq!(term.grid.cursor.x, 39);
    }

    #[test]
    fn test_reflow_trailing_space_clears_wrapped_and_preserves_cursor() {
        let mut term = Terminal::new(80, 10);
        term.feed(b"12345 \r\nnext");
        // Move cursor back to row 0, col 6 (just after trailing space in "12345 ")
        term.feed(b"\x1b[1;7H");
        assert_eq!(term.grid.cursor.y, 0);
        assert_eq!(term.grid.cursor.x, 6);

        // Narrow to 5 columns: "12345" fills row 0, trailing space chunk wraps or trims,
        // and row before "next" MUST NOT remain row_wrapped=true.
        term.resize(5, 10);
        // Widen back to 20: "12345" and "next" must stay separate lines.
        term.resize(20, 10);
        let row0: String = term.grid.cells[0..20]
            .iter()
            .map(|c| c.character)
            .collect();
        let row1: String = term.grid.cells[20..40]
            .iter()
            .map(|c| c.character)
            .collect();
        assert_eq!(row0.trim_end(), "12345");
        assert_eq!(row1.trim_end(), "next");
    }

    #[test]
    fn test_reflow_preserves_interior_spaces() {
        let mut term = Terminal::new(80, 10);
        let line = format!("col1{}col2", " ".repeat(40));
        term.feed(line.as_bytes());

        term.resize(20, 10);
        term.resize(80, 10);

        let row0: String = term.grid.cells[0..80]
            .iter()
            .map(|c| c.character)
            .collect();
        assert_eq!(row0.trim_end(), line);
    }

    #[test]
    fn test_reflow_wide_char_at_cursor_wraps_onto_next_row() {
        let mut term = Terminal::new(20, 10);
        term.feed("AAAAAAAAA\u{4E2D}".as_bytes());
        // Place cursor directly on the wide char at col 9.
        term.feed(b"\x1b[1;10H");
        assert_eq!(term.grid.cursor.x, 9);
        assert_eq!(term.grid.cursor.y, 0);

        // Narrow to 10 cols: only 1 col remains after 9 'A's, so the wide char
        // overflows onto row 1 col 0 and the cursor must follow it to (0, 1).
        term.resize(10, 10);
        assert_eq!(term.grid.cursor.y, 1);
        assert_eq!(term.grid.cursor.x, 0);
        assert_eq!(term.grid.cells[10].character, '\u{4E2D}');
    }

    #[test]
    fn test_reflow_finite_scrollback_eviction_updates_anchors() {
        let mut config = crate::config::defaults::default_config();
        config.window.infinite_scrollback = Some(false);
        config.window.scrollback_limit = Some(6);
        let mut term = Terminal::with_config(40, 5, &config);
        for i in 0..4 {
            term.feed(format!("old_{}\r\n", i).as_bytes());
        }
        term.feed(b"\x1b]133;A\x07ANCHOR_LINE_");
        term.feed("X".repeat(25).as_bytes());

        let old_abs = term
            .grid
            .active_prompt_start_abs_row
            .expect("OSC 133;A should set active_prompt_start_abs_row");
        assert_eq!(old_abs, 4);
        term.grid.resize_anchor_abs_row = Some(old_abs);

        // Narrowing 40 -> 5 wraps earlier lines and pushes excess rows past the
        // 6-row scrollback limit, evicting older rows while keeping the anchors accurate.
        term.resize(5, 5);

        let new_abs = term
            .grid
            .active_prompt_start_abs_row
            .expect("Anchor should survive reflow when still in scrollback+screen");
        assert_eq!(term.grid.resize_anchor_abs_row, Some(new_abs));
        assert_eq!(new_abs, 3);
        let sb_len = term.grid.scrollback.len();
        assert_eq!(sb_len, 6);
        let mut row_text = String::new();
        if new_abs < sb_len {
            term.grid.scrollback.with_row_slice(new_abs, |cells, _| {
                row_text = cells.iter().map(|c| c.character).collect();
            });
        } else {
            let y = new_abs - sb_len;
            row_text = term.grid.cells[y * 5..(y + 1) * 5]
                .iter()
                .map(|c| c.character)
                .collect();
        }
        assert_eq!(row_text, "ANCHO");
    }

    #[test]
    fn test_command_block_anchors_survive_narrow_widen_and_preserve_output() {
        let mut term = Terminal::new(80, 12);
        term.feed(b"\x1b]133;A\x07user@host ~> \x1b]133;B\x07echo long\r\n");
        let payload = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        term.feed(b"\x1b]133;C\x07");
        term.feed(format!("{}\r\n", payload).as_bytes());
        term.feed(b"\x1b]133;D;0\x07");

        term.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07printf\r\n\x1b]133;C\x07NO_NEWLINE");
        term.feed(b"\x1b]133;D;7\x07");

        let blocks_before = term.grid.command_blocks.blocks();
        assert_eq!(blocks_before.len(), 2);
        assert_eq!(
            term.grid.select_command_output(blocks_before[0].id).as_deref(),
            Some(payload)
        );
        assert_eq!(
            term.grid.select_command_output(blocks_before[1].id).as_deref(),
            Some("NO_NEWLINE")
        );

        for width in [20, 5, 80] {
            term.resize(width, 12);
            let blocks = term.grid.command_blocks.blocks();
            assert_eq!(blocks.len(), 2);
            assert_eq!(
                term.grid.select_command_output(blocks[0].id).as_deref(),
                Some(payload)
            );
            assert_eq!(
                term.grid.select_command_output(blocks[1].id).as_deref(),
                Some("NO_NEWLINE")
            );
        }

        let blocks_80 = term.grid.command_blocks.blocks();
        assert_eq!(blocks_80[0].prompt_start, blocks_before[0].prompt_start);
        assert_eq!(blocks_80[0].output_start, blocks_before[0].output_start);
        assert_eq!(blocks_80[0].end, blocks_before[0].end);
    }

    #[test]
    fn test_command_block_anchor_follows_wide_char_overflow_and_flush_end() {
        let mut term = Terminal::new(20, 10);
        term.feed(b"\x1b]133;A\x07\x1b]133;C\x07AAAAAAAAA");
        term.feed("\u{4E2D}".as_bytes());
        term.feed(b"\x1b]133;D;0\x07");

        term.resize(10, 10);
        let b = term.grid.command_blocks.last_block().unwrap();
        assert_eq!(
            term.grid.select_command_output(b.id).as_deref(),
            Some("AAAAAAAAA\u{4E2D}")
        );

        let mut term2 = Terminal::new(20, 10);
        term2.feed(b"\x1b]133;A\x07\x1b]133;C\x070123456789\x1b]133;D;0\x07");
        term2.resize(10, 10);
        let b2 = term2.grid.command_blocks.last_block().unwrap();
        assert_eq!(
            term2.grid.select_command_output(b2.id).as_deref(),
            Some("0123456789")
        );
    }

    #[test]
    fn test_command_block_cold_prefix_survives_infinite_scrollback_reflow() {
        let mut config = crate::config::defaults::default_config();
        config.window.scrollback_limit = Some(200);
        config.window.infinite_scrollback = Some(true);
        let mut term = Terminal::with_config(80, 24, &config);

        term.feed(b"\x1b]133;A\x07FIRST\r\n\x1b]133;C\x07FIRST_OUT\r\n\x1b]133;D;0\x07");
        for i in 0..1300 {
            term.feed(format!("fill-{:04}\r\n", i).as_bytes());
        }
        assert!(term.grid.scrollback.len() > 1000);
        let first_before = term.grid.command_blocks.blocks()[0].clone();
        assert_eq!(
            term.grid.select_command_output(first_before.id).as_deref(),
            Some("FIRST_OUT")
        );

        term.resize(40, 24);
        let first_after = term.grid.command_blocks.blocks()[0].clone();
        assert_eq!(first_after.prompt_start, first_before.prompt_start);
        assert_eq!(first_after.output_start, first_before.output_start);
        assert_eq!(first_after.end, first_before.end);
        assert_eq!(
            term.grid.select_command_output(first_after.id).as_deref(),
            Some("FIRST_OUT")
        );
    }

    #[test]
    fn test_command_block_height_shrink_eviction() {
        let mut config = crate::config::defaults::default_config();
        config.window.infinite_scrollback = Some(false);
        config.window.scrollback_limit = Some(2);
        let mut term = Terminal::with_config(40, 6, &config);

        term.feed(b"\x1b]133;A\x07p0\r\n\x1b]133;C\x07out0\r\n\x1b]133;D;0\x07");
        term.feed(b"\x1b]133;A\x07p1\r\n\x1b]133;C\x07out1\r\n\x1b]133;D;0\x07");
        term.feed(b"\x1b]133;A\x07p2\r\n");

        term.resize(40, 2);
        let blocks = term.grid.command_blocks.blocks();
        assert!(blocks.iter().all(|b| b.output_start.is_none()
            || term
                .grid
                .select_command_output(b.id)
                .as_deref()
                .is_some_and(|s| s != "out0")));
    }

    #[test]
    fn test_command_block_blank_anchored_rows_not_collapsed_on_reflow() {
        let mut term = Terminal::new(40, 12);
        term.feed(b"\x1b]133;A\x07p1\r\n\r\n\r\n\x1b]133;C\x07\r\n\x1b]133;D;0\x07");
        term.resize(20, 12);
        let after = term.grid.command_blocks.last_block().unwrap();
        assert_eq!(
            after.prompt_start,
            Some(crate::screen::GridAnchor { abs_row: 0, col: 0 })
        );
        assert_eq!(
            after.output_start,
            Some(crate::screen::GridAnchor { abs_row: 2, col: 0 })
        );
        assert_eq!(
            after.end,
            Some(crate::screen::GridAnchor { abs_row: 3, col: 0 })
        );
    }
}
