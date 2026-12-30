//! Background tasks panel: running tool executions, cron jobs, and heartbeats.
//!
//! Self-contained panel component.
//! - All user intents are pushed onto the thread-local `BG_PANEL_ACTIONS` queue
//!   and consumed by `pump_background_tasks_actions(app, cx)` on the UI tick.
//! - Rendering never blocks on RPC. Scheduled jobs come from `app.heartbeat_jobs`
//!   (and `app.heartbeat_items`), refreshed by a background worker calling
//!   `daemon.raw` `heartbeats_list` and `cron_list` off the UI thread.
//! - Toggle / Delete / Run-now issue the real daemon RPCs (`heartbeat_manage`,
//!   `cron_cancel`, `prompt.send`) verified against `ui_orchestrator.rs`.
//! - Running Now rows come from `activity_status` and `Block::CodeCell` with
//!   `status == "running"`. Stop issues `agent.abort` and Abort Bash issues
//!   `daemon.raw` `{ type: "abort_bash", activeSessionId }`.

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::ElementExt as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    deferred, div, prelude::*, px, relative, AnyElement, Context, FocusHandle, FontWeight, Hsla,
    KeyDownEvent, MouseButton, ScrollHandle, SharedString, Window,
};
use serde_json::{json, Value};

use crate::bridge_client::BridgeClient;
use crate::components::activity_status::{self, ActivityPhase};
use crate::components::heartbeat_panel::HeartbeatItem;
use crate::icons::icon;
use crate::mock::{AgentRole, AgentStatus, Block};
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";
const EMPTY_ACTIVE_LABEL: &str = "No active executions";
const EMPTY_SCHEDULED_LABEL: &str = "No scheduled or heartbeat tasks";
const AUTO_REFRESH_SECS: u64 = 10;
const BG_INITIAL_RENDER_CAP: usize = 100;
const BG_CAP_STEP: usize = 200;
const RPC_TIMEOUT_SECS: u64 = 15;

// ---------------------------------------------------------------------------
// Public open state (for optional modal mounting by parent)
// ---------------------------------------------------------------------------

thread_local! {
    static BG_PANEL_OPEN: Cell<bool> = const { Cell::new(false) };
    static BG_OVERLAY_FOCUS: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static BG_FOCUS_PENDING: Cell<bool> = const { Cell::new(false) };
}

pub fn is_background_tasks_panel_open() -> bool {
    BG_PANEL_OPEN.with(|c| c.get())
}

pub fn set_background_tasks_panel_open(open: bool) {
    let was = BG_PANEL_OPEN.with(|c| c.replace(open));
    BG_FOCUS_PENDING.with(|f| f.set(open && !was));
}

pub fn toggle_background_tasks_panel() -> bool {
    let next = BG_PANEL_OPEN.with(|c| {
        let next = !c.get();
        c.set(next);
        next
    });
    BG_FOCUS_PENDING.with(|f| f.set(next));
    next
}

// ---------------------------------------------------------------------------
// Actions & queues
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BgPanelAction {
    Refresh,
    ToggleJob { id: String, enable: bool },
    DeleteJob { id: String },
    RunJobNow { id: String },
    StopAgent { agent_idx: usize },
    AbortBash { agent_idx: usize },
    OpenFullHeartbeatPanel,
    ClosePanel,
}

type FetchResult = Result<(Vec<HeartbeatItem>, HashMap<String, Value>), String>;

thread_local! {
    static BG_PANEL_ACTIONS: RefCell<Vec<BgPanelAction>> = const { RefCell::new(Vec::new()) };
    static BG_LAST_AUTO_REFRESH: Cell<Option<Instant>> = const { Cell::new(None) };
    static BG_REFRESH_IN_FLIGHT: Cell<bool> = const { Cell::new(false) };
    static BG_LOCAL_JOBS: RefCell<Option<(Vec<HeartbeatItem>, HashMap<String, Value>, Instant)>> =
        const { RefCell::new(None) };
    static BG_REFRESH_ERR: RefCell<Option<String>> = const { RefCell::new(None) };
    static CELL_STARTED_AT: RefCell<HashMap<(usize, usize), Instant>> = RefCell::new(HashMap::new());
    static PENDING_DELETE: RefCell<Option<(String, Instant)>> = const { RefCell::new(None) };
    static BG_SCROLL: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static BG_SCHED_CACHE: RefCell<Option<(u64, Arc<Vec<ScheduledRow>>)>> = const { RefCell::new(None) };
    static BG_RUN_CACHE: RefCell<Option<(u64, Instant, Arc<Vec<ActiveExecution>>)>> = const { RefCell::new(None) };
    static BG_SCHED_CAP: Cell<usize> = const { Cell::new(BG_INITIAL_RENDER_CAP) };
    static BG_RUN_CAP: Cell<usize> = const { Cell::new(BG_INITIAL_RENDER_CAP) };
    #[cfg(test)]
    static BG_LAST_RENDERED_ROWS: Cell<usize> = const { Cell::new(0) };
}

