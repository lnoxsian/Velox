use super::framebuffer::Framebuffer;
use super::raster::blit_alpha_glyph_rect_clipped;
use crate::font::storage::{FontStorage, MmapFont};
use crate::window::desktop::{
    TitlebarFontSpec, detect_text_scaling_factor, detect_titlebar_font, resolve_titlebar_font_file,
};
use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont};
use ahash::AHashMap;
use std::path::Path;
use std::sync::Arc;

const MAX_TITLE_GLYPH_CACHE: usize = 512;

#[derive(Debug, Clone)]
struct CachedTitleGlyph {
    width: u16,
    height: u16,
    offset_x: i16,
    offset_y: i16,
    advance_x: f32,
    alpha: Vec<u8>,
}

/// Proportional UI font renderer used exclusively for the CSD window titlebar.
/// Supports OpenType variable-font weights (e.g. `Ubuntu Medium 10`) and kerning,
/// falling back cleanly to `tab_glyph_cache` when unavailable or for missing glyphs.
pub struct CsdTitleFont {
    cache_key: (String, u16, bool, u32, u32),
    font: FontArc,
    scale: PxScale,
    ascent: f32,
    descent: f32,
    ellipsis_width: f32,
    glyphs: AHashMap<char, Option<CachedTitleGlyph>>,
}

impl CsdTitleFont {
    /// Loads the desktop's configured titlebar font at `1.0` DPI scale, returning `None` if unavailable.
    pub fn from_system() -> Option<Self> {
        Self::from_system_with_dpi(1.0)
    }

    /// Loads the desktop's configured titlebar font scaled by `dpi_scale`.
    pub fn from_system_with_dpi(dpi_scale: f32) -> Option<Self> {
        let spec = detect_titlebar_font()?;
        let safe_dpi = if dpi_scale.is_finite() && dpi_scale > 0.0 {
            dpi_scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let text_scale = detect_text_scaling_factor() * safe_dpi;
        let (path, index) = resolve_titlebar_font_file(&spec)?;
        Self::from_spec_and_path(&spec, &path, index, text_scale)
    }

    /// Loads a titlebar font from an explicit spec, file path, face index, and text scale.
    pub fn from_spec_and_path(
        spec: &TitlebarFontSpec,
        path: &Path,
        index: u32,
        text_scale: f32,
    ) -> Option<Self> {
        let safe_scale = if text_scale.is_finite() && text_scale > 0.0 {
            text_scale.clamp(0.5, 16.0)
        } else {
            1.0
        };
        if !spec.size_pt.is_finite() || spec.size_pt <= 0.0 {
            return None;
        }
        let storage = Arc::new(FontStorage::from_file(path).ok()?);
        let mmap_font = MmapFont::try_from_storage_with_variation(
            storage,
            index & 0xFFFF,
            Some(spec.weight as f32),
        )
        .ok()?;
        let font = FontArc::new(mmap_font);
        let pt_size = (spec.size_pt * safe_scale).clamp(6.0, 72.0);
        // ab_glyph's `PxScale::from(px)` scales to `ascent - descent` (full height), NOT the em
        // square. `pt_to_px_scale(pt)` converts points @ 96 DPI directly into the matching em-based
        // ab_glyph scale so 10pt renders identically to Pango/GTK/Muffin (14.95 vs 13.33 for Ubuntu).
        let scale = font
            .pt_to_px_scale(pt_size)
            .unwrap_or_else(|| PxScale::from(pt_size * (96.0 / 72.0)));
        let scaled = font.as_scaled(scale);
        let ascent = scaled.ascent();
        let descent = scaled.descent();
        let ellipsis_gid = font.glyph_id('…');
        let ellipsis_width = if ellipsis_gid.0 != 0 {
            scaled.h_advance(ellipsis_gid)
        } else {
            0.0
        };

        Some(Self {
            cache_key: spec.cache_key(safe_scale),
            font,
            scale,
            ascent,
            descent,
            ellipsis_width,
            glyphs: AHashMap::new(),
        })
    }

    #[inline]
    pub fn cache_key(&self) -> &(String, u16, bool, u32, u32) {
        &self.cache_key
    }

    #[inline]
    pub fn line_height(&self) -> f32 {
        (self.ascent - self.descent).max(1.0)
    }

    fn rasterize_glyph(&mut self, ch: char) -> Option<&CachedTitleGlyph> {
        if self.glyphs.len() >= MAX_TITLE_GLYPH_CACHE {
            self.glyphs.clear();
        }
        if self.glyphs.contains_key(&ch) {
            return self.glyphs.get(&ch).and_then(|e| e.as_ref());
        }

        let gid = self.font.glyph_id(ch);
        if gid.0 == 0 && ch != ' ' {
            self.glyphs.insert(ch, None);
            return None;
        }

        let font_arc = self.font.clone();
        let scaled = font_arc.as_scaled(self.scale);
        let advance_x = scaled.h_advance(gid);
        let glyph = gid.with_scale_and_position(self.scale, ab_glyph::point(0.0, 0.0));

        let cached = if let Some(outlined) = self.font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let w = bounds.width().ceil().max(0.0) as usize;
            let h = bounds.height().ceil().max(0.0) as usize;
            if w > 0 && h > 0 && w <= 256 && h <= 256 {
                let mut alpha = vec![0u8; w * h];
                outlined.draw(|gx, gy, cov| {
                    let x = gx as usize;
                    let y = gy as usize;
                    if x < w && y < h {
                        alpha[y * w + x] = (cov.clamp(0.0, 1.0) * 255.0).round() as u8;
                    }
                });
                Some(CachedTitleGlyph {
                    width: w as u16,
                    height: h as u16,
                    offset_x: bounds.min.x.floor() as i16,
                    offset_y: bounds.min.y.floor() as i16,
                    advance_x,
                    alpha,
                })
            } else {
                Some(CachedTitleGlyph {
                    width: 0,
                    height: 0,
                    offset_x: 0,
                    offset_y: 0,
                    advance_x,
                    alpha: Vec::new(),
                })
            }
        } else {
            Some(CachedTitleGlyph {
                width: 0,
                height: 0,
                offset_x: 0,
                offset_y: 0,
                advance_x,
                alpha: Vec::new(),
            })
        };

        self.glyphs.entry(ch).or_insert(cached).as_ref()
    }

