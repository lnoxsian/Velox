use crate::window::event::{Key, KeypadKey, ModifiersState, NamedKey};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Condvar, Mutex};

struct WaylandKeymapDiagnosticHandler;

impl kbvm::xkb::diagnostic::DiagnosticHandler for WaylandKeymapDiagnosticHandler {
    fn filter(&self, _kind: kbvm::xkb::diagnostic::DiagnosticKind, is_fatal: bool) -> bool {
        // Fatal errors are returned via Result::Err and logged by the caller.
        !is_fatal
    }

    fn handle(&mut self, diag: kbvm::xkb::diagnostic::Diagnostic) {
        // Route non-fatal compositor keymap quirks (e.g. truncated system keysyms like
        // XF86KbdInputAssistPrevgrou) to debug logging instead of spamming ERROR on startup.
        log::debug!(target: "kbvm", "{}", diag.with_code());
    }
}

fn compile_keymap_lookup_table(
    bytes: &[u8],
) -> Result<kbvm::lookup::LookupTable, kbvm::xkb::diagnostic::Diagnostic> {
    let ctx = kbvm::xkb::Context::default();
    let keymap = ctx.keymap_from_bytes(WaylandKeymapDiagnosticHandler, None, bytes)?;
    Ok(keymap.to_builder().build_lookup_table())
}

/// Compose table for the user's locale, or their own `XCompose` file. Read from disk when the first
/// dead or Compose key is pressed, so layouts without such keys never pay for it.
fn compose_table() -> Option<&'static kbvm::xkb::compose::ComposeTable> {
    static TABLE: std::sync::OnceLock<Option<kbvm::xkb::compose::ComposeTable>> =
        std::sync::OnceLock::new();
    TABLE
        .get_or_init(|| {
            let ctx = kbvm::xkb::Context::default();
            let table = ctx
                .compose_table_builder()
                .build(WaylandKeymapDiagnosticHandler)
                .or_else(|| {
                    // Locales missing from the X11 locale database still get the common sequences.
                    let mut builder = ctx.compose_table_builder();
                    builder.locale("en_US.UTF-8");
                    builder.build(WaylandKeymapDiagnosticHandler)
                });
            if table.is_none() {
                log::warn!("No Compose file found; dead keys will not combine");
            }
            table
        })
        .as_ref()
}

/// Whether `sym` is a dead key or the Compose key.
fn starts_compose_sequence(sym: u32) -> bool {
    matches!(sym, 0xff20 | 0xfe50..=0xfe6f | 0xfe80..=0xfe93)
}

/// What a key press did to the current compose sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeOutcome {
    /// Not part of a sequence: handle the key as usual.
    Passthrough,
    /// Consumed by the sequence: produces no input.
    Swallow,
    /// Completed the sequence with this text.
    Text(String),
}

struct XkbCompileState {
    latest_gen: u64,
    pending_job: Option<(u64, Vec<u8>)>,
    compiled: Option<(u64, kbvm::lookup::LookupTable)>,
    worker_active: bool,
}

struct XkbCompileWorker {
    state: Mutex<XkbCompileState>,
    cvar: Condvar,
}

impl XkbCompileWorker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(XkbCompileState {
                latest_gen: 0,
                pending_job: None,
                compiled: None,
                worker_active: false,
            }),
            cvar: Condvar::new(),
        })
    }

    fn run_worker_loop(worker: Arc<Self>) {
        loop {
            let (job_gen, bytes) = {
                let mut state = worker
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(job) = state.pending_job.take() else {
                    state.worker_active = false;
                    worker.cvar.notify_all();
                    return;
                };
                if job.0 != state.latest_gen {
                    continue;
                }
                job
            };

            let table = match compile_keymap_lookup_table(&bytes) {
                Ok(table) => Some(table),
                Err(e) => {
                    log::error!("kbvm failed to compile Wayland keymap: {}", e);
                    None
                }
            };

            let mut state = worker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if job_gen == state.latest_gen && state.pending_job.is_none() {
                state.compiled = table.map(|t| (job_gen, t));
                worker.cvar.notify_all();
            }
        }
    }
}

/// Key repeat timing configuration sent by compositor.
#[derive(Debug, Clone, Copy)]
pub struct KeyRepeatConfig {
    pub rate: i32,  // Characters per second (e.g. 25)
    pub delay: i32, // Delay in milliseconds before repeat starts (e.g. 400)
}

/// Active key repeat state for a key currently held down.
#[derive(Debug, Clone)]
pub struct ActiveKeyRepeat {
    pub scancode: u32,
    pub key: Key,
    pub text: Option<String>,
    pub modifiers: ModifiersState,
    pub next_deadline: std::time::Instant,
    pub interval: std::time::Duration,
}

/// State machine wrapping pure-Rust `kbvm` with an evdev fallback.
pub struct XkbHandler {
    lookup_table: Option<kbvm::lookup::LookupTable>,
    compile_worker: Arc<XkbCompileWorker>,
    components: kbvm::Components,
    last_keysym: Option<kbvm::Keysym>,
    compose_state: Option<kbvm::xkb::compose::State>,
    swallowed_scancodes: Vec<u32>,
}

impl Default for XkbHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl XkbHandler {
    pub fn new() -> Self {
        Self {
            lookup_table: None,
            compile_worker: XkbCompileWorker::new(),
            components: kbvm::Components::default(),
            last_keysym: None,
            compose_state: None,
            swallowed_scancodes: Vec::new(),
        }
    }

