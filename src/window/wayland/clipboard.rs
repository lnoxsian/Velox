use std::fmt;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use wayland_client::Connection;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::clipboard::clipboard::{ClipboardPasteError, ClipboardProvider, MAX_CLIPBOARD_BYTES};

/// Selections currently offered by any Velox window in this process.
static OWN_SELECTIONS: RwLock<Vec<(u64, Arc<String>)>> = RwLock::new(Vec::new());

/// Text offered through one `wl_data_source` / primary selection source.
///
/// Each source also offers a private marker MIME type. Compositors re-announce the current selection
/// on every keyboard focus change, so the marker is what tells our own text apart from another
/// client's. Reading our own offer through its pipe would deadlock: the thread waiting for the data
/// is the one that has to write it. All windows of the process share that thread, so the registry is
/// process-wide.
pub struct OwnSelection {
    id: u64,
    pub text: Arc<String>,
}

/// Who provides an offered selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferOwner {
    /// A live selection of this process, with its text.
    Own(Arc<String>),
    /// A selection of this process that has since been replaced or withdrawn.
    OwnStale,
    Foreign,
}

fn own_marker_prefix() -> &'static str {
    static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PREFIX.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        // `RandomState` is randomly seeded, which keeps markers of different processes apart.
        let nonce = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        format!("application/x-velox-selection-{nonce:016x}-")
    })
}

impl OwnSelection {
    pub fn new(text: Arc<String>) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        OWN_SELECTIONS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, Arc::clone(&text)));
        Self { id, text }
    }

    pub fn marker_mime(&self) -> String {
        format!("{}{}", own_marker_prefix(), self.id)
    }

    /// Withdraws the selection, so a marker copied by a clipboard manager no longer resolves to it.
    pub fn revoke(&self) {
        OWN_SELECTIONS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| *id != self.id);
    }
}

impl Drop for OwnSelection {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// Identifies who provides the selection offered with `mimes`.
pub fn offer_owner(mimes: &[String]) -> OfferOwner {
    let Some(id) = mimes
        .iter()
        .find_map(|m| m.strip_prefix(own_marker_prefix()))
    else {
        return OfferOwner::Foreign;
    };
    OWN_SELECTIONS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(own, _)| id.parse() == Ok(*own))
        .map_or(OfferOwner::OwnStale, |(_, text)| {
            OfferOwner::Own(Arc::clone(text))
        })
}

const WAYLAND_CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(500);
const WAYLAND_CLIPBOARD_MAX_DURATION: Duration = Duration::from_secs(3);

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

