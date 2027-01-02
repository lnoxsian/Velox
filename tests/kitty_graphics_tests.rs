//! End-to-end tests of the Kitty graphics protocol: bytes in, replies, grid state and pixels out.
#![allow(clippy::single_range_in_vec_init)]

use velox::app::split::PaneRect;
use velox::clipboard::clipboard::base64_encode;
use velox::graphics::{MAX_PLACEMENTS, MAX_STORE_BYTES};
use velox::renderer::{CpuPaneRenderData, CpuRenderer};
use velox::screen::cursor::CursorShape;
use velox::terminal::terminal::Terminal;
use velox::theme::theme::Theme;

const CELL_W: u32 = 10;
const CELL_H: u32 = 20;

fn terminal(cols: usize, rows: usize) -> Terminal {
    let mut term = Terminal::new(cols, rows);
    term.set_cell_dimensions(CELL_W, CELL_H);
    term
}

fn command(control: &str, data: &[u8]) -> Vec<u8> {
    format!("\x1b_G{control};{}\x1b\\", base64_encode(data)).into_bytes()
}

fn rgba(w: u32, h: u32) -> Vec<u8> {
    (0..w * h).flat_map(|i| [(i * 7) as u8, (i / w * 5) as u8, 200, 255]).collect()
}

/// Transmits and displays an image covering `cols` x `rows` cells.
fn show(term: &mut Terminal, cols: u32, rows: u32, extra: &str) {
    let (w, h) = (cols * CELL_W, rows * CELL_H);
    term.feed(&command(&format!("a=T,f=32,s={w},v={h}{extra}"), &rgba(w, h)));
}

fn take_reply(term: &mut Terminal) -> String {
    String::from_utf8(std::mem::take(&mut term.outgoing)).unwrap()
}

/// Screen rows (relative to the active screen) of each placement.
fn screen_rows(term: &Terminal) -> Vec<std::ops::Range<i64>> {
    let grid = term.active_grid();
    let history = grid.scrollback.len() as i64;
    let Some(store) = &grid.graphics else {
        return Vec::new();
    };
    let rows = store.placements().iter().map(|p| store.rows(p));
    rows.map(|r| r.start - history..r.end - history).collect()
}

fn image_count(term: &Terminal) -> usize {
    term.active_grid().graphics.as_ref().map_or(0, |g| g.image_count())
}

fn cursor(term: &Terminal) -> (usize, usize) {
    (term.active_grid().cursor.x, term.active_grid().cursor.y)
}

fn row_text(term: &Terminal, y: usize) -> String {
    let grid = term.active_grid();
    let start = grid.physical_row(y) * grid.width;
    let text: String = grid.cells[start..start + grid.width].iter().map(|c| c.character).collect();
    text.trim_end().to_string()
}

// ── Transmission and replies ────────────────────────────────────────────────

#[test]
fn replies_follow_the_quiet_setting() {
    let mut term = terminal(80, 24);
    for (control, expected) in [
        ("a=q,i=5,f=24,s=1,v=1", "\x1b_Gi=5;OK\x1b\\"),
        ("a=q,i=5,f=24,s=1,v=1,q=1", ""),
        ("a=q,f=24,s=1,v=1", ""),
        ("a=q,i=5,f=24,s=2,v=1", "\x1b_Gi=5;ENODATA:insufficient image data\x1b\\"),
        ("a=q,i=5,f=24,s=2,v=1,q=1", "\x1b_Gi=5;ENODATA:insufficient image data\x1b\\"),
        ("a=q,i=5,f=24,s=2,v=1,q=2", ""),
        ("a=T,i=5,p=9,f=24,s=1,v=1", "\x1b_Gi=5,p=9;OK\x1b\\"),
        ("a=t,I=3,f=24,s=1,v=1", "\x1b_Gi=2147483648,I=3;OK\x1b\\"),
    ] {
        term.feed(&command(control, &[1, 2, 3]));
        assert_eq!(take_reply(&mut term), expected, "{control}");
    }
}

