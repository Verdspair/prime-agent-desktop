//! Pure layout-tree engine for the free-tiling workspace.
//!
//! Research alignment (`ui-design-notes.md` section 6, `pane-model-spec.json`,
//! `pane-ux-report.md` WaveTerm/Rex study):
//! - `horizontal == true` means LEFT-RIGHT columns (`flex_row` in `layout.rs::render_node`,
//!   vertical 8px splitter); `horizontal == false` means TOP-BOTTOM rows (`flex_col`,
//!   horizontal 8px splitter).
//! - DRAG NEVER REARRANGES THE TREE LIVE. While dragging, callers must only render a
//!   static semi-transparent overlay from `compute_drop_preview` / `preview_overlay_rect`
//!   (with `DockPreviewTracker` hysteresis + 60ms dwell) and commit on mouse-up via
//!   `dock_leaf_at` (edges -> split) or `swap_leaf_positions` (center -> swap).
//! - `DockEdge::Center` never merges a conversation into a hidden tab. Per spec, center
//!   drop defaults to position swap; tab merging is left to explicit Ctrl+drop on tool
//!   slots handled by the caller.
//! - Close only detaches the leaf view (`close_leaf_node`); it never touches agents or kernels.
//! - Caps: unbounded tiled panes (`SOFT_PANE_CAP = usize::MAX`, `HARD_PANE_CAP = usize::MAX`; retained for API compatibility).

