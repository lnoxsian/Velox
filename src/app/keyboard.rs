use crate::app::app::WindowState;
use crate::app::split::FocusDirection;
use crate::window::event::{Key, KeypadKey, ModifiersState, NamedKey};

impl WindowState {
    pub fn handle_keyboard_input(
        &mut self,
        logical_key: &Key,
        text: Option<&str>,
        modifiers: ModifiersState,
    ) -> bool {
        if self.tabs.is_empty() || self.should_close {
            return false;
        }
        self.mark_interaction();

        log::debug!(
            "handle_keyboard_input: logical_key={:?}, text={:?}, modifiers={:?}",
            logical_key,
            text,
            modifiers
        );

        // ── 0. Confirm Exit Modal Keyboard Handling ───────────────────────────
        if self.confirm_exit_dialog.is_some() {
            let no_mods =
                !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key();
            match logical_key {
                Key::Character(s) if no_mods && s.eq_ignore_ascii_case("y") => {
                    self.confirm_window_close();
                }
                Key::Character(s) if no_mods && s.eq_ignore_ascii_case("n") => {
                    self.dismiss_confirm_exit_dialog();
                }
                Key::Named(NamedKey::Escape) => {
                    self.dismiss_confirm_exit_dialog();
                }
                Key::Named(NamedKey::ArrowLeft)
                | Key::Named(NamedKey::ArrowRight)
                | Key::Named(NamedKey::Tab) => {
                    if let Some(ref mut dlg) = self.confirm_exit_dialog {
                        dlg.selected_yes = !dlg.selected_yes;
                    }
                    self.needs_redraw = true;
                }
                Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Space) => {
                    let confirm_yes = self
                        .confirm_exit_dialog
                        .as_ref()
                        .is_some_and(|d| d.selected_yes);
                    if confirm_yes {
                        self.confirm_window_close();
                    } else {
                        self.dismiss_confirm_exit_dialog();
                    }
                }
                _ => {}
            }
            return false;
        }

        // ── 0.5 In-Terminal Search Overlay Keyboard Handling ──────────────────
        if self.search.is_open {
            if let Key::Named(NamedKey::Escape) = logical_key {
                self.close_search();
                return false;
            }

            if matches!(logical_key, Key::Named(NamedKey::Enter)) {
                self.navigate_search_match(modifiers.shift_key());
                return false;
            }

            if modifiers.control_key() && !modifiers.alt_key() {
                if let Key::Character(s) = logical_key {
                    if s.eq_ignore_ascii_case("f") {
                        self.navigate_search_match(modifiers.shift_key());
                        return false;
                    }
                }
            }

            match logical_key {
                Key::Named(NamedKey::ArrowLeft) => {
                    self.search.move_cursor_left();
                    self.needs_redraw = true;
                    return false;
                }
                Key::Named(NamedKey::ArrowRight) => {
                    self.search.move_cursor_right();
                    self.needs_redraw = true;
                    return false;
                }
                Key::Named(NamedKey::Home) => {
                    self.search.move_cursor_home();
                    self.needs_redraw = true;
                    return false;
                }
                Key::Named(NamedKey::End) => {
                    self.search.move_cursor_end();
                    self.needs_redraw = true;
                    return false;
                }
                Key::Named(NamedKey::Backspace) => {
                    self.mark_search_damage(&[]);
                    self.search.backspace();
                    self.recompute_search_matches();
                    self.jump_to_search_match();
                    self.mark_search_damage(&[]);
                    self.needs_redraw = true;
                    return false;
                }
                Key::Named(NamedKey::Delete) => {
                    self.mark_search_damage(&[]);
                    self.search.delete();
                    self.recompute_search_matches();
                    self.jump_to_search_match();
                    self.mark_search_damage(&[]);
                    self.needs_redraw = true;
                    return false;
                }
                _ => {}
            }

            if !modifiers.control_key() && !modifiers.alt_key() {
                let chars: Option<smallvec::SmallVec<[char; 4]>> = if let Some(t) = text {
                    if !t.is_empty() {
                        Some(t.chars().collect())
                    } else {
                        None
                    }
                } else if let Key::Character(s) = logical_key {
                    Some(s.chars().collect())
                } else if let Key::Named(NamedKey::Space) = logical_key {
                    Some(smallvec::smallvec![' '])
                } else {
                    None
                };

                if let Some(chs) = chars {
                    self.mark_search_damage(&[]);
                    for ch in chs {
                        self.search.insert_char(ch);
                    }
                    self.recompute_search_matches();
                    self.jump_to_search_match();
                    self.mark_search_damage(&[]);
                    self.needs_redraw = true;
                    return false;
                }
            }

            return false;
        }

        // Escape dismisses any active alert banner (when search overlay is not open)
        if let Key::Named(NamedKey::Escape) = logical_key {
            if self.banner.is_some() {
                self.banner = None;
                self.sync_active_tab_layout();
                self.renderer.damage.mark_all();
                self.content_dirty = true;
                self.needs_redraw = true;
                return true;
            }
        }

        // ── 1. Velox-Owned Shortcuts ──────────────────────────────────────────
        let has_ctrl = modifiers.control_key();
        let has_alt = modifiers.alt_key();
        let has_shift = modifiers.shift_key();

