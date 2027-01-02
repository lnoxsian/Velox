//! Shared helpers of the Kitty graphics tests.
#![allow(dead_code)]

use std::time::{Duration, Instant};
use velox::app::split::PaneRect;
use velox::clipboard::clipboard::base64_encode;
use velox::renderer::background::BackgroundSettings;
use velox::renderer::{CpuPaneRenderData, CpuRenderer};
use velox::screen::cursor::CursorShape;
use velox::terminal::terminal::Terminal;
use velox::theme::theme::Theme;

pub const CELL_W: u32 = 10;
pub const CELL_H: u32 = 20;

pub fn terminal(cols: usize, rows: usize) -> Terminal {
    let mut term = Terminal::new(cols, rows);
    term.set_cell_dimensions(CELL_W, CELL_H);
    term
}

pub fn command(control: &str, data: &[u8]) -> Vec<u8> {
    format!("\x1b_G{control};{}\x1b\\", base64_encode(data)).into_bytes()
}

pub fn rgba(w: u32, h: u32) -> Vec<u8> {
    (0..w * h).flat_map(|i| [(i * 7) as u8, (i / w * 5) as u8, 200, 255]).collect()
}

/// Transmits and displays an image covering `cols` x `rows` cells.
pub fn show(term: &mut Terminal, cols: u32, rows: u32, extra: &str) {
    let (w, h) = (cols * CELL_W, rows * CELL_H);
    term.feed(&command(&format!("a=T,f=32,s={w},v={h}{extra}"), &rgba(w, h)));
}

pub fn take_reply(term: &mut Terminal) -> String {
    String::from_utf8(std::mem::take(&mut term.outgoing)).unwrap()
}

/// Pixels of the frame displayed for the image with the given id.
pub fn shown_pixels(term: &Terminal, id: u32) -> Vec<u32> {
    let store = term.active_grid().graphics.as_ref().unwrap();
    let key = store.image_by_id(id).unwrap().key;
    store.displayed_frame(key).unwrap().0.pixels.to_vec()
}

pub fn flate_zeros(len: usize) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(&vec![0; len]).unwrap();
    e.finish().unwrap()
}

pub const VIEW: (u32, u32) = (420, 300);

pub struct Screen {
    pub renderer: CpuRenderer,
    pub theme: Theme,
    pub cell: (u32, u32),
    pub opacity: f32,
    pub focused: bool,
    pub smooth_px: i32,
    pub background: Option<BackgroundSettings>,
    /// Shows the terminal again in an inactive pane at this position.
    pub second_pane: Option<f32>,
}

impl Screen {
    pub fn new(opacity: f32) -> (Self, Terminal) {
        // The theme of `Terminal::new`, or every cell would have a background of its own.
        let theme = Theme::from_config(&velox::config::defaults::default_config());
        let renderer =
            CpuRenderer::new("monospace", 14.0, 1.0, &theme, VIEW.0, VIEW.1, true, opacity);
        let cell = (renderer.glyph_cache.cell_width, renderer.glyph_cache.cell_height);
        let mut term = Terminal::new((VIEW.0 / cell.0) as usize, (VIEW.1 / cell.1) as usize);
        term.set_cell_dimensions(cell.0, cell.1);
        let screen = Self {
            renderer,
            theme,
            cell,
            opacity,
            focused: true,
            smooth_px: 0,
            background: None,
            second_pane: None,
        };
        (screen, term)
    }

    /// Draws into `renderer` and returns the resulting pixels.
    pub fn draw(&self, renderer: &mut CpuRenderer, term: &Terminal) -> Vec<u32> {
        renderer.set_background(self.background.clone());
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
        let mut panes = vec![pane(1, 0.0, true)];
        panes.extend(self.second_pane.map(|x| pane(2, x, false)));
        let dim = 0.3;
        renderer.render_splits(
            &panes, &[], self.opacity, dim, self.focused, None, None, None, None,
        );
        renderer.framebuffer.pixels.clone()
    }

    /// As `draw`, repeated until nothing is being scaled in the background.
    pub fn draw_settled(&self, renderer: &mut CpuRenderer, term: &Terminal) -> Vec<u32> {
        let mut frame = self.draw(renderer, term);
        while renderer.is_scaling_images() {
            std::thread::sleep(std::time::Duration::from_micros(200));
            if renderer.poll_scaled_images() {
                frame = self.draw(renderer, term);
            }
        }
        frame
    }

    /// Renders incrementally and checks the result against a renderer starting from nothing.
    pub fn check(&mut self, term: &mut Terminal, step: &str) -> Vec<u32> {
        let mut renderer = std::mem::replace(
            &mut self.renderer,
            CpuRenderer::new(
                "monospace", 14.0, 1.0, &self.theme, VIEW.0, VIEW.1, true, self.opacity,
            ),
        );
        let incremental = self.draw_settled(&mut renderer, term);
        let mut fresh = std::mem::replace(&mut self.renderer, renderer);
        let full = self.draw_settled(&mut fresh, term);
        let wrong = incremental.iter().zip(&full).filter(|(a, b)| a != b).count();
        assert_eq!(wrong, 0, "{wrong} stale pixels after: {step}");
        term.active_grid_mut().clear_damage();
        incremental
    }
}

/// Small deterministic generator (xorshift), so failures reproduce.
pub struct Rng(pub u64);

impl Rng {
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Feeds random commands, text, scrolling, resizes and time to terminals, checking every frame.
pub fn random_commands(steps: u32) {
    let keys = b"aftosvmiIpqdxywhXYcrzCUPQe";
    let values: [&str; 30] = [
        "0", "1", "1", "2", "2", "3", "4", "7", "20", "24", "32", "100", "4096", "99999",
        "4294967295", "-1", "-2147483648", "T", "T", "t", "p", "d", "q", "a", "A", "z", "c", "x",
        "", "?",
    ];
    let run = |seed: u64| {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let (mut screen, mut term) = Screen::new(1.0);
        let mut clock = Instant::now();
        for step in 0..steps {
            match rng.below(14) {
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
                9..=10 => {
                    // A frame for an image that may not exist, with any base, target and offset.
                    let (w, h) = (1 + rng.below(90), 1 + rng.below(120));
                    let control = format!(
                        "a=f,f=32,s={w},v={h},i={},x={},y={},r={},c={},X={},Y={},z={}",
                        1 + rng.below(4),
                        rng.below(40),
                        rng.below(40),
                        rng.below(4),
                        rng.below(4),
                        rng.below(2),
                        rng.below(2) * 0x80FF_4080,
                        rng.below(60) as i64 - 10,
                    );
                    term.feed(&command(&control, &rgba(w as u32, h as u32)));
                }
                11 => {
                    let id = 1 + rng.below(4);
                    let (a, b, c) = (rng.below(4), rng.below(4), rng.below(50));
                    let control = match rng.below(4) {
                        0 => format!("a=c,i={id},r={a},c={b},w={},h={c},x={c},X={a}", c + 1),
                        1 => format!("a=d,d=f,i={id},r={a}"),
                        2 => format!("a=d,d=F,i={id},r={a}"),
                        _ => format!("a=a,i={id},s=3,v={a},c={b},r={a},z={c}"),
                    };
                    term.feed(&command(&control, &[]));
                }
                12 => {
                    clock = clock.max(Instant::now()) + Duration::from_millis(rng.below(200));
                    for id in 1..=4 {
                        term.feed(&command(&format!("a=a,i={id},s=3,v=1,q=2"), &[]));
                    }
                    term.active_grid_mut().tick_animations(clock);
                    term.poll_graphics();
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
