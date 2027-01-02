//! Drives a real `WaylandWindow` against a minimal compositor that speaks the wire protocol over a
//! socket pair. It announces only what these tests need and never draws anything.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use velox::clipboard::clipboard::ClipboardProvider;
use velox::window::WaylandWindow;
use velox::window::event::{Key, PlatformEvent};

const POINTER: u32 = 1;
const KEYBOARD: u32 = 2;
const KEY_A: u32 = 30;
const FIRST_SERVER_ID: u32 = 0xff00_0000;

enum Cmd {
    /// Takes keyboard focus away and gives it back, announcing the clipboard again.
    Refocus,
    /// Something outside this connection takes the clipboard, offering these MIME types.
    Offer(Vec<String>),
    /// Presses and releases a key on the seat with this index.
    Key(usize, u32),
    Disconnect,
}

struct Compositor {
    socket: UnixStream,
    /// Capabilities of each seat to announce.
    seat_caps: Vec<u32>,
    configure: bool,
    objects: HashMap<u32, String>,
    seats: Vec<u32>,
    keyboards: BTreeMap<usize, u32>,
    data_devices: BTreeMap<usize, u32>,
    source_mimes: HashMap<u32, Vec<String>>,
    clipboard: Option<Vec<String>>,
    surface: u32,
    xdg_surface: u32,
    toplevel: u32,
    configured: bool,
    serial: u32,
    next_id: u32,
}

fn string(s: &str) -> Vec<u32> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    let len = bytes.len() as u32;
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let words = bytes
        .chunks_exact(4)
        .map(|c| u32::from_ne_bytes(c.try_into().unwrap()));
    std::iter::once(len).chain(words).collect()
}

fn parse_string(args: &[u32]) -> String {
    let bytes: Vec<u8> = args[1..].iter().flat_map(|w| w.to_ne_bytes()).collect();
    String::from_utf8(bytes[..args[0] as usize - 1].to_vec()).unwrap()
}

impl Compositor {
    fn event(&mut self, object: u32, opcode: u32, args: &[u32]) {
        let size = (args.len() as u32 + 2) * 4;
        let message: Vec<u8> = [object, (size << 16) | opcode]
            .iter()
            .chain(args)
            .flat_map(|w| w.to_ne_bytes())
            .collect();
        let _ = self.socket.write_all(&message);
    }

    fn serial(&mut self) -> u32 {
        self.serial += 1;
        self.serial
    }

    fn globals(&self) -> Vec<(&'static str, u32)> {
        let mut globals = vec![
            ("wl_compositor", 5),
            ("wl_shm", 1),
            ("xdg_wm_base", 3),
            ("wl_data_device_manager", 3),
        ];
        globals.extend(self.seat_caps.iter().map(|_| ("wl_seat", 7)));
        globals
    }

    /// Announces the clipboard to every seat, as compositors do before granting keyboard focus.
    fn announce_clipboard(&mut self) {
        for device in self.data_devices.values().copied().collect::<Vec<_>>() {
            let Some(mimes) = self.clipboard.clone() else {
                self.event(device, 5, &[0]);
                continue;
            };
            let offer = self.next_id;
            self.next_id += 1;
            self.event(device, 0, &[offer]);
            for mime in &mimes {
                self.event(offer, 0, &string(mime));
            }
            self.event(device, 5, &[offer]);
        }
    }

    fn focus(&mut self) {
        self.announce_clipboard();
        for keyboard in self.keyboards.values().copied().collect::<Vec<_>>() {
            let serial = self.serial();
            self.event(keyboard, 1, &[serial, self.surface, 0]);
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Refocus => {
                for keyboard in self.keyboards.values().copied().collect::<Vec<_>>() {
                    let serial = self.serial();
                    self.event(keyboard, 2, &[serial, self.surface]);
                }
                self.focus();
            }
            Cmd::Offer(mimes) => {
                self.clipboard = Some(mimes);
                self.announce_clipboard();
            }
            Cmd::Key(seat, code) => {
                let Some(&keyboard) = self.keyboards.get(&seat) else {
                    return;
                };
                for pressed in [1, 0] {
                    let serial = self.serial();
                    self.event(keyboard, 3, &[serial, 0, code, pressed]);
                }
            }
            Cmd::Disconnect => unreachable!("handled by the serving loop"),
        }
    }

