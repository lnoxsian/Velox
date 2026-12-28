use std::fs::OpenOptions;
use std::sync::Arc;
use velox::app::app::{App, CustomEvent, WindowState};
use velox::pty::master::PtyMaster;
use velox::screen::cell::{Cell, CellFlags, Color};
use velox::screen::scrollback::{
    MAX_PENDING_CHUNK_ROWS, PersistenceState, SCROLLBACK_CHUNK_ROWS,
    SCROLLBACK_WORKER_QUEUE_CAPACITY, Scrollback, ScrollbackStorage,
    clear_global_scrollback_cache,
};
use velox::terminal::terminal::Terminal;

fn encode_row_cells(row_idx: usize) -> Vec<Cell> {
    let label = format!("ROW-{:06}", row_idx);
    let fg = Color {
        r: (row_idx & 0xFF) as u8,
        g: ((row_idx >> 8) & 0xFF) as u8,
        b: ((row_idx * 7) & 0xFF) as u8,
    };
    let bg = Color { r: 5, g: 10, b: 15 };
    let flags = if row_idx % 2 == 0 {
        CellFlags::BOLD
    } else {
        CellFlags::ITALIC
    };
    label
        .chars()
        .map(|ch| Cell::new(ch, fg, bg, flags))
        .collect()
}

fn verify_row(scrollback: &Scrollback, row_idx: usize) {
    let expected = format!("ROW-{:06}", row_idx);
    let expected_wrapped = row_idx % 3 == 0;
    let found = scrollback
        .with_row_slice(row_idx, |cells, wrapped| {
            let text: String = cells.iter().map(|c| c.character).collect();
            (
                text,
                wrapped,
                cells.first().map(|c| (c.foreground, c.flags)),
            )
        })
        .unwrap_or_else(|| panic!("Row {} should be retrievable", row_idx));

    assert_eq!(found.0, expected, "Content mismatch at row {}", row_idx);
    assert_eq!(
        found.1, expected_wrapped,
        "Wrap flag mismatch at row {}",
        row_idx
    );
    let (fg, flags) = found.2.expect("Row should be non-empty");
    assert_eq!(fg.r, (row_idx & 0xFF) as u8);
    assert_eq!(fg.g, ((row_idx >> 8) & 0xFF) as u8);
    let expected_flags = if row_idx % 2 == 0 {
        CellFlags::BOLD
    } else {
        CellFlags::ITALIC
    };
    assert_eq!(flags, expected_flags);
}

#[test]
fn test_burst_row_order_and_retrieval_mid_flight_and_post_flush() {
    let hot_limit = 200;
    let total_lines = 40_000usize;
    let mut scrollback = Scrollback::new(hot_limit, true);

    let flush_interval = (SCROLLBACK_WORKER_QUEUE_CAPACITY / 2) * SCROLLBACK_CHUNK_ROWS;
    for i in 0..total_lines {
        let cells = encode_row_cells(i);
        scrollback.push_line(&cells, i % 3 == 0);
        if (i + 1) % flush_interval == 0 {
            scrollback.flush();
        }
    }

    // Immediate retrieval BEFORE waiting for flush (covers disk, in-flight RAM, pending, and hot rows)
    assert_eq!(scrollback.len(), total_lines);
    for i in (0..total_lines).step_by(97) {
        verify_row(&scrollback, i);
    }
    for boundary in [
        0,
        511,
        512,
        513,
        1023,
        1024,
        total_lines - hot_limit - 1,
        total_lines - hot_limit,
        total_lines - 1,
    ] {
        verify_row(&scrollback, boundary);
    }

    // Wait for background worker to commit all full chunks, clear RAM caches, and verify disk reads
    scrollback.flush();
    let expected_chunks = (total_lines - hot_limit) / SCROLLBACK_CHUNK_ROWS;
    assert_eq!(scrollback.chunk_count(), expected_chunks);
    assert_eq!(
        scrollback.disk_rows(),
        (expected_chunks * SCROLLBACK_CHUNK_ROWS) as u64
    );

    clear_global_scrollback_cache();
    scrollback.trim_memory();

    for i in (0..total_lines).step_by(131) {
        verify_row(&scrollback, i);
    }
    verify_row(&scrollback, 0);
    verify_row(&scrollback, total_lines - 1);
}

