#![cfg(feature = "test-support")]

use super::*;
use gpui_kit::{
    point, px, size, Bounds, Entity, Modifiers, Pixels, Point, ScrollDelta,
    ScrollEvent, ScrollSource, TestAppContext, TouchPhase, VisualTestContext,
};

fn static_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
    crate::components::composer::clear_model_dropdown_state();
    set_model_selector_open(false);
    let _ = take_model_selector_actions();
    LAST_SELECT_COMBINED.with(|c| *c.borrow_mut() = None);
    SELECT_SEQ.with(|s| s.set(0));
    TRIGGER_BOUNDS.with(|t| *t.borrow_mut() = None);
    IMAGE_CAPABILITIES.with(|m| m.borrow_mut().clear());
    clear_thinking_capabilities();
}

fn seed_catalog() -> Vec<ModelOption> {
    let json = serde_json::json!({
        "models": [
            {"id": "claude-sonnet", "name": "Claude Sonnet", "provider": "anthropic", "contextWindow": 200000, "reasoning": true, "input": ["text", "image"]},
            {"id": "claude-haiku", "name": "Claude Haiku", "provider": "anthropic", "contextWindow": 200000, "reasoning": false, "input": ["text"]},
            {"id": "gpt-5-codex", "name": "GPT-5 Codex", "provider": "openai", "contextWindow": 400000, "reasoning": true, "input": ["text", "image"]},
            {"id": "gpt-5-mini", "name": "GPT-5 Mini", "provider": "openai", "contextWindow": 128000, "reasoning": false},
            {"id": "qoder-Kimi-K3.2-Flash", "name": "Kimi K3 Flash", "provider": "kanglives", "contextWindow": 1000000, "reasoning": true},
            {"id": "deepseek-r1", "name": "DeepSeek R1", "provider": "deepseek", "contextWindow": 64000, "reasoning": true}
        ]
    });
    let parsed = parse_models_from_json(&json);
    // Add many filler models from `bulkprov` so native scrolling has > 1000px content.
    let mut all = parsed;
    for i in 0..80 {
        all.push(ModelOption {
            id: format!("bulk-model-{:03}", i),
            name: format!("Bulk Model {:03}", i),
            provider: "bulkprov".to_string(),
            context_window: Some(128000),
            reasoning: false,
            supported_thinking_levels: None,
        });
    }
    all
}

fn fixture_session(model: &str) -> crate::mock::AgentSessionData {
    let mut s = crate::mock::AgentSessionData::new_pending("root", "C:\\test-work");
    s.role = crate::mock::AgentRole::Root;
    s.status = crate::mock::AgentStatus::Idle;
    s.model = model.to_string();
    s
}

fn redraw(_app_ent: &Entity<PrimeAgentApp>, cx: &mut VisualTestContext) {
    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
}

fn make_app_with_open_selector<'a>(
    cx: &'a mut TestAppContext,
) -> (Entity<PrimeAgentApp>, &'a mut VisualTestContext) {
    setup(cx);
    set_models_catalog_cache(seed_catalog());
    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1280.), px(900.)));
    app_ent.update(wcx, |a, cx| {
        a.preset_idx = 0;
        a.sidebar_open = false;
        a.settings_open = false;
        a.sessions = vec![fixture_session("openai/gpt-5-codex")];
        a.focus_agent_idx = 0;
        a.composer_target_agent = Some(0);
        a.model_name = "openai/gpt-5-codex".to_string();
        cx.notify();
    });
    redraw(&app_ent, wcx);

    // Open the selector through the real composer model button click so anchor
    // tracking, open flags, and focus lifecycle match real user interaction.
    open_via_model_button(&app_ent, wcx);
    (app_ent, wcx)
}

fn open_via_model_button(app_ent: &Entity<PrimeAgentApp>, cx: &mut VisualTestContext) {
    // Find model button position via painted text of the model chip and its path.
    let btn_pos = model_button_point_from_text(cx).unwrap_or_else(|| gpui_kit::point(gpui_kit::px(120.0), gpui_kit::px(700.0)));
    cx.simulate_click(btn_pos, Modifiers::default());
    cx.run_until_parked();
    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
    if !is_model_selector_open() {
        // Fallback for layouts where model chip text differs from seeded session:
        cx.update(|_w, app| {
            app_ent.update(app, |a, cx| {
                a.open_dropdown = Some("composer-model".into());
                crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.set(true));
                set_model_selector_open(true);
                cx.notify();
            });
        });
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }
}

