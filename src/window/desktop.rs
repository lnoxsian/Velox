use crate::window::csd::CsdButtonLayout;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

static STARTUP_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static CURSOR_WARMUP_SPAWNED: AtomicBool = AtomicBool::new(false);

/// Captures `DESKTOP_STARTUP_ID`, clears activation env vars, and seeds `XCURSOR_*` once
/// during single-threaded process startup so runtime window creation never mutates env.
///
/// Uses only non-blocking local sources and `DesktopCache`. If desktop cursor settings are
/// missing from flat files and not yet cached, a single background thread warms `DesktopCache`
/// via `gsettings` without blocking the startup critical path.
pub fn init_startup_env() {
    let mut env_mutated = false;
    let _ = STARTUP_ID.get_or_init(|| {
        let val = std::env::var("DESKTOP_STARTUP_ID")
            .ok()
            .filter(|s| !s.is_empty());
        unsafe {
            if val.is_some() {
                std::env::remove_var("DESKTOP_STARTUP_ID");
                env_mutated = true;
            }
            if std::env::var("XDG_ACTIVATION_TOKEN").is_ok() {
                std::env::remove_var("XDG_ACTIVATION_TOKEN");
                env_mutated = true;
            }
        }
        Mutex::new(val)
    });

    let missing_theme = std::env::var("XCURSOR_THEME").is_err();
    let missing_size = std::env::var("XCURSOR_SIZE").is_err();
    if missing_theme || missing_size {
        let fast = detect_cursor_theme_and_size_fast();
        let theme = fast.theme.unwrap_or_else(|| "default".to_string());
        let size = fast.size.unwrap_or(24);
        unsafe {
            if missing_theme {
                std::env::set_var("XCURSOR_THEME", &theme);
                env_mutated = true;
            }
            if missing_size {
                std::env::set_var("XCURSOR_SIZE", size.to_string());
                env_mutated = true;
            }
        }
        let warm_theme = missing_theme && fast.needs_gsettings_theme;
        let warm_size = missing_size && fast.needs_gsettings_size;
        if warm_theme || warm_size {
            spawn_cursor_cache_warmup(fast.desktop_lower, warm_theme, warm_size);
        }
    }

    if env_mutated {
        crate::pty::invalidate_terminal_env_cache();
    }
}

/// Returns and clears the captured `DESKTOP_STARTUP_ID` at most once (thread-safe).
pub fn take_startup_id() -> Option<String> {
    STARTUP_ID
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|mut g| g.take())
}

const GSETTINGS_TIMEOUT: Duration = Duration::from_millis(500);

fn run_gsettings_with_timeout(args: &[&str]) -> Option<String> {
    run_command_stdout_with_timeout("gsettings", args, GSETTINGS_TIMEOUT)
}

fn run_command_stdout_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    use std::io::Read;
                    let _ = stdout.read_to_string(&mut out);
                }
                return Some(out);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub const DESKTOP_CACHE_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct CachedDesktopSettings {
    pub cache_version: u32,
    pub desktop_env: String,
    pub dconf_mtime_secs: u64,
    pub dconf_mtime_nanos: u32,
    pub button_layout: Option<String>,
    pub is_dark: Option<bool>,
    pub gtk_theme_name: Option<String>,
    pub cursor_theme: Option<String>,
    pub cursor_size: Option<u32>,
}

static IN_MEMORY_DESKTOP_CACHE: Mutex<Option<CachedDesktopSettings>> = Mutex::new(None);

fn current_desktop_env() -> String {
    std::env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| std::env::var("DESKTOP_SESSION"))
        .unwrap_or_default()
}

fn current_dconf_mtime() -> (u64, u32) {
    let dconf_path = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .map(|base| base.join("dconf/user"));

    if let Some(path) = dconf_path
        && let Ok(meta) = fs::metadata(path)
        && let Ok(mod_time) = meta.modified()
        && let Ok(dur) = mod_time.duration_since(UNIX_EPOCH)
    {
        return (dur.as_secs(), dur.subsec_nanos());
    }
    (0, 0)
}

pub struct DesktopCache;

impl DesktopCache {
    pub fn cache_path() -> PathBuf {
        let base = std::env::var("XDG_CACHE_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(|h| PathBuf::from(h).join(".cache"))
            })
            .or_else(|| {
                std::env::var("XDG_RUNTIME_DIR")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| {
                let uid = unsafe { libc::getuid() };
                PathBuf::from(format!("/tmp/velox-{uid}"))
            });
        base.join("velox/desktop_cache.bin")
    }

