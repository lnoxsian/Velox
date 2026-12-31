#[derive(Debug, Clone)]
pub struct DamageTracker {
    pub dirty_rows: Vec<bool>,
    dirty_indices: Vec<usize>,
    pub full_redraw: bool,
    pub scrolled_lines: usize,
}

impl DamageTracker {
    pub fn new(rows: usize) -> Self {
        let r = rows.max(1);
        Self {
            dirty_rows: vec![true; r],
            dirty_indices: Vec::new(),
            full_redraw: true,
            scrolled_lines: 0,
        }
    }

    /// Creates a zero-allocation dormant DamageTracker (used for inactive alternate screens).
    pub fn new_empty() -> Self {
        Self {
            dirty_rows: Vec::new(),
            dirty_indices: Vec::new(),
            full_redraw: false,
            scrolled_lines: 0,
        }
    }

    /// Releases all backing vector allocations back to the allocator.
    pub fn release_memory(&mut self) {
        self.full_redraw = false;
        self.scrolled_lines = 0;
        self.dirty_rows = Vec::new();
        self.dirty_indices = Vec::new();
    }

    pub fn resize(&mut self, rows: usize) {
        let r = rows.max(1);
        self.dirty_rows.resize(r, true);
        if !self.full_redraw {
            self.dirty_rows.fill(true);
        }
        self.full_redraw = true;
        self.dirty_indices.clear();
        self.scrolled_lines = 0;
    }

    #[inline(always)]
    pub fn mark_dirty(&mut self, row: usize) {
        if row < self.dirty_rows.len() && !self.dirty_rows[row] {
            self.dirty_rows[row] = true;
            self.dirty_indices.push(row);
        }
    }

    #[inline(always)]
    pub fn mark_all(&mut self) {
        if !self.full_redraw {
            self.full_redraw = true;
            self.dirty_rows.fill(true);
            self.dirty_indices.clear();
        }
        self.scrolled_lines = 0;
    }

    #[inline(always)]
    pub fn mark_scrolled(&mut self, lines: usize) {
        self.scrolled_lines = self.scrolled_lines.saturating_add(lines);
    }

    /// Shifts row damage up by one row for a full-screen 1-line scroll, dropping row 0
    /// and marking the newly exposed bottom row dirty.
    #[inline]
    pub fn shift_up_one(&mut self) {
        if self.full_redraw || self.dirty_rows.is_empty() {
            return;
        }
        let last = self.dirty_rows.len() - 1;
        if last > 0 {
            self.dirty_rows.copy_within(1.., 0);
        }
        self.dirty_rows[last] = false;
        self.dirty_indices.retain_mut(|row| {
            if *row == 0 {
                false
            } else {
                *row -= 1;
                true
            }
        });
        self.scrolled_lines = self.scrolled_lines.saturating_add(1);
        self.mark_dirty(last);
    }

    #[inline(always)]
    pub fn clear(&mut self) {
        self.full_redraw = false;
        self.dirty_rows.fill(false);
        self.dirty_indices.clear();
        self.scrolled_lines = 0;
    }

    #[inline(always)]
    pub fn is_dirty(&self, row: usize) -> bool {
        self.full_redraw || (row < self.dirty_rows.len() && self.dirty_rows[row])
    }

    #[inline(always)]
    pub fn dirty_indices(&self) -> &[usize] {
        &self.dirty_indices
    }

    #[inline(always)]
    pub fn has_damage(&self) -> bool {
        if self.full_redraw || self.scrolled_lines > 0 {
            return true;
        }
        if !self.dirty_indices.is_empty() {
            return true;
        }
        let slice = self.dirty_rows.as_slice();
        let (prefix, words, suffix) = unsafe { slice.align_to::<usize>() };
        prefix.iter().any(|&d| d) || words.iter().any(|&w| w != 0) || suffix.iter().any(|&d| d)
    }
}

impl Default for DamageTracker {
    fn default() -> Self {
        Self::new(24)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_damage_tracker_operations() {
        let mut tracker = DamageTracker::new(10);
        assert!(tracker.has_damage());
        assert!(tracker.full_redraw);
        assert!(tracker.is_dirty(0));
        assert!(tracker.is_dirty(9));

        tracker.clear();
        assert!(!tracker.has_damage());
        assert!(!tracker.full_redraw);
        assert!(!tracker.is_dirty(3));
        assert_eq!(tracker.dirty_indices().len(), 0);

        // Mark single row
        tracker.mark_dirty(3);
        assert!(tracker.has_damage());
        assert!(tracker.is_dirty(3));
        assert!(!tracker.is_dirty(4));
        assert_eq!(tracker.dirty_indices(), &[3]);

        // Duplicate marking does not duplicate index
        tracker.mark_dirty(3);
        assert_eq!(tracker.dirty_indices(), &[3]);

        // Mark second row
        tracker.mark_dirty(7);
        assert_eq!(tracker.dirty_indices(), &[3, 7]);

        // Out-of-bounds marking is safe
        tracker.mark_dirty(99);
        assert_eq!(tracker.dirty_indices(), &[3, 7]);

        // Clear resets everything
        tracker.clear();
        assert!(!tracker.has_damage());
        assert_eq!(tracker.dirty_indices().len(), 0);
    }

    #[test]
    fn test_damage_tracker_resize() {
        let mut tracker = DamageTracker::new(10);
        tracker.clear();
        assert!(!tracker.has_damage());

        tracker.resize(20);
        assert!(tracker.has_damage());
        assert!(tracker.full_redraw);
        assert_eq!(tracker.dirty_rows.len(), 20);
    }

    #[test]
    fn test_damage_tracker_shift_up_one() {
        let mut tracker = DamageTracker::new(5);
        tracker.clear();
        tracker.mark_dirty(0);
        tracker.mark_dirty(2);
        tracker.mark_dirty(4);

        tracker.shift_up_one();
        assert!(!tracker.full_redraw);
        assert_eq!(tracker.scrolled_lines, 1);
        assert!(!tracker.is_dirty(0));
        assert!(tracker.is_dirty(1));
        assert!(!tracker.is_dirty(2));
        assert!(tracker.is_dirty(3));
        assert!(tracker.is_dirty(4));
        assert_eq!(tracker.dirty_indices(), &[1, 3, 4]);

        tracker.clear();
        assert!(!tracker.has_damage());
        tracker.mark_scrolled(1);
        assert!(tracker.has_damage());
    }
}
