use crate::app::pane::{Pane, PaneId};
use crate::app::split::{FocusDirection, PaneRect, SeparatorRect, SplitDirection, SplitId};
use crate::app::tab::{Tab, TabBar, TabBarRenderInfo, TabHeaderInfo};
use crate::cli::CliOptions;
use crate::config::config::Config;
use crate::ipc::{IpcListenerHandle, start_ipc_server};
use crate::pty::master::{PtyMaster, PtySize};
use crate::pty::process::spawn_terminal_pty_with_size;
use crate::renderer::{CpuPaneRenderData, CpuRenderer, SeparatorRenderData};
use crate::terminal::terminal::Terminal;
use crate::window::PlatformWindow;
use crate::window::event::{CursorIcon, ModifiersState, PlatformEvent};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::mpsc::Sender;

pub type WindowId = u64;

#[derive(Debug, Clone, Copy)]
pub struct DraggingSeparator {
    pub split_id: SplitId,
    pub direction: SplitDirection,
    pub bounds_x: f32,
    pub bounds_y: f32,
    pub bounds_w: f32,
    pub bounds_h: f32,
}

/// State tracking for an active mouse tab drag-and-rearrange operation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DraggingTab {
    /// The current slot index of the tab being dragged in `ws.tabs`.
    pub current_index: usize,
    /// Horizontal cursor position (pixels) when the left mouse button was pressed.
    pub start_x: f32,
    /// Relative horizontal offset (pixels) within the tab from its left edge (`mouse_x - tab_x`).
    pub offset_in_tab: f32,
    /// Latch indicating if the cursor has exceeded the minimum jitter drag threshold (6px).
    pub has_dragged: bool,
}

#[derive(Debug)]
pub enum CustomEvent {
    PtyData {
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
        data: Vec<u8>,
    },
    PtyExit {
        window_id: WindowId,
        tab_id: u64,
        pane_id: u64,
    },
    IpcCreateWindow {
        working_directory: Option<String>,
        command: Option<Vec<String>>,
        title: Option<String>,
        hold: Option<bool>,
    },
    IpcCreateTab {
        working_directory: Option<String>,
        command: Option<Vec<String>>,
        title: Option<String>,
        hold: Option<bool>,
    },
}

impl CustomEvent {
    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            CustomEvent::PtyData { data, .. } => data.len(),
            CustomEvent::PtyExit { .. } => 0,
            CustomEvent::IpcCreateWindow {
                working_directory,
                command,
                title,
                ..
            }
            | CustomEvent::IpcCreateTab {
                working_directory,
                command,
                title,
                ..
            } => {
                let wd = working_directory.as_ref().map_or(0, |s| s.len());
                let cmd = command.as_ref().map_or(0, |v| {
                    v.iter()
                        .map(|s| s.len().saturating_add(std::mem::size_of::<String>()))
                        .sum()
                });
                let t = title.as_ref().map_or(0, |s| s.len());
                wd.saturating_add(cmd)
                    .saturating_add(t)
                    .saturating_add(std::mem::size_of::<CustomEvent>())
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TrySendEventError<T> {
    Full(T),
    Disconnected(T),
}

pub(crate) const MAX_CHANNEL_PTY_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_CHANNEL_PTY_EVENTS: usize = 2048;
pub(crate) const MAX_CHANNEL_IPC_EVENTS: usize = 64;
pub(crate) const MAX_CHANNEL_IPC_BYTES: usize = 4 * 1024 * 1024;

struct BoundedEventQueueInner {
    closed: bool,
    pty_exits: VecDeque<CustomEvent>,
    pty_data: VecDeque<CustomEvent>,
    pty_data_bytes: usize,
    ipc_requests: VecDeque<CustomEvent>,
    ipc_bytes: usize,
    channel_backpressured: bool,
}

impl BoundedEventQueueInner {
    fn pop_stage_event(
        &mut self,
        allow_pty_data: bool,
        active_pane: Option<(WindowId, u64, u64)>,
    ) -> Option<CustomEvent> {
        if !self.pty_exits.is_empty()
            && let Some(pos) = self.pty_exits.iter().position(|ev| {
                let CustomEvent::PtyExit {
                    window_id,
                    tab_id,
                    pane_id,
                } = ev
                else {
                    return true;
                };
                let key = (*window_id, *tab_id, *pane_id);
                !self.pty_data.iter().any(|d| {
                    matches!(
                        d,
                        CustomEvent::PtyData {
                            window_id: w,
                            tab_id: t,
                            pane_id: p,
                            ..
                        } if (*w, *t, *p) == key
                    )
                })
            })
        {
            return self.pty_exits.remove(pos);
        }

        if allow_pty_data && !self.pty_data.is_empty() {
            let ev = if let Some(ak) = active_pane {
                let front_is_active = matches!(
                    self.pty_data.front(),
                    Some(CustomEvent::PtyData {
                        window_id: w,
                        tab_id: t,
                        pane_id: p,
                        ..
                    }) if (*w, *t, *p) == ak
                );
                if front_is_active {
                    self.pty_data.pop_front()
                } else if let Some(pos) = self.pty_data.iter().position(|d| {
                    matches!(
                        d,
                        CustomEvent::PtyData {
                            window_id: w,
                            tab_id: t,
                            pane_id: p,
                            ..
                        } if (*w, *t, *p) == ak
                    )
                }) {
                    self.pty_data.remove(pos)
                } else {
                    self.pty_data.pop_front()
                }
            } else {
                self.pty_data.pop_front()
            };

            if let Some(ev) = ev {
                if let CustomEvent::PtyData { ref data, .. } = ev {
                    self.pty_data_bytes = self.pty_data_bytes.saturating_sub(data.len());
                }
                return Some(ev);
            }
        }

        None
    }
}

pub(crate) struct BoundedEventQueue {
    inner: std::sync::Mutex<BoundedEventQueueInner>,
    wake_cv: std::sync::Condvar,
}

impl BoundedEventQueue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: std::sync::Mutex::new(BoundedEventQueueInner {
                closed: false,
                pty_exits: VecDeque::new(),
                pty_data: VecDeque::new(),
                pty_data_bytes: 0,
                ipc_requests: VecDeque::new(),
                ipc_bytes: 0,
                channel_backpressured: false,
            }),
            wake_cv: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn push(&self, event: CustomEvent) -> Result<(), TrySendEventError<CustomEvent>> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.closed {
            return Err(TrySendEventError::Disconnected(event));
        }

        let notify_pty = match event {
            CustomEvent::PtyExit { .. } => {
                inner.pty_exits.push_back(event);
                true
            }
            CustomEvent::PtyData {
                window_id,
                tab_id,
                pane_id,
                data,
            } => {
                if data.is_empty() {
                    crate::pty::recycle_pty_buffer(data);
                    return Ok(());
                }
                let data_len = data.len();
                let mut pending_data = Some(data);
                let coalesced = if inner.pty_data_bytes.saturating_add(data_len)
                    <= MAX_CHANNEL_PTY_BYTES
                    && let Some(CustomEvent::PtyData {
                        window_id: bw,
                        tab_id: bt,
                        pane_id: bp,
                        data: back,
                    }) = inner.pty_data.back_mut()
                    && *bw == window_id
                    && *bt == tab_id
                    && *bp == pane_id
                    && back.len().saturating_add(data_len) <= crate::pty::buffer_pool::PTY_BUFFER_SIZE
                {
                    let data = pending_data.take().unwrap();
                    back.extend_from_slice(&data);
                    inner.pty_data_bytes = inner.pty_data_bytes.saturating_add(data_len);
                    crate::pty::recycle_pty_buffer(data);
                    true
                } else {
                    false
                };

                if !coalesced {
                    let data = pending_data.take().unwrap();
                    if inner.pty_data.len() >= MAX_CHANNEL_PTY_EVENTS
                        || inner.pty_data_bytes.saturating_add(data_len) > MAX_CHANNEL_PTY_BYTES
                    {
                        inner.channel_backpressured = true;
                        return Err(TrySendEventError::Full(CustomEvent::PtyData {
                            window_id,
                            tab_id,
                            pane_id,
                            data,
                        }));
                    }
                    inner.pty_data_bytes = inner.pty_data_bytes.saturating_add(data_len);
                    inner.pty_data.push_back(CustomEvent::PtyData {
                        window_id,
                        tab_id,
                        pane_id,
                        data,
                    });
                }
                true
            }
            ipc_ev @ (CustomEvent::IpcCreateWindow { .. } | CustomEvent::IpcCreateTab { .. }) => {
                let bytes = ipc_ev.estimated_bytes();
                if inner.ipc_requests.len() >= MAX_CHANNEL_IPC_EVENTS
                    || inner.ipc_bytes.saturating_add(bytes) > MAX_CHANNEL_IPC_BYTES
                {
                    return Err(TrySendEventError::Full(ipc_ev));
                }
                inner.ipc_bytes = inner.ipc_bytes.saturating_add(bytes);
                inner.ipc_requests.push_back(ipc_ev);
                false
            }
        };

        drop(inner);
        if notify_pty {
            self.wake_cv.notify_one();
        }
        Ok(())
    }

    pub(crate) fn pop_stage_event(
        &self,
        allow_pty_data: bool,
        active_pane: Option<(WindowId, u64, u64)>,
    ) -> Option<CustomEvent> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pop_stage_event(allow_pty_data, active_pane)
    }

    pub(crate) fn pop_ipc_event(&self) -> Option<CustomEvent> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ev = inner.ipc_requests.pop_front()?;
        inner.ipc_bytes = inner.ipc_bytes.saturating_sub(ev.estimated_bytes());
        Some(ev)
    }

    pub(crate) fn recv_pty_timeout(
        &self,
        timeout: std::time::Duration,
        active_pane: Option<(WindowId, u64, u64)>,
    ) -> Option<CustomEvent> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(ev) = inner.pop_stage_event(true, active_pane) {
                return Some(ev);
            }
            if inner.closed {
                return None;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.duration_since(now);
            let (guard, wait_res) = self
                .wake_cv
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
            if wait_res.timed_out() {
                return inner.pop_stage_event(true, active_pane);
            }
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !inner.pty_exits.is_empty() || !inner.pty_data.is_empty() || !inner.ipc_requests.is_empty()
    }

    pub(crate) fn has_pending_stage_events(&self) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !inner.pty_exits.is_empty() || !inner.pty_data.is_empty()
    }

    pub(crate) fn has_pending_ipc(&self) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !inner.ipc_requests.is_empty()
    }

    pub(crate) fn take_backpressured_released(&self) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.channel_backpressured
            && inner.pty_data.len() <= MAX_CHANNEL_PTY_EVENTS / 2
            && inner.pty_data_bytes <= MAX_CHANNEL_PTY_BYTES / 2
        {
            inner.channel_backpressured = false;
            true
        } else {
            false
        }
    }

    pub(crate) fn close(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.closed = true;
        while let Some(ev) = inner.pty_data.pop_front() {
            if let CustomEvent::PtyData { data, .. } = ev {
                crate::pty::recycle_pty_buffer(data);
            }
        }
        inner.pty_data_bytes = 0;
        inner.pty_exits.clear();
        inner.ipc_requests.clear();
        inner.ipc_bytes = 0;
        inner.channel_backpressured = false;
        drop(inner);
        self.wake_cv.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize, usize, usize, usize) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            inner.pty_data.len(),
            inner.pty_data_bytes,
            inner.pty_exits.len(),
            inner.ipc_requests.len(),
            inner.ipc_bytes,
        )
    }
}

#[derive(Clone)]
enum EventSender {
    Bounded(Arc<BoundedEventQueue>),
    Legacy(Sender<CustomEvent>),
}

#[derive(Clone)]
pub struct EventLoopProxy {
    sender: EventSender,
    wake_fd: Option<Arc<OwnedFd>>,
    pub(crate) wake_pending: Arc<std::sync::atomic::AtomicBool>,
}

impl EventLoopProxy {
    pub fn dummy() -> Self {
        let (sender, _) = std::sync::mpsc::channel();
        Self {
            sender: EventSender::Legacy(sender),
            wake_fd: None,
            wake_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn new(sender: Sender<CustomEvent>, wake_fd: RawFd) -> Self {
        let wake_fd = if wake_fd >= 0 {
            Some(Arc::new(unsafe { OwnedFd::from_raw_fd(wake_fd) }))
        } else {
            None
        };
        Self {
            sender: EventSender::Legacy(sender),
            wake_fd,
            wake_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn from_owned_fd(sender: Sender<CustomEvent>, wake_fd: Arc<OwnedFd>) -> Self {
        Self {
            sender: EventSender::Legacy(sender),
            wake_fd: Some(wake_fd),
            wake_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn new_bounded(
        queue: Arc<BoundedEventQueue>,
        wake_fd: Option<Arc<OwnedFd>>,
    ) -> Self {
        Self {
            sender: EventSender::Bounded(queue),
            wake_fd,
            wake_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Makes the event loop run once more, without sending it an event.
    pub fn wake(&self) {
        self.signal_wake();
    }

    fn signal_wake(&self) {
        if let Some(wfd) = &self.wake_fd
            && !self
                .wake_pending
                .swap(true, std::sync::atomic::Ordering::AcqRel)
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
                log::warn!("Failed to write to main loop wake_fd: {}", err);
                break;
            }
        }
    }

    pub fn try_send(&self, event: CustomEvent) -> Result<(), TrySendEventError<CustomEvent>> {
        match &self.sender {
            EventSender::Bounded(queue) => queue.push(event)?,
            EventSender::Legacy(sender) => sender
                .send(event)
                .map_err(|e| TrySendEventError::Disconnected(e.0))?,
        }
        self.signal_wake();
        Ok(())
    }

    pub fn send(&self, event: CustomEvent) -> Result<(), std::sync::mpsc::SendError<CustomEvent>> {
        self.try_send(event).map_err(|err| match err {
            TrySendEventError::Full(ev) | TrySendEventError::Disconnected(ev) => {
                std::sync::mpsc::SendError(ev)
            }
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResizeState {
    pub pending_width: u32,
    pub pending_height: u32,
    pub last_applied_width: u32,
    pub last_applied_height: u32,
    pub last_cols: usize,
    pub last_rows: usize,
    pub is_pending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlertBanner {
    pub severity: crate::config::loader::DiagnosticSeverity,
    pub message: String,
    pub dismiss_hovered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmExitDialog {
    pub summary: String,
    pub selected_yes: bool,
    pub hovered_yes: bool,
    pub hovered_no: bool,
}

pub struct WindowState {
    pub window_id: WindowId,
    pub config: Config,
    pub banner: Option<AlertBanner>,
    pub renderer: CpuRenderer,
    pub window: PlatformWindow,
    pub mouse_x: f64,
    pub mouse_y: f64,
    pub scroll_multiplier: f64,
    pub scroll_accumulator: f64,
    pub smooth_scroll_enabled: bool,
    pub fps_limit: Option<u32>,
    pub last_frame_instant: std::time::Instant,
    pub last_input_instant: std::time::Instant,
    pub last_key_instant: std::time::Instant,
    pub last_resize_instant: std::time::Instant,
    pub current_title: String,
    pub default_font_size: f32,
    pub current_font_size: f32,
    pub base_cell_width: u32,
    pub base_cell_height: u32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub is_mouse_down: bool,
    pub mouse_down_pane_id: Option<PaneId>,
    pub last_mouse_button: u8,
    pub selection_autoscroll_last_tick: Option<std::time::Instant>,
    pub selection_autoscroll_accum: f64,
    pub last_click_instant: Option<std::time::Instant>,
    pub last_click_target: Option<ClickTarget>,
    pub last_click_px: (f64, f64),
    pub click_count: u8,
    pub last_mouse_cell: (usize, usize),
    pub last_mouse_pane_id: Option<PaneId>,
    pub is_focused: bool,
    pub current_cursor_icon: CursorIcon,
    pub needs_redraw: bool,
    pub content_dirty: bool,
    pub pending_key_echo_draw: bool,
    pub cursor_blink_enabled: bool,
    pub cursor_blink_on: bool,
    pub last_cursor_blink: std::time::Instant,
    pub hide_mouse_on_typing: bool,
    pub mouse_hidden: bool,
    pub opacity: f32,
    pub window_dim: f32,
    pub shell_path: String,
    pub tabs: Vec<Tab>,
    pub active_tab_index: usize,
    pub next_tab_id: u64,
    pub next_pane_id: u64,
    pub next_split_id: u64,
    pub tab_bar: TabBar,
    pub event_loop_proxy: EventLoopProxy,
    pub pty_reactor: crate::pty::PtyReactorHandle,
    pub tab_bar_dirty: bool,
    pub tab_bar_render_cache: Option<TabBarRenderInfo>,
    pub dragging_separator: Option<DraggingSeparator>,
    pub dragging_tab: Option<DraggingTab>,
    pub hovered_separator: Option<SplitId>,
    pub separator_size: f32,
    pub min_cols: usize,
    pub min_rows: usize,
    pub separator_color: Option<String>,
    pub active_separator_color: Option<String>,
    pub last_separator_drag_sync: Option<std::time::Instant>,
    pub csd_button_layout: crate::window::csd::CsdButtonLayout,
    pub csd_palette: crate::window::csd::CsdPalette,
    pub csd_metrics: crate::window::csd::CsdMetrics,
    pub hovered_csd_button: Option<crate::window::csd::CsdButtonType>,
    pub pressed_csd_button: Option<crate::window::csd::CsdButtonType>,
    pub double_click_timeout_ms: u128,
    pub last_csd_theme_poll: std::time::Instant,
    pub resize_state: ResizeState,
    pub search: crate::screen::search::SearchState,
    pub confirm_exit_dialog: Option<ConfirmExitDialog>,
    pub should_close: bool,
    pub visual_bell_until: Option<std::time::Instant>,
    pub last_bell_sound_at: Option<std::time::Instant>,
    pub last_bell_notify_at: Option<std::time::Instant>,
    pub last_osc_notify_at: Option<std::time::Instant>,
}

/// Typed target for double/triple-click disambiguation (eliminates magic sentinels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickTarget {
    TitleBar,
    TabBarEmpty,
    Pane {
        pane_id: PaneId,
        col: usize,
        row: usize,
    },
}

const CSD_THEME_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

static ACTIVE_BELL_SOUND_THREADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
const MAX_BELL_SOUND_THREADS: usize = 2;
const BELL_SOUND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const BELL_NOTIFY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1);
const OSC_BELL_SUPPRESSION_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

fn find_in_path(bin: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(bin);
        std::fs::metadata(&candidate)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
    })
}

fn cached_audio_player() -> Option<&'static str> {
    static PLAYER: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *PLAYER.get_or_init(|| {
        ["pw-play", "paplay", "aplay"]
            .into_iter()
            .find(|bin| find_in_path(bin))
    })
}

fn cached_canberra_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| find_in_path("canberra-gtk-play"))
}

fn cached_fallback_sound() -> Option<&'static str> {
    static SOUND: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *SOUND.get_or_init(|| {
        const FALLBACK_SOUNDS: &[&str] = &[
            "/usr/share/sounds/freedesktop/stereo/bell.oga",
            "/usr/share/sounds/freedesktop/stereo/message.oga",
            "/usr/share/sounds/freedesktop/stereo/alarm-clock-elapsed.oga",
            "/usr/share/sounds/gnome/default/alerts/glass.ogg",
            "/usr/share/sounds/alsa/Front_Center.wav",
        ];
        FALLBACK_SOUNDS
            .iter()
            .copied()
            .find(|path| std::path::Path::new(path).is_file())
    })
}

fn run_sound_command(program: &str, args: &[&str]) -> bool {
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    crate::ansi::osc::wait_child_with_timeout(&mut child, BELL_SOUND_TIMEOUT)
}

fn spawn_bell_sound(custom_path: Option<String>) -> bool {
    use std::sync::atomic::Ordering;

    let valid_custom = custom_path.filter(|p| std::path::Path::new(p).is_file());
    let has_canberra = cached_canberra_available();
    let player = cached_audio_player();
    let fallback = cached_fallback_sound();

    let can_play_with_player = player.is_some() && (valid_custom.is_some() || fallback.is_some());
    if !can_play_with_player && !has_canberra {
        return false;
    }

    if ACTIVE_BELL_SOUND_THREADS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
            (c < MAX_BELL_SOUND_THREADS).then_some(c + 1)
        })
        .is_err()
    {
        return false;
    }

    let spawn_res = std::thread::Builder::new()
        .name("velox-bell-sound".to_string())
        .spawn(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    ACTIVE_BELL_SOUND_THREADS.fetch_sub(1, Ordering::Release);
                }
            }
            let _guard = Guard;

            if let Some(ref custom) = valid_custom
                && let Some(pl) = player
                && run_sound_command(pl, &[custom.as_str()])
            {
                return;
            }

            if has_canberra && run_sound_command("canberra-gtk-play", &["-i", "bell"]) {
                return;
            }

            if let (Some(pl), Some(path)) = (player, fallback) {
                let _ = run_sound_command(pl, &[path]);
            }
        });

    if spawn_res.is_err() {
        ACTIVE_BELL_SOUND_THREADS.fetch_sub(1, Ordering::Release);
        return false;
    }
    true
}

impl Drop for WindowState {
    fn drop(&mut self) {
        crate::memory::trim_allocator_memory();
    }
}

impl WindowState {
    pub fn create_test_window_state(pty_master: Arc<PtyMaster>, cols: usize, rows: usize) -> Self {
        let theme = crate::theme::theme::Theme::default();
        let renderer = CpuRenderer::new("monospace", 14.0, 1.0, &theme, 800, 600, true, 1.0);
        let terminal = Terminal::new(cols, rows);
        let config = crate::config::defaults::default_config();
        let tab_bar = TabBar::from_config(&config);
        let tab = Tab::new(
            0,
            pty_master,
            terminal,
            None,
            "test".to_string(),
            false,
            14.0,
        );
        let csd_palette = crate::window::csd::CsdPalette::resolve(
            config.decorations_config().as_ref(),
            &renderer.palette,
        );
        let csd_metrics = crate::window::csd::CsdMetrics::resolve(
            config.decorations_config().as_ref(),
        );
        let now = std::time::Instant::now();
        WindowState {
            window_id: 1,
            config: config.clone(),
            banner: None,
            renderer,
            window: PlatformWindow::dummy(800, 600),
            mouse_x: 0.0,
            mouse_y: 0.0,
            scroll_multiplier: 1.0,
            scroll_accumulator: 0.0,
            smooth_scroll_enabled: true,
            fps_limit: Some(60),
            last_frame_instant: now,
            last_input_instant: now,
            last_key_instant: now,
            last_resize_instant: now,
            current_title: "test".to_string(),
            default_font_size: 14.0,
            current_font_size: 14.0,
            base_cell_width: 8,
            base_cell_height: 16,
            padding_x: 4.0,
            padding_y: 4.0,
            is_mouse_down: false,
            mouse_down_pane_id: None,
            last_mouse_button: 0,
            selection_autoscroll_last_tick: None,
            selection_autoscroll_accum: 0.0,
            last_click_instant: None,
            last_click_target: None,
            last_click_px: (0.0, 0.0),
            click_count: 0,
            last_mouse_cell: (0, 0),
            last_mouse_pane_id: None,
            is_focused: true,
            current_cursor_icon: CursorIcon::Default,
            needs_redraw: false,
            content_dirty: false,
            pending_key_echo_draw: false,
            cursor_blink_enabled: false,
            cursor_blink_on: true,
            last_cursor_blink: now,
            hide_mouse_on_typing: config.hide_mouse_on_typing().unwrap_or(true),
            mouse_hidden: false,
            opacity: 1.0,
            window_dim: 0.0,
            shell_path: "/bin/sh".to_string(),
            tabs: vec![tab],
            active_tab_index: 0,
            next_tab_id: 1,
            next_pane_id: 1,
            next_split_id: 1,
            tab_bar,
            event_loop_proxy: EventLoopProxy::dummy(),
            pty_reactor: crate::pty::PtyReactorHandle::dummy(),
            tab_bar_dirty: false,
            tab_bar_render_cache: None,
            dragging_separator: None,
            dragging_tab: None,
            hovered_separator: None,
            separator_size: 4.0,
            min_cols: 10,
            min_rows: 5,
            separator_color: None,
            active_separator_color: None,
            last_separator_drag_sync: None,
            csd_button_layout: crate::window::csd::CsdButtonLayout::default(),
            csd_palette,
            csd_metrics,
            hovered_csd_button: None,
            pressed_csd_button: None,
            double_click_timeout_ms: 400,
            last_csd_theme_poll: std::time::Instant::now(),
            resize_state: ResizeState {
                last_applied_width: 800,
                last_applied_height: 600,
                last_cols: cols,
                last_rows: rows,
                ..Default::default()
            },
            search: crate::screen::search::SearchState::new(),
            confirm_exit_dialog: None,
            should_close: false,
            visual_bell_until: None,
            last_bell_sound_at: None,
            last_bell_notify_at: None,
            last_osc_notify_at: None,
        }
    }

