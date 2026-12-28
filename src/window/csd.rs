use bitflags::bitflags;
use smallvec::SmallVec;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

bitflags! {
    /// Toplevel window state flags relevant to client-side decoration rendering.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct CsdWindowState: u8 {
        const ACTIVATED    = 1 << 0;
        const MAXIMIZED    = 1 << 1;
        const FULLSCREEN   = 1 << 2;
        const TILED_LEFT   = 1 << 3;
        const TILED_RIGHT  = 1 << 4;
        const TILED_TOP    = 1 << 5;
        const TILED_BOTTOM = 1 << 6;
    }
}

impl CsdWindowState {
    #[inline]
    pub fn is_maximized(self) -> bool {
        self.contains(Self::MAXIMIZED)
    }

    #[inline]
    pub fn is_fullscreen(self) -> bool {
        self.contains(Self::FULLSCREEN)
    }

    #[inline]
    pub fn is_tiled(self) -> bool {
        self.intersects(Self::TILED_LEFT | Self::TILED_RIGHT | Self::TILED_TOP | Self::TILED_BOTTOM)
    }

    #[inline]
    pub fn is_rounded_top(self) -> bool {
        !self.intersects(
            Self::MAXIMIZED
                | Self::FULLSCREEN
                | Self::TILED_TOP
                | Self::TILED_LEFT
                | Self::TILED_RIGHT,
        )
    }

    #[inline]
    pub fn show_left_border(self) -> bool {
        !self.intersects(Self::MAXIMIZED | Self::FULLSCREEN | Self::TILED_LEFT)
    }

    #[inline]
    pub fn show_right_border(self) -> bool {
        !self.intersects(Self::MAXIMIZED | Self::FULLSCREEN | Self::TILED_RIGHT)
    }

    #[inline]
    pub fn show_bottom_border(self) -> bool {
        !self.intersects(Self::MAXIMIZED | Self::FULLSCREEN | Self::TILED_BOTTOM)
    }

    #[inline]
    pub fn show_drop_shadow(self) -> bool {
        !self.intersects(
            Self::MAXIMIZED
                | Self::FULLSCREEN
                | Self::TILED_LEFT
                | Self::TILED_RIGHT
                | Self::TILED_TOP
                | Self::TILED_BOTTOM,
        )
    }
}

/// Parsed drop-shadow parameters for a single focus state (focused or backdrop).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CsdShadowLayer {
    pub offset_x: i32,
    pub offset_y: i32,
    /// Blur radius in tenths of a pixel (e.g. `75` = `7.5px`).
    pub blur_tenths: u32,
    /// Peak Gaussian alpha right outside the window edge (`0..=255`).
    pub peak_alpha: u8,
    /// Subtle `1px` outer rim alpha (`0..=255`).
    pub rim_alpha: u8,
    pub spread: i32,
}

/// Complete CSD drop-shadow specification including dynamic non-clipping margins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CsdShadowSpec {
    pub focused: CsdShadowLayer,
    pub unfocused: CsdShadowLayer,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

impl Default for CsdShadowSpec {
    fn default() -> Self {
        Self::default_mint()
    }
}

impl CsdShadowSpec {
    /// Calibrated Mint-Y fallback shadow spec used when CSS has no `decoration { box-shadow: ... }`.
    pub const fn default_mint() -> Self {
        Self {
            focused: CsdShadowLayer {
                offset_x: 0,
                offset_y: 3,
                blur_tenths: 75,
                peak_alpha: 58,
                rim_alpha: 36,
                spread: 1,
            },
            unfocused: CsdShadowLayer {
                offset_x: 0,
                offset_y: 2,
                blur_tenths: 55,
                peak_alpha: 26,
                rim_alpha: 24,
                spread: 2,
            },
            top: 10,
            right: 12,
            bottom: 14,
            left: 12,
        }
    }

    pub fn from_layers(focused: CsdShadowLayer, unfocused: CsdShadowLayer, css_margin: Option<u32>) -> Self {
        let extent = |l: CsdShadowLayer| -> (f32, f32, f32, f32) {
            let blur = (l.blur_tenths as f32 / 10.0).max(0.0);
            let spread = l.spread.max(0) as f32;
            let ox = l.offset_x as f32;
            let oy = l.offset_y as f32;
            // Match shadow_pixel()'s blur * 1.4 falloff so neither focused nor unfocused clips.
            let reach = blur * 1.4 + spread;
            (
                (reach - oy).ceil(),
                (reach + ox).ceil(),
                (reach + oy).ceil(),
                (reach - ox).ceil(),
            )
        };
        let (ft, fr, fb, fl) = extent(focused);
        let (ut, ur, ub, ul) = extent(unfocused);
        let base_m = css_margin.unwrap_or(10) as f32;
        let top = (ft.max(ut).max(base_m) as u32).clamp(6, 48);
        let right = (fr.max(ur).max(base_m) as u32).clamp(6, 48);
        let bottom = (fb.max(ub).max(base_m) as u32).clamp(8, 48);
        let left = (fl.max(ul).max(base_m) as u32).clamp(6, 48);
        Self {
            focused,
            unfocused,
            top,
            right,
            bottom,
            left,
        }
    }

    /// Scales a non-negative pixel dimension while preserving explicit `0`.
    #[inline]
    pub fn scale_dim(v: u32, scale: f64) -> u32 {
        if v == 0 {
            0
        } else {
            ((v as f64 * scale).round() as u32).max(1)
        }
    }

    /// Scales shadow blur, offset, spread, and margins for HiDPI physical rendering.
    /// Exact no-op when `scale` is `1.0` or invalid.
    pub fn scaled(&self, scale: f64) -> Self {
        if !scale.is_finite() || scale <= 0.0 || (scale - 1.0).abs() < 1e-3 {
            return *self;
        }
        let s = scale.clamp(0.5, 4.0);
        let scale_layer = |l: CsdShadowLayer| CsdShadowLayer {
            offset_x: (l.offset_x as f64 * s).round().clamp(-128.0, 128.0) as i32,
            offset_y: (l.offset_y as f64 * s).round().clamp(-128.0, 128.0) as i32,
            blur_tenths: ((l.blur_tenths as f64 * s).round() as u32).clamp(10, 480),
            peak_alpha: l.peak_alpha,
            rim_alpha: l.rim_alpha,
            spread: (l.spread as f64 * s).round().clamp(-128.0, 128.0) as i32,
        };
        Self {
            focused: scale_layer(self.focused),
            unfocused: scale_layer(self.unfocused),
            top: Self::scale_dim(self.top, s),
            right: Self::scale_dim(self.right, s),
            bottom: Self::scale_dim(self.bottom, s),
            left: Self::scale_dim(self.left, s),
        }
    }
}

/// Dynamic button and headerbar layout metrics parsed from GTK3/GTK4 CSS.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GtkButtonMetrics {
    pub diameter: Option<u32>,
    pub min_width: Option<u32>,
    pub border_spacing: Option<u32>,
    pub headerbar_pad_x: Option<u32>,
    pub idle_has_bg: Option<bool>,
    pub top_highlight: Option<u32>,
    pub hover_bg: Option<u32>,
    pub pressed_bg: Option<u32>,
}

/// Geometry and visual style metrics for the CSD titlebar.
/// Acts as the single source of truth shared between layout, hit-testing, and rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CsdMetrics {
    pub height: u32,
    pub corner_radius: u32,
    pub button_diameter: u32,
    pub button_slot_width: u32,
    pub edge_padding: u32,
    pub border_width: u32,
    pub thin_icons: bool,
    pub draw_idle_button_bg: bool,
    pub draw_top_highlight: bool,
}

impl Default for CsdMetrics {
    fn default() -> Self {
        Self::adwaita()
    }
}

impl CsdMetrics {
    /// Native Cinnamon / Mint-Y metrics (`30px` bar, `18px` buttons, `8px` corners, 1px icons).
    /// Matches Mint-Y GTK3/GTK4 button spacing (`min-width: 20px` + `6px` spacing = `26px` pitch)
    /// while `edge_padding = 3` keeps the close button anchored at `win_w - 16px`.
    pub fn cinnamon_mint(meta: Option<&crate::window::desktop::MetacityFrameGeometry>) -> Self {
        Self::cinnamon_mint_with_theme(meta, None, None, None)
    }

    /// Cinnamon / Mint-Y metrics populated dynamically from Metacity XML, GTK CSS button metrics,
    /// Metacity `button-bg.svg` diameter, and whether the theme defines a top highlight color.
    pub fn cinnamon_mint_with_theme(
        meta: Option<&crate::window::desktop::MetacityFrameGeometry>,
        bm: Option<&GtkButtonMetrics>,
        svg_diameter: Option<u32>,
        has_top_highlight: Option<bool>,
    ) -> Self {
        let height = meta
            .map(|m| m.button_height)
            .filter(|&h| (22..=64).contains(&h))
            .unwrap_or(30);
        let corner_radius = meta
            .map(|m| m.rounded_top_left.min(m.rounded_top_right))
            .filter(|&r| r <= 16)
            .unwrap_or(8);
        let border_width = meta
            .map(|m| m.left_width.clamp(1, 4))
            .unwrap_or(1);

        let button_diameter = bm
            .and_then(|b| b.diameter)
            .or(svg_diameter)
            .filter(|&d| (12..=32).contains(&d))
            .unwrap_or(18)
            .min(height.saturating_sub(2).max(12));

        let (button_slot_width, edge_padding) = if let Some(b) = bm
            && let Some(min_w) = b.min_width
            && let Some(spacing) = b.border_spacing
        {
            let slot_w = (min_w + spacing).clamp(button_diameter + 4, 48);
            let pad = if let Some(hb_pad) = b.headerbar_pad_x {
                hb_pad.saturating_sub(slot_w.saturating_sub(min_w) / 2)
            } else {
                3
            };
            (slot_w, pad.min(16))
        } else {
            (26u32.max(button_diameter), 3)
        };

        let draw_idle_button_bg = bm.and_then(|b| b.idle_has_bg).unwrap_or(false);
        let draw_top_highlight = has_top_highlight
            .or_else(|| bm.map(|b| b.top_highlight.is_some()))
            .unwrap_or(true);

        Self {
            height,
            corner_radius,
            button_diameter,
            button_slot_width,
            edge_padding,
            border_width,
            thin_icons: true,
            draw_idle_button_bg,
            draw_top_highlight,
        }
    }

    /// Compact GNOME Adwaita metrics (`36px` bar, `22px` buttons, `8px` corners).
    pub fn adwaita() -> Self {
        Self {
            height: 36,
            corner_radius: 8,
            button_diameter: 22,
            button_slot_width: 32,
            edge_padding: 6,
            border_width: 1,
            thin_icons: false,
            draw_idle_button_bg: true,
            draw_top_highlight: false,
        }
    }

    /// KDE Breeze metrics (`30px` bar, `18px` buttons, `6px` corners).
    pub fn breeze() -> Self {
        Self {
            height: 30,
            corner_radius: 6,
            button_diameter: 18,
            button_slot_width: 28,
            edge_padding: 4,
            border_width: 1,
            thin_icons: true,
            draw_idle_button_bg: false,
            draw_top_highlight: false,
        }
    }

    fn enforce_invariants(mut self) -> Self {
        self.height = self.height.max(16);
        self.corner_radius = self.corner_radius.min(32);
        self.button_diameter = self
            .button_diameter
            .clamp(12, 64)
            .min(self.height.saturating_sub(2).max(12));
        self.button_slot_width = self.button_slot_width.max(self.button_diameter);
        self.border_width = self.border_width.clamp(1, 16);
        self
    }

    fn detect_cinnamon_mint_uncached() -> Self {
        let meta = crate::window::desktop::load_active_metacity_geometry();
        let svg_diam = crate::window::desktop::load_active_metacity_button_diameter();
        let is_dark = detect_is_dark();
        let theme = detect_gtk_theme_name();
        let bm = theme.as_deref().map(|t| load_gtk_button_metrics(t, is_dark));
        let has_hl = bm
            .as_ref()
            .and_then(|b| b.top_highlight.map(|_| true))
            .or_else(|| {
                theme
                    .as_deref()
                    .and_then(|t| load_gtk_theme_palette(t, is_dark))
                    .map(|p| p.top_highlight != 0)
            });
        Self::cinnamon_mint_with_theme(meta.as_ref(), bm.as_ref(), svg_diam, has_hl)
            .enforce_invariants()
    }

    /// Detects the active desktop's CSD metrics (cached with 1000ms TTL).
    pub fn detect_system() -> Self {
        Self::detect_cached("auto", Self::detect_system_uncached)
    }

    fn detect_cached(style_key: &'static str, build: fn() -> Self) -> Self {
        let now = std::time::Instant::now();
        if let Ok(guard) = CACHED_METRICS.lock()
            && let Some((key, cached, timestamp)) = *guard
            && key == style_key
            && now.duration_since(timestamp) < std::time::Duration::from_millis(1000)
        {
            return cached;
        }
        let fresh = build().enforce_invariants();
        if let Ok(mut guard) = CACHED_METRICS.lock() {
            *guard = Some((style_key, fresh, now));
        }
        fresh
    }

