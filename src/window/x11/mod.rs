pub mod clipboard;
pub mod icon;
pub mod keysym;
pub mod shm;

use super::event::{CursorIcon, ElementState, ModifiersState, MouseButton, PlatformEvent};
use crate::platform::{CANONICAL_WM_CLASS_GENERAL, CANONICAL_WM_CLASS_INSTANCE};
use icon::get_net_wm_icon_data;
use shm::X11Framebuffer;
use std::cell::Cell;
use std::collections::VecDeque;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::sync::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ChangeWindowAttributesAux, ColormapAlloc, ConnectionExt as _, CreateWindowAux,
    EventMask, Gravity, VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub struct X11IncrTransfer {
    pub requestor: xproto::Window,
    pub property: xproto::Atom,
    pub target: xproto::Atom,
    pub data: Arc<String>,
    pub offset: usize,
    pub chunk_size: usize,
    pub started_at: std::time::Instant,
}

#[derive(Debug, Default, Clone, Copy)]
struct X11DndState {
    source_window: xproto::Window,
    version: u32,
    selected_target: xproto::Atom,
    last_root_x: i16,
    last_root_y: i16,
}

const XI_ALL_DEVICES: u16 = 0;
const XI_ALL_MASTER_DEVICES: u16 = 1;

#[inline]
fn fp1616_to_f64(fp: xinput::Fp1616) -> f64 {
    (fp as f64) / 65_536.0
}

#[inline]
fn fp3232_to_f64(fp: xinput::Fp3232) -> f64 {
    (fp.integral as f64) + (fp.frac as f64) / 4_294_967_296.0
}

#[inline]
fn push_cursor_moved_coalesced(events: &mut VecDeque<PlatformEvent>, x: f64, y: f64) {
    if let Some(PlatformEvent::CursorMoved {
        x: prev_x,
        y: prev_y,
    }) = events.back_mut()
    {
        *prev_x = x;
        *prev_y = y;
    } else {
        events.push_back(PlatformEvent::CursorMoved { x, y });
    }
}

#[inline]
fn push_xi2_motion_state(
    ev: &xinput::MotionEvent,
    modifiers: &mut ModifiersState,
    events: &mut VecDeque<PlatformEvent>,
) {
    let old_mods = *modifiers;
    *modifiers = X11Window::parse_modifiers((ev.mods.effective as u16).into());
    if *modifiers != old_mods {
        events.push_back(PlatformEvent::ModifiersChanged(*modifiers));
    }
    push_cursor_moved_coalesced(events, fp1616_to_f64(ev.event_x), fp1616_to_f64(ev.event_y));
}

#[inline]
fn is_touchpad_name(name_bytes: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(name_bytes).to_ascii_lowercase();
    lower.contains("touchpad")
        || lower.contains("trackpad")
        || lower.contains("synaptics")
        || lower.contains("elan")
        || lower.contains("bcm5974")
}

#[inline]
fn read_valuator_from_mask(
    valuator_mask: &[u32],
    axisvalues: &[xinput::Fp3232],
    valuator_num: u16,
) -> Option<f64> {
    let word_idx = (valuator_num / 32) as usize;
    let bit_idx = valuator_num % 32;
    let word = *valuator_mask.get(word_idx)?;
    let bit = 1u32 << bit_idx;
    if (word & bit) == 0 {
        return None;
    }
    let mut axis_idx = 0usize;
    for &w in valuator_mask.iter().take(word_idx) {
        axis_idx += w.count_ones() as usize;
    }
    let lower_mask = bit.wrapping_sub(1);
    axis_idx += (word & lower_mask).count_ones() as usize;
    axisvalues.get(axis_idx).copied().map(fp3232_to_f64)
}

#[derive(Debug, Clone)]
struct Xi2ScrollValuator {
    number: u16,
    increment: f64,
    last_value: Option<f64>,
}

#[derive(Debug, Clone, Default)]
struct Xi2DeviceScroll {
    is_touchpad: bool,
    valuators: Vec<Xi2ScrollValuator>,
}

#[derive(Debug, Default)]
struct Xi2ScrollTracker {
    enabled: bool,
    devices: ahash::AHashMap<u16, Xi2DeviceScroll>,
    last_source_id: Option<u16>,
    last_xi2_scroll_instant: Option<std::time::Instant>,
}