    /// Feeds the key just passed to [`Self::translate_key`] into the compose sequence.
    /// Call once per key press.
    pub fn compose_press(&mut self, scancode: u32, modifiers: ModifiersState) -> ComposeOutcome {
        use kbvm::xkb::compose::FeedResult;

        self.swallowed_scancodes.retain(|&s| s != scancode);
        let Some(sym) = self.last_keysym else {
            return ComposeOutcome::Passthrough;
        };
        if self.compose_state.is_none() && !starts_compose_sequence(sym.0) {
            return ComposeOutcome::Passthrough;
        }
        // Shortcuts are never composed, but pressing the modifier itself must not end the sequence.
        let is_modifier = matches!(sym.0, 0xffe1..=0xffee | 0xfe01..=0xfe13 | 0xff7e | 0xff7f);
        if is_modifier {
            return ComposeOutcome::Passthrough;
        }
        if modifiers
            .intersects(ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER)
        {
            self.compose_state = None;
            return ComposeOutcome::Passthrough;
        }
        let Some(table) = compose_table() else {
            return ComposeOutcome::Passthrough;
        };

        let mut state = self
            .compose_state
            .take()
            .unwrap_or_else(|| table.create_state());
        let outcome = match table.feed(&mut state, sym) {
            None => ComposeOutcome::Passthrough,
            Some(FeedResult::Pending) => {
                self.compose_state = Some(state);
                ComposeOutcome::Swallow
            }
            Some(FeedResult::Composed { string, keysym }) => string
                .map(str::to_string)
                .or_else(|| keysym.and_then(|k| k.char()).map(String::from))
                .map_or(ComposeOutcome::Swallow, ComposeOutcome::Text),
            // Escape and Backspace only cancel the sequence. Any other key is typed as usual, so an
            // accent that does not fit never costs the user a letter.
            Some(FeedResult::Aborted) if matches!(sym.0, 0xff1b | 0xff08) => {
                ComposeOutcome::Swallow
            }
            Some(FeedResult::Aborted) => ComposeOutcome::Passthrough,
        };
        if outcome == ComposeOutcome::Swallow {
            self.swallowed_scancodes.push(scancode);
        }
        outcome
    }

    /// Returns `true` if the press of this key was swallowed, so its release must be hidden too.
    pub fn take_swallowed_release(&mut self, scancode: u32) -> bool {
        let before = self.swallowed_scancodes.len();
        self.swallowed_scancodes.retain(|&s| s != scancode);
        self.swallowed_scancodes.len() != before
    }

    /// Abandons an unfinished compose sequence, as when the window loses keyboard focus.
    pub fn reset_compose(&mut self) {
        self.compose_state = None;
        self.swallowed_scancodes.clear();
    }

    #[cfg(test)]
    fn has_pending_compile(&self) -> bool {
        let state = self
            .compile_worker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_job.is_some() || state.worker_active
    }

    /// Compile a new keymap from the compositor's shared memory fd using pure-Rust `kbvm`.
    /// Runs compilation on a background thread so Wayland startup does not block on XKB parsing.
    pub fn update_keymap(&mut self, fd: &std::os::fd::OwnedFd, size: u32) {
        const MAX_KEYMAP_BYTES: usize = 16 * 1024 * 1024;
        let size_usize = size as usize;
        if size_usize == 0 || size_usize > MAX_KEYMAP_BYTES {
            return;
        }

        // Verify backing fd is at least `size` bytes to prevent SIGBUS on mmap reads
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0
            || st.st_size < size as libc::off_t
        {
            log::warn!(
                "Rejecting Wayland keymap fd with invalid size (requested={}, stat={})",
                size,
                st.st_size
            );
            return;
        }

        let mmap = unsafe {
            match memmap2::MmapOptions::new()
                .len(size_usize)
                .map(fd.as_raw_fd())
            {
                Ok(m) => m,
                Err(e) => {
                    log::error!("Failed to mmap Wayland keymap fd: {}", e);
                    return;
                }
            }
        };

        let len = if size_usize > 0 && mmap.last() == Some(&0) {
            size_usize - 1
        } else {
            size_usize
        };

        let bytes = mmap[..len].to_vec();
        self.lookup_table = None;
        let need_spawn = {
            let mut state = self
                .compile_worker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.latest_gen = state.latest_gen.saturating_add(1);
            let job_gen = state.latest_gen;
            state.pending_job = Some((job_gen, bytes));
            state.compiled = None;
            if state.worker_active {
                false
            } else {
                state.worker_active = true;
                true
            }
        };
        if need_spawn {
            let worker = Arc::clone(&self.compile_worker);
            if std::thread::Builder::new()
                .name("velox-xkb".into())
                .spawn(move || XkbCompileWorker::run_worker_loop(worker))
                .is_err()
            {
                let mut state = self
                    .compile_worker
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.worker_active = false;
                self.compile_worker.cvar.notify_all();
            }
        }
    }