    pub fn detect_system_uncached() -> Self {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if desktop.contains("kde") || desktop.contains("plasma") {
            Self::breeze()
        } else if desktop.contains("cinnamon")
            || desktop.contains("mate")
            || desktop.contains("xfce")
        {
            Self::detect_cinnamon_mint_uncached()
        } else {
            let is_dark = detect_is_dark();
            if let Some(t) = detect_gtk_theme_name() {
                let bm = load_gtk_button_metrics(&t, is_dark);
                let mut m = Self::adwaita();
                if let Some(d) = bm.diameter {
                    m.button_diameter = d;
                }
                if let Some(min_w) = bm.min_width
                    && let Some(spacing) = bm.border_spacing
                {
                    m.button_slot_width = (min_w + spacing).clamp(m.button_diameter + 4, 48);
                    if let Some(hb_pad) = bm.headerbar_pad_x {
                        m.edge_padding = hb_pad
                            .saturating_sub(m.button_slot_width.saturating_sub(min_w) / 2)
                            .min(16);
                    }
                }
                if let Some(idle_bg) = bm.idle_has_bg {
                    m.draw_idle_button_bg = idle_bg;
                }
                if bm.top_highlight.is_some() {
                    m.draw_top_highlight = true;
                }
                m.enforce_invariants()
            } else {
                Self::adwaita()
            }
        }
    }

    /// Resolves metrics with optional user config overrides.
    pub fn resolve(cfg: Option<&crate::config::config::WindowDecorationsConfig>) -> Self {
        let mut metrics = match cfg
            .and_then(|c| c.style.as_deref())
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("cinnamon") | Some("mint") | Some("metacity") => {
                Self::detect_cached("cinnamon", Self::detect_cinnamon_mint_uncached)
            }
            Some("adwaita") | Some("gnome") => Self::adwaita(),
            Some("breeze") | Some("kde") => Self::breeze(),
            _ => Self::detect_system(),
        };

        if let Some(c) = cfg {
            if let Some(h) = c.height {
                metrics.height = h.clamp(22, 64);
            }
            if let Some(d) = c.button_size {
                metrics.button_diameter = d.clamp(12, 32);
                metrics.button_slot_width = metrics
                    .button_slot_width
                    .max(metrics.button_diameter + 6);
            }
            if let Some(r) = c.corner_radius {
                metrics.corner_radius = r.min(16);
            }
        }
        metrics.enforce_invariants()
    }

    /// Scales logical CSD metrics to physical framebuffer pixels for HiDPI displays.
    /// Exact no-op when `scale` is `1.0` or invalid.
    pub fn scaled(&self, scale: f64) -> Self {
        if !scale.is_finite() || scale <= 0.0 || (scale - 1.0).abs() < 1e-3 {
            return self.enforce_invariants();
        }
        let s = scale.clamp(0.5, 4.0);
        Self {
            height: ((self.height as f64 * s).round() as u32).max(16),
            corner_radius: ((self.corner_radius as f64 * s).round() as u32).min(32),
            button_diameter: ((self.button_diameter as f64 * s).round() as u32).clamp(12, 64),
            button_slot_width: ((self.button_slot_width as f64 * s).round() as u32).max(16),
            edge_padding: (self.edge_padding as f64 * s).round() as u32,
            border_width: ((self.border_width as f64 * s).round() as u32).max(1),
            thin_icons: self.thin_icons,
            draw_idle_button_bg: self.draw_idle_button_bg,
            draw_top_highlight: self.draw_top_highlight,
        }
        .enforce_invariants()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CsdButtonType {
    Minimize,
    Maximize,
    Close,
    Menu,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CsdButtonLayout {
    pub left: Vec<CsdButtonType>,
    pub right: Vec<CsdButtonType>,
}

static CACHED_PALETTE: std::sync::Mutex<Option<(CsdPalette, std::time::Instant)>> =
    std::sync::Mutex::new(None);
static CACHED_LAYOUT: std::sync::Mutex<Option<(CsdButtonLayout, std::time::Instant)>> =
    std::sync::Mutex::new(None);
static CACHED_METRICS: std::sync::Mutex<Option<(&'static str, CsdMetrics, std::time::Instant)>> =
    std::sync::Mutex::new(None);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CsdButtonRect {
    pub button_type: CsdButtonType,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub center_x: f32,
    pub center_y: f32,
}

impl CsdButtonRect {
    #[inline]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

impl Default for CsdButtonLayout {
    fn default() -> Self {
        Self {
            left: Vec::new(),
            right: vec![
                CsdButtonType::Minimize,
                CsdButtonType::Maximize,
                CsdButtonType::Close,
            ],
        }
    }
}

impl CsdButtonLayout {
    /// Parse GTK `button-layout` string format (e.g. `":minimize,maximize,close"` or `"close,minimize,maximize:"`).
    pub fn parse(s: &str) -> Self {
        let cleaned = s.trim().trim_matches('\'').trim_matches('"');
        let parts: Vec<&str> = cleaned.split(':').collect();
        if parts.len() != 2 {
            return Self::default();
        }

        let parse_side = |side: &str| -> Vec<CsdButtonType> {
            side.split(',')
                .filter_map(|token| match token.trim() {
                    "close" => Some(CsdButtonType::Close),
                    "maximize" => Some(CsdButtonType::Maximize),
                    "minimize" => Some(CsdButtonType::Minimize),
                    "menu" | "appmenu" => Some(CsdButtonType::Menu),
                    _ => None,
                })
                .collect()
        };

        let left = parse_side(parts[0]);
        let right = parse_side(parts[1]);

        if left.is_empty() && right.is_empty() {
            Self::default()
        } else {
            Self { left, right }
        }
    }

    /// Query the system desktop settings for GTK button layout (cached with 1000ms TTL).
    /// Checks `VELOX_BUTTON_LAYOUT` env var, then queries desktop gsettings
    /// (Cinnamon first if under Cinnamon desktop, otherwise GNOME).
    pub fn detect_system() -> Self {
        if let Ok(val) = std::env::var("VELOX_BUTTON_LAYOUT") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Self::parse(trimmed);
            }
        }

        let now = std::time::Instant::now();
        if let Ok(guard) = CACHED_LAYOUT.lock() {
            if let Some((ref cached, timestamp)) = *guard {
                if now.duration_since(timestamp) < std::time::Duration::from_millis(1000) {
                    return cached.clone();
                }
            }
        }

        let fresh = Self::detect_system_uncached();
        if let Ok(mut guard) = CACHED_LAYOUT.lock() {
            *guard = Some((fresh.clone(), now));
        }
        fresh
    }

    /// Performs fresh, uncached detection of the system button layout.
    #[inline]
    pub fn detect_system_uncached() -> Self {
        crate::window::desktop::detect_button_layout()
    }

    #[inline(always)]
    fn left_button_slot_metrics(i: usize, metrics: &CsdMetrics) -> (f32, f32, f32) {
        let slot_w = metrics.button_slot_width as f32;
        let pad = metrics.edge_padding as f32;
        let slot = i as f32;
        let hit_x = if i == 0 { 0.0 } else { pad + slot * slot_w };
        let hit_w = if i == 0 { pad + slot_w } else { slot_w };
        let center_x = pad + slot * slot_w + slot_w * 0.5;
        (center_x, hit_x, hit_w)
    }

    #[inline(always)]
    fn right_button_slot_metrics(i: usize, n: usize, win_w: f32, metrics: &CsdMetrics) -> (f32, f32, f32) {
        let slot_w = metrics.button_slot_width as f32;
        let pad = metrics.edge_padding as f32;
        let rev = (n - 1 - i) as f32;
        let center_x = win_w - pad - rev * slot_w - slot_w * 0.5;
        let (hit_x, hit_w) = if i == n - 1 {
            (win_w - pad - slot_w, pad + slot_w)
        } else {
            (win_w - pad - (rev + 1.0) * slot_w, slot_w)
        };
        (center_x, hit_x, hit_w)
    }

    /// Computes visual and hitbox bounding geometry for every button using explicit `CsdMetrics`.
    #[inline]
    pub fn compute_button_rects_with_metrics(
        &self,
        viewport_width: u32,
        metrics: &CsdMetrics,
    ) -> SmallVec<[CsdButtonRect; 6]> {
        let mut rects = SmallVec::with_capacity(self.left.len() + self.right.len());
        let win_w = viewport_width as f32;
        let win_h = metrics.height as f32;
        let center_y = win_h * 0.5;

        for (i, &btn_type) in self.left.iter().enumerate() {
            let (center_x, hit_x, hit_w) = Self::left_button_slot_metrics(i, metrics);
            rects.push(CsdButtonRect {
                button_type: btn_type,
                x: hit_x,
                y: 0.0,
                width: hit_w,
                height: win_h,
                center_x,
                center_y,
            });
        }

        let n = self.right.len();
        for (i, &btn_type) in self.right.iter().enumerate() {
            let (center_x, hit_x, hit_w) = Self::right_button_slot_metrics(i, n, win_w, metrics);
            rects.push(CsdButtonRect {
                button_type: btn_type,
                x: hit_x,
                y: 0.0,
                width: hit_w,
                height: win_h,
                center_x,
                center_y,
            });
        }

        rects
    }

    /// Zero-allocation hit-test against CSD buttons using explicit `CsdMetrics`.
    #[inline]
    pub fn hit_test_with_metrics(
        &self,
        px: f32,
        py: f32,
        viewport_width: u32,
        metrics: &CsdMetrics,
    ) -> Option<CsdButtonType> {
        if py < 0.0 || py >= metrics.height as f32 || px < 0.0 || px >= viewport_width as f32 {
            return None;
        }
        // Check right before left so hit-testing matches paint order if slots overlap on narrow windows.
        let win_w = viewport_width as f32;
        let n = self.right.len();
        for (i, &btn_type) in self.right.iter().enumerate() {
            let (_, hit_x, hit_w) = Self::right_button_slot_metrics(i, n, win_w, metrics);
            if px >= hit_x && px < hit_x + hit_w {
                return Some(btn_type);
            }
        }
        for (i, &btn_type) in self.left.iter().enumerate() {
            let (_, hit_x, hit_w) = Self::left_button_slot_metrics(i, metrics);
            if px >= hit_x && px < hit_x + hit_w {
                return Some(btn_type);
            }
        }
        None
    }

    /// Safe `(min_x, max_x)` bounds for centering title text using explicit `CsdMetrics`.
    #[inline]
    pub fn safe_title_bounds_with_metrics(
        &self,
        viewport_width: u32,
        metrics: &CsdMetrics,
    ) -> (f32, f32) {
        let win_w = viewport_width as f32;
        let slot_w = metrics.button_slot_width as f32;
        let pad = metrics.edge_padding as f32;
        let left_w = if self.left.is_empty() {
            12.0
        } else {
            pad + (self.left.len() as f32) * slot_w + 8.0
        };
        let right_w = if self.right.is_empty() {
            win_w - 12.0
        } else {
            win_w - (pad + (self.right.len() as f32) * slot_w + 8.0)
        };
        (left_w, right_w.max(left_w))
    }

    /// Computes precise visual and hitbox bounding geometry for every button in the layout
    /// using default Adwaita slot metrics.
    #[inline]
    pub fn compute_button_rects(
        &self,
        viewport_width: u32,
        csd_height: u32,
    ) -> SmallVec<[CsdButtonRect; 6]> {
        let m = CsdMetrics {
            height: csd_height,
            ..CsdMetrics::adwaita()
        };
        self.compute_button_rects_with_metrics(viewport_width, &m)
    }

    /// Fast zero-allocation hit-test of a coordinate `(px, py)` against the CSD buttons
    /// using default Adwaita slot metrics.
    #[inline]
    pub fn hit_test(
        &self,
        px: f32,
        py: f32,
        viewport_width: u32,
        csd_height: u32,
    ) -> Option<CsdButtonType> {
        let m = CsdMetrics {
            height: csd_height,
            ..CsdMetrics::adwaita()
        };
        self.hit_test_with_metrics(px, py, viewport_width, &m)
    }

    /// Returns safe `(min_x, max_x)` bounds for centering title text without overlapping buttons.
    #[inline]
    pub fn safe_title_bounds(&self, viewport_width: u32, csd_height: u32) -> (f32, f32) {
        let m = CsdMetrics {
            height: csd_height,
            ..CsdMetrics::adwaita()
        };
        self.safe_title_bounds_with_metrics(viewport_width, &m)
    }
}

/// Detects if `(px, py)` falls within the resize border region of the window (branch-free bitmask).
#[inline]
pub fn detect_resize_edge(
    px: f32,
    py: f32,
    width: u32,
    height: u32,
    border_px: f32,
) -> Option<crate::window::WindowResizeEdge> {
    detect_resize_edge_with_outer_pad(px, py, width, height, border_px, 0.0)
}

/// Detects if `(px, py)` falls within either the inner `border_px` band or an optional
/// `outer_pad` ring outside `[0, width] × [0, height]` (matching Wayland CSD `set_input_region`).
#[inline]
pub fn detect_resize_edge_with_outer_pad(
    px: f32,
    py: f32,
    width: u32,
    height: u32,
    border_px: f32,
    outer_pad: f32,
) -> Option<crate::window::WindowResizeEdge> {
    use crate::window::WindowResizeEdge;
    if !(px.is_finite() && py.is_finite() && border_px.is_finite() && outer_pad.is_finite()) {
        return None;
    }
    let w = width as f32;
    let h = height as f32;
    let pad = outer_pad.max(0.0);
    if px < -pad || px > w + pad || py < -pad || py > h + pad {
        return None;
    }

    let mask = (px <= border_px) as u8
        | (((px >= w - border_px) as u8) << 1)
        | (((py <= border_px) as u8) << 2)
        | (((py >= h - border_px) as u8) << 3);

    match mask {
        0b0101 => Some(WindowResizeEdge::TopLeft),
        0b0110 => Some(WindowResizeEdge::TopRight),
        0b1001 => Some(WindowResizeEdge::BottomLeft),
        0b1010 => Some(WindowResizeEdge::BottomRight),
        0b0100 => Some(WindowResizeEdge::Top),
        0b1000 => Some(WindowResizeEdge::Bottom),
        0b0001 => Some(WindowResizeEdge::Left),
        0b0010 => Some(WindowResizeEdge::Right),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsdThemeMode {
    Auto,
    Adwaita,
    Breeze,
    Light,
    Dark,
    Terminal,
}

impl CsdThemeMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            "terminal" => Self::Terminal,
            "adwaita" => Self::Adwaita,
            "breeze" => Self::Breeze,
            _ => Self::Auto,
        }
    }
}

/// Dynamic CSD color palette supporting GNOME/Cinnamon Light & Dark modes,
/// terminal palette blending, and custom config overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CsdPalette {
    pub is_light: bool,
    pub bg: u32,
    pub fg: u32,
    pub inactive_bg: u32,
    pub inactive_fg: u32,
    pub border: u32,
    pub inactive_border: u32,
    pub top_highlight: u32,
    pub button_hover_bg: u32,
    pub button_pressed_bg: u32,
    /// Optional solid hover circle color for min/max/menu buttons (0 = alpha-blend `button_hover_bg`).
    pub button_hover_bg_solid: u32,
    /// Optional solid pressed circle color for min/max/menu buttons (0 = alpha-blend `button_pressed_bg`).
    pub button_pressed_bg_solid: u32,
    /// Icon foreground color for min/max/menu buttons (0 = use `fg`).
    pub button_icon_fg: u32,
    /// Unfocused icon foreground color for min/max/menu buttons (0 = use `inactive_fg`).
    pub button_icon_inactive_fg: u32,
    /// Hovered icon foreground color for min/max/menu buttons (0 = use white/black contrast).
    pub button_icon_hover_fg: u32,
    /// Pressed icon foreground color for min/max/menu buttons (0 = use white/black contrast).
    pub button_icon_pressed_fg: u32,
    /// Optional filled idle circle color for the close button (0 = use subtle theme disk).
    pub close_bg: u32,
    /// Optional filled unfocused circle color for the close button (0 = use subtle theme disk).
    pub close_inactive_bg: u32,
    pub close_hover_bg: u32,
    pub close_pressed_bg: u32,
    pub close_hover_fg: u32,
    pub close_fg: u32,
    pub shadow: CsdShadowSpec,
}

