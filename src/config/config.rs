use crate::screen::cell::Color;
use serde::{Deserialize, Serialize};

fn default_font_family() -> String {
    "monospace".to_string()
}

fn default_font_size() -> f32 {
    14.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FontConfig {
    #[serde(default = "default_font_family")]
    pub font_family: String,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    #[serde(default)]
    pub font_scale_multiplier: Option<f32>,
    #[serde(default)]
    pub bold_is_bright: Option<bool>,
    #[serde(default)]
    pub line_height: Option<f32>,
    #[serde(default)]
    pub nerd_font_scale: Option<f32>,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            font_family: default_font_family(),
            font_size: default_font_size(),
            font_scale_multiplier: Some(1.5),
            bold_is_bright: Some(true),
            line_height: None,
            nerd_font_scale: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct WindowConfig {
    #[serde(default)]
    pub scrollback_limit: Option<usize>,
    #[serde(default)]
    pub infinite_scrollback: Option<bool>,

    #[serde(default)]
    pub scroll_multiplier: Option<f64>,
    #[serde(default)]
    pub smooth_scroll: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_limit: Option<u32>,
    #[serde(default)]
    pub repeat_delay: Option<u64>,
    #[serde(default)]
    pub repeat_rate: Option<u32>,
    #[serde(default)]
    pub padding_x: Option<f32>,
    #[serde(default)]
    pub padding_y: Option<f32>,
    #[serde(default)]
    pub cursor_shape: Option<String>,
    #[serde(default)]
    pub cursor_blink: Option<bool>,
    #[serde(default)]
    pub cursor_color: Option<String>,
    #[serde(default)]
    pub cursor_text_color: Option<String>,
    #[serde(default)]
    pub scroll_on_output: Option<bool>,
    #[serde(default)]
    pub scroll_on_keystroke: Option<bool>,
    #[serde(default)]
    pub opacity: Option<f32>,
    /// PNG shown behind the terminal. Relative paths start at the folder of the config file.
    #[serde(default)]
    pub background_image: Option<String>,
    /// How strongly the background colour covers the image.
    #[serde(default)]
    pub background_darkness: Option<f32>,
    /// One of [`BACKGROUND_IMAGE_MODES`].
    #[serde(default)]
    pub background_image_mode: Option<String>,
    /// One of [`BACKGROUND_ALIGN_HORIZ`].
    #[serde(default)]
    pub background_image_align_horiz: Option<String>,
    /// One of [`BACKGROUND_ALIGN_VERT`].
    #[serde(default)]
    pub background_image_align_vert: Option<String>,
    #[serde(default)]
    pub window_dim: Option<f32>,
    #[serde(default)]
    pub working_directory: Option<String>,
    #[serde(default)]
    pub live_config_reload: Option<bool>,
    #[serde(default)]
    pub hide_mouse_on_typing: Option<bool>,
    #[serde(default)]
    pub confirm_on_exit: Option<bool>,
    #[serde(default)]
    pub audible_bell: Option<bool>,
    #[serde(default)]
    pub visible_bell: Option<bool>,
    #[serde(default)]
    pub bell_notification: Option<bool>,
    #[serde(default)]
    pub urgent_bell: Option<bool>,
    #[serde(default)]
    pub bell_notify_only_when_unfocused: Option<bool>,
    #[serde(default)]
    pub bell_sound: Option<String>,
    #[serde(default)]
    pub csd_theme: Option<String>,
    #[serde(default)]
    pub decorations: Option<WindowDecorationsConfig>,
}

/// How the background image is fitted to a pane. Same choices as in GNOME Terminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundImageMode {
    /// Covers the pane, ignoring the proportions of the image.
    StretchAndFill,
    /// As large as possible without cutting anything off.
    ScaleAndFit,
    /// As small as possible while covering the pane; the rest is cut off.
    ScaleAndCrop,
    /// Repeated at its original size.
    Tiling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundAlign {
    Start,
    Center,
    End,
}

pub const BACKGROUND_IMAGE_MODES: [(&str, BackgroundImageMode); 4] = [
    ("stretch_and_fill", BackgroundImageMode::StretchAndFill),
    ("scale_and_fit", BackgroundImageMode::ScaleAndFit),
    ("scale_and_crop", BackgroundImageMode::ScaleAndCrop),
    ("tiling", BackgroundImageMode::Tiling),
];
pub const BACKGROUND_ALIGN_HORIZ: [(&str, BackgroundAlign); 3] = [
    ("left", BackgroundAlign::Start),
    ("center", BackgroundAlign::Center),
    ("right", BackgroundAlign::End),
];
pub const BACKGROUND_ALIGN_VERT: [(&str, BackgroundAlign); 3] = [
    ("top", BackgroundAlign::Start),
    ("middle", BackgroundAlign::Center),
    ("bottom", BackgroundAlign::End),
];
pub const DEFAULT_BACKGROUND_DARKNESS: f32 = 0.5;

fn find_choice<T: Copy>(choices: &[(&str, T)], name: Option<&str>) -> Option<T> {
    let name = name?.trim();
    choices.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|&(_, value)| value)
}

/// Turns the configured path of the background image into a usable one. Empty means no image.
pub fn resolve_background_path(raw: &str) -> Option<std::path::PathBuf> {
    resolve_path(
        raw,
        std::env::var_os("HOME").map(Into::into),
        crate::config::loader::config_path().and_then(|p| p.parent().map(Into::into)),
    )
}

fn resolve_path(
    raw: &str,
    home: Option<std::path::PathBuf>,
    base: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let in_home = raw.strip_prefix('~').filter(|rest| rest.is_empty() || rest.starts_with('/'));
    if let (Some(rest), Some(home)) = (in_home, home) {
        return Some(home.join(rest.trim_start_matches('/')));
    }
    // Joining an absolute path replaces the base.
    Some(base.unwrap_or_default().join(raw))
}

/// Why a file obviously cannot be used as background image, judging by its first bytes.
pub fn background_image_problem(path: &std::path::Path) -> Option<&'static str> {
    use std::io::Read;
    let Ok(metadata) = std::fs::metadata(path) else {
        return Some("file not found");
    };
    if !metadata.is_file() {
        return Some("not a file");
    }
    let mut signature = [0; 8];
    match std::fs::File::open(path).map(|mut file| file.read_exact(&mut signature)) {
        Err(_) => Some("file cannot be read"),
        Ok(Ok(())) if signature == *b"\x89PNG\r\n\x1a\n" => None,
        Ok(_) => Some("not a PNG image"),
    }
}

/// Images shown with the Kitty graphics protocol.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct GraphicsConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Memory for decoded images per screen.
    #[serde(default)]
    pub memory_limit_mb: Option<u32>,
    /// Memory for decoded images across all tabs and windows.
    #[serde(default)]
    pub total_memory_limit_mb: Option<u32>,
}

impl GraphicsConfig {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn total_limit_bytes(&self) -> usize {
        limit_bytes(self.total_memory_limit_mb, crate::graphics::DEFAULT_TOTAL_LIMIT_MB)
    }

    /// Never more than the total, so that a single screen always stays within both limits.
    pub fn screen_limit_bytes(&self) -> usize {
        limit_bytes(self.memory_limit_mb, crate::graphics::DEFAULT_SCREEN_LIMIT_MB)
            .min(self.total_limit_bytes())
    }
}