impl Xi2ScrollTracker {
    fn parse_classes(
        classes: &[xinput::DeviceClass],
        seed_values: bool,
    ) -> Vec<Xi2ScrollValuator> {
        let mut valuators = Vec::new();
        for cls in classes {
            if let xinput::DeviceClassData::Scroll(sc) = &cls.data
                && sc.scroll_type == xinput::ScrollType::VERTICAL
            {
                let inc = fp3232_to_f64(sc.increment);
                if inc.is_finite() && inc.abs() > 1e-6 {
                    let last_value = if seed_values {
                        classes.iter().find_map(|c| {
                            if let xinput::DeviceClassData::Valuator(v) = &c.data
                                && v.number == sc.number
                            {
                                let val = fp3232_to_f64(v.value);
                                if val.is_finite() {
                                    Some(val)
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };
                    valuators.push(Xi2ScrollValuator {
                        number: sc.number,
                        increment: inc,
                        last_value,
                    });
                }
            }
        }
        valuators
    }

    fn init_from_query(&mut self, infos: &[xinput::XIDeviceInfo]) {
        self.devices.clear();
        for info in infos {
            if !info.enabled {
                continue;
            }
            let valuators = Self::parse_classes(&info.classes, true);
            if !valuators.is_empty() {
                self.devices.insert(
                    info.deviceid,
                    Xi2DeviceScroll {
                        is_touchpad: is_touchpad_name(&info.name),
                        valuators,
                    },
                );
            }
        }
    }

    fn on_device_changed(&mut self, ev: &xinput::DeviceChangedEvent) {
        let sid = ev.sourceid;
        self.last_source_id = Some(sid);
        let valuators = Self::parse_classes(&ev.classes, true);
        if valuators.is_empty() {
            self.last_xi2_scroll_instant = None;
            return;
        }
        let was_touchpad = self
            .devices
            .get(&sid)
            .is_some_and(|d| d.is_touchpad);
        self.devices.insert(
            sid,
            Xi2DeviceScroll {
                is_touchpad: was_touchpad,
                valuators,
            },
        );
    }

    fn reset_valuators(&mut self) {
        for dev in self.devices.values_mut() {
            for v in &mut dev.valuators {
                v.last_value = None;
            }
        }
    }

    #[inline]
    fn should_suppress_core_scroll_button(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(t) = self.last_xi2_scroll_instant
            && t.elapsed() < std::time::Duration::from_millis(250)
        {
            return true;
        }
        if let Some(sid) = self.last_source_id
            && let Some(dev) = self.devices.get(&sid)
            && !dev.valuators.is_empty()
        {
            return true;
        }
        false
    }

    fn on_motion(&mut self, ev: &xinput::MotionEvent, out: &mut VecDeque<PlatformEvent>) {
        if !self.enabled || ev.valuator_mask.is_empty() || ev.axisvalues.is_empty() {
            return;
        }
        let sid = if ev.sourceid != 0 {
            ev.sourceid
        } else {
            ev.deviceid
        };
        let Some(dev) = self.devices.get_mut(&sid) else {
            return;
        };
        self.last_source_id = Some(sid);

        for v in &mut dev.valuators {
            let Some(val) = read_valuator_from_mask(&ev.valuator_mask, &ev.axisvalues, v.number)
            else {
                continue;
            };
            let Some(prev) = v.last_value else {
                v.last_value = Some(val);
                continue;
            };
            v.last_value = Some(val);
            let delta = val - prev;
            if !delta.is_finite() || delta == 0.0 {
                continue;
            }
            let notches = -delta / v.increment;
            if notches.abs() > 50.0 {
                continue;
            }
            self.last_xi2_scroll_instant = Some(std::time::Instant::now());
            let frac = notches.abs().fract();
            if frac > 0.001 && frac < 0.999 {
                dev.is_touchpad = true;
            }
            if dev.is_touchpad {
                let delta_px = (notches * 15.0).clamp(-2000.0, 2000.0) as f32;
                if delta_px != 0.0 {
                    out.push_back(PlatformEvent::TouchpadScroll { delta_px });
                }
            } else {
                let steps = notches.round() as i32;
                if steps != 0 {
                    let dir = if steps > 0 { 1.0 } else { -1.0 };
                    for _ in 0..steps.abs().min(50) {
                        out.push_back(PlatformEvent::MouseWheel { delta_y: dir });
                    }
                } else {
                    let delta_px = (notches * 15.0).clamp(-2000.0, 2000.0) as f32;
                    if delta_px != 0.0 {
                        out.push_back(PlatformEvent::TouchpadScroll { delta_px });
                    }
                }
            }
        }
    }
}

pub struct X11Window {
    pub conn: Arc<RustConnection>,
    pub window_id: xproto::Window,
    pub width: u32,
    pub height: u32,
    pub fb: X11Framebuffer,
    pub gc: xproto::Gcontext,
    pub visual: xproto::Visualid,
    pub depth: u8,
    pub colormap: Option<xproto::Colormap>,
    pub wm_delete_window: xproto::Atom,
    pub net_wm_sync_request: xproto::Atom,
    pub sync_counter: Option<sync::Counter>,
    pub pending_sync_value: Cell<Option<sync::Int64>>,
    pub has_presented_frame: bool,
    expose_y_range: Option<(u32, u32)>,
    pub net_wm_name: xproto::Atom,
    pub net_wm_icon_name: xproto::Atom,
    pub net_wm_icon: xproto::Atom,
    pub icon_applied: bool,
    pub utf8_string: xproto::Atom,
    pub text_plain_utf8_atom: xproto::Atom,
    pub text_plain_utf8_space_atom: xproto::Atom,
    pub text_plain_atom: xproto::Atom,
    pub text_atom: xproto::Atom,
    pub timestamp_atom: xproto::Atom,
    pub clipboard_atom: xproto::Atom,
    pub primary_atom: xproto::Atom,
    pub targets_atom: xproto::Atom,
    pub velox_selection_atom: xproto::Atom,
    pub incr_atom: xproto::Atom,
    pub xdnd_aware_atom: xproto::Atom,
    pub xdnd_enter_atom: xproto::Atom,
    pub xdnd_position_atom: xproto::Atom,
    pub xdnd_status_atom: xproto::Atom,
    pub xdnd_leave_atom: xproto::Atom,
    pub xdnd_drop_atom: xproto::Atom,
    pub xdnd_finished_atom: xproto::Atom,
    pub xdnd_selection_atom: xproto::Atom,
    pub xdnd_action_copy_atom: xproto::Atom,
    pub xdnd_type_list_atom: xproto::Atom,
    pub text_uri_list_atom: xproto::Atom,
    dnd_state: X11DndState,
    pub incr_transfers: Vec<X11IncrTransfer>,
    pub clipboard_provider: Arc<clipboard::X11ClipboardProvider>,
    pub pending_raw_events: Arc<Mutex<VecDeque<x11rb::protocol::Event>>>,
    pub modifiers: ModifiersState,
    pub is_visible: bool,
    pub root: xproto::Window,
    cursor_handle: Option<x11rb::cursor::Handle>,
    cursor_default: Option<xproto::Cursor>,
    cursor_text: Cell<Option<xproto::Cursor>>,
    cursor_pointer: Cell<Option<xproto::Cursor>>,
    cursor_col_resize: Cell<Option<xproto::Cursor>>,
    cursor_row_resize: Cell<Option<xproto::Cursor>>,
    cursor_nw_resize: Cell<Option<xproto::Cursor>>,
    cursor_ne_resize: Cell<Option<xproto::Cursor>>,
    cursor_sw_resize: Cell<Option<xproto::Cursor>>,
    cursor_se_resize: Cell<Option<xproto::Cursor>>,
    cursor_blank: Cell<Option<xproto::Cursor>>,
    current_cursor: Cell<CursorIcon>,
    pub cursor_visible: Cell<bool>,
    events: VecDeque<PlatformEvent>,
    keymap: Option<Vec<u32>>,
    keysyms_per_keycode: usize,
    min_keycode: u8,
    max_keycode: u8,
    cached_refresh_rate: Option<u32>,
    last_x11_time: Arc<AtomicU32>,
    xi2_scroll: Xi2ScrollTracker,
    disconnected: bool,
}

/// Find a 32-bit TrueColor visual supporting ARGB compositing with per-pixel alpha.
pub fn find_32bit_visual(
    conn: &RustConnection,
    screen_num: usize,
) -> Option<(xproto::Visualid, u8)> {
    let screen = conn.setup().roots.get(screen_num)?;
    for depth in &screen.allowed_depths {
        if depth.depth == 32 {
            for visual in &depth.visuals {
                if visual.class == VisualClass::TRUE_COLOR {
                    return Some((visual.visual_id, depth.depth));
                }
            }
        }
    }
    None
}

fn create_font_cursor(conn: &RustConnection, glyph: u16) -> Option<xproto::Cursor> {
    let font = conn.generate_id().ok()?;
    conn.open_font(font, b"cursor").ok()?;
    let cursor = conn.generate_id().ok()?;
    conn.create_glyph_cursor(
        cursor,
        font,
        font,
        glyph,
        glyph + 1,
        0,
        0,
        0,
        0xFFFF,
        0xFFFF,
        0xFFFF,
    )
    .ok()?;
    let _ = conn.close_font(font);
    Some(cursor)
}

fn create_blank_cursor(conn: &RustConnection, root: xproto::Window) -> Option<xproto::Cursor> {
    let pixmap = conn.generate_id().ok()?;
    conn.create_pixmap(1, pixmap, root, 1, 1).ok()?;
    let gc = conn.generate_id().ok()?;
    conn.create_gc(gc, pixmap, &xproto::CreateGCAux::new())
        .ok()?;
    let pad = (conn.setup().bitmap_format_scanline_pad / 8) as usize;
    let data = vec![0u8; pad.max(1)];
    let _ = conn.put_image(
        xproto::ImageFormat::XY_BITMAP,
        pixmap,
        gc,
        1,
        1,
        0,
        0,
        0,
        1,
        &data,
    );
    let cursor = conn.generate_id().ok()?;
    let res = conn.create_cursor(cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0);
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pixmap);
    if let Ok(cookie) = res {
        if cookie.check().is_ok() {
            return Some(cursor);
        }
    }
    None
}

fn load_xcursor_or_fallback(
    conn: &RustConnection,
    handle: Option<&x11rb::cursor::Handle>,
    names: &[&str],
    fallback_glyph: u16,
) -> Option<xproto::Cursor> {
    if let Some(handle) = handle {
        for name in names {
            if let Ok(cursor) = handle.load_cursor(conn, name) {
                if cursor != 0 {
                    return Some(cursor);
                }
            }
        }
    }
    create_font_cursor(conn, fallback_glyph)
}

fn notify_startup_complete(conn: &RustConnection, root: xproto::Window, startup_id: &str) {
    let msg = format!("remove: ID=\"{}\"", startup_id);
    let bytes = msg.as_bytes();
    let begin_atom = conn
        .intern_atom(false, b"_NET_STARTUP_INFO_BEGIN")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom);
    let info_atom = conn
        .intern_atom(false, b"_NET_STARTUP_INFO")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom);
    if let (Some(begin_atom), Some(info_atom)) = (begin_atom, info_atom) {
        for (i, chunk) in bytes.chunks(20).enumerate() {
            let mut data = [0u8; 20];
            data[..chunk.len()].copy_from_slice(chunk);
            let type_atom = if i == 0 { begin_atom } else { info_atom };
            let event = xproto::ClientMessageEvent {
                response_type: xproto::CLIENT_MESSAGE_EVENT,
                format: 8,
                sequence: 0,
                window: root,
                type_: type_atom,
                data: xproto::ClientMessageData::from(data),
            };
            let _ = conn.send_event(false, root, EventMask::PROPERTY_CHANGE, event);
        }
    }
}

impl X11Window {
    pub fn new(
        title: &str,
        width: u32,
        height: u32,
        bg_pixel: Option<u32>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (conn, screen_num) = RustConnection::connect(None)?;
        let conn = Arc::new(conn);
        let root = conn.setup().roots[screen_num].root;
        let root_visual = conn.setup().roots[screen_num].root_visual;
        let black_pixel = conn.setup().roots[screen_num].black_pixel;
        let window_id = conn.generate_id()?;
        let gc = conn.generate_id()?;

        let win_width = width.max(100);
        let win_height = height.max(100);

        let event_mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::FOCUS_CHANGE;

        // Try to find a 32-bit ARGB TrueColor visual for true alpha transparency
        let (visual, depth, colormap) =
            if let Some((vis32, depth32)) = find_32bit_visual(&conn, screen_num) {
                let colormap = conn.generate_id()?;
                conn.create_colormap(ColormapAlloc::NONE, colormap, root, vis32)?;
                (vis32, depth32, Some(colormap))
            } else {
                (root_visual, 24u8, None)
            };

        let db = x11rb::resource_manager::new_from_default(&conn).unwrap_or_default();

        // Pipeline all initial X11 roundtrip cookies together before awaiting replies.
        let cursor_handle_cookie = x11rb::cursor::Handle::new(&conn, screen_num, &db).ok();
        let net_wm_name_cookie = conn.intern_atom(false, b"_NET_WM_NAME")?;
        let net_wm_icon_name_cookie = conn.intern_atom(false, b"_NET_WM_ICON_NAME")?;
        let net_wm_icon_cookie = conn.intern_atom(false, b"_NET_WM_ICON")?;
        let net_wm_pid_cookie = conn.intern_atom(false, b"_NET_WM_PID")?;
        let utf8_string_cookie = conn.intern_atom(false, b"UTF8_STRING")?;
        let text_plain_utf8_cookie = conn.intern_atom(false, b"text/plain;charset=utf-8")?;
        let text_plain_utf8_space_cookie = conn.intern_atom(false, b"text/plain; charset=utf-8")?;
        let text_plain_cookie = conn.intern_atom(false, b"text/plain")?;
        let text_atom_cookie = conn.intern_atom(false, b"TEXT")?;
        let timestamp_atom_cookie = conn.intern_atom(false, b"TIMESTAMP")?;
        let clipboard_atom_cookie = conn.intern_atom(false, b"CLIPBOARD")?;
        let targets_atom_cookie = conn.intern_atom(false, b"TARGETS")?;
        let velox_selection_cookie = conn.intern_atom(false, b"_VELOX_SELECTION")?;
        let incr_atom_cookie = conn.intern_atom(false, b"INCR")?;
        let xdnd_aware_cookie = conn.intern_atom(false, b"XdndAware")?;
        let xdnd_enter_cookie = conn.intern_atom(false, b"XdndEnter")?;
        let xdnd_position_cookie = conn.intern_atom(false, b"XdndPosition")?;
        let xdnd_status_cookie = conn.intern_atom(false, b"XdndStatus")?;
        let xdnd_leave_cookie = conn.intern_atom(false, b"XdndLeave")?;
        let xdnd_drop_cookie = conn.intern_atom(false, b"XdndDrop")?;
        let xdnd_finished_cookie = conn.intern_atom(false, b"XdndFinished")?;
        let xdnd_selection_cookie = conn.intern_atom(false, b"XdndSelection")?;
        let xdnd_action_copy_cookie = conn.intern_atom(false, b"XdndActionCopy")?;
        let xdnd_type_list_cookie = conn.intern_atom(false, b"XdndTypeList")?;
        let text_uri_list_cookie = conn.intern_atom(false, b"text/uri-list")?;
        let wm_protocols_cookie = conn.intern_atom(false, b"WM_PROTOCOLS")?;
        let wm_delete_window_cookie = conn.intern_atom(false, b"WM_DELETE_WINDOW")?;
        let net_wm_sync_request_cookie = conn.intern_atom(false, b"_NET_WM_SYNC_REQUEST")?;
        let net_wm_sync_request_counter_cookie =
            conn.intern_atom(false, b"_NET_WM_SYNC_REQUEST_COUNTER")?;
        let startup_id_opt = std::env::var("DESKTOP_STARTUP_ID").ok();
        let net_startup_id_cookie = if startup_id_opt.is_some() {
            conn.intern_atom(false, b"_NET_STARTUP_ID").ok()
        } else {
            None
        };
        let sync_init_cookie = conn.sync_initialize(3, 1).ok();
        let shm_query_cookie = {
            use x11rb::protocol::shm::ConnectionExt as _;
            conn.shm_query_version().ok()
        };
        let min_keycode = conn.setup().min_keycode;
        let max_keycode = conn.setup().max_keycode;
        let keycode_count = ((max_keycode as u16)
            .saturating_sub(min_keycode as u16)
            .saturating_add(1))
        .min(255) as u8;
        let keymap_cookie = conn.get_keyboard_mapping(min_keycode, keycode_count).ok();
        let xkb_ext_cookie = {
            use x11rb::protocol::xkb::ConnectionExt as _;
            conn.xkb_use_extension(1, 0).ok()
        };
        let randr_cookie = {
            use x11rb::protocol::randr::ConnectionExt as _;
            conn.randr_get_screen_resources_current(root).ok()
        };
        let xi_version_cookie = conn.xinput_xi_query_version(2, 2).ok();
        let xi_devices_cookie = conn.xinput_xi_query_device(XI_ALL_DEVICES).ok();

        let cursor_handle = cursor_handle_cookie.and_then(|cookie| cookie.reply().ok());
        // Load only the default cursor at startup; secondary cursors lazy-load on first use.
        let cursor_default = load_xcursor_or_fallback(
            &conn,
            cursor_handle.as_ref(),
            &["left_ptr", "default", "arrow", "top_left_arrow"],
            68, // XC_left_ptr
        );

        let mut win_aux = CreateWindowAux::new()
            .event_mask(event_mask)
            .bit_gravity(Gravity::NORTH_WEST);
        if let Some(c) = cursor_default {
            win_aux = win_aux.cursor(c);
        }
        if let Some(cmap) = colormap {
            // When creating a window with depth different from root (e.g. 32 on 24-bit root),
            // X11 protocol mandates colormap and border_pixel to avoid BadMatch.
            let initial_bg = bg_pixel.unwrap_or(0xFF000000);
            win_aux = win_aux
                .colormap(cmap)
                .border_pixel(0)
                .background_pixel(initial_bg);
        } else {
            let initial_bg = bg_pixel.map(|p| p & 0x00FFFFFF).unwrap_or(black_pixel);
            win_aux = win_aux.background_pixel(initial_bg);
        }

        conn.create_window(
            depth,
            window_id,
            root,
            0,
            0,
            win_width.min(u16::MAX as u32) as u16,
            win_height.min(u16::MAX as u32) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &win_aux,
        )?;

        conn.create_gc(gc, window_id, &xproto::CreateGCAux::new())?;

        let mut xi2_scroll = Xi2ScrollTracker::default();
        let xi_ver_reply = xi_version_cookie.and_then(|c| c.reply().ok());
        let xi_dev_reply = if xi_ver_reply
            .as_ref()
            .is_some_and(|v| v.major_version > 2 || (v.major_version == 2 && v.minor_version >= 1))
        {
            let xi_mask = xinput::EventMask {
                deviceid: XI_ALL_MASTER_DEVICES,
                mask: vec![
                    xinput::XIEventMask::MOTION
                        | xinput::XIEventMask::DEVICE_CHANGED
                        | xinput::XIEventMask::ENTER,
                ],
            };
            if conn.xinput_xi_select_events(window_id, &[xi_mask]).is_ok() {
                xi2_scroll.enabled = true;
                xi_devices_cookie.and_then(|c| c.reply().ok())
            } else {
                drop(xi_devices_cookie);
                None
            }
        } else {
            drop(xi_devices_cookie);
            None
        };
        if let Some(dev_reply) = xi_dev_reply {
            xi2_scroll.init_from_query(&dev_reply.infos);
        }

        // Collect all pipelined intern_atom replies
        let net_wm_name = net_wm_name_cookie.reply()?.atom;
        let net_wm_icon_name = net_wm_icon_name_cookie.reply()?.atom;
        let net_wm_icon = net_wm_icon_cookie.reply()?.atom;
        let net_wm_pid = net_wm_pid_cookie.reply()?.atom;
        let utf8_string = utf8_string_cookie.reply()?.atom;
        let text_plain_utf8_atom = text_plain_utf8_cookie.reply()?.atom;
        let text_plain_utf8_space_atom = text_plain_utf8_space_cookie.reply()?.atom;
        let text_plain_atom = text_plain_cookie.reply()?.atom;
        let text_atom = text_atom_cookie.reply()?.atom;
        let timestamp_atom = timestamp_atom_cookie.reply()?.atom;
        let clipboard_atom = clipboard_atom_cookie.reply()?.atom;
        let targets_atom = targets_atom_cookie.reply()?.atom;
        let primary_atom = AtomEnum::PRIMARY.into();
        let velox_selection_atom = velox_selection_cookie.reply()?.atom;
        let incr_atom = incr_atom_cookie.reply()?.atom;
        let xdnd_aware_atom = xdnd_aware_cookie.reply()?.atom;
        let xdnd_enter_atom = xdnd_enter_cookie.reply()?.atom;
        let xdnd_position_atom = xdnd_position_cookie.reply()?.atom;
        let xdnd_status_atom = xdnd_status_cookie.reply()?.atom;
        let xdnd_leave_atom = xdnd_leave_cookie.reply()?.atom;
        let xdnd_drop_atom = xdnd_drop_cookie.reply()?.atom;
        let xdnd_finished_atom = xdnd_finished_cookie.reply()?.atom;
        let xdnd_selection_atom = xdnd_selection_cookie.reply()?.atom;
        let xdnd_action_copy_atom = xdnd_action_copy_cookie.reply()?.atom;
        let xdnd_type_list_atom = xdnd_type_list_cookie.reply()?.atom;
        let text_uri_list_atom = text_uri_list_cookie.reply()?.atom;

        // Advertise XDND v5 support on the window
        conn.change_property32(
            xproto::PropMode::REPLACE,
            window_id,
            xdnd_aware_atom,
            AtomEnum::ATOM,
            &[5u32],
        )?;

        // Set EWMH & ICCCM Title
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window_id,
            net_wm_name,
            utf8_string,
            title.as_bytes(),
        )?;
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;

