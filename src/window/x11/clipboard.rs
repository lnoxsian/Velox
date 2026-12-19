use std::collections::VecDeque;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, AtomEnum, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::clipboard::clipboard::{ClipboardPasteError, ClipboardProvider, MAX_CLIPBOARD_BYTES};

const X11_SELECTION_TIMEOUT: Duration = Duration::from_millis(1000);

pub struct X11ClipboardProvider {
    pub conn: Arc<RustConnection>,
    pub window_id: xproto::Window,
    pub clipboard_atom: xproto::Atom,
    pub primary_atom: xproto::Atom,
    pub targets_atom: xproto::Atom,
    pub utf8_string_atom: xproto::Atom,
    pub text_plain_utf8_atom: xproto::Atom,
    pub text_plain_utf8_space_atom: xproto::Atom,
    pub text_plain_atom: xproto::Atom,
    pub text_atom: xproto::Atom,
    pub velox_selection_atom: xproto::Atom,
    pub incr_atom: xproto::Atom,
    pub stored_clipboard: Arc<RwLock<Arc<String>>>,
    pub stored_primary: Arc<RwLock<Arc<String>>>,
    pub pending_events: Arc<Mutex<VecDeque<x11rb::protocol::Event>>>,
    pub last_x11_time: Arc<AtomicU32>,
    pub clipboard_owner_time: Arc<AtomicU32>,
    pub primary_owner_time: Arc<AtomicU32>,
}

/// Returns the X11 `TARGETS` atom list advertised by Velox for text selections.
pub fn supported_targets(
    targets_atom: xproto::Atom,
    utf8_string_atom: xproto::Atom,
    text_plain_utf8_atom: xproto::Atom,
    text_plain_atom: xproto::Atom,
) -> [xproto::Atom; 5] {
    [
        targets_atom,
        utf8_string_atom,
        text_plain_utf8_atom,
        text_plain_atom,
        AtomEnum::STRING.into(),
    ]
}

/// Returns true if `target` is a text selection target served by Velox.
pub fn is_supported_text_target(
    target: xproto::Atom,
    utf8_string_atom: xproto::Atom,
    text_plain_utf8_atom: xproto::Atom,
    text_plain_atom: xproto::Atom,
) -> bool {
    target == utf8_string_atom
        || target == text_plain_utf8_atom
        || target == text_plain_atom
        || target == AtomEnum::STRING.into()
}

/// Returns X11 selection targets in preference order when requesting clipboard text from another client.
pub fn preferred_read_targets(
    utf8_string_atom: xproto::Atom,
    text_plain_utf8_atom: xproto::Atom,
    text_plain_atom: xproto::Atom,
) -> [xproto::Atom; 4] {
    [
        utf8_string_atom,
        text_plain_utf8_atom,
        text_plain_atom,
        AtomEnum::STRING.into(),
    ]
}

/// Decodes raw X11 selection property bytes according to the requested target atom.
pub fn decode_selection_bytes(target: xproto::Atom, bytes: Vec<u8>) -> Option<String> {
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if target == AtomEnum::STRING.into() => {
            // ICCCM STRING is ISO-8859-1; preserve non-ASCII bytes rather than dropping the paste.
            Some(err.into_bytes().into_iter().map(|b| b as char).collect())
        }
        Err(_) => None,
    }
}

