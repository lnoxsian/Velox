use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write, stdout};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use velox::config::config::{
    BACKGROUND_ALIGN_HORIZ, BACKGROUND_ALIGN_VERT, BACKGROUND_IMAGE_MODES, Config, ConfigColors,
    DEFAULT_BACKGROUND_DARKNESS, InvalidColorSpec, TabBarVisibility, background_image_problem,
    normalize_color_spec, resolve_background_path,
};
use velox::config::defaults::default_config;
use velox::config::loader::{atomic_write_file, config_path, load_from_str};
use velox::graphics::{DEFAULT_SCREEN_LIMIT_MB, DEFAULT_TOTAL_LIMIT_MB};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThemePreset {
    id: &'static str,
    name: &'static str,
    toml: &'static str,
}

// Built-in theme presets embedded directly into veloxcfg
const PRESET_THEMES: &[ThemePreset] = &[
    ThemePreset {
        id: "ayu-dark",
        name: "Ayu Dark",
        toml: include_str!("../../assets/velox_terminal_themes/ayu-dark.toml"),
    },
    ThemePreset {
        id: "ayu-light",
        name: "Ayu Light",
        toml: include_str!("../../assets/velox_terminal_themes/ayu-light.toml"),
    },
    ThemePreset {
        id: "catppuccin-frappe",
        name: "Catppuccin Frappe",
        toml: include_str!("../../assets/velox_terminal_themes/catppuccin-frappe.toml"),
    },
    ThemePreset {
        id: "catppuccin-latte",
        name: "Catppuccin Latte",
        toml: include_str!("../../assets/velox_terminal_themes/catppuccin-latte.toml"),
    },
    ThemePreset {
        id: "catppuccin-macchiato",
        name: "Catppuccin Macchiato",
        toml: include_str!("../../assets/velox_terminal_themes/catppuccin-macchiato.toml"),
    },
    ThemePreset {
        id: "catppuccin-mocha",
        name: "Catppuccin Mocha",
        toml: include_str!("../../assets/velox_terminal_themes/catppuccin-mocha.toml"),
    },
    ThemePreset {
        id: "github-dark",
        name: "GitHub Dark",
        toml: include_str!("../../assets/velox_terminal_themes/github-dark.toml"),
    },
    ThemePreset {
        id: "github-light",
        name: "GitHub Light",
        toml: include_str!("../../assets/velox_terminal_themes/github-light.toml"),
    },
    ThemePreset {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        toml: include_str!("../../assets/velox_terminal_themes/gruvbox-dark.toml"),
    },
    ThemePreset {
        id: "gruvbox-light",
        name: "Gruvbox Light",
        toml: include_str!("../../assets/velox_terminal_themes/gruvbox-light.toml"),
    },
    ThemePreset {
        id: "rose-pine",
        name: "Rose Pine",
        toml: include_str!("../../assets/velox_terminal_themes/rose-pine.toml"),
    },
    ThemePreset {
        id: "rose-pine-dawn",
        name: "Rose Pine Dawn",
        toml: include_str!("../../assets/velox_terminal_themes/rose-pine-dawn.toml"),
    },
    ThemePreset {
        id: "rose-pine-moon",
        name: "Rose Pine Moon",
        toml: include_str!("../../assets/velox_terminal_themes/rose-pine-moon.toml"),
    },
    ThemePreset {
        id: "solarized-dark",
        name: "Solarized Dark",
        toml: include_str!("../../assets/velox_terminal_themes/solarized-dark.toml"),
    },
    ThemePreset {
        id: "solarized-light",
        name: "Solarized Light",
        toml: include_str!("../../assets/velox_terminal_themes/solarized-light.toml"),
    },
    ThemePreset {
        id: "dracula",
        name: "Dracula",
        toml: include_str!("../../assets/velox_terminal_themes/dracula.toml"),
    },
    ThemePreset {
        id: "dracula-light",
        name: "Dracula Light",
        toml: include_str!("../../assets/velox_terminal_themes/dracula-light.toml"),
    },
];

fn parse_preset_colors(toml_str: &str) -> Option<ConfigColors> {
    #[derive(serde::Deserialize)]
    struct PresetThemeFile {
        colors: Option<ConfigColors>,
    }

    if let Ok(file) = toml::from_str::<PresetThemeFile>(toml_str) {
        if let Some(colors) = file.colors {
            return Some(colors);
        }
    }

    if let Ok(table) = toml::from_str::<toml::Table>(toml_str) {
        if let Some(col_table) = table.get("colors") {
            if let Ok(colors) = col_table.clone().try_into::<ConfigColors>() {
                return Some(colors);
            }
        }
    }

    None
}

// ============================================================================
// Terminal Raw Mode & Keyboard Input Engine (0 external crates)
// ============================================================================

fn get_terminal_dimensions() -> (usize, usize) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            (ws.ws_col as usize, ws.ws_row as usize)
        } else {
            (80, 24)
        }
    }
}

static STDIN_EOF: AtomicBool = AtomicBool::new(false);
static TERMINAL_RESIZED: AtomicBool = AtomicBool::new(false);
static RAW_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static INITIAL_TERMIOS_READY: AtomicBool = AtomicBool::new(false);
static mut INITIAL_TERMIOS: libc::termios = unsafe { std::mem::zeroed() };

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    TERMINAL_RESIZED.store(true, Ordering::Release);
}

extern "C" fn restore_terminal_on_signal(sig: libc::c_int) {
    if RAW_MODE_ACTIVE.load(Ordering::Acquire) {
        let seq = b"\x1b[?25h\n";
        unsafe {
            let _ = libc::write(
                libc::STDOUT_FILENO,
                seq.as_ptr() as *const libc::c_void,
                seq.len(),
            );
            if INITIAL_TERMIOS_READY.load(Ordering::Acquire) {
                libc::tcsetattr(
                    libc::STDIN_FILENO,
                    libc::TCSANOW,
                    std::ptr::addr_of!(INITIAL_TERMIOS),
                );
            }
        }
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

fn install_terminal_cleanup_hooks() {
    unsafe {
        let mut orig: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut orig) == 0 {
            std::ptr::write(std::ptr::addr_of_mut!(INITIAL_TERMIOS), orig);
            INITIAL_TERMIOS_READY.store(true, Ordering::Release);
        }

        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = restore_terminal_on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESETHAND;
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());

        // Use SA_RESTART = 0 so blocked read_key() wakes promptly with EINTR on resize
        let mut winch_sa: libc::sigaction = std::mem::zeroed();
        winch_sa.sa_sigaction = handle_sigwinch as *const () as usize;
        libc::sigemptyset(&mut winch_sa.sa_mask);
        winch_sa.sa_flags = 0;
        libc::sigaction(libc::SIGWINCH, &winch_sa, std::ptr::null_mut());
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if RAW_MODE_ACTIVE.swap(false, Ordering::AcqRel) {
            let seq = b"\x1b[?25h\n";
            unsafe {
                let _ = libc::write(
                    libc::STDOUT_FILENO,
                    seq.as_ptr() as *const libc::c_void,
                    seq.len(),
                );
                if INITIAL_TERMIOS_READY.load(Ordering::Acquire) {
                    libc::tcsetattr(
                        libc::STDIN_FILENO,
                        libc::TCSANOW,
                        std::ptr::addr_of!(INITIAL_TERMIOS),
                    );
                }
            }
        }
        prev_hook(info);
    }));
}

struct RawModeGuard {
    orig: nix::sys::termios::Termios,
}

impl RawModeGuard {
    fn enter() -> Option<Self> {
        let stdin = std::io::stdin();
        let orig = tcgetattr(&stdin).ok()?;
        let mut raw = orig.clone();
        raw.local_flags
            .remove(LocalFlags::ICANON | LocalFlags::ECHO);
        tcsetattr(&stdin, SetArg::TCSANOW, &raw).ok()?;
        RAW_MODE_ACTIVE.store(true, Ordering::Release);
        print!("\x1b[?25l"); // Hide cursor during arrow navigation
        let _ = stdout().flush();
        Some(Self { orig })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        RAW_MODE_ACTIVE.store(false, Ordering::Release);
        print!("\x1b[?25h"); // Restore cursor
        let _ = stdout().flush();
        let stdin = std::io::stdin();
        let _ = tcsetattr(&stdin, SetArg::TCSANOW, &self.orig);
    }
}

enum Key {
    Up,
    Down,
    Enter,
    Escape,
    Char(char),
    Resize,
    Eof,
    Other,
}

