//! Shared pure helpers for long fixed-row-height lists and cached trace row models.
//!
//! Attached from `trace_panel.rs` via `#[path = "trace_list_virtual.rs"]` so concurrent
//! work on `src/components/mod.rs` is never touched.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::{point, px, ScrollHandle};

use super::TraceNode;
use crate::mock::Block;

/// Compute the `[start, end)` slice of fixed-height rows to instantiate.
/// `offset_px` is the scrolled distance from the top (non-negative, i.e. `-offset.y`).
/// Out-of-range offsets, zero/negative heights and empty lists never panic.
pub(crate) fn visible_range(
    offset_px: f32,
    viewport_h: f32,
    row_h: f32,
    total: usize,
    overscan: usize,
) -> (usize, usize) {
    if total == 0 || row_h <= 0.0 || !row_h.is_finite() || viewport_h <= 0.0 || !viewport_h.is_finite() {
        return (0, 0);
    }
    let safe_offset = if offset_px.is_finite() { offset_px.max(0.0) } else { 0.0 };
    let safe_vp = if viewport_h.is_finite() { viewport_h.max(0.0) } else { 0.0 };
    let first = ((safe_offset / row_h).floor() as usize).min(total);
    let span = ((safe_vp / row_h).ceil() as usize).saturating_add(1);
    let start = first.saturating_sub(overscan).min(total);
    let end = first
        .saturating_add(span)
        .saturating_add(overscan)
        .min(total);
    (start, end.max(start))
}

/// Clamp a `ScrollHandle`'s vertical offset to `[-max_scroll, 0]` and horizontal to 0.
pub(crate) fn clamp_scroll_to_content(sh: &ScrollHandle, total_h: f32, viewport_h: f32) {
    let total_h = if total_h.is_finite() { total_h.max(0.0) } else { 0.0 };
    let viewport_h = if viewport_h.is_finite() { viewport_h.max(0.0) } else { 0.0 };
    let max_scroll = (total_h - viewport_h).max(0.0);
    let cur_y = f32::from(sh.offset().y);
    if cur_y > 0.0 || cur_y < -max_scroll || !cur_y.is_finite() {
        let clamped_y = if cur_y.is_finite() { cur_y.clamp(-max_scroll, 0.0) } else { 0.0 };
        sh.set_offset(point(px(0.), px(clamped_y)));
    }
}

/// Keep a fixed-height row `index` visible inside `viewport_h` via `ScrollHandle` offset math.
#[allow(dead_code)]
pub(crate) fn ensure_row_visible(sh: &ScrollHandle, index: usize, viewport_h: f32, row_h: f32, total: usize) {
    if total == 0 || !row_h.is_finite() || row_h <= 0.0 || !viewport_h.is_finite() || viewport_h <= 0.0 {
        return;
    }
    let max_scroll = (total as f32 * row_h - viewport_h).max(0.0);
    let cur_y = f32::from(sh.offset().y);
    let cur_x = f32::from(sh.offset().x);
    let cur_top = if cur_y.is_finite() { (-cur_y).clamp(0.0, max_scroll) } else { 0.0 };
    let row_top = (index.min(total - 1) as f32) * row_h;
    let row_bot = row_top + row_h;
    let new_top = if row_top < cur_top || row_h >= viewport_h {
        row_top.min(max_scroll)
    } else if row_bot > cur_top + viewport_h {
        (row_bot - viewport_h).clamp(0.0, max_scroll)
    } else {
        cur_top
    };
    if !cur_y.is_finite() || !cur_x.is_finite() || (new_top - cur_top).abs() > 0.01 || cur_x.abs() > 0.01 {
        sh.set_offset(point(px(0.), px(-new_top)));
    }
}