    pub fn load_valid_from_path(
        path: &Path,
        desktop_env: &str,
        dconf_mtime: (u64, u32),
    ) -> Option<CachedDesktopSettings> {
        use bincode::Options;
        const MAX_DESKTOP_CACHE_BYTES: u64 = 4 * 1024 * 1024;
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_DESKTOP_CACHE_BYTES {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        let cached: CachedDesktopSettings = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(MAX_DESKTOP_CACHE_BYTES)
            .deserialize(&bytes)
            .ok()?;
        if cached.cache_version != DESKTOP_CACHE_VERSION {
            return None;
        }
        if cached.desktop_env != desktop_env
            || cached.dconf_mtime_secs != dconf_mtime.0
            || cached.dconf_mtime_nanos != dconf_mtime.1
        {
            return None;
        }
        Some(cached)
    }

    pub fn store_to_path(path: &Path, settings: &CachedDesktopSettings) {
        if let Ok(encoded) = bincode::serialize(settings) {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
            if fs::write(&tmp_path, encoded).is_ok() {
                let _ = fs::rename(&tmp_path, path);
            }
        }
    }

    fn get_or_load() -> CachedDesktopSettings {
        let desktop_env = current_desktop_env();
        let dconf_mtime = current_dconf_mtime();

        if let Ok(mut guard) = IN_MEMORY_DESKTOP_CACHE.lock() {
            if let Some(ref c) = *guard
                && c.desktop_env == desktop_env
                && c.dconf_mtime_secs == dconf_mtime.0
                && c.dconf_mtime_nanos == dconf_mtime.1
            {
                return c.clone();
            }
            if let Some(loaded) =
                Self::load_valid_from_path(&Self::cache_path(), &desktop_env, dconf_mtime)
            {
                *guard = Some(loaded.clone());
                return loaded;
            }
            let fresh = CachedDesktopSettings {
                cache_version: DESKTOP_CACHE_VERSION,
                desktop_env,
                dconf_mtime_secs: dconf_mtime.0,
                dconf_mtime_nanos: dconf_mtime.1,
                ..Default::default()
            };
            *guard = Some(fresh.clone());
            return fresh;
        }

        CachedDesktopSettings {
            cache_version: DESKTOP_CACHE_VERSION,
            desktop_env,
            dconf_mtime_secs: dconf_mtime.0,
            dconf_mtime_nanos: dconf_mtime.1,
            ..Default::default()
        }
    }

    fn update<F: FnOnce(&mut CachedDesktopSettings)>(f: F) {
        let desktop_env = current_desktop_env();
        let dconf_mtime = current_dconf_mtime();
        if let Ok(mut guard) = IN_MEMORY_DESKTOP_CACHE.lock() {
            let entry = guard.get_or_insert_with(|| {
                Self::load_valid_from_path(&Self::cache_path(), &desktop_env, dconf_mtime)
                    .unwrap_or_else(|| CachedDesktopSettings {
                        cache_version: DESKTOP_CACHE_VERSION,
                        desktop_env: desktop_env.clone(),
                        dconf_mtime_secs: dconf_mtime.0,
                        dconf_mtime_nanos: dconf_mtime.1,
                        ..Default::default()
                    })
            });
            if entry.desktop_env != desktop_env
                || entry.dconf_mtime_secs != dconf_mtime.0
                || entry.dconf_mtime_nanos != dconf_mtime.1
            {
                *entry = CachedDesktopSettings {
                    cache_version: DESKTOP_CACHE_VERSION,
                    desktop_env,
                    dconf_mtime_secs: dconf_mtime.0,
                    dconf_mtime_nanos: dconf_mtime.1,
                    ..Default::default()
                };
            }
            f(entry);
            Self::store_to_path(&Self::cache_path(), entry);
        }
    }

    #[cfg(test)]
    pub fn reset_memory_cache() {
        if let Ok(mut guard) = IN_MEMORY_DESKTOP_CACHE.lock() {
            *guard = None;
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct GtkSettings {
    pub theme_name: Option<String>,
    pub prefer_dark: Option<bool>,
    pub cursor_theme: Option<String>,
    pub cursor_size: Option<u32>,
    pub decoration_layout: Option<String>,
}

/// Reads and merges user and system GTK `settings.ini` files in order of priority:
/// 1. `~/.config/gtk-4.0/settings.ini`
/// 2. `~/.config/gtk-3.0/settings.ini`
/// 3. `/etc/gtk-3.0/settings.ini`
pub fn read_gtk_settings() -> GtkSettings {
    let mut merged = GtkSettings::default();

    let mut candidate_paths = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home);
        candidate_paths.push(p.join(".config/gtk-4.0/settings.ini"));
        candidate_paths.push(p.join(".config/gtk-3.0/settings.ini"));
    }
    candidate_paths.push(PathBuf::from("/etc/gtk-3.0/settings.ini"));

    for path in candidate_paths {
        if let Ok(content) = fs::read_to_string(&path) {
            parse_gtk_settings_content(&content, &mut merged);
            if merged.theme_name.is_some()
                && merged.prefer_dark.is_some()
                && merged.cursor_theme.is_some()
                && merged.cursor_size.is_some()
                && merged.decoration_layout.is_some()
            {
                break;
            }
        }
    }

    merged
}

fn parse_gtk_settings_content(content: &str, settings: &mut GtkSettings) {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.starts_with(';') || trimmed.starts_with('[') {
            continue;
        }

        if let Some((key, val)) = trimmed.split_once('=') {
            let key = key.trim();
            let val = val.trim().trim_matches('\'').trim_matches('"').trim();

            match key {
                "gtk-theme-name" if settings.theme_name.is_none() => {
                    if !val.is_empty() {
                        settings.theme_name = Some(val.to_string());
                    }
                }
                "gtk-application-prefer-dark-theme" if settings.prefer_dark.is_none() => {
                    let v = val.to_lowercase();
                    if v == "1" || v == "true" {
                        settings.prefer_dark = Some(true);
                    } else if v == "0" || v == "false" {
                        settings.prefer_dark = Some(false);
                    }
                }
                "gtk-cursor-theme-name" if settings.cursor_theme.is_none() => {
                    if !val.is_empty() {
                        settings.cursor_theme = Some(val.to_string());
                    }
                }
                "gtk-cursor-theme-size" if settings.cursor_size.is_none() => {
                    if let Ok(sz) = val.parse::<u32>() {
                        if sz > 0 {
                            settings.cursor_size = Some(sz);
                        }
                    }
                }
                "gtk-decoration-layout" if settings.decoration_layout.is_none() => {
                    if !val.is_empty() && val.contains(':') {
                        settings.decoration_layout = Some(val.to_string());
                    }
                }
                _ => {}
            }
        }
    }
}

/// Parses the `COLORFGBG` environment variable (e.g., `"15;0"` or `"default;0"`).
/// Terminal standard: second field is the background color index:
/// 0..=6 and 8 are dark colors, 7 and 15 are light colors.
pub fn parse_colorfgbg_is_dark(val: &str) -> Option<bool> {
    let parts: Vec<&str> = val.split(';').map(|s| s.trim()).collect();
    if parts.len() >= 2 {
        let bg_str = parts[parts.len() - 1];
        if let Ok(bg_num) = bg_str.parse::<u8>() {
            return match bg_num {
                0..=6 | 8 => Some(true),
                7 | 15 => Some(false),
                _ => None,
            };
        }
    }
    None
}

/// Reads KDE Plasma configuration from `~/.config/kdeglobals`.
pub fn read_kde_globals() -> (Option<bool>, Option<String>) {
    if let Ok(home) = std::env::var("HOME") {
        let path = Path::new(&home).join(".config/kdeglobals");
        if let Ok(content) = fs::read_to_string(path) {
            let mut is_dark = None;
            let mut color_scheme = None;

            for line in content.lines() {
                let trimmed = line.trim();
                if let Some((key, val)) = trimmed.split_once('=') {
                    let key = key.trim();
                    let val = val.trim();
                    if key == "ColorScheme" {
                        color_scheme = Some(val.to_string());
                        let lower = val.to_lowercase();
                        if lower.contains("dark") {
                            is_dark = Some(true);
                        } else if lower.contains("light") {
                            is_dark = Some(false);
                        }
                    } else if key == "BackgroundNormal" && is_dark.is_none() {
                        let channels: Vec<u8> =
                            val.split(',').filter_map(|c| c.trim().parse().ok()).collect();
                        if channels.len() >= 3 {
                            let lum = 0.299 * (channels[0] as f32)
                                + 0.587 * (channels[1] as f32)
                                + 0.114 * (channels[2] as f32);
                            is_dark = Some(lum < 128.0);
                        }
                    }
                }
            }
            return (is_dark, color_scheme);
        }
    }
    (None, None)
}

/// Fast, non-blocking detection of system button layout.
/// Checks environment and flat configuration files first (< 0.1ms) before calling `gsettings`.
pub fn detect_button_layout() -> CsdButtonLayout {
    // 1. Explicit VELOX_BUTTON_LAYOUT environment override
    if let Ok(val) = std::env::var("VELOX_BUTTON_LAYOUT") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return CsdButtonLayout::parse(trimmed);
        }
    }

    // 2. Direct GTK settings.ini check (GTK 3/4 standard: `gtk-decoration-layout`)
    let gtk = read_gtk_settings();
    if let Some(ref layout) = gtk.decoration_layout {
        return CsdButtonLayout::parse(layout);
    }

    // 3. XFCE xfwm4.xml flat file check
    if let Ok(home) = std::env::var("HOME") {
        let xfwm_path = Path::new(&home).join(".config/xfce4/xfconf/xfce-perchannel-xml/xfwm4.xml");
        if let Ok(content) = fs::read_to_string(xfwm_path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.contains("button_layout") {
                    if let Some(val_start) = trimmed.find("value=\"") {
                        let rest = &trimmed[val_start + 7..];
                        if let Some(val_end) = rest.find('"') {
                            let val = &rest[..val_end];
                            if val.contains('|') {
                                let velox_fmt = val.replace('|', ":");
                                return CsdButtonLayout::parse(&velox_fmt);
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Slow fallback to gsettings only if no flat files provided a layout
    let cached = DesktopCache::get_or_load();
    if let Some(ref layout_str) = cached.button_layout {
        return CsdButtonLayout::parse(layout_str);
    }

    let is_cinnamon = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_lowercase().contains("cinnamon"))
        .unwrap_or(false);

    let schemas = if is_cinnamon {
        ["org.cinnamon.desktop.wm.preferences", "org.gnome.desktop.wm.preferences"]
    } else {
        ["org.gnome.desktop.wm.preferences", "org.cinnamon.desktop.wm.preferences"]
    };

    for schema in schemas {
        if let Some(s) = run_gsettings_with_timeout(&["get", schema, "button-layout"]) {
            if s.contains(':') {
                let s_owned = s.trim().to_string();
                DesktopCache::update(|entry| {
                    entry.button_layout = Some(s_owned.clone());
                });
                return CsdButtonLayout::parse(&s_owned);
            }
        }
    }

    DesktopCache::update(|entry| {
        entry.button_layout = Some(":minimize,maximize,close".to_string());
    });
    CsdButtonLayout::default()
}

/// Fast, non-blocking dark mode detection.
/// Evaluates environment variables and desktop config files in < 0.1ms before calling `gsettings`.
pub fn detect_is_dark() -> bool {
    // 1. Explicit COLORFGBG environment variable
    if let Ok(val) = std::env::var("COLORFGBG") {
        if let Some(dark) = parse_colorfgbg_is_dark(&val) {
            return dark;
        }
    }

    // 2. Explicit GTK_THEME environment variable
    if let Ok(val) = std::env::var("GTK_THEME") {
        let lower = val.to_lowercase();
        if lower.contains("dark") {
            return true;
        } else if lower.contains("light") {
            return false;
        }
    }

    // 3. KDE Plasma check (~/.config/kdeglobals)
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    if desktop.contains("kde") || desktop.contains("plasma") {
        let (kde_dark, _) = read_kde_globals();
        if let Some(dark) = kde_dark {
            return dark;
        }
    }

    // 4. GTK settings.ini check (~/.config/gtk-3.0/settings.ini)
    let gtk = read_gtk_settings();
    if let Some(prefer_dark) = gtk.prefer_dark {
        return prefer_dark;
    }
    if let Some(ref theme) = gtk.theme_name {
        let lower = theme.to_lowercase();
        if lower.contains("dark") {
            return true;
        } else if lower.contains("light") {
            return false;
        }
    }

    // 5. Fallback to gsettings color-scheme query (cached via DesktopCache)
    let cached = DesktopCache::get_or_load();
    if let Some(is_dark) = cached.is_dark {
        return is_dark;
    }

    if let Some(out_s) =
        run_gsettings_with_timeout(&["get", "org.gnome.desktop.interface", "color-scheme"])
    {
        let s = out_s.to_lowercase();
        if s.contains("prefer-dark") {
            DesktopCache::update(|entry| entry.is_dark = Some(true));
            return true;
        } else if s.contains("prefer-light") {
            DesktopCache::update(|entry| entry.is_dark = Some(false));
            return false;
        }
    }

    // Default to dark mode (standard for developer terminals)
    DesktopCache::update(|entry| entry.is_dark = Some(true));
    true
}

/// Fast detection of active GTK theme name from environment or flat files.
pub fn detect_gtk_theme_name() -> Option<String> {
    if let Ok(val) = std::env::var("GTK_THEME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let name = trimmed.split(':').next().unwrap_or(trimmed).trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }

    let gtk = read_gtk_settings();
    if let Some(theme) = gtk.theme_name {
        return Some(theme);
    }

    let cached = DesktopCache::get_or_load();
    if let Some(ref theme_name) = cached.gtk_theme_name {
        return if theme_name.is_empty() {
            None
        } else {
            Some(theme_name.clone())
        };
    }

    let is_cinnamon = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_lowercase().contains("cinnamon"))
        .unwrap_or(false);

    let schemas = if is_cinnamon {
        ["org.cinnamon.desktop.interface", "org.gnome.desktop.interface"]
    } else {
        ["org.gnome.desktop.interface", "org.cinnamon.desktop.interface"]
    };

    for schema in schemas {
        if let Some(s) = run_gsettings_with_timeout(&["get", schema, "gtk-theme"]) {
            let trimmed = s.trim().trim_matches('\'').trim_matches('"');
            if !trimmed.is_empty() {
                let owned = trimmed.to_string();
                DesktopCache::update(|entry| entry.gtk_theme_name = Some(owned.clone()));
                return Some(owned);
            }
        }
    }

    DesktopCache::update(|entry| entry.gtk_theme_name = Some(String::new()));
    None
}

/// Reads user-configured cursor theme from `~/.icons/default/index.theme` or `~/.local/share/icons/default/index.theme`.
pub fn read_user_icon_default_theme() -> Option<String> {
    if let Ok(home) = std::env::var("HOME") {
        let p = Path::new(&home);
        let candidates = [
            p.join(".icons/default/index.theme"),
            p.join(".local/share/icons/default/index.theme"),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                for line in content.lines() {
                    let trimmed = line.trim();
                    let lower = trimmed.to_lowercase();
                    if lower.starts_with("inherits=") {
                        let name = trimmed[9..].trim().trim_matches('\'').trim_matches('"').trim();
                        if !name.is_empty() {
                            return Some(name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Reads XFCE cursor configuration from `~/.config/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml`.
pub fn read_xfce_cursor_settings() -> (Option<String>, Option<u32>) {
    if let Ok(home) = std::env::var("HOME") {
        let p = Path::new(&home).join(".config/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml");
        if let Ok(content) = fs::read_to_string(p) {
            let mut theme = None;
            let mut size = None;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.contains("CursorThemeName") {
                    if let Some(pos) = trimmed.find("value=\"") {
                        let rest = &trimmed[pos + 7..];
                        if let Some(end) = rest.find('"') {
                            let val = rest[..end].trim();
                            if !val.is_empty() && theme.is_none() {
                                theme = Some(val.to_string());
                            }
                        }
                    }
                } else if trimmed.contains("CursorThemeSize") {
                    if let Some(pos) = trimmed.find("value=\"") {
                        let rest = &trimmed[pos + 7..];
                        if let Some(end) = rest.find('"') {
                            if let Ok(sz) = rest[..end].trim().parse::<u32>() {
                                if sz > 0 && size.is_none() {
                                    size = Some(sz);
                                }
                            }
                        }
                    }
                }
            }
            return (theme, size);
        }
    }
    (None, None)
}

/// Reads system default cursor theme from `/usr/share/icons/default/index.theme` or `/usr/local/share/icons/default/index.theme`.
pub fn read_system_default_icon_theme() -> Option<String> {
    let candidates = [
        "/usr/share/icons/default/index.theme",
        "/usr/local/share/icons/default/index.theme",
    ];
    for path in candidates {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines() {
                let trimmed = line.trim();
                let lower = trimmed.to_lowercase();
                if lower.starts_with("inherits=") {
                    let name = trimmed[9..].trim().trim_matches('\'').trim_matches('"').trim();
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Fast, comprehensive detection of desktop cursor theme and size.
/// Checks user environment, user desktop files, desktop settings via gsettings/xfconf/kcminput,
/// environment variables, and system fallbacks in prioritized order to match the host desktop accurately.
struct CursorFastResult {
    theme: Option<String>,
    size: Option<u32>,
    desktop_lower: String,
    needs_gsettings_theme: bool,
    needs_gsettings_size: bool,
}

fn cursor_gsettings_schemas(desktop_lower: &str) -> &'static [&'static str] {
    if desktop_lower.contains("cinnamon") {
        &[
            "org.cinnamon.desktop.interface",
            "org.gnome.desktop.interface",
        ]
    } else if desktop_lower.contains("mate") {
        &[
            "org.mate.peripherals-mouse",
            "org.gnome.desktop.interface",
            "org.cinnamon.desktop.interface",
        ]
    } else {
        &[
            "org.gnome.desktop.interface",
            "org.cinnamon.desktop.interface",
        ]
    }
}

fn query_gsettings_cursor_and_cache(
    desktop_lower: &str,
    need_theme: bool,
    need_size: bool,
) -> (Option<String>, Option<u32>) {
    if !need_theme && !need_size {
        return (None, None);
    }

    let mut queried_theme: Option<String> = None;
    let mut queried_size: Option<u32> = None;

    for schema in cursor_gsettings_schemas(desktop_lower) {
        if need_theme && queried_theme.is_none() {
            if let Some(s) = run_gsettings_with_timeout(&["get", schema, "cursor-theme"]) {
                let cleaned = s.trim().trim_matches('\'').trim_matches('"').trim();
                if !cleaned.is_empty() {
                    queried_theme = Some(cleaned.to_string());
                }
            }
        }

        if need_size && queried_size.is_none() {
            if let Some(s) = run_gsettings_with_timeout(&["get", schema, "cursor-size"]) {
                if let Ok(sz) = s.trim().parse::<u32>() {
                    if sz > 0 {
                        queried_size = Some(sz);
                    }
                }
            }
        }

        if (!need_theme || queried_theme.is_some()) && (!need_size || queried_size.is_some()) {
            break;
        }
    }

    // Always persist results including negative sentinels (`""` / `0`) so failed or missing
    // gsettings lookups do not repeat 500 ms timeouts on subsequent launches.
    DesktopCache::update(|entry| {
        if need_theme {
            entry.cursor_theme = Some(queried_theme.clone().unwrap_or_default());
        }
        if need_size {
            entry.cursor_size = Some(queried_size.unwrap_or(0));
        }
    });

    (queried_theme, queried_size)
}

fn spawn_cursor_cache_warmup(desktop_lower: String, need_theme: bool, need_size: bool) {
    if CURSOR_WARMUP_SPAWNED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("velox-cursor-detect".to_string())
        .spawn(move || {
            let _ = query_gsettings_cursor_and_cache(&desktop_lower, need_theme, need_size);
        });
}

/// Non-blocking cursor theme and size lookup that checks env overrides, flat config files,
/// `DesktopCache` (including negative cache entries), `XCURSOR_*`, and system defaults.
/// Never spawns `gsettings` or any other subprocess.
fn detect_cursor_theme_and_size_fast() -> CursorFastResult {
    // 1. Explicit VELOX_CURSOR_THEME / VELOX_CURSOR_SIZE environment overrides
    let mut theme = std::env::var("VELOX_CURSOR_THEME")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut size = std::env::var("VELOX_CURSOR_SIZE")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&sz| sz > 0);

    let desktop = current_desktop_env().to_lowercase();

    if theme.is_some() && size.is_some() {
        return CursorFastResult {
            theme,
            size,
            desktop_lower: desktop,
            needs_gsettings_theme: false,
            needs_gsettings_size: false,
        };
    }

    // 2. User-specific icon theme configuration (~/.icons/default/index.theme, ~/.local/share/icons/default/index.theme)
    if theme.is_none() {
        theme = read_user_icon_default_theme();
    }

    // 3. User GTK settings.ini check (~/.config/gtk-4.0/settings.ini, ~/.config/gtk-3.0/settings.ini)
    if theme.is_none() || size.is_none() {
        let gtk = read_gtk_settings();
        if theme.is_none() {
            theme = gtk.cursor_theme;
        }
        if size.is_none() {
            size = gtk.cursor_size;
        }
    }

    // 4. Desktop environment flat configs (KDE Plasma, XFCE)
    if theme.is_none() || size.is_none() {
        if desktop.contains("kde") || desktop.contains("plasma") {
            if let Ok(home) = std::env::var("HOME") {
                let kcminput = Path::new(&home).join(".config/kcminputrc");
                if let Ok(content) = fs::read_to_string(kcminput) {
                    for line in content.lines() {
                        let trimmed = line.trim();
                        if let Some((k, v)) = trimmed.split_once('=') {
                            let k = k.trim();
                            let v = v.trim();
                            if k == "cursorTheme" && theme.is_none() && !v.is_empty() {
                                theme = Some(v.to_string());
                            } else if k == "cursorSize" && size.is_none() {
                                if let Ok(sz) = v.parse::<u32>() {
                                    if sz > 0 {
                                        size = Some(sz);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else if desktop.contains("xfce") {
            let (xfce_theme, xfce_size) = read_xfce_cursor_settings();
            if theme.is_none() {
                theme = xfce_theme;
            }
            if size.is_none() {
                size = xfce_size;
            }
        }
    }

    // 5. Cached gsettings results via DesktopCache (distinguishing uncached `None` from negative sentinel)
    let mut needs_gsettings_theme = false;
    let mut needs_gsettings_size = false;
    if theme.is_none() || size.is_none() {
        let cached = DesktopCache::get_or_load();
        if theme.is_none() {
            match cached.cursor_theme {
                Some(ref ct) if !ct.is_empty() => theme = Some(ct.clone()),
                Some(_) => {} // Negative cache hit: already queried, no theme found.
                None => needs_gsettings_theme = true,
            }
        }
        if size.is_none() {
            match cached.cursor_size {
                Some(cs) if cs > 0 => size = Some(cs),
                Some(_) => {} // Negative cache hit: already queried, no size found.
                None => needs_gsettings_size = true,
            }
        }
    }

    // 6. Environment variables (XCURSOR_THEME, XCURSOR_SIZE)
    if theme.is_none() {
        theme = std::env::var("XCURSOR_THEME")
            .ok()
            .filter(|s| !s.trim().is_empty());
    }
    if size.is_none() {
        size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&sz| sz > 0);
    }

    // 7. System fallback (/usr/share/icons/default/index.theme, /usr/local/share/icons/default/index.theme)
    if theme.is_none() {
        theme = read_system_default_icon_theme();
    }

    CursorFastResult {
        theme,
        size,
        desktop_lower: desktop,
        needs_gsettings_theme,
        needs_gsettings_size,
    }
}

/// Non-blocking detection of desktop cursor theme and size using local files, `DesktopCache`,
/// environment variables, and system defaults. Never blocks on `gsettings`.
pub fn detect_cursor_theme_and_size_cached() -> (String, u32) {
    let fast = detect_cursor_theme_and_size_fast();
    (
        fast.theme.unwrap_or_else(|| "default".to_string()),
        fast.size.unwrap_or(24),
    )
}

/// Fast, comprehensive detection of desktop cursor theme and size.
/// Checks user environment, user desktop files, desktop settings via gsettings/xfconf/kcminput,
/// environment variables, and system fallbacks in prioritized order to match the host desktop accurately.
pub fn detect_cursor_theme_and_size() -> (String, u32) {
    let fast = detect_cursor_theme_and_size_fast();
    let mut theme = fast.theme;
    let mut size = fast.size;

    if fast.needs_gsettings_theme || fast.needs_gsettings_size {
        let (queried_theme, queried_size) = query_gsettings_cursor_and_cache(
            &fast.desktop_lower,
            fast.needs_gsettings_theme,
            fast.needs_gsettings_size,
        );
        if let Some(t) = queried_theme {
            theme = Some(t);
        }
        if let Some(s) = queried_size {
            size = Some(s);
        }
    }

    (
        theme.unwrap_or_else(|| "default".to_string()),
        size.unwrap_or(24),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_colorfgbg() {
        assert_eq!(parse_colorfgbg_is_dark("15;0"), Some(true)); // Dark bg
        assert_eq!(parse_colorfgbg_is_dark("0;15"), Some(false)); // Light bg
        assert_eq!(parse_colorfgbg_is_dark("7;0;8"), Some(true)); // 8 is dark
        assert_eq!(parse_colorfgbg_is_dark("invalid"), None);
    }

    #[test]
    fn test_parse_gtk_settings_content() {
        let sample = r#"
[Settings]
gtk-theme-name = Adwaita-dark
gtk-application-prefer-dark-theme = 1
gtk-cursor-theme-name = "DMZ-White"
gtk-cursor-theme-size = 24
gtk-decoration-layout = ':minimize,maximize,close'
"#;
        let mut settings = GtkSettings::default();
        parse_gtk_settings_content(sample, &mut settings);

        assert_eq!(settings.theme_name.as_deref(), Some("Adwaita-dark"));
        assert_eq!(settings.prefer_dark, Some(true));
        assert_eq!(settings.cursor_theme.as_deref(), Some("DMZ-White"));
        assert_eq!(settings.cursor_size, Some(24));
        assert_eq!(
            settings.decoration_layout.as_deref(),
            Some(":minimize,maximize,close")
        );
    }

    #[test]
    fn test_detect_cursor_theme_override() {
        unsafe {
            std::env::set_var("VELOX_CURSOR_THEME", "TestCursorTheme");
            std::env::set_var("VELOX_CURSOR_SIZE", "48");
        }
        let (theme, size) = detect_cursor_theme_and_size();
        assert_eq!(theme, "TestCursorTheme");
        assert_eq!(size, 48);
        unsafe {
            std::env::remove_var("VELOX_CURSOR_THEME");
            std::env::remove_var("VELOX_CURSOR_SIZE");
        }
    }

    #[test]
    fn test_detect_cursor_theme_and_size_returns_valid() {
        let (theme, size) = detect_cursor_theme_and_size();
        assert!(!theme.is_empty());
        assert!((12..=128).contains(&size));
    }

    #[test]
    fn test_desktop_cache_rejects_corrupt_length_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop_cache.bin");
        let mut corrupt = vec![0u8; 16];
        corrupt[0..4].copy_from_slice(&DESKTOP_CACHE_VERSION.to_le_bytes());
        corrupt[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&path, &corrupt).unwrap();
        assert!(DesktopCache::load_valid_from_path(&path, "GNOME", (0, 0)).is_none());
    }

    #[test]
    fn test_command_timeout_kills_hanging_process() {
        let start = Instant::now();
        let res = run_command_stdout_with_timeout(
            "/bin/sleep",
            &["5"],
            Duration::from_millis(40),
        );
        assert!(res.is_none());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn test_cursor_negative_cache_skips_gsettings_flag() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("desktop_cache.bin");
        let desktop_env = current_desktop_env();
        let dconf_mtime = current_dconf_mtime();

        let neg = CachedDesktopSettings {
            cache_version: DESKTOP_CACHE_VERSION,
            desktop_env: desktop_env.clone(),
            dconf_mtime_secs: dconf_mtime.0,
            dconf_mtime_nanos: dconf_mtime.1,
            cursor_theme: Some(String::new()),
            cursor_size: Some(0),
            ..Default::default()
        };
        DesktopCache::store_to_path(&cache_path, &neg);

        let loaded = DesktopCache::load_valid_from_path(&cache_path, &desktop_env, dconf_mtime)
            .expect("negative cursor cache entry must deserialize as valid");
        assert_eq!(loaded.cursor_theme.as_deref(), Some(""));
        assert_eq!(loaded.cursor_size, Some(0));

        if let Ok(mut guard) = IN_MEMORY_DESKTOP_CACHE.lock() {
            *guard = Some(loaded);
        }

        let start = Instant::now();
        let fast = detect_cursor_theme_and_size_fast();
        assert!(!fast.needs_gsettings_theme);
        assert!(!fast.needs_gsettings_size);
        assert!(start.elapsed() < Duration::from_millis(50));

        DesktopCache::reset_memory_cache();
    }

    #[test]
    fn test_detect_cursor_theme_and_size_cached_is_non_blocking() {
        let start = Instant::now();
        let (theme, size) = detect_cursor_theme_and_size_cached();
        assert!(!theme.is_empty());
        assert!((12..=128).contains(&size));
        assert!(start.elapsed() < Duration::from_millis(100));
    }
}
