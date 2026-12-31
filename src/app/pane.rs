use crate::pty::master::PtyMaster;
use crate::terminal::terminal::Terminal;
use std::sync::Arc;
use std::time::Instant;

pub type PaneId = u64;

/// Per-pane sub-pixel smooth scroll state (24 bytes, zero heap allocations).
#[derive(Debug, Clone, Copy, Default)]
pub struct SmoothScrollState {
    /// Fractional pixel offset `[0.0, cell_height)` for direct 1:1 touchpad scrolling.
    pub subpixel_px: f32,
    /// Visual lag offset in pixels for smooth animation of discrete mouse wheel steps.
    pub anim_offset_px: f32,
    /// Timestamp of last animation tick (None when idle).
    pub last_tick: Option<Instant>,
}

impl SmoothScrollState {
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Computes `(visual_line_offset, visual_subpixel_y)` clamped to `[0, history_len * cell_h]`.
    #[inline]
    pub fn visual_position(
        &self,
        grid_scroll_offset: usize,
        history_len: usize,
        cell_h: u32,
    ) -> (usize, i32) {
        let ch = cell_h.max(1) as f64;
        let max_px = (history_len as f64) * ch;
        let total_px = ((grid_scroll_offset as f64) * ch
            + self.subpixel_px as f64
            + self.anim_offset_px as f64)
            .clamp(0.0, max_px);
        let lines = (total_px / ch).floor() as usize;
        let sub = (total_px - (lines as f64) * ch).round() as i32;
        if sub >= cell_h as i32 && lines < history_len {
            (lines + 1, 0)
        } else {
            (lines, sub.clamp(0, cell_h.saturating_sub(1) as i32))
        }
    }
}

pub struct Pane {
    pub id: PaneId,
    pub pty_master: Arc<PtyMaster>,
    pub terminal: Terminal,
    pub smooth_scroll: SmoothScrollState,
    pub active_command_nav_id: Option<u64>,
    pub font_size: f32,
    pub custom_title: Option<String>,
    pub current_title: String,
    pub last_title_check: Instant,
    pub last_activity: Instant,
    pub last_cleanup: Instant,
    pub created_at: Instant,
    pub hold: bool,
    pub has_exited: bool,
}

impl Pane {
    pub fn new(
        id: PaneId,
        pty_master: Arc<PtyMaster>,
        terminal: Terminal,
        font_size: f32,
        hold: bool,
    ) -> Self {
        let now = Instant::now();
        Self {
            id,
            pty_master,
            terminal,
            smooth_scroll: SmoothScrollState::default(),
            active_command_nav_id: None,
            font_size,
            custom_title: None,
            current_title: "velox".to_string(),
            last_title_check: now,
            last_activity: now,
            last_cleanup: now,
            created_at: now,
            hold,
            has_exited: false,
        }
    }

    pub fn with_title(
        id: PaneId,
        pty_master: Arc<PtyMaster>,
        terminal: Terminal,
        custom_title: Option<String>,
        initial_title: String,
        font_size: f32,
        hold: bool,
    ) -> Self {
        let now = Instant::now();
        Self {
            id,
            pty_master,
            terminal,
            smooth_scroll: SmoothScrollState::default(),
            active_command_nav_id: None,
            font_size,
            custom_title,
            current_title: initial_title,
            last_title_check: now,
            last_activity: now,
            last_cleanup: now,
            created_at: now,
            hold,
            has_exited: false,
        }
    }

    pub fn dummy() -> Self {
        let now = Instant::now();
        Self {
            id: 0,
            pty_master: Arc::new(PtyMaster::dummy()),
            terminal: Terminal::new(1, 1),
            smooth_scroll: SmoothScrollState::default(),
            active_command_nav_id: None,
            font_size: 14.0,
            custom_title: None,
            current_title: String::new(),
            last_title_check: now,
            last_activity: now,
            last_cleanup: now,
            created_at: now,
            hold: false,
            has_exited: false,
        }
    }

    /// Returns `(visual_line_offset, visual_subpixel_y)` for rendering and pointer hit-testing.
    #[inline]
    pub fn visual_scroll_position(&self, cell_h: u32) -> (usize, i32) {
        let grid = self.terminal.active_grid();
        self.smooth_scroll
            .visual_position(grid.scroll_offset, grid.scrollback.len(), cell_h)
    }

