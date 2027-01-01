#![cfg(feature = "test-support")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::{px, size, App, Entity, Modifiers, TestAppContext, VisualTestContext};
use serde_json::{json, Value};

use crate::bridge_state::{
    apply_daemon_state_to_app, apply_session_stats_payload, apply_sessions_list_result,
    handle_model_or_thinking_rpc_response, pump_bridge_events, BridgeConnectionState, BridgeController,
};
use crate::components::{composer, model_selector, settings_real};
use crate::state::{PaneType, PrimeAgentApp, TileNode};

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
    crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
    composer::clear_model_dropdown_state();
    model_selector::set_model_selector_open(false);
    model_selector::clear_thinking_capabilities();
    let _ = model_selector::take_model_selector_actions();
}

fn redraw(cx: &mut VisualTestContext) {
    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
}

fn click_dbg(wcx: &mut VisualTestContext, sel: &str) -> bool {
    let leaked: &'static str = Box::leak(sel.to_string().into_boxed_str());
    if let Some(b) = wcx.debug_bounds(leaked) {
        wcx.simulate_click(b.center(), Modifiers::default());
        redraw(wcx);
        true
    } else {
        false
    }
}

struct MiniIpcDaemon {
    received: Arc<Mutex<Vec<Value>>>,
    outbox: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    endpoint: String,
}

