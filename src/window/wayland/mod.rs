pub mod clipboard;
pub mod cursor;
pub mod keyboard;
pub mod seat;
pub mod shm;

use super::event::{CursorIcon, ElementState, Key, ModifiersState, MouseButton, PlatformEvent};
use crate::platform::{CANONICAL_APP_ID, CANONICAL_WM_CLASS_INSTANCE};
use crate::window::WindowResizeEdge;
use clipboard::OwnSelection;
use keyboard::{ActiveKeyRepeat, ComposeOutcome, KeyRepeatConfig, XkbHandler};
use seat::{SeatState, destroy_data_source, destroy_primary_source, release_data_device};
use shm::WaylandBufferPool;
use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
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

#[derive(Debug, Default, Clone)]
pub struct PointerScrollState {
    pub accumulator_y: f64,
    pub pending_axis_y: f64,
    pub pending_v120_y: i32,
    pub pending_discrete_y: i32,
    pub pending_stop_y: bool,
    pub axis_source_wheel: Option<bool>,
}

impl PointerScrollState {
    const MAX_AXIS_STEPS: i32 = 100;
    const CONTINUOUS_THRESHOLD: f64 = 15.0;
    const MAX_TOUCHPAD_DELTA_PX: f64 = 2000.0;

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn on_axis(&mut self, value: f64) {
        if value.is_finite() {
            self.pending_axis_y += value;
        }
    }

    pub fn on_discrete(&mut self, discrete: i32) {
        self.pending_discrete_y = self.pending_discrete_y.saturating_add(discrete);
    }

    pub fn on_value120(&mut self, value120: i32) {
        self.pending_v120_y = self.pending_v120_y.saturating_add(value120);
    }

    pub fn on_axis_source_wheel(&mut self, is_wheel: bool) {
        self.axis_source_wheel = Some(is_wheel);
    }

    pub fn on_axis_stop(&mut self) {
        self.pending_stop_y = true;
    }

    /// Flushes accumulated vertical scroll events for the current pointer frame,
    /// preserving sub-pixel continuous deltas for touchpads while keeping
    /// discrete/high-res mouse wheel events quantized by notch.
    pub fn flush_events(&mut self) -> smallvec::SmallVec<[PlatformEvent; 4]> {
        let mut out = smallvec::SmallVec::new();
        let is_discrete_or_wheel = self.pending_v120_y != 0
            || self.pending_discrete_y != 0
            || self.axis_source_wheel == Some(true);

        if is_discrete_or_wheel {
            let (steps, delta_y) = self.flush_frame();
            for _ in 0..steps {
                out.push(PlatformEvent::MouseWheel { delta_y });
            }
        } else {
            let pending_axis = self.pending_axis_y;
            let pending_stop = self.pending_stop_y;
            self.pending_axis_y = 0.0;
            self.pending_v120_y = 0;
            self.pending_discrete_y = 0;
            self.pending_stop_y = false;
            self.accumulator_y = 0.0;
            self.axis_source_wheel = None;

            if pending_axis != 0.0 && pending_axis.is_finite() {
                let delta_px = (-pending_axis)
                    .clamp(-Self::MAX_TOUCHPAD_DELTA_PX, Self::MAX_TOUCHPAD_DELTA_PX)
                    as f32;
                if delta_px != 0.0 {
                    out.push(PlatformEvent::TouchpadScroll { delta_px });
                }
            }
            if pending_stop {
                self.accumulator_y = 0.0;
            }
        }
        out
    }

    /// Flushes accumulated vertical scroll events for the current pointer frame.
    /// Returns `(steps, delta_y)` where `steps` is in `0..=MAX_AXIS_STEPS` and
    /// `delta_y` is `+1.0` (scroll up) or `-1.0` (scroll down).
    pub fn flush_frame(&mut self) -> (i32, f32) {
        let pending_axis = self.pending_axis_y;
        let pending_v120 = self.pending_v120_y;
        let pending_discrete = self.pending_discrete_y;
        let pending_stop = self.pending_stop_y;

        self.pending_axis_y = 0.0;
        self.pending_v120_y = 0;
        self.pending_discrete_y = 0;
        self.pending_stop_y = false;
        self.axis_source_wheel = None;

        let (steps, delta_y) = if pending_v120 != 0 {
            self.consume_notches((pending_v120 as f64) / 120.0)
        } else if pending_discrete != 0 {
            self.accumulator_y = 0.0;
            let steps = pending_discrete
                .unsigned_abs()
                .min(Self::MAX_AXIS_STEPS as u32) as i32;
            let delta = if pending_discrete > 0 { -1.0 } else { 1.0 };
            (steps, delta)
        } else if pending_axis != 0.0 {
            self.consume_notches(pending_axis / Self::CONTINUOUS_THRESHOLD)
        } else {
            (0, 0.0)
        };

        if pending_stop {
            self.accumulator_y = 0.0;
        }

        (steps, delta_y)
    }

    fn consume_notches(&mut self, notches: f64) -> (i32, f32) {
        if !notches.is_finite() {
            return (0, 0.0);
        }
        if !self.accumulator_y.is_finite()
            || (self.accumulator_y > 0.0 && notches < 0.0)
            || (self.accumulator_y < 0.0 && notches > 0.0)
        {
            self.accumulator_y = 0.0;
        }
        self.accumulator_y += notches;
        let raw_steps = self.accumulator_y.trunc();
        let clamped =
            raw_steps.clamp(-(Self::MAX_AXIS_STEPS as f64), Self::MAX_AXIS_STEPS as f64) as i32;
        if clamped != 0 {
            self.accumulator_y -= clamped as f64;
            if self.accumulator_y.abs() >= Self::MAX_AXIS_STEPS as f64 {
                self.accumulator_y = 0.0;
            }
            let delta = if clamped > 0 { -1.0 } else { 1.0 };
            (clamped.abs(), delta)
        } else {
            (0, 0.0)
        }
    }
}

pub struct WaylandState {
    pub running: bool,
    pub compositor: Option<wl_compositor::WlCompositor>,
    pub shm: Option<wl_shm::WlShm>,
    pub wm_base: Option<xdg_wm_base::XdgWmBase>,
    /// The seat used last. Its devices, serials and selections are in this struct's own fields.
    pub seat: Option<wl_seat::WlSeat>,
    /// All other seats, see [`seat`].
    pub inactive_seats: Vec<SeatState>,
    pub seat_global_name: Option<u32>,
    pub data_device_mgr_global_name: Option<u32>,
    pub primary_mgr_global_name: Option<u32>,
    pub cursor_shape_mgr_global_name: Option<u32>,
    pub surface: Option<wl_surface::WlSurface>,
    pub xdg_surface: Option<xdg_surface::XdgSurface>,
    pub xdg_toplevel: Option<xdg_toplevel::XdgToplevel>,
    pub decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    pub toplevel_decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    pub use_csd: bool,
    pub csd_height: u32,
    pub csd_corner_radius: u32,
    pub shadow_spec: crate::window::csd::CsdShadowSpec,
    pub window_state: crate::window::csd::CsdWindowState,
    pub applied_window_geometry: Option<(i32, i32, i32, i32)>,
    pub applied_input_region: Option<Option<(i32, i32, i32, i32)>>,
    pub shadow_gen: u64,
    pub last_shadow_key: Option<(u32, u32, bool, u32, crate::window::csd::CsdShadowSpec, ShadowMargin)>,
    pub buffer_shadow_gen: std::collections::HashMap<wayland_client::backend::ObjectId, u64>,
    pub pointer_enter_serial: u32,
    pub pointer_button_serial: u32,
    pub pointer: Option<wl_pointer::WlPointer>,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub keyboard_focused: bool,
    pub xkb_handler: XkbHandler,
    pub repeat_config: Option<KeyRepeatConfig>,
    pub repeat_rate_override: Option<i32>,
    pub repeat_delay_override: Option<i32>,
    pub active_repeat: Option<ActiveKeyRepeat>,
    pub buffer_pool: WaylandBufferPool,
    pub has_deferred_frame: bool,
    pub deferred_damage: Option<crate::window::DamageRect>,
    pub frame_callback: Option<wl_callback::WlCallback>,
    pub frame_callback_pending: bool,
    pub frame_callback_sent_at: Option<Instant>,
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f64,
    pub has_fractional_scale_event: bool,
    pub fractional_scale_manager: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub fractional_scale_mgr_global_name: Option<u32>,
    pub fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    pub viewporter: Option<wp_viewporter::WpViewporter>,
    pub viewporter_global_name: Option<u32>,
    pub viewport: Option<wp_viewport::WpViewport>,
    pub applied_viewport_dest: Option<(i32, i32)>,
    pub applied_buffer_scale: i32,
    pub opacity: f32,
    pub applied_opaque_region: Option<(u32, u32, bool)>,
    pub configured: bool,
    /// Set once the compositor has announced its globals.
    pub globals_received: bool,
    pub events: VecDeque<PlatformEvent>,
    pub modifiers: ModifiersState,
    pub mouse_x: f64,
    pub mouse_y: f64,
    pub is_maximized: bool,
    pub cursor_shape_manager: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    pub cursor_shape_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    pub cursor_manager: Option<cursor::WaylandCursorManager>,
    pub current_cursor: CursorIcon,
    pub last_applied_cursor: Option<CursorIcon>,
    pub last_applied_cursor_serial: u32,
    pub cursor_visible: bool,
    pub pointer_inside: bool,
    pub scroll_accumulator_y: f64,
    pub scroll_state: PointerScrollState,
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

/// Transparent drop-shadow margin (in pixels) added around floating CSD Wayland surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct ShadowMargin {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

impl ShadowMargin {
    pub const NONE: Self = Self {
        top: 0,
        right: 0,
        bottom: 0,
        left: 0,
    };

