use ahash::AHashMap as HashMap;
use smallvec::SmallVec;
use std::os::unix::io::{BorrowedFd, RawFd};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_client::{Dispatch, Proxy, QueueHandle};

use crate::window::DamageRect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferState {
    /// Buffer is free and ready to be acquired and drawn into.
    Available,
    /// Buffer has been acquired and is currently being written into.
    Acquired,
    /// Buffer was attached and committed; compositor owns it until release.
    CompositorOwned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireAction<Id> {
    /// An existing available buffer can be reused.
    Reuse(Id),
    /// A new buffer should be allocated.
    AllocateNew,
    /// All buffers in the pool are compositor-owned; frame must be deferred.
    NoAvailableBuffer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAction {
    /// Buffer returned to Available state in the active pool.
    MakeAvailable,
    /// Buffer was retired (e.g. from resize); destroyed cleanly upon release.
    Destroy,
    /// Buffer was unknown or ignored.
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferSlot<Id> {
    pub id: Id,
    pub width: u32,
    pub height: u32,
    pub state: BufferState,
    pub pending_destroy: bool,
    pub pending_damage: Option<DamageRect>,
    pub needs_full_copy: bool,
}

/// Maximum number of obsolete buffers kept in `retired_buffers` while awaiting
/// compositor release events during rapid resize bursts.
pub const MAX_RETIRED_BUFFERS: usize = 32;

/// Generic, mockable state machine tracking buffer ownership, released-buffer reuse,
/// and safe resize/destruction lifecycles.
#[derive(Debug, Clone)]
pub struct BufferLifecycleState<Id: Clone + Eq + std::hash::Hash> {
    pub max_buffers: usize,
    pub width: u32,
    pub height: u32,
    pub active_buffers: SmallVec<[BufferSlot<Id>; 4]>,
    pub retired_buffers: SmallVec<[BufferSlot<Id>; 4]>,
}

impl<Id: Clone + Eq + std::hash::Hash> BufferLifecycleState<Id> {
    pub fn new(max_buffers: usize) -> Self {
        Self {
            max_buffers: max_buffers.max(1),
            width: 0,
            height: 0,
            active_buffers: SmallVec::new(),
            retired_buffers: SmallVec::new(),
        }
    }

    /// Acquires a buffer for rendering with dimensions `(width, height)`.
    /// Returns the acquisition action and a list of buffer IDs that were available and
    /// can be destroyed immediately (e.g. obsolete dimensions from resize).
    pub fn acquire(&mut self, width: u32, height: u32) -> (AcquireAction<Id>, Vec<Id>) {
        let mut immediate_destroys = Vec::new();

        // 1. Detect dimension changes (window resize)
        if (width != self.width || height != self.height) && (self.width != 0 && self.height != 0) {
            for mut slot in self.active_buffers.drain(..) {
                if slot.state == BufferState::Available {
                    // Compositor does not reference this buffer; destroy immediately
                    immediate_destroys.push(slot.id);
                } else {
                    // Compositor still owns this buffer! Move to retired list and hold until release.
                    slot.pending_destroy = true;
                    self.retired_buffers.push(slot);
                }
            }
            while self.retired_buffers.len() > MAX_RETIRED_BUFFERS {
                let evicted = self.retired_buffers.remove(0);
                log::warn!(
                    "Evicting retired Wayland buffer after exceeding MAX_RETIRED_BUFFERS ({})",
                    MAX_RETIRED_BUFFERS
                );
                immediate_destroys.push(evicted.id);
            }
            self.width = width;
            self.height = height;
        } else if self.width == 0 && self.height == 0 {
            self.width = width;
            self.height = height;
        }

        // 2. Search for an available buffer in active_buffers matching current dimensions
        for slot in &mut self.active_buffers {
            if slot.state == BufferState::Available && slot.width == width && slot.height == height
            {
                slot.state = BufferState::Acquired;
                return (AcquireAction::Reuse(slot.id.clone()), immediate_destroys);
            }
        }

        // 3. No available buffer found. Can we allocate a new one within max_buffers?
        if self.active_buffers.len() < self.max_buffers {
            (AcquireAction::AllocateNew, immediate_destroys)
        } else {
            // All buffers in the pool are CompositorOwned. Defer frame!
            (AcquireAction::NoAvailableBuffer, immediate_destroys)
        }
    }

    /// Registers a newly allocated buffer in the active pool as Acquired.
    pub fn register_new(&mut self, id: Id, width: u32, height: u32) {
        self.active_buffers.push(BufferSlot {
            id,
            width,
            height,
            state: BufferState::Acquired,
            pending_destroy: false,
            pending_damage: None,
            needs_full_copy: true,
        });
    }

    /// Computes the minimal damage rectangle that must be copied into `id` so it is fully
    /// up to date for `current_damage`. Returns `None` when a full-frame copy is required.
    pub fn copy_rect_for_slot(&self, id: &Id, current_damage: DamageRect) -> Option<DamageRect> {
        let slot = self.active_buffers.iter().find(|s| &s.id == id)?;
        if slot.needs_full_copy {
            return None;
        }
        Some(match slot.pending_damage {
            Some(prev) => prev.union(current_damage),
            None => current_damage,
        })
    }

    /// Marks an acquired buffer as submitted (attached & committed; compositor-owned).
    /// Conservatively invalidates peer slots when no explicit frame damage is provided.
    pub fn submit(&mut self, id: &Id) {
        for slot in &mut self.active_buffers {
            if &slot.id == id {
                slot.state = BufferState::CompositorOwned;
                slot.pending_damage = None;
                slot.needs_full_copy = false;
            } else {
                slot.pending_damage = None;
                slot.needs_full_copy = true;
            }
        }
    }

    /// Marks an acquired buffer as submitted with the frame's `damage` rect, accumulating
    /// that damage onto peer slots of matching dimensions so reused buffers only copy changed rows.
    pub fn submit_with_damage(&mut self, id: &Id, damage: DamageRect) {
        let target_w = self.width;
        let target_h = self.height;
        for slot in &mut self.active_buffers {
            if &slot.id == id {
                slot.state = BufferState::CompositorOwned;
                slot.pending_damage = None;
                slot.needs_full_copy = false;
            } else if slot.width == target_w && slot.height == target_h && !slot.needs_full_copy {
                slot.pending_damage = Some(match slot.pending_damage {
                    Some(prev) => prev.union(damage),
                    None => damage,
                });
            } else {
                slot.pending_damage = None;
                slot.needs_full_copy = true;
            }
        }
    }

    /// Handles a buffer release event from the compositor.
    pub fn on_release(&mut self, id: &Id) -> ReleaseAction {
        // 1. Check retired buffers (from previous dimensions)
        if let Some(pos) = self.retired_buffers.iter().position(|s| &s.id == id) {
            self.retired_buffers.swap_remove(pos);
            return ReleaseAction::Destroy;
        }

        // 2. Check active buffers
        if let Some(pos) = self.active_buffers.iter().position(|s| &s.id == id) {
            if self.active_buffers[pos].pending_destroy {
                self.active_buffers.swap_remove(pos);
                return ReleaseAction::Destroy;
            } else {
                self.active_buffers[pos].state = BufferState::Available;
                return ReleaseAction::MakeAvailable;
            }
        }

        ReleaseAction::Ignored
    }

    #[inline(always)]
    pub fn available_count(&self) -> usize {
        self.active_buffers
            .iter()
            .filter(|s| s.state == BufferState::Available)
            .count()
    }

    #[inline(always)]
    pub fn compositor_owned_count(&self) -> usize {
        self.active_buffers
            .iter()
            .filter(|s| s.state == BufferState::CompositorOwned)
            .count()
            + self.retired_buffers.len()
    }

    #[inline(always)]
    pub fn retired_count(&self) -> usize {
        self.retired_buffers.len()
    }

    #[inline(always)]
    pub fn active_count(&self) -> usize {
        self.active_buffers.len()
    }
}

pub const MAX_WAYLAND_BUFFER_DIMENSION: u32 = 16_384;

/// Maximum total memory size allowed for a Wayland SHM buffer (256 MiB safe limit).
/// E.g., an 8K (7680x4320) 32-bpp buffer is ~126.5 MiB, well within this limit.
pub const MAX_WAYLAND_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Structured, descriptive errors encountered during Wayland SHM buffer allocation and lifecycle.
#[derive(Debug)]
pub enum WaylandBufferError {
    ZeroDimension { width: u32, height: u32 },
    DimensionTooLarge { width: u32, height: u32, max: u32 },
    ArithmeticOverflow(&'static str),
    BufferTooLarge { size: usize, max: usize },
    ProtocolLimitExceeded(&'static str),
    MemfdCreate(std::io::Error),
    Ftruncate { size: usize, source: std::io::Error },
    Mmap { size: usize, source: std::io::Error },
    PoolCreationFailed,
    BufferCreationFailed,
}

impl std::fmt::Display for WaylandBufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroDimension { width, height } => {
                write!(
                    f,
                    "Invalid Wayland buffer dimensions ({width}x{height}): dimensions must be positive"
                )
            }
            Self::DimensionTooLarge { width, height, max } => {
                write!(
                    f,
                    "Wayland buffer dimensions ({width}x{height}) exceed maximum allowed dimension ({max})"
                )
            }
            Self::ArithmeticOverflow(desc) => {
                write!(
                    f,
                    "Arithmetic overflow calculating Wayland buffer parameter: {desc}"
                )
            }
            Self::BufferTooLarge { size, max } => {
                write!(
                    f,
                    "Wayland buffer size {size} bytes exceeds maximum framebuffer limit {max} bytes"
                )
            }
            Self::ProtocolLimitExceeded(desc) => {
                write!(
                    f,
                    "Wayland buffer parameter exceeds i32 protocol limit: {desc}"
                )
            }
            Self::MemfdCreate(err) => {
                write!(f, "Failed to create memfd for Wayland buffer: {err}")
            }
            Self::Ftruncate { size, source } => {
                write!(f, "Failed to ftruncate memfd to {size} bytes: {source}")
            }
            Self::Mmap { size, source } => {
                write!(f, "Failed to mmap memfd of {size} bytes: {source}")
            }
            Self::PoolCreationFailed => {
                write!(f, "Failed to create Wayland shm pool")
            }
            Self::BufferCreationFailed => {
                write!(f, "Failed to create Wayland buffer from shm pool")
            }
        }
    }
}

impl std::error::Error for WaylandBufferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MemfdCreate(e) => Some(e),
            Self::Ftruncate { source, .. } => Some(source),
            Self::Mmap { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Pre-calculated and validated layout parameters for a Wayland SHM buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferLayout {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_count: usize,
    pub size_bytes: usize,
    pub i32_width: i32,
    pub i32_height: i32,
    pub i32_stride: i32,
    pub i32_size: i32,
}

/// Validates dimensions and performs checked arithmetic for stride, pixel count, byte size,
/// safe framebuffer limits, and Wayland protocol `i32` field bounds.
pub fn validate_buffer_dimensions(
    width: u32,
    height: u32,
) -> Result<BufferLayout, WaylandBufferError> {
    if width == 0 || height == 0 {
        return Err(WaylandBufferError::ZeroDimension { width, height });
    }

    if width > MAX_WAYLAND_BUFFER_DIMENSION || height > MAX_WAYLAND_BUFFER_DIMENSION {
        return Err(WaylandBufferError::DimensionTooLarge {
            width,
            height,
            max: MAX_WAYLAND_BUFFER_DIMENSION,
        });
    }

    let stride = width
        .checked_mul(4)
        .ok_or(WaylandBufferError::ArithmeticOverflow("stride (width * 4)"))?;

    let pixel_count_u32 =
        width
            .checked_mul(height)
            .ok_or(WaylandBufferError::ArithmeticOverflow(
                "pixel count (width * height)",
            ))?;
    let pixel_count = usize::try_from(pixel_count_u32)
        .map_err(|_| WaylandBufferError::ArithmeticOverflow("pixel count to usize"))?;

    let stride_usize = usize::try_from(stride)
        .map_err(|_| WaylandBufferError::ArithmeticOverflow("stride to usize"))?;
    let height_usize = usize::try_from(height)
        .map_err(|_| WaylandBufferError::ArithmeticOverflow("height to usize"))?;
    let size_bytes =
        stride_usize
            .checked_mul(height_usize)
            .ok_or(WaylandBufferError::ArithmeticOverflow(
                "buffer byte size (stride * height)",
            ))?;

    if size_bytes > MAX_WAYLAND_BUFFER_BYTES {
        return Err(WaylandBufferError::BufferTooLarge {
            size: size_bytes,
            max: MAX_WAYLAND_BUFFER_BYTES,
        });
    }

    let i32_width = i32::try_from(width)
        .map_err(|_| WaylandBufferError::ProtocolLimitExceeded("width exceeds i32::MAX"))?;
    let i32_height = i32::try_from(height)
        .map_err(|_| WaylandBufferError::ProtocolLimitExceeded("height exceeds i32::MAX"))?;
    let i32_stride = i32::try_from(stride)
        .map_err(|_| WaylandBufferError::ProtocolLimitExceeded("stride exceeds i32::MAX"))?;
    let i32_size = i32::try_from(size_bytes)
        .map_err(|_| WaylandBufferError::ProtocolLimitExceeded("size_bytes exceeds i32::MAX"))?;

    Ok(BufferLayout {
        width,
        height,
        stride,
        pixel_count,
        size_bytes,
        i32_width,
        i32_height,
        i32_stride,
        i32_size,
    })
}

/// RAII guard ensuring all intermediate resources (fd, mmap, pool, buffer)
/// are automatically cleaned up if initialization fails or panics before completion.
pub struct ShmBufferInitGuard {
    pub fd: RawFd,
    pub mem: *mut libc::c_void,
    pub size_bytes: usize,
    pub pool: Option<wl_shm_pool::WlShmPool>,
    pub buffer: Option<wl_buffer::WlBuffer>,
}

impl Drop for ShmBufferInitGuard {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
        if let Some(pool) = self.pool.take() {
            pool.destroy();
        }
        if !self.mem.is_null() && self.mem != libc::MAP_FAILED {
            let ret = unsafe { libc::munmap(self.mem, self.size_bytes) };
            if ret < 0 {
                log::warn!(
                    "ShmBufferInitGuard munmap failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            self.mem = std::ptr::null_mut();
        }
        if self.fd >= 0 {
            let ret = unsafe { libc::close(self.fd) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF) {
                    log::warn!("ShmBufferInitGuard close fd {} failed: {}", self.fd, err);
                }
            }
            self.fd = -1;
        }
    }
}

/// Reusable memfd + mmap + `wl_shm_pool` backing that can be retained across resizes
/// to avoid per-pixel `memfd_create`/`mmap` syscalls.
pub struct ShmPoolBacking {
    pub pool: wl_shm_pool::WlShmPool,
    pub mem: *mut u32,
    pub capacity_bytes: usize,
    pub fd: RawFd,
}

impl ShmPoolBacking {
    fn new<D>(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        alloc_bytes: usize,
    ) -> Result<Self, WaylandBufferError>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + 'static,
    {
        let i32_alloc = i32::try_from(alloc_bytes)
            .map_err(|_| WaylandBufferError::ProtocolLimitExceeded("pool size exceeds i32::MAX"))?;

        let mut guard = ShmBufferInitGuard {
            fd: -1,
            mem: std::ptr::null_mut(),
            size_bytes: alloc_bytes,
            pool: None,
            buffer: None,
        };

        // Use SYS_memfd_create directly so linking does not require glibc >= 2.27 (e.g. older cross sysroots).
        let fd = unsafe {
            let name = b"velox-shm\0";
            libc::syscall(
                libc::SYS_memfd_create,
                name.as_ptr() as *const libc::c_char,
                libc::MFD_CLOEXEC as libc::c_uint,
            ) as libc::c_int
        };
        if fd < 0 {
            return Err(WaylandBufferError::MemfdCreate(
                std::io::Error::last_os_error(),
            ));
        }
        guard.fd = fd;

        if let Err(err) = allocate_shm_fd(fd, 0, alloc_bytes) {
            return Err(WaylandBufferError::Ftruncate {
                size: alloc_bytes,
                source: err,
            });
        }

        let mem = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                alloc_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if mem == libc::MAP_FAILED || mem.is_null() {
            return Err(WaylandBufferError::Mmap {
                size: alloc_bytes,
                source: std::io::Error::last_os_error(),
            });
        }
        guard.mem = mem;

        let borrowed_fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let pool = shm.create_pool(borrowed_fd, i32_alloc, qh, ());
        guard.pool = Some(pool);

        let final_fd = guard.fd;
        let final_mem = guard.mem;
        guard.fd = -1;
        guard.mem = std::ptr::null_mut();
        let final_pool = guard.pool.take().expect("pool was set");

        Ok(Self {
            pool: final_pool,
            mem: final_mem as *mut u32,
            capacity_bytes: alloc_bytes,
            fd: final_fd,
        })
    }

    fn ensure_capacity(&mut self, required_bytes: usize) -> Result<(), WaylandBufferError> {
        if self.capacity_bytes >= required_bytes {
            return Ok(());
        }
        let alloc_bytes = required_bytes
            .checked_mul(5)
            .map(|v| v / 4)
            .unwrap_or(required_bytes)
            .min(MAX_WAYLAND_BUFFER_BYTES)
            .max(required_bytes);
        let i32_alloc = i32::try_from(alloc_bytes)
            .map_err(|_| WaylandBufferError::ProtocolLimitExceeded("pool size exceeds i32::MAX"))?;

        if let Err(err) = allocate_shm_fd(
            self.fd,
            self.capacity_bytes,
            alloc_bytes.saturating_sub(self.capacity_bytes),
        ) {
            return Err(WaylandBufferError::Ftruncate {
                size: alloc_bytes,
                source: err,
            });
        }

        let new_mem = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                alloc_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.fd,
                0,
            )
        };
        if new_mem == libc::MAP_FAILED || new_mem.is_null() {
            return Err(WaylandBufferError::Mmap {
                size: alloc_bytes,
                source: std::io::Error::last_os_error(),
            });
        }

        if !self.mem.is_null() && self.mem != (libc::MAP_FAILED as *mut u32) {
            let _ = unsafe { libc::munmap(self.mem as *mut libc::c_void, self.capacity_bytes) };
        }
        self.mem = new_mem as *mut u32;
        self.capacity_bytes = alloc_bytes;
        self.pool.resize(i32_alloc);
        Ok(())
    }
}

impl Drop for ShmPoolBacking {
    fn drop(&mut self) {
        self.pool.destroy();
        if !self.mem.is_null() && self.mem != (libc::MAP_FAILED as *mut u32) {
            let ret = unsafe { libc::munmap(self.mem as *mut libc::c_void, self.capacity_bytes) };
            if ret < 0 {
                log::warn!(
                    "ShmPoolBacking munmap failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            self.mem = std::ptr::null_mut();
        }
        if self.fd >= 0 {
            let ret = unsafe { libc::close(self.fd) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF) {
                    log::warn!("ShmPoolBacking close fd {} failed: {}", self.fd, err);
                }
            }
            self.fd = -1;
        }
    }
}

fn allocate_shm_fd(fd: RawFd, offset: usize, len: usize) -> Result<(), std::io::Error> {
    if len == 0 {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        let rc = loop {
            let r = unsafe {
                libc::posix_fallocate(fd, offset as libc::off_t, len as libc::off_t)
            };
            if r != libc::EINTR {
                break r;
            }
        };
        if rc == 0 {
            return Ok(());
        }
        if rc != libc::EOPNOTSUPP && rc != libc::EINVAL {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
    }
    let total_size = offset.saturating_add(len);
    let trunc_res = unsafe { libc::ftruncate(fd, total_size as libc::off_t) };
    if trunc_res < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub struct WaylandShmBuffer {
    pub backing: Option<ShmPoolBacking>,
    pub buffer: wl_buffer::WlBuffer,
    pub mem: *mut u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_count: usize,
    pub size_bytes: usize,
}

impl WaylandShmBuffer {
    pub fn new<D>(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
    ) -> Result<Self, WaylandBufferError>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        let layout = validate_buffer_dimensions(width, height)?;
        let alloc_bytes = layout
            .size_bytes
            .checked_mul(5)
            .map(|v| v / 4)
            .unwrap_or(layout.size_bytes)
            .min(MAX_WAYLAND_BUFFER_BYTES)
            .max(layout.size_bytes);
        let backing = ShmPoolBacking::new(shm, qh, alloc_bytes)?;
        Self::from_backing(backing, qh, layout)
    }

    fn from_backing<D>(
        mut backing: ShmPoolBacking,
        qh: &QueueHandle<D>,
        layout: BufferLayout,
    ) -> Result<Self, WaylandBufferError>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        backing.ensure_capacity(layout.size_bytes)?;
        let buffer = backing.pool.create_buffer(
            0,
            layout.i32_width,
            layout.i32_height,
            layout.i32_stride,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        let mem = backing.mem;
        Ok(Self {
            backing: Some(backing),
            buffer,
            mem,
            width: layout.width,
            height: layout.height,
            stride: layout.stride,
            pixel_count: layout.pixel_count,
            size_bytes: layout.size_bytes,
        })
    }

    fn into_recycled_backing(mut self) -> Option<ShmPoolBacking> {
        self.buffer.destroy();
        self.backing.take()
    }

    #[inline(always)]
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.mem, self.pixel_count) }
    }
}

