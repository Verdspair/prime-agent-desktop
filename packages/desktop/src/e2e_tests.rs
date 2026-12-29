#![cfg(all(test, feature = "test-support"))]

use gpui_kit::{Focusable, TestAppContext};
use serde_json::json;
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
}

/// Explicit test fixture sessions (never injected into `PrimeAgentApp::new`).
fn fixture_session(name: &str, cwd: &str, model: &str) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, cwd);
    s.role = AgentRole::Root;
    s.status = AgentStatus::Idle;
    s.model = model.to_string();
    s
}

fn seed_two_fixture_sessions(a: &mut crate::state::PrimeAgentApp) {
    let mut s0 = fixture_session("test-root", "C:\\test-work", "test/model-alpha");
    s0.blocks = vec![Block::UserText { text: "hello".into(), time: "12:00".into() }];
    let mut s1 = fixture_session("test-child", "C:\\test-work", "test/model-beta");
    s1.role = AgentRole::Child;
    s1.parent_idx = Some(0);
    a.sessions = vec![s0, s1];
    a.focus_agent_idx = 0;
}

/// Functional logic tests ONLY (callbacks, state transitions, message routing).
/// Verifies PrimeAgentApp starts empty/pending with zero mock data, then injects explicit fixtures.
#[gpui_kit::test]
fn e2e_functional_logic(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| {
        crate::state::PrimeAgentApp::new(window, cx)
    });
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 { cx.update(|w, cx| crate::test_redraw(w, cx)); cx.run_until_parked(); }

    // 0. Initial state MUST be pure pending/real-only: no mock sessions, no fake model/ctx/blocks/vars.
    cx.update(|_, cx| {
        let a = app_entity.read(cx);
        assert!(!a.bridge_connected, "bridge must not be connected in unit tests");
        assert_eq!(a.bridge_state_label, "pending connection");
        assert_eq!(a.model_name, "...");
        assert_eq!(a.thinking_level, "--");
        assert!(a.available_models.is_empty(), "available_models must start empty (no fake models)");
        assert!(a.inspect_detail.is_none());
        assert_eq!(a.sessions.len(), 1, "only one pending placeholder shell exists initially");
        assert!(a.sessions[0].blocks.is_empty(), "pending session must have zero fake chat blocks");
        assert!(a.sessions[0].vars.is_empty(), "pending session must have zero fake vars");
        assert_eq!(a.sessions[0].ctx_percent, None);
        assert_eq!(a.sessions[0].ctx_label, "--%");
        assert!(a.sessions[0].model != "qoder-Kimi-K3.2-Flash");
    });

    // Disconnected submit must NOT fabricate any block and must show clear notice.
    cx.update(|w, cx| {
        app_entity.update(cx, |a, cx| a.submit_composer_text("offline hello", w, cx));
    });
    cx.update(|_, cx| {
        let a = app_entity.read(cx);
        assert!(a.sessions[0].blocks.is_empty(), "offline submit must not append fake UserText/CodeCell");
        assert!(a.bridge_state_label.contains("Not connected to daemon yet"));
    });

    // Seed explicit test session fixtures for the remaining pure UI logic checks.
    app_entity.update(cx, |a, cx| {
        seed_two_fixture_sessions(a);
        a.vars_by_session.insert("sid-0".into(), vec![crate::mock::VarNode { name: "x".into(), type_name: "int".into(), preview: "1".into(), children: vec![], size_hint: "".into(), dirty_kind: None }]);
        cx.notify();
    });

    // 1. toggle_block flips expansion state idempotently
    let key = "test-block-1".to_string();
    let has_before = cx.update(|_, cx| app_entity.read(cx).expanded_blocks.contains(&key));
    app_entity.update(cx, |a, cx| a.toggle_block(&key, cx));
    let has_after = cx.update(|_, cx| app_entity.read(cx).expanded_blocks.contains(&key));
    assert!(!has_before && has_after, "toggle_block should add card key to expanded_blocks");

    // 2. focus_agent updates focus agent and model without mutating layout tree preset_idx
    let preset_before = cx.update(|_, cx| app_entity.read(cx).preset_idx);
    app_entity.update(cx, |a, cx| a.focus_agent(1, cx));
    let (focus_after, preset_after, model_after) = cx.update(|_, cx| {
        let a = app_entity.read(cx);
        (a.focus_agent_idx, a.preset_idx, a.model_name.clone())
    });
    assert_eq!(focus_after, 1, "focus_agent should update focus_agent_idx");
    assert_eq!(preset_after, preset_before, "focus_agent must not alter layout preset");
    assert_eq!(model_after, "test/model-beta", "focus_agent should sync model_name from agent");

    // vars_for_agent returns per-session variables, not shared
    app_entity.update(cx, |a, _cx| {
        a.vars_by_session.insert("sid-1".into(), vec![]);
        a.session_id_to_index.insert("sid-0".into(), 0);
        a.session_id_to_index.insert("sid-1".into(), 1);
    });
    let v0_len = cx.update(|_, cx| app_entity.read(cx).vars_for_agent(0).len());
    let v1_len = cx.update(|_, cx| app_entity.read(cx).vars_for_agent(1).len());
    assert_eq!(v0_len, 1);
    assert_eq!(v1_len, 0);

    // 3. ToggleSettings
    cx.dispatch_action(crate::ToggleSettings);
    assert!(cx.update(|_, cx| app_entity.read(cx).settings_open));
    cx.dispatch_action(crate::ToggleSettings);
    assert!(!cx.update(|_, cx| app_entity.read(cx).settings_open));

    // 4. PresetDebug action
    cx.dispatch_action(crate::PresetDebug);
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).preset_idx), 2);

    // 5. Disconnected Enter in composer preserves input and does not append blocks
    app_entity.update(cx, |a, cx| a.focus_agent(0, cx));
    let input_e = cx.update(|_, cx| app_entity.read(cx).composer.input.clone());
    cx.update(|w, cx| {
        let fh = input_e.read(cx).focus_handle(cx);
        w.focus(&fh, cx);
    });
    let before_blocks = cx.update(|_, cx| app_entity.read(cx).sessions[0].blocks.len());
    cx.simulate_input("hello from e2e test");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let after_blocks = cx.update(|_, cx| app_entity.read(cx).sessions[0].blocks.len());
    let input_val_after = cx.update(|_, cx| input_e.read(cx).value().to_string());
    assert_eq!(after_blocks, before_blocks, "offline Enter must not fabricate a message block");
    assert_eq!(input_val_after.trim(), "hello from e2e test", "offline Enter must preserve composer text");
}