    /// Returns whether desktop notifications are allowed under the current `bell_notification`,
    /// `bell_notify_only_when_unfocused`, and window focus state.
    #[inline]
    pub fn should_send_desktop_notification(&self) -> bool {
        self.config.bell_notification()
            && (!self.config.bell_notify_only_when_unfocused() || !self.is_focused)
    }

    /// Returns whether the generic `"Bell in ..."` desktop notification should be suppressed
    /// because an OSC 9/777 notification arrived in the same batch or within `OSC_BELL_SUPPRESSION_WINDOW`.
    #[inline]
    fn should_suppress_bell_notification(
        &self,
        same_batch_has_osc: bool,
        now: std::time::Instant,
    ) -> bool {
        same_batch_has_osc
            || self
                .last_osc_notify_at
                .is_some_and(|t| now.duration_since(t) < OSC_BELL_SUPPRESSION_WINDOW)
    }

    /// Sends queued OSC desktop notifications (OSC 9 / OSC 777), respecting
    /// `bell_notification`, `bell_notify_only_when_unfocused`, and current window focus state.
    pub fn dispatch_pending_notifications(&mut self, notifications: Vec<(String, String)>) {
        if notifications.is_empty() {
            return;
        }
        if !self.should_send_desktop_notification() {
            log::debug!(
                "Suppressing {} OSC notification(s) (bell_notification={}, only_unfocused={}, is_focused={})",
                notifications.len(),
                self.config.bell_notification(),
                self.config.bell_notify_only_when_unfocused(),
                self.is_focused,
            );
            return;
        }
        self.last_osc_notify_at = Some(std::time::Instant::now());
        for (title, body) in notifications {
            log::debug!(
                "Dispatching OSC notification '{}' (bell_notification={}, only_unfocused={}, is_focused={})",
                title,
                self.config.bell_notification(),
                self.config.bell_notify_only_when_unfocused(),
                self.is_focused,
            );
            crate::ansi::osc::send_desktop_notification(&title, &body);
        }
    }

    /// Triggers terminal bell alerts (audible sound, desktop notification,
    /// visual flash, and window urgency hint) according to configuration.
    pub fn trigger_bell_alert(&mut self, tab_title: &str) {
        self.trigger_bell_alert_with_options(tab_title, false);
    }

    /// Triggers terminal bell alerts, optionally suppressing only the generic desktop
    /// notification (for example, when an OSC 9/777 notification was emitted in the same batch).
    pub fn trigger_bell_alert_with_options(&mut self, tab_title: &str, suppress_notification: bool) {
        let now = std::time::Instant::now();

        if self.config.audible_bell() {
            let cooldown_ok = self
                .last_bell_sound_at
                .is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_millis(350));
            if cooldown_ok {
                self.last_bell_sound_at = Some(now);
                let custom = self.config.bell_sound().map(str::to_string);
                if !spawn_bell_sound(custom) {
                    self.window.ring_bell();
                }
            }
        }

        if self.should_suppress_bell_notification(suppress_notification, now) {
            log::debug!(
                "Suppressing generic bell notification due to OSC notification (same_batch={})",
                suppress_notification,
            );
        } else if self.should_send_desktop_notification() {
            let notify_cooldown_ok = self
                .last_bell_notify_at
                .is_none_or(|t| now.duration_since(t) >= BELL_NOTIFY_COOLDOWN);
            if notify_cooldown_ok {
                self.last_bell_notify_at = Some(now);
                let body = if tab_title.trim().is_empty() {
                    "Terminal bell alert".to_string()
                } else {
                    format!("Bell in {}", tab_title.trim())
                };
                log::debug!(
                    "Dispatching bell notification (bell_notification={}, only_unfocused={}, is_focused={})",
                    self.config.bell_notification(),
                    self.config.bell_notify_only_when_unfocused(),
                    self.is_focused,
                );
                crate::ansi::osc::send_desktop_notification("Velox Alert", &body);
            }
        } else {
            log::debug!(
                "Suppressing bell notification (bell_notification={}, only_unfocused={}, is_focused={})",
                self.config.bell_notification(),
                self.config.bell_notify_only_when_unfocused(),
                self.is_focused,
            );
        }

        if self.config.visible_bell() {
            self.visual_bell_until = Some(now + std::time::Duration::from_millis(160));
            self.needs_redraw = true;
        }