    fn request(&mut self, object: u32, opcode: u32, args: &[u32]) {
        let interface = self.objects.get(&object).cloned().unwrap_or_default();
        let mut create = |id: u32, interface: &str| {
            self.objects.insert(id, interface.to_string());
        };
        match (interface.as_str(), opcode) {
            ("wl_display", 0) => {
                self.event(args[0], 0, &[0]);
                self.event(1, 1, &[args[0]]);
            }
            ("wl_display", 1) => {
                create(args[0], "wl_registry");
                for (name, (interface, version)) in self.globals().into_iter().enumerate() {
                    let mut event = vec![name as u32];
                    event.extend(string(interface));
                    event.push(version);
                    self.event(args[0], 0, &event);
                }
            }
            ("wl_registry", 0) => {
                let interface = parse_string(&args[1..]);
                let id = args[args.len() - 1];
                create(id, &interface);
                if interface == "wl_seat" {
                    let caps = self.seat_caps[self.seats.len()];
                    self.seats.push(id);
                    self.event(id, 0, &[caps]);
                }
            }
            ("wl_compositor", 0) => {
                create(args[0], "wl_surface");
                // The window's surface is the first one; the cursor's comes later.
                if self.surface == 0 {
                    self.surface = args[0];
                }
            }
            ("wl_surface", 6) if object == self.surface && self.configure && !self.configured => {
                self.configured = true;
                let serial = self.serial();
                self.event(self.toplevel, 0, &[0, 0, 0]);
                self.event(self.xdg_surface, 0, &[serial]);
                self.focus();
            }
            ("xdg_wm_base", 2) => {
                create(args[0], "xdg_surface");
                self.xdg_surface = args[0];
            }
            ("xdg_surface", 1) => {
                create(args[0], "xdg_toplevel");
                self.toplevel = args[0];
            }
            ("wl_seat", 0) => create(args[0], "wl_pointer"),
            ("wl_seat", 1) => {
                create(args[0], "wl_keyboard");
                let seat = self.seats.iter().position(|&s| s == object).unwrap();
                self.keyboards.insert(seat, args[0]);
            }
            ("wl_keyboard", 0) => self.keyboards.retain(|_, k| *k != object),
            ("wl_data_device_manager", 0) => create(args[0], "wl_data_source"),
            ("wl_data_device_manager", 1) => {
                create(args[0], "wl_data_device");
                let seat = self.seats.iter().position(|&s| s == args[1]).unwrap();
                self.data_devices.insert(seat, args[0]);
            }
            ("wl_data_source", 0) => {
                let mime = parse_string(args);
                self.source_mimes.entry(object).or_default().push(mime);
            }
            ("wl_data_device", 1) => {
                self.clipboard = self.source_mimes.get(&args[0]).cloned();
                self.announce_clipboard();
            }
            _ => {}
        }
    }

    fn serve(mut self, commands: Receiver<Cmd>) {
        self.socket
            .set_read_timeout(Some(Duration::from_millis(2)))
            .unwrap();
        let mut input = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match self.socket.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => input.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
            while input.len() >= 8 {
                let word = |i: usize| u32::from_ne_bytes(input[i * 4..][..4].try_into().unwrap());
                let (object, header) = (word(0), word(1));
                let size = (header >> 16) as usize;
                if input.len() < size {
                    break;
                }
                let args: Vec<u32> = (2..size / 4).map(word).collect();
                input.drain(..size);
                self.request(object, header & 0xffff, &args);
            }
            while let Ok(cmd) = commands.try_recv() {
                if matches!(cmd, Cmd::Disconnect) {
                    return;
                }
                self.command(cmd);
            }
        }
    }
}

struct Session {
    window: Result<WaylandWindow, String>,
    commands: Sender<Cmd>,
    _server: JoinHandle<()>,
}