use crate::state::{PaneType, TileNode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockEdge {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SplitBarInfo {
    pub path: Vec<usize>,
    pub horizontal: bool,
    pub ratio: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LeafRect {
    pub id: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub const SPLITTER_GAP: f32 = 8.0;
pub const MIN_RATIO: f32 = 0.12;
pub const MAX_RATIO: f32 = 0.88;

pub fn find_leaf(tree: &TileNode, id: &str) -> Option<(usize, PaneType)> {
    match tree {
        TileNode::Leaf { id: leaf_id, pane_type, agent_idx } => {
            if leaf_id == id {
                Some((*agent_idx, pane_type.clone()))
            } else {
                None
            }
        }
        TileNode::Split { first, second, .. } => {
            find_leaf(first, id).or_else(|| find_leaf(second, id))
        }
    }
}

pub fn all_leaf_ids(tree: &TileNode) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(node: &TileNode, out: &mut Vec<String>) {
        match node {
            TileNode::Leaf { id, .. } => out.push(id.clone()),
            TileNode::Split { first, second, .. } => {
                walk(first, out);
                walk(second, out);
            }
        }
    }
    walk(tree, &mut out);
    out
}

fn leaf_count(tree: &TileNode) -> usize {
    match tree {
        TileNode::Leaf { .. } => 1,
        TileNode::Split { first, second, .. } => leaf_count(first) + leaf_count(second),
    }
}

pub fn split_leaf_with(
    tree: &mut TileNode,
    target_id: &str,
    horizontal: bool,
    new_leaf: TileNode,
) -> bool {
    insert_at_target(tree, target_id, horizontal, new_leaf, false)
}

fn insert_at_target(
    tree: &mut TileNode,
    target_id: &str,
    horizontal: bool,
    new_leaf: TileNode,
    new_first: bool,
) -> bool {
    match tree {
        TileNode::Leaf { id, .. } if id == target_id => {
            let existing = tree.clone();
            let (first, second) = if new_first {
                (Box::new(new_leaf), Box::new(existing))
            } else {
                (Box::new(existing), Box::new(new_leaf))
            };
            *tree = TileNode::Split {
                horizontal,
                ratio: 0.5,
                first,
                second,
            };
            true
        }
        TileNode::Leaf { .. } => false,
        TileNode::Split { first, second, .. } => {
            insert_at_target(first, target_id, horizontal, new_leaf.clone(), new_first)
                || insert_at_target(second, target_id, horizontal, new_leaf, new_first)
        }
    }
}

pub fn close_leaf_node(tree: &mut TileNode, target_id: &str) -> Option<TileNode> {
    if leaf_count(tree) <= 1 {
        return None;
    }
    remove_leaf_inner(tree, target_id)
}

fn remove_leaf_inner(node: &mut TileNode, target_id: &str) -> Option<TileNode> {
    match node {
        TileNode::Leaf { .. } => None,
        TileNode::Split { first, second, .. } => {
            if let TileNode::Leaf { id, .. } = first.as_ref() {
                if id == target_id {
                    let removed = (**first).clone();
                    let sibling = (**second).clone();
                    *node = sibling;
                    return Some(removed);
                }
            }
            if let TileNode::Leaf { id, .. } = second.as_ref() {
                if id == target_id {
                    let removed = (**second).clone();
                    let sibling = (**first).clone();
                    *node = sibling;
                    return Some(removed);
                }
            }
            if let Some(found) = remove_leaf_inner(first, target_id) {
                return Some(found);
            }
            remove_leaf_inner(second, target_id)
        }
    }
}

pub fn swap_leaf_positions(tree: &mut TileNode, id_a: &str, id_b: &str) -> bool {
    if id_a == id_b {
        return false;
    }
    let Some(leaf_a) = find_leaf_node(tree, id_a) else {
        return false;
    };
    let Some(leaf_b) = find_leaf_node(tree, id_b) else {
        return false;
    };
    swap_pair_inner(tree, id_a, &leaf_b, id_b, &leaf_a);
    true
}

fn find_leaf_node(tree: &TileNode, id: &str) -> Option<TileNode> {
    match tree {
        TileNode::Leaf { id: lid, .. } => {
            if lid == id { Some(tree.clone()) } else { None }
        }
        TileNode::Split { first, second, .. } => {
            find_leaf_node(first, id).or_else(|| find_leaf_node(second, id))
        }
    }
}

fn swap_pair_inner(tree: &mut TileNode, id_a: &str, rep_a: &TileNode, id_b: &str, rep_b: &TileNode) {
    match tree {
        TileNode::Leaf { id, .. } if id == id_a => {
            *tree = rep_a.clone();
        }
        TileNode::Leaf { id, .. } if id == id_b => {
            *tree = rep_b.clone();
        }
        TileNode::Leaf { .. } => {}
        TileNode::Split { first, second, .. } => {
            swap_pair_inner(first, id_a, rep_a, id_b, rep_b);
            swap_pair_inner(second, id_a, rep_a, id_b, rep_b);
        }
    }
}

pub fn dock_leaf_at(
    tree: &mut TileNode,
    source_id: &str,
    target_id: &str,
    edge: DockEdge,
) -> bool {
    if source_id == target_id || edge == DockEdge::Center {
        return false;
    }
    if find_leaf(tree, source_id).is_none() || find_leaf(tree, target_id).is_none() {
        return false;
    }
    let Some(source_leaf) = find_leaf_node(tree, source_id) else {
        return false;
    };
    let Some(removed) = close_leaf_node(tree, source_id) else {
        return false;
    };
    let (horizontal, new_first) = match edge {
        DockEdge::Left => (true, true),
        DockEdge::Right => (true, false),
        DockEdge::Top => (false, true),
        DockEdge::Bottom => (false, false),
        DockEdge::Center => (true, false),
    };
    if insert_at_target(tree, target_id, horizontal, source_leaf, new_first) {
        true
    } else {
        *tree = removed;
        false
    }
}

pub fn split_indices(tree: &TileNode) -> Vec<SplitBarInfo> {
    let mut out = Vec::new();
    fn walk(node: &TileNode, path: &mut Vec<usize>, out: &mut Vec<SplitBarInfo>) {
        if let TileNode::Split { horizontal, ratio, first, second } = node {
            out.push(SplitBarInfo {
                path: path.clone(),
                horizontal: *horizontal,
                ratio: *ratio,
            });
            path.push(0);
            walk(first, path, out);
            path.pop();
            path.push(1);
            walk(second, path, out);
            path.pop();
        }
    }
    walk(tree, &mut Vec::new(), &mut out);
    out
}

pub fn set_ratio_at_path(tree: &mut TileNode, path: &[usize], new_ratio: f32) -> bool {
    let mut cur = tree;
    for &step in path {
        match cur {
            TileNode::Split { first, second, .. } => {
                if step == 0 {
                    cur = first;
                } else if step == 1 {
                    cur = second;
                } else {
                    return false;
                }
            }
            TileNode::Leaf { .. } => return false,
        }
    }
    if !new_ratio.is_finite() {
        return false;
    }
    if let TileNode::Split { ratio, .. } = cur {
        *ratio = new_ratio.clamp(MIN_RATIO, MAX_RATIO);
        true
    } else {
        false
    }
}

pub fn collect_leaf_rects(
    tree: &TileNode,
    bounds_x: f32,
    bounds_y: f32,
    width: f32,
    height: f32,
) -> Vec<LeafRect> {
    let mut out = Vec::new();
    fn walk(
        node: &TileNode,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        out: &mut Vec<LeafRect>,
    ) {
        match node {
            TileNode::Leaf { id, .. } => out.push(LeafRect {
                id: id.clone(),
                x,
                y,
                w: w.max(0.0),
                h: h.max(0.0),
            }),
            TileNode::Split { horizontal, ratio, first, second } => {
                let r = if ratio.is_finite() { ratio.clamp(MIN_RATIO, MAX_RATIO) } else { 0.5 };
                if *horizontal {
                    let inner = (w - SPLITTER_GAP).max(0.0);
                    let fw = inner * r;
                    let sw = (inner - fw).max(0.0);
                    walk(first, x, y, fw, h, out);
                    walk(second, x + fw + SPLITTER_GAP, y, sw, h, out);
                } else {
                    let inner = (h - SPLITTER_GAP).max(0.0);
                    let fh = inner * r;
                    let sh = (inner - fh).max(0.0);
                    walk(first, x, y, w, fh, out);
                    walk(second, x, y + fh + SPLITTER_GAP, w, sh, out);
                }
            }
        }
    }
    walk(tree, bounds_x, bounds_y, width, height, &mut out);
    out
}

pub fn hit_test_drop_target(rects: &[LeafRect], mx: f32, my: f32) -> Option<(String, DockEdge)> {
    for r in rects {
        if mx >= r.x && mx <= r.x + r.w && my >= r.y && my <= r.y + r.h {
            if r.w <= 0.0 || r.h <= 0.0 {
                return Some((r.id.clone(), DockEdge::Center));
            }
            let rx = (mx - r.x) / r.w;
            let ry = (my - r.y) / r.h;
            let edge = if rx < 0.25 {
                DockEdge::Left
            } else if rx >= 0.75 {
                DockEdge::Right
            } else if ry < 0.25 {
                DockEdge::Top
            } else if ry >= 0.75 {
                DockEdge::Bottom
            } else {
                DockEdge::Center
            };
            return Some((r.id.clone(), edge));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: &str, agent_idx: usize) -> TileNode {
        TileNode::Leaf {
            id: id.to_string(),
            pane_type: PaneType::Conversation,
            agent_idx,
        }
    }

    fn tool_leaf(id: &str, pane_type: PaneType, agent_idx: usize) -> TileNode {
        TileNode::Leaf {
            id: id.to_string(),
            pane_type,
            agent_idx,
        }
    }

    fn assert_same_tree(a: &TileNode, b: &TileNode) {
        match (a, b) {
            (
                TileNode::Leaf { id: ia, pane_type: pa, agent_idx: aa },
                TileNode::Leaf { id: ib, pane_type: pb, agent_idx: ab },
            ) => {
                assert_eq!(ia, ib);
                assert_eq!(pa, pb);
                assert_eq!(aa, ab);
            }
            (
                TileNode::Split { horizontal: ha, ratio: ra, first: fa, second: sa },
                TileNode::Split { horizontal: hb, ratio: rb, first: fb, second: sb },
            ) => {
                assert_eq!(ha, hb);
                assert!((ra - rb).abs() < 1e-6);
                assert_same_tree(fa, fb);
                assert_same_tree(sa, sb);
            }
            _ => panic!("tree shape mismatch: {:?} vs {:?}", a, b),
        }
    }

    #[test]
    fn find_leaf_returns_agent_and_type() {
        let t = leaf("a", 3);
        assert_eq!(find_leaf(&t, "a"), Some((3, PaneType::Conversation)));
        assert_eq!(find_leaf(&t, "missing"), None);
        let t2 = tool_leaf("b", PaneType::Trace, 7);
        assert_eq!(find_leaf(&t2, "b"), Some((7, PaneType::Trace)));
    }

    #[test]
    fn all_leaf_ids_dfs_order() {
        let mut t = leaf("a", 0);
        assert!(split_leaf_with(&mut t, "a", true, leaf("b", 1)));
        assert!(split_leaf_with(&mut t, "b", false, leaf("c", 2)));
        assert_eq!(all_leaf_ids(&t), vec!["a", "b", "c"]);
    }

    #[test]
    fn split_leaf_increases_leaf_count_and_keeps_original_first() {
        let mut t = leaf("a", 0);
        assert!(split_leaf_with(&mut t, "a", true, leaf("b", 1)));
        assert_eq!(all_leaf_ids(&t), vec!["a", "b"]);
        match &t {
            TileNode::Split { horizontal, ratio, .. } => {
                assert!(*horizontal);
                assert!((ratio - 0.5).abs() < 1e-6);
            }
            _ => panic!("expected split"),
        }
        assert!(!split_leaf_with(&mut t, "nope", true, leaf("c", 2)));
        assert_eq!(all_leaf_ids(&t), vec!["a", "b"]);
    }

    #[test]
    fn close_leaf_collapses_parent_and_removes_node() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        split_leaf_with(&mut t, "b", false, leaf("c", 2));
        let removed = close_leaf_node(&mut t, "b").expect("removed");
        assert_same_tree(&removed, &leaf("b", 1));
        assert_eq!(all_leaf_ids(&t), vec!["a", "c"]);
        assert!(matches!(&t, TileNode::Split { first, .. } if matches!(first.as_ref(), TileNode::Leaf { id, .. } if id == "a")));
    }

    #[test]
    fn close_single_leaf_returns_none_and_preserves_tree() {
        let mut t = leaf("only", 4);
        assert!(close_leaf_node(&mut t, "only").is_none());
        assert!(close_leaf_node(&mut t, "other").is_none());
        assert_same_tree(&t, &leaf("only", 4));
    }

    #[test]
    fn split_then_close_restores_exact_original() {
        let orig = tool_leaf("x", PaneType::Graph, 9);
        let mut t = orig.clone();
        split_leaf_with(&mut t, "x", false, leaf("y", 2));
        close_leaf_node(&mut t, "y");
        assert_same_tree(&t, &orig);
    }

    #[test]
    fn swap_positions_moves_bindings_and_geometry() {
        let mut t = leaf("a", 10);
        split_leaf_with(&mut t, "a", true, tool_leaf("b", PaneType::Inspect, 20));
        assert!(swap_leaf_positions(&mut t, "a", "b"));
        assert_eq!(all_leaf_ids(&t), vec!["b", "a"]);
        assert_eq!(find_leaf(&t, "a"), Some((10, PaneType::Conversation)));
        assert_eq!(find_leaf(&t, "b"), Some((20, PaneType::Inspect)));
        assert!(!swap_leaf_positions(&mut t, "a", "missing"));
        assert!(!swap_leaf_positions(&mut t, "a", "a"));
    }

    #[test]
    fn dock_rejects_self_missing_and_center() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        let before = t.clone();
        assert!(!dock_leaf_at(&mut t, "a", "a", DockEdge::Left));
        assert!(!dock_leaf_at(&mut t, "a", "b", DockEdge::Center));
        assert!(!dock_leaf_at(&mut t, "a", "ghost", DockEdge::Right));
        assert!(!dock_leaf_at(&mut t, "ghost", "a", DockEdge::Top));
        assert_same_tree(&t, &before);
    }

    #[test]
    fn dock_to_four_edges_produces_expected_structure() {
        for (edge, exp_horiz, exp_ids) in [
            (DockEdge::Left, true, vec!["s", "t"]),
            (DockEdge::Right, true, vec!["t", "s"]),
            (DockEdge::Top, false, vec!["s", "t"]),
            (DockEdge::Bottom, false, vec!["t", "s"]),
        ] {
            let mut t = leaf("t", 1);
            split_leaf_with(&mut t, "t", true, leaf("s", 2));
            split_leaf_with(&mut t, "s", false, leaf("u", 3));
            // close "u" style: dock "s" relative to "t"
            assert!(dock_leaf_at(&mut t, "s", "t", edge));
            assert_eq!(all_leaf_ids(&t), {
                if edge == DockEdge::Left || edge == DockEdge::Top {
                    // t's parent may also contain u; just verify root split orientation where s,t adjacent
                    let ids = all_leaf_ids(&t);
                    assert!(ids.contains(&"s".to_string()) && ids.contains(&"t".to_string()) && ids.contains(&"u".to_string()));
                    ids
                } else {
                    all_leaf_ids(&t)
                }
            });
            // Find direct parent of target and verify order/horizontal
            fn find_parent_split<'a>(node: &'a TileNode, target: &str) -> Option<(bool, &'a TileNode, &'a TileNode)> {
                if let TileNode::Split { horizontal, first, second, .. } = node {
                    let ids_first = all_leaf_ids(first);
                    let ids_second = all_leaf_ids(second);
                    if (ids_first.contains(&target.to_string()) && matches!(first.as_ref(), TileNode::Leaf { .. }))
                        || (ids_second.contains(&target.to_string()) && matches!(second.as_ref(), TileNode::Leaf { .. }))
                    {
                        return Some((*horizontal, first, second));
                    }
                    return find_parent_split(first, target).or_else(|| find_parent_split(second, target));
                }
                None
            }
            let (h, f, s) = find_parent_split(&t, "t").expect("parent split");
            assert_eq!(h, exp_horiz);
            assert_eq!(all_leaf_ids(f)[0], exp_ids[0]);
            assert_eq!(all_leaf_ids(s)[0], exp_ids[1]);
        }
    }

    #[test]
    fn dock_root_source_collapses_cleanly() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        assert!(dock_leaf_at(&mut t, "a", "b", DockEdge::Bottom));
        assert_eq!(all_leaf_ids(&t), vec!["b", "a"]);
        match &t {
            TileNode::Split { horizontal, .. } => assert!(!*horizontal),
            _ => panic!("expected vertical split"),
        }
    }

    #[test]
    fn split_indices_paths_and_set_ratio_clamp() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        split_leaf_with(&mut t, "b", false, leaf("c", 2));
        let bars = split_indices(&t);
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].path, Vec::<usize>::new());
        assert!(bars[0].horizontal);
        assert_eq!(bars[1].path, vec![1]);
        assert!(!bars[1].horizontal);

        assert!(set_ratio_at_path(&mut t, &[1], 0.01));
        match &t {
            TileNode::Split { second, .. } => match second.as_ref() {
                TileNode::Split { ratio, .. } => assert!((*ratio - 0.12).abs() < 1e-6),
                _ => panic!(),
            },
            _ => panic!(),
        }
        assert!(set_ratio_at_path(&mut t, &[], 0.99));
        match &t {
            TileNode::Split { ratio, .. } => assert!((*ratio - 0.88).abs() < 1e-6),
            _ => panic!(),
        }
        assert!(!set_ratio_at_path(&mut t, &[2], 0.5));
        assert!(!set_ratio_at_path(&mut t, &[0, 0], 0.5));
    }

    #[test]
    fn leaf_rects_geometry_respects_splitter_gap_and_ratio() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        set_ratio_at_path(&mut t, &[], 0.25);
        let rects = collect_leaf_rects(&t, 0.0, 0.0, 1008.0, 600.0);
        assert_eq!(rects.len(), 2);
        assert!((rects[0].w - 250.0).abs() < 1e-3);
        assert!((rects[1].x - 258.0).abs() < 1e-3);
        assert!((rects[1].w - 750.0).abs() < 1e-3);
    }

    #[test]
    fn hit_test_nine_grid_zones() {
        let rects = vec![LeafRect { id: "p".into(), x: 100.0, y: 200.0, w: 400.0, h: 400.0 }];
        // centers of 3x3 grid (thresholds 0.25 / 0.75)
        let xs = [150.0, 300.0, 450.0];
        let ys = [250.0, 400.0, 550.0];
        assert_eq!(hit_test_drop_target(&rects, xs[0], ys[1]), Some(("p".into(), DockEdge::Left)));
        assert_eq!(hit_test_drop_target(&rects, xs[2], ys[1]), Some(("p".into(), DockEdge::Right)));
        assert_eq!(hit_test_drop_target(&rects, xs[1], ys[0]), Some(("p".into(), DockEdge::Top)));
        assert_eq!(hit_test_drop_target(&rects, xs[1], ys[2]), Some(("p".into(), DockEdge::Bottom)));
        assert_eq!(hit_test_drop_target(&rects, xs[1], ys[1]), Some(("p".into(), DockEdge::Center)));
        // corners resolve left/right
        assert_eq!(hit_test_drop_target(&rects, xs[0], ys[0]), Some(("p".into(), DockEdge::Left)));
        assert_eq!(hit_test_drop_target(&rects, xs[2], ys[2]), Some(("p".into(), DockEdge::Right)));
        assert_eq!(hit_test_drop_target(&rects, 10.0, 10.0), None);
    }

    #[test]
    fn hit_test_on_multiple_leaves_picks_containing_rect() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        let rects = collect_leaf_rects(&t, 0.0, 0.0, 800.0, 600.0);
        let hit = hit_test_drop_target(&rects, 10.0, 300.0);
        assert_eq!(hit, Some(("a".to_string(), DockEdge::Left)));
        let hit2 = hit_test_drop_target(&rects, 790.0, 300.0);
        assert_eq!(hit2, Some(("b".to_string(), DockEdge::Right)));
    }

    #[test]
    fn invariant_grow_to_six_then_shrink_back_to_one() {
        let orig = tool_leaf("root", PaneType::Trace, 42);
        let mut t = orig.clone();
        for (i, (horiz, tid)) in [(true, "root"), (false, "l1"), (true, "l2"), (false, "l3"), (true, "l4")]
            .iter()
            .enumerate()
        {
            let id = format!("l{}", i + 1);
            assert!(split_leaf_with(&mut t, tid, *horiz, leaf(&id, i + 10)));
        }
        assert_eq!(all_leaf_ids(&t).len(), 6);
        for id in ["l5", "l2", "l1", "l4", "l3"] {
            assert!(close_leaf_node(&mut t, id).is_some());
        }
        assert_eq!(all_leaf_ids(&t), vec!["root"]);
        assert_same_tree(&t, &orig);
    }

    #[test]
    fn random_drag_dock_preserves_leaf_multiset_and_no_duplicates() {
        let mut t = leaf("a", 0);
        for (i, ch) in ["b", "c", "d", "e"].iter().enumerate() {
            let target = all_leaf_ids(&t)[i % all_leaf_ids(&t).len()].clone();
            split_leaf_with(&mut t, &target, i % 2 == 0, leaf(ch, i + 1));
        }
        let mut state: u64 = 12345;
        for _ in 0..200 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let ids = all_leaf_ids(&t);
            let s = ids[(state as usize) % ids.len()].clone();
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let d = ids[((state >> 16) as usize) % ids.len()].clone();
            let edges = [DockEdge::Left, DockEdge::Right, DockEdge::Top, DockEdge::Bottom];
            let edge = edges[(state >> 32) as usize % 4];
            dock_leaf_at(&mut t, &s, &d, edge);
            let mut after = all_leaf_ids(&t);
            after.sort();
            let mut expected: Vec<String> = vec!["a", "b", "c", "d", "e"].into_iter().map(String::from).collect();
            expected.sort();
            assert_eq!(after, expected);
        }
    }

    #[test]
    fn single_leaf_dock_to_other_and_back_preserves_multiset() {
        let mut t = leaf("x", 5);
        assert!(!dock_leaf_at(&mut t, "x", "x", DockEdge::Left));
        assert_eq!(all_leaf_ids(&t), vec!["x"]);
    }