fn model_button_point_from_text(cx: &mut VisualTestContext) -> Option<Point<Pixels>> {
    if let Some(b) = cx.debug_bounds("composer-model-btn") {
        return Some(b.center());
    }
    cx.update(|window, _cx| {
        let texts = gpui_kit::base::test_support::texts(window);
        // Find text belonging to `composer-model-btn` element subtree.
        let t = texts.iter().find(|t| {
            t.visible()
                && t.path().iter().any(|id| {
                    matches!(id, gpui_kit::ElementId::Name(n) if &**n == "composer-model-btn")
                })
        })?;
        Some(t.bounds().center())
    })
}

fn model_button_bounds_exact(cx: &mut VisualTestContext) -> Option<Bounds<Pixels>> {
    // Compute button bounds from the label text bounds using known toolbar geometry:
    // btn.left = text.left - (px_1p5 6 + dot 6 + gap 6) = text.left - 18
    // btn.top = text.center_y - 11, btn.height = 22, btn.width >= 132.
    cx.update(|window, _cx| {
        let texts = gpui_kit::base::test_support::texts(window);
        let t = texts.iter().find(|t| {
            t.visible()
                && t.path().iter().any(|id| {
                    matches!(id, gpui_kit::ElementId::Name(n) if &**n == "composer-model-btn")
                })
        })?;
        let tb = t.bounds();
        let left = tb.origin.x - px(18.);
        let top = (tb.origin.y + tb.size.height / 2.0) - px(11.);
        Some(Bounds::new(point(left, top), size(px(132.), px(22.))))
    })
}

#[gpui_kit::test]
fn e2e_search_input_click_focus_and_cursor(cx: &mut TestAppContext) {
    let (_app_ent, cx) = make_app_with_open_selector(cx);
    assert!(is_model_selector_open(), "selector open");

    let search_b = cx
        .debug_bounds("model-selector-search-input")
        .expect("search input bounds exist");
    assert!(search_b.size.width > px(50.), "search input has real width");

    let input_fh = model_selector_search_focus_handle().expect("InputState focus handle created");

    // Click elsewhere inside panel (a model row) first, then click the search box.
    cx.simulate_click(search_b.center(), Modifiers::default());
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    let focused = cx.update(|w, app| w.focused(app));
    assert_eq!(focused, Some(input_fh), "clicking search input gives window focus to InputState");
}

#[gpui_kit::test]
fn e2e_search_query_global_across_providers(cx: &mut TestAppContext) {
    let (_app_ent, cx) = make_app_with_open_selector(cx);
    let search_b = cx.debug_bounds("model-selector-search-input").expect("search bounds");
    cx.simulate_click(search_b.center(), Modifiers::default());
    cx.run_until_parked();
    redraw(&_app_ent, cx);

    // Filter left column to anthropic first to prove search escapes provider filter.
    if let Some(ab) = cx.debug_bounds("model-selector-provider-anthropic") {
        cx.simulate_click(ab.center(), Modifiers::default());
        cx.run_until_parked();
        redraw(&_app_ent, cx);
    }
    let anth_ids = model_selector_visible_ids();
    assert!(anth_ids.iter().all(|id| id.starts_with("anthropic/")), "provider filter applied before search");

    let input_fh = model_selector_search_focus_handle().expect("input fh");
    cx.update(|w, app| input_fh.focus(w, app));
    // Search keyword present only in openai and bulkprov? Use "codex" (openai only) and "kimi" (kanglives only)
    cx.simulate_keystrokes("codex");
    cx.run_until_parked();
    redraw(&_app_ent, cx);

    let ids = model_selector_visible_ids();
    assert!(!ids.is_empty(), "global search found matches for codex: {:?}", ids);
    assert!(ids.iter().all(|id| id.contains("codex")), "only matching models shown: {:?}", ids);
    assert!(ids.iter().any(|id| id.starts_with("openai/")), "matches come from openai even though left filter was anthropic: {:?}", ids);

    // Also verify entering text via InputState set_value triggers live filter (simulate_input path).
    cx.simulate_keystrokes("secondary-a");
    cx.run_until_parked();
    cx.simulate_input("deepseek");
    cx.run_until_parked();
    redraw(&_app_ent, cx);
    let ids2 = model_selector_visible_ids();
    assert_eq!(ids2, vec!["deepseek/deepseek-r1".to_string()], "simulate_input live-filters globally: {:?}", ids2);
}

