use velox::screen::cell::Color;
use velox::terminal::terminal::Terminal;

#[test]
fn test_synchronized_output_mode_2026_coalesces_redraws() {
    let mut term = Terminal::new(80, 24);

    assert!(!term.is_synchronized_output_active());

    // Enter synchronized output: CSI ? 2026 h
    term.feed(b"\x1b[?2026h");
    assert!(term.is_synchronized_output_active());

    // Send rapid updates while synchronized output is active
    for i in 0..10 {
        term.feed(format!("Update {}\r\n", i).as_bytes());
        assert!(term.is_synchronized_output_active());
    }

    // Leave synchronized output: CSI ? 2026 l
    term.feed(b"\x1b[?2026l");
    assert!(!term.is_synchronized_output_active());
}

#[test]
fn test_single_line_scroll_damage_fast_path() {
    let mut term = Terminal::new(80, 24);

    // Fill screen to bottom row
    for i in 0..24 {
        term.feed(format!("Line {:02}\r\n", i).as_bytes());
    }
    // Clear damage from initialization
    term.active_grid_mut().clear_damage();
    assert!(!term.active_grid().damage.has_damage());
    assert!(!term.active_grid().damage.full_redraw);

    // First 1-line scroll uses the scrolled-damage fast path (renderer handles
    // pane-clipped blit or falls back to pane_full_redraw if ineligible).
    term.active_grid_mut()
        .scroll_or_move_down(Color { r: 0, g: 0, b: 0 });

    let grid = term.active_grid();
    assert_eq!(grid.damage.scrolled_lines, 1);
    assert!(grid.damage.is_dirty(grid.height - 1));
    assert!(
        grid.damage.has_damage(),
        "Grid must report damage after scrolling"
    );

    // A second consecutive scroll before rendering escalates to full_redraw.
    term.active_grid_mut()
        .scroll_or_move_down(Color { r: 0, g: 0, b: 0 });
    assert!(term.active_grid().damage.full_redraw);
    assert_eq!(term.active_grid().damage.scrolled_lines, 0);
}

#[test]
fn test_ssh_ls_streaming_scroll_marks_full_damage() {
    let mut term = Terminal::new(80, 24);

    // Initial state: fill screen up to bottom row with shell prompt at row 23
    for i in 0..23 {
        term.feed(format!("prompt-{}\r\n", i).as_bytes());
    }
    term.feed(b"user@remote:~$ ");
    term.active_grid_mut().clear_damage();

    // Now user runs `ls`: SSH transmits chunks with newlines that scroll row 23
    term.feed(b"ls\r\nfile1.txt  file2.txt  file3.txt\r\n");

    // The scroll MUST mark full_redraw = true so that all rotated rows are rendered,
    // avoiding the bug where lines are hidden until manually scrolled!
    assert!(term.active_grid().damage.full_redraw);
    assert_eq!(term.active_grid().damage.scrolled_lines, 0);

    // Verify row 22 contains the ls output
    let row_22_text: String = term
        .active_grid()
        .with_display_row_slice(22, |cells| cells.iter().map(|c| c.character).collect())
        .unwrap();
    assert!(row_22_text.starts_with("file1.txt"));
}