fn block_payload_len(b: &Block) -> usize {
    match b {
        Block::UserText { text, time } => text.len() + time.len(),
        Block::Thinking { text } | Block::AssistantText { text } => text.len(),
        Block::AgentMessage { direction, peer_name, peer_role, label, body, delivery, time, .. } => {
            direction.len() + peer_name.len() + peer_role.len() + label.len() + body.len() + delivery.len() + time.len()
        }
        Block::Spawn { child_name, model, task, .. } => child_name.len() + model.len() + task.len(),
        Block::CodeCell { code, status, duration, stdout, result, stderr, internal_tools, persistent_vars } => {
            code.len() + status.len() + duration.len() + stdout.len() + result.len() + stderr.len()
                + internal_tools.iter().map(|(a, c)| a.len() + c.len()).sum::<usize>()
                + persistent_vars.iter().map(|s| s.len()).sum::<usize>()
        }
        Block::ImageCard { path, caption, dimensions } => path.len() + caption.len() + dimensions.len(),
        Block::DiffCard { file, lines, .. } => file.len() + lines.iter().map(|(c, l)| c.len_utf8() + l.len()).sum::<usize>(),
        Block::Refinement { summary, scope, edits, time } => {
            summary.len() + scope.len() + time.len() + edits.iter().map(|(a, k, t)| a.len() + k.len() + t.len()).sum::<usize>()
        }
        Block::ErrorCard { kind, title, message, detail, time } => {
            kind.len() + title.len() + message.len() + detail.len() + time.len()
        }
    }
}

/// Pre-built trace nodes plus per-node lowercased search text and mode-2 error flags.
/// Rebuilt only when the blocks fingerprint/lengths change; reused across selection,
/// collapse and scroll re-renders.
pub(crate) struct TraceRowCache {
    signature: u64,
    block_lens: Vec<usize>,
    nodes: Arc<Vec<TraceNode>>,
    haystacks: Vec<String>,
    has_stderr: Vec<bool>,
    kept_key: Option<(u8, String)>,
    kept_indices: Arc<Vec<usize>>,
    rows_key: Option<(u8, String, bool, HashSet<String>)>,
    rows: Arc<Vec<(usize, usize, bool)>>,
    pub(crate) node_builds: usize,
    pub(crate) filter_builds: usize,
    pub(crate) flatten_builds: usize,
}

impl TraceRowCache {
    pub(crate) fn new() -> Self {
        Self {
            signature: 0,
            block_lens: Vec::new(),
            nodes: Arc::new(Vec::new()),
            haystacks: Vec::new(),
            has_stderr: Vec::new(),
            kept_key: None,
            kept_indices: Arc::new(Vec::new()),
            rows_key: None,
            rows: Arc::new(Vec::new()),
            node_builds: 0,
            filter_builds: 0,
            flatten_builds: 0,
        }
    }

    fn ensure_nodes(&mut self, blocks: &[Block]) -> Arc<Vec<TraceNode>> {
        let sig = super::blocks_fingerprint(blocks);
        let lens: Vec<usize> = blocks.iter().map(block_payload_len).collect();
        if self.block_lens.len() == lens.len() && self.signature == sig && self.block_lens == lens {
            return self.nodes.clone();
        }
        let nodes = Arc::new(super::build_trace_nodes(blocks));
        let haystacks: Vec<String> = nodes.iter().map(|n| super::node_search_haystack(n, blocks)).collect();
        let has_stderr: Vec<bool> = nodes.iter().map(|n| super::node_has_stderr(n, blocks)).collect();
        self.signature = sig;
        self.block_lens = lens;
        self.nodes = nodes.clone();
        self.haystacks = haystacks;
        self.has_stderr = has_stderr;
        self.node_builds += 1;
        self.kept_key = None;
        self.rows_key = None;
        nodes
    }

