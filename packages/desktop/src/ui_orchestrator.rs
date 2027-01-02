//! Central UI orchestration pump for the new TUI-parity components.
//!
//! Wired by `app.rs`:
//! - `tick_ui_orchestrator(self, cx)` inside `Render::render` (operates directly on
//!   `app` fields and never calls `cx.read_entity` on the host entity).
//! - `render_ui_orchestrator_overlays(self, cx)` returns the top-layer modal cards.
//! - `handle_tui_keybindings(self, ev, window, cx)` runs at root `on_key_down` start.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::InputState;
use gpui_kit::{
    div, prelude::*, px, AnyElement, App, Context, Entity, KeyDownEvent,
    MouseButton, Window,
};
use serde_json::{json, Value};

use crate::components::{
    activity_waterfall, command_palette, context_card, heartbeat_panel,
    session_tree_view, trace_panel, workspace_picker,
};
use crate::components::activity_waterfall::WaterfallAction;
use crate::components::command_palette::{PaletteItem, PaletteItemKind};
use crate::components::context_card::{ContextCardAction, ContextCardData};
use crate::components::heartbeat_panel::{HeartbeatAction, HeartbeatItem};
use crate::components::session_tree_view::SessionTreeAction;
use crate::components::trace_panel::TraceAction;
use crate::components::workspace_picker::{WorkspaceAction, WorkspaceInputTarget};
use crate::mock::AgentStatus;
use crate::state::{PaneType, PrimeAgentApp, TileNode};

const RECENT_WORKSPACES_FILENAME: &str = "recent_workspaces.json";
const THEME_PREF_FILENAME: &str = "theme_pref.json";
const ESC_DOUBLE_WINDOW_MS: u64 = 500;
const HEARTBEAT_AUTO_REFRESH_SECS: u64 = 5;
const MAX_RECENT_WORKSPACES: usize = 24;

enum WorkerEvent {
    HeartbeatList(Result<(Vec<HeartbeatItem>, HashMap<String, Value>), String>),
    SessionTree {
        fork_mode: bool,
        result: Result<Value, String>,
    },
    TreeNavDone {
        kind: TreeNavKind,
        result: Result<Value, String>,
        editor_fallback: String,
    },
    RawDaemonDone {
        tag: String,
        result: Result<Value, String>,
    },
    SessionOpenDone {
        path: String,
        result: Result<Value, String>,
    },
    GitCloneDone {
        target_dir: String,
        result: Result<String, String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeNavKind {
    Navigate,
    FillEditor,
}

struct OrchestratorChannels {
    tx: mpsc::Sender<WorkerEvent>,
    rx: mpsc::Receiver<WorkerEvent>,
}

thread_local! {
    static WORKER_CHANNELS: RefCell<Option<OrchestratorChannels>> = const { RefCell::new(None) };
    static RECENT_WORKSPACES_CACHE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    static HEARTBEAT_REFRESHING: Cell<bool> = const { Cell::new(false) };
    static HEARTBEAT_LAST_REFRESH: Cell<Option<Instant>> = const { Cell::new(None) };
    static HEARTBEAT_WAS_OPEN: Cell<bool> = const { Cell::new(false) };
    static PALETTE_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static PALETTE_INPUT_WINDOW_ID: Cell<Option<u64>> = const { Cell::new(None) };
    static PALETTE_WAS_OPEN: Cell<bool> = const { Cell::new(false) };
    static PALETTE_PENDING_FOCUS: Cell<bool> = const { Cell::new(false) };
    static LAST_ESC_MS: Cell<u64> = const { Cell::new(0) };
    static CONTEXT_STATS_REQ_AT: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());
    static CONTEXT_STATS_CACHE: RefCell<HashMap<String, Value>> = RefCell::new(HashMap::new());
    static CONTEXT_CARD_WAS_OPEN: Cell<bool> = const { Cell::new(false) };
    static QUEUED_SLASH_SUBMITS: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn bridge_client(app: &PrimeAgentApp) -> Option<std::sync::Arc<crate::bridge_client::BridgeClient>> {
    app.bridge.as_ref().and_then(|b| b.get_client())
}

fn is_bridge_ready(app: &PrimeAgentApp) -> bool {
    app.bridge
        .as_ref()
        .map(|b| b.current_state().is_connected())
        .unwrap_or(false)
}

fn push_toast(app: &mut PrimeAgentApp, message: impl Into<String>, level: &str) {
    app.gui_toasts.push(crate::agent_gui::GuiToast {
        id: format!("orch-toast-{}-{}", now_ms(), app.gui_toasts.len()),
        message: message.into(),
        level: level.to_string(),
        expires_at: Instant::now() + Duration::from_millis(5_000),
    });
    while app.gui_toasts.len() > 5 {
        app.gui_toasts.remove(0);
    }
}

fn worker_tx(app: &PrimeAgentApp) -> Option<mpsc::Sender<WorkerEvent>> {
    if let Some(existing) = WORKER_CHANNELS.with(|slot| slot.borrow().as_ref().map(|c| c.tx.clone())) {
        return Some(existing);
    }
    let _ = is_bridge_ready(app);
    let (tx, rx) = mpsc::channel();
    WORKER_CHANNELS.with(|slot| {
        *slot.borrow_mut() = Some(OrchestratorChannels { tx: tx.clone(), rx });
    });
    Some(tx)
}

fn active_daemon_sid(app: &PrimeAgentApp) -> String {
    app.session_id_for_agent(app.focus_agent_idx)
        .or_else(|| app.active_session_id.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Recent workspaces persistence
// ---------------------------------------------------------------------------

fn normalize_path_key(p: &str) -> String {
    let trimmed = p.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    if cfg!(target_os = "windows") {
        stripped.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
    } else {
        stripped.trim_end_matches('/').to_string()
    }
}

fn read_recent_workspaces_from_disk() -> Vec<String> {
    for path in crate::platform::ui_pref_read_paths(RECENT_WORKSPACES_FILENAME) {
        if !path.is_file() {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let mut list: Vec<String> = Vec::new();
                if let Some(arr) = v.get("paths").and_then(Value::as_array).or_else(|| v.as_array()) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let t = s.trim();
                            if !t.is_empty() {
                                list.push(t.to_string());
                            }
                        }
                    }
                }
                if list.len() > MAX_RECENT_WORKSPACES {
                    list.truncate(MAX_RECENT_WORKSPACES);
                }
                return list;
            }
        }
    }
    Vec::new()
}

pub fn load_recent_workspaces() -> Vec<String> {
    RECENT_WORKSPACES_CACHE.with(|cache| {
        if let Some(list) = cache.borrow().as_ref() {
            return list.clone();
        }
        let list = read_recent_workspaces_from_disk();
        *cache.borrow_mut() = Some(list.clone());
        list
    })
}

fn persist_recent_workspaces(list: &[String]) {
    let path = crate::platform::ui_pref_write_path(RECENT_WORKSPACES_FILENAME);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = json!({ "paths": list });
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(path, text);
    }
}

fn add_recent_workspace(path: &str) {
    let clean = path.trim().trim_end_matches(['\\', '/']).to_string();
    if clean.is_empty() {
        return;
    }
    let mut list = load_recent_workspaces();
    let key = normalize_path_key(&clean);
    list.retain(|item| normalize_path_key(item) != key);
    list.insert(0, clean);
    list.truncate(MAX_RECENT_WORKSPACES);
    persist_recent_workspaces(&list);
    RECENT_WORKSPACES_CACHE.with(|cache| *cache.borrow_mut() = Some(list));
}

fn remove_recent_workspace(path: &str) {
    let key = normalize_path_key(path);
    let mut list = load_recent_workspaces();
    list.retain(|item| normalize_path_key(item) != key);
    persist_recent_workspaces(&list);
    RECENT_WORKSPACES_CACHE.with(|cache| *cache.borrow_mut() = Some(list));
}

// ---------------------------------------------------------------------------
// Real backend RPC helpers
// ---------------------------------------------------------------------------

fn open_session_path_real(app: &mut PrimeAgentApp, path: String) {
    let trimmed = path.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    if let (Some(client), Some(tx)) = (bridge_client(app), worker_tx(app)) {
        let label = Path::new(&trimmed)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| trimmed.clone());
        if app.session_loading.is_none() {
            app.begin_session_loading(0, label, None, Some(trimmed.clone()));
        }
        std::thread::Builder::new()
            .name("pa-orch-session-open".into())
            .spawn(move || {
                // `setPrimary: false` keeps the existing primary subscription alive in gui-host
                // (setting a new primary retires the previous binding and can stall root events).
                let res = client.call_blocking(
                    "session.open",
                    json!({ "sessionPath": trimmed, "setPrimary": false }),
                    Duration::from_secs(30),
                );
                let _ = tx.send(WorkerEvent::SessionOpenDone { path: trimmed, result: res });
            })
            .ok();
    }
}

fn request_history_refresh(app: &PrimeAgentApp, sid: &str) {
    if sid.trim().is_empty() {
        return;
    }
    if let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
        ctrl.send_rpc_tracked(
            "session.history",
            json!({ "sessionId": sid }),
            Some(format!("history:{}", sid)),
        );
        crate::bridge_state::request_stats_for_sid(app, sid);
        ctrl.send_rpc_tracked("sessions.list", json!({}), Some("sessions.list.refresh".into()));
    }
}

