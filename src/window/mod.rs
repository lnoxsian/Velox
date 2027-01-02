pub mod csd;
pub mod csd_icons;
pub mod desktop;
pub mod event;
pub mod wayland;
pub mod x11;

pub use event::{
    CursorIcon, ElementState, Key, ModifiersState, MouseButton, NamedKey, PlatformEvent,
};
pub use wayland::WaylandWindow;
pub use x11::X11Window;

#[allow(clippy::large_enum_variant)]
pub enum PlatformWindow {
    X11(X11Window),
    Wayland(Box<WaylandWindow>),
    Dummy {
        width: u32,
        height: u32,
        cursor: CursorIcon,
        cursor_visible: bool,
        disconnected: bool,
    },
}

impl PlatformWindow {
    pub fn dummy(width: u32, height: u32) -> Self {
        Self::Dummy {
            width,
            height,
            cursor: CursorIcon::Default,
            cursor_visible: true,
            disconnected: false,
        }
    }
    pub fn new(
        title: &str,
        width: u32,
        height: u32,
        bg_pixel: Option<u32>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let preferred_backend = crate::platform::detect_backend_from_env();

        match preferred_backend {
            crate::platform::LinuxWindowBackend::X11 => {
                match X11Window::new(title, width, height, bg_pixel) {
                    Ok(w) => Ok(PlatformWindow::X11(w)),
                    Err(e) => {
                        log::warn!(
                            "X11 window creation failed ({}), attempting Wayland fallback...",
                            e
                        );
                        if let Ok(wd) = std::env::var("WAYLAND_DISPLAY")
                            && !wd.trim().is_empty()
                        {
                            match WaylandWindow::new(title, width, height) {
                                Ok(w) => return Ok(PlatformWindow::Wayland(Box::new(w))),
                                Err(w_err) => {
                                    log::warn!("Wayland fallback also failed: {}", w_err);
                                }
                            }
                        }
                        Err(format!("Failed to connect to X11 display: {}", e).into())
                    }
                }
            }
            crate::platform::LinuxWindowBackend::Wayland => {
                match WaylandWindow::new(title, width, height) {
                    Ok(w) => Ok(PlatformWindow::Wayland(Box::new(w))),
                    Err(e) => {
                        log::warn!(
                            "Wayland connection failed ({}), attempting X11 fallback...",
                            e
                        );
                        if let Ok(xd) = std::env::var("DISPLAY")
                            && !xd.trim().is_empty()
                        {
                            match X11Window::new(title, width, height, bg_pixel) {
                                Ok(w) => return Ok(PlatformWindow::X11(w)),
                                Err(x_err) => {
                                    log::warn!("X11 fallback also failed: {}", x_err);
                                }
                            }
                        }
                        Err(format!("Failed to connect to Wayland display: {}", e).into())
                    }
                }
            }
            crate::platform::LinuxWindowBackend::Unknown => {
                if let Ok(wd) = std::env::var("WAYLAND_DISPLAY")
                    && !wd.trim().is_empty()
                {
                    match WaylandWindow::new(title, width, height) {
                        Ok(w) => return Ok(PlatformWindow::Wayland(Box::new(w))),
                        Err(e) => {
                            log::warn!(
                                "Wayland connection failed ({}), attempting X11 fallback...",
                                e
                            );
                        }
                    }
                }

                if let Ok(xd) = std::env::var("DISPLAY")
                    && !xd.trim().is_empty()
                {
                    match X11Window::new(title, width, height, bg_pixel) {
                        Ok(w) => return Ok(PlatformWindow::X11(w)),
                        Err(e) => {
                            return Err(format!("Failed to connect to X11 display: {}", e).into());
                        }
                    }
                }

                Err("No graphical display found. Ensure WAYLAND_DISPLAY or DISPLAY is set in your environment.".into())
            }
        }
    }

    #[inline]
    pub fn width(&self) -> u32 {
        match self {
            Self::X11(w) => w.width,
            Self::Wayland(w) => w.state.width,
            Self::Dummy { width, .. } => *width,
        }
    }

    #[inline]
    pub fn height(&self) -> u32 {
        match self {
            Self::X11(w) => w.height,
            Self::Wayland(w) => w.state.height,
            Self::Dummy { height, .. } => *height,
        }
    }

    #[inline]
    pub fn detect_refresh_rate(&self) -> Option<u32> {
        match self {
            Self::X11(w) => w.detect_display_refresh_rate(),
            Self::Wayland(_) | Self::Dummy { .. } => None,
        }
    }

