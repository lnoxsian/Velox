//! Static picture behind the contents of every pane.
//!
//! The picture is prepared as one layer per pane size, so clearing a part of a pane to the default
//! background only blends a few rows of pixels. Loading and scaling happen on the image thread;
//! until they are done the plain background or a rough version is shown.

use super::framebuffer::Framebuffer;
use crate::config::config::{BackgroundAlign, BackgroundImageMode, Config};
use crate::graphics::command::PixelFormat;
use crate::graphics::decode::decode_image;
use crate::graphics::scale::scale_image;
use crate::graphics::store::SourceRect;
use crate::graphics::worker::{self, Task};
use crate::graphics::{ImageData, MAX_IMAGE_BYTES};
use smallvec::SmallVec;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

/// Tells whether a file was replaced: its size and modification time.
type Stamp = Option<(u64, Option<SystemTime>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Source {
    path: PathBuf,
    stamp: Stamp,
}

/// How to show the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Style {
    /// Opacity of the picture over the background colour.
    strength: u8,
    mode: BackgroundImageMode,
    /// Horizontal and vertical alignment.
    align: (BackgroundAlign, BackgroundAlign),
}

/// Which picture to show and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundSettings {
    source: Source,
    style: Style,
}

impl BackgroundSettings {
    /// `darkness` tells how strongly the background colour covers the picture.
    pub fn new(
        path: impl Into<PathBuf>,
        darkness: f32,
        mode: BackgroundImageMode,
        align: (BackgroundAlign, BackgroundAlign),
    ) -> Self {
        let path = path.into();
        let stamp = std::fs::metadata(&path).ok().map(|m| (m.len(), m.modified().ok()));
        let strength = ((1.0 - darkness.clamp(0.0, 1.0)) * 255.0).round() as u8;
        Self { source: Source { path, stamp }, style: Style { strength, mode, align } }
    }

    pub fn from_config(config: &Config) -> Option<Self> {
        Some(Self::new(
            config.background_image()?,
            config.background_darkness(),
            config.background_image_mode(),
            config.background_image_align(),
        ))
    }
}

/// A rectangle of the framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Everything the pixels of a layer depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayerKey {
    image: u64,
    width: u32,
    height: u32,
    style: Style,
    /// Window opacity.
    alpha: u8,
}

struct Layer {
    key: LayerKey,
    /// Picture colours, already multiplied by strength and window opacity. The top byte is how much
    /// of the background colour the pixel covers, not its alpha.
    pixels: Vec<u32>,
    /// Sampled roughly, and still to be replaced by properly scaled pixels.
    rough: bool,
    scaling: Option<Task<Vec<u32>>>,
}

#[derive(Default)]
pub struct BackgroundImage {
    settings: Option<BackgroundSettings>,
    image: Option<Arc<ImageData>>,
    loading: Option<Task<Option<Arc<ImageData>>>>,
    /// Most recently used last. Panes of the same size share a layer.
    layers: Vec<Layer>,
    /// Layers of the panes drawn last, in their order.
    shown: SmallVec<[LayerKey; 4]>,
}

impl BackgroundImage {
    /// Changes the picture. The old one stays until the new one is loaded. Returns whether
    /// anything changed.
    pub fn set(&mut self, settings: Option<BackgroundSettings>) -> bool {
        if settings == self.settings {
            return false;
        }
        let same_source = match (&settings, &self.settings) {
            (Some(new), Some(old)) => new.source == old.source,
            _ => false,
        };
        self.settings = settings;
        if same_source {
            return true;
        }
        self.loading = None;
        let Some(settings) = &self.settings else {
            self.image = None;
            return true;
        };
        if let Some(image) = shared_image(&settings.source) {
            self.image = Some(image);
            return true;
        }
        let source = settings.source.clone();
        let bytes = source.stamp.map_or(0, |(len, _)| len.min(MAX_IMAGE_BYTES as u64)) as usize;
        let mut task = Task::new(bytes, move || load(&source));
        if task.enqueue() {
            self.loading = Some(task);
        } else {
            self.image = task.wait();
        }
        true
    }

    pub fn is_busy(&self) -> bool {
        self.loading.is_some() || self.layers.iter().any(|layer| layer.scaling.is_some())
    }

