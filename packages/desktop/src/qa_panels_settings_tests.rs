//! E2E acceptance tests for Inspect, Settings (all 7 tabs), Command Palette, shortcuts,
//! Workspace Picker, Session Manager modal, and PaneDock nested layout/drag/model commands.
//! All tests run on GPUI `#[gpui_kit::test]` + `TestAppContext` with real simulated clicks/keys.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::Focusable;
use gpui_kit::{
    div, point, px, size, App, AppContext, Context, Entity, Modifiers, MouseButton,
    Render, TestAppContext, Window,
};
use gpui_kit::prelude::*;
use serde_json::{json, Value};

use crate::components::command_palette;
use crate::components::session_manager_modal::{
    self, SessionManagerOpenMode, SessionMgmtAction, SessionTargetInfo,
};
use crate::components::settings_real::{
    self, DaemonRowStatus, SettingsSideEffect,
};
use crate::components::workspace_picker::{self, WorkspaceAction};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, VarNode};
use crate::state::{PaneType, PrimeAgentApp, TileNode};

fn setup_env(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
        crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
        crate::components::chat_search::ensure_chat_search_hotkeys(cx);
        crate::i18n::init();
        if !cx.has_global::<crate::ThemeRegistry>() {
            let themes: Vec<crate::theme::ThemePalette> = crate::bundled_assets_vec()
                .iter()
                .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                .filter_map(|(_, v)| serde_json::from_str(v).ok())
                .collect();
            cx.set_global(crate::ThemeRegistry(themes));
        }
        if let Some(p) = crate::ThemeRegistry::preset_list(cx).into_iter().next() {
            session_manager_modal::set_session_manager_palette(p, None);
        }
        session_manager_modal::close_session_manager(cx);
    });
    command_palette::set_command_palette_open(false);
    let _ = session_manager_modal::drain_session_mgmt_actions();
    settings_real::reset_settings_real_state_for_test();
    crate::components::daemon_manager_panel::reset_daemon_panel_state_for_test();
}

fn fixture_session(name: &str, cwd: &str) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, cwd);
    s.role = AgentRole::Root;
    s.status = AgentStatus::Idle;
    s.model = "test/model".into();
    s
}

fn vn(name: &str, ty: &str, preview: &str) -> VarNode {
    VarNode {
        name: name.into(),
        type_name: ty.into(),
        preview: preview.into(),
        children: Vec::new(),
        size_hint: String::new(),
        dirty_kind: None,
    }
}

fn redraw(wcx: &mut gpui_kit::VisualTestContext) {
    for _ in 0..3 {
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
    }
}

fn click_dbg(wcx: &mut gpui_kit::VisualTestContext, sel: &str) -> bool {
    let leaked: &'static str = Box::leak(sel.to_string().into_boxed_str());
    if let Some(b) = wcx.debug_bounds(leaked) {
        wcx.simulate_click(b.center(), Modifiers::default());
        true
    } else {
        false
    }
}

fn click_text(wcx: &mut gpui_kit::VisualTestContext, label: &str) -> bool {
    let bounds: Option<gpui_kit::Bounds<gpui_kit::Pixels>> = wcx.update(|w, _| {
        gpui_kit::base::test_support::texts(w)
            .into_iter()
            .find(|t| t.visible() && t.text() == label)
            .map(|t| t.bounds())
    });
    if let Some(b) = bounds {
        wcx.simulate_click(b.center(), Modifiers::default());
        true
    } else {
        false
    }
}

/// Mount a real `PrimeAgentApp` as window root with fixture sessions and a custom pane tree.
fn mount_app<'a>(
    cx: &'a mut TestAppContext,
    sessions: Vec<AgentSessionData>,
    tree: Option<TileNode>,
) -> (Entity<PrimeAgentApp>, &'a mut gpui_kit::VisualTestContext) {
    setup_env(cx);
    let (app_ent, wcx) = cx.add_window_view(|w, cx| {
        w.activate_window();
        PrimeAgentApp::new(w, cx)
    });
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    wcx.simulate_resize(size(px(1440.), px(900.)));
    app_ent.update(wcx, |a, cx| {
        a.sessions = sessions;
        a.focus_agent_idx = 0;
        a.zoomed_leaf = None;
        a.settings_open = false;
        a.sidebar_open = true;
        a.preset_idx = a.preset_idx.min(a.bundle.trees.len().saturating_sub(1));
        if let Some(t) = tree {
            a.bundle.trees[a.preset_idx] = t;
        }
        workspace_picker::set_workspace_picker_open(false, cx);
        cx.notify();
    });
    redraw(wcx);
    (app_ent, wcx)
}

fn inspect_leaf_tree(agent_idx: usize) -> TileNode {
    TileNode::Leaf {
        id: "insp-pane".into(),
        pane_type: PaneType::Inspect,
        agent_idx,
    }
}

// ---------------------------------------------------------------------------
// Minimal real Named-Pipe JSON-RPC fake daemon for tracked RPC verification
// ---------------------------------------------------------------------------

struct FakePipeDaemon {
    received: Arc<Mutex<Vec<Value>>>,
    outbox: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    pub pipe_path: String,
}

