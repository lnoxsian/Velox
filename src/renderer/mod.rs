use crate::app::pane::PaneId;
use crate::app::split::{PaneRect, SeparatorRect, SplitDirection};

#[derive(Debug, Clone, Copy)]
pub struct SeparatorRenderData {
    pub rect: SeparatorRect,
    pub is_active: bool,
    pub active_segment: Option<(f32, f32)>,
    pub is_hovered: bool,
    pub is_dragging: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmDialogLayout {
    pub box_rect: (u32, u32, u32, u32),
    pub yes_rect: (u32, u32, u32, u32),
    pub no_rect: (u32, u32, u32, u32),
}

impl ConfirmDialogLayout {
    pub fn compute(
        viewport_w: u32,
        viewport_h: u32,
        tab_cw: u32,
        tab_ch: u32,
        csd_height: u32,
        banner_h: u32,
        padding_x: u32,
        padding_y: u32,
    ) -> Option<Self> {
        let cw = tab_cw.max(1);
        let ch = tab_ch.max(1);
        let padding_v = 4u32;
        let box_h = (ch + padding_v * 2).max(26);
        let avail_h = viewport_h
            .saturating_sub(csd_height)
            .saturating_sub(banner_h)
            .saturating_sub(padding_y);
        let box_w = viewport_w.saturating_sub(padding_x.saturating_mul(2));
        if box_w < 120 || avail_h < box_h {
            return None;
        }

        let box_x = padding_x;
        let box_y = viewport_h
            .saturating_sub(banner_h)
            .saturating_sub(padding_y)
            .saturating_sub(box_h);

        let right_pad = 10u32;
        let use_compact = box_w < (cw * 28 + right_pad * 2);
        let (yes_chars, gap_chars, no_chars) = if use_compact {
            (3u32, 1u32, 3u32) // "[Y]"  "[N]"
        } else {
            (7u32, 2u32, 6u32) // "[Y] Yes"  "[N] No"
        };
        let yes_w = yes_chars * cw;
        let no_w = no_chars * cw;
        let gap = gap_chars * cw;

        let no_x = box_x + box_w.saturating_sub(right_pad + no_w);
        let yes_x = no_x.saturating_sub(gap + yes_w);

        Some(Self {
            box_rect: (box_x, box_y, box_w, box_h),
            yes_rect: (yes_x, box_y, yes_w, box_h),
            no_rect: (no_x, box_y, no_w, box_h),
        })
    }

    #[inline(always)]
    pub fn rect_contains(rect: (u32, u32, u32, u32), mx: f64, my: f64) -> bool {
        let (rx, ry, rw, rh) = rect;
        mx >= rx as f64
            && mx < (rx + rw) as f64
            && my >= ry as f64
            && my < (ry + rh) as f64
    }
}
pub mod atlas;
pub mod backend;
pub mod background;
pub mod color;
pub mod damage;
pub mod decorations;
pub mod framebuffer;
pub mod glyph;
pub mod image;
pub mod primitives;
pub mod raster;
pub mod title_font;

pub use backend::{RendererInitError, WindowAndRenderer, create_window_and_renderer};
pub use color::{PackedColor, PrecomputedPalette};
pub use damage::DamageMap;
pub use framebuffer::Framebuffer;
pub use glyph::{
    GlyphCache, GlyphKey, compute_font_cell_metrics, compute_font_cell_metrics_with_line_height,
};

pub mod software {
    pub use super::*;
}

use crate::screen::cell::{Cell, CellFlags};
use crate::screen::cursor::CursorShape;
use crate::screen::grid::Grid;
use crate::theme::theme::Theme;
use decorations::{
    draw_curly_underline, draw_curly_underline_clipped, draw_cursor, draw_cursor_clipped,
    draw_double_underline, draw_double_underline_clipped, draw_strike, draw_strike_clipped,
    draw_underline, draw_underline_clipped,
};
use primitives::try_render_primitive;
use raster::{
    blit_alpha_glyph, blit_alpha_glyph_rect_clipped, blit_alpha_glyph_rect_clipped_opaque,
    blit_alpha_glyph_slice_clipped, blit_color_glyph_rect_clipped,
    blit_color_glyph_rect_clipped_opaque,
};
use std::time::Instant;

use ahash::AHashMap;

#[derive(Clone, Copy)]
pub struct CpuPaneRenderData<'a> {
    pub pane_id: PaneId,
    pub rect: PaneRect,
    pub cells: &'a [Cell],
    pub grid: &'a Grid,
    pub font_size: f32,
    pub theme: &'a Theme,
    pub bold_is_bright: bool,
    pub cursor_visible: bool,
    pub cursor_shape: CursorShape,
    pub display_cursor_x: usize,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CpuRowState {
    pub last_cursor: Option<(usize, CursorShape, bool)>,
    pub last_selection_range: Option<(usize, usize)>,
}

/// Surface style category for a resolved cell, used to detect contrast boundaries
/// when a 2-cell glyph spans across `[l, r]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SurfaceKind {
    Normal = 0,
    Reverse = 1,
    Selection = 2,
    SearchMatch = 3,
    BlockCursor = 4,
}

#[derive(Debug, Clone, Copy)]
pub struct ResolvedCell {
    pub fg: u32,
    pub bg: u32,
    pub glyph_key: Option<GlyphKey>,
    pub flags: CellFlags,
    pub surface_kind: SurfaceKind,
}

const _: () = assert!(std::mem::size_of::<ResolvedCell>() <= 20);

/// Blit a horizontal slice of an 8-bit glyph mask with optional opaque fast path.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn blit_alpha_slice(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    src_x_offset: u32,
    src_y_offset: u32,
    fg: u32,
    clip_w: u32,
    clip_h: u32,
    is_opaque: bool,
) {
    if clip_w == 0 || clip_h == 0 {
        return;
    }
    if is_opaque {
        blit_alpha_glyph_rect_clipped_opaque(
            fb,
            px,
            py,
            mask,
            glyph_w,
            glyph_h,
            src_x_offset,
            src_y_offset,
            fg,
            clip_w,
            clip_h,
        );
    } else {
        blit_alpha_glyph_rect_clipped(
            fb,
            px,
            py,
            mask,
            glyph_w,
            glyph_h,
            src_x_offset,
            src_y_offset,
            fg,
            clip_w,
            clip_h,
        );
    }
}

/// Blit a monochrome glyph that may overhang left and/or right past its cell boundary,
/// splitting at cell borders whenever an adjacent cell has a contrasting `SurfaceKind`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn blit_alpha_glyph_with_overhang(
    fb: &mut Framebuffer,
    dst_x: u32,
    cell_x: u32,
    py: u32,
    cell_w: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    src_start_x: u32,
    src_y_offset: u32,
    left_bleed: u32,
    fg: u32,
    left_fg: Option<u32>,
    right_fg: Option<u32>,
    effective_max_x: u32,
    clip_h: u32,
    is_opaque: bool,
) {
    let total_clip_w = effective_max_x.saturating_sub(dst_x);
    if left_fg.is_none() && right_fg.is_none() {
        blit_alpha_slice(
            fb,
            dst_x,
            py,
            mask,
            glyph_w,
            glyph_h,
            src_start_x,
            src_y_offset,
            fg,
            total_clip_w,
            clip_h,
            is_opaque,
        );
        return;
    }

    // 1. Optional left overhang slice: [dst_x, cell_x)
    if dst_x < cell_x {
        let left_w = cell_x.min(effective_max_x).saturating_sub(dst_x);
        blit_alpha_slice(
            fb,
            dst_x,
            py,
            mask,
            glyph_w,
            glyph_h,
            src_start_x,
            src_y_offset,
            left_fg.unwrap_or(fg),
            left_w,
            clip_h,
            is_opaque,
        );
    }

    // 2. Center cell body slice: [cell_x, cell_x + cell_w)
    let body_src_x = if dst_x < cell_x {
        left_bleed
    } else {
        src_start_x
    };
    let body_dst_x = dst_x.max(cell_x);
    let cell_end_x = cell_x.saturating_add(cell_w);
    if body_dst_x < cell_end_x && body_dst_x < effective_max_x {
        let body_w = cell_end_x.min(effective_max_x).saturating_sub(body_dst_x);
        blit_alpha_slice(
            fb,
            body_dst_x,
            py,
            mask,
            glyph_w,
            glyph_h,
            body_src_x,
            src_y_offset,
            fg,
            body_w,
            clip_h,
            is_opaque,
        );
    }

    // 3. Optional right overhang slice: [cell_x + cell_w, effective_max_x)
    if cell_end_x < effective_max_x {
        let right_src_x = left_bleed.saturating_add(cell_w);
        let right_w = effective_max_x.saturating_sub(cell_end_x);
        blit_alpha_slice(
            fb,
            cell_end_x,
            py,
            mask,
            glyph_w,
            glyph_h,
            right_src_x,
            src_y_offset,
            right_fg.unwrap_or(fg),
            right_w,
            clip_h,
            is_opaque,
        );
    }
}

#[derive(Debug, Clone, Default)]
pub struct CpuPaneState {
    pub row_states: Vec<CpuRowState>,
    pub last_scroll_offset: usize,
    pub last_visual_scroll_px: i32,
    pub last_cell_height: u32,
    pub pending_visual_scroll: Option<(usize, i32)>,
    pub last_is_active: bool,
    pub last_rect: Option<PaneRect>,
    pub last_is_focused: bool,
    pub last_dim: f32,
    pub last_font_size: f32,
    pub last_cursor_info: Option<(usize, CursorShape, usize, bool)>,
    pub last_selection_bounds: ((usize, usize), (usize, usize)),
}

impl CpuPaneState {
    #[inline]
    pub fn mark_full_redraw(&mut self) {
        self.last_rect = None;
        crate::diagnostics::ResizeStats::record_pane_state_invalidation();
    }
}

