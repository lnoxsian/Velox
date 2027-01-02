use velox::screen::cell::CellFlags;
use velox::terminal::terminal::Terminal;

#[test]
fn test_decrqm_decrpm_reports() {
    let mut term = Terminal::new(80, 24);

    // 1. Query initial DEC modes
    // Mode 1 (DECCKM): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?1$p");
    assert_eq!(term.outgoing, b"\x1b[?1;2$y");

    // Mode 25 (DECTCEM): initially set (1)
    term.outgoing.clear();
    term.feed(b"\x1b[?25$p");
    assert_eq!(term.outgoing, b"\x1b[?25;1$y");

    // Mode 7 (DECAWM): initially set (1)
    term.outgoing.clear();
    term.feed(b"\x1b[?7$p");
    assert_eq!(term.outgoing, b"\x1b[?7;1$y");

    // Mode 6 (DECOM): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?6$p");
    assert_eq!(term.outgoing, b"\x1b[?6;2$y");

    // Mode 66 (DECNKM): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?66$p");
    assert_eq!(term.outgoing, b"\x1b[?66;2$y");

    // Mode 1000 (Mouse tracking): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?1000$p");
    assert_eq!(term.outgoing, b"\x1b[?1000;2$y");

    // Mode 1006 (SGR mouse): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?1006$p");
    assert_eq!(term.outgoing, b"\x1b[?1006;2$y");

    // Mode 1016 (SGR pixel): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?1016$p");
    assert_eq!(term.outgoing, b"\x1b[?1016;2$y");

    // Mode 2004 (Bracketed paste): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?2004$p");
    assert_eq!(term.outgoing, b"\x1b[?2004;2$y");

    // Mode 2026 (Synchronized output): initially reset (2)
    term.outgoing.clear();
    term.feed(b"\x1b[?2026$p");
    assert_eq!(term.outgoing, b"\x1b[?2026;2$y");

    // 2. Set modes and verify updated reports
    term.feed(b"\x1b[?1h\x1b[?6h\x1b[?66h\x1b[?1000h\x1b[?1006h\x1b[?2004h");

    term.outgoing.clear();
    term.feed(b"\x1b[?1$p");
    assert_eq!(term.outgoing, b"\x1b[?1;1$y");

    term.outgoing.clear();
    term.feed(b"\x1b[?6$p");
    assert_eq!(term.outgoing, b"\x1b[?6;1$y");

    term.outgoing.clear();
    term.feed(b"\x1b[?66$p");
    assert_eq!(term.outgoing, b"\x1b[?66;1$y");

    term.outgoing.clear();
    term.feed(b"\x1b[?1000$p");
    assert_eq!(term.outgoing, b"\x1b[?1000;1$y");

    term.outgoing.clear();
    term.feed(b"\x1b[?1006$p");
    assert_eq!(term.outgoing, b"\x1b[?1006;1$y");

    term.outgoing.clear();
    term.feed(b"\x1b[?2004$p");
    assert_eq!(term.outgoing, b"\x1b[?2004;1$y");

    // 3. ANSI mode 4 (IRM - Insert Mode)
    term.outgoing.clear();
    term.feed(b"\x1b[4$p");
    assert_eq!(term.outgoing, b"\x1b[4;2$y"); // initially reset

    term.feed(b"\x1b[4h"); // enable insert mode
    term.outgoing.clear();
    term.feed(b"\x1b[4$p");
    assert_eq!(term.outgoing, b"\x1b[4;1$y"); // set

    term.feed(b"\x1b[4l"); // reset insert mode
    term.outgoing.clear();
    term.feed(b"\x1b[4$p");
    assert_eq!(term.outgoing, b"\x1b[4;2$y");

    // 4. Unknown mode query
    term.outgoing.clear();
    term.feed(b"\x1b[?9999$p");
    assert_eq!(term.outgoing, b"\x1b[?9999;0$y"); // not recognized
}

#[test]
fn test_origin_mode_scroll_margins_and_dsr() {
    let mut term = Terminal::new(80, 24);

    // Set scroll region from line 5 to 15 (1-based), top=4, bottom=15 (0-based)
    term.feed(b"\x1b[5;15r");

    // Without origin mode: \x1b[H goes to absolute (0, 0)
    term.feed(b"\x1b[H");
    assert_eq!(term.active_grid().cursor.x, 0);
    assert_eq!(term.active_grid().cursor.y, 0);

    term.outgoing.clear();
    term.feed(b"\x1b[6n");
    assert_eq!(term.outgoing, b"\x1b[1;1R");

    // Enable origin mode (DECOM): cursor immediately homes to top-left of scroll region (0, 4)
    term.feed(b"\x1b[?6h");
    assert_eq!(term.active_grid().cursor.x, 0);
    assert_eq!(term.active_grid().cursor.y, 4);

    // DSR in origin mode reports position relative to scroll region top (1, 1)
    term.outgoing.clear();
    term.feed(b"\x1b[6n");
    assert_eq!(term.outgoing, b"\x1b[1;1R");

    // Position cursor at relative line 3, col 4 (\x1b[3;4H)
    term.feed(b"\x1b[3;4H");
    assert_eq!(term.active_grid().cursor.x, 3);
    assert_eq!(term.active_grid().cursor.y, 4 + 2); // row 6

    term.outgoing.clear();
    term.feed(b"\x1b[6n");
    assert_eq!(term.outgoing, b"\x1b[3;4R");

    // Cursor Up cannot escape top margin (row 4)
    term.feed(b"\x1b[20A");
    assert_eq!(term.active_grid().cursor.y, 4);

    // Cursor Down cannot escape bottom margin (row 14)
    term.feed(b"\x1b[20B");
    assert_eq!(term.active_grid().cursor.y, 14);

    // Disable origin mode (DECOM): cursor homes to absolute (0, 0)
    term.feed(b"\x1b[?6l");
    assert_eq!(term.active_grid().cursor.x, 0);
    assert_eq!(term.active_grid().cursor.y, 0);

    term.outgoing.clear();
    term.feed(b"\x1b[6n");
    assert_eq!(term.outgoing, b"\x1b[1;1R");
}

