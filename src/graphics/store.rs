//! Per-screen image storage and placements.

use super::animation::Animation;
use super::command::GraphicsCommand;
use super::{
    GraphicsError, ImageData, MAX_FRAMES, MAX_IMAGES, MAX_PLACEMENT_CELLS, MAX_PLACEMENTS,
};
use smallvec::SmallVec;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const NO_SPACE: GraphicsError = GraphicsError::new("ENOSPC", "image memory limit reached");
/// Each frame counts as at least this much, which bounds the bookkeeping for tiny ones.
const MIN_FRAME_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// A stored image: its identity, which is never reused, and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRef {
    pub key: u64,
    pub width: u32,
    pub height: u32,
}

/// Where and how large a placement is, resolved against the cell size when it was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacementGeometry {
    pub src: SourceRect,
    /// Footprint in cells.
    pub cols: u32,
    pub rows: u32,
    /// Pixel offset inside the first cell, and drawn size, both at `cell_w` x `cell_h`.
    pub x_offset: u32,
    pub y_offset: u32,
    pub width: u32,
    pub height: u32,
    pub cell_w: u32,
    pub cell_h: u32,
}

impl PlacementGeometry {
    pub fn resolve(
        cmd: &GraphicsCommand,
        image: ImageRef,
        cell_w: u32,
        cell_h: u32,
    ) -> Result<Self, GraphicsError> {
        let (cell_w, cell_h) = (cell_w.max(1), cell_h.max(1));
        if cmd.src_x >= image.width || cmd.src_y >= image.height {
            return Err(GraphicsError::invalid("source rectangle outside image"));
        }
        if cmd.columns > MAX_PLACEMENT_CELLS || cmd.rows > MAX_PLACEMENT_CELLS {
            return Err(GraphicsError::invalid("placement too large"));
        }
        let extent = |requested: u32, available: u32| match requested {
            0 => available,
            n => n.min(available),
        };
        let src = SourceRect {
            x: cmd.src_x,
            y: cmd.src_y,
            w: extent(cmd.src_w, image.width - cmd.src_x),
            h: extent(cmd.src_h, image.height - cmd.src_y),
        };
        let x_offset = cmd.cell_x_offset.min(cell_w - 1);
        let y_offset = cmd.cell_y_offset.min(cell_h - 1);

        let fixed_w = (cmd.columns > 0).then(|| (cmd.columns * cell_w).saturating_sub(x_offset));
        let fixed_h = (cmd.rows > 0).then(|| (cmd.rows * cell_h).saturating_sub(y_offset));
        // With only one of `c`/`r` given, the other dimension follows the aspect ratio.
        let scaled = |fixed: u32, numerator: u32, denominator: u32| {
            let value = u64::from(fixed) * u64::from(numerator) + u64::from(denominator) / 2;
            (value / u64::from(denominator)).clamp(1, u64::from(u32::MAX)) as u32
        };
        let (width, height) = match (fixed_w, fixed_h) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, scaled(w, src.h, src.w)),
            (None, Some(h)) => (scaled(h, src.w, src.h), h),
            (None, None) => (src.w, src.h),
        };
        let cells = |offset: u32, size: u32, cell: u32| {
            (u64::from(offset) + u64::from(size)).div_ceil(u64::from(cell))
        };
        let cols = cells(x_offset, width, cell_w);
        let rows = cells(y_offset, height, cell_h);
        // An unscaled image may exceed the cell limit at tiny font sizes, so only bound it loosely.
        let max = u64::from(MAX_PLACEMENT_CELLS.max(super::MAX_IMAGE_DIMENSION + 1));
        if cols > max || rows > max {
            return Err(GraphicsError::invalid("placement too large"));
        }
        Ok(Self {
            src,
            cols: cols as u32,
            rows: rows as u32,
            x_offset,
            y_offset,
            width,
            height,
            cell_w,
            cell_h,
        })
    }
}

