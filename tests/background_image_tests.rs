//! The background picture, with everything done on the main thread.

mod kitty_support;

use kitty_support::*;
use std::path::Path;
use velox::config::config::{BackgroundAlign, BackgroundImageMode};
use velox::graphics::live_image_bytes;
use velox::renderer::CpuRenderer;
use velox::renderer::background::BackgroundSettings;
use velox::terminal::terminal::Terminal;

/// Every pixel is different from its neighbours, so a shifted picture is always noticed.
fn write_png(path: &Path, w: u32, h: u32, alpha: u8) {
    let data: Vec<u8> = (0..w * h)
        .flat_map(|i| [(i % w * 255 / w) as u8, (i / w * 255 / h) as u8, (i * 37) as u8, alpha])
        .collect();
    let mut encoder = png::Encoder::new(std::fs::File::create(path).unwrap(), w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header().unwrap().write_image_data(&data).unwrap();
}

fn settings(file: &Path, darkness: f32) -> BackgroundSettings {
    with_mode(file, darkness, BackgroundImageMode::StretchAndFill)
}

fn with_mode(file: &Path, darkness: f32, mode: BackgroundImageMode) -> BackgroundSettings {
    BackgroundSettings::new(file, darkness, mode, (BackgroundAlign::End, BackgroundAlign::Start))
}

const MODES: [BackgroundImageMode; 4] = [
    BackgroundImageMode::StretchAndFill,
    BackgroundImageMode::ScaleAndFit,
    BackgroundImageMode::ScaleAndCrop,
    BackgroundImageMode::Tiling,
];

fn screen(dir: &Path, opacity: f32, strength: f32, alpha: u8) -> (Screen, Terminal) {
    let file = dir.join("picture.png");
    write_png(&file, 300, 310, alpha);
    let (mut screen, term) = Screen::new(opacity);
    screen.background = Some(settings(&file, 1.0 - strength));
    (screen, term)
}

/// Number of different pixels: a handful without a picture, thousands with one.
fn colours(frame: &[u32]) -> usize {
    frame.iter().collect::<std::collections::HashSet<_>>().len()
}

#[test]
fn partial_repaints_match_full_ones() {
    let dir = tempfile::tempdir().unwrap();
    for (opacity, mode) in [1.0, 0.5].into_iter().zip([MODES[0], MODES[1]]) {
        let (mut s, mut term) = screen(dir.path(), opacity, 0.7, 200);
        s.background = Some(with_mode(&dir.path().join("picture.png"), 0.3, mode));
        assert!(colours(&s.check(&mut term, "start")) > 1000);
        term.feed(b"hello \x1b[41mred\x1b[0m \x1b[7mreverse\x1b[0m \xe2\x94\x80\xe2\x94\xbc\xe2\x96\x88\xe2\x96\x92");
        s.check(&mut term, "typing");
        for i in 0..40 {
            term.feed(format!("\r\nline {i} \u{2502}\u{256d}\u{2500}\u{2592}\u{2588}").as_bytes());
            s.check(&mut term, "line scroll");
        }
        term.grid.scroll_offset = 5;
        for px in [3, 7, 11, 2] {
            s.smooth_px = px;
            s.check(&mut term, "smooth scroll");
        }
        s.smooth_px = 0;
        term.grid.scroll_offset = 0;
        s.check(&mut term, "back to the bottom");
        s.focused = false;
        s.check(&mut term, "focus lost");
        term.feed(b"\x1b[2J\x1b[H");
        s.check(&mut term, "clear");
    }
}

#[test]
fn box_characters_cut_off_by_scrolling_keep_the_picture() {
    let dir = tempfile::tempdir().unwrap();
    let frame = |line: &str| {
        let (mut s, mut term) = screen(dir.path(), 0.8, 1.0, 255);
        for _ in 0..60 {
            term.feed(format!("{line}\r\n").as_bytes());
        }
        term.grid.scroll_offset = 5;
        s.smooth_px = 4;
        s.check(&mut term, "smooth scroll")
    };
    // Only the lowest 4 pixels of the first line show, below the stroke in its middle.
    let (blank, boxes) = (frame(" "), frame(&"\u{2500}".repeat(40)));
    let strip = 4 * VIEW.0 as usize;
    assert!(colours(&blank[..strip]) > 100);
    assert!(blank[..strip] == boxes[..strip]);
    assert!(blank != boxes);
}

#[test]
fn empty_cells_show_the_picture_with_the_window_alpha() {
    let dir = tempfile::tempdir().unwrap();
    for (opacity, alpha) in [(1.0, 255u32), (0.5, 128), (0.0, 0)] {
        let (mut s, mut term) = screen(dir.path(), opacity, 1.0, 255);
        let (cols, rows) = (term.grid.width as u32, term.grid.height as u32);
        let frame = s.check(&mut term, "start");
        let bottom = (rows * s.cell.1 - 1) * VIEW.0;
        let last = &frame[bottom as usize..][..(cols * s.cell.0) as usize];
        assert!(last.iter().all(|p| p >> 24 == alpha));
        let channel = |x: usize| (last[x] >> 16) & 0xFF;
        assert!(channel(10) < alpha / 8 + 1, "dark on the left");
        assert!(channel(last.len() - 10) >= alpha * 7 / 8, "bright on the right");
    }
}

#[test]
fn every_split_has_its_own_picture() {
    let dir = tempfile::tempdir().unwrap();
    for mode in MODES {
        for opacity in [1.0, 0.5] {
            let (mut s, _) = screen(dir.path(), opacity, 1.0, 255);
            s.background = Some(with_mode(&dir.path().join("picture.png"), 0.2, mode));
            let x = VIEW.0 / 2;
            s.second_pane = Some(x as f32);
            let cols = (x - 10) / s.cell.0;
            let mut term = Terminal::new(cols as usize, (VIEW.1 / s.cell.1) as usize);
            term.set_cell_dimensions(s.cell.0, s.cell.1);
            let (w, h) = (cols * s.cell.0, term.grid.height as u32 * s.cell.1);
            let frame = s.check(&mut term, "empty splits");
            assert!(colours(&frame) > 1000, "{mode:?}");
            // Row 0 has the cursor.
            for y in s.cell.1..h {
                let row = &frame[(y * VIEW.0) as usize..][..VIEW.0 as usize];
                assert!(row[..w as usize] == row[x as usize..(x + w) as usize], "{mode:?} {y}");
            }
            for i in 0..30 {
                term.feed(format!("line {i}\r\n").as_bytes());
                s.check(&mut term, "scrolled splits");
            }
        }
    }
}

#[test]
fn invisible_pictures_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for (strength, alpha) in [(0.0, 255), (1.0, 0)] {
        let (mut s, mut term) = screen(dir.path(), 0.6, strength, alpha);
        term.feed("text \u{2500}\u{2592}".as_bytes());
        let with = s.check(&mut term, "start");
        let (mut plain, _) = Screen::new(0.6);
        assert!(with == plain.check(&mut term, "plain"));
    }
}