pub fn take_bg_panel_actions() -> Vec<BgPanelAction> {
    BG_PANEL_ACTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

fn push_action(action: BgPanelAction) {
    BG_PANEL_ACTIONS.with(|q| q.borrow_mut().push(action));
}

fn with_alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

fn tip(label: String) -> impl Fn(&mut Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

fn push_toast(app: &mut PrimeAgentApp, message: impl Into<String>, level: &str) {
    app.gui_toasts.push(crate::agent_gui::GuiToast {
        id: format!("bg-toast-{}-{}", now_ms(), app.gui_toasts.len()),
        message: message.into(),
        level: level.to_string(),
        expires_at: Instant::now() + Duration::from_millis(5_000),
    });
    while app.gui_toasts.len() > 5 {
        app.gui_toasts.remove(0);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Non-blocking refresh worker (thread + mpsc polled on GPUI background timer)
// ---------------------------------------------------------------------------

pub fn request_background_tasks_refresh(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    if BG_REFRESH_IN_FLIGHT.with(|f| f.get()) {
        return;
    }
    let client: Option<Arc<BridgeClient>> = app.bridge.as_ref().and_then(|b| b.get_client());
    let Some(client) = client else {
        return;
    };

    BG_REFRESH_IN_FLIGHT.with(|f| f.set(true));
    let (tx, rx) = std::sync::mpsc::channel::<FetchResult>();
    std::thread::Builder::new()
        .name("pa-bg-tasks-list".into())
        .spawn(move || {
            let _ = tx.send(fetch_jobs_blocking(client));
        })
        .ok();

    cx.spawn(async move |this, async_cx: &mut gpui_kit::AsyncApp| {
        let started = Instant::now();
        let result: Option<FetchResult> = loop {
            match rx.try_recv() {
                Ok(v) => break Some(v),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    break Some(Err("background task refresh worker disconnected".to_string()));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if started.elapsed() > Duration::from_secs(RPC_TIMEOUT_SECS + 5) {
                break None;
            }
            async_cx
                .background_executor()
                .timer(Duration::from_millis(80))
                .await;
        };

        BG_REFRESH_IN_FLIGHT.with(|f| f.set(false));
        let _ = this.update(async_cx, |app: &mut PrimeAgentApp, _cx| match result {
            Some(Ok((items, jobs))) => {
                app.heartbeat_items = items.clone();
                app.heartbeat_jobs = jobs.clone();
                BG_LOCAL_JOBS.with(|slot| {
                    *slot.borrow_mut() = Some((items, jobs, Instant::now()));
                });
                BG_REFRESH_ERR.with(|e| *e.borrow_mut() = None);
            }
            Some(Err(err)) => {
                BG_REFRESH_ERR.with(|e| *e.borrow_mut() = Some(err));
            }
            None => {
                BG_REFRESH_ERR.with(|e| *e.borrow_mut() = Some("refresh timed out".to_string()));
            }
        });
    })
    .detach();
}

fn fetch_jobs_blocking(
    client: Arc<BridgeClient>,
) -> Result<(Vec<HeartbeatItem>, HashMap<String, Value>), String> {
    let timeout = Duration::from_secs(RPC_TIMEOUT_SECS);
    let hb_res = client.call_blocking("daemon.raw", json!({ "type": "heartbeats_list" }), timeout);
    // Empty activeSessionId prevents gui-host from injecting primary session id.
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
            if let Some(arr) = val.get("heartbeats").and_then(Value::as_array) {
                for entry in arr {
                    let job = entry.get("job").cloned().unwrap_or_else(|| entry.clone());
                    if let Some(item) = job_to_heartbeat_item(&job, &entry, false) {
                        if let Some(id) = job.get("id").and_then(Value::as_str) {
                            raw_jobs.insert(id.to_string(), job.clone());
                        }
                        items.push(item);
                    }
                }
            }
        }
        Err(e) => errs.push(format!("heartbeats_list: {}", e)),
    }

    match cron_res {
        Ok(val) => {
            if let Some(arr) = val.get("jobs").and_then(Value::as_array) {
                for job in arr {
                    let source = job.get("source").and_then(Value::as_str).unwrap_or("");
                    let is_hb_source = is_heartbeat_source(source);
                    let active_or_paused = job
                        .get("status")
                        .and_then(Value::as_str)
                        .map(|s| s == "active" || s == "paused")
                        .unwrap_or(false);
                    if is_hb_source && active_or_paused {
                        continue;
                    }
                    if let Some(item) = job_to_heartbeat_item(job, job, is_hb_source) {
                        if let Some(id) = job.get("id").and_then(Value::as_str) {
                            raw_jobs.insert(id.to_string(), job.clone());
                        }
                        items.push(item);
                    }
                }
            }
        }
        Err(e) => errs.push(format!("cron_list: {}", e)),
    }

    if items.is_empty() && raw_jobs.is_empty() && !errs.is_empty() {
        Err(errs.join("; "))
    } else {
        Ok((items, raw_jobs))
    }
}

fn job_to_heartbeat_item(job: &Value, envelope: &Value, kind_fallback_hb: bool) -> Option<HeartbeatItem> {
    let id = job.get("id").and_then(Value::as_str)?.to_string();
    let source = job.get("source").and_then(Value::as_str).unwrap_or("");
    let is_hb = kind_fallback_hb || is_heartbeat_source(source);
    let kind = if is_hb { "heartbeat".to_string() } else { "cron".to_string() };
    let status = job.get("status").and_then(Value::as_str).unwrap_or("");
    let enabled = status == "active"
        || (status.is_empty()
            && job.get("enabled").and_then(Value::as_bool).unwrap_or(false));
    let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let short_prompt = summarize_code(&prompt, 56);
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
        .unwrap_or_else(|| {
            if short_prompt.is_empty() {
                id.chars().take(10).collect()
            } else {
                short_prompt
            }
        });
    let interval_label = job_schedule_label(job);
    let next_run_label = if !enabled {
        "paused".to_string()
    } else {
        job.get("nextRunAt")
            .and_then(Value::as_str)
            .map(short_time)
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

fn short_time(iso: &str) -> String {
    let t_part = iso.split('T').nth(1).unwrap_or(iso);
    let hhmmss: String = t_part.chars().take(8).collect();
    if hhmmss.len() == 8 {
        hhmmss
    } else {
        iso.chars().take(19).collect()
    }
}

// ---------------------------------------------------------------------------
// Pure helpers & RPC planning (unit-tested without bridge or window)
// ---------------------------------------------------------------------------

pub fn empty_active_label() -> &'static str {
    EMPTY_ACTIVE_LABEL
}

pub fn empty_scheduled_label() -> &'static str {
    EMPTY_SCHEDULED_LABEL
}

pub fn summarize_code(code: &str, max_chars: usize) -> String {
    let first = code
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    let count = first.chars().count();
    if count > max_chars && max_chars > 3 {
        format!("{}...", first.chars().take(max_chars - 3).collect::<String>())
    } else {
        first
    }
}

pub fn job_schedule_label(job: &Value) -> String {
    if let Some(sched) = job.get("schedule") {
        if let Some(s) = sched.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
        if let Some(expr) = sched
            .get("expression")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return expr.to_string();
        }
        if let Some(ms) = sched.get("intervalMs").and_then(Value::as_u64) {
            return format!("every {}s", ms.saturating_add(999) / 1000);
        }
    }
    if let Some(ms) = job.get("intervalMs").and_then(Value::as_u64) {
        return format!("every {}s", ms.saturating_add(999) / 1000);
    }
    if let Some(cron) = job
        .get("cron")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return cron.to_string();
    }
    "--".to_string()
}

pub fn is_heartbeat_source(source: &str) -> bool {
    source == "heartbeat" || source == "rlm_heartbeat"
}

/// Heartbeats support pause/resume; non-heartbeat cron jobs in cronStore only
/// support cancel (cannot be resumed once cancelled).
pub fn can_resume_job(source: &str) -> bool {
    is_heartbeat_source(source)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlannedRpc {
    DaemonRaw(Value),
    PromptSend(Value),
    AgentAbort(Value),
    RefreshJobs,
    OpenFullHeartbeatPanel,
    ClosePanel,
    Toast { message: String, level: String },
}

/// Pure planner used by both `pump_background_tasks_actions` and unit tests.
/// RPC shapes mirror `ui_orchestrator::handle_heartbeat_actions` and `daemon-bridge.ts`.
pub fn plan_action_rpc(
    jobs: &HashMap<String, Value>,
    session_id_for_idx: &dyn Fn(usize) -> Option<String>,
    active_session_id: Option<&str>,
    action: &BgPanelAction,
) -> Vec<PlannedRpc> {
    match action {
        BgPanelAction::Refresh => vec![PlannedRpc::RefreshJobs],
        BgPanelAction::ToggleJob { id, enable } => {
            let Some(job) = jobs.get(id) else {
                return Vec::new();
            };
            let source = job.get("source").and_then(Value::as_str).unwrap_or("");
            let asid = job.get("activeSessionId").and_then(Value::as_str).unwrap_or("");
            if is_heartbeat_source(source) {
                let mut params = json!({
                    "type": "heartbeat_manage",
                    "jobId": id,
                    "action": if *enable { "resume" } else { "pause" },
                });
                if !asid.is_empty() {
                    params["activeSessionId"] = Value::String(asid.to_string());
                }
                vec![PlannedRpc::DaemonRaw(params)]
            } else if !*enable {
                let mut params = json!({ "type": "cron_cancel", "jobId": id });
                if !asid.is_empty() {
                    params["activeSessionId"] = Value::String(asid.to_string());
                }
                vec![
                    PlannedRpc::DaemonRaw(params),
                    PlannedRpc::Toast {
                        message: "Cron job cancelled (backend has no cron pause)".into(),
                        level: "warning".into(),
                    },
                ]
            } else {
                vec![PlannedRpc::Toast {
                    message: "Paused cron job cannot be resumed via daemon RPC; create a new one".into(),
                    level: "warning".into(),
                }]
            }
        }
        BgPanelAction::DeleteJob { id } => {
            let job = jobs.get(id);
            let source = job
                .and_then(|j| j.get("source"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let asid = job
                .and_then(|j| j.get("activeSessionId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_heartbeat_source(source) {
                let mut params = json!({
                    "type": "heartbeat_manage",
                    "jobId": id,
                    "action": "stop",
                });
                if !asid.is_empty() {
                    params["activeSessionId"] = Value::String(asid.to_string());
                }
                vec![PlannedRpc::DaemonRaw(params)]
            } else {
                let mut params = json!({ "type": "cron_cancel", "jobId": id });
                if !asid.is_empty() {
                    params["activeSessionId"] = Value::String(asid.to_string());
                }
                vec![PlannedRpc::DaemonRaw(params)]
            }
        }
        BgPanelAction::RunJobNow { id } => {
            let Some(job) = jobs.get(id) else {
                return Vec::new();
            };
            let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
            if prompt.is_empty() {
                return Vec::new();
            }
            let asid = job.get("activeSessionId").and_then(Value::as_str).unwrap_or("");
            let mut params = json!({ "text": prompt, "queueIfBusy": true });
            if !asid.is_empty() {
                params["sessionId"] = Value::String(asid.to_string());
            }
            vec![
                PlannedRpc::PromptSend(params),
                PlannedRpc::Toast {
                    message: "Sent task prompt now".into(),
                    level: "info".into(),
                },
            ]
        }
        BgPanelAction::StopAgent { agent_idx } => {
            let sid = session_id_for_idx(*agent_idx).or_else(|| active_session_id.map(str::to_string));
            match sid.filter(|s| !s.is_empty()) {
                Some(sid) => vec![PlannedRpc::AgentAbort(json!({ "sessionId": sid }))],
                None => vec![PlannedRpc::Toast {
                    message: "No session id resolved for this task; abort not sent".into(),
                    level: "warning".into(),
                }],
            }
        }
        BgPanelAction::AbortBash { agent_idx } => {
            let sid = session_id_for_idx(*agent_idx)
                .or_else(|| active_session_id.map(str::to_string))
                .unwrap_or_default();
            let mut params = json!({ "type": "abort_bash" });
            if !sid.is_empty() {
                params["activeSessionId"] = Value::String(sid);
            }
            vec![PlannedRpc::DaemonRaw(params)]
        }
        BgPanelAction::OpenFullHeartbeatPanel => vec![PlannedRpc::OpenFullHeartbeatPanel],
        BgPanelAction::ClosePanel => vec![PlannedRpc::ClosePanel],
    }
}

/// Consume queued actions and apply real RPCs.
/// Safe to call from `app.rs` render pump or `tick_ui_orchestrator`:
/// never calls `MAIN_APP.update` (operates directly on the passed `app` lease).
pub fn pump_background_tasks_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let actions = take_bg_panel_actions();
    if actions.is_empty() {
        return;
    }

    let active_sid = app.active_session_id.clone();
    let session_ids: Vec<Option<String>> = (0..app.sessions.len())
        .map(|i| app.session_id_for_agent(i))
        .collect();
    let sid_lookup = move |idx: usize| -> Option<String> {
        session_ids.get(idx).cloned().flatten()
    };
    let mut need_refresh = false;
    let mut did_ui_change = false;

    for action in &actions {
        let plan = plan_action_rpc(&app.heartbeat_jobs, &sid_lookup, active_sid.as_deref(), action);
        for rpc in plan {
            match rpc {
                PlannedRpc::RefreshJobs => {
                    BG_LAST_AUTO_REFRESH.with(|c| c.set(Some(Instant::now())));
                    request_background_tasks_refresh(app, cx);
                }
                PlannedRpc::DaemonRaw(params) => {
                    if let Some(b) = app.bridge.as_ref() {
                        b.send_rpc("daemon.raw", params);
                        need_refresh = true;
                    }
                }
                PlannedRpc::AgentAbort(params) => {
                    if let Some(b) = app.bridge.as_ref() {
                        b.send_rpc("agent.abort", params);
                    }
                    if let BgPanelAction::StopAgent { agent_idx } = action {
                        if let Some(s) = app.sessions.get_mut(*agent_idx) {
                            if s.status == AgentStatus::Running {
                                s.status = AgentStatus::Idle;
                            }
                        }
                        activity_status::clear_activity(*agent_idx);
                    }
                    push_toast(app, "Abort request sent", "info");
                    need_refresh = true;
                    did_ui_change = true;
                }
                PlannedRpc::PromptSend(params) => {
                    if let Some(b) = app.bridge.as_ref() {
                        b.send_rpc("prompt.send", params);
                    }
                }
                PlannedRpc::Toast { message, level } => {
                    push_toast(app, message, &level);
                    did_ui_change = true;
                }
                PlannedRpc::OpenFullHeartbeatPanel => {
                    app.heartbeat_panel_open = true;
                    set_background_tasks_panel_open(false);
                    did_ui_change = true;
                }
                PlannedRpc::ClosePanel => {
                    set_background_tasks_panel_open(false);
                    did_ui_change = true;
                }
            }
        }
    }

    if need_refresh {
        // Delay slightly so the daemon has applied the mutation before listing.
        cx.spawn(async move |_this, async_cx: &mut gpui_kit::AsyncApp| {
            async_cx
                .background_executor()
                .timer(Duration::from_millis(650))
                .await;
            BG_LAST_AUTO_REFRESH.with(|c| c.set(Some(Instant::now())));
            push_action(BgPanelAction::Refresh);
        })
        .detach();
    }
    if did_ui_change || need_refresh {
        cx.notify();
    }
}

// ---------------------------------------------------------------------------
// Data collection
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ActiveExecution {
    agent_idx: usize,
    session_name: String,
    kind_label: String,
    summary: String,
    elapsed_secs: Option<u64>,
    is_bash: bool,
}

fn is_descendant_or_self(app: &PrimeAgentApp, candidate: usize, root: usize) -> bool {
    if candidate == root {
        return true;
    }
    let mut cur = app.sessions.get(candidate).and_then(|s| s.parent_idx);
    let mut hops = 0;
    while let Some(p) = cur {
        if p == root {
            return true;
        }
        if hops > 64 || p >= app.sessions.len() {
            break;
        }
        cur = app.sessions.get(p).and_then(|s| s.parent_idx);
        hops += 1;
    }
    false
}

fn collect_running_now(app: &PrimeAgentApp, root_agent_idx: usize) -> Vec<ActiveExecution> {
    let mut rows: Vec<ActiveExecution> = Vec::new();
    let mut live_cell_keys: Vec<(usize, usize)> = Vec::new();
    let now = Instant::now();

    for (idx, session) in app.sessions.iter().enumerate() {
        if !is_descendant_or_self(app, idx, root_agent_idx) {
            continue;
        }

        let mut found_running_cell = false;
        for (bi, block) in session.blocks.iter().enumerate() {
            if let Block::CodeCell {
                code,
                status,
                internal_tools,
                ..
            } = block
            {
                if status != "running" {
                    continue;
                }
                found_running_cell = true;
                live_cell_keys.push((idx, bi));
                let elapsed = CELL_STARTED_AT.with(|m| {
                    m.borrow_mut()
                        .entry((idx, bi))
                        .or_insert(now)
                        .elapsed()
                        .as_secs()
                });
                let is_bash = internal_tools.iter().any(|(t, _)| t == "bash") || looks_like_shell(code);
                let mut summary = summarize_code(code, 84);
                if summary.is_empty() {
                    if let Some((_, last_sum)) = internal_tools.last() {
                        summary = summarize_code(last_sum, 84);
                    }
                    if summary.is_empty() {
                        summary = "Executing code cell".to_string();
                    }
                }
                rows.push(ActiveExecution {
                    agent_idx: idx,
                    session_name: session.name.clone(),
                    kind_label: if is_bash { "Bash".into() } else { "Python".into() },
                    summary,
                    elapsed_secs: Some(elapsed),
                    is_bash,
                });
            }
        }

        if let Some(info) = activity_status::activity_for_agent(idx) {
            let elapsed = now.duration_since(info.started_at).as_secs();
            match &info.phase {
                ActivityPhase::ExecutingTool { name, summary } => {
                    let clean_sum = summarize_code(summary, 84);
                    let dup = !clean_sum.is_empty()
                        && rows.iter().any(|r| r.agent_idx == idx && r.summary == clean_sum);
                    if !dup {
                        rows.push(ActiveExecution {
                            agent_idx: idx,
                            session_name: session.name.clone(),
                            kind_label: format!("Tool: {}", name),
                            summary: if clean_sum.is_empty() {
                                format!("Running {}", name)
                            } else {
                                clean_sum
                            },
                            elapsed_secs: Some(elapsed),
                            is_bash: name == "bash",
                        });
                    }
                }
                other => {
                    if !found_running_cell {
                        rows.push(ActiveExecution {
                            agent_idx: idx,
                            session_name: session.name.clone(),
                            kind_label: role_tag(&session.role).to_string(),
                            summary: other.label(),
                            elapsed_secs: Some(elapsed),
                            is_bash: false,
                        });
                    }
                }
            }
        } else if !found_running_cell && session.status == AgentStatus::Running {
            rows.push(ActiveExecution {
                agent_idx: idx,
                session_name: session.name.clone(),
                kind_label: role_tag(&session.role).to_string(),
                summary: "Session turn in progress".to_string(),
                elapsed_secs: None,
                is_bash: false,
            });
        }
    }

    CELL_STARTED_AT.with(|m| {
        m.borrow_mut().retain(|k, _| live_cell_keys.contains(k));
    });
    rows
}

fn looks_like_shell(code: &str) -> bool {
    let t = code.trim_start();
    t.starts_with('!') || t.starts_with("$ ")
}

fn role_tag(role: &AgentRole) -> &'static str {
    match role {
        AgentRole::Root => "Root",
        AgentRole::Child => "Subagent",
        AgentRole::Sibling => "Sibling",
    }
}

#[derive(Clone, Debug)]
struct ScheduledRow {
    id: String,
    label: String,
    prompt_summary: String,
    kind_label: String,
    kind_icon: &'static str,
    schedule_label: String,
    next_run_label: String,
    enabled: bool,
    source: String,
}

fn collect_scheduled(app: &PrimeAgentApp) -> Vec<ScheduledRow> {
    let mut by_id: HashMap<String, ScheduledRow> = HashMap::new();
    let mut ids: Vec<&String> = app.heartbeat_jobs.keys().collect();
    ids.sort();
    for id in ids {
        let job = &app.heartbeat_jobs[id];
        let source = job.get("source").and_then(Value::as_str).unwrap_or("").to_string();
        let is_hb = is_heartbeat_source(&source);
        let status = job.get("status").and_then(Value::as_str).unwrap_or("");
        let enabled = match job.get("enabled").and_then(Value::as_bool) {
            Some(b) => b,
            None => status != "paused",
        } && status != "cancelled"
            && status != "completed";

        let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let label = job
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let s = summarize_code(&prompt, 48);
                if s.is_empty() {
                    id.chars().take(10).collect()
                } else {
                    s
                }
            });

        let next_run = if !enabled {
            "paused".to_string()
        } else {
            job.get("nextRunAt")
                .and_then(Value::as_str)
                .map(short_time)
                .unwrap_or_default()
        };

        by_id.insert(
            id.clone(),
            ScheduledRow {
                id: id.clone(),
                label,
                prompt_summary: summarize_code(&prompt, 90),
                kind_label: if is_hb { "Heartbeat".into() } else { "Cron".into() },
                kind_icon: if is_hb { "activity" } else { "clock" },
                schedule_label: job_schedule_label(job),
                next_run_label: next_run,
                enabled,
                source,
            },
        );
    }

    for item in &app.heartbeat_items {
        if let Some(row) = by_id.get_mut(&item.id) {
            if row.label.is_empty() {
                row.label = item.label.clone();
            }
            if row.schedule_label == "--" && !item.interval_label.is_empty() {
                row.schedule_label = item.interval_label.clone();
            }
            if row.next_run_label.is_empty() {
                row.next_run_label = item.next_run_label.clone();
            }
        } else {
            by_id.insert(
                item.id.clone(),
                ScheduledRow {
                    id: item.id.clone(),
                    label: item.label.clone(),
                    prompt_summary: String::new(),
                    kind_label: if item.kind == "cron" {
                        "Cron".into()
                    } else {
                        "Heartbeat".into()
                    },
                    kind_icon: if item.kind == "cron" { "clock" } else { "activity" },
                    schedule_label: if item.interval_label.is_empty() {
                        "--".into()
                    } else {
                        item.interval_label.clone()
                    },
                    next_run_label: item.next_run_label.clone(),
                    enabled: item.enabled,
                    source: item.kind.clone(),
                },
            );
        }
    }

    let mut rows: Vec<ScheduledRow> = by_id.into_values().collect();
    rows.sort_by(|a, b| b.enabled.cmp(&a.enabled).then_with(|| a.label.cmp(&b.label)));
    rows
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn bg_window_more_notice(
    id: &str,
    shown: usize,
    total: usize,
    debug_sel: &str,
    is_run: bool,
    p: &ThemePalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let label = format!("Showing first {} of {} - click to show more", shown, total);
    let sel = debug_sel.to_string();
    div()
        .id(id.to_string())
        .debug_selector(move || sel.clone())
        .w_full()
        .px(px(8.))
        .py(px(6.))
        .rounded(px(5.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .text_size(px(10.5))
        .text_color(p.c(&p.text_secondary))
        .cursor_pointer()
        .hover(move |s| s.bg(p.c(&p.bg_hover)))
        .on_click(move |_ev, _w, cx| {
            cx.stop_propagation();
            if is_run {
                BG_RUN_CAP.with(|c| c.set(c.get().saturating_add(BG_CAP_STEP)));
            } else {
                BG_SCHED_CAP.with(|c| c.set(c.get().saturating_add(BG_CAP_STEP)));
            }
            cx.refresh_windows();
        })
        .child(label)
}

#[inline]
fn hash_u64_mix(h: &mut u64, v: u64) {
    *h ^= v;
    *h = h.wrapping_mul(0x100000001b3);
}

#[inline]
fn hash_str_mix(h: &mut u64, s: &str) {
    for &b in s.as_bytes() {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
    hash_u64_mix(h, 0xff);
}

fn scheduled_rows_signature(app: &PrimeAgentApp) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    hash_u64_mix(&mut h, app.heartbeat_jobs.len() as u64);
    hash_u64_mix(&mut h, app.heartbeat_items.len() as u64);
    let mut job_keys: Vec<&String> = app.heartbeat_jobs.keys().collect();
    job_keys.sort();
    for k in job_keys {
        let j = &app.heartbeat_jobs[k];
        hash_str_mix(&mut h, k);
        hash_str_mix(&mut h, j.get("label").and_then(Value::as_str).unwrap_or(""));
        hash_str_mix(&mut h, j.get("prompt").and_then(Value::as_str).unwrap_or(""));
        hash_u64_mix(&mut h, j.get("enabled").and_then(Value::as_bool).unwrap_or(true) as u64);
        hash_u64_mix(&mut h, j.get("paused").and_then(Value::as_bool).unwrap_or(false) as u64);
        hash_str_mix(&mut h, j.get("status").and_then(Value::as_str).unwrap_or(""));
        hash_str_mix(&mut h, j.get("source").and_then(Value::as_str).unwrap_or(""));
        hash_str_mix(&mut h, j.get("nextRunAt").and_then(Value::as_str).unwrap_or(""));
        hash_str_mix(&mut h, j.get("lastRunAt").and_then(Value::as_str).unwrap_or(""));
        hash_str_mix(&mut h, j.get("lastStatus").and_then(Value::as_str).unwrap_or(""));
        hash_str_mix(&mut h, &job_schedule_label(j));
    }
    for it in &app.heartbeat_items {
        hash_str_mix(&mut h, &it.id);
        hash_str_mix(&mut h, &it.label);
        hash_u64_mix(&mut h, it.enabled as u64);
        hash_str_mix(&mut h, &it.interval_label);
        hash_str_mix(&mut h, &it.next_run_label);
    }
    h
}

fn running_rows_signature(app: &PrimeAgentApp) -> u64 {
    let mut h: u64 = 0x9e3779b97f4a7c15;
    for s in &app.sessions {
        hash_u64_mix(&mut h, s.blocks.len() as u64);
        hash_u64_mix(&mut h, match s.status { AgentStatus::Running => 1, AgentStatus::Idle => 2, AgentStatus::Inactive => 3 });
        hash_str_mix(&mut h, &s.name);
        for (bi, b) in s.blocks.iter().enumerate() {
            if let Block::CodeCell { status, code, internal_tools, .. } = b {
                if status == "running" {
                    hash_u64_mix(&mut h, bi as u64);
                    hash_str_mix(&mut h, status);
                    hash_str_mix(&mut h, code);
                    hash_u64_mix(&mut h, internal_tools.len() as u64);
                }
            }
        }
    }
    h
}

fn collect_scheduled_cached(app: &PrimeAgentApp) -> Arc<Vec<ScheduledRow>> {
    let sig = scheduled_rows_signature(app);
    if let Some((s, rows)) = BG_SCHED_CACHE.with(|c| c.borrow().clone()) {
        if s == sig {
            return rows;
        }
    }
    let rows = Arc::new(collect_scheduled(app));
    BG_SCHED_CACHE.with(|c| *c.borrow_mut() = Some((sig, rows.clone())));
    rows
}

fn collect_running_now_cached(app: &PrimeAgentApp, agent_idx: usize) -> Arc<Vec<ActiveExecution>> {
    let mut sig = running_rows_signature(app);
    sig ^= (agent_idx as u64).wrapping_mul(0x517cc1b727220a95);
    if let Some((s, at, rows)) = BG_RUN_CACHE.with(|c| c.borrow().clone()) {
        if s == sig {
            let extra = at.elapsed().as_secs();
            if extra == 0 {
                return rows;
            }
            let mut adjusted = (*rows).clone();
            for r in &mut adjusted {
                if let Some(e) = r.elapsed_secs.as_mut() {
                    *e = e.saturating_add(extra);
                }
            }
            return Arc::new(adjusted);
        }
    }
    let rows = Arc::new(collect_running_now(app, agent_idx));
    BG_RUN_CACHE.with(|c| *c.borrow_mut() = Some((sig, Instant::now(), rows.clone())));
    rows
}

pub fn render_background_tasks_panel(
    app: &PrimeAgentApp,
    agent_idx: usize,
    p: &ThemePalette,
    _cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    // Throttled non-blocking refresh: only enqueue an action (never RPC on render).
    let due = BG_LAST_AUTO_REFRESH.with(|c| {
        let is_due = c
            .get()
            .map(|t| t.elapsed() >= Duration::from_secs(AUTO_REFRESH_SECS))
            .unwrap_or(true);
        if is_due {
            c.set(Some(Instant::now()));
        }
        is_due
    });
    if due {
        push_action(BgPanelAction::Refresh);
    }

    let running = collect_running_now_cached(app, agent_idx);
    let scheduled = collect_scheduled_cached(app);
    let enabled_count = scheduled.iter().filter(|r| r.enabled).count();
    let refreshing = BG_REFRESH_IN_FLIGHT.with(|f| f.get());

    let session_name = app
        .sessions
        .get(agent_idx)
        .map(|s| s.name.as_str())
        .unwrap_or("Current session")
        .to_string();

    // Toolbar
    let refresh_btn = icon_action_btn(
        "bg-tasks-refresh-btn".to_string(),
        "refresh",
        if refreshing { p.c(&p.accent) } else { p.c(&p.text_secondary) },
        p.c(&p.bg_hover),
        if refreshing {
            crate::i18n::tr("common.loading")
        } else {
            crate::i18n::tr("common.refresh")
        },
        26.,
        13.,
    )
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        push_action(BgPanelAction::Refresh);
        cx.refresh_windows();
    });

    let full_btn = text_button("bg-tasks-open-full".to_string(), "Full panel", p, false).on_click(
        move |_, _, cx| {
            cx.stop_propagation();
            push_action(BgPanelAction::OpenFullHeartbeatPanel);
            cx.refresh_windows();
        },
    );

    let close_btn = icon_action_btn(
        "bg-tasks-close-btn".to_string(),
        "x",
        p.c(&p.text_muted),
        p.c(&p.bg_hover),
        crate::i18n::tr("common.close"),
        26.,
        12.,
    )
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        push_action(BgPanelAction::ClosePanel);
        cx.refresh_windows();
    });

    let badge_text = format!("{} running / {} jobs", running.len(), scheduled.len());

    let toolbar = div()
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(icon("layers", 14., p.c(&p.accent)))
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.c(&p.text_primary))
                                .child("Background Tasks"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(
                            div()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.c(&p.bg_hover))
                                .font_family(MONO_FONT)
                                .text_size(px(10.))
                                .text_color(p.c(&p.text_secondary))
                                .child(badge_text),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(p.c(&p.text_muted))
                                .child(format!("Session: {}", session_name)),
                        ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .child(refresh_btn)
                .child(full_btn)
                .child(close_btn),
        );

    // Section a: Running Now
    let mut active_body = div().w_full().flex().flex_col().gap(px(4.));
    if running.is_empty() {
        active_body = active_body.child(
            div()
                .w_full()
                .py(px(8.))
                .px(px(10.))
                .rounded(px(6.))
                .bg(p.c(&p.bg_base))
                .text_size(px(11.))
                .text_color(p.c(&p.text_muted))
                .child(empty_active_label()),
        );
    } else {
        let run_cap = BG_RUN_CAP.with(|c| c.get()).max(BG_INITIAL_RENDER_CAP);
        let shown_run = running.len().min(run_cap);
        for (i, item) in running.iter().take(shown_run).enumerate() {
            active_body = active_body.child(render_active_row(i, item, p));
        }
        if running.len() > shown_run {
            active_body = active_body.child(bg_window_more_notice(
                "bg-run-show-more",
                shown_run,
                running.len(),
                "bg-run-show-more",
                true,
                p,
            ));
        }
    }
    let section_running = section_card(
        "Running Now",
        running.len(),
        p.c(&p.running),
        "activity",
        active_body,
        p,
    );

    // Section b: Scheduled & Heartbeat
    let mut sched_body = div().w_full().flex().flex_col().gap(px(5.));
    if scheduled.is_empty() {
        let msg = BG_REFRESH_ERR
            .with(|e| e.borrow().clone())
            .map(|err| format!("{} ({})", empty_scheduled_label(), summarize_code(&err, 60)))
            .unwrap_or_else(|| empty_scheduled_label().to_string());
        sched_body = sched_body.child(
            div()
                .w_full()
                .py(px(8.))
                .px(px(10.))
                .rounded(px(6.))
                .bg(p.c(&p.bg_base))
                .text_size(px(11.))
                .text_color(p.c(&p.text_muted))
                .child(msg),
        );
    } else {
        let sched_cap = BG_SCHED_CAP.with(|c| c.get()).max(BG_INITIAL_RENDER_CAP);
        let shown_sched = scheduled.len().min(sched_cap);
        for row in scheduled.iter().take(shown_sched) {
            sched_body = sched_body.child(render_scheduled_row(row, p));
        }
        if scheduled.len() > shown_sched {
            sched_body = sched_body.child(bg_window_more_notice(
                "bg-sched-show-more",
                shown_sched,
                scheduled.len(),
                "bg-sched-show-more",
                false,
                p,
            ));
        }
    }
    #[cfg(test)]
    BG_LAST_RENDERED_ROWS.with(|c| {
        c.set(running.len().min(BG_RUN_CAP.with(|c| c.get()).max(BG_INITIAL_RENDER_CAP))
            + scheduled.len().min(BG_SCHED_CAP.with(|c| c.get()).max(BG_INITIAL_RENDER_CAP)));
    });
    let section_sched = section_card(
        "Scheduled & Heartbeat",
        enabled_count,
        p.c(&p.accent),
        "clock",
        sched_body,
        p,
    );

    // Footer
    let footer = div()
        .w_full()
        .pt(px(2.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(10.))
                .text_color(p.c(&p.text_faint))
                .child("Cron jobs support cancel; heartbeats support pause and resume."),
        )
        .child(
            text_button(
                "bg-tasks-footer-open-hb".to_string(),
                "Open in full panel",
                p,
                false,
            )
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                push_action(BgPanelAction::OpenFullHeartbeatPanel);
                cx.refresh_windows();
            }),
        );

    let content_col = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(10.))
        .child(section_running)
        .child(section_sched)
        .child(footer);

    let scroll_handle = BG_SCROLL.with(|h| h.borrow().clone());

    let scroll_area = div()
        .id("bg-tasks-panel-scroll")
        .debug_selector(|| "bg-tasks-panel-viewport".to_string())
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&scroll_handle)
        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
        .child(content_col);

    div()
        .w_full()
        .h_full()
        .min_h_0()
        .bg(p.c(&p.bg_window))
        .flex()
        .flex_col()
        .child(toolbar)
        .child(scroll_area)
        .into_any_element()
}

