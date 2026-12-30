//! Pure model + GPUI benchmark tests for pixel-level conversation virtualization.

use std::time::Instant;

use gpui_kit::{div, point, px, TestAppContext};
use gpui_kit::prelude::*;
use crate::layout::chat_virtualizer::{
    default_estimate_for_kind, HeightModel, DEFAULT_BLOCK_HEIGHT,
};
use crate::mock::{AgentSessionData, AgentStatus, Block};
use crate::state::{PrimeAgentApp, PaneType, TileNode};

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

#[test]
fn height_model_prefix_sum_and_window_math() {
    let mut m = HeightModel::new(2000, DEFAULT_BLOCK_HEIGHT);
    assert_eq!(m.measured_count(), 0);
    let total0 = m.total_height();
    assert!((total0 - 2000.0 * DEFAULT_BLOCK_HEIGHT).abs() < 0.1);

    // Backfill realistic varying heights (60..340px) and verify prefix sums + binary search.
    for i in 0..2000usize {
        let h = 60.0 + ((i * 37) % 280) as f32;
        m.record_measured(i, h, i as u64);
    }
    assert_eq!(m.measured_count(), 2000);
    for k in [0usize, 1, 13, 499, 1000, 1999] {
        let expected: f32 = (0..k).map(|i| 60.0 + ((i * 37) % 280) as f32).sum();
        assert!((m.offset_of(k) - expected).abs() < 0.2, "k={} got={} want={}", k, m.offset_of(k), expected);
    }
    // Offsets map back into their own block indices.
    for k in [0usize, 5, 123, 777, 1500, 1999] {
        let off = m.offset_of(k);
        assert_eq!(m.index_at_offset(off + 0.5), k, "index_at_offset(offset_of({k})) == {k}");
    }

    // Middle viewport window covers visible range plus overscan and spacers sum to total height.
    let vw = m.visible_window(50_000.0, 800.0, 900.0);
    assert!(vw.first > 0 && vw.last_exclusive < 2000);
    assert!(vw.rendered_blocks() < 80, "expected <80 blocks in window, got {}", vw.rendered_blocks());
    assert!((vw.top_spacer - m.offset_of(vw.first)).abs() < 0.05);
    assert!((vw.top_spacer + (m.offset_of(vw.last_exclusive) - m.offset_of(vw.first)) + vw.bottom_spacer - m.total_height()).abs() < 0.2);

    // Clamp checks: negative scroll_y, huge scroll_y, tiny/NaN viewport.
    let top_w = m.visible_window(-100.0, 800.0, 900.0);
    assert_eq!(top_w.first, 0);
    assert_eq!(top_w.top_spacer, 0.0);
    let bot_w = m.visible_window(1e9, 800.0, 900.0);
    assert_eq!(bot_w.last_exclusive, 2000);
    assert_eq!(bot_w.bottom_spacer, 0.0);
    let nan_w = m.visible_window(f32::NAN, f32::NAN, 900.0);
    assert!(nan_w.last_exclusive > nan_w.first);

    // Default estimates are positive and bounded.
    assert!(default_estimate_for_kind(true, false, false, 0) > 20.0);
    assert!(default_estimate_for_kind(false, false, false, 5000) < 500.0);
}

fn mixed_2000_blocks() -> Vec<Block> {
    let mut out = Vec::with_capacity(2000);
    for i in 0..2000usize {
        match i % 5 {
            0 => out.push(Block::UserText {
                text: format!("Question {}: summarize virtual scroll performance with several words of context and detail {}.", i, "detail ".repeat(8)),
                time: "12:00".into(),
            }),
            1 => out.push(Block::AssistantText {
                text: format!("### Summary {}\n\nHere is a concise explanation with **bold** text, `inline_code`, and a [link](https://example.com/{}).\n\n- item one\n- item two\n\n```rust\nlet x_{} = {} * 2;\n```", i, i, i, i),
            }),
            2 => out.push(Block::CodeCell {
                code: format!("fn compute_{}() -> u32 {{\n    (0..64).map(|x| x * {}).sum()\n}}\n", i, i),
                status: "ok".into(),
                duration: "4 ms".into(),
                result: format!("{{\"value\": {}, \"ok\": true}}", i),
                stdout: format!("computed {}\n", i),
                stderr: String::new(),
                internal_tools: Vec::new(),
                persistent_vars: Vec::new(),
            }),
            3 => out.push(Block::Thinking {
                text: format!("Thinking about virtualizer chunk {} with a few lines of reasoning to estimate height.", i),
            }),
            _ => out.push(Block::AssistantText {
                text: format!("Follow-up block {} with plain text and some numbers {} {} {}.", i, i, i + 1, i + 2),
            }),
        }
    }
    out
}

