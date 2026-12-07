use std::fmt;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use wayland_client::Connection;
use wayland_client::protocol::wl_data_offer::WlDataOffer;

use crate::clipboard::clipboard::{ClipboardPasteError, ClipboardProvider, MAX_CLIPBOARD_BYTES};

const WAYLAND_CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(150);

/// Error returned while reading clipboard data from a Wayland selection pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardReadError {
    NoOffer,
    UnsupportedMime,
    Empty,
    TooLarge { max_bytes: usize },
    Timeout,
    InvalidUtf8,
    Io(String),
}

impl fmt::Display for ClipboardReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoOffer => write!(f, "no active Wayland clipboard offer"),
            Self::UnsupportedMime => write!(f, "no supported text MIME type in Wayland offer"),
            Self::Empty => write!(f, "Wayland clipboard offer produced 0 bytes"),
            Self::TooLarge { max_bytes } => {
                write!(
                    f,
                    "Wayland clipboard payload exceeds maximum size of {} bytes",
                    max_bytes
                )
            }
            Self::Timeout => write!(f, "Wayland clipboard pipe read timed out"),
            Self::InvalidUtf8 => write!(f, "Wayland clipboard payload is not valid UTF-8"),
            Self::Io(msg) => write!(f, "Wayland clipboard I/O error: {}", msg),
        }
    }
}

impl std::error::Error for ClipboardReadError {}

fn create_nonblocking_pipe() -> Result<(OwnedFd, OwnedFd), ClipboardReadError> {
    let mut fds = [-1i32; 2];
    let res = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if res != 0 {
        return Err(ClipboardReadError::Io(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    // Safety: pipe2 succeeded and returned two valid owned file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn read_pipe_bounded(
    read_fd: OwnedFd,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, ClipboardReadError> {
    let mut pollfd = libc::pollfd {
        fd: read_fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    let deadline = Instant::now() + timeout;
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(ClipboardReadError::Timeout);
        }
        let remaining_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, libc::c_int::MAX as u128) as libc::c_int;

        pollfd.revents = 0;
        let ret = unsafe { libc::poll(&mut pollfd, 1, remaining_ms) };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(ClipboardReadError::Io(err.to_string()));
        }
        if ret == 0 {
            return Err(ClipboardReadError::Timeout);
        }

        if (pollfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut eof = false;
            loop {
                // Read at most up to max_bytes + 1 total bytes so overflow is detected without
                // silent truncation or unbounded buffering.
                let remaining_limit = max_bytes.saturating_add(1).saturating_sub(data.len());
                if remaining_limit == 0 {
                    return Err(ClipboardReadError::TooLarge { max_bytes });
                }
                let to_read = buf.len().min(remaining_limit);
                let bytes_read = unsafe {
                    libc::read(
                        read_fd.as_raw_fd(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        to_read,
                    )
                };
                if bytes_read > 0 {
                    let n = bytes_read as usize;
                    if data.len().saturating_add(n) > max_bytes {
                        return Err(ClipboardReadError::TooLarge { max_bytes });
                    }
                    if data.capacity() < data.len() + n {
                        let target_cap = (data.len().max(8192).saturating_mul(2))
                            .min(max_bytes)
                            .max(data.len() + n);
                        data.reserve_exact(target_cap - data.len());
                    }
                    data.extend_from_slice(&buf[..n]);
                } else if bytes_read == 0 {
                    eof = true;
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    match err.kind() {
                        std::io::ErrorKind::WouldBlock => break,
                        std::io::ErrorKind::Interrupted => continue,
                        _ => return Err(ClipboardReadError::Io(err.to_string())),
                    }
                }
            }
            if eof {
                break;
            }
        } else {
            return Err(ClipboardReadError::Io(format!(
                "unexpected poll revents: 0x{:x}",
                pollfd.revents
            )));
        }
    }

    Ok(data)
}

fn read_clipboard_utf8(
    read_fd: OwnedFd,
    max_bytes: usize,
    timeout: Duration,
) -> Result<String, ClipboardReadError> {
    let data = read_pipe_bounded(read_fd, max_bytes, timeout)?;
    if data.is_empty() {
        return Err(ClipboardReadError::Empty);
    }
    String::from_utf8(data).map_err(|_| ClipboardReadError::InvalidUtf8)
}

fn resolve_offer_paste(
    offer_res: Result<String, ClipboardReadError>,
    clipboard_text: &RwLock<Arc<String>>,
) -> Result<Option<String>, ClipboardPasteError> {
    match offer_res {
        Ok(text) if !text.is_empty() => Ok(Some(text)),
        Err(ClipboardReadError::TooLarge { max_bytes }) => {
            Err(ClipboardPasteError::TooLarge { max_bytes })
        }
        Err(ClipboardReadError::InvalidUtf8) => Err(ClipboardPasteError::InvalidUtf8),
        Ok(_)
        | Err(
            ClipboardReadError::NoOffer
            | ClipboardReadError::UnsupportedMime
            | ClipboardReadError::Empty
            | ClipboardReadError::Timeout
            | ClipboardReadError::Io(_),
        ) => {
            let cached = clipboard_text
                .read()
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| s.as_ref().clone());
            Ok(cached)
        }
    }
}

/// Writes `text` to a Wayland selection pipe fd without ever blocking the main UI thread.
/// Attempts non-blocking writes first so small payloads finish inline in one syscall; if the
/// OS pipe buffer fills (`WouldBlock`), spawns a background thread to drain the remainder.
pub fn write_selection_pipe_nonblocking(fd: OwnedFd, text: Arc<String>) {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return;
    }

    let raw_fd = fd.as_raw_fd();
    let prev_flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL, 0) };
    if prev_flags >= 0 {
        unsafe {
            libc::fcntl(raw_fd, libc::F_SETFL, prev_flags | libc::O_NONBLOCK);
        }
    }

    let mut file = std::fs::File::from(fd);
    let mut offset = 0usize;
    let mut need_async = false;

    while offset < bytes.len() {
        match file.write(&bytes[offset..]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                need_async = true;
                break;
            }
            Err(_) => break,
        }
    }

    if need_async && offset < bytes.len() {
        if prev_flags >= 0 {
            let raw = file.as_raw_fd();
            unsafe {
                libc::fcntl(raw, libc::F_SETFL, prev_flags & !libc::O_NONBLOCK);
            }
        }
        let _ = std::thread::Builder::new()
            .name("velox-wl-clip".to_string())
            .spawn(move || {
                let _ = file.write_all(&text.as_bytes()[offset..]);
            });
    }
}