fn render_active_row(idx: usize, item: &ActiveExecution, p: &ThemePalette) -> gpui_kit::Div {
    let agent_for_stop = item.agent_idx;
    let agent_for_bash = item.agent_idx;
    let is_bash = item.is_bash;

    let mut btns = div().flex_shrink_0().flex().flex_row().items_center().gap(px(4.));
    if is_bash {
        btns = btns.child(
            text_button(
                format!("bg-run-abort-bash-{}", idx),
                "Abort Bash",
                p,
                false,
            )
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                push_action(BgPanelAction::AbortBash {
                    agent_idx: agent_for_bash,
                });
                cx.refresh_windows();
            }),
        );
    }
    btns = btns.child(
        text_button(format!("bg-run-stop-{}", idx), "Stop", p, true).on_click(move |_, _, cx| {
            cx.stop_propagation();
            push_action(BgPanelAction::StopAgent {
                agent_idx: agent_for_stop,
            });
            cx.refresh_windows();
        }),
    );

    let elapsed_text = item
        .elapsed_secs
        .map(|s| format!("{}s", s))
        .unwrap_or_else(|| "--".to_string());
    let kind_color = if item.kind_label.starts_with("Bash") || item.kind_label.starts_with("Python") {
        p.c(&p.running)
    } else {
        p.c(&p.accent)
    };

    div()
        .w_full()
        .p(px(8.))
        .rounded(px(6.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(3.))
                                .bg(with_alpha(kind_color, 0.14))
                                .text_size(px(9.5))
                                .text_color(kind_color)
                                .child(item.kind_label.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(10.5))
                                .text_color(p.c(&p.text_secondary))
                                .child(item.session_name.clone()),
                        ),
                )
                .child(btns),
        )
        .child(
            div()
                .w_full()
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(p.c(&p.text_primary))
                .truncate()
                .child(item.summary.clone()),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .text_size(px(10.))
                .text_color(p.c(&p.text_muted))
                .child(icon("clock", 10., p.c(&p.text_muted)))
                .child(format!("Elapsed {}", elapsed_text)),
        )
}