fn start_heartbeat_refresh(app: &PrimeAgentApp, force: bool) {
    if !force && HEARTBEAT_REFRESHING.with(|f| f.get()) {
        return;
    }
    let Some(client) = bridge_client(app) else {
        return;
    };
    let Some(tx) = worker_tx(app) else {
        return;
    };
    HEARTBEAT_REFRESHING.with(|f| f.set(true));
    HEARTBEAT_LAST_REFRESH.with(|c| c.set(Some(Instant::now())));
    std::thread::Builder::new()
        .name("pa-orch-hb-list".into())
        .spawn(move || {
            let timeout = Duration::from_secs(15);
            let hb_res = client.call_blocking("daemon.raw", json!({ "type": "heartbeats_list" }), timeout);
            // daemon.raw accepts nested `command` or flat fields; nested command with explicit empty
            // activeSessionId avoids gui-host injecting primary activeSessionId ("" is not undefined).
            let cron_res = client.call_blocking(
                "daemon.raw",
                json!({ "type": "cron_list", "activeSessionId": "", "includeInactive": true }),
                timeout,
            );
            let mut items: Vec<HeartbeatItem> = Vec::new();
            let mut raw_jobs: HashMap<String, Value> = HashMap::new();
            let mut errs: Vec<String> = Vec::new();

            match hb_res {
                Ok(val) => {
                    let arr = val
                        .get("heartbeats")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for entry in arr {
                        let job = entry.get("job").cloned().unwrap_or_else(|| entry.clone());
                        if let Some(item) = heartbeat_item_from_job(&job, &entry, false) {
                            if let Some(id) = job.get("id").and_then(Value::as_str) {
                                raw_jobs.insert(id.to_string(), job.clone());
                            }
                            items.push(item);
                        }
                    }
                }
                Err(e) => errs.push(format!("heartbeats_list: {}", e)),
            }

            match cron_res {
                Ok(val) => {
                    let arr = val
                        .get("jobs")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for job in arr {
                        let source = job.get("source").and_then(Value::as_str).unwrap_or("");
                        let is_hb_source = source == "heartbeat" || source == "rlm_heartbeat";
                        let active_or_paused = job
                            .get("status")
                            .and_then(Value::as_str)
                            .map(|s| s == "active" || s == "paused")
                            .unwrap_or(false);
                        if is_hb_source && active_or_paused {
                            continue;
                        }
                        if let Some(item) = heartbeat_item_from_job(&job, &job, is_hb_source) {
                            if let Some(id) = job.get("id").and_then(Value::as_str) {
                                raw_jobs.insert(id.to_string(), job.clone());
                            }
                            items.push(item);
                        }
                    }
                }
                Err(e) => errs.push(format!("cron_list: {}", e)),
            }

            if items.is_empty() && raw_jobs.is_empty() && !errs.is_empty() {
                let _ = tx.send(WorkerEvent::HeartbeatList(Err(errs.join("; "))));
            } else {
                let _ = tx.send(WorkerEvent::HeartbeatList(Ok((items, raw_jobs))));
            }
        })
        .ok();
}

fn heartbeat_item_from_job(job: &Value, envelope: &Value, kind_fallback_hb: bool) -> Option<HeartbeatItem> {
    let id = job.get("id").and_then(Value::as_str)?.to_string();
    let source = job.get("source").and_then(Value::as_str).unwrap_or("");
    let is_hb = kind_fallback_hb || source == "heartbeat" || source == "rlm_heartbeat";
    let kind = if is_hb { "heartbeat".to_string() } else { "cron".to_string() };
    let status = job.get("status").and_then(Value::as_str).unwrap_or("");
    let enabled = status == "active";
    let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let short_prompt = if prompt.chars().count() > 56 {
        format!("{}...", prompt.chars().take(56).collect::<String>())
    } else {
        prompt.clone()
    };
    let label = job
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            envelope
                .get("sessionName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| if short_prompt.is_empty() { id.chars().take(10).collect() } else { short_prompt });
    let interval_label = job
        .get("schedule")
        .and_then(|s| s.get("expression").or(Some(s)))
        .and_then(Value::as_str)
        .unwrap_or("--")
        .to_string();
    let next_run_label = if status == "paused" {
        "paused".to_string()
    } else {
        job.get("nextRunAt")
            .and_then(Value::as_str)
            .map(format_short_time)
            .unwrap_or_default()
    };
    let last_error = job.get("lastError").and_then(Value::as_str).unwrap_or("");
    let last_status = if !last_error.is_empty() {
        "error".to_string()
    } else if status == "completed" || status == "cancelled" {
        "ok".to_string()
    } else {
        String::new()
    };
    Some(HeartbeatItem {
        id,
        label,
        interval_label,
        enabled,
        next_run_label,
        last_status,
        kind,
    })
}

fn format_short_time(iso: &str) -> String {
    let t_part = iso.split('T').nth(1).unwrap_or(iso);
    let hhmmss: String = t_part.chars().take(8).collect();
    if hhmmss.len() == 8 {
        hhmmss
    } else {
        iso.chars().take(19).collect()
    }
}

fn start_session_tree_fetch(app: &mut PrimeAgentApp, fork_mode: bool) {
    app.session_tree_loading = true;
    let Some(client) = bridge_client(app) else {
        app.session_tree_loading = false;
        return;
    };
    let Some(tx) = worker_tx(app) else {
        app.session_tree_loading = false;
        return;
    };
    let sid = active_daemon_sid(app);
    std::thread::Builder::new()
        .name("pa-orch-tree".into())
        .spawn(move || {
            let res = if fork_mode {
                client.call_blocking(
                    "daemon.raw",
                    json!({ "type": "get_user_messages_for_forking", "activeSessionId": sid }),
                    Duration::from_secs(15),
                )
            } else {
                client.call_blocking(
                    "daemon.raw",
                    json!({ "type": "get_session_tree", "activeSessionId": sid }),
                    Duration::from_secs(15),
                )
            };
            let _ = tx.send(WorkerEvent::SessionTree { fork_mode, result: res });
        })
        .ok();
}

fn start_tree_nav(app: &PrimeAgentApp, kind: TreeNavKind, entry_id: String, editor_fallback: String) {
    let Some(client) = bridge_client(app) else {
        return;
    };
    let Some(tx) = worker_tx(app) else {
        return;
    };
    let sid = active_daemon_sid(app);
    std::thread::Builder::new()
        .name("pa-orch-tree-nav".into())
        .spawn(move || {
            let res = client.call_blocking(
                "daemon.raw",
                json!({
                    "type": "navigate_tree",
                    "activeSessionId": sid,
                    "targetId": entry_id,
                    "summarize": false
                }),
                Duration::from_secs(30),
            );
            let _ = tx.send(WorkerEvent::TreeNavDone {
                kind,
                result: res,
                editor_fallback,
            });
        })
        .ok();
}

fn start_fork_entry(app: &PrimeAgentApp, entry_id: String) {
    let Some(client) = bridge_client(app) else {
        return;
    };
    let Some(tx) = worker_tx(app) else {
        return;
    };
    let sid = active_daemon_sid(app);
    std::thread::Builder::new()
        .name("pa-orch-fork-entry".into())
        .spawn(move || {
            let res = client.call_blocking(
                "session.fork",
                json!({ "sessionId": sid, "entryId": entry_id, "position": "before" }),
                Duration::from_secs(30),
            );
            let _ = tx.send(WorkerEvent::RawDaemonDone {
                tag: "fork_entry".into(),
                result: res,
            });
        })
        .ok();
}

fn apply_composer_text_via_window(text: String, cx: &mut Context<PrimeAgentApp>) {
    let view = cx.entity().downgrade();
    // Defer so `h.update` executes in `flush_effects()` after GPUI returns the active `Window`
    // back into `cx.windows` (calling `h.update` synchronously inside `render()` fails with
    // "window not found").
    cx.defer(move |app_cx: &mut App| {
        if let Some(h) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
            let _ = h.update(app_cx, |_v, window, inner_app| {
                let _ = view.update(inner_app, |this, c| {
                    let leaf = this.active_conversation_leaf_id();
                    let ent = this.ensure_composer_input_for_leaf(&leaf, window, c);
                    ent.update(c, |st, sc| {
                        st.set_value(text.clone(), window, sc);
                        st.focus(window, sc);
                    });
                    if !leaf.is_empty() {
                        this.composer_drafts.insert(leaf, text.clone());
                    }
                    c.notify();
                });
            });
        }
    });
}

fn submit_text_via_window(text: String, cx: &mut Context<PrimeAgentApp>) {
    let view = cx.entity().downgrade();
    // Defer so `h.update` executes in `flush_effects()` after GPUI returns the active `Window`.
    cx.defer(move |app_cx: &mut App| {
        if let Some(h) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
            let _ = h.update(app_cx, |_v, window, inner_app| {
                let _ = view.update(inner_app, |this, c| {
                    if text.trim() == "/py" {
                        this.py_mode = !this.py_mode;
                        push_toast(this, format!("Python mode {}", if this.py_mode { "on" } else { "off" }), "info");
                    } else {
                        let leaf = this.active_conversation_leaf_id();
                        let target_idx = this.active_target_agent_idx();
                        this.submit_composer_text_for_leaf(&text, &leaf, target_idx, window, c);
                    }
                    c.notify();
                });
            });
        }
    });
}

// ---------------------------------------------------------------------------
// Per-component action handlers
// ---------------------------------------------------------------------------

fn handle_context_card_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    while let Some(action) = context_card::take_context_card_action() {
        match action {
            ContextCardAction::ToggleOpen => {
                let next = !context_card::context_card_is_open();
                context_card::set_context_card_open(next);
                if next {
                    request_context_card_stats(app, true);
                }
            }
            ContextCardAction::Close => {
                context_card::set_context_card_open(false);
            }
            ContextCardAction::Compact => {
                context_card::set_context_card_open(false);
                if let (Some(b), sid) = (app.bridge.as_ref(), active_daemon_sid(app)) {
                    if !sid.is_empty() {
                        b.send_rpc("session.compact", json!({ "sessionId": sid }));
                        push_toast(app, "Context compact requested", "info");
                    }
                }
            }
            ContextCardAction::OpenSessionTree => {
                context_card::set_context_card_open(false);
                open_session_tree_real(app, false);
            }
            ContextCardAction::ExportHtml => {
                context_card::set_context_card_open(false);
                export_session_html(app, cx);
            }
        }
    }
}

fn export_session_html(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let Some(client) = bridge_client(app) else {
        return;
    };
    let Some(tx) = worker_tx(app) else { return };
    let sid = active_daemon_sid(app);
    std::thread::Builder::new()
        .name("pa-orch-export".into())
        .spawn(move || {
            let res = client.call_blocking(
                "daemon.raw",
                json!({ "type": "export_html", "activeSessionId": sid }),
                Duration::from_secs(30),
            );
            let _ = tx.send(WorkerEvent::RawDaemonDone { tag: "export_html".into(), result: res });
        })
        .ok();
    cx.notify();
}

