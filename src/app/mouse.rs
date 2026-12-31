use crate::app::app::{DraggingSeparator, DraggingTab, WindowState};
use crate::app::split::SplitDirection;
use crate::app::tab::TabBarHitResult;
use crate::window::event::{ElementState, ModifiersState, MouseButton};

#[inline(always)]
fn pane_cell_coords(
    pane_rect: &crate::app::split::PaneRect,
    mouse_x: f64,
    mouse_y: f64,
) -> (usize, usize) {
    let cw = pane_rect.cell_width as f64;
    let ch = pane_rect.cell_height as f64;
    let px = (pane_rect.x + pane_rect.padding_x) as f64;
    let py = (pane_rect.y + pane_rect.padding_y) as f64;
    let grid_width = pane_rect.cols;
    let grid_height = pane_rect.rows;

    let col_idx = if cw > 0.0 {
        let raw = ((mouse_x - px) / cw).floor() as i64;
        raw.clamp(0, grid_width.saturating_sub(1) as i64) as usize
    } else {
        0
    };
    let row_idx = if ch > 0.0 {
        let raw = ((mouse_y - py) / ch).floor() as i64;
        raw.clamp(0, grid_height.saturating_sub(1) as i64) as usize
    } else {
        0
    };
    (col_idx, row_idx)
}

/// Computes whether `mouse_y` is in the top (`-1`) or bottom (`+1`) selection
/// auto-scroll zone of `pane_rect`, returning `(direction, lines_per_sec)`.
///
/// Includes a small inner edge/corner hot-zone so maximized and fullscreen
/// windows still auto-scroll when the OS clamps the pointer at screen edges.
#[inline]
fn compute_selection_autoscroll(
    pane_rect: &crate::app::split::PaneRect,
    mouse_y: f64,
) -> Option<(i32, f64)> {
    if pane_rect.rows == 0 || pane_rect.cell_height <= 0.0 {
        return None;
    }
    let pane_top = pane_rect.y as f64;
    let pane_bottom = pane_top + pane_rect.height as f64;
    let text_top = pane_top + pane_rect.padding_y as f64;
    let text_bottom = text_top + (pane_rect.rows as f64) * (pane_rect.cell_height as f64);

    let edge_margin = if pane_rect.height > 32.0 {
        (pane_rect.cell_height as f64 * 0.35).clamp(4.0, 10.0)
    } else {
        0.0
    };
    let top_trigger = text_top.max(pane_top + edge_margin);
    let bottom_trigger = text_bottom.min(pane_bottom - edge_margin);

    if top_trigger >= bottom_trigger {
        return None;
    }

    let overshoot = if mouse_y < top_trigger {
        Some((-1, top_trigger - mouse_y))
    } else if mouse_y >= bottom_trigger {
        Some((1, mouse_y - bottom_trigger))
    } else {
        None
    };

    overshoot.map(|(dir, dist)| {
        let speed = (18.0 + dist * 2.5).min(180.0);
        (dir, speed)
    })
}

#[inline(always)]
fn pane_coords_if_in_text(
    pane_rect: &crate::app::split::PaneRect,
    mouse_x: f64,
    mouse_y: f64,
) -> Option<(usize, usize)> {
    let cw = pane_rect.cell_width as f64;
    let ch = pane_rect.cell_height as f64;
    if cw <= 0.0 || ch <= 0.0 {
        return None;
    }
    let px = (pane_rect.x + pane_rect.padding_x) as f64;
    let py = (pane_rect.y + pane_rect.padding_y) as f64;
    let max_w = cw * (pane_rect.cols as f64);
    let max_h = ch * (pane_rect.rows as f64);

    let rel_x = mouse_x - px;
    let rel_y = mouse_y - py;

    if rel_x >= 0.0 && rel_x < max_w && rel_y >= 0.0 && rel_y < max_h {
        let col = (rel_x / cw).floor() as usize;
        let row = (rel_y / ch).floor() as usize;
        Some((
            col.min(pane_rect.cols.saturating_sub(1)),
            row.min(pane_rect.rows.saturating_sub(1)),
        ))
    } else {
        None
    }
}

#[inline(always)]
fn apply_mouse_modifiers(btn: u8, modifiers: ModifiersState) -> usize {
    let mut btn_code = btn as usize;
    if modifiers.shift_key() {
        btn_code += 4;
    }
    if modifiers.alt_key() {
        btn_code += 8;
    }
    if modifiers.control_key() {
        btn_code += 16;
    }
    btn_code
}

#[derive(Debug, Clone, Copy, Default)]
struct MouseProtocol {
    sgr: bool,
    utf8: bool,
    pixel: bool,
}

#[inline(always)]
fn pane_pixel_coords(
    pane_rect: &crate::app::split::PaneRect,
    mouse_x: f64,
    mouse_y: f64,
) -> (usize, usize) {
    let px = (pane_rect.x + pane_rect.padding_x) as f64;
    let py = (pane_rect.y + pane_rect.padding_y) as f64;
    let x = (mouse_x - px).max(0.0) as usize;
    let y = (mouse_y - py).max(0.0) as usize;
    (x, y)
}

#[inline]
fn format_usize_into(mut n: usize, buf: &mut [u8]) -> usize {
    if n == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut temp = [0u8; 20];
    let mut i = 0;
    while n > 0 {
        temp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        i += 1;
    }
    for j in 0..i {
        buf[j] = temp[i - 1 - j];
    }
    i
}

#[inline]
fn format_mouse_report(
    proto: MouseProtocol,
    btn_code: usize,
    col_idx: usize,
    row_idx: usize,
    pixel_x: usize,
    pixel_y: usize,
    is_release: bool,
    buf: &mut [u8; 64],
) -> usize {
    if proto.pixel || proto.sgr {
        let suffix = if is_release { b'm' } else { b'M' };
        let (x_coord, y_coord) = if proto.pixel {
            (pixel_x.saturating_add(1), pixel_y.saturating_add(1))
        } else {
            (col_idx.saturating_add(1), row_idx.saturating_add(1))
        };
        buf[0] = 0x1b;
        buf[1] = b'[';
        buf[2] = b'<';
        let mut offset = 3;
        offset += format_usize_into(btn_code, &mut buf[offset..]);
        buf[offset] = b';';
        offset += 1;
        offset += format_usize_into(x_coord, &mut buf[offset..]);
        buf[offset] = b';';
        offset += 1;
        offset += format_usize_into(y_coord, &mut buf[offset..]);
        buf[offset] = suffix;
        offset + 1
    } else if proto.utf8 {
        let cb = if is_release {
            35
        } else {
            32usize.saturating_add(btn_code)
        };
        let cx = 32usize.saturating_add(col_idx).saturating_add(1);
        let cy = 32usize.saturating_add(row_idx).saturating_add(1);
        if let (Some(cb_char), Some(cx_char), Some(cy_char)) = (
            char::from_u32(cb as u32),
            char::from_u32(cx as u32),
            char::from_u32(cy as u32),
        ) {
            let mut offset = 0;
            buf[offset..offset + 3].copy_from_slice(b"\x1b[M");
            offset += 3;
            offset += cb_char.encode_utf8(&mut buf[offset..]).len();
            offset += cx_char.encode_utf8(&mut buf[offset..]).len();
            offset += cy_char.encode_utf8(&mut buf[offset..]).len();
            offset
        } else {
            0
        }
    } else {
        let cb = if is_release { 32 + 3 } else { 32 + btn_code };
        let cx = 32 + col_idx + 1;
        let cy = 32 + row_idx + 1;
        if cb <= 255 && cx <= 255 && cy <= 255 {
            buf[0] = 0x1b;
            buf[1] = b'[';
            buf[2] = b'M';
            buf[3] = cb as u8;
            buf[4] = cx as u8;
            buf[5] = cy as u8;
            6
        } else {
            0
        }
    }
}

fn send_mouse_report(
    ws: &WindowState,
    pane_id: u64,
    proto: MouseProtocol,
    btn_code: usize,
    col_idx: usize,
    row_idx: usize,
    pixel_x: usize,
    pixel_y: usize,
    is_release: bool,
) {
    let mut buf = [0u8; 64];
    let written = format_mouse_report(
        proto, btn_code, col_idx, row_idx, pixel_x, pixel_y, is_release, &mut buf,
    );
    if written > 0 {
        ws.write_to_pane(pane_id, buf[..written].to_vec());
    }
}

impl WindowState {
    #[inline]
    fn reset_selection_autoscroll(&mut self) {
        self.selection_autoscroll_last_tick = None;
        self.selection_autoscroll_accum = 0.0;
    }