/// One displayed instance of an image.
#[derive(Debug, Clone)]
pub struct Placement {
    /// `ImageRef::key` of the image shown.
    pub image_key: u64,
    pub image_id: u32,
    /// Client-chosen placement id, 0 when unspecified.
    pub placement_id: u32,
    pub z_index: i32,
    pub col: usize,
    pub geometry: PlacementGeometry,
    /// Top row in store coordinates (absolute row + `GraphicsStore::base`).
    top: i64,
    /// Rows still visible, relative to `top`; narrowed when a scroll region cuts the image.
    visible: Range<i64>,
}

impl Placement {
    fn covers_col(&self, col: usize) -> bool {
        col >= self.col && col - self.col < self.geometry.cols as usize
    }
}

#[derive(Debug)]
struct StoredImage {
    /// Increases with every image stored in any grid, so the smallest is the oldest.
    key: u64,
    /// Client id, 0 for anonymous images that live only as long as their placements.
    id: u32,
    number: u32,
    animation: Animation,
}

impl StoredImage {
    fn frame_bytes(&self) -> usize {
        frame_bytes(self.animation.width, self.animation.height)
    }

    /// Memory charged for the image. One still being decoded counts in full.
    fn byte_len(&self) -> usize {
        self.frame_bytes() * self.animation.frame_count().max(1)
    }
}

fn frame_bytes(width: u32, height: u32) -> usize {
    (width as usize * height as usize * size_of::<u32>()).max(MIN_FRAME_BYTES)
}

/// Result of advancing the animations of a screen.
#[derive(Debug, Default)]
pub struct AnimationTick {
    /// Absolute rows showing a new frame.
    pub damage: SmallVec<[Range<i64>; 2]>,
    /// When the next frame is due.
    pub next: Option<Instant>,
}

/// Images and placements belonging to one screen grid.
///
/// Rows are absolute (scrollback included). `base` is added to stored rows so that evicting
/// scrollback lines shifts every placement in O(1).
#[derive(Debug, Default)]
pub struct GraphicsStore {
    /// Oldest first, which is also the order of their keys.
    images: Vec<StoredImage>,
    /// Sorted by drawing order.
    placements: Vec<Placement>,
    base: i64,
    /// Smallest exclusive end row of any placement, in store coordinates.
    min_end: i64,
    total_bytes: usize,
}

impl GraphicsStore {
    pub fn is_empty(&self) -> bool {
        self.images.is_empty() && self.placements.is_empty()
    }