fn open_session_tree_real(app: &mut PrimeAgentApp, fork_mode: bool) {
    session_tree_view::set_session_tree_view_open(true);
    session_tree_view::set_session_fork_view_open(fork_mode);
    start_session_tree_fetch(app, fork_mode);
}

pub(crate) fn set_cached_context_stats(sid: &str, val: Value) {
    if sid.is_empty() {
        return;
    }
    CONTEXT_STATS_CACHE.with(|c| {
        c.borrow_mut().insert(sid.to_string(), val);
    });
}

pub(crate) fn cached_context_stats_for(sid: &str) -> Option<Value> {
    if sid.is_empty() {
        return None;
    }
    CONTEXT_STATS_CACHE.with(|c| c.borrow().get(sid).cloned())
}

/// Sync context occupancy fields in an already-cached `session.stats` entry from an
/// authoritative `sessions.list` summary (including post-compaction `null`), while
/// preserving cumulative billing totals (`tokens`, `cost`, message counters).
pub(crate) fn sync_cached_context_usage_from_summary(sid: &str, item: &Value) {
    if sid.is_empty() {
        return;
    }
    let (has_ctx, parsed_pct, parsed_win) = crate::mock::parse_context_usage_from_value(item);
    if !has_ctx {
        return;
    }
    let parsed_tokens = [
        "/contextTokens",
        "/contextUsage/tokens",
        "/stats/contextUsage/tokens",
        "/context/tokens",
    ]
    .into_iter()
    .find_map(|ptr| {
        item.pointer(ptr)
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite() && *t >= 0.0)
            .map(|t| t.round() as u64)
    });
    let tokens_val = if parsed_pct.is_some() {
        parsed_tokens.map(Value::from).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let pct_val = parsed_pct
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
        .unwrap_or(Value::Null);

    CONTEXT_STATS_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if let Some(Value::Object(obj)) = map.get_mut(sid) {
            let win_val = parsed_win
                .map(Value::from)
                .or_else(|| obj.get("contextWindow").cloned())
                .unwrap_or(Value::Null);
            obj.insert("contextTokens".into(), tokens_val.clone());
            obj.insert("contextPercent".into(), pct_val.clone());
            if !win_val.is_null() {
                obj.insert("contextWindow".into(), win_val.clone());
            }
            obj.insert(
                "contextUsage".into(),
                json!({
                    "tokens": tokens_val,
                    "contextWindow": win_val,
                    "percent": pct_val,
                }),
            );
        }
    });
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn clear_context_stats_cache_for_test() {
    CONTEXT_STATS_CACHE.with(|c| c.borrow_mut().clear());
    CONTEXT_STATS_REQ_AT.with(|c| c.borrow_mut().clear());
}

fn request_context_card_stats(app: &PrimeAgentApp, force: bool) {
    let sid = active_daemon_sid(app);
    if sid.is_empty() {
        return;
    }
    let canonical = crate::bridge_state::canonical_session_id(app, &sid);
    let due = CONTEXT_STATS_REQ_AT.with(|c| {
        let mut map = c.borrow_mut();
        let ready = force || map.get(&canonical).map(|t| t.elapsed() >= Duration::from_secs(3)).unwrap_or(true);
        if ready {
            map.insert(canonical.clone(), Instant::now());
        }
        ready
    });
    if !due {
        return;
    }
    if let (Some(client), Some(tx)) = (bridge_client(app), worker_tx(app)) {
        let gen = crate::bridge_state::next_stats_request_gen(&canonical);
        let req_sid = sid.clone();
        let tag_sid = canonical.clone();
        std::thread::Builder::new()
            .name("pa-orch-ctx-stats".into())
            .spawn(move || {
                let res = client.call_blocking(
                    "session.stats",
                    json!({ "sessionId": req_sid }),
                    Duration::from_secs(10),
                );
                let _ = tx.send(WorkerEvent::RawDaemonDone {
                    tag: format!("context_card_stats:{}:{}", gen, tag_sid),
                    result: res,
                });
            })
            .ok();
    }
}

fn handle_heartbeat_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let actions = heartbeat_panel::take_heartbeat_actions();
    let mut did_mutate = false;
    for action in actions {
        match action {
            HeartbeatAction::Toggle(id, enable) => {
                let job = app.heartbeat_jobs.get(&id).cloned();
                if let Some(job) = job {
                    let source = job.get("source").and_then(Value::as_str).unwrap_or("");
                    let is_hb = source == "heartbeat" || source == "rlm_heartbeat";
                    let asid = job
                        .get("activeSessionId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if let Some(b) = app.bridge.as_ref() {
                        if is_hb {
                            let mut params = json!({
                                "type": "heartbeat_manage",
                                "jobId": id,
                                "action": if enable { "resume" } else { "pause" }
                            });
                            if !asid.is_empty() {
                                params["activeSessionId"] = Value::String(asid);
                            }
                            b.send_rpc("daemon.raw", params);
                            did_mutate = true;
                        } else if !enable {
                            // Backend cronStore only has cancel for non-heartbeat cron jobs (no pause/resume RPC).
                            b.send_rpc("daemon.raw", json!({ "type": "cron_cancel", "jobId": id }));
                            push_toast(app, "Cron job cancelled (backend has no cron pause)", "warning");
                            did_mutate = true;
                        } else {
                            push_toast(app, "Paused cron job cannot be resumed via daemon RPC; create a new one", "warning");
                        }
                    }
                }
            }
            HeartbeatAction::Delete(id) => {
                let job = app.heartbeat_jobs.get(&id).cloned();
                let source = job.as_ref().and_then(|j| j.get("source").and_then(Value::as_str)).unwrap_or("");
                let is_hb = source == "heartbeat" || source == "rlm_heartbeat";
                let asid = job.as_ref().and_then(|j| j.get("activeSessionId").and_then(Value::as_str)).unwrap_or("").to_string();
                if let Some(b) = app.bridge.as_ref() {
                    if is_hb {
                        let mut params = json!({
                            "type": "heartbeat_manage",
                            "jobId": id,
                            "action": "stop"
                        });
                        if !asid.is_empty() {
                            params["activeSessionId"] = Value::String(asid);
                        }
                        b.send_rpc("daemon.raw", params);
                    } else {
                        b.send_rpc("daemon.raw", json!({ "type": "cron_cancel", "jobId": id }));
                    }
                    did_mutate = true;
                }
            }
            HeartbeatAction::RunNow(id) => {
                let job = app.heartbeat_jobs.get(&id).cloned();
                if let Some(job) = job {
                    let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("").to_string();
                    let asid = job.get("activeSessionId").and_then(Value::as_str).unwrap_or("").to_string();
                    if !prompt.trim().is_empty() {
                        if let Some(b) = app.bridge.as_ref() {
                            let mut params = json!({ "text": prompt, "queueIfBusy": true });
                            if !asid.is_empty() {
                                params["sessionId"] = Value::String(asid);
                            }
                            b.send_rpc("prompt.send", params);
                            push_toast(app, "Sent heartbeat prompt now", "info");
                            cx.notify();
                        }
                    }
                }
            }
            HeartbeatAction::Create { label, interval_secs } => {
                let secs = interval_secs.max(10);
                if let Some(b) = app.bridge.as_ref() {
                    let asid = active_daemon_sid(app);
                    b.send_rpc(
                        "daemon.raw",
                        json!({
                            "type": "cron_add",
                            "activeSessionId": asid,
                            "schedule": format!("every {}s", secs),
                            "prompt": label,
                        }),
                    );
                    did_mutate = true;
                }
            }
            HeartbeatAction::Refresh => {
                start_heartbeat_refresh(app, true);
            }
        }
    }
    if did_mutate {
        start_heartbeat_refresh(app, true);
    }
}

async fn resolve_folder_prompt_result<E: std::fmt::Display, C>(
    res: Result<Result<Option<Vec<std::path::PathBuf>>, E>, C>,
    async_cx: &gpui_kit::AsyncApp,
) -> Result<Option<std::path::PathBuf>, String> {
    match res {
        Ok(Ok(Some(paths))) => Ok(paths.into_iter().next()),
        Ok(Ok(None)) | Err(_) => Ok(None),
        Ok(Err(err)) => {
            #[cfg(not(target_os = "windows"))]
            {
                let fallback = async_cx
                    .background_executor()
                    .spawn(async { crate::platform::pick_folder_fallback() })
                    .await;
                if let Some(path) = fallback {
                    return Ok(Some(path));
                }
                eprintln!(
                    "[ui_orchestrator] native folder dialog failed ({err}); fallback picker returned none"
                );
                #[cfg(target_os = "macos")]
                let msg = "Native folder picker was cancelled or unavailable. Type a folder path directly.".to_string();
                #[cfg(not(target_os = "macos"))]
                let msg = "Native folder picker unavailable. Type a folder path directly, or install xdg-desktop-portal / zenity / kdialog.".to_string();
                Err(msg)
            }
            #[cfg(target_os = "windows")]
            {
                let _ = (err, async_cx);
                Ok(None)
            }
        }
    }
}