fn limit_bytes(megabytes: Option<u32>, default: u32) -> usize {
    megabytes.unwrap_or(default).clamp(1, 2048) as usize * 1024 * 1024
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct WindowDecorationsConfig {
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub style: Option<String>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub button_size: Option<u32>,
    #[serde(default)]
    pub corner_radius: Option<u32>,
    #[serde(default)]
    pub bg: Option<String>,
    #[serde(default)]
    pub fg: Option<String>,
    #[serde(default)]
    pub inactive_bg: Option<String>,
    #[serde(default)]
    pub inactive_fg: Option<String>,
    #[serde(default)]
    pub border: Option<String>,
    #[serde(default)]
    pub close_fg: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ConfigColors {
    #[serde(default, alias = "colorscheme", alias = "color_scheme")]
    pub theme: Option<String>,
    #[serde(default)]
    pub default_fg: Option<String>,
    #[serde(default)]
    pub default_bg: Option<String>,
    #[serde(default)]
    pub black: Option<String>,
    #[serde(default)]
    pub red: Option<String>,
    #[serde(default)]
    pub green: Option<String>,
    #[serde(default)]
    pub yellow: Option<String>,
    #[serde(default)]
    pub blue: Option<String>,
    #[serde(default)]
    pub magenta: Option<String>,
    #[serde(default)]
    pub cyan: Option<String>,
    #[serde(default)]
    pub white: Option<String>,
    #[serde(default)]
    pub bright_black: Option<String>,
    #[serde(default)]
    pub bright_red: Option<String>,
    #[serde(default)]
    pub bright_green: Option<String>,
    #[serde(default)]
    pub bright_yellow: Option<String>,
    #[serde(default)]
    pub bright_blue: Option<String>,
    #[serde(default)]
    pub bright_magenta: Option<String>,
    #[serde(default)]
    pub bright_cyan: Option<String>,
    #[serde(default)]
    pub bright_white: Option<String>,
}

/// Controls when the tab bar is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub enum TabBarVisibility {
    #[default]
    Auto,
    Always,
    Never,
}

impl<'de> serde::Deserialize<'de> for TabBarVisibility {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(match s.to_ascii_lowercase().as_str() {
            "always" | "true" | "show" => Self::Always,
            "never" | "false" | "hide" => Self::Never,
            _ => Self::Auto,
        })
    }
}

fn default_true() -> bool {
    true
}

fn deserialize_tab_font_size<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;

    struct TabFontSizeVisitor;

    impl<'de> de::Visitor<'de> for TabFontSizeVisitor {
        type Value = Option<f32>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a float, integer, or \"default\"")
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            if v > 0 && v <= 512 {
                Ok(Some(v as f32))
            } else {
                Ok(None)
            }
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            if v > 0 && v <= 512 {
                Ok(Some(v as f32))
            } else {
                Ok(None)
            }
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            if v.is_finite() && v > 0.0 {
                Ok(Some((v as f32).clamp(1.0, 512.0)))
            } else {
                Ok(None)
            }
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let trimmed = v.trim();
            if trimmed.eq_ignore_ascii_case("default") {
                Ok(None)
            } else if let Ok(sz) = trimmed.parse::<f32>() {
                if sz.is_finite() && sz > 0.0 {
                    Ok(Some(sz.clamp(1.0, 512.0)))
                } else {
                    Ok(None)
                }
            } else {
                Ok(None)
            }
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: de::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(self)
        }
    }

    deserializer.deserialize_any(TabFontSizeVisitor)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TabsConfig {
    #[serde(default)]
    pub show_tab_bar: TabBarVisibility,
    #[serde(default)]
    pub tab_bar_height: Option<f32>,
    #[serde(default = "default_true")]
    pub show_close_button: bool,
    #[serde(default)]
    pub show_new_tab_button: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_tab_font_size",
        skip_serializing_if = "Option::is_none"
    )]
    pub font_size: Option<f32>,
    #[serde(default)]
    pub tab_accent_color: Option<String>,
}

fn default_separator_size() -> f32 {
    2.0
}

fn default_minimum_columns() -> usize {
    20
}

fn default_minimum_rows() -> usize {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PanesConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_separator_size")]
    pub separator_size: f32,
    #[serde(default = "default_minimum_columns")]
    pub minimum_columns: usize,
    #[serde(default = "default_minimum_rows")]
    pub minimum_rows: usize,
    #[serde(default)]
    pub separator_color: Option<String>,
    #[serde(default)]
    pub active_separator_color: Option<String>,
    #[serde(default)]
    pub padding_x: Option<f32>,
    #[serde(default)]
    pub padding_y: Option<f32>,
}

impl Default for PanesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            separator_size: default_separator_size(),
            minimum_columns: default_minimum_columns(),
            minimum_rows: default_minimum_rows(),
            separator_color: None,
            active_separator_color: None,
            padding_x: None,
            padding_y: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub font: FontConfig,
    #[serde(default)]
    pub window: WindowConfig,
    #[serde(default)]
    pub tabs: TabsConfig,
    #[serde(default)]
    pub panes: PanesConfig,
    #[serde(default)]
    pub graphics: GraphicsConfig,
    #[serde(default)]
    pub colors: Option<ConfigColors>,
    #[serde(default, alias = "colorscheme", alias = "color_scheme")]
    pub theme: Option<String>,

    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub app_title: Option<String>,
    #[serde(default)]
    pub single_instance: Option<bool>,
    #[serde(default)]
    pub working_directory: Option<String>,
    #[serde(default)]
    pub live_config_reload: Option<bool>,

    // Top-level fallback fields for legacy flat TOML files
    #[serde(
        default,
        rename = "font_family",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) font_family_legacy: Option<String>,
    #[serde(default, rename = "font_size", skip_serializing_if = "Option::is_none")]
    pub(crate) font_size_legacy: Option<f32>,
    #[serde(
        default,
        rename = "font_scale_multiplier",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) font_scale_multiplier_legacy: Option<f32>,
    #[serde(
        default,
        rename = "bold_is_bright",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) bold_is_bright_legacy: Option<bool>,
    #[serde(
        default,
        rename = "line_height",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) line_height_legacy: Option<f32>,
    #[serde(
        default,
        rename = "nerd_font_scale",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) nerd_font_scale_legacy: Option<f32>,
    #[serde(
        default,
        rename = "scrollback_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) scrollback_limit_legacy: Option<usize>,
    #[serde(
        default,
        rename = "infinite_scrollback",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) infinite_scrollback_legacy: Option<bool>,

    #[serde(
        default,
        rename = "scroll_multiplier",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) scroll_multiplier_legacy: Option<f64>,
    #[serde(default, rename = "fps_limit", skip_serializing_if = "Option::is_none")]
    pub(crate) fps_limit_legacy: Option<u32>,
    #[serde(default, rename = "padding_x", skip_serializing_if = "Option::is_none")]
    pub(crate) padding_x_legacy: Option<f32>,
    #[serde(default, rename = "padding_y", skip_serializing_if = "Option::is_none")]
    pub(crate) padding_y_legacy: Option<f32>,
    #[serde(
        default,
        rename = "cursor_shape",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) cursor_shape_legacy: Option<String>,
    #[serde(
        default,
        rename = "cursor_blink",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) cursor_blink_legacy: Option<bool>,
    #[serde(
        default,
        rename = "cursor_color",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) cursor_color_legacy: Option<String>,
    #[serde(
        default,
        rename = "cursor_text_color",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) cursor_text_color_legacy: Option<String>,
    #[serde(
        default,
        rename = "scroll_on_output",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) scroll_on_output_legacy: Option<bool>,
    #[serde(
        default,
        rename = "scroll_on_keystroke",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) scroll_on_keystroke_legacy: Option<bool>,
    #[serde(
        default,
        rename = "default_fg",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) default_fg_legacy: Option<String>,
    #[serde(
        default,
        rename = "default_bg",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) default_bg_legacy: Option<String>,
    #[serde(default, rename = "opacity", skip_serializing_if = "Option::is_none")]
    pub(crate) opacity_legacy: Option<f32>,
    #[serde(
        default,
        rename = "window_dim",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) window_dim_legacy: Option<f32>,
    #[serde(
        default,
        rename = "tab_accent_color",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) tab_accent_color_legacy: Option<String>,
    #[serde(
        default,
        rename = "tab_font_size",
        deserialize_with = "deserialize_tab_font_size",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) tab_font_size_legacy: Option<f32>,
    #[serde(
        default,
        rename = "hide_mouse_on_typing",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) hide_mouse_on_typing_legacy: Option<bool>,
    #[serde(
        default,
        rename = "decorations_theme",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) decorations_theme_legacy: Option<String>,
}