fn start(seat_caps: &[u32], configure: bool) -> Session {
    let (client, socket) = UnixStream::pair().unwrap();
    let compositor = Compositor {
        socket,
        seat_caps: seat_caps.to_vec(),
        configure,
        objects: HashMap::from([(1, "wl_display".to_string())]),
        seats: Vec::new(),
        keyboards: BTreeMap::new(),
        data_devices: BTreeMap::new(),
        source_mimes: HashMap::new(),
        clipboard: None,
        surface: 0,
        xdg_surface: 0,
        toplevel: 0,
        configured: false,
        serial: 100,
        next_id: FIRST_SERVER_ID,
    };
    let (commands, receiver) = channel();
    let server = std::thread::spawn(move || compositor.serve(receiver));
    let conn = wayland_client::Connection::from_socket(client).unwrap();
    let timeout = Duration::from_millis(if configure { 5000 } else { 200 });
    let window = WaylandWindow::from_connection(conn, "test", 800, 600, timeout)
        .map_err(|e| e.to_string());
    Session {
        window,
        commands,
        _server: server,
    }
}

impl Session {
    fn window(&mut self) -> &mut WaylandWindow {
        self.window.as_mut().unwrap()
    }

    fn send(&self, cmd: Cmd) {
        self.commands.send(cmd).unwrap();
    }

    /// Handles events until one matches, or panics.
    fn wait_for(&mut self, what: &str, mut matches: impl FnMut(&PlatformEvent) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match self.window().poll_event() {
                Some(event) if matches(&event) => return,
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        panic!("timed out waiting for {what}");
    }

    /// Types "a" on a seat and waits for it. Everything sent earlier has been handled by then.
    fn type_a(&mut self, seat: usize) {
        self.send(Cmd::Key(seat, KEY_A));
        self.wait_for(
            &format!("a key from seat {seat}"),
            |e| matches!(e, PlatformEvent::KeyPressed { key: Key::Character(c), .. } if c == "a"),
        );
    }
}

fn copied_session(seat_caps: &[u32], text: &str) -> Session {
    let mut session = start(seat_caps, true);
    session.type_a(0);
    session.window().clipboard_provider.copy(text);
    session.type_a(0);
    session
}

#[test]
fn own_text_can_be_pasted_after_switching_windows() {
    let mut session = copied_session(&[POINTER | KEYBOARD], "copied here");
    for _ in 0..2 {
        session.send(Cmd::Refocus);
        session.wait_for("focus", |e| matches!(e, PlatformEvent::Focused(true)));
        // The compositor has no data to give: this only works without asking it.
        let pasted = session.window().clipboard_provider.try_paste().unwrap();
        assert_eq!(pasted.as_deref(), Some("copied here"));
    }
}

#[test]
fn text_copied_in_one_window_can_be_pasted_in_another() {
    let mut first = copied_session(&[KEYBOARD], "from the first window");
    let offered = first.window().state.active_mime_types.read().unwrap().clone();

    let mut second = start(&[KEYBOARD], true);
    second.send(Cmd::Offer(offered));
    second.type_a(0);
    let pasted = second.window().clipboard_provider.try_paste().unwrap();
    assert_eq!(pasted.as_deref(), Some("from the first window"));
}

#[test]
fn another_clients_copy_replaces_our_own() {
    let mut session = copied_session(&[KEYBOARD], "ours");
    session.send(Cmd::Offer(vec!["text/plain".to_string()]));
    session.type_a(0);
    let owns = &session.window().state.owns_clipboard;
    assert!(!owns.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn second_seat_without_keyboard_leaves_the_first_one_alone() {
    for caps in [0, POINTER] {
        let mut session = start(&[POINTER | KEYBOARD, caps], true);
        session.type_a(0);
    }
}

#[test]
fn every_seat_can_type_and_keeps_its_own_clipboard_serial() {
    let mut session = start(&[KEYBOARD, KEYBOARD], true);
    for seat in [0, 1, 0] {
        session.type_a(seat);
        let seat_global = session.window().state.seat_global_name;
        assert_eq!(seat_global, Some(4 + seat as u32));
    }
}

#[test]
fn startup_fails_when_the_compositor_never_configures_the_window() {
    let begun = Instant::now();
    let session = start(&[KEYBOARD], false);
    let error = session.window.err().expect("must not open a window");
    assert!(error.contains("configure"), "{error}");
    assert!(begun.elapsed() < Duration::from_secs(3));
}

#[test]
fn lost_connection_is_reported_once_as_close_request() {
    let mut session = start(&[KEYBOARD], true);
    session.type_a(0);
    session.send(Cmd::Disconnect);
    session.wait_for("close", |e| matches!(e, PlatformEvent::CloseRequested));
    assert!(session.window().state.disconnected);
    assert!(session.window().poll_event().is_none());
}
