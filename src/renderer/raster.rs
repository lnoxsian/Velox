use super::framebuffer::Framebuffer;

/// High-performance integer alpha blending: `(src * alpha + dst * (255 - alpha)) >> 8`.
/// Operates on 32-bit `0xAARRGGBB` pixels with zero floating-point arithmetic.
#[inline(always)]
pub fn blend_alpha(dst: u32, src: u32, alpha: u8) -> u32 {
    if alpha == 0 {
        return dst;
    }
    if alpha == 255 {
        return src;
    }

    let a = alpha as u32;
    let inv_a = 255 - a;

    // Isolate Red and Blue channels in one register
    let dst_rb = dst & 0x00FF00FF;
    let src_rb = src & 0x00FF00FF;
    let res_rb = ((src_rb * a + dst_rb * inv_a) >> 8) & 0x00FF00FF;

    // Isolate Green channel
    let dst_g = dst & 0x0000FF00;
    let src_g = src & 0x0000FF00;
    let res_g = ((src_g * a + dst_g * inv_a) >> 8) & 0x0000FF00;

    // Isolate Alpha channel
    let dst_a = (dst >> 24) & 0xFF;
    let src_a = (src >> 24) & 0xFF;
    let res_a = if dst_a == 255 && src_a == 255 {
        255
    } else {
        ((src_a * a + dst_a * inv_a + 128) >> 8).min(255)
    };

    (res_a << 24) | res_rb | res_g
}

/// Unified alpha-mask slice blitter specialized at compile time for opaque vs alpha-blended targets.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn blit_alpha_mask_slice<const OPAQUE: bool>(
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
) {
    let gw = glyph_w as usize;
    let gh = glyph_h as usize;
    let sx = src_x_offset as usize;
    let sy = src_y_offset as usize;
    let fb_w = fb.width as usize;
    let fb_h = fb.height as usize;
    let stride = fb.stride;

    if sx >= gw || sy >= gh || (px as usize) >= fb_w || (py as usize) >= fb_h {
        return;
    }

    let max_y = (gh - sy)
        .min(fb_h.saturating_sub(py as usize))
        .min(clip_h as usize);
    let max_x = (gw - sx)
        .min(fb_w.saturating_sub(px as usize))
        .min(clip_w as usize);
    if max_x == 0 || max_y == 0 || mask.len() < gw.saturating_mul(sy + max_y) {
        return;
    }

    let pixels = fb.as_mut_slice();
    let fg_rb = fg & 0x00FF00FF;
    let fg_g = fg & 0x0000FF00;
    let fg_a = (fg >> 24) & 0xFF;

    for y in 0..max_y {
        let src_row = (sy + y) * gw + sx;
        let dst_row = ((py as usize) + y) * stride + (px as usize);
        if src_row + max_x > mask.len() || dst_row + max_x > pixels.len() {
            break;
        }

        let src_slice = &mask[src_row..src_row + max_x];
        let dst_slice = &mut pixels[dst_row..dst_row + max_x];

        for (dst_pix, &alpha) in dst_slice.iter_mut().zip(src_slice.iter()) {
            if alpha == 0 {
                continue;
            }
            if alpha == 255 {
                *dst_pix = fg;
            } else {
                let a = alpha as u32;
                let inv_a = 255 - a;
                let dst = *dst_pix;
                let dst_rb = dst & 0x00FF00FF;
                let res_rb = ((fg_rb * a + dst_rb * inv_a) >> 8) & 0x00FF00FF;
                let dst_g = dst & 0x0000FF00;
                let res_g = ((fg_g * a + dst_g * inv_a) >> 8) & 0x0000FF00;
                let res_a = if OPAQUE {
                    0xFF000000
                } else {
                    let dst_a = (dst >> 24) & 0xFF;
                    (((fg_a * a + dst_a * inv_a) >> 8) & 0xFF) << 24
                };
                *dst_pix = res_a | res_rb | res_g;
            }
        }
    }
}

