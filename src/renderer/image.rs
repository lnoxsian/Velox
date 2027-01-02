//! Drawing of Kitty graphics placements.
//!
//! Images are drawn one text row at a time, as part of repainting that row. Partial redraws,
//! framebuffer scrolling and smooth scrolling therefore treat image pixels exactly like text.

use super::framebuffer::Framebuffer;
use crate::graphics::ImageData;
use crate::graphics::scale::scale_image;
use crate::graphics::store::{Placement, SourceRect};
use crate::screen::grid::Grid;
use smallvec::SmallVec;
use std::ops::Range;
use std::sync::{Arc, Weak};

/// Maximum bytes of scaled image copies kept between frames.
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Scaled copies above this many pixels are sampled while drawing instead of being cached.
const MAX_CACHED_PIXELS: u64 = 8 * 1024 * 1024;
/// Images below this z-index are drawn underneath non-default cell backgrounds.
const BELOW_BACKGROUND_Z: i32 = i32::MIN / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    BelowBackground,
    BelowText,
    AboveText,
}

impl Layer {
    fn of(z_index: i32) -> Self {
        if z_index >= 0 {
            Self::AboveText
        } else if z_index >= BELOW_BACKGROUND_Z {
            Self::BelowText
        } else {
            Self::BelowBackground
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScaleKey {
    image: u64,
    src: SourceRect,
    width: u32,
    height: u32,
}

struct ScaledImage {
    key: ScaleKey,
    source: Weak<ImageData>,
    pixels: Arc<[u32]>,
}

/// Least-recently-used cache of scaled images.
#[derive(Default)]
pub struct ScaledImageCache {
    /// Least recently used first.
    entries: Vec<ScaledImage>,
}

impl ScaledImageCache {
    pub fn clear(&mut self) {
        self.entries = Vec::new();
    }

    /// Drops scaled copies of images that no longer exist.
    fn drop_freed(&mut self) {
        self.entries.retain(|e| e.source.strong_count() > 0);
        if self.entries.is_empty() {
            self.clear();
        }
    }

    fn get(&mut self, image: &Arc<ImageData>, src: SourceRect, width: u32, height: u32) -> Arc<[u32]> {
        let key = ScaleKey { image: image.uid, src, width, height };
        if let Some(i) = self.entries.iter().rposition(|e| e.key == key) {
            self.entries[i..].rotate_left(1);
            return Arc::clone(&self.entries[self.entries.len() - 1].pixels);
        }
        let pixels: Arc<[u32]> = scale_image(image, src, width, height).into();
        let mut bytes = size_of_val(&*pixels)
            + self.entries.iter().map(|e| size_of_val(&*e.pixels)).sum::<usize>();
        while bytes > MAX_CACHE_BYTES && !self.entries.is_empty() {
            bytes -= size_of_val(&*self.entries.remove(0).pixels);
        }
        self.entries.push(ScaledImage {
            key,
            source: Arc::downgrade(image),
            pixels: Arc::clone(&pixels),
        });
        pixels
    }
}

enum Pixels {
    /// Shown at its natural size, straight from the image.
    Native(Arc<ImageData>, SourceRect),
    Scaled(Arc<[u32]>),
    /// Too large to cache: nearest-neighbour sampling of the visible part only.
    Sampled(Arc<ImageData>, SourceRect),
}

/// Position of a pane's text area on screen.
pub struct PaneView {
    pub x: u32,
    /// Framebuffer y of the first displayed row, including the smooth-scroll offset.
    pub y: i64,
    pub max_x: u32,
    /// Absolute row displayed first.
    pub first_row: i64,
    /// Framebuffer rows being repainted.
    pub clip: Range<i32>,
    pub cell_w: u32,
    pub cell_h: u32,
    pub dim: f32,
}

struct VisibleImage {
    pixels: Pixels,
    opaque: bool,
    layer: Layer,
    x: u32,
    /// Framebuffer y of the image's first pixel row; may be off screen.
    y: i64,
    width: u32,
    height: u32,
    /// Columns that fit in the pane.
    draw_width: usize,
    /// Framebuffer rows the image may touch.
    clip: Range<i64>,
}

/// The images of one pane that intersect the area being repainted, in drawing order.
pub struct PaneImages {
    images: SmallVec<[VisibleImage; 2]>,
    /// Brightness multiplier out of 256.
    brightness: u32,
}

impl PaneImages {
    pub fn prepare(grid: &Grid, cache: &mut ScaledImageCache, view: PaneView) -> Self {
        // Runs on every repaint, so clearing the screen releases the memory straight away.
        cache.drop_freed();
        let mut images = SmallVec::new();
        if let Some(store) = &grid.graphics {
            for placement in store.placements() {
                let rows = store.rows(placement);
                let y_of = |row: i64| view.y + (row - view.first_row) * i64::from(view.cell_h);
                let clip = y_of(rows.start).max(i64::from(view.clip.start))
                    ..y_of(rows.end).min(i64::from(view.clip.end));
                if !clip.is_empty() {
                    let top = y_of(store.top_row(placement));
                    images.extend(VisibleImage::new(placement, cache, &view, top, clip));
                }
            }
        }
        Self {
            images,
            // Same rounding as `Color::dim`.
            brightness: ((1.0 - view.dim.clamp(0.0, 1.0)) * 256.0).round() as u32,
        }
    }

    /// Draws the part of each image in `layer` that falls on framebuffer rows `rows`.
    #[inline]
    pub fn draw(&self, fb: &mut Framebuffer, layer: Layer, rows: Range<i32>) {
        for image in &self.images {
            if image.layer == layer {
                image.draw(fb, i64::from(rows.start)..i64::from(rows.end), self.brightness);
            }
        }
    }
}

impl VisibleImage {
    fn new(
        placement: &Placement,
        cache: &mut ScaledImageCache,
        view: &PaneView,
        top: i64,
        clip: Range<i64>,
    ) -> Option<Self> {
        let g = &placement.geometry;
        // Keep covering the same cells when the font size has changed since placement.
        let rescale = |px: u32, now: u32, then: u32| {
            if now == then {
                return px;
            }
            let value = (u64::from(px) * u64::from(now) + u64::from(then) / 2) / u64::from(then);
            value.min(u64::from(u32::MAX)) as u32
        };
        let width = rescale(g.width, view.cell_w, g.cell_w).max(1);
        let height = rescale(g.height, view.cell_h, g.cell_h).max(1);
        let x = u32::try_from(placement.col)
            .ok()?
            .checked_mul(view.cell_w)?
            .checked_add(view.x)?
            .checked_add(rescale(g.x_offset, view.cell_w, g.cell_w))?;
        let draw_width = view.max_x.checked_sub(x)?.min(width) as usize;
        if draw_width == 0 {
            return None;
        }

        let image = &placement.image;
        let pixels = if (width, height) == (g.src.w, g.src.h) {
            Pixels::Native(Arc::clone(image), g.src)
        } else if u64::from(width) * u64::from(height) <= MAX_CACHED_PIXELS {
            Pixels::Scaled(cache.get(image, g.src, width, height))
        } else {
            Pixels::Sampled(Arc::clone(image), g.src)
        };
        Some(Self {
            pixels,
            opaque: image.opaque,
            layer: Layer::of(placement.z_index),
            x,
            y: top + i64::from(rescale(g.y_offset, view.cell_h, g.cell_h)),
            width,
            height,
            draw_width,
            clip,
        })
    }

    fn draw(&self, fb: &mut Framebuffer, rows: Range<i64>, brightness: u32) {
        let start = rows.start.max(self.clip.start).max(self.y).max(0);
        let end = rows
            .end
            .min(self.clip.end)
            .min(self.y + i64::from(self.height))
            .min(i64::from(fb.height));
        let x = self.x as usize;
        for y in start..end {
            let row = (y - self.y) as usize;
            let offset = y as usize * fb.stride + x;
            let Some(dst) = fb.pixels.get_mut(offset..offset + self.draw_width) else {
                return;
            };
            match &self.pixels {
                Pixels::Native(image, src) => {
                    let first = (src.y as usize + row) * image.width as usize + src.x as usize;
                    let line = &image.pixels[first..first + self.draw_width];
                    composite(dst, line, self.opaque, brightness);
                }
                Pixels::Scaled(pixels) => {
                    let first = row * self.width as usize;
                    let line = &pixels[first..first + self.draw_width];
                    composite(dst, line, self.opaque, brightness);
                }
                Pixels::Sampled(image, src) => {
                    let sample = |i: usize, size: u32, scaled: u32| {
                        (i as u64 * u64::from(size) / u64::from(scaled)) as usize
                    };
                    let src_row = src.y as usize + sample(row, src.h, self.height);
                    let first = src_row * image.width as usize + src.x as usize;
                    let line = &image.pixels[first..first + src.w as usize];
                    for (i, pixel) in dst.iter_mut().enumerate() {
                        let source = line[sample(i, src.w, self.width)];
                        *pixel = blend(*pixel, attenuate(source, brightness));
                    }
                }
            }
        }
    }
}

fn composite(dst: &mut [u32], src: &[u32], opaque: bool, brightness: u32) {
    if opaque && brightness == 256 {
        dst.copy_from_slice(src);
    } else {
        for (dst, &src) in dst.iter_mut().zip(src) {
            *dst = blend(*dst, attenuate(src, brightness));
        }
    }
}

/// Scales the colour channels by `brightness / 256`, leaving alpha alone.
#[inline(always)]
fn attenuate(pixel: u32, brightness: u32) -> u32 {
    let rb = (((pixel & 0x00FF_00FF) * brightness) >> 8) & 0x00FF_00FF;
    let g = (((pixel & 0x0000_FF00) * brightness) >> 8) & 0x0000_FF00;
    (pixel & 0xFF00_0000) | rb | g
}

/// Premultiplied source-over, two channels at a time.
#[inline(always)]
fn blend(dst: u32, src: u32) -> u32 {
    let inverse = 255 - (src >> 24);
    let scale = |channels: u32| {
        let t = channels * inverse + 0x0080_0080;
        ((t + ((t >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
    };
    src + (scale(dst & 0x00FF_00FF) | (scale((dst >> 8) & 0x00FF_00FF) << 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_matches_reference_for_all_alphas() {
        for a in 0..=255u32 {
            for d in [0u32, 1, 127, 128, 254, 255] {
                let src = (a << 24) | (a << 16) | ((a / 2) << 8);
                let dst = 0xFF00_0000 | (d << 16) | (d << 8) | d;
                let over = |s: u32| s + (d * (255 - a) + 127) / 255;
                let expected = 0xFF00_0000 | (over(a) << 16) | (over(a / 2) << 8) | over(0);
                assert_eq!(blend(dst, src), expected, "alpha {a} dst {d}");
            }
        }
    }

    #[test]
    fn attenuation_keeps_alpha() {
        assert_eq!(attenuate(0xFF804020, 256), 0xFF804020);
        assert_eq!(attenuate(0x80804020, 128), 0x80402010);
        assert_eq!(attenuate(0xFFFFFFFF, 0), 0xFF000000);
    }

    #[test]
    fn cache_is_bounded_and_drops_freed_images() {
        let mut cache = ScaledImageCache::default();
        let src = SourceRect { x: 0, y: 0, w: 1, h: 1 };
        let image = Arc::new(ImageData::new(1, 1, vec![0xFF00FF00]));
        for i in 0..6 {
            cache.get(&image, src, 2000 + i, 2000); // ~16 MB each
            let bytes: usize = cache.entries.iter().map(|e| size_of_val(&*e.pixels)).sum();
            assert!(bytes <= MAX_CACHE_BYTES);
        }
        let other = Arc::new(ImageData::new(1, 1, vec![0xFF00FF00]));
        cache.get(&other, src, 2, 2);
        drop(image);
        cache.drop_freed();
        assert_eq!(cache.entries.len(), 1);
        drop(other);
        cache.drop_freed();
        assert!(cache.entries.is_empty());
    }
}