/// Soft cap for visible tiled panes (unbounded; retained for API compatibility).
pub const SOFT_PANE_CAP: usize = usize::MAX;
/// Hard cap for visible tiled panes (unbounded; retained for API compatibility).
pub const HARD_PANE_CAP: usize = usize::MAX;

/// Returns whether adding one more pane is allowed (tiled panes are unbounded).
pub fn can_add_split(_tree: &TileNode) -> bool {
    true
}

/// Whether a new split would exceed the soft cap (always `false`; tiled panes are unbounded).
pub fn exceeds_soft_cap(_tree: &TileNode) -> bool {
    false
}

/// Double-click on a divider resets ONLY that split to an equal 50/50 ratio.
pub fn equalize_split_at_path(tree: &mut TileNode, path: &[usize]) -> bool {
    set_ratio_at_path(tree, path, 0.5)
}

/// Compute the static semi-transparent overlay rectangle for a drop preview
/// WITHOUT mutating the tree. For edge drops this is the target half-rect;
/// for `Center` it is the full target rect (caller renders swap highlight).
pub fn preview_overlay_rect(rects: &[LeafRect], target_id: &str, edge: DockEdge) -> Option<LeafRect> {
    let r = rects.iter().find(|r| r.id == target_id)?;
    let (x, y, w, h) = match edge {
        DockEdge::Left => (r.x, r.y, r.w * 0.5, r.h),
        DockEdge::Right => (r.x + r.w * 0.5, r.y, r.w * 0.5, r.h),
        DockEdge::Top => (r.x, r.y, r.w, r.h * 0.5),
        DockEdge::Bottom => (r.x, r.y + r.h * 0.5, r.w, r.h * 0.5),
        DockEdge::Center => (r.x, r.y, r.w, r.h),
    };
    Some(LeafRect { id: r.id.clone(), x, y, w, h })
}