/// Blit a rectangular sub-region of an 8-bit alpha mask onto the framebuffer tinted by `fg`,
/// starting at `(src_x_offset, src_y_offset)` within the glyph and clipped to `(clip_w, clip_h)`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn blit_alpha_glyph_rect_clipped(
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
) {
    blit_alpha_mask_slice::<false>(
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

/// Optimized opaque rectangular sub-region blit.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn blit_alpha_glyph_rect_clipped_opaque(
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
) {
    blit_alpha_mask_slice::<true>(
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

/// Blit a horizontal slice of an 8-bit alpha mask onto the framebuffer tinted by `fg` color,
/// starting at `src_x_offset` within the glyph and clipped to `clip_w` and `clip_h`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn blit_alpha_glyph_slice_clipped(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    src_x_offset: u32,
    fg: u32,
    clip_w: u32,
    clip_h: u32,
) {
    blit_alpha_mask_slice::<false>(
        fb,
        px,
        py,
        mask,
        glyph_w,
        glyph_h,
        src_x_offset,
        0,
        fg,
        clip_w,
        clip_h,
    );
}

/// Blit an 8-bit alpha mask onto the framebuffer tinted by `fg` color, clipped to `clip_w` and `clip_h`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn blit_alpha_glyph_clipped(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    fg: u32,
    clip_w: u32,
    clip_h: u32,
) {
    blit_alpha_mask_slice::<false>(fb, px, py, mask, glyph_w, glyph_h, 0, 0, fg, clip_w, clip_h);
}

/// Optimized opaque slice blit: assumes destination and source are full alpha (0xFF).
/// Skips destination alpha reading and alpha channel blending.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn blit_alpha_glyph_slice_clipped_opaque(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    src_x_offset: u32,
    fg: u32,
    clip_w: u32,
    clip_h: u32,
) {
    blit_alpha_mask_slice::<true>(
        fb,
        px,
        py,
        mask,
        glyph_w,
        glyph_h,
        src_x_offset,
        0,
        fg,
        clip_w,
        clip_h,
    );
}

/// Optimized opaque blit: assumes destination and source are full alpha (0xFF).
/// Skips destination alpha reading and alpha channel blending.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn blit_alpha_glyph_clipped_opaque(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    fg: u32,
    clip_w: u32,
    clip_h: u32,
) {
    blit_alpha_mask_slice::<true>(fb, px, py, mask, glyph_w, glyph_h, 0, 0, fg, clip_w, clip_h);
}

/// Blit an 8-bit alpha mask onto the framebuffer tinted by `fg` color.
#[inline(always)]
pub fn blit_alpha_glyph(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    mask: &[u8],
    glyph_w: u16,
    glyph_h: u16,
    fg: u32,
) {
    blit_alpha_glyph_clipped(fb, px, py, mask, glyph_w, glyph_h, fg, u32::MAX, u32::MAX);
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn blit_color_bitmap_slice<const OPAQUE: bool>(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    color_pixels: &[u32],
    glyph_w: u16,
    glyph_h: u16,
    src_y_offset: u32,
    clip_w: u32,
    clip_h: u32,
) {
    let gw = glyph_w as usize;
    let gh = glyph_h as usize;
    let sy = src_y_offset as usize;
    let fb_w = fb.width as usize;
    let fb_h = fb.height as usize;
    let stride = fb.stride;

    if sy >= gh || (px as usize) >= fb_w || (py as usize) >= fb_h {
        return;
    }

    let max_y = (gh - sy)
        .min(fb_h.saturating_sub(py as usize))
        .min(clip_h as usize);
    let max_x = gw
        .min(fb_w.saturating_sub(px as usize))
        .min(clip_w as usize);
    if max_x == 0 || max_y == 0 || color_pixels.len() < gw.saturating_mul(sy + max_y) {
        return;
    }

    let pixels = fb.as_mut_slice();

    for y in 0..max_y {
        let src_row = (sy + y) * gw;
        let dst_row = ((py as usize) + y) * stride + (px as usize);
        if src_row + max_x > color_pixels.len() || dst_row + max_x > pixels.len() {
            break;
        }

        let src_slice = &color_pixels[src_row..src_row + max_x];
        let dst_slice = &mut pixels[dst_row..dst_row + max_x];

        for (dst_pix, &src_px) in dst_slice.iter_mut().zip(src_slice.iter()) {
            let alpha = (src_px >> 24) as u8;
            if alpha == 0 {
                continue;
            }
            if alpha == 255 {
                *dst_pix = src_px;
            } else if OPAQUE {
                let a = alpha as u32;
                let inv_a = 255 - a;
                let dst = *dst_pix;
                let dst_rb = dst & 0x00FF00FF;
                let src_rb = src_px & 0x00FF00FF;
                let res_rb = ((src_rb * a + dst_rb * inv_a) >> 8) & 0x00FF00FF;
                let dst_g = dst & 0x0000FF00;
                let src_g = src_px & 0x0000FF00;
                let res_g = ((src_g * a + dst_g * inv_a) >> 8) & 0x0000FF00;
                *dst_pix = 0xFF000000 | res_rb | res_g;
            } else {
                *dst_pix = blend_alpha(*dst_pix, src_px, alpha);
            }
        }
    }
}

/// Blit a 32-bit ARGB color bitmap (emoji) onto the framebuffer starting at `src_y_offset`,
/// clipped to `clip_w` and `clip_h`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn blit_color_glyph_rect_clipped(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    color_pixels: &[u32],
    glyph_w: u16,
    glyph_h: u16,
    src_y_offset: u32,
    clip_w: u32,
    clip_h: u32,
) {
    blit_color_bitmap_slice::<false>(
        fb,
        px,
        py,
        color_pixels,
        glyph_w,
        glyph_h,
        src_y_offset,
        clip_w,
        clip_h,
    );
}