#[test]
fn unsupported_features_are_refused_without_side_effects() {
    let mut term = terminal(80, 24);
    for control in [
        "a=T,i=1,t=f,f=100",
        "a=T,i=1,t=t,f=100",
        "a=T,i=1,t=s,f=24,s=1,v=1",
        "a=T,i=1,U=1,f=24,s=1,v=1",
        "a=T,i=1,P=2,f=24,s=1,v=1",
        "a=T,i=1,I=2,f=24,s=1,v=1",
        "a=f,i=1",
        "a=a,i=1",
        "a=Z,i=1",
    ] {
        term.feed(&command(control, b"/etc/passwd"));
        assert!(take_reply(&mut term).starts_with("\x1b_Gi=1"), "{control}");
        assert!(term.active_grid().graphics.is_none(), "{control}");
        assert_eq!(cursor(&term), (0, 0), "{control}");
    }
    term.feed(b"\x1b_Ga=p,i=77\x1b\\");
    assert_eq!(take_reply(&mut term), "\x1b_Gi=77;ENOENT:image not found\x1b\\");
}

#[test]
fn replies_never_echo_client_bytes() {
    let mut term = terminal(80, 24);
    term.feed(b"\x1b_Gi=1,a=rm -rf,f=;$(evil)\n\x1b\\\x1b_Gi=1,a=p,evil=1;evil\x1b\\");
    let reply = take_reply(&mut term);
    assert!(!reply.contains("evil") && !reply.contains("rm ") && !reply.contains('\n'));
}

#[test]
fn sequence_split_at_every_byte_gives_the_same_result() {
    let mut seq = command("a=T,i=4,f=24,s=2,v=2,m=1,q=0", &[1, 2, 3, 4, 5]);
    seq.extend(command("m=1", &[6, 7, 8]));
    seq.extend(command("m=0", &[9, 10, 11, 12]));
    seq.extend_from_slice(b"ok");
    for split in 0..=seq.len() {
        let mut term = terminal(80, 24);
        term.feed(&seq[..split]);
        term.feed(&seq[split..]);
        assert_eq!(take_reply(&mut term), "\x1b_Gi=4;OK\x1b\\", "split {split}");
        let store = term.grid.graphics.as_ref().unwrap();
        let expected = [0xFF010203, 0xFF040506, 0xFF070809, 0xFF0A0B0C];
        assert_eq!(&store.placements()[0].image.pixels[..], &expected);
        assert_eq!(row_text(&term, 0), " ok");
    }
}

#[test]
fn interrupted_upload_does_not_corrupt_the_next_one() {
    let mut term = terminal(80, 24);
    term.feed(&command("a=T,i=1,f=24,s=9,v=9,m=1", &[1; 30]));
    term.feed(&command("a=T,i=2,f=24,s=1,v=1", &[1, 2, 3]));
    assert_eq!(take_reply(&mut term), "\x1b_Gi=2;OK\x1b\\");
    assert_eq!(image_count(&term), 1);

    // Aborted by another escape sequence in the middle of a chunk.
    term.feed(b"\x1b_Ga=T,i=3,f=24,s=1,v=1;AAA\x1b[1;1HX");
    assert_eq!(row_text(&term, 0), "X");
    assert_eq!(take_reply(&mut term), "");
}

#[test]
fn oversized_uploads_are_rejected_once_and_memory_is_released() {
    let mut term = terminal(80, 24);
    term.feed(&command("a=T,i=1,f=24,s=1,v=1,m=1", &[0; 300]));
    for _ in 0..10 {
        term.feed(&command("m=1", &[0; 3000]));
    }
    assert_eq!(take_reply(&mut term), "");
    term.feed(&command("m=0", &[]));
    assert_eq!(take_reply(&mut term), "\x1b_Gi=1;EFBIG:too much data\x1b\\");

    // One endless APC string is cut off at the parser.
    term.feed(b"\x1b_Ga=T,i=1,f=100;");
    for _ in 0..40 {
        term.feed(&vec![b'A'; 1024 * 1024]);
    }
    assert!(term.parser.apc_buf.capacity() <= 8 * 1024);
    term.feed(b"\x1b\\ok");
    assert_eq!(row_text(&term, 0), "ok");
}