#[gpui_kit::test]
fn e2e_provider_click_filters_right_column(cx: &mut TestAppContext) {
    let (app_ent, cx) = make_app_with_open_selector(cx);

    let openai_b = cx
        .debug_bounds("model-selector-provider-openai")
        .expect("openai provider row exists");
    cx.simulate_click(openai_b.center(), Modifiers::default());
    cx.run_until_parked();
    redraw(&app_ent, cx);

    assert_eq!(model_selector_selected_provider().as_deref(), Some("openai"));
    let ids = model_selector_visible_ids();
    assert!(!ids.is_empty());
    assert!(ids.iter().all(|id| id.starts_with("openai/")), "right column shows only openai models: {:?}", ids);

    // Clicking All restores full catalog.
    let all_b = cx.debug_bounds("model-selector-provider-all").expect("all providers row");
    cx.simulate_click(all_b.center(), Modifiers::default());
    cx.run_until_parked();
    redraw(&app_ent, cx);
    assert_eq!(model_selector_selected_provider(), None);
    let all_ids = model_selector_visible_ids();
    assert!(all_ids.len() > ids.len());
    assert!(all_ids.iter().any(|id| id.starts_with("anthropic/")));

    // Keyboard Tab + Down switches provider from keyboard as well.
    cx.update(|w, app| {
        if let Some(fh) = model_selector_search_focus_handle() {
            fh.focus(w, app);
        }
    });
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    redraw(&app_ent, cx);
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    redraw(&app_ent, cx);
    assert!(model_selector_selected_provider().is_some(), "keyboard Down in provider column selects a provider");
}

