use std::ptr;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shm::{self, ConnectionExt as ShmConnectionExt};
use x11rb::protocol::xproto::{
    self, ConnectionExt as XprotoConnectionExt, Drawable, Gcontext, Visualid,
};
use x11rb::rust_connection::RustConnection;

/// Maximum single dimension (width or height) allowed for an X11 framebuffer (16K resolution limit).
pub const MAX_X11_BUFFER_DIMENSION: u32 = 16_384;

/// Maximum total memory size allowed for an X11 framebuffer (256 MiB safe limit).
/// E.g., an 8K (7680x4320) 32-bpp buffer is ~126.5 MiB, well within this limit.
pub const MAX_X11_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Structured, descriptive errors encountered during X11 framebuffer allocation and resize.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum X11BufferError {
    ZeroDimension { width: u32, height: u32 },
    DimensionTooLarge { width: u32, height: u32, max: u32 },
    ArithmeticOverflow(&'static str),
    BufferTooLarge { size: usize, max: usize },
    AllocationFailed(&'static str),
}

impl std::fmt::Display for X11BufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroDimension { width, height } => {
                write!(
                    f,
                    "Invalid X11 framebuffer dimensions ({width}x{height}): dimensions must be positive"
                )
            }
            Self::DimensionTooLarge { width, height, max } => {
                write!(
                    f,
                    "X11 framebuffer dimensions ({width}x{height}) exceed maximum allowed dimension ({max})"
                )
            }
            Self::ArithmeticOverflow(desc) => {
                write!(
                    f,
                    "Arithmetic overflow calculating X11 framebuffer size: {desc}"
                )
            }
            Self::BufferTooLarge { size, max } => {
                write!(
                    f,
                    "X11 framebuffer size {size} bytes exceeds maximum allowed limit {max} bytes"
                )
            }
            Self::AllocationFailed(reason) => {
                write!(f, "X11 framebuffer allocation failed: {reason}")
            }
        }
    }
}

impl std::error::Error for X11BufferError {}

/// Pre-calculated and validated layout parameters for an X11 framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct X11BufferLayout {
    pub width: u32,
    pub height: u32,
    pub pixel_count: usize,
    pub num_bytes: usize,
    pub alloc_bytes: usize,
}

/// Validates dimensions and performs checked arithmetic for pixel count, byte size,
/// safe framebuffer limits, and allocation headroom.
pub fn validate_x11_buffer_dimensions(
    width: u32,
    height: u32,
) -> Result<X11BufferLayout, X11BufferError> {
    if width == 0 || height == 0 {
        return Err(X11BufferError::ZeroDimension { width, height });
    }

    if width > MAX_X11_BUFFER_DIMENSION || height > MAX_X11_BUFFER_DIMENSION {
        return Err(X11BufferError::DimensionTooLarge {
            width,
            height,
            max: MAX_X11_BUFFER_DIMENSION,
        });
    }

    let w_usize =
        usize::try_from(width).map_err(|_| X11BufferError::ArithmeticOverflow("width to usize"))?;
    let h_usize = usize::try_from(height)
        .map_err(|_| X11BufferError::ArithmeticOverflow("height to usize"))?;

    let pixel_count = w_usize
        .checked_mul(h_usize)
        .ok_or(X11BufferError::ArithmeticOverflow(
            "width * height (pixels)",
        ))?;

    let num_bytes = pixel_count
        .checked_mul(4)
        .ok_or(X11BufferError::ArithmeticOverflow(
            "pixel_count * 4 (bytes)",
        ))?;

    if num_bytes > MAX_X11_BUFFER_BYTES {
        return Err(X11BufferError::BufferTooLarge {
            size: num_bytes,
            max: MAX_X11_BUFFER_BYTES,
        });
    }

    // 25% extra headroom for smooth window resizing without thrashing SHM allocations
    let alloc_bytes = num_bytes
        .checked_mul(5)
        .map(|v| v / 4)
        .unwrap_or(num_bytes)
        .min(MAX_X11_BUFFER_BYTES)
        .max(num_bytes);

    Ok(X11BufferLayout {
        width,
        height,
        pixel_count,
        num_bytes,
        alloc_bytes,
    })
}