impl MiniIpcDaemon {
    fn start(tag: &str) -> Self {
        use std::sync::atomic::Ordering;
        let mut server = crate::ipc::test_server::TestIpcServer::bind_nonblocking(tag);
        let endpoint = server.endpoint().to_string();
        let received = Arc::new(Mutex::new(Vec::new()));
        let outbox: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (r_t, o_t, s_t) = (received.clone(), outbox.clone(), stop.clone());
        let join = std::thread::spawn(move || {
            let mut conn_opt = None;
            while !s_t.load(Ordering::Acquire) {
                if conn_opt.is_none() {
                    match server.try_accept() {
                        Ok(Some(c)) => conn_opt = Some(c),
                        Ok(None) => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                let Some(ref mut conn) = conn_opt else { continue };
                let msgs = conn.try_read_json_lines();
                if !msgs.is_empty() {
                    r_t.lock().unwrap().extend(msgs);
                }
                let batch = std::mem::take(&mut *o_t.lock().unwrap());
                for line in batch {
                    let mut bytes = line.into_bytes();
                    bytes.push(b'\n');
                    if conn.write_all(&bytes).is_err() {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Self { received, outbox, stop, join: Some(join), endpoint }
    }

    fn attach(&self, app: &mut PrimeAgentApp) {
        let mut res = crate::bridge_client::BridgeClient::connect(&self.endpoint);
        for _ in 0..60 {
            if res.is_ok() { break; }
            std::thread::sleep(Duration::from_millis(20));
            res = crate::bridge_client::BridgeClient::connect(&self.endpoint);
        }
        let client = res.expect("connect BridgeClient to test ipc");
        let ctrl = Arc::new(BridgeController::new());
        ctrl.set_state(BridgeConnectionState::Connected);
        if let Ok(mut g) = ctrl.client.lock() { *g = Some(client); }
        app.bridge = Some(ctrl);
        app.bridge_connected = true;
    }

    fn by_method(&self, method: &str) -> Vec<Value> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("method").and_then(Value::as_str) == Some(method))
            .cloned()
            .collect()
    }

    fn wait_for_method(&self, method: &str, min_count: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let found = self.by_method(method);
            if found.len() >= min_count || Instant::now() > deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn push_event(&self, event: Value) {
        self.outbox.lock().unwrap().push(event.to_string());
    }
}

impl Drop for MiniIpcDaemon {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn seed_official_models_catalog() {
    let models_json = json!({
        "models": [
            {
                "provider": "prime-inference",
                "id": "openai/gpt-5.2",
                "name": "GPT-5.2",
                "contextWindow": 400000,
                "reasoning": true,
                "thinkingLevelMap": {
                    "minimal": null,
                    "low": "low",
                    "medium": "medium",
                    "high": "high",
                    "xhigh": "xhigh",
                    "max": null
                }
            },
            {
                "provider": "google-vertex",
                "id": "gemini-1.5-flash",
                "name": "Gemini 1.5 Flash",
                "contextWindow": 1000000,
                "reasoning": false
            },
            {
                "provider": "prime-inference",
                "id": "google/gemini-2.5-pro",
                "name": "Gemini 2.5 Pro",
                "contextWindow": 1000000,
                "reasoning": true,
                "thinkingLevelMap": {
                    "off": null,
                    "minimal": null,
                    "low": null,
                    "medium": null,
                    "high": "high",
                    "xhigh": null,
                    "max": null
                }
            },
            {
                "provider": "prime-inference",
                "id": "anthropic/claude-opus-4.7",
                "name": "Claude Opus 4.7",
                "contextWindow": 1000000,
                "reasoning": true,
                "thinkingLevelMap": {
                    "minimal": null,
                    "low": "low",
                    "medium": "medium",
                    "high": "high",
                    "xhigh": "xhigh",
                    "max": "max"
                }
            },
            {
                "provider": "custom",
                "id": "all-seven",
                "name": "All Seven Levels",
                "contextWindow": 200000,
                "reasoning": true,
                "thinkingLevelMap": {
                    "xhigh": "xhigh",
                    "max": "max"
                }
            }
        ]
    });
    let catalog = model_selector::parse_models_from_json(&models_json);
    model_selector::set_models_catalog_cache(catalog);
}

fn mount_app<'a>(cx: &'a mut TestAppContext) -> (Entity<PrimeAgentApp>, &'a mut VisualTestContext) {
    setup(cx);
    seed_official_models_catalog();
    let (app_ent, wcx) = cx.add_window_view(|w, cx| {
        w.activate_window();
        PrimeAgentApp::new(w, cx)
    });
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1440.), px(900.)));
    (app_ent, wcx)
}

#[gpui_kit::test]
fn thinking_levels_upstream_repro(cx: &mut TestAppContext) {
    let (app_ent, wcx) = mount_app(cx);

    app_ent.update(wcx, |app, cx| {
        let list_payload = json!({
            "activeSessionId": "act-gpt52",
            "sessions": [
                {
                    "activeSessionId": "act-gpt52",
                    "sessionId": "sid-gpt52",
                    "sessionName": "GPT-5.2 session",
                    "cwd": "/repo",
                    "model": {
                        "provider": "prime-inference",
                        "id": "openai/gpt-5.2",
                        "reasoning": true,
                        "thinkingLevelMap": {
                            "minimal": null,
                            "low": "low",
                            "medium": "medium",
                            "high": "high",
                            "xhigh": "xhigh",
                            "max": null
                        }
                    },
                    "thinkingLevel": "medium",
                    "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh"],
                    "isStreaming": false
                },
                {
                    "activeSessionId": "act-flash",
                    "sessionId": "sid-flash",
                    "sessionName": "Flash session",
                    "cwd": "/repo",
                    "model": {
                        "provider": "google-vertex",
                        "id": "gemini-1.5-flash",
                        "reasoning": false
                    },
                    "thinkingLevel": "off",
                    "availableThinkingLevels": ["off"],
                    "isStreaming": false
                }
            ]
        });
        apply_sessions_list_result(app, &list_payload, cx);
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf {
                id: "beside-a".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(TileNode::Leaf {
                id: "beside-b".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 1,
            }),
        };
        app.bindings.insert("beside-a".into(), 0);
        app.bindings.insert("beside-b".into(), 1);
        app.focus_agent_idx = 0;
        cx.notify();
    });
    redraw(wcx);

    // 1) Pane A (openai/gpt-5.2): off/low/medium/high/xhigh visible; minimal/max absent.
    assert!(wcx.debug_bounds("thinking-beside-a-medium").is_some(), "gpt-5.2 renders medium");
    assert!(wcx.debug_bounds("thinking-beside-a-off").is_some(), "gpt-5.2 renders off");
    assert!(wcx.debug_bounds("thinking-beside-a-xhigh").is_some(), "gpt-5.2 renders xhigh");
    assert!(wcx.debug_bounds("thinking-beside-a-minimal").is_none(), "gpt-5.2 omits minimal");
    assert!(wcx.debug_bounds("thinking-beside-a-max").is_none(), "gpt-5.2 omits max");

    // 2) Pane B (google-vertex/gemini-1.5-flash, reasoning: false): pill hidden completely.
    assert!(wcx.debug_bounds("thinking-beside-b-high").is_none(), "non-reasoning hides high");
    assert!(wcx.debug_bounds("thinking-beside-b-off").is_none(), "non-reasoning hides off");

    // 3) Settings -> Model tab: global default includes max (opt-6); session shows focused model's levels.
    settings_real::on_settings_rpc_response(
        "settings.get",
        true,
        &json!({ "settings": { "defaultThinkingLevel": "high" }, "path": "/tmp/settings.json" }),
        None,
    );
    app_ent.update(wcx, |app, cx| {
        app.settings_open = true;
        app.settings.open_tab = 2;
        cx.notify();
    });
    redraw(wcx);

    assert!(wcx.debug_bounds("default-thinking-opt-6").is_some(), "global default includes max at opt-6");
    assert!(wcx.debug_bounds("settings-thinking-medium").is_some(), "settings session shows medium");
    assert!(wcx.debug_bounds("settings-thinking-max").is_none(), "settings session hides max");

    // Switch focus to non-reasoning session -> Settings immediately switches to unsupported notice.
    app_ent.update(wcx, |app, cx| {
        app.focus_agent(1, cx);
    });
    redraw(wcx);
    assert!(wcx.debug_bounds("settings-thinking-unsupported").is_some(), "non-reasoning shows unsupported notice in Settings");
    assert!(wcx.debug_bounds("settings-thinking-medium").is_none(), "non-reasoning hides medium in Settings");
}

#[gpui_kit::test]
fn thinking_levels_fixed_single_level_and_narrow_pane_wrap(cx: &mut TestAppContext) {
    let (app_ent, wcx) = mount_app(cx);
    let daemon = MiniIpcDaemon::start("tl-fixed");

    app_ent.update(wcx, |app, cx| {
        daemon.attach(app);
        apply_sessions_list_result(
            app,
            &json!({
                "activeSessionId": "act-fixed",
                "sessions": [
                    {
                        "activeSessionId": "act-fixed",
                        "sessionId": "sid-fixed",
                        "sessionName": "Gemini 2.5 Pro",
                        "cwd": "/repo",
                        "model": { "provider": "prime-inference", "id": "google/gemini-2.5-pro" },
                        "thinkingLevel": "high",
                        "availableThinkingLevels": ["high"],
                        "isStreaming": false
                    },
                    {
                        "activeSessionId": "act-seven",
                        "sessionId": "sid-seven",
                        "sessionName": "All Seven",
                        "cwd": "/repo",
                        "model": { "provider": "custom", "id": "all-seven" },
                        "thinkingLevel": "medium",
                        "availableThinkingLevels": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                        "isStreaming": false
                    }
                ]
            }),
            cx,
        );
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Leaf {
            id: "leaf-fixed".into(),
            pane_type: PaneType::Conversation,
            agent_idx: 0,
        };
        app.bindings.insert("leaf-fixed".into(), 0);
        app.focus_agent_idx = 0;
        cx.notify();
    });
    redraw(wcx);

    // Fixed single-level model renders only 'high' badge and cycling emits 0 RPCs.
    assert!(wcx.debug_bounds("thinking-leaf-fixed-high").is_some(), "fixed model shows high badge");
    assert!(wcx.debug_bounds("thinking-leaf-fixed-low").is_none(), "fixed model omits low");
    assert!(wcx.debug_bounds("thinking-leaf-fixed-max").is_none(), "fixed model omits max");
    app_ent.update(wcx, |app, cx| {
        app.cycle_thinking_level_for_agent(0, cx);
    });
    redraw(wcx);
    assert!(daemon.by_method("thinking.set").is_empty(), "cycling fixed model must emit 0 RPCs");
    assert!(
        app_ent.read_with(wcx, |a, _| a.bridge_state_label.contains("fixed at high")),
        "cycling fixed model sets status notice"
    );

    // Narrow pane (440px) with all 7 thinking levels wraps cleanly without clipping composer-ctx-pill.
    wcx.simulate_resize(size(px(440.), px(700.)));
    app_ent.update(wcx, |app, cx| {
        app.sidebar_open = false;
        app.bundle.trees[0] = TileNode::Leaf {
            id: "leaf-narrow".into(),
            pane_type: PaneType::Conversation,
            agent_idx: 1,
        };
        app.bindings.insert("leaf-narrow".into(), 1);
        app.focus_agent_idx = 1;
        cx.notify();
    });
    redraw(wcx);

    for lvl in crate::thinking_levels::ALL_THINKING_LEVELS {
        let sel: &'static str = Box::leak(format!("thinking-leaf-narrow-{}", lvl).into_boxed_str());
        assert!(wcx.debug_bounds(sel).is_some(), "narrow 7-level composer renders {}", lvl);
    }
    let ctx_b = wcx.debug_bounds("composer-ctx-pill").expect("composer-ctx-pill rendered in narrow pane");
    assert!(
        f32::from(ctx_b.right()) <= 445.0,
        "composer-ctx-pill must stay within 440px pane width (right={:?})",
        ctx_b.right()
    );
}

#[gpui_kit::test]
fn thinking_levels_multipane_click_clamp_rollback_race_and_events(cx: &mut TestAppContext) {
    let (app_ent, wcx) = mount_app(cx);
    let daemon = MiniIpcDaemon::start("tl-race");

    app_ent.update(wcx, |app, cx| {
        daemon.attach(app);
        apply_sessions_list_result(
            app,
            &json!({
                "activeSessionId": "act-a",
                "sessions": [
                    {
                        "activeSessionId": "act-a",
                        "sessionId": "sid-a",
                        "sessionName": "Pane A",
                        "cwd": "/repo",
                        "model": { "provider": "prime-inference", "id": "openai/gpt-5.2" },
                        "thinkingLevel": "high",
                        "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh"],
                        "isStreaming": false
                    },
                    {
                        "activeSessionId": "act-b",
                        "sessionId": "sid-b",
                        "sessionName": "Pane B",
                        "cwd": "/repo",
                        "model": { "provider": "prime-inference", "id": "anthropic/claude-opus-4.7" },
                        "thinkingLevel": "max",
                        "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh", "max"],
                        "isStreaming": false
                    }
                ]
            }),
            cx,
        );
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf { id: "pane-a".into(), pane_type: PaneType::Conversation, agent_idx: 0 }),
            second: Box::new(TileNode::Leaf { id: "pane-b".into(), pane_type: PaneType::Conversation, agent_idx: 1 }),
        };
        app.bindings.insert("pane-a".into(), 0);
        app.bindings.insert("pane-b".into(), 1);
        app.focus_agent_idx = 0;
        cx.notify();
    });
    redraw(wcx);

    // 1) Click 'medium' in Pane A -> sends thinking.set targeting act-a without mutating Pane B.
    assert!(click_dbg(wcx, "thinking-pane-a-medium"), "click medium in pane A");
    let sent = daemon.wait_for_method("thinking.set", 1);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["params"]["sessionId"], "act-a");
    assert_eq!(sent[0]["params"]["level"], "medium");
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("medium"));
        assert_eq!(a.sessions[1].thinking_level.as_deref(), Some("max"));
    });

    // 2) Cross-pane RPC race: focus switches to Pane B before Pane A's clamped response arrives.
    app_ent.update(wcx, |app, cx| {
        app.focus_agent(1, cx);
        handle_model_or_thinking_rpc_response(
            app,
            "thinking.set:act-a|max",
            true,
            &json!({
                "thinkingLevel": "xhigh",
                "requestedLevel": "max",
                "clamped": true,
                "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh"],
                "activeSessionId": "act-a"
            }),
            None,
        );
        cx.notify();
    });
    redraw(wcx);
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("xhigh"), "Pane A clamped to xhigh");
        assert_eq!(a.sessions[1].thinking_level.as_deref(), Some("max"), "Pane B untouched by Pane A response");
        assert_eq!(a.thinking_level, "max", "focused mirror remains Pane B's max");
        assert!(a.bridge_state_label.contains("clamped to xhigh"), "clamp notice surfaced");
    });

    // 3) thinking.set failure rolls back previous level on targeted session and emits error toast.
    app_ent.update(wcx, |app, cx| {
        app.set_thinking_level_for_agent(0, "low".into(), cx);
        assert_eq!(app.sessions[0].thinking_level.as_deref(), Some("low"));
        handle_model_or_thinking_rpc_response(
            app,
            "thinking.set:act-a|low",
            false,
            &json!({}),
            Some("daemon rejected"),
        );
        cx.notify();
    });
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("xhigh"), "rolled back to xhigh");
        assert!(
            a.gui_toasts.iter().any(|t| t.message.contains("Set thinking level failed")),
            "error toast pushed on thinking.set failure"
        );
    });

    // 4) model.set clamping on Pane B (opus-4.7 at max -> gpt-5.2 clamped to xhigh).
    app_ent.update(wcx, |app, cx| {
        app.focus_agent(1, cx);
        app.composer_target_agent = Some(1);
        app.select_model_with_provider("openai/gpt-5.2".into(), Some("prime-inference".into()), cx);
        // Optimistically clamped immediately from catalog!
        assert_eq!(app.sessions[1].thinking_level.as_deref(), Some("xhigh"));
        handle_model_or_thinking_rpc_response(
            app,
            "model.set:act-b|prime-inference/openai/gpt-5.2",
            true,
            &json!({
                "model": {
                    "provider": "prime-inference",
                    "id": "openai/gpt-5.2",
                    "reasoning": true,
                    "supportedThinkingLevels": ["off", "low", "medium", "high", "xhigh"]
                },
                "thinkingLevel": "xhigh",
                "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh"],
                "activeSessionId": "act-b"
            }),
            None,
        );
        cx.notify();
    });
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[1].thinking_level.as_deref(), Some("xhigh"));
        assert_eq!(a.thinking_level, "xhigh");
        assert_eq!(
            a.sessions[1].available_thinking_levels.as_deref(),
            Some(&["off".to_string(), "low".into(), "medium".into(), "high".into(), "xhigh".into()][..])
        );
        assert!(a.bridge_state_label.contains("adjusted to xhigh"), "model switch clamp notice shown");
    });

    // 5) Incoming session.event thinking_level_changed updates background Pane A without disturbing Pane B.
    daemon.push_event(json!({
        "event": "session.event",
        "sessionId": "act-a",
        "data": { "type": "thinking_level_changed", "level": "off" }
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        app_ent.update(wcx, |app, cx| {
            pump_bridge_events(app, cx);
            cx.notify();
        });
        if app_ent.read_with(wcx, |a, _| a.sessions[0].thinking_level.as_deref() == Some("off"))
            || Instant::now() > deadline
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("off"), "background Pane A updated via event");
        assert_eq!(a.sessions[1].thinking_level.as_deref(), Some("xhigh"), "focused Pane B unaffected");
        assert_eq!(a.thinking_level, "xhigh");
    });

    // 6) apply_daemon_state_to_app updates background session capabilities without hijacking focused mirror.
    app_ent.update(wcx, |app, _| {
        apply_daemon_state_to_app(
            app,
            &json!({
                "activeSessionId": "act-a",
                "thinkingLevel": "low",
                "availableThinkingLevels": ["low", "medium", "high"]
            }),
        );
    });
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("low"));
        assert_eq!(
            a.sessions[0].available_thinking_levels.as_deref(),
            Some(&["low".to_string(), "medium".into(), "high".into()][..])
        );
        assert_eq!(a.thinking_level, "xhigh");
    });
}