fn read_key() -> Key {
    let mut buf = [0u8; 8];
    let mut stdin = std::io::stdin();
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => {
                STDIN_EOF.store(true, Ordering::Relaxed);
                return Key::Eof;
            }
            Ok(1) => {
                return match buf[0] {
                    b'\r' | b'\n' => Key::Enter,
                    0x1b => Key::Escape,
                    b => Key::Char(b as char),
                };
            }
            Ok(n) if n >= 3 && buf[0] == 0x1b && buf[1] == b'[' => {
                return match buf[2] {
                    b'A' => Key::Up,
                    b'B' => Key::Down,
                    _ => Key::Other,
                };
            }
            Ok(_) => return Key::Other,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                if TERMINAL_RESIZED.swap(false, Ordering::AcqRel) {
                    return Key::Resize;
                }
                continue;
            }
            Err(_) => {
                STDIN_EOF.store(true, Ordering::Relaxed);
                return Key::Eof;
            }
        }
    }
}

const MENU_HEADER_PREFIX: &str = "@@HEADER@@";

fn menu_header(title: &str) -> String {
    format!("{MENU_HEADER_PREFIX}{title}")
}

fn header_title(item: &str) -> Option<&str> {
    item.strip_prefix(MENU_HEADER_PREFIX)
}

fn is_header(item: &str) -> bool {
    item.starts_with(MENU_HEADER_PREFIX)
}

fn first_selectable(items: &[String], start: usize) -> usize {
    let clamped = start.min(items.len().saturating_sub(1));
    if let Some(idx) = (clamped..items.len()).find(|&i| !is_header(&items[i])) {
        return idx;
    }
    (0..clamped)
        .rev()
        .find(|&i| !is_header(&items[i]))
        .unwrap_or(clamped)
}

fn prev_selectable(items: &[String], current: usize) -> Option<usize> {
    (0..current).rev().find(|&i| !is_header(&items[i]))
}

fn next_selectable(items: &[String], current: usize) -> Option<usize> {
    ((current + 1)..items.len()).find(|&i| !is_header(&items[i]))
}

fn last_selectable(items: &[String]) -> usize {
    (0..items.len())
        .rev()
        .find(|&i| !is_header(&items[i]))
        .unwrap_or(0)
}

fn selectable_by_digit(items: &[String], digit_idx: usize) -> Option<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| !is_header(item))
        .nth(digit_idx)
        .map(|(i, _)| i)
}

fn truncate_menu_item(item: &str, max_chars: usize) -> String {
    if item.chars().count() > max_chars {
        let keep = max_chars.saturating_sub(3);
        let prefix: String = item.chars().take(keep).collect();
        format!("{prefix}...")
    } else {
        item.to_string()
    }
}

/// Interactive selection menu with scrolling viewport for large lists (e.g. 900+ fonts)
fn select_menu(prompt: &str, items: &[String], default_idx: usize) -> usize {
    if items.is_empty() {
        return 0;
    }
    let mut selected = first_selectable(items, default_idx);

    print!(
        "\x1b[2K\r\x1b[1;36m?\x1b[0m \x1b[1m{}\x1b[0m \x1b[2m(Arrows to navigate, Enter to confirm)\x1b[0m\n",
        prompt
    );

    let render_items = |sel: usize| -> usize {
        TERMINAL_RESIZED.store(false, Ordering::Relaxed);
        let (term_cols, term_rows) = get_terminal_dimensions();
        let max_visible = term_rows.saturating_sub(8).clamp(4, 14).min(items.len());
        let mut lines = 0;
        let start = if items.len() <= max_visible {
            0
        } else if sel >= items.len().saturating_sub(max_visible / 2) {
            items.len().saturating_sub(max_visible)
        } else {
            sel.saturating_sub(max_visible / 2)
        };
        let end = (start + max_visible).min(items.len());
        let max_item_w = term_cols.saturating_sub(14).max(20);

        if items.len() > max_visible {
            if start > 0 {
                print!("\x1b[2K\r    \x1b[2m^ ... ({} more above)\x1b[0m\n", start);
            } else {
                print!("\x1b[2K\r    \x1b[2m-- Top of list --\x1b[0m\n");
            }
            lines += 1;
        }

        for (i, item) in items.iter().enumerate().take(end).skip(start) {
            if let Some(title) = header_title(item) {
                let trimmed_title = truncate_menu_item(title, max_item_w);
                print!("\x1b[2K\r  \x1b[1;33m── {} ──\x1b[0m\n", trimmed_title);
            } else {
                let trimmed_item = truncate_menu_item(item, max_item_w);
                if i == sel {
                    print!("\x1b[2K\r  \x1b[1;36m> [~] {}\x1b[0m\n", trimmed_item);
                } else {
                    print!("\x1b[2K\r    \x1b[2m[~]\x1b[0m {}\n", trimmed_item);
                }
            }
            lines += 1;
        }

        if items.len() > max_visible {
            if end < items.len() {
                print!(
                    "\x1b[2K\r    \x1b[2mv ... ({} more below, {} total)\x1b[0m\n",
                    items.len() - end,
                    items.len()
                );
            } else {
                print!("\x1b[2K\r    \x1b[2m-- End of list --\x1b[0m\n");
            }
            lines += 1;
        }

        let _ = stdout().flush();
        lines
    };

    let mut lines_drawn = render_items(selected);
    let _guard = RawModeGuard::enter();

    loop {
        match read_key() {
            Key::Up => {
                if let Some(prev) = prev_selectable(items, selected) {
                    selected = prev;
                    print!("\x1b[{}A\r", lines_drawn);
                    lines_drawn = render_items(selected);
                }
            }
            Key::Down => {
                if let Some(next) = next_selectable(items, selected) {
                    selected = next;
                    print!("\x1b[{}A\r", lines_drawn);
                    lines_drawn = render_items(selected);
                }
            }
            Key::Char(c) if c.is_ascii_digit() && c != '0' => {
                let digit_idx = (c as usize) - ('1' as usize);
                if let Some(target) = selectable_by_digit(items, digit_idx) {
                    selected = target;
                    break;
                }
            }
            Key::Enter => break,
            Key::Escape | Key::Eof | Key::Char('q') | Key::Char('Q') => {
                selected = last_selectable(items);
                break;
            }
            Key::Resize => {
                print!("\x1b[{}A\r\x1b[J", lines_drawn);
                lines_drawn = render_items(selected);
            }
            _ => {}
        }
    }

    drop(_guard);
    // Erase prompt and all rendered items completely so menus update in-place without repeating
    print!("\x1b[{}A\r\x1b[J", lines_drawn + 1);
    let _ = stdout().flush();
    selected
}

// ============================================================================
// Text, Hex, Stepper & Boolean Input Helpers
// ============================================================================

fn prompt_text(prompt: &str, default: Option<&str>) -> String {
    print!("\x1b[2K\r\x1b[1;32m?\x1b[0m {prompt}");
    if let Some(def) = default
        && !def.is_empty()
    {
        print!(" \x1b[2m[{def}]\x1b[0m");
    }
    print!(": ");
    let _ = stdout().flush();

    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => {
            STDIN_EOF.store(true, Ordering::Relaxed);
        }
        Ok(_) => {}
    }
    let trimmed = line.trim();
    let result = if trimmed.is_empty() {
        default.unwrap_or("").to_string()
    } else {
        trimmed.to_string()
    };
    // Clear input prompt line so it never leaves a trail
    print!("\x1b[1A\x1b[2K\r");
    let _ = stdout().flush();
    result
}

/// Lets the user pick one of `names`, starting at the current one.
fn select_choice(prompt: &str, names: &[&str], value: &mut Option<String>, default: &str) {
    let current = value.as_deref().unwrap_or(default);
    let index = names.iter().position(|name| name.eq_ignore_ascii_case(current)).unwrap_or(0);
    let options: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    *value = Some(names[select_menu(prompt, &options, index)].to_string());
}

