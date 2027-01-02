use super::atlas::{GlyphAtlas, GlyphRef};
use crate::font::fallback::FallbackManager;
use crate::font::loader::{is_braille, is_nerd_font_or_pua, is_powerline};
use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use ahash::AHashMap;

/// Reusable temporary scratch storage for decoding PNG emojis and rasterizing glyph outlines.
#[derive(Default)]
pub struct GlyphScratch {
    pub png_buf: Vec<u8>,
    pub color_pixels: Vec<u32>,
    pub alpha_pixels: Vec<u8>,
}

impl GlyphScratch {
    pub fn new() -> Self {
        Self {
            png_buf: Vec::new(),
            color_pixels: Vec::new(),
            alpha_pixels: Vec::new(),
        }
    }

    /// Clear scratch buffers and release excessive capacity if overgrown.
    /// Retains bounded capacities (up to 64 KiB alpha, 128 KiB color, 256 KiB PNG) when max_capacity is 0.
    pub fn clear_and_release(&mut self, max_capacity: usize) {
        let max_alpha = if max_capacity == 0 {
            64 * 1024
        } else {
            max_capacity
        };
        let max_color = if max_capacity == 0 {
            128 * 1024 / 4
        } else {
            max_capacity / 4
        };
        let max_png = if max_capacity == 0 {
            256 * 1024
        } else {
            max_capacity * 4
        };

        if self.png_buf.capacity() > max_png {
            self.png_buf = Vec::new();
        } else {
            self.png_buf.clear();
        }

        if self.color_pixels.capacity() > max_color {
            self.color_pixels = Vec::new();
        } else {
            self.color_pixels.clear();
        }

        if self.alpha_pixels.capacity() > max_alpha {
            self.alpha_pixels = Vec::new();
        } else {
            self.alpha_pixels.clear();
        }
    }
}

/// Cache key containing only properties that change the visual outline/bitmap of a glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub codepoint: char,
    pub bold: bool,
    pub italic: bool,
    pub wide: bool,
    pub allow_overflow: bool,
}

impl GlyphKey {
    #[inline(always)]
    pub fn new(codepoint: char, bold: bool, italic: bool, wide: bool) -> Self {
        Self {
            codepoint,
            bold,
            italic,
            wide,
            allow_overflow: !wide && !codepoint.is_ascii(),
        }
    }

    #[inline(always)]
    pub fn with_overflow(
        codepoint: char,
        bold: bool,
        italic: bool,
        wide: bool,
        allow_overflow: bool,
    ) -> Self {
        Self {
            codepoint,
            bold,
            italic,
            wide,
            allow_overflow: allow_overflow && !wide && !codepoint.is_ascii(),
        }
    }

    #[inline(always)]
    pub fn ascii_index(self) -> Option<usize> {
        let cp = self.codepoint as u32;
        if cp < 128 && !self.allow_overflow {
            let style = (self.bold as usize) | ((self.italic as usize) << 1);
            Some((cp as usize) * 4 + style)
        } else {
            None
        }
    }
}

pub struct GlyphCache {
    pub font_set: crate::font::resolved::ResolvedFontSet,
    pub font: FontArc,
    pub font_bold: Option<FontArc>,
    pub font_italic: Option<FontArc>,
    pub font_bold_italic: Option<FontArc>,
    pub fallback_manager: FallbackManager,
    pub cell_width: u32,
    pub cell_height: u32,
    pub baseline_y: f32,
    pub font_size: f32,
    pub font_scale_multiplier: f32,
    pub line_height: f32,
    pub nerd_font_scale: f32,
    pub atlas: GlyphAtlas,
    pub scratch: GlyphScratch,
    /// Direct lookup table for ASCII 0..127 across 4 styles (regular, bold, italic, bold_italic)
    ascii_table: [Option<GlyphRef>; 512],
    /// Generational cache for Unicode and emoji: current active generation
    unicode_table: AHashMap<GlyphKey, GlyphRef>,
    /// Previous generation preserved across eviction cycles to avoid re-rasterizing hot glyphs
    unicode_previous: AHashMap<GlyphKey, GlyphRef>,
    max_unicode_entries: usize,
}

/// Calculated metrics for character cells based on font outline bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontMetrics {
    pub cell_width: u32,
    pub cell_height: u32,
    pub baseline_y: f32,
}

pub const SAMPLE_METRIC_GLYPHS: &str = "AQWMH_gyljpq1234567890@#%&";

/// Accurately compute cell dimensions and baseline offset for any font (monospace or proportional)
/// with a configurable line_height multiplier.
pub fn compute_font_cell_metrics_with_line_height(
    font: &FontArc,
    scale: PxScale,
    line_height: f32,
) -> FontMetrics {
    let scaled_font = font.as_scaled(scale);
    let adv_a = scaled_font.h_advance(font.glyph_id('A'));
    let adv_i = scaled_font.h_advance(font.glyph_id('i'));
    let adv_m = scaled_font.h_advance(font.glyph_id('m'));

    let is_mono = (adv_a - adv_i).abs() < 0.01 && (adv_a - adv_m).abs() < 0.01;

    let ascent = scaled_font.ascent();
    let descent = scaled_font.descent();

    let mut min_y = -ascent;
    let mut max_y = descent.abs();
    let mut max_adv = adv_a;
    for ch in SAMPLE_METRIC_GLYPHS.chars() {
        let gid = font.glyph_id(ch);
        if gid.0 != 0 {
            let adv = scaled_font.h_advance(gid);
            if adv > max_adv {
                max_adv = adv;
            }
            if let Some(outlined) = font.outline_glyph(gid.with_scale(scale)) {
                let b = outlined.px_bounds();
                if b.min.y < min_y {
                    min_y = b.min.y;
                }
                if b.max.y > max_y {
                    max_y = b.max.y;
                }
            }
        }
    }

    let cell_width = if is_mono {
        adv_a.ceil().max(1.0) as u32
    } else {
        max_adv.ceil().max(1.0) as u32
    };

    let typo_height = (ascent - descent).round().max(1.0);
    let needed_height = (-min_y + max_y).round().max(1.0);
    let base_height = needed_height.max(typo_height);

    let effective_lh = if line_height > 0.1 && line_height <= 5.0 {
        line_height
    } else {
        1.0
    };

    let cell_height = (base_height * effective_lh).round().max(1.0) as u32;

    let ascent_ratio = if base_height > 0.0 {
        (-min_y).max(ascent) / base_height
    } else {
        0.75
    };
    let baseline_y = (cell_height as f32 * ascent_ratio)
        .round()
        .clamp(1.0, cell_height as f32);

    FontMetrics {
        cell_width,
        cell_height,
        baseline_y,
    }
}

/// Accurately compute cell dimensions and baseline offset for any font (monospace or proportional).
pub fn compute_font_cell_metrics(font: &FontArc, scale: PxScale) -> FontMetrics {
    compute_font_cell_metrics_with_line_height(font, scale, 1.0)
}

struct CombiningMarkInfo {
    outlined: ab_glyph::OutlinedGlyph,
    is_negative_x: bool,
    width: f32,
    height: f32,
    min_y: f32,
    min_x: f32,
}