#[gpui_kit::test]
fn e2e_heart_flow_and_slash(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 { cx.update(|w, cx| crate::test_redraw(w, cx)); cx.run_until_parked(); }

    let b_conv = cx.debug_bounds("focus-conv").expect("conversation pane exists");
    assert!(b_conv.size.width > gpui_kit::px(50.));

    app_entity.update(cx, |a, _cx| seed_two_fixture_sessions(a));
    let focus0 = cx.update(|_, cx| app_entity.read(cx).focus_agent_idx);
    app_entity.update(cx, |a, cx| a.toggle_block("msg-1", cx));
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).focus_agent_idx), focus0, "Expanding card must not switch focused agent");

    let preset0 = cx.update(|_, cx| app_entity.read(cx).preset_idx);
    app_entity.update(cx, |a, cx| a.focus_agent(1, cx));
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).focus_agent_idx), 1);
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).preset_idx), preset0);

    app_entity.update(cx, |a, cx| a.focus_agent(0, cx));
    let input_e = cx.update(|_, cx| app_entity.read(cx).composer.input.clone());
    cx.update(|w, cx| {
        let fh = input_e.read(cx).focus_handle(cx);
        w.focus(&fh, cx);
    });
    let blocks0 = cx.update(|_, cx| app_entity.read(cx).sessions[0].blocks.len());
    cx.simulate_input("/");
    for _ in 0..2 { cx.update(|w, cx| crate::test_redraw(w, cx)); cx.run_until_parked(); }
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let blocks1 = cx.update(|_, cx| app_entity.read(cx).sessions[0].blocks.len());
    let val_after_slash_enter = cx.update(|_, cx| input_e.read(cx).value().to_string());
    assert!(blocks1 == blocks0 || val_after_slash_enter.starts_with('/'), "Slash enter handled");
}

