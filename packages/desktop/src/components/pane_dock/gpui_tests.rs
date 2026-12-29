//! GPUI end-to-end integration tests for PaneDock (uses `TestAppContext` + `VisualTestContext`).
//! Enabled only under `#[cfg(all(test, feature = "test-support"))]` via `mod.rs`.

use gpui_kit::{
    point, px, size, App, Modifiers, MouseButton, TestAppContext, VisualTestContext,
};

use super::bridge::from_tile_node;
use super::geometry::{compute_layout, Rect};
use super::DragState;
use crate::state::{PaneType, PrimeAgentApp, TileNode};

fn pump(wcx: &mut VisualTestContext) {
    for _ in 0..2 {
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
    }
}

fn fixture_session(name: &str) -> crate::mock::AgentSessionData {
    let mut s = crate::mock::AgentSessionData::new_pending(name, "C:\\test-work");
    s.role = crate::mock::AgentRole::Root;
    s.status = crate::mock::AgentStatus::Idle;
    s.model = "test/model".to_string();
    s
}

fn setup_app<'a>(cx: &'a mut TestAppContext) -> (gpui_kit::Entity<PrimeAgentApp>, &'a mut VisualTestContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1280.0), px(800.0)));
    app_ent.update(wcx, |app, cx| {
        app.sidebar_open = false;
        app.sessions = vec![fixture_session("root-a"), fixture_session("child-b")];
        app.settings_open = false;
        app.open_dropdown = None;
        // 4-leaf tree:
        // Root Split(horizontal, 0.5):
        //   first:  Split(vertical, 0.5): conv-a (top-left), tool-b (bottom-left, Inspect)
        //   second: Split(vertical, 0.5): tool-c (top-right, Trace), tool-d (bottom-right, Graph)
        let leaf = |id: &str, pt: PaneType, ai: usize| TileNode::Leaf {
            id: id.to_string(),
            pane_type: pt,
            agent_idx: ai,
        };
        app.bundle.trees[app.preset_idx] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Split {
                horizontal: false,
                ratio: 0.5,
                first: Box::new(leaf("conv-a", PaneType::Conversation, 0)),
                second: Box::new(leaf("tool-b", PaneType::Inspect, 0)),
            }),
            second: Box::new(TileNode::Split {
                horizontal: false,
                ratio: 0.5,
                first: Box::new(leaf("tool-c", PaneType::Trace, 1)),
                second: Box::new(leaf("tool-d", PaneType::Graph, 1)),
            }),
        };
        app.zoomed_leaf = None;
        app.layout_history.clear();
        app.pane_dock.drag_state = DragState::Idle;
        app.pane_dock.drag_before_snapshot = None;
        cx.notify();
    });
    pump(wcx);
    (app_ent, wcx)
}

fn left_first_leaf_width(app: &PrimeAgentApp) -> f32 {
    let rb = app.pane_dock.root_bounds;
    let layout = compute_layout(&from_tile_node(&app.bundle.trees[app.preset_idx]), rb, app.pane_dock.gap_px);
    layout.leaf_bounds("conv-a").expect("conv-a leaf bounds").w
}

fn extract_first_ratio(t: &TileNode) -> f32 {
    match t {
        TileNode::Split { ratio, .. } => *ratio,
        _ => panic!("expected root split"),
    }
}

