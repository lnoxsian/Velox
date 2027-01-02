use crate::ansi::parser::AnsiParser;
use crate::screen::cell::{CellFlags, Color};
use crate::screen::grid::Grid;
use crate::theme::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticZone {
    Prompt,
    Input,
    Output,
}

/// Compact zero-allocation bitfield for saving and restoring DEC private modes
/// (CSI ? <mode> s / CSI ? <mode> r). Occupies only 8 bytes inline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SavedDecModes {
    pub saved_mask: u32,
    pub values_mask: u32,
}

impl SavedDecModes {
    pub const fn new() -> Self {
        Self {
            saved_mask: 0,
            values_mask: 0,
        }
    }

    #[inline]
    const fn mode_to_bit(mode: u16) -> Option<u8> {
        match mode {
            1 => Some(0),
            5 => Some(1),
            6 => Some(2),
            7 => Some(3),
            25 => Some(4),
            66 => Some(5),
            1000 => Some(6),
            1002 => Some(7),
            1003 => Some(8),
            1004 => Some(9),
            1005 => Some(10),
            1006 => Some(11),
            1016 => Some(12),
            2004 => Some(13),
            2026 => Some(14),
            _ => None,
        }
    }

    #[inline]
    pub fn insert(&mut self, mode: u16, val: bool) {
        if let Some(bit) = Self::mode_to_bit(mode) {
            self.saved_mask |= 1 << bit;
            if val {
                self.values_mask |= 1 << bit;
            } else {
                self.values_mask &= !(1 << bit);
            }
        }
    }

    #[inline]
    pub fn get(&self, mode: &u16) -> Option<bool> {
        if let Some(bit) = Self::mode_to_bit(*mode) {
            if (self.saved_mask & (1 << bit)) != 0 {
                return Some((self.values_mask & (1 << bit)) != 0);
            }
        }
        None
    }

    #[inline]
    pub fn clear(&mut self) {
        self.saved_mask = 0;
        self.values_mask = 0;
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.saved_mask == 0
    }
}

pub struct Terminal {
    pub grid: Grid,
    pub alt_grid: Grid,
    pub is_alt_screen: bool,
    pub parser: AnsiParser,
    pub theme: Theme,
    pub current_fg: Color,
    pub current_bg: Color,
    pub current_flags: CellFlags,
    pub outgoing: Vec<u8>,
    pub cursor_keys_mode: bool,
    pub keypad_application_mode: bool,
    pub reverse_video: bool,
    pub origin_mode: bool,
    pub auto_wrap: bool,
    pub insert_mode: bool,
    pub mouse_mode: u16,
    pub mouse_sgr: bool,
    pub mouse_utf8: bool,
    pub mouse_pixel: bool,
    pub saved_dec_modes: SavedDecModes,
    pub main_saved_dec_modes: SavedDecModes,
    pub alt_saved_dec_modes: SavedDecModes,
    pub g0_charset: u8,
    pub g1_charset: u8,
    pub active_charset: u8,
    pub bold_is_bright: bool,
    pub app_title: Option<String>,
    pub osc_title: Option<String>,
    pub bell_pending: bool,
    pub pending_notifications: Vec<(String, String)>,
    pub configured_cursor_shape: crate::screen::cursor::CursorShape,
    pub bracketed_paste_mode: bool,
    pub synchronized_output: bool,
    pub sync_output_start: Option<std::time::Instant>,
    pub focus_tracking: bool,
    pub current_dir: Option<String>,
    pub semantic_zone: SemanticZone,
    pub last_command_exit_code: Option<i32>,
    pub scroll_on_output: bool,
    pub scroll_on_keystroke: bool,
    pub current_underline_color: Option<Color>,
    pub last_char: Option<char>,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub title_stack: Vec<String>,
    pub main_kitty_keyboard_flags: u16,
    pub alt_kitty_keyboard_flags: u16,
    pub alt_kitty_keyboard_stack: smallvec::SmallVec<[u16; 8]>,
    pub kitty_keyboard_flags: u16,
    pub kitty_keyboard_stack: smallvec::SmallVec<[u16; 8]>,
    pub last_width_resize_at: Option<std::time::Instant>,
    pub min_cuu_y: Option<usize>,
    pub(super) graphics: super::graphics::GraphicsState,
}

impl Terminal {
    pub fn with_config(
        width: usize,
        height: usize,
        config: &crate::config::config::Config,
    ) -> Self {
        let theme = Theme::from_config(config);
        Self::with_config_and_theme(width, height, config, theme)
    }

    pub fn with_config_and_theme(
        width: usize,
        height: usize,
        config: &crate::config::config::Config,
        theme: Theme,
    ) -> Self {

        let default_fg = theme.default_fg;
        let default_bg = theme.default_bg;
        let bold_is_bright = config.bold_is_bright().unwrap_or(true);
        let app_title = config.app_title.clone();

        let initial_shape = match config
            .cursor_shape()
            .unwrap_or("block")
            .to_lowercase()
            .as_str()
        {
            "hollow_block" | "hollowblock" | "hollow" => {
                crate::screen::cursor::CursorShape::HollowBlock
            }
            "beam" | "i" | "ibar" | "bar" => crate::screen::cursor::CursorShape::Beam,
            "underline" => crate::screen::cursor::CursorShape::Underline,
            _ => crate::screen::cursor::CursorShape::Block,
        };

        let scrollback_limit = config.scrollback_limit().unwrap_or(1000);
        let infinite_scrollback = config.infinite_scrollback().unwrap_or(false);

        let mut grid = Grid::new(
            width,
            height,
            default_fg,
            default_bg,
            scrollback_limit,
            infinite_scrollback,
        );
        grid.cursor.shape = initial_shape;
        grid.saved_cursor.shape = initial_shape;

        let mut alt_grid = Grid::new_dormant(width, height, default_fg, default_bg);
        alt_grid.cursor.shape = initial_shape;
        alt_grid.saved_cursor.shape = initial_shape;

        let scroll_on_output = config.scroll_on_output().unwrap_or(true);
        let scroll_on_keystroke = config.scroll_on_keystroke().unwrap_or(true);

        Self {
            grid,
            alt_grid,
            is_alt_screen: false,
            parser: AnsiParser::new(),
            theme,
            current_fg: default_fg,
            current_bg: default_bg,
            current_flags: CellFlags::empty(),
            outgoing: Vec::new(),
            cursor_keys_mode: false,
            keypad_application_mode: false,
            reverse_video: false,
            origin_mode: false,
            auto_wrap: true,
            insert_mode: false,
            mouse_mode: 0,
            mouse_sgr: false,
            mouse_utf8: false,
            mouse_pixel: false,
            saved_dec_modes: SavedDecModes::new(),
            main_saved_dec_modes: SavedDecModes::new(),
            alt_saved_dec_modes: SavedDecModes::new(),
            g0_charset: 0,
            g1_charset: 0,
            active_charset: 0,
            bold_is_bright,
            app_title,
            osc_title: None,
            bell_pending: false,
            pending_notifications: Vec::new(),
            configured_cursor_shape: initial_shape,
            bracketed_paste_mode: false,
            synchronized_output: false,
            sync_output_start: None,
            focus_tracking: false,
            current_dir: None,
            semantic_zone: SemanticZone::Output,
            last_command_exit_code: None,
            scroll_on_output,
            scroll_on_keystroke,
            current_underline_color: None,
            last_char: None,
            cell_width_px: 10,
            cell_height_px: 20,
            title_stack: Vec::new(),
            main_kitty_keyboard_flags: 0,
            alt_kitty_keyboard_flags: 0,
            alt_kitty_keyboard_stack: smallvec::SmallVec::new(),
            kitty_keyboard_flags: 0,
            kitty_keyboard_stack: smallvec::SmallVec::new(),
            last_width_resize_at: None,
            min_cuu_y: None,
            graphics: super::graphics::GraphicsState::new(&config.graphics),
        }
    }

    pub fn new(width: usize, height: usize) -> Self {
        let config = crate::config::defaults::default_config();
        Self::with_config(width, height, &config)
    }

    /// Hot-reloads active terminal theme, remapping grid cells, scrollback buffers,
    /// cursor shapes, and pen colors to prevent stale theme persistence.
    pub fn apply_theme_reload(
        &mut self,
        new_theme: &Theme,
        new_config: &crate::config::config::Config,
    ) {
        let old_theme = self.theme.clone();
        self.theme = new_theme.clone();

        self.bold_is_bright = new_config.bold_is_bright().unwrap_or(true);
        self.scroll_on_output = new_config.scroll_on_output().unwrap_or(true);
        self.scroll_on_keystroke = new_config.scroll_on_keystroke().unwrap_or(true);

        if let Some(shape_str) = new_config.cursor_shape() {
            let shape = match shape_str.to_lowercase().as_str() {
                "hollow_block" | "hollowblock" | "hollow" => {
                    crate::screen::cursor::CursorShape::HollowBlock
                }
                "beam" | "i" | "ibar" | "bar" => crate::screen::cursor::CursorShape::Beam,
                "underline" => crate::screen::cursor::CursorShape::Underline,
                _ => crate::screen::cursor::CursorShape::Block,
            };
            self.configured_cursor_shape = shape;
            self.grid.cursor.shape = shape;
            self.alt_grid.cursor.shape = shape;
        }

        let theme_colors_changed = old_theme != self.theme;
        if theme_colors_changed {
            let old_fg = old_theme.default_fg;
            let old_bg = old_theme.default_bg;
            let new_fg = self.theme.default_fg;
            let new_bg = self.theme.default_bg;

            // 1. Remap current active pen colors
            if self.current_fg == old_fg {
                self.current_fg = new_fg;
            } else {
                for i in 0..16 {
                    if self.current_fg == old_theme.ansi_colors[i] {
                        self.current_fg = self.theme.ansi_colors[i];
                        break;
                    }
                }
            }

            if self.current_bg == old_bg {
                self.current_bg = new_bg;
            } else {
                for i in 0..16 {
                    if self.current_bg == old_theme.ansi_colors[i] {
                        self.current_bg = self.theme.ansi_colors[i];
                        break;
                    }
                }
            }

            // 2. Remap grid default colors
            self.grid.default_fg = new_fg;
            self.grid.default_bg = new_bg;
            self.alt_grid.default_fg = new_fg;
            self.alt_grid.default_bg = new_bg;

            // 3. Remap grid cells
            Self::remap_cells(&mut self.grid.cells, &old_theme, &self.theme);
            Self::remap_cells(&mut self.alt_grid.cells, &old_theme, &self.theme);

            // 4. Remap scrollback
            self.grid.scrollback.remap_colors(&old_theme, &self.theme);
            self.alt_grid.scrollback.remap_colors(&old_theme, &self.theme);

            // 5. Mark full damage
            self.grid.damage.mark_all();
            self.alt_grid.damage.mark_all();
        }
    }