        if self.config.urgent_bell() && !self.is_focused {
            self.window.set_urgent(true);
        }
    }

    /// Advances smooth scroll animation for active panes when discrete wheel lag is non-zero.
    /// Returns the next frame wake instant only while actively animating (zero idle CPU).
    pub fn tick_smooth_scroll(&mut self, now: std::time::Instant) -> Option<std::time::Instant> {
        if self.tabs.is_empty() || !self.smooth_scroll_enabled {
            return None;
        }
        let mut animating = false;
        let active_tab = &mut self.tabs[self.active_tab_index];
        for pane in active_tab.tree.panes_mut() {
            let ss = &mut pane.smooth_scroll;
            if ss.anim_offset_px.abs() <= 0.35 {
                if ss.anim_offset_px != 0.0 || ss.last_tick.is_some() {
                    ss.anim_offset_px = 0.0;
                    ss.last_tick = None;
                    self.needs_redraw = true;
                }
                continue;
            }
            let dt = ss
                .last_tick
                .map(|t| now.saturating_duration_since(t).as_secs_f32())
                .unwrap_or(0.016)
                .clamp(0.001, 0.05);
            ss.last_tick = Some(now);
            let decay = (-dt / 0.055).exp();
            ss.anim_offset_px *= decay;
            if ss.anim_offset_px.abs() <= 0.35 {
                ss.anim_offset_px = 0.0;
                ss.last_tick = None;
            } else {
                animating = true;
            }
            self.needs_redraw = true;
        }
        if animating {
            Some(now + self.frame_duration())
        } else {
            None
        }
    }

    /// Advances animated images in the visible panes. Returns when the next frame is due.
    pub fn tick_animations(&mut self, now: std::time::Instant) -> Option<std::time::Instant> {
        let mut next: Option<std::time::Instant> = None;
        let active_tab = self.tabs.get_mut(self.active_tab_index)?;
        for pane in active_tab.tree.panes_mut() {
            let (changed, due) = pane.terminal.active_grid_mut().tick_animations(now);
            self.needs_redraw |= changed;
            next = next.into_iter().chain(due).min();
        }
        // Never faster than the display; frames in between are skipped.
        next.map(|due| due.max(now + self.frame_duration()))
    }

    #[inline]
    pub fn frame_duration(&self) -> std::time::Duration {
        self.fps_limit
            .filter(|&l| l > 0)
            .map(|l| std::time::Duration::from_secs_f64(1.0 / l as f64))
            .unwrap_or(std::time::Duration::from_millis(8))
    }

    #[inline]
    pub fn mark_interaction(&mut self) {
        let now = std::time::Instant::now();
        self.last_input_instant = now;
        if self.cursor_blink_enabled && !self.cursor_blink_on {
            self.cursor_blink_on = true;
            self.needs_redraw = true;
        }
        self.last_cursor_blink = now;
    }

    #[inline]
    pub fn is_cursor_blink_active(&self) -> bool {
        if !self.cursor_blink_enabled || !self.is_focused {
            return false;
        }
        if let Some(active_tab) = self.tabs.get(self.active_tab_index) {
            active_tab
                .active_pane()
                .terminal
                .active_grid()
                .cursor
                .visible
        } else {
            false
        }
    }

    pub fn release_memory(&mut self) {
        self.renderer.release_memory();
        self.window.release_memory();
        for tab in &mut self.tabs {
            tab.for_each_pane_mut(|pane| {
                pane.terminal.release_memory();
            });
        }
        self.tab_bar_render_cache = None;
        crate::screen::scrollback::clear_global_scrollback_cache();
        crate::memory::trim_allocator_memory();
    }

    pub fn prune_idle_fallbacks(&mut self, max_idle: std::time::Duration) -> usize {
        self.renderer.prune_idle_fallbacks(max_idle)
    }

    /// Collects up to 3 distinct running program names across all tabs and panes in this window.
    /// Returns `None` if all panes are idle shells or have already exited.
    pub fn running_processes_summary(&self) -> Option<String> {
        let mut names: smallvec::SmallVec<[String; 4]> = smallvec::SmallVec::new();
        let mut extra_count = 0usize;

        for tab in &self.tabs {
            for pane in tab.tree.panes() {
                if let Some(name) = pane.running_program_name(&self.shell_path) {
                    if !names.iter().any(|existing| existing == &name) {
                        if names.len() < 3 {
                            names.push(name);
                        } else {
                            extra_count += 1;
                        }
                    }
                }
            }
        }

        if names.is_empty() {
            return None;
        }

        let mut summary = names.join(", ");
        if extra_count > 0 {
            use std::fmt::Write;
            let _ = write!(summary, " (+{} more)", extra_count);
        }
        Some(summary)
    }

    /// Evaluates whether the window can close immediately or needs user confirmation.
    /// Returns `true` if the window should close immediately, `false` if confirmation dialog was opened.
    pub fn request_window_close(&mut self) -> bool {
        // Without a display server there is nowhere to show the question and no way to answer it.
        if !self.config.confirm_on_exit() || self.window.is_disconnected() {
            self.should_close = true;
            return true;
        }

        if self.confirm_exit_dialog.is_some() {
            return false;
        }

        if let Some(summary) = self.running_processes_summary() {
            self.confirm_exit_dialog = Some(ConfirmExitDialog {
                summary,
                selected_yes: false,
                hovered_yes: false,
                hovered_no: false,
            });
            self.needs_redraw = true;
            false
        } else {
            self.should_close = true;
            true
        }
    }

    pub fn dismiss_confirm_exit_dialog(&mut self) {
        if self.confirm_exit_dialog.take().is_some() {
            self.renderer.damage.mark_all();
            self.content_dirty = true;
            self.tab_bar_dirty = true;
            self.needs_redraw = true;
        }
    }

    pub fn confirm_window_close(&mut self) {
        self.confirm_exit_dialog = None;
        self.should_close = true;
    }

    pub fn refresh_confirm_exit_dialog(&mut self) {
        if self.confirm_exit_dialog.is_none() {
            return;
        }
        match self.running_processes_summary() {
            Some(summary) => {
                if let Some(ref mut dlg) = self.confirm_exit_dialog
                    && dlg.summary != summary
                {
                    dlg.summary = summary;
                    self.needs_redraw = true;
                }
            }
            None => self.dismiss_confirm_exit_dialog(),
        }
    }

    #[inline(always)]
    pub fn cell_width(&self) -> u32 {
        self.renderer.glyph_cache.cell_width
    }

    #[inline(always)]
    pub fn cell_height(&self) -> u32 {
        self.renderer.glyph_cache.cell_height
    }

    #[inline(always)]
    pub fn base_cell_width(&self) -> u32 {
        self.renderer.glyph_cache.cell_width
    }

    #[inline(always)]
    pub fn base_cell_height(&self) -> u32 {
        self.renderer.glyph_cache.cell_height
    }

    pub fn set_tab_font_size(&mut self, font_size: f32) {
        self.renderer.tab_glyph_cache.update_font_size(font_size);
    }

    #[inline(always)]
    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_tab_index]
    }

    #[inline(always)]
    pub fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab_index]
    }

    #[inline(always)]
    pub fn active_pane(&self) -> &Pane {
        self.active_tab().active_pane()
    }

    #[inline(always)]
    pub fn active_pane_mut(&mut self) -> &mut Pane {
        self.active_tab_mut().active_pane_mut()
    }

    #[inline]
    pub fn mark_search_damage(&mut self, extra_abs_rows: &[usize]) {
        let cell_h = self.base_cell_height.max(1) as usize;
        let matches = &self.search.matches;
        if let Some(tab) = self.tabs.get_mut(self.active_tab_index) {
            if let Some(pane) = tab.tree.find_pane_mut(tab.active_pane_id) {
                let grid = pane.terminal.active_grid_mut();
                let grid_h = grid.height;
                let history_len = grid.scrollback.len();
                let scroll_offset = grid.scroll_offset;

                // O(visible): locate matches visible in the current viewport via binary search
                let vis_start_abs = history_len.saturating_sub(scroll_offset);
                let vis_end_abs = (history_len + grid_h).saturating_sub(scroll_offset);

                let start_idx = matches.partition_point(|m| m.abs_row < vis_start_abs);
                let end_idx = matches.partition_point(|m| m.abs_row < vis_end_abs);

                let mut last_marked_row = None;
                for m in &matches[start_idx..end_idx] {
                    let abs_y = m.abs_row + scroll_offset;
                    if abs_y >= history_len {
                        let display_row = abs_y - history_len;
                        if display_row < grid_h && last_marked_row != Some(display_row) {
                            grid.damage.mark_dirty(display_row);
                            last_marked_row = Some(display_row);
                        }
                    }
                }
                for &abs_row in extra_abs_rows {
                    let abs_y = abs_row + scroll_offset;
                    if abs_y >= history_len {
                        let display_row = abs_y - history_len;
                        if display_row < grid_h {
                            grid.damage.mark_dirty(display_row);
                        }
                    }
                }
                if grid_h > 0 {
                    let overlay_rows = (32 / cell_h).max(1) + 1;
                    for r in grid_h.saturating_sub(overlay_rows)..grid_h {
                        grid.damage.mark_dirty(r);
                    }
                }
            }
        }
    }

    /// Auto-scrolls the active pane viewport to center or reveal the active search match.
    pub fn jump_to_search_match(&mut self) {
        if let Some(idx) = self.search.active_match_index {
            if let Some(m) = self.search.matches.get(idx) {
                let match_abs_row = m.abs_row;
                if let Some(tab) = self.tabs.get_mut(self.active_tab_index) {
                    if let Some(pane) = tab.tree.find_pane_mut(tab.active_pane_id) {
                        let grid = pane.terminal.active_grid_mut();
                        let history_len = grid.scrollback.len();
                        let grid_h = grid.height;

                        if match_abs_row >= history_len {
                            if grid.scroll_offset != 0
                                || pane.smooth_scroll.subpixel_px != 0.0
                                || pane.smooth_scroll.anim_offset_px != 0.0
                            {
                                grid.scroll_offset = 0;
                                pane.smooth_scroll.reset();
                                grid.damage.mark_all();
                                self.content_dirty = true;
                            }
                        } else {
                            let is_visible = if match_abs_row + grid.scroll_offset >= history_len {
                                let display_row =
                                    (match_abs_row + grid.scroll_offset) - history_len;
                                display_row < grid_h
                            } else {
                                false
                            };

                            if !is_visible {
                                let half_h = grid_h / 2;
                                let target_offset = (history_len.saturating_sub(match_abs_row)
                                    + half_h)
                                    .clamp(0, history_len);
                                if grid.scroll_offset != target_offset
                                    || pane.smooth_scroll.subpixel_px != 0.0
                                    || pane.smooth_scroll.anim_offset_px != 0.0
                                {
                                    grid.scroll_offset = target_offset;
                                    pane.smooth_scroll.reset();
                                    grid.damage.mark_all();
                                    self.content_dirty = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Advances or retreats the active search match and scrolls the viewport if needed.
    #[inline]
    pub fn navigate_search_match(&mut self, backwards: bool) {
        let dirty = if backwards {
            self.search.prev_match()
        } else {
            self.search.next_match()
        };
        if let Some((old_abs_r, new_abs_r)) = dirty {
            self.jump_to_search_match();
            self.mark_search_damage(&[old_abs_r, new_abs_r]);
        }
        self.needs_redraw = true;
    }

    /// Aligns `pane`'s viewport so `abs_row` sits at the top row (or clamps to `0` at
    /// live bottom / `history_len` at oldest scrollback) in a single instant frame.
    ///
    /// Leaves `grid.damage` untouched so the renderer's `can_smooth_scroll_fast`
    /// (`scroll_rect_vertical`) pixel-blits overlapping rows for sub-screen jumps and
    /// automatically falls back to a full pane redraw when crossing `scroll_offset == 0`
    /// or jumping a full screen or more.
    #[inline]
    fn apply_prompt_scroll_to_pane(pane: &mut Pane, abs_row: usize) -> bool {
        let grid = pane.terminal.active_grid_mut();
        let history_len = grid.scrollback.len();
        let target_offset = if abs_row >= history_len {
            0
        } else {
            history_len.saturating_sub(abs_row).min(history_len)
        };
        if grid.scroll_offset != target_offset
            || pane.smooth_scroll.subpixel_px != 0.0
            || pane.smooth_scroll.anim_offset_px != 0.0
        {
            grid.scroll_offset = target_offset;
            pane.smooth_scroll.reset();
            true
        } else {
            false
        }
    }

    /// Steps strictly 1 scrollback prompt up (`backwards = true`) or down
    /// (`backwards = false`) relative to the current viewport top (`view_top`) in
    /// O(log P) time with a single pane lookup and zero animation lag.
    #[inline]
    pub fn navigate_command_prompt(&mut self, backwards: bool) -> bool {
        let Some(tab) = self.tabs.get_mut(self.active_tab_index) else {
            return false;
        };
        let Some(pane) = tab.tree.find_pane_mut(tab.active_pane_id) else {
            return false;
        };
        if pane.terminal.is_alt_screen {
            return false;
        }
        let found = {
            let grid = &pane.terminal.grid;
            let history_len = grid.scrollback.len();
            let view_top = history_len.saturating_sub(grid.scroll_offset);
            let res = if backwards {
                grid.command_blocks
                    .prev_prompt_before(view_top)
                    .map(|(id, row)| (Some(id), row))
            } else if grid.scroll_offset == 0 {
                return false;
            } else {
                match grid.command_blocks.next_prompt_after(view_top) {
                    Some((id, row)) if row < history_len => Some((Some(id), row)),
                    _ => Some((None, history_len)),
                }
            };
            if log::log_enabled!(log::Level::Debug) {
                let (prompt_count, min_prompt, max_prompt) = grid.command_blocks.prompt_stats();
                log::debug!(
                    "navigate_command_prompt(backwards={backwards}): view_top={view_top} -> {res:?} (sb_len={history_len}, infinite={}, persistence={:?}, scroll_offset={}, blocks={}, prompts={prompt_count}, prompt_range={min_prompt:?}..{max_prompt:?})",
                    grid.scrollback.infinite,
                    grid.scrollback.persistence_state(),
                    grid.scroll_offset,
                    grid.command_blocks.len()
                );
            }
            res
        };

        let Some((new_nav_id, abs_row)) = found else {
            return false;
        };
        pane.active_command_nav_id = new_nav_id;
        if Self::apply_prompt_scroll_to_pane(pane, abs_row) {
            self.content_dirty = true;
            self.needs_redraw = true;
        }
        true
    }

    /// Selects the half-open `[C, D)` output range of the currently navigated
    /// command block (or the most recent block if none is selected for navigation).
    /// Refuses missing, incomplete, evicted, or empty ranges without modifying selection.
    pub fn select_active_command_output(&mut self) -> bool {
        let Some(tab) = self.tabs.get_mut(self.active_tab_index) else {
            return false;
        };
        let Some(pane) = tab.tree.find_pane_mut(tab.active_pane_id) else {
            return false;
        };
        if pane.terminal.is_alt_screen {
            return false;
        }
        let target_block = if let Some(id) = pane.active_command_nav_id {
            pane.terminal.grid.command_blocks.block_by_id(id)
        } else {
            pane.terminal.grid.command_blocks.last_block()
        };
        let Some(block) = target_block else {
            return false;
        };
        if pane.terminal.grid.select_command_output(block.id).is_none() {
            return false;
        }
        let history_len = pane.terminal.grid.scrollback.len();
        let view_top = history_len.saturating_sub(pane.terminal.grid.scroll_offset);
        let view_bot = view_top + pane.terminal.grid.height;
        let start_row = pane.terminal.grid.selection.start_y;
        if start_row < view_top || start_row >= view_bot {
            Self::apply_prompt_scroll_to_pane(pane, start_row);
        }
        self.content_dirty = true;
        self.needs_redraw = true;
        true
    }

    #[inline]
    pub fn recompute_search_matches(&mut self) {
        if let Some(tab) = self.tabs.get(self.active_tab_index) {
            if let Some(pane) = tab.tree.find_pane(tab.active_pane_id) {
                let grid = pane.terminal.active_grid();
                self.search.recompute_matches(grid);
            }
        }
    }

    #[inline]
    pub fn close_search(&mut self) {
        if !self.search.is_open {
            return;
        }
        self.mark_search_damage(&[]);
        self.search.close();
        if let Some(tab) = self.tabs.get_mut(self.active_tab_index) {
            if let Some(pane) = tab.tree.find_pane_mut(tab.active_pane_id) {
                pane.terminal.active_grid_mut().damage.mark_all();
            }
        }
        self.content_dirty = true;
        self.needs_redraw = true;
    }

    #[inline]
    pub fn search_overlay_rect_with_panes(
        &self,
        pane_rects: &[PaneRect],
    ) -> Option<(f64, f64, f64, f64)> {
        if !self.search.is_open || self.tabs.is_empty() || pane_rects.is_empty() {
            return None;
        }

        let (pad_x, pad_y) = self.terminal_padding_px();
        let box_w = (self.window.width().saturating_sub(pad_x.saturating_mul(2))) as f64;
        if box_w < 100.0 {
            return None;
        }
        let box_h = self.search_box_height() as f64;
        let banner_h = self.banner_height() as f64;
        let win_h = self.window.height() as f64;
        let csd_h = self.window.csd_title_bar_height() as f64;
        if (win_h - csd_h - banner_h - pad_y as f64) < box_h {
            return None;
        }
        let box_x = pad_x as f64;
        let box_y = (win_h - banner_h - pad_y as f64 - box_h).max(0.0);

        Some((box_x, box_y, box_w, box_h))
    }

    pub fn search_overlay_rect(&self) -> Option<(f64, f64, f64, f64)> {
        if !self.search.is_open || self.tabs.is_empty() {
            return None;
        }
        let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
        self.search_overlay_rect_with_panes(&pane_rects)
    }

    pub fn write_to_pane(&self, pane_id: u64, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        let Some(tab) = self.tabs.get(self.active_tab_index) else {
            return;
        };
        if let Some(pane) = tab.tree.find_pane(pane_id) {
            if self.pty_reactor.is_stopped() {
                let _ = pane.pty_master.write(&data);
                return;
            }
            // Fast-path: small input (e.g. single keystrokes <= 4096 bytes) directly calls
            // non-blocking write to avoid reactor wake/channel latency whenever no unwritten bytes
            // are currently buffered in the reactor.
            if !self.pty_reactor.has_buffered_writes() && data.len() <= 4096 {
                match pane.pty_master.write(&data) {
                    Ok(n) if n == data.len() => return,
                    Ok(n) => {
                        let remainder = data[n..].to_vec();
                        let _ = self
                            .pty_reactor
                            .write(self.window_id, tab.id, pane_id, remainder);
                        return;
                    }
                    Err(e)
                        if e.raw_os_error() == Some(libc::EAGAIN)
                            || e.raw_os_error() == Some(libc::EWOULDBLOCK) =>
                    {
                        let _ = self
                            .pty_reactor
                            .write(self.window_id, tab.id, pane_id, data);
                        return;
                    }
                    Err(_) => return,
                }
            }
            let _ = self
                .pty_reactor
                .write(self.window_id, tab.id, pane_id, data);
        }
    }

    #[inline(always)]
    pub fn write_to_active_pane(&self, data: Vec<u8>) {
        let active_id = self.active_pane().id;
        self.write_to_pane(active_id, data);
    }

    fn write_pasted_text(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let formatted = self.active_pane().terminal.format_paste(text);
        let ap = self.active_pane_mut();
        ap.active_command_nav_id = None;
        if ap.terminal.scroll_on_keystroke {
            let grid = ap.terminal.active_grid_mut();
            if grid.scroll_offset != 0
                || ap.smooth_scroll.subpixel_px != 0.0
                || ap.smooth_scroll.anim_offset_px != 0.0
            {
                grid.scroll_offset = 0;
                grid.damage.mark_all();
                ap.smooth_scroll.reset();
                self.content_dirty = true;
            }
        }
        self.write_to_active_pane(formatted.into_bytes());
        self.last_key_instant = std::time::Instant::now();
        self.pending_key_echo_draw = true;
        self.mark_interaction();
        self.needs_redraw = true;
        true
    }

    fn focus_pane_at(&mut self, x: f64, y: f64) {
        if self.tabs.is_empty() {
            return;
        }
        let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
        if let Some(hit) = pane_rects.iter().find(|r| r.contains(x as f32, y as f32)) {
            let pane_id = hit.pane_id;
            let tab = self.active_tab_mut();
            if tab.active_pane_id != pane_id {
                tab.set_active_pane(pane_id);
                self.sync_active_pane_font_size();
                self.content_dirty = true;
                self.needs_redraw = true;
            }
        }
    }

    /// Pastes dropped file paths (shell-quoted and space-separated) into the pane at `(x, y)`.
    pub fn handle_files_dropped(&mut self, paths: &[String], x: f64, y: f64) -> bool {
        let formatted = crate::clipboard::clipboard::format_dropped_paths(paths);
        if formatted.is_empty() {
            return false;
        }
        self.focus_pane_at(x, y);
        self.write_pasted_text(&formatted)
    }

    /// Pastes dropped plain text into the pane at `(x, y)`.
    pub fn handle_text_dropped(&mut self, text: &str, x: f64, y: f64) -> bool {
        if text.is_empty() {
            return false;
        }
        self.focus_pane_at(x, y);
        self.write_pasted_text(text)
    }

    /// Paste text from the clipboard into the active pane.
    ///
    /// Retrieves text using `clipboard::paste()`, formats it according to
    /// bracketed paste mode and newline normalization, resets scroll offset if
    /// `scroll_on_keystroke` is set, writes the bytes to the active pane's PTY,
    /// marks interaction, updates `last_key_instant` for zero-latency frame bypass,
    /// and triggers a redraw.
    pub fn paste_clipboard(&mut self) -> bool {
        match crate::clipboard::clipboard::try_paste() {
            Ok(text) if !text.is_empty() => self.write_pasted_text(&text),
            Ok(_) => false,
            Err(err) => {
                log::warn!("Skipping clipboard paste: {}", err);
                false
            }
        }
    }

    #[inline(always)]
    pub fn paste(&mut self) -> bool {
        self.paste_clipboard()
    }

    #[inline(always)]
    pub fn set_cursor_cached(&mut self, icon: CursorIcon) {
        if self.current_cursor_icon != icon {
            self.current_cursor_icon = icon;
            self.window.set_cursor(icon);
        }
    }

    #[inline]
    pub fn hide_mouse(&mut self) {
        if !self.mouse_hidden {
            self.mouse_hidden = true;
            self.window.set_cursor_visible(false);
        }
    }

    #[inline]
    pub fn unhide_mouse(&mut self) {
        if self.mouse_hidden {
            self.mouse_hidden = false;
            self.window.set_cursor_visible(true);
        }
    }

    #[inline(always)]
    pub fn tab_bar_height(&self) -> f32 {
        if self.tab_bar.is_visible(self.tabs.len()) {
            self.tab_bar.height(self.base_cell_height)
        } else {
            0.0
        }
    }

    #[inline(always)]
    pub fn terminal_padding_px(&self) -> (u32, u32) {
        (
            self.padding_x.round().max(0.0) as u32,
            self.padding_y.round().max(0.0) as u32,
        )
    }

    #[inline(always)]
    pub fn banner_height(&self) -> f32 {
        if self.banner.is_some() { 26.0 } else { 0.0 }
    }

    #[inline(always)]
    pub fn search_box_height(&self) -> f32 {
        if self.search.is_open {
            (self.renderer.tab_glyph_cache.cell_height.max(1) + 8).max(24) as f32
        } else {
            0.0
        }
    }

    #[inline(always)]
    pub fn search_height(&self) -> f32 {
        if self.search.is_open {
            self.search_box_height() + self.terminal_padding_px().1 as f32
        } else {
            0.0
        }
    }

    pub fn recalculate_panes_layout_into(
        &self,
        tab_index: usize,
        pane_rects: &mut Vec<PaneRect>,
        sep_rects: &mut Vec<SeparatorRect>,
    ) {
        let size = self.window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let csd_h = self.window.csd_title_bar_height() as f32;
        let tab_bar_h = self.tab_bar_height();
        let banner_h = self.banner_height();
        let search_h = self.search_height();
        let bottom_bars_h = banner_h + search_h;
        let total_x = 0.0;
        let total_y = csd_h + tab_bar_h;
        let total_w = (width as f32).max(10.0);
        let total_h = (height as f32 - csd_h - tab_bar_h - bottom_bars_h).max(10.0);

        if let Some(tab) = self.tabs.get(tab_index) {
            tab.tree.calculate_layout_into(
                total_x,
                total_y,
                total_w,
                total_h,
                self.separator_size,
                self.padding_x,
                self.padding_y,
                self.base_cell_width,
                self.base_cell_height,
                self.default_font_size,
                self.min_cols,
                self.min_rows,
                pane_rects,
                sep_rects,
            );
        } else {
            pane_rects.clear();
            sep_rects.clear();
        }
    }

    pub fn recalculate_panes_layout(
        &self,
        tab_index: usize,
    ) -> (Vec<PaneRect>, Vec<SeparatorRect>) {
        let mut pane_rects = Vec::with_capacity(8);
        let mut sep_rects = Vec::with_capacity(8);
        self.recalculate_panes_layout_into(tab_index, &mut pane_rects, &mut sep_rects);
        (pane_rects, sep_rects)
    }

    pub fn sync_tab_panes_dimensions(&mut self, tab_index: usize) {
        let (pane_rects, _) = self.recalculate_panes_layout(tab_index);

        if let Some(tab) = self.tabs.get_mut(tab_index) {
            // Both `calculate_layout` and `collect_panes_mut` walk the tree in left-to-right DFS order.
            let panes = tab.tree.collect_panes_mut();
            for (rect, pane) in pane_rects.iter().zip(panes) {
                debug_assert_eq!(pane.id, rect.pane_id);
                let cw = rect.cell_width as u32;
                let ch = rect.cell_height as u32;
                let grid_changed = pane.terminal.grid.width != rect.cols
                    || pane.terminal.grid.height != rect.rows;
                let cell_changed =
                    pane.terminal.cell_width_px != cw || pane.terminal.cell_height_px != ch;
                pane.terminal.set_cell_dimensions(cw, ch);
                if grid_changed {
                    pane.terminal.resize(rect.cols as u32, rect.rows as u32);
                    pane.terminal.active_grid_mut().mark_all_dirty();
                }
                // Programs that display images also need to know when only the pixel size changes.
                if grid_changed || cell_changed {
                    crate::diagnostics::ResizeStats::record_pty_resize();
                    let _ = pane.pty_master.set_size(PtySize::with_cell_size(
                        rect.cols as u16,
                        rect.rows as u16,
                        cw,
                        ch,
                    ));
                }
            }
        }

        if tab_index == self.active_tab_index {
            if let Some(tab) = self.tabs.get(self.active_tab_index) {
                let active_pane = tab.active_pane();
                self.resize_state.last_cols = active_pane.terminal.grid.width;
                self.resize_state.last_rows = active_pane.terminal.grid.height;
            }
        }
    }

    pub fn sync_active_tab_layout(&mut self) {
        self.sync_tab_panes_dimensions(self.active_tab_index);
    }

    pub fn recalculate_grid_size(&self) -> (u32, u32) {
        let size = self.window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let csd_h = self.window.csd_title_bar_height() as f32;
        let tab_bar_h = self.tab_bar_height();
        let banner_h = self.banner_height();
        let search_h = self.search_height();
        let bottom_bars_h = banner_h + search_h;
        let avail_w = (width as f32 - self.padding_x * 2.0).max(10.0);
        let avail_h =
            (height as f32 - csd_h - tab_bar_h - bottom_bars_h - self.padding_y * 2.0).max(10.0);
        let cols = ((avail_w as u32) / self.cell_width().max(1)).max(1);
        let rows = ((avail_h as u32) / self.cell_height().max(1)).max(1);
        (cols, rows)
    }

    pub fn resize_active_tab(&mut self) {
        self.sync_active_tab_layout();
        self.search.invalidate_matches();
        self.needs_redraw = true;
        self.content_dirty = true;
    }

    pub fn set_renderer_font_size(&mut self, size: f32) {
        self.renderer.update_font_size(size);
    }

    pub fn max_font_size_for_active_pane(&self) -> f32 {
        let size = self.window.inner_size();
        let csd_h = self.window.csd_title_bar_height() as f32;
        let tab_bar_h = self.tab_bar_height();
        let banner_h = self.banner_height();
        let search_h = self.search_height();
        let total_h = (size.height as f32 - csd_h - tab_bar_h - banner_h - search_h).max(10.0);

        let pane_h = if let Some(tab) = self.tabs.get(self.active_tab_index) {
            tab.tree
                .find_pane_height(
                    tab.active_pane_id,
                    total_h,
                    self.separator_size,
                    self.min_rows,
                    self.base_cell_height as f32,
                    self.padding_y,
                )
                .unwrap_or(total_h)
        } else {
            total_h
        };

        let text_h = (pane_h - self.padding_y * 2.0).max(1.0);

        crate::app::split::max_font_size_for_1_row(
            text_h,
            self.base_cell_height as f32,
            self.default_font_size,
        )
    }

    pub fn sync_active_pane_font_size(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let max_size = self.max_font_size_for_active_pane();
        let active_pane_font_size = crate::app::split::clamp_font_size_with_max(
            self.active_pane().font_size,
            self.default_font_size,
            max_size,
        );
        let active_pane_id = self.active_tab().active_pane_id;
        if let Some(pane) = self.active_tab_mut().tree.find_pane_mut(active_pane_id) {
            pane.font_size = active_pane_font_size;
        }
        self.active_tab_mut().font_size = active_pane_font_size;
        if (self.current_font_size - active_pane_font_size).abs() > 0.01 {
            self.current_font_size = active_pane_font_size;
            self.set_renderer_font_size(active_pane_font_size);
            self.resize_active_tab();
        }
    }

    pub fn set_font_size(&mut self, size: f32) {
        let max_size = self.max_font_size_for_active_pane();
        let size =
            crate::app::split::clamp_font_size_with_max(size, self.default_font_size, max_size);
        if (self.current_font_size - size).abs() < 0.01
            && !self.tabs.is_empty()
            && (self.active_pane().font_size - size).abs() < 0.01
        {
            return;
        }
        self.current_font_size = size;
        if let Some(tab) = self.tabs.get_mut(self.active_tab_index) {
            tab.font_size = size;
            let active_pane_id = tab.active_pane_id;
            if let Some(pane) = tab.tree.find_pane_mut(active_pane_id) {
                pane.font_size = size;
            }
        }
        self.set_renderer_font_size(size);
        self.resize_active_tab();
    }

    pub fn request_resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);

        if self.resize_state.last_applied_width == width
            && self.resize_state.last_applied_height == height
            && !self.resize_state.is_pending
        {
            return;
        }

        self.resize_state.pending_width = width;
        self.resize_state.pending_height = height;
        self.resize_state.is_pending = true;
        self.needs_redraw = true;
    }

    pub fn apply_pending_resize(&mut self) {
        if !self.resize_state.is_pending {
            return;
        }
        self.resize_state.is_pending = false;
        let width = self.resize_state.pending_width;
        let height = self.resize_state.pending_height;
        self.apply_viewport_resize(width, height);
    }

    pub fn apply_viewport_resize(&mut self, width: u32, height: u32) {
        self.resize_state.is_pending = false;
        let width = width.max(1);
        let height = height.max(1);

        if self.resize_state.last_applied_width == width
            && self.resize_state.last_applied_height == height
            && self.renderer.viewport_width == width
            && self.renderer.viewport_height == height
        {
            return;
        }

        crate::diagnostics::ResizeStats::record_applied_viewport_resize();

        self.resize_state.last_applied_width = width;
        self.resize_state.last_applied_height = height;
        self.last_resize_instant = std::time::Instant::now();

        self.window.resize_dummy(width, height);
        self.renderer.resize(width, height);
        self.resize_active_tab();
        self.needs_redraw = true;
        self.content_dirty = true;
        self.window.request_redraw();
    }

    pub fn resize_renderer(&mut self, width: u32, height: u32) {
        self.apply_viewport_resize(width, height);
    }

    pub fn split_horizontal(&mut self) -> Option<PaneId> {
        self.split_active_pane(SplitDirection::Horizontal)
    }

    pub fn split_vertical(&mut self) -> Option<PaneId> {
        self.split_active_pane(SplitDirection::Vertical)
    }

    pub fn split_active_pane(&mut self, direction: SplitDirection) -> Option<PaneId> {
        if self.tabs.is_empty() {
            return None;
        }

        let tab_id = self.active_tab().id;
        let active_pane_id = self.active_tab().active_pane_id;
        let new_pane_id = self.next_pane_id;
        self.next_pane_id += 1;
        let split_id = self.next_split_id;
        self.next_split_id += 1;

        let csd_h = self.window.csd_title_bar_height() as f32;
        let banner_h = self.banner_height();
        let search_h = self.search_height();
        let avail_w =
            (self.window.inner_size().width.max(1) as f32 - self.padding_x * 2.0).max(10.0);
        let avail_h = (self.window.inner_size().height.max(1) as f32
            - csd_h
            - self.tab_bar_height()
            - banner_h
            - search_h
            - self.padding_y * 2.0)
            .max(10.0);
        let tab_count_panes = self.active_tab().tree.pane_count();
        if tab_count_panes >= crate::app::split::MAX_SPLIT_PANES {
            log::warn!(
                "Maximum split pane limit ({}) reached",
                crate::app::split::MAX_SPLIT_PANES
            );
            return None;
        }

        let cols = ((avail_w as u32) / self.base_cell_width.max(1)).max(1);
        let rows = ((avail_h as u32) / self.base_cell_height.max(1)).max(1);

        let cwd = self.active_pane().current_working_directory();
        let pty_spawn = spawn_terminal_pty_with_size(
            &self.shell_path,
            None,
            cwd.as_deref(),
            Some(PtySize::with_cell_size(
                cols as u16,
                rows as u16,
                self.base_cell_width,
                self.base_cell_height,
            )),
        );
        let pty_master = Arc::new(pty_spawn.ok()?);

        let mut terminal = Terminal::with_config(cols as usize, rows as usize, &self.config);
        terminal.set_cell_dimensions(self.base_cell_width, self.base_cell_height);

        let font_size = self.default_font_size;
        let new_pane = Pane::new(new_pane_id, pty_master.clone(), terminal, font_size, false);

        let split_success = self.active_tab_mut().tree.split_pane(
            active_pane_id,
            new_pane,
            direction,
            0.5,
            split_id,
        );
        if !split_success {
            return None;
        }

        if !self.pty_reactor.is_dummy()
            && let Err(e) =
                self.pty_reactor
                    .register(self.window_id, tab_id, new_pane_id, pty_master)
        {
            log::error!(
                "Failed to register split pane {} with PTY reactor: {}",
                new_pane_id,
                e
            );
            let _ = self.active_tab_mut().remove_pane(new_pane_id);
            return None;
        }

        let tab = self.active_tab_mut();
        tab.set_active_pane(new_pane_id);
        tab.clear_unfocused_selections();
        self.sync_active_pane_font_size();
        self.sync_active_tab_layout();
        self.needs_redraw = true;
        self.content_dirty = true;
        self.tab_bar_dirty = true;

        Some(new_pane_id)
    }

    pub fn close_pane(&mut self) -> bool {
        if self.tabs.is_empty() {
            self.should_close = true;
            return true;
        }
        let tab_id = self.active_tab().id;
        let pane_id = self.active_tab().active_pane_id;
        self.close_pane_in_tab(tab_id, pane_id)
    }

    pub fn close_pane_in_tab(&mut self, tab_id: u64, pane_id: u64) -> bool {
        let tab_idx = match self.tabs.iter().position(|t| t.id == tab_id) {
            Some(idx) => idx,
            None => return false,
        };

        let tab = &mut self.tabs[tab_idx];
        if tab.tree.pane_count() <= 1 {
            return self.close_tab(tab_idx);
        }

        let removed = tab.remove_pane(pane_id);
        if removed.is_some() {
            let _ = self.pty_reactor.unregister(self.window_id, tab_id, pane_id);
            self.dragging_separator = None;
            self.last_separator_drag_sync = None;
            if self.mouse_down_pane_id == Some(pane_id) {
                self.mouse_down_pane_id = None;
                self.is_mouse_down = false;
            }
            tab.clear_unfocused_selections();
            self.sync_active_pane_font_size();
            self.sync_tab_panes_dimensions(tab_idx);
            self.release_memory();
            self.tab_bar_dirty = true;
            self.needs_redraw = true;
            self.content_dirty = true;
        }
        false
    }

    pub fn focus_direction(&mut self, direction: FocusDirection) -> bool {
        if self.tabs.is_empty() {
            return false;
        }

        let (pane_rects, _) = self.recalculate_panes_layout(self.active_tab_index);
        let active_pane_id = self.active_tab().active_pane_id;

        if let Some(target_id) =
            crate::app::split::find_neighbor_pane(&pane_rects, active_pane_id, direction)
        {
            let tab = self.active_tab_mut();
            tab.set_active_pane(target_id);
            tab.clear_unfocused_selections();
            self.search.invalidate_for_pane_switch(target_id);
            self.sync_active_pane_font_size();
            self.needs_redraw = true;
            self.content_dirty = true;
            return true;
        }
        false
    }

    pub fn focus_next_pane(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let tab = self.active_tab_mut();
        let pane_ids = tab.tree.collect_pane_ids();
        if pane_ids.len() > 1
            && let Some(pos) = pane_ids.iter().position(|&id| id == tab.active_pane_id)
        {
            let next_pos = (pos + 1) % pane_ids.len();
            let next_id = pane_ids[next_pos];
            tab.set_active_pane(next_id);
            tab.clear_unfocused_selections();
            self.search.invalidate_for_pane_switch(next_id);
            self.sync_active_pane_font_size();
            self.needs_redraw = true;
            self.content_dirty = true;
        }
    }

    pub fn focus_previous_pane(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let tab = self.active_tab_mut();
        let pane_ids = tab.tree.collect_pane_ids();
        if pane_ids.len() > 1
            && let Some(pos) = pane_ids.iter().position(|&id| id == tab.active_pane_id)
        {
            let prev_pos = (pos + pane_ids.len() - 1) % pane_ids.len();
            let prev_id = pane_ids[prev_pos];
            tab.set_active_pane(prev_id);
            tab.clear_unfocused_selections();
            self.search.invalidate_for_pane_switch(prev_id);
            self.sync_active_pane_font_size();
            self.needs_redraw = true;
            self.content_dirty = true;
        }
    }

    pub fn adjust_active_split_ratio(&mut self, delta: f32) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let active_pane_id = self.active_tab().active_pane_id;
        let tab = self.active_tab_mut();
        let adjusted = tab.tree.adjust_ancestor_split_ratio(active_pane_id, delta);
        if adjusted {
            self.sync_active_tab_layout();
            self.needs_redraw = true;
            self.content_dirty = true;
            return true;
        }
        false
    }

    pub fn create_tab(
        &mut self,
        working_directory: Option<String>,
        command: Option<Vec<String>>,
        custom_title: Option<String>,
        hold: Option<bool>,
    ) -> u64 {
        let working_directory = working_directory.or_else(|| {
            if !self.tabs.is_empty() {
                self.active_pane().current_working_directory()
            } else {
                None
            }
        });

        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let pane_id = self.next_pane_id;
        self.next_pane_id += 1;

        let was_visible = self.tab_bar.is_visible(self.tabs.len());

        let tab_font_size = self.default_font_size;
        if (self.current_font_size - tab_font_size).abs() > 0.01 {
            self.current_font_size = tab_font_size;
            self.set_renderer_font_size(tab_font_size);
        }

        let (cols, rows) = self.recalculate_grid_size();

        let pty_spawn = spawn_terminal_pty_with_size(
            &self.shell_path,
            command.as_deref(),
            working_directory.as_deref(),
            Some(PtySize::with_cell_size(
                cols as u16,
                rows as u16,
                self.cell_width(),
                self.cell_height(),
            )),
        );

        let pty_master = match pty_spawn {
            Ok(pty) => Arc::new(pty),
            Err(e) => {
                log::error!("Critical failure spawning terminal shell process: {}", e);
                return self
                    .tabs
                    .get(self.active_tab_index)
                    .map(|t| t.id)
                    .unwrap_or(0);
            }
        };

        let mut terminal = Terminal::with_config(cols as usize, rows as usize, &self.config);
        terminal.set_cell_dimensions(self.cell_width(), self.cell_height());
        let initial_title = custom_title.clone().unwrap_or_else(|| "velox".to_string());

        if !self.pty_reactor.is_dummy()
            && let Err(e) =
                self.pty_reactor
                    .register(self.window_id, tab_id, pane_id, pty_master.clone())
        {
            log::error!(
                "Failed to register tab {} pane {} with PTY reactor: {}",
                tab_id,
                pane_id,
                e
            );
        }

        let pane = Pane::with_title(
            pane_id,
            pty_master,
            terminal,
            custom_title.clone(),
            initial_title.clone(),
            tab_font_size,
            hold.unwrap_or(false),
        );

        let tab = Tab::with_pane(
            tab_id,
            pane,
            custom_title,
            initial_title,
            hold.unwrap_or(false),
            tab_font_size,
        );

        self.tabs.push(tab);
        self.active_tab_index = self.tabs.len() - 1;

        let is_now_visible = self.tab_bar.is_visible(self.tabs.len());
        if was_visible != is_now_visible {
            self.resize_active_tab();
        } else {
            self.sync_active_tab_layout();
        }

        self.tab_bar_dirty = true;
        self.needs_redraw = true;
        self.content_dirty = true;
        tab_id
    }

    pub fn close_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }

        let removed_tab = self.tabs.remove(index);
        self.dragging_tab = None;
        self.dragging_separator = None;
        self.last_separator_drag_sync = None;
        self.mouse_down_pane_id = None;
        self.is_mouse_down = false;
        for pane in removed_tab.tree.panes() {
            let _ = self
                .pty_reactor
                .unregister(self.window_id, removed_tab.id, pane.id);
        }

        if self.tabs.is_empty() {
            self.should_close = true;
            return true;
        }

        if index < self.active_tab_index {
            self.active_tab_index -= 1;
        } else if self.active_tab_index >= self.tabs.len() {
            self.active_tab_index = self.tabs.len().saturating_sub(1);
        }

        let active_font_size = self.tabs[self.active_tab_index].active_pane().font_size;
        self.tabs[self.active_tab_index].font_size = active_font_size;
        if (self.current_font_size - active_font_size).abs() > 0.01 {
            self.current_font_size = active_font_size;
            self.set_renderer_font_size(active_font_size);
        }

        self.resize_active_tab();

        self.release_memory();
        self.tab_bar_dirty = true;
        self.needs_redraw = true;
        self.content_dirty = true;
        for pane in self.tabs[self.active_tab_index].tree.panes_mut() {
            pane.terminal.active_grid_mut().mark_all_dirty();
        }
        false
    }

    pub fn switch_tab(&mut self, index: usize) {
        if index < self.tabs.len() && index != self.active_tab_index {
            self.active_tab_index = index;
            let active_pane_font_size = self.active_pane().font_size;
            self.tabs[index].font_size = active_pane_font_size;
            if (self.current_font_size - active_pane_font_size).abs() > 0.01 {
                self.current_font_size = active_pane_font_size;
                self.set_renderer_font_size(active_pane_font_size);
            }
            self.sync_tab_panes_dimensions(index);
            let new_active_id = self.active_pane().id;
            self.search.invalidate_for_pane_switch(new_active_id);
            self.window.set_title(&self.tabs[index].current_title);
            self.current_title = self.tabs[index].current_title.clone();
            self.tab_bar_dirty = true;
            self.needs_redraw = true;
            self.content_dirty = true;
            for pane in self.tabs[index].tree.panes_mut() {
                pane.terminal.active_grid_mut().mark_all_dirty();
            }
        }
    }

    pub fn next_tab(&mut self) {
        if !self.tabs.is_empty() {
            let next = (self.active_tab_index + 1) % self.tabs.len();
            self.switch_tab(next);
        }
    }

    pub fn prev_tab(&mut self) {
        if !self.tabs.is_empty() {
            let prev = (self.active_tab_index + self.tabs.len() - 1) % self.tabs.len();
            self.switch_tab(prev);
        }
    }

    /// Reorders a tab from slot `from` to slot `to`.
    ///
    /// Updates the active tab index, marks the tab bar cache dirty, resets the cached render
    /// info, updates `last_resize_instant` for zero-latency frame timing, marks all renderer damage,
    /// and flags the active panes as dirty for immediate presentation across all display backends.
    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from < self.tabs.len() && to < self.tabs.len() && from != to {
            let tab = self.tabs.remove(from);
            self.tabs.insert(to, tab);
            self.active_tab_index = to;
            self.tab_bar_dirty = true;
            self.tab_bar_render_cache = None;
            self.needs_redraw = true;
            self.content_dirty = true;
            self.last_resize_instant = std::time::Instant::now();
            self.renderer.damage.mark_all();
            for pane in self.tabs[to].tree.panes_mut() {
                pane.terminal.active_grid_mut().mark_all_dirty();
            }
        }
    }

    fn update_active_tab_title(&mut self) {
        if let Some(active_tab) = self.tabs.get_mut(self.active_tab_index)
            && (active_tab.update_title() || self.current_title != active_tab.current_title)
        {
            self.window.set_title(&active_tab.current_title);
            self.current_title = active_tab.current_title.clone();
            self.tab_bar_dirty = true;
            self.renderer.prev_csd_hash = 0;
            self.needs_redraw = true;
        }
    }

    fn update_tab_bar_cache_if_dirty(&mut self) {
        let is_tab_bar_visible = self.tab_bar.is_visible(self.tabs.len());
        if is_tab_bar_visible && (self.tab_bar_dirty || self.tab_bar_render_cache.is_none()) {
            for tab in &mut self.tabs {
                let _ = tab.update_title();
            }
            let headers: Vec<TabHeaderInfo> = self
                .tabs
                .iter()
                .enumerate()
                .map(|(i, t)| TabHeaderInfo {
                    title: t.current_title.clone(),
                    is_active: i == self.active_tab_index,
                    is_hovered: self.tab_bar.hovered_tab == Some(i),
                    is_close_hovered: self.tab_bar.hovered_close == Some(i),
                })
                .collect();
            self.tab_bar_render_cache = Some(TabBarRenderInfo {
                height: self.tab_bar.height(self.base_cell_height),
                tabs: headers,
                show_new_tab: self.tab_bar.show_new_tab_button,
                is_new_tab_hovered: self.tab_bar.hovered_new_tab,
                show_close_button: self.tab_bar.show_close_button,
            });
            self.tab_bar_dirty = false;
        } else if !is_tab_bar_visible {
            self.tab_bar_render_cache = None;
        }
    }

    fn prepare_separator_render_data(
        sep_rects: Vec<crate::app::split::SeparatorRect>,
        active_pane_rect: Option<crate::app::split::PaneRect>,
        dragging_separator: Option<DraggingSeparator>,
        hovered_separator: Option<SplitId>,
    ) -> Vec<SeparatorRenderData> {
        let dragging_split_id = dragging_separator.map(|d| d.split_id);
        let hovered_split_id = hovered_separator;

        sep_rects
            .into_iter()
            .map(|r| {
                let active_segment = active_pane_rect.and_then(|ap| r.active_segment_for_pane(&ap));
                let is_active = active_segment.is_some();
                SeparatorRenderData {
                    rect: r,
                    is_active,
                    active_segment,
                    is_hovered: hovered_split_id == Some(r.split_id),
                    is_dragging: dragging_split_id == Some(r.split_id),
                }
            })
            .collect()
    }

    #[inline(always)]
    pub(crate) fn compute_cursor_visibility(
        is_active: bool,
        scroll_offset: usize,
        grid_cursor_visible: bool,
        cursor_blink_enabled: bool,
        cursor_blink_on: bool,
    ) -> bool {
        is_active
            && scroll_offset == 0
            && grid_cursor_visible
            && (!cursor_blink_enabled || cursor_blink_on)
    }

    fn prepare_pane_render_data<'a>(
        pane_rects: &[crate::app::split::PaneRect],
        panes: &[&'a Pane],
        active_pane_id: PaneId,
        cursor_blink_enabled: bool,
        cursor_blink_on: bool,
        is_focused: bool,
    ) -> Vec<CpuPaneRenderData<'a>> {
        let mut pane_render_datas = Vec::with_capacity(pane_rects.len());

        for (rect, &pane) in pane_rects.iter().zip(panes.iter()) {
            debug_assert_eq!(pane.id, rect.pane_id);
            let active_grid = pane.terminal.active_grid();
            let width = active_grid.width;
            let offset = active_grid.scroll_offset;
            let is_active = pane.id == active_pane_id;

            let cursor_visible = Self::compute_cursor_visibility(
                is_active,
                offset,
                active_grid.cursor.visible,
                cursor_blink_enabled,
                cursor_blink_on,
            );

            let cursor_shape = if !is_focused
                && active_grid.cursor.shape == crate::screen::cursor::CursorShape::Block
            {
                crate::screen::cursor::CursorShape::HollowBlock
            } else {
                active_grid.cursor.shape
            };

            let display_cursor_x = active_grid.cursor.x.min(width.saturating_sub(1));

            pane_render_datas.push(CpuPaneRenderData {
                pane_id: pane.id,
                rect: *rect,
                cells: &active_grid.cells,
                grid: active_grid,
                font_size: pane.font_size,
                theme: &pane.terminal.theme,
                bold_is_bright: pane.terminal.bold_is_bright,
                cursor_visible,
                cursor_shape,
                display_cursor_x,
                is_active,
            });
        }

        pane_render_datas
    }

    pub fn draw(&mut self) {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 || self.tabs.is_empty() {
            return;
        }

        // If a resize is pending or window inner size does not match renderer viewport size,
        // apply the resize FIRST so renderer dimensions, terminal grids, and window buffer
        // are perfectly synchronized before rendering any pixels.
        if self.resize_state.is_pending
            || self.renderer.viewport_width != size.width
            || self.renderer.viewport_height != size.height
        {
            self.apply_viewport_resize(size.width, size.height);
        }

        crate::diagnostics::ResizeStats::record_frame_rendered();
        if self.renderer.damage.full_redraw {
            crate::diagnostics::ResizeStats::record_full_redraw();
        }

        self.last_frame_instant = std::time::Instant::now();

        // 1. Ensure renderer font size matches the active pane's isolated font size
        self.sync_active_pane_font_size();

        // 2. Update title for active tab (and window title)
        self.update_active_tab_title();

        // 3. Update tab bar render cache if dirty
        self.update_tab_bar_cache_if_dirty();

        // 4. Compute layouts & active pane
        let (mut pane_rects, mut sep_rects) = self.recalculate_panes_layout(self.active_tab_index);

        // Ensure all pane terminals are synchronized with the computed layout before rendering
        // in a single left-to-right DFS pass (avoiding O(P²) `find_pane` lookups).
        let mut needs_layout_sync = false;
        if let Some(tab) = self.tabs.get(self.active_tab_index) {
            let panes = tab.tree.collect_panes();
            for (rect, pane) in pane_rects.iter().zip(panes.iter()) {
                debug_assert_eq!(pane.id, rect.pane_id);
                if pane.terminal.grid.width != rect.cols
                    || pane.terminal.grid.height != rect.rows
                    || pane.terminal.cell_width_px != rect.cell_width as u32
                    || pane.terminal.cell_height_px != rect.cell_height as u32
                {
                    needs_layout_sync = true;
                    break;
                }
            }
        }
        if needs_layout_sync {
            self.sync_active_tab_layout();
            self.search.matches_dirty = true;
            self.recalculate_panes_layout_into(
                self.active_tab_index,
                &mut pane_rects,
                &mut sep_rects,
            );
        }

        let active_tab = &self.tabs[self.active_tab_index];
        let active_pane_id = active_tab.active_pane_id;
        let panes = active_tab.tree.collect_panes();
        let active_pane_rect = pane_rects
            .iter()
            .find(|r| r.pane_id == active_pane_id)
            .copied();

        // 5. Prepare separator & pane render data
        let separator_render_datas = Self::prepare_separator_render_data(
            sep_rects,
            active_pane_rect,
            self.dragging_separator,
            self.hovered_separator,
        );

        let fallback_theme;
        let active_theme = if let Some(active_pane) = panes.iter().find(|p| p.id == active_pane_id)
        {
            &active_pane.terminal.theme
        } else if let Some(first_pane) = panes.first() {
            &first_pane.terminal.theme
        } else {
            fallback_theme = crate::theme::theme::Theme::default();
            &fallback_theme
        };

        let effective_separator_color = self
            .separator_color
            .as_deref()
            .and_then(|spec| active_theme.parse_color_spec(spec));
        let effective_active_separator_color = self
            .active_separator_color
            .as_deref()
            .and_then(|spec| active_theme.parse_color_spec(spec))
            .or_else(|| Some(active_theme.resolve_tab_accent_color()));

        let cpu_pane_render_datas = Self::prepare_pane_render_data(
            &pane_rects,
            &panes,
            active_pane_id,
            self.cursor_blink_enabled,
            self.cursor_blink_on,
            self.is_focused,
        );

        if self.smooth_scroll_enabled {
            for (rect, pane) in pane_rects.iter().zip(panes.iter()) {
                let cell_h = rect.cell_height.round().max(1.0) as u32;
                let (vis_offset, sub_y) = pane.visual_scroll_position(cell_h);
                self.renderer
                    .set_pane_smooth_scroll(pane.id, vis_offset, sub_y);
            }
        }

        let effective_dim = if !self.is_focused {
            self.window_dim
        } else {
            0.0
        };

        let is_tab_bar_visible = self.tab_bar.is_visible(self.tabs.len());
        let tab_bar_info = if is_tab_bar_visible {
            self.tab_bar_render_cache.as_ref()
        } else {
            None
        };

        let csd_height = self.window.csd_title_bar_height();
        self.renderer.csd_height = csd_height;

        if self.search.is_open {
            if self.search.matches_dirty {
                if let Some(tab) = self.tabs.get(self.active_tab_index) {
                    if let Some(pane) = tab.tree.find_pane(tab.active_pane_id) {
                        self.search.recompute_matches(pane.terminal.active_grid());
                    }
                }
            }
            self.renderer
                .set_search_matches(&self.search.matches, self.search.active_match_index);
        } else {
            self.renderer.clear_search_matches();
        }

        // 6. Render & Present
        let damage_rect = self.renderer.render_splits(
            &cpu_pane_render_datas,
            &separator_render_datas,
            self.opacity,
            effective_dim,
            self.is_focused,
            None,
            tab_bar_info,
            effective_separator_color,
            effective_active_separator_color,
        );

        let mut final_damage = damage_rect;

        if self.search.is_open && !pane_rects.is_empty() {
            let banner_h = self.banner_height() as u32;
            let (pad_x, pad_y) = self.terminal_padding_px();
            if let Some(search_damage) =
                self.renderer
                    .render_search_overlay(&self.search, banner_h, pad_x, pad_y)
            {
                final_damage = Some(match final_damage {
                    Some(dmg) => dmg.union(search_damage),
                    None => search_damage,
                });
            }
        }

        if csd_height > 0 {
            let mut win_state = self.window.csd_window_state();
            if self.is_focused {
                win_state |= crate::window::csd::CsdWindowState::ACTIVATED;
            } else {
                win_state.remove(crate::window::csd::CsdWindowState::ACTIVATED);
            }
            if self.window.is_maximized() {
                win_state |= crate::window::csd::CsdWindowState::MAXIMIZED;
            }
            let metrics = crate::window::csd::CsdMetrics {
                height: csd_height,
                ..self.csd_metrics
            };
            let csd_redrawn = self.renderer.render_csd_title_bar_with_metrics(
                &self.current_title,
                self.is_focused,
                win_state,
                self.hovered_csd_button,
                self.pressed_csd_button,
                &self.csd_button_layout,
                &self.csd_palette,
                &metrics,
            );
            if csd_redrawn {
                let csd_damage = crate::window::DamageRect {
                    x: 0,
                    y: 0,
                    width: self.renderer.viewport_width,
                    height: csd_height.min(self.renderer.viewport_height),
                };
                final_damage = Some(match final_damage {
                    Some(dmg) => dmg.union(csd_damage),
                    None => csd_damage,
                });
            }

            // Continuously maintain 1px window border on un-snapped edges so pane damage
            // (e.g. typing at shell prompt or scrolling) never cuts out or makes borders transparent.
            let border_color = if self.is_focused {
                self.csd_palette.border
            } else {
                self.csd_palette.inactive_border
            };
            self.renderer
                .render_csd_window_borders_for_state(0xFF000000 | (border_color & 0x00FFFFFF), win_state);
        }

        if let Some(ref banner) = self.banner {
            let banner_y = self.renderer.viewport_height.saturating_sub(26);
            self.renderer.render_alert_banner(banner, banner_y, 26);
            let banner_damage = crate::window::DamageRect {
                x: 0,
                y: banner_y,
                width: self.renderer.viewport_width,
                height: 26,
            };
            final_damage = Some(match final_damage {
                Some(dmg) => dmg.union(banner_damage),
                None => banner_damage,
            });
        }

        if let Some(ref dialog) = self.confirm_exit_dialog {
            let banner_h = self.banner_height() as u32;
            let (pad_x, pad_y) = self.terminal_padding_px();
            if let Some(dialog_damage) = self
                .renderer
                .render_confirm_exit_dialog(dialog, banner_h, pad_x, pad_y)
            {
                final_damage = Some(match final_damage {
                    Some(dmg) => dmg.union(dialog_damage),
                    None => dialog_damage,
                });
            }
        }

        if let Some(until) = self.visual_bell_until
            && std::time::Instant::now() < until
            && let Some(bell_damage) = self.renderer.draw_visual_bell_border()
        {
            final_damage = Some(match final_damage {
                Some(dmg) => dmg.union(bell_damage),
                None => bell_damage,
            });
        }

        self.window.present_frame(
            self.renderer.framebuffer.as_slice(),
            self.renderer.viewport_width as usize,
            final_damage,
        );

        if let Some(active_tab) = self.tabs.get_mut(self.active_tab_index) {
            for pane in active_tab.tree.panes_mut() {
                pane.terminal.active_grid_mut().clear_damage();
            }
        }
    }

    /// Applies updated scaled CSD metrics to both `WindowState` and the platform window.
    fn apply_csd_metrics(&mut self, metrics: crate::window::csd::CsdMetrics) -> bool {
        if self.csd_metrics == metrics {
            return false;
        }
        let height_changed = self.csd_metrics.height != metrics.height;
        self.csd_metrics = metrics;
        self.window.set_csd_height(metrics.height);
        self.window.set_csd_corner_radius(metrics.corner_radius);
        height_changed
    }

    /// Checks if the desktop theme (dark/light mode), metrics, or button layout changed,
    /// updating `csd_palette` and marking damage for an immediate redraw if so.
    pub fn update_csd_theme_if_changed(&mut self) -> bool {
        self.last_csd_theme_poll = std::time::Instant::now();
        let dec_cfg = self.config.decorations_config();
        let new_palette = crate::window::csd::CsdPalette::resolve(
            dec_cfg.as_ref(),
            &self.renderer.palette,
        );
        let new_layout = crate::window::csd::CsdButtonLayout::detect_system();
        let dpi_scale = self.window.scale_factor();
        let new_metrics = crate::window::csd::CsdMetrics::resolve(dec_cfg.as_ref()).scaled(dpi_scale);

        let mut changed = false;
        let mut height_changed = false;
        if self.csd_palette != new_palette {
            self.csd_palette = new_palette;
            self.window.set_csd_shadow_spec(new_palette.shadow);
            changed = true;
        }
        if self.csd_button_layout != new_layout {
            self.csd_button_layout = new_layout;
            changed = true;
        }
        if self.csd_metrics != new_metrics {
            height_changed = self.apply_csd_metrics(new_metrics);
            changed = true;
        }
        if changed || self.double_click_timeout_ms == 0 {
            self.double_click_timeout_ms =
                crate::window::desktop::detect_double_click_timeout_ms() as u128;
        }

        if self.window.uses_csd()
            && (changed
                || self.renderer.csd_title_font.is_none()
                || self.renderer.csd_icons.is_none())
        {
            let text_scale = crate::window::desktop::detect_text_scaling_factor() * dpi_scale as f32;
            let next_key = crate::window::desktop::detect_titlebar_font()
                .map(|s| s.cache_key(text_scale));
            let cur_key = self
                .renderer
                .csd_title_font
                .as_ref()
                .map(|f| f.cache_key().clone());
            if cur_key != next_key {
                self.renderer.csd_title_font =
                    crate::renderer::title_font::CsdTitleFont::from_system_with_dpi(
                        dpi_scale as f32,
                    );
                changed = true;
            }
            let scale_milli = (dpi_scale * 1000.0).round() as u32;
            let next_wm_theme = crate::window::desktop::detect_wm_theme_name();
            let cur_icon_key = self
                .renderer
                .csd_icons
                .as_ref()
                .map(|i| (i.theme.as_str(), i.scale_milli));
            if cur_icon_key != next_wm_theme.as_deref().map(|t| (t, scale_milli)) {
                self.renderer.csd_icons = next_wm_theme
                    .as_deref()
                    .and_then(|t| crate::window::csd_icons::CsdIconSet::load_scaled(t, dpi_scale));
                changed = true;
            }
        }

        if changed {
            if height_changed {
                self.sync_active_tab_layout();
            }
            self.renderer.prev_csd_hash = 0;
            self.renderer.damage.mark_all();
            self.needs_redraw = true;
        }

        changed
    }

    /// Hot-applies an updated configuration across this window, reloading theme palettes,
    /// typography metrics, tab bar styles, CSD window decorations, and resizing pane grids
    /// without interrupting active child processes or PTY sessions.
    pub fn apply_config_reload(
        &mut self,
        new_config: &Config,
        diagnostics: &[crate::config::loader::ConfigDiagnostic],
    ) {
        // 1. Diagnostics Banner: update or clear
        let banner_changed = match (&self.banner, diagnostics.first()) {
            (None, None) => false,
            (Some(b), Some(d)) => b.severity != d.severity || b.message != format!("{d}"),
            _ => true,
        };
        if banner_changed {
            self.banner = if let Some(diag) = diagnostics.first() {
                Some(AlertBanner {
                    severity: diag.severity,
                    message: format!("{diag}"),
                    dismiss_hovered: false,
                })
            } else {
                None
            };
        }

        // 2. Palette & Themes: only update if colors, theme, opacity, or dimming changed
        let colors_changed = self.config.colors != new_config.colors
            || self.config.theme != new_config.theme
            || self.config.window.cursor_color != new_config.window.cursor_color
            || self.config.window.cursor_text_color != new_config.window.cursor_text_color
            || self.config.tabs.tab_accent_color != new_config.tabs.tab_accent_color
            || (self.config.opacity() - new_config.opacity()).abs() > 0.001
            || (self.config.window_dim() - new_config.window_dim()).abs() > 0.001;

        if colors_changed {
            let new_theme = crate::theme::theme::Theme::from_config(new_config);
            self.renderer.update_theme_and_palette(&new_theme, new_config.opacity());
            self.opacity = new_config.opacity();
            self.window_dim = new_config.window_dim();
            self.window.set_opacity(self.opacity);

            // Update all terminal panes across all tabs
            for tab in &mut self.tabs {
                for pane in tab.tree.panes_mut() {
                    pane.terminal.apply_theme_reload(&new_theme, new_config);
                }
            }
        }

        if self.config.graphics != new_config.graphics {
            for tab in &mut self.tabs {
                for pane in tab.tree.panes_mut() {
                    pane.terminal.apply_graphics_config(&new_config.graphics);
                }
            }
            self.needs_redraw = true;
        }

        // Compares the file as well, so this also picks up a replaced image.
        let background_changed = self.renderer.set_background(
            crate::renderer::background::BackgroundSettings::from_config(new_config),
        );

        // 3. CSD Window Decorations: only update if decorations config or palette changed
        let decorations_changed = self.config.decorations_config() != new_config.decorations_config();
        if decorations_changed || colors_changed {
            self.csd_palette = crate::window::csd::CsdPalette::resolve(
                new_config.decorations_config().as_ref(),
                &self.renderer.palette,
            );
            self.window.set_csd_shadow_spec(self.csd_palette.shadow);
            let new_metrics =
                crate::window::csd::CsdMetrics::resolve(new_config.decorations_config().as_ref())
                    .scaled(self.window.scale_factor());
            let csd_height_changed = self.apply_csd_metrics(new_metrics);
            self.renderer.prev_csd_hash = 0;
            if csd_height_changed {
                self.sync_active_tab_layout();
            }
        }

        // 4. Font, Typography, Padding & Terminal Grid Sizing
        let font_family_changed = self.config.font_family() != new_config.font_family();
        let font_size_changed = (self.config.font_size() - new_config.font_size()).abs() > 0.01;
        let line_height_changed = (self.config.line_height().unwrap_or(1.0)
            - new_config.line_height().unwrap_or(1.0))
        .abs()
            > 0.01;
        let font_scale_changed = (self.config.font_scale_multiplier().unwrap_or(1.0)
            - new_config.font_scale_multiplier().unwrap_or(1.0))
        .abs()
            > 0.01;
        let nerd_scale_changed = (self.config.nerd_font_scale().unwrap_or(1.0)
            - new_config.nerd_font_scale().unwrap_or(1.0))
        .abs()
            > 0.01;
        let padding_changed = (self.padding_x - new_config.pane_padding_x().unwrap_or(8.0)).abs() > 0.01
            || (self.padding_y - new_config.pane_padding_y().unwrap_or(4.0)).abs() > 0.01;

        if font_family_changed || font_size_changed || line_height_changed || font_scale_changed {
            let font_family = new_config.font_family();
            let font_size = new_config.font_size();
            let font_scale = new_config.font_scale_multiplier().unwrap_or(1.0);
            let line_height = new_config.line_height().unwrap_or(1.0);
            let tab_font_size = new_config.tab_font_size();

            if let Err(e) = self.renderer.update_font(
                font_family,
                font_size,
                font_scale,
                line_height,
                tab_font_size,
            ) {
                log::warn!("Live reload font update error: {}", e);
            }

            self.default_font_size = font_size;
            self.current_font_size = font_size;
            self.base_cell_width = self.renderer.glyph_cache.cell_width;
            self.base_cell_height = self.renderer.glyph_cache.cell_height;
            self.renderer.prev_csd_hash = 0;

            for tab in &mut self.tabs {
                tab.font_size = font_size;
                for pane in tab.tree.panes_mut() {
                    pane.font_size = font_size;
                }
            }
        }

        if nerd_scale_changed {
            self.renderer
                .set_nerd_font_scale(new_config.nerd_font_scale().unwrap_or(1.0));
        }

        self.padding_x = new_config.pane_padding_x().unwrap_or(8.0);
        self.padding_y = new_config.pane_padding_y().unwrap_or(4.0);

        // 5. Tab Bar Configuration
        let tabs_changed = self.config.tabs != new_config.tabs;
        if tabs_changed {
            self.tab_bar = TabBar::from_config(new_config);
            self.tab_bar_dirty = true;
            self.tab_bar_render_cache = None;
        }

        // 6. Pane Separators & Preferences
        let panes_changed = self.config.panes != new_config.panes;
        if panes_changed {
            self.separator_size = new_config.pane_separator_size();
            self.min_cols = new_config.pane_minimum_columns();
            self.min_rows = new_config.pane_minimum_rows();
            self.separator_color = new_config.pane_separator_color().map(String::from);
            self.active_separator_color = new_config.pane_active_separator_color().map(String::from);
        }
        self.scroll_multiplier = new_config.scroll_multiplier().unwrap_or(1.0);
        self.smooth_scroll_enabled = new_config.smooth_scroll();
        self.cursor_blink_enabled = new_config.cursor_blink().unwrap_or(true);
        self.hide_mouse_on_typing = new_config.hide_mouse_on_typing().unwrap_or(true);

        let scroll_on_output = new_config.scroll_on_output().unwrap_or(true);
        let scroll_on_keystroke = new_config.scroll_on_keystroke().unwrap_or(true);
        let bold_is_bright = new_config.bold_is_bright().unwrap_or(true);
        for tab in &mut self.tabs {
            for pane in tab.tree.panes_mut() {
                pane.terminal.scroll_on_output = scroll_on_output;
                pane.terminal.scroll_on_keystroke = scroll_on_keystroke;
                pane.terminal.bold_is_bright = bold_is_bright;
            }
        }

        if new_config.repeat_delay().is_some() || new_config.repeat_rate().is_some() {
            self.window.set_key_repeat(new_config.repeat_delay(), new_config.repeat_rate());
        }

        // 7. If font or padding changed, recalculate dimensions across all tabs and panes
        if font_family_changed
            || font_size_changed
            || line_height_changed
            || font_scale_changed
            || padding_changed
        {
            let num_tabs = self.tabs.len();
            for idx in 0..num_tabs {
                self.sync_tab_panes_dimensions(idx);
            }
        }

        let mut cleared_visual_bell = false;
        if !new_config.visible_bell() && self.visual_bell_until.take().is_some() {
            cleared_visual_bell = true;
        }
        if !new_config.urgent_bell() {
            self.window.set_urgent(false);
        }

        // 8. Commit updated config and request redraw only if visual properties changed
        let needs_redraw = banner_changed
            || colors_changed
            || font_family_changed
            || font_size_changed
            || line_height_changed
            || font_scale_changed
            || nerd_scale_changed
            || padding_changed
            || tabs_changed
            || panes_changed
            || cleared_visual_bell
            || background_changed
            || self.config.cursor_shape() != new_config.cursor_shape();

        self.config = new_config.clone();
        if needs_redraw {
            self.renderer.damage.mark_all();
            self.content_dirty = true;
            self.needs_redraw = true;
            self.window.request_redraw();
        }
    }
}

