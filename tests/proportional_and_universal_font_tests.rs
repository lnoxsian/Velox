use ab_glyph::{Font, PxScale, ScaleFont};
use velox::font::fallback::get_system_font_db;
use velox::font::resolved::ResolvedFontSet;
use velox::renderer::glyph::{GlyphCache, GlyphKey, compute_font_cell_metrics};
use velox::screen::cell::{Cell, CellFlags, Color};
use velox::screen::grid::Grid;

#[test]
fn test_universal_font_resolution_case_insensitivity_and_aliases() {
    let db = get_system_font_db();

    // 1. Lowercase resolution
    let res_lower = ResolvedFontSet::try_resolve(db, "ubuntu");
    assert!(
        res_lower.is_ok(),
        "Lowercase 'ubuntu' must resolve to a valid font face: {:?}",
        res_lower.err()
    );

    // 2. Uppercase resolution
    let res_upper = ResolvedFontSet::try_resolve(db, "UBUNTU");
    assert!(
        res_upper.is_ok(),
        "Uppercase 'UBUNTU' must resolve to a valid font face: {:?}",
        res_upper.err()
    );

    // 3. Qualifier-stripped resolution ("ubuntu non mono")
    let res_qual = ResolvedFontSet::try_resolve(db, "ubuntu non mono");
    assert!(
        res_qual.is_ok(),
        "'ubuntu non mono' must resolve to Ubuntu font face: {:?}",
        res_qual.err()
    );

    // 4. Comma-separated fallback chain
    let res_chain =
        ResolvedFontSet::try_resolve(db, "NonExistentFamilyName_XYZ_123, ubuntu, sans-serif");
    assert!(
        res_chain.is_ok(),
        "Comma-separated fallback chain must succeed when secondary candidate exists: {:?}",
        res_chain.err()
    );

    // 5. Generic CSS keyword "sans-serif"
    let res_sans = ResolvedFontSet::try_resolve(db, "sans-serif");
    assert!(
        res_sans.is_ok(),
        "Generic 'sans-serif' keyword must resolve to a system sans-serif font: {:?}",
        res_sans.err()
    );
}

#[test]
fn test_proportional_font_cell_metrics_and_baseline_calculation() {
    let db = get_system_font_db();
    let query = fontdb::Query {
        families: &[fontdb::Family::Name("Ubuntu")],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };

    if let Some(id) = db.query(&query)
        && let Some(font) = velox::font::loader::load_font_face_by_id(db, id)
    {
        let scale = PxScale::from(16.0);
        let metrics = compute_font_cell_metrics(&font, scale);

        assert!(
            metrics.cell_width >= 8,
            "Cell width for Ubuntu 16pt should accommodate representative characters: {}",
            metrics.cell_width
        );
        assert!(
            metrics.cell_height >= 16,
            "Cell height for Ubuntu 16pt must accommodate ascenders and descenders: {}",
            metrics.cell_height
        );
        assert!(
            metrics.baseline_y > 0.0 && metrics.baseline_y < metrics.cell_height as f32,
            "Baseline Y must sit within cell bounds: baseline={}, cell_height={}",
            metrics.baseline_y,
            metrics.cell_height
        );
    }
}

#[test]
fn test_clipping_prevention_on_wide_characters_in_proportional_fonts() {
    // When using proportional fonts like Ubuntu, wide characters ('W', 'm', '@') must not be clipped
    let mut cache = match GlyphCache::try_from_font_family("Ubuntu", 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return, // Skip test if Ubuntu font is not installed on this system
    };

    let wide_test_chars = ['W', 'M', 'm', 'w', '@', '%', '&'];
    for ch in wide_test_chars {
        let key = GlyphKey::new(ch, false, false, false);
        let gref = cache
            .get_or_rasterize(key)
            .expect("Rasterize wide character");
        assert!(
            gref.width >= cache.cell_width as u16,
            "Wide character '{}' width in atlas must be at least cell_width (not clipped)",
            ch
        );
        assert_eq!(
            gref.height, cache.cell_height as u16,
            "Wide character '{}' height in atlas must match cell_height",
            ch
        );

        let mask = cache.atlas.get_alpha(&gref);
        let w = gref.width as usize;
        let h = gref.height as usize;

        // Verify character is not clipped on the right (rightmost column has headroom or valid boundary)
        let mut non_zero_pixels = 0;
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] > 0 {
                    non_zero_pixels += 1;
                }
            }
        }
        assert!(
            non_zero_pixels > 0,
            "Character '{}' must render non-zero pixels",
            ch
        );
    }
}

#[test]
fn test_clipping_prevention_on_descenders_and_accents() {
    let mut cache = match GlyphCache::try_from_font_family("Ubuntu", 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return, // Skip test if Ubuntu font is not installed
    };

    let descender_chars = ['g', 'y', 'j', 'p', 'q', '|', '(', ')', '[', ']', '{', '}'];
    for ch in descender_chars {
        let key = GlyphKey::new(ch, false, false, false);
        let gref = cache.get_or_rasterize(key).expect("Rasterize descender");
        let mask = cache.atlas.get_alpha(&gref);
        let non_zero = mask.iter().filter(|&&a| a > 0).count();
        assert!(
            non_zero > 0,
            "Descender '{}' must render pixels without being clipped away",
            ch
        );
    }

    let accent_chars = ['É', 'Â', 'Å', 'Ç'];
    for ch in accent_chars {
        let key = GlyphKey::new(ch, false, false, false);
        let gref = cache
            .get_or_rasterize(key)
            .expect("Rasterize accented capital");
        let mask = cache.atlas.get_alpha(&gref);
        let non_zero = mask.iter().filter(|&&a| a > 0).count();
        assert!(
            non_zero > 0,
            "Accented character '{}' must render pixels without being clipped away",
            ch
        );
    }
}

