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
    #[allow(dead_code)]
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
    static LAST_PALETTE_BRIDGE: RefCell<Option<(crate::theme::ThemePalette, Option<std::sync::Arc<crate::bridge_state::BridgeController>>)>> = const { RefCell::new(None) };
    static NAME_COPIED_AT: RefCell<Option<(&'static str, std::time::Instant)>> = const { RefCell::new(None) };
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
    LAST_PALETTE_BRIDGE.with(|r| *r.borrow_mut() = Some((p, bridge)));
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
    let bridge_for_render = cached.and_then(|(_, b)| b);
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

        let sp_export_html = target.session_path.clone();
        let sp_export_jsonl = target.session_path.clone();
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
                    "sm-btn-export-html", "download", "Export HTML", false,
                    p.c(&p.bg_card), p.c(&p.text_secondary), p.c(&p.border_subtle),
                    move |_ev, _w, cx| {
                        if let Some(sp) = sp_export_html.clone().filter(|p| !p.trim().is_empty()) {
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
}

/// Background pump for queued `SessionMgmtAction`s and stats requests. Call once per `app.rs` render frame.
/// Non-blocking: dispatches tracked RPCs only. Results are handled by `bridge_state` (for `sidebar.session.open`)
/// or by `handle_session_stats_detail` / `handle_session_mgmt_rpc_result` for modal action tags.
pub fn session_mgmt_pump_tick(app: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    // Also keep LAST_PALETTE_BRIDGE fresh so standalone `render_session_manager_modal` uses current theme & bridge.
    LAST_PALETTE_BRIDGE.with(|r| *r.borrow_mut() = Some((app.theme().clone(), app.bridge.clone())));

    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
    if !connected {
        // Keep queued actions and stats requests intact so offline UI never silently drops them.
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
                if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                    b.send_rpc_tracked(
                        "session.export",
                        json!({ "sessionPath": session_path, "format": format }),
                        Some(format!("session.export:{}", session_path)),
                    );
                    push_modal_toast(app, format!("Exporting session to {}...", format.to_uppercase()), "info");
                } else {
                    push_modal_toast(app, "Export failed: daemon bridge disconnected".into(), "error");
                }
            }
            SessionMgmtAction::RefreshStats { session_path, session_id } => {
                if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
                    send_stats_rpc(b, session_path.as_deref(), session_id.as_deref());
                }
            }
        }
    }
    let _ = cx;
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

/// Handle `session.export` / `session.delete_saved` tracked RPC responses from bridge_state pump.
/// Shows a toast with the exported file path on success, or an error toast (and rolls back optimistic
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
                let out = result.get("outputPath").and_then(Value::as_str).unwrap_or("(unknown path)");
                push_modal_toast(app, format!("Exported session to {}", out), "info");
            } else {
                push_modal_toast(
                    app,
                    format!("Session export failed: {}", error.unwrap_or("unknown error")),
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
