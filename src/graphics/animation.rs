//! The frames of one image and their playback. A still image has a single frame.

use super::command::GraphicsCommand;
use super::decode::premultiply;
use super::{GraphicsError, ImageData, source_over};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NO_FRAME: GraphicsError = GraphicsError::new("ENOENT", "frame not found");
const DEFAULT_GAP_MS: u32 = 40;
/// An animation further behind than this continues from where it stopped instead of catching up.
const MAX_LAG: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct Frame {
    data: Arc<ImageData>,
    /// Time until the next frame; 0 for frames that are skipped during playback.
    gap_ms: u32,
}

impl Frame {
    /// Leaves an empty image behind, which the caller has to replace.
    fn take_data(&mut self) -> Arc<ImageData> {
        std::mem::replace(&mut self.data, Arc::new(ImageData::new(0, 0, Vec::new())))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Playback {
    #[default]
    Stopped,
    /// Plays once, then waits for more frames.
    Loading,
    Looping,
}

#[derive(Debug)]
pub(super) struct Animation {
    pub(super) width: u32,
    pub(super) height: u32,
    /// Empty until the image has been decoded.
    frames: Vec<Frame>,
    current: usize,
    playback: Playback,
    /// When the current frame was due.
    shown_at: Option<Instant>,
    /// Times to play; 0 is forever.
    max_loops: u32,
    loops_done: u32,
}

impl Animation {
    pub(super) fn new(width: u32, height: u32, data: Option<Arc<ImageData>>) -> Self {
        Self {
            width,
            height,
            frames: data.map(|data| Frame { data, gap_ms: 0 }).into_iter().collect(),
            current: 0,
            playback: Playback::default(),
            shown_at: None,
            max_loops: 0,
            loops_done: 0,
        }
    }

    /// Supplies the first frame of an image that was still being decoded.
    pub(super) fn set_root(&mut self, data: Arc<ImageData>) {
        if self.frames.is_empty() {
            self.frames.push(Frame { data, gap_ms: 0 });
        }
    }

    pub(super) fn frame_count(&self) -> usize {
        self.frames.len()
    }

    pub(super) fn current_frame(&self) -> Option<&Arc<ImageData>> {
        self.frames.get(self.current).map(|f| &f.data)
    }

    fn index(&self, number: u32) -> Result<usize, GraphicsError> {
        let index = (number as usize).checked_sub(1).ok_or(NO_FRAME)?;
        if index < self.frames.len() { Ok(index) } else { Err(NO_FRAME) }
    }

    /// True if loading `cmd` adds a frame rather than editing one.
    pub(super) fn adds_frame(&self, cmd: &GraphicsCommand) -> bool {
        self.index(cmd.rows).is_err()
    }

    /// Handles `a=f`. Returns whether the displayed frame changed.
    pub(super) fn load_frame(
        &mut self,
        cmd: &GraphicsCommand,
        data: ImageData,
    ) -> Result<bool, GraphicsError> {
        let overwrite = cmd.cell_x_offset == 1;
        let edited = self.index(cmd.rows).ok();
        let base = match (edited, cmd.columns) {
            (Some(index), _) => Some(index),
            (None, 0) => None,
            (None, number) => Some(self.index(number)?),
        };
        let size = (self.width, self.height);
        let covers_all = (cmd.src_x, cmd.src_y) == (0, 0) && (data.width, data.height) == size;
        let blank = base.is_none() && cmd.cell_y_offset == 0;
        let canvas = if covers_all && (overwrite || data.opaque || blank) {
            Arc::new(data)
        } else {
            let mut canvas = match (edited, base) {
                // Taken out while it is edited, so that it need not be copied.
                (Some(index), _) => self.frames[index].take_data(),
                (None, Some(index)) => Arc::clone(&self.frames[index].data),
                (None, None) => {
                    let [r, g, b, a] = cmd.cell_y_offset.to_be_bytes();
                    let size = self.width as usize * self.height as usize;
                    let pixels = vec![premultiply(r, g, b, a); size];
                    Arc::new(ImageData::new(self.width, self.height, pixels))
                }
            };
            // Data reaching outside the image is cut off.
            let rect = Rect {
                from: (0, 0),
                to: (cmd.src_x, cmd.src_y),
                width: data.width.min(self.width.saturating_sub(cmd.src_x)),
                height: data.height.min(self.height.saturating_sub(cmd.src_y)),
            };
            compose(&mut canvas, &data, rect, overwrite);
            canvas
        };
        let gap = gap_from(cmd.z_index);
        Ok(match edited {
            Some(index) => {
                let frame = &mut self.frames[index];
                frame.data = canvas;
                frame.gap_ms = gap.unwrap_or(frame.gap_ms);
                index == self.current
            }
            None => {
                let gap_ms = gap.unwrap_or(DEFAULT_GAP_MS);
                self.frames.push(Frame { data: canvas, gap_ms });
                false
            }
        })
    }

    /// Handles `a=c`. Returns whether the displayed frame changed.
    pub(super) fn compose_frames(&mut self, cmd: &GraphicsCommand) -> Result<bool, GraphicsError> {
        let source = self.index(cmd.rows)?;
        let target = self.index(cmd.columns)?;
        let or_full = |value: u32, full: u32| if value == 0 { full } else { value };
        let rect = Rect {
            from: (cmd.cell_x_offset, cmd.cell_y_offset),
            to: (cmd.src_x, cmd.src_y),
            width: or_full(cmd.src_w, self.width),
            height: or_full(cmd.src_h, self.height),
        };
        let inside = |(x, y): (u32, u32)| {
            u64::from(x) + u64::from(rect.width) <= u64::from(self.width)
                && u64::from(y) + u64::from(rect.height) <= u64::from(self.height)
        };
        if !inside(rect.from) || !inside(rect.to) {
            return Err(GraphicsError::invalid("rectangle outside image"));
        }
        if source == target
            && rect.from.0.abs_diff(rect.to.0) < rect.width
            && rect.from.1.abs_diff(rect.to.1) < rect.height
        {
            return Err(GraphicsError::invalid("source and destination overlap"));
        }
        let (source, rect) = if source == target {
            // Only the rectangle is copied; the frame itself has to be free to be edited.
            (Arc::new(crop(&self.frames[source].data, rect)), Rect { from: (0, 0), ..rect })
        } else {
            (Arc::clone(&self.frames[source].data), rect)
        };
        compose(&mut self.frames[target].data, &source, rect, cmd.keep_cursor);
        Ok(target == self.current)
    }

    /// Handles `a=a`. Returns whether another frame is displayed now.
    pub(super) fn control(
        &mut self,
        cmd: &GraphicsCommand,
        now: Instant,
    ) -> Result<bool, GraphicsError> {
        // Validate everything first, so a rejected command has no effect.
        let edited = (cmd.rows != 0).then(|| self.index(cmd.rows)).transpose()?;
        let shown = (cmd.columns != 0).then(|| self.index(cmd.columns)).transpose()?;
        let playback = match cmd.data_width {
            0 => self.playback,
            1 => Playback::Stopped,
            2 => Playback::Loading,
            3 => Playback::Looping,
            _ => return Err(GraphicsError::invalid("unknown animation state")),
        };
        if let (Some(index), Some(gap)) = (edited, gap_from(cmd.z_index)) {
            self.frames[index].gap_ms = gap;
        }
        let before = self.current;
        if let Some(index) = shown {
            self.current = index;
            self.shown_at = Some(now);
        }
        if playback == Playback::Stopped {
            self.loops_done = 0;
        } else if self.playback == Playback::Stopped {
            self.shown_at = Some(now);
        }
        self.playback = playback;
        if cmd.data_height != 0 {
            self.max_loops = cmd.data_height - 1;
        }
        Ok(self.current != before)
    }

    /// Removes frame `number`, the first one if unspecified. The last remaining frame stays.
    /// Returns whether the displayed frame changed.
    pub(super) fn delete_frame(&mut self, number: u32) -> bool {
        if self.frames.len() < 2 {
            return false;
        }
        let index = (number.max(1) as usize).min(self.frames.len()) - 1;
        self.frames.remove(index);
        let changed = index == self.current;
        if index < self.current {
            self.current -= 1;
        }
        self.current = self.current.min(self.frames.len() - 1);
        changed
    }

    /// Whether playback has another frame to move on to.
    pub(super) fn is_playing(&self) -> bool {
        let visible = |frames: &[Frame]| frames.iter().any(|f| f.gap_ms > 0);
        match self.playback {
            Playback::Stopped => false,
            Playback::Loading => visible(self.frames.get(self.current + 1..).unwrap_or(&[])),
            Playback::Looping => {
                visible(self.frames.get(self.current + 1..).unwrap_or(&[]))
                    || (self.max_loops == 0 || self.loops_done + 1 < self.max_loops)
                        && visible(&self.frames[..self.current])
            }
        }
    }

    fn gap(&self) -> Duration {
        Duration::from_millis(self.frames.get(self.current).map_or(0, |f| f.gap_ms.into()))
    }

    /// Moves on to the frame that should be displayed at `now`, skipping any that were missed.
    /// Returns whether the displayed frame changed.
    pub(super) fn advance(&mut self, now: Instant) -> bool {
        let before = self.current;
        let mut shown_at = self.shown_at.unwrap_or(now);
        if now.saturating_duration_since(shown_at) > self.gap() + MAX_LAG {
            shown_at = now.checked_sub(self.gap()).unwrap_or(now);
        }
        while self.is_playing() && shown_at + self.gap() <= now {
            shown_at += self.gap();
            self.step();
        }
        self.shown_at = Some(shown_at);
        self.current != before
    }

    /// Goes to the next frame with a gap. Only valid while `is_playing`.
    fn step(&mut self) {
        loop {
            self.current += 1;
            if self.current >= self.frames.len() {
                self.current = 0;
                self.loops_done = self.loops_done.saturating_add(1);
            }
            if self.frames[self.current].gap_ms > 0 {
                return;
            }
        }
    }

    /// When the next frame is due, if playing.
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.is_playing().then(|| self.shown_at.map(|at| at + self.gap()))?
    }
}

/// Gap given by a `z` value; `None` if unspecified.
fn gap_from(z: i32) -> Option<u32> {
    (z != 0).then(|| z.max(0) as u32)
}

#[derive(Clone, Copy)]
struct Rect {
    from: (u32, u32),
    to: (u32, u32),
    width: u32,
    height: u32,
}

/// Draws part of `src` onto `canvas`. `rect` lies inside both.
fn compose(canvas: &mut Arc<ImageData>, src: &ImageData, rect: Rect, overwrite: bool) {
    let width = rect.width as usize;
    if width == 0 || rect.height == 0 {
        return;
    }
    let stride = canvas.width;
    ImageData::edit(canvas, !overwrite || src.opaque, |canvas| {
        for row in 0..rect.height as usize {
            let to = offset(rect.to, row, stride);
            let from = offset(rect.from, row, src.width);
            let target = &mut canvas[to..to + width];
            let source = &src.pixels[from..from + width];
            if overwrite || src.opaque {
                target.copy_from_slice(source);
            } else {
                for (dst, &src) in target.iter_mut().zip(source) {
                    *dst = source_over(*dst, src);
                }
            }
        }
    });
}

/// The source part of `rect` as an image of its own.
fn crop(src: &ImageData, rect: Rect) -> ImageData {
    let mut pixels = Vec::with_capacity(rect.width as usize * rect.height as usize);
    for row in 0..rect.height as usize {
        let from = offset(rect.from, row, src.width);
        pixels.extend_from_slice(&src.pixels[from..from + rect.width as usize]);
    }
    ImageData::new(rect.width, rect.height, pixels)
}

/// Index of the pixel `row` rows below `(x, y)`.
fn offset((x, y): (u32, u32), row: usize, stride: u32) -> usize {
    (y as usize + row) * stride as usize + x as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: u32 = 0xFFFF0000;
    const GREEN: u32 = 0xFF00FF00;
    const HALF_BLUE: u32 = 0x80000080;

    fn filled(w: u32, h: u32, pixel: u32) -> ImageData {
        ImageData::new(w, h, vec![pixel; (w * h) as usize])
    }

    /// A red 2x2 image with a 0 ms root followed by one frame per gap.
    fn animation(gaps: &[i32]) -> Animation {
        let mut a = Animation::new(2, 2, Some(Arc::new(filled(2, 2, RED))));
        for &z_index in gaps {
            let cmd = GraphicsCommand { z_index, ..Default::default() };
            a.load_frame(&cmd, filled(2, 2, GREEN)).unwrap();
        }
        a
    }

    fn run(a: &mut Animation, state: u32, loops: u32, now: Instant) {
        let cmd = GraphicsCommand { data_width: state, data_height: loops, ..Default::default() };
        a.control(&cmd, now).unwrap();
    }

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    fn pixels(a: &Animation, index: usize) -> &[u32] {
        &a.frames[index].data.pixels
    }

    #[test]
    fn frames_are_composed_onto_background_base_or_themselves() {
        let base = GraphicsCommand { src_x: 1, ..Default::default() };
        let mut a = animation(&[]);
        // Transparent, coloured and copied canvas.
        a.load_frame(&base, filled(1, 2, GREEN)).unwrap();
        assert_eq!(pixels(&a, 1), [0, GREEN, 0, GREEN]);
        a.load_frame(&GraphicsCommand { cell_y_offset: 0x0000FFFF, ..base }, filled(1, 1, GREEN)).unwrap();
        assert_eq!(pixels(&a, 2), [0xFF0000FF, GREEN, 0xFF0000FF, 0xFF0000FF]);
        a.load_frame(&GraphicsCommand { columns: 1, ..base }, filled(1, 1, HALF_BLUE)).unwrap();
        assert_eq!(pixels(&a, 3), [RED, 0xFF7F0080, RED, RED]);
        // Overwriting keeps the transparency of the data.
        let cmd = GraphicsCommand { columns: 1, cell_x_offset: 1, ..base };
        a.load_frame(&cmd, filled(1, 1, HALF_BLUE)).unwrap();
        assert_eq!(pixels(&a, 4), [RED, HALF_BLUE, RED, RED]);
        // Edits apply to the existing frame, and oversized data is cut off.
        let edit = GraphicsCommand { rows: 1, src_y: 1, ..base };
        assert_eq!(a.load_frame(&edit, filled(5, 5, GREEN)), Ok(true));
        assert_eq!(pixels(&a, 0), [RED, RED, RED, GREEN]);
        let outside = GraphicsCommand { rows: 1, src_x: 9, src_y: 9, ..Default::default() };
        a.load_frame(&outside, filled(1, 1, GREEN)).unwrap();
        assert_eq!(pixels(&a, 0), [RED, RED, RED, GREEN]);
        let missing = GraphicsCommand { columns: 99, ..Default::default() };
        assert_eq!(a.load_frame(&missing, filled(2, 2, GREEN)), Err(NO_FRAME));
        assert_eq!(a.frame_count(), 5);
    }

    #[test]
    fn composing_frames_checks_bounds_and_overlap() {
        let mut a = animation(&[40]);
        let cmd = GraphicsCommand { rows: 2, columns: 1, src_w: 1, src_h: 1, src_x: 1, ..Default::default() };
        assert_eq!(a.compose_frames(&cmd), Ok(true));
        assert_eq!(pixels(&a, 0), [RED, GREEN, RED, RED]);
        let code = |a: &mut Animation, cmd| a.compose_frames(&cmd).unwrap_err().code;
        assert_eq!(code(&mut a, GraphicsCommand { rows: 3, ..cmd }), "ENOENT");
        assert_eq!(code(&mut a, GraphicsCommand { rows: 0, ..cmd }), "ENOENT");
        assert_eq!(code(&mut a, GraphicsCommand { src_x: 2, ..cmd }), "EINVAL");
        assert_eq!(code(&mut a, GraphicsCommand { cell_x_offset: u32::MAX, ..cmd }), "EINVAL");
        let same = GraphicsCommand { rows: 1, ..cmd };
        assert_eq!(a.compose_frames(&same), Ok(true), "touching rectangles do not overlap");
        assert_eq!(code(&mut a, GraphicsCommand { src_x: 0, ..same }), "EINVAL");
    }

    #[test]
    fn edits_happen_in_place_unless_the_frame_is_in_use() {
        let mut a = animation(&[40]);
        let edit = GraphicsCommand { rows: 1, ..Default::default() };
        let compose_self =
            GraphicsCommand { rows: 1, columns: 1, src_w: 1, src_h: 1, src_x: 1, ..edit };
        let (address, uid) = (a.frames[0].data.pixels.as_ptr(), a.frames[0].data.uid);
        a.load_frame(&edit, filled(1, 1, HALF_BLUE)).unwrap();
        a.compose_frames(&compose_self).unwrap();
        assert_eq!(a.frames[0].data.pixels.as_ptr(), address);
        assert_ne!(a.frames[0].data.uid, uid, "cached copies must not be reused");
        assert!(a.frames[0].data.opaque);

        let held = Arc::clone(&a.frames[0].data);
        let before = held.pixels.to_vec();
        a.load_frame(&GraphicsCommand { cell_x_offset: 1, ..edit }, filled(1, 1, 0)).unwrap();
        assert_eq!((&held.pixels[..], pixels(&a, 0)[0]), (&before[..], 0));
        assert!(!a.frames[0].data.opaque);
    }

    #[test]
    fn plays_skips_gapless_frames_and_loops() {
        let start = Instant::now();
        let mut a = animation(&[100, -1, 50]);
        assert!(!a.advance(at(start, 1000)), "stopped until told to run");
        run(&mut a, 3, 0, start);
        assert!(a.advance(start), "the root frame has no gap");
        assert_eq!((a.current, a.next_due()), (1, Some(at(start, 100))));
        assert!(!a.advance(at(start, 99)));
        assert!(a.advance(at(start, 100)));
        assert_eq!((a.current, a.next_due()), (3, Some(at(start, 150))));
        a.advance(at(start, 150));
        assert_eq!(a.current, 1);
        // 150 ms per round: late frames are dropped while the timing is kept.
        a.advance(at(start, 410));
        assert_eq!((a.current, a.next_due()), (3, Some(at(start, 450))));
        // Much later it simply carries on.
        a.advance(at(start, 1_000_000));
        assert_eq!((a.current, a.next_due()), (1, Some(at(start, 1_000_100))));
    }

    #[test]
    fn loop_count_loading_and_stop() {
        let start = Instant::now();
        let mut a = animation(&[10, 10]);
        let root_gap = GraphicsCommand { rows: 1, z_index: 10, ..Default::default() };
        a.control(&root_gap, start).unwrap();
        run(&mut a, 3, 3, start); // two rounds
        let shown: Vec<_> = (0..8)
            .map(|i| {
                a.advance(at(start, i * 10));
                a.current
            })
            .collect();
        assert_eq!(shown, [0, 1, 2, 0, 1, 2, 2, 2]);
        assert_eq!(a.next_due(), None);
        // Stopping resets the count.
        run(&mut a, 1, 0, at(start, 100));
        run(&mut a, 3, 0, at(start, 100));
        assert!(a.is_playing());

        let mut a = animation(&[10]);
        run(&mut a, 2, 0, start);
        a.advance(start);
        assert_eq!((a.current, a.next_due()), (1, None), "waits for more frames");
        a.load_frame(&GraphicsCommand::default(), filled(2, 2, RED)).unwrap();
        assert!(a.advance(at(start, 10)));
        assert_eq!(a.current, 2);
    }

    #[test]
    fn nothing_plays_without_two_distinct_visible_frames() {
        let start = Instant::now();
        let mut a = animation(&[-1, -1]);
        run(&mut a, 3, 0, start);
        assert!(!a.advance(at(start, 100)) && a.next_due().is_none());
        let mut a = animation(&[1]);
        run(&mut a, 3, 0, start);
        assert!(a.advance(start));
        assert!(!a.advance(at(start, 100)) && a.next_due().is_none());
    }

    #[test]
    fn control_is_all_or_nothing() {
        let mut a = animation(&[10]);
        let now = Instant::now();
        let cmd = GraphicsCommand { columns: 2, rows: 9, ..Default::default() };
        assert_eq!(a.control(&cmd, now), Err(NO_FRAME));
        assert_eq!(a.current, 0);
        assert_eq!(a.control(&GraphicsCommand { rows: 0, ..cmd }, now), Ok(true));
        assert_eq!(a.current, 1);
    }

    #[test]
    fn deleting_frames_keeps_the_current_one_valid() {
        let mut a = animation(&[10, 20, 30]);
        a.current = 2;
        assert!(!a.delete_frame(0), "first frame by default");
        assert_eq!((a.current, a.frames[1].gap_ms), (1, 20));
        assert!(a.delete_frame(2));
        assert_eq!((a.current, a.frames[1].gap_ms), (1, 30));
        assert!(a.delete_frame(99), "clamped to the last frame");
        assert_eq!((a.current, a.frame_count()), (0, 1));
        assert!(!a.delete_frame(1));
        assert_eq!(a.frame_count(), 1);
    }
}
