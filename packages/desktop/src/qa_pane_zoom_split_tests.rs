//! Integration tests for pane maximize/restore (`zoomed_leaf`) and local quick-split buttons.

use gpui_kit::{px, size, App, Modifiers, TestAppContext, VisualTestContext};

use crate::mock::{AgentRole, AgentStatus, AgentSessionData};
use crate::state::{PaneType, PrimeAgentApp, TileNode};

fn fixture_session(name: &str) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, "C:\\test-work");
    s.role = AgentRole::Root;
    s.status = AgentStatus::Idle;
    s.model = "test/model".to_string();
    s
}

fn leaf(id: &str, pane_type: PaneType, agent_idx: usize) -> TileNode {
    TileNode::Leaf { id: id.to_string(), pane_type, agent_idx }
}

fn two_pane_tree() -> TileNode {
    TileNode::Split {
        horizontal: true,
        ratio: 0.5,
        first: Box::new(leaf("conv-a", PaneType::Conversation, 0)),
        second: Box::new(leaf("conv-b", PaneType::Conversation, 1)),
    }
}

fn tool_two_pane_tree() -> TileNode {
    TileNode::Split {
        horizontal: true,
        ratio: 0.5,
        first: Box::new(leaf("conv-a", PaneType::Conversation, 0)),
        second: Box::new(leaf("tool-inspect", PaneType::Inspect, 0)),
    }
}

fn setup_env(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
}

fn mount_app<'a>(
    cx: &'a mut TestAppContext,
    tree: TileNode,
) -> (gpui_kit::Entity<PrimeAgentApp>, &'a mut VisualTestContext) {
    setup_env(cx);
    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1280.0), px(800.0)));
    app_ent.update(wcx, |app, _| {
        app.sidebar_open = false;
        app.sessions = vec![fixture_session("root-a"), fixture_session("root-b")];
        app.settings_open = false;
        app.open_dropdown = None;
        app.preset_idx = 0;
        app.bundle.trees[0] = tree;
        app.zoomed_leaf = None;
        app.bindings.insert("conv-a".to_string(), 0);
        app.bindings.insert("conv-b".to_string(), 1);
    });
    pump(wcx);
    (app_ent, wcx)
}

fn pump(wcx: &mut VisualTestContext) {
    for _ in 0..3 {
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
    }
}

fn click_selector(wcx: &mut VisualTestContext, selector: &str) -> bool {
    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    if let Some(b) = wcx.debug_bounds(leaked) {
        wcx.simulate_click(b.center(), Modifiers::default());
        true
    } else {
        false
    }
}

fn leaf_bounds(wcx: &mut VisualTestContext, leaf_id: &str) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
    let leaked: &'static str = Box::leak(leaf_id.to_string().into_boxed_str());
    wcx.debug_bounds(leaked)
}

#[gpui_kit::test]
fn maximize_restore_zoomed_leaf_and_escape(cx: &mut TestAppContext) {
    let (app_ent, wcx) = mount_app(cx, two_pane_tree());

    // Baseline: two panes side-by-side, each roughly half of the workspace width.
    let ba = leaf_bounds(wcx, "conv-a").expect("conv-a rendered");
    let bb = leaf_bounds(wcx, "conv-b").expect("conv-b rendered");
    assert!(ba.size.width > px(100.0) && bb.size.width > px(100.0));
    assert!(ba.size.width < px(700.0), "unzoomed conv-a width {} must be < 700", f32::from(ba.size.width));

    // Clicking the pane-zoom button maximizes that pane via zoom_leaf.
    assert!(click_selector(wcx, "pane-zoom-conv-a"), "pane-zoom-conv-a must be rendered");
    pump(wcx);
    app_ent.read_with(wcx, |app, _| {
        assert_eq!(app.zoomed_leaf.as_deref(), Some("conv-a"));
    });
    assert!(leaf_bounds(wcx, "conv-b").is_none(), "conv-b must not be rendered while conv-a is zoomed");
    let zba = leaf_bounds(wcx, "conv-a").expect("zoomed conv-a rendered");
    assert!(zba.size.width > px(1100.0), "zoomed pane must fill workspace width, got {}", f32::from(zba.size.width));

    // Clicking the same button restores the full tree (minimize icon path).
    assert!(click_selector(wcx, "pane-zoom-conv-a"), "zoomed pane-zoom-conv-a must be rendered");
    pump(wcx);
    app_ent.read_with(wcx, |app, _| {
        assert!(app.zoomed_leaf.is_none());
    });
    assert!(leaf_bounds(wcx, "conv-a").is_some());
    assert!(leaf_bounds(wcx, "conv-b").is_some(), "conv-b must come back after restore");

    // Escape must exit zoom (not swallowed by escape_pane_dock).
    app_ent.update(wcx, |app, cx| app.zoom_leaf("conv-b", cx));
    pump(wcx);
    assert!(leaf_bounds(wcx, "conv-a").is_none(), "conv-a hidden while conv-b zoomed");
    wcx.simulate_keystrokes("escape");
    pump(wcx);
    app_ent.read_with(wcx, |app, _| {
        assert!(app.zoomed_leaf.is_none(), "Escape must clear zoomed_leaf");
    });
    assert!(leaf_bounds(wcx, "conv-a").is_some(), "conv-a must reappear after Escape restore");

    // Stale zoomed_leaf pointing to a closed/nonexistent leaf must fall back to full tree.
    app_ent.update(wcx, |app, cx| {
        app.zoomed_leaf = Some("nonexistent-leaf".to_string());
        cx.notify();
    });
    pump(wcx);
    assert!(leaf_bounds(wcx, "conv-a").is_some());
    assert!(leaf_bounds(wcx, "conv-b").is_some());
}

