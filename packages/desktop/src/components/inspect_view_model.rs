#![allow(dead_code)]
//! Pure Rust view-model primitives for the Inspect variable list.
//!
//! Design goals:
//! - Fixed column tracks: badge, size, preview and pin columns never move horizontally
//!   because of variable content, depth indentation, dirty dots or preview length.
//! - Per-row revision counters: unchanged variables keep their revision across polls,
//!   so callers can memoize or cache rendered rows and avoid whole-panel redraws.
//! - Virtual windowing: only visible rows plus overscan are materialized as widgets.
//! - Detail request gating: throttle and deduplicate `inspect.detail` requests, keep
//!   the last good detail revision while loading, and never blank the drawer on error.
//!
//! This module intentionally depends only on `std` so it can be unit-tested standalone.

use std::collections::{HashMap, HashSet};

// ---------------------------------------------------------------------------
// Fixed column layout
// ---------------------------------------------------------------------------

/// Column geometry configuration for variable rows.
///
/// Every track position is a pure function of `total_w` and this config. Content
/// strings (type names, previews, size hints) never influence column positions.
#[derive(Clone, Debug, PartialEq)]
pub struct FixedColumnLayout {
    /// Fixed expand/collapse icon column width (contains chevron and dirty dot overlay).
    pub chevron_w: f32,
    /// Fixed dirty-indicator slot width reserved on every row (0 to disable the slot).
    /// Because it is always reserved, showing or hiding a dirty dot never shifts columns.
    pub dirty_slot_w: f32,
    /// Fixed pin action column width (visibility can change on hover without width change).
    pub pin_w: f32,
    /// Fixed type badge container width. Text inside is centered/right-aligned in this box.
    pub badge_col_w: f32,
    /// Fixed size / structural summary column width (right-aligned, tabular numbers).
    pub size_col_w: f32,
    /// Minimum width of the value preview column.
    pub preview_col_min_w: f32,
    /// Preferred width of the value preview column at normal panel widths.
    pub preview_col_w: f32,
    /// Maximum width of the value preview column on very wide panels.
    pub preview_col_max_w: f32,
    /// Minimum width of the flexible variable-name track before preview shrinks.
    pub min_name_track_w: f32,
    /// Left padding of the row.
    pub left_pad_px: f32,
    /// Right padding of the row.
    pub right_pad_px: f32,
    /// Per-depth indent applied inside the name track only (never shifts right columns).
    pub depth_indent_px: f32,
    /// Horizontal gap between adjacent column tracks.
    pub col_gap_px: f32,
    /// Horizontal inner padding inside the type badge pill.
    pub badge_inner_pad_px: f32,
    /// Estimated monospace advance width per badge character (at 9.5px font size).
    pub badge_char_w_px: f32,
}

impl Default for FixedColumnLayout {
    fn default() -> Self {
        Self {
            chevron_w: 14.0,
            dirty_slot_w: 6.0,
            pin_w: 22.0,
            badge_col_w: 110.0,
            size_col_w: 76.0,
            preview_col_min_w: 120.0,
            preview_col_w: 168.0,
            preview_col_max_w: 240.0,
            min_name_track_w: 64.0,
            left_pad_px: 5.0,
            right_pad_px: 4.0,
            depth_indent_px: 12.0,
            col_gap_px: 6.0,
            badge_inner_pad_px: 6.0,
            badge_char_w_px: 5.8,
        }
    }
}

/// Resolved absolute track positions for one row width.
///
/// Coordinates are relative to the row left edge (`x = 0`).
/// Tracks left-to-right:
/// `[chevron][name_track (flexible)][badge][size][preview][pin]`
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowTracks {
    pub chevron_x: f32,
    pub chevron_w: f32,
    /// Left x of the name track (before depth indent).
    pub name_x: f32,
    pub name_track_w: f32,
    /// Left x of the fixed badge container. Identical on every row.
    pub badge_x: f32,
    pub badge_w: f32,
    /// Left x of the fixed size column. Identical on every row.
    pub size_x: f32,
    pub size_w: f32,
    /// Left x of the fixed preview track. Identical on every row.
    pub preview_x: f32,
    pub preview_w: f32,
    pub pin_x: f32,
    pub pin_w: f32,
}

impl FixedColumnLayout {
    pub fn for_row_width(total_w: f32) -> RowTracks {
        Self::default().tracks_for_width(total_w)
    }

    /// Resolve exact pixel tracks for `total_w`.
    ///
    /// Right-hand tracks are anchored to fixed offsets from the row right edge, so
    /// `badge_x`, `badge_x + badge_w`, `size_x`, `preview_x` and `pin_x` do not depend
    /// on row content. Narrow panels shrink the preview track first, then the name track.
    pub fn tracks_for_width(&self, total_w: f32) -> RowTracks {
        let total_w = if total_w.is_finite() {
            total_w.max(0.0)
        } else {
            0.0
        };
        let gap = self.col_gap_px.max(0.0);
        let chev_x = self.left_pad_px.max(0.0);
        let name_x = chev_x + self.chevron_w.max(0.0) + if self.chevron_w > 0.0 { gap } else { 0.0 };

        let pin_w = self.pin_w.max(0.0);
        let badge_w = self.badge_col_w.max(0.0);
        let size_w = self.size_col_w.max(0.0);
        let dirty_w = self.dirty_slot_w.max(0.0);
        // Dirty slot lives inside the chevron cluster before name_x: fold it into chevron area.
        let dirty_extra = if dirty_w > 0.0 { dirty_w + gap } else { 0.0 };
        let name_x = name_x + dirty_extra;

        // Number of right-hand column gaps (after name track): badge, size, preview, pin.
        let right_gaps = 4.0 * gap;
        let fixed_right_no_preview = self.right_pad_px.max(0.0)
            + pin_w
            + size_w
            + badge_w
            + right_gaps;

        let available_for_name_and_preview =
            (total_w - name_x - fixed_right_no_preview).max(0.0);

        // Desired preview width is a pure function of total_w, clamped to min/max.
        let desired_preview = self.preview_col_w.clamp(
            self.preview_col_min_w.max(0.0),
            self.preview_col_max_w.max(self.preview_col_min_w.max(0.0)),
        );
        let mut preview_w = desired_preview.min(available_for_name_and_preview);
        let mut name_track_w = (available_for_name_and_preview - preview_w).max(0.0);

        if name_track_w < self.min_name_track_w.max(0.0) {
            let deficit = self.min_name_track_w.max(0.0) - name_track_w;
            let shrink_preview = deficit.min(preview_w);
            preview_w -= shrink_preview;
            name_track_w += shrink_preview;
        }

        let badge_x = name_x + name_track_w + gap;
        let size_x = badge_x + badge_w + gap;
        let preview_x = size_x + size_w + gap;
        let pin_x = preview_x + preview_w + gap;

        RowTracks {
            chevron_x: chev_x,
            chevron_w: self.chevron_w.max(0.0),
            name_x,
            name_track_w,
            badge_x,
            badge_w,
            size_x,
            size_w,
            preview_x,
            preview_w,
            pin_x,
            pin_w,
        }
    }

