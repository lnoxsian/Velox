use crate::screen::cell::Color;
use crate::terminal::terminal::Terminal;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static NOTIFY_RATE_LIMIT: Mutex<Option<(Instant, u32)>> = Mutex::new(None);
static ACTIVE_NOTIFY_WAITERS: AtomicUsize = AtomicUsize::new(0);
const MAX_NOTIFY_WAITERS: usize = 8;
const NOTIFY_SEND_TIMEOUT: Duration = Duration::from_secs(5);

struct NotifyWaiterGuard;
impl Drop for NotifyWaiterGuard {
    fn drop(&mut self) {
        ACTIVE_NOTIFY_WAITERS.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) fn wait_child_with_timeout(child: &mut std::process::Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            Err(_) => return false,
        }
    }
}

pub fn handle_osc(params: &[&[u8]], terminal: &mut Terminal) {
    if params.is_empty() {
        return;
    }

    let cmd = match std::str::from_utf8(params[0]) {
        Ok(c) => c.trim(),
        Err(_) => return,
    };

    match cmd {
        // OSC 0 / OSC 2: Set window title
        "0" | "2" => {
            if params.len() >= 2
                && let Ok(title) = std::str::from_utf8(params[1])
                && terminal.osc_title.as_deref() != Some(title)
            {
                if let Some(existing) = terminal.osc_title.as_mut() {
                    existing.clear();
                    existing.push_str(title);
                } else {
                    terminal.osc_title = Some(title.to_string());
                }
            }
        }

        // OSC 4: Query or set ANSI/256 palette colors
        // Format: OSC 4 ; index ; color [; index ; color ...]
        "4" => {
            let mut i = 1;
            let mut modified = false;
            while i + 1 < params.len() {
                let idx_str = std::str::from_utf8(params[i]).unwrap_or("").trim();
                let color_str = std::str::from_utf8(params[i + 1]).unwrap_or("").trim();

                if let Ok(idx) = idx_str.parse::<usize>() {
                    if idx < 256 {
                        if color_str == "?" {
                            let c = terminal.theme.get_256_color(idx as u8);
                            let mut buf = [0u8; 64];
                            let len = format_color_query_response(b"4", Some(idx), c, &mut buf);
                            terminal.send_to_shell(&buf[..len]);
                        } else if let Some(c) = parse_color_spec(color_str) {
                            std::sync::Arc::make_mut(&mut terminal.theme.palette_256)[idx] = c;
                            if idx < 16 {
                                terminal.theme.ansi_colors[idx] = c;
                            }
                            modified = true;
                        }
                    }
                }
                i += 2;
            }
            if modified {
                terminal.grid.mark_all_dirty();
                terminal.alt_grid.mark_all_dirty();
            }
        }

        // OSC 10: Query or set default foreground color
        "10" => {
            if params.len() >= 2 {
                let color_str = std::str::from_utf8(params[1]).unwrap_or("").trim();
                if color_str == "?" {
                    let c = terminal.theme.default_fg;
                    let mut buf = [0u8; 64];
                    let len = format_color_query_response(b"10", None, c, &mut buf);
                    terminal.send_to_shell(&buf[..len]);
                } else if let Some(c) = parse_color_spec(color_str) {
                    terminal.theme.default_fg = c;
                    terminal.current_fg = c;
                    terminal.grid.mark_all_dirty();
                    terminal.alt_grid.mark_all_dirty();
                }
            }
        }

        // OSC 11: Query or set default background color
        "11" => {
            if params.len() >= 2 {
                let color_str = std::str::from_utf8(params[1]).unwrap_or("").trim();
                if color_str == "?" {
                    let c = terminal.theme.default_bg;
                    let mut buf = [0u8; 64];
                    let len = format_color_query_response(b"11", None, c, &mut buf);
                    terminal.send_to_shell(&buf[..len]);
                } else if let Some(c) = parse_color_spec(color_str) {
                    terminal.theme.default_bg = c;
                    terminal.grid.default_bg = c;
                    terminal.alt_grid.default_bg = c;
                    terminal.current_bg = c;
                    terminal.grid.mark_all_dirty();
                    terminal.alt_grid.mark_all_dirty();
                }
            }
        }

        // OSC 12: Query or set dynamic cursor color
        "12" => {
            if params.len() >= 2 {
                let color_str = std::str::from_utf8(params[1]).unwrap_or("").trim();
                if color_str == "?" {
                    let c = terminal
                        .theme
                        .cursor_color
                        .unwrap_or(terminal.theme.default_fg);
                    let mut buf = [0u8; 64];
                    let len = format_color_query_response(b"12", None, c, &mut buf);
                    terminal.send_to_shell(&buf[..len]);
                } else if let Some(c) = parse_color_spec(color_str) {
                    terminal.theme.cursor_color = Some(c);
                    terminal.grid.mark_all_dirty();
                    terminal.alt_grid.mark_all_dirty();
                }
            }
        }

        // OSC 104: Reset ANSI/256 palette color(s)
        "104" => {
            if params.len() <= 1 || params[1].is_empty() {
                terminal.theme.ansi_colors = terminal.theme.initial_ansi_colors;
                terminal.theme.palette_256 =
                    std::sync::Arc::clone(&terminal.theme.initial_palette_256);
            } else {
                for param in &params[1..] {
                    if let Ok(idx_str) = std::str::from_utf8(param)
                        && let Ok(idx) = idx_str.trim().parse::<usize>()
                        && idx < 256
                    {
                        std::sync::Arc::make_mut(&mut terminal.theme.palette_256)[idx] =
                            terminal.theme.initial_palette_256[idx];
                        if idx < 16 {
                            terminal.theme.ansi_colors[idx] =
                                terminal.theme.initial_ansi_colors[idx];
                        }
                    }
                }
            }
            terminal.grid.mark_all_dirty();
            terminal.alt_grid.mark_all_dirty();
        }

        // OSC 110: Reset default foreground color
        "110" => {
            let c = terminal.theme.initial_fg;
            terminal.theme.default_fg = c;
            terminal.current_fg = c;
            terminal.grid.mark_all_dirty();
            terminal.alt_grid.mark_all_dirty();
        }

        // OSC 111: Reset default background color
        "111" => {
            let c = terminal.theme.initial_bg;
            terminal.theme.default_bg = c;
            terminal.grid.default_bg = c;
            terminal.alt_grid.default_bg = c;
            terminal.current_bg = c;
            terminal.grid.mark_all_dirty();
            terminal.alt_grid.mark_all_dirty();
        }

        // OSC 112: Reset cursor color
        "112" => {
            terminal.theme.cursor_color = terminal.theme.initial_cursor_color;
            terminal.theme.cursor_text_color = terminal.theme.initial_cursor_text_color;
            terminal.grid.mark_all_dirty();
            terminal.alt_grid.mark_all_dirty();
        }

        // OSC 52: Clipboard read / write
        // Format: OSC 52 ; target ; data
        "52" if params.len() >= 2 => {
            let (target_str, data_bytes) = if params.len() >= 3 {
                (std::str::from_utf8(params[1]).unwrap_or("c"), params[2])
            } else {
                ("c", params[1])
            };

            // Limit data_bytes length to 10 MiB as defense-in-depth (also enforced during ingestion)
            if data_bytes.len() > crate::ansi::parser::MAX_OSC52_DATA_BYTES {
                return;
            }

            let data_str = std::str::from_utf8(data_bytes).unwrap_or("").trim();

            if data_str == "?" {
                // Clipboard query request from shell/app
                let text = if target_str.contains('p') {
                    crate::clipboard::clipboard::primary_selection()
                } else {
                    crate::clipboard::clipboard::paste()
                };
                if text.len() > crate::clipboard::clipboard::MAX_CLIPBOARD_BYTES {
                    return;
                }
                let estimated_b64_len = text.len().div_ceil(3).saturating_mul(4);
                let estimated_resp_len = 6usize
                    .saturating_add(target_str.len())
                    .saturating_add(estimated_b64_len);
                if terminal.outgoing.len().saturating_add(estimated_resp_len)
                    > crate::terminal::terminal::Terminal::MAX_OUTGOING_BYTES
                {
                    return;
                }
                let b64 = crate::clipboard::clipboard::base64_encode(text.as_bytes());
                if !b64.is_empty() || text.is_empty() {
                    terminal.outgoing.reserve(6 + target_str.len() + b64.len());
                    terminal.outgoing.extend_from_slice(b"\x1b]52;");
                    terminal.outgoing.extend_from_slice(target_str.as_bytes());
                    terminal.outgoing.push(b';');
                    terminal.outgoing.extend_from_slice(b64.as_bytes());
                    terminal.outgoing.push(0x07);
                }
            } else {
                // Write decoded data to system clipboard
                if let Some(decoded) = crate::clipboard::clipboard::base64_decode(data_str)
                    && let Ok(text) = String::from_utf8(decoded)
                {
                    crate::clipboard::clipboard::copy(text);
                }
            }
        }

        // OSC 7: Current Working Directory notification
        "7" => {
            if params.len() >= 2 {
                let uri_bytes: std::borrow::Cow<'_, [u8]> = if params.len() == 2 {
                    std::borrow::Cow::Borrowed(params[1])
                } else {
                    std::borrow::Cow::Owned(params[1..].join(&b';'))
                };
                if let Ok(uri) = std::str::from_utf8(&uri_bytes)
                    && let Some(path) = parse_osc7_cwd(uri.trim())
                    && terminal.current_dir.as_deref() != Some(path.as_str())
                {
                    terminal.current_dir = Some(path);
                }
            }
        }

        // OSC 8: Hyperlinks
        "8" => {
            if let Some((id, url)) = crate::hyperlink::osc8::parse(params) {
                let link = if url.is_empty() {
                    None
                } else {
                    Some(std::sync::Arc::new(crate::hyperlink::osc8::Hyperlink {
                        id,
                        url,
                    }))
                };
                terminal.grid.current_hyperlink = link.clone();
                terminal.alt_grid.current_hyperlink = link;
            }
        }

        // OSC 133: Shell Integration / Semantic Prompt Marking (FinalTerm / FTCS)
        "133" if params.len() >= 2 => {
            if terminal.is_alt_screen {
                return;
            }
            let sub_cmd = std::str::from_utf8(params[1]).unwrap_or("").trim();
            let current_anchor = |t: &Terminal| {
                let grid = &t.grid;
                crate::screen::command_block::GridAnchor {
                    abs_row: grid.scrollback.len() + grid.cursor.y,
                    col: grid.cursor.x.min(grid.width),
                }
            };
            match sub_cmd {
                "A" => {
                    let resize_redraw = terminal.apply_resize_prompt_sync_on_osc133_a();
                    let anchor = current_anchor(terminal);
                    terminal.semantic_zone = crate::terminal::terminal::SemanticZone::Prompt;
                    terminal
                        .grid
                        .command_blocks
                        .record_prompt_start(anchor, resize_redraw);
                    terminal.grid.active_prompt_start_abs_row = Some(anchor.abs_row);
                }
                "B" => {
                    let anchor = current_anchor(terminal);
                    terminal.semantic_zone = crate::terminal::terminal::SemanticZone::Input;
                    terminal.grid.command_blocks.record_input_start(anchor);
                }
                "C" => {
                    terminal.disarm_resize_prompt_sync();
                    terminal.grid.active_prompt_start_abs_row = None;
                    let anchor = current_anchor(terminal);
                    terminal.semantic_zone = crate::terminal::terminal::SemanticZone::Output;
                    terminal.grid.command_blocks.record_output_start(anchor);
                }
                "D" => {
                    terminal.disarm_resize_prompt_sync();
                    terminal.grid.active_prompt_start_abs_row = None;
                    let exit_code = if params.len() >= 3 {
                        std::str::from_utf8(params[2])
                            .unwrap_or("")
                            .trim()
                            .parse::<i32>()
                            .ok()
                    } else {
                        None
                    };
                    let anchor = current_anchor(terminal);
                    terminal.last_command_exit_code = exit_code;
                    terminal
                        .grid
                        .command_blocks
                        .record_command_end(anchor, exit_code);
                    terminal.semantic_zone = crate::terminal::terminal::SemanticZone::Prompt;
                }
                _ => {}
            }
        }

        // OSC 9: Desktop Notification (iTerm2 standard: OSC 9 ; <message>)
        // Skip ConEmu progress bar subcommands (OSC 9 ; 4 ; ...) and empty payloads.
        "9" if params.len() >= 2 => {
            let first = std::str::from_utf8(params[1]).unwrap_or("").trim();
            if first != "4" && terminal.can_queue_notification() {
                let raw_body = if params.len() == 2 {
                    std::borrow::Cow::Borrowed(first)
                } else {
                    std::borrow::Cow::Owned(
                        params[1..]
                            .iter()
                            .filter_map(|p| std::str::from_utf8(p).ok())
                            .collect::<Vec<_>>()
                            .join(";"),
                    )
                };
                let trimmed = raw_body.trim();
                if !trimmed.is_empty() {
                    terminal.queue_notification("Velox".to_string(), trimmed.to_string());
                }
            }
        }

        // OSC 777: Desktop Notification (urxvt / foot / kitty standard)
        // Format: OSC 777 ; notify ; <title> ; <message>
        "777" if params.len() >= 4 => {
            let action = std::str::from_utf8(params[1]).unwrap_or("").trim();
            if action == "notify" && terminal.can_queue_notification() {
                let raw_title = std::str::from_utf8(params[2]).unwrap_or("").trim();
                let raw_body = std::str::from_utf8(params[3]).unwrap_or("").trim();
                terminal.queue_notification(raw_title.to_string(), raw_body.to_string());
            }
        }

        _ => {}
    }
}