#[gpui_kit::test]
fn bench_2000_blocks_virtualized_vs_full500(cx: &mut TestAppContext) {
    cx.update(|app_cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(app_cx);
        crate::register_test_assets(app_cx);
        gpui_kit::init(app_cx);
    });
    let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    let leaf = "virt-bench-2000-leaf";

    app_ent.update(cx, |app, _| {
        let mut s = AgentSessionData::new_pending("virt-perf-session", "C:/tmp/virt-perf");
        s.blocks = mixed_2000_blocks();
        s.status = AgentStatus::Idle;
        app.sessions = vec![s];
        app.focus_agent_idx = 0;
        app.bindings.insert(leaf.to_string(), 0);
        crate::components::pane_local_state::set_scroll_follow_bottom(leaf, true);
        crate::components::pane_local_state::set_scroll_up_intent(leaf, false);
        let h = crate::components::pane_local_state::scroll_handle_for(leaf);
        h.scroll_to_bottom();
    });

    // Warm markdown / card caches for the tail blocks and verify tail-follow instantiation count.
    let mut tail_counts = Vec::new();
    for _ in 0..6 {
        app_ent.update(cx, |app, acx| {
            crate::layout::render_conversation_blocks(app, leaf, 0, acx);
            tail_counts.push(crate::layout::debug_last_built_block_count());
        });
    }
    assert!(tail_counts.iter().all(|&n| n <= 80), "tail follow must instantiate <=80 blocks, got {:?}", tail_counts);

    // Measure tail-follow warm build times (20 frames).
    let mut tail_ms = Vec::new();
    for r in 0..24 {
        app_ent.update(cx, |app, acx| {
            let t0 = Instant::now();
            let el = crate::layout::render_conversation_blocks(app, leaf, 0, acx);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(el);
            if r >= 4 { tail_ms.push(dt); }
        });
    }

    // Middle history window at scroll_y = 50000 px, user up intent so follow-bottom is off.
    app_ent.update(cx, |app, acx| {
        crate::components::pane_local_state::set_scroll_follow_bottom(leaf, false);
        crate::components::pane_local_state::set_scroll_up_intent(leaf, true);
        let h = crate::components::pane_local_state::scroll_handle_for(leaf);
        h.set_offset(point(px(0.), px(-50_000.)));
        for _ in 0..5 {
            crate::layout::render_conversation_blocks(app, leaf, 0, acx);
            h.set_offset(point(px(0.), px(-50_000.)));
        }
    });
    let mut mid_counts = Vec::new();
    let mut mid_ms = Vec::new();
    for r in 0..24 {
        app_ent.update(cx, |app, acx| {
            let h = crate::components::pane_local_state::scroll_handle_for(leaf);
            h.set_offset(point(px(0.), px(-50_000.)));
            let t0 = Instant::now();
            let el = crate::layout::render_conversation_blocks(app, leaf, 0, acx);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(el);
            mid_counts.push(crate::layout::debug_last_built_block_count());
            if r >= 4 { mid_ms.push(dt); }
        });
    }
    assert!(mid_counts.iter().all(|&n| n > 0 && n <= 80), "mid-history window must instantiate <=80 blocks, got max={:?}", mid_counts.iter().max());
    // Ensure window actually rendered middle blocks, not bottom ones (offset 50_000 is near bottom since total ~ 300k, index < 1990).
    // Verify spacer exists via HeightModel state:
    let w_mid = crate::layout::chat_virtualizer::with_leaf_state(leaf, |st| st.last_frame_window);
    assert!(w_mid.first < 1950, "window should not be pinned to the very tail: {:?}", w_mid);

    // Legacy baseline: render the full last-500-block window without virtualization override.
    crate::layout::set_legacy_window_override_for_test(500);
    // Warm the last 500 blocks (they are not all warm yet since only tail 36 were rendered).
    for _ in 0..6 {
        app_ent.update(cx, |app, acx| {
            let el = crate::layout::render_conversation_blocks(app, leaf, 0, acx);
            std::hint::black_box(el);
        });
    }
    let mut legacy_ms = Vec::new();
    for r in 0..24 {
        app_ent.update(cx, |app, acx| {
            let t0 = Instant::now();
            let el = crate::layout::render_conversation_blocks(app, leaf, 0, acx);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(el);
            if r >= 4 { legacy_ms.push(dt); }
        });
    }
    let legacy_built = crate::layout::debug_last_built_block_count();
    crate::layout::set_legacy_window_override_for_test(0);

    let tail_med = median(tail_ms.clone());
    let mid_med = median(mid_ms.clone());
    let leg_med = median(legacy_ms.clone());
    let speedup_mid = leg_med / mid_med.max(0.0001);
    let speedup_tail = leg_med / tail_med.max(0.0001);
    eprintln!(
        "[virt-2000-perf] legacy full-500 build median={:.3} ms (built={} blocks); \
         virtualized middle-50k median={:.3} ms (built={} blocks, speedup={:.1}x); \
         virtualized tail-follow median={:.3} ms (built={} blocks, speedup={:.1}x)",
        leg_med, legacy_built, mid_med, mid_counts[mid_counts.len()/2], speedup_mid,
        tail_med, tail_counts[tail_counts.len()/2], speedup_tail
    );
    assert!(legacy_built >= 490, "legacy override must render ~500 blocks, got {}", legacy_built);
    assert!(speedup_mid >= 5.0, "middle window speedup {:.2}x < 5x (leg={:.3} ms, mid={:.3} ms)", speedup_mid, leg_med, mid_med);
    assert!(speedup_tail >= 5.0, "tail window speedup {:.2}x < 5x (leg={:.3} ms, tail={:.3} ms)", speedup_tail, leg_med, tail_med);

    // Cleanup pane state for other tests.
    crate::components::pane_local_state::clear_pane_local_ui(leaf);
    crate::layout::chat_virtualizer::clear_leaf_state(leaf);
    let _ = TileNode::Leaf { id: leaf.to_string(), pane_type: PaneType::Conversation, agent_idx: 0 };
}