    pub(crate) fn filtered_rows(
        &mut self,
        blocks: &[Block],
        mode: u8,
        query: &str,
        collapsed: &HashSet<String>,
        searching: bool,
    ) -> (Arc<Vec<TraceNode>>, Arc<Vec<usize>>, Arc<Vec<(usize, usize, bool)>>) {
        let all_nodes = self.ensure_nodes(blocks);
        let q_lower = query.trim().to_lowercase();
        let kept_key = (mode, q_lower.clone());
        if self.kept_key.as_ref() != Some(&kept_key) {
            self.kept_indices = Arc::new(filter_from_haystacks(
                &all_nodes,
                &self.haystacks,
                &self.has_stderr,
                mode,
                &q_lower,
            ));
            self.kept_key = Some(kept_key);
            self.filter_builds += 1;
            self.rows_key = None;
        }
        let rows_key = (mode, q_lower, searching, collapsed.clone());
        if self.rows_key.as_ref() != Some(&rows_key) {
            self.rows = Arc::new(super::visible_tree_rows_with_collapsed(
                &all_nodes,
                &self.kept_indices,
                collapsed,
                searching,
            ));
            self.rows_key = Some(rows_key);
            self.flatten_builds += 1;
        }
        (all_nodes, self.kept_indices.clone(), self.rows.clone())
    }
}

/// Equivalent to `filter_trace_indices` but consumes pre-lowercased haystacks.
fn filter_from_haystacks(
    all: &[TraceNode],
    haystacks: &[String],
    has_stderr: &[bool],
    mode: u8,
    q_lower: &str,
) -> Vec<usize> {
    if mode == 0 && q_lower.is_empty() {
        return (0..all.len()).collect();
    }
    let by_id: HashMap<&str, usize> = all.iter().enumerate().map(|(i, n)| (n.id.as_str(), i)).collect();
    let mut keep = vec![false; all.len()];
    for (i, n) in all.iter().enumerate() {
        let mode_ok = match mode {
            1 => n.kind == "python" || n.kind == "tool",
            2 => n.status == "error" || (n.internal_tool_idx.is_none() && has_stderr.get(i).copied().unwrap_or(false)),
            _ => true,
        };
        let q_ok = q_lower.is_empty() || haystacks.get(i).map(|h| h.contains(q_lower)).unwrap_or(false);
        if mode_ok && q_ok {
            keep[i] = true;
            let mut cur = n.parent_id.as_deref();
            let mut hops = 0usize;
            while let Some(pid) = cur {
                if hops >= all.len() {
                    break;
                }
                hops += 1;
                if let Some(&pos) = by_id.get(pid) {
                    keep[pos] = true;
                    cur = all[pos].parent_id.as_deref();
                } else {
                    break;
                }
            }
        }
    }
    (0..all.len()).filter(|&i| keep[i]).collect()
}

/// Pure fixed-row-height cached filter over lowercase haystacks (for session lists).
#[allow(dead_code)]
#[derive(Default)]
pub(crate) struct LoweredFilterCache {
    cache_key: Option<(u64, usize, String)>,
    pub(crate) indices: Arc<Vec<usize>>,
    pub(crate) compute_count: usize,
}

#[allow(dead_code)]
impl LoweredFilterCache {
    pub(crate) fn get(&mut self, haystacks: &[String], signature: u64, query: &str) -> Arc<Vec<usize>> {
        let key = (signature, haystacks.len(), query.trim().to_lowercase());
        if self.cache_key.as_ref() == Some(&key) {
            return self.indices.clone();
        }
        let q = &key.2;
        let out: Vec<usize> = if q.is_empty() {
            (0..haystacks.len()).collect()
        } else {
            haystacks
                .iter()
                .enumerate()
                .filter(|(_, h)| h.contains(q.as_str()))
                .map(|(i, _)| i)
                .collect()
        };
        self.indices = Arc::new(out);
        self.cache_key = Some(key);
        self.compute_count += 1;
        self.indices.clone()
    }
}