/// Requirement 1: dragging a splitter by 50px moves the leaf width by exactly 50px (< 2px error),
/// with smooth intermediate steps (no 20px-per-1px jump, no 1x1 span scaling).
#[gpui_kit::test]
fn e2e_pane_dock_splitter_drag_50px_exact_and_smooth(cx: &mut TestAppContext) {
    let (app_ent, wcx) = setup_app(cx);
    // Root horizontal split has split id (leftmost(before)="conv-a", leftmost(after)="tool-c").
    let bar_key = "dock-split:conv-a|tool-c";
    let bar_b = wcx.debug_bounds(bar_key).expect("root vertical splitter bar bounds");
    let start = bar_b.center();
    let w0 = app_ent.read_with(wcx, |a, _| left_first_leaf_width(a));
    let rb_w = app_ent.read_with(wcx, |a, _| a.pane_dock.root_bounds.w);
    assert!(rb_w > 800.0, "root_bounds must be the real workspace width (got {rb_w}), never 1x1");

    wcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    wcx.update(|w, cx| { w.refresh(); w.draw(cx).clear(cx); });
    wcx.run_until_parked();

    let mut widths = Vec::new();
    for step in 1..=10 {
        let dx = 5.0 * step as f32; // 10 steps x 5px = 50px total
        wcx.simulate_mouse_move(
            point(px(f32::from(start.x) + dx), start.y),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        wcx.update(|w, cx| { w.refresh(); w.draw(cx).clear(cx); });
        wcx.run_until_parked();
        widths.push(app_ent.read_with(wcx, |a, _| left_first_leaf_width(a)));
    }

    wcx.simulate_mouse_up(
        point(px(f32::from(start.x) + 50.0), start.y),
        MouseButton::Left,
        Modifiers::default(),
    );
    pump(wcx);

    let final_w = app_ent.read_with(wcx, |a, _| left_first_leaf_width(a));
    println!("splitter 50px drag: w0={w0}, final_w={final_w}, widths={widths:?}");
    assert!((final_w - w0 - 50.0).abs() < 2.0, "50px mouse drag must change leaf width by 50px +/-2px, got delta {}", final_w - w0);

    // Check intermediate monotonic increments: each 5px step should move width by ~5px (within 2px), never 20px.
    let mut prev = w0;
    for (i, &w) in widths.iter().enumerate() {
        let step_delta = w - prev;
        assert!((step_delta - 5.0).abs() < 2.0, "step {} delta must be ~5px (smooth 1:1), got {step_delta}", i + 1);
        prev = w;
    }

    // Exactly one Undo entry recorded for the whole gesture, and state returned to Idle.
    app_ent.read_with(wcx, |a, _| {
        assert!(a.pane_dock.is_idle(), "drag controller must be Idle after mouse up");
        assert_eq!(a.layout_history.len(), 1, "exactly one layout_history entry for one splitter drag");
    });
}

/// Requirement 1b: outside-window release cancels cleanly (state Idle, tree unchanged).
#[gpui_kit::test]
fn e2e_pane_dock_outside_window_release_cleans_state(cx: &mut TestAppContext) {
    let (app_ent, wcx) = setup_app(cx);
    let before_tree = app_ent.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    let bar_b = wcx.debug_bounds("dock-split:conv-a|tool-c").expect("root splitter bounds");
    let start = bar_b.center();
    wcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    wcx.simulate_mouse_move(point(px(-60.0), start.y), Some(MouseButton::Left), Modifiers::default());
    wcx.update(|w, cx| { w.refresh(); w.draw(cx).clear(cx); });
    wcx.run_until_parked();
    wcx.simulate_mouse_up(point(px(-60.0), start.y), MouseButton::Left, Modifiers::default());
    pump(wcx);

    app_ent.read_with(wcx, |a, _| {
        assert!(a.pane_dock.is_idle(), "outside release must clear drag state");
        let after_tree = format!("{:?}", a.bundle.trees[a.preset_idx]);
        assert_eq!(after_tree, before_tree, "outside release must revert tree/ratio");
        assert!(a.layout_history.is_empty(), "canceled drag must not push Undo history");
    });
}

/// Requirement 2: drag a tool Pane header (Trace) to the right half of another Pane:
/// preview activates, drop restructures the real tree topology, clears preview, and clears zoom.
#[gpui_kit::test]
fn e2e_pane_dock_header_drag_to_right_half_restructures_tree(cx: &mut TestAppContext) {
    let (app_ent, wcx) = setup_app(cx);
    // Set zoomed_leaf to prove drag/drop auto-unzooms.
    app_ent.update(wcx, |a, cx| {
        a.zoomed_leaf = Some("tool-c".to_string());
        cx.notify();
    });
    pump(wcx);

    // Tool header grip handle for tool-c (Trace) must exist while tool-c is zoomed.
    let grip = wcx.debug_bounds("pane-head-grip-tool-c").expect("Trace tool header grip handle must exist");
    // While zoomed into tool-c, sibling Graph pane tool-d is not rendered; it reappears after unzoom below.
    assert!(wcx.debug_bounds("pane-head-drag-tool-d").is_none(), "Graph pane is hidden while zoomed into tool-c");

    // Turn zoom off before computing target coordinates? No: first small move auto-unzooms.
    // First move to center of workspace (away from target right-half edge band) to trigger unzoom, then move to right half of tool-b (Inspect).
    let before_tree = app_ent.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    let start = grip.center();
    wcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    wcx.simulate_mouse_move(point(px(f32::from(start.x) + 20.0), start.y + px(20.0)), Some(MouseButton::Left), Modifiers::default());
    pump(wcx);

    let is_unzoomed = app_ent.read_with(wcx, |a, _| a.zoomed_leaf.is_none());
    assert!(is_unzoomed, "dragging past threshold must automatically unzoom");
    pump(wcx);
    assert!(wcx.debug_bounds("pane-head-drag-tool-d").is_some(), "Graph header must have drag spacer after unzoom");
    assert!(wcx.debug_bounds("pane-head-grip-tool-d").is_some(), "Graph header must have drag grip after unzoom");

    // After unzoom, compute real full-tree layout from root_bounds and find right-half point of target leaf "tool-b".
    let (target_pt, expected_preview) = app_ent.read_with(wcx, |a, _| {
        let rb = a.pane_dock.root_bounds;
        let ntree = from_tile_node(&a.bundle.trees[a.preset_idx]);
        let layout = compute_layout(&ntree, rb, a.pane_dock.gap_px);
        let tb = layout.leaf_bounds("tool-b").expect("tool-b bounds");
        // Right band center: 90% across target width, middle vertically (outside header band).
        let mp = point(px(tb.x + tb.w * 0.90), px(tb.y + tb.h * 0.55));
        let cfg = a.pane_dock.config.zone_config();
        let dt = super::geometry::hit_test_drop(
            &layout, &ntree, "tool-c",
            super::geometry::Point2::new(f32::from(mp.x), f32::from(mp.y)),
            &cfg, a.pane_dock.config.ratio_bounds(), None,
        ).expect("valid drop target on right half of tool-b");
        (mp, dt.preview_bounds)
    });

    wcx.simulate_mouse_move(target_pt, Some(MouseButton::Left), Modifiers::default());
    pump(wcx);

    // Assert preview state is active and matches computed target geometry.
    let preview = app_ent.read_with(wcx, |a, _| match &a.pane_dock.drag_state {
        DragState::PaneDragging { target: Some(t), .. } => Some((t.target_leaf_id.clone(), t.edge, t.preview_bounds)),
        other => panic!("expected PaneDragging with active target, got {other:?}"),
    }).unwrap();
    assert_eq!(preview.0, "tool-b");
    assert_eq!(preview.1, super::tree::DropEdge::Right);
    assert!((preview.2.x - expected_preview.x).abs() < 0.5);
    assert!((preview.2.w - expected_preview.w).abs() < 0.5);

    // Release to commit.
    wcx.simulate_mouse_up(target_pt, MouseButton::Left, Modifiers::default());
    pump(wcx);

    app_ent.read_with(wcx, |a, _| {
        assert!(a.pane_dock.is_idle(), "drag state and preview must be cleared on drop");
        assert!(a.zoomed_leaf.is_none(), "drop must leave zoom cleared");
        let after_tree = format!("{:?}", a.bundle.trees[a.preset_idx]);
        assert_ne!(after_tree, before_tree, "drop must really change layout tree topology");
        assert_eq!(a.layout_history.len(), 1, "pane drop records exactly one Undo snapshot");
        // Real post-drop screen position of moved leaf "tool-c" must equal preview rect 1:1!
        let rb = a.pane_dock.root_bounds;
        let ntree = from_tile_node(&a.bundle.trees[a.preset_idx]);
        let layout = compute_layout(&ntree, rb, a.pane_dock.gap_px);
        let landed = layout.leaf_bounds("tool-c").expect("landed tool-c bounds");
        assert!((landed.x - preview.2.x).abs() < 0.5, "landed x {} must equal preview x {}", landed.x, preview.2.x);
        assert!((landed.y - preview.2.y).abs() < 0.5, "landed y {} must equal preview y {}", landed.y, preview.2.y);
        assert!((landed.w - preview.2.w).abs() < 0.5, "landed w {} must equal preview w {}", landed.w, preview.2.w);
        assert!((landed.h - preview.2.h).abs() < 0.5, "landed h {} must equal preview h {}", landed.h, preview.2.h);
    });
}

/// Requirement 3: pressing Escape during a pane drag cancels cleanly without changing tree.
#[gpui_kit::test]
fn e2e_pane_dock_escape_cancels_drag_without_tree_change(cx: &mut TestAppContext) {
    let (app_ent, wcx) = setup_app(cx);
    let before_tree = app_ent.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    let spacer = wcx.debug_bounds("pane-head-drag-conv-a").expect("conversation header drag spacer");
    let start = spacer.center();

    wcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    wcx.simulate_mouse_move(point(px(f32::from(start.x) + 60.0), start.y + px(40.0)), Some(MouseButton::Left), Modifiers::default());
    pump(wcx);
    app_ent.read_with(wcx, |a, _| {
        assert!(matches!(a.pane_dock.drag_state, DragState::PaneDragging { .. }), "must be in PaneDragging before Esc");
    });

    wcx.simulate_keystrokes("escape");
    pump(wcx);

    app_ent.read_with(wcx, |a, _| {
        assert!(a.pane_dock.is_idle(), "Esc must clear drag state");
        assert!(a.pane_dock.drag_before_snapshot.is_none(), "Esc must clear pending snapshot");
        let after_tree = format!("{:?}", a.bundle.trees[a.preset_idx]);
        assert_eq!(after_tree, before_tree, "Esc cancel must leave layout tree unchanged");
        assert!(a.layout_history.is_empty(), "Esc cancel must not push Undo history");
    });
}

/// Model `MovePane` shares the unified Reducer and produces exactly 1 Undo entry (no double push).
#[gpui_kit::test]
fn e2e_pane_dock_model_move_pane_single_undo_and_unzoom(cx: &mut TestAppContext) {
    let (app_ent, wcx) = setup_app(cx);
    app_ent.update(wcx, |a, cx| {
        a.zoomed_leaf = Some("conv-a".to_string());
        let before = a.layout_history.len();
        let v = crate::agent_gui::execute_gui_command(
            a,
            "move_pane",
            &serde_json::json!({"source_id": "conv-a", "target_id": "tool-c", "edge": "right"}),
            "agent:test",
            cx,
        );
        assert_ne!(v.get("ok").and_then(|x| x.as_bool()), Some(false), "model MovePane should succeed: {v}");
        assert_eq!(a.layout_history.len(), before + 1, "MovePane must push exactly one Undo entry");
        assert!(a.zoomed_leaf.is_none(), "model MovePane must auto-unzoom via Reducer");
    });
}