impl Default for CsdPalette {
    fn default() -> Self {
        Self::dark()
    }
}

impl CsdPalette {
    /// Native GNOME Adwaita Dark palette
    pub fn dark() -> Self {
        Self {
            is_light: false,
            bg: 0xFF2E2E2E,
            fg: 0xFFFFFFFF,
            inactive_bg: 0xFF202020,
            inactive_fg: 0xFF808080,
            border: 0xFF1B1B1B,
            inactive_border: 0xFF1B1B1B,
            top_highlight: 0,
            button_hover_bg: 0xFFFFFFFF,
            button_pressed_bg: 0xFFFFFFFF,
            button_hover_bg_solid: 0,
            button_pressed_bg_solid: 0,
            button_icon_fg: 0,
            button_icon_inactive_fg: 0,
            button_icon_hover_fg: 0,
            button_icon_pressed_fg: 0,
            close_bg: 0,
            close_inactive_bg: 0,
            close_hover_bg: 0xFFE01B24,
            close_pressed_bg: 0xFFB2161E,
            close_hover_fg: 0xFFFFFFFF,
            close_fg: 0xFFFFFFFF,
            shadow: CsdShadowSpec::default_mint(),
        }
    }

    /// Native GNOME Adwaita Light palette
    pub fn light() -> Self {
        Self {
            is_light: true,
            bg: 0xFFEBEBEB,
            fg: 0xFF2E3436,
            inactive_bg: 0xFFF6F6F6,
            inactive_fg: 0xFF8F9193,
            border: 0xFFD1D1D1,
            inactive_border: 0xFFD1D1D1,
            top_highlight: 0,
            button_hover_bg: 0xFF000000,
            button_pressed_bg: 0xFF000000,
            button_hover_bg_solid: 0,
            button_pressed_bg_solid: 0,
            button_icon_fg: 0,
            button_icon_inactive_fg: 0,
            button_icon_hover_fg: 0,
            button_icon_pressed_fg: 0,
            close_bg: 0,
            close_inactive_bg: 0,
            close_hover_bg: 0xFFE01B24,
            close_pressed_bg: 0xFFB2161E,
            close_hover_fg: 0xFFFFFFFF,
            close_fg: 0xFF2E3436,
            shadow: CsdShadowSpec::default_mint(),
        }
    }

    /// Palette derived from the terminal theme palette (seamless unified terminal look).
    /// Titlebar background matches the terminal background perfectly, eliminating the bottom separator gap.
    pub fn terminal(palette: &crate::renderer::color::PrecomputedPalette) -> Self {
        let r = ((palette.default_bg >> 16) & 0xFF) as f32;
        let g = ((palette.default_bg >> 8) & 0xFF) as f32;
        let b = (palette.default_bg & 0xFF) as f32;
        let lum = 0.299 * r + 0.587 * g + 0.114 * b;
        let is_light = lum > 128.0;

        let red_color = if (palette.ansi_colors[1] & 0x00FFFFFF) != 0 {
            0xFF000000 | (palette.ansi_colors[1] & 0x00FFFFFF)
        } else {
            0xFFE01B24
        };

        Self {
            is_light,
            bg: palette.default_bg,
            fg: palette.default_fg,
            inactive_bg: palette.tab_inactive_bg,
            inactive_fg: palette.tab_inactive_fg,
            border: palette.default_bg,
            inactive_border: palette.default_bg,
            top_highlight: 0,
            button_hover_bg: palette.tab_accent,
            button_pressed_bg: palette.tab_accent,
            button_hover_bg_solid: 0,
            button_pressed_bg_solid: 0,
            button_icon_fg: 0,
            button_icon_inactive_fg: 0,
            button_icon_hover_fg: 0,
            button_icon_pressed_fg: 0,
            close_bg: 0,
            close_inactive_bg: 0,
            close_hover_bg: 0xFFE01B24,
            close_pressed_bg: 0xFFB2161E,
            close_hover_fg: 0xFFFFFFFF,
            close_fg: red_color,
            shadow: CsdShadowSpec::default_mint(),
        }
    }

    /// Native KDE Breeze Dark palette
    pub fn breeze_dark() -> Self {
        Self {
            is_light: false,
            bg: 0xFF2A2E32,
            fg: 0xFFFCFCFC,
            inactive_bg: 0xFF232629,
            inactive_fg: 0xFFA0A0A0,
            border: 0xFF1D2023,
            inactive_border: 0xFF1D2023,
            top_highlight: 0,
            button_hover_bg: 0xFF3DAEE9,
            button_pressed_bg: 0xFF1D99F3,
            button_hover_bg_solid: 0,
            button_pressed_bg_solid: 0,
            button_icon_fg: 0,
            button_icon_inactive_fg: 0,
            button_icon_hover_fg: 0,
            button_icon_pressed_fg: 0,
            close_bg: 0,
            close_inactive_bg: 0,
            close_hover_bg: 0xFFE93A3A,
            close_pressed_bg: 0xFFC02020,
            close_hover_fg: 0xFFFFFFFF,
            close_fg: 0xFFFCFCFC,
            shadow: CsdShadowSpec::default_mint(),
        }
    }

    /// Native KDE Breeze Light palette
    pub fn breeze_light() -> Self {
        Self {
            is_light: true,
            bg: 0xFFEFF0F1,
            fg: 0xFF232629,
            inactive_bg: 0xFFE3E5E7,
            inactive_fg: 0xFF7F8C8D,
            border: 0xFFBCBEBF,
            inactive_border: 0xFFBCBEBF,
            top_highlight: 0,
            button_hover_bg: 0xFF3DAEE9,
            button_pressed_bg: 0xFF1D99F3,
            button_hover_bg_solid: 0,
            button_pressed_bg_solid: 0,
            button_icon_fg: 0,
            button_icon_inactive_fg: 0,
            button_icon_hover_fg: 0,
            button_icon_pressed_fg: 0,
            close_bg: 0,
            close_inactive_bg: 0,
            close_hover_bg: 0xFFE93A3A,
            close_pressed_bg: 0xFFC02020,
            close_hover_fg: 0xFFFFFFFF,
            close_fg: 0xFF232629,
            shadow: CsdShadowSpec::default_mint(),
        }
    }

    /// Query the desktop settings for active GTK/desktop theme (cached with 500ms expiry
    /// for instant, zero-cost dynamic light/dark mode auto-switching).
    pub fn detect_system() -> Self {
        if let Ok(val) = std::env::var("VELOX_CSD_THEME") {
            match val.trim().to_lowercase().as_str() {
                "light" => return Self::light(),
                "dark" => return Self::dark(),
                "adwaita" => return if detect_is_dark() { Self::dark() } else { Self::light() },
                "breeze" => return if detect_is_dark() { Self::breeze_dark() } else { Self::breeze_light() },
                _ => {}
            }
        }

        let now = std::time::Instant::now();
        if let Ok(guard) = CACHED_PALETTE.lock() {
            if let Some((cached, timestamp)) = *guard {
                if now.duration_since(timestamp) < std::time::Duration::from_millis(500) {
                    return cached;
                }
            }
        }

        let fresh = Self::detect_system_uncached();
        if let Ok(mut guard) = CACHED_PALETTE.lock() {
            *guard = Some((fresh, now));
        }
        fresh
    }

    /// Invalidates the system palette, metrics, and button layout caches to force immediate detection on next frame.
    pub fn invalidate_system_cache() {
        if let Ok(mut guard) = CACHED_PALETTE.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = CACHED_LAYOUT.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = CACHED_METRICS.lock() {
            *guard = None;
        }
    }

    /// Performs fresh, uncached detection of the active desktop theme and CSS colors.
    pub fn detect_system_uncached() -> Self {
        let is_dark = detect_is_dark();
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase();

        // 1. Explicit GTK_THEME environment variable override
        if let Ok(gtk_theme) = std::env::var("GTK_THEME") {
            let name = gtk_theme.split(':').next().unwrap_or(&gtk_theme).trim();
            if !name.is_empty() {
                if let Some(palette) = load_gtk_theme_palette(name, is_dark) {
                    return palette;
                }
            }
        }

        // 2. Desktop Environment specific palettes
        if desktop.contains("kde") || desktop.contains("plasma") {
            // KDE Plasma: Native Breeze Dark / Light
            if is_dark {
                Self::breeze_dark()
            } else {
                Self::breeze_light()
            }
        } else if desktop.contains("cinnamon")
            || desktop.contains("mate")
            || desktop.contains("xfce")
        {
            // Traditional GTK desktops that theme via installed GTK CSS themes (e.g. Mint-Y, Arc, etc.)
            if let Some(palette) =
                detect_gtk_theme_name().and_then(|t| load_gtk_theme_palette(&t, is_dark))
            {
                palette
            } else if is_dark {
                Self::dark()
            } else {
                Self::light()
            }
        } else {
            // GNOME (including Ubuntu GNOME, Pop!_OS, etc.) or default fallback:
            // Native Adwaita Dark / Light
            if is_dark {
                Self::dark()
            } else {
                Self::light()
            }
        }
    }

    /// Resolve effective palette based on config and system theme
    pub fn resolve(
        decorations_config: Option<&crate::config::config::WindowDecorationsConfig>,
        terminal_palette: &crate::renderer::color::PrecomputedPalette,
    ) -> Self {
        let env_mode = std::env::var("VELOX_CSD_THEME").ok();
        let mode_str = env_mode
            .as_deref()
            .or_else(|| decorations_config.and_then(|d| d.theme.as_deref()))
            .unwrap_or("auto");
        let mode = CsdThemeMode::parse(mode_str);

        let mut palette = match mode {
            CsdThemeMode::Auto => Self::detect_system(),
            CsdThemeMode::Adwaita => {
                if detect_is_dark() {
                    Self::dark()
                } else {
                    Self::light()
                }
            }
            CsdThemeMode::Breeze => {
                if detect_is_dark() {
                    Self::breeze_dark()
                } else {
                    Self::breeze_light()
                }
            }
            CsdThemeMode::Light => Self::light(),
            CsdThemeMode::Dark => Self::dark(),
            CsdThemeMode::Terminal => Self::terminal(terminal_palette),
        };

        if let Some(cfg) = decorations_config {
            if let Some(c) = cfg
                .bg
                .as_deref()
                .and_then(crate::config::config::parse_hex_color)
            {
                let packed = 0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
                palette.bg = packed;
                let lum = 0.299 * (c.r as f32) + 0.587 * (c.g as f32) + 0.114 * (c.b as f32);
                palette.is_light = lum > 128.0;
                palette.button_hover_bg = if palette.is_light {
                    0xFF000000
                } else {
                    0xFFFFFFFF
                };
                palette.button_pressed_bg = if palette.is_light {
                    0xFF000000
                } else {
                    0xFFFFFFFF
                };
            }
            if let Some(c) = cfg
                .fg
                .as_deref()
                .and_then(crate::config::config::parse_hex_color)
            {
                palette.fg = 0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
            }
            if let Some(c) = cfg
                .inactive_bg
                .as_deref()
                .and_then(crate::config::config::parse_hex_color)
            {
                palette.inactive_bg =
                    0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
            }
            if let Some(c) = cfg
                .inactive_fg
                .as_deref()
                .and_then(crate::config::config::parse_hex_color)
            {
                palette.inactive_fg =
                    0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
            }
            if let Some(c) = cfg
                .border
                .as_deref()
                .and_then(crate::config::config::parse_hex_color)
            {
                palette.border =
                    0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
            }
            if let Some(c) = cfg
                .close_fg
                .as_deref()
                .and_then(crate::config::config::parse_hex_color)
            {
                palette.close_fg =
                    0xFF000000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
            }
        }

        palette
    }
}