/// Pure-Rust, retained CPU software renderer for Velox.
pub struct CpuRenderer {
    pub framebuffer: Framebuffer,
    pub glyph_cache: GlyphCache,
    pub tab_glyph_cache: GlyphCache,
    pub pane_glyph_caches: AHashMap<u32, GlyphCache>,
    pub pane_states: AHashMap<PaneId, CpuPaneState>,
    pub damage: DamageMap,
    pub palette: PrecomputedPalette,
    pub viewport_width: u32,
    pub viewport_height: u32,
    prev_theme_fg: crate::screen::cell::Color,
    prev_theme_bg: crate::screen::cell::Color,
    prev_ansi_colors: [crate::screen::cell::Color; 16],
    prev_cursor_color: Option<crate::screen::cell::Color>,
    prev_cursor_text_color: Option<crate::screen::cell::Color>,
    prev_tab_accent_color: Option<crate::screen::cell::Color>,
    pub prev_tab_accent: crate::screen::cell::Color,
    bold_is_bright: bool,
    pub default_font_size: f32,
    pub default_cell_height: f32,
    pub start_time: Instant,
    pub prev_blink_on: bool,
    pub opacity: f32,
    prev_opacity: f32,
    prev_dim: f32,
    prev_tab_bar_hash: u64,
    prev_separators_hash: u64,
    last_target_ptr: usize,
    last_target_len: usize,
    pub csd_height: u32,
    pub prev_csd_hash: u64,
    csd_corner_mask: CornerMask,
    csd_circle_mask: CircleMask,
    pub csd_title_font: Option<title_font::CsdTitleFont>,
    pub csd_icons: Option<crate::window::csd_icons::CsdIconSet>,
    pub dpi_scale: f64,
    base_font_scale_multiplier: f32,
    tab_font_size_base: f32,
    pub active_search_matches: Vec<crate::screen::search::SearchMatch>,
    pub active_search_index: Option<usize>,
    pub scratch_resolved: Vec<ResolvedCell>,
    pub scratch_dirty_map: Vec<bool>,
    pub primitive_clip_fb: Framebuffer,
    image_cache: image::ScaledImageCache,
    background: background::BackgroundImage,
    pub stats: RenderStats,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderStats {
    pub frames_attempted: u64,
    pub frames_rendered: u64,
    pub idle_frames: u64,
    pub rows_scanned: u64,
    pub rows_rendered: u64,
    pub cells_scanned: u64,
    pub cells_rendered: u64,
    pub glyph_cache_hits: u64,
    pub glyph_cache_misses: u64,
    pub color_resolutions: u64,
    pub framebuffer_pixels_written: u64,
    pub full_present_count: u64,
    pub damage_present_count: u64,
}

#[derive(Debug, Clone, Copy)]
struct RowLayoutInfo {
    is_row_in_selection: bool,
    abs_row: usize,
    is_active_grid_row: bool,
    grid_y: usize,
    current_cursor: Option<(usize, CursorShape, bool)>,
    current_selection: Option<(usize, usize)>,
}

#[inline(always)]
fn resolve_bold_bright_fg(
    fg: crate::screen::cell::Color,
    flags: CellFlags,
    bold_is_bright: bool,
    palette: &PrecomputedPalette,
    ansi_colors: &[crate::screen::cell::Color; 16],
) -> crate::screen::cell::Color {
    palette.bold_bright_fg(fg, flags, bold_is_bright, ansi_colors)
}

#[inline(always)]
fn is_column_selected(
    is_row_in_selection: bool,
    col: usize,
    abs_row: usize,
    sel_min_x: usize,
    sel_min_abs_y: usize,
    sel_max_x: usize,
    sel_max_abs_y: usize,
) -> bool {
    if !is_row_in_selection {
        return false;
    }
    if sel_min_abs_y == sel_max_abs_y {
        col >= sel_min_x && col <= sel_max_x
    } else if abs_row == sel_min_abs_y {
        col >= sel_min_x
    } else if abs_row == sel_max_abs_y {
        col <= sel_max_x
    } else {
        true
    }
}

/// Dynamically generated corner mask for any CSD top corner radius (`0..=16`).
/// Values: `0` = inside (title bar bg), `1` = 1px border arc, `2` = outside (transparent `0x00000000`).
#[derive(Debug, Clone)]
struct CornerMask {
    radius: u32,
    tl: Vec<u8>,
}

impl CornerMask {
    fn for_radius(radius: u32) -> Self {
        let r = radius.min(32);
        let mut tl = vec![0u8; (r * r) as usize];
        if r > 0 {
            let rf = r as f32;
            let cx = rf;
            let cy = rf;
            for py in 0..r {
                for px in 0..r {
                    let dx = cx - (px as f32 + 0.5);
                    let dy = cy - (py as f32 + 0.5);
                    let dist = dx.hypot(dy);
                    let val = if dist > rf + 0.35 {
                        2
                    } else if dist >= rf - 0.75 {
                        1
                    } else {
                        0
                    };
                    tl[(py * r + px) as usize] = val;
                }
            }
        }
        Self { radius: r, tl }
    }
}

/// Supersampled antialiased circle mask cached per button diameter (`12..=64`).
#[derive(Debug, Clone)]
struct CircleMask {
    diameter: u32,
    pixels: Vec<(i16, i16, u8)>,
}

impl CircleMask {
    fn for_diameter(diameter: u32) -> Self {
        let d = diameter.clamp(12, 64);
        let rad = d as f32 * 0.5;
        let rad_sq = rad * rad;
        let half = (d as i32 + 1) / 2;
        let mut pixels = Vec::with_capacity((d * d) as usize);
        for dy in -half..=half {
            for dx in -half..=half {
                let mut inside = 0u32;
                for sy in 0..4 {
                    let py = dy as f32 + (sy as f32 + 0.5) * 0.25;
                    for sx in 0..4 {
                        let px = dx as f32 + (sx as f32 + 0.5) * 0.25;
                        if px * px + py * py <= rad_sq {
                            inside += 1;
                        }
                    }
                }
                if inside > 0 {
                    let alpha = ((inside * 255) / 16).min(255) as u8;
                    pixels.push((dx as i16, dy as i16, alpha));
                }
            }
        }
        Self {
            diameter: d,
            pixels,
        }
    }
}

impl CpuRenderer {
    #[allow(clippy::too_many_arguments)]
    fn from_glyph_cache_and_theme(
        glyph_cache: GlyphCache,
        tab_font_size: f32,
        preload_tab_glyphs: bool,
        theme: &Theme,
        width: u32,
        height: u32,
        bold_is_bright: bool,
        opacity: f32,
    ) -> Self {
        let font_size = glyph_cache.font_size;
        let base_font_scale_multiplier = glyph_cache.font_scale_multiplier;
        let tab_glyph_cache =
            glyph_cache.create_tab_cache_with_preload(tab_font_size, preload_tab_glyphs);
        let framebuffer = Framebuffer::new(width, height);
        let opacity = opacity.clamp(0.0, 1.0);
        let palette = PrecomputedPalette::new(theme, opacity);
        let rows = (height / glyph_cache.cell_height.max(1)).max(1) as usize;
        let default_cell_height = glyph_cache.cell_height as f32;

        Self {
            framebuffer,
            glyph_cache,
            tab_glyph_cache,
            pane_glyph_caches: AHashMap::new(),
            pane_states: AHashMap::new(),
            damage: DamageMap::new(rows),
            palette,
            viewport_width: width,
            viewport_height: height,
            prev_theme_fg: theme.default_fg,
            prev_theme_bg: theme.default_bg,
            prev_ansi_colors: theme.ansi_colors,
            prev_cursor_color: theme.cursor_color,
            prev_cursor_text_color: theme.cursor_text_color,
            prev_tab_accent_color: theme.tab_accent_color,
            prev_tab_accent: theme.resolve_tab_accent_color(),
            bold_is_bright,
            default_font_size: font_size,
            default_cell_height,
            start_time: Instant::now(),
            prev_blink_on: true,
            opacity,
            prev_opacity: opacity,
            prev_dim: 0.0,
            prev_tab_bar_hash: 0,
            prev_separators_hash: 0,
            last_target_ptr: 0,
            last_target_len: 0,
            csd_height: 0,
            prev_csd_hash: 0,
            csd_corner_mask: CornerMask::for_radius(8),
            csd_circle_mask: CircleMask::for_diameter(18),
            csd_title_font: None,
            csd_icons: None,
            dpi_scale: 1.0,
            base_font_scale_multiplier,
            tab_font_size_base: tab_font_size,
            active_search_matches: Vec::new(),
            active_search_index: None,
            scratch_resolved: Vec::new(),
            scratch_dirty_map: Vec::new(),
            primitive_clip_fb: Framebuffer::new(1, 1),
            image_cache: image::ScaledImageCache::default(),
            background: background::BackgroundImage::default(),
            stats: RenderStats::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_resolved_parts(
        font_set: crate::font::resolved::ResolvedFontSet,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
        tab_font_size: f32,
        metrics: crate::renderer::glyph::FontMetrics,
        theme: &Theme,
        width: u32,
        height: u32,
        bold_is_bright: bool,
        opacity: f32,
    ) -> Self {
        let font_size = font_size.max(1.0);
        let glyph_cache = GlyphCache::from_resolved_parts(
            font_set,
            font_size,
            font_scale_multiplier,
            line_height,
            metrics,
            false,
        );
        Self::from_glyph_cache_and_theme(
            glyph_cache,
            tab_font_size,
            false,
            theme,
            width,
            height,
            bold_is_bright,
            opacity,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_new_with_line_height(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
        theme: &Theme,
        width: u32,
        height: u32,
        bold_is_bright: bool,
        opacity: f32,
    ) -> Result<Self, crate::font::resolved::FontError> {
        let font_size = font_size.max(1.0);
        let glyph_cache = GlyphCache::try_from_font_family_with_line_height(
            font_family,
            font_size,
            font_scale_multiplier,
            line_height,
        )?;
        Ok(Self::from_glyph_cache_and_theme(
            glyph_cache,
            font_size,
            false,
            theme,
            width,
            height,
            bold_is_bright,
            opacity,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        theme: &Theme,
        width: u32,
        height: u32,
        bold_is_bright: bool,
        opacity: f32,
    ) -> Result<Self, crate::font::resolved::FontError> {
        Self::try_new_with_line_height(
            font_family,
            font_size,
            font_scale_multiplier,
            1.0,
            theme,
            width,
            height,
            bold_is_bright,
            opacity,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_line_height(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
        theme: &Theme,
        width: u32,
        height: u32,
        bold_is_bright: bool,
        opacity: f32,
    ) -> Self {
        Self::try_new_with_line_height(
            font_family,
            font_size,
            font_scale_multiplier,
            line_height,
            theme,
            width,
            height,
            bold_is_bright,
            opacity,
        )
        .expect("Failed to initialize CpuRenderer")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        theme: &Theme,
        width: u32,
        height: u32,
        bold_is_bright: bool,
        opacity: f32,
    ) -> Self {
        Self::try_new(
            font_family,
            font_size,
            font_scale_multiplier,
            theme,
            width,
            height,
            bold_is_bright,
            opacity,
        )
        .expect("Failed to initialize CpuRenderer")
    }

    #[inline]
    fn invalidate_target_buffer(&mut self) {
        self.last_target_ptr = 0;
        self.last_target_len = 0;
    }

    /// Reloads the CSD titlebar font and SVG/PNG button icon set for `dpi_scale`.
    pub fn sync_csd_assets(&mut self, dpi_scale: f64) {
        let safe_scale = if dpi_scale.is_finite() && dpi_scale > 0.0 {
            dpi_scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        self.csd_title_font = title_font::CsdTitleFont::from_system_with_dpi(safe_scale as f32);
        self.csd_icons = crate::window::desktop::detect_wm_theme_name()
            .and_then(|t| crate::window::csd_icons::CsdIconSet::load_scaled(&t, safe_scale));
        self.prev_csd_hash = 0;
    }

    /// Updates renderer DPI scale factor in memory (rescaling terminal, tab, and title fonts
    /// without mutating user config `font_size`). Exact no-op when unchanged.
    pub fn set_dpi_scale(&mut self, scale: f64) {
        let clamped = if scale.is_finite() && scale > 0.0 {
            scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        if (self.dpi_scale - clamped).abs() < 1e-3 {
            return;
        }
        self.dpi_scale = clamped;
        let new_mult = self.base_font_scale_multiplier * clamped as f32;
        self.glyph_cache.font_scale_multiplier = new_mult;
        self.glyph_cache = self.glyph_cache.create_pane_cache(self.default_font_size);
        self.tab_glyph_cache = self
            .glyph_cache
            .create_tab_cache_with_preload(self.tab_font_size_base, true);
        self.default_cell_height = self.glyph_cache.cell_height as f32;
        self.pane_glyph_caches.clear();
        if self.csd_title_font.is_some() || self.csd_icons.is_some() {
            self.sync_csd_assets(clamped);
        }
        self.prev_csd_hash = 0;
        self.prev_tab_bar_hash = 0;
        self.damage.mark_all();
        for state in self.pane_states.values_mut() {
            state.mark_full_redraw();
        }
    }

    /// Re-syncs the CSD corner mask/button circle diameter against physical pixels.
    #[inline]
    pub fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if self.viewport_width == width && self.viewport_height == height {
            return;
        }
        self.viewport_width = width;
        self.viewport_height = height;
        self.invalidate_target_buffer();
        self.prev_csd_hash = 0;
        if self.framebuffer.resize(width, height) {
            let rows = (height / self.glyph_cache.cell_height.max(1)).max(1) as usize;
            self.damage.resize(rows);
            self.damage.mark_all();
            for state in self.pane_states.values_mut() {
                state.mark_full_redraw();
            }
        }
    }

    #[inline]
    pub fn clamp_pane_font_size(&self, pane: &CpuPaneRenderData) -> f32 {
        let base_ch = if self.default_cell_height > 0.0 {
            self.default_cell_height
        } else {
            16.0
        };
        let text_h = (pane.rect.height - pane.rect.padding_y * 2.0).max(1.0);
        let max_font_size =
            crate::app::split::max_font_size_for_1_row(text_h, base_ch, self.default_font_size);
        crate::app::split::clamp_font_size_with_max(
            pane.font_size,
            self.default_font_size,
            max_font_size,
        )
    }

    pub fn update_font_size(&mut self, font_size: f32) {
        let base_ch = if self.default_cell_height > 0.0 {
            self.default_cell_height
        } else {
            16.0
        };
        let max_font_size = crate::app::split::max_font_size_for_1_row(
            self.viewport_height as f32,
            base_ch,
            self.default_font_size,
        );
        let font_size = crate::app::split::clamp_font_size_with_max(
            font_size,
            self.default_font_size,
            max_font_size,
        );
        if (self.glyph_cache.font_size - font_size).abs() < 0.01 {
            return;
        }
        self.glyph_cache.update_font_size(font_size);
        let rows = (self.viewport_height / self.glyph_cache.cell_height.max(1)).max(1) as usize;
        self.damage.resize(rows);
        self.damage.mark_all();
        crate::diagnostics::ResizeStats::record_pane_state_clear();
        self.pane_states.clear();
        self.invalidate_target_buffer();
    }

    pub fn set_tab_font_size(&mut self, font_size: f32) {
        self.tab_glyph_cache.update_font_size(font_size);
    }

    pub fn set_line_height(&mut self, line_height: f32) {
        self.glyph_cache.set_line_height(line_height);
        self.default_cell_height = self.glyph_cache.cell_height as f32;
        let rows = (self.viewport_height / self.glyph_cache.cell_height.max(1)).max(1) as usize;
        self.damage.resize(rows);
        self.damage.mark_all();
        crate::diagnostics::ResizeStats::record_pane_state_clear();
        self.pane_states.clear();
        self.invalidate_target_buffer();
    }

    pub fn set_nerd_font_scale(&mut self, scale: f32) {
        self.glyph_cache.set_nerd_font_scale(scale);
        for cache in self.pane_glyph_caches.values_mut() {
            cache.set_nerd_font_scale(scale);
        }
        self.damage.mark_all();
        crate::diagnostics::ResizeStats::record_pane_state_clear();
        self.pane_states.clear();
        self.invalidate_target_buffer();
    }

    /// Dynamically hot-replaces the font family, font size, line height, and tab font size,
    /// rebuilding glyph caches and marking all viewport rows damaged.
    pub fn update_font(
        &mut self,
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
        tab_font_size: f32,
    ) -> Result<(), crate::font::resolved::FontError> {
        let font_size = font_size.max(1.0);
        let glyph_cache = crate::renderer::glyph::GlyphCache::try_from_font_family_with_line_height(
            font_family,
            font_size,
            font_scale_multiplier,
            line_height,
        )?;
        self.tab_glyph_cache = glyph_cache.create_tab_cache(tab_font_size);
        self.glyph_cache = glyph_cache;
        self.default_font_size = font_size;
        self.default_cell_height = self.glyph_cache.cell_height as f32;
        self.pane_glyph_caches.clear();
        self.pane_states.clear();
        let rows = (self.viewport_height / self.glyph_cache.cell_height.max(1)).max(1) as usize;
        self.damage.resize(rows);
        self.damage.mark_all();
        self.invalidate_target_buffer();
        Ok(())
    }

    /// Hot-replaces the color palette and invalidates render caches for an immediate redraw.
    pub fn update_palette(&mut self, palette: PrecomputedPalette) {
        self.palette = palette;
        self.prev_dim = -1.0;
        self.prev_tab_bar_hash = 0;
        self.prev_separators_hash = 0;
        self.prev_csd_hash = 0;
        self.pane_states.clear();
        self.invalidate_target_buffer();
        self.damage.mark_all();
    }

    /// Hot-replaces the active theme and precomputed palette, refreshing internal theme tracking
    /// and invalidating all render and pane caches.
    pub fn update_theme_and_palette(&mut self, theme: &Theme, opacity: f32) {
        self.palette = PrecomputedPalette::new(theme, opacity);
        self.prev_theme_fg = theme.default_fg;
        self.prev_theme_bg = theme.default_bg;
        self.prev_ansi_colors = theme.ansi_colors;
        self.prev_cursor_color = theme.cursor_color;
        self.prev_cursor_text_color = theme.cursor_text_color;
        self.prev_tab_accent_color = theme.tab_accent_color;
        self.prev_tab_accent = theme.resolve_tab_accent_color();
        self.opacity = opacity;
        self.prev_opacity = opacity;
        self.prev_dim = 0.0;
        self.prev_tab_bar_hash = 0;
        self.prev_separators_hash = 0;
        self.prev_csd_hash = 0;
        self.pane_states.clear();
        self.invalidate_target_buffer();
        self.damage.mark_all();
    }

    /// Sets or removes the picture shown behind the terminal. Returns whether that changes anything.
    pub fn set_background(&mut self, settings: Option<background::BackgroundSettings>) -> bool {
        let changed = self.background.set(settings);
        if changed {
            self.damage.mark_all();
        }
        changed
    }

    /// Takes over images loaded or scaled in the background, scheduling a full repaint if there are
    /// any.
    pub fn poll_scaled_images(&mut self) -> bool {
        let any = self.image_cache.poll() | self.background.poll();
        if any {
            self.damage.mark_all();
        }
        any
    }

    /// Whether images are still being loaded or scaled, and shown in lower quality until then.
    pub fn is_scaling_images(&self) -> bool {
        self.image_cache.is_scaling() || self.background.is_busy()
    }

    /// Full memory cleanup: compacts glyph atlas, unloads fallback fonts, and shrinks scratch buffers.
    pub fn release_memory(&mut self) {
        self.glyph_cache.release_memory();
        self.tab_glyph_cache.release_tab_memory();
        self.pane_glyph_caches.clear();
        self.pane_glyph_caches.shrink_to_fit();
        crate::diagnostics::ResizeStats::record_pane_state_clear();
        self.pane_states.clear();
        self.pane_states.shrink_to_fit();
        self.scratch_resolved.clear();
        self.scratch_resolved.shrink_to_fit();
        self.scratch_dirty_map.clear();
        self.scratch_dirty_map.shrink_to_fit();
        if self.active_search_matches.is_empty() {
            self.active_search_matches.shrink_to_fit();
        }
        self.framebuffer.release_memory();
        self.primitive_clip_fb.resize(1, 1);
        self.primitive_clip_fb.release_memory();
        self.image_cache.clear();
        self.background.release_memory();
        self.prev_csd_hash = 0;
        self.invalidate_target_buffer();
    }

    /// Prune fallback fonts that haven't been accessed for at least `max_idle`.
    pub fn prune_idle_fallbacks(&mut self, max_idle: std::time::Duration) -> usize {
        let mut evicted = 0;
        evicted += self.glyph_cache.fallback_manager.prune_idle(max_idle);
        evicted += self.tab_glyph_cache.fallback_manager.prune_idle(max_idle);
        for cache in self.pane_glyph_caches.values_mut() {
            evicted += cache.fallback_manager.prune_idle(max_idle);
        }
        evicted
    }

    /// Backwards-compatible render entry point (no tab bar). Delegates to `render_with_tab_bar`.
    /// Only used in unit tests.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        cells: &[Cell],
        grid: &Grid,
        theme: &Theme,
        padding_x: f32,
        padding_y: f32,
        cursor_visible: bool,
        cursor_shape: CursorShape,
        display_cursor_x: usize,
        is_focused: bool,
        opacity: f32,
        target_buffer: &mut [u32],
    ) {
        self.render_with_tab_bar(
            cells,
            grid,
            theme,
            padding_x,
            padding_y,
            cursor_visible,
            cursor_shape,
            display_cursor_x,
            is_focused,
            opacity,
            0.0,
            target_buffer,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_with_tab_bar(
        &mut self,
        cells: &[Cell],
        grid: &Grid,
        theme: &Theme,
        padding_x: f32,
        padding_y: f32,
        cursor_visible: bool,
        cursor_shape: CursorShape,
        display_cursor_x: usize,
        is_focused: bool,
        opacity: f32,
        window_dim: f32,
        target_buffer: &mut [u32],
        tab_bar_info: Option<&crate::app::tab::TabBarRenderInfo>,
    ) {
        let cw = self.glyph_cache.cell_width as f32;
        let ch = self.glyph_cache.cell_height as f32;
        let bar_h = if let Some(tb) = tab_bar_info {
            tb.height
        } else {
            0.0
        };
        let pane_w = (grid.width as f32 * cw).max(1.0);
        let pane_h = (grid.height as f32 * ch).max(1.0);
        let pane_rect = PaneRect {
            pane_id: 0,
            x: 0.0,
            y: bar_h,
            width: pane_w + padding_x * 2.0,
            height: pane_h + padding_y * 2.0,
            padding_x,
            padding_y,
            cols: grid.width,
            rows: grid.height,
            cell_width: cw,
            cell_height: ch,
        };
        let pane_data = CpuPaneRenderData {
            pane_id: 0,
            rect: pane_rect,
            cells,
            grid,
            font_size: self.glyph_cache.font_size,
            theme,
            bold_is_bright: self.bold_is_bright,
            cursor_visible,
            cursor_shape,
            display_cursor_x,
            is_active: true,
        };
        self.render_splits(
            &[pane_data],
            &[],
            opacity,
            window_dim,
            is_focused,
            Some(target_buffer),
            tab_bar_info,
            None,
            None,
        );
    }

    #[inline]
    pub(crate) fn mark_selection_diff_rows(
        dirty_map: &mut [bool],
        old_bounds: ((usize, usize), (usize, usize)),
        new_bounds: ((usize, usize), (usize, usize)),
        vis_min: usize,
        vis_max: usize,
    ) {
        if old_bounds == new_bounds || dirty_map.is_empty() || vis_min > vis_max {
            return;
        }
        let grid_h = dirty_map.len();
        let mark_abs_range = |map: &mut [bool], min_abs: usize, max_abs: usize| {
            if min_abs <= max_abs && max_abs >= vis_min && min_abs <= vis_max {
                let start_y = min_abs.saturating_sub(vis_min);
                let end_y = (max_abs.saturating_sub(vis_min) + 1).min(grid_h);
                for y in start_y..end_y {
                    map[y] = true;
                }
            }
        };

        let ((s1_x, s1_y), (s2_x, s2_y)) = old_bounds;
        let ((n1_x, n1_y), (n2_x, n2_y)) = new_bounds;

        match (s2_y != usize::MAX, n2_y != usize::MAX) {
            (false, true) => mark_abs_range(dirty_map, n1_y, n2_y),
            (true, false) => mark_abs_range(dirty_map, s1_y, s2_y),
            (true, true) => {
                if s2_y < n1_y || n2_y < s1_y {
                    mark_abs_range(dirty_map, s1_y, s2_y);
                    mark_abs_range(dirty_map, n1_y, n2_y);
                } else {
                    if (s1_x, s1_y) != (n1_x, n1_y) {
                        mark_abs_range(dirty_map, s1_y.min(n1_y), s1_y.max(n1_y));
                    }
                    if (s2_x, s2_y) != (n2_x, n2_y) {
                        mark_abs_range(dirty_map, s2_y.min(n2_y), s2_y.max(n2_y));
                    }
                }
            }
            (false, false) => {}
        }
    }

    #[inline]
    pub fn set_pane_smooth_scroll(
        &mut self,
        pane_id: PaneId,
        visual_scroll_offset: usize,
        visual_subpixel_y: i32,
    ) {
        self.pane_states
            .entry(pane_id)
            .or_default()
            .pending_visual_scroll = Some((visual_scroll_offset, visual_subpixel_y));
    }

    #[inline(always)]
    fn get_row_cursor_and_selection(
        pane: &CpuPaneRenderData,
        y_signed: isize,
        scroll_offset: usize,
        is_focused: bool,
        history_len: usize,
        sel_bounds: ((usize, usize), (usize, usize)),
    ) -> RowLayoutInfo {
        let grid = pane.grid;
        let abs_y = y_signed + history_len as isize;
        let (is_row_valid, abs_row) = if abs_y >= scroll_offset as isize {
            (true, (abs_y - scroll_offset as isize) as usize)
        } else {
            (false, 0)
        };
        let ((sel_min_x, sel_min_abs_y), (sel_max_x, sel_max_abs_y)) = sel_bounds;
        let is_row_in_selection = pane.is_active
            && grid.selection.active
            && !grid.selection.is_empty()
            && is_row_valid
            && abs_row >= sel_min_abs_y
            && abs_row <= sel_max_abs_y;
        let is_active_grid_row = is_row_valid && abs_row >= history_len;
        let grid_y = if is_active_grid_row {
            abs_row - history_len
        } else {
            0
        };

        let current_cursor = if pane.is_active
            && pane.cursor_visible
            && is_active_grid_row
            && grid_y == grid.cursor.y
        {
            Some((pane.display_cursor_x, pane.cursor_shape, is_focused))
        } else {
            None
        };

        let current_selection = if is_row_in_selection {
            let sel_range = if sel_min_abs_y == sel_max_abs_y {
                (sel_min_x, sel_max_x)
            } else if abs_row == sel_min_abs_y {
                (sel_min_x, grid.width)
            } else if abs_row == sel_max_abs_y {
                (0, sel_max_x)
            } else {
                (0, grid.width)
            };
            Some(sel_range)
        } else {
            None
        };

        RowLayoutInfo {
            is_row_in_selection,
            abs_row,
            is_active_grid_row,
            grid_y,
            current_cursor,
            current_selection,
        }
    }

    fn prune_stale_caches(&mut self, panes: &[CpuPaneRenderData]) {
        if self.pane_glyph_caches.len() > panes.len() {
            let active_keys: Vec<u32> = panes
                .iter()
                .map(|p| (self.clamp_pane_font_size(p) * 100.0).round() as u32)
                .collect();
            self.pane_glyph_caches
                .retain(|&k, _| active_keys.contains(&k));
        }
        if self.pane_states.len() > panes.len() {
            self.pane_states
                .retain(|&k, _| panes.iter().any(|p| p.pane_id == k));
        }
    }

    fn sync_theme_and_palette(&mut self, theme: &Theme, opacity: f32, effective_dim: f32) {
        let tab_accent = theme.resolve_tab_accent_color();
        if theme.default_fg != self.prev_theme_fg
            || theme.default_bg != self.prev_theme_bg
            || theme.ansi_colors != self.prev_ansi_colors
            || theme.cursor_color != self.prev_cursor_color
            || theme.cursor_text_color != self.prev_cursor_text_color
            || theme.tab_accent_color != self.prev_tab_accent_color
            || tab_accent != self.prev_tab_accent
            || (opacity - self.prev_opacity).abs() > f32::EPSILON
            || (effective_dim - self.prev_dim).abs() > f32::EPSILON
        {
            self.palette = PrecomputedPalette::new(theme, opacity);
            self.prev_theme_fg = theme.default_fg;
            self.prev_theme_bg = theme.default_bg;
            self.prev_ansi_colors = theme.ansi_colors;
            self.prev_cursor_color = theme.cursor_color;
            self.prev_cursor_text_color = theme.cursor_text_color;
            self.prev_tab_accent_color = theme.tab_accent_color;
            self.prev_tab_accent = tab_accent;
            self.opacity = opacity;
            self.prev_opacity = opacity;
            self.prev_dim = effective_dim;
            self.damage.mark_all();
        }
    }

    fn check_panes_damage(
        &mut self,
        panes: &[CpuPaneRenderData],
        is_focused: bool,
        effective_dim: f32,
    ) -> bool {
        if self.damage.full_redraw {
            return true;
        }
        for pane in panes {
            let clamped_font_size = self.clamp_pane_font_size(pane);
            let state = self.pane_states.entry(pane.pane_id).or_default();
            let grid = pane.grid;
            let selection_bounds = if grid.selection.active {
                grid.selection.normalized_bounds()
            } else {
                ((usize::MAX, usize::MAX), (usize::MAX, usize::MAX))
            };

            let pane_effective_dim = if !pane.is_active {
                (effective_dim * 0.5 + 0.15).clamp(0.0, 1.0)
            } else {
                effective_dim
            };

            let cell_h = pane.rect.cell_height.round().max(1.0) as u32;
            let (eff_scroll, raw_sub) = state
                .pending_visual_scroll
                .unwrap_or((grid.scroll_offset, 0));
            let sub = raw_sub.clamp(0, cell_h.saturating_sub(1) as i32);
            let cur_vis_px = (eff_scroll
                .saturating_mul(cell_h as usize)
                .saturating_add(sub as usize))
            .min(i32::MAX as usize) as i32;
            let scroll_changed = cur_vis_px != state.last_visual_scroll_px
                || state.last_cell_height != cell_h;

            let pane_layout_changed = state.last_rect != Some(pane.rect)
                || scroll_changed
                || state.last_is_active != pane.is_active
                || state.last_is_focused != is_focused
                || (state.last_dim - pane_effective_dim).abs() > 0.001
                || (state.last_font_size - clamped_font_size).abs() > 0.01;

            if pane_layout_changed || grid.damage.has_damage() {
                return true;
            }

            let current_cursor_info =
                if pane.is_active && pane.cursor_visible && grid.scroll_offset == 0 {
                    Some((
                        pane.display_cursor_x,
                        pane.cursor_shape,
                        grid.cursor.y,
                        is_focused,
                    ))
                } else {
                    None
                };
            let cursor_changed = state.last_cursor_info != current_cursor_info;
            let selection_changed = state.last_selection_bounds != selection_bounds;

            if cursor_changed || selection_changed {
                return true;
            }
        }
        false
    }

    fn compute_tab_bar_hash(
        tab_bar_info: Option<&crate::app::tab::TabBarRenderInfo>,
        tab_accent: u32,
        tab_bar_bg: u32,
    ) -> u64 {
        tab_bar_info
            .map(|tb| {
                let mut h: u64 = tb.tabs.len() as u64;
                h = h.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(tab_accent as u64);
                h = h.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(tab_bar_bg as u64);
                for t in &tb.tabs {
                    h = h.wrapping_mul(0x9e3779b97f4a7c15);
                    h ^= t.is_active as u64
                        | ((t.is_hovered as u64) << 1)
                        | ((t.is_close_hovered as u64) << 2);
                    h ^= t.title.len() as u64;
                    for &b in t.title.as_bytes().iter().take(16) {
                        h = h.wrapping_mul(0x517cc1b727220a95).wrapping_add(b as u64);
                    }
                }
                h ^ (tb.is_new_tab_hovered as u64)
            })
            .unwrap_or(0)
    }

    fn compute_separators_hash(
        separators: &[SeparatorRenderData],
        active_color: u32,
        inactive_color: u32,
    ) -> u64 {
        if separators.is_empty() {
            return 0;
        }
        let mut h: u64 = separators.len() as u64;
        h = h
            .wrapping_mul(0x9e3779b97f4a7c15)
            .wrapping_add(active_color as u64);
        h = h
            .wrapping_mul(0x517cc1b727220a95)
            .wrapping_add(inactive_color as u64);

        for sep in separators {
            h = h.wrapping_mul(0x9e3779b97f4a7c15);
            h ^= sep.rect.split_id;
            h ^= ((sep.is_active as u64) << 1)
                | ((sep.is_hovered as u64) << 2)
                | ((sep.is_dragging as u64) << 3)
                | (((sep.rect.direction == SplitDirection::Vertical) as u64) << 4);

            h = h
                .wrapping_mul(0x517cc1b727220a95)
                .wrapping_add(sep.rect.x.to_bits() as u64);
            h = h
                .wrapping_mul(0x517cc1b727220a95)
                .wrapping_add(sep.rect.y.to_bits() as u64);
            h = h
                .wrapping_mul(0x517cc1b727220a95)
                .wrapping_add(sep.rect.width.to_bits() as u64);
            h = h
                .wrapping_mul(0x517cc1b727220a95)
                .wrapping_add(sep.rect.height.to_bits() as u64);

            if let Some((start, end)) = sep.active_segment {
                h = h
                    .wrapping_mul(0x9e3779b97f4a7c15)
                    .wrapping_add(start.to_bits() as u64);
                h = h
                    .wrapping_mul(0x517cc1b727220a95)
                    .wrapping_add(end.to_bits() as u64);
            }
        }
        h
    }

    fn ensure_pane_glyph_caches(&mut self, panes: &[CpuPaneRenderData]) {
        for pane in panes {
            let font_size = self.clamp_pane_font_size(pane);
            let key = (font_size * 100.0).round() as u32;
            if (self.glyph_cache.font_size - font_size).abs() >= 0.01
                && !self.pane_glyph_caches.contains_key(&key)
            {
                let cache = self.glyph_cache.create_pane_cache(font_size);
                self.pane_glyph_caches.insert(key, cache);
            }
        }
    }

    fn blit_tab_char(&mut self, ch: char, x: u32, y: u32, fg: u32) {
        let key = GlyphKey::with_overflow(ch, false, false, false, false);
        if let Some(glyph_ref) = self.tab_glyph_cache.get_or_rasterize(key) {
            let mask = self.tab_glyph_cache.atlas.get_alpha(&glyph_ref);
            let lb = glyph_ref.left_bleed as u32;
            if lb == 0 {
                blit_alpha_glyph(
                    &mut self.framebuffer,
                    x,
                    y,
                    mask,
                    glyph_ref.width,
                    glyph_ref.height,
                    fg,
                );
            } else {
                let raw_x = x as i32 - lb as i32;
                let dst_x = raw_x.max(0) as u32;
                let src_x = (dst_x as i32 - raw_x) as u32;
                blit_alpha_glyph_slice_clipped(
                    &mut self.framebuffer,
                    dst_x,
                    y,
                    mask,
                    glyph_ref.width,
                    glyph_ref.height,
                    src_x,
                    fg,
                    u32::MAX,
                    u32::MAX,
                );
            }
        }
    }

    fn blit_truncated_text(
        &mut self,
        text: &str,
        start_x: u32,
        y: u32,
        max_chars: usize,
        tab_cw: u32,
        fg: u32,
    ) {
        let char_count = text.chars().count();
        if char_count <= max_chars {
            for (idx, ch) in text.chars().enumerate() {
                let px = start_x.saturating_add((idx as u32).saturating_mul(tab_cw));
                self.blit_tab_char(ch, px, y, fg);
            }
        } else if max_chars > 1 {
            let take_count = max_chars.saturating_sub(1);
            for (idx, ch) in text.chars().take(take_count).enumerate() {
                let px = start_x.saturating_add((idx as u32).saturating_mul(tab_cw));
                self.blit_tab_char(ch, px, y, fg);
            }
            let px = start_x.saturating_add((take_count as u32).saturating_mul(tab_cw));
            self.blit_tab_char('…', px, y, fg);
        } else if max_chars == 1
            && let Some(ch) = text.chars().next()
        {
            self.blit_tab_char(ch, start_x, y, fg);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_csd_title_bar(
        &mut self,
        title: &str,
        csd_height: u32,
        is_focused: bool,
        is_maximized: bool,
        hovered_button: Option<crate::window::csd::CsdButtonType>,
        pressed_button: Option<crate::window::csd::CsdButtonType>,
        button_layout: &crate::window::csd::CsdButtonLayout,
        csd_palette: &crate::window::csd::CsdPalette,
    ) -> bool {
        let metrics = crate::window::csd::CsdMetrics {
            height: csd_height,
            ..crate::window::csd::CsdMetrics::adwaita()
        };
        let mut win_state = crate::window::csd::CsdWindowState::empty();
        if is_focused {
            win_state |= crate::window::csd::CsdWindowState::ACTIVATED;
        }
        if is_maximized {
            win_state |= crate::window::csd::CsdWindowState::MAXIMIZED;
        }
        self.render_csd_title_bar_with_metrics(
            title,
            is_focused,
            win_state,
            hovered_button,
            pressed_button,
            button_layout,
            csd_palette,
            &metrics,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_csd_title_bar_with_metrics(
        &mut self,
        title: &str,
        is_focused: bool,
        win_state: crate::window::csd::CsdWindowState,
        hovered_button: Option<crate::window::csd::CsdButtonType>,
        pressed_button: Option<crate::window::csd::CsdButtonType>,
        button_layout: &crate::window::csd::CsdButtonLayout,
        csd_palette: &crate::window::csd::CsdPalette,
        metrics: &crate::window::csd::CsdMetrics,
    ) -> bool {
        let csd_height = metrics.height;
        if csd_height == 0 || win_state.is_fullscreen() {
            return false;
        }

        use std::hash::{Hash, Hasher};
        let mut hasher = ahash::AHasher::default();
        title.hash(&mut hasher);
        metrics.hash(&mut hasher);
        is_focused.hash(&mut hasher);
        win_state.hash(&mut hasher);
        hovered_button.hash(&mut hasher);
        pressed_button.hash(&mut hasher);
        self.viewport_width.hash(&mut hasher);
        self.viewport_height.hash(&mut hasher);
        button_layout.hash(&mut hasher);
        csd_palette.hash(&mut hasher);
        self.csd_title_font.as_ref().map(|f| f.cache_key()).hash(&mut hasher);
        self.csd_icons
            .as_ref()
            .map(|i| (i.theme.as_str(), i.scale_milli))
            .hash(&mut hasher);
        (self.tab_glyph_cache.cell_width, self.tab_glyph_cache.cell_height).hash(&mut hasher);
        let new_hash = hasher.finish();

        if !self.damage.full_redraw && self.prev_csd_hash == new_hash {
            return false;
        }
        self.prev_csd_hash = new_hash;

        let clamped_radius = metrics.corner_radius.min(32);
        if self.csd_corner_mask.radius != clamped_radius {
            self.csd_corner_mask = CornerMask::for_radius(clamped_radius);
        }
        let clamped_diam = metrics
            .button_diameter
            .clamp(12, 64)
            .min(csd_height.saturating_sub(2).max(12));
        if self.csd_circle_mask.diameter != clamped_diam {
            self.csd_circle_mask = CircleMask::for_diameter(clamped_diam);
        }

        let bar_bg = if is_focused {
            csd_palette.bg
        } else {
            csd_palette.inactive_bg
        };

        let w = self.viewport_width;
        let bar_h = csd_height.min(self.viewport_height);
        let border_color = if is_focused {
            csd_palette.border
        } else {
            csd_palette.inactive_border
        };
        let r = self.csd_corner_mask.radius as usize;
        let rounded_top = win_state.is_rounded_top() && r > 0;
        let drew_rounded_corners = rounded_top
            && w >= (r as u32) * 2 + 4
            && bar_h >= (r as u32) + 2
            && self.framebuffer.height >= r as u32
            && self.framebuffer.width >= w
            && self.framebuffer.stride >= w as usize;

        // 1. Fill title bar background
        self.framebuffer.fill_span(0, 0, w, bar_h, bar_bg);

        // 2. Top inner highlight (Cinnamon / Mint-Y `wm_highlight` / GTK `inset 0 1px`)
        if metrics.draw_top_highlight && csd_palette.top_highlight != 0 && bar_h >= 3 && w > 2 {
            let hl_color = csd_palette.top_highlight;
            let start_x = if drew_rounded_corners {
                (r as u32).min(w / 2)
            } else {
                0
            };
            let span_w = w.saturating_sub(start_x * 2);
            if span_w > 0 {
                self.framebuffer.fill_span(start_x, 1, span_w, 1, hl_color);
            }
        }

        // 3. Render rounded top corners when floating (squared when maximized/tiled)
        if drew_rounded_corners {
            let stride = self.framebuffer.stride;
            let tl = &self.csd_corner_mask.tl;

            // Top-left corner
            for py in 0..r {
                let row_offset = py * stride;
                let table_offset = py * r;
                for px in 0..r {
                    match tl[table_offset + px] {
                        2 => self.framebuffer.pixels[row_offset + px] = 0x00000000,
                        1 => self.framebuffer.pixels[row_offset + px] = border_color,
                        _ => {}
                    }
                }
            }

            // Top-right corner (mirrored horizontally from TL mask)
            let tr_start_x = (w as usize) - r;
            for py in 0..r {
                let row_offset = py * stride + tr_start_x;
                let table_offset = py * r;
                for rx in 0..r {
                    match tl[table_offset + (r - 1 - rx)] {
                        2 => self.framebuffer.pixels[row_offset + rx] = 0x00000000,
                        1 => self.framebuffer.pixels[row_offset + rx] = border_color,
                        _ => {}
                    }
                }
            }

            // Top border line between corners
            let top_border_span = w.saturating_sub((r as u32) * 2);
            if top_border_span > 0 {
                self.framebuffer
                    .fill_span(r as u32, 0, top_border_span, 1, border_color);
            }
        } else {
            // Maximized / tiled / narrow top: square 1px top border line
            self.framebuffer.fill_span(0, 0, w, 1, border_color);
        }

        // 4. Draw 1px side borders along titlebar height when un-snapped
        let side_start_y = if drew_rounded_corners { r as u32 } else { 0 };
        if win_state.show_left_border() && bar_h > side_start_y {
            self.framebuffer
                .fill_span(0, side_start_y, 1, bar_h.saturating_sub(side_start_y), border_color);
        }
        if win_state.show_right_border() && bar_h > side_start_y && w > 0 {
            self.framebuffer.fill_span(
                w.saturating_sub(1),
                side_start_y,
                1,
                bar_h.saturating_sub(side_start_y),
                border_color,
            );
        }

        // 5. Draw 1px bottom border line separating title bar from tab bar or panes
        if border_color != bar_bg && bar_h > 0 {
            self.framebuffer
                .fill_span(0, bar_h.saturating_sub(1), w, 1, border_color);
        }

        // 6. Render GTK / Cinnamon Window Control Buttons
        let button_rects = button_layout.compute_button_rects_with_metrics(w, metrics);
        let is_maximized = win_state.is_maximized();
        for rect in &button_rects {
            let cx = rect.center_x.round() as i32;
            let cy = rect.center_y.round() as i32;
            let is_hovered = hovered_button == Some(rect.button_type);
            let is_pressed = pressed_button == Some(rect.button_type);

            self.render_gtk_window_button(
                rect.button_type,
                cx,
                cy,
                is_hovered,
                is_pressed,
                is_focused,
                is_maximized,
                bar_bg,
                csd_palette,
                metrics,
            );
        }

        // 7. Render Centered Title Text with Safe Bounds
        let (safe_min_x, safe_max_x) = button_layout.safe_title_bounds_with_metrics(w, metrics);
        let safe_width = (safe_max_x - safe_min_x).max(0.0);

        let tab_cw = self.tab_glyph_cache.cell_width;
        let tab_ch = self.tab_glyph_cache.cell_height;

        if !title.is_empty() && safe_width > 4.0 {
            let text_fg = if is_focused {
                csd_palette.fg
            } else {
                csd_palette.inactive_fg
            };

            if let Some(mut title_font) = self.csd_title_font.take() {
                let tab_cache = &mut self.tab_glyph_cache;
                title_font.draw_centered_truncated(
                    &mut self.framebuffer,
                    title,
                    w,
                    csd_height,
                    safe_min_x,
                    safe_max_x,
                    text_fg,
                    tab_cw as f32,
                    |fb, ch, px, bar_clip_h, clip_x_max, clip_y_max, color| {
                        let key = GlyphKey::with_overflow(ch, false, false, false, false);
                        if let Some(glyph_ref) = tab_cache.get_or_rasterize(key) {
                            let mask = tab_cache.atlas.get_alpha(&glyph_ref);
                            let lb = glyph_ref.left_bleed as u32;
                            let raw_x = px as i32 - lb as i32;
                            let dst_x = raw_x.max(0) as u32;
                            let src_x = (dst_x as i32 - raw_x).max(0) as u32;
                            let py = bar_clip_h.saturating_sub(tab_ch) / 2;
                            let clip_w = clip_x_max.saturating_sub(dst_x);
                            let clip_h = clip_y_max.saturating_sub(py);
                            if clip_w > 0 && clip_h > 0 && src_x < glyph_ref.width as u32 {
                                blit_alpha_glyph_rect_clipped(
                                    fb,
                                    dst_x,
                                    py,
                                    mask,
                                    glyph_ref.width,
                                    glyph_ref.height,
                                    src_x,
                                    0,
                                    color,
                                    clip_w,
                                    clip_h,
                                );
                            }
                        }
                    },
                );
                self.csd_title_font = Some(title_font);
            } else if safe_width > tab_cw as f32 {
                // Fallback to terminal tab font when no system titlebar font is available
                let max_chars = (safe_width / tab_cw as f32).floor() as usize;
                let display_len = title.chars().count().min(max_chars);

                let title_pixel_width = display_len as u32 * tab_cw;
                let ideal_x = (w.saturating_sub(title_pixel_width)) / 2;
                let text_x = (ideal_x as f32).clamp(
                    safe_min_x,
                    (safe_max_x - title_pixel_width as f32).max(safe_min_x),
                ) as u32;
                let text_y = (csd_height.saturating_sub(tab_ch)) / 2;

                self.blit_truncated_text(title, text_x, text_y, max_chars, tab_cw, text_fg);
            }
        }
        true
    }

    pub fn render_csd_window_borders(&mut self, border_color: u32) {
        self.render_csd_window_borders_for_state(
            border_color,
            crate::window::csd::CsdWindowState::ACTIVATED,
        );
    }

    pub fn render_csd_window_borders_for_state(
        &mut self,
        border_color: u32,
        win_state: crate::window::csd::CsdWindowState,
    ) {
        if self.csd_height == 0 || win_state.is_fullscreen() {
            return;
        }
        let w = self.viewport_width;
        let h = self.viewport_height;
        if w < 2 || h < 2 {
            return;
        }
        let color = 0xFF000000 | (border_color & 0x00FFFFFF);
        // Left border
        if win_state.show_left_border() {
            self.framebuffer.fill_span(
                0,
                self.csd_height,
                1,
                h.saturating_sub(self.csd_height),
                color,
            );
        }
        // Right border
        if win_state.show_right_border() {
            self.framebuffer.fill_span(
                w.saturating_sub(1),
                self.csd_height,
                1,
                h.saturating_sub(self.csd_height),
                color,
            );
        }
        // Bottom border
        if win_state.show_bottom_border() {
            self.framebuffer
                .fill_span(0, h.saturating_sub(1), w, 1, color);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_gtk_window_button(
        &mut self,
        btn_type: crate::window::csd::CsdButtonType,
        cx: i32,
        cy: i32,
        is_hovered: bool,
        is_pressed: bool,
        is_focused: bool,
        is_maximized: bool,
        bar_bg: u32,
        csd_palette: &crate::window::csd::CsdPalette,
        metrics: &crate::window::csd::CsdMetrics,
    ) {
        use crate::renderer::raster::blend_alpha;
        use crate::window::csd::CsdButtonType;

        let width = self.viewport_width as i32;
        let height = metrics.height.min(self.viewport_height) as i32;
        let stride = self.framebuffer.stride;

        // 1. Optional circular button background pill (transparent at idle on Mint-Y min/max/menu)
        let bg_color: Option<u32> = if is_hovered || is_pressed {
            match btn_type {
                CsdButtonType::Close => Some(if is_pressed {
                    csd_palette.close_pressed_bg
                } else {
                    csd_palette.close_hover_bg
                }),
                CsdButtonType::Maximize | CsdButtonType::Minimize | CsdButtonType::Menu => {
                    if is_pressed && csd_palette.button_pressed_bg_solid != 0 {
                        Some(csd_palette.button_pressed_bg_solid)
                    } else if !is_pressed && csd_palette.button_hover_bg_solid != 0 {
                        Some(csd_palette.button_hover_bg_solid)
                    } else {
                        let alpha = if is_pressed {
                            if csd_palette.is_light { 45 } else { 65 }
                        } else {
                            if csd_palette.is_light { 25 } else { 38 }
                        };
                        Some(blend_alpha(bar_bg, csd_palette.button_hover_bg, alpha))
                    }
                }
            }
        } else if btn_type == CsdButtonType::Close && is_focused && csd_palette.close_bg != 0 {
            Some(csd_palette.close_bg)
        } else if btn_type == CsdButtonType::Close
            && !is_focused
            && csd_palette.close_inactive_bg != 0
        {
            Some(csd_palette.close_inactive_bg)
        } else if metrics.draw_idle_button_bg {
            let alpha = if is_focused {
                if csd_palette.is_light { 10 } else { 18 }
            } else {
                if csd_palette.is_light { 5 } else { 10 }
            };
            Some(blend_alpha(bar_bg, csd_palette.button_hover_bg, alpha))
        } else {
            None
        };

        if let Some(fill) = bg_color {
            for &(dx, dy, alpha) in &self.csd_circle_mask.pixels {
                let px = cx + dx as i32;
                let py = cy + dy as i32;
                if px >= 0 && px < width && py >= 0 && py < height {
                    let idx = (py as usize) * stride + (px as usize);
                    if alpha == 255 {
                        self.framebuffer.pixels[idx] = fill;
                    } else {
                        let existing = self.framebuffer.pixels[idx];
                        self.framebuffer.pixels[idx] = blend_alpha(existing, fill, alpha);
                    }
                }
            }
        }

        // 2. Icon foreground color
        let icon_fg = if is_hovered || is_pressed {
            match btn_type {
                CsdButtonType::Close => csd_palette.close_hover_fg,
                _ if is_pressed && csd_palette.button_icon_pressed_fg != 0 => {
                    csd_palette.button_icon_pressed_fg
                }
                _ if !is_pressed && csd_palette.button_icon_hover_fg != 0 => {
                    csd_palette.button_icon_hover_fg
                }
                _ => {
                    if csd_palette.is_light {
                        0xFF000000
                    } else {
                        0xFFFFFFFF
                    }
                }
            }
        } else if is_focused {
            match btn_type {
                CsdButtonType::Close => csd_palette.close_fg,
                _ if csd_palette.button_icon_fg != 0 => csd_palette.button_icon_fg,
                _ => csd_palette.fg,
            }
        } else {
            match btn_type {
                CsdButtonType::Close => {
                    if csd_palette.close_inactive_bg != 0 {
                        csd_palette.close_hover_fg
                    } else if csd_palette.close_fg != csd_palette.fg {
                        blend_alpha(bar_bg, csd_palette.close_fg, 140)
                    } else {
                        csd_palette.inactive_fg
                    }
                }
                _ if csd_palette.button_icon_inactive_fg != 0 => {
                    csd_palette.button_icon_inactive_fg
                }
                _ => csd_palette.inactive_fg,
            }
        };

        let mut put_pixel = |x: i32, y: i32, color: u32| {
            if x >= 0 && x < width && y >= 0 && y < height {
                self.framebuffer.pixels[(y as usize) * stride + (x as usize)] = color;
            }
        };

        // Prefer rasterized Metacity theme SVG icon mask when available (crisp at any HiDPI scale).
        if let Some(icon) = self
            .csd_icons
            .as_ref()
            .and_then(|set| set.get(btn_type, is_maximized))
        {
            let half = (icon.size as i32) / 2;
            let raw_x = cx - half;
            let raw_y = cy - half;
            let dst_x = raw_x.max(0) as u32;
            let dst_y = raw_y.max(0) as u32;
            let src_x = (dst_x as i32 - raw_x).max(0) as u32;
            let src_y = (dst_y as i32 - raw_y).max(0) as u32;
            let sz = icon.size as u16;
            if dst_y < height as u32
                && dst_x < width as u32
                && src_x < sz as u32
                && src_y < sz as u32
            {
                let clip_w = (width as u32).saturating_sub(dst_x);
                let clip_h = (height as u32).saturating_sub(dst_y);
                blit_alpha_glyph_rect_clipped(
                    &mut self.framebuffer,
                    dst_x,
                    dst_y,
                    &icon.alpha,
                    sz,
                    sz,
                    src_x,
                    src_y,
                    icon_fg,
                    clip_w,
                    clip_h,
                );
            }
            return;
        }

        if metrics.thin_icons {
            // Crisp 1px icons matching Cinnamon / Mint-Y metacity-1/*.svg
            match btn_type {
                CsdButtonType::Close => {
                    // 8x8 1px cross centered at (cx, cy), matching Minimize/Maximize and CircleMask.
                    for i in 0..8 {
                        put_pixel(cx - 4 + i, cy - 4 + i, icon_fg);
                        put_pixel(cx - 4 + i, cy + 3 - i, icon_fg);
                    }
                }
                CsdButtonType::Minimize => {
                    for x in (cx - 4)..=cx + 3 {
                        put_pixel(x, cy + 2, icon_fg);
                    }
                }
                CsdButtonType::Maximize => {
                    if !is_maximized {
                        let x0 = cx - 4;
                        let x1 = cx + 3;
                        let y0 = cy - 4;
                        let y1 = cy + 3;
                        for x in x0..=x1 {
                            put_pixel(x, y0, icon_fg);
                            put_pixel(x, y1, icon_fg);
                        }
                        for y in y0..=y1 {
                            put_pixel(x0, y, icon_fg);
                            put_pixel(x1, y, icon_fg);
                        }
                    } else {
                        // Overlapping 1px restore squares
                        for x in (cx - 2)..=(cx + 4) {
                            put_pixel(x, cy - 4, icon_fg);
                        }
                        for y in (cy - 4)..=(cy + 2) {
                            put_pixel(cx + 4, y, icon_fg);
                        }
                        put_pixel(cx + 3, cy + 2, icon_fg);
                        put_pixel(cx - 2, cy - 3, icon_fg);
                        let x0 = cx - 4;
                        let x1 = cx + 2;
                        let y0 = cy - 2;
                        let y1 = cy + 4;
                        for x in x0..=x1 {
                            put_pixel(x, y0, icon_fg);
                            put_pixel(x, y1, icon_fg);
                        }
                        for y in y0..=y1 {
                            put_pixel(x0, y, icon_fg);
                            put_pixel(x1, y, icon_fg);
                        }
                    }
                }
                CsdButtonType::Menu => {
                    for y in [cy - 3, cy, cy + 3] {
                        for x in (cx - 4)..=(cx + 3) {
                            put_pixel(x, y, icon_fg);
                        }
                    }
                }
            }
            return;
        }

        match btn_type {
            CsdButtonType::Close => {
                // Symmetric 10x10 2px diagonal cross centered at (cx, cy),
                // matching Adwaita Maximize (cx-5..=cx+4, cy-5..=cy+4) and CircleMask.
                for i in 0..10 {
                    put_pixel(cx - 5 + i, cy - 5 + i, icon_fg);
                    put_pixel(cx - 5 + i, cy + 4 - i, icon_fg);
                }
                for i in 0..9 {
                    put_pixel(cx - 5 + i, cy - 4 + i, icon_fg);
                    put_pixel(cx - 4 + i, cy - 5 + i, icon_fg);
                    put_pixel(cx - 5 + i, cy + 3 - i, icon_fg);
                    put_pixel(cx - 4 + i, cy + 4 - i, icon_fg);
                }
            }
            CsdButtonType::Minimize => {
                // 10px wide by 2px tall horizontal line
                for y in (cy + 3)..=(cy + 4) {
                    for x in (cx - 5)..=(cx + 4) {
                        put_pixel(x, y, icon_fg);
                    }
                }
            }
            CsdButtonType::Maximize => {
                if !is_maximized {
                    // Single 10x10 square outline with rounded corners
                    let x0 = cx - 5;
                    let x1 = cx + 4;
                    let y0 = cy - 5;
                    let y1 = cy + 4;

                    for x in (x0 + 1)..=x1 {
                        put_pixel(x, y0, icon_fg);
                        put_pixel(x, y1, icon_fg);
                    }
                    for y in (y0 + 1)..=y1 {
                        put_pixel(x0, y, icon_fg);
                        put_pixel(x1, y, icon_fg);
                    }
                } else {
                    // Two overlapping restore squares (GTK restore icon)
                    let bx0 = cx - 1;
                    let bx1 = cx + 5;
                    let by0 = cy - 5;
                    let by1 = cy + 1;

                    let fx0 = cx - 5;
                    let fx1 = cx + 1;
                    let fy0 = cy - 1;
                    let fy1 = cy + 5;

                    for x in bx0..=bx1 {
                        put_pixel(x, by0, icon_fg);
                    }
                    for y in by0..=by1 {
                        put_pixel(bx1, y, icon_fg);
                    }
                    for x in (fx1 + 1)..=bx1 {
                        put_pixel(x, by1, icon_fg);
                    }
                    for y in by0..=(fy0 - 1) {
                        put_pixel(bx0, y, icon_fg);
                    }

                    for x in fx0..=fx1 {
                        put_pixel(x, fy0, icon_fg);
                        put_pixel(x, fy1, icon_fg);
                    }
                    for y in fy0..=fy1 {
                        put_pixel(fx0, y, icon_fg);
                        put_pixel(fx1, y, icon_fg);
                    }
                }
            }
            CsdButtonType::Menu => {
                // GNOME / GTK Action Menu: 3 horizontal bars (hamburger / window action menu)
                // 10px wide by 2px tall each, separated by 2px vertical spacing
                for y in (cy - 4)..=(cy - 3) {
                    for x in (cx - 5)..=(cx + 4) {
                        put_pixel(x, y, icon_fg);
                    }
                }
                for y in (cy - 1)..=cy {
                    for x in (cx - 5)..=(cx + 4) {
                        put_pixel(x, y, icon_fg);
                    }
                }
                for y in (cy + 2)..=(cy + 3) {
                    for x in (cx - 5)..=(cx + 4) {
                        put_pixel(x, y, icon_fg);
                    }
                }
            }
        }
    }

    fn render_tab_bar(&mut self, tab_bar: &crate::app::tab::TabBarRenderInfo, csd_y_offset: u32) {
        let bar_h = tab_bar.height as u32;
        let tab_count = tab_bar.tabs.len();
        if tab_count == 0 || bar_h == 0 {
            return;
        }

        let tab_w = tab_bar.compute_tab_width(self.viewport_width as f32);
        let tab_cw = self.tab_glyph_cache.cell_width;
        let tab_ch = self.tab_glyph_cache.cell_height;
        let char_baseline_y = csd_y_offset + bar_h.saturating_sub(tab_ch) / 2;

        self.framebuffer.fill_span(
            0,
            csd_y_offset,
            self.viewport_width,
            bar_h,
            self.palette.tab_bar_bg,
        );

        for (i, tab) in tab_bar.tabs.iter().enumerate() {
            let tab_x = (i as f32 * tab_w) as u32;
            let actual_w = (tab_w - 2.0).max(1.0) as u32;

            let tab_bg = if tab.is_active {
                self.palette.default_bg
            } else if tab.is_hovered {
                self.palette.tab_hover_bg
            } else {
                self.palette.tab_inactive_bg
            };
            self.framebuffer
                .fill_span(tab_x, csd_y_offset, actual_w, bar_h, tab_bg);

            if tab.is_active {
                self.framebuffer.fill_span(
                    tab_x,
                    csd_y_offset,
                    actual_w,
                    2,
                    self.palette.tab_accent,
                );
            }

            // Text title
            let text_fg = if tab.is_active {
                self.palette.default_fg
            } else {
                self.palette.tab_inactive_fg
            };

            let close_space = if tab_bar.show_close_button { 24.0 } else { 8.0 };
            let max_text_w = (actual_w as f32 - 16.0 - close_space).max(0.0);
            let max_chars = (max_text_w / (tab_cw as f32)).floor() as usize;
            let text_start_x = tab_x.saturating_add(8);

            self.blit_truncated_text(
                &tab.title,
                text_start_x,
                char_baseline_y,
                max_chars,
                tab_cw,
                text_fg,
            );

            // Close button
            if tab_bar.show_close_button {
                let close_x = tab_x.saturating_add(actual_w.saturating_sub(20));
                let close_fg = if tab.is_close_hovered {
                    self.palette.ansi_colors[1]
                } else {
                    self.palette.tab_close_fg
                };
                self.blit_tab_char('×', close_x, char_baseline_y, close_fg);
            }
        }

        // New tab button '+'
        if tab_bar.show_new_tab {
            let btn_x = (tab_count as f32 * tab_w + 4.0) as u32;
            let btn_w = 24u32;
            let btn_h = bar_h.saturating_sub(4);
            let btn_y = csd_y_offset.saturating_add(2);

            if tab_bar.is_new_tab_hovered {
                self.framebuffer
                    .fill_span(btn_x, btn_y, btn_w, btn_h, self.palette.tab_hover_bg);
            }

            let plus_x = btn_x.saturating_add((btn_w.saturating_sub(tab_cw)) / 2);
            let plus_fg = if tab_bar.is_new_tab_hovered {
                self.palette.default_fg
            } else {
                self.palette.tab_inactive_fg
            };
            self.blit_tab_char('+', plus_x, char_baseline_y, plus_fg);
        }
    }

    pub fn render_alert_banner(
        &mut self,
        banner: &crate::app::app::AlertBanner,
        y_offset: u32,
        height: u32,
    ) {
        if height == 0 {
            return;
        }
        let bg_color = self.palette.default_bg;
        let text_color = self.palette.default_fg;
        let border_color = match banner.severity {
            crate::config::loader::DiagnosticSeverity::Error => self.palette.ansi_colors[9],
            crate::config::loader::DiagnosticSeverity::Warning => self.palette.ansi_colors[11],
        };
        let w = self.viewport_width;

        // 1. Fill background span
        self.framebuffer.fill_span(0, y_offset, w, height, bg_color);

        // 2. Render rectangular borders matching find window style (top, bottom, left, right)
        self.framebuffer
            .draw_rect_border(0, y_offset, w, height, border_color);

        // 3. Render message text and dismiss indicator
        let tab_cw = self.tab_glyph_cache.cell_width;
        let tab_ch = self.tab_glyph_cache.cell_height;
        let char_baseline_y = y_offset.saturating_add((height.saturating_sub(tab_ch)) / 2);

        let hint_str = "[Esc]";
        let hint_w = (hint_str.chars().count() as u32).saturating_mul(tab_cw);
        let hint_x = w.saturating_sub(hint_w.saturating_add(10));
        let hint_color = if banner.dismiss_hovered {
            self.palette.default_fg
        } else {
            self.palette.tab_inactive_fg
        };

        for (i, ch) in hint_str.chars().enumerate() {
            let px = hint_x.saturating_add((i as u32).saturating_mul(tab_cw));
            self.blit_tab_char(ch, px, char_baseline_y, hint_color);
        }

        let text_start_x = 10u32;
        let max_text_w = (hint_x.saturating_sub(text_start_x.saturating_add(8))) as f32;
        let max_chars = (max_text_w / (tab_cw.max(1) as f32)).floor() as usize;

        self.blit_truncated_text(
            &banner.message,
            text_start_x,
            char_baseline_y,
            max_chars,
            tab_cw,
            text_color,
        );
    }

    #[inline]
    pub fn set_search_matches(
        &mut self,
        matches: &[crate::screen::search::SearchMatch],
        active_index: Option<usize>,
    ) {
        // Fast-path: avoid re-allocating / re-copying matches if slice content is identical
        if self.active_search_index == active_index
            && self.active_search_matches.len() == matches.len()
            && self.active_search_matches.as_slice() == matches
        {
            return;
        }
        self.active_search_matches.clear();
        self.active_search_matches.extend_from_slice(matches);
        self.active_search_index = active_index;
    }

    #[inline]
    pub fn clear_search_matches(&mut self) {
        self.active_search_matches.clear();
        self.active_search_index = None;
    }

    pub fn render_search_overlay(
        &mut self,
        search: &crate::screen::search::SearchState,
        banner_h: u32,
        padding_x: u32,
        padding_y: u32,
    ) -> Option<crate::window::DamageRect> {
        if !search.is_open {
            return None;
        }

        let tab_cw = self.tab_glyph_cache.cell_width.max(1);
        let tab_ch = self.tab_glyph_cache.cell_height.max(1);

        let padding_h = 10u32;
        let padding_v = 4u32;
        let box_h = (tab_ch + padding_v * 2).max(24);

        let avail_h = self
            .viewport_height
            .saturating_sub(self.csd_height)
            .saturating_sub(banner_h)
            .saturating_sub(padding_y);
        let box_w = self.viewport_width.saturating_sub(padding_x.saturating_mul(2));
        if box_w < 100 || avail_h < box_h {
            return None;
        }

        let box_x = padding_x;
        let box_y = self
            .viewport_height
            .saturating_sub(banner_h)
            .saturating_sub(padding_y)
            .saturating_sub(box_h);

        let bg_color = self.palette.default_bg;
        let text_color = self.palette.default_fg;
        let error_color = self.palette.ansi_colors[9];
        let border_color = if search.matches.is_empty() && !search.query.is_empty() {
            error_color
        } else if self.palette.tab_accent != self.palette.default_bg {
            self.palette.tab_accent
        } else {
            self.palette.tab_inactive_fg
        };
        let label_color = self.palette.tab_inactive_fg;
        let count_color = if search.matches.is_empty() && !search.query.is_empty() {
            error_color
        } else {
            self.palette.tab_inactive_fg
        };
        let cursor_color = if self.palette.tab_accent != self.palette.default_bg {
            self.palette.tab_accent
        } else {
            self.palette.default_fg
        };

        // 1. Fill background span
        self.framebuffer
            .fill_span(box_x, box_y, box_w, box_h, bg_color);

        // 2. Borders
        self.framebuffer
            .draw_rect_border(box_x, box_y, box_w, box_h, border_color);

        let char_baseline_y = box_y.saturating_add((box_h.saturating_sub(tab_ch)) / 2);
        let mut cur_x = box_x.saturating_add(padding_h);

        // 3. Label "Find: "
        for ch in "Find: ".chars() {
            self.blit_tab_char(ch, cur_x, char_baseline_y, label_color);
            cur_x = cur_x.saturating_add(tab_cw);
        }

        // 4. Status indicator on the right side (zero-allocation stack buffer)
        let mut status_buf = [0u8; 32];
        let status_str = if search.query.is_empty() {
            "[Esc]"
        } else if search.matches.is_empty() {
            "0/0 [Esc]"
        } else {
            use std::io::Write;
            let active = search.active_match_index.map(|i| i + 1).unwrap_or(0);
            let mut slice = &mut status_buf[..];
            let _ = write!(slice, "{}/{} [Esc]", active, search.matches.len());
            let len = 32 - slice.len();
            std::str::from_utf8(&status_buf[..len]).unwrap_or("[Esc]")
        };

        let status_w = (status_str.chars().count() as u32).saturating_mul(tab_cw);
        let status_x = (box_x.saturating_add(box_w)).saturating_sub(status_w.saturating_add(padding_h));

        // 5. Query text
        let query_avail_w = status_x.saturating_sub(cur_x.saturating_add(4));
        let max_query_chars = (query_avail_w / tab_cw) as usize;

        let total_chars = search.query.chars().count();
        let window_start = if total_chars <= max_query_chars {
            0
        } else if search.cursor_pos >= max_query_chars {
            search
                .cursor_pos
                .saturating_sub(max_query_chars.saturating_sub(1))
        } else {
            0
        };

        for (idx, ch) in search
            .query
            .chars()
            .skip(window_start)
            .take(max_query_chars)
            .enumerate()
        {
            let px = cur_x.saturating_add((idx as u32).saturating_mul(tab_cw));
            self.blit_tab_char(ch, px, char_baseline_y, text_color);
        }

        // 6. Query editing cursor
        if search.cursor_pos >= window_start {
            let rel_cursor = search.cursor_pos - window_start;
            if rel_cursor <= max_query_chars {
                let cursor_px = cur_x.saturating_add((rel_cursor as u32).saturating_mul(tab_cw));
                if cursor_px < status_x {
                    self.framebuffer
                        .fill_span(cursor_px, char_baseline_y, 2, tab_ch, cursor_color);
                }
            }
        }

        // 7. Status counter
        for (i, ch) in status_str.chars().enumerate() {
            let px = status_x.saturating_add((i as u32).saturating_mul(tab_cw));
            self.blit_tab_char(ch, px, char_baseline_y, count_color);
        }

        Some(crate::window::DamageRect {
            x: box_x,
            y: box_y,
            width: box_w,
            height: box_h,
        })
    }

    pub fn render_confirm_exit_dialog(
        &mut self,
        dialog: &crate::app::app::ConfirmExitDialog,
        banner_h: u32,
        padding_x: u32,
        padding_y: u32,
    ) -> Option<crate::window::DamageRect> {
        let tab_cw = self.tab_glyph_cache.cell_width.max(1);
        let tab_ch = self.tab_glyph_cache.cell_height.max(1);
        let layout = ConfirmDialogLayout::compute(
            self.viewport_width,
            self.viewport_height,
            tab_cw,
            tab_ch,
            self.csd_height,
            banner_h,
            padding_x,
            padding_y,
        )?;

        let (bx, by, bw, bh) = layout.box_rect;
        let bg_color = self.palette.default_bg;
        let text_color = self.palette.default_fg;
        let label_color = self.palette.tab_inactive_fg;
        let border_color = if self.palette.tab_accent != self.palette.default_bg {
            self.palette.tab_accent
        } else {
            self.palette.ansi_colors[11]
        };

        // 1. Bottom bar background & border matching Find bar and AlertBanner
        self.framebuffer.fill_span(bx, by, bw, bh, bg_color);
        self.framebuffer
            .draw_rect_border(bx, by, bw, bh, border_color);

        // 2. Prompt label + running process summary on the left
        let padding_h = 10u32;
        let char_baseline_y = by.saturating_add((bh.saturating_sub(tab_ch)) / 2);
        let mut cur_x = bx.saturating_add(padding_h);
        let max_text_right = layout.yes_rect.0.saturating_sub(padding_h);
        let total_avail_chars = (max_text_right.saturating_sub(cur_x) / tab_cw) as usize;

        let prefix = "Quit? ";
        let prefix_chars = prefix.chars().count();
        if total_avail_chars > prefix_chars + 10 {
            for ch in prefix.chars() {
                self.blit_tab_char(ch, cur_x, char_baseline_y, label_color);
                cur_x = cur_x.saturating_add(tab_cw);
            }

            let mut msg_buf = [0u8; 160];
            let msg_str = {
                use std::io::Write;
                let mut slice = &mut msg_buf[..];
                let _ = write!(slice, "Running: {}", dialog.summary);
                let written = 160 - slice.len();
                std::str::from_utf8(&msg_buf[..written]).unwrap_or("Running process")
            };
            let remaining_chars = total_avail_chars.saturating_sub(prefix_chars);
            self.blit_truncated_text(
                msg_str,
                cur_x,
                char_baseline_y,
                remaining_chars,
                tab_cw,
                text_color,
            );
        } else if total_avail_chars > prefix_chars {
            for ch in prefix.chars() {
                self.blit_tab_char(ch, cur_x, char_baseline_y, label_color);
                cur_x = cur_x.saturating_add(tab_cw);
            }
            let remaining_chars = total_avail_chars.saturating_sub(prefix_chars);
            self.blit_truncated_text(
                &dialog.summary,
                cur_x,
                char_baseline_y,
                remaining_chars,
                tab_cw,
                text_color,
            );
        } else if total_avail_chars > 0 {
            self.blit_truncated_text(
                "Quit?",
                cur_x,
                char_baseline_y,
                total_avail_chars,
                tab_cw,
                label_color,
            );
        }

        // 3. Minimal text-only key actions on the right (no buttons)
        let (yes_label, no_label) = if layout.yes_rect.2 >= tab_cw * 7 {
            ("[Y] Yes", "[N] No")
        } else {
            ("[Y]", "[N]")
        };
        let yes_color = if dialog.selected_yes || dialog.hovered_yes {
            self.palette.ansi_colors[9]
        } else {
            label_color
        };
        let no_color = if !dialog.selected_yes || dialog.hovered_no {
            text_color
        } else {
            label_color
        };

        for (i, ch) in yes_label.chars().enumerate() {
            let px = layout.yes_rect.0 + (i as u32) * tab_cw;
            self.blit_tab_char(ch, px, char_baseline_y, yes_color);
        }
        for (i, ch) in no_label.chars().enumerate() {
            let px = layout.no_rect.0 + (i as u32) * tab_cw;
            self.blit_tab_char(ch, px, char_baseline_y, no_color);
        }

        Some(crate::window::DamageRect {
            x: bx,
            y: by,
            width: bw,
            height: bh,
        })
    }

    /// Draws a 3px accent border inside the terminal viewport for the visible bell flash,
    /// without double-painting corner pixels.
    pub fn draw_visual_bell_border(&mut self) -> Option<crate::window::DamageRect> {
        let w = self.viewport_width;
        let h = self.viewport_height;
        let csd_h = self.csd_height;
        let t = 3u32;
        if w <= t * 2 || h <= csd_h + t * 2 {
            return None;
        }
        let flash_color = 0xFF000000 | (self.palette.tab_accent & 0x00FFFFFF);
        let inner_y = csd_h + t;
        let inner_h = h - csd_h - t * 2;
        self.framebuffer.fill_span(0, csd_h, w, t, flash_color);
        self.framebuffer.fill_span(0, h - t, w, t, flash_color);
        self.framebuffer
            .fill_span(0, inner_y, t, inner_h, flash_color);
        self.framebuffer
            .fill_span(w - t, inner_y, t, inner_h, flash_color);
        Some(crate::window::DamageRect {
            x: 0,
            y: csd_h,
            width: w,
            height: h - csd_h,
        })
    }

    fn render_separators(
        &mut self,
        separators: &[SeparatorRenderData],
        active_color: u32,
        inactive_color: u32,
    ) {
        for sep in separators {
            let sep_x0 = sep.rect.x.round() as u32;
            let sep_x1 = (sep.rect.x + sep.rect.width).round() as u32;
            let sep_w = sep_x1.saturating_sub(sep_x0);

            let sep_y0 = sep.rect.y.round() as u32;
            let sep_y1 = (sep.rect.y + sep.rect.height).round() as u32;
            let sep_h = sep_y1.saturating_sub(sep_y0);

            if sep_w == 0 || sep_h == 0 {
                continue;
            }

            if sep.is_dragging || sep.is_hovered {
                self.framebuffer
                    .fill_span(sep_x0, sep_y0, sep_w, sep_h, active_color);
            } else if let Some((start, end)) = sep.active_segment {
                match sep.rect.direction {
                    SplitDirection::Vertical => {
                        let seg_start = (start.round() as u32).clamp(sep_y0, sep_y1);
                        let seg_end = (end.round() as u32).clamp(seg_start, sep_y1);

                        let top_h = seg_start.saturating_sub(sep_y0);
                        if top_h > 0 {
                            self.framebuffer.fill_span(
                                sep_x0,
                                sep_y0,
                                sep_w,
                                top_h,
                                inactive_color,
                            );
                        }

                        let active_h = seg_end.saturating_sub(seg_start);
                        if active_h > 0 {
                            self.framebuffer.fill_span(
                                sep_x0,
                                seg_start,
                                sep_w,
                                active_h,
                                active_color,
                            );
                        }

                        let bot_h = sep_y1.saturating_sub(seg_end);
                        if bot_h > 0 {
                            self.framebuffer.fill_span(
                                sep_x0,
                                seg_end,
                                sep_w,
                                bot_h,
                                inactive_color,
                            );
                        }
                    }
                    SplitDirection::Horizontal => {
                        let seg_start = (start.round() as u32).clamp(sep_x0, sep_x1);
                        let seg_end = (end.round() as u32).clamp(seg_start, sep_x1);

                        let left_w = seg_start.saturating_sub(sep_x0);
                        if left_w > 0 {
                            self.framebuffer.fill_span(
                                sep_x0,
                                sep_y0,
                                left_w,
                                sep_h,
                                inactive_color,
                            );
                        }

                        let active_w = seg_end.saturating_sub(seg_start);
                        if active_w > 0 {
                            self.framebuffer.fill_span(
                                seg_start,
                                sep_y0,
                                active_w,
                                sep_h,
                                active_color,
                            );
                        }

                        let right_w = sep_x1.saturating_sub(seg_end);
                        if right_w > 0 {
                            self.framebuffer.fill_span(
                                seg_end,
                                sep_y0,
                                right_w,
                                sep_h,
                                inactive_color,
                            );
                        }
                    }
                }
            } else {
                self.framebuffer
                    .fill_span(sep_x0, sep_y0, sep_w, sep_h, inactive_color);
            }
        }
    }

    fn render_single_pane(
        &mut self,
        pane: &CpuPaneRenderData,
        is_focused: bool,
        opacity: f32,
        effective_dim: f32,
        blink_on: bool,
        blink_changed: bool,
    ) -> Option<(u32, u32)> {
        let font_size = self.clamp_pane_font_size(pane);
        let cell_w = pane.rect.cell_width.round().max(1.0) as u32;
        let cell_h = pane.rect.cell_height.round().max(1.0) as u32;
        let grid = pane.grid;
        let grid_w = grid.width;
        let grid_h = grid.height;
        let history_len = grid.scrollback.len();
        let selection_bounds = if grid.selection.active {
            grid.selection.normalized_bounds()
        } else {
            ((usize::MAX, usize::MAX), (usize::MAX, usize::MAX))
        };
        let ((sel_min_x, sel_min_abs_y), (sel_max_x, sel_max_abs_y)) = selection_bounds;

        let pane_effective_dim = if !pane.is_active {
            (effective_dim * 0.5 + 0.15).clamp(0.0, 1.0)
        } else {
            effective_dim
        };

        let backdrop = self.background.behind(pane_area(&pane.rect, &self.framebuffer));
        let tile_x = pane.rect.x.round() as u32;
        let tile_y = pane.rect.y.round() as u32;
        let tile_w = pane.rect.width.round() as u32;
        let tile_h = pane.rect.height.round() as u32;
        let max_x = tile_x.saturating_add(tile_w).min(self.framebuffer.width);
        let max_y = tile_y.saturating_add(tile_h).min(self.framebuffer.height);
        let default_pane_bg = if pane.theme.default_bg == self.palette.raw_default_bg {
            self.palette.default_bg
        } else {
            let alpha = (opacity * 255.0).round() as u8;
            PackedColor::from_premultiplied(pane.theme.default_bg, alpha).to_u32()
        };

        let state = self.pane_states.entry(pane.pane_id).or_default();
        let (effective_scroll_offset, raw_subpixel_y) = state
            .pending_visual_scroll
            .take()
            .unwrap_or((grid.scroll_offset, 0));
        let subpixel_y = raw_subpixel_y.clamp(0, cell_h.saturating_sub(1) as i32);
        let has_subpixel = subpixel_y > 0;
        let current_visual_scroll_px = (effective_scroll_offset
            .saturating_mul(cell_h as usize)
            .saturating_add(subpixel_y as usize))
        .min(i32::MAX as usize) as i32;

        let current_cursor_info =
            if pane.is_active && pane.cursor_visible && effective_scroll_offset == 0 && subpixel_y == 0 {
                Some((
                    pane.display_cursor_x,
                    pane.cursor_shape,
                    grid.cursor.y,
                    is_focused,
                ))
            } else {
                None
            };

        let pane_layout_changed = state.last_rect != Some(pane.rect)
            || state.last_is_active != pane.is_active
            || state.last_is_focused != is_focused
            || (state.last_dim - pane_effective_dim).abs() > 0.001
            || (state.last_font_size - font_size).abs() > 0.01;

        let px_offset = (pane.rect.x + pane.rect.padding_x).round() as u32;
        let py_offset = (pane.rect.y + pane.rect.padding_y).round() as u32;
        let text_h = ((grid_h as u32).saturating_mul(cell_h)).min(max_y.saturating_sub(py_offset));
        let text_clip_y_min = py_offset as i32;
        let text_clip_y_max = py_offset.saturating_add(text_h) as i32;

        let scroll_delta_px = current_visual_scroll_px.saturating_sub(state.last_visual_scroll_px);
        let scroll_changed = scroll_delta_px != 0 || state.last_cell_height != cell_h;

        // Moving pixels would take the picture behind them along.
        let can_move_pixels = !backdrop.is_visible();
        let can_smooth_scroll_fast = can_move_pixels
            && !self.damage.full_redraw
            && !grid.damage.full_redraw
            && !grid.damage.has_damage()
            && !self.damage.has_damage()
            && !pane_layout_changed
            && scroll_delta_px != 0
            && state.last_cell_height == cell_h
            && state.last_cursor_info == current_cursor_info
            && state.last_selection_bounds == selection_bounds
            && text_h > 0
            && scroll_delta_px.unsigned_abs() < text_h
            && tile_x < max_x;

        let top_py = py_offset;
        let bottom_py = py_offset
            .saturating_add((grid_h as u32).saturating_mul(cell_h))
            .min(max_y);
        let base_full_redraw = self.damage.full_redraw
            || grid.damage.full_redraw
            || pane_layout_changed
            || (scroll_changed && !can_smooth_scroll_fast);

        // Task 16: 1-line scroll fast path via pane-clipped vertical blit.
        let can_scroll_optimize = can_move_pixels
            && !base_full_redraw
            && !can_smooth_scroll_fast
            && !has_subpixel
            && effective_scroll_offset == 0
            && grid.damage.scrolled_lines == 1
            && grid.scroll_offset == 0
            && !grid.selection.active
            && self.active_search_matches.is_empty()
            && opacity >= 0.999
            && (state.last_dim - pane_effective_dim).abs() <= 0.001
            && grid.damage.dirty_indices().len() <= 3
            && tile_x < max_x
            && bottom_py > top_py.saturating_add(cell_h);

        let pane_full_redraw =
            base_full_redraw || (grid.damage.scrolled_lines > 0 && !can_scroll_optimize);

        let already_cleared = self.damage.full_redraw
            && default_pane_bg == self.palette.default_bg
            && !backdrop.is_visible();
        if pane_full_redraw && !already_cleared {
            backdrop.fill(
                &mut self.framebuffer,
                tile_x,
                tile_y,
                tile_w,
                tile_h,
                default_pane_bg,
            );
        }

        let row_count = if has_subpixel { grid_h + 1 } else { grid_h };
        if state.row_states.len() != row_count {
            state.row_states.resize(row_count, CpuRowState::default());
        }

        let mut pane_min_y = u32::MAX;
        let mut pane_max_y = 0u32;

        let (render_clip_y_min, render_clip_y_max) = if can_smooth_scroll_fast {
            self.framebuffer.scroll_rect_vertical(
                tile_x,
                py_offset,
                max_x.saturating_sub(tile_x),
                text_h,
                scroll_delta_px,
                default_pane_bg,
            );
            pane_min_y = py_offset;
            pane_max_y = text_clip_y_max as u32;
            if scroll_delta_px > 0 {
                (
                    text_clip_y_min,
                    (text_clip_y_min + scroll_delta_px).min(text_clip_y_max),
                )
            } else {
                (
                    (text_clip_y_max + scroll_delta_px).max(text_clip_y_min),
                    text_clip_y_max,
                )
            }
        } else {
            (text_clip_y_min, text_clip_y_max)
        };

        if can_scroll_optimize {
            self.framebuffer.scroll_rect_vertical(
                tile_x,
                top_py,
                max_x.saturating_sub(tile_x),
                bottom_py - top_py,
                -(cell_h as i32),
                default_pane_bg,
            );
            pane_min_y = pane_min_y.min(top_py);
            pane_max_y = pane_max_y.max(bottom_py);
        }

        // Task 3: Hoist pane glyph cache selection outside the row loop
        let is_default_font = (self.glyph_cache.font_size - font_size).abs() < 0.01;
        let font_key = (font_size * 100.0).round() as u32;
        if !is_default_font && !self.pane_glyph_caches.contains_key(&font_key) {
            self.pane_glyph_caches
                .insert(font_key, self.glyph_cache.create_pane_cache(font_size));
        }

        // Task 1: Reuse renderer-owned scratch storage to avoid heap allocations
        if grid_w > 512 && self.scratch_resolved.len() < grid_w {
            self.scratch_resolved.resize(
                grid_w,
                ResolvedCell {
                    fg: 0,
                    bg: default_pane_bg,
                    glyph_key: None,
                    flags: CellFlags::empty(),
                    surface_kind: SurfaceKind::Normal,
                },
            );
        }

        let is_opaque = opacity >= 0.999;
        let default_cell = Cell {
            character: ' ',
            foreground: pane.theme.default_fg,
            background: pane.theme.default_bg,
            underline_color: None,
            flags: CellFlags::empty(),
        };

        // Task 6 & Task 8: Build list of dirty virtual row indices instead of scanning all rows
        let mut dirty_rows: smallvec::SmallVec<[usize; 64]> = smallvec::SmallVec::new();
        if pane_full_redraw {
            for vr in 0..row_count {
                dirty_rows.push(vr);
            }
        } else if can_smooth_scroll_fast {
            for vr in 0..row_count {
                let r_signed: isize = if has_subpixel {
                    vr as isize - 1
                } else {
                    vr as isize
                };
                let row_py = (py_offset as i32) + (r_signed as i32) * (cell_h as i32) + subpixel_y;
                if row_py + (cell_h as i32) > render_clip_y_min && row_py < render_clip_y_max {
                    dirty_rows.push(vr);
                }
            }
        } else {
            let mut is_dirty = [false; 257];
            let dirty_map: &mut [bool] = if row_count <= 257 {
                &mut is_dirty[..row_count]
            } else {
                if self.scratch_dirty_map.len() < row_count {
                    self.scratch_dirty_map.resize(row_count, false);
                }
                let slice = &mut self.scratch_dirty_map[..row_count];
                slice.fill(false);
                slice
            };

            let vr_offset = usize::from(has_subpixel);
            let mut mark_damage = |dirty_indices: &[usize], d_rows: &[bool]| {
                if !dirty_indices.is_empty() {
                    for &r in dirty_indices {
                        let vr = r + vr_offset;
                        if vr < row_count {
                            dirty_map[vr] = true;
                        }
                    }
                } else {
                    for (idx, &is_d) in d_rows.iter().enumerate() {
                        let vr = idx + vr_offset;
                        if is_d && vr < row_count {
                            dirty_map[vr] = true;
                        }
                    }
                }
            };
            mark_damage(grid.damage.dirty_indices(), &grid.damage.dirty_rows);
            mark_damage(self.damage.dirty_indices(), &self.damage.dirty_rows);
            if can_scroll_optimize {
                if grid_h > 0 && (grid_h - 1 + vr_offset) < row_count {
                    dirty_map[grid_h - 1 + vr_offset] = true;
                }
                if grid.cursor.y + vr_offset < row_count {
                    dirty_map[grid.cursor.y + vr_offset] = true;
                }
                if let Some((_, _, old_y, _)) = state.last_cursor_info
                    && old_y > 0
                    && (old_y - 1 + vr_offset) < row_count
                {
                    dirty_map[old_y - 1 + vr_offset] = true;
                }
            }
            if state.last_cursor_info != current_cursor_info {
                if let Some((_, _, old_y, _)) = state.last_cursor_info {
                    if old_y + vr_offset < row_count {
                        dirty_map[old_y + vr_offset] = true;
                    }
                }
                if let Some((_, _, new_y, _)) = current_cursor_info {
                    if new_y + vr_offset < row_count {
                        dirty_map[new_y + vr_offset] = true;
                    }
                }
            }
            if state.last_selection_bounds != selection_bounds {
                let vis_min = if has_subpixel {
                    history_len.saturating_sub(effective_scroll_offset + 1)
                } else {
                    history_len.saturating_sub(effective_scroll_offset)
                };
                let vis_max = (history_len + grid_h.saturating_sub(1))
                    .saturating_sub(effective_scroll_offset);
                Self::mark_selection_diff_rows(
                    dirty_map,
                    state.last_selection_bounds,
                    selection_bounds,
                    vis_min,
                    vis_max,
                );
            }
            if blink_changed && (grid.has_blink_cells || grid.scroll_offset > 0) {
                for vr in 0..row_count {
                    if !dirty_map[vr] {
                        let r_signed = if has_subpixel {
                            vr as isize - 1
                        } else {
                            vr as isize
                        };
                        let has_blink = grid
                            .with_display_row_slice_signed(r_signed, effective_scroll_offset, |cells| {
                                cells.iter().any(|c| c.flags.contains(CellFlags::BLINK))
                            })
                            .unwrap_or(false);
                        if has_blink {
                            dirty_map[vr] = true;
                        }
                    }
                }
            }

            for (vr, &d) in dirty_map.iter().enumerate() {
                if d {
                    dirty_rows.push(vr);
                }
            }
        }

        let fb = &mut self.framebuffer;
        let prim_fb = &mut self.primitive_clip_fb;
        let palette = &self.palette;
        let scratch_resolved = &mut self.scratch_resolved;
        let glyph_cache = if is_default_font {
            &mut self.glyph_cache
        } else {
            let base = &self.glyph_cache;
            self.pane_glyph_caches
                .entry(font_key)
                .or_insert_with(|| base.create_pane_cache(font_size))
        };

        if dirty_rows.is_empty() {
            state.last_rect = Some(pane.rect);
            state.last_is_active = pane.is_active;
            state.last_is_focused = is_focused;
            state.last_dim = pane_effective_dim;
            state.last_font_size = font_size;
            state.last_cell_height = cell_h;
            state.last_scroll_offset = grid.scroll_offset;
            state.last_visual_scroll_px = current_visual_scroll_px;
            state.last_cursor_info = current_cursor_info;
            state.last_selection_bounds = selection_bounds;
            return if pane_min_y < pane_max_y {
                Some((pane_min_y, pane_max_y))
            } else {
                None
            };
        }

        let mut stack_resolved = [ResolvedCell {
            fg: 0,
            bg: default_pane_bg,
            glyph_key: None,
            flags: CellFlags::empty(),
            surface_kind: SurfaceKind::Normal,
        }; 512];

        let images = image::PaneImages::prepare(
            grid,
            &mut self.image_cache,
            image::PaneView {
                x: px_offset,
                y: i64::from(py_offset) + i64::from(subpixel_y),
                max_x,
                first_row: history_len as i64 - effective_scroll_offset as i64,
                clip: render_clip_y_min..render_clip_y_max,
                cell_w,
                cell_h,
                dim: pane_effective_dim,
            },
        );

        for &vr in &dirty_rows {
            let r_signed: isize = if has_subpixel {
                vr as isize - 1
            } else {
                vr as isize
            };
            let row_info = Self::get_row_cursor_and_selection(
                pane,
                r_signed,
                effective_scroll_offset,
                is_focused,
                history_len,
                selection_bounds,
            );

            state.row_states[vr].last_cursor = row_info.current_cursor;
            state.row_states[vr].last_selection_range = row_info.current_selection;

            let row_py = (py_offset as i32) + (r_signed as i32) * (cell_h as i32) + subpixel_y;
            let vis_y_min = row_py.max(render_clip_y_min);
            let vis_y_max = (row_py + cell_h as i32).min(render_clip_y_max);
            if vis_y_max <= vis_y_min {
                continue;
            }
            let draw_py = vis_y_min as u32;
            let vis_h = (vis_y_max - vis_y_min) as u32;
            let src_y_off = (vis_y_min - row_py) as u32;
            let is_vertically_clipped = vis_y_min > row_py || vis_y_max < row_py + cell_h as i32;

            pane_min_y = pane_min_y.min(draw_py);
            pane_max_y = pane_max_y.max(vis_y_max as u32);

            if !pane_full_redraw && !can_smooth_scroll_fast {
                backdrop.fill(fb, tile_x, draw_py, tile_w, vis_h, default_pane_bg);
            }

            let resolved: &mut [ResolvedCell] = if grid_w <= 512 {
                &mut stack_resolved[..grid_w]
            } else {
                &mut scratch_resolved[..grid_w]
            };

            let mut has_custom_bg = false;
            let mut is_blank_row = false;

            grid.with_display_row_slice_signed(r_signed, effective_scroll_offset, |row_cells| {
                // Task 5: Fast path for completely blank dirty row
                let is_cursor_row = pane.is_active
                    && pane.cursor_visible
                    && row_info.is_active_grid_row
                    && row_info.grid_y == grid.cursor.y;

                let row_matches: smallvec::SmallVec<[(usize, usize, usize); 8]> = if pane.is_active
                    && !self.active_search_matches.is_empty()
                {
                    match self
                        .active_search_matches
                        .binary_search_by_key(&row_info.abs_row, |m| m.abs_row)
                    {
                        Ok(found_idx) => {
                            let mut start = found_idx;
                            while start > 0
                                && self.active_search_matches[start - 1].abs_row == row_info.abs_row
                            {
                                start -= 1;
                            }
                            let mut end = found_idx + 1;
                            while end < self.active_search_matches.len()
                                && self.active_search_matches[end].abs_row == row_info.abs_row
                            {
                                end += 1;
                            }
                            self.active_search_matches[start..end]
                                .iter()
                                .enumerate()
                                .map(|(i, m)| (start + i, m.start_col, m.end_col))
                                .collect()
                        }
                        Err(_) => smallvec::SmallVec::new(),
                    }
                } else {
                    smallvec::SmallVec::new()
                };

                let has_search_matches = !row_matches.is_empty();

                if !row_info.is_row_in_selection && !is_cursor_row && !has_search_matches {
                    let all_spaces = row_cells.iter().all(|c| {
                        c.character == ' '
                            && c.background == pane.theme.default_bg
                            && c.underline_color.is_none()
                            && !c.flags.intersects(
                                CellFlags::REVERSE
                                    | CellFlags::BLINK
                                    | CellFlags::UNDERLINE
                                    | CellFlags::DOUBLE_UNDERLINE
                                    | CellFlags::CURLY_UNDERLINE
                                    | CellFlags::STRIKE
                                    | CellFlags::HIDDEN,
                            )
                    });
                    if all_spaces {
                        is_blank_row = true;
                        images.draw(fb, image::Layer::BelowBackground, vis_y_min..vis_y_max);
                        images.draw(fb, image::Layer::BelowText, vis_y_min..vis_y_max);
                        return;
                    }
                }

                // Task 1: Single pass color resolution into resolved scratch buffer
                let mut block_cursor_base_fg = 0u32;
                for col in 0..grid_w {
                    let cell = row_cells.get(col).unwrap_or(&default_cell);
                    let is_selected = is_column_selected(
                        row_info.is_row_in_selection,
                        col,
                        row_info.abs_row,
                        sel_min_x,
                        sel_min_abs_y,
                        sel_max_x,
                        sel_max_abs_y,
                    );
                    let is_reverse = cell.flags.contains(CellFlags::REVERSE);
                    let is_inverted = is_selected ^ is_reverse;

                    let (mut fg, mut bg) = palette.resolve_cell_colors_pane(
                        cell,
                        is_inverted,
                        pane.bold_is_bright,
                        pane_effective_dim,
                        pane.theme,
                        default_pane_bg,
                    );

                    let mut surface_kind = if is_inverted {
                        if is_selected {
                            SurfaceKind::Selection
                        } else {
                            SurfaceKind::Reverse
                        }
                    } else {
                        SurfaceKind::Normal
                    };

                    if !is_selected && !row_matches.is_empty() {
                        for &(match_idx, start_col, end_col) in &row_matches {
                            if col >= start_col && col < end_col {
                                if self.active_search_index == Some(match_idx) {
                                    bg = PackedColor::from_rgb(255, 140, 0).to_u32();
                                    fg = PackedColor::from_rgb(0, 0, 0).to_u32();
                                } else {
                                    bg = PackedColor::from_rgb(230, 190, 40).to_u32();
                                    fg = PackedColor::from_rgb(0, 0, 0).to_u32();
                                }
                                surface_kind = SurfaceKind::SearchMatch;
                                break;
                            }
                        }
                    }

                    let is_cursor = is_cursor_row && col == pane.display_cursor_x;
                    let is_block_cursor = is_cursor
                        && pane.cursor_shape == CursorShape::Block
                        && pane.is_active
                        && is_focused;

                    if is_block_cursor {
                        block_cursor_base_fg = fg;
                        surface_kind = SurfaceKind::BlockCursor;
                        let cell_fg = resolve_bold_bright_fg(
                            cell.foreground,
                            cell.flags,
                            pane.bold_is_bright,
                            palette,
                            &pane.theme.ansi_colors,
                        );
                        let cell_fg_dimmed = cell_fg.dim(pane_effective_dim);
                        bg = PackedColor::from_color(
                            pane.theme
                                .resolve_cursor_color(cell_fg_dimmed)
                                .dim(pane_effective_dim),
                        )
                        .to_u32();
                        fg = PackedColor::from_color(
                            pane.theme
                                .resolve_cursor_text_color(cell.background)
                                .dim(pane_effective_dim),
                        )
                        .to_u32();
                    }

                    let glyph_key = if cell.character != ' '
                        && !cell.flags.contains(CellFlags::WIDE_CONTINUATION)
                    {
                        let is_bold = cell.flags.contains(CellFlags::BOLD);
                        let is_italic = cell.flags.contains(CellFlags::ITALIC);
                        let is_wide = cell.flags.contains(CellFlags::WIDE);
                        let allow_overflow = !is_wide
                            && !cell.character.is_ascii()
                            && col + 1 < grid_w
                            && row_cells
                                .get(col + 1)
                                .is_none_or(|next| next.character == ' ');
                        Some(GlyphKey::with_overflow(
                            cell.character,
                            is_bold,
                            is_italic,
                            is_wide,
                            allow_overflow,
                        ))
                    } else {
                        None
                    };

                    resolved[col] = ResolvedCell {
                        fg,
                        bg,
                        glyph_key,
                        flags: cell.flags,
                        surface_kind,
                    };

                    if bg != default_pane_bg {
                        has_custom_bg = true;
                    }
                }

                images.draw(fb, image::Layer::BelowBackground, vis_y_min..vis_y_max);

                // Pass A: Coalesced Background Spans
                if has_custom_bg {
                    let mut span_start_col = 0usize;
                    let mut span_bg = 0u32;
                    let mut in_span = false;

                    let flush_span =
                        |start_col: usize, end_col: usize, bg: u32, fb: &mut Framebuffer| {
                            if bg != default_pane_bg {
                                let span_px = px_offset + (start_col as u32) * cell_w;
                                let span_w = (((end_col - start_col) as u32) * cell_w)
                                    .min(max_x.saturating_sub(span_px));
                                if span_w > 0 && span_px < max_x {
                                    fb.fill_span(span_px, draw_py, span_w, vis_h, bg);
                                }
                            }
                        };

                    for col in 0..grid_w {
                        let cell = row_cells.get(col).unwrap_or(&default_cell);
                        let res = &resolved[col];
                        let is_block_cursor = res.surface_kind == SurfaceKind::BlockCursor;

                        let is_solid_block = cell.character == '█'
                            && !is_block_cursor
                            && cell.underline_color.is_none()
                            && !cell.flags.intersects(
                                CellFlags::UNDERLINE
                                    | CellFlags::DOUBLE_UNDERLINE
                                    | CellFlags::CURLY_UNDERLINE
                                    | CellFlags::STRIKE,
                            );

                        if is_solid_block {
                            if in_span {
                                flush_span(span_start_col, col, span_bg, fb);
                            }
                            in_span = false;
                        } else if !in_span {
                            span_start_col = col;
                            span_bg = res.bg;
                            in_span = true;
                        } else if res.bg != span_bg {
                            flush_span(span_start_col, col, span_bg, fb);
                            span_start_col = col;
                            span_bg = res.bg;
                        }
                    }

                    if in_span {
                        flush_span(span_start_col, grid_w, span_bg, fb);
                    }
                }

                images.draw(fb, image::Layer::BelowText, vis_y_min..vis_y_max);

                // Pass B: Glyphs, Primitives, Decorations
                let max_col = row_cells.len().min(grid_w);
                let mut col = 0usize;
                while col < max_col {
                    let cell = &row_cells[col];
                    let res = &resolved[col];
                    if res.flags.contains(CellFlags::WIDE_CONTINUATION) {
                        col += 1;
                        continue;
                    }
                    if cell.character == ' '
                        && res.flags.is_empty()
                        && cell.underline_color.is_none()
                    {
                        col += 1;
                        continue;
                    }

                    let px = px_offset.saturating_add((col as u32).saturating_mul(cell_w));
                    if px.saturating_add(cell_w) > max_x {
                        break;
                    }

                    let fg = res.fg;
                    let skip_fg = res.flags.contains(CellFlags::HIDDEN)
                        || (res.flags.contains(CellFlags::BLINK) && !blink_on);

                    let is_wide = res.flags.contains(CellFlags::WIDE);
                    let target_w = if is_wide { cell_w * 2 } else { cell_w };
                    let clip_w = max_x.saturating_sub(px);
                    let clip_h = vis_h;

                    if !skip_fg && cell.character != ' ' && clip_w > 0 && clip_h > 0 {
                        let has_deco = cell.underline_color.is_some()
                            || cell.flags.intersects(
                                CellFlags::UNDERLINE
                                    | CellFlags::DOUBLE_UNDERLINE
                                    | CellFlags::CURLY_UNDERLINE
                                    | CellFlags::STRIKE,
                            );

                        let is_cursor = is_cursor_row && col == pane.display_cursor_x;

                        let is_coalescible_block = !is_wide
                            && !is_cursor
                            && !has_deco
                            && (cell.character == '█'
                                || cell.character == '▀'
                                || ('\u{2581}'..='\u{2587}').contains(&cell.character)
                                || cell.character == '▔');

                        if is_coalescible_block {
                            let mut span_count = 1usize;
                            while col + span_count < max_col {
                                let next_col = col + span_count;
                                let next_px = px_offset
                                    .saturating_add((next_col as u32).saturating_mul(cell_w));
                                if next_px.saturating_add(cell_w) > max_x {
                                    break;
                                }
                                let next_cell = &row_cells[next_col];
                                let next_res = &resolved[next_col];
                                if next_cell.character != cell.character
                                    || next_res.flags.contains(CellFlags::WIDE)
                                    || next_res.flags.contains(CellFlags::WIDE_CONTINUATION)
                                    || next_cell.underline_color.is_some()
                                    || next_res.flags.intersects(
                                        CellFlags::UNDERLINE
                                            | CellFlags::DOUBLE_UNDERLINE
                                            | CellFlags::CURLY_UNDERLINE
                                            | CellFlags::STRIKE,
                                    )
                                {
                                    break;
                                }

                                let next_is_cursor =
                                    is_cursor_row && next_col == pane.display_cursor_x;
                                if next_is_cursor {
                                    break;
                                }

                                if next_res.fg != fg {
                                    break;
                                }
                                span_count += 1;
                            }

                            let span_w = ((span_count as u32) * cell_w).min(clip_w);
                            let (block_y, block_h) = match cell.character {
                                '█' => (row_py, cell_h),
                                '▀' => (row_py, cell_h / 2),
                                '\u{2581}'..='\u{2587}' => {
                                    let frac = (cell.character as u32 - 0x2580) as f32 / 8.0;
                                    let h = ((cell_h as f32 * frac).round() as u32).max(1);
                                    (row_py.saturating_add(cell_h.saturating_sub(h) as i32), h)
                                }
                                '▔' => (row_py, (cell_h / 8).max(1)),
                                _ => unreachable!(),
                            };
                            let b0 = block_y.max(vis_y_min);
                            let b1 = block_y.saturating_add(block_h as i32).min(vis_y_max);
                            if b1 > b0 {
                                fb.fill_span(px, b0 as u32, span_w, (b1 - b0) as u32, fg);
                            }

                            col += span_count;
                            continue;
                        }

                        let prim_w = target_w.min(clip_w);
                        let prim_rendered = if !is_vertically_clipped {
                            try_render_primitive(
                                cell.character,
                                px,
                                draw_py,
                                prim_w,
                                cell_h.min(clip_h),
                                fg,
                                fb,
                            )
                        } else if prim_w > 0 && cell_h > 0 {
                            if prim_fb.width < prim_w || prim_fb.height < cell_h {
                                prim_fb.resize(prim_w.max(prim_fb.width), cell_h.max(prim_fb.height));
                            }
                            // Start from what is already there, which may be part of a picture.
                            let copy_w =
                                (prim_w as usize).min(fb.width.saturating_sub(px) as usize);
                            for row in 0..vis_h {
                                let from = (draw_py + row) as usize * fb.stride + px as usize;
                                let to = (src_y_off + row) as usize * prim_fb.stride;
                                if let Some(line) = fb.pixels.get(from..from + copy_w) {
                                    prim_fb.pixels[to..to + copy_w].copy_from_slice(line);
                                }
                            }
                            if try_render_primitive(
                                cell.character,
                                0,
                                0,
                                prim_w,
                                cell_h,
                                fg,
                                prim_fb,
                            ) {
                                for sy_row in 0..vis_h {
                                    let src_off = ((src_y_off + sy_row) as usize) * prim_fb.stride;
                                    let dst_off =
                                        ((draw_py + sy_row) as usize) * fb.stride + (px as usize);
                                    if src_off + copy_w <= prim_fb.pixels.len()
                                        && dst_off + copy_w <= fb.pixels.len()
                                    {
                                        fb.pixels[dst_off..dst_off + copy_w]
                                            .copy_from_slice(&prim_fb.pixels[src_off..src_off + copy_w]);
                                    }
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !prim_rendered {
                            if let Some(glyph_key) = res.glyph_key {
                                if let Some(glyph_ref) = glyph_cache.get_or_rasterize(glyph_key) {
                                    let left_bleed = glyph_ref.left_bleed as u32;
                                    let can_overhang = is_wide
                                        || glyph_ref.allow_overhang
                                        || (glyph_ref.width > cell_w as u16
                                            && (glyph_key.allow_overflow
                                                || col + 1 >= max_col
                                                || row_cells[col + 1].character == ' '));
                                    let g_clip_w = if can_overhang {
                                        clip_w
                                    } else {
                                        cell_w.min(clip_w)
                                    };
                                    if glyph_ref.is_color {
                                        let pixels = glyph_cache.atlas.get_color(&glyph_ref);
                                        if is_opaque {
                                            blit_color_glyph_rect_clipped_opaque(
                                                fb,
                                                px,
                                                draw_py,
                                                pixels,
                                                glyph_ref.width,
                                                glyph_ref.height,
                                                src_y_off,
                                                g_clip_w,
                                                clip_h,
                                            );
                                        } else {
                                            blit_color_glyph_rect_clipped(
                                                fb,
                                                px,
                                                draw_py,
                                                pixels,
                                                glyph_ref.width,
                                                glyph_ref.height,
                                                src_y_off,
                                                g_clip_w,
                                                clip_h,
                                            );
                                        }
                                    } else if left_bleed == 0
                                        && ((glyph_ref.width as u32) <= cell_w || !can_overhang)
                                    {
                                        let mask = glyph_cache.atlas.get_alpha(&glyph_ref);
                                        if is_opaque {
                                            blit_alpha_glyph_rect_clipped_opaque(
                                                fb,
                                                px,
                                                draw_py,
                                                mask,
                                                glyph_ref.width,
                                                glyph_ref.height,
                                                0,
                                                src_y_off,
                                                fg,
                                                g_clip_w,
                                                clip_h,
                                            );
                                        } else {
                                            blit_alpha_glyph_rect_clipped(
                                                fb,
                                                px,
                                                draw_py,
                                                mask,
                                                glyph_ref.width,
                                                glyph_ref.height,
                                                0,
                                                src_y_off,
                                                fg,
                                                g_clip_w,
                                                clip_h,
                                            );
                                        }
                                    } else {
                                        let mask = glyph_cache.atlas.get_alpha(&glyph_ref);
                                        let raw_draw_x = px as i32 - left_bleed as i32;
                                        let dst_x = raw_draw_x.max(tile_x as i32) as u32;
                                        let src_start_x = (dst_x as i32 - raw_draw_x) as u32;
                                        let raw_end_x = raw_draw_x + glyph_ref.width as i32;
                                        let effective_max_x = if can_overhang {
                                            max_x
                                        } else {
                                            max_x.min(px.saturating_add(cell_w))
                                        };

                                        let resolve_overhang_fg = |neighbor_res: &ResolvedCell| -> u32 {
                                            if neighbor_res.surface_kind != SurfaceKind::Normal {
                                                neighbor_res.fg
                                            } else if res.surface_kind == SurfaceKind::BlockCursor {
                                                block_cursor_base_fg
                                            } else {
                                                palette
                                                    .resolve_cell_colors_pane(
                                                        cell,
                                                        false,
                                                        pane.bold_is_bright,
                                                        pane_effective_dim,
                                                        pane.theme,
                                                        default_pane_bg,
                                                    )
                                                    .0
                                            }
                                        };

                                        let left_fg = if dst_x < px
                                            && col > 0
                                            && res.surface_kind != resolved[col - 1].surface_kind
                                        {
                                            Some(resolve_overhang_fg(&resolved[col - 1]))
                                        } else {
                                            None
                                        };

                                        let cell_end_x = px.saturating_add(cell_w);
                                        let right_fg = if can_overhang
                                            && raw_end_x > cell_end_x as i32
                                            && cell_end_x < effective_max_x
                                            && col + 1 < grid_w
                                            && res.surface_kind != resolved[col + 1].surface_kind
                                        {
                                            Some(resolve_overhang_fg(&resolved[col + 1]))
                                        } else {
                                            None
                                        };

                                        blit_alpha_glyph_with_overhang(
                                            fb,
                                            dst_x,
                                            px,
                                            draw_py,
                                            cell_w,
                                            mask,
                                            glyph_ref.width,
                                            glyph_ref.height,
                                            src_start_x,
                                            src_y_off,
                                            left_bleed,
                                            fg,
                                            left_fg,
                                            right_fg,
                                            effective_max_x,
                                            clip_h,
                                            is_opaque,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    // Decorations
                    let ul_color = if let Some(uc) = cell.underline_color {
                        PackedColor::from_color(uc.dim(pane_effective_dim)).to_u32()
                    } else {
                        fg
                    };

                    let deco_w = target_w.min(clip_w);
                    if deco_w > 0 {
                        if !is_vertically_clipped {
                            if res.flags.contains(CellFlags::UNDERLINE) {
                                draw_underline(fb, px, draw_py, deco_w, cell_h, ul_color);
                            }
                            if res.flags.contains(CellFlags::DOUBLE_UNDERLINE) {
                                draw_double_underline(fb, px, draw_py, deco_w, cell_h, ul_color);
                            }
                            if res.flags.contains(CellFlags::CURLY_UNDERLINE) {
                                draw_curly_underline(fb, px, draw_py, deco_w, cell_h, ul_color);
                            }
                            if res.flags.contains(CellFlags::STRIKE) {
                                draw_strike(fb, px, draw_py, deco_w, cell_h, ul_color);
                            }
                        } else {
                            if res.flags.contains(CellFlags::UNDERLINE) {
                                draw_underline_clipped(
                                    fb, px, row_py, deco_w, cell_h, ul_color, vis_y_min, vis_y_max,
                                );
                            }
                            if res.flags.contains(CellFlags::DOUBLE_UNDERLINE) {
                                draw_double_underline_clipped(
                                    fb, px, row_py, deco_w, cell_h, ul_color, vis_y_min, vis_y_max,
                                );
                            }
                            if res.flags.contains(CellFlags::CURLY_UNDERLINE) {
                                draw_curly_underline_clipped(
                                    fb, px, row_py, deco_w, cell_h, ul_color, vis_y_min, vis_y_max,
                                );
                            }
                            if res.flags.contains(CellFlags::STRIKE) {
                                draw_strike_clipped(
                                    fb, px, row_py, deco_w, cell_h, ul_color, vis_y_min, vis_y_max,
                                );
                            }
                        }
                    }

                    col += 1;
                }
            });

            images.draw(fb, image::Layer::AboveText, vis_y_min..vis_y_max);

            if is_blank_row {
                continue;
            }

            // Render Cursor for this row (non-block or unfocused cursor)
            if let Some((cursor_x, cursor_shape, _)) = row_info.current_cursor
                && (!is_focused || cursor_shape != CursorShape::Block)
            {
                let cursor_px = px_offset.saturating_add((cursor_x as u32).saturating_mul(cell_w));

                let cursor_color = if cursor_x < grid_w {
                    resolved[cursor_x].fg
                } else {
                    palette.default_fg
                };

                if cursor_px.saturating_add(cell_w) <= max_x {
                    if !is_vertically_clipped {
                        draw_cursor(
                            fb,
                            cursor_px,
                            draw_py,
                            cell_w,
                            cell_h,
                            cursor_shape,
                            is_focused && pane.is_active,
                            cursor_color,
                        );
                    } else {
                        draw_cursor_clipped(
                            fb,
                            cursor_px,
                            row_py,
                            cell_w,
                            cell_h,
                            cursor_shape,
                            is_focused && pane.is_active,
                            cursor_color,
                            vis_y_min,
                            vis_y_max,
                        );
                    }
                }
            }
        }

        state.last_scroll_offset = grid.scroll_offset;
        state.last_visual_scroll_px = current_visual_scroll_px;
        state.last_cell_height = cell_h;
        state.last_rect = Some(pane.rect);
        state.last_is_active = pane.is_active;
        state.last_is_focused = is_focused;
        state.last_dim = pane_effective_dim;
        state.last_font_size = font_size;
        state.last_cursor_info = current_cursor_info;
        state.last_selection_bounds = selection_bounds;

        if pane_full_redraw {
            Some((tile_y, tile_y.saturating_add(tile_h).min(fb.height)))
        } else if pane_min_y < pane_max_y {
            Some((pane_min_y, pane_max_y))
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_splits(
        &mut self,
        panes: &[CpuPaneRenderData],
        separators: &[SeparatorRenderData],
        opacity: f32,
        window_dim: f32,
        is_focused: bool,
        target_buffer: Option<&mut [u32]>,
        tab_bar_info: Option<&crate::app::tab::TabBarRenderInfo>,
        separator_color_override: Option<crate::screen::cell::Color>,
        active_separator_color_override: Option<crate::screen::cell::Color>,
    ) -> Option<crate::window::DamageRect> {
        if panes.is_empty() {
            return None;
        }

        let active_pane = panes.iter().find(|p| p.is_active).unwrap_or(&panes[0]);
        let base_theme = active_pane.theme;

        self.prune_stale_caches(panes);

        let opacity = opacity.clamp(0.0, 1.0);
        let effective_dim = if !is_focused {
            window_dim.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let effective_theme = if effective_dim > 0.0 {
            std::borrow::Cow::Owned(base_theme.dimmed(effective_dim))
        } else {
            std::borrow::Cow::Borrowed(base_theme)
        };

        // 1. Sync theme updates
        self.sync_theme_and_palette(&effective_theme, opacity, effective_dim);

        let areas = panes.iter().map(|pane| pane_area(&pane.rect, &self.framebuffer));
        if self.background.prepare(areas, opacity) {
            self.damage.mark_all();
        }

        // 2. Check damage across panes
        let any_pane_damage = self.check_panes_damage(panes, is_focused, effective_dim);

        // 3. Blink animation handling
        let blink_on = (self.start_time.elapsed().as_millis() / 500).is_multiple_of(2);
        let blink_changed = blink_on != self.prev_blink_on;
        self.prev_blink_on = blink_on;
        let any_pane_may_blink = blink_changed
            && panes
                .iter()
                .any(|p| p.grid.has_blink_cells || p.grid.scroll_offset > 0);

        let active_color = active_separator_color_override
            .map(|c| PackedColor::from_color(c).to_u32())
            .unwrap_or(self.palette.tab_accent);
        let inactive_color = separator_color_override
            .map(|c| PackedColor::from_color(c).to_u32())
            .unwrap_or(self.palette.ansi_colors[8]);

        // 4. Tab bar & Separators dirty check
        let new_tab_bar_hash = Self::compute_tab_bar_hash(
            tab_bar_info,
            self.palette.tab_accent,
            self.palette.tab_bar_bg,
        );
        let tab_bar_dirty = new_tab_bar_hash != self.prev_tab_bar_hash;

        let new_separators_hash =
            Self::compute_separators_hash(separators, active_color, inactive_color);
        let separators_dirty = new_separators_hash != self.prev_separators_hash;

        let force_redraw = self.damage.full_redraw
            || any_pane_damage
            || any_pane_may_blink
            || tab_bar_dirty
            || separators_dirty;

        if !force_redraw && !self.damage.has_damage() {
            if let Some(buf) = target_buffer {
                let current_ptr = buf.as_ptr() as usize;
                let target_len = buf.len();
                if (current_ptr != self.last_target_ptr || target_len != self.last_target_len)
                    && target_len == self.framebuffer.pixels.len()
                {
                    buf.copy_from_slice(self.framebuffer.as_slice());
                    self.last_target_ptr = current_ptr;
                    self.last_target_len = target_len;
                }
            }
            return None;
        }

        let mut min_damaged_y = u32::MAX;
        let mut max_damaged_y = 0u32;

        if self.damage.full_redraw {
            min_damaged_y = 0;
            max_damaged_y = self.viewport_height;
            self.framebuffer.clear(self.palette.default_bg);
            self.prev_csd_hash = 0;
        }

        // 5. Pre-ensure glyph caches exist for all panes
        self.ensure_pane_glyph_caches(panes);

        // 6. Render each pane
        for pane in panes {
            if let Some((p_min, p_max)) = self.render_single_pane(
                pane,
                is_focused,
                opacity,
                effective_dim,
                blink_on,
                blink_changed,
            ) {
                min_damaged_y = min_damaged_y.min(p_min);
                max_damaged_y = max_damaged_y.max(p_max);
            }
        }

        // 7. Render Separators
        if !separators.is_empty() {
            self.render_separators(separators, active_color, inactive_color);
            if separators_dirty || self.damage.full_redraw {
                for sep in separators {
                    let y0 = sep.rect.y.round() as u32;
                    let y1 = (sep.rect.y + sep.rect.height).round() as u32;
                    min_damaged_y = min_damaged_y.min(y0);
                    max_damaged_y = max_damaged_y.max(y1);
                }
            }
        }
        self.prev_separators_hash = new_separators_hash;

        // 8. Render Tab Bar
        if let Some(tab_bar) = tab_bar_info {
            if tab_bar_dirty || self.damage.full_redraw {
                self.render_tab_bar(tab_bar, self.csd_height);
                let tab_h = tab_bar.height.ceil() as u32;
                min_damaged_y = min_damaged_y.min(self.csd_height);
                max_damaged_y = max_damaged_y.max(self.csd_height + tab_h);
            }
        }
        self.prev_tab_bar_hash = new_tab_bar_hash;

        // 9. Present to target buffer (if provided)
        match target_buffer {
            Some(buf) if buf.len() == self.framebuffer.pixels.len() => {
                let current_ptr = buf.as_ptr() as usize;
                let target_len = buf.len();
                let same_target =
                    current_ptr == self.last_target_ptr && target_len == self.last_target_len;
                let full_copy = self.damage.full_redraw
                    || (min_damaged_y == 0 && max_damaged_y >= self.viewport_height);
                let _ = copy_framebuffer_to_target(
                    self.framebuffer.as_slice(),
                    self.viewport_width,
                    self.viewport_height,
                    buf,
                    same_target,
                    full_copy,
                    min_damaged_y,
                    max_damaged_y,
                );
                self.last_target_ptr = current_ptr;
                self.last_target_len = target_len;
            }
            _ => {
                // Framebuffer may have diverged from any previously-targeted buffer.
                self.invalidate_target_buffer();
            }
        }

        self.damage.clear();

        if min_damaged_y < max_damaged_y {
            Some(crate::window::DamageRect {
                x: 0,
                y: min_damaged_y,
                width: self.viewport_width,
                height: max_damaged_y.saturating_sub(min_damaged_y).max(1),
            })
        } else {
            None
        }
    }
}

/// The part of the window covered by a pane, including its padding.
fn pane_area(rect: &PaneRect, fb: &Framebuffer) -> background::Area {
    let clip = |start: f32, size: f32, limit: u32| {
        let start = (start.round() as u32).min(limit);
        (start, (size.round() as u32).min(limit - start))
    };
    let (x, width) = clip(rect.x, rect.width, fb.width);
    let (y, height) = clip(rect.y, rect.height, fb.height);
    background::Area { x, y, width, height }
}

/// Copies either the full framebuffer or only the damaged vertical row band `[min_y, max_y)`
/// into `target`. Returns the number of `u32` pixels copied.
#[allow(clippy::too_many_arguments)]
fn copy_framebuffer_to_target(
    fb: &[u32],
    width: u32,
    height: u32,
    target: &mut [u32],
    same_target: bool,
    full_copy: bool,
    min_y: u32,
    max_y: u32,
) -> usize {
    if fb.len() != target.len() {
        return 0;
    }
    if !same_target || full_copy {
        target.copy_from_slice(fb);
        return fb.len();
    }
    if min_y < max_y {
        let stride = width as usize;
        let y0 = min_y.min(height) as usize;
        let y1 = max_y.min(height) as usize;
        let start = y0.saturating_mul(stride);
        let end = y1.saturating_mul(stride).min(target.len());
        if start < end {
            target[start..end].copy_from_slice(&fb[start..end]);
            return end - start;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_csd_window_borders_restores_prompt_line_edges() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 100, 100, true, 1.0);
        renderer.csd_height = 30;
        let border_color = 0xFF1B1B1B;

        // Simulate prompt line dirty row filling across entire width (x: 0..100 at y = 50) with transparent/terminal bg
        let prompt_row_y = 50;
        let default_pane_bg = 0x80222222; // semi-transparent background
        renderer.framebuffer.fill_span(0, prompt_row_y, 100, 15, default_pane_bg);

        // Before restoring borders, column 0 and column 99 have default_pane_bg
        assert_eq!(renderer.framebuffer.pixels[prompt_row_y as usize * 100], default_pane_bg);
        assert_eq!(renderer.framebuffer.pixels[prompt_row_y as usize * 100 + 99], default_pane_bg);

        // Render CSD window borders
        renderer.render_csd_window_borders(border_color);

        // Both edges must now be restored to the opaque border color
        assert_eq!(renderer.framebuffer.pixels[prompt_row_y as usize * 100], border_color);
        assert_eq!(renderer.framebuffer.pixels[prompt_row_y as usize * 100 + 99], border_color);
    }

    #[test]
    fn test_render_splits_full_damage_invalidates_csd_hash_to_prevent_disappearance() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 100, 100, true, 1.0);
        let layout = crate::window::csd::CsdButtonLayout::default();
        let palette = crate::window::csd::CsdPalette::dark();

        // 1. Initial CSD render
        let redrawn1 = renderer.render_csd_title_bar(
            "Velox", 30, true, false, None, None, &layout, &palette,
        );
        assert!(redrawn1);
        assert_ne!(renderer.prev_csd_hash, 0);

        // 2. Mark full damage (e.g. window focus change / resize / dim update)
        renderer.damage.mark_all();
        assert!(renderer.damage.full_redraw);

        // 3. render_splits clears the framebuffer
        let grid = crate::screen::grid::Grid::new(
            10,
            10,
            crate::screen::cell::Color {
                r: 255,
                g: 255,
                b: 255,
            },
            crate::screen::cell::Color { r: 0, g: 0, b: 0 },
            10,
            false,
        );
        let pane_rect = crate::app::split::PaneRect {
            pane_id: 1,
            x: 0.0,
            y: 30.0,
            width: 100.0,
            height: 70.0,
            padding_x: 0.0,
            padding_y: 0.0,
            cols: 10,
            rows: 10,
            cell_width: 8.0,
            cell_height: 16.0,
        };
        let pane_data = CpuPaneRenderData {
            pane_id: 1,
            rect: pane_rect,
            cells: &grid.cells,
            grid: &grid,
            font_size: 14.0,
            theme: &theme,
            bold_is_bright: true,
            cursor_visible: false,
            cursor_shape: crate::screen::cursor::CursorShape::Block,
            display_cursor_x: 0,
            is_active: true,
        };

        renderer.render_splits(&[pane_data], &[], 1.0, 0.0, true, None, None, None, None);

        // Because full damage cleared the framebuffer, prev_csd_hash must have been reset to 0
        assert_eq!(
            renderer.prev_csd_hash, 0,
            "prev_csd_hash must be reset on full damage"
        );

        // 4. Calling render_csd_title_bar with the exact same title/buttons MUST redraw
        let redrawn2 = renderer.render_csd_title_bar(
            "Velox", 30, true, false, None, None, &layout, &palette,
        );
        assert!(
            redrawn2,
            "CSD title bar must be redrawn so it never disappears after full damage"
        );
    }

    #[test]
    fn test_confirm_dialog_layout_and_render() {
        assert!(ConfirmDialogLayout::compute(100, 100, 8, 16, 0, 0, 0, 0).is_none());

        let layout = ConfirmDialogLayout::compute(800, 600, 8, 16, 30, 26, 8, 4)
            .expect("800x600 viewport must fit confirm bottom bar");
        let (bx, by, bw, bh) = layout.box_rect;
        let (yx, yy, yw, yh) = layout.yes_rect;
        let (nx, ny, nw, nh) = layout.no_rect;

        assert_eq!(bx, 8);
        assert_eq!(bw, 800 - 16);
        assert_eq!(bh, 26);
        assert_eq!(
            by,
            600 - 26 - 4 - bh,
            "bar must sit above alert banner with bottom padding"
        );
        assert!(yx >= bx && yx + yw <= bx + bw);
        assert!(nx >= bx && nx + nw <= bx + bw);
        assert!(yy >= by && yy + yh <= by + bh);
        assert!(ny >= by && ny + nh <= by + bh);
        assert!(yx + yw < nx, "Yes and No buttons must not overlap");

        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 800, 600, true, 1.0);
        let expected = ConfirmDialogLayout::compute(
            800,
            600,
            renderer.tab_glyph_cache.cell_width,
            renderer.tab_glyph_cache.cell_height,
            renderer.csd_height,
            0,
            8,
            4,
        )
        .expect("renderer tab glyph metrics must fit confirm bottom bar");
        assert_eq!(expected.box_rect.0, 8);
        assert_eq!(expected.box_rect.1, 600 - 4 - expected.box_rect.3);
        assert_eq!(expected.box_rect.2, 800 - 16);
        let dialog = crate::app::app::ConfirmExitDialog {
            summary: "sleep (tab 1)".to_string(),
            selected_yes: false,
            hovered_yes: false,
            hovered_no: false,
        };
        let dmg = renderer
            .render_confirm_exit_dialog(&dialog, 0, 8, 4)
            .expect("render_confirm_exit_dialog should return bottom bar damage rect");
        assert_eq!(dmg.x, expected.box_rect.0);
        assert_eq!(dmg.y, expected.box_rect.1);
        assert_eq!(dmg.width, expected.box_rect.2);
        assert_eq!(dmg.height, expected.box_rect.3);
    }

    #[test]
    fn test_search_overlay_padding_layout() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 800, 600, true, 1.0);
        let mut search = crate::screen::search::SearchState::default();
        search.open(1);

        let expected_h = (renderer.tab_glyph_cache.cell_height.max(1) + 8).max(24);
        let dmg = renderer
            .render_search_overlay(&search, 0, 12, 6)
            .expect("800x600 viewport must fit padded search bottom bar");
        assert_eq!(dmg.x, 12);
        assert_eq!(dmg.width, 800 - 24);
        assert_eq!(dmg.height, expected_h);
        assert_eq!(dmg.y, 600 - 6 - expected_h);

        let dmg_with_banner = renderer
            .render_search_overlay(&search, 26, 12, 6)
            .expect("800x600 viewport must fit padded search bottom bar above banner");
        assert_eq!(dmg_with_banner.x, 12);
        assert_eq!(dmg_with_banner.width, 800 - 24);
        assert_eq!(dmg_with_banner.y, 600 - 26 - 6 - expected_h);
    }

    #[test]
    fn test_selection_diff_rows_marks_only_changed_boundaries() {
        let mut dirty = [false; 24];
        // Viewport covers abs rows 480..=503 while selection spans 0..=500 -> 0..=501
        CpuRenderer::mark_selection_diff_rows(
            &mut dirty,
            ((0, 0), (10, 500)),
            ((0, 0), (12, 501)),
            480,
            503,
        );
        for (idx, &is_dirty) in dirty.iter().enumerate() {
            let expected = idx == 20 || idx == 21; // abs 500 and 501
            assert_eq!(
                is_dirty, expected,
                "row {} dirty mismatch: expected {}, got {}",
                idx, expected, is_dirty
            );
        }
    }

    #[test]
    fn test_render_csd_title_bar_small_framebuffer_height_no_panic() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 120, 6, true, 1.0);
        let palette = crate::window::csd::CsdPalette::dark();
        let layout = crate::window::csd::CsdButtonLayout::parse(":minimize,maximize,close");

        // Unmaximized height < 10 with w >= 24 and csd_height >= 12 must not panic
        renderer.render_csd_title_bar(
            "Velox",
            36,
            true,
            false,
            None,
            None,
            &layout,
            &palette,
        );
    }

    #[test]
    fn test_csd_corner_and_circle_masks_bounds() {
        for r in 0..=16 {
            let mask = CornerMask::for_radius(r);
            assert_eq!(mask.radius, r);
            assert_eq!(mask.tl.len(), (r * r) as usize);
        }
        for d in 12..=32 {
            let mask = CircleMask::for_diameter(d);
            assert_eq!(mask.diameter, d);
            assert!(!mask.pixels.is_empty());
        }
        // CircleMask center of mass must sit at (0.0, 0.0) relative to (cx, cy) so
        // even-sized SVG button icons (e.g. Mint-Y 16x16 close-icon.svg) align concentrically.
        let m18 = CircleMask::for_diameter(18);
        let (mut sum_a, mut sum_x, mut sum_y) = (0.0f64, 0.0f64, 0.0f64);
        for &(dx, dy, a) in &m18.pixels {
            let af = a as f64;
            sum_a += af;
            sum_x += af * (dx as f64 + 0.5);
            sum_y += af * (dy as f64 + 0.5);
        }
        assert!((sum_x / sum_a).abs() < 1e-6);
        assert!((sum_y / sum_a).abs() < 1e-6);

        // Verify procedural GNOME/Adwaita Close X is centered concentrically on CircleMask(22).
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 60, true, 1.0);
        let metrics = crate::window::csd::CsdMetrics::adwaita();
        let mut pal = crate::window::csd::CsdPalette::dark();
        pal.close_bg = 0xFF333333;
        pal.close_fg = 0xFFFFFFFF;
        let layout = crate::window::csd::CsdButtonLayout::parse(":close");
        renderer.csd_icons = None;
        renderer.csd_height = metrics.height;
        renderer.render_csd_title_bar_with_metrics(
            "",
            true,
            crate::window::csd::CsdWindowState::ACTIVATED,
            None,
            None,
            &layout,
            &pal,
            &metrics,
        );
        let rect = layout.compute_button_rects_with_metrics(200, &metrics)[0];
        let cx = rect.center_x.round() as i32;
        let cy = rect.center_y.round() as i32;
        let (mut gx, mut gy, mut gn) = (0.0f64, 0.0f64, 0.0f64);
        for dy in -12..=12 {
            for dx in -12..=12 {
                let px = renderer.framebuffer.pixels
                    [(cy + dy) as usize * renderer.framebuffer.stride + (cx + dx) as usize];
                if px == 0xFFFFFFFF {
                    gx += dx as f64 + 0.5;
                    gy += dy as f64 + 0.5;
                    gn += 1.0;
                }
            }
        }
        assert!(gn > 0.0);
        assert!((gx / gn).abs() < 1e-6, "GNOME close X x-offset: {}", gx / gn);
        assert!((gy / gn).abs() < 1e-6, "GNOME close X y-offset: {}", gy / gn);
    }

    #[test]
    fn test_render_csd_cinnamon_mint_states_and_borders() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 240, 80, true, 1.0);
        let metrics = crate::window::csd::CsdMetrics::cinnamon_mint(None);
        assert_eq!(metrics.height, 30);
        assert_eq!(metrics.corner_radius, 8);
        assert_eq!(metrics.button_diameter, 18);

        let mut palette = crate::window::csd::CsdPalette::light();
        palette.bg = 0xFFEBEBED;
        palette.inactive_bg = 0xFFF3F3F4;
        palette.border = 0xFFBDBDBD;
        palette.inactive_border = 0xFFCACACA;
        palette.top_highlight = 0xFFEEEEEE;
        palette.close_bg = 0xFF1F9EDE;
        palette.close_inactive_bg = 0xFFA9A9AB;
        palette.close_fg = 0xFFFFFFFF;
        palette.close_hover_fg = 0xFFFFFFFF;
        let layout = crate::window::csd::CsdButtonLayout::default();

        renderer.csd_height = metrics.height;
        // 1. Floating focused: rounded top corners, wm_highlight on row 1, close circle = Aqua
        renderer.render_csd_title_bar_with_metrics(
            "Velox",
            true,
            crate::window::csd::CsdWindowState::ACTIVATED,
            None,
            None,
            &layout,
            &palette,
            &metrics,
        );
        assert_eq!(renderer.framebuffer.pixels[0], 0x00000000);
        assert_eq!(renderer.framebuffer.pixels[renderer.framebuffer.stride + 120], 0xFFEEEEEE);
        // Min button idle pixel slightly offset from center must remain bar_bg (no idle disk)
        let min_cx = (240 - 3 - 2 * 26 - 13) as usize;
        let min_cy = 15usize;
        assert_eq!(
            renderer.framebuffer.pixels[(min_cy - 6) * renderer.framebuffer.stride + min_cx],
            palette.bg
        );
        // Close button fill pixel (inside circle, off 1px X arms) must be Aqua #1F9EDE
        let close_cx = (240 - 3 - 13) as usize;
        let close_cy = 15usize;
        assert_eq!(close_cx, 240 - 16);
        assert_eq!(close_cx - min_cx, 52);
        assert_eq!(
            renderer.framebuffer.pixels[(close_cy - 5) * renderer.framebuffer.stride + close_cx],
            0xFF1F9EDE
        );

        // 2. Unfocused: close button fill switches to backdrop gray #A9A9AB
        renderer.render_csd_title_bar_with_metrics(
            "Velox",
            false,
            crate::window::csd::CsdWindowState::empty(),
            None,
            None,
            &layout,
            &palette,
            &metrics,
        );
        assert_eq!(
            renderer.framebuffer.pixels[(close_cy - 5) * renderer.framebuffer.stride + close_cx],
            0xFFA9A9AB
        );

        // 3. Tiled left: top-left corner is square border, left window border omitted
        let tiled_left =
            crate::window::csd::CsdWindowState::ACTIVATED | crate::window::csd::CsdWindowState::TILED_LEFT;
        renderer.framebuffer.fill_span(0, 0, 240, 80, 0xFF112233);
        renderer.damage.mark_all();
        renderer.render_csd_title_bar_with_metrics(
            "Velox",
            true,
            tiled_left,
            None,
            None,
            &layout,
            &palette,
            &metrics,
        );
        assert_eq!(renderer.framebuffer.pixels[0], palette.border);
        renderer.render_csd_window_borders_for_state(palette.border, tiled_left);
        assert_eq!(
            renderer.framebuffer.pixels[50 * renderer.framebuffer.stride],
            0xFF112233,
            "Left border must be omitted when tiled left"
        );
        assert_eq!(
            renderer.framebuffer.pixels[50 * renderer.framebuffer.stride + 239],
            palette.border,
            "Right border must remain drawn when tiled left"
        );
    }

    fn make_single_pane_data<'a>(
        grid: &'a Grid,
        theme: &'a Theme,
        cw: f32,
        ch: f32,
    ) -> CpuPaneRenderData<'a> {
        CpuPaneRenderData {
            pane_id: 1,
            rect: PaneRect {
                pane_id: 1,
                x: 0.0,
                y: 0.0,
                width: grid.width as f32 * cw,
                height: grid.height as f32 * ch,
                padding_x: 0.0,
                padding_y: 0.0,
                cols: grid.width,
                rows: grid.height,
                cell_width: cw,
                cell_height: ch,
            },
            cells: &grid.cells,
            grid,
            font_size: 14.0,
            theme,
            bold_is_bright: true,
            cursor_visible: false,
            cursor_shape: CursorShape::Block,
            display_cursor_x: 0,
            is_active: true,
        }
    }

    #[test]
    fn test_copy_framebuffer_to_target_partial_full_empty_and_clamped() {
        let width = 10u32;
        let height = 8u32;
        let fb: Vec<u32> = (0..(width * height)).collect();

        // Full copy when target changed
        let mut dst = vec![0xDEAD_BEEFu32; (width * height) as usize];
        let copied = copy_framebuffer_to_target(&fb, width, height, &mut dst, false, false, 2, 4);
        assert_eq!(copied, (width * height) as usize);
        assert_eq!(dst, fb);

        // Partial copy on same target copies only [2..4)
        let mut dst = vec![0xCAFE_BABEu32; (width * height) as usize];
        let copied = copy_framebuffer_to_target(&fb, width, height, &mut dst, true, false, 2, 4);
        assert_eq!(copied, 20);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let idx = y * width as usize + x;
                if (2..4).contains(&y) {
                    assert_eq!(dst[idx], fb[idx]);
                } else {
                    assert_eq!(dst[idx], 0xCAFE_BABEu32);
                }
            }
        }

        // Empty damage copies 0 pixels
        let copied = copy_framebuffer_to_target(&fb, width, height, &mut dst, true, false, 5, 5);
        assert_eq!(copied, 0);

        // Out-of-bounds max_y clamps cleanly to height
        let copied = copy_framebuffer_to_target(&fb, width, height, &mut dst, true, false, 6, 999);
        assert_eq!(copied, 20);
        assert_eq!(&dst[60..80], &fb[60..80]);

        // Mismatched lengths safely copy 0
        let mut short = vec![0u32; 4];
        assert_eq!(
            copy_framebuffer_to_target(&fb, width, height, &mut short, false, true, 0, 8),
            0
        );
    }

    #[test]
    fn test_render_splits_partial_copy_updates_only_damaged_rows_on_same_target() {
        let theme = Theme::default();
        let w = 200u32;
        let h = 160u32;
        let mut renderer = CpuRenderer::new("monospace", 12.0, 1.0, &theme, w, h, true, 1.0);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols = (w as f32 / cw) as usize;
        let rows = (h as f32 / ch) as usize;
        assert!(rows >= 4);

        let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 0, false);
        let mut target = vec![0u32; (w * h) as usize];

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target), None, None, None);
        assert_eq!(target, renderer.framebuffer.pixels);

        // Write sentinel into undamaged rows (row 0 and last row)
        let sentinel = 0x1122_3344u32;
        let ch_px = ch as usize;
        let w_px = w as usize;
        for x in 0..w_px {
            target[x] = sentinel;
            target[(h as usize - 1) * w_px + x] = sentinel;
        }

        // Dirty only middle row
        let dirty_row = rows / 2;
        grid.damage.clear();
        grid.cells[dirty_row * cols].character = 'Z';
        grid.damage.mark_dirty(dirty_row);

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        let dmg = renderer
            .render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target), None, None, None)
            .expect("dirty row must emit damage");

        let y0 = dmg.y as usize;
        let y1 = (dmg.y + dmg.height) as usize;
        assert_eq!(&target[y0 * w_px..y1 * w_px], &renderer.framebuffer.pixels[y0 * w_px..y1 * w_px]);
        assert!(y0 >= ch_px || y1 < (h as usize - 1));
        assert_eq!(target[0], sentinel, "undamaged top row must not be overwritten");
        assert_eq!(
            target[(h as usize - 1) * w_px],
            sentinel,
            "undamaged bottom row must not be overwritten"
        );
    }

    #[test]
    fn test_render_splits_full_copy_when_target_buffer_changes() {
        let theme = Theme::default();
        let w = 200u32;
        let h = 160u32;
        let mut renderer = CpuRenderer::new("monospace", 12.0, 1.0, &theme, w, h, true, 1.0);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols = (w as f32 / cw) as usize;
        let rows = (h as f32 / ch) as usize;

        let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 0, false);
        grid.cells[0].character = 'A';
        let mut target_a = vec![0u32; (w * h) as usize];
        let mut target_b = vec![0xDEAD_BEEFu32; (w * h) as usize];

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target_a), None, None, None);

        // Dirty only row 1 and switch to target_b
        grid.damage.clear();
        grid.cells[cols].character = 'B';
        grid.damage.mark_dirty(1);
        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target_b), None, None, None);
        assert_eq!(target_b, renderer.framebuffer.pixels);

        // No-damage frame into target_a must also perform a full copy because target changed from target_b
        target_a.fill(0xCAFE_BABEu32);
        grid.damage.clear();
        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        assert!(
            renderer
                .render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target_a), None, None, None)
                .is_none()
        );
        assert_eq!(target_a, renderer.framebuffer.pixels);
    }

    #[test]
    fn test_render_splits_invalidates_target_on_none_dirty_render() {
        let theme = Theme::default();
        let w = 200u32;
        let h = 160u32;
        let mut renderer = CpuRenderer::new("monospace", 12.0, 1.0, &theme, w, h, true, 1.0);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols = (w as f32 / cw) as usize;
        let rows = (h as f32 / ch) as usize;

        let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 0, false);
        let mut target = vec![0u32; (w * h) as usize];

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target), None, None, None);