    fn remap_cells(cells: &mut [crate::screen::cell::Cell], old_theme: &Theme, new_theme: &Theme) {
        let old_fg = old_theme.default_fg;
        let old_bg = old_theme.default_bg;
        let new_fg = new_theme.default_fg;
        let new_bg = new_theme.default_bg;

        for cell in cells {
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

    /// Releases excessive heap capacities across outgoing buffers, ANSI parser, scrollback, and inactive alternate grid.
    pub fn release_memory(&mut self) {
        if self.outgoing.capacity() > 1024 {
            self.outgoing.shrink_to_fit();
        }
        self.parser.shrink_buffers();
        let needed_cells = self.grid.width.saturating_mul(self.grid.height);
        if self.grid.cells.capacity() > needed_cells.saturating_mul(2).max(80 * 24) {
            self.grid.cells.shrink_to_fit();
        }
        self.grid.scrollback.trim_memory();
        self.alt_grid.scrollback.trim_memory();
        if !self.is_alt_screen {
            self.alt_grid.release_backing();
        }
    }

    /// Releases the alternate screen grid backing memory when not currently in alternate screen mode.
    pub fn release_alt_grid(&mut self) {
        if !self.is_alt_screen {
            self.alt_grid.release_backing();
        }
    }

    pub fn set_synchronized_output(&mut self, enabled: bool) {
        self.synchronized_output = enabled;
        if enabled {
            self.sync_output_start = Some(std::time::Instant::now());
        } else {
            self.sync_output_start = None;
        }
    }

    pub fn is_synchronized_output_active(&mut self) -> bool {
        if self.synchronized_output {
            if let Some(start) = self.sync_output_start
                && start.elapsed() > std::time::Duration::from_millis(150)
            {
                self.synchronized_output = false;
                self.sync_output_start = None;
                return false;
            }
            true
        } else {
            false
        }
    }

    pub fn format_paste(&self, text: &str) -> String {
        let bracketed = self.bracketed_paste_mode;
        let mut out = String::with_capacity(text.len() + if bracketed { 16 } else { 0 });
        if bracketed {
            out.push_str("\x1b[200~");
        }
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        let mut slice_start = 0;

        while i < len {
            // Strip any nested bracketed paste closing markers for security
            if bracketed && i + 6 <= len && &bytes[i..i + 6] == b"\x1b[201~" {
                if slice_start < i {
                    out.push_str(&text[slice_start..i]);
                }
                i += 6;
                slice_start = i;
                continue;
            }

            let b = bytes[i];
            if b == b'\r' {
                if slice_start < i {
                    out.push_str(&text[slice_start..i]);
                }
                out.push('\r');
                if i + 1 < len && bytes[i + 1] == b'\n' {
                    i += 1;
                }
                i += 1;
                slice_start = i;
            } else if b == b'\n' {
                if slice_start < i {
                    out.push_str(&text[slice_start..i]);
                }
                out.push('\r');
                i += 1;
                slice_start = i;
            } else {
                i += 1;
            }
        }

        if slice_start < len {
            out.push_str(&text[slice_start..]);
        }

        if bracketed {
            out.push_str("\x1b[201~");
        }
        out
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.feed_until(data, None);
    }

    /// Processes output, stopping after the first graphics command that ends past `deadline`:
    /// a few bytes of those can ask for a lot of work. Returns the number of bytes processed.
    pub fn feed_until(&mut self, data: &[u8], deadline: Option<std::time::Instant>) -> usize {
        if self.scroll_on_output && self.grid.scroll_offset != 0 {
            self.grid.scroll_offset = 0;
            self.grid.damage.mark_all();
        }
        if let Some(t) = self.last_width_resize_at
            && t.elapsed() >= std::time::Duration::from_millis(500)
        {
            self.disarm_resize_prompt_sync();
        }
        let mut parser = std::mem::take(&mut self.parser);
        let mut i = 0;
        let len = data.len();

        while i < len {
            let byte = data[i];
            // Fast path for printable ASCII and line endings when in Ground state with default ASCII charset
            if parser.state == crate::ansi::state::ParserState::Ground && parser.utf8_buf.is_empty()
            {
                if (0x20..=0x7e).contains(&byte) {
                    let active_charset = self.active_charset;
                    let charset = if active_charset == 0 {
                        self.g0_charset
                    } else {
                        self.g1_charset
                    };

                    if charset == 0 {
                        let start = i;
                        i += 1;
                        while i + 8 <= len {
                            let chunk: [u8; 8] = data[i..i + 8].try_into().unwrap();
                            let w = u64::from_ne_bytes(chunk);
                            let has_less_than_20 = (w.wrapping_sub(0x2020_2020_2020_2020)) & !w;
                            let has_high = w.wrapping_add(0x0101_0101_0101_0101) | w;
                            if (has_less_than_20 | has_high) & 0x8080_8080_8080_8080 != 0 {
                                break;
                            }
                            i += 8;
                        }
                        while i < len && (0x20..=0x7e).contains(&data[i]) {
                            i += 1;
                        }
                        let ascii_slice = &data[start..i];
                        let fg = self.current_fg;
                        let bg = self.current_bg;
                        let uc = self.current_underline_color;
                        let flags = self.current_flags;
                        if let Some(&last_b) = ascii_slice.last() {
                            self.last_char = Some(last_b as char);
                        }
                        self.on_printable_output();
                        let grid = self.active_grid_mut();
                        grid.put_ascii_slice(ascii_slice, fg, bg, uc, flags);
                        continue;
                    }
                } else if byte == b'\r' {
                    let bg = self.current_bg;
                    let has_lf = i + 1 < len && data[i + 1] == b'\n';
                    if has_lf {
                        self.on_line_feed();
                    }
                    let grid = self.active_grid_mut();
                    grid.cursor.x = 0;
                    if has_lf {
                        grid.scroll_or_move_down(bg);
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                } else if byte == b'\n' {
                    self.on_line_feed();
                    let bg = self.current_bg;
                    let grid = self.active_grid_mut();
                    if grid.cursor.x == grid.width {
                        grid.cursor.x = 0;
                        grid.scroll_or_move_down(bg);
                    } else if grid.cursor.x == 0
                        && grid.cursor.y > 0
                        && grid
                            .row_wrapped
                            .get(grid.physical_row(grid.cursor.y - 1))
                            .copied()
                            .unwrap_or(false)
                    {
                        let physical_y = grid.physical_row(grid.cursor.y);
                        let row_start = physical_y * grid.width;
                        let is_empty = grid
                            .cells
                            .get(row_start..row_start + grid.width)
                            .is_some_and(|slice| {
                                if let Some(first) = slice.first()
                                    && (first.character != ' '
                                        || !first.flags.is_empty()
                                        || first.background != bg)
                                {
                                    return false;
                                }
                                slice.iter().all(|c| {
                                    c.character == ' ' && c.flags.is_empty() && c.background == bg
                                })
                            });
                        if is_empty {
                            let prev_physical_y = grid.physical_row(grid.cursor.y - 1);
                            if prev_physical_y < grid.row_wrapped.len() {
                                grid.row_wrapped[prev_physical_y] = false;
                            }
                        } else {
                            grid.scroll_or_move_down(bg);
                        }
                    } else {
                        grid.scroll_or_move_down(bg);
                    }
                    i += 1;
                    continue;
                } else if byte >= 0x80
                    && let Some(expected) = crate::ansi::parser::AnsiParser::utf8_seq_len(byte)
                    && i + (expected as usize) <= len
                    && let Ok(s) = std::str::from_utf8(&data[i..i + (expected as usize)])
                    && let Some(c) = s.chars().next()
                {
                    let c = crate::ansi::parser::AnsiParser::translate_dec_line_drawing_if_active(
                        c, self,
                    );
                    self.on_printable_output();
                    let fg = self.current_fg;
                    let bg = self.current_bg;
                    let uc = self.current_underline_color;
                    let flags = self.current_flags;
                    let w = self
                        .active_grid_mut()
                        .put_char_with_width(c, fg, bg, uc, flags);
                    if w != 0 {
                        self.last_char = Some(c);
                    }
                    i += expected as usize;
                    continue;
                }
            } else if parser.state == crate::ansi::state::ParserState::OSC {
                let consumed = parser.feed_osc_slice(&data[i..]);
                if consumed > 0 {
                    i += consumed;
                    continue;
                }
            } else if parser.state == crate::ansi::state::ParserState::DCS {
                let consumed = parser.feed_dcs_slice(&data[i..]);
                if consumed > 0 {
                    i += consumed;
                    continue;
                }
            } else if parser.state == crate::ansi::state::ParserState::Apc {
                let consumed = parser.feed_apc_slice(&data[i..], self);
                if consumed > 0 {
                    i += consumed;
                    continue;
                }
            } else if matches!(
                parser.state,
                crate::ansi::state::ParserState::OscIgnore
                    | crate::ansi::state::ParserState::DcsIgnore
            ) {
                let start = i;
                while i < len && data[i] != 0x07 && data[i] != 0x1b {
                    i += 1;
                }
                if i > start {
                    continue;
                }
            } else if parser.state == crate::ansi::state::ParserState::CsiIgnore {
                let start = i;
                while i < len && (0x20..=0x3f).contains(&data[i]) {
                    i += 1;
                }
                if i > start {
                    continue;
                }
            }

            parser.feed(byte, self);
            i += 1;
            if std::mem::take(&mut self.graphics.command_run)
                && deadline.is_some_and(|d| std::time::Instant::now() >= d)
            {
                break;
            }
        }
        self.parser = parser;
        i
    }

    pub fn set_cell_dimensions(&mut self, cw: u32, ch: u32) {
        self.cell_width_px = cw.max(1);
        self.cell_height_px = ch.max(1);
    }

    pub const MAX_OUTGOING_BYTES: usize = 16 * 1024 * 1024;

    pub fn send_to_shell(&mut self, data: &[u8]) {
        self.settle_graphics_replies();
        self.queue_reply(data);
    }

    pub(super) fn queue_reply(&mut self, data: &[u8]) {
        if self.outgoing.len().saturating_add(data.len()) > Self::MAX_OUTGOING_BYTES {
            log::warn!(
                "Dropping terminal outgoing payload ({} bytes) exceeding MAX_OUTGOING_BYTES ({})",
                data.len(),
                Self::MAX_OUTGOING_BYTES
            );
            return;
        }
        self.outgoing.extend_from_slice(data);
    }

    pub fn reset_attrs(&mut self) {
        self.current_fg = self.theme.default_fg;
        self.current_bg = self.theme.default_bg;
        self.current_underline_color = None;
        self.current_flags = CellFlags::empty();
    }

    pub fn set_origin_mode(&mut self, active: bool) {
        self.origin_mode = active;
        let grid = self.active_grid_mut();
        if active {
            grid.cursor.y = grid.scroll_region_top;
            grid.cursor.x = 0;
        } else {
            grid.cursor.y = 0;
            grid.cursor.x = 0;
        }
    }

    pub fn set_auto_wrap(&mut self, active: bool) {
        self.auto_wrap = active;
        self.grid.auto_wrap = active;
        self.alt_grid.auto_wrap = active;
    }

    pub fn set_insert_mode(&mut self, active: bool) {
        self.insert_mode = active;
        self.grid.insert_mode = active;
        self.alt_grid.insert_mode = active;
    }

    pub fn save_cursor(&mut self) {
        let saved_fg = self.current_fg;
        let saved_bg = self.current_bg;
        let saved_uc = self.current_underline_color;
        let saved_flags = self.current_flags;
        let saved_g0 = self.g0_charset;
        let saved_g1 = self.g1_charset;
        let saved_active = self.active_charset;
        let saved_origin = self.origin_mode;
        let saved_wrap = self.auto_wrap;

        let active_grid = self.active_grid_mut();
        active_grid.saved_cursor = active_grid.cursor;
        active_grid.saved_fg = saved_fg;
        active_grid.saved_bg = saved_bg;
        active_grid.saved_underline_color = saved_uc;
        active_grid.saved_flags = saved_flags;
        active_grid.saved_g0_charset = saved_g0;
        active_grid.saved_g1_charset = saved_g1;
        active_grid.saved_active_charset = saved_active;
        active_grid.saved_origin_mode = saved_origin;
        active_grid.saved_auto_wrap = saved_wrap;
    }

    pub fn restore_cursor(&mut self) {
        self.disarm_resize_prompt_sync();
        let (
            saved_fg,
            saved_bg,
            saved_uc,
            saved_flags,
            saved_g0,
            saved_g1,
            saved_active,
            saved_origin,
            saved_wrap,
        ) = {
            let active_grid = self.active_grid_mut();
            let current_visible = active_grid.cursor.visible;
            active_grid.cursor = active_grid.saved_cursor;
            active_grid.cursor.visible = current_visible;
            active_grid.clamp_cursor();
            (
                active_grid.saved_fg,
                active_grid.saved_bg,
                active_grid.saved_underline_color,
                active_grid.saved_flags,
                active_grid.saved_g0_charset,
                active_grid.saved_g1_charset,
                active_grid.saved_active_charset,
                active_grid.saved_origin_mode,
                active_grid.saved_auto_wrap,
            )
        };
        self.current_fg = saved_fg;
        self.current_bg = saved_bg;
        self.current_underline_color = saved_uc;
        self.current_flags = saved_flags;
        self.g0_charset = saved_g0;
        self.g1_charset = saved_g1;
        self.active_charset = saved_active;
        self.origin_mode = saved_origin;
        self.set_auto_wrap(saved_wrap);
    }

    pub fn reset_to_defaults(&mut self, soft: bool) {
        self.active_grid_mut().cursor.visible = true;
        self.cursor_keys_mode = false;
        self.keypad_application_mode = false;
        self.set_origin_mode(false);
        self.set_auto_wrap(true);
        self.set_insert_mode(false);
        self.reverse_video = false;
        self.mouse_mode = 0;
        self.mouse_sgr = false;
        self.mouse_utf8 = false;
        self.mouse_pixel = false;
        self.focus_tracking = false;
        self.bracketed_paste_mode = false;
        self.set_synchronized_output(false);
        let h = self.active_grid().height;
        self.active_grid_mut()
            .set_scroll_region(0, h.saturating_sub(1));
        self.reset_attrs();
        self.g0_charset = 0;
        self.g1_charset = 0;
        self.active_charset = 0;
        self.reset_kitty_keyboard();
        self.saved_dec_modes.clear();
        self.main_saved_dec_modes.clear();
        self.alt_saved_dec_modes.clear();

        if !soft {
            self.disarm_resize_prompt_sync();
            self.set_alt_screen(false);
            self.theme.ansi_colors = self.theme.initial_ansi_colors;
            self.theme.palette_256 = std::sync::Arc::clone(&self.theme.initial_palette_256);
            self.theme.default_fg = self.theme.initial_fg;
            self.theme.default_bg = self.theme.initial_bg;
            self.theme.cursor_color = self.theme.initial_cursor_color;
            self.theme.cursor_text_color = self.theme.initial_cursor_text_color;
            self.current_fg = self.theme.initial_fg;
            self.current_bg = self.theme.initial_bg;
            self.grid.default_fg = self.theme.initial_fg;
            self.grid.default_bg = self.theme.initial_bg;
            self.alt_grid.default_fg = self.theme.initial_fg;
            self.alt_grid.default_bg = self.theme.initial_bg;
            self.grid.reset_tab_stops();
            self.alt_grid.reset_tab_stops();
            let fg = self.current_fg;
            let bg = self.current_bg;
            self.grid.erase_display(3, fg, bg);
            self.reset_graphics();
            self.grid.cursor.x = 0;
            self.grid.cursor.y = 0;
            self.grid.cursor.shape = self.configured_cursor_shape;
            self.grid.saved_cursor.shape = self.configured_cursor_shape;
            self.alt_grid.erase_display(3, fg, bg);
            self.alt_grid.cursor.x = 0;
            self.alt_grid.cursor.y = 0;
            self.alt_grid.cursor.shape = self.configured_cursor_shape;
            self.alt_grid.saved_cursor.shape = self.configured_cursor_shape;
            self.title_stack.clear();
            self.osc_title = None;
            self.semantic_zone = SemanticZone::Output;
            self.last_command_exit_code = None;
            self.last_char = None;
            self.grid.mark_all_dirty();
            self.alt_grid.mark_all_dirty();
        }
    }

    #[inline]
    pub fn trigger_bell(&mut self) {
        self.bell_pending = true;
    }

    #[inline]
    pub fn take_bell_pending(&mut self) -> bool {
        std::mem::replace(&mut self.bell_pending, false)
    }

    pub const MAX_PENDING_NOTIFICATIONS: usize = 8;

    #[inline]
    pub fn can_queue_notification(&self) -> bool {
        self.pending_notifications.len() < Self::MAX_PENDING_NOTIFICATIONS
    }

    #[inline]
    pub fn queue_notification(&mut self, title: String, body: String) {
        if self.can_queue_notification() {
            self.pending_notifications.push((title, body));
        }
    }

    #[inline]
    pub fn take_pending_notifications(&mut self) -> Vec<(String, String)> {
        if self.pending_notifications.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut self.pending_notifications)
        }
    }

    pub fn push_kitty_keyboard_flags(&mut self, flags: u16) {
        let stack = if self.is_alt_screen {
            &mut self.alt_kitty_keyboard_stack
        } else {
            &mut self.kitty_keyboard_stack
        };
        if stack.len() >= 16 {
            stack.remove(0);
        }
        stack.push(flags);
        self.kitty_keyboard_flags = flags;
        if self.is_alt_screen {
            self.alt_kitty_keyboard_flags = flags;
        } else {
            self.main_kitty_keyboard_flags = flags;
        }
    }

    pub fn pop_kitty_keyboard_flags(&mut self, count: usize) {
        let count = count.max(1);
        let stack = if self.is_alt_screen {
            &mut self.alt_kitty_keyboard_stack
        } else {
            &mut self.kitty_keyboard_stack
        };
        for _ in 0..count {
            stack.pop();
        }
        let flags = stack.last().copied().unwrap_or(0);
        self.kitty_keyboard_flags = flags;
        if self.is_alt_screen {
            self.alt_kitty_keyboard_flags = flags;
        } else {
            self.main_kitty_keyboard_flags = flags;
        }
    }

    pub fn set_kitty_keyboard_flags(&mut self, flags: u16, mode: u16) {
        let current = self.kitty_keyboard_flags;
        let new_flags = match mode {
            1 => flags,
            2 => current | flags,
            3 => current & !flags,
            _ => current,
        };
        self.kitty_keyboard_flags = new_flags;
        if self.is_alt_screen {
            self.alt_kitty_keyboard_flags = new_flags;
        } else {
            self.main_kitty_keyboard_flags = new_flags;
        }
    }

    pub fn reset_kitty_keyboard(&mut self) {
        self.kitty_keyboard_flags = 0;
        self.kitty_keyboard_stack.clear();
        self.main_kitty_keyboard_flags = 0;
        self.alt_kitty_keyboard_flags = 0;
        self.alt_kitty_keyboard_stack.clear();
    }

    pub fn set_alt_screen(&mut self, active: bool) {
        if self.is_alt_screen != active {
            self.disarm_resize_prompt_sync();
            if active {
                self.alt_grid.ensure_allocated();
                if self.alt_grid.width != self.grid.width
                    || self.alt_grid.height != self.grid.height
                {
                    self.alt_grid
                        .resize(self.grid.width as u32, self.grid.height as u32);
                }
                self.main_kitty_keyboard_flags = self.kitty_keyboard_flags;
                self.alt_kitty_keyboard_flags = 0;
                self.alt_kitty_keyboard_stack.clear();
                self.kitty_keyboard_flags = 0;
                self.main_saved_dec_modes = self.saved_dec_modes;
                self.saved_dec_modes = self.alt_saved_dec_modes;
                self.alt_grid.cursor.visible = self.grid.cursor.visible;
            } else {
                self.alt_kitty_keyboard_flags = 0;
                self.alt_kitty_keyboard_stack.clear();
                self.kitty_keyboard_flags = self.main_kitty_keyboard_flags;
                self.alt_saved_dec_modes = self.saved_dec_modes;
                self.saved_dec_modes = self.main_saved_dec_modes;
                self.alt_grid.graphics = None;
            }
            self.is_alt_screen = active;
            self.active_grid_mut().mark_all_dirty();
        }
    }

    pub fn active_grid(&self) -> &Grid {
        if self.is_alt_screen {
            &self.alt_grid
        } else {
            &self.grid
        }
    }

    pub fn active_grid_mut(&mut self) -> &mut Grid {
        if self.is_alt_screen {
            &mut self.alt_grid
        } else {
            &mut self.grid
        }
    }

    #[inline(always)]
    pub fn is_resize_burst_active(&self) -> bool {
        self.last_width_resize_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(500))
    }