/// Detects the active desktop GTK theme name from environment, Cinnamon/GNOME gsettings,
/// or user GTK settings.ini.
#[inline]
pub fn detect_gtk_theme_name() -> Option<String> {
    crate::window::desktop::detect_gtk_theme_name()
}

/// Detects whether the user prefers a dark color scheme.
#[inline]
pub fn detect_is_dark() -> bool {
    crate::window::desktop::detect_is_dark()
}

/// Discovers candidate GTK CSS files for a given theme name and dark mode preference.
pub fn find_theme_css_files(theme_name: &str, is_dark: bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let home = std::env::var("HOME").ok().map(PathBuf::from);

    // 1. User overrides in ~/.config
    if let Some(ref h) = home {
        let gtk4_user = h.join(".config/gtk-4.0/gtk.css");
        if gtk4_user.exists() {
            files.push(gtk4_user);
        }
        let gtk3_user = h.join(".config/gtk-3.0/gtk.css");
        if gtk3_user.exists() {
            files.push(gtk3_user);
        }
    }

    // 2. Search root directories (shared XDG-aware traversal-safe resolver)
    let base_dirs = crate::window::desktop::theme_search_dirs(theme_name);

    for base in base_dirs {
        if !base.is_dir() {
            continue;
        }

        if is_dark {
            let candidates = [
                base.join("gtk-4.0/gtk-dark.css"),
                base.join("gtk-4.0/gtk.css"),
                base.join("gtk-3.0/gtk-dark.css"),
                base.join("gtk-3.0/gtk.css"),
                base.join("libadwaita-1.7/defaults-dark.css"),
                base.join("libadwaita-1.5/defaults-dark.css"),
                base.join("libadwaita-1.7/defaults.css"),
            ];
            for c in candidates {
                if c.exists() && !files.contains(&c) {
                    files.push(c);
                }
            }
        } else {
            let candidates = [
                base.join("gtk-4.0/gtk.css"),
                base.join("gtk-3.0/gtk.css"),
                base.join("libadwaita-1.7/defaults-light.css"),
                base.join("libadwaita-1.5/defaults-light.css"),
                base.join("libadwaita-1.7/defaults.css"),
            ];
            for c in candidates {
                if c.exists() && !files.contains(&c) {
                    files.push(c);
                }
            }
        }
    }

    files
}

/// Adjusts brightness of a 32-bit ARGB color by a scaling factor.
pub fn adjust_brightness(c: u32, factor: f32) -> u32 {
    let a = (c >> 24) & 0xFF;
    let r = (((c >> 16) & 0xFF) as f32 * factor).clamp(0.0, 255.0) as u32;
    let g = (((c >> 8) & 0xFF) as f32 * factor).clamp(0.0, 255.0) as u32;
    let b = ((c & 0xFF) as f32 * factor).clamp(0.0, 255.0) as u32;
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Parses a CSS color value string (hex, rgb, rgba, named colors, or `@variable` reference)
/// with zero heap allocations.
pub fn parse_color_value(val: &str, defs: &HashMap<&str, &str>, depth: usize) -> Option<u32> {
    if depth > 5 {
        return None;
    }
    let trimmed = val.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return None;
    }

    // Variable reference @var_name
    if let Some(var_name) = trimmed.strip_prefix('@') {
        if let Some(target) = defs.get(var_name) {
            return parse_color_value(target, defs, depth + 1);
        }
        return None;
    }

    // Named colors
    if trimmed.eq_ignore_ascii_case("white") {
        return Some(0xFFFFFFFF);
    }
    if trimmed.eq_ignore_ascii_case("black") {
        return Some(0xFF000000);
    }
    if trimmed.eq_ignore_ascii_case("transparent") {
        return Some(0x00000000);
    }

    // Hex colors: #RGB, #RGBA, #RRGGBB, #RRGGBBAA
    if let Some(hex) = trimmed.strip_prefix('#') {
        let bytes = hex.as_bytes();
        if !bytes.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let hex_digit = |b: u8| -> u32 {
            match b {
                b'0'..=b'9' => (b - b'0') as u32,
                b'a'..=b'f' => (b - b'a' + 10) as u32,
                b'A'..=b'F' => (b - b'A' + 10) as u32,
                _ => unreachable!(),
            }
        };
        let hex_pair = |hi: u8, lo: u8| -> u32 { (hex_digit(hi) << 4) | hex_digit(lo) };
        return match bytes {
            [r, g, b] => Some(
                0xFF000000
                    | ((hex_digit(*r) * 17) << 16)
                    | ((hex_digit(*g) * 17) << 8)
                    | (hex_digit(*b) * 17),
            ),
            [r, g, b, a] => Some(
                ((hex_digit(*a) * 17) << 24)
                    | ((hex_digit(*r) * 17) << 16)
                    | ((hex_digit(*g) * 17) << 8)
                    | (hex_digit(*b) * 17),
            ),
            [r1, r2, g1, g2, b1, b2] => Some(
                0xFF000000
                    | (hex_pair(*r1, *r2) << 16)
                    | (hex_pair(*g1, *g2) << 8)
                    | hex_pair(*b1, *b2),
            ),
            [r1, r2, g1, g2, b1, b2, a1, a2] => Some(
                (hex_pair(*a1, *a2) << 24)
                    | (hex_pair(*r1, *r2) << 16)
                    | (hex_pair(*g1, *g2) << 8)
                    | hex_pair(*b1, *b2),
            ),
            _ => None,
        };
    }

    // GTK alpha(color, factor) expression, e.g. alpha(black, 0.35)
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("alpha(")
        && let Some(close_idx) = trimmed.rfind(')')
    {
        let inner = &trimmed["alpha(".len()..close_idx];
        if let Some((color_part, factor_part)) = inner.rsplit_once(',') {
            let base = parse_color_value(color_part.trim(), defs, depth + 1)?;
            let factor: f32 = factor_part.trim().parse().ok()?;
            if !factor.is_finite() {
                return None;
            }
            let base_a = ((base >> 24) & 0xFF) as f32;
            let new_a = (base_a * factor.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u32;
            return Some((new_a << 24) | (base & 0x00FFFFFF));
        }
    }

    // rgb(...) or rgba(...) or RGB(...)
    if lower.starts_with("rgb(") || lower.starts_with("rgba(") {
        let inner = if let Some(s) = lower.strip_prefix("rgba(") {
            s.strip_suffix(')')?
        } else {
            lower.strip_prefix("rgb(")?.strip_suffix(')')?
        };

        // Split by whitespace, comma, or slash without any string allocations
        let mut parts = inner
            .split(|c: char| c == ',' || c == '/' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty());

        if let (Some(r_str), Some(g_str), Some(b_str)) = (parts.next(), parts.next(), parts.next())
        {
            let r: f32 = r_str.parse().ok()?;
            let g: f32 = g_str.parse().ok()?;
            let b: f32 = b_str.parse().ok()?;
            if !(r.is_finite() && g.is_finite() && b.is_finite()) {
                return None;
            }
            let a: f32 = if let Some(a_str) = parts.next() {
                let a_trimmed = a_str.trim_end_matches('%');
                let raw = a_trimmed.parse::<f32>().ok()?;
                if !raw.is_finite() {
                    return None;
                }
                if a_str.ends_with('%') {
                    raw.clamp(0.0, 100.0) * 2.55
                } else {
                    raw.clamp(0.0, 1.0) * 255.0
                }
            } else {
                255.0
            };

            let r_u8 = r.clamp(0.0, 255.0) as u32;
            let g_u8 = g.clamp(0.0, 255.0) as u32;
            let b_u8 = b.clamp(0.0, 255.0) as u32;
            let a_u8 = a.clamp(0.0, 255.0) as u32;

            return Some((a_u8 << 24) | (r_u8 << 16) | (g_u8 << 8) | b_u8);
        }
    }

    None
}

/// Strips CSS `/* ... */` comments while respecting quoted strings (borrows zero-alloc if no comments).
fn strip_css_comments(content: &str) -> std::borrow::Cow<'_, str> {
    if !content.contains("/*") {
        return std::borrow::Cow::Borrowed(content);
    }
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut start = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push_str(&content[start..i]);
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return std::borrow::Cow::Owned(out);
            }
            out.push(' ');
            start = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&content[start..]);
    std::borrow::Cow::Owned(out)
}

/// Iterates CSS `(selector, body)` rule pairs on comment-stripped CSS while respecting
/// quoted strings and nested brace blocks (descending into `@media`/`@supports` blocks).
fn for_each_css_rule<F: FnMut(&str, &str)>(css: &str, f: &mut F) {
    let bytes = css.as_bytes();
    let mut i = 0usize;
    let mut seg_start = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if b == b';' {
            seg_start = i + 1;
            i += 1;
            continue;
        }
        if b == b'{' {
            let selector = css[seg_start..i].trim();
            let body_start = i + 1;
            let mut depth = 1usize;
            let mut j = body_start;
            let mut inner_quote: Option<u8> = None;
            let mut has_nested = false;
            while j < bytes.len() && depth > 0 {
                let c = bytes[j];
                if let Some(q) = inner_quote {
                    if c == b'\\' && j + 1 < bytes.len() {
                        j += 2;
                        continue;
                    }
                    if c == q {
                        inner_quote = None;
                    }
                    j += 1;
                    continue;
                }
                if c == b'"' || c == b'\'' {
                    inner_quote = Some(c);
                } else if c == b'{' {
                    depth += 1;
                    has_nested = true;
                } else if c == b'}' {
                    depth -= 1;
                }
                j += 1;
            }
            if depth != 0 {
                break;
            }
            let body_end = j - 1;
            let body = &css[body_start..body_end];
            if has_nested && selector.starts_with('@') {
                for_each_css_rule(body, f);
            } else {
                f(selector, body);
            }
            i = j;
            seg_start = j;
            continue;
        }
        i += 1;
    }
}

/// Collects `@define-color name value;` entries from comment-stripped CSS
/// (handles multi-line declarations and multiple declarations on a single line).
fn collect_define_colors<'a>(css: &'a str) -> HashMap<&'a str, &'a str> {
    let mut defs: HashMap<&'a str, &'a str> = HashMap::new();
    let mut cursor = 0usize;
    while let Some(rel) = css[cursor..].find("@define-color") {
        let start = cursor + rel + "@define-color".len();
        let after = &css[start..];
        if after
            .as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_whitespace())
        {
            cursor = start;
            continue;
        }
        let Some(semi_rel) = after.find(';') else {
            break;
        };
        let stmt = after[..semi_rel].trim();
        cursor = start + semi_rel + 1;
        if let Some(pos) = stmt.find(|c: char| c.is_ascii_whitespace()) {
            let name = stmt[..pos].trim();
            let val = stmt[pos..].trim();
            if !name.is_empty() && !val.is_empty() {
                defs.insert(name, val);
            }
        }
    }
    defs
}

/// Extracts a trailing CSS color token (`alpha(...)`, `rgba(...)`, `rgb(...)`, `#hex`, `@var`, named)
/// returning `(argb, remaining_prefix)`.
fn extract_trailing_color<'a>(
    layer: &'a str,
    defs: &HashMap<&str, &str>,
) -> Option<(u32, &'a str)> {
    let lower = layer.to_ascii_lowercase();
    for func in ["alpha(", "rgba(", "rgb("] {
        if let Some(pos) = lower.rfind(func)
            && let Some(c) = parse_color_value(&layer[pos..], defs, 0)
        {
            return Some((c, layer[..pos].trim()));
        }
    }
    if let Some(ws) = layer.rfind(|c: char| c.is_ascii_whitespace()) {
        let last = layer[ws..].trim();
        return parse_color_value(last, defs, 0).map(|c| (c, layer[..ws].trim()));
    }
    parse_color_value(layer, defs, 0).map(|c| (c, ""))
}

pub type GtkCssColors = (
    Option<u32>,
    Option<u32>,
    Option<u32>,
    Option<u32>,
    Option<u32>,
);