#[gpui_kit::test]
fn virtualized_real_window_wheel_bottom_and_search_jump(cx: &mut TestAppContext) {
    cx.update(|app_cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(app_cx);
        crate::register_test_assets(app_cx);
        gpui_kit::init(app_cx);
        crate::bind_global_keys(app_cx);
        crate::components::chat_interaction::ensure_chat_interaction_hooks(app_cx);
        crate::components::chat_search::ensure_chat_search_hotkeys(app_cx);
    });
    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(gpui_kit::size(px(1200.), px(850.)));
    let leaf = "virt-e2e-leaf";
    let redraw = |wcx: &mut gpui_kit::VisualTestContext| {
        for _ in 0..3 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
    };
    redraw(wcx);
    app_ent.update(wcx, |a, cx| {
        let mut s = AgentSessionData::new_pending("virt-e2e-sess", "C:/test");
        for i in 0..2000 {
            s.blocks.push(Block::UserText {
                text: format!("message number {} with searchable phrase target-index-{}", i, i),
                time: "12:00".into(),
            });
        }
        s.status = AgentStatus::Idle;
        a.sessions = vec![s];
        a.focus_agent_idx = 0;
        a.preset_idx = 0;
        a.bundle.trees[0] = TileNode::Leaf { id: leaf.into(), pane_type: PaneType::Conversation, agent_idx: 0 };
        a.zoomed_leaf = Some(leaf.to_string());
        a.bindings.insert(leaf.to_string(), 0);
        crate::components::pane_local_state::set_scroll_follow_bottom(leaf, true);
        crate::components::pane_local_state::set_scroll_up_intent(leaf, false);
        let h = crate::components::pane_local_state::scroll_handle_for(leaf);
        h.scroll_to_bottom();
        cx.notify();
    });
    redraw(wcx);

    let h = crate::components::pane_local_state::scroll_handle_for(leaf);
    let measured_after_draw = crate::layout::chat_virtualizer::with_leaf_state(leaf, |st| {
        st.model.as_ref().map(|m| m.measured_count()).unwrap_or(0)
    });
    assert!(measured_after_draw > 0, "prepaint must measure rendered block heights (got {})", measured_after_draw);
    assert!(cx_has_debug_bounds(wcx, "jump-bottom-virt-e2e-leaf") == false, "Bottom button hidden at bottom");

    // Scroll up via wheel at center of conversation viewport.
    std::thread::sleep(std::time::Duration::from_millis(360));
    redraw(wcx);
    let sb = wcx.debug_bounds("conv-scroll-virt-e2e-leaf").expect("conv scroll bounds");
    let center = point(sb.origin.x + sb.size.width / 2.0, sb.origin.y + sb.size.height / 2.0);
    let off_before = f32::from(h.offset().y);
    for _ in 0..3 {
        wcx.simulate_event(gpui_kit::ScrollEvent {
            position: center,
            delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(600.))),
            modifiers: gpui_kit::Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        wcx.run_until_parked();

        redraw(wcx);
    }
    let off_after = f32::from(h.offset().y);
    assert!(off_after > off_before + 300.0, "wheel up increased offset toward 0 (before={}, after={})", off_before, off_after);
    redraw(wcx);
    assert!(cx_has_debug_bounds(wcx, "jump-bottom-virt-e2e-leaf"), "Bottom button appears after wheel up");

    // Click Bottom button -> returns to bottom.
    let jb = wcx.debug_bounds("jump-bottom-virt-e2e-leaf").unwrap();
    wcx.simulate_click(point(jb.origin.x + jb.size.width/2.0, jb.origin.y + jb.size.height/2.0), gpui_kit::Modifiers::default());
    wcx.run_until_parked();
    redraw(wcx);
    assert!(crate::components::pane_local_state::scroll_follow_bottom(leaf), "follow bottom restored after Bottom click");
    assert!(!cx_has_debug_bounds(wcx, "jump-bottom-virt-e2e-leaf"), "Bottom button hidden again");

    // Cmd/Ctrl+F search for a block near the very start (index 3) -> must jump scroll offset up near top and instantiate it.
    wcx.simulate_keystrokes("secondary-f");
    wcx.run_until_parked();
    redraw(wcx);
    wcx.simulate_input("message number 3 with");
    wcx.run_until_parked();
    for _ in 0..5 {
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
    }
    let sel = crate::components::chat_search::active_selected_match_for_leaf(leaf);
    assert_eq!(sel, Some(3), "selected match is block 3 (got {:?})", sel);
    let off_search = f32::from(h.offset().y);
    let max_off_search = f32::from(h.max_offset().y);
    assert!(off_search > -max_off_search * 0.2, "scroll jumped near top for block 3 (off={}, max={})", off_search, max_off_search);

    app_ent.update(wcx, |_a, cx| crate::components::chat_search::close_chat_search(cx));
    crate::components::pane_local_state::clear_pane_local_ui(leaf);
    crate::layout::chat_virtualizer::clear_leaf_state(leaf);
}

