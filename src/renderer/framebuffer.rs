pub const MAX_FRAMEBUFFER_DIMENSION: u32 = 16_384;
pub const MAX_FRAMEBUFFER_BYTES: usize = 256 * 1024 * 1024;

#[inline]
fn clamp_framebuffer_dimensions(width: u32, height: u32) -> (u32, u32, usize) {
    let w = width.clamp(1, MAX_FRAMEBUFFER_DIMENSION);
    let max_h_for_bytes =
        ((MAX_FRAMEBUFFER_BYTES / std::mem::size_of::<u32>()) / w as usize).max(1);
    let h = height
        .clamp(1, MAX_FRAMEBUFFER_DIMENSION)
        .min(max_h_for_bytes.min(u32::MAX as usize) as u32);
    let len = (w as usize).saturating_mul(h as usize);
    (w, h, len)
}

/// A persistent, CPU-resident 32-bit linear pixel framebuffer (`0x00RRGGBB`).
#[derive(Debug, Clone)]
pub struct Framebuffer {
    pub pixels: Vec<u32>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h, len) = clamp_framebuffer_dimensions(width, height);
        Self {
            pixels: vec![0; len],
            width: w,
            height: h,
            stride: w as usize,
        }
    }

    /// Resize the persistent framebuffer if dimensions change. Returns `true` if dimensions changed.
    pub fn resize(&mut self, width: u32, height: u32) -> bool {
        let (w, h, pixel_count) = clamp_framebuffer_dimensions(width, height);
        if self.width == w && self.height == h {
            return false;
        }

        crate::diagnostics::ResizeStats::record_framebuffer_resize();

        if self.pixels.len() < pixel_count {
            crate::diagnostics::ResizeStats::record_framebuffer_growth();
            self.pixels.resize(pixel_count, 0);
        } else {
            self.pixels.truncate(pixel_count);
        }

        self.width = w;
        self.height = h;
        self.stride = w as usize;
        true
    }

    /// Explicitly release excess capacity during idle memory compaction.
    pub fn release_memory(&mut self) {
        if self.pixels.capacity() > self.pixels.len() {
            crate::diagnostics::ResizeStats::record_framebuffer_shrink();
            self.pixels.shrink_to_fit();
        }
    }

    #[inline(always)]
    pub fn clear(&mut self, color: u32) {
        self.pixels.fill(color);
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[u32] {
        &self.pixels
    }

    #[inline(always)]
    pub fn as_mut_slice(&mut self) -> &mut [u32] {
        &mut self.pixels
    }

    /// Draws a 1-pixel rectangular border outline around `(x, y, w, h)`.
    #[inline]
    pub fn draw_rect_border(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        if w == 0 || h == 0 {
            return;
        }
        self.fill_span(x, y, w, 1, color);
        if h > 1 {
            self.fill_span(x, y + h.saturating_sub(1), w, 1, color);
        }
        self.fill_span(x, y, 1, h, color);
        if w > 1 {
            self.fill_span(x + w.saturating_sub(1), y, 1, h, color);
        }
    }

    /// Fill a contiguous rectangular span across one or more horizontal rows.
    #[inline(always)]
    pub fn fill_span(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        if x >= self.width || y >= self.height || w == 0 || h == 0 {
            return;
        }
        let x_end = x.saturating_add(w).min(self.width) as usize;
        let y_end = y.saturating_add(h).min(self.height) as usize;
        let x_start = x as usize;
        let y_start = y as usize;
        if x_end <= x_start || y_end <= y_start {
            return;
        }
        let stride = self.stride;

        if x_start == 0 && x_end == stride {
            let start = y_start * stride;
            let end = y_end * stride;
            if end <= self.pixels.len() {
                self.pixels[start..end].fill(color);
            }
            return;
        }

        let Some(total_needed) = (y_end - 1)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(x_end))
        else {
            return;
        };
        if total_needed > self.pixels.len() {
            return;
        }

        let span_w = x_end - x_start;
        let pixels = &mut self.pixels;

        match span_w {
            1 => {
                let mut offset = (y as usize) * stride + x_start;
                for _ in (y as usize)..y_end {
                    pixels[offset] = color;
                    offset += stride;
                }
            }
            2 => {
                let mut offset = (y as usize) * stride + x_start;
                for _ in (y as usize)..y_end {
                    pixels[offset] = color;
                    pixels[offset + 1] = color;
                    offset += stride;
                }
            }
            _ => {
                let mut offset = (y as usize) * stride + x_start;
                for _ in (y as usize)..y_end {
                    pixels[offset..offset + span_w].fill(color);
                    offset += stride;
                }
            }
        }
    }

    /// Scroll an arbitrary rectangular region vertically by `delta_px` pixels using `copy_within`,
    /// filling the newly exposed top (`delta_px > 0`) or bottom (`delta_px < 0`) strip with `fill_color`.
    /// Zero heap allocations; safe for split-pane sub-rectangles.
    pub fn scroll_rect_vertical(
        &mut self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        delta_px: i32,
        fill_color: u32,
    ) {
        if delta_px == 0 || x >= self.width || y >= self.height || w == 0 || h == 0 {
            return;
        }
        let x_start = x as usize;
        let y_start = y as usize;
        let x_end = x.saturating_add(w).min(self.width) as usize;
        let y_end = y.saturating_add(h).min(self.height) as usize;
        if x_end <= x_start || y_end <= y_start {
            return;
        }

        let rect_w = x_end - x_start;
        let rect_h = y_end - y_start;
        let abs_delta = delta_px.unsigned_abs() as usize;
        if abs_delta >= rect_h {
            self.fill_span(
                x_start as u32,
                y_start as u32,
                rect_w as u32,
                rect_h as u32,
                fill_color,
            );
            return;
        }

        let stride = self.stride;
        let Some(last_needed) = (y_end - 1)
            .checked_mul(stride)
            .and_then(|v| v.checked_add(x_end))
        else {
            return;
        };
        if last_needed > self.pixels.len() {
            return;
        }

        if delta_px > 0 {
            if x_start == 0 && rect_w == stride {
                let src_start = y_start * stride;
                let src_end = (y_end - abs_delta) * stride;
                let dst_start = (y_start + abs_delta) * stride;
                self.pixels.copy_within(src_start..src_end, dst_start);
            } else {
                for row in (y_start + abs_delta..y_end).rev() {
                    let src_off = (row - abs_delta) * stride + x_start;
                    let dst_off = row * stride + x_start;
                    self.pixels.copy_within(src_off..src_off + rect_w, dst_off);
                }
            }
            self.fill_span(
                x_start as u32,
                y_start as u32,
                rect_w as u32,
                abs_delta as u32,
                fill_color,
            );
        } else {
            if x_start == 0 && rect_w == stride {
                let src_start = (y_start + abs_delta) * stride;
                let src_end = y_end * stride;
                let dst_start = y_start * stride;
                self.pixels.copy_within(src_start..src_end, dst_start);
            } else {
                for row in y_start..(y_end - abs_delta) {
                    let src_off = (row + abs_delta) * stride + x_start;
                    let dst_off = row * stride + x_start;
                    self.pixels.copy_within(src_off..src_off + rect_w, dst_off);
                }
            }
            self.fill_span(
                x_start as u32,
                (y_end - abs_delta) as u32,
                rect_w as u32,
                abs_delta as u32,
                fill_color,
            );
        }
    }

    /// Optimized vertical row shift in memory using `copy_within`.
    pub fn scroll_region_up(
        &mut self,
        top_px: u32,
        bottom_px: u32,
        lines_px: u32,
        fill_color: u32,
    ) {
        if top_px >= bottom_px || lines_px == 0 || bottom_px > self.height {
            return;
        }

        let stride = self.stride;
        let dst_start = (top_px as usize) * stride;
        let src_start = (top_px.saturating_add(lines_px).min(bottom_px) as usize) * stride;
        let src_end = (bottom_px as usize) * stride;

        if src_start < src_end && src_end <= self.pixels.len() {
            self.pixels.copy_within(src_start..src_end, dst_start);
        }

        // Fill newly exposed rows at the bottom
        let fill_start = (bottom_px.saturating_sub(lines_px).max(top_px) as usize) * stride;
        let fill_end = (bottom_px as usize) * stride;
        if fill_start < fill_end && fill_end <= self.pixels.len() {
            self.pixels[fill_start..fill_end].fill(fill_color);
        }
    }

    /// Optimized vertical row shift down in memory using `copy_within`.
    pub fn scroll_region_down(
        &mut self,
        top_px: u32,
        bottom_px: u32,
        lines_px: u32,
        fill_color: u32,
    ) {
        if top_px >= bottom_px || lines_px == 0 || bottom_px > self.height {
            return;
        }

        let stride = self.stride;
        let src_start = (top_px as usize) * stride;
        let src_end = (bottom_px.saturating_sub(lines_px).max(top_px) as usize) * stride;
        let dst_start = (top_px.saturating_add(lines_px).min(bottom_px) as usize) * stride;

        if src_start < src_end
            && dst_start + (src_end - src_start) <= self.pixels.len()
        {
            self.pixels.copy_within(src_start..src_end, dst_start);
        }

        // Fill newly exposed rows at the top
        let fill_start = (top_px as usize) * stride;
        let fill_end = (top_px.saturating_add(lines_px).min(bottom_px) as usize) * stride;
        if fill_start < fill_end && fill_end <= self.pixels.len() {
            self.pixels[fill_start..fill_end].fill(fill_color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_framebuffer_allocation_and_fill() {
        let mut fb = Framebuffer::new(10, 10);
        assert_eq!(fb.pixels.len(), 100);

        fb.fill_span(2, 2, 4, 3, 0xFF00FF);
        // Check (2,2) to (5,4)
        for y in 2..5 {
            for x in 2..6 {
                assert_eq!(fb.pixels[y * 10 + x], 0xFF00FF);
            }
        }
        // Outside should be 0
        assert_eq!(fb.pixels[0], 0);
        assert_eq!(fb.pixels[2 * 10 + 1], 0);
        assert_eq!(fb.pixels[2 * 10 + 6], 0);
    }

    #[test]
    fn test_framebuffer_scroll_up() {
        let mut fb = Framebuffer::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                fb.pixels[y * 4 + x] = (y as u32) + 1;
            }
        }
        // Scroll up by 1 line
        fb.scroll_region_up(0, 4, 1, 0x99);
        // Row 0 should now have row 1's content (2)
        assert_eq!(fb.pixels[0], 2);
        // Row 1 should have row 2's content (3)
        assert_eq!(fb.pixels[4], 3);
        // Row 2 should have row 3's content (4)
        assert_eq!(fb.pixels[8], 4);
        // Row 3 should have fill color (0x99)
        assert_eq!(fb.pixels[12], 0x99);
    }

    #[test]
    fn test_framebuffer_scroll_down() {
        let mut fb = Framebuffer::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                fb.pixels[y * 4 + x] = (y as u32) + 1;
            }
        }
        // Scroll down by 1 line
        fb.scroll_region_down(0, 4, 1, 0x99);
        // Row 0 should have fill color (0x99)
        assert_eq!(fb.pixels[0], 0x99);
        // Row 1 should have old row 0's content (1)
        assert_eq!(fb.pixels[4], 1);
        // Row 2 should have old row 1's content (2)
        assert_eq!(fb.pixels[8], 2);
        // Row 3 should have old row 2's content (3)
        assert_eq!(fb.pixels[12], 3);
    }

    #[test]
    fn test_framebuffer_clamps_extreme_dimensions_without_panic_or_oom() {
        let mut fb = Framebuffer::new(u32::MAX, 1);
        assert_eq!(fb.width, MAX_FRAMEBUFFER_DIMENSION);
        assert_eq!(fb.height, 1);

        fb.resize(MAX_FRAMEBUFFER_DIMENSION, MAX_FRAMEBUFFER_DIMENSION);
        assert!(fb.pixels.len() * std::mem::size_of::<u32>() <= MAX_FRAMEBUFFER_BYTES);

        // Extreme coordinates / lengths must not overflow u32
        fb.fill_span(1, 1, u32::MAX, u32::MAX, 0x123456);
        fb.scroll_region_up(0, 10, u32::MAX, 0);
        fb.scroll_region_down(0, 10, u32::MAX, 0);
        fb.scroll_rect_vertical(0, 0, u32::MAX, u32::MAX, i32::MAX, 0);
    }

    #[test]
    fn test_framebuffer_scroll_rect_vertical_full_and_subrect() {
        // 8x6 framebuffer with distinct sentinel outside sub-rect (x: 2..6, y: 1..5)
        let mut fb = Framebuffer::new(8, 6);
        fb.clear(0xAAAAAAAA);
        for row in 0..4u32 {
            fb.fill_span(2, 1 + row, 4, 1, row + 1);
        }

        // Shift sub-rect DOWN by 1px (content moves down, top row filled with 0x99)
        fb.scroll_rect_vertical(2, 1, 4, 4, 1, 0x99);
        assert_eq!(fb.pixels[1 * 8 + 2], 0x99);
        assert_eq!(fb.pixels[2 * 8 + 2], 1);
        assert_eq!(fb.pixels[3 * 8 + 2], 2);
        assert_eq!(fb.pixels[4 * 8 + 2], 3);
        // Outside sub-rect remains untouched
        assert_eq!(fb.pixels[1 * 8 + 1], 0xAAAAAAAA);
        assert_eq!(fb.pixels[1 * 8 + 6], 0xAAAAAAAA);
        assert_eq!(fb.pixels[5 * 8 + 2], 0xAAAAAAAA);

        // Shift sub-rect UP by 2px (content moves up, bottom 2 rows filled with 0x77)
        fb.scroll_rect_vertical(2, 1, 4, 4, -2, 0x77);
        assert_eq!(fb.pixels[1 * 8 + 2], 2);
        assert_eq!(fb.pixels[2 * 8 + 2], 3);
        assert_eq!(fb.pixels[3 * 8 + 2], 0x77);
        assert_eq!(fb.pixels[4 * 8 + 2], 0x77);
        assert_eq!(fb.pixels[0], 0xAAAAAAAA);
    }
}