impl Config {
    pub fn decorations_config(&self) -> Option<WindowDecorationsConfig> {
        let cfg = if let Some(ref d) = self.window.decorations {
            let mut c = d.clone();
            if c.theme.is_none() && self.window.csd_theme.is_some() {
                c.theme = self.window.csd_theme.clone();
            }
            Some(c)
        } else if let Some(ref t) = self.window.csd_theme {
            Some(WindowDecorationsConfig {
                theme: Some(t.clone()),
                ..Default::default()
            })
        } else if let Some(ref t) = self.decorations_theme_legacy {
            Some(WindowDecorationsConfig {
                theme: Some(t.clone()),
                ..Default::default()
            })
        } else {
            None
        };
        if let Some(ref c) = cfg
            && let Some(ref style) = c.style
        {
            let norm = style.trim().to_ascii_lowercase();
            if !matches!(
                norm.as_str(),
                "" | "auto"
                    | "cinnamon"
                    | "mint"
                    | "metacity"
                    | "adwaita"
                    | "gnome"
                    | "breeze"
                    | "kde"
            ) {
                log::warn!(
                    "Unknown window.decorations.style '{style}'; falling back to auto detection"
                );
            }
        }
        cfg
    }

    pub fn opacity(&self) -> f32 {
        let raw = self.window.opacity.or(self.opacity_legacy).unwrap_or(1.0);
        if raw.is_nan() {
            1.0
        } else {
            raw.clamp(0.0, 1.0)
        }
    }

    pub fn background_image(&self) -> Option<std::path::PathBuf> {
        resolve_background_path(self.window.background_image.as_deref()?)
    }

    pub fn background_image_mode(&self) -> BackgroundImageMode {
        find_choice(&BACKGROUND_IMAGE_MODES, self.window.background_image_mode.as_deref())
            .unwrap_or(BackgroundImageMode::StretchAndFill)
    }

    /// Horizontal and vertical alignment.
    pub fn background_image_align(&self) -> (BackgroundAlign, BackgroundAlign) {
        let window = &self.window;
        let horiz = window.background_image_align_horiz.as_deref();
        let vert = window.background_image_align_vert.as_deref();
        (
            find_choice(&BACKGROUND_ALIGN_HORIZ, horiz).unwrap_or(BackgroundAlign::Center),
            find_choice(&BACKGROUND_ALIGN_VERT, vert).unwrap_or(BackgroundAlign::Center),
        )
    }

    pub fn background_darkness(&self) -> f32 {
        let raw = self.window.background_darkness.unwrap_or(DEFAULT_BACKGROUND_DARKNESS);
        if raw.is_nan() {
            DEFAULT_BACKGROUND_DARKNESS
        } else {
            raw.clamp(0.0, 1.0)
        }
    }

    pub fn window_dim(&self) -> f32 {
        let raw = self
            .window
            .window_dim
            .or(self.window_dim_legacy)
            .unwrap_or(0.15);
        if raw.is_nan() {
            0.15
        } else {
            raw.clamp(0.0, 1.0)
        }
    }

    pub fn font_family(&self) -> &str {
        if let Some(ref ff) = self.font_family_legacy {
            ff.as_str()
        } else {
            &self.font.font_family
        }
    }

    pub fn font_size(&self) -> f32 {
        let raw = self.font_size_legacy.unwrap_or(self.font.font_size);
        if !raw.is_finite() || raw <= 0.0 {
            14.0
        } else {
            raw.clamp(1.0, 512.0)
        }
    }

    pub fn font_scale_multiplier(&self) -> Option<f32> {
        self.font
            .font_scale_multiplier
            .or(self.font_scale_multiplier_legacy)
            .map(|v| {
                if !v.is_finite() || v <= 0.0 {
                    1.5
                } else {
                    v.clamp(0.1, 10.0)
                }
            })
    }

    pub fn bold_is_bright(&self) -> Option<bool> {
        self.font.bold_is_bright.or(self.bold_is_bright_legacy)
    }

    pub fn line_height(&self) -> Option<f32> {
        self.font.line_height.or(self.line_height_legacy)
    }

    pub fn nerd_font_scale(&self) -> Option<f32> {
        self.font.nerd_font_scale.or(self.nerd_font_scale_legacy)
    }

    pub fn scrollback_limit(&self) -> Option<usize> {
        self.window
            .scrollback_limit
            .or(self.scrollback_limit_legacy)
            .map(|v| v.min(10_000_000))
    }

    pub fn infinite_scrollback(&self) -> Option<bool> {
        self.window
            .infinite_scrollback
            .or(self.infinite_scrollback_legacy)
    }

    pub fn scroll_multiplier(&self) -> Option<f64> {
        self.window
            .scroll_multiplier
            .or(self.scroll_multiplier_legacy)
            .map(|v| {
                if !v.is_finite() || v <= 0.0 {
                    1.0
                } else {
                    v.clamp(0.01, 100.0)
                }
            })
    }

    pub fn smooth_scroll(&self) -> bool {
        self.window.smooth_scroll.unwrap_or(true)
    }

    pub fn fps_limit(&self) -> Option<u32> {
        self.window
            .fps_limit
            .or(self.fps_limit_legacy)
            .map(|v| v.clamp(1, 1000))
    }

    pub fn repeat_delay(&self) -> Option<u64> {
        self.window.repeat_delay.map(|v| v.clamp(1, 60_000))
    }

    pub fn repeat_rate(&self) -> Option<u32> {
        self.window.repeat_rate.map(|v| v.clamp(1, 1000))
    }

    pub fn audible_bell(&self) -> bool {
        self.window.audible_bell.unwrap_or(true)
    }

    pub fn visible_bell(&self) -> bool {
        self.window.visible_bell.unwrap_or(true)
    }

    pub fn bell_notification(&self) -> bool {
        self.window.bell_notification.unwrap_or(true)
    }

    pub fn urgent_bell(&self) -> bool {
        self.window.urgent_bell.unwrap_or(true)
    }

    pub fn bell_notify_only_when_unfocused(&self) -> bool {
        self.window.bell_notify_only_when_unfocused.unwrap_or(false)
    }