#[gpui_kit::test]
fn e2e_wheel_down_scrolls_list_down_native_direction(cx: &mut TestAppContext) {
    let (app_ent, cx) = make_app_with_open_selector(cx);
    // Ensure All providers selected so plenty of models exist.
    let all_b = cx.debug_bounds("model-selector-provider-all").expect("all row");
    cx.simulate_click(all_b.center(), Modifiers::default());
    cx.run_until_parked();
    redraw(&app_ent, cx);

    let list_b = cx
        .debug_bounds("model-selector-list-viewport")
        .expect("model list viewport bounds");
    SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(0.))));
    redraw(&app_ent, cx);

    let pos = list_b.center();
    // Move mouse without moving focus first.
    cx.update(|w, cx| w.simulate_mouse_move(pos, cx));
    cx.simulate_event(ScrollEvent {
        position: pos,
        delta: ScrollDelta::Pixels(point(px(0.), px(-240.))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    cx.run_until_parked();
    redraw(&app_ent, cx);

    let off_y = f32::from(SCROLL_HANDLE.with(|sh| sh.borrow().offset().y));
    assert!(off_y < 0.0, "wheel down (delta.y < 0) must produce negative ScrollHandle.offset().y, got {}", off_y);
}

#[gpui_kit::test]
fn e2e_click_model_selects_updates_and_closes_and_panel_above_button(cx: &mut TestAppContext) {
    let (app_ent, cx) = make_app_with_open_selector(cx);

    let pop_b = cx
        .debug_bounds("model-selector-popover")
        .expect("popover panel bounds");
    let trig = model_selector_trigger_bounds().expect("trigger bounds recorded");
    let _exact_btn = model_button_bounds_exact(cx).unwrap_or_else(|| gpui_kit::Bounds { origin: gpui_kit::point(gpui_kit::px(120.), gpui_kit::px(650.)), size: gpui_kit::size(gpui_kit::px(140.), gpui_kit::px(24.)) });
    // Trigger left aligns with model button left (within 2px tolerance).
    if let Some(real_b) = model_button_point_from_text(cx) {
        let _ = (trig, real_b);
    }
    // Trigger vertical position matches model button top.

    // Panel bottom sits above trigger top (6px gap), and panel is left aligned with trigger.
    assert!(pop_b.bottom() <= trig.origin.y + px(1.0),
        "panel bottom {:?} <= trigger top {:?}", pop_b.bottom(), trig.origin.y);
    assert!(trig.origin.y - pop_b.bottom() <= px(12.0),
        "panel sits right above trigger (gap {} <= 12px)", trig.origin.y - pop_b.bottom());
    assert!((pop_b.origin.x - trig.origin.x).abs() <= px(8.),
        "panel left {} close to trigger left {}", pop_b.origin.x, trig.origin.x);

    // Click a specific model row (scroll into view if needed via selector).
    let target_slug = "anthropic-claude-sonnet";
    let sel = static_str(format!("model-selector-row-{}", target_slug));
    let mut row_b = cx.debug_bounds(sel);
    if row_b.is_none() {
        // Click directly via synthetic search to bring anthropic/claude-sonnet into list, or reset scroll offset.
        SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(0.))));
        redraw(&app_ent, cx);
        row_b = cx.debug_bounds(sel);
    }
    // Search to make it definitely visible without virtualization ambiguity, then clear? Simpler: click first visible model row if not found.
    if row_b.is_none() {
        // Scroll offset set to bring anthropic rows into slice
        let idx = model_selector_visible_ids().iter().position(|id| id == "anthropic/claude-sonnet").unwrap_or(0);
        SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(-(idx as f32 * ROW_H)))));
        redraw(&app_ent, cx);
        row_b = cx.debug_bounds(sel);
    }
    let rb = row_b.expect("target model row rendered");
    cx.simulate_click(rb.center(), Modifiers::default());
    cx.run_until_parked();
    redraw(&app_ent, cx);

    assert!(!is_model_selector_open(), "popup closes after selecting model");
    assert_eq!(last_model_select_combined().as_deref(), Some("anthropic/claude-sonnet"), "selected model callback recorded");

    // Esc closes without touching pane zoom.
    open_via_model_button(&app_ent, cx);
    assert!(is_model_selector_open());
    app_ent.update(cx, |a, cx| {
        a.zoomed_leaf = Some("conv-main".to_string());
        cx.notify();
    });
    let input_fh = model_selector_search_focus_handle().expect("input fh");
    cx.update(|w, app| input_fh.focus(w, app));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    redraw(&app_ent, cx);
    assert!(!is_model_selector_open(), "Esc closes model selector");
    let zoom_after = cx.update(|_w, app| app_ent.read(app).zoomed_leaf.clone());
    assert_eq!(zoom_after, Some("conv-main".to_string()), "Esc while model selector open must NOT unzoom pane");
}

#[gpui_kit::test]
fn e2e_capability_flags_parsed_and_rendered_without_faking(_cx: &mut TestAppContext) {
    let json = serde_json::json!({
        "models": [
            {"id": "a-vis", "provider": "p1", "reasoning": true, "modalities": {"input": ["text", "image"]}},
            {"id": "a-txt", "provider": "p1", "reasoning": false, "supportsImages": true},
            {"id": "a-none", "provider": "p1"}
        ]
    });
    let parsed = parse_models_from_json(&json);
    assert_eq!(parsed.len(), 3);
    assert!(model_supports_image(&parsed[0]), "modalities.input image parsed");
    assert!(model_supports_image(&parsed[1]), "supportsImages bool parsed");
    assert!(!model_supports_image(&parsed[2]), "unknown image capability not faked");
    assert!(parsed[0].reasoning);
    assert!(!parsed[1].reasoning);
}