    /// Takes over finished background work. Returns whether the window has to be repainted.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some(image) = self.loading.as_ref().and_then(Task::try_take) {
            self.loading = None;
            self.image = image;
            changed = true;
        }
        for layer in &mut self.layers {
            if let Some(pixels) = layer.scaling.as_ref().and_then(Task::try_take) {
                layer.scaling = None;
                layer.pixels = pixels;
                layer.rough = false;
                changed |= self.shown.contains(&layer.key);
            }
        }
        // The queue may have been full earlier.
        self.start_scaling();
        changed
    }

    /// Drops the layers that are not shown at the moment.
    pub fn release_memory(&mut self) {
        self.layers.retain(|layer| self.shown.contains(&layer.key));
    }

    /// Makes layers for the given panes. Returns whether any pane looks different now, in which
    /// case everything has to be repainted.
    pub fn prepare(&mut self, panes: impl Iterator<Item = Area>, opacity: f32) -> bool {
        let (Some(image), Some(settings)) = (&self.image, &self.settings) else {
            self.layers = Vec::new();
            return !std::mem::take(&mut self.shown).is_empty();
        };
        let shown: SmallVec<[LayerKey; 4]> = panes
            .filter(|area| area.width > 0 && area.height > 0)
            .map(|area| LayerKey {
                image: image.uid,
                width: area.width,
                height: area.height,
                style: settings.style,
                alpha: (opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
            })
            .collect();
        if shown == self.shown {
            return false;
        }
        self.shown = shown;

        // Keep a few others for switching between tabs, but no more than the panes need.
        let size = |key: &LayerKey| key.width as usize * key.height as usize;
        let mut spare: usize = self.shown.iter().map(size).sum();
        let (shown, style) = (&self.shown, settings.style);
        let mut keep: Vec<bool> = self
            .layers
            .iter()
            .rev()
            .map(|layer| {
                let key = &layer.key;
                if shown.contains(key) {
                    return true;
                }
                let usable = key.image == image.uid && key.style == style && !layer.rough;
                let fits = usable && size(key) <= spare;
                if fits {
                    spare -= size(key);
                }
                fits
            })
            .collect();
        self.layers.retain(|_| keep.pop().unwrap_or(false));

        for &key in &self.shown {
            let layer = match self.layers.iter().position(|layer| layer.key == key) {
                Some(index) => self.layers.remove(index),
                None => Layer::new(image, key),
            };
            self.layers.push(layer);
        }
        self.start_scaling();
        true
    }

    fn start_scaling(&mut self) {
        let Some(image) = &self.image else {
            return;
        };
        for layer in &mut self.layers {
            // Other images are about to be replaced by `prepare`.
            if !layer.rough || layer.scaling.is_some() || layer.key.image != image.uid {
                continue;
            }
            let (image, key) = (Arc::clone(image), layer.key);
            let bytes = size_of_val(&*layer.pixels);
            let mut task = Task::new(bytes, move || build_layer(&image, key, scale_image));
            if !task.enqueue() {
                return;
            }
            layer.scaling = Some(task);
        }
    }

    /// What is behind the pane at `area`, as last given to [`Self::prepare`].
    pub fn behind(&self, area: Area) -> Backdrop<'_> {
        let pixels = self
            .shown
            .iter()
            .find(|key| (key.width, key.height) == (area.width, area.height))
            .and_then(|key| self.layers.iter().find(|layer| layer.key == *key))
            .map(|layer| layer.pixels.as_slice());
        Backdrop { area, pixels }
    }
}

impl Layer {
    fn new(image: &ImageData, key: LayerKey) -> Self {
        let place = Placement::new(image, key);
        let pixels = |w: u32, h: u32| u64::from(w) * u64::from(h);
        let work = pixels(place.src.w, place.src.h) + pixels(place.width, place.height);
        let rough = !place.is_native() && worker::is_worthwhile(work);
        let scale = if rough || place.is_native() { sample_image } else { scale_image };
        Self { key, pixels: build_layer(image, key, scale), rough, scaling: None }
    }
}

/// Background of one pane.
pub struct Backdrop<'a> {
    area: Area,
    pixels: Option<&'a [u32]>,
}