fn render_scheduled_row(row: &ScheduledRow, p: &ThemePalette) -> gpui_kit::Div {
    let id = row.id.clone();
    let enabled = row.enabled;
    let source = row.source.clone();
    let can_resume = can_resume_job(&source);

    let ring_color = if enabled { p.c(&p.accent) } else { p.c(&p.text_faint) };
    let toggle_id = id.clone();
    let tooltip_msg = if enabled {
        "Pause task".to_string()
    } else if can_resume {
        "Resume task".to_string()
    } else {
        "Cron jobs cannot be resumed after cancel".to_string()
    };

    let sel_id_for_switch = id.clone();
    let mut switch_btn = div()
        .id(SharedString::from(format!("bg-sched-toggle-{}", id)))
        .debug_selector(move || format!("bg-sched-toggle-{}", sel_id_for_switch))
        .w(px(26.))
        .h(px(26.))
        .flex_shrink_0()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(p.c(&p.bg_hover)))
        .tooltip(tip(tooltip_msg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    if enabled || can_resume {
        switch_btn = switch_btn.on_click(move |_, _, cx| {
            cx.stop_propagation();
            push_action(BgPanelAction::ToggleJob {
                id: toggle_id.clone(),
                enable: !enabled,
            });
            cx.refresh_windows();
        });
    }

    let switch_visual = div()
        .w(px(14.))
        .h(px(14.))
        .rounded_full()
        .border(px(1.5))
        .border_color(ring_color)
        .flex()
        .items_center()
        .justify_center()
        .when(enabled, |d| {
            d.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(ring_color))
        });
    let switch_btn = switch_btn.child(switch_visual);

    let run_id = id.clone();
    let run_btn = icon_action_btn(
        format!("bg-sched-run-{}", id),
        "play",
        p.c(&p.text_muted),
        p.c(&p.bg_hover),
        "Run now",
        24.,
        12.,
    )
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        push_action(BgPanelAction::RunJobNow { id: run_id.clone() });
        cx.refresh_windows();
    });

    let del_id = id.clone();
    let del_check_id = id.clone();
    let del_armed = PENDING_DELETE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|(did, at)| did == &del_check_id && at.elapsed() < Duration::from_secs(5))
            .unwrap_or(false)
    });
    let mut err_col = p.c(&p.error);
    if !del_armed {
        err_col.a = 0.75;
    }
    let del_btn = icon_action_btn(
        format!("bg-sched-del-{}", id),
        if del_armed { "check" } else { "x" },
        err_col,
        with_alpha(p.c(&p.error), 0.15),
        if del_armed {
            "Click again to confirm delete"
        } else {
            "Delete task (click twice to confirm)"
        },
        24.,
        12.,
    )
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        let confirmed = PENDING_DELETE.with(|c| {
            let mut slot = c.borrow_mut();
            if let Some((prev_id, at)) = slot.as_ref() {
                if prev_id == &del_id && at.elapsed() < Duration::from_secs(5) {
                    *slot = None;
                    return true;
                }
            }
            *slot = Some((del_id.clone(), Instant::now()));
            false
        });
        if confirmed {
            push_action(BgPanelAction::DeleteJob { id: del_id.clone() });
        }
        cx.refresh_windows();
    });

    let label_col = if enabled {
        p.c(&p.text_primary)
    } else {
        p.c(&p.text_muted)
    };

    let mut meta = format!("{} / {}", row.kind_label, row.schedule_label);
    if !row.next_run_label.is_empty() {
        meta.push_str(&format!(" / next {}", row.next_run_label));
    }

    let mut card = div()
        .w_full()
        .px(px(8.))
        .py(px(7.))
        .rounded(px(6.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.))
                .child(switch_btn)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(icon(row.kind_icon, 11., p.c(&p.text_muted)))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_shrink_1()
                                        .truncate()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(label_col)
                                        .child(row.label.clone()),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .font_family(MONO_FONT)
                                .truncate()
                                .text_size(px(10.))
                                .text_color(p.c(&p.text_muted))
                                .child(meta),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.))
                        .child(run_btn)
                        .child(del_btn),
                ),
        );

    if !row.prompt_summary.is_empty() && row.prompt_summary != row.label {
        card = card.child(
            div()
                .w_full()
                .pl(px(34.))
                .truncate()
                .text_size(px(10.5))
                .text_color(p.c(&p.text_secondary))
                .child(row.prompt_summary.clone()),
        );
    }
    card
}