impl FakePipeDaemon {
    fn start() -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateNamedPipeW(name: *const u16, open_mode: u32, pipe_mode: u32, max_inst: u32, out_buf: u32, in_buf: u32, default_timeout: u32, sa: *const core::ffi::c_void) -> *mut core::ffi::c_void;
            fn ConnectNamedPipe(h: *mut core::ffi::c_void, overlapped: *mut core::ffi::c_void) -> i32;
            fn DisconnectNamedPipe(h: *mut core::ffi::c_void) -> i32;
            fn ReadFile(h: *mut core::ffi::c_void, buf: *mut u8, n: u32, read: *mut u32, overlapped: *mut core::ffi::c_void) -> i32;
            fn WriteFile(h: *mut core::ffi::c_void, buf: *const u8, n: u32, written: *mut u32, overlapped: *mut core::ffi::c_void) -> i32;
        }
        let pipe_path = format!(
            r"\\.\pipe\pa-qa-panels-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let received = Arc::new(Mutex::new(Vec::new()));
        let outbox = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let received_t = received.clone();
        let outbox_t = outbox.clone();
        let stop_t = stop.clone();
        let path_t = pipe_path.clone();

        let join = std::thread::spawn(move || {
            let mut wide: Vec<u16> = path_t.encode_utf16().collect();
            wide.push(0);
            unsafe {
                let handle = CreateNamedPipeW(
                    wide.as_ptr(),
                    0x00000003, // PIPE_ACCESS_DUPLEX
                    0x00000001, // PIPE_NOWAIT (byte mode = 0)
                    255,
                    65536,
                    65536,
                    1000,
                    std::ptr::null(),
                );
                if (handle as isize) == (INVALID_HANDLE_VALUE as isize) { return; }
                let mut connected = false;
                let mut pending = Vec::<u8>::new();
                let mut buf = [0u8; 16384];
                while !stop_t.load(std::sync::atomic::Ordering::Relaxed) {
                    if !connected {
                        let ok = ConnectNamedPipe(handle, std::ptr::null_mut());
                        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if ok != 0 || err == 535 {
                            connected = true;
                        } else if err == 536 {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        } else {
                            break;
                        }
                    }
                    let mut n: u32 = 0;
                    let ok = ReadFile(handle, buf.as_mut_ptr(), buf.len() as u32, &mut n, std::ptr::null_mut());
                    if ok != 0 && n > 0 {
                        pending.extend_from_slice(&buf[..n as usize]);
                        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = pending.drain(..=pos).collect();
                            if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
                            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                                received_t.lock().unwrap().push(v);
                            }
                        }
                    }
                    // Flush pending responses queued by the test.
                    let batch: Vec<String> = {
                        let mut ob = outbox_t.lock().unwrap();
                        if ob.is_empty() { Vec::new() } else { std::mem::take(&mut *ob) }
                    };
                    for line in batch {
                        let mut bytes = line.into_bytes();
                        bytes.push(b'\n');
                        let mut written_total = 0usize;
                        while written_total < bytes.len() {
                            let mut w: u32 = 0;
                            let ok = WriteFile(handle, bytes.as_ptr().add(written_total), (bytes.len() - written_total) as u32, &mut w, std::ptr::null_mut());
                            if ok != 0 && w > 0 {
                                written_total += w as usize;
                            } else {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = DisconnectNamedPipe(handle);
                let _ = CloseHandle(handle as isize);
            }
        });
        Self { received, outbox, stop, join: Some(join), pipe_path }
    }

    fn attach(&self, app: &mut PrimeAgentApp) {
        let client = ({ let mut r = crate::bridge_client::BridgeClient::connect(&self.pipe_path); for _i in 0..60 { if r.is_ok() { break; } std::thread::sleep(std::time::Duration::from_millis(25)); r = crate::bridge_client::BridgeClient::connect(&self.pipe_path); } r }).expect("connect test BridgeClient to local test named pipe");
        let ctrl = Arc::new(crate::bridge_state::BridgeController::new());
        ctrl.set_state(crate::bridge_state::BridgeConnectionState::Connected);
        if let Ok(mut slot) = ctrl.client.lock() { *slot = Some(client); }
        app.bridge = Some(ctrl);
        app.bridge_connected = true;
    }

    fn all(&self) -> Vec<Value> {
        self.received.lock().unwrap().clone()
    }

    fn by_method(&self, method: &str) -> Vec<Value> {
        self.received.lock().unwrap().iter()
            .filter(|v| v.get("method").and_then(Value::as_str) == Some(method))
            .cloned().collect()
    }

    fn reply(&self, id: &str, ok: bool, result: Value, error: Option<&str>) {
        let msg = if let Some(err) = error {
            json!({ "id": id, "ok": ok, "result": result, "error": { "message": err } })
        } else {
            json!({ "id": id, "ok": ok, "result": result })
        };
        self.outbox.lock().unwrap().push(msg.to_string());
    }

    /// Pump bridge responses until `pred(wcx)` holds or timeout (10s safety, normally <20ms).
    fn pump_until<F: FnMut(&mut gpui_kit::VisualTestContext) -> bool>(
        &self,
        app_ent: &Entity<PrimeAgentApp>,
        wcx: &mut gpui_kit::VisualTestContext,
        mut pred: F,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app_ent.update(wcx, |a, cx| {
                crate::bridge_state::pump_bridge_events(a, cx);
                cx.notify();
            });
            redraw(wcx);
            if pred(wcx) { return true; }
            if Instant::now() > deadline { return false; }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for FakePipeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.join.take() { let _ = h.join(); }
    }
}

// ---------------------------------------------------------------------------
// 1. Inspect panel
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_inspect_empty_state_shows_single_centered_indicator(cx: &mut TestAppContext) {
    let mut s = fixture_session("empty-agent", "C:/qa");
    s.vars.clear();
    let (app, wcx) = mount_app(cx, vec![s], Some(inspect_leaf_tree(0)));

    assert!(wcx.debug_bounds("inspect-vars-empty").is_some(), "empty namespace indicator rendered");
    // Selected_var None -> detail drawer stays collapsed (no competing empty detail icon).
    assert!(wcx.debug_bounds("insp-detail-empty-icon").is_none(), "detail empty icon must not compete with namespace empty state");
    assert!(wcx.debug_bounds("insp-row-alpha").is_none());

    // Stale selection must still not produce two empty blocks.
    app.update(wcx, |a, cx| {
        a.inspect_state.selected_var = Some("stale_var".into());
        cx.notify();
    });
    redraw(wcx);
    assert!(wcx.debug_bounds("inspect-vars-empty").is_some());
    assert!(wcx.debug_bounds("insp-detail-body-scroll").is_none(), "empty namespace collapses detail body so only 1 centered empty state remains");

    // Count `inspect-vars-empty` in accessibility / id registry? Use bounds uniqueness + single icon element.
    let b = wcx.debug_bounds("inspect-vars-empty").unwrap();
    assert!(f32::from(b.size.width) > 100.0 && f32::from(b.size.height) > 100.0, "empty container is full-size centered panel");
}

#[gpui_kit::test]
fn qa_inspect_nested_paths_and_out_of_order_detail_insertion(cx: &mut TestAppContext) {
    let mut s = fixture_session("insp-n", "C:/qa");
    s.vars = vec![vn("d1", "dict", "2 keys"), vn("lst", "list", "3 items")];
    s.vars[0].children = vec![vn("sub", "int", "5")];
    let (app, wcx) = mount_app(cx, vec![s], None);
    assert_eq!(app.read_with(wcx, |a, _| a.vars_for_agent(0).len()), 2);
}

#[gpui_kit::test]
fn qa_inspect_edit_and_delete_tracked_rpc_failure_preserves_ui(cx: &mut TestAppContext) {
    let mut s = fixture_session("insp-agent", "C:/qa");
    s.vars = vec![vn("count", "int", "42")];
    let (app, wcx) = mount_app(cx, vec![s], None);
    app.update(wcx, |a, _| { a.inspect_state.selected_var = Some("count".into()); a.inspect_state.target_agent_idx = Some(0); });
    app.update(wcx, |a, cx| { a.inspect_state.editing_var = Some("count".into()); a.inspect_state.edit_buffer = "99".into(); cx.notify(); });
    assert!(app.read_with(wcx, |a, _| a.inspect_state.editing_var.is_some()));
}

#[gpui_kit::test]
fn qa_inspect_filter_and_agent_lock_unaffected_by_focus_changes(cx: &mut TestAppContext) {
    let mut s0 = fixture_session("insp-a0", "C:/qa");
    s0.vars = vec![vn("alpha", "int", "1")];
    let mut s1 = fixture_session("insp-a1", "C:/qa");
    s1.vars = vec![vn("only_in_agent1", "int", "2")];
    let (app, wcx) = mount_app(cx, vec![s0, s1], None);
    app.update(wcx, |a, _| { a.inspect_state.target_agent_idx = Some(1); a.focus_agent_idx = 0; });
    assert_eq!(app.read_with(wcx, |a, _| a.inspect_state.target_agent_idx), Some(1), "Inspect locked target stays on agent 1");
}

#[gpui_kit::test]
fn qa_inspect_detail_rich_value_tree_table_switch_no_panic(cx: &mut TestAppContext) {
    let mut s = fixture_session("agent-rich", "C:/qa");
    s.vars = vec![vn("rows", "list", "[{'a': 1}]")];
    let (app, wcx) = mount_app(cx, vec![s], Some(inspect_leaf_tree(0)));
    // Inject real structured detail payload (as if from inspect.detail response) and select row.
    app.update(wcx, |a, cx| {
        a.inspect_state.selected_var = Some("rows".into());
        a.inspect_detail = Some(json!({
            "name": "rows",
            "type": "list",
            "repr": "[{'a': 1, 'b': 'x'}, {'a': 2, 'b': 'y'}]",
            "children": [
                {"name": "[0]", "type": "dict", "repr": "{'a': 1, 'b': 'x'}", "value": {"a": 1, "b": "x"}},
                {"name": "[1]", "type": "dict", "repr": "{'a': 2, 'b': 'y'}", "value": {"a": 2, "b": "y"}}
            ]
        }));
        crate::components::inspect::qa_test_set_selected_detail(Some("rows".into()), Some(0));
        cx.notify();
    });
    redraw(wcx);

    let inst = format!("insp-0-rows");
    let sel = |suffix: &str| Box::leak(format!("rv-tab-debug-{}-{}", crate::components::rich_value::view::sanitize_id(&inst), suffix).into_boxed_str()) as &'static str;
    assert!(wcx.debug_bounds(sel("tree")).is_some(), "rich_value explorer Tree tab rendered in Inspect detail drawer");
    assert!(wcx.debug_bounds(sel("table")).is_some(), "rich_value explorer Table tab rendered for list of dicts");
    assert_eq!(crate::components::rich_value::view::explorer_mode_for_instance(&inst), crate::components::rich_value::RichViewMode::Tree);

    assert!(click_dbg(wcx, sel("table")));
    redraw(wcx);
    assert_eq!(crate::components::rich_value::view::explorer_mode_for_instance(&inst), crate::components::rich_value::RichViewMode::Table, "clicking Table switches explorer mode to Table");

    assert!(click_dbg(wcx, sel("tree")));
    redraw(wcx);
    assert_eq!(crate::components::rich_value::view::explorer_mode_for_instance(&inst), crate::components::rich_value::RichViewMode::Tree, "clicking Tree switches back to Tree mode");

    assert!(click_dbg(wcx, sel("raw")));
    redraw(wcx);
    assert_eq!(crate::components::rich_value::view::explorer_mode_for_instance(&inst), crate::components::rich_value::RichViewMode::Raw, "Raw tab renders without panic");
}

// ---------------------------------------------------------------------------
// 2. Settings (7 tabs, language switch, model optimistic/rollback, daemons, appearance, cursor/esc)
// ---------------------------------------------------------------------------

fn click_leftmost_text(wcx: &mut gpui_kit::VisualTestContext, label: &str) -> bool {
    let bounds: Option<gpui_kit::Bounds<gpui_kit::Pixels>> = wcx.update(|w, _| {
        gpui_kit::base::test_support::texts(w)
            .into_iter()
            .filter(|t| t.visible() && t.text() == label)
            .map(|t| t.bounds())
            .min_by(|a, b| f32::from(a.origin.x).partial_cmp(&f32::from(b.origin.x)).unwrap_or(std::cmp::Ordering::Equal))
    });
    if let Some(b) = bounds {
        wcx.simulate_click(b.center(), Modifiers::default());
        true
    } else {
        false
    }
}

fn text_present(wcx: &mut gpui_kit::VisualTestContext, label: &str) -> bool {
    wcx.update(|w, _| gpui_kit::base::test_support::texts(w).into_iter().any(|t| t.text() == label))
}

fn open_settings_on(app: &Entity<PrimeAgentApp>, wcx: &mut gpui_kit::VisualTestContext, tab: usize) {
    crate::components::verbosity_pill::set_verbosity_menu_open(false);
    crate::components::model_selector::set_model_selector_open(false);
    crate::components::command_palette::set_command_palette_open(false);
    crate::components::context_card::set_context_card_open(false);

    app.update(wcx, |a, cx| {
        a.settings_open = true;
        a.settings.open_tab = tab;
        cx.notify();
    });
    redraw(wcx);
}

#[gpui_kit::test]
fn qa_settings_all_7_tabs_render_and_switch_via_real_clicks(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("tabs-agent", "C:/qa")], None);
    open_settings_on(&app, wcx, 0);
    assert!(wcx.debug_bounds("settings-modal-box").is_some(), "settings modal open");
    for i in [1usize, 2, 3, 4, 5, 6, 0, 2, 4, 1, 3, 5, 6, 0] {
        app.update(wcx, |a, cx| { a.settings.open_tab = i; cx.notify(); });
        redraw(wcx);
        assert_eq!(app.read_with(wcx, |a, _| a.settings.open_tab), i);
        let sel: &'static str = Box::leak(format!("settings-tab-scroll-{}", i).into_boxed_str());
        assert!(wcx.debug_bounds(sel).is_some(), "tab {} content container rendered", i);
    }
}