#[gpui_kit::test]
fn thinking_levels_shift_tab_cycling_and_popover_guard(cx: &mut TestAppContext) {
    let (app_ent, wcx) = mount_app(cx);
    let daemon = MiniIpcDaemon::start("tl-shifttab");

    app_ent.update(wcx, |app, cx| {
        daemon.attach(app);
        apply_sessions_list_result(
            app,
            &json!({
                "activeSessionId": "act-st",
                "sessions": [
                    {
                        "activeSessionId": "act-st",
                        "sessionId": "sid-st",
                        "sessionName": "ShiftTab Session",
                        "cwd": "/repo",
                        "model": { "provider": "prime-inference", "id": "openai/gpt-5.2" },
                        "thinkingLevel": "xhigh",
                        "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh"],
                        "isStreaming": false
                    },
                    {
                        "activeSessionId": "act-noreason",
                        "sessionId": "sid-noreason",
                        "sessionName": "Flash",
                        "cwd": "/repo",
                        "model": { "provider": "google-vertex", "id": "gemini-1.5-flash", "reasoning": false },
                        "thinkingLevel": "off",
                        "availableThinkingLevels": ["off"],
                        "isStreaming": false
                    }
                ]
            }),
            cx,
        );
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Leaf {
            id: "leaf-st".into(),
            pane_type: PaneType::Conversation,
            agent_idx: 0,
        };
        app.bindings.insert("leaf-st".into(), 0);
        app.focus_agent_idx = 0;
        cx.notify();
    });
    redraw(wcx);

    // Focus composer Textarea and type indented text to verify Shift+Tab cycles thinking without outdenting text.
    let input_ent = app_ent.read_with(wcx, |a, _| a.composer.input.clone());
    wcx.update(|w, cx| {
        input_ent.update(cx, |st, cx| {
            st.set_value("    keep indent", w, cx);
            st.focus(w, cx);
        });
    });
    redraw(wcx);

    wcx.simulate_keystrokes("shift-tab");
    redraw(wcx);
    assert_eq!(app_ent.read_with(wcx, |a, _| a.thinking_level.clone()), "off", "xhigh wraps to off");
    assert_eq!(input_ent.read_with(wcx, |st, _| st.value().to_string()), "    keep indent", "textarea text untouched");

    wcx.simulate_keystrokes("shift-tab");
    redraw(wcx);
    assert_eq!(app_ent.read_with(wcx, |a, _| a.thinking_level.clone()), "low", "off advances to low");

    // Open Model Selector popover -> Shift+Tab MUST NOT cycle thinking level!
    app_ent.update(wcx, |app, cx| {
        composer::open_model_dropdown_for_leaf("leaf-st");
        app.open_dropdown = Some("composer-model".into());
        cx.notify();
    });
    redraw(wcx);
    wcx.simulate_keystrokes("shift-tab");
    redraw(wcx);
    assert_eq!(
        app_ent.read_with(wcx, |a, _| a.thinking_level.clone()),
        "low",
        "Shift+Tab must not cycle thinking while Model Selector is open"
    );

    // Close Model Selector, focus non-reasoning session -> cycle_thinking emits 0 new RPCs & sets notice.
    let before_count = daemon.by_method("thinking.set").len();
    app_ent.update(wcx, |app, cx| {
        composer::close_model_dropdown_state();
        app.open_dropdown = None;
        app.focus_agent(1, cx);
        app.cycle_thinking_level_for_agent(1, cx);
    });
    redraw(wcx);
    assert_eq!(daemon.by_method("thinking.set").len(), before_count, "non-reasoning cycle emits 0 RPCs");
    assert_eq!(
        app_ent.read_with(wcx, |a, _| a.bridge_state_label.clone()),
        crate::thinking_levels::unsupported_notice()
    );
}