#[test]
fn test_monospace_font_metrics_and_paddings_preserved() {
    let db = get_system_font_db();
    let query = fontdb::Query {
        families: &[fontdb::Family::Monospace],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    if let Some(font) = velox::font::loader::load_font_face(db, &query) {
        let scale = PxScale::from(16.0);
        let metrics = compute_font_cell_metrics(&font, scale);
        let scaled_font = font.as_scaled(scale);
        let adv_a = scaled_font.h_advance(font.glyph_id('A'));

        assert_eq!(
            metrics.cell_width,
            adv_a.ceil().max(1.0) as u32,
            "Monospace cell_width must equal ceil of character advance"
        );
    }
}

#[test]
fn test_wide_characters_preserve_separation_gap_in_grid() {
    let cache = match GlyphCache::try_from_font_family("Ubuntu", 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return, // Skip test if Ubuntu font is not installed
    };

    // For proportional fonts, cell_width must accommodate the widest glyph so adjacent characters do not collide
    let scale = PxScale::from(16.0);
    let scaled_font = cache.font.as_scaled(scale);
    let adv_w = scaled_font.h_advance(cache.font.glyph_id('W'));
    let adv_m = scaled_font.h_advance(cache.font.glyph_id('m'));

    assert!(
        cache.cell_width as f32 >= adv_w,
        "Proportional cell_width ({}) must be at least advance of 'W' ({:.2}) to prevent collision",
        cache.cell_width,
        adv_w
    );
    assert!(
        cache.cell_width as f32 >= adv_m,
        "Proportional cell_width ({}) must be at least advance of 'm' ({:.2}) to prevent collision",
        cache.cell_width,
        adv_m
    );
}

#[test]
fn test_software_renderer_draws_full_proportional_grid_cleanly() {
    let theme = velox::theme::theme::Theme::new();
    let cache = match GlyphCache::try_from_font_family("Ubuntu", 14.0, 1.0) {
        Ok(c) => c,
        Err(_) => return, // Skip test if Ubuntu font is not installed
    };

    let cell_w = cache.cell_width;
    let cell_h = cache.cell_height;
    let screen_w = 40 * cell_w;
    let screen_h = 8 * cell_h;

    let mut renderer = velox::renderer::CpuRenderer::new(
        "Ubuntu", 14.0, 1.0, &theme, screen_w, screen_h, true, 1.0,
    );

    let mut grid = Grid::new(
        40,
        8,
        Color {
            r: 255,
            g: 255,
            b: 255,
        },
        Color {
            r: 20,
            g: 20,
            b: 20,
        },
        50,
        false,
    );
    grid.damage.mark_all();

    // Line with wide chars, descenders, and punctuation
    let line1 = "Welcome to Velox: @user & %status = 100%";
    let line2 = "Quick brown fox jumps over lazy dog /|\\";
    let line3 = "Accents: É Â Å Ç and brackets: ([{}])";

    for (x, ch) in line1.chars().enumerate() {
        grid.cells[x] = Cell::new(
            ch,
            Color {
                r: 240,
                g: 240,
                b: 240,
            },
            Color {
                r: 20,
                g: 20,
                b: 20,
            },
            CellFlags::empty(),
        );
    }
    for (x, ch) in line2.chars().enumerate() {
        grid.cells[40 + x] = Cell::new(
            ch,
            Color {
                r: 220,
                g: 240,
                b: 255,
            },
            Color {
                r: 20,
                g: 20,
                b: 20,
            },
            CellFlags::empty(),
        );
    }
    for (x, ch) in line3.chars().enumerate() {
        grid.cells[80 + x] = Cell::new(
            ch,
            Color {
                r: 255,
                g: 220,
                b: 200,
            },
            Color {
                r: 20,
                g: 20,
                b: 20,
            },
            CellFlags::empty(),
        );
    }

    let mut fb = vec![0u32; (screen_w * screen_h) as usize];
    renderer.render_with_tab_bar(
        &grid.cells,
        &grid,
        &theme,
        0.0,
        0.0,
        true,
        velox::screen::cursor::CursorShape::Block,
        0,
        true,
        1.0,
        0.0,
        &mut fb,
        None,
    );

    let non_zero_pixels = fb.iter().filter(|&&p| p != 0).count();
    assert!(
        non_zero_pixels > 0,
        "Rendered proportional font frame must contain pixels"
    );
}

#[test]
fn test_line_height_multiplier_metrics_and_rasterization() {
    let db = get_system_font_db();
    let query = fontdb::Query {
        families: &[fontdb::Family::Monospace],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    if let Some(font) = velox::font::loader::load_font_face(db, &query) {
        let scale = PxScale::from(16.0);
        let m_default = compute_font_cell_metrics(&font, scale);
        let m_tight =
            velox::renderer::glyph::compute_font_cell_metrics_with_line_height(&font, scale, 0.85);
        let m_loose =
            velox::renderer::glyph::compute_font_cell_metrics_with_line_height(&font, scale, 1.25);

        assert!(
            m_tight.cell_height < m_default.cell_height,
            "Tight line_height (0.85) must produce strictly smaller cell_height ({} vs {})",
            m_tight.cell_height,
            m_default.cell_height
        );
        assert!(
            m_loose.cell_height > m_default.cell_height,
            "Loose line_height (1.25) must produce strictly larger cell_height ({} vs {})",
            m_loose.cell_height,
            m_default.cell_height
        );
        assert_eq!(
            m_tight.cell_width, m_default.cell_width,
            "Cell width must be unaffected by line_height"
        );
        assert!(
            m_tight.baseline_y <= m_tight.cell_height as f32,
            "Baseline Y must stay within tight cell bounds"
        );
    }

    // Verify GlyphCache with custom line_height rasterizes cleanly without panic or clipping
    let mut cache = GlyphCache::try_from_font_family_with_line_height("Monospace", 14.0, 1.5, 0.85)
        .expect("Create cache with compact line_height");
    let test_chars = ['A', 'g', 'y', 'Å', 'É', 'W', '@', '%', '_', '|'];
    for ch in test_chars {
        let key = GlyphKey::new(ch, false, false, false);
        let gref = cache.get_or_rasterize(key).expect("Rasterize character");
        assert_eq!(
            gref.height, cache.cell_height as u16,
            "Glyph height must equal compact cell_height"
        );
        let mask = cache.atlas.get_alpha(&gref);
        let non_zero = mask.iter().filter(|&&a| a > 0).count();
        assert!(
            non_zero > 0,
            "Character '{}' must render non-zero pixels under compact line_height",
            ch
        );
    }

    // Dynamic set_line_height
    cache.set_line_height(1.2);
    assert_eq!(cache.line_height, 1.2);
    let gref_loose = cache
        .get_or_rasterize(GlyphKey::new('M', false, false, false))
        .unwrap();
    assert_eq!(gref_loose.height, cache.cell_height as u16);
}

#[test]
fn test_devanagari_combining_characters_rasterization_and_rendering() {
    let default_fg = Color {
        r: 255,
        g: 255,
        b: 255,
    };
    let default_bg = Color { r: 0, g: 0, b: 0 };
    let mut grid = Grid::new(30, 2, default_fg, default_bg, 100, true);
    let devanagari_text = "नमस्ते दुनिया";

    for c in devanagari_text.chars() {
        grid.put_char(c, default_fg, default_bg, None, CellFlags::empty());
    }

    // Check cells in row 0
    let row_cells: Vec<char> = grid.cells[0..grid.cursor.x]
        .iter()
        .map(|c| c.character)
        .collect();

    println!("Devanagari row cells: {:?}", row_cells);

    let mut cache = GlyphCache::try_from_font_family("Monospace", 14.0, 1.0)
        .expect("Create cache for devanagari test");

    for (i, &ch) in row_cells.iter().enumerate() {
        let key = GlyphKey::new(ch, false, false, false);
        let gref = cache
            .get_or_rasterize(key)
            .unwrap_or_else(|| panic!("Rasterize failed for cell {} ({:?})", i, ch));
        if ch != ' ' {
            let mask = cache.atlas.get_alpha(&gref);
            let non_zero = mask.iter().filter(|&&a| a > 0).count();
            assert!(
                non_zero > 0,
                "Cell {} with char {:?} (codepoint U+{:04X}) must have non-zero rasterized pixels",
                i,
                ch,
                ch as u32
            );
        }
    }

    // Verify selection text extraction expands combining sequences back to original UTF-8
    grid.selection.start_selection(0, 0);
    grid.selection
        .update_selection(grid.cursor.x.saturating_sub(1), 0);
    let extracted = grid.extract_selection_text();
    println!("Extracted text: {:?}", extracted);
    assert_eq!(
        extracted, devanagari_text,
        "Extracted selection text must match original Devanagari string"
    );

    // Also verify Accents and Zalgo combining text
    let other_tests = ["á é í ó ú", "Z͑̄͆ͭ̒̅"];
    for test_str in other_tests {
        let mut test_grid = Grid::new(40, 2, default_fg, default_bg, 100, true);
        for c in test_str.chars() {
            test_grid.put_char(c, default_fg, default_bg, None, CellFlags::empty());
        }
        for (i, cell) in test_grid.cells[0..test_grid.cursor.x].iter().enumerate() {
            let key = GlyphKey::new(cell.character, false, false, false);
            let gref = cache.get_or_rasterize(key).unwrap_or_else(|| {
                panic!(
                    "Rasterize failed for {:?} in {:?}",
                    cell.character, test_str
                )
            });
            if cell.character != ' ' {
                let mask = cache.atlas.get_alpha(&gref);
                let non_zero = mask.iter().filter(|&&a| a > 0).count();
                assert!(
                    non_zero > 0,
                    "Cell {} with char {:?} in {:?} must have non-zero pixels",
                    i,
                    cell.character,
                    test_str
                );
            }
        }
        test_grid.selection.start_selection(0, 0);
        test_grid
            .selection
            .update_selection(test_grid.cursor.x.saturating_sub(1), 0);
        let ext = test_grid.extract_selection_text();
        assert_eq!(
            ext, test_str,
            "Extracted text must match original combining string"
        );
    }
}

#[test]
fn test_nerd_font_sizes_are_consistent_across_fonts() {
    let db = get_system_font_db();

    // 1. Verify aliases for DejaVu Nerd Font resolve correctly
    let (_font_arc1, _, name1) =
        velox::font::resolved::resolve_regular_font(db, "DejaVuSansM Nerd Font")
            .expect("Resolve DejaVuSansM Nerd Font");
    assert_eq!(name1, "DejaVuSansM Nerd Font");

    let (_font_arc2, _, name2) =
        velox::font::resolved::resolve_regular_font(db, "DejaVuSansMono Nerd Font")
            .expect("Resolve DejaVuSansMono Nerd Font alias");
    assert_eq!(name2, "DejaVuSansM Nerd Font");

    let (_font_arc3, _, name3) =
        velox::font::resolved::resolve_regular_font(db, "DejaVu Sans Mono Nerd Font")
            .expect("Resolve DejaVu Sans Mono Nerd Font alias");
    assert_eq!(name3, "DejaVuSansM Nerd Font");

    let fonts = [
        "DejaVuSansM Nerd Font",
        "DejaVuSansM Nerd Font Mono",
        "DejaVuSansMono Nerd Font",
        "Hack Nerd Font",
        "ComicShannsMono Nerd Font",
        "Ubuntu Mono",
        "monospace",
    ];

    let test_icons = [
        '\u{e702}', // git
        '\u{f07b}', // folder
        '\u{f489}', // terminal
        '\u{f015}', // home
    ];

    for font_name in &fonts {
        let mut cache = match GlyphCache::try_from_font_family(font_name, 16.0, 1.0) {
            Ok(c) => c,
            Err(_) => continue,
        };

        for &icon in &test_icons {
            let key = GlyphKey::new(icon, false, false, false);
            let gref = cache.get_or_rasterize(key).unwrap_or_else(|| {
                panic!("Rasterize icon U+{:04X} in font {}", icon as u32, font_name)
            });

            let mask = cache.atlas.get_alpha(&gref);
            let w = gref.width as usize;
            let h = gref.height as usize;
            let mut min_y = h;
            let mut max_y = 0;
            let mut count = 0;
            for y in 0..h {
                for x in 0..w {
                    if mask[y * w + x] > 0 {
                        count += 1;
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            let bbox_h = if count > 0 {
                max_y.saturating_sub(min_y) + 1
            } else {
                0
            };

            // Nerd font icons must be prominent and consistent (at least 12px for size 16, never tiny like 8px)
            assert!(
                bbox_h >= 12,
                "Icon U+{:04X} in font '{}' is too small: bbox_h={}, active_px={}, cell_height={}",
                icon as u32,
                font_name,
                bbox_h,
                count,
                cache.cell_height
            );
        }
    }
}

#[test]
fn test_nerd_font_scale_multiplier_controls_glyph_size() {
    let font_name = "DejaVuSansM Nerd Font";
    let mut cache = match GlyphCache::try_from_font_family(font_name, 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return,
    };

    let icon = '\u{e702}'; // git icon
    let key = GlyphKey::new(icon, false, false, false);

    let get_bbox_h = |c: &GlyphCache, gr: &velox::renderer::atlas::GlyphRef| -> usize {
        let mask = c.atlas.get_alpha(gr);
        let w = gr.width as usize;
        let h = gr.height as usize;
        let mut min_y = h;
        let mut max_y = 0;
        let mut count = 0;
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] > 0 {
                    count += 1;
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        if count > 0 {
            max_y.saturating_sub(min_y) + 1
        } else {
            0
        }
    };

    // 1. Default scale (1.0)
    let gref_default = cache.get_or_rasterize(key).expect("Rasterize icon at 1.0");
    let h_default = get_bbox_h(&cache, &gref_default);

    // 2. Smaller scale (0.5)
    cache.set_nerd_font_scale(0.5);
    assert_eq!(cache.nerd_font_scale, 0.5);
    let gref_small = cache.get_or_rasterize(key).expect("Rasterize icon at 0.5");
    let h_small = get_bbox_h(&cache, &gref_small);

    // 3. Larger scale (1.2)
    cache.set_nerd_font_scale(1.2);
    assert_eq!(cache.nerd_font_scale, 1.2);
    let gref_large = cache.get_or_rasterize(key).expect("Rasterize icon at 1.2");
    let h_large = get_bbox_h(&cache, &gref_large);

    assert!(
        h_small < h_default,
        "Smaller scale (0.5) must produce shorter glyph height than default (1.0): {} vs {}",
        h_small,
        h_default
    );
    assert!(
        h_large >= h_default,
        "Larger scale (1.2) must produce glyph height >= default (1.0): {} vs {}",
        h_large,
        h_default
    );

    // 4. Invalid scale clamping / defaulting
    cache.set_nerd_font_scale(50.0);
    assert_eq!(
        cache.nerd_font_scale, 1.0,
        "Out-of-range scale must default to 1.0"
    );

    // 5. CpuRenderer set_nerd_font_scale integration
    let theme = velox::theme::theme::Theme::default();
    let mut renderer =
        velox::renderer::CpuRenderer::new(font_name, 16.0, 1.0, &theme, 800, 600, true, 1.0);
    renderer.set_nerd_font_scale(1.15);
    assert_eq!(renderer.glyph_cache.nerd_font_scale, 1.15);
}

#[test]
fn test_fast_font_resolution_and_cache_roundtrip() {
    let font_name = "monospace";
    // 1. Initial fast resolve (creates cache if missing)
    let res1 = ResolvedFontSet::try_resolve_fast(font_name);
    assert!(res1.is_ok(), "Fast font resolution must succeed");

    // 2. Cache file must exist
    let cache_path = velox::font::cache::FontCache::cache_path();
    assert!(cache_path.exists(), "Cache file must exist after resolution");

    // 3. Second fast resolve must hit cache in sub-millisecond time
    let t_start = std::time::Instant::now();
    let res2 = ResolvedFontSet::try_resolve_fast(font_name);
    let duration = t_start.elapsed();
    assert!(res2.is_ok(), "Cached fast resolution must succeed");
    assert!(
        duration < std::time::Duration::from_millis(15),
        "Cached font resolution must take under 15ms (was {:?})",
        duration
    );
}

#[test]
fn test_braille_patterns_not_scaled_by_nerd_font_scale_and_consistent_dot_size() {
    let font_name = "DejaVuSansM Nerd Font";
    let mut cache = match GlyphCache::try_from_font_family(font_name, 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return,
    };

    let get_bbox = |c: &GlyphCache, gr: &velox::renderer::atlas::GlyphRef| -> (usize, usize) {
        let mask = c.atlas.get_alpha(gr);
        let w = gr.width as usize;
        let h = gr.height as usize;
        let mut min_x = w;
        let mut max_x = 0;
        let mut min_y = h;
        let mut max_y = 0;
        let mut count = 0;
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] > 0 {
                    count += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        if count > 0 {
            (
                max_x.saturating_sub(min_x) + 1,
                max_y.saturating_sub(min_y) + 1,
            )
        } else {
            (0, 0)
        }
    };

    let key_1dot = GlyphKey::new('⠁', false, false, false); // 1 dot (top-left)
    let key_2dot = GlyphKey::new('⠃', false, false, false); // 2 dots vertically
    let key_8dot = GlyphKey::new('⣿', false, false, false); // 8 dots (full 2x4 pattern)

    // 1. Default scale (1.0)
    let gref_1dot = cache.get_or_rasterize(key_1dot).expect("Rasterize 1-dot braille");
    let (w_1dot, h_1dot) = get_bbox(&cache, &gref_1dot);

    let gref_2dot = cache.get_or_rasterize(key_2dot).expect("Rasterize 2-dot braille");
    let (_w_2dot, h_2dot) = get_bbox(&cache, &gref_2dot);

    let gref_8dot = cache.get_or_rasterize(key_8dot).expect("Rasterize 8-dot braille");
    let (_w_8dot, h_8dot) = get_bbox(&cache, &gref_8dot);

    // Verify individual dot sizes are consistent and normal (not enlarged to fill full cell)
    assert!(h_1dot > 0, "1-dot braille must produce visible pixels");
    assert!(
        h_1dot < h_2dot,
        "1-dot height ({}) must be strictly smaller than 2-dot height ({})",
        h_1dot,
        h_2dot
    );
    assert!(
        h_2dot < h_8dot,
        "2-dot height ({}) must be strictly smaller than 8-dot height ({})",
        h_2dot,
        h_8dot
    );
    // In normal font metrics at 16pt, a single dot is ~2-4px, NOT a massive 12-16px circle taking the full cell
    assert!(
        h_1dot <= (cache.cell_height as usize / 3),
        "Single dot height ({}) must not take up the full cell height ({})",
        h_1dot,
        cache.cell_height
    );
    assert!(
        w_1dot <= (cache.cell_width as usize / 2),
        "Single dot width ({}) must not take up the full cell width ({})",
        w_1dot,
        cache.cell_width
    );

    // 2. Setting nerd_font_scale must NOT alter braille glyph size
    cache.set_nerd_font_scale(0.5);
    let gref_1dot_small = cache.get_or_rasterize(key_1dot).expect("Rasterize 1-dot at nfs 0.5");
    let (w_1dot_small, h_1dot_small) = get_bbox(&cache, &gref_1dot_small);
    assert_eq!(
        (w_1dot_small, h_1dot_small),
        (w_1dot, h_1dot),
        "Braille pattern must remain invariant when nerd_font_scale is 0.5"
    );

    cache.set_nerd_font_scale(2.0);
    let gref_1dot_large = cache.get_or_rasterize(key_1dot).expect("Rasterize 1-dot at nfs 2.0");
    let (w_1dot_large, h_1dot_large) = get_bbox(&cache, &gref_1dot_large);
    assert_eq!(
        (w_1dot_large, h_1dot_large),
        (w_1dot, h_1dot),
        "Braille pattern must remain invariant when nerd_font_scale is 2.0"
    );
}

#[test]
fn test_zalgo_text_and_combining_marks_rendering_integrity() {
    let font_name = "DejaVuSansM Nerd Font";
    let mut cache = match GlyphCache::try_from_font_family(font_name, 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return,
    };

    let default_fg = Color {
        r: 255,
        g: 255,
        b: 255,
    };
    let default_bg = Color { r: 0, g: 0, b: 0 };

    let zalgo_samples = [
        "Z͑̄͆ͭ̒̅",
        "Z̵a̶l̷g̴o̵",
        "H̷̛́é̵̛ĺ̶̛ĺ̸̛ớ̶",
        "ế", // Vietnamese dual-stacked accents
        "ṣ", // Dot below
    ];

    for &sample in &zalgo_samples {
        let mut grid = Grid::new(40, 2, default_fg, default_bg, 100, true);
        for c in sample.chars() {
            grid.put_char(c, default_fg, default_bg, None, CellFlags::empty());
        }

        // 1. Verify selection text retains full Unicode sequence faithfully
        grid.selection.start_selection(0, 0);
        grid.selection
            .update_selection(grid.cursor.x.saturating_sub(1), 0);
        let ext = grid.extract_selection_text();
        assert_eq!(
            ext, sample,
            "Selection text must faithfully preserve full combining sequence"
        );

        // 2. Verify rasterized glyphs do not exceed single-cell width (prevent horizontal bleeding)
        for cell in &grid.cells[0..grid.cursor.x] {
            if cell.character != ' ' {
                let key = GlyphKey::new(cell.character, false, false, false);
                let gref = cache
                    .get_or_rasterize(key)
                    .unwrap_or_else(|| panic!("Rasterize failed for {:?}", cell.character));

                assert!(
                    gref.width <= cache.cell_width as u16,
                    "Zalgo glyph width ({}) must not exceed cell width ({}) for {:?}",
                    gref.width,
                    cache.cell_width,
                    sample
                );

                // 3. Verify glyph is not an all-black solid block (preserves legibility)
                let mask = cache.atlas.get_alpha(&gref);
                let total_pixels = mask.len();
                let solid_pixels = mask.iter().filter(|&&a| a > 200).count();
                assert!(
                    solid_pixels < total_pixels * 3 / 4,
                    "Zalgo glyph must not become a completely solid ink smudge: {}/{} solid for {:?}",
                    solid_pixels,
                    total_pixels,
                    sample
                );
            }
        }
    }
}

#[test]
fn test_star_and_monochrome_symbols_classification_and_centering() {
    use velox::font::loader::{is_emoji, is_monochrome_symbol, is_nerd_font_or_pua};

    // 1. Classification: Monochrome stars and symbols are NOT emojis, but ARE nerd font / symbols
    assert!(is_monochrome_symbol('★')); // U+2605 Black Star
    assert!(is_monochrome_symbol('☆')); // U+2606 White Star
    assert!(is_monochrome_symbol('✓')); // U+2713 Check Mark
    assert!(is_monochrome_symbol('✗')); // U+2717 Ballot X

    assert!(!is_emoji('★'));
    assert!(!is_emoji('☆'));
    assert!(is_nerd_font_or_pua('★'));
    assert!(is_nerd_font_or_pua('☆'));
    assert!(is_nerd_font_or_pua('\u{f005}')); // Nerd Font star

    // True emojis must still be classified as emoji
    assert!(is_emoji('\u{2728}')); // ✨ Sparkles
    assert!(is_emoji('\u{26a0}')); // ⚠️ Warning
    assert!(is_emoji('\u{2b50}')); // ⭐ White Medium Star

    // 2. Wide Symbol / Star Centering (Prevent half-empty 2-cell rendering)
    let mut cache = match GlyphCache::try_from_font_family("Ubuntu", 16.0, 1.0) {
        Ok(c) => c,
        Err(_) => return,
    };

    let wide_key = GlyphKey::new('★', false, false, true);
    if let Some(gref) = cache.get_or_rasterize(wide_key) {
        assert_eq!(
            gref.width,
            (cache.cell_width * 2) as u16,
            "Wide star glyph buffer must span the full 2 cells ({} px)",
            cache.cell_width * 2
        );
        let mask = cache.atlas.get_alpha(&gref);
        let w = gref.width as usize;
        let h = gref.height as usize;
        let cw = cache.cell_width as usize;

        let mut left_pixels = 0;
        let mut right_pixels = 0;
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] > 0 {
                    if x < cw {
                        left_pixels += 1;
                    } else {
                        right_pixels += 1;
                    }
                }
            }
        }

        // When a wide star is rendered across 2 cells, BOTH the left cell and right cell must contain glyph ink!
        assert!(
            left_pixels > 0,
            "First cell of wide star must contain rendered pixels"
        );
        assert!(
            right_pixels > 0,
            "Second cell of wide star must NOT be empty; it must contain rendered pixels"
        );
    }
}

#[test]
fn test_symbol_overflow_rendering_space_vs_adjacent_text() {
    let theme = velox::theme::theme::Theme::new();
    let cache = match GlyphCache::try_from_font_family("Ubuntu", 14.0, 1.0) {
        Ok(c) => c,
        Err(_) => return,
    };

    let cell_w = cache.cell_width;
    let cell_h = cache.cell_height;
    let screen_w = 40 * cell_w;
    let screen_h = 4 * cell_h;

    let mut renderer = velox::renderer::CpuRenderer::new(
        "Ubuntu", 14.0, 1.0, &theme, screen_w, screen_h, true, 1.0,
    );

    let default_fg = Color { r: 255, g: 255, b: 255 };
    let default_bg = Color { r: 0, g: 0, b: 0 };

    // Row 0: Star followed by space "★ " -> star expands cleanly across 2 cells without clipping
    let mut grid = Grid::new(40, 4, default_fg, default_bg, 100, true);
    grid.damage.mark_all();
    grid.put_char('★', default_fg, default_bg, None, CellFlags::empty());
    grid.put_char(' ', default_fg, default_bg, None, CellFlags::empty());

    // Row 1: Star followed immediately by text "★A" -> star is clipped at cell boundary to avoid colliding with 'A'
    grid.cursor.y = 1;
    grid.cursor.x = 0;
    grid.put_char('★', default_fg, default_bg, None, CellFlags::empty());
    grid.put_char('A', default_fg, default_bg, None, CellFlags::empty());

    let mut fb = vec![0u32; (screen_w * screen_h) as usize];
    renderer.render_with_tab_bar(
        &grid.cells,
        &grid,
        &theme,
        0.0,
        0.0,
        true,
        velox::screen::cursor::CursorShape::Block,
        0,
        true,
        1.0,
        0.0,
        &mut fb,
        None,
    );

    // Verify row 0: Row 0 has star followed by space, renders cleanly without panic
    let row0_y = cell_h / 2;
    let mut row0_drawn = 0;
    for x in 0..(cell_w * 2) {
        let p = fb[(row0_y * screen_w + x) as usize];
        if (p & 0x00FFFFFF) != 0 {
            row0_drawn += 1;
        }
    }
    assert!(row0_drawn > 0, "Row 0 with star followed by space must render non-zero pixels");

    // Verify row 1: Star followed by 'A' fits completely inside cell 0 (both left and right halves have pixels)
    let mut row1_left = 0;
    let mut row1_right = 0;
    for y in cell_h..(cell_h * 2) {
        for x in 0..cell_w {
            let p = fb[(y * screen_w + x) as usize];
            if (p & 0x00FFFFFF) != 0 {
                if x < cell_w / 2 {
                    row1_left += 1;
                } else {
                    row1_right += 1;
                }
            }
        }
    }
    assert!(row1_left > 0, "Left half of single-cell star in '★A' must have pixels");
    assert!(row1_right > 0, "Right half of single-cell star in '★A' must have pixels");
}

#[test]
fn test_icons_and_non_emoji_symbols_render_full_without_clipping() {
    use velox::font::loader::{is_emoji, is_monochrome_symbol, is_nerd_font_or_pua};

    // Common monochrome non-emoji symbols in U+2600..=U+27BF must not be misclassified as color emojis
    for ch in ['❯', '➜', '➤', '✘', '❖', '☐', '☰', '♡'] {
        assert!(
            is_monochrome_symbol(ch),
            "Symbol {:?} (U+{:04X}) must be classified as monochrome symbol",
            ch,
            ch as u32
        );
        assert!(
            !is_emoji(ch),
            "Non-emoji symbol {:?} (U+{:04X}) must not be treated as color emoji",
            ch,
            ch as u32
        );
        assert!(
            is_nerd_font_or_pua(ch),
            "Monochrome symbol {:?} (U+{:04X}) must use symbol/icon scaling path",
            ch,
            ch as u32
        );
    }

    let fonts = ["DejaVuSansM Nerd Font", "Hack Nerd Font", "monospace"];
    let icons_and_symbols = [
        '\u{e702}', // git
        '\u{f07b}', // folder
        '\u{f489}', // terminal
        '\u{f015}', // home
        '★',
        '✓',
        '❯',
        '➜',
        '➤',
        '✘',
        '❖',
        '☐',
        '→',
        '⇒',
    ];

    for font_name in &fonts {
        let mut cache = match GlyphCache::try_from_font_family(font_name, 14.0, 1.5) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let cw = cache.cell_width as usize;

        for &ch in &icons_and_symbols {
            // 1. Single-cell constrained (e.g. followed by text or at right edge): must fit in 1 cell cleanly
            let single_key = GlyphKey::with_overflow(ch, false, false, false, false);
            if let Some(gref) = cache.get_or_rasterize(single_key) {
                assert!(
                    gref.width <= cache.cell_width as u16,
                    "Single-cell glyph {:?} (U+{:04X}) in '{}' must fit within cell_width ({} <= {})",
                    ch,
                    ch as u32,
                    font_name,
                    gref.width,
                    cache.cell_width
                );

                if !gref.is_color {
                    let mask = cache.atlas.get_alpha(&gref);
                    let w = gref.width as usize;
                    let h = gref.height as usize;
                    let mut left_ink = 0usize;
                    let mut right_ink = 0usize;
                    for y in 0..h {
                        for x in 0..w {
                            if mask[y * w + x] > 0 {
                                if x < w / 2 {
                                    left_ink += 1;
                                } else {
                                    right_ink += 1;
                                }
                            }
                        }
                    }
                    assert!(
                        left_ink > 0 && right_ink > 0,
                        "Single-cell glyph {:?} (U+{:04X}) in '{}' must render both halves (left={}, right={}, w={}, cw={})",
                        ch,
                        ch as u32,
                        font_name,
                        left_ink,
                        right_ink,
                        w,
                        cw
                    );
                }
            }

            // 2. Overflow-allowed (followed by space): may expand up to 2 cells without exceeding 2*cell_width
            let overflow_key = GlyphKey::with_overflow(ch, false, false, false, true);
            if let Some(gref) = cache.get_or_rasterize(overflow_key) {
                assert!(
                    gref.width <= (cache.cell_width * 2) as u16,
                    "Overflow glyph {:?} (U+{:04X}) in '{}' must not exceed 2*cell_width ({} <= {})",
                    ch,
                    ch as u32,
                    font_name,
                    gref.width,
                    cache.cell_width * 2
                );
            }
        }
    }
}

#[test]
fn test_renderer_adjacent_icons_and_last_column_no_half_clipping() {
    let theme = velox::theme::theme::Theme::new();
    let cache = match GlyphCache::try_from_font_family("DejaVuSansM Nerd Font", 14.0, 1.5) {
        Ok(c) => c,
        Err(_) => GlyphCache::from_font_family("monospace", 14.0, 1.5),
    };

    let cell_w = cache.cell_width;
    let cell_h = cache.cell_height;
    let cols = 20u32;
    let rows = 3u32;
    let screen_w = cols * cell_w;
    let screen_h = rows * cell_h;

    let mut renderer = velox::renderer::CpuRenderer::new(
        "DejaVuSansM Nerd Font",
        14.0,
        1.5,
        &theme,
        screen_w,
        screen_h,
        true,
        1.0,
    );

    let fg = Color { r: 255, g: 255, b: 255 };
    let bg = Color { r: 0, g: 0, b: 0 };
    let mut grid = Grid::new(cols as usize, rows as usize, fg, bg, 100, true);
    grid.damage.mark_all();

    // Row 0: Icons immediately followed by text (no spaces)
    let row0 = "\u{f07b}src \u{e702}main [✓] ❯ls";
    for ch in row0.chars() {
        grid.put_char(ch, fg, bg, None, CellFlags::empty());
    }

    // Row 1: Icon placed in the very last column
    grid.cursor.y = 1;
    grid.cursor.x = (cols - 1) as usize;
    grid.put_char('\u{f07b}', fg, bg, None, CellFlags::empty());

    let mut fb = vec![0u32; (screen_w * screen_h) as usize];
    renderer.render_with_tab_bar(
        &grid.cells,
        &grid,
        &theme,
        0.0,
        0.0,
        true,
        velox::screen::cursor::CursorShape::Block,
        0,
        true,
        1.0,
        0.0,
        &mut fb,
        None,
    );

    // Check row 0 col 0 ('\u{f07b}' before 's') has pixels in both left and right halves of cell 0
    let mut c0_left = 0;
    let mut c0_right = 0;
    for y in 0..cell_h {
        for x in 0..cell_w {
            if (fb[(y * screen_w + x) as usize] & 0x00FFFFFF) != 0 {
                if x < cell_w / 2 {
                    c0_left += 1;
                } else {
                    c0_right += 1;
                }
            }
        }
    }
    assert!(
        c0_left > 0 && c0_right > 0,
        "Folder icon before 's' must render full glyph inside cell 0 (left={}, right={})",
        c0_left,
        c0_right
    );

    // Check row 1 last column ('\u{f07b}') has pixels in both halves
    let last_x0 = (cols - 1) * cell_w;
    let mut last_left = 0;
    let mut last_right = 0;
    for y in cell_h..(cell_h * 2) {
        for dx in 0..cell_w {
            let x = last_x0 + dx;
            if (fb[(y * screen_w + x) as usize] & 0x00FFFFFF) != 0 {
                if dx < cell_w / 2 {
                    last_left += 1;
                } else {
                    last_right += 1;
                }
            }
        }
    }
    assert!(
        last_left > 0 && last_right > 0,
        "Folder icon in last column must render full glyph without half-clipping (left={}, right={})",
        last_left,
        last_right
    );
}

#[test]
fn test_icon_size_invariant_when_block_cursor_moves_to_adjacent_space() {
    let mut theme = velox::theme::theme::Theme::new();
    theme.default_fg = Color { r: 255, g: 255, b: 255 };
    theme.default_bg = Color { r: 0, g: 0, b: 0 };
    theme.cursor_color = None;
    theme.cursor_text_color = None;

    let mut renderer = velox::renderer::CpuRenderer::new(
        "monospace",
        14.0,
        1.5,
        &theme,
        400,
        120,
        true,
        1.0,
    );

    let cell_w = renderer.glyph_cache.cell_width;
    let cell_h = renderer.glyph_cache.cell_height;
    let cols = 15u32;
    let rows = 2u32;
    let screen_w = cols * cell_w;
    let screen_h = rows * cell_h;
    renderer.resize(screen_w, screen_h);

    // Pick icons/symbols that overflow past 1 cell when allow_overflow = true
    let test_chars = ['\u{f07b}', '\u{e702}', '★', '❯'];
    let mut tested_overflow_icon = false;

    for &ch in &test_chars {
        let overflow_key = GlyphKey::with_overflow(ch, false, false, false, true);
        let gref = match renderer.glyph_cache.get_or_rasterize(overflow_key) {
            Some(g) => g,
            None => continue,
        };

        let mut grid = Grid::new(cols as usize, rows as usize, theme.default_fg, theme.default_bg, 100, true);
        grid.put_char(ch, theme.default_fg, theme.default_bg, None, CellFlags::empty());
        grid.put_char(' ', theme.default_fg, theme.default_bg, None, CellFlags::empty());
        grid.cursor.y = 0;

        // 1. Render with focused Block cursor far away at col 10
        grid.damage.mark_all();
        grid.cursor.x = 10;
        let mut fb_away = vec![0u32; (screen_w * screen_h) as usize];
        renderer.render_with_tab_bar(
            &grid.cells,
            &grid,
            &theme,
            0.0,
            0.0,
            true,
            velox::screen::cursor::CursorShape::Block,
            10,
            true,
            1.0,
            0.0,
            &mut fb_away,
            None,
        );

        // 2. Render with focused Block cursor immediately to the right at cell `r` (col 1)
        grid.damage.mark_all();
        grid.cursor.x = 1;
        let mut fb_at_r = vec![0u32; (screen_w * screen_h) as usize];
        renderer.render_with_tab_bar(
            &grid.cells,
            &grid,
            &theme,
            0.0,
            0.0,
            true,
            velox::screen::cursor::CursorShape::Block,
            1,
            true,
            1.0,
            0.0,
            &mut fb_at_r,
            None,
        );

        // Cell `l` (col 0) must be pixel-for-pixel identical regardless of whether cursor is at `r` or away
        let mut l_away = Vec::with_capacity((cell_w * cell_h) as usize);
        let mut l_at_r = Vec::with_capacity((cell_w * cell_h) as usize);
        for y in 0..cell_h {
            for x in 0..cell_w {
                let idx = (y * screen_w + x) as usize;
                l_away.push(fb_away[idx]);
                l_at_r.push(fb_at_r[idx]);
            }
        }
        assert_eq!(
            l_away, l_at_r,
            "Icon {:?} (U+{:04X}) in cell `l` must not shrink or change when block cursor moves to `r`",
            ch, ch as u32
        );

        if gref.width > cell_w as u16 && !gref.is_color {
            tested_overflow_icon = true;
            // Inside block cursor `r` (col 1), the overflowing portion must render in inverted cursor text color
            // (not invisible against the block cursor background)
            let mut cursor_bg_pixels = 0usize;
            let mut inverted_glyph_pixels = 0usize;
            for y in 0..cell_h {
                for x in cell_w..(cell_w * 2) {
                    let p = fb_at_r[(y * screen_w + x) as usize] & 0x00FFFFFF;
                    if p == 0x00FFFFFF {
                        cursor_bg_pixels += 1;
                    } else {
                        inverted_glyph_pixels += 1;
                    }
                }
            }
            assert!(
                cursor_bg_pixels > 0,
                "Cell `r` must display the block cursor background for {:?} (U+{:04X})",
                ch,
                ch as u32
            );
            assert!(
                inverted_glyph_pixels > 0,
                "Overflowing tail of {:?} (U+{:04X}) in `r` must remain visible inside the block cursor",
                ch,
                ch as u32
            );

            // 3. Also verify when block cursor is on `l` (col 0), overflowing tail in `r` remains visible
            grid.damage.mark_all();
            grid.cursor.x = 0;
            let mut fb_at_l = vec![0u32; (screen_w * screen_h) as usize];
            renderer.render_with_tab_bar(
                &grid.cells,
                &grid,
                &theme,
                0.0,
                0.0,
                true,
                velox::screen::cursor::CursorShape::Block,
                0,
                true,
                1.0,
                0.0,
                &mut fb_at_l,
                None,
            );
            let mut r_visible_pixels = 0usize;
            for y in 0..cell_h {
                for x in cell_w..(cell_w * 2) {
                    let p = fb_at_l[(y * screen_w + x) as usize] & 0x00FFFFFF;
                    if p != 0 {
                        r_visible_pixels += 1;
                    }
                }
            }
            assert!(
                r_visible_pixels > 0,
                "Overflowing tail of {:?} (U+{:04X}) in `r` must remain visible when cursor is on `l`",
                ch,
                ch as u32
            );

            // 4. Non-block cursor shapes on `r` also preserve `l` pixels identically
            for shape in [
                velox::screen::cursor::CursorShape::Beam,
                velox::screen::cursor::CursorShape::Underline,
                velox::screen::cursor::CursorShape::HollowBlock,
            ] {
                grid.damage.mark_all();
                grid.cursor.x = 1;
                let mut fb_shape = vec![0u32; (screen_w * screen_h) as usize];
                renderer.render_with_tab_bar(
                    &grid.cells,
                    &grid,
                    &theme,
                    0.0,
                    0.0,
                    true,
                    shape,
                    1,
                    true,
                    1.0,
                    0.0,
                    &mut fb_shape,
                    None,
                );
                let mut l_shape = Vec::with_capacity((cell_w * cell_h) as usize);
                for y in 0..cell_h {
                    for x in 0..cell_w {
                        l_shape.push(fb_shape[(y * screen_w + x) as usize]);
                    }
                }
                assert_eq!(
                    l_away, l_shape,
                    "Icon {:?} in `l` must stay identical with {:?} cursor on `r`",
                    ch, shape
                );
            }

            // 5. Selection starting on `r` preserves `l` and renders overflowing tail in inverted selection fg
            grid.selection.start_selection(1, 0);
            grid.selection.update_selection(2, 0);
            grid.damage.mark_all();
            let mut fb_sel = vec![0u32; (screen_w * screen_h) as usize];
            renderer.render_with_tab_bar(
                &grid.cells,
                &grid,
                &theme,
                0.0,
                0.0,
                true,
                velox::screen::cursor::CursorShape::Block,
                10,
                true,
                1.0,
                0.0,
                &mut fb_sel,
                None,
            );
            let mut l_sel = Vec::with_capacity((cell_w * cell_h) as usize);
            let mut r_sel_inverted_pixels = 0usize;
            for y in 0..cell_h {
                for x in 0..cell_w {
                    l_sel.push(fb_sel[(y * screen_w + x) as usize]);
                }
                for x in cell_w..(cell_w * 2) {
                    if (fb_sel[(y * screen_w + x) as usize] & 0x00FFFFFF) != 0x00FFFFFF {
                        r_sel_inverted_pixels += 1;
                    }
                }
            }
            assert_eq!(l_away, l_sel, "Selection on `r` must not alter `l`");
            assert!(
                r_sel_inverted_pixels > 0,
                "Overflowing tail of {:?} in selected `r` must render with contrasting selection fg",
                ch
            );
            grid.selection.clear();

            // 6. Search highlight on `r` preserves `l` and renders overflowing tail with search fg
            renderer.set_search_matches(
                &[velox::screen::search::SearchMatch {
                    abs_row: 0,
                    start_col: 1,
                    end_col: 2,
                }],
                Some(0),
            );
            grid.damage.mark_all();
            let mut fb_search = vec![0u32; (screen_w * screen_h) as usize];
            renderer.render_with_tab_bar(
                &grid.cells,
                &grid,
                &theme,
                0.0,
                0.0,
                true,
                velox::screen::cursor::CursorShape::Block,
                10,
                true,
                1.0,
                0.0,
                &mut fb_search,
                None,
            );
            let mut l_search = Vec::with_capacity((cell_w * cell_h) as usize);
            let mut r_search_fg_pixels = 0usize;
            for y in 0..cell_h {
                for x in 0..cell_w {
                    l_search.push(fb_search[(y * screen_w + x) as usize]);
                }
                for x in cell_w..(cell_w * 2) {
                    if (fb_search[(y * screen_w + x) as usize] & 0x00FFFFFF) == 0 {
                        r_search_fg_pixels += 1;
                    }
                }
            }
            assert_eq!(l_away, l_search, "Search match on `r` must not alter `l`");
            assert!(
                r_search_fg_pixels > 0,
                "Overflowing tail of {:?} in search-highlighted `r` must render with contrasting search fg",
                ch
            );
            renderer.clear_search_matches();
        }
    }

    assert!(
        tested_overflow_icon,
        "At least one test icon/symbol must overflow past 1 cell width to exercise cursor overlap"
    );
}

