use std::sync::{Arc, Mutex};
use velox::screen::cell::{Cell, CellFlags, Color};
use velox::screen::scrollback::{
    GlobalScrollbackCache, SCROLLBACK_CHUNK_ROWS, Scrollback, ScrollbackStorage,
};
use velox::terminal::terminal::Terminal;

fn make_wide_row(width: usize, storage_tag: usize, row_idx: usize) -> Vec<Cell> {
    let fg = Color {
        r: (storage_tag * 40 + (row_idx % 30)) as u8,
        g: ((row_idx * 3) % 250) as u8,
        b: ((row_idx * 7) % 250) as u8,
    };
    let bg = Color { r: 12, g: 18, b: 24 };
    let marker = format!("S{}-R{:05}-", storage_tag, row_idx);
    (0..width)
        .map(|col| {
            let ch = marker
                .as_bytes()
                .get(col)
                .map(|&b| b as char)
                .unwrap_or_else(|| (b'A' + ((col + row_idx) % 26) as u8) as char);
            Cell::new(ch, fg, bg, CellFlags::BOLD)
        })
        .collect()
}

fn verify_wide_row(sb: &Scrollback, width: usize, storage_tag: usize, row_idx: usize) {
    let expected_prefix = format!("S{}-R{:05}-", storage_tag, row_idx);
    let ok = sb
        .with_row_slice(row_idx, |cells, _| {
            assert_eq!(cells.len(), width);
            let prefix: String = cells[..expected_prefix.len()]
                .iter()
                .map(|c| c.character)
                .collect();
            assert_eq!(prefix, expected_prefix, "Mismatch at row {}", row_idx);
            true
        })
        .unwrap_or(false);
    assert!(ok, "Row {} missing from scrollback", row_idx);
}

#[test]
fn test_wide_grid_multi_storage_aggregate_byte_budget() {
    let budget = 4 * 1024 * 1024; // 4 MiB aggregate byte ceiling
    let cache = Arc::new(Mutex::new(GlobalScrollbackCache::with_limits(64, budget)));
    let width = 240; // ~1.97 MiB per 512-row chunk (fits at most 2 chunks in 4 MiB)
    let chunks_per_storage = 4usize;
    let rows_per_storage = chunks_per_storage * SCROLLBACK_CHUNK_ROWS;

    let mut storages: Vec<Scrollback> = (0..4)
        .map(|tag| {
            let storage = ScrollbackStorage::new_with_cache(Arc::clone(&cache))
                .expect("tempfile storage creation failed");
            let mut sb = Scrollback::with_storage(0, storage);
            for r in 0..rows_per_storage {
                sb.push_line(&make_wide_row(width, tag, r), false);
            }
            sb.flush();
            assert_eq!(sb.chunk_count(), chunks_per_storage);
            sb
        })
        .collect();

    // Read across all 4 storages and all 4 chunks per storage (16 chunks = ~31.5 MiB total on disk)
    for chunk_idx in 0..chunks_per_storage {
        let row_idx = chunk_idx * SCROLLBACK_CHUNK_ROWS + 7;
        for (tag, sb) in storages.iter().enumerate() {
            verify_wide_row(sb, width, tag, row_idx);

            let aggregate_bytes = cache.lock().unwrap().current_cached_bytes();
            let sum_local_bytes: usize = storages.iter().map(|s| s.cached_bytes()).sum();
            assert!(
                aggregate_bytes <= budget,
                "Aggregate cached bytes ({}) exceeded budget ({}) after reading S{} chunk {}",
                aggregate_bytes,
                budget,
                tag,
                chunk_idx
            );
            assert!(
                sum_local_bytes <= budget,
                "Sum of per-storage local cached bytes ({}) exceeded budget ({})",
                sum_local_bytes,
                budget
            );
        }
    }

    let final_bytes = cache.lock().unwrap().current_cached_bytes();
    assert!(
        final_bytes > 0 && final_bytes <= budget,
        "Expected non-zero resident cache bytes within budget {}, got {}",
        budget,
        final_bytes
    );

    // Older storages whose chunks were evicted must have 0 bytes pinned in their local caches
    assert_eq!(storages[0].cached_bytes(), 0);
    assert_eq!(storages[1].cached_bytes(), 0);

    // Dropping a storage immediately releases its cached entries
    storages.pop();
    let after_drop = cache.lock().unwrap().current_cached_bytes();
    assert!(after_drop < final_bytes);
}