    #[inline]
    fn ensure_lookup_table(&mut self) {
        if self.lookup_table.is_some() {
            return;
        }
        let mut state = self
            .compile_worker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.latest_gen == 0 {
            return;
        }
        loop {
            if let Some((compiled_gen, _)) = &state.compiled
                && *compiled_gen == state.latest_gen
                && let Some((_, table)) = state.compiled.take()
            {
                self.lookup_table = Some(table);
                return;
            }
            if !state.worker_active && state.pending_job.is_none() {
                return;
            }
            state = self
                .compile_worker
                .cvar
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Update active modifier state masks from compositor's `Modifiers` event.
    pub fn update_modifiers(
        &mut self,
        mods_depressed: u32,
        mods_latched: u32,
        mods_locked: u32,
        group: u32,
    ) -> ModifiersState {
        self.components.mods_pressed = kbvm::ModifierMask(mods_depressed);
        self.components.mods_latched = kbvm::ModifierMask(mods_latched);
        self.components.mods_locked = kbvm::ModifierMask(mods_locked);
        self.components.group_locked = kbvm::GroupIndex(group);
        self.components.update_effective();

        let effective = self.components.mods;
        let mut m = ModifiersState::empty();
        if effective.contains(kbvm::ModifierMask::SHIFT) {
            m |= ModifiersState::SHIFT;
        }
        if effective.contains(kbvm::ModifierMask::CONTROL) {
            m |= ModifiersState::CONTROL;
        }
        if effective.contains(kbvm::ModifierMask::ALT) {
            m |= ModifiersState::ALT;
        }
        if effective.contains(kbvm::ModifierMask::SUPER) {
            m |= ModifiersState::SUPER;
        }
        m
    }

    /// Translate a Linux evdev scancode into a `(Key, Option<String>, repeats, ModifiersState)` tuple.
    pub fn translate_key(
        &mut self,
        scancode: u32,
        mut modifiers: ModifiersState,
    ) -> (Option<Key>, Option<String>, bool, ModifiersState) {
        self.ensure_lookup_table();
        self.last_keysym = None;
        if let Some(table) = &self.lookup_table {
            let keycode = kbvm::Keycode::from_evdev(scancode);
            let lookup = table.lookup(self.components.group, self.components.mods, keycode);
            let repeats = lookup.repeats();

            let mut resolved_sym = None;
            let mut resolved_char = None;
            for prop in lookup {
                resolved_sym = Some(prop.keysym());
                resolved_char = prop.char();
                break;
            }

            if let Some(sym) = resolved_sym {
                self.last_keysym = Some(sym);
                let (mut key, mut text) = xkb_keysym_to_key(sym.0);
                if sym.0 == 0xfe20 {
                    modifiers.insert(ModifiersState::SHIFT);
                }
                if text.is_none()
                    && let Some(ch) = resolved_char
                    && !matches!(key, Some(Key::Named(NamedKey::Backspace)))
                {
                    text = Some(ch.to_string());
                }
                if key.is_none()
                    && let Some(t) = &text
                {
                    key = Some(Key::Character(t.clone()));
                }
                if let Some(ref k) = key {
                    match k {
                        Key::Named(NamedKey::Shift) => modifiers.insert(ModifiersState::SHIFT),
                        Key::Named(NamedKey::Control) => modifiers.insert(ModifiersState::CONTROL),
                        Key::Named(NamedKey::Alt) => modifiers.insert(ModifiersState::ALT),
                        Key::Named(NamedKey::Super) => modifiers.insert(ModifiersState::SUPER),
                        _ => {}
                    }
                }
                return (key, text, repeats, modifiers);
            }
        }

        // Fallback to internal evdev scancode table
        let (key, text) = evdev_scancode_to_key(scancode, modifiers);
        let repeats = !matches!(scancode, 29 | 42 | 54 | 56 | 58 | 97 | 100 | 125 | 126);
        if let Some(ref k) = key {
            match k {
                Key::Named(NamedKey::Shift) => modifiers.insert(ModifiersState::SHIFT),
                Key::Named(NamedKey::Control) => modifiers.insert(ModifiersState::CONTROL),
                Key::Named(NamedKey::Alt) => modifiers.insert(ModifiersState::ALT),
                Key::Named(NamedKey::Super) => modifiers.insert(ModifiersState::SUPER),
                _ => {}
            }
        }
        (key, text, repeats, modifiers)
    }
}

/// Fallback translation from Linux evdev scancode to Key and text string.
pub fn evdev_scancode_to_key(
    scancode: u32,
    modifiers: ModifiersState,
) -> (Option<Key>, Option<String>) {
    let shift = modifiers.contains(ModifiersState::SHIFT);
    match scancode {
        1 => (Some(Key::Named(NamedKey::Escape)), Some("\x1b".to_string())),
        2 => {
            if shift {
                (Some(Key::Character("!".to_string())), Some("!".to_string()))
            } else {
                (Some(Key::Character("1".to_string())), Some("1".to_string()))
            }
        }
        3 => {
            if shift {
                (Some(Key::Character("@".to_string())), Some("@".to_string()))
            } else {
                (Some(Key::Character("2".to_string())), Some("2".to_string()))
            }
        }
        4 => {
            if shift {
                (Some(Key::Character("#".to_string())), Some("#".to_string()))
            } else {
                (Some(Key::Character("3".to_string())), Some("3".to_string()))
            }
        }
        5 => {
            if shift {
                (Some(Key::Character("$".to_string())), Some("$".to_string()))
            } else {
                (Some(Key::Character("4".to_string())), Some("4".to_string()))
            }
        }
        6 => {
            if shift {
                (Some(Key::Character("%".to_string())), Some("%".to_string()))
            } else {
                (Some(Key::Character("5".to_string())), Some("5".to_string()))
            }
        }
        7 => {
            if shift {
                (Some(Key::Character("^".to_string())), Some("^".to_string()))
            } else {
                (Some(Key::Character("6".to_string())), Some("6".to_string()))
            }
        }
        8 => {
            if shift {
                (Some(Key::Character("&".to_string())), Some("&".to_string()))
            } else {
                (Some(Key::Character("7".to_string())), Some("7".to_string()))
            }
        }
        9 => {
            if shift {
                (Some(Key::Character("*".to_string())), Some("*".to_string()))
            } else {
                (Some(Key::Character("8".to_string())), Some("8".to_string()))
            }
        }
        10 => {
            if shift {
                (Some(Key::Character("(".to_string())), Some("(".to_string()))
            } else {
                (Some(Key::Character("9".to_string())), Some("9".to_string()))
            }
        }
        11 => {
            if shift {
                (Some(Key::Character(")".to_string())), Some(")".to_string()))
            } else {
                (Some(Key::Character("0".to_string())), Some("0".to_string()))
            }
        }
        12 => {
            if shift {
                (Some(Key::Character("_".to_string())), Some("_".to_string()))
            } else {
                (Some(Key::Character("-".to_string())), Some("-".to_string()))
            }
        }
        13 => {
            if shift {
                (Some(Key::Character("+".to_string())), Some("+".to_string()))
            } else {
                (Some(Key::Character("=".to_string())), Some("=".to_string()))
            }
        }
        14 => (Some(Key::Named(NamedKey::Backspace)), None),
        15 => (Some(Key::Named(NamedKey::Tab)), Some("\t".to_string())),

        16 => letter('q', shift),
        17 => letter('w', shift),
        18 => letter('e', shift),
        19 => letter('r', shift),
        20 => letter('t', shift),
        21 => letter('y', shift),
        22 => letter('u', shift),
        23 => letter('i', shift),
        24 => letter('o', shift),
        25 => letter('p', shift),
        26 => {
            if shift {
                (Some(Key::Character("{".to_string())), Some("{".to_string()))
            } else {
                (Some(Key::Character("[".to_string())), Some("[".to_string()))
            }
        }
        27 => {
            if shift {
                (Some(Key::Character("}".to_string())), Some("}".to_string()))
            } else {
                (Some(Key::Character("]".to_string())), Some("]".to_string()))
            }
        }
        28 => (Some(Key::Named(NamedKey::Enter)), Some("\r".to_string())),
        29 => (Some(Key::Named(NamedKey::Control)), None), // LCtrl

        30 => letter('a', shift),
        31 => letter('s', shift),
        32 => letter('d', shift),
        33 => letter('f', shift),
        34 => letter('g', shift),
        35 => letter('h', shift),
        36 => letter('j', shift),
        37 => letter('k', shift),
        38 => letter('l', shift),
        39 => {
            if shift {
                (Some(Key::Character(":".to_string())), Some(":".to_string()))
            } else {
                (Some(Key::Character(";".to_string())), Some(";".to_string()))
            }
        }
        40 => {
            if shift {
                (
                    Some(Key::Character("\"".to_string())),
                    Some("\"".to_string()),
                )
            } else {
                (Some(Key::Character("'".to_string())), Some("'".to_string()))
            }
        }
        41 => {
            if shift {
                (Some(Key::Character("~".to_string())), Some("~".to_string()))
            } else {
                (Some(Key::Character("`".to_string())), Some("`".to_string()))
            }
        }
        42 => (Some(Key::Named(NamedKey::Shift)), None), // LShift
        43 => {
            if shift {
                (Some(Key::Character("|".to_string())), Some("|".to_string()))
            } else {
                (
                    Some(Key::Character("\\".to_string())),
                    Some("\\".to_string()),
                )
            }
        }

        44 => letter('z', shift),
        45 => letter('x', shift),
        46 => letter('c', shift),
        47 => letter('v', shift),
        48 => letter('b', shift),
        49 => letter('n', shift),
        50 => letter('m', shift),
        51 => {
            if shift {
                (Some(Key::Character("<".to_string())), Some("<".to_string()))
            } else {
                (Some(Key::Character(",".to_string())), Some(",".to_string()))
            }
        }
        52 => {
            if shift {
                (Some(Key::Character(">".to_string())), Some(">".to_string()))
            } else {
                (Some(Key::Character(".".to_string())), Some(".".to_string()))
            }
        }
        53 => {
            if shift {
                (Some(Key::Character("?".to_string())), Some("?".to_string()))
            } else {
                (Some(Key::Character("/".to_string())), Some("/".to_string()))
            }
        }
        54 => (Some(Key::Named(NamedKey::Shift)), None), // RShift
        56 => (Some(Key::Named(NamedKey::Alt)), None),   // LAlt
        57 => (Some(Key::Named(NamedKey::Space)), Some(" ".to_string())),
        58 => (None, None), // CapsLock

        59 => (Some(Key::Named(NamedKey::F1)), None),
        60 => (Some(Key::Named(NamedKey::F2)), None),
        61 => (Some(Key::Named(NamedKey::F3)), None),
        62 => (Some(Key::Named(NamedKey::F4)), None),
        63 => (Some(Key::Named(NamedKey::F5)), None),
        64 => (Some(Key::Named(NamedKey::F6)), None),
        65 => (Some(Key::Named(NamedKey::F7)), None),
        66 => (Some(Key::Named(NamedKey::F8)), None),
        67 => (Some(Key::Named(NamedKey::F9)), None),
        68 => (Some(Key::Named(NamedKey::F10)), None),
        87 => (Some(Key::Named(NamedKey::F11)), None),
        88 => (Some(Key::Named(NamedKey::F12)), None),

        97 => (Some(Key::Named(NamedKey::Control)), None), // RCtrl
        100 => (Some(Key::Named(NamedKey::Alt)), None),    // RAlt
        102 => (Some(Key::Named(NamedKey::Home)), None),
        103 => (Some(Key::Named(NamedKey::ArrowUp)), None),
        104 => (Some(Key::Named(NamedKey::PageUp)), None),
        105 => (Some(Key::Named(NamedKey::ArrowLeft)), None),
        106 => (Some(Key::Named(NamedKey::ArrowRight)), None),
        107 => (Some(Key::Named(NamedKey::End)), None),
        108 => (Some(Key::Named(NamedKey::ArrowDown)), None),
        109 => (Some(Key::Named(NamedKey::PageDown)), None),
        110 => (Some(Key::Named(NamedKey::Insert)), None),
        111 => (Some(Key::Named(NamedKey::Delete)), None),
        125 => (Some(Key::Named(NamedKey::Super)), None), // LSuper
        126 => (Some(Key::Named(NamedKey::Super)), None), // RSuper

        _ => (None, None),
    }
}

#[inline(always)]
fn letter(c: char, shift: bool) -> (Option<Key>, Option<String>) {
    let out = if shift {
        c.to_ascii_uppercase().to_string()
    } else {
        c.to_string()
    };
    (Some(Key::Character(out.clone())), Some(out))
}

/// Translates XKB keysym to `Key` and optional printable text string.
pub fn xkb_keysym_to_key(keysym: u32) -> (Option<Key>, Option<String>) {
    match keysym {
        0xff08 | 0x08 | 0x7f => (Some(Key::Named(NamedKey::Backspace)), None),
        0xff09 => (Some(Key::Named(NamedKey::Tab)), Some("\t".to_string())),
        0xfe20 => (Some(Key::Named(NamedKey::Tab)), None), // XK_ISO_Left_Tab (Shift+Tab)
        0xff0d => (Some(Key::Named(NamedKey::Enter)), Some("\r".to_string())),
        0xff1b => (Some(Key::Named(NamedKey::Escape)), Some("\x1b".to_string())),
        0x0020 => (Some(Key::Named(NamedKey::Space)), Some(" ".to_string())),
        0xff50 => (Some(Key::Named(NamedKey::Home)), None),
        0xff51 => (Some(Key::Named(NamedKey::ArrowLeft)), None),
        0xff52 => (Some(Key::Named(NamedKey::ArrowUp)), None),
        0xff53 => (Some(Key::Named(NamedKey::ArrowRight)), None),
        0xff54 => (Some(Key::Named(NamedKey::ArrowDown)), None),
        0xff55 => (Some(Key::Named(NamedKey::PageUp)), None),
        0xff56 => (Some(Key::Named(NamedKey::PageDown)), None),
        0xff57 => (Some(Key::Named(NamedKey::End)), None),
        0xff63 => (Some(Key::Named(NamedKey::Insert)), None),
        0xffff => (Some(Key::Named(NamedKey::Delete)), None),

        // Keypad keys
        0xff8d => (Some(Key::Keypad(KeypadKey::Enter)), Some("\r".to_string())),
        0xffab => (Some(Key::Keypad(KeypadKey::Plus)), Some("+".to_string())),
        0xffad => (Some(Key::Keypad(KeypadKey::Minus)), Some("-".to_string())),
        0xffaa => (
            Some(Key::Keypad(KeypadKey::Multiply)),
            Some("*".to_string()),
        ),
        0xffaf => (Some(Key::Keypad(KeypadKey::Divide)), Some("/".to_string())),
        0xffae => (Some(Key::Keypad(KeypadKey::Decimal)), Some(".".to_string())),
        0xffac => (
            Some(Key::Keypad(KeypadKey::Separator)),
            Some(",".to_string()),
        ),
        0xffbd => (Some(Key::Keypad(KeypadKey::Equal)), Some("=".to_string())),
        0xffb0..=0xffb9 => {
            const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
            let idx = (keysym - 0xffb0) as usize;
            let kp = match idx {
                0 => KeypadKey::Num0,
                1 => KeypadKey::Num1,
                2 => KeypadKey::Num2,
                3 => KeypadKey::Num3,
                4 => KeypadKey::Num4,
                5 => KeypadKey::Num5,
                6 => KeypadKey::Num6,
                7 => KeypadKey::Num7,
                8 => KeypadKey::Num8,
                _ => KeypadKey::Num9,
            };
            (Some(Key::Keypad(kp)), Some(DIGITS[idx].to_string()))
        }
        0xff95 => (Some(Key::Named(NamedKey::Home)), None),
        0xff96 => (Some(Key::Named(NamedKey::ArrowLeft)), None),
        0xff97 => (Some(Key::Named(NamedKey::ArrowUp)), None),
        0xff98 => (Some(Key::Named(NamedKey::ArrowRight)), None),
        0xff99 => (Some(Key::Named(NamedKey::ArrowDown)), None),
        0xff9a => (Some(Key::Named(NamedKey::PageUp)), None),
        0xff9b => (Some(Key::Named(NamedKey::PageDown)), None),
        0xff9c => (Some(Key::Named(NamedKey::End)), None),
        0xff9d => (Some(Key::Named(NamedKey::Space)), Some(" ".to_string())),
        0xff9e => (Some(Key::Named(NamedKey::Insert)), None),
        0xff9f => (Some(Key::Named(NamedKey::Delete)), None),

        // Modifiers (Shift, Ctrl, Alt, Super/Hyper)
        0xffe1 | 0xffe2 => (Some(Key::Named(NamedKey::Shift)), None),
        0xffe3 | 0xffe4 => (Some(Key::Named(NamedKey::Control)), None),
        0xffe7 | 0xffe8 | 0xffe9 | 0xffea => (Some(Key::Named(NamedKey::Alt)), None),
        0xffeb | 0xffec | 0xffed | 0xffee => (Some(Key::Named(NamedKey::Super)), None),

        0xffbe => (Some(Key::Named(NamedKey::F1)), None),
        0xffbf => (Some(Key::Named(NamedKey::F2)), None),
        0xffc0 => (Some(Key::Named(NamedKey::F3)), None),
        0xffc1 => (Some(Key::Named(NamedKey::F4)), None),
        0xffc2 => (Some(Key::Named(NamedKey::F5)), None),
        0xffc3 => (Some(Key::Named(NamedKey::F6)), None),
        0xffc4 => (Some(Key::Named(NamedKey::F7)), None),
        0xffc5 => (Some(Key::Named(NamedKey::F8)), None),
        0xffc6 => (Some(Key::Named(NamedKey::F9)), None),
        0xffc7 => (Some(Key::Named(NamedKey::F10)), None),
        0xffc8 => (Some(Key::Named(NamedKey::F11)), None),
        0xffc9 => (Some(Key::Named(NamedKey::F12)), None),

        0x20..=0x7e | 0xa0..=0xff => {
            if let Some(ch) = char::from_u32(keysym) {
                let s = ch.to_string();
                (Some(Key::Character(s.clone())), Some(s))
            } else {
                (None, None)
            }
        }

        0x01000000..=0x0110ffff => {
            let cp = keysym - 0x01000000;
            if let Some(ch) = char::from_u32(cp) {
                let s = ch.to_string();
                (Some(Key::Character(s.clone())), Some(s))
            } else {
                (None, None)
            }
        }

        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compose(handler: &mut XkbHandler, sym: u32) -> ComposeOutcome {
        handler.last_keysym = Some(kbvm::Keysym(sym));
        handler.compose_press(sym, ModifiersState::empty())
    }

    #[test]
    fn test_dead_key_sequences() {
        const DEAD_ACUTE: u32 = 0xfe51;
        let mut h = XkbHandler::new();
        // Ordinary keys pass through and do not load the table.
        assert_eq!(compose(&mut h, 0x65), ComposeOutcome::Passthrough);
        if compose_table().is_none() {
            return; // No X11 locale data on this machine.
        }

        assert_eq!(compose(&mut h, DEAD_ACUTE), ComposeOutcome::Swallow);
        assert!(h.take_swallowed_release(DEAD_ACUTE));
        assert!(!h.take_swallowed_release(DEAD_ACUTE));
        // Shift held for a capital must not end the sequence.
        assert_eq!(compose(&mut h, 0xffe1), ComposeOutcome::Passthrough);
        assert_eq!(compose(&mut h, 0x45), ComposeOutcome::Text("É".to_string()));
        assert_eq!(compose(&mut h, 0x65), ComposeOutcome::Passthrough);

        // Compose key: Multi_key ' e
        assert_eq!(compose(&mut h, 0xff20), ComposeOutcome::Swallow);
        assert_eq!(compose(&mut h, 0x27), ComposeOutcome::Swallow);
        assert_eq!(compose(&mut h, 0x65), ComposeOutcome::Text("é".to_string()));

        // A letter that does not combine is still typed; Escape only cancels.
        assert_eq!(compose(&mut h, DEAD_ACUTE), ComposeOutcome::Swallow);
        assert_eq!(compose(&mut h, 0x71), ComposeOutcome::Passthrough);
        assert_eq!(compose(&mut h, DEAD_ACUTE), ComposeOutcome::Swallow);
        assert_eq!(compose(&mut h, 0xff1b), ComposeOutcome::Swallow);
        assert_eq!(compose(&mut h, 0x65), ComposeOutcome::Passthrough);

        // Losing focus and pressing a shortcut both drop the sequence.
        assert_eq!(compose(&mut h, DEAD_ACUTE), ComposeOutcome::Swallow);
        h.reset_compose();
        assert_eq!(compose(&mut h, 0x65), ComposeOutcome::Passthrough);
        assert_eq!(compose(&mut h, DEAD_ACUTE), ComposeOutcome::Swallow);
        h.last_keysym = Some(kbvm::Keysym(0x63));
        assert_eq!(
            h.compose_press(46, ModifiersState::CONTROL),
            ComposeOutcome::Passthrough
        );
        assert_eq!(compose(&mut h, 0x65), ComposeOutcome::Passthrough);
    }

    #[test]
    fn test_xkb_keysym_to_key_named() {
        assert_eq!(
            xkb_keysym_to_key(0xff1b),
            (Some(Key::Named(NamedKey::Escape)), Some("\x1b".to_string()))
        );
        assert_eq!(
            xkb_keysym_to_key(0xff0d),
            (Some(Key::Named(NamedKey::Enter)), Some("\r".to_string()))
        );
        assert_eq!(
            xkb_keysym_to_key(0xff08),
            (Some(Key::Named(NamedKey::Backspace)), None)
        );
        assert_eq!(
            xkb_keysym_to_key(0xff51),
            (Some(Key::Named(NamedKey::ArrowLeft)), None)
        );
        assert_eq!(
            xkb_keysym_to_key(0xffbe),
            (Some(Key::Named(NamedKey::F1)), None)
        );
        assert_eq!(
            xkb_keysym_to_key(0xfe20),
            (Some(Key::Named(NamedKey::Tab)), None)
        );
    }

    #[test]
    fn test_evdev_fallback_letters_and_digits() {
        let (k, t) = evdev_scancode_to_key(30, ModifiersState::empty());
        assert_eq!(k, Some(Key::Character("a".to_string())));
        assert_eq!(t, Some("a".to_string()));

        let (k, t) = evdev_scancode_to_key(30, ModifiersState::SHIFT);
        assert_eq!(k, Some(Key::Character("A".to_string())));
        assert_eq!(t, Some("A".to_string()));

        let (k, t) = evdev_scancode_to_key(2, ModifiersState::empty());
        assert_eq!(k, Some(Key::Character("1".to_string())));
        assert_eq!(t, Some("1".to_string()));

        let (k, t) = evdev_scancode_to_key(2, ModifiersState::SHIFT);
        assert_eq!(k, Some(Key::Character("!".to_string())));
        assert_eq!(t, Some("!".to_string()));

        let (k, t) = evdev_scancode_to_key(28, ModifiersState::empty());
        assert_eq!(k, Some(Key::Named(NamedKey::Enter)));
        assert_eq!(t, Some("\r".to_string()));
    }

    #[test]
    fn test_evdev_fallback_navigation() {
        let (k, _) = evdev_scancode_to_key(103, ModifiersState::empty());
        assert_eq!(k, Some(Key::Named(NamedKey::ArrowUp)));

        let (k, _) = evdev_scancode_to_key(108, ModifiersState::empty());
        assert_eq!(k, Some(Key::Named(NamedKey::ArrowDown)));

        let (k, _) = evdev_scancode_to_key(102, ModifiersState::empty());
        assert_eq!(k, Some(Key::Named(NamedKey::Home)));

        let (k, _) = evdev_scancode_to_key(107, ModifiersState::empty());
        assert_eq!(k, Some(Key::Named(NamedKey::End)));
    }

    #[test]
    fn test_xkb_handler_initialization() {
        let mut handler = XkbHandler::new();
        let (key, text, repeats, _) = handler.translate_key(30, ModifiersState::empty());
        assert!(key.is_some());
        assert_eq!(text, Some("a".to_string()));
        assert!(repeats);
    }

    #[test]
    fn test_kbvm_modifier_updates() {
        let mut handler = XkbHandler::new();
        assert_eq!(handler.components.mods, kbvm::ModifierMask::NONE);

        // Shift = 1
        let m = handler.update_modifiers(1, 0, 0, 0);
        assert_eq!(m, ModifiersState::SHIFT);

        // Control = 4
        let m = handler.update_modifiers(4, 0, 0, 0);
        assert_eq!(m, ModifiersState::CONTROL);

        // Alt = 8
        let m = handler.update_modifiers(8, 0, 0, 0);
        assert_eq!(m, ModifiersState::ALT);

        // Super = 64
        let m = handler.update_modifiers(64, 0, 0, 0);
        assert_eq!(m, ModifiersState::SUPER);

        // Combined Shift + Control + Alt + Super
        let m = handler.update_modifiers(1 | 4 | 8 | 64, 0, 0, 0);
        assert!(m.contains(ModifiersState::SHIFT));
        assert!(m.contains(ModifiersState::CONTROL));
        assert!(m.contains(ModifiersState::ALT));
        assert!(m.contains(ModifiersState::SUPER));
    }

    #[test]
    fn test_kbvm_keymap_compilation_and_translation() {
        let mut handler = XkbHandler::new();
        const TEST_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes {
        minimum = 8;
        maximum = 255;
        <AC01> = 38;
        <AD01> = 24;
    };
    xkb_types {
        type "ALPHABETIC" {
            modifiers = Shift;
            map[Shift] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Caps";
        };
    };
    xkb_compat {
    };
    xkb_symbols {
        key <AC01> {
            type = "ALPHABETIC",
            symbols[Group1] = [ a, A ]
        };
        key <AD01> {
            type = "ALPHABETIC",
            symbols[Group1] = [ q, Q ]
        };
    };
};
"#;
        let res = compile_keymap_lookup_table(TEST_KEYMAP.as_bytes());
        assert!(res.is_ok(), "Failed to parse test keymap: {:?}", res.err());
        handler.lookup_table = Some(res.unwrap());

        // AC01 keycode is 38 => evdev scancode is 38 - 8 = 30 ('a')
        let (key, text, repeats, mods) = handler.translate_key(30, ModifiersState::empty());
        assert_eq!(key, Some(Key::Character("a".to_string())));
        assert_eq!(text, Some("a".to_string()));
        assert!(repeats);
        assert_eq!(mods, ModifiersState::empty());

        // Update modifiers with Shift (bit 0 = 1)
        let active_mods = handler.update_modifiers(1, 0, 0, 0);
        assert!(active_mods.contains(ModifiersState::SHIFT));

        // Now translate with Shift
        let (key_shifted, text_shifted, repeats_shifted, _) = handler.translate_key(30, active_mods);
        assert_eq!(key_shifted, Some(Key::Character("A".to_string())));
        assert_eq!(text_shifted, Some("A".to_string()));
        assert!(repeats_shifted);

        // Reset modifiers and test AD01 (scancode 16 -> 'q')
        let _ = handler.update_modifiers(0, 0, 0, 0);
        let (key_q, text_q, _, _) = handler.translate_key(16, ModifiersState::empty());
        assert_eq!(key_q, Some(Key::Character("q".to_string())));
        assert_eq!(text_q, Some("q".to_string()));
    }

    #[test]
    fn test_update_keymap_rejects_short_or_oversized_fd() {
        use std::io::Write;
        use std::os::fd::IntoRawFd;
        use std::os::fd::FromRawFd;

        let mut handler = XkbHandler::new();
        let mut tmp = tempfile::tempfile().unwrap();
        tmp.write_all(b"short").unwrap();
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(tmp.into_raw_fd()) };

        // Requesting 1024 bytes from a 5-byte file must be rejected cleanly without SIGBUS
        handler.update_keymap(&owned, 1024);
        assert!(!handler.has_pending_compile());

        // Oversized (> 16 MiB) must be rejected cleanly
        handler.update_keymap(&owned, 32 * 1024 * 1024);
        assert!(!handler.has_pending_compile());
    }

    #[test]
    fn test_consecutive_update_keymap_supersedes_without_blocking_and_uses_latest() {
        use std::io::Write;
        use std::os::fd::{FromRawFd, IntoRawFd};

        const KM_X: &str = r#"xkb_keymap {
            xkb_keycodes "evdev" { <AD01> = 24; };
            xkb_types "complete" {
                type "ALPHABETIC" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Caps"; };
            };
            xkb_compatibility "complete" {};
            xkb_symbols "pc" { key <AD01> { type = "ALPHABETIC", symbols[Group1] = [ x, X ] }; };
        };"#;
        const KM_Q: &str = r#"xkb_keymap {
            xkb_keycodes "evdev" { <AD01> = 24; };
            xkb_types "complete" {
                type "ALPHABETIC" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Caps"; };
            };
            xkb_compatibility "complete" {};
            xkb_symbols "pc" { key <AD01> { type = "ALPHABETIC", symbols[Group1] = [ q, Q ] }; };
        };"#;