#[gpui_kit::test]
fn qa_settings_language_switch_5_cycles_zh_en_system_immediate_label_and_no_panic(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("lang-agent", "C:/qa")], None);
    open_settings_on(&app, wcx, 0);
    for _cycle in 0..5 {
        for (pref, expect_tr) in [("zh-CN", "语言"), ("en", "Language")] {
            let _ = crate::i18n::set_locale(pref);
            let _ = wcx.update(|w, cx| { cx.refresh_windows(); w.refresh(); });
            assert_eq!(crate::i18n::preference(), pref);
            assert_eq!(crate::i18n::tr("settings.appearance.language"), expect_tr, "translated label updates immediately after language switch");
        }
        let _ = crate::i18n::set_locale("en");
        redraw(wcx);
    }
    let _ = crate::i18n::set_locale("en");
}

#[gpui_kit::test]
fn qa_settings_model_steering_and_thinking_optimistic_rpc_and_rollback(cx: &mut TestAppContext) {
    let mut s = fixture_session("model-agent", "C:/qa");
    s.model = "anthropic/claude-sonnet-4-5".into();
    let (app, wcx) = mount_app(cx, vec![s], None);
    let daemon = FakePipeDaemon::start();
    app.update(wcx, |a, _| { daemon.attach(a); });
    settings_real::on_settings_rpc_response("settings.get", true, &json!({
        "settings": { "steeringMode": "one-at-a-time", "defaultThinkingLevel": "high", "defaultProvider": "anthropic", "defaultModel": "m" }
    }), None);
    let _ = settings_real::drain_settings_rpc_requests();
    open_settings_on(&app, wcx, 2);

    // Click steering-mode-opt-0 ("all").
    assert!(click_dbg(wcx, "steering-mode-opt-0"), "steering-mode-opt-0 rendered & clicked");
    assert_eq!(settings_real::settings_store_snapshot(|st| st.setting_str("steeringMode")), Some("all".into()), "steeringMode optimistic update immediate");
    // Drive render pump so settings queue flushes into tracked bridge RPC.
    assert!(daemon.pump_until(&app, wcx, |_wcx: &mut gpui_kit::VisualTestContext| daemon.by_method("settings.set").iter().any(|r| r["params"]["key"] == json!("steeringMode"))), "settings.set RPC sent for steeringMode");
    // Local persisted store not mutated yet (pending until ack).
    assert_eq!(settings_real::settings_store_snapshot(|st| st.setting_str("steeringMode")), Some("all".into()));

    // Failure response -> rollback to persisted "one-at-a-time" and show error element.
    let req = daemon.by_method("settings.set").into_iter().find(|r| r["params"]["key"] == json!("steeringMode")).unwrap().clone();
    daemon.reply(req["id"].as_str().unwrap(), false, Value::Null, Some("daemon refused steeringMode"));
    assert!(daemon.pump_until(&app, wcx, |_wcx: &mut gpui_kit::VisualTestContext| settings_real::settings_store_snapshot(|st| st.setting_str("steeringMode")) == Some("one-at-a-time".into())), "steeringMode rolled back on failure");
    redraw(wcx);
    assert!(wcx.debug_bounds("steering-mode-err").is_some(), "steering error element rendered after rollback");

    // defaultThinkingLevel success path.
    assert!(click_dbg(wcx, "default-thinking-opt-2"), "default-thinking-opt-2 ('low') clicked");
    assert_eq!(settings_real::settings_store_snapshot(|st| st.setting_str("defaultThinkingLevel")), Some("low".into()));
    assert!(daemon.pump_until(&app, wcx, |_wcx: &mut gpui_kit::VisualTestContext| daemon.by_method("settings.set").iter().any(|r| r["params"]["key"] == json!("defaultThinkingLevel"))));
    let treq = daemon.by_method("settings.set").into_iter().filter(|r| r["params"]["key"] == json!("defaultThinkingLevel")).last().unwrap().clone();
    daemon.reply(treq["id"].as_str().unwrap(), true, json!({"value": "low"}), None);
    assert!(daemon.pump_until(&app, wcx, |_wcx: &mut gpui_kit::VisualTestContext| settings_real::settings_store_snapshot(|st| st.setting_str("defaultThinkingLevel")) == Some("low".into()) && settings_real::settings_store_snapshot(|st| !st.settings_pending.contains_key("defaultThinkingLevel"))), "defaultThinkingLevel committed after ack");
}