#[test]
fn test_save_and_restore_dec_private_modes() {
    let mut term = Terminal::new(80, 24);

    // Set non-default modes
    term.feed(b"\x1b[?1h"); // DECCKM set
    term.feed(b"\x1b[?7l"); // DECAWM reset
    term.feed(b"\x1b[?25l"); // DECTCEM reset
    assert!(term.cursor_keys_mode);
    assert!(!term.auto_wrap);
    assert!(!term.active_grid().cursor.visible);

    // Save DEC modes: CSI ? s
    term.feed(b"\x1b[?1s\x1b[?7s\x1b[?25s");

    // Toggle all modes to opposite
    term.feed(b"\x1b[?1l\x1b[?7h\x1b[?25h");
    assert!(!term.cursor_keys_mode);
    assert!(term.auto_wrap);
    assert!(term.active_grid().cursor.visible);

    // Restore DEC modes: CSI ? r
    term.feed(b"\x1b[?1r\x1b[?7r\x1b[?25r");
    assert!(term.cursor_keys_mode);
    assert!(!term.auto_wrap);
    assert!(!term.active_grid().cursor.visible);
}

#[test]
fn test_tab_stops_hts_tbc_forward_backward() {
    let mut term = Terminal::new(80, 24);

    // Clear all tab stops (CSI 3 g)
    term.feed(b"\x1b[3g");

    // Set tab stop at col 15 (CSI 1;16H followed by ESC H)
    term.feed(b"\x1b[1;16H\x1bH");

    // Set tab stop at col 30 (CSI 1;31H followed by ESC H)
    term.feed(b"\x1b[1;31H\x1bH");

    // Home cursor (0, 0)
    term.feed(b"\x1b[1;1H");
    assert_eq!(term.active_grid().cursor.x, 0);

    // Forward Tab (0x09) -> col 15
    term.feed(b"\t");
    assert_eq!(term.active_grid().cursor.x, 15);

    // Forward Tab (0x09) -> col 30
    term.feed(b"\t");
    assert_eq!(term.active_grid().cursor.x, 30);

    // Backward Tab / CBT (CSI Z) -> back to col 15
    term.feed(b"\x1b[Z");
    assert_eq!(term.active_grid().cursor.x, 15);

    // Backward Tab (CSI Z) -> back to col 0
    term.feed(b"\x1b[Z");
    assert_eq!(term.active_grid().cursor.x, 0);

    // Clear tab stop at col 15 (move to col 15, CSI 0 g)
    term.feed(b"\x1b[1;16H\x1b[0g");

    // Now forward tab from col 0 jumps directly to col 30
    term.feed(b"\x1b[1;1H\t");
    assert_eq!(term.active_grid().cursor.x, 30);

    // Full reset (RIS: ESC c) restores default 8-column tab stops
    term.feed(b"\x1bc");
    term.feed(b"\x1b[1;1H\t");
    assert_eq!(term.active_grid().cursor.x, 8);
    term.feed(b"\t");
    assert_eq!(term.active_grid().cursor.x, 16);
}

#[test]
fn test_autowrap_disabled_overwrite_behavior() {
    let mut term = Terminal::new(10, 5);

    // Disable auto-wrap (DECAWM: CSI ? 7 l)
    term.feed(b"\x1b[?7l");

    // Write 15 characters on a 10-column screen
    term.feed(b"0123456789ABCDE");

    // Must clamp to last column (9) and not advance line or wrap to row 1
    let grid = term.active_grid();
    assert_eq!(grid.cursor.y, 0);
    assert_eq!(grid.cursor.x, 9);
    assert_eq!(grid.cells[9].character, 'E');

    // Re-enable auto-wrap (DECAWM: CSI ? 7 h)
    term.feed(b"\x1b[?7h");
    term.feed(b"\x1b[1;1H"); // Home
    term.feed(b"0123456789X");

    let grid = term.active_grid();
    assert_eq!(grid.cursor.y, 1);
    assert_eq!(grid.cursor.x, 1);
    assert_eq!(grid.cells[10].character, 'X');
}