    /// Left x of the variable name text at a given tree depth.
    /// Depth indentation moves only the name text inside `name_track_w`.
    pub fn name_text_x(&self, tracks: &RowTracks, depth: usize) -> f32 {
        tracks.name_x + (depth as f32) * self.depth_indent_px.max(0.0)
    }

    /// Available width for name text after depth indentation.
    pub fn name_text_max_w(&self, tracks: &RowTracks, depth: usize) -> f32 {
        (tracks.name_track_w - (depth as f32) * self.depth_indent_px.max(0.0)).max(0.0)
    }

    /// Format a type badge label to a deterministic maximum character budget.
    ///
    /// Truncated labels use `max_chars - 3` characters plus `...`, so a truncated label
    /// is NEVER wider than an untruncated label at the limit (fixing the 13-char input
    /// producing a 14-char label bug).
    pub fn format_badge_label(&self, type_name: &str) -> String {
        let max_chars = self.badge_max_chars();
        let trimmed = type_name.trim();
        let count = trimmed.chars().count();
        if count <= max_chars {
            return trimmed.to_string();
        }
        if max_chars <= 3 {
            return trimmed.chars().take(max_chars).collect();
        }
        let head: String = trimmed.chars().take(max_chars - 3).collect();
        format!("{}...", head)
    }

    /// Maximum number of characters that fit inside `badge_col_w`.
    pub fn badge_max_chars(&self) -> usize {
        let inner = (self.badge_col_w - 2.0 * self.badge_inner_pad_px).max(0.0);
        let adv = if self.badge_char_w_px.is_finite() && self.badge_char_w_px > 0.1 {
            self.badge_char_w_px
        } else {
            5.8
        };
        ((inner / adv).floor() as usize).max(4)
    }

    /// Truncate preview text to a display column budget that fits `preview_w`.
    pub fn truncate_preview(&self, preview: &str, preview_w: f32) -> String {
        // Monospace advance at 10px is roughly 6.0px.
        let budget = (preview_w.max(0.0) / 6.0).floor() as usize;
        let flat = preview.replace('\n', " ").replace('\r', " ");
        if flat.chars().count() <= budget {
            return flat;
        }
        if budget <= 3 {
            return flat.chars().take(budget).collect();
        }
        let head: String = flat.chars().take(budget - 3).collect();
        format!("{}...", head)
    }
}

// ---------------------------------------------------------------------------
// Per-row snapshot and namespace incremental diff model
// ---------------------------------------------------------------------------

/// Immutable view of one variable row with its own revision counter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VarRowSnapshot {
    pub name: String,
    pub type_name: String,
    pub preview: String,
    pub size_hint: String,
    pub revision: u64,
}

/// Configuration controlling when an incoming value counts as changed.
#[derive(Clone, Debug, PartialEq)]
pub struct NamespaceModelConfig {
    /// Relative threshold for numeric previews. Changes with relative delta strictly
    /// below this value are treated as identical (default `1e-9`).
    pub float_rel_threshold: f64,
    /// Optional absolute floor for numeric comparisons near zero (default `0.0`, pure relative).
    pub float_abs_floor: f64,
    /// When enabled, long previews (> `long_preview_chars`) keep the previous display
    /// text while they remain long, avoiding large repr churn in the row list.
    pub hold_long_previews: bool,
    /// Character length threshold for `hold_long_previews` (default 120, matches backend cap).
    pub long_preview_chars: usize,
}

impl Default for NamespaceModelConfig {
    fn default() -> Self {
        Self {
            float_rel_threshold: 1e-9,
            float_abs_floor: 0.0,
            hold_long_previews: false,
            long_preview_chars: 120,
        }
    }
}

/// Summary of a single `apply_snapshot` call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub added: usize,
    pub removed: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub structure_changed: bool,
    /// Sorted ascending post-merge indices of rows added or updated in this call.
    pub dirty_indices: Vec<usize>,
}

impl ApplySummary {
    /// True when no row revision bumped and no row was added or removed.
    pub fn is_noop(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.updated == 0 && !self.structure_changed
    }
}

/// Namespace list model keyed by variable name.
///
/// Existing rows keep their relative order (and their revision when content did not
/// meaningfully change). New rows are appended in incoming order. Rows missing from
/// an incoming snapshot are removed. `dirty_indices` are post-merge row indices.
#[derive(Clone, Debug, Default)]
pub struct NamespaceListModel {
    rows: Vec<VarRowSnapshot>,
    by_name: HashMap<String, usize>,
    generation: u64,
    dirty_indices: HashSet<usize>,
    config: NamespaceModelConfig,
}

impl NamespaceListModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: NamespaceModelConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub fn config(&self) -> &NamespaceModelConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: NamespaceModelConfig) {
        self.config = config;
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn rows(&self) -> &[VarRowSnapshot] {
        &self.rows
    }