    #[inline]
    pub fn is_zero(self) -> bool {
        self.top == 0 && self.right == 0 && self.bottom == 0 && self.left == 0
    }
}

#[inline]
pub fn logical_to_phys_pointer(
    surface_x: f64,
    surface_y: f64,
    logical_margin: ShadowMargin,
    scale_factor: f64,
) -> (f64, f64) {
    let lx = surface_x - logical_margin.left as f64;
    let ly = surface_y - logical_margin.top as f64;
    (lx * scale_factor, ly * scale_factor)
}

#[inline]
pub fn phys_to_logical_menu(
    phys_x: i32,
    phys_y: i32,
    logical_margin: ShadowMargin,
    scale_factor: f64,
) -> (i32, i32) {
    let s = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let lx = (phys_x as f64 / s).round() as i32 + logical_margin.left as i32;
    let ly = (phys_y as f64 / s).round() as i32 + logical_margin.top as i32;
    (lx, ly)
}

/// Computes signed distance from `(px, py)` to a rectangle with rounded top corners
/// and square bottom corners. Negative = inside, positive = outside.
#[inline]
fn signed_dist_rounded_top_rect(
    px: f32,
    py: f32,
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
    radius: f32,
) -> f32 {
    let r = radius.max(0.0).min(rw * 0.5).min(rh * 0.5);
    // Top corners are rounded; bottom corners are square.
    if py < ry + r {
        let qx = if px < rx + r {
            (rx + r) - px
        } else if px > rx + rw - r {
            px - (rx + rw - r)
        } else {
            0.0
        };
        let qy = (ry + r) - py;
        if qx > 0.0 {
            qx.hypot(qy) - r
        } else {
            qy - r
        }
    } else {
        let dx = if px < rx {
            rx - px
        } else if px > rx + rw {
            px - (rx + rw)
        } else {
            0.0
        };
        let dy = if py > ry + rh { py - (ry + rh) } else { 0.0 };
        if dx > 0.0 || dy > 0.0 {
            dx.hypot(dy)
        } else {
            -(px - rx).min(rx + rw - px).min(py - ry).min(ry + rh - py)
        }
    }
}

/// Computes premultiplied ARGB black shadow pixel for a given outer distance and layer spec.
#[inline]
fn shadow_pixel(dist: f32, layer: crate::window::csd::CsdShadowLayer) -> u32 {
    let peak_alpha = layer.peak_alpha as f32;
    let blur = (layer.blur_tenths as f32 / 10.0).max(1.0);
    let rim_alpha = layer.rim_alpha as f32;
    let eff_d = dist - layer.spread.max(0) as f32;
    let a = if eff_d <= 0.0 {
        peak_alpha
    } else if eff_d <= 1.0 {
        let t = eff_d / blur;
        (peak_alpha * (-3.2 * t * t).exp()).max(rim_alpha)
    } else if eff_d < blur * 1.4 {
        let t = eff_d / blur;
        peak_alpha * (-3.2 * t * t).exp()
    } else {
        0.0
    };
    let a_u8 = a.round().clamp(0.0, 255.0) as u32;
    a_u8 << 24
}

/// Porter-Duff `SRC OVER DST` for premultiplied ARGB8888 pixels.
#[inline]
fn composite_premul_over(src: u32, dst: u32) -> u32 {
    let sa = (src >> 24) & 0xFF;
    if sa == 0xFF {
        return src;
    }
    if sa == 0 {
        return dst;
    }
    let inv_sa = 255 - sa;
    let da = (dst >> 24) & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    let sr = (src >> 16) & 0xFF;
    let sg = (src >> 8) & 0xFF;
    let sb = src & 0xFF;
    let out_a = (sa + (da * inv_sa + 127) / 255).min(255);
    let out_r = (sr + (dr * inv_sa + 127) / 255).min(255);
    let out_g = (sg + (dg * inv_sa + 127) / 255).min(255);
    let out_b = (sb + (db * inv_sa + 127) / 255).min(255);
    (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b
}

/// Renders the soft CSD drop shadow into the margin and behind top rounded corners
/// of a Wayland ARGB8888 SHM buffer.
fn render_shadow_ring(
    dest: &mut [u32],
    buf_w: u32,
    buf_h: u32,
    win_w: u32,
    win_h: u32,
    margin: ShadowMargin,
    corner_radius: f32,
    layer: crate::window::csd::CsdShadowLayer,
) {
    let stride = buf_w as usize;
    let rx = margin.left as f32;
    let ry = margin.top as f32;
    let rw = win_w as f32;
    let rh = win_h as f32;
    let offset_x = layer.offset_x as f32;
    let offset_y = layer.offset_y as f32;

    let top_end = margin
        .top
        .saturating_add(corner_radius.max(0.0).ceil() as u32)
        .min(buf_h);
    let bot_start = margin.top.saturating_add(win_h).min(buf_h);
    let left_end = margin.left.min(buf_w);
    let right_start = margin.left.saturating_add(win_w).min(buf_w);

    for by in 0..buf_h {
        let row_off = by as usize * stride;
        let py = by as f32 + 0.5 - offset_y;
        let in_full_row = by < top_end || by >= bot_start;
        if in_full_row {
            for bx in 0..buf_w {
                let px = bx as f32 + 0.5 - offset_x;
                let dist = signed_dist_rounded_top_rect(px, py, rx, ry, rw, rh, corner_radius);
                let idx = row_off + bx as usize;
                if idx < dest.len() {
                    dest[idx] = shadow_pixel(dist, layer);
                }
            }
        } else {
            for bx in 0..left_end {
                let px = bx as f32 + 0.5 - offset_x;
                let dist = signed_dist_rounded_top_rect(px, py, rx, ry, rw, rh, corner_radius);
                let idx = row_off + bx as usize;
                if idx < dest.len() {
                    dest[idx] = shadow_pixel(dist, layer);
                }
            }
            for bx in right_start..buf_w {
                let px = bx as f32 + 0.5 - offset_x;
                let dist = signed_dist_rounded_top_rect(px, py, rx, ry, rw, rh, corner_radius);
                let idx = row_off + bx as usize;
                if idx < dest.len() {
                    dest[idx] = shadow_pixel(dist, layer);
                }
            }
        }
    }
}

impl WaylandState {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            running: true,
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            inactive_seats: Vec::new(),
            seat_global_name: None,
            data_device_mgr_global_name: None,
            primary_mgr_global_name: None,
            cursor_shape_mgr_global_name: None,
            surface: None,
            xdg_surface: None,
            xdg_toplevel: None,
            decoration_manager: None,
            toplevel_decoration: None,
            use_csd: true,
            csd_height: crate::window::csd::CsdMetrics::default().height,
            csd_corner_radius: 8,
            shadow_spec: crate::window::csd::CsdShadowSpec::default_mint(),
            window_state: crate::window::csd::CsdWindowState::empty(),
            applied_window_geometry: None,
            applied_input_region: None,
            shadow_gen: 1,
            last_shadow_key: None,
            buffer_shadow_gen: std::collections::HashMap::new(),
            pointer_enter_serial: 0,
            pointer_button_serial: 0,
            pointer: None,
            keyboard: None,
            keyboard_focused: false,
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
            frame_callback: None,
            frame_callback_pending: false,
            frame_callback_sent_at: None,
            width: width.max(1),
            height: height.max(1),
            logical_width: width.max(1),
            logical_height: height.max(1),
            scale_factor: 1.0,
            has_fractional_scale_event: false,
            fractional_scale_manager: None,
            fractional_scale_mgr_global_name: None,
            fractional_scale: None,
            viewporter: None,
            viewporter_global_name: None,
            viewport: None,
            applied_viewport_dest: None,
            applied_buffer_scale: 1,
            opacity: 1.0,
            applied_opaque_region: None,
            configured: false,
            globals_received: false,
            events: VecDeque::new(),
            modifiers: ModifiersState::empty(),
            mouse_x: 0.0,
            mouse_y: 0.0,
            is_maximized: false,
            cursor_shape_manager: None,
            cursor_shape_device: None,
            cursor_manager: None,
            current_cursor: CursorIcon::Default,
            last_applied_cursor: None,
            last_applied_cursor_serial: 0,
            cursor_visible: true,
            pointer_inside: false,
            scroll_accumulator_y: 0.0,
            scroll_state: PointerScrollState::default(),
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

/// Marks the `wl_display.sync` callback that ends the initial list of globals.
struct GlobalsSync;

/// How long a compositor may take to answer before startup gives up on it.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Dispatches events until `done`, failing after `timeout` instead of waiting forever for a
/// compositor that accepts connections but does not answer.
fn dispatch_until(
    conn: &Connection,
    event_queue: &mut EventQueue<WaylandState>,
    state: &mut WaylandState,
    timeout: Duration,
    waiting_for: &str,
    done: impl Fn(&WaylandState) -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use wayland_client::backend::WaylandError;
    let would_block = |e: &WaylandError| matches!(e, WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock);

    let deadline = Instant::now() + timeout;
    loop {
        event_queue.dispatch_pending(state)?;
        if done(state) {
            return Ok(());
        }
        let mut events = libc::POLLIN;
        match conn.flush() {
            Ok(()) => {}
            Err(e) if would_block(&e) => events |= libc::POLLOUT,
            Err(e) => return Err(e.into()),
        }
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "compositor did not respond within {:.1}s (waiting for {waiting_for})",
                timeout.as_secs_f32()
            )
            .into());
        }
        let mut pollfd = libc::pollfd {
            fd: conn.as_fd().as_raw_fd(),
            events,
            revents: 0,
        };
        let timeout_ms = remaining
            .as_millis()
            .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        let ret = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err.into());
            }
        } else if (pollfd.revents & !libc::POLLOUT) != 0
            && let Err(e) = guard.read()
            && !would_block(&e)
        {
            return Err(e.into());
        }
    }
}