    /// Advances selection auto-scrolling when dragging text near or past the
    /// top/bottom edges or corners of the active pane.
    ///
    /// Returns the next wake deadline (~60Hz) only while actively auto-scrolling,
    /// keeping idle CPU usage at zero.
    pub fn tick_selection_autoscroll(
        &mut self,
        now: std::time::Instant,
        modifiers: ModifiersState,
    ) -> Option<std::time::Instant> {
        if !self.is_mouse_down
            || self.last_mouse_button != 0
            || self.dragging_separator.is_some()
            || self.dragging_tab.is_some()
            || self.tabs.is_empty()
        {
            self.reset_selection_autoscroll();
            return None;
        }

        let drag_pane_id = match self.mouse_down_pane_id {
            Some(id) => id,
            None => {
                self.reset_selection_autoscroll();
                return None;
            }
        };

        let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
        let pane_rect = match pane_rects.iter().find(|r| r.pane_id == drag_pane_id).copied() {
            Some(r) => r,
            None => {
                self.reset_selection_autoscroll();
                return None;
            }
        };

        let (dir, lines_per_sec) = match compute_selection_autoscroll(&pane_rect, self.mouse_y) {
            Some(v) => v,
            None => {
                self.reset_selection_autoscroll();
                return None;
            }
        };

        let (col_idx, _) = pane_cell_coords(&pane_rect, self.mouse_x, self.mouse_y);
        let mouse_y = self.mouse_y;
        let mut can_scroll = false;

        {
            let tab = self.active_tab();
            if let Some(pane) = tab.tree.find_pane(drag_pane_id) {
                let reporting_motion = (pane.terminal.mouse_mode == 1002
                    || pane.terminal.mouse_mode == 1003)
                    && !modifiers.shift_key();
                let active_grid = pane.terminal.active_grid();
                let history_len = active_grid.scrollback.len();
                if !reporting_motion && active_grid.selection.active && history_len > 0 {
                    can_scroll = (dir < 0 && active_grid.scroll_offset < history_len)
                        || (dir > 0 && active_grid.scroll_offset > 0);
                }
            }
        }

        if !can_scroll {
            self.reset_selection_autoscroll();
            return None;
        }

        if let Some(last_tick) = self.selection_autoscroll_last_tick {
            let dt = now.saturating_duration_since(last_tick).as_secs_f64();
            self.selection_autoscroll_accum += dt * lines_per_sec;
        } else {
            // Immediate 1-line step on entering the edge/corner zone for crisp response.
            self.selection_autoscroll_accum = 1.0;
        }
        self.selection_autoscroll_last_tick = Some(now);

        let steps = self.selection_autoscroll_accum.floor() as usize;
        if steps > 0 {
            self.selection_autoscroll_accum -= steps as f64;
            let tab = self.active_tab_mut();
            if let Some(pane) = tab.tree.find_pane_mut(drag_pane_id) {
                let active_grid = pane.terminal.active_grid_mut();
                let history_len = active_grid.scrollback.len();
                let prev_offset = active_grid.scroll_offset;
                if dir < 0 {
                    active_grid.scroll_offset =
                        active_grid.scroll_offset.saturating_add(steps).min(history_len);
                } else {
                    active_grid.scroll_offset = active_grid.scroll_offset.saturating_sub(steps);
                }

                if active_grid.scroll_offset != prev_offset {
                    pane.smooth_scroll.reset();
                    let abs_y = pane.visual_row_to_abs(mouse_y, &pane_rect);
                    pane.terminal
                        .active_grid_mut()
                        .selection
                        .update_selection(col_idx, abs_y);
                    pane.terminal.active_grid_mut().damage.mark_all();
                    self.needs_redraw = true;
                }
            }
        }

        Some(now + std::time::Duration::from_millis(16))
    }

    fn confirm_dialog_layout(&self) -> Option<crate::renderer::ConfirmDialogLayout> {
        let (pad_x, pad_y) = self.terminal_padding_px();
        crate::renderer::ConfirmDialogLayout::compute(
            self.window.width(),
            self.window.height(),
            self.renderer.tab_glyph_cache.cell_width,
            self.renderer.tab_glyph_cache.cell_height,
            self.window.csd_title_bar_height(),
            self.banner_height() as u32,
            pad_x,
            pad_y,
        )
    }

