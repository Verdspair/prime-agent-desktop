//! Pure geometry for PaneDock: screen-space rectangles, split bars, drop zones and exact drop preview.
//! All coordinates are absolute window coordinates (the same coordinate space as `MouseEvent.position`).

use super::tree::{
    reduce, split_id_of, Direction, DropEdge, LeafId, Node, PaneCommand, RatioBounds, Side, SplitId,
};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point2 {
    pub x: f32,
    pub y: f32,
}

impl Point2 {
    pub const fn new(x: f32, y: f32) -> Self { Self { x, y } }

    pub fn distance(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }

    pub fn manhattan(self, other: Self) -> f32 {
        (self.x - other.x).abs() + (self.y - other.y).abs()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self { Self { x, y, w, h } }
    pub fn right(&self) -> f32 { self.x + self.w.max(0.0) }
    pub fn bottom(&self) -> f32 { self.y + self.h.max(0.0) }
    pub fn contains(&self, p: Point2) -> bool {
        p.x >= self.x && p.x <= self.right() && p.y >= self.y && p.y <= self.bottom()
    }
    pub fn center(&self) -> Point2 { Point2::new(self.x + self.w * 0.5, self.y + self.h * 0.5) }
    pub fn is_degenerate(&self) -> bool { self.w <= 0.5 || self.h <= 0.5 }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LeafRectInfo {
    pub id: LeafId,
    pub bounds: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SplitBarInfo {
    pub split_id: SplitId,
    pub direction: Direction,
    pub ratio: f32,
    /// Full splitter hit rectangle (gap_px wide). In window coordinates.
    pub bar_bounds: Rect,
    /// Inner child span on the split's main axis (`L = root_axis_len - splitter_gap_px`).
    /// Moving the divider by `dx` changes `ratio` by `dx / axis_span_px` exactly, since `bar_offset = L * ratio`.
    pub axis_span_px: f32,
    /// Start of the divider's cross-position along the axis (e.g. `x` for Horizontal, `y` for Vertical).
    pub axis_origin_px: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComputedLayout {
    pub root_bounds: Rect,
    pub gap_px: f32,
    pub leaves: Vec<LeafRectInfo>,
    pub bars: Vec<SplitBarInfo>,
}

impl ComputedLayout {
    pub fn leaf_bounds(&self, id: &str) -> Option<Rect> {
        self.leaves.iter().find(|l| l.id == id).map(|l| l.bounds)
    }

    #[allow(dead_code)]
    pub fn split_bar(&self, id: SplitId) -> Option<&SplitBarInfo> {
        self.bars.iter().find(|b| b.split_id == id)
    }

    #[allow(dead_code)]
    pub fn find_split_at(&self, p: Point2, grab_slop_px: f32) -> Option<SplitId> {
        // Only hits inside bar_bounds expanded slightly by grab_slop on the cross axis; tie -> innermost (last painted).
        self.bars
            .iter()
            .rev()
            .find(|b| {
                let r = b.bar_bounds;
                match b.direction {
                    Direction::Horizontal => {
                        p.x >= r.x - grab_slop_px && p.x <= r.right() + grab_slop_px
                            && p.y >= r.y && p.y <= r.bottom()
                    }
                    Direction::Vertical => {
                        p.x >= r.x && p.x <= r.right()
                            && p.y >= r.y - grab_slop_px && p.y <= r.bottom() + grab_slop_px
                    }
                }
            })
            .map(|b| b.split_id.clone())
    }
}

/// Compute exact screen rectangles for all leaves and all splitter bars.
/// `ratio` is never re-clamped to a different range than the tree's stored value; geometry is the
/// single source of truth so preview, hit-testing and rendering cannot disagree.
pub fn compute_layout<T>(tree: &Node<T>, root: Rect, gap_px: f32) -> ComputedLayout {
    fn walk<T>(
        node: &Node<T>,
        r: Rect,
        gap: f32,
        leaves: &mut Vec<LeafRectInfo>,
        bars: &mut Vec<SplitBarInfo>,
    ) {
        match node {
            Node::Leaf(l) => leaves.push(LeafRectInfo { id: l.id.clone(), bounds: r }),
            Node::Split { direction, ratio, before, after } => {
                    let split_id = split_id_of(before, after);
                let ratio_clamped = if ratio.is_finite() { ratio.clamp(0.0, 1.0) } else { 0.5 };
                match direction {
                    Direction::Horizontal => {
                        let inner = (r.w - gap).max(0.0);
                        let fw = (inner * ratio_clamped).max(0.0);
                        let sw = (inner - fw).max(0.0);
                        let first_r = Rect::new(r.x, r.y, fw, r.h);
                        let bar_r = Rect::new(r.x + fw, r.y, gap, r.h);
                        let second_r = Rect::new(r.x + fw + gap, r.y, sw, r.h);
                        bars.push(SplitBarInfo {
                            split_id: split_id.clone(),
                            direction: *direction,
                            ratio: ratio_clamped,
                            bar_bounds: bar_r,
                            axis_span_px: inner,
                            axis_origin_px: r.x,
                        });
                        // Paint order: leaves are pushed after recursing children; bars pushed before children
                        // is fine because `find_split_at` filters by bar_bounds which never overlap each other
                        // unless nested rects collapse to zero, in which case innermost wins via reverse search.
                        walk(before, first_r, gap, leaves, bars);
                        walk(after, second_r, gap, leaves, bars);
                    }
                    Direction::Vertical => {
                        let inner = (r.h - gap).max(0.0);
                        let fh = (inner * ratio_clamped).max(0.0);
                        let sh = (inner - fh).max(0.0);
                        let first_r = Rect::new(r.x, r.y, r.w, fh);
                        let bar_r = Rect::new(r.x, r.y + fh, r.w, gap);
                        let second_r = Rect::new(r.x, r.y + fh + gap, r.w, sh);
                        bars.push(SplitBarInfo {
                            split_id: split_id.clone(),
                            direction: *direction,
                            ratio: ratio_clamped,
                            bar_bounds: bar_r,
                            axis_span_px: inner,
                            axis_origin_px: r.y,
                        });
                        walk(before, first_r, gap, leaves, bars);
                        walk(after, second_r, gap, leaves, bars);
                    }
                }
            }
        }
    }

    let mut out = ComputedLayout { root_bounds: root, gap_px, leaves: Vec::new(), bars: Vec::new() };
    walk(tree, root, gap_px, &mut out.leaves, &mut out.bars);
    out
}

// ---------------------------------------------------------------------------
// Drop zones, hysteresis and exact preview
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct DropZoneConfig {
    /// Width of each outer drop band = `edge_ratio * min(target.w, target.h)` (Zed `drop_target_size` rule).
    pub edge_ratio: f32,
    /// Optional hysteresis in pixels applied when keeping the previous zone near a boundary.
    pub hysteresis_px: f32,
    /// Pane header height. Used by the host policy when restricting body drops.
    pub header_height_px: f32,
    /// Whether moving over a pane body (outside header and outer 12% rim) is a valid drop zone.
    pub allow_body_five_zone: bool,
}

impl Default for DropZoneConfig {
    fn default() -> Self {
        Self {
            edge_ratio: 0.25,
            hysteresis_px: 6.0,
            header_height_px: 32.0,
            allow_body_five_zone: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneHitArea {
    Header,
    OuterRim,
    Body,
}

pub fn classify_hit_area(target: Rect, p: Point2, cfg: &DropZoneConfig) -> PaneHitArea {
    if !target.contains(p) {
        return PaneHitArea::Body;
    }
    let ly = p.y - target.y;
    if ly <= cfg.header_height_px {
        return PaneHitArea::Header;
    }
    let band = (target.w.min(target.h) * cfg.edge_ratio).min(48.0);
    let rim = (target.w.min(target.h) * 0.12).min(band).max(8.0);
    let dx = (p.x - target.x).min(target.right() - p.x);
    let dy = ly.min(target.bottom() - p.y);
    if dx.min(dy) <= rim {
        PaneHitArea::OuterRim
    } else {
        PaneHitArea::Body
    }
}

/// Pure Zed-style five-zone test: inside `edge_ratio * min(w, h)` border band choose the closest edge
/// in pixels; otherwise Center. Corner bands belong to whichever edge is closest, never starved.
pub fn five_zone_at(target: Rect, p: Point2, edge_ratio: f32) -> DropEdge {
    if target.is_degenerate() || !target.contains(p) {
        return DropEdge::Center;
    }
    let band = (target.w.min(target.h) * edge_ratio).max(1.0);
    let d_left = p.x - target.x;
    let d_right = target.right() - p.x;
    let d_top = p.y - target.y;
    let d_bottom = target.bottom() - p.y;
    let min_d = d_left.min(d_right).min(d_top).min(d_bottom);
    if min_d <= band {
        if (min_d - d_left).abs() < 1e-6 { DropEdge::Left }
        else if (min_d - d_right).abs() < 1e-6 { DropEdge::Right }
        else if (min_d - d_top).abs() < 1e-6 { DropEdge::Top }
        else { DropEdge::Bottom }
    } else {
        DropEdge::Center
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DropTarget {
    pub target_leaf_id: LeafId,
    pub edge: DropEdge,
    /// Screen-absolute rectangle where the moved Pane will land after commit.
    pub preview_bounds: Rect,
    /// Simulated tree produced by running the real Reducer on a clone. Useful for tests/inspection.
    pub predicted_leaf_bounds: Rect,
}

/// Compute preview rect by running the real `reduce` on a clone of the tree.
/// This makes `preview_bounds` equal to the exact post-drop rectangle of `src_leaf_id` in every case,
/// even when removing `src` collapses a Split that is a common ancestor of `src` and `target`.
pub fn simulate_drop<T: Clone>(
    tree: &Node<T>,
    src_leaf_id: &str,
    target_leaf_id: &str,
    edge: DropEdge,
    ratio: f32,
    root_bounds: Rect,
    gap_px: f32,
    bounds_cfg: RatioBounds,
) -> Option<(Rect, Node<T>)> {
    if src_leaf_id == target_leaf_id {
        return None;
    }
    let mut sim_tree = tree.clone();
    let mut zoom: Option<LeafId> = None;
    let res = reduce(
        &mut sim_tree,
        &mut zoom,
        PaneCommand::DockPane {
            src_leaf_id: src_leaf_id.to_string(),
            target_leaf_id: target_leaf_id.to_string(),
            edge,
            ratio,
        },
        bounds_cfg,
    );
    if !res.changed {
        return None;
    }
    let layout = compute_layout(&sim_tree, root_bounds, gap_px);
    let predicted = layout.leaf_bounds(src_leaf_id)?;
    Some((predicted, sim_tree))
}

/// Hit-test mouse position across all visible leaf rects (or a custom rect map during render),
/// applying policy and hysteresis and returning a simulated exact preview.
pub fn hit_test_drop<T: Clone>(
    layout: &ComputedLayout,
    tree: &Node<T>,
    src_leaf_id: &str,
    mouse: Point2,
    cfg: &DropZoneConfig,
    bounds_cfg: RatioBounds,
    prev_target: Option<(&str, DropEdge)>,
) -> Option<DropTarget> {
    // Find leaf under cursor (smallest area wins if any overlap, though rects tile without overlap).
    let hit = layout.leaves.iter().find(|lr| lr.bounds.contains(mouse))?;

    // Policy gate: body drop rule (Pane UX Rule #7).
    let area = classify_hit_area(hit.bounds, mouse, cfg);
    if !cfg.allow_body_five_zone && area == PaneHitArea::Body {
        return None;
    }

    let mut edge = five_zone_at(hit.bounds, mouse, cfg.edge_ratio);

    // Hysteresis: compare candidate's zone membership margin. A switch away from `prev_edge` is only
    // accepted if the cursor is strictly deeper into the new zone by `hysteresis_px`.
    if let Some((prev_leaf, prev_edge)) = prev_target {
        if prev_leaf == hit.id && prev_edge != edge {
            let margin = zone_membership_margin(hit.bounds, mouse, prev_edge, cfg.edge_ratio);
            if margin > -cfg.hysteresis_px {
                edge = prev_edge;
            }
        }
    }

    if hit.id == src_leaf_id {
        // Dropping on self is always a no-op. For Center we also refuse self-swap.
        return None;
    }

    let ratio = 0.5;
    let (preview_bounds, _sim_tree) = simulate_drop(
        tree, src_leaf_id, &hit.id, edge, ratio, layout.root_bounds, layout.gap_px, bounds_cfg,
    )?;
    Some(DropTarget {
        target_leaf_id: hit.id.clone(),
        edge,
        preview_bounds,
        predicted_leaf_bounds: preview_bounds,
    })
}


/// Positive when `p` is comfortably inside `edge` zone of `target`, negative when outside.
fn zone_membership_margin(target: Rect, p: Point2, edge: DropEdge, edge_ratio: f32) -> f32 {
    let band = (target.w.min(target.h) * edge_ratio).max(1.0);
    match edge {
        DropEdge::Left => (band - (p.x - target.x)).min((p.y - target.y).min(target.bottom() - p.y)),
        DropEdge::Right => (band - (target.right() - p.x)).min((p.y - target.y).min(target.bottom() - p.y)),
        DropEdge::Top => (band - (p.y - target.y)).min((p.x - target.x).min(target.right() - p.x)),
        DropEdge::Bottom => (band - (target.bottom() - p.y)).min((p.x - target.x).min(target.right() - p.x)),
        DropEdge::Center => {
            let left_x = target.x + band;
            let right_x = target.right() - band;
            let top_y = target.y + band;
            let bot_y = target.bottom() - band;
            (p.x - left_x).min(right_x - p.x).min(p.y - top_y).min(bot_y - p.y)
        }
    }
}

/// Linear 1:1 ratio for splitter dragging from frozen start values.
/// `span_px` is `SplitBarInfo.axis_span_px` captured on MouseDown (never recomputed mid-drag).
pub fn ratio_from_mouse_delta(
    start_ratio: f32,
    start_mouse: Point2,
    current_mouse: Point2,
    direction: Direction,
    inner_axis_span_px: f32,
    bounds: RatioBounds,
) -> f32 {
    if inner_axis_span_px <= 1.0 || !inner_axis_span_px.is_finite() {
        return bounds.clamp_default(start_ratio);
    }
    let delta_px = match direction {
        Direction::Horizontal => current_mouse.x - start_mouse.x,
        Direction::Vertical => current_mouse.y - start_mouse.y,
    };
    let raw = start_ratio + delta_px / inner_axis_span_px;
    bounds.clamp_for_span(raw, inner_axis_span_px)
}

/// Convenience map of leaf bounds for testing and overlay consumers.
#[allow(dead_code)]
pub fn leaf_rect_map(layout: &ComputedLayout) -> HashMap<LeafId, Rect> {
    layout.leaves.iter().map(|l| (l.id.clone(), l.bounds)).collect()
}

/// Compute `Side` from a `DropEdge` (helper for callers constructing `MovePane` commands directly).
#[allow(dead_code)]
pub fn edge_side(edge: DropEdge) -> Option<(Direction, Side)> {
    edge.direction().zip(edge.side())
}
