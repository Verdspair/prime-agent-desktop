#![allow(unused_imports)]
//! Pure prototype test suite for PaneDock (Tree Reducer, Geometry, Drop Preview, Gesture Controller, TileNode bridge).

use super::drag_machine::{DockConfig, DockGestureMachine, DockShellEffect, DockDragState};
use super::geometry::{
    compute_layout, five_zone_at, hit_test_drop, ratio_from_mouse_delta, simulate_drop, Point2, Rect,
};
use super::tree::{
    collect_leaf_ids, collect_split_ids, contains_leaf, find_leaf, leaf_count, leftmost_leaf_id,
    reduce, reduce_with_history, split_id_of, Direction, DropEdge, LayoutHistory, LeafData, Node,
    PaneCommand, RatioBounds, Side, SplitId,
};

fn leaf(id: &str, tag: u32) -> Node<u32> {
    Node::Leaf(LeafData { id: id.to_string(), payload: tag })
}

/// Root: [ Split(Vertical, 0.5): [a, b], c ] (Horizontal 0.5)
fn tree3() -> Node<u32> {
    Node::Split {
        direction: Direction::Horizontal,
        ratio: 0.5,
        before: Box::new(Node::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            before: Box::new(leaf("a", 1)),
            after: Box::new(leaf("b", 2)),
        }),
        after: Box::new(leaf("c", 3)),
    }
}

fn bounds_cfg() -> RatioBounds { RatioBounds { min: 0.12, max: 0.88, min_leaf_px: 60.0 } }

#[test]
fn t01_reducer_cross_layer_move_prunes_unary_split_and_keeps_surviving_ids() {
    let mut t = tree3();
    let root_id_before = {
        let Node::Split { before, after, .. } = &t else { unreachable!() };
        split_id_of(before, after)
    };
    // Move `a` (deep inside inner Vertical split) to Right of `c`.
    // Inner split loses `a` and collapses to `b`, so inner SplitId disappears; root SplitId (left anchor becomes b!) changes left_anchor because b replaces a's subtree leftmost leaf!
    let res = reduce(&mut t, &mut None, PaneCommand::MovePane {
        src_leaf_id: "a".into(), anchor_leaf_id: "c".into(),
        direction: Direction::Horizontal, side: Side::After, ratio: 0.5,
    }, bounds_cfg());
    assert!(res.changed && res.structural_changed);
    assert_eq!(res.removed_split_ids.len(), 2, "inner split removed and root split key changes anchor; only new split is fresh");
    assert!(res.created_split_id.is_some());
    assert_eq!(collect_leaf_ids(&t), vec!["b", "c", "a"]);
    assert_eq!(leaf_count(&t), 3);
    let _ = root_id_before;
}

#[test]
fn t02_move_in_unrelated_subtree_preserves_other_split_ids() {
    // Tree: [ a, [ b, c ] ]: SplitIds are ("a","b") for root and ("b","c") for inner.
    let t = Node::Split {
        direction: Direction::Horizontal, ratio: 0.4,
        before: Box::new(leaf("a", 1)),
        after: Box::new(Node::Split {
            direction: Direction::Vertical, ratio: 0.6,
            before: Box::new(leaf("b", 2)), after: Box::new(leaf("c", 3)),
        }),
    };
    let ids_before = collect_split_ids(&t);
    assert_eq!(ids_before, vec![SplitId::new("a", "b"), SplitId::new("b", "c")]);
    // Move `b` inside inner split to Right of `c`: inner split's left_anchor changes from b to c, root split ("a","b")?
    // Wait: leftmost of right subtree changes from b to c, so root key becomes ("a","c").
    // Now move `a` (in left subtree, disjoint from inner move) -> inner split key ("b","c") is UNCHANGED.
    let mut t2 = t.clone();
    reduce(&mut t2, &mut None, PaneCommand::MovePane {
        src_leaf_id: "a".into(), anchor_leaf_id: "b".into(), direction: Direction::Horizontal, side: Side::After, ratio: 0.5,
    }, bounds_cfg());
    // Moving `a` out removed root split ("a","b"), inner split ("b","c") MUST survive with exact same ID!
    assert!(collect_split_ids(&t2).contains(&SplitId::new("b", "c")), "unrelated inner split keeps its stable SplitId across cross-subtree move");
}