#[test]
fn quotas_hold_under_repeated_transmission() {
    let mut term = terminal(80, 24);
    for _ in 0..MAX_PLACEMENTS + 200 {
        term.feed(&command("a=T,f=24,s=1,v=1,C=1", &[1, 2, 3]));
    }
    let store = term.grid.graphics.as_ref().unwrap();
    assert!(store.placements().len() <= MAX_PLACEMENTS);

    let big = flate_zeros(4000 * 4000 * 4); // 64 MB decoded
    for id in 1..=6 {
        term.feed(&command(&format!("a=T,i={id},f=32,s=4000,v=4000,o=z,C=1"), &big));
        let store = term.grid.graphics.as_ref().unwrap();
        assert!(store.total_bytes() <= MAX_STORE_BYTES);
    }
    term.feed(b"\x1bc");
    assert!(term.grid.graphics.is_none());
}

fn flate_zeros(len: usize) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(&vec![0; len]).unwrap();
    e.finish().unwrap()
}

// ── Cursor movement, scrolling and erasing ──────────────────────────────────

#[test]
fn cursor_moves_past_the_image() {
    let mut term = terminal(80, 24);
    show(&mut term, 4, 3, "");
    assert_eq!(cursor(&term), (4, 2));
    show(&mut term, 4, 3, ",C=1");
    assert_eq!(cursor(&term), (4, 2));
    assert_eq!(screen_rows(&term), [0..3, 2..5]);
    // Reaching the right edge continues on the next line.
    show(&mut term, 76, 1, "");
    assert_eq!(cursor(&term), (0, 3));
}

#[test]
fn tall_image_scrolls_into_history_and_comes_back() {
    let mut term = terminal(20, 6);
    term.feed(b"top\r\n");
    show(&mut term, 4, 10, "");
    assert_eq!(cursor(&term), (4, 5));
    assert_eq!(screen_rows(&term), [-4..6]);
    assert_eq!(term.grid.scrollback.len(), 5);
    term.feed(b"\r\nnext\r\n");
    assert_eq!(screen_rows(&term), [-6..4]);
}

#[test]
fn scrollback_eviction_frees_images() {
    let mut term = terminal(20, 6);
    let limit = 50;
    term.grid.scrollback = velox::screen::scrollback::Scrollback::new(limit, false);
    show(&mut term, 2, 2, "");
    for _ in 0..limit + 20 {
        term.feed(b"x\r\n");
    }
    assert!(term.grid.graphics.is_none());
}

#[test]
fn scroll_regions_move_and_clip_images() {
    let mut term = terminal(20, 10);
    term.feed(b"\x1b[3;8r\x1b[4;1H"); // rows 2..8 scroll, cursor on row 3
    show(&mut term, 2, 3, ",C=1");
    term.feed(b"\x1b[2S");
    assert_eq!(screen_rows(&term), [2..4], "top row cut by the region");
    term.feed(b"\x1b[T");
    assert_eq!(screen_rows(&term), [3..5]);
    term.feed(b"\x1b[3;1H\x1b[2L");
    assert_eq!(screen_rows(&term), [5..7]);
    term.feed(b"\x1b[3;1H\x1b[M");
    assert_eq!(screen_rows(&term), [4..6]);

    // An image taller than the region never spills above it.
    let mut term = terminal(20, 10);
    term.feed(b"\x1b[1;5r\x1b[2;1H");
    show(&mut term, 2, 8, "");
    assert_eq!(screen_rows(&term), [0..5]);
    assert_eq!(cursor(&term), (2, 4));
}

#[test]
fn only_full_clears_remove_images() {
    let mut term = terminal(20, 10);
    show(&mut term, 2, 2, ",i=1");
    term.feed(b"\x1b[H\x1b[J\x1b[1J\x1b[2K\x1b[5X");
    assert_eq!(screen_rows(&term).len(), 1);
    term.feed(b"\x1b[2J");
    assert!(term.grid.graphics.is_none());
}