fn cx_has_debug_bounds(wcx: &mut gpui_kit::VisualTestContext, sel: &str) -> bool {
    wcx.debug_bounds(Box::leak(sel.to_string().into_boxed_str())).is_some()
}
#[gpui_kit::test]
fn nested_scroll_does_not_propagate_to_outer_container(cx: &mut TestAppContext) {
    cx.update(|app_cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(app_cx);
        crate::register_test_assets(app_cx);
        gpui_kit::init(app_cx);
    });
    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(gpui_kit::size(px(1200.), px(900.)));
    let leaf = "virt-nested-leaf";
    // Use a custom Render wrapper hosting an outer scroll container around the real conversation view.
    struct WrapConv2 {
        app: gpui_kit::Entity<PrimeAgentApp>,
        outer: gpui_kit::ScrollHandle,
    }
    impl gpui_kit::Render for WrapConv2 {
        fn render(&mut self, _w: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
            let inner: gpui_kit::AnyElement = self.app.update(cx, |app, acx| {
                crate::layout::render_conversation_blocks(app, "virt-nested-leaf", 0, acx).into_any_element()
            });
            div().w_full().h_full()
                .child(
                    div()
                        .id("outer-scroll")
                        .w_full().h(px(500.))
                        .overflow_y_scroll()
                        .track_scroll(&self.outer)
                        .child(
                            div().w_full().flex().flex_col()
                                .child(div().w_full().h(px(80.)).child("outer above"))
                                .child(div().w_full().h(px(300.)).child(inner))
                                .child(div().w_full().h(px(1200.)).child("outer below"))
                        )
                )
        }
    }
    app_ent.update(wcx, |a, cx| {
        let mut s = AgentSessionData::new_pending("virt-nested-sess", "C:/test");
        for i in 0..120 {
            s.blocks.push(Block::UserText { text: format!("nested msg {} long enough content for scrolling tests", i), time: "12:00".into() });
        }
        s.status = AgentStatus::Idle;
        a.sessions = vec![s];
        crate::components::pane_local_state::set_scroll_follow_bottom(leaf, true);
        cx.notify();
    });
    let outer_h = gpui_kit::ScrollHandle::new();
    let (view, wcx2) = cx.add_window_view(|_w, _cx| WrapConv2 { app: app_ent.clone(), outer: outer_h.clone() });
    wcx2.simulate_resize(gpui_kit::size(px(800.), px(700.)));
    for _ in 0..4 {
        wcx2.update(|w, cx| crate::test_redraw(w, cx));
        wcx2.run_until_parked();
    }
    // Move outer scroll away from top so we can tell if it gets scrolled.
    outer_h.set_offset(point(px(0.), px(-100.)));
    std::thread::sleep(std::time::Duration::from_millis(360));
    for _ in 0..2 {
        wcx2.update(|w, cx| crate::test_redraw(w, cx));
        wcx2.run_until_parked();
    }
    let inner_h = crate::components::pane_local_state::scroll_handle_for(leaf);
    let sb = wcx2.debug_bounds("conv-scroll-virt-nested-leaf").expect("inner conv scroll visible");
    let center = point(sb.origin.x + sb.size.width / 2.0, sb.origin.y + sb.size.height / 2.0);
    let inner_before = f32::from(inner_h.offset().y);
    let outer_before = f32::from(outer_h.offset().y);
    wcx2.simulate_event(gpui_kit::ScrollEvent {
        position: center,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(400.))),
        modifiers: gpui_kit::Modifiers::default(),
        touch_phase: gpui_kit::TouchPhase::Moved,
        source: gpui_kit::ScrollSource::Pointer,
    });
    wcx2.run_until_parked();
    let inner_after = f32::from(inner_h.offset().y);
    let outer_after = f32::from(outer_h.offset().y);
    assert!(inner_after > inner_before + 50.0, "inner conversation must scroll (before={}, after={})", inner_before, inner_after);
    assert!((outer_after - outer_before).abs() < 1.0, "outer container must NOT scroll when inner handles wheel (outer before={}, after={})", outer_before, outer_after);
    let _ = view;
}