impl X11ClipboardProvider {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn: Arc<RustConnection>,
        window_id: xproto::Window,
        clipboard_atom: xproto::Atom,
        primary_atom: xproto::Atom,
        targets_atom: xproto::Atom,
        utf8_string_atom: xproto::Atom,
        text_plain_utf8_atom: xproto::Atom,
        text_plain_utf8_space_atom: xproto::Atom,
        text_plain_atom: xproto::Atom,
        text_atom: xproto::Atom,
        velox_selection_atom: xproto::Atom,
        incr_atom: xproto::Atom,
        pending_events: Arc<Mutex<VecDeque<x11rb::protocol::Event>>>,
        last_x11_time: Arc<AtomicU32>,
    ) -> Self {
        Self {
            conn,
            window_id,
            clipboard_atom,
            primary_atom,
            targets_atom,
            utf8_string_atom,
            text_plain_utf8_atom,
            text_plain_utf8_space_atom,
            text_plain_atom,
            text_atom,
            velox_selection_atom,
            incr_atom,
            stored_clipboard: Arc::new(RwLock::new(Arc::new(String::new()))),
            stored_primary: Arc::new(RwLock::new(Arc::new(String::new()))),
            pending_events,
            last_x11_time,
            clipboard_owner_time: Arc::new(AtomicU32::new(x11rb::CURRENT_TIME)),
            primary_owner_time: Arc::new(AtomicU32::new(x11rb::CURRENT_TIME)),
        }
    }

    fn current_event_time(&self) -> u32 {
        let ts = self.last_x11_time.load(Ordering::Acquire);
        if ts == 0 { x11rb::CURRENT_TIME } else { ts }
    }

    fn acquire_selection(&self, selection: xproto::Atom, owner_time: &AtomicU32) {
        let ts = self.current_event_time();
        if let Err(err) = self.conn.set_selection_owner(self.window_id, selection, ts) {
            log::warn!("X11 set_selection_owner failed: {}", err);
            return;
        }
        if let Err(err) = self.conn.flush() {
            log::warn!("X11 clipboard flush failed: {}", err);
            return;
        }

        // Verify ownership when using a non-zero timestamp: if the X server rejected it as older
        // than the selection's last-change time (e.g., background OSC 52), retry once with CurrentTime.
        if ts != x11rb::CURRENT_TIME
            && let Ok(cookie) = self.conn.get_selection_owner(selection)
            && let Ok(reply) = cookie.reply()
            && reply.owner != self.window_id
        {
            if let Err(err) =
                self.conn
                    .set_selection_owner(self.window_id, selection, x11rb::CURRENT_TIME)
            {
                log::warn!("X11 fallback set_selection_owner failed: {}", err);
                return;
            }
            let _ = self.conn.flush();
            owner_time.store(x11rb::CURRENT_TIME, Ordering::Release);
            return;
        }

        owner_time.store(ts, Ordering::Release);
    }

    fn poll_next_x11_event(
        &self,
        timeout: Duration,
    ) -> Result<Option<x11rb::protocol::Event>, ClipboardPasteError> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            match self.conn.poll_for_event() {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) => {
                    let conn_fd = self.conn.stream().as_raw_fd();
                    let mut pfd = libc::pollfd {
                        fd: conn_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let remaining = (timeout.saturating_sub(start.elapsed()).as_millis()
                        as libc::c_int)
                        .clamp(1, 15);
                    unsafe {
                        libc::poll(&mut pfd, 1, remaining);
                    }
                }
                Err(err) => return Err(ClipboardPasteError::Io(err.to_string())),
            }
        }
        Ok(None)
    }

    fn read_selection(&self, selection: xproto::Atom) -> Result<Option<String>, ClipboardPasteError> {
        // Fast path: if our window already owns the selection, return the cached string directly
        let owner_reply = self
            .conn
            .get_selection_owner(selection)
            .map_err(|e| ClipboardPasteError::Io(e.to_string()))?
            .reply()
            .map_err(|e| ClipboardPasteError::Io(e.to_string()))?;

        if owner_reply.owner == self.window_id {
            let text = if selection == self.primary_atom {
                self.stored_primary
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .clone()
            } else {
                self.stored_clipboard
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .clone()
            };
            if !text.is_empty() {
                return Ok(Some(text));
            }
        } else if owner_reply.owner == 0 {
            return Ok(None);
        }

        let primary_targets = preferred_read_targets(
            self.utf8_string_atom,
            self.text_plain_utf8_atom,
            self.text_plain_atom,
        );
        let fallback_targets = [self.text_plain_utf8_space_atom, self.text_atom];
        let mut saw_invalid_utf8 = false;
        for &target in primary_targets.iter().chain(fallback_targets.iter()) {
            if target == 0 {
                continue;
            }
            match self.request_selection_target(selection, target) {
                Ok(Some(text)) if !text.is_empty() => return Ok(Some(text)),
                Ok(_) => {}
                Err(ClipboardPasteError::InvalidUtf8) => {
                    saw_invalid_utf8 = true;
                }
                Err(err) => return Err(err),
            }
        }

        if saw_invalid_utf8 {
            return Err(ClipboardPasteError::InvalidUtf8);
        }

        Ok(None)
    }

    fn read_incr_selection(
        &self,
        property: xproto::Atom,
        target: xproto::Atom,
    ) -> Result<Option<String>, ClipboardPasteError> {
        let mut data = Vec::new();
        let overall_start = Instant::now();
        let max_total = Duration::from_secs(3);
        let chunk_timeout = Duration::from_millis(500);

        loop {
            let elapsed = overall_start.elapsed();
            if elapsed >= max_total {
                let _ = self.conn.delete_property(self.window_id, property);
                return Err(ClipboardPasteError::Timeout);
            }
            let wait = chunk_timeout.min(max_total.saturating_sub(elapsed));
            let Some(event) = self.poll_next_x11_event(wait)? else {
                let _ = self.conn.delete_property(self.window_id, property);
                return Err(ClipboardPasteError::Timeout);
            };

            match event {
                x11rb::protocol::Event::PropertyNotify(ev)
                    if ev.window == self.window_id
                        && ev.atom == property
                        && ev.state == xproto::Property::NEW_VALUE =>
                {
                    let Ok(cookie) = self.conn.get_property(
                        true,
                        self.window_id,
                        property,
                        AtomEnum::NONE,
                        0,
                        10 * 1024 * 1024,
                    ) else {
                        return Ok(None);
                    };
                    let Ok(reply) = cookie.reply() else {
                        return Ok(None);
                    };
                    if reply.value.is_empty() {
                        break;
                    }
                    if data.len().saturating_add(reply.value.len()) > MAX_CLIPBOARD_BYTES {
                        let _ = self.conn.delete_property(self.window_id, property);
                        return Err(ClipboardPasteError::TooLarge {
                            max_bytes: MAX_CLIPBOARD_BYTES,
                        });
                    }
                    data.extend_from_slice(&reply.value);
                }
                other => {
                    self.pending_events
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_back(other);
                }
            }
        }

        if data.is_empty() {
            return Ok(None);
        }
        match decode_selection_bytes(target, data) {
            Some(text) => Ok(Some(text)),
            None => Err(ClipboardPasteError::InvalidUtf8),
        }
    }

    fn request_selection_target(
        &self,
        selection: xproto::Atom,
        target: xproto::Atom,
    ) -> Result<Option<String>, ClipboardPasteError> {
        self.request_selection_target_with_time(selection, target, self.current_event_time())
    }

    pub fn read_dnd_selection(
        &self,
        selection: xproto::Atom,
        target: xproto::Atom,
        timestamp: u32,
    ) -> Result<Option<String>, ClipboardPasteError> {
        let ts = if timestamp == 0 {
            self.current_event_time()
        } else {
            timestamp
        };
        self.request_selection_target_with_time(selection, target, ts)
    }

    fn request_selection_target_with_time(
        &self,
        selection: xproto::Atom,
        target: xproto::Atom,
        timestamp: u32,
    ) -> Result<Option<String>, ClipboardPasteError> {
        self.conn
            .convert_selection(
                self.window_id,
                selection,
                target,
                self.velox_selection_atom,
                timestamp,
            )
            .map_err(|e| ClipboardPasteError::Io(e.to_string()))?;
        self.conn
            .flush()
            .map_err(|e| ClipboardPasteError::Io(e.to_string()))?;

        // Bounded poll for SelectionNotify event (1000ms timeout to tolerate post-suspend wakeup)
        let start = Instant::now();

        while start.elapsed() < X11_SELECTION_TIMEOUT {
            let remaining = X11_SELECTION_TIMEOUT.saturating_sub(start.elapsed());
            let Some(event) = self.poll_next_x11_event(remaining)? else {
                return Err(ClipboardPasteError::Timeout);
            };
            match event {
                x11rb::protocol::Event::SelectionNotify(ev) => {
                    if ev.requestor == self.window_id
                        && ev.selection == selection
                        && ev.target == target
                    {
                        if ev.property == AtomEnum::NONE.into() {
                            return Ok(None);
                        }
                        let reply = self
                            .conn
                            .get_property(
                                true, // delete property after retrieval
                                self.window_id,
                                ev.property,
                                AtomEnum::NONE,
                                0,
                                10 * 1024 * 1024,
                            )
                            .map_err(|e| ClipboardPasteError::Io(e.to_string()))?
                            .reply()
                            .map_err(|e| ClipboardPasteError::Io(e.to_string()))?;

                        if reply.type_ == self.incr_atom {
                            return self.read_incr_selection(ev.property, target);
                        }
                        if reply.value.len() > MAX_CLIPBOARD_BYTES {
                            return Err(ClipboardPasteError::TooLarge {
                                max_bytes: MAX_CLIPBOARD_BYTES,
                            });
                        }
                        if reply.value.is_empty() {
                            return Ok(None);
                        }
                        return match decode_selection_bytes(target, reply.value) {
                            Some(text) => Ok(Some(text)),
                            None => Err(ClipboardPasteError::InvalidUtf8),
                        };
                    } else {
                        // Queue any unrelated events for the main window loop
                        self.pending_events
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_back(event);
                    }
                }
                other => {
                    self.pending_events
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_back(other);
                }
            }
        }

        Err(ClipboardPasteError::Timeout)
    }
}