#[test]
fn alternate_screen_has_its_own_images() {
    let mut term = terminal(20, 10);
    show(&mut term, 2, 2, "");
    term.feed(b"\x1b[?1049h");
    assert!(screen_rows(&term).is_empty());
    show(&mut term, 3, 3, "");
    for _ in 0..9 {
        term.feed(b"\n");
    }
    assert_eq!(screen_rows(&term), [-2..1]);
    term.feed(b"\x1b[?1049l");
    assert_eq!(screen_rows(&term), [0..2]);
    assert!(term.alt_grid.graphics.is_none());
}

#[test]
fn delete_selectors() {
    // Image 1 at col 0 rows 0..2, image 2 at col 5 rows 0..2 (z=3), image 3 at col 0 rows 5..7.
    let setup = || {
        let mut term = terminal(20, 10);
        show(&mut term, 2, 2, ",i=1,p=1,C=1");
        term.feed(b"\x1b[1;6H");
        show(&mut term, 2, 2, ",i=2,z=3,C=1");
        term.feed(b"\x1b[6;1H");
        show(&mut term, 2, 2, ",I=9,C=1");
        term
    };
    let shown = |term: &Terminal| {
        let Some(store) = &term.grid.graphics else {
            return Vec::new();
        };
        let mut ids: Vec<u32> =
            store.placements().iter().map(|p| p.image_id.min(3)).collect();
        ids.sort_unstable();
        ids
    };
    for (delete, left, images) in [
        ("a=d", vec![], 3),
        ("a=d,d=A", vec![], 0),
        ("a=d,d=i,i=1", vec![2, 3], 3),
        ("a=d,d=I,i=1", vec![2, 3], 2),
        ("a=d,d=I,i=1,p=7", vec![1, 2, 3], 3),
        ("a=d,d=i,i=1,p=1", vec![2, 3], 3),
        ("a=d,d=N,I=9", vec![1, 2], 2),
        ("a=d,d=c", vec![1, 2], 3),
        ("a=d,d=p,x=7,y=2", vec![1, 3], 3),
        ("a=d,d=p,x=8,y=2", vec![1, 2, 3], 3),
        ("a=d,d=q,x=6,y=1,z=3", vec![1, 3], 3),
        ("a=d,d=q,x=6,y=1,z=2", vec![1, 2, 3], 3),
        ("a=d,d=X,x=1", vec![2], 1),
        ("a=d,d=y,y=1", vec![3], 3),
        ("a=d,d=Z,z=3", vec![1, 3], 2),
        ("a=d,d=R,x=1,y=2", vec![3], 1),
        ("a=d,d=f", vec![1, 2, 3], 3),
        ("a=d,d=?", vec![1, 2, 3], 3),
    ] {
        let mut term = setup();
        term.outgoing.clear();
        term.feed(format!("\x1b_G{delete}\x1b\\").as_bytes());
        assert_eq!(shown(&term), left, "{delete}");
        assert_eq!(image_count(&term), images, "{delete}");
        assert!(term.outgoing.is_empty(), "{delete}");
    }
}

#[test]
fn replacing_an_image_or_placement_does_not_duplicate_it() {
    let mut term = terminal(20, 10);
    show(&mut term, 2, 2, ",i=1,p=1");
    show(&mut term, 2, 2, ",i=1,p=1");
    assert_eq!((screen_rows(&term).len(), image_count(&term)), (1, 1));
    term.feed(b"\x1b[5;1H\x1b_Ga=p,i=1,p=1\x1b\\");
    assert_eq!(screen_rows(&term), [4..6]);
    term.feed(b"\x1b_Ga=p,i=1,p=2\x1b\\");
    assert_eq!(screen_rows(&term).len(), 2);
}

// ── Resizing ────────────────────────────────────────────────────────────────