fn handle_workspace_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    for action in workspace_picker::drain_pending_workspace_actions() {
        match action {
            WorkspaceAction::PickFolderDialog => {
                let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Open folder as workspace".into()),
                });
                cx.spawn(async move |this, async_cx| {
                    match resolve_folder_prompt_result(rx.await, async_cx).await {
                        Ok(Some(first)) => {
                            let pstr = first.to_string_lossy().to_string();
                            let _ = this.update(async_cx, |app_inner, c| {
                                open_workspace_in_app(app_inner, &pstr, c);
                            });
                        }
                        Err(msg) => {
                            let _ = this.update(async_cx, |app_inner, c| {
                                push_toast(app_inner, msg, "warning");
                                c.notify();
                            });
                        }
                        Ok(None) => {}
                    }
                })
                .detach();
            }
            WorkspaceAction::PickFolderForNewWorkspace => {
                let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Select parent folder".into()),
                });
                cx.spawn(async move |this, async_cx| {
                    match resolve_folder_prompt_result(rx.await, async_cx).await {
                        Ok(Some(first)) => {
                            let pstr = first.to_string_lossy().to_string();
                            let _ = this.update(async_cx, |_app_inner, c| {
                                workspace_picker::set_workspace_input_value(
                                    WorkspaceInputTarget::NewFolderParent,
                                    &pstr,
                                    c,
                                );
                            });
                        }
                        Err(msg) => {
                            let _ = this.update(async_cx, |app_inner, c| {
                                push_toast(app_inner, msg, "warning");
                                c.notify();
                            });
                        }
                        Ok(None) => {}
                    }
                })
                .detach();
            }
            WorkspaceAction::PickFolderForCloneTarget => {
                let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Select git clone target folder".into()),
                });
                cx.spawn(async move |this, async_cx| {
                    match resolve_folder_prompt_result(rx.await, async_cx).await {
                        Ok(Some(first)) => {
                            let pstr = first.to_string_lossy().to_string();
                            let _ = this.update(async_cx, |_app_inner, c| {
                                workspace_picker::set_workspace_input_value(
                                    WorkspaceInputTarget::CloneTargetDir,
                                    &pstr,
                                    c,
                                );
                            });
                        }
                        Err(msg) => {
                            let _ = this.update(async_cx, |app_inner, c| {
                                push_toast(app_inner, msg, "warning");
                                c.notify();
                            });
                        }
                        Ok(None) => {}
                    }
                })
                .detach();
            }
            WorkspaceAction::OpenFolderPath(path) => {
                open_workspace_in_app(app, &path, cx);
            }
            WorkspaceAction::RemoveRecent(path) => {
                remove_recent_workspace(&path);
            }
            WorkspaceAction::CreateFolderIn { parent, name } => {
                let full = Path::new(&parent).join(&name);
                match std::fs::create_dir_all(&full) {
                    Ok(()) => {
                        let full_str = full.to_string_lossy().to_string();
                        open_workspace_in_app(app, &full_str, cx);
                    }
                    Err(e) => {
                        push_toast(app, format!("Create folder failed: {}", e), "error");
                    }
                }
            }
            WorkspaceAction::CloneRepo { url, parent_dir } => {
                let url_t = url.trim().to_string();
                if url_t.is_empty() {
                    push_toast(app, "Repository URL is empty", "error");
                    continue;
                }
                let parent = PathBuf::from(&parent_dir);
                if let Err(e) = std::fs::create_dir_all(&parent) {
                    push_toast(app, format!("Clone target dir failed: {}", e), "error");
                    continue;
                }
                let repo_name = workspace_picker::repo_name_from_url(&url_t);
                let expected_target = parent.join(&repo_name);
                let expected_str = expected_target.to_string_lossy().to_string();
                if let Some(tx) = worker_tx(app) {
                    push_toast(app, format!("Cloning {}...", url_t), "info");
                    std::thread::Builder::new()
                        .name("pa-orch-git-clone".into())
                        .spawn(move || {
                            let mut cmd = std::process::Command::new("git");
                            crate::platform::apply_no_window(&mut cmd);
                            let out = cmd
                                .args(build_git_clone_args(&url_t))
                                .current_dir(&parent)
                                .output();
                            let result = match out {
                                Ok(o) if o.status.success() => Ok(expected_str.clone()),
                                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                                Err(e) => Err(format!("Failed to run git: {}", e)),
                            };
                            let _ = tx.send(WorkerEvent::GitCloneDone {
                                target_dir: expected_str,
                                result,
                            });
                        })
                        .ok();
                }
            }
            WorkspaceAction::OpenExistingCwd => {
                let cwd = app
                    .sessions
                    .get(app.focus_agent_idx)
                    .map(|s| s.cwd.clone())
                    .or_else(|| app.sessions.first().map(|s| s.cwd.clone()))
                    .unwrap_or_default();
                app.create_real_session(cwd, cx);
                workspace_picker::set_workspace_picker_open(false, cx);
            }
            WorkspaceAction::FocusSessionIndex(idx) => {
                if idx < app.sessions.len() {
                    app.open_session_in_main_pane(idx, cx);
                }
                workspace_picker::set_workspace_picker_open(false, cx);
            }
            WorkspaceAction::Close => {
                workspace_picker::set_workspace_picker_open(false, cx);
            }
        }
    }

    for session_path in workspace_picker::drain_pending_session_open_paths() {
        open_session_path_real(app, session_path);
    }
}

fn reconcile_pending_workspaces(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    if app.pending_workspaces.is_empty() {
        return;
    }
    let now = now_ms();
    let pairs: Vec<(String, String)> = (0..app.sessions.len())
        .map(|i| (app.session_id_for_agent(i).unwrap_or_default(), app.sessions[i].cwd.clone()))
        .collect();
    let changes = app.pending_workspaces.reconcile(&pairs, now);
    if changes.changed {
        for key in &changes.newly_timed_out {
            let reason = app
                .pending_workspaces
                .failure_reason(key)
                .unwrap_or("Timed out while creating workspace session")
                .to_string();
            push_toast(app, format!("Workspace session timed out: {}", reason), "error");
        }
        cx.notify();
    }
}

fn open_workspace_in_app(app: &mut PrimeAgentApp, path: &str, cx: &mut Context<PrimeAgentApp>) {
    let clean = path.trim().trim_end_matches(['\\', '/']).to_string();
    if clean.is_empty() {
        return;
    }
    add_recent_workspace(&clean);
    workspace_picker::set_workspace_picker_open(false, cx);
    app.create_real_session(clean, cx);
    cx.notify();
}

fn handle_command_palette_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let mut actions_to_run: Vec<PaletteItem> = Vec::new();
    while let Some(item) = command_palette::take_pending_palette_choice() {
        actions_to_run.push(item);
    }
    for item in actions_to_run {
        match item.kind {
            PaletteItemKind::Action => {
                let raw_key = item.payload.trim().to_string();
                let key = raw_key.strip_prefix("action:").unwrap_or(&raw_key).to_string();
                match key.as_str() {
                    "new_session" => {
                        let cwd = app.sessions.get(app.focus_agent_idx).map(|s| s.cwd.clone()).unwrap_or_default();
                        app.create_real_session(cwd, cx);
                    }
                    "import_session" | "cmd-import-session" => {
                        crate::components::session_manager_modal::push_session_mgmt_action(
                            crate::components::session_manager_modal::SessionMgmtAction::ImportPrompt,
                            cx,
                        );
                        cx.notify();
                    }
                    "open_workspace" => workspace_picker::open_workspace_picker_on_tab(0, cx),
                    "new_folder_workspace" => workspace_picker::open_workspace_picker_on_tab(1, cx),
                    "clone_repo" => workspace_picker::open_workspace_picker_on_tab(2, cx),
                    "open_settings" => {
                        app.settings_open = true;
                        cx.notify();
                    }
                    "toggle_sidebar" => {
                        app.sidebar_open = !app.sidebar_open;
                        cx.notify();
                    }
                    "switch_model" => {
                        open_model_dropdown_real(app, cx);
                    }
                    "cycle_thinking" => {
                        let target_idx = app.active_target_agent_idx();
                        app.cycle_thinking_level_for_agent(target_idx, cx);
                    }
                    "abort_agent" => app.abort_current(cx),
                    "fork_session" => open_session_tree_real(app, true),
                    "compact_context" => {
                        let sid = active_daemon_sid(app);
                        if !sid.is_empty() {
                            if let Some(b) = app.bridge.as_ref() {
                                b.send_rpc("session.compact", json!({ "sessionId": sid }));
                            }
                        }
                    }
                    "switch_theme" => {
                        if !app.themes.is_empty() {
                            app.theme_idx = (app.theme_idx + 1) % app.themes.len();
                            app.sync_component_theme_mode(cx);
                            persist_theme_pref(app);
                            cx.notify();
                        }
                    }
                    "split_right" => app.split_focus_pane(true, cx),
                    "split_down" => app.split_focus_pane(false, cx),
                    "close_pane" => app.close_focus_pane_real(cx),
                    "undo_close_pane" => app.undo_close_leaf(cx),
                    "clear_palette_filter" => {
                command_palette::clear_palette_kind_filter(cx);
                command_palette::set_command_palette_open(true);
                cx.refresh_windows();
            }
                    "open_heartbeat" | "heartbeats" => {
                        app.heartbeat_panel_open = !app.heartbeat_panel_open;
                        if app.heartbeat_panel_open {
                            start_heartbeat_refresh(app, true);
                        }
                        cx.notify();
                    }
                    "open_tree" | "tree" => open_session_tree_real(app, false),
                    "focus_inspect" | "open_inspect" => focus_inspect_tab(app, cx),
                    "open_context_card" => {
                        let next = !context_card::context_card_is_open();
                        context_card::set_context_card_open(next);
                        if next {
                            request_context_card_stats(app, true);
                        }
                        cx.notify();
                    }
                    "verbosity" => {
                        app.verbosity = app.verbosity.next();
                        cx.notify();
                    }
                    _ => {
                        let lower = format!("{} {}", item.id, item.label).to_ascii_lowercase();
                        if lower.contains("heartbeat") {
                            app.heartbeat_panel_open = !app.heartbeat_panel_open;
                            if app.heartbeat_panel_open {
                                start_heartbeat_refresh(app, true);
                            }
                            cx.notify();
                        } else if lower.contains("session tree") || lower.contains("open_tree") {
                            open_session_tree_real(app, false);
                        } else if lower.contains("context card") {
                            context_card::set_context_card_open(!context_card::context_card_is_open());
                            cx.notify();
                        }
                    }
                }
            }
            PaletteItemKind::Session => {
                let idx = item
                    .payload
                    .parse::<usize>()
                    .ok()
                    .or_else(|| item.id.strip_prefix("session:").and_then(|s| s.parse::<usize>().ok()));
                if let Some(i) = idx {
                    if i < app.sessions.len() {
                        app.open_session_in_main_pane(i, cx);
                    }
                } else {
                    open_session_path_real(app, item.payload.clone());
                }
            }
            PaletteItemKind::Model => {
                let m = if item.payload.trim().is_empty() {
                    item.id.strip_prefix("model:").unwrap_or(&item.id).to_string()
                } else {
                    item.payload.trim().to_string()
                };
                app.select_model(m, cx);
            }
            PaletteItemKind::Slash => {
                let raw = if item.payload.trim().starts_with('/') {
                    item.payload.trim().to_string()
                } else if !item.payload.trim().is_empty() {
                    format!("/{}", item.payload.trim())
                } else {
                    format!("/{}", item.id.trim_start_matches("slash:"))
                };
                let cmd_name = raw.trim_start_matches('/').split_whitespace().next().unwrap_or("");
                match cmd_name {
                    "tree" => open_session_tree_real(app, false),
                    "fork" => open_session_tree_real(app, true),
                    "settings" => {
                        app.settings_open = true;
                        cx.notify();
                    }
                    "model" => {
                        let _ = open_model_dropdown_real(app, cx);
                    }
                    "context" | "usage" => {
                        context_card::set_context_card_open(true);
                        request_context_card_stats(app, true);
                        cx.notify();
                    }
                    "resume" => workspace_picker::open_workspace_picker_on_tab(0, cx),
                    "heartbeats" => {
                        app.heartbeat_panel_open = true;
                        start_heartbeat_refresh(app, true);
                        cx.notify();
                    }
                    "py" => {
                        if raw.trim() == "/py" {
                            app.py_mode = !app.py_mode;
                            push_toast(app, format!("Python mode {}", if app.py_mode { "on" } else { "off" }), "info");
                            cx.notify();
                        } else {
                            submit_text_via_window(raw, cx);
                        }
                    }
                    _ => {
                        QUEUED_SLASH_SUBMITS.with(|q| q.borrow_mut().push_back(raw));
                    }
                }
            }
            PaletteItemKind::Theme => {
                let target_idx = item
                    .payload
                    .parse::<usize>()
                    .ok()
                    .or_else(|| item.id.strip_prefix("theme:").and_then(|s| s.parse::<usize>().ok()))
                    .or_else(|| {
                        app.themes.iter().position(|t| t.name == item.payload || t.name == item.label)
                    });
                if let Some(i) = target_idx {
                    if !app.themes.is_empty() {
                        app.theme_idx = i % app.themes.len();
                        app.sync_component_theme_mode(cx);
                        persist_theme_pref(app);
                        cx.notify();
                    }
                }
            }
            PaletteItemKind::Workspace => {
                open_workspace_in_app(app, &item.payload, cx);
            }
        }
    }

    let queued: Vec<String> = QUEUED_SLASH_SUBMITS.with(|q| q.borrow_mut().drain(..).collect());
    for text in queued {
        submit_text_via_window(text, cx);
    }
}