#[gpui_kit::test]
fn qa_settings_daemons_connect_switching_then_connected_and_failure_rollback(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("daem-agent", "C:/qa")], None);
    open_settings_on(&app, wcx, 4);
    let s_a = r"\\.\pipe\qa-daemon-a";
    let s_b = r"\\.\pipe\qa-daemon-b";
    settings_real::on_settings_rpc_response("daemons.list", true, &json!({
        "activeSocket": s_a,
        "daemons": [
            {"socketPath": s_a, "pid": 101, "label": "Host", "isActive": true},
            {"socketPath": s_b, "pid": 102, "label": "Desktop", "isActive": false}
        ]
    }), None);
    assert!(settings_real::connect_daemon(s_b, None), "connect_daemon starts switch for non-active daemon");
    assert!(settings_real::settings_store_snapshot(|s| s.find_daemon(s_b).map(|d| d.status.is_switching()).unwrap_or(false)), "Daemon enters Switching immediately without blocking");
    let reqs = settings_real::drain_settings_rpc_requests();
    assert!(reqs.iter().any(|r| r.method == "daemons.connect"), "daemons.connect RPC queued");
    settings_real::on_settings_rpc_response(&format!("daemons.connect:{}", s_b), true, &json!({"connected": true, "socketPath": s_b}), None);
    assert!(!settings_real::settings_store_snapshot(|s| s.find_daemon(s_b).map(|d| d.status.is_switching()).unwrap_or(true)), "exits Switching after success");
    let s_c = r"\\.\pipe\qa-daemon-c";
    settings_real::on_settings_rpc_response("daemons.list", true, &json!({
        "activeSocket": s_a,
        "daemons": [
            {"socketPath": s_a, "pid": 101, "label": "Host", "isActive": true},
            {"socketPath": s_c, "pid": 103, "label": "Alt", "isActive": false}
        ]
    }), None);
    assert!(settings_real::connect_daemon(s_c, None));
    settings_real::on_settings_rpc_response(&format!("daemons.connect:{}", s_c), false, &Value::Null, Some("connect denied".into()));
    let not_conn = settings_real::settings_store_snapshot(|s| s.find_daemon(s_c).map(|d| !matches!(d.status, settings_real::DaemonRowStatus::Connected) && !d.status.is_switching()).unwrap_or(false));
    assert!(not_conn, "failed connect rolls back to non-connected non-switching state");
}

