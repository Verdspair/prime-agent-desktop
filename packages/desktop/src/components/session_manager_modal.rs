//! Session details, rename, and safe-delete modal with optimistic management actions.
//!
//! State lives in module-local `thread_local` storage so the sidebar can open the modal
//! without adding fields to `PrimeAgentApp`. All inputs are created inside
//! `render_session_manager_modal` using the active `Window` reference (never via
//! `cx.windows()` inside click callbacks, which is empty during dispatch).

use std::cell::{Cell, RefCell};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::Sizable;
use gpui_kit::{
    deferred, div, prelude::*, px, relative, AnyElement,
    ClickEvent, Context, Entity, FocusHandle, FontWeight, MouseButton, SharedString, WeakEntity, Window,
};
use serde_json::{json, Value};

use crate::icons::icon;
use crate::state::PrimeAgentApp;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionTargetInfo {
    pub session_path: Option<String>,
    pub session_id: Option<String>,
    pub name: String,
    pub cwd: String,
    pub model: String,
    pub daemon_label: Option<String>,
    pub is_active: bool,
    pub preview_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionManagerOpenMode {
    Details,
    Rename,
    ConfirmDelete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionManagerView {
    StatsLoading,
    Details,
    Rename,
    ConfirmDelete,
}

impl SessionManagerView {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StatsLoading => "StatsLoading",
            Self::Details => "Details",
            Self::Rename => "Rename",
            Self::ConfirmDelete => "ConfirmDelete",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionMgmtAction {
    DeleteSaved { session_path: String },
    Rename { session_path: Option<String>, session_id: Option<String>, name: String },
    Export { session_path: String, format: String },
    ExportBundlePrompt { session_path: String, suggested_name: Option<String> },
    ExportToPath {
        session_path: String,
        format: String,
        output_path: Option<String>,
        daemon_socket: Option<String>,
    },
    ImportPrompt,
    Import {
        input_path: String,
        cwd_override: Option<String>,
        include_kernel_state: bool,
        daemon_socket: Option<String>,
    },
    RefreshStats { session_path: Option<String>, session_id: Option<String> },
}

#[derive(Clone, Debug, Default)]
pub struct SessionStatsDetail {
    pub session_file: Option<String>,
    pub session_name: Option<String>,
    pub cwd: Option<String>,
    pub created: Option<String>,
    pub modified: Option<String>,
    pub message_count: Option<u64>,
    pub user_messages: Option<u64>,
    pub assistant_messages: Option<u64>,
    pub tool_calls: Option<u64>,
    pub cost: Option<f64>,
    pub tokens_input: Option<u64>,
    pub tokens_output: Option<u64>,
    pub tokens_total: Option<u64>,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub parent_session_path: Option<String>,
    pub is_active: Option<bool>,
    pub is_streaming: Option<bool>,
    pub daemon_socket: Option<String>,
    pub daemon_label: Option<String>,
}

impl SessionStatsDetail {
    pub fn from_json(v: &Value) -> Self {
        let root = v.get("stats").filter(|s| s.is_object()).unwrap_or(v);
        let s = |keys: &[&str]| -> Option<String> {
            for k in keys {
                if let Some(val) = root.get(*k).and_then(Value::as_str) {
                    if !val.trim().is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
            None
        };
        let u = |keys: &[&str]| -> Option<u64> {
            for k in keys {
                if let Some(val) = root.get(*k).and_then(Value::as_u64) {
                    return Some(val);
                }
            }
            None
        };
        let tokens = root.get("tokens").unwrap_or(&Value::Null);
        Self {
            session_file: s(&["sessionFile"]),
            session_name: s(&["sessionName"]),
            cwd: s(&["cwd"]),
            created: s(&["created"]).map(|t| format_timestamp_ms_or_iso(&t)),
            modified: s(&["modified"]).map(|t| format_timestamp_ms_or_iso(&t)),
            message_count: u(&["messageCount"]),
            user_messages: u(&["userMessages"]),
            assistant_messages: u(&["assistantMessages"]),
            tool_calls: u(&["toolCalls"]),
            cost: root.get("cost").and_then(Value::as_f64),
            tokens_input: tokens.get("input").and_then(Value::as_u64),
            tokens_output: tokens.get("output").and_then(Value::as_u64),
            tokens_total: tokens.get("total").and_then(Value::as_u64),
            model: s(&["model"]),
            thinking_level: s(&["thinkingLevel"]),
            parent_session_path: s(&["parentSessionPath"]),
            is_active: root.get("isActive").and_then(Value::as_bool),
            is_streaming: root.get("isStreaming").and_then(Value::as_bool),
            daemon_socket: s(&["daemonSocket"]),
            daemon_label: s(&["daemonLabel"]),
        }
    }
}

fn format_timestamp_ms_or_iso(raw: &str) -> String {
    if let Ok(ms) = raw.parse::<i64>() {
        if ms > 10_000_000_000 {
            return format_epoch_secs_utc(ms / 1000);
        }
    }
    if raw.ends_with('Z') || raw.contains('T') {
        raw.replace('T', " ").trim_end_matches('Z').chars().take(19).collect()
    } else {
        raw.to_string()
    }
}

fn format_epoch_secs_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", year, m, d, hh, mm)
}

#[derive(Clone)]
struct ModalState {
    target: SessionTargetInfo,
    view: SessionManagerView,
    stats: Option<SessionStatsDetail>,
    error: Option<String>,
    delete_typed: String,
}

impl ModalState {
    fn new(target: SessionTargetInfo, mode: &SessionManagerOpenMode) -> Self {
        let view = match mode {
            SessionManagerOpenMode::Details => SessionManagerView::StatsLoading,
            SessionManagerOpenMode::Rename => SessionManagerView::Rename,
            SessionManagerOpenMode::ConfirmDelete => SessionManagerView::ConfirmDelete,
        };
        Self {
            target,
            view,
            stats: None,
            error: None,
            delete_typed: String::new(),
        }
    }
}

thread_local! {
    static MODAL_STATE: RefCell<Option<ModalState>> = const { RefCell::new(None) };
    static MODAL_ACTIONS: RefCell<Vec<SessionMgmtAction>> = const { RefCell::new(Vec::new()) };
    static RENAME_INPUT_ENT: RefCell<Option<WeakEntity<InputState>>> = const { RefCell::new(None) };
    static DELETE_INPUT_ENT: RefCell<Option<WeakEntity<InputState>>> = const { RefCell::new(None) };
    static RENAME_SYNC_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
    static MODAL_FOCUS: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static FOCUS_SYNC_VIEW: RefCell<Option<(String, SessionManagerView)>> = const { RefCell::new(None) };
    static RENAME_SUB_ENT_ID: Cell<Option<gpui_kit::EntityId>> = const { Cell::new(None) };
    static DELETE_SUB_ENT_ID: Cell<Option<gpui_kit::EntityId>> = const { Cell::new(None) };
    static PENDING_STATS_REQ: RefCell<Option<(Option<String>, Option<String>)>> = const { RefCell::new(None) };
    static NOTIFY_MAIN_FN: RefCell<Option<Box<dyn Fn(&mut gpui_kit::App)>>> = const { RefCell::new(None) };
    /// Optimistic selected key (e.g. saved session path) shown by sidebar before wake RPC completes.
    static OPTIMISTIC_SIDEBAR_SELECTED: RefCell<Option<String>> = const { RefCell::new(None) };
    static OPTIMISTIC_SWITCH_AGENT: Cell<Option<usize>> = const { Cell::new(None) };
    static SESSION_MGMT_LOCAL_REVISION: Cell<u64> = const { Cell::new(0) };
    static DELETED_ROW_BACKUP: RefCell<Option<(String, Value)>> = const { RefCell::new(None) };
    static LAST_PALETTE_BRIDGE: RefCell<Option<(crate::theme::ThemePalette, Option<std::sync::Weak<crate::bridge_state::BridgeController>>)>> = const { RefCell::new(None) };
    static NAME_COPIED_AT: RefCell<Option<(&'static str, std::time::Instant)>> = const { RefCell::new(None) };
    /// Per-session-path daemon socket hints captured when exporting from the Session Manager modal.
    static PENDING_EXPORT_DAEMON_SOCKETS: RefCell<std::collections::HashMap<String, String>> = RefCell::new(std::collections::HashMap::new());
}

fn note_pending_export_daemon_socket(session_path: &str, daemon_socket: Option<&str>) {
    let key = crate::components::subagent_runtime::normalize_session_path_key(session_path);
    if key.is_empty() {
        return;
    }
    PENDING_EXPORT_DAEMON_SOCKETS.with(|m| {
        let mut map = m.borrow_mut();
        match daemon_socket.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sock) => {
                if map.len() > 64 {
                    map.clear();
                }
                map.insert(key, sock.to_string());
            }
            None => {
                map.remove(&key);
            }
        }
    });
}

fn take_pending_export_daemon_socket(session_path: &str) -> Option<String> {
    let key = crate::components::subagent_runtime::normalize_session_path_key(session_path);
    if key.is_empty() {
        return None;
    }
    PENDING_EXPORT_DAEMON_SOCKETS.with(|m| m.borrow_mut().remove(&key))
}

const SM_MODAL_LEAF_ID: &str = "modal:session-manager";
const SM_TARGET_NAME_BLOCK_KEY: &str = "modal:session-manager:target-name";
const SM_CONFIRM_NAME_BLOCK_KEY: &str = "modal:session-manager:confirm-name";

fn is_name_recently_copied(btn_key: &'static str) -> bool {
    NAME_COPIED_AT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|(k, t)| *k == btn_key && t.elapsed() < std::time::Duration::from_millis(1500))
            .unwrap_or(false)
    })
}

fn copy_session_name_action(
    btn_key: &'static str,
    name: String,
    refocus_input: Option<Entity<InputState>>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(name));
    NAME_COPIED_AT.with(|c| *c.borrow_mut() = Some((btn_key, std::time::Instant::now())));
    crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
    if let Some(ent) = refocus_input {
        ent.update(cx, |st, app_cx| st.focus(window, app_cx));
    }
    cx.spawn(async move |async_cx: &mut gpui_kit::AsyncApp| {
        async_cx
            .background_executor()
            .timer(std::time::Duration::from_millis(1550))
            .await;
        async_cx.update(|app_cx: &mut gpui_kit::App| {
            let mut changed = false;
            NAME_COPIED_AT.with(|c| {
                let mut g = c.borrow_mut();
                if let Some((k, t)) = *g {
                    if k == btn_key && t.elapsed() >= std::time::Duration::from_millis(1500) {
                        *g = None;
                        changed = true;
                    }
                }
            });
            if changed {
                app_cx.refresh_windows();
            }
        });
    })
    .detach();
    notify_ui(cx);
}

fn make_selectable_session_name(
    name: &str,
    block_key: &str,
    sel_bg: gpui_kit::Hsla,
    modal_fh: FocusHandle,
) -> crate::components::chat_interaction::SelectableText {
    let display = if name.is_empty() { " " } else { name };
    crate::components::chat_interaction::SelectableText::new(
        display,
        block_key,
        SM_MODAL_LEAF_ID,
        0,
        None,
        sel_bg,
        Vec::new(),
    )
    .with_logical_text(name)
    .with_group_key(block_key.to_string())
    .with_segment_id(format!("seg:{}", block_key), 0)
    .with_plain_menu(true)
    .with_focus_on_select(modal_fh)
}

fn bump_local_revision() {
    SESSION_MGMT_LOCAL_REVISION.with(|r| r.set(r.get().wrapping_add(1)));
}

/// Optional notifier for hosts that mount the modal from root `app.rs` render.
#[allow(dead_code)]
pub fn set_session_manager_notifier<F>(f: F)
where
    F: Fn(&mut gpui_kit::App) + 'static,
{
    NOTIFY_MAIN_FN.with(|n| *n.borrow_mut() = Some(Box::new(f)));
}

fn notify_ui(cx: &mut gpui_kit::App) {
    bump_local_revision();
    NOTIFY_MAIN_FN.with(|n| {
        if let Some(f) = n.borrow().as_ref() {
            f(cx);
        }
    });
    // Do NOT borrow/update MAIN_APP entity here: open_session_manager may be called from a sidebar
    // click listener that is already leasing `PrimeAgentApp` (double-lease panic). Redraw via window refresh.
    cx.refresh_windows();
}


/// Public helper for sidebar menu actions (e.g. direct Export) to enqueue a background action.
pub fn push_session_mgmt_action(action: SessionMgmtAction, cx: &mut gpui_kit::App) {
    MODAL_ACTIONS.with(|q| q.borrow_mut().push(action));
    notify_ui(cx);
}

fn enqueue_action(action: SessionMgmtAction, cx: &mut gpui_kit::App) {
    let _ = cx;
    MODAL_ACTIONS.with(|q| q.borrow_mut().push(action));
}

/// Open the modal and immediately queue an async `session.stats_detail` request.
/// Never blocks; the dialog renders `StatsLoading` until `handle_session_stats_detail` runs.
pub fn open_session_manager(
    session_info: SessionTargetInfo,
    mode: SessionManagerOpenMode,
    cx: &mut gpui_kit::App,
) {
    let should_fetch = !matches!(mode, SessionManagerOpenMode::Rename);
    let key = (session_info.session_path.clone(), session_info.session_id.clone());
    MODAL_STATE.with(|s| *s.borrow_mut() = Some(ModalState::new(session_info, &mode)));
    reset_input_handles();
    RENAME_SYNC_KEY.with(|k| *k.borrow_mut() = None);
    FOCUS_SYNC_VIEW.with(|k| *k.borrow_mut() = None);
    NAME_COPIED_AT.with(|c| *c.borrow_mut() = None);
    crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
    PENDING_STATS_REQ.with(|r| *r.borrow_mut() = if should_fetch { Some(key) } else { None });
    notify_ui(cx);
}

fn reset_input_handles() {
    RENAME_INPUT_ENT.with(|h| *h.borrow_mut() = None);
    DELETE_INPUT_ENT.with(|h| *h.borrow_mut() = None);
}

#[allow(dead_code)]
pub fn is_session_manager_open() -> bool {
    MODAL_STATE.with(|s| s.borrow().is_some())
}

pub fn close_session_manager(cx: &mut gpui_kit::App) {
    if MODAL_STATE.with(|s| s.borrow_mut().take()).is_some() {
        PENDING_STATS_REQ.with(|r| *r.borrow_mut() = None);
        reset_input_handles();
        RENAME_SYNC_KEY.with(|k| *k.borrow_mut() = None);
        FOCUS_SYNC_VIEW.with(|k| *k.borrow_mut() = None);
        NAME_COPIED_AT.with(|c| *c.borrow_mut() = None);
        crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
        notify_ui(cx);
    }
}