/// Parses GTK CSS text content, skipping comments/strings/nested blocks,
/// extracting headerbar background, foreground, border, and backdrop colors.
pub fn parse_gtk_css_content(content: &str, _is_dark: bool) -> GtkCssColors {
    let css = strip_css_comments(content);
    let defs = collect_define_colors(css.as_ref());

    // Check predefined named variables in themes
    let def_bg = [
        "headerbar_bg_color",
        "theme_bg_color",
        "window_bg_color",
        "mint_header",
    ]
    .iter()
    .find_map(|k| defs.get(*k).and_then(|v| parse_color_value(v, &defs, 0)));

    let def_fg = ["headerbar_fg_color", "theme_fg_color", "window_fg_color"]
        .iter()
        .find_map(|k| defs.get(*k).and_then(|v| parse_color_value(v, &defs, 0)));

    let def_border = ["headerbar_border_color", "borders", "theme_border_color"]
        .iter()
        .find_map(|k| defs.get(*k).and_then(|v| parse_color_value(v, &defs, 0)));

    let def_inactive_bg = ["headerbar_backdrop_color", "theme_backdrop_bg_color"]
        .iter()
        .find_map(|k| defs.get(*k).and_then(|v| parse_color_value(v, &defs, 0)));

    // 2. Scan CSS rule blocks targeting headerbar or .titlebar
    let mut rule_bg = None;
    let mut rule_fg = None;
    let mut rule_border = None;
    let mut rule_inactive_bg = None;
    let mut rule_inactive_fg = None;

    for_each_css_rule(css.as_ref(), &mut |selector, body| {
        let is_backdrop = selector.contains(":backdrop");
        let targets_headerbar = selector.split(',').any(|part| {
            let p = part.trim();
            (p.starts_with("headerbar")
                || p.starts_with(".titlebar")
                || p.starts_with(".csd headerbar")
                || p.starts_with(".csd .titlebar"))
                && !p.contains(" button")
                && !p.contains(" switch")
                && !p.contains(" entry")
                && !p.contains(" separator")
                && !p.contains(" label")
                && !p.contains(" iconview")
        });

        if !targets_headerbar {
            return;
        }
        for decl in body.split(';') {
            if let Some((k, v)) = decl.trim().split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if let Some(c) = parse_color_value(val, &defs, 0) {
                    if is_backdrop {
                        if (key == "background-color" || key == "background")
                            && rule_inactive_bg.is_none()
                        {
                            rule_inactive_bg = Some(c);
                        } else if key == "color" && rule_inactive_fg.is_none() {
                            rule_inactive_fg = Some(c);
                        }
                    } else if (key == "background-color" || key == "background")
                        && rule_bg.is_none()
                    {
                        rule_bg = Some(c);
                    } else if key == "color" && rule_fg.is_none() {
                        rule_fg = Some(c);
                    } else if (key == "border-color" || key == "border-bottom-color")
                        && rule_border.is_none()
                    {
                        rule_border = Some(c);
                    }
                }
            }
        }
    });

    let bg = rule_bg.or(def_bg);
    let fg = rule_fg.or(def_fg);
    let border = rule_border.or(def_border);
    let inactive_bg = rule_inactive_bg.or(def_inactive_bg);
    let inactive_fg = rule_inactive_fg;

    (bg, fg, border, inactive_bg, inactive_fg)
}

/// Alpha-composites a potentially translucent `src` ARGB color over an opaque `dst` ARGB color.
#[inline]
fn flatten_over_opaque(dst: u32, src: u32) -> u32 {
    let a = (src >> 24) & 0xFF;
    if a == 255 {
        return src;
    }
    if a == 0 {
        return 0xFF000000 | (dst & 0x00FFFFFF);
    }
    let inv_a = 255 - a;
    let r = (((src >> 16) & 0xFF) * a + ((dst >> 16) & 0xFF) * inv_a) / 255;
    let g = (((src >> 8) & 0xFF) * a + ((dst >> 8) & 0xFF) * inv_a) / 255;
    let b = ((src & 0xFF) * a + (dst & 0xFF) * inv_a) / 255;
    0xFF000000 | (r << 16) | (g << 8) | b
}

/// Extracts the primary circle color from a GTK4 `radial-gradient(...)` declaration.
fn parse_radial_gradient_color(val: &str, defs: &HashMap<&str, &str>) -> Option<u32> {
    let lower = val.to_ascii_lowercase();
    let start = lower.find("radial-gradient(")?;
    let rest = &val[start + "radial-gradient(".len()..];
    let end = rest.rfind(')')?;
    let inner = &rest[..end];
    for part in inner.split(',') {
        let trimmed = part.trim();
        let lower_part = trimmed.to_ascii_lowercase();
        if lower_part.starts_with("circle") || lower_part.starts_with("ellipse") || lower_part.starts_with("at ") {
            continue;
        }
        // Strip trailing color-stop position (e.g. "#1f9ede 65%")
        let color_token = if lower_part.starts_with("rgb(") || lower_part.starts_with("rgba(") {
            if let Some(close_paren) = trimmed.find(')') {
                &trimmed[..=close_paren]
            } else {
                trimmed
            }
        } else {
            trimmed.split_whitespace().next().unwrap_or(trimmed)
        };
        if let Some(c) = parse_color_value(color_token, defs, 0) {
            return Some(c);
        }
    }
    None
}

#[derive(Debug, Default, Clone, Copy)]
struct GtkCloseButtonColors {
    bg: Option<u32>,
    inactive_bg: Option<u32>,
    hover_bg: Option<u32>,
    pressed_bg: Option<u32>,
    fg: Option<u32>,
    hover_fg: Option<u32>,
}

/// Parses `windowcontrols button.close` styling rules from GTK4 CSS content.
fn parse_gtk_close_button_colors(content: &str) -> GtkCloseButtonColors {
    let css = strip_css_comments(content);
    let defs = collect_define_colors(css.as_ref());
    let mut out = GtkCloseButtonColors::default();

    for_each_css_rule(css.as_ref(), &mut |selector, body| {
        if !selector.contains("button.close") {
            return;
        }

        for part in selector.split(',') {
            let p = part.trim();
            let is_window_close = (p.contains("windowcontrols button.close")
                || p.contains("headerbar button.titlebutton.close")
                || p.contains(".titlebar button.titlebutton.close"))
                && !p.contains("minimize")
                && !p.contains("maximize")
                && !p.contains(":disabled")
                && !p.contains(":insensitive");
            if !is_window_close {
                continue;
            }

            let is_hover = p.contains(":hover");
            let is_active = p.contains(":active") || p.contains(":checked");
            let is_backdrop = p.contains(":backdrop");

            for decl in body.split(';') {
                let Some((k, v)) = decl.trim().split_once(':') else {
                    continue;
                };
                let key = k.trim();
                let val = v.trim();
                if key == "background-image" {
                    if let Some(c) = parse_radial_gradient_color(val, &defs) {
                        if is_backdrop && out.inactive_bg.is_none() {
                            out.inactive_bg = Some(c);
                        } else if is_active && !is_backdrop && out.pressed_bg.is_none() {
                            out.pressed_bg = Some(c);
                        } else if is_hover && !is_backdrop && out.hover_bg.is_none() {
                            out.hover_bg = Some(c);
                        } else if !is_hover && !is_active && !is_backdrop && out.bg.is_none() {
                            out.bg = Some(c);
                        }
                    }
                } else if key == "background-color" {
                    if let Some(c) = parse_color_value(val, &defs, 0)
                        && (c >> 24) > 0
                    {
                        if is_backdrop && out.inactive_bg.is_none() {
                            out.inactive_bg = Some(c);
                        } else if is_active && !is_backdrop && out.pressed_bg.is_none() {
                            out.pressed_bg = Some(c);
                        } else if is_hover && !is_backdrop && out.hover_bg.is_none() {
                            out.hover_bg = Some(c);
                        } else if !is_hover && !is_active && !is_backdrop && out.bg.is_none() {
                            out.bg = Some(c);
                        }
                    }
                } else if key == "color"
                    && let Some(c) = parse_color_value(val, &defs, 0)
                {
                    if is_hover && !is_backdrop && out.hover_fg.is_none() {
                        out.hover_fg = Some(c);
                    } else if !is_hover && !is_active && !is_backdrop && out.fg.is_none() {
                        out.fg = Some(c);
                    }
                }
            }
        }
    });

    out
}

#[derive(Debug, Default, Clone, Copy)]
struct GtkWmColors {
    bg: Option<u32>,
    inactive_bg: Option<u32>,
    fg: Option<u32>,
    inactive_fg: Option<u32>,
    border: Option<u32>,
    inactive_border: Option<u32>,
    top_highlight: Option<u32>,
    button_hover_bg: Option<u32>,
    button_active_bg: Option<u32>,
    icon_fg: Option<u32>,
    icon_unfocused_fg: Option<u32>,
    icon_hover_fg: Option<u32>,
    icon_active_fg: Option<u32>,
    close_bg: Option<u32>,
    close_hover_bg: Option<u32>,
    close_active_bg: Option<u32>,
    close_icon_fg: Option<u32>,
    wm_shadow: Option<u32>,
}

/// Parses Cinnamon / Mint-Y `@define-color wm_*` frame variables from GTK3/GTK4 CSS.
fn parse_gtk_wm_colors(content: &str) -> GtkWmColors {
    let css = strip_css_comments(content);
    let defs = collect_define_colors(css.as_ref());

    let get = |key: &str| defs.get(key).and_then(|v| parse_color_value(v, &defs, 0));

    GtkWmColors {
        bg: get("wm_bg"),
        inactive_bg: get("wm_bg_unfocused"),
        fg: get("wm_title"),
        inactive_fg: get("wm_title_unfocused"),
        border: get("wm_border"),
        inactive_border: get("wm_border_unfocused"),
        top_highlight: get("wm_highlight"),
        button_hover_bg: get("wm_button_hover_bg"),
        button_active_bg: get("wm_button_active_bg"),
        icon_fg: get("wm_icon_bg"),
        icon_unfocused_fg: get("wm_icon_unfocused_bg"),
        icon_hover_fg: get("wm_icon_hover_bg"),
        icon_active_fg: get("wm_icon_active_bg"),
        close_bg: get("wm_button_close_bg"),
        close_hover_bg: get("wm_button_close_hover_bg"),
        close_active_bg: get("wm_button_close_active_bg"),
        close_icon_fg: get("wm_icon_close_bg"),
        wm_shadow: get("wm_shadow"),
    }
}

fn parse_px_i32(tok: &str) -> Option<i32> {
    let cleaned = tok.trim().trim_end_matches("px");
    cleaned.parse::<f32>().ok().map(|v| v.round() as i32)
}

fn parse_px_f32(tok: &str) -> Option<f32> {
    let cleaned = tok.trim().trim_end_matches("px");
    cleaned.parse::<f32>().ok()
}

fn split_css_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_box_shadow_layer(val: &str, defs: &HashMap<&str, &str>) -> (Option<CsdShadowLayer>, Option<u8>) {
    let mut blurred: Option<CsdShadowLayer> = None;
    let mut rim_alpha: Option<u8> = None;

    for raw_layer in split_css_top_level_commas(val) {
        let mut layer = raw_layer.trim();
        if layer.eq_ignore_ascii_case("none") {
            continue;
        }
        let lower_layer = layer.to_ascii_lowercase();
        if lower_layer
            .split_whitespace()
            .any(|t| t == "inset")
        {
            continue;
        }
        layer = layer.trim();
        let Some((color, len_part)) = extract_trailing_color(layer, defs) else {
            continue;
        };
        let a_u8 = (color >> 24) & 0xFF;
        if a_u8 == 0 {
            continue;
        }

        let mut lens: Vec<f32> = Vec::with_capacity(4);
        let mut bad_len = false;
        for tok in len_part.split_whitespace() {
            if let Some(v) = parse_px_f32(tok) {
                if !v.is_finite() {
                    bad_len = true;
                    break;
                }
                lens.push(v);
            } else {
                bad_len = true;
                break;
            }
        }
        if bad_len || lens.len() < 3 {
            continue;
        }
        let blur = lens[2];
        if blur < 0.0 {
            continue;
        }
        let offset_x = lens[0].clamp(-64.0, 64.0).round() as i32;
        let offset_y = lens[1].clamp(-64.0, 64.0).round() as i32;
        let blur = blur.clamp(0.0, 64.0);
        let spread = lens.get(3).copied().unwrap_or(0.0).clamp(-64.0, 64.0).round() as i32;

        if blur > 0.0 && blurred.is_none() {
            let peak_alpha = ((a_u8 as f32) * 0.45).round().clamp(12.0, 96.0) as u8;
            let blur_tenths = (blur * 8.33).round().clamp(20.0, 140.0) as u32;
            blurred = Some(CsdShadowLayer {
                offset_x,
                offset_y,
                blur_tenths,
                peak_alpha,
                rim_alpha: 0,
                spread,
            });
        } else if blur == 0.0 && spread > 0 && rim_alpha.is_none() {
            rim_alpha = Some(((a_u8 as f32) * 0.62).round().clamp(0.0, 64.0) as u8);
        }
    }

    (blurred, rim_alpha)
}