fn sanitize_notification_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(256)
        .collect()
}

/// Sends a rate-limited, sanitized desktop notification asynchronously via `notify-send`.
pub fn send_desktop_notification(raw_title: &str, raw_body: &str) {
    let allow = if let Ok(mut guard) = NOTIFY_RATE_LIMIT.lock() {
        let now = Instant::now();
        match *guard {
            Some((start, ref mut count)) => {
                if now.duration_since(start) < Duration::from_secs(2) {
                    if *count >= 5 {
                        false
                    } else {
                        *count += 1;
                        true
                    }
                } else {
                    *guard = Some((now, 1));
                    true
                }
            }
            None => {
                *guard = Some((now, 1));
                true
            }
        }
    } else {
        false
    };

    if !allow {
        return;
    }

    if ACTIVE_NOTIFY_WAITERS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
            (c < MAX_NOTIFY_WAITERS).then_some(c + 1)
        })
        .is_err()
    {
        return;
    }

    let title = sanitize_notification_text(raw_title);
    let body = sanitize_notification_text(raw_body);

    if (title.is_empty() && body.is_empty())
        || std::thread::Builder::new()
            .name("velox-notify".to_string())
            .spawn(move || {
                let _guard = NotifyWaiterGuard;
                if let Ok(mut child) = std::process::Command::new("notify-send")
                    .arg("-a")
                    .arg("Velox")
                    .arg("--")
                    .arg(&title)
                    .arg(&body)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    let _ = wait_child_with_timeout(&mut child, NOTIFY_SEND_TIMEOUT);
                }
            })
            .is_err()
    {
        ACTIVE_NOTIFY_WAITERS.fetch_sub(1, Ordering::Release);
    }
}