pub fn drain_session_mgmt_actions() -> Vec<SessionMgmtAction> {
    MODAL_ACTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

pub fn take_pending_stats_detail_request() -> Option<(Option<String>, Option<String>)> {
    PENDING_STATS_REQ.with(|r| r.borrow_mut().take())
}

pub fn session_manager_view_for_test() -> Option<SessionManagerView> {
    MODAL_STATE.with(|s| s.borrow().as_ref().map(|m| m.view))
}

#[allow(dead_code)]
pub fn session_manager_error_for_test() -> Option<String> {
    MODAL_STATE.with(|s| s.borrow().as_ref().and_then(|m| m.error.clone()))
}

#[allow(dead_code)]
pub fn session_manager_target_for_test() -> Option<SessionTargetInfo> {
    MODAL_STATE.with(|s| s.borrow().as_ref().map(|m| m.target.clone()))
}

/// Apply the async `session.stats_detail` RPC result to the open modal (non-blocking).
pub fn handle_session_stats_detail(
    _app: &mut PrimeAgentApp,
    session_path: &str,
    ok: bool,
    result: &Value,
    error: Option<&str>,
) {
    apply_session_stats_detail(session_path, ok, result, error);
}

pub fn apply_session_stats_detail(session_path: &str, ok: bool, result: &Value, error: Option<&str>) {
    let mut touched = false;
    MODAL_STATE.with(|s| {
        let mut guard = s.borrow_mut();
        let Some(m) = guard.as_mut() else { return; };
        let matches_path = m.target.session_path.as_deref().map(|p| p == session_path).unwrap_or(false)
            || result.get("sessionFile").and_then(Value::as_str) == Some(session_path)
            || session_path.is_empty();
        if !matches_path {
            return;
        }
        touched = true;
        if ok {
            let detail = SessionStatsDetail::from_json(result);
            if let Some(sp) = &detail.session_file {
                if m.target.session_path.is_none() {
                    m.target.session_path = Some(sp.clone());
                }
            }
            if let Some(sn) = &detail.session_name {
                if !sn.trim().is_empty() {
                    m.target.name = sn.clone();
                }
            }
            if let Some(cwd) = &detail.cwd {
                m.target.cwd = cwd.clone();
            }
            if let Some(model) = &detail.model {
                m.target.model = model.clone();
            }
            if let Some(dl) = &detail.daemon_label {
                m.target.daemon_label = Some(dl.clone());
            }
            if let Some(act) = detail.is_active {
                m.target.is_active = act;
            }
            m.stats = Some(detail);
            m.error = None;
            if matches!(m.view, SessionManagerView::StatsLoading) {
                m.view = SessionManagerView::Details;
            }
        } else {
            m.error = Some(error.unwrap_or("Failed to load session statistics").to_string());
            m.view = SessionManagerView::Details;
        }
    });
    if touched {
        bump_local_revision();
        // Host bridge pump calls `cx.notify()` on bridge events; no nested entity borrow needed here.
    }
}

pub fn optimistic_sidebar_selected_for_test() -> Option<String> {
    OPTIMISTIC_SIDEBAR_SELECTED.with(|s| s.borrow().clone())
}

pub fn set_optimistic_sidebar_selected(key: Option<String>) {
    OPTIMISTIC_SIDEBAR_SELECTED.with(|s| *s.borrow_mut() = key);
}

#[allow(dead_code)]
pub fn consume_optimistic_switch() -> Option<usize> {
    OPTIMISTIC_SWITCH_AGENT.with(|c| c.take())
}

pub fn set_optimistic_switch_agent(idx: Option<usize>) {
    OPTIMISTIC_SWITCH_AGENT.with(|c| c.set(idx));
}

fn format_num(v: Option<u64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string())
}

fn format_cost(c: Option<f64>) -> String {
    c.map(|v| format!("${:.4}", v)).unwrap_or_else(|| "-".to_string())
}

fn submit_rename_with_value(val: String, cx: &mut gpui_kit::App) {
    let name = val.trim().to_string();
    if name.is_empty() {
        MODAL_STATE.with(|s| {
            if let Some(m) = s.borrow_mut().as_mut() {
                m.error = Some("Session name cannot be empty".into());
            }
        });
        notify_ui(cx);
        return;
    }
    let Some(target) = MODAL_STATE.with(|s| s.borrow().as_ref().map(|m| m.target.clone())) else {
        return;
    };
    MODAL_ACTIONS.with(|q| q.borrow_mut().push(SessionMgmtAction::Rename {
        session_path: target.session_path,
        session_id: target.session_id,
        name,
    }));
    MODAL_STATE.with(|s| *s.borrow_mut() = None);
    PENDING_STATS_REQ.with(|r| *r.borrow_mut() = None);
    RENAME_SYNC_KEY.with(|k| *k.borrow_mut() = None);
    FOCUS_SYNC_VIEW.with(|k| *k.borrow_mut() = None);
    notify_ui(cx);
}

fn can_confirm_delete(m: &ModalState) -> bool {
    let expected = if m.target.name.trim().is_empty() {
        m.target.session_path.as_deref().unwrap_or("").trim().to_string()
    } else {
        m.target.name.trim().to_string()
    };
    !expected.is_empty() && !m.delete_typed.trim().is_empty() && m.delete_typed.trim() == expected
}

fn submit_delete_confirmed(typed_now: Option<String>, cx: &mut gpui_kit::App) {
    let Some(mut m) = MODAL_STATE.with(|s| s.borrow().clone()) else { return };
    if let Some(t) = typed_now {
        m.delete_typed = t.clone();
        MODAL_STATE.with(|s| {
            if let Some(cur) = s.borrow_mut().as_mut() {
                cur.delete_typed = t;
            }
        });
    }
    if !can_confirm_delete(&m) {
        return;
    }
    let Some(path) = m.target.session_path.clone().filter(|p| !p.trim().is_empty()) else {
        MODAL_STATE.with(|s| {
            if let Some(cur) = s.borrow_mut().as_mut() {
                cur.error = Some("Cannot delete: session file path is unknown".into());
            }
        });
        notify_ui(cx);
        return;
    };
    MODAL_STATE.with(|s| *s.borrow_mut() = None);
    PENDING_STATS_REQ.with(|r| *r.borrow_mut() = None);
    RENAME_SYNC_KEY.with(|k| *k.borrow_mut() = None);
    FOCUS_SYNC_VIEW.with(|k| *k.borrow_mut() = None);
    NAME_COPIED_AT.with(|c| *c.borrow_mut() = None);
    crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
    MODAL_ACTIONS.with(|q| q.borrow_mut().push(SessionMgmtAction::DeleteSaved { session_path: path }));
    notify_ui(cx);
}

fn ensure_inputs_with_window(window: &mut Window, cx: &mut gpui_kit::App) -> (Entity<InputState>, Entity<InputState>) {
    let rename_ent = RENAME_INPUT_ENT
        .with(|h| h.borrow().as_ref().and_then(|w| w.upgrade()))
        .unwrap_or_else(|| {
            let initial = MODAL_STATE
                .with(|s| s.borrow().as_ref().map(|m| m.target.name.clone()).unwrap_or_default());
            let ent = cx.new(|cx| InputState::new(window, cx).placeholder(crate::i18n::tr("rename.session_placeholder")));
            ent.update(cx, |st, cx| st.set_value(initial, window, cx));
            ent
        });

    let delete_ent = DELETE_INPUT_ENT
        .with(|h| h.borrow().as_ref().and_then(|w| w.upgrade()))
        .unwrap_or_else(|| {
            cx.new(|cx| InputState::new(window, cx).placeholder("Type session name to confirm..."))
        });

    let r_id = rename_ent.entity_id();
    if RENAME_SUB_ENT_ID.with(|c| c.get()) != Some(r_id) {
        let weak = rename_ent.downgrade();
        RENAME_INPUT_ENT.with(|h| *h.borrow_mut() = Some(weak));
        RENAME_SUB_ENT_ID.with(|c| c.set(Some(r_id)));
        cx.subscribe(&rename_ent, |emitter, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::PressEnter { .. })
                && matches!(session_manager_view_for_test(), Some(SessionManagerView::Rename))
            {
                let val = emitter.read(cx).value().to_string();
                submit_rename_with_value(val, cx);
            }
        })
        .detach();
    }
    let d_id = delete_ent.entity_id();
    if DELETE_SUB_ENT_ID.with(|c| c.get()) != Some(d_id) {
        let weak = delete_ent.downgrade();
        DELETE_INPUT_ENT.with(|h| *h.borrow_mut() = Some(weak));
        DELETE_SUB_ENT_ID.with(|c| c.set(Some(d_id)));
        cx.subscribe(&delete_ent, |emitter, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
                let val = emitter.read(cx).value().to_string();
                MODAL_STATE.with(|s| {
                    if let Some(m) = s.borrow_mut().as_mut() {
                        m.delete_typed = val;
                    }
                });
                cx.refresh_windows();
            } else if matches!(ev, InputEvent::PressEnter { .. })
                && matches!(session_manager_view_for_test(), Some(SessionManagerView::ConfirmDelete))
            {
                let val = emitter.read(cx).value().to_string();
                submit_delete_confirmed(Some(val), cx);
            }
        })
        .detach();
    }

    (rename_ent, delete_ent)
}

#[allow(dead_code)]
pub fn set_session_manager_palette(p: crate::theme::ThemePalette, bridge: Option<std::sync::Arc<crate::bridge_state::BridgeController>>) {
    let weak = bridge.as_ref().map(std::sync::Arc::downgrade);
    LAST_PALETTE_BRIDGE.with(|r| *r.borrow_mut() = Some((p, weak)));
}

/// Drop cached palette/bridge handle and window-bound modal inputs when the last window closes
/// (e.g. macOS close-last-window + Dock reopen), so a closing window's `BridgeController` never
/// lingers until the reopened window renders.
pub(crate) fn clear_palette_bridge_for_reopen() {
    LAST_PALETTE_BRIDGE.with(|r| *r.borrow_mut() = None);
    RENAME_INPUT_ENT.with(|r| *r.borrow_mut() = None);
    DELETE_INPUT_ENT.with(|r| *r.borrow_mut() = None);
    MODAL_FOCUS.with(|f| *f.borrow_mut() = None);
    RENAME_SUB_ENT_ID.with(|c| c.set(None));
    DELETE_SUB_ENT_ID.with(|c| c.set(None));
    RENAME_SYNC_KEY.with(|k| *k.borrow_mut() = None);
    FOCUS_SYNC_VIEW.with(|f| *f.borrow_mut() = None);
    PENDING_EXPORT_DAEMON_SOCKETS.with(|m| m.borrow_mut().clear());
}

/// Standalone public entry point (recommended mounting point: `app.rs` render with `window`).
pub fn render_session_manager_modal(
    window: &mut Window,
    cx: &mut Context<PrimeAgentApp>,
) -> Vec<AnyElement> {
    render_session_manager_modal_generic(window, cx)
}

fn render_session_manager_modal_generic<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
) -> Vec<AnyElement> {
    let inputs = ensure_inputs_with_window(window, cx);
    let cached = LAST_PALETTE_BRIDGE.with(|r| r.borrow().clone());
    let palette = cached.as_ref().map(|(p, _)| p.clone()).or_else(|| crate::ThemeRegistry::preset_list(cx).into_iter().next());
    let bridge_for_render = cached.and_then(|(_, b)| b.and_then(|w| w.upgrade()));
    if let Some(p) = palette {
        return render_session_manager_impl(Some(inputs), &p, bridge_for_render, Some(window), cx);
    }
    Vec::new()
}

