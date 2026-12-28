use std::fs;
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixListener;
use std::time::Duration;
use velox::config::defaults::default_config;
use velox::config::watcher::ConfigWatcher;
use velox::font::cache::FallbackCache;
use velox::ipc::{send_ipc_message_to_with_timeout, IpcMessage};
use velox::renderer::backend::{create_renderer_from_assets, resolve_startup_assets};
use velox::renderer::glyph::{GlyphCache, GlyphKey};
use velox::terminal::terminal::Terminal;
use velox::window::desktop::{CachedDesktopSettings, DesktopCache, DESKTOP_CACHE_VERSION};

#[test]
fn test_fallback_cache_roundtrip_and_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let font_path = dir.path().join("nerd_fallback.ttf");
    let cache_path = dir.path().join("fallback_cache.bin");

    fs::write(&font_path, b"initial dummy fallback font bytes").unwrap();
    FallbackCache::record_entry_at(&cache_path, &font_path, 0, false);

    let loaded = FallbackCache::load_from_path(&cache_path);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].face.path, font_path);
    assert_eq!(loaded[0].face.face_index, 0);
    assert!(!loaded[0].is_color_bitmap);

    // Modifying font file changes size/mtime and invalidates cached entry
    std::thread::sleep(Duration::from_millis(50));
    fs::write(
        &font_path,
        b"updated dummy fallback font bytes with different size",
    )
    .unwrap();
    let after_modify = FallbackCache::load_from_path(&cache_path);
    assert!(
        after_modify.is_empty(),
        "Modified fallback font file must invalidate cache entry"
    );
}

#[test]
fn test_desktop_cache_roundtrip_and_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let cache_path = dir.path().join("desktop_cache.bin");

    let settings = CachedDesktopSettings {
        cache_version: DESKTOP_CACHE_VERSION,
        desktop_env: "GNOME".to_string(),
        dconf_mtime_secs: 1700000000,
        dconf_mtime_nanos: 123456789,
        button_layout: Some(":minimize,maximize,close".to_string()),
        is_dark: Some(true),
        gtk_theme_name: Some("Adwaita-dark".to_string()),
        wm_theme_name: None,
        titlebar_font: None,
        titlebar_font_file: None,
        text_scaling_factor: None,
        double_click_ms: None,
        cursor_theme: Some("Adwaita".to_string()),
        cursor_size: Some(24),
    };

    DesktopCache::store_to_path(&cache_path, &settings);

    let hit = DesktopCache::load_valid_from_path(&cache_path, "GNOME", (1700000000, 123456789));
    assert_eq!(hit.as_ref(), Some(&settings));

    // Mismatched dconf mtime must miss
    let stale_mtime =
        DesktopCache::load_valid_from_path(&cache_path, "GNOME", (1700000001, 123456789));
    assert!(stale_mtime.is_none());

    // Mismatched desktop environment must miss
    let wrong_de = DesktopCache::load_valid_from_path(&cache_path, "KDE", (1700000000, 123456789));
    assert!(wrong_de.is_none());
}

#[test]
fn test_lazy_glyph_cache_and_shared_startup_assets() {
    let config = default_config();
    let assets = resolve_startup_assets(&config).expect("Startup asset resolution must succeed");
    let expected_cw = assets.metrics.cell_width;
    let expected_ch = assets.metrics.cell_height;

    let (mut renderer, theme) = create_renderer_from_assets(assets, 800, 600, &config);
    assert_eq!(renderer.glyph_cache.cell_width, expected_cw);
    assert_eq!(renderer.glyph_cache.cell_height, expected_ch);

    // Tab glyph cache starts with 0 atlas bytes until first tab draw
    assert_eq!(renderer.tab_glyph_cache.atlas.total_capacity_bytes(), 0);
    assert!(renderer
        .tab_glyph_cache
        .get(GlyphKey::new('A', false, false, false))
        .is_none());

    // On-demand rasterization matches eager GlyphCache::try_from_font_family
    let mut eager = GlyphCache::try_from_font_family(
        config.font_family(),
        config.font_size(),
        config.font_scale_multiplier().unwrap_or(1.5),
    )
    .expect("Eager GlyphCache must build");

    let lazy_ref = renderer
        .glyph_cache
        .get_or_rasterize(GlyphKey::new('M', false, false, false))
        .expect("Lazy glyph must rasterize");
    let eager_ref = eager
        .get_or_rasterize(GlyphKey::new('M', false, false, false))
        .expect("Eager glyph must exist");

    assert_eq!(lazy_ref.width, eager_ref.width);
    assert_eq!(lazy_ref.height, eager_ref.height);
    assert_eq!(
        renderer.glyph_cache.atlas.get_alpha(&lazy_ref),
        eager.atlas.get_alpha(&eager_ref)
    );

    let terminal = Terminal::with_config_and_theme(80, 24, &config, theme.clone());
    assert_eq!(terminal.theme.default_bg, theme.default_bg);
    assert_eq!(terminal.theme.default_fg, theme.default_fg);
}

#[test]
fn test_config_watcher_from_resolved_path() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    {
        let mut f = fs::File::create(&cfg_path).unwrap();
        writeln!(f, "shell = \"/bin/sh\"").unwrap();
    }

    let mut watcher = ConfigWatcher::from_resolved_path(Some(&cfg_path))
        .expect("ConfigWatcher must initialize from resolved path");
    assert_eq!(watcher.watch_dir, dir.path());

    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&cfg_path)
            .unwrap();
        writeln!(f, "shell = \"/bin/bash\"").unwrap();
        f.sync_all().unwrap();
    }

    std::thread::sleep(Duration::from_millis(10));
    assert!(watcher.check_events());
}

#[test]
fn test_ipc_timeout_bounds_stale_unresponsive_socket() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("hung.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    // Accept connection and hold it open without responding
    let _server = std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            std::thread::sleep(Duration::from_millis(400));
            let _ = stream.shutdown(Shutdown::Both);
        }
    });

    let t0 = std::time::Instant::now();
    let res =
        send_ipc_message_to_with_timeout(&sock_path, &IpcMessage::Ping, Duration::from_millis(50));
    let elapsed = t0.elapsed();

    assert!(res.is_err());
    assert!(
        elapsed < Duration::from_millis(250),
        "Timed-out IPC probe took too long: {:?}",
        elapsed
    );
}

#[test]
fn test_cli_flags_skip_gsettings_cursor_discovery() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let shim_dir = dir.path().join("bin");
    fs::create_dir_all(&shim_dir).unwrap();
    let marker = dir.path().join("gsettings_called.log");
    let shim_path = shim_dir.join("gsettings");
    fs::write(
        &shim_path,
        format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nsleep 0.6\nexit 1\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&shim_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&shim_path, perms).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{}", shim_dir.display(), orig_path);
    let bin = env!("CARGO_BIN_EXE_velox");

    for flag in ["--version", "--help", "--banner"] {
        let t0 = std::time::Instant::now();
        let output = std::process::Command::new(bin)
            .arg(flag)
            .env("PATH", &new_path)
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env_remove("XCURSOR_THEME")
            .env_remove("XCURSOR_SIZE")
            .output()
            .expect("velox binary must run");
        let elapsed = t0.elapsed();

        assert!(output.status.success(), "{flag} exited with {:?}", output.status);
        assert!(
            !marker.exists(),
            "{flag} must not invoke gsettings (marker was created)"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "{flag} took too long: {:?}",
            elapsed
        );
    }
}
