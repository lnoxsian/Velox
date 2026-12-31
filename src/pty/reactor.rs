use crate::app::app::{CustomEvent, EventLoopProxy, TrySendEventError, WindowId};
use crate::pty::buffer_pool::{
    PTY_BUFFER_SIZE, SMALL_PTY_BUFFER_SIZE, acquire_pty_read_buffer,
    acquire_pty_read_buffer_for_len, recycle_pty_buffer,
};
use crate::pty::master::PtyMaster;
use ahash::AHashMap as HashMap;
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

struct EpollFdGuard(RawFd);

impl Drop for EpollFdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            let ret = unsafe { libc::close(self.0) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF) {
                    log::warn!("Failed to close epoll_fd {}: {}", self.0, err);
                }
            }
            self.0 = -1;
        }
    }
}

pub const MAX_PTY_READ_BYTES_PER_TURN: usize = 256 * 1024;
pub const PTY_INFLIGHT_HIGH_WATER: usize = 2 * 1024 * 1024;
pub const PTY_INFLIGHT_LOW_WATER: usize = 512 * 1024;
pub const PTY_GLOBAL_INFLIGHT_HIGH_WATER: usize = 8 * 1024 * 1024;
pub const PTY_GLOBAL_BG_HIGH_WATER: usize = 6 * 1024 * 1024;
pub const PTY_GLOBAL_INFLIGHT_LOW_WATER: usize = 4 * 1024 * 1024;
pub const MAX_PTY_WRITE_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const SMALL_WRITE_COALESCE_CAP: usize = 4096;

/// Bounded queue of owned write chunks with read offsets and small-append coalescing.
/// Avoids copying large paste payloads while preventing small-write bursts from exploding
/// into excessive `libc::write` syscalls.
#[derive(Default)]
struct WriteQueue {
    chunks: VecDeque<(Vec<u8>, usize)>, // (owned buffer, read offset)
    total_bytes: usize,
}