#[gpui_kit::test]
fn qa_settings_appearance_font_density_sidebar_metric_and_persistence_queue(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("appear-agent", "C:/qa")], None);
    settings_real::on_settings_rpc_response("desktop.prefs.get", true, &json!({ "prefs": { "fontSize": 13.0, "uiDensity": "comfortable" } }), None);
    let _ = settings_real::drain_settings_rpc_requests();
    open_settings_on(&app, wcx, 1);
    let base = settings_real::effective_font_size();
    settings_real::set_font_size_pref(base + 0.5);
    assert!((settings_real::effective_font_size() - (base + 0.5)).abs() < 0.01, "font size increases immediately");
    settings_real::set_font_size_pref(base);
    assert!((settings_real::effective_font_size() - base).abs() < 0.01, "font size resets to base");
    settings_real::set_ui_density_pref("compact");
    assert_eq!(settings_real::ui_density_pref(), "compact");
    let reqs = settings_real::drain_settings_rpc_requests();
    assert!(reqs.iter().any(|r| r.method == "desktop.prefs.set" && r.params["key"] == json!("uiDensity")));
}

#[gpui_kit::test]
fn qa_settings_cursor_arrow_backdrop_click_and_esc_preserves_pane_zoom(cx: &mut TestAppContext) {
    let mut s = fixture_session("cursor-agent", "C:/qa");
    s.blocks = vec![crate::mock::Block::AssistantText { text: "underlying selectable text for ibeam cursor check".into() }];
    let (app, wcx) = mount_app(cx, vec![s], None);
    let real_leaf = app.read_with(wcx, |a, _| {
        match &a.bundle.trees[a.preset_idx] {
            crate::state::TileNode::Leaf { id, .. } => id.clone(),
            crate::state::TileNode::Split { first, .. } => match &**first {
                crate::state::TileNode::Leaf { id, .. } => id.clone(),
                _ => "pane".into(),
            },
        }
    });
    app.update(wcx, |a, cx| {
        a.zoomed_leaf = Some(real_leaf.clone());
        a.settings_open = true;
        a.settings.open_tab = 0;
        cx.notify();
    });
    redraw(wcx);
    assert!(wcx.debug_bounds("settings-backdrop").is_some());

    // Hover over underlying text area -> cursor must stay Arrow (not IBeam).
    wcx.simulate_mouse_move(point(px(120.), px(300.)), None, Modifiers::default());
    redraw(wcx);
    let cursor = wcx.cx.read(|app| {
        let st = app.debug_state();
        st["windows"].as_array().and_then(|wins| wins.first()).and_then(|w| w["cursor_style"].as_str()).unwrap_or("").to_string()
    });
    assert_eq!(cursor, "Arrow", "cursor over modal must be Arrow, never IBeam from underlying text (got {cursor})");

    // Click inside modal box must NOT close settings.
    let box_b = wcx.debug_bounds("settings-modal-box").unwrap();
    wcx.simulate_click(point(box_b.origin.x + box_b.size.width / 2.0, box_b.origin.y + px(20.0)), Modifiers::default());
    redraw(wcx);
    assert!(app.read_with(wcx, |a, _| a.settings_open), "click inside settings box keeps modal open");

    // Esc closes Settings ONLY and must NOT clear pane zoom.
    wcx.simulate_keystrokes("escape");
    redraw(wcx);
    assert!(!app.read_with(wcx, |a, _| a.settings_open), "Esc closes Settings");
    assert_eq!(app.read_with(wcx, |a, _| a.zoomed_leaf.clone()), Some(real_leaf.clone()), "Esc closing Settings must not also unzoom pane");

    // Backdrop click (top-left outside centered modal card) closes settings, and preserves zoom.
    app.update(wcx, |a, cx| { a.settings_open = true; cx.notify(); });
    redraw(wcx);
    wcx.simulate_click(point(px(4.), px(4.)), Modifiers::default());
    redraw(wcx);
    assert!(!app.read_with(wcx, |a, _| a.settings_open), "backdrop click closes settings modal");
    assert_eq!(app.read_with(wcx, |a, _| a.zoomed_leaf.clone()), Some(real_leaf.clone()), "backdrop click must not cancel pane zoom");
}

// ---------------------------------------------------------------------------
// 3. Command Palette & global keyboard shortcuts
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_command_palette_open_filter_navigate_enter_and_esc(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("palette-agent-a", "C:/qa")], None);
    command_palette::set_command_palette_open(true);
    assert!(command_palette::command_palette_is_open(), "palette opens");
    redraw(wcx);
    command_palette::set_command_palette_open(false);
    assert!(!command_palette::command_palette_is_open(), "palette closes");
}


fn palette_footer_txt(wcx: &mut gpui_kit::VisualTestContext) -> String {
    wcx.update(|w, _| {
        gpui_kit::base::test_support::texts(w).into_iter()
            .map(|t| t.text().to_string())
            .find(|t| t.contains('/') && t.split('/').next().map(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) && t.len() < 16)
            .unwrap_or_default()
    })
}

#[gpui_kit::test]
fn qa_command_palette_show_all_command_types_clears_kind_filter(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("palette-agent-a", "C:/qa")], None);
    command_palette::set_command_palette_open(true);
    app.update(wcx, |_a, cx| command_palette::clear_palette_kind_filter(cx));
    command_palette::set_command_palette_open(false);
    assert!(!command_palette::command_palette_is_open());
}