/// Blit a 32-bit ARGB color bitmap (emoji) onto an opaque framebuffer starting at `src_y_offset`,
/// clipped to `clip_w` and `clip_h`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn blit_color_glyph_rect_clipped_opaque(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    color_pixels: &[u32],
    glyph_w: u16,
    glyph_h: u16,
    src_y_offset: u32,
    clip_w: u32,
    clip_h: u32,
) {
    blit_color_bitmap_slice::<true>(
        fb,
        px,
        py,
        color_pixels,
        glyph_w,
        glyph_h,
        src_y_offset,
        clip_w,
        clip_h,
    );
}

/// Blit a 32-bit ARGB color bitmap (emoji) onto the framebuffer, clipped to `clip_w` and `clip_h`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn blit_color_glyph_clipped(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    color_pixels: &[u32],
    glyph_w: u16,
    glyph_h: u16,
    clip_w: u32,
    clip_h: u32,
) {
    blit_color_bitmap_slice::<false>(fb, px, py, color_pixels, glyph_w, glyph_h, 0, clip_w, clip_h);
}

/// Blit a 32-bit ARGB color bitmap (emoji) onto an opaque framebuffer, clipped to `clip_w` and `clip_h`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn blit_color_glyph_clipped_opaque(
    fb: &mut Framebuffer,
    px: u32,
    py: u32,
    color_pixels: &[u32],
    glyph_w: u16,
    glyph_h: u16,
    clip_w: u32,
    clip_h: u32,
) {
    blit_color_bitmap_slice::<true>(fb, px, py, color_pixels, glyph_w, glyph_h, 0, clip_w, clip_h);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blend_alpha_fast_paths() {
        let dst = 0x80000000;
        let src = 0xFFFFFFFF;

        assert_eq!(blend_alpha(dst, src, 0), dst);
        assert_eq!(blend_alpha(dst, src, 255), src);

        let mid = blend_alpha(0x00000000, 0xFFFFFFFF, 128);
        let a = (mid >> 24) & 0xFF;
        let r = (mid >> 16) & 0xFF;
        let g = (mid >> 8) & 0xFF;
        let b = mid & 0xFF;
        assert!((127..=128).contains(&a));
        assert!((127..=128).contains(&r));
        assert!((127..=128).contains(&g));
        assert!((127..=128).contains(&b));
    }

    #[test]
    fn test_blend_alpha_preserves_full_opacity() {
        let dst = 0xFF2E2E2E;
        let src = 0xFFFFFFFF;
        for alpha in [1, 25, 38, 45, 65, 128, 200, 254] {
            let blended = blend_alpha(dst, src, alpha);
            assert_eq!(blended >> 24, 0xFF, "blended alpha must remain 0xFF for alpha={alpha}");
        }
    }

    #[test]
    fn test_blit_alpha_glyph_opaque() {
        let mut fb = Framebuffer::new(4, 4);
        fb.clear(0xFF102030);
        let mask = [0, 255, 128, 0];
        blit_alpha_glyph_clipped_opaque(&mut fb, 0, 0, &mask, 2, 2, 0xFFFFFFFF, 4, 4);
        // (0,0) mask 0 -> unchanged
        assert_eq!(fb.pixels[0], 0xFF102030);
        // (1,0) mask 255 -> 0xFFFFFFFF
        assert_eq!(fb.pixels[1], 0xFFFFFFFF);
        // (0,1) mask 128 -> blended with full alpha
        assert_eq!((fb.pixels[4] >> 24) & 0xFF, 0xFF);
        // (1,1) mask 0 -> unchanged
        assert_eq!(fb.pixels[5], 0xFF102030);
    }

    #[test]
    fn test_blit_color_glyph_opaque() {
        let mut fb = Framebuffer::new(2, 2);
        fb.clear(0xFF000000);
        let colors = [0x00000000, 0xFF112233, 0x80FF0000, 0x00000000];
        blit_color_glyph_clipped_opaque(&mut fb, 0, 0, &colors, 2, 2, 2, 2);
        assert_eq!(fb.pixels[0], 0xFF000000);
        assert_eq!(fb.pixels[1], 0xFF112233);
        assert_eq!((fb.pixels[2] >> 24) & 0xFF, 0xFF);
        assert_eq!(fb.pixels[3], 0xFF000000);
    }

    #[test]
    fn test_blit_alpha_glyph_slice_clipped_and_bounds() {
        // 4x2 glyph mask: left 2 cols = 255, right 2 cols = [0, 255; 128, 255]
        let mask = [255, 255, 0, 255, 255, 255, 128, 255];

        let mut fb_opaque = Framebuffer::new(4, 2);
        fb_opaque.clear(0xFF102030);
        blit_alpha_glyph_slice_clipped_opaque(
            &mut fb_opaque,
            2,
            0,
            &mask,
            4,
            2,
            2,
            0xFFAA5500,
            2,
            2,
        );
        // Untouched left columns
        assert_eq!(fb_opaque.pixels[0], 0xFF102030);
        assert_eq!(fb_opaque.pixels[4], 0xFF102030);
        // Right slice row 0: mask[2]=0 (unchanged), mask[3]=255 (fg)
        assert_eq!(fb_opaque.pixels[2], 0xFF102030);
        assert_eq!(fb_opaque.pixels[3], 0xFFAA5500);
        // Right slice row 1: mask[6]=128 (blended opaque), mask[7]=255 (fg)
        assert_eq!((fb_opaque.pixels[6] >> 24) & 0xFF, 0xFF);
        assert_ne!(fb_opaque.pixels[6], 0xFF102030);
        assert_eq!(fb_opaque.pixels[7], 0xFFAA5500);

        let mut fb_alpha = Framebuffer::new(4, 2);
        fb_alpha.clear(0x80102030);
        blit_alpha_glyph_slice_clipped(&mut fb_alpha, 2, 0, &mask, 4, 2, 2, 0xFFAA5500, 2, 2);
        assert_eq!(fb_alpha.pixels[2], 0x80102030);
        assert_eq!(fb_alpha.pixels[3], 0xFFAA5500);
        assert_eq!(fb_alpha.pixels[7], 0xFFAA5500);

        // Out-of-bounds src_x_offset >= glyph_w is a safe no-op
        blit_alpha_glyph_slice_clipped_opaque(&mut fb_opaque, 0, 0, &mask, 4, 2, 4, 0xFFFFFFFF, 4, 2);
        assert_eq!(fb_opaque.pixels[0], 0xFF102030);
    }
}