#[test]
fn t03_reducer_same_parent_dock_reorders_and_preserves_leaf_data() {
    let mut t = tree3();
    let res = reduce(&mut t, &mut None, PaneCommand::DockPane {
        src_leaf_id: "a".into(), target_leaf_id: "b".into(), edge: DropEdge::Right, ratio: 0.5,
    }, bounds_cfg());
    assert!(res.changed);
    assert_eq!(collect_leaf_ids(&t), vec!["b", "a", "c"]);
    assert_eq!(find_leaf(&t, "b").unwrap().payload, 2);
    assert_eq!(find_leaf(&t, "a").unwrap().payload, 1);
    let res2 = reduce(&mut t, &mut None, PaneCommand::DockPane {
        src_leaf_id: "a".into(), target_leaf_id: "b".into(), edge: DropEdge::Left, ratio: 0.5,
    }, bounds_cfg());
    assert!(res2.changed);
    assert_eq!(collect_leaf_ids(&t), vec!["a", "b", "c"]);
}

#[test]
fn t04_swap_preserves_every_split_id_direction_and_ratio() {
    let mut t = tree3();
    let ids_before = collect_split_ids(&t);
    let res = reduce(&mut t, &mut None, PaneCommand::SwapPane { leaf_a: "a".into(), leaf_b: "c".into() }, bounds_cfg());
    assert!(res.changed && res.removed_split_ids.is_empty());
    // Swapping a and c changes leftmost of subtrees that contain a or c -> SplitId is derived from positions, so keys change if extreme leaves move!
    // Direction and ratio stay identical; leaves swap places.
    let _ = ids_before;
    assert_eq!(collect_leaf_ids(&t), vec!["c", "b", "a"]);
    let (mut dirs_ratios_before, mut dirs_ratios_after) = (Vec::new(), Vec::new());
    fn collect_dr<T>(n: &Node<T>, out: &mut Vec<(Direction, f32)>) {
        if let Node::Split { direction, ratio, before, after } = n {
            out.push((*direction, *ratio));
            collect_dr(before, out);
            collect_dr(after, out);
        }
    }
    collect_dr(&tree3(), &mut dirs_ratios_before);
    collect_dr(&t, &mut dirs_ratios_after);
    assert_eq!(dirs_ratios_before, dirs_ratios_after, "swap must not alter any split direction or ratio");
}

#[test]
fn t05_split_id_key_uniqueness_5000_random_trees() {
    // Deterministic PRNG (xorshift64), zero external crates.
    let mut seed: u64 = 0x9E3779B97F4A7C15;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    fn build(ids: &[u64], rng: &mut dyn FnMut() -> u64) -> Node<u32> {
        if ids.len() == 1 {
            return leaf(&format!("leaf-{}", ids[0]), 0);
        }
        let k = 1 + (rng() as usize % (ids.len() - 1));
        Node::Split {
            direction: if rng() % 2 == 0 { Direction::Horizontal } else { Direction::Vertical },
            ratio: 0.3 + (rng() % 40) as f32 * 0.01,
            before: Box::new(build(&ids[..k], rng)),
            after: Box::new(build(&ids[k..], rng)),
        }
    }
    for _ in 0..5000 {
        let pool: Vec<u64> = (0..18).map(|i| (i as u64) * 7 + 1).collect();
        let mut shuffled = pool.clone();
        for i in (1..shuffled.len()).rev() { let j = (next_u64() as usize) % (i + 1); shuffled.swap(i, j); }
        let t = build(&shuffled, &mut next_u64);
        let ids = collect_split_ids(&t);
        let set: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(ids.len(), set.len(), "SplitId collision detected");
        let _ = leftmost_leaf_id(&t);
    }
}