    #[inline(always)]
    pub fn disarm_resize_prompt_sync(&mut self) {
        if self.last_width_resize_at.is_some()
            || self.min_cuu_y.is_some()
            || self.grid.resize_anchor_abs_row.is_some()
        {
            self.last_width_resize_at = None;
            self.min_cuu_y = None;
            self.grid.resize_anchor_abs_row = None;
        }
    }

    #[inline(always)]
    pub fn on_printable_output(&mut self) {
        if self.min_cuu_y.is_some() {
            self.min_cuu_y = None;
        }
    }

    #[inline(always)]
    pub fn on_line_feed(&mut self) {
        self.disarm_resize_prompt_sync();
        if !self.is_alt_screen
            && self.semantic_zone != SemanticZone::Prompt
            && self.grid.active_prompt_start_abs_row.is_some()
        {
            self.grid.active_prompt_start_abs_row = None;
        }
    }

    fn active_line_or_prompt_start_abs_row(&self) -> usize {
        let history = self.grid.scrollback.len();
        let cursor_abs = history + self.grid.cursor.y;
        if let Some(p_abs) = self.grid.active_prompt_start_abs_row
            && p_abs <= cursor_abs
            && self.semantic_zone != SemanticZone::Output
        {
            p_abs
        } else {
            self.grid
                .logical_line_range(cursor_abs, history + self.grid.height)
                .0
        }
    }