        // Fast path: if neither Ctrl nor Alt is held, check Shift-only Velox shortcuts
        if !has_ctrl && !has_alt {
            if has_shift {
                match logical_key {
                    Key::Named(NamedKey::PageUp)
                    | Key::Named(NamedKey::PageDown)
                    | Key::Named(NamedKey::Home)
                    | Key::Named(NamedKey::End) => {
                        let active_pane = self.active_pane_mut();
                        active_pane.smooth_scroll.reset();
                        active_pane.active_command_nav_id = None;
                        let active_grid = active_pane.terminal.active_grid_mut();
                        match logical_key {
                            Key::Named(NamedKey::PageUp) => {
                                let history_len = active_grid.scrollback.len();
                                active_grid.scroll_offset = (active_grid.scroll_offset
                                    + active_grid.height / 2)
                                    .min(history_len);
                                log::debug!("Velox shortcut: scroll half page up");
                            }
                            Key::Named(NamedKey::PageDown) => {
                                active_grid.scroll_offset = active_grid
                                    .scroll_offset
                                    .saturating_sub(active_grid.height / 2);
                                log::debug!("Velox shortcut: scroll half page down");
                            }
                            Key::Named(NamedKey::Home) => {
                                let history_len = active_grid.scrollback.len();
                                active_grid.scroll_offset = history_len;
                                log::debug!("Velox shortcut: scroll to top of history");
                            }
                            Key::Named(NamedKey::End) => {
                                active_grid.scroll_offset = 0;
                                log::debug!("Velox shortcut: scroll to bottom of history");
                            }
                            _ => {}
                        }
                        active_grid.damage.mark_all();
                        self.needs_redraw = true;
                        return false;
                    }
                    Key::Named(NamedKey::Insert) => {
                        if self.paste_clipboard() {
                            if self.hide_mouse_on_typing {
                                self.hide_mouse();
                            }
                            log::debug!("Velox shortcut: paste (Shift+Insert)");
                            return true;
                        }
                        return false;
                    }
                    _ => {}
                }
            }
            // All other unmodified or Shift-only keystrokes bypass remaining shortcut matchers!
        } else {
            // Split Pane Divider Resizing (Ctrl+Alt+Arrows without Shift)
            if has_ctrl && has_alt && !has_shift {
                match logical_key {
                    Key::Named(NamedKey::ArrowLeft) | Key::Named(NamedKey::ArrowUp) => {
                        if self.adjust_active_split_ratio(-0.05) {
                            log::debug!("Velox shortcut: split resize -0.05");
                            return false;
                        }
                    }
                    Key::Named(NamedKey::ArrowRight) | Key::Named(NamedKey::ArrowDown) => {
                        if self.adjust_active_split_ratio(0.05) {
                            log::debug!("Velox shortcut: split resize +0.05");
                            return false;
                        }
                    }
                    _ => {}
                }
            }

            // Split Pane Navigation (Alt+Arrows without Ctrl/Shift)
            if has_alt && !has_ctrl && !has_shift {
                match logical_key {
                    Key::Named(NamedKey::ArrowLeft) => {
                        if self.focus_direction(FocusDirection::Left) {
                            log::debug!("Velox shortcut: focus left");
                            return false;
                        }
                    }
                    Key::Named(NamedKey::ArrowRight) => {
                        if self.focus_direction(FocusDirection::Right) {
                            log::debug!("Velox shortcut: focus right");
                            return false;
                        }
                    }
                    Key::Named(NamedKey::ArrowUp) => {
                        if self.focus_direction(FocusDirection::Up) {
                            log::debug!("Velox shortcut: focus up");
                            return false;
                        }
                    }
                    Key::Named(NamedKey::ArrowDown) => {
                        if self.focus_direction(FocusDirection::Down) {
                            log::debug!("Velox shortcut: focus down");
                            return false;
                        }
                    }
                    _ => {}
                }

                // Alt+1 .. Alt+9: Switch to Tab N
                if let Key::Character(s) = logical_key {
                    if s.len() == 1 {
                        let ch = s.chars().next().unwrap();
                        if ('1'..='9').contains(&ch) {
                            let idx = (ch as usize) - ('1' as usize);
                            self.switch_tab(idx);
                            log::debug!("Velox shortcut: switch to tab {}", idx);
                            return false;
                        }
                    }
                }
            }

            // Tab Management & Split Shortcuts (Ctrl+Shift without Alt)
            if has_ctrl && has_shift && !has_alt {
                if let Key::Character(s) = &logical_key {
                    if s.len() == 1 {
                        let ch = s.as_bytes()[0].to_ascii_lowercase();
                        match ch {
                            b't' => {
                                self.create_tab(None, None, None, None);
                                log::debug!("Velox shortcut: create tab");
                                return false;
                            }
                            b'w' => {
                                if self.close_pane() {
                                    self.should_close = true;
                                }
                                log::debug!("Velox shortcut: close pane");
                                return false;
                            }
                            b'o' | b'h' => {
                                self.split_horizontal();
                                log::debug!("Velox shortcut: split horizontal");
                                return false;
                            }
                            b'e' | b'd' => {
                                self.split_vertical();
                                log::debug!("Velox shortcut: split vertical");
                                return false;
                            }
                            b'n' => {
                                self.focus_next_pane();
                                log::debug!("Velox shortcut: focus next pane");
                                return false;
                            }
                            b'p' => {
                                self.focus_previous_pane();
                                log::debug!("Velox shortcut: focus previous pane");
                                return false;
                            }
                            b'z' => {
                                let moved = self.navigate_command_prompt(true);
                                log::debug!("Velox shortcut: previous command prompt (moved={moved})");
                                return false;
                            }
                            b'x' => {
                                let moved = self.navigate_command_prompt(false);
                                log::debug!("Velox shortcut: next command prompt (moved={moved})");
                                return false;
                            }
                            b'g' => {
                                let selected = self.select_active_command_output();
                                log::debug!("Velox shortcut: select command output (selected={selected})");
                                return false;
                            }
                            b'c' => {
                                let active_pane = self.active_pane();
                                let active_grid = active_pane.terminal.active_grid();
                                let text = if active_grid.selection.active
                                    && !active_grid.selection.is_empty()
                                {
                                    active_grid.extract_selection_text()
                                } else {
                                    let lines: Vec<String> = (0..active_grid.height)
                                        .map(|y| {
                                            (0..active_grid.width)
                                                .map(|x| {
                                                    active_grid.cells[y * active_grid.width + x]
                                                        .character
                                                })
                                                .collect::<String>()
                                                .trim_end()
                                                .to_string()
                                        })
                                        .collect();
                                    if let Some(idx) = lines.iter().rposition(|l| !l.is_empty()) {
                                        lines[..=idx].join("\n")
                                    } else {
                                        String::new()
                                    }
                                };
                                if !text.is_empty() {
                                    crate::clipboard::clipboard::copy(text);
                                }
                                log::debug!("Velox shortcut: copy");
                                return false;
                            }
                            b'v' => {
                                if self.paste_clipboard() {
                                    if self.hide_mouse_on_typing {
                                        self.hide_mouse();
                                    }
                                    log::debug!("Velox shortcut: paste");
                                    return true;
                                }
                                return false;
                            }
                            b'+' => {
                                let active_size = self.active_pane().font_size;
                                let new_size = active_size + 1.0;
                                self.set_font_size(new_size);
                                log::debug!("Velox shortcut: zoom in");
                                return false;
                            }
                            b']' | b'}' => {
                                self.next_tab();
                                log::debug!("Velox shortcut: next tab");
                                return false;
                            }
                            b'[' | b'{' => {
                                self.prev_tab();
                                log::debug!("Velox shortcut: prev tab");
                                return false;
                            }
                            _ => {}
                        }
                    }
                }

                match logical_key {
                    Key::Named(NamedKey::Tab) => {
                        self.prev_tab();
                        log::debug!("Velox shortcut: prev tab (Ctrl+Shift+Tab)");
                        return false;
                    }
                    Key::Keypad(KeypadKey::Plus) => {
                        let active_size = self.active_pane().font_size;
                        let new_size = active_size + 1.0;
                        self.set_font_size(new_size);
                        log::debug!("Velox shortcut: zoom in");
                        return false;
                    }
                    Key::Named(NamedKey::ArrowLeft) => {
                        if self.active_tab_index > 0 {
                            self.move_tab(self.active_tab_index, self.active_tab_index - 1);
                        }
                        log::debug!("Velox shortcut: move tab left");
                        return false;
                    }
                    Key::Named(NamedKey::ArrowRight) => {
                        if self.active_tab_index + 1 < self.tabs.len() {
                            self.move_tab(self.active_tab_index, self.active_tab_index + 1);
                        }
                        log::debug!("Velox shortcut: move tab right");
                        return false;
                    }
                    _ => {}
                }
            }

            // Single Ctrl shortcuts (Ctrl without Shift or Alt)
            if has_ctrl && !has_shift && !has_alt {
                if matches!(logical_key, Key::Named(NamedKey::Insert)) {
                    let active_pane = self.active_pane();
                    let active_grid = active_pane.terminal.active_grid();
                    let text = if active_grid.selection.active && !active_grid.selection.is_empty()
                    {
                        active_grid.extract_selection_text()
                    } else {
                        let lines: Vec<String> = (0..active_grid.height)
                            .map(|y| {
                                (0..active_grid.width)
                                    .map(|x| active_grid.cells[y * active_grid.width + x].character)
                                    .collect::<String>()
                                    .trim_end()
                                    .to_string()
                            })
                            .collect();
                        if let Some(idx) = lines.iter().rposition(|l| !l.is_empty()) {
                            lines[..=idx].join("\n")
                        } else {
                            String::new()
                        }
                    };
                    if !text.is_empty() {
                        crate::clipboard::clipboard::copy(text);
                    }
                    log::debug!("Velox shortcut: copy (Ctrl+Insert)");
                    return false;
                }

                match logical_key {
                    Key::Named(NamedKey::Tab) | Key::Named(NamedKey::PageDown) => {
                        self.next_tab();
                        log::debug!("Velox shortcut: next tab (Ctrl+Tab/PageDown)");
                        return false;
                    }
                    Key::Named(NamedKey::PageUp) => {
                        self.prev_tab();
                        log::debug!("Velox shortcut: prev tab (Ctrl+PageUp)");
                        return false;
                    }
                    Key::Keypad(KeypadKey::Plus) => {
                        let active_size = self.active_pane().font_size;
                        let new_size = active_size + 1.0;
                        self.set_font_size(new_size);
                        log::debug!("Velox shortcut: zoom in");
                        return false;
                    }
                    Key::Keypad(KeypadKey::Minus) => {
                        let active_size = self.active_pane().font_size;
                        let new_size = active_size - 1.0;
                        self.set_font_size(new_size);
                        log::debug!("Velox shortcut: zoom out");
                        return false;
                    }
                    Key::Keypad(KeypadKey::Num0) => {
                        let new_size = self.default_font_size;
                        self.set_font_size(new_size);
                        log::debug!("Velox shortcut: reset zoom");
                        return false;
                    }
                    _ => {}
                }

                if let Key::Character(s) = logical_key {
                    match s.as_str() {
                        "f" | "F" => {
                            let active_pane_id = self.active_pane().id;
                            if let Some(tab) = self.tabs.get_mut(self.active_tab_index) {
                                if let Some(pane) = tab.tree.find_pane_mut(tab.active_pane_id) {
                                    pane.smooth_scroll.reset();
                                    let active_grid = pane.terminal.active_grid_mut();
                                    if active_grid.scroll_offset > 0 {
                                        active_grid.scroll_offset = 0;
                                        active_grid.damage.mark_all();
                                    }
                                }
                            }
                            self.search.open(active_pane_id);
                            self.recompute_search_matches();
                            self.jump_to_search_match();
                            self.mark_search_damage(&[]);
                            self.needs_redraw = true;
                            log::debug!("Velox shortcut: open search (Ctrl+F)");
                            return false;
                        }
                        "-" => {
                            let active_size = self.active_pane().font_size;
                            let new_size = active_size - 1.0;
                            self.set_font_size(new_size);
                            log::debug!("Velox shortcut: zoom out");
                            return false;
                        }
                        "0" => {
                            let new_size = self.default_font_size;
                            self.set_font_size(new_size);
                            log::debug!("Velox shortcut: reset zoom");
                            return false;
                        }
                        _ => {}
                    }
                }
            }
        }