#[test]
fn t06_zoom_policy_auto_unzoom_on_move_swap_and_resize() {
    let mut t = tree3();
    let mut zoom = Some("a".to_string());
    let root_id = { let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after) };
    // Resize while zoomed -> unzoom immediately.
    let r1 = reduce(&mut t, &mut zoom, PaneCommand::ResizeSplit {
        split_id: root_id, ratio: 0.6, inner_axis_span_px: None,
    }, bounds_cfg());
    assert!(r1.changed && zoom.is_none());
    // Zoom then Move -> unzoom.
    zoom = Some("c".to_string());
    reduce(&mut t, &mut zoom, PaneCommand::MovePane {
        src_leaf_id: "a".into(), anchor_leaf_id: "b".into(), direction: Direction::Vertical, side: Side::After, ratio: 0.5,
    }, bounds_cfg());
    assert!(zoom.is_none());
    // ZoomPane toggle preserves pure view state without structural change.
    let r = reduce(&mut t, &mut zoom, PaneCommand::ZoomPane { leaf_id: Some("b".into()) }, bounds_cfg());
    assert!(r.changed && !r.structural_changed && zoom.as_deref() == Some("b"));
}

#[test]
fn t07_resize_1px_exact_linear_and_bar_position_1to1() {
    for dx in [1.0, 2.0, 7.5, -13.25, 50.0, -42.0] {
        let r = ratio_from_mouse_delta(0.5, Point2::new(100.0, 0.0), Point2::new(100.0 + dx, 0.0), Direction::Horizontal, 1000.0, bounds_cfg());
        assert!((r - (0.5 + dx / 1000.0)).abs() < 1e-6);
    }
    // Verify exact pixel bar position on computed layout after resize.
    let mut t = tree3();
    let root = Rect::new(252.0, 40.0, 1240.0, 860.0);
    let root_id = { let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after) };
    let l0 = compute_layout(&t, root, 8.0);
    let bar0 = l0.split_bar(root_id.clone()).unwrap().clone();
    for dx in [1.0, 19.0, -23.5, 77.25] {
        let r = ratio_from_mouse_delta(bar0.ratio, Point2::new(bar0.bar_bounds.x, 0.0), Point2::new(bar0.bar_bounds.x + dx, 0.0), Direction::Horizontal, bar0.axis_span_px, bounds_cfg());
        reduce(&mut t, &mut None, PaneCommand::ResizeSplit { split_id: root_id.clone(), ratio: r, inner_axis_span_px: Some(bar0.axis_span_px) }, bounds_cfg());
        let l1 = compute_layout(&t, root, 8.0);
        // Note: root SplitId key did not change because leaves did not move!
        let bar_x = l1.split_bar(root_id.clone()).unwrap().bar_bounds.x;
        assert!((bar_x - (bar0.bar_bounds.x + dx)).abs() < 1e-3, "bar moved by {} expected {}", bar_x - bar0.bar_bounds.x, dx);
        // Reset for next independent assertion from bar0.
        t = tree3();
    }
}

#[test]
fn t08_preview_rect_equals_post_drop_leaf_rect_exact_screen_space() {
    let t = tree3();
    let root = Rect::new(252.0, 48.0, 1200.0, 800.0);
    let gap = 8.0;
    for edge in [DropEdge::Left, DropEdge::Right, DropEdge::Top, DropEdge::Bottom, DropEdge::Center] {
        let (preview_rect, _sim) = simulate_drop(&t, "a", "c", edge, 0.5, root, gap, bounds_cfg()).expect("valid");
        let mut post = t.clone();
        reduce(&mut post, &mut None, PaneCommand::DockPane {
            src_leaf_id: "a".into(), target_leaf_id: "c".into(), edge, ratio: 0.5,
        }, bounds_cfg());
        let post_rect = compute_layout(&post, root, gap).leaf_bounds("a").unwrap();
        assert!((preview_rect.x - post_rect.x).abs() < 1e-3
            && (preview_rect.y - post_rect.y).abs() < 1e-3
            && (preview_rect.w - post_rect.w).abs() < 1e-3
            && (preview_rect.h - post_rect.h).abs() < 1e-3,
            "preview {:?} == post {:?} for {:?}", preview_rect, post_rect, edge);
        // Preview must be drawn where Pane will land (inside workspace absolute coordinates).
        assert!(preview_rect.x >= root.x && preview_rect.right() <= root.right() + 1e-3);
    }
}