    pub fn handle_cursor_moved(&mut self, position: (f64, f64), modifiers: ModifiersState) {
        if self.tabs.is_empty() || self.should_close {
            return;
        }
        self.mark_interaction();
        let position_changed = (position.0 - self.mouse_x).abs() > f64::EPSILON
            || (position.1 - self.mouse_y).abs() > f64::EPSILON;
        self.mouse_x = position.0;
        self.mouse_y = position.1;
        if position_changed {
            self.unhide_mouse();
        }

        // ── 1. Separator Dragging ────────────────────────────────────────────
        if let Some(dragging) = self.dragging_separator {
            if self.is_mouse_down {
                let ratio = match dragging.direction {
                    SplitDirection::Horizontal => {
                        let rel_y = (self.mouse_y as f32) - dragging.bounds_y;
                        (rel_y / dragging.bounds_h.max(1.0)).clamp(0.05, 0.95)
                    }
                    SplitDirection::Vertical => {
                        let rel_x = (self.mouse_x as f32) - dragging.bounds_x;
                        (rel_x / dragging.bounds_w.max(1.0)).clamp(0.05, 0.95)
                    }
                };
                let tab = self.active_tab_mut();
                if tab.tree.set_split_ratio(dragging.split_id, ratio) {
                    let now = std::time::Instant::now();
                    self.last_resize_instant = now;
                    self.sync_active_tab_layout();
                    self.last_separator_drag_sync = Some(now);
                    self.needs_redraw = true;
                    self.content_dirty = true;
                } else {
                    self.dragging_separator = None;
                    self.last_separator_drag_sync = None;
                }
                return;
            } else {
                self.dragging_separator = None;
                self.last_separator_drag_sync = None;
            }
        }

        // ── 1.5 Tab Dragging ─────────────────────────────────────────────────
        if let Some(mut dragging) = self.dragging_tab {
            if self.is_mouse_down && dragging.current_index < self.tabs.len() {
                let tab_count = self.tabs.len();
                if tab_count > 1 {
                    let drag_distance = ((self.mouse_x as f32) - dragging.start_x).abs();
                    if drag_distance > 6.0 {
                        dragging.has_dragged = true;
                    }

                    if dragging.has_dragged {
                        self.last_resize_instant = std::time::Instant::now();
                        let win_w = self.window.width() as f32;
                        let tab_w = self.tab_bar.tab_width(win_w, tab_count);
                        if tab_w > 0.0 {
                            // Target slot based on the dragged tab's midpoint:
                            // guarantees natural, symmetric swap thresholds regardless of click offset.
                            let dragged_center_x =
                                (self.mouse_x as f32) - dragging.offset_in_tab + (tab_w * 0.5);
                            let target_slot = (dragged_center_x / tab_w).floor() as isize;
                            let target_index =
                                target_slot.clamp(0, (tab_count - 1) as isize) as usize;

                            if target_index != dragging.current_index {
                                self.move_tab(dragging.current_index, target_index);
                                dragging.current_index = target_index;
                            }
                        }
                    }
                }

                if self
                    .tab_bar
                    .set_hover(Some(dragging.current_index), None, false)
                {
                    self.tab_bar_dirty = true;
                    self.needs_redraw = true;
                }
                self.dragging_tab = Some(dragging);
                self.set_cursor_cached(crate::window::event::CursorIcon::Pointer);
                return;
            } else {
                self.dragging_tab = None;
            }
        }

        if self.tabs.is_empty() {
            return;
        }

        let (pane_rects, sep_rects) = self.recalculate_panes_layout(self.active_tab_index);

        // ── 2. Pane Mouse Dragging (Active Selection or App Mouse Drag) ──────
        if self.is_mouse_down
            && let Some(drag_pane_id) = self.mouse_down_pane_id
            && let Some(pane_rect) = pane_rects
                .iter()
                .find(|r| r.pane_id == drag_pane_id)
                .copied()
        {
            let (col_idx, row_idx) = pane_cell_coords(&pane_rect, self.mouse_x, self.mouse_y);

            if self.last_mouse_pane_id != Some(drag_pane_id)
                || (col_idx, row_idx) != self.last_mouse_cell
            {
                self.last_mouse_pane_id = Some(drag_pane_id);
                self.last_mouse_cell = (col_idx, row_idx);

                let (mouse_mode, mouse_proto, _pty_master) = {
                    let tab = self.active_tab();
                    if let Some(pane) = tab.tree.find_pane(drag_pane_id) {
                        (
                            pane.terminal.mouse_mode,
                            MouseProtocol {
                                sgr: pane.terminal.mouse_sgr,
                                utf8: pane.terminal.mouse_utf8,
                                pixel: pane.terminal.mouse_pixel,
                            },
                            Some(pane.pty_master.clone()),
                        )
                    } else {
                        (
                            0,
                            MouseProtocol {
                                sgr: false,
                                utf8: false,
                                pixel: false,
                            },
                            None,
                        )
                    }
                };

                let should_report_motion =
                    (mouse_mode == 1003 || mouse_mode == 1002) && !modifiers.shift_key();

                if should_report_motion {
                    self.set_cursor_cached(crate::window::event::CursorIcon::Default);
                    if _pty_master.is_some() {
                        let btn_code =
                            apply_mouse_modifiers(32 + self.last_mouse_button, modifiers);
                        let (pixel_x, pixel_y) =
                            pane_pixel_coords(&pane_rect, self.mouse_x, self.mouse_y);
                        send_mouse_report(
                            self,
                            pane_rect.pane_id,
                            mouse_proto,
                            btn_code,
                            col_idx,
                            row_idx,
                            pixel_x,
                            pixel_y,
                            false,
                        );
                    }
                } else {
                    self.set_cursor_cached(crate::window::event::CursorIcon::Text);
                    let mouse_y = self.mouse_y;
                    let tab = self.active_tab_mut();
                    if let Some(pane) = tab.tree.find_pane_mut(drag_pane_id) {
                        if pane.terminal.active_grid().selection.active {
                            let abs_y = pane.visual_row_to_abs(mouse_y, &pane_rect);
                            pane.terminal
                                .active_grid_mut()
                                .selection
                                .update_selection(col_idx, abs_y);
                            self.needs_redraw = true;
                        }
                    }
                }
            }
            return;
        }

        if self.window.uses_csd() && !self.is_mouse_down {
            let win_state = self.window.csd_window_state();
            if !win_state.is_maximized() && !win_state.is_fullscreen() {
                let win_size = self.window.inner_size();
                let scale = self.window.scale_factor() as f32;
                let border_thickness = 5.0f32 * scale;
                let outer_pad = if win_state.show_drop_shadow() {
                    4.0f32 * scale
                } else {
                    0.0
                };
                if let Some(edge) = crate::window::csd::detect_resize_edge_with_outer_pad(
                    self.mouse_x as f32,
                    self.mouse_y as f32,
                    win_size.width,
                    win_size.height,
                    border_thickness,
                    outer_pad,
                ) {
                    let cursor = match edge {
                        crate::window::WindowResizeEdge::Left
                        | crate::window::WindowResizeEdge::Right => {
                            crate::window::event::CursorIcon::ColResize
                        }
                        crate::window::WindowResizeEdge::Top
                        | crate::window::WindowResizeEdge::Bottom => {
                            crate::window::event::CursorIcon::RowResize
                        }
                        crate::window::WindowResizeEdge::TopLeft => {
                            crate::window::event::CursorIcon::NwResize
                        }
                        crate::window::WindowResizeEdge::TopRight => {
                            crate::window::event::CursorIcon::NeResize
                        }
                        crate::window::WindowResizeEdge::BottomLeft => {
                            crate::window::event::CursorIcon::SwResize
                        }
                        crate::window::WindowResizeEdge::BottomRight => {
                            crate::window::event::CursorIcon::SeResize
                        }
                    };
                    self.set_cursor_cached(cursor);
                    return;
                }
            }
        }

        let csd_h = self.window.csd_title_bar_height() as f64;
        if csd_h > 0.0 && self.mouse_y < csd_h {
            let win_w = self.window.width();
            let hit = self.csd_button_layout.hit_test_with_metrics(
                self.mouse_x as f32,
                self.mouse_y as f32,
                win_w,
                &self.csd_metrics,
            );
            if hit != self.hovered_csd_button {
                self.hovered_csd_button = hit;
                self.needs_redraw = true;
            }

            if self.tab_bar.clear_hover() {
                self.tab_bar_dirty = true;
                self.needs_redraw = true;
            }
            self.set_cursor_cached(crate::window::event::CursorIcon::Default);
            if self.hovered_separator.is_some() {
                self.hovered_separator = None;
                self.needs_redraw = true;
            }
            return;
        } else if self.hovered_csd_button.is_some() {
            self.hovered_csd_button = None;
            self.needs_redraw = true;
        }

        if self.confirm_exit_dialog.is_some() {
            let (hover_yes, hover_no) = if let Some(l) = self.confirm_dialog_layout() {
                (
                    crate::renderer::ConfirmDialogLayout::rect_contains(
                        l.yes_rect,
                        self.mouse_x,
                        self.mouse_y,
                    ),
                    crate::renderer::ConfirmDialogLayout::rect_contains(
                        l.no_rect,
                        self.mouse_x,
                        self.mouse_y,
                    ),
                )
            } else {
                (false, false)
            };

            if let Some(ref mut dlg) = self.confirm_exit_dialog {
                if dlg.hovered_yes != hover_yes || dlg.hovered_no != hover_no {
                    dlg.hovered_yes = hover_yes;
                    dlg.hovered_no = hover_no;
                    self.needs_redraw = true;
                }
            }
            if hover_yes || hover_no {
                self.set_cursor_cached(crate::window::event::CursorIcon::Pointer);
            } else {
                self.set_cursor_cached(crate::window::event::CursorIcon::Default);
            }
            return;
        }

        let tab_bar_h = self.tab_bar_height() as f64;

        // ── 3. Tab Bar Hover & Hit-Testing (When not dragging) ───────────────
        if tab_bar_h > 0.0 && self.mouse_y >= csd_h && self.mouse_y < csd_h + tab_bar_h {
            let win_w = self.window.width() as f32;
            let hit = self.tab_bar.hit_test(
                self.mouse_x as f32,
                (self.mouse_y - csd_h) as f32,
                win_w,
                self.base_cell_height,
                self.tabs.len(),
            );

            let (hover_tab, hover_close, hover_new, cursor) = match hit {
                TabBarHitResult::Tab(idx) => (
                    Some(idx),
                    None,
                    false,
                    crate::window::event::CursorIcon::Pointer,
                ),
                TabBarHitResult::CloseTab(idx) => (
                    Some(idx),
                    Some(idx),
                    false,
                    crate::window::event::CursorIcon::Pointer,
                ),
                TabBarHitResult::NewTab => {
                    (None, None, true, crate::window::event::CursorIcon::Pointer)
                }
                _ => (None, None, false, crate::window::event::CursorIcon::Default),
            };

            if self.tab_bar.set_hover(hover_tab, hover_close, hover_new) {
                self.tab_bar_dirty = true;
                self.needs_redraw = true;
            }
            self.set_cursor_cached(cursor);
            return;
        } else if self.tab_bar.clear_hover() {
            self.tab_bar_dirty = true;
            self.needs_redraw = true;
        }

        let banner_h = self.banner_height() as f64;
        let win_h = self.window.height() as f64;
        if banner_h > 0.0 && self.mouse_y >= win_h - banner_h {
            let win_w = self.window.width() as f64;
            let is_close_hover = self.mouse_x >= win_w - 45.0;
            if let Some(ref mut b) = self.banner {
                if b.dismiss_hovered != is_close_hover {
                    b.dismiss_hovered = is_close_hover;
                    self.needs_redraw = true;
                }
            }
            if is_close_hover {
                self.set_cursor_cached(crate::window::event::CursorIcon::Pointer);
            }
            return;
        } else if let Some(ref mut b) = self.banner {
            if b.dismiss_hovered {
                b.dismiss_hovered = false;
                self.needs_redraw = true;
            }
        }

        if let Some((box_x, box_y, box_w, box_h)) = self.search_overlay_rect_with_panes(&pane_rects)
        {
            if self.mouse_x >= box_x
                && self.mouse_x < box_x + box_w
                && self.mouse_y >= box_y
                && self.mouse_y < box_y + box_h
            {
                let is_close_hover = self.mouse_x >= (box_x + box_w - 45.0);
                if is_close_hover {
                    self.set_cursor_cached(crate::window::event::CursorIcon::Pointer);
                } else {
                    self.set_cursor_cached(crate::window::event::CursorIcon::Text);
                }
                return;
            }
        }

        // ── 4. Separator Hover Hit-testing (When not dragging) ───────────────
        let mut hit_sep = None;
        for sep in &sep_rects {
            if sep.contains(self.mouse_x as f32, self.mouse_y as f32) {
                hit_sep = Some(*sep);
                break;
            }
        }

        if let Some(sep) = hit_sep {
            if self.hovered_separator != Some(sep.split_id) {
                self.hovered_separator = Some(sep.split_id);
                self.needs_redraw = true;
            }
            match sep.direction {
                SplitDirection::Horizontal => {
                    self.set_cursor_cached(crate::window::event::CursorIcon::RowResize)
                }
                SplitDirection::Vertical => {
                    self.set_cursor_cached(crate::window::event::CursorIcon::ColResize)
                }
            }
            return;
        } else if self.hovered_separator.is_some() {
            self.hovered_separator = None;
            self.needs_redraw = true;
        }

        // ── 5. Pane Hover (When not dragging) ────────────────────────────────
        let hit_pane_rect = pane_rects
            .iter()
            .find(|r| r.contains(self.mouse_x as f32, self.mouse_y as f32))
            .copied();

        if let Some(pane_rect) = hit_pane_rect {
            let Some((col_idx, row_idx)) =
                pane_coords_if_in_text(&pane_rect, self.mouse_x, self.mouse_y)
            else {
                self.set_cursor_cached(crate::window::event::CursorIcon::Default);
                return;
            };

            if self.last_mouse_pane_id != Some(pane_rect.pane_id)
                || (col_idx, row_idx) != self.last_mouse_cell
            {
                self.last_mouse_pane_id = Some(pane_rect.pane_id);
                self.last_mouse_cell = (col_idx, row_idx);

                let (mouse_mode, mouse_proto, is_link, pty_master) = {
                    let tab = self.active_tab();
                    if let Some(pane) = tab.tree.find_pane(pane_rect.pane_id) {
                        let mouse_mode = pane.terminal.mouse_mode;
                        let mouse_proto = MouseProtocol {
                            sgr: pane.terminal.mouse_sgr,
                            utf8: pane.terminal.mouse_utf8,
                            pixel: pane.terminal.mouse_pixel,
                        };

                        let is_link = if mouse_mode == 0
                            || modifiers.shift_key()
                            || modifiers.control_key()
                        {
                            let y_offset = pane.visual_row_to_abs(self.mouse_y, &pane_rect);
                            pane.terminal.active_grid().has_url_at(col_idx, y_offset)
                        } else {
                            false
                        };
                        (
                            Some(mouse_mode),
                            Some(mouse_proto),
                            is_link,
                            Some(pane.pty_master.clone()),
                        )
                    } else {
                        (None, None, false, None)
                    }
                };

                if let (Some(mouse_mode), Some(mouse_proto), Some(_pty_master)) =
                    (mouse_mode, mouse_proto, pty_master)
                {
                    if mouse_mode == 0 || modifiers.shift_key() || modifiers.control_key() {
                        if is_link {
                            self.set_cursor_cached(crate::window::event::CursorIcon::Pointer);
                        } else {
                            self.set_cursor_cached(crate::window::event::CursorIcon::Text);
                        }
                    } else {
                        self.set_cursor_cached(crate::window::event::CursorIcon::Default);
                    }

                    let should_report_motion = mouse_mode == 1003 && !modifiers.shift_key();

                    if should_report_motion {
                        let (pixel_x, pixel_y) =
                            pane_pixel_coords(&pane_rect, self.mouse_x, self.mouse_y);
                        send_mouse_report(
                            self,
                            pane_rect.pane_id,
                            mouse_proto,
                            35,
                            col_idx,
                            row_idx,
                            pixel_x,
                            pixel_y,
                            false,
                        );
                    }
                }
            }
        } else {
            self.set_cursor_cached(crate::window::event::CursorIcon::Default);
        }
    }