/// RAII guard ensuring SysV shared memory segment and mapped address are cleaned up
/// exactly once if attachment fails, encounters an error, or panics before completion.
pub struct ShmSegmentGuard {
    pub shm_id: i32,
    pub addr: *mut libc::c_void,
}

impl Drop for ShmSegmentGuard {
    fn drop(&mut self) {
        if !self.addr.is_null() && self.addr != (-1isize as *mut libc::c_void) {
            let ret = unsafe { libc::shmdt(self.addr) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINVAL) {
                    log::warn!("ShmSegmentGuard libc::shmdt failed: {}", err);
                }
            }
            self.addr = ptr::null_mut();
        }
        if self.shm_id >= 0 {
            let ret = unsafe { libc::shmctl(self.shm_id, libc::IPC_RMID, ptr::null_mut()) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINVAL) {
                    log::warn!(
                        "ShmSegmentGuard libc::shmctl IPC_RMID failed for id {}: {}",
                        self.shm_id,
                        err
                    );
                }
            }
            self.shm_id = -1;
        }
    }
}

/// A single MIT-SHM shared memory slot for double-buffered X11 presentation.
#[derive(Debug)]
pub(crate) struct X11ShmSlot {
    pub(crate) shm_seg: Option<shm::Seg>,
    pub(crate) shm_id: i32,
    pub(crate) shm_addr: *mut u32,
    pub(crate) shm_capacity_bytes: usize,
    pub(crate) has_complete_frame: bool,
}

impl Default for X11ShmSlot {
    fn default() -> Self {
        Self {
            shm_seg: None,
            shm_id: -1,
            shm_addr: ptr::null_mut(),
            shm_capacity_bytes: 0,
            has_complete_frame: false,
        }
    }
}

impl X11ShmSlot {
    fn cleanup(&mut self, conn: Option<&RustConnection>) {
        if let Some(seg) = self.shm_seg.take()
            && let Some(c) = conn
        {
            let _ = c.shm_detach(seg);
        }
        if !self.shm_addr.is_null() {
            let ret = unsafe { libc::shmdt(self.shm_addr as *mut libc::c_void) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINVAL) {
                    log::warn!("X11Framebuffer cleanup_shm libc::shmdt failed: {}", err);
                }
            }
            self.shm_addr = ptr::null_mut();
        }
        if self.shm_id >= 0 {
            let ret = unsafe { libc::shmctl(self.shm_id, libc::IPC_RMID, ptr::null_mut()) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINVAL) {
                    log::warn!(
                        "X11Framebuffer cleanup_shm libc::shmctl IPC_RMID failed for id {}: {}",
                        self.shm_id,
                        err
                    );
                }
            }
            self.shm_id = -1;
        }
        self.shm_capacity_bytes = 0;
        self.has_complete_frame = false;
    }
}

/// Manages a double-buffered X11 MIT-SHM shared memory ring or falls back to standard put_image.
pub struct X11Framebuffer {
    pub width: u32,
    pub height: u32,
    pub depth: u8,
    pub(crate) slots: [X11ShmSlot; 2],
    pub(crate) active_slot: usize,
    pub(crate) shm_verified: bool,
    pub pixel_count: usize,
    pub buffer: Vec<u32>,
    pub(crate) has_shm: bool,
}

impl X11Framebuffer {
    pub fn new(conn: &RustConnection, width: u32, height: u32, depth: u8) -> Self {
        let has_shm = conn
            .shm_query_version()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        Self::with_shm_support(conn, width, height, depth, has_shm)
    }

    pub fn with_shm_support(
        conn: &RustConnection,
        width: u32,
        height: u32,
        depth: u8,
        has_shm: bool,
    ) -> Self {

        let mut fb = Self {
            width: 0,
            height: 0,
            depth,
            slots: [X11ShmSlot::default(), X11ShmSlot::default()],
            active_slot: 0,
            shm_verified: false,
            pixel_count: 0,
            buffer: Vec::new(),
            has_shm,
        };
        if let Err(e) = fb.resize(conn, width, height) {
            log::warn!(
                "Initial X11 framebuffer allocation for ({width}x{height}) failed: {e}; falling back to 1x1."
            );
            let _ = fb.resize(conn, 1, 1);
        }
        fb
    }