fn render_session_manager_impl(
    inputs: Option<(Entity<InputState>, Entity<InputState>)>,
    p: &crate::theme::ThemePalette,
    bridge: Option<std::sync::Arc<crate::bridge_state::BridgeController>>,
    mut window: Option<&mut Window>,
    cx: &mut gpui_kit::App,
) -> Vec<AnyElement> {
    let mut out: Vec<AnyElement> = Vec::new();
    let Some(state_snapshot) = MODAL_STATE.with(|s| s.borrow().clone()) else {
        return out;
    };

    // Stats RPC requests are dispatched non-blockingly by `session_mgmt_pump_tick` (never taken
    // and dropped during render when bridge is offline, so they are never lost).
    let _ = &bridge;

    let p = p.clone();
    let modal_fh = MODAL_FOCUS.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });

    if let Some(w) = window.as_deref_mut() {
        if let Some(ref in_pair) = inputs {
            crate::i18n_gpui::sync_input_placeholder(&in_pair.0, "rename.session_placeholder", w, cx);
        }
        let target_key = format!(
            "{}|{}",
            state_snapshot.target.session_path.as_deref().unwrap_or(""),
            state_snapshot.target.name
        );
        let desired_focus = (target_key.clone(), state_snapshot.view);
        let needs_focus = FOCUS_SYNC_VIEW.with(|k| {
            if k.borrow().as_ref() != Some(&desired_focus) {
                *k.borrow_mut() = Some(desired_focus);
                true
            } else {
                false
            }
        });
        if needs_focus {
            match state_snapshot.view {
                SessionManagerView::Rename => {
                    if let Some(ref in_pair) = inputs {
                        let val = state_snapshot.target.name.clone();
                        in_pair.0.update(cx, |st, cx_app| {
                            st.set_value(val, w, cx_app);
                            st.focus(w, cx_app);
                            st.select_all(w, cx_app);
                        });
                        RENAME_SYNC_KEY.with(|k| *k.borrow_mut() = Some(target_key));
                    } else {
                        modal_fh.focus(w, cx);
                    }
                }
                SessionManagerView::ConfirmDelete => {
                    if let Some(ref in_pair) = inputs {
                        in_pair.1.update(cx, |st, cx_app| {
                            st.set_value(String::new(), w, cx_app);
                            st.focus(w, cx_app);
                        });
                    } else {
                        modal_fh.focus(w, cx);
                    }
                }
                SessionManagerView::Details | SessionManagerView::StatsLoading => {
                    modal_fh.focus(w, cx);
                }
            }
        }
    }

    let view = state_snapshot.view;
    let target = state_snapshot.target.clone();
    let stats = state_snapshot.stats.clone();
    let err = state_snapshot.error.clone();

    let card_title = match view {
        SessionManagerView::StatsLoading | SessionManagerView::Details => "Session Details & Manage",
        SessionManagerView::Rename => crate::i18n::tr("rename.title"),
        SessionManagerView::ConfirmDelete => "Delete Session",
    };

    let mut card = div()
        .id("session-manager-modal-card")
        .debug_selector(|| "session-manager-modal-card".to_string())
        .w(px(500.))
        .max_w(relative(0.92))
        .max_h(relative(0.86))
        .rounded(px(9.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .shadow_lg()
        .p(px(18.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
        .on_scroll(|_ev, _w, cx| cx.stop_propagation());

    let header_icon = match view {
        SessionManagerView::StatsLoading | SessionManagerView::Details => "sliders",
        SessionManagerView::Rename => "pencil",
        SessionManagerView::ConfirmDelete => "x",
    };
    let close_btn_hover_bg = p.c(&p.bg_hover);
    card = card.child(
        div()
            .flex_shrink_0()
            .flex().flex_row().items_center().justify_between()
            .child(
                div()
                    .flex().flex_row().items_center().gap_2()
                    .child(icon(header_icon, 14., p.c(&p.accent)))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.c(&p.text_primary))
                            .child(card_title),
                    ),
            )
            .child(
                div()
                    .id("session-manager-close-btn")
                    .debug_selector(|| "session-manager-close-btn".to_string())
                    .cursor_pointer()
                    .w(px(24.)).h(px(24.))
                    .rounded(px(4.))
                    .flex().items_center().justify_center()
                    .hover(move |s| s.bg(close_btn_hover_bg))
                    .tooltip(crate::i18n_gpui::tr_tooltip("common.close"))
                    .on_click(move |_ev: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
                        close_session_manager(cx);
                    })
                    .child(icon("x", 13., p.c(&p.text_muted))),
            ),
    );

    let mut body = div()
        .id("session-manager-body-scroll")
        .w_full()
        .max_h(px(540.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(12.))
        .on_scroll(|_ev, _w, cx| cx.stop_propagation());

    match view {
        SessionManagerView::StatsLoading => {
            body = body.child(
                div()
                    .id("session-manager-loading")
                    .debug_selector(|| "session-manager-loading".to_string())
                    .w_full()
                    .py(px(22.))
                    .flex().flex_col().items_center().gap_2()
                    .child(icon("refresh", 20., p.c(&p.accent)))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.c(&p.text_secondary))
                            .child("Loading session statistics..."),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.c(&p.text_muted))
                            .max_w(px(430.))
                            .truncate()
                            .child(SharedString::from(
                                target.session_path.clone().unwrap_or_else(|| target.name.clone()),
                            )),
                    ),
            );
        }
        SessionManagerView::Details | SessionManagerView::Rename | SessionManagerView::ConfirmDelete => {
            let path_str = target
                .session_path
                .clone()
                .unwrap_or_else(|| "Active session (no saved file yet)".to_string());
            let sel_bg = p.c(&p.accent).alpha(0.38);
            let top_copied = is_name_recently_copied("top");
            let top_copy_name = target.name.clone();
            let top_refocus = if matches!(view, SessionManagerView::ConfirmDelete) {
                inputs.as_ref().map(|(_, d)| d.clone())
            } else {
                None
            };
            let top_copy_color = if top_copied { p.c(&p.success) } else { p.c(&p.text_muted) };
            let top_copy_hover_bg = p.c(&p.bg_hover);
            let top_copy_tip = if top_copied {
                crate::i18n::tr("common.copied")
            } else {
                crate::i18n::tr("common.copy")
            };
            let mut top_copy_btn = div()
                .id("sm-btn-copy-name")
                .debug_selector(|| "sm-btn-copy-name".to_string())
                .h(px(20.))
                .flex_shrink_0()
                .rounded(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(3.))
                .cursor_pointer()
                .hover(move |s| s.bg(top_copy_hover_bg))
                .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(top_copy_tip).build(w, cx))
                .on_click(move |_ev: &ClickEvent, w: &mut Window, cx: &mut gpui_kit::App| {
                    cx.stop_propagation();
                    copy_session_name_action("top", top_copy_name.clone(), top_refocus.clone(), w, cx);
                })
                .child(icon(if top_copied { "check" } else { "copy" }, 11.5, top_copy_color));
            if top_copied {
                top_copy_btn = top_copy_btn
                    .px(px(6.))
                    .bg(p.c(&p.success).alpha(0.12))
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(top_copy_color)
                            .child(crate::i18n::tr("common.copied")),
                    );
            } else {
                top_copy_btn = top_copy_btn.w(px(22.));
            }
            body = body.child(
                div()
                    .id("session-manager-target-path")
                    .debug_selector(|| "session-manager-target-path".to_string())
                    .w_full()
                    .px(px(10.)).py(px(8.))
                    .rounded(px(6.))
                    .bg(p.c(&p.bg_card))
                    .border_1().border_color(p.c(&p.border_subtle))
                    .flex().flex_col().gap_1()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_start()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .id("session-manager-target-name")
                                    .debug_selector(|| "session-manager-target-name".to_string())
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.c(&p.text_primary))
                                    .child(make_selectable_session_name(
                                        &target.name,
                                        SM_TARGET_NAME_BLOCK_KEY,
                                        sel_bg,
                                        modal_fh.clone(),
                                    )),
                            )
                            .child(top_copy_btn),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.c(&p.text_muted))
                            .max_w_full().truncate()
                            .child(SharedString::from(path_str)),
                    ),
            );
        }
    }

    if matches!(view, SessionManagerView::Details) {
        let s = stats.unwrap_or_default();
        let daemon_text = s.daemon_label.clone()
            .or_else(|| target.daemon_label.clone())
            .unwrap_or_else(|| "Desktop".to_string());
        let active_text = match s.is_active.or(Some(target.is_active)) {
            Some(true) => if s.is_streaming == Some(true) { "Active (streaming)" } else { "Active" }.to_string(),
            _ => "Saved (inactive)".to_string(),
        };

        let mut grid = div().w_full().flex().flex_col().gap_1p5();
        let row_kv = |k: &'static str, v: String| {
            div()
                .w_full().flex().flex_row().justify_between().gap_3()
                .child(div().flex_shrink_0().text_size(px(11.)).text_color(p.c(&p.text_muted)).child(k))
                .child(
                    div()
                        .min_w_0().max_w(px(340.)).truncate()
                        .text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(p.c(&p.text_secondary))
                        .child(SharedString::from(v)),
                )
        };
        grid = grid
            .child(row_kv("Status", active_text))
            .child(row_kv("Model", s.model.unwrap_or_else(|| target.model.clone())))
            .child(row_kv("Thinking level", s.thinking_level.unwrap_or_else(|| "-".into())))
            .child(row_kv("Daemon", daemon_text))
            .child(row_kv("Messages", format!("{} (user {}, assistant {}, tools {})",
                format_num(s.message_count),
                format_num(s.user_messages),
                format_num(s.assistant_messages),
                format_num(s.tool_calls),
            )))
            .child(row_kv("Tokens", format!("{} total (in {}, out {})",
                format_num(s.tokens_total),
                format_num(s.tokens_input),
                format_num(s.tokens_output),
            )))
            .child(row_kv("Cost", format_cost(s.cost)))
            .child(row_kv("Created", s.created.unwrap_or_else(|| "-".into())))
            .child(row_kv("Modified", s.modified.unwrap_or_else(|| "-".into())));
        if let Some(cwd) = &s.cwd {
            if !cwd.is_empty() {
                grid = grid.child(row_kv("Working dir", cwd.clone()));
            }
        }
        if let Some(parent) = &s.parent_session_path {
            grid = grid.child(row_kv("Parent session", parent.clone()));
        }
        body = body.child(grid);

        if let Some(prev) = &target.preview_message {
            if !prev.trim().is_empty() {
                body = body.child(
                    div()
                        .w_full().px(px(10.)).py(px(7.))
                        .rounded(px(6.))
                        .bg(p.c(&p.bg_card))
                        .text_size(px(11.))
                        .text_color(p.c(&p.text_secondary))
                        .max_w_full().truncate()
                        .child(SharedString::from(format!("Preview: {}", prev.chars().take(120).collect::<String>()))),
                );
            }
        }

        let sp_export_bundle = target.session_path.clone().or_else(|| s.session_file.clone());
        let bundle_suggested_name = s
            .session_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| (!target.name.trim().is_empty()).then(|| target.name.clone()));
        let sp_export_html = sp_export_bundle.clone();
        let sp_export_jsonl = sp_export_bundle.clone();
        let daemon_sock_bundle = s.daemon_socket.clone();
        let daemon_sock_html = s.daemon_socket.clone();
        let daemon_sock_jsonl = s.daemon_socket.clone();
        let sp_refresh = target.session_path.clone();
        let sid_refresh = target.session_id.clone();
        body = body.child(
            div()
                .w_full().flex().flex_row().flex_wrap().gap_2()
                .child(modal_button(
                    "sm-btn-rename-mode", "pencil", crate::i18n::tr("common.rename"), false,
                    p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                    |_ev, _w, cx| {
                        MODAL_STATE.with(|s| {
                            if let Some(m) = s.borrow_mut().as_mut() {
                                m.view = SessionManagerView::Rename;
                                m.error = None;
                            }
                        });
                        notify_ui(cx);
                    },
                ))
                .child(modal_button(
                    "sm-btn-refresh-stats", "refresh", "Refresh Stats", false,
                    p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                    move |_ev, _w, cx| {
                        let key = (sp_refresh.clone(), sid_refresh.clone());
                        PENDING_STATS_REQ.with(|r| *r.borrow_mut() = Some(key.clone()));
                        MODAL_STATE.with(|s| {
                            if let Some(m) = s.borrow_mut().as_mut() {
                                m.view = SessionManagerView::StatsLoading;
                            }
                        });
                        enqueue_action(
                            SessionMgmtAction::RefreshStats { session_path: key.0, session_id: key.1 },
                            cx,
                        );
                        notify_ui(cx);
                    },
                ))
                .child(modal_button(
                    "sm-btn-export-bundle", "layers", "Export Bundle...", false,
                    p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                    move |_ev, _w, cx| {
                        if let Some(sp) = sp_export_bundle.clone().filter(|p| !p.trim().is_empty()) {
                            note_pending_export_daemon_socket(&sp, daemon_sock_bundle.as_deref());
                            enqueue_action(
                                SessionMgmtAction::ExportBundlePrompt {
                                    session_path: sp,
                                    suggested_name: bundle_suggested_name.clone(),
                                },
                                cx,
                            );
                            close_session_manager(cx);
                        }
                    },
                ))
                .child(modal_button(
                    "sm-btn-export-html", "download", "Export HTML", false,
                    p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                    move |_ev, _w, cx| {
                        if let Some(sp) = sp_export_html.clone().filter(|p| !p.trim().is_empty()) {
                            note_pending_export_daemon_socket(&sp, daemon_sock_html.as_deref());
                            enqueue_action(SessionMgmtAction::Export { session_path: sp, format: "html".into() }, cx);
                            close_session_manager(cx);
                        }
                    },
                ))
                .child(modal_button(
                    "sm-btn-export-jsonl", "file", "Export JSONL", false,
                    p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                    move |_ev, _w, cx| {
                        if let Some(sp) = sp_export_jsonl.clone().filter(|p| !p.trim().is_empty()) {
                            note_pending_export_daemon_socket(&sp, daemon_sock_jsonl.as_deref());
                            enqueue_action(SessionMgmtAction::Export { session_path: sp, format: "jsonl".into() }, cx);
                            close_session_manager(cx);
                        }
                    },
                ))
                .child(modal_button(
                    "sm-btn-delete-mode", "x", "Delete Session...", true,
                    p.c(&p.bg_card), p.c(&p.error), p.c(&p.border_subtle),
                    |_ev, _w, cx| {
                        MODAL_STATE.with(|s| {
                            if let Some(m) = s.borrow_mut().as_mut() {
                                m.view = SessionManagerView::ConfirmDelete;
                                m.error = None;
                                m.delete_typed.clear();
                            }
                        });
                        notify_ui(cx);
                    },
                )),
        );
    }

    if matches!(view, SessionManagerView::Rename) {
        let r_ent_opt = inputs.as_ref().map(|(r, _)| r.clone());
        let r_ent_for_save = r_ent_opt.clone();
        let rename_input_widget: AnyElement = if let Some(r_ent) = r_ent_opt {
            div()
                .id("session-manager-rename-input")
                .debug_selector(|| "session-manager-rename-input".to_string())
                .w_full()
                .on_mouse_down(MouseButton::Left, |_ev, _w, _cx| {
                    crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
                })
                .child(Input::new(&r_ent).small().w_full().appearance(true).bordered(true))
                .into_any_element()
        } else {
            div()
                .id("session-manager-rename-input")
                .debug_selector(|| "session-manager-rename-input".to_string())
                .h(px(28.))
                .into_any_element()
        };
        body = body.child(
            div()
                .w_full().flex().flex_col().gap_1p5()
                .child(div().text_size(px(11.)).text_color(p.c(&p.text_muted)).child("New session name"))
                .child(rename_input_widget)
                .child(
                    div().w_full().flex().flex_row().justify_end().gap_2().mt_2()
                        .child(modal_button(
                            "sm-btn-rename-cancel", "x", crate::i18n::tr("common.cancel"), false,
                            p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                            |_ev, _w, cx| close_session_manager(cx),
                        ))
                        .child(modal_button(
                            "sm-btn-rename-save", "check", crate::i18n::tr("common.save"), false,
                            p.c(&p.accent), p.c(&p.bg_base), p.c(&p.accent),
                            move |_ev, _w, cx| {
                                let val = r_ent_for_save.as_ref().map(|e| e.read(cx).value().to_string()).unwrap_or_default();
                                submit_rename_with_value(val, cx);
                            },
                        )),
                ),
        );
    }

    if matches!(view, SessionManagerView::ConfirmDelete) {
        let matches_confirm = can_confirm_delete(&state_snapshot);
        let del_ent_opt = inputs.as_ref().map(|(_, d)| d.clone());
        let del_ent_for_click = del_ent_opt.clone();
        let del_ent_for_copy = del_ent_opt.clone();
        let sel_bg = p.c(&p.accent).alpha(0.38);
        let confirm_copied = is_name_recently_copied("confirm");
        let confirm_copy_name = target.name.clone();
        let confirm_copy_fg = if confirm_copied { p.c(&p.success) } else { p.c(&p.text_secondary) };
        let confirm_copy_bg = if confirm_copied {
            p.c(&p.success).alpha(0.12)
        } else {
            p.c(&p.bg_card)
        };
        let confirm_copy_border = if confirm_copied {
            p.c(&p.success).alpha(0.45)
        } else {
            p.c(&p.border_subtle)
        };
        let confirm_copy_hover_border = if confirm_copied { p.c(&p.success) } else { p.c(&p.accent) };
        let confirm_copy_label = if confirm_copied {
            crate::i18n::tr("common.copied")
        } else {
            crate::i18n::tr("common.copy")
        };
        let delete_input_widget: AnyElement = if let Some(d_ent) = del_ent_opt {
            div()
                .id("session-manager-delete-input")
                .debug_selector(|| "session-manager-delete-input".to_string())
                .w_full()
                .on_mouse_down(MouseButton::Left, |_ev, _w, _cx| {
                    crate::components::chat_interaction::clear_selection_if_leaf(SM_MODAL_LEAF_ID);
                })
                .child(Input::new(&d_ent).small().w_full().appearance(true).bordered(true))
                .into_any_element()
        } else {
            div()
                .id("session-manager-delete-input")
                .debug_selector(|| "session-manager-delete-input".to_string())
                .h(px(28.))
                .into_any_element()
        };
        body = body.child(
            div()
                .w_full().flex().flex_col().gap_2()
                .child(
                    div()
                        .id("session-manager-delete-warning")
                        .debug_selector(|| "session-manager-delete-warning".to_string())
                        .w_full().px(px(10.)).py(px(8.))
                        .rounded(px(6.))
                        .bg(p.c(&p.bg_card))
                        .border_1().border_color(p.c(&p.error))
                        .text_size(px(11.5))
                        .text_color(p.c(&p.error))
                        .child("This permanently deletes the .jsonl session file from disk. Active views for this session will be closed. This cannot be undone."),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(11.))
                                        .text_color(p.c(&p.text_muted))
                                        .child("Type session name to confirm:"),
                                )
                                .child(
                                    div()
                                        .id("session-manager-delete-confirm-name")
                                        .debug_selector(|| "session-manager-delete-confirm-name".to_string())
                                        .max_w_full()
                                        .min_w_0()
                                        .px(px(6.))
                                        .py(px(1.5))
                                        .rounded(px(4.))
                                        .bg(p.c(&p.bg_card))
                                        .border_1()
                                        .border_color(p.c(&p.border_subtle))
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.c(&p.text_primary))
                                        .child(make_selectable_session_name(
                                            &target.name,
                                            SM_CONFIRM_NAME_BLOCK_KEY,
                                            sel_bg,
                                            modal_fh.clone(),
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .id("sm-btn-copy-confirm-name")
                                .debug_selector(|| "sm-btn-copy-confirm-name".to_string())
                                .flex_shrink_0()
                                .cursor_pointer()
                                .px(px(7.))
                                .py(px(2.5))
                                .rounded(px(4.))
                                .bg(confirm_copy_bg)
                                .border_1()
                                .border_color(confirm_copy_border)
                                .hover(move |s| s.border_color(confirm_copy_hover_border))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .tooltip(move |w, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(confirm_copy_label).build(w, cx)
                                })
                                .on_click(move |_ev: &ClickEvent, w: &mut Window, cx: &mut gpui_kit::App| {
                                    cx.stop_propagation();
                                    copy_session_name_action(
                                        "confirm",
                                        confirm_copy_name.clone(),
                                        del_ent_for_copy.clone(),
                                        w,
                                        cx,
                                    );
                                })
                                .child(icon(if confirm_copied { "check" } else { "copy" }, 11., confirm_copy_fg))
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(confirm_copy_fg)
                                        .child(confirm_copy_label),
                                ),
                        ),
                )
                .child(delete_input_widget)
                .child(
                    div().w_full().flex().flex_row().justify_end().gap_2().mt_2()
                        .child(modal_button(
                            "sm-btn-delete-cancel", "x", crate::i18n::tr("common.cancel"), false,
                            p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                            |_ev, _w, cx| close_session_manager(cx),
                        ))
                        .child(
                            div()
                                .id("sm-btn-delete-confirm")
                                .debug_selector(|| "sm-btn-delete-confirm".to_string())
                                .cursor_pointer()
                                .px_3().py_1p5().rounded(px(5.))
                                .bg(p.c(&p.error))
                                .opacity(if matches_confirm { 1.0 } else { 0.45 })
                                .text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.c(&p.bg_base))
                                .on_click(move |_ev: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
                                    let typed_now = del_ent_for_click.as_ref().map(|e| e.read(cx).value().to_string()).unwrap_or_default();
                                    submit_delete_confirmed(Some(typed_now), cx);
                                })
                                .child("Delete permanently"),
                        ),
                ),
        );
    }

    if let Some(err_msg) = err {
        body = body.child(
            div()
                .id("session-manager-error")
                .debug_selector(|| "session-manager-error".to_string())
                .w_full()
                .text_size(px(11.))
                .text_color(p.c(&p.error))
                .child(SharedString::from(err_msg)),
        );
    }

    card = card.child(body);

    let modal_key_handler = {
        let rename_ent_c = inputs.as_ref().map(|(r, _)| r.clone());
        let delete_ent_c = inputs.as_ref().map(|(_, d)| d.clone());
        move |ev: &gpui_kit::KeyDownEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
            if ev.keystroke.modifiers.secondary(cx)
                && !ev.keystroke.modifiers.shift
                && !ev.keystroke.modifiers.alt
                && ev.keystroke.key.as_str() == "c"
            {
                if let Some(sel) = crate::components::chat_interaction::selected_text_for_leaf(SM_MODAL_LEAF_ID) {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(sel));
                    cx.stop_propagation();
                    return;
                }
            }
            if ev.keystroke.key.as_str() == "escape" {
                close_session_manager(cx);
                cx.stop_propagation();
            } else if ev.keystroke.key.as_str() == "enter" {
                match session_manager_view_for_test() {
                    Some(SessionManagerView::Rename) => {
                        let val = rename_ent_c.as_ref().map(|e| e.read(cx).value().to_string()).unwrap_or_default();
                        submit_rename_with_value(val, cx);
                        cx.stop_propagation();
                    }
                    Some(SessionManagerView::ConfirmDelete) => {
                        let val = delete_ent_c.as_ref().map(|e| e.read(cx).value().to_string()).unwrap_or_default();
                        submit_delete_confirmed(Some(val), cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
        }
    };

    let root_el = div()
        .id("session-manager-backdrop")
        .debug_selector(|| "session-manager-backdrop".to_string())
        .occlude()
        .absolute()
        .inset_0()
        .p(px(20.))
        .bg(gpui_kit::hsla(0., 0., 0., 0.62))
        .flex().items_center().justify_center()
        .track_focus(&modal_fh)
        .capture_action(|_: &gpui_kit::component::input::Escape, _w: &mut Window, cx: &mut gpui_kit::App| {
            close_session_manager(cx);
            cx.stop_propagation();
        })
        .capture_key_down(modal_key_handler)
        .on_click(|_ev: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
            close_session_manager(cx);
            cx.stop_propagation();
        })
        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
        .child(card);

    out.push(deferred(root_el).with_priority(116).into_any_element());
    out
}