    #[inline]
    pub fn activate_clipboard(&self) {
        match self {
            Self::X11(w) => {
                crate::clipboard::clipboard::register_provider(w.clipboard_provider.clone());
            }
            Self::Wayland(w) => {
                crate::clipboard::clipboard::register_provider(w.clipboard_provider.clone());
            }
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn set_title(&self, title: &str) {
        match self {
            Self::X11(w) => w.set_title(title),
            Self::Wayland(w) => w.set_title(title),
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn set_urgent(&self, urgent: bool) {
        if let Self::X11(w) = self {
            w.set_urgent(urgent);
        }
    }

    #[inline]
    pub fn ring_bell(&self) {
        if let Self::X11(w) = self {
            w.ring_bell();
        }
    }

    #[inline]
    pub fn set_cursor(&mut self, icon: CursorIcon) {
        match self {
            Self::X11(w) => w.set_cursor(icon),
            Self::Wayland(w) => w.set_cursor(icon),
            Self::Dummy { cursor, .. } => *cursor = icon,
        }
    }

    #[inline]
    pub fn set_cursor_visible(&mut self, visible: bool) {
        match self {
            Self::X11(w) => w.set_cursor_visible(visible),
            Self::Wayland(w) => w.set_cursor_visible(visible),
            Self::Dummy { cursor_visible, .. } => *cursor_visible = visible,
        }
    }

    #[inline]
    pub fn is_cursor_visible(&self) -> bool {
        match self {
            Self::X11(w) => w.cursor_visible.get(),
            Self::Wayland(w) => w.state.cursor_visible,
            Self::Dummy { cursor_visible, .. } => *cursor_visible,
        }
    }

    #[inline]
    pub fn set_opacity(&mut self, opacity: f32) {
        match self {
            Self::X11(w) => w.set_opacity(opacity),
            Self::Wayland(w) => w.set_opacity(opacity),
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn set_background_pixel(&self, bg_pixel: u32) {
        match self {
            Self::X11(w) => w.set_background_pixel(bg_pixel),
            Self::Wayland(_) | Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn present_frame(
        &mut self,
        src_pixels: &[u32],
        src_stride: usize,
        damage: Option<DamageRect>,
    ) {
        match self {
            Self::X11(w) => w.present_frame(src_pixels, src_stride, damage),
            Self::Wayland(w) => w.present_frame(src_pixels, src_stride, damage),
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn poll_event(&mut self) -> Option<PlatformEvent> {
        match self {
            Self::X11(w) => w.poll_event(),
            Self::Wayland(w) => w.poll_event(),
            Self::Dummy { .. } => None,
        }
    }

    /// Whether the connection to the display server is gone. The window can no longer be shown or
    /// receive input.
    #[inline]
    pub fn is_disconnected(&self) -> bool {
        match self {
            Self::X11(w) => w.is_disconnected(),
            Self::Wayland(w) => w.state.disconnected,
            Self::Dummy { disconnected, .. } => *disconnected,
        }
    }

    #[inline]
    pub fn next_wake_time(&self) -> Option<std::time::Instant> {
        match self {
            Self::X11(_) | Self::Dummy { .. } => None,
            Self::Wayland(w) => w.next_wake_time(),
        }
    }

    #[inline]
    pub fn set_key_repeat(&mut self, delay_ms: Option<u64>, rate_cps: Option<u32>) {
        match self {
            Self::Wayland(w) => w.set_key_repeat(delay_ms, rate_cps),
            Self::X11(_) | Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        match self {
            Self::X11(w) => w.as_raw_fd(),
            Self::Wayland(w) => {
                use std::os::fd::{AsFd, AsRawFd};
                w.conn.as_fd().as_raw_fd()
            }
            Self::Dummy { .. } => -1,
        }
    }

    #[inline]
    pub fn inner_size(&self) -> WindowSize {
        WindowSize {
            width: self.width(),
            height: self.height(),
        }
    }

    #[inline]
    pub fn resize_dummy(&mut self, new_w: u32, new_h: u32) {
        if let Self::Dummy { width, height, .. } = self {
            *width = new_w;
            *height = new_h;
        }
    }

    #[cfg(test)]
    pub fn set_dummy_disconnected(&mut self, lost: bool) {
        if let Self::Dummy { disconnected, .. } = self {
            *disconnected = lost;
        }
    }

    #[inline]
    pub fn set_visible(&mut self, visible: bool) {
        match self {
            Self::X11(w) => w.set_visible(visible),
            Self::Wayland(w) => w.set_visible(visible),
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn finish_deferred_init(&mut self) {
        if let Self::X11(w) = self {
            w.finish_deferred_init();
        }
    }

    #[inline]
    pub fn flush(&self) {
        match self {
            Self::X11(w) => w.flush(),
            Self::Wayland(w) => {
                let _ = w.conn.flush();
            }
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn flush_pending_clipboard(&mut self) {
        if let Self::Wayland(w) = self {
            w.flush_pending_clipboard();
        }
    }

    #[inline]
    pub fn has_pending_events(&mut self) -> bool {
        match self {
            Self::X11(w) => w.has_pending_events(),
            Self::Wayland(w) => w.has_pending_events(),
            Self::Dummy { .. } => false,
        }
    }

    #[inline]
    pub fn ack_sync_if_idle(&self) {
        if let Self::X11(w) = self {
            w.ack_pending_sync();
        }
    }

    #[inline]
    pub fn is_frame_pacing_blocked(&self) -> bool {
        match self {
            Self::Wayland(w) => w.is_frame_pacing_blocked(),
            Self::X11(_) | Self::Dummy { .. } => false,
        }
    }

    #[inline]
    pub fn release_memory(&mut self) {
        match self {
            Self::X11(w) => w.release_memory(),
            Self::Wayland(w) => w.release_memory(),
            Self::Dummy { .. } => {}
        }
    }

    #[inline]
    pub fn request_redraw(&self) {}

    #[inline]
    pub fn uses_csd(&self) -> bool {
        match self {
            Self::X11(_) | Self::Dummy { .. } => false,
            Self::Wayland(w) => w.uses_csd(),
        }
    }

    #[inline]
    pub fn csd_title_bar_height(&self) -> u32 {
        match self {
            Self::X11(_) | Self::Dummy { .. } => 0,
            Self::Wayland(w) => w.csd_title_bar_height(),
        }
    }

    #[inline]
    pub fn set_csd_height(&mut self, height: u32) {
        if let Self::Wayland(w) = self {
            w.set_csd_height(height);
        }
    }

    #[inline]
    pub fn set_csd_corner_radius(&mut self, radius: u32) {
        if let Self::Wayland(w) = self {
            w.set_csd_corner_radius(radius);
        }
    }

    #[inline]
    pub fn set_csd_shadow_spec(&mut self, spec: crate::window::csd::CsdShadowSpec) {
        if let Self::Wayland(w) = self {
            w.set_csd_shadow_spec(spec);
        }
    }

    #[inline]
    pub fn csd_window_state(&self) -> crate::window::csd::CsdWindowState {
        match self {
            Self::X11(_) | Self::Dummy { .. } => crate::window::csd::CsdWindowState::empty(),
            Self::Wayland(w) => w.csd_window_state(),
        }
    }

    #[inline]
    pub fn is_fullscreen(&self) -> bool {
        match self {
            Self::X11(_) | Self::Dummy { .. } => false,
            Self::Wayland(w) => w.is_fullscreen(),
        }
    }

    #[inline]
    pub fn scale_factor(&self) -> f64 {
        match self {
            Self::X11(_) | Self::Dummy { .. } => 1.0,
            Self::Wayland(w) => w.scale_factor(),
        }
    }

    #[inline]
    pub fn start_interactive_move(&self) {
        match self {
            Self::X11(_) | Self::Dummy { .. } => {}
            Self::Wayland(w) => w.start_interactive_move(),
        }
    }

    #[inline]
    pub fn minimize(&self) {
        match self {
            Self::X11(_) | Self::Dummy { .. } => {}
            Self::Wayland(w) => w.minimize(),
        }
    }

    #[inline]
    pub fn toggle_maximize(&mut self) {
        match self {
            Self::X11(_) | Self::Dummy { .. } => {}
            Self::Wayland(w) => w.toggle_maximize(),
        }
    }

    #[inline]
    pub fn is_maximized(&self) -> bool {
        match self {
            Self::X11(_) | Self::Dummy { .. } => false,
            Self::Wayland(w) => w.is_maximized(),
        }
    }

    #[inline]
    pub fn show_window_menu(&self, x: i32, y: i32) {
        match self {
            Self::X11(_) | Self::Dummy { .. } => {}
            Self::Wayland(w) => w.show_window_menu(x, y),
        }
    }

    #[inline]
    pub fn start_interactive_resize(&self, edge: WindowResizeEdge) {
        match self {
            Self::X11(_) | Self::Dummy { .. } => {}
            Self::Wayland(w) => w.start_interactive_resize(edge),
        }
    }

    #[inline]
    pub fn post_close_requested(&mut self) {
        match self {
            Self::X11(w) => {
                w.post_close_requested();
            }
            Self::Wayland(w) => {
                w.post_close_requested();
            }
            Self::Dummy { .. } => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DamageRect {
    /// Computes the minimal bounding box covering both damage rectangles.
    pub fn union(&self, other: DamageRect) -> DamageRect {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return *self;
        }
        let min_x = self.x.min(other.x);
        let min_y = self.y.min(other.y);
        let max_x = (self.x.saturating_add(self.width)).max(other.x.saturating_add(other.width));
        let max_y = (self.y.saturating_add(self.height)).max(other.y.saturating_add(other.height));
        DamageRect {
            x: min_x,
            y: min_y,
            width: max_x.saturating_sub(min_x),
            height: max_y.saturating_sub(min_y),
        }
    }
}
