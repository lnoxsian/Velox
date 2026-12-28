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
const MAX_CMD_STDOUT_BYTES: usize = 64 * 1024;
const DCONF_STAT_TTL: Duration = Duration::from_millis(500);

#[derive(Debug)]
enum CmdOutcome {
    Output(String),
    Failed,
    Timeout,
}

fn run_gsettings_with_timeout(args: &[&str]) -> Option<String> {
    match run_command_stdout_with_timeout_outcome("gsettings", args, GSETTINGS_TIMEOUT) {
        CmdOutcome::Output(s) => Some(s),
        CmdOutcome::Failed | CmdOutcome::Timeout => None,
    }
}

fn run_gsettings_with_timeout_outcome(args: &[&str]) -> CmdOutcome {
    run_command_stdout_with_timeout_outcome("gsettings", args, GSETTINGS_TIMEOUT)
}

fn run_command_stdout_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    match run_command_stdout_with_timeout_outcome(program, args, timeout) {
        CmdOutcome::Output(s) => Some(s),
        CmdOutcome::Failed | CmdOutcome::Timeout => None,
    }
}

fn run_command_stdout_with_timeout_outcome(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> CmdOutcome {
    use std::io::Read;

    let mut child = match Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return CmdOutcome::Failed,
    };

    // Drain stdout concurrently on a reader thread capped at MAX_CMD_STDOUT_BYTES
    // so commands emitting >64 KiB never deadlock on a full pipe buffer.
    let reader_handle = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout
                .take(MAX_CMD_STDOUT_BYTES as u64)
                .read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    if let Some(h) = reader_handle {
                        let _ = h.join();
                    }
                    return CmdOutcome::Failed;
                }
                let out = reader_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                return CmdOutcome::Output(out);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = reader_handle {
                        let _ = h.join();
                    }
                    return CmdOutcome::Timeout;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = reader_handle {
                    let _ = h.join();
                }
                return CmdOutcome::Failed;
            }
        }
    }
}

pub const DESKTOP_CACHE_VERSION: u32 = 6;

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Default)]
pub struct CachedDesktopSettings {
    pub cache_version: u32,
    pub desktop_env: String,
    pub dconf_mtime_secs: u64,
    pub dconf_mtime_nanos: u32,
    pub button_layout: Option<String>,
    pub is_dark: Option<bool>,
    pub gtk_theme_name: Option<String>,
    pub wm_theme_name: Option<String>,
    pub titlebar_font: Option<String>,
    /// `(fc_pattern_key, font_path, face_index)` so lookups for different fonts never poison each other.
    pub titlebar_font_file: Option<(String, String, u32)>,
    pub text_scaling_factor: Option<u32>,
    pub double_click_ms: Option<u32>,
    pub cursor_theme: Option<String>,
    pub cursor_size: Option<u32>,
}

static IN_MEMORY_DESKTOP_CACHE: Mutex<Option<(Instant, CachedDesktopSettings)>> = Mutex::new(None);
static TMP_CACHE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
pub(crate) fn is_cinnamon_desktop() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_ascii_lowercase().contains("cinnamon"))
        .unwrap_or(false)
}