#[test]
fn test_lru_eviction_across_storages_respects_local_cache_recency() {
    // Each 240-col deserialized chunk uses ~2.10 MB (131,072 Cell capacity), so 4.5 MB fits 2 chunks
    // and forces eviction on the 3rd chunk.
    let budget = 4_500_000;
    let cache = Arc::new(Mutex::new(GlobalScrollbackCache::with_limits(64, budget)));
    let width = 240;

    let mut sb_a = Scrollback::with_storage(
        0,
        ScrollbackStorage::new_with_cache(Arc::clone(&cache)).unwrap(),
    );
    let mut sb_b = Scrollback::with_storage(
        0,
        ScrollbackStorage::new_with_cache(Arc::clone(&cache)).unwrap(),
    );

    for r in 0..(2 * SCROLLBACK_CHUNK_ROWS) {
        sb_a.push_line(&make_wide_row(width, 1, r), false);
        sb_b.push_line(&make_wide_row(width, 2, r), false);
    }
    sb_a.flush();
    sb_b.flush();

    // Load chunk 0 from A (oldest), then chunk 0 from B
    verify_wide_row(&sb_a, width, 1, 5);
    verify_wide_row(&sb_b, width, 2, 5);
    assert!(cache.lock().unwrap().current_cached_bytes() <= budget);

    // Repeatedly hit chunk 0 of A via its local_cache, making A hotter than B's chunk 0
    for r in 10..25 {
        verify_wide_row(&sb_a, width, 1, r);
    }

    // Load chunk 1 from B -> forces eviction of LRU entry (B's chunk 0, NOT A's hot chunk 0)
    verify_wide_row(&sb_b, width, 2, SCROLLBACK_CHUNK_ROWS + 5);

    let aggregate = cache.lock().unwrap().current_cached_bytes();
    assert!(aggregate <= budget);
    assert!(
        sb_a.cached_bytes() > 0,
        "Hot local cache of storage A should survive eviction of colder storage B chunk"
    );
    assert!(
        sb_b.cached_bytes() <= 2_200_000,
        "Storage B should only retain chunk 1 (~1.97 MiB), got {} bytes",
        sb_b.cached_bytes()
    );
}

#[test]
fn test_eviction_does_not_invalidate_active_row_read() {
    let budget = 2_500_000; // Fits only 1 wide chunk (~1.97 MiB)
    let cache = Arc::new(Mutex::new(GlobalScrollbackCache::with_limits(64, budget)));
    let width = 240;

    let mut sb_a = Scrollback::with_storage(
        0,
        ScrollbackStorage::new_with_cache(Arc::clone(&cache)).unwrap(),
    );
    let mut sb_b = Scrollback::with_storage(
        0,
        ScrollbackStorage::new_with_cache(Arc::clone(&cache)).unwrap(),
    );

    for r in 0..SCROLLBACK_CHUNK_ROWS {
        sb_a.push_line(&make_wide_row(width, 3, r), false);
        sb_b.push_line(&make_wide_row(width, 4, r), false);
    }
    sb_a.flush();
    sb_b.flush();

    // Prime sb_a chunk 0 in global + local caches
    verify_wide_row(&sb_a, width, 3, 0);
    assert!(sb_a.cached_bytes() > 0);

    // Hold an active row slice in sb_a while sb_b triggers eviction of sb_a's chunk
    let expected_row = make_wide_row(width, 3, 123);
    let verified = sb_a
        .with_row_slice(123, |cells, wrapped| {
            assert!(!wrapped);
            // Trigger eviction of sb_a's chunk from BOTH global_cache and sb_a.local_cache mid-read
            verify_wide_row(&sb_b, width, 4, 42);
            assert_eq!(
                sb_a.cached_bytes(),
                0,
                "sb_a chunk should have been evicted from local_cache during sb_b read"
            );
            assert!(cache.lock().unwrap().current_cached_bytes() <= budget);

            // Active row read slice must remain valid and intact!
            assert_eq!(cells, expected_row.as_slice());
            true
        })
        .unwrap_or(false);
    assert!(verified);

    // Re-reading sb_a after eviction transparently reloads from disk
    verify_wide_row(&sb_a, width, 3, 123);
    assert!(cache.lock().unwrap().current_cached_bytes() <= budget);
}