impl Backdrop<'_> {
    /// Whether there is a picture to draw at the moment.
    #[inline]
    pub fn is_visible(&self) -> bool {
        self.pixels.is_some()
    }

    /// Fills a rectangle with the background colour `bg` (premultiplied) and the picture over it.
    /// The result has the alpha of `bg` everywhere.
    #[inline]
    pub fn fill(&self, fb: &mut Framebuffer, x: u32, y: u32, w: u32, h: u32, bg: u32) {
        match self.pixels {
            Some(pixels) => self.fill_picture(fb, pixels, x, y, w, h, bg),
            None => fb.fill_span(x, y, w, h, bg),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_picture(
        &self,
        fb: &mut Framebuffer,
        pixels: &[u32],
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        bg: u32,
    ) {
        // Areas lie inside the framebuffer.
        let area = self.area;
        let clip = |from: u32, size: u32, start: u32, len: u32| {
            let end = from.saturating_add(size).min(start + len);
            (from.max(start).min(end) as usize, end as usize)
        };
        let (x0, x1) = clip(x, w, area.x, area.width);
        let (y0, y1) = clip(y, h, area.y, area.height);
        let (left, top, width) = (area.x as usize, area.y as usize, area.width as usize);
        if x0 >= x1 {
            return;
        }
        for row in y0..y1 {
            let source = (row - top) * width;
            let source = &pixels[source + x0 - left..source + x1 - left];
            let target = &mut fb.pixels[row * fb.stride + x0..row * fb.stride + x1];
            for (pixel, &picture) in target.iter_mut().zip(source) {
                *pixel = over_background(picture, bg);
            }
        }
    }
}

/// Multiplies two 8-bit channels (`0x00XX00XX`) by `factor / 255`, rounding down. Because nothing
/// is ever rounded up, sums of picture and background cannot exceed the window's alpha.
#[inline(always)]
fn scale_channels(channels: u32, factor: u32) -> u32 {
    let t = channels * factor;
    ((t + 0x0001_0001 + ((t >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
}

#[inline(always)]
fn over_background(picture: u32, bg: u32) -> u32 {
    let uncovered = 255 - (picture >> 24);
    let rb = scale_channels(bg & 0x00FF_00FF, uncovered);
    let g = scale_channels((bg >> 8) & 0x0000_00FF, uncovered) << 8;
    (bg & 0xFF00_0000) | ((picture & 0x00FF_FFFF) + (rb | g))
}

/// Turns a premultiplied image pixel into a layer pixel.
#[inline(always)]
fn layer_pixel(pixel: u32, strength: u8, alpha: u8) -> u32 {
    let strength = u32::from(strength);
    let alpha = u32::from(alpha);
    let ag = scale_channels((pixel >> 8) & 0x00FF_00FF, strength);
    let rb = scale_channels(pixel & 0x00FF_00FF, strength);
    let g = scale_channels(ag & 0x0000_00FF, alpha);
    let rb = scale_channels(rb, alpha);
    ((ag & 0x00FF_0000) << 8) | (g << 8) | rb
}

/// Where the picture goes within a pane. Not used for tiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placement {
    src: SourceRect,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Placement {
    fn new(image: &ImageData, key: LayerKey) -> Self {
        let (pane_w, pane_h) = (key.width, key.height);
        let (align_x, align_y) = key.style.align;
        let whole = SourceRect { x: 0, y: 0, w: image.width, h: image.height };
        let full = Self { src: whole, x: 0, y: 0, width: pane_w, height: pane_h };
        match key.style.mode {
            BackgroundImageMode::StretchAndFill => full,
            BackgroundImageMode::ScaleAndCrop => {
                let (w, h) = largest_within((image.width, image.height), (pane_w, pane_h));
                let (x, y) = (align(image.width - w, align_x), align(image.height - h, align_y));
                Self { src: SourceRect { x, y, w, h }, ..full }
            }
            BackgroundImageMode::ScaleAndFit => {
                let (width, height) =
                    largest_within((pane_w, pane_h), (image.width, image.height));
                let (x, y) = (align(pane_w - width, align_x), align(pane_h - height, align_y));
                Self { src: whole, x, y, width, height }
            }
            BackgroundImageMode::Tiling => Self { width: whole.w, height: whole.h, ..full },
        }
    }

    /// Whether the picture is shown at its original size.
    fn is_native(&self) -> bool {
        (self.src.w, self.src.h) == (self.width, self.height)
    }
}

fn align(free: u32, align: BackgroundAlign) -> u32 {
    match align {
        BackgroundAlign::Start => 0,
        BackgroundAlign::Center => free / 2,
        BackgroundAlign::End => free,
    }
}

/// The largest size with the proportions of `shape` that fits into `bounds`.
fn largest_within(bounds: (u32, u32), shape: (u32, u32)) -> (u32, u32) {
    let (bw, bh) = (u64::from(bounds.0), u64::from(bounds.1));
    let (sw, sh) = (u64::from(shape.0), u64::from(shape.1));
    if bw * sh > bh * sw {
        (((bh * sw + sh / 2) / sh).clamp(1, bw) as u32, bounds.1)
    } else {
        (bounds.0, ((bw * sh + sw / 2) / sw).clamp(1, bh) as u32)
    }
}

type Scale = fn(&ImageData, SourceRect, u32, u32) -> Vec<u32>;

fn build_layer(image: &ImageData, key: LayerKey, scale: Scale) -> Vec<u32> {
    let Style { strength, mode, align } = key.style;
    let tint = |pixel: &u32| layer_pixel(*pixel, strength, key.alpha);
    let (width, height) = (key.width as usize, key.height as usize);
    if mode == BackgroundImageMode::Tiling {
        return tile_layer(image, key, align, tint);
    }
    let place = Placement::new(image, key);
    let mut picture = scale(image, place.src, place.width, place.height);
    for pixel in &mut picture {
        *pixel = tint(pixel);
    }
    if (place.width, place.height) == (key.width, key.height) {
        return picture;
    }
    // Zero leaves the background colour as it is.
    let mut layer = vec![0; width * height];
    let rows = layer.chunks_exact_mut(width).skip(place.y as usize);
    for (row, line) in rows.zip(picture.chunks_exact(place.width as usize)) {
        row[place.x as usize..][..line.len()].copy_from_slice(line);
    }
    layer
}

/// Repeats the picture in all directions, starting from the aligned copy.
fn tile_layer(
    image: &ImageData,
    key: LayerKey,
    align: (BackgroundAlign, BackgroundAlign),
    tint: impl Fn(&u32) -> u32,
) -> Vec<u32> {
    // Column or row of the picture shown first.
    let first = |pane: u32, size: u32, align: BackgroundAlign| {
        let free = i64::from(pane) - i64::from(size);
        let offset = match align {
            BackgroundAlign::Start => 0,
            BackgroundAlign::Center => free.div_euclid(2),
            BackgroundAlign::End => free,
        };
        (-offset).rem_euclid(i64::from(size)) as usize
    };
    let (image_w, image_h) = (image.width as usize, image.height as usize);
    let (width, height) = (key.width as usize, key.height as usize);
    let left = first(key.width, image.width, align.0);
    let top = first(key.height, image.height, align.1);
    let mut layer = Vec::with_capacity(width * height);
    for y in 0..height.min(image_h) {
        let line = &image.pixels[(top + y) % image_h * image_w..][..image_w];
        let start = layer.len();
        layer.extend(line[left..].iter().chain(&line[..left]).take(width).map(&tint));
        while layer.len() < start + width {
            let missing = start + width - layer.len();
            layer.extend_from_within(start..start + missing.min(layer.len() - start));
        }
    }
    while layer.len() < width * height {
        let missing = width * height - layer.len();
        layer.extend_from_within(..missing.min(layer.len()));
    }
    layer
}

/// Nearest-neighbour version of [`scale_image`], fast enough for every step of a window resize.
fn sample_image(image: &ImageData, src: SourceRect, width: u32, height: u32) -> Vec<u32> {
    let nearest = |i: u32, from: u32, to: u32| {
        ((2 * u64::from(i) + 1) * u64::from(from) / (2 * u64::from(to))) as usize
    };
    let columns: Vec<usize> = (0..width).map(|x| nearest(x, src.w, width)).collect();
    let mut out = Vec::with_capacity(width as usize * height as usize);
    for y in 0..height {
        let row = src.y as usize + nearest(y, src.h, height);
        let start = row * image.width as usize + src.x as usize;
        let line = &image.pixels[start..start + src.w as usize];
        out.extend(columns.iter().map(|&x| line[x]));
    }
    out
}

/// The picture loaded last, so that all windows use the same copy.
static SHARED: Mutex<Option<(Source, Weak<ImageData>)>> = Mutex::new(None);

fn shared_image(source: &Source) -> Option<Arc<ImageData>> {
    let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    shared.as_ref().filter(|(s, _)| s == source)?.1.upgrade()
}

fn load(source: &Source) -> Option<Arc<ImageData>> {
    // Another window may have loaded it while this one was waiting.
    if let Some(image) = shared_image(source) {
        return Some(image);
    }
    match read_png(&source.path) {
        Ok(image) => {
            let image = Arc::new(image.uncounted());
            let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            *shared = Some((source.clone(), Arc::downgrade(&image)));
            Some(image)
        }
        Err(e) => {
            log::warn!("Cannot use background image {}: {e}", source.path.display());
            None
        }
    }
}

fn read_png(path: &Path) -> Result<ImageData, String> {
    // Opening a pipe would block.
    let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("not a regular file".to_string());
    }
    if metadata.len() > MAX_IMAGE_BYTES as u64 {
        return Err("file too large".to_string());
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_IMAGE_BYTES as u64).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    decode_image(PixelFormat::Png, false, 0, 0, &data).map_err(|e| e.message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: u32, h: u32) -> ImageData {
        ImageData::new(w, h, (0..w * h).map(|i| 0xFF00_0000 | i).collect())
    }

    #[test]
    fn channels_scale_rounding_down() {
        for c in 0..=255 {
            for f in 0..=255 {
                let expected = c * f / 255;
                assert_eq!(scale_channels(c << 16 | c, f), expected << 16 | expected);
            }
        }
    }

    #[test]
    fn result_has_the_window_alpha_and_is_validly_premultiplied() {
        for alpha in [0u8, 1, 77, 128, 217, 254, 255] {
            let bg = u32::from_be_bytes([alpha, alpha, alpha / 2, 0]);
            assert_eq!(over_background(0, bg), bg, "nothing covers the background");
            for strength in [0u8, 1, 100, 254, 255] {
                for a in 0..=255u8 {
                    let pixel = u32::from_be_bytes([a, a, a / 2, 0]);
                    let out = over_background(layer_pixel(pixel, strength, alpha), bg);
                    let [oa, r, g, b] = out.to_be_bytes();
                    assert_eq!(oa, alpha);
                    assert!(r <= alpha && g <= alpha && b <= alpha);
                    assert!(u32::from(r) + 3 >= u32::from(alpha), "white stays white");
                }
            }
        }
        assert_eq!(over_background(layer_pixel(0xFF12_3456, 255, 255), 0xFFFF_FFFF), 0xFF12_3456);
    }

    use BackgroundAlign::{Center, End, Start};
    use BackgroundImageMode::*;

    fn key(
        image: &ImageData,
        size: (u32, u32),
        mode: BackgroundImageMode,
        align: BackgroundAlign,
    ) -> LayerKey {
        let style = Style { strength: 255, mode, align: (align, align) };
        LayerKey { image: image.uid, width: size.0, height: size.1, style, alpha: 255 }
    }

    /// Source and destination rectangles.
    fn place(
        image_size: (u32, u32),
        pane: (u32, u32),
        mode: BackgroundImageMode,
        align: BackgroundAlign,
    ) -> [(u32, u32, u32, u32); 2] {
        let image = image(image_size.0, image_size.1);
        let p = Placement::new(&image, key(&image, pane, mode, align));
        [(p.src.x, p.src.y, p.src.w, p.src.h), (p.x, p.y, p.width, p.height)]
    }

    #[test]
    fn modes_place_the_picture_like_terminator() {
        let pane = (100, 100);
        let all = (0, 0, 40, 10);
        assert_eq!(place((40, 10), pane, StretchAndFill, End), [all, (0, 0, 100, 100)]);
        for (align, x, y) in [(Start, 0, 0), (Center, 15, 37), (End, 30, 75)] {
            let cropped = [(x, 0, 10, 10), (0, 0, 100, 100)];
            assert_eq!(place((40, 10), pane, ScaleAndCrop, align), cropped);
            assert_eq!(place((40, 10), pane, ScaleAndFit, align), [all, (0, y, 100, 25)]);
        }
        // Extreme proportions never give empty rectangles.
        assert_eq!(place((1, 1), (5000, 1), ScaleAndCrop, End)[0], (0, 0, 1, 1));
        assert_eq!(place((5000, 1), (1, 9), ScaleAndFit, Start)[1], (0, 0, 1, 1));
    }

    #[test]
    fn fitting_leaves_the_rest_uncovered() {
        let image = ImageData::new(2, 1, vec![0xFF00_0001, 0xFF00_0002]);
        let layer = build_layer(&image, key(&image, (2, 3), ScaleAndFit, Center), sample_image);
        assert_eq!(layer, [0, 0, 0xFF00_0001, 0xFF00_0002, 0, 0]);
    }

    #[test]
    fn tiles_repeat_from_the_aligned_copy() {
        let image = image(3, 2);
        for (w, h) in [(1, 1), (2, 1), (3, 2), (7, 5), (8, 9), (20, 3)] {
            for align in [Start, Center, End] {
                let layer = build_layer(&image, key(&image, (w, h), Tiling, align), scale_image);
                let offset = |pane: u32, size: i64| match align {
                    Start => 0,
                    Center => (i64::from(pane) - size).div_euclid(2),
                    End => i64::from(pane) - size,
                };
                let expected: Vec<u32> = (0..h * w)
                    .map(|i| {
                        let x = (i64::from(i % w) - offset(w, 3)).rem_euclid(3);
                        let y = (i64::from(i / w) - offset(h, 2)).rem_euclid(2);
                        image.pixels[(y * 3 + x) as usize]
                    })
                    .collect();
                assert_eq!(layer, expected, "{w}x{h} {align:?}");
            }
        }
    }

    #[test]
    fn rough_and_final_layers_agree_on_flat_pictures() {
        let flat = ImageData::new(30, 20, vec![0x8040_2010; 600]);
        for mode in [StretchAndFill, ScaleAndFit, ScaleAndCrop, Tiling] {
            let mut key = key(&flat, (50, 70), mode, Center);
            (key.style.strength, key.alpha) = (200, 128);
            let rough = build_layer(&flat, key, sample_image);
            assert_eq!(rough, build_layer(&flat, key, scale_image));
        }
    }

    #[test]
    fn layers_are_shared_kept_for_tabs_and_bounded() {
        let settings = BackgroundSettings::new("unused", 0.5, StretchAndFill, (Center, Center));
        let mut background = BackgroundImage {
            settings: Some(settings),
            image: Some(Arc::new(image(8, 8))),
            ..Default::default()
        };
        let pane = |x, width, height| Area { x, y: 0, width, height };
        let split = [pane(0, 50, 100), pane(50, 50, 100)];
        assert!(background.prepare(split.into_iter(), 1.0));
        assert!(!background.prepare(split.into_iter(), 1.0));
        assert_eq!(background.layers.len(), 1, "equal panes share a layer");
        assert!(background.prepare([pane(0, 100, 100)].into_iter(), 1.0));
        assert_eq!(background.layers.len(), 2, "the other tab's layer is kept");
        for width in 1..100 {
            background.prepare([pane(0, width, 100)].into_iter(), 1.0);
            let pixels: usize = background.layers.iter().map(|layer| layer.pixels.len()).sum();
            assert!(pixels <= 2 * width as usize * 100);
        }
        background.release_memory();
        assert_eq!(background.layers.len(), 1);
        background.set(None);
        assert!(background.prepare(split.into_iter(), 1.0));
        assert!(background.layers.is_empty() && !background.behind(split[0]).is_visible());
    }

    #[test]
    fn fill_is_plain_without_a_picture_and_stays_inside_the_pane() {
        let area = Area { x: 2, y: 1, width: 3, height: 2 };
        let (mut a, mut b) = (Framebuffer::new(9, 7), Framebuffer::new(9, 7));
        BackgroundImage::default().behind(area).fill(&mut a, 2, 1, 20, 3, 0x8011_2233);
        b.fill_span(2, 1, 20, 3, 0x8011_2233);
        assert_eq!(a.pixels, b.pixels);

        let pixels = [0xFF00_0007; 6];
        let mut fb = Framebuffer::new(9, 7);
        Backdrop { area, pixels: Some(&pixels) }.fill(&mut fb, 0, 0, 9, 7, 0xFFFF_FFFF);
        assert_eq!(fb.pixels.iter().filter(|&&p| p == 0xFF00_0007).count(), 6);
        assert_eq!(fb.pixels.iter().filter(|&&p| p == 0).count(), 57);
    }

    #[test]
    fn unusable_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_png(dir.path()).is_err(), "a directory");
        assert!(read_png(&dir.path().join("missing.png")).is_err());
        let file = dir.path().join("bad.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\nnonsense").unwrap();
        assert!(read_png(&file).is_err());
        std::fs::File::create(&file).unwrap().set_len(MAX_IMAGE_BYTES as u64 + 1).unwrap();
        assert_eq!(read_png(&file).unwrap_err(), "file too large");
    }
}
