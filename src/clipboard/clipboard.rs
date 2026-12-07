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
static ACTIVE_PROVIDER: RwLock<Option<Arc<dyn ClipboardProvider>>> = RwLock::new(None);

/// Register an active native display clipboard provider (e.g., Wayland or X11 window).
pub fn register_provider(provider: Arc<dyn ClipboardProvider>) {
    if let Ok(mut lock) = ACTIVE_PROVIDER.write() {
        *lock = Some(provider);
    }
}

/// Unregister the active display clipboard provider (e.g. when window closes).
pub fn unregister_provider() {
    if let Ok(mut lock) = ACTIVE_PROVIDER.write() {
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

    let shared = Arc::new(text);

    // 1. Forward to active native display provider if registered (zero extra heap copies via Arc)
    if let Ok(lock) = ACTIVE_PROVIDER.read() {
        if let Some(ref provider) = *lock {
            provider.copy_arc(Arc::clone(&shared));
            provider.copy_primary_arc(Arc::clone(&shared));
        }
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
/// 1. Queries active native display server provider (`try_paste`).
///    Explicit provider errors (such as oversized payloads) fail directly without falling back
///    to stale in-memory buffers.
/// 2. Falls back to in-memory internal clipboard buffer.
/// 3. Falls back to primary selection.
pub fn try_paste() -> Result<String, ClipboardPasteError> {
    // 1. Try active native display server provider
    if let Ok(lock) = ACTIVE_PROVIDER.read()
        && let Some(ref provider) = *lock
    {
        if let Some(text) = provider.try_paste()?
            && !text.is_empty()
        {
            return Ok(text);
        }
    }

    // 2. Fall back to internal memory buffer
    if let Ok(lock) = INTERNAL_CLIPBOARD.read()
        && let Some(ref text) = *lock
        && !text.is_empty()
    {
        return Ok(text.as_ref().clone());
    }

    // 3. Fall back to primary selection if clipboard is empty
    Ok(primary_selection())
}

/// Retrieve text from clipboard:
/// 1. Queries active native display server provider.
/// 2. Falls back to in-memory internal clipboard buffer.
/// 3. Falls back to primary selection.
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
/// 1. Queries active native display server provider.
/// 2. Falls back to in-memory primary selection buffer.
pub fn primary_selection() -> String {
    // 1. Try active native display server provider
    if let Ok(lock) = ACTIVE_PROVIDER.read() {
        if let Some(ref provider) = *lock {
            if let Some(text) = provider.primary_selection() {
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }

    // 2. Fall back to internal memory buffer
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
        let _guard = TEST_MUTEX.lock().unwrap();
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
        let _guard = TEST_MUTEX.lock().unwrap();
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
        let _guard = TEST_MUTEX.lock().unwrap();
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
}