#[test]
fn test_insert_mode_irm() {
    let mut term = Terminal::new(80, 24);

    term.feed(b"ABCD");
    assert_eq!(term.active_grid().cells[0].character, 'A');
    assert_eq!(term.active_grid().cells[1].character, 'B');
    assert_eq!(term.active_grid().cells[2].character, 'C');
    assert_eq!(term.active_grid().cells[3].character, 'D');

    // Move to col 1 ('B'), enable Insert Mode (CSI 4 h)
    term.feed(b"\x1b[1;2H\x1b[4h");
    assert!(term.insert_mode);

    // Insert 'X'
    term.feed(b"X");
    let grid = term.active_grid();
    assert_eq!(grid.cells[0].character, 'A');
    assert_eq!(grid.cells[1].character, 'X');
    assert_eq!(grid.cells[2].character, 'B');
    assert_eq!(grid.cells[3].character, 'C');
    assert_eq!(grid.cells[4].character, 'D');

    // Disable Insert Mode (CSI 4 l)
    term.feed(b"\x1b[4l");
    assert!(!term.insert_mode);

    // Overwrite col 2 with 'Y'
    term.feed(b"Y");
    let grid = term.active_grid();
    assert_eq!(grid.cells[2].character, 'Y');
}

#[test]
fn test_ris_and_decstr_resets() {
    let mut term = Terminal::new(80, 24);

    // Modify various state fields
    term.feed(b"\x1b[?1h\x1b[?6h\x1b[?66h\x1b[?1003h\x1b[?1006h\x1b[4h\x1b[?5h");
    assert!(term.cursor_keys_mode);
    assert!(term.origin_mode);
    assert!(term.keypad_application_mode);
    assert_eq!(term.mouse_mode, 1003);
    assert!(term.mouse_sgr);
    assert!(term.insert_mode);
    assert!(term.reverse_video);

    // Soft reset (DECSTR: CSI ! p)
    term.feed(b"\x1b[!p");
    assert!(!term.cursor_keys_mode);
    assert!(!term.origin_mode);
    assert!(!term.keypad_application_mode);
    assert_eq!(term.mouse_mode, 0);
    assert!(!term.mouse_sgr);
    assert!(!term.insert_mode);
    assert!(!term.reverse_video);
    assert!(term.active_grid().cursor.visible);

    // Alter again and test Full Reset (RIS: ESC c)
    term.feed(b"\x1b[?1h\x1b[4h\x1b[?66h");
    term.feed(b"\x1bc");
    assert!(!term.cursor_keys_mode);
    assert!(!term.origin_mode);
    assert!(!term.keypad_application_mode);
    assert_eq!(term.mouse_mode, 0);
    assert!(!term.insert_mode);
}

