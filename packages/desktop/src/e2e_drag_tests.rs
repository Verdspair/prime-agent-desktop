#![cfg(all(test, feature = "test-support"))]

use gpui_kit::{point, px, MouseButton, Modifiers, TestAppContext};
use serde_json::json;

use crate::components::verbosity::{Verbosity};
use crate::components::verbosity_pill::{
    is_verbosity_menu_open, set_verbosity_menu_open,
};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
use crate::state::PrimeAgentApp;

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
    set_verbosity_menu_open(false);
    crate::components::trace_panel::set_waterfall_view_mode(false);
}

fn fixture_session(name: &str) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, "C:\\test-work");
    s.role = AgentRole::Root;
    s.status = AgentStatus::Idle;
    s.model = "test/model".to_string();
    s
}

fn redraw(app_entity: &gpui_kit::Entity<PrimeAgentApp>, cx: &mut gpui_kit::VisualTestContext) {
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
    let _ = app_entity;
}

#[gpui_kit::test]
fn verbosity_pill_dropdown_position_and_select_e2e(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

    app_entity.update(cx, |a, cx| {
        a.preset_idx = 0; // focus preset: left conversation, right trace
        a.verbosity = Verbosity::Details;
        a.sidebar_open = false;
        cx.notify();
    });
    redraw(&app_entity, cx);

    let pill_bounds = cx.debug_bounds("verbosity-pill-btn").expect("verbosity pill button bounds");
    cx.simulate_click(pill_bounds.center(), Modifiers::default());
    redraw(&app_entity, cx);

    assert!(is_verbosity_menu_open(), "menu should open after clicking Details pill");

    let panel_b = cx.debug_bounds("verbosity-dropdown-menu-panel").expect("dropdown menu panel bounds");
    let collapsed_b = cx.debug_bounds("verbosity-opt-bounds-Collapsed").expect("Collapsed option bounds");
    let details_b = cx.debug_bounds("verbosity-opt-bounds-Details").expect("Details option bounds");
    let expanded_b = cx.debug_bounds("verbosity-opt-bounds-Expanded").expect("Expanded option bounds");

    println!(
        "VERB_E2E pill={:?} panel={:?} collapsed={:?} details={:?} expanded={:?}",
        pill_bounds, panel_b, collapsed_b, details_b, expanded_b
    );

    // Width 150px and directly below pill, right edge aligned with pill right edge (within snap tolerance).
    let pw: f32 = panel_b.size.width.into();
    assert!((pw - 150.0).abs() < 1.5, "menu width must be ~150px, got {}", pw);

    let gap_y: f32 = (panel_b.origin.y - pill_bounds.bottom()).into();
    assert!((gap_y - 4.0).abs() < 2.0, "menu must appear directly below pill (~4px gap), got {}", gap_y);

    let right_diff: f32 = (panel_b.right() - pill_bounds.right()).into();
    assert!(right_diff.abs() < 2.0, "menu right edge must align with pill right edge, diff={}", right_diff);
    let px_left_diff: f32 = (panel_b.left() - (pill_bounds.right() - px(150.0))).into();
    assert!(px_left_diff.abs() < 2.0, "menu left edge must be right_edge - 150px, diff={}", px_left_diff);

    // All three rows rendered completely in order with full row height.
    let ch_h: f32 = collapsed_b.size.height.into();
    let dh_h: f32 = details_b.size.height.into();
    let eh_h: f32 = expanded_b.size.height.into();
    assert!(ch_h >= 25.0 && dh_h >= 25.0 && eh_h >= 25.0, "all rows fully rendered (>=26px), got {}, {}, {}", ch_h, dh_h, eh_h);
    assert!(collapsed_b.origin.y < details_b.origin.y && details_b.origin.y < expanded_b.origin.y, "rows stacked in order");
    assert!(panel_b.bottom() >= expanded_b.bottom(), "Expanded row fully inside menu panel");

    // Select Expanded -> app.verbosity changes to All and menu closes.
    cx.simulate_click(expanded_b.center(), Modifiers::default());
    redraw(&app_entity, cx);
    let v_after = app_entity.read_with(cx, |a, _| {
        let lid = a.primary_conversation_leaf_id().unwrap_or_default();
        crate::components::pane_local_state::effective_verbosity_for(&lid, a.verbosity)
    });
    assert_eq!(v_after, Verbosity::All, "clicking Expanded sets pane verbosity to All");
    assert!(!is_verbosity_menu_open(), "menu closes after selecting option");

    // Re-open and close via Escape.
    let pill_b2 = cx.debug_bounds("verbosity-pill-btn").expect("pill bounds after select");
    cx.simulate_click(pill_b2.center(), Modifiers::default());
    redraw(&app_entity, cx);
    assert!(is_verbosity_menu_open(), "menu re-opens");
    cx.simulate_keystrokes("escape");
    redraw(&app_entity, cx);
    assert!(!is_verbosity_menu_open(), "Escape closes verbosity menu");

    // Re-open and close via outside click.
    let pill_b3 = cx.debug_bounds("verbosity-pill-btn").expect("pill bounds 3");
    cx.simulate_click(pill_b3.center(), Modifiers::default());
    redraw(&app_entity, cx);
    assert!(is_verbosity_menu_open(), "menu re-opens for outside-click test");
    let outside_pt = point(px(30.), pill_b3.bottom() + px(200.));
    cx.simulate_click(outside_pt, Modifiers::default());
    redraw(&app_entity, cx);
    assert!(!is_verbosity_menu_open(), "outside click closes verbosity menu");
}

