//! Kitty graphics protocol: command parsing, payload decoding, image storage and scaling.
//!
//! This module knows nothing about the parser, grid or renderer. `terminal::graphics` drives it
//! from incoming APC strings and `renderer::image` draws the placements it stores.

pub mod base64;
pub mod command;
pub mod decode;
pub mod scale;
pub mod store;

use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum width or height of a transmitted image in pixels.
pub const MAX_IMAGE_DIMENSION: u32 = 10_000;
/// Maximum size of a single image once decoded to 32-bit pixels.
pub const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
/// Maximum decoded image bytes retained per screen.
pub const MAX_STORE_BYTES: usize = 128 * 1024 * 1024;
/// Maximum number of images retained per screen.
pub const MAX_IMAGES: usize = 4096;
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
}

impl ImageData {
    pub fn new(width: u32, height: u32, pixels: Vec<u32>) -> Self {
        static NEXT_UID: AtomicU64 = AtomicU64::new(1);
        debug_assert_eq!(pixels.len(), width as usize * height as usize);
        Self {
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            opaque: pixels.iter().all(|p| p >> 24 == 0xFF),
            pixels: pixels.into_boxed_slice(),
        }
    }

    pub fn byte_len(&self) -> usize {
        self.pixels.len() * std::mem::size_of::<u32>()
    }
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