    pub fn bell_sound(&self) -> Option<&str> {
        self.window
            .bell_sound
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn working_directory(&self) -> Option<String> {
        self.working_directory
            .clone()
            .or_else(|| self.window.working_directory.clone())
            .filter(|p| !p.trim().is_empty())
    }

    pub fn padding_x(&self) -> Option<f32> {
        self.window
            .padding_x
            .or(self.padding_x_legacy)
            .map(|v| if v.is_finite() { v.clamp(0.0, 512.0) } else { 0.0 })
    }

    pub fn padding_y(&self) -> Option<f32> {
        self.window
            .padding_y
            .or(self.padding_y_legacy)
            .map(|v| if v.is_finite() { v.clamp(0.0, 512.0) } else { 0.0 })
    }

    pub fn cursor_shape(&self) -> Option<&str> {
        self.window
            .cursor_shape
            .as_deref()
            .or(self.cursor_shape_legacy.as_deref())
    }

    pub fn cursor_blink(&self) -> Option<bool> {
        self.window.cursor_blink.or(self.cursor_blink_legacy)
    }

    pub fn cursor_color(&self) -> Option<&str> {
        self.window
            .cursor_color
            .as_deref()
            .or(self.cursor_color_legacy.as_deref())
    }

    pub fn cursor_text_color(&self) -> Option<&str> {
        self.window
            .cursor_text_color
            .as_deref()
            .or(self.cursor_text_color_legacy.as_deref())
    }

    pub fn scroll_on_output(&self) -> Option<bool> {
        self.window
            .scroll_on_output
            .or(self.scroll_on_output_legacy)
    }

    pub fn scroll_on_keystroke(&self) -> Option<bool> {
        self.window
            .scroll_on_keystroke
            .or(self.scroll_on_keystroke_legacy)
    }

    pub fn hide_mouse_on_typing(&self) -> Option<bool> {
        self.window
            .hide_mouse_on_typing
            .or(self.hide_mouse_on_typing_legacy)
    }

    pub fn confirm_on_exit(&self) -> bool {
        self.window.confirm_on_exit.unwrap_or(true)
    }

    pub fn live_config_reload(&self) -> bool {
        if std::env::var("VELOX_NO_RELOAD").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
            return false;
        }
        self.live_config_reload
            .or(self.window.live_config_reload)
            .unwrap_or(true)
    }

    pub fn show_tab_bar(&self) -> TabBarVisibility {
        self.tabs.show_tab_bar
    }

    pub fn tab_bar_height(&self) -> Option<f32> {
        self.tabs
            .tab_bar_height
            .map(|v| if v.is_finite() { v.clamp(12.0, 256.0) } else { 28.0 })
    }

    pub fn show_close_button(&self) -> bool {
        self.tabs.show_close_button
    }

    pub fn show_new_tab_button(&self) -> bool {
        self.tabs.show_new_tab_button
    }

    pub fn tab_accent_color(&self) -> Option<&str> {
        self.tabs
            .tab_accent_color
            .as_deref()
            .or(self.tab_accent_color_legacy.as_deref())
    }

    pub fn tab_font_size(&self) -> f32 {
        match self.tabs.font_size.or(self.tab_font_size_legacy) {
            Some(v) if v.is_finite() && v > 0.0 => v.clamp(1.0, 512.0),
            _ => self.font_size(),
        }
    }

    pub fn colorscheme(&self) -> Option<&str> {
        self.theme
            .as_deref()
            .or_else(|| self.colors.as_ref().and_then(|c| c.theme.as_deref()))
    }

    pub fn default_fg(&self) -> Option<&str> {
        self.colors
            .as_ref()
            .and_then(|c| c.default_fg.as_deref())
            .or(self.default_fg_legacy.as_deref())
    }

    pub fn default_bg(&self) -> Option<&str> {
        self.colors
            .as_ref()
            .and_then(|c| c.default_bg.as_deref())
            .or(self.default_bg_legacy.as_deref())
    }

    pub fn panes_enabled(&self) -> bool {
        self.panes.enabled
    }

    pub fn pane_separator_size(&self) -> f32 {
        let raw = self.panes.separator_size;
        if raw.is_nan() {
            2.0
        } else {
            raw.clamp(1.0, 20.0)
        }
    }

    pub fn pane_minimum_columns(&self) -> usize {
        self.panes.minimum_columns.max(1)
    }

    pub fn pane_minimum_rows(&self) -> usize {
        self.panes.minimum_rows.max(1)
    }

    pub fn pane_separator_color(&self) -> Option<&str> {
        self.panes.separator_color.as_deref()
    }

    pub fn pane_active_separator_color(&self) -> Option<&str> {
        self.panes.active_separator_color.as_deref()
    }

    pub fn pane_padding_x(&self) -> Option<f32> {
        self.panes.padding_x.or_else(|| self.padding_x())
    }

    pub fn pane_padding_y(&self) -> Option<f32> {
        self.panes.padding_y.or_else(|| self.padding_y())
    }