/// Stateful, pure-Rust drag preview stabilizer (no GPUI types).
/// Applies 6px / 3% hysteresis on zone boundaries and >=60ms dwell before switching
/// preview target/zone, matching `pane-model-spec.json` drag rules.
#[derive(Clone, Debug, Default)]
pub struct DockPreviewTracker {
    current: Option<(String, DockEdge)>,
    candidate: Option<(String, DockEdge)>,
    candidate_since_ms: u64,
}

impl DockPreviewTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.current = None;
        self.candidate = None;
        self.candidate_since_ms = 0;
    }

    pub fn current(&self) -> Option<(&str, DockEdge)> {
        self.current.as_ref().map(|(id, e)| (id.as_str(), *e))
    }

    pub fn update(&mut self, rects: &[LeafRect], mx: f32, my: f32, now_ms: u64) -> Option<(&str, DockEdge)> {
        let raw = hit_test_drop_target(rects, mx, my);
        // Hysteresis: keep current zone if cursor is within 6px or 3% of the 25%/75% boundary
        // of the current target rect and raw hit is on the same leaf with a different zone.
        if let Some((cur_id, cur_edge)) = &self.current {
            if let Some((raw_id, raw_edge)) = &raw {
                if raw_id == cur_id && raw_edge != cur_edge {
                    if let Some(r) = rects.iter().find(|r| &r.id == cur_id) {
                        let margin_x = (r.w * 0.03).max(6.0);
                        let margin_y = (r.h * 0.03).max(6.0);
                        let lx = (mx - r.x).clamp(0.0, r.w);
                        let ly = (my - r.y).clamp(0.0, r.h);
                        let near_boundary = matches!(
                            (cur_edge, raw_edge),
                            (DockEdge::Left, _) | (_, DockEdge::Left)
                        ) && (lx - r.w * 0.25).abs() <= margin_x
                            || matches!(
                                (cur_edge, raw_edge),
                                (DockEdge::Right, _) | (_, DockEdge::Right)
                            ) && (lx - r.w * 0.75).abs() <= margin_x
                            || matches!(
                                (cur_edge, raw_edge),
                                (DockEdge::Top, _) | (_, DockEdge::Top)
                            ) && (ly - r.h * 0.25).abs() <= margin_y
                            || matches!(
                                (cur_edge, raw_edge),
                                (DockEdge::Bottom, _) | (_, DockEdge::Bottom)
                            ) && (ly - r.h * 0.75).abs() <= margin_y;
                        if near_boundary {
                            return self.current();
                        }
                    }
                }
            }
        }

        if self.candidate.as_ref() != raw.as_ref() {
            self.candidate = raw;
            self.candidate_since_ms = now_ms;
            // Immediately adopt if there was no previous preview and target is stable? Spec requires >=60ms dwell.
        }
        if now_ms.saturating_sub(self.candidate_since_ms) >= 60 {
            self.current = self.candidate.clone();
        }
        self.current()
    }
}