impl WaylandWindow {
    pub fn new(title: &str, width: u32, height: u32) -> Result<Self, Box<dyn std::error::Error>> {
        let conn = Connection::connect_to_env()?;
        Self::from_connection(conn, title, width, height, STARTUP_TIMEOUT)
    }

    /// Opens a window over an existing connection. Fails if the compositor leaves either startup
    /// step unanswered for `timeout`.
    pub fn from_connection(
        conn: Connection,
        title: &str,
        width: u32,
        height: u32,
        timeout: Duration,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut event_queue = conn.new_event_queue();
        let qh = event_queue.handle();

        let display = conn.display();
        display.get_registry(&qh, ());

        let mut state = WaylandState::new(width, height);

        // Roundtrip to bind globals
        display.sync(&qh, GlobalsSync);
        dispatch_until(&conn, &mut event_queue, &mut state, timeout, "globals", |s| {
            s.globals_received
        })?;

        let compositor = state
            .compositor
            .clone()
            .ok_or("Wayland compositor not found")?;
        let wm_base = state.wm_base.clone().ok_or("XDG WM Base not found")?;
        let surface = compositor.create_surface(&qh, ());
        if let Some(fs_mgr) = &state.fractional_scale_manager {
            state.fractional_scale = Some(fs_mgr.get_fractional_scale(&surface, &qh, ()));
        }
        if let Some(vp) = &state.viewporter {
            state.viewport = Some(vp.get_viewport(&surface, &qh, ()));
        }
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
        dispatch_until(
            &conn,
            &mut event_queue,
            &mut state,
            timeout,
            "the first window configure",
            |s| s.configured,
        )?;

        let _shm = state.shm.clone().ok_or("Wayland SHM not found")?;

        if state.cursor_shape_manager.is_none() {
            match cursor::WaylandCursorManager::new(&compositor, &_shm, &qh) {
                Ok(cm) => state.cursor_manager = Some(cm),
                Err(e) => log::warn!("Failed to initialize Wayland cursor manager: {}", e),
            }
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
        if let Some(dnd) = self.state.current_dnd_offer.take() {
            dnd.destroy();
        }
        if let Some(pending) = self.state.pending_dnd_read.take() {
            pending.offer.destroy();
        }
        if let Some(pending) = self.state.pending_offer.take() {
            pending.destroy();
        }
        if let Some(pending) = self.state.pending_primary_offer.take() {
            pending.destroy();
        }
        // wl_callback has no client-side destructor; dropping the handle stops tracking it.
        self.state.frame_callback = None;
        self.state.release_all_seats();
        if let Some(mgr) = self.state.cursor_shape_manager.take() {
            mgr.destroy();
        }
        // Dropping cursor_manager destroys its cursor_surface and frees cached cursor buffers.
        let _ = self.state.cursor_manager.take();
        if let Some(fs) = self.state.fractional_scale.take() {
            fs.destroy();
        }
        if let Some(fs_mgr) = self.state.fractional_scale_manager.take() {
            fs_mgr.destroy();
        }
        if let Some(viewport) = self.state.viewport.take() {
            viewport.destroy();
        }
        if let Some(vp) = self.state.viewporter.take() {
            vp.destroy();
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
        if self.state.pointer_inside
            && self.state.cursor_visible
            && self.state.apply_current_cursor(self.state.pointer_enter_serial)
        {
            let _ = self.conn.flush();
        }
    }

    pub fn set_cursor_visible(&mut self, visible: bool) {
        if self.state.cursor_visible == visible {
            return;
        }
        self.state.cursor_visible = visible;
        if self.state.pointer_inside {
            let serial = self.state.pointer_enter_serial;
            let changed = if visible {
                self.state.apply_current_cursor(serial)
            } else {
                self.state.hide_current_cursor(serial)
            };
            if changed {
                let _ = self.conn.flush();
            }
        }
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        let clamped = if opacity.is_finite() {
            opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        if (self.state.opacity - clamped).abs() <= f32::EPSILON {
            return;
        }
        self.state.opacity = clamped;
        if self.state.sync_opaque_region(&self.qh) {
            if let Some(surface) = &self.state.surface {
                surface.commit();
            }
            let _ = self.conn.flush();
        }
    }

    pub fn show_window_menu(&self, x: i32, y: i32) {
        if self.state.pointer_button_serial == 0 {
            return;
        }
        if let (Some(toplevel), Some(seat)) = (&self.state.xdg_toplevel, &self.state.seat) {
            let m_log = self.state.logical_shadow_margin();
            let (lx, ly) = phys_to_logical_menu(x, y, m_log, self.state.scale_factor);
            toplevel.show_window_menu(seat, self.state.pointer_button_serial, lx, ly);
            let _ = self.conn.flush();
        }
    }

    pub fn start_interactive_resize(&self, edge: WindowResizeEdge) {
        if self.state.pointer_button_serial == 0 {
            return;
        }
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
        self.state.use_csd && !self.state.window_state.is_fullscreen()
    }

    #[inline]
    pub fn csd_title_bar_height(&self) -> u32 {
        if self.state.use_csd && !self.state.window_state.is_fullscreen() {
            self.state.csd_height
        } else {
            0
        }
    }

    #[inline]
    pub fn set_csd_height(&mut self, height: u32) {
        self.state.csd_height = height;
    }

    #[inline]
    pub fn set_csd_corner_radius(&mut self, radius: u32) {
        self.state.csd_corner_radius = radius;
    }

    #[inline]
    pub fn set_csd_shadow_spec(&mut self, spec: crate::window::csd::CsdShadowSpec) {
        self.state.shadow_spec = spec;
    }

    #[inline]
    pub fn csd_window_state(&self) -> crate::window::csd::CsdWindowState {
        self.state.window_state
    }

    #[inline]
    pub fn is_fullscreen(&self) -> bool {
        self.state.window_state.is_fullscreen()
    }

    #[inline]
    pub fn scale_factor(&self) -> f64 {
        self.state.scale_factor
    }

    pub fn start_interactive_move(&self) {
        if self.state.pointer_button_serial == 0 {
            return;
        }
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
        let margin = self.state.effective_shadow_margin();
        let buf_w = width.saturating_add(margin.left).saturating_add(margin.right);
        let buf_h = height.saturating_add(margin.top).saturating_add(margin.bottom);
        let shadow_focused = self
            .state
            .window_state
            .contains(crate::window::csd::CsdWindowState::ACTIVATED);

        let shadow_key = (
            width,
            height,
            shadow_focused,
            self.state.csd_corner_radius,
            self.state.shadow_spec,
            margin,
        );
        if self.state.last_shadow_key != Some(shadow_key) {
            let dims_changed = self
                .state
                .last_shadow_key
                .is_some_and(|(pw, ph, _, _, _, pm)| pw != width || ph != height || pm != margin);
            if dims_changed {
                self.state.buffer_shadow_gen.clear();
            }
            self.state.last_shadow_key = Some(shadow_key);
            self.state.shadow_gen = self.state.shadow_gen.wrapping_add(1).max(1);
        }
        let scaled_shadow = self.state.shadow_spec.scaled(self.state.scale_factor);
        let shadow_layer = if shadow_focused {
            scaled_shadow.focused
        } else {
            scaled_shadow.unfocused
        };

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

        let buffer_damage = if margin.is_zero() {
            effective_damage
        } else {
            crate::window::DamageRect {
                x: effective_damage.x.saturating_add(margin.left),
                y: effective_damage.y.saturating_add(margin.top),
                width: effective_damage.width,
                height: effective_damage.height,
            }
        };

        let acquired = self.state.buffer_pool.acquire_with_copy_rect(
            shm,
            &self.qh,
            buf_w,
            buf_h,
            buffer_damage,
        );

        let Some((buf, copy_rect)) = acquired else {
            self.state.has_deferred_frame = true;
            self.state.deferred_damage = Some(effective_damage);
            log::debug!(
                "Wayland SHM buffers exhausted; deferring frame for ({}, {})",
                buf_w,
                buf_h
            );
            return;
        };

        use wayland_client::Proxy;
        let buffer_id = buf.buffer.id();
        let wl_buf_clone = buf.buffer.clone();

        let dest_stride = buf_w as usize;
        let dest = buf.pixels_mut();
        let mut submitted_damage = buffer_damage;

        if margin.is_zero() && src_stride == dest_stride {
            let (copy_y, copy_h) = match copy_rect {
                Some(cr) => {
                    let y = cr.y.min(height);
                    let h = cr.height.min(height.saturating_sub(y));
                    (y, h)
                }
                None => (0, height),
            };
            let start_px = (copy_y as usize).saturating_mul(dest_stride);
            let end_px = start_px
                .saturating_add((copy_h as usize).saturating_mul(dest_stride))
                .min(dest.len())
                .min(src_pixels.len());
            if start_px < end_px {
                dest[start_px..end_px].copy_from_slice(&src_pixels[start_px..end_px]);
            }

            let _ = self.state.sync_opaque_region(&self.qh);
            let _ = self.state.sync_window_geometry_and_input(&self.qh);
            self.state.commit_surface_damage(
                &self.qh,
                &wl_buf_clone,
                0,
                damaged_y as i32,
                width as i32,
                damaged_h as i32,
            );
        } else if !margin.is_zero() {
            let needs_shadow = copy_rect.is_none()
                || self.state.buffer_shadow_gen.get(&buffer_id) != Some(&self.state.shadow_gen);
            let corner_r = self.state.csd_corner_radius as f32;
            if needs_shadow {
                render_shadow_ring(
                    dest,
                    buf_w,
                    buf_h,
                    width,
                    height,
                    margin,
                    corner_r,
                    shadow_layer,
                );
                self.state
                    .buffer_shadow_gen
                    .insert(buffer_id.clone(), self.state.shadow_gen);
            }

            let (win_y_start, win_y_end) = if needs_shadow {
                (0u32, height)
            } else if let Some(cr) = copy_rect {
                let y0 = cr.y.saturating_sub(margin.top).min(height);
                let y1 = cr
                    .y
                    .saturating_add(cr.height)
                    .saturating_sub(margin.top)
                    .min(height);
                (y0, y1)
            } else {
                (0u32, height)
            };

            let copy_w = src_stride.min(width as usize);
            let corner_rows = self.state.csd_corner_radius.min(height);
            let corner_px = self.state.csd_corner_radius.min(copy_w as u32) as usize;

            for row in win_y_start..win_y_end {
                let src_start = row as usize * src_stride;
                let dst_start = row
                    .saturating_add(margin.top) as usize
                    * dest_stride
                    + margin.left as usize;
                if src_start + copy_w > src_pixels.len() || dst_start + copy_w > dest.len() {
                    continue;
                }
                if row < corner_rows {
                    // Porter-Duff SRC OVER DST composite top rounded-corner rows over the shadow
                    // ring so anti-aliased edge pixels blend cleanly without light halos.
                    for x in 0..copy_w {
                        let px = src_pixels[src_start + x];
                        if x < corner_px || x >= copy_w.saturating_sub(corner_px) {
                            let alpha = (px >> 24) & 0xFF;
                            if alpha == 0xFF {
                                dest[dst_start + x] = px;
                            } else {
                                let bg = if !needs_shadow {
                                    let sx = (margin.left as usize + x) as f32 + 0.5
                                        - shadow_layer.offset_x as f32;
                                    let sy = row.saturating_add(margin.top) as f32 + 0.5
                                        - shadow_layer.offset_y as f32;
                                    let d = signed_dist_rounded_top_rect(
                                        sx,
                                        sy,
                                        margin.left as f32,
                                        margin.top as f32,
                                        width as f32,
                                        height as f32,
                                        corner_r,
                                    );
                                    shadow_pixel(d, shadow_layer)
                                } else {
                                    dest[dst_start + x]
                                };
                                dest[dst_start + x] = composite_premul_over(px, bg);
                            }
                        } else {
                            dest[dst_start + x] = px;
                        }
                    }
                } else {
                    dest[dst_start..dst_start + copy_w]
                        .copy_from_slice(&src_pixels[src_start..src_start + copy_w]);
                }
            }

            let _ = self.state.sync_opaque_region(&self.qh);
            let _ = self.state.sync_window_geometry_and_input(&self.qh);

            let (dmg_x, dmg_y, dmg_w, dmg_h) = if needs_shadow {
                submitted_damage = crate::window::DamageRect {
                    x: 0,
                    y: 0,
                    width: buf_w,
                    height: buf_h,
                };
                (0i32, 0i32, buf_w as i32, buf_h as i32)
            } else {
                (
                    margin.left as i32,
                    margin.top.saturating_add(damaged_y) as i32,
                    width as i32,
                    damaged_h as i32,
                )
            };

            self.state
                .commit_surface_damage(&self.qh, &wl_buf_clone, dmg_x, dmg_y, dmg_w, dmg_h);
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
            submitted_damage = crate::window::DamageRect {
                x: 0,
                y: 0,
                width,
                height,
            };

            let _ = self.state.sync_opaque_region(&self.qh);
            let _ = self.state.sync_window_geometry_and_input(&self.qh);
            self.state.commit_surface_damage(
                &self.qh,
                &wl_buf_clone,
                0,
                0,
                width as i32,
                height as i32,
            );
        }

        self.state
            .buffer_pool
            .submit_with_damage(&buffer_id, submitted_damage);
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
                // Set the new selection BEFORE destroying the previous source so the compositor
                // replaces ownership atomically instead of emitting an intermediate selection(None)
                // that would wipe self-ownership state.
                let old_source = self.state.current_data_source.take();
                let own = OwnSelection::new(text_arc);
                let marker = own.marker_mime();
                let source = mgr.create_data_source(&self.qh, own);
                for mime in WAYLAND_OFFER_MIMES {
                    source.offer(mime.to_string());
                }
                source.offer(marker);
                device.set_selection(Some(&source), self.state.last_input_serial);
                if let Some(old_source) = old_source {
                    destroy_data_source(old_source);
                }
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
                let old_source = self.state.current_primary_source.take();
                let own = OwnSelection::new(text_arc);
                let marker = own.marker_mime();
                let source = mgr.create_source(&self.qh, own);
                for mime in WAYLAND_OFFER_MIMES {
                    source.offer(mime.to_string());
                }
                source.offer(marker);
                device.set_selection(Some(&source), self.state.last_input_serial);
                if let Some(old_source) = old_source {
                    destroy_primary_source(old_source);
                }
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

        if let Some(event) = self.state.events.pop_front() {
            return Some(event);
        }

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
                    state.wm_base = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_seat" => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(8), qh, ());
                    state.add_seat(name, seat, qh);
                }
                "wl_data_device_manager" => {
                    let mgr = registry.bind::<wl_data_device_manager::WlDataDeviceManager, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.with_each_seat(|state| {
                        if let Some(old_data_device) = state.data_device.take() {
                            release_data_device(old_data_device);
                        }
                        if let Some(seat) = &state.seat {
                            state.data_device = Some(mgr.get_data_device(seat, qh, ()));
                        }
                    });
                    state.data_device_mgr_global_name = Some(name);
                    state.data_device_manager = Some(mgr);
                }
                "zwp_primary_selection_device_manager_v1" => {
                    let mgr = registry.bind::<
                        zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
                        _,
                        _,
                    >(name, version.min(1), qh, ());
                    state.with_each_seat(|state| {
                        if let Some(old_primary_device) = state.primary_selection_device.take() {
                            old_primary_device.destroy();
                        }
                        if let Some(seat) = &state.seat {
                            state.primary_selection_device = Some(mgr.get_device(seat, qh, ()));
                        }
                    });
                    state.primary_mgr_global_name = Some(name);
                    state.primary_selection_manager = Some(mgr);
                }
                "zxdg_decoration_manager_v1" => {
                    state.decoration_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_cursor_shape_manager_v1" => {
                    let mgr = registry.bind::<
                        wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
                        _,
                        _,
                    >(name, version.min(1), qh, ());
                    state.with_each_seat(|state| {
                        if let Some(old_dev) = state.cursor_shape_device.take() {
                            old_dev.destroy();
                        }
                        if let Some(pointer) = &state.pointer {
                            state.cursor_shape_device = Some(mgr.get_pointer(pointer, qh, ()));
                        }
                    });
                    state.cursor_shape_mgr_global_name = Some(name);
                    state.cursor_shape_manager = Some(mgr);
                    state.last_applied_cursor = None;
                }
                "wp_fractional_scale_manager_v1" => {
                    state.fractional_scale_mgr_global_name = Some(name);
                    state.fractional_scale_manager =
                        Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_viewporter" => {
                    state.viewporter_global_name = Some(name);
                    state.viewporter = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state.fractional_scale_mgr_global_name == Some(name) {
                    state.fractional_scale_mgr_global_name = None;
                    if let Some(fs) = state.fractional_scale.take() {
                        fs.destroy();
                    }
                    if let Some(mgr) = state.fractional_scale_manager.take() {
                        mgr.destroy();
                    }
                    state.has_fractional_scale_event = false;
                } else if state.viewporter_global_name == Some(name) {
                    state.viewporter_global_name = None;
                    if let Some(vp) = state.viewport.take() {
                        vp.destroy();
                    }
                    if let Some(mgr) = state.viewporter.take() {
                        mgr.destroy();
                    }
                    state.applied_viewport_dest = None;
                    let int_s = state.scale_factor.round().clamp(1.0, 4.0);
                    state.apply_scale_factor(int_s);
                } else if state.remove_seat(name) {
                    // Everything belonging to the seat is gone.
                } else if state.cursor_shape_mgr_global_name == Some(name) {
                    state.cursor_shape_mgr_global_name = None;
                    state.cursor_shape_manager = None;
                    state.with_each_seat(|state| {
                        if let Some(dev) = state.cursor_shape_device.take() {
                            dev.destroy();
                        }
                    });
                    state.last_applied_cursor = None;
                    if state.cursor_manager.is_none()
                        && let (Some(comp), Some(shm)) = (&state.compositor, &state.shm)
                    {
                        match cursor::WaylandCursorManager::new(comp, shm, qh) {
                            Ok(cm) => state.cursor_manager = Some(cm),
                            Err(e) => log::warn!(
                                "Failed to initialize fallback Wayland cursor manager: {}",
                                e
                            ),
                        }
                    }
                    if state.pointer_inside && state.cursor_visible {
                        state.apply_current_cursor(state.pointer_enter_serial);
                    }
                } else if state.data_device_mgr_global_name == Some(name) {
                    state.data_device_mgr_global_name = None;
                    state.data_device_manager = None;
                    state.with_each_seat(|state| {
                        if let Some(data_device) = state.data_device.take() {
                            release_data_device(data_device);
                        }
                        state.reset_clipboard_offers();
                    });
                } else if state.primary_mgr_global_name == Some(name) {
                    state.primary_mgr_global_name = None;
                    state.primary_selection_manager = None;
                    state.with_each_seat(|state| {
                        if let Some(primary_device) = state.primary_selection_device.take() {
                            primary_device.destroy();
                        }
                        state.reset_primary_offers();
                    });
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
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event
            && !state.has_fractional_scale_event
            && factor >= 1
        {
            state.apply_scale_factor(factor as f64);
        }
    }
}

impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
        {
            state.has_fractional_scale_event = true;
            state.apply_scale_factor(scale as f64 / 120.0);
        }
    }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_viewporter::WpViewporter,
        _: wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewport::WpViewport, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_viewport::WpViewport,
        _: wp_viewport::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        _: wp_cursor_shape_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
        _: wp_cursor_shape_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for WaylandState {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if state.frame_callback.as_ref() == Some(callback) {
                state.frame_callback = None;
                state.frame_callback_pending = false;
                state.frame_callback_sent_at = None;
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, GlobalsSync> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &GlobalsSync,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.globals_received = true;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
            let _ = conn.flush();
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
            let was_configured = state.configured;
            surface.ack_configure(serial);
            state.configured = true;
            if was_configured
                && !state.has_deferred_frame
                && !state.events.iter().any(|e| {
                    matches!(
                        e,
                        PlatformEvent::Resized { .. } | PlatformEvent::RedrawRequested
                    )
                })
                && let Some(wl_surface) = &state.surface
            {
                wl_surface.commit();
            }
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
                let lw = if width > 0 {
                    width as u32
                } else {
                    state.logical_width
                };
                let lh = if height > 0 {
                    height as u32
                } else {
                    state.logical_height
                };
                state.logical_width = lw;
                state.logical_height = lh;
                let (w, h) = if state.viewport.is_some() {
                    (
                        ((lw as f64 * state.scale_factor).round() as u32).max(1),
                        ((lh as f64 * state.scale_factor).round() as u32).max(1),
                    )
                } else {
                    let int_s = state.scale_factor.round().clamp(1.0, 4.0) as u32;
                    (lw.saturating_mul(int_s).max(1), lh.saturating_mul(int_s).max(1))
                };
                let mut next_state = crate::window::csd::CsdWindowState::empty();
                for c in states.chunks_exact(4) {
                    let s = u32::from_ne_bytes(c.try_into().unwrap_or([0; 4]));
                    if s == xdg_toplevel::State::Maximized as u32 {
                        next_state |= crate::window::csd::CsdWindowState::MAXIMIZED;
                    } else if s == xdg_toplevel::State::Fullscreen as u32 {
                        next_state |= crate::window::csd::CsdWindowState::FULLSCREEN;
                    } else if s == xdg_toplevel::State::Activated as u32 {
                        next_state |= crate::window::csd::CsdWindowState::ACTIVATED;
                    } else if s == xdg_toplevel::State::TiledLeft as u32 {
                        next_state |= crate::window::csd::CsdWindowState::TILED_LEFT;
                    } else if s == xdg_toplevel::State::TiledRight as u32 {
                        next_state |= crate::window::csd::CsdWindowState::TILED_RIGHT;
                    } else if s == xdg_toplevel::State::TiledTop as u32 {
                        next_state |= crate::window::csd::CsdWindowState::TILED_TOP;
                    } else if s == xdg_toplevel::State::TiledBottom as u32 {
                        next_state |= crate::window::csd::CsdWindowState::TILED_BOTTOM;
                    }
                }
                let prev_state = state.window_state;
                state.window_state = next_state;
                state.is_maximized = next_state.is_maximized();
                let size_changed = w != state.width || h != state.height;
                if size_changed {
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
                } else if state.window_state != prev_state {
                    state.events.push_back(PlatformEvent::RedrawRequested);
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
            state.update_seat_capabilities(seat, caps, qh);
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
        if state.pointer.as_ref() != Some(pointer) {
            let is_target = |s: &SeatState| s.pointer.as_ref() == Some(pointer);
            match event {
                wl_pointer::Event::Leave { .. } => {
                    if let Some(seat) = state.inactive_seats.iter_mut().find(|s| is_target(s)) {
                        seat.pointer_inside = false;
                    }
                    return;
                }
                wl_pointer::Event::Frame => return,
                _ => {
                    if !state.activate_seat(is_target) {
                        return;
                    }
                }
            }
        }
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_enter_serial = serial;
                let m_log = state.logical_shadow_margin();
                let (lx, ly) = logical_to_phys_pointer(surface_x, surface_y, m_log, state.scale_factor);
                state.pointer_inside = true;
                state.mouse_x = lx;
                state.mouse_y = ly;
                state.last_applied_cursor = None;
                if state.cursor_visible {
                    state.apply_current_cursor(serial);
                } else {
                    state.hide_current_cursor(serial);
                }
                if let Some(PlatformEvent::CursorMoved { x, y }) = state.events.back_mut() {
                    *x = lx;
                    *y = ly;
                } else {
                    state.events.push_back(PlatformEvent::CursorMoved { x: lx, y: ly });
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_inside = false;
                state.last_applied_cursor = None;
                state.scroll_state.reset();
                state.scroll_accumulator_y = 0.0;
                state.events.push_back(PlatformEvent::PointerLeft);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let m_log = state.logical_shadow_margin();
                let (lx, ly) = logical_to_phys_pointer(surface_x, surface_y, m_log, state.scale_factor);
                state.mouse_x = lx;
                state.mouse_y = ly;
                if let Some(PlatformEvent::CursorMoved { x, y }) = state.events.back_mut() {
                    *x = lx;
                    *y = ly;
                } else {
                    state.events.push_back(PlatformEvent::CursorMoved { x: lx, y: ly });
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
                    state.scroll_state.on_axis(value);
                    if pointer.version() < 5 {
                        state.flush_pointer_scroll();
                    }
                }
            }
            wl_pointer::Event::AxisDiscrete { axis, discrete } => {
                if let wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll) = axis {
                    state.scroll_state.on_discrete(discrete);
                }
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                if let wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll) = axis {
                    state.scroll_state.on_value120(value120);
                }
            }
            wl_pointer::Event::AxisSource { axis_source } => {
                let is_wheel = matches!(
                    axis_source,
                    wayland_client::WEnum::Value(
                        wl_pointer::AxisSource::Wheel | wl_pointer::AxisSource::WheelTilt
                    )
                );
                state.scroll_state.on_axis_source_wheel(is_wheel);
            }
            wl_pointer::Event::AxisStop { axis, .. } => {
                if let wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll) = axis {
                    state.scroll_state.on_axis_stop();
                }
            }
            wl_pointer::Event::Frame => {
                state.flush_pointer_scroll();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.keyboard.as_ref() != Some(keyboard) {
            let is_target = |s: &SeatState| s.keyboard.as_ref() == Some(keyboard);
            if matches!(
                event,
                wl_keyboard::Event::Enter { .. } | wl_keyboard::Event::Key { .. }
            ) {
                if !state.activate_seat(is_target) {
                    return;
                }
            } else {
                let Some(seat) = state.inactive_seats.iter_mut().find(|s| is_target(s)) else {
                    return;
                };
                match event {
                    wl_keyboard::Event::Keymap {
                        format: wayland_client::WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                        fd,
                        size,
                    } => seat.xkb_handler.update_keymap(&fd, size),
                    wl_keyboard::Event::Modifiers {
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                        ..
                    } => {
                        seat.modifiers = seat.xkb_handler.update_modifiers(
                            mods_depressed,
                            mods_latched,
                            mods_locked,
                            group,
                        );
                    }
                    wl_keyboard::Event::Leave { .. } => {
                        seat.keyboard_focused = false;
                        seat.modifiers = ModifiersState::empty();
                        seat.xkb_handler.reset_compose();
                        state.active_repeat = None;
                    }
                    _ => {}
                }
                return;
            }
        }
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
                if !state.any_keyboard_focused() {
                    state.events.push_back(PlatformEvent::Focused(true));
                }
                state.keyboard_focused = true;
            }
            wl_keyboard::Event::Leave { .. } => {
                state.active_repeat = None;
                state.keyboard_focused = false;
                state.xkb_handler.reset_compose();
                let prev_mods = state.modifiers;
                state.modifiers = ModifiersState::empty();
                if state.modifiers != prev_mods {
                    state
                        .events
                        .push_back(PlatformEvent::ModifiersChanged(state.modifiers));
                }
                // Another seat may still be typing into this window.
                if !state.activate_seat(|s| s.keyboard_focused) {
                    state.events.push_back(PlatformEvent::Focused(false));
                }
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
                let (mut k, mut text, mut repeats, mods) =
                    state.xkb_handler.translate_key(key, state.modifiers);
                if is_pressed {
                    let prev_mods = state.modifiers;
                    state.modifiers = mods;
                    if state.modifiers != prev_mods {
                        state
                            .events
                            .push_back(PlatformEvent::ModifiersChanged(state.modifiers));
                    }
                    match state.xkb_handler.compose_press(key, state.modifiers) {
                        ComposeOutcome::Passthrough => {}
                        ComposeOutcome::Swallow => {
                            state.active_repeat = None;
                            return;
                        }
                        ComposeOutcome::Text(composed) => {
                            k = Some(Key::Character(composed.clone()));
                            text = Some(composed);
                            repeats = false;
                        }
                    }
                } else if state.xkb_handler.take_swallowed_release(key) {
                    return;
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
        qh: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            log::debug!("Wayland window decoration mode: {:?}", mode);
            let prev_csd = state.use_csd;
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
            if state.use_csd != prev_csd {
                state.sync_opaque_region(qh);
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
    fn flush_pointer_scroll(&mut self) {
        let events = self.scroll_state.flush_events();
        self.scroll_accumulator_y = self.scroll_state.accumulator_y;
        for ev in events {
            self.events.push_back(ev);
        }
    }

    fn apply_current_cursor(&mut self, serial: u32) -> bool {
        let icon = self.current_cursor;
        if self.last_applied_cursor == Some(icon) && self.last_applied_cursor_serial == serial {
            return false;
        }
        if let Some(dev) = &self.cursor_shape_device {
            dev.set_shape(serial, cursor::cursor_icon_to_shape(icon));
            self.last_applied_cursor = Some(icon);
            self.last_applied_cursor_serial = serial;
            true
        } else if let (Some(cm), Some(pointer)) = (&mut self.cursor_manager, &self.pointer) {
            cm.apply_cursor(serial, icon, pointer);
            self.last_applied_cursor = Some(icon);
            self.last_applied_cursor_serial = serial;
            true
        } else {
            false
        }
    }

    fn hide_current_cursor(&mut self, serial: u32) -> bool {
        self.last_applied_cursor = None;
        self.last_applied_cursor_serial = serial;
        if let Some(cm) = &mut self.cursor_manager
            && let Some(pointer) = &self.pointer
        {
            cm.hide_cursor(serial, pointer);
            true
        } else if let Some(pointer) = &self.pointer {
            pointer.set_cursor(serial, None, 0, 0);
            true
        } else {
            false
        }
    }

    fn commit_surface_damage(
        &mut self,
        qh: &QueueHandle<Self>,
        wl_buf: &wl_buffer::WlBuffer,
        dmg_x: i32,
        dmg_y: i32,
        dmg_w: i32,
        dmg_h: i32,
    ) {
        let Some(surface) = &self.surface else {
            return;
        };
        let cb = surface.frame(qh, ());
        self.frame_callback = Some(cb);
        self.frame_callback_pending = true;
        self.frame_callback_sent_at = Some(Instant::now());
        surface.attach(Some(wl_buf), 0, 0);
        if surface.version() >= 4 {
            surface.damage_buffer(dmg_x, dmg_y, dmg_w, dmg_h);
        } else {
            let s = if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
                self.scale_factor
            } else {
                1.0
            };
            let lx = (dmg_x as f64 / s).floor() as i32;
            let ly = (dmg_y as f64 / s).floor() as i32;
            let rx = ((dmg_x.saturating_add(dmg_w)) as f64 / s).ceil() as i32;
            let ry = ((dmg_y.saturating_add(dmg_h)) as f64 / s).ceil() as i32;
            surface.damage(lx, ly, (rx - lx).max(1), (ry - ly).max(1));
        }
        surface.commit();
    }

    fn apply_scale_factor(&mut self, next_scale: f64) {
        let raw_clamped = if next_scale.is_finite() {
            next_scale.clamp(1.0, 4.0)
        } else {
            1.0
        };
        // Without wp_viewporter, Wayland requires buffer dimensions to be exact multiples of
        // integer buffer_scale; fractional values would trigger wl_surface::error::invalid_size.
        let clamped = if self.viewport.is_some() {
            raw_clamped
        } else {
            raw_clamped.round().clamp(1.0, 4.0)
        };
        if (self.scale_factor - clamped).abs() < 1e-3 {
            return;
        }
        self.scale_factor = clamped;
        let (phys_w, phys_h) = if self.viewport.is_some() {
            (
                ((self.logical_width as f64 * clamped).round() as u32).max(1),
                ((self.logical_height as f64 * clamped).round() as u32).max(1),
            )
        } else {
            let int_s = clamped as u32;
            (
                self.logical_width.saturating_mul(int_s).max(1),
                self.logical_height.saturating_mul(int_s).max(1),
            )
        };
        self.width = phys_w;
        self.height = phys_h;
        self.applied_viewport_dest = None;
        self.applied_window_geometry = None;
        self.applied_input_region = None;
        self.applied_opaque_region = None;
        self.buffer_shadow_gen.clear();
        self.shadow_gen = self.shadow_gen.wrapping_add(1).max(1);
        self.events.push_back(PlatformEvent::ScaleFactorChanged {
            scale_factor: clamped,
        });
        self.events.push_back(PlatformEvent::Resized {
            width: phys_w,
            height: phys_h,
        });
    }

    #[inline]
    fn logical_shadow_margin(&self) -> ShadowMargin {
        if self.use_csd
            && self.window_state.show_drop_shadow()
            && self.logical_width > 0
            && self.logical_height > 0
        {
            ShadowMargin {
                top: self.shadow_spec.top,
                right: self.shadow_spec.right,
                bottom: self.shadow_spec.bottom,
                left: self.shadow_spec.left,
            }
        } else {
            ShadowMargin::NONE
        }
    }

    #[inline]
    fn effective_shadow_margin(&self) -> ShadowMargin {
        let log = self.logical_shadow_margin();
        if log.is_zero() || (self.scale_factor - 1.0).abs() < 1e-3 {
            return log;
        }
        if self.viewport.is_none() {
            let int_s = self.scale_factor.round().clamp(1.0, 4.0) as u32;
            return ShadowMargin {
                top: log.top.saturating_mul(int_s),
                right: log.right.saturating_mul(int_s),
                bottom: log.bottom.saturating_mul(int_s),
                left: log.left.saturating_mul(int_s),
            };
        }
        let scaled = self.shadow_spec.scaled(self.scale_factor);
        ShadowMargin {
            top: scaled.top,
            right: scaled.right,
            bottom: scaled.bottom,
            left: scaled.left,
        }
    }

    /// Synchronizes `wp_viewport` / `wl_surface.set_buffer_scale`,
    /// `xdg_surface.set_window_geometry`, and `wl_surface.set_input_region`
    /// in **logical** coordinates so compositors place, snap, and hit-test correctly
    /// at both `1.0x` and fractional/integer HiDPI scales.
    fn sync_window_geometry_and_input(&mut self, qh: &QueueHandle<Self>) -> bool {
        let mut changed = false;
        let log_margin = self.logical_shadow_margin();
        let clamp_i32 = |v: u32| v.min(i32::MAX as u32) as i32;
        let log_buf_w = clamp_i32(
            self.logical_width
                .saturating_add(log_margin.left)
                .saturating_add(log_margin.right)
                .max(1),
        );
        let log_buf_h = clamp_i32(
            self.logical_height
                .saturating_add(log_margin.top)
                .saturating_add(log_margin.bottom)
                .max(1),
        );

        if let Some(viewport) = &self.viewport {
            if self.applied_buffer_scale != 1
                && let Some(surface) = &self.surface
            {
                surface.set_buffer_scale(1);
                self.applied_buffer_scale = 1;
                changed = true;
            }
            if self.applied_viewport_dest != Some((log_buf_w, log_buf_h)) {
                viewport.set_destination(log_buf_w, log_buf_h);
                self.applied_viewport_dest = Some((log_buf_w, log_buf_h));
                changed = true;
            }
        } else {
            let int_scale = self.scale_factor.round().clamp(1.0, 4.0) as i32;
            if self.applied_buffer_scale != int_scale
                && let Some(surface) = &self.surface
            {
                surface.set_buffer_scale(int_scale);
                self.applied_buffer_scale = int_scale;
                changed = true;
            }
        }

        let geom = (
            clamp_i32(log_margin.left),
            clamp_i32(log_margin.top),
            clamp_i32(self.logical_width.max(1)),
            clamp_i32(self.logical_height.max(1)),
        );
        if self.applied_window_geometry != Some(geom)
            && let Some(xdg_surface) = &self.xdg_surface
        {
            xdg_surface.set_window_geometry(geom.0, geom.1, geom.2, geom.3);
            self.applied_window_geometry = Some(geom);
            changed = true;
        }

        let input_rect = if log_margin.is_zero() {
            None
        } else {
            const RESIZE_PAD: i32 = 4;
            let ml = clamp_i32(log_margin.left);
            let mt = clamp_i32(log_margin.top);
            let mr = clamp_i32(log_margin.right);
            let mb = clamp_i32(log_margin.bottom);
            let ix = (ml - RESIZE_PAD).max(0);
            let iy = (mt - RESIZE_PAD).max(0);
            let iw = clamp_i32(self.logical_width)
                .saturating_add(ml - ix)
                .saturating_add(RESIZE_PAD.min(mr));
            let ih = clamp_i32(self.logical_height)
                .saturating_add(mt - iy)
                .saturating_add(RESIZE_PAD.min(mb));
            Some((ix, iy, iw, ih))
        };
        if self.applied_input_region != Some(input_rect)
            && let Some(surface) = &self.surface
        {
            if let Some((ix, iy, iw, ih)) = input_rect {
                if let Some(compositor) = &self.compositor {
                    let region = compositor.create_region(qh, ());
                    region.add(ix, iy, iw, ih);
                    surface.set_input_region(Some(&region));
                    region.destroy();
                }
            } else {
                surface.set_input_region(None);
            }
            self.applied_input_region = Some(input_rect);
            changed = true;
        }

        changed
    }

    /// Updates `wl_surface.set_opaque_region` in surface-local (logical) coordinates
    /// only when dimensions, opacity, or decoration mode change.
    fn sync_opaque_region(&mut self, qh: &QueueHandle<Self>) -> bool {
        let Some(surface) = &self.surface else {
            return false;
        };
        let is_opaque =
            self.opacity >= 1.0 && !self.use_csd && self.logical_width > 0 && self.logical_height > 0;
        let next = (self.logical_width, self.logical_height, is_opaque);
        if self.applied_opaque_region == Some(next) {
            return false;
        }
        if is_opaque {
            let Some(compositor) = &self.compositor else {
                return false;
            };
            let region = compositor.create_region(qh, ());
            region.add(
                0,
                0,
                self.logical_width.min(i32::MAX as u32) as i32,
                self.logical_height.min(i32::MAX as u32) as i32,
            );
            surface.set_opaque_region(Some(&region));
            region.destroy();
        } else {
            surface.set_opaque_region(None);
        }
        self.applied_opaque_region = Some(next);
        true
    }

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
            destroy_data_source(source);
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
            destroy_primary_source(source);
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

    fn handle_clipboard_selection_clear(&mut self, has_active_source: bool) {
        if let Ok(mut lock) = self.active_offer.write() {
            *lock = None;
        }
        if let Ok(mut lock) = self.active_mime_types.write() {
            lock.clear();
        }
        if self.awaiting_self_selection_acks > 0 && has_active_source {
            return;
        }
        self.awaiting_self_selection_acks = 0;
        self.clear_cached_clipboard();
    }

    fn handle_primary_selection_clear(&mut self, has_active_source: bool) {
        if let Ok(mut lock) = self.active_primary_offer.write() {
            *lock = None;
        }
        if let Ok(mut lock) = self.active_primary_mime_types.write() {
            lock.clear();
        }
        if self.awaiting_self_primary_acks > 0 && has_active_source {
            return;
        }
        self.awaiting_self_primary_acks = 0;
        self.clear_cached_primary();
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WaylandState {
    fn event(
        state: &mut Self,
        device: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::Selection { id } = &event
            && state.data_device.as_ref() != Some(device)
        {
            // Another seat's clipboard: keep it until that seat becomes active.
            let mime_types = if id.is_some() && state.pending_offer == *id {
                state.pending_offer = None;
                std::mem::take(&mut state.pending_mime_types)
            } else {
                Vec::new()
            };
            if let Some(seat) = state
                .inactive_seats
                .iter_mut()
                .find(|s| s.data_device.as_ref() == Some(device))
            {
                let old = std::mem::replace(&mut seat.selection_offer, id.clone());
                if let Some(old) = old
                    && seat.selection_offer.as_ref() != Some(&old)
                {
                    old.destroy();
                }
                seat.selection_mime_types = mime_types;
                seat.awaiting_selection_acks = 0;
            }
            return;
        }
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
                    state.sync_clipboard_ownership();
                } else {
                    state.handle_clipboard_selection_clear(state.current_data_source.is_some());
                }
                state.current_selection_offer = id;
            }
            wl_data_device::Event::Enter {
                serial, x, y, id, ..
            } => {
                state.reset_dnd_offer();
                state.dnd_enter_serial = serial;
                let m_log = state.logical_shadow_margin();
                let (dx, dy) = logical_to_phys_pointer(x, y, m_log, state.scale_factor);
                state.dnd_x = dx;
                state.dnd_y = dy;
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
                let m_log = state.logical_shadow_margin();
                let (dx, dy) = logical_to_phys_pointer(x, y, m_log, state.scale_factor);
                state.dnd_x = dx;
                state.dnd_y = dy;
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

impl Dispatch<wl_data_source::WlDataSource, OwnSelection> for WaylandState {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        own: &OwnSelection,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type: _, fd } => {
                clipboard::write_selection_pipe_nonblocking(fd, Arc::clone(&own.text));
            }
            wl_data_source::Event::Cancelled => {
                if state.current_data_source.as_ref() == Some(source) {
                    state.current_data_source = None;
                    state.awaiting_self_selection_acks = 0;
                    state.clear_cached_clipboard();
                } else if let Some(seat) = state
                    .inactive_seats
                    .iter_mut()
                    .find(|s| s.data_source.as_ref() == Some(source))
                {
                    seat.data_source = None;
                    seat.awaiting_selection_acks = 0;
                }
                own.revoke();
                if source.is_alive() {
                    source.destroy();
                }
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
        device: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_device_v1::Event::Selection { id } = &event
            && state.primary_selection_device.as_ref() != Some(device)
        {
            let mime_types = if id.is_some() && state.pending_primary_offer == *id {
                state.pending_primary_offer = None;
                std::mem::take(&mut state.pending_primary_mime_types)
            } else {
                Vec::new()
            };
            if let Some(seat) = state
                .inactive_seats
                .iter_mut()
                .find(|s| s.primary_device.as_ref() == Some(device))
            {
                let old = std::mem::replace(&mut seat.primary_offer, id.clone());
                if let Some(old) = old
                    && seat.primary_offer.as_ref() != Some(&old)
                {
                    old.destroy();
                }
                seat.primary_mime_types = mime_types;
                seat.awaiting_primary_acks = 0;
            }
            return;
        }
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
                    state.sync_primary_ownership();
                } else {
                    state.handle_primary_selection_clear(state.current_primary_source.is_some());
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

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, OwnSelection>
    for WaylandState
{
    fn event(
        state: &mut Self,
        source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        own: &OwnSelection,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { mime_type: _, fd } => {
                clipboard::write_selection_pipe_nonblocking(fd, Arc::clone(&own.text));
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                if state.current_primary_source.as_ref() == Some(source) {
                    state.current_primary_source = None;
                    state.awaiting_self_primary_acks = 0;
                    state.clear_cached_primary();
                } else if let Some(seat) = state
                    .inactive_seats
                    .iter_mut()
                    .find(|s| s.primary_source.as_ref() == Some(source))
                {
                    seat.primary_source = None;
                    seat.awaiting_primary_acks = 0;
                }
                own.revoke();
                if source.is_alive() {
                    source.destroy();
                }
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

    #[test]
    fn test_transient_selection_clear_preserves_pending_self_ownership() {
        let mut state = WaylandState::new(800, 600);
        *state.clipboard_text.write().unwrap() = Arc::new("copied text".to_string());
        state.owns_clipboard.store(true, Ordering::Release);
        state.awaiting_self_selection_acks = 1;
        *state.active_mime_types.write().unwrap() = vec!["text/plain".to_string()];

        // Transient selection(None) while a new self-selection source is awaiting ack
        // must clear stale offer metadata without wiping pending self-ownership or cached text.
        state.handle_clipboard_selection_clear(true);
        assert_eq!(state.awaiting_self_selection_acks, 1);
        assert!(state.owns_clipboard.load(Ordering::Acquire));
        assert_eq!(state.clipboard_text.read().unwrap().as_str(), "copied text");
        assert!(state.active_mime_types.read().unwrap().is_empty());

        // Same behavior for primary selection.
        *state.primary_text.write().unwrap() = Arc::new("primary text".to_string());
        state.owns_primary.store(true, Ordering::Release);
        state.awaiting_self_primary_acks = 1;
        state.handle_primary_selection_clear(true);
        assert_eq!(state.awaiting_self_primary_acks, 1);
        assert!(state.owns_primary.load(Ordering::Acquire));
        assert_eq!(state.primary_text.read().unwrap().as_str(), "primary text");
    }

    #[test]
    fn test_selection_clear_without_pending_ack_clears_ownership() {
        let mut state = WaylandState::new(800, 600);
        *state.clipboard_text.write().unwrap() = Arc::new("copied text".to_string());
        state.owns_clipboard.store(true, Ordering::Release);
        state.awaiting_self_selection_acks = 0;

        state.handle_clipboard_selection_clear(false);
        assert_eq!(state.awaiting_self_selection_acks, 0);
        assert!(!state.owns_clipboard.load(Ordering::Acquire));
        assert!(state.clipboard_text.read().unwrap().is_empty());

        *state.primary_text.write().unwrap() = Arc::new("primary text".to_string());
        state.owns_primary.store(true, Ordering::Release);
        state.awaiting_self_primary_acks = 0;

        state.handle_primary_selection_clear(false);
        assert_eq!(state.awaiting_self_primary_acks, 0);
        assert!(!state.owns_primary.load(Ordering::Acquire));
        assert!(state.primary_text.read().unwrap().is_empty());
    }

    #[test]
    fn test_pointer_scroll_state_value120_and_accumulator() {
        let mut s = PointerScrollState::default();

        // Standard mouse wheel detent (+120) paired with Axis(15.0) must emit exactly 1 step down (-1.0)
        s.on_axis(15.0);
        s.on_value120(120);
        assert_eq!(s.flush_frame(), (1, -1.0));
        assert_eq!(s.accumulator_y, 0.0);

        // Fractional high-resolution scroll wheel: 60 + 60 = 120 (1 step)
        s.on_value120(60);
        assert_eq!(s.flush_frame(), (0, 0.0));
        s.on_value120(60);
        assert_eq!(s.flush_frame(), (1, -1.0));
        assert_eq!(s.accumulator_y, 0.0);

        // Direction reversal resets fractional accumulator cleanly
        s.on_value120(60);
        assert_eq!(s.flush_frame(), (0, 0.0));
        s.on_value120(-120);
        assert_eq!(s.flush_frame(), (1, 1.0));
        assert_eq!(s.accumulator_y, 0.0);

        // Extreme values are bounded to MAX_AXIS_STEPS
        s.on_value120(120 * 5000);
        assert_eq!(s.flush_frame(), (PointerScrollState::MAX_AXIS_STEPS, -1.0));
    }

    #[test]
    fn test_pointer_scroll_state_discrete_and_continuous_fallback() {
        let mut s = PointerScrollState::default();

        // AxisDiscrete takes priority over Axis within the same pointer frame
        s.on_axis(30.0);
        s.on_discrete(-1);
        assert_eq!(s.flush_frame(), (1, 1.0));
        assert_eq!(s.accumulator_y, 0.0);

        // Continuous fallback uses 15.0 threshold
        s.on_axis(7.5);
        assert_eq!(s.flush_frame(), (0, 0.0));
        s.on_axis(7.5);
        assert_eq!(s.flush_frame(), (1, -1.0));
        assert_eq!(s.accumulator_y, 0.0);

        // AxisStop clears leftover fractional accumulator
        s.on_axis(10.0);
        assert_eq!(s.flush_frame(), (0, 0.0));
        assert!(s.accumulator_y > 0.0);
        s.on_axis_stop();
        assert_eq!(s.flush_frame(), (0, 0.0));
        assert_eq!(s.accumulator_y, 0.0);
    }

    #[test]
    fn test_pointer_scroll_state_touchpad_vs_wheel_flush_events() {
        let mut s = PointerScrollState::default();

        // Continuous touchpad Finger source preserves sub-15px deltas without quantization
        s.on_axis_source_wheel(false);
        s.on_axis(-4.5);
        let events = s.flush_events();
        assert_eq!(events.len(), 1);
        match events[0] {
            PlatformEvent::TouchpadScroll { delta_px } => {
                assert!((delta_px - 4.5).abs() < 1e-4, "got {delta_px}");
            }
            ref other => panic!("expected TouchpadScroll, got {other:?}"),
        }

        // Wheel source / AxisValue120 emits discrete MouseWheel notches
        s.on_axis_source_wheel(true);
        s.on_axis(15.0);
        s.on_value120(120);
        let wheel_events = s.flush_events();
        assert_eq!(wheel_events.len(), 1);
        match wheel_events[0] {
            PlatformEvent::MouseWheel { delta_y } => assert_eq!(delta_y, -1.0),
            ref other => panic!("expected MouseWheel, got {other:?}"),
        }
    }

    #[test]
    fn test_csd_drop_shadow_ring_and_states() {
        use crate::window::csd::CsdWindowState;
        assert!(CsdWindowState::ACTIVATED.show_drop_shadow());
        assert!(CsdWindowState::empty().show_drop_shadow());
        assert!(!CsdWindowState::MAXIMIZED.show_drop_shadow());
        assert!(!CsdWindowState::FULLSCREEN.show_drop_shadow());
        assert!(!CsdWindowState::TILED_LEFT.show_drop_shadow());
        assert!(!CsdWindowState::TILED_RIGHT.show_drop_shadow());

        let spec = crate::window::csd::CsdShadowSpec::default_mint();
        let m = ShadowMargin {
            top: spec.top,
            right: spec.right,
            bottom: spec.bottom,
            left: spec.left,
        };
        let (win_w, win_h) = (100u32, 80u32);
        let (buf_w, buf_h) = (win_w + m.left + m.right, win_h + m.top + m.bottom);

        let mut focused_buf = vec![0u32; (buf_w * buf_h) as usize];
        render_shadow_ring(
            &mut focused_buf,
            buf_w,
            buf_h,
            win_w,
            win_h,
            m,
            8.0,
            spec.focused,
        );

        let mut unfocused_buf = vec![0u32; (buf_w * buf_h) as usize];
        render_shadow_ring(
            &mut unfocused_buf,
            buf_w,
            buf_h,
            win_w,
            win_h,
            m,
            8.0,
            spec.unfocused,
        );

        // Pixels must be premultiplied pure black (RGB == 0)
        assert!(focused_buf.iter().all(|&p| (p & 0x00FFFFFF) == 0));

        // Signed distance directly above the top edge must be positive (outside the window)
        assert!(
            signed_dist_rounded_top_rect(
                m.left as f32 + win_w as f32 * 0.5,
                0.5,
                m.left as f32,
                m.top as f32,
                win_w as f32,
                win_h as f32,
                8.0
            ) > 0.0
        );

        // Top margin outer center (by = 0) must fade completely to 0 (no dark top block!)
        let top_outer_idx = (m.left + win_w / 2) as usize;
        assert_eq!((focused_buf[top_outer_idx] >> 24) & 0xFF, 0);

        // 1px above top edge must be lighter than 1px below bottom edge (offset_y > 0)
        let top_edge_idx = ((m.top - 1) * buf_w + m.left + win_w / 2) as usize;
        let a_top_edge = (focused_buf[top_edge_idx] >> 24) & 0xFF;

        // Shadow directly below window bottom center is subtle (<= 64) and stronger when focused
        let bot_idx = ((m.top + win_h + 1) * buf_w + m.left + win_w / 2) as usize;
        let a_focused = (focused_buf[bot_idx] >> 24) & 0xFF;
        let a_unfocused = (unfocused_buf[bot_idx] >> 24) & 0xFF;
        assert!(a_focused <= 64, "shadow too heavy: focused={a_focused}");
        assert!(a_focused > a_unfocused, "focused={a_focused}, unfocused={a_unfocused}");
        assert!(a_unfocused > 0);
        assert!(
            a_top_edge < a_focused,
            "top edge ({a_top_edge}) must be lighter than bottom edge ({a_focused})"
        );

        // All 4 far outer corner pixels fade smoothly to 0 (no clipping edge)
        assert_eq!((focused_buf[0] >> 24) & 0xFF, 0);
        assert_eq!((focused_buf[(buf_w - 1) as usize] >> 24) & 0xFF, 0);
        assert_eq!((focused_buf[(buf_h - 1) as usize * buf_w as usize] >> 24) & 0xFF, 0);

        // Positive offset_x must produce stronger shadow alpha on the right than on the left
        let mut shifted_layer = spec.focused;
        shifted_layer.offset_x = 4;
        let shifted_spec =
            crate::window::csd::CsdShadowSpec::from_layers(shifted_layer, spec.unfocused, None);
        let sm = ShadowMargin {
            top: shifted_spec.top,
            right: shifted_spec.right,
            bottom: shifted_spec.bottom,
            left: shifted_spec.left,
        };
        let (sbw, sbh) = (win_w + sm.left + sm.right, win_h + sm.top + sm.bottom);
        let mut shifted_buf = vec![0u32; (sbw * sbh) as usize];
        render_shadow_ring(
            &mut shifted_buf,
            sbw,
            sbh,
            win_w,
            win_h,
            sm,
            8.0,
            shifted_layer,
        );
        let mid_y = sm.top + win_h / 2;
        let left_a = (shifted_buf[(mid_y * sbw + sm.left - 2) as usize] >> 24) & 0xFF;
        let right_a = (shifted_buf[(mid_y * sbw + sm.left + win_w + 1) as usize] >> 24) & 0xFF;
        assert!(
            right_a > left_a,
            "positive offset_x must make right shadow ({right_a}) stronger than left ({left_a})"
        );
        assert_eq!((focused_buf[(buf_h * buf_w - 1) as usize] >> 24) & 0xFF, 0);
    }

    #[test]
    fn test_corner_compositing_and_spread_and_fractional_guard() {
        // Porter-Duff SRC OVER DST preserves underlying shadow alpha behind translucent edge
        let shadow_dst = 60u32 << 24;
        let aa_edge = (128u32 << 24) | (128u32 << 16) | (128u32 << 8) | 128u32;
        let out = composite_premul_over(aa_edge, shadow_dst);
        assert!(((out >> 24) & 0xFF) > 128, "composited alpha must include shadow behind edge");

        // Spread pushes solid peak_alpha further outward
        let mut layer = crate::window::csd::CsdShadowSpec::default_mint().focused;
        let no_spread = (shadow_pixel(2.0, layer) >> 24) & 0xFF;
        layer.spread = 3;
        let with_spread = (shadow_pixel(2.0, layer) >> 24) & 0xFF;
        assert_eq!(with_spread, layer.peak_alpha as u32);
        assert!(with_spread >= no_spread);

        // Interior top edge distance must be negative and bounded by py - ry
        let d = signed_dist_rounded_top_rect(50.0, 10.0, 0.0, 0.0, 100.0, 80.0, 8.0);
        assert!((d - (-10.0)).abs() < 1e-4, "expected -10.0, got {d}");

        // Without wp_viewporter, fractional scale rounds to integer so buffer dims stay divisible
        let mut state = WaylandState::new(800, 600);
        assert!(state.viewport.is_none());
        state.apply_scale_factor(1.5);
        assert_eq!(state.scale_factor, 2.0);
        assert_eq!(state.width, 1600);
        assert_eq!(state.height, 1200);
        assert_eq!(state.width % 2, 0);
        assert_eq!(state.height % 2, 0);
    }

    #[test]
    fn test_hidpi_pointer_and_menu_roundtrip() {
        let m_log = ShadowMargin {
            top: 10,
            right: 12,
            bottom: 14,
            left: 12,
        };
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (px, py) = logical_to_phys_pointer(112.0, 60.0, m_log, scale);
            assert!((px - 100.0 * scale).abs() < 1e-4);
            assert!((py - 50.0 * scale).abs() < 1e-4);
            let (mx, my) = phys_to_logical_menu(px.round() as i32, py.round() as i32, m_log, scale);
            assert_eq!(mx, 112);
            assert_eq!(my, 60);
        }
    }
}