    /// Performs semantic validation on configuration fields, emitting warnings for invalid ranges,
    /// unparseable color strings, unknown cursor shapes, or non-existent shells.
    pub fn validate(&self) -> Vec<crate::config::loader::ConfigDiagnostic> {
        use crate::config::loader::{ConfigDiagnostic, DiagnosticSeverity};
        let mut diags = Vec::new();

        // 1. Font settings (inspect raw values before getter sanitization)
        let raw_fs = self.font_size_legacy.unwrap_or(self.font.font_size);
        if !raw_fs.is_finite() || raw_fs <= 0.0 || raw_fs > 512.0 {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!("Invalid font_size ({raw_fs}); defaulting to 14.0"),
                line: None,
                col: None,
            });
        }
        if let Some(fsm) = self
            .font
            .font_scale_multiplier
            .or(self.font_scale_multiplier_legacy)
        {
            if !fsm.is_finite() || fsm <= 0.0 || fsm > 10.0 {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!("Invalid font_scale_multiplier ({fsm}); defaulting to 1.5"),
                    line: None,
                    col: None,
                });
            }
        }
        if let Some(lh) = self.line_height() {
            if lh <= 0.1 || lh > 5.0 || !lh.is_finite() {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!("Invalid line_height ({lh}); defaulting to 1.0"),
                    line: None,
                    col: None,
                });
            }
        }
        if let Some(nfs) = self.nerd_font_scale() {
            if nfs <= 0.1 || nfs > 3.0 || !nfs.is_finite() {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!("Invalid nerd_font_scale ({nfs}); defaulting to 1.0"),
                    line: None,
                    col: None,
                });
            }
        }

        // 2. Window / Opacity / Dim / Scroll multiplier
        let raw_op = self.window.opacity.or(self.opacity_legacy);
        if let Some(op) = raw_op {
            if !(0.0..=1.0).contains(&op) || op.is_nan() {
                let sanitized = if op.is_nan() { 1.0 } else { op.clamp(0.0, 1.0) };
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "Opacity {op} is out of range 0.0..=1.0; clamped to {sanitized}"
                    ),
                    line: None,
                    col: None,
                });
            }
        }
        if let Some(op) = self.window.background_darkness
            && !(0.0..=1.0).contains(&op)
        {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "background_darkness {op} is out of range 0.0..=1.0; using {}",
                    self.background_darkness()
                ),
                line: None,
                col: None,
            });
        }
        let window = &self.window;
        for (key, value, choices) in [
            (
                "background_image_mode",
                &window.background_image_mode,
                &BACKGROUND_IMAGE_MODES.map(|(name, _)| name)[..],
            ),
            (
                "background_image_align_horiz",
                &window.background_image_align_horiz,
                &BACKGROUND_ALIGN_HORIZ.map(|(name, _)| name)[..],
            ),
            (
                "background_image_align_vert",
                &window.background_image_align_vert,
                &BACKGROUND_ALIGN_VERT.map(|(name, _)| name)[..],
            ),
        ] {
            if let Some(value) = value
                && !choices.iter().any(|choice| choice.eq_ignore_ascii_case(value.trim()))
            {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!("Unknown {key} '{value}'; use {}", choices.join(", ")),
                    line: None,
                    col: None,
                });
            }
        }
        if let Some(path) = self.background_image()
            && let Some(problem) = background_image_problem(&path)
        {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!("background_image: {problem}: {}", path.display()),
                line: None,
                col: None,
            });
        }
        let raw_dim = self.window.window_dim.or(self.window_dim_legacy);
        if let Some(wd) = raw_dim {
            if !(0.0..=1.0).contains(&wd) || wd.is_nan() {
                let sanitized = if wd.is_nan() { 0.15 } else { wd.clamp(0.0, 1.0) };
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "Window dim {wd} is out of range 0.0..=1.0; clamped to {sanitized}"
                    ),
                    line: None,
                    col: None,
                });
            }
        }
        if let Some(sm) = self
            .window
            .scroll_multiplier
            .or(self.scroll_multiplier_legacy)
        {
            if !sm.is_finite() || sm <= 0.0 || sm > 100.0 {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!("Invalid scroll_multiplier ({sm}); defaulting to 1.0"),
                    line: None,
                    col: None,
                });
            }
        }
        if self.panes.separator_size.is_nan() || !(1.0..=20.0).contains(&self.panes.separator_size) {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "Invalid panes.separator_size ({}); clamping to 1.0..=20.0",
                    self.panes.separator_size
                ),
                line: None,
                col: None,
            });
        }

        // 3. Cursor
        if let Some(shape) = self.cursor_shape() {
            let lower = shape.to_ascii_lowercase();
            match lower.as_str() {
                "block" | "beam" | "underline" | "hollow" | "hollow_block" | "hollowblock"
                | "bar" => {}
                _ => {
                    diags.push(ConfigDiagnostic {
                        severity: DiagnosticSeverity::Warning,
                        message: format!("Unknown cursor_shape '{shape}'; defaulting to 'block'"),
                        line: None,
                        col: None,
                    });
                }
            }
        }
        if let Some(cc) = self.cursor_color() {
            let lower = cc.trim().to_ascii_lowercase();
            let is_valid = matches!(lower.as_str(), "default" | "inverted" | "invert")
                || parse_hex_color(cc).is_some();
            if !is_valid {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "Invalid color '{cc}' for cursor_color (expected 'default', 'inverted', or #RGB/#RRGGBB)"
                    ),
                    line: None,
                    col: None,
                });
            }
        }
        if let Some(ctc) = self.cursor_text_color() {
            let lower = ctc.trim().to_ascii_lowercase();
            let is_valid = matches!(lower.as_str(), "default" | "inverted" | "invert")
                || parse_hex_color(ctc).is_some();
            if !is_valid {
                diags.push(ConfigDiagnostic {
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "Invalid color '{ctc}' for cursor_text_color (expected 'default', 'inverted', or #RGB/#RRGGBB)"
                    ),
                    line: None,
                    col: None,
                });
            }
        }

        // 4. Tab accent color
        if let Some(tac) = self.tab_accent_color()
            && normalize_color_spec(tac, false).is_err()
        {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "Invalid color '{tac}' for tab_accent_color (expected 'default', theme/ANSI color name like 'blue'/'purple', or #RGB/#RRGGBB)"
                ),
                line: None,
                col: None,
            });
        }

        // 4b. Pane separator colors
        if let Some(sep) = self.pane_separator_color()
            && normalize_color_spec(sep, true).is_err()
        {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "Invalid color '{sep}' for panes.separator_color (expected 'default', theme/ANSI color name like 'blue'/'purple'/'tab_accent', or #RGB/#RRGGBB)"
                ),
                line: None,
                col: None,
            });
        }
        if let Some(asep) = self.pane_active_separator_color()
            && normalize_color_spec(asep, true).is_err()
        {
            diags.push(ConfigDiagnostic {
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "Invalid color '{asep}' for panes.active_separator_color (expected 'default', theme/ANSI color name like 'blue'/'purple'/'tab_accent', or #RGB/#RRGGBB)"
                ),
                line: None,
                col: None,
            });
        }

        // 5. Color palette validation
        if let Some(ref colors) = self.colors {
            let mut check_color = |name: &str, opt: &Option<String>| {
                if let Some(val) = opt {
                    if parse_hex_color(val).is_none() {
                        diags.push(ConfigDiagnostic {
                            severity: DiagnosticSeverity::Warning,
                            message: format!(
                                "Invalid hex color '{val}' for colors.{name} (expected #RGB or #RRGGBB)"
                            ),
                            line: None,
                            col: None,
                        });
                    }
                }
            };
            check_color("default_fg", &colors.default_fg);
            check_color("default_bg", &colors.default_bg);
            check_color("black", &colors.black);
            check_color("red", &colors.red);
            check_color("green", &colors.green);
            check_color("yellow", &colors.yellow);
            check_color("blue", &colors.blue);
            check_color("magenta", &colors.magenta);
            check_color("cyan", &colors.cyan);
            check_color("white", &colors.white);
            check_color("bright_black", &colors.bright_black);
            check_color("bright_red", &colors.bright_red);
            check_color("bright_green", &colors.bright_green);
            check_color("bright_yellow", &colors.bright_yellow);
            check_color("bright_blue", &colors.bright_blue);
            check_color("bright_magenta", &colors.bright_magenta);
            check_color("bright_cyan", &colors.bright_cyan);
            check_color("bright_white", &colors.bright_white);
        }

        // 6. Shell validation
        if let Some(ref sh) = self.shell {
            let p = std::path::Path::new(sh);
            if p.is_absolute() {
                if !p.exists() {
                    diags.push(ConfigDiagnostic {
                        severity: DiagnosticSeverity::Warning,
                        message: format!("Configured shell '{sh}' does not exist on disk"),
                        line: None,
                        col: None,
                    });
                }
            } else {
                let in_path = std::env::var_os("PATH").is_some_and(|paths| {
                    std::env::split_paths(&paths).any(|dir| dir.join(sh).exists())
                });
                if !in_path {
                    diags.push(ConfigDiagnostic {
                        severity: DiagnosticSeverity::Warning,
                        message: format!("Configured shell '{sh}' not found in PATH"),
                        line: None,
                        col: None,
                    });
                }
            }
        }

        diags
    }
}

/// Maps a theme/ANSI color name (0..15, including `purple`, `gray`/`grey`, and `ansi_0`..`ansi_15`)
/// to its 16-color palette index.
pub fn parse_ansi_color_index(spec: &str) -> Option<usize> {
    let lower = spec.trim().to_ascii_lowercase();
    match lower.as_str() {
        "black" => Some(0),
        "red" => Some(1),
        "green" => Some(2),
        "yellow" => Some(3),
        "blue" => Some(4),
        "magenta" | "purple" => Some(5),
        "cyan" => Some(6),
        "white" => Some(7),
        "bright_black" | "gray" | "grey" => Some(8),
        "bright_red" => Some(9),
        "bright_green" => Some(10),
        "bright_yellow" => Some(11),
        "bright_blue" => Some(12),
        "bright_magenta" | "bright_purple" => Some(13),
        "bright_cyan" => Some(14),
        "bright_white" => Some(15),
        _ => {
            let idx_str = lower
                .strip_prefix("ansi_")
                .or_else(|| lower.strip_prefix("ansi"))?;
            let idx = idx_str.parse::<usize>().ok()?;
            if idx < 16 { Some(idx) } else { None }
        }
    }
}

/// Error returned when a color specification string is neither a recognized theme color nor a hex color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidColorSpec;

