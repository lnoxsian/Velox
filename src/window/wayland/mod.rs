pub mod clipboard;
pub mod cursor;
pub mod keyboard;
pub mod shm;

use super::event::{CursorIcon, ElementState, ModifiersState, MouseButton, PlatformEvent};
use crate::platform::{CANONICAL_APP_ID, CANONICAL_WM_CLASS_INSTANCE};
use crate::window::WindowResizeEdge;
use keyboard::{ActiveKeyRepeat, KeyRepeatConfig, XkbHandler};
use shm::WaylandBufferPool;
use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

fn resolve_wayland_app_id() -> &'static str {
    static APP_ID: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    APP_ID.get_or_init(|| {
        if std::path::Path::new("/usr/share/applications/io.github.lnoxsian.Velox.desktop").exists()
            || std::path::Path::new("/usr/local/share/applications/io.github.lnoxsian.Velox.desktop")
                .exists()
        {
            return CANONICAL_APP_ID;
        }
        if let Ok(home) = std::env::var("HOME")
            && std::path::PathBuf::from(home)
                .join(".local/share/applications/io.github.lnoxsian.Velox.desktop")
                .exists()
        {
            return CANONICAL_APP_ID;
        }
        CANONICAL_WM_CLASS_INSTANCE
    })
}

pub struct PendingDndRead {
    pub offer: wl_data_offer::WlDataOffer,
    pub read_fd: std::os::fd::OwnedFd,
    pub mime: String,
    pub x: f64,
    pub y: f64,
    pub deadline: Instant,
    pub data: Vec<u8>,
}

pub struct WaylandState {
    pub running: bool,
    pub compositor: Option<wl_compositor::WlCompositor>,
    pub shm: Option<wl_shm::WlShm>,
    pub wm_base: Option<xdg_wm_base::XdgWmBase>,
    pub seat: Option<wl_seat::WlSeat>,
    pub seat_global_name: Option<u32>,
    pub data_device_mgr_global_name: Option<u32>,
    pub primary_mgr_global_name: Option<u32>,
    pub surface: Option<wl_surface::WlSurface>,
    pub xdg_surface: Option<xdg_surface::XdgSurface>,
    pub xdg_toplevel: Option<xdg_toplevel::XdgToplevel>,
    pub decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    pub toplevel_decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    pub use_csd: bool,
    pub pointer_enter_serial: u32,
    pub pointer_button_serial: u32,
    pub pointer: Option<wl_pointer::WlPointer>,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub xkb_handler: XkbHandler,
    pub repeat_config: Option<KeyRepeatConfig>,
    pub repeat_rate_override: Option<i32>,
    pub repeat_delay_override: Option<i32>,
    pub active_repeat: Option<ActiveKeyRepeat>,
    pub buffer_pool: WaylandBufferPool,
    pub has_deferred_frame: bool,
    pub deferred_damage: Option<crate::window::DamageRect>,
    pub frame_callback_pending: bool,
    pub frame_callback_sent_at: Option<Instant>,
    pub width: u32,
    pub height: u32,
    pub configured: bool,
    pub events: VecDeque<PlatformEvent>,
    pub modifiers: ModifiersState,
    pub mouse_x: f64,
    pub mouse_y: f64,
    pub is_maximized: bool,
    pub cursor_manager: Option<cursor::WaylandCursorManager>,
    pub current_cursor: CursorIcon,
    pub cursor_visible: bool,
    pub pointer_inside: bool,
    pub scroll_accumulator_y: f64,
    pub data_device_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    pub data_device: Option<wl_data_device::WlDataDevice>,
    pub current_selection_offer: Option<wl_data_offer::WlDataOffer>,
    pub current_dnd_offer: Option<wl_data_offer::WlDataOffer>,
    pub pending_dnd_read: Option<PendingDndRead>,
    pub dnd_mime_types: Vec<String>,
    pub dnd_selected_mime: Option<String>,
    pub dnd_enter_serial: u32,
    pub dnd_x: f64,
    pub dnd_y: f64,
    pub pending_offer: Option<wl_data_offer::WlDataOffer>,
    pub pending_mime_types: Vec<String>,
    pub active_offer: Arc<RwLock<Option<wl_data_offer::WlDataOffer>>>,
    pub active_mime_types: Arc<RwLock<Vec<String>>>,
    pub current_data_source: Option<wl_data_source::WlDataSource>,
    pub primary_selection_manager:
        Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
    pub primary_selection_device:
        Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    pub current_primary_offer: Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>,
    pub pending_primary_offer: Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>,
    pub pending_primary_mime_types: Vec<String>,
    pub active_primary_offer:
        Arc<RwLock<Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>>>,
    pub active_primary_mime_types: Arc<RwLock<Vec<String>>>,
    pub current_primary_source:
        Option<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1>,
    pub clipboard_text: Arc<RwLock<Arc<String>>>,
    pub primary_text: Arc<RwLock<Arc<String>>>,
    pub copy_pending_requests: Arc<AtomicBool>,
    pub owns_clipboard: Arc<AtomicBool>,
    pub primary_pending_requests: Arc<AtomicBool>,
    pub owns_primary: Arc<AtomicBool>,
    pub awaiting_self_selection_acks: u32,
    pub awaiting_self_primary_acks: u32,
    pub last_input_serial: u32,
    pub disconnected: bool,
}

pub const CSD_TITLE_BAR_HEIGHT: u32 = 38;