    pub fn has_placements(&self) -> bool {
        !self.placements.is_empty()
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Placements in drawing order.
    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// Absolute row of the placement's top edge; negative once partly evicted from scrollback.
    pub fn top_row(&self, placement: &Placement) -> i64 {
        placement.top - self.base
    }

    /// Absolute rows on which the placement is drawn.
    pub fn rows(&self, placement: &Placement) -> Range<i64> {
        let top = self.top_row(placement);
        top + placement.visible.start..top + placement.visible.end
    }

    pub fn image_by_id(&self, id: u32) -> Option<ImageRef> {
        self.images.iter().find(|i| id != 0 && i.id == id).map(|i| ImageRef {
            key: i.key,
            width: i.animation.width,
            height: i.animation.height,
        })
    }

    fn image(&self, key: u64) -> Option<&StoredImage> {
        let index = self.images.binary_search_by_key(&key, |i| i.key).ok()?;
        Some(&self.images[index])
    }

    fn image_mut(&mut self, key: u64) -> Option<&mut StoredImage> {
        let index = self.images.binary_search_by_key(&key, |i| i.key).ok()?;
        Some(&mut self.images[index])
    }

    pub fn contains(&self, key: u64) -> bool {
        self.image(key).is_some()
    }

    /// The frame currently displayed for an image, and whether the image has others. `None` while
    /// it is still being decoded.
    pub fn displayed_frame(&self, key: u64) -> Option<(&Arc<ImageData>, bool)> {
        let animation = &self.image(key)?.animation;
        Some((animation.current_frame()?, animation.frame_count() > 1))
    }

    pub fn frame_count(&self, key: u64) -> usize {
        self.image(key).map_or(0, |i| i.animation.frame_count())
    }

    /// Newest image transmitted with the given `I` number.
    pub fn id_for_number(&self, number: u32) -> Option<u32> {
        self.images.iter().rev().find(|i| number != 0 && i.number == number).map(|i| i.id)
    }

    /// Picks an unused id for an image transmitted with a number instead of an id.
    pub fn allocate_id(&self) -> u32 {
        let mut id = 1 << 31;
        while self.images.iter().any(|i| i.id == id) {
            id += 1;
        }
        id
    }

    /// Stores an image, replacing any image with the same id and evicting old ones over `limit`
    /// bytes. Without `data` the image is being decoded and [`Self::set_image_data`] follows.
    /// Returns its key and the absolute rows that lost a placement.
    pub fn insert_image(
        &mut self,
        id: u32,
        number: u32,
        (width, height): (u32, u32),
        data: Option<Arc<ImageData>>,
        limit: usize,
    ) -> Result<(u64, Option<Range<i64>>), GraphicsError> {
        static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
        let bytes = frame_bytes(width, height);
        if bytes > limit {
            return Err(GraphicsError::new("EFBIG", "image exceeds the memory limit"));
        }
        let mut damage = None;
        if id != 0 && self.images.iter().any(|i| i.id == id) {
            damage = self.remove_placements(|_, p| p.image_id == id);
            self.retain_images(|i| i.id != id);
        }
        let (_, evicted) = self.make_room(bytes, None, limit);
        damage = union(damage, evicted);
        let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
        self.total_bytes += bytes;
        let animation = Animation::new(width, height, data);
        self.images.push(StoredImage { key, id, number, animation });
        Ok((key, damage))
    }

    /// Supplies the pixels of an image stored while it was being decoded.
    /// Returns the absolute rows it is shown on.
    pub fn set_image_data(&mut self, key: u64, data: Arc<ImageData>) -> Option<Range<i64>> {
        let image = self.image_mut(key)?;
        debug_assert_eq!((image.animation.width, image.animation.height), (data.width, data.height));
        image.animation.set_root(data);
        self.rows_showing(key)
    }

    /// Removes an image and its placements. Returns the absolute rows it was shown on.
    pub fn remove_image(&mut self, key: u64) -> Option<Range<i64>> {
        let damage = self.remove_placements(|_, p| p.image_key == key);
        self.retain_images(|i| i.key != key);
        damage
    }

    /// The image that should be given up first, as (is displayed, key): images without a placement
    /// before others, then the oldest.
    pub fn eviction_candidate(&self, keep: Option<u64>) -> Option<(bool, u64)> {
        let placed = self.placed_keys();
        self.images
            .iter()
            .filter(|i| Some(i.key) != keep)
            .map(|i| (placed.binary_search(&i.key).is_ok(), i.key))
            .min()
    }

    /// Evicts images until `bytes` more fit in `limit`, leaving `keep` alone. Returns whether they
    /// fit, and the absolute rows that lost a placement.
    pub fn make_room(
        &mut self,
        bytes: usize,
        keep: Option<u64>,
        limit: usize,
    ) -> (bool, Option<Range<i64>>) {
        let mut damage = None;
        while self.total_bytes + bytes > limit || self.images.len() >= MAX_IMAGES {
            let Some((_, key)) = self.eviction_candidate(keep) else {
                return (false, damage);
            };
            damage = union(damage, self.remove_image(key));
        }
        (true, damage)
    }

    /// Runs `f` on the frames of an image. Returns the absolute rows to repaint, those showing the
    /// image if `f` reports that the displayed frame changed.
    fn with_animation(
        &mut self,
        key: u64,
        f: impl FnOnce(&mut Animation) -> Result<bool, GraphicsError>,
    ) -> Result<Option<Range<i64>>, GraphicsError> {
        let Some(image) = self.image_mut(key) else {
            return Err(GraphicsError::new("ENOENT", "image not found"));
        };
        let before = image.byte_len();
        let result = f(&mut image.animation);
        let after = image.byte_len();
        self.total_bytes = self.total_bytes - before + after;
        Ok(if result? { self.rows_showing(key) } else { None })
    }

    /// Adds or edits an animation frame (`a=f`). Other images are evicted to make room, but a
    /// frame that still does not fit is refused. Returns the absolute rows to repaint.
    pub fn load_frame(
        &mut self,
        key: u64,
        cmd: &GraphicsCommand,
        data: ImageData,
        limit: usize,
    ) -> (Result<(), GraphicsError>, Option<Range<i64>>) {
        let needed = self
            .image(key)
            .filter(|i| i.animation.adds_frame(cmd))
            .map(|i| (i.frame_bytes(), i.animation.frame_count()));
        let mut damage = None;
        if let Some((bytes, frames)) = needed {
            // Nothing else is given up for an animation that cannot fit by itself.
            if frames >= MAX_FRAMES || bytes * (frames + 1) > limit {
                return (Err(NO_SPACE), None);
            }
            damage = self.make_room(bytes, Some(key), limit).1;
        }
        match self.with_animation(key, |a| a.load_frame(cmd, data)) {
            Ok(rows) => (Ok(()), union(damage, rows)),
            Err(e) => (Err(e), damage),
        }
    }

    /// Draws part of one frame onto another (`a=c`). Returns the absolute rows to repaint.
    pub fn compose_frames(
        &mut self,
        key: u64,
        cmd: &GraphicsCommand,
    ) -> Result<Option<Range<i64>>, GraphicsError> {
        self.with_animation(key, |a| a.compose_frames(cmd))
    }

    /// Controls playback (`a=a`). Returns the absolute rows to repaint.
    pub fn control_animation(
        &mut self,
        key: u64,
        cmd: &GraphicsCommand,
        now: Instant,
    ) -> Result<Option<Range<i64>>, GraphicsError> {
        self.with_animation(key, |a| a.control(cmd, now))
    }

    /// Deletes an animation frame (`d=f`). With `free`, deleting the only frame deletes the image.
    /// Returns the absolute rows to repaint.
    pub fn delete_frame(&mut self, key: u64, number: u32, free: bool) -> Option<Range<i64>> {
        if free && self.frame_count(key) == 1 {
            return self.remove_image(key);
        }
        self.with_animation(key, |a| Ok(a.delete_frame(number))).ok()?
    }

    /// Advances the animations visible on the absolute rows `view` to `now`.
    pub fn tick_animations(&mut self, now: Instant, view: &Range<i64>) -> AnimationTick {
        let mut tick = AnimationTick::default();
        if !self.images.iter().any(|i| i.animation.is_playing()) {
            return tick;
        }
        let mut visible: Vec<(u64, Range<i64>)> = self
            .placements
            .iter()
            .map(|p| (p.image_key, self.rows(p)))
            .filter(|(_, rows)| rows.start < view.end && rows.end > view.start)
            .collect();
        visible.sort_unstable_by_key(|(key, _)| *key);
        for shown in visible.chunk_by(|a, b| a.0 == b.0) {
            let Some(image) = self.image_mut(shown[0].0).filter(|i| i.animation.is_playing()) else {
                continue;
            };
            if image.animation.advance(now) {
                tick.damage.extend(shown.iter().map(|(_, rows)| rows.clone()));
            }
            if let Some(due) = image.animation.next_due() {
                tick.next = Some(tick.next.map_or(due, |t| t.min(due)));
            }
        }
        tick
    }

    /// Adds a placement with its top edge at absolute row `top`. Rows above `clip_top` are hidden.
    /// Returns the absolute rows whose contents changed.
    pub fn place(
        &mut self,
        image_key: u64,
        cmd: &GraphicsCommand,
        image_id: u32,
        geometry: PlacementGeometry,
        top: i64,
        clip_top: i64,
        col: usize,
    ) -> Option<Range<i64>> {
        let mut damage = None;
        if image_id != 0 && cmd.placement_id != 0 {
            damage = self.remove_placements_keeping_images(|_, p| {
                p.image_id == image_id && p.placement_id == cmd.placement_id
            });
        }
        if self.placements.len() >= MAX_PLACEMENTS
            && let Some(oldest) = self.placements.iter().map(|p| p.top).min()
        {
            damage = union(damage, self.remove_placements(|_, p| p.top == oldest));
        }
        let visible = (clip_top.max(0) - top).max(0)..i64::from(geometry.rows);
        if !visible.is_empty() {
            let placement = Placement {
                image_key,
                image_id,
                placement_id: cmd.placement_id,
                z_index: cmd.z_index,
                col,
                geometry,
                top: top + self.base,
                visible,
            };
            damage = union(damage, Some(self.rows(&placement)));
            let key = (placement.z_index, placement.image_id);
            let at = self.placements.partition_point(|p| (p.z_index, p.image_id) <= key);
            self.placements.insert(at, placement);
        }
        self.drop_unplaced_anonymous();
        self.refresh_min_end();
        damage
    }

    /// Removes matching placements, along with anonymous images left without any.
    /// The predicate receives the absolute rows the placement is drawn on.
    pub fn remove_placements(
        &mut self,
        matches: impl FnMut(Range<i64>, &Placement) -> bool,
    ) -> Option<Range<i64>> {
        let damage = self.remove_placements_keeping_images(matches);
        if damage.is_some() {
            self.drop_unplaced_anonymous();
        }
        damage
    }

    /// As [`Self::remove_placements`], additionally freeing every image that lost a placement and
    /// has none left.
    pub fn remove_placements_and_images(
        &mut self,
        mut matches: impl FnMut(Range<i64>, &Placement) -> bool,
    ) -> Option<Range<i64>> {
        let mut touched = Vec::new();
        let damage = self.remove_placements_keeping_images(|rows, p| {
            let hit = matches(rows, p);
            if hit {
                touched.push(p.image_key);
            }
            hit
        });
        touched.sort_unstable();
        let placed = self.placed_keys();
        self.retain_images(|i| {
            touched.binary_search(&i.key).is_err() || placed.binary_search(&i.key).is_ok()
        });
        damage
    }

    /// Frees images that match by id and are not placed anywhere.
    pub fn free_unplaced_images(&mut self, mut matches: impl FnMut(u32) -> bool) {
        let placed = self.placed_keys();
        self.retain_images(|i| !matches(i.id) || placed.binary_search(&i.key).is_ok());
    }

    /// Accounts for `evicted` rows dropped from the top of the scrollback.
    #[inline]
    pub fn shift_up(&mut self, evicted: usize) {
        self.base += evicted as i64;
        if !self.placements.is_empty() && self.min_end <= self.base {
            self.remove_placements(|rows, _| rows.end <= 0);
        }
    }

    /// Moves placements lying entirely inside the scrolled rows `region` by `delta` rows,
    /// clipping whatever leaves it. Placements crossing the region's edge stay where they are.
    /// Rows at or beyond `screen_end` are off screen and do not count as crossing.
    pub fn scroll_region(&mut self, region: Range<i64>, delta: i64, screen_end: i64) {
        let base = self.base;
        for p in &mut self.placements {
            let top = p.top - base;
            let (start, end) = (top + p.visible.start, top + p.visible.end);
            if start < region.start || start >= region.end || end.min(screen_end) > region.end {
                continue;
            }
            let moved_top = top + delta;
            p.top += delta;
            p.visible.start = p.visible.start.max(region.start - moved_top);
            p.visible.end = p.visible.end.min(region.end - moved_top);
        }
        self.remove_placements(|rows, _| rows.is_empty());
        self.refresh_min_end();
    }

    /// Absolute anchor row of each placement at or below `start`, as (placement index, row).
    pub fn anchors_from(&self, start: usize) -> Vec<(usize, usize)> {
        self.placements
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let row = usize::try_from(self.top_row(p).max(0)).ok()?;
                (row >= start).then_some((i, row))
            })
            .collect()
    }

    /// Moves placements after a reflow. `moves` holds (placement index, old anchor row, new anchor
    /// row before eviction); placements that end up at or beyond `total_rows` are dropped.
    pub fn apply_reflow(
        &mut self,
        moves: impl Iterator<Item = (usize, usize, usize)>,
        evicted: usize,
        total_rows: usize,
    ) {
        for (index, old, new) in moves {
            if let Some(p) = self.placements.get_mut(index) {
                p.top += new as i64 - old as i64;
            }
        }
        self.refresh_min_end();
        self.shift_up(evicted);
        self.drop_below(total_rows);
    }

    /// Drops placements starting at or below `total_rows`, whose rows no longer exist.
    pub fn drop_below(&mut self, total_rows: usize) {
        self.remove_placements(|rows, _| rows.start >= total_rows as i64);
    }

    /// Sorted keys of every image with at least one placement.
    fn placed_keys(&self) -> Vec<u64> {
        let mut keys: Vec<u64> = self.placements.iter().map(|p| p.image_key).collect();
        keys.sort_unstable();
        keys
    }

    fn rows_showing(&self, key: u64) -> Option<Range<i64>> {
        self.placements
            .iter()
            .filter(|p| p.image_key == key)
            .fold(None, |rows, p| union(rows, Some(self.rows(p))))
    }

    fn remove_placements_keeping_images(
        &mut self,
        mut matches: impl FnMut(Range<i64>, &Placement) -> bool,
    ) -> Option<Range<i64>> {
        let base = self.base;
        let mut damage = None;
        self.placements.retain(|p| {
            let top = p.top - base;
            let rows = top + p.visible.start..top + p.visible.end;
            let remove = matches(rows.clone(), p);
            if remove {
                damage = union(damage.take(), Some(rows));
            }
            !remove
        });
        if damage.is_some() {
            self.refresh_min_end();
        }
        damage
    }

    fn drop_unplaced_anonymous(&mut self) {
        if self.images.iter().any(|i| i.id == 0) {
            self.free_unplaced_images(|id| id == 0);
        }
    }

    fn retain_images(&mut self, mut keep: impl FnMut(&StoredImage) -> bool) {
        let mut freed = 0;
        self.images.retain(|i| {
            let keep = keep(i);
            if !keep {
                freed += i.byte_len();
            }
            keep
        });
        self.total_bytes -= freed;
    }

    fn refresh_min_end(&mut self) {
        self.min_end = self
            .placements
            .iter()
            .map(|p| p.top + p.visible.end)
            .min()
            .unwrap_or(i64::MAX);
    }
}