#[test]
fn test_burst_bounded_memory_during_and_after_burst() {
    let hot_limit = 500;
    let total_lines = 50_000usize;
    let mut scrollback = Scrollback::new(hot_limit, true);

    let max_in_flight_burst_rows = hot_limit
        + SCROLLBACK_CHUNK_ROWS
        + (SCROLLBACK_WORKER_QUEUE_CAPACITY + 1) * SCROLLBACK_CHUNK_ROWS;

    for i in 0..total_lines {
        let cells = encode_row_cells(i);
        scrollback.push_line(&cells, false);
        if i % 1024 == 0 {
            let resident = scrollback.resident_row_count();
            assert!(
                resident <= max_in_flight_burst_rows,
                "Mid-burst resident rows ({}) exceeded bounded limit ({}) at line {}",
                resident,
                max_in_flight_burst_rows,
                i
            );
        }
    }

    let immediate_resident = scrollback.resident_row_count();
    assert!(
        immediate_resident <= max_in_flight_burst_rows,
        "Post-burst resident rows ({}) exceeded bounded limit ({})",
        immediate_resident,
        max_in_flight_burst_rows
    );

    scrollback.flush();
    let settled_resident = scrollback.resident_row_count();
    let settled_limit = if scrollback.is_persistence_disabled() {
        hot_limit + MAX_PENDING_CHUNK_ROWS
    } else {
        hot_limit + SCROLLBACK_CHUNK_ROWS
    };
    assert!(
        settled_resident <= settled_limit,
        "Settled resident rows ({}) exceeded bound ({})",
        settled_resident,
        settled_limit
    );
}

#[test]
fn test_burst_failure_fallback_dev_full_bounded_memory_and_no_deadlock() {
    let dev_full = match OpenOptions::new().write(true).open("/dev/full") {
        Ok(file) => file,
        Err(e) => {
            eprintln!("Skipping /dev/full burst test: {}", e);
            return;
        }
    };

    let hot_limit = 64;
    let storage = ScrollbackStorage::with_file(dev_full);
    let mut scrollback = Scrollback::with_storage(hot_limit, storage);

    // Push far more than queue capacity to exercise backpressure + failure disablement
    let total_lines = 25_000usize;
    for i in 0..total_lines {
        let cells = encode_row_cells(i);
        scrollback.push_line(&cells, false);
    }

    scrollback.flush();
    assert_eq!(scrollback.persistence_state(), PersistenceState::Disabled);
    assert!(scrollback.is_persistence_disabled());
    assert!(scrollback.last_error().is_some());

    let resident = scrollback.resident_row_count();
    let max_allowed = hot_limit + MAX_PENDING_CHUNK_ROWS + 4 * SCROLLBACK_CHUNK_ROWS;
    assert!(
        resident <= max_allowed,
        "Resident rows ({}) exceeded fallback bound ({})",
        resident,
        max_allowed
    );

    // Newest hot rows must remain intact in exact order
    let len = scrollback.len();
    assert!(len >= hot_limit);
    for offset in 0..hot_limit {
        let idx = len - hot_limit + offset;
        let expected_logical = total_lines - hot_limit + offset;
        let expected_text = format!("ROW-{:06}", expected_logical);
        let row = scrollback.get_row(idx).expect("Hot fallback row missing");
        let actual_text: String = row.cells.iter().map(|c| c.character).collect();
        assert_eq!(actual_text, expected_text);
    }
}