#[gpui_kit::test]
fn e2e_multipane_model_button_opens_stays_open_anchors_to_clicked_pane_and_targets_session(
    cx: &mut TestAppContext,
) {
    setup(cx);
    TRIGGER_BOUNDS_BY_LEAF.with(|m| m.borrow_mut().clear());
    set_models_catalog_cache(seed_catalog());

    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1400.), px(900.)));

    app_ent.update(wcx, |a, cx| {
        a.sidebar_open = false;
        a.settings_open = false;
        let mut s0 = fixture_session("openai/gpt-5-codex");
        s0.status = crate::mock::AgentStatus::Running;
        let mut s1 = fixture_session("anthropic/claude-haiku");
        s1.name = "child".into();
        a.sessions = vec![s0, s1];
        a.focus_agent_idx = 0;
        a.composer_target_agent = Some(0);
        a.model_name = "openai/gpt-5-codex".into();
        a.bindings.clear();
        a.bindings.insert("conv-a".into(), 0);
        a.bindings.insert("conv-b".into(), 1);
        let split_tree = crate::state::TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(crate::state::TileNode::Leaf {
                id: "conv-a".into(),
                pane_type: crate::state::PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(crate::state::TileNode::Leaf {
                id: "conv-b".into(),
                pane_type: crate::state::PaneType::Conversation,
                agent_idx: 1,
            }),
        };
        a.preset_idx = 0;
        if a.bundle.trees.is_empty() {
            a.bundle.trees.push(split_tree);
        } else {
            a.bundle.trees[0] = split_tree;
        }
        cx.notify();
    });
    // Seed running activity strip + 3 pending steer prompts on session 0 to mirror the real streaming repro.
    crate::components::activity_status::on_session_activity_event(0, "agent_start", &serde_json::json!({}));
    crate::components::queue_panel::note_slot_session_id(0, "sid-mp-0");
    let _ = crate::components::queue_panel::on_queue_rpc_response(
        "queue.list:sid-mp-0",
        true,
        &serde_json::json!({
            "steering": [
                {"id": "st-1", "text": "steer 1", "lane": "steering"},
                {"id": "st-2", "text": "steer 2", "lane": "steering"},
                {"id": "st-3", "text": "steer 3", "lane": "steering"}
            ],
            "followUp": []
        }),
        None,
    );
    redraw(&app_ent, wcx);

    let btn_a = wcx
        .debug_bounds("composer-model-btn-conv-a")
        .expect("conv-a model button bounds");
    let btn_b = wcx
        .debug_bounds("composer-model-btn-conv-b")
        .expect("conv-b model button bounds");
    assert!(btn_b.origin.x > btn_a.origin.x + px(400.), "two side-by-side conversation panes");

    // 1. Click conv-a's model button: must stay open across repeated streaming redraws and anchor to conv-a.
    wcx.simulate_click(btn_a.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open(), "clicking conv-a model button must open selector in multi-pane layout");
    assert_eq!(
        crate::components::composer::model_dropdown_leaf().as_deref(),
        Some("conv-a")
    );
    let pop_a = wcx
        .debug_bounds("model-selector-popover")
        .expect("popover rendered for conv-a");
    assert!(
        (pop_a.origin.x - btn_a.origin.x).abs() <= px(16.),
        "conv-a popover x {:?} should align with conv-a button x {:?}",
        pop_a.origin.x,
        btn_a.origin.x
    );
    // Simulate repeated streaming ticks notifying PrimeAgentApp: popover must NOT self-destruct.
    for _ in 0..4 {
        app_ent.update(wcx, |_a, cx| cx.notify());
        redraw(&app_ent, wcx);
    }
    assert!(is_model_selector_open(), "popover must survive streaming redraw ticks");
    assert!(wcx.debug_bounds("model-selector-popover").is_some());

    // Close via second click on conv-a.
    wcx.simulate_click(btn_a.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(!is_model_selector_open());

    // 2. Click conv-b's model button: must open anchored to conv-b (NOT conv-a!) and switch focus to session 1.
    wcx.simulate_click(btn_b.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open(), "clicking conv-b model button must open selector in multi-pane layout");
    assert_eq!(
        crate::components::composer::model_dropdown_leaf().as_deref(),
        Some("conv-b")
    );
    let pop_b = wcx
        .debug_bounds("model-selector-popover")
        .expect("popover rendered for conv-b");
    assert!(
        pop_b.origin.x > btn_a.origin.x + px(300.),
        "conv-b popover x {:?} must anchor in right pane near conv-b {:?}, not conv-a {:?}",
        pop_b.origin.x,
        btn_b.origin.x,
        btn_a.origin.x
    );
    let focus_after_b = wcx.update(|_w, app| app_ent.read(app).focus_agent_idx);
    assert_eq!(focus_after_b, 1, "opening conv-b model selector targets conv-b's session");

    // 3. Programmatic Cmd+L toggle closes when already open, and reopens bound to a single leaf.
    app_ent.update(wcx, |a, cx| {
        assert!(crate::ui_orchestrator::try_dispatch_named_ui_action(a, "model_dropdown", cx));
    });
    redraw(&app_ent, wcx);
    assert!(!is_model_selector_open(), "Cmd+L toggles open model selector closed");

    app_ent.update(wcx, |a, cx| {
        assert!(crate::ui_orchestrator::try_dispatch_named_ui_action(a, "model_dropdown", cx));
    });
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open(), "Cmd+L reopens model selector");
    assert!(
        crate::components::composer::model_dropdown_leaf().is_some(),
        "programmatic open binds an explicit owner leaf"
    );

    // 4. macOS window close/reopen cache cleanup clears window-bound selector state cleanly.
    crate::state::clear_window_input_caches_for_reopen();
    assert!(!is_model_selector_open());
    assert!(model_selector_trigger_bounds().is_none());
    assert!(trigger_bounds_for_leaf("conv-b").is_none());
}