fn open_model_dropdown_real(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> bool {
    app.open_composer_model_dropdown(cx)
}

fn persist_theme_pref(app: &PrimeAgentApp) {
    if let Some(theme) = app.themes.get(app.theme_idx % app.themes.len().max(1)) {
        let path = crate::platform::ui_pref_write_path(THEME_PREF_FILENAME);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let payload = json!({ "theme_name": theme.name });
        let _ = std::fs::write(path, payload.to_string());
    }
}

fn focus_inspect_tab(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    app.inspect_state.target_agent_idx = Some(app.focus_agent_idx);
    if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
        let mut ids = Vec::new();
        collect_tool_leaf_ids(tree, &mut ids);
        if let Some(id) = ids.first() {
            app.leaf_tool_tabs.insert(id.clone(), 0);
            cx.notify();
            return;
        }
    }
    app.split_focus_pane(true, cx);
    if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
        let mut ids = Vec::new();
        collect_tool_leaf_ids(tree, &mut ids);
        if let Some(id) = ids.first() {
            app.leaf_tool_tabs.insert(id.clone(), 0);
        }
    }
    cx.notify();
}

fn collect_tool_leaf_ids(node: &TileNode, out: &mut Vec<String>) {
    match node {
        TileNode::Leaf { id, pane_type, .. } => {
            if !matches!(pane_type, PaneType::Conversation) {
                out.push(id.clone());
            }
        }
        TileNode::Split { first, second, .. } => {
            collect_tool_leaf_ids(first, out);
            collect_tool_leaf_ids(second, out);
        }
    }
}

fn handle_session_tree_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    for action in session_tree_view::take_session_tree_actions() {
        match action {
            SessionTreeAction::OpenTree | SessionTreeAction::Refresh => {
                let fork_mode = session_tree_view::session_fork_view_is_open();
                start_session_tree_fetch(app, fork_mode);
            }
            SessionTreeAction::Navigate { entry_id } => {
                start_tree_nav(app, TreeNavKind::Navigate, entry_id, String::new());
            }
            SessionTreeAction::FillEditorAndTreeNav { entry_id, editor_text } => {
                start_tree_nav(app, TreeNavKind::FillEditor, entry_id, editor_text);
            }
            SessionTreeAction::ForkFrom { entry_id } => {
                session_tree_view::set_session_tree_view_open(false);
                start_fork_entry(app, entry_id);
            }
            SessionTreeAction::Close => {
                session_tree_view::set_session_tree_view_open(false);
            }
        }
    }
    cx.notify();
}

fn handle_trace_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    for action in trace_panel::take_trace_actions() {
        match action {
            TraceAction::FocusAgent(idx) | TraceAction::RefreshHistory(idx) => {
                if idx < app.sessions.len() {
                    app.open_session_in_main_pane(idx, cx);
                    if let Some(sid) = app.session_id_for_agent(idx) {
                        request_history_refresh(app, &sid);
                    }
                }
            }
            TraceAction::JumpToBlock { agent_idx, block_index: _ } => {
                if agent_idx < app.sessions.len() {
                    app.open_session_in_main_pane(agent_idx, cx);
                    app.inspect_state.target_agent_idx = Some(agent_idx);
                }
            }
        }
    }
}