        // Set EWMH & ICCCM Icon Name
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window_id,
            net_wm_icon_name,
            utf8_string,
            title.as_bytes(),
        )?;
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window_id,
            AtomEnum::WM_ICON_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;

        // Set WM_CLASS: instance_name \0 class_name \0 ("velox\0Velox\0")
        let mut class_bytes = Vec::new();
        class_bytes.extend_from_slice(CANONICAL_WM_CLASS_INSTANCE.as_bytes());
        class_bytes.push(0);
        class_bytes.extend_from_slice(CANONICAL_WM_CLASS_GENERAL.as_bytes());
        class_bytes.push(0);
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window_id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            &class_bytes,
        )?;

        // Set _NET_WM_PID
        let pid = std::process::id();
        conn.change_property32(
            xproto::PropMode::REPLACE,
            window_id,
            net_wm_pid,
            AtomEnum::CARDINAL,
            &[pid],
        )?;

        // Set WM_HINTS (input = true, normal state)
        conn.change_property32(
            xproto::PropMode::REPLACE,
            window_id,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[3, 1, 1, 0, 0, 0, 0, 0, window_id],
        )?;

        // Handle WM_DELETE_WINDOW and _NET_WM_SYNC_REQUEST
        let wm_protocols = wm_protocols_cookie.reply()?.atom;
        let wm_delete_window = wm_delete_window_cookie.reply()?.atom;
        let net_wm_sync_request_atom = net_wm_sync_request_cookie.reply()?.atom;
        let net_wm_sync_request_counter_atom = net_wm_sync_request_counter_cookie.reply()?.atom;

        let mut sync_counter: Option<sync::Counter> = None;
        let mut net_wm_sync_request: xproto::Atom = 0;

        let sync_supported = sync_init_cookie
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        if sync_supported
            && let Ok(counter) = conn.generate_id()
            && conn
                .sync_create_counter(counter, sync::Int64 { hi: 0, lo: 0 })
                .is_ok()
        {
            let _ = conn.change_property32(
                xproto::PropMode::REPLACE,
                window_id,
                net_wm_sync_request_counter_atom,
                AtomEnum::CARDINAL,
                &[counter],
            );
            sync_counter = Some(counter);
            net_wm_sync_request = net_wm_sync_request_atom;
        }

        if net_wm_sync_request != 0 {
            conn.change_property32(
                xproto::PropMode::REPLACE,
                window_id,
                wm_protocols,
                AtomEnum::ATOM,
                &[wm_delete_window, net_wm_sync_request],
            )?;
        } else {
            conn.change_property32(
                xproto::PropMode::REPLACE,
                window_id,
                wm_protocols,
                AtomEnum::ATOM,
                &[wm_delete_window],
            )?;
        }

        // Inform window manager of startup notification sequence if launched from desktop launcher
        if let Some(reply) = net_startup_id_cookie.and_then(|cookie| cookie.reply().ok())
            && let Some(startup_id) = startup_id_opt
        {
            let _ = conn.change_property8(
                xproto::PropMode::REPLACE,
                window_id,
                reply.atom,
                utf8_string,
                startup_id.as_bytes(),
            );
        }

        let has_shm = shm_query_cookie
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        // Defer mapping the window until set_visible(true) after initial frame draw
        // to achieve zero-flicker launch without transparent artifacts.
        let fb = X11Framebuffer::with_shm_support(&conn, win_width, win_height, depth, has_shm);

        let (keysyms_per_keycode, keymap) =
            if let Some(reply) = keymap_cookie.and_then(|cookie| cookie.reply().ok()) {
                (reply.keysyms_per_keycode as usize, Some(reply.keysyms))
            } else {
                (0, None)
            };

        // Enable XKB detectable auto-repeat so the X server generates clean KeyPress events
        // without synthetic interleaving KeyRelease events during hold-to-repeat.
        {
            use x11rb::protocol::xkb::{self, ConnectionExt as _};
            if let Some(reply) = xkb_ext_cookie.and_then(|cookie| cookie.reply().ok())
                && reply.supported
            {
                let _ = conn.xkb_per_client_flags(
                    xkb::ID::USE_CORE_KBD.into(),
                    xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT,
                    xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT,
                    xkb::BoolCtrl::default(),
                    xkb::BoolCtrl::default(),
                    xkb::BoolCtrl::default(),
                );
            }
        }

        let cached_refresh_rate = randr_cookie
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| {
                let screen = conn.setup().roots.get(screen_num)?;
                for mode in &reply.modes {
                    if mode.width == screen.width_in_pixels
                        && mode.height == screen.height_in_pixels
                    {
                        let htotal = mode.htotal;
                        let vtotal = mode.vtotal;
                        if htotal > 0 && vtotal > 0 {
                            let rate =
                                (mode.dot_clock as f64) / ((htotal as f64) * (vtotal as f64));
                            if rate > 30.0 && rate < 1000.0 {
                                return Some(rate.round() as u32);
                            }
                        }
                    }
                }
                None
            });

        let pending_raw_events = Arc::new(Mutex::new(VecDeque::new()));
        let last_x11_time = Arc::new(AtomicU32::new(x11rb::CURRENT_TIME));
        let clipboard_provider = Arc::new(clipboard::X11ClipboardProvider::new(
            Arc::clone(&conn),
            window_id,
            clipboard_atom,
            primary_atom,
            targets_atom,
            utf8_string,
            text_plain_utf8_atom,
            text_plain_utf8_space_atom,
            text_plain_atom,
            text_atom,
            velox_selection_atom,
            incr_atom,
            Arc::clone(&pending_raw_events),
            Arc::clone(&last_x11_time),
        ));
        crate::clipboard::clipboard::register_provider(clipboard_provider.clone());

        Ok(Self {
            conn,
            window_id,
            width: win_width,
            height: win_height,
            fb,
            gc,
            visual,
            depth,
            colormap,
            wm_delete_window,
            net_wm_sync_request,
            sync_counter,
            pending_sync_value: Cell::new(None),
            has_presented_frame: false,
            expose_y_range: None,
            net_wm_name,
            net_wm_icon_name,
            net_wm_icon,
            icon_applied: false,
            utf8_string,
            text_plain_utf8_atom,
            text_plain_utf8_space_atom,
            text_plain_atom,
            text_atom,
            timestamp_atom,
            clipboard_atom,
            primary_atom,
            targets_atom,
            velox_selection_atom,
            incr_atom,
            xdnd_aware_atom,
            xdnd_enter_atom,
            xdnd_position_atom,
            xdnd_status_atom,
            xdnd_leave_atom,
            xdnd_drop_atom,
            xdnd_finished_atom,
            xdnd_selection_atom,
            xdnd_action_copy_atom,
            xdnd_type_list_atom,
            text_uri_list_atom,
            dnd_state: X11DndState::default(),
            incr_transfers: Vec::new(),
            clipboard_provider,
            pending_raw_events,
            modifiers: ModifiersState::empty(),
            is_visible: false,
            root,
            cursor_handle,
            cursor_default,
            cursor_text: Cell::new(None),
            cursor_pointer: Cell::new(None),
            cursor_col_resize: Cell::new(None),
            cursor_row_resize: Cell::new(None),
            cursor_nw_resize: Cell::new(None),
            cursor_ne_resize: Cell::new(None),
            cursor_sw_resize: Cell::new(None),
            cursor_se_resize: Cell::new(None),
            cursor_blank: Cell::new(None),
            current_cursor: Cell::new(CursorIcon::Default),
            cursor_visible: Cell::new(true),
            events: VecDeque::new(),
            keymap,
            keysyms_per_keycode,
            min_keycode,
            max_keycode,
            cached_refresh_rate,
            last_x11_time,
            xi2_scroll,
            disconnected: false,
        })
    }

    pub fn set_visible(&mut self, visible: bool) {
        if self.is_visible == visible {
            return;
        }
        self.is_visible = visible;
        if visible {
            let _ = self.conn.map_window(self.window_id);
            self.fb
                .present(&self.conn, self.window_id, self.gc, self.visual);

            // Signal startup notification completion to WM/desktop environment (stops loading spinner)
            if let Some(startup_id) = crate::window::desktop::take_startup_id() {
                notify_startup_complete(&self.conn, self.root, &startup_id);
            }

            let _ = self.conn.flush();
        } else {
            let _ = self.conn.unmap_window(self.window_id);
            let _ = self.conn.flush();
        }
    }

    pub fn set_background_pixel(&self, bg_pixel: u32) {
        let aux = ChangeWindowAttributesAux::new().background_pixel(bg_pixel);
        let _ = self.conn.change_window_attributes(self.window_id, &aux);
        let _ = self.conn.flush();
    }

    pub fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        self.conn.stream().as_raw_fd()
    }

    pub fn set_title(&self, title: &str) {
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            self.window_id,
            self.net_wm_name,
            self.utf8_string,
            title.as_bytes(),
        );
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            self.window_id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        );
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            self.window_id,
            self.net_wm_icon_name,
            self.utf8_string,
            title.as_bytes(),
        );
        let _ = self.conn.change_property8(
            xproto::PropMode::REPLACE,
            self.window_id,
            AtomEnum::WM_ICON_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        );
        let _ = self.conn.flush();
    }

    pub fn set_urgent(&self, urgent: bool) {
        let mut flags: u32 = 3; // InputHint (1) | StateHint (2)
        if urgent {
            flags |= 1 << 8; // XUrgencyHint (256)
        }
        let _ = self.conn.change_property32(
            xproto::PropMode::REPLACE,
            self.window_id,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[flags, 1, 1, 0, 0, 0, 0, 0, self.window_id],
        );
        let _ = self.conn.flush();
    }

    pub fn ring_bell(&self) {
        let _ = self.conn.bell(0);
        let _ = self.conn.flush();
    }

    pub fn finish_deferred_init(&mut self) {
        if !self.icon_applied {
            self.icon_applied = true;
            let icon_data = get_net_wm_icon_data();
            if !icon_data.is_empty() {
                let _ = self.conn.change_property32(
                    xproto::PropMode::REPLACE,
                    self.window_id,
                    self.net_wm_icon,
                    AtomEnum::CARDINAL,
                    icon_data,
                );
                let _ = self.conn.flush();
            }
        }
    }

    pub fn set_cursor(&self, icon: CursorIcon) {
        self.current_cursor.set(icon);
        if self.cursor_visible.get() {
            self.apply_cursor_icon(icon);
        }
    }

    pub fn set_cursor_visible(&self, visible: bool) {
        if self.cursor_visible.get() == visible {
            return;
        }
        self.cursor_visible.set(visible);
        if visible {
            self.apply_cursor_icon(self.current_cursor.get());
        } else {
            let blank = self.cursor_blank.get().or_else(|| {
                let c = create_blank_cursor(&self.conn, self.root);
                self.cursor_blank.set(c);
                c
            });
            if let Some(blank) = blank {
                let aux = ChangeWindowAttributesAux::new().cursor(blank);
                let _ = self.conn.change_window_attributes(self.window_id, &aux);
                let _ = self.conn.flush();
            }
        }
    }

    fn apply_cursor_icon(&self, icon: CursorIcon) {
        let cid = match icon {
            CursorIcon::Default => self.cursor_default,
            CursorIcon::Text => self.cursor_text.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &["xterm", "text", "ibeam"],
                    152,
                );
                self.cursor_text.set(c);
                c
            }),
            CursorIcon::Pointer => self.cursor_pointer.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &["pointer", "pointing_hand", "hand2", "hand1"],
                    58,
                );
                self.cursor_pointer.set(c);
                c
            }),
            CursorIcon::ColResize => self.cursor_col_resize.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &[
                        "col-resize",
                        "sb_h_double_arrow",
                        "ew-resize",
                        "h_double_arrow",
                        "split_h",
                    ],
                    108,
                );
                self.cursor_col_resize.set(c);
                c
            }),
            CursorIcon::RowResize => self.cursor_row_resize.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &[
                        "row-resize",
                        "sb_v_double_arrow",
                        "ns-resize",
                        "v_double_arrow",
                        "split_v",
                    ],
                    116,
                );
                self.cursor_row_resize.set(c);
                c
            }),
            CursorIcon::NwResize => self.cursor_nw_resize.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &["nw-resize", "top_left_corner", "nwse-resize"],
                    134,
                );
                self.cursor_nw_resize.set(c);
                c
            }),
            CursorIcon::NeResize => self.cursor_ne_resize.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &["ne-resize", "top_right_corner", "nesw-resize"],
                    136,
                );
                self.cursor_ne_resize.set(c);
                c
            }),
            CursorIcon::SwResize => self.cursor_sw_resize.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &["sw-resize", "bottom_left_corner", "nesw-resize"],
                    12,
                );
                self.cursor_sw_resize.set(c);
                c
            }),
            CursorIcon::SeResize => self.cursor_se_resize.get().or_else(|| {
                let c = load_xcursor_or_fallback(
                    &self.conn,
                    self.cursor_handle.as_ref(),
                    &["se-resize", "bottom_right_corner", "nwse-resize"],
                    14,
                );
                self.cursor_se_resize.set(c);
                c
            }),
        };
        if let Some(cid) = cid {
            let aux = ChangeWindowAttributesAux::new().cursor(cid);
            let _ = self.conn.change_window_attributes(self.window_id, &aux);
            let _ = self.conn.flush();
        }
    }

    pub fn set_opacity(&self, opacity: f32) {
        if self.colormap.is_none() {
            // Depth 24 fallback: set _NET_WM_WINDOW_OPACITY for window-level opacity
            if let Ok(cookie) = self.conn.intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
                && let Ok(reply) = cookie.reply()
            {
                let op = opacity.clamp(0.0, 1.0);
                let cardinal = (op * (u32::MAX as f32)).round() as u32;
                let _ = self.conn.change_property32(
                    xproto::PropMode::REPLACE,
                    self.window_id,
                    reply.atom,
                    AtomEnum::CARDINAL,
                    &[cardinal],
                );
                let _ = self.conn.flush();
            }
        }
    }

    /// Acknowledges any pending `_NET_WM_SYNC_REQUEST` counter value to the compositor.
    #[inline]
    pub fn ack_pending_sync(&self) {
        if let (Some(counter), Some(val)) = (self.sync_counter, self.pending_sync_value.take()) {
            let _ = self.conn.sync_set_counter(counter, val);
            let _ = self.conn.flush();
        }
    }

    /// Frees the inactive SHM back-buffer slot when the window loses focus.
    pub fn release_memory(&mut self) {
        self.fb.release_inactive_slot(&self.conn);
        let _ = self.conn.flush();
    }

    pub fn present_frame(
        &mut self,
        src_pixels: &[u32],
        src_stride: usize,
        damage: Option<crate::window::DamageRect>,
    ) {
        let Some(rect) = damage else {
            self.ack_pending_sync();
            return;
        };
        if rect.width == 0 || rect.height == 0 || self.width == 0 || self.height == 0 {
            self.ack_pending_sync();
            return;
        }

        let damaged_y = rect.y.min(self.height);
        let damaged_h = rect.height.min(self.height.saturating_sub(damaged_y));
        if damaged_h == 0 {
            self.ack_pending_sync();
            return;
        }

        let dest_stride = self.width as usize;
        let is_full_frame = damaged_y == 0 && damaged_h == self.height;
        let stride_mismatch = src_stride != dest_stride;
        let dimension_mismatch = self.fb.width != self.width || self.fb.height != self.height;

        // Only double-buffer swap on full-frame / resize / stride-transition presents.
        // Partial updates (typing, cursor blink) stay on the active slot so only the damaged
        // rows are copied (KB instead of MB) and the slot remains complete for Expose events.
        if is_full_frame || stride_mismatch || dimension_mismatch {
            if let Err(e) = self.fb.prepare_next_slot(&self.conn, self.width, self.height) {
                log::warn!("Failed to prepare X11 framebuffer slot: {e}");
                self.ack_pending_sync();
                return;
            }
        } else if let Err(e) = self.fb.resize(&self.conn, self.width, self.height) {
            log::warn!("Failed to ensure X11 framebuffer size: {e}");
            self.ack_pending_sync();
            return;
        }

        let needs_full_copy =
            is_full_frame || stride_mismatch || !self.fb.active_slot_has_complete_frame();

        if !stride_mismatch {
            let dest = self.fb.pixels_mut();
            if needs_full_copy {
                let copy_len = dest.len().min(src_pixels.len());
                dest[..copy_len].copy_from_slice(&src_pixels[..copy_len]);
                self.fb.set_active_slot_complete_frame(true);
            } else {
                if let Some((start_px, end_px)) = compute_partial_copy_range(
                    damaged_y,
                    damaged_h,
                    dest_stride,
                    src_pixels.len(),
                    dest.len(),
                ) {
                    dest[start_px..end_px].copy_from_slice(&src_pixels[start_px..end_px]);
                }
                self.fb.mark_other_slot_stale();
            }

            self.fb.present_damaged(
                &self.conn,
                self.window_id,
                self.gc,
                self.visual,
                damaged_y,
                damaged_h,
            );
        } else {
            // Source stride does not match destination window stride (e.g. during resize transitions).
            // Copy row-by-row with bounds clipping so pixels never shear diagonally!
            let copy_w = src_stride.min(dest_stride);
            let dest = self.fb.pixels_mut();
            for row in 0..self.height as usize {
                let src_start = row * src_stride;
                let dst_start = row * dest_stride;
                if src_start + copy_w <= src_pixels.len() && dst_start + copy_w <= dest.len() {
                    dest[dst_start..dst_start + copy_w]
                        .copy_from_slice(&src_pixels[src_start..src_start + copy_w]);
                }
            }
            self.fb.set_active_slot_complete_frame(true);

            self.fb.present_damaged(
                &self.conn,
                self.window_id,
                self.gc,
                self.visual,
                0,
                self.height,
            );
        }

        self.has_presented_frame = true;
        self.ack_pending_sync();
    }

    #[inline]
    pub fn detect_display_refresh_rate(&self) -> Option<u32> {
        if let Some(rate) = self.cached_refresh_rate {
            return Some(rate);
        }
        use x11rb::protocol::randr::ConnectionExt as _;
        let screen = self.conn.setup().roots.first()?;
        let cookie = self
            .conn
            .randr_get_screen_resources_current(screen.root)
            .ok()?;
        let reply = cookie.reply().ok()?;
        for mode in &reply.modes {
            if mode.width == screen.width_in_pixels && mode.height == screen.height_in_pixels {
                let htotal = mode.htotal;
                let vtotal = mode.vtotal;
                if htotal > 0 && vtotal > 0 {
                    let rate = (mode.dot_clock as f64) / ((htotal as f64) * (vtotal as f64));
                    if rate > 30.0 && rate < 1000.0 {
                        return Some(rate.round() as u32);
                    }
                }
            }
        }
        None
    }

    #[inline]
    pub fn flush(&self) {
        let _ = self.conn.flush();
    }

    #[inline]
    pub fn post_close_requested(&mut self) {
        self.events.push_back(PlatformEvent::CloseRequested);
    }

    pub fn has_pending_events(&mut self) -> bool {
        if !self.events.is_empty() {
            return true;
        }
        if !self
            .pending_raw_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            return true;
        }
        if self.disconnected {
            return false;
        }
        match self.conn.poll_for_event() {
            Ok(Some(raw_event)) => {
                self.pending_raw_events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push_back(raw_event);
                true
            }
            Ok(None) => false,
            Err(err) => {
                log::warn!("X11 connection error while checking events: {err}");
                self.disconnected = true;
                self.events.push_back(PlatformEvent::CloseRequested);
                true
            }
        }
    }

    #[inline]
    pub fn is_disconnected(&self) -> bool {
        self.disconnected
    }

    pub fn poll_event(&mut self) -> Option<PlatformEvent> {
        if let Some(event) = self.events.pop_front() {
            return Some(event);
        }

        // Process any raw events deferred during synchronous clipboard operations
        loop {
            let deferred = self
                .pending_raw_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            match deferred {
                Some(raw_event) => self.handle_raw_event(raw_event),
                None => break,
            }
        }

        if !self.disconnected {
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(raw_event)) => {
                        if let x11rb::protocol::Event::KeyRelease(ref rel_ev) = raw_event {
                            // If detectable auto-repeat is unavailable, the X server generates an artificial
                            // KeyRelease event immediately preceding each auto-repeat KeyPress with identical timestamp.
                            match self.conn.poll_for_event() {
                                Ok(Some(next_raw)) => {
                                    if let x11rb::protocol::Event::KeyPress(ref press_ev) = next_raw
                                        && press_ev.detail == rel_ev.detail
                                        && press_ev.time == rel_ev.time
                                    {
                                        // Suppress artificial auto-repeat KeyRelease and dispatch only the KeyPress
                                        self.handle_raw_event(next_raw);
                                        continue;
                                    }
                                    self.handle_raw_event(raw_event);
                                    self.handle_raw_event(next_raw);
                                    continue;
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    self.handle_raw_event(raw_event);
                                    log::warn!("X11 connection lost during event poll: {err}");
                                    self.disconnected = true;
                                    self.events.push_back(PlatformEvent::CloseRequested);
                                    break;
                                }
                            }
                        }
                        self.handle_raw_event(raw_event);
                    }
                    Ok(None) => break,
                    Err(err) => {
                        log::warn!("X11 connection lost during event poll: {err}");
                        self.disconnected = true;
                        self.events.push_back(PlatformEvent::CloseRequested);
                        break;
                    }
                }
            }
        }

        self.events.pop_front()
    }

    fn handle_raw_event(&mut self, raw_event: x11rb::protocol::Event) {
        match raw_event {
            x11rb::protocol::Event::ConfigureNotify(ev) => {
                let w = ev.width as u32;
                let h = ev.height as u32;
                if w != self.width || h != self.height {
                    self.width = w;
                    self.height = h;
                    if let Some(PlatformEvent::Resized { width, height }) = self.events.back_mut() {
                        *width = w;
                        *height = h;
                    } else {
                        self.events.push_back(PlatformEvent::Resized {
                            width: w,
                            height: h,
                        });
                    }
                }
            }
            x11rb::protocol::Event::Expose(ev) => {
                let ey0 = ev.y as u32;
                let ey1 = ey0.saturating_add(ev.height as u32);
                self.expose_y_range = Some(match self.expose_y_range {
                    Some((min_y, max_y)) => (min_y.min(ey0), max_y.max(ey1)),
                    None => (ey0, ey1),
                });
                if ev.count == 0 {
                    let (y0, y1) = self.expose_y_range.take().unwrap_or((0, self.height));
                    let has_pending_resize = self
                        .events
                        .iter()
                        .any(|e| matches!(e, PlatformEvent::Resized { .. }));
                    if !has_pending_resize {
                        if self.has_presented_frame
                            && self.fb.width == self.width
                            && self.fb.height == self.height
                            && self.fb.active_slot_has_complete_frame()
                        {
                            let h = y1.saturating_sub(y0);
                            if h > 0 {
                                self.fb.present_damaged(
                                    &self.conn,
                                    self.window_id,
                                    self.gc,
                                    self.visual,
                                    y0,
                                    h,
                                );
                            }
                        } else {
                            self.events.push_back(PlatformEvent::RedrawRequested);
                        }
                    }
                }
            }
            x11rb::protocol::Event::ClientMessage(ev) => {
                let data32 = ev.data.as_data32();
                if data32[0] == self.wm_delete_window {
                    self.events.push_back(PlatformEvent::CloseRequested);
                } else if self.net_wm_sync_request != 0 && data32[0] == self.net_wm_sync_request {
                    self.pending_sync_value.set(Some(sync::Int64 {
                        lo: data32[2],
                        hi: data32[3] as i32,
                    }));
                } else if ev.type_ == self.xdnd_enter_atom {
                    self.handle_xdnd_enter(data32);
                } else if ev.type_ == self.xdnd_position_atom {
                    self.handle_xdnd_position(data32);
                } else if ev.type_ == self.xdnd_leave_atom {
                    if data32[0] == self.dnd_state.source_window {
                        self.dnd_state = X11DndState::default();
                    }
                } else if ev.type_ == self.xdnd_drop_atom {
                    self.handle_xdnd_drop(data32);
                }
            }
            x11rb::protocol::Event::KeyPress(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                let old_mods = self.modifiers;
                let mut mods = Self::parse_modifiers(ev.state);
                if let Some(m) = self.modifier_for_keycode(ev.detail) {
                    mods.insert(m);
                }
                self.modifiers = mods;
                if self.modifiers != old_mods {
                    self.events
                        .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
                }
                let (key, text) = self.lookup_key(ev.detail, ev.state);
                if let Some(key) = key {
                    self.events.push_back(PlatformEvent::KeyPressed {
                        key,
                        text,
                        modifiers: self.modifiers,
                    });
                }
            }
            x11rb::protocol::Event::KeyRelease(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                let old_mods = self.modifiers;
                let mut mods = Self::parse_modifiers(ev.state);
                if let Some(m) = self.modifier_for_keycode(ev.detail) {
                    mods.remove(m);
                }
                self.modifiers = mods;
                if self.modifiers != old_mods {
                    self.events
                        .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
                }
                let (key, _) = self.lookup_key(ev.detail, ev.state);
                if let Some(key) = key {
                    self.events.push_back(PlatformEvent::KeyReleased {
                        key,
                        modifiers: self.modifiers,
                    });
                }
            }
            x11rb::protocol::Event::MotionNotify(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                let old_mods = self.modifiers;
                self.modifiers = Self::parse_modifiers(ev.state);
                if self.modifiers != old_mods {
                    self.events
                        .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
                }
                if let Some(PlatformEvent::CursorMoved { x, y }) = self.events.back_mut() {
                    *x = ev.event_x as f64;
                    *y = ev.event_y as f64;
                } else {
                    self.events.push_back(PlatformEvent::CursorMoved {
                        x: ev.event_x as f64,
                        y: ev.event_y as f64,
                    });
                }
            }
            x11rb::protocol::Event::ButtonPress(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                let old_mods = self.modifiers;
                self.modifiers = Self::parse_modifiers(ev.state);
                if self.modifiers != old_mods {
                    self.events
                        .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
                }
                if let Some(PlatformEvent::CursorMoved { x, y }) = self.events.back_mut() {
                    *x = ev.event_x as f64;
                    *y = ev.event_y as f64;
                } else {
                    self.events.push_back(PlatformEvent::CursorMoved {
                        x: ev.event_x as f64,
                        y: ev.event_y as f64,
                    });
                }
                match ev.detail {
                    4 => {
                        if !self.xi2_scroll.should_suppress_core_scroll_button() {
                            self.events
                                .push_back(PlatformEvent::MouseWheel { delta_y: 1.0 });
                        }
                    }
                    5 => {
                        if !self.xi2_scroll.should_suppress_core_scroll_button() {
                            self.events
                                .push_back(PlatformEvent::MouseWheel { delta_y: -1.0 });
                        }
                    }
                    1 => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Pressed,
                        button: MouseButton::Left,
                    }),
                    2 => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Pressed,
                        button: MouseButton::Middle,
                    }),
                    3 => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Pressed,
                        button: MouseButton::Right,
                    }),
                    other => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Pressed,
                        button: MouseButton::Other(other as u16),
                    }),
                }
            }
            x11rb::protocol::Event::ButtonRelease(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                let old_mods = self.modifiers;
                self.modifiers = Self::parse_modifiers(ev.state);
                if self.modifiers != old_mods {
                    self.events
                        .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
                }
                if let Some(PlatformEvent::CursorMoved { x, y }) = self.events.back_mut() {
                    *x = ev.event_x as f64;
                    *y = ev.event_y as f64;
                } else {
                    self.events.push_back(PlatformEvent::CursorMoved {
                        x: ev.event_x as f64,
                        y: ev.event_y as f64,
                    });
                }
                match ev.detail {
                    1 => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Released,
                        button: MouseButton::Left,
                    }),
                    2 => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Released,
                        button: MouseButton::Middle,
                    }),
                    3 => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Released,
                        button: MouseButton::Right,
                    }),
                    4 | 5 => {}
                    other => self.events.push_back(PlatformEvent::MouseInput {
                        state: ElementState::Released,
                        button: MouseButton::Other(other as u16),
                    }),
                }
            }
            x11rb::protocol::Event::FocusIn(ev) => {
                if !matches!(ev.mode, xproto::NotifyMode::GRAB | xproto::NotifyMode::UNGRAB) {
                    self.xi2_scroll.reset_valuators();
                    crate::clipboard::clipboard::register_provider(self.clipboard_provider.clone());
                    self.events.push_back(PlatformEvent::Focused(true));
                }
            }
            x11rb::protocol::Event::XinputEnter(ev) => {
                self.xi2_scroll.reset_valuators();
                if ev.mode == xinput::NotifyMode::NORMAL {
                    push_cursor_moved_coalesced(
                        &mut self.events,
                        fp1616_to_f64(ev.event_x),
                        fp1616_to_f64(ev.event_y),
                    );
                }
            }
            x11rb::protocol::Event::XinputDeviceChanged(ev) => {
                self.xi2_scroll.on_device_changed(&ev);
            }
            x11rb::protocol::Event::XinputMotion(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                push_xi2_motion_state(&ev, &mut self.modifiers, &mut self.events);
                self.xi2_scroll.on_motion(&ev, &mut self.events);
            }
            x11rb::protocol::Event::FocusOut(ev) => {
                if !matches!(ev.mode, xproto::NotifyMode::GRAB | xproto::NotifyMode::UNGRAB) {
                    let old_mods = self.modifiers;
                    self.modifiers = ModifiersState::empty();
                    if self.modifiers != old_mods {
                        self.events
                            .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
                    }
                    self.events.push_back(PlatformEvent::Focused(false));
                }
            }
            x11rb::protocol::Event::MappingNotify(ev) => {
                if ev.request == xproto::Mapping::KEYBOARD
                    || ev.request == xproto::Mapping::MODIFIER
                {
                    self.refresh_keyboard_mapping();
                }
            }
            x11rb::protocol::Event::SelectionRequest(ev) => {
                let target_prop = if ev.property == AtomEnum::NONE.into() {
                    ev.target
                } else {
                    ev.property
                };
                let mut reply_prop: xproto::Atom = AtomEnum::NONE.into();

                if ev.target == self.targets_atom {
                    let base = clipboard::supported_targets(
                        self.targets_atom,
                        self.utf8_string,
                        self.text_plain_utf8_atom,
                        self.text_plain_atom,
                    );
                    let targets = [
                        base[0],
                        base[1],
                        base[2],
                        self.text_plain_utf8_space_atom,
                        base[3],
                        self.text_atom,
                        base[4],
                        self.timestamp_atom,
                    ];
                    if self
                        .conn
                        .change_property32(
                            xproto::PropMode::REPLACE,
                            ev.requestor,
                            target_prop,
                            AtomEnum::ATOM,
                            &targets,
                        )
                        .is_ok()
                    {
                        reply_prop = target_prop;
                    }
                } else if ev.target == self.timestamp_atom
                    && (ev.selection == self.primary_atom || ev.selection == self.clipboard_atom)
                {
                    let owner_ts = if ev.selection == self.primary_atom {
                        self.clipboard_provider
                            .primary_owner_time
                            .load(Ordering::Acquire)
                    } else {
                        self.clipboard_provider
                            .clipboard_owner_time
                            .load(Ordering::Acquire)
                    };
                    let ts = if owner_ts != 0 {
                        owner_ts
                    } else {
                        self.last_x11_time.load(Ordering::Acquire)
                    };
                    if self
                        .conn
                        .change_property32(
                            xproto::PropMode::REPLACE,
                            ev.requestor,
                            target_prop,
                            AtomEnum::INTEGER,
                            &[ts],
                        )
                        .is_ok()
                    {
                        reply_prop = target_prop;
                    }
                } else if (clipboard::is_supported_text_target(
                    ev.target,
                    self.utf8_string,
                    self.text_plain_utf8_atom,
                    self.text_plain_atom,
                ) || ev.target == self.text_plain_utf8_space_atom
                    || ev.target == self.text_atom)
                    && (ev.selection == self.primary_atom || ev.selection == self.clipboard_atom)
                {
                    let reply_type = if ev.target == self.text_atom {
                        self.utf8_string
                    } else {
                        ev.target
                    };
                    let text = if ev.selection == self.primary_atom {
                        Arc::clone(
                            &*self
                                .clipboard_provider
                                .stored_primary
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        )
                    } else {
                        Arc::clone(
                            &*self
                                .clipboard_provider
                                .stored_clipboard
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        )
                    };
                    let max_direct = self
                        .conn
                        .maximum_request_bytes()
                        .saturating_sub(256)
                        .clamp(4096, 256 * 1024);
                    if text.len() <= max_direct {
                        if self
                            .conn
                            .change_property8(
                                xproto::PropMode::REPLACE,
                                ev.requestor,
                                target_prop,
                                reply_type,
                                text.as_bytes(),
                            )
                            .is_ok()
                        {
                            reply_prop = target_prop;
                        }
                    } else {
                        // Use ICCCM INCR protocol for large selections so we never exceed
                        // maximum request size or stall the X11 socket on a single huge write.
                        self.incr_transfers
                            .retain(|t| t.started_at.elapsed() < std::time::Duration::from_secs(10));
                        self.incr_transfers.retain(|t| {
                            !(t.requestor == ev.requestor && t.property == target_prop)
                        });
                        if ev.requestor != self.window_id {
                            let _ = self.conn.change_window_attributes(
                                ev.requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            );
                        }
                        let lower_bound = text.len().min(u32::MAX as usize) as u32;
                        if self
                            .conn
                            .change_property32(
                                xproto::PropMode::REPLACE,
                                ev.requestor,
                                target_prop,
                                self.incr_atom,
                                &[lower_bound],
                            )
                            .is_ok()
                        {
                            self.incr_transfers.push(X11IncrTransfer {
                                requestor: ev.requestor,
                                property: target_prop,
                                target: reply_type,
                                data: text,
                                offset: 0,
                                chunk_size: max_direct,
                                started_at: std::time::Instant::now(),
                            });
                            reply_prop = target_prop;
                        }
                    }
                }

                let notify = xproto::SelectionNotifyEvent {
                    response_type: xproto::SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: ev.time,
                    requestor: ev.requestor,
                    selection: ev.selection,
                    target: ev.target,
                    property: reply_prop,
                };
                let _ = self
                    .conn
                    .send_event(false, ev.requestor, EventMask::NO_EVENT, notify);
                let _ = self.conn.flush();
            }
            x11rb::protocol::Event::PropertyNotify(ev) => {
                if ev.time != 0 {
                    self.last_x11_time.store(ev.time, Ordering::Release);
                }
                if ev.state == xproto::Property::DELETE
                    && let Some(pos) = self
                        .incr_transfers
                        .iter()
                        .position(|t| t.requestor == ev.window && t.property == ev.atom)
                {
                    let finished = {
                        let t = &mut self.incr_transfers[pos];
                        let bytes = t.data.as_bytes();
                        if t.offset < bytes.len() {
                            let end = (t.offset + t.chunk_size).min(bytes.len());
                            let _ = self.conn.change_property8(
                                xproto::PropMode::REPLACE,
                                t.requestor,
                                t.property,
                                t.target,
                                &bytes[t.offset..end],
                            );
                            t.offset = end;
                            t.started_at = std::time::Instant::now();
                            false
                        } else {
                            let _ = self.conn.change_property8(
                                xproto::PropMode::REPLACE,
                                t.requestor,
                                t.property,
                                t.target,
                                &[],
                            );
                            true
                        }
                    };
                    if finished {
                        self.incr_transfers.swap_remove(pos);
                    }
                    let _ = self.conn.flush();
                }
            }
            x11rb::protocol::Event::SelectionClear(ev) => {
                // Only clear cached text if another X11 client actually owns the selection now;
                // a late SelectionClear from a previous ownership must not wipe a newer copy.
                let still_owner = self
                    .conn
                    .get_selection_owner(ev.selection)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.owner == self.window_id);
                if !still_owner {
                    if ev.selection == self.clipboard_atom {
                        if let Ok(mut lock) = self.clipboard_provider.stored_clipboard.write() {
                            *lock = Arc::new(String::new());
                        }
                        crate::clipboard::clipboard::clear_internal_clipboard();
                    } else if ev.selection == self.primary_atom {
                        if let Ok(mut lock) = self.clipboard_provider.stored_primary.write() {
                            *lock = Arc::new(String::new());
                        }
                        crate::clipboard::clipboard::clear_internal_primary();
                    }
                }
            }
            _ => {}
        }
    }

    fn select_xdnd_target(&self, offered: &[xproto::Atom]) -> xproto::Atom {
        let preferred = [
            self.text_uri_list_atom,
            self.utf8_string,
            self.text_plain_utf8_atom,
            self.text_plain_utf8_space_atom,
            self.text_plain_atom,
        ];
        for &candidate in &preferred {
            if candidate != 0 && offered.contains(&candidate) {
                return candidate;
            }
        }
        0
    }

    fn handle_xdnd_enter(&mut self, data32: [u32; 5]) {
        let source_window = data32[0];
        if source_window == 0 {
            return;
        }
        let version = (data32[1] >> 24).min(5);
        let has_type_list = (data32[1] & 1) != 0;

        let mut offered = Vec::new();
        if has_type_list {
            if let Ok(cookie) = self.conn.get_property(
                false,
                source_window,
                self.xdnd_type_list_atom,
                AtomEnum::ATOM,
                0,
                1024,
            ) && let Ok(reply) = cookie.reply()
                && let Some(atoms) = reply.value32()
            {
                offered.extend(atoms.filter(|&a| a != 0));
            }
        } else {
            for &atom in &data32[2..5] {
                if atom != 0 {
                    offered.push(atom);
                }
            }
        }

        let selected_target = self.select_xdnd_target(&offered);
        self.dnd_state = X11DndState {
            source_window,
            version,
            selected_target,
            last_root_x: 0,
            last_root_y: 0,
        };
    }

    fn handle_xdnd_position(&mut self, data32: [u32; 5]) {
        let source_window = data32[0];
        if source_window == 0 || source_window != self.dnd_state.source_window {
            return;
        }
        self.dnd_state.last_root_x = (data32[2] >> 16) as i16;
        self.dnd_state.last_root_y = (data32[2] & 0xFFFF) as i16;
        if self.dnd_state.version >= 1 && data32[3] != 0 {
            self.last_x11_time.store(data32[3], Ordering::Release);
        }

        let accepted = self.dnd_state.selected_target != 0;
        // Bit 0: accept drop; Bit 1: keep sending XdndPosition so split-pane coords stay exact.
        let flags: u32 = if accepted { 0b11 } else { 0 };
        let action: u32 = if accepted {
            self.xdnd_action_copy_atom
        } else {
            0
        };
        let status = xproto::ClientMessageEvent {
            response_type: xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: source_window,
            type_: self.xdnd_status_atom,
            data: xproto::ClientMessageData::from([self.window_id, flags, 0, 0, action]),
        };
        let _ = self
            .conn
            .send_event(false, source_window, EventMask::NO_EVENT, status);
        let _ = self.conn.flush();
    }

    fn handle_xdnd_drop(&mut self, data32: [u32; 5]) {
        let source_window = data32[0];
        if source_window == 0 || source_window != self.dnd_state.source_window {
            return;
        }
        let state = self.dnd_state;
        self.dnd_state = X11DndState::default();

        if state.selected_target == 0 {
            let finished = xproto::ClientMessageEvent {
                response_type: xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: source_window,
                type_: self.xdnd_finished_atom,
                data: xproto::ClientMessageData::from([self.window_id, 0, 0, 0, 0]),
            };
            let _ = self
                .conn
                .send_event(false, source_window, EventMask::NO_EVENT, finished);
            let _ = self.conn.flush();
            return;
        }

        let (x, y) = self
            .conn
            .translate_coordinates(self.root, self.window_id, state.last_root_x, state.last_root_y)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.dst_x as f64, r.dst_y as f64))
            .unwrap_or((0.0, 0.0));

        let drop_ts = if state.version >= 1 { data32[2] } else { 0 };
        let read_res = self.clipboard_provider.read_dnd_selection(
            self.xdnd_selection_atom,
            state.selected_target,
            drop_ts,
        );

        let accepted = matches!(read_res, Ok(Some(ref s)) if !s.is_empty());
        let flags: u32 = if accepted { 1 } else { 0 };
        let action: u32 = if accepted {
            self.xdnd_action_copy_atom
        } else {
            0
        };
        let finished = xproto::ClientMessageEvent {
            response_type: xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: source_window,
            type_: self.xdnd_finished_atom,
            data: xproto::ClientMessageData::from([self.window_id, flags, action, 0, 0]),
        };
        let _ = self
            .conn
            .send_event(false, source_window, EventMask::NO_EVENT, finished);
        let _ = self.conn.flush();

        match read_res {
            Ok(Some(payload)) if !payload.is_empty() => {
                if state.selected_target == self.text_uri_list_atom {
                    let paths = crate::clipboard::clipboard::parse_uri_list(&payload);
                    if !paths.is_empty() {
                        self.events
                            .push_back(PlatformEvent::FilesDropped { paths, x, y });
                    }
                } else {
                    self.events
                        .push_back(PlatformEvent::TextDropped { text: payload, x, y });
                }
            }
            Ok(_) => {}
            Err(err) => {
                log::warn!("X11 XDND selection read failed: {}", err);
            }
        }
    }

    fn parse_modifiers(state: xproto::KeyButMask) -> ModifiersState {
        let mut m = ModifiersState::empty();
        let val: u16 = state.into();
        if val & xproto::ModMask::SHIFT.bits() != 0 {
            m |= ModifiersState::SHIFT;
        }
        if val & xproto::ModMask::CONTROL.bits() != 0 {
            m |= ModifiersState::CONTROL;
        }
        if val & xproto::ModMask::M1.bits() != 0 {
            m |= ModifiersState::ALT;
        }
        if val & xproto::ModMask::M4.bits() != 0 {
            m |= ModifiersState::SUPER;
        }
        m
    }

    fn load_keyboard_mapping(conn: &RustConnection) -> (u8, u8, usize, Option<Vec<u32>>) {
        let min_keycode = conn.setup().min_keycode;
        let max_keycode = conn.setup().max_keycode;
        let count = ((max_keycode as u16)
            .saturating_sub(min_keycode as u16)
            .saturating_add(1))
        .min(255) as u8;
        if let Ok(cookie) = conn.get_keyboard_mapping(min_keycode, count)
            && let Ok(reply) = cookie.reply()
        {
            (
                min_keycode,
                max_keycode,
                reply.keysyms_per_keycode as usize,
                Some(reply.keysyms),
            )
        } else {
            (min_keycode, max_keycode, 0, None)
        }
    }

    fn refresh_keyboard_mapping(&mut self) {
        let (min, max, per_code, keysyms) = Self::load_keyboard_mapping(&self.conn);
        self.min_keycode = min;
        self.max_keycode = max;
        self.keysyms_per_keycode = per_code;
        self.keymap = keysyms;
    }

    fn keysym_for_keycode(&self, keycode: u8, col: usize) -> u32 {
        if keycode < self.min_keycode || keycode > self.max_keycode {
            return 0;
        }
        if let Some(keymap) = &self.keymap {
            let index = (keycode - self.min_keycode) as usize * self.keysyms_per_keycode;
            if index + col < keymap.len() {
                return keymap[index + col];
            }
        }
        0
    }

    fn modifier_for_keycode(&self, keycode: u8) -> Option<ModifiersState> {
        let keysym = self.keysym_for_keycode(keycode, 0);
        match keysym {
            0xffe1 | 0xffe2 => Some(ModifiersState::SHIFT),
            0xffe3 | 0xffe4 => Some(ModifiersState::CONTROL),
            0xffe7..=0xffea => Some(ModifiersState::ALT),
            0xffeb..=0xffee => Some(ModifiersState::SUPER),
            _ => None,
        }
    }

    fn lookup_key(
        &self,
        keycode: u8,
        state: xproto::KeyButMask,
    ) -> (Option<super::event::Key>, Option<String>) {
        if keycode < self.min_keycode || keycode > self.max_keycode {
            return (None, None);
        }
        let val: u16 = state.into();
        let is_shift = val & xproto::ModMask::SHIFT.bits() != 0;
        let is_lock = val & xproto::ModMask::LOCK.bits() != 0;
        let is_mod5 = val & xproto::ModMask::M5.bits() != 0;
        let is_numlock = val & xproto::ModMask::M2.bits() != 0;
        let keysym_col0 = self.keysym_for_keycode(keycode, 0);
        let is_letter = keysym_col0 <= 0x7f
            && ((keysym_col0 as u8).is_ascii_lowercase()
                || (keysym_col0 as u8).is_ascii_uppercase());
        let is_keypad =
            (0xff80..=0xffbd).contains(&keysym_col0) || (0xff95..=0xff9f).contains(&keysym_col0);

        let col = if is_keypad {
            let keypad_shift = is_shift ^ is_numlock;
            if keypad_shift && self.keysyms_per_keycode > 1 {
                1
            } else {
                0
            }
        } else if is_mod5 && self.keysyms_per_keycode > 2 {
            if is_shift && self.keysyms_per_keycode > 3 {
                3
            } else {
                2
            }
        } else if (if is_letter {
            is_shift ^ is_lock
        } else {
            is_shift
        }) && self.keysyms_per_keycode > 1
        {
            1
        } else {
            0
        };
        let mut keysym = self.keysym_for_keycode(keycode, col);
        if keysym_col0 == 0xff08 || keysym_col0 == 0x08 || keysym_col0 == 0x7f {
            // Prevent Shift+Backspace or other modifier combinations on Backspace from
            // resolving to Delete (0xffff) or any alternate keysym in XKB keymaps.
            keysym = 0xff08;
        } else if keysym == 0 {
            keysym = keysym_col0;
        }
        if keysym == 0 {
            return (None, None);
        }
        keysym::keysym_to_key(keysym)
    }
}