/// Wrap-around keyboard navigation for a filtered list of `total` items.
#[allow(dead_code)]
pub(crate) fn move_selection(cur: usize, delta: isize, total: usize) -> usize {
    if total == 0 {
        return 0;
    }
    let cur = cur.min(total - 1);
    if delta < 0 {
        let step = delta.unsigned_abs() % total;
        if cur >= step { cur - step } else { total - (step - cur) }
    } else {
        let step = (delta as usize) % total;
        let rem = total - cur;
        if step < rem { cur + step } else { step - rem }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_range_handles_zero_empty_and_past_end_without_panic() {
        assert_eq!(visible_range(0.0, 320.0, 32.0, 0, 12), (0, 0));
        assert_eq!(visible_range(100.0, 320.0, 0.0, 100, 12), (0, 0));
        assert_eq!(visible_range(0.0, -5.0, 32.0, 10, 12), (0, 0));
        assert_eq!(visible_range(f32::NAN, 320.0, 32.0, 10, 12), (0, 10));
        assert_eq!(visible_range(0.0, 320.0, f32::INFINITY, 10, 12), (0, 0));

        // At top: overscan above saturates at 0.
        let (s, e) = visible_range(0.0, 320.0, 32.0, 5000, 12);
        assert_eq!(s, 0);
        assert!(e >= 11 && e <= 32);
        assert!(e - s <= 40);

        // Huge offset past end clamps to total.
        let (s_h, e_h) = visible_range(1_000_000.0, 320.0, 32.0, 100, 12);
        assert!(s_h <= 100 && e_h == 100 && e_h >= s_h);

        // Bottom of list stays within bounds and never overlaps start.
        let (s, e) = visible_range(4999.0 * 32.0, 320.0, 32.0, 5000, 12);
        assert!(s <= 4999 && e == 5000);
        assert!(e - s <= 40);
    }

    #[test]
    fn move_selection_wraps_and_handles_empty() {
        assert_eq!(move_selection(0, -1, 0), 0);
        assert_eq!(move_selection(0, -1, 5), 4);
        assert_eq!(move_selection(4, 1, 5), 0);
        assert_eq!(move_selection(2, 1, 5), 3);
        assert_eq!(move_selection(99, 1, 5), 0);
        // Large negative jumps (e.g. PageUp on a short list) must wrap with exact modulo math.
        assert_eq!(move_selection(0, -10, 5), 0);
        assert_eq!(move_selection(0, -6, 5), 4);
        assert_eq!(move_selection(1, -12, 5), 4);
        assert_eq!(move_selection(2, 100, 5), 2);
        assert_eq!(move_selection(0, isize::MIN, 4), 0);
    }

    #[test]
    fn lowered_filter_cache_caches_by_query_and_signature() {
        let hay: Vec<String> = (0..3000)
            .map(|i| format!("session {} project-{}", i, i % 25).to_lowercase())
            .collect();
        let mut cache = LoweredFilterCache::default();
        let a = cache.get(&hay, 1, "session 12");
        assert_eq!(cache.compute_count, 1);
        let a2 = cache.get(&hay, 1, "session 12");
        assert_eq!(cache.compute_count, 1, "identical query must reuse cached result");
        assert!(Arc::ptr_eq(&a, &a2));
        for idx in a.iter() {
            assert!(hay[*idx].contains("session 12"));
        }
        let b = cache.get(&hay, 1, "session 99");
        assert_eq!(cache.compute_count, 2);
        assert!(!Arc::ptr_eq(&a, &b));
        let all = cache.get(&hay, 1, "");
        assert_eq!(all.len(), 3000);
        let all2 = cache.get(&hay, 1, "");
        assert_eq!(cache.compute_count, 3);
        assert!(Arc::ptr_eq(&all, &all2));
        let _ = cache.get(&hay, 2, "");
        assert_eq!(cache.compute_count, 4, "signature change invalidates cache");
        let shorter = hay[..10].to_vec();
        let res = cache.get(&shorter, 2, "");
        assert_eq!(res.len(), 10, "length change invalidates cache even with same signature");
    }
}