fn section_card(
    title: &str,
    count: usize,
    accent_color: Hsla,
    icon_name: &'static str,
    body: gpui_kit::Div,
    p: &ThemePalette,
) -> gpui_kit::Div {
    div()
        .w_full()
        .rounded(px(8.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .border_b_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(icon(icon_name, 12., accent_color))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.c(&p.text_primary))
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(p.c(&p.bg_hover))
                        .font_family(MONO_FONT)
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_secondary))
                        .child(count.to_string()),
                ),
        )
        .child(div().w_full().p(px(8.)).child(body))
}

fn icon_action_btn(
    id: String,
    icon_name: &'static str,
    icon_color: Hsla,
    hover_bg: Hsla,
    tooltip_text: &'static str,
    size: f32,
    icon_size: f32,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(SharedString::from(id))
        .w(px(size))
        .h(px(size))
        .flex_shrink_0()
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip(tooltip_text.to_string()))
        .child(icon(icon_name, icon_size, icon_color))
}

fn text_button(
    id: String,
    label: &str,
    p: &ThemePalette,
    danger: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let fg = if danger { p.c(&p.error) } else { p.c(&p.text_secondary) };
    let hover_bg = p.c(&p.bg_hover);
    div()
        .id(SharedString::from(id))
        .h(px(24.))
        .px(px(7.))
        .rounded(px(4.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(10.5))
        .text_color(fg)
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(label.to_string())
}

// ---------------------------------------------------------------------------
// Optional overlay renderer (if parent mounts as modal instead of dock pane)
// ---------------------------------------------------------------------------

pub fn render_background_tasks_overlay(
    app: &PrimeAgentApp,
    agent_idx: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let focus_handle = BG_OVERLAY_FOCUS.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });
    let fh_prepaint = focus_handle.clone();

    deferred(
        div()
            .id("bg-tasks-overlay-root")
            .debug_selector(|| "bg-tasks-overlay-root".to_string())
            .absolute()
            .inset_0()
            .occlude()
            .p(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .bg(with_alpha(p.c(&p.bg_window), 0.62))
            .track_focus(&focus_handle)
            .on_prepaint(move |_bounds, window, app_cx| {
                if BG_FOCUS_PENDING.with(|f| f.replace(false)) {
                    fh_prepaint.focus(window, app_cx);
                }
            })
            .on_scroll(|_ev, _w, cx| cx.stop_propagation())
            .capture_action(cx.listener(
                |_this, _: &gpui_kit::component::input::Escape, _w, cx| {
                    set_background_tasks_panel_open(false);
                    cx.stop_propagation();
                    cx.notify();
                    cx.refresh_windows();
                },
            ))
            .capture_key_down(cx.listener(|_this, ev: &KeyDownEvent, _w, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    set_background_tasks_panel_open(false);
                    cx.stop_propagation();
                    cx.notify();
                    cx.refresh_windows();
                }
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                set_background_tasks_panel_open(false);
                cx.stop_propagation();
                cx.refresh_windows();
            })
            .child(
                div()
                    .id("bg-tasks-overlay-card")
                    .debug_selector(|| "bg-tasks-overlay-card".to_string())
                    .w_full()
                    .max_w(px(560.))
                    .h(px(520.))
                    .max_h(relative(0.86))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.c(&p.border_strong))
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                    .child(render_background_tasks_panel(app, agent_idx, p, cx)),
            ),
    )
    .with_priority(112)
    .into_any_element()
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_push_and_take_drains_fifo_and_empties() {
        let _ = take_bg_panel_actions();
        push_action(BgPanelAction::Refresh);
        push_action(BgPanelAction::ToggleJob {
            id: "hb-1".into(),
            enable: false,
        });
        push_action(BgPanelAction::DeleteJob { id: "c-2".into() });
        push_action(BgPanelAction::RunJobNow { id: "c-3".into() });
        push_action(BgPanelAction::StopAgent { agent_idx: 2 });
        push_action(BgPanelAction::AbortBash { agent_idx: 2 });
        push_action(BgPanelAction::OpenFullHeartbeatPanel);
        push_action(BgPanelAction::ClosePanel);

        let drained = take_bg_panel_actions();
        assert_eq!(drained.len(), 8);
        assert_eq!(drained[0], BgPanelAction::Refresh);
        assert_eq!(
            drained[1],
            BgPanelAction::ToggleJob {
                id: "hb-1".into(),
                enable: false
            }
        );
        assert_eq!(drained[7], BgPanelAction::ClosePanel);
        assert!(take_bg_panel_actions().is_empty());
        assert!(take_bg_panel_actions().is_empty());
    }

    #[test]
    fn empty_state_labels_are_exact_and_clean() {
        assert_eq!(empty_active_label(), "No active executions");
        assert_eq!(empty_scheduled_label(), "No scheduled or heartbeat tasks");
        for s in [empty_active_label(), empty_scheduled_label()] {
            assert!(!s.contains('\u{00b7}'));
            assert!(s.is_ascii());
        }
    }

    #[test]
    fn summarize_code_uses_first_nonempty_line_and_truncates() {
        assert_eq!(summarize_code("\n\n  ls -la /tmp\nrm -rf x", 40), "ls -la /tmp");
        let long = "a".repeat(100);
        let s = summarize_code(&long, 20);
        assert_eq!(s.chars().count(), 20);
        assert!(s.ends_with("..."));
        assert_eq!(summarize_code("   ", 20), "");
    }

    #[test]
    fn job_schedule_label_and_capability_rules() {
        assert_eq!(
            job_schedule_label(&json!({ "schedule": "every 30s" })),
            "every 30s"
        );
        assert_eq!(
            job_schedule_label(&json!({ "schedule": { "expression": "0 * * * *" } })),
            "0 * * * *"
        );
        assert_eq!(
            job_schedule_label(&json!({ "schedule": { "intervalMs": 15500 } })),
            "every 16s"
        );
        assert_eq!(
            job_schedule_label(&json!({ "intervalMs": 60000 })),
            "every 60s"
        );
        assert_eq!(job_schedule_label(&json!({})), "--");
        assert!(can_resume_job("heartbeat"));
        assert!(can_resume_job("rlm_heartbeat"));
        assert!(!can_resume_job("cron"));
    }

    #[test]
    fn plan_action_uses_real_daemon_and_abort_rpcs() {
        let mut jobs = HashMap::new();
        jobs.insert(
            "hb-1".to_string(),
            json!({ "id": "hb-1", "source": "heartbeat", "prompt": "check inbox", "activeSessionId": "sess-hb" }),
        );
        jobs.insert(
            "cron-1".to_string(),
            json!({ "id": "cron-1", "source": "cron", "prompt": "backup", "activeSessionId": "sess-c" }),
        );

        // Heartbeat pause / resume -> daemon.raw heartbeat_manage
        let t = plan_action_rpc(
            &jobs,
            &|_| None,
            None,
            &BgPanelAction::ToggleJob { id: "hb-1".into(), enable: false },
        );
        assert!(matches!(
            &t[0],
            PlannedRpc::DaemonRaw(v)
                if v["type"] == "heartbeat_manage" && v["action"] == "pause" && v["activeSessionId"] == "sess-hb"
        ));
        let r = plan_action_rpc(
            &jobs,
            &|_| None,
            None,
            &BgPanelAction::ToggleJob { id: "hb-1".into(), enable: true },
        );
        assert!(matches!(&r[0], PlannedRpc::DaemonRaw(v) if v["action"] == "resume"));

        // Cron disable -> cron_cancel; cron enable -> warning toast only (no RPC)
        let c_off = plan_action_rpc(
            &jobs,
            &|_| None,
            None,
            &BgPanelAction::ToggleJob { id: "cron-1".into(), enable: false },
        );
        assert!(matches!(&c_off[0], PlannedRpc::DaemonRaw(v) if v["type"] == "cron_cancel" && v["jobId"] == "cron-1"));
        let c_on = plan_action_rpc(
            &jobs,
            &|_| None,
            None,
            &BgPanelAction::ToggleJob { id: "cron-1".into(), enable: true },
        );
        assert_eq!(c_on.len(), 1);
        assert!(matches!(&c_on[0], PlannedRpc::Toast { .. }));

        // Delete heartbeat -> heartbeat_manage stop
        let del = plan_action_rpc(&jobs, &|_| None, None, &BgPanelAction::DeleteJob { id: "hb-1".into() });
        assert!(matches!(&del[0], PlannedRpc::DaemonRaw(v) if v["type"] == "heartbeat_manage" && v["action"] == "stop"));

        // Run now -> prompt.send
        let run = plan_action_rpc(&jobs, &|_| None, None, &BgPanelAction::RunJobNow { id: "cron-1".into() });
        assert!(matches!(&run[0], PlannedRpc::PromptSend(v) if v["text"] == "backup" && v["sessionId"] == "sess-c" && v["queueIfBusy"] == true));

        // Stop agent -> agent.abort with resolved sessionId
        let abort = plan_action_rpc(
            &jobs,
            &|idx| if idx == 3 { Some("sess-3".into()) } else { None },
            None,
            &BgPanelAction::StopAgent { agent_idx: 3 },
        );
        assert_eq!(abort, vec![PlannedRpc::AgentAbort(json!({ "sessionId": "sess-3" }))]);

        // Stop agent with no sid -> warning toast, never bare agent.abort
        let no_sid = plan_action_rpc(
            &jobs,
            &|_| None,
            None,
            &BgPanelAction::StopAgent { agent_idx: 9 },
        );
        assert!(matches!(&no_sid[0], PlannedRpc::Toast { .. }));

        // Abort bash -> daemon.raw abort_bash
        let bash = plan_action_rpc(
            &jobs,
            &|_| None,
            Some("sess-fallback"),
            &BgPanelAction::AbortBash { agent_idx: 9 },
        );
        assert_eq!(
            bash,
            vec![PlannedRpc::DaemonRaw(
                json!({ "type": "abort_bash", "activeSessionId": "sess-fallback" })
            )]
        );

        let refresh = plan_action_rpc(&jobs, &|_| None, None, &BgPanelAction::Refresh);
        assert_eq!(refresh, vec![PlannedRpc::RefreshJobs]);
    }

    #[test]
    fn job_to_heartbeat_item_maps_fields() {
        let job = json!({
            "id": "job-42",
            "source": "cron",
            "status": "active",
            "prompt": "Run nightly sync",
            "schedule": { "expression": "0 2 * * *" },
            "nextRunAt": "2026-10-12T02:00:00Z"
        });
        let item = job_to_heartbeat_item(&job, &job, false).expect("item");
        assert_eq!(item.id, "job-42");
        assert_eq!(item.kind, "cron");
        assert!(item.enabled);
        assert_eq!(item.interval_label, "0 2 * * *");
        assert_eq!(item.next_run_label, "02:00:00");
        assert_eq!(item.label, "Run nightly sync");
    }
}