/// Interprets what was typed as background image path. Quotes around it are dropped.
fn parse_background_input(input: &str) -> Option<String> {
    let input = input.trim();
    let path = ['"', '\'']
        .iter()
        .find_map(|&quote| input.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(input)
        .trim();
    (!path.is_empty() && !path.eq_ignore_ascii_case("none")).then(|| path.to_string())
}

/// The background image as shown in the menu, along with what is wrong with it.
fn background_label(raw: Option<&str>) -> String {
    let Some((raw, path)) = raw.and_then(|raw| Some((raw, resolve_background_path(raw)?))) else {
        return "None".to_string();
    };
    match background_image_problem(&path) {
        Some(problem) => format!("[{problem}] {raw}"),
        None => raw.to_string(),
    }
}

fn prompt_bool(prompt: &str, default: bool) -> bool {
    let def_str = if default { "Y/n" } else { "y/N" };
    loop {
        let input = prompt_text(&format!("{prompt} ({def_str})"), None);
        if STDIN_EOF.load(Ordering::Relaxed) {
            return default;
        }
        let trimmed = input.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            return default;
        }
        if trimmed == "y" || trimmed == "yes" || trimmed == "true" || trimmed == "1" {
            return true;
        }
        if trimmed == "n" || trimmed == "no" || trimmed == "false" || trimmed == "0" {
            return false;
        }
        println!("\x1b[31m  [!] Please type 'y' for yes or 'n' for no.\x1b[0m");
    }
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let clean = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    if !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if clean.len() == 6 {
        let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
        let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
        let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
        Some((r, g, b))
    } else if clean.len() == 3 {
        let r = u8::from_str_radix(&clean[0..1], 16).ok()?;
        let g = u8::from_str_radix(&clean[1..2], 16).ok()?;
        let b = u8::from_str_radix(&clean[2..3], 16).ok()?;
        Some((r * 17, g * 17, b * 17))
    } else {
        None
    }
}

fn render_swatch(hex: &str) -> String {
    if let Some((r, g, b)) = parse_hex_rgb(hex) {
        format!("\x1b[48;2;{r};{g};{b}m  \x1b[0m {hex}")
    } else {
        format!("[--] {hex}")
    }
}

fn prompt_hex(prompt: &str, current: Option<&str>, allow_blank: bool) -> Option<String> {
    loop {
        let input = prompt_text(prompt, current);
        if STDIN_EOF.load(Ordering::Relaxed) {
            return current.map(|s| s.to_string());
        }
        let trimmed = input.trim();
        if allow_blank && (trimmed.is_empty() || trimmed == "default" || trimmed == "none") {
            return None;
        }
        let clean = trimmed.strip_prefix('#').unwrap_or(trimmed);
        if (clean.len() == 6 || clean.len() == 3) && clean.chars().all(|c| c.is_ascii_hexdigit()) {
            let formatted = if trimmed.starts_with('#') {
                trimmed.to_string()
            } else {
                format!("#{trimmed}")
            };
            return Some(formatted);
        }
        println!(
            "\x1b[31m  [!] Invalid hex color! Please enter format #RRGGBB (e.g. #1e1e2e) or leave empty.\x1b[0m"
        );
    }
}

fn prompt_color_spec(
    prompt: &str,
    current: Option<&str>,
    allow_tab_accent: bool,
) -> Option<String> {
    loop {
        let input = prompt_text(prompt, current);
        if STDIN_EOF.load(Ordering::Relaxed) {
            return current.map(|s| s.to_string());
        }
        match normalize_color_spec(&input, allow_tab_accent) {
            Ok(val) => return val,
            Err(InvalidColorSpec) => {
                let extra = if allow_tab_accent {
                    ", tab_accent"
                } else {
                    ""
                };
                println!(
                    "\x1b[31m  [!] Invalid color! Enter a theme color (blue, purple, cyan, bright_blue, gray, default_fg, cursor{extra}), #RRGGBB hex, or blank for default.\x1b[0m"
                );
            }
        }
    }
}

fn prompt_stepper_f32(label: &str, mut current: f32, step: f32, min: f32, max: f32) -> f32 {
    loop {
        let options = vec![
            format!(
                "[-] Step down  ({:.2} -> {:.2})",
                current,
                (current - step).max(min)
            ),
            format!(
                "[+] Step up    ({:.2} -> {:.2})",
                current,
                (current + step).min(max)
            ),
            "[Input] Enter exact number directly".to_string(),
            "[Done]  Accept current value".to_string(),
        ];
        let sel = select_menu(&format!("{label} [Current: {:.2}]", current), &options, 3);
        match sel {
            0 => current = (current - step).max(min),
            1 => current = (current + step).min(max),
            2 => {
                let s = prompt_text(
                    &format!("Enter number between {min} and {max}"),
                    Some(&format!("{current}")),
                );
                if let Ok(val) = s.parse::<f32>() {
                    if val >= min && val <= max {
                        current = val;
                    } else {
                        println!("\x1b[31m  Value must be between {min} and {max}\x1b[0m");
                    }
                }
            }
            _ => break,
        }
    }
    current
}

fn prompt_stepper_usize(
    label: &str,
    mut current: usize,
    step: usize,
    min: usize,
    max: usize,
) -> usize {
    loop {
        let options = vec![
            format!(
                "[-] Step down  ({} -> {})",
                current,
                current.saturating_sub(step).max(min)
            ),
            format!(
                "[+] Step up    ({} -> {})",
                current,
                current.saturating_add(step).min(max)
            ),
            "[Input] Enter exact integer directly".to_string(),
            "[Done]  Accept current value".to_string(),
        ];
        let sel = select_menu(&format!("{label} [Current: {}]", current), &options, 3);
        match sel {
            0 => current = current.saturating_sub(step).max(min),
            1 => current = current.saturating_add(step).min(max),
            2 => {
                let s = prompt_text(
                    &format!("Enter integer between {min} and {max}"),
                    Some(&format!("{current}")),
                );
                if let Ok(val) = s.parse::<usize>() {
                    if val >= min && val <= max {
                        current = val;
                    } else {
                        println!("\x1b[31m  Value must be between {min} and {max}\x1b[0m");
                    }
                }
            }
            _ => break,
        }
    }
    current
}

// ============================================================================
// State & Persistence
// ============================================================================

fn load_initial_config() -> (Config, bool) {
    if let Some(path) = config_path()
        && path.exists()
        && let Ok(content) = fs::read_to_string(&path)
    {
        let (cfg, _diags) = load_from_str(&content);
        return (cfg, true);
    }
    (default_config(), false)
}

fn save_and_exit(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    let target_path = config_path().unwrap_or_else(|| {
        let base = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("velox").join("config.toml")
    });

    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }

    if target_path.exists() {
        let backup_path = target_path.with_extension("toml.bak");
        if let Err(e) = fs::copy(&target_path, &backup_path) {
            println!(
                "\x1b[33mWarning: Failed to create backup file: {}\x1b[0m",
                e
            );
        } else {
            println!(
                "\x1b[32m[OK] Created backup at {}\x1b[0m",
                backup_path.display()
            );
        }
    }

    let toml_str = toml::to_string_pretty(config)?;
    atomic_write_file(&target_path, toml_str.as_bytes())?;

    println!(
        "\x1b[1;32m[OK] Configuration saved successfully to {}\x1b[0m\n",
        target_path.display()
    );
    Ok(())
}

fn discover_fonts(mono_only: bool) -> Vec<String> {
    let mut fonts = vec![
        "Fira Code".to_string(),
        "JetBrains Mono".to_string(),
        "Hack".to_string(),
        "Cascadia Code".to_string(),
        "Source Code Pro".to_string(),
        "Inconsolata".to_string(),
        "Ubuntu Mono".to_string(),
        "monospace".to_string(),
    ];

    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let mut detected: HashSet<String> = HashSet::new();

    for face in db.faces() {
        if !mono_only
            || face.monospaced
            || face
                .families
                .iter()
                .any(|(f, _)| f.to_lowercase().contains("mono"))
        {
            for (family, _) in &face.families {
                detected.insert(family.clone());
            }
        }
    }

    let mut sorted_detected: Vec<String> = detected.into_iter().collect();
    sorted_detected.sort();

    for f in sorted_detected {
        if !fonts.contains(&f) {
            fonts.push(f);
        }
    }

    fonts
}