        let make_fd = |data: &[u8]| {
            let mut tmp = tempfile::tempfile().unwrap();
            tmp.write_all(data).unwrap();
            tmp.flush().unwrap();
            unsafe { std::os::fd::OwnedFd::from_raw_fd(tmp.into_raw_fd()) }
        };

        let fd1 = make_fd(KM_X.as_bytes());
        let fd2 = make_fd(KM_Q.as_bytes());

        let mut handler = XkbHandler::new();
        handler.update_keymap(&fd1, KM_X.len() as u32);
        handler.update_keymap(&fd2, KM_Q.len() as u32);

        let (key, text, _, _) = handler.translate_key(16, ModifiersState::empty());
        assert_eq!(key, Some(Key::Character("q".to_string())));
        assert_eq!(text, Some("q".to_string()));
    }

    #[test]
    fn test_kbvm_unknown_system_keysyms_compile_and_filter_properly() {
        use kbvm::xkb::diagnostic::{DiagnosticHandler, DiagnosticKind};

        assert!(WaylandKeymapDiagnosticHandler.filter(DiagnosticKind::UnknownKeysym, false));
        assert!(!WaylandKeymapDiagnosticHandler.filter(DiagnosticKind::UnknownKeysym, true));

        const KEYMAP_WITH_TRUNCATED_KEYSYMS: &str = r#"
xkb_keymap {
    xkb_keycodes {
        minimum = 8;
        maximum = 700;
        <AC01> = 38;
        <I618> = 618;
        <I619> = 619;
    };
    xkb_types {
        type "ALPHABETIC" {
            modifiers = Shift;
            map[Shift] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Caps";
        };
    };
    xkb_compat {};
    xkb_symbols {
        key <AC01> {
            type = "ALPHABETIC",
            symbols[Group1] = [ a, A ]
        };
        key <I618> { [ XF86KbdInputAssistPrevgrou ] };
        key <I619> { [ XF86KbdInputAssistNextgrou ] };
    };
};
"#;

        let table = compile_keymap_lookup_table(KEYMAP_WITH_TRUNCATED_KEYSYMS.as_bytes())
            .expect("unknown system keysyms must not fail keymap compilation");
        let mut handler = XkbHandler::new();
        handler.lookup_table = Some(table);

        let (key, text, repeats, _) = handler.translate_key(30, ModifiersState::empty());
        assert_eq!(key, Some(Key::Character("a".to_string())));
        assert_eq!(text, Some("a".to_string()));
        assert!(repeats);
    }
}