#[test]
fn image_keeps_its_place_between_lines_through_resizes() {
    let mut term = terminal(40, 24);
    term.feed(b"a line that is long enough to wrap\r\n");
    show(&mut term, 4, 6, "");
    term.feed(b"\r\nafter\r\n$ ");

    for (cols, rows) in [(20, 24), (11, 24), (60, 24), (15, 10), (40, 24), (40, 8), (33, 30)] {
        term.resize(cols, rows);
        let grid = &term.grid;
        let store = grid.graphics.as_ref().unwrap();
        assert_eq!(store.placements().len(), 1, "{cols}x{rows}");
        let image = store.rows(&store.placements()[0]);
        let total = grid.scrollback.len() + grid.height;
        let text_at = |row: usize| {
            grid.with_row_cells(row, |cells| {
                cells.iter().map(|c| c.character).collect::<String>().trim_end().to_string()
            })
            .unwrap_or_default()
        };
        let after = (0..total).find(|&r| text_at(r) == "after").unwrap();
        assert_eq!(image, after as i64 - 6..after as i64, "{cols}x{rows}");
        assert!(text_at(image.start as usize - 1).ends_with('p'), "{cols}x{rows}");
    }
}

// ── Rendering ───────────────────────────────────────────────────────────────

const VIEW: (u32, u32) = (420, 300);

struct Screen {
    renderer: CpuRenderer,
    theme: Theme,
    cell: (u32, u32),
    opacity: f32,
    focused: bool,
    smooth_px: i32,
}

impl Screen {
    fn new(opacity: f32) -> (Self, Terminal) {
        let theme = Theme::default();
        let renderer =
            CpuRenderer::new("monospace", 14.0, 1.0, &theme, VIEW.0, VIEW.1, true, opacity);
        let cell = (renderer.glyph_cache.cell_width, renderer.glyph_cache.cell_height);
        let mut term = Terminal::new((VIEW.0 / cell.0) as usize, (VIEW.1 / cell.1) as usize);
        term.set_cell_dimensions(cell.0, cell.1);
        let screen = Self { renderer, theme, cell, opacity, focused: true, smooth_px: 0 };
        (screen, term)
    }

    /// Draws into `renderer` and returns the resulting pixels.
    fn draw(&self, renderer: &mut CpuRenderer, term: &Terminal) -> Vec<u32> {
        let grid = term.active_grid();
        let (cw, ch) = (self.cell.0 as f32, self.cell.1 as f32);
        let pane = |id, x: f32, active| CpuPaneRenderData {
            pane_id: id,
            rect: PaneRect {
                pane_id: id,
                x,
                y: 0.0,
                width: grid.width as f32 * cw,
                height: grid.height as f32 * ch,
                padding_x: 0.0,
                padding_y: 0.0,
                cols: grid.width,
                rows: grid.height,
                cell_width: cw,
                cell_height: ch,
            },
            cells: &grid.cells,
            grid,
            font_size: 14.0,
            theme: &self.theme,
            bold_is_bright: true,
            cursor_visible: true,
            cursor_shape: CursorShape::Beam,
            display_cursor_x: grid.cursor.x.min(grid.width - 1),
            is_active: active,
        };
        if self.smooth_px != 0 {
            renderer.set_pane_smooth_scroll(1, grid.scroll_offset, self.smooth_px);
        }
        let panes = [pane(1, 0.0, true)];
        let dim = 0.3;
        renderer.render_splits(
            &panes, &[], self.opacity, dim, self.focused, None, None, None, None,
        );
        renderer.framebuffer.pixels.clone()
    }

    /// Renders incrementally and checks the result against a renderer starting from nothing.
    fn check(&mut self, term: &mut Terminal, step: &str) -> Vec<u32> {
        let mut renderer = std::mem::replace(
            &mut self.renderer,
            CpuRenderer::new(
                "monospace", 14.0, 1.0, &self.theme, VIEW.0, VIEW.1, true, self.opacity,
            ),
        );
        let incremental = self.draw(&mut renderer, term);
        let mut fresh = std::mem::replace(&mut self.renderer, renderer);
        let full = self.draw(&mut fresh, term);
        let wrong = incremental.iter().zip(&full).filter(|(a, b)| a != b).count();
        assert_eq!(wrong, 0, "{wrong} stale pixels after: {step}");
        term.active_grid_mut().clear_damage();
        incremental
    }
}