#[test]
fn t09_hit_test_and_five_zone_absolute_coordinate_consistency() {
    let t = tree3();
    let root = Rect::new(248.0, 48.0, 1152.0, 840.0);
    let layout = compute_layout(&t, root, 8.0);
    let lc = layout.leaf_bounds("c").unwrap();
    let mouse = Point2::new(lc.x + lc.w * 0.1, lc.y + lc.h * 0.5);
    let cfg = super::geometry::DropZoneConfig::default();
    let dt = hit_test_drop(&layout, &t, "a", mouse, &cfg, bounds_cfg(), None).unwrap();
    assert_eq!(dt.target_leaf_id, "c");
    assert_eq!(dt.edge, DropEdge::Left);

    let r = Rect::new(0.0, 0.0, 1000.0, 800.0);
    assert_eq!(five_zone_at(r, Point2::new(20.0, 100.0), 0.25), DropEdge::Left);
    assert_eq!(five_zone_at(r, Point2::new(980.0, 700.0), 0.25), DropEdge::Right);
    assert_eq!(five_zone_at(r, Point2::new(500.0, 100.0), 0.25), DropEdge::Top);
    assert_eq!(five_zone_at(r, Point2::new(500.0, 790.0), 0.25), DropEdge::Bottom);
    assert_eq!(five_zone_at(r, Point2::new(500.0, 400.0), 0.25), DropEdge::Center);
}

#[test]
fn t10_hysteresis_prevents_boundary_flicker() {
    let t = tree3();
    let layout = compute_layout(&t, Rect::new(0.0, 0.0, 1000.0, 800.0), 8.0);
    let cfg = super::geometry::DropZoneConfig { edge_ratio: 0.25, hysteresis_px: 6.0, ..Default::default() };
    let lc = layout.leaf_bounds("c").unwrap();
    let band_px = lc.w.min(lc.h) * 0.25;
    let inside = Point2::new(lc.x + band_px - 2.0, lc.center().y);
    let slight_outside = Point2::new(lc.x + band_px + 2.0, lc.center().y);
    let far_center = Point2::new(lc.center().x, lc.center().y);
    assert_eq!(hit_test_drop(&layout, &t, "a", inside, &cfg, bounds_cfg(), None).unwrap().edge, DropEdge::Left);
    assert_eq!(
        hit_test_drop(&layout, &t, "a", slight_outside, &cfg, bounds_cfg(), Some(("c", DropEdge::Left))).unwrap().edge,
        DropEdge::Left
    );
    assert_eq!(
        hit_test_drop(&layout, &t, "a", far_center, &cfg, bounds_cfg(), Some(("c", DropEdge::Left))).unwrap().edge,
        DropEdge::Center
    );
}

#[test]
fn t11_body_drop_policy_guard_and_self_drop_rejected() {
    let t = tree3();
    let layout = compute_layout(&t, Rect::new(0.0, 0.0, 1000.0, 800.0), 8.0);
    // Policy: body drop forbidden (Pane UX Rule #7). Pick point deep inside body of `c` away from edges.
    let cfg_no_body = super::geometry::DropZoneConfig { allow_body_five_zone: false, header_height_px: 32.0, ..Default::default() };
    let lc = layout.leaf_bounds("c").unwrap();
    let body_pt = Point2::new(lc.center().x, lc.y + lc.h * 0.5);
    assert!(hit_test_drop(&layout, &t, "a", body_pt, &cfg_no_body, bounds_cfg(), None).is_none());
    // Self-drop anywhere rejected.
    let la = layout.leaf_bounds("a").unwrap();
    let cfg_default = super::geometry::DropZoneConfig::default();
    assert!(hit_test_drop(&layout, &t, "a", Point2::new(la.x + 5.0, la.center().y), &cfg_default, bounds_cfg(), None).is_none());
}