    pub fn handle_mouse_wheel(&mut self, delta_y: f32, modifiers: ModifiersState) -> bool {
        if self.tabs.is_empty() || self.should_close {
            return false;
        }
        self.mark_interaction();
        self.unhide_mouse();

        if !delta_y.is_finite() {
            return false;
        }

        // Direction reversal resets accumulator so user feels immediate responsiveness
        if !self.scroll_accumulator.is_finite()
            || (self.scroll_accumulator > 0.0 && delta_y < 0.0)
            || (self.scroll_accumulator < 0.0 && delta_y > 0.0)
        {
            self.scroll_accumulator = 0.0;
        }

        self.scroll_accumulator += delta_y as f64;

        if self.scroll_accumulator.abs() < 1.0 {
            return false;
        }

        let notches = self.scroll_accumulator.trunc().clamp(-1000.0, 1000.0) as i32;
        self.scroll_accumulator -= notches as f64;
        if self.scroll_accumulator.abs() >= 1000.0 {
            self.scroll_accumulator = 0.0;
        }

        if notches != 0 {
            // Ctrl + Mouse Wheel zoom in/out
            if modifiers.control_key() {
                let active_size = self.active_pane().font_size;
                let step = if active_size >= 64.0 {
                    4.0
                } else if active_size >= 32.0 {
                    2.0
                } else {
                    1.0
                };
                let new_size = active_size + (notches as f32) * step;
                self.set_font_size(new_size);
                return false;
            }

            let csd_h = self.window.csd_title_bar_height() as f64;
            if csd_h > 0.0 && self.mouse_y < csd_h {
                return false;
            }

            if self.confirm_exit_dialog.is_some() {
                return false;
            }

            let tab_bar_h = self.tab_bar_height() as f64;

            // Scroll over tab bar switches tabs
            if tab_bar_h > 0.0 && self.mouse_y >= csd_h && self.mouse_y < csd_h + tab_bar_h {
                if notches > 0 {
                    self.prev_tab();
                } else {
                    self.next_tab();
                }
                return false;
            }

            let banner_h = self.banner_height() as f64;
            let win_h = self.window.height() as f64;
            if banner_h > 0.0 && self.mouse_y >= win_h - banner_h {
                return false;
            }

            let search_h = self.search_height() as f64;
            if search_h > 0.0
                && self.mouse_y >= (win_h - banner_h - search_h).max(0.0)
                && self.mouse_y < win_h - banner_h
            {
                return false;
            }

            if self.tabs.is_empty() {
                return false;
            }

            let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
            let hit_pane_rect = pane_rects
                .iter()
                .find(|r| r.contains(self.mouse_x as f32, self.mouse_y as f32))
                .copied()
                .or_else(|| pane_rects.first().copied());

            if let Some(pane_rect) = hit_pane_rect {
                let (col_idx, row_idx) = pane_cell_coords(&pane_rect, self.mouse_x, self.mouse_y);

                let tab = self.active_tab();
                if let Some(pane) = tab.tree.find_pane(pane_rect.pane_id) {
                    if pane.terminal.mouse_mode > 0 {
                        let btn = if notches > 0 { 64 } else { 65 };
                        let proto = MouseProtocol {
                            sgr: pane.terminal.mouse_sgr,
                            utf8: pane.terminal.mouse_utf8,
                            pixel: pane.terminal.mouse_pixel,
                        };
                        let (pixel_x, pixel_y) =
                            pane_pixel_coords(&pane_rect, self.mouse_x, self.mouse_y);
                        for _ in 0..notches.abs() {
                            send_mouse_report(
                                self,
                                pane_rect.pane_id,
                                proto,
                                btn,
                                col_idx,
                                row_idx,
                                pixel_x,
                                pixel_y,
                                false,
                            );
                        }
                        return true;
                    } else if pane.terminal.is_alt_screen {
                        let key_seq: &[u8] = if notches > 0 {
                            if pane.terminal.cursor_keys_mode {
                                b"\x1bOA"
                            } else {
                                b"\x1b[A"
                            }
                        } else if pane.terminal.cursor_keys_mode {
                            b"\x1bOB"
                        } else {
                            b"\x1b[B"
                        };
                        for _ in 0..notches.abs() {
                            self.write_to_pane(pane_rect.pane_id, key_seq.to_vec());
                        }
                        return true;
                    } else {
                        let lines = (notches as f64 * self.scroll_multiplier).round() as i32;
                        let cell_h_f = pane_rect.cell_height.max(1.0);
                        let max_anim_px = (pane_rect.rows.max(1) as f32) * cell_h_f;
                        let smooth_enabled = self.smooth_scroll_enabled;
                        let frame_dur = self.frame_duration();
                        let tab_mut = self.active_tab_mut();
                        if let Some(pane_mut) = tab_mut.tree.find_pane_mut(pane_rect.pane_id) {
                            let active_grid = pane_mut.terminal.active_grid_mut();
                            let history_len = active_grid.scrollback.len();
                            let prev_offset = active_grid.scroll_offset;
                            if lines > 0 {
                                active_grid.scroll_offset =
                                    (active_grid.scroll_offset + lines as usize).min(history_len);
                            } else if lines < 0 {
                                active_grid.scroll_offset = active_grid
                                    .scroll_offset
                                    .saturating_sub(lines.unsigned_abs() as usize);
                            }
                            let actual_delta =
                                active_grid.scroll_offset as isize - prev_offset as isize;
                            if active_grid.scroll_offset == 0
                                || active_grid.scroll_offset == history_len
                            {
                                pane_mut.smooth_scroll.subpixel_px = 0.0;
                            }
                            if actual_delta != 0 {
                                pane_mut.active_command_nav_id = None;
                            }
                            if smooth_enabled && actual_delta != 0 {
                                pane_mut.smooth_scroll.anim_offset_px =
                                    (pane_mut.smooth_scroll.anim_offset_px
                                        - (actual_delta as f32) * cell_h_f)
                                        .clamp(-max_anim_px, max_anim_px);
                                if pane_mut.smooth_scroll.last_tick.is_none() {
                                    pane_mut.smooth_scroll.last_tick =
                                        Some(std::time::Instant::now() - frame_dur);
                                }
                            } else if actual_delta != 0 {
                                pane_mut.smooth_scroll.reset();
                                active_grid.damage.mark_all();
                            }
                            self.needs_redraw = true;
                        }
                        return false;
                    }
                }
            }
        }
        false
    }