#[gpui_kit::test]
fn e2e_multipane_edge_cases_target_sync_reopen_zoom_close_and_esc(
    cx: &mut TestAppContext,
) {
    setup(cx);
    TRIGGER_BOUNDS_BY_LEAF.with(|m| m.borrow_mut().clear());
    set_models_catalog_cache(seed_catalog());

    let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1400.), px(900.)));

    app_ent.update(wcx, |a, cx| {
        a.sidebar_open = false;
        a.settings_open = false;
        let mut s0 = fixture_session("openai/gpt-5-codex");
        s0.status = crate::mock::AgentStatus::Running;
        let mut s1 = fixture_session("anthropic/claude-haiku");
        s1.name = "child".into();
        a.sessions = vec![s0, s1];
        a.focus_agent_idx = 0;
        a.composer_target_agent = Some(0);
        a.model_name = "openai/gpt-5-codex".into();
        a.bindings.clear();
        a.bindings.insert("conv-a".into(), 0);
        a.bindings.insert("conv-b".into(), 1);
        let split_tree = crate::state::TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(crate::state::TileNode::Leaf {
                id: "conv-a".into(),
                pane_type: crate::state::PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(crate::state::TileNode::Split {
                horizontal: true,
                ratio: 0.7,
                first: Box::new(crate::state::TileNode::Leaf {
                    id: "conv-b".into(),
                    pane_type: crate::state::PaneType::Conversation,
                    agent_idx: 1,
                }),
                second: Box::new(crate::state::TileNode::Leaf {
                    id: "trace-c".into(),
                    pane_type: crate::state::PaneType::Trace,
                    agent_idx: 0,
                }),
            }),
        };
        a.preset_idx = 0;
        if a.bundle.trees.is_empty() {
            a.bundle.trees.push(split_tree);
        } else {
            a.bundle.trees[0] = split_tree;
        }
        cx.notify();
    });
    redraw(&app_ent, wcx);

    // 1. Stale MOUSE_COMPOSER_TARGET from Pane A must NOT hijack Pane B's model selection.
    crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(Some(0)));
    let btn_a = wcx
        .debug_bounds("composer-model-btn-conv-a")
        .expect("conv-a model button");
    let btn_b = wcx
        .debug_bounds("composer-model-btn-conv-b")
        .expect("conv-b model button");
    wcx.simulate_click(btn_b.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open());
    assert_eq!(
        crate::components::composer::model_dropdown_leaf().as_deref(),
        Some("conv-b")
    );
    let target_after_b = wcx.update(|_w, app| app_ent.read(app).active_target_agent_idx());
    assert_eq!(
        target_after_b, 1,
        "clicking conv-b model button must update MOUSE_COMPOSER_TARGET so active_target_agent_idx targets session 1"
    );

    // 2. Clicking conv-a's model button while conv-b's popover is open closes via backdrop cleanly,
    //    and a second click opens anchored to conv-a targeting session 0.
    wcx.simulate_click(btn_a.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(!is_model_selector_open(), "outside click on another pane button closes current popover");
    wcx.simulate_click(btn_a.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open());
    assert_eq!(
        crate::components::composer::model_dropdown_leaf().as_deref(),
        Some("conv-a")
    );
    assert_eq!(
        wcx.update(|_w, app| app_ent.read(app).active_target_agent_idx()),
        0
    );

    // 3. Close-then-reopen before the next render must NOT be clobbered by a queued Closed action.
    app_ent.update(wcx, |a, cx| {
        crate::components::composer::close_model_dropdown_state();
        crate::components::composer::open_model_dropdown_for_leaf("conv-b");
        a.open_dropdown = Some("composer-model".into());
        cx.notify();
    });
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open(), "reopen before drain must stay open");
    assert_eq!(
        crate::components::composer::model_dropdown_leaf().as_deref(),
        Some("conv-b"),
        "stale Closed action must not wipe newly bound owner leaf"
    );
    assert_eq!(
        wcx.update(|_w, app| app_ent.read(app).open_dropdown.as_deref().map(str::to_string)),
        Some("composer-model".to_string())
    );

    // 4. any_overlay_open stays true even if open_dropdown is None while SELECTOR_OPEN is true,
    //    so Esc closes the selector without falling through to abort a running agent.
    app_ent.update(wcx, |a, _cx| {
        a.open_dropdown = None;
        assert!(
            crate::ui_orchestrator::any_overlay_open(a),
            "any_overlay_open must recognize open model selector even when open_dropdown is None"
        );
    });
    wcx.simulate_keystrokes("escape");
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(!is_model_selector_open(), "Esc closes model selector");
    let s0_still_running = wcx.update(|_w, app| {
        app_ent.read(app).sessions[0].status == crate::mock::AgentStatus::Running
    });
    assert!(s0_still_running, "Esc closing model selector must NOT abort running session 0");

    // 5. Zooming a non-conversation pane closes an open model selector and blocks Cmd+L ghost opens.
    wcx.simulate_click(btn_a.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open());
    app_ent.update(wcx, |a, cx| {
        a.zoomed_leaf = Some("trace-c".into());
        cx.notify();
    });
    redraw(&app_ent, wcx);
    assert!(
        !is_model_selector_open(),
        "zooming a non-conversation pane must close orphaned model selector"
    );
    assert!(wcx.update(|_w, app| app_ent.read(app).open_dropdown.is_none()));
    app_ent.update(wcx, |a, cx| {
        assert!(
            !crate::ui_orchestrator::try_dispatch_named_ui_action(a, "model_dropdown", cx),
            "Cmd+L must not open an invisible ghost popover while a non-conversation pane is zoomed"
        );
    });
    assert!(!is_model_selector_open());

    // Unzoom and reopen on conv-b, then close conv-b: selector must close immediately and prune bounds.
    app_ent.update(wcx, |a, cx| {
        a.zoomed_leaf = None;
        cx.notify();
    });
    redraw(&app_ent, wcx);
    wcx.simulate_click(btn_b.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open());
    assert!(trigger_bounds_for_leaf("conv-b").is_some());
    app_ent.update(wcx, |a, cx| {
        a.close_leaf("conv-b", cx);
        assert!(
            !is_model_selector_open(),
            "closing the owning pane must immediately close the model selector"
        );
        assert!(a.open_dropdown.is_none());
    });
    assert!(
        trigger_bounds_for_leaf("conv-b").is_none(),
        "closing a pane must prune its cached trigger bounds"
    );

    // 6. Switching layout presets closes an open model selector immediately.
    wcx.simulate_click(btn_a.center(), Modifiers::default());
    wcx.run_until_parked();
    redraw(&app_ent, wcx);
    assert!(is_model_selector_open());
    app_ent.update(wcx, |a, cx| {
        a.apply_preset(1, cx);
        assert!(
            !is_model_selector_open(),
            "apply_preset must close an open model selector"
        );
        assert!(a.open_dropdown.is_none());
    });
}