fn is_wayland_session() -> bool {
    std::env::var("WAYLAND_DISPLAY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

// ============================================================================
// Main Menu Loop & Category Submenus
// ============================================================================

fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_terminal_cleanup_hooks();
    println!("\x1b[1;36m===================================================\x1b[0m");
    println!("\x1b[1;36m       Velox Terminal Configuration Utility (veloxcfg) \x1b[0m");
    println!("\x1b[1;36m===================================================\x1b[0m");

    let (mut config, loaded_from_disk) = load_initial_config();
    let original_config = config.clone();

    if loaded_from_disk {
        println!("\x1b[32m[OK] Loaded existing configuration from disk.\x1b[0m\n");
    } else {
        println!("\x1b[33m[Info] No existing configuration found. Using defaults.\x1b[0m\n");
    }

    let menu_options = vec![
        "Colors & Theme".to_string(),
        "Font & Typography".to_string(),
        "Window & Cursor".to_string(),
        "Tabs & Panes".to_string(),
        "Bell & Notifications".to_string(),
        "General & Shell".to_string(),
        "Reset to Factory Defaults".to_string(),
        "Save & Exit".to_string(),
        "Discard & Exit".to_string(),
    ];

    loop {
        let choice = select_menu("Main Menu -- Select a category:", &menu_options, 0);
        if STDIN_EOF.load(Ordering::Relaxed) {
            break;
        }

        match choice {
            0 => menu_colors(&mut config)?,
            1 => menu_font(&mut config)?,
            2 => menu_window(&mut config)?,
            3 => menu_tabs_panes(&mut config)?,
            4 => menu_bell_notifications(&mut config)?,
            5 => menu_general(&mut config)?,
            6 => {
                if prompt_bool("Reset all settings to factory defaults?", false) {
                    config = default_config();
                }
            }
            7 => {
                save_and_exit(&config)?;
                break;
            }
            8 => {
                if config != original_config {
                    if prompt_bool("You have unsaved changes. Discard and exit?", false) {
                        break;
                    }
                } else {
                    break;
                }
            }
            _ => unreachable!(),
        }
    }

    Ok(())
}

fn menu_colors(config: &mut Config) -> Result<(), Box<dyn std::error::Error>> {
    if config.colors.is_none() {
        config.colors = default_config().colors;
    }
    let colors = config.colors.as_mut().unwrap();

    loop {
        let color_items = [
            (
                "Foreground",
                colors.default_fg.as_deref().unwrap_or("#d4d4d4"),
            ),
            (
                "Background",
                colors.default_bg.as_deref().unwrap_or("#181818"),
            ),
            ("Black", colors.black.as_deref().unwrap_or("#000000")),
            ("Red", colors.red.as_deref().unwrap_or("#cd3131")),
            ("Green", colors.green.as_deref().unwrap_or("#0dbc79")),
            ("Yellow", colors.yellow.as_deref().unwrap_or("#e5e510")),
            ("Blue", colors.blue.as_deref().unwrap_or("#2472c8")),
            ("Magenta", colors.magenta.as_deref().unwrap_or("#bc3fbc")),
            ("Cyan", colors.cyan.as_deref().unwrap_or("#11a8cd")),
            ("White", colors.white.as_deref().unwrap_or("#e5e5e5")),
            (
                "Bright Black",
                colors.bright_black.as_deref().unwrap_or("#666666"),
            ),
            (
                "Bright Red",
                colors.bright_red.as_deref().unwrap_or("#f14c4c"),
            ),
            (
                "Bright Green",
                colors.bright_green.as_deref().unwrap_or("#23d18b"),
            ),
            (
                "Bright Yellow",
                colors.bright_yellow.as_deref().unwrap_or("#f5f543"),
            ),
            (
                "Bright Blue",
                colors.bright_blue.as_deref().unwrap_or("#3b8eea"),
            ),
            (
                "Bright Magenta",
                colors.bright_magenta.as_deref().unwrap_or("#d670d6"),
            ),
            (
                "Bright Cyan",
                colors.bright_cyan.as_deref().unwrap_or("#29b8db"),
            ),
            (
                "Bright White",
                colors.bright_white.as_deref().unwrap_or("#ffffff"),
            ),
        ];

        let mut options: Vec<String> = vec![
            "-> Sequential Walkthrough (Edit all 18 colors)".to_string(),
            "Load Preset Theme (Ayu, Catppuccin, Gruvbox, etc.)".to_string(),
        ];

        for (name, hex) in color_items {
            options.push(format!("{:<14} {}", name, render_swatch(hex)));
        }
        options.push("<- Return to Main Menu".to_string());

        let sel = select_menu("Colors & Theme Customizer:", &options, 0);

        if sel == options.len() - 1 {
            break;
        } else if sel == 1 {
            // Load preset theme
            let mut theme_options: Vec<String> =
                PRESET_THEMES.iter().map(|t| t.name.to_string()).collect();
            theme_options.push("<- Cancel".to_string());
            let theme_sel = select_menu("Choose a Theme Preset to load:", &theme_options, 0);
            if theme_sel < PRESET_THEMES.len() {
                let preset = &PRESET_THEMES[theme_sel];
                if let Some(mut loaded_colors) = parse_preset_colors(preset.toml) {
                    loaded_colors.theme = Some(preset.id.to_string());
                    *colors = loaded_colors;
                }
            }
        } else if sel == 0 {
            // Sequential Walkthrough
            colors.default_fg = prompt_hex("1. Foreground", colors.default_fg.as_deref(), false);
            colors.default_bg = prompt_hex("2. Background", colors.default_bg.as_deref(), false);
            colors.black = prompt_hex("3. ANSI Black (0)", colors.black.as_deref(), false);
            colors.red = prompt_hex("4. ANSI Red (1)", colors.red.as_deref(), false);
            colors.green = prompt_hex("5. ANSI Green (2)", colors.green.as_deref(), false);
            colors.yellow = prompt_hex("6. ANSI Yellow (3)", colors.yellow.as_deref(), false);
            colors.blue = prompt_hex("7. ANSI Blue (4)", colors.blue.as_deref(), false);
            colors.magenta = prompt_hex("8. ANSI Magenta (5)", colors.magenta.as_deref(), false);
            colors.cyan = prompt_hex("9. ANSI Cyan (6)", colors.cyan.as_deref(), false);
            colors.white = prompt_hex("10. ANSI White (7)", colors.white.as_deref(), false);
            colors.bright_black = prompt_hex(
                "11. Bright Black (8)",
                colors.bright_black.as_deref(),
                false,
            );
            colors.bright_red =
                prompt_hex("12. Bright Red (9)", colors.bright_red.as_deref(), false);
            colors.bright_green = prompt_hex(
                "13. Bright Green (10)",
                colors.bright_green.as_deref(),
                false,
            );
            colors.bright_yellow = prompt_hex(
                "14. Bright Yellow (11)",
                colors.bright_yellow.as_deref(),
                false,
            );
            colors.bright_blue =
                prompt_hex("15. Bright Blue (12)", colors.bright_blue.as_deref(), false);
            colors.bright_magenta = prompt_hex(
                "16. Bright Magenta (13)",
                colors.bright_magenta.as_deref(),
                false,
            );
            colors.bright_cyan =
                prompt_hex("17. Bright Cyan (14)", colors.bright_cyan.as_deref(), false);
            colors.bright_white = prompt_hex(
                "18. Bright White (15)",
                colors.bright_white.as_deref(),
                false,
            );
        } else {
            // Edit specific color
            let color_idx = sel - 2;
            let (name, target) = match color_idx {
                0 => ("Foreground", &mut colors.default_fg),
                1 => ("Background", &mut colors.default_bg),
                2 => ("ANSI Black (0)", &mut colors.black),
                3 => ("ANSI Red (1)", &mut colors.red),
                4 => ("ANSI Green (2)", &mut colors.green),
                5 => ("ANSI Yellow (3)", &mut colors.yellow),
                6 => ("ANSI Blue (4)", &mut colors.blue),
                7 => ("ANSI Magenta (5)", &mut colors.magenta),
                8 => ("ANSI Cyan (6)", &mut colors.cyan),
                9 => ("ANSI White (7)", &mut colors.white),
                10 => ("Bright Black (8)", &mut colors.bright_black),
                11 => ("Bright Red (9)", &mut colors.bright_red),
                12 => ("Bright Green (10)", &mut colors.bright_green),
                13 => ("Bright Yellow (11)", &mut colors.bright_yellow),
                14 => ("Bright Blue (12)", &mut colors.bright_blue),
                15 => ("Bright Magenta (13)", &mut colors.bright_magenta),
                16 => ("Bright Cyan (14)", &mut colors.bright_cyan),
                17 => ("Bright White (15)", &mut colors.bright_white),
                _ => ("Color", &mut colors.default_fg),
            };
            *target = prompt_hex(name, target.as_deref(), false);
        }
    }
    Ok(())
}

fn choose_font_family(current_font: &mut String, filter_mono_only: &mut bool) {
    loop {
        let all_fonts = discover_fonts(*filter_mono_only);
        let count = all_fonts.len();

        let mut font_list = Vec::new();
        font_list.push(format!(
            "[Toggle] Filter: Currently [{}] (Click to switch)",
            if *filter_mono_only {
                "Monospace Only"
            } else {
                "All System Fonts"
            }
        ));
        font_list.push("[Search] Filter fonts by name...".to_string());
        font_list.push("[Custom] Type custom font name manually".to_string());

        for font in &all_fonts {
            font_list.push(font.clone());
        }
        font_list.push("<- Cancel".to_string());

        let prompt = format!("Select Font Family ({} fonts available):", count);
        let font_sel = select_menu(&prompt, &font_list, 3);

        if font_sel == 0 {
            *filter_mono_only = !*filter_mono_only;
            continue;
        } else if font_sel == 1 {
            let query = prompt_text(
                "Enter search keyword (e.g. 'code', 'mono', 'sans', 'nerd')",
                None,
            );
            if !query.is_empty() {
                let filtered: Vec<String> = all_fonts
                    .into_iter()
                    .filter(|f| f.to_lowercase().contains(&query.to_lowercase()))
                    .collect();

                if filtered.is_empty() {
                    continue;
                }

                let mut search_options = filtered;
                search_options.push("<- Cancel".to_string());
                let s_sel = select_menu(
                    &format!("Search results for '{query}':"),
                    &search_options,
                    0,
                );
                if s_sel < search_options.len() - 1 {
                    *current_font = search_options[s_sel].clone();
                    break;
                }
            }
        } else if font_sel == 2 {
            let manual = prompt_text("Enter font family name", Some(current_font));
            if !manual.is_empty() {
                *current_font = manual;
                break;
            }
        } else if font_sel == font_list.len() - 1 {
            break;
        } else {
            *current_font = font_list[font_sel].clone();
            break;
        }
    }
}

fn menu_font(config: &mut Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut filter_mono_only = false; // Default to showing all fonts, with a toggle
    let mut cursor = 1;

    loop {
        let f = &mut config.font;
        let options = vec![
            menu_header("Font Family & Size"),
            format!("Font Family:                  {}", f.font_family),
            format!(
                "Filter Monospace Fonts Only:  {}",
                if filter_mono_only {
                    "[ON] (Shows monospace only)"
                } else {
                    "[OFF] (Shows all system fonts)"
                }
            ),
            format!("Font Size:                    {:.1} pt", f.font_size),
            menu_header("Rendering & Typography"),
            format!(
                "Scale Multiplier:             {:.2}x",
                f.font_scale_multiplier.unwrap_or(1.5)
            ),
            format!(
                "Bold is Bright:               {}",
                if f.bold_is_bright.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Line Height:                  {}",
                f.line_height
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_else(|| "Default (Auto)".to_string())
            ),
            format!(
                "Nerd Font Glyph Size:         {}",
                f.nerd_font_scale
                    .map(|v| format!("{v:.2}x"))
                    .unwrap_or_else(|| "Default (1.00x)".to_string())
            ),
            "<- Return to Main Menu".to_string(),
        ];

        let sel = select_menu("Font & Typography Settings:", &options, cursor);
        cursor = sel;

        match sel {
            1 => {
                choose_font_family(&mut f.font_family, &mut filter_mono_only);
            }
            2 => {
                filter_mono_only = !filter_mono_only;
            }
            3 => {
                f.font_size = prompt_stepper_f32("Font Size (pt)", f.font_size, 0.5, 6.0, 72.0);
            }
            5 => {
                let cur = f.font_scale_multiplier.unwrap_or(1.5);
                f.font_scale_multiplier = Some(prompt_stepper_f32(
                    "Font Scale Multiplier",
                    cur,
                    0.1,
                    1.0,
                    3.0,
                ));
            }
            6 => {
                let cur = f.bold_is_bright.unwrap_or(true);
                f.bold_is_bright = Some(!cur);
            }
            7 => {
                if prompt_bool(
                    "Configure custom line height multiplier?",
                    f.line_height.is_some(),
                ) {
                    let cur = f.line_height.unwrap_or(1.0);
                    f.line_height = Some(prompt_stepper_f32(
                        "Line Height Multiplier",
                        cur,
                        0.05,
                        0.5,
                        3.0,
                    ));
                } else {
                    f.line_height = None;
                }
            }
            8 => {
                if prompt_bool(
                    "Configure custom Nerd Font glyph size multiplier?",
                    f.nerd_font_scale.is_some(),
                ) {
                    let cur = f.nerd_font_scale.unwrap_or(1.0);
                    f.nerd_font_scale = Some(prompt_stepper_f32(
                        "Nerd Font Glyph Size",
                        cur,
                        0.05,
                        0.2,
                        3.0,
                    ));
                } else {
                    f.nerd_font_scale = None;
                }
            }
            _ => break,
        }
    }
    Ok(())
}

fn menu_window(config: &mut Config) -> Result<(), Box<dyn std::error::Error>> {
    let is_wayland = is_wayland_session();
    let mut cursor = 1;

    loop {
        let cursor_text_default = if config.window.cursor_color.is_some() {
            let bg = config
                .colors
                .as_ref()
                .and_then(|c| c.default_bg.as_deref())
                .unwrap_or("#181818");
            format!("Default (Inherits bg: {bg})")
        } else {
            "Default (Inverted)".to_string()
        };
        let w = &mut config.window;
        let mut options = vec![
            menu_header("Cursor"),
            format!(
                "Cursor Shape:          {}",
                w.cursor_shape.as_deref().unwrap_or("block")
            ),
            format!(
                "Cursor Blink:          {}",
                if w.cursor_blink.unwrap_or(false) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Cursor Color:          {}",
                w.cursor_color.as_deref().unwrap_or("Default / Inverted")
            ),
            format!(
                "Cursor Text Color:     {}",
                w.cursor_text_color
                    .as_deref()
                    .unwrap_or(&cursor_text_default)
            ),
            menu_header("Scrolling & Performance"),
            format!(
                "Scroll Multiplier:     {:.1}x",
                w.scroll_multiplier.unwrap_or(5.0)
            ),
            format!(
                "FPS Limit:             {}",
                w.fps_limit
                    .map(|v| format!("{v} FPS"))
                    .unwrap_or_else(|| "Uncapped (None)".to_string())
            ),
            format!(
                "Scrollback Limit:      {}",
                if w.infinite_scrollback.unwrap_or(false) {
                    "Infinite".to_string()
                } else {
                    format!("{} lines", w.scrollback_limit.unwrap_or(10000))
                }
            ),
            format!(
                "Scroll on Output:      {}",
                if w.scroll_on_output.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Scroll on Keystroke:   {}",
                if w.scroll_on_keystroke.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            menu_header("Appearance & Behavior"),
            format!("Window Opacity:        {:.2}", w.opacity.unwrap_or(1.0)),
            format!("Window Dimming:        {:.2}", w.window_dim.unwrap_or(0.0)),
            format!("Background Image:      {}", background_label(w.background_image.as_deref())),
            format!(
                "Background Darkness:   {:.2}",
                w.background_darkness.unwrap_or(DEFAULT_BACKGROUND_DARKNESS)
            ),
            format!(
                "Image Mode:            {}",
                w.background_image_mode.as_deref().unwrap_or("stretch_and_fill")
            ),
            format!(
                "Image Align (Horiz):   {}",
                w.background_image_align_horiz.as_deref().unwrap_or("center")
            ),
            format!(
                "Image Align (Vert):    {}",
                w.background_image_align_vert.as_deref().unwrap_or("middle")
            ),
            format!(
                "Padding X (Horiz):     {:.1} px",
                w.padding_x.unwrap_or(4.0)
            ),
            format!(
                "Padding Y (Vert):      {:.1} px",
                w.padding_y.unwrap_or(4.0)
            ),
            format!(
                "Hide Mouse on Typing:  {}",
                if w.hide_mouse_on_typing.unwrap_or(false) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Confirm Exit Running:  {}",
                if w.confirm_on_exit.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
        ];

        if is_wayland {
            options.push(format!(
                "CSD Window Decoration: {}",
                w.csd_theme.as_deref().unwrap_or("Default")
            ));
        } else {
            options.push("CSD Window Decoration: [N/A on X11 / Server-side WM]".to_string());
        }
        options.push("<- Return to Main Menu".to_string());

        let sel = select_menu("Window & Cursor Settings:", &options, cursor);
        cursor = sel;

        match sel {
            1 => {
                let shapes = vec![
                    "Block".to_string(),
                    "Beam".to_string(),
                    "Underline".to_string(),
                    "Hollow".to_string(),
                ];
                let shape_sel = select_menu("Choose Cursor Shape:", &shapes, 0);
                w.cursor_shape = Some(shapes[shape_sel].to_lowercase());
            }
            2 => {
                w.cursor_blink = Some(!w.cursor_blink.unwrap_or(false));
            }
            3 => {
                w.cursor_color = prompt_hex(
                    "Cursor color (hex or leave blank for default)",
                    w.cursor_color.as_deref(),
                    true,
                );
            }
            4 => {
                w.cursor_text_color = prompt_hex(
                    "Cursor text color (hex or leave blank for default)",
                    w.cursor_text_color.as_deref(),
                    true,
                );
            }
            6 => {
                let cur = w.scroll_multiplier.unwrap_or(5.0) as f32;
                w.scroll_multiplier =
                    Some(prompt_stepper_f32("Mouse Scroll Multiplier", cur, 1.0, 1.0, 20.0) as f64);
            }
            7 => {
                let fps_opts = vec![
                    "Uncapped (None)".to_string(),
                    "60 FPS".to_string(),
                    "120 FPS".to_string(),
                    "144 FPS".to_string(),
                    "165 FPS".to_string(),
                    "240 FPS".to_string(),
                    "Custom Number".to_string(),
                ];
                let fps_sel = select_menu("Select Display FPS Limit:", &fps_opts, 0);
                w.fps_limit = match fps_sel {
                    1 => Some(60),
                    2 => Some(120),
                    3 => Some(144),
                    4 => Some(165),
                    5 => Some(240),
                    6 => {
                        let custom = prompt_text("Enter max FPS (30 to 360)", Some("60"));
                        custom.parse::<u32>().ok()
                    }
                    _ => None,
                };
            }
            8 => {
                let infinite = prompt_bool(
                    "Enable infinite scrollback history?",
                    w.infinite_scrollback.unwrap_or(false),
                );
                w.infinite_scrollback = Some(infinite);
                if !infinite {
                    let cur = w.scrollback_limit.unwrap_or(10000);
                    w.scrollback_limit = Some(prompt_stepper_usize(
                        "Max Scrollback Lines",
                        cur,
                        1000,
                        100,
                        1000000,
                    ));
                }
            }
            9 => {
                w.scroll_on_output = Some(!w.scroll_on_output.unwrap_or(true));
            }
            10 => {
                w.scroll_on_keystroke = Some(!w.scroll_on_keystroke.unwrap_or(true));
            }
            12 => {
                let cur = w.opacity.unwrap_or(1.0);
                w.opacity = Some(prompt_stepper_f32("Window Opacity", cur, 0.05, 0.10, 1.0));
            }
            13 => {
                let cur = w.window_dim.unwrap_or(0.0);
                w.window_dim = Some(prompt_stepper_f32(
                    "Unfocused Window Dimming",
                    cur,
                    0.05,
                    0.0,
                    1.0,
                ));
            }
            14 => {
                let input = prompt_text(
                    "Path of a PNG image ('none' to remove)",
                    w.background_image.as_deref(),
                );
                w.background_image = parse_background_input(&input);
            }
            15 => {
                let cur = w.background_darkness.unwrap_or(DEFAULT_BACKGROUND_DARKNESS);
                w.background_darkness = Some(prompt_stepper_f32(
                    "Background Colour over the Image",
                    cur,
                    0.05,
                    0.0,
                    1.0,
                ));
            }
            16 => {
                select_choice(
                    "Background Image Mode:",
                    &BACKGROUND_IMAGE_MODES.map(|(name, _)| name),
                    &mut w.background_image_mode,
                    "stretch_and_fill",
                );
            }
            17 => {
                select_choice(
                    "Horizontal Image Alignment:",
                    &BACKGROUND_ALIGN_HORIZ.map(|(name, _)| name),
                    &mut w.background_image_align_horiz,
                    "center",
                );
            }
            18 => {
                select_choice(
                    "Vertical Image Alignment:",
                    &BACKGROUND_ALIGN_VERT.map(|(name, _)| name),
                    &mut w.background_image_align_vert,
                    "middle",
                );
            }
            19 => {
                let cur = w.padding_x.unwrap_or(4.0);
                w.padding_x = Some(prompt_stepper_f32(
                    "Horizontal Padding (px)",
                    cur,
                    2.0,
                    0.0,
                    64.0,
                ));
            }
            20 => {
                let cur = w.padding_y.unwrap_or(4.0);
                w.padding_y = Some(prompt_stepper_f32(
                    "Vertical Padding (px)",
                    cur,
                    2.0,
                    0.0,
                    64.0,
                ));
            }
            21 => {
                w.hide_mouse_on_typing = Some(!w.hide_mouse_on_typing.unwrap_or(false));
            }
            22 => {
                w.confirm_on_exit = Some(!w.confirm_on_exit.unwrap_or(true));
            }
            23 if is_wayland => {
                let csd_opts = vec![
                    "Dark Preset".to_string(),
                    "Light Preset".to_string(),
                    "Adwaita".to_string(),
                    "Breeze".to_string(),
                    "Custom Hex Colors".to_string(),
                    "Disable Custom CSD".to_string(),
                ];
                let csd_sel = select_menu("Wayland Client-Side Decorations (CSD):", &csd_opts, 0);
                match csd_sel {
                    0 => {
                        w.csd_theme = Some("dark".into());
                        w.decorations = None;
                    }
                    1 => {
                        w.csd_theme = Some("light".into());
                        w.decorations = None;
                    }
                    2 => {
                        w.csd_theme = Some("Adwaita".into());
                        w.decorations = None;
                    }
                    3 => {
                        w.csd_theme = Some("Breeze".into());
                        w.decorations = None;
                    }
                    4 => {
                        let mut dec = w.decorations.clone().unwrap_or_default();
                        dec.bg = prompt_hex("Titlebar Background", dec.bg.as_deref(), true);
                        dec.fg = prompt_hex("Titlebar Text Color", dec.fg.as_deref(), true);
                        dec.inactive_bg = prompt_hex(
                            "Inactive Titlebar Background",
                            dec.inactive_bg.as_deref(),
                            true,
                        );
                        dec.inactive_fg = prompt_hex(
                            "Inactive Titlebar Text Color",
                            dec.inactive_fg.as_deref(),
                            true,
                        );
                        dec.border = prompt_hex("Border Color", dec.border.as_deref(), true);
                        dec.close_fg =
                            prompt_hex("Close Button Color", dec.close_fg.as_deref(), true);
                        w.decorations = Some(dec);
                        w.csd_theme = Some("custom".into());
                    }
                    _ => {
                        w.csd_theme = None;
                        w.decorations = None;
                    }
                }
            }
            _ => break,
        }
    }
    Ok(())
}

fn menu_tabs_panes(config: &mut Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut cursor = 1;

    loop {
        let win_pad_x = config.window.padding_x.unwrap_or(4.0);
        let win_pad_y = config.window.padding_y.unwrap_or(4.0);
        let term_font_size = config.font.font_size;
        let default_tab_accent = if let Some(cur) = config.window.cursor_color.as_deref() {
            format!("cursor: {cur}")
        } else {
            let blue = config
                .colors
                .as_ref()
                .and_then(|c| c.blue.as_deref())
                .unwrap_or("#2472c8");
            format!("blue: {blue}")
        };
        let default_sep_color = config
            .colors
            .as_ref()
            .and_then(|c| c.bright_black.as_deref())
            .unwrap_or("#666666");
        let resolved_tab_accent_label = config
            .tabs
            .tab_accent_color
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(|| default_tab_accent.clone());

        let t = &mut config.tabs;
        let p = &mut config.panes;

        let options = vec![
            menu_header("Tabs"),
            format!("Tab Bar Visibility:       {:?}", t.show_tab_bar),
            format!(
                "Tab Bar Height:           {}",
                t.tab_bar_height
                    .map(|v| format!("{v:.1} px"))
                    .unwrap_or_else(|| "Default (Auto)".to_string())
            ),
            format!(
                "Tab Font Size:            {}",
                t.font_size
                    .map(|v| format!("{v:.1} pt"))
                    .unwrap_or_else(|| format!("Default (Inherits font: {term_font_size:.1} pt)"))
            ),
            format!(
                "Tab Close Button:         {}",
                if t.show_close_button { "ON" } else { "OFF" }
            ),
            format!(
                "New Tab Button:           {}",
                if t.show_new_tab_button { "ON" } else { "OFF" }
            ),
            format!(
                "Tab Accent Color:         {}",
                t.tab_accent_color
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Default (Inherits {default_tab_accent})"))
            ),
            menu_header("Panes"),
            format!(
                "Panes / Splits Enabled:   {}",
                if p.enabled { "ON" } else { "OFF" }
            ),
            format!("Pane Separator Size:      {:.1} px", p.separator_size),
            format!("Pane Min Columns:         {}", p.minimum_columns),
            format!("Pane Min Rows:            {}", p.minimum_rows),
            format!(
                "Pane Separator Color:     {}",
                p.separator_color
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Default (Inherits bright_black: {default_sep_color})"))
            ),
            format!(
                "Pane Active Sep Color:    {}",
                p.active_separator_color
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Default (Inherits tab accent: {resolved_tab_accent_label})"))
            ),
            format!(
                "Pane Horizontal Padding:  {}",
                p.padding_x
                    .map(|v| format!("{v:.1} px"))
                    .unwrap_or_else(|| format!("Default (Inherits window: {win_pad_x:.1} px)"))
            ),
            format!(
                "Pane Vertical Padding:    {}",
                p.padding_y
                    .map(|v| format!("{v:.1} px"))
                    .unwrap_or_else(|| format!("Default (Inherits window: {win_pad_y:.1} px)"))
            ),
            "<- Return to Main Menu".to_string(),
        ];

        let sel = select_menu("Tabs & Panes Configuration:", &options, cursor);
        cursor = sel;

        match sel {
            1 => {
                let vis = vec![
                    "Auto".to_string(),
                    "Always".to_string(),
                    "Never".to_string(),
                ];
                let vis_sel = select_menu("Choose Tab Bar Visibility:", &vis, 0);
                t.show_tab_bar = match vis_sel {
                    1 => TabBarVisibility::Always,
                    2 => TabBarVisibility::Never,
                    _ => TabBarVisibility::Auto,
                };
            }
            2 => {
                if prompt_bool("Set custom tab bar height?", t.tab_bar_height.is_some()) {
                    let cur = t.tab_bar_height.unwrap_or(28.0);
                    t.tab_bar_height = Some(prompt_stepper_f32(
                        "Tab Bar Height (px)",
                        cur,
                        1.0,
                        16.0,
                        64.0,
                    ));
                } else {
                    t.tab_bar_height = None;
                }
            }
            3 => {
                if prompt_bool(
                    "Configure custom tab font size (independent from terminal)?",
                    t.font_size.is_some(),
                ) {
                    let cur = t.font_size.unwrap_or(config.font.font_size);
                    t.font_size = Some(prompt_stepper_f32(
                        "Tab Font Size (pt)",
                        cur,
                        0.5,
                        6.0,
                        48.0,
                    ));
                } else {
                    t.font_size = None;
                }
            }
            4 => {
                t.show_close_button = !t.show_close_button;
            }
            5 => {
                t.show_new_tab_button = !t.show_new_tab_button;
            }
            6 => {
                t.tab_accent_color = prompt_color_spec(
                    "Tab accent color (theme name e.g. blue/purple, #RRGGBB, or blank for default)",
                    t.tab_accent_color.as_deref(),
                    false,
                );
            }
            8 => {
                p.enabled = !p.enabled;
            }
            9 => {
                p.separator_size = prompt_stepper_f32(
                    "Split Separator Thickness (px)",
                    p.separator_size,
                    1.0,
                    1.0,
                    10.0,
                );
            }
            10 => {
                p.minimum_columns =
                    prompt_stepper_usize("Minimum columns per pane", p.minimum_columns, 5, 10, 80);
            }
            11 => {
                p.minimum_rows =
                    prompt_stepper_usize("Minimum rows per pane", p.minimum_rows, 1, 2, 40);
            }
            12 => {
                p.separator_color = prompt_color_spec(
                    "Inactive separator color (theme name e.g. gray/blue/tab_accent, #RRGGBB, or blank)",
                    p.separator_color.as_deref(),
                    true,
                );
            }
            13 => {
                p.active_separator_color = prompt_color_spec(
                    "Active separator color (theme name e.g. blue/purple/tab_accent, #RRGGBB, or blank)",
                    p.active_separator_color.as_deref(),
                    true,
                );
            }
            14 => {
                if prompt_bool(
                    "Set custom per-pane horizontal padding?",
                    p.padding_x.is_some(),
                ) {
                    let cur = p
                        .padding_x
                        .unwrap_or(config.window.padding_x.unwrap_or(4.0));
                    p.padding_x = Some(prompt_stepper_f32(
                        "Pane Horizontal Padding (px)",
                        cur,
                        2.0,
                        0.0,
                        64.0,
                    ));
                } else {
                    p.padding_x = None;
                }
            }
            15 => {
                if prompt_bool(
                    "Set custom per-pane vertical padding?",
                    p.padding_y.is_some(),
                ) {
                    let cur = p
                        .padding_y
                        .unwrap_or(config.window.padding_y.unwrap_or(4.0));
                    p.padding_y = Some(prompt_stepper_f32(
                        "Pane Vertical Padding (px)",
                        cur,
                        2.0,
                        0.0,
                        64.0,
                    ));
                } else {
                    p.padding_y = None;
                }
            }
            _ => break,
        }
    }
    Ok(())
}

fn normalize_bell_sound(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("default")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn menu_bell_notifications(config: &mut Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut cursor = 1;

    loop {
        let bell_sound_label = config
            .bell_sound()
            .unwrap_or("Default (System Bell)")
            .to_string();
        let w = &mut config.window;
        let options = vec![
            menu_header("Bell"),
            format!(
                "Audible Bell:              {}",
                if w.audible_bell.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Visible Bell (Flash):      {}",
                if w.visible_bell.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!("Custom Bell Sound:         {bell_sound_label}"),
            menu_header("Notifications"),
            format!(
                "Bell Desktop Notification: {}",
                if w.bell_notification.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Urgent Hint on Bell:       {}",
                if w.urgent_bell.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Notify Only Unfocused:     {}",
                if w.bell_notify_only_when_unfocused.unwrap_or(false) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            "<- Return to Main Menu".to_string(),
        ];

        let sel = select_menu("Bell & Notifications Settings:", &options, cursor);
        cursor = sel;

        match sel {
            1 => {
                w.audible_bell = Some(!w.audible_bell.unwrap_or(true));
            }
            2 => {
                w.visible_bell = Some(!w.visible_bell.unwrap_or(true));
            }
            3 => {
                if prompt_bool("Use a custom bell sound file?", w.bell_sound.is_some()) {
                    let raw = prompt_text(
                        "Path to custom bell sound file (.oga, .ogg, .wav; or 'none' for default)",
                        w.bell_sound.as_deref(),
                    );
                    let normalized = normalize_bell_sound(&raw);
                    if let Some(ref path) = normalized
                        && !std::path::Path::new(path).is_file()
                    {
                        println!(
                            "\x1b[33m  [!] File not found: {path} (saved anyway; Velox will fall back to system bell until it exists)\x1b[0m"
                        );
                    }
                    w.bell_sound = normalized;
                } else {
                    w.bell_sound = None;
                }
            }
            5 => {
                w.bell_notification = Some(!w.bell_notification.unwrap_or(true));
            }
            6 => {
                w.urgent_bell = Some(!w.urgent_bell.unwrap_or(true));
            }
            7 => {
                w.bell_notify_only_when_unfocused =
                    Some(!w.bell_notify_only_when_unfocused.unwrap_or(false));
            }
            _ => break,
        }
    }
    Ok(())
}

fn menu_general(config: &mut Config) -> Result<(), Box<dyn std::error::Error>> {
    let default_shell_env = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
    let cwd_display = std::env::current_dir()
        .map(|p| format!("Inherited ({})", p.display()))
        .unwrap_or_else(|_| "Inherited (Current Working Directory)".to_string());
    let mut cursor = 0;

    loop {
        let graphics = &config.graphics;
        let screen_limit = graphics.memory_limit_mb.unwrap_or(DEFAULT_SCREEN_LIMIT_MB) as usize;
        let total_limit = graphics.total_memory_limit_mb.unwrap_or(DEFAULT_TOTAL_LIMIT_MB) as usize;
        let options = vec![
            format!(
                "Default Shell:       {}",
                config
                    .shell
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{default_shell_env} (Default from $SHELL)"))
            ),
            format!(
                "Working Directory:   {}",
                config.working_directory.as_deref().unwrap_or(&cwd_display)
            ),
            format!(
                "Application Title:   {}",
                config.app_title.as_deref().unwrap_or("Velox")
            ),
            format!(
                "Single Instance IPC: {}",
                if config.single_instance.unwrap_or(true) {
                    "ON"
                } else {
                    "OFF"
                }
            ),
            format!(
                "Images:              {}",
                if config.graphics.enabled() { "ON" } else { "OFF" }
            ),
            format!("Image Memory/Screen: {screen_limit} MB"),
            format!("Image Memory, Total: {total_limit} MB"),
            "<- Return to Main Menu".to_string(),
        ];

        let sel = select_menu("General & System Settings:", &options, cursor);
        cursor = sel;

        match sel {
            0 => {
                let current = config.shell.as_deref().unwrap_or(&default_shell_env);
                let input = prompt_text("Default startup shell command/path", Some(current));
                config.shell = if input.is_empty() { None } else { Some(input) };
            }
            1 => {
                let current = config.working_directory.as_deref().unwrap_or("");
                let input = prompt_text(
                    "Startup working directory path (leave empty for inherited cwd)",
                    Some(current),
                );
                config.working_directory = if input.is_empty() { None } else { Some(input) };
            }
            2 => {
                let current = config.app_title.as_deref().unwrap_or("Velox");
                let input = prompt_text("Window & Application Title", Some(current));
                config.app_title = if input.is_empty() { None } else { Some(input) };
            }
            3 => {
                let cur = config.single_instance.unwrap_or(true);
                config.single_instance = Some(!cur);
            }
            4 => config.graphics.enabled = Some(!config.graphics.enabled()),
            5 => {
                let label = "Image memory per screen (MB)";
                let limit = prompt_stepper_usize(label, screen_limit, 32, 1, 2048);
                config.graphics.memory_limit_mb = Some(limit as u32);
            }
            6 => {
                let label = "Image memory for all tabs and windows (MB)";
                let limit = prompt_stepper_usize(label, total_limit, 64, 1, 2048);
                config.graphics.total_memory_limit_mb = Some(limit as u32);
            }
            _ => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_background_image_input() {
        let parse = |input| parse_background_input(input);
        assert_eq!(parse(" ~/a b.png ").as_deref(), Some("~/a b.png"));
        assert_eq!(parse("'/a b.png'").as_deref(), Some("/a b.png"));
        assert_eq!(parse("\"/it's.png\"").as_deref(), Some("/it's.png"));
        assert_eq!(parse("/odd'").as_deref(), Some("/odd'"));
        assert_eq!((parse(""), parse("None"), parse("''")), (None, None, None));
        assert_eq!(background_label(None), "None");
        assert_eq!(background_label(Some("")), "None");
        assert_eq!(background_label(Some("/missing.png")), "[file not found] /missing.png");
    }

    #[test]
    fn test_parse_hex_rgb() {
        assert_eq!(parse_hex_rgb("#ffffff"), Some((255, 255, 255)));
        assert_eq!(parse_hex_rgb("000000"), Some((0, 0, 0)));
        assert_eq!(parse_hex_rgb("#ff0000"), Some((255, 0, 0)));
        assert_eq!(parse_hex_rgb("#fff"), Some((255, 255, 255)));
        assert_eq!(parse_hex_rgb("#000"), Some((0, 0, 0)));
        assert_eq!(parse_hex_rgb("invalid"), None);
        assert_eq!(parse_hex_rgb("#12345"), None);
    }

    #[test]
    fn test_render_swatch() {
        let valid = render_swatch("#ffffff");
        assert!(valid.contains("255;255;255"));
        let invalid = render_swatch("invalid");
        assert!(invalid.contains("[--]"));
    }

    #[test]
    fn test_system_fonts_discovery() {
        let mono_fonts = discover_fonts(true);
        assert!(!mono_fonts.is_empty());
        let all_fonts = discover_fonts(false);
        assert!(all_fonts.len() >= mono_fonts.len());
    }

    #[test]
    fn test_nerd_font_scale_config() {
        let mut cfg = default_config();
        assert_eq!(cfg.font.nerd_font_scale, None);
        assert_eq!(cfg.nerd_font_scale(), None);
        cfg.font.nerd_font_scale = Some(1.25);
        assert_eq!(cfg.nerd_font_scale(), Some(1.25));
    }

    #[test]
    fn test_veloxcfg_embedded_theme_presets() {
        assert_eq!(PRESET_THEMES.len(), 17);
        for preset in PRESET_THEMES {
            let colors = parse_preset_colors(preset.toml);
            assert!(
                colors.is_some(),
                "Embedded preset '{}' failed to parse",
                preset.name
            );
            let colors = colors.unwrap();
            assert!(colors.default_fg.is_some());
            assert!(colors.default_bg.is_some());
        }
    }

    #[test]
    fn test_veloxcfg_color_spec_accepts_theme_values_and_hex() {
        assert_eq!(normalize_color_spec("blue", false), Ok(Some("blue".to_string())));
        assert_eq!(normalize_color_spec("purple", false), Ok(Some("purple".to_string())));
        assert_eq!(normalize_color_spec("bright_purple", true), Ok(Some("bright_purple".to_string())));
        assert_eq!(normalize_color_spec("tab_accent", true), Ok(Some("tab_accent".to_string())));
        assert_eq!(normalize_color_spec("default_fg", true), Ok(Some("default_fg".to_string())));
        assert_eq!(normalize_color_spec("#cba6f7", false), Ok(Some("#cba6f7".to_string())));
        assert_eq!(normalize_color_spec("", false), Ok(None));
        assert_eq!(normalize_color_spec("invalid_value", true), Err(InvalidColorSpec));
    }

    #[test]
    fn test_parse_hex_rgb_and_truncate_menu_item_multibyte_utf8() {
        assert_eq!(parse_hex_rgb("#éa"), None);
        assert_eq!(parse_hex_rgb("#aéaaa"), None);
        assert_eq!(parse_hex_rgb("+12"), None);

        let long_utf8 = "JetBrainsMono Nerd Font 🦀🔥 café résumé — Extra";
        let truncated = truncate_menu_item(long_utf8, 20);
        assert!(truncated.ends_with("..."));
        assert!(truncated.chars().count() <= 20);

        // Verify saturating_add math at usize::MAX does not overflow
        assert_eq!(usize::MAX.saturating_add(1000).min(100_000), 100_000);
    }

    #[test]
    fn test_normalize_bell_sound() {
        assert_eq!(normalize_bell_sound(""), None);
        assert_eq!(normalize_bell_sound("   "), None);
        assert_eq!(normalize_bell_sound("none"), None);
        assert_eq!(normalize_bell_sound("NONE"), None);
        assert_eq!(normalize_bell_sound("default"), None);
        assert_eq!(normalize_bell_sound(" Default "), None);
        assert_eq!(
            normalize_bell_sound("  /tmp/custom-bell.oga  "),
            Some("/tmp/custom-bell.oga".to_string())
        );
    }

    #[test]
    fn test_bell_config_toml_roundtrip() {
        let mut cfg = default_config();
        assert!(cfg.audible_bell());
        assert!(cfg.visible_bell());
        assert!(cfg.bell_notification());
        assert!(cfg.urgent_bell());
        assert!(!cfg.bell_notify_only_when_unfocused());
        assert_eq!(cfg.bell_sound(), None);

        cfg.window.audible_bell = Some(false);
        cfg.window.visible_bell = Some(false);
        cfg.window.bell_notification = Some(false);
        cfg.window.urgent_bell = Some(false);
        cfg.window.bell_notify_only_when_unfocused = Some(true);
        cfg.window.bell_sound = Some("/usr/share/sounds/freedesktop/stereo/bell.oga".to_string());

        let toml_str = toml::to_string_pretty(&cfg).expect("serialize config");
        let (reloaded, diags) = load_from_str(&toml_str);
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");

        assert!(!reloaded.audible_bell());
        assert!(!reloaded.visible_bell());
        assert!(!reloaded.bell_notification());
        assert!(!reloaded.urgent_bell());
        assert!(reloaded.bell_notify_only_when_unfocused());
        assert_eq!(
            reloaded.bell_sound(),
            Some("/usr/share/sounds/freedesktop/stereo/bell.oga")
        );
    }

    #[test]
    fn test_menu_header_navigation_helpers() {
        let items = vec![
            menu_header("Tabs"),
            "Tab Bar Visibility".to_string(),
            "Tab Bar Height".to_string(),
            menu_header("Panes"),
            "Panes / Splits Enabled".to_string(),
            "<- Return".to_string(),
        ];

        assert_eq!(header_title(&items[0]), Some("Tabs"));
        assert_eq!(header_title(&items[1]), None);
        assert_eq!(first_selectable(&items, 0), 1);
        assert_eq!(first_selectable(&items, 3), 4);
        assert_eq!(next_selectable(&items, 2), Some(4));
        assert_eq!(prev_selectable(&items, 4), Some(2));
        assert_eq!(prev_selectable(&items, 1), None);
        assert_eq!(last_selectable(&items), 5);
        assert_eq!(selectable_by_digit(&items, 0), Some(1));
        assert_eq!(selectable_by_digit(&items, 2), Some(4));
        assert_eq!(selectable_by_digit(&items, 4), None);
    }
}