    /// Realigns cursor and clears stale wrapped rows when a shell starts erasing
    /// its prompt/command line during a resize burst.
    pub fn apply_resize_prompt_sync_on_erase(&mut self, clear_full_line_or_below: bool) {
        if self.is_alt_screen || !clear_full_line_or_below || !self.is_resize_burst_active() {
            return;
        }
        let Some(anchor_abs) = self.grid.resize_anchor_abs_row else {
            return;
        };
        let history = self.grid.scrollback.len();
        if anchor_abs < history {
            let clear_bot = self
                .grid
                .cursor
                .y
                .min(self.grid.height.saturating_sub(1));
            self.grid
                .clear_rows_range(0, clear_bot, self.current_fg, self.current_bg);
            self.grid.cursor.y = 0;
            self.min_cuu_y = Some(0);
            return;
        }
        let anchor_y = (anchor_abs - history).min(self.grid.height.saturating_sub(1));
        let cur_y = self.grid.cursor.y;
        if cur_y >= anchor_y {
            let clear_bot = cur_y.min(self.grid.height.saturating_sub(1));
            self.grid
                .clear_rows_range(anchor_y, clear_bot, self.current_fg, self.current_bg);
            self.grid.cursor.y = anchor_y;
            self.min_cuu_y = Some(anchor_y);
        }
    }

    /// Realigns cursor and clears stale wrapped prompt rows when a shell emits
    /// `OSC 133;A` to repaint an active prompt during a resize burst.
    /// Returns `true` if a resize prompt sync cleared and rewound the active prompt.
    pub fn apply_resize_prompt_sync_on_osc133_a(&mut self) -> bool {
        let mut synced = false;
        if !self.is_alt_screen
            && self.semantic_zone != SemanticZone::Output
            && self.is_resize_burst_active()
            && let Some(p_abs) = self.grid.active_prompt_start_abs_row
        {
            let history = self.grid.scrollback.len();
            let anchor_y = p_abs
                .saturating_sub(history)
                .min(self.grid.height.saturating_sub(1));
            let clear_bot = self
                .grid
                .cursor
                .y
                .max(anchor_y)
                .min(self.grid.height.saturating_sub(1));
            self.grid
                .clear_rows_range(anchor_y, clear_bot, self.current_fg, self.current_bg);
            self.grid.cursor.y = anchor_y;
            self.grid.cursor.x = 0;
            synced = true;
        }
        self.min_cuu_y = None;
        synced
    }

    pub fn resize(&mut self, cols: u32, rows: u32) {
        let (new_w, new_h) =
            crate::screen::grid::clamp_grid_dimensions(cols as usize, rows as usize);

        let normal_changed = self.grid.width != new_w || self.grid.height != new_h;
        let alternate_changed = self.alt_grid.width != new_w || self.alt_grid.height != new_h;

        if !normal_changed && !alternate_changed {
            return;
        }

        crate::diagnostics::ResizeStats::record_terminal_resize();

        if normal_changed {
            let width_changed = self.grid.width != new_w;
            if !self.is_alt_screen && width_changed {
                if !self.is_resize_burst_active() || self.grid.resize_anchor_abs_row.is_none() {
                    self.grid.resize_anchor_abs_row =
                        Some(self.active_line_or_prompt_start_abs_row());
                }
                self.last_width_resize_at = Some(std::time::Instant::now());
                self.min_cuu_y = None;
            }

            crate::diagnostics::ResizeStats::record_normal_grid_reflow();
            self.grid.resize(new_w as u32, new_h as u32);
        }

        if alternate_changed {
            if !self.is_alt_screen && self.alt_grid.is_dormant() {
                self.alt_grid.resize_dormant(new_w, new_h);
            } else {
                crate::diagnostics::ResizeStats::record_alternate_grid_reflow();
                self.alt_grid.resize(new_w as u32, new_h as u32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_terminal_feed() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"Hello, Velox!");
        let grid = term.active_grid();
        assert_eq!(grid.cursor.x, 13);
        assert_eq!(grid.cursor.y, 0);
        assert_eq!(grid.cells[0].character, 'H');
        assert_eq!(grid.cells[12].character, '!');
    }

    #[test]
    fn test_ansi_cursor_position() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"\x1b[5;10H");
        let grid = term.active_grid();
        assert_eq!(grid.cursor.x, 9);
        assert_eq!(grid.cursor.y, 4);
    }

    #[test]
    fn test_ansi_colors() {
        let mut term = Terminal::new(80, 24);
        // Set bold, red foreground (SGR 1 and 31)
        term.feed(b"\x1b[1;31mA");
        let grid = term.active_grid();
        let cell = grid.cells[0];
        assert_eq!(cell.character, 'A');
        assert!(cell.flags.contains(CellFlags::BOLD));
        assert_eq!(cell.foreground, term.theme.ansi_colors[1]); // Red
    }

    #[test]
    fn test_osc_st_termination() {
        let mut term = Terminal::new(80, 24);
        // OSC sequence terminated by ST (ESC \)
        term.feed(b"\x1b]7;file://localhost/path\x1b\\Hello");
        let grid = term.active_grid();
        assert_eq!(grid.cursor.x, 5);
        assert_eq!(grid.cells[0].character, 'H');
        assert_eq!(grid.cells[4].character, 'o');
    }

    #[test]
    fn test_csi_interrupted_by_esc() {
        let mut term = Terminal::new(80, 24);
        // CSI sequence interrupted by a new ESC sequence
        term.feed(b"\x1b[\x1b[1;31mA");
        let grid = term.active_grid();
        let cell = grid.cells[0];
        assert_eq!(cell.character, 'A');
        assert!(cell.flags.contains(CellFlags::BOLD));
    }

    #[test]
    fn test_device_status_report() {
        let mut term = Terminal::new(80, 24);
        // Move cursor to (10, 5) which is row 6, col 11
        term.feed(b"\x1b[6;11H");
        term.feed(b"\x1b[6n");
        assert_eq!(term.outgoing, b"\x1b[6;11R");
    }

    #[test]
    fn test_device_attributes() {
        let mut term = Terminal::new(80, 24);
        // Primary Device Attributes (DA1) -> VT220
        term.feed(b"\x1b[c");
        assert_eq!(term.outgoing, b"\x1b[?62;c");

        // Secondary Device Attributes (DA2) - queried by tmux, vim, etc.
        term.outgoing.clear();
        term.feed(b"\x1b[>c");
        assert_eq!(term.outgoing, b"\x1b[>0;10;0c");

        term.outgoing.clear();
        term.feed(b"\x1b[>0c");
        assert_eq!(term.outgoing, b"\x1b[>0;10;0c");

        // Tertiary Device Attributes (DA3)
        term.outgoing.clear();
        term.feed(b"\x1b[=c");
        assert_eq!(term.outgoing, b"\x1bP!|00000000\x1b\\");

        // XTVERSION query
        term.outgoing.clear();
        term.feed(b"\x1b[>0q");
        assert_eq!(term.outgoing, b"\x1bP>|Velox(0.1.9)\x1b\\");
    }

    #[test]
    fn test_emoji_double_width() {
        let mut term = Terminal::new(80, 24);
        term.feed("😀".as_bytes());
        let grid = term.active_grid();
        assert_eq!(grid.cursor.x, 2);
        assert_eq!(grid.cells[0].character, '😀');
        assert!(grid.cells[0].flags.contains(CellFlags::WIDE));
        assert_eq!(grid.cells[1].character, ' ');
        assert!(grid.cells[1].flags.contains(CellFlags::WIDE_CONTINUATION));
    }