const ACTIVE_PTY_BUDGET_BYTES: usize = 256 * 1024;
const BG_PTY_BUDGET_BYTES: usize = 128 * 1024;
const BG_PTY_TYPING_BUDGET_BYTES: usize = 64 * 1024;
const ACTIVE_PTY_BUDGET: std::time::Duration = std::time::Duration::from_millis(3);
const TOTAL_PTY_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);
const BG_PTY_TYPING_BUDGET: std::time::Duration = std::time::Duration::from_millis(1);
const PTY_ACK_THRESHOLD_BYTES: usize = 64 * 1024;

const MAX_STAGE_EVENTS_PER_TICK: usize = 128;
const MAX_STAGE_BYTES_PER_TICK: usize = 1024 * 1024;
const STAGE_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(2);
const MAX_STAGED_PTY_BYTES: usize = 8 * 1024 * 1024;
const MAX_EXIT_EVENTS_PER_TICK: usize = 32;
const MAX_IPC_EVENTS_PER_TICK: usize = 1;

#[derive(Default)]
pub(crate) struct PanePtyQueue {
    pub(crate) chunks: VecDeque<Vec<u8>>,
    pub(crate) total_bytes: usize,
    pub(crate) unacked_bytes: usize,
    pub(crate) pending_exit: bool,
}