/// Parses `decoration { box-shadow: ...; margin: ...; }` and `decoration:backdrop`
/// from GTK3/GTK4 CSS content.
pub fn parse_gtk_decoration_shadow(
    content: &str,
) -> (Option<CsdShadowLayer>, Option<CsdShadowLayer>, Option<u32>) {
    let css = strip_css_comments(content);
    let defs = collect_define_colors(css.as_ref());
    let mut focused: Option<CsdShadowLayer> = None;
    let mut focused_rim: Option<u8> = None;
    let mut unfocused: Option<CsdShadowLayer> = None;
    let mut unfocused_rim: Option<u8> = None;
    let mut margin: Option<u32> = None;

    for_each_css_rule(css.as_ref(), &mut |selector, body| {
        let mut is_normal = false;
        let mut is_backdrop = false;
        for part in selector.split(',') {
            let p = part.trim();
            if p == "decoration" {
                is_normal = true;
            } else if p == "decoration:backdrop" {
                is_backdrop = true;
            }
        }
        if !is_normal && !is_backdrop {
            return;
        }

        for decl in body.split(';') {
            let Some((k, v)) = decl.trim().split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key == "box-shadow" {
                let (layer, rim) = parse_box_shadow_layer(val, &defs);
                if is_normal {
                    if layer.is_some() {
                        focused = layer;
                    }
                    if rim.is_some() {
                        focused_rim = rim;
                    }
                }
                if is_backdrop {
                    if layer.is_some() {
                        unfocused = layer;
                    }
                    if rim.is_some() {
                        unfocused_rim = rim;
                    }
                }
            } else if is_normal
                && (key == "margin"
                    || key == "margin-top"
                    || key == "margin-right"
                    || key == "margin-bottom"
                    || key == "margin-left")
            {
                let max_m = val
                    .split_whitespace()
                    .filter_map(parse_px_i32)
                    .filter(|&m| m > 0)
                    .max();
                if let Some(m) = max_m {
                    let clamped = (m as u32).clamp(6, 48);
                    margin = Some(margin.map_or(clamped, |prev| prev.max(clamped)));
                }
            }
        }
    });

    if let (Some(f), Some(r)) = (&mut focused, focused_rim) {
        f.rim_alpha = r;
    }
    if let (Some(u), Some(r)) = (&mut unfocused, unfocused_rim) {
        u.rim_alpha = r;
    }
    (focused, unfocused, margin)
}

fn parse_radial_gradient_stop_pct(val: &str) -> Option<(f32, bool)> {
    let lower = val.to_ascii_lowercase();
    let start = lower.find("radial-gradient(")?;
    let rest = &val[start + "radial-gradient(".len()..];
    let end = rest.rfind(')')?;
    let inner = &rest[..end];
    let mut is_closest_side = false;
    for part in split_css_top_level_commas(inner) {
        let lp = part.trim().to_ascii_lowercase();
        if lp.contains("closest-side") {
            is_closest_side = true;
        }
        if lp.starts_with("circle") || lp.starts_with("ellipse") || lp.starts_with("at ") {
            continue;
        }
        if let Some(pct_tok) = part.split_whitespace().find(|t| t.ends_with('%'))
            && let Ok(num) = pct_tok.trim_end_matches('%').parse::<f32>()
            && num.is_finite()
            && num > 10.0
            && num <= 100.0
        {
            return Some((num, is_closest_side));
        }
    }
    None
}

/// Parses GTK4/GTK3 `windowcontrols`, `windowcontrols button`, `windowcontrols button.close`,
/// and `headerbar` layout metrics in cascade order (last matching rule wins).
pub fn parse_gtk_button_metrics(content: &str) -> GtkButtonMetrics {
    let css = strip_css_comments(content);
    let defs = collect_define_colors(css.as_ref());
    let mut out = GtkButtonMetrics::default();
    let mut close_bg_size: Option<(u32, u32)> = None;
    let mut close_stop: Option<(f32, bool)> = None;

    for_each_css_rule(css.as_ref(), &mut |selector, body| {
        let mut is_windowcontrols = false;
        let mut is_wc_button = false;
        let mut is_wc_button_hover = false;
        let mut is_wc_button_active = false;
        let mut is_wc_close = false;
        let mut is_headerbar = false;

        for part in selector.split(',') {
            let p = part.trim();
            if p.contains(":checked")
                || p.contains(":backdrop")
                || p.contains(":disabled")
                || p.contains(":insensitive")
                || p.contains(".text-button")
                || p.contains(".osd")
                || p.contains(".popup")
                || p.contains(".selection-mode")
            {
                continue;
            }
            if p == "headerbar button.titlebutton:hover" {
                is_wc_button_hover = true;
                continue;
            }
            if p == "headerbar button.titlebutton:active" {
                is_wc_button_active = true;
                continue;
            }
            if p.contains(":hover") || p.contains(":active") {
                continue;
            }
            if p == "windowcontrols" {
                is_windowcontrols = true;
            } else if p == "windowcontrols button" || p == "headerbar button.titlebutton" {
                is_wc_button = true;
            } else if p == "windowcontrols button.close"
                || p == "headerbar button.titlebutton.close"
            {
                is_wc_close = true;
            } else if p == "headerbar" || p == ".titlebar:not(headerbar)" {
                is_headerbar = true;
            }
        }

        if !is_windowcontrols
            && !is_wc_button
            && !is_wc_button_hover
            && !is_wc_button_active
            && !is_wc_close
            && !is_headerbar
        {
            return;
        }

        for decl in body.split(';') {
            let Some((k, v)) = decl.trim().split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();

            if is_windowcontrols && key == "border-spacing" {
                if let Some(first) = val.split_whitespace().next()
                    && let Some(n) = parse_px_i32(first)
                    && (0..=24).contains(&n)
                {
                    out.border_spacing = Some(n as u32);
                }
            } else if is_wc_button {
                if key == "min-width" {
                    if let Some(n) = parse_px_i32(val)
                        && (12..=40).contains(&n)
                    {
                        out.min_width = Some(n as u32);
                    }
                } else if key == "background-color"
                    && let Some(c) = parse_color_value(val, &defs, 0)
                {
                    out.idle_has_bg = Some((c >> 24) > 0);
                }
            } else if is_wc_button_hover && key == "background-color" {
                if let Some(c) = parse_color_value(val, &defs, 0)
                    && (c >> 24) > 0
                {
                    out.hover_bg = Some(c);
                }
            } else if is_wc_button_active && key == "background-color" {
                if let Some(c) = parse_color_value(val, &defs, 0)
                    && (c >> 24) > 0
                {
                    out.pressed_bg = Some(c);
                }
            } else if is_wc_close {
                if key == "background-size" {
                    let nums: Vec<i32> = val
                        .split_whitespace()
                        .filter_map(parse_px_i32)
                        .collect();
                    if let Some(&w) = nums.first()
                        && (12..=36).contains(&w)
                    {
                        let h = nums.get(1).copied().unwrap_or(w).clamp(12, 36);
                        close_bg_size = Some((w as u32, h as u32));
                    }
                } else if key == "background-image"
                    && let Some(stop) = parse_radial_gradient_stop_pct(val)
                {
                    close_stop = Some(stop);
                }
            } else if is_headerbar {
                if key == "padding" {
                    let parts: Vec<i32> = val.split_whitespace().filter_map(parse_px_i32).collect();
                    let pad_x = match parts.as_slice() {
                        [all] => Some(*all),
                        [_, h] => Some(*h),
                        [_, h, _] => Some(*h),
                        [_, r, _, l] => Some((*r).max(*l)),
                        _ => None,
                    };
                    if let Some(px) = pad_x
                        && (0..=24).contains(&px)
                    {
                        out.headerbar_pad_x = Some(px as u32);
                    }
                } else if (key == "padding-left" || key == "padding-right")
                    && let Some(px) = parse_px_i32(val)
                    && (0..=24).contains(&px)
                {
                    out.headerbar_pad_x = Some(px as u32);
                } else if key == "box-shadow" && val.to_ascii_lowercase().contains("inset") {
                    for layer in split_css_top_level_commas(val) {
                        if layer.to_ascii_lowercase().contains("inset")
                            && let Some((c, _)) = extract_trailing_color(layer.trim(), &defs)
                        {
                            out.top_highlight = Some(c);
                            break;
                        }
                    }
                }
            }
        }
    });

    if let (Some((bw, bh)), Some((pct, closest_side))) = (close_bg_size, close_stop) {
        let ref_span = if closest_side {
            bw.min(bh) as f32
        } else {
            ((bw * bw + bh * bh) as f32).sqrt()
        };
        let diam = (ref_span * (pct / 100.0)).round() as u32;
        if (12..=32).contains(&diam) {
            out.diameter = Some(diam);
        }
    }

    out
}

/// Loads button and headerbar layout metrics from installed GTK theme CSS files.
pub fn load_gtk_button_metrics(theme_name: &str, is_dark: bool) -> GtkButtonMetrics {
    let css_files = find_theme_css_files(theme_name, is_dark);
    let mut merged = GtkButtonMetrics::default();
    for path in css_files {
        if let Ok(content) = fs::read_to_string(&path) {
            let parsed = parse_gtk_button_metrics(&content);
            if merged.diameter.is_none() {
                merged.diameter = parsed.diameter;
            }
            if merged.min_width.is_none() {
                merged.min_width = parsed.min_width;
            }
            if merged.border_spacing.is_none() {
                merged.border_spacing = parsed.border_spacing;
            }
            if merged.headerbar_pad_x.is_none() {
                merged.headerbar_pad_x = parsed.headerbar_pad_x;
            }
            if merged.idle_has_bg.is_none() {
                merged.idle_has_bg = parsed.idle_has_bg;
            }
            if merged.top_highlight.is_none() {
                merged.top_highlight = parsed.top_highlight;
            }
            if merged.hover_bg.is_none() {
                merged.hover_bg = parsed.hover_bg;
            }
            if merged.pressed_bg.is_none() {
                merged.pressed_bg = parsed.pressed_bg;
            }
        }
    }
    merged
}