    /// Handles continuous pixel-level touchpad scrolling from Wayland `Axis` events.
    /// Routes to discrete notch handling for alt-screen, mouse reporting, zoom, and UI bars;
    /// applies 1:1 sub-pixel smooth scrolling directly to normal terminal scrollback.
    pub fn handle_touchpad_scroll(&mut self, delta_px: f32, modifiers: ModifiersState) -> bool {
        if self.tabs.is_empty() || self.should_close || !delta_px.is_finite() || delta_px == 0.0 {
            return false;
        }
        self.mark_interaction();
        self.unhide_mouse();

        if !self.smooth_scroll_enabled || modifiers.control_key() {
            return self.handle_mouse_wheel(delta_px / 15.0, modifiers);
        }

        let csd_h = self.window.csd_title_bar_height() as f64;
        if csd_h > 0.0 && self.mouse_y < csd_h {
            return false;
        }
        if self.confirm_exit_dialog.is_some() {
            return false;
        }
        let tab_bar_h = self.tab_bar_height() as f64;
        if tab_bar_h > 0.0 && self.mouse_y >= csd_h && self.mouse_y < csd_h + tab_bar_h {
            return self.handle_mouse_wheel(delta_px / 15.0, modifiers);
        }
        let banner_h = self.banner_height() as f64;
        let win_h = self.window.height() as f64;
        if banner_h > 0.0 && self.mouse_y >= win_h - banner_h {
            return false;
        }
        let search_h = self.search_height() as f64;
        if search_h > 0.0
            && self.mouse_y >= (win_h - banner_h - search_h).max(0.0)
            && self.mouse_y < win_h - banner_h
        {
            return false;
        }

        let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
        let hit_pane_rect = pane_rects
            .iter()
            .find(|r| r.contains(self.mouse_x as f32, self.mouse_y as f32))
            .copied()
            .or_else(|| pane_rects.first().copied());

        let Some(pane_rect) = hit_pane_rect else {
            return false;
        };

        let use_discrete = {
            let tab = self.active_tab();
            tab.tree
                .find_pane(pane_rect.pane_id)
                .is_some_and(|p| p.terminal.mouse_mode > 0 || p.terminal.is_alt_screen)
        };
        if use_discrete {
            return self.handle_mouse_wheel(delta_px / 15.0, modifiers);
        }

        let ch = pane_rect.cell_height.max(1.0) as f64;
        let sensitivity = (self.scroll_multiplier / 5.0).clamp(0.2, 4.0);
        let scaled_px = (delta_px as f64) * sensitivity;

        let tab_mut = self.active_tab_mut();
        if let Some(pane_mut) = tab_mut.tree.find_pane_mut(pane_rect.pane_id) {
            let active_grid = pane_mut.terminal.active_grid_mut();
            let history_len = active_grid.scrollback.len();
            if history_len == 0 {
                pane_mut.smooth_scroll.reset();
                return false;
            }
            let max_px = (history_len as f64) * ch;
            let current_px = (active_grid.scroll_offset as f64) * ch
                + (pane_mut.smooth_scroll.subpixel_px as f64);
            let new_px = (current_px + scaled_px).clamp(0.0, max_px);
            let new_lines = (new_px / ch).floor() as usize;
            let new_sub = (new_px - (new_lines as f64) * ch) as f32;

            active_grid.scroll_offset = new_lines.min(history_len);
            pane_mut.active_command_nav_id = None;
            pane_mut.smooth_scroll.subpixel_px = if active_grid.scroll_offset >= history_len {
                0.0
            } else {
                new_sub.clamp(0.0, (ch as f32 - 0.01).max(0.0))
            };
            pane_mut.smooth_scroll.anim_offset_px = 0.0;
            pane_mut.smooth_scroll.last_tick = None;
            self.needs_redraw = true;
        }
        false
    }