#[gpui_kit::test]
fn e2e_sidebar_and_image_card_logic(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 { cx.update(|w, cx| crate::test_redraw(w, cx)); cx.run_until_parked(); }

    // Seed explicit fixture sessions (disconnected -> session.new / fork RPCs must not run locally).
    app_entity.update(cx, |a, _cx| seed_two_fixture_sessions(a));
    let before_count = cx.update(|_, cx| app_entity.read(cx).sessions.len());
    cx.update(|_, cx| app_entity.update(cx, |a, cx| a.create_session_in_project(0, cx)));
    let after_count = cx.update(|_, cx| app_entity.read(cx).sessions.len());
    assert_eq!(after_count, before_count, "offline create_session_in_project must not fake a session");

    let preset0 = cx.update(|_, cx| app_entity.read(cx).preset_idx);
    app_entity.update(cx, |a, cx| a.fork_session(0, cx));
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).sessions.len()), before_count, "offline fork_session must not fake a session");
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).preset_idx), preset0);

    // rename_session offline must not mutate name
    app_entity.update(cx, |a, cx| a.rename_session(0, "offline-renamed".into(), cx));
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).sessions[0].name.clone()), "test-root");

    // Hide from rail: hides agent in sidebar without removing it from sessions
    app_entity.update(cx, |a, cx| a.hide_agent_from_rail(1, cx));
    assert!(cx.update(|_, cx| app_entity.read(cx).hidden_rail_agents.contains(&1)));
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).sessions.len()), before_count);
    app_entity.update(cx, |a, cx| { a.hidden_rail_agents.remove(&1); cx.notify(); });
    assert!(!cx.update(|_, cx| app_entity.read(cx).hidden_rail_agents.contains(&1)));

    app_entity.update(cx, |a, cx| { a.sidebar_menu = Some(("agent:0".to_string(), 40.0, 120.0)); cx.notify(); });
    assert!(cx.update(|_, cx| app_entity.read(cx).sidebar_menu.is_some()));
    app_entity.update(cx, |a, _cx| { a.sidebar_menu = None; });
}

#[gpui_kit::test]
fn e2e_sidebar_click_action_config_and_image_zoom(cx: &mut TestAppContext) {
    crate::components::interaction_prefs::set_sidebar_click_action(crate::components::interaction_prefs::SidebarClickAction::MainPane);
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
    use crate::components::interaction_prefs::{self, SidebarClickAction};

    interaction_prefs::set_sidebar_click_action(SidebarClickAction::MainPane);
    assert_eq!(interaction_prefs::sidebar_click_action(), SidebarClickAction::MainPane);
    assert_eq!(interaction_prefs::sidebar_click_action(), SidebarClickAction::MainPane);

    interaction_prefs::set_sidebar_click_action(SidebarClickAction::FocusOnly);
    assert_eq!(interaction_prefs::sidebar_click_action(), SidebarClickAction::FocusOnly);
    app_entity.update(cx, |a, _cx| seed_two_fixture_sessions(a));
    app_entity.update(cx, |a, cx| a.handle_sidebar_session_click(1, false, false, cx));
    assert_eq!(cx.update(|_, cx| app_entity.read(cx).focus_agent_idx), 1, "FocusOnly sets focus");
    assert_eq!(interaction_prefs::sidebar_click_action(), SidebarClickAction::FocusOnly);

    interaction_prefs::set_sidebar_click_action(SidebarClickAction::MainPane);
    assert_eq!(interaction_prefs::sidebar_click_action(), SidebarClickAction::MainPane);
}