fn handle_waterfall_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    for action in activity_waterfall::take_waterfall_actions() {
        match action {
            WaterfallAction::FocusAgent(i) => {
                if i < app.sessions.len() {
                    app.open_session_in_main_pane(i, cx);
                }
            }
            WaterfallAction::InspectSpan { agent_idx, span_id: _ } => {
                if agent_idx < app.sessions.len() {
                    app.open_session_in_main_pane(agent_idx, cx);
                    app.inspect_state.target_agent_idx = Some(agent_idx);
                }
                focus_inspect_tab(app, cx);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Background worker event pump
// ---------------------------------------------------------------------------

fn pump_worker_events(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let mut events: Vec<WorkerEvent> = Vec::new();
    WORKER_CHANNELS.with(|slot| {
        if let Some(ch) = slot.borrow().as_ref() {
            while let Ok(ev) = ch.rx.try_recv() {
                events.push(ev);
            }
        }
    });
    for ev in events {
        match ev {
            WorkerEvent::HeartbeatList(res) => {
                HEARTBEAT_REFRESHING.with(|f| f.set(false));
                match res {
                    Ok((items, jobs)) => {
                        app.heartbeat_items = items;
                        app.heartbeat_jobs = jobs;
                        cx.notify();
                    }
                    Err(e) => {
                        push_toast(app, format!("Heartbeat refresh failed: {}", e), "error");
                        cx.notify();
                    }
                }
            }
            WorkerEvent::SessionTree { fork_mode, result } => {
                app.session_tree_loading = false;
                match result {
                    Ok(val) => {
                        app.session_tree_json = Some(val);
                        if fork_mode {
                            session_tree_view::set_session_fork_view_open(true);
                        }
                    }
                    Err(e) => {
                        push_toast(app, format!("Session tree fetch failed: {}", e), "error");
                    }
                }
                cx.notify();
            }
            WorkerEvent::TreeNavDone { kind, result, editor_fallback } => {
                match result {
                    Ok(val) => {
                        if kind == TreeNavKind::FillEditor {
                            let from_resp = val.get("editorText").and_then(Value::as_str).filter(|s| !s.is_empty());
                            if let Some(et) = from_resp {
                                apply_composer_text_via_window(et.to_string(), cx);
                            } else if !editor_fallback.is_empty() {
                                // Only fill fallback if editor_text is non-empty (component contract).
                                apply_composer_text_via_window(editor_fallback, cx);
                            }
                        }
                        app.history_loaded_sids.clear();
                        let sid = active_daemon_sid(app);
                        request_history_refresh(app, &sid);
                        if let Some(b) = app.bridge.as_ref() {
                            b.send_rpc_tracked("daemon.raw", json!({ "type": "get_connection_state", "activeSessionId": sid }), Some("state.refresh".into()));
                        }
                        if session_tree_view::session_tree_view_is_open() {
                            start_session_tree_fetch(app, false);
                        }
                    }
                    Err(e) => push_toast(app, format!("Tree navigation failed: {}", e), "error"),
                }
                cx.notify();
            }
            WorkerEvent::RawDaemonDone { tag, result } => {
                if let Some(rest) = tag.strip_prefix("context_card_stats:") {
                    if let Ok(val) = result {
                        let (gen, req_sid) = crate::bridge_state::parse_stats_rpc_tag(rest);
                        if !req_sid.is_empty()
                            && crate::bridge_state::apply_session_stats_payload(app, req_sid, &val, gen)
                        {
                            cx.notify();
                        }
                    }
                    continue;
                }
                match (tag.as_str(), result) {
                ("context_card_stats", Ok(val)) => {
                    let sid = val
                        .get("activeSessionId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| active_daemon_sid(app));
                    if !sid.is_empty()
                        && crate::bridge_state::apply_session_stats_payload(app, &sid, &val, None)
                    {
                        cx.notify();
                    }
                }
                    ("export_html", Ok(val)) => {
                        let path = val
                            .get("path")
                            .or_else(|| val.get("filePath"))
                            .and_then(Value::as_str)
                            .unwrap_or("session HTML");
                        push_toast(app, format!("Exported HTML: {}", path), "info");
                    }
                    ("export_html", Err(e)) => {
                        push_toast(app, format!("HTML export failed: {}", e), "error");
                    }
                    ("fork_entry", Ok(val)) => {
                        if val.get("cancelled").and_then(Value::as_bool) != Some(true) {
                            if let Some(sel) = val.get("selectedText").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                apply_composer_text_via_window(sel.to_string(), cx);
                            }
                            let old_sid = active_daemon_sid(app);
                            let res_sid = val
                                .get("activeSessionId")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .or_else(|| val.pointer("/state/activeSessionId").and_then(Value::as_str).filter(|s| !s.is_empty()))
                                .map(str::to_string);
                            let res_psid = val
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .or_else(|| val.pointer("/state/sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()))
                                .map(str::to_string);
                            let target_sid = res_sid.clone().unwrap_or_else(|| old_sid.clone());
                            invalidate_context_stats_cache();
                            crate::components::sidebar::invalidate_saved_sessions_cache();
                            if !old_sid.is_empty() {
                                app.history_loaded_sids.remove(&old_sid);
                            }
                            if !target_sid.is_empty() {
                                app.history_loaded_sids.remove(&target_sid);
                            }
                            if let Some(ref ps) = res_psid {
                                app.history_loaded_sids.remove(ps);
                            }
                            if let Some(b) = app.bridge.as_ref() {
                                if !target_sid.is_empty() {
                                    b.prune_stale_aliases_for_active(&target_sid, res_psid.as_deref());
                                    if let Ok(mut map) = b.last_history_refresh.lock() {
                                        map.remove(&old_sid);
                                        map.remove(&target_sid);
                                    }
                                }
                                let state_cmd = if !target_sid.is_empty() {
                                    json!({ "type": "get_connection_state", "activeSessionId": target_sid })
                                } else {
                                    json!({ "type": "get_connection_state" })
                                };
                                b.send_rpc_tracked("daemon.raw", state_cmd, Some("state.refresh".into()));
                                b.send_rpc_tracked("sessions.list", json!({}), Some("sessions.list.refresh".into()));
                            }
                            if let Some(nsid) = res_sid {
                                if nsid != old_sid {
                                    app.pending_focus_sid = Some(nsid.clone());
                                    app.active_session_id = Some(nsid.clone());
                                    let deadline = now_ms() + 8000;
                                    app.gui_deferred_session_focus.push((nsid, "focused".to_string(), deadline));
                                }
                            }
                            request_history_refresh(app, &target_sid);
                            request_context_card_stats(app, true);
                            push_toast(app, "Session forked", "info");
                        }
                    }
                    ("fork_entry", Err(e)) => {
                        push_toast(app, format!("Fork failed: {}", e), "error");
                    }
                    _ => {}
                }
                cx.notify();
            }
            WorkerEvent::SessionOpenDone { path, result } => {
                match result {
                    Ok(val) => {
                        let new_asid = val.get("activeSessionId").and_then(Value::as_str).map(str::to_string)
                            .or_else(|| val.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(str::to_string));
                        if let Some(asid) = new_asid {
                            app.active_session_id = Some(asid.clone());
                            app.pending_focus_sid = Some(asid.clone());
                            // Request this session's history explicitly so bridge_state's `history:` handler
                            // loads blocks and clears session_loading. Never clear ALL history flags.
                            app.history_loaded_sids.remove(&asid);
                            app.history_loaded_sids.remove(&path);
                            if let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                                ctrl.send_rpc_tracked("session.history", json!({ "sessionId": asid }), Some(format!("history:{}", asid)));
                                crate::bridge_state::request_stats_for_sid(app, &asid);
                                ctrl.send_rpc("session.watch", json!({ "sessionId": asid }));
                            }
                        }
                        if let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                            ctrl.send_rpc_tracked("sessions.list", json!({}), Some("sessions.list.refresh".into()));
                        }
                    }
                    Err(e) => {
                        // Retry once via tracked `sidebar.session.open` (bridge_state owns its success/failure UI)
                        // because a client-side `call_blocking` timeout does not cancel the daemon-side attach.
                        if let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                            ctrl.send_rpc_tracked(
                                "session.open",
                                json!({ "sessionPath": path, "setPrimary": false }),
                                Some("sidebar.session.open".to_string()),
                            );
                        }
                        push_toast(app, format!("Session open timed out, retrying in background: {}", e), "warning");
                    }
                }
                cx.notify();
            }
            WorkerEvent::GitCloneDone { target_dir, result } => {
                match result {
                    Ok(open_dir) => {
                        let dir = if open_dir.is_empty() { target_dir } else { open_dir };
                        push_toast(app, format!("Cloned to {}", dir), "info");
                        open_workspace_in_app(app, &dir, cx);
                    }
                    Err(e) => {
                        push_toast(app, format!("git clone failed: {}", e), "error");
                    }
                }
                cx.notify();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry point 1: per-frame action pump
// ---------------------------------------------------------------------------

pub fn tick_ui_orchestrator(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let pending_f: Vec<usize> = crate::split_interaction::PENDING_FOCUS_AGENT.with(|m| std::mem::take(&mut *m.borrow_mut()));
    for idx in pending_f {
        if idx < app.sessions.len() { app.open_session_in_main_pane(idx, cx); }
    }
    pump_worker_events(app, cx);
    if crate::components::subagent_runtime::tick_subagent_runtime(app) {
        cx.notify();
    }
    reconcile_pending_workspaces(app, cx);

    handle_context_card_actions(app, cx);

    let hb_open_now = app.heartbeat_panel_open;
    let hb_prev_open = HEARTBEAT_WAS_OPEN.with(|c| c.replace(hb_open_now));
    if hb_open_now && !hb_prev_open {
        start_heartbeat_refresh(app, true);
    } else if hb_open_now {
        let due = HEARTBEAT_LAST_REFRESH
            .with(|c| c.get())
            .map(|t| t.elapsed() >= Duration::from_secs(HEARTBEAT_AUTO_REFRESH_SECS))
            .unwrap_or(true);
        if due {
            start_heartbeat_refresh(app, false);
        }
    }

    handle_heartbeat_actions(app, cx);
    handle_workspace_actions(app, cx);
    handle_command_palette_actions(app, cx);
    handle_session_tree_actions(app, cx);
    handle_trace_actions(app, cx);
    handle_waterfall_actions(app, cx);

    ensure_palette_input_entity(cx);
    let pal_open = command_palette::command_palette_is_open();
    let pal_was_open = PALETTE_WAS_OPEN.with(|c| c.replace(pal_open));
    if pal_open && !pal_was_open {
        if PALETTE_INPUT.with(|s| s.borrow().is_some()) {
            // `clear_palette_input_via_window` clears AND focuses in a single deferred pass.
            PALETTE_PENDING_FOCUS.with(|c| c.set(false));
            clear_palette_input_via_window(cx);
        } else {
            PALETTE_PENDING_FOCUS.with(|c| c.set(true));
        }
    }

    if PALETTE_PENDING_FOCUS.with(|c| c.get()) && pal_open {
        if let Some(ent) = PALETTE_INPUT.with(|s| s.borrow().clone()) {
            PALETTE_PENDING_FOCUS.with(|c| c.set(false));
            command_palette::focus_command_palette_input(&ent, cx);
        }
    }

    let cc_open = context_card::context_card_is_open();
    let cc_was = CONTEXT_CARD_WAS_OPEN.with(|c| c.replace(cc_open));
    if cc_open {
        if !cc_was && session_tree_view::session_tree_view_is_open() {
            session_tree_view::set_session_tree_view_open(false);
        }
        request_context_card_stats(app, !cc_was);
    }
}

pub(crate) fn build_git_clone_args(url: &str) -> [&str; 3] {
    ["clone", "--", url]
}

fn ensure_palette_input_entity(cx: &mut Context<PrimeAgentApp>) {
    if PALETTE_INPUT.with(|s| s.borrow().is_some()) {
        return;
    }
    let view = cx.entity().downgrade();
    cx.defer(move |app_inner: &mut App| {
        if let Some(h) = app_inner.windows().into_iter().next() {
            let _ = h.update(app_inner, |_v, window, inner_app| {
                let existing = PALETTE_INPUT.with(|s| s.borrow().clone());
                if existing.is_none() {
                    let win_id = window.window_handle().window_id().as_u64();
                    let ent = inner_app.new(|c| {
                        InputState::new(window, c).placeholder("Search commands, sessions, models...")
                    });
                    PALETTE_INPUT.with(|s| *s.borrow_mut() = Some(ent));
                    PALETTE_INPUT_WINDOW_ID.with(|w| w.set(Some(win_id)));
                }
            });
        }
        let _ = view.update(app_inner, |_this, c| c.notify());
    });
}

fn clear_palette_input_via_window(cx: &mut Context<PrimeAgentApp>) {
    let Some(ent) = PALETTE_INPUT.with(|s| s.borrow().clone()) else { return };
    cx.defer(move |app_cx: &mut App| {
        if let Some(h) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
            let _ = h.update(app_cx, |_v, window, app_inner| {
                if command_palette::command_palette_is_open() {
                    ent.update(app_inner, |st, c| {
                        st.set_value(String::new(), window, c);
                        st.focus(window, c);
                    });
                }
            });
        }
    });
}

// ---------------------------------------------------------------------------
// Context card stats helpers (read-only real backend stats cache)
// ---------------------------------------------------------------------------

pub(crate) fn build_context_card_data_for_app(app: &PrimeAgentApp) -> ContextCardData {
    build_context_card_data(app)
}

pub(crate) fn invalidate_context_stats_cache() {
    CONTEXT_STATS_CACHE.with(|c| c.borrow_mut().clear());
    CONTEXT_STATS_REQ_AT.with(|c| c.borrow_mut().clear());
}

pub(crate) fn invalidate_context_stats_cache_for_sids(sids: &[&str]) {
    CONTEXT_STATS_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        for &sid in sids {
            if !sid.is_empty() {
                map.remove(sid);
            }
        }
    });
    CONTEXT_STATS_REQ_AT.with(|c| {
        let mut map = c.borrow_mut();
        for &sid in sids {
            if !sid.is_empty() {
                map.remove(sid);
            }
        }
    });
}

fn build_context_card_data(app: &PrimeAgentApp) -> ContextCardData {
    let focus_idx = app.focus_agent_idx.min(app.sessions.len().saturating_sub(1));
    let session = app.sessions.get(focus_idx);
    let active_sid = active_daemon_sid(app);
    let canonical_sid = crate::bridge_state::canonical_session_id(app, &active_sid);
    let cached_stats = cached_context_stats_for(&active_sid)
        .or_else(|| (canonical_sid != active_sid).then(|| cached_context_stats_for(&canonical_sid)).flatten());
    let empty = Value::Null;
    let stats_ref: &Value = cached_stats.as_ref().unwrap_or(&empty);

    let model_fallback = session.map(|s| s.model.clone()).filter(|m| !m.is_empty() && m != "...").unwrap_or_else(|| app.model_name.clone());
    let mut data = context_card::context_card_data_from_stats(
        stats_ref,
        session.map(|s| s.name.as_str()).unwrap_or(""),
        &model_fallback,
        session.map(|s| s.status == AgentStatus::Running).unwrap_or(false),
    );
    if data.context_window.is_none() {
        data.context_window = session.and_then(|s| s.ctx_window).or(app.context_window);
    }
    if data.context_percent.is_none() && data.context_tokens.is_some() {
        if let (Some(t), Some(w)) = (data.context_tokens, data.context_window.filter(|w| *w > 0)) {
            data.context_percent = Some((t as f32 / w as f32) * 100.0);
        }
    }
    if data.context_percent.is_none() && stats_ref.is_null() {
        data.context_percent = session.and_then(|s| s.ctx_percent.map(|p| p as f32));
    }
    if data.model_name.trim().is_empty() { data.model_name = app.model_name.clone(); }
    data
}

// ---------------------------------------------------------------------------
// Public entry point 2: modal overlays
// ---------------------------------------------------------------------------

pub fn any_overlay_open(app: &PrimeAgentApp) -> bool {
    app.settings_open
        || app.open_dropdown.is_some()
        || app.heartbeat_panel_open
        || command_palette::command_palette_is_open()
        || workspace_picker::is_workspace_picker_open()
        || session_tree_view::session_tree_view_is_open()
        || session_tree_view::session_fork_view_is_open()
        || context_card::context_card_is_open()
        || crate::components::rename_modal::rename_modal_is_open()
        || crate::components::session_manager_modal::is_session_manager_open()
        || crate::components::background_tasks_panel::is_background_tasks_panel_open()
        || crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some())
        || crate::components::verbosity_pill::is_verbosity_menu_open()
        || crate::components::model_selector::is_model_selector_open()
        || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
}

/// Check whether any modal overlay (or active chat search) is open using an already-borrowed
/// `PrimeAgentApp`. Safe to call inside `cx.listener` / `render` without double-leasing `MAIN_APP`.
pub fn any_modal_overlay_open_for_app(app: &PrimeAgentApp) -> bool {
    app.settings_open
        || app.heartbeat_panel_open
        || command_palette::command_palette_is_open()
        || workspace_picker::is_workspace_picker_open()
        || crate::components::rename_modal::rename_modal_is_open()
        || crate::components::session_manager_modal::is_session_manager_open()
        || crate::components::background_tasks_panel::is_background_tasks_panel_open()
        || session_tree_view::session_tree_view_is_open()
        || session_tree_view::session_fork_view_is_open()
        || crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some())
        || crate::components::chat_search::active_chat_search_leaf().is_some()
}

/// Check whether any modal overlay (or active chat search) is currently open from an `&App`
/// context (e.g. keystroke interceptors or deferred callbacks).
pub fn any_modal_overlay_open(cx: &gpui_kit::App) -> bool {
    if command_palette::command_palette_is_open()
        || workspace_picker::is_workspace_picker_open()
        || crate::components::rename_modal::rename_modal_is_open()
        || crate::components::session_manager_modal::is_session_manager_open()
        || crate::components::background_tasks_panel::is_background_tasks_panel_open()
        || session_tree_view::session_tree_view_is_open()
        || session_tree_view::session_fork_view_is_open()
        || crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some())
        || crate::components::chat_search::active_chat_search_leaf().is_some()
    {
        return true;
    }
    crate::MAIN_APP.with(|m| {
        m.borrow()
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(|e| {
                let app = e.read(cx);
                app.settings_open || app.heartbeat_panel_open
            })
            .unwrap_or(false)
    })
}