#[gpui_kit::test]
fn trace_internal_note_filter_and_summary_and_waterfall_e2e(cx: &mut TestAppContext) {
    setup(cx);
    // Pure bridge_state filter check for [python-state notes.
    for role in ["custom", "system"] {
        let blocks = crate::bridge_state::convert_history_message(&json!({
            "role": role,
            "content": "[python-state-abc123] internal harness note"
        }));
        assert!(blocks.is_empty(), "bridge_state must filter [python-state notes for role {}", role);
    }

    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

    app_entity.update(cx, |a, cx| {
        a.preset_idx = 0;
        a.sidebar_open = false;
        let mut s = fixture_session("trace-agent");
        s.blocks = vec![
            Block::AssistantText {
                text: "**Hello** `world` [link](https://example.com) with _markdown_ and more text here to make it long enough to truncate cleanly.".into(),
            },
            Block::AssistantText { text: "[python-state-999] internal note".into() },
            Block::UserText { text: "[python-state-888] user internal note".into(), time: "12:00".into() },
            Block::Thinking { text: "**Planning** steps".into() },
        ];
        a.sessions = vec![s];
        a.focus_agent_idx = 0;
        a.leaf_tool_tabs.insert("focus-trace".to_string(), 1); // Trace tab
        cx.notify();
    });
    redraw(&app_entity, cx);

    // Trace leaf exists and Trace panel toolbar rendered.
    let _leaf_b = cx.debug_bounds("focus-trace").expect("trace leaf bounds");
    let wf_btn = cx.debug_bounds("trace-waterfall-toggle-0").expect("activity waterfall toggle button bounds");

    // blk-0 (clean Assistant) and blk-3 (Thinking) exist; filtered blocks blk-1 / blk-2 produce no Trace rows.
    assert!(cx.debug_bounds("trace-row-bounds-blk-0").is_some(), "clean Assistant row rendered");
    assert!(cx.debug_bounds("trace-row-bounds-blk-3-think").is_some(), "Thinking row rendered");
    assert!(cx.debug_bounds("trace-row-bounds-blk-1").is_none(), "[python-state Assistant note filtered from Trace");
    assert!(cx.debug_bounds("trace-row-bounds-blk-2").is_none(), "[python-state User note filtered from Trace");

    // Click activity button -> switches to multi-agent waterfall view.
    cx.simulate_click(wf_btn.center(), Modifiers::default());
    redraw(&app_entity, cx);
    assert!(cx.debug_bounds("trace-waterfall-view-0").is_some(), "activity button switches to waterfall lanes view");

    // Click back toggle in waterfall header -> switches back to call tree.
    let wf_back = cx.debug_bounds("trace-waterfall-toggle-0").expect("waterfall back toggle button bounds");
    cx.simulate_click(wf_back.center(), Modifiers::default());
    redraw(&app_entity, cx);
    assert!(cx.debug_bounds("trace-waterfall-view-0").is_none(), "second toggle switches back to call tree");
    assert!(cx.debug_bounds("trace-row-bounds-blk-0").is_some(), "call tree rows restored after toggle back");

    let _ = MouseButton::Left;
}

#[test]
fn assistant_trace_preview_strips_markdown_and_truncates() {
    let s = crate::components::trace_panel::assistant_preview_clean_for_test("**Bold** `code` [label](https://x.test) _under_ ~~strike~~\n# Heading\nmore words to make this definitely exceed forty eight characters", 48);
    assert!(!s.contains('*') && !s.contains('`') && !s.contains('~') && !s.contains('['), "no markdown symbols in {}", s);
    assert!(s.contains("Bold code label under strike"), "clean words preserved: {}", s);
    assert!(s.chars().count() <= 48, "truncated to <=48 chars, got {} ({})", s.chars().count(), s);
}