#[test]
fn unit_history_conversion_and_session_list_mapping() {
    // user text + image, assistant thinking + text + ipython toolCall, toolResult with details.attachments + sentAgentMessages + diffs
    let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let history = json!({
        "activeSessionId": "sid-root",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Plot a square"}, {"type": "image", "data": b64, "mimeType": "image/png"}], "timestamp": 1700000000000i64},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "I should run python to plot."},
                {"type": "text", "text": "Sure, plotting now."},
                {"type": "toolCall", "id": "tc-1", "name": "ipython", "arguments": {"code": "import matplotlib.pyplot as plt\nplt.plot([1,2,3])"}}
            ]},
            {"role": "toolResult", "toolName": "ipython", "toolCallId": "tc-1", "content": [{"type": "text", "text": "ok"}], "details": {
                "stdout": "done", "stderr": "", "result": "42", "durationMs": 1234,
                "attachments": [{"mimeType": "image/png", "data": b64}],
                "sentAgentMessages": [{"message": "Plot finished", "receiverRole": "sibling", "target": {"sessionName": "peer-a"}, "deliveryStatus": "delivered"}]
            }}
        ]
    });
    let blocks = crate::bridge_state::convert_history_blocks(&history);
    let has_user = blocks.iter().any(|b| matches!(b, Block::UserText { text, .. } if text == "Plot a square"));
    let has_asst = blocks.iter().any(|b| matches!(b, Block::AssistantText { text } if text == "Sure, plotting now."));
    let cell = blocks.iter().find_map(|b| match b {
        Block::CodeCell { code, status, stdout, result, duration, .. } => Some((code.clone(), status.clone(), stdout.clone(), result.clone(), duration.clone())),
        _ => None,
    });
    assert!(has_user && has_asst, "expected user and assistant blocks");
    let (code, st, out, res, dur) = cell.expect("expected CodeCell from ipython toolCall merged with toolResult");
    assert!(code.contains("plt.plot"));
    assert_eq!(st, "ok");
    assert_eq!(out, "done");
    assert_eq!(res, "42");
    assert_eq!(dur, "1.23s");
    let img_count = blocks.iter().filter(|b| matches!(b, Block::ImageCard { path, .. } if std::path::Path::new(path).exists())).count();
    assert!(img_count >= 2, "expected materialized local image cards from user and toolResult attachments, got {}", img_count);
    assert!(blocks.iter().any(|b| matches!(b, Block::AgentMessage { direction, peer_name, body, .. } if direction == "out" && peer_name == "peer-a" && body == "Plot finished")));

    // Role mapping + parent_idx in apply_sessions_list_result is tested without network using pure item conversion.
    let item_root = json!({"activeSessionId": "a-root", "sessionId": "s-root", "sessionName": "main-root", "cwd": "/repo", "model": {"id": "claude-sonnet", "provider": "anthropic"}, "thinkingLevel": "high", "isStreaming": false});
    let item_child = json!({"activeSessionId": "a-child", "sessionId": "s-child", "sessionName": "child-1", "cwd": "/repo", "parentActiveSessionId": "a-root", "parentSessionId": "s-root", "model": {"id": "gpt-5", "provider": "openai"}, "isStreaming": true, "runtimeKind": "subagent"});
    let s_root = AgentSessionData::from_session_summary(&item_root, "...");
    let s_child = AgentSessionData::from_session_summary(&item_child, "...");
    assert_eq!(s_root.role, AgentRole::Root);
    assert_eq!(s_child.role, AgentRole::Child);
    assert_eq!(s_root.model, "anthropic/claude-sonnet");
    assert_eq!(s_child.model, "openai/gpt-5");
    assert_eq!(s_child.ctx_percent, None);
    assert_eq!(s_child.ctx_label, "--%");
}

#[gpui_kit::test]
fn audit_regressions_escape_slash(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| {
        crate::state::PrimeAgentApp::new(window, cx)
    });
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 { cx.update(|w, cx| crate::test_redraw(w, cx)); cx.run_until_parked(); }

    app_entity.update(cx, |a, _| {
        a.settings_open = true;
        a.zoomed_leaf = Some("main".into());
    });
    cx.update(|w, cx| crate::test_redraw(w, cx));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    app_entity.read_with(cx, |a, _| {
        assert!(!a.settings_open, "Esc must close settings modal");
        assert!(a.zoomed_leaf.is_some(), "Closing settings modal with Esc must NOT also unzoom pane in same press");
    });

    crate::components::command_palette::set_command_palette_open(true);
    cx.update(|w, cx| crate::test_redraw(w, cx));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!crate::components::command_palette::command_palette_is_open(), "Esc must close command palette");

    // /context opens context card (local, no fake LLM send)
    cx.update(|w, cx| {
        app_entity.update(cx, |a, cx| {
            a.submit_composer_text("/context", w, cx);
        });
    });
    assert!(crate::components::context_card::context_card_is_open(), "/context must open context card");
}

#[gpui_kit::test]
fn settings_all_tabs_render_no_panic(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| {
        crate::state::PrimeAgentApp::new(window, cx)
    });
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for tab in 0..7usize {
        app_entity.update(cx, |a, _| {
            a.settings_open = true;
            a.settings.open_tab = tab;
        });
        for _ in 0..3 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
        // Click language selector options on General tab
        if tab == 0 {
            for opt_idx in 0..3 {
                if let Some(b) = cx.debug_bounds(Box::leak(format!("settings-language-opt-{}", opt_idx).into_boxed_str())) {
                    let pt = gpui_kit::point(b.origin.x + b.size.width / 2.0, b.origin.y + b.size.height / 2.0);
                    cx.simulate_click(pt, gpui_kit::Modifiers::default());
                    cx.update(|w, cx| crate::test_redraw(w, cx));
                    cx.run_until_parked();
                }
            }
        }
    }
}