fn parse_osc7_cwd(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = if let Some(slash_pos) = rest.find('/') {
        &rest[slash_pos..]
    } else {
        rest
    };
    if path.is_empty() {
        None
    } else {
        percent_decode_str(path)
    }
}

fn percent_decode_str(s: &str) -> Option<String> {
    if !s.as_bytes().contains(&b'%') {
        return Some(s.to_string());
    }
    let mut bytes = Vec::with_capacity(s.len());
    let mut chars = s.bytes().peekable();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let h1 = chars.next()?;
            let h2 = chars.next()?;
            let hex_buf = [h1, h2];
            let hex_str = std::str::from_utf8(&hex_buf).ok()?;
            let val = u8::from_str_radix(hex_str, 16).ok()?;
            bytes.push(val);
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).ok()
}

const HEX_TABLE: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn write_hex_byte(byte: u8, out: &mut [u8]) {
    out[0] = HEX_TABLE[(byte >> 4) as usize];
    out[1] = HEX_TABLE[(byte & 0x0f) as usize];
}

#[inline]
fn format_color_query_response(
    osc_prefix: &[u8],
    idx: Option<usize>,
    c: Color,
    out: &mut [u8; 64],
) -> usize {
    out[0] = 0x1b;
    out[1] = b']';
    let mut len = 2;
    out[len..len + osc_prefix.len()].copy_from_slice(osc_prefix);
    len += osc_prefix.len();

    if let Some(i) = idx {
        out[len] = b';';
        len += 1;
        len += crate::ansi::csi::format_u32_into(i as u32, &mut out[len..]);
    }

    out[len..len + 5].copy_from_slice(b";rgb:");
    len += 5;

    write_hex_byte(c.r, &mut out[len..len + 2]);
    write_hex_byte(c.r, &mut out[len + 2..len + 4]);
    out[len + 4] = b'/';
    len += 5;

    write_hex_byte(c.g, &mut out[len..len + 2]);
    write_hex_byte(c.g, &mut out[len + 2..len + 4]);
    out[len + 4] = b'/';
    len += 5;

    write_hex_byte(c.b, &mut out[len..len + 2]);
    write_hex_byte(c.b, &mut out[len + 2..len + 4]);
    len += 4;

    out[len] = 0x1b;
    out[len + 1] = b'\\';
    len += 2;

    len
}