    pub fn row(&self, idx: usize) -> Option<&VarRowSnapshot> {
        self.rows.get(idx)
    }

    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn row_revision(&self, idx: usize) -> u64 {
        self.rows.get(idx).map(|r| r.revision).unwrap_or(0)
    }

    pub fn row_revision_by_name(&self, name: &str) -> Option<u64> {
        self.index_of(name).map(|i| self.rows[i].revision)
    }

    pub fn is_dirty(&self, idx: usize) -> bool {
        self.dirty_indices.contains(&idx)
    }

    /// Drain the dirty set into a sorted vector of row indices.
    pub fn take_dirty_indices(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.dirty_indices.iter().copied().collect();
        v.sort_unstable();
        v
    }

    /// Consume and clear the dirty set, returning sorted indices.
    pub fn drain_dirty_indices(&mut self) -> Vec<usize> {
        let mut v: Vec<usize> = self.dirty_indices.drain().collect();
        v.sort_unstable();
        v
    }

    pub fn clear_dirty(&mut self) {
        self.dirty_indices.clear();
    }

    /// Incrementally merge a namespace snapshot. Tuple fields are
    /// `(name, type_name, preview, size_hint)`.
    pub fn apply_snapshot(
        &mut self,
        incoming: Vec<(String, String, String, String)>,
    ) -> ApplySummary {
        let config = self.config.clone();
        self.apply_with_config(incoming, &config)
    }

    pub fn apply_with_config(
        &mut self,
        incoming: Vec<(String, String, String, String)>,
        config: &NamespaceModelConfig,
    ) -> ApplySummary {
        // First occurrence wins for duplicate names, matching merge_root_vars.
        let mut dedup: Vec<(String, String, String, String)> = Vec::with_capacity(incoming.len());
        let mut incoming_seen: HashSet<&str> = HashSet::with_capacity(incoming.len());
        for item in &incoming {
            if incoming_seen.insert(item.0.as_str()) {
                dedup.push((item.0.clone(), item.1.clone(), item.2.clone(), item.3.clone()));
            }
        }
        let old_rows = std::mem::take(&mut self.rows);

        let old_len = old_rows.len();
        let mut next_rows: Vec<VarRowSnapshot> = Vec::with_capacity(dedup.len());
        let mut next_index_by_name: HashMap<String, usize> = HashMap::with_capacity(dedup.len());
        let mut dirty_set: HashSet<usize> = HashSet::new();
        let mut summary = ApplySummary::default();

        // Track which incoming names have been placed via old survivors vs appended.
        let mut placed_new: Vec<bool> = vec![false; dedup.len()];

        let pos_by_name: HashMap<&str, usize> = dedup
            .iter()
            .enumerate()
            .map(|(pos, d)| (d.0.as_str(), pos))
            .collect();
        // Pass 1: keep surviving old rows in their exact previous relative order.
        for old in &old_rows {
            if let Some(&pos) = pos_by_name.get(old.name.as_str()) {
                if !placed_new[pos] {
                    placed_new[pos] = true;
                    let d = &dedup[pos];
                    let new_preview = effective_preview(&old.preview, &d.2, config);
                    let new_size_hint = normalize_size_hint(&d.3);
                    let content_changed = old.type_name != d.1
                        || old.preview != new_preview
                        || old.size_hint != new_size_hint;
                    let mut rev = old.revision;
                    if content_changed {
                        rev = rev.saturating_add(1).max(1);
                        summary.updated += 1;
                    } else {
                        summary.unchanged += 1;
                    }
                    let idx = next_rows.len();
                    next_index_by_name.insert(old.name.clone(), idx);
                    next_rows.push(VarRowSnapshot {
                        name: d.0.clone(),
                        type_name: d.1.clone(),
                        preview: new_preview,
                        size_hint: new_size_hint,
                        revision: rev,
                    });
                    if content_changed {
                        dirty_set.insert(idx);
                    }
                }
            }
        }

        let survivors = next_rows.len();
        summary.removed = old_len - survivors;

        // Pass 2: append genuinely new names in incoming order.
        for (pos, d) in dedup.iter().enumerate() {
            if !placed_new[pos] {
                placed_new[pos] = true;
                summary.added += 1;
                let rev = 1u64;
                let idx = next_rows.len();
                next_index_by_name.insert(d.0.clone(), idx);
                next_rows.push(VarRowSnapshot {
                    name: d.0.clone(),
                    type_name: d.1.clone(),
                    preview: d.2.clone(),
                    size_hint: normalize_size_hint(&d.3),
                    revision: rev,
                });
                dirty_set.insert(idx);
            }
        }

        // Detect membership or order change (revision-independent structural signal).
        let mut old_survivor_order: Vec<&str> = Vec::with_capacity(survivors);
        for r in &old_rows {
            if next_index_by_name.contains_key(&r.name) {
                old_survivor_order.push(r.name.as_str());
            }
        }
        let new_survivor_order: Vec<&str> = next_rows[..survivors]
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        summary.structure_changed = summary.added > 0
            || summary.removed > 0
            || old_survivor_order != new_survivor_order;

        if summary.added > 0 || summary.removed > 0 || summary.updated > 0 {
            self.generation = self.generation.saturating_add(1);
        }
        self.dirty_indices = dirty_set;
        summary.dirty_indices = {
            let mut v: Vec<usize> = self.dirty_indices.iter().copied().collect();
            v.sort_unstable();
            v
        };

        self.rows = next_rows;
        self.by_name = next_index_by_name;
        summary
    }
}

fn normalize_size_hint(size_hint: &str) -> String {
    let s = size_hint.trim();
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        format!("{} items", s)
    } else {
        s.to_string()
    }
}