    pub fn handle_mouse_input(
        &mut self,
        state: ElementState,
        button: MouseButton,
        modifiers: ModifiersState,
    ) {
        if self.tabs.is_empty() || self.should_close {
            return;
        }
        self.mark_interaction();
        self.unhide_mouse();

        if state == ElementState::Pressed {
            // Check unmaximized/unfullscreen resize edges BEFORE titlebar hit-testing so the top
            // border, top corners, and 4px outer Wayland shadow resize pad match hover cursors.
            if self.window.uses_csd() && button == MouseButton::Left {
                let win_state = self.window.csd_window_state();
                if !win_state.is_maximized() && !win_state.is_fullscreen() {
                    let win_size = self.window.inner_size();
                    let scale = self.window.scale_factor() as f32;
                    let border_thickness = 5.0f32 * scale;
                    let outer_pad = if win_state.show_drop_shadow() {
                        4.0f32 * scale
                    } else {
                        0.0
                    };
                    if let Some(edge) = crate::window::csd::detect_resize_edge_with_outer_pad(
                        self.mouse_x as f32,
                        self.mouse_y as f32,
                        win_size.width,
                        win_size.height,
                        border_thickness,
                        outer_pad,
                    ) {
                        self.last_click_instant = None;
                        self.last_click_target = None;
                        self.window.start_interactive_resize(edge);
                        return;
                    }
                }
            }

            let csd_h = self.window.csd_title_bar_height() as f64;
            if csd_h > 0.0 && self.mouse_y < csd_h {
                if button == MouseButton::Right {
                    self.pressed_csd_button = None;
                    self.last_click_instant = None;
                    self.last_click_target = None;
                    self.window
                        .show_window_menu(self.mouse_x as i32, self.mouse_y as i32);
                    return;
                }
                if button == MouseButton::Left {
                    let win_w = self.window.width();
                    let hit = self.csd_button_layout.hit_test_with_metrics(
                        self.mouse_x as f32,
                        self.mouse_y as f32,
                        win_w,
                        &self.csd_metrics,
                    );
                    if let Some(btn_type) = hit {
                        self.pressed_csd_button = Some(btn_type);
                        self.last_click_instant = None;
                        self.last_click_target = None;
                        self.needs_redraw = true;
                    } else {
                        let now = std::time::Instant::now();
                        let max_dist = 5.0 * self.window.scale_factor();
                        let dx = self.mouse_x - self.last_click_px.0;
                        let dy = self.mouse_y - self.last_click_px.1;
                        let close_enough = dx * dx + dy * dy <= max_dist * max_dist;
                        let is_double_click = self.last_click_instant.is_some_and(|last_time| {
                            self.last_click_target == Some(super::app::ClickTarget::TitleBar)
                                && close_enough
                                && last_time.elapsed().as_millis() < self.double_click_timeout_ms
                        });

                        if is_double_click {
                            self.last_click_instant = None;
                            self.last_click_target = None;
                            self.window.toggle_maximize();
                            self.needs_redraw = true;
                        } else {
                            self.last_click_instant = Some(now);
                            self.last_click_target = Some(super::app::ClickTarget::TitleBar);
                            self.last_click_px = (self.mouse_x, self.mouse_y);
                            self.window.start_interactive_move();
                        }
                    }
                }
                return;
            }

            if self.confirm_exit_dialog.is_some() {
                if button == MouseButton::Left {
                    if let Some(layout) = self.confirm_dialog_layout() {
                        if crate::renderer::ConfirmDialogLayout::rect_contains(
                            layout.yes_rect,
                            self.mouse_x,
                            self.mouse_y,
                        ) {
                            self.confirm_window_close();
                        } else if crate::renderer::ConfirmDialogLayout::rect_contains(
                            layout.no_rect,
                            self.mouse_x,
                            self.mouse_y,
                        ) || !crate::renderer::ConfirmDialogLayout::rect_contains(
                            layout.box_rect,
                            self.mouse_x,
                            self.mouse_y,
                        ) {
                            self.dismiss_confirm_exit_dialog();
                            self.set_cursor_cached(crate::window::event::CursorIcon::Default);
                        }
                    } else {
                        self.dismiss_confirm_exit_dialog();
                        self.set_cursor_cached(crate::window::event::CursorIcon::Default);
                    }
                }
                return;
            }

            let tab_bar_h = self.tab_bar_height() as f64;

            // ── 1. Tab Bar Mouse Clicks ──────────────────────────────────────
            if tab_bar_h > 0.0 && self.mouse_y >= csd_h && self.mouse_y < csd_h + tab_bar_h {
                let win_w = self.window.width() as f32;
                let hit = self.tab_bar.hit_test(
                    self.mouse_x as f32,
                    (self.mouse_y - csd_h) as f32,
                    win_w,
                    self.base_cell_height,
                    self.tabs.len(),
                );

                match hit {
                    TabBarHitResult::Tab(idx) => {
                        if button == MouseButton::Left {
                            self.is_mouse_down = true;
                            self.switch_tab(idx);
                            let win_w = self.window.width() as f32;
                            let tab_w = self.tab_bar.tab_width(win_w, self.tabs.len());
                            let offset_in_tab = if tab_w > 0.0 {
                                ((self.mouse_x as f32) - (idx as f32) * tab_w).clamp(0.0, tab_w)
                            } else {
                                0.0
                            };
                            self.dragging_tab = Some(DraggingTab {
                                current_index: idx,
                                start_x: self.mouse_x as f32,
                                offset_in_tab,
                                has_dragged: false,
                            });
                        } else if button == MouseButton::Middle {
                            if self.close_tab(idx) {
                                self.should_close = true;
                            }
                        }
                    }
                    TabBarHitResult::CloseTab(idx) => {
                        if button == MouseButton::Left || button == MouseButton::Middle {
                            if self.close_tab(idx) {
                                self.should_close = true;
                            }
                        }
                    }
                    TabBarHitResult::NewTab => {
                        if button == MouseButton::Left {
                            self.create_tab(None, None, None, None);
                        }
                    }
                    TabBarHitResult::EmptyArea => {
                        if button == MouseButton::Left {
                            let now = std::time::Instant::now();
                            let is_double_click =
                                self.last_click_instant.is_some_and(|last_time| {
                                    self.last_click_target
                                        == Some(super::app::ClickTarget::TabBarEmpty)
                                        && last_time.elapsed().as_millis()
                                            < self.double_click_timeout_ms
                                });
                            if is_double_click {
                                self.last_click_instant = None;
                                self.last_click_target = None;
                                self.create_tab(None, None, None, None);
                            } else {
                                self.last_click_instant = Some(now);
                                self.last_click_target = Some(super::app::ClickTarget::TabBarEmpty);
                                self.last_click_px = (self.mouse_x, self.mouse_y);
                            }
                        }
                    }
                    TabBarHitResult::None => {}
                }
                return;
            }

            if self.tabs.is_empty() {
                return;
            }

            let (pane_rects, sep_rects) = self.recalculate_panes_layout(self.active_tab_index);

            let banner_h = self.banner_height() as f64;
            let win_h = self.window.height() as f64;
            if banner_h > 0.0 && self.mouse_y >= win_h - banner_h {
                if button == MouseButton::Left {
                    self.banner = None;
                    self.sync_active_tab_layout();
                    self.content_dirty = true;
                    self.needs_redraw = true;
                }
                return;
            }

            if let Some((box_x, box_y, box_w, box_h)) =
                self.search_overlay_rect_with_panes(&pane_rects)
            {
                if self.mouse_x >= box_x
                    && self.mouse_x < box_x + box_w
                    && self.mouse_y >= box_y
                    && self.mouse_y < box_y + box_h
                {
                    if button == MouseButton::Left && self.mouse_x >= (box_x + box_w - 45.0) {
                        self.close_search();
                    }
                    return;
                }
            }

            // ── 2. Separator Clicks & Drag Initiation ────────────────────────
            if button == MouseButton::Left {
                for sep in &sep_rects {
                    if sep.contains(self.mouse_x as f32, self.mouse_y as f32) {
                        self.is_mouse_down = true;
                        self.mouse_down_pane_id = None;
                        self.dragging_separator = Some(DraggingSeparator {
                            split_id: sep.split_id,
                            direction: sep.direction,
                            bounds_x: sep.bounds_x,
                            bounds_y: sep.bounds_y,
                            bounds_w: sep.bounds_w,
                            bounds_h: sep.bounds_h,
                        });
                        self.needs_redraw = true;
                        self.content_dirty = true;
                        return;
                    }
                }
            }

            // ── 3. Pane Clicks & Focus ───────────────────────────────────────
            let hit_pane_rect = pane_rects
                .iter()
                .find(|r| r.contains(self.mouse_x as f32, self.mouse_y as f32))
                .copied()
                .or_else(|| pane_rects.first().copied());

            let pane_rect = match hit_pane_rect {
                Some(r) => r,
                None => return,
            };

            let clicked_pane_id = pane_rect.pane_id;
            self.mouse_down_pane_id = Some(clicked_pane_id);

            // Switch active pane to clicked pane if different
            let tab = self.active_tab_mut();
            if tab.active_pane_id != clicked_pane_id {
                tab.set_active_pane(clicked_pane_id);
                self.sync_active_pane_font_size();
                self.needs_redraw = true;
                self.content_dirty = true;
            }
            self.active_tab_mut().clear_unfocused_selections();

            let (col_idx, row_idx) = pane_cell_coords(&pane_rect, self.mouse_x, self.mouse_y);
            let grid_width = pane_rect.cols;
            let grid_height = pane_rect.rows;

            // Ctrl + Click opens link immediately without needing Shift or app mouse reporting
            if modifiers.control_key()
                && button == MouseButton::Left
                && col_idx < grid_width
                && row_idx < grid_height
            {
                let mouse_y = self.mouse_y;
                let tab = self.active_tab_mut();
                if let Some(pane) = tab.tree.find_pane_mut(clicked_pane_id) {
                    let y_offset = pane.visual_row_to_abs(mouse_y, &pane_rect);
                    let active_grid = pane.terminal.active_grid_mut();

                    if let Some(url) = active_grid.hyperlink_url_at(col_idx, y_offset) {
                        let _ = crate::hyperlink::detector::open(&url);
                        return;
                    }
                }
            }

            let (mouse_mode, mouse_proto, _pty_master) = {
                let pane = match self.active_tab().tree.find_pane(clicked_pane_id) {
                    Some(p) => p,
                    None => return,
                };
                (
                    pane.terminal.mouse_mode,
                    MouseProtocol {
                        sgr: pane.terminal.mouse_sgr,
                        utf8: pane.terminal.mouse_utf8,
                        pixel: pane.terminal.mouse_pixel,
                    },
                    pane.pty_master.clone(),
                )
            };

            let btn_code = match button {
                MouseButton::Left => Some(0),
                MouseButton::Middle => Some(1),
                MouseButton::Right => Some(2),
                _ => None,
            };

            // Application Mouse Reporting
            if mouse_mode > 0 && !modifiers.shift_key() {
                if let Some(btn) = btn_code {
                    self.is_mouse_down = true;
                    self.last_mouse_button = btn;

                    let report_btn = apply_mouse_modifiers(btn, modifiers);
                    let (pixel_x, pixel_y) =
                        pane_pixel_coords(&pane_rect, self.mouse_x, self.mouse_y);
                    send_mouse_report(
                        self,
                        pane_rect.pane_id,
                        mouse_proto,
                        report_btn,
                        col_idx,
                        row_idx,
                        pixel_x,
                        pixel_y,
                        false,
                    );
                }
                return;
            }

            // Terminal Local Mouse Behavior (Selection / URL clicking / Middle-paste)
            match button {
                MouseButton::Left => {
                    self.is_mouse_down = true;
                    self.last_mouse_button = 0;
                    self.reset_selection_autoscroll();
                    if col_idx < grid_width && row_idx < grid_height {
                        let now = std::time::Instant::now();
                        let target = super::app::ClickTarget::Pane {
                            pane_id: clicked_pane_id,
                            col: col_idx,
                            row: row_idx,
                        };
                        let is_double_click = self.last_click_instant.is_some_and(|last_time| {
                            self.last_click_target == Some(target)
                                && last_time.elapsed().as_millis() < self.double_click_timeout_ms
                        });

                        if is_double_click {
                            self.click_count = (self.click_count % 3) + 1;
                        } else {
                            self.click_count = 1;
                        }
                        self.last_click_instant = Some(now);
                        self.last_click_target = Some(target);
                        let click_count = self.click_count;

                        let mouse_y = self.mouse_y;
                        let tab = self.active_tab_mut();
                        if let Some(pane) = tab.tree.find_pane_mut(clicked_pane_id) {
                            let y_offset = pane.visual_row_to_abs(mouse_y, &pane_rect);
                            let active_grid = pane.terminal.active_grid_mut();

                            match click_count {
                                1 => {
                                    if modifiers.shift_key() && active_grid.selection.active {
                                        active_grid.selection.update_selection(col_idx, y_offset);
                                    } else {
                                        active_grid.selection.start_selection(col_idx, y_offset);
                                    }
                                }
                                2 => {
                                    active_grid.select_word_at(col_idx, y_offset);
                                    let text = active_grid.extract_selection_text();
                                    if !text.is_empty() {
                                        crate::clipboard::clipboard::copy(text);
                                    }
                                }
                                3 => {
                                    active_grid.select_line_at(y_offset);
                                    let text = active_grid.extract_selection_text();
                                    if !text.is_empty() {
                                        crate::clipboard::clipboard::copy(text);
                                    }
                                }
                                _ => {}
                            }

                            self.needs_redraw = true;
                        }
                    }
                }
                MouseButton::Middle => {
                    self.is_mouse_down = true;
                    self.last_mouse_button = 1;
                    if self.paste_clipboard() {
                        log::debug!("Velox mouse: paste (Middle Click)");
                    }
                }
                MouseButton::Right => {
                    self.is_mouse_down = true;
                    self.last_mouse_button = 2;
                    let tab = self.active_tab_mut();
                    if let Some(pane) = tab.tree.find_pane_mut(clicked_pane_id) {
                        let active_grid = pane.terminal.active_grid_mut();
                        if active_grid.selection.active {
                            active_grid.selection.active = false;
                            self.needs_redraw = true;
                        }
                    }
                }
                _ => {}
            }
        } else {
            // ── Mouse Button Release ─────────────────────────────────────────
            self.is_mouse_down = false;
            self.reset_selection_autoscroll();

            if button == MouseButton::Left
                && let Some(pressed_btn) = self.pressed_csd_button.take()
            {
                self.needs_redraw = true;
                let csd_h = self.window.csd_title_bar_height() as f64;
                if csd_h > 0.0 && self.mouse_y < csd_h {
                    let win_w = self.window.width();
                    let hit = self.csd_button_layout.hit_test_with_metrics(
                        self.mouse_x as f32,
                        self.mouse_y as f32,
                        win_w,
                        &self.csd_metrics,
                    );
                    if hit == Some(pressed_btn) {
                        match pressed_btn {
                            crate::window::csd::CsdButtonType::Close => {
                                self.window.post_close_requested();
                            }
                            crate::window::csd::CsdButtonType::Maximize => {
                                self.window.toggle_maximize();
                            }
                            crate::window::csd::CsdButtonType::Minimize => {
                                self.window.minimize();
                            }
                            crate::window::csd::CsdButtonType::Menu => {
                                self.window
                                    .show_window_menu(self.mouse_x as i32, self.mouse_y as i32);
                            }
                        }
                    }
                }
                return;
            }

            if self.dragging_separator.take().is_some() {
                self.last_resize_instant = std::time::Instant::now();
                self.last_separator_drag_sync = None;
                self.sync_active_tab_layout();
                self.needs_redraw = true;
                self.content_dirty = true;
                return;
            }

            if let Some(dragging) = self.dragging_tab.take() {
                if dragging.has_dragged {
                    self.tab_bar_dirty = true;
                    self.tab_bar_render_cache = None;
                    self.needs_redraw = true;
                    self.content_dirty = true;
                    self.last_resize_instant = std::time::Instant::now();
                    self.renderer.damage.mark_all();
                }
                return;
            }

            if self.confirm_exit_dialog.is_some() {
                self.mouse_down_pane_id = None;
                return;
            }

            if self.tabs.is_empty() {
                return;
            }

            let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
            let target_pane_id = self.mouse_down_pane_id.take().or_else(|| {
                pane_rects
                    .iter()
                    .find(|r| r.contains(self.mouse_x as f32, self.mouse_y as f32))
                    .map(|r| r.pane_id)
            });

            let target_pane_id = match target_pane_id {
                Some(id) => id,
                None => return,
            };

            let pane_rect = match pane_rects
                .iter()
                .find(|r| r.pane_id == target_pane_id)
                .copied()
            {
                Some(r) => r,
                None => return,
            };

            let (col_idx, row_idx) = pane_cell_coords(&pane_rect, self.mouse_x, self.mouse_y);

            let (mouse_mode, mouse_proto) = {
                let pane = match self.active_tab().tree.find_pane(target_pane_id) {
                    Some(p) => p,
                    None => return,
                };
                (
                    pane.terminal.mouse_mode,
                    MouseProtocol {
                        sgr: pane.terminal.mouse_sgr,
                        utf8: pane.terminal.mouse_utf8,
                        pixel: pane.terminal.mouse_pixel,
                    },
                )
            };

            let btn_code = match button {
                MouseButton::Left => Some(0),
                MouseButton::Middle => Some(1),
                MouseButton::Right => Some(2),
                _ => None,
            };

            // Application Mouse Reporting on Release
            if mouse_mode > 0 && !modifiers.shift_key() {
                if let Some(btn) = btn_code {
                    let report_btn = apply_mouse_modifiers(btn, modifiers);
                    let (pixel_x, pixel_y) =
                        pane_pixel_coords(&pane_rect, self.mouse_x, self.mouse_y);
                    send_mouse_report(
                        self,
                        target_pane_id,
                        mouse_proto,
                        report_btn,
                        col_idx,
                        row_idx,
                        pixel_x,
                        pixel_y,
                        true,
                    );
                }
                return;
            }

            // Terminal Local Mouse Behavior on Release
            if button == MouseButton::Left {
                let tab = self.active_tab_mut();
                if let Some(pane) = tab.tree.find_pane_mut(target_pane_id) {
                    let active_grid = pane.terminal.active_grid_mut();
                    if active_grid.selection.active {
                        if active_grid.selection.is_empty() {
                            active_grid.selection.clear();
                            self.needs_redraw = true;
                        } else {
                            let text = active_grid.extract_selection_text();
                            if !text.is_empty() {
                                crate::clipboard::clipboard::copy(text);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::app::App;
    use crate::cli::CliOptions;
    use crate::window::event::CursorIcon;

    #[test]
    fn test_mouse_hover_over_detected_url() {
        if let Ok(mut app) = App::new(CliOptions::default()) {
            if let Ok(wid) = app.create_window(None, None, None, None) {
                let ws = app.windows.get_mut(&wid).unwrap();
                let pane = ws.active_pane_mut();
                pane.terminal
                    .feed(b"Visit https://github.com/rust-lang/rust here\r\n");

                let (pane_rects, _) = ws.recalculate_panes_layout(ws.active_tab_index);
                let pane_rect = &pane_rects[0];
                let px = (pane_rect.x + pane_rect.padding_x) as f64;
                let py = (pane_rect.y + pane_rect.padding_y) as f64;
                let cw = pane_rect.cell_width as f64;
                let ch = pane_rect.cell_height as f64;

                // Move over non-URL text first (e.g. col 1 "isit")
                let text_x = px + cw * 1.0 + cw * 0.5;
                let text_y = py + ch * 0.0 + ch * 0.5;
                ws.handle_cursor_moved((text_x, text_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Text);

                // Move over URL (e.g. col 10 "https://gi...")
                let url_x = px + cw * 10.0 + cw * 0.5;
                let url_y = py + ch * 0.0 + ch * 0.5;
                ws.handle_cursor_moved((url_x, url_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Pointer);

                // Move over padding / window margin -> should be Default
                ws.handle_cursor_moved((px - 5.0, py + 10.0), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Default);

                // Test with Unicode prompt line containing multi-byte characters
                let pane_mut = ws.active_pane_mut();
                pane_mut
                    .terminal
                    .feed("Velox on  main ❯ echo https://velox.dev/test\r\n".as_bytes());

                let prompt_line_y = py + ch * 1.0 + ch * 0.5;
                // Move over 'V' of "Velox" (col 0) -> Text
                ws.handle_cursor_moved((px + cw * 0.5, prompt_line_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Text);

                // Move over 'h' of "https://velox.dev/test"
                // "Velox on  main ❯ echo " has 24 chars (cols 0..23)
                // "https://velox.dev/test" starts at col 24
                let link_x = px + cw * 25.0 + cw * 0.5;
                ws.handle_cursor_moved((link_x, prompt_line_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Pointer);

                // Move past the link into empty space on that row -> Text
                let past_link_x = px + cw * 50.0 + cw * 0.5;
                ws.handle_cursor_moved((past_link_x, prompt_line_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Text);

                // Test with a soft-wrapped URL across rows
                // Narrow the active pane or feed a long URL that wraps across lines
                let pane_mut = ws.active_pane_mut();
                let width = pane_mut.terminal.grid.width;
                // Pad so the URL starts near the end of line 2 and wraps onto line 3
                let padding_spaces = " ".repeat(width - 10);
                let wrapped_link = "https://github.com/rust-lang/rust/issues/1234567890";
                pane_mut
                    .terminal
                    .feed(format!("{}{}\r\n", padding_spaces, wrapped_link).as_bytes());

                let wrap_row_1_y = py + ch * 2.0 + ch * 0.5;
                let wrap_row_2_y = py + ch * 3.0 + ch * 0.5;

                // On wrap_row_1, col (width - 5) is within the first part of the link
                let part1_x = px + cw * (width as f64 - 5.0) + cw * 0.5;
                ws.handle_cursor_moved((part1_x, wrap_row_1_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Pointer);

                // On wrap_row_2, col 5 is within the continuation of the link
                let part2_x = px + cw * 5.0 + cw * 0.5;
                ws.handle_cursor_moved((part2_x, wrap_row_2_y), ModifiersState::empty());
                assert_eq!(ws.current_cursor_icon, CursorIcon::Pointer);
            }
        }
    }

    #[test]
    fn test_ctrl_click_opens_url_without_shift() {
        if let Ok(mut app) = App::new(CliOptions::default()) {
            if let Ok(wid) = app.create_window(None, None, None, None) {
                let ws = app.windows.get_mut(&wid).unwrap();
                let pane = ws.active_pane_mut();
                pane.terminal
                    .feed(b"Check https://example.com/velox here\r\n");

                let (pane_rects, _) = ws.recalculate_panes_layout(ws.active_tab_index);
                let pane_rect = &pane_rects[0];
                let px = (pane_rect.x + pane_rect.padding_x) as f64;
                let py = (pane_rect.y + pane_rect.padding_y) as f64;
                let cw = pane_rect.cell_width as f64;
                let ch = pane_rect.cell_height as f64;

                // Position over URL: "Check " is 6 chars, URL starts at col 6
                let url_x = px + cw * 10.0 + cw * 0.5;
                let url_y = py + ch * 0.0 + ch * 0.5;

                // 1. Plain left click should NOT open URL; selection becomes active
                ws.handle_cursor_moved((url_x, url_y), ModifiersState::empty());
                ws.handle_mouse_input(
                    ElementState::Pressed,
                    MouseButton::Left,
                    ModifiersState::empty(),
                );
                let pane = ws.active_pane();
                assert!(
                    pane.terminal.grid.selection.active,
                    "Plain click should start text selection, not open link"
                );

                // Clear selection
                let pane_mut = ws.active_pane_mut();
                pane_mut.terminal.grid.selection.clear();

                // 2. Ctrl + click (with NO Shift) should trigger URL open and NOT start text selection
                let ctrl_only = ModifiersState::CONTROL;
                ws.handle_mouse_input(ElementState::Pressed, MouseButton::Left, ctrl_only);
                let pane = ws.active_pane();
                assert!(
                    !pane.terminal.grid.selection.active,
                    "Ctrl+Click should open URL and not start text selection"
                );

                // 3. Test when terminal is in application mouse mode (e.g. mouse_mode = 1000)
                let pane_mut = ws.active_pane_mut();
                pane_mut.terminal.mouse_mode = 1000;
                // With Ctrl only (no Shift), Ctrl+Click should still open URL without needing Shift
                ws.handle_mouse_input(ElementState::Pressed, MouseButton::Left, ctrl_only);
                let pane = ws.active_pane();
                assert!(!pane.terminal.grid.selection.active);
            }
        }
    }

    #[test]
    fn test_mouse_reporting_protocols() {
        let mut buf = [0u8; 64];

        // 1. Legacy X10 mode
        let proto_x10 = MouseProtocol {
            sgr: false,
            utf8: false,
            pixel: false,
        };
        let len = format_mouse_report(proto_x10, 0, 5, 10, 50, 100, false, &mut buf);
        assert_eq!(&buf[..len], &[0x1b, b'[', b'M', 32, 32 + 6, 32 + 11]);

        let len_rel = format_mouse_report(proto_x10, 0, 5, 10, 50, 100, true, &mut buf);
        assert_eq!(
            &buf[..len_rel],
            &[0x1b, b'[', b'M', 32 + 3, 32 + 6, 32 + 11]
        );

        // 2. SGR 1006 mode
        let proto_sgr = MouseProtocol {
            sgr: true,
            utf8: false,
            pixel: false,
        };
        let len_sgr = format_mouse_report(proto_sgr, 0, 5, 10, 50, 100, false, &mut buf);
        assert_eq!(
            std::str::from_utf8(&buf[..len_sgr]).unwrap(),
            "\x1b[<0;6;11M"
        );

        let len_sgr_rel = format_mouse_report(proto_sgr, 0, 5, 10, 50, 100, true, &mut buf);
        assert_eq!(
            std::str::from_utf8(&buf[..len_sgr_rel]).unwrap(),
            "\x1b[<0;6;11m"
        );

        // 3. UTF-8 1005 mode (column > 223 encoding past single ASCII byte)
        let proto_utf8 = MouseProtocol {
            sgr: false,
            utf8: true,
            pixel: false,
        };
        let len_utf8 = format_mouse_report(proto_utf8, 0, 250, 10, 2500, 100, false, &mut buf);
        let s = std::str::from_utf8(&buf[..len_utf8]).unwrap();
        assert!(s.starts_with("\x1b[M"));
        let chars: Vec<char> = s[3..].chars().collect();
        assert_eq!(chars.len(), 3);
        assert_eq!(chars[0] as u32, 32);
        assert_eq!(chars[1] as u32, 32 + 250 + 1);
        assert_eq!(chars[2] as u32, 32 + 10 + 1);

        // 4. SGR pixel 1016 mode
        let proto_pixel = MouseProtocol {
            sgr: false,
            utf8: false,
            pixel: true,
        };
        let len_pixel = format_mouse_report(proto_pixel, 0, 5, 10, 120, 340, false, &mut buf);
        assert_eq!(
            std::str::from_utf8(&buf[..len_pixel]).unwrap(),
            "\x1b[<0;121;341M"
        );

        let len_pixel_rel = format_mouse_report(proto_pixel, 0, 5, 10, 120, 340, true, &mut buf);
        assert_eq!(
            std::str::from_utf8(&buf[..len_pixel_rel]).unwrap(),
            "\x1b[<0;121;341m"
        );
    }

    #[test]
    fn test_compute_selection_autoscroll_zones_and_speed() {
        let pane_rect = crate::app::split::PaneRect {
            pane_id: 1,
            x: 0.0,
            y: 30.0,
            width: 800.0,
            height: 400.0,
            padding_x: 4.0,
            padding_y: 4.0,
            cols: 80,
            rows: 24,
            cell_width: 10.0,
            cell_height: 16.0,
        };

        // Inside normal text area -> None
        assert_eq!(compute_selection_autoscroll(&pane_rect, 100.0), None);
        assert_eq!(compute_selection_autoscroll(&pane_rect, 200.0), None);

        // Top-left/top-right corner (clamped at pane_rect.y) -> upward (-1)
        let top_edge = compute_selection_autoscroll(&pane_rect, 30.0).unwrap();
        assert_eq!(top_edge.0, -1);
        assert!(top_edge.1 >= 18.0);

        // Farther above pane -> faster upward scroll
        let far_above = compute_selection_autoscroll(&pane_rect, -20.0).unwrap();
        assert_eq!(far_above.0, -1);
        assert!(far_above.1 > top_edge.1);

        // Bottom edge/corner -> downward (+1)
        let bottom_edge = compute_selection_autoscroll(&pane_rect, 429.0).unwrap();
        assert_eq!(bottom_edge.0, 1);
        assert!(bottom_edge.1 >= 18.0);

        // Farther below pane -> faster downward scroll
        let far_below = compute_selection_autoscroll(&pane_rect, 480.0).unwrap();
        assert_eq!(far_below.0, 1);
        assert!(far_below.1 > bottom_edge.1);
    }

    #[test]
    fn test_selection_autoscroll_top_and_bottom_corners() {
        if let Ok(mut app) = App::new(CliOptions::default()) {
            if let Ok(wid) = app.create_window(None, None, None, None) {
                let ws = app.windows.get_mut(&wid).unwrap();
                {
                    let pane = ws.active_pane_mut();
                    for i in 0..100 {
                        pane.terminal
                            .feed(format!("line {i:03}\r\n").as_bytes());
                    }
                }

                let (pane_rects, _) = ws.recalculate_panes_layout(ws.active_tab_index);
                let pane_rect = pane_rects[0];
                let mid_x = pane_rect.center_x() as f64;
                let mid_y = pane_rect.center_y() as f64;

                // Start selection in the middle of the pane
                ws.handle_cursor_moved((mid_x, mid_y), ModifiersState::empty());
                ws.handle_mouse_input(
                    ElementState::Pressed,
                    MouseButton::Left,
                    ModifiersState::empty(),
                );
                let start_y = ws.active_pane().terminal.grid.selection.start_y;
                assert_eq!(ws.active_pane().terminal.grid.scroll_offset, 0);

                // Drag to top-left corner of the pane
                ws.handle_cursor_moved(
                    (pane_rect.x as f64, pane_rect.y as f64),
                    ModifiersState::empty(),
                );
                let t0 = std::time::Instant::now();
                assert!(
                    ws.tick_selection_autoscroll(t0, ModifiersState::empty())
                        .is_some()
                );
                assert_eq!(ws.active_pane().terminal.grid.scroll_offset, 1);

                // Advance 100ms -> should scroll further up and expand selection upward
                let t1 = t0 + std::time::Duration::from_millis(100);
                assert!(
                    ws.tick_selection_autoscroll(t1, ModifiersState::empty())
                        .is_some()
                );
                let scrolled_up = ws.active_pane().terminal.grid.scroll_offset;
                assert!(scrolled_up > 1, "expected scroll_offset > 1, got {scrolled_up}");
                assert!(ws.active_pane().terminal.grid.selection.end_y < start_y);

                // Drag to bottom-right corner -> should scroll back down
                ws.handle_cursor_moved(
                    (
                        (pane_rect.x + pane_rect.width - 1.0) as f64,
                        (pane_rect.y + pane_rect.height - 1.0) as f64,
                    ),
                    ModifiersState::empty(),
                );
                let t2 = t1 + std::time::Duration::from_millis(100);
                let _ = ws.tick_selection_autoscroll(t2, ModifiersState::empty());
                assert!(
                    ws.active_pane().terminal.grid.scroll_offset < scrolled_up,
                    "expected scroll_offset to decrease when dragging to bottom corner"
                );

                // Releasing mouse button stops auto-scroll immediately
                ws.handle_mouse_input(
                    ElementState::Released,
                    MouseButton::Left,
                    ModifiersState::empty(),
                );
                let t3 = t2 + std::time::Duration::from_millis(50);
                assert!(
                    ws.tick_selection_autoscroll(t3, ModifiersState::empty())
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn test_selection_autoscroll_respects_mouse_reporting() {
        if let Ok(mut app) = App::new(CliOptions::default()) {
            if let Ok(wid) = app.create_window(None, None, None, None) {
                let ws = app.windows.get_mut(&wid).unwrap();
                {
                    let pane = ws.active_pane_mut();
                    for i in 0..80 {
                        pane.terminal
                            .feed(format!("line {i:03}\r\n").as_bytes());
                    }
                    pane.terminal.mouse_mode = 1002;
                }

                let (pane_rects, _) = ws.recalculate_panes_layout(ws.active_tab_index);
                let pane_rect = pane_rects[0];
                ws.handle_cursor_moved(
                    (pane_rect.x as f64, pane_rect.y as f64),
                    ModifiersState::empty(),
                );
                ws.handle_mouse_input(
                    ElementState::Pressed,
                    MouseButton::Left,
                    ModifiersState::empty(),
                );

                assert!(
                    ws.tick_selection_autoscroll(
                        std::time::Instant::now(),
                        ModifiersState::empty()
                    )
                    .is_none()
                );
                assert_eq!(ws.active_pane().terminal.grid.scroll_offset, 0);
            }
        }
    }

    #[test]
    fn test_mouse_wheel_rejects_nan_and_bounds_extreme_deltas() {
        let mut ws = crate::app::app::WindowState::create_test_window_state(
            std::sync::Arc::new(crate::pty::master::PtyMaster::dummy()),
            80,
            24,
        );
        ws.handle_mouse_wheel(f32::NAN, ModifiersState::empty());
        assert_eq!(ws.scroll_accumulator, 0.0);

        // Extreme negative / positive deltas must not overflow i32::MIN.abs() or hang
        ws.handle_mouse_wheel(f32::MIN, ModifiersState::empty());
        assert!(ws.scroll_accumulator.is_finite());
        ws.handle_mouse_wheel(f32::MAX, ModifiersState::empty());
        assert!(ws.scroll_accumulator.is_finite());
    }

    #[test]
    fn test_format_mouse_report_saturates_extreme_coords() {
        let mut buf = [0u8; 64];
        let proto = MouseProtocol {
            sgr: true,
            utf8: false,
            pixel: true,
        };
        let n = format_mouse_report(proto, 0, 0, 0, usize::MAX, usize::MAX, false, &mut buf);
        let s = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(s.starts_with("\x1b[<0;"));
        assert!(s.ends_with('M'));
    }
}
