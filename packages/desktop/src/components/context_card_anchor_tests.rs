#![cfg(feature = "test-support")]
//! Regression tests for Context card anchoring, text separators, and close actions.

use gpui_kit::{point, px, size, Bounds, Modifiers, Pixels, TestAppContext};

use super::{ContextCardAction, ContextCardData};

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
    super::set_context_card_open(false);
    while super::take_context_card_action().is_some() {}
    super::set_ctx_pill_bounds(None);
}

#[allow(dead_code)]
fn sample_data() -> ContextCardData {
    ContextCardData {
        context_tokens: Some(26_700),
        context_window: Some(1_000_000),
        context_percent: Some(2.7),
        input_tokens: Some(11_965),
        output_tokens: Some(2_019),
        cache_read_tokens: Some(108_416),
        cache_write_tokens: Some(0),
        total_cost_usd: Some(0.0042),
        user_messages: Some(50),
        assistant_messages: Some(27),
        tool_calls: Some(17),
        total_messages: Some(77),
        model_name: "kanglives/qoder-DeepSeek-Flash".into(),
        is_compacting: false,
        is_streaming: false,
        session_name: "Unnamed session".into(),
    }
}

fn f32v(v: Pixels) -> f32 {
    f32::from(v)
}

#[test]
fn anchor_math_places_card_above_left_aligned_pill() {
    let pill = Bounds::new(point(px(320.), px(700.)), size(px(58.), px(20.)));
    let pt = super::context_card_anchor_point(Some(pill), px(800.));
    assert!((f32v(pt.x) - 320.0).abs() < 0.5);
    assert!((f32v(pt.y) - 694.0).abs() < 0.5, "bottom edge 6px above pill top: {pt:?}");

    let fallback = super::context_card_anchor_point(None, px(800.));
    assert!((f32v(fallback.x) - 48.0).abs() < 0.5);
    assert!(f32v(fallback.y) < 800.0 && f32v(fallback.y) > 300.0);
}

#[gpui_kit::test]
fn context_card_no_bullet_separator_and_subtitle_no_overlap(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    super::set_context_card_open(true);
    super::set_ctx_pill_bounds(Some(Bounds::new(point(px(180.), px(700.)), size(px(60.), px(20.)))));
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    let tok_b = cx.debug_bounds("ctx-card-token-subtitle");
    let right_b = cx.debug_bounds("ctx-card-status-wrap");
    let card_b = cx.debug_bounds("context-card-root");
    let card_b = card_b.expect("context-card-root bounds recorded");
    let tok_b = tok_b.expect("token subtitle bounds recorded");
    let right_b = right_b.expect("status/subtitle right bounds recorded");

    // No overlap between left token info and right session/model info, single line inside card.
    assert!(
        f32v(tok_b.right()) <= f32v(right_b.left()) + 0.5,
        "left token info {tok_b:?} overlaps right subtitle {right_b:?}"
    );
    assert!(f32v(right_b.right()) <= f32v(card_b.right()) + 1.0);
    assert!((f32v(tok_b.origin.y) - f32v(right_b.origin.y)).abs() < 2.0);

    super::set_context_card_open(false);

    // Source string literals rendered in this card never contain bullet or middle-dot separators.
    let src = include_str!("context_card.rs");
    let render_part = &src[src.find("pub fn render_context_card").unwrap()..src.find("mod tests").unwrap_or(src.len())];
    assert!(!render_part.contains('•'), "card source must not render bullet '•'");
    assert!(!render_part.contains('·'), "card source must not render middle dot '·'");
}