fn modal_button(
    id: &'static str,
    icon_name: &'static str,
    label: &'static str,
    danger: bool,
    bg: gpui_kit::Hsla,
    fg: gpui_kit::Hsla,
    border: gpui_kit::Hsla,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let border_c = border;
    let label_owned: SharedString = SharedString::from(label);
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .cursor_pointer()
        .px_2p5().py_1p5().rounded(px(5.))
        .bg(bg)
        .border_1().border_color(if danger { fg } else { border_c })
        .hover(move |s| s.border_color(fg))
        .flex().flex_row().items_center().gap_1p5()
        .on_click(move |ev, w, cx| {
            cx.stop_propagation();
            on_click(ev, w, cx);
        })
        .child(icon(icon_name, 11.5, fg))
        .child(div().text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(fg).child(label_owned))
        .into_any_element()
}


#[cfg(all(test, feature = "test-support"))]
pub(crate) fn qa_test_rename_input_entity() -> Option<Entity<InputState>> {
    RENAME_INPUT_ENT.with(|h| h.borrow().as_ref().and_then(|w| w.upgrade()))
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn qa_test_delete_input_entity() -> Option<Entity<InputState>> {
    DELETE_INPUT_ENT.with(|h| h.borrow().as_ref().and_then(|w| w.upgrade()))
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use gpui_kit::{point, Focusable, Render, TestAppContext};

    struct ModalHost {
        app_entity: Entity<PrimeAgentApp>,
        with_sidebar: bool,
    }

    impl Render for ModalHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut root = div().w_full().h_full().relative().bg(gpui_kit::rgb(0x1a1b1e));
            if self.with_sidebar {
                let sb = self.app_entity.update(cx, |app, app_cx| {
                    app.sidebar_open = true;
                    crate::components::sidebar::render_sidebar(app, &app.sidebar_state, app_cx)
                });
                root = root.child(
                    div().w(px(280.)).h_full().overflow_hidden().child(sb),
                );
            }
            for el in render_session_manager_modal_generic(window, cx) {
                root = root.child(el);
            }
            root
        }
    }

    fn setup_gpui(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
            if !cx.has_global::<crate::ThemeRegistry>() {
                let themes: Vec<crate::theme::ThemePalette> = crate::bundled_assets_vec()
                    .iter()
                    .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                    .filter_map(|(_, v)| serde_json::from_str(v).ok())
                    .collect();
                cx.set_global(crate::ThemeRegistry(themes));
            }
            if let Some(p) = crate::ThemeRegistry::preset_list(cx).into_iter().next() {
                set_session_manager_palette(p, None);
            }
            close_session_manager(cx);
            drain_session_mgmt_actions();
            crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);
        });
    }

    fn make_host<'a>(cx: &'a mut TestAppContext) -> &'a mut gpui_kit::VisualTestContext {
        let app_entity = cx.add_window_view(|w, cx| crate::state::PrimeAgentApp::new(w, cx)).0;
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        let (_ent, wcx) = cx.add_window_view(|_window, _cx| ModalHost { app_entity, with_sidebar: false });
        for _ in 0..3 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
        wcx
    }

    fn make_app<'a>(cx: &'a mut TestAppContext) -> (Entity<PrimeAgentApp>, &'a mut gpui_kit::VisualTestContext) {
        let app_entity = cx.add_window_view(|w, cx| crate::state::PrimeAgentApp::new(w, cx)).0;
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        let (_ent, wcx) = cx.add_window_view(|_window, _cx| ModalHost { app_entity: app_entity.clone(), with_sidebar: true });
        wcx.update(|w, app_cx| {
            crate::test_redraw(w, app_cx);
        });
        wcx.run_until_parked();
        (app_entity, wcx)
    }

    fn redraw_host(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            cx.update(|w, app_cx| crate::test_redraw(w, app_cx));
            cx.run_until_parked();
        }
    }

    fn click_debug(cx: &mut gpui_kit::VisualTestContext, sel: &'static str) {
        let b = cx.debug_bounds(sel).unwrap_or_else(|| panic!("missing debug bounds for {}", sel));
        let center = point(b.origin.x + b.size.width / 2.0, b.origin.y + b.size.height / 2.0);
        cx.simulate_click(center, gpui_kit::Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn session_manager_details_opens_loading_and_applies_stats(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let wcx = make_host(cx);
        wcx.update(|_w, cx_app| {
            open_session_manager(
                sample_target_pub("C:\\sessions\\alpha.jsonl", "Alpha session"),
                SessionManagerOpenMode::Details,
                cx_app,
            );
        });
        redraw_host(wcx);

        assert!(is_session_manager_open());
        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::StatsLoading));
        assert!(wcx.debug_bounds("session-manager-modal-card").is_some(), "modal card rendered");
        assert!(wcx.debug_bounds("session-manager-loading").is_some(), "loading placeholder shown immediately");
        // Pending stats request is either queued or already consumed by async render dispatch without blocking.

        wcx.update(|_w, cx_app| {
            apply_session_stats_detail(
                "C:\\sessions\\alpha.jsonl",
                true,
                &json!({
                    "sessionFile": "C:\\sessions\\alpha.jsonl",
                    "sessionName": "Alpha session",
                    "cwd": "C:\\work\\demo",
                    "created": "2026-12-01T10:00:00Z",
                    "modified": "2026-12-02T11:30:00Z",
                    "messageCount": 18,
                    "userMessages": 6,
                    "assistantMessages": 6,
                    "toolCalls": 6,
                    "cost": 0.42,
                    "tokens": { "input": 1000, "output": 2000, "total": 3000 },
                    "model": "anthropic/claude-sonnet-4",
                    "thinkingLevel": "medium",
                    "isActive": true,
                    "daemonLabel": "Desktop"
                }),
                None,
            );
            let _ = cx_app;
        });
        redraw_host(wcx);

        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::Details));
        assert!(wcx.debug_bounds("session-manager-target-path").is_some(), "path block rendered in Details mode");

        apply_session_stats_detail("C:\\sessions\\alpha.jsonl", false, &json!({}), Some("disk read failed"));
        assert_eq!(session_manager_error_for_test().as_deref(), Some("disk read failed"));
        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::Details));

        wcx.update(|_w, c| close_session_manager(c));
        assert!(!is_session_manager_open());
    }

    fn sample_target_pub(path: &str, name: &str) -> SessionTargetInfo {
        SessionTargetInfo {
            session_path: Some(path.to_string()),
            session_id: None,
            name: name.to_string(),
            cwd: "C:\\work\\demo".to_string(),
            model: "anthropic/claude-sonnet-4".to_string(),
            daemon_label: Some("Desktop".to_string()),
            is_active: false,
            preview_message: Some("Earlier conversation preview".to_string()),
        }
    }

    #[gpui_kit::test]
    fn session_manager_rename_click_input_and_optimistic_close(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let wcx = make_host(cx);
        wcx.update(|_w, cx_app| {
            open_session_manager(
                sample_target_pub("C:\\sessions\\rename-me.jsonl", "Old name"),
                SessionManagerOpenMode::Details,
                cx_app,
            );
        });
        redraw_host(wcx);
        apply_session_stats_detail("C:\\sessions\\rename-me.jsonl", true, &json!({
            "sessionFile": "C:\\sessions\\rename-me.jsonl",
            "sessionName": "Old name",
            "messageCount": 2
        }), None);
        redraw_host(wcx);

        click_debug(wcx, "sm-btn-rename-mode");
        redraw_host(wcx);
        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::Rename));

        let rename_ent = RENAME_INPUT_ENT.with(|h| h.borrow().as_ref().and_then(|w| w.upgrade()))
            .expect("rename input entity exists after render");
        wcx.update(|w, app_cx| {
            rename_ent.update(app_cx, |st, c| st.set_value("Renamed via UI", w, c));
        });
        click_debug(wcx, "sm-btn-rename-save");
        redraw_host(wcx);

        assert!(!is_session_manager_open(), "modal closes immediately (optimistic) after Save click");
        let actions = drain_session_mgmt_actions();
        assert_eq!(
            actions,
            vec![SessionMgmtAction::Rename {
                session_path: Some("C:\\sessions\\rename-me.jsonl".into()),
                session_id: None,
                name: "Renamed via UI".into(),
            }]
        );

        wcx.update(|_w, cx_app| {
            open_session_manager(
                sample_target_pub("C:\\sessions\\enter-test.jsonl", "Enter me"),
                SessionManagerOpenMode::Rename,
                cx_app,
            );
        });
        redraw_host(wcx);
        let r_ent2 = RENAME_INPUT_ENT.with(|h| h.borrow().as_ref().and_then(|w| w.upgrade())).unwrap();
        wcx.update(|w, app_cx| {
            r_ent2.update(app_cx, |st, c| {
                st.set_value("Enter renamed", w, c);
                st.focus_handle(c).focus(w, c);
            });
        });
        redraw_host(wcx);
        wcx.simulate_keystrokes("enter");
        wcx.run_until_parked();
        assert!(!is_session_manager_open(), "Enter key submits rename and closes modal");
        let acts2 = drain_session_mgmt_actions();
        assert_eq!(acts2.len(), 1);
        assert!(matches!(&acts2[0], SessionMgmtAction::Rename { name, .. } if name == "Enter renamed"));
    }

    #[gpui_kit::test]
    fn session_manager_delete_requires_confirmation_and_never_single_click(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let wcx = make_host(cx);
        let path = "C:\\sessions\\danger.jsonl";
        wcx.update(|_w, cx_app| {
            open_session_manager(sample_target_pub(path, "Danger session"), SessionManagerOpenMode::ConfirmDelete, cx_app);
        });
        redraw_host(wcx);
        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::ConfirmDelete));
        assert!(wcx.debug_bounds("session-manager-delete-warning").is_some(), "warning about deleting .jsonl file rendered");

        click_debug(wcx, "sm-btn-delete-confirm");
        assert!(is_session_manager_open(), "unconfirmed delete click must keep modal open");
        assert!(drain_session_mgmt_actions().is_empty(), "no DeleteSaved action before confirmation");

        let d_ent = DELETE_INPUT_ENT.with(|h| h.borrow().as_ref().and_then(|w| w.upgrade())).unwrap();
        wcx.update(|w, app_cx| {
            d_ent.update(app_cx, |st, c| st.set_value("Danger session", w, c));
        });
        click_debug(wcx, "sm-btn-delete-confirm");
        assert!(!is_session_manager_open(), "confirmed delete closes modal immediately");
        assert_eq!(
            drain_session_mgmt_actions(),
            vec![SessionMgmtAction::DeleteSaved { session_path: path.to_string() }]
        );

        wcx.update(|_w, cx_app| {
            open_session_manager(sample_target_pub(path, "Danger session"), SessionManagerOpenMode::Details, cx_app);
        });
        apply_session_stats_detail(path, true, &json!({ "sessionFile": path }), None);
        redraw_host(wcx);
        click_debug(wcx, "sm-btn-delete-mode");
        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::ConfirmDelete));
        assert!(drain_session_mgmt_actions().is_empty());
        wcx.update(|_w, c| close_session_manager(c));
    }

    #[gpui_kit::test]
    fn session_manager_delete_name_one_click_copy_and_text_selection(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let wcx = make_host(cx);
        let path = r"C:\sessions\copy-me.jsonl";
        let name = "hihihi";
        wcx.update(|_w, cx_app| {
            open_session_manager(sample_target_pub(path, name), SessionManagerOpenMode::ConfirmDelete, cx_app);
        });
        redraw_host(wcx);

        // 1. Both the top card name + copy button and the confirm-row name + copy button render with bounds.
        let top_name_bounds = wcx.debug_bounds("session-manager-target-name").expect("top selectable name bounds");
        let confirm_name_bounds = wcx
            .debug_bounds("session-manager-delete-confirm-name")
            .expect("confirm selectable name bounds");
        assert!(f32::from(top_name_bounds.size.width) > 10.0);
        assert!(f32::from(confirm_name_bounds.size.width) > 10.0);
        assert!(wcx.debug_bounds("sm-btn-copy-name").is_some(), "top copy button rendered");
        assert!(wcx.debug_bounds("sm-btn-copy-confirm-name").is_some(), "confirm-row copy button rendered");

        // 2. Clicking the confirm-row one-click Copy button copies the exact session name and keeps modal open.
        wcx.update(|_w, app_cx| {
            app_cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("stale-clipboard".into()));
        });
        click_debug(wcx, "sm-btn-copy-confirm-name");
        assert!(is_session_manager_open(), "copy button must not close delete modal");
        assert!(is_name_recently_copied("confirm"), "confirm copy button shows copied feedback");
        let clip1 = wcx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(clip1.as_deref(), Some(name), "confirm-row copy button writes exact session name");

        // 3. Clicking the top card Copy button also copies the exact session name.
        wcx.update(|_w, app_cx| {
            app_cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("other".into()));
        });
        click_debug(wcx, "sm-btn-copy-name");
        assert!(is_name_recently_copied("top"), "top copy button shows copied feedback");
        let clip2 = wcx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(clip2.as_deref(), Some(name), "top copy button writes exact session name");

        // 4. Drag-selecting the confirm-row name selects ONLY the session name and Ctrl+C copies it.
        redraw_host(wcx);
        let confirm_name_bounds = wcx
            .debug_bounds("session-manager-delete-confirm-name")
            .expect("confirm selectable name bounds after copy");
        wcx.update(|_w, app_cx| {
            app_cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("before-drag".into()));
        });
        let y_mid = confirm_name_bounds.center().y;
        let x_left = confirm_name_bounds.origin.x + px(7.0);
        let x_right = confirm_name_bounds.origin.x + confirm_name_bounds.size.width - px(5.0);
        wcx.simulate_mouse_move(gpui_kit::point(x_left, y_mid), None, gpui_kit::Modifiers::default());
        wcx.simulate_mouse_down(gpui_kit::point(x_left, y_mid), MouseButton::Left, gpui_kit::Modifiers::default());
        wcx.simulate_mouse_move(
            gpui_kit::point(x_right, y_mid),
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        wcx.simulate_mouse_up(gpui_kit::point(x_right, y_mid), MouseButton::Left, gpui_kit::Modifiers::default());
        redraw_host(wcx);

        let selected = crate::components::chat_interaction::selected_text_for_leaf(SM_MODAL_LEAF_ID)
            .expect("dragging across session name should produce a modal selection");
        assert!(
            !selected.is_empty() && name.contains(selected.as_str()),
            "selection must come only from session name, got {:?}",
            selected
        );
        assert!(
            !selected.contains("Type session name"),
            "selection must never include static prompt prefix"
        );

        wcx.simulate_keystrokes("secondary-c");
        redraw_host(wcx);
        let clip3 = wcx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(clip3.as_deref(), Some(selected.as_str()), "Ctrl+C copies selected session name inside modal");

        // 5. Escape still closes the modal after selecting text and clears modal selection.
        wcx.simulate_keystrokes("escape");
        redraw_host(wcx);
        assert!(!is_session_manager_open(), "Escape must still close modal after selecting text");
        assert!(
            crate::components::chat_interaction::selected_text_for_leaf(SM_MODAL_LEAF_ID).is_none(),
            "closing modal clears modal text selection"
        );
    }

    #[gpui_kit::test]
    fn sidebar_inactive_click_optimistic_switch_and_wake_no_freezing(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        let target_idx = app_entity.update(wcx, |app, app_cx| {
            let mut s0 = crate::mock::AgentSessionData::new_pending("Active one", "C:\\work\\a");
            s0.status = crate::mock::AgentStatus::Idle;
            s0.blocks.push(crate::mock::Block::UserText { text: "hello".into(), time: "10:00".into() });
            let mut s1 = crate::mock::AgentSessionData::new_pending("Inactive saved", "C:\\work\\b");
            s1.status = crate::mock::AgentStatus::Inactive;
            s1.model = "anthropic/claude-sonnet-4".into();
            app.sessions = vec![s0, s1];
            app.focus_agent_idx = 0;
            app.open_session_in_main_pane(0, app_cx);
            app_cx.notify();
            1
        });

        // Direct same-frame assertion inside update without run_until_parked.
        app_entity.update(wcx, |app, app_cx| {
            crate::components::sidebar::click_session_optimistic(app, target_idx, app_cx);
            assert_eq!(app.focus_agent_idx, target_idx, "focus_agent_idx switched immediately on same frame");
            assert!(crate::components::session_manager_modal::optimistic_sidebar_selected_for_test().is_some());
            assert_eq!(
                crate::components::session_manager_modal::consume_optimistic_switch(),
                Some(target_idx),
            );
            assert!(app.session_loading.as_ref().map(|l| l.agent_idx == target_idx).unwrap_or(false),
                "session loading placeholder shown immediately for inactive session");
        });

        let saved_path = "C:\\sessions\\unattached.jsonl";
        app_entity.update(wcx, |app, app_cx| {
            crate::components::sidebar::test_seed_saved_session_for_test(saved_path, "Unattached history");
            crate::components::sidebar::open_saved_session_path_for_test(app, saved_path, app_cx);
        });
        let notice = crate::components::sidebar::optimistic_saved_open_notice();
        assert!(notice.is_some(), "saved open notice queued synchronously");
        assert_eq!(notice.unwrap().path, saved_path);
        assert_eq!(
            crate::components::session_manager_modal::optimistic_sidebar_selected_for_test().as_deref(),
            Some(saved_path)
        );
        crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);
    }

    #[gpui_kit::test]
    fn sidebar_context_menu_management_items_and_modal_trigger(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        wcx.update(|_w, cx_app| {
            crate::components::sidebar::test_seed_saved_session_for_test("C:\\sessions\\ctx.jsonl", "Context target");
            close_session_manager(cx_app);
        });
        app_entity.update(wcx, |app, _c| {
            app.sidebar_menu = Some(("saved:C:\\sessions\\ctx.jsonl".to_string(), 120.0, 200.0));
        });
        redraw_host(wcx);
        assert!(wcx.debug_bounds("sb-mi-s-details").is_some(), "Details menu item rendered");
        assert!(wcx.debug_bounds("sb-mi-s-delete").is_some(), "Delete menu item rendered");
        assert!(wcx.debug_bounds("sb-mi-s-export-html").is_some(), "Export HTML menu item rendered");

        click_debug(wcx, "sb-mi-s-details");
        assert!(is_session_manager_open(), "Session Details menu item opens modal");
        assert_eq!(
            session_manager_target_for_test().and_then(|t| t.session_path).as_deref(),
            Some("C:\\sessions\\ctx.jsonl")
        );
        assert!(app_entity.read_with(wcx, |a, _| a.sidebar_menu.is_none()), "context menu closed after click");
        wcx.update(|_w, c| close_session_manager(c));

        app_entity.update(wcx, |app, _c| {
            app.sidebar_menu = Some(("saved:C:\\sessions\\ctx.jsonl".to_string(), 120.0, 200.0));
        });
        redraw_host(wcx);
        click_debug(wcx, "sb-mi-s-delete");
        assert!(is_session_manager_open());
        assert_eq!(session_manager_view_for_test(), Some(SessionManagerView::ConfirmDelete));
        assert!(drain_session_mgmt_actions().is_empty());
        wcx.update(|_w, c| close_session_manager(c));
    }
    #[gpui_kit::test]
    fn sidebar_header_buttons_stack_vertically_full_width(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        redraw_host(wcx);
        let b_new = wcx.debug_bounds("sb-new-session-btn").expect("New session button rendered");
        let b_ws = wcx.debug_bounds("sidebar-workspaces-btn").expect("Workspaces button rendered");
        // Row 2 starts below row 1 (vertical stacking, not side by side)
        assert!(b_ws.origin.y >= b_new.origin.y + b_new.size.height - px(1.), "Workspaces button is below New session button");
        // Both occupy nearly the full 280px host width minus horizontal padding
        assert!(f32::from(b_new.size.width) > 180.0, "New session button spans full width");
        assert!(f32::from(b_ws.size.width) > 180.0, "Workspaces button spans full width");
        let _ = app_entity;
    }

    #[gpui_kit::test]
    fn session_manager_details_export_bundle_button_enqueues_prompt_and_closes(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let wcx = make_host(cx);
        let path = "C:\\sessions\\bundle-me.jsonl";
        wcx.update(|_w, cx_app| {
            open_session_manager(
                sample_target_pub(path, "Cross Machine Work"),
                SessionManagerOpenMode::Details,
                cx_app,
            );
        });
        redraw_host(wcx);
        apply_session_stats_detail(
            path,
            true,
            &json!({
                "sessionFile": path,
                "sessionName": "Cross Machine Work",
                "messageCount": 7
            }),
            None,
        );
        redraw_host(wcx);

        assert!(wcx.debug_bounds("sm-btn-export-bundle").is_some(), "Export Bundle button rendered");
        assert!(wcx.debug_bounds("sm-btn-export-html").is_some(), "Export HTML button still rendered");
        assert!(wcx.debug_bounds("sm-btn-export-jsonl").is_some(), "Export JSONL button still rendered");

        click_debug(wcx, "sm-btn-export-bundle");
        assert!(!is_session_manager_open(), "modal closes when Export Bundle... is clicked");
        let acts = drain_session_mgmt_actions();
        assert_eq!(
            acts,
            vec![SessionMgmtAction::ExportBundlePrompt {
                session_path: path.to_string(),
                suggested_name: Some("Cross Machine Work".to_string()),
            }]
        );
    }

    #[gpui_kit::test]
    fn sidebar_context_menus_and_header_export_bundle_and_import_triggers(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        let active_path = "C:\\sessions\\active-export.jsonl";
        let saved_path = "C:\\sessions\\saved-export.jsonl";

        wcx.update(|_w, cx_app| {
            crate::components::sidebar::test_seed_saved_session_for_test(saved_path, "Saved Bundle Target");
            close_session_manager(cx_app);
        });
        // 1. Active session context menu -> sb-mi-export-bundle (connected bridge so active sessionFile resolves & Save dialog opens)
        let rec = MiniIpcRecorder::start("sm-sb-active-export");
        app_entity.update(wcx, |app, _c| {
            rec.attach(app);
            if let Some(ctrl) = app.bridge.as_ref() {
                ctrl.register_session_index(0, "sid-active-0");
                if let Ok(mut cache) = ctrl.session_list_cache.lock() {
                    cache.insert(
                        "sid-active-0".to_string(),
                        json!({
                            "activeSessionId": "sid-active-0",
                            "sessionFile": active_path
                        }),
                    );
                }
            }
            app.sessions[0].name = "Active Session".to_string();
            app.sidebar_menu = Some(("agent:0".to_string(), 120.0, 200.0));
        });
        let _ = drain_session_mgmt_actions();
        redraw_host(wcx);

        assert!(wcx.debug_bounds("sb-mi-export-bundle").is_some(), "active Export Bundle menu item rendered");
        assert!(wcx.debug_bounds("sb-mi-export-html").is_some(), "active Export HTML menu item preserved");
        assert!(wcx.debug_bounds("sb-mi-export-jsonl").is_some(), "active Export JSONL menu item preserved");
        click_debug(wcx, "sb-mi-export-bundle");
        assert!(app_entity.read_with(wcx, |a, _| a.sidebar_menu.is_none()), "active menu closes on click");
        wcx.simulate_new_path_selection(|dir| Some(dir.join("active-bundle")));
        wcx.run_until_parked();
        let active_exports = rec.wait_for_method("session.export");
        assert_eq!(active_exports.len(), 1, "active menu Export Bundle triggers Save dialog and session.export RPC");
        assert_eq!(active_exports[0]["params"]["sessionPath"], json!(active_path));
        assert_eq!(active_exports[0]["params"]["format"], json!("bundle"));

        // Detach bridge for offline action-queue assertions on saved menu, workspace menu, and sidebar header button.
        app_entity.update(wcx, |app, _c| {
            app.bridge = None;
            app.bridge_connected = false;
        });
        let _ = drain_session_mgmt_actions();

        // 2. Saved session context menu -> sb-mi-s-export-bundle
        app_entity.update(wcx, |app, _c| {
            app.sidebar_menu = Some((format!("saved:{}", saved_path), 120.0, 200.0));
        });
        redraw_host(wcx);
        assert!(wcx.debug_bounds("sb-mi-s-export-bundle").is_some(), "saved Export Bundle menu item rendered");
        assert!(wcx.debug_bounds("sb-mi-s-export-html").is_some(), "saved Export HTML menu item preserved");
        assert!(wcx.debug_bounds("sb-mi-s-export-jsonl").is_some(), "saved Export JSONL menu item preserved");
        click_debug(wcx, "sb-mi-s-export-bundle");
        assert!(app_entity.read_with(wcx, |a, _| a.sidebar_menu.is_none()), "saved menu closes on click");
        assert_eq!(
            drain_session_mgmt_actions(),
            vec![SessionMgmtAction::ExportBundlePrompt {
                session_path: saved_path.to_string(),
                suggested_name: Some("Saved Bundle Target".to_string()),
            }]
        );

        // 3. Workspace context menu -> sb-mi-w-import-session
        app_entity.update(wcx, |app, _c| {
            app.sidebar_menu = Some(("workspace".to_string(), 120.0, 200.0));
        });
        redraw_host(wcx);
        assert!(wcx.debug_bounds("sb-mi-w-import-session").is_some(), "workspace Import Session menu item rendered");
        click_debug(wcx, "sb-mi-w-import-session");
        assert!(app_entity.read_with(wcx, |a, _| a.sidebar_menu.is_none()), "workspace menu closes on click");
        assert_eq!(drain_session_mgmt_actions(), vec![SessionMgmtAction::ImportPrompt]);

        // 4. Sidebar header import button -> sb-btn-import-session
        redraw_host(wcx);
        assert!(wcx.debug_bounds("sb-btn-import-session").is_some(), "sidebar header Import button rendered");
        click_debug(wcx, "sb-btn-import-session");
        assert_eq!(drain_session_mgmt_actions(), vec![SessionMgmtAction::ImportPrompt]);
    }

    struct MiniIpcRecorder {
        received: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
        endpoint: String,
    }

    impl MiniIpcRecorder {
        fn start(tag: &str) -> Self {
            use std::sync::atomic::Ordering;
            let mut server = crate::ipc::test_server::TestIpcServer::bind_nonblocking(tag);
            let endpoint = server.endpoint().to_string();
            let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let rec_t = received.clone();
            let stop_t = stop.clone();
            let join = std::thread::spawn(move || {
                let mut conn_opt = None;
                while !stop_t.load(Ordering::Acquire) {
                    if conn_opt.is_none() {
                        match server.try_accept() {
                            Ok(Some(c)) => conn_opt = Some(c),
                            Ok(None) => {
                                std::thread::sleep(std::time::Duration::from_millis(2));
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                    if let Some(ref mut conn) = conn_opt {
                        let msgs = conn.try_read_json_lines();
                        if !msgs.is_empty() {
                            rec_t.lock().unwrap().extend(msgs);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            });
            Self { received, stop, join: Some(join), endpoint }
        }

        fn attach(&self, app: &mut PrimeAgentApp) {
            let mut r = crate::bridge_client::BridgeClient::connect(&self.endpoint);
            for _ in 0..40 {
                if r.is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                r = crate::bridge_client::BridgeClient::connect(&self.endpoint);
            }
            let client = r.expect("connect test BridgeClient");
            let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());
            ctrl.set_state(crate::bridge_state::BridgeConnectionState::Connected);
            if let Ok(mut slot) = ctrl.client.lock() {
                *slot = Some(client);
            }
            app.bridge = Some(ctrl);
            app.bridge_connected = true;
        }

        fn wait_for_method(&self, method: &str) -> Vec<Value> {
            for _ in 0..100 {
                let found: Vec<Value> = self
                    .received
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|v| v.get("method").and_then(Value::as_str) == Some(method))
                    .cloned()
                    .collect();
                if !found.is_empty() {
                    return found;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Vec::new()
        }
    }

    impl Drop for MiniIpcRecorder {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    #[gpui_kit::test]
    fn session_import_and_bundle_export_rpc_result_handlers(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        let rec = MiniIpcRecorder::start("sm-rpc-res");
        app_entity.update(wcx, |app, _c| {
            rec.attach(app);
            app.gui_toasts.clear();

            // 1. session.export bundle success toast formatting
            handle_session_mgmt_rpc_result(
                app,
                "session.export",
                true,
                &json!({
                    "ok": true,
                    "format": "bundle",
                    "sessionPath": "C:/sessions/a.jsonl",
                    "outputPath": "C:/exports/demo.prime-session",
                    "subagentCount": 2,
                    "fileCount": 5,
                    "warnings": ["Skipped transient cache"]
                }),
                None,
            );
            let t_bundle = app.gui_toasts.last().expect("bundle export toast");
            assert_eq!(t_bundle.level, "info");
            assert!(t_bundle.message.contains("2 subagents"), "toast mentions subagent count: {}", t_bundle.message);
            assert!(t_bundle.message.contains("5 files"), "toast mentions file count: {}", t_bundle.message);
            assert!(t_bundle.message.contains("C:/exports/demo.prime-session"), "toast mentions outputPath: {}", t_bundle.message);
            assert!(t_bundle.message.contains("Skipped transient cache"), "toast includes warning: {}", t_bundle.message);

            // 2. session.export non-bundle backwards compat
            handle_session_mgmt_rpc_result(
                app,
                "session.export",
                true,
                &json!({ "ok": true, "format": "html", "outputPath": "C:/exports/a.html" }),
                None,
            );
            assert_eq!(app.gui_toasts.last().unwrap().message, "Exported session to C:/exports/a.html");

            // 3. session.import failure toast
            handle_session_mgmt_rpc_result(app, "session.import", false, &json!({}), Some("corrupt tar archive"));
            let t_err = app.gui_toasts.last().expect("import error toast");
            assert_eq!(t_err.level, "error");
            assert!(t_err.message.contains("Session import failed: corrupt tar archive"), "got: {}", t_err.message);

            // 4. session.import success: toast + saved cache invalidation + sessions refresh + session.open
            crate::components::sidebar::mark_saved_sessions_cache_fresh_for_test();
            assert!(!crate::components::sidebar::is_saved_sessions_cache_invalidated_for_test());
            handle_session_mgmt_rpc_result(
                app,
                "session.import",
                true,
                &json!({
                    "ok": true,
                    "sessionId": "sid-imp-1",
                    "sessionPath": "C:/sessions/imported-1.jsonl",
                    "cwd": "C:/work/restored",
                    "sessionName": "Transferred Chat",
                    "subagentCount": 3,
                    "restoredKernelState": false,
                    "warnings": ["Original cwd mapped to fallback"]
                }),
                None,
            );
            assert!(
                crate::components::sidebar::is_saved_sessions_cache_invalidated_for_test(),
                "session.import must invalidate saved sessions cache"
            );
            let t_ok = app.gui_toasts.last().expect("import success toast");
            assert_eq!(t_ok.level, "info");
            assert!(t_ok.message.contains("Transferred Chat"), "toast includes sessionName: {}", t_ok.message);
            assert!(t_ok.message.contains("3 subagents"), "toast includes subagent count: {}", t_ok.message);
            assert!(t_ok.message.contains("Original cwd mapped to fallback"), "toast includes first warning: {}", t_ok.message);
            assert_eq!(
                optimistic_sidebar_selected_for_test().as_deref(),
                Some("C:/sessions/imported-1.jsonl")
            );
        });

        let opens = rec.wait_for_method("session.open");
        assert!(!opens.is_empty(), "session.import success must dispatch session.open");
        assert_eq!(opens[0]["params"]["sessionPath"], json!("C:/sessions/imported-1.jsonl"));
        assert_eq!(opens[0]["params"]["cwd"], json!("C:/work/restored"));
        assert_eq!(opens[0]["params"]["setPrimary"], json!(true));

        let lists = rec.wait_for_method("sessions.list");
        assert!(!lists.is_empty(), "session.import success must trigger sessions.list refresh");
    }

    #[gpui_kit::test]
    fn session_import_and_export_bundle_disconnected_and_native_dialogs(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);

        // 1. Disconnected bridge -> immediate error toasts, no dialogs opened
        app_entity.update(wcx, |app, c| {
            app.bridge = Some(std::sync::Arc::new(crate::bridge_state::BridgeController::new()));
            app.gui_toasts.clear();
            enqueue_action(
                SessionMgmtAction::ExportBundlePrompt {
                    session_path: "C:/sessions/off.jsonl".into(),
                    suggested_name: Some("Offline".into()),
                },
                c,
            );
            enqueue_action(SessionMgmtAction::ImportPrompt, c);
            session_mgmt_pump_tick(app, c);
            assert_eq!(app.gui_toasts.len(), 2);
            assert_eq!(app.gui_toasts[0].level, "error");
            assert!(app.gui_toasts[0].message.contains("Export failed"));
            assert_eq!(app.gui_toasts[1].level, "error");
            assert!(app.gui_toasts[1].message.contains("Import failed"));
        });

        // 2. Connected bridge -> ExportBundlePrompt opens Save dialog & dispatches session.export with .prime-session
        let rec = MiniIpcRecorder::start("sm-dialogs");
        let existing_cwd = std::env::temp_dir().to_string_lossy().to_string();
        app_entity.update(wcx, |app, c| {
            rec.attach(app);
            app.sessions[0].cwd = existing_cwd.clone();
            app.focus_agent_idx = 0;
            enqueue_action(
                SessionMgmtAction::ExportBundlePrompt {
                    session_path: "C:/sessions/live.jsonl".into(),
                    suggested_name: Some("My Session".into()),
                },
                c,
            );
            session_mgmt_pump_tick(app, c);
        });
        wcx.simulate_new_path_selection(|dir| Some(dir.join("chosen-export")));
        wcx.run_until_parked();

        let exports = rec.wait_for_method("session.export");
        assert_eq!(exports.len(), 1, "Save dialog selection dispatches session.export");
        assert_eq!(exports[0]["params"]["sessionPath"], json!("C:/sessions/live.jsonl"));
        assert_eq!(exports[0]["params"]["format"], json!("bundle"));
        assert_eq!(exports[0]["params"]["includeSubagents"], json!(true));
        let out_p = exports[0]["params"]["outputPath"].as_str().unwrap_or("");
        assert!(out_p.ends_with("chosen-export.prime-session"), "missing .prime-session suffix: {}", out_p);

        // 3. Connected bridge -> ImportPrompt opens Open dialog & dispatches session.import with cwdOverride
        app_entity.update(wcx, |app, c| {
            enqueue_action(SessionMgmtAction::ImportPrompt, c);
            session_mgmt_pump_tick(app, c);
        });
        wcx.simulate_path_prompt_response(|opts| {
            assert!(opts.files && !opts.directories && !opts.multiple);
            Some(vec![std::path::PathBuf::from("C:/downloads/incoming.prime-session")])
        });
        wcx.run_until_parked();

        let imports = rec.wait_for_method("session.import");
        assert_eq!(imports.len(), 1, "Open dialog selection dispatches session.import");
        assert_eq!(imports[0]["params"]["inputPath"], json!("C:/downloads/incoming.prime-session"));
        assert_eq!(imports[0]["params"]["includeKernelState"], json!(false));
        assert_eq!(imports[0]["params"]["cwdOverride"], json!(existing_cwd));
    }

    #[gpui_kit::test]
    fn clear_palette_bridge_for_reopen_does_not_retain_closed_window_bridge(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());
        let weak = std::sync::Arc::downgrade(&ctrl);

        app_entity.update(wcx, |app, c| {
            app.bridge = Some(ctrl.clone());
            session_mgmt_pump_tick(app, c);
            app.bridge = None;
        });
        drop(ctrl);

        assert!(
            weak.upgrade().is_none(),
            "LAST_PALETTE_BRIDGE must hold Weak<BridgeController> so dropping app releases the bridge immediately"
        );
        clear_palette_bridge_for_reopen();
        assert!(
            LAST_PALETTE_BRIDGE.with(|r| r.borrow().is_none()),
            "clear_palette_bridge_for_reopen must reset LAST_PALETTE_BRIDGE"
        );
    }

    #[gpui_kit::test]
    fn multi_daemon_export_and_import_forward_daemon_socket(cx: &mut TestAppContext) {
        setup_gpui(cx);
        let (app_entity, wcx) = make_app(cx);
        let rec = MiniIpcRecorder::start("sm-multidaemon");

        // 1. Export Bundle from Session Manager modal forwards stats.daemonSocket through Save dialog.
        let modal_path = "C:/sessions/secondary-daemon.jsonl";
        let secondary_sock = "/tmp/daemon-secondary.sock";
        app_entity.update(wcx, |app, c| {
            rec.attach(app);
            open_session_manager(
                SessionTargetInfo {
                    session_path: Some(modal_path.into()),
                    session_id: Some("sid-sec".into()),
                    name: "Secondary Work".into(),
                    cwd: "C:/work".into(),
                    model: "m".into(),
                    daemon_label: Some("Secondary".into()),
                    is_active: true,
                    preview_message: None,
                },
                SessionManagerOpenMode::Details,
                c,
            );
            apply_session_stats_detail(
                modal_path,
                true,
                &json!({
                    "sessionFile": modal_path,
                    "sessionName": "Secondary Work",
                    "daemonSocket": secondary_sock,
                    "messageCount": 4
                }),
                None,
            );
        });
        redraw_host(wcx);
        click_debug(wcx, "sm-btn-export-bundle");
        app_entity.update(wcx, |app, c| {
            session_mgmt_pump_tick(app, c);
        });
        wcx.simulate_new_path_selection(|dir| Some(dir.join("secondary-export")));
        wcx.run_until_parked();

        let exports = rec.wait_for_method("session.export");
        assert_eq!(exports.len(), 1);
        assert_eq!(exports[0]["params"]["sessionPath"], json!(modal_path));
        assert_eq!(exports[0]["params"]["format"], json!("bundle"));
        assert_eq!(exports[0]["params"]["daemonSocket"], json!(secondary_sock));

        // 2. Sidebar-style Export action for an active session in session_list_cache resolves daemonSocket.
        rec.received.lock().unwrap().clear();
        let cached_path = "C:/sessions/cached-remote.jsonl";
        let remote_sock = "/tmp/daemon-remote.sock";
        app_entity.update(wcx, |app, c| {
            if let Some(ctrl) = app.bridge.as_ref() {
                if let Ok(mut cache) = ctrl.session_list_cache.lock() {
                    cache.insert(
                        "sid-remote".into(),
                        json!({
                            "activeSessionId": "sid-remote",
                            "sessionFile": cached_path,
                            "daemonSocket": remote_sock
                        }),
                    );
                }
            }
            enqueue_action(
                SessionMgmtAction::Export {
                    session_path: cached_path.into(),
                    format: "html".into(),
                },
                c,
            );
            session_mgmt_pump_tick(app, c);
        });
        let exports2 = rec.wait_for_method("session.export");
        assert!(exports2.len() >= 2 || exports2.iter().any(|r| r["params"]["sessionPath"] == json!(cached_path)));
        let html_req = rec
            .received
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.get("method").and_then(Value::as_str) == Some("session.export") && r["params"]["format"] == json!("html"))
            .cloned()
            .expect("html session.export RPC sent");
        assert_eq!(html_req["params"]["daemonSocket"], json!(remote_sock));

        // 3. Explicit Import with daemon_socket + import result forwarding daemonSocket into session.open.
        app_entity.update(wcx, |app, c| {
            enqueue_action(
                SessionMgmtAction::Import {
                    input_path: "C:/downloads/sec.prime-session".into(),
                    cwd_override: None,
                    include_kernel_state: false,
                    daemon_socket: Some(secondary_sock.into()),
                },
                c,
            );
            session_mgmt_pump_tick(app, c);
        });
        let imports = rec.wait_for_method("session.import");
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0]["params"]["daemonSocket"], json!(secondary_sock));

        app_entity.update(wcx, |app, _c| {
            handle_session_mgmt_rpc_result(
                app,
                "session.import",
                true,
                &json!({
                    "sessionPath": "C:/sessions/imported-sec.jsonl",
                    "sessionName": "Imported Secondary",
                    "cwd": "C:/work",
                    "daemonSocket": secondary_sock
                }),
                None,
            );
        });
        let opens = rec.wait_for_method("session.open");
        assert!(!opens.is_empty());
        assert_eq!(opens[0]["params"]["daemonSocket"], json!(secondary_sock));
    }
}

#[cfg(test)]
mod bundle_filename_tests {
    use super::*;

    #[test]
    fn bundle_suggested_filename_and_extension_helpers() {
        assert_eq!(
            build_suggested_bundle_filename("C:\\sessions\\abc.jsonl", Some("Auth: Refactor / v2?")),
            "Auth- Refactor - v2.prime-session"
        );
        assert_eq!(
            build_suggested_bundle_filename("/tmp/2026-12-01_chat.jsonl", None),
            "2026-12-01_chat.prime-session"
        );
        assert_eq!(
            build_suggested_bundle_filename("", Some("///:::")),
            "session.prime-session"
        );
        assert_eq!(
            ensure_bundle_extension(std::path::Path::new("C:/out/my-chat")),
            "C:/out/my-chat.prime-session"
        );
        assert_eq!(
            ensure_bundle_extension(std::path::Path::new("C:/out/my-chat.prime-session")),
            "C:/out/my-chat.prime-session"
        );
        assert_eq!(
            ensure_bundle_extension(std::path::Path::new("C:/out/my-chat.tar.gz")),
            "C:/out/my-chat.tar.gz"
        );
    }
}

fn sanitize_filename_segment(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        let forbidden = ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        if forbidden {
            if !prev_dash && !out.is_empty() {
                out.push('-');
                prev_dash = true;
                prev_space = false;
            }
        } else if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
                prev_dash = false;
            }
        } else {
            out.push(ch);
            prev_dash = ch == '-';
            prev_space = false;
        }
    }
    let cleaned = out.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '-');
    cleaned.chars().take(80).collect()
}