fn overlay_scrim(color: gpui_kit::Hsla, alpha: f32) -> gpui_kit::Hsla {
    let mut c = color;
    c.a = alpha;
    c
}

fn handle_orchestrator_esc_key(
    app: &mut PrimeAgentApp,
    ev: &KeyDownEvent,
    cx: &mut Context<PrimeAgentApp>,
) -> bool {
    if ev.keystroke.key.as_str() != "escape" {
        return false;
    }
    // Close overlays top-down so Esc never falls through to abort on modal close.
    if command_palette::command_palette_is_open() {
        command_palette::set_command_palette_open(false);
        cx.stop_propagation();
        cx.refresh_windows();
        return true;
    }
    if session_tree_view::session_tree_view_is_open() {
        session_tree_view::set_session_tree_view_open(false);
        cx.stop_propagation();
        cx.refresh_windows();
        return true;
    }
    if workspace_picker::is_workspace_picker_open() {
        workspace_picker::set_workspace_picker_open(false, cx);
        cx.stop_propagation();
        return true;
    }
    if context_card::context_card_is_open() {
        context_card::set_context_card_open(false);
        cx.stop_propagation();
        cx.refresh_windows();
        return true;
    }
    if app.heartbeat_panel_open {
        app.heartbeat_panel_open = false;
        cx.stop_propagation();
        cx.notify();
        return true;
    }
    false
}

pub fn render_ui_orchestrator_overlays(
    app: &mut PrimeAgentApp,
    cx: &mut Context<PrimeAgentApp>,
) -> Vec<AnyElement> {
    let p = app.theme().clone();
    let mut out: Vec<AnyElement> = Vec::new();

    if context_card::context_card_is_open() {
        let data = build_context_card_data(app);
        let card = context_card::render_context_card(&data, &p, cx);
        // Anchor card bottom-left 6px above the measured composer `3%` capsule.
        // `Anchor::BottomLeft` places the child's bottom-left corner at `position`.
        // Fallback for `/context` command-palette opens before any capsule prepaint
        // docks near the bottom-left of the window instead of floating mid-screen.
        let fallback_h = px(10_000.);
        let anchor_pos = context_card::context_card_anchor_point(
            context_card::ctx_pill_bounds(),
            fallback_h,
        );
        let (anchor_x, anchor_y) = (anchor_pos.x, anchor_pos.y);

        let backdrop = gpui_kit::anchored()
            .position_mode(gpui_kit::AnchoredPositionMode::Window)
            .anchor(gpui_kit::Anchor::TopLeft)
            .position(gpui_kit::point(px(0.), px(0.)))
            .child(
                div()
                    .id("orch-context-card-dismiss")
                    .occlude()
                    .w(px(20000.))
                    .h(px(20000.))
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_click(|_ev, _window, cx: &mut App| {
                        context_card::set_context_card_open(false);
                        cx.refresh_windows();
                    })
                    .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, _w, cx| {
                        if ev.keystroke.key.as_str() == "escape" {
                            context_card::set_context_card_open(false);
                            cx.stop_propagation();
                            cx.refresh_windows();
                        }
                    })),
            );

        let anchored_card = gpui_kit::anchored()
            .position_mode(gpui_kit::AnchoredPositionMode::Window)
            .anchor(gpui_kit::Anchor::BottomLeft)
            .position(gpui_kit::point(anchor_x, anchor_y))
            .snap_to_window_with_margin(px(6.))
            .child(
                div()
                    .id("orch-context-card-anchor")
                    .debug_selector(|| "orch-context-card-anchor".to_string())
                    .w(px(340.))
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_click(|_ev, _w, cx: &mut App| cx.stop_propagation())
                    .child(card),
            );

        let overlay_root = div()
            .w(px(0.))
            .h(px(0.))
            .child(backdrop)
            .child(anchored_card);

        out.push(
            gpui_kit::deferred(overlay_root)
                .with_priority(95)
                .into_any_element(),
        );
    }

    if app.heartbeat_panel_open {
        let items = app.heartbeat_items.clone();
        let loading = HEARTBEAT_REFRESHING.with(|f| f.get());
        let scrim = overlay_scrim(p.c(&p.bg_window), 0.55);
        let card = heartbeat_panel::render_heartbeat_panel(&items, loading, &p, cx);
        let modal = div()
            .id("orch-heartbeat-modal")
            .w(px(540.))
            .max_w(gpui_kit::relative(0.92))
            .max_h(gpui_kit::relative(0.86))
            .flex()
            .flex_col()
            .bg(p.c(&p.bg_card))
            .rounded(px(10.))
            .border_1()
            .border_color(p.c(&p.border_strong))
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
            .on_click(|_ev, _w, cx: &mut App| cx.stop_propagation())
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    this.heartbeat_panel_open = false;
                    cx.stop_propagation();
                    cx.notify();
                    crate::components::composer::request_composer_focus(cx);
                }
            }))
            .child(card);

        out.push(
            gpui_kit::deferred(
                div()
                    .id("orch-heartbeat-scrim")
                    .occlude()
                    .absolute()
                    .left(px(0.))
                    .top(px(0.))
                    .size_full()
                    .bg(scrim)
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_scroll(|_ev, _w, cx: &mut App| cx.stop_propagation())
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.heartbeat_panel_open = false;
                        cx.stop_propagation();
                        cx.notify();
                        crate::components::composer::request_composer_focus(cx);
                    }))
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                        if ev.keystroke.key.as_str() == "escape" {
                            this.heartbeat_panel_open = false;
                            cx.stop_propagation();
                            cx.notify();
                            crate::components::composer::request_composer_focus(cx);
                        }
                    }))
                    .child(modal),
            )
            .with_priority(105)
            .into_any_element(),
        );
    }

    if workspace_picker::is_workspace_picker_open() {
        let state = workspace_picker::WorkspacePickerState {
            tab: crate::components::workspace_picker::current_workspace_picker_tab(),
            path_input: None,
        };
        let recent = load_recent_workspaces();
        // `render_workspace_picker` already renders its own deferred modal backdrop and close handling.
        out.push(workspace_picker::render_workspace_picker(&state, &recent, &p, cx));
    }

    if command_palette::command_palette_is_open() {
        ensure_palette_input_entity(cx);
        if let Some(input_ent) = PALETTE_INPUT.with(|s| s.borrow().clone()) {
            let recent = load_recent_workspaces();
            let items = command_palette::builtin_palette_items(app, &recent);
            let selected = command_palette::palette_selected_index();
            // `render_command_palette` renders its own deferred modal backdrop at top-center.
            out.push(command_palette::render_command_palette(
                &input_ent,
                &items,
                selected,
                &p,
                cx,
            ));
        }
    }

    if session_tree_view::session_tree_view_is_open() || session_tree_view::session_fork_view_is_open() {
        // `render_session_tree_view` renders its own deferred modal backdrop and Escape handler.
        out.push(session_tree_view::render_session_tree_view(
            app.session_tree_json.as_ref(),
            app.session_tree_loading,
            0,
            &p,
            cx,
        ));
    }

    out
}