impl WriteQueue {
    #[inline]
    fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    #[cfg(test)]
    #[inline]
    fn len(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    #[inline]
    fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[inline]
    fn front_slice(&self) -> &[u8] {
        self.chunks
            .front()
            .map(|(chunk, offset)| &chunk[*offset..])
            .unwrap_or(&[])
    }

    /// Enqueues an owned chunk starting at `offset`, enforcing `MAX_PTY_WRITE_QUEUE_BYTES`.
    /// Returns the number of bytes dropped due to the cap.
    fn push_owned(&mut self, mut data: Vec<u8>, offset: usize) -> usize {
        if offset >= data.len() {
            return 0;
        }
        let rem_len = data.len() - offset;
        let avail = MAX_PTY_WRITE_QUEUE_BYTES.saturating_sub(self.total_bytes);
        let to_queue = rem_len.min(avail);
        let dropped = rem_len - to_queue;
        if to_queue > 0 {
            if to_queue <= SMALL_WRITE_COALESCE_CAP
                && let Some((back, _)) = self.chunks.back_mut()
                && back.len() + to_queue <= SMALL_WRITE_COALESCE_CAP
            {
                back.extend_from_slice(&data[offset..offset + to_queue]);
            } else {
                if to_queue < rem_len {
                    data.truncate(offset + to_queue);
                }
                self.chunks.push_back((data, offset));
            }
            self.total_bytes += to_queue;
        }
        dropped
    }

    /// Consumes `n` bytes from the front of the queue, releasing completed chunks immediately.
    fn consume(&mut self, mut n: usize) {
        n = n.min(self.total_bytes);
        self.total_bytes -= n;
        while n > 0 {
            let Some((chunk, offset)) = self.chunks.front_mut() else {
                break;
            };
            let avail = chunk.len() - *offset;
            if n >= avail {
                n -= avail;
                self.chunks.pop_front();
            } else {
                *offset += n;
                break;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneKey {
    pub window_id: WindowId,
    pub tab_id: u64,
    pub pane_id: u64,
}

pub enum ReactorCommand {
    Register {
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        pty: Arc<PtyMaster>,
    },
    Unregister {
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
    },
    Write {
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        data: Vec<u8>,
    },
    AckRead {
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        bytes: usize,
    },
    SetActivePane {
        key: Option<PaneKey>,
    },
    ResumeChannel,
    Shutdown,
}

#[derive(Clone)]
pub struct PtyReactorHandle {
    command_tx: Sender<ReactorCommand>,
    wake_fd: Option<Arc<OwnedFd>>,
    wake_pending: Arc<AtomicBool>,
    is_stopped: Arc<AtomicBool>,
    has_buffered_writes: Arc<AtomicBool>,
    is_dummy: bool,
}

impl PtyReactorHandle {
    pub fn dummy() -> Self {
        let (command_tx, _) = channel();
        Self {
            command_tx,
            wake_fd: None,
            wake_pending: Arc::new(AtomicBool::new(false)),
            is_stopped: Arc::new(AtomicBool::new(true)),
            has_buffered_writes: Arc::new(AtomicBool::new(false)),
            is_dummy: true,
        }
    }

    #[inline(always)]
    pub fn is_dummy(&self) -> bool {
        self.is_dummy
    }

    #[inline(always)]
    pub fn has_buffered_writes(&self) -> bool {
        self.has_buffered_writes.load(Ordering::Acquire)
    }

    pub fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::Acquire)
    }

    pub fn register(
        &self,
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        pty: Arc<PtyMaster>,
    ) -> Result<(), String> {
        if self.is_stopped.load(Ordering::Acquire) {
            return Err("Reactor is stopped".to_string());
        }
        self.send_command(ReactorCommand::Register {
            window_id,
            tab_id,
            pane_id,
            pty,
        })
    }

    pub fn unregister(&self, window_id: WindowId, tab_id: u64, pane_id: u64) -> Result<(), String> {
        if self.is_stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        self.send_command(ReactorCommand::Unregister {
            window_id,
            tab_id,
            pane_id,
        })
    }

    pub fn write(
        &self,
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        data: Vec<u8>,
    ) -> Result<(), String> {
        if data.is_empty() || self.is_stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        // Mark buffered writes conservatively before enqueueing so main-thread fast path cannot
        // overtake an in-flight reactor Write command.
        self.has_buffered_writes.store(true, Ordering::Release);
        self.send_command(ReactorCommand::Write {
            window_id,
            tab_id,
            pane_id,
            data,
        })
    }

    pub fn ack_read(&self, window_id: WindowId, tab_id: u64, pane_id: u64, bytes: usize) {
        if bytes == 0 || self.is_stopped.load(Ordering::Acquire) {
            return;
        }
        let _ = self.send_command(ReactorCommand::AckRead {
            window_id,
            tab_id,
            pane_id,
            bytes,
        });
    }

    pub fn set_active_pane(&self, key: Option<PaneKey>) {
        if self.is_stopped.load(Ordering::Acquire) {
            return;
        }
        let _ = self.send_command(ReactorCommand::SetActivePane { key });
    }

    pub fn notify_channel_space(&self) {
        if self.is_stopped.load(Ordering::Acquire) {
            return;
        }
        let _ = self.send_command(ReactorCommand::ResumeChannel);
    }

    fn send_command(&self, cmd: ReactorCommand) -> Result<(), String> {
        if self.is_stopped.load(Ordering::Acquire) {
            return Err("Reactor is stopped".to_string());
        }
        self.command_tx
            .send(cmd)
            .map_err(|e| format!("Failed to send reactor command: {}", e))?;
        if let Some(wfd) = &self.wake_fd
            && !self.wake_pending.swap(true, Ordering::SeqCst)
        {
            let val = 1u64;
            loop {
                let res = unsafe {
                    libc::write(
                        wfd.as_raw_fd(),
                        &val as *const _ as *const libc::c_void,
                        std::mem::size_of::<u64>(),
                    )
                };
                if res >= 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if err.raw_os_error() == Some(libc::EAGAIN)
                    || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                {
                    break;
                }
                log::warn!("Failed to write to reactor wake_fd: {}", err);
                self.wake_pending.store(false, Ordering::SeqCst);
                break;
            }
        }
        Ok(())
    }
}

pub struct PtyReactor {
    handle: PtyReactorHandle,
    wake_fd: Option<Arc<OwnedFd>>,
    is_stopped: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

struct Registration {
    key: PaneKey,
    pty: Arc<PtyMaster>,
    inflight_bytes: usize,
    read_paused: bool,
    in_epoll: bool,
    pending_data: Option<Vec<u8>>,
    pending_exit: bool,
    large_read_hint: bool,
}

impl PtyReactor {
    pub fn new(proxy: EventLoopProxy) -> Result<Self, String> {
        Self::create(proxy, false)
    }

    pub fn new_with_flow_control(proxy: EventLoopProxy) -> Result<Self, String> {
        Self::create(proxy, true)
    }

    fn create(proxy: EventLoopProxy, flow_control: bool) -> Result<Self, String> {
        let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll_fd < 0 {
            return Err(format!(
                "epoll_create1 failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut epoll_guard = EpollFdGuard(epoll_fd);

        let wake_raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake_raw < 0 {
            return Err(format!(
                "eventfd failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let wake_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(wake_raw) });

        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: wake_fd.as_raw_fd() as u64,
        };
        let res =
            unsafe { libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_ADD, wake_fd.as_raw_fd(), &mut ev) };
        if res < 0 {
            return Err(format!(
                "Failed to register wake_fd with epoll: {}",
                std::io::Error::last_os_error()
            ));
        }

        let (command_tx, command_rx) = channel();
        let is_stopped = Arc::new(AtomicBool::new(false));
        let is_stopped_clone = is_stopped.clone();
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wake_pending_clone = wake_pending.clone();
        let wake_fd_clone = wake_fd.clone();

        let thread_epoll_fd = epoll_guard.0;
        epoll_guard.0 = -1; // Disarm caller guard: thread now owns epoll_fd

        let has_buffered_writes = Arc::new(AtomicBool::new(false));
        let has_buffered_writes_clone = has_buffered_writes.clone();

        let join_handle = thread::Builder::new()
            .name("velox-pty-reactor".to_string())
            .spawn(move || {
                run_reactor_loop(
                    thread_epoll_fd,
                    wake_fd_clone,
                    command_rx,
                    proxy,
                    wake_pending_clone,
                    is_stopped_clone,
                    has_buffered_writes_clone,
                    flow_control,
                );
            })
            .map_err(|e| {
                unsafe {
                    libc::close(thread_epoll_fd);
                }
                format!("Failed to spawn PTY reactor thread: {}", e)
            })?;

        let handle = PtyReactorHandle {
            command_tx,
            wake_fd: Some(wake_fd.clone()),
            wake_pending,
            is_stopped: is_stopped.clone(),
            has_buffered_writes,
            is_dummy: false,
        };

        Ok(Self {
            handle,
            wake_fd: Some(wake_fd),
            is_stopped,
            join_handle: Some(join_handle),
        })
    }

    pub fn handle(&self) -> PtyReactorHandle {
        self.handle.clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.is_stopped.load(Ordering::Acquire)
    }

    pub fn register(
        &self,
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        pty: Arc<PtyMaster>,
    ) -> Result<(), String> {
        self.handle.register(window_id, tab_id, pane_id, pty)
    }

    pub fn unregister(&self, window_id: WindowId, tab_id: u64, pane_id: u64) -> Result<(), String> {
        self.handle.unregister(window_id, tab_id, pane_id)
    }

    pub fn shutdown(&mut self) {
        if self.is_stopped.swap(true, Ordering::AcqRel) {
            return;
        }

        let _ = self.handle.command_tx.send(ReactorCommand::Shutdown);
        if let Some(wfd) = &self.wake_fd {
            let val = 1u64;
            loop {
                let res = unsafe {
                    libc::write(
                        wfd.as_raw_fd(),
                        &val as *const _ as *const libc::c_void,
                        std::mem::size_of::<u64>(),
                    )
                };
                if res >= 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
        }

        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }

        self.wake_fd = None;
    }
}

impl Drop for PtyReactor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn update_epoll_interest(
    epoll_fd: RawFd,
    fd: RawFd,
    in_epoll: &mut bool,
    read_enabled: bool,
    write_enabled: bool,
) {
    if !read_enabled && !write_enabled {
        if *in_epoll {
            let ret = unsafe {
                libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut())
            };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EBADF)
                    && err.raw_os_error() != Some(libc::ENOENT)
                {
                    log::warn!("epoll_ctl DEL failed for fd {}: {}", fd, err);
                }
            }
            *in_epoll = false;
        }
        return;
    }

    let mut events = (libc::EPOLLRDHUP | libc::EPOLLHUP | libc::EPOLLERR) as u32;
    if read_enabled {
        events |= libc::EPOLLIN as u32;
    }
    if write_enabled {
        events |= libc::EPOLLOUT as u32;
    }
    let mut ep_event = libc::epoll_event {
        events,
        u64: fd as u64,
    };
    let op = if *in_epoll {
        libc::EPOLL_CTL_MOD
    } else {
        libc::EPOLL_CTL_ADD
    };
    let ret = unsafe { libc::epoll_ctl(epoll_fd, op, fd, &mut ep_event) };
    if ret == 0 {
        *in_epoll = true;
    } else {
        let err = std::io::Error::last_os_error();
        if op == libc::EPOLL_CTL_ADD && err.raw_os_error() == Some(libc::EEXIST) {
            if unsafe { libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_MOD, fd, &mut ep_event) } == 0 {
                *in_epoll = true;
            }
        } else if err.raw_os_error() != Some(libc::EBADF)
            && err.raw_os_error() != Some(libc::ENOENT)
        {
            log::warn!("epoll_ctl failed for fd {}: {}", fd, err);
        }
    }
}

#[inline]
fn can_read_reg(
    reg: &Registration,
    active_pane: Option<PaneKey>,
    flow_control: bool,
    global_inflight_bytes: usize,
    global_bg_paused: bool,
    channel_backpressured: bool,
) -> bool {
    if reg.read_paused || reg.pending_data.is_some() || reg.pending_exit || channel_backpressured {
        return false;
    }
    if !flow_control {
        return true;
    }
    if reg.inflight_bytes >= PTY_INFLIGHT_HIGH_WATER {
        return false;
    }
    if active_pane == Some(reg.key) {
        global_inflight_bytes < PTY_GLOBAL_INFLIGHT_HIGH_WATER
    } else {
        !global_bg_paused && global_inflight_bytes < PTY_GLOBAL_BG_HIGH_WATER
    }
}

#[inline]
fn set_read_paused(reg: &mut Registration, paused: bool, paused_count: &mut usize) {
    if reg.read_paused != paused {
        reg.read_paused = paused;
        if paused {
            *paused_count += 1;
        } else {
            *paused_count = paused_count.saturating_sub(1);
        }
    }
}

#[inline]
fn set_pending_data(
    reg: &mut Registration,
    data: Option<Vec<u8>>,
    pending_data_count: &mut usize,
) {
    let was_some = reg.pending_data.is_some();
    let is_some = data.is_some();
    reg.pending_data = data;
    if was_some != is_some {
        if is_some {
            *pending_data_count += 1;
        } else {
            *pending_data_count = pending_data_count.saturating_sub(1);
        }
    }
}

fn pause_non_active_panes(
    epoll_fd: RawFd,
    fds: &mut HashMap<RawFd, Registration>,
    write_buffers: &HashMap<RawFd, WriteQueue>,
    active_pane: Option<PaneKey>,
    paused_count: &mut usize,
) {
    for (&fd, reg) in fds.iter_mut() {
        if active_pane != Some(reg.key) && !reg.read_paused {
            set_read_paused(reg, true, paused_count);
            let write_enabled = write_buffers.get(&fd).is_some_and(|q| !q.is_empty());
            update_epoll_interest(epoll_fd, fd, &mut reg.in_epoll, false, write_enabled);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_resume_paused_panes(
    epoll_fd: RawFd,
    fds: &mut HashMap<RawFd, Registration>,
    write_buffers: &HashMap<RawFd, WriteQueue>,
    active_pane: Option<PaneKey>,
    flow_control: bool,
    global_inflight_bytes: usize,
    global_bg_paused: &mut bool,
    channel_backpressured: bool,
    resume_rr_cursor: &mut usize,
    paused_count: &mut usize,
    paused_fds: &mut Vec<RawFd>,
) {
    if channel_backpressured {
        return;
    }
    if *global_bg_paused && global_inflight_bytes <= PTY_GLOBAL_INFLIGHT_LOW_WATER {
        *global_bg_paused = false;
    }
    if *paused_count == 0 {
        return;
    }

    paused_fds.clear();
    paused_fds.extend(fds.iter().filter_map(|(&fd, reg)| {
        if reg.read_paused && reg.pending_data.is_none() && !reg.pending_exit {
            Some(fd)
        } else {
            None
        }
    }));
    if paused_fds.is_empty() {
        return;
    }
    paused_fds.sort_unstable();
    let len = paused_fds.len();
    let start = *resume_rr_cursor % len;
    for offset in 0..len {
        let idx = (start + offset) % len;
        let fd = paused_fds[idx];
        let Some(reg) = fds.get_mut(&fd) else {
            continue;
        };
        let is_active = active_pane == Some(reg.key);
        let per_pane_ok = !flow_control || reg.inflight_bytes <= PTY_INFLIGHT_LOW_WATER;
        let global_ok = if !flow_control {
            true
        } else if is_active {
            global_inflight_bytes < PTY_GLOBAL_INFLIGHT_HIGH_WATER
        } else {
            !*global_bg_paused
        };
        if per_pane_ok && global_ok {
            set_read_paused(reg, false, paused_count);
            let write_enabled = write_buffers.get(&fd).is_some_and(|q| !q.is_empty());
            update_epoll_interest(epoll_fd, fd, &mut reg.in_epoll, true, write_enabled);
            *resume_rr_cursor = (idx + 1) % len;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remove_registration(
    epoll_fd: RawFd,
    fd: RawFd,
    fds: &mut HashMap<RawFd, Registration>,
    key_to_fd: &mut HashMap<PaneKey, RawFd>,
    write_buffers: &mut HashMap<RawFd, WriteQueue>,
    has_buffered_writes: &AtomicBool,
    global_inflight_bytes: &mut usize,
    paused_count: &mut usize,
    pending_data_count: &mut usize,
    remove_key_mapping: bool,
) -> Option<Registration> {
    let removed = fds.remove(&fd);
    if let Some(ref reg) = removed {
        if reg.read_paused {
            *paused_count = paused_count.saturating_sub(1);
        }
        if reg.pending_data.is_some() {
            *pending_data_count = pending_data_count.saturating_sub(1);
        }
        if reg.in_epoll {
            unsafe {
                libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
            }
        }
        *global_inflight_bytes = global_inflight_bytes.saturating_sub(reg.inflight_bytes);
        if remove_key_mapping && key_to_fd.get(&reg.key) == Some(&fd) {
            key_to_fd.remove(&reg.key);
        }
    } else {
        unsafe {
            libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
        }
    }
    write_buffers.remove(&fd);
    if write_buffers.is_empty() {
        has_buffered_writes.store(false, Ordering::Release);
    }
    removed
}

#[allow(clippy::too_many_arguments)]
fn flush_pending_data(
    epoll_fd: RawFd,
    fds: &mut HashMap<RawFd, Registration>,
    key_to_fd: &mut HashMap<PaneKey, RawFd>,
    write_buffers: &mut HashMap<RawFd, WriteQueue>,
    has_buffered_writes: &AtomicBool,
    proxy: &EventLoopProxy,
    global_inflight_bytes: &mut usize,
    channel_backpressured: &mut bool,
    resume_rr_cursor: &mut usize,
    paused_count: &mut usize,
    pending_data_count: &mut usize,
    pending_fds: &mut Vec<RawFd>,
) {
    if *pending_data_count == 0 {
        *channel_backpressured = false;
        return;
    }
    pending_fds.clear();
    pending_fds.extend(
        fds.iter()
            .filter_map(|(&fd, reg)| reg.pending_data.is_some().then_some(fd)),
    );
    if pending_fds.is_empty() {
        *pending_data_count = 0;
        *channel_backpressured = false;
        return;
    }
    pending_fds.sort_unstable();
    let len = pending_fds.len();
    let start = *resume_rr_cursor % len;
    let mut hit_full = false;
    let mut exited_fds: Vec<RawFd> = Vec::new();

    for offset in 0..len {
        let idx = (start + offset) % len;
        let fd = pending_fds[idx];
        let Some(reg) = fds.get_mut(&fd) else {
            continue;
        };
        let Some(data) = reg.pending_data.take() else {
            continue;
        };
        *pending_data_count = pending_data_count.saturating_sub(1);
        let data_len = data.len();
        let key = reg.key;
        match proxy.try_send(CustomEvent::PtyData {
            window_id: key.window_id,
            tab_id: key.tab_id,
            pane_id: key.pane_id,
            data,
        }) {
            Ok(()) => {
                // Bytes were already counted in inflight_bytes/global_inflight_bytes when deferred.
                *resume_rr_cursor = (idx + 1) % len;
                if reg.pending_exit {
                    exited_fds.push(fd);
                }
            }
            Err(TrySendEventError::Full(CustomEvent::PtyData { data, .. })) => {
                set_pending_data(reg, Some(data), pending_data_count);
                hit_full = true;
                break;
            }
            Err(TrySendEventError::Disconnected(CustomEvent::PtyData { data, .. })) => {
                recycle_pty_buffer(data);
                reg.inflight_bytes = reg.inflight_bytes.saturating_sub(data_len);
                *global_inflight_bytes = global_inflight_bytes.saturating_sub(data_len);
                if reg.pending_exit {
                    exited_fds.push(fd);
                }
            }
            Err(_) => {}
        }
    }

    for fd in exited_fds {
        if let Some(mut reg) = remove_registration(
            epoll_fd,
            fd,
            fds,
            key_to_fd,
            write_buffers,
            has_buffered_writes,
            global_inflight_bytes,
            paused_count,
            pending_data_count,
            true,
        ) {
            if let Some(data) = reg.pending_data.take() {
                recycle_pty_buffer(data);
            }
            if let Some(pid) = reg.pty.child_pid {
                crate::pty::master::reap_child_or_defer(pid);
            }
            let _ = proxy.try_send(CustomEvent::PtyExit {
                window_id: reg.key.window_id,
                tab_id: reg.key.tab_id,
                pane_id: reg.key.pane_id,
            });
        }
    }

    if !hit_full && *pending_data_count == 0 {
        *channel_backpressured = false;
    } else if hit_full {
        *channel_backpressured = true;
    }
}

fn run_reactor_loop(
    epoll_fd: RawFd,
    wake_fd: Arc<OwnedFd>,
    command_rx: Receiver<ReactorCommand>,
    proxy: EventLoopProxy,
    wake_pending: Arc<AtomicBool>,
    is_stopped: Arc<AtomicBool>,
    has_buffered_writes: Arc<AtomicBool>,
    flow_control: bool,
) {
    let _epoll_guard = EpollFdGuard(epoll_fd);
    let wake_raw_fd = wake_fd.as_raw_fd();

    let mut fds: HashMap<RawFd, Registration> = HashMap::new();
    let mut key_to_fd: HashMap<PaneKey, RawFd> = HashMap::new();
    let mut write_buffers: HashMap<RawFd, WriteQueue> = HashMap::new();
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
    let mut global_inflight_bytes: usize = 0;
    let mut global_bg_paused = false;
    let mut active_pane: Option<PaneKey> = None;
    let mut resume_rr_cursor: usize = 0;
    let mut paused_count: usize = 0;
    let mut pending_data_count: usize = 0;
    let mut paused_fds_scratch: Vec<RawFd> = Vec::new();
    let mut pending_fds_scratch: Vec<RawFd> = Vec::new();
    let mut channel_backpressured = false;

    'reactor: loop {
        let nfds = unsafe {
            libc::epoll_wait(
                epoll_fd,
                events.as_mut_ptr(),
                events.len() as i32,
                -1, // Block until an event occurs
            )
        };

        if nfds < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            log::error!("PtyReactor epoll_wait error: {}", err);
            break;
        }

        // Process wake_fd commands first so AckRead/Unregister/SetActivePane/ResumeChannel
        // take effect before reading any pane descriptors in the same epoll batch.
        let wake_ready = (0..nfds as usize).any(|i| events[i].u64 as RawFd == wake_raw_fd);
        if wake_ready {
            let mut buf = [0u8; 8];
            loop {
                let r = unsafe {
                    libc::read(wake_raw_fd, buf.as_mut_ptr() as *mut libc::c_void, 8)
                };
                if r >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            wake_pending.store(false, Ordering::SeqCst);

            let mut need_resume_check = false;
            while let Ok(cmd) = command_rx.try_recv() {
                match cmd {
                    ReactorCommand::Register {
                        window_id,
                        tab_id,
                        pane_id,
                        pty,
                    } => {
                        let key = PaneKey {
                            window_id,
                            tab_id,
                            pane_id,
                        };
                        let pty_fd = pty.as_raw_fd();
                        if pty_fd < 0 {
                            continue;
                        }

                        // If key is already registered with a different fd, deregister the old fd
                        if let Some(&old_fd) = key_to_fd.get(&key)
                            && old_fd != pty_fd
                            && let Some(mut old_reg) = remove_registration(
                                epoll_fd,
                                old_fd,
                                &mut fds,
                                &mut key_to_fd,
                                &mut write_buffers,
                                &has_buffered_writes,
                                &mut global_inflight_bytes,
                                &mut paused_count,
                                &mut pending_data_count,
                                false,
                            )
                        {
                            if let Some(data) = old_reg.pending_data.take() {
                                recycle_pty_buffer(data);
                            }
                            need_resume_check = true;
                        }

                        // If pty_fd was reused from another stale PaneKey, clean up that old key
                        if let Some(mut stale_reg) = remove_registration(
                            epoll_fd,
                            pty_fd,
                            &mut fds,
                            &mut key_to_fd,
                            &mut write_buffers,
                            &has_buffered_writes,
                            &mut global_inflight_bytes,
                            &mut paused_count,
                            &mut pending_data_count,
                            true,
                        ) {
                            if let Some(data) = stale_reg.pending_data.take() {
                                recycle_pty_buffer(data);
                            }
                            need_resume_check = true;
                        }

                        // Set non-blocking on pty_fd
                        let _ = pty.set_nonblocking();

                        let start_paused = flow_control
                            && ((global_bg_paused && active_pane != Some(key))
                                || channel_backpressured);

                        let mut in_epoll = false;
                        if !start_paused {
                            let mut ep_event = libc::epoll_event {
                                events: (libc::EPOLLIN
                                    | libc::EPOLLRDHUP
                                    | libc::EPOLLHUP
                                    | libc::EPOLLERR)
                                    as u32,
                                u64: pty_fd as u64,
                            };
                            let ret = unsafe {
                                libc::epoll_ctl(
                                    epoll_fd,
                                    libc::EPOLL_CTL_ADD,
                                    pty_fd,
                                    &mut ep_event,
                                )
                            };
                            if ret < 0 {
                                let err = std::io::Error::last_os_error();
                                if err.raw_os_error() == Some(libc::EEXIST) {
                                    let mod_ret = unsafe {
                                        libc::epoll_ctl(
                                            epoll_fd,
                                            libc::EPOLL_CTL_MOD,
                                            pty_fd,
                                            &mut ep_event,
                                        )
                                    };
                                    if mod_ret < 0 {
                                        log::warn!(
                                            "epoll_ctl MOD fallback failed for PTY fd {}: {}",
                                            pty_fd,
                                            std::io::Error::last_os_error()
                                        );
                                        continue;
                                    }
                                    in_epoll = true;
                                } else {
                                    log::warn!(
                                        "epoll_ctl ADD failed for PTY fd {}: {}",
                                        pty_fd,
                                        err
                                    );
                                    continue;
                                }
                            } else {
                                in_epoll = true;
                            }
                        }

                        if start_paused {
                            paused_count += 1;
                        }
                        fds.insert(
                            pty_fd,
                            Registration {
                                key,
                                pty,
                                inflight_bytes: 0,
                                read_paused: start_paused,
                                in_epoll,
                                pending_data: None,
                                pending_exit: false,
                                large_read_hint: false,
                            },
                        );
                        key_to_fd.insert(key, pty_fd);
                    }
                    ReactorCommand::Unregister {
                        window_id,
                        tab_id,
                        pane_id,
                    } => {
                        let key = PaneKey {
                            window_id,
                            tab_id,
                            pane_id,
                        };
                        if let Some(pty_fd) = key_to_fd.remove(&key)
                            && let Some(mut reg) = remove_registration(
                                epoll_fd,
                                pty_fd,
                                &mut fds,
                                &mut key_to_fd,
                                &mut write_buffers,
                                &has_buffered_writes,
                                &mut global_inflight_bytes,
                                &mut paused_count,
                                &mut pending_data_count,
                                false,
                            )
                        {
                            if let Some(data) = reg.pending_data.take() {
                                recycle_pty_buffer(data);
                            }
                            need_resume_check = true;
                        }
                    }
                    ReactorCommand::Write {
                        window_id,
                        tab_id,
                        pane_id,
                        data,
                    } => {
                        let key = PaneKey {
                            window_id,
                            tab_id,
                            pane_id,
                        };
                        if let Some(&pty_fd) = key_to_fd.get(&key) {
                            let has_pending =
                                write_buffers.get(&pty_fd).is_some_and(|q| !q.is_empty());
                            if !has_pending {
                                let mut written = 0;
                                let mut closed = false;
                                while written < data.len() {
                                    let chunk = &data[written..];
                                    let res = unsafe {
                                        libc::write(
                                            pty_fd,
                                            chunk.as_ptr() as *const libc::c_void,
                                            chunk.len(),
                                        )
                                    };
                                    if res > 0 {
                                        written += res as usize;
                                    } else if res < 0 {
                                        let err = std::io::Error::last_os_error();
                                        if err.raw_os_error() == Some(libc::EINTR) {
                                            continue;
                                        }
                                        if err.raw_os_error() == Some(libc::EAGAIN)
                                            || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                                        {
                                            break;
                                        }
                                        log::warn!("PTY write error on fd {}: {}", pty_fd, err);
                                        closed = true;
                                        break;
                                    } else {
                                        break;
                                    }
                                }

                                if closed {
                                    if let Some(mut reg) = remove_registration(
                                        epoll_fd,
                                        pty_fd,
                                        &mut fds,
                                        &mut key_to_fd,
                                        &mut write_buffers,
                                        &has_buffered_writes,
                                        &mut global_inflight_bytes,
                                        &mut paused_count,
                                        &mut pending_data_count,
                                        true,
                                    ) {
                                        if let Some(pending) = reg.pending_data.take() {
                                            recycle_pty_buffer(pending);
                                        }
                                        need_resume_check = true;
                                    }
                                    let _ = proxy.try_send(CustomEvent::PtyExit {
                                        window_id: key.window_id,
                                        tab_id: key.tab_id,
                                        pane_id: key.pane_id,
                                    });
                                } else if written < data.len() {
                                    let queue = write_buffers.entry(pty_fd).or_default();
                                    let dropped = queue.push_owned(data, written);
                                    if dropped > 0 {
                                        log::warn!(
                                            "Dropping {} bytes exceeding MAX_PTY_WRITE_QUEUE_BYTES on fd {}",
                                            dropped,
                                            pty_fd
                                        );
                                    }
                                    if !queue.is_empty() {
                                        has_buffered_writes.store(true, Ordering::Release);
                                        if let Some(reg) = fds.get_mut(&pty_fd) {
                                            let read_enabled = !reg.read_paused;
                                            update_epoll_interest(
                                                epoll_fd,
                                                pty_fd,
                                                &mut reg.in_epoll,
                                                read_enabled,
                                                true,
                                            );
                                        }
                                    } else {
                                        write_buffers.remove(&pty_fd);
                                    }
                                }
                            } else if let Some(queue) = write_buffers.get_mut(&pty_fd) {
                                let dropped = queue.push_owned(data, 0);
                                if dropped > 0 {
                                    log::warn!(
                                        "Dropping {} bytes exceeding MAX_PTY_WRITE_QUEUE_BYTES on fd {}",
                                        dropped,
                                        pty_fd
                                    );
                                }
                                if !queue.is_empty() {
                                    has_buffered_writes.store(true, Ordering::Release);
                                    if let Some(reg) = fds.get_mut(&pty_fd) {
                                        let read_enabled = !reg.read_paused;
                                        update_epoll_interest(
                                            epoll_fd,
                                            pty_fd,
                                            &mut reg.in_epoll,
                                            read_enabled,
                                            true,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    ReactorCommand::AckRead {
                        window_id,
                        tab_id,
                        pane_id,
                        bytes,
                    } => {
                        let key = PaneKey {
                            window_id,
                            tab_id,
                            pane_id,
                        };
                        if let Some(&pty_fd) = key_to_fd.get(&key)
                            && let Some(reg) = fds.get_mut(&pty_fd)
                        {
                            let dec = bytes.min(reg.inflight_bytes);
                            reg.inflight_bytes = reg.inflight_bytes.saturating_sub(dec);
                            global_inflight_bytes = global_inflight_bytes.saturating_sub(dec);
                            if reg.read_paused
                                && reg.pending_data.is_none()
                                && !reg.pending_exit
                                && !channel_backpressured
                                && reg.inflight_bytes <= PTY_INFLIGHT_LOW_WATER
                                && (!flow_control
                                    || active_pane == Some(reg.key)
                                        && global_inflight_bytes < PTY_GLOBAL_INFLIGHT_HIGH_WATER
                                    || !global_bg_paused)
                            {
                                set_read_paused(reg, false, &mut paused_count);
                                let write_enabled =
                                    write_buffers.get(&pty_fd).is_some_and(|q| !q.is_empty());
                                update_epoll_interest(
                                    epoll_fd,
                                    pty_fd,
                                    &mut reg.in_epoll,
                                    true,
                                    write_enabled,
                                );
                            }
                            need_resume_check = true;
                        }
                    }
                    ReactorCommand::SetActivePane { key } => {
                        let prev = active_pane;
                        active_pane = key;
                        if prev != active_pane && flow_control {
                            if let Some(prev_key) = prev
                                && global_bg_paused
                                && let Some(&prev_fd) = key_to_fd.get(&prev_key)
                                && let Some(prev_reg) = fds.get_mut(&prev_fd)
                                && !prev_reg.read_paused
                            {
                                set_read_paused(prev_reg, true, &mut paused_count);
                                let write_enabled =
                                    write_buffers.get(&prev_fd).is_some_and(|q| !q.is_empty());
                                update_epoll_interest(
                                    epoll_fd,
                                    prev_fd,
                                    &mut prev_reg.in_epoll,
                                    false,
                                    write_enabled,
                                );
                            }
                            if let Some(new_key) = active_pane
                                && let Some(&new_fd) = key_to_fd.get(&new_key)
                                && let Some(new_reg) = fds.get_mut(&new_fd)
                                && new_reg.read_paused
                                && new_reg.pending_data.is_none()
                                && !new_reg.pending_exit
                                && !channel_backpressured
                                && new_reg.inflight_bytes < PTY_INFLIGHT_HIGH_WATER
                                && global_inflight_bytes < PTY_GLOBAL_INFLIGHT_HIGH_WATER
                            {
                                set_read_paused(new_reg, false, &mut paused_count);
                                let write_enabled =
                                    write_buffers.get(&new_fd).is_some_and(|q| !q.is_empty());
                                update_epoll_interest(
                                    epoll_fd,
                                    new_fd,
                                    &mut new_reg.in_epoll,
                                    true,
                                    write_enabled,
                                );
                            }
                        }
                    }
                    ReactorCommand::ResumeChannel => {
                        need_resume_check = true;
                    }
                    ReactorCommand::Shutdown => {
                        break 'reactor;
                    }
                }
            }
            if write_buffers.is_empty() {
                has_buffered_writes.store(false, Ordering::Release);
            }
            if need_resume_check {
                flush_pending_data(
                    epoll_fd,
                    &mut fds,
                    &mut key_to_fd,
                    &mut write_buffers,
                    &has_buffered_writes,
                    &proxy,
                    &mut global_inflight_bytes,
                    &mut channel_backpressured,
                    &mut resume_rr_cursor,
                    &mut paused_count,
                    &mut pending_data_count,
                    &mut pending_fds_scratch,
                );
                maybe_resume_paused_panes(
                    epoll_fd,
                    &mut fds,
                    &write_buffers,
                    active_pane,
                    flow_control,
                    global_inflight_bytes,
                    &mut global_bg_paused,
                    channel_backpressured,
                    &mut resume_rr_cursor,
                    &mut paused_count,
                    &mut paused_fds_scratch,
                );
            }
        }

        for i in 0..nfds as usize {
            let ev = events[i];
            let fd = ev.u64 as RawFd;
            if fd == wake_raw_fd {
                continue;
            }

            if let Some(key) = fds.get(&fd).map(|r| r.key) {
                // 1. Flush pending write queue if writable
                if (ev.events & libc::EPOLLOUT as u32) != 0 {
                    let mut closed = false;
                    if let Some(queue) = write_buffers.get_mut(&fd) {
                        while !queue.is_empty() {
                            let first = queue.front_slice();
                            let chunk_len = first.len().min(32768);
                            let res = unsafe {
                                libc::write(fd, first.as_ptr() as *const libc::c_void, chunk_len)
                            };
                            if res > 0 {
                                queue.consume(res as usize);
                            } else if res < 0 {
                                let err = std::io::Error::last_os_error();
                                if err.raw_os_error() == Some(libc::EINTR) {
                                    continue;
                                }
                                if err.raw_os_error() == Some(libc::EAGAIN)
                                    || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                                {
                                    break;
                                }
                                log::warn!("PTY write flush error on fd {}: {}", fd, err);
                                closed = true;
                                break;
                            } else {
                                break;
                            }
                        }
                        if closed {
                            if let Some(mut reg) = remove_registration(
                                epoll_fd,
                                fd,
                                &mut fds,
                                &mut key_to_fd,
                                &mut write_buffers,
                                &has_buffered_writes,
                                &mut global_inflight_bytes,
                                &mut paused_count,
                                &mut pending_data_count,
                                true,
                            ) {
                                if let Some(pending) = reg.pending_data.take() {
                                    recycle_pty_buffer(pending);
                                }
                                maybe_resume_paused_panes(
                                    epoll_fd,
                                    &mut fds,
                                    &write_buffers,
                                    active_pane,
                                    flow_control,
                                    global_inflight_bytes,
                                    &mut global_bg_paused,
                                    channel_backpressured,
                                    &mut resume_rr_cursor,
                                    &mut paused_count,
                                    &mut paused_fds_scratch,
                                );
                            }

                            let _ = proxy.try_send(CustomEvent::PtyExit {
                                window_id: key.window_id,
                                tab_id: key.tab_id,
                                pane_id: key.pane_id,
                            });
                            continue;
                        } else if queue.is_empty() {
                            write_buffers.remove(&fd);
                            if write_buffers.is_empty() {
                                has_buffered_writes.store(false, Ordering::Release);
                            }
                            if let Some(reg) = fds.get_mut(&fd) {
                                let read_enabled = !reg.read_paused;
                                update_epoll_interest(
                                    epoll_fd,
                                    fd,
                                    &mut reg.in_epoll,
                                    read_enabled,
                                    false,
                                );
                            }
                        }
                    } else if let Some(reg) = fds.get_mut(&fd) {
                        let read_enabled = !reg.read_paused;
                        update_epoll_interest(epoll_fd, fd, &mut reg.in_epoll, read_enabled, false);
                    }
                }

                let mut exit_detected = false;
                let mut just_triggered_global_bg_pause = false;
                if (ev.events
                    & (libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLHUP | libc::EPOLLERR) as u32)
                    != 0
                    && let Some(reg) = fds.get_mut(&fd)
                {
                    let is_active = active_pane == Some(reg.key);
                    let mut batch: Option<crate::pty::PtyReadBuffer> = None;
                    let mut read_bytes_this_turn = 0usize;
                    let mut stopped_early = false;

                    if can_read_reg(
                        reg,
                        active_pane,
                        flow_control,
                        global_inflight_bytes,
                        global_bg_paused,
                        channel_backpressured,
                    ) {
                        loop {
                            let buf = batch.get_or_insert_with(|| {
                                let want = if reg.large_read_hint {
                                    PTY_BUFFER_SIZE
                                } else {
                                    SMALL_PTY_BUFFER_SIZE
                                };
                                acquire_pty_read_buffer_for_len(want)
                            });
                            match buf.read_with(|spare| reg.pty.read_uninit(spare)) {
                                Ok(0) => {
                                    // EOF
                                    exit_detected = true;
                                    break;
                                }
                                Ok(n) => {
                                    read_bytes_this_turn += n;
                                    if n < SMALL_PTY_BUFFER_SIZE && read_bytes_this_turn < SMALL_PTY_BUFFER_SIZE {
                                        reg.large_read_hint = false;
                                    }
                                    if buf.is_full() {
                                        if buf.capacity() < PTY_BUFFER_SIZE {
                                            reg.large_read_hint = true;
                                            let mut large = acquire_pty_read_buffer();
                                            large.extend_from_slice(buf.as_slice());
                                            if let Some(old) = batch.replace(large) {
                                                recycle_pty_buffer(old.into_vec());
                                            }
                                        } else {
                                            reg.large_read_hint = true;
                                            let send_buf = batch.take().unwrap().into_vec();
                                            let send_len = send_buf.len();
                                            match proxy.try_send(CustomEvent::PtyData {
                                                window_id: key.window_id,
                                                tab_id: key.tab_id,
                                                pane_id: key.pane_id,
                                                data: send_buf,
                                            }) {
                                                Ok(()) => {
                                                    if flow_control {
                                                        reg.inflight_bytes = reg
                                                            .inflight_bytes
                                                            .saturating_add(send_len);
                                                        global_inflight_bytes =
                                                            global_inflight_bytes
                                                                .saturating_add(send_len);
                                                    }
                                                }
                                                Err(TrySendEventError::Full(
                                                    CustomEvent::PtyData { data, .. },
                                                )) => {
                                                    set_pending_data(
                                                        reg,
                                                        Some(data),
                                                        &mut pending_data_count,
                                                    );
                                                    reg.inflight_bytes = reg
                                                        .inflight_bytes
                                                        .saturating_add(send_len);
                                                    global_inflight_bytes = global_inflight_bytes
                                                        .saturating_add(send_len);
                                                    channel_backpressured = true;
                                                    set_read_paused(reg, true, &mut paused_count);
                                                    stopped_early = true;
                                                    break;
                                                }
                                                Err(TrySendEventError::Disconnected(
                                                    CustomEvent::PtyData { data, .. },
                                                )) => {
                                                    recycle_pty_buffer(data);
                                                    stopped_early = true;
                                                    break;
                                                }
                                                Err(_) => {}
                                            }
                                        }
                                    }

                                    let cur_len = batch.as_ref().map_or(0, |b| b.len());
                                    let global_limit_hit = flow_control
                                        && if is_active {
                                            global_inflight_bytes.saturating_add(cur_len)
                                                >= PTY_GLOBAL_INFLIGHT_HIGH_WATER
                                        } else {
                                            global_inflight_bytes.saturating_add(cur_len)
                                                >= PTY_GLOBAL_BG_HIGH_WATER
                                        };
                                    if read_bytes_this_turn >= MAX_PTY_READ_BYTES_PER_TURN
                                        || (flow_control
                                            && reg.inflight_bytes.saturating_add(cur_len)
                                                >= PTY_INFLIGHT_HIGH_WATER)
                                        || global_limit_hit
                                    {
                                        stopped_early = true;
                                        break;
                                    }
                                }
                                Err(e)
                                    if e.raw_os_error() == Some(libc::EAGAIN)
                                        || e.raw_os_error() == Some(libc::EWOULDBLOCK) =>
                                {
                                    break;
                                }
                                Err(e) if e.raw_os_error() == Some(libc::EINTR) => {
                                    continue;
                                }
                                Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                                    // Standard Linux PTY slave close produces EIO on master read
                                    exit_detected = true;
                                    break;
                                }
                                Err(e) => {
                                    log::warn!("PTY read error on fd {}: {}", fd, e);
                                    exit_detected = true;
                                    break;
                                }
                            }
                        }
                    } else {
                        stopped_early = true;
                    }

                    if read_bytes_this_turn > SMALL_PTY_BUFFER_SIZE {
                        reg.large_read_hint = true;
                    }

                    if let Some(batch) = batch {
                        if !batch.is_empty() && reg.pending_data.is_none() {
                            let send_buf = batch.into_vec();
                            let send_len = send_buf.len();
                            match proxy.try_send(CustomEvent::PtyData {
                                window_id: key.window_id,
                                tab_id: key.tab_id,
                                pane_id: key.pane_id,
                                data: send_buf,
                            }) {
                                Ok(()) => {
                                    if flow_control {
                                        reg.inflight_bytes =
                                            reg.inflight_bytes.saturating_add(send_len);
                                        global_inflight_bytes =
                                            global_inflight_bytes.saturating_add(send_len);
                                    }
                                }
                                Err(TrySendEventError::Full(CustomEvent::PtyData {
                                    data,
                                    ..
                                })) => {
                                    set_pending_data(reg, Some(data), &mut pending_data_count);
                                    reg.inflight_bytes =
                                        reg.inflight_bytes.saturating_add(send_len);
                                    global_inflight_bytes =
                                        global_inflight_bytes.saturating_add(send_len);
                                    channel_backpressured = true;
                                    set_read_paused(reg, true, &mut paused_count);
                                    stopped_early = true;
                                }
                                Err(TrySendEventError::Disconnected(CustomEvent::PtyData {
                                    data,
                                    ..
                                })) => {
                                    recycle_pty_buffer(data);
                                    stopped_early = true;
                                }
                                Err(_) => {}
                            }
                        } else {
                            recycle_pty_buffer(batch.into_vec());
                        }
                    }

                    if flow_control
                        && !global_bg_paused
                        && global_inflight_bytes >= PTY_GLOBAL_BG_HIGH_WATER
                    {
                        global_bg_paused = true;
                        just_triggered_global_bg_pause = true;
                    }

                    let should_pause_reg = reg.pending_data.is_some()
                        || channel_backpressured
                        || (flow_control
                            && !exit_detected
                            && (reg.inflight_bytes >= PTY_INFLIGHT_HIGH_WATER
                                || (!is_active && global_bg_paused)
                                || (is_active
                                    && global_inflight_bytes >= PTY_GLOBAL_INFLIGHT_HIGH_WATER)));

                    if should_pause_reg && !reg.read_paused {
                        set_read_paused(reg, true, &mut paused_count);
                        let write_enabled = write_buffers.get(&fd).is_some_and(|q| !q.is_empty());
                        update_epoll_interest(
                            epoll_fd,
                            fd,
                            &mut reg.in_epoll,
                            false,
                            write_enabled,
                        );
                    }

                    if !exit_detected
                        && !stopped_early
                        && (ev.events & (libc::EPOLLHUP | libc::EPOLLRDHUP | libc::EPOLLERR) as u32)
                            != 0
                    {
                        if (ev.events & libc::EPOLLERR as u32) != 0 {
                            exit_detected = true;
                        } else if (ev.events & libc::EPOLLHUP as u32) != 0 {
                            let mut avail: libc::c_int = 0;
                            let ioctl_res =
                                unsafe { libc::ioctl(fd, libc::FIONREAD, &mut avail) };
                            if ioctl_res == 0 && avail == 0 {
                                exit_detected = true;
                            }
                        }
                    }
                }

                if just_triggered_global_bg_pause {
                    pause_non_active_panes(
                        epoll_fd,
                        &mut fds,
                        &write_buffers,
                        active_pane,
                        &mut paused_count,
                    );
                }

                if exit_detected {
                    let deferred_exit = if let Some(reg) = fds.get_mut(&fd)
                        && reg.pending_data.is_some()
                    {
                        reg.pending_exit = true;
                        set_read_paused(reg, true, &mut paused_count);
                        let write_enabled = write_buffers.get(&fd).is_some_and(|q| !q.is_empty());
                        update_epoll_interest(
                            epoll_fd,
                            fd,
                            &mut reg.in_epoll,
                            false,
                            write_enabled,
                        );
                        true
                    } else {
                        false
                    };

                    if !deferred_exit {
                        let exiting_pid = remove_registration(
                            epoll_fd,
                            fd,
                            &mut fds,
                            &mut key_to_fd,
                            &mut write_buffers,
                            &has_buffered_writes,
                            &mut global_inflight_bytes,
                            &mut paused_count,
                            &mut pending_data_count,
                            true,
                        )
                        .and_then(|r| r.pty.child_pid);

                        if let Some(pid) = exiting_pid {
                            crate::pty::master::reap_child_or_defer(pid);
                        }

                        maybe_resume_paused_panes(
                            epoll_fd,
                            &mut fds,
                            &write_buffers,
                            active_pane,
                            flow_control,
                            global_inflight_bytes,
                            &mut global_bg_paused,
                            channel_backpressured,
                            &mut resume_rr_cursor,
                            &mut paused_count,
                            &mut paused_fds_scratch,
                        );

                        let _ = proxy.try_send(CustomEvent::PtyExit {
                            window_id: key.window_id,
                            tab_id: key.tab_id,
                            pane_id: key.pane_id,
                        });
                    }
                }
            }
        }
    }

    is_stopped.store(true, Ordering::Release);

    // Cleanup remaining descriptors from epoll
    for pty_fd in fds.keys() {
        unsafe {
            libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_DEL, *pty_fd, std::ptr::null_mut());
        }
    }
    unsafe {
        libc::epoll_ctl(
            epoll_fd,
            libc::EPOLL_CTL_DEL,
            wake_raw_fd,
            std::ptr::null_mut(),
        );
    }
    // _epoll_guard automatically closes epoll_fd on drop!
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::FromRawFd;
    use std::time::Duration;

    fn create_test_pipe() -> (Arc<PtyMaster>, File) {
        let mut fds = [0; 2];
        let res =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(res, 0);

        let pty = Arc::new(PtyMaster::new(fds[0], None));
        let write_end = unsafe { File::from_raw_fd(fds[1]) };
        (pty, write_end)
    }

    #[test]
    fn test_reactor_single_pty_and_batch_ordering() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty, mut write_end) = create_test_pipe();
        reactor.register(1, 0, 0, pty).expect("register failed");

        let msg = b"Hello from reactor pipe test!\n";
        write_end.write_all(msg).unwrap();

        let event = receiver
            .recv_timeout(Duration::from_millis(500))
            .expect("recv timed out");

        match event {
            CustomEvent::PtyData {
                window_id,
                tab_id,
                pane_id,
                data,
            } => {
                assert_eq!(window_id, 1);
                assert_eq!(tab_id, 0);
                assert_eq!(pane_id, 0);
                assert_eq!(data.as_slice(), msg);
            }
            _ => panic!("Expected PtyData event"),
        }
    }

    #[test]
    fn test_reactor_multiple_ptys_routing() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty1, mut write1) = create_test_pipe();
        let (pty2, mut write2) = create_test_pipe();

        reactor.register(1, 10, 100, pty1).unwrap();
        reactor.register(1, 10, 200, pty2).unwrap();

        write1.write_all(b"pane1_data").unwrap();
        write2.write_all(b"pane2_data").unwrap();

        let mut received = HashMap::new();
        for _ in 0..2 {
            let event = receiver.recv_timeout(Duration::from_millis(500)).unwrap();
            if let CustomEvent::PtyData { pane_id, data, .. } = event {
                received.insert(pane_id, data);
            }
        }

        assert_eq!(
            received.get(&100).map(|v| v.as_slice()),
            Some(&b"pane1_data"[..])
        );
        assert_eq!(
            received.get(&200).map(|v| v.as_slice()),
            Some(&b"pane2_data"[..])
        );
    }

    #[test]
    fn test_reactor_eof_and_exit() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty, write_end) = create_test_pipe();
        reactor.register(1, 0, 42, pty).unwrap();

        // Drop write end to trigger EOF / hangup
        drop(write_end);

        let event = receiver
            .recv_timeout(Duration::from_millis(500))
            .expect("recv timed out");

        match event {
            CustomEvent::PtyExit {
                window_id,
                tab_id,
                pane_id,
            } => {
                assert_eq!(window_id, 1);
                assert_eq!(tab_id, 0);
                assert_eq!(pane_id, 42);
            }
            _ => panic!("Expected PtyExit event on EOF"),
        }
    }

    #[test]
    fn test_reactor_unregister_prevents_events() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty, mut write_end) = create_test_pipe();
        let pty_keepalive = pty.clone();
        reactor.register(1, 0, 5, pty).unwrap();
        // Give reactor time to register
        thread::sleep(Duration::from_millis(20));

        reactor.unregister(1, 0, 5).unwrap();
        // Give reactor time to unregister
        thread::sleep(Duration::from_millis(20));

        write_end.write_all(b"should not arrive").unwrap();

        let event = receiver.recv_timeout(Duration::from_millis(100));
        assert!(event.is_err(), "Expected no events after unregister");
        drop(pty_keepalive);
    }

    #[test]
    fn test_reactor_duplicate_registration_and_unknown_unregister() {
        let (sender, _) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty1, _) = create_test_pipe();
        let (pty2, _) = create_test_pipe();

        // Duplicate registration for same key
        assert!(reactor.register(1, 0, 1, pty1).is_ok());
        assert!(reactor.register(1, 0, 1, pty2).is_ok());

        // Unregister unknown key (should gracefully no-op)
        assert!(reactor.unregister(99, 99, 99).is_ok());
    }

    #[test]
    fn test_reactor_clean_shutdown() {
        let (sender, _) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty, _) = create_test_pipe();
        reactor.register(1, 0, 0, pty).unwrap();

        reactor.shutdown();
        assert!(reactor.handle().is_stopped.load(Ordering::Acquire));
        // Calling shutdown again should be safe and idempotent
        reactor.shutdown();
    }

    #[test]
    fn test_reactor_large_burst_and_bounded_buffers() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");

        let (pty, mut write_end) = create_test_pipe();
        reactor.register(1, 0, 10, pty).unwrap();

        // Write 150KB of deterministic data in chunks in a background thread to prevent pipe buffer stall
        let total_bytes = 150 * 1024;
        let test_data: Vec<u8> = (0..total_bytes).map(|i| (i % 251) as u8).collect();
        let data_to_write = test_data.clone();

        let writer_thread = thread::spawn(move || {
            let mut offset = 0;
            while offset < data_to_write.len() {
                let chunk_size = (data_to_write.len() - offset).min(8192);
                write_end
                    .write_all(&data_to_write[offset..offset + chunk_size])
                    .unwrap();
                offset += chunk_size;
            }
        });

        let mut received_bytes = Vec::with_capacity(total_bytes);
        while received_bytes.len() < total_bytes {
            let event = receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("recv timed out during burst");
            match event {
                CustomEvent::PtyData { data, .. } => {
                    assert!(
                        data.len() <= PTY_BUFFER_SIZE,
                        "Data chunk must be bounded by PTY_BUFFER_SIZE"
                    );
                    received_bytes.extend_from_slice(&data);
                    recycle_pty_buffer(data);
                }
                _ => panic!("Expected PtyData during burst test"),
            }
        }

        writer_thread.join().unwrap();
        assert_eq!(received_bytes.len(), test_data.len());
        assert_eq!(
            received_bytes, test_data,
            "Burst data must be completely lossless and retain ordering"
        );
    }

    #[test]
    fn test_reactor_async_write_queue_large_burst() {
        let (sender, _receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let reactor = PtyReactor::new(proxy).expect("PtyReactor::new failed");
        let handle = reactor.handle();

        let mut fds = [0; 2];
        let res =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(res, 0);

        // fds[1] is write end, wrapped in PtyMaster
        let pty = Arc::new(PtyMaster::new(fds[1], None));
        let mut read_end = unsafe { File::from_raw_fd(fds[0]) };

        handle.register(1, 0, 77, pty).expect("register failed");

        // 200KB of test data (far exceeds default 64KB Linux pipe buffer capacity, forcing EPOLLOUT queue)
        let total_bytes = 200 * 1024;
        let test_data: Vec<u8> = (0..total_bytes).map(|i| (i % 251) as u8).collect();

        let mut reader_buf = vec![0u8; total_bytes];
        let reader_thread = thread::spawn(move || {
            use std::io::Read;
            read_end.read_exact(&mut reader_buf).unwrap();
            reader_buf
        });

        // Queue the large write through reactor
        handle.write(1, 0, 77, test_data.clone()).unwrap();

        let received = reader_thread.join().unwrap();
        assert_eq!(received.len(), test_data.len());
        assert_eq!(
            received, test_data,
            "Async write queue must deliver burst data completely and losslessly"
        );
    }

    #[test]
    fn test_write_queue_preserves_order_across_short_writes() {
        let mut q = WriteQueue::default();
        let mut expected = Vec::new();

        let c1: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
        let offset1 = 1234;
        expected.extend_from_slice(&c1[offset1..]);
        assert_eq!(q.push_owned(c1, offset1), 0);

        let c2: Vec<u8> = (0..20_000).map(|i| ((i + 17) % 251) as u8).collect();
        expected.extend_from_slice(&c2);
        assert_eq!(q.push_owned(c2, 0), 0);

        let c3 = b"tail-bytes".to_vec();
        expected.extend_from_slice(&c3);
        assert_eq!(q.push_owned(c3, 0), 0);

        let pattern = [1usize, 7, 13_337, 32_768];
        let mut out = Vec::with_capacity(expected.len());
        let mut idx = 0usize;
        while !q.is_empty() {
            let first = q.front_slice();
            let take = first.len().min(pattern[idx % pattern.len()]);
            idx += 1;
            out.extend_from_slice(&first[..take]);
            q.consume(take);
        }

        assert_eq!(out, expected);
        assert_eq!(q.len(), 0);
        assert_eq!(q.chunk_count(), 0);
    }

    #[test]
    fn test_write_queue_enforces_16mib_cap_and_drops_excess() {
        let mut q = WriteQueue::default();
        let chunk_size = 5 * 1024 * 1024;
        let offset = 1024;
        let mut expected = Vec::new();
        let mut total_dropped = 0usize;

        for i in 0..4u8 {
            let chunk = vec![i.wrapping_add(1); chunk_size + offset];
            let rem = chunk.len() - offset;
            let avail = MAX_PTY_WRITE_QUEUE_BYTES.saturating_sub(expected.len());
            let keep = rem.min(avail);
            expected.extend_from_slice(&chunk[offset..offset + keep]);
            total_dropped += q.push_owned(chunk, offset);
        }

        assert_eq!(q.len(), MAX_PTY_WRITE_QUEUE_BYTES);
        assert_eq!(total_dropped, 4 * chunk_size - MAX_PTY_WRITE_QUEUE_BYTES);

        let mut out = Vec::with_capacity(MAX_PTY_WRITE_QUEUE_BYTES);
        while !q.is_empty() {
            let first = q.front_slice();
            let len = first.len();
            out.extend_from_slice(first);
            q.consume(len);
        }
        assert_eq!(out, expected);
        assert_eq!(q.chunk_count(), 0);
    }

    #[test]
    fn test_write_queue_releases_completed_chunks_and_coalesces_small_appends() {
        let mut q = WriteQueue::default();
        // Large chunk is stored separately
        assert_eq!(q.push_owned(vec![b'A'; 8192], 0), 0);
        assert_eq!(q.chunk_count(), 1);
        // Drain it completely -> immediately released
        q.consume(8192);
        assert_eq!(q.chunk_count(), 0);
        assert!(q.is_empty());

        // Small appends coalesce into a single tail chunk up to SMALL_WRITE_COALESCE_CAP
        for _ in 0..100 {
            assert_eq!(q.push_owned(vec![b'x'; 16], 0), 0);
        }
        assert_eq!(q.len(), 1600);
        assert_eq!(q.chunk_count(), 1);
    }

    #[test]
    fn test_reactor_flow_control_pauses_at_high_water_and_resumes_on_ack() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new_with_flow_control(proxy).expect("PtyReactor failed");
        let handle = reactor.handle();

        let (pty, mut write_end) = create_test_pipe();
        handle.register(1, 0, 55, pty).unwrap();

        // Write 3 MiB (exceeds PTY_INFLIGHT_HIGH_WATER = 2 MiB)
        let total_bytes = 3 * 1024 * 1024;
        let writer_thread = thread::spawn(move || {
            let chunk = vec![b'K'; 64 * 1024];
            let mut sent = 0;
            while sent < total_bytes {
                let n = (total_bytes - sent).min(chunk.len());
                write_end.write_all(&chunk[..n]).unwrap();
                sent += n;
            }
        });

        // Drain initial events without sending ack_read: reactor must pause around 2 MiB
        let mut received_before_ack = 0usize;
        while let Ok(ev) = receiver.recv_timeout(Duration::from_millis(120)) {
            if let CustomEvent::PtyData { data, .. } = ev {
                received_before_ack += data.len();
                recycle_pty_buffer(data);
                if received_before_ack >= PTY_INFLIGHT_HIGH_WATER + PTY_BUFFER_SIZE {
                    break;
                }
            }
        }
        assert!(
            received_before_ack >= PTY_INFLIGHT_HIGH_WATER && received_before_ack < total_bytes,
            "Flow control must pause reads near high-water mark (got {}/{})",
            received_before_ack,
            total_bytes
        );

        // Acknowledge received bytes so reactor resumes reading remaining data
        handle.ack_read(1, 0, 55, received_before_ack);
        let mut total_received = received_before_ack;
        while total_received < total_bytes {
            match receiver.recv_timeout(Duration::from_secs(2)) {
                Ok(CustomEvent::PtyData { data, .. }) => {
                    let len = data.len();
                    total_received += len;
                    recycle_pty_buffer(data);
                    handle.ack_read(1, 0, 55, len);
                }
                Ok(_) => {}
                Err(e) => panic!("Timed out waiting after ack_read: {}", e),
            }
        }

        writer_thread.join().unwrap();
        reactor.shutdown();
        assert_eq!(total_received, total_bytes);
    }

    #[test]
    fn test_flow_control_pause_with_hangup_does_not_spin_and_drains_on_ack() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new_with_flow_control(proxy).expect("new_with_flow_control");
        let handle = reactor.handle();

        let (pty, mut write_end) = create_test_pipe();
        reactor.register(1, 0, 77, pty).expect("register");

        // Write just over high water (2 MiB + 64 KiB) so the remaining <= 64 KiB fits in the
        // AF_UNIX socket buffer and writer exits+closes write_end immediately while reads pause.
        let total_bytes = PTY_INFLIGHT_HIGH_WATER + 64 * 1024;
        let writer = thread::spawn(move || {
            let chunk = vec![b'X'; 64 * 1024];
            let mut sent = 0;
            while sent < total_bytes {
                let n = (total_bytes - sent).min(chunk.len());
                write_end.write_all(&chunk[..n]).unwrap();
                sent += n;
            }
            // Drop write_end immediately after exceeding high water to trigger EPOLLHUP while paused
        });

        let mut received = 0usize;
        while let Ok(ev) = receiver.recv_timeout(Duration::from_millis(200)) {
            if let CustomEvent::PtyData { data, .. } = ev {
                received += data.len();
                recycle_pty_buffer(data);
                if received >= PTY_INFLIGHT_HIGH_WATER + PTY_BUFFER_SIZE {
                    break;
                }
            }
        }
        writer.join().unwrap();
        assert!(received >= PTY_INFLIGHT_HIGH_WATER);

        // Give reactor a brief moment while paused+hungup; it must not spin or drop remaining data
        thread::sleep(Duration::from_millis(50));

        // AckRead resumes reading, drains remaining bytes, and then delivers PtyExit
        handle.ack_read(1, 0, 77, received);
        let mut saw_exit = false;
        while !saw_exit {
            match receiver.recv_timeout(Duration::from_secs(2)) {
                Ok(CustomEvent::PtyData { data, .. }) => {
                    let len = data.len();
                    received += len;
                    recycle_pty_buffer(data);
                    handle.ack_read(1, 0, 77, len);
                }
                Ok(CustomEvent::PtyExit { pane_id: 77, .. }) => {
                    saw_exit = true;
                }
                Ok(_) => {}
                Err(e) => panic!("Timed out draining paused+hungup pipe: {}", e),
            }
        }
        assert_eq!(received, total_bytes);
        reactor.shutdown();
    }

    #[test]
    fn test_reactor_global_flow_control_caps_aggregate_and_reserves_active_headroom() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new_with_flow_control(proxy).expect("new_with_flow_control");
        let handle = reactor.handle();

        // Register 4 background panes and 1 active pane
        let mut bg_writers = Vec::new();
        for pane_id in 1..=4u64 {
            let (pty, writer) = create_test_pipe();
            handle.register(1, 0, pane_id, pty).unwrap();
            bg_writers.push((pane_id, writer));
        }
        let (active_pty, mut active_writer) = create_test_pipe();
        let active_key = PaneKey {
            window_id: 1,
            tab_id: 0,
            pane_id: 99,
        };
        handle
            .register(active_key.window_id, active_key.tab_id, active_key.pane_id, active_pty)
            .unwrap();
        handle.set_active_pane(Some(active_key));
        thread::sleep(Duration::from_millis(20));

        // Flood 2 MiB into each of the 4 background panes (8 MiB total attempted)
        let per_pane_bytes = 2 * 1024 * 1024;
        let writer_threads: Vec<_> = bg_writers
            .into_iter()
            .map(|(pane_id, mut w)| {
                thread::spawn(move || {
                    let chunk = vec![pane_id as u8; 64 * 1024];
                    let mut sent = 0usize;
                    while sent < per_pane_bytes {
                        let n = (per_pane_bytes - sent).min(chunk.len());
                        if w.write_all(&chunk[..n]).is_err() {
                            break;
                        }
                        sent += n;
                    }
                })
            })
            .collect();

        // Drain without acking: aggregate background bytes must pause near PTY_GLOBAL_BG_HIGH_WATER (6 MiB)
        let mut bg_received = 0usize;
        let mut bg_by_pane: HashMap<u64, usize> = HashMap::new();
        while let Ok(ev) = receiver.recv_timeout(Duration::from_millis(150)) {
            if let CustomEvent::PtyData { pane_id, data, .. } = ev {
                let len = data.len();
                recycle_pty_buffer(data);
                if pane_id != 99 {
                    bg_received += len;
                    *bg_by_pane.entry(pane_id).or_default() += len;
                }
            }
        }
        assert!(
            bg_received >= PTY_GLOBAL_BG_HIGH_WATER
                && bg_received < 4 * per_pane_bytes,
            "Global background flow control must pause near 6 MiB (got {} / {})",
            bg_received,
            4 * per_pane_bytes
        );

        // Active pane must still deliver immediately using reserved 2 MiB headroom
        let active_msg = b"active-echo-ok";
        active_writer.write_all(active_msg).unwrap();
        let active_ev = receiver
            .recv_timeout(Duration::from_millis(500))
            .expect("Active pane must not be starved by global background pause");
        match active_ev {
            CustomEvent::PtyData { pane_id, data, .. } => {
                assert_eq!(pane_id, 99);
                assert_eq!(data.as_slice(), active_msg);
                handle.ack_read(1, 0, 99, data.len());
                recycle_pty_buffer(data);
            }
            _ => panic!("Expected active pane PtyData"),
        }

        // Ack all background bytes and drain remaining output losslessly
        for (pane_id, bytes) in bg_by_pane {
            handle.ack_read(1, 0, pane_id, bytes);
        }
        while bg_received < 4 * per_pane_bytes {
            match receiver.recv_timeout(Duration::from_secs(3)) {
                Ok(CustomEvent::PtyData { pane_id, data, .. }) => {
                    let len = data.len();
                    recycle_pty_buffer(data);
                    if pane_id != 99 {
                        bg_received += len;
                    }
                    handle.ack_read(1, 0, pane_id, len);
                }
                Ok(_) => {}
                Err(e) => panic!(
                    "Timed out draining remaining background bytes ({}/{}): {}",
                    bg_received,
                    4 * per_pane_bytes,
                    e
                ),
            }
        }

        for t in writer_threads {
            t.join().unwrap();
        }
        reactor.shutdown();
    }