fn path_stem_for_bundle(session_path: &str) -> String {
    let fname = session_path
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or("")
        .trim();
    let lower = fname.to_ascii_lowercase();
    let stripped = if lower.ends_with(".prime-session") {
        &fname[..fname.len() - ".prime-session".len()]
    } else if lower.ends_with(".tar.gz") {
        &fname[..fname.len() - ".tar.gz".len()]
    } else if lower.ends_with(".jsonl") {
        &fname[..fname.len() - ".jsonl".len()]
    } else {
        fname
    };
    sanitize_filename_segment(stripped)
}

fn build_suggested_bundle_filename(session_path: &str, suggested_name: Option<&str>) -> String {
    let base = suggested_name
        .map(sanitize_filename_segment)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let stem = path_stem_for_bundle(session_path);
            (!stem.is_empty()).then_some(stem)
        })
        .unwrap_or_else(|| "session".to_string());
    let lower = base.to_ascii_lowercase();
    if lower.ends_with(".prime-session") || lower.ends_with(".tar.gz") {
        base
    } else {
        format!("{}.prime-session", base)
    }
}

fn ensure_bundle_extension(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy().to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.ends_with(".prime-session") || lower.ends_with(".tar.gz") {
        raw
    } else {
        format!("{}.prime-session", raw)
    }
}