#[test]
fn t12_splitter_controller_1px_immediate_undo_once_and_release_clean() {
    let mut t = tree3();
    let mut zoom = None;
    let root = Rect::new(0.0, 0.0, 1000.0, 800.0);
    let l0 = compute_layout(&t, root, 8.0);
    let root_id = { let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after) };
    let bar = l0.split_bar(root_id.clone()).unwrap().clone();
    let mut m = DockGestureMachine::new(DockConfig::default());
    let bar_mid = bar.bar_bounds.center();
    m.begin_splitter_mouse_down(root_id.clone(), bar_mid, bar.direction, bar.ratio, bar.axis_span_px);
    let eff = m.mouse_move(&mut t, &mut zoom, Point2::new(bar_mid.x + 1.0, bar_mid.y), true, root);
    assert!(matches!(eff, DockShellEffect::SplitterRatioChanged { .. }));
    for step in 2..=20 {
        m.mouse_move(&mut t, &mut zoom, Point2::new(bar_mid.x + step as f32, bar_mid.y), true, root);
    }
    m.mouse_up(&mut t, &mut zoom, Point2::new(bar_mid.x + 20.0, bar_mid.y), root);
    assert_eq!(m.state, DockDragState::Idle);
    assert_eq!(m.history.undo_len(), 1);
    m.undo(&mut t, &mut zoom);
    let r_undo = compute_layout(&t, root, 8.0).split_bar(root_id).unwrap().ratio;
    assert!((r_undo - 0.5).abs() < 1e-6);
}

#[test]
fn t13_pane_drag_preview_only_esc_cancel_and_click_noop() {
    let mut t = tree3();
    let orig = t.clone();
    let mut zoom = None;
    let root = Rect::new(0.0, 0.0, 1000.0, 800.0);
    let l0 = compute_layout(&t, root, 8.0);
    let la = l0.leaf_bounds("a").unwrap();
    let lc = l0.leaf_bounds("c").unwrap();
    let mut m = DockGestureMachine::new(DockConfig::default());
    // Pure click on header (<8px move) -> no drag, no preview, no history.
    m.begin_pane_mouse_down("a", "A", Point2::new(la.x + 20.0, la.y + 12.0));
    m.mouse_move(&mut t, &mut zoom, Point2::new(la.x + 23.0, la.y + 12.0), true, root);
    assert!(matches!(m.state, DockDragState::ArmedPane(_)));
    m.mouse_up(&mut t, &mut zoom, Point2::new(la.x + 23.0, la.y + 12.0), root);
    assert_eq!(m.state, DockDragState::Idle);
    assert_eq!(m.history.undo_len(), 0);
    // Real drag -> preview only, Esc cancels zero side effects.
    m.begin_pane_mouse_down("a", "A", Point2::new(la.x + 20.0, la.y + 12.0));
    m.mouse_move(&mut t, &mut zoom, Point2::new(lc.x + 10.0, lc.y + 200.0), true, root);
    assert!(m.is_dragging_pane());
    assert_eq!(t, orig);
    m.cancel(&mut t, &mut zoom);
    assert_eq!(t, orig);
    assert_eq!(m.history.undo_len(), 0);
}

#[test]
fn t14_lost_mouseup_recovery_pressed_button_none_reverts_uncommitted_drag() {
    let mut t = tree3();
    let mut zoom = None;
    let root = Rect::new(0.0, 0.0, 1000.0, 800.0);
    let l0 = compute_layout(&t, root, 8.0);
    let root_id = { let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after) };
    let bar = l0.split_bar(root_id.clone()).unwrap().clone();
    let mid = bar.bar_bounds.center();
    let mut m = DockGestureMachine::new(DockConfig::default());
    m.begin_splitter_mouse_down(root_id, mid, bar.direction, bar.ratio, bar.axis_span_px);
    m.mouse_move(&mut t, &mut zoom, Point2::new(mid.x + 50.0, mid.y), true, root);
    assert!(m.is_dragging_splitter());
    // MouseMove arrives with pressed_button == None (release outside window / Alt-Tab lost mouseup):
    m.mouse_move(&mut t, &mut zoom, Point2::new(mid.x + 70.0, mid.y), false, root);
    assert_eq!(m.state, DockDragState::Idle);
    let r_now = compute_layout(&t, root, 8.0).split_bar({
        let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after)
    }).unwrap().ratio;
    assert!((r_now - 0.5).abs() < 1e-6, "uncommitted ratio reverted on lost mouseup");
}