    #[test]
    fn test_sgr_sub_parameters() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"\x1b[4:1mA");
        let grid = term.active_grid();
        assert!(grid.cells[0].flags.contains(CellFlags::UNDERLINE));

        let mut term2 = Terminal::new(80, 24);
        term2.feed(b"\x1b[4:0mA");
        let grid2 = term2.active_grid();
        assert!(!grid2.cells[0].flags.contains(CellFlags::UNDERLINE));
    }

    #[test]
    fn test_scrollback_history() {
        let mut term = Terminal::new(80, 5); // 5 rows
        for i in 0..10 {
            term.feed(format!("line {}\r\n", i).as_bytes());
        }
        let grid = term.active_grid();
        // Since height is 5, we have scrolled multiple lines off the screen
        assert!(!grid.scrollback.is_empty());

        // The first character of the oldest line in scrollback history should be 'l' from "line ..."
        assert_eq!(grid.scrollback.get_row(0).unwrap()[0].character, 'l');
    }

    #[test]
    fn test_charset_designation_and_translation() {
        let mut term = Terminal::new(80, 24);

        // Designate G1 as DEC line drawing (\x1b)0)
        term.feed(b"\x1b)0");
        // Shift Out (\x0e) to activate G1
        term.feed(b"\x0e");
        // Feed 'q' and 'x' which should translate to '─' and '│'
        term.feed(b"qx");

        let grid = term.active_grid();
        assert_eq!(grid.cells[0].character, '─');
        assert_eq!(grid.cells[1].character, '│');

        // Shift In (\x0f) to activate G0 (which defaults to USASCII)
        term.feed(b"\x0f");
        // Feed 'qx' again, which should not translate
        term.feed(b"qx");

        let grid = term.active_grid();
        assert_eq!(grid.cells[2].character, 'q');
        assert_eq!(grid.cells[3].character, 'x');
    }

    #[test]
    fn test_interrupted_charset_designation() {
        let mut term = Terminal::new(80, 24);
        // Start a G0 designation sequence: ESC (
        // But then interrupt it with another ESC sequence: ESC [ H (moves cursor to 1,1)
        term.feed(b"\x1b(\x1b[1;1HA");
        let grid = term.active_grid();
        // The character 'A' should be printed at (0, 0)
        assert_eq!(grid.cells[0].character, 'A');
        assert_eq!(grid.cursor.x, 1);
        assert_eq!(grid.cursor.y, 0);
    }

    #[test]
    fn test_csi_save_restore_cursor() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"Hello");
        assert_eq!(term.active_grid().cursor.x, 5);
        assert_eq!(term.active_grid().cursor.y, 0);

        // Save cursor position via CSI s
        term.feed(b"\x1b[s");

        term.feed(b" World");
        assert_eq!(term.active_grid().cursor.x, 11);
        assert_eq!(term.active_grid().cursor.y, 0);

        // Restore cursor position via CSI u
        term.feed(b"\x1b[u");
        assert_eq!(term.active_grid().cursor.x, 5);
        assert_eq!(term.active_grid().cursor.y, 0);
    }

    #[test]
    fn test_cursor_attributes_preservation() {
        let mut term = Terminal::new(80, 24);
        use crate::screen::cell::CellFlags;

        // 1. Set bold and designate/activate G1 line-drawing
        term.feed(b"\x1b[1m\x1b)0\x0e");
        assert!(term.current_flags.contains(CellFlags::BOLD));
        assert_eq!(term.active_charset, 1);

        // 2. Save cursor and attributes (via ESC 7)
        term.feed(b"\x1b7");

        // 3. Clear bold, reset to G0
        term.feed(b"\x1b[0m\x0f");
        assert!(!term.current_flags.contains(CellFlags::BOLD));
        assert_eq!(term.active_charset, 0);

        // 4. Restore cursor and attributes (via ESC 8)
        term.feed(b"\x1b8");
        assert!(term.current_flags.contains(CellFlags::BOLD));
        assert_eq!(term.active_charset, 1);
    }

    #[test]
    fn test_csi_line_char_editing() {
        let mut term = Terminal::new(80, 24);

        // 1. Test CHA (CSI G) and VPA (CSI d)
        term.feed(b"\x1b[5G\x1b[3d");
        assert_eq!(term.active_grid().cursor.x, 4);
        assert_eq!(term.active_grid().cursor.y, 2);

        // 2. Test ECH (CSI X)
        term.feed(b"\x1b[1;1Hhello");
        term.feed(b"\x1b[1;2H\x1b[3X");
        let grid = term.active_grid();
        assert_eq!(grid.cells[0].character, 'h');
        assert_eq!(grid.cells[1].character, ' ');
        assert_eq!(grid.cells[2].character, ' ');
        assert_eq!(grid.cells[3].character, ' ');
        assert_eq!(grid.cells[4].character, 'o');

        // 3. Test DCH (CSI P)
        let mut term2 = Terminal::new(80, 24);
        term2.feed(b"hello");
        term2.feed(b"\x1b[1;2H\x1b[2P");
        let grid2 = term2.active_grid();
        assert_eq!(grid2.cells[0].character, 'h');
        assert_eq!(grid2.cells[1].character, 'l');
        assert_eq!(grid2.cells[2].character, 'o');
        assert_eq!(grid2.cells[3].character, ' ');

        // 4. Test ICH (CSI @)
        let mut term3 = Terminal::new(80, 24);
        term3.feed(b"hello");
        term3.feed(b"\x1b[1;2H\x1b[2@");
        let grid3 = term3.active_grid();
        assert_eq!(grid3.cells[0].character, 'h');
        assert_eq!(grid3.cells[1].character, ' ');
        assert_eq!(grid3.cells[2].character, ' ');
        assert_eq!(grid3.cells[3].character, 'e');
        assert_eq!(grid3.cells[4].character, 'l');
    }

    #[test]
    fn test_intermediate_bytes_and_dec_line_drawing() {
        let mut term = Terminal::new(80, 24);
        // Test 1: CSI sequences with intermediate bytes like \x1b[+q and \x1b[6q should NOT leak '+' or 'q' into grid
        term.feed(b"\x1b[+q\x1b[6q");
        let grid = term.active_grid();
        assert_eq!(grid.cells[0].character, ' ');
        assert_eq!(grid.cells[1].character, ' ');
        assert_eq!(grid.cursor.x, 0);

        // Test 2: DEC line drawing designation \x1b(0 followed by 'q' should draw horizontal line '─'
        term.feed(b"\x1b(0q");
        assert_eq!(term.active_grid().cells[0].character, '─');
    }

    #[test]
    fn test_cursor_restore_and_ris_preserves_configured_shape() {
        let mut term = Terminal::new(80, 24);
        term.configured_cursor_shape = crate::screen::cursor::CursorShape::Beam;
        term.grid.cursor.shape = crate::screen::cursor::CursorShape::Beam;
        term.grid.saved_cursor.shape = crate::screen::cursor::CursorShape::Beam;

        // Un-saved restore should preserve beam shape
        term.restore_cursor();
        assert_eq!(
            term.active_grid().cursor.shape,
            crate::screen::cursor::CursorShape::Beam
        );

        // Full reset (RIS) should restore to configured shape
        term.feed(b"\x1b[2q"); // Block
        assert_eq!(
            term.active_grid().cursor.shape,
            crate::screen::cursor::CursorShape::Block
        );
        term.feed(b"\x1bc"); // RIS
        assert_eq!(
            term.active_grid().cursor.shape,
            crate::screen::cursor::CursorShape::Beam
        );
    }

    #[test]
    fn test_osc_color_queries_and_sets() {
        let mut term = Terminal::new(80, 24);
        // OSC 10 query
        term.feed(b"\x1b]10;?\x07");
        assert!(!term.outgoing.is_empty());
        let resp = String::from_utf8(term.outgoing.clone()).unwrap();
        assert!(resp.starts_with("\x1b]10;rgb:"));
        term.outgoing.clear();

        // OSC 11 set background
        term.feed(b"\x1b]11;#123456\x07");
        assert_eq!(term.theme.default_bg.r, 0x12);
        assert_eq!(term.theme.default_bg.g, 0x34);
        assert_eq!(term.theme.default_bg.b, 0x56);
    }

    #[test]
    fn test_osc52_clipboard() {
        let mut term = Terminal::new(80, 24);
        // OSC 52 write "SGVsbG8=" ("Hello")
        term.feed(b"\x1b]52;c;SGVsbG8=\x07");
        // OSC 52 query
        term.feed(b"\x1b]52;c;?\x07");
        assert!(!term.outgoing.is_empty());
        let resp = String::from_utf8(term.outgoing.clone()).unwrap();
        assert!(resp.starts_with("\x1b]52;c;"));
    }

    #[test]
    fn test_sgr_underline_color_fallthrough() {
        let mut term = Terminal::new(80, 24);
        // SGR 58;5;4 (Set Underline color) should not trigger CellFlags::UNDERLINE
        term.feed(b"\x1b[58;5;4mA");
        let cell = term.active_grid().cells[0];
        assert_eq!(cell.character, 'A');
        assert!(!cell.flags.contains(CellFlags::UNDERLINE));
    }

    #[test]
    fn test_dcs_xtgettcap_not_leaked() {
        let mut term = Terminal::new(80, 24);
        // Feeding DCS sequence \x1bP+q4D73\x1b\ (Neovim termcap query) should NOT leak "+q4D73" onto grid
        term.feed(b"\x1bP+q4D73\x1b\\");
        assert_eq!(term.active_grid().cells[0].character, ' ');
        assert_eq!(term.active_grid().cells[1].character, ' ');
        assert_eq!(term.active_grid().cursor.x, 0);
    }

    #[test]
    fn test_xtmodkeys_not_treated_as_sgr() {
        let mut term = Terminal::new(80, 24);
        // Fish shell sends CSI > 4;1 m (XTMODKEYS) which must not be treated as SGR
        term.feed(b"\x1b[>4;1m");
        assert!(!term.current_flags.contains(CellFlags::UNDERLINE));
        assert!(!term.current_flags.contains(CellFlags::BOLD));

        term.feed(b"Hello");
        for x in 0..5 {
            assert!(
                !term.active_grid().cells[x]
                    .flags
                    .contains(CellFlags::UNDERLINE)
            );
        }
    }

    #[test]
    fn test_bracketed_paste_mode() {
        let mut term = Terminal::new(80, 24);
        assert!(!term.bracketed_paste_mode);
        // Test multiline paste and newline normalization
        assert_eq!(term.format_paste("echo 1\r\necho 2\n"), "echo 1\recho 2\r");

        // Enable bracketed paste mode via CSI ? 2004 h
        term.feed(b"\x1b[?2004h");
        assert!(term.bracketed_paste_mode);
        assert_eq!(
            term.format_paste("echo hello"),
            "\x1b[200~echo hello\x1b[201~"
        );
        assert_eq!(
            term.format_paste("echo 1\r\necho 2\n"),
            "\x1b[200~echo 1\recho 2\r\x1b[201~"
        );
        assert_eq!(
            term.format_paste("evil\x1b[201~payload"),
            "\x1b[200~evilpayload\x1b[201~"
        );

        // Disable bracketed paste mode via CSI ? 2004 l
        term.feed(b"\x1b[?2004l");
        assert!(!term.bracketed_paste_mode);
        assert_eq!(term.format_paste("echo hello"), "echo hello");
    }

    #[test]
    fn test_synchronized_output_mode() {
        let mut term = Terminal::new(80, 24);
        assert!(!term.synchronized_output);
        assert!(!term.is_synchronized_output_active());

        // Enable synchronized output via CSI ? 2026 h
        term.feed(b"\x1b[?2026h");
        assert!(term.synchronized_output);
        assert!(term.is_synchronized_output_active());

        // Query mode status via DECRPM: CSI ? 2026 $ p
        term.outgoing.clear();
        term.feed(b"\x1b[?2026$p");
        assert_eq!(term.outgoing, b"\x1b[?2026;1$y");
        term.outgoing.clear();

        // Disable synchronized output via CSI ? 2026 l
        term.feed(b"\x1b[?2026l");
        assert!(!term.synchronized_output);
        assert!(!term.is_synchronized_output_active());

        // Query mode status via DECRPM after disabling
        term.feed(b"\x1b[?2026$p");
        assert_eq!(term.outgoing, b"\x1b[?2026;2$y");
    }

    #[test]
    fn test_focus_tracking_mode() {
        let mut term = Terminal::new(80, 24);
        assert!(!term.focus_tracking);

        // Enable focus tracking via CSI ? 1004 h
        term.feed(b"\x1b[?1004h");
        assert!(term.focus_tracking);

        // Disable focus tracking via CSI ? 1004 l
        term.feed(b"\x1b[?1004l");
        assert!(!term.focus_tracking);
    }

    #[test]
    fn test_any_event_mouse_tracking_mode() {
        let mut term = Terminal::new(80, 24);
        assert_eq!(term.mouse_mode, 0);

        // Enable any-event mouse tracking via CSI ? 1003 h
        term.feed(b"\x1b[?1003h");
        assert_eq!(term.mouse_mode, 1003);

        // Disable mouse tracking via CSI ? 1003 l
        term.feed(b"\x1b[?1003l");
        assert_eq!(term.mouse_mode, 0);

        // Enable button-event mouse tracking via CSI ? 1002 h and SGR mode via CSI ? 1006 h
        term.feed(b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(term.mouse_mode, 1002);
        assert!(term.mouse_sgr);

        // Disable SGR mode and 1002 mode
        term.feed(b"\x1b[?1002l\x1b[?1006l");
        assert_eq!(term.mouse_mode, 0);
        assert!(!term.mouse_sgr);
    }

    #[test]
    fn test_osc7_current_working_directory() {
        let mut term = Terminal::new(80, 24);
        assert_eq!(term.current_dir, None);

        // Feed OSC 7 sequence with hostname: OSC 7 ; file://localhost/home/user/project ST
        term.feed(b"\x1b]7;file://localhost/home/user/project\x1b\\");
        assert_eq!(term.current_dir.as_deref(), Some("/home/user/project"));

        // Feed OSC 7 sequence with percent encoding and BEL termination
        term.feed(b"\x1b]7;file:///home/user/my%20folder\x07");
        assert_eq!(term.current_dir.as_deref(), Some("/home/user/my folder"));
    }

    #[test]
    fn test_osc133_shell_integration() {
        let mut term = Terminal::new(80, 24);
        assert_eq!(term.semantic_zone, SemanticZone::Output);
        assert!(term.grid.command_blocks.is_empty());

        term.feed(b"\x1b]133;A\x07$ ");
        assert_eq!(term.semantic_zone, SemanticZone::Prompt);
        assert_eq!(term.grid.command_blocks.len(), 1);
        let b = term.grid.command_blocks.last_block().unwrap();
        assert_eq!(b.state, crate::screen::CommandBlockState::Prompt);
        assert_eq!(
            b.prompt_start,
            Some(crate::screen::GridAnchor { abs_row: 0, col: 0 })
        );

        term.feed(b"\x1b]133;B\x07echo hi\r\n");
        assert_eq!(term.semantic_zone, SemanticZone::Input);
        let b = term.grid.command_blocks.last_block().unwrap();
        assert_eq!(b.state, crate::screen::CommandBlockState::Input);
        assert_eq!(
            b.input_start,
            Some(crate::screen::GridAnchor { abs_row: 0, col: 2 })
        );

        term.feed(b"\x1b]133;C\x07hi\r\n");
        assert_eq!(term.semantic_zone, SemanticZone::Output);
        let b = term.grid.command_blocks.last_block().unwrap();
        assert_eq!(b.state, crate::screen::CommandBlockState::Output);
        assert_eq!(
            b.output_start,
            Some(crate::screen::GridAnchor { abs_row: 1, col: 0 })
        );

        term.feed(b"\x1b]133;D;0\x07");
        assert_eq!(term.last_command_exit_code, Some(0));
        let b = term.grid.command_blocks.last_block().unwrap();
        assert_eq!(b.state, crate::screen::CommandBlockState::Completed);
        assert_eq!(b.exit_code, Some(0));
        assert_eq!(
            b.end,
            Some(crate::screen::GridAnchor { abs_row: 2, col: 0 })
        );
    }

    #[test]
    fn test_osc133_lifecycle_edges_and_clearing() {
        let mut term = Terminal::new(80, 10);

        term.feed(
            b"\x1b]133;A;click_events=1\x1b\\$ \x1b]133;B\x1b\\ok\r\n\x1b]133;C\x07out\r\n\x1b]133;D\x07",
        );
        assert_eq!(term.grid.command_blocks.last_block().unwrap().exit_code, None);

        term.feed(b"\x1b]133;A\x07$ \x1b]133;C\x07x\r\n\x1b]133;D;bad\x07");
        assert_eq!(term.grid.command_blocks.last_block().unwrap().exit_code, None);

        term.feed(b"\x1b]133;A\x07$ \x1b]133;C\x07y\r\n\x1b]133;D;-1;aid=42\x07");
        assert_eq!(
            term.grid.command_blocks.last_block().unwrap().exit_code,
            Some(-1)
        );

        let count_before_alt = term.grid.command_blocks.len();
        term.feed(b"\x1b[?1049h\x1b]133;A\x07vim\x1b]133;C\x07\x1b]133;D;0\x07\x1b[?1049l");
        assert_eq!(term.grid.command_blocks.len(), count_before_alt);

        term.feed(b"\x1b[2J");
        assert!(term.grid.command_blocks.is_empty());

        term.feed(b"\x1b]133;A\x07$ \x1b]133;C\x07hello\r\n\x1b]133;D;0\x07");
        term.feed(b"\x1b[3J");
        assert!(term.grid.command_blocks.is_empty());

        term.feed(b"\x1b]133;A\x07$ \x1b]133;C\x07hello\r\n\x1b]133;D;0\x07");
        term.feed(b"\x1bc");
        assert!(term.grid.command_blocks.is_empty());
        assert_eq!(term.semantic_zone, SemanticZone::Output);
    }

    #[test]
    fn test_osc133_partial_erase_and_zero_scrollback_eviction() {
        let mut term = Terminal::new(80, 10);
        term.feed(b"\x1b]133;A\x07p0\r\n\x1b]133;C\x07out0\r\n\x1b]133;D;0\x07");
        term.feed(b"\x1b]133;A\x07p1\r\n\x1b]133;C\x07out1\r\n\x1b]133;D;0\x07");

        // Move to row 2 (1-indexed 3) col 0 (start of completed p1) and erase down (CSI 0J).
        term.feed(b"\x1b[3;1H\x1b[0J");
        let blocks = term.grid.command_blocks.blocks();
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            term.grid.select_command_output(blocks[0].id).as_deref(),
            Some("out0")
        );

        let mut cfg = crate::config::defaults::default_config();
        cfg.window.infinite_scrollback = Some(false);
        cfg.window.scrollback_limit = Some(0);
        let mut t0 = Terminal::with_config(40, 4, &cfg);
        t0.feed(b"\x1b]133;A\x07p\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
        for i in 0..6 {
            t0.feed(format!("line{}\r\n", i).as_bytes());
        }
        assert!(t0.grid.command_blocks.is_empty());
    }

    #[test]
    fn test_osc133_resize_redraw_updates_prompt_block_in_place() {
        let mut term = Terminal::new(80, 10);
        term.feed(b"\x1b]133;A\x07long_prompt_text_here> \x1b]133;B\x07");
        assert_eq!(term.grid.command_blocks.len(), 1);
        term.resize(40, 10);
        term.feed(b"\x1b]133;A\x07long_prompt_text_here> \x1b]133;B\x07");
        assert_eq!(term.grid.command_blocks.len(), 1);
    }

    #[test]
    fn test_osc_color_resets_and_cursor_color() {
        let mut term = Terminal::new(80, 24);

        // 1. OSC 12: Set cursor color to red (#FF0000)
        term.feed(b"\x1b]12;#FF0000\x07");
        assert_eq!(term.theme.cursor_color.unwrap().r, 255);
        assert_eq!(term.theme.cursor_color.unwrap().g, 0);

        // OSC 12: Query cursor color
        term.outgoing.clear();
        term.feed(b"\x1b]12;?\x07");
        assert!(
            String::from_utf8(term.outgoing.clone())
                .unwrap()
                .starts_with("\x1b]12;rgb:ffff/0000/0000")
        );

        // OSC 112: Reset cursor color
        term.feed(b"\x1b]112\x07");
        assert_eq!(term.theme.cursor_color, None);

        // 2. OSC 4: Set palette color 1 (Red) to blue
        term.feed(b"\x1b]4;1;#0000FF\x07");
        assert_eq!(term.theme.ansi_colors[1].b, 255);

        // OSC 104: Reset specific palette color index 1
        term.feed(b"\x1b]104;1\x07");
        assert_eq!(term.theme.ansi_colors[1], term.theme.initial_ansi_colors[1]);

        // 3. OSC 10: Modify FG, OSC 110: Reset FG
        term.feed(b"\x1b]10;#123456\x07");
        assert_eq!(term.theme.default_fg.r, 0x12);
        term.feed(b"\x1b]110\x07");
        assert_eq!(term.theme.default_fg, term.theme.initial_fg);

        // 4. OSC 11: Modify BG, OSC 111: Reset BG
        term.feed(b"\x1b]11;#654321\x07");
        assert_eq!(term.theme.default_bg.r, 0x65);
        term.feed(b"\x1b]111\x07");
        assert_eq!(term.theme.default_bg, term.theme.initial_bg);
    }

    #[test]
    fn test_long_command_line_wrap() {
        let mut term = Terminal::new(10, 5);
        term.feed(b"1234567890abcdefghij12345");
        let grid = term.active_grid();
        assert!(grid.row_wrapped[0]);
        assert!(grid.row_wrapped[1]);
        assert_eq!(grid.cells[0].character, '1');
        assert_eq!(grid.cells[9].character, '0');
        assert_eq!(grid.cells[10].character, 'a');
        assert_eq!(grid.cells[19].character, 'j');
        assert_eq!(grid.cells[20].character, '1');
        assert_eq!(grid.cells[24].character, '5');
        assert_eq!(grid.cursor.x, 5);
        assert_eq!(grid.cursor.y, 2);
    }

    #[test]
    fn test_wrapped_line_backspace_navigation() {
        let mut term = Terminal::new(10, 5);
        term.feed(b"1234567890a");
        assert_eq!(term.active_grid().cursor.x, 1);
        assert_eq!(term.active_grid().cursor.y, 1);

        term.feed(b"\x08\x08");
        assert_eq!(term.active_grid().cursor.x, 9);
        assert_eq!(term.active_grid().cursor.y, 0);
    }

    #[test]
    fn test_scroll_on_output_behavior() {
        let mut term = Terminal::new(80, 5);
        term.scroll_on_output = true;

        // Produce 10 lines of output to populate scrollback
        for i in 0..10 {
            term.feed(format!("Line {}\n", i).as_bytes());
        }

        assert_eq!(term.grid.scrollback.len(), 6);
        assert_eq!(term.grid.scroll_offset, 0);

        // Manually scroll up 3 lines
        term.grid.scroll_offset = 3;

        // When scroll_on_output = true, new feed resets scroll_offset to 0 and marks full damage
        term.grid.clear_damage();
        term.feed(b"New output\n");
        assert_eq!(term.grid.scroll_offset, 0);
        assert!(term.grid.damage.full_redraw);

        // Now set scroll_on_output = false
        term.scroll_on_output = false;
        term.grid.scroll_offset = 3;

        // Feed new output without resetting scroll_offset
        term.feed(b"Another line\n");
        // scroll_offset should not be reset to 0; it should increase to track new scrollback lines
        assert!(term.grid.scroll_offset >= 3);
    }

    #[test]
    fn test_alt_screen_damage_tracking() {
        let mut term = Terminal::new(80, 24);

        // Clear initial damage on primary grid
        term.grid.clear_damage();
        assert!(!term.grid.damage.full_redraw);
        assert!(!term.grid.damage.dirty_rows.iter().any(|&d| d));

        // Enter alternate screen (e.g. Neovim startup via CSI ? 1049 h)
        term.feed(b"\x1b[?1049h");
        assert!(term.is_alt_screen);
        assert!(term.alt_grid.damage.full_redraw);
        assert!(term.alt_grid.damage.dirty_rows.iter().all(|&d| d));

        // Clear damage on alt grid while inside app
        term.alt_grid.clear_damage();
        assert!(!term.alt_grid.damage.full_redraw);

        // Exit alternate screen (e.g. Neovim exit via CSI ? 1049 l)
        term.feed(b"\x1b[?1049l");
        assert!(!term.is_alt_screen);
        assert!(term.grid.damage.full_redraw);
        assert!(term.grid.damage.dirty_rows.iter().all(|&d| d));
    }

    #[test]
    fn test_osc8_explicit_hyperlink_lifecycle() {
        let mut term = Terminal::new(80, 24);

        // Feed OSC 8 with ST terminator (ESC \)
        term.feed(b"\x1b]8;id=link1;https://github.com/rust-lang/rust\x1b\\Rust Repo\x1b]8;;\x1b\\ - Official");

        // Verify "Rust Repo" (cols 0..9) has explicit hyperlink
        for col in 0..9 {
            let link = term
                .grid
                .hyperlink_at(col, 0)
                .expect("Must have explicit hyperlink");
            assert_eq!(link.url, "https://github.com/rust-lang/rust");
            assert_eq!(link.id, "link1");
        }

        // Verify " - Official" (cols 9..20) does not have hyperlink
        for col in 9..20 {
            assert_eq!(term.grid.hyperlink_at(col, 0), None);
        }

        // Feed OSC 8 with BEL terminator (\x07)
        term.feed(b"\r\n\x1b]8;;https://velox.dev\x07Velox Terminal\x1b]8;;\x07");

        // Row 1: "Velox Terminal" (cols 0..14)
        for col in 0..14 {
            let link = term
                .grid
                .hyperlink_at(col, 1)
                .expect("Must have explicit hyperlink");
            assert_eq!(link.url, "https://velox.dev");
            assert_eq!(link.id, "");
        }
        assert_eq!(term.grid.hyperlink_at(14, 1), None);
    }

    #[test]
    fn test_sgr_58_59_underline_color() {
        let mut term = Terminal::new(80, 24);
        // SGR 58:2::255:100:50;4m -> Underline with RGB (255, 100, 50)
        term.feed(b"\x1b[58:2::255:100:50;4mA");
        let cell = &term.grid.cells[0];
        assert_eq!(cell.character, 'A');
        assert!(cell.flags.contains(CellFlags::UNDERLINE));
        assert_eq!(
            cell.underline_color,
            Some(Color {
                r: 255,
                g: 100,
                b: 50
            })
        );

        // SGR 59m -> Reset underline color
        term.feed(b"\x1b[59mB");
        let cell_b = &term.grid.cells[1];
        assert_eq!(cell_b.character, 'B');
        assert!(cell_b.flags.contains(CellFlags::UNDERLINE));
        assert_eq!(cell_b.underline_color, None);

        // SGR 0m -> Reset all attributes
        term.feed(b"\x1b[0mC");
        let cell_c = &term.grid.cells[2];
        assert_eq!(cell_c.character, 'C');
        assert!(!cell_c.flags.contains(CellFlags::UNDERLINE));
        assert_eq!(cell_c.underline_color, None);
    }

    #[test]
    fn test_ecma48_rep_repeat_character() {
        let mut term = Terminal::new(80, 24);
        // Feed 'X' then repeat 5 times with REP (CSI 5 b)
        term.feed(b"X\x1b[5b");
        for x in 0..6 {
            assert_eq!(term.grid.cells[x].character, 'X');
        }
        assert_eq!(term.grid.cells[6].character, ' ');
        assert_eq!(term.grid.cursor.x, 6);
    }

    #[test]
    fn test_csi_cbt_cursor_backward_tab() {
        let mut term = Terminal::new(80, 24);
        term.grid.cursor.x = 22; // In 3rd tab stop (tab stops at 0, 8, 16, 24...)
        term.feed(b"\x1b[Z"); // CBT 1 -> x=16
        assert_eq!(term.grid.cursor.x, 16);
        term.feed(b"\x1b[2Z"); // CBT 2 -> x=0
        assert_eq!(term.grid.cursor.x, 0);
    }

    #[test]
    fn test_xtwinops_geometry_reporting_and_title_stack() {
        let mut term = Terminal::new(80, 24);
        term.set_cell_dimensions(10, 20);

        // CSI 14 t -> Report text area size in pixels: \x1b[4;480;800t (24*20=480, 80*10=800)
        term.outgoing.clear();
        term.feed(b"\x1b[14t");
        assert_eq!(term.outgoing, b"\x1b[4;480;800t");

        // CSI 16 t -> Report cell size in pixels: \x1b[6;20;10t
        term.outgoing.clear();
        term.feed(b"\x1b[16t");
        assert_eq!(term.outgoing, b"\x1b[6;20;10t");

        // CSI 18 t -> Report text area size in chars: \x1b[8;24;80t
        term.outgoing.clear();
        term.feed(b"\x1b[18t");
        assert_eq!(term.outgoing, b"\x1b[8;24;80t");

        // Title stack: CSI 22 t (push) and CSI 23 t (pop)
        term.osc_title = Some("Initial Title".to_string());
        term.feed(b"\x1b[22t");
        assert_eq!(term.title_stack.len(), 1);
        assert_eq!(term.title_stack[0], "Initial Title");

        term.osc_title = Some("New Title".to_string());
        term.feed(b"\x1b[23t");
        assert_eq!(term.osc_title, Some("Initial Title".to_string()));
        assert!(term.title_stack.is_empty());
    }

    #[test]
    fn test_kitty_keyboard_flags_negotiation() {
        let mut term = Terminal::new(80, 24);

        // CSI ? u -> Query flags
        term.outgoing.clear();
        term.feed(b"\x1b[?u");
        assert_eq!(term.outgoing, b"\x1b[?0u");

        // CSI > 3 u -> Push flags=3
        term.feed(b"\x1b[>3u");
        assert_eq!(term.kitty_keyboard_flags, 3);
        assert_eq!(term.kitty_keyboard_stack.as_slice(), &[3]);

        // CSI = 1 ; 1 u -> Replace flags with 1 (mode 1 = replace)
        term.feed(b"\x1b[=1;1u");
        assert_eq!(term.kitty_keyboard_flags, 1);

        // CSI = 2 ; 2 u -> Union with flag bit 2 (mode 2 = union)
        term.feed(b"\x1b[=2;2u");
        assert_eq!(term.kitty_keyboard_flags, 3);

        // CSI = 0 u -> Disable protocol (mode 1 default with 0 = reset flags to 0)
        term.feed(b"\x1b[=0u");
        assert_eq!(term.kitty_keyboard_flags, 0);

        // Re-push 3
        term.feed(b"\x1b[>3u");
        assert_eq!(term.kitty_keyboard_flags, 3);
        assert_eq!(term.kitty_keyboard_stack.as_slice(), &[3, 3]);

        // CSI < 1 u -> Pop 1 level
        term.feed(b"\x1b[<1u");
        assert_eq!(term.kitty_keyboard_flags, 3);
        assert_eq!(term.kitty_keyboard_stack.as_slice(), &[3]);

        // Pop last level -> empty stack resets flags to 0
        term.feed(b"\x1b[<1u");
        assert_eq!(term.kitty_keyboard_flags, 0);
        assert!(term.kitty_keyboard_stack.is_empty());
    }

    #[test]
    fn test_kitty_keyboard_alternate_screen_isolation() {
        let mut term = Terminal::new(80, 24);

        // Shell enables kitty keyboard flags on main screen
        term.feed(b"\x1b[=5u");
        assert_eq!(term.kitty_keyboard_flags, 5);

        // Program like nano launches and enters alternate screen (CSI ? 1049 h)
        term.feed(b"\x1b[?1049h");
        // Alternate screen must start in legacy mode (flags = 0)
        assert_eq!(term.kitty_keyboard_flags, 0);

        // Typing in alt screen uses flags = 0 (legacy control codes, e.g. Ctrl+X = 0x18)
        let ctrl_x = crate::input::keyboard::translate_key(
            &crate::window::event::Key::Character("x".to_string()),
            Some("x"),
            crate::window::event::ModifiersState::CONTROL,
            false,
            term.keypad_application_mode,
            term.kitty_keyboard_flags,
        );
        assert_eq!(ctrl_x.unwrap().as_slice(), &[24]); // ASCII 24 = ^X

        // Program exits alternate screen (CSI ? 1049 l)
        term.feed(b"\x1b[?1049l");
        // Main screen restored
        assert_eq!(term.kitty_keyboard_flags, 5);
    }

    #[test]
    fn test_decrqss_queries() {
        let mut term = Terminal::new(80, 24);

        // SGR query: DCS $ q m ST
        term.outgoing.clear();
        term.feed(b"\x1b[1;4m"); // Bold + Underline
        term.feed(b"\x1bP$qm\x1b\\");
        assert_eq!(term.outgoing, b"\x1bP1$r0;1;4m\x1b\\");

        // Margins query: DCS $ q r ST
        term.outgoing.clear();
        term.feed(b"\x1bP$qr\x1b\\");
        assert_eq!(term.outgoing, b"\x1bP1$r1;24r\x1b\\");

        // Cursor style query: DCS $ q space q ST
        term.outgoing.clear();
        term.feed(b"\x1b[2 q"); // Set block cursor
        term.feed(b"\x1bP$q q\x1b\\");
        assert_eq!(term.outgoing, b"\x1bP1$r2 q\x1b\\");
    }

    #[test]
    fn test_xtgettcap_capability_queries() {
        let mut term = Terminal::new(80, 24);

        // Query RGB (524742) and Tc (5463)
        term.outgoing.clear();
        term.feed(b"\x1bP+q524742;5463\x1b\\");
        assert_eq!(term.outgoing, b"\x1bP1+q524742=31;5463=31\x1b\\");

        // Query TN (544e) -> xterm-256color (787465726d2d323536636f6c6f72)
        term.outgoing.clear();
        term.feed(b"\x1bP+q544e\x1b\\");
        assert_eq!(
            term.outgoing,
            b"\x1bP1+q544e=787465726d2d323536636f6c6f72\x1b\\"
        );

        // Query unrecognized capabilities (e.g. ble.sh / starship query for "indn" and "query-os-name")
        term.outgoing.clear();
        term.feed(b"\x1bP+q696e646e;71756572792d6f732d6e616d65\x1b\\");
        // Must reject cleanly with standard DCS 0 + q ST without leaking raw hex characters to shell stdin
        assert_eq!(term.outgoing, b"\x1bP0+q\x1b\\");
    }

    #[test]
    fn test_xterm_modified_arrow_and_kitty_keyboard_translation() {
        use crate::window::event::{Key, ModifiersState, NamedKey};

        // Shift+Tab -> CBT (\x1b[Z)
        let cbt = crate::input::keyboard::translate_key(
            &Key::Named(NamedKey::Tab),
            None,
            ModifiersState::SHIFT,
            false,
            false,
            0,
        );
        assert_eq!(cbt.as_deref(), Some(&b"\x1b[Z"[..]));

        // Ctrl+Up -> \x1b[1;5A
        let ctrl_up = crate::input::keyboard::translate_key(
            &Key::Named(NamedKey::ArrowUp),
            None,
            ModifiersState::CONTROL,
            false,
            false,
            0,
        );
        assert_eq!(ctrl_up.as_deref(), Some(&b"\x1b[1;5A"[..]));

        // Alt+Left -> \x1b[1;3D
        let alt_left = crate::input::keyboard::translate_key(
            &Key::Named(NamedKey::ArrowLeft),
            None,
            ModifiersState::ALT,
            false,
            false,
            0,
        );
        assert_eq!(alt_left.as_deref(), Some(&b"\x1b[1;3D"[..]));

        // Kitty Keyboard Protocol: Ctrl+A with flags=1 -> \x1b[97;5u (codepoint 97 for 'a', mod=5)
        let kitty_ctrl_a = crate::input::keyboard::translate_key(
            &Key::Character("a".into()),
            Some("a"),
            ModifiersState::CONTROL,
            false,
            false,
            1,
        );
        assert_eq!(kitty_ctrl_a.as_deref(), Some(&b"\x1b[97;5u"[..]));

        // Kitty Keyboard Protocol: Shift+Enter with flags=1 -> \x1b[13;2u
        let kitty_shift_enter = crate::input::keyboard::translate_key(
            &Key::Named(NamedKey::Enter),
            None,
            ModifiersState::SHIFT,
            false,
            false,
            1,
        );
        assert_eq!(kitty_shift_enter.as_deref(), Some(&b"\x1b[13;2u"[..]));

        // Symbols with Shift (e.g. Shift+1 -> '!') must NOT be mangled by Kitty disambiguate mode
        let shift_symbol = crate::input::keyboard::translate_key(
            &Key::Character("!".into()),
            Some("!"),
            ModifiersState::SHIFT,
            false,
            false,
            1,
        );
        assert_eq!(shift_symbol.as_deref(), Some(&b"!"[..]));

        // Dead key symbol (e.g. '~' or '^')
        let dead_tilde = crate::input::keyboard::translate_key(
            &Key::Dead(Some('~')),
            None,
            ModifiersState::empty(),
            false,
            false,
            0,
        );
        assert_eq!(dead_tilde.as_deref(), Some(&b"~"[..]));
    }

    fn collect_non_empty_rows(t: &Terminal) -> Vec<String> {
        (0..t.grid.height)
            .filter_map(|y| {
                let s: String = (0..t.grid.width)
                    .map(|x| t.grid.cells[y * t.grid.width + x].character)
                    .collect();
                let trimmed = s.trim_end().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            })
            .collect()
    }

    #[test]
    fn test_narrow_and_widen_bash_sigwinch_redraw_no_duplication() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"previous output line\r\n");
        let prompt_and_cmd =
            b"user@host:~/some/long/directory/path$ echo 'this is a long command'";
        term.feed(prompt_and_cmd);

        // 1. Rapid coalesced narrow 80 -> 35 -> 25 before bash processes SIGWINCH
        term.resize(35, 24);
        term.resize(25, 24);
        // Bash responds with \r\x1b[K\r<prompt+cmd>
        term.feed(b"\r\x1b[K\r");
        term.feed(prompt_and_cmd);

        let at_25 = collect_non_empty_rows(&term);
        assert_eq!(
            at_25,
            vec![
                "previous output line",
                "user@host:~/some/long/dir",
                "ectory/path$ echo 'this i",
                "s a long command'",
            ]
        );

        // 2. Widen back 25 -> 80: bash sends 2x (\x1b[A\x1b[K) assuming old 3-row layout.
        // Previous output line must NOT be erased!
        term.resize(80, 24);
        term.feed(b"\r\x1b[K\r\x1b[A\x1b[K\r\x1b[A\x1b[K\r");
        term.feed(prompt_and_cmd);

        let at_80 = collect_non_empty_rows(&term);
        assert_eq!(
            at_80,
            vec![
                "previous output line",
                "user@host:~/some/long/directory/path$ echo 'this is a long command'",
            ]
        );
    }

    #[test]
    fn test_narrow_and_widen_fish_osc133_redraw_no_duplication() {
        let mut term = Terminal::new(60, 24);
        term.feed(b"prev command output\r\n");
        let prompt = b"\x1b]133;A;click_events=1\x1b\\lnoxsian@sandbox ~/l/p/Velox (main)> \x1b]133;B\x1b\\";
        let cmd = b"echo hello_world_this_is_a_very_long_command_line_for_testing_resize";
        term.feed(prompt);
        term.feed(cmd);

        // At 60 cols: prompt+cmd is 2 rows (rel_y = 1). Narrow to 40 cols (3 rows, rel_y = 2).
        term.resize(40, 24);
        // Fish sends 1x \x1b[A (old rel_y=1) then OSC 133;A + prompt + cmd + \x1b[J
        term.feed(b"\x1b[?2004l\r\r\x1b[A");
        term.feed(prompt);
        term.feed(cmd);
        term.feed(b"\x1b[J\r\x1b[25C");

        let at_40 = collect_non_empty_rows(&term);
        assert_eq!(
            at_40,
            vec![
                "prev command output",
                "lnoxsian@sandbox ~/l/p/Velox (main)> ech",
                "o hello_world_this_is_a_very_long_comman",
                "d_line_for_testing_resize",
            ]
        );

        // Narrow further 40 -> 30 (4 rows). Fish sends 2x \x1b[A then OSC 133;A.
        term.resize(30, 24);
        term.feed(b"\x1b[?2004l\r\r\x1b[A\x1b[A");
        term.feed(prompt);
        term.feed(cmd);
        term.feed(b"\x1b[J\r\x1b[15C");

        let at_30 = collect_non_empty_rows(&term);
        assert_eq!(
            at_30,
            vec![
                "prev command output",
                "lnoxsian@sandbox ~/l/p/Velox (",
                "main)> echo hello_world_this_i",
                "s_a_very_long_command_line_for",
                "_testing_resize",
            ]
        );

        // Widen back 30 -> 80 (2 rows). Fish sends 3x \x1b[A then OSC 133;A.
        // Previous command output must remain intact!
        term.resize(80, 24);
        term.feed(b"\x1b[?2004l\r\r\x1b[A\x1b[A\x1b[A");
        term.feed(prompt);
        term.feed(cmd);
        term.feed(b"\x1b[J\r\x1b[25C");

        let at_80 = collect_non_empty_rows(&term);
        assert_eq!(
            at_80,
            vec![
                "prev command output",
                "lnoxsian@sandbox ~/l/p/Velox (main)> echo hello_world_this_is_a_very_long_comman",
                "d_line_for_testing_resize",
            ]
        );
    }

    #[test]
    fn test_fish_rapid_resize_burst_stale_sigwinch() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"prev command output\r\n");

        let prompt = b"\x1b]133;A\x07lnoxsian@sandbox ~/l/p/Velox (main)> ";
        let cmd = b"echo hello_world_this_is_a_very_long_command_line_for_testing_resize";
        term.feed(prompt);
        term.feed(cmd);

        // Rapid burst resize 80 -> 36 -> 24 before any SIGWINCH output arrives.
        term.resize(36, 24);
        term.resize(24, 24);

        // SIGWINCH #1 formatted for width 36 arrives on width 24 grid (len 104 -> 3 rows at 36 -> 2 CUU).
        term.feed(b"\x1b[?2004l\r\r\x1b[A\x1b[A");
        term.feed(prompt);
        term.feed(cmd);
        term.feed(b"\x1b[J\r\x1b[8C");

        // SIGWINCH #2 formatted for width 24 arrives next (len 104 -> 5 rows at 24 -> 4 CUU).
        term.feed(b"\x1b[?2004l\r\r\x1b[A\x1b[A\x1b[A\x1b[A");
        term.feed(prompt);
        term.feed(cmd);
        term.feed(b"\x1b[J\r\x1b[8C");

        let rows = collect_non_empty_rows(&term);
        assert_eq!(rows[0], "prev command output");
        let combined = rows[1..].concat();
        assert_eq!(
            combined,
            "lnoxsian@sandbox ~/l/p/Velox (main)> echo hello_world_this_is_a_very_long_command_line_for_testing_resize"
        );
        assert_eq!(rows.len(), 6);
    }

    #[test]
    fn test_bash_rapid_resize_burst_stale_sigwinch() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"prev command output\r\n");

        let line = b"user@host:~/velox$ echo some_fairly_long_bash_command_for_resize_burst_testing_12345";
        term.feed(line);

        // Rapid burst resize 80 -> 35 -> 25 before bash redraws arrive.
        term.resize(35, 24);
        term.resize(25, 24);

        // SIGWINCH #1 formatted for width 35 (85 chars -> 3 rows -> 2x \r\x1b[A\x1b[K)
        term.feed(b"\r\x1b[K\r\x1b[A\x1b[K\r\x1b[A\x1b[K");
        term.feed(line);

        // SIGWINCH #2 formatted for width 25 (85 chars -> 4 rows -> 3x \r\x1b[A\x1b[K)
        term.feed(b"\r\x1b[K\r\x1b[A\x1b[K\r\x1b[A\x1b[K\r\x1b[A\x1b[K");
        term.feed(line);

        let rows = collect_non_empty_rows(&term);
        assert_eq!(rows[0], "prev command output");
        assert_eq!(rows[1..].concat(), std::str::from_utf8(line).unwrap());
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn test_fish_empty_enter_clears_active_prompt_anchor() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"\x1b]133;A\x07user@host ~> \x1b]133;B\x07");
        assert!(term.grid.active_prompt_start_abs_row.is_some());

        // User presses Enter on empty prompt: fish emits LF without 133;C / 133;D.
        term.feed(b"\r\n");
        assert_eq!(term.grid.active_prompt_start_abs_row, None);

        // New prompt emitted via OSC 133;A
        term.feed(b"\x1b]133;A\x07user@host ~> echo ok\x1b]133;B\x07");
        assert_eq!(term.grid.active_prompt_start_abs_row, Some(1));

        term.resize(15, 24);
        let rows = collect_non_empty_rows(&term);
        assert_eq!(
            rows,
            vec!["user@host ~>", "user@host ~> ec", "ho ok"]
        );
    }

    #[test]
    fn test_bell_pending_tracks_c0_bel_without_osc_terminator_false_positives() {
        let mut term = Terminal::new(80, 24);
        assert!(!term.take_bell_pending());

        // OSC terminated by BEL must NOT trigger a bell alert
        term.feed(b"\x1b]0;my-tab\x07");
        assert!(!term.take_bell_pending());

        // Standalone C0 BEL (0x07) in Ground state MUST trigger bell_pending
        term.feed(b"hello\x07world");
        assert!(term.take_bell_pending());
        assert!(!term.take_bell_pending());
    }

    #[test]
    fn test_osc_notifications_queued_and_bounded() {
        let mut term = Terminal::new(80, 24);
        assert!(term.take_pending_notifications().is_empty());

        // Progress bar subcommand and empty OSC 9 must NOT enqueue
        term.feed(b"\x1b]9;4;1;50\x07\x1b]9;\x07");
        assert!(term.take_pending_notifications().is_empty());

        // OSC 9 (BEL & ST) and OSC 777 (BEL & ST) must enqueue
        term.feed(b"\x1b]9;hello bel\x07");
        term.feed(b"\x1b]9;hello st\x1b\\");
        term.feed(b"\x1b]777;notify;Title BEL;Body BEL\x07");
        term.feed(b"\x1b]777;notify;Title ST;Body ST\x1b\\");
        let queued = term.take_pending_notifications();
        assert_eq!(
            queued,
            vec![
                ("Velox".to_string(), "hello bel".to_string()),
                ("Velox".to_string(), "hello st".to_string()),
                ("Title BEL".to_string(), "Body BEL".to_string()),
                ("Title ST".to_string(), "Body ST".to_string()),
            ]
        );
        assert!(term.take_pending_notifications().is_empty());

        // Queue must be bounded to MAX_PENDING_NOTIFICATIONS
        for i in 0..(Terminal::MAX_PENDING_NOTIFICATIONS + 4) {
            term.queue_notification("T".to_string(), format!("msg-{i}"));
        }
        assert_eq!(
            term.take_pending_notifications().len(),
            Terminal::MAX_PENDING_NOTIFICATIONS
        );
    }

    #[test]
    fn test_utf8_fast_path_split_and_invalid_sequences() {
        let mut term = Terminal::new(80, 24);
        // 2-byte (é), 3-byte (─), 4-byte (🚀), plus combining mark (́)
        term.feed("é─🚀".as_bytes());
        let g = term.active_grid();
        assert_eq!(g.cells[0].character, 'é');
        assert_eq!(g.cells[1].character, '─');
        assert_eq!(g.cells[2].character, '🚀');
        assert!(g.cells[2].flags.contains(crate::screen::cell::CellFlags::WIDE));
        assert_eq!(term.last_char, Some('🚀'));

        // Combining mark must not overwrite last_char
        term.feed("\u{0301}".as_bytes());
        assert_eq!(term.last_char, Some('🚀'));

        // Split 4-byte sequence across feed calls
        let bytes = "🎉".as_bytes();
        term.feed(&bytes[..2]);
        term.feed(&bytes[2..]);
        assert_eq!(term.last_char, Some('🎉'));

        // Invalid lead/continuation bytes recover cleanly to following ASCII
        term.feed(&[0xFF, 0xE2, b'X', 0x80, b'Y']);
        let row_str: String = (0..10).map(|x| term.active_grid().cells[x].character).collect();
        assert!(row_str.contains('X'));
        assert!(row_str.contains('Y'));
    }
}