fn default_export_dir(app: &PrimeAgentApp) -> std::path::PathBuf {
    crate::platform::paths::desktop_dir()
        .filter(|p| p.is_dir())
        .or_else(|| crate::platform::paths::home_dir().filter(|p| p.is_dir()))
        .or_else(|| {
            app.sessions
                .get(app.focus_agent_idx)
                .map(|s| std::path::PathBuf::from(s.cwd.trim()))
                .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
        })
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn resolve_import_cwd_override(app: &PrimeAgentApp) -> Option<String> {
    let cwd = app.sessions.get(app.focus_agent_idx)?.cwd.trim();
    if cwd.is_empty() {
        return None;
    }
    let path = std::path::Path::new(cwd);
    if path.is_dir() {
        Some(cwd.to_string())
    } else {
        None
    }
}

fn resolve_daemon_socket_for_session_path(
    app: &PrimeAgentApp,
    session_path: &str,
    explicit: Option<&str>,
) -> Option<String> {
    if let Some(sock) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        // Consume any stale pending hint for this path while honoring the explicit override.
        let _ = take_pending_export_daemon_socket(session_path);
        return Some(sock.to_string());
    }
    if let Some(sock) = take_pending_export_daemon_socket(session_path) {
        return Some(sock);
    }
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for item in cache.values() {
                let path_matches = ["sessionFile", "sessionPath", "path"]
                    .into_iter()
                    .filter_map(|k| item.get(k).and_then(Value::as_str))
                    .any(|p| crate::components::subagent_runtime::session_keys_equal(p, session_path));
                if path_matches {
                    if let Some(sock) = item
                        .get("daemonSocket")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(sock.to_string());
                    }
                }
            }
        }
    }
    MODAL_STATE.with(|s| {
        s.borrow().as_ref().and_then(|m| {
            let matches_modal = m
                .target
                .session_path
                .as_deref()
                .map(|p| crate::components::subagent_runtime::session_keys_equal(p, session_path))
                .unwrap_or(false)
                || m.stats
                    .as_ref()
                    .and_then(|st| st.session_file.as_deref())
                    .map(|p| crate::components::subagent_runtime::session_keys_equal(p, session_path))
                    .unwrap_or(false);
            if matches_modal {
                m.stats
                    .as_ref()
                    .and_then(|st| st.daemon_socket.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else {
                None
            }
        })
    })
}

fn resolve_import_daemon_socket(app: &PrimeAgentApp) -> Option<String> {
    let ctrl = app.bridge.as_ref()?;
    let focus_sid = app
        .session_id_for_agent(app.focus_agent_idx)
        .or_else(|| app.active_session_id.clone())?;
    let cache = ctrl.session_list_cache.lock().ok()?;
    let item = cache.get(&focus_sid).or_else(|| {
        cache.values().find(|it| {
            ["activeSessionId", "sessionId", "id"]
                .into_iter()
                .filter_map(|k| it.get(k).and_then(Value::as_str))
                .any(|id| id == focus_sid)
        })
    })?;
    item.get("daemonSocket")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn dispatch_session_export(
    app: &mut PrimeAgentApp,
    session_path: &str,
    format: &str,
    output_path: Option<&str>,
    daemon_socket: Option<&str>,
) {
    let resolved_socket = resolve_daemon_socket_for_session_path(app, session_path, daemon_socket);
    if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
        let mut params = json!({
            "sessionPath": session_path,
            "format": format,
        });
        if format.eq_ignore_ascii_case("bundle") {
            params["includeSubagents"] = json!(true);
        }
        if let Some(out) = output_path.map(str::trim).filter(|s| !s.is_empty()) {
            params["outputPath"] = json!(out);
        }
        if let Some(sock) = resolved_socket.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            params["daemonSocket"] = json!(sock);
        }
        b.send_rpc_tracked(
            "session.export",
            params,
            Some(format!("session.export:{}", session_path)),
        );
        let msg = if format.eq_ignore_ascii_case("bundle") {
            "Exporting session bundle...".to_string()
        } else {
            format!("Exporting session to {}...", format.to_uppercase())
        };
        push_modal_toast(app, msg, "info");
    } else {
        push_modal_toast(app, "Export failed: daemon bridge disconnected".into(), "error");
    }
}