/// Validates a theme directory name against path traversal and returns prioritized search paths
/// covering `XDG_DATA_HOME`, `~/.themes`, `~/.local/share/themes`, `XDG_DATA_DIRS`, and `/usr`.
pub(crate) fn theme_search_dirs(theme_name: &str) -> Vec<PathBuf> {
    let trimmed = theme_name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Vec::new();
    }

    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let h = PathBuf::from(&home);
        dirs.push(h.join(".themes").join(trimmed));
        dirs.push(h.join(".local/share/themes").join(trimmed));
    }
    if let Ok(xdg_data_home) = std::env::var("XDG_DATA_HOME")
        && !xdg_data_home.is_empty()
    {
        let p = PathBuf::from(xdg_data_home).join("themes").join(trimmed);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    if let Ok(xdg_data_dirs) = std::env::var("XDG_DATA_DIRS") {
        for base in xdg_data_dirs.split(':').filter(|s| !s.is_empty()) {
            let p = PathBuf::from(base).join("themes").join(trimmed);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    for sys in ["/usr/local/share/themes", "/usr/share/themes"] {
        let p = Path::new(sys).join(trimmed);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

/// Strips `<!-- ... -->` XML comments from `s`, allocating only when a comment is present.
pub(crate) fn strip_xml_comments(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains("<!--") {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0usize;
    while let Some(rel) = s[cursor..].find("<!--") {
        let start = cursor + rel;
        out.push_str(&s[cursor..start]);
        let after = start + 4;
        if let Some(end_rel) = s[after..].find("-->") {
            cursor = after + end_rel + 3;
        } else {
            return std::borrow::Cow::Owned(out);
        }
    }
    out.push_str(&s[cursor..]);
    std::borrow::Cow::Owned(out)
}

/// Parses an XML attribute value from a single opening tag (whitespace around `=` allowed,
/// skips quoted attribute values so embedded `attr=` inside other values never falsely matches).
pub(crate) fn xml_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut i = 0usize;
    // Skip leading `<tagname`
    while i < bytes.len() && bytes[i] != b'>' && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&quote) = bytes.get(i) else {
            break;
        };
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        let val_start = i + 1;
        let Some(end_rel) = tag[val_start..].find(quote as char) else {
            break;
        };
        let val_end = val_start + end_rel;
        if name == attr {
            return Some(&tag[val_start..val_end]);
        }
        i = val_end + 1;
    }
    None
}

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
        use bincode::Options;
        use std::io::Write;
        let opts = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes();
        let Ok(encoded) = opts.serialize(settings) else {
            return;
        };
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
            #[cfg(unix)]
            if parent.starts_with("/tmp/velox-") {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if let Ok(meta) = fs::symlink_metadata(parent) {
                    let uid = unsafe { libc::getuid() };
                    if !meta.file_type().is_dir() || meta.uid() != uid {
                        return;
                    }
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
        }
        let seq = TMP_CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
        let mut opts_file = fs::OpenOptions::new();
        opts_file.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts_file.mode(0o600);
        }
        if let Ok(mut f) = opts_file.open(&tmp_path) {
            if f.write_all(&encoded).is_ok() {
                let _ = fs::rename(&tmp_path, path);
            } else {
                let _ = fs::remove_file(&tmp_path);
            }
        }
    }

    fn get_or_load() -> CachedDesktopSettings {
        let now = Instant::now();
        if let Ok(guard) = IN_MEMORY_DESKTOP_CACHE.lock()
            && let Some((checked_at, ref c)) = *guard
            && now.duration_since(checked_at) < DCONF_STAT_TTL
        {
            return c.clone();
        }

        let desktop_env = current_desktop_env();
        let dconf_mtime = current_dconf_mtime();

        if let Ok(mut guard) = IN_MEMORY_DESKTOP_CACHE.lock() {
            if let Some((ref mut checked_at, ref c)) = *guard
                && c.desktop_env == desktop_env
                && c.dconf_mtime_secs == dconf_mtime.0
                && c.dconf_mtime_nanos == dconf_mtime.1
            {
                *checked_at = now;
                return c.clone();
            }
            if let Some(loaded) =
                Self::load_valid_from_path(&Self::cache_path(), &desktop_env, dconf_mtime)
            {
                *guard = Some((now, loaded.clone()));
                return loaded;
            }
            let fresh = CachedDesktopSettings {
                cache_version: DESKTOP_CACHE_VERSION,
                desktop_env,
                dconf_mtime_secs: dconf_mtime.0,
                dconf_mtime_nanos: dconf_mtime.1,
                ..Default::default()
            };
            *guard = Some((now, fresh.clone()));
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
        let now = Instant::now();
        let desktop_env = current_desktop_env();
        let dconf_mtime = current_dconf_mtime();
        if let Ok(mut guard) = IN_MEMORY_DESKTOP_CACHE.lock() {
            let (checked_at, entry) = guard.get_or_insert_with(|| {
                let loaded =
                    Self::load_valid_from_path(&Self::cache_path(), &desktop_env, dconf_mtime)
                        .unwrap_or_else(|| CachedDesktopSettings {
                            cache_version: DESKTOP_CACHE_VERSION,
                            desktop_env: desktop_env.clone(),
                            dconf_mtime_secs: dconf_mtime.0,
                            dconf_mtime_nanos: dconf_mtime.1,
                            ..Default::default()
                        });
                (now, loaded)
            });
            *checked_at = now;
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

/// Reads and merges user GTK `settings.ini` files in order of priority:
/// 1. `~/.config/gtk-4.0/settings.ini`
/// 2. `~/.config/gtk-3.0/settings.ini`
pub fn read_user_gtk_settings() -> GtkSettings {
    let mut merged = GtkSettings::default();

    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home);
        for path in [
            p.join(".config/gtk-4.0/settings.ini"),
            p.join(".config/gtk-3.0/settings.ini"),
        ] {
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
    }

    merged
}

/// Reads the system-wide fallback `/etc/gtk-3.0/settings.ini`.
pub fn read_system_gtk_settings() -> GtkSettings {
    let mut settings = GtkSettings::default();
    if let Ok(content) = fs::read_to_string("/etc/gtk-3.0/settings.ini") {
        parse_gtk_settings_content(&content, &mut settings);
    }
    settings
}

/// Reads and merges user and system GTK `settings.ini` files in order of priority:
/// 1. `~/.config/gtk-4.0/settings.ini`
/// 2. `~/.config/gtk-3.0/settings.ini`
/// 3. `/etc/gtk-3.0/settings.ini`
pub fn read_gtk_settings() -> GtkSettings {
    let mut merged = read_user_gtk_settings();
    if merged.theme_name.is_none()
        || merged.prefer_dark.is_none()
        || merged.cursor_theme.is_none()
        || merged.cursor_size.is_none()
        || merged.decoration_layout.is_none()
    {
        let sys = read_system_gtk_settings();
        if merged.theme_name.is_none() {
            merged.theme_name = sys.theme_name;
        }
        if merged.prefer_dark.is_none() {
            merged.prefer_dark = sys.prefer_dark;
        }
        if merged.cursor_theme.is_none() {
            merged.cursor_theme = sys.cursor_theme;
        }
        if merged.cursor_size.is_none() {
            merged.cursor_size = sys.cursor_size;
        }
        if merged.decoration_layout.is_none() {
            merged.decoration_layout = sys.decoration_layout;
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

    // 2. Direct user GTK settings.ini check (GTK 3/4 standard: `gtk-decoration-layout`).
    // Avoid letting distro-level /etc/gtk-3.0/settings.ini shadow gsettings.
    let user_gtk = read_user_gtk_settings();
    if let Some(ref layout) = user_gtk.decoration_layout {
        return CsdButtonLayout::parse(layout);
    }

    // 3. XFCE xfwm4.xml flat file check
    if let Ok(home) = std::env::var("HOME") {
        let xfwm_path = Path::new(&home).join(".config/xfce4/xfconf/xfce-perchannel-xml/xfwm4.xml");
        if let Ok(content) = fs::read_to_string(xfwm_path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.contains("button_layout")
                    && let Some(val) = xml_attr(trimmed, "value")
                    && val.contains('|')
                {
                    let velox_fmt = val.replace('|', ":");
                    return CsdButtonLayout::parse(&velox_fmt);
                }
            }
        }
    }

    // 4. Slow fallback to gsettings only if no flat files provided a layout
    let cached = DesktopCache::get_or_load();
    if let Some(ref layout_str) = cached.button_layout {
        return CsdButtonLayout::parse(layout_str);
    }

    let is_cinnamon = is_cinnamon_desktop();
    let schemas = if is_cinnamon {
        ["org.cinnamon.desktop.wm.preferences", "org.gnome.desktop.wm.preferences"]
    } else {
        ["org.gnome.desktop.wm.preferences", "org.cinnamon.desktop.wm.preferences"]
    };

    let mut timed_out = false;
    for schema in schemas {
        match run_gsettings_with_timeout_outcome(&["get", schema, "button-layout"]) {
            CmdOutcome::Output(s) if s.contains(':') => {
                let s_owned = s.trim().to_string();
                DesktopCache::update(|entry| {
                    entry.button_layout = Some(s_owned.clone());
                });
                return CsdButtonLayout::parse(&s_owned);
            }
            CmdOutcome::Timeout => timed_out = true,
            CmdOutcome::Output(_) | CmdOutcome::Failed => {}
        }
    }

    let sys_gtk = read_system_gtk_settings();
    if let Some(ref layout) = sys_gtk.decoration_layout {
        return CsdButtonLayout::parse(layout);
    }

    if !timed_out {
        DesktopCache::update(|entry| {
            entry.button_layout = Some(":minimize,maximize,close".to_string());
        });
    }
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

    // 4. User GTK settings.ini check (~/.config/gtk-4.0/settings.ini, ~/.config/gtk-3.0/settings.ini).
    // Do NOT read /etc/gtk-3.0/settings.ini here — distro defaults (e.g. Ubuntu's Yaru on Linux Mint)
    // must not shadow the user's desktop gsettings.
    let user_gtk = read_user_gtk_settings();
    if let Some(prefer_dark) = user_gtk.prefer_dark {
        return prefer_dark;
    }
    if let Some(ref theme) = user_gtk.theme_name {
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

    let mut timed_out = false;
    match run_gsettings_with_timeout_outcome(&["get", "org.gnome.desktop.interface", "color-scheme"])
    {
        CmdOutcome::Output(out_s) => {
            let s = out_s.to_ascii_lowercase();
            if s.contains("prefer-dark") {
                DesktopCache::update(|entry| entry.is_dark = Some(true));
                return true;
            } else if s.contains("prefer-light") {
                DesktopCache::update(|entry| entry.is_dark = Some(false));
                return false;
            }
        }
        CmdOutcome::Timeout => timed_out = true,
        CmdOutcome::Failed => {}
    }

    // On traditional GTK desktops (Cinnamon, MATE, XFCE), when color-scheme is 'default',
    // check XApp portal color-scheme and the active GTK theme name so light themes like
    // Mint-Y-Aqua load gtk.css instead of defaulting to gtk-dark.css.
    let is_traditional_gtk = desktop.contains("cinnamon")
        || desktop.contains("mate")
        || desktop.contains("xfce");
    if is_traditional_gtk {
        if desktop.contains("cinnamon") {
            match run_gsettings_with_timeout_outcome(&[
                "get",
                "org.x.apps.portal",
                "color-scheme",
            ]) {
                CmdOutcome::Output(out_s) => {
                    let s = out_s.to_ascii_lowercase();
                    if s.contains("prefer-dark") {
                        DesktopCache::update(|entry| entry.is_dark = Some(true));
                        return true;
                    } else if s.contains("prefer-light") {
                        DesktopCache::update(|entry| entry.is_dark = Some(false));
                        return false;
                    }
                }
                CmdOutcome::Timeout => timed_out = true,
                CmdOutcome::Failed => {}
            }
        }

        if let Some(theme) = detect_gtk_theme_name() {
            let is_dark = theme.to_ascii_lowercase().contains("dark");
            if !timed_out {
                DesktopCache::update(|entry| entry.is_dark = Some(is_dark));
            }
            return is_dark;
        }
    }

    // 6. System /etc/gtk-3.0/settings.ini fallback
    let sys_gtk = read_system_gtk_settings();
    if let Some(prefer_dark) = sys_gtk.prefer_dark {
        if !timed_out {
            DesktopCache::update(|entry| entry.is_dark = Some(prefer_dark));
        }
        return prefer_dark;
    }

    // Default to dark mode (standard for developer terminals)
    if !timed_out {
        DesktopCache::update(|entry| entry.is_dark = Some(true));
    }
    true
}

/// Fast detection of active GTK theme name from environment, user config, or gsettings.
/// Distro-level `/etc/gtk-3.0/settings.ini` is only used as a last-resort fallback so it
/// cannot shadow the active desktop theme (e.g. `Yaru` overriding `Mint-Y-Aqua` on Linux Mint).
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

    let user_gtk = read_user_gtk_settings();
    if let Some(theme) = user_gtk.theme_name {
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

    if let Some(theme) = read_system_gtk_settings().theme_name {
        DesktopCache::update(|entry| entry.gtk_theme_name = Some(theme.clone()));
        return Some(theme);
    }

    DesktopCache::update(|entry| entry.gtk_theme_name = Some(String::new()));
    None
}

/// Parsed frame geometry from a Metacity v3 theme XML (`metacity-1/metacity-theme-3.xml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetacityFrameGeometry {
    pub rounded_top_left: u32,
    pub rounded_top_right: u32,
    pub button_width: u32,
    pub button_height: u32,
    pub left_width: u32,
    pub right_width: u32,
    pub bottom_height: u32,
    pub title_border_left: u32,
    pub title_border_right: u32,
    pub title_border_top: u32,
    pub title_border_bottom: u32,
}

fn xml_attr_u32(tag: &str, attr: &str) -> Option<u32> {
    xml_attr(tag, attr)?.trim().parse::<u32>().ok()
}

/// Checks whether `tag` (starting with `<`) has the exact XML element name `name`
/// followed by a valid delimiter (whitespace, `>`, or `/`).
fn xml_tag_is(tag: &str, name: &str) -> bool {
    let Some(rest) = tag.strip_prefix('<').and_then(|s| s.strip_prefix(name)) else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
}

/// Parses `<frame_geometry name="normal" ...>` metrics from a Metacity theme XML file.
pub fn parse_metacity_frame_geometry(xml: &str) -> Option<MetacityFrameGeometry> {
    let xml = strip_xml_comments(xml);
    let xml = xml.as_ref();
    let mut search_from = 0;
    let mut normal_open = None;
    while let Some(rel) = xml[search_from..].find("<frame_geometry") {
        let start = search_from + rel;
        let open_end = start + xml[start..].find('>')?;
        let open_tag = &xml[start..=open_end];
        if xml_tag_is(open_tag, "frame_geometry") && xml_attr(open_tag, "name") == Some("normal") {
            normal_open = Some((start, open_end));
            break;
        }
        search_from = open_end + 1;
    }

    let (open_tag_start, open_end) = normal_open?;
    let open_tag = &xml[open_tag_start..=open_end];
    let is_self_closing = open_tag.trim_end_matches('>').trim_end().ends_with('/');
    let body = if is_self_closing {
        ""
    } else {
        let body_start = open_end + 1;
        let body_end = body_start + xml[body_start..].find("</frame_geometry>")?;
        &xml[body_start..body_end]
    };

    let mut geom = MetacityFrameGeometry {
        rounded_top_left: xml_attr_u32(open_tag, "rounded_top_left").unwrap_or(0),
        rounded_top_right: xml_attr_u32(open_tag, "rounded_top_right").unwrap_or(0),
        button_width: 0,
        button_height: 0,
        left_width: 1,
        right_width: 1,
        bottom_height: 1,
        title_border_left: 12,
        title_border_right: 8,
        title_border_top: 3,
        title_border_bottom: 3,
    };

    let mut cursor = 0;
    while let Some(rel) = body[cursor..].find('<') {
        let tag_start = cursor + rel;
        let Some(end_rel) = body[tag_start..].find('>') else {
            break;
        };
        let tag = &body[tag_start..=tag_start + end_rel];
        cursor = tag_start + end_rel + 1;

        if xml_tag_is(tag, "distance") {
            let name = xml_attr(tag, "name");
            let val = xml_attr_u32(tag, "value");
            if let (Some(n), Some(v)) = (name, val) {
                match n {
                    "button_width" => geom.button_width = v,
                    "button_height" => geom.button_height = v,
                    "left_width" => geom.left_width = v,
                    "right_width" => geom.right_width = v,
                    "bottom_height" => geom.bottom_height = v,
                    _ => {}
                }
            }
        } else if xml_tag_is(tag, "border") && xml_attr(tag, "name") == Some("title_border") {
            if let Some(v) = xml_attr_u32(tag, "left") {
                geom.title_border_left = v;
            }
            if let Some(v) = xml_attr_u32(tag, "right") {
                geom.title_border_right = v;
            }
            if let Some(v) = xml_attr_u32(tag, "top") {
                geom.title_border_top = v;
            }
            if let Some(v) = xml_attr_u32(tag, "bottom") {
                geom.title_border_bottom = v;
            }
        }
    }

    if geom.button_height > 0 {
        Some(geom)
    } else {
        None
    }
}

/// Locates `metacity-1/button-bg.svg` for the given window-manager theme name.
pub fn find_metacity_button_svg(theme_name: &str) -> Option<PathBuf> {
    for base in theme_search_dirs(theme_name) {
        let candidate = base.join("metacity-1/button-bg.svg");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Parses the button circle diameter from a Metacity `button-bg.svg` root `<svg>` tag.
pub fn parse_svg_button_diameter(svg: &str) -> Option<u32> {
    let svg = strip_xml_comments(svg);
    let svg = svg.as_ref();
    let mut search = 0usize;
    let tag = loop {
        let rel = svg[search..].find("<svg")?;
        let start = search + rel;
        let end = start + svg[start..].find('>')?;
        let candidate = &svg[start..=end];
        if xml_tag_is(candidate, "svg") {
            break candidate;
        }
        search = end + 1;
    };

    let parse_px = |raw: &str| -> Option<u32> {
        let t = raw.trim();
        let (num_str, scale) = if let Some(s) = t.strip_suffix("pt") {
            (s, 96.0 / 72.0)
        } else if let Some(s) = t.strip_suffix("px") {
            (s, 1.0)
        } else {
            (t, 1.0)
        };
        let num = num_str.trim().parse::<f32>().ok()?;
        if !num.is_finite() || num <= 0.0 {
            return None;
        }
        let rounded = (num * scale).round() as u32;
        if (12..=32).contains(&rounded) {
            Some(rounded)
        } else {
            None
        }
    };

    if let Some(w_str) = xml_attr(tag, "width")
        && let Some(d) = parse_px(w_str)
    {
        return Some(d);
    }
    if let Some(vb) = xml_attr(tag, "viewBox")
        && let Some(w_str) = vb
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .nth(2)
        && let Some(d) = parse_px(w_str)
    {
        return Some(d);
    }
    None
}

/// Reads the button diameter from the active Cinnamon WM theme's `metacity-1/button-bg.svg`.
pub fn load_active_metacity_button_diameter() -> Option<u32> {
    let wm_theme = detect_wm_theme_name()?;
    let svg_path = find_metacity_button_svg(&wm_theme)?;
    let svg = fs::read_to_string(svg_path).ok()?;
    parse_svg_button_diameter(&svg)
}

/// Locates `metacity-1/metacity-theme-3.xml` for the given window-manager theme name.
pub fn find_metacity_theme_xml(theme_name: &str) -> Option<PathBuf> {
    for base in theme_search_dirs(theme_name) {
        for filename in ["metacity-theme-3.xml", "metacity-theme-2.xml"] {
            let candidate = base.join("metacity-1").join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Detects the active Cinnamon/Muffin window-manager (Metacity) theme name.
pub fn detect_wm_theme_name() -> Option<String> {
    if let Ok(val) = std::env::var("VELOX_WM_THEME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    let cached = DesktopCache::get_or_load();
    if let Some(ref wm_theme) = cached.wm_theme_name {
        return if wm_theme.is_empty() {
            None
        } else {
            Some(wm_theme.clone())
        };
    }

    if is_cinnamon_desktop() {
        match run_gsettings_with_timeout_outcome(&[
            "get",
            "org.cinnamon.desktop.wm.preferences",
            "theme",
        ]) {
            CmdOutcome::Output(s) => {
                let trimmed = s.trim().trim_matches('\'').trim_matches('"');
                if !trimmed.is_empty() {
                    let owned = trimmed.to_string();
                    DesktopCache::update(|entry| entry.wm_theme_name = Some(owned.clone()));
                    return Some(owned);
                }
            }
            CmdOutcome::Timeout => return None,
            CmdOutcome::Failed => {}
        }
    }

    DesktopCache::update(|entry| entry.wm_theme_name = Some(String::new()));
    None
}

/// Reads the Metacity frame geometry for the active Cinnamon WM theme (if available).
pub fn load_active_metacity_geometry() -> Option<MetacityFrameGeometry> {
    let wm_theme = detect_wm_theme_name()?;
    let xml_path = find_metacity_theme_xml(&wm_theme)?;
    let xml = fs::read_to_string(xml_path).ok()?;
    parse_metacity_frame_geometry(&xml)
}

/// Parsed Pango-style desktop titlebar font specification (e.g. `"Ubuntu Medium 10"`).
#[derive(Debug, Clone, PartialEq)]
pub struct TitlebarFontSpec {
    pub family: String,
    pub weight: u16,
    pub italic: bool,
    pub size_pt: f32,
}

impl TitlebarFontSpec {
    pub fn cache_key(&self, text_scale: f32) -> (String, u16, bool, u32, u32) {
        (
            self.family.clone(),
            self.weight,
            self.italic,
            (self.size_pt * 100.0).round() as u32,
            (text_scale * 1000.0).round() as u32,
        )
    }

    fn fc_pattern(&self) -> String {
        let sanitized_family: String = self
            .family
            .trim()
            .chars()
            .filter(|c| *c != ':' && *c != '=' && !c.is_control())
            .collect();
        let mut pat = format!("{sanitized_family}:weight={}", fc_weight_name(self.weight));
        if self.italic {
            pat.push_str(":slant=italic");
        }
        pat
    }
}

fn fc_weight_name(weight: u16) -> &'static str {
    match weight {
        0..=150 => "thin",
        151..=250 => "extralight",
        251..=350 => "light",
        351..=450 => "regular",
        451..=550 => "medium",
        551..=650 => "semibold",
        651..=750 => "bold",
        751..=850 => "extrabold",
        _ => "black",
    }
}

fn parse_pango_style_token(token: &str) -> Option<(Option<u16>, Option<bool>)> {
    match token.to_ascii_lowercase().as_str() {
        "thin" | "hairline" => Some((Some(100), None)),
        "extralight" | "ultralight" => Some((Some(200), None)),
        "light" => Some((Some(300), None)),
        "regular" | "normal" | "book" | "roman" => Some((Some(400), None)),
        "medium" => Some((Some(500), None)),
        "semibold" | "demibold" => Some((Some(600), None)),
        "bold" => Some((Some(700), None)),
        "extrabold" | "ultrabold" => Some((Some(800), None)),
        "black" | "heavy" => Some((Some(900), None)),
        "italic" | "oblique" => Some((None, Some(true))),
        _ => None,
    }
}

fn is_pango_stretch_token(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "ultra-condensed"
            | "ultracondensed"
            | "extra-condensed"
            | "extracondensed"
            | "condensed"
            | "semi-condensed"
            | "semicondensed"
            | "semi-expanded"
            | "semiexpanded"
            | "expanded"
            | "extra-expanded"
            | "extraexpanded"
            | "ultra-expanded"
            | "ultraexpanded"
            | "narrow"
            | "compressed"
    )
}

/// Parses a Pango font description such as `"Ubuntu Medium 10"` or `"Noto Sans Bold Italic 9.5"`.
pub fn parse_pango_font_desc(s: &str) -> Option<TitlebarFontSpec> {
    let cleaned = s.trim().trim_matches('\'').trim_matches('"').trim();
    let mut tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }

    let raw_size = tokens.pop()?;
    let (num_str, unit_scale) = if let Some(px) = raw_size.strip_suffix("px") {
        (px, 72.0 / 96.0)
    } else if let Some(pt) = raw_size.strip_suffix("pt") {
        (pt, 1.0)
    } else {
        (raw_size, 1.0)
    };
    let raw_val: f32 = num_str.parse().ok()?;
    if !raw_val.is_finite() || raw_val <= 0.0 {
        return None;
    }
    let size_pt = raw_val * unit_scale;
    if !(4.0..=72.0).contains(&size_pt) || !size_pt.is_finite() {
        return None;
    }

    let mut weight: u16 = 400;
    let mut italic = false;
    while let Some(&last) = tokens.last() {
        if tokens.len() == 1 {
            break;
        }
        let last_clean = last.trim_end_matches(',');
        if let Some((w, it)) = parse_pango_style_token(last_clean) {
            if let Some(wv) = w {
                weight = wv;
            }
            if let Some(iv) = it {
                italic = iv;
            }
            tokens.pop();
        } else if is_pango_stretch_token(last_clean) {
            tokens.pop();
        } else {
            break;
        }
    }

    let family = tokens.join(" ").trim_end_matches(',').trim().to_string();
    if family.is_empty() {
        return None;
    }

    Some(TitlebarFontSpec {
        family,
        weight,
        italic,
        size_pt,
    })
}

/// Detects the desktop double-click interval in milliseconds (default `400`).
pub fn detect_double_click_timeout_ms() -> u32 {
    if let Ok(val) = std::env::var("VELOX_DOUBLE_CLICK_MS") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            if let Ok(ms) = trimmed.parse::<u32>() {
                return ms.clamp(100, 2000);
            }
            log::warn!("Ignoring invalid VELOX_DOUBLE_CLICK_MS value: {trimmed}");
        }
    }

    let cached = DesktopCache::get_or_load();
    if let Some(ms) = cached.double_click_ms {
        return ms.clamp(100, 2000);
    }

    let schemas = if is_cinnamon_desktop() {
        [
            "org.cinnamon.desktop.peripherals.mouse",
            "org.gnome.desktop.peripherals.mouse",
        ]
    } else {
        [
            "org.gnome.desktop.peripherals.mouse",
            "org.cinnamon.desktop.peripherals.mouse",
        ]
    };

    let mut timed_out = false;
    for schema in schemas {
        match run_gsettings_with_timeout_outcome(&["get", schema, "double-click"]) {
            CmdOutcome::Output(s) => {
                if let Ok(ms) = s.trim().parse::<u32>()
                    && (100..=2000).contains(&ms)
                {
                    DesktopCache::update(|entry| entry.double_click_ms = Some(ms));
                    return ms;
                }
            }
            CmdOutcome::Timeout => timed_out = true,
            CmdOutcome::Failed => {}
        }
    }

    if !timed_out {
        DesktopCache::update(|entry| entry.double_click_ms = Some(400));
    }
    400
}

/// Detects the desktop text scaling factor (default `1.0`).
pub fn detect_text_scaling_factor() -> f32 {
    if let Ok(val) = std::env::var("VELOX_TEXT_SCALE")
        && let Ok(parsed) = val.trim().parse::<f32>()
        && parsed.is_finite()
        && (0.5..=4.0).contains(&parsed)
    {
        return parsed;
    }

    let cached = DesktopCache::get_or_load();
    if let Some(scaled_milli) = cached.text_scaling_factor {
        let f = scaled_milli as f32 / 1000.0;
        if (0.5..=4.0).contains(&f) {
            return f;
        }
    }

    let schemas = if is_cinnamon_desktop() {
        ["org.cinnamon.desktop.interface", "org.gnome.desktop.interface"]
    } else {
        ["org.gnome.desktop.interface", "org.cinnamon.desktop.interface"]
    };

    let mut timed_out = false;
    for schema in schemas {
        match run_gsettings_with_timeout_outcome(&["get", schema, "text-scaling-factor"]) {
            CmdOutcome::Output(s) => {
                if let Ok(v) = s.trim().parse::<f32>()
                    && v.is_finite()
                    && (0.5..=4.0).contains(&v)
                {
                    DesktopCache::update(|entry| {
                        entry.text_scaling_factor = Some((v * 1000.0).round() as u32);
                    });
                    return v;
                }
            }
            CmdOutcome::Timeout => timed_out = true,
            CmdOutcome::Failed => {}
        }
    }

    if !timed_out {
        DesktopCache::update(|entry| entry.text_scaling_factor = Some(1000));
    }
    1.0
}

/// Detects the active desktop window titlebar font specification.
pub fn detect_titlebar_font() -> Option<TitlebarFontSpec> {
    if let Ok(val) = std::env::var("VELOX_TITLEBAR_FONT") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return parse_pango_font_desc(trimmed);
        }
    }

    let cached = DesktopCache::get_or_load();
    if let Some(ref raw) = cached.titlebar_font {
        return if raw.is_empty() {
            None
        } else {
            parse_pango_font_desc(raw)
        };
    }

    let normalize_gsettings_str = |s: String| -> Option<String> {
        let t = s.trim().trim_matches('\'').trim_matches('"').trim();
        if t.is_empty() { None } else { Some(t.to_string()) }
    };

    let mut timed_out = false;
    let mut query = |args: &[&str]| -> Option<String> {
        match run_gsettings_with_timeout_outcome(args) {
            CmdOutcome::Output(s) => normalize_gsettings_str(s),
            CmdOutcome::Timeout => {
                timed_out = true;
                None
            }
            CmdOutcome::Failed => None,
        }
    };

    let raw_font = if is_cinnamon_desktop() {
        let uses_system = query(&[
            "get",
            "org.cinnamon.desktop.wm.preferences",
            "titlebar-uses-system-font",
        ])
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

        let wm_font = if !uses_system {
            query(&[
                "get",
                "org.cinnamon.desktop.wm.preferences",
                "titlebar-font",
            ])
        } else {
            None
        };
        wm_font.or_else(|| query(&["get", "org.gnome.desktop.interface", "font-name"]))
    } else {
        query(&["get", "org.gnome.desktop.wm.preferences", "titlebar-font"])
            .or_else(|| query(&["get", "org.gnome.desktop.interface", "font-name"]))
    };

    if let Some(ref val) = raw_font {
        let spec = parse_pango_font_desc(val);
        if spec.is_some() {
            DesktopCache::update(|entry| entry.titlebar_font = Some(val.clone()));
            return spec;
        }
    }

    if !timed_out {
        DesktopCache::update(|entry| entry.titlebar_font = Some(String::new()));
    }
    None
}

fn is_generic_family(family: &str) -> bool {
    matches!(
        family.trim().to_ascii_lowercase().as_str(),
        "sans" | "sans-serif" | "serif" | "monospace" | "mono" | "system-ui"
    )
}

/// Resolves a `TitlebarFontSpec` to `(path, face_index)` via `fc-match` (cached in `DesktopCache`
/// keyed by `spec.fc_pattern()` so distinct fonts never poison each other).
/// Returns `None` if `fc-match` fails or does not match the requested non-generic family.
pub fn resolve_titlebar_font_file(spec: &TitlebarFontSpec) -> Option<(PathBuf, u32)> {
    let pattern = spec.fc_pattern();
    let env_override = std::env::var("VELOX_TITLEBAR_FONT").is_ok();
    if !env_override {
        let cached = DesktopCache::get_or_load();
        if let Some((ref cached_pat, ref path_str, index)) = cached.titlebar_font_file
            && cached_pat == &pattern
        {
            if path_str.is_empty() {
                return None;
            }
            let p = PathBuf::from(path_str);
            if p.is_file() {
                // Fontconfig/FreeType packs variable-font named instance index in the upper 16 bits;
                // ab_glyph expects only the 16-bit face index.
                return Some((p, index & 0xFFFF));
            }
        }
    }

    let out = run_command_stdout_with_timeout(
        "fc-match",
        &["-f", "%{family}\n%{file}\n%{index}\n", "--", &pattern],
        GSETTINGS_TIMEOUT,
    )?;

    let mut lines = out.lines();
    let matched_family = lines.next()?.trim();
    let file_str = lines.next()?.trim();
    let raw_index: u32 = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let face_index: u32 = raw_index & 0xFFFF;

    if file_str.is_empty() {
        return None;
    }

    // Reject fontconfig's silent substitution for missing non-generic families so callers can
    // fall back to Velox's tab_glyph_cache cleanly.
    if !is_generic_family(&spec.family) {
        let req_lower = spec.family.trim().to_ascii_lowercase();
        let matched_any = matched_family
            .split(',')
            .any(|part| part.trim().to_ascii_lowercase() == req_lower);
        if !matched_any {
            if !env_override {
                DesktopCache::update(|entry| {
                    entry.titlebar_font_file = Some((pattern.clone(), String::new(), 0));
                });
            }
            return None;
        }
    }

    let path = PathBuf::from(file_str);
    if !path.is_file() {
        return None;
    }

    if !env_override {
        DesktopCache::update(|entry| {
            entry.titlebar_font_file = Some((pattern.clone(), file_str.to_string(), face_index));
        });
    }
    Some((path, face_index))
}

fn read_icon_inherits_from_paths(candidates: &[PathBuf]) -> Option<String> {
    for path in candidates {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some(prefix) = trimmed.get(..9)
                    && prefix.eq_ignore_ascii_case("inherits=")
                {
                    let name = trimmed[9..]
                        .trim()
                        .trim_matches('\'')
                        .trim_matches('"')
                        .trim();
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Reads user-configured cursor theme from `~/.icons/default/index.theme` or `~/.local/share/icons/default/index.theme`.
pub fn read_user_icon_default_theme() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let p = Path::new(&home);
    read_icon_inherits_from_paths(&[
        p.join(".icons/default/index.theme"),
        p.join(".local/share/icons/default/index.theme"),
    ])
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
                if trimmed.contains("CursorThemeName")
                    && theme.is_none()
                    && let Some(val) = xml_attr(trimmed, "value").map(str::trim)
                    && !val.is_empty()
                {
                    theme = Some(val.to_string());
                } else if trimmed.contains("CursorThemeSize")
                    && size.is_none()
                    && let Some(sz) = xml_attr(trimmed, "value")
                        .and_then(|v| v.trim().parse::<u32>().ok())
                    && sz > 0
                {
                    size = Some(sz);
                }
            }
            return (theme, size);
        }
    }
    (None, None)
}

/// Reads system default cursor theme from `/usr/share/icons/default/index.theme` or `/usr/local/share/icons/default/index.theme`.
pub fn read_system_default_icon_theme() -> Option<String> {
    read_icon_inherits_from_paths(&[
        PathBuf::from("/usr/share/icons/default/index.theme"),
        PathBuf::from("/usr/local/share/icons/default/index.theme"),
    ])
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

    static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_detect_double_click_timeout_override() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var("VELOX_DOUBLE_CLICK_MS", "250");
        }
        assert_eq!(detect_double_click_timeout_ms(), 250);
        unsafe {
            std::env::set_var("VELOX_DOUBLE_CLICK_MS", "50");
        }
        assert_eq!(detect_double_click_timeout_ms(), 100);
        unsafe {
            std::env::remove_var("VELOX_DOUBLE_CLICK_MS");
        }
    }

    #[test]
    fn test_parse_pango_font_desc() {
        let ubuntu = parse_pango_font_desc("'Ubuntu Medium 10'").unwrap();
        assert_eq!(ubuntu.family, "Ubuntu");
        assert_eq!(ubuntu.weight, 500);
        assert!(!ubuntu.italic);
        assert!((ubuntu.size_pt - 10.0).abs() < 0.001);

        let cantarell = parse_pango_font_desc("Cantarell Bold 11").unwrap();
        assert_eq!(cantarell.family, "Cantarell");
        assert_eq!(cantarell.weight, 700);
        assert!(!cantarell.italic);
        assert!((cantarell.size_pt - 11.0).abs() < 0.001);

        let noto = parse_pango_font_desc("Noto Sans Regular 9.5").unwrap();
        assert_eq!(noto.family, "Noto Sans");
        assert_eq!(noto.weight, 400);
        assert!(!noto.italic);
        assert!((noto.size_pt - 9.5).abs() < 0.001);

        let inter = parse_pango_font_desc("Inter SemiBold Italic 10").unwrap();
        assert_eq!(inter.family, "Inter");
        assert_eq!(inter.weight, 600);
        assert!(inter.italic);
        assert!((inter.size_pt - 10.0).abs() < 0.001);

        let comma_px = parse_pango_font_desc("DejaVu Sans, Condensed 16px").unwrap();
        assert_eq!(comma_px.family, "DejaVu Sans");
        assert!((comma_px.size_pt - 12.0).abs() < 0.01);

        assert!(parse_pango_font_desc("Ubuntu").is_none());
        assert!(parse_pango_font_desc("").is_none());
        assert!(parse_pango_font_desc("Ubuntu 0").is_none());
        assert!(parse_pango_font_desc("Ubuntu NaN").is_none());
    }

    #[test]
    fn test_fc_match_packed_variable_font_index_masked() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let raw_fc_index: u32 = 262_144;
        assert_eq!(raw_fc_index & 0xFFFF, 0);
        // Set VELOX_TITLEBAR_FONT so we never touch the real ~/.cache/velox/desktop_cache.bin.
        unsafe {
            std::env::set_var("VELOX_TITLEBAR_FONT", "Ubuntu Medium 10");
        }
        if let Some(spec) = parse_pango_font_desc("Ubuntu Medium 10")
            && let Some((path, index)) = resolve_titlebar_font_file(&spec)
        {
            assert!(path.is_file());
            assert_eq!(index, 0);
        }
        unsafe {
            std::env::remove_var("VELOX_TITLEBAR_FONT");
        }
    }

    #[test]
    fn test_theme_search_dirs_rejects_traversal() {
        assert!(theme_search_dirs("").is_empty());
        assert!(theme_search_dirs("..").is_empty());
        assert!(theme_search_dirs("../etc").is_empty());
        assert!(theme_search_dirs("a/b").is_empty());
        assert!(theme_search_dirs("Mint-Y\0bad").is_empty());
        assert!(!theme_search_dirs("Mint-Y").is_empty());
    }

    #[test]
    fn test_xml_attr_and_comment_stripping() {
        let tag = r#"<frame_geometry desc="name='wrong'" name = "normal" rounded_top_left='8'/>"#;
        assert_eq!(xml_attr(tag, "name"), Some("normal"));
        assert_eq!(xml_attr(tag, "rounded_top_left"), Some("8"));

        let xml_comment = r#"<!-- <frame_geometry name="normal"><distance name="button_height" value="99"/></frame_geometry> -->
<frame_geometry name="normal" rounded_top_left="6" rounded_top_right="6">
  <distance name="button_height" value="28"/>
</frame_geometry>"#;
        let geom = parse_metacity_frame_geometry(xml_comment).unwrap();
        assert_eq!(geom.button_height, 28);
        assert_eq!(geom.rounded_top_left, 6);

        let comma_svg = r#"<!-- fake <svg width="99"> --><svg viewBox="0, 0, 18, 18"/>"#;
        assert_eq!(parse_svg_button_diameter(comma_svg), Some(18));

        let pt_svg = r#"<svg width="15pt"/>"#;
        assert_eq!(parse_svg_button_diameter(pt_svg), Some(20));

        let self_close = r#"<frame_geometry name="normal"/><frame_geometry name="other"><distance name="button_height" value="50"/></frame_geometry>"#;
        assert!(parse_metacity_frame_geometry(self_close).is_none());
    }

    #[test]
    fn test_parse_svg_button_diameter() {
        let svg = r#"<svg width="18" height="18" viewBox="0 0 18 18"><ellipse rx="7.1" ry="7.1"/></svg>"#;
        assert_eq!(parse_svg_button_diameter(svg), Some(18));

        let vb_only = r#"<svg viewBox="0 0 20 20"></svg>"#;
        assert_eq!(parse_svg_button_diameter(vb_only), Some(20));

        assert_eq!(parse_svg_button_diameter("<svg width=\"4\"></svg>"), None);
    }

    #[test]
    fn test_parse_metacity_frame_geometry() {
        let xml = r#"
<metacity_theme>
<frame_geometry name="normal" title_scale="medium" rounded_top_left="8" rounded_top_right="8">
    <distance name="left_width" value="1" />
    <distance name="right_width" value="1" />
    <distance name="bottom_height" value="1" />
    <border name="title_border" left="12" right="8" top="3" bottom="3"/>
    <distance name="button_width" value="32"/>
    <distance name="button_height" value="30"/>
</frame_geometry>
<frame_geometry name="maximized" parent="normal" rounded_top_left="false" rounded_top_right="false">
    <distance name="left_width" value="0"/>
    <distance name="right_width" value="0"/>
    <distance name="bottom_height" value="1"/>
</frame_geometry>
</metacity_theme>
"#;
        let geom = parse_metacity_frame_geometry(xml).expect("normal frame_geometry must parse");
        assert_eq!(geom.rounded_top_left, 8);
        assert_eq!(geom.rounded_top_right, 8);
        assert_eq!(geom.button_width, 32);
        assert_eq!(geom.button_height, 30);
        assert_eq!(geom.left_width, 1);
        assert_eq!(geom.right_width, 1);
        assert_eq!(geom.bottom_height, 1);
        assert_eq!(geom.title_border_left, 12);
        assert_eq!(geom.title_border_right, 8);
        assert_eq!(geom.title_border_top, 3);
        assert_eq!(geom.title_border_bottom, 3);
    }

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
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
            *guard = Some((Instant::now(), loaded));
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