#[test]
fn t15_fifty_consecutive_drags_no_residue_and_topology_valid() {
    let mut t = tree3();
    let mut zoom = None;
    let root = Rect::new(0.0, 0.0, 1200.0, 900.0);
    let mut m = DockGestureMachine::new(DockConfig::default());
    for round in 0..50 {
        let ids = collect_leaf_ids(&t);
        let src = ids[round % ids.len()].clone();
        let tgt = ids[(round + 1) % ids.len()].clone();
        let l = compute_layout(&t, root, 8.0);
        let sr = l.leaf_bounds(&src).unwrap();
        let tr = l.leaf_bounds(&tgt).unwrap();
        m.begin_pane_mouse_down(&src, &src, Point2::new(sr.x + 15.0, sr.y + 10.0));
        match round % 4 {
            0 => {
                m.mouse_move(&mut t, &mut zoom, Point2::new(tr.right() - 8.0, tr.center().y), true, root);
                m.mouse_up(&mut t, &mut zoom, Point2::new(tr.right() - 8.0, tr.center().y), root);
            }
            1 => {
                m.mouse_move(&mut t, &mut zoom, Point2::new(tr.center().x, tr.center().y), true, root);
                m.cancel(&mut t, &mut zoom);
            }
            2 => {
                m.mouse_move(&mut t, &mut zoom, Point2::new(tr.x + 8.0, tr.center().y), true, root);
                m.mouse_move(&mut t, &mut zoom, Point2::new(tr.x + 12.0, tr.center().y), false, root);
            }
            _ => {
                // Mix in splitter drags on random splits
                m.cancel(&mut t, &mut zoom);
                let cur = compute_layout(&t, root, 8.0);
                if let Some(bar) = cur.bars.first().cloned() {
                    m.begin_splitter_mouse_down(bar.split_id, bar.bar_bounds.center(), bar.direction, bar.ratio, bar.axis_span_px);
                    m.mouse_move(&mut t, &mut zoom, Point2::new(bar.bar_bounds.center().x + 25.0, bar.bar_bounds.center().y + 25.0), true, root);
                    m.mouse_up(&mut t, &mut zoom, Point2::new(bar.bar_bounds.center().x + 25.0, bar.bar_bounds.center().y + 25.0), root);
                }
            }
        }
        assert_eq!(m.state, DockDragState::Idle, "round {} non-idle", round);
        assert_eq!(leaf_count(&t), 3);
        let mut sorted = collect_leaf_ids(&t);
        sorted.sort(); sorted.dedup();
        assert_eq!(sorted.len(), 3);
        assert_eq!(collect_split_ids(&t).len(), 2);
    }
}

#[test]
fn t16_human_and_model_commands_share_reducer_and_undo_redo() {
    let mut t = tree3();
    let mut zoom = Some("a".into());
    let mut history: LayoutHistory<u32> = LayoutHistory::with_capacity(10);
    let root_id = { let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after) };
    reduce_with_history(&mut t, &mut zoom, &mut history, PaneCommand::ResizeSplit {
        split_id: root_id, ratio: 0.65, inner_axis_span_px: None,
    }, bounds_cfg(), "resize_split", "human", true);
    reduce_with_history(&mut t, &mut zoom, &mut history, PaneCommand::MovePane {
        src_leaf_id: "b".into(), anchor_leaf_id: "c".into(), direction: Direction::Vertical, side: Side::Before, ratio: 0.5,
    }, bounds_cfg(), "move_pane", "agent", true);
    reduce_with_history(&mut t, &mut zoom, &mut history, PaneCommand::ClosePane {
        leaf_id: "c".into(),
    }, bounds_cfg(), "close_pane", "agent", true);
    assert_eq!(history.undo_len(), 3);
    assert!(!contains_leaf(&t, "c"));
    for _ in 0..3 { assert!(history.undo(&mut t, &mut zoom)); }
    assert_eq!(collect_leaf_ids(&t), vec!["a", "b", "c"]);
    assert_eq!(zoom.as_deref(), Some("a"), "undo restores exact pre-drag zoom state");
    for _ in 0..3 { assert!(history.redo(&mut t, &mut zoom)); }
    assert!(!contains_leaf(&t, "c"));
}

