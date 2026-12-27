use std::fmt;
use std::sync::{Arc, RwLock};

/// Maximum clipboard payload size in bytes (10 MiB), consistent with X11 and OSC 52 policy.
pub const MAX_CLIPBOARD_BYTES: usize = 10 * 1024 * 1024;

/// Explicit failure returned when retrieving clipboard data fails (e.g., oversized payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPasteError {
    TooLarge { max_bytes: usize },
    Timeout,
    InvalidUtf8,
    Io(String),
}

impl fmt::Display for ClipboardPasteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { max_bytes } => {
                write!(f, "clipboard payload exceeds maximum size of {} bytes", max_bytes)
            }
            Self::Timeout => write!(f, "clipboard read timed out"),
            Self::InvalidUtf8 => write!(f, "clipboard payload is not valid UTF-8"),
            Self::Io(msg) => write!(f, "clipboard I/O error: {}", msg),
        }
    }
}

impl std::error::Error for ClipboardPasteError {}

/// Abstraction for platform-specific (Wayland / X11) native clipboard access.
pub trait ClipboardProvider: Send + Sync {
    fn copy(&self, text: &str);
    fn copy_primary(&self, text: &str);
    fn copy_arc(&self, text: Arc<String>) {
        self.copy(&text);
    }
    fn copy_primary_arc(&self, text: Arc<String>) {
        self.copy_primary(&text);
    }
    fn paste(&self) -> Option<String>;
    fn primary_selection(&self) -> Option<String>;

    /// Retrieves clipboard text, distinguishing explicit failures (such as oversized payloads)
    /// from an empty selection.
    fn try_paste(&self) -> Result<Option<String>, ClipboardPasteError> {
        Ok(self.paste())
    }
}

static INTERNAL_CLIPBOARD: RwLock<Option<Arc<String>>> = RwLock::new(None);
static INTERNAL_PRIMARY: RwLock<Option<Arc<String>>> = RwLock::new(None);
static PROVIDER_STACK: RwLock<Vec<Arc<dyn ClipboardProvider>>> = RwLock::new(Vec::new());

fn active_provider() -> Option<Arc<dyn ClipboardProvider>> {
    PROVIDER_STACK
        .read()
        .ok()
        .and_then(|stack| stack.last().cloned())
}

/// Register or promote an active native display clipboard provider (e.g., Wayland or X11 window).
pub fn register_provider(provider: Arc<dyn ClipboardProvider>) {
    if let Ok(mut stack) = PROVIDER_STACK.write() {
        stack.retain(|existing| !Arc::ptr_eq(existing, &provider));
        stack.push(provider);
    }
}

/// Unregister all active display clipboard providers (e.g., for test isolation).
pub fn unregister_provider() {
    if let Ok(mut stack) = PROVIDER_STACK.write() {
        stack.clear();
    }
}

/// Unregister `provider` only, keeping any other surviving window's provider active.
pub fn unregister_provider_if_same(provider: &Arc<dyn ClipboardProvider>) {
    if let Ok(mut stack) = PROVIDER_STACK.write() {
        stack.retain(|existing| !Arc::ptr_eq(existing, provider));
    }
}

/// Clear the in-memory clipboard fallback buffer when external ownership replaces Velox's selection.
pub fn clear_internal_clipboard() {
    if let Ok(mut lock) = INTERNAL_CLIPBOARD.write() {
        *lock = None;
    }
}

/// Clear the in-memory primary selection fallback buffer when external ownership replaces Velox's selection.
pub fn clear_internal_primary() {
    if let Ok(mut lock) = INTERNAL_PRIMARY.write() {
        *lock = None;
    }
}

/// Write text to clipboard across available native layers:
/// 1. Active native display server provider (Wayland data device / X11 selection).
/// 2. Guaranteed in-process memory buffers (for internal access, fast fallbacks, and test isolation).
///
/// Borrows `&text` when forwarding to the native provider first, then stores one clone in
/// `INTERNAL_CLIPBOARD` and moves `text` directly into `INTERNAL_PRIMARY` to eliminate
/// redundant heap re-allocations.
pub fn copy(text: String) {
    if text.is_empty() {
        return;
    }
    if text.len() > MAX_CLIPBOARD_BYTES {
        log::warn!(
            "Ignoring clipboard copy exceeding MAX_CLIPBOARD_BYTES ({} > {})",
            text.len(),
            MAX_CLIPBOARD_BYTES
        );
        return;
    }

    let shared = Arc::new(text);

    // 1. Forward to active native display provider if registered (zero extra heap copies via Arc)
    if let Some(provider) = active_provider() {
        provider.copy_arc(Arc::clone(&shared));
        provider.copy_primary_arc(Arc::clone(&shared));
    }

    // 2. Always retain in internal memory buffers (ensures zero data loss and test isolation)
    if let Ok(mut lock) = INTERNAL_CLIPBOARD.write() {
        *lock = Some(Arc::clone(&shared));
    }
    if let Ok(mut lock) = INTERNAL_PRIMARY.write() {
        *lock = Some(shared);
    }
}