#[gpui_kit::test]
fn quick_split_buttons_render_and_split_clicked_leaf_only(cx: &mut TestAppContext) {
    let tree = tool_two_pane_tree();
    let (app_ent, wcx) = mount_app(cx, tree);

    // Only Conversation pane gets quick-split buttons.
    assert!(wcx.debug_bounds("pane-split-right-conv-a").is_some(), "Split right button on conv pane");
    assert!(wcx.debug_bounds("pane-split-down-conv-a").is_some(), "Split down button on conv pane");
    assert!(wcx.debug_bounds("pane-split-right-tool-inspect").is_none(), "no Split right on tool pane");
    assert!(wcx.debug_bounds("pane-split-down-tool-inspect").is_none(), "no Split down on tool pane");

    // Even when conv-b (not in tree) / focus is elsewhere, clicking conv-a's Split right splits conv-a.
    let before_leaves = app_ent.read_with(wcx, |a, _| crate::layout::count_leaves(&a.bundle.trees[0]));
    assert_eq!(before_leaves, 2);
    assert!(click_selector(wcx, "pane-split-right-conv-a"));
    pump(wcx);

    let tree_after_r = app_ent.read_with(wcx, |a, _| a.bundle.trees[0].clone());
    assert_eq!(crate::layout::count_leaves(&tree_after_r), 3, "leaf count +1 after Split right");
    // conv-a was replaced by a Split with horizontal = true containing conv-a and the new leaf.
    match &tree_after_r {
        TileNode::Split { first, .. } => match first.as_ref() {
            TileNode::Split { horizontal, first: inner_first, .. } => {
                assert!(*horizontal, "Split right must create horizontal:true Split (left/right)");
                assert!(matches!(inner_first.as_ref(), TileNode::Leaf { id, .. } if id == "conv-a"));
            }
            _ => panic!("expected conv-a replaced by a Split"),
        },
        _ => panic!("expected root split preserved"),
    }

    // Split down on the new conv-a leaf produces horizontal = false (top/bottom).
    assert!(click_selector(wcx, "pane-split-down-conv-a"));
    pump(wcx);
    let tree_after_d = app_ent.read_with(wcx, |a, _| a.bundle.trees[0].clone());
    assert_eq!(crate::layout::count_leaves(&tree_after_d), 4, "leaf count +1 after Split down");
    match &tree_after_d {
        TileNode::Split { first, .. } => match first.as_ref() {
            TileNode::Split { first: inner_first, .. } => match inner_first.as_ref() {
                TileNode::Split { horizontal, .. } => assert!(!*horizontal, "Split down must create horizontal:false Split"),
                _ => panic!("expected conv-a replaced by vertical Split"),
            },
            _ => panic!("expected nested Split"),
        },
        _ => panic!("expected root split preserved"),
    }

    // New leaf ids are bound to a real session index.
    app_ent.read_with(wcx, |app, _| {
        for (lid, idx) in &app.bindings {
            if lid.starts_with("split-r-") || lid.starts_with("split-d-") {
                assert!(*idx < app.sessions.len(), "binding session idx in range");
            }
        }
    });

    // Unbounded quick split: repeated splits past 6 leaves succeed cleanly without panicking.
    for _ in 0..5 {
        let changed = app_ent.update(wcx, |app, cx| {
            app.split_leaf_local("conv-a", true, cx)
        });
        assert!(changed, "quick split should keep succeeding past 6 leaves");
    }
    pump(wcx);
    let count = app_ent.read_with(wcx, |a, _| crate::layout::count_leaves(&a.bundle.trees[0]));
    assert_eq!(count, 9, "quick split must not cap total leaves at 6 (4 + 5 = 9)");

    // Splitting while zoomed clears zoomed_leaf so both new panes are shown.
    app_ent.update(wcx, |app, cx| {
        app.bundle.trees[0] = two_pane_tree();
        app.zoomed_leaf = Some("conv-a".to_string());
        assert!(app.split_leaf_local("conv-a", true, cx));
    });
    assert!(app_ent.read_with(wcx, |a, _| a.zoomed_leaf.is_none()));
}