fn parse_color_spec(s: &str) -> Option<Color> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("rgb:") {
        let mut parts = rest.split('/');
        let r_str = parts.next()?;
        let g_str = parts.next()?;
        let b_str = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let parse_channel = |c_str: &str| -> Option<u8> {
            if !c_str.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            if c_str.len() >= 4 {
                u8::from_str_radix(&c_str[0..2], 16).ok()
            } else if c_str.len() == 2 {
                u8::from_str_radix(c_str, 16).ok()
            } else if c_str.len() == 1 {
                u8::from_str_radix(c_str, 16).ok().map(|v| v * 17)
            } else {
                None
            }
        };
        let r = parse_channel(r_str)?;
        let g = parse_channel(g_str)?;
        let b = parse_channel(b_str)?;
        Some(Color { r, g, b })
    } else {
        crate::config::config::parse_hex_color(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_color_spec_rejects_multibyte_utf8_without_panic() {
        assert_eq!(parse_color_spec("#éa"), None);
        assert_eq!(parse_color_spec("#aéaaa"), None);
        assert_eq!(parse_color_spec("rgb:aéa/00/00"), None);
        assert_eq!(parse_color_spec("rgb:00/éa00/00"), None);
        assert_eq!(parse_color_spec("rgb:+1/+2/+3"), None);
        assert_eq!(
            parse_color_spec("rgb:1234/5678/9abc"),
            Some(Color {
                r: 0x12,
                g: 0x56,
                b: 0x9a
            })
        );
    }

    #[test]
    fn test_osc_malformed_utf8_color_sequences_do_not_panic_terminal() {
        let mut term = Terminal::new(80, 24);
        term.feed(b"\x1b]10;#\xc3\xa9a\x07\x1b]11;#a\xc3\xa9aaa\x07\x1b]12;rgb:a\xc3\xa9a/00/00\x07");
    }

    #[test]
    fn test_osc52_query_flood_respects_outgoing_cap() {
        let mut term = Terminal::new(80, 24);
        for _ in 0..32 {
            term.send_to_shell(&vec![b'Z'; 1024 * 1024]);
        }
        assert!(term.outgoing.len() <= crate::terminal::terminal::Terminal::MAX_OUTGOING_BYTES);
    }

    #[test]
    fn test_wait_child_with_timeout_kills_hanging_child() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        assert!(!wait_child_with_timeout(&mut child, Duration::from_millis(60)));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(child.try_wait().unwrap().is_some());

        let mut ok_child = std::process::Command::new("true").spawn().unwrap();
        assert!(wait_child_with_timeout(&mut ok_child, Duration::from_secs(1)));

        let mut fail_child = std::process::Command::new("false").spawn().unwrap();
        assert!(!wait_child_with_timeout(&mut fail_child, Duration::from_secs(1)));
    }
}