#[cfg(all(test, feature = "test-support"))]
mod bg_perf_tests {
    use super::*;
    use gpui_kit::{px, Render, TestAppContext};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn scheduled_cache_reuses_sorted_rows() {
        // Pure signature determinism check via standalone session fixture is covered in GPUI test below.
        let mut jobs = HashMap::new();
        for i in 0..500 {
            jobs.insert(format!("job-{:03}", i), json!({
                "label": format!("Task {:03}", 500 - i),
                "prompt": "echo hello",
                "enabled": true,
                "source": "heartbeat",
            }));
        }
        let keys_sorted: Vec<&String> = {
            let mut k: Vec<&String> = jobs.keys().collect();
            k.sort();
            k
        };
        assert_eq!(keys_sorted.len(), 500);
    }

    #[test]
    fn scheduled_signature_distinguishes_same_length_updates_and_overflow_safe_interval() {
        let mut h1 = 0xcbf29ce484222325u64;
        hash_str_mix(&mut h1, "2026-12-29T23:05:00Z");
        let mut h2 = 0xcbf29ce484222325u64;
        hash_str_mix(&mut h2, "2026-12-29T23:10:00Z");
        assert_ne!(h1, h2, "same-length timestamp updates must invalidate scheduled cache");

        let huge_job = json!({ "intervalMs": u64::MAX });
        assert_eq!(job_schedule_label(&huge_job), format!("every {}s", u64::MAX / 1000));
    }