fn dispatch_session_import(
    app: &mut PrimeAgentApp,
    input_path: &str,
    cwd_override: Option<&str>,
    include_kernel_state: bool,
    daemon_socket: Option<&str>,
) {
    if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
        let mut params = json!({
            "inputPath": input_path,
            "includeKernelState": include_kernel_state,
        });
        if let Some(cwd) = cwd_override.map(str::trim).filter(|s| !s.is_empty()) {
            params["cwdOverride"] = json!(cwd);
        }
        if let Some(sock) = daemon_socket.map(str::trim).filter(|s| !s.is_empty()) {
            params["daemonSocket"] = json!(sock);
        }
        b.send_rpc_tracked(
            "session.import",
            params,
            Some(format!("session.import:{}", input_path)),
        );
        push_modal_toast(app, "Importing session...".into(), "info");
    } else {
        push_modal_toast(app, "Import failed: daemon bridge disconnected".into(), "error");
    }
}

fn prompt_export_bundle_save_dialog(
    app: &mut PrimeAgentApp,
    session_path: String,
    suggested_name: Option<String>,
    daemon_socket: Option<String>,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) {
    let resolved_socket = resolve_daemon_socket_for_session_path(app, &session_path, daemon_socket.as_deref());
    let default_dir = default_export_dir(app);
    let suggested = build_suggested_bundle_filename(&session_path, suggested_name.as_deref());
    let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));
    cx.spawn(async move |this, async_cx| {
        match rx.await {
            Ok(Ok(Some(chosen))) => {
                let output_path = ensure_bundle_extension(&chosen);
                let _ = this.update(async_cx, |app_inner, c| {
                    enqueue_action(
                        SessionMgmtAction::ExportToPath {
                            session_path,
                            format: "bundle".into(),
                            output_path: Some(output_path),
                            daemon_socket: resolved_socket,
                        },
                        c,
                    );
                    session_mgmt_pump_tick(app_inner, c);
                    c.notify();
                });
            }
            Ok(Ok(None)) => {
                // User cancelled Save dialog.
            }
            Ok(Err(_)) => {
                // Native Save dialog unavailable (e.g. headless Linux without portal):
                // fall back gracefully to backend default temp path.
                let _ = this.update(async_cx, |app_inner, c| {
                    enqueue_action(
                        SessionMgmtAction::ExportToPath {
                            session_path,
                            format: "bundle".into(),
                            output_path: None,
                            daemon_socket: resolved_socket,
                        },
                        c,
                    );
                    session_mgmt_pump_tick(app_inner, c);
                    c.notify();
                });
            }
            Err(_) => {}
        }
    })
    .detach();
}

fn prompt_import_session_open_dialog(
    app: &mut PrimeAgentApp,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) {
    let cwd_override = resolve_import_cwd_override(app);
    let daemon_socket = resolve_import_daemon_socket(app);
    let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Import Session (.prime-session / .jsonl)".into()),
    });
    cx.spawn(async move |this, async_cx| {
        match rx.await {
            Ok(Ok(Some(paths))) => {
                if let Some(first) = paths.into_iter().next() {
                    let input_path = first.to_string_lossy().to_string();
                    let _ = this.update(async_cx, |app_inner, c| {
                        enqueue_action(
                            SessionMgmtAction::Import {
                                input_path,
                                cwd_override,
                                include_kernel_state: false,
                                daemon_socket,
                            },
                            c,
                        );
                        session_mgmt_pump_tick(app_inner, c);
                        c.notify();
                    });
                }
            }
            Ok(Ok(None)) => {
                // User cancelled file picker.
            }
            Ok(Err(err)) => {
                let _ = this.update(async_cx, |app_inner, c| {
                    push_modal_toast(app_inner, format!("Unable to open import file picker: {}", err), "error");
                    c.notify();
                });
            }
            Err(_) => {}
        }
    })
    .detach();
}

/// Background pump for queued `SessionMgmtAction`s and stats requests. Call once per `app.rs` render frame.
/// Non-blocking: dispatches tracked RPCs only. Results are handled by `bridge_state` (for `sidebar.session.open`)
/// or by `handle_session_stats_detail` / `handle_session_mgmt_rpc_result` for modal action tags.
pub fn session_mgmt_pump_tick(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    // Also keep LAST_PALETTE_BRIDGE fresh using a Weak bridge reference so standalone
    // `render_session_manager_modal` sees current theme & bridge without keeping a closed window's bridge alive.
    let weak_bridge = app.bridge.as_ref().map(std::sync::Arc::downgrade);
    LAST_PALETTE_BRIDGE.with(|r| *r.borrow_mut() = Some((app.theme().clone(), weak_bridge)));

    let Some(bridge_ref) = app.bridge.as_ref() else {
        // Standalone offline UI test without an attached bridge controller:
        // keep queued actions and stats requests intact for tests to inspect.
        return;
    };
    let connected = bridge_ref.current_state().is_connected();
    if !connected {
        // Bridge is attached but currently disconnected: keep stats requests and queued
        // rename/delete actions intact, while immediately surfacing error toasts for
        // interactive bundle export & session import actions.
        let queued = drain_session_mgmt_actions();
        let mut keep = Vec::new();
        for action in queued {
            match action {
                SessionMgmtAction::ExportBundlePrompt { .. }
                | SessionMgmtAction::ExportToPath { .. } => {
                    push_modal_toast(app, "Export failed: daemon bridge disconnected".into(), "error");
                }
                SessionMgmtAction::Export { ref format, .. } if format.eq_ignore_ascii_case("bundle") => {
                    push_modal_toast(app, "Export failed: daemon bridge disconnected".into(), "error");
                }
                SessionMgmtAction::ImportPrompt
                | SessionMgmtAction::Import { .. } => {
                    push_modal_toast(app, "Import failed: daemon bridge disconnected".into(), "error");
                }
                other => keep.push(other),
            }
        }
        if !keep.is_empty() {
            MODAL_ACTIONS.with(|q| q.borrow_mut().extend(keep));
        }
        return;
    }
    if let Some((sp, sid)) = take_pending_stats_detail_request() {
        if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            send_stats_rpc(b, sp.as_deref(), sid.as_deref());
        }
    }

    let actions = drain_session_mgmt_actions();
    for action in actions {
        match action {
            SessionMgmtAction::DeleteSaved { session_path } => {
                // Optimistic sidebar row removal before RPC result arrives; keep backup JSON for rollback on failure.
                let backup_json = crate::components::sidebar::find_saved_item_json_for_test_pub(&session_path).unwrap_or_else(|| json!({ "path": session_path, "sessionPath": session_path, "name": session_path }));
                DELETED_ROW_BACKUP.with(|r| *r.borrow_mut() = Some((session_path.clone(), backup_json)));
                crate::components::sidebar::mark_saved_session_deleted_optimistic(&session_path);
                if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                    b.send_rpc_tracked(
                        "session.delete_saved",
                        json!({ "sessionPath": session_path }),
                        Some(format!("session.delete_saved:{}", session_path)),
                    );
                    push_modal_toast(app, format!("Deleting saved session..."), "info");
                } else {
                    push_modal_toast(app, "Cannot delete session: daemon bridge disconnected".into(), "error");
                }
            }
            SessionMgmtAction::Rename { session_path, session_id, name } => {
                if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                    let mut params = json!({ "name": name });
                    let key = session_path.clone().or_else(|| session_id.clone()).unwrap_or_default();
                    if let Some(sp) = &session_path {
                        params["sessionPath"] = json!(sp);
                    }
                    if let Some(sid) = &session_id {
                        params["sessionId"] = json!(sid);
                    }
                    b.send_rpc_tracked("session.rename", params, Some(format!("session.rename:{}", key)));
                    // Optimistic update of matching active session AND saved-session cache in sidebar.
                    let mut updated_active = false;
                    if let Some(sid_ref) = session_id.as_deref() {
                        let matched_idx = app.session_id_to_index.get(sid_ref).copied().or_else(|| {
                            (0..app.sessions.len())
                                .find(|&i| app.session_id_for_agent(i).as_deref() == Some(sid_ref))
                        });
                        if let Some(idx) = matched_idx {
                            if let Some(s) = app.sessions.get_mut(idx) {
                                s.name = name.clone();
                                updated_active = true;
                            }
                        }
                    }
                    if let Some(sp) = session_path.as_deref() {
                        if !updated_active {
                            let matched_idx = app.session_id_to_index.get(sp).copied().or_else(|| {
                                app.session_id_to_index.iter().find_map(|(k, &idx)| {
                                    crate::components::subagent_runtime::session_keys_equal(k, sp).then_some(idx)
                                })
                            });
                            if let Some(idx) = matched_idx {
                                if let Some(s) = app.sessions.get_mut(idx) {
                                    s.name = name.clone();
                                }
                            }
                        }
                        crate::components::sidebar::update_saved_session_name_optimistic(sp, &name);
                    }
                    push_modal_toast(app, format!("Renaming session to {}...", name), "info");
                }
            }
            SessionMgmtAction::Export { session_path, format } => {
                if format.eq_ignore_ascii_case("bundle") {
                    prompt_export_bundle_save_dialog(app, session_path, None, None, cx);
                } else {
                    dispatch_session_export(app, &session_path, &format, None, None);
                }
            }
            SessionMgmtAction::ExportBundlePrompt { session_path, suggested_name } => {
                prompt_export_bundle_save_dialog(app, session_path, suggested_name, None, cx);
            }
            SessionMgmtAction::ExportToPath { session_path, format, output_path, daemon_socket } => {
                dispatch_session_export(app, &session_path, &format, output_path.as_deref(), daemon_socket.as_deref());
            }
            SessionMgmtAction::ImportPrompt => {
                prompt_import_session_open_dialog(app, cx);
            }
            SessionMgmtAction::Import { input_path, cwd_override, include_kernel_state, daemon_socket } => {
                dispatch_session_import(
                    app,
                    &input_path,
                    cwd_override.as_deref(),
                    include_kernel_state,
                    daemon_socket.as_deref(),
                );
            }
            SessionMgmtAction::RefreshStats { session_path, session_id } => {
                if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                    send_stats_rpc(b, session_path.as_deref(), session_id.as_deref());
                }
            }
        }
    }
}