        // ── 2. PTY Input Translation and Dispatch ─────────────────────────────
        let (cursor_keys_mode, keypad_application_mode, kitty_flags, scroll_on_keystroke) = {
            let active_term = &self.active_pane().terminal;
            (
                active_term.cursor_keys_mode,
                active_term.keypad_application_mode,
                active_term.kitty_keyboard_flags,
                active_term.scroll_on_keystroke,
            )
        };
        if let Some(bytes) = crate::input::keyboard::translate_key(
            logical_key,
            text,
            modifiers,
            cursor_keys_mode,
            keypad_application_mode,
            kitty_flags,
        ) {
            log::debug!("PTY write: {} bytes: {:?}", bytes.len(), bytes.as_slice());
            let active_pane = self.active_pane_mut();
            let active_grid = active_pane.terminal.active_grid_mut();
            let mut redraw = false;
            if active_grid.selection.active {
                active_grid.selection.clear();
                redraw = true;
            }
            active_pane.active_command_nav_id = None;
            if scroll_on_keystroke
                && (active_grid.scroll_offset > 0
                    || active_pane.smooth_scroll.subpixel_px != 0.0
                    || active_pane.smooth_scroll.anim_offset_px != 0.0)
            {
                active_grid.scroll_offset = 0;
                active_grid.damage.mark_all();
                active_pane.smooth_scroll.reset();
                redraw = true;
            }
            self.write_to_active_pane(bytes.to_vec());
            self.last_key_instant = std::time::Instant::now();
            self.pending_key_echo_draw = true;
            self.mark_interaction();
            if self.hide_mouse_on_typing {
                self.hide_mouse();
            }
            if redraw {
                self.content_dirty = true;
                self.needs_redraw = true;
            }
            return true;
        }

        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::master::PtyMaster;
    use std::sync::Arc;