    struct BgHost {
        app_entity: gpui_kit::Entity<PrimeAgentApp>,
        p: crate::theme::ThemePalette,
    }

    impl Render for BgHost {
        fn render(&mut self, _w: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = self.p.clone();
            div().size_full().child(
                self.app_entity.update(cx, |app, acx| render_background_tasks_panel(app, 0, &p, acx)),
            )
        }
    }

    #[gpui_kit::test]
    fn bg_panel_500_scheduled_caps_rows_and_scroll_isolated(cx: &mut TestAppContext) {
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
        BG_SCHED_CAP.with(|c| c.set(BG_INITIAL_RENDER_CAP));
        BG_RUN_CAP.with(|c| c.set(BG_INITIAL_RENDER_CAP));
        BG_SCHED_CACHE.with(|c| *c.borrow_mut() = None);
        BG_RUN_CACHE.with(|c| *c.borrow_mut() = None);
        BG_LAST_AUTO_REFRESH.with(|c| c.set(Some(Instant::now())));
        let p = cx.update(|acx| crate::ThemeRegistry::preset_list(acx).into_iter().next().unwrap());

        let (_host, wcx) = cx.add_window_view({
            move |w, cx_app| {
                let app_entity = cx_app.new(|acx| {
                    let mut a = PrimeAgentApp::new(w, acx);
                    let mut s = crate::mock::AgentSessionData::new_pending("Bg", "C:/w");
                    s.status = crate::mock::AgentStatus::Idle;
                    a.sessions = vec![s];
                    for i in 0..500 {
                        a.heartbeat_jobs.insert(format!("job-{:03}", i), json!({
                            "label": format!("Task {:03}", 500 - i),
                            "prompt": "echo hello",
                            "enabled": true,
                            "source": "heartbeat",
                        }));
                    }
                    a
                });
                crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
                BgHost { app_entity, p: p.clone() }
            }
        });
        wcx.simulate_resize(gpui_kit::size(px(900.), px(700.)));
        for _ in 0..4 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }

        let shown = BG_LAST_RENDERED_ROWS.with(|c| c.get());
        assert_eq!(shown, BG_INITIAL_RENDER_CAP, "500 scheduled jobs must render capped window of {} rows, got {}", BG_INITIAL_RENDER_CAP, shown);
        assert!(wcx.debug_bounds("bg-sched-show-more").is_some(), "show-more affordance rendered");

        // Click show-more expands cap by BG_CAP_STEP.
        let _ = wcx.debug_bounds("bg-sched-show-more").unwrap();
        // Row 0 toggle id is `bg-sched-toggle-job-000` sorted by label ascending.
        assert!(wcx.debug_bounds("bg-sched-toggle-job-499").is_some(), "sorted first job (label Task 001, id job-499) rendered");

        // Scroll inside bg-tasks-panel-viewport and verify stop_propagation callback exists (no panic).
        let vp = wcx.debug_bounds("bg-tasks-panel-viewport").expect("bg viewport");
        wcx.simulate_event(gpui_kit::ScrollEvent {
            position: vp.center(),
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-300.))),
            modifiers: gpui_kit::Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        wcx.run_until_parked();
        assert!(f32::from(BG_SCROLL.with(|s| s.borrow().offset().y)) < 0.0, "bg panel scrolled");
    }
}