fn send_stats_rpc(b: &std::sync::Arc<crate::bridge_state::BridgeController>, sp: Option<&str>, sid: Option<&str>) {
    let mut params = json!({});
    if let Some(p) = sp {
        params["sessionPath"] = json!(p);
    }
    if let Some(s) = sid {
        params["sessionId"] = json!(s);
    }
    let tag_key = sp.or(sid).unwrap_or("active");
    b.send_rpc_tracked("session.stats_detail", params, Some(format!("session.stats_detail:{}", tag_key)));
}

fn push_modal_toast(app: &mut PrimeAgentApp, message: String, level: &str) {
    app.gui_toasts.push(crate::agent_gui::GuiToast {
        id: format!("sm-toast-{}", crate::ui_orchestrator::now_ms()),
        message,
        level: level.to_string(),
        expires_at: std::time::Instant::now() + std::time::Duration::from_millis(6_000),
    });
    while app.gui_toasts.len() > 5 {
        app.gui_toasts.remove(0);
    }
}

/// Handle `session.export` / `session.import` / `session.delete_saved` tracked RPC responses from bridge_state pump.
/// Shows a toast with export/import summaries on success, or an error toast (and rolls back optimistic
/// delete when possible) on failure.
pub fn handle_session_mgmt_rpc_result(
    app: &mut PrimeAgentApp,
    method: &str,
    ok: bool,
    result: &Value,
    error: Option<&str>,
) {
    match method {
        "session.export" => {
            if ok {
                let format = result.get("format").and_then(Value::as_str).unwrap_or("");
                let out = result.get("outputPath").and_then(Value::as_str).unwrap_or("(unknown path)");
                let msg = if format.eq_ignore_ascii_case("bundle") {
                    let subagents = result.get("subagentCount").and_then(Value::as_u64).unwrap_or(0);
                    let files = result.get("fileCount").and_then(Value::as_u64).unwrap_or(0);
                    let mut parts: Vec<String> = Vec::new();
                    if subagents > 0 {
                        parts.push(format!("{} subagent{}", subagents, if subagents == 1 { "" } else { "s" }));
                    }
                    if files > 0 {
                        parts.push(format!("{} file{}", files, if files == 1 { "" } else { "s" }));
                    }
                    let first_warning = result
                        .get("warnings")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.iter().find_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty())));
                    let mut text = if parts.is_empty() {
                        format!("Exported session bundle to {}", out)
                    } else {
                        format!("Exported session bundle ({}) to {}", parts.join(", "), out)
                    };
                    if let Some(w) = first_warning {
                        text.push_str(&format!(" — Warning: {}", w));
                    }
                    text
                } else {
                    format!("Exported session to {}", out)
                };
                push_modal_toast(app, msg, "info");
            } else {
                push_modal_toast(
                    app,
                    format!("Session export failed: {}", error.unwrap_or("unknown error")),
                    "error",
                );
            }
        }
        "session.import" => {
            if ok {
                crate::components::sidebar::invalidate_saved_sessions_cache();
                crate::bridge_state::request_sessions_refresh(app, true);

                let display_name = result
                    .get("sessionName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        result
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("session");
                let subagents = result.get("subagentCount").and_then(Value::as_u64).unwrap_or(0);
                let first_warning = result
                    .get("warnings")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.iter().find_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty())));
                let mut msg = if subagents > 0 {
                    format!(
                        "Imported session \"{}\" (+{} subagent{})",
                        display_name,
                        subagents,
                        if subagents == 1 { "" } else { "s" }
                    )
                } else {
                    format!("Imported session \"{}\"", display_name)
                };
                if let Some(w) = first_warning {
                    msg.push_str(&format!(" — Warning: {}", w));
                }
                push_modal_toast(app, msg, "info");

                if let Some(sp) = result
                    .get("sessionPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    set_optimistic_sidebar_selected(Some(sp.to_string()));
                    if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                        let mut open_params = json!({
                            "sessionPath": sp,
                            "setPrimary": true,
                        });
                        if let Some(cwd) = result
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            open_params["cwd"] = json!(cwd);
                        }
                        if let Some(sock) = result
                            .get("daemonSocket")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            open_params["daemonSocket"] = json!(sock);
                        }
                        b.send_rpc_tracked(
                            "session.open",
                            open_params,
                            Some("sidebar.session.open".to_string()),
                        );
                    }
                }
            } else {
                push_modal_toast(
                    app,
                    format!("Session import failed: {}", error.unwrap_or("unknown error")),
                    "error",
                );
            }
        }
        "session.delete_saved" => {
            if ok {
                let sp = result.get("sessionPath").and_then(Value::as_str).unwrap_or("");
                crate::components::sidebar::mark_saved_session_deleted_optimistic(sp);
                crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);
                push_modal_toast(app, "Session deleted".into(), "info");
            } else {
                if let Some((sp, backup)) = DELETED_ROW_BACKUP.with(|r| r.borrow_mut().take()) {
                    let _ = sp;
                    crate::components::sidebar::rollback_saved_session_delete(&backup);
                }
                push_modal_toast(
                    app,
                    format!("Delete failed (restored row): {}", error.unwrap_or("unknown error")),
                    "error",
                );
            }
        }
        "session.stats_detail" => {
            if !ok {
                apply_session_stats_detail("", false, result, error);
            }
        }
        _ => {}
    }
}


#[cfg(all(test, feature = "test-support"))]
mod session_list_perf_tests {
    use super::*;
    use crate::components::trace_panel::trace_list_virtual::{self, LoweredFilterCache};
    use gpui_kit::{Modifiers, Render, ScrollDelta, ScrollEvent, ScrollHandle, ScrollSource, TestAppContext, TouchPhase, point, px};
    use std::sync::Arc;

    struct SessionListHost {
        titles: Arc<Vec<String>>,
        haystacks: Arc<Vec<String>>,
        query: String,
        p: crate::theme::ThemePalette,
        scroll: ScrollHandle,
        cache: LoweredFilterCache,
        fh: gpui_kit::FocusHandle,
    }

    thread_local! {
        static SL_SELECTED: Cell<usize> = const { Cell::new(0) };
        static SL_LAST_RENDERED: Cell<usize> = const { Cell::new(0) };
        static SL_OPENED_IDX: Cell<Option<usize>> = const { Cell::new(None) };
        static SL_FH: RefCell<Option<gpui_kit::FocusHandle>> = const { RefCell::new(None) };
    }

    const SL_ROW_H: f32 = 32.0;
    const SL_VIEWPORT_H: f32 = 320.0;

    impl Render for SessionListHost {
        fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let indices = self.cache.get(&self.haystacks, 1, &self.query);
            let total = indices.len();
            let cur = SL_SELECTED.with(|s| s.get()).min(total.saturating_sub(1));
            SL_SELECTED.with(|s| s.set(cur));
            trace_list_virtual::ensure_row_visible(&self.scroll, cur, SL_VIEWPORT_H, SL_ROW_H, total);
            let off = (-f32::from(self.scroll.offset().y)).max(0.0);
            let (start, end) = trace_list_virtual::visible_range(off, SL_VIEWPORT_H, SL_ROW_H, total, 8);
            SL_LAST_RENDERED.with(|c| c.set(end - start));

            let mut spacer = div().w_full().relative().h(px(total as f32 * SL_ROW_H));
            for display_idx in start..end {
                let orig_idx = indices[display_idx];
                let is_sel = display_idx == cur;
                let row = div()
                    .id(SharedString::from(format!("sm-list-row-{}", display_idx)))
                    .debug_selector(move || format!("sm-list-row-bounds-{}", display_idx))
                    .absolute()
                    .left(px(0.))
                    .right(px(0.))
                    .top(px(display_idx as f32 * SL_ROW_H))
                    .h(px(SL_ROW_H))
                    .cursor_pointer()
                    .bg(if is_sel { self.p.c(&self.p.bg_selected) } else { self.p.c(&self.p.bg_card) })
                    .child(self.titles[orig_idx].clone())
                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                        SL_OPENED_IDX.with(|o| o.set(Some(orig_idx)));
                        cx.stop_propagation();
                    }));
                spacer = spacer.child(row);
            }

            let handle = self.scroll.clone();
            let cur_sel = cur;
            let total_for_keys = total;
            let fh = self.fh.clone();
            div()
                .w(px(480.))
                .h(px(SL_VIEWPORT_H))
                .flex()
                .flex_col()
                .track_focus(&fh)
                .capture_key_down(move |ev, _w, cx| {
                    match ev.keystroke.key.as_str() {
                        "down" => {
                            SL_SELECTED.with(|s| s.set(trace_list_virtual::move_selection(cur_sel, 1, total_for_keys)));
                        }
                        "up" => {
                            SL_SELECTED.with(|s| s.set(trace_list_virtual::move_selection(cur_sel, -1, total_for_keys)));
                        }
                        "enter" => {
                            SL_OPENED_IDX.with(|o| o.set(Some(cur_sel)));
                        }
                        _ => return,
                    }
                    cx.stop_propagation();
                    cx.refresh_windows();
                })
                .child(
                    div()
                        .id("sm-list-test-viewport")
                        .debug_selector(|| "sm-list-test-viewport".to_string())
                        .w_full()
                        .h(px(SL_VIEWPORT_H))
                        .overflow_y_scroll()
                        .track_scroll(&handle)
                        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                        .child(spacer),
                )
        }
    }

    #[gpui_kit::test]
    fn session_manager_3000_sessions_filter_cache_virtualization_and_keys(cx: &mut TestAppContext) {
        cx.update(|app_cx| {
            crate::load_fonts_for_test(app_cx);
            crate::register_test_assets(app_cx);
            gpui_kit::init(app_cx);
            if !app_cx.has_global::<crate::ThemeRegistry>() {
                let themes: Vec<crate::theme::ThemePalette> = crate::bundled_assets_vec()
                    .iter()
                    .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                    .filter_map(|(_, v)| serde_json::from_str(v).ok())
                    .collect();
                app_cx.set_global(crate::ThemeRegistry(themes));
            }
        });
        let p = cx.update(|app_cx| crate::ThemeRegistry::preset_list(app_cx).into_iter().next().unwrap());
        let titles: Arc<Vec<String>> = Arc::new((0..3000).map(|i| format!("Session {:04} {}", i, if i % 2 == 0 { "even" } else { "odd" })).collect());
        let haystacks: Arc<Vec<String>> = Arc::new(titles.iter().map(|s| s.to_lowercase()).collect());

        // Pure filter cache reuse check.
        let mut fc = LoweredFilterCache::default();
        let f1 = fc.get(&haystacks, 42, "Even");
        let f2 = fc.get(&haystacks, 42, "even");
        assert!(Arc::ptr_eq(&f1, &f2), "case-insensitive identical query reuses cache");
        assert_eq!(f1.len(), 1500);
        assert_eq!(fc.compute_count, 1);

        SL_SELECTED.with(|s| s.set(0));
        SL_LAST_RENDERED.with(|c| c.set(0));
        SL_OPENED_IDX.with(|o| o.set(None));

        let scroll = ScrollHandle::new();
        let (_ent, wcx) = cx.add_window_view({
            let p = p.clone();
            let scroll = scroll.clone();
            move |_w, cx_app| {
                let fh = cx_app.focus_handle();
                SL_FH.with(|c| *c.borrow_mut() = Some(fh.clone()));
                SessionListHost { titles, haystacks, query: String::new(), p, scroll: scroll.clone(), cache: LoweredFilterCache::default(), fh }
            }
        });
        wcx.simulate_resize(gpui_kit::size(px(800.), px(600.)));
        for _ in 0..3 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }

        let rendered = SL_LAST_RENDERED.with(|c| c.get());
        assert!(rendered > 0 && rendered <= 40, "3000 sessions must instantiate <=40 rows, got {}", rendered);
        assert!(wcx.debug_bounds("sm-list-row-bounds-0").is_some());
        assert!(wcx.debug_bounds("sm-list-row-bounds-2999").is_none());

        // Focus list and press Down 150 times: selection advances, window follows, row 150 rendered & reachable.
        // Click container first to focus, then capture_key_down on focused list root.
        wcx.debug_bounds("sm-list-test-viewport").expect("list viewport bounds");
        let fh = SL_FH.with(|c| c.borrow().clone().unwrap());
        wcx.update(|w, cx_app| fh.focus(w, cx_app));
        for _ in 0..3 {
            wcx.update(|w, cx_app| crate::test_redraw(w, cx_app));
            wcx.run_until_parked();
        }
        for _ in 0..150 {
            wcx.simulate_keystrokes("down");
        }
        wcx.run_until_parked();
        for _ in 0..3 {
            wcx.update(|w, cx_app| crate::test_redraw(w, cx_app));
            wcx.run_until_parked();
        }
        assert_eq!(SL_SELECTED.with(|s| s.get()), 150, "150 Down keys move selection to index 150");
        assert!(wcx.debug_bounds("sm-list-row-bounds-150").is_some(), "selected row 150 is rendered in virtual window");
        wcx.simulate_keystrokes("up");
        wcx.run_until_parked();
        assert_eq!(SL_SELECTED.with(|s| s.get()), 149);
        wcx.simulate_keystrokes("enter");
        wcx.run_until_parked();
        assert_eq!(SL_OPENED_IDX.with(|o| o.get()), Some(149));

        // Clicking a visible row triggers open with original index.
        let b5 = wcx.debug_bounds("sm-list-row-bounds-150");
        assert!(b5.is_some());
        let _ = (Modifiers::default(), ScrollDelta::Lines(point(0.0, -1.0)), TouchPhase::Moved, ScrollSource::Pointer, ScrollEvent { position: point(px(0.), px(0.)), delta: ScrollDelta::Lines(point(0.0, -1.0)), modifiers: Modifiers::default(), touch_phase: TouchPhase::Moved, source: ScrollSource::Pointer });
        let b_click = b5.unwrap();
        wcx.simulate_click(b_click.center(), Modifiers::default());
        wcx.run_until_parked();
        assert_eq!(SL_OPENED_IDX.with(|o| o.get()), Some(150), "clicking visible row triggers open with original index");
        assert!(f32::from(scroll.offset().y) < -1000.0, "list must have scrolled down to selection");
    }
}