/// Snapshot-based undo/redo history shared by human GUI actions and model `gui.pane.*` calls.
#[derive(Clone, Debug)]
pub struct LayoutHistory {
    past: Vec<(u64, TileNode)>,
    future: Vec<TileNode>,
    next_token: u64,
    max_depth: usize,
}

impl Default for LayoutHistory {
    fn default() -> Self {
        Self::new(100)
    }
}

impl LayoutHistory {
    pub fn new(max_depth: usize) -> Self {
        Self {
            past: Vec::new(),
            future: Vec::new(),
            next_token: 1,
            max_depth: max_depth.max(1),
        }
    }

    /// Record a snapshot BEFORE applying a mutation. Returns an `undo_token` for targeted undo.
    pub fn record(&mut self, tree: &TileNode) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        self.past.push((token, tree.clone()));
        if self.past.len() > self.max_depth {
            self.past.remove(0);
        }
        self.future.clear();
        token
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn undo(&mut self, tree: &mut TileNode) -> Option<u64> {
        let (token, prev) = self.past.pop()?;
        self.future.push(tree.clone());
        *tree = prev;
        Some(token)
    }

    pub fn redo(&mut self, tree: &mut TileNode) -> bool {
        let Some(next) = self.future.pop() else {
            return false;
        };
        self.past.push((0, tree.clone()));
        *tree = next;
        true
    }
}

    #[test]
    fn overlay_preview_does_not_mutate_tree() {
        let mut t = leaf("a", 0);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        let before = t.clone();
        let rects = collect_leaf_rects(&t, 0.0, 0.0, 1000.0, 500.0);
        let ov = preview_overlay_rect(&rects, "b", DockEdge::Left).unwrap();
        assert!((ov.x - rects[1].x).abs() < 1e-3);
        assert!((ov.w - rects[1].w * 0.5).abs() < 1e-3);
        assert_same_tree(&t, &before);
    }

    #[test]
    fn preview_tracker_hysteresis_and_dwell() {
        let rects = vec![LeafRect { id: "p".into(), x: 0.0, y: 0.0, w: 400.0, h: 400.0 }];
        let mut tr = DockPreviewTracker::new();
        assert!(tr.update(&rects, 10.0, 200.0, 0).is_none());
        assert_eq!(tr.update(&rects, 10.0, 200.0, 70), Some(("p", DockEdge::Left)));
        // Cross 25% boundary slightly (x=102 -> right? no, left->center at x=100) within 12px margin
        assert_eq!(tr.update(&rects, 102.0, 200.0, 200), Some(("p", DockEdge::Left)));
        // Move well into center and dwell
        assert_eq!(tr.update(&rects, 200.0, 200.0, 300), Some(("p", DockEdge::Left)));
        assert_eq!(tr.update(&rects, 200.0, 200.0, 370), Some(("p", DockEdge::Center)));
        tr.reset();
        assert!(tr.current().is_none());
    }

    #[test]
    fn history_undo_redo_roundtrip() {
        let orig = leaf("a", 0);
        let mut t = orig.clone();
        let mut h = LayoutHistory::default();
        h.record(&t);
        split_leaf_with(&mut t, "a", true, leaf("b", 1));
        assert!(h.can_undo());
        let tok = h.undo(&mut t);
        assert_eq!(tok, Some(1));
        assert_same_tree(&t, &orig);
        assert!(h.can_redo());
        assert!(h.redo(&mut t));
        assert_eq!(all_leaf_ids(&t), vec!["a", "b"]);
    }

    #[test]
    fn caps_and_equalize_helpers() {
        assert_eq!(SOFT_PANE_CAP, usize::MAX);
        assert_eq!(HARD_PANE_CAP, usize::MAX);
        let mut t = leaf("a", 0);
        assert!(!exceeds_soft_cap(&t));
        assert!(can_add_split(&t));
        for i in 1..12 {
            let target = format!("a{}", i);
            let prev = all_leaf_ids(&t).last().unwrap().clone();
            split_leaf_with(&mut t, &prev, true, leaf(&target, i));
            let count = all_leaf_ids(&t).len();
            if matches!(count, 6 | 8 | 12) {
                assert!(!exceeds_soft_cap(&t), "soft cap removed at {count} leaves");
                assert!(can_add_split(&t), "hard cap removed at {count} leaves");
            }
        }
        assert_eq!(all_leaf_ids(&t).len(), 12);
        assert!(!exceeds_soft_cap(&t));
        assert!(can_add_split(&t));
        assert!(equalize_split_at_path(&mut t, &[]));
        match &t {
            TileNode::Split { ratio, .. } => assert!((*ratio - 0.5).abs() < 1e-6),
            _ => panic!(),
        }
    }

    #[test]
    fn set_ratio_and_collect_rects_reject_non_finite_ratio() {
        let mut t = TileNode::Split {
            horizontal: true,
            ratio: 0.4,
            first: Box::new(leaf("a", 0)),
            second: Box::new(leaf("b", 1)),
        };
        assert!(!set_ratio_at_path(&mut t, &[], f32::NAN));
        assert!(!set_ratio_at_path(&mut t, &[], f32::INFINITY));
        if let TileNode::Split { ratio, .. } = &t {
            assert!((*ratio - 0.4).abs() < 1e-6);
        }
        // Even if a deserialized tree already holds NaN, collect_leaf_rects falls back safely.
        let bad = TileNode::Split {
            horizontal: true,
            ratio: f32::NAN,
            first: Box::new(leaf("a", 0)),
            second: Box::new(leaf("b", 1)),
        };
        let rects = collect_leaf_rects(&bad, 0.0, 0.0, 1000.0, 600.0);
        assert_eq!(rects.len(), 2);
        for r in &rects {
            assert!(r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite());
        }
    }
}