impl WaylandState {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            running: true,
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            seat_global_name: None,
            data_device_mgr_global_name: None,
            primary_mgr_global_name: None,
            surface: None,
            xdg_surface: None,
            xdg_toplevel: None,
            decoration_manager: None,
            toplevel_decoration: None,
            use_csd: true,
            pointer_enter_serial: 0,
            pointer_button_serial: 0,
            pointer: None,
            keyboard: None,
            xkb_handler: XkbHandler::new(),
            repeat_config: Some(KeyRepeatConfig {
                rate: 25,
                delay: 400,
            }),
            repeat_rate_override: None,
            repeat_delay_override: None,
            active_repeat: None,
            buffer_pool: WaylandBufferPool::new(3),
            has_deferred_frame: false,
            deferred_damage: None,
            frame_callback_pending: false,
            frame_callback_sent_at: None,
            width: width.max(1),
            height: height.max(1),
            configured: false,
            events: VecDeque::new(),
            modifiers: ModifiersState::empty(),
            mouse_x: 0.0,
            mouse_y: 0.0,
            is_maximized: false,
            cursor_manager: None,
            current_cursor: CursorIcon::Default,
            cursor_visible: true,
            pointer_inside: false,
            scroll_accumulator_y: 0.0,
            data_device_manager: None,
            data_device: None,
            current_selection_offer: None,
            current_dnd_offer: None,
            pending_dnd_read: None,
            dnd_mime_types: Vec::new(),
            dnd_selected_mime: None,
            dnd_enter_serial: 0,
            dnd_x: 0.0,
            dnd_y: 0.0,
            pending_offer: None,
            pending_mime_types: Vec::new(),
            active_offer: Arc::new(RwLock::new(None)),
            active_mime_types: Arc::new(RwLock::new(Vec::new())),
            current_data_source: None,
            primary_selection_manager: None,
            primary_selection_device: None,
            current_primary_offer: None,
            pending_primary_offer: None,
            pending_primary_mime_types: Vec::new(),
            active_primary_offer: Arc::new(RwLock::new(None)),
            active_primary_mime_types: Arc::new(RwLock::new(Vec::new())),
            current_primary_source: None,
            clipboard_text: Arc::new(RwLock::new(Arc::new(String::new()))),
            primary_text: Arc::new(RwLock::new(Arc::new(String::new()))),
            copy_pending_requests: Arc::new(AtomicBool::new(false)),
            owns_clipboard: Arc::new(AtomicBool::new(false)),
            primary_pending_requests: Arc::new(AtomicBool::new(false)),
            owns_primary: Arc::new(AtomicBool::new(false)),
            awaiting_self_selection_acks: 0,
            awaiting_self_primary_acks: 0,
            last_input_serial: 0,
            disconnected: false,
        }
    }
}

pub struct WaylandWindow {
    pub conn: Connection,
    pub event_queue: EventQueue<WaylandState>,
    pub qh: QueueHandle<WaylandState>,
    pub state: WaylandState,
    pub clipboard_provider: Arc<clipboard::WaylandClipboardProvider>,
}

impl WaylandWindow {
    pub fn new(title: &str, width: u32, height: u32) -> Result<Self, Box<dyn std::error::Error>> {
        let conn = Connection::connect_to_env()?;
        let mut event_queue = conn.new_event_queue();
        let qh = event_queue.handle();

        let display = conn.display();
        display.get_registry(&qh, ());

        let mut state = WaylandState::new(width, height);

        // Roundtrip to bind globals
        event_queue.roundtrip(&mut state)?;

        let compositor = state
            .compositor
            .clone()
            .ok_or("Wayland compositor not found")?;
        let wm_base = state.wm_base.clone().ok_or("XDG WM Base not found")?;
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());

        toplevel.set_title(title.to_string());
        toplevel.set_app_id(resolve_wayland_app_id().to_string());

        // Request server-side window decorations if supported by compositor (e.g. KDE KWin)
        if let Some(dec_mgr) = &state.decoration_manager {
            let decoration = dec_mgr.get_toplevel_decoration(&toplevel, &qh, ());
            decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            state.toplevel_decoration = Some(decoration);
            // Default to CSD until compositor confirms Mode::ServerSide in configure event
            state.use_csd = true;
        } else {
            // Compositor lacks zxdg_decoration_manager_v1 (e.g. GNOME, Cinnamon) -> must use CSD
            state.use_csd = true;
        }

        surface.commit();

        state.surface = Some(surface);
        state.xdg_surface = Some(xdg_surface);
        state.xdg_toplevel = Some(toplevel);

        // Wait for initial configure event from compositor
        while !state.configured {
            event_queue.blocking_dispatch(&mut state)?;
        }

        let shm = state.shm.clone().ok_or("Wayland SHM not found")?;

        match cursor::WaylandCursorManager::new(&compositor, &shm, &qh) {
            Ok(cm) => state.cursor_manager = Some(cm),
            Err(e) => log::warn!("Failed to initialize Wayland cursor manager: {}", e),
        }

        let raw_fd = conn.as_fd().as_raw_fd();
        unsafe {
            let flags = libc::fcntl(raw_fd, libc::F_GETFL, 0);
            if flags >= 0 {
                libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }

        if state.data_device.is_none() {
            if let (Some(seat), Some(mgr)) = (&state.seat, &state.data_device_manager) {
                state.data_device = Some(mgr.get_data_device(seat, &qh, ()));
            }
        }
        if state.primary_selection_device.is_none() {
            if let (Some(seat), Some(mgr)) = (&state.seat, &state.primary_selection_manager) {
                state.primary_selection_device = Some(mgr.get_device(seat, &qh, ()));
            }
        }

        let clipboard_provider = Arc::new(clipboard::WaylandClipboardProvider::new(
            Arc::clone(&state.clipboard_text),
            Arc::clone(&state.primary_text),
            Arc::clone(&state.copy_pending_requests),
            Arc::clone(&state.owns_clipboard),
            Arc::clone(&state.primary_pending_requests),
            Arc::clone(&state.owns_primary),
            conn.clone(),
            Arc::clone(&state.active_offer),
            Arc::clone(&state.active_mime_types),
            Arc::clone(&state.active_primary_offer),
            Arc::clone(&state.active_primary_mime_types),
        ));
        crate::clipboard::clipboard::register_provider(clipboard_provider.clone());

        Ok(Self {
            conn,
            event_queue,
            qh,
            state,
            clipboard_provider,
        })
    }
}

impl Drop for WaylandWindow {
    fn drop(&mut self) {
        let provider: Arc<dyn crate::clipboard::clipboard::ClipboardProvider> =
            self.clipboard_provider.clone();
        crate::clipboard::clipboard::unregister_provider_if_same(&provider);
        if let Some(offer) = self.state.current_selection_offer.take() {
            offer.destroy();
        }
        if let Some(dnd) = self.state.current_dnd_offer.take() {
            dnd.destroy();
        }
        if let Some(pending) = self.state.pending_dnd_read.take() {
            pending.offer.destroy();
        }
        if let Some(pending) = self.state.pending_offer.take() {
            pending.destroy();
        }
        if let Some(source) = self.state.current_data_source.take() {
            source.destroy();
        }
        if let Some(offer) = self.state.current_primary_offer.take() {
            offer.destroy();
        }
        if let Some(pending) = self.state.pending_primary_offer.take() {
            pending.destroy();
        }
        if let Some(source) = self.state.current_primary_source.take() {
            source.destroy();
        }
        if let Some(primary_device) = self.state.primary_selection_device.take() {
            primary_device.destroy();
        }
        if let Some(data_device) = self.state.data_device.take() {
            if wayland_client::Proxy::version(&data_device) >= 2 {
                data_device.release();
            }
        }
        if let Some(pointer) = self.state.pointer.take() {
            if wayland_client::Proxy::version(&pointer) >= 3 {
                pointer.release();
            }
        }
        if let Some(keyboard) = self.state.keyboard.take() {
            if wayland_client::Proxy::version(&keyboard) >= 3 {
                keyboard.release();
            }
        }
        if let Some(dec) = self.state.toplevel_decoration.take() {
            dec.destroy();
        }
        if let Some(toplevel) = self.state.xdg_toplevel.take() {
            toplevel.destroy();
        }
        if let Some(xdg_surface) = self.state.xdg_surface.take() {
            xdg_surface.destroy();
        }
        if let Some(surface) = self.state.surface.take() {
            surface.destroy();
        }
        let _ = self.conn.flush();
    }
}

