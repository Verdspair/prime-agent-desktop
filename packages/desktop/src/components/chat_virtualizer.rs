//! Pixel-level height model for virtualized conversation scrolling.
//!
//! Pure Rust data structure (no GPUI dependency) so window math and height
//! self-correction can be unit tested deterministically. Heights are stored per
//! global block index `b_idx`, summed through a Fenwick tree (f64 accumulators)
//! so prefix sums, spacer heights, and binary search over scroll offsets are all
//! O(log N) and drift-free over thousands of blocks.

use std::collections::HashMap;

pub const DEFAULT_BLOCK_HEIGHT: f32 = 150.0;
pub const MIN_BLOCK_HEIGHT: f32 = 8.0;

/// Initial height estimate for unmeasured blocks (refined on first paint).
pub fn default_estimate_for_kind(is_code_cell: bool, is_thinking: bool, is_user: bool, text_len: usize) -> f32 {
    if is_code_cell {
        68.0
    } else if is_thinking {
        120.0
    } else if is_user {
        (56.0 + (text_len.min(1200) / 90) as f32 * 18.0).min(260.0)
    } else {
        (88.0 + (text_len.min(2400) / 110) as f32 * 20.0).min(360.0)
    }
}

pub struct HeightModel {
    len: usize,
    default_h: f32,
    heights: Vec<f32>,
    measured: Vec<bool>,
    sigs: Vec<u64>,
    tree: Vec<f64>, // 1-indexed Fenwick tree
}

impl HeightModel {
    pub fn new(len: usize, default_h: f32) -> Self {
        let default_h = sanitize_height(default_h);
        let heights = vec![default_h; len];
        let mut m = Self {
            len,
            default_h,
            heights,
            measured: vec![false; len],
            sigs: vec![0; len],
            tree: vec![0.0; len + 1],
        };
        m.rebuild_tree();
        m
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.len
    }

    fn rebuild_tree(&mut self) {
        self.tree.clear();
        self.tree.resize(self.len + 1, 0.0);
        for i in 0..self.len {
            let one_based = i + 1;
            self.tree[one_based] += self.heights[i] as f64;
            let parent = one_based + (one_based & one_based.wrapping_neg());
            if parent <= self.len {
                self.tree[parent] += self.tree[one_based];
            }
        }
    }

    pub fn ensure_len(&mut self, new_len: usize) {
        if new_len == self.len {
            return;
        }
        if new_len > self.len {
            self.heights.resize(new_len, self.default_h);
            self.measured.resize(new_len, false);
            self.sigs.resize(new_len, 0);
        } else {
            self.heights.truncate(new_len);
            self.measured.truncate(new_len);
            self.sigs.truncate(new_len);
        }
        self.len = new_len;
        self.rebuild_tree();
    }

    /// Update estimate for an unmeasured block (e.g. viewport width or content changed).
    pub fn set_estimate(&mut self, idx: usize, est: f32) -> bool {
        if idx >= self.len || self.measured[idx] {
            return false;
        }
        let est = sanitize_height(est);
        if (self.heights[idx] - est).abs() < 0.5 {
            return false;
        }
        self.add_delta(idx, est - self.heights[idx]);
        self.heights[idx] = est;
        true
    }

    /// Record a measured height from prepaint. Returns true if layout height changed.
    pub fn record_measured(&mut self, idx: usize, h: f32, content_sig: u64) -> bool {
        if idx >= self.len || !h.is_finite() || h < 1.0 {
            return false;
        }
        let h = h.max(MIN_BLOCK_HEIGHT);
        let prev = self.heights[idx];
        let first_measure = !self.measured[idx];
        let diff = (prev - h).abs();
        let sig_diff = self.sigs[idx] != content_sig && diff > 0.25;
        self.measured[idx] = true;
        self.sigs[idx] = content_sig;
        if first_measure || diff > 1.0 || sig_diff {
            self.add_delta(idx, h - prev);
            self.heights[idx] = h;
            return true;
        }
        false
    }