    #[test]
    fn test_reactor_channel_full_preserves_data_and_defers_exit() {
        let queue = crate::app::app::BoundedEventQueue::new();
        let proxy = EventLoopProxy::new_bounded(queue.clone(), None);
        let mut reactor = PtyReactor::new_with_flow_control(proxy.clone()).expect("reactor");
        let handle = reactor.handle();

        // Fill the bounded channel's event cap completely using alternating pane IDs
        for i in 0..crate::app::app::MAX_CHANNEL_PTY_EVENTS {
            proxy
                .try_send(CustomEvent::PtyData {
                    window_id: 1,
                    tab_id: 0,
                    pane_id: 1000 + (i % 2) as u64,
                    data: vec![b'F'; 4],
                })
                .expect("fill bounded queue");
        }

        let (pty, mut write_end) = create_test_pipe();
        handle.register(1, 0, 42, pty).unwrap();
        thread::sleep(Duration::from_millis(20));

        // Send payload + EOF while bounded channel is full
        let expected = b"must-not-be-lost";
        write_end.write_all(expected).unwrap();
        drop(write_end);
        thread::sleep(Duration::from_millis(40));

        // Drain filler events and notify channel space; pane 42's data MUST arrive before PtyExit
        let mut got_data = Vec::new();
        let mut saw_exit = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !saw_exit && std::time::Instant::now() < deadline {
            let mut drained_any = false;
            while let Some(ev) = queue.pop_stage_event(true, None) {
                drained_any = true;
                match ev {
                    CustomEvent::PtyData { pane_id: 42, data, .. } => {
                        got_data.extend_from_slice(&data);
                        recycle_pty_buffer(data);
                    }
                    CustomEvent::PtyExit { pane_id: 42, .. } => {
                        assert_eq!(
                            got_data.as_slice(),
                            expected,
                            "PtyExit must not arrive before deferred pending_data"
                        );
                        saw_exit = true;
                    }
                    CustomEvent::PtyData { data, .. } => {
                        recycle_pty_buffer(data);
                    }
                    _ => {}
                }
            }
            if queue.take_backpressured_released() {
                handle.notify_channel_space();
            } else if !drained_any {
                handle.notify_channel_space();
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(saw_exit, "Expected PtyExit after deferred data flushed");
        assert_eq!(got_data.as_slice(), expected);
        reactor.shutdown();
    }

    #[test]
    fn test_reactor_unregister_releases_global_inflight_budget() {
        let (sender, receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new_with_flow_control(proxy).expect("reactor");
        let handle = reactor.handle();

        // Register 3 panes that will fill the 6 MiB background cap (2 MiB each)
        let mut writers = Vec::new();
        for pane_id in 1..=3u64 {
            let (pty, writer) = create_test_pipe();
            handle.register(1, 0, pane_id, pty).unwrap();
            writers.push((pane_id, writer));
        }
        // Register a 4th pane that will be blocked by the global cap
        let (p4, mut w4) = create_test_pipe();
        handle.register(1, 0, 4, p4).unwrap();
        thread::sleep(Duration::from_millis(20));

        let threads: Vec<_> = writers
            .into_iter()
            .map(|(pane_id, mut w)| {
                thread::spawn(move || {
                    let chunk = vec![pane_id as u8; 64 * 1024];
                    for _ in 0..32 {
                        if w.write_all(&chunk).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();

        // Drain until global background cap pauses reads
        let mut total = 0usize;
        while let Ok(ev) = receiver.recv_timeout(Duration::from_millis(150)) {
            if let CustomEvent::PtyData { data, .. } = ev {
                total += data.len();
                recycle_pty_buffer(data);
            }
        }
        assert!(total >= PTY_GLOBAL_BG_HIGH_WATER);

        // Unregister panes 1 and 2 (releasing 4 MiB -> drops below 4 MiB low water)
        handle.unregister(1, 0, 1).unwrap();
        handle.unregister(1, 0, 2).unwrap();
        thread::sleep(Duration::from_millis(20));

        // Pane 4 must now resume and deliver data without any acks
        w4.write_all(b"resumed-after-unregister").unwrap();
        let mut saw_p4 = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !saw_p4 && std::time::Instant::now() < deadline {
            if let Ok(CustomEvent::PtyData { pane_id, data, .. }) =
                receiver.recv_timeout(Duration::from_millis(200))
            {
                if pane_id == 4 {
                    assert_eq!(data.as_slice(), b"resumed-after-unregister");
                    saw_p4 = true;
                }
                recycle_pty_buffer(data);
            }
        }
        assert!(saw_p4, "Unregistering panes must release global inflight budget");

        for t in threads {
            let _ = t.join();
        }
        reactor.shutdown();
    }

    #[test]
    fn test_register_fd_reuse_cleans_stale_key_and_prevents_hijack() {
        let (sender, _receiver) = channel();
        let proxy = EventLoopProxy::new(sender, -1);
        let mut reactor = PtyReactor::new(proxy).unwrap();
        let mut fds = [0; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        let fd = fds[0];
        let _peer = unsafe { File::from_raw_fd(fds[1]) };
        let pty = Arc::new(PtyMaster::new(fd, None));

        // Register key (1, 0, 1) with fd, then reuse same fd for key (1, 0, 2) without unregistering 1
        reactor.register(1, 0, 1, pty.clone()).unwrap();
        reactor.register(1, 0, 2, pty).unwrap();
        // Unregistering old key (1, 0, 1) must not remove (1, 0, 2)'s reused fd
        reactor.unregister(1, 0, 1).unwrap();
        reactor.shutdown();
    }
}