#[test]
fn test_burst_mid_flight_clear_and_resize_reflow() {
    // Part A: Mid-burst clear() must discard queued old chunks and prevent stale writes
    let mut scrollback = Scrollback::new(50, true);
    for i in 0..12_000 {
        scrollback.push_line(&encode_row_cells(i), false);
    }
    scrollback.clear();
    assert_eq!(scrollback.len(), 0);

    let fresh_cell = Cell::new(
        'N',
        Color {
            r: 10,
            g: 200,
            b: 30,
        },
        Color { r: 0, g: 0, b: 0 },
        CellFlags::BOLD,
    );
    for _ in 0..1_200 {
        scrollback.push_line(&[fresh_cell], false);
    }
    scrollback.flush();
    assert_eq!(scrollback.len(), 1_200);
    for idx in 0..1_200 {
        let row = scrollback.get_row(idx).expect("Fresh row should exist");
        assert_eq!(
            row.cells[0].character, 'N',
            "Stale chunk leaked into row {}",
            idx
        );
    }

    // Part B: Burst into Terminal followed immediately by resize reflow
    let mut term = Terminal::new(80, 24);
    term.grid.scrollback = Scrollback::new(200, true);
    for i in 0..5_000 {
        let line = format!("REFLOW-LINE-{:05} alpha beta gamma delta\r\n", i);
        term.feed(line.as_bytes());
    }
    assert!(!term.grid.scrollback.is_empty());

    term.resize(40, 24);
    term.resize(100, 24);
    term.grid.scrollback.flush();

    let sb_len = term.grid.scrollback.len();
    assert!(sb_len > 2_000);
    // Oldest rows in scrollback should still decode cleanly without corruption
    for idx in [0, 511, 512, sb_len - 1] {
        let row = term
            .grid
            .scrollback
            .get_row(idx)
            .unwrap_or_else(|| panic!("Reflowed row {} missing", idx));
        assert!(!row.cells.is_empty());
    }
}

#[test]
fn test_app_event_loop_pty_burst_and_render() {
    let (mut app, proxy) = App::create_test_app();
    let mut ws = WindowState::create_test_window_state(Arc::new(PtyMaster::dummy()), 80, 24);
    let window_id = ws.window_id;
    let tab_id = ws.tabs[0].id;
    let pane_id = ws.tabs[0].active_pane_id;
    ws.tabs[0].active_pane_mut().terminal.grid.scrollback = Scrollback::new(200, true);
    app.insert_test_window(ws);

    // Send 32 batches x 320 lines = 10,240 lines across ~20 chunk boundaries
    let mut line_counter = 0usize;
    for _ in 0..32 {
        let mut batch = Vec::with_capacity(320 * 32);
        for _ in 0..320 {
            batch.extend_from_slice(format!("BURST-{:06}\r\n", line_counter).as_bytes());
            line_counter += 1;
        }
        proxy
            .send(CustomEvent::PtyData {
                window_id,
                tab_id,
                pane_id,
                data: batch,
            })
            .expect("send PtyData failed");
    }

    let had_pty = app.drain_custom_events_with_first(None);
    assert!(had_pty);

    {
        let w = app.window_mut(window_id).expect("window exists");
        assert!(w.needs_redraw);
        w.draw();
        w.needs_redraw = false;

        let sb = &mut w.active_tab_mut().active_pane_mut().terminal.grid.scrollback;
        let sb_len = sb.len();
        assert!(
            sb_len > 10_000,
            "Expected > 10000 scrollback rows, got {}",
            sb_len
        );

        // Verify immediate retrieval before flush
        let first_row = sb.get_row(0).expect("Row 0 missing");
        let first_text: String = first_row.cells.iter().map(|c| c.character).collect();
        assert_eq!(first_text, "BURST-000000");

        let mid_row = sb.get_row(5_000).expect("Row 5000 missing");
        let mid_text: String = mid_row.cells.iter().map(|c| c.character).collect();
        assert_eq!(mid_text, "BURST-005000");

        sb.flush();
        assert!(sb.chunk_count() >= 19);
        assert!(sb.resident_row_count() <= 200 + SCROLLBACK_CHUNK_ROWS + 4 * SCROLLBACK_CHUNK_ROWS);
        clear_global_scrollback_cache();
        sb.trim_memory();
        assert!(sb.resident_row_count() <= 200 + SCROLLBACK_CHUNK_ROWS);

        let disk_row = sb.get_row(512).expect("Disk row 512 missing");
        let disk_text: String = disk_row.cells.iter().map(|c| c.character).collect();
        assert_eq!(disk_text, "BURST-000512");
    }
}
