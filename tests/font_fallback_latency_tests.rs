use std::time::{Duration, Instant};
use velox::font::fallback::{
    FallbackManager, get_system_font_db, is_system_font_db_ready,
    warm_system_font_db_in_background,
};

const TEST_GLYPHS: &[(&str, char)] = &[
    ("CJK", '中'),
    ("emoji", '\u{1f980}'),
    ("symbol", '✓'),
    ("pua", '\u{e0b0}'),
];

fn set_isolated_cache_home(dir: &tempfile::TempDir) {
    // SAFETY: Each test in this file is intended to be invoked with `--exact` in its own process
    // (or `--test-threads=1`), keeping env mutation isolated from concurrent threads.
    unsafe {
        std::env::set_var("XDG_CACHE_HOME", dir.path());
    }
}

#[test]
fn cold_db_and_first_fallback_latency() {
    let dir = tempfile::tempdir().unwrap();
    set_isolated_cache_home(&dir);

    let was_ready = is_system_font_db_ready();
    let mut manager = FallbackManager::new();
    let mut resolved = 0usize;

    let t_total = Instant::now();
    for (label, ch) in TEST_GLYPHS {
        let t0 = Instant::now();
        let hit = manager.find_fallback_for_char(*ch);
        let dt = t0.elapsed();
        if hit.is_some() {
            resolved += 1;
        }
        eprintln!(
            "[cold]   first {:<7} U+{:04X}: {:>8.2} ms (found={})",
            label,
            *ch as u32,
            dt.as_secs_f64() * 1000.0,
            hit.is_some()
        );
    }
    let total_dt = t_total.elapsed();
    let db_ready = is_system_font_db_ready();
    let db_faces = if db_ready {
        get_system_font_db().len()
    } else {
        0
    };
    eprintln!(
        "[cold]   was_ready={was_ready}, db_ready={db_ready}, faces={db_faces}, resolved={resolved}/{}, total={:.2} ms",
        TEST_GLYPHS.len(),
        total_dt.as_secs_f64() * 1000.0
    );
    assert!(db_ready);
}

#[test]
fn warmed_db_first_fallback_latency() {
    let dir = tempfile::tempdir().unwrap();
    set_isolated_cache_home(&dir);

    let t_warm = Instant::now();
    warm_system_font_db_in_background();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !is_system_font_db_ready() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let warm_dt = t_warm.elapsed();
    assert!(is_system_font_db_ready(), "fontdb warmup must complete");
    eprintln!(
        "[warmed] background fontdb load: {:.2} ms (faces={})",
        warm_dt.as_secs_f64() * 1000.0,
        get_system_font_db().len()
    );

    // Cold FallbackCache, warmed SYSTEM_FONT_DB
    let mut cold_cache_mgr = FallbackManager::new();
    let t_first = Instant::now();
    for (label, ch) in TEST_GLYPHS {
        let t0 = Instant::now();
        let hit = cold_cache_mgr.find_fallback_for_char(*ch);
        let dt = t0.elapsed();
        eprintln!(
            "[warmed] first {:<7} U+{:04X}: {:>8.2} ms (found={})",
            label,
            *ch as u32,
            dt.as_secs_f64() * 1000.0,
            hit.is_some()
        );
    }
    eprintln!(
        "[warmed] total first lookup (cold fallback_cache.bin): {:.2} ms",
        t_first.elapsed().as_secs_f64() * 1000.0
    );

    // Fresh FallbackManager reading the newly populated fallback_cache.bin
    let mut warm_cache_mgr = FallbackManager::new();
    let t_cached = Instant::now();
    for (label, ch) in TEST_GLYPHS {
        let t0 = Instant::now();
        let hit = warm_cache_mgr.find_fallback_for_char(*ch);
        let dt = t0.elapsed();
        eprintln!(
            "[cached] first {:<7} U+{:04X}: {:>8.2} ms (found={})",
            label,
            *ch as u32,
            dt.as_secs_f64() * 1000.0,
            hit.is_some()
        );
    }
    eprintln!(
        "[cached] total first lookup (warm fallback_cache.bin): {:.2} ms",
        t_cached.elapsed().as_secs_f64() * 1000.0
    );
}

#[test]
fn background_warmup_is_idempotent() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(warm_system_font_db_in_background);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !is_system_font_db_ready() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(is_system_font_db_ready());
}