#[test]
fn changes_apply_to_a_running_window() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, mut term) = screen(dir.path(), 0.8, 1.0, 255);
    term.feed(b"some text");
    let picture = s.background.take();
    let plain = s.check(&mut term, "no picture");
    s.background = picture;
    let first = s.check(&mut term, "picture set");
    assert!(first != plain);
    assert_eq!(live_image_bytes(), 0, "does not use up the limit on kitty images");

    let file = dir.path().join("picture.png");
    s.background = Some(settings(&file, 0.6));
    let weaker = s.check(&mut term, "weaker");
    assert!(weaker != first);
    s.opacity = 0.3;
    assert!(s.check(&mut term, "window opacity") != weaker);
    s.opacity = 0.8;

    write_png(&file, 50, 20, 255);
    s.background = Some(settings(&file, 0.6));
    assert!(s.check(&mut term, "file replaced") != weaker);

    for bad in ["missing.png", "", "."] {
        s.background = Some(settings(&dir.path().join(bad), 0.0));
        assert!(s.check(&mut term, "unusable file") == plain);
    }
    s.background = None;
    assert!(s.check(&mut term, "picture removed") == plain);
}

#[test]
fn panes_larger_than_the_window_are_clipped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, term) = screen(dir.path(), 0.5, 1.0, 255);
    for mode in MODES {
        s.background = Some(with_mode(&dir.path().join("picture.png"), 0.0, mode));
        let new = |w, h| CpuRenderer::new("monospace", 14.0, 1.0, &s.theme, w, h, true, 0.5);
        let mut resized = new(VIEW.0, VIEW.1);
        s.draw(&mut resized, &term);
        for (w, h) in [(500, 320), (430, 100), (33, 301), (1, 1), VIEW] {
            resized.resize(w, h);
            let (a, b) = (s.draw(&mut resized, &term), s.draw(&mut new(w, h), &term));
            assert!(a == b, "{mode:?} {w}x{h}");
        }
    }
}