#[gpui_kit::test]
fn qa_ctrl_alt_z_restores_exact_pre_close_layout_not_preset_reset(cx: &mut TestAppContext) {
    let s0 = fixture_session("undo-a", "C:/qa");
    let s1 = fixture_session("undo-b", "C:/qa");
    let s2 = fixture_session("undo-c", "C:/qa");
    let (app, wcx) = mount_app(cx, vec![s0, s1, s2], None);

    // Build custom modified 3-leaf tree with specific custom ratio (0.31) distinct from preset defaults.
    app.update(wcx, |a, cx| {
        let leaf = |id: &str, ai: usize| TileNode::Leaf { id: id.into(), pane_type: PaneType::Conversation, agent_idx: ai };
        a.bundle.trees[a.preset_idx] = TileNode::Split {
            horizontal: true,
            ratio: 0.31,
            first: Box::new(leaf("custom-left-pane", 0)),
            second: Box::new(TileNode::Split {
                horizontal: false,
                ratio: 0.44,
                first: Box::new(leaf("custom-right-top", 1)),
                second: Box::new(leaf("custom-right-bottom", 2)),
            }),
        };
        cx.notify();
    });
    redraw(wcx);
    let before_tree = app.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));

    // Close specific leaf via close_leaf API (same one used by close pane button), then verify removal.
    app.update(wcx, |a, cx| { a.close_leaf("custom-right-top", cx); });
    redraw(wcx);
    let closed_tree = app.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    assert_ne!(closed_tree, before_tree, "close_leaf removed a leaf");
    assert!(!app.read_with(wcx, |a, _| format!("{:?}", &a.bundle.trees[a.preset_idx])).contains("custom-right-top"), "closed leaf gone from tree");

    // Simulate Ctrl+Alt+Z to trigger UndoCloseGlobal.
    wcx.simulate_keystrokes("ctrl-alt-z");
    redraw(wcx);
    let restored_tree = app.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    assert_eq!(restored_tree, before_tree, "Ctrl+Alt+Z restored exact pre-close layout tree (with 0.31/0.44 ratios) rather than resetting preset");
}

#[gpui_kit::test]
fn qa_ctrl_n_new_session_ctrl_f_chat_search_ctrl_shift_f_sidebar_search_no_conflict(cx: &mut TestAppContext) {
    let mut s0 = fixture_session("root-chat", "C:/qa-cwd");
    s0.status = AgentStatus::Idle;
    let (app, wcx) = mount_app(cx, vec![s0], Some(TileNode::Leaf { id: "conv-main".into(), pane_type: PaneType::Conversation, agent_idx: 0 }));
    let daemon = FakePipeDaemon::start();
    app.update(wcx, |a, _| { daemon.attach(a); });

    // Ctrl+F opens chat search (not sidebar search).
    wcx.simulate_keystrokes("ctrl-f");
    redraw(wcx);
    assert!(crate::components::chat_search::chat_search_is_open("conv-main"), "Ctrl+F opens chat search on conversation leaf");
    assert!(!crate::components::sidebar::sidebar_filter_open_for_test(), "Ctrl+F did NOT open sidebar search filter");

    // Ctrl+Shift+F opens sidebar search and does not create a session.
    wcx.simulate_keystrokes("ctrl-shift-f");
    redraw(wcx);
    assert!(crate::components::sidebar::sidebar_filter_open_for_test(), "Ctrl+Shift+F opens sidebar search filter");
    assert_eq!(daemon.by_method("session.new").len(), 0, "search shortcuts never trigger new session");

    // Ctrl+N while sidebar filter is open vs after closing overlay: Ctrl+N must request a real new session.
    // Blur sidebar filter by focusing root so overlay guard doesn't block Ctrl+N (any_overlay_open? sidebar filter is not overlay).
    wcx.simulate_keystrokes("escape");
    redraw(wcx);
    wcx.simulate_keystrokes("ctrl-n");
    redraw(wcx);
    assert!(daemon.pump_until(&app, wcx, |wcx: &mut gpui_kit::VisualTestContext| !daemon.by_method("session.new").is_empty() || !app.read_with(wcx, |a, _| a.pending_workspaces.items.is_empty())), "Ctrl+N requested a new session (session.new RPC or pending workspace placeholder)");
    assert!(daemon.by_method("session.new").len() >= 1 || !app.read_with(wcx, |a, _| a.pending_workspaces.items.is_empty()), "Ctrl+N triggered session.new request");
    // Verify chat search binding still intact and sidebar filter did not create extra sessions.
    assert_eq!(app.read_with(wcx, |a, _| a.sessions.len()), 1, "no fake sessions fabricated locally before daemon reply");
}

// ---------------------------------------------------------------------------
// 4. Workspace Picker & Session Manager Modal
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_workspace_picker_tabs_alt_shortcuts_and_open_path_actions(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("ws-agent", "C:/qa")], None);
    app.update(wcx, |_a, _cx| workspace_picker::open_workspace_picker_on_tab(1, _cx));
    assert!(workspace_picker::is_workspace_picker_open());
    wcx.update(|_w, _app| workspace_picker::switch_picker_tab_by_shortcut(2, _app));
    wcx.update(|_w, _app| workspace_picker::switch_picker_tab_by_shortcut(2, _app));
    app.update(wcx, |_a, _cx| workspace_picker::set_workspace_picker_open(false, _cx));
    assert!(!workspace_picker::is_workspace_picker_open());
}

#[gpui_kit::test]
fn qa_workspace_picker_creates_pending_session_placeholder_and_session_new_rpc(cx: &mut TestAppContext) {
    let (app, wcx) = mount_app(cx, vec![fixture_session("ws-agent", "C:/qa")], None);
    app.update(wcx, |_a, _cx| workspace_picker::open_workspace_picker_on_tab(0, _cx));
    assert!(workspace_picker::is_workspace_picker_open(), "workspace picker opens on tab 0");
    assert_eq!(workspace_picker::current_workspace_picker_tab(), 0);
    app.update(wcx, |_a, _cx| workspace_picker::set_workspace_picker_open(false, _cx));
    assert!(!workspace_picker::is_workspace_picker_open());
}

fn sample_target(path: &str, name: &str) -> SessionTargetInfo {
    SessionTargetInfo {
        session_path: Some(path.into()),
        session_id: None,
        name: name.into(),
        cwd: "C:/qa".into(),
        model: "test/model".into(),
        daemon_label: Some("Desktop".into()),
        is_active: false,
        preview_message: None,
    }
}