#[test]
fn test_dynamic_palette_osc4_osc104_osc10_11_12() {
    let mut term = Terminal::new(80, 24);

    // 1. Query index 17
    term.outgoing.clear();
    term.feed(b"\x1b]4;17;?\x1b\\");
    let orig_resp = term.outgoing.clone();
    assert!(orig_resp.starts_with(b"\x1b]4;17;rgb:"));

    // 2. Set index 17 to bright red #FF0000
    term.feed(b"\x1b]4;17;rgb:ff/00/00\x1b\\");

    // 3. Query index 17 again
    term.outgoing.clear();
    term.feed(b"\x1b]4;17;?\x1b\\");
    assert_eq!(term.outgoing, b"\x1b]4;17;rgb:ffff/0000/0000\x1b\\");

    // 4. Reset index 17 back to initial palette via OSC 104
    term.feed(b"\x1b]104;17\x1b\\");
    term.outgoing.clear();
    term.feed(b"\x1b]4;17;?\x1b\\");
    assert_eq!(term.outgoing, orig_resp);

    // 5. Query Dynamic Colors (OSC 10, 11, 12)
    term.outgoing.clear();
    term.feed(b"\x1b]10;?\x1b\\");
    assert!(term.outgoing.starts_with(b"\x1b]10;rgb:"));

    term.outgoing.clear();
    term.feed(b"\x1b]11;?\x1b\\");
    assert!(term.outgoing.starts_with(b"\x1b]11;rgb:"));

    term.outgoing.clear();
    term.feed(b"\x1b]12;?\x1b\\");
    assert!(term.outgoing.starts_with(b"\x1b]12;rgb:"));

    // 6. Reset dynamic colors via OSC 110, 111, 112
    term.feed(b"\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\");
}

#[test]
fn test_keypad_application_mode_transitions() {
    let mut term = Terminal::new(80, 24);
    assert!(!term.keypad_application_mode);

    // ESC = (DECKPAM)
    term.feed(b"\x1b=");
    assert!(term.keypad_application_mode);

    // ESC > (DECKPNM)
    term.feed(b"\x1b>");
    assert!(!term.keypad_application_mode);

    // CSI ? 66 h
    term.feed(b"\x1b[?66h");
    assert!(term.keypad_application_mode);

    // CSI ? 66 l
    term.feed(b"\x1b[?66l");
    assert!(!term.keypad_application_mode);
}

#[test]
fn test_wide_character_clearing_and_zero_width() {
    let mut term = Terminal::new(80, 24);

    // Put wide character '你' at col 0 (takes col 0 and col 1)
    term.feed("你好".as_bytes());
    assert_eq!(term.active_grid().cells[0].character, '你');
    assert!(term.active_grid().cells[0].flags.contains(CellFlags::WIDE));
    assert_eq!(term.active_grid().cells[1].character, ' ');
    assert!(
        term.active_grid().cells[1]
            .flags
            .contains(CellFlags::WIDE_CONTINUATION)
    );

    // Overwrite continuation cell at col 1 with 'A'
    term.feed(b"\x1b[1;2HA");
    // Column 0 should be cleaned to space, and col 1 is 'A'
    assert_eq!(term.active_grid().cells[0].character, ' ');
    assert!(!term.active_grid().cells[0].flags.contains(CellFlags::WIDE));
    assert_eq!(term.active_grid().cells[1].character, 'A');
}

#[test]
fn test_alternate_screen_isolation_and_mode_leak_prevention() {
    let mut term = Terminal::new(80, 24);

    // Write on primary screen
    term.feed(b"Primary Screen Text");
    assert_eq!(term.active_grid().cells[0].character, 'P');
    assert!(!term.is_alt_screen);
    assert!(!term.cursor_keys_mode);
    assert!(term.active_grid().cursor.visible);

    // Save cursor position at (19, 0)
    assert_eq!(term.active_grid().cursor.x, 19);

    // Switch to alternate screen (CSI ? 1049 h)
    term.feed(b"\x1b[?1049h");
    assert!(term.is_alt_screen);
    // Alternate screen should be cleared and home cursor (0, 0)
    assert_eq!(term.active_grid().cursor.x, 0);
    assert_eq!(term.active_grid().cursor.y, 0);
    assert_eq!(term.active_grid().cells[0].character, ' ');

    // Mutate state while in alternate screen: enable DECCKM, hide cursor, enable mouse 1002
    term.feed(b"\x1b[?1h\x1b[?25l\x1b[?1002h");
    assert!(term.cursor_keys_mode);
    assert!(!term.active_grid().cursor.visible);
    assert_eq!(term.mouse_mode, 1002);

    // Exit alternate screen (CSI ? 1049 l)
    term.feed(b"\x1b[?1049l");
    assert!(!term.is_alt_screen);

    // Primary screen contents and cursor must be intact
    assert_eq!(term.active_grid().cells[0].character, 'P');
    assert_eq!(term.active_grid().cursor.x, 19);
    assert_eq!(term.active_grid().cursor.y, 0);

    // Primary cursor visibility must be restored
    assert!(term.active_grid().cursor.visible);
}

#[test]
fn test_repeated_alternate_screen_switching() {
    let mut term = Terminal::new(80, 24);

    for cycle in 0..20 {
        // Primary text
        let primary_str = format!("Cycle {}", cycle);
        term.feed(b"\x1b[1;1H");
        term.feed(primary_str.as_bytes());
        assert_eq!(term.active_grid().cells[0].character, 'C');

        // Enter alt screen
        term.feed(b"\x1b[?1049h");
        assert!(term.is_alt_screen);
        assert_eq!(term.active_grid().cursor.x, 0);
        assert_eq!(term.active_grid().cursor.y, 0);

        // Alt text
        term.feed(b"In Alt");
        assert_eq!(term.active_grid().cells[0].character, 'I');

        // Leave alt screen
        term.feed(b"\x1b[?1049l");
        assert!(!term.is_alt_screen);
        assert_eq!(term.active_grid().cells[0].character, 'C');
    }
}

#[test]
fn test_osc52_payload_size_bounding() {
    use velox::ansi::parser::MAX_OSC52_DATA_BYTES;
    use velox::ansi::state::ParserState;

    let mut term = Terminal::new(80, 24);

    // Payload under 10 MiB limit (normal base64 copy)
    let normal_payload = format!("\x1b]52;c;{}\x1b\\", "SGVsbG8gV29ybGQ=");
    term.feed(normal_payload.as_bytes());
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.parser.osc_buf.capacity() <= 64);

    // Payload exceeding 10 MiB limit: discarded during ingestion without retaining memory
    let mut huge_osc = Vec::with_capacity(MAX_OSC52_DATA_BYTES + 1024 + 16);
    huge_osc.extend_from_slice(b"\x1b]52;c;");
    huge_osc.resize(MAX_OSC52_DATA_BYTES + 1024 + 7, b'A');
    huge_osc.extend_from_slice(b"\x1b\\");

    term.feed(&huge_osc);
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.parser.osc_buf.is_empty());
    assert!(term.parser.osc_buf.capacity() <= 64);

    // Terminal must continue operating normally
    term.feed(b"\x1b[1;1HOK");
    assert_eq!(term.active_grid().cells[0].character, 'O');
    assert_eq!(term.active_grid().cells[1].character, 'K');
}

#[test]
fn test_osc777_sanitization_and_bounded() {
    let mut term = Terminal::new(80, 24);

    // OSC 777 notification with control characters and newlines
    let evil_notification =
        b"\x1b]777;notify;Alert\x07Evil\r\nTitle;Malicious\x1b[31mMessage\x1b\\";
    term.feed(evil_notification);

    // Terminal must continue operating safely without corruption
    term.feed(b"\x1b[1;1HHealthy");
    assert_eq!(term.active_grid().cells[0].character, 'H');
}