    /// Creates a purely software (heap-backed) X11 framebuffer without shared memory.
    pub fn new_software(width: u32, height: u32, depth: u8) -> Result<Self, X11BufferError> {
        let layout = validate_x11_buffer_dimensions(width, height)?;
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(layout.pixel_count).is_err() {
            return Err(X11BufferError::AllocationFailed(
                "heap allocation failed for software framebuffer",
            ));
        }
        buffer.resize(layout.pixel_count, 0);

        Ok(Self {
            width: layout.width,
            height: layout.height,
            depth,
            slots: [X11ShmSlot::default(), X11ShmSlot::default()],
            active_slot: 0,
            shm_verified: false,
            pixel_count: layout.pixel_count,
            buffer,
            has_shm: false,
        })
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn active_shm_seg(&self) -> Option<shm::Seg> {
        self.slots[self.active_slot].shm_seg
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn active_shm_capacity_bytes(&self) -> usize {
        self.slots[self.active_slot].shm_capacity_bytes
    }

    #[inline(always)]
    pub(crate) fn active_slot_has_complete_frame(&self) -> bool {
        if self.has_shm && self.slots[self.active_slot].shm_seg.is_some() {
            self.slots[self.active_slot].has_complete_frame
        } else {
            !self.buffer.is_empty()
        }
    }

    #[inline(always)]
    pub(crate) fn set_active_slot_complete_frame(&mut self, complete: bool) {
        if self.has_shm {
            self.slots[self.active_slot].has_complete_frame = complete;
        }
    }

    #[inline(always)]
    pub(crate) fn mark_other_slot_stale(&mut self) {
        if self.has_shm {
            self.slots[1 - self.active_slot].has_complete_frame = false;
        }
    }

    /// Releases the inactive back-buffer SHM segment to cut shared memory usage in half when idle/unfocused.
    pub(crate) fn release_inactive_slot(&mut self, conn: &RustConnection) {
        if self.has_shm {
            self.slots[1 - self.active_slot].cleanup(Some(conn));
        }
    }

    /// Advances to the back SHM buffer slot before writing a new frame and ensures it matches `(width, height)`.
    pub(crate) fn prepare_next_slot(
        &mut self,
        conn: &RustConnection,
        width: u32,
        height: u32,
    ) -> Result<(), X11BufferError> {
        validate_x11_buffer_dimensions(width, height)?;
        let prev_slot = self.active_slot;
        if self.has_shm {
            self.active_slot = 1 - self.active_slot;
        }
        if let Err(e) = self.ensure_active_slot_size(conn, width, height) {
            self.active_slot = prev_slot;
            return Err(e);
        }
        Ok(())
    }

    pub fn resize(
        &mut self,
        conn: &RustConnection,
        width: u32,
        height: u32,
    ) -> Result<(), X11BufferError> {
        self.ensure_active_slot_size(conn, width, height)
    }

    fn ensure_active_slot_size(
        &mut self,
        conn: &RustConnection,
        width: u32,
        height: u32,
    ) -> Result<(), X11BufferError> {
        let layout = match validate_x11_buffer_dimensions(width, height) {
            Ok(layout) => layout,
            Err(e) => {
                log::warn!(
                    "Invalid X11 framebuffer dimensions ({width}x{height}) rejected: {e}; retaining current buffer ({self_w}x{self_h})",
                    self_w = self.width,
                    self_h = self.height,
                );
                return Err(e);
            }
        };

        let slot_idx = self.active_slot;

        // If existing SHM segment in this slot fits and isn't >2x oversized, retain it.
        if self.has_shm
            && self.slots[slot_idx].shm_seg.is_some()
            && layout.num_bytes <= self.slots[slot_idx].shm_capacity_bytes
            && self.slots[slot_idx].shm_capacity_bytes <= layout.alloc_bytes.saturating_mul(2)
        {
            if self.width != layout.width || self.height != layout.height {
                self.slots[slot_idx].has_complete_frame = false;
            }
            self.width = layout.width;
            self.height = layout.height;
            self.pixel_count = layout.pixel_count;
            return Ok(());
        }

        if !self.has_shm && self.width == layout.width && self.height == layout.height {
            return Ok(());
        }

        self.slots[slot_idx].cleanup(Some(conn));

        let mut shm_success = false;
        if self.has_shm {
            let mut guard = ShmSegmentGuard {
                shm_id: -1,
                addr: ptr::null_mut(),
            };

            let shm_id = unsafe {
                libc::shmget(
                    libc::IPC_PRIVATE,
                    layout.alloc_bytes,
                    libc::IPC_CREAT | 0o600,
                )
            };

            if shm_id >= 0 {
                guard.shm_id = shm_id;
                let addr = unsafe { libc::shmat(shm_id, ptr::null(), 0) };
                if addr != (-1isize as *mut libc::c_void) {
                    guard.addr = addr;

                    if let Ok(seg) = conn.generate_id() {
                        let attach_res = conn
                            .shm_attach(seg, shm_id as u32, false)
                            .map_err(|e| e.to_string())
                            .and_then(|cookie| cookie.check().map_err(|e| e.to_string()));

                        match attach_res {
                            Ok(_) => {
                                let _ = conn.flush();
                                self.shm_verified = true;
                                // Mark SHM segment IPC_RMID immediately after X server attachment
                                // so the kernel reclaims it automatically even on abort / SIGKILL.
                                let rmid_ret = unsafe {
                                    libc::shmctl(shm_id, libc::IPC_RMID, ptr::null_mut())
                                };
                                // Disarm guard: successfully attached
                                guard.shm_id = -1;
                                guard.addr = ptr::null_mut();

                                self.slots[slot_idx].shm_seg = Some(seg);
                                self.slots[slot_idx].shm_id = if rmid_ret == 0 { -1 } else { shm_id };
                                self.slots[slot_idx].shm_addr = addr as *mut u32;
                                self.slots[slot_idx].shm_capacity_bytes = layout.alloc_bytes;
                                self.slots[slot_idx].has_complete_frame = false;
                                self.width = layout.width;
                                self.height = layout.height;
                                self.pixel_count = layout.pixel_count;
                                shm_success = true;
                            }
                            Err(e) => {
                                log::warn!(
                                    "X11 shm_attach failed: {e}. Disabling SHM and falling back to heap buffer."
                                );
                                self.has_shm = false;
                                self.cleanup_shm(conn);
                            }
                        }
                    } else {
                        log::warn!(
                            "Failed to generate X11 ID for shm segment; falling back to heap buffer."
                        );
                    }
                } else {
                    log::warn!("libc::shmat failed; falling back to heap buffer.");
                }
            } else {
                log::warn!(
                    "libc::shmget failed for {} bytes; falling back to heap buffer.",
                    layout.alloc_bytes
                );
            }
        }

        if !shm_success {
            self.slots[slot_idx].shm_capacity_bytes = 0;
            self.buffer.clear();
            if self.buffer.try_reserve_exact(layout.pixel_count).is_err() {
                return Err(X11BufferError::AllocationFailed(
                    "heap allocation failed during framebuffer fallback",
                ));
            }
            self.buffer.resize(layout.pixel_count, 0);
            self.width = layout.width;
            self.height = layout.height;
            self.pixel_count = layout.pixel_count;
        }

        Ok(())
    }

    #[inline(always)]
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        let slot = &self.slots[self.active_slot];
        if !slot.shm_addr.is_null() {
            let cap_pixels = slot.shm_capacity_bytes / std::mem::size_of::<u32>();
            let len = self.pixel_count.min(cap_pixels);
            unsafe { std::slice::from_raw_parts_mut(slot.shm_addr, len) }
        } else {
            &mut self.buffer
        }
    }

    pub fn present(
        &self,
        conn: &RustConnection,
        drawable: Drawable,
        gc: Gcontext,
        visual: Visualid,
    ) {
        self.present_damaged(conn, drawable, gc, visual, 0, self.height);
    }

    pub fn present_damaged(
        &self,
        conn: &RustConnection,
        drawable: Drawable,
        gc: Gcontext,
        _visual: Visualid,
        damaged_y: u32,
        damaged_height: u32,
    ) {
        if self.width == 0 || self.height == 0 || damaged_height == 0 {
            return;
        }

        let h = damaged_height.min(self.height.saturating_sub(damaged_y));
        if h == 0 {
            return;
        }

        let Ok(w_u16) = u16::try_from(self.width) else {
            return;
        };
        let Ok(h_u16) = u16::try_from(self.height) else {
            return;
        };
        let Ok(damaged_y_u16) = u16::try_from(damaged_y) else {
            return;
        };
        let Ok(damaged_y_i16) = i16::try_from(damaged_y) else {
            return;
        };
        let Ok(damaged_h_u16) = u16::try_from(h) else {
            return;
        };

        if let Some(seg) = self.slots[self.active_slot].shm_seg {
            let _ = conn.shm_put_image(
                drawable,
                gc,
                w_u16,
                h_u16,
                0,
                damaged_y_u16,
                w_u16,
                damaged_h_u16,
                0,
                damaged_y_i16,
                self.depth,
                xproto::ImageFormat::Z_PIXMAP.into(),
                false,
                seg,
                0,
            );
        } else {
            let stride = self.width as usize;
            let Some(start_px) = (damaged_y as usize).checked_mul(stride) else {
                return;
            };
            let Some(num_px) = (h as usize).checked_mul(stride) else {
                return;
            };
            let Some(end_px) = start_px.checked_add(num_px) else {
                return;
            };
            let end_px = end_px.min(self.buffer.len());

            if start_px < end_px && stride > 0 {
                let row_bytes = stride.saturating_mul(4);
                let max_req = conn.maximum_request_bytes().saturating_sub(64).max(row_bytes);
                let max_strip_rows = (max_req / row_bytes).max(1);
                let total_rows = (end_px - start_px) / stride;
                let mut row_offset = 0usize;
                while row_offset < total_rows {
                    let strip_rows = (total_rows - row_offset).min(max_strip_rows);
                    let strip_start_px = start_px + row_offset * stride;
                    let strip_end_px = strip_start_px + strip_rows * stride;
                    let Some(byte_len) = (strip_end_px - strip_start_px).checked_mul(4) else {
                        break;
                    };
                    let Ok(strip_h_u16) = u16::try_from(strip_rows) else {
                        break;
                    };
                    let Ok(strip_y_i16) = i16::try_from(damaged_y as usize + row_offset) else {
                        break;
                    };
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            self.buffer[strip_start_px..strip_end_px].as_ptr() as *const u8,
                            byte_len,
                        )
                    };
                    let _ = conn.put_image(
                        xproto::ImageFormat::Z_PIXMAP,
                        drawable,
                        gc,
                        w_u16,
                        strip_h_u16,
                        0,
                        strip_y_i16,
                        0,
                        self.depth,
                        bytes,
                    );
                    row_offset += strip_rows;
                }
            }
        }
        let _ = conn.flush();
    }

    fn cleanup_shm(&mut self, conn: &RustConnection) {
        for slot in &mut self.slots {
            slot.cleanup(Some(conn));
        }
    }
}

impl Drop for X11Framebuffer {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            slot.cleanup(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pixels_mut_clamps_to_shm_slot_capacity() {
        let mut backing = vec![0xAAu32; 16]; // 64 bytes
        let mut fb = X11Framebuffer::new_software(8, 8, 24).expect("software fb");
        fb.has_shm = true;
        fb.active_slot = 0;
        fb.pixel_count = 64; // Simulate mismatched larger pixel_count
        fb.slots[0].shm_addr = backing.as_mut_ptr();
        fb.slots[0].shm_capacity_bytes = backing.len() * std::mem::size_of::<u32>();

        let slice = fb.pixels_mut();
        assert_eq!(slice.len(), 16, "pixels_mut must never exceed slot SHM capacity");
        slice.fill(0x11223344);

        // Null out raw pointer before Drop so X11Framebuffer::drop does not shmdt a Vec
        fb.slots[0].shm_addr = ptr::null_mut();
        fb.slots[0].shm_capacity_bytes = 0;
    }
}
