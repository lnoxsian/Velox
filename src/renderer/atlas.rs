/// High-performance memory storage for CPU glyph alpha masks and color bitmaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphRef {
    pub offset: u32,
    pub width: u16,
    pub height: u16,
    pub is_color: bool,
    pub width_mult: u8,
    pub left_bleed: u8,
    pub allow_overhang: bool,
}

pub const DEFAULT_ALPHA_CAPACITY: usize = 32 * 1024; // 32 KB initial capacity
pub const DEFAULT_COLOR_CAPACITY: usize = 0; // 0 KB initial capacity (allocated only on first emoji)
pub const MAX_RETAINED_ALPHA_CAPACITY: usize = 64 * 1024; // 64 KB threshold
pub const MAX_RETAINED_COLOR_CAPACITY: usize = 32 * 1024; // 128 KB (32k u32) threshold
pub const MAX_ATLAS_BYTES: usize = 2 * 1024 * 1024; // 2 MB memory ceiling

#[derive(Debug, Clone, Default)]
pub struct GlyphAtlas {
    /// Contiguous buffer of 8-bit alpha masks for monochrome glyphs
    pub alpha_pixels: Vec<u8>,
    /// Contiguous buffer of 32-bit `0x00RRGGBB` pixels for color glyphs / emojis
    pub color_pixels: Vec<u32>,
}

impl GlyphAtlas {
    pub fn new() -> Self {
        Self {
            alpha_pixels: Vec::with_capacity(DEFAULT_ALPHA_CAPACITY),
            color_pixels: Vec::with_capacity(DEFAULT_COLOR_CAPACITY),
        }
    }

    pub fn with_capacity(alpha_capacity: usize, color_capacity: usize) -> Self {
        Self {
            alpha_pixels: Vec::with_capacity(alpha_capacity),
            color_pixels: Vec::with_capacity(color_capacity),
        }
    }

    /// Clear length while retaining allocated capacity for fast frame reuse.
    pub fn clear(&mut self) {
        self.alpha_pixels.clear();
        self.color_pixels.clear();
    }

    /// Clear length and release excessive memory back to the allocator.
    pub fn clear_and_release(&mut self) {
        if self.alpha_pixels.capacity() > MAX_RETAINED_ALPHA_CAPACITY {
            self.alpha_pixels = Vec::with_capacity(DEFAULT_ALPHA_CAPACITY);
        } else {
            self.alpha_pixels.clear();
            self.alpha_pixels.shrink_to_fit();
        }

        if self.color_pixels.capacity() > MAX_RETAINED_COLOR_CAPACITY {
            self.color_pixels = Vec::with_capacity(DEFAULT_COLOR_CAPACITY);
        } else {
            self.color_pixels.clear();
            self.color_pixels.shrink_to_fit();
        }
    }

    /// Total memory used in bytes by the resident pixel buffers.
    #[inline(always)]
    pub fn total_bytes(&self) -> usize {
        self.alpha_pixels.len() + (self.color_pixels.len() * 4)
    }

    /// Total capacity in bytes allocated on the heap.
    #[inline(always)]
    pub fn total_capacity_bytes(&self) -> usize {
        self.alpha_pixels.capacity() + (self.color_pixels.capacity() * 4)
    }

    /// Check if atlas has reached the memory ceiling.
    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.total_bytes() >= MAX_ATLAS_BYTES
    }

    /// Insert an 8-bit alpha mask into the contiguous atlas buffer.
    pub fn insert_alpha(
        &mut self,
        width: u16,
        height: u16,
        width_mult: u8,
        data: &[u8],
    ) -> GlyphRef {
        self.insert_alpha_with_meta(width, height, width_mult, 0, false, data)
    }

    /// Insert an 8-bit alpha mask with horizontal overhang metadata into the atlas buffer.
    pub fn insert_alpha_with_meta(
        &mut self,
        width: u16,
        height: u16,
        width_mult: u8,
        left_bleed: u8,
        allow_overhang: bool,
        data: &[u8],
    ) -> GlyphRef {
        let expected = (width as usize).saturating_mul(height as usize);
        if data.len() < expected || self.alpha_pixels.len() > u32::MAX as usize {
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
        let offset = self.alpha_pixels.len() as u32;
        self.alpha_pixels.extend_from_slice(&data[..expected]);
        GlyphRef {
            offset,
            width,
            height,
            is_color: false,
            width_mult,
            left_bleed,
            allow_overhang,
        }
    }

    /// Insert a 32-bit color bitmap (emoji) into the color atlas buffer.
    pub fn insert_color(
        &mut self,
        width: u16,
        height: u16,
        width_mult: u8,
        data: &[u32],
    ) -> GlyphRef {
        let expected = (width as usize).saturating_mul(height as usize);
        if data.len() < expected || self.color_pixels.len() > u32::MAX as usize {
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
        let offset = self.color_pixels.len() as u32;
        self.color_pixels.extend_from_slice(&data[..expected]);
        GlyphRef {
            offset,
            width,
            height,
            is_color: true,
            width_mult,
            left_bleed: 0,
            allow_overhang: false,
        }
    }

    #[inline(always)]
    pub fn get_alpha(&self, glyph: &GlyphRef) -> &[u8] {
        let start = glyph.offset as usize;
        let len = (glyph.width as usize).saturating_mul(glyph.height as usize);
        if start.saturating_add(len) <= self.alpha_pixels.len() {
            &self.alpha_pixels[start..start + len]
        } else {
            &[]
        }
    }

    #[inline(always)]
    pub fn get_color(&self, glyph: &GlyphRef) -> &[u32] {
        let start = glyph.offset as usize;
        let len = (glyph.width as usize).saturating_mul(glyph.height as usize);
        if start.saturating_add(len) <= self.color_pixels.len() {
            &self.color_pixels[start..start + len]
        } else {
            &[]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glyph_atlas_insertion_and_retrieval() {
        let mut atlas = GlyphAtlas::new();
        let mask = vec![0xFF, 0x80, 0x40, 0x00];
        let g_ref = atlas.insert_alpha(2, 2, 1, &mask);
        assert_eq!(atlas.get_alpha(&g_ref), &mask[..]);

        let color_data = vec![0xFF0000, 0x00FF00, 0x0000FF, 0xFFFFFF];
        let color_ref = atlas.insert_color(2, 2, 1, &color_data);
        assert_eq!(atlas.get_color(&color_ref), &color_data[..]);
    }

    #[test]
    fn test_glyph_atlas_clear_and_release() {
        let mut atlas = GlyphAtlas::new();
        // Allocate past threshold using dimensions that fit in u16 without wrapping
        let width: u16 = 64;
        let height: u16 = ((MAX_RETAINED_ALPHA_CAPACITY + 1024) / width as usize) as u16;
        let large_mask = vec![0xAA; (width as usize) * (height as usize)];
        let _ = atlas.insert_alpha(width, height, 1, &large_mask);
        assert!(atlas.alpha_pixels.capacity() > MAX_RETAINED_ALPHA_CAPACITY);

        atlas.clear_and_release();
        assert_eq!(atlas.alpha_pixels.len(), 0);
        assert!(atlas.alpha_pixels.capacity() <= DEFAULT_ALPHA_CAPACITY);
    }
}