#[test]
fn test_detected_urls_and_osc8_have_no_automatic_underline() {
    let mut term = Terminal::new(80, 24);

    // 1. Output a plain detected URL
    term.feed(b"Visit https://example.com/velox for details\r\n");

    // Verify URL detection works for mouse hover & Ctrl-click
    let grid = term.active_grid();
    assert!(grid.has_url_at(6, 0));
    assert!(grid.has_url_at(20, 0));
    assert_eq!(
        grid.hyperlink_url_at(6, 0).as_deref(),
        Some("https://example.com/velox")
    );

    // Verify NO cells in row 0 have automatic underline flags
    for (col, cell) in grid.cells.iter().enumerate().take(80) {
        assert!(
            !cell.flags.intersects(
                CellFlags::UNDERLINE | CellFlags::DOUBLE_UNDERLINE | CellFlags::CURLY_UNDERLINE
            ),
            "Detected URL cell at col {} must NOT have automatic underline",
            col
        );
    }

    // 2. Output an explicit OSC 8 hyperlink
    term.feed(b"\x1b]8;;https://example.com/osc8\x1b\\Click Here\x1b]8;;\x1b\\\r\n");

    let grid = term.active_grid();
    let row1_start = 80;
    assert!(grid.has_url_at(0, 1));
    assert_eq!(
        grid.hyperlink_url_at(0, 1).as_deref(),
        Some("https://example.com/osc8")
    );

    // Verify explicit OSC 8 hyperlink cells also have NO automatic underline
    for col in 0..10 {
        let cell = &grid.cells[row1_start + col];
        assert!(
            !cell.flags.intersects(
                CellFlags::UNDERLINE | CellFlags::DOUBLE_UNDERLINE | CellFlags::CURLY_UNDERLINE
            ),
            "OSC 8 hyperlink cell at col {} must NOT have automatic underline",
            col
        );
    }

    // 3. Verify explicit SGR 4m underline STILL works for intentional underlines
    term.feed(b"\x1b[4mUnderlined Text\x1b[24m Normal Text\r\n");
    let grid = term.active_grid();
    let row2_start = 2 * 80;
    for col in 0..15 {
        let cell = &grid.cells[row2_start + col];
        assert!(
            cell.flags.contains(CellFlags::UNDERLINE),
            "Explicit SGR 4m cell at col {} must have CellFlags::UNDERLINE",
            col
        );
    }
    for col in 16..27 {
        let cell = &grid.cells[row2_start + col];
        assert!(
            !cell.flags.contains(CellFlags::UNDERLINE),
            "Reset SGR 24m cell at col {} must NOT have CellFlags::UNDERLINE",
            col
        );
    }
}

#[test]
fn test_erase_display_with_scrolled_circular_buffer_preserves_rows() {
    let mut term = Terminal::new(80, 24);

    // Write 30 lines to trigger scrolling and non-zero circular row offset
    for i in 0..30 {
        term.feed(format!("Line {:02}\r\n", i).as_bytes());
    }

    // Grid row offset should now be non-zero
    assert!(term.active_grid().row_offset > 0);

    // Position cursor at row 10, col 1 and erase display to bottom: CSI 0 J
    term.feed(b"\x1b[10;1H\x1b[0J");

    let grid = term.active_grid();
    // Verify rows 0..9 still contain the expected content and are not scrambled
    for y in 0..9 {
        let row_slice = grid.active_display_row_slice(y).expect("row slice exists");
        let line_text: String = row_slice[..7].iter().map(|c| c.character).collect();
        // Since 30 lines were printed, the visible screen has lines 7..29 initially.
        // After erase from row 10, rows 0..9 still have their respective lines (lines 7..15).
        assert!(
            line_text.starts_with("Line "),
            "Row {} should start with 'Line ', got '{}'",
            y,
            line_text
        );
    }

    // Verify rows 10..23 are erased to spaces
    for y in 10..24 {
        let row_slice = grid.active_display_row_slice(y).expect("row slice exists");
        for (x, cell) in row_slice.iter().enumerate() {
            assert_eq!(
                cell.character, ' ',
                "Cell at ({}, {}) in erased region must be space",
                x, y
            );
        }
    }
}

#[test]
fn test_decscusr_does_not_override_dectcem_hidden() {
    let mut term = Terminal::new(80, 24);
    use velox::screen::cursor::CursorShape;

    // Initially cursor is visible
    assert!(term.active_grid().cursor.visible);

    // Hide cursor via CSI ? 25 l (DECTCEM reset)
    term.feed(b"\x1b[?25l");
    assert!(!term.active_grid().cursor.visible);

    // DECSCUSR 2: steady block
    term.feed(b"\x1b[2 q");
    assert_eq!(term.active_grid().cursor.shape, CursorShape::Block);
    assert!(
        !term.active_grid().cursor.visible,
        "CSI 2 q must NOT force hidden cursor visible"
    );

    // DECSCUSR 2 without space prefix
    term.feed(b"\x1b[2q");
    assert_eq!(term.active_grid().cursor.shape, CursorShape::Block);
    assert!(
        !term.active_grid().cursor.visible,
        "CSI 2q must NOT force hidden cursor visible"
    );

    // DECSCUSR 3: blinking underline
    term.feed(b"\x1b[3 q");
    assert_eq!(term.active_grid().cursor.shape, CursorShape::Underline);
    assert!(
        !term.active_grid().cursor.visible,
        "CSI 3 q must NOT force hidden cursor visible"
    );

    // DECSCUSR 5: blinking bar/beam
    term.feed(b"\x1b[5 q");
    assert_eq!(term.active_grid().cursor.shape, CursorShape::Beam);
    assert!(
        !term.active_grid().cursor.visible,
        "CSI 5 q must NOT force hidden cursor visible"
    );

    // DECSCUSR 0: default shape
    term.feed(b"\x1b[0 q");
    assert_eq!(
        term.active_grid().cursor.shape,
        term.configured_cursor_shape
    );
    assert!(
        !term.active_grid().cursor.visible,
        "CSI 0 q must NOT force hidden cursor visible"
    );

    // Explicit DECTCEM set: CSI ? 25 h
    term.feed(b"\x1b[?25h");
    assert!(term.active_grid().cursor.visible);

    // While visible, DECSCUSR preserves visible state
    term.feed(b"\x1b[2 q");
    assert_eq!(term.active_grid().cursor.shape, CursorShape::Block);
    assert!(term.active_grid().cursor.visible);
}