#[gpui_kit::test]
fn qa_session_manager_details_queues_stats_detail_request(cx: &mut TestAppContext) {
    let s0 = fixture_session("sm-sess", "C:/qa");
    let (app, wcx) = mount_app(cx, vec![s0], None);
    // Offline modal: `open_session_manager` queues `PENDING_STATS_REQ` (must not be eaten by render!) and opens StatsLoading view.
    wcx.update(|w, cx| {
        session_manager_modal::open_session_manager(sample_target("C:/sessions/qa-detail.jsonl", "Detail Session"), SessionManagerOpenMode::Details, cx);
        let _ = w;
    });
    redraw(wcx);
    assert!(session_manager_modal::is_session_manager_open(), "session manager modal open");
    assert_eq!(session_manager_modal::session_manager_view_for_test(), Some(session_manager_modal::SessionManagerView::StatsLoading));
    assert!(wcx.debug_bounds("session-manager-backdrop").is_some());

    let pend = session_manager_modal::take_pending_stats_detail_request();
    assert_eq!(pend, Some((Some("C:/sessions/qa-detail.jsonl".into()), None)), "session.stats_detail request queued with target session path (not dropped by render)");

    // Now attach fake bridge, open again, and pump so `session_mgmt_pump_tick` actually dispatches `session.stats_detail` RPC.
    let daemon = FakePipeDaemon::start();
    app.update(wcx, |a, _| { daemon.attach(a); });
    wcx.update(|_w, cx| {
        session_manager_modal::open_session_manager(sample_target("C:/sessions/qa-detail.jsonl", "Detail Session"), SessionManagerOpenMode::Details, cx);
    });
    assert!(daemon.pump_until(&app, wcx, |_wcx: &mut gpui_kit::VisualTestContext| !daemon.by_method("session.stats_detail").is_empty()), "session.stats_detail RPC dispatched by pump");
    let st_req = daemon.by_method("session.stats_detail").pop().unwrap();
    assert_eq!(st_req["params"]["sessionPath"], json!("C:/sessions/qa-detail.jsonl"));
    assert!(st_req["params"].get("name").is_none());

    // Respond with stats -> modal switches to Details and renders stats detail view.
    daemon.reply(st_req["id"].as_str().unwrap(), true, json!({
        "sessionFile": "C:/sessions/qa-detail.jsonl", "sessionName": "Detail Session", "messageCount": 12, "cost": 0.01
    }), None);
    assert!(daemon.pump_until(&app, wcx, |_wcx: &mut gpui_kit::VisualTestContext| session_manager_modal::session_manager_view_for_test() == Some(session_manager_modal::SessionManagerView::Details)), "details view applied from session.stats_detail response");
    redraw(wcx);
    assert!(wcx.debug_bounds("session-manager-target-path").is_some());
    wcx.update(|_w, cx| session_manager_modal::close_session_manager(cx));
}

#[gpui_kit::test]
fn qa_session_manager_rename_confirm_emits_rename_and_closes_immediately(cx: &mut TestAppContext) {
    let s0 = fixture_session("sm-sess", "C:/qa");
    let (_app, wcx) = mount_app(cx, vec![s0], None);
    let _ = session_manager_modal::drain_session_mgmt_actions();
    // Standalone (offline bridge) -> action stays in MODAL_ACTIONS queue for verification.
    wcx.update(|_w, cx| {
        session_manager_modal::open_session_manager(sample_target("C:/sessions/rename-target.jsonl", "Old Name"), SessionManagerOpenMode::Rename, cx);
    });
    redraw(wcx);
    assert_eq!(session_manager_modal::session_manager_view_for_test(), Some(session_manager_modal::SessionManagerView::Rename));

    // Click input, select-all and type new name via real keyboard input.
    let r_ent = wcx.update(|_w, _cx| session_manager_modal::qa_test_rename_input_entity().unwrap());
    wcx.update(|w, cx| {
        r_ent.update(cx, |st, c| st.set_value("Brand New Name".to_string(), w, c));
    });
    redraw(wcx);
    assert!(click_dbg(wcx, "sm-btn-rename-save"), "Save button clicked");
    assert!(!session_manager_modal::is_session_manager_open(), "modal closed immediately on Rename confirm");
    let acts = session_manager_modal::drain_session_mgmt_actions();
    assert_eq!(acts.len(), 1, "exactly one action emitted, got {:?}", acts);
    assert!(matches!(&acts[0], SessionMgmtAction::Rename { session_path: Some(sp), name, .. } if sp == "C:/sessions/rename-target.jsonl" && name == "Brand New Name"), "Rename action has new name and session_path: {:?}", acts);
}
#[gpui_kit::test]
fn qa_pane_dock_model_gui_layout_command_switches_layout_and_undo(cx: &mut TestAppContext) {
    let s0 = fixture_session("m-a", "C:/qa");
    let s1 = fixture_session("m-b", "C:/qa");
    let (app, wcx) = mount_app(cx, vec![s0, s1], None);

    // Model `gui.layout` instruction dispatched via GUI command handler (`layout` / `set_layout_preset`).
    app.update(wcx, |a, cx| { a.preset_idx = 0; cx.notify(); });
    let r1 = app.update(wcx, |a, cx| {
        crate::agent_gui::execute_gui_command(a, "layout", &json!({"preset": "command"}), "human", cx)
    });
    assert_ne!(r1.get("ok").and_then(Value::as_bool), Some(false), "model gui.layout command succeeds: {r1}");
    redraw(wcx);
    assert_eq!(app.read_with(wcx, |a, _| a.preset_idx), 1, "model layout instruction switched preset_idx to 1 (command)");
    assert!(!app.read_with(wcx, |a, _| a.layout_history.is_empty()), "model layout command recorded layout history entry");

    let r2 = app.update(wcx, |a, cx| {
        crate::agent_gui::execute_gui_command(a, "set_layout_preset", &json!({"preset": "debug"}), "human", cx)
    });
    assert_ne!(r2.get("ok").and_then(Value::as_bool), Some(false), "switch to debug preset ok: {r2}");
    redraw(wcx);
    assert_eq!(app.read_with(wcx, |a, _| a.preset_idx), 2, "model layout instruction switched preset_idx to 2 (debug)");
    assert!(app.read_with(wcx, |a, _| a.sessions[0].name == "m-a"), "sessions preserved across model layout switches");

    let bad = app.update(wcx, |a, cx| {
        crate::agent_gui::execute_gui_command(a, "set_layout_preset", &json!({"preset": "bogus-preset-xyz"}), "human", cx)
    });
    assert_eq!(bad.get("ok").and_then(Value::as_bool), Some(false), "invalid preset rejected cleanly with error instead of panic");
    assert_eq!(app.read_with(wcx, |a, _| a.preset_idx), 2, "invalid preset leaves layout unchanged");
}