#[test]
fn test_oversized_chunk_exceeding_byte_budget_reads_without_caching() {
    let budget = 1_000_000; // ~0.95 MiB
    let cache = Arc::new(Mutex::new(GlobalScrollbackCache::with_limits(64, budget)));
    let width = 240; // ~1.97 MiB per chunk > budget

    let mut sb = Scrollback::with_storage(
        0,
        ScrollbackStorage::new_with_cache(Arc::clone(&cache)).unwrap(),
    );
    for r in 0..(SCROLLBACK_CHUNK_ROWS + 50) {
        sb.push_line(&make_wide_row(width, 7, r), false);
    }
    sb.flush();

    verify_wide_row(&sb, width, 7, 0);
    verify_wide_row(&sb, width, 7, 250);
    verify_wide_row(&sb, width, 7, 511);

    assert_eq!(cache.lock().unwrap().current_cached_bytes(), 0);
    assert_eq!(sb.cached_bytes(), 0);
}

#[test]
fn test_wide_terminal_multi_pane_cache_ceiling() {
    let budget = 6 * 1024 * 1024; // 6 MiB ceiling across 3 wide 500-column terminals
    let cache = Arc::new(Mutex::new(GlobalScrollbackCache::with_limits(64, budget)));

    let mut terminals: Vec<Terminal> = (0..3)
        .map(|pane_idx| {
            let mut term = Terminal::new(500, 24);
            let storage = ScrollbackStorage::new_with_cache(Arc::clone(&cache))
                .expect("tempfile creation failed");
            term.grid.scrollback = Scrollback::with_storage(50, storage);

            let line_tail: String = (0..450).map(|c| (b'a' + (c % 26) as u8) as char).collect();
            for i in 0..2_500 {
                let payload = format!(
                    "\x1b[38;2;100;180;240mP{}-LINE-{:05}-\x1b[0m{}\r\n",
                    pane_idx, i, line_tail
                );
                term.feed(payload.as_bytes());
            }
            term.grid.scrollback.flush();
            term
        })
        .collect();

    // Read multiple disk chunks across all 3 wide terminals
    for step in 0..4 {
        let row_idx = step * SCROLLBACK_CHUNK_ROWS + 10;
        for (pane_idx, term) in terminals.iter_mut().enumerate() {
            let expected_prefix = format!("P{}-LINE-{:05}-", pane_idx, row_idx);
            let actual_prefix: String = term
                .grid
                .scrollback
                .with_row_slice(row_idx, |cells, _| {
                    cells[..expected_prefix.len()]
                        .iter()
                        .map(|c| c.character)
                        .collect()
                })
                .expect("Wide terminal disk row missing");
            assert_eq!(actual_prefix, expected_prefix);

            let cached = cache.lock().unwrap().current_cached_bytes();
            assert!(
                cached <= budget,
                "Wide terminal cache bytes ({}) exceeded ceiling ({})",
                cached,
                budget
            );
        }
    }
}