#[test]
fn test_alternate_screen_transitions_cursor_visibility_ordering() {
    let mut term = Terminal::new(80, 24);

    // Ordering Case A: CSI ? 1049 h followed by CSI ? 25 l
    // Main screen has visible cursor
    assert!(term.active_grid().cursor.visible);

    // Enter alt screen
    term.feed(b"\x1b[?1049h");
    assert!(term.is_alt_screen);

    // In alt screen, hide cursor (typical for gh cs ssh, fzf, gum)
    term.feed(b"\x1b[?25l");
    assert!(!term.active_grid().cursor.visible);

    // Simulate menu render with DECSCUSR
    term.feed(b"\x1b[2 q");
    assert!(!term.active_grid().cursor.visible);

    // Exit alt screen: CSI ? 1049 l
    term.feed(b"\x1b[?1049l");
    assert!(!term.is_alt_screen);
    // Main screen cursor must remain visible
    assert!(
        term.active_grid().cursor.visible,
        "Main screen cursor must remain visible after leaving alt screen where cursor was hidden"
    );

    // Ordering Case B: CSI ? 25 l followed by CSI ? 1049 h
    // Hide cursor in main screen
    term.feed(b"\x1b[?25l");
    assert!(!term.active_grid().cursor.visible);

    // Enter alt screen: entering alt screen must NOT unintentionally force cursor visible!
    term.feed(b"\x1b[?1049h");
    assert!(term.is_alt_screen);
    assert!(
        !term.active_grid().cursor.visible,
        "Alt screen cursor must not be forced visible when cursor was hidden before entering"
    );

    // In alt screen, app may explicitly show cursor: CSI ? 25 h
    term.feed(b"\x1b[?25h");
    assert!(term.active_grid().cursor.visible);

    // Exit alt screen
    term.feed(b"\x1b[?1049l");
    assert!(!term.is_alt_screen);
    // Main screen cursor MUST NOT be unintentionally forced visible!
    assert!(
        !term.active_grid().cursor.visible,
        "Main screen cursor must remain hidden after exiting alt screen when it was hidden before entering"
    );

    // Verify same independence with CSI ? 47 h/l
    term.feed(b"\x1b[?47h");
    assert!(term.is_alt_screen);
    assert!(!term.active_grid().cursor.visible);
    term.feed(b"\x1b[?47l");
    assert!(!term.is_alt_screen);
    assert!(!term.active_grid().cursor.visible);

    // Restore main screen cursor
    term.feed(b"\x1b[?25h");
    assert!(term.active_grid().cursor.visible);
}

#[test]
fn test_dec_mode_25_save_restore_per_screen_isolation() {
    let mut term = Terminal::new(80, 24);

    // 1. In main screen: cursor visible, save mode 25
    assert!(term.active_grid().cursor.visible);
    term.feed(b"\x1b[?25s");

    // 2. Hide cursor in main screen
    term.feed(b"\x1b[?25l");
    assert!(!term.active_grid().cursor.visible);

    // 3. Enter alt screen
    term.feed(b"\x1b[?1049h");
    assert!(term.is_alt_screen);
    assert!(!term.active_grid().cursor.visible);

    // 4. In alt screen: show cursor and save mode 25
    term.feed(b"\x1b[?25h");
    assert!(term.active_grid().cursor.visible);
    term.feed(b"\x1b[?25s");

    // 5. In alt screen: hide cursor, then restore mode 25
    term.feed(b"\x1b[?25l");
    assert!(!term.active_grid().cursor.visible);
    term.feed(b"\x1b[?25r");
    assert!(
        term.active_grid().cursor.visible,
        "Alt screen restored saved visible mode 25"
    );

    // 6. Exit alt screen back to main screen
    term.feed(b"\x1b[?1049l");
    assert!(!term.is_alt_screen);
    assert!(
        !term.active_grid().cursor.visible,
        "Main screen cursor remains hidden"
    );

    // 7. Restore main screen mode 25: should restore 'visible = true' saved in step 1
    term.feed(b"\x1b[?25r");
    assert!(
        term.active_grid().cursor.visible,
        "Main screen restored saved visible mode 25"
    );
}