impl Drop for X11Window {
    fn drop(&mut self) {
        if let Some(c) = self.cursor_default {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_text.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_pointer.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_col_resize.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_row_resize.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_nw_resize.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_ne_resize.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_sw_resize.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_se_resize.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(c) = self.cursor_blank.get() {
            let _ = self.conn.free_cursor(c);
        }
        if let Some(counter) = self.sync_counter.take() {
            let _ = self.conn.sync_destroy_counter(counter);
        }
        if let Some(cmap) = self.colormap.take() {
            let _ = self.conn.free_colormap(cmap);
        }
        let _ = self.conn.destroy_window(self.window_id);
        let _ = self.conn.flush();
        let provider: Arc<dyn crate::clipboard::clipboard::ClipboardProvider> =
            self.clipboard_provider.clone();
        crate::clipboard::clipboard::unregister_provider_if_same(&provider);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_x11_framebuffer_capacity_retention_across_resizes() {
        if let Ok(mut win) = X11Window::new("Velox SHM Retention Test", 400, 300, None) {
            let initial_seg = win.fb.active_shm_seg();
            let initial_cap = win.fb.active_shm_capacity_bytes();
            assert!(initial_cap >= 400 * 300 * 4);

            // Downward resize should NOT deallocate or re-create SHM segment!
            assert!(win.fb.resize(&win.conn, 350, 250).is_ok());
            assert_eq!(win.fb.active_shm_seg(), initial_seg);
            assert_eq!(win.fb.active_shm_capacity_bytes(), initial_cap);

            // Upward resize within the 25% headroom should ALSO retain SHM segment!
            assert!(win.fb.resize(&win.conn, 410, 310).is_ok());
            assert_eq!(win.fb.active_shm_seg(), initial_seg);
            assert_eq!(win.fb.active_shm_capacity_bytes(), initial_cap);
        }
    }

    #[test]
    fn test_x11_double_buffered_shm_and_sync_request_ack() {
        if let Ok(mut win) = X11Window::new("Velox Double Buffer & Sync Test", 320, 240, None) {
            if win.fb.has_shm {
                let slot0_initial = win.fb.active_slot;
                assert_eq!(slot0_initial, 0);

                // Simulate a _NET_WM_SYNC_REQUEST ClientMessage from the WM
                if win.net_wm_sync_request != 0 {
                    let sync_ev = xproto::ClientMessageEvent {
                        response_type: xproto::CLIENT_MESSAGE_EVENT,
                        format: 32,
                        sequence: 0,
                        window: win.window_id,
                        type_: win.wm_delete_window,
                        data: xproto::ClientMessageData::from([
                            win.net_wm_sync_request,
                            12345,
                            42,
                            7,
                            0,
                        ]),
                    };
                    win.handle_raw_event(x11rb::protocol::Event::ClientMessage(sync_ev));
                    assert_eq!(
                        win.pending_sync_value.get().map(|v| (v.lo, v.hi)),
                        Some((42, 7))
                    );
                }

                // Present frame 1 -> swaps to slot 1 and acks pending sync
                let frame = vec![0xFF112233u32; (win.width * win.height) as usize];
                let full_damage = Some(crate::window::DamageRect {
                    x: 0,
                    y: 0,
                    width: win.width,
                    height: win.height,
                });
                win.present_frame(&frame, win.width as usize, full_damage);
                assert_eq!(win.fb.active_slot, 1);
                assert!(win.has_presented_frame);
                assert!(win.fb.active_slot_has_complete_frame());
                assert!(win.pending_sync_value.get().is_none());

                // Expose when complete frame is already in SHM should NOT trigger RedrawRequested
                win.events.clear();
                let expose_ev = xproto::ExposeEvent {
                    response_type: xproto::EXPOSE_EVENT,
                    sequence: 0,
                    window: win.window_id,
                    x: 0,
                    y: 0,
                    width: win.width as u16,
                    height: win.height as u16,
                    count: 0,
                };
                win.handle_raw_event(x11rb::protocol::Event::Expose(expose_ev));
                assert!(
                    !win.events
                        .iter()
                        .any(|e| matches!(e, PlatformEvent::RedrawRequested))
                );

                // Present frame 2 -> swaps back to slot 0
                win.present_frame(&frame, win.width as usize, full_damage);
                assert_eq!(win.fb.active_slot, 0);
                assert!(win.fb.slots[0].has_complete_frame);
                assert!(win.fb.slots[1].has_complete_frame);

                // Partial update (e.g. typing 1 row) stays on slot 0 and keeps it complete,
                // while marking slot 1 stale.
                let partial_damage = Some(crate::window::DamageRect {
                    x: 0,
                    y: 16,
                    width: win.width,
                    height: 16,
                });
                win.present_frame(&frame, win.width as usize, partial_damage);
                assert_eq!(win.fb.active_slot, 0);
                assert!(win.fb.active_slot_has_complete_frame());
                assert!(!win.fb.slots[1].has_complete_frame);

                // release_memory() frees the inactive back-buffer SHM segment
                win.release_memory();
                assert!(win.fb.slots[0].shm_seg.is_some());
                assert!(win.fb.slots[1].shm_seg.is_none());
                assert_eq!(win.fb.slots[1].shm_capacity_bytes, 0);
            }
        }
    }

    #[test]
    fn test_x11_detect_display_refresh_rate() {
        if let Ok(win) = X11Window::new("Velox Refresh Test", 300, 200, None) {
            let rate = win.detect_display_refresh_rate();
            println!("Detected display refresh rate: {:?}", rate);
            if let Some(r) = rate {
                assert!(r >= 30 && r <= 360);
            }
        }
    }

    #[test]
    fn test_x11_32bit_visual_detection() {
        if let Ok((conn, screen_num)) = RustConnection::connect(None) {
            let vis32 = find_32bit_visual(&conn, screen_num);
            if let Some((visual_id, depth)) = vis32 {
                assert_eq!(depth, 32);
                assert_ne!(visual_id, 0);

                let win = X11Window::new("Velox ARGB32 Test", 300, 200, None);
                assert!(
                    win.is_ok(),
                    "X11 window creation with 32-bit visual failed: {:?}",
                    win.err()
                );
                let mut win = win.unwrap();
                assert_eq!(win.depth, 32);
                assert!(win.colormap.is_some());
                assert_eq!(win.fb.depth, 32);
                assert!(!win.is_visible);

                // Present a frame with semi-transparent ARGB pixels
                let frame = vec![0x80123456u32; (win.width * win.height) as usize];
                let damage = Some(crate::window::DamageRect {
                    x: 0,
                    y: 0,
                    width: win.width,
                    height: win.height,
                });
                win.present_frame(&frame, win.width as usize, damage);
                win.set_visible(true);
                assert!(win.is_visible);
            }
        }
    }

    #[test]
    fn test_x11_initial_background_pixel_and_deferred_map() {
        if let Ok((_conn, _screen_num)) = RustConnection::connect(None) {
            let expected_bg = 0xFF282828u32;
            let win = X11Window::new("Velox Zero Flicker Test", 300, 200, Some(expected_bg));
            if let Ok(mut win) = win {
                assert!(!win.is_visible);
                win.set_visible(true);
                assert!(win.is_visible);
                win.set_visible(false);
                assert!(!win.is_visible);
            }
        }
    }

    #[test]
    fn test_x11_parse_modifiers() {
        use x11rb::protocol::xproto::ModMask;

        let empty = X11Window::parse_modifiers(0u16.into());
        assert_eq!(empty, ModifiersState::empty());

        let shift = X11Window::parse_modifiers(ModMask::SHIFT.bits().into());
        assert_eq!(shift, ModifiersState::SHIFT);

        let ctrl = X11Window::parse_modifiers(ModMask::CONTROL.bits().into());
        assert_eq!(ctrl, ModifiersState::CONTROL);

        let alt = X11Window::parse_modifiers(ModMask::M1.bits().into());
        assert_eq!(alt, ModifiersState::ALT);

        let super_mod = X11Window::parse_modifiers(ModMask::M4.bits().into());
        assert_eq!(super_mod, ModifiersState::SUPER);

        let combined = X11Window::parse_modifiers(
            (ModMask::SHIFT.bits() | ModMask::CONTROL.bits() | ModMask::M1.bits()).into(),
        );
        assert!(combined.contains(ModifiersState::SHIFT));
        assert!(combined.contains(ModifiersState::CONTROL));
        assert!(combined.contains(ModifiersState::ALT));
    }

    #[test]
    fn test_x11_lookup_key_shift_and_lock() {
        use crate::window::Key;
        use x11rb::protocol::xproto::ModMask;

        if let Ok((_conn, _screen_num)) = RustConnection::connect(None) {
            let win = X11Window::new("Lookup Key Test", 200, 200, None);
            if let Ok(win) = win {
                // Find keycode for 'a' (0x61)
                if let Some(keymap) = &win.keymap {
                    for keycode in win.min_keycode..=win.max_keycode {
                        let idx = (keycode - win.min_keycode) as usize * win.keysyms_per_keycode;
                        if idx < keymap.len() && keymap[idx] == 0x61 {
                            // Test unshifted 'a'
                            let (key, text) = win.lookup_key(keycode, 0u16.into());
                            assert_eq!(key, Some(Key::Character("a".to_string())));
                            assert_eq!(text, Some("a".to_string()));

                            // Test shifted 'A'
                            let (key_shift, text_shift) =
                                win.lookup_key(keycode, ModMask::SHIFT.bits().into());
                            assert_eq!(key_shift, Some(Key::Character("A".to_string())));
                            assert_eq!(text_shift, Some("A".to_string()));

                            // Test CapsLock 'A'
                            let (key_lock, text_lock) =
                                win.lookup_key(keycode, ModMask::LOCK.bits().into());
                            assert_eq!(key_lock, Some(Key::Character("A".to_string())));
                            assert_eq!(text_lock, Some("A".to_string()));

                            // Test Shift + CapsLock (cancels out to lowercase 'a')
                            let (key_both, text_both) = win.lookup_key(
                                keycode,
                                (ModMask::SHIFT.bits() | ModMask::LOCK.bits()).into(),
                            );
                            assert_eq!(key_both, Some(Key::Character("a".to_string())));
                            assert_eq!(text_both, Some("a".to_string()));
                            break;
                        }
                    }

                    // Test Backspace key with Shift and Modifiers maintains Backspace
                    for keycode in win.min_keycode..=win.max_keycode {
                        let idx = (keycode - win.min_keycode) as usize * win.keysyms_per_keycode;
                        if idx < keymap.len() && (keymap[idx] == 0xff08 || keymap[idx] == 0x08) {
                            let (key_plain, _) = win.lookup_key(keycode, 0u16.into());
                            assert_eq!(
                                key_plain,
                                Some(Key::Named(crate::window::NamedKey::Backspace))
                            );

                            let (key_shift, _) =
                                win.lookup_key(keycode, ModMask::SHIFT.bits().into());
                            assert_eq!(
                                key_shift,
                                Some(Key::Named(crate::window::NamedKey::Backspace))
                            );

                            let (key_shift_lock, _) = win.lookup_key(
                                keycode,
                                (ModMask::SHIFT.bits() | ModMask::LOCK.bits()).into(),
                            );
                            assert_eq!(
                                key_shift_lock,
                                Some(Key::Named(crate::window::NamedKey::Backspace))
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_x11_cursor_initialization_and_set_cursor() {
        if let Ok((_conn, _screen_num)) = RustConnection::connect(None) {
            let win = X11Window::new("Cursor Test", 200, 200, None);
            if let Ok(win) = win {
                assert!(win.cursor_default.is_some());

                // Test lazy loading and switching cursors
                win.set_cursor(CursorIcon::Text);
                assert!(win.cursor_text.get().is_some());
                win.set_cursor(CursorIcon::Pointer);
                assert!(win.cursor_pointer.get().is_some());
                win.set_cursor(CursorIcon::ColResize);
                assert!(win.cursor_col_resize.get().is_some());
                win.set_cursor(CursorIcon::RowResize);
                assert!(win.cursor_row_resize.get().is_some());
                win.set_cursor(CursorIcon::Default);

                // Test cursor visibility toggling (lazy blank cursor)
                assert!(win.cursor_visible.get());
                win.set_cursor_visible(false);
                assert!(win.cursor_blank.get().is_some());
                assert!(!win.cursor_visible.get());
                win.set_cursor_visible(true);
                assert!(win.cursor_visible.get());
            }
        }
    }

    #[test]
    fn test_x11_cursor_loading_with_detected_theme() {
        if std::env::var("DISPLAY").is_err() {
            return;
        }
        let (theme, size) = crate::window::desktop::detect_cursor_theme_and_size();
        assert!(!theme.is_empty());
        assert!(size > 0);
        unsafe {
            std::env::set_var("XCURSOR_THEME", &theme);
            std::env::set_var("XCURSOR_SIZE", size.to_string());
        }
        let (conn, screen_num) = match RustConnection::connect(None) {
            Ok(c) => c,
            Err(_) => return,
        };
        let db = x11rb::resource_manager::new_from_default(&conn).unwrap_or_default();
        let cookie = x11rb::cursor::Handle::new(&conn, screen_num, &db);
        let handle = cookie.ok().and_then(|c| c.reply().ok());
        if let Some(ref h) = handle {
            for name in &["left_ptr", "default", "arrow", "xterm", "text", "ibeam", "pointer"] {
                let res = h.load_cursor(&conn, name);
                assert!(res.is_ok(), "Failed to load cursor '{}': {:?}", name, res.err());
            }
        }
    }

    #[test]
    fn test_x11_xdnd_enter_position_leave_state_transitions() {
        if std::env::var("DISPLAY").is_err() {
            return;
        }
        if let Ok(mut win) = X11Window::new("XDND Test", 320, 240, None) {
            let source_win: xproto::Window = 0x1234_5678;
            let enter_ev = xproto::ClientMessageEvent {
                response_type: xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: win.window_id,
                type_: win.xdnd_enter_atom,
                data: xproto::ClientMessageData::from([
                    source_win,
                    5u32 << 24,
                    win.text_uri_list_atom,
                    win.utf8_string,
                    0,
                ]),
            };
            win.handle_raw_event(x11rb::protocol::Event::ClientMessage(enter_ev));
            assert_eq!(win.dnd_state.source_window, source_win);
            assert_eq!(win.dnd_state.version, 5);
            assert_eq!(win.dnd_state.selected_target, win.text_uri_list_atom);

            let packed_coords = ((120i16 as u16 as u32) << 16) | (85i16 as u16 as u32);
            let pos_ev = xproto::ClientMessageEvent {
                response_type: xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: win.window_id,
                type_: win.xdnd_position_atom,
                data: xproto::ClientMessageData::from([
                    source_win,
                    0,
                    packed_coords,
                    98765,
                    win.xdnd_action_copy_atom,
                ]),
            };
            win.handle_raw_event(x11rb::protocol::Event::ClientMessage(pos_ev));
            assert_eq!(win.dnd_state.last_root_x, 120);
            assert_eq!(win.dnd_state.last_root_y, 85);
            assert_eq!(win.last_x11_time.load(Ordering::Acquire), 98765);

            let leave_ev = xproto::ClientMessageEvent {
                response_type: xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: win.window_id,
                type_: win.xdnd_leave_atom,
                data: xproto::ClientMessageData::from([source_win, 0, 0, 0, 0]),
            };
            win.handle_raw_event(x11rb::protocol::Event::ClientMessage(leave_ev));
            assert_eq!(win.dnd_state.source_window, 0);
            assert_eq!(win.dnd_state.selected_target, 0);
        }
    }

    #[test]
    fn test_compute_partial_copy_range_guards_start_gt_end() {
        // When src_len < start_px, end_px clamps below start_px; must return None instead of panicking
        assert_eq!(compute_partial_copy_range(10, 5, 100, 500, 2000), None);
        assert_eq!(compute_partial_copy_range(10, 0, 100, 2000, 2000), None);
        assert_eq!(
            compute_partial_copy_range(2, 3, 100, 1000, 1000),
            Some((200, 500))
        );
    }

    #[test]
    fn test_xi2_scroll_tracker_touchpad_subpixel_and_enter_resync() {
        let mut tracker = Xi2ScrollTracker::default();
        tracker.enabled = true;
        tracker.devices.insert(
            12,
            Xi2DeviceScroll {
                is_touchpad: true,
                valuators: vec![Xi2ScrollValuator {
                    number: 3,
                    increment: 15.0,
                    last_value: Some(100.0),
                }],
            },
        );

        let make_motion = |val_i: i32, val_frac: u32| xinput::MotionEvent {
            response_type: 35,
            extension: 131,
            sequence: 0,
            length: 0,
            event_type: xinput::MOTION_EVENT,
            deviceid: 2,
            time: 100,
            detail: 0,
            root: 0,
            event: 0,
            child: 0,
            root_x: xinput::Fp1616::default(),
            root_y: xinput::Fp1616::default(),
            event_x: xinput::Fp1616::default(),
            event_y: xinput::Fp1616::default(),
            sourceid: 12,
            flags: xinput::PointerEventFlags::from(0u32),
            mods: xinput::ModifierInfo::default(),
            group: xinput::GroupInfo::default(),
            button_mask: vec![],
            valuator_mask: vec![(1 << 0) | (1 << 3)],
            axisvalues: vec![
                xinput::Fp3232 { integral: 10, frac: 0 },
                xinput::Fp3232 {
                    integral: val_i,
                    frac: val_frac,
                },
            ],
        };

        let mut events = VecDeque::new();
        // Scroll down by 4.5px (valuator increases from 100.0 to 104.5)
        tracker.on_motion(&make_motion(104, 0x8000_0000), &mut events);
        assert_eq!(events.len(), 1);
        match events.pop_front().unwrap() {
            PlatformEvent::TouchpadScroll { delta_px } => {
                assert!((delta_px - (-4.5)).abs() < 1e-4, "got {delta_px}");
            }
            other => panic!("expected TouchpadScroll, got {other:?}"),
        }
        assert!(tracker.should_suppress_core_scroll_button());

        // Reset on XI_Enter (e.g., scrolled elsewhere before re-entering window)
        tracker.reset_valuators();
        // Jumping to 5000.0 seeds cleanly without emitting a bogus 4895px scroll
        tracker.on_motion(&make_motion(5000, 0), &mut events);
        assert!(events.is_empty());

        // Next real 3.0px scroll up (5000.0 -> 4997.0) emits +3.0px
        tracker.on_motion(&make_motion(4997, 0), &mut events);
        match events.pop_front().unwrap() {
            PlatformEvent::TouchpadScroll { delta_px } => {
                assert!((delta_px - 3.0).abs() < 1e-4, "got {delta_px}");
            }
            other => panic!("expected TouchpadScroll, got {other:?}"),
        }
    }

    #[test]
    fn test_fp1616_to_f64_conversion() {
        assert_eq!(fp1616_to_f64(0), 0.0);
        assert_eq!(fp1616_to_f64(120 * 65_536), 120.0);
        assert!((fp1616_to_f64(10 * 65_536 + 32_768) - 10.5).abs() < 1e-9);
        assert!((fp1616_to_f64(16_384) - 0.25).abs() < 1e-9);
        assert!((fp1616_to_f64(-98_304) - (-1.5)).abs() < 1e-9);
    }

    #[test]
    fn test_xi2_motion_emits_modifiers_and_coalesces_cursor_moved_before_scroll() {
        let mut tracker = Xi2ScrollTracker::default();
        tracker.enabled = true;
        tracker.devices.insert(
            12,
            Xi2DeviceScroll {
                is_touchpad: true,
                valuators: vec![Xi2ScrollValuator {
                    number: 3,
                    increment: 15.0,
                    last_value: Some(100.0),
                }],
            },
        );

        let make_motion =
            |x_fp: i32, y_fp: i32, mods_eff: u32, val_i: i32, val_frac: u32| xinput::MotionEvent {
                response_type: 35,
                extension: 131,
                sequence: 0,
                length: 0,
                event_type: xinput::MOTION_EVENT,
                deviceid: 2,
                time: 100,
                detail: 0,
                root: 0,
                event: 0,
                child: 0,
                root_x: x_fp,
                root_y: y_fp,
                event_x: x_fp,
                event_y: y_fp,
                sourceid: 12,
                flags: xinput::PointerEventFlags::from(0u32),
                mods: xinput::ModifierInfo {
                    base: mods_eff,
                    latched: 0,
                    locked: 0,
                    effective: mods_eff,
                },
                group: xinput::GroupInfo::default(),
                button_mask: vec![],
                valuator_mask: vec![(1 << 0) | (1 << 3)],
                axisvalues: vec![
                    xinput::Fp3232 { integral: 10, frac: 0 },
                    xinput::Fp3232 {
                        integral: val_i,
                        frac: val_frac,
                    },
                ],
            };

        let mut modifiers = ModifiersState::empty();
        let mut events = VecDeque::new();

        // First motion changes modifiers (Shift) and emits ModifiersChanged then CursorMoved
        let shift_bits = xproto::ModMask::SHIFT.bits() as u32;
        let ev1 = make_motion(100 * 65_536 + 32_768, 200 * 65_536, shift_bits, 100, 0);
        push_xi2_motion_state(&ev1, &mut modifiers, &mut events);
        tracker.on_motion(&ev1, &mut events);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            PlatformEvent::ModifiersChanged(m) if m == ModifiersState::SHIFT
        ));
        assert!(matches!(
            events[1],
            PlatformEvent::CursorMoved { x, y } if (x - 100.5).abs() < 1e-9 && (y - 200.0).abs() < 1e-9
        ));

        // Second motion with unchanged modifiers coalesces CursorMoved in place
        let ev2 = make_motion(150 * 65_536, 250 * 65_536 + 16_384, shift_bits, 100, 0);
        push_xi2_motion_state(&ev2, &mut modifiers, &mut events);
        tracker.on_motion(&ev2, &mut events);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[1],
            PlatformEvent::CursorMoved { x, y } if (x - 150.0).abs() < 1e-9 && (y - 250.25).abs() < 1e-9
        ));

        // Third motion includes a scroll delta: CursorMoved updates first, then TouchpadScroll follows
        let ev3 = make_motion(160 * 65_536, 260 * 65_536, shift_bits, 103, 0);
        push_xi2_motion_state(&ev3, &mut modifiers, &mut events);
        tracker.on_motion(&ev3, &mut events);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events[1],
            PlatformEvent::CursorMoved { x, y } if (x - 160.0).abs() < 1e-9 && (y - 260.0).abs() < 1e-9
        ));
        assert!(matches!(
            events[2],
            PlatformEvent::TouchpadScroll { delta_px } if (delta_px - (-3.0)).abs() < 1e-4
        ));
    }
}

#[inline]
fn compute_partial_copy_range(
    damaged_y: u32,
    damaged_h: u32,
    dest_stride: usize,
    src_len: usize,
    dest_len: usize,
) -> Option<(usize, usize)> {
    let start_px = (damaged_y as usize).saturating_mul(dest_stride);
    let num_px = (damaged_h as usize).saturating_mul(dest_stride);
    let end_px = start_px.saturating_add(num_px).min(src_len);
    if start_px < end_px && end_px <= dest_len && end_px <= src_len {
        Some((start_px, end_px))
    } else {
        None
    }
}