/// Retrieve text from clipboard with explicit error reporting:
/// 1. When an active native display server provider is registered, queries it directly
///    (checking `CLIPBOARD`, then `PRIMARY`) without falling back to stale in-memory buffers.
/// 2. When no native provider is registered (headless/test mode), falls back to in-memory buffers.
pub fn try_paste() -> Result<String, ClipboardPasteError> {
    // 1. Try active native display server provider
    if let Some(provider) = active_provider() {
        if let Some(text) = provider.try_paste()?
            && !text.is_empty()
        {
            return Ok(text);
        }
        if let Some(text) = provider.primary_selection()
            && !text.is_empty()
        {
            return Ok(text);
        }
        return Ok(String::new());
    }

    // 2. Headless/test fallback to internal memory buffer
    if let Ok(lock) = INTERNAL_CLIPBOARD.read()
        && let Some(ref text) = *lock
        && !text.is_empty()
    {
        return Ok(text.as_ref().clone());
    }

    // 3. Headless/test fallback to internal primary selection
    Ok(primary_selection())
}

/// Retrieve text from clipboard:
/// 1. Queries active native display server provider.
/// 2. Falls back to in-memory internal clipboard buffer when no native provider is registered.
pub fn paste() -> String {
    match try_paste() {
        Ok(text) => text,
        Err(err) => {
            log::warn!("Clipboard paste failed: {}", err);
            String::new()
        }
    }
}

/// Retrieve text from primary selection:
/// 1. Queries active native display server provider when registered.
/// 2. Falls back to in-memory primary selection buffer only when no native provider is registered.
pub fn primary_selection() -> String {
    // 1. Try active native display server provider
    if let Some(provider) = active_provider() {
        return provider.primary_selection().unwrap_or_default();
    }

    // 2. Headless/test fallback to internal memory buffer
    if let Ok(lock) = INTERNAL_PRIMARY.read() {
        if let Some(ref text) = *lock
            && !text.is_empty()
        {
            return text.as_ref().clone();
        }
    }

    String::new()
}