/// Selects placements for the position-based delete commands.
pub fn placement_at(
    rows: &Range<i64>,
    placement: &Placement,
    row: Option<i64>,
    col: Option<usize>,
) -> bool {
    row.is_none_or(|r| rows.contains(&r)) && col.is_none_or(|c| placement.covers_col(c))
}

fn union(a: Option<Range<i64>>, b: Option<Range<i64>>) -> Option<Range<i64>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.start.min(b.start)..a.end.max(b.end)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 128 * 1024 * 1024;

    fn size(width: u32, height: u32) -> ImageRef {
        ImageRef { key: 0, width, height }
    }

    /// Stores an image without pixels, which is charged like any other.
    fn insert(store: &mut GraphicsStore, id: u32, width: u32, height: u32) -> u64 {
        store.insert_image(id, 0, (width, height), None, LIMIT).unwrap().0
    }

    fn add(store: &mut GraphicsStore, id: u32, rows: u32, top: i64) {
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, size(10, rows * 20), 10, 20).unwrap();
        let key = insert(store, id, 10, rows * 20);
        store.place(key, &cmd, id, geometry, top, 0, 0);
    }

    fn only_rows(store: &GraphicsStore) -> Range<i64> {
        assert_eq!(store.placements().len(), 1);
        store.rows(&store.placements()[0])
    }

    #[test]
    fn geometry_follows_columns_rows_and_aspect_ratio() {
        let image = size(100, 50);
        let resolve = |cmd: GraphicsCommand| PlacementGeometry::resolve(&cmd, image, 10, 20);
        let extent = |g: PlacementGeometry| (g.cols, g.rows, g.width, g.height);
        let base = GraphicsCommand::default();
        assert_eq!(extent(resolve(base).unwrap()), (10, 3, 100, 50));
        let cmd = GraphicsCommand { columns: 20, ..base };
        assert_eq!(extent(resolve(cmd).unwrap()), (20, 5, 200, 100));
        let cmd = GraphicsCommand { rows: 5, ..base };
        assert_eq!(extent(resolve(cmd).unwrap()), (20, 5, 200, 100));
        let cmd = GraphicsCommand { columns: 3, rows: 4, ..base };
        assert_eq!(extent(resolve(cmd).unwrap()), (3, 4, 30, 80));
        let cmd = GraphicsCommand { cell_x_offset: 5, ..base };
        assert_eq!(extent(resolve(cmd).unwrap()), (11, 3, 100, 50));
        assert!(resolve(GraphicsCommand { src_x: 100, ..base }).is_err());
        assert!(resolve(GraphicsCommand { columns: u32::MAX, ..base }).is_err());
        let extreme = size(1, 10_000);
        let cmd = GraphicsCommand { columns: 4096, ..base };
        assert!(PlacementGeometry::resolve(&cmd, extreme, 100, 1).is_err());
    }

    #[test]
    fn eviction_shifts_then_drops() {
        let mut store = GraphicsStore::default();
        add(&mut store, 0, 3, 5);
        store.shift_up(6);
        assert_eq!(only_rows(&store), -1..2);
        store.shift_up(1);
        assert_eq!(only_rows(&store), -2..1);
        store.shift_up(1);
        assert!(store.is_empty(), "anonymous image must be freed with its last placement");
        assert_eq!(store.total_bytes(), 0);
    }

    #[test]
    fn region_scroll_moves_and_clips_contained_placements_only() {
        let mut store = GraphicsStore::default();
        add(&mut store, 1, 3, 5);
        store.scroll_region(4..10, -2, 24);
        assert_eq!(only_rows(&store), 4..6, "one row cut off at the top");
        store.scroll_region(4..10, 2, 24);
        assert_eq!(only_rows(&store), 6..8, "cut rows do not come back");
        store.scroll_region(7..10, -1, 24);
        assert_eq!(only_rows(&store), 6..8, "crossing placement stays");
        store.scroll_region(4..10, 9, 24);
        assert!(!store.has_placements());
        assert_eq!(store.image_count(), 1, "named image outlives its placements");
    }

    #[test]
    fn quota_evicts_unplaced_images_first() {
        let mut store = GraphicsStore::default();
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, size(4096, 4096), 10, 20).unwrap();
        let first = insert(&mut store, 1, 4096, 4096); // 64 MiB
        store.place(first, &cmd, 1, geometry, 0, 0, 0);
        for id in 2..=5 {
            insert(&mut store, id, 4096, 4096);
            assert!(store.total_bytes() <= LIMIT);
        }
        assert!(store.image_by_id(1).is_some());
        assert!(store.image_by_id(2).is_none());
        assert!(store.image_by_id(5).is_some());
        let too_big = store.insert_image(6, 0, (10_000, 10_000), None, LIMIT);
        assert_eq!(too_big.unwrap_err().code, "EFBIG");
        assert_eq!(store.image_count(), 2, "nothing is evicted for an image that cannot fit");
    }

    #[test]
    fn placement_count_is_bounded() {
        let mut store = GraphicsStore::default();
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, size(1, 1), 10, 20).unwrap();
        let key = insert(&mut store, 1, 1, 1);
        for row in 0..MAX_PLACEMENTS as i64 + 100 {
            store.place(key, &cmd, 1, geometry, row, 0, 0);
        }
        assert!(store.placements().len() <= MAX_PLACEMENTS);
    }

    fn frame(w: u32, h: u32) -> ImageData {
        ImageData::new(w, h, vec![0xFF00FF00; (w * h) as usize])
    }

    #[test]
    fn frames_count_towards_the_limit() {
        let mut store = GraphicsStore::default();
        let limit = 4 * 20 * 20 * 4; // four frames
        let cmd = GraphicsCommand::default();
        let add = |store: &mut GraphicsStore, id| {
            let data = Arc::new(frame(20, 20));
            store.insert_image(id, 0, (20, 20), Some(data), limit).unwrap().0
        };
        add(&mut store, 1);
        let key = add(&mut store, 2);
        for frames in 2..=4 {
            assert_eq!(store.load_frame(key, &cmd, frame(20, 20), limit).0, Ok(()));
            assert_eq!(store.frame_count(key), frames);
            assert!(store.total_bytes() <= limit);
        }
        assert!(store.image_by_id(1).is_none(), "the other image made room");
        let error = store.load_frame(key, &cmd, frame(20, 20), limit).0.unwrap_err();
        assert_eq!((error.code, store.frame_count(key)), ("ENOSPC", 4));
        let edit = GraphicsCommand { rows: 2, ..cmd };
        assert_eq!(store.load_frame(key, &edit, frame(20, 20), limit).0, Ok(()));

        store.delete_frame(key, 1, true);
        assert_eq!(store.total_bytes(), 3 * 20 * 20 * 4);
        for _ in 0..3 {
            store.delete_frame(key, 1, true);
        }
        assert!(store.is_empty());
        assert_eq!(store.total_bytes(), 0);
        assert_eq!(store.load_frame(key, &cmd, frame(1, 1), limit).0.unwrap_err().code, "ENOENT");
    }

    #[test]
    fn only_visible_animations_advance() {
        let mut store = GraphicsStore::default();
        let start = Instant::now();
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, size(10, 40), 10, 20).unwrap();
        let data = Arc::new(frame(10, 40));
        let key = store.insert_image(1, 0, (10, 40), Some(data), LIMIT).unwrap().0;
        store.place(key, &cmd, 1, geometry, 5, 0, 0);
        store.place(key, &cmd, 1, geometry, 50, 0, 0);
        store.load_frame(key, &cmd, frame(10, 40), LIMIT).0.unwrap();
        let run = GraphicsCommand { data_width: 3, rows: 1, z_index: 40, ..cmd };
        store.control_animation(key, &run, start).unwrap();

        let due = start + std::time::Duration::from_millis(40);
        let hidden = store.tick_animations(due, &(7..30));
        assert!(hidden.damage.is_empty() && hidden.next.is_none());
        let waiting = store.tick_animations(start, &(0..24));
        assert!(waiting.damage.is_empty());
        assert_eq!(waiting.next, Some(due));
        let shown = store.tick_animations(due, &(0..24));
        assert!(shown.damage.iter().eq(std::iter::once(&(5..7))), "rows off screen need no repaint");
    }
}