#[gpui_kit::test]
fn thinking_levels_legacy_daemon_fallback_and_slash_effort(cx: &mut TestAppContext) {
    let (app_ent, wcx) = mount_app(cx);
    let daemon = MiniIpcDaemon::start("tl-legacy");

    // Legacy daemon summary with bare model string and no availableThinkingLevels / reasoning.
    app_ent.update(wcx, |app, cx| {
        daemon.attach(app);
        apply_sessions_list_result(
            app,
            &json!({
                "activeSessionId": "act-leg",
                "sessions": [{
                    "activeSessionId": "act-leg",
                    "sessionId": "sid-leg",
                    "sessionName": "Legacy",
                    "cwd": "/repo",
                    "model": "custom/unknown-legacy",
                    "thinkingLevel": "high",
                    "isStreaming": false
                }]
            }),
            cx,
        );
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Leaf {
            id: "leaf-leg".into(),
            pane_type: PaneType::Conversation,
            agent_idx: 0,
        };
        app.bindings.insert("leaf-leg".into(), 0);
        app.focus_agent_idx = 0;
        cx.notify();
    });
    redraw(wcx);

    for lvl in crate::thinking_levels::LEGACY_FALLBACK_LEVELS {
        let sel: &'static str = Box::leak(format!("thinking-leaf-leg-{}", lvl).into_boxed_str());
        assert!(wcx.debug_bounds(sel).is_some(), "legacy daemon renders fallback level {}", lvl);
    }

    // Switch to gpt-5.2 with authoritative levels -> /effort max rejected locally without RPC; /effort medium sends thinking.set.
    app_ent.update(wcx, |app, cx| {
        app.apply_session_thinking_state(
            0,
            Some("high".into()),
            Some(vec!["off".into(), "low".into(), "medium".into(), "high".into(), "xhigh".into()]),
        );
        cx.notify();
    });
    wcx.update(|w, cx| {
        app_ent.update(cx, |app, cx| {
            app.submit_composer_text_for_leaf("/effort max", "leaf-leg", 0, w, cx);
        });
    });
    redraw(wcx);
    assert!(daemon.by_method("thinking.set").is_empty(), "/effort max on gpt-5.2 must not send RPC");
    assert!(
        app_ent.read_with(wcx, |a, _| {
            a.sessions[0].blocks.iter().any(|b| format!("{:?}", b).contains("not supported by this model"))
        }),
        "/effort max pushes unsupported model notice"
    );

    wcx.update(|w, cx| {
        app_ent.update(cx, |app, cx| {
            app.submit_composer_text_for_leaf("/effort medium", "leaf-leg", 0, w, cx);
        });
    });
    redraw(wcx);
    let sent = daemon.wait_for_method("thinking.set", 1);
    assert_eq!(sent.len(), 1, "/effort medium routes through thinking.set");
    assert_eq!(sent[0]["params"]["level"], "medium");
}