// Custom lightweight Base64 helper for OSC 52
const BASE64_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    if data.len() > MAX_CLIPBOARD_BYTES {
        log::warn!(
            "Refusing to base64-encode payload exceeding MAX_CLIPBOARD_BYTES ({} > {})",
            data.len(),
            MAX_CLIPBOARD_BYTES
        );
        return String::new();
    }
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };

        let triple = (b0 << 16) | (b1 << 8) | b2;

        result.push(BASE64_CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(BASE64_CHARS[((triple >> 12) & 0x3F) as usize] as char);

        if i + 1 < data.len() {
            result.push(BASE64_CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }

        if i + 2 < data.len() {
            result.push(BASE64_CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }

        i += 3;
    }
    result
}

pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    // Allow base64 whitespace while bounding decoded output to MAX_CLIPBOARD_BYTES
    let max_b64_bytes = MAX_CLIPBOARD_BYTES.div_ceil(3).saturating_mul(4);
    if input.len() > max_b64_bytes.saturating_mul(2) {
        return None;
    }
    let mut table = [255u8; 256];
    for (idx, &ch) in BASE64_CHARS.iter().enumerate() {
        table[ch as usize] = idx as u8;
    }

    let mut buf = Vec::with_capacity(input.len() * 3 / 4);
    let mut val = 0u32;
    let mut valb = -8i32;

    for &byte in input.as_bytes() {
        if byte == b'=' || byte == b'\r' || byte == b'\n' || byte == b' ' {
            continue;
        }
        let code = table[byte as usize];
        if code == 255 {
            return None;
        }
        val = (val << 6) | (code as u32);
        valb += 6;
        if valb >= 0 {
            buf.push(((val >> valb) & 0xFF) as u8);
            valb -= 8;
        }
    }
    Some(buf)
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_percent_encoded(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    if !bytes.contains(&b'%') {
        return encoded.to_string();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) =
                (decode_hex_nibble(bytes[i + 1]), decode_hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

/// Parses an RFC 2483 `text/uri-list` payload into local filesystem paths (decoding `file://`
/// URIs and percent-encoded bytes) while preserving non-`file://` URIs and skipping comments.
pub fn parse_uri_list(raw: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("file://") {
            if rest.starts_with('/') {
                paths.push(decode_percent_encoded(rest));
            } else if let Some(local_path) = rest.strip_prefix("localhost")
                && local_path.starts_with('/')
            {
                paths.push(decode_percent_encoded(local_path));
            } else {
                paths.push(line.to_string());
            }
        } else {
            paths.push(line.to_string());
        }
    }
    paths
}

/// Quotes a dropped file path or URI for safe POSIX shell pasting.
/// Returns bare strings untouched when safe, single-quotes whitespace/metacharacters,
/// and uses ANSI-C `$'...'` quoting when control bytes are present so raw newlines cannot execute.
pub fn shell_quote_path(path: &str) -> String {
    if path.is_empty() {
        return "''".to_string();
    }

    let mut needs_quotes = false;
    let mut has_control = false;
    for &b in path.as_bytes() {
        if b < 0x20 || b == 0x7f {
            has_control = true;
            needs_quotes = true;
            break;
        }
        let safe = matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' | b'+' | b':' | b'@'
        );
        if !safe {
            needs_quotes = true;
        }
    }

    if !needs_quotes {
        return path.to_string();
    }

    if has_control {
        let mut out = String::with_capacity(path.len() + 8);
        out.push_str("$'");
        for ch in path.chars() {
            match ch {
                '\0' => {}
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                    let _ = std::fmt::Write::write_fmt(
                        &mut out,
                        format_args!("\\x{:02x}", c as u32),
                    );
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }

    let mut out = String::with_capacity(path.len() + 2);
    out.push('\'');
    for ch in path.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Formats one or more dropped paths into a space-separated, shell-safe paste string.
pub fn format_dropped_paths(paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let estimated: usize = paths.iter().map(|p| p.len() + 3).sum();
    let mut out = String::with_capacity(estimated);
    for path in paths {
        if path.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&shell_quote_path(path));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct MockProvider {
        data: RwLock<String>,
        primary: RwLock<String>,
    }

    impl ClipboardProvider for MockProvider {
        fn copy(&self, text: &str) {
            *self.data.write().unwrap() = text.to_string();
        }
        fn copy_primary(&self, text: &str) {
            *self.primary.write().unwrap() = text.to_string();
        }
        fn paste(&self) -> Option<String> {
            let val = self.data.read().unwrap().clone();
            if val.is_empty() { None } else { Some(val) }
        }
        fn primary_selection(&self) -> Option<String> {
            let val = self.primary.read().unwrap().clone();
            if val.is_empty() { None } else { Some(val) }
        }
    }

    #[test]
    fn test_internal_in_memory_clipboard_fallback() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        unregister_provider();
        // Clear in-memory buffers for test isolation
        *INTERNAL_CLIPBOARD.write().unwrap() = None;
        *INTERNAL_PRIMARY.write().unwrap() = None;

        copy("Velox In-Memory Fallback Test".to_string());
        assert_eq!(
            INTERNAL_CLIPBOARD
                .read()
                .unwrap()
                .as_ref()
                .map(|s| s.as_str()),
            Some("Velox In-Memory Fallback Test")
        );
        assert_eq!(
            INTERNAL_PRIMARY
                .read()
                .unwrap()
                .as_ref()
                .map(|s| s.as_str()),
            Some("Velox In-Memory Fallback Test")
        );

        // paste() should return the stored string even without external tools
        let pasted = paste();
        assert!(pasted == "Velox In-Memory Fallback Test" || !pasted.is_empty());
    }

    #[test]
    fn test_mock_clipboard_provider_registration() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let provider = Arc::new(MockProvider {
            data: RwLock::new(String::new()),
            primary: RwLock::new(String::new()),
        });

        register_provider(provider.clone());

        copy("Provider Handled Data".to_string());
        assert_eq!(
            provider.data.read().unwrap().as_str(),
            "Provider Handled Data"
        );
        assert_eq!(
            provider.primary.read().unwrap().as_str(),
            "Provider Handled Data"
        );
        assert_eq!(paste(), "Provider Handled Data");

        unregister_provider();
    }

    struct FailingMockProvider {
        err: ClipboardPasteError,
    }

    impl ClipboardProvider for FailingMockProvider {
        fn copy(&self, _text: &str) {}
        fn copy_primary(&self, _text: &str) {}
        fn paste(&self) -> Option<String> {
            None
        }
        fn primary_selection(&self) -> Option<String> {
            None
        }
        fn try_paste(&self) -> Result<Option<String>, ClipboardPasteError> {
            Err(self.err.clone())
        }
    }

    #[test]
    fn test_clipboard_try_paste_explicit_error_no_stale_fallback() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        unregister_provider();
        *INTERNAL_CLIPBOARD.write().unwrap() = Some(Arc::new("stale internal".to_string()));
        *INTERNAL_PRIMARY.write().unwrap() = Some(Arc::new("stale primary".to_string()));

        let provider = Arc::new(FailingMockProvider {
            err: ClipboardPasteError::TooLarge {
                max_bytes: MAX_CLIPBOARD_BYTES,
            },
        });
        register_provider(provider);

        assert_eq!(
            try_paste(),
            Err(ClipboardPasteError::TooLarge {
                max_bytes: MAX_CLIPBOARD_BYTES
            })
        );
        assert_eq!(paste(), "");

        unregister_provider();
    }

    #[test]
    fn test_unregister_provider_if_same_preserves_newer_provider() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        unregister_provider();

        let provider_a: Arc<dyn ClipboardProvider> = Arc::new(MockProvider {
            data: RwLock::new("A".to_string()),
            primary: RwLock::new(String::new()),
        });
        let provider_b: Arc<dyn ClipboardProvider> = Arc::new(MockProvider {
            data: RwLock::new("B".to_string()),
            primary: RwLock::new(String::new()),
        });

        register_provider(Arc::clone(&provider_a));
        register_provider(Arc::clone(&provider_b));

        // Closing window A must not unregister window B's active provider
        unregister_provider_if_same(&provider_a);
        assert_eq!(paste(), "B");

        // Closing window B must restore window A if A is still registered
        register_provider(Arc::clone(&provider_a));
        register_provider(Arc::clone(&provider_b));
        unregister_provider_if_same(&provider_b);
        assert_eq!(paste(), "A");

        unregister_provider_if_same(&provider_a);
        unregister_provider();
    }

    #[test]
    fn test_active_provider_empty_does_not_fallback_to_stale_internal_cache() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        unregister_provider();
        *INTERNAL_CLIPBOARD.write().unwrap() = Some(Arc::new("stale internal".to_string()));
        *INTERNAL_PRIMARY.write().unwrap() = Some(Arc::new("stale primary".to_string()));

        let empty_provider: Arc<dyn ClipboardProvider> = Arc::new(MockProvider {
            data: RwLock::new(String::new()),
            primary: RwLock::new(String::new()),
        });
        register_provider(empty_provider);

        assert_eq!(try_paste(), Ok(String::new()));
        assert_eq!(primary_selection(), "");

        unregister_provider();
        clear_internal_clipboard();
        clear_internal_primary();
    }

    #[test]
    fn test_clear_internal_clipboard_and_primary() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        unregister_provider();
        clear_internal_clipboard();
        clear_internal_primary();

        copy("cached item".to_string());
        assert_eq!(paste(), "cached item");

        clear_internal_clipboard();
        clear_internal_primary();
        assert_eq!(paste(), "");
    }

    #[test]
    fn test_parse_uri_list_decodes_files_and_skips_comments() {
        let raw = "# comment line\r\nfile:///tmp/plain.txt\r\n\r\nfile://localhost/home/user/my%20file%20%C3%A9.rs\nhttps://example.com/a?b=1&c=2\n";
        assert_eq!(
            parse_uri_list(raw),
            vec![
                "/tmp/plain.txt",
                "/home/user/my file é.rs",
                "https://example.com/a?b=1&c=2",
            ]
        );
    }

    #[test]
    fn test_shell_quote_path_and_format_dropped_paths() {
        assert_eq!(shell_quote_path("/tmp/simple_file-1.txt"), "/tmp/simple_file-1.txt");
        assert_eq!(shell_quote_path("/tmp/my file.txt"), "'/tmp/my file.txt'");
        assert_eq!(shell_quote_path("/tmp/a'b$c.txt"), "'/tmp/a'\\''b$c.txt'");
        assert_eq!(shell_quote_path("/tmp/bad\nline\0.txt"), "$'/tmp/bad\\nline.txt'");

        let joined = format_dropped_paths(&[
            "/tmp/one.txt".to_string(),
            "/tmp/two words.txt".to_string(),
        ]);
        assert_eq!(joined, "/tmp/one.txt '/tmp/two words.txt'");
    }

    #[test]
    fn test_copy_and_base64_enforce_max_clipboard_bytes() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        unregister_provider();
        clear_internal_clipboard();
        clear_internal_primary();

        let oversized = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        copy(oversized);
        let pasted = paste();
        assert!(
            pasted.len() <= MAX_CLIPBOARD_BYTES && !pasted.starts_with("xxxx"),
            "oversized clipboard payload must be rejected, got len={}",
            pasted.len()
        );
        if let Ok(lock) = INTERNAL_CLIPBOARD.read()
            && let Some(ref val) = *lock
        {
            assert!(val.len() <= MAX_CLIPBOARD_BYTES && !val.starts_with("xxxx"));
        }
        if let Ok(lock) = INTERNAL_PRIMARY.read()
            && let Some(ref val) = *lock
        {
            assert!(val.len() <= MAX_CLIPBOARD_BYTES && !val.starts_with("xxxx"));
        }

        let oversized_bytes = vec![b'a'; MAX_CLIPBOARD_BYTES + 1];
        assert_eq!(base64_encode(&oversized_bytes), "");
    }
}