// ---------------------------------------------------------------------------
// Public entry point 3: TUI keybindings
// ---------------------------------------------------------------------------

pub fn handle_tui_keybindings(
    app: &mut PrimeAgentApp,
    ev: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<PrimeAgentApp>,
) -> bool {
    let ks = &ev.keystroke;
    let key = ks.key.as_str();
    let ctrl = ks.modifiers.secondary(cx);
    let shift = ks.modifiers.shift;
    let alt = ks.modifiers.alt;

    // Esc handling for our overlays runs first and stops propagation before app.rs fallback.
    if key == "escape" && !ks.modifiers.control && !ks.modifiers.platform && !shift && !alt {
        if app.escape_pane_dock(cx) {
            cx.stop_propagation();
            cx.notify();
            return true;
        }
        if handle_orchestrator_esc_key(app, ev, cx) {
            return true;
        }
        if any_overlay_open(app) {
            // Let main program's handle_escape_real deal with settings, dropdowns, etc.
            return false;
        }

        let now = now_ms();
        let last = LAST_ESC_MS.with(|c| c.get());
        if last != 0 && now.saturating_sub(last) < ESC_DOUBLE_WINDOW_MS {
            LAST_ESC_MS.with(|c| c.set(0));
            open_session_tree_real(app, false);
            cx.stop_propagation();
            cx.notify();
            return true;
        }

        LAST_ESC_MS.with(|c| c.set(now));
        // Single Esc with nothing open: interrupt streaming agent if focused session is running.
        let is_running = app
            .sessions
            .get(app.focus_agent_idx)
            .map(|s| s.status == AgentStatus::Running)
            .unwrap_or(false);
        if is_running {
            app.abort_current(cx);
            cx.stop_propagation();
            return true;
        }
        // Otherwise return false so main program can run its composer clear logic if any.
        return false;
    }

    // Non-Esc keys reset the double-Esc timer so a stray key between presses doesn't trigger `/tree`.
    LAST_ESC_MS.with(|c| c.set(0));

    // Ctrl+Shift+P: toggle global command palette (must work even over other non-palette modals or desktop).
    if ctrl && shift && key.eq_ignore_ascii_case("p") {
        command_palette::toggle_command_palette(cx);
        if command_palette::command_palette_is_open() {
            ensure_palette_input_in_window(window, cx);
            if let Some(ent) = PALETTE_INPUT.with(|s| s.borrow().clone()) {
                ent.update(cx, |st, c| {
                    st.set_value(String::new(), window, c);
                    st.focus(window, c);
                });
                PALETTE_WAS_OPEN.with(|c| c.set(true));
                PALETTE_PENDING_FOCUS.with(|c| c.set(false));
            }
        } else {
            PALETTE_WAS_OPEN.with(|c| c.set(false));
        }
        cx.stop_propagation();
        cx.notify();
        return true;
    }

    // Ctrl+Shift+W: close focused pane without conflicting with editor Ctrl+W word deletion.
    if ctrl && shift && !alt && key.eq_ignore_ascii_case("w") {
        app.close_focus_pane_real(cx);
        cx.stop_propagation();
        cx.notify();
        return true;
    }

    // Cmd/Ctrl+L toggles the model selector even while it is open, without intercepting modal overlays.
    if ctrl && !shift && !alt && key.eq_ignore_ascii_case("l") {
        if try_dispatch_named_ui_action(app, "model_dropdown", cx) {
            cx.stop_propagation();
            return true;
        }
        return false;
    }

    // Remaining bindings should not fire while a modal overlay is open (palette handled above).
    if any_overlay_open(app) {
        return false;
    }

    if ctrl && !shift && !alt {
        match key.to_ascii_lowercase().as_str() {
            "n" => {
                let cwd = app.sessions.get(app.focus_agent_idx).map(|s| s.cwd.clone()).unwrap_or_default();
                app.create_real_session(cwd, cx);
                cx.stop_propagation();
                return true;
            },
            "o" => {
                app.verbosity = app.verbosity.next();
                cx.stop_propagation();
                cx.notify();
                return true;
            }
            "r" => {
                app.heartbeat_panel_open = !app.heartbeat_panel_open;
                if app.heartbeat_panel_open {
                    start_heartbeat_refresh(app, true);
                }
                cx.stop_propagation();
                cx.notify();
                return true;
            }
            _ => {}
        }
    }

    false
}

/// Optional hook for `lib.rs` global key bindings (`actions!`) so shortcuts that
/// `TextareaState` would otherwise swallow (Ctrl+O, Ctrl+R, Ctrl+L, Ctrl+Shift+P,
/// Ctrl+Shift+W) still fire through GPUI's action dispatch.
/// Dispatch a named global UI action, returning `true` if handled or `false` if declined
/// (e.g. because another overlay is open, so the caller can `cx.propagate()` to local handlers
/// such as Session Tree's `Cmd/Ctrl+L`).
pub fn try_dispatch_named_ui_action(
    app: &mut PrimeAgentApp,
    action_name: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> bool {
    match action_name {
        "verbosity" => {
            if !any_overlay_open(app) {
                app.verbosity = app.verbosity.next();
            } else {
                return false;
            }
        }
        "heartbeat" => {
            if app.heartbeat_panel_open {
                app.heartbeat_panel_open = false;
                crate::components::composer::request_composer_focus(cx);
            } else if !any_overlay_open(app) {
                app.heartbeat_panel_open = true;
                start_heartbeat_refresh(app, true);
            } else {
                return false;
            }
        }
        "model_dropdown" => {
            if !any_modal_overlay_open_for_app(app)
                && (crate::components::model_selector::is_model_selector_open()
                    || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
                    || app.open_dropdown.as_deref() == Some("composer-model"))
            {
                crate::components::composer::close_model_dropdown_state();
                if app.open_dropdown.as_deref() == Some("composer-model") {
                    app.open_dropdown = None;
                }
                cx.notify();
            } else if !any_overlay_open(app) {
                if !open_model_dropdown_real(app, cx) {
                    return false;
                }
            } else {
                return false;
            }
        }
        "palette" => {
            command_palette::toggle_command_palette(cx);
            if command_palette::command_palette_is_open() {
                clear_palette_input_via_window(cx);
            } else {
                crate::components::composer::request_composer_focus(cx);
            }
        }
        "close_pane" => {
            if !any_overlay_open(app) {
                app.close_focus_pane_real(cx);
            } else {
                return false;
            }
        }
        _ => return false,
    }
    cx.notify();
    true
}

pub fn dispatch_named_ui_action(
    app: &mut PrimeAgentApp,
    action_name: &str,
    cx: &mut Context<PrimeAgentApp>,
) {
    let _ = try_dispatch_named_ui_action(app, action_name, cx);
}

/// Clear window-bound input entity caches when the last window closes (macOS reopen safety).
pub fn clear_window_input_caches() {
    PALETTE_INPUT.with(|s| *s.borrow_mut() = None);
    PALETTE_INPUT_WINDOW_ID.with(|w| w.set(None));
    PALETTE_WAS_OPEN.with(|f| f.set(false));
    PALETTE_PENDING_FOCUS.with(|f| f.set(false));
}

pub fn ensure_palette_input_in_window(window: &mut Window, cx: &mut Context<PrimeAgentApp>) {
    let win_id = window.window_handle().window_id().as_u64();
    let matches_window = PALETTE_INPUT_WINDOW_ID.with(|w| w.get() == Some(win_id));
    if matches_window && PALETTE_INPUT.with(|s| s.borrow().is_some()) {
        return;
    }
    let ent = cx.new(|cx| InputState::new(window, cx).placeholder("Search commands, sessions, models..."));
    PALETTE_INPUT.with(|s| *s.borrow_mut() = Some(ent));
    PALETTE_INPUT_WINDOW_ID.with(|w| w.set(Some(win_id)));
}

#[cfg(test)]
mod git_clone_args_unit_tests {
    use super::*;

    #[test]
    fn git_clone_args_always_separates_url_with_double_dash() {
        let injected = "--upload-pack=touch /tmp/pwned";
        let args = build_git_clone_args(injected);
        assert_eq!(args, ["clone", "--", injected]);
        assert_eq!(build_git_clone_args("https://github.com/org/repo.git"), [
            "clone",
            "--",
            "https://github.com/org/repo.git"
        ]);
    }
}