pub struct WaylandClipboardProvider {
    pub clipboard_text: Arc<RwLock<Arc<String>>>,
    pub primary_text: Arc<RwLock<Arc<String>>>,
    pub copy_pending_requests: Arc<AtomicBool>,
    pub conn: Connection,
    pub active_offer: Arc<RwLock<Option<WlDataOffer>>>,
    pub active_mime_types: Arc<RwLock<Vec<String>>>,
}

impl WaylandClipboardProvider {
    pub fn new(
        clipboard_text: Arc<RwLock<Arc<String>>>,
        primary_text: Arc<RwLock<Arc<String>>>,
        copy_pending_requests: Arc<AtomicBool>,
        conn: Connection,
        active_offer: Arc<RwLock<Option<WlDataOffer>>>,
        active_mime_types: Arc<RwLock<Vec<String>>>,
    ) -> Self {
        Self {
            clipboard_text,
            primary_text,
            copy_pending_requests,
            conn,
            active_offer,
            active_mime_types,
        }
    }

    pub fn read_from_offer(&self) -> Result<String, ClipboardReadError> {
        let offer = self
            .active_offer
            .read()
            .ok()
            .and_then(|lock| lock.clone())
            .ok_or(ClipboardReadError::NoOffer)?;
        let chosen_mime = {
            let lock = self
                .active_mime_types
                .read()
                .map_err(|_| ClipboardReadError::UnsupportedMime)?;
            lock.iter()
                .find(|m| {
                    m.eq_ignore_ascii_case("text/plain;charset=utf-8")
                        || m.eq_ignore_ascii_case("text/plain")
                        || m.eq_ignore_ascii_case("utf8_string")
                        || m.eq_ignore_ascii_case("string")
                        || m.eq_ignore_ascii_case("text")
                })
                .cloned()
                .ok_or(ClipboardReadError::UnsupportedMime)?
        };

        let (read_fd, write_fd) = create_nonblocking_pipe()?;
        offer.receive(chosen_mime, write_fd.as_fd());
        drop(write_fd);
        let _ = self.conn.flush();

        read_clipboard_utf8(read_fd, MAX_CLIPBOARD_BYTES, WAYLAND_CLIPBOARD_TIMEOUT)
    }
}