    /// Maps pointer Y coordinate within `pane_rect` to an absolute row index,
    /// accounting for any active sub-pixel smooth scroll offset.
    #[inline]
    pub fn visual_row_to_abs(
        &self,
        mouse_y: f64,
        pane_rect: &crate::app::split::PaneRect,
    ) -> usize {
        let ch = pane_rect.cell_height.max(1.0) as f64;
        let cell_h_u32 = pane_rect.cell_height.round().max(1.0) as u32;
        let (vis_offset, subpixel_y) = self.visual_scroll_position(cell_h_u32);
        let py = (pane_rect.y + pane_rect.padding_y) as f64;
        let rel_y = mouse_y - py - (subpixel_y as f64);
        let row_signed = (rel_y / ch).floor() as isize;
        let grid = self.terminal.active_grid();
        let history_len = grid.scrollback.len() as isize;
        let max_abs = grid.scrollback.len() + grid.height.saturating_sub(1);
        (history_len + row_signed - vis_offset as isize).clamp(0, max_abs as isize) as usize
    }

    /// Returns the name of any running non-shell program or child job in this pane,
    /// or `None` if the pane is at an idle shell or has already exited.
    pub fn running_program_name(&self, shell_path: &str) -> Option<String> {
        if self.has_exited {
            return None;
        }
        self.pty_master.running_program_name(shell_path)
    }

    /// Refresh foreground process / OSC title for this pane.
    /// Returns `true` if the title actually changed.
    pub fn update_title(&mut self) -> bool {
        if self.last_title_check.elapsed() < std::time::Duration::from_millis(500) {
            return false;
        }
        self.last_title_check = Instant::now();

        // 1. Custom title: compare in-place
        if let Some(ref t) = self.custom_title {
            if self.current_title == *t {
                return false;
            }
            self.current_title = t.clone();
            return true;
        }

        // 2. OSC title explicitly set by shell/program (OSC 0 / OSC 2)
        if let Some(ref osc) = self.terminal.osc_title {
            if self.current_title == *osc {
                return false;
            }
            self.current_title = osc.clone();
            return true;
        }

        // 3. Foreground process name polling
        if let Some(program) = self.pty_master.get_foreground_process_name() {
            let new_title = match &self.terminal.app_title {
                Some(tpl) => tpl.replace("{program}", &program),
                None => program,
            };

            if self.current_title != new_title {
                self.current_title = new_title;
                return true;
            }
        }

        false
    }

    /// Returns the current working directory of the process running in this pane.
    /// Checks OS /proc status first, falling back to OSC 7 shell integration.
    pub fn current_working_directory(&self) -> Option<String> {
        if let Some(cwd) = self.pty_master.get_foreground_process_cwd() {
            return Some(cwd);
        }
        if let Some(ref cwd) = self.terminal.current_dir {
            if std::path::Path::new(cwd).is_dir() {
                return Some(cwd.clone());
            }
        }
        None
    }

    /// Flushes any pending terminal response bytes directly to the PTY master process.
    /// Drains only bytes successfully written; preserves unwritten bytes on EAGAIN/EWOULDBLOCK.
    /// Returns number of bytes flushed, or an error if the PTY encountered a hard write failure.
    #[inline]
    pub fn flush_outgoing(&mut self) -> std::io::Result<usize> {
        if self.terminal.outgoing.is_empty() {
            return Ok(0);
        }
        match self.pty_master.write(&self.terminal.outgoing) {
            Ok(n) => {
                self.terminal.outgoing.drain(..n);
                if self.terminal.outgoing.capacity() > 4096 && self.terminal.outgoing.is_empty() {
                    self.terminal.outgoing.shrink_to_fit();
                }
                Ok(n)
            }
            Err(e)
                if e.raw_os_error() == Some(libc::EAGAIN)
                    || e.raw_os_error() == Some(libc::EWOULDBLOCK) =>
            {
                // Nonblocking backpressure: preserve unwritten bytes in outgoing buffer to retry
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}