impl WaylandWindow {
    pub fn set_title(&self, title: &str) {
        if let Some(toplevel) = &self.state.xdg_toplevel {
            toplevel.set_title(title.to_string());
            if let Some(surface) = &self.state.surface {
                surface.commit();
            }
        }
    }

    pub fn set_cursor(&mut self, icon: CursorIcon) {
        self.state.current_cursor = icon;
        if self.state.pointer_inside && self.state.cursor_visible {
            if let (Some(cm), Some(pointer)) = (&mut self.state.cursor_manager, &self.state.pointer)
            {
                cm.apply_cursor(self.state.pointer_enter_serial, icon, pointer);
                let _ = self.conn.flush();
            }
        }
    }

    pub fn set_cursor_visible(&mut self, visible: bool) {
        if self.state.cursor_visible == visible {
            return;
        }
        self.state.cursor_visible = visible;
        if self.state.pointer_inside {
            if let (Some(cm), Some(pointer)) = (&mut self.state.cursor_manager, &self.state.pointer)
            {
                if visible {
                    cm.apply_cursor(
                        self.state.pointer_enter_serial,
                        self.state.current_cursor,
                        pointer,
                    );
                } else {
                    cm.hide_cursor(self.state.pointer_enter_serial, pointer);
                }
                let _ = self.conn.flush();
            }
        }
    }

    pub fn show_window_menu(&self, x: i32, y: i32) {
        if let (Some(toplevel), Some(seat)) = (&self.state.xdg_toplevel, &self.state.seat) {
            toplevel.show_window_menu(seat, self.state.pointer_button_serial, x, y);
            let _ = self.conn.flush();
        }
    }

    pub fn start_interactive_resize(&self, edge: WindowResizeEdge) {
        if let (Some(toplevel), Some(seat)) = (&self.state.xdg_toplevel, &self.state.seat) {
            let wayland_edge = match edge {
                WindowResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
                WindowResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
                WindowResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
                WindowResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
                WindowResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
                WindowResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
                WindowResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
                WindowResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
            };
            toplevel.resize(seat, self.state.pointer_button_serial, wayland_edge);
            let _ = self.conn.flush();
        }
    }

    #[inline]
    pub fn set_visible(&mut self, _visible: bool) {}

    #[inline]
    pub fn uses_csd(&self) -> bool {
        self.state.use_csd
    }

    #[inline]
    pub fn csd_title_bar_height(&self) -> u32 {
        if self.state.use_csd {
            CSD_TITLE_BAR_HEIGHT
        } else {
            0
        }
    }

    pub fn start_interactive_move(&self) {
        if let (Some(toplevel), Some(seat)) = (&self.state.xdg_toplevel, &self.state.seat) {
            toplevel._move(seat, self.state.pointer_button_serial);
            let _ = self.conn.flush();
        }
    }

    pub fn minimize(&self) {
        if let Some(toplevel) = &self.state.xdg_toplevel {
            toplevel.set_minimized();
            let _ = self.conn.flush();
        }
    }

    pub fn toggle_maximize(&mut self) {
        if let Some(toplevel) = &self.state.xdg_toplevel {
            if self.state.is_maximized {
                toplevel.unset_maximized();
            } else {
                toplevel.set_maximized();
            }
            let _ = self.conn.flush();
        }
    }

    #[inline]
    pub fn is_maximized(&self) -> bool {
        self.state.is_maximized
    }

    #[inline]
    pub fn post_close_requested(&mut self) {
        self.state.events.push_back(PlatformEvent::CloseRequested);
    }

    pub fn present_frame(
        &mut self,
        src_pixels: &[u32],
        src_stride: usize,
        damage: Option<crate::window::DamageRect>,
    ) {
        let Some(rect) = damage else {
            return;
        };
        if rect.width == 0 || rect.height == 0 || self.state.width == 0 || self.state.height == 0 {
            return;
        }

        let width = self.state.width;
        let height = self.state.height;

        let effective_damage = match self.state.deferred_damage.take() {
            Some(prev) => prev.union(rect),
            None => rect,
        };

        let damaged_y = effective_damage.y.min(height);
        let damaged_h = effective_damage
            .height
            .min(height.saturating_sub(damaged_y));
        if damaged_h == 0 {
            return;
        }

        let Some(shm) = &self.state.shm else {
            return;
        };

        let acquired = self.state.buffer_pool.acquire(shm, &self.qh, width, height);

        let Some(buf) = acquired else {
            self.state.has_deferred_frame = true;
            self.state.deferred_damage = Some(effective_damage);
            log::debug!(
                "Wayland SHM buffers exhausted; deferring frame for ({}, {})",
                width,
                height
            );
            return;
        };

        use wayland_client::Proxy;
        let buffer_id = buf.buffer.id();
        let wl_buf_clone = buf.buffer.clone();

        let dest_stride = width as usize;
        let dest = buf.pixels_mut();

        if src_stride == dest_stride {
            let copy_len = dest.len().min(src_pixels.len());
            dest[..copy_len].copy_from_slice(&src_pixels[..copy_len]);

            if let Some(surface) = &self.state.surface {
                let _ = surface.frame(&self.qh, ());
                self.state.frame_callback_pending = true;
                self.state.frame_callback_sent_at = Some(Instant::now());
                surface.attach(Some(&wl_buf_clone), 0, 0);
                if surface.version() >= 4 {
                    surface.damage_buffer(0, damaged_y as i32, width as i32, damaged_h as i32);
                } else {
                    surface.damage(0, damaged_y as i32, width as i32, damaged_h as i32);
                }
                surface.commit();
            }
        } else {
            // Source stride does not match destination surface stride.
            // Copy row-by-row with bounds clipping so pixels never shear diagonally!
            let copy_w = src_stride.min(dest_stride);
            for row in 0..height as usize {
                let src_start = row * src_stride;
                let dst_start = row * dest_stride;
                if src_start + copy_w <= src_pixels.len() && dst_start + copy_w <= dest.len() {
                    dest[dst_start..dst_start + copy_w]
                        .copy_from_slice(&src_pixels[src_start..src_start + copy_w]);
                }
            }

            if let Some(surface) = &self.state.surface {
                let _ = surface.frame(&self.qh, ());
                self.state.frame_callback_pending = true;
                self.state.frame_callback_sent_at = Some(Instant::now());
                surface.attach(Some(&wl_buf_clone), 0, 0);
                if surface.version() >= 4 {
                    surface.damage_buffer(0, 0, width as i32, height as i32);
                } else {
                    surface.damage(0, 0, width as i32, height as i32);
                }
                surface.commit();
            }
        }

        self.state.buffer_pool.submit(&buffer_id);
        let _ = self.conn.flush();
    }