#[test]
fn test_csi_oversized_fragmented_and_unterminated_bounded() {
    use velox::ansi::parser::{MAX_CSI_PARAM_BYTES, MAX_CSI_PARAMS};
    use velox::ansi::state::ParserState;

    let mut term = Terminal::new(80, 24);

    // 1. Fragmented valid CSI (1-byte chunks), including truecolor SGR
    for &b in b"\x1b[4;38;2;12;34;56m" {
        term.feed(&[b]);
    }
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.current_flags.contains(CellFlags::UNDERLINE));
    assert_eq!(term.current_fg.r, 12);
    assert_eq!(term.current_fg.g, 34);
    assert_eq!(term.current_fg.b, 56);
    term.feed(b"\x1b[0m");
    assert!(term.current_flags.is_empty());

    // 2. Oversized CSI byte length fed in fragments: must drop into CsiIgnore without dispatching
    term.feed(b"\x1b[4;");
    let filler = vec![b'9'; MAX_CSI_PARAM_BYTES + 256];
    for chunk in filler.chunks(64) {
        term.feed(chunk);
        assert!(term.parser.params.capacity() <= MAX_CSI_PARAMS);
    }
    assert_eq!(term.parser.state, ParserState::CsiIgnore);
    assert!(term.parser.params.is_empty());
    assert!(term.parser.params.capacity() <= 16);

    // Terminator 'm' resets state without applying partial underline (4)
    term.feed(b"m");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(!term.current_flags.contains(CellFlags::UNDERLINE));

    // 3. Oversized CSI parameter count (> MAX_CSI_PARAMS)
    term.feed(b"\x1b[");
    for _ in 0..=MAX_CSI_PARAMS + 20 {
        term.feed(b"4;");
        assert!(term.parser.params.capacity() <= MAX_CSI_PARAMS);
    }
    assert_eq!(term.parser.state, ParserState::CsiIgnore);
    assert!(term.parser.params.is_empty());
    assert!(term.parser.params.capacity() <= 16);
    term.feed(b"m");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(!term.current_flags.contains(CellFlags::UNDERLINE));

    // 4. Unterminated oversized CSI followed by a new ESC CSI sequence
    term.feed(b"\x1b[1;");
    let unterminated = vec![b'0'; MAX_CSI_PARAM_BYTES * 2];
    term.feed(&unterminated);
    assert_eq!(term.parser.state, ParserState::CsiIgnore);
    assert!(term.parser.params.is_empty());
    assert!(term.parser.params.capacity() <= 16);
    assert!(!term.current_flags.contains(CellFlags::BOLD));

    term.feed(b"\x1b[1;1HOK");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(term.active_grid().cells[0].character, 'O');
    assert_eq!(term.active_grid().cells[1].character, 'K');
}

#[test]
fn test_osc_oversized_fragmented_and_unterminated_bounded() {
    use velox::ansi::parser::{MAX_OSC_BYTES, MAX_OSC_PARAMS, MAX_OSC52_DATA_BYTES};
    use velox::ansi::state::ParserState;

    let mut term = Terminal::new(80, 24);

    // 1. Fragmented valid OSC (title + palette query)
    for &b in b"\x1b]2;FragTitle\x1b\\" {
        term.feed(&[b]);
    }
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(term.osc_title.as_deref(), Some("FragTitle"));

    term.outgoing.clear();
    for &b in b"\x1b]4;17;?\x07" {
        term.feed(&[b]);
    }
    assert!(term.outgoing.starts_with(b"\x1b]4;17;rgb:"));

    // 2. Oversized general OSC (title > MAX_OSC_BYTES) fed in chunks
    term.feed(b"\x1b]2;");
    let huge_title = vec![b'X'; MAX_OSC_BYTES + 8192];
    for chunk in huge_title.chunks(4096) {
        term.feed(chunk);
        assert!(
            term.parser.osc_buf.capacity() <= MAX_OSC_BYTES,
            "osc_buf capacity {} exceeded MAX_OSC_BYTES {}",
            term.parser.osc_buf.capacity(),
            MAX_OSC_BYTES
        );
    }
    assert_eq!(term.parser.state, ParserState::OscIgnore);
    assert!(term.parser.osc_buf.is_empty());
    assert!(term.parser.osc_buf.capacity() <= 64);

    // Terminate with ST: partial title must NOT overwrite "FragTitle"
    term.feed(b"\x1b\\");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(term.osc_title.as_deref(), Some("FragTitle"));
    assert!(term.parser.osc_buf.capacity() <= 64);

    // 3. OSC semicolon flood (> MAX_OSC_PARAMS)
    term.outgoing.clear();
    term.feed(b"\x1b]4");
    let semicolons = vec![b';'; MAX_OSC_PARAMS + 64];
    term.feed(&semicolons);
    assert_eq!(term.parser.state, ParserState::OscIgnore);
    assert!(term.parser.osc_buf.capacity() <= 64);
    term.feed(b"\x07");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.outgoing.is_empty());

    // 4. Oversized OSC 52 target (> 64 bytes) with '?' query must NOT dispatch
    term.outgoing.clear();
    term.feed(b"\x1b]52;");
    term.feed(&vec![b'c'; 100]);
    term.feed(b";?\x07");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.outgoing.is_empty());
    assert!(term.parser.osc_buf.capacity() <= 64);

    // 5. Oversized OSC 52 payload (> 10 MiB) ingested in chunks drops buffer immediately
    term.feed(b"\x1b]52;c;");
    let chunk = vec![b'A'; 1024 * 1024];
    for _ in 0..11 {
        term.feed(&chunk);
    }
    // 11 MiB > 10 MiB: already in OscIgnore and buffer shrunk before terminator arrives
    assert_eq!(term.parser.state, ParserState::OscIgnore);
    assert!(term.parser.osc_buf.is_empty());
    assert!(term.parser.osc_buf.capacity() <= 64);
    assert!(
        MAX_OSC52_DATA_BYTES < 11 * 1024 * 1024,
        "sanity check on 11 MiB test payload"
    );
    term.feed(b"\x07");
    assert_eq!(term.parser.state, ParserState::Ground);

    // 6. Unterminated OSC (below limit and above limit) aborted cleanly by new ESC [ sequence
    term.feed(b"\x1b]2;PartialTitle");
    term.feed(b"\x1b[1;1HOK");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(term.osc_title.as_deref(), Some("FragTitle"));
    assert!(term.parser.osc_buf.capacity() <= 64);
    assert_eq!(term.active_grid().cells[0].character, 'O');
    assert_eq!(term.active_grid().cells[1].character, 'K');

    // Recovery after oversized unterminated OSC aborted by ESC ]
    term.feed(b"\x1b]2;");
    term.feed(&vec![b'Y'; MAX_OSC_BYTES + 1024]);
    assert_eq!(term.parser.state, ParserState::OscIgnore);
    term.feed(b"\x1b]2;Recovered\x07");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(term.osc_title.as_deref(), Some("Recovered"));
    assert!(term.parser.osc_buf.capacity() <= 64);
}