pub struct App {
    pub(crate) event_loop_proxy: EventLoopProxy,
    pub(crate) event_receiver: Arc<BoundedEventQueue>,
    pub(crate) wake_fd: Option<Arc<OwnedFd>>,
    pub(crate) modifiers: ModifiersState,
    pub(crate) windows: HashMap<WindowId, WindowState>,
    pub(crate) next_window_id: u64,
    pub(crate) daemon_mode: bool,
    pub(crate) single_instance_mode: bool,
    pub(crate) ipc_listener: Option<IpcListenerHandle>,
    pub(crate) initial_options: Option<CliOptions>,
    pub(crate) pty_reactor: Option<crate::pty::PtyReactor>,
    pub(crate) config: Config,
    pub(crate) config_diagnostics: Vec<crate::config::loader::ConfigDiagnostic>,
    pub(crate) config_path: Option<std::path::PathBuf>,
    pub(crate) config_watcher: Option<crate::config::watcher::ConfigWatcher>,
    pub(crate) pending_pty_queues: HashMap<(WindowId, u64, PaneId), PanePtyQueue>,
    pub(crate) pending_pty_bytes: usize,
    pub(crate) active_split_rr_cursor: usize,
    pub(crate) bg_rr_cursor: usize,
    pub(crate) last_notified_active_pane: Option<crate::pty::reactor::PaneKey>,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(mut reactor) = self.pty_reactor.take() {
            reactor.shutdown();
        }
        if let Some(mut ipc) = self.ipc_listener.take() {
            ipc.shutdown();
        }
        self.event_receiver.close();
        for queue in self.pending_pty_queues.values_mut() {
            Self::recycle_pane_pty_queue(queue);
        }
        self.pending_pty_bytes = 0;
        self.wake_fd = None;
    }
}

impl App {
    pub fn new_with_config(
        options: CliOptions,
        config: Config,
        diagnostics: Vec<crate::config::loader::ConfigDiagnostic>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::new_with_config_and_path(options, config, diagnostics, None)
    }