    #[inline]
    pub fn is_frame_pacing_blocked(&self) -> bool {
        if !self.state.frame_callback_pending {
            return false;
        }
        match self.state.frame_callback_sent_at {
            Some(sent_at) => sent_at.elapsed() < Duration::from_millis(50),
            None => false,
        }
    }

    pub fn release_memory(&mut self) {
        self.state.buffer_pool.release_recycled_pools();
        let _ = self.conn.flush();
    }

    #[inline]
    pub fn next_wake_time(&self) -> Option<Instant> {
        let repeat_wake = self.state.active_repeat.as_ref().map(|r| r.next_deadline);
        let dnd_wake = self
            .state
            .pending_dnd_read
            .as_ref()
            .map(|_| Instant::now() + Duration::from_millis(10));
        match (repeat_wake, dnd_wake) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn set_key_repeat(&mut self, delay_ms: Option<u64>, rate_cps: Option<u32>) {
        if let Some(delay) = delay_ms {
            self.state.repeat_delay_override = Some(delay.clamp(1, 60_000) as i32);
        }
        if let Some(rate) = rate_cps {
            self.state.repeat_rate_override = Some(rate.clamp(1, 1000) as i32);
        }
        if let Some(cfg) = &mut self.state.repeat_config {
            if let Some(delay) = self.state.repeat_delay_override {
                cfg.delay = delay;
            }
            if let Some(rate) = self.state.repeat_rate_override {
                cfg.rate = rate;
            }
        } else if self.state.repeat_delay_override.is_some()
            || self.state.repeat_rate_override.is_some()
        {
            self.state.repeat_config = Some(KeyRepeatConfig {
                rate: self.state.repeat_rate_override.unwrap_or(25),
                delay: self.state.repeat_delay_override.unwrap_or(400),
            });
        }
    }
}

const WAYLAND_OFFER_MIMES: [&str; 6] = [
    "text/plain;charset=utf-8",
    "text/plain; charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

impl WaylandWindow {
    /// Flushes any queued clipboard/primary-selection ownership requests to the Wayland compositor.
    pub fn flush_pending_clipboard(&mut self) {
        if self.state.copy_pending_requests.swap(false, Ordering::AcqRel) {
            let text_arc = self
                .state
                .clipboard_text
                .read()
                .ok()
                .map(|g| Arc::clone(&*g))
                .unwrap_or_default();
            if !text_arc.is_empty()
                && self.state.last_input_serial != 0
                && let (Some(mgr), Some(device)) =
                    (&self.state.data_device_manager, &self.state.data_device)
            {
                if let Some(old_source) = self.state.current_data_source.take() {
                    old_source.destroy();
                }
                let source = mgr.create_data_source(&self.qh, text_arc);
                for mime in WAYLAND_OFFER_MIMES {
                    source.offer(mime.to_string());
                }
                device.set_selection(Some(&source), self.state.last_input_serial);
                self.state.current_data_source = Some(source);
                self.state.awaiting_self_selection_acks =
                    self.state.awaiting_self_selection_acks.saturating_add(1);
                self.state.owns_clipboard.store(true, Ordering::Release);
            } else {
                self.state.awaiting_self_selection_acks = 0;
                self.state.owns_clipboard.store(false, Ordering::Release);
            }
        }

        if self.state.primary_pending_requests.swap(false, Ordering::AcqRel) {
            let text_arc = self
                .state
                .primary_text
                .read()
                .ok()
                .map(|g| Arc::clone(&*g))
                .unwrap_or_default();
            if !text_arc.is_empty()
                && self.state.last_input_serial != 0
                && let (Some(mgr), Some(device)) = (
                    &self.state.primary_selection_manager,
                    &self.state.primary_selection_device,
                )
            {
                if let Some(old_source) = self.state.current_primary_source.take() {
                    old_source.destroy();
                }
                let source = mgr.create_source(&self.qh, text_arc);
                for mime in WAYLAND_OFFER_MIMES {
                    source.offer(mime.to_string());
                }
                device.set_selection(Some(&source), self.state.last_input_serial);
                self.state.current_primary_source = Some(source);
                self.state.awaiting_self_primary_acks =
                    self.state.awaiting_self_primary_acks.saturating_add(1);
                self.state.owns_primary.store(true, Ordering::Release);
            } else {
                self.state.awaiting_self_primary_acks = 0;
                self.state.owns_primary.store(false, Ordering::Release);
            }
        }
    }

    #[inline]
    pub fn has_pending_events(&self) -> bool {
        !self.state.events.is_empty()
            || self.state.copy_pending_requests.load(Ordering::Acquire)
            || self.state.primary_pending_requests.load(Ordering::Acquire)
    }

    pub fn poll_event(&mut self) -> Option<PlatformEvent> {
        if self.state.disconnected {
            return self.state.events.pop_front();
        }
        self.flush_pending_clipboard();

        let _ = self.conn.flush();
        if let Some(guard) = self.conn.prepare_read() {
            if let Err(e) = guard.read() {
                match e {
                    wayland_client::backend::WaylandError::Io(ref io_err)
                        if io_err.kind() == std::io::ErrorKind::WouldBlock => {}
                    _ => {
                        log::warn!("Wayland socket error: {}", e);
                        self.state.disconnected = true;
                        self.state.events.push_back(PlatformEvent::CloseRequested);
                    }
                }
            }
        }
        if !self.state.disconnected
            && let Err(e) = self.event_queue.dispatch_pending(&mut self.state)
        {
            log::warn!("Wayland dispatch error: {}", e);
            self.state.disconnected = true;
            self.state.events.push_back(PlatformEvent::CloseRequested);
        }

        if self.state.poll_pending_dnd_read() {
            let _ = self.conn.flush();
        }

        if let Some(event) = self.state.events.pop_front() {
            return Some(event);
        }

        // Handle active key repeat when no events arrived from compositor
        if let Some(repeat) = &mut self.state.active_repeat {
            let now = Instant::now();
            if now >= repeat.next_deadline {
                repeat.next_deadline += repeat.interval;
                if repeat.next_deadline <= now {
                    repeat.next_deadline = now + repeat.interval;
                }
                return Some(PlatformEvent::KeyPressed {
                    key: repeat.key.clone(),
                    text: repeat.text.clone(),
                    modifiers: repeat.modifiers,
                });
            }
        }

        None
    }
}

// Implement Dispatch for Wayland Protocols
impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
                    if let Some(old_data_device) = state.data_device.take()
                        && old_data_device.version() >= 2
                    {
                        old_data_device.release();
                    }
                    if let Some(mgr) = &state.data_device_manager {
                        state.data_device = Some(mgr.get_data_device(&seat, qh, ()));
                    }
                    if let Some(old_primary_device) = state.primary_selection_device.take() {
                        old_primary_device.destroy();
                    }
                    if let Some(mgr) = &state.primary_selection_manager {
                        state.primary_selection_device = Some(mgr.get_device(&seat, qh, ()));
                    }
                    state.seat_global_name = Some(name);
                    state.seat = Some(seat);
                }
                "wl_data_device_manager" => {
                    let mgr = registry.bind::<wl_data_device_manager::WlDataDeviceManager, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    if let Some(old_data_device) = state.data_device.take()
                        && old_data_device.version() >= 2
                    {
                        old_data_device.release();
                    }
                    if let Some(seat) = &state.seat {
                        state.data_device = Some(mgr.get_data_device(seat, qh, ()));
                    }
                    state.data_device_mgr_global_name = Some(name);
                    state.data_device_manager = Some(mgr);
                }
                "zwp_primary_selection_device_manager_v1" => {
                    let mgr = registry.bind::<
                        zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
                        _,
                        _,
                    >(name, version.min(1), qh, ());
                    if let Some(old_primary_device) = state.primary_selection_device.take() {
                        old_primary_device.destroy();
                    }
                    if let Some(seat) = &state.seat {
                        state.primary_selection_device = Some(mgr.get_device(seat, qh, ()));
                    }
                    state.primary_mgr_global_name = Some(name);
                    state.primary_selection_manager = Some(mgr);
                }
                "zxdg_decoration_manager_v1" => {
                    state.decoration_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state.seat_global_name == Some(name) {
                    state.seat_global_name = None;
                    state.active_repeat = None;
                    state.pointer_inside = false;
                    state.scroll_accumulator_y = 0.0;
                    state.last_input_serial = 0;
                    state.pointer_enter_serial = 0;
                    state.pointer_button_serial = 0;
                    if let Some(pointer) = state.pointer.take() {
                        pointer.release();
                    }
                    if let Some(keyboard) = state.keyboard.take() {
                        keyboard.release();
                    }
                    if let Some(data_device) = state.data_device.take()
                        && data_device.version() >= 2
                    {
                        data_device.release();
                    }
                    if let Some(primary_device) = state.primary_selection_device.take() {
                        primary_device.destroy();
                    }
                    if let Some(seat) = state.seat.take()
                        && seat.version() >= 5
                    {
                        seat.release();
                    }
                    state.reset_clipboard_offers();
                    state.reset_primary_offers();
                } else if state.data_device_mgr_global_name == Some(name) {
                    state.data_device_mgr_global_name = None;
                    state.data_device_manager = None;
                    if let Some(data_device) = state.data_device.take()
                        && data_device.version() >= 2
                    {
                        data_device.release();
                    }
                    state.reset_clipboard_offers();
                } else if state.primary_mgr_global_name == Some(name) {
                    state.primary_mgr_global_name = None;
                    state.primary_selection_manager = None;
                    if let Some(primary_device) = state.primary_selection_device.take() {
                        primary_device.destroy();
                    }
                    state.reset_primary_offers();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_buffer::Event::Release => {
                state.buffer_pool.release(buffer);
                if state.has_deferred_frame {
                    state.has_deferred_frame = false;
                    state.events.push_back(PlatformEvent::RedrawRequested);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_callback_pending = false;
            state.frame_callback_sent_at = None;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WaylandState {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                let w = if width > 0 { width as u32 } else { state.width };
                let h = if height > 0 {
                    height as u32
                } else {
                    state.height
                };
                state.is_maximized = states.chunks_exact(4).any(|c| {
                    u32::from_ne_bytes(c.try_into().unwrap_or([0; 4]))
                        == xdg_toplevel::State::Maximized as u32
                });
                if w != state.width || h != state.height {
                    state.width = w;
                    state.height = h;
                    if let Some(PlatformEvent::Resized { width, height }) = state.events.back_mut()
                    {
                        *width = w;
                        *height = h;
                    } else {
                        state.events.push_back(PlatformEvent::Resized {
                            width: w,
                            height: h,
                        });
                    }
                }
            }
            xdg_toplevel::Event::Close => {
                state.events.push_back(PlatformEvent::CloseRequested);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: wayland_client::WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            } else if let Some(pointer) = state.pointer.take() {
                if wayland_client::Proxy::version(&pointer) >= 3 {
                    pointer.release();
                }
            }

            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(keyboard) = state.keyboard.take() {
                state.active_repeat = None;
                state.last_input_serial = 0;
                if wayland_client::Proxy::version(&keyboard) >= 3 {
                    keyboard.release();
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_enter_serial = serial;
                state.pointer_inside = true;
                state.mouse_x = surface_x;
                state.mouse_y = surface_y;
                if let Some(cm) = &mut state.cursor_manager {
                    if state.cursor_visible {
                        cm.apply_cursor(serial, state.current_cursor, pointer);
                    } else {
                        cm.hide_cursor(serial, pointer);
                    }
                }
                if let Some(PlatformEvent::CursorMoved { x, y }) = state.events.back_mut() {
                    *x = surface_x;
                    *y = surface_y;
                } else {
                    state.events.push_back(PlatformEvent::CursorMoved {
                        x: surface_x,
                        y: surface_y,
                    });
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_inside = false;
                state.scroll_accumulator_y = 0.0;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.mouse_x = surface_x;
                state.mouse_y = surface_y;
                if let Some(PlatformEvent::CursorMoved { x, y }) = state.events.back_mut() {
                    *x = surface_x;
                    *y = surface_y;
                } else {
                    state.events.push_back(PlatformEvent::CursorMoved {
                        x: surface_x,
                        y: surface_y,
                    });
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: btn_state,
                ..
            } => {
                let is_pressed = matches!(
                    btn_state,
                    wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed)
                );
                if is_pressed {
                    state.pointer_button_serial = serial;
                    // Keep the press/implicit-grab serial for wl_data_device::set_selection;
                    // release serials are rejected by several Wayland compositors on mouse-drag copy.
                    state.last_input_serial = serial;
                } else if state.last_input_serial == 0 {
                    state.last_input_serial = serial;
                }
                if let Some(PlatformEvent::CursorMoved { x, y }) = state.events.back_mut() {
                    *x = state.mouse_x;
                    *y = state.mouse_y;
                } else {
                    state.events.push_back(PlatformEvent::CursorMoved {
                        x: state.mouse_x,
                        y: state.mouse_y,
                    });
                }
                let s = match btn_state {
                    wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed) => {
                        ElementState::Pressed
                    }
                    _ => ElementState::Released,
                };
                let b = match button {
                    0x110 => MouseButton::Left,
                    0x111 => MouseButton::Right,
                    0x112 => MouseButton::Middle,
                    other => MouseButton::Other(other as u16),
                };
                state.events.push_back(PlatformEvent::MouseInput {
                    state: s,
                    button: b,
                });
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if let wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll) = axis {
                    if !value.is_finite() {
                        return;
                    }
                    if !state.scroll_accumulator_y.is_finite()
                        || (state.scroll_accumulator_y > 0.0 && value < 0.0)
                        || (state.scroll_accumulator_y < 0.0 && value > 0.0)
                    {
                        state.scroll_accumulator_y = 0.0;
                    }
                    state.scroll_accumulator_y += value;
                    const THRESHOLD: f64 = 10.0;
                    const MAX_AXIS_STEPS: i32 = 100;
                    let raw_steps = (state.scroll_accumulator_y / THRESHOLD).trunc();
                    let steps =
                        raw_steps.clamp(-(MAX_AXIS_STEPS as f64), MAX_AXIS_STEPS as f64) as i32;
                    if steps != 0 {
                        state.scroll_accumulator_y -= (steps as f64) * THRESHOLD;
                        if state.scroll_accumulator_y.abs() >= THRESHOLD * (MAX_AXIS_STEPS as f64) {
                            state.scroll_accumulator_y = 0.0;
                        }
                        let delta = if steps > 0 { -1.0 } else { 1.0 };
                        for _ in 0..steps.abs() {
                            state
                                .events
                                .push_back(PlatformEvent::MouseWheel { delta_y: delta });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if matches!(
                    format,
                    wayland_client::WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)
                ) {
                    state.xkb_handler.update_keymap(&fd, size);
                }
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                if serial != 0 {
                    state.last_input_serial = serial;
                }
                state.events.push_back(PlatformEvent::Focused(true));
            }
            wl_keyboard::Event::Leave { .. } => {
                state.active_repeat = None;
                let prev_mods = state.modifiers;
                state.modifiers = ModifiersState::empty();
                if state.modifiers != prev_mods {
                    state
                        .events
                        .push_back(PlatformEvent::ModifiersChanged(state.modifiers));
                }
                state.events.push_back(PlatformEvent::Focused(false));
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: key_state,
                ..
            } => {
                let is_pressed = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed)
                );
                if is_pressed || state.last_input_serial == 0 {
                    state.last_input_serial = serial;
                }
                let (k, text, repeats, mods) =
                    state.xkb_handler.translate_key(key, state.modifiers);
                if is_pressed {
                    let prev_mods = state.modifiers;
                    state.modifiers = mods;
                    if state.modifiers != prev_mods {
                        state
                            .events
                            .push_back(PlatformEvent::ModifiersChanged(state.modifiers));
                    }
                }
                if let Some(k) = k {
                    if is_pressed {
                        state.events.push_back(PlatformEvent::KeyPressed {
                            key: k.clone(),
                            text: text.clone(),
                            modifiers: state.modifiers,
                        });

                        if repeats {
                            if let Some(cfg) = state.repeat_config {
                                let delay =
                                    Duration::from_millis(cfg.delay.clamp(1, 60_000) as u64);
                                let interval = repeat_interval_from_rate(cfg.rate);
                                let now = Instant::now();
                                state.active_repeat = Some(ActiveKeyRepeat {
                                    scancode: key,
                                    key: k,
                                    text,
                                    modifiers: state.modifiers,
                                    next_deadline: now + delay,
                                    interval,
                                });
                            }
                        } else {
                            state.active_repeat = None;
                        }
                    } else {
                        if let Some(active) = &state.active_repeat
                            && active.scancode == key
                        {
                            state.active_repeat = None;
                        }
                        state.events.push_back(PlatformEvent::KeyReleased {
                            key: k,
                            modifiers: state.modifiers,
                        });
                    }
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let prev_mods = state.modifiers;
                state.modifiers = state.xkb_handler.update_modifiers(
                    mods_depressed,
                    mods_latched,
                    mods_locked,
                    group,
                );
                if let Some(repeat) = &mut state.active_repeat {
                    repeat.modifiers = state.modifiers;
                }
                if state.modifiers != prev_mods {
                    state
                        .events
                        .push_back(PlatformEvent::ModifiersChanged(state.modifiers));
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                if rate > 0 && delay > 0 {
                    let effective_rate = state
                        .repeat_rate_override
                        .unwrap_or(rate)
                        .clamp(1, 1000);
                    let effective_delay = state
                        .repeat_delay_override
                        .unwrap_or(delay)
                        .clamp(1, 60_000);
                    state.repeat_config = Some(KeyRepeatConfig {
                        rate: effective_rate,
                        delay: effective_delay,
                    });
                } else if state.repeat_rate_override.is_some()
                    || state.repeat_delay_override.is_some()
                {
                    state.repeat_config = Some(KeyRepeatConfig {
                        rate: state.repeat_rate_override.unwrap_or(25).clamp(1, 1000),
                        delay: state.repeat_delay_override.unwrap_or(400).clamp(1, 60_000),
                    });
                } else {
                    state.repeat_config = None;
                    state.active_repeat = None;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        _: zxdg_decoration_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            log::debug!("Wayland window decoration mode: {:?}", mode);
            match mode {
                wayland_client::WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide) => {
                    state.use_csd = false;
                    log::info!("Wayland compositor provides server-side decorations");
                }
                _ => {
                    state.use_csd = true;
                    log::info!("Wayland compositor requires client-side decorations (CSD)");
                }
            }
        }
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_data_device_manager::WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl WaylandState {
    fn update_dnd_offer_acceptance(&mut self) {
        self.dnd_selected_mime = clipboard::preferred_dnd_mime(&self.dnd_mime_types);
        if let Some(offer) = &self.current_dnd_offer {
            offer.accept(self.dnd_enter_serial, self.dnd_selected_mime.clone());
            if offer.version() >= 3 {
                let action = if self.dnd_selected_mime.is_some() {
                    wl_data_device_manager::DndAction::Copy
                } else {
                    wl_data_device_manager::DndAction::None
                };
                offer.set_actions(action, action);
            }
        }
    }

    fn reset_dnd_offer(&mut self) {
        self.dnd_mime_types.clear();
        self.dnd_selected_mime = None;
        self.dnd_enter_serial = 0;
        if let Some(old_dnd) = self.current_dnd_offer.take() {
            old_dnd.destroy();
        }
    }

    fn reset_clipboard_offers(&mut self) {
        self.reset_dnd_offer();
        self.awaiting_self_selection_acks = 0;
        if let Some(offer) = self.current_selection_offer.take() {
            offer.destroy();
        }
        if let Some(offer) = self.pending_offer.take() {
            offer.destroy();
        }
        self.pending_mime_types.clear();
        if let Some(source) = self.current_data_source.take() {
            source.destroy();
        }
        if let Ok(mut lock) = self.active_offer.write() {
            *lock = None;
        }
        if let Ok(mut lock) = self.active_mime_types.write() {
            lock.clear();
        }
        self.clear_cached_clipboard();
    }

    fn reset_primary_offers(&mut self) {
        self.awaiting_self_primary_acks = 0;
        if let Some(offer) = self.current_primary_offer.take() {
            offer.destroy();
        }
        if let Some(offer) = self.pending_primary_offer.take() {
            offer.destroy();
        }
        self.pending_primary_mime_types.clear();
        if let Some(source) = self.current_primary_source.take() {
            source.destroy();
        }
        if let Ok(mut lock) = self.active_primary_offer.write() {
            *lock = None;
        }
        if let Ok(mut lock) = self.active_primary_mime_types.write() {
            lock.clear();
        }
        self.clear_cached_primary();
    }

    fn clear_cached_clipboard(&mut self) {
        self.owns_clipboard.store(false, Ordering::Release);
        if let Ok(mut lock) = self.clipboard_text.write() {
            *lock = Arc::new(String::new());
        }
        crate::clipboard::clipboard::clear_internal_clipboard();
    }

    fn clear_cached_primary(&mut self) {
        self.owns_primary.store(false, Ordering::Release);
        if let Ok(mut lock) = self.primary_text.write() {
            *lock = Arc::new(String::new());
        }
        crate::clipboard::clipboard::clear_internal_primary();
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                if let Some(old) = state.pending_offer.take() {
                    if state.current_selection_offer.as_ref() != Some(&old)
                        && state.current_dnd_offer.as_ref() != Some(&old)
                    {
                        old.destroy();
                    }
                }
                state.pending_offer = Some(id);
                state.pending_mime_types.clear();
            }
            wl_data_device::Event::Selection { id } => {
                let prev_offer = state.current_selection_offer.take();
                let is_same_offer = prev_offer.as_ref().is_some_and(|p| id.as_ref() == Some(p));
                if let Some(old_offer) = prev_offer
                    && !is_same_offer
                {
                    old_offer.destroy();
                }
                if let Some(ref sel_id) = id {
                    if state.pending_offer.as_ref() == Some(sel_id) {
                        state.pending_offer = None;
                        if let Ok(mut lock) = state.active_mime_types.write() {
                            *lock = std::mem::take(&mut state.pending_mime_types);
                        }
                    } else if !is_same_offer
                        && let Ok(mut lock) = state.active_mime_types.write()
                    {
                        lock.clear();
                    }
                    if let Ok(mut lock) = state.active_offer.write() {
                        *lock = Some(sel_id.clone());
                    }
                    let is_self_ack = if state.awaiting_self_selection_acks > 0 {
                        state.awaiting_self_selection_acks -= 1;
                        true
                    } else {
                        false
                    };
                    if is_self_ack {
                        state.owns_clipboard.store(true, Ordering::Release);
                    } else {
                        state.clear_cached_clipboard();
                    }
                } else {
                    state.awaiting_self_selection_acks = 0;
                    if let Ok(mut lock) = state.active_offer.write() {
                        *lock = None;
                    }
                    if let Ok(mut lock) = state.active_mime_types.write() {
                        lock.clear();
                    }
                    state.clear_cached_clipboard();
                }
                state.current_selection_offer = id;
            }
            wl_data_device::Event::Enter {
                serial, x, y, id, ..
            } => {
                state.reset_dnd_offer();
                state.dnd_enter_serial = serial;
                state.dnd_x = x;
                state.dnd_y = y;
                if let Some(dnd_offer) = id {
                    if state.pending_offer.as_ref() == Some(&dnd_offer) {
                        state.pending_offer = None;
                        state.dnd_mime_types = std::mem::take(&mut state.pending_mime_types);
                    }
                    state.current_dnd_offer = Some(dnd_offer);
                    state.update_dnd_offer_acceptance();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                state.dnd_x = x;
                state.dnd_y = y;
                state.update_dnd_offer_acceptance();
            }
            wl_data_device::Event::Leave => {
                state.reset_dnd_offer();
            }
            wl_data_device::Event::Drop => {
                let dnd_offer = state.current_dnd_offer.take();
                let selected_mime = state.dnd_selected_mime.take();
                let drop_x = state.dnd_x;
                let drop_y = state.dnd_y;
                state.dnd_mime_types.clear();
                state.dnd_enter_serial = 0;

                if let Some(offer) = dnd_offer {
                    if let Some(mime) = selected_mime {
                        match clipboard::create_nonblocking_pipe() {
                            Ok((read_fd, write_fd)) => {
                                use std::os::fd::AsFd;
                                offer.receive(mime.clone(), write_fd.as_fd());
                                drop(write_fd);
                                let _ = conn.flush();
                                if let Some(prev) = state.pending_dnd_read.take() {
                                    prev.offer.destroy();
                                }
                                state.pending_dnd_read = Some(PendingDndRead {
                                    offer,
                                    read_fd,
                                    mime,
                                    x: drop_x,
                                    y: drop_y,
                                    deadline: Instant::now() + Duration::from_millis(1000),
                                    data: Vec::new(),
                                });
                            }
                            Err(err) => {
                                log::warn!("Wayland DnD pipe creation failed: {}", err);
                                offer.destroy();
                            }
                        }
                    } else {
                        offer.destroy();
                    }
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, wl_data_device::WlDataDevice, [
        0 => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_source::WlDataSource, Arc<String>> for WaylandState {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        text: &Arc<String>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type: _, fd } => {
                clipboard::write_selection_pipe_nonblocking(fd, Arc::clone(text));
            }
            wl_data_source::Event::Cancelled => {
                if state.current_data_source.as_ref() == Some(source) {
                    state.current_data_source = None;
                    state.awaiting_self_selection_acks = 0;
                    state.clear_cached_clipboard();
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            if state.pending_offer.as_ref() == Some(offer) {
                state.pending_mime_types.push(mime_type);
            } else if state.current_selection_offer.as_ref() == Some(offer) {
                if let Ok(mut lock) = state.active_mime_types.write() {
                    lock.push(mime_type);
                }
            } else if state.current_dnd_offer.as_ref() == Some(offer) {
                state.dnd_mime_types.push(mime_type);
                state.update_dnd_offer_acceptance();
            }
        }
    }
}

impl Dispatch<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1, ()>
    for WaylandState
{
    fn event(
        _: &mut Self,
        _: &zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
        _: zwp_primary_selection_device_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => {
                if let Some(old) = state.pending_primary_offer.take()
                    && state.current_primary_offer.as_ref() != Some(&old)
                {
                    old.destroy();
                }
                state.pending_primary_offer = Some(offer);
                state.pending_primary_mime_types.clear();
            }
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                let prev_offer = state.current_primary_offer.take();
                let is_same_offer = prev_offer.as_ref().is_some_and(|p| id.as_ref() == Some(p));
                if let Some(old_offer) = prev_offer
                    && !is_same_offer
                {
                    old_offer.destroy();
                }
                if let Some(ref sel_id) = id {
                    if state.pending_primary_offer.as_ref() == Some(sel_id) {
                        state.pending_primary_offer = None;
                        if let Ok(mut lock) = state.active_primary_mime_types.write() {
                            *lock = std::mem::take(&mut state.pending_primary_mime_types);
                        }
                    } else if !is_same_offer
                        && let Ok(mut lock) = state.active_primary_mime_types.write()
                    {
                        lock.clear();
                    }
                    if let Ok(mut lock) = state.active_primary_offer.write() {
                        *lock = Some(sel_id.clone());
                    }
                    let is_self_ack = if state.awaiting_self_primary_acks > 0 {
                        state.awaiting_self_primary_acks -= 1;
                        true
                    } else {
                        false
                    };
                    if is_self_ack {
                        state.owns_primary.store(true, Ordering::Release);
                    } else {
                        state.clear_cached_primary();
                    }
                } else {
                    state.awaiting_self_primary_acks = 0;
                    if let Ok(mut lock) = state.active_primary_offer.write() {
                        *lock = None;
                    }
                    if let Ok(mut lock) = state.active_primary_mime_types.write() {
                        lock.clear();
                    }
                    state.clear_cached_primary();
                }
                state.current_primary_offer = id;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandState,
        zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        [
            0 => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()),
        ]
    );
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, Arc<String>>
    for WaylandState
{
    fn event(
        state: &mut Self,
        source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        text: &Arc<String>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { mime_type: _, fd } => {
                clipboard::write_selection_pipe_nonblocking(fd, Arc::clone(text));
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                if state.current_primary_source.as_ref() == Some(source) {
                    state.current_primary_source = None;
                    state.awaiting_self_primary_acks = 0;
                    state.clear_cached_primary();
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            if state.pending_primary_offer.as_ref() == Some(offer) {
                state.pending_primary_mime_types.push(mime_type);
            } else if state.current_primary_offer.as_ref() == Some(offer) {
                if let Ok(mut lock) = state.active_primary_mime_types.write() {
                    lock.push(mime_type);
                }
            }
        }
    }
}

#[inline]
fn repeat_interval_from_rate(rate_cps: i32) -> Duration {
    let clamped = rate_cps.clamp(1, 1000) as u64;
    Duration::from_micros((1_000_000 / clamped).max(1000))
}

impl WaylandState {
    /// Non-blockingly drains any active DnD offer pipe without stalling `Dispatch`.
    /// Returns `true` if `offer.finish()` / `offer.destroy()` was sent and connection should flush.
    fn poll_pending_dnd_read(&mut self) -> bool {
        let Some(mut pending) = self.pending_dnd_read.take() else {
            return false;
        };

        use std::os::fd::AsRawFd;
        let max_bytes = crate::clipboard::clipboard::MAX_CLIPBOARD_BYTES;
        let mut buf = [0u8; 8192];
        let mut finished = false;
        let mut succeeded = false;

        loop {
            let remaining = max_bytes.saturating_add(1).saturating_sub(pending.data.len());
            if remaining == 0 {
                log::warn!("Wayland DnD drop payload exceeded MAX_CLIPBOARD_BYTES");
                finished = true;
                break;
            }
            let to_read = buf.len().min(remaining);
            let n = unsafe {
                libc::read(
                    pending.read_fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    to_read,
                )
            };
            if n > 0 {
                let n = n as usize;
                if pending.data.len().saturating_add(n) > max_bytes {
                    log::warn!("Wayland DnD drop payload exceeded MAX_CLIPBOARD_BYTES");
                    finished = true;
                    break;
                }
                pending.data.extend_from_slice(&buf[..n]);
            } else if n == 0 {
                finished = true;
                succeeded = true;
                break;
            } else {
                let err = std::io::Error::last_os_error();
                match err.kind() {
                    std::io::ErrorKind::Interrupted => continue,
                    std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= pending.deadline {
                            log::warn!("Wayland DnD drop read timed out");
                            finished = true;
                        }
                        break;
                    }
                    _ => {
                        log::warn!("Wayland DnD drop read error: {}", err);
                        finished = true;
                        break;
                    }
                }
            }
        }

        if !finished {
            self.pending_dnd_read = Some(pending);
            return false;
        }

        let mut accept_finish = false;
        if succeeded && !pending.data.is_empty() {
            match clipboard::decode_offer_bytes(&pending.mime, pending.data) {
                Ok(payload) if !payload.is_empty() => {
                    accept_finish = true;
                    if pending.mime.eq_ignore_ascii_case("text/uri-list") {
                        let paths = crate::clipboard::clipboard::parse_uri_list(&payload);
                        if !paths.is_empty() {
                            self.events.push_back(PlatformEvent::FilesDropped {
                                paths,
                                x: pending.x,
                                y: pending.y,
                            });
                        }
                    } else {
                        self.events.push_back(PlatformEvent::TextDropped {
                            text: payload,
                            x: pending.x,
                            y: pending.y,
                        });
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    log::warn!("Wayland DnD drop decode failed: {}", err);
                }
            }
        }

        if accept_finish && wayland_client::Proxy::version(&pending.offer) >= 3 {
            pending.offer.finish();
        }
        pending.offer.destroy();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repeat_interval_from_rate_never_zero() {
        assert_eq!(
            repeat_interval_from_rate(i32::MAX),
            Duration::from_micros(1000)
        );
        assert_eq!(
            repeat_interval_from_rate(2_000_000),
            Duration::from_micros(1000)
        );
        assert_eq!(repeat_interval_from_rate(0), Duration::from_secs(1));
        assert_eq!(repeat_interval_from_rate(-5), Duration::from_secs(1));
        assert_eq!(repeat_interval_from_rate(25), Duration::from_millis(40));
    }
}