pub(crate) fn create_nonblocking_pipe() -> Result<(OwnedFd, OwnedFd), ClipboardReadError> {
    let mut fds = [-1i32; 2];
    let res = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if res != 0 {
        return Err(ClipboardReadError::Io(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    // Safety: pipe2 succeeded and returned two valid owned file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    // Only the read end is non-blocking; the write end passed to external Wayland clients
    // must remain blocking so synchronous writers exceeding the 64 KiB pipe buffer do not fail with EAGAIN.
    let flags = unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL, 0) };
    if flags < 0 || unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(ClipboardReadError::Io(
            std::io::Error::last_os_error().to_string(),
        ));
    }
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

    let start = Instant::now();
    let hard_deadline = start + WAYLAND_CLIPBOARD_MAX_DURATION.max(timeout);
    let mut idle_deadline = start + timeout;
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];

    loop {
        let now = Instant::now();
        let deadline = idle_deadline.min(hard_deadline);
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
            let mut made_progress = false;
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
                    made_progress = true;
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
            if made_progress {
                idle_deadline = Instant::now() + timeout;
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

fn is_utf8_plain_mime(mime: &str) -> bool {
    let normalized: String = mime
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    normalized == "text/plain;charset=utf-8" || normalized == "text/plain;charset=utf8"
}

/// Orders offered Wayland text MIME types by preference: UTF-8 variants first, then plain/legacy text.
pub fn preferred_offer_mimes(offered: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    let mut push_matching = |pred: fn(&str) -> bool| {
        for mime in offered {
            if pred(mime) && !result.iter().any(|existing: &String| existing == mime) {
                result.push(mime.clone());
            }
        }
    };

    push_matching(is_utf8_plain_mime);
    push_matching(|m| m.eq_ignore_ascii_case("utf8_string"));
    push_matching(|m| m.eq_ignore_ascii_case("text/plain"));
    push_matching(|m| m.eq_ignore_ascii_case("string"));
    push_matching(|m| m.eq_ignore_ascii_case("text"));
    result
}

/// Selects the highest-priority MIME type for a Wayland drag-and-drop offer,
/// preferring `text/uri-list` for file drops before falling back to plain text.
pub fn preferred_dnd_mime(offered: &[String]) -> Option<String> {
    for mime in offered {
        if mime.eq_ignore_ascii_case("text/uri-list") {
            return Some(mime.clone());
        }
    }
    preferred_offer_mimes(offered).into_iter().next()
}

pub(crate) fn decode_offer_bytes(mime: &str, data: Vec<u8>) -> Result<String, ClipboardReadError> {
    if data.is_empty() {
        return Err(ClipboardReadError::Empty);
    }
    match String::from_utf8(data) {
        Ok(text) => Ok(text),
        Err(err) if mime.eq_ignore_ascii_case("string") => {
            // ICCCM STRING is ISO-8859-1; preserve non-ASCII bytes when UTF-8 offers are unavailable.
            Ok(err.into_bytes().into_iter().map(|b| b as char).collect())
        }
        Err(_) => Err(ClipboardReadError::InvalidUtf8),
    }
}

#[cfg(test)]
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

pub(crate) fn read_clipboard_for_mime(
    read_fd: OwnedFd,
    mime: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<String, ClipboardReadError> {
    let data = read_pipe_bounded(read_fd, max_bytes, timeout)?;
    decode_offer_bytes(mime, data)
}

fn resolve_offer_paste(
    offer_res: Result<String, ClipboardReadError>,
) -> Result<Option<String>, ClipboardPasteError> {
    match offer_res {
        Ok(text) if !text.is_empty() => Ok(Some(text)),
        Err(ClipboardReadError::TooLarge { max_bytes }) => {
            Err(ClipboardPasteError::TooLarge { max_bytes })
        }
        Err(ClipboardReadError::InvalidUtf8) => Err(ClipboardPasteError::InvalidUtf8),
        Err(ClipboardReadError::Timeout) => Err(ClipboardPasteError::Timeout),
        Err(ClipboardReadError::Io(msg)) => Err(ClipboardPasteError::Io(msg)),
        Ok(_)
        | Err(
            ClipboardReadError::NoOffer
            | ClipboardReadError::UnsupportedMime
            | ClipboardReadError::Empty,
        ) => Ok(None),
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
        use std::sync::atomic::{AtomicUsize, Ordering};
        const MAX_CLIPBOARD_WRITER_THREADS: usize = 8;
        static ACTIVE_CLIPBOARD_WRITERS: AtomicUsize = AtomicUsize::new(0);

        struct WriterGuard;
        impl Drop for WriterGuard {
            fn drop(&mut self) {
                ACTIVE_CLIPBOARD_WRITERS.fetch_sub(1, Ordering::Release);
            }
        }

        let current = ACTIVE_CLIPBOARD_WRITERS.fetch_add(1, Ordering::AcqRel);
        if current >= MAX_CLIPBOARD_WRITER_THREADS {
            ACTIVE_CLIPBOARD_WRITERS.fetch_sub(1, Ordering::Release);
            log::warn!("Dropping async Wayland clipboard write: writer thread limit reached");
            return;
        }

        let _ = std::thread::Builder::new()
            .name("velox-wl-clip".to_string())
            .spawn(move || {
                let _guard = WriterGuard;
                let data = &text.as_bytes()[offset..];
                let mut written = 0usize;
                let mut pollfd = libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                while written < data.len() {
                    let pret = unsafe { libc::poll(&mut pollfd, 1, 5000) };
                    if pret < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if pret == 0 || (pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        break;
                    }
                    match file.write(&data[written..]) {
                        Ok(0) => break,
                        Ok(n) => written += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                        Err(_) => break,
                    }
                }
            });
    }
}

fn read_offer_candidates_with<F>(
    offered_mimes: &[String],
    timeout: Duration,
    mut receive_fn: F,
) -> Result<String, ClipboardReadError>
where
    F: FnMut(&str, BorrowedFd<'_>),
{
    let candidate_mimes = preferred_offer_mimes(offered_mimes);
    if candidate_mimes.is_empty() {
        return Err(ClipboardReadError::UnsupportedMime);
    }

    let deadline = Instant::now() + timeout;
    let mut last_err = ClipboardReadError::UnsupportedMime;
    for mime in candidate_mimes {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClipboardReadError::Timeout);
        }

        let (read_fd, write_fd) = create_nonblocking_pipe()?;
        receive_fn(&mime, write_fd.as_fd());
        drop(write_fd);

        match read_clipboard_for_mime(read_fd, &mime, MAX_CLIPBOARD_BYTES, remaining) {
            Ok(text) if !text.is_empty() => return Ok(text),
            Ok(_) => last_err = ClipboardReadError::Empty,
            Err(err @ (ClipboardReadError::TooLarge { .. } | ClipboardReadError::Timeout)) => {
                return Err(err);
            }
            Err(err) => last_err = err,
        }
    }

    Err(last_err)
}

pub struct WaylandClipboardProvider {
    pub clipboard_text: Arc<RwLock<Arc<String>>>,
    pub primary_text: Arc<RwLock<Arc<String>>>,
    pub copy_pending_requests: Arc<AtomicBool>,
    pub owns_clipboard: Arc<AtomicBool>,
    pub primary_pending_requests: Arc<AtomicBool>,
    pub owns_primary: Arc<AtomicBool>,
    pub conn: Connection,
    pub active_offer: Arc<RwLock<Option<WlDataOffer>>>,
    pub active_mime_types: Arc<RwLock<Vec<String>>>,
    pub active_primary_offer: Arc<RwLock<Option<ZwpPrimarySelectionOfferV1>>>,
    pub active_primary_mime_types: Arc<RwLock<Vec<String>>>,
}

impl WaylandClipboardProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        clipboard_text: Arc<RwLock<Arc<String>>>,
        primary_text: Arc<RwLock<Arc<String>>>,
        copy_pending_requests: Arc<AtomicBool>,
        owns_clipboard: Arc<AtomicBool>,
        primary_pending_requests: Arc<AtomicBool>,
        owns_primary: Arc<AtomicBool>,
        conn: Connection,
        active_offer: Arc<RwLock<Option<WlDataOffer>>>,
        active_mime_types: Arc<RwLock<Vec<String>>>,
        active_primary_offer: Arc<RwLock<Option<ZwpPrimarySelectionOfferV1>>>,
        active_primary_mime_types: Arc<RwLock<Vec<String>>>,
    ) -> Self {
        Self {
            clipboard_text,
            primary_text,
            copy_pending_requests,
            owns_clipboard,
            primary_pending_requests,
            owns_primary,
            conn,
            active_offer,
            active_mime_types,
            active_primary_offer,
            active_primary_mime_types,
        }
    }

    fn read_offer_candidates<F>(
        &self,
        mime_types: &RwLock<Vec<String>>,
        mut receive_fn: F,
    ) -> Result<String, ClipboardReadError>
    where
        F: FnMut(String, BorrowedFd<'_>),
    {
        let offered = mime_types
            .read()
            .map_err(|_| ClipboardReadError::UnsupportedMime)?
            .clone();
        read_offer_candidates_with(&offered, WAYLAND_CLIPBOARD_TIMEOUT, |mime, fd| {
            receive_fn(mime.to_string(), fd);
            let _ = self.conn.flush();
        })
    }

    pub fn read_from_offer(&self) -> Result<String, ClipboardReadError> {
        let offer = self
            .active_offer
            .read()
            .ok()
            .and_then(|lock| lock.clone())
            .ok_or(ClipboardReadError::NoOffer)?;
        self.read_offer_candidates(&self.active_mime_types, |mime, fd| {
            offer.receive(mime, fd);
        })
    }

    pub fn read_from_primary_offer(&self) -> Result<String, ClipboardReadError> {
        let offer = self
            .active_primary_offer
            .read()
            .ok()
            .and_then(|lock| lock.clone())
            .ok_or(ClipboardReadError::NoOffer)?;
        self.read_offer_candidates(&self.active_primary_mime_types, |mime, fd| {
            offer.receive(mime, fd);
        })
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
        self.primary_pending_requests.store(true, Ordering::Release);
        let _ = self.conn.flush();
    }

    fn try_paste(&self) -> Result<Option<String>, ClipboardPasteError> {
        // Short-circuit self-paste to avoid deadlocking the main thread on our own wl_data_source::Send.
        if self.owns_clipboard.load(Ordering::Acquire)
            || self.copy_pending_requests.load(Ordering::Acquire)
        {
            if let Ok(cached) = self.clipboard_text.read()
                && !cached.is_empty()
            {
                return Ok(Some(cached.as_ref().clone()));
            }
        }
        resolve_offer_paste(self.read_from_offer())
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
        if self.owns_primary.load(Ordering::Acquire)
            || self.primary_pending_requests.load(Ordering::Acquire)
        {
            if let Ok(cached) = self.primary_text.read()
                && !cached.is_empty()
            {
                return Some(cached.as_ref().clone());
            }
        }
        resolve_offer_paste(self.read_from_primary_offer())
            .ok()
            .flatten()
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
    fn test_offer_owner_recognizes_only_live_selections_of_this_process() {
        let own = OwnSelection::new(Arc::new("mine".to_string()));
        let mimes = vec!["text/plain".to_string(), own.marker_mime()];
        assert_eq!(
            offer_owner(&mimes),
            OfferOwner::Own(Arc::new("mine".to_string()))
        );
        // The marker must never be picked as a text format.
        assert_eq!(preferred_offer_mimes(&mimes), vec!["text/plain".to_string()]);
        own.revoke();
        assert_eq!(offer_owner(&mimes), OfferOwner::OwnStale);

        assert_eq!(offer_owner(&["text/plain".to_string()]), OfferOwner::Foreign);
        assert_eq!(
            offer_owner(&["application/x-velox-selection-0-1".to_string()]),
            OfferOwner::Foreign
        );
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
        assert_eq!(
            resolve_offer_paste(Ok("fresh".to_string())),
            Ok(Some("fresh".to_string()))
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::TooLarge {
                max_bytes: MAX_CLIPBOARD_BYTES
            })),
            Err(ClipboardPasteError::TooLarge {
                max_bytes: MAX_CLIPBOARD_BYTES
            })
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::InvalidUtf8)),
            Err(ClipboardPasteError::InvalidUtf8)
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::Timeout)),
            Err(ClipboardPasteError::Timeout)
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::Io("broken pipe".to_string()))),
            Err(ClipboardPasteError::Io("broken pipe".to_string()))
        );
        assert_eq!(
            resolve_offer_paste(Err(ClipboardReadError::NoOffer)),
            Ok(None)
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

    #[test]
    fn test_wayland_create_nonblocking_pipe_leaves_write_end_blocking() {
        let (read_fd, write_fd) = create_nonblocking_pipe().unwrap();
        let read_flags = unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL, 0) };
        let write_flags = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL, 0) };
        assert_ne!(read_flags & libc::O_NONBLOCK, 0, "read end must be O_NONBLOCK");
        assert_eq!(
            write_flags & libc::O_NONBLOCK,
            0,
            "write end must remain blocking for external Wayland clipboard sources"
        );

        // A standard blocking write_all (> 64 KiB pipe buffer) must succeed without WouldBlock
        let expected = "Large Wayland 🦀 payload\n".repeat(10_000);
        let payload = expected.clone();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write_fd);
            file.write_all(payload.as_bytes())
                .expect("blocking write_all must succeed on write_fd");
        });

        let result = read_clipboard_for_mime(
            read_fd,
            "text/plain;charset=utf-8",
            MAX_CLIPBOARD_BYTES,
            Duration::from_secs(2),
        );
        writer.join().unwrap();
        assert_eq!(result, Ok(expected));
    }

    #[test]
    fn test_wayland_preferred_offer_mimes_prioritizes_utf8() {
        let offered = vec![
            "image/png".to_string(),
            "STRING".to_string(),
            "TEXT".to_string(),
            "text/plain".to_string(),
            "text/plain; charset=utf-8".to_string(),
            "UTF8_STRING".to_string(),
        ];
        assert_eq!(
            preferred_offer_mimes(&offered),
            vec![
                "text/plain; charset=utf-8",
                "UTF8_STRING",
                "text/plain",
                "STRING",
                "TEXT",
            ]
        );
    }

    #[test]
    fn test_wayland_decode_offer_bytes_latin1_string_fallback() {
        assert_eq!(
            decode_offer_bytes("STRING", vec![b'c', b'a', b'f', 0xe9]),
            Ok("café".to_string())
        );
        assert_eq!(
            decode_offer_bytes("text/plain;charset=utf-8", vec![0xff, 0xfe]),
            Err(ClipboardReadError::InvalidUtf8)
        );
    }

    #[test]
    fn test_wayland_preferred_dnd_mime_prefers_uri_list() {
        let offered = vec![
            "text/plain;charset=utf-8".to_string(),
            "UTF8_STRING".to_string(),
            "text/uri-list".to_string(),
        ];
        assert_eq!(preferred_dnd_mime(&offered), Some("text/uri-list".to_string()));
        assert_eq!(
            preferred_dnd_mime(&["text/plain".to_string(), "text/plain;charset=utf-8".to_string()]),
            Some("text/plain;charset=utf-8".to_string())
        );
        assert_eq!(preferred_dnd_mime(&["image/png".to_string()]), None);
    }

    #[test]
    fn test_wayland_read_offer_candidates_short_circuits_on_timeout() {
        let offered = vec![
            "text/plain;charset=utf-8".to_string(),
            "text/plain; charset=utf-8".to_string(),
            "UTF8_STRING".to_string(),
            "text/plain".to_string(),
            "STRING".to_string(),
            "TEXT".to_string(),
        ];
        let mut held_writers = Vec::new();
        let mut attempts = 0usize;
        let start = Instant::now();

        let res = read_offer_candidates_with(&offered, Duration::from_millis(40), |_mime, fd| {
            attempts += 1;
            held_writers.push(fd.try_clone_to_owned().unwrap());
        });

        assert_eq!(res, Err(ClipboardReadError::Timeout));
        assert_eq!(
            attempts, 1,
            "timeout on first MIME candidate must abort retries immediately"
        );
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "must not multiply timeout across all offered MIME types"
        );
    }

    #[test]
    fn test_wayland_read_offer_candidates_falls_back_on_empty_and_invalid_utf8() {
        let offered = vec![
            "text/plain;charset=utf-8".to_string(),
            "UTF8_STRING".to_string(),
            "text/plain".to_string(),
        ];
        let mut attempts = 0usize;

        let res = read_offer_candidates_with(&offered, Duration::from_secs(1), |mime, fd| {
            attempts += 1;
            let owned = fd.try_clone_to_owned().unwrap();
            let mut file = std::fs::File::from(owned);
            match mime {
                "text/plain;charset=utf-8" => {} // immediate EOF (Empty)
                "UTF8_STRING" => file.write_all(&[0xff, 0xfe]).unwrap(),
                "text/plain" => file.write_all(b"hello wayland").unwrap(),
                other => panic!("unexpected mime: {}", other),
            }
        });

        assert_eq!(res, Ok("hello wayland".to_string()));
        assert_eq!(attempts, 3);
    }
}
