//! Kitty graphics protocol: command parsing, decoding, image storage, animation and scaling.
//!
//! This module knows nothing about the parser, grid or renderer. `terminal::graphics` drives it
//! from incoming APC strings and `renderer::image` draws the placements it stores.

mod animation;
pub mod base64;
pub mod command;
pub mod decode;
pub mod scale;
pub mod store;
pub mod worker;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Maximum width or height of a transmitted image in pixels.
pub const MAX_IMAGE_DIMENSION: u32 = 10_000;
/// Maximum size of a single image once decoded to 32-bit pixels.
pub const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
/// Default limits on decoded images, per screen and across all of them.
pub const DEFAULT_SCREEN_LIMIT_MB: u32 = 128;
pub const DEFAULT_TOTAL_LIMIT_MB: u32 = 256;
/// Maximum number of images retained per screen.
pub const MAX_IMAGES: usize = 4096;
/// Maximum number of frames in one animation.
pub const MAX_FRAMES: usize = 4096;
/// Maximum number of on-screen and scrollback placements per screen.
pub const MAX_PLACEMENTS: usize = 4096;
/// Maximum number of columns or rows one placement may cover.
pub const MAX_PLACEMENT_CELLS: u32 = 4096;

/// Protocol failure. The message is fixed text, so replies never echo client-supplied bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsError {
    pub code: &'static str,
    pub message: &'static str,
}

impl GraphicsError {
    pub const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }

    pub const fn invalid(message: &'static str) -> Self {
        Self::new("EINVAL", message)
    }
}

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Bytes held by every decoded image in the process, except for background pictures.
pub fn live_image_bytes() -> usize {
    LIVE_BYTES.load(Ordering::Relaxed)
}

/// Decoded, immutable image: tightly packed premultiplied `0xAARRGGBB` pixels.
#[derive(Debug)]
pub struct ImageData {
    /// Process-unique identity, used as a cache key by the renderer.
    pub uid: u64,
    pub width: u32,
    pub height: u32,
    /// True when every pixel is fully opaque, allowing plain copies instead of blending.
    pub opaque: bool,
    pub pixels: Box<[u32]>,
    /// Included in [`live_image_bytes`].
    counted: bool,
}

impl ImageData {
    pub fn new(width: u32, height: u32, pixels: Vec<u32>) -> Self {
        let opaque = pixels.iter().all(|p| p >> 24 == 0xFF);
        Self::from_parts(width, height, opaque, pixels.into_boxed_slice())
    }

    fn from_parts(width: u32, height: u32, opaque: bool, pixels: Box<[u32]>) -> Self {
        static NEXT_UID: AtomicU64 = AtomicU64::new(1);
        // The renderer relies on this.
        assert_eq!(pixels.len(), width as usize * height as usize);
        LIVE_BYTES.fetch_add(size_of_val(&*pixels), Ordering::Relaxed);
        Self {
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            opaque,
            pixels,
            counted: true,
        }
    }

    /// Leaves this image out of [`live_image_bytes`], and so out of the limits on images sent by
    /// programs.
    pub(crate) fn uncounted(mut self) -> Self {
        if std::mem::replace(&mut self.counted, false) {
            LIVE_BYTES.fetch_sub(self.byte_len(), Ordering::Relaxed);
        }
        self
    }

    /// Changes some pixels, giving the image a new identity. Nothing is copied unless the image is
    /// also in use elsewhere, so small edits of large images are cheap. `keeps_opaque` says that
    /// `change` leaves opaque pixels opaque.
    fn edit(image: &mut Arc<Self>, keeps_opaque: bool, change: impl FnOnce(&mut [u32])) {
        let old = std::mem::replace(image, Arc::new(Self::new(0, 0, Vec::new())));
        let (width, height, opaque) = (old.width, old.height, old.opaque && keeps_opaque);
        let mut pixels = match Arc::try_unwrap(old) {
            Ok(mut old) => {
                LIVE_BYTES.fetch_sub(old.byte_len(), Ordering::Relaxed);
                std::mem::take(&mut old.pixels)
            }
            Err(shared) => shared.pixels.clone(),
        };
        change(&mut pixels);
        *image = Arc::new(Self::from_parts(width, height, opaque, pixels));
    }

    pub fn byte_len(&self) -> usize {
        size_of_val(&*self.pixels)
    }
}

impl Drop for ImageData {
    fn drop(&mut self) {
        if self.counted {
            LIVE_BYTES.fetch_sub(self.byte_len(), Ordering::Relaxed);
        }
    }
}

/// Composites one premultiplied pixel over another, two channels at a time.
#[inline(always)]
pub(crate) fn source_over(dst: u32, src: u32) -> u32 {
    let inverse = 255 - (src >> 24);
    let scale = |channels: u32| {
        let t = channels * inverse + 0x0080_0080;
        ((t + ((t >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
    };
    src + (scale(dst & 0x00FF_00FF) | (scale((dst >> 8) & 0x00FF_00FF) << 8))
}

/// Validates image dimensions before anything is allocated. Returns the pixel count.
pub(crate) fn checked_pixel_count(width: u32, height: u32) -> Result<usize, GraphicsError> {
    if width == 0 || height == 0 {
        return Err(GraphicsError::invalid("image has zero size"));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(GraphicsError::new("EFBIG", "image dimensions too large"));
    }
    let count = width as usize * height as usize;
    if count > MAX_IMAGE_BYTES / std::mem::size_of::<u32>() {
        return Err(GraphicsError::new("EFBIG", "image too large"));
    }
    Ok(count)
}