    pub fn new_with_config_and_path(
        options: CliOptions,
        config: Config,
        diagnostics: Vec<crate::config::loader::ConfigDiagnostic>,
        config_path: Option<std::path::PathBuf>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let queue = BoundedEventQueue::new();
        let wake_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if wake_raw < 0 {
            return Err("Failed to create eventfd for main loop wakeup".into());
        }
        let wake_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(wake_raw) });

        let proxy = EventLoopProxy::new_bounded(queue.clone(), Some(wake_fd.clone()));
        let pty_reactor = crate::pty::PtyReactor::new_with_flow_control(proxy.clone())?;
        let daemon_mode = options.daemon;
        let single_instance_mode = options.single_instance;

        Ok(Self {
            event_loop_proxy: proxy,
            event_receiver: queue,
            wake_fd: Some(wake_fd),
            modifiers: ModifiersState::empty(),
            windows: HashMap::new(),
            next_window_id: 1,
            daemon_mode,
            single_instance_mode,
            ipc_listener: None,
            initial_options: Some(options),
            pty_reactor: Some(pty_reactor),
            config,
            config_diagnostics: diagnostics,
            config_path,
            config_watcher: None,
            pending_pty_queues: HashMap::new(),
            pending_pty_bytes: 0,
            active_split_rr_cursor: 0,
            bg_rr_cursor: 0,
            last_notified_active_pane: None,
        })
    }

    pub fn new(options: CliOptions) -> Result<Self, Box<dyn std::error::Error>> {
        let (config, diagnostics, config_path) = crate::config::loader::load_with_diagnostics();
        Self::new_with_config_and_path(options, config, diagnostics, config_path)
    }

    /// Creates a headless `App` instance for integration tests and benchmarks without spawning a PTY reactor.
    pub fn create_test_app() -> (Self, EventLoopProxy) {
        let queue = BoundedEventQueue::new();
        let proxy = EventLoopProxy::new_bounded(queue.clone(), None);
        let app = Self {
            event_loop_proxy: proxy.clone(),
            event_receiver: queue,
            wake_fd: None,
            modifiers: ModifiersState::empty(),
            windows: HashMap::new(),
            next_window_id: 2,
            daemon_mode: false,
            single_instance_mode: false,
            ipc_listener: None,
            initial_options: None,
            pty_reactor: None,
            config: Config::default(),
            config_diagnostics: Vec::new(),
            config_path: None,
            config_watcher: None,
            pending_pty_queues: HashMap::new(),
            pending_pty_bytes: 0,
            active_split_rr_cursor: 0,
            bg_rr_cursor: 0,
            last_notified_active_pane: None,
        };
        (app, proxy)
    }

    /// Inserts a `WindowState` into this `App` instance (for tests and benchmarks).
    pub fn insert_test_window(&mut self, ws: WindowState) {
        self.windows.insert(ws.window_id, ws);
    }

    /// Mutable access to a tracked `WindowState` by ID.
    pub fn window_mut(&mut self, window_id: WindowId) -> Option<&mut WindowState> {
        self.windows.get_mut(&window_id)
    }

    /// Immutable access to a tracked `WindowState` by ID.
    pub fn window(&self, window_id: WindowId) -> Option<&WindowState> {
        self.windows.get(&window_id)
    }

    pub fn create_window(
        &mut self,
        working_directory: Option<String>,
        command: Option<Vec<String>>,
        custom_title: Option<String>,
        hold: Option<bool>,
    ) -> Result<WindowId, Box<dyn std::error::Error>> {
        let config = self.config.clone();

        let initial_title = match &custom_title {
            Some(t) => t.clone(),
            None => match &config.app_title {
                Some(tpl) => tpl.replace("{program}", "velox"),
                None => "velox".to_string(),
            },
        };

        let opacity = config.opacity();
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        let default_bg = config
            .default_bg()
            .and_then(crate::config::config::parse_hex_color)
            .unwrap_or(crate::screen::cell::Color {
                r: 39,
                g: 40,
                b: 34,
            });
        let bg_pixel =
            crate::renderer::color::PackedColor::from_premultiplied(default_bg, alpha).to_u32();

        // Parallelize display window creation (X11/Wayland roundtrips) with font/theme resolution.
        let (window_res, assets_res) = std::thread::scope(|s| {
            let assets_handle =
                s.spawn(|| crate::renderer::backend::resolve_startup_assets(&config));
            let window_res = PlatformWindow::new(&initial_title, 800, 600, Some(bg_pixel));
            let assets_res = match assets_handle.join() {
                Ok(r) => r,
                Err(_) => crate::renderer::backend::resolve_startup_assets(&config),
            };
            (window_res, assets_res)
        });

        let mut window = window_res?;
        let assets = assets_res?;
        crate::diagnostics::StartupProfiler::mark("window_and_fonts_ready");
        // Primary font is resolved; index system fallback fonts asynchronously so
        // first CJK/emoji/symbol PTY output does not stall rendering on cold load.
        crate::font::fallback::warm_system_font_db_in_background();

        if config.repeat_delay().is_some() || config.repeat_rate().is_some() {
            window.set_key_repeat(config.repeat_delay(), config.repeat_rate());
        }

        let size = window.inner_size();
        let win_width = size.width.max(1);
        let win_height = size.height.max(1);

        let scroll_multiplier = config.scroll_multiplier().unwrap_or(1.0);
        let smooth_scroll_enabled = config.smooth_scroll();
        let cursor_blink_enabled = config.cursor_blink().unwrap_or(true);
        let hide_mouse_on_typing = config.hide_mouse_on_typing().unwrap_or(true);
        let fps_limit = config
            .fps_limit()
            .or_else(|| window.detect_refresh_rate())
            .or(Some(120));

        let font_size = assets.font_size;
        let padding_x = config.pane_padding_x().unwrap_or(8.0);
        let padding_y = config.pane_padding_y().unwrap_or(4.0);

        let base_cell_width = assets.metrics.cell_width;
        let base_cell_height = assets.metrics.cell_height;

        let init_scale = window.scale_factor();
        let csd_metrics = if window.uses_csd() {
            let m = crate::window::csd::CsdMetrics::resolve(config.decorations_config().as_ref())
                .scaled(init_scale);
            window.set_csd_height(m.height);
            window.set_csd_corner_radius(m.corner_radius);
            m
        } else {
            crate::window::csd::CsdMetrics::default()
        };
        let csd_h = window.csd_title_bar_height() as f32;
        let tab_bar = TabBar::from_config(&config);
        let tab_bar_h = if tab_bar.is_visible(1) {
            tab_bar.height(base_cell_height)
        } else {
            0.0
        };

        let banner = if let Some(diag) = self.config_diagnostics.first() {
            Some(AlertBanner {
                severity: diag.severity,
                message: format!("{diag}"),
                dismiss_hovered: false,
            })
        } else {
            None
        };
        let banner_h = if banner.is_some() { 26.0 } else { 0.0 };

        let avail_w = (win_width as f32 - padding_x * 2.0).max(10.0);
        let avail_h =
            (win_height as f32 - csd_h - tab_bar_h - banner_h - padding_y * 2.0).max(10.0);
        let cols = ((avail_w as u32) / base_cell_width.max(1)).max(1);
        let rows = ((avail_h as u32) / base_cell_height.max(1)).max(1);

        let shell_path = config
            .shell
            .clone()
            .or_else(|| std::env::var("SHELL").ok())
            .unwrap_or_else(|| "/bin/sh".to_string());

        let working_directory = working_directory.or_else(|| config.working_directory());

        // Spawn child shell PTY before allocating Framebuffer/GlyphCache/Terminal so the shell
        // initializes concurrently with renderer setup and first-frame draw.
        let pty_spawn = spawn_terminal_pty_with_size(
            &shell_path,
            command.as_deref(),
            working_directory.as_deref(),
            Some(PtySize::with_cell_size(
                cols as u16,
                rows as u16,
                base_cell_width,
                base_cell_height,
            )),
        );

        let pty_master = Arc::new(
            pty_spawn
                .map_err(|e| format!("Failed to spawn shell process after fallbacks: {}", e))?,
        );

        let window_id = self.next_window_id;
        self.next_window_id += 1;
        let tab_id = 0u64;
        let pane_id = 0u64;
        if let Some(ref reactor) = self.pty_reactor {
            reactor.register(window_id, tab_id, pane_id, pty_master.clone())?;
        }
        crate::diagnostics::StartupProfiler::mark("pty_spawned");

        let (mut renderer, theme) = crate::renderer::backend::create_renderer_from_assets(
            assets,
            win_width,
            win_height,
            &config,
        );
        let mut terminal =
            Terminal::with_config_and_theme(cols as usize, rows as usize, &config, theme);
        terminal.set_cell_dimensions(base_cell_width, base_cell_height);

        let tab = Tab::new(
            tab_id,
            pty_master,
            terminal,
            custom_title,
            initial_title.clone(),
            hold.unwrap_or(false),
            font_size,
        );

        let separator_size = config.pane_separator_size();
        let min_cols = config.pane_minimum_columns();
        let min_rows = config.pane_minimum_rows();
        let separator_color = config.pane_separator_color().map(String::from);
        let active_separator_color = config.pane_active_separator_color().map(String::from);

        // Skip expensive desktop CSD/GTK detection on X11 or server-side-decorated windows.
        let (csd_palette, csd_button_layout) = if csd_h > 0.0 {
            if (init_scale - 1.0).abs() >= 1e-3 {
                renderer.set_dpi_scale(init_scale);
            }
            renderer.sync_csd_assets(init_scale);
            let pal = crate::window::csd::CsdPalette::resolve(
                config.decorations_config().as_ref(),
                &renderer.palette,
            );
            window.set_csd_shadow_spec(pal.shadow);
            (pal, crate::window::csd::CsdButtonLayout::detect_system())
        } else {
            (
                crate::window::csd::CsdPalette::default(),
                crate::window::csd::CsdButtonLayout::default(),
            )
        };

        let mut window_state = WindowState {
            window_id,
            config: config.clone(),
            banner,
            renderer,
            window,
            mouse_x: 0.0,
            mouse_y: 0.0,
            scroll_multiplier,
            scroll_accumulator: 0.0,
            smooth_scroll_enabled,
            fps_limit,
            last_frame_instant: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(1))
                .unwrap_or_else(std::time::Instant::now),
            last_input_instant: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(10))
                .unwrap_or_else(std::time::Instant::now),
            last_key_instant: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(10))
                .unwrap_or_else(std::time::Instant::now),
            last_resize_instant: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(10))
                .unwrap_or_else(std::time::Instant::now),
            current_title: initial_title,
            default_font_size: font_size,
            current_font_size: font_size,
            base_cell_width,
            base_cell_height,
            padding_x,
            padding_y,
            is_mouse_down: false,
            mouse_down_pane_id: None,
            last_mouse_button: 0,
            selection_autoscroll_last_tick: None,
            selection_autoscroll_accum: 0.0,
            last_click_instant: None,
            last_click_target: None,
            last_click_px: (0.0, 0.0),
            click_count: 0,
            last_mouse_cell: (0, 0),
            last_mouse_pane_id: None,
            is_focused: true,
            current_cursor_icon: CursorIcon::Default,
            needs_redraw: false,
            content_dirty: false,
            pending_key_echo_draw: false,
            cursor_blink_enabled,
            cursor_blink_on: true,
            last_cursor_blink: std::time::Instant::now(),
            hide_mouse_on_typing,
            mouse_hidden: false,
            opacity,
            window_dim: config.window_dim(),
            shell_path,
            tabs: vec![tab],
            active_tab_index: 0,
            next_tab_id: 1,
            next_pane_id: 1,
            next_split_id: 1,
            tab_bar,
            event_loop_proxy: self.event_loop_proxy.clone(),
            pty_reactor: self
                .pty_reactor
                .as_ref()
                .map(|r| r.handle())
                .unwrap_or_else(crate::pty::PtyReactorHandle::dummy),
            tab_bar_dirty: true,
            tab_bar_render_cache: None,
            dragging_separator: None,
            dragging_tab: None,
            hovered_separator: None,
            separator_size,
            min_cols,
            min_rows,
            separator_color,
            active_separator_color,
            last_separator_drag_sync: None,
            csd_button_layout,
            csd_palette,
            csd_metrics,
            hovered_csd_button: None,
            pressed_csd_button: None,
            double_click_timeout_ms: crate::window::desktop::detect_double_click_timeout_ms()
                as u128,
            last_csd_theme_poll: std::time::Instant::now(),
            resize_state: ResizeState {
                last_applied_width: win_width,
                last_applied_height: win_height,
                last_cols: cols as usize,
                last_rows: rows as usize,
                ..Default::default()
            },
            search: crate::screen::search::SearchState::new(),
            confirm_exit_dialog: None,
            should_close: false,
            visual_bell_until: None,
            last_bell_sound_at: None,
            last_bell_notify_at: None,
            last_osc_notify_at: None,
        };

        window_state.window.set_opacity(window_state.opacity);
        window_state.draw();
        crate::diagnostics::StartupProfiler::mark("first_draw");
        window_state.window.set_visible(true);
        crate::diagnostics::StartupProfiler::mark("window_visible");
        window_state.window.finish_deferred_init();

        self.windows.insert(window_id, window_state);
        Ok(window_id)
    }

    pub fn init(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        log::info!("Velox starting (pure Rust zero-C-libraries windowing)");

        let config = &self.config;

        if config.single_instance.unwrap_or(true) {
            self.single_instance_mode = true;
        }

        if (self.single_instance_mode || self.daemon_mode) && self.ipc_listener.is_none() {
            match start_ipc_server(self.event_loop_proxy.clone()) {
                Ok(handle) => {
                    self.ipc_listener = Some(handle);
                }
                Err(e) => {
                    log::warn!("Failed to start IPC server: {}", e);
                }
            }
        }

        if let Some(opts) = self.initial_options.take()
            && !opts.daemon
        {
            let working_dir = opts
                .working_directory
                .or_else(|| config.working_directory());
            self.create_window(working_dir, opts.command, opts.title, Some(opts.hold))?;
        }

        Ok(())
    }

    /// Drain pending custom events with per-pane staging, active-tab priority, and bounded budgets.
    pub fn drain_custom_events(&mut self) -> bool {
        self.drain_custom_events_with_first(None)
    }

    pub fn drain_custom_events_with_first(&mut self, first_event: Option<CustomEvent>) -> bool {
        const MAX_DRAIN_PASSES: usize = 1024;
        let mut had_pty_data = false;
        let mut passes = 0usize;
        let mut pending_first = first_event;
        while passes < MAX_DRAIN_PASSES {
            let staged_more = self.stage_custom_events(pending_first.take());
            let did_pty = self.process_pending_pty_queues(false);
            let did_ipc = self.process_pending_ipc_events(MAX_IPC_EVENTS_PER_TICK);
            had_pty_data |= did_pty;
            passes += 1;
            if !staged_more
                && !did_ipc
                && !self.has_pending_pty_data()
                && !self.has_pending_ipc_events()
                && !self.has_queued_custom_events()
            {
                break;
            }
        }
        had_pty_data
    }

    #[inline]
    pub(crate) fn has_pending_pty_data(&self) -> bool {
        self.pending_pty_bytes > 0
            || self
                .pending_pty_queues
                .values()
                .any(|q| !q.chunks.is_empty() || q.pending_exit)
    }

    #[inline]
    pub(crate) fn has_pending_ipc_events(&self) -> bool {
        self.event_receiver.has_pending_ipc()
    }

    #[inline]
    pub(crate) fn has_queued_custom_events(&self) -> bool {
        self.event_receiver.has_pending()
    }

    fn notify_reactor_if_channel_recovered(&self) {
        if self.event_receiver.take_backpressured_released()
            && let Some(ref reactor) = self.pty_reactor
        {
            reactor.handle().notify_channel_space();
        }
    }

    fn primary_active_pane_key(&self) -> Option<(WindowId, u64, PaneId)> {
        self.windows
            .values()
            .find(|ws| ws.is_focused && !ws.tabs.is_empty())
            .or_else(|| self.windows.values().find(|ws| !ws.tabs.is_empty()))
            .and_then(|ws| {
                let tab = ws.tabs.get(ws.active_tab_index)?;
                Some((ws.window_id, tab.id, tab.active_pane_id))
            })
    }

    fn sync_active_pane_to_reactor(&mut self) {
        let Some(ref reactor) = self.pty_reactor else {
            return;
        };
        let active_key = self
            .primary_active_pane_key()
            .map(|(window_id, tab_id, pane_id)| crate::pty::reactor::PaneKey {
                window_id,
                tab_id,
                pane_id,
            });
        if active_key != self.last_notified_active_pane {
            self.last_notified_active_pane = active_key;
            reactor.handle().set_active_pane(active_key);
        }
    }

    fn recycle_pane_pty_queue(queue: &mut PanePtyQueue) -> usize {
        let removed = queue.total_bytes;
        while let Some(buf) = queue.chunks.pop_front() {
            crate::pty::recycle_pty_buffer(buf);
        }
        queue.total_bytes = 0;
        removed
    }

    fn purge_window_pty_queues(&mut self, window_id: WindowId) {
        let mut removed_bytes = 0usize;
        self.pending_pty_queues.retain(|&(wid, _, _), queue| {
            if wid == window_id {
                removed_bytes = removed_bytes.saturating_add(Self::recycle_pane_pty_queue(queue));
                false
            } else {
                true
            }
        });
        self.pending_pty_bytes = self.pending_pty_bytes.saturating_sub(removed_bytes);
    }

    /// Stage a bounded batch of PTY events from the queue into per-pane staging buffers.
    /// IPC requests remain in the bounded IPC lane and are processed separately so request
    /// bursts never stall input polling or rendering. Returns `true` if a batch limit was
    /// hit and more events may still be waiting.
    pub(crate) fn stage_custom_events(&mut self, mut first_event: Option<CustomEvent>) -> bool {
        let deadline = std::time::Instant::now() + STAGE_TIME_BUDGET;
        let mut staged_events = 0usize;
        let mut staged_bytes = 0usize;
        let mut exit_events = 0usize;
        let mut hit_limit = false;

        loop {
            if staged_events >= MAX_STAGE_EVENTS_PER_TICK
                || staged_bytes >= MAX_STAGE_BYTES_PER_TICK
                || std::time::Instant::now() >= deadline
            {
                hit_limit = self.event_receiver.has_pending_stage_events();
                break;
            }

            let allow_pty_data = self.pending_pty_bytes < MAX_STAGED_PTY_BYTES;
            let active_key = self.primary_active_pane_key();
            let event = match first_event.take() {
                Some(ev) => ev,
                None => match self
                    .event_receiver
                    .pop_stage_event(allow_pty_data, active_key)
                {
                    Some(ev) => ev,
                    None => {
                        if !allow_pty_data && self.event_receiver.has_pending_stage_events() {
                            hit_limit = true;
                        }
                        break;
                    }
                },
            };

            match event {
                CustomEvent::PtyData {
                    window_id,
                    tab_id,
                    pane_id,
                    data,
                } => {
                    crate::diagnostics::StartupProfiler::mark_first_pty_output_once();
                    if data.is_empty() {
                        crate::pty::recycle_pty_buffer(data);
                        continue;
                    }
                    let data_len = data.len();
                    let key = (window_id, tab_id, pane_id);
                    let queue = self.pending_pty_queues.entry(key).or_default();
                    queue.total_bytes = queue.total_bytes.saturating_add(data_len);
                    queue.chunks.push_back(data);
                    self.pending_pty_bytes = self.pending_pty_bytes.saturating_add(data_len);
                    staged_events += 1;
                    staged_bytes = staged_bytes.saturating_add(data_len);
                }
                CustomEvent::PtyExit {
                    window_id,
                    tab_id,
                    pane_id,
                } => {
                    let key = (window_id, tab_id, pane_id);
                    if let Some(queue) = self.pending_pty_queues.get_mut(&key)
                        && !queue.chunks.is_empty()
                    {
                        queue.pending_exit = true;
                        staged_events += 1;
                        continue;
                    }
                    self.pending_pty_queues.remove(&key);
                    self.handle_custom_event(CustomEvent::PtyExit {
                        window_id,
                        tab_id,
                        pane_id,
                    });
                    staged_events += 1;
                    exit_events += 1;
                    if exit_events >= MAX_EXIT_EVENTS_PER_TICK {
                        hit_limit = self.event_receiver.has_pending_stage_events();
                        break;
                    }
                }
                other => {
                    // Defer any IPC event passed directly via `first_event` into the bounded lane.
                    if let Err(TrySendEventError::Full(_)) = self.event_receiver.push(other) {
                        log::warn!("Dropping IPC event because IPC queue is full");
                    }
                }
            }
        }

        self.notify_reactor_if_channel_recovered();
        hit_limit
    }

    /// Execute at most `max_events` pending IPC window/tab creation requests.
    pub(crate) fn process_pending_ipc_events(&mut self, max_events: usize) -> bool {
        let mut processed = false;
        for _ in 0..max_events {
            let Some(event) = self.event_receiver.pop_ipc_event() else {
                break;
            };
            self.handle_custom_event(event);
            processed = true;
        }
        processed
    }

    fn feed_pane_queue_budgeted(
        &mut self,
        key: (WindowId, u64, PaneId),
        max_bytes: usize,
        deadline: std::time::Instant,
    ) -> (usize, bool) {
        let (window_id, tab_id, pane_id) = key;
        let Some(mut queue) = self.pending_pty_queues.remove(&key) else {
            return (0, false);
        };

        let mut bytes_fed = 0usize;
        let mut exit_ready = false;

        let pane_exists = if let Some(ws) = self.windows.get_mut(&window_id)
            && let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id)
            && let Some(pane) = tab.tree.find_pane_mut(pane_id)
        {
            while let Some(mut data) = queue.chunks.pop_front() {
                let len = pane.terminal.feed_until(&data, Some(deadline));
                queue.total_bytes = queue.total_bytes.saturating_sub(len);
                self.pending_pty_bytes = self.pending_pty_bytes.saturating_sub(len);
                if len < data.len() {
                    data.drain(..len);
                    queue.chunks.push_front(data);
                } else {
                    crate::pty::recycle_pty_buffer(data);
                }
                bytes_fed = bytes_fed.saturating_add(len);
                queue.unacked_bytes = queue.unacked_bytes.saturating_add(len);

                if queue.unacked_bytes >= PTY_ACK_THRESHOLD_BYTES {
                    ws.pty_reactor
                        .ack_read(window_id, tab_id, pane_id, queue.unacked_bytes);
                    queue.unacked_bytes = 0;
                }

                if bytes_fed >= max_bytes || std::time::Instant::now() >= deadline {
                    break;
                }
            }
            let bell_triggered = pane.terminal.take_bell_pending();
            let pending_notifications = pane.terminal.take_pending_notifications();
            let bell_tab_title = bell_triggered.then(|| tab.current_title.clone());

            // Always flush remaining unacked bytes at the end of the pane's turn so
            // already-fed data never pins global inflight budget across ticks.
            if queue.unacked_bytes > 0 {
                ws.pty_reactor
                    .ack_read(window_id, tab_id, pane_id, queue.unacked_bytes);
                queue.unacked_bytes = 0;
            }

            Self::dispatch_terminal_side_effects(
                ws,
                bell_tab_title.as_deref(),
                pending_notifications,
            );

            if bytes_fed > 0 {
                self.flush_pane_output_and_redraw(window_id, tab_id, pane_id);
            }

            if queue.chunks.is_empty() && queue.pending_exit {
                exit_ready = true;
            }
            true
        } else {
            false
        };

        if !pane_exists {
            let removed = Self::recycle_pane_pty_queue(&mut queue);
            self.pending_pty_bytes = self.pending_pty_bytes.saturating_sub(removed);
            return (0, false);
        }

        if exit_ready {
            self.handle_custom_event(CustomEvent::PtyExit {
                window_id,
                tab_id,
                pane_id,
            });
        } else if !queue.chunks.is_empty() || queue.pending_exit || queue.unacked_bytes > 0 {
            self.pending_pty_queues.insert(key, queue);
        }

        (bytes_fed, bytes_fed > 0)
    }

    /// Process staged PTY output with active-tab priority, round-robin fairness across
    /// active splits and background panes, and bounded per-tick budgets.
    pub(crate) fn process_pending_pty_queues(&mut self, had_keyboard_input: bool) -> bool {
        if self.pending_pty_queues.is_empty() {
            return false;
        }

        let start = std::time::Instant::now();
        let active_deadline = start + ACTIVE_PTY_BUDGET;
        let total_deadline = start
            + if had_keyboard_input {
                BG_PTY_TYPING_BUDGET
            } else {
                TOTAL_PTY_BUDGET
            };

        let mut active_primary_keys: smallvec::SmallVec<[(WindowId, u64, PaneId); 4]> =
            smallvec::SmallVec::new();
        let mut active_split_keys: smallvec::SmallVec<[(WindowId, u64, PaneId); 8]> =
            smallvec::SmallVec::new();
        let mut bg_keys: smallvec::SmallVec<[(WindowId, u64, PaneId); 16]> =
            smallvec::SmallVec::new();

        for &key in self.pending_pty_queues.keys() {
            let (wid, tid, pid) = key;
            if let Some(ws) = self.windows.get(&wid)
                && let Some(active_tab) = ws.tabs.get(ws.active_tab_index)
                && active_tab.id == tid
            {
                if active_tab.active_pane_id == pid {
                    active_primary_keys.push(key);
                } else {
                    active_split_keys.push(key);
                }
            } else {
                bg_keys.push(key);
            }
        }

        active_primary_keys.sort_unstable();
        active_split_keys.sort_unstable();
        bg_keys.sort_unstable();

        let mut had_pty_data = false;
        let mut active_bytes_fed = 0usize;

        for key in active_primary_keys {
            let remaining_bytes = ACTIVE_PTY_BUDGET_BYTES.saturating_sub(active_bytes_fed);
            if remaining_bytes == 0 {
                break;
            }
            let (fed, did_work) = self.feed_pane_queue_budgeted(key, remaining_bytes, active_deadline);
            active_bytes_fed = active_bytes_fed.saturating_add(fed);
            had_pty_data |= did_work;
            if std::time::Instant::now() >= active_deadline {
                break;
            }
        }

        if !active_split_keys.is_empty() {
            let len = active_split_keys.len();
            let start_idx = self.active_split_rr_cursor % len;
            for offset in 0..len {
                let remaining_bytes = ACTIVE_PTY_BUDGET_BYTES.saturating_sub(active_bytes_fed);
                if remaining_bytes == 0 || std::time::Instant::now() >= active_deadline {
                    break;
                }
                let idx = (start_idx + offset) % len;
                let key = active_split_keys[idx];
                let (fed, did_work) =
                    self.feed_pane_queue_budgeted(key, remaining_bytes, active_deadline);
                active_bytes_fed = active_bytes_fed.saturating_add(fed);
                had_pty_data |= did_work;
                self.active_split_rr_cursor = (idx + 1) % len;
            }
        }

        if !bg_keys.is_empty() && std::time::Instant::now() < total_deadline {
            let bg_budget = if had_keyboard_input {
                BG_PTY_TYPING_BUDGET_BYTES
            } else {
                BG_PTY_BUDGET_BYTES
            };
            let mut bg_bytes_fed = 0usize;
            let len = bg_keys.len();
            let start_idx = self.bg_rr_cursor % len;
            for offset in 0..len {
                if bg_bytes_fed >= bg_budget || std::time::Instant::now() >= total_deadline {
                    break;
                }
                let idx = (start_idx + offset) % len;
                let key = bg_keys[idx];
                let remaining = bg_budget.saturating_sub(bg_bytes_fed);
                let (fed, did_work) = self.feed_pane_queue_budgeted(key, remaining, total_deadline);
                bg_bytes_fed = bg_bytes_fed.saturating_add(fed);
                had_pty_data |= did_work;
                self.bg_rr_cursor = (idx + 1) % len;
            }
        }

        had_pty_data
    }

    fn dispatch_terminal_side_effects(
        ws: &mut WindowState,
        bell_tab_title: Option<&str>,
        pending_notifications: Vec<(String, String)>,
    ) {
        let has_osc_notifications = !pending_notifications.is_empty();
        if has_osc_notifications {
            ws.dispatch_pending_notifications(pending_notifications);
        }
        if let Some(tab_title) = bell_tab_title {
            ws.trigger_bell_alert_with_options(tab_title, has_osc_notifications);
        }
    }

    /// Takes over images decoded or scaled in the background.
    fn process_finished_images(&mut self) {
        if !crate::graphics::worker::take_ready() {
            return;
        }
        let mut changed = Vec::new();
        for (&window_id, ws) in &mut self.windows {
            if ws.renderer.poll_scaled_images() {
                ws.needs_redraw = true;
            }
            for tab in &mut ws.tabs {
                for pane in tab.tree.panes_mut() {
                    if pane.terminal.poll_graphics() {
                        changed.push((window_id, tab.id, pane.id));
                    }
                }
            }
        }
        for (window_id, tab_id, pane_id) in changed {
            self.flush_pane_output_and_redraw(window_id, tab_id, pane_id);
        }
    }

    /// Keeps the images of all tabs and windows together within the configured limit.
    fn enforce_image_memory_limit(&mut self) {
        let limit = self.config.graphics.total_limit_bytes();
        if crate::graphics::live_image_bytes() <= limit {
            return;
        }
        let mut terminals = Vec::new();
        for ws in self.windows.values_mut() {
            let active = ws.active_tab_index;
            for (index, tab) in ws.tabs.iter_mut().enumerate() {
                for pane in tab.tree.panes_mut() {
                    terminals.push((&mut pane.terminal, index == active));
                }
            }
        }
        if crate::terminal::enforce_total_limit(&mut terminals, limit) {
            for ws in self.windows.values_mut() {
                ws.needs_redraw = true;
            }
        }
    }

    fn flush_pane_output_and_redraw(&mut self, window_id: WindowId, tab_id: u64, pane_id: PaneId) {
        if let Some(ws) = self.windows.get_mut(&window_id)
            && let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id)
            && let Some(pane) = tab.tree.find_pane_mut(pane_id)
        {
            let now = std::time::Instant::now();
            pane.last_activity = now;
            tab.last_activity = now;
            let _ = pane.flush_outgoing();
            if !pane.terminal.outgoing.is_empty() {
                let unwritten = std::mem::take(&mut pane.terminal.outgoing);
                let _ = ws.pty_reactor.write(window_id, tab_id, pane_id, unwritten);
            }
            if ws.tabs.get(ws.active_tab_index).map(|t| t.id) == Some(tab_id) {
                if ws.active_pane().id == pane_id {
                    ws.search.invalidate_matches();
                }
                ws.needs_redraw = true;
                ws.content_dirty = true;
            }
        }
    }

    pub fn handle_custom_event(&mut self, event: CustomEvent) {
        match event {
            CustomEvent::PtyData {
                window_id,
                tab_id,
                pane_id,
                data,
            } => {
                crate::diagnostics::StartupProfiler::mark_first_pty_output_once();
                if let Some(ws) = self.windows.get_mut(&window_id)
                    && let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id)
                    && let Some(pane) = tab.tree.find_pane_mut(pane_id)
                {
                    pane.last_activity = std::time::Instant::now();
                    tab.last_activity = pane.last_activity;
                    pane.terminal.feed(&data);
                    let bell_triggered = pane.terminal.take_bell_pending();
                    let pending_notifications = pane.terminal.take_pending_notifications();
                    let bell_tab_title = bell_triggered.then(|| tab.current_title.clone());
                    if pane.terminal.active_grid().scroll_offset == 0
                        && pane.terminal.active_grid().damage.scrolled_lines > 0
                    {
                        pane.smooth_scroll.reset();
                    }
                    let _ = pane.flush_outgoing();
                    if !pane.terminal.outgoing.is_empty() {
                        let unwritten = std::mem::take(&mut pane.terminal.outgoing);
                        let _ = ws.pty_reactor.write(window_id, tab_id, pane_id, unwritten);
                    }
                    Self::dispatch_terminal_side_effects(
                        ws,
                        bell_tab_title.as_deref(),
                        pending_notifications,
                    );
                    if ws.tabs.get(ws.active_tab_index).map(|t| t.id) == Some(tab_id) {
                        if ws.active_pane().id == pane_id {
                            ws.search.invalidate_matches();
                        }
                        ws.needs_redraw = true;
                        ws.content_dirty = true;
                    }
                }
                crate::pty::recycle_pty_buffer(data);
            }
            CustomEvent::PtyExit {
                window_id,
                tab_id,
                pane_id,
            } => {
                let mut should_remove_window = false;
                if let Some(ws) = self.windows.get_mut(&window_id)
                    && let Some(tab_idx) = ws.tabs.iter().position(|t| t.id == tab_id)
                {
                    let tab = &mut ws.tabs[tab_idx];
                    if let Some(pane) = tab.tree.find_pane_mut(pane_id) {
                        pane.has_exited = true;
                        if pane.hold {
                            let title = "[Process exited]";
                            pane.current_title = title.to_string();
                            if tab.active_pane_id == pane_id {
                                tab.current_title = title.to_string();
                                if ws.active_tab_index == tab_idx {
                                    ws.window.set_title(title);
                                }
                            }
                            ws.tab_bar_dirty = true;
                            ws.needs_redraw = true;
                            ws.refresh_confirm_exit_dialog();
                            return;
                        }
                    }
                    let _ = ws.close_pane_in_tab(tab_id, pane_id);
                    let _ = crate::pty::master::reap_exited_children();
                    if !ws.tabs.is_empty() {
                        ws.refresh_confirm_exit_dialog();
                    }
                    should_remove_window = ws.should_close;
                }
                if should_remove_window {
                    self.purge_window_pty_queues(window_id);
                    if let Some(ws) = self.windows.remove(&window_id) {
                        for tab in &ws.tabs {
                            for pane in tab.tree.panes() {
                                let _ = ws.pty_reactor.unregister(window_id, tab.id, pane.id);
                            }
                        }
                    }
                    crate::memory::trim_allocator_memory();
                }
            }
            CustomEvent::IpcCreateWindow {
                working_directory,
                command,
                title,
                hold,
            } => {
                let _ = self.create_window(working_directory, command, title, hold);
            }
            CustomEvent::IpcCreateTab {
                working_directory,
                command,
                title,
                hold,
            } => {
                if let Some((_, ws)) = self.windows.iter_mut().next() {
                    ws.create_tab(working_directory, command, title, hold);
                } else {
                    let _ = self.create_window(working_directory, command, title, hold);
                }
            }
        }
    }

    /// Reloads the configuration file from disk with diagnostics, diffing against the active
    /// config and hot-applying changes across all open windows without interrupting child processes.
    pub fn reload_config(&mut self) {
        let (new_config, diagnostics, _) = crate::config::loader::load_with_diagnostics();

        if self.config == new_config && self.config_diagnostics == diagnostics {
            // The image file may have been replaced nevertheless.
            let background =
                crate::renderer::background::BackgroundSettings::from_config(&new_config);
            for ws in self.windows.values_mut() {
                if ws.renderer.set_background(background.clone()) {
                    ws.needs_redraw = true;
                }
            }
            return;
        }

        log::info!("Reloading configuration due to file change");

        // Dynamically enable or disable watcher if live_config_reload changed
        if new_config.live_config_reload() != self.config.live_config_reload() {
            if new_config.live_config_reload() {
                log::info!("Enabling dynamic live config watcher");
                self.config_watcher = crate::config::watcher::ConfigWatcher::new();
            } else {
                log::info!("Disabling dynamic live config watcher");
                self.config_watcher = None;
            }
        }

        self.config = new_config.clone();
        self.config_diagnostics = diagnostics;

        for ws in self.windows.values_mut() {
            ws.apply_config_reload(&new_config, &self.config_diagnostics);
        }
    }

    #[inline]
    pub(crate) fn compute_ppoll_timeout(
        min_next_wake: Option<std::time::Instant>,
        has_dirty_windows: bool,
    ) -> (libc::timespec, bool) {
        match min_next_wake {
            Some(wake_time) => {
                let cur = std::time::Instant::now();
                if wake_time > cur {
                    let diff = wake_time.duration_since(cur);
                    // If the deadline is within 250µs, don't sleep in the kernel - do an immediate poll
                    // to prevent kernel timer slack overshooting and causing micro-stutter.
                    if diff < std::time::Duration::from_micros(250) {
                        (
                            libc::timespec {
                                tv_sec: 0,
                                tv_nsec: 0,
                            },
                            true,
                        )
                    } else {
                        (
                            libc::timespec {
                                tv_sec: diff.as_secs() as libc::time_t,
                                tv_nsec: diff.subsec_nanos() as libc::c_long,
                            },
                            true,
                        )
                    }
                } else {
                    (
                        libc::timespec {
                            tv_sec: 0,
                            tv_nsec: 0,
                        },
                        true,
                    )
                }
            }
            None => {
                if has_dirty_windows {
                    (
                        libc::timespec {
                            tv_sec: 0,
                            tv_nsec: 0,
                        },
                        true,
                    )
                } else {
                    (
                        libc::timespec {
                            tv_sec: 0,
                            tv_nsec: 0,
                        },
                        false,
                    )
                }
            }
        }
    }

    pub fn run(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let image_proxy = self.event_loop_proxy.clone();
        crate::graphics::worker::enable(crate::graphics::worker::MIN_BACKGROUND_PIXELS, move || {
            image_proxy.wake();
        });
        self.init()?;

        // Initialize inotify config watcher after the first window is drawn and visible.
        if self.config_watcher.is_none() && self.config.live_config_reload() {
            self.config_watcher = crate::config::watcher::ConfigWatcher::from_resolved_path(
                self.config_path.as_deref(),
            );
        }

        // Optimize Linux process timer slack to 50 microseconds (50,000 ns) so that
        // kernel wakeups and sub-millisecond ppoll deadlines aren't coalesced into coarse
        // 1-2ms buckets.
        #[cfg(target_os = "linux")]
        unsafe {
            let _ = libc::prctl(libc::PR_SET_TIMERSLACK, 50_000usize, 0, 0, 0);
        }

        let mut last_idle_prune = std::time::Instant::now();
        let mut last_reap_sweep = std::time::Instant::now();
        let mut poll_fds: smallvec::SmallVec<[libc::pollfd; 8]> = smallvec::SmallVec::new();

        while !self.windows.is_empty() || self.daemon_mode {
            let mut closed_windows = Vec::new();
            let mut had_keyboard_input = false;

            for (&window_id, ws) in &mut self.windows {
                let mut pending_resize: Option<(u32, u32)> = None;
                while let Some(event) = ws.window.poll_event() {
                    match event {
                        PlatformEvent::CloseRequested => {
                            if ws.request_window_close() {
                                closed_windows.push(window_id);
                                break;
                            }
                        }
                        PlatformEvent::ModifiersChanged(mods) => {
                            let old_mods = self.modifiers;
                            self.modifiers = mods;
                            if old_mods.control_key() != mods.control_key()
                                || old_mods.shift_key() != mods.shift_key()
                            {
                                ws.last_mouse_cell = (usize::MAX, usize::MAX);
                                ws.handle_cursor_moved((ws.mouse_x, ws.mouse_y), self.modifiers);
                            }
                        }
                        PlatformEvent::Focused(focused) => {
                            ws.is_focused = focused;
                            if !focused {
                                ws.unhide_mouse();
                                self.modifiers = ModifiersState::empty();
                                ws.is_mouse_down = false;
                                ws.mouse_down_pane_id = None;
                                ws.selection_autoscroll_last_tick = None;
                                ws.selection_autoscroll_accum = 0.0;
                                ws.dragging_separator = None;
                                ws.dragging_tab = None;
                                ws.hovered_csd_button = None;
                                ws.pressed_csd_button = None;
                                ws.cursor_blink_on = true;
                                ws.release_memory();
                            } else {
                                ws.window.set_urgent(false);
                                ws.window.activate_clipboard();
                                crate::window::csd::CsdPalette::invalidate_system_cache();
                                ws.update_csd_theme_if_changed();
                                ws.mark_interaction();
                            }
                            if !ws.tabs.is_empty() {
                                let active_pane = ws.active_pane();
                                if active_pane.terminal.focus_tracking {
                                    let seq = if focused { b"\x1b[I" } else { b"\x1b[O" };
                                    ws.write_to_active_pane(seq.to_vec());
                                }
                            }
                            ws.content_dirty = true;
                            ws.tab_bar_dirty = true;
                            ws.needs_redraw = true;
                        }
                        PlatformEvent::ScaleFactorChanged { scale_factor } => {
                            let prev_scale = ws.renderer.dpi_scale;
                            ws.renderer.set_dpi_scale(scale_factor);
                            if ws.window.uses_csd() {
                                let scaled = crate::window::csd::CsdMetrics::resolve(
                                    ws.config.decorations_config().as_ref(),
                                )
                                .scaled(scale_factor);
                                let _ = ws.apply_csd_metrics(scaled);
                                // set_dpi_scale already synced CSD assets if dpi_scale changed and assets existed.
                                if (prev_scale - scale_factor).abs() < 1e-3
                                    || (ws.renderer.csd_title_font.is_none()
                                        && ws.renderer.csd_icons.is_none())
                                {
                                    ws.renderer.sync_csd_assets(scale_factor);
                                }
                            }
                            ws.sync_active_tab_layout();
                            ws.tab_bar_dirty = true;
                            ws.content_dirty = true;
                            ws.needs_redraw = true;
                        }
                        PlatformEvent::Resized { width, height } => {
                            crate::diagnostics::ResizeStats::record_pixel_resize();
                            if width > 0 && height > 0 {
                                ws.request_resize(width, height);
                                pending_resize = Some((width, height));
                            }
                        }
                        PlatformEvent::KeyPressed {
                            key,
                            text,
                            modifiers,
                        } => {
                            self.modifiers = modifiers;
                            if ws.handle_keyboard_input(&key, text.as_deref(), modifiers) {
                                had_keyboard_input = true;
                            }
                        }
                        PlatformEvent::KeyReleased { modifiers, .. } => {
                            self.modifiers = modifiers;
                        }
                        PlatformEvent::CursorMoved { x, y } => {
                            ws.handle_cursor_moved((x, y), self.modifiers);
                        }
                        PlatformEvent::PointerLeft => {
                            let cleared_hover = ws.hovered_csd_button.take().is_some();
                            let cleared_press = ws.pressed_csd_button.take().is_some();
                            if cleared_hover || cleared_press {
                                ws.needs_redraw = true;
                            }
                        }
                        PlatformEvent::MouseWheel { delta_y } => {
                            ws.handle_mouse_wheel(delta_y, self.modifiers);
                        }
                        PlatformEvent::TouchpadScroll { delta_px } => {
                            ws.handle_touchpad_scroll(delta_px, self.modifiers);
                        }
                        PlatformEvent::MouseInput { state, button } => {
                            ws.handle_mouse_input(state, button, self.modifiers);
                        }
                        PlatformEvent::FilesDropped { paths, x, y } => {
                            if ws.handle_files_dropped(&paths, x, y) {
                                had_keyboard_input = true;
                            }
                        }
                        PlatformEvent::TextDropped { text, x, y } => {
                            if ws.handle_text_dropped(&text, x, y) {
                                had_keyboard_input = true;
                            }
                        }
                        PlatformEvent::RedrawRequested => {
                            ws.renderer.damage.mark_all();
                            ws.needs_redraw = true;
                        }
                    }

                    if ws.should_close {
                        break;
                    }
                }

                if pending_resize.is_some() {
                    let now_resize = std::time::Instant::now();
                    let next_frame = ws.last_frame_instant + ws.frame_duration();
                    if now_resize >= next_frame {
                        ws.apply_pending_resize();
                    }
                }

                if ws.should_close && !closed_windows.contains(&window_id) {
                    closed_windows.push(window_id);
                }
            }

            for wid in closed_windows {
                self.purge_window_pty_queues(wid);
                if let Some(ws) = self.windows.remove(&wid) {
                    for tab in &ws.tabs {
                        for pane in tab.tree.panes() {
                            let _ = ws.pty_reactor.unregister(wid, tab.id, pane.id);
                        }
                    }
                }
                crate::memory::trim_allocator_memory();
            }

            if self.windows.is_empty() && !self.daemon_mode {
                break;
            }

            self.sync_active_pane_to_reactor();
            let staged_more = self.stage_custom_events(None);
            let _had_pty_data = self.process_pending_pty_queues(had_keyboard_input);
            self.process_finished_images();
            self.enforce_image_memory_limit();
            if !had_keyboard_input {
                self.process_pending_ipc_events(MAX_IPC_EVENTS_PER_TICK);
                self.sync_active_pane_to_reactor();
            }

            let now = std::time::Instant::now();
            let is_any_resizing = self.windows.values().any(|ws| {
                ws.resize_state.is_pending
                    || now.duration_since(ws.last_resize_instant)
                        < std::time::Duration::from_millis(150)
            });

            if had_keyboard_input && !is_any_resizing {
                // If keyboard input was just dispatched to PTY, give the shell up to 2.5ms to return its echo.
                // Typical shell latency is 50-300µs; as soon as the echo arrives, recv_pty_timeout returns
                // immediately and renders in the exact same frame with zero delay!
                let active_key = self.primary_active_pane_key();
                if let Some(event) = self
                    .event_receiver
                    .recv_pty_timeout(std::time::Duration::from_micros(2500), active_key)
                {
                    self.stage_custom_events(Some(event));
                    self.process_pending_pty_queues(true);
                }
            }

            if self.windows.is_empty() && !self.daemon_mode {
                break;
            }

            // Re-sample wall-clock after draining shell echo so all subsequent frame pacing,
            // typing checks, and poll deadline calculations are strictly accurate without timing skew.
            let now = std::time::Instant::now();

            let mut min_next_wake: Option<std::time::Instant> = None;

            for ws in self.windows.values_mut() {
                if ws.is_focused && ws.window.csd_title_bar_height() > 0 {
                    let elapsed = now.duration_since(ws.last_csd_theme_poll);
                    let next_wake = if elapsed >= CSD_THEME_POLL_INTERVAL {
                        ws.update_csd_theme_if_changed();
                        now + CSD_THEME_POLL_INTERVAL
                    } else {
                        ws.last_csd_theme_poll + CSD_THEME_POLL_INTERVAL
                    };
                    min_next_wake = Some(min_next_wake.map_or(next_wake, |t| t.min(next_wake)));
                }

                let mut should_prune = false;
                for tab in &mut ws.tabs {
                    if now.duration_since(tab.last_activity) >= std::time::Duration::from_secs(60)
                        && tab.last_activity >= tab.last_cleanup
                    {
                        tab.last_cleanup = now;
                        should_prune = true;
                    }
                }
                if should_prune {
                    ws.prune_idle_fallbacks(std::time::Duration::from_secs(60));
                }

                let cursor_blink_active = ws.is_cursor_blink_active();
                let is_typing_blink =
                    now.duration_since(ws.last_key_instant) < std::time::Duration::from_millis(500);

                if is_typing_blink {
                    // While actively typing, freeze cursor blink to solid ON so the cursor
                    // never blinks off or flickers during typing bursts.
                    if !ws.cursor_blink_on {
                        ws.cursor_blink_on = true;
                        ws.needs_redraw = true;
                    }
                    ws.last_cursor_blink = now;
                } else if cursor_blink_active
                    && now.duration_since(ws.last_cursor_blink)
                        >= std::time::Duration::from_millis(500)
                {
                    ws.cursor_blink_on = !ws.cursor_blink_on;
                    ws.last_cursor_blink = now;
                    ws.needs_redraw = true;
                }

                if cursor_blink_active && !is_typing_blink {
                    let next_blink = ws.last_cursor_blink + std::time::Duration::from_millis(500);
                    min_next_wake = Some(min_next_wake.map_or(next_blink, |t| t.min(next_blink)));
                }

                if let Some(repeat_wake) = ws.window.next_wake_time() {
                    min_next_wake = Some(min_next_wake.map_or(repeat_wake, |t| t.min(repeat_wake)));
                }

                if let Some(autoscroll_wake) = ws.tick_selection_autoscroll(now, self.modifiers) {
                    min_next_wake =
                        Some(min_next_wake.map_or(autoscroll_wake, |t| t.min(autoscroll_wake)));
                }

                if let Some(smooth_wake) = ws.tick_smooth_scroll(now) {
                    min_next_wake =
                        Some(min_next_wake.map_or(smooth_wake, |t| t.min(smooth_wake)));
                }

                if let Some(frame_wake) = ws.tick_animations(now) {
                    min_next_wake = Some(min_next_wake.map_or(frame_wake, |t| t.min(frame_wake)));
                }

                if let Some(until) = ws.visual_bell_until {
                    if now >= until {
                        ws.visual_bell_until = None;
                        ws.renderer.damage.mark_all();
                        ws.needs_redraw = true;
                    } else {
                        min_next_wake = Some(min_next_wake.map_or(until, |t| t.min(until)));
                    }
                }

                if ws.needs_redraw {
                    if let Some(active_tab) = ws.tabs.get_mut(ws.active_tab_index)
                        && active_tab
                            .active_pane_mut()
                            .terminal
                            .is_synchronized_output_active()
                    {
                        let sync_deadline = now + std::time::Duration::from_millis(8);
                        min_next_wake =
                            Some(min_next_wake.map_or(sync_deadline, |t| t.min(sync_deadline)));
                        continue;
                    }

                    let frame_duration = ws.frame_duration();

                    // Zero-latency rendering for the immediate key-echo frame only; continuous
                    // PTY output remains paced to display refresh rate so bulk streams cannot
                    // trigger uncapped full-screen redraws during typing bursts.
                    let immediate_echo = ws.pending_key_echo_draw;

                    let next_frame = ws.last_frame_instant + frame_duration;
                    let pacing_blocked = !immediate_echo && ws.window.is_frame_pacing_blocked();
                    let wayland_vsync_ready = matches!(
                        ws.window,
                        crate::window::PlatformWindow::Wayland(_)
                    ) && ws.config.fps_limit().is_none()
                        && !pacing_blocked;

                    if !pacing_blocked && (immediate_echo || wayland_vsync_ready || now >= next_frame)
                    {
                        ws.draw();
                        ws.needs_redraw = false;
                        ws.pending_key_echo_draw = false;
                        if immediate_echo
                            || wayland_vsync_ready
                            || now.duration_since(ws.last_frame_instant) > frame_duration * 2
                        {
                            ws.last_frame_instant = now;
                        } else {
                            ws.last_frame_instant += frame_duration;
                        }
                    } else {
                        let wake_target = if pacing_blocked {
                            now + frame_duration
                        } else {
                            next_frame
                        };
                        min_next_wake =
                            Some(min_next_wake.map_or(wake_target, |t| t.min(wake_target)));
                    }
                } else if !ws.resize_state.is_pending {
                    ws.window.ack_sync_if_idle();
                }
            }

            // Periodic idle prune of fallback fonts unused for >= 10 seconds
            if now.duration_since(last_idle_prune) >= std::time::Duration::from_secs(10) {
                last_idle_prune = now;
                let mut total_evicted = 0;
                for ws in self.windows.values_mut() {
                    total_evicted += ws.prune_idle_fallbacks(std::time::Duration::from_secs(10));
                }
                if total_evicted > 0 {
                    crate::memory::trim_allocator_memory();
                }
            }

            // Sweep any asynchronously exiting child PIDs that finished after PtyMaster::drop
            const REAP_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
            if crate::pty::master::has_pending_reap_pids() {
                if now.duration_since(last_reap_sweep) >= REAP_SWEEP_INTERVAL {
                    last_reap_sweep = now;
                    if crate::pty::master::reap_exited_children() {
                        let reap_wake = now + REAP_SWEEP_INTERVAL;
                        min_next_wake =
                            Some(min_next_wake.map_or(reap_wake, |t| t.min(reap_wake)));
                    }
                } else {
                    let reap_wake = last_reap_sweep + REAP_SWEEP_INTERVAL;
                    min_next_wake = Some(min_next_wake.map_or(reap_wake, |t| t.min(reap_wake)));
                }
            }

            // Include config watcher debouncing deadline in ppoll timeout calculation
            if let Some(ref watcher) = self.config_watcher {
                if let Some(wake_time) = watcher.next_wake_time() {
                    min_next_wake = Some(min_next_wake.map_or(wake_time, |t| t.min(wake_time)));
                }
            }

            let has_pending_work = self.windows.values().any(|w| w.needs_redraw)
                || self.has_pending_pty_data()
                || self.has_pending_ipc_events()
                || self.has_queued_custom_events()
                || staged_more;
            // Queued output must not wait for the next frame: each pass is time-bounded and drawing
            // is paced separately, so sleeping here would only throttle bulk output and images.
            if self.has_pending_pty_data() || staged_more {
                min_next_wake = Some(now);
            }
            let (timeout_ts, has_timeout) =
                Self::compute_ppoll_timeout(min_next_wake, has_pending_work);

            // If new custom events arrived while drawing or updating, loop back to poll
            // window input first before staging/processing the next bounded batch.
            if self.has_queued_custom_events() {
                continue;
            }

            // Flush any queued clipboard selections and window connections (X11 / Wayland)
            // before polling so no selection requests or rendering commands remain buffered.
            for ws in self.windows.values_mut() {
                ws.window.flush_pending_clipboard();
                ws.window.flush();
            }

            // If any X11/Wayland events were buffered in userspace (e.g. during an X11 reply or
            // clipboard operation), process them immediately instead of sleeping in ppoll.
            if self
                .windows
                .values_mut()
                .any(|ws| ws.window.has_pending_events())
            {
                continue;
            }

            let raw_wake_fd = self.wake_fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);

            // Drain any pending wake_fd signal before sleeping to prevent immediate spurious wakeup
            if raw_wake_fd >= 0 {
                let mut wake_buf = [0u8; 8];
                loop {
                    let r = unsafe {
                        libc::read(raw_wake_fd, wake_buf.as_mut_ptr() as *mut libc::c_void, 8)
                    };
                    if r >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
            }
            self.event_loop_proxy
                .wake_pending
                .store(false, std::sync::atomic::Ordering::Release);

            // Double check if an event arrived concurrently with draining wake_fd
            if self.has_queued_custom_events() || crate::graphics::worker::has_ready() {
                continue;
            }

            poll_fds.clear();
            if raw_wake_fd >= 0 {
                poll_fds.push(libc::pollfd {
                    fd: raw_wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let config_watcher_fd = self
                .config_watcher
                .as_ref()
                .map(|w| w.as_raw_fd())
                .unwrap_or(-1);
            if config_watcher_fd >= 0 {
                poll_fds.push(libc::pollfd {
                    fd: config_watcher_fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            for ws in self.windows.values() {
                poll_fds.push(libc::pollfd {
                    fd: ws.window.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }

            let poll_ret = unsafe {
                libc::ppoll(
                    poll_fds.as_mut_ptr(),
                    poll_fds.len() as libc::nfds_t,
                    if has_timeout {
                        &timeout_ts as *const libc::timespec
                    } else {
                        std::ptr::null()
                    },
                    std::ptr::null(),
                )
            };

            if poll_ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                log::error!("Main event loop libc::ppoll error: {}", err);
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }

            let error_mask = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
            for entry in &poll_fds {
                if (entry.revents & error_mask) != 0 && (entry.revents & libc::POLLIN) == 0 {
                    if config_watcher_fd >= 0 && entry.fd == config_watcher_fd {
                        log::warn!(
                            "Disabling config watcher after poll error/hangup (revents=0x{:x})",
                            entry.revents
                        );
                        self.config_watcher = None;
                    } else if entry.fd != raw_wake_fd {
                        for ws in self.windows.values_mut() {
                            if ws.window.as_raw_fd() == entry.fd {
                                log::warn!(
                                    "Window {} FD closed/errored (revents=0x{:x}); marking for close",
                                    ws.window_id,
                                    entry.revents
                                );
                                ws.should_close = true;
                            }
                        }
                    }
                }
            }

            if !poll_fds.is_empty() && raw_wake_fd >= 0 && (poll_fds[0].revents & libc::POLLIN) != 0
            {
                let mut buf = [0u8; 8];
                loop {
                    let r = unsafe {
                        libc::read(raw_wake_fd, buf.as_mut_ptr() as *mut libc::c_void, 8)
                    };
                    if r >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
                self.event_loop_proxy
                    .wake_pending
                    .store(false, std::sync::atomic::Ordering::Release);
            }

            let mut triggered_config_reload = false;
            if config_watcher_fd >= 0 {
                if let Some(entry) = poll_fds.iter().find(|p| p.fd == config_watcher_fd) {
                    if (entry.revents & libc::POLLIN) != 0 {
                        if let Some(ref mut watcher) = self.config_watcher {
                            if watcher.check_events() {
                                triggered_config_reload = true;
                            }
                        }
                    }
                }
            }
            if !triggered_config_reload {
                if let Some(ref mut watcher) = self.config_watcher {
                    if watcher.poll_pending_reload() {
                        triggered_config_reload = true;
                    }
                }
            }
            if triggered_config_reload {
                self.reload_config();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_cursor_visibility() {
        // Active pane, at screen bottom (offset 0), cursor visible, blinking disabled -> true
        assert!(WindowState::compute_cursor_visibility(
            true, 0, true, false, false
        ));
        assert!(WindowState::compute_cursor_visibility(
            true, 0, true, false, true
        ));

        // Active pane, at screen bottom, cursor visible, blinking enabled: follows blink phase
        assert!(WindowState::compute_cursor_visibility(
            true, 0, true, true, true
        ));
        assert!(!WindowState::compute_cursor_visibility(
            true, 0, true, true, false
        ));

        // Explicit DECTCEM hidden: blinking must NEVER override explicit hidden state
        assert!(!WindowState::compute_cursor_visibility(
            true, 0, false, false, true
        ));
        assert!(!WindowState::compute_cursor_visibility(
            true, 0, false, false, false
        ));
        assert!(!WindowState::compute_cursor_visibility(
            true, 0, false, true, true
        ));
        assert!(!WindowState::compute_cursor_visibility(
            true, 0, false, true, false
        ));

        // Inactive pane: always hidden
        assert!(!WindowState::compute_cursor_visibility(
            false, 0, true, false, true
        ));
        assert!(!WindowState::compute_cursor_visibility(
            false, 0, true, true, true
        ));

        // Scrolled back into history (offset > 0): always hidden
        assert!(!WindowState::compute_cursor_visibility(
            true, 5, true, false, true
        ));
        assert!(!WindowState::compute_cursor_visibility(
            true, 1, true, true, true
        ));
    }

    #[test]
    fn test_pty_exit_without_hold_closes_window_cleanly() {
        let (mut app, _proxy) = App::create_test_app();

        let ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let tab_id = ws.tabs[0].id;
        let pane_id = ws.tabs[0].active_pane_id;
        app.windows.insert(ws.window_id, ws);

        assert_eq!(app.windows.len(), 1);

        // When a shell exits (e.g. user typed 'exit'), PtyExit arrives
        app.handle_custom_event(CustomEvent::PtyExit {
            window_id: 1,
            tab_id,
            pane_id,
        });

        // The window should close cleanly without being held or falsely labeled as failed to start
        assert!(
            app.windows.is_empty(),
            "Window must close upon child process exit when hold is false"
        );
    }

    #[test]
    fn test_pty_exit_with_hold_retains_window_and_updates_title() {
        let (mut app, _proxy) = App::create_test_app();

        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.tabs[0].active_pane_mut().hold = true;
        let tab_id = ws.tabs[0].id;
        let pane_id = ws.tabs[0].active_pane_id;
        app.windows.insert(ws.window_id, ws);

        assert_eq!(app.windows.len(), 1);

        app.handle_custom_event(CustomEvent::PtyExit {
            window_id: 1,
            tab_id,
            pane_id,
        });

        // Window remains open and title updates to "[Process exited]"
        assert_eq!(app.windows.len(), 1);
        let ws = app.windows.get(&1).unwrap();
        assert_eq!(ws.tabs[0].current_title, "[Process exited]");
    }

    #[test]
    fn test_rapid_window_open_and_immediate_exit() {
        let (mut app, _proxy) = App::create_test_app();

        // Rapidly create and exit 5 windows in succession
        for wid in 1..=5 {
            let mut ws =
                WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
            ws.window_id = wid;
            let tab_id = ws.tabs[0].id;
            let pane_id = ws.tabs[0].active_pane_id;
            app.windows.insert(wid, ws);

            assert_eq!(app.windows.len(), 1);

            // Immediate exit simulation
            app.handle_custom_event(CustomEvent::PtyExit {
                window_id: wid,
                tab_id,
                pane_id,
            });

            assert!(
                app.windows.is_empty(),
                "Rapid exit cycle {} must close window cleanly without hang",
                wid
            );
        }
    }

    #[test]
    fn test_compute_ppoll_timeout() {
        let now = std::time::Instant::now();

        // 1. Deadline in the past -> timeout is 0, has_timeout is true
        let past = now
            .checked_sub(std::time::Duration::from_millis(10))
            .unwrap();
        let (ts, has_timeout) = App::compute_ppoll_timeout(Some(past), false);
        assert!(has_timeout);
        assert_eq!(ts.tv_sec, 0);
        assert_eq!(ts.tv_nsec, 0);

        // 2. Deadline < 250µs away -> timeout is 0 (poll without sleeping to avoid overshoot)
        let sub_250us = std::time::Instant::now() + std::time::Duration::from_micros(100);
        let (ts, has_timeout) = App::compute_ppoll_timeout(Some(sub_250us), false);
        assert!(has_timeout);
        assert_eq!(ts.tv_sec, 0);
        assert_eq!(ts.tv_nsec, 0);

        // 3. Deadline 50ms away -> exact conversion to seconds and nanoseconds
        let future_50ms = std::time::Instant::now() + std::time::Duration::from_millis(50);
        let (ts, has_timeout) = App::compute_ppoll_timeout(Some(future_50ms), false);
        assert!(has_timeout);
        assert_eq!(ts.tv_sec, 0);
        assert!(ts.tv_nsec > 40_000_000 && ts.tv_nsec <= 50_000_000);

        // 4. No deadline, but windows need redraw -> timeout is 0 (immediate yield/drain)
        let (ts, has_timeout) = App::compute_ppoll_timeout(None, true);
        assert!(has_timeout);
        assert_eq!(ts.tv_sec, 0);
        assert_eq!(ts.tv_nsec, 0);

        // 5. No deadline, no redraw -> indefinite poll (null timespec)
        let (_, has_timeout) = App::compute_ppoll_timeout(None, false);
        assert!(!has_timeout);
    }

    #[test]
    fn test_update_csd_theme_if_changed() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.renderer.prev_csd_hash = 12345;
        ws.renderer.damage.clear();
        ws.needs_redraw = false;

        // Force a palette change by altering current palette
        ws.csd_palette = crate::window::csd::CsdPalette::light();
        // Set env to dark
        unsafe { std::env::set_var("VELOX_CSD_THEME", "dark") };
        crate::window::csd::CsdPalette::invalidate_system_cache();

        let changed = ws.update_csd_theme_if_changed();
        assert!(changed);
        assert_eq!(ws.csd_palette, crate::window::csd::CsdPalette::dark());
        assert_eq!(ws.renderer.prev_csd_hash, 0);
        assert!(ws.renderer.damage.full_redraw);
        assert!(ws.needs_redraw);

        // When nothing changes, returns false and doesn't re-mark damage
        ws.renderer.damage.clear();
        ws.needs_redraw = false;
        let changed_again = ws.update_csd_theme_if_changed();
        assert!(!changed_again);
        assert!(!ws.needs_redraw);

        // Clean up env
        unsafe { std::env::remove_var("VELOX_CSD_THEME") };
        crate::window::csd::CsdPalette::invalidate_system_cache();
    }

    #[test]
    fn test_apply_config_reload_graphics_only() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.tabs[0].active_pane_mut().terminal.feed(b"\x1b_Ga=T,f=24,s=1,v=1;AAAA\x1b\\");
        assert!(ws.tabs[0].active_pane().terminal.grid.graphics.is_some());
        ws.needs_redraw = false;
        let mut config = ws.config.clone();
        config.graphics.enabled = Some(false);
        ws.apply_config_reload(&config, &[]);
        assert!(ws.tabs[0].active_pane().terminal.grid.graphics.is_none());
        assert!(ws.needs_redraw);
    }

    #[test]
    fn test_expensive_graphics_commands_do_not_block_the_event_loop() {
        let (mut app, _proxy) = App::create_test_app();
        let ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let key = (ws.window_id, ws.tabs[0].id, ws.tabs[0].active_pane_id);
        app.windows.insert(ws.window_id, ws);

        // Each command blends a whole 1000x1000 frame, which takes far longer than one turn.
        let root = b"\x1b_Ga=t,i=1,q=2,f=32,s=1000,v=1000;";
        let mut setup = root.to_vec();
        setup.extend(std::iter::repeat_n(b'A', 1000 * 1000 * 4 / 3 * 4));
        setup.extend(b"AA==\x1b\\\x1b_Ga=f,i=1,q=2,f=32,s=1,v=1;AAAAAA==\x1b\\");
        let cursor_x = |app: &App| {
            app.windows[&key.0].tabs[0].active_pane().terminal.grid.cursor.x
        };
        {
            let ws = app.windows.get_mut(&key.0).unwrap();
            let t = &mut ws.tabs[0].active_pane_mut().terminal;
            t.feed(&setup);
            let store = t.grid.graphics.as_ref().unwrap();
            assert_eq!(store.frame_count(store.image_by_id(1).unwrap().key), 2);
        }
        let mut data = b"\x1b_Ga=c,i=1,r=1,c=2,q=2\x1b\\".repeat(40);
        data.extend_from_slice(b"done");
        let len = data.len();
        let mut queue = PanePtyQueue { total_bytes: len, ..Default::default() };
        queue.chunks.push_back(data);
        app.pending_pty_queues.insert(key, queue);
        app.pending_pty_bytes = len;

        app.process_pending_pty_queues(false);
        assert!(app.pending_pty_bytes > 0, "must return before all of it is done");
        assert_eq!(app.pending_pty_bytes, app.pending_pty_queues[&key].total_bytes);
        let mut turns = 1;
        while app.has_pending_pty_data() {
            app.process_pending_pty_queues(false);
            turns += 1;
            assert!(turns < 1000);
        }
        assert!(turns > 5);
        assert_eq!(cursor_x(&app), 4, "nothing may be lost or repeated");
        assert_eq!(app.pending_pty_bytes, 0);
    }

    #[test]
    fn test_animations_only_run_in_the_active_tab() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let terminal = &mut ws.tabs[0].active_pane_mut().terminal;
        terminal.feed(b"\x1b_Ga=T,i=1,q=2,f=24,s=1,v=1;AAAA\x1b\\");
        terminal.feed(b"\x1b_Ga=f,i=1,q=2,f=24,s=1,v=1,z=40;AAAA\x1b\\");
        terminal.feed(b"\x1b_Ga=a,i=1,r=1,z=40,s=3\x1b\\");
        ws.needs_redraw = false;
        let later = std::time::Instant::now() + std::time::Duration::from_millis(50);

        let mut other =
            WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.tabs.push(other.tabs.remove(0));
        ws.active_tab_index = 1;
        assert_eq!(ws.tick_animations(later), None);
        assert!(!ws.needs_redraw);

        ws.active_tab_index = 0;
        assert!(ws.tick_animations(later).is_some_and(|due| due >= later + ws.frame_duration()));
        assert!(ws.needs_redraw);
    }

    #[test]
    fn test_apply_config_reload_palette_and_opacity() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.renderer.damage.clear();
        ws.needs_redraw = false;

        let toml_str = r##"
            [window]
            opacity = 0.85
            window_dim = 0.25

            [colors]
            default_bg = "#112233"
            default_fg = "#eeffaa"
        "##;
        let (new_cfg, diags) = crate::config::loader::load_from_str(toml_str);
        assert!(diags.is_empty());

        ws.apply_config_reload(&new_cfg, &diags);

        assert_eq!(ws.opacity, 0.85);
        assert_eq!(ws.window_dim, 0.25);
        assert_eq!(
            ws.renderer.palette.raw_default_bg,
            crate::screen::cell::Color {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );
        assert_eq!(
            ws.renderer.palette.raw_default_fg,
            crate::screen::cell::Color {
                r: 0xEE,
                g: 0xFF,
                b: 0xAA
            }
        );
        assert_eq!(ws.renderer.palette.default_bg >> 24, 217); // (0.85 * 255).round()
        assert!(ws.renderer.damage.full_redraw);
        assert!(ws.needs_redraw);
        assert!(ws.content_dirty);

        // Verify active pane terminal theme was updated (no new tab or window needed)
        assert_eq!(
            ws.active_pane().terminal.theme.default_bg,
            crate::screen::cell::Color {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );
        assert_eq!(
            ws.active_pane().terminal.grid.default_bg,
            crate::screen::cell::Color {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );

        // Verify draw() retains the updated theme and does not revert to old Monokai
        ws.draw();
        assert_eq!(
            ws.renderer.palette.raw_default_bg,
            crate::screen::cell::Color {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );
    }

    #[test]
    fn test_apply_config_reload_updates_scroll_behavior() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.active_pane_mut().terminal.scroll_on_keystroke = false;
        ws.active_pane_mut().terminal.scroll_on_output = false;

        let toml_str = r##"
            [window]
            scroll_on_keystroke = true
            scroll_on_output = true
        "##;
        let (new_cfg, diags) = crate::config::loader::load_from_str(toml_str);
        assert!(diags.is_empty());

        ws.apply_config_reload(&new_cfg, &diags);
        assert!(ws.active_pane().terminal.scroll_on_keystroke);
        assert!(ws.active_pane().terminal.scroll_on_output);

        let toml_off = r##"
            [window]
            scroll_on_keystroke = false
            scroll_on_output = false
        "##;
        let (off_cfg, off_diags) = crate::config::loader::load_from_str(toml_off);
        assert!(off_diags.is_empty());

        ws.apply_config_reload(&off_cfg, &off_diags);
        assert!(!ws.active_pane().terminal.scroll_on_keystroke);
        assert!(!ws.active_pane().terminal.scroll_on_output);
    }

    #[test]
    fn test_apply_config_reload_bar_accent_and_split_accent() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);

        let toml_str = r##"
            [tabs]
            tab_accent_color = "#ff5500"

            [panes]
            separator_color = "#334455"
            active_separator_color = "#00ffcc"
        "##;
        let (new_cfg, diags) = crate::config::loader::load_from_str(toml_str);
        assert!(diags.is_empty());

        ws.apply_config_reload(&new_cfg, &diags);

        // 1. Bar accent (tab_accent)
        assert_eq!(
            ws.active_pane().terminal.theme.resolve_tab_accent_color(),
            crate::screen::cell::Color {
                r: 0xFF,
                g: 0x55,
                b: 0x00
            }
        );
        assert_eq!(
            ws.renderer.palette.tab_accent & 0x00FFFFFF,
            0x00FF5500
        );

        // 2. Split accent & separator color
        assert_eq!(ws.separator_color.as_deref(), Some("#334455"));
        assert_eq!(ws.active_separator_color.as_deref(), Some("#00ffcc"));

        // Verify draw() preserves tab accent and executes without reverting
        ws.draw();
        assert_eq!(
            ws.renderer.palette.tab_accent & 0x00FFFFFF,
            0x00FF5500
        );
    }

    #[test]
    fn test_apply_config_reload_diagnostics_banner() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        assert!(ws.banner.is_none());

        // 1. Reload with diagnostic error
        let diag = crate::config::loader::ConfigDiagnostic {
            severity: crate::config::loader::DiagnosticSeverity::Error,
            message: "invalid syntax test".to_string(),
            line: Some(5),
            col: Some(10),
        };
        let cfg = Config::default();
        ws.apply_config_reload(&cfg, &[diag]);

        assert!(ws.banner.is_some());
        assert!(ws.banner.as_ref().unwrap().message.contains("invalid syntax test"));

        // 2. Subsequent reload without diagnostics clears banner
        ws.apply_config_reload(&cfg, &[]);
        assert!(ws.banner.is_none(), "Valid config must dismiss diagnostic banner");
    }

    #[test]
    fn test_apply_config_reload_font_and_padding_resizes_panes() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let orig_cw = ws.base_cell_width;

        let toml_str = r#"
            [font]
            font_size = 20.0

            [panes]
            padding_x = 16.0
            padding_y = 12.0
        "#;
        let (new_cfg, diags) = crate::config::loader::load_from_str(toml_str);
        assert!(diags.is_empty());

        ws.apply_config_reload(&new_cfg, &diags);

        assert_eq!(ws.default_font_size, 20.0);
        assert_eq!(ws.current_font_size, 20.0);
        assert_eq!(ws.padding_x, 16.0);
        assert_eq!(ws.padding_y, 12.0);
        // Cell width at font size 20 should be strictly larger than cell width at font size 14
        assert!(ws.base_cell_width > orig_cw);
        assert!(ws.renderer.damage.full_redraw);
        assert!(ws.needs_redraw);
    }

    #[test]
    fn test_request_window_close_idle_closes_immediately() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        assert!(ws.request_window_close());
        assert!(ws.should_close);
        assert!(ws.confirm_exit_dialog.is_none());
    }

    #[test]
    fn test_confirm_exit_dialog_lifecycle_and_keyboard() {
        use crate::window::event::{Key, ModifiersState, NamedKey};

        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("failed to spawn /bin/sleep");
        let devnull = std::fs::File::open("/dev/null").expect("failed to open /dev/null");
        let pty = Arc::new(PtyMaster::new(
            std::os::fd::IntoRawFd::into_raw_fd(devnull),
            Some(child.id()),
        ));
        for _ in 0..50 {
            if pty.running_program_name("/bin/bash").as_deref() == Some("sleep") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // A lost display connection closes the window at once: nobody could answer the dialog.
        ws.window.set_dummy_disconnected(true);
        assert!(ws.request_window_close());
        assert!(ws.should_close && ws.confirm_exit_dialog.is_none());
        ws.window.set_dummy_disconnected(false);
        ws.should_close = false;

        // Trigger CloseRequested logic
        assert!(!ws.request_window_close());
        assert!(!ws.should_close);
        let dlg = ws
            .confirm_exit_dialog
            .as_ref()
            .expect("confirm_exit_dialog should be open");
        assert!(!dlg.selected_yes, "No must be selected by default");
        assert!(dlg.summary.contains("sleep"), "summary was: {}", dlg.summary);

        // Pressing Enter with [No] selected dismisses without closing
        ws.handle_keyboard_input(&Key::Named(NamedKey::Enter), None, ModifiersState::default());
        assert!(ws.confirm_exit_dialog.is_none());
        assert!(!ws.should_close);

        // Re-open and test repeated CloseRequested keeps prompt open
        assert!(!ws.request_window_close());
        assert!(!ws.request_window_close());
        assert!(ws.confirm_exit_dialog.is_some());

        // ArrowRight selects [Yes], Escape cancels
        ws.handle_keyboard_input(
            &Key::Named(NamedKey::ArrowRight),
            None,
            ModifiersState::default(),
        );
        assert!(ws.confirm_exit_dialog.as_ref().unwrap().selected_yes);
        ws.handle_keyboard_input(
            &Key::Named(NamedKey::Escape),
            None,
            ModifiersState::default(),
        );
        assert!(ws.confirm_exit_dialog.is_none());
        assert!(!ws.should_close);

        // Re-open and confirm with 'y'
        assert!(!ws.request_window_close());
        ws.handle_keyboard_input(
            &Key::Character("y".into()),
            Some("y"),
            ModifiersState::default(),
        );
        assert!(ws.confirm_exit_dialog.is_none());
        assert!(ws.should_close);

        // Test config toggle confirm_on_exit = false bypasses prompt
        ws.should_close = false;
        ws.config.window.confirm_on_exit = Some(false);
        assert!(ws.request_window_close());
        assert!(ws.should_close);
        assert!(ws.confirm_exit_dialog.is_none());

        // Exited (--hold) pane must never trigger prompt even when enabled
        ws.should_close = false;
        ws.config.window.confirm_on_exit = Some(true);
        let active_pane_id = ws.active_tab().active_pane_id;
        ws.active_tab_mut()
            .tree
            .find_pane_mut(active_pane_id)
            .unwrap()
            .has_exited = true;
        assert!(ws.request_window_close());
        assert!(ws.should_close);

        let _ = child.kill();
        let _ = child.wait();

        // Exited child + refresh_confirm_exit_dialog auto-dismisses open prompt
        ws.should_close = false;
        ws.confirm_exit_dialog = Some(ConfirmExitDialog {
            summary: "sleep".to_string(),
            selected_yes: false,
            hovered_yes: false,
            hovered_no: false,
        });
        ws.refresh_confirm_exit_dialog();
        assert!(ws.confirm_exit_dialog.is_none());
    }

    #[test]
    fn test_background_tab_flood_does_not_starve_active_tab_echo() {
        let (mut app, sender) = App::create_test_app();

        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let bg_tab_id = ws.tabs[0].id;
        let bg_pane_id = ws.tabs[0].active_pane_id;

        // Add a second tab and make it the active tab
        let active_tab_id = ws.next_tab_id;
        ws.next_tab_id += 1;
        let active_pane_id = ws.next_pane_id;
        ws.next_pane_id += 1;
        let active_pane = crate::app::pane::Pane::new(
            active_pane_id,
            Arc::new(PtyMaster::dummy()),
            Terminal::new(80, 24),
            14.0,
            false,
        );
        let active_tab = Tab::with_pane(
            active_tab_id,
            active_pane,
            None,
            "active".to_string(),
            false,
            14.0,
        );
        ws.tabs.push(active_tab);
        ws.active_tab_index = 1;
        let wid = ws.window_id;
        app.windows.insert(wid, ws);

        // Flood 2 MiB into the background tab BEFORE the active tab's echo arrives
        for _ in 0..32 {
            sender
                .send(CustomEvent::PtyData {
                    window_id: wid,
                    tab_id: bg_tab_id,
                    pane_id: bg_pane_id,
                    data: vec![b'B'; 64 * 1024],
                })
                .unwrap();
        }
        sender
            .send(CustomEvent::PtyData {
                window_id: wid,
                tab_id: active_tab_id,
                pane_id: active_pane_id,
                data: b"echo-ok".to_vec(),
            })
            .unwrap();

        // Single pass with typing=true must immediately feed active tab's echo while bounding background work
        app.stage_custom_events(None);
        let processed = app.process_pending_pty_queues(true);
        assert!(processed);

        let ws_ref = app.windows.get(&wid).unwrap();
        let active_row: String = (0..7)
            .map(|x| ws_ref.active_pane().terminal.active_grid().cells[x].character)
            .collect();
        assert_eq!(
            active_row, "echo-ok",
            "Active tab echo must not be delayed behind background tab backlog"
        );
        assert!(
            app.has_pending_pty_data(),
            "Background tab backlog must be throttled across ticks rather than processed unboundedly"
        );

        // Subsequent passes drain the remaining background backlog cleanly
        for _ in 0..64 {
            if !app.has_pending_pty_data() && !app.has_queued_custom_events() {
                break;
            }
            app.stage_custom_events(None);
            app.process_pending_pty_queues(false);
        }
        assert!(!app.has_pending_pty_data());
        assert!(!app.has_queued_custom_events());
        assert_eq!(app.pending_pty_bytes, 0);
    }

    #[test]
    fn test_closing_last_pane_and_tab_marks_should_close_and_guards_events() {
        use crate::window::event::{ElementState, Key, ModifiersState, MouseButton, NamedKey};

        // 1. Ctrl+Shift+W on the last remaining pane/tab
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let mods = ModifiersState::CONTROL | ModifiersState::SHIFT;
        ws.handle_keyboard_input(&Key::Character("w".to_string()), Some("w"), mods);
        assert!(ws.tabs.is_empty());
        assert!(ws.should_close);

        // Subsequent events on a closing/empty window must not panic
        ws.handle_keyboard_input(&Key::Named(NamedKey::Enter), None, ModifiersState::empty());
        ws.handle_cursor_moved((50.0, 50.0), ModifiersState::empty());
        ws.handle_mouse_wheel(1.0, ModifiersState::CONTROL);
        ws.handle_mouse_input(
            ElementState::Pressed,
            MouseButton::Left,
            ModifiersState::empty(),
        );
        ws.write_to_pane(0, b"hi".to_vec());

        // 2. Middle-click on last tab when tab bar is always visible
        let mut ws_tab =
            WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws_tab.tab_bar.show_tab_bar = crate::config::config::TabBarVisibility::Always;
        let bar_y = (ws_tab.window.csd_title_bar_height() as f64) + 10.0;
        ws_tab.handle_cursor_moved((10.0, bar_y), ModifiersState::empty());
        ws_tab.handle_mouse_input(
            ElementState::Pressed,
            MouseButton::Middle,
            ModifiersState::empty(),
        );
        assert!(ws_tab.tabs.is_empty());
        assert!(ws_tab.should_close);
    }

    #[test]
    fn test_close_tab_and_pane_clear_stale_drag_state() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.dragging_tab = Some(crate::app::app::DraggingTab {
            current_index: 0,
            start_x: 10.0,
            offset_in_tab: 5.0,
            has_dragged: true,
        });
        ws.dragging_separator = Some(crate::app::app::DraggingSeparator {
            split_id: 1,
            direction: crate::app::split::SplitDirection::Vertical,
            bounds_x: 0.0,
            bounds_y: 0.0,
            bounds_w: 800.0,
            bounds_h: 600.0,
        });
        ws.is_mouse_down = true;
        ws.mouse_down_pane_id = Some(0);

        // Add second tab so closing tab 0 leaves window open
        ws.tabs.push(Tab::with_pane(
            99,
            crate::app::pane::Pane::new(
                99,
                Arc::new(PtyMaster::dummy()),
                Terminal::new(80, 24),
                14.0,
                false,
            ),
            None,
            "t2".to_string(),
            false,
            14.0,
        ));
        assert!(!ws.close_tab(0));
        assert!(ws.dragging_tab.is_none());
        assert!(ws.dragging_separator.is_none());
        assert!(!ws.is_mouse_down);
        assert!(ws.mouse_down_pane_id.is_none());
    }

    #[test]
    fn test_trigger_bell_alert_visual_flash_and_cooldown_guards() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.config.window.audible_bell = Some(false);
        ws.config.window.bell_notify_only_when_unfocused = Some(true);
        ws.is_focused = true;
        ws.config.window.visible_bell = Some(false);

        ws.trigger_bell_alert("bash");
        assert!(ws.visual_bell_until.is_none());
        assert!(!ws.needs_redraw);
        assert!(ws.last_bell_notify_at.is_none());

        ws.config.window.visible_bell = Some(true);
        ws.trigger_bell_alert("bash");
        assert!(ws.visual_bell_until.is_some());
        assert!(ws.needs_redraw);

        assert!(run_sound_command("true", &[]));
        assert!(!run_sound_command("false", &[]));
    }

    #[test]
    fn test_should_send_desktop_notification_respects_focus_setting() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);

        ws.config.window.bell_notification = Some(true);
        ws.config.window.bell_notify_only_when_unfocused = Some(true);
        ws.is_focused = true;
        assert!(!ws.should_send_desktop_notification());

        ws.is_focused = false;
        assert!(ws.should_send_desktop_notification());

        ws.config.window.bell_notify_only_when_unfocused = Some(false);
        ws.is_focused = true;
        assert!(ws.should_send_desktop_notification());

        ws.is_focused = false;
        assert!(ws.should_send_desktop_notification());

        ws.config.window.bell_notification = Some(false);
        for only_unfocused in [false, true] {
            for focused in [false, true] {
                ws.config.window.bell_notify_only_when_unfocused = Some(only_unfocused);
                ws.is_focused = focused;
                assert!(
                    !ws.should_send_desktop_notification(),
                    "expected suppressed when bell_notification=false (only_unfocused={only_unfocused}, focused={focused})"
                );
            }
        }
    }

    #[test]
    fn test_bell_and_notification_config_autoreloads() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.visual_bell_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(1));

        let mut new_cfg = ws.config.clone();
        new_cfg.window.audible_bell = Some(false);
        new_cfg.window.visible_bell = Some(false);
        new_cfg.window.bell_notification = Some(false);
        new_cfg.window.urgent_bell = Some(false);
        new_cfg.window.bell_notify_only_when_unfocused = Some(true);
        new_cfg.window.bell_sound = Some("/tmp/new-bell.oga".to_string());

        ws.apply_config_reload(&new_cfg, &[]);

        assert!(!ws.config.audible_bell());
        assert!(!ws.config.visible_bell());
        assert!(!ws.config.bell_notification());
        assert!(!ws.config.urgent_bell());
        assert!(ws.config.bell_notify_only_when_unfocused());
        assert_eq!(ws.config.bell_sound(), Some("/tmp/new-bell.oga"));
        assert!(ws.visual_bell_until.is_none());
        assert!(ws.needs_redraw);
        assert!(!ws.should_send_desktop_notification());
    }

    #[test]
    fn test_bell_notification_suppressed_with_same_batch_osc_keeps_visual_bell() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.config.window.audible_bell = Some(false);
        ws.config.window.bell_notification = Some(true);
        ws.config.window.bell_notify_only_when_unfocused = Some(false);
        ws.config.window.visible_bell = Some(true);
        ws.is_focused = false;

        ws.trigger_bell_alert_with_options("bash", true);
        assert!(ws.last_bell_notify_at.is_none());
        assert!(ws.visual_bell_until.is_some());
        assert!(ws.needs_redraw);
    }

    #[test]
    fn test_bell_notification_suppressed_within_osc_window_and_resumes_after() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.config.window.audible_bell = Some(false);
        ws.config.window.bell_notification = Some(true);
        ws.config.window.bell_notify_only_when_unfocused = Some(false);
        ws.config.window.visible_bell = Some(true);
        let now = std::time::Instant::now();

        ws.last_osc_notify_at = Some(now);
        assert!(ws.should_suppress_bell_notification(false, now));
        ws.trigger_bell_alert("bash");
        assert!(ws.last_bell_notify_at.is_none());
        assert!(ws.visual_bell_until.is_some());
        assert!(ws.needs_redraw);

        ws.last_osc_notify_at = now.checked_sub(std::time::Duration::from_secs(2));
        assert!(!ws.should_suppress_bell_notification(false, now));
    }

    #[test]
    fn test_dispatch_terminal_side_effects_suppresses_bell_notify_with_pending_osc() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        ws.config.window.audible_bell = Some(false);
        ws.config.window.bell_notification = Some(false);
        ws.config.window.visible_bell = Some(true);

        App::dispatch_terminal_side_effects(
            &mut ws,
            Some("bash"),
            vec![("Done".to_string(), "ok".to_string())],
        );
        assert!(ws.last_bell_notify_at.is_none());
        assert!(ws.visual_bell_until.is_some());
        assert!(ws.needs_redraw);
    }

    #[test]
    fn test_bounded_event_queue_enforces_byte_and_event_caps_and_coalesces() {
        let queue = BoundedEventQueue::new();

        // Coalesces consecutive same-pane small chunks up to PTY_BUFFER_SIZE
        for _ in 0..10 {
            queue
                .push(CustomEvent::PtyData {
                    window_id: 1,
                    tab_id: 1,
                    pane_id: 1,
                    data: vec![b'a'; 100],
                })
                .unwrap();
        }
        let (pty_events, pty_bytes, _, _, _) = queue.stats();
        assert_eq!(pty_events, 1, "consecutive small chunks must coalesce");
        assert_eq!(pty_bytes, 1000);

        // Drain and verify event-count cap via alternating panes (no coalescing)
        assert!(queue.pop_stage_event(true, None).is_some());
        for i in 0..MAX_CHANNEL_PTY_EVENTS {
            queue
                .push(CustomEvent::PtyData {
                    window_id: 1,
                    tab_id: 1,
                    pane_id: (i % 2) as u64,
                    data: vec![b'x'; 4],
                })
                .expect("push within event cap");
        }
        let err = queue.push(CustomEvent::PtyData {
            window_id: 1,
            tab_id: 1,
            pane_id: 99,
            data: vec![b'x'; 4],
        });
        assert!(matches!(err, Err(TrySendEventError::Full(_))));

        // Control lane (PtyExit) bypasses full data lane
        queue
            .push(CustomEvent::PtyExit {
                window_id: 1,
                tab_id: 1,
                pane_id: 500,
            })
            .expect("PtyExit must bypass full data lane");

        // Drain all and verify byte cap
        while queue.pop_stage_event(true, None).is_some() {}
        let chunk_sz = crate::pty::buffer_pool::PTY_BUFFER_SIZE;
        let max_chunks = MAX_CHANNEL_PTY_BYTES / chunk_sz;
        for i in 0..max_chunks {
            queue
                .push(CustomEvent::PtyData {
                    window_id: 1,
                    tab_id: 1,
                    pane_id: i as u64,
                    data: vec![b'y'; chunk_sz],
                })
                .expect("push within byte cap");
        }
        let byte_err = queue.push(CustomEvent::PtyData {
            window_id: 1,
            tab_id: 1,
            pane_id: 9999,
            data: vec![b'y'; 1024],
        });
        assert!(matches!(byte_err, Err(TrySendEventError::Full(_))));

        // IPC lane cap
        for i in 0..MAX_CHANNEL_IPC_EVENTS {
            queue
                .push(CustomEvent::IpcCreateTab {
                    working_directory: None,
                    command: None,
                    title: Some(format!("t{i}")),
                    hold: None,
                })
                .expect("ipc push within cap");
        }
        let ipc_err = queue.push(CustomEvent::IpcCreateWindow {
            working_directory: None,
            command: None,
            title: Some("overflow".to_string()),
            hold: None,
        });
        assert!(matches!(ipc_err, Err(TrySendEventError::Full(_))));

        queue.close();
        assert!(matches!(
            queue.push(CustomEvent::PtyExit {
                window_id: 1,
                tab_id: 1,
                pane_id: 1
            }),
            Err(TrySendEventError::Disconnected(_))
        ));
    }

    #[test]
    fn test_bounded_event_queue_preserves_exit_after_data_for_same_pane() {
        let queue = BoundedEventQueue::new();
        queue
            .push(CustomEvent::PtyData {
                window_id: 1,
                tab_id: 2,
                pane_id: 3,
                data: b"last-output".to_vec(),
            })
            .unwrap();
        queue
            .push(CustomEvent::PtyExit {
                window_id: 1,
                tab_id: 2,
                pane_id: 3,
            })
            .unwrap();

        // While PtyData for (1,2,3) is still queued, PtyExit for (1,2,3) must NOT pop first
        let first = queue.pop_stage_event(true, None).expect("expected first event");
        assert!(matches!(
            first,
            CustomEvent::PtyData {
                window_id: 1,
                tab_id: 2,
                pane_id: 3,
                ..
            }
        ));

        let second = queue.pop_stage_event(true, None).expect("expected second event");
        assert!(matches!(
            second,
            CustomEvent::PtyExit {
                window_id: 1,
                tab_id: 2,
                pane_id: 3,
            }
        ));
    }

    #[test]
    fn test_stage_custom_events_is_bounded_and_defers_ipc() {
        let (mut app, proxy) = App::create_test_app();
        let ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let wid = ws.window_id;
        let tid = ws.tabs[0].id;
        let pid = ws.tabs[0].active_pane_id;
        app.insert_test_window(ws);

        // Push more than MAX_STAGE_EVENTS_PER_TICK alternating-pane events plus IPC requests
        let total_events = MAX_STAGE_EVENTS_PER_TICK + 40;
        for i in 0..total_events {
            proxy
                .try_send(CustomEvent::PtyData {
                    window_id: wid,
                    tab_id: tid,
                    pane_id: pid + (i % 2) as u64,
                    data: vec![b'z'; 32],
                })
                .unwrap();
        }
        for i in 0..3 {
            proxy
                .try_send(CustomEvent::IpcCreateTab {
                    working_directory: None,
                    command: None,
                    title: Some(format!("ipc-{i}")),
                    hold: None,
                })
                .unwrap();
        }

        let staged_more = app.stage_custom_events(None);
        assert!(staged_more, "stage_custom_events must stop at batch limit");
        let sum_bytes: usize = app.pending_pty_queues.values().map(|q| q.total_bytes).sum();
        assert_eq!(app.pending_pty_bytes, sum_bytes);
        assert_eq!(sum_bytes, MAX_STAGE_EVENTS_PER_TICK * 32);
        assert!(
            app.has_pending_ipc_events(),
            "IPC requests must stay deferred during stage_custom_events"
        );
        assert_eq!(app.windows.get(&wid).unwrap().tabs.len(), 1);
    }

    #[test]
    fn test_process_pending_pty_queues_round_robins_active_splits_and_bg() {
        let (mut app, proxy) = App::create_test_app();
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let wid = ws.window_id;
        let active_tab_id = ws.tabs[0].id;
        let primary_pid = ws.tabs[0].active_pane_id;

        // Add two split panes to the active tab and one background tab
        assert!(ws.tabs[0].tree.split_pane(
            primary_pid,
            crate::app::pane::Pane::new(
                10,
                Arc::new(PtyMaster::dummy()),
                Terminal::new(80, 24),
                14.0,
                false,
            ),
            crate::app::split::SplitDirection::Horizontal,
            0.5,
            100,
        ));
        assert!(ws.tabs[0].tree.split_pane(
            primary_pid,
            crate::app::pane::Pane::new(
                11,
                Arc::new(PtyMaster::dummy()),
                Terminal::new(80, 24),
                14.0,
                false,
            ),
            crate::app::split::SplitDirection::Vertical,
            0.5,
            101,
        ));
        // Keep primary_pid focused so panes 10 and 11 are active splits
        ws.tabs[0].active_pane_id = primary_pid;

        let bg_tab_id = ws.next_tab_id;
        ws.next_tab_id += 1;
        let bg_pane_id = 20;
        let bg_tab = Tab::with_pane(
            bg_tab_id,
            crate::app::pane::Pane::new(
                bg_pane_id,
                Arc::new(PtyMaster::dummy()),
                Terminal::new(80, 24),
                14.0,
                false,
            ),
            None,
            "bg".to_string(),
            false,
            14.0,
        );
        ws.tabs.push(bg_tab);
        app.insert_test_window(ws);

        // Saturate both active splits (each 512 KiB > ACTIVE_PTY_BUDGET_BYTES) and background pane
        for _ in 0..8 {
            for &pid in &[10u64, 11u64] {
                proxy
                    .try_send(CustomEvent::PtyData {
                        window_id: wid,
                        tab_id: active_tab_id,
                        pane_id: pid,
                        data: vec![b'S'; 64 * 1024],
                    })
                    .unwrap();
            }
            proxy
                .try_send(CustomEvent::PtyData {
                    window_id: wid,
                    tab_id: bg_tab_id,
                    pane_id: bg_pane_id,
                    data: vec![b'B'; 64 * 1024],
                })
                .unwrap();
        }

        app.stage_custom_events(None);
        app.process_pending_pty_queues(false);
        let cursor_after_first = app.active_split_rr_cursor;
        app.process_pending_pty_queues(false);
        let cursor_after_second = app.active_split_rr_cursor;

        // Round-robin cursor must advance across active split panes
        assert_ne!(cursor_after_first, cursor_after_second);
        // Background pane must have made progress despite saturated active splits
        let bg_remaining = app
            .pending_pty_queues
            .get(&(wid, bg_tab_id, bg_pane_id))
            .map_or(0, |q| q.total_bytes);
        assert!(
            bg_remaining < 8 * 64 * 1024,
            "background pane must make forward progress (remaining={bg_remaining})"
        );
    }

    #[test]
    fn test_ipc_processing_bounded_per_tick() {
        let (mut app, proxy) = App::create_test_app();
        let ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
        let wid = ws.window_id;
        app.insert_test_window(ws);

        for i in 0..3 {
            proxy
                .try_send(CustomEvent::IpcCreateTab {
                    working_directory: None,
                    command: None,
                    title: Some(format!("ipc-{i}")),
                    hold: None,
                })
                .unwrap();
        }

        // First call handles at most 1 request (will leave remaining 2 queued)
        assert!(app.process_pending_ipc_events(1));
        assert!(app.has_pending_ipc_events());
        let (_, _, _, ipc_left, _) = app.event_receiver.stats();
        assert_eq!(ipc_left, 2);

        // Drain remaining 2 one at a time
        assert!(app.process_pending_ipc_events(1));
        assert!(app.process_pending_ipc_events(1));
        assert!(!app.has_pending_ipc_events());
        assert!(app.windows.get(&wid).unwrap().tabs.len() >= 1);
    }
}