#[test]
fn test_dcs_oversized_fragmented_and_unterminated_bounded() {
    use velox::ansi::parser::MAX_DCS_BYTES;
    use velox::ansi::state::ParserState;

    let mut term = Terminal::new(80, 24);

    // 1. Fragmented valid DCS queries (DECRQSS & XTGETTCAP)
    term.outgoing.clear();
    for &b in b"\x1bP$qr\x1b\\" {
        term.feed(&[b]);
    }
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(term.outgoing, b"\x1bP1$r1;24r\x1b\\");

    term.outgoing.clear();
    for &b in b"\x1bP+q544e\x07" {
        term.feed(&[b]);
    }
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(
        term.outgoing,
        b"\x1bP1+q544e=787465726d2d323536636f6c6f72\x1b\\"
    );

    // 2. Oversized DCS fed in chunks: discards through ST without dispatching partial "+q544e"
    term.outgoing.clear();
    term.feed(b"\x1bP+q544e;");
    let huge_dcs = vec![b'0'; MAX_DCS_BYTES + 4096];
    for chunk in huge_dcs.chunks(1024) {
        term.feed(chunk);
        assert!(
            term.parser.dcs_buf.capacity() <= MAX_DCS_BYTES,
            "dcs_buf capacity {} exceeded MAX_DCS_BYTES {}",
            term.parser.dcs_buf.capacity(),
            MAX_DCS_BYTES
        );
    }
    assert_eq!(term.parser.state, ParserState::DcsIgnore);
    assert!(term.parser.dcs_buf.is_empty());
    assert!(term.parser.dcs_buf.capacity() <= 64);

    term.feed(b"\x1b\\");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.outgoing.is_empty());
    assert!(term.parser.dcs_buf.capacity() <= 64);

    // 3. Unterminated DCS (below and above limit) aborted cleanly by new ESC sequence
    term.outgoing.clear();
    term.feed(b"\x1bP$qm");
    term.feed(b"\x1b[1;1HOK");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert!(term.outgoing.is_empty());
    assert!(term.parser.dcs_buf.capacity() <= 64);
    assert_eq!(term.active_grid().cells[0].character, 'O');
    assert_eq!(term.active_grid().cells[1].character, 'K');

    term.outgoing.clear();
    term.feed(b"\x1bP+q544e;");
    term.feed(&vec![b'a'; MAX_DCS_BYTES + 512]);
    assert_eq!(term.parser.state, ParserState::DcsIgnore);
    assert!(term.parser.dcs_buf.capacity() <= 64);
    term.feed(b"\x1bP+q544e\x1b\\");
    assert_eq!(term.parser.state, ParserState::Ground);
    assert_eq!(
        term.outgoing,
        b"\x1bP1+q544e=787465726d2d323536636f6c6f72\x1b\\"
    );
}

#[test]
fn test_apc_pm_sos_strings_are_never_printed() {
    fn assert_only_ok_printed(term: &Terminal, reply: &[u8], ctx: &str) {
        let text: String = term.active_grid().cells[..80]
            .iter()
            .map(|c| c.character)
            .collect();
        assert_eq!(text.trim_end(), "OK", "{ctx}");
        assert_eq!(term.outgoing, reply, "{ctx}");
    }

    let query = &b"Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\OK"[..];
    let cases: [(u8, &[u8], &[u8]); 4] = [
        // Kitty graphics support query: answered, but never printed
        (b'_', query, b"\x1b_Gi=31;OK\x1b\\"),
        // Any other APC string
        (b'_', b"Xi=31;AAAA\x1b\\OK", b""),
        (b'^', query, b""),
        (b'X', query, b""),
    ];
    for (intro, body, reply) in cases {
        let mut seq = vec![0x1b, intro];
        seq.extend_from_slice(body);

        // Split at every position, as PTY reads may end anywhere in the sequence
        for split in 0..=seq.len() {
            let mut term = Terminal::new(80, 24);
            term.feed(&seq[..split]);
            term.feed(&seq[split..]);
            assert_only_ok_printed(&term, reply, &format!("ESC {} split {split}", intro as char));
        }
    }
}
