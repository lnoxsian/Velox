use ab_glyph::{Font, PxScale, ScaleFont};
use velox::font::fallback::get_system_font_db;
use velox::font::resolved::{
    ResolvedFontSet, SYNTHETIC_ITALIC_SHEAR, get_or_create_outlined_glyph, shear_outline,
};
use velox::renderer::glyph::{GlyphCache, GlyphKey};
use velox::screen::cell::{Cell, CellFlags, Color};
use velox::screen::grid::Grid;

#[test]
fn test_font_style_resolution_matrix() {
    let db = get_system_font_db();
    let set = ResolvedFontSet::resolve(db, "monospace");

    // 1. Regular is never synthetic italic
    assert!(
        !set.regular.synthetic_italic,
        "Regular must not be synthetic italic"
    );

    // 2. Bold style
    let bold = set.get(true, false);
    assert!(bold.font.glyph_id('A').0 != 0, "Bold face must resolve");

    // 3. Italic style
    let italic = set.get(false, true);
    assert!(italic.font.glyph_id('A').0 != 0, "Italic face must resolve");

    // 4. Bold Italic style
    let bold_italic = set.get(true, true);
    assert!(
        bold_italic.font.glyph_id('A').0 != 0,
        "Bold Italic face must resolve"
    );
}

#[test]
fn test_synthetic_italic_outline_shear_geometry() {
    let db = get_system_font_db();
    let query = fontdb::Query {
        families: &[fontdb::Family::Monospace],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let font = velox::font::loader::load_font_face(db, &query).expect("Monospace font");
    let scale = PxScale::from(16.0);
    let glyph_id = font.glyph_id('f');

    let mut outline = font.outline(glyph_id).expect("Outline for 'f'");
    let orig_bounds = outline.bounds;
    let orig_max_x = orig_bounds.max.x;

    shear_outline(&mut outline, SYNTHETIC_ITALIC_SHEAR);

    // Bounding box must expand horizontally to the right for positive ascent
    assert!(
        outline.bounds.max.x > orig_max_x,
        "Sheared bounds.max.x ({}) should exceed original ({})",
        outline.bounds.max.x,
        orig_max_x
    );

    let scaled = font.as_scaled(scale);
    let sf = scaled.scale_factor();
    let glyph = glyph_id.with_scale(scale);
    let outlined = ab_glyph::OutlinedGlyph::new(glyph, outline, sf);

    let mut non_zero_pixels = 0;
    outlined.draw(|_gx, _gy, alpha| {
        if alpha > 0.0 {
            non_zero_pixels += 1;
        }
    });

    assert!(
        non_zero_pixels > 0,
        "Transformed glyph must rasterize pixels with anti-aliasing"
    );
}

#[test]
fn test_multiple_font_sizes_synthetic_italic() {
    let sizes = [8.0, 10.0, 12.0, 14.0, 16.0, 20.0, 24.0];
    let test_chars = ['A', 'f', 'j', 'Q', '/', '@', 'W', '(', ')'];

    for &size in &sizes {
        let mut cache = GlyphCache::from_font_family("monospace", size, 1.0);
        for &ch in &test_chars {
            // Test both regular and italic styles
            let reg_key = GlyphKey::new(ch, false, false, false);
            let it_key = GlyphKey::new(ch, false, true, false);
            let bi_key = GlyphKey::new(ch, true, true, false);

            let reg_ref = cache.get_or_rasterize(reg_key);
            assert!(
                reg_ref.is_some(),
                "Failed to rasterize regular '{}' at size {}",
                ch,
                size
            );

            let it_ref = cache.get_or_rasterize(it_key);
            assert!(
                it_ref.is_some(),
                "Failed to rasterize synthetic italic '{}' at size {}",
                ch,
                size
            );

            let bi_ref = cache.get_or_rasterize(bi_key);
            assert!(
                bi_ref.is_some(),
                "Failed to rasterize bold italic '{}' at size {}",
                ch,
                size
            );
        }
    }
}

#[test]
fn test_clipping_prevention_challenging_glyphs() {
    let mut cache = GlyphCache::from_font_family("monospace", 16.0, 1.0);
    let challenging_chars = [
        '/', '\\', '(', ')', '[', ']', '{', '}', '<', '>', 'f', 'j', 'y', 'Q', '@', '&', '%', 'W',
    ];

    for &ch in &challenging_chars {
        let key = GlyphKey::new(ch, false, true, false);
        let g_ref = cache.get_or_rasterize(key).expect("Rasterize italic char");
        assert!(g_ref.width > 0, "Glyph '{}' width must be non-zero", ch);
        assert!(g_ref.height > 0, "Glyph '{}' height must be non-zero", ch);
    }
}

#[test]
fn test_combining_characters_synthetic_italic() {
    let db = get_system_font_db();
    let query = fontdb::Query {
        families: &[fontdb::Family::Monospace],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let font = velox::font::loader::load_font_face(db, &query).expect("Monospace font");
    let scale = PxScale::from(16.0);

    // Combining acute accent U+0301
    let acute_id = font.glyph_id('\u{0301}');
    if acute_id.0 != 0 {
        let outlined_shear = get_or_create_outlined_glyph(&font, acute_id, scale, true);
        assert!(
            outlined_shear.is_some(),
            "Combining accent must support synthetic italic transformation"
        );
    }
}

#[test]
fn test_cache_key_isolation_regular_vs_italic() {
    let mut cache = GlyphCache::from_font_family("monospace", 14.0, 1.0);

    let reg_key = GlyphKey::new('A', false, false, false);
    let it_key = GlyphKey::new('A', false, true, false);
    let bold_key = GlyphKey::new('A', true, false, false);
    let bi_key = GlyphKey::new('A', true, true, false);

    let reg_ref = cache.get_or_rasterize(reg_key).unwrap();
    let it_ref = cache.get_or_rasterize(it_key).unwrap();
    let bold_ref = cache.get_or_rasterize(bold_key).unwrap();
    let bi_ref = cache.get_or_rasterize(bi_key).unwrap();

    // Cache lookup must return isolated entries without collisions
    assert_eq!(cache.get(reg_key), Some(reg_ref));
    assert_eq!(cache.get(it_key), Some(it_ref));
    assert_eq!(cache.get(bold_key), Some(bold_ref));
    assert_eq!(cache.get(bi_key), Some(bi_ref));
}

#[test]
fn test_software_renderer_renders_italic_and_bold_italic_lines() {
    let theme = velox::theme::theme::Theme::new();
    let dummy_cache = velox::renderer::glyph::GlyphCache::from_font_family("monospace", 14.0, 1.0);
    let cell_w = dummy_cache.cell_width;
    let cell_h = dummy_cache.cell_height;
    let screen_w = 40 * cell_w;
    let screen_h = 10 * cell_h;

    let mut renderer = velox::renderer::CpuRenderer::new(
        "monospace",
        14.0,
        1.0,
        &theme,
        screen_w,
        screen_h,
        true,
        1.0,
    );
    let mut grid = Grid::new(
        40,
        10,
        Color {
            r: 255,
            g: 255,
            b: 255,
        },
        Color { r: 0, g: 0, b: 0 },
        100,
        false,
    );
    grid.damage.mark_all();

    // Write a test page with normal, italic, bold, and bold-italic text
    let test_line_norm = "Normal: ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123";
    let test_line_ital = "Italic: abcdefghijklmnopqrstuvwxyz /\\()";
    let test_line_bold = "Bold:   f j y Q @ & % AV To Wa";
    let test_line_bi = "BoldIt: ABCDEFGHIJKLMNOPQRSTUVWXYZ /\\";

    for (x, ch) in test_line_norm.chars().enumerate() {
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
    for (x, ch) in test_line_ital.chars().enumerate() {
        grid.cells[40 + x] = Cell::new(
            ch,
            Color {
                r: 200,
                g: 220,
                b: 255,
            },
            Color {
                r: 20,
                g: 20,
                b: 20,
            },
            CellFlags::ITALIC,
        );
    }
    for (x, ch) in test_line_bold.chars().enumerate() {
        grid.cells[80 + x] = Cell::new(
            ch,
            Color {
                r: 255,
                g: 200,
                b: 200,
            },
            Color {
                r: 20,
                g: 20,
                b: 20,
            },
            CellFlags::BOLD,
        );
    }
    for (x, ch) in test_line_bi.chars().enumerate() {
        grid.cells[120 + x] = Cell::new(
            ch,
            Color {
                r: 255,
                g: 255,
                b: 180,
            },
            Color {
                r: 20,
                g: 20,
                b: 20,
            },
            CellFlags::BOLD | CellFlags::ITALIC,
        );
    }

    let cell_w = renderer.glyph_cache.cell_width;
    let cell_h = renderer.glyph_cache.cell_height;
    let mut fb = vec![0u32; (40 * cell_w * 10 * cell_h) as usize];

    // Render should complete cleanly with 0 panics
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

    // Verify framebuffer contains non-zero rendered pixels
    let non_zero_pixels = fb.iter().filter(|&&p| p != 0).count();
    assert!(
        non_zero_pixels > 0,
        "Rendered frame must contain glyph pixels"
    );
}

#[test]
fn test_adjacent_italic_and_bold_italic_chars_do_not_clip() {
    let fonts = [
        "DejaVu Sans Mono",
        "Hack Nerd Font",
        "UbuntuSansMono Nerd Font",
        "ComicShannsMono Nerd Font",
    ];
    let probe_chars = ['W', 'M', 'K', 'X', 'N', 'V', 'Y', 'Z', 'f', 'y', '#', '&', '@', '}'];
    let mut tested_any_right_overhang = false;
    let mut tested_any_left_overhang = false;

    for &font_name in &fonts {
        let mut theme = velox::theme::theme::Theme::new();
        theme.default_bg = Color { r: 0, g: 0, b: 0 };
        theme.default_fg = Color {
            r: 255,
            g: 255,
            b: 255,
        };
        let test_cache = match GlyphCache::try_from_font_family(font_name, 12.0, 1.5) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let cell_w = test_cache.cell_width;
        let cell_h = test_cache.cell_height;
        let cols = 12usize;
        let rows = 2usize;
        let pad_x = 8u32;
        let screen_w = cols as u32 * cell_w + pad_x * 2;
        let screen_h = rows as u32 * cell_h;

        let mut renderer = velox::renderer::CpuRenderer::new(
            font_name, 12.0, 1.5, &theme, screen_w, screen_h, false, 1.0,
        );

        let red = Color { r: 255, g: 0, b: 0 };
        let blue = Color { r: 0, g: 0, b: 255 };
        let bg = Color { r: 0, g: 0, b: 0 };

        for &(bold, italic) in &[(false, true), (true, true)] {
            let flags = (if bold {
                CellFlags::BOLD
            } else {
                CellFlags::empty()
            }) | (if italic {
                CellFlags::ITALIC
            } else {
                CellFlags::empty()
            });

            for &ch in &probe_chars {
                let key = GlyphKey::new(ch, bold, italic, false);
                let Some(gref) = renderer.glyph_cache.get_or_rasterize(key) else {
                    continue;
                };
                assert!(
                    gref.allow_overhang,
                    "Standard text glyph {:?} ({font_name}, bold={bold}, italic={italic}) must allow overhang",
                    ch
                );

                let mask = renderer.glyph_cache.atlas.get_alpha(&gref);
                let gw = gref.width as usize;
                let gh = gref.height as usize;
                let lb = gref.left_bleed as usize;

                // Determine whether this glyph genuinely paints visible ink right of cell_w or left of cell origin.
                let mut mask_has_right = false;
                let mut mask_has_left = false;
                for y in 0..gh {
                    for x in 0..gw {
                        if mask[y * gw + x] >= 4 {
                            if x < lb {
                                mask_has_left = true;
                            }
                            if x >= lb + cell_w as usize {
                                mask_has_right = true;
                            }
                        }
                    }
                }

                if !mask_has_right && !mask_has_left {
                    continue;
                }

                let mut grid = Grid::new(cols, rows, theme.default_fg, bg, 10, false);
                // Place blue '.' at col 1 and col 3, red test glyph at col 2 (adjacent non-space cells on both sides).
                grid.cells[1] = Cell::new('.', blue, bg, CellFlags::empty());
                grid.cells[2] = Cell::new(ch, red, bg, flags);
                grid.cells[3] = Cell::new('.', blue, bg, CellFlags::empty());
                grid.damage.mark_all();

                let mut fb = vec![0u32; (screen_w * screen_h) as usize];
                renderer.render_with_tab_bar(
                    &grid.cells,
                    &grid,
                    &theme,
                    pad_x as f32,
                    0.0,
                    false,
                    velox::screen::cursor::CursorShape::Block,
                    10,
                    true,
                    1.0,
                    0.0,
                    &mut fb,
                    None,
                );

                let col2_x = pad_x + 2 * cell_w;
                if mask_has_right {
                    tested_any_right_overhang = true;
                    let mut right_red = 0usize;
                    for y in 0..cell_h {
                        for x in (col2_x + cell_w)..(col2_x + cell_w * 2).min(screen_w) {
                            let p = fb[(y * screen_w + x) as usize];
                            if ((p >> 16) & 0xFF) > 0 {
                                right_red += 1;
                            }
                        }
                    }
                    assert!(
                        right_red > 0,
                        "Right overhang of {:?} ({font_name}, bold={bold}, italic={italic}) must NOT be clipped when followed by non-space '.'",
                        ch
                    );
                }

                if mask_has_left {
                    tested_any_left_overhang = true;
                    let mut left_red = 0usize;
                    for y in 0..cell_h {
                        for x in (pad_x + cell_w)..col2_x {
                            let p = fb[(y * screen_w + x) as usize];
                            if ((p >> 16) & 0xFF) > 0 {
                                left_red += 1;
                            }
                        }
                    }
                    assert!(
                        left_red > 0,
                        "Left overhang of {:?} ({font_name}, bold={bold}, italic={italic}) must render left of col 2 when preceded by non-space '.'",
                        ch
                    );
                }
            }
        }
    }

    assert!(
        tested_any_right_overhang,
        "Expected at least one font/glyph with right overhang"
    );
    assert!(
        tested_any_left_overhang,
        "Expected at least one font/glyph with left overhang"
    );
}

#[test]
fn test_real_italic_glyphs_not_shrunk_and_no_dropped_edge_pixels() {
    let mut cache = match GlyphCache::try_from_font_family("DejaVu Sans Mono", 12.0, 1.5) {
        Ok(c) => c,
        Err(_) => return,
    };

    let cell_w = cache.cell_width;
    for &(bold, italic) in &[(false, true), (true, true)] {
        let resolved = cache.font_set.get(bold, italic).clone();
        let px_size = (cache.font_size * cache.font_scale_multiplier).round().max(1.0);
        let scale = PxScale::from(px_size);

        for &ch in &['W', 'M', 'K', 'X'] {
            let gid = resolved.font.glyph_id(ch);
            let Some(expected) = get_or_create_outlined_glyph(
                &resolved.font,
                gid,
                scale,
                resolved.synthetic_italic,
            ) else {
                continue;
            };
            let eb = expected.px_bounds();
            let mut expected_nonzero = 0usize;
            expected.draw(|_, _, a| {
                if (a * 255.0).round() as u8 > 0 {
                    expected_nonzero += 1;
                }
            });

            let key = GlyphKey::new(ch, bold, italic, false);
            let gref = cache.get_or_rasterize(key).expect("rasterize glyph");
            assert!(gref.allow_overhang);

            if eb.width() > cell_w as f32 {
                assert!(
                    gref.width > cell_w as u16,
                    "Real italic/bold-italic {:?} (outline width {:.1} > cell_w {}) must expand in atlas rather than shrink (got width={})",
                    ch,
                    eb.width(),
                    cell_w,
                    gref.width
                );
            }

            let mask = cache.atlas.get_alpha(&gref);
            let actual_nonzero = mask.iter().filter(|&&a| a > 0).count();
            assert_eq!(
                actual_nonzero, expected_nonzero,
                "No edge pixels should be dropped when rasterizing {:?} (bold={bold}, italic={italic})",
                ch
            );
        }
    }
}

#[test]
fn test_left_bleed_clamped_safely_at_pane_left_edge() {
    let mut theme = velox::theme::theme::Theme::new();
    theme.default_bg = Color { r: 0, g: 0, b: 0 };
    theme.default_fg = Color {
        r: 255,
        g: 255,
        b: 255,
    };
    let mut renderer = velox::renderer::CpuRenderer::new(
        "DejaVu Sans Mono",
        12.0,
        1.5,
        &theme,
        400,
        100,
        false,
        1.0,
    );
    let cell_w = renderer.glyph_cache.cell_width;
    let cell_h = renderer.glyph_cache.cell_height;
    let cols = 10usize;
    let rows = 1usize;
    let screen_w = cols as u32 * cell_w;
    let screen_h = cell_h;
    renderer.resize(screen_w, screen_h);

    let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 10, false);
    grid.cells[0] = Cell::new(
        'X',
        theme.default_fg,
        theme.default_bg,
        CellFlags::BOLD | CellFlags::ITALIC,
    );
    grid.cells[1] = Cell::new(
        'M',
        theme.default_fg,
        theme.default_bg,
        CellFlags::BOLD | CellFlags::ITALIC,
    );
    grid.damage.mark_all();

    let mut fb = vec![0u32; (screen_w * screen_h) as usize];
    renderer.render_with_tab_bar(
        &grid.cells,
        &grid,
        &theme,
        0.0,
        0.0,
        false,
        velox::screen::cursor::CursorShape::Block,
        5,
        true,
        1.0,
        0.0,
        &mut fb,
        None,
    );

    let fb_ref = &fb;
    let col0_lit = (0..cell_h)
        .flat_map(|y| (0..cell_w).map(move |x| fb_ref[(y * screen_w + x) as usize]))
        .any(|p| (p & 0x00FFFFFF) != 0);
    assert!(col0_lit, "Glyph at col 0 with padding_x=0 must render cleanly");
}

#[test]
fn test_overhang_surface_contrast_boundaries_left_and_right() {
    let mut theme = velox::theme::theme::Theme::new();
    theme.default_bg = Color { r: 0, g: 0, b: 0 };
    theme.default_fg = Color {
        r: 255,
        g: 255,
        b: 255,
    };
    theme.cursor_color = None;
    theme.cursor_text_color = None;

    let cache = match GlyphCache::try_from_font_family("DejaVu Sans Mono", 12.0, 1.5) {
        Ok(c) => c,
        Err(_) => return,
    };
    let cell_w = cache.cell_width;
    let cell_h = cache.cell_height;
    let cols = 10usize;
    let rows = 1usize;
    let screen_w = cols as u32 * cell_w;
    let screen_h = cell_h;

    let mut renderer = velox::renderer::CpuRenderer::new(
        "DejaVu Sans Mono",
        12.0,
        1.5,
        &theme,
        screen_w,
        screen_h,
        false,
        1.0,
    );

    // 1. Right overhang of bold-italic 'W' at col 1 into focused block cursor at col 2 (empty space).
    let mut grid = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 10, false);
    grid.cells[1] = Cell::new(
        'W',
        theme.default_fg,
        theme.default_bg,
        CellFlags::BOLD | CellFlags::ITALIC,
    );
    grid.cursor.x = 2;
    grid.cursor.y = 0;
    grid.damage.mark_all();

    let mut fb_right = vec![0u32; (screen_w * screen_h) as usize];
    renderer.render_with_tab_bar(
        &grid.cells,
        &grid,
        &theme,
        0.0,
        0.0,
        true,
        velox::screen::cursor::CursorShape::Block,
        2,
        true,
        1.0,
        0.0,
        &mut fb_right,
        None,
    );
    let fb_right_ref = &fb_right;
    let right_inverted = (0..cell_h)
        .flat_map(|y| {
            ((2 * cell_w)..(3 * cell_w)).map(move |x| fb_right_ref[(y * screen_w + x) as usize])
        })
        .any(|p| (p & 0x00FFFFFF) != 0x00FFFFFF);
    assert!(
        right_inverted,
        "Right overhang of bold-italic 'W' into adjacent block cursor must use contrasting fg"
    );

    // 2. Left overhang of bold-italic 'X' at col 2 into focused block cursor at col 1 (empty space).
    let mut grid_left = Grid::new(cols, rows, theme.default_fg, theme.default_bg, 10, false);
    grid_left.cells[2] = Cell::new(
        'X',
        theme.default_fg,
        theme.default_bg,
        CellFlags::BOLD | CellFlags::ITALIC,
    );
    grid_left.cursor.x = 1;
    grid_left.cursor.y = 0;
    grid_left.damage.mark_all();

    let mut fb_left = vec![0u32; (screen_w * screen_h) as usize];
    renderer.render_with_tab_bar(
        &grid_left.cells,
        &grid_left,
        &theme,
        0.0,
        0.0,
        true,
        velox::screen::cursor::CursorShape::Block,
        1,
        true,
        1.0,
        0.0,
        &mut fb_left,
        None,
    );
    let fb_left_ref = &fb_left;
    let left_inverted = (0..cell_h)
        .flat_map(|y| (cell_w..(2 * cell_w)).map(move |x| fb_left_ref[(y * screen_w + x) as usize]))
        .any(|p| (p & 0x00FFFFFF) != 0x00FFFFFF);
    assert!(
        left_inverted,
        "Left overhang of bold-italic 'X' into adjacent block cursor must use contrasting fg"
    );
}

#[test]
fn test_synthetic_bold_increases_ink_coverage() {
    let db = get_system_font_db();
    let query = fontdb::Query {
        families: &[fontdb::Family::Monospace],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let regular = velox::font::loader::load_font_face(db, &query).expect("Monospace regular font");
    let mut cache = GlyphCache::from_font_family("monospace", 16.0, 1.0);
    cache.font_set = ResolvedFontSet {
        regular: velox::font::resolved::ResolvedFont {
            font: regular.clone(),
            synthetic_italic: false,
            synthetic_bold: false,
        },
        bold: velox::font::resolved::ResolvedFont {
            font: regular.clone(),
            synthetic_italic: false,
            synthetic_bold: true,
        },
        italic: velox::font::resolved::ResolvedFont {
            font: regular.clone(),
            synthetic_italic: true,
            synthetic_bold: false,
        },
        bold_italic: velox::font::resolved::ResolvedFont {
            font: regular,
            synthetic_italic: true,
            synthetic_bold: true,
        },
    };
    cache.clear();

    let sum_alpha = |c: &mut GlyphCache, key: GlyphKey| -> u64 {
        let gref = c.get_or_rasterize(key).expect("glyph must rasterize");
        let bytes = c.atlas.get_alpha(&gref);
        bytes.iter().map(|&b| b as u64).sum()
    };

    for ch in ['A', 'B', 'g'] {
        let reg_sum = sum_alpha(&mut cache, GlyphKey::new(ch, false, false, false));
        let bold_sum = sum_alpha(&mut cache, GlyphKey::new(ch, true, false, false));
        let it_sum = sum_alpha(&mut cache, GlyphKey::new(ch, false, true, false));
        let bi_sum = sum_alpha(&mut cache, GlyphKey::new(ch, true, true, false));

        assert!(
            bold_sum > reg_sum,
            "Synthetic bold '{}' coverage ({}) must exceed regular ({})",
            ch,
            bold_sum,
            reg_sum
        );
        assert!(
            bi_sum > it_sum,
            "Synthetic bold+italic '{}' coverage ({}) must exceed italic ({})",
            ch,
            bi_sum,
            it_sum
        );
    }
}

#[test]
fn test_font_cache_bold_italic_prefers_real_bold_over_italic() {
    let db = get_system_font_db();
    let find_file = |weight: fontdb::Weight, style: fontdb::Style| -> Option<(std::path::PathBuf, u32)> {
        let q = fontdb::Query {
            families: &[fontdb::Family::Monospace],
            weight,
            stretch: fontdb::Stretch::Normal,
            style,
        };
        let id = db.query(&q)?;
        let face = db.face(id)?;
        match face.source {
            fontdb::Source::File(ref p) => Some((p.clone(), face.index)),
            _ => None,
        }
    };

    let Some((reg_path, reg_idx)) = find_file(fontdb::Weight::NORMAL, fontdb::Style::Normal) else {
        return;
    };
    let Some((bold_path, bold_idx)) = find_file(fontdb::Weight::BOLD, fontdb::Style::Normal) else {
        return;
    };
    let italic_opt = find_file(fontdb::Weight::NORMAL, fontdb::Style::Italic);

    let key = "__velox_test_bi_prefers_bold__";
    velox::font::cache::FontCache::store(
        key,
        &reg_path,
        reg_idx,
        Some((&bold_path, bold_idx)),
        false,
        italic_opt.as_ref().map(|(p, i)| (p.as_path(), *i)),
        italic_opt.is_none(),
        None,
        true,
    );

    let loaded = velox::font::cache::FontCache::load(key).expect("cached entry must load");
    assert!(
        loaded.bold_italic.synthetic_italic,
        "Expected synthetic_italic=true when using real bold fallback"
    );
    assert!(
        !loaded.bold_italic.synthetic_bold,
        "Expected synthetic_bold=false when a real bold face is available"
    );
}