impl ClipboardProvider for WaylandClipboardProvider {
    fn copy(&self, text: &str) {
        self.copy_arc(Arc::new(text.to_string()));
    }

    fn copy_primary(&self, text: &str) {
        self.copy_primary_arc(Arc::new(text.to_string()));
    }

    fn copy_arc(&self, text: Arc<String>) {
        if let Ok(mut lock) = self.clipboard_text.write() {
            *lock = text;
        }
        self.copy_pending_requests.store(true, Ordering::Release);
        let _ = self.conn.flush();
    }

    fn copy_primary_arc(&self, text: Arc<String>) {
        if let Ok(mut lock) = self.primary_text.write() {
            *lock = text;
        }
    }

    fn try_paste(&self) -> Result<Option<String>, ClipboardPasteError> {
        resolve_offer_paste(self.read_from_offer(), &self.clipboard_text)
    }

    fn paste(&self) -> Option<String> {
        match self.try_paste() {
            Ok(opt) => opt,
            Err(err) => {
                log::warn!("Wayland clipboard paste failed: {}", err);
                None
            }
        }
    }

    fn primary_selection(&self) -> Option<String> {
        let cached = self.primary_text.read().ok()?;
        if !cached.is_empty() {
            Some(cached.as_ref().clone())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Write};

    fn write_all_nonblocking(file: &mut std::fs::File, mut data: &[u8]) {
        while !data.is_empty() {
            match file.write(data) {
                Ok(0) => panic!("unexpected EOF while writing to pipe"),
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("unexpected write error: {}", e),
            }
        }
    }

    #[test]
    fn test_wayland_pipe_read_normal_multibyte_utf8() {
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let expected = "Velox Wayland 🦀 clipboard\n".repeat(1500);
        let payload = expected.clone();

        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write_fd);
            write_all_nonblocking(&mut file, payload.as_bytes());
        });

        let result = read_clipboard_utf8(read_fd, MAX_CLIPBOARD_BYTES, Duration::from_secs(1));
        writer.join().unwrap();
        assert_eq!(result, Ok(expected));
    }

    #[test]
    fn test_wayland_pipe_read_exact_boundary() {
        // Fast boundary check
        let small_max = 64 * 1024;
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write_fd);
            let chunk = vec![b'A'; small_max];
            write_all_nonblocking(&mut file, &chunk);
        });

        let bytes = read_pipe_bounded(read_fd, small_max, Duration::from_secs(2)).unwrap();
        writer.join().unwrap();
        assert_eq!(bytes.len(), small_max);
        assert!(bytes.capacity() <= small_max);

        // Full product policy boundary (10 MiB)
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write_fd);
            let chunk = vec![b'B'; 64 * 1024];
            let mut remaining = MAX_CLIPBOARD_BYTES;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                write_all_nonblocking(&mut file, &chunk[..n]);
                remaining -= n;
            }
        });

        let text =
            read_clipboard_utf8(read_fd, MAX_CLIPBOARD_BYTES, Duration::from_secs(5)).unwrap();
        writer.join().unwrap();
        assert_eq!(text.len(), MAX_CLIPBOARD_BYTES);
    }

    #[test]
    fn test_wayland_pipe_read_oversized_max_plus_one_and_closes_fd() {
        let max_bytes = 64 * 1024;
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let mut write_file = std::fs::File::from(write_fd);

        // Write exactly max_bytes + 1 in chunks while keeping write end open
        let chunk = vec![b'X'; max_bytes + 1];
        let writer = std::thread::spawn(move || {
            write_all_nonblocking(&mut write_file, &chunk);
            write_file
        });

        let err = read_clipboard_utf8(read_fd, max_bytes, Duration::from_secs(2)).unwrap_err();
        assert_eq!(err, ClipboardReadError::TooLarge { max_bytes });

        // Because read_fd closed on overflow, writing another byte must fail with BrokenPipe
        let mut write_file = writer.join().unwrap();
        let post_err = write_file.write(b"Z").unwrap_err();
        assert_eq!(post_err.kind(), ErrorKind::BrokenPipe);

        // Full 10 MiB + 1 oversized check
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write_fd);
            let chunk = vec![b'C'; 64 * 1024];
            let mut total = 0usize;
            while total < MAX_CLIPBOARD_BYTES + 256 * 1024 {
                match file.write(&chunk) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => return true,
                    Err(e) => panic!("unexpected error: {}", e),
                }
            }
            false
        });

        let err = read_clipboard_utf8(read_fd, MAX_CLIPBOARD_BYTES, Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(
            err,
            ClipboardReadError::TooLarge {
                max_bytes: MAX_CLIPBOARD_BYTES
            }
        );
        let saw_epipe = writer.join().unwrap();
        assert!(
            saw_epipe,
            "writer must observe BrokenPipe once read_fd closes on overflow"
        );
    }

    #[test]
    fn test_wayland_pipe_read_timeout_and_closes_fd() {
        // 1. Stalled pipe with 0 bytes written
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let mut write_file = std::fs::File::from(write_fd);
        let start = Instant::now();
        let err = read_clipboard_utf8(read_fd, 4096, Duration::from_millis(40)).unwrap_err();
        assert_eq!(err, ClipboardReadError::Timeout);
        assert!(start.elapsed() < Duration::from_millis(500));

        // read_fd must be closed on timeout path
        let post_err = write_file.write(b"x").unwrap_err();
        assert_eq!(post_err.kind(), ErrorKind::BrokenPipe);

        // 2. Partial write without EOF must time out rather than returning truncated data
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let mut write_file = std::fs::File::from(write_fd);
        write_file.write_all(b"partial").unwrap();
        let err = read_clipboard_utf8(read_fd, 4096, Duration::from_millis(40)).unwrap_err();
        assert_eq!(err, ClipboardReadError::Timeout);
        let post_err = write_file.write(b"x").unwrap_err();
        assert_eq!(post_err.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn test_wayland_pipe_read_invalid_utf8() {
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        {
            let mut write_file = std::fs::File::from(write_fd);
            write_file.write_all(b"valid prefix \xff\xfe\xfd").unwrap();
        }
        let err = read_clipboard_utf8(read_fd, 4096, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err, ClipboardReadError::InvalidUtf8);
    }

    #[test]
    fn test_wayland_resolve_offer_paste_policy() {
        let cached = RwLock::new(Arc::new("stale local".to_string()));

        assert_eq!(
            resolve_offer_paste(Ok("fresh".to_string()), &cached),
            Ok(Some("fresh".to_string()))
        );
        assert_eq!(
            resolve_offer_paste(
                Err(ClipboardReadError::TooLarge {
                    max_bytes: MAX_CLIPBOARD_BYTES
                }),
                &cached
            ),
            Err(ClipboardPasteError::TooLarge {
                max_bytes: MAX_CLIPBOARD_BYTES
            })
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::InvalidUtf8), &cached),
            Err(ClipboardPasteError::InvalidUtf8)
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::Timeout), &cached),
            Ok(Some("stale local".to_string()))
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::NoOffer), &cached),
            Ok(Some("stale local".to_string()))
        );
    }

    #[test]
    fn test_wayland_write_selection_pipe_nonblocking_exceeds_pipe_buffer() {
        use std::io::Read;
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let payload = Arc::new("A".repeat(512 * 1024));

        // Must return immediately without blocking even though no reader has drained the 64 KiB pipe yet
        let start = Instant::now();
        write_selection_pipe_nonblocking(write_fd, Arc::clone(&payload));
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "write_selection_pipe_nonblocking must never block the main UI thread"
        );

        let mut reader = std::fs::File::from(read_fd);
        let mut received = Vec::with_capacity(payload.len());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut buf = [0u8; 16384];
        while received.len() < payload.len() && Instant::now() < deadline {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("read error: {}", e),
            }
        }
        assert_eq!(received.len(), payload.len());
        assert_eq!(received.as_slice(), payload.as_bytes());
    }
}