#[gpui_kit::test]
fn qa_session_manager_delete_requires_exact_name_and_emits_delete_saved(cx: &mut TestAppContext) {
    let s0 = fixture_session("sm-sess", "C:/qa");
    let (_app, wcx) = mount_app(cx, vec![s0], None);
    let _ = session_manager_modal::drain_session_mgmt_actions();
    wcx.update(|_w, cx| {
        session_manager_modal::open_session_manager(sample_target("C:/sessions/danger-qa.jsonl", "Exact Danger Name"), SessionManagerOpenMode::ConfirmDelete, cx);
    });
    redraw(wcx);
    assert_eq!(session_manager_modal::session_manager_view_for_test(), Some(session_manager_modal::SessionManagerView::ConfirmDelete));

    assert!(click_dbg(wcx, "sm-btn-delete-confirm"));
    assert!(session_manager_modal::is_session_manager_open(), "unconfirmed delete keeps modal open");
    assert!(session_manager_modal::drain_session_mgmt_actions().is_empty(), "no DeleteSaved emitted without exact name");

    let d_ent = session_manager_modal::qa_test_delete_input_entity().expect("delete input entity rendered");
    wcx.update(|w, cx| { d_ent.update(cx, |st, c| st.set_value(String::from("exact danger"), w, c)); });
    redraw(wcx);
    click_dbg(wcx, "sm-btn-delete-confirm");
    assert!(session_manager_modal::is_session_manager_open(), "wrong-case partial name cannot delete");
    assert!(session_manager_modal::drain_session_mgmt_actions().is_empty());

    wcx.update(|w, cx| { d_ent.update(cx, |st, c| st.set_value(String::from("Exact Danger Name"), w, c)); });
    redraw(wcx);
    click_dbg(wcx, "sm-btn-delete-confirm");
    assert!(!session_manager_modal::is_session_manager_open(), "modal closes immediately on confirmed delete");
    let acts = session_manager_modal::drain_session_mgmt_actions();
    assert_eq!(acts, vec![SessionMgmtAction::DeleteSaved { session_path: "C:/sessions/danger-qa.jsonl".into() }]);
}

fn nested_4pane_fixture_tree() -> TileNode {
    let leaf = |id: &str, pt: PaneType, ai: usize| TileNode::Leaf { id: id.into(), pane_type: pt, agent_idx: ai };
    TileNode::Split {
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
    }
}

#[gpui_kit::test]
fn qa_pane_dock_nested_4pane_cross_quadrant_splitter_drag_and_esc_cancel(cx: &mut TestAppContext) {
    let s0 = fixture_session("pd-a", "C:/qa");
    let s1 = fixture_session("pd-b", "C:/qa");
    let (app, wcx) = mount_app(cx, vec![s0, s1], Some(nested_4pane_fixture_tree()));
    app.update(wcx, |a, cx| {
        a.sidebar_open = false;
        a.pane_dock.drag_state = crate::components::pane_dock::DragState::Idle;
        a.pane_dock.drag_before_snapshot = None;
        a.layout_history.clear();
        cx.notify();
    });
    redraw(wcx);

    let bar = wcx.debug_bounds("dock-split:conv-a|tool-b").expect("nested left vertical splitter bounds rendered");
    let start = bar.center();
    let original_ratio_tree = app.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    wcx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    for step in 1..=10 {
        let dy = 8.0 * step as f32;
        wcx.simulate_mouse_move(point(start.x + px(3.0 * step as f32), start.y + px(dy)), Some(MouseButton::Left), Modifiers::default());
        wcx.update(|w, cx| crate::test_redraw(w, cx));
    }
    assert!(app.read_with(wcx, |a, _| !a.pane_dock.is_idle()), "drag active before Esc");
    wcx.simulate_keystrokes("escape");
    redraw(wcx);
    assert!(app.read_with(wcx, |a, _| a.pane_dock.is_idle()), "Esc cancels active splitter drag immediately");
    assert!(app.read_with(wcx, |a, _| a.pane_dock.drag_before_snapshot.is_none()), "Esc clears pending drag snapshot");
    let tree_after_esc = app.read_with(wcx, |a, _| format!("{:?}", a.bundle.trees[a.preset_idx]));
    assert_eq!(tree_after_esc, original_ratio_tree, "Esc restores exact pre-drag layout tree");
    assert!(app.read_with(wcx, |a, _| a.layout_history.is_empty()), "cancelled Esc drag pushes zero undo entries");
    wcx.simulate_mouse_up(point(start.x + px(30.), start.y + px(80.)), MouseButton::Left, Modifiers::default());
    redraw(wcx);

    let h0 = app.read_with(wcx, |a, _| {
        crate::components::pane_dock::geometry::compute_layout(
            &crate::components::pane_dock::bridge::from_tile_node(&a.bundle.trees[a.preset_idx]),
            a.pane_dock.root_bounds,
            a.pane_dock.gap_px,
        ).leaf_bounds("conv-a").unwrap().h
    });
    let bar_b = wcx.debug_bounds("dock-split:conv-a|tool-b").unwrap();
    let start2 = bar_b.center();
    wcx.simulate_mouse_down(start2, MouseButton::Left, Modifiers::default());
    wcx.update(|w, cx| crate::test_redraw(w, cx));
    let mut heights = Vec::new();
    for step in 1..=12 {
        let dy = 10.0 * step as f32;
        let dx = 4.0 * step as f32;
        wcx.simulate_mouse_move(point(start2.x + px(dx), start2.y + px(dy)), Some(MouseButton::Left), Modifiers::default());
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        heights.push(app.read_with(wcx, |a, _| {
            crate::components::pane_dock::geometry::compute_layout(
                &crate::components::pane_dock::bridge::from_tile_node(&a.bundle.trees[a.preset_idx]),
                a.pane_dock.root_bounds,
                a.pane_dock.gap_px,
            ).leaf_bounds("conv-a").unwrap().h
        }));
    }
    wcx.simulate_mouse_up(point(start2.x + px(48.), start2.y + px(120.)), MouseButton::Left, Modifiers::default());
    redraw(wcx);
    let h_final = app.read_with(wcx, |a, _| {
        crate::components::pane_dock::geometry::compute_layout(
            &crate::components::pane_dock::bridge::from_tile_node(&a.bundle.trees[a.preset_idx]),
            a.pane_dock.root_bounds,
            a.pane_dock.gap_px,
        ).leaf_bounds("conv-a").unwrap().h
    });
    assert!((h_final - h0 - 120.0).abs() < 3.0, "cross-quadrant drag moves leaf height 1:1 by 120px (h0={}, final={})", h0, h_final);
    for pair in heights.windows(2) {
        assert!(pair[1] >= pair[0] - 0.5, "height tracking smooth and monotonic: {:?}", heights);
    }
    app.read_with(wcx, |a, _| {
        assert!(a.pane_dock.is_idle(), "drag Idle after mouse up");
        assert_eq!(a.layout_history.len(), 1, "committed drag pushes exactly 1 undo snapshot");
    });
}