    pub fn is_measured(&self, idx: usize) -> bool {
        self.measured.get(idx).copied().unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn height_of(&self, idx: usize) -> f32 {
        self.heights.get(idx).copied().unwrap_or(self.default_h)
    }

    #[allow(dead_code)]
    pub fn measured_count(&self) -> usize {
        self.measured.iter().filter(|&&m| m).count()
    }

    fn add_delta(&mut self, idx: usize, delta: f32) {
        if delta == 0.0 || idx >= self.len {
            return;
        }
        let mut i = idx + 1;
        let d = delta as f64;
        while i <= self.len {
            self.tree[i] += d;
            i += i & i.wrapping_neg();
        }
    }

    /// Sum of heights of blocks `[0, end_exclusive)`.
    pub fn prefix_sum(&self, end_exclusive: usize) -> f32 {
        let mut i = end_exclusive.min(self.len);
        let mut acc = 0.0_f64;
        while i > 0 {
            acc += self.tree[i];
            i -= i & i.wrapping_neg();
        }
        acc.max(0.0) as f32
    }

    pub fn offset_of(&self, idx: usize) -> f32 {
        self.prefix_sum(idx)
    }

    pub fn total_height(&self) -> f32 {
        self.prefix_sum(self.len)
    }

    /// Find the block index containing vertical offset `y` from content top.
    pub fn index_at_offset(&self, y: f32) -> usize {
        if self.len == 0 {
            return 0;
        }
        let target = y.max(0.0) as f64;
        let total = self.prefix_sum(self.len) as f64;
        if target >= total {
            return self.len - 1;
        }
        // Fenwick binary lifting: find smallest 1-based count `pos` with prefix_sum(pos) >= target,
        // meaning target falls inside block `(pos - 1)`.
        let mut pos = 0usize;
        let mut acc = 0.0_f64;
        let mut bit = highest_pow2_le(self.len);
        while bit > 0 {
            let next = pos + bit;
            if next <= self.len && acc + self.tree[next] <= target {
                pos = next;
                acc += self.tree[next];
            }
            bit >>= 1;
        }
        pos.min(self.len - 1)
    }

    /// Compute visible block window [first, last_exclusive) with pixel spacers.
    pub fn visible_window(
        &self,
        scroll_y: f32,
        viewport_h: f32,
        overscan_px: f32,
    ) -> VisibleWindow {
        if self.len == 0 {
            return VisibleWindow::default();
        }
        let vh = if viewport_h.is_finite() && viewport_h > 1.0 { viewport_h } else { 800.0 };
        let sy = if scroll_y.is_finite() { scroll_y.max(0.0) } else { 0.0 };
        let total = self.total_height();
        if total <= vh {
            return self.range_window(0, self.len);
        }
        let view_start = (sy - overscan_px.max(0.0)).max(0.0);
        let view_end = (sy + vh + overscan_px.max(0.0)).min(total);
        let first = self.index_at_offset(view_start).min(self.len - 1);
        let last_inclusive = self.index_at_offset(view_end.max(view_start)).min(self.len - 1);
        let last_exclusive = (last_inclusive + 1).min(self.len).max(first + 1);
        self.range_window(first, last_exclusive)
    }

    /// Window anchored to the tail of the list (used in follow-bottom mode).
    #[allow(dead_code)]
    pub fn tail_window(&self, tail_blocks: usize) -> VisibleWindow {
        let first = self.len.saturating_sub(tail_blocks.max(1));
        self.range_window(first, self.len)
    }

    pub fn range_window(&self, first: usize, last_exclusive: usize) -> VisibleWindow {
        if self.len == 0 {
            return VisibleWindow::default();
        }
        let first = first.min(self.len - 1);
        let last = last_exclusive.clamp(first + 1, self.len);
        let top_spacer = self.offset_of(first);
        let bottom_spacer = (self.total_height() - self.offset_of(last)).max(0.0);
        VisibleWindow {
            first,
            last_exclusive: last,
            top_spacer,
            bottom_spacer,
        }
    }
}

fn highest_pow2_le(n: usize) -> usize {
    if n == 0 {
        0
    } else {
        1usize << (usize::BITS - 1 - n.leading_zeros())
    }
}

fn sanitize_height(h: f32) -> f32 {
    if h.is_finite() && h >= MIN_BLOCK_HEIGHT {
        h
    } else {
        DEFAULT_BLOCK_HEIGHT
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VisibleWindow {
    pub first: usize,
    pub last_exclusive: usize,
    pub top_spacer: f32,
    pub bottom_spacer: f32,
}

impl VisibleWindow {
    #[allow(dead_code)]
    pub fn rendered_blocks(&self) -> usize {
        self.last_exclusive.saturating_sub(self.first)
    }
}

/// Per-leaf virtualizer state persisted across frames on the UI thread.
#[derive(Default)]
pub struct LeafVirtualState {
    pub model: Option<HeightModel>,
    pub viewport_h: f32,
    /// Last computed model offset of block `first` (used for anchor stability).
    pub last_frame_window: VisibleWindow,
}

thread_local! {
    static LEAF_VIRT: std::cell::RefCell<HashMap<String, LeafVirtualState>> =
        std::cell::RefCell::new(HashMap::new());
}

pub fn with_leaf_state<R>(leaf_id: &str, f: impl FnOnce(&mut LeafVirtualState) -> R) -> R {
    LEAF_VIRT.with(|m| {
        let mut map = m.borrow_mut();
        f(map.entry(leaf_id.to_string()).or_insert_with(|| LeafVirtualState {
            viewport_h: 800.0,
            ..LeafVirtualState::default()
        }))
    })
}

#[allow(dead_code)]
pub fn clear_leaf_state(leaf_id: &str) {
    LEAF_VIRT.with(|m| {
        m.borrow_mut().remove(leaf_id);
    });
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_sum_and_measured_correction() {
        let mut m = HeightModel::new(1000, 150.0);
        assert!((m.total_height() - 150_000.0).abs() < 0.01);
        for i in 0..1000 {
            assert!(m.record_measured(i, 100.0 + (i % 7) as f32 * 10.0, 1));
        }
        let expected: f32 = (0..1000).map(|i| 100.0 + (i % 7) as f32 * 10.0).sum();
        assert!((m.total_height() - expected).abs() < 0.05, "total={} expected={}", m.total_height(), expected);
        for k in [0usize, 1, 17, 500, 999] {
            let ps: f32 = (0..k).map(|i| 100.0 + (i % 7) as f32 * 10.0).sum();
            assert!((m.offset_of(k) - ps).abs() < 0.05);
        }
        assert!(m.record_measured(500, 100.0 + (500 % 7) as f32 * 10.0, 1) == false, "unchanged height no-op");
        assert!(m.record_measured(500, 600.0, 2));
        assert!((m.offset_of(1000) - (expected - (100.0 + (500 % 7) as f32 * 10.0) + 600.0)).abs() < 0.05);
    }

    #[test]
    fn index_at_offset_and_window_clamp() {
        let mut m = HeightModel::new(200, 100.0);
        for i in 0..200 {
            m.record_measured(i, 100.0, i as u64);
        }
        assert_eq!(m.index_at_offset(0.0), 0);
        assert_eq!(m.index_at_offset(99.0), 0);
        assert_eq!(m.index_at_offset(100.0), 1);
        assert_eq!(m.index_at_offset(1050.0), 10);
        assert_eq!(m.index_at_offset(999_999.0), 199);

        let w = m.visible_window(5000.0, 600.0, 300.0);
        assert_eq!(w.first, 47); // (5000-300)/100 = 47
        assert!(w.last_exclusive > w.first);
        assert!((w.top_spacer - m.offset_of(w.first)).abs() < 0.01);
        assert!((w.top_spacer + w.rendered_blocks() as f32 * 100.0 + w.bottom_spacer - m.total_height()).abs() < 0.5);

        let at_end = m.visible_window(1_000_000.0, 600.0, 300.0);
        assert_eq!(at_end.last_exclusive, 200);
        assert_eq!(at_end.bottom_spacer, 0.0);
        assert!(at_end.top_spacer > 15_000.0);

        let tail = m.tail_window(30);
        assert_eq!(tail.first, 170);
        assert_eq!(tail.last_exclusive, 200);
        assert_eq!(tail.bottom_spacer, 0.0);

        let empty = HeightModel::new(0, 100.0).visible_window(100.0, 600.0, 300.0);
        assert_eq!(empty, VisibleWindow::default());
    }

    #[test]
    fn ensure_len_grow_and_shrink_preserves_heights() {
        let mut m = HeightModel::new(50, 120.0);
        m.record_measured(10, 400.0, 7);
        m.ensure_len(200);
        assert!((m.height_of(10) - 400.0).abs() < 0.01);
        assert!((m.total_height() - (199.0 * 120.0 + 400.0)).abs() < 0.1);
        m.ensure_len(11);
        assert_eq!(m.len(), 11);
        assert!((m.total_height() - (10.0 * 120.0 + 400.0)).abs() < 0.1);
    }
}