fn parse_finite_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() || t.starts_with('"') || t.starts_with('\'') {
        return None;
    }
    // Only accept plain decimal/scientific literals (optionally signed), no inf/nan words.
    let bytes = t.as_bytes();
    let start = if bytes[0] == b'-' || bytes[0] == b'+' { 1 } else { 0 };
    if start >= bytes.len() {
        return None;
    }
    if !bytes[start].is_ascii_digit() {
        return None;
    }
    match t.parse::<f64>() {
        Ok(v) if v.is_finite() => Some(v),
        _ => None,
    }
}

fn numbers_equal(a: f64, b: f64, rel: f64, abs_floor: f64) -> bool {
    if a == b {
        return true;
    }
    let diff = (a - b).abs();
    let scale = a.abs().max(b.abs());
    diff <= abs_floor.max(0.0) || diff < rel.max(0.0) * scale
}

fn effective_preview(old_preview: &str, incoming_preview: &str, cfg: &NamespaceModelConfig) -> String {
    if old_preview == incoming_preview {
        return old_preview.to_string();
    }
    if let (Some(a), Some(b)) = (parse_finite_number(old_preview), parse_finite_number(incoming_preview)) {
        if numbers_equal(a, b, cfg.float_rel_threshold, cfg.float_abs_floor) {
            return old_preview.to_string();
        }
    }
    if cfg.hold_long_previews {
        let old_len = old_preview.chars().count();
        let new_len = incoming_preview.chars().count();
        if old_len > cfg.long_preview_chars && new_len > cfg.long_preview_chars {
            return old_preview.to_string();
        }
    }
    incoming_preview.to_string()
}

// ---------------------------------------------------------------------------
// Virtual windowing
// ---------------------------------------------------------------------------

/// Slice of rows to materialize for a given scroll position, plus spacer heights
/// that preserve the full scrollbar geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VirtualWindow {
    pub start_idx: usize,
    /// Exclusive end index.
    pub end_idx: usize,
    pub top_spacer_px: f32,
    pub bottom_spacer_px: f32,
    pub total_height_px: f32,
}

impl VirtualWindow {
    pub fn rendered_count(&self) -> usize {
        self.end_idx.saturating_sub(self.start_idx)
    }

    /// Map a pointer click to a rendered row index.
    ///
    /// - `click_y_px`: pointer y position inside the scroll viewport (0 at viewport top).
    /// - `item_height_px`: uniform row height in pixels.
    /// - `row_offset_in_list`: current scroll offset of the list content (i.e. the content
    ///   y coordinate of the top of the viewport).
    ///
    /// Returns `Some(idx)` only when the click lands inside the rendered window
    /// `[start_idx, end_idx)`, so spacer clicks never select phantom rows.
    pub fn index_for_offset(
        &self,
        click_y_px: f32,
        item_height_px: f32,
        row_offset_in_list: f32,
    ) -> Option<usize> {
        if !item_height_px.is_finite() || item_height_px <= 0.0 {
            return None;
        }
        if !click_y_px.is_finite() || !row_offset_in_list.is_finite() {
            return None;
        }
        let content_y = click_y_px + row_offset_in_list;
        if content_y < 0.0 {
            return None;
        }
        let idx = (content_y / item_height_px).floor() as usize;
        if idx >= self.start_idx && idx < self.end_idx {
            Some(idx)
        } else {
            None
        }
    }

    /// Map a global content y coordinate (0 at top of entire list) to a row index,
    /// valid for any row in the full list, not just the rendered window.
    pub fn global_index_at_content_y(&self, content_y_px: f32, item_height_px: f32) -> Option<usize> {
        if !item_height_px.is_finite() || item_height_px <= 0.0 || !content_y_px.is_finite() {
            return None;
        }
        if content_y_px < 0.0 || content_y_px >= self.total_height_px {
            return None;
        }
        let idx = (content_y_px / item_height_px).floor() as usize;
        let total = (self.total_height_px / item_height_px).round() as usize;
        if idx < total {
            Some(idx)
        } else {
            None
        }
    }
}