#[test]
fn incremental_frames_match_full_redraws() {
    for (opacity, focused) in [(1.0, true), (0.8, true), (1.0, false)] {
        let (mut screen, mut term) = Screen::new(opacity);
        screen.focused = focused;
        let image = |control: &str, alpha: u8| {
            let mut data = rgba(60, 70);
            data.iter_mut().skip(3).step_by(4).for_each(|a| *a = alpha);
            command(&format!("a=T,f=32,s=60,v=70,{control}"), &data)
        };
        let blank = screen.check(&mut term, "start");
        let steps: Vec<(&str, Vec<u8>)> = vec![
            ("text", b"hello\r\nworld \x1b[41mred\x1b[m\r\n".to_vec()),
            ("opaque image", image("i=1,C=1", 255)),
            ("text under image", b"under the image\r\nsecond".to_vec()),
            ("translucent image below text", image("i=2,z=-1,c=12,r=3,C=1", 100)),
            ("image below background", image("i=3,z=-2000000000,C=1", 255)),
            ("coloured text", b"\x1b[44mover\x1b[m".to_vec()),
            ("one line scroll", b"\x1b[999;1H\n".to_vec()),
            ("another", b"next\r\n".to_vec()),
            ("several lines", b"\r\n\r\n\r\n".to_vec()),
            ("image at bottom", image("i=4", 180)),
            ("scroll it", b"\r\nx\r\ny".to_vec()),
            ("cropped and offset", image("i=5,x=5,y=6,w=20,h=30,X=3,Y=4,C=1", 255)),
            ("region scroll", b"\x1b[2;8r\x1b[2S\x1b[r".to_vec()),
            ("reverse scroll", b"\x1b[H\x1bM\x1bM".to_vec()),
            ("delete one", b"\x1b_Ga=d,d=I,i=4\x1b\\".to_vec()),
            ("replace", image("i=5,c=5,r=2", 255)),
        ];
        for (name, bytes) in &steps {
            term.feed(bytes);
            screen.check(&mut term, name);
        }

        // Scroll back through history, whole lines and then partial ones.
        for offset in [1, 2, 5, 3, 0] {
            term.grid.scroll_offset = offset.min(term.grid.scrollback.len());
            screen.check(&mut term, "scrollback");
        }
        for (offset, px) in [(0, 3), (0, 9), (1, 2), (1, 12), (0, 5)] {
            term.grid.scroll_offset = offset;
            screen.smooth_px = px;
            screen.check(&mut term, "smooth scroll");
        }
        screen.smooth_px = 0;
        term.grid.scroll_offset = 0;
        screen.check(&mut term, "back to bottom");

        term.feed(b"\x1b[H\x1b[2J");
        let cleared = screen.check(&mut term, "clear");
        assert!(cleared == blank, "clearing must leave no trace of any image");
    }
}

#[test]
fn image_pixels_land_where_expected() {
    let (mut screen, mut term) = Screen::new(1.0);
    let (cw, ch) = screen.cell;
    let pixel = |frame: &[u32], x: u32, y: u32| frame[(y * VIEW.0 + x) as usize];
    term.feed(b"\x1b[2;3H");
    term.feed(&command("a=T,f=24,s=2,v=1,C=1", &[255, 0, 0, 0, 255, 0]));
    term.feed(b"\x1b[9;9H"); // keep the cursor off the image
    let frame = screen.check(&mut term, "native");
    let (x, y) = (2 * cw, ch);
    assert_eq!(pixel(&frame, x, y), 0xFFFF0000);
    assert_eq!(pixel(&frame, x + 1, y), 0xFF00FF00);
    let background = pixel(&frame, x + 2, y);
    assert_eq!(pixel(&frame, x, y + 1), background);

    // Scaled over exactly 2x3 cells.
    term.feed(b"\x1b[2;3H");
    term.feed(&command("a=T,f=24,s=1,v=1,c=2,r=3,C=1", &[0, 0, 255]));
    term.feed(b"\x1b[9;9H");
    let frame = screen.check(&mut term, "scaled");
    for (px, py) in [(x, y), (x + 2 * cw - 1, y + 3 * ch - 1)] {
        assert_eq!(pixel(&frame, px, py), 0xFF0000FF);
    }
    assert_eq!(pixel(&frame, x + 2 * cw, y), background);
    assert_eq!(pixel(&frame, x, y + 3 * ch), background);
}