impl Drop for WaylandShmBuffer {
    fn drop(&mut self) {
        if self.backing.is_some() {
            self.buffer.destroy();
        }
    }
}

/// Triple-buffering Wayland SHM pool managing buffer acquisition, submission, release,
/// and safe resize lifecycles without tearing or invalid-pointer access.
pub struct WaylandBufferPool {
    pub lifecycle: BufferLifecycleState<ObjectId>,
    buffers: HashMap<ObjectId, WaylandShmBuffer>,
    recycled_pools: Vec<ShmPoolBacking>,
}

impl WaylandBufferPool {
    pub fn new(max_buffers: usize) -> Self {
        Self {
            lifecycle: BufferLifecycleState::new(max_buffers),
            buffers: HashMap::new(),
            recycled_pools: Vec::new(),
        }
    }

    pub fn release_recycled_pools(&mut self) {
        self.recycled_pools.clear();
        self.recycled_pools.shrink_to_fit();
    }

    fn recycle_buffer(&mut self, buf: WaylandShmBuffer) {
        if let Some(backing) = buf.into_recycled_backing()
            && self.recycled_pools.len() < self.lifecycle.max_buffers
        {
            self.recycled_pools.push(backing);
        }
    }

    /// Acquires an available buffer of given dimensions, or allocates a new one if pool limit is not reached.
    /// If all buffers are compositor-owned, returns `None` so the caller can defer the frame.
    pub fn acquire<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
    ) -> Option<&mut WaylandShmBuffer>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        self.acquire_with_copy_rect(
            shm,
            qh,
            width,
            height,
            DamageRect {
                x: 0,
                y: 0,
                width,
                height,
            },
        )
        .map(|(buf, _)| buf)
    }

    /// Acquires a buffer along with the minimal damage rectangle that must be copied into it
    /// (`None` means a full-frame copy is required, e.g. for a newly allocated or invalidated slot).
    pub fn acquire_with_copy_rect<D>(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        current_damage: DamageRect,
    ) -> Option<(&mut WaylandShmBuffer, Option<DamageRect>)>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        let (action, immediate_destroys) = self.lifecycle.acquire(width, height);

        // Recycle any obsolete available buffers' pools immediately so resizing reuses memfd/mmap!
        for id in immediate_destroys {
            if let Some(old_buf) = self.buffers.remove(&id) {
                self.recycle_buffer(old_buf);
            }
        }

        match action {
            AcquireAction::Reuse(id) => {
                let copy_rect = self.lifecycle.copy_rect_for_slot(&id, current_damage);
                self.buffers.get_mut(&id).map(|buf| (buf, copy_rect))
            }
            AcquireAction::AllocateNew => {
                let layout = match validate_buffer_dimensions(width, height) {
                    Ok(l) => l,
                    Err(e) => {
                        log::error!("Invalid Wayland buffer dimensions ({width}x{height}): {e}");
                        return None;
                    }
                };
                let max_retained_bytes = layout
                    .size_bytes
                    .checked_mul(5)
                    .map(|v| v / 4)
                    .unwrap_or(layout.size_bytes)
                    .saturating_mul(2);

                // Drop pools that are >2x oversized for the new size (e.g. un-maximizing from 4K)
                self.recycled_pools
                    .retain(|p| p.capacity_bytes <= max_retained_bytes);

                let new_buf_res = if let Some(pos) = self
                    .recycled_pools
                    .iter()
                    .position(|p| p.capacity_bytes >= layout.size_bytes)
                    .or_else(|| (!self.recycled_pools.is_empty()).then_some(0))
                {
                    let backing = self.recycled_pools.swap_remove(pos);
                    WaylandShmBuffer::from_backing(backing, qh, layout)
                } else {
                    WaylandShmBuffer::new(shm, qh, width, height)
                };

                match new_buf_res {
                    Ok(new_buf) => {
                        let id = new_buf.buffer.id();
                        self.lifecycle.register_new(id.clone(), width, height);
                        self.buffers.insert(id.clone(), new_buf);
                        self.buffers.get_mut(&id).map(|buf| (buf, None))
                    }
                    Err(e) => {
                        log::error!("Failed to allocate new WaylandShmBuffer: {}", e);
                        None
                    }
                }
            }
            AcquireAction::NoAvailableBuffer => None,
        }
    }

    /// Submits a buffer (marks it as owned by the compositor).
    pub fn submit(&mut self, id: &ObjectId) {
        self.lifecycle.submit(id);
    }

    /// Submits a buffer along with the frame damage rectangle for multi-buffer partial copy tracking.
    pub fn submit_with_damage(&mut self, id: &ObjectId, damage: DamageRect) {
        self.lifecycle.submit_with_damage(id, damage);
    }

    /// Handles a buffer release event from the compositor.
    pub fn release(&mut self, buffer: &wl_buffer::WlBuffer) -> ReleaseAction {
        let action = self.lifecycle.on_release(&buffer.id());
        if action == ReleaseAction::Destroy {
            if let Some(old_buf) = self.buffers.remove(&buffer.id()) {
                self.recycle_buffer(old_buf);
            }
        }
        action
    }

    pub fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.buffers.len()
    }

    pub fn lifecycle(&self) -> &BufferLifecycleState<ObjectId> {
        &self.lifecycle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_retired_buffers_bounded_on_rapid_resize_without_release() {
        let mut pool = BufferLifecycleState::new(3);
        let mut next_id = 1u32;

        for i in 0..64u32 {
            let w = 100 + i;
            let h = 100 + i;
            let (action, destroys) = pool.acquire(w, h);
            assert!(matches!(action, AcquireAction::AllocateNew));
            let id = next_id;
            next_id += 1;
            pool.register_new(id, w, h);
            pool.submit(&id);
            assert!(pool.retired_count() <= MAX_RETIRED_BUFFERS);
            if i as usize > MAX_RETIRED_BUFFERS {
                assert!(
                    destroys.len() <= 1,
                    "excess retired buffers should be evicted one per resize"
                );
            }
        }
        assert_eq!(pool.retired_count(), MAX_RETIRED_BUFFERS);
    }

    #[test]
    fn test_allocate_shm_fd_tail_extension_preserves_full_size() {
        use std::os::unix::io::AsRawFd;
        let file = tempfile::tempfile().unwrap();
        let fd = file.as_raw_fd();
        allocate_shm_fd(fd, 0, 4096).unwrap();
        allocate_shm_fd(fd, 4096, 8192).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(meta.len(), 12288);
    }

    #[test]
    fn test_submit_with_damage_tracks_per_slot_copy_rect() {
        let mut pool = BufferLifecycleState::<u32>::new(3);
        let d1 = DamageRect {
            x: 0,
            y: 10,
            width: 800,
            height: 20,
        };
        let d2 = DamageRect {
            x: 0,
            y: 100,
            width: 800,
            height: 18,
        };
        let d3 = DamageRect {
            x: 0,
            y: 200,
            width: 800,
            height: 18,
        };

        // Allocate buffer 1: newly registered slot requires a full copy.
        let (action1, _) = pool.acquire(800, 600);
        assert_eq!(action1, AcquireAction::AllocateNew);
        pool.register_new(1, 800, 600);
        assert_eq!(pool.copy_rect_for_slot(&1, d1), None);
        pool.submit_with_damage(&1, d1);

        // Allocate buffer 2: newly registered slot also requires a full copy.
        let (action2, _) = pool.acquire(800, 600);
        assert_eq!(action2, AcquireAction::AllocateNew);
        pool.register_new(2, 800, 600);
        assert_eq!(pool.copy_rect_for_slot(&2, d2), None);
        pool.submit_with_damage(&2, d2);

        // Buffer 1 was previously up to date before frame 2, so its pending damage is d2.
        assert_eq!(pool.on_release(&1), ReleaseAction::MakeAvailable);
        let (reuse1, _) = pool.acquire(800, 600);
        assert_eq!(reuse1, AcquireAction::Reuse(1));
        assert_eq!(pool.copy_rect_for_slot(&1, d3), Some(d2.union(d3)));
        pool.submit_with_damage(&1, d3);

        // Buffer 2 now only needs d3 + next frame damage d1.
        assert_eq!(pool.on_release(&2), ReleaseAction::MakeAvailable);
        let (reuse2, _) = pool.acquire(800, 600);
        assert_eq!(reuse2, AcquireAction::Reuse(2));
        assert_eq!(pool.copy_rect_for_slot(&2, d1), Some(d3.union(d1)));
    }

    #[test]
    fn test_submit_without_damage_marks_other_slots_full_copy() {
        let mut pool = BufferLifecycleState::<u32>::new(2);
        let d1 = DamageRect {
            x: 0,
            y: 10,
            width: 800,
            height: 20,
        };

        pool.acquire(800, 600);
        pool.register_new(1, 800, 600);
        pool.submit_with_damage(&1, d1);

        pool.acquire(800, 600);
        pool.register_new(2, 800, 600);
        pool.submit(&2);

        // Backward-compatible submit() without damage must conservatively force a full copy on slot 1.
        assert_eq!(pool.on_release(&1), ReleaseAction::MakeAvailable);
        let (reuse1, _) = pool.acquire(800, 600);
        assert_eq!(reuse1, AcquireAction::Reuse(1));
        assert_eq!(pool.copy_rect_for_slot(&1, d1), None);
    }
}