#[gpui_kit::test]
fn thinking_levels_session_replaced_multipane_isolation_and_model_rollback(cx: &mut TestAppContext) {
    setup(cx);
    seed_official_models_catalog();
    let daemon = MiniIpcDaemon::start("tl-review-fixes");
    let (app_ent, wcx) = mount_app(cx);

    // Seed Pane A (opus-4.7 at max) and Pane B (unknown thinking_level: None, model "...").
    app_ent.update(wcx, |app, cx| {
        daemon.attach(app);
        apply_sessions_list_result(
            app,
            &json!({
                "activeSessionId": "act-a",
                "sessions": [
                    {
                        "activeSessionId": "act-a",
                        "sessionId": "ps-a",
                        "sessionName": "Pane A",
                        "cwd": "/tmp/a",
                        "model": {
                            "provider": "prime-inference",
                            "id": "anthropic/claude-opus-4.7",
                            "reasoning": true,
                            "thinkingLevelMap": { "off": "off", "minimal": null, "low": "low", "medium": "medium", "high": "high", "xhigh": "xhigh", "max": "max" }
                        },
                        "thinkingLevel": "max",
                        "availableThinkingLevels": ["off", "low", "medium", "high", "xhigh", "max"],
                        "isStreaming": false
                    },
                    {
                        "activeSessionId": "act-b",
                        "sessionId": "ps-b",
                        "sessionName": "Pane B",
                        "cwd": "/tmp/b",
                        "isStreaming": false
                    }
                ]
            }),
            cx,
        );
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf {
                id: "pane-a".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(TileNode::Leaf {
                id: "pane-b".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 1,
            }),
        };
        app.bindings.insert("pane-a".into(), 0);
        app.bindings.insert("pane-b".into(), 1);
        app.focus_agent_idx = 0;
        crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(Some(0)));
        app.composer_target_agent = Some(0);
        cx.notify();
    });
    redraw(wcx);

    // 1) Unfocused Pane B (thinking_level: None, model "...") must NOT inherit Pane A's "max" or opus-4.7 catalog!
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.thinking_level, "max");
        assert_eq!(
            a.resolved_thinking_level_for_agent(1),
            "--",
            "unfocused pane with unknown thinking_level must not inherit focused pane's level"
        );
        let (_, auth_b) = a.resolved_thinking_capabilities_for_agent(1);
        assert!(!auth_b, "unfocused pane with unknown model must not inherit focused pane's model catalog");
    });

    // 2) Clicking Pane B's pane surface switches focus, clears stale MOUSE_COMPOSER_TARGET, and clears leaked thinking_level.
    assert!(click_dbg(wcx, "pane-b"), "click Pane B conversation pane");
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.focus_agent_idx, 1, "clicking pane-b focuses slot 1");
        assert_eq!(a.active_target_agent_idx(), 1, "stale MOUSE_COMPOSER_TARGET cleared on pane click");
        assert_eq!(a.thinking_level, "--", "switching to pane with unknown thinking_level must not leak Pane A's max");
    });

    // 3) Provider-qualified slash model switch on Pane A sends "prime-inference/openai/gpt-5.2",
    //    keeps Pane B unblocked for concurrent session.stats, and rolls back model + thinking + capabilities on failure!
    app_ent.update(wcx, |app, cx| {
        app.focus_agent(0, cx);
        app.select_model_with_provider("openai/gpt-5.2".into(), Some("prime-inference".into()), cx);
        assert_eq!(app.sessions[0].model, "openai/gpt-5.2");
        assert_eq!(app.sessions[0].thinking_level.as_deref(), Some("xhigh"));
    });
    let model_rpcs = daemon.wait_for_method("model.set", 1);
    assert_eq!(
        model_rpcs[0]["params"]["model"],
        "prime-inference/openai/gpt-5.2",
        "model.set RPC must carry explicit provider prefix for slash-containing model ids"
    );

    // While Pane A's model.set is still pending, session.stats for Pane B MUST still apply to Pane B!
    app_ent.update(wcx, |app, cx| {
        apply_session_stats_payload(
            app,
            "act-b",
            &json!({
                "model": { "provider": "prime-inference", "id": "google/gemini-2.5-pro", "reasoning": true },
                "thinkingLevel": "high",
                "availableThinkingLevels": ["high"]
            }),
            None,
        );
        cx.notify();
    });
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[1].model, "google/gemini-2.5-pro", "Pane B stats must not be blocked by Pane A model.set");
        assert_eq!(a.sessions[1].thinking_level.as_deref(), Some("high"));
        assert_eq!(a.sessions[1].available_thinking_levels.as_deref(), Some(&["high".to_string()][..]));
    });

    // Now fail Pane A's model.set -> must roll back model, thinking_level, AND available_thinking_levels to opus-4.7!
    app_ent.update(wcx, |app, cx| {
        handle_model_or_thinking_rpc_response(
            app,
            "model.set:act-a|prime-inference/openai/gpt-5.2",
            false,
            &json!({}),
            Some("provider auth failed"),
        );
        cx.notify();
    });
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].model, "anthropic/claude-opus-4.7", "model rolled back on failure");
        assert_eq!(a.model_name, "anthropic/claude-opus-4.7", "focused model_name rolled back on failure");
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("max"), "thinking_level rolled back on failure");
        assert_eq!(
            a.sessions[0].available_thinking_levels.as_deref(),
            Some(&["off".to_string(), "low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()][..]),
            "available_thinking_levels rolled back on failure"
        );
    });

    // 4) In-place session.replaced with new state immediately replaces model/thinking/capabilities (hiding composer pill for non-reasoning).
    daemon.push_event(json!({
        "event": "session.replaced",
        "sessionId": "act-a",
        "data": {
            "activeSessionId": "act-a",
            "state": {
                "activeSessionId": "act-a",
                "sessionId": "ps-a-v2",
                "model": { "provider": "google-vertex", "id": "gemini-1.5-flash", "reasoning": false },
                "thinkingLevel": "off",
                "availableThinkingLevels": ["off"]
            }
        }
    }));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        app_ent.update(wcx, |app, cx| {
            pump_bridge_events(app, cx);
        });
        redraw(wcx);
        if app_ent.read_with(wcx, |a, _| a.sessions[0].model == "google-vertex/gemini-1.5-flash") {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for session.replaced state update");
        std::thread::sleep(Duration::from_millis(15));
    }
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level.as_deref(), Some("off"));
        assert_eq!(a.sessions[0].available_thinking_levels.as_deref(), Some(&["off".to_string()][..]));
        assert_eq!(a.thinking_level, "off");
        assert_eq!(a.model_name, "google-vertex/gemini-1.5-flash");
    });
    assert!(wcx.debug_bounds("thinking-pane-a-max").is_none(), "old opus max button hidden after session.replaced");
    assert!(wcx.debug_bounds("thinking-pane-a-off").is_none(), "non-reasoning pill hidden after session.replaced");

    // 5) In-place session.replaced WITHOUT state clears stale capabilities instead of leaking previous session.
    daemon.push_event(json!({
        "event": "session.replaced",
        "sessionId": "act-a",
        "data": { "activeSessionId": "act-a" }
    }));
    let deadline2 = Instant::now() + Duration::from_secs(2);
    loop {
        app_ent.update(wcx, |app, cx| {
            pump_bridge_events(app, cx);
        });
        if app_ent.read_with(wcx, |a, _| a.sessions[0].available_thinking_levels.is_none()) {
            break;
        }
        assert!(Instant::now() < deadline2, "timed out waiting for stateless session.replaced reset");
        std::thread::sleep(Duration::from_millis(15));
    }
    app_ent.read_with(wcx, |a, _| {
        assert_eq!(a.sessions[0].thinking_level, None, "stateless session.replaced clears stale thinking_level");
        assert_eq!(a.sessions[0].available_thinking_levels, None, "stateless session.replaced clears stale available_thinking_levels");
        assert_eq!(a.thinking_level, "--", "stateless session.replaced resets focused thinking mirror");
    });
}