/// Validates and normalizes a user-supplied accent/separator color string.
/// Accepts empty/`default`/`none` (`Ok(None)`), theme color references (`blue`, `purple`,
/// `bright_blue`, `default_fg`, `cursor`, `ansi_4`, and optionally `tab_accent`), or `#RGB`/`#RRGGBB`/`#RRGGBBAA` hex.
pub fn normalize_color_spec(
    input: &str,
    allow_tab_accent: bool,
) -> Result<Option<String>, InvalidColorSpec> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "default" | "none" => return Ok(None),
        "default_fg" | "fg" | "foreground" | "default_bg" | "bg" | "background" | "cursor"
        | "cursor_color" => return Ok(Some(lower)),
        "tab_accent" | "tab_bar" | "tab" | "accent" if allow_tab_accent => return Ok(Some(lower)),
        _ => {}
    }

    if parse_ansi_color_index(&lower).is_some() {
        return Ok(Some(lower));
    }

    if parse_hex_color(trimmed).is_some() {
        let formatted = if trimmed.starts_with('#') {
            trimmed.to_string()
        } else {
            format!("#{trimmed}")
        };
        return Ok(Some(formatted));
    }

    Err(InvalidColorSpec)
}

pub fn parse_hex_color(hex: &str) -> Option<Color> {
    let hex = hex.strip_prefix('#').unwrap_or(hex).trim();
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if hex.len() == 3 {
        let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
        let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
        let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
        Some(Color {
            r: r * 17,
            g: g * 17,
            b: b * 17,
        })
    } else if hex.len() == 6 {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        Some(Color { r, g, b })
    } else if hex.len() == 8 {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        let _a = u8::from_str_radix(&hex[6..8], 16).ok()?;
        Some(Color { r, g, b })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_section_parsing() {
        let toml_str = r##"
            [font]
            font_family = "ComicShannsMono Nerd Font"
            font_scale_multiplier = 1.5
            font_size = 11.0
            bold_is_bright = true

            [window]
            scrollback_limit = 2000
            infinite_scrollback = true
            scroll_multiplier = 5.0
            fps_limit = 120
            padding_x = 8.0
            padding_y = 4.0
            cursor_shape = "beam"
            cursor_blink = true
            scroll_on_output = false
            scroll_on_keystroke = true
            opacity = 0.85

            [colors]
            default_fg = "#e0def4"
            default_bg = "#191724"
            black = "#26233a"
            red = "#eb6f92"
            green = "#31748f"
            yellow = "#f6c177"
            blue = "#9ccfd8"
            magenta = "#c4a7e7"
            cyan = "#ebbcba"
            white = "#e0def4"
            bright_black = "#6e6a86"
            bright_red = "#eb6f92"
            bright_green = "#31748f"
            bright_yellow = "#f6c177"
            bright_blue = "#9ccfd8"
            bright_magenta = "#c4a7e7"
            bright_cyan = "#ebbcba"
            bright_white = "#e0def4"
        "##;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.font_family(), "ComicShannsMono Nerd Font");
        assert_eq!(config.font_size(), 11.0);
        assert_eq!(config.font_scale_multiplier(), Some(1.5));
        assert_eq!(config.bold_is_bright(), Some(true));

        assert_eq!(config.scrollback_limit(), Some(2000));
        assert_eq!(config.infinite_scrollback(), Some(true));
        assert_eq!(config.scroll_multiplier(), Some(5.0));
        assert_eq!(config.fps_limit(), Some(120));
        assert_eq!(config.padding_x(), Some(8.0));
        assert_eq!(config.padding_y(), Some(4.0));
        assert_eq!(config.cursor_shape(), Some("beam"));
        assert_eq!(config.cursor_blink(), Some(true));
        assert_eq!(config.scroll_on_output(), Some(false));
        assert_eq!(config.scroll_on_keystroke(), Some(true));
        assert_eq!(config.opacity(), 0.85);

        assert_eq!(config.default_fg(), Some("#e0def4"));
        assert_eq!(config.default_bg(), Some("#191724"));
        let colors = config.colors.unwrap();
        assert_eq!(colors.black, Some("#26233a".to_string()));
        assert_eq!(colors.red, Some("#eb6f92".to_string()));
    }

    #[test]
    fn test_config_legacy_flat_parsing() {
        let toml_str = r#"
            font_family = "monospace"
            font_size = 14.0
            shell = "/bin/sh"
            scrollback_limit = 30000
            bold_is_bright = true
            app_title = "{program} - Velox"
            scroll_on_output = true
            scroll_on_keystroke = false
            opacity = 0.75
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.scrollback_limit(), Some(30000));
        assert_eq!(config.infinite_scrollback(), None);
        assert_eq!(config.bold_is_bright(), Some(true));
        assert_eq!(config.app_title, Some("{program} - Velox".to_string()));
        assert_eq!(config.scroll_on_output(), Some(true));
        assert_eq!(config.scroll_on_keystroke(), Some(false));
        assert_eq!(config.opacity(), 0.75);
    }

    #[test]
    fn test_config_opacity_parsing_and_clamping() {
        // Default opacity is 1.0
        let empty_cfg: Config = toml::from_str("").unwrap();
        assert_eq!(empty_cfg.opacity(), 1.0);

        // Primary opacity in [window]
        let toml_opacity = r#"
            [window]
            opacity = 0.6
        "#;
        let cfg1: Config = toml::from_str(toml_opacity).unwrap();
        assert_eq!(cfg1.opacity(), 0.6);

        // Clamping: negative clamped to 0.0, > 1.0 clamped to 1.0
        let toml_underflow = r#"
            [window]
            opacity = -0.5
        "#;
        let cfg_underflow: Config = toml::from_str(toml_underflow).unwrap();
        assert_eq!(cfg_underflow.opacity(), 0.0);

        let toml_overflow = r#"
            [window]
            opacity = 1.5
        "#;
        let cfg_overflow: Config = toml::from_str(toml_overflow).unwrap();
        assert_eq!(cfg_overflow.opacity(), 1.0);
    }

    #[test]
    fn test_background_image_paths() {
        let resolve = |raw: &str| {
            resolve_path(raw, Some("/home/me".into()), Some("/etc/velox".into()))
                .map(|p| p.to_str().unwrap().to_string())
        };
        assert_eq!(resolve("  "), None);
        assert_eq!(resolve(" /a/b c.png ").as_deref(), Some("/a/b c.png"));
        assert_eq!(resolve("~/b.png").as_deref(), Some("/home/me/b.png"));
        assert_eq!(resolve("~other/b.png").as_deref(), Some("/etc/velox/~other/b.png"));
        assert_eq!(resolve("img/b.png").as_deref(), Some("/etc/velox/img/b.png"));
        assert_eq!(resolve_path("b.png", None, None), Some("b.png".into()));
    }

    #[test]
    fn test_background_image_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("b.png");
        let messages = |darkness: f32| {
            let cfg: Config = toml::from_str(&format!(
                "[window]\nbackground_image = '{}'\nbackground_darkness = {darkness}",
                file.display()
            ))
            .unwrap();
            cfg.validate().into_iter().map(|d| d.message).collect::<Vec<_>>()
        };
        assert!(messages(1.0)[0].contains("file not found"));
        std::fs::write(&file, b"\xFF\xD8\xFF\xE0 a JPEG").unwrap();
        assert!(messages(1.0)[0].contains("not a PNG image"));
        std::fs::write(&file, b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(messages(0.4).is_empty());
        assert_eq!(messages(1.5).len(), 1);

        let none: Config = toml::from_str("[window]\nbackground_image = ''").unwrap();
        assert_eq!(none.background_image(), None);
        assert_eq!(none.background_darkness(), 0.5);
        assert!(none.validate().is_empty());
    }

    #[test]
    fn test_background_image_placement() {
        let parse = |text: &str| toml::from_str::<Config>(&format!("[window]\n{text}")).unwrap();
        let cfg = parse("");
        assert_eq!(cfg.background_image_mode(), BackgroundImageMode::StretchAndFill);
        assert_eq!(
            cfg.background_image_align(),
            (BackgroundAlign::Center, BackgroundAlign::Center)
        );
        let cfg = parse(
            "background_image_mode = 'Tiling'\nbackground_image_align_horiz = 'right'\n\
             background_image_align_vert = 'top'",
        );
        assert!(cfg.validate().is_empty());
        assert_eq!(cfg.background_image_mode(), BackgroundImageMode::Tiling);
        assert_eq!(cfg.background_image_align(), (BackgroundAlign::End, BackgroundAlign::Start));
        let cfg = parse("background_image_mode = 'zoom'\nbackground_image_align_vert = 'left'");
        assert_eq!(cfg.validate().len(), 2);
        assert_eq!(cfg.background_image_mode(), BackgroundImageMode::StretchAndFill);
    }

    #[test]
    fn test_config_cursor_color_parsing() {
        // [window] section
        let toml1 = r##"
            [window]
            cursor_color = "#ff0000"
            cursor_text_color = "#00ff00"
        "##;
        let cfg1: Config = toml::from_str(toml1).unwrap();
        assert_eq!(cfg1.cursor_color(), Some("#ff0000"));
        assert_eq!(cfg1.cursor_text_color(), Some("#00ff00"));

        // [window] section with "inverted" / "default"
        let toml3 = r##"
            [window]
            cursor_color = "inverted"
            cursor_text_color = "default"
        "##;
        let cfg3: Config = toml::from_str(toml3).unwrap();
        assert_eq!(cfg3.cursor_color(), Some("inverted"));
        assert_eq!(cfg3.cursor_text_color(), Some("default"));

        // Legacy flat config
        let toml4 = r##"
            cursor_color = "#123456"
            cursor_text_color = "#654321"
        "##;
        let cfg4: Config = toml::from_str(toml4).unwrap();
        assert_eq!(cfg4.cursor_color(), Some("#123456"));
        assert_eq!(cfg4.cursor_text_color(), Some("#654321"));
    }

    #[test]
    fn test_config_tab_accent_color_parsing() {
        // [tabs] section with tab_accent_color
        let toml1 = r##"
            [tabs]
            tab_accent_color = "#3b8eea"
        "##;
        let cfg1: Config = toml::from_str(toml1).unwrap();
        assert_eq!(cfg1.tab_accent_color(), Some("#3b8eea"));

        // Generated default config from defaults.rs
        let default_cfg = crate::config::defaults::default_config();
        assert_eq!(default_cfg.tab_accent_color(), Some("blue"));
        let serialized = toml::to_string_pretty(&default_cfg).unwrap();
        assert!(serialized.contains("tab_accent_color = \"blue\""));
    }

    #[test]
    fn test_parse_hex_color() {
        assert_eq!(
            parse_hex_color("#fff"),
            Some(Color {
                r: 255,
                g: 255,
                b: 255
            })
        );
        assert_eq!(parse_hex_color("000"), Some(Color { r: 0, g: 0, b: 0 }));
        assert_eq!(
            parse_hex_color("#ff0000"),
            Some(Color { r: 255, g: 0, b: 0 })
        );
        assert_eq!(
            parse_hex_color("#00ff00ff"),
            Some(Color { r: 0, g: 255, b: 0 })
        );
        assert_eq!(parse_hex_color("invalid"), None);
    }

    #[test]
    fn test_config_tab_font_size_parsing() {
        // [tabs] with float font_size
        let toml1 = r##"
            [font]
            font_size = 14.0
            [tabs]
            font_size = 11.0
        "##;
        let cfg1: Config = toml::from_str(toml1).unwrap();
        assert_eq!(cfg1.tab_font_size(), 11.0);

        // [tabs] with integer font_size
        let toml2 = r##"
            [font]
            font_size = 14.0
            [tabs]
            font_size = 11
        "##;
        let cfg2: Config = toml::from_str(toml2).unwrap();
        assert_eq!(cfg2.tab_font_size(), 11.0);

        // [tabs] with "default" string
        let toml3 = r##"
            [font]
            font_size = 14.0
            [tabs]
            font_size = "default"
        "##;
        let cfg3: Config = toml::from_str(toml3).unwrap();
        assert_eq!(cfg3.tab_font_size(), 14.0);

        // [tabs] with string number "11"
        let toml4 = r##"
            [font]
            font_size = 14.0
            [tabs]
            font_size = "11"
        "##;
        let cfg4: Config = toml::from_str(toml4).unwrap();
        assert_eq!(cfg4.tab_font_size(), 11.0);

        // [tabs] omitted - defaults to [font] font_size
        let toml5 = r##"
            [font]
            font_size = 13.5
        "##;
        let cfg5: Config = toml::from_str(toml5).unwrap();
        assert_eq!(cfg5.tab_font_size(), 13.5);
    }

    #[test]
    fn test_config_window_dim_parsing() {
        // Default when omitted
        let toml_default = r##"
            [window]
            opacity = 0.9
        "##;
        let cfg_default: Config = toml::from_str(toml_default).unwrap();
        assert!((cfg_default.window_dim() - 0.15).abs() < f32::EPSILON);

        // Under [window] table
        let toml_window = r##"
            [window]
            window_dim = 0.35
        "##;
        let cfg_window: Config = toml::from_str(toml_window).unwrap();
        assert!((cfg_window.window_dim() - 0.35).abs() < f32::EPSILON);

        // Clamping behavior
        let toml_overflow = r##"
            [window]
            window_dim = 1.5
        "##;
        let cfg_overflow: Config = toml::from_str(toml_overflow).unwrap();
        assert_eq!(cfg_overflow.window_dim(), 1.0);

        let toml_underflow = r##"
            [window]
            window_dim = -0.5
        "##;
        let cfg_underflow: Config = toml::from_str(toml_underflow).unwrap();
        assert_eq!(cfg_underflow.window_dim(), 0.0);
    }

    #[test]
    fn test_config_mouse_hide() {
        let empty_cfg: Config = toml::from_str("").unwrap();
        assert_eq!(empty_cfg.hide_mouse_on_typing(), None);

        let toml_custom = r#"
            [window]
            hide_mouse_on_typing = true
        "#;
        let cfg_custom: Config = toml::from_str(toml_custom).unwrap();
        assert_eq!(cfg_custom.hide_mouse_on_typing(), Some(true));
    }

    #[test]
    fn test_config_window_settings_and_backward_compatibility() {
        // Confirms standard window configs and that old unrecognized keys are safely ignored
        let toml_str = r#"
            [window]
            scrollback_limit = 5000
            infinite_scrollback = true
            scroll_multiplier = 3.0
            fps_limit = 60
            padding_x = 10.0
            padding_y = 5.0
            cursor_shape = "block"
            cursor_blink = false
            unrecognized_legacy_key = true
        "#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.scrollback_limit(), Some(5000));
        assert_eq!(cfg.infinite_scrollback(), Some(true));
        assert_eq!(cfg.scroll_multiplier(), Some(3.0));
        assert_eq!(cfg.fps_limit(), Some(60));
        assert_eq!(cfg.padding_x(), Some(10.0));
        assert_eq!(cfg.padding_y(), Some(5.0));
        assert_eq!(cfg.cursor_shape(), Some("block"));
        assert_eq!(cfg.cursor_blink(), Some(false));
    }

    #[test]
    fn test_default_config_omits_fps_limit() {
        let default_cfg = crate::config::defaults::default_config();
        assert_eq!(default_cfg.fps_limit(), None);
        let serialized = toml::to_string_pretty(&default_cfg).unwrap();
        assert!(!serialized.contains("fps_limit"));
    }

    #[test]
    fn test_config_line_height_parsing_and_diagnostics() {
        let toml_valid = r#"
            [font]
            line_height = 0.9
        "#;
        let cfg: Config = toml::from_str(toml_valid).unwrap();
        assert_eq!(cfg.line_height(), Some(0.9));
        assert!(cfg.validate().is_empty());

        let toml_legacy = r#"
            line_height = 1.15
        "#;
        let cfg_legacy: Config = toml::from_str(toml_legacy).unwrap();
        assert_eq!(cfg_legacy.line_height(), Some(1.15));

        let toml_invalid = r#"
            [font]
            line_height = -0.5
        "#;
        let cfg_invalid: Config = toml::from_str(toml_invalid).unwrap();
        let diags = cfg_invalid.validate();
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("Invalid line_height"));
    }

    #[test]
    fn test_config_nerd_font_scale_parsing_and_diagnostics() {
        let toml_valid = r#"
            [font]
            nerd_font_scale = 1.25
        "#;
        let cfg: Config = toml::from_str(toml_valid).unwrap();
        assert_eq!(cfg.nerd_font_scale(), Some(1.25));
        assert!(cfg.validate().is_empty());

        let toml_legacy = r#"
            nerd_font_scale = 0.85
        "#;
        let cfg_legacy: Config = toml::from_str(toml_legacy).unwrap();
        assert_eq!(cfg_legacy.nerd_font_scale(), Some(0.85));

        let toml_invalid = r#"
            [font]
            nerd_font_scale = 5.0
        "#;
        let cfg_invalid: Config = toml::from_str(toml_invalid).unwrap();
        let diags = cfg_invalid.validate();
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("Invalid nerd_font_scale"));
    }

    #[test]
    fn test_normalize_color_spec_and_validation() {
        // Theme color names for tab accent & split separators
        assert_eq!(normalize_color_spec("blue", false), Ok(Some("blue".to_string())));
        assert_eq!(normalize_color_spec("Purple", false), Ok(Some("purple".to_string())));
        assert_eq!(normalize_color_spec("bright_purple", false), Ok(Some("bright_purple".to_string())));
        assert_eq!(normalize_color_spec("gray", false), Ok(Some("gray".to_string())));
        assert_eq!(normalize_color_spec("default_fg", false), Ok(Some("default_fg".to_string())));
        assert_eq!(normalize_color_spec("cursor", false), Ok(Some("cursor".to_string())));
        assert_eq!(normalize_color_spec("ansi_12", false), Ok(Some("ansi_12".to_string())));

        // tab_accent keyword allowed for split separators, disallowed for tab_accent_color itself
        assert_eq!(normalize_color_spec("tab_accent", true), Ok(Some("tab_accent".to_string())));
        assert_eq!(normalize_color_spec("tab_accent", false), Err(InvalidColorSpec));

        // Default/blank resets to None
        assert_eq!(normalize_color_spec("", false), Ok(None));
        assert_eq!(normalize_color_spec("default", false), Ok(None));
        assert_eq!(normalize_color_spec("none", true), Ok(None));

        // Hex formatting
        assert_eq!(normalize_color_spec("1e1e2e", false), Ok(Some("#1e1e2e".to_string())));
        assert_eq!(normalize_color_spec("#3b8eea", true), Ok(Some("#3b8eea".to_string())));

        // Invalid values rejected
        assert_eq!(normalize_color_spec("not_a_color", false), Err(InvalidColorSpec));
        assert_eq!(normalize_color_spec("ansi_99", true), Err(InvalidColorSpec));

        // Config validation accepts theme names for tabs and splits without warnings
        let toml_valid = r##"
            [tabs]
            tab_accent_color = "purple"
            [panes]
            separator_color = "gray"
            active_separator_color = "bright_blue"
        "##;
        let cfg: Config = toml::from_str(toml_valid).unwrap();
        assert!(cfg.validate().is_empty());

        let toml_invalid = r##"
            [tabs]
            tab_accent_color = "not_a_color"
            [panes]
            separator_color = "nope"
            active_separator_color = "invalid_sep"
        "##;
        let cfg_bad: Config = toml::from_str(toml_invalid).unwrap();
        assert_eq!(cfg_bad.validate().len(), 3);
    }

    #[test]
    fn test_parse_hex_color_rejects_multibyte_utf8_and_sign_without_panic() {
        // Multi-byte UTF-8 payloads matching byte lengths 3, 6, 8 must return None, never panic
        assert_eq!(parse_hex_color("#éa"), None); // 3 bytes
        assert_eq!(parse_hex_color("#aé"), None); // 3 bytes
        assert_eq!(parse_hex_color("#aéaaa"), None); // 6 bytes
        assert_eq!(parse_hex_color("#aéaéab"), None); // 8 bytes
        assert_eq!(parse_hex_color("+12"), None);
        assert_eq!(parse_hex_color("-12345"), None);
        assert_eq!(
            parse_hex_color("#1e2f3a"),
            Some(Color {
                r: 0x1e,
                g: 0x2f,
                b: 0x3a
            })
        );
    }

    #[test]
    fn test_nan_and_extreme_values_sanitized_by_getters() {
        let toml_nan = r#"
            [font]
            font_size = nan
            font_scale_multiplier = inf

            [window]
            opacity = nan
            window_dim = nan
            scroll_multiplier = inf
            repeat_delay = 999999999
            repeat_rate = 999999999

            [panes]
            separator_size = nan
        "#;
        let cfg: Config = toml::from_str(toml_nan).unwrap();
        assert_eq!(cfg.opacity(), 1.0);
        assert_eq!(cfg.window_dim(), 0.15);
        assert_eq!(cfg.pane_separator_size(), 2.0);
        assert_eq!(cfg.font_size(), 14.0);
        assert_eq!(cfg.font_scale_multiplier(), Some(1.5));
        assert_eq!(cfg.scroll_multiplier(), Some(1.0));
        assert_eq!(cfg.repeat_delay(), Some(60_000));
        assert_eq!(cfg.repeat_rate(), Some(1000));
        assert!(!cfg.validate().is_empty());
    }

    #[test]
    fn test_bell_and_notification_config_defaults_and_overrides() {
        let default_cfg: Config = toml::from_str("").unwrap();
        assert!(default_cfg.audible_bell());
        assert!(default_cfg.visible_bell());
        assert!(default_cfg.bell_notification());
        assert!(default_cfg.urgent_bell());
        assert!(!default_cfg.bell_notify_only_when_unfocused());
        assert_eq!(default_cfg.bell_sound(), None);

        let custom_toml = r#"
            [window]
            audible_bell = false
            visible_bell = false
            bell_notification = true
            urgent_bell = false
            bell_notify_only_when_unfocused = true
            bell_sound = "  /tmp/custom-bell.oga  "
        "#;
        let custom_cfg: Config = toml::from_str(custom_toml).unwrap();
        assert!(!custom_cfg.audible_bell());
        assert!(!custom_cfg.visible_bell());
        assert!(custom_cfg.bell_notification());
        assert!(!custom_cfg.urgent_bell());
        assert!(custom_cfg.bell_notify_only_when_unfocused());
        assert_eq!(custom_cfg.bell_sound(), Some("/tmp/custom-bell.oga"));
    }
}