/// Compute which rows to render for the current viewport and scroll offset.
///
/// Rendered count is bounded by `ceil(viewport_height_px / item_height_px) + 1 + 2 * overscan_rows`.
/// Spacer heights sum with rendered row heights to `total_height_px`.
pub fn compute_virtual_window(
    total_items: usize,
    item_height_px: f32,
    viewport_height_px: f32,
    scroll_offset_top_px: f32,
    overscan_rows: usize,
) -> VirtualWindow {
    if total_items == 0 || !item_height_px.is_finite() || item_height_px <= 0.0 {
        return VirtualWindow {
            start_idx: 0,
            end_idx: 0,
            top_spacer_px: 0.0,
            bottom_spacer_px: 0.0,
            total_height_px: 0.0,
        };
    }
    let total_height_px = total_items as f32 * item_height_px;
    let vh = if viewport_height_px.is_finite() {
        viewport_height_px.max(0.0)
    } else {
        0.0
    };
    let max_scroll = (total_height_px - vh).max(0.0);
    let offset = if scroll_offset_top_px.is_finite() {
        scroll_offset_top_px.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let first_visible = ((offset / item_height_px).floor() as usize).min(total_items - 1);
    let visible_count = ((vh / item_height_px).ceil() as usize).saturating_add(1);

    let start_idx = first_visible.saturating_sub(overscan_rows).min(total_items);
    let end_idx = first_visible
        .saturating_add(visible_count)
        .saturating_add(overscan_rows)
        .min(total_items)
        .max(start_idx);

    let top_spacer_px = start_idx as f32 * item_height_px;
    let bottom_spacer_px = (total_items - end_idx) as f32 * item_height_px;

    VirtualWindow {
        start_idx,
        end_idx,
        top_spacer_px,
        bottom_spacer_px,
        total_height_px,
    }
}

// ---------------------------------------------------------------------------
// Detail request gate (throttle + dedup + stale-response guard + keep-last-good)
// ---------------------------------------------------------------------------

/// Deterministic 64-bit FNV-1a content fingerprint helper for detail payloads.
pub fn fingerprint_bytes(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn fingerprint_str(s: &str) -> u64 {
    fingerprint_bytes(s.as_bytes())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailGateConfig {
    /// Minimum spacing between two sent detail requests for the current selection.
    pub min_interval_ms: u64,
}

impl Default for DetailGateConfig {
    fn default() -> Self {
        Self {
            min_interval_ms: 1000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailRequest {
    pub request_id: u64,
    pub path: String,
    pub fingerprint: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailRequestDecision {
    /// Issue the RPC now with the given request tag/id.
    Send(DetailRequest),
    /// Identical to last good content or already in flight; do not send.
    Duplicate,
    /// Within the throttle interval; stored as pending. Call `tick(now_ms)` to flush.
    Throttled,
    /// Empty or unchanged selection with nothing new to fetch.
    Skipped,
}

#[derive(Clone, Debug)]
struct InFlight {
    req: DetailRequest,
    sent_at_ms: u64,
}

/// Pure state machine for `inspect.detail` requests.
///
/// - Time is supplied explicitly in milliseconds (`now_ms`) for deterministic tests.
/// - `last_good_revision` advances ONLY on a successful response that matches the
///   current selected path and a newer in-flight request id, and whose fingerprint
///   differs from the previously displayed detail.
/// - Errors and stale responses never clear or bump `last_good_revision`.
pub struct DetailRequestGate {
    config: DetailGateConfig,
    selected_path: Option<String>,
    in_flight: Option<InFlight>,
    pending: Option<DetailRequest>,
    last_sent_at_ms: Option<u64>,
    next_request_id: u64,
    latest_issued_id: u64,
    last_good_path: Option<String>,
    last_good_fingerprint: u64,
    last_good_revision: u64,
    last_good_at_ms: Option<u64>,
}

impl Default for DetailRequestGate {
    fn default() -> Self {
        Self::new(DetailGateConfig::default())
    }
}

impl DetailRequestGate {
    pub fn new(config: DetailGateConfig) -> Self {
        Self {
            config,
            selected_path: None,
            in_flight: None,
            pending: None,
            last_sent_at_ms: None,
            next_request_id: 1,
            latest_issued_id: 0,
            last_good_path: None,
            last_good_fingerprint: 0,
            last_good_revision: 0,
            last_good_at_ms: None,
        }
    }

    pub fn selected_path(&self) -> Option<&str> {
        self.selected_path.as_deref()
    }

    pub fn last_good_revision(&self) -> u64 {
        self.last_good_revision
    }

    pub fn last_good_path(&self) -> Option<&str> {
        self.last_good_path.as_deref()
    }

    pub fn last_good_fingerprint(&self) -> u64 {
        self.last_good_fingerprint
    }

    pub fn is_loading(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Milliseconds since the in-flight request was sent, if any.
    pub fn in_flight_elapsed_ms(&self, now_ms: u64) -> Option<u64> {
        self.in_flight
            .as_ref()
            .map(|inf| now_ms.saturating_sub(inf.sent_at_ms))
    }

    /// Whether the current selection already has a good detail snapshot available
    /// (drawer must keep rendering it instead of clearing to an empty placeholder).
    pub fn has_last_good_for_selection(&self) -> bool {
        match (&self.selected_path, &self.last_good_path) {
            (Some(sel), Some(good)) => sel == good,
            _ => false,
        }
    }

    /// Always false: callers should retain previous detail layout during loads/switches.
    pub fn should_clear_detail_layout(&self) -> bool {
        false
    }

    /// Update the selected variable path. Selecting a new path immediately requests
    /// fresh detail (bypassing throttle for the new path, but still deduplicating an
    /// identical in-flight request for that exact path and fingerprint).
    pub fn select_path(
        &mut self,
        path: Option<&str>,
        content_fingerprint: u64,
        now_ms: u64,
    ) -> DetailRequestDecision {
        let clean = path.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let changed = clean != self.selected_path;
        self.selected_path = clean;
        if !changed {
            return DetailRequestDecision::Skipped;
        }
        // Switching selection invalidates queued pending requests for old path.
        self.pending = None;
        match &self.selected_path {
            None => DetailRequestDecision::Skipped,
            Some(p) => {
                // Already have good detail for this path and no row change: still refresh once.
                self.request_for_selected(p.clone(), content_fingerprint, now_ms, true)
            }
        }
    }

    /// Request detail for the currently selected path with the latest row fingerprint.
    pub fn request_selected(
        &mut self,
        content_fingerprint: u64,
        now_ms: u64,
        force: bool,
    ) -> DetailRequestDecision {
        match self.selected_path.clone() {
            Some(p) => self.request_for_selected(p, content_fingerprint, now_ms, force),
            None => DetailRequestDecision::Skipped,
        }
    }

    fn request_for_selected(
        &mut self,
        path: String,
        fingerprint: u64,
        now_ms: u64,
        bypass_throttle: bool,
    ) -> DetailRequestDecision {
        if self.selected_path.as_deref() != Some(path.as_str()) {
            return DetailRequestDecision::Skipped;
        }
        if let Some(inf) = &self.in_flight {
            if inf.req.path == path && inf.req.fingerprint == fingerprint {
                return DetailRequestDecision::Duplicate;
            }
        }
        if self.last_good_path.as_deref() == Some(path.as_str())
            && self.last_good_fingerprint == fingerprint
            && self.in_flight.is_none()
        {
            return DetailRequestDecision::Duplicate;
        }

        let throttled = !bypass_throttle
            && self
                .last_sent_at_ms
                .map(|t| now_ms.saturating_sub(t) < self.config.min_interval_ms)
                .unwrap_or(false);

        let req = DetailRequest {
            request_id: self.next_request_id,
            path,
            fingerprint,
        };
        self.next_request_id = self.next_request_id.saturating_add(1);

        if throttled {
            self.pending = Some(req);
            return DetailRequestDecision::Throttled;
        }
        self.dispatch_at(req, now_ms)
    }

    fn dispatch_at(&mut self, req: DetailRequest, now_ms: u64) -> DetailRequestDecision {
        self.last_sent_at_ms = Some(now_ms);
        self.latest_issued_id = self.latest_issued_id.max(req.request_id);
        self.in_flight = Some(InFlight {
            req: req.clone(),
            sent_at_ms: now_ms,
        });
        DetailRequestDecision::Send(req)
    }

    /// Flush a throttled pending request once the throttle interval has elapsed.
    pub fn tick(&mut self, now_ms: u64) -> Option<DetailRequest> {
        let due = self
            .last_sent_at_ms
            .map(|t| now_ms.saturating_sub(t) >= self.config.min_interval_ms)
            .unwrap_or(true);
        if !due {
            return None;
        }
        let pending = self.pending.take()?;
        if self.selected_path.as_deref() != Some(pending.path.as_str()) {
            return None;
        }
        match self.dispatch_at(pending.clone(), now_ms) {
            DetailRequestDecision::Send(r) => Some(r),
            _ => None,
        }
    }

    /// Handle a successful detail response. Returns `true` only when the visible
    /// detail content revision advanced and the caller should apply new detail data.
    pub fn on_success(
        &mut self,
        request_id: u64,
        path: &str,
        content_fingerprint: u64,
        now_ms: u64,
    ) -> bool {
        let matches_inflight = self
            .in_flight
            .as_ref()
            .map(|inf| inf.req.request_id == request_id)
            .unwrap_or(false);
        if !matches_inflight {
            // Stale or superseded response: ignore completely.
            return false;
        }
        self.in_flight = None;

        // Never let a late response for an old selection overwrite current detail.
        if self.selected_path.as_deref() != Some(path) {
            return false;
        }

        if self.last_good_path.as_deref() == Some(path)
            && self.last_good_fingerprint == content_fingerprint
        {
            self.last_good_at_ms = Some(now_ms);
            return false;
        }

        self.last_good_path = Some(path.to_string());
        self.last_good_fingerprint = content_fingerprint;
        self.last_good_revision = self.last_good_revision.saturating_add(1).max(1);
        self.last_good_at_ms = Some(now_ms);
        true
    }

    /// Handle a failed detail response. Clears any matching in-flight slot, preserves
    /// the last good detail, and returns `false` (revision never advances on error).
    pub fn on_error(&mut self, request_id: u64) -> bool {
        let matches_inflight = self
            .in_flight
            .as_ref()
            .map(|inf| inf.req.request_id == request_id)
            .unwrap_or(false);
        if matches_inflight {
            self.in_flight = None;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_columns_align_across_different_types_and_previews() {
        let layout = FixedColumnLayout::default();
        for &total_w in &[280.0_f32, 360.0, 480.0, 720.0, 1200.0] {
            let tracks = layout.tracks_for_width(total_w);
            assert!((tracks.badge_w - 110.0).abs() < 1e-4);
            // Reference positions from a short row.
            let badge_right = tracks.badge_x + tracks.badge_w;
            // Every track must be monotonically ordered with no overlaps.
            assert!(tracks.chevron_x >= 0.0);
            assert!(tracks.name_x >= tracks.chevron_x + tracks.chevron_w);
            assert!(tracks.badge_x >= tracks.name_x + tracks.name_track_w);
            assert!(tracks.size_x >= tracks.badge_x + tracks.badge_w);
            assert!(tracks.preview_x >= tracks.size_x + tracks.size_w);
            assert!(tracks.pin_x >= tracks.preview_x + tracks.preview_w);
            assert!(tracks.pin_x + tracks.pin_w <= total_w + 1e-3);

            // Simulate labels of wildly different lengths; badge box never changes.
            for ty in ["dict", "bytes", "str", "rlm.bash.BashResult", "pandas.core.frame.DataFrame"] {
                let label = layout.format_badge_label(ty);
                assert!(label.chars().count() <= layout.badge_max_chars());
                let tracks2 = layout.tracks_for_width(total_w);
                assert_eq!(tracks2.badge_x, tracks.badge_x);
                assert_eq!(tracks2.badge_x + tracks2.badge_w, badge_right);
            }

            // Depth indentation must not shift right columns.
            let _name_x_d5 = layout.name_text_x(&tracks, 5);
            let _name_w_d5 = layout.name_text_max_w(&tracks, 5);
            let tracks_d5 = layout.tracks_for_width(total_w);
            assert_eq!(tracks_d5.badge_x, tracks.badge_x);
            assert_eq!(tracks_d5.preview_x, tracks.preview_x);
            assert_eq!(tracks_d5.size_x, tracks.size_x);
            assert_eq!(tracks_d5.pin_x, tracks.pin_x);
        }
    }

    #[test]
    fn badge_truncation_is_bounded_and_never_wider_than_limit() {
        let layout = FixedColumnLayout::default();
        let max_chars = layout.badge_max_chars();
        let short = layout.format_badge_label("str");
        let long = layout.format_badge_label("rlm.bash.BashResult");
        assert_eq!(short, "str");
        assert!(long.chars().count() <= max_chars);
        assert!(long.ends_with("..."));

        // Explicit limit edge: string of max_chars + 1 chars truncates to <= max_chars.
        let edge: String = "x".repeat(max_chars + 1);
        let edge_out = layout.format_badge_label(&edge);
        assert!(edge_out.chars().count() <= max_chars);
        // String exactly at max_chars stays intact and is never longer than truncated output.
        let exact: String = "y".repeat(max_chars);
        let exact_out = layout.format_badge_label(&exact);
        assert_eq!(exact_out.chars().count(), max_chars);
        assert!(edge_out.chars().count() <= exact_out.chars().count());
    }

    #[test]
    fn narrow_width_keeps_columns_ordered() {
        let layout = FixedColumnLayout::default();
        for &w in &[100.0_f32, 180.0, 220.0, 260.0] {
            let t = layout.tracks_for_width(w);
            assert!(t.badge_x >= t.name_x);
            assert!(t.badge_x + t.badge_w <= t.size_x + 1e-4);
            assert!(t.preview_w >= 0.0);
        }
    }

    #[test]
    fn hundred_polls_without_change_never_bump_revision() {
        let mut model = NamespaceListModel::new();
        let first: Vec<_> = (0..278)
            .map(|i| {
                (
                    format!("var_{}", i),
                    if i % 2 == 0 { "dict" } else { "str" }.to_string(),
                    format!("value-{}", i),
                    "12 items".to_string(),
                )
            })
            .collect();
        let s0 = model.apply_snapshot(first.clone());
        assert_eq!(s0.added, 278);
        assert_eq!(s0.structure_changed, true);
        model.clear_dirty();

        let gen_after_first = model.generation();
        for _ in 0..100 {
            let mut shuffled_dup = first.clone();
            // Duplicate entries and same values in different order must not cause churn.
            shuffled_dup.reverse();
            shuffled_dup.push(first[0].clone());
            let s = model.apply_snapshot(shuffled_dup);
            assert!(s.is_noop(), "unexpected change: {:?}", s);
            assert_eq!(s.updated, 0);
            assert_eq!(s.dirty_indices.len(), 0);
            assert_eq!(model.take_dirty_indices().len(), 0);
            for i in 0..278 {
                assert_eq!(model.row_revision(i), 1);
            }
            assert_eq!(model.generation(), gen_after_first);
        }
    }

    #[test]
    fn only_changed_row_bumps_revision_and_keeps_stable_order() {
        let mut model = NamespaceListModel::new();
        let base = vec![
            ("b".to_string(), "int".into(), "1".into(), "".into()),
            ("a".to_string(), "float".into(), "0.0004666000001".into(), "".into()),
            ("c".to_string(), "dict".into(), "49122 items".into(), "49122".into()),
        ];
        model.apply_snapshot(base.clone());
        model.clear_dirty();

        let mut next = base.clone();
        next[0].2 = "2".into(); // change `b` preview only
        // Put incoming in different order: existing row positions must stay stable.
        next.swap(0, 2);
        let s = model.apply_snapshot(next);
        assert_eq!(s.updated, 1);
        assert_eq!(s.unchanged, 2);
        assert_eq!(model.rows()[0].name, "b");
        assert_eq!(model.rows()[1].name, "a");
        assert_eq!(model.rows()[2].name, "c");
        assert_eq!(model.row_revision_by_name("b"), Some(2));
        assert_eq!(model.row_revision_by_name("a"), Some(1));
        assert_eq!(model.row_revision_by_name("c"), Some(1));
        assert_eq!(model.take_dirty_indices(), vec![0]);

        // Removing a row produces valid post-merge dirty indices.
        let remaining = vec![
            ("b".to_string(), "int".into(), "2".into(), "".into()),
            ("c".to_string(), "dict".into(), "49122 items".into(), "49122 items".into()),
        ];
        let s2 = model.apply_snapshot(remaining);
        assert_eq!(s2.removed, 1);
        assert_eq!(s2.updated, 0); // `c` size "49122" normalized to "49122 items" initially!
        assert_eq!(model.rows().len(), 2);
        assert!(s2.dirty_indices.iter().all(|&i| i < model.len()));
    }

    #[test]
    fn float_tail_jitter_is_filtered_by_relative_threshold() {
        let mut model = NamespaceListModel::new();
        model.apply_snapshot(vec![(
            "t_chud".to_string(),
            "float".into(),
            "0.00046660000043630134".into(),
            "".into(),
        )]);
        model.clear_dirty();

        // Simulate 100 polls with tiny tail fluctuations (< 1e-9 relative).
        for k in 0..100 {
            let val = 0.00046660000043630134_f64 + (k as f64) * 1e-19;
            let s = model.apply_snapshot(vec![(
                "t_chud".to_string(),
                "float".into(),
                format!("{:.20}", val),
                "".into(),
            )]);
            assert!(s.is_noop(), "float tail jitter leaked at poll {}: {:?}", k, s);
            assert_eq!(model.row_revision(0), 1);
            assert_eq!(model.row(0).unwrap().preview, "0.00046660000043630134");
        }

        // A real relative change above 1e-9 must pass through.
        let s_real = model.apply_snapshot(vec![(
            "t_chud".to_string(),
            "float".into(),
            "0.000466601".into(),
            "".into(),
        )]);
        assert_eq!(s_real.updated, 1);
        assert_eq!(model.row_revision(0), 2);

        // Quoted numeric strings are strings, not floats; exact compare applies.
        let mut m2 = NamespaceListModel::new();
        m2.apply_snapshot(vec![("s".into(), "str".into(), "\"1000000000\"".into(), "".into())]);
        let s2 = m2.apply_snapshot(vec![("s".into(), "str".into(), "\"1000000000.1\"".into(), "".into())]);
        assert_eq!(s2.updated, 1);
    }

    #[test]
    fn long_preview_hold_option_keeps_previous_display() {
        let cfg = NamespaceModelConfig {
            hold_long_previews: true,
            long_preview_chars: 120,
            ..NamespaceModelConfig::default()
        };
        let mut model = NamespaceListModel::with_config(cfg);
        let long_a = format!("\"{}\"", "a".repeat(150));
        let long_b = format!("\"{}\"", "b".repeat(150));
        model.apply_snapshot(vec![("s".into(), "str".into(), long_a.clone(), "".into())]);
        let s = model.apply_snapshot(vec![("s".into(), "str".into(), long_b, "".into())]);
        assert!(s.is_noop());
        assert_eq!(model.row(0).unwrap().preview, long_a);
    }

    #[test]
    fn virtual_window_bounds_and_spacers_for_10000_rows() {
        let total = 10_000usize;
        let ih = 25.0_f32;
        let vh = 500.0_f32;
        let overscan = 12usize;
        let step = 37.0_f32;
        let mut offset = 0.0_f32;
        let max_off = total as f32 * ih - vh;
        let mut offsets = vec![0.0_f32, max_off, max_off - 1.0, max_off / 2.0, -50.0, max_off + 500.0];
        while offset <= max_off + step {
            offsets.push(offset);
            offset += step;
        }
        for off in offsets {
            let w = compute_virtual_window(total, ih, vh, off, overscan);
            assert!(w.start_idx <= w.end_idx);
            assert!(w.end_idx <= total);
            let max_render = (vh / ih).ceil() as usize + 1 + 2 * overscan;
            assert!(
                w.rendered_count() <= max_render,
                "rendered {} > bound {} at offset {}",
                w.rendered_count(),
                max_render,
                off
            );
            // 10000 rows renders at most ~45 divs instead of 10000.
            assert!(w.rendered_count() < 50);
            let sum_h = w.top_spacer_px
                + w.rendered_count() as f32 * ih
                + w.bottom_spacer_px;
            assert!((sum_h - w.total_height_px).abs() < 1e-2);
        }

        let top = compute_virtual_window(total, ih, vh, 0.0, overscan);
        assert_eq!(top.start_idx, 0);
        assert_eq!(top.top_spacer_px, 0.0);
        assert!(top.end_idx > 0);

        let bottom = compute_virtual_window(total, ih, vh, max_off, overscan);
        assert_eq!(bottom.end_idx, total);
        assert_eq!(bottom.bottom_spacer_px, 0.0);

        // Click mapping inside rendered window and across full content.
        let mid = compute_virtual_window(total, ih, vh, 50_000.0, overscan);
        let first_row_center_content_y = mid.top_spacer_px + ih * 0.5;
        // Click 2.5 rows below the top of the current rendered window, with viewport scrolled to 50_000.
        let scroll_off = 50_000.0_f32;
        let click_y = ((mid.start_idx as f32 + 2.5) * ih) - scroll_off;
        assert_eq!(
            mid.index_for_offset(click_y, ih, scroll_off),
            Some(mid.start_idx + 2)
        );
        // Click in the top spacer region (above first_visible) returns None if outside window, or in window if inside overscan.
        assert!(mid.index_for_offset(0.0, ih, 0.0).is_none());
        assert_eq!(
            mid.global_index_at_content_y(first_row_center_content_y, ih),
            Some(mid.start_idx)
        );
        assert_eq!(mid.global_index_at_content_y(-1.0, ih), None);
        assert_eq!(mid.global_index_at_content_y(total as f32 * ih + 1.0, ih), None);

        // Empty list edge cases.
        let empty = compute_virtual_window(0, ih, vh, 0.0, overscan);
        assert_eq!(empty.rendered_count(), 0);
        assert_eq!(empty.total_height_px, 0.0);
        assert_eq!(empty.index_for_offset(10.0, ih, 0.0), None);
    }

    #[test]
    fn detail_gate_throttles_dedups_and_keeps_last_good() {
        let mut gate = DetailRequestGate::new(DetailGateConfig { min_interval_ms: 1000 });

        // Initial selection triggers immediate send (bypass throttle on path switch).
        let d1 = gate.select_path(Some("t_chud"), 111, 0);
        let r1 = match d1 {
            DetailRequestDecision::Send(r) => r,
            other => panic!("expected send, got {:?}", other),
        };
        assert!(gate.is_loading());
        assert_eq!(gate.last_good_revision(), 0);

        // Success advances revision once.
        assert!(gate.on_success(r1.request_id, "t_chud", 111, 50));
        assert_eq!(gate.last_good_revision(), 1);
        assert!(gate.has_last_good_for_selection());
        assert!(!gate.should_clear_detail_layout());

        // Identical fingerprint is deduplicated and does not bump revision.
        assert_eq!(gate.request_selected(111, 200, false), DetailRequestDecision::Duplicate);
        assert!(!gate.on_success(r1.request_id, "t_chud", 111, 200));
        assert_eq!(gate.last_good_revision(), 1);

        // Changed fingerprint within throttle window is queued, last good stays visible.
        assert_eq!(gate.request_selected(222, 300, false), DetailRequestDecision::Throttled);
        assert_eq!(gate.tick(500), None); // only 500ms elapsed since send at 0
        let flushed = gate.tick(1000).expect("should flush at 1000ms");
        assert_eq!(flushed.fingerprint, 222);
        assert_eq!(gate.last_good_revision(), 1); // unchanged while loading!

        // Error response preserves last good detail and revision.
        assert!(!gate.on_error(flushed.request_id));
        assert_eq!(gate.last_good_revision(), 1);
        assert_eq!(gate.last_good_fingerprint(), 111);
        assert!(gate.has_last_good_for_selection());

        // Switching selection: late response for old path is rejected.
        let d2 = gate.select_path(Some("other"), 333, 1200);
        let r2 = match d2 {
            DetailRequestDecision::Send(r) => r,
            other => panic!("expected send on selection change, got {:?}", other),
        };
        assert_eq!(gate.selected_path(), Some("other"));

        // Force a stale response from an older request id for old path:
        assert!(!gate.on_success(r1.request_id, "t_chud", 999, 1300));
        assert_eq!(gate.last_good_fingerprint(), 111); // unchanged

        // Success for current selection updates last_good and revision.
        assert!(gate.on_success(r2.request_id, "other", 333, 1400));
        assert_eq!(gate.last_good_revision(), 2);
        assert_eq!(gate.last_good_path(), Some("other"));

        // Current response for `other` with wrong path payload cannot clobber.
        let d3 = gate.request_selected(444, 2300, true);
        let r3 = match d3 {
            DetailRequestDecision::Send(r) => r,
            other => panic!("expected send, got {:?}", other),
        };
        assert!(!gate.on_success(r3.request_id, "t_chud", 444, 2350));
        assert_eq!(gate.last_good_path(), Some("other"));
        assert_eq!(gate.last_good_fingerprint(), 333);
        assert_eq!(gate.last_good_revision(), 2);
    }
}
