//! Per-screen image storage and placements.

use super::command::GraphicsCommand;
use super::{GraphicsError, ImageData, MAX_IMAGES, MAX_PLACEMENT_CELLS, MAX_PLACEMENTS, MAX_STORE_BYTES};
use std::ops::Range;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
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
        image: &ImageData,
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
    pub image: Arc<ImageData>,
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
    /// Client id, 0 for anonymous images that live only as long as their placements.
    id: u32,
    number: u32,
    data: Arc<ImageData>,
}

/// Images and placements belonging to one screen grid.
///
/// Rows are absolute (scrollback included). `base` is added to stored rows so that evicting
/// scrollback lines shifts every placement in O(1).
#[derive(Debug, Default)]
pub struct GraphicsStore {
    /// Oldest first.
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

    pub fn image_by_id(&self, id: u32) -> Option<Arc<ImageData>> {
        self.images.iter().find(|i| id != 0 && i.id == id).map(|i| Arc::clone(&i.data))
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

    /// Stores an image, replacing any image with the same id and evicting old ones over quota.
    /// Returns the absolute rows that lost a placement.
    pub fn insert_image(&mut self, id: u32, number: u32, data: Arc<ImageData>) -> Option<Range<i64>> {
        let mut damage = None;
        if id != 0 && self.images.iter().any(|i| i.id == id) {
            damage = self.remove_placements(|_, p| p.image_id == id);
            self.retain_images(|i| i.id != id);
        }
        let bytes = data.byte_len();
        while !self.images.is_empty()
            && (self.total_bytes + bytes > MAX_STORE_BYTES || self.images.len() >= MAX_IMAGES)
        {
            let placed = self.placed_uids();
            let uid = self
                .images
                .iter()
                .find(|i| placed.binary_search(&i.data.uid).is_err())
                .unwrap_or(&self.images[0])
                .data
                .uid;
            damage = union(damage, self.remove_placements(|_, p| p.image.uid == uid));
            self.retain_images(|i| i.data.uid != uid);
        }
        self.total_bytes += bytes;
        self.images.push(StoredImage { id, number, data });
        damage
    }

    /// Adds a placement with its top edge at absolute row `top`. Rows above `clip_top` are hidden.
    /// Returns the absolute rows whose contents changed.
    pub fn place(
        &mut self,
        image: Arc<ImageData>,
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
                image,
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
                touched.push(p.image.uid);
            }
            hit
        });
        touched.sort_unstable();
        let placed = self.placed_uids();
        self.retain_images(|i| {
            touched.binary_search(&i.data.uid).is_err() || placed.binary_search(&i.data.uid).is_ok()
        });
        damage
    }

    /// Frees images that match by id and are not placed anywhere.
    pub fn free_unplaced_images(&mut self, mut matches: impl FnMut(u32) -> bool) {
        let placed = self.placed_uids();
        self.retain_images(|i| !matches(i.id) || placed.binary_search(&i.data.uid).is_ok());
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

    /// Sorted uids of every image with at least one placement.
    fn placed_uids(&self) -> Vec<u64> {
        let mut uids: Vec<u64> = self.placements.iter().map(|p| p.image.uid).collect();
        uids.sort_unstable();
        uids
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
                freed += i.data.byte_len();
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

    fn image(w: u32, h: u32) -> Arc<ImageData> {
        Arc::new(ImageData::new(w, h, vec![0xFF00FF00; (w * h) as usize]))
    }

    fn add(store: &mut GraphicsStore, id: u32, rows: u32, top: i64) {
        let data = image(10, rows * 20);
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, &data, 10, 20).unwrap();
        store.insert_image(id, 0, Arc::clone(&data));
        store.place(data, &cmd, id, geometry, top, 0, 0);
    }

    fn only_rows(store: &GraphicsStore) -> Range<i64> {
        assert_eq!(store.placements().len(), 1);
        store.rows(&store.placements()[0])
    }

    #[test]
    fn geometry_follows_columns_rows_and_aspect_ratio() {
        let data = image(100, 50);
        let resolve = |cmd: GraphicsCommand| PlacementGeometry::resolve(&cmd, &data, 10, 20);
        let size = |g: PlacementGeometry| (g.cols, g.rows, g.width, g.height);
        let base = GraphicsCommand::default();
        assert_eq!(size(resolve(base).unwrap()), (10, 3, 100, 50));
        let cmd = GraphicsCommand { columns: 20, ..base };
        assert_eq!(size(resolve(cmd).unwrap()), (20, 5, 200, 100));
        let cmd = GraphicsCommand { rows: 5, ..base };
        assert_eq!(size(resolve(cmd).unwrap()), (20, 5, 200, 100));
        let cmd = GraphicsCommand { columns: 3, rows: 4, ..base };
        assert_eq!(size(resolve(cmd).unwrap()), (3, 4, 30, 80));
        let cmd = GraphicsCommand { cell_x_offset: 5, ..base };
        assert_eq!(size(resolve(cmd).unwrap()), (11, 3, 100, 50));
        assert!(resolve(GraphicsCommand { src_x: 100, ..base }).is_err());
        assert!(resolve(GraphicsCommand { columns: u32::MAX, ..base }).is_err());
        let extreme = image(1, 10_000);
        let cmd = GraphicsCommand { columns: 4096, ..base };
        assert!(PlacementGeometry::resolve(&cmd, &extreme, 100, 1).is_err());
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
        let big = || image(4096, 4096); // 64 MiB
        let data = big();
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, &data, 10, 20).unwrap();
        store.insert_image(1, 0, Arc::clone(&data));
        store.place(data, &cmd, 1, geometry, 0, 0, 0);
        for id in 2..=5 {
            store.insert_image(id, 0, big());
            assert!(store.total_bytes() <= MAX_STORE_BYTES);
        }
        assert!(store.image_by_id(1).is_some());
        assert!(store.image_by_id(2).is_none());
        assert!(store.image_by_id(5).is_some());
    }

    #[test]
    fn placement_count_is_bounded() {
        let mut store = GraphicsStore::default();
        let data = image(1, 1);
        let cmd = GraphicsCommand::default();
        let geometry = PlacementGeometry::resolve(&cmd, &data, 10, 20).unwrap();
        store.insert_image(1, 0, Arc::clone(&data));
        for row in 0..MAX_PLACEMENTS as i64 + 100 {
            store.place(Arc::clone(&data), &cmd, 1, geometry, row, 0, 0);
        }
        assert!(store.placements().len() <= MAX_PLACEMENTS);
    }
}