    /// Measures exact proportional pixel width of `text` including kerning.
    pub fn measure_width(&mut self, text: &str, fallback_advance: f32) -> f32 {
        let safe_fb = if fallback_advance.is_finite() {
            fallback_advance.max(0.0)
        } else {
            0.0
        };
        let font_arc = self.font.clone();
        let scaled = font_arc.as_scaled(self.scale);
        let mut width = 0.0f32;
        let mut prev_gid: Option<GlyphId> = None;
        for ch in text.chars() {
            let gid = self.font.glyph_id(ch);
            if gid.0 == 0 && ch != ' ' {
                width += safe_fb;
                prev_gid = None;
                continue;
            }
            if let Some(prev) = prev_gid {
                width += scaled.kern(prev, gid);
            }
            width += scaled.h_advance(gid);
            prev_gid = Some(gid);
        }
        width
    }

    /// Draws `text` centered inside `[safe_min_x, safe_max_x)` within a bar of height `csd_height`,
    /// truncating with `'…'` based on actual pixel width. Calls `draw_fallback` for any individual
    /// codepoint missing from the UI font, passing `(fb, ch, px, py, clip_x_max, clip_y_max, fg)`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_centered_truncated<F>(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        viewport_width: u32,
        csd_height: u32,
        safe_min_x: f32,
        safe_max_x: f32,
        fg: u32,
        fallback_advance: f32,
        mut draw_fallback: F,
    ) where
        F: FnMut(&mut Framebuffer, char, u32, u32, u32, u32, u32),
    {
        let safe_fb = if fallback_advance.is_finite() {
            fallback_advance.max(0.0)
        } else {
            0.0
        };
        let safe_width = (safe_max_x - safe_min_x).max(0.0);
        if text.is_empty() || safe_width < 4.0 || csd_height == 0 {
            return;
        }

        let ellipsis = '…';
        let ellipsis_w = if self.ellipsis_width > 0.0 {
            self.ellipsis_width
        } else {
            safe_fb
        };
        let full_w = self.measure_width(text, safe_fb);

        let (render_text, use_ellipsis, total_w) = if full_w <= safe_width {
            (text.len(), false, full_w)
        } else if ellipsis_w <= safe_width {
            let budget = safe_width - ellipsis_w;
            let font_arc = self.font.clone();
        let scaled = font_arc.as_scaled(self.scale);
            let mut acc = 0.0f32;
            let mut prev_gid: Option<GlyphId> = None;
            let mut end_byte = 0usize;
            for (idx, ch) in text.char_indices() {
                let gid = self.font.glyph_id(ch);
                let adv = if gid.0 == 0 && ch != ' ' {
                    prev_gid = None;
                    safe_fb
                } else {
                    let kern = prev_gid.map(|p| scaled.kern(p, gid)).unwrap_or(0.0);
                    prev_gid = Some(gid);
                    kern + scaled.h_advance(gid)
                };
                if acc + adv > budget {
                    break;
                }
                acc += adv;
                end_byte = idx + ch.len_utf8();
            }
            (end_byte, true, acc + ellipsis_w)
        } else {
            return;
        };

        let ideal_x = (viewport_width as f32 - total_w) * 0.5;
        let mut pen_x = ideal_x.clamp(safe_min_x, (safe_max_x - total_w).max(safe_min_x));
        let baseline_y = ((csd_height as f32) + self.ascent + self.descent) * 0.5;
        let clip_x_max = (safe_max_x.ceil().max(0.0) as u32).min(fb.width);
        let clip_y_max = csd_height.min(fb.height);
        let font_arc = self.font.clone();
        let scaled = font_arc.as_scaled(self.scale);

        let mut prev_gid: Option<GlyphId> = None;
        let chars = text[..render_text]
            .chars()
            .chain(if use_ellipsis { Some(ellipsis) } else { None });

        for ch in chars {
            let gid = self.font.glyph_id(ch);
            if gid.0 == 0 && ch != ' ' {
                let px = pen_x.round().max(0.0) as u32;
                if px < clip_x_max {
                    draw_fallback(fb, ch, px, clip_y_max, clip_x_max, clip_y_max, fg);
                }
                pen_x += safe_fb;
                prev_gid = None;
                continue;
            }

            if let Some(prev) = prev_gid {
                pen_x += scaled.kern(prev, gid);
            }
            prev_gid = Some(gid);

            if let Some(cached) = self.rasterize_glyph(ch) {
                if cached.width > 0 && cached.height > 0 {
                    let raw_x = pen_x.round() as i32 + cached.offset_x as i32;
                    let raw_y = baseline_y.round() as i32 + cached.offset_y as i32;
                    if raw_y < clip_y_max as i32 && raw_x < clip_x_max as i32 {
                        let dst_x = raw_x.max(0) as u32;
                        let src_x = (dst_x as i32 - raw_x).max(0) as u32;
                        let dst_y = raw_y.max(0) as u32;
                        let src_y = (dst_y as i32 - raw_y).max(0) as u32;
                        let avail_w = clip_x_max.saturating_sub(dst_x);
                        let avail_h = clip_y_max.saturating_sub(dst_y);
                        if avail_w > 0
                            && avail_h > 0
                            && src_x < cached.width as u32
                            && src_y < cached.height as u32
                        {
                            blit_alpha_glyph_rect_clipped(
                                fb,
                                dst_x,
                                dst_y,
                                &cached.alpha,
                                cached.width,
                                cached.height,
                                src_x,
                                src_y,
                                fg,
                                avail_w,
                                avail_h,
                            );
                        }
                    }
                }
                pen_x += cached.advance_x;
            } else {
                pen_x += safe_fb;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_csd_title_font_proportional_and_render() {
        let candidates = [
            ("/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf", "Ubuntu", 500u16),
            ("/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf", "Noto Sans", 400u16),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "DejaVu Sans", 400u16),
        ];
        let Some((path, family, weight)) = candidates.iter().find(|(p, _, _)| Path::new(p).is_file())
        else {
            return;
        };

        let spec = TitlebarFontSpec {
            family: (*family).to_string(),
            weight: *weight,
            italic: false,
            size_pt: 10.0,
        };
        let mut tf = CsdTitleFont::from_spec_and_path(&spec, Path::new(path), 0, 1.0)
            .expect("system UI font must load cleanly");

        let expected_em_px = 10.0 * (96.0 / 72.0);
        let upem = tf.font.units_per_em().unwrap_or(1000.0);
        let height_unscaled = tf.font.ascent_unscaled() - tf.font.descent_unscaled();
        let expected_scale = expected_em_px * (height_unscaled / upem);
        assert!(
            (tf.scale.y - expected_scale).abs() < 0.01,
            "title font must use em-based pt_to_px_scale ({expected_scale}), got {}",
            tf.scale.y
        );

        let narrow = tf.measure_width("iiii", 8.0);
        let wide = tf.measure_width("WWWW", 8.0);
        assert!(
            narrow < wide,
            "proportional title font must give narrower width for 'iiii' ({narrow}) than 'WWWW' ({wide})"
        );

        let mut fb = Framebuffer::new(200, 30);
        fb.fill_span(0, 0, 200, 30, 0xFFEBEBED);
        tf.draw_centered_truncated(
            &mut fb,
            "Velox",
            200,
            30,
            12.0,
            120.0,
            0xFF222222,
            8.0,
            |_, _, _, _, _, _, _| {},
        );
        assert!(
            fb.pixels.iter().any(|&p| p != 0xFFEBEBED),
            "title font must draw visible pixels onto the titlebar framebuffer"
        );

        // Also verify system detection + loading succeeds end-to-end when a UI font is configured
        if let Some(sys_spec) = crate::window::desktop::detect_titlebar_font() {
            assert!(
                CsdTitleFont::from_system().is_some(),
                "CsdTitleFont::from_system() should load detected system titlebar font: {sys_spec:?}"
            );
        }
    }
}