impl ClipboardProvider for X11ClipboardProvider {
    fn copy(&self, text: &str) {
        self.copy_arc(Arc::new(text.to_string()));
    }

    fn copy_primary(&self, text: &str) {
        self.copy_primary_arc(Arc::new(text.to_string()));
    }

    fn copy_arc(&self, text: Arc<String>) {
        if let Ok(mut lock) = self.stored_clipboard.write() {
            *lock = text;
        }
        self.acquire_selection(self.clipboard_atom, &self.clipboard_owner_time);
    }

    fn copy_primary_arc(&self, text: Arc<String>) {
        if let Ok(mut lock) = self.stored_primary.write() {
            *lock = text;
        }
        self.acquire_selection(self.primary_atom, &self.primary_owner_time);
    }

    fn try_paste(&self) -> Result<Option<String>, ClipboardPasteError> {
        self.read_selection(self.clipboard_atom)
    }

    fn paste(&self) -> Option<String> {
        match self.try_paste() {
            Ok(opt) => opt,
            Err(err) => {
                log::warn!("X11 clipboard paste failed: {}", err);
                None
            }
        }
    }

    fn primary_selection(&self) -> Option<String> {
        self.read_selection(self.primary_atom).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGETS: xproto::Atom = 100;
    const UTF8_STRING: xproto::Atom = 101;
    const TEXT_PLAIN_UTF8: xproto::Atom = 102;
    const TEXT_PLAIN: xproto::Atom = 103;
    const UNRELATED: xproto::Atom = 999;

    #[test]
    fn test_x11_supported_targets_includes_mime_aliases() {
        let targets = supported_targets(TARGETS, UTF8_STRING, TEXT_PLAIN_UTF8, TEXT_PLAIN);
        let string_atom: xproto::Atom = AtomEnum::STRING.into();
        assert_eq!(
            targets,
            [TARGETS, UTF8_STRING, TEXT_PLAIN_UTF8, TEXT_PLAIN, string_atom]
        );
    }

    #[test]
    fn test_x11_is_supported_text_target() {
        let string_atom: xproto::Atom = AtomEnum::STRING.into();
        assert!(is_supported_text_target(
            UTF8_STRING,
            UTF8_STRING,
            TEXT_PLAIN_UTF8,
            TEXT_PLAIN
        ));
        assert!(is_supported_text_target(
            TEXT_PLAIN_UTF8,
            UTF8_STRING,
            TEXT_PLAIN_UTF8,
            TEXT_PLAIN
        ));
        assert!(is_supported_text_target(
            TEXT_PLAIN,
            UTF8_STRING,
            TEXT_PLAIN_UTF8,
            TEXT_PLAIN
        ));
        assert!(is_supported_text_target(
            string_atom,
            UTF8_STRING,
            TEXT_PLAIN_UTF8,
            TEXT_PLAIN
        ));
        assert!(!is_supported_text_target(
            TARGETS,
            UTF8_STRING,
            TEXT_PLAIN_UTF8,
            TEXT_PLAIN
        ));
        assert!(!is_supported_text_target(
            UNRELATED,
            UTF8_STRING,
            TEXT_PLAIN_UTF8,
            TEXT_PLAIN
        ));
    }

    #[test]
    fn test_x11_preferred_read_targets_order() {
        let string_atom: xproto::Atom = AtomEnum::STRING.into();
        assert_eq!(
            preferred_read_targets(UTF8_STRING, TEXT_PLAIN_UTF8, TEXT_PLAIN),
            [UTF8_STRING, TEXT_PLAIN_UTF8, TEXT_PLAIN, string_atom]
        );
    }

    #[test]
    fn test_x11_decode_selection_bytes_utf8_and_latin1_string() {
        let string_atom: xproto::Atom = AtomEnum::STRING.into();
        assert_eq!(
            decode_selection_bytes(TEXT_PLAIN_UTF8, "Velox 🦀".as_bytes().to_vec()),
            Some("Velox 🦀".to_string())
        );
        assert_eq!(
            decode_selection_bytes(TEXT_PLAIN, vec![0xff, 0xfe]),
            None
        );
        assert_eq!(
            decode_selection_bytes(string_atom, vec![b'c', b'a', b'f', 0xe9]),
            Some("café".to_string())
        );
    }
}