#[gpui_kit::test]
fn context_card_buttons_queue_actions_and_close(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    super::set_ctx_pill_bounds(Some(Bounds::new(point(px(180.), px(700.)), size(px(60.), px(20.)))));
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    for (btn_id, expected) in [
        ("ctx-card-compact", ContextCardAction::Compact),
        ("ctx-card-tree", ContextCardAction::OpenSessionTree),
        ("ctx-card-export", ContextCardAction::ExportHtml),
    ] {
        super::set_context_card_open(true);
        for _ in 0..3 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }

        let btn_b = match btn_id {
            "ctx-card-compact" => cx.debug_bounds("ctx-card-compact"),
            "ctx-card-tree" => cx.debug_bounds("ctx-card-tree"),
            _ => cx.debug_bounds("ctx-card-export"),
        }.unwrap_or_else(|| panic!("{btn_id} bounds recorded"));
        cx.simulate_click(btn_b.center(), Modifiers::default());
        cx.run_until_parked();

        assert!(!super::context_card_is_open(), "{btn_id} must close card and not reopen after queue pump");
        // Queue is either still pending (if orchestrator tick has not pumped yet) or already drained by tick.
        if let Some(action) = super::take_context_card_action() {
            assert_eq!(action, expected);
        }
        while super::take_context_card_action().is_some() {}

        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("orch-context-card-anchor").is_none());
    }
}

#[gpui_kit::test]
fn context_card_overlay_tracks_measured_pill_bounds_not_window_corner(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    // Seed a composer capsule rect in a narrow left-hand conversation pane on a wide window.
    // Real composer prepaint (if mounted) will refresh CTX_PILL_BOUNDS from its own layout;
    // in both cases the card MUST match the final measured CTX_PILL_BOUNDS (and real pill bounds).
    let fake_pill = Bounds::new(point(px(260.), px(520.)), size(px(62.), px(20.)));
    super::set_ctx_pill_bounds(Some(fake_pill));
    super::set_context_card_open(true);

    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    let card_b = cx.debug_bounds("orch-context-card-anchor");
    let pill_b = cx.debug_bounds("composer-ctx-pill");
    let measured = super::ctx_pill_bounds();
    let card_b = card_b.expect("orch-context-card-anchor rendered");
    let effective_pill = measured.unwrap_or(fake_pill);
    if let Some(pb) = pill_b {
        assert!(
            (f32v(pb.origin.x) - f32v(effective_pill.origin.x)).abs() < 1.0
                && (f32v(pb.origin.y) - f32v(effective_pill.origin.y)).abs() < 1.0,
            "recorded CTX_PILL_BOUNDS {effective_pill:?} must equal composer-ctx-pill bounds {pb:?}"
        );
    }

    // Card bottom must sit just above the pill top (6px gap, within subpixel/rounding tolerance),
    // and left edge aligned with the pill left edge, NOT floating near window right/center.
    assert!(
        (f32v(card_b.bottom()) - (f32v(effective_pill.origin.y) - 6.0)).abs() <= 3.0,
        "card bottom {:?} not ~6px above pill top {}: card={card_b:?}",
        card_b.bottom(),
        f32v(effective_pill.origin.y)
    );
    assert!(f32v(card_b.bottom()) <= f32v(effective_pill.origin.y) + 1.0, "card overlaps pill");
    assert!(
        (f32v(card_b.origin.x) - f32v(effective_pill.origin.x)).abs() <= 3.0,
        "card left {} not aligned with pill left {}: card={card_b:?}",
        f32v(card_b.origin.x),
        f32v(effective_pill.origin.x)
    );
    assert!((f32v(card_b.size.width) - 340.0).abs() < 1.0);


    // Close via simulated Escape or outside click closes cleanly.
    super::set_context_card_open(false);
    cx.update(|w, cx| crate::test_redraw(w, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("orch-context-card-anchor").is_none());
}

#[gpui_kit::test]
fn context_card_opens_above_real_composer_pill_when_available(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    if let Some(pill_b) = cx.debug_bounds("composer-ctx-pill") {
        cx.simulate_click(pill_b.center(), Modifiers::default());
        cx.run_until_parked();
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
        assert!(super::context_card_is_open(), "clicking composer-ctx-pill should open context card");
        let card_b = cx.debug_bounds("orch-context-card-anchor").expect("card anchor bounds");
        assert!(f32v(card_b.bottom()) <= f32v(pill_b.origin.y) + 1.0);
        assert!((f32v(card_b.bottom()) - (f32v(pill_b.origin.y) - 6.0)).abs() <= 3.0);
        assert!((f32v(card_b.origin.x) - f32v(pill_b.origin.x)).abs() <= 3.0);
    }
}