impl GlyphCache {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        font: FontArc,
        font_bold: Option<FontArc>,
        font_italic: Option<FontArc>,
        font_bold_italic: Option<FontArc>,
        fallback_manager: FallbackManager,
        cell_width: u32,
        cell_height: u32,
        font_size: f32,
        font_scale_multiplier: f32,
    ) -> Self {
        let font_set = crate::font::resolved::ResolvedFontSet::try_resolve_fast("Monospace")
            .unwrap_or_else(|_| crate::font::resolved::ResolvedFontSet {
                regular: crate::font::resolved::ResolvedFont {
                    font: font.clone(),
                    synthetic_italic: false,
                    synthetic_bold: false,
                },
                bold: crate::font::resolved::ResolvedFont {
                    font: font_bold.clone().unwrap_or_else(|| font.clone()),
                    synthetic_italic: false,
                    synthetic_bold: font_bold.is_none(),
                },
                italic: crate::font::resolved::ResolvedFont {
                    font: font_italic.clone().unwrap_or_else(|| font.clone()),
                    synthetic_italic: font_italic.is_none(),
                    synthetic_bold: false,
                },
                bold_italic: crate::font::resolved::ResolvedFont {
                    font: font_bold_italic
                        .clone()
                        .or_else(|| font_bold.clone())
                        .unwrap_or_else(|| font.clone()),
                    synthetic_italic: font_bold_italic.is_none(),
                    synthetic_bold: font_bold_italic.is_none() && font_bold.is_none(),
                },
            });
        let px_size = (font_size * font_scale_multiplier).round().max(1.0);
        let scale = PxScale::from(px_size);
        let metrics = compute_font_cell_metrics(&font, scale);
        let cw = if cell_width == 0 {
            metrics.cell_width
        } else {
            cell_width
        };
        let ch = if cell_height == 0 {
            metrics.cell_height
        } else {
            cell_height
        };
        let baseline_y = metrics.baseline_y;

        let mut cache = Self {
            font_set,
            font,
            font_bold,
            font_italic,
            font_bold_italic,
            fallback_manager,
            cell_width: cw,
            cell_height: ch,
            baseline_y,
            font_size,
            font_scale_multiplier,
            line_height: 1.0,
            nerd_font_scale: 1.0,
            atlas: GlyphAtlas::new(),
            scratch: GlyphScratch::new(),
            ascii_table: [None; 512],
            unicode_table: AHashMap::new(),
            unicode_previous: AHashMap::new(),
            max_unicode_entries: 1024,
        };

        cache.preload_common_glyphs();
        cache
    }

    pub fn try_from_font_family(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
    ) -> Result<Self, crate::font::resolved::FontError> {
        Self::try_from_font_family_with_line_height(
            font_family,
            font_size,
            font_scale_multiplier,
            1.0,
        )
    }

    pub fn try_from_font_family_with_line_height(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
    ) -> Result<Self, crate::font::resolved::FontError> {
        // Resolve primary font set (hits fast-path font cache in < 1ms without loading system fontdb)
        let font_set = crate::font::resolved::ResolvedFontSet::try_resolve_fast(font_family)?;
        let px_size = (font_size * font_scale_multiplier).round().max(1.0);
        let scale = PxScale::from(px_size);
        let effective_lh = if line_height > 0.1 && line_height <= 5.0 {
            line_height
        } else {
            1.0
        };
        let metrics =
            compute_font_cell_metrics_with_line_height(&font_set.regular.font, scale, effective_lh);
        Ok(Self::from_resolved_parts(
            font_set,
            font_size,
            font_scale_multiplier,
            effective_lh,
            metrics,
            true,
        ))
    }

    pub fn from_resolved_parts(
        font_set: crate::font::resolved::ResolvedFontSet,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
        metrics: FontMetrics,
        preload_ascii: bool,
    ) -> Self {
        let font = font_set.regular.font.clone();
        let font_bold = if !font_set.bold.synthetic_bold {
            Some(font_set.bold.font.clone())
        } else {
            None
        };
        let font_italic = if !font_set.italic.synthetic_italic {
            Some(font_set.italic.font.clone())
        } else {
            None
        };
        let font_bold_italic =
            if !font_set.bold_italic.synthetic_italic && !font_set.bold_italic.synthetic_bold {
                Some(font_set.bold_italic.font.clone())
            } else {
                None
            };

        let effective_lh = if line_height > 0.1 && line_height <= 5.0 {
            line_height
        } else {
            1.0
        };

        let mut cache = Self {
            font_set,
            font,
            font_bold,
            font_italic,
            font_bold_italic,
            fallback_manager: FallbackManager::new(),
            cell_width: metrics.cell_width,
            cell_height: metrics.cell_height,
            baseline_y: metrics.baseline_y,
            font_size,
            font_scale_multiplier,
            line_height: effective_lh,
            nerd_font_scale: 1.0,
            atlas: if preload_ascii {
                GlyphAtlas::new()
            } else {
                GlyphAtlas::with_capacity(8 * 1024, 0)
            },
            scratch: GlyphScratch::new(),
            ascii_table: [None; 512],
            unicode_table: AHashMap::new(),
            unicode_previous: AHashMap::new(),
            max_unicode_entries: 1024,
        };
        if preload_ascii {
            cache.preload_common_glyphs();
        }
        cache
    }

    pub fn from_font_family(font_family: &str, font_size: f32, font_scale_multiplier: f32) -> Self {
        Self::try_from_font_family(font_family, font_size, font_scale_multiplier)
            .expect("Failed to create GlyphCache from font family")
    }

    pub fn from_font_family_with_line_height(
        font_family: &str,
        font_size: f32,
        font_scale_multiplier: f32,
        line_height: f32,
    ) -> Self {
        Self::try_from_font_family_with_line_height(
            font_family,
            font_size,
            font_scale_multiplier,
            line_height,
        )
        .expect("Failed to create GlyphCache from font family")
    }

    /// Create a full-featured GlyphCache for a split pane with independent font size.
    /// Reuses already loaded FontArc handles.
    pub fn create_pane_cache(&self, pane_font_size: f32) -> Self {
        let px_size = (pane_font_size * self.font_scale_multiplier)
            .round()
            .max(1.0);
        let scale = PxScale::from(px_size);
        let metrics =
            compute_font_cell_metrics_with_line_height(&self.font, scale, self.line_height);
        let cell_width = metrics.cell_width;
        let cell_height = metrics.cell_height;
        let baseline_y = metrics.baseline_y;

        let mut cache = Self {
            font_set: self.font_set.clone(),
            font: self.font.clone(),
            font_bold: self.font_bold.clone(),
            font_italic: self.font_italic.clone(),
            font_bold_italic: self.font_bold_italic.clone(),
            fallback_manager: FallbackManager::new(),
            cell_width,
            cell_height,
            baseline_y,
            font_size: pane_font_size,
            font_scale_multiplier: self.font_scale_multiplier,
            line_height: self.line_height,
            nerd_font_scale: self.nerd_font_scale,
            atlas: GlyphAtlas::new(),
            scratch: GlyphScratch::new(),
            ascii_table: [None; 512],
            unicode_table: AHashMap::new(),
            unicode_previous: AHashMap::new(),
            max_unicode_entries: 1024,
        };
        cache.preload_common_glyphs();
        cache
    }

    /// Create an optimized, lightweight GlyphCache for tab bar text.
    /// Reuses already loaded FontArc handles and allocates zero atlas memory until first draw.
    pub fn create_tab_cache(&self, tab_font_size: f32) -> Self {
        Self::create_tab_cache_with_preload(self, tab_font_size, false)
    }

    pub fn create_tab_cache_with_preload(&self, tab_font_size: f32, preload: bool) -> Self {
        let px_size = (tab_font_size * self.font_scale_multiplier)
            .round()
            .max(1.0);
        let scale = PxScale::from(px_size);
        let metrics = compute_font_cell_metrics_with_line_height(&self.font, scale, 1.0);
        let cell_width = metrics.cell_width;
        let cell_height = metrics.cell_height;
        let baseline_y = metrics.baseline_y;

        let mut cache = Self {
            font_set: self.font_set.clone(),
            font: self.font.clone(),
            font_bold: None,
            font_italic: None,
            font_bold_italic: None,
            fallback_manager: FallbackManager::new(),
            cell_width,
            cell_height,
            baseline_y,
            font_size: tab_font_size,
            font_scale_multiplier: self.font_scale_multiplier,
            line_height: 1.0,
            nerd_font_scale: self.nerd_font_scale,
            atlas: GlyphAtlas::with_capacity(if preload { 8 * 1024 } else { 0 }, 0),
            scratch: GlyphScratch::new(),
            ascii_table: [None; 512],
            unicode_table: AHashMap::new(),
            unicode_previous: AHashMap::new(),
            max_unicode_entries: 32,
        };
        if preload {
            cache.preload_tab_glyphs();
        }
        cache
    }

    /// Preload printable ASCII characters and common tab symbols in regular style only.
    pub fn preload_tab_glyphs(&mut self) {
        for c in 32u8..=126u8 {
            let ch = c as char;
            self.get_or_rasterize(GlyphKey::new(ch, false, false, false));
        }
        self.get_or_rasterize(GlyphKey::new('…', false, false, false));
        self.get_or_rasterize(GlyphKey::new('×', false, false, false));
        self.get_or_rasterize(GlyphKey::new('+', false, false, false));
    }

    pub fn update_font_size(&mut self, font_size: f32) {
        self.font_size = font_size;
        let px_size = (font_size * self.font_scale_multiplier).round().max(1.0);
        let scale = PxScale::from(px_size);
        let metrics =
            compute_font_cell_metrics_with_line_height(&self.font, scale, self.line_height);
        self.cell_width = metrics.cell_width;
        self.cell_height = metrics.cell_height;
        self.baseline_y = metrics.baseline_y;

        self.clear();
    }

    pub fn set_line_height(&mut self, line_height: f32) {
        let effective_lh = if line_height > 0.1 && line_height <= 5.0 {
            line_height
        } else {
            1.0
        };
        if (self.line_height - effective_lh).abs() < 0.001 {
            return;
        }
        self.line_height = effective_lh;
        let px_size = (self.font_size * self.font_scale_multiplier)
            .round()
            .max(1.0);
        let scale = PxScale::from(px_size);
        let metrics =
            compute_font_cell_metrics_with_line_height(&self.font, scale, self.line_height);
        self.cell_width = metrics.cell_width;
        self.cell_height = metrics.cell_height;
        self.baseline_y = metrics.baseline_y;

        self.clear();
    }

    pub fn set_nerd_font_scale(&mut self, scale: f32) {
        let effective = if scale >= 0.1 && scale <= 3.0 {
            scale
        } else {
            1.0
        };
        if (self.nerd_font_scale - effective).abs() < 0.001 {
            return;
        }
        self.nerd_font_scale = effective;
        self.clear();
    }

    pub fn preload_common_glyphs(&mut self) {
        // Preload printable ASCII characters for regular style (32..=126).
        // Only preload for normal font sizes; for large/zoomed fonts, rasterize on demand
        // to avoid allocating large atlas buffers and freezing the UI.
        if self.cell_height > 80 || self.font_size > 48.0 {
            return;
        }
        for c in 32u8..=126u8 {
            let ch = c as char;
            self.get_or_rasterize(GlyphKey::new(ch, false, false, false));
        }
    }

    /// Clear cached glyphs and atlas (retains memory capacity for immediate reuse).
    pub fn clear(&mut self) {
        self.atlas.clear();
        self.ascii_table = [None; 512];
        self.unicode_table.clear();
        self.unicode_previous.clear();
    }

    /// Full memory cleanup: releases oversized atlas buffers, unloads fallback fonts, shrinks tables, and clears scratch memory.
    pub fn release_memory(&mut self) {
        self.atlas.clear_and_release();
        self.ascii_table = [None; 512];
        self.unicode_table.clear();
        self.unicode_table.shrink_to_fit();
        self.unicode_previous.clear();
        self.unicode_previous.shrink_to_fit();
        self.fallback_manager.unload_all();
        self.scratch.clear_and_release(0);
        self.preload_common_glyphs();
    }

    /// Full memory cleanup for tab bar cache: unloads fallback fonts, shrinks tables, and preloads tab symbols.
    pub fn release_tab_memory(&mut self) {
        self.atlas.clear_and_release();
        self.ascii_table = [None; 512];
        self.unicode_table.clear();
        self.unicode_table.shrink_to_fit();
        self.unicode_previous.clear();
        self.unicode_previous.shrink_to_fit();
        self.fallback_manager.unload_all();
        self.scratch.clear_and_release(0);
        self.preload_tab_glyphs();
    }

    #[inline(always)]
    pub fn get(&self, key: GlyphKey) -> Option<GlyphRef> {
        if let Some(idx) = key.ascii_index() {
            self.ascii_table[idx]
        } else {
            self.unicode_table
                .get(&key)
                .or_else(|| self.unicode_previous.get(&key))
                .copied()
        }
    }

    /// Get cached glyph or rasterize and store into atlas.
    pub fn get_or_rasterize(&mut self, key: GlyphKey) -> Option<GlyphRef> {
        if let Some(idx) = key.ascii_index() {
            if let Some(g_ref) = self.ascii_table[idx] {
                return Some(g_ref);
            }
        } else if let Some(&g_ref) = self.unicode_table.get(&key) {
            return Some(g_ref);
        } else if let Some(&g_ref) = self.unicode_previous.get(&key) {
            // Promote hit from previous generation to current active generation
            self.unicode_table.insert(key, g_ref);
            return Some(g_ref);
        }

        let g_ref = self.rasterize_glyph(key)?;

        if self.atlas.is_full() {
            self.unicode_table.clear();
            self.unicode_previous.clear();
            self.atlas.clear();
            self.ascii_table = [None; 512];
            // Re-rasterize into cleared atlas
            let fresh_ref = self.rasterize_glyph(key)?;
            if self.atlas.is_full() {
                // Single glyph exceeded MAX_ATLAS_BYTES; clear so subsequent lookups do not thrash.
                self.atlas.clear();
                return None;
            }
            if let Some(idx) = key.ascii_index() {
                self.ascii_table[idx] = Some(fresh_ref);
            } else {
                self.unicode_table.insert(key, fresh_ref);
            }
            return Some(fresh_ref);
        }

        if let Some(idx) = key.ascii_index() {
            self.ascii_table[idx] = Some(g_ref);
        } else {
            if self.unicode_table.len() >= self.max_unicode_entries {
                // Generational eviction: drop previous generation, current generation becomes previous
                self.unicode_previous = std::mem::take(&mut self.unicode_table);
            }
            self.unicode_table.insert(key, g_ref);
        }

        Some(g_ref)
    }

    fn rasterize_glyph(&mut self, key: GlyphKey) -> Option<GlyphRef> {
        let base_target_width = if key.wide {
            self.cell_width * 2
        } else {
            self.cell_width
        };

        // Check if key.codepoint is a combining character sequence from CombiningRegistry
        let combining_seq: Option<String> =
            if ('\u{100000}'..='\u{10ffff}').contains(&key.codepoint) {
                let reg_idx = (key.codepoint as u32 - 0x100000) as usize;
                crate::screen::grid::get_combining_registry()
                    .lock()
                    .ok()
                    .and_then(|reg| reg.get_sequence(reg_idx).map(|s| s.to_string()))
            } else {
                None
            };

        let base_codepoint = if let Some(ref seq) = combining_seq {
            seq.chars().next().unwrap_or(key.codepoint)
        } else {
            key.codepoint
        };

        let style_glyph_id = self
            .font_set
            .get(key.bold, key.italic)
            .font
            .glyph_id(base_codepoint);

        // Try extracting embedded color PNG glyph if any (e.g., color emojis), capturing any
        // fallback font index resolved along the way so we never search twice.
        let (color_extract, resolved_fallback_idx) =
            self.extract_color_png(base_codepoint, style_glyph_id.0 != 0);

        let is_pw_sep = is_powerline(base_codepoint);
        let is_nerd_or_pua = is_nerd_font_or_pua(base_codepoint);
        let is_box = crate::font::loader::is_box_drawing_or_pipe(base_codepoint);
        let is_braille = is_braille(base_codepoint);
        let is_overflow_sym = !key.wide
            && key.allow_overflow
            && crate::font::loader::is_overflow_symbol(base_codepoint);
        let is_std_text = !is_nerd_or_pua
            && !key.wide
            && !is_pw_sep
            && !is_box
            && !is_braille
            && !is_overflow_sym;

        let mut glyph_w = 0.0f32;
        let mut glyph_h = 0.0f32;
        let mut bounds_min_x = 0.0f32;
        let mut bounds_min_y = 0.0f32;
        let mut font_adv = 0.0f32;
        let mut has_outline = false;
        let mut the_outlined: Option<ab_glyph::OutlinedGlyph> = None;

        let resolved_font = self.font_set.get(key.bold, key.italic);
        let mut char_font = &resolved_font.font;
        let mut is_synthetic_italic = resolved_font.synthetic_italic;
        let mut is_synthetic_bold = resolved_font.synthetic_bold;

        let font_scale = (self.font_size * self.font_scale_multiplier)
            .round()
            .max(1.0);

        if color_extract.is_none() {
            let mut char_glyph_id = style_glyph_id;
            if char_glyph_id.0 == 0
                && let Some(idx) = resolved_fallback_idx
                    .or_else(|| self.fallback_manager.find_fallback_for_char(base_codepoint))
            {
                let fallback = &self.fallback_manager.fallbacks[idx];
                let id = fallback.font.glyph_id(base_codepoint);
                if id.0 != 0 {
                    char_font = &fallback.font;
                    char_glyph_id = id;
                    if key.italic {
                        is_synthetic_italic = true;
                    }
                    if key.bold {
                        is_synthetic_bold = true;
                    }
                }
            }

            if char_glyph_id.0 != 0 {
                let scale: PxScale;
                let should_shear = is_synthetic_italic
                    && !is_nerd_or_pua
                    && !key.wide
                    && !is_pw_sep
                    && !is_box
                    && !is_braille;
                let mut reused_probe: Option<ab_glyph::OutlinedGlyph> = None;

                if is_pw_sep {
                    let probe_scale = PxScale::from(font_scale);
                    let probe_glyph = char_glyph_id.with_scale(probe_scale);
                    if let Some(outlined) = char_font.outline_glyph(probe_glyph) {
                        let bounds = outlined.px_bounds();
                        let pw = bounds.width();
                        let ph = bounds.height();
                        if pw > 0.0 && ph > 0.0 {
                            let sw = base_target_width as f32 / pw;
                            let sh = self.cell_height as f32 / ph;
                            scale = PxScale::from(font_scale * sw.min(sh));
                        } else {
                            scale = probe_scale;
                            reused_probe = Some(outlined);
                        }
                    } else {
                        scale = probe_scale;
                    }
                } else if is_nerd_or_pua || key.wide {
                    let probe_scale = PxScale::from(font_scale);
                    let probe_glyph = char_glyph_id.with_scale(probe_scale);
                    if let Some(outlined) = char_font.outline_glyph(probe_glyph) {
                        let bounds = outlined.px_bounds();
                        let ph = bounds.height();
                        let pw = bounds.width();
                        if ph > 0.0 && pw > 0.0 {
                            let max_w = if key.wide {
                                base_target_width as f32 * 0.95
                            } else if key.allow_overflow {
                                base_target_width as f32 * 2.0
                            } else {
                                (base_target_width as f32 * 0.92).max(1.0)
                            };
                            let target_h = if key.wide {
                                (self.cell_height as f32 * 0.90 * self.nerd_font_scale)
                                    .min(self.cell_height as f32)
                                    .max(1.0)
                            } else {
                                let base_target_h =
                                    (font_scale * 0.90).min(self.cell_height as f32 * 0.85);
                                (base_target_h * self.nerd_font_scale)
                                    .min(self.cell_height as f32)
                                    .round()
                                    .max(1.0)
                            };
                            let sh = target_h / ph;
                            let sw = max_w / pw;
                            let fit = sh.min(sw).clamp(0.05, 3.0);
                            scale = PxScale::from(font_scale * fit);
                        } else {
                            scale = probe_scale;
                            reused_probe = Some(outlined);
                        }
                    } else {
                        scale = probe_scale;
                    }
                } else if is_box || is_braille {
                    scale = PxScale::from(font_scale);
                } else {
                    let probe_scale = PxScale::from(font_scale);
                    let probe_glyph = char_glyph_id.with_scale(probe_scale);
                    if let Some(outlined) = char_font.outline_glyph(probe_glyph) {
                        let bounds = outlined.px_bounds();
                        let gw = bounds.width();
                        let gh = bounds.height();
                        // Allow standard text glyphs (italic/bold-italic overhang) and overflowing
                        // symbol outlines up to 2 cells without shrinking or clipping; constrain
                        // non-overflow symbols cleanly to 1 cell width.
                        let max_w = if is_overflow_sym || is_std_text {
                            base_target_width as f32 * 2.0
                        } else {
                            base_target_width as f32
                        };
                        let sw = if gw > max_w && gw > 0.0 {
                            max_w / gw
                        } else {
                            1.0
                        };
                        let sh = if gh > self.cell_height as f32 && gh > 0.0 {
                            self.cell_height as f32 / gh
                        } else {
                            1.0
                        };
                        let fit = sw.min(sh);
                        if fit < 1.0 {
                            scale = PxScale::from(font_scale * fit);
                        } else {
                            scale = probe_scale;
                            if !should_shear {
                                reused_probe = Some(outlined);
                            }
                        }
                    } else {
                        scale = probe_scale;
                    }
                }

                let scaled_font = char_font.as_scaled(scale);
                font_adv = scaled_font.h_advance(char_glyph_id);

                let outlined_opt = reused_probe.or_else(|| {
                    crate::font::resolved::get_or_create_outlined_glyph(
                        char_font,
                        char_glyph_id,
                        scale,
                        should_shear,
                    )
                });

                if let Some(outlined) = outlined_opt {
                    let bounds = outlined.px_bounds();
                    glyph_w = bounds.width();
                    glyph_h = bounds.height();
                    bounds_min_x = bounds.min.x;
                    bounds_min_y = bounds.min.y;
                    has_outline = true;
                    the_outlined = Some(outlined);
                }
            }
        }

        let mut combining_marks: smallvec::SmallVec<[CombiningMarkInfo; 4]> =
            smallvec::SmallVec::new();
        if let Some(ref seq) = combining_seq {
            let comb_scale = PxScale::from(font_scale);
            let should_shear = is_synthetic_italic && !is_nerd_or_pua && !is_pw_sep && !is_box && !is_braille;
            for comb_ch in seq
                .chars()
                .skip(1)
                .take(crate::screen::grid::MAX_COMBINING_MARKS_PER_CELL)
            {
                let mut comb_font = &resolved_font.font;
                let mut comb_glyph_id = comb_font.glyph_id(comb_ch);
                if comb_glyph_id.0 == 0
                    && let Some(idx) = self.fallback_manager.find_fallback_for_char(comb_ch)
                {
                    comb_font = &self.fallback_manager.fallbacks[idx].font;
                    comb_glyph_id = comb_font.glyph_id(comb_ch);
                }
                if comb_glyph_id.0 != 0
                    && let Some(comb_outlined) = crate::font::resolved::get_or_create_outlined_glyph(
                        comb_font,
                        comb_glyph_id,
                        comb_scale,
                        should_shear,
                    )
                {
                    let b = comb_outlined.px_bounds();
                    combining_marks.push(CombiningMarkInfo {
                        is_negative_x: b.min.x < 0.0,
                        width: b.width(),
                        height: b.height(),
                        min_y: b.min.y,
                        min_x: b.min.x,
                        outlined: comb_outlined,
                    });
                }
            }
        }

        if !combining_marks.is_empty() {
            has_outline = true;
        }

        let bold_extra_px: u32 = if is_synthetic_bold
            && !is_nerd_or_pua
            && !key.wide
            && !is_pw_sep
            && !is_box
            && !is_braille
        {
            (font_scale / 14.0).round().clamp(1.0, 2.0) as u32
        } else {
            0
        };

        let italic_bleed: u32 = if is_synthetic_italic && !is_nerd_or_pua && !key.wide && !is_pw_sep && !is_box && !is_braille {
            ((self.baseline_y * crate::font::resolved::SYNTHETIC_ITALIC_SHEAR)
                .ceil()
                .clamp(0.0, 4096.0) as u32)
                .saturating_add(2)
        } else {
            0
        };

        let (x_offset, y_offset, pad_x, left_bleed) = if the_outlined.is_none() {
            (0.0, 0.0, 0.0, 0u8)
        } else if (is_nerd_or_pua || key.wide) && !is_pw_sep {
            let target_box_w = if key.wide || !key.allow_overflow {
                base_target_width as f32
            } else {
                glyph_w.ceil().max(base_target_width as f32)
            };
            let xo = ((target_box_w - glyph_w) / 2.0)
                .clamp(0.0, (target_box_w - glyph_w).max(0.0))
                .floor();
            let yo = ((self.cell_height as f32 - glyph_h) / 2.0)
                .clamp(0.0, (self.cell_height as f32 - glyph_h).max(0.0))
                .floor();
            (xo, yo, 0.0, 0u8)
        } else if is_pw_sep {
            let xo = ((base_target_width as f32 - glyph_w) / 2.0)
                .clamp(0.0, (base_target_width as f32 - glyph_w).max(0.0));
            let yo = ((self.cell_height as f32 - glyph_h) / 2.0)
                .clamp(0.0, (self.cell_height as f32 - glyph_h).max(0.0));
            (xo, yo, 0.0, 0u8)
        } else if is_box {
            (bounds_min_x, self.baseline_y + bounds_min_y, 0.0, 0u8)
        } else if is_braille {
            let px = ((base_target_width as f32 - font_adv) / 2.0).max(0.0);
            let xo = (px + bounds_min_x).max(0.0);
            let yo = (self.baseline_y + bounds_min_y).max(0.0);
            (xo, yo, px, 0u8)
        } else if is_overflow_sym && glyph_w > base_target_width as f32 {
            let target_box_w = glyph_w.ceil().max(base_target_width as f32);
            let xo = ((target_box_w - glyph_w) / 2.0)
                .clamp(0.0, (target_box_w - glyph_w).max(0.0))
                .floor();
            let yo = (self.baseline_y + bounds_min_y)
                .clamp(0.0, (self.cell_height as f32 - glyph_h).max(0.0));
            (xo, yo, 0.0, 0u8)
        } else if is_std_text {
            let px = ((base_target_width as f32 - font_adv) / 2.0).max(0.0);
            let raw_draw_x = (px + bounds_min_x).round() as i32;
            let lb = if raw_draw_x < 0 {
                (-raw_draw_x)
                    .min(base_target_width as i32)
                    .min(u8::MAX as i32) as u8
            } else {
                0
            };
            let xo = (raw_draw_x + lb as i32).max(0) as f32;
            let max_yo = (self.cell_height as f32 - glyph_h).max(0.0).floor();
            let yo = (self.baseline_y + bounds_min_y).round().clamp(0.0, max_yo);
            (xo, yo, px + lb as f32, lb)
        } else {
            let px = ((base_target_width as f32 - font_adv) / 2.0).max(0.0);
            let avail_w = (base_target_width + italic_bleed) as f32;
            let max_xo = (avail_w - glyph_w).max(0.0);
            let xo = (px + bounds_min_x).clamp(0.0, max_xo);
            let yo = (self.baseline_y + bounds_min_y)
                .clamp(0.0, (self.cell_height as f32 - glyph_h).max(0.0));
            (xo, yo, px, 0u8)
        };

        let eff_adv = if font_adv > 0.0 {
            font_adv
        } else {
            base_target_width as f32
        };

        let mut max_needed_w = if the_outlined.is_some() {
            x_offset + glyph_w.ceil().max(0.0) + bold_extra_px as f32
        } else {
            base_target_width as f32 + left_bleed as f32
        };

        for cm in &combining_marks {
            let cx = if cm.is_negative_x {
                (pad_x + eff_adv + cm.min_x).max(0.0)
            } else {
                (pad_x + (eff_adv - cm.width) / 2.0).max(0.0)
            };
            max_needed_w = max_needed_w.max(cx + cm.width);
        }

        let can_expand_2cells = !key.wide
            && key.allow_overflow
            && (is_nerd_or_pua || is_overflow_sym)
            && !is_pw_sep
            && glyph_w > base_target_width as f32;

        let width_mult = if key.wide || can_expand_2cells {
            2
        } else {
            1
        };

        let min_w = base_target_width.saturating_add(left_bleed as u32);
        let needed_w = if has_outline {
            (max_needed_w.ceil() as u32).max(min_w)
        } else {
            min_w
        };
        let target_width = if key.wide {
            base_target_width
        } else if width_mult == 2 {
            (needed_w + italic_bleed).min(base_target_width * 2)
        } else if is_std_text {
            needed_w.min(base_target_width * 2 + italic_bleed)
        } else {
            base_target_width + italic_bleed + bold_extra_px
        };

        if let Some((w, h)) = color_extract {
            Some(self.blit_color_glyph(w, h, target_width, width_mult))
        } else {
            Some(self.blit_alpha_glyph(
                the_outlined,
                &combining_marks,
                target_width,
                x_offset,
                y_offset,
                pad_x,
                eff_adv,
                width_mult,
                left_bleed,
                is_std_text,
                bold_extra_px,
            ))
        }
    }

    fn blit_color_glyph(&mut self, w: u32, h: u32, target_width: u32, width_mult: u8) -> GlyphRef {
        let tw = target_width;
        let th = self.cell_height;
        let Some(needed_u32) = (tw as usize).checked_mul(th as usize) else {
            return GlyphRef {
                offset: 0,
                width: 0,
                height: 0,
                is_color: true,
                width_mult,
                left_bleed: 0,
                allow_overhang: false,
            };
        };
        if w == 0
            || h == 0
            || tw == 0
            || th == 0
            || tw > u16::MAX as u32
            || th > u16::MAX as u32
            || needed_u32 > crate::renderer::atlas::MAX_ATLAS_BYTES / 4
        {
            return GlyphRef {
                offset: 0,
                width: 0,
                height: 0,
                is_color: true,
                width_mult,
                left_bleed: 0,
                allow_overhang: false,
            };
        }
        self.scratch.color_pixels.clear();
        self.scratch.color_pixels.resize(needed_u32, 0);

        let scale_x = tw as f32 / w as f32;
        let scale_y = th as f32 / h as f32;
        let scale = scale_x.min(scale_y);

        let new_w = (w as f32 * scale).round() as u32;
        let new_h = (h as f32 * scale).round() as u32;
        let x_offset = (tw as i32 - new_w as i32) / 2;
        let y_offset = (th as i32 - new_h as i32) / 2;

        let inv_scale = 1.0 / scale;
        let mut x_map = [0u32; 128];
        let mut y_map = [0u32; 128];
        let use_heap = tw > 128 || th > 128;
        let heap_x_map: Vec<u32>;
        let heap_y_map: Vec<u32>;

        let (x_lut, y_lut): (&[u32], &[u32]) = if !use_heap {
            for dx in 0..tw {
                let rx = dx as i32 - x_offset;
                x_map[dx as usize] = if rx >= 0 && rx < new_w as i32 {
                    ((rx as f32 * inv_scale) as u32).min(w - 1)
                } else {
                    u32::MAX
                };
            }
            for dy in 0..th {
                let ry = dy as i32 - y_offset;
                y_map[dy as usize] = if ry >= 0 && ry < new_h as i32 {
                    ((ry as f32 * inv_scale) as u32).min(h - 1)
                } else {
                    u32::MAX
                };
            }
            (&x_map[..tw as usize], &y_map[..th as usize])
        } else {
            heap_x_map = (0..tw)
                .map(|dx| {
                    let rx = dx as i32 - x_offset;
                    if rx >= 0 && rx < new_w as i32 {
                        ((rx as f32 * inv_scale) as u32).min(w - 1)
                    } else {
                        u32::MAX
                    }
                })
                .collect();
            heap_y_map = (0..th)
                .map(|dy| {
                    let ry = dy as i32 - y_offset;
                    if ry >= 0 && ry < new_h as i32 {
                        ((ry as f32 * inv_scale) as u32).min(h - 1)
                    } else {
                        u32::MAX
                    }
                })
                .collect();
            (&heap_x_map[..], &heap_y_map[..])
        };

        let rgba = &self.scratch.png_buf;
        for dy in 0..th {
            let sy = y_lut[dy as usize];
            if sy == u32::MAX {
                continue;
            }
            let sy_w = sy * w;
            let dst_row = (dy * tw) as usize;
            for dx in 0..tw {
                let sx = x_lut[dx as usize];
                if sx == u32::MAX {
                    continue;
                }
                let src_idx = (sy_w + sx) as usize * 4;
                let dst_idx = dst_row + dx as usize;

                if src_idx + 3 < rgba.len() {
                    let r = rgba[src_idx] as u32;
                    let g = rgba[src_idx + 1] as u32;
                    let b = rgba[src_idx + 2] as u32;
                    let a = rgba[src_idx + 3] as u32;

                    if a > 0 {
                        self.scratch.color_pixels[dst_idx] = (a << 24) | (r << 16) | (g << 8) | b;
                    }
                }
            }
        }

        self.atlas.insert_color(
            target_width as u16,
            self.cell_height as u16,
            width_mult,
            &self.scratch.color_pixels,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_alpha_glyph(
        &mut self,
        outlined: Option<ab_glyph::OutlinedGlyph>,
        combining_marks: &[CombiningMarkInfo],
        target_width: u32,
        x_offset: f32,
        y_offset: f32,
        pad_x: f32,
        eff_adv: f32,
        width_mult: u8,
        left_bleed: u8,
        allow_overhang: bool,
        bold_extra_px: u32,
    ) -> GlyphRef {
        let Some(needed_alpha) = (target_width as usize).checked_mul(self.cell_height as usize)
        else {
            return GlyphRef {
                offset: 0,
                width: 0,
                height: 0,
                is_color: false,
                width_mult,
                left_bleed: 0,
                allow_overhang: false,
            };
        };
        if target_width == 0
            || self.cell_height == 0
            || target_width > u16::MAX as u32
            || self.cell_height > u16::MAX as u32
            || needed_alpha > crate::renderer::atlas::MAX_ATLAS_BYTES
        {
            return GlyphRef {
                offset: 0,
                width: 0,
                height: 0,
                is_color: false,
                width_mult,
                left_bleed: 0,
                allow_overhang: false,
            };
        }
        self.scratch.alpha_pixels.clear();
        self.scratch.alpha_pixels.resize(needed_alpha, 0);

        let cell_h = self.cell_height as i32;
        let tw = target_width as i32;

        let (base_top, base_bottom) = if let Some(ref ol) = outlined {
            let bh = ol.px_bounds().height();
            (y_offset, y_offset + bh)
        } else {
            (self.baseline_y * 0.5, self.baseline_y)
        };

        if let Some(outlined) = outlined {
            let alpha_slice = &mut self.scratch.alpha_pixels;
            let stride = target_width as usize;
            if bold_extra_px == 0 {
                outlined.draw(|gx, gy, alpha| {
                    let px = (x_offset + gx as f32).round() as i32;
                    let py = (y_offset + gy as f32).round() as i32;
                    if px >= 0 && px < tw && py >= 0 && py < cell_h {
                        let a_u8 = (alpha * 255.0).round() as u8;
                        let idx = py as usize * stride + px as usize;
                        if a_u8 > alpha_slice[idx] {
                            alpha_slice[idx] = a_u8;
                        }
                    }
                });
            } else {
                let bold_px = bold_extra_px as i32;
                outlined.draw(|gx, gy, alpha| {
                    let base_px = (x_offset + gx as f32).round() as i32;
                    let py = (y_offset + gy as f32).round() as i32;
                    if py >= 0 && py < cell_h {
                        let a_u8 = (alpha * 255.0).round() as u8;
                        let row_off = py as usize * stride;
                        for dx in 0..=bold_px {
                            let px = base_px + dx;
                            if px >= 0 && px < tw {
                                let idx = row_off + px as usize;
                                if a_u8 > alpha_slice[idx] {
                                    alpha_slice[idx] = a_u8;
                                }
                            }
                        }
                    }
                });
            }
        }

        let mut ceiling_y = base_top;
        let mut floor_y = base_bottom.max(self.baseline_y);
        let mut overlay_count = 0usize;

        for cm in combining_marks {
            let cx = if cm.is_negative_x {
                (pad_x + eff_adv + cm.min_x).max(0.0)
            } else {
                (pad_x + (eff_adv - cm.width) / 2.0).max(0.0)
            };
            let cx = cx.clamp(0.0, (tw as f32 - cm.width).max(0.0));

            let is_above = (cm.min_y + cm.height) <= 1.0 && cm.min_y < -2.0;
            let is_below = cm.min_y >= -1.5 || (cm.min_y + cm.height) > 2.0;

            let cy: f32;
            if is_above {
                if ceiling_y <= 0.0 {
                    continue;
                }
                let natural_y = self.baseline_y + cm.min_y;
                let desired_y = natural_y.min(ceiling_y - cm.height);
                cy = desired_y.max(0.0);
                ceiling_y = cy;
            } else if is_below {
                if floor_y >= cell_h as f32 {
                    continue;
                }
                let natural_y = self.baseline_y + cm.min_y;
                let desired_y = natural_y.max(floor_y);
                let max_y = (cell_h as f32 - cm.height).max(0.0);
                if desired_y > max_y && floor_y > base_bottom {
                    continue;
                }
                cy = desired_y.min(max_y);
                floor_y = (cy + cm.height).min(cell_h as f32);
            } else {
                if overlay_count >= 2 {
                    continue;
                }
                overlay_count += 1;
                cy = (self.baseline_y + cm.min_y)
                    .clamp(0.0, (cell_h as f32 - cm.height).max(0.0));
            }

            let alpha_slice = &mut self.scratch.alpha_pixels;
            cm.outlined.draw(|gx, gy, alpha| {
                let px = (cx + gx as f32).round() as i32;
                let py = (cy + gy as f32).round() as i32;

                if px >= 0 && px < tw && py >= 0 && py < cell_h {
                    let idx = py as usize * target_width as usize + px as usize;
                    let a_u8 = (alpha * 255.0).round() as u8;
                    if a_u8 > alpha_slice[idx] {
                        alpha_slice[idx] = a_u8;
                    }
                }
            });
        }

        self.atlas.insert_alpha_with_meta(
            target_width as u16,
            self.cell_height as u16,
            width_mult,
            left_bleed,
            allow_overhang,
            &self.scratch.alpha_pixels,
        )
    }

    fn extract_color_png(&mut self, c: char, style_has_glyph: bool) -> (Option<(u32, u32)>, Option<usize>) {
        let is_emoji_char = crate::font::loader::is_emoji(c);
        if (is_emoji_char || !style_has_glyph)
            && let Some(idx) = self.fallback_manager.find_fallback_for_char(c)
        {
            let fallback = &mut self.fallback_manager.fallbacks[idx];
            if !fallback.has_color_png {
                return (None, Some(idx));
            }
            let id = fallback.font.glyph_id(c);
            let ppem = self.cell_height as u16;
            if id.0 != 0
                && fallback.has_color_png_glyph(id.0, ppem)
                && let Ok(face) =
                    owned_ttf_parser::Face::parse(fallback.storage.as_bytes(), fallback.face_index)
            {
                let ttf_glyph_id = owned_ttf_parser::GlyphId(id.0);
                if let Some(img) = face.glyph_raster_image(ttf_glyph_id, ppem)
                    && img.format == owned_ttf_parser::RasterImageFormat::PNG
                {
                    return (
                        decode_color_png_into_buf(img.data, &mut self.scratch.png_buf),
                        Some(idx),
                    );
                }
            }
            return (None, Some(idx));
        }
        (None, None)
    }
}

const MAX_EMOJI_PNG_DIM: u32 = 2048;
const MAX_EMOJI_PNG_BYTES: usize = 16 * 1024 * 1024;

/// Decodes an embedded color emoji PNG into `buf` as tightly packed 8-bit RGBA.
fn decode_color_png_into_buf(png_data: &[u8], buf: &mut Vec<u8>) -> Option<(u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;

    let (width, height) = {
        let info = reader.info();
        (info.width, info.height)
    };
    if width == 0 || height == 0 || width > MAX_EMOJI_PNG_DIM || height > MAX_EMOJI_PNG_DIM {
        return None;
    }

    let num_pixels = (width as usize).checked_mul(height as usize)?;
    let rgba_size = num_pixels.checked_mul(4)?;
    if rgba_size > MAX_EMOJI_PNG_BYTES {
        return None;
    }

    let out_size = reader.output_buffer_size();
    if out_size == 0 || out_size > MAX_EMOJI_PNG_BYTES {
        return None;
    }

    if buf.len() < out_size {
        buf.resize(out_size, 0);
    }

    let info = reader.next_frame(&mut buf[..out_size]).ok()?;
    let (output_color, output_depth) = reader.output_color_type();
    if output_depth != png::BitDepth::Eight {
        return None;
    }

    let frame_pixels = (info.width as usize).checked_mul(info.height as usize)?;
    let frame_rgba_size = frame_pixels.checked_mul(4)?;
    if frame_rgba_size > MAX_EMOJI_PNG_BYTES {
        return None;
    }

    match output_color {
        png::ColorType::Rgba => {
            if info.buffer_size() < frame_rgba_size {
                return None;
            }
            Some((info.width, info.height))
        }
        png::ColorType::Rgb => {
            let src_size = frame_pixels.checked_mul(3)?;
            if info.buffer_size() < src_size {
                return None;
            }
            if buf.len() < frame_rgba_size {
                buf.resize(frame_rgba_size, 0);
            }
            for i in (0..frame_pixels).rev() {
                let r = buf[i * 3];
                let g = buf[i * 3 + 1];
                let b = buf[i * 3 + 2];
                let dst = i * 4;
                buf[dst] = r;
                buf[dst + 1] = g;
                buf[dst + 2] = b;
                buf[dst + 3] = 255;
            }
            Some((info.width, info.height))
        }
        png::ColorType::GrayscaleAlpha => {
            let src_size = frame_pixels.checked_mul(2)?;
            if info.buffer_size() < src_size {
                return None;
            }
            if buf.len() < frame_rgba_size {
                buf.resize(frame_rgba_size, 0);
            }
            for i in (0..frame_pixels).rev() {
                let gray = buf[i * 2];
                let a = buf[i * 2 + 1];
                let dst = i * 4;
                buf[dst] = gray;
                buf[dst + 1] = gray;
                buf[dst + 2] = gray;
                buf[dst + 3] = a;
            }
            Some((info.width, info.height))
        }
        png::ColorType::Grayscale => {
            if info.buffer_size() < frame_pixels {
                return None;
            }
            if buf.len() < frame_rgba_size {
                buf.resize(frame_rgba_size, 0);
            }
            for i in (0..frame_pixels).rev() {
                let gray = buf[i];
                let dst = i * 4;
                buf[dst] = gray;
                buf[dst + 1] = gray;
                buf[dst + 2] = gray;
                buf[dst + 3] = 255;
            }
            Some((info.width, info.height))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glyph_cache_fallback_on_missing_font() {
        let res = GlyphCache::try_from_font_family("NonExistentFont_12345", 14.0, 1.5);
        assert!(
            res.is_ok(),
            "GlyphCache must successfully fall back to system font"
        );
        let mut cache = res.unwrap();
        let glyph_ref = cache.get_or_rasterize(GlyphKey::new('A', false, false, false));
        assert!(
            glyph_ref.is_some(),
            "Must rasterize glyph using fallback font"
        );
    }

    #[test]
    fn test_glyph_cache_generational_unicode_eviction() {
        let mut cache = GlyphCache::try_from_font_family("Monospace", 14.0, 1.0).unwrap();
        cache.max_unicode_entries = 4;

        let k1 = GlyphKey::new('α', false, false, false);
        let k2 = GlyphKey::new('β', false, false, false);
        let k3 = GlyphKey::new('γ', false, false, false);
        let k4 = GlyphKey::new('δ', false, false, false);

        assert!(cache.get_or_rasterize(k1).is_some());
        assert!(cache.get_or_rasterize(k2).is_some());
        assert!(cache.get_or_rasterize(k3).is_some());
        assert!(cache.get_or_rasterize(k4).is_some());

        assert_eq!(cache.unicode_table.len(), 4);
        assert_eq!(cache.unicode_previous.len(), 0);

        // 5th character triggers generational promotion
        let k5 = GlyphKey::new('ε', false, false, false);
        assert!(cache.get_or_rasterize(k5).is_some());

        // Previous table holds the first 4
        assert_eq!(cache.unicode_previous.len(), 4);
        assert_eq!(cache.unicode_table.len(), 1);

        // Accessing k1 from previous generation promotes it to current generation
        assert!(cache.get(k1).is_some());
        assert!(cache.get_or_rasterize(k1).is_some());
        assert!(cache.unicode_table.contains_key(&k1));

        // ASCII table is completely untouched during Unicode eviction
        let ascii_a = GlyphKey::new('A', false, false, false);
        assert!(cache.get(ascii_a).is_some());
    }

    #[test]
    fn test_glyph_scratch_bounded_retention() {
        let mut scratch = GlyphScratch::new();
        scratch.png_buf = vec![0u8; 500 * 1024]; // 500 KiB > 256 KiB
        scratch.alpha_pixels = vec![0u8; 100 * 1024]; // 100 KiB > 64 KiB
        scratch.color_pixels = vec![0u32; 10 * 1024]; // 40 KiB <= 128 KiB

        scratch.clear_and_release(0);

        // Overgrown buffers are shrunk
        assert_eq!(scratch.png_buf.capacity(), 0);
        assert_eq!(scratch.alpha_pixels.capacity(), 0);
        // Retained buffer remains allocated
        assert!(scratch.color_pixels.capacity() >= 10 * 1024);
    }

    #[test]
    fn test_glyph_scratch_successive_rasterization_isolation() {
        let mut cache = GlyphCache::try_from_font_family("Monospace", 14.0, 1.0).unwrap();
        cache.clear();

        // 1. Manually dirty the scratch buffer with non-zero bytes as if a smaller glyph was just rasterized
        cache.scratch.alpha_pixels = vec![255u8; 100];

        // 2. Rasterize space ' ' (codepoint 32), which has no outline so it must produce zero pixels
        let g_space = cache
            .get_or_rasterize(GlyphKey::new(' ', false, false, false))
            .unwrap();
        let mask_space = cache.atlas.get_alpha(&g_space);

        assert!(
            mask_space.iter().all(|&a| a == 0),
            "Space glyph must have entirely zero alpha pixels without ghost pixels from dirty scratch buffer"
        );

        // 3. Rasterize 'M', then dirty scratch again and rasterize 'W'
        let g_m = cache
            .get_or_rasterize(GlyphKey::new('M', false, false, false))
            .unwrap();
        let _ = cache.atlas.get_alpha(&g_m);

        cache.scratch.alpha_pixels = vec![200u8; 50];
        let g_dot = cache
            .get_or_rasterize(GlyphKey::new('.', false, false, false))
            .unwrap();
        let mask_dot = cache.atlas.get_alpha(&g_dot);
        // A dot glyph has a tiny footprint at the baseline; top rows must be completely 0
        let top_row_zeros = mask_dot
            .iter()
            .take(g_dot.width as usize * 3)
            .all(|&a| a == 0);
        assert!(
            top_row_zeros,
            "Top rows of dot glyph must be zero without ghost pixels from prior scratch"
        );
    }

    #[test]
    fn test_decode_color_png_rejects_oversized_and_strips_16bit() {
        let mut buf = Vec::new();

        // Construct a synthetic 100000x100000 IHDR PNG header (no large allocation should happen)
        let mut oversized_png = Vec::new();
        oversized_png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(6); // RGBA
        ihdr.extend_from_slice(&[0, 0, 0]); // compression, filter, interlace
        let crc = crc32_ieee(&ihdr);
        oversized_png.extend_from_slice(&13u32.to_be_bytes());
        oversized_png.extend_from_slice(&ihdr);
        oversized_png.extend_from_slice(&crc.to_be_bytes());

        assert_eq!(decode_color_png_into_buf(&oversized_png, &mut buf), None);
        assert!(buf.is_empty());

        // Encode a valid 2x1 16-bit RGB PNG and ensure STRIP_16 converts it cleanly to 8-bit RGBA
        let mut rgb16_png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut rgb16_png, 2, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut writer = encoder.write_header().unwrap();
            // 2 pixels * 3 channels * 2 bytes = 12 bytes (big-endian u16)
            let data = [
                0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44,
            ];
            writer.write_image_data(&data).unwrap();
        }
        assert_eq!(decode_color_png_into_buf(&rgb16_png, &mut buf), Some((2, 1)));
        assert_eq!(&buf[..8], &[0x12, 0x56, 0x9a, 255, 0xde, 0x11, 0x33, 255]);
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
}