    fn create_test_pty_pipe() -> (Arc<PtyMaster>, std::os::fd::OwnedFd) {
        let mut fds = [0; 2];
        unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let flags = libc::fcntl(fds[0], libc::F_GETFL);
            libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK);
            use std::os::fd::FromRawFd;
            let read_end = std::os::fd::OwnedFd::from_raw_fd(fds[0]);
            let pty = Arc::new(PtyMaster::new(fds[1], None));
            (pty, read_end)
        }
    }

    fn read_pty_output(fd: &std::os::fd::OwnedFd) -> Vec<u8> {
        use std::os::fd::AsRawFd;
        let mut buf = [0u8; 1024];
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n > 0 {
            buf[..n as usize].to_vec()
        } else {
            Vec::new()
        }
    }

    #[test]
    fn test_ctrl_tab_and_ctrl_shift_tab_consumed() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Ctrl+Tab consumed for next tab
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::Tab), None, ModifiersState::CONTROL);
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");

        // Ctrl+Shift+Tab consumed for prev tab
        let handled = ws.handle_keyboard_input(
            &Key::Named(NamedKey::Tab),
            None,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
    }

    #[test]
    fn test_ctrl_shift_c_and_v_shortcuts() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Ctrl+Shift+C consumed for copy
        let handled = ws.handle_keyboard_input(
            &Key::Character("c".to_string()),
            Some("c"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
    }

    #[test]
    fn test_alt_arrow_falls_through_on_single_pane() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Alt+ArrowLeft forwards to PTY when there is no neighboring pane
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::ArrowLeft), None, ModifiersState::ALT);
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"\x1b[1;3D");

        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::ArrowUp), None, ModifiersState::ALT);
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"\x1b[1;3A");
    }

    #[test]
    fn test_ctrl_alt_arrow_falls_through_on_single_pane() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Ctrl+Alt+ArrowLeft forwards to PTY when there are no split panes
        let handled = ws.handle_keyboard_input(
            &Key::Named(NamedKey::ArrowLeft),
            None,
            ModifiersState::CONTROL | ModifiersState::ALT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"\x1b[1;7D");
    }

    #[test]
    fn test_ctrl_c_selection_copy_vs_sigint() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // When NO selection is active, Ctrl+C sends SIGINT (0x03)
        let handled = ws.handle_keyboard_input(
            &Key::Character("c".to_string()),
            Some("c"),
            ModifiersState::CONTROL,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[3]);

        // When selection IS active and non-empty, Ctrl+C still sends SIGINT (0x03) and clears selection
        {
            let grid = ws.active_pane_mut().terminal.active_grid_mut();
            grid.selection.start_selection(0, 0);
            grid.selection.update_selection(5, 0);
        }
        let handled = ws.handle_keyboard_input(
            &Key::Character("c".to_string()),
            Some("c"),
            ModifiersState::CONTROL,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[3]);
        assert!(!ws.active_pane().terminal.active_grid().selection.active);
    }

    #[test]
    fn test_insert_shortcuts() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Ctrl+Insert is consumed for copy
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::Insert), None, ModifiersState::CONTROL);
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
    }

    #[test]
    fn test_shift_home_and_end() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Shift+Home consumed for scroll to top
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::Home), None, ModifiersState::SHIFT);
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");

        // Shift+End consumed for scroll to bottom
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::End), None, ModifiersState::SHIFT);
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
    }

    #[test]
    fn test_unbound_combinations_forwarded_to_pty() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Ctrl+Shift+R passes through to PTY as 0x12 (^R)
        let handled = ws.handle_keyboard_input(
            &Key::Character("r".to_string()),
            Some("r"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[18]);

        // Shift+Tab passes through to PTY as ESC [ Z
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::Tab), None, ModifiersState::SHIFT);
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"\x1b[Z");

        // Ctrl+Shift+Up passes through to PTY as ESC [ 1;6 A
        let handled = ws.handle_keyboard_input(
            &Key::Named(NamedKey::ArrowUp),
            None,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"\x1b[1;6A");

        // Alt+x passes through to PTY as ESC x
        let handled = ws.handle_keyboard_input(
            &Key::Character("x".to_string()),
            Some("x"),
            ModifiersState::ALT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"\x1bx");

        // Ctrl+k passes through to PTY as 0x0b (^K)
        let handled = ws.handle_keyboard_input(
            &Key::Character("k".to_string()),
            Some("k"),
            ModifiersState::CONTROL,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[11]);
    }

    #[test]
    fn test_zoom_shortcuts() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);
        let base_size = ws.active_pane().font_size;

        // Ctrl + + (does NOT zoom in, passes through to PTY)
        let _handled = ws.handle_keyboard_input(
            &Key::Character("+".to_string()),
            Some("+"),
            ModifiersState::CONTROL,
        );
        assert_eq!(ws.active_pane().font_size, base_size);
        let _ = read_pty_output(&read_end);

        // Ctrl + Shift + + (zoom in with Shift modifier)
        let handled = ws.handle_keyboard_input(
            &Key::Character("+".to_string()),
            Some("+"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
        assert_eq!(ws.active_pane().font_size, base_size + 1.0);

        // Ctrl + = must NOT zoom in and passes through to PTY
        let _handled = ws.handle_keyboard_input(
            &Key::Character("=".to_string()),
            Some("="),
            ModifiersState::CONTROL,
        );
        assert_eq!(ws.active_pane().font_size, base_size + 1.0);
        let _ = read_pty_output(&read_end);

        // Ctrl + - (zoom out without Shift modifier)
        let handled = ws.handle_keyboard_input(
            &Key::Character("-".to_string()),
            Some("-"),
            ModifiersState::CONTROL,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
        assert_eq!(ws.active_pane().font_size, base_size);

        // Ctrl + _ (e.g. Ctrl + Shift + -) must NOT zoom out and passes through to PTY as 0x1f
        let handled = ws.handle_keyboard_input(
            &Key::Character("_".to_string()),
            Some("_"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[31]);
        assert_eq!(ws.active_pane().font_size, base_size);

        // Keypad Ctrl + - (zoom out)
        let handled = ws.handle_keyboard_input(
            &Key::Keypad(KeypadKey::Minus),
            Some("-"),
            ModifiersState::CONTROL,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
        assert_eq!(ws.active_pane().font_size, base_size - 1.0);

        // Keypad Ctrl + + (zoom in)
        let handled = ws.handle_keyboard_input(
            &Key::Keypad(KeypadKey::Plus),
            Some("+"),
            ModifiersState::CONTROL,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
        assert_eq!(ws.active_pane().font_size, base_size);

        // Ctrl + 0 (reset zoom)
        let handled = ws.handle_keyboard_input(
            &Key::Character("0".to_string()),
            Some("0"),
            ModifiersState::CONTROL,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
        assert_eq!(ws.active_pane().font_size, ws.default_font_size);

        // Zoom in past 100
        for _ in 0..100 {
            ws.handle_keyboard_input(
                &Key::Character("+".to_string()),
                Some("+"),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
            );
        }
        assert!(
            ws.active_pane().font_size > 100.0,
            "Zoom in must not be capped at 70px"
        );

        // Extreme zoom in clamps dynamically so number of rows is 1
        ws.set_font_size(2000.0);
        assert_eq!(
            ws.active_pane().terminal.grid.height,
            1,
            "Zoom in must clamp dynamically so number of rows is 1"
        );

        // Reset zoom again
        ws.handle_keyboard_input(
            &Key::Character("0".to_string()),
            Some("0"),
            ModifiersState::CONTROL,
        );
        assert_eq!(ws.active_pane().font_size, ws.default_font_size);

        // Zoom out down to min_expected (20% of base font size)
        let min_expected = (ws.default_font_size * 0.2).max(1.0);
        for _ in 0..25 {
            ws.handle_keyboard_input(
                &Key::Character("-".to_string()),
                Some("-"),
                ModifiersState::CONTROL,
            );
        }
        assert_eq!(
            ws.active_pane().font_size,
            min_expected,
            "Zoom out must reach minimum scale floor"
        );
    }

    #[test]
    fn test_modifier_only_key_does_not_write_bytes() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Shift pressed alone
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::Shift), None, ModifiersState::SHIFT);
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");

        // Control pressed alone
        let handled = ws.handle_keyboard_input(
            &Key::Named(NamedKey::Control),
            None,
            ModifiersState::CONTROL,
        );
        assert!(!handled);
        assert_eq!(read_pty_output(&read_end), b"");
    }

    #[test]
    fn test_hide_mouse_on_typing_and_unhide_on_motion() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);
        assert!(ws.hide_mouse_on_typing);
        assert!(!ws.mouse_hidden);
        assert!(ws.window.is_cursor_visible());

        // Typing a character key hides the mouse
        let handled = ws.handle_keyboard_input(
            &Key::Character("a".to_string()),
            Some("a"),
            ModifiersState::empty(),
        );
        assert!(handled);
        assert!(ws.mouse_hidden);
        assert!(!ws.window.is_cursor_visible());

        // Moving mouse unhides the cursor
        ws.handle_cursor_moved((150.0, 120.0), ModifiersState::empty());
        assert!(!ws.mouse_hidden);
        assert!(ws.window.is_cursor_visible());
    }

    #[test]
    fn test_hide_mouse_disabled_config() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);
        ws.hide_mouse_on_typing = false;

        let handled = ws.handle_keyboard_input(
            &Key::Character("x".to_string()),
            Some("x"),
            ModifiersState::empty(),
        );
        assert!(handled);
        assert!(!ws.mouse_hidden);
        assert!(ws.window.is_cursor_visible());
    }

    #[test]
    fn test_unhide_mouse_on_click_and_wheel() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Hide mouse by typing
        ws.handle_keyboard_input(
            &Key::Character("z".to_string()),
            Some("z"),
            ModifiersState::empty(),
        );
        assert!(ws.mouse_hidden);
        assert!(!ws.window.is_cursor_visible());

        // Unhide on click
        ws.handle_mouse_input(
            crate::window::event::ElementState::Pressed,
            crate::window::event::MouseButton::Left,
            ModifiersState::empty(),
        );
        assert!(!ws.mouse_hidden);
        assert!(ws.window.is_cursor_visible());

        // Hide again
        ws.handle_keyboard_input(
            &Key::Character("k".to_string()),
            Some("k"),
            ModifiersState::empty(),
        );
        assert!(ws.mouse_hidden);
        assert!(!ws.window.is_cursor_visible());

        // Unhide on mouse wheel scroll
        ws.handle_mouse_wheel(1.0, ModifiersState::empty());
        assert!(!ws.mouse_hidden);
        assert!(ws.window.is_cursor_visible());
    }

    #[test]
    fn test_modifiers_do_not_unhide_or_hide_mouse() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // Pressing modifier alone does not hide mouse
        ws.handle_keyboard_input(&Key::Named(NamedKey::Shift), None, ModifiersState::SHIFT);
        assert!(!ws.mouse_hidden);
        assert!(ws.window.is_cursor_visible());

        // Now hide mouse by typing
        ws.handle_keyboard_input(
            &Key::Character("b".to_string()),
            Some("b"),
            ModifiersState::empty(),
        );
        assert!(ws.mouse_hidden);
        assert!(!ws.window.is_cursor_visible());

        // Modifier change with identical cursor coordinates (e.g. typing capital letter with Shift)
        // must NOT unhide the mouse!
        ws.handle_cursor_moved((ws.mouse_x, ws.mouse_y), ModifiersState::SHIFT);
        assert!(ws.mouse_hidden);
        assert!(!ws.window.is_cursor_visible());
    }

    #[test]
    fn test_backspace_with_shift_erases_backward() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // When user types capitalized text and hits Backspace with Shift held down:
        let handled = ws.handle_keyboard_input(
            &Key::Named(NamedKey::Backspace),
            None,
            ModifiersState::SHIFT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[127]);

        // When Backspace arrives with XKB text "\x08", it must still write 0x7f (DEL) to erase
        let handled = ws.handle_keyboard_input(
            &Key::Named(NamedKey::Backspace),
            Some("\x08"),
            ModifiersState::SHIFT,
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[127]);

        // Alt + Backspace writes ESC DEL
        let handled =
            ws.handle_keyboard_input(&Key::Named(NamedKey::Backspace), None, ModifiersState::ALT);
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), &[27, 127]);
    }

    #[test]
    fn test_single_key_press_uniform_and_consistent() {
        let (pty, read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 24);

        // A single key press produces exactly one single byte (no pair repetition)
        let handled = ws.handle_keyboard_input(
            &Key::Character("a".to_string()),
            Some("a"),
            ModifiersState::empty(),
        );
        assert!(handled);
        assert_eq!(read_pty_output(&read_end), b"a");

        // Subsequent single keystrokes remain uniform and consistent
        let handled2 = ws.handle_keyboard_input(
            &Key::Character("b".to_string()),
            Some("b"),
            ModifiersState::empty(),
        );
        assert!(handled2);
        assert_eq!(read_pty_output(&read_end), b"b");
    }

    #[test]
    fn test_command_navigation_steps_one_prompt_at_a_time_visibly() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 6);

        // No-op when no command blocks exist
        let handled = ws.handle_keyboard_input(
            &Key::Character("Z".to_string()),
            Some("Z"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert!(!handled);
        assert_eq!(ws.active_pane().terminal.grid.scroll_offset, 0);

        // 5 prompts: p0=row0, p1=row2, p2=row4, p3=row6, p4=row8 (active bottom prompt)
        // history_len = 3, height = 6 -> live screen covers rows 3..9.
        // Every Ctrl+Shift+Z must VISIBLY scroll its target prompt to the top row (not skip!).
        {
            let term = &mut ws.active_pane_mut().terminal;
            for i in 0..4 {
                term.feed(
                    format!(
                        "\x1b]133;A\x07p{i}> \x1b]133;B\x07cmd{i}\r\n\x1b]133;C\x07out{i}\r\n\x1b]133;D;0\x07"
                    )
                    .as_bytes(),
                );
            }
            term.feed(b"\x1b]133;A\x07p4> \x1b]133;B\x07");
        }
        let sb_len = ws.active_pane().terminal.grid.scrollback.len();
        assert_eq!(sb_len, 3);

        // Step UP relative to view_top (3): zero dead presses!
        // Press 1 -> p1 (row 2) offset=1
        // Press 2 -> p0 (row 0) offset=3
        // Press 3 -> clamped at p0 (offset=3)
        let mut up_steps = Vec::new();
        for _ in 0..3 {
            ws.handle_keyboard_input(
                &Key::Character("Z".to_string()),
                Some("Z"),
                ModifiersState::CONTROL | ModifiersState::SHIFT,
            );
            let p = ws.active_pane();
            up_steps.push((p.active_command_nav_id, p.terminal.grid.scroll_offset));
        }
        assert_eq!(up_steps, vec![(Some(2), 1), (Some(1), 3), (Some(1), 3)]);

        // Now verify scrollback prompts aligned to viewport TOP row with STRICTLY changing scroll_offset:
        let (pty_tall, _r) = create_test_pty_pipe();
        let mut ws_tall = WindowState::create_test_window_state(pty_tall, 80, 10);
        {
            let term = &mut ws_tall.active_pane_mut().terminal;
            for i in 0..5 {
                term.feed(
                    format!("\x1b]133;A\x07PROMPT_{i}> \x1b]133;B\x07cmd\r\n\x1b]133;C\x07")
                        .as_bytes(),
                );
                for j in 0..3 {
                    term.feed(format!("out_{i}_{j}\r\n").as_bytes());
                }
                term.feed(b"\x1b]133;D;0\x07");
            }
            term.feed(b"\x1b]133;A\x07LIVE> \x1b]133;B\x07");
        }
        let sb = ws_tall.active_pane().terminal.grid.scrollback.len();
        let mut prev_offset = 0usize;
        let mut seen_ids = Vec::new();
        while ws_tall.navigate_command_prompt(true) {
            let p = ws_tall.active_pane();
            let offset = p.terminal.grid.scroll_offset;
            assert!(
                offset > prev_offset,
                "Every Ctrl+Shift+Z must strictly increase scroll_offset (prev={prev_offset}, got={offset}, sb={sb})"
            );
            prev_offset = offset;
            let id = p.active_command_nav_id.unwrap();
            let top_text = p
                .terminal
                .grid
                .with_display_row_slice(0, |cells| {
                    cells.iter().map(|c| c.character).collect::<String>()
                })
                .unwrap_or_default();
            assert!(
                top_text.starts_with(&format!("PROMPT_{}", id - 1)),
                "Expected PROMPT_{} at top row, got {:?} (offset={offset}, sb={sb})",
                id - 1,
                top_text.trim_end()
            );
            seen_ids.push(id);
        }
        assert!(seen_ids.len() >= 3);
        assert!(seen_ids.windows(2).all(|w| w[0] == w[1] + 1));

        // Select output of p0 with Ctrl+Shift+G
        ws.handle_keyboard_input(
            &Key::Character("G".to_string()),
            Some("G"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert_eq!(
            ws.active_pane().terminal.grid.extract_selection_text(),
            "out0"
        );

        // Step DOWN to p1 with Ctrl+Shift+X and select "out1"
        ws.handle_keyboard_input(
            &Key::Character("X".to_string()),
            Some("X"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert_eq!(ws.active_pane().active_command_nav_id, Some(2));
        assert_eq!(ws.active_pane().terminal.grid.scroll_offset, 1);
        ws.handle_keyboard_input(
            &Key::Character("G".to_string()),
            Some("G"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert_eq!(
            ws.active_pane().terminal.grid.extract_selection_text(),
            "out1"
        );

        // Next Ctrl+Shift+X returns straight to live bottom (offset=0, nav_id=None); extra X is no-op
        ws.handle_keyboard_input(
            &Key::Character("X".to_string()),
            Some("X"),
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        );
        assert_eq!(ws.active_pane().terminal.grid.scroll_offset, 0);
        assert_eq!(ws.active_pane().active_command_nav_id, None);
        assert!(!ws.navigate_command_prompt(false));
    }

    #[test]
    fn test_command_navigation_is_pane_local() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 6);
        let pane1_id = ws.active_pane().id;

        {
            let term = &mut ws.active_pane_mut().terminal;
            for i in 0..5 {
                term.feed(
                    format!(
                        "\x1b]133;A\x07p1_{i}> \x1b]133;C\x07pane1_out_{i}\r\n\x1b]133;D;0\x07"
                    )
                    .as_bytes(),
                );
            }
        }

        let (pty2, _read_end2) = create_test_pty_pipe();
        let mut term2 = crate::terminal::terminal::Terminal::new(80, 6);
        term2.feed(b"\x1b]133;A\x07p2_0> \x1b]133;C\x07pane2_out_0\r\n\x1b]133;D;0\x07");
        let pane2_id = ws.next_pane_id;
        ws.next_pane_id += 1;
        let pane2 = crate::app::pane::Pane::new(pane2_id, pty2, term2, ws.default_font_size, false);
        let split_id = ws.next_split_id;
        ws.next_split_id += 1;
        let tab = ws.active_tab_mut();
        tab.tree.split_pane(
            pane1_id,
            pane2,
            crate::app::split::SplitDirection::Vertical,
            0.5,
            split_id,
        );
        tab.active_pane_id = pane2_id;

        assert!(ws.select_active_command_output());
        let tab = &ws.tabs[ws.active_tab_index];
        assert_eq!(
            tab.tree
                .find_pane(pane2_id)
                .unwrap()
                .terminal
                .grid
                .extract_selection_text(),
            "pane2_out_0"
        );
        assert!(!tab.tree.find_pane(pane1_id).unwrap().terminal.grid.selection.active);
        assert_eq!(
            tab.tree.find_pane(pane1_id).unwrap().terminal.grid.scroll_offset,
            0
        );
        assert_eq!(
            tab.tree.find_pane(pane1_id).unwrap().active_command_nav_id,
            None
        );
    }

    #[test]
    fn test_fish_eza_tree_stream_with_csi0j_redraw() {
        let feed_fish_eza = |term: &mut crate::terminal::terminal::Terminal| {
            term.feed(
                b"\x1b[?u\x1b[>0q\x1b]11;?\x1b\\\x1b[?1049h\x1bP+q696e646e\x1b\\\x1bP+q71756572792d6f732d6e616d65\x1b\\\x1b[?1049l\x1b[0c",
            );
            term.feed(b"\x1b[?2004h\x1b[?2031h\x1b[=5u");
            term.feed(b"\x1b]133;A;click_events=1\x1b\\\x1b[92muser\x1b[m@host ~> \x1b]133;B\x1b\\");
            term.feed(b"\r\x1b[J\x1b[92muser\x1b[m@host ~> lt\r\n");
            term.feed(b"\x1b]133;C;cmdline_url=eza%20--tree\x1b\\\x1b]0;eza --tree\x1b\\");
            for i in 0..11_435 {
                term.feed(
                    format!(
                        "\x1b[1;90m\u{2502}   \u{251c}\u{2500}\u{2500} \x1b[0m\x1b[38;2;100;180;255m\u{e5ff} \x1b[1mitem_{i}_\u{4e2d}\x1b[0m\r\n"
                    )
                    .as_bytes(),
                );
            }
            term.feed("\x1b]133;D;0\x1b\\\x1b[?25h\x1b[2m\u{23ce}\x1b[m\r\n".as_bytes());
            term.feed(b"\x1b]133;A;click_events=1\x1b\\\x1b[92muser\x1b[m@host ~> \x1b]133;B\x1b\\");
        };

        let (pty_inf, _r1) = create_test_pty_pipe();
        let mut ws_inf = WindowState::create_test_window_state(pty_inf, 80, 24);
        feed_fish_eza(&mut ws_inf.active_pane_mut().terminal);
        assert!(ws_inf.navigate_command_prompt(true));
        assert_eq!(ws_inf.active_pane().active_command_nav_id, Some(1));
        assert!(ws_inf.active_pane().terminal.grid.scroll_offset > 11_400);
        assert!(ws_inf.navigate_command_prompt(false));
        assert_eq!(ws_inf.active_pane().terminal.grid.scroll_offset, 0);

        let (pty_fin, _r2) = create_test_pty_pipe();
        let mut ws_fin = WindowState::create_test_window_state(pty_fin, 80, 24);
        let mut cfg = crate::config::defaults::default_config();
        cfg.window.infinite_scrollback = Some(false);
        cfg.window.scrollback_limit = Some(2000);
        ws_fin.active_pane_mut().terminal =
            crate::terminal::terminal::Terminal::with_config(80, 24, &cfg);
        feed_fish_eza(&mut ws_fin.active_pane_mut().terminal);
        assert_eq!(ws_fin.active_pane().terminal.grid.scrollback.len(), 2000);
        assert!(!ws_fin.navigate_command_prompt(true));
        assert_eq!(ws_fin.active_pane().terminal.grid.scroll_offset, 0);
        assert_eq!(ws_fin.active_pane().active_command_nav_id, None);
    }

    #[test]
    fn test_prompt_navigation_is_instant_and_uses_fast_blit() {
        let (pty, _read_end) = create_test_pty_pipe();
        let mut ws = WindowState::create_test_window_state(pty, 80, 10);
        ws.smooth_scroll_enabled = true;
        ws.base_cell_height = 20;

        {
            let term = &mut ws.active_pane_mut().terminal;
            term.feed(b"\x1b]133;A\x07OLD_PROMPT> \x1b]133;C\x07");
            for i in 0..30 {
                term.feed(format!("fill_{i}\r\n").as_bytes());
            }
            term.feed(b"\x1b]133;D;0\x07");
            term.feed(b"\x1b]133;A\x07P1> \x1b]133;C\x07a\r\nb\r\n\x1b]133;D;0\x07");
            term.feed(b"\x1b]133;A\x07P2> \x1b]133;C\x07c\r\nd\r\n\x1b]133;D;0\x07");
            term.feed(b"\x1b]133;A\x07P3> \x1b]133;C\x07e\r\nf\r\n\x1b]133;D;0\x07");
            for i in 0..8 {
                term.feed(format!("tail_{i}\r\n").as_bytes());
            }
            term.feed(b"\x1b]133;A\x07LIVE> \x1b]133;B\x07");
        }
        ws.active_pane_mut().terminal.grid.clear_damage();

        // Short sub-screen jump up: instant snap (no anim lag) and no forced full_redraw.
        assert!(ws.navigate_command_prompt(true));
        let p = ws.active_pane();
        assert!(!p.terminal.grid.damage.full_redraw);
        assert_eq!(p.smooth_scroll.anim_offset_px, 0.0);
        assert_eq!(p.smooth_scroll.subpixel_px, 0.0);
        let first_offset = p.terminal.grid.scroll_offset;

        // Rapid consecutive press advances strictly 1 prompt up with fast blit preserved.
        assert!(ws.navigate_command_prompt(true));
        let p2 = ws.active_pane();
        assert!(!p2.terminal.grid.damage.full_redraw);
        assert!(p2.terminal.grid.scroll_offset > first_offset);
        assert_eq!(p2.smooth_scroll.anim_offset_px, 0.0);

        // Long jump (>= grid.height 10) to OLD_PROMPT snaps cleanly with no forced full_redraw.
        assert!(ws.navigate_command_prompt(true));
        assert!(ws.navigate_command_prompt(true));
        let p_old = ws.active_pane();
        assert!(!p_old.terminal.grid.damage.full_redraw);
        assert_eq!(p_old.smooth_scroll.anim_offset_px, 0.0);
    }

    #[test]
    fn test_scroll_on_keystroke_after_prompt_navigation() {
        let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 40, 10);
        {
            let term = &mut ws.active_pane_mut().terminal;
            term.scroll_on_keystroke = true;
            term.scroll_on_output = false;
            term.feed(b"\x1b]133;A\x07P1> \x1b]133;C\x07");
            for i in 0..20 {
                term.feed(format!("out_{i}\r\n").as_bytes());
            }
            term.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07LIVE> \x1b]133;B\x07");
        }

        // Jump up to P1 via Ctrl+Shift+Z
        assert!(ws.navigate_command_prompt(true));
        assert!(ws.active_pane().terminal.grid.scroll_offset > 0);
        assert!(ws.active_pane().active_command_nav_id.is_some());

        // Clear damage, then type a printable key with scroll_on_keystroke = true
        ws.active_pane_mut().terminal.grid.clear_damage();
        ws.needs_redraw = false;
        ws.content_dirty = false;
        assert!(ws.handle_keyboard_input(
            &Key::Character("a".into()),
            Some("a"),
            ModifiersState::empty()
        ));
        let p = ws.active_pane();
        assert_eq!(p.terminal.grid.scroll_offset, 0);
        assert!(p.active_command_nav_id.is_none());
        assert!(p.terminal.grid.damage.full_redraw);
        assert_eq!(p.smooth_scroll.subpixel_px, 0.0);
        assert_eq!(p.smooth_scroll.anim_offset_px, 0.0);
        assert!(ws.needs_redraw);
        assert!(ws.content_dirty);

        // With scroll_on_keystroke = false, typing keeps scroll_offset pinned at P1
        ws.active_pane_mut().terminal.scroll_on_keystroke = false;
        assert!(ws.navigate_command_prompt(true));
        let pinned_offset = ws.active_pane().terminal.grid.scroll_offset;
        assert!(pinned_offset > 0);
        assert!(ws.handle_keyboard_input(
            &Key::Character("b".into()),
            Some("b"),
            ModifiersState::empty()
        ));
        assert_eq!(ws.active_pane().terminal.grid.scroll_offset, pinned_offset);
        assert!(ws.active_pane().active_command_nav_id.is_none());
    }
}