#[test]
fn huge_scaled_images_draw_and_stay_clipped() {
    let (mut screen, mut term) = Screen::new(1.0);
    term.feed(&command("a=T,f=24,s=1,v=1,c=4096,r=4096,C=1", &[0, 0, 255]));
    let frame = screen.check(&mut term, "huge");
    assert_eq!(frame[50], 0xFF0000FF);
    term.feed(&command("a=T,f=24,s=1,v=1,c=4096,r=4096", &[9, 0, 255]));
    screen.check(&mut term, "huge with cursor movement");
}

// ── Robustness ──────────────────────────────────────────────────────────────

/// Small deterministic generator (xorshift), so failures reproduce.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[test]
fn random_commands_never_panic_or_leave_stale_pixels() {
    let keys = b"aftosvmiIpqdxywhXYcrzCUPQ";
    let values: [&str; 30] = [
        "0", "1", "1", "2", "2", "3", "4", "7", "20", "24", "32", "100", "4096", "99999",
        "4294967295", "-1", "-2147483648", "T", "T", "t", "p", "d", "q", "a", "A", "z", "c", "x",
        "", "?",
    ];
    let run = |seed: u64| {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let (mut screen, mut term) = Screen::new(1.0);
        for step in 0..250 {
            match rng.below(10) {
                0..=3 => {
                    let (w, h) = (1 + rng.below(90), 1 + rng.below(120));
                    let mut control = format!(
                        "a=T,f=32,s={w},v={h},i={},z={},C={}",
                        rng.below(5),
                        rng.below(3) as i64 - 1,
                        rng.below(2)
                    );
                    if rng.below(2) == 0 {
                        control += &format!(",c={},r={}", rng.below(12), rng.below(12));
                    }
                    term.feed(&command(&control, &rgba(w as u32, h as u32)));
                }
                4..=5 => {
                    let mut control = String::new();
                    for _ in 0..rng.below(8) {
                        let key = keys[rng.below(keys.len() as u64) as usize] as char;
                        let value = values[rng.below(values.len() as u64) as usize];
                        control += &format!("{key}={value},");
                    }
                    let junk: Vec<u8> = (0..rng.below(40)).map(|i| i as u8).collect();
                    let mut bytes = command(&control, &junk);
                    if rng.below(4) == 0 {
                        bytes.truncate(rng.below(bytes.len() as u64) as usize);
                    }
                    term.feed(&bytes);
                }
                6 => term.feed(b"\r\nsome text\r\n"),
                7 => {
                    let (a, b) = (1 + rng.below(9), 1 + rng.below(14));
                    let n = 1 + rng.below(6);
                    let op = b"STLMABJK"[rng.below(8) as usize] as char;
                    term.feed(format!("\x1b[{a};{b}r\x1b[{b};{a}H\x1b[{n}{op}").as_bytes());
                }
                8 => {
                    let name = ["\x1b[r", "\x1b[?1049h", "\x1b[?1049l", "\x1b[2J", "\x1bM"];
                    term.feed(name[rng.below(5) as usize].as_bytes());
                }
                _ => {
                    let (w, h) = (term.grid.width as u32, term.grid.height as u32);
                    term.resize(1 + rng.below(50) as u32, 1 + rng.below(20) as u32);
                    term.resize(w, h);
                }
            }
            screen.check(&mut term, &format!("seed {seed} step {step}"));
        }
    };
    // A few threads keep this quick without hogging the machine.
    std::thread::scope(|scope| {
        for first in 1..=4 {
            scope.spawn(move || (first..=12).step_by(4).for_each(run));
        }
    });
}