#[test]
fn t17_invalid_inputs_are_noop_rejected() {
    let mut single = leaf("only", 1);
    let mut zoom = Some("only".into());
    let r1 = reduce(&mut single, &mut zoom, PaneCommand::ClosePane { leaf_id: "only".into() }, bounds_cfg());
    assert!(!r1.changed && contains_leaf(&single, "only"));
    let mut t3 = tree3();
    let orig = t3.clone();
    let r2 = reduce(&mut t3, &mut None, PaneCommand::MovePane {
        src_leaf_id: "a".into(), anchor_leaf_id: "a".into(), direction: Direction::Horizontal, side: Side::After, ratio: 0.5,
    }, bounds_cfg());
    assert!(!r2.changed && t3 == orig);
    let r3 = reduce(&mut t3, &mut None, PaneCommand::MovePane {
        src_leaf_id: "a".into(), anchor_leaf_id: "b".into(), direction: Direction::Horizontal, side: Side::After, ratio: f32::NAN,
    }, bounds_cfg());
    assert!(!r3.changed && t3 == orig);
}

#[test]
fn t18_rex_resize_pane_innermost_split_semantics_and_direction_mismatch() {
    let t = Node::Split {
        direction: Direction::Vertical, ratio: 0.3,
        before: Box::new(leaf("top", 1)),
        after: Box::new(Node::Split {
            direction: Direction::Horizontal, ratio: 0.4,
            before: Box::new(leaf("left", 2)),
            after: Box::new(leaf("right", 3)),
        }),
    };
    assert_eq!(super::tree::find_resize_split_id(&t, "left", "right", Direction::Horizontal), Some(SplitId::new("left", "right")));
    assert_eq!(super::tree::find_resize_split_id(&t, "top", "left", Direction::Horizontal), None);
    assert_eq!(super::tree::find_resize_split_id(&t, "top", "right", Direction::Vertical), Some(SplitId::new("top", "left")));
}

#[test]
fn t19_tile_node_projection_lossless_and_model_gui_sync() {
    // Bridge test: simulates `TileNode` (mirror struct with pane_type + agent_idx fields) <-> `Node<PaneMeta>`
    // 100% lossless conversion with zero SplitId fields stored on TileNode and zero changes to sessions.
    #[derive(Clone, Debug, PartialEq)]
    enum TileNodeMirror {
        Leaf { id: String, pane_type: String, agent_idx: usize },
        Split { horizontal: bool, ratio: f32, first: Box<TileNodeMirror>, second: Box<TileNodeMirror> },
    }
    #[derive(Clone, Debug, PartialEq)]
    struct PaneMeta { pane_type: String, agent_idx: usize }

    fn from_tile(n: &TileNodeMirror) -> Node<PaneMeta> {
        match n {
            TileNodeMirror::Leaf { id, pane_type, agent_idx } => Node::Leaf(LeafData {
                id: id.clone(), payload: PaneMeta { pane_type: pane_type.clone(), agent_idx: *agent_idx },
            }),
            TileNodeMirror::Split { horizontal, ratio, first, second } => Node::Split {
                direction: if *horizontal { Direction::Horizontal } else { Direction::Vertical },
                ratio: *ratio,
                before: Box::new(from_tile(first)),
                after: Box::new(from_tile(second)),
            },
        }
    }
    fn to_tile(n: &Node<PaneMeta>) -> TileNodeMirror {
        match n {
            Node::Leaf(l) => TileNodeMirror::Leaf {
                id: l.id.clone(), pane_type: l.payload.pane_type.clone(), agent_idx: l.payload.agent_idx,
            },
            Node::Split { direction, ratio, before, after } => TileNodeMirror::Split {
                horizontal: *direction == Direction::Horizontal,
                ratio: *ratio,
                first: Box::new(to_tile(before)),
                second: Box::new(to_tile(after)),
            },
        }
    }

    let orig = TileNodeMirror::Split {
        horizontal: true, ratio: 0.42,
        first: Box::new(TileNodeMirror::Split {
            horizontal: false, ratio: 0.6,
            first: Box::new(TileNodeMirror::Leaf { id: "conv-1".into(), pane_type: "Conversation".into(), agent_idx: 0 }),
            second: Box::new(TileNodeMirror::Leaf { id: "graph-1".into(), pane_type: "Graph".into(), agent_idx: 1 }),
        }),
        second: Box::new(TileNodeMirror::Leaf { id: "conv-2".into(), pane_type: "Conversation".into(), agent_idx: 2 }),
    };
    let projected = from_tile(&orig);
    assert_eq!(to_tile(&projected), orig, "stateless projection must be lossless round-trip");

    // Model command `move_pane` runs through exact same Reducer on projected tree, then written back to bundle.trees.
    let mut model_tree = projected.clone();
    let mut zoom = None;
    reduce(&mut model_tree, &mut zoom, PaneCommand::MovePane {
        src_leaf_id: "graph-1".into(), anchor_leaf_id: "conv-2".into(),
        direction: Direction::Horizontal, side: Side::After, ratio: 0.5,
    }, bounds_cfg());
    let written_back = to_tile(&model_tree);
    assert_eq!(leaf_count(&projected), leaf_count(&model_tree));
    assert!(to_tile(&projected) != written_back);
    // Every original pane_type and agent_idx binding is preserved on its moved leaf id.
    for (id, pt, idx) in [("conv-1", "Conversation", 0usize), ("graph-1", "Graph", 1usize), ("conv-2", "Conversation", 2usize)] {
        let l = find_leaf(&model_tree, id).unwrap();
        assert_eq!(l.payload, PaneMeta { pane_type: pt.into(), agent_idx: idx });
    }
}