        // Dirty render with target_buffer: None updates framebuffer but not `target`
        grid.damage.clear();
        grid.cells[0].character = 'X';
        grid.damage.mark_dirty(0);
        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, None, None, None, None);
        assert_ne!(target, renderer.framebuffer.pixels);

        // Next call with Some(&mut target) and no new damage must still sync the updated framebuffer
        grid.damage.clear();
        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, Some(&mut target), None, None, None);
        assert_eq!(target, renderer.framebuffer.pixels);
    }

    fn fill_grid_distinct_rows(
        grid: &mut Grid,
        fg: crate::screen::cell::Color,
        bg: crate::screen::cell::Color,
    ) {
        let chars = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        for y in 0..grid.height {
            grid.cursor.x = 0;
            grid.cursor.y = y;
            let ch = chars[y % chars.len()];
            let line = vec![ch; grid.width.min(6)];
            grid.put_ascii_slice(&line, fg, bg, None, CellFlags::empty());
        }
    }

    #[test]
    fn test_scroll_damage_falls_back_to_full_redraw_when_more_than_three_rows_dirty() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 180, true, 1.0);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols = (200.0 / cw) as usize;
        let rows = (180.0 / ch) as usize;
        assert!(rows >= 6);

        let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 100, false);
        fill_grid_distinct_rows(&mut grid, theme.default_fg, theme.default_bg);

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, None, None, None, None);

        // Clear damage, perform 1-line scroll (shift_up_one fast path), then dirty 3 more rows
        // so dirty_indices().len() == 4 (> 3), making can_scroll_optimize false.
        grid.damage.clear();
        grid.scroll(1, theme.default_bg);
        assert!(!grid.damage.full_redraw);
        assert_eq!(grid.damage.scrolled_lines, 1);
        grid.cursor.x = 0;
        grid.cursor.y = rows - 1;
        grid.put_ascii_slice(b"NEWROW", theme.default_fg, theme.default_bg, None, CellFlags::empty());
        for r in [0, 1, 2] {
            grid.cursor.x = 0;
            grid.cursor.y = r;
            grid.put_ascii_slice(b"UPD", theme.default_fg, theme.default_bg, None, CellFlags::empty());
        }
        assert!(grid.damage.dirty_indices().len() > 3);
        assert!(!grid.damage.full_redraw);

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], 1.0, 0.0, true, None, None, None, None);
        let actual = renderer.framebuffer.pixels.clone();

        // Compare against a fresh full redraw of the exact same grid state.
        let mut ref_renderer =
            CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 180, true, 1.0);
        grid.damage.mark_all();
        let ref_pane = make_single_pane_data(&grid, &theme, cw, ch);
        ref_renderer.render_splits(&[ref_pane], &[], 1.0, 0.0, true, None, None, None, None);

        assert_eq!(
            actual, ref_renderer.framebuffer.pixels,
            "ineligible scroll damage must fall back to full pane redraw without stale/duplicated rows"
        );
    }

    #[test]
    fn test_scroll_damage_falls_back_to_full_redraw_when_translucent() {
        let theme = Theme::default();
        let opacity = 0.85f32;
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 180, true, opacity);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols = (200.0 / cw) as usize;
        let rows = (180.0 / ch) as usize;
        assert!(rows >= 6);

        let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 100, false);
        fill_grid_distinct_rows(&mut grid, theme.default_fg, theme.default_bg);

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], opacity, 0.0, true, None, None, None, None);

        grid.damage.clear();
        grid.scroll(1, theme.default_bg);
        assert!(!grid.damage.full_redraw);
        assert_eq!(grid.damage.scrolled_lines, 1);
        grid.cursor.x = 0;
        grid.cursor.y = rows - 1;
        grid.put_ascii_slice(b"BOTTOM", theme.default_fg, theme.default_bg, None, CellFlags::empty());

        let pane = make_single_pane_data(&grid, &theme, cw, ch);
        renderer.render_splits(&[pane], &[], opacity, 0.0, true, None, None, None, None);
        let actual = renderer.framebuffer.pixels.clone();

        let mut ref_renderer =
            CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 180, true, opacity);
        grid.damage.mark_all();
        let ref_pane = make_single_pane_data(&grid, &theme, cw, ch);
        ref_renderer.render_splits(&[ref_pane], &[], opacity, 0.0, true, None, None, None, None);

        assert_eq!(
            actual, ref_renderer.framebuffer.pixels,
            "translucent 1-line scroll must fall back to full pane redraw"
        );
    }

    #[test]
    fn test_scroll_damage_fast_path_isolated_to_pane_rect_in_splits() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 320, 180, true, 1.0);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols_per_pane = (160.0 / cw) as usize;
        let rows = (180.0 / ch) as usize;
        assert!(cols_per_pane >= 6 && rows >= 6);

        let mut left_grid =
            Grid::new(cols_per_pane, rows, theme.default_fg, theme.default_bg, 100, false);
        let mut right_grid =
            Grid::new(cols_per_pane, rows, theme.default_fg, theme.default_bg, 100, false);
        fill_grid_distinct_rows(&mut left_grid, theme.default_fg, theme.default_bg);
        fill_grid_distinct_rows(&mut right_grid, theme.default_fg, theme.default_bg);

        let left_w = cols_per_pane as f32 * cw;
        let right_x = left_w;
        let pane_h = rows as f32 * ch;

        fn make_pane<'a>(
            id: u64,
            x: f32,
            w: f32,
            h: f32,
            cols: usize,
            rows: usize,
            cw: f32,
            ch: f32,
            g: &'a Grid,
            theme: &'a Theme,
            is_active: bool,
        ) -> CpuPaneRenderData<'a> {
            CpuPaneRenderData {
                pane_id: id,
                rect: PaneRect {
                    pane_id: id,
                    x,
                    y: 0.0,
                    width: w,
                    height: h,
                    padding_x: 0.0,
                    padding_y: 0.0,
                    cols,
                    rows,
                    cell_width: cw,
                    cell_height: ch,
                },
                cells: &g.cells,
                grid: g,
                font_size: 14.0,
                theme,
                bold_is_bright: true,
                cursor_visible: false,
                cursor_shape: CursorShape::Block,
                display_cursor_x: 0,
                is_active,
            }
        }

        renderer.render_splits(
            &[
                make_pane(1, 0.0, left_w, pane_h, cols_per_pane, rows, cw, ch, &left_grid, &theme, true),
                make_pane(2, right_x, left_w, pane_h, cols_per_pane, rows, cw, ch, &right_grid, &theme, false),
            ],
            &[],
            1.0,
            0.0,
            true,
            None,
            None,
            None,
            None,
        );
        let fb_before = renderer.framebuffer.pixels.clone();

        // Scroll only the left pane via the 1-line scroll fast path.
        left_grid.damage.clear();
        right_grid.damage.clear();
        left_grid.scroll(1, theme.default_bg);
        assert!(!left_grid.damage.full_redraw);
        assert_eq!(left_grid.damage.scrolled_lines, 1);
        left_grid.cursor.x = 0;
        left_grid.cursor.y = rows - 1;
        left_grid.put_ascii_slice(b"SCROLL", theme.default_fg, theme.default_bg, None, CellFlags::empty());

        renderer.render_splits(
            &[
                make_pane(1, 0.0, left_w, pane_h, cols_per_pane, rows, cw, ch, &left_grid, &theme, true),
                make_pane(2, right_x, left_w, pane_h, cols_per_pane, rows, cw, ch, &right_grid, &theme, false),
            ],
            &[],
            1.0,
            0.0,
            true,
            None,
            None,
            None,
            None,
        );

        let stride = renderer.framebuffer.stride;
        let rx0 = right_x.round() as usize;
        let rx1 = (right_x + left_w).round() as usize;
        for y in 0..(pane_h.round() as usize) {
            let row_off = y * stride;
            assert_eq!(
                &renderer.framebuffer.pixels[row_off + rx0..row_off + rx1],
                &fb_before[row_off + rx0..row_off + rx1],
                "right pane row {y} must not be shifted when left pane scrolls"
            );
        }

        // Compare the entire framebuffer against a fresh full redraw.
        let mut ref_renderer =
            CpuRenderer::new("monospace", 14.0, 1.0, &theme, 320, 180, true, 1.0);
        left_grid.damage.mark_all();
        right_grid.damage.mark_all();
        ref_renderer.render_splits(
            &[
                make_pane(1, 0.0, left_w, pane_h, cols_per_pane, rows, cw, ch, &left_grid, &theme, true),
                make_pane(2, right_x, left_w, pane_h, cols_per_pane, rows, cw, ch, &right_grid, &theme, false),
            ],
            &[],
            1.0,
            0.0,
            true,
            None,
            None,
            None,
            None,
        );
        assert_eq!(renderer.framebuffer.pixels, ref_renderer.framebuffer.pixels);
    }

    #[test]
    fn test_scroll_damage_fast_path_clears_old_cursor_and_matches_full_redraw() {
        let theme = Theme::default();
        let mut renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 180, true, 1.0);
        let cw = renderer.glyph_cache.cell_width as f32;
        let ch = renderer.glyph_cache.cell_height as f32;
        let cols = (200.0 / cw) as usize;
        let rows = (180.0 / ch) as usize;
        assert!(rows >= 6);

        let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 100, false);
        fill_grid_distinct_rows(&mut grid, theme.default_fg, theme.default_bg);
        grid.cursor.x = 2;
        grid.cursor.y = rows - 1;
        grid.cursor.visible = true;

        fn make_pane<'a>(
            g: &'a Grid,
            theme: &'a Theme,
            cols: usize,
            rows: usize,
            cw: f32,
            ch: f32,
        ) -> CpuPaneRenderData<'a> {
            CpuPaneRenderData {
                pane_id: 1,
                rect: PaneRect {
                    pane_id: 1,
                    x: 0.0,
                    y: 0.0,
                    width: cols as f32 * cw,
                    height: rows as f32 * ch,
                    padding_x: 0.0,
                    padding_y: 0.0,
                    cols,
                    rows,
                    cell_width: cw,
                    cell_height: ch,
                },
                cells: &g.cells,
                grid: g,
                font_size: 14.0,
                theme,
                bold_is_bright: true,
                cursor_visible: true,
                cursor_shape: CursorShape::Block,
                display_cursor_x: g.cursor.x.min(cols.saturating_sub(1)),
                is_active: true,
            }
        }

        renderer.render_splits(
            &[make_pane(&grid, &theme, cols, rows, cw, ch)],
            &[],
            1.0,
            0.0,
            true,
            None,
            None,
            None,
            None,
        );

        // Scroll 1 line up with cursor staying on the bottom row.
        grid.damage.clear();
        grid.scroll(1, theme.default_bg);
        assert!(!grid.damage.full_redraw);
        assert_eq!(grid.damage.scrolled_lines, 1);
        grid.cursor.x = 0;
        grid.cursor.y = rows - 1;
        grid.put_ascii_slice(b"NEXT", theme.default_fg, theme.default_bg, None, CellFlags::empty());

        renderer.render_splits(
            &[make_pane(&grid, &theme, cols, rows, cw, ch)],
            &[],
            1.0,
            0.0,
            true,
            None,
            None,
            None,
            None,
        );
        let actual = renderer.framebuffer.pixels.clone();

        let mut ref_renderer =
            CpuRenderer::new("monospace", 14.0, 1.0, &theme, 200, 180, true, 1.0);
        grid.damage.mark_all();
        ref_renderer.render_splits(
            &[make_pane(&grid, &theme, cols, rows, cw, ch)],
            &[],
            1.0,
            0.0,
            true,
            None,
            None,
            None,
            None,
        );

        assert_eq!(
            actual, ref_renderer.framebuffer.pixels,
            "1-line scroll fast path must erase shifted old cursor and match full redraw"
        );
    }
}
