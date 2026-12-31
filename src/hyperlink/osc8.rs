use std::collections::BTreeMap;
use std::sync::Arc;

const REBASE_THRESHOLD: usize = 1_000_000;

/// An explicit OSC 8 hyperlink definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hyperlink {
    pub id: String,
    pub url: String,
}

/// A contiguous column span on a single row sharing a hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperlinkSpan {
    pub start_col: usize,
    pub end_col: usize,
    pub link: Arc<Hyperlink>,
}

/// Sparse, row-indexed storage for explicit OSC 8 hyperlinks.
/// Stored keys are offset by `base_row` so `shift_up` runs in O(evicted) amortized time.
#[derive(Debug, Clone, Default)]
pub struct HyperlinkStore {
    rows: BTreeMap<usize, Vec<HyperlinkSpan>>,
    base_row: usize,
}

impl PartialEq for HyperlinkStore {
    fn eq(&self, other: &Self) -> bool {
        self.rows.len() == other.rows.len()
            && self
                .rows
                .iter()
                .zip(other.rows.iter())
                .all(|((ka, va), (kb, vb))| {
                    ka.saturating_sub(self.base_row) == kb.saturating_sub(other.base_row)
                        && va == vb
                })
    }
}

impl Eq for HyperlinkStore {}

impl HyperlinkStore {
    pub fn new() -> Self {
        Self {
            rows: BTreeMap::new(),
            base_row: 0,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    #[inline]
    pub fn contains_row(&self, abs_row: usize) -> bool {
        self.base_row
            .checked_add(abs_row)
            .is_some_and(|k| self.rows.contains_key(&k))
    }

    #[inline]
    pub fn row_spans(&self, abs_row: usize) -> Option<&[HyperlinkSpan]> {
        let key = self.base_row.checked_add(abs_row)?;
        self.rows.get(&key).map(|v| v.as_slice())
    }

    #[inline]
    fn same_link(a: &Hyperlink, b: &Hyperlink) -> bool {
        a.url == b.url && a.id == b.id
    }

    fn rebase(&mut self) {
        if self.base_row == 0 {
            return;
        }
        let base = self.base_row;
        self.base_row = 0;
        let old = std::mem::take(&mut self.rows);
        for (row, spans) in old {
            if let Some(shifted) = row.checked_sub(base) {
                self.rows.insert(shifted, spans);
            }
        }
    }

    #[inline]
    fn raw_key(&mut self, abs_row: usize) -> usize {
        if self.base_row.checked_add(abs_row).is_none() {
            self.rebase();
        }
        self.base_row + abs_row
    }

    fn remove_cell_at(
        spans: &mut Vec<HyperlinkSpan>,
        idx: usize,
        col: usize,
        next_col: usize,
    ) {
        let old_start = spans[idx].start_col;
        let old_end = spans[idx].end_col;
        if col == old_start {
            spans[idx].start_col = next_col;
            if spans[idx].start_col >= spans[idx].end_col {
                spans.remove(idx);
            }
        } else if next_col == old_end {
            spans[idx].end_col = col;
        } else {
            // Only clone Arc<Hyperlink> when splitting an interior span into two halves
            let old_link = spans[idx].link.clone();
            spans[idx].end_col = col;
            spans.insert(
                idx + 1,
                HyperlinkSpan {
                    start_col: next_col,
                    end_col: old_end,
                    link: old_link,
                },
            );
        }
    }

    /// Set a hyperlink on a single cell at `(abs_row, col)`.
    pub fn insert(&mut self, abs_row: usize, col: usize, link: Arc<Hyperlink>) {
        let Some(next_col) = col.checked_add(1) else {
            return;
        };
        let key = self.raw_key(abs_row);
        let spans = self.rows.entry(key).or_default();

        if let Some(last) = spans.last_mut() {
            if last.end_col == col && Self::same_link(&last.link, &link) {
                last.end_col = next_col;
                return;
            }
            if last.end_col < col {
                spans.push(HyperlinkSpan {
                    start_col: col,
                    end_col: next_col,
                    link,
                });
                return;
            }
        } else {
            spans.push(HyperlinkSpan {
                start_col: col,
                end_col: next_col,
                link,
            });
            return;
        }

        let idx = spans.partition_point(|s| s.end_col <= col);
        if idx < spans.len() && col >= spans[idx].start_col {
            if Self::same_link(&spans[idx].link, &link) {
                return;
            }
            Self::remove_cell_at(spans, idx, col, next_col);
        }

        let ins = spans.partition_point(|s| s.start_col < col);
        let merge_left = ins > 0
            && spans[ins - 1].end_col == col
            && Self::same_link(&spans[ins - 1].link, &link);
        let merge_right = ins < spans.len()
            && spans[ins].start_col == next_col
            && Self::same_link(&spans[ins].link, &link);

        match (merge_left, merge_right) {
            (true, true) => {
                let right_end = spans[ins].end_col;
                spans[ins - 1].end_col = right_end;
                spans.remove(ins);
            }
            (true, false) => {
                spans[ins - 1].end_col = next_col;
            }
            (false, true) => {
                spans[ins].start_col = col;
            }
            (false, false) => {
                spans.insert(
                    ins,
                    HyperlinkSpan {
                        start_col: col,
                        end_col: next_col,
                        link,
                    },
                );
            }
        }
    }

    /// Remove any explicit hyperlink at `(abs_row, col)` if a cell is overwritten without a link.
    pub fn remove_cell(&mut self, abs_row: usize, col: usize) {
        let Some(next_col) = col.checked_add(1) else {
            return;
        };
        let Some(key) = self.base_row.checked_add(abs_row) else {
            return;
        };
        if let Some(spans) = self.rows.get_mut(&key) {
            let idx = spans.partition_point(|s| s.end_col <= col);
            if idx < spans.len() && col >= spans[idx].start_col {
                Self::remove_cell_at(spans, idx, col, next_col);
                if spans.is_empty() {
                    self.rows.remove(&key);
                    if self.rows.is_empty() {
                        self.base_row = 0;
                    }
                }
            }
        }
    }

    fn remove_range_from_spans(spans: &mut Vec<HyperlinkSpan>, start_col: usize, end_col: usize) {
        let first = spans.partition_point(|s| s.end_col <= start_col);
        if first >= spans.len() || spans[first].start_col >= end_col {
            return;
        }
        let mut idx = first;
        while idx < spans.len() && spans[idx].start_col < end_col {
            let old_start = spans[idx].start_col;
            let old_end = spans[idx].end_col;
            if old_start >= start_col && old_end <= end_col {
                spans.remove(idx);
            } else if old_start < start_col && old_end > end_col {
                let right_link = spans[idx].link.clone();
                spans[idx].end_col = start_col;
                spans.insert(
                    idx + 1,
                    HyperlinkSpan {
                        start_col: end_col,
                        end_col: old_end,
                        link: right_link,
                    },
                );
                break;
            } else if old_start < start_col {
                spans[idx].end_col = start_col;
                idx += 1;
            } else {
                spans[idx].start_col = end_col;
                break;
            }
        }
    }

    /// Sets a hyperlink over the half-open range `[start_col, end_col)` in a single row lookup
    /// with at most one `Arc<Hyperlink>` move.
    pub fn insert_range(
        &mut self,
        abs_row: usize,
        start_col: usize,
        end_col: usize,
        link: Arc<Hyperlink>,
    ) {
        if start_col >= end_col {
            return;
        }
        let key = self.raw_key(abs_row);
        let spans = self.rows.entry(key).or_default();

        if let Some(last) = spans.last_mut() {
            if last.end_col == start_col && Self::same_link(&last.link, &link) {
                last.end_col = end_col;
                return;
            }
            if last.end_col < start_col {
                spans.push(HyperlinkSpan {
                    start_col,
                    end_col,
                    link,
                });
                return;
            }
        } else {
            spans.push(HyperlinkSpan {
                start_col,
                end_col,
                link,
            });
            return;
        }

        Self::remove_range_from_spans(spans, start_col, end_col);
        let ins = spans.partition_point(|s| s.start_col < start_col);
        let merge_left = ins > 0
            && spans[ins - 1].end_col == start_col
            && Self::same_link(&spans[ins - 1].link, &link);
        let merge_right = ins < spans.len()
            && spans[ins].start_col == end_col
            && Self::same_link(&spans[ins].link, &link);

        match (merge_left, merge_right) {
            (true, true) => {
                let right_end = spans[ins].end_col;
                spans[ins - 1].end_col = right_end;
                spans.remove(ins);
            }
            (true, false) => {
                spans[ins - 1].end_col = end_col;
            }
            (false, true) => {
                spans[ins].start_col = start_col;
            }
            (false, false) => {
                spans.insert(
                    ins,
                    HyperlinkSpan {
                        start_col,
                        end_col,
                        link,
                    },
                );
            }
        }
    }

    /// Removes any explicit hyperlink covering the half-open range `[start_col, end_col)`.
    pub fn remove_range(&mut self, abs_row: usize, start_col: usize, end_col: usize) {
        if start_col >= end_col {
            return;
        }
        let Some(key) = self.base_row.checked_add(abs_row) else {
            return;
        };
        if let Some(spans) = self.rows.get_mut(&key) {
            Self::remove_range_from_spans(spans, start_col, end_col);
            if spans.is_empty() {
                self.rows.remove(&key);
                if self.rows.is_empty() {
                    self.base_row = 0;
                }
            }
        }
    }

    /// Retrieve the explicit hyperlink at `(abs_row, col)` if one exists.
    pub fn get(&self, abs_row: usize, col: usize) -> Option<Arc<Hyperlink>> {
        let key = self.base_row.checked_add(abs_row)?;
        let spans = self.rows.get(&key)?;
        let idx = spans.partition_point(|s| s.end_col <= col);
        let span = spans.get(idx)?;
        (col >= span.start_col).then(|| span.link.clone())
    }

    /// Prune history rows older than `min_abs_row` when scrollback evicts lines.
    pub fn prune_before(&mut self, min_abs_row: usize) {
        if min_abs_row == 0 || self.rows.is_empty() {
            return;
        }
        let cutoff = self.base_row.saturating_add(min_abs_row);
        while let Some((&k, _)) = self.rows.first_key_value() {
            if k < cutoff {
                self.rows.pop_first();
            } else {
                break;
            }
        }
        if self.rows.is_empty() {
            self.base_row = 0;
        }
    }

    /// Prunes rows `< evicted` and shifts surviving row keys down by `evicted` on scrollback eviction.
    pub fn shift_up(&mut self, evicted: usize) {
        if evicted == 0 || self.rows.is_empty() {
            if self.rows.is_empty() {
                self.base_row = 0;
            }
            return;
        }
        if self.base_row.checked_add(evicted).is_none() {
            self.rebase();
        }
        self.base_row = self.base_row.saturating_add(evicted);
        while let Some((&k, _)) = self.rows.first_key_value() {
            if k < self.base_row {
                self.rows.pop_first();
            } else {
                break;
            }
        }
        if self.rows.is_empty() {
            self.base_row = 0;
        } else if self.base_row >= REBASE_THRESHOLD {
            self.rebase();
        }
    }

    /// Clear all stored hyperlinks.
    pub fn clear(&mut self) {
        self.rows.clear();
        self.base_row = 0;
    }
}

/// Parses an OSC 8 hyperlink sequence parameters and URL.
///
/// The OSC 8 sequence format: `OSC 8 ; [params] ; [url]`
/// - If `url` is empty, it closes the active hyperlink context.
/// - Returns a tuple containing `(id, url)` if parsing is successful.
pub fn parse(params: &[&[u8]]) -> Option<(String, String)> {
    if params.is_empty() || params[0] != b"8" {
        return None;
    }
    let id_param = if params.len() >= 2 {
        std::str::from_utf8(params[1]).unwrap_or("")
    } else {
        ""
    };
    let url = if params.len() >= 3 {
        if params.len() > 3 {
            let mut full = Vec::new();
            for (idx, p) in params[2..].iter().enumerate() {
                if idx > 0 {
                    full.push(b';');
                }
                full.extend_from_slice(p);
            }
            String::from_utf8_lossy(&full).to_string()
        } else {
            String::from_utf8_lossy(params[2]).to_string()
        }
    } else {
        String::new()
    };

    let mut id = String::new();
    for part in id_param.split(':') {
        if let Some(rest) = part.strip_prefix("id=") {
            id = rest.to_string();
        }
    }

    Some((id, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_osc8() {
        let params: &[&[u8]] = &[b"8", b"id=link123:foo=bar", b"https://example.com"];
        let parsed = parse(params).unwrap();
        assert_eq!(parsed.0, "link123");
        assert_eq!(parsed.1, "https://example.com");

        let params_empty_id: &[&[u8]] = &[b"8", b"", b"https://google.com"];
        let parsed = parse(params_empty_id).unwrap();
        assert_eq!(parsed.0, "");
        assert_eq!(parsed.1, "https://google.com");

        // Closing sequence (empty URL)
        let params_close: &[&[u8]] = &[b"8", b"", b""];
        let parsed_close = parse(params_close).unwrap();
        assert_eq!(parsed_close.0, "");
        assert_eq!(parsed_close.1, "");
    }

    #[test]
    fn test_hyperlink_store_insert_and_lookup() {
        let mut store = HyperlinkStore::new();
        let link = Arc::new(Hyperlink {
            id: "1".to_string(),
            url: "https://velox.dev".to_string(),
        });

        store.insert(10, 2, link.clone());
        store.insert(10, 3, link.clone());
        store.insert(10, 4, link.clone());

        assert_eq!(store.get(10, 1), None);
        assert_eq!(store.get(10, 2).as_deref(), Some(&*link));
        assert_eq!(store.get(10, 3).as_deref(), Some(&*link));
        assert_eq!(store.get(10, 4).as_deref(), Some(&*link));
        assert_eq!(store.get(10, 5), None);

        // Overwrite middle column
        store.remove_cell(10, 3);
        assert_eq!(store.get(10, 2).as_deref(), Some(&*link));
        assert_eq!(store.get(10, 3), None);
        assert_eq!(store.get(10, 4).as_deref(), Some(&*link));

        // Pruning older rows
        store.prune_before(11);
        assert_eq!(store.get(10, 2), None);
    }

    #[test]
    fn test_hyperlink_overwrite_and_shift_up_no_dead_spans() {
        let mut store = HyperlinkStore::new();
        let link_a = Arc::new(Hyperlink {
            id: "a".to_string(),
            url: "https://a.example".to_string(),
        });
        let link_b = Arc::new(Hyperlink {
            id: "b".to_string(),
            url: "https://b.example".to_string(),
        });

        // Create a 3-cell span [0..3) and repeatedly overwrite col 0 and col 1
        store.insert(0, 0, link_a.clone());
        store.insert(0, 1, link_a.clone());
        store.insert(0, 2, link_a.clone());

        for i in 0..50 {
            let link_i = Arc::new(Hyperlink {
                id: format!("{i}"),
                url: format!("https://x{i}.example"),
            });
            store.insert(0, 0, link_i);
        }
        store.insert(0, 1, link_b.clone());

        assert_eq!(store.get(0, 0).unwrap().id, "49");
        assert_eq!(store.get(0, 1).as_deref(), Some(&*link_b));
        assert_eq!(store.get(0, 2).as_deref(), Some(&*link_a));
        assert_eq!(store.row_spans(0).unwrap().len(), 3);

        // Shift up by 1 evicts row 0 and shifts row 5 -> row 4
        store.insert(5, 0, link_b.clone());
        store.shift_up(1);
        assert_eq!(store.get(0, 0), None);
        assert_eq!(store.get(4, 0).as_deref(), Some(&*link_b));
    }

    #[test]
    fn test_hyperlink_store_shift_up_rebase_and_coalesce() {
        let mut store = HyperlinkStore::new();
        let link_a = Arc::new(Hyperlink {
            id: "a".to_string(),
            url: "https://a.example".to_string(),
        });
        let link_b = Arc::new(Hyperlink {
            id: "b".to_string(),
            url: "https://b.example".to_string(),
        });

        // Build [0..5) A, punch middle col 2 with B, then restore col 2 with A -> coalesces back to 1 span
        for col in 0..5 {
            store.insert(0, col, link_a.clone());
        }
        store.insert(0, 2, link_b);
        assert_eq!(store.row_spans(0).unwrap().len(), 3);
        store.insert(0, 2, link_a.clone());
        assert_eq!(store.row_spans(0).unwrap().len(), 1);
        assert_eq!(store.row_spans(0).unwrap()[0].start_col, 0);
        assert_eq!(store.row_spans(0).unwrap()[0].end_col, 5);

        // Crossing REBASE_THRESHOLD must keep surviving logical keys intact
        let target_row = REBASE_THRESHOLD + 42;
        store.insert(target_row, 1, link_a.clone());
        store.shift_up(REBASE_THRESHOLD + 10);
        assert!(!store.contains_row(0));
        assert!(store.contains_row(32));
        assert_eq!(store.get(32, 1).as_deref(), Some(&*link_a));
        assert_eq!(store.base_row, 0);
    }

    #[test]
    fn test_insert_and_remove_range_merge_and_split() {
        let mut store = HyperlinkStore::new();
        let a = Arc::new(Hyperlink {
            id: "a".to_string(),
            url: "https://a.example".to_string(),
        });
        let b = Arc::new(Hyperlink {
            id: "b".to_string(),
            url: "https://b.example".to_string(),
        });

        store.insert_range(0, 0, 10, a.clone());
        store.insert_range(0, 10, 15, a.clone());
        assert_eq!(store.row_spans(0).unwrap().len(), 1);
        assert_eq!(store.row_spans(0).unwrap()[0].end_col, 15);

        // Overwrite interior [4..8) with B -> splits A into [0..4), B [4..8), A [8..15)
        store.insert_range(0, 4, 8, b.clone());
        let spans = store.row_spans(0).unwrap();
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[0].start_col, spans[0].end_col), (0, 4));
        assert_eq!((spans[1].start_col, spans[1].end_col), (4, 8));
        assert_eq!((spans[2].start_col, spans[2].end_col), (8, 15));

        // Remove [2..10) -> trims left A to [0..2), drops B, trims right A to [10..15)
        store.remove_range(0, 2, 10);
        let spans = store.row_spans(0).unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].start_col, spans[0].end_col), (0, 2));
        assert_eq!((spans[1].start_col, spans[1].end_col), (10, 15));

        // Remove all -> cleans up empty row
        store.remove_range(0, 0, 20);
        assert!(!store.contains_row(0));
    }
}