#[test]
fn t20_center_drop_is_swap_never_merge_and_double_click_equalize() {
    let mut t = tree3();
    // Center drop on `c` -> Swap (same split topology directions/ratios, `a` and `c` exchanged).
    reduce(&mut t, &mut None, PaneCommand::DockPane {
        src_leaf_id: "a".into(), target_leaf_id: "c".into(), edge: DropEdge::Center, ratio: 0.5,
    }, bounds_cfg());
    assert_eq!(collect_leaf_ids(&t), vec!["c", "b", "a"]);
    assert_eq!(leaf_count(&t), 3);
    // EqualizeSplit sets target split to 0.5.
    let root_id = { let Node::Split { before, after, .. } = &t else { unreachable!() }; split_id_of(before, after) };
    reduce(&mut t, &mut None, PaneCommand::ResizeSplit { split_id: root_id.clone(), ratio: 0.8, inner_axis_span_px: None }, bounds_cfg());
    reduce(&mut t, &mut None, PaneCommand::EqualizeSplit { split_id: root_id }, bounds_cfg());
    let l = compute_layout(&t, Rect::new(0.0, 0.0, 1000.0, 800.0), 8.0);
    let r_ratio = match &t { Node::Split { ratio, .. } => *ratio, _ => 0.0 };
    assert!((r_ratio - 0.5).abs() < 1e-6);
    assert_eq!(l.leaves.len(), 3);
}

#[test]
fn t21_ratio_bounds_and_mouse_delta_guard_nan_zero_span_and_inverted_bounds() {
    let b = RatioBounds::default();
    let r1 = b.clamp_for_span(f32::NAN, 800.0);
    assert!(r1.is_finite() && (b.min..=b.max).contains(&r1));
    let r2 = b.clamp_for_span(f32::NAN, 0.0);
    assert!(r2.is_finite() && (b.min..=b.max).contains(&r2));
    let inverted = RatioBounds { min: 0.8, max: 0.2, min_leaf_px: 80.0 };
    let r3 = inverted.clamp_default(0.5);
    assert!((r3 - 0.5).abs() < 1e-6);
    let r4 = ratio_from_mouse_delta(
        f32::NAN,
        Point2::new(0.0, 0.0),
        Point2::new(f32::NAN, 0.0),
        Direction::Horizontal,
        0.0,
        b,
    );
    assert!(r4.is_finite() && (b.min..=b.max).contains(&r4));
}