/// Loads palette colors from installed GTK theme CSS files.
/// Prioritizes Cinnamon/Mint-Y `@define-color wm_*` frame definitions, then falls back
/// to `headerbar` / `.titlebar` and GTK4 `windowcontrols button.close` CSS rules.
pub fn load_gtk_theme_palette(theme_name: &str, is_dark: bool) -> Option<CsdPalette> {
    let css_files = find_theme_css_files(theme_name, is_dark);
    if css_files.is_empty() {
        return None;
    }

    let mut final_bg = None;
    let mut final_fg = None;
    let mut final_border = None;
    let mut final_inactive_bg = None;
    let mut final_inactive_fg = None;
    let mut wm = GtkWmColors::default();
    let mut close_colors = GtkCloseButtonColors::default();
    let mut shadow_focused: Option<CsdShadowLayer> = None;
    let mut shadow_unfocused: Option<CsdShadowLayer> = None;
    let mut shadow_margin_css: Option<u32> = None;
    let mut hb_top_highlight: Option<u32> = None;
    let mut tb_hover_bg: Option<u32> = None;
    let mut tb_pressed_bg: Option<u32> = None;

    for path in css_files {
        if let Ok(content) = fs::read_to_string(&path) {
            let parsed_wm = parse_gtk_wm_colors(&content);
            macro_rules! merge_opt {
                ($dst:expr, $src:expr) => {
                    if $dst.is_none() {
                        $dst = $src;
                    }
                };
            }
            merge_opt!(wm.bg, parsed_wm.bg);
            merge_opt!(wm.inactive_bg, parsed_wm.inactive_bg);
            merge_opt!(wm.fg, parsed_wm.fg);
            merge_opt!(wm.inactive_fg, parsed_wm.inactive_fg);
            merge_opt!(wm.border, parsed_wm.border);
            merge_opt!(wm.inactive_border, parsed_wm.inactive_border);
            merge_opt!(wm.top_highlight, parsed_wm.top_highlight);
            merge_opt!(wm.button_hover_bg, parsed_wm.button_hover_bg);
            merge_opt!(wm.button_active_bg, parsed_wm.button_active_bg);
            merge_opt!(wm.icon_fg, parsed_wm.icon_fg);
            merge_opt!(wm.icon_unfocused_fg, parsed_wm.icon_unfocused_fg);
            merge_opt!(wm.icon_hover_fg, parsed_wm.icon_hover_fg);
            merge_opt!(wm.icon_active_fg, parsed_wm.icon_active_fg);
            merge_opt!(wm.close_bg, parsed_wm.close_bg);
            merge_opt!(wm.close_hover_bg, parsed_wm.close_hover_bg);
            merge_opt!(wm.close_active_bg, parsed_wm.close_active_bg);
            merge_opt!(wm.close_icon_fg, parsed_wm.close_icon_fg);
            merge_opt!(wm.wm_shadow, parsed_wm.wm_shadow);

            let (bg, fg, border, inact_bg, inact_fg) = parse_gtk_css_content(&content, is_dark);
            merge_opt!(final_bg, bg);
            merge_opt!(final_fg, fg);
            merge_opt!(final_border, border);
            merge_opt!(final_inactive_bg, inact_bg);
            merge_opt!(final_inactive_fg, inact_fg);

            let parsed_close = parse_gtk_close_button_colors(&content);
            merge_opt!(close_colors.bg, parsed_close.bg);
            merge_opt!(close_colors.inactive_bg, parsed_close.inactive_bg);
            merge_opt!(close_colors.hover_bg, parsed_close.hover_bg);
            merge_opt!(close_colors.pressed_bg, parsed_close.pressed_bg);
            merge_opt!(close_colors.fg, parsed_close.fg);
            merge_opt!(close_colors.hover_fg, parsed_close.hover_fg);

            let (sf, su, sm) = parse_gtk_decoration_shadow(&content);
            merge_opt!(shadow_focused, sf);
            merge_opt!(shadow_unfocused, su);
            merge_opt!(shadow_margin_css, sm);

            let parsed_bm = parse_gtk_button_metrics(&content);
            if hb_top_highlight.is_none() {
                hb_top_highlight = parsed_bm.top_highlight;
            }
            if tb_hover_bg.is_none() {
                tb_hover_bg = parsed_bm.hover_bg;
            }
            if tb_pressed_bg.is_none() {
                tb_pressed_bg = parsed_bm.pressed_bg;
            }

            if (wm.bg.is_some() || final_bg.is_some())
                && shadow_focused.is_some()
                && shadow_unfocused.is_some()
            {
                break;
            }
        }
    }

    let raw_bg = wm.bg.or(final_bg)?;
    let bg = 0xFF000000 | (raw_bg & 0x00FFFFFF);

    let r = ((bg >> 16) & 0xFF) as f32;
    let g = ((bg >> 8) & 0xFF) as f32;
    let b = (bg & 0xFF) as f32;
    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
    let is_light = lum > 128.0;

    let raw_fg = wm
        .fg
        .or(final_fg)
        .unwrap_or(if is_light { 0xFF2E3436 } else { 0xFFFFFFFF });
    let fg = flatten_over_opaque(bg, raw_fg);

    let raw_border = wm.border.or(final_border).unwrap_or_else(|| {
        if is_light {
            adjust_brightness(bg, 0.90)
        } else {
            adjust_brightness(bg, 0.80)
        }
    });
    let border = 0xFF000000 | (raw_border & 0x00FFFFFF);

    let raw_inactive_bg = wm.inactive_bg.or(final_inactive_bg).unwrap_or_else(|| {
        if is_light {
            adjust_brightness(bg, 1.04)
        } else {
            adjust_brightness(bg, 0.85)
        }
    });
    let inactive_bg = flatten_over_opaque(bg, raw_inactive_bg);

    let raw_inactive_fg = wm
        .inactive_fg
        .or(final_inactive_fg)
        .unwrap_or(if is_light { 0xFF8F9193 } else { 0xFF808080 });
    let inactive_fg = flatten_over_opaque(inactive_bg, raw_inactive_fg);

    let inactive_border = wm
        .inactive_border
        .map(|c| 0xFF000000 | (c & 0x00FFFFFF))
        .unwrap_or(border);
    let top_highlight = wm
        .top_highlight
        .or(hb_top_highlight)
        .map(|c| flatten_over_opaque(bg, c))
        .unwrap_or(0);

    let mut default_shadow = CsdShadowSpec::default_mint();
    if shadow_focused.is_none()
        && let Some(wm_s) = wm.wm_shadow
        && ((wm_s >> 24) > 0)
    {
        let a = ((wm_s >> 24) & 0xFF) as f32;
        default_shadow.focused.peak_alpha = (a * 0.65).round().clamp(16.0, 96.0) as u8;
    }
    let shadow = if shadow_focused.is_some() || shadow_unfocused.is_some() {
        CsdShadowSpec::from_layers(
            shadow_focused.unwrap_or(default_shadow.focused),
            shadow_unfocused.unwrap_or(default_shadow.unfocused),
            shadow_margin_css,
        )
    } else {
        default_shadow
    };

    let button_hover_bg_solid = wm
        .button_hover_bg
        .or(tb_hover_bg)
        .map(|c| flatten_over_opaque(bg, c))
        .unwrap_or(0);
    let button_pressed_bg_solid = wm
        .button_active_bg
        .or(tb_pressed_bg)
        .map(|c| flatten_over_opaque(bg, c))
        .unwrap_or(0);
    let button_icon_fg = wm.icon_fg.map(|c| flatten_over_opaque(bg, c)).unwrap_or(0);
    let button_icon_inactive_fg = wm
        .icon_unfocused_fg
        .map(|c| flatten_over_opaque(inactive_bg, c))
        .unwrap_or(0);
    let button_icon_hover_fg = wm
        .icon_hover_fg
        .map(|c| {
            let base = if button_hover_bg_solid != 0 {
                button_hover_bg_solid
            } else {
                bg
            };
            flatten_over_opaque(base, c)
        })
        .unwrap_or(0);
    let button_icon_pressed_fg = wm
        .icon_active_fg
        .map(|c| {
            let base = if button_pressed_bg_solid != 0 {
                button_pressed_bg_solid
            } else {
                bg
            };
            flatten_over_opaque(base, c)
        })
        .unwrap_or(0);

    let close_bg = close_colors
        .bg
        .or(wm.close_bg)
        .map(|c| flatten_over_opaque(bg, c))
        .unwrap_or(0);
    let close_inactive_bg = close_colors
        .inactive_bg
        .map(|c| flatten_over_opaque(inactive_bg, c))
        .unwrap_or(0);
    let close_hover_bg = close_colors
        .hover_bg
        .or(wm.close_hover_bg)
        .map(|c| flatten_over_opaque(bg, c))
        .unwrap_or(0xFFE01B24);
    let close_pressed_bg = close_colors
        .pressed_bg
        .or(wm.close_active_bg)
        .map(|c| flatten_over_opaque(bg, c))
        .unwrap_or(0xFFB2161E);
    let close_fg_base = if close_bg != 0 { close_bg } else { bg };
    let close_fg = close_colors
        .fg
        .or(wm.close_icon_fg)
        .map(|c| flatten_over_opaque(close_fg_base, c))
        .unwrap_or(if is_light { 0xFF2E3436 } else { 0xFFFFFFFF });
    let close_hover_fg = close_colors
        .hover_fg
        .or(close_colors.fg)
        .or(wm.close_icon_fg)
        .map(|c| flatten_over_opaque(close_hover_bg, c))
        .unwrap_or(0xFFFFFFFF);

    Some(CsdPalette {
        is_light,
        bg,
        fg,
        inactive_bg,
        inactive_fg,
        border,
        inactive_border,
        top_highlight,
        button_hover_bg: if is_light { 0xFF000000 } else { 0xFFFFFFFF },
        button_pressed_bg: if is_light { 0xFF000000 } else { 0xFFFFFFFF },
        button_hover_bg_solid,
        button_pressed_bg_solid,
        button_icon_fg,
        button_icon_inactive_fg,
        button_icon_hover_fg,
        button_icon_pressed_fg,
        close_bg,
        close_inactive_bg,
        close_hover_bg,
        close_pressed_bg,
        close_hover_fg,
        close_fg,
        shadow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_csd_button_layout_parsing() {
        let layout1 = CsdButtonLayout::parse("':minimize,maximize,close'");
        assert_eq!(layout1.left, vec![]);
        assert_eq!(
            layout1.right,
            vec![
                CsdButtonType::Minimize,
                CsdButtonType::Maximize,
                CsdButtonType::Close
            ]
        );

        let layout2 = CsdButtonLayout::parse("'close,minimize,maximize:'");
        assert_eq!(
            layout2.left,
            vec![
                CsdButtonType::Close,
                CsdButtonType::Minimize,
                CsdButtonType::Maximize
            ]
        );
        assert_eq!(layout2.right, vec![]);

        let layout3 = CsdButtonLayout::parse("':close'");
        assert_eq!(layout3.left, vec![]);
        assert_eq!(layout3.right, vec![CsdButtonType::Close]);

        let layout_gnome_default = CsdButtonLayout::parse("'appmenu:close'");
        assert_eq!(layout_gnome_default.left, vec![CsdButtonType::Menu]);
        assert_eq!(layout_gnome_default.right, vec![CsdButtonType::Close]);

        let layout_gnome_full = CsdButtonLayout::parse("'appmenu:minimize,maximize,close'");
        assert_eq!(layout_gnome_full.left, vec![CsdButtonType::Menu]);
        assert_eq!(
            layout_gnome_full.right,
            vec![
                CsdButtonType::Minimize,
                CsdButtonType::Maximize,
                CsdButtonType::Close
            ]
        );

        let layout_menu_keyword = CsdButtonLayout::parse("'menu:close'");
        assert_eq!(layout_menu_keyword.left, vec![CsdButtonType::Menu]);
        assert_eq!(layout_menu_keyword.right, vec![CsdButtonType::Close]);
    }

    #[test]
    fn test_csd_hit_test_right_aligned() {
        let layout = CsdButtonLayout::default();
        let width = 800;
        let height = 38;

        // Top right corner (800 - 10 = 790, y = 19) should hit Close
        assert_eq!(
            layout.hit_test(790.0, 19.0, width, height),
            Some(CsdButtonType::Close)
        );

        // Middle button (750.0, 19.0) should hit Maximize
        assert_eq!(
            layout.hit_test(750.0, 19.0, width, height),
            Some(CsdButtonType::Maximize)
        );

        // Leftmost right button (720.0, 19.0) should hit Minimize
        assert_eq!(
            layout.hit_test(720.0, 19.0, width, height),
            Some(CsdButtonType::Minimize)
        );

        // Center of window should hit None
        assert_eq!(layout.hit_test(400.0, 19.0, width, height), None);

        // Below titlebar should hit None
        assert_eq!(layout.hit_test(790.0, 42.0, width, height), None);
    }

    #[test]
    fn test_detect_resize_edge() {
        let (w, h) = (800, 600);
        let border = 6.0;

        assert_eq!(
            detect_resize_edge(2.0, 2.0, w, h, border),
            Some(crate::window::WindowResizeEdge::TopLeft)
        );
        assert_eq!(
            detect_resize_edge(798.0, 2.0, w, h, border),
            Some(crate::window::WindowResizeEdge::TopRight)
        );
        assert_eq!(
            detect_resize_edge(2.0, 598.0, w, h, border),
            Some(crate::window::WindowResizeEdge::BottomLeft)
        );
        assert_eq!(
            detect_resize_edge(798.0, 598.0, w, h, border),
            Some(crate::window::WindowResizeEdge::BottomRight)
        );
        assert_eq!(
            detect_resize_edge(400.0, 2.0, w, h, border),
            Some(crate::window::WindowResizeEdge::Top)
        );
        assert_eq!(
            detect_resize_edge(400.0, 598.0, w, h, border),
            Some(crate::window::WindowResizeEdge::Bottom)
        );
        assert_eq!(
            detect_resize_edge(2.0, 300.0, w, h, border),
            Some(crate::window::WindowResizeEdge::Left)
        );
        assert_eq!(
            detect_resize_edge(798.0, 300.0, w, h, border),
            Some(crate::window::WindowResizeEdge::Right)
        );
        assert_eq!(detect_resize_edge(400.0, 300.0, w, h, border), None);
    }

    #[test]
    fn test_parse_gtk_decoration_shadow_and_button_metrics() {
        let gtk3_css = r#"
            decoration {
                border-radius: 8px 8px 0 0;
                box-shadow: 0 3px 9px 1px rgba(0, 0, 0, 0.5), 0 0 0 1px rgba(0, 0, 0, 0.23);
                margin: 10px;
            }
            decoration:backdrop {
                box-shadow: 0 3px 9px 1px transparent, 0 2px 6px 2px rgba(0, 0, 0, 0.2), 0 0 0 1px rgba(0, 0, 0, 0.18);
            }
        "#;
        let (focused, unfocused, margin) = parse_gtk_decoration_shadow(gtk3_css);
        let f = focused.expect("focused shadow layer must parse");
        let u = unfocused.expect("backdrop shadow layer must parse");
        assert_eq!(f.offset_y, 3);
        assert_eq!(f.spread, 1);
        assert!(f.peak_alpha > u.peak_alpha);
        assert!(f.rim_alpha > 0);
        assert_eq!(u.offset_y, 2);
        assert_eq!(u.spread, 2);
        assert_eq!(margin, Some(10));

        let gtk4_css = r#"
            windowcontrols button {
                min-width: 24px;
                padding-left: 5px;
                padding-right: 5px;
            }
            windowcontrols {
                border-spacing: 6px;
            }
            windowcontrols button {
                min-width: 20px;
                padding: 5px 2px;
                background-color: transparent;
            }
            windowcontrols button.close {
                background-size: 20px 20px;
                background-image: radial-gradient(circle at 50%, #1f9ede, #1f9ede 65%, #EBEBED 65%);
            }
            headerbar, .titlebar:not(headerbar) {
                padding: 0 6px;
                box-shadow: inset 0 1px #EEEEEE;
            }
        "#;
        let bm = parse_gtk_button_metrics(gtk4_css);
        assert_eq!(bm.min_width, Some(20), "later cascade rule must win");
        assert_eq!(bm.border_spacing, Some(6));
        assert_eq!(bm.headerbar_pad_x, Some(6));
        assert_eq!(bm.idle_has_bg, Some(false));
        assert_eq!(bm.diameter, Some(18));
        assert_eq!(bm.top_highlight, Some(0xFFEEEEEE));

        let metrics = CsdMetrics::cinnamon_mint_with_theme(None, Some(&bm), None, None);
        assert_eq!(metrics.button_diameter, 18);
        assert_eq!(metrics.button_slot_width, 26);
        assert_eq!(metrics.edge_padding, 3);
        assert!(!metrics.draw_idle_button_bg);
        assert!(metrics.draw_top_highlight);

        let offset_css = r#"
            decoration {
                box-shadow: 4px 3px 9px 1px rgba(0, 0, 0, 0.5);
            }
        "#;
        let (off_f, _, _) = parse_gtk_decoration_shadow(offset_css);
        let off_layer = off_f.expect("offset shadow layer must parse");
        assert_eq!(off_layer.offset_x, 4);
        assert_eq!(off_layer.offset_y, 3);
        let off_spec = CsdShadowSpec::from_layers(off_layer, off_layer, None);
        assert!(
            off_spec.right > off_spec.left,
            "positive offset_x must expand right margin ({}) beyond left ({})",
            off_spec.right,
            off_spec.left
        );

        let wm_css = "@define-color wm_shadow alpha(black, 0.35);";
        let wm_colors = parse_gtk_wm_colors(wm_css);
        let wm_s = wm_colors.wm_shadow.expect("wm_shadow must parse");
        assert!(((wm_s >> 24) & 0xFF) > 80);
    }

    #[test]
    fn test_csd_metrics_and_shadow_scaled() {
        let base = CsdMetrics::cinnamon_mint(None);
        assert_eq!(base.scaled(1.0), base);
        let m15 = base.scaled(1.5);
        assert_eq!(m15.height, 45);
        assert_eq!(m15.button_diameter, 27);
        assert_eq!(m15.button_slot_width, 39);
        assert_eq!(m15.corner_radius, 12);

        let sh = CsdShadowSpec::default_mint();
        assert_eq!(sh.scaled(1.0), sh);
        let sh2 = sh.scaled(2.0);
        assert_eq!(sh2.bottom, sh.bottom * 2);
        assert_eq!(sh2.focused.offset_y, sh.focused.offset_y * 2);
    }

    #[test]
    fn test_csd_palette_defaults_and_resolution() {
        let dark = CsdPalette::dark();
        assert!(!dark.is_light);
        assert_eq!(dark.bg, 0xFF2E2E2E);
        assert_eq!(dark.fg, 0xFFFFFFFF);

        let light = CsdPalette::light();
        assert!(light.is_light);
        assert_eq!(light.bg, 0xFFEBEBEB);
        assert_eq!(light.fg, 0xFF2E3436);

        assert_eq!(CsdThemeMode::parse("light"), CsdThemeMode::Light);
        assert_eq!(CsdThemeMode::parse("dark"), CsdThemeMode::Dark);
        assert_eq!(CsdThemeMode::parse("terminal"), CsdThemeMode::Terminal);
        assert_eq!(CsdThemeMode::parse("adwaita"), CsdThemeMode::Adwaita);
        assert_eq!(CsdThemeMode::parse("breeze"), CsdThemeMode::Breeze);
        assert_eq!(CsdThemeMode::parse("anything_else"), CsdThemeMode::Auto);
    }

    #[test]
    fn test_parse_color_value_formats() {
        let defs = HashMap::new();
        // 6-digit hex
        assert_eq!(parse_color_value("#222226", &defs, 0), Some(0xFF222226));
        // 8-digit hex
        assert_eq!(parse_color_value("#12345680", &defs, 0), Some(0x80123456));
        // 3-digit hex
        assert_eq!(parse_color_value("#fff", &defs, 0), Some(0xFFFFFFFF));
        // 4-digit hex
        assert_eq!(parse_color_value("#1234", &defs, 0), Some(0x44112233));
        // Malformed / non-ASCII hex strings must return None without panicking
        assert_eq!(parse_color_value("#éa", &defs, 0), None);
        assert_eq!(parse_color_value("#éab", &defs, 0), None);
        assert_eq!(parse_color_value("#ééé", &defs, 0), None);
        assert_eq!(parse_color_value("#éééé", &defs, 0), None);
        assert_eq!(parse_color_value("#12🦀", &defs, 0), None);
        assert_eq!(parse_color_value("#+12", &defs, 0), None);
        assert_eq!(parse_color_value("#xyz", &defs, 0), None);
        // named color
        assert_eq!(parse_color_value("white", &defs, 0), Some(0xFFFFFFFF));
        assert_eq!(parse_color_value("transparent", &defs, 0), Some(0x00000000));
        // rgb(...)
        assert_eq!(
            parse_color_value("rgb(46, 46, 51)", &defs, 0),
            Some(0xFF2E2E33)
        );
        // rgba(...) with fractional alpha
        assert_eq!(
            parse_color_value("rgba(255, 255, 255, 0.87)", &defs, 0),
            Some(0xDDFFFFFF)
        );
        // CSS Color Level 4 RGB(r g b / a%)
        assert_eq!(
            parse_color_value("RGB(0 0 6/36%)", &defs, 0),
            Some(0x5B000006)
        );
    }

    #[test]
    fn test_parse_gtk_css_content_variables_and_rules() {
        let css = r#"
            @define-color mint_header #222226;
            @define-color window_bg_color @mint_header;
            @define-color headerbar_bg_color @window_bg_color;

            headerbar,
            .titlebar:not(headerbar) {
                border-color: #18181b;
                color: rgba(255, 255, 255, 0.87);
                background-color: @headerbar_bg_color;
            }

            headerbar:backdrop,
            .titlebar:backdrop:not(headerbar) {
                color: rgba(255, 255, 255, 0.47);
            }
        "#;

        let (bg, fg, border, inact_bg, inact_fg) = parse_gtk_css_content(css, true);
        assert_eq!(
            bg,
            Some(0xFF222226),
            "headerbar background must be extracted via variable chain"
        );
        assert_eq!(
            fg,
            Some(0xDDFFFFFF),
            "headerbar foreground color must be extracted"
        );
        assert_eq!(border, Some(0xFF18181B), "border color must be extracted");
        assert_eq!(
            inact_fg,
            Some(0x77FFFFFF),
            "backdrop inactive foreground must be extracted"
        );
        assert!(inact_bg.is_none());
    }

    #[test]
    fn test_parse_gtk_css_content_with_comments() {
        let css = "headerbar { /* inline comment */ background-color: #123456; /* multiline\n comment */ color: white; }";
        let (bg, fg, ..) = parse_gtk_css_content(css, true);
        assert_eq!(bg, Some(0xFF123456));
        assert_eq!(fg, Some(0xFFFFFFFF));
    }

    #[test]
    fn test_adjust_brightness() {
        let color = 0xFF808080;
        let darker = adjust_brightness(color, 0.5);
        assert_eq!(darker, 0xFF404040);
        let brighter = adjust_brightness(color, 1.5);
        assert_eq!(brighter, 0xFFC0C0C0);
    }

    #[test]
    fn test_flatten_over_opaque_and_mint_close_colors() {
        // Translucent black over #EBEBED must be fully opaque dark gray
        let flattened = flatten_over_opaque(0xFFEBEBED, 0xDD000000);
        assert_eq!(flattened >> 24, 0xFF);
        assert_ne!(flattened, 0xFFEBEBED);

        let css = r#"
            windowcontrols button.close {
              background-image: radial-gradient(circle at 50%, #1f9ede, #1f9ede 65%, #EBEBED 65%); }
            windowcontrols button.close, windowcontrols button.close:hover, windowcontrols button.close:active, windowcontrols button.close:backdrop {
              color: #FFFFFF; }
            windowcontrols button.close:backdrop {
              background-image: radial-gradient(circle at 50%, #a9a9ab, #a9a9ab 65%, #EBEBED 65%); }
            windowcontrols button.close:hover {
              background-image: radial-gradient(circle at 50%, #34a8e3, #34a8e3 65%, #EBEBED 65%); }
            windowcontrols button.close:active {
              background-image: radial-gradient(circle at 50%, #1c8ec8, #1c8ec8 65%, #EBEBED 65%); }
        "#;
        let close = parse_gtk_close_button_colors(css);
        assert_eq!(close.bg, Some(0xFF1F9EDE));
        assert_eq!(close.inactive_bg, Some(0xFFA9A9AB));
        assert_eq!(close.hover_bg, Some(0xFF34A8E3));
        assert_eq!(close.pressed_bg, Some(0xFF1C8EC8));
        assert_eq!(close.fg, Some(0xFFFFFFFF));
        assert_eq!(close.hover_fg, Some(0xFFFFFFFF));
    }

    #[test]
    fn test_csd_palette_alpha_integrity() {
        let palettes = [
            CsdPalette::dark(),
            CsdPalette::light(),
            CsdPalette::breeze_dark(),
            CsdPalette::breeze_light(),
        ];
        for p in palettes {
            assert_eq!(p.bg >> 24, 0xFF, "bg must be fully opaque");
            assert_eq!(p.fg >> 24, 0xFF, "fg must be fully opaque");
            assert_eq!(p.border >> 24, 0xFF, "border must be fully opaque");
            assert_eq!(p.button_hover_bg >> 24, 0xFF, "button_hover_bg must have 0xFF alpha");
            assert_eq!(p.button_pressed_bg >> 24, 0xFF, "button_pressed_bg must have 0xFF alpha");
            assert_eq!(p.close_hover_bg >> 24, 0xFF, "close_hover_bg must have 0xFF alpha");
            assert_eq!(p.close_pressed_bg >> 24, 0xFF, "close_pressed_bg must have 0xFF alpha");
            assert_eq!(p.close_hover_fg >> 24, 0xFF, "close_hover_fg must have 0xFF alpha");
            assert_eq!(p.close_fg >> 24, 0xFF, "close_fg must have 0xFF alpha");
        }
    }

    #[test]
    fn test_csd_cache_invalidation() {
        CsdPalette::invalidate_system_cache();
        assert!(CACHED_PALETTE.lock().unwrap().is_none());
        assert!(CACHED_LAYOUT.lock().unwrap().is_none());
    }

    #[test]
    fn test_csd_hardening_invariants_and_css_edge_cases() {
        // parse_color_value rejects NaN/inf and clamps CSS rgba alpha to [0, 1]
        let defs = HashMap::new();
        assert_eq!(parse_color_value("rgba(0, 0, 0, NaN)", &defs, 0), None);
        assert_eq!(parse_color_value("rgba(0, 0, 0, inf)", &defs, 0), None);
        assert_eq!(
            parse_color_value("rgba(0, 0, 0, 1.5)", &defs, 0),
            Some(0xFF000000)
        );
        assert_eq!(
            parse_color_value("alpha(black, 1.5)", &defs, 0),
            Some(0xFF000000)
        );

        // CSS comments with braces and @media nesting must not break rule scanning
        let css = r#"
            /* headerbar { background-color: #ff0000; } */
            @media screen {
                headerbar {
                    background-color: #112233;
                    box-shadow: inset 0 1px alpha(white, 0.5);
                }
            }
            decoration {
                box-shadow: 0 2px 8px 0 alpha(black, 0.4);
                margin: 8px 12px;
            }
            windowcontrols { border-spacing: 6px 0; }
        "#;
        let (bg, _, _, _, _) = parse_gtk_css_content(css, true);
        assert_eq!(bg, Some(0xFF112233));
        let (f, _, m) = parse_gtk_decoration_shadow(css);
        assert!(f.is_some());
        assert_eq!(m, Some(12));
        let bm = parse_gtk_button_metrics(css);
        assert_eq!(bm.border_spacing, Some(6));
        assert!(bm.top_highlight.is_some());

        // CsdShadowSpec::scaled preserves explicit 0 margin and rejects NaN
        let mut zero_left = CsdShadowSpec::default_mint();
        zero_left.left = 0;
        assert_eq!(zero_left.scaled(2.0).left, 0);
        assert_eq!(zero_left.scaled(f64::NAN), zero_left);

        // CsdMetrics invariants: button_diameter <= height, scaled proportional at 2x
        let cfg = crate::config::config::WindowDecorationsConfig {
            height: Some(22),
            button_size: Some(32),
            ..Default::default()
        };
        let resolved = CsdMetrics::resolve(Some(&cfg));
        assert!(resolved.button_diameter <= resolved.height);
        let m2 = CsdMetrics::adwaita().scaled(2.0);
        assert_eq!(m2.button_diameter, 44);
        assert_eq!(m2.corner_radius, 16);

        // detect_resize_edge_with_outer_pad activates the 4px outer ring
        use crate::window::WindowResizeEdge;
        assert_eq!(
            detect_resize_edge_with_outer_pad(-2.0, 50.0, 200, 100, 5.0, 4.0),
            Some(WindowResizeEdge::Left)
        );
        assert_eq!(
            detect_resize_edge_with_outer_pad(-5.0, 50.0, 200, 100, 5.0, 4.0),
            None
        );

        // Narrow overlapping hit-test prefers right (painted on top) over left
        let layout = CsdButtonLayout::parse("menu:close");
        let metrics = CsdMetrics::adwaita();
        assert_eq!(
            layout.hit_test_with_metrics(15.0, 10.0, 30, &metrics),
            Some(CsdButtonType::Close)
        );
    }

    #[test]
    fn test_csd_menu_button_hit_test() {
        let layout = CsdButtonLayout::parse("'appmenu:close'");
        let width = 800;
        let height = 38;

        // Left button slot (x = 20, y = 19) should hit Menu
        assert_eq!(layout.hit_test(20.0, 19.0, width, height), Some(CsdButtonType::Menu));

        // Right button slot (x = 790, y = 19) should hit Close
        assert_eq!(layout.hit_test(790.0, 19.0, width, height), Some(CsdButtonType::Close));

        // Center should hit None
        assert_eq!(layout.hit_test(400.0, 19.0, width, height), None);
    }
}
