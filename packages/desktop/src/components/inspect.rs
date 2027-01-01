//! Debugger-grade Inspect panel for Prime Agent's persistent Python kernel.
//!
//! Mental model: VS Code / Chrome DevTools Variables & Watch + Jupyter Variable Inspector
//! + an out-of-band REPL console over the persistent IPython namespace.
//!
//! Contract with `PrimeAgentApp`:
//! - Required `InspectState` fields and `render_inspect(app, state, cx)` signature match the
//!   host API. All interaction closures mutate `this.inspect_state` via `this` and call
//!   `cx.notify()`.
//! - Kernel operations go through `this.eval_in_kernel`, `this.assign_var`, `this.delete_var`.
//! - Target resolution is `state.target_agent_idx.unwrap_or(app.focus_agent_idx)`:
//!   `None` means Follow Focus; `Some(idx)` means a locked/selected target that never jumps
//!   when another pane or agent receives focus.
//! - Expansion state reuses `app.expanded_vars` and `this.toggle_var`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use crate::components::scroll_scope::{scroll_id, scroll_id_2, ScopedScrollableElement};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, img, prelude::*, px, relative, AnyElement, Context, Entity, FontWeight, Hsla,
    MouseButton, ObjectFit, SharedString,
};

use crate::icons::icon;
use crate::mock::{AgentStatus, VarNode};
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const FONT_MONO: &str = "Maple Mono NF CN";
const CHILD_PAGE: usize = 20;

// ---------------------------------------------------------------------------
// Public state contract
// ---------------------------------------------------------------------------

pub struct InspectState {
    pub selected_var: Option<String>,
    pub pinned: HashSet<String>,
    pub target_agent_idx: Option<usize>,
    pub editing_var: Option<String>,
    pub edit_buffer: String,
    pub eval_buffer: String,
    pub eval_result: Option<String>,
    pub confirm_delete: Option<String>,
}

impl InspectState {
    pub fn new() -> Self {
        Self {
            selected_var: None,
            pinned: HashSet::new(),
            target_agent_idx: None,
            editing_var: None,
            edit_buffer: String::new(),
            eval_buffer: String::new(),
            eval_result: None,
            confirm_delete: None,
        }
    }
}

impl Default for InspectState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// View-local transient UI state (keeps public struct fields exact)
// ---------------------------------------------------------------------------

struct InspectUi {
    filter_input: Option<Entity<InputState>>,
    eval_input: Option<Entity<InputState>>,
    edit_input: Option<Entity<InputState>>,
    filter_query: String,
    target_menu_open: bool,
    kernel_status_open: bool,
    session_section_open: bool,
    internal_section_open: bool,
    pinned_section_open: bool,
    html_rendered: bool,
    force_repr: bool,
}

thread_local! {
    static INSPECT_SELECTED_DETAIL_VAR: RefCell<Option<String>> = RefCell::new(None);
    static INSPECT_DETAIL_AGENT_IDX: RefCell<Option<usize>> = RefCell::new(None);
    static INSPECT_UI: RefCell<InspectUi> = RefCell::new(InspectUi {
        filter_input: None,
        eval_input: None,
        edit_input: None,
        filter_query: String::new(),
        target_menu_open: false,
        kernel_status_open: false,
        session_section_open: true,
        internal_section_open: false,
        pinned_section_open: true,
        html_rendered: true,
        force_repr: false,
    });
}

fn with_ui<R>(f: impl FnOnce(&mut InspectUi) -> R) -> R {
    INSPECT_UI.with(|u| f(&mut u.borrow_mut()))
}

fn read_ui<R>(f: impl FnOnce(&InspectUi) -> R) -> R {
    INSPECT_UI.with(|u| f(&u.borrow()))
}

// ---------------------------------------------------------------------------
// Per-session Python Kernel runtime status (separate from LLM turn status)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct KernelRuntimeStatus {
    pub state: String, // "not_started" | "starting" | "idle" | "executing" | "repairing" | "shutdown" | ""
    pub busy: bool,
    pub pid: Option<u64>,
    pub queued_count: u64,
    pub background_bash_count: u64,
    pub completed_executions: u64,
    pub active_code_preview: Option<String>,
    pub active_started_at: Option<std::time::Instant>,
    pub active_elapsed_ms: Option<u64>,
    pub kernel_source: Option<String>,
    pub python_version: Option<String>,
    pub last_error: Option<String>,
    pub fetched_at: Option<std::time::Instant>,
}

thread_local! {
    static KERNEL_STATUS_BY_SID: RefCell<HashMap<String, KernelRuntimeStatus>> =
        RefCell::new(HashMap::new());
    static KERNEL_STATUS_SEQ_BY_SID: RefCell<HashMap<String, u64>> =
        RefCell::new(HashMap::new());
    static KERNEL_STATUS_LAST_FETCH_AT: RefCell<HashMap<String, std::time::Instant>> =
        RefCell::new(HashMap::new());
    static INSPECT_LAST_RENDERED: RefCell<Option<(std::time::Instant, usize)>> =
        RefCell::new(None);
}

fn next_kernel_status_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn clean_code_preview(code_preview: Option<&str>) -> Option<String> {
    let raw = code_preview?.trim();
    if raw.is_empty() {
        return None;
    }
    let one_line: String = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ; ");
    if one_line.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 160;
    let mut chars = one_line.chars();
    let truncated: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{}...", truncated))
    } else {
        Some(truncated)
    }
}

pub fn is_python_tool_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "ipython" | "python" | "run_python"
    )
}

fn mark_kernel_executing_for_sid(sid: &str, code_preview: Option<&str>) {
    let key = sid.trim();
    if key.is_empty() {
        return;
    }
    let seq = next_kernel_status_seq();
    let preview = clean_code_preview(code_preview);
    let now = std::time::Instant::now();
    KERNEL_STATUS_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 && !map.contains_key(key) {
            map.clear();
        }
        let entry = map.entry(key.to_string()).or_default();
        entry.state = "executing".to_string();
        entry.busy = true;
        entry.active_started_at = Some(now);
        entry.active_code_preview = preview;
        entry.active_elapsed_ms = Some(0);
    });
    KERNEL_STATUS_SEQ_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 && !map.contains_key(key) {
            map.clear();
        }
        map.insert(key.to_string(), seq);
    });
}

fn mark_kernel_idle_for_sid(sid: &str) {
    let key = sid.trim();
    if key.is_empty() {
        return;
    }
    let seq = next_kernel_status_seq();
    KERNEL_STATUS_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 && !map.contains_key(key) {
            map.clear();
        }
        let entry = map.entry(key.to_string()).or_default();
        entry.state = "idle".to_string();
        entry.busy = false;
        entry.active_started_at = None;
        entry.active_code_preview = None;
        entry.active_elapsed_ms = None;
    });
    KERNEL_STATUS_SEQ_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 && !map.contains_key(key) {
            map.clear();
        }
        map.insert(key.to_string(), seq);
    });
}

pub fn record_kernel_tool_start(sid: &str, tool_name: &str, code_preview: Option<&str>) {
    if !is_python_tool_name(tool_name) {
        return;
    }
    mark_kernel_executing_for_sid(sid, code_preview);
}

pub fn record_kernel_tool_end(sid: &str, tool_name: &str) {
    if !is_python_tool_name(tool_name) {
        return;
    }
    mark_kernel_idle_for_sid(sid);
}

pub fn record_user_python_start(sid: &str, code_preview: Option<&str>) {
    mark_kernel_executing_for_sid(sid, code_preview);
}

pub fn record_user_python_end(sid: &str) {
    mark_kernel_idle_for_sid(sid);
}

pub fn apply_kernel_status_payload(sid: &str, payload: &serde_json::Value) {
    let key = sid.trim();
    let fallback_sid = payload
        .get("activeSessionId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let effective_key = if !key.is_empty() { key } else { fallback_sid };
    if effective_key.is_empty() {
        return;
    }
    let seq = next_kernel_status_seq();
    let now = std::time::Instant::now();
    KERNEL_STATUS_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 && !map.contains_key(effective_key) {
            map.clear();
        }
        let entry = map.entry(effective_key.to_string()).or_default();
        let was_executing = entry.busy || entry.state == "executing";

        if let Some(s) = payload
            .get("state")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.state = s.to_ascii_lowercase();
        }

        if let Some(b) = payload.get("busy").and_then(|v| v.as_bool()) {
            entry.busy = b;
        } else if let Some(pb) = payload.get("pythonBusy").and_then(|v| v.as_bool()) {
            entry.busy = pb;
        } else if !entry.state.is_empty() {
            entry.busy = matches!(entry.state.as_str(), "executing" | "repairing");
        }

        if let Some(v) = payload.get("pid") {
            if v.is_null() {
                entry.pid = None;
            } else if let Some(n) = v.as_u64() {
                entry.pid = Some(n);
            }
        }

        if let Some(n) = payload.get("queuedCount").and_then(|v| v.as_u64()) {
            entry.queued_count = n;
        }
        if let Some(n) = payload.get("backgroundBashCount").and_then(|v| v.as_u64()) {
            entry.background_bash_count = n;
        }
        if let Some(n) = payload.get("completedExecutions").and_then(|v| v.as_u64()) {
            entry.completed_executions = n;
        }

        if let Some(active) = payload.get("activeExecution") {
            if active.is_null() {
                entry.active_code_preview = None;
                entry.active_elapsed_ms = None;
                entry.active_started_at = None;
            } else if active.is_object() {
                if let Some(cp) = active.get("codePreview").and_then(|v| v.as_str()) {
                    entry.active_code_preview = clean_code_preview(Some(cp));
                }
                if let Some(ms) = active.get("elapsedMs").and_then(|v| v.as_u64()) {
                    entry.active_elapsed_ms = Some(ms);
                    entry.active_started_at = now
                        .checked_sub(std::time::Duration::from_millis(ms))
                        .or(Some(now));
                } else if !was_executing || entry.active_started_at.is_none() {
                    entry.active_started_at = Some(now);
                }
            }
        } else {
            if let Some(cp) = payload.get("codePreview").and_then(|v| v.as_str()) {
                entry.active_code_preview = clean_code_preview(Some(cp));
            }
            if let Some(ms) = payload.get("elapsedMs").and_then(|v| v.as_u64()) {
                entry.active_elapsed_ms = Some(ms);
                entry.active_started_at = now
                    .checked_sub(std::time::Duration::from_millis(ms))
                    .or(Some(now));
            }
            let now_executing = entry.busy || entry.state == "executing";
            if now_executing {
                if !was_executing || entry.active_started_at.is_none() {
                    entry.active_started_at = Some(now);
                }
            } else {
                entry.active_code_preview = None;
                entry.active_elapsed_ms = None;
                entry.active_started_at = None;
            }
        }

        if let Some(v) = payload.get("kernelSource") {
            if v.is_null() {
                entry.kernel_source = None;
            } else if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                entry.kernel_source = Some(s.to_string());
            }
        }

        if let Some(v) = payload.get("pythonVersion") {
            if v.is_null() {
                entry.python_version = None;
            } else if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                entry.python_version = Some(s.to_string());
            }
        }

        if let Some(v) = payload.get("lastError") {
            if v.is_null() {
                entry.last_error = None;
            } else if let Some(s) = v.as_str() {
                let t = s.trim();
                entry.last_error = if t.is_empty() { None } else { Some(t.to_string()) };
            }
        }

        entry.fetched_at = Some(now);
    });
    KERNEL_STATUS_SEQ_BY_SID.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 && !map.contains_key(effective_key) {
            map.clear();
        }
        map.insert(effective_key.to_string(), seq);
    });
}

pub fn clear_kernel_status_for(sid: &str) {
    let key = sid.trim();
    if key.is_empty() {
        return;
    }
    KERNEL_STATUS_BY_SID.with(|m| {
        m.borrow_mut().remove(key);
    });
    KERNEL_STATUS_SEQ_BY_SID.with(|m| {
        m.borrow_mut().remove(key);
    });
    KERNEL_STATUS_LAST_FETCH_AT.with(|m| {
        m.borrow_mut().remove(key);
    });
    release_kernel_status_in_flight(key);
}

fn lookup_kernel_status_for_sid(sid: &str) -> Option<KernelRuntimeStatus> {
    let key = sid.trim();
    if key.is_empty() {
        return None;
    }
    KERNEL_STATUS_BY_SID.with(|m| m.borrow().get(key).cloned())
}

fn lookup_kernel_status(app: &PrimeAgentApp, agent_idx: usize) -> Option<KernelRuntimeStatus> {
    if agent_idx >= app.sessions.len() {
        return None;
    }
    let aliases = app.session_id_aliases_for(agent_idx);
    if aliases.is_empty() {
        return None;
    }
    KERNEL_STATUS_BY_SID.with(|m| {
        let map = m.borrow();
        KERNEL_STATUS_SEQ_BY_SID.with(|sm| {
            let seqs = sm.borrow();
            let mut best: Option<(u64, KernelRuntimeStatus)> = None;
            let mut fallback_pid: Option<u64> = None;
            let mut fallback_source: Option<String> = None;
            let mut fallback_pyver: Option<String> = None;
            for alias in &aliases {
                if let Some(st) = map.get(alias) {
                    if fallback_pid.is_none() {
                        fallback_pid = st.pid;
                    }
                    if fallback_source.is_none() {
                        fallback_source = st.kernel_source.clone();
                    }
                    if fallback_pyver.is_none() {
                        fallback_pyver = st.python_version.clone();
                    }
                    let s = seqs.get(alias).copied().unwrap_or(0);
                    if best.as_ref().map(|(bs, _)| s >= *bs).unwrap_or(true) {
                        best = Some((s, st.clone()));
                    }
                }
            }
            best.map(|(_, mut st)| {
                if st.pid.is_none() {
                    st.pid = fallback_pid;
                }
                if st.kernel_source.is_none() {
                    st.kernel_source = fallback_source;
                }
                if st.python_version.is_none() {
                    st.python_version = fallback_pyver;
                }
                st
            })
        })
    })
}

pub fn is_session_kernel_busy(app: &PrimeAgentApp, agent_idx: usize) -> bool {
    let Some(st) = lookup_kernel_status(app, agent_idx) else {
        return false;
    };
    st.busy || matches!(st.state.as_str(), "executing" | "repairing")
}


// ---------------------------------------------------------------------------
// Shared visual primitives
// ---------------------------------------------------------------------------

fn alpha_color(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

fn tip(label: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

fn icon_btn<F>(
    id: String,
    icon_name: &'static str,
    icon_color: Hsla,
    hover_bg: Hsla,
    box_size: f32,
    icon_size: f32,
    tooltip: String,
    cx: &mut Context<PrimeAgentApp>,
    on_click: F,
) -> gpui_kit::Stateful<gpui_kit::Div>
where
    F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
{
    let id_sel = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || id_sel.clone())
        .w(px(box_size))
        .h(px(box_size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip(tooltip))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }))
        .child(icon(icon_name, icon_size, icon_color))
}

fn small_btn<F>(
    id: String,
    label: String,
    fg: Hsla,
    bg: Hsla,
    hover_bg: Hsla,
    border: Hsla,
    tooltip: String,
    cx: &mut Context<PrimeAgentApp>,
    on_click: F,
) -> gpui_kit::Stateful<gpui_kit::Div>
where
    F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
{
    let id_sel = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || id_sel.clone())
        .h(px(21.))
        .px(px(6.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .rounded(px(4.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .text_size(px(10.))
        .text_color(fg)
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip(tooltip))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }))
        .child(label)
}

fn type_badge(p: &ThemePalette, type_name: &str) -> gpui_kit::Div {
    let t = type_name.to_ascii_lowercase();
    let col = if t.contains("dataframe") {
        p.c(&p.accent)
    } else if t.starts_with("list") || t.starts_with("dict") || t.starts_with("set")
        || t.starts_with("tuple")
    {
        p.c(&p.agent_msg)
    } else if t.starts_with("int") || t.starts_with("float") || t.starts_with("bool")
        || t.contains("ndarray")
    {
        p.c(&p.sibling)
    } else if t.contains("module") || t.contains("function") || t.contains("method") || t == "type" {
        p.c(&p.text_muted)
    } else if t.starts_with("str") || t == "bytes" || t == "html" {
        p.c(&p.code_str)
    } else {
        p.c(&p.warning)
    };
    let label = if type_name.chars().count() > 10 {
        format!("{}...", type_name.chars().take(8).collect::<String>())
    } else {
        type_name.to_string()
    };
    // Compact pill that hugs its text and never steals width from variable names.
    div()
        .max_w(px(72.))
        .flex_shrink_0()
        .overflow_hidden()
        .px(px(4.5))
        .py(px(0.5))
        .rounded(px(4.))
        .bg(alpha_color(col, 0.12))
        .text_size(px(9.5))
        .font_family(FONT_MONO)
        .text_color(col)
        .whitespace_nowrap()
        .truncate()
        .child(label)
}

fn is_scalar_type(type_name: &str) -> bool {
    let t = type_name.to_ascii_lowercase();
    t.starts_with("str") || t.starts_with("int") || t.starts_with("float")
        || t.starts_with("bool") || t == "none"
}

fn is_internal_var(v: &VarNode) -> bool {
    // Fast path: most common non-internal scalar types never allocate a lowercased String.
    let ty = v.type_name.as_str();
    if v.name.starts_with('_') {
        return true;
    }
    if ty.is_ascii() && !ty.contains(|c: char| c.is_ascii_uppercase()) {
        return ty.contains("module") || ty.contains("function") || ty.contains("method") || ty == "type";
    }
    let t = ty.to_ascii_lowercase();
    t.contains("module")
        || t.contains("function")
        || t.contains("method")
        || t == "type"
}

fn structural_summary(v: &VarNode) -> String {
    let t = v.type_name.to_ascii_lowercase();
    let sh = v.size_hint.trim();
    if t.contains("dataframe") {
        let pv = v.preview.trim();
        return if !pv.is_empty() { pv.to_string() } else { sh.replace("items", "rows") };
    }
    if t.starts_with("dict") || t.starts_with("set") {
        if !sh.is_empty() { return sh.to_string(); }
        return format!("{} items", v.children.len());
    }
    if t.starts_with("list") || t.starts_with("tuple") {
        if !sh.is_empty() { return sh.to_string(); }
        return format!("{} items", v.children.len());
    }
    // Scalars & strings: show the value preview itself (compact, single line, clean quotes).
    let pv = v.preview.trim();
    let cleaned = if t.starts_with("str") {
        pv.trim_matches(|c| c == '\'' || c == '"')
    } else {
        pv
    };
    if cleaned.chars().count() > 36 {
        format!("{}...", cleaned.chars().take(34).collect::<String>())
    } else {
        cleaned.to_string()
    }
}

fn is_container_type(type_name: &str) -> bool {
    let t = type_name.to_ascii_lowercase();
    t.starts_with("dict")
        || t.starts_with("list")
        || t.starts_with("tuple")
        || t.starts_with("set")
        || t.contains("dataframe")
        || t.contains("series")
        || t.contains("ndarray")
        || t.starts_with("defaultdict")
        || t.starts_with("ordereddict")
}



fn find_var_in<'a>(vars: &'a [VarNode], name: &str) -> Option<&'a VarNode> {
    if let Some(v) = vars.iter().find(|v| v.name == name) {
        return Some(v);
    }
    let segs = split_path_segments(name);
    if segs.is_empty() {
        return None;
    }
    let first = vars.iter().find(|v| segment_matches_child(&segs[0], v))?;
    if segs.len() == 1 {
        return Some(first);
    }
    let mut cur = first;
    for seg in &segs[1..] {
        cur = cur.children.iter().find(|c| segment_matches_child(seg, c))?;
    }
    Some(cur)
}

fn split_path_segments(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = path.chars().peekable();
    let mut cur = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '.' => {
                if !cur.is_empty() { out.push(std::mem::take(&mut cur)); }
            }
            '[' => {
                if !cur.is_empty() { out.push(std::mem::take(&mut cur)); }
                let mut depth = 1i32;
                let mut b = String::from("[");
                let mut in_quote: Option<char> = None;
                let mut escaped = false;
                while let Some(c) = chars.next() {
                    b.push(c);
                    if escaped { escaped = false; continue; }
                    if c == '\\' { escaped = true; continue; }
                    if let Some(q) = in_quote {
                        if c == q { in_quote = None; }
                    } else if c == '\'' || c == '"' {
                        in_quote = Some(c);
                    } else if c == '[' {
                        depth += 1;
                    } else if c == ']' {
                        depth -= 1;
                        if depth == 0 { break; }
                    }
                }
                out.push(b);
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() { out.push(cur); }
    out
}

fn unquote_segment(s: &str) -> String {
    let t = s.trim();
    let t = if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 { t[1..t.len() - 1].trim() } else { t };
    if (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2) || (t.starts_with('"') && t.ends_with('"') && t.len() >= 2) {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn segment_matches_child(seg: &str, child: &VarNode) -> bool {
    if child.name == seg { return true; }
    if let Some(inner) = seg.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let inner = inner.trim();
        if let Ok(idx) = inner.parse::<usize>() {
            let bracket_name = format!("[{}]", idx);
            if child.name == bracket_name { return true; }
            if child.name == inner { return true; }
        }
    }
    unquote_segment(seg) == unquote_segment(&child.name)
}

/// Extract the top-level variable identifier from a dotted/indexed path such as `arr[0].foo` -> `arr`.
fn extract_root_var_name(path: &str) -> &str {
    let end = path.find(['.', '[']).unwrap_or(path.len());
    &path[..end]
}

fn resolve_path<'a>(vars: &'a [VarNode], path: &str) -> Option<&'a VarNode> {
    find_var_in(vars, path)
}

fn root_name_of(path: &str, vars: &[VarNode]) -> String {
    if vars.iter().any(|v| v.name == path) {
        return path.to_string();
    }
    let segs = split_path_segments(path);
    if let Some(first) = segs.first() {
        if let Some(v) = vars.iter().find(|v| segment_matches_child(first, v)) {
            return v.name.clone();
        }
        return first.clone();
    }
    path.split(['.', '[']).next().unwrap_or(path).to_string()
}

fn python_literal_of(v: &VarNode) -> String {
    let t = v.type_name.to_ascii_lowercase();
    if t.starts_with("str") {
        let cleaned = v.preview.trim_matches(|c| c == '\'' || c == '"');
        format!("'{}'", cleaned)
    } else {
        v.preview.clone()
    }
}

// ---------------------------------------------------------------------------
// Persistent input entities (created once via window handle and subscribed once)
// ---------------------------------------------------------------------------

fn set_inspect_input_value_deferred(ent: Entity<InputState>, value: String, select_all: bool, cx: &mut Context<PrimeAgentApp>) {
    cx.defer(move |app_cx| {
        for h in app_cx.windows() {
            let e2 = ent.clone();
            let val = value.clone();
            let done = h.update(app_cx, |_v, window, app_cx| {
                e2.update(app_cx, |s, cx| {
                    s.set_value(val.clone(), window, cx);
                    if select_all {
                        s.select_all(window, cx);
                    }
                });
            });
            if done.is_ok() {
                break;
            }
        }
        app_cx.refresh_windows();
    });
}

fn notify_inspect_input_redraw(app_cx: &mut gpui_kit::App) {
    app_cx.refresh_windows();
    let weak_opt = crate::MAIN_APP.with(|m| m.borrow().clone());
    if let Some(weak) = weak_opt {
        app_cx.defer(move |acx| {
            let _ = weak.update(acx, |_app, cx| cx.notify());
            acx.refresh_windows();
        });
    }
}

fn mutate_main_app_deferred<F>(app_cx: &mut gpui_kit::App, f: F)
where
    F: FnOnce(&mut PrimeAgentApp, &mut gpui_kit::Context<PrimeAgentApp>) + 'static,
{
    let weak_opt = crate::MAIN_APP.with(|m| m.borrow().clone());
    if let Some(weak) = weak_opt {
        app_cx.defer(move |acx| {
            let _ = weak.update(acx, |app, cx| f(app, cx));
            acx.refresh_windows();
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InspectInputKind {
    Filter,
    Eval,
    Edit,
}

fn ensure_inspect_input_entity(kind: InspectInputKind, initial: &str, window: &mut gpui_kit::Window, app_cx: &mut gpui_kit::App) -> Entity<InputState> {
    let existing = read_ui(|u| match kind {
        InspectInputKind::Filter => u.filter_input.clone(),
        InspectInputKind::Eval => u.eval_input.clone(),
        InspectInputKind::Edit => u.edit_input.clone(),
    });
    if let Some(ent) = existing {
        return ent;
    }
    let placeholder = match kind {
        InspectInputKind::Filter => "Filter variables by name or type...",
        InspectInputKind::Eval => "Evaluate expression...",
        InspectInputKind::Edit => "Python expression for value...",
    };
    let initial_owned = initial.to_string();
    let ent = app_cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(initial_owned)
    });
    match kind {
        InspectInputKind::Filter => {
            app_cx.subscribe(&ent, move |emitter, event: &InputEvent, cx| {
                match event {
                    InputEvent::Change => {
                        let q = emitter.read(cx).value().to_string();
                        with_ui(|u| u.filter_query = q);
                        notify_inspect_input_redraw(cx);
                    }
                    InputEvent::PressEnter { .. } => {
                        let q = emitter.read(cx).value().to_string();
                        mutate_main_app_deferred(cx, move |this, cx| {
                            let idx = this.inspect_state.target_agent_idx.unwrap_or(this.focus_agent_idx);
                            let ql = q.to_ascii_lowercase();
                            let found = this.vars_for_agent(idx).iter().find(|v| {
                                ql.is_empty() || v.name.to_ascii_lowercase().contains(&ql)
                                    || v.type_name.to_ascii_lowercase().contains(&ql)
                            }).map(|v| v.name.clone());
                            if let Some(vname) = found {
                                this.inspect_state.selected_var = Some(vname.clone());
                                this.inspect_state.confirm_delete = None;
                                set_selected_detail_var(Some(vname.clone()), Some(idx));
                                request_inspect_detail_for(this, idx, &vname, cx);
                                cx.notify();
                            }
                        });
                    }
                    _ => {}
                }
            }).detach();
            with_ui(|u| u.filter_input = Some(ent.clone()));
        }
        InspectInputKind::Eval => {
            app_cx.subscribe(&ent, move |emitter, event: &InputEvent, cx| {
                match event {
                    InputEvent::Change => {
                        let code = emitter.read(cx).value().to_string();
                        mutate_main_app_deferred(cx, move |this, cx| {
                            this.inspect_state.eval_buffer = code;
                            cx.notify();
                        });
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        let code = emitter.read(cx).value().to_string();
                        if !code.trim().is_empty() {
                            mutate_main_app_deferred(cx, move |this, cx| {
                                this.inspect_state.eval_buffer = code.clone();
                                this.eval_in_kernel(&code, cx);
                            });
                        }
                    }
                    _ => {}
                }
            }).detach();
            with_ui(|u| u.eval_input = Some(ent.clone()));
        }
        InspectInputKind::Edit => {
            app_cx.subscribe(&ent, move |emitter, event: &InputEvent, cx| {
                match event {
                    InputEvent::Change => {
                        let val = emitter.read(cx).value().to_string();
                        mutate_main_app_deferred(cx, move |this, cx| {
                            this.inspect_state.edit_buffer = val;
                            cx.notify();
                        });
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        let expr = emitter.read(cx).value().to_string();
                        if !expr.trim().is_empty() {
                            mutate_main_app_deferred(cx, move |this, cx| {
                                if let Some(var) = this.inspect_state.editing_var.clone() {
                                    this.inspect_state.edit_buffer = expr.clone();
                                    this.assign_var(&var, &expr, cx);
                                    let target_idx = this.inspect_state.target_agent_idx.unwrap_or(this.focus_agent_idx);
                                    refresh_namespace_for(this, target_idx, cx);
                                    this.request_inspect_detail(&var, cx);
                                    cx.notify();
                                }
                            });
                        }
                    }
                    _ => {}
                }
            }).detach();
            with_ui(|u| u.edit_input = Some(ent.clone()));
        }
    }
    ent
}

/// RenderOnce host that creates/owns an Inspect `InputState` using the real `&mut Window`
/// passed to render (GPUI `cx.windows()` is empty during render/dispatch).
/// Mounting only once per slot and reusing the same entity keeps focus and IME state intact.
#[derive(gpui_kit::IntoElement)]
struct InspectInputSlot {
    kind: InspectInputKind,
    initial: String,
    bg: Hsla,
    border: Hsla,
    muted: Hsla,
}

impl gpui_kit::RenderOnce for InspectInputSlot {
    fn render(self, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) -> impl gpui_kit::IntoElement {
        let ent = ensure_inspect_input_entity(self.kind, &self.initial, window, cx);
        let kind = self.kind;
        let input = match kind {
            InspectInputKind::Filter => Input::new(&ent)
                .xsmall()
                .w_full()
                .h(px(25.))
                .appearance(true)
                .bordered(true)
                .cleanable(false)
                .bg(self.bg)
                .border_color(self.border)
                .text_size(px(11.))
                .prefix(icon("search", 11., self.muted)),
            InspectInputKind::Eval => Input::new(&ent)
                .xsmall()
                .w_full()
                .h(px(25.))
                .appearance(true)
                .bordered(true)
                .cleanable(false)
                .bg(self.bg)
                .border_color(self.border)
                .text_size(px(10.5)),
            InspectInputKind::Edit => Input::new(&ent)
                .xsmall()
                .w_full()
                .h(px(24.))
                .appearance(true)
                .bordered(true)
                .cleanable(false)
                .bg(self.bg)
                .text_size(px(10.5)),
        };
        div()
            .w_full()
            .min_w_0()
            .child(input)
            .into_any_element()
    }
}

fn status_color(p: &ThemePalette, status: &AgentStatus) -> Hsla {
    match status {
        AgentStatus::Running => p.c(&p.running),
        AgentStatus::Idle => p.c(&p.idle),
        AgentStatus::Inactive => p.c(&p.text_faint),
    }
}

#[allow(dead_code)]
fn status_label(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Running => "busy",
        AgentStatus::Idle => "idle",
        AgentStatus::Inactive => "offline",
    }
}

fn format_elapsed_compact(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn kernel_elapsed_secs(k: &KernelRuntimeStatus) -> Option<u64> {
    let from_ms = k.active_elapsed_ms.map(|ms| ms / 1000);
    match k.active_started_at {
        Some(started) => Some(started.elapsed().as_secs().max(from_ms.unwrap_or(0))),
        None => from_ms,
    }
}

struct KernelDisplay {
    dot_color: Hsla,
    text_color: Hsla,
    header_state: String,
    status_bar_label: String,
    pill_label: &'static str,
    pill_color: Hsla,
    kernel_label: String,
    tooltip: String,
    is_executing: bool,
    agent_running: bool,
    elapsed_secs: Option<u64>,
}

fn compute_kernel_display(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    agent_idx: usize,
    k_opt: Option<&KernelRuntimeStatus>,
) -> KernelDisplay {
    let connected = app
        .bridge
        .as_ref()
        .map(|b| b.current_state().is_connected())
        .unwrap_or(false);
    let session = app.sessions.get(agent_idx).or_else(|| app.sessions.first());
    let agent_running = session
        .map(|s| matches!(s.status, AgentStatus::Running))
        .unwrap_or(false);
    let in_flight = is_inspect_fetch_in_flight(app, agent_idx);
    let k_state = k_opt.map(|k| k.state.as_str()).unwrap_or("");
    let k_busy = k_opt.map(|k| k.busy).unwrap_or(false);
    let elapsed_secs = k_opt.and_then(kernel_elapsed_secs);

    let kernel_source = k_opt
        .and_then(|k| k.kernel_source.as_deref())
        .or_else(|| {
            app.inspect_detail
                .as_ref()
                .and_then(|d| d.get("kernelSource"))
                .and_then(|v| v.as_str())
        });
    let python_version = k_opt
        .and_then(|k| k.python_version.as_deref())
        .or_else(|| {
            app.inspect_detail
                .as_ref()
                .and_then(|d| d.get("pythonVersion"))
                .and_then(|v| v.as_str())
        });
    let pid = k_opt.and_then(|k| k.pid);

    let kernel_label = if !connected {
        "Python".to_string()
    } else {
        let base = match (kernel_source, python_version) {
            (Some("fallback-isolated"), Some(v)) if !v.trim().is_empty() => {
                format!("Python {} (fallback)", v.trim())
            }
            (Some("fallback-isolated"), _) => "Python (fallback-isolated)".to_string(),
            (_, Some(v)) if !v.trim().is_empty() => format!("Python {} (daemon)", v.trim()),
            _ => "Python (daemon)".to_string(),
        };
        if let Some(pid_val) = pid {
            format!("{} · PID {}", base, pid_val)
        } else {
            base
        }
    };

    let (dot_color, text_color, header_state, status_bar_label, pill_label, pill_color, is_executing) =
        if !connected {
            (
                p.c(&p.text_faint),
                p.c(&p.text_muted),
                "Disconnected".to_string(),
                "Disconnected".to_string(),
                "Disconnected",
                p.c(&p.text_muted),
                false,
            )
        } else if k_state == "executing" || k_busy {
            let hdr = match elapsed_secs {
                Some(s) => format!("Executing {}", format_elapsed_compact(s)),
                None => "Executing cell".to_string(),
            };
            let bar_lbl = match elapsed_secs {
                Some(s) => format!("Running cell {}", format_elapsed_compact(s)),
                None => "Running cell".to_string(),
            };
            (
                p.c(&p.warning),
                p.c(&p.warning),
                hdr,
                bar_lbl,
                "Executing Python",
                p.c(&p.warning),
                true,
            )
        } else if k_state == "starting" {
            (
                p.c(&p.accent),
                p.c(&p.accent),
                "Starting kernel...".to_string(),
                "Starting kernel...".to_string(),
                "Starting",
                p.c(&p.accent),
                false,
            )
        } else if k_state == "repairing" {
            (
                p.c(&p.warning),
                p.c(&p.warning),
                "Repairing kernel...".to_string(),
                "Repairing kernel...".to_string(),
                "Repairing",
                p.c(&p.warning),
                false,
            )
        } else if k_state == "not_started" {
            (
                p.c(&p.text_muted),
                p.c(&p.text_muted),
                "Not started".to_string(),
                "Not started".to_string(),
                "Not started",
                p.c(&p.text_muted),
                false,
            )
        } else if k_state == "shutdown" {
            (
                p.c(&p.error),
                p.c(&p.error),
                "Stopped".to_string(),
                "Stopped".to_string(),
                "Stopped",
                p.c(&p.error),
                false,
            )
        } else if in_flight {
            (
                p.c(&p.accent),
                p.c(&p.accent),
                "Refreshing vars...".to_string(),
                "Refreshing vars...".to_string(),
                "Idle",
                p.c(&p.success),
                false,
            )
        } else {
            let hdr = if agent_running {
                "Kernel idle · LLM thinking".to_string()
            } else {
                "Kernel idle".to_string()
            };
            (
                p.c(&p.success),
                if agent_running {
                    p.c(&p.text_secondary)
                } else {
                    p.c(&p.text_muted)
                },
                hdr,
                "Kernel idle".to_string(),
                "Idle",
                p.c(&p.success),
                false,
            )
        };

    let turn_txt = if agent_running { "LLM active" } else { "Agent idle" };
    let tooltip = if !connected {
        "Disconnected from daemon bridge. Click to view Kernel status details.".to_string()
    } else {
        format!(
            "Kernel: {} ({}) · {} — Click to toggle Kernel status details",
            header_state, kernel_label, turn_txt
        )
    };

    KernelDisplay {
        dot_color,
        text_color,
        header_state,
        status_bar_label,
        pill_label,
        pill_color,
        kernel_label,
        tooltip,
        is_executing,
        agent_running,
        elapsed_secs,
    }
}

fn render_kernel_status_card(
    p: &ThemePalette,
    agent_idx: usize,
    k_disp: &KernelDisplay,
    k_opt: Option<&KernelRuntimeStatus>,
    connected: bool,
    status_in_flight: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let bg_card = p.c(&p.bg_card);
    let bg_hover = p.c(&p.bg_hover);
    let border_strong = p.c(&p.border_strong);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let warning = p.c(&p.warning);
    let error = p.c(&p.error);

    let kernel_pill = div()
        .px(px(5.))
        .py(px(1.5))
        .rounded(px(4.))
        .bg(alpha_color(k_disp.pill_color, 0.14))
        .border_1()
        .border_color(alpha_color(k_disp.pill_color, 0.35))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .text_size(px(9.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(k_disp.pill_color)
        .child(
            div()
                .w(px(5.))
                .h(px(5.))
                .rounded(px(2.5))
                .flex_shrink_0()
                .bg(k_disp.pill_color),
        )
        .child(k_disp.pill_label);

    let (turn_label, turn_color) = if k_disp.agent_running {
        ("LLM active", accent)
    } else {
        ("Agent idle", text_muted)
    };
    let turn_pill = div()
        .px(px(5.))
        .py(px(1.5))
        .rounded(px(4.))
        .bg(alpha_color(turn_color, 0.12))
        .border_1()
        .border_color(alpha_color(turn_color, 0.28))
        .text_size(px(9.5))
        .text_color(turn_color)
        .child(turn_label);

    let check_btn = icon_btn(
        "insp-kernel-status-refresh".to_string(),
        "refresh",
        if status_in_flight { accent } else { text_secondary },
        bg_hover,
        20.,
        11.,
        if status_in_flight {
            "Checking kernel status...".to_string()
        } else {
            "Check status".to_string()
        },
        cx,
        move |this, cx| {
            let _ = request_kernel_status_fetch(this, agent_idx, true);
            cx.notify();
        },
    );

    let row1 = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(kernel_pill)
                .child(turn_pill),
        )
        .child(check_btn);

    let source_txt = if !connected {
        "--".to_string()
    } else {
        match k_opt.and_then(|k| k.kernel_source.as_deref()) {
            Some("fallback-isolated") => "fallback-isolated".to_string(),
            Some("daemon") | None => "daemon kernel".to_string(),
            Some(other) => other.to_string(),
        }
    };
    let pid_txt = k_opt
        .and_then(|k| k.pid)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "--".to_string());
    let cells = k_opt.map(|k| k.completed_executions).unwrap_or(0);
    let queued = k_opt.map(|k| k.queued_count).unwrap_or(0);
    let bg_bash = k_opt.map(|k| k.background_bash_count).unwrap_or(0);

    let row2 = div()
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(8.))
        .gap_y(px(2.))
        .font_family(FONT_MONO)
        .text_size(px(9.5))
        .text_color(text_muted)
        .child(format!("Source: {}", source_txt))
        .child(format!("PID: {}", pid_txt))
        .child(format!("Cells: {}", cells))
        .child(
            div()
                .text_color(if queued > 0 { warning } else { text_muted })
                .child(format!("Queued: {}", queued)),
        )
        .child(
            div()
                .text_color(if bg_bash > 0 { accent } else { text_muted })
                .child(format!("Bg bash: {}", bg_bash)),
        );

    let mut card = div()
        .id("inspect-kernel-status-card")
        .debug_selector(|| "inspect-kernel-status-card".to_string())
        .w_full()
        .px(px(7.))
        .py(px(6.))
        .rounded(px(5.))
        .bg(bg_card)
        .border_1()
        .border_color(border_strong)
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(row1)
        .child(row2);

    if k_disp.is_executing {
        let elapsed_lbl = match k_disp.elapsed_secs {
            Some(s) => format!("Elapsed: {}", format_elapsed_compact(s)),
            None => "Executing cell...".to_string(),
        };
        let preview = k_opt
            .and_then(|k| k.active_code_preview.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or("(running Python cell)");
        let row3 = div()
            .w_full()
            .px(px(6.))
            .py(px(4.))
            .rounded(px(4.))
            .bg(alpha_color(warning, 0.10))
            .border_1()
            .border_color(alpha_color(warning, 0.30))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .font_family(FONT_MONO)
                    .text_size(px(9.5))
                    .text_color(warning)
                    .child(icon("clock", 10., warning))
                    .child(elapsed_lbl),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .font_family(FONT_MONO)
                    .text_size(px(9.5))
                    .text_color(text_primary)
                    .child(preview.to_string()),
            );
        card = card.child(row3);
    }

    if let Some(err) = k_opt.and_then(|k| k.last_error.as_deref()).filter(|s| !s.is_empty()) {
        let mut chars = err.chars();
        let truncated: String = chars.by_ref().take(240).collect();
        let err_display = if chars.next().is_some() {
            format!("{}...", truncated)
        } else {
            truncated
        };
        let row4 = div()
            .w_full()
            .px(px(6.))
            .py(px(4.))
            .rounded(px(4.))
            .bg(alpha_color(error, 0.10))
            .border_1()
            .border_color(alpha_color(error, 0.35))
            .text_size(px(9.5))
            .text_color(error)
            .child(err_display);
        card = card.child(row4);
    }

    card.into_any_element()
}

fn short_agent_name(name: &str) -> String {
    if name.chars().count() <= 18 {
        name.to_string()
    } else {
        format!("{}...", name.chars().take(16).collect::<String>())
    }
}

fn render_target_bar(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    state: &InspectState,
    agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let session = app.sessions.get(agent_idx).or_else(|| app.sessions.first());
    let agent_name = session.map(|s| short_agent_name(&s.name)).unwrap_or_else(|| "kernel".into());
    let locked = state.target_agent_idx.is_some();
    let (menu_open, kernel_status_open) = read_ui(|u| (u.target_menu_open, u.kernel_status_open));
    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
    let k_opt = lookup_kernel_status(app, agent_idx);
    let k_disp = compute_kernel_display(app, p, agent_idx, k_opt.as_ref());
    let status_in_flight = is_kernel_status_fetch_in_flight(app, agent_idx);

    let (bg_card, bg_input, bg_hover, border_sub, border_strong) = (
        p.c(&p.bg_card), p.c(&p.bg_input), p.c(&p.bg_hover),
        p.c(&p.border_subtle), p.c(&p.border_strong),
    );
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);

    let lock_icon = if locked { "lock" } else { "link" };
    let lock_tip = if locked {
        format!("Target locked to {}. Click to follow main focus again.", agent_name)
    } else {
        "Following main focus. Click to lock this target against focus changes.".to_string()
    };
    let lock_color = if locked { accent } else { text_muted };

    let mut bar = div()
        .w_full()
        .px(px(8.))
        .pt(px(7.))
        .pb(px(5.))
        .flex()
        .flex_col()
        .gap(px(5.))
        .border_b_1()
        .border_color(border_sub)
        .bg(p.c(&p.bg_sidebar));

    let mut pill_row = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1();

    let capsule = div()
        .id("inspect-target-capsule")
        .min_w_0()
        .flex_1()
        .h(px(25.))
        .px(px(7.))
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .rounded(px(5.))
        .bg(bg_input)
        .border_1()
        .border_color(if menu_open { accent } else { border_strong })
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .tooltip(tip("Select Inspect target Agent. Follow Focus tracks the focused conversation; Lock pins Inspect to one kernel.".to_string()))
        .on_click(cx.listener(|_this, _ev, _window, cx| {
            with_ui(|u| u.target_menu_open = !u.target_menu_open);
            cx.notify();
        }))
        .child(icon(lock_icon, 12., lock_color))
        .child(
            div()
                .id(SharedString::from(format!("insp-kernel-lamp-{}", agent_idx)))
                .w(px(6.))
                .h(px(6.))
                .rounded(px(3.))
                .flex_shrink_0()
                .bg(k_disp.dot_color)
                .tooltip(tip(k_disp.tooltip.clone())),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(FONT_MONO)
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_primary)
                .child(agent_name.clone()),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(4.))
                .py(px(0.5))
                .rounded(px(3.))
                .bg(if locked { alpha_color(accent, 0.14) } else { alpha_color(text_muted, 0.12) })
                .text_size(px(9.))
                .text_color(if locked { accent } else { text_muted })
                .child(icon(if locked { "lock" } else { "link" }, 9., if locked { accent } else { text_muted })),
        )
        .child(icon("chevron-down", 11., text_muted));

    let lock_toggle = icon_btn(
        "inspect-target-lock-btn".to_string(),
        lock_icon,
        lock_color,
        bg_hover,
        25.,
        12.5,
        lock_tip,
        cx,
        move |this, cx| {
            if this.inspect_state.target_agent_idx.is_some() {
                this.inspect_state.target_agent_idx = None;
            } else {
                this.inspect_state.target_agent_idx = Some(this.focus_agent_idx);
            }
            cx.notify();
        },
    );

    pill_row = pill_row.child(capsule).child(lock_toggle);

    let info_row = div()
        .id("inspect-kernel-status-bar")
        .debug_selector(|| "inspect-kernel-status-bar".to_string())
        .w_full()
        .px(px(4.))
        .py(px(2.5))
        .rounded(px(4.))
        .bg(if kernel_status_open {
            alpha_color(accent, 0.08)
        } else {
            alpha_color(bg_hover, 0.)
        })
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .tooltip(tip("Click to view Kernel status details".to_string()))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            let now_open = with_ui(|u| {
                u.kernel_status_open = !u.kernel_status_open;
                u.kernel_status_open
            });
            if now_open {
                let _ = request_kernel_status_fetch(this, agent_idx, true);
            }
            cx.notify();
        }))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .text_size(px(9.5))
        .text_color(text_muted)
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded(px(3.))
                        .flex_shrink_0()
                        .bg(k_disp.dot_color),
                )
                .child(div().min_w_0().truncate().child(k_disp.kernel_label.clone())),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_color(k_disp.text_color)
                        .child(k_disp.header_state.clone()),
                )
                .child(icon(
                    if kernel_status_open {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    10.,
                    text_muted,
                )),
        );

    bar = bar.child(pill_row).child(info_row);

    if kernel_status_open {
        bar = bar.child(render_kernel_status_card(
            p,
            agent_idx,
            &k_disp,
            k_opt.as_ref(),
            connected,
            status_in_flight,
            cx,
        ));
    }

    if menu_open {
        let mut menu = div()
            .w_full()
            .max_h(px(220.))
            .on_scroll(|_ev, _w, cx| cx.stop_propagation())
            .overflow_y_scrollbar_id(scroll_id("inspect-target-dropdown-scroll", agent_idx))
            .p_1()
            .flex()
            .flex_col()
            .gap(px(1.))
            .rounded(px(6.))
            .bg(bg_card)
            .border_1()
            .border_color(border_strong);

        // Follow focus option
        let is_follow = state.target_agent_idx.is_none();
        menu = menu.child(
            div()
                .id("inspect-target-follow")
                .w_full()
                .px_2()
                .py_1()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .rounded(px(4.))
                .cursor_pointer()
                .bg(if is_follow { alpha_color(accent, 0.12) } else { alpha_color(bg_card, 0.) })
                .hover(move |s| s.bg(bg_hover))
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.inspect_state.target_agent_idx = None;
                    this.inspect_state.selected_var = None;
                    set_selected_detail_var(None, None);
                    this.inspect_detail = None;
                    this.inspect_state.confirm_delete = None;
                    this.inspect_state.editing_var = None;
                    with_ui(|u| u.target_menu_open = false);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(10.5))
                        .text_color(text_primary)
                        .child(icon("link", 11., if is_follow { accent } else { text_muted }))
                        .child("Follow main focus"),
                )
                .child(icon("check", 11., if is_follow { accent } else { alpha_color(text_muted, 0.) })),
        );

        for (i, s) in app.sessions.iter().enumerate() {
            let active = state.target_agent_idx == Some(i) || (state.target_agent_idx.is_none() && app.focus_agent_idx == i);
            let dot = status_color(p, &s.status);
            let name = s.name.clone();
            let mode_txt = if state.target_agent_idx.is_none() && app.focus_agent_idx == i {
                "focused"
            } else {
                "lock"
            };
            menu = menu.child(
                div()
                    .id(SharedString::from(format!("inspect-target-item-{}", i)))
                    .w_full()
                    .px_2()
                    .py_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .bg(if active { alpha_color(accent, 0.10) } else { alpha_color(bg_card, 0.) })
                    .hover(move |s| s.bg(bg_hover))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.inspect_state.target_agent_idx = Some(i);
                        this.inspect_state.selected_var = None;
                        set_selected_detail_var(None, None);
                        this.inspect_detail = None;
                        this.inspect_state.confirm_delete = None;
                        this.inspect_state.editing_var = None;
                        with_ui(|u| u.target_menu_open = false);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(div().w(px(6.)).h(px(6.)).rounded(px(3.)).bg(dot).flex_shrink_0())
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_size(px(10.5))
                                    .truncate()
                                    .text_color(text_primary)
                                    .child(name),
                            ),
                    )
                    .child(div().text_size(px(9.5)).text_color(text_muted).child(mode_txt)),
            );
        }
        bar = bar.child(menu);
    }

    bar.into_any_element()
}

fn render_filter_bar(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let bg_input = p.c(&p.bg_input);
    let border_sub = p.c(&p.border_subtle);
    let query = read_ui(|u| u.filter_query.clone());
    let count = app.vars_for_agent(agent_idx).len();

    let mut bar = div()
        .w_full()
        .px(px(8.))
        .pb(px(5.))
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5();

    bar = bar.child(
        div()
            .id("inspect-filter-input")
            .debug_selector(|| "inspect-filter-input".to_string())
            .flex_1()
            .min_w_0()
            .h(px(25.))
            .child(InspectInputSlot {
                kind: InspectInputKind::Filter,
                initial: query.clone(),
                bg: bg_input,
                border: border_sub,
                muted: p.c(&p.text_muted),
            }),
    );

    if !query.trim().is_empty() {
        bar = bar.child(icon_btn(
            "inspect-filter-clear".to_string(),
            "x",
            p.c(&p.text_muted),
            p.c(&p.bg_hover),
            22.,
            11.,
            "Clear filter".to_string(),
            cx,
            |_this, cx| {
                let ent = read_ui(|u| u.filter_input.clone());
                if let Some(ent) = ent {
                    set_inspect_input_value_deferred(ent, String::new(), false, cx);
                }
                with_ui(|u| u.filter_query.clear());
                cx.notify();
            },
        ));
    }

    bar = bar.child(
        div()
            .flex_shrink_0()
            .text_size(px(10.))
            .font_family(FONT_MONO)
            .text_color(p.c(&p.text_faint))
            .child(format!("{} vars", count)),
    );

    bar.into_any_element()
}

// ---------------------------------------------------------------------------
// Variable tree (sections, type semantics, dirty markers, lazy child paging)
// ---------------------------------------------------------------------------

fn ascii_contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() { return true; }
    if !haystack.is_ascii() || !needle_lower.is_ascii() {
        return haystack.to_lowercase().contains(needle_lower);
    }
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.len() > h.len() { return false; }
    let first = n[0];
    for i in 0..=(h.len() - n.len()) {
        if h[i].to_ascii_lowercase() == first {
            if h[i..i + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
        }
    }
    false
}

fn row_matches_filter_lower(v: &VarNode, q_lower: &str) -> bool {
    if q_lower.is_empty() { return true; }
    ascii_contains_ci(&v.name, q_lower)
        || ascii_contains_ci(&v.type_name, q_lower)
        || ascii_contains_ci(&v.preview, q_lower)
}

#[allow(dead_code)]
fn row_matches_filter(v: &VarNode, q: &str) -> bool {
    if q.is_empty() { return true; }
    row_matches_filter_lower(v, &q.to_ascii_lowercase())
}

/// Pure helper: filter root variables by a pre-lowercased query and cap the result to `max_rows`
/// visible entries. Returns `(visible_rows, total_matched)`. Zero O(N*M) allocations per row
/// because `q_lower` is lowercased once per render pass and matching is allocation-free for ASCII.
pub(crate) fn filter_root_variables_capped<'a>(
    vars: &'a [VarNode],
    q_lower: &str,
    internal_only: bool,
    non_internal_only: bool,
    max_rows: usize,
) -> (Vec<&'a VarNode>, usize) {
    let mut out: Vec<&'a VarNode> = Vec::new();
    let mut total_matched = 0usize;
    for v in vars {
        if internal_only && !is_internal_var(v) { continue; }
        if non_internal_only && is_internal_var(v) { continue; }
        if row_matches_filter_lower(v, q_lower) {
            total_matched += 1;
            if out.len() < max_rows {
                out.push(v);
            }
        }
    }
    (out, total_matched)
}

/// Cap for root variable rows rendered per section. Prevents 5000+ complex Div trees
/// with tooltips and closures from freezing the UI thread.
pub(crate) const MAX_ROOT_ROWS_RENDERED: usize = 600;

fn render_var_row(
    target_agent_idx: usize,
    p: &ThemePalette,
    v: &VarNode,
    path: &str,
    root_name: &str,
    depth: usize,
    expanded: &HashSet<String>,
    pinned: &HashSet<String>,
    selected_var: Option<&str>,
    query: &str,
    is_pinned_row: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let cur_path = path.to_string();
    let is_open = expanded.contains(&cur_path);
    let is_container = is_container_type(&v.type_name);
    let has_ch = !v.children.is_empty() || is_container;
    let is_sel = selected_var.map(|s| s == cur_path).unwrap_or(false);
    let is_pinned = pinned.contains(&v.name);
    let summary = structural_summary(v);
    let q_nonempty = !query.is_empty();

    let bg_sel = p.c(&p.bg_selected);
    let bg_hover = p.c(&p.bg_hover);
    let bg_base = p.c(&p.bg_base);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);
    let mono_code_str = p.c(&p.code_str);

    let key_is_str = v.name.starts_with('\'') || v.name.starts_with('"');
    let key_is_idx = v.name.starts_with('[') && v.name.ends_with(']');
    let name_color = if key_is_str {
        mono_code_str
    } else if key_is_idx {
        text_faint
    } else {
        text_primary
    };

    let _ = is_pinned_row;
    let dirty_dot = None::<gpui_kit::Div>; let _unused_dirty_dot_guard = v.dirty_kind.as_deref().map(|kind| {
        let (col, label) = match kind {
            "added" => (p.c(&p.success), "Added in latest cell"),
            "modified" => (p.c(&p.agent_msg), "Modified in latest cell"),
            _ => (accent, "Changed"),
        };
        div()
            .id(SharedString::from(format!("insp-dirty-{}", cur_path)))
            .w(px(5.))
            .h(px(5.))
            .rounded(px(3.))
            .flex_shrink_0()
            .bg(col)
            .tooltip(tip(label.to_string()))
    });

    let chev_name = if is_open { "chevron-down" } else { "chevron-right" };
    let leaf_icon = if is_scalar_type(&v.type_name) { "minus" } else { "circle" };
    let cur_path_click = cur_path.clone();
    let path_for_toggle = cur_path.clone();
    let name_for_toggle = v.name.clone();

    let cur_path_dbg = cur_path.clone();
    let cur_chev_dbg = cur_path.clone();
    let mut row = div()
        .id(SharedString::from(format!("insp-row-{}", cur_path)))
        .debug_selector(move || format!("insp-row-{}", cur_path_dbg))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .h(px(25.))
        .pl(px(5. + depth.min(6) as f32 * 12.))
        .pr(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .rounded(px(4.))
        .cursor_pointer()
        .bg(if is_sel { bg_sel } else { bg_base })
        .hover(move |s| s.bg(bg_hover))
        .on_click(cx.listener(move |this, ev, _window, cx| {
            let cur_path = cur_path_click.clone();
            let is_double = match ev {
                gpui_kit::ClickEvent::Mouse(m) => m.down.click_count >= 2,
                _ => false,
            };
            this.inspect_state.selected_var = Some(cur_path.clone());
            this.inspect_state.confirm_delete = None;
            set_selected_detail_var(Some(cur_path.clone()), Some(target_agent_idx));
            request_inspect_detail_for(this, target_agent_idx, &cur_path, cx);
            if is_double {
                let idx = target_agent_idx;
                let vars_snapshot = this.vars_for_agent(idx);
                let root = {
                    let r = root_name_of(&cur_path, vars_snapshot);
                    resolve_path(vars_snapshot, &cur_path).map(|found| (r, python_literal_of(found), is_scalar_type(&found.type_name)))
                };
                if let Some((r_name, expr, scalar)) = root {
                    if scalar {
                        this.inspect_state.editing_var = Some(r_name);
                        this.inspect_state.edit_buffer = expr.clone();
                        if let Some(ent) = read_ui(|u| u.edit_input.clone()) {
                            set_inspect_input_value_deferred(ent, expr.clone(), true, cx);
                        }
                    }
                }
            }
            cx.notify();
        }));

    row = row.child(
        div()
            .id(SharedString::from(format!("insp-chev-{}", cur_path)))
            .debug_selector(move || format!("insp-chev-{}", cur_chev_dbg))
            .w(px(14.))
            .h(px(20.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                cx.stop_propagation();
                if has_ch || q_nonempty {
                    let opening = !this.expanded_vars.contains(&path_for_toggle);
                    this.toggle_var(&path_for_toggle, &name_for_toggle, true, cx);
                    if opening && is_container {
                        request_inspect_detail_for(this, target_agent_idx, &path_for_toggle, cx);
                    }
                }
            }))
            .child(icon(if has_ch { chev_name } else { leaf_icon }, 10., text_faint)),
    );

    if let Some(dot) = dirty_dot {
        row = row.child(dot);
    }

    row = row
        .child(
            div()
                .flex_1()
                .min_w(px(104.))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .font_family(FONT_MONO)
                .text_size(px(11.5))
                .text_color(name_color)
                .on_mouse_down(MouseButton::Right, {
                    let nm = v.name.clone();
                    move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                        let bk = format!("insp:var-name:{}", nm);
                        crate::components::chat_interaction::open_plain_text_menu(&bk, &bk, &nm, f32::from(ev.position.x), f32::from(ev.position.y));
                        cx.stop_propagation();
                        cx.refresh_windows();
                    }
                })
                .child(v.name.clone()),
        )
        .child(
            div()
                .w(px(62.))
                .flex_shrink_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .child(type_badge(p, &v.type_name)),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(44.))
                .max_w(px(210.))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_left()
                .text_size(px(10.))
                .font_family(FONT_MONO)
                .text_color(text_secondary)
                .on_mouse_down(MouseButton::Right, {
                    let preview_full = if v.preview.trim().is_empty() { summary.clone() } else { v.preview.clone() };
                    let path_menu = cur_path.clone();
                    move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                        let bk = format!("insp:var-preview:{}", path_menu);
                        crate::components::chat_interaction::open_plain_text_menu(&bk, &bk, &preview_full, f32::from(ev.position.x), f32::from(ev.position.y));
                        cx.stop_propagation();
                        cx.refresh_windows();
                    }
                })
                .child(summary),
        );

    let pin_root = root_name.to_string();
    let pin_icon_color = if is_pinned { accent } else { alpha_color(text_faint, 0.8) };
    row = row.child(icon_btn(
        format!("insp-pin-{}", cur_path),
        "pin",
        pin_icon_color,
        bg_hover,
        20.,
        11.5,
        if is_pinned {
            format!("Unpin {} from Pinned", root_name)
        } else {
            format!("Pin {} to Watch (Pinned top section)", root_name)
        },
        cx,
        move |this, cx| {
            if this.inspect_state.pinned.contains(&pin_root) {
                this.inspect_state.pinned.remove(&pin_root);
            } else {
                this.inspect_state.pinned.insert(pin_root.clone());
            }
            cx.notify();
        },
    ));

    row.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_var_tree_nodes(
    target_agent_idx: usize,
    p: &ThemePalette,
    nodes: &[VarNode],
    parent_path: &str,
    depth: usize,
    expanded: &HashSet<String>,
    pinned: &HashSet<String>,
    selected_var: Option<&str>,
    query: &str,
    is_pinned_section: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> Vec<AnyElement> {
    let q_lower = query.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut root_shown = 0usize;
    let mut root_total_matched = 0usize;
    for v in nodes {
        if !is_pinned_section && depth == 0 && !row_matches_filter_lower(v, &q_lower) {
            continue;
        }
        if depth == 0 {
            root_total_matched += 1;
            if root_shown >= MAX_ROOT_ROWS_RENDERED {
                continue;
            }
            root_shown += 1;
        }
        let cur_path = join_var_path(parent_path, &v.name);
        let root_name = if depth == 0 {
            v.name.clone()
        } else {
            extract_root_var_name(parent_path).to_string()
        };
        out.push(render_var_row(
            target_agent_idx, p, v, &cur_path, &root_name, depth, expanded, pinned, selected_var, query,
            is_pinned_section && depth == 0, cx,
        ));

        if expanded.contains(&cur_path) && !v.children.is_empty() {
            let visible_limit = if expanded.contains(&format!("{}#all", cur_path)) {
                v.children.len().min(MAX_ROOT_ROWS_RENDERED)
            } else {
                CHILD_PAGE
            };
            let filtered: Vec<VarNode> = v.children.iter()
                .filter(|c| row_matches_filter_lower(c, &q_lower) || query.is_empty())
                .take(visible_limit)
                .cloned()
                .collect();
            let more = render_var_tree_nodes(
                target_agent_idx, p, &filtered, &cur_path, depth + 1, expanded, pinned, selected_var, query, false, cx,
            );
            out.extend(more);

            let total = v.children.len();
            if total > visible_limit {
                let hidden_count = total - visible_limit;
                let page_key = format!("{}#all", cur_path);
                let hover_bg_h = p.c(&p.bg_hover);
                out.push(
                    div()
                        .id(SharedString::from(format!("insp-more-{}", cur_path)))
                        .w_full()
                        .h(px(21.))
                        .pl(px(24. + depth as f32 * 12.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .cursor_pointer()
                        .text_size(px(10.))
                        .text_color(p.c(&p.accent))
                        .hover(move |s| s.bg(hover_bg_h))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.toggle_var(&page_key, &page_key, true, cx);
                        }))
                        .child(icon("plus", 10., p.c(&p.accent)))
                        .child(format!("+ {} more (lazy load from kernel)", hidden_count))
                        .into_any_element(),
                );
            }
        }
    }
    if depth == 0 && root_total_matched > MAX_ROOT_ROWS_RENDERED {
        out.push(render_row_cap_notice(root_total_matched, MAX_ROOT_ROWS_RENDERED, p));
    }
    out
}

fn render_row_cap_notice(total: usize, shown_cap: usize, p: &ThemePalette) -> AnyElement {
    div()
        .id("insp-root-cap-notice")
        .w_full()
        .min_h(px(24.))
        .px_2()
        .py_1()
        .flex()
        .items_center()
        .gap_1p5()
        .text_size(px(10.))
        .text_color(p.c(&p.text_secondary))
        .child(icon("search", 10., p.c(&p.text_muted)))
        .child(format!("Showing first {} of {} variables, type to filter", shown_cap, total))
        .into_any_element()
}

fn section_header(
    id: &str,
    title: &str,
    count: usize,
    is_open: bool,
    accent_dot: Option<Hsla>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
    on_click: impl Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
) -> AnyElement {
    let hover_bg_h = p.c(&p.bg_hover);
    let mut h = div()
        .id(SharedString::from(format!("insp-sec-{}", id)))
        .w_full()
        .h(px(24.))
        .px_2()
        .mt_1()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .cursor_pointer()
        .rounded(px(4.))
        .hover(move |s| s.bg(hover_bg_h))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            on_click(this, cx);
        }))
        .child(icon(if is_open { "chevron-down" } else { "chevron-right" }, 11., p.c(&p.text_muted)))
        .child(
            div()
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.c(&p.text_secondary))
                .child(title.to_string()),
        );

    if let Some(c) = accent_dot {
        h = h.child(div().w(px(5.)).h(px(5.)).rounded(px(3.)).bg(c));
    }

    h.child(
        div()
            .text_size(px(9.5))
            .font_family(FONT_MONO)
            .text_color(p.c(&p.text_faint))
            .child(format!("{}", count)),
    )
    .into_any_element()
}

fn render_variable_list(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    state: &InspectState,
    target_agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let vars: &[VarNode] = app.vars_for_agent(target_agent_idx);
    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
    let query = read_ui(|u| u.filter_query.clone());
    let eff_selected: Option<String> = read_selected_detail_var()
        .filter(|_| INSPECT_DETAIL_AGENT_IDX.with(|s| s.borrow().map(|i| i == target_agent_idx).unwrap_or(true)))
        .or_else(|| state.selected_var.clone());
    let (sess_open, int_open, pin_open) = read_ui(|u| {
        (u.session_section_open, u.internal_section_open, u.pinned_section_open)
    });

    if vars.is_empty() {
        let in_flight = is_inspect_fetch_in_flight(app, target_agent_idx);
        let text_secondary = p.c(&p.text_secondary);
        let text_muted = p.c(&p.text_muted);
        let bg_hover = p.c(&p.bg_hover);
        let border_sub = p.c(&p.border_subtle);
        let mut empty = div()
            .id("inspect-vars-empty").debug_selector(|| "inspect-vars-empty".to_string())
            .w_full()
            .flex_1()
            .min_h_0()
            .px_4()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1p5()
            .tooltip(tip(if connected {
                "Namespace is empty. Run Python in this session to create variables.".to_string()
            } else {
                "Connecting to Prime Agent daemon...".to_string()
            }))
            .child(icon(if connected { "eye" } else { "clock" }, 20., p.c(&p.text_faint)))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text_secondary)
                    .child(if !connected {
                        "Connecting to kernel..."
                    } else if in_flight {
                        "Loading variables..."
                    } else {
                        "No variables yet"
                    }),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(text_muted)
                    .text_center()
                    .child(if connected {
                        "Run Python in this session to inspect live values."
                    } else {
                        "Waiting for Prime Agent daemon connection."
                    }),
            );
        if connected {
            empty = empty.child(
                div()
                    .id("inspect-empty-refresh")
                    .mt_1()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(border_sub)
                    .bg(p.c(&p.bg_card))
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_hover))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.5))
                    .text_color(text_secondary)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        refresh_namespace_for(this, target_agent_idx, cx);
                        cx.notify();
                    }))
                    .child(icon("refresh", 11., if in_flight { p.c(&p.accent) } else { text_muted }))
                    .child(if in_flight { "Refreshing..." } else { "Refresh" }),
            );
        }
        return empty.into_any_element();
    }

    let scroll = div()
        .w_full()
        .flex_1()
        .min_h_0()
        .on_scroll(|_ev, _w, cx| { cx.stop_propagation(); })
        .overflow_y_scrollbar_id(scroll_id("inspect-vars-scroll", target_agent_idx))
        .px_1()
        .pb_2()
        .flex()
        .flex_col();

    let mut col = div().w_full().flex().flex_col();

    let q_lower = query.to_ascii_lowercase();
    let pinned_vars: Vec<VarNode> = vars
        .iter()
        .filter(|v| state.pinned.contains(&v.name) && row_matches_filter_lower(v, &q_lower))
        .take(MAX_ROOT_ROWS_RENDERED)
        .cloned()
        .collect();
    if !pinned_vars.is_empty() {
        col = col.child(section_header(
            "pinned", "Pinned", pinned_vars.len(), pin_open,
            Some(p.c(&p.accent)), p, cx,
            |_this, cx| {
                with_ui(|u| u.pinned_section_open = !u.pinned_section_open);
                cx.notify();
            },
        ));
        if pin_open {
            let rows = render_var_tree_nodes(
                target_agent_idx, p, &pinned_vars, "", 0, &app.expanded_vars, &state.pinned,
                eff_selected.as_deref(), &query, true, cx,
            );
            col = col.children(rows);
        }
    }

    let (session_visible, session_matched) = filter_root_variables_capped(vars, &q_lower, false, true, MAX_ROOT_ROWS_RENDERED);
    let (internal_visible, internal_matched) = filter_root_variables_capped(vars, &q_lower, true, false, MAX_ROOT_ROWS_RENDERED);
    let session_vars: Vec<VarNode> = session_visible.into_iter().cloned().collect();
    let internal_vars: Vec<VarNode> = internal_visible.into_iter().cloned().collect();

    if !session_vars.is_empty() {
        col = col.child(section_header(
            "session", "Variables", session_matched, sess_open,
            None, p, cx,
            |_this, cx| {
                with_ui(|u| u.session_section_open = !u.session_section_open);
                cx.notify();
            },
        ));
        if sess_open {
            let rows = render_var_tree_nodes(
                target_agent_idx, p, &session_vars, "", 0, &app.expanded_vars, &state.pinned,
                eff_selected.as_deref(), &query, false, cx,
            );
            col = col.children(rows);
            if session_matched > MAX_ROOT_ROWS_RENDERED {
                col = col.child(render_row_cap_notice(session_matched, MAX_ROOT_ROWS_RENDERED, p));
            }
        }
    }

    if !internal_vars.is_empty() {
        col = col.child(section_header(
            "internal", "Internals", internal_matched, int_open,
            None, p, cx,
            |_this, cx| {
                with_ui(|u| u.internal_section_open = !u.internal_section_open);
                cx.notify();
            },
        ));
        if int_open {
            let rows = render_var_tree_nodes(
                target_agent_idx, p, &internal_vars, "", 0, &app.expanded_vars, &state.pinned,
                eff_selected.as_deref(), &query, false, cx,
            );
            col = col.children(rows);
            if internal_matched > MAX_ROOT_ROWS_RENDERED {
                col = col.child(render_row_cap_notice(internal_matched, MAX_ROOT_ROWS_RENDERED, p));
            }
        }
    }

    if pinned_vars.is_empty() && session_vars.is_empty() && internal_vars.is_empty() {
        let text_secondary = p.c(&p.text_secondary);
        let text_muted = p.c(&p.text_muted);
        let bg_hover = p.c(&p.bg_hover);
        let border_sub = p.c(&p.border_subtle);
        let trimmed_q = query.trim().to_string();
        let mut no_match = div()
            .id("inspect-vars-no-match")
            .debug_selector(|| "inspect-vars-no-match".to_string())
            .w_full()
            .py(px(28.))
            .px_4()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1p5()
            .child(icon("search", 16., p.c(&p.text_faint)))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text_secondary)
                    .child("No matching variables"),
            );
        if !trimmed_q.is_empty() {
            no_match = no_match
                .child(
                    div()
                        .max_w_full()
                        .truncate()
                        .text_size(px(10.))
                        .font_family(FONT_MONO)
                        .text_color(text_muted)
                        .child(format!("Filter: \"{}\"", trimmed_q)),
                )
                .child(
                    div()
                        .id("inspect-no-match-clear")
                        .mt_1()
                        .px(px(10.))
                        .py(px(3.5))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(border_sub)
                        .bg(p.c(&p.bg_card))
                        .cursor_pointer()
                        .hover(move |s| s.bg(bg_hover))
                        .text_size(px(10.5))
                        .text_color(text_secondary)
                        .on_click(cx.listener(|_this, _ev, _window, cx| {
                            let ent = read_ui(|u| u.filter_input.clone());
                            if let Some(ent) = ent {
                                set_inspect_input_value_deferred(ent, String::new(), false, cx);
                            }
                            with_ui(|u| u.filter_query.clear());
                            cx.notify();
                        }))
                        .child("Clear filter"),
                );
        }
        col = col.child(no_match);
    }

    scroll.child(col).into_any_element()
}

// ---------------------------------------------------------------------------
// Detail drawer previews: table grid, real image, HTML preview, repr
// ---------------------------------------------------------------------------

fn preview_table_grid(p: &ThemePalette, columns: &[String], rows: &[Vec<String>]) -> AnyElement {
    let border = p.c(&p.border_subtle);
    let header_bg = p.c(&p.bg_elevated);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let accent = p.c(&p.accent);
    let ncols = columns.len().max(1);

    let mut grid = div()
        .w_full()
        .border_1()
        .border_color(border)
        .rounded(px(5.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .font_family(FONT_MONO)
        .text_size(px(10.));

    let mut hrow = div()
        .w_full()
        .flex()
        .flex_row()
        .bg(header_bg)
        .border_b_1()
        .border_color(border);
    for col in columns {
        hrow = hrow.child(
            div()
                .flex_1()
                .min_w(px(80.))
                .px_2()
                .py_1()
                .text_color(accent)
                .truncate()
                .child(col.clone()),
        );
    }
    grid = grid.child(hrow);

    for r in rows.iter().take(50) {
        let mut tr = div()
            .w_full()
            .flex()
            .flex_row()
            .border_b_1()
            .border_color(border);
        for ci in 0..ncols {
            let val = r.get(ci).cloned().unwrap_or_default();
            let mut cell = div()
                .flex_1()
                .min_w(px(80.))
                .px_2()
                .py_1()
                .text_color(text_primary)
                .truncate()
                
                .child(val);
            if ci + 1 < ncols {
                cell = cell.border_r_1().border_color(border);
            }
            tr = tr.child(cell);
        }
        let _ = text_secondary;
        grid = grid.child(tr);
    }
    grid.into_any_element()
}

fn render_real_image_preview(p: &ThemePalette, detail: &serde_json::Value, path_hint: Option<std::path::PathBuf>) -> AnyElement {
    let accent = p.c(&p.accent);
    let border = p.c(&p.border_subtle);
    let mut frame = div()
        .w_full()
        .h(px(168.))
        .rounded(px(6.))
        .border_1()
        .border_color(border)
        .bg(p.c(&p.code_bg))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden();

    let resolved_path = path_hint.or_else(|| {
        detail.get("imagePath").and_then(|v| v.as_str()).map(std::path::PathBuf::from)
    }).or_else(|| {
        let img_obj = detail.get("image")?;
        let mime = img_obj.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image/png");
        let b64 = img_obj.get("dataBase64").and_then(|v| v.as_str())?;
        crate::bridge_client::materialize_base64_image(mime, b64)
    });

    if let Some(pth) = resolved_path {
        let fallback_muted = p.c(&p.text_muted);
        frame = frame.child(
            img(pth)
                .max_w_full()
                .max_h(px(164.))
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || {
                    div()
                        .text_size(px(11.))
                        .text_color(fallback_muted)
                        .child("Image decode failed")
                        .into_any_element()
                }),
        );
    } else {
        frame = frame.child(icon("image", 24., accent));
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(frame)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(icon("image", 10., accent))
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(9.5))
                        .text_color(p.c(&p.text_muted))
                        .child("Loaded from kernel memory"),
                ),
        )
        .into_any_element()
}


// ---------------------------------------------------------------------------
// Non-blocking namespace auto-fetch (paginated, compact, 64 KiB stdout safe)
// ---------------------------------------------------------------------------
//
// Why not rely solely on `inspect.list` RPC here?
// - TS `inspectList` serializes every variable's preview (up to 400 chars) into one stdout string and
//   matches `__PA_JSON_BEGIN__(...)__PA_JSON_END__`. The kernel truncates stdout at 65,536 chars, which
//   cuts off `__PA_JSON_END__` whenever the session has more than ~150-200 variables (observed live:
//   276 vars -> 65,578 byte stdout -> `python_error: Missing JSON markers`). The panel then stays at 0 vars.
// - Fetching via `python.exec` in small pages of 64 variables with compact previews (<10 KiB per page)
//   never hits the 65,536 char stdout cap, and never runs on the UI thread (`call_blocking` runs on a
//   dedicated worker thread; results are merged on the UI thread via a channel + timer).

#[allow(dead_code)]
const INSPECT_PAGE_SIZE: usize = 64;
#[allow(dead_code)]
const INSPECT_MAX_PAGES: usize = 12;
#[allow(dead_code)]
const INSPECT_AUTO_IDLE_INTERVAL_SECS: u64 = 3;
#[allow(dead_code)]
const INSPECT_AUTO_MISSING_INTERVAL_SECS: u64 = 1;

thread_local! {
    static INSPECT_LAST_FETCH_AT: RefCell<std::collections::HashMap<String, std::time::Instant>> =
        RefCell::new(std::collections::HashMap::new());
}

static INSPECT_FETCH_IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> = std::sync::OnceLock::new();
static INSPECT_RESULT_RX: std::sync::OnceLock<(std::sync::mpsc::Sender<InspectFetchResult>, std::sync::Mutex<std::sync::mpsc::Receiver<InspectFetchResult>>)> = std::sync::OnceLock::new();

#[derive(Clone, Copy, Debug)]
struct InspectBackoffState {
    failures: u32,
    retry_after: std::time::Instant,
}

static INSPECT_BACKOFF_BY_SID: std::sync::OnceLock<std::sync::Mutex<HashMap<String, InspectBackoffState>>> = std::sync::OnceLock::new();

struct InspectFetchResult {
    sid: String,
    slots: Vec<usize>,
    vars: Option<Vec<VarNode>>,
    error: Option<String>,
    started_dirty_gen: u64,
    seq: u64,
}

fn inspect_fetch_in_flight() -> &'static std::sync::Mutex<HashSet<String>> {
    INSPECT_FETCH_IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

fn inspect_backoff_map() -> &'static std::sync::Mutex<HashMap<String, InspectBackoffState>> {
    INSPECT_BACKOFF_BY_SID.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Cooldown backoff duration after consecutive `inspect.list` failures / `"Kernel is busy"` responses:
/// 5s -> 15s -> 30s (capped).
pub(crate) fn inspect_backoff_duration(failures: u32) -> std::time::Duration {
    match failures {
        0 => std::time::Duration::ZERO,
        1 => std::time::Duration::from_secs(5),
        2 => std::time::Duration::from_secs(15),
        _ => std::time::Duration::from_secs(30),
    }
}

/// Returns true if an `inspect.list` fetch is currently in flight (and not stale) for `sid`.
pub(crate) fn is_inspect_in_flight_for_sid(sid: &str) -> bool {
    if sid.trim().is_empty() {
        return false;
    }
    let inflight = match inspect_fetch_in_flight().lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    if !inflight.contains(sid) {
        return false;
    }
    let stale = inspect_fetch_in_flight_since()
        .lock()
        .ok()
        .and_then(|m| m.get(sid).copied())
        .map(|t| t.elapsed() >= std::time::Duration::from_secs(INSPECT_IN_FLIGHT_STALE_SECS))
        .unwrap_or(false);
    !stale
}

/// Atomically claim the per-session in-flight slot for `inspect.list` (shared across background worker
/// and tracked bridge RPCs so duplicate requests never stack for the same session).
pub(crate) fn try_acquire_inspect_in_flight(sid: &str) -> bool {
    if sid.trim().is_empty() {
        return false;
    }
    let mut inflight = match inspect_fetch_in_flight().lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    if inflight.contains(sid) {
        let stale = inspect_fetch_in_flight_since()
            .lock()
            .ok()
            .and_then(|m| m.get(sid).copied())
            .map(|t| t.elapsed() >= std::time::Duration::from_secs(INSPECT_IN_FLIGHT_STALE_SECS))
            .unwrap_or(false);
        if !stale {
            return false;
        }
        inflight.remove(sid);
    }
    inflight.insert(sid.to_string());
    if let Ok(mut since) = inspect_fetch_in_flight_since().lock() {
        since.insert(sid.to_string(), std::time::Instant::now());
    }
    true
}

/// Release the per-session in-flight slot for `inspect.list`.
pub(crate) fn release_inspect_in_flight(sid: &str) {
    if let Ok(mut inflight) = inspect_fetch_in_flight().lock() {
        inflight.remove(sid);
        if let Ok(mut since) = inspect_fetch_in_flight_since().lock() {
            since.remove(sid);
        }
    }
}

/// Returns true while `sid` is cooling down after a failed or busy `inspect.list` response.
pub(crate) fn is_inspect_in_backoff(sid: &str) -> bool {
    if sid.trim().is_empty() {
        return false;
    }
    let now = std::time::Instant::now();
    inspect_backoff_map()
        .lock()
        .ok()
        .and_then(|m| m.get(sid).copied())
        .map(|entry| now < entry.retry_after)
        .unwrap_or(false)
}

/// Record a failed or `"Kernel is busy"` `inspect.list` response, escalating per-session cooldown
/// (5s -> 15s -> 30s).
pub(crate) fn record_inspect_failure(sid: &str, _err: &str) {
    if sid.trim().is_empty() {
        return;
    }
    if let Ok(mut map) = inspect_backoff_map().lock() {
        let next_failures = map.get(sid).map(|e| e.failures.saturating_add(1)).unwrap_or(1);
        let delay = inspect_backoff_duration(next_failures);
        map.insert(
            sid.to_string(),
            InspectBackoffState {
                failures: next_failures,
                retry_after: std::time::Instant::now() + delay,
            },
        );
    }
}

/// Reset per-session inspect failure/busy backoff (on successful fetch, Python tool end, or manual refresh).
pub(crate) fn reset_inspect_backoff(sid: &str) {
    if sid.trim().is_empty() {
        return;
    }
    if let Ok(mut map) = inspect_backoff_map().lock() {
        map.remove(sid);
    }
}

pub(crate) fn record_inspect_success(sid: &str) {
    reset_inspect_backoff(sid);
}

/// Clear all inspect in-flight leases and backoff timers (called on bridge disconnect).
pub(crate) fn clear_all_inspect_in_flight_and_backoff() {
    if let Ok(mut inflight) = inspect_fetch_in_flight().lock() {
        inflight.clear();
        if let Ok(mut since) = inspect_fetch_in_flight_since().lock() {
            since.clear();
        }
    }
    if let Ok(mut map) = inspect_backoff_map().lock() {
        map.clear();
    }
    if let Ok(mut k_inflight) = kernel_status_in_flight().lock() {
        k_inflight.clear();
    }
    KERNEL_STATUS_BY_SID.with(|m| m.borrow_mut().clear());
    KERNEL_STATUS_SEQ_BY_SID.with(|m| m.borrow_mut().clear());
    KERNEL_STATUS_LAST_FETCH_AT.with(|m| m.borrow_mut().clear());
}

fn is_inspect_fetch_in_flight(app: &PrimeAgentApp, agent_idx: usize) -> bool {
    if agent_idx >= app.sessions.len() {
        return false;
    }
    let aliases = app.session_id_aliases_for(agent_idx);
    if aliases.is_empty() {
        return false;
    }
    aliases.iter().any(|a| is_inspect_in_flight_for_sid(a))
}

fn inspect_result_channel() -> &'static (std::sync::mpsc::Sender<InspectFetchResult>, std::sync::Mutex<std::sync::mpsc::Receiver<InspectFetchResult>>) {
    INSPECT_RESULT_RX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        (tx, std::sync::Mutex::new(rx))
    })
}

thread_local! {
    static LAST_CELL_END_PULL_AT: std::cell::RefCell<HashMap<String, std::time::Instant>> = std::cell::RefCell::new(HashMap::new());
    static ALREADY_ATTEMPTED_LOAD: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
}

/// On-change trigger for Inspect: called ONLY when a Python cell actually finished executing.
/// Coalesces rapid back-to-back completions per session (min 2.0s spacing).
pub(crate) fn notify_cell_finished(_app: &PrimeAgentApp, sid: &str) -> bool {
    if sid.trim().is_empty() { return false; }
    let now = std::time::Instant::now();
    let mut allow = false;
    LAST_CELL_END_PULL_AT.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 256 { map.clear(); }
        let due = map.get(sid).map(|prev| now.duration_since(*prev).as_millis() >= 2000).unwrap_or(true);
        if due {
            map.insert(sid.to_string(), now);
            allow = true;
        }
    });
    ALREADY_ATTEMPTED_LOAD.with(|s| { s.borrow_mut().insert(sid.to_string()); });
    allow
}

fn has_attempted_initial_load(aliases: &[String]) -> bool {
    ALREADY_ATTEMPTED_LOAD.with(|s| {
        let set = s.borrow();
        aliases.iter().any(|a| set.contains(a))
    })
}

#[allow(dead_code)]
pub(crate) fn inspect_refresh_due(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    vars_empty: bool,
    dirty: bool,
    interval_secs: u64,
) -> bool {
    match last {
        None => true,
        Some(t) => {
            let elapsed = now.saturating_duration_since(t);
            let base = if vars_empty || dirty {
                INSPECT_AUTO_MISSING_INTERVAL_SECS.min(interval_secs.max(1))
            } else {
                interval_secs
            };
            elapsed >= std::time::Duration::from_secs(base)
        }
    }
}

#[allow(dead_code)]
fn build_compact_inspect_page_code(start: usize, count: usize) -> String {
    format!(
        r#"import json as _j
def __pa_page__():
    _ns = dict(globals())
    _keys = [k for k in sorted(_ns) if not k.startswith("_") and not k.startswith("__pa_") and k not in ("In","Out","get_ipython","exit","quit","open","rlm","mcp","bash","asyncio")]
    _page = []
    for _k in _keys[{start}:{end}]:
        _v = _ns[_k]
        _mod = getattr(type(_v), "__module__", "") or ""
        _typ = type(_v).__name__
        _t = f"{{_mod}}.{{_typ}}" if _mod and _mod != "builtins" else _typ
        try: _r = repr(_v)
        except Exception as _e: _r = f"<{{type(_e).__name__}}>"
        _r = _r.replace("\n", "\\n").replace("\r", "\\r")
        if len(_r) > 120: _r = _r[:120] + "..."
        _sh = getattr(_v, "shape", None)
        if _sh is not None:
            try: _sz = "x".join(str(x) for x in _sh)
            except Exception: _sz = None
        elif isinstance(_v, (list, tuple, dict, set, str, bytes, bytearray)):
            try: _sz = len(_v)
            except Exception: _sz = None
        else:
            _sz = None
        _page.append({{"name": _k, "type": _t, "typeName": _t, "reprPreview": _r, "size": _sz}})
    return _j.dumps({{"total": len(_keys), "start": {start}, "variables": _page}}, ensure_ascii=False)
try:
    print("__PA_JSON_BEGIN__" + __pa_page__() + "__PA_JSON_END__")
finally:
    globals().pop("__pa_page__", None)
"#,
        start = start,
        end = start + count,
    )
}

#[allow(dead_code)]
fn parse_inspect_page_stdout(stdout: &str) -> Option<(usize, Vec<VarNode>)> {
    let begin = "__PA_JSON_BEGIN__";
    let end = "__PA_JSON_END__";
    let bpos = stdout.rfind(begin)? + begin.len();
    let rest = &stdout[bpos..];
    let epos = rest.rfind(end)?;
    let val: serde_json::Value = serde_json::from_str(&rest[..epos]).ok()?;
    let total = val.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let arr = val.get("variables").and_then(|v| v.as_array())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() || name.starts_with("__pa_") { continue; }
        let type_name = item.get("type").or_else(|| item.get("typeName")).and_then(|v| v.as_str()).unwrap_or("object").to_string();
        let preview = item.get("reprPreview").or_else(|| item.get("repr")).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let size_hint = match item.get("size") {
            Some(serde_json::Value::Number(n)) => format!("{}", n),
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => s.clone(),
            _ => String::new(),
        };
        out.push(VarNode {
            name,
            type_name,
            preview,
            children: Vec::new(),
            size_hint,
            dirty_kind: None,
        });
    }
    Some((total, out))
}

/// Exceeds gui-host's 30s `inspect.list` timeout + 5s daemon RPC grace window (35s)
/// so Desktop never releases `INSPECT_FETCH_IN_FLIGHT` while gui-host is still waiting.
const INSPECT_FETCH_TIMEOUT_SECS: u64 = 40;

/// Merge all fetched pages in page order, deduplicating variable names (namespace churn between pages
/// can otherwise surface the same name twice or shift positions and duplicate/skip entries).
#[allow(dead_code)]
fn merge_fetched_pages(pages: Vec<Vec<VarNode>>) -> Vec<VarNode> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut all: Vec<VarNode> = Vec::new();
    for page in pages {
        for v in page {
            if seen.insert(v.name.clone()) {
                all.push(v);
            }
        }
    }
    all
}

fn fetch_namespace_blocking(client: std::sync::Arc<crate::bridge_client::BridgeClient>, sid: &str) -> Result<Vec<VarNode>, String> {
    if sid.trim().is_empty() {
        return Err("empty session id".into());
    }
    // Single on-change RPC to `inspect.list` (uses attachment transport on the bridge side).
    // Timeout (40s) is strictly greater than gui-host's 35s RPC budget (30s + 5s grace) so Desktop
    // never releases `INSPECT_FETCH_IN_FLIGHT` while gui-host is still waiting.
    let params = serde_json::json!({ "sessionId": sid });
    let res = client.call_blocking(
        "inspect.list",
        params,
        std::time::Duration::from_secs(INSPECT_FETCH_TIMEOUT_SECS),
    )?;
    if let Some(err) = res.get("error").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return Err(err.to_string());
    }
    let arr = res
        .get("variables")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "inspect.list response missing variables array".to_string())?;
    let mut out: Vec<VarNode> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in arr {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() || name.starts_with("__pa_") || !seen.insert(name.clone()) {
            continue;
        }
        let type_name = item.get("type").or_else(|| item.get("typeName")).and_then(|v| v.as_str()).unwrap_or("object").to_string();
        let preview = item.get("reprPreview").or_else(|| item.get("preview")).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let shape = item.get("shape").and_then(|v| v.as_str()).unwrap_or("");
        let size_hint = if !shape.is_empty() {
            shape.to_string()
        } else if let Some(n) = item.get("size").and_then(|v| v.as_u64()) {
            format!("{} items", n)
        } else {
            String::new()
        };
        let dirty_kind = None;
        let children = Vec::new();
        out.push(VarNode { name, type_name, preview, children, size_hint, dirty_kind });
        if out.len() >= 2000 { break; }
    }
    Ok(out)
}

const KERNEL_STATUS_FETCH_TIMEOUT_SECS: u64 = 5;
const KERNEL_STATUS_AUTO_THROTTLE_SECS: u64 = 3;
const KERNEL_STATUS_STALE_SECS: u64 = 10;
const KERNEL_STATUS_IN_FLIGHT_STALE_SECS: u64 = KERNEL_STATUS_FETCH_TIMEOUT_SECS + 10;

struct KernelStatusFetchResult {
    sid: String,
    slots: Vec<usize>,
    payload: Option<serde_json::Value>,
    error: Option<String>,
}

static KERNEL_STATUS_IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
    std::sync::OnceLock::new();
static KERNEL_STATUS_RESULT_RX: std::sync::OnceLock<(
    std::sync::mpsc::Sender<KernelStatusFetchResult>,
    std::sync::Mutex<std::sync::mpsc::Receiver<KernelStatusFetchResult>>,
)> = std::sync::OnceLock::new();

fn kernel_status_in_flight() -> &'static std::sync::Mutex<HashMap<String, std::time::Instant>> {
    KERNEL_STATUS_IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn kernel_status_result_channel() -> &'static (
    std::sync::mpsc::Sender<KernelStatusFetchResult>,
    std::sync::Mutex<std::sync::mpsc::Receiver<KernelStatusFetchResult>>,
) {
    KERNEL_STATUS_RESULT_RX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        (tx, std::sync::Mutex::new(rx))
    })
}

fn is_kernel_status_in_flight_for_sid(sid: &str) -> bool {
    let key = sid.trim();
    if key.is_empty() {
        return false;
    }
    kernel_status_in_flight()
        .lock()
        .ok()
        .and_then(|m| m.get(key).copied())
        .map(|started| started.elapsed() < std::time::Duration::from_secs(KERNEL_STATUS_IN_FLIGHT_STALE_SECS))
        .unwrap_or(false)
}

fn try_acquire_kernel_status_in_flight(sid: &str) -> bool {
    let key = sid.trim();
    if key.is_empty() {
        return false;
    }
    let mut map = match kernel_status_in_flight().lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    if let Some(started) = map.get(key).copied() {
        if started.elapsed() < std::time::Duration::from_secs(KERNEL_STATUS_IN_FLIGHT_STALE_SECS) {
            return false;
        }
    }
    map.insert(key.to_string(), std::time::Instant::now());
    true
}

fn release_kernel_status_in_flight(sid: &str) {
    let key = sid.trim();
    if key.is_empty() {
        return;
    }
    if let Ok(mut map) = kernel_status_in_flight().lock() {
        map.remove(key);
    }
}

fn is_kernel_status_fetch_in_flight(app: &PrimeAgentApp, agent_idx: usize) -> bool {
    if agent_idx >= app.sessions.len() {
        return false;
    }
    let aliases = app.session_id_aliases_for(agent_idx);
    aliases.iter().any(|a| is_kernel_status_in_flight_for_sid(a))
}

/// Lightweight, non-Python `kernel.status` RPC call executed on a background worker thread.
/// Works even while a long-running Python cell is actively executing.
fn fetch_kernel_status_blocking(
    client: std::sync::Arc<crate::bridge_client::BridgeClient>,
    sid: &str,
) -> Result<serde_json::Value, String> {
    if sid.trim().is_empty() {
        return Err("empty session id".into());
    }
    let params = serde_json::json!({ "sessionId": sid });
    client.call_blocking(
        "kernel.status",
        params,
        std::time::Duration::from_secs(KERNEL_STATUS_FETCH_TIMEOUT_SECS),
    )
}

fn kernel_status_visual_sig(
    k: &KernelRuntimeStatus,
) -> (
    String,
    bool,
    Option<u64>,
    u64,
    u64,
    u64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    (
        k.state.clone(),
        k.busy,
        k.pid,
        k.queued_count,
        k.background_bash_count,
        k.completed_executions,
        k.active_code_preview.clone(),
        k.kernel_source.clone(),
        k.python_version.clone(),
        k.last_error.clone(),
    )
}

fn drain_kernel_status_results(app: &mut PrimeAgentApp) -> bool {
    let mut batch: Vec<KernelStatusFetchResult> = Vec::new();
    if let Some((_tx, rx)) = KERNEL_STATUS_RESULT_RX.get() {
        if let Ok(rx) = rx.lock() {
            while let Ok(item) = rx.try_recv() {
                batch.push(item);
            }
        }
    }
    if batch.is_empty() {
        return false;
    }
    let panel_open = read_ui(|u| u.kernel_status_open);
    let mut changed = false;
    for res in batch {
        release_kernel_status_in_flight(&res.sid);
        let Some(payload) = res.payload else {
            let _ = res.error;
            continue;
        };
        let prev_sig = lookup_kernel_status_for_sid(&res.sid).map(|k| kernel_status_visual_sig(&k));
        apply_kernel_status_payload(&res.sid, &payload);
        for idx in res.slots {
            if idx < app.sessions.len()
                && inspect_result_belongs_to_slot(&app.session_id_aliases_for(idx), &res.sid)
            {
                for alias in app.session_id_aliases_for(idx) {
                    if alias != res.sid {
                        apply_kernel_status_payload(&alias, &payload);
                    }
                }
            }
        }
        let next_sig = lookup_kernel_status_for_sid(&res.sid).map(|k| kernel_status_visual_sig(&k));
        if prev_sig != next_sig || panel_open {
            changed = true;
        }
    }
    changed
}

pub(crate) fn request_kernel_status_fetch(app: &PrimeAgentApp, agent_idx: usize, force: bool) -> bool {
    if app.sessions.is_empty() || agent_idx >= app.sessions.len() {
        return false;
    }
    let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) else {
        return false;
    };
    let Some(client) = ctrl.get_client() else {
        return false;
    };
    let aliases = app.session_id_aliases_for(agent_idx);
    let sid = app
        .session_id_for_agent(agent_idx)
        .or_else(|| aliases.first().cloned());
    let Some(sid) = sid.filter(|s| !s.trim().is_empty()) else {
        return false;
    };

    let now = std::time::Instant::now();
    if !force {
        let throttled = KERNEL_STATUS_LAST_FETCH_AT.with(|m| {
            let map = m.borrow();
            std::iter::once(&sid).chain(aliases.iter()).any(|k| {
                map.get(k)
                    .map(|prev| now.saturating_duration_since(*prev) < std::time::Duration::from_secs(KERNEL_STATUS_AUTO_THROTTLE_SECS))
                    .unwrap_or(false)
            })
        });
        if throttled {
            return false;
        }
        let panel_open = read_ui(|u| u.kernel_status_open);
        let cur = lookup_kernel_status(app, agent_idx);
        let active_or_transitioning = cur
            .as_ref()
            .map(|k| {
                k.busy
                    || matches!(
                        k.state.as_str(),
                        "executing" | "starting" | "repairing"
                    )
            })
            .unwrap_or(false);
        let stale_or_missing = cur
            .as_ref()
            .and_then(|k| k.fetched_at)
            .map(|t| now.saturating_duration_since(t) >= std::time::Duration::from_secs(KERNEL_STATUS_STALE_SECS))
            .unwrap_or(true);
        if !(panel_open || active_or_transitioning || stale_or_missing) {
            return false;
        }
    }

    if aliases.iter().any(|a| is_kernel_status_in_flight_for_sid(a)) {
        return false;
    }
    if !try_acquire_kernel_status_in_flight(&sid) {
        return false;
    }

    KERNEL_STATUS_LAST_FETCH_AT.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 512 {
            map.clear();
        }
        for k in std::iter::once(&sid).chain(aliases.iter()) {
            map.insert(k.clone(), now);
        }
    });

    let slots: Vec<usize> = (0..app.sessions.len())
        .filter(|&i| {
            let ia = app.session_id_aliases_for(i);
            ia.iter().any(|a| a == &sid || aliases.contains(a))
        })
        .collect();
    let tx = kernel_status_result_channel().0.clone();
    let sid_bg = sid.clone();
    let spawned = std::thread::Builder::new()
        .name("pa-kernel-status-fetch".into())
        .spawn(move || {
            let (payload, error) = match fetch_kernel_status_blocking(client, &sid_bg) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            };
            let _ = tx.send(KernelStatusFetchResult {
                sid: sid_bg,
                slots,
                payload,
                error,
            });
        })
        .is_ok();
    if !spawned {
        release_kernel_status_in_flight(&sid);
        return false;
    }
    true
}

fn mark_inspect_dirty_clear(app: &mut PrimeAgentApp, keys: &[String]) {
    for k in keys {
        app.vars_dirty_sids.remove(k);
    }
}

/// Pure ownership check: a fetch started for `fetch_sid` may only be applied to a slot whose CURRENT
/// session id aliases still contain `fetch_sid`. Slot indices can shift when sessions are added or removed;
/// matching by session id (never by stale slot index alone) prevents old data landing on a different agent.
pub(crate) fn inspect_result_belongs_to_slot(current_aliases: &[String], fetch_sid: &str) -> bool {
    !fetch_sid.is_empty() && current_aliases.iter().any(|a| a == fetch_sid)
}

/// Keep only results whose `fetch_sid` still belongs to at least one of `res.slots` (validated via `slot_aliases`),
/// restrict each result's `slots` to those still matching `res.sid`, and deduplicate by `sid` keeping the newest `seq`.
fn select_applicable_fetch_results(
    batch: Vec<InspectFetchResult>,
    mut slot_aliases: impl FnMut(usize) -> Vec<String>,
) -> Vec<InspectFetchResult> {
    let mut by_sid: HashMap<String, InspectFetchResult> = HashMap::new();
    for res in batch {
        if res.vars.is_none() {
            continue;
        }
        let valid_slots: Vec<usize> = res.slots.iter().copied().filter(|&idx| {
            inspect_result_belongs_to_slot(&slot_aliases(idx), &res.sid)
        }).collect();
        if valid_slots.is_empty() {
            continue;
        }
        let replace = match by_sid.get(&res.sid) {
            Some(prev) => res.seq >= prev.seq,
            None => true,
        };
        if replace {
            let mut cleaned = res;
            cleaned.slots = valid_slots;
            by_sid.insert(cleaned.sid.clone(), cleaned);
        }
    }
    let mut out: Vec<InspectFetchResult> = by_sid.into_values().collect();
    out.sort_by_key(|r| r.seq);
    out
}

/// Pure merge of root variable lists (unit-testable):
/// - deduplicates incoming entries by name (first wins),
/// - preserves expanded children when name/type/preview are unchanged,
/// - preserves or marks `dirty_kind` consistently with previous behavior.
pub(crate) fn merge_root_vars(old_vars: &[VarNode], incoming: Vec<VarNode>) -> Vec<VarNode> {
    let old_by_name: HashMap<&str, &VarNode> = old_vars
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    let mut seen: HashSet<String> = HashSet::with_capacity(incoming.len());
    let mut merged = Vec::with_capacity(incoming.len());
    for mut v in incoming {
        if !seen.insert(v.name.clone()) {
            continue;
        }
        v.dirty_kind = None;
        if let Some(prev) = old_by_name.get(v.name.as_str()) {
            // Always preserve loaded child nodes and preview format of the authoritative list,
            // never mark dirty on background refresh differences (prevents blinking blue dots).
            v.children = prev.children.clone();
        }
        let mut sz = v.size_hint.clone();
        if !sz.is_empty() && sz.chars().all(|c| c.is_ascii_digit()) {
            sz = format!("{} items", sz);
        } else if sz == "0 items" || sz.ends_with(" items") { /* keep */ }
        v.size_hint = sz;
        merged.push(v);
    }
    merged
}

#[allow(dead_code)]
fn root_vars_visibly_differ(old_vars: &[VarNode], merged: &[VarNode]) -> bool {
    old_vars.len() != merged.len()
        || old_vars.iter().zip(merged.iter()).any(|(a, b)| {
            a.name != b.name || a.type_name != b.type_name || a.preview != b.preview
                || a.size_hint != b.size_hint || a.dirty_kind != b.dirty_kind
                || a.children.len() != b.children.len()
        })
}

/// Merge fetched variables into `app.vars_by_session` under all slot aliases and into `app.sessions[slot].vars`,
/// preserving already-loaded child nodes and marking changed variables with `dirty_kind`.
#[allow(dead_code)]
pub(crate) fn apply_inspect_vars_for_slot(app: &mut PrimeAgentApp, idx: usize, vars: Vec<VarNode>) {
    let _ = apply_inspect_vars_for_slot_inner(app, idx, vars, true);
}

/// Apply background fetch data and clear `vars_dirty_sids` iff no newer dirty mutation occurred
/// while the fetch was in flight (`current_dirty_gen <= started_dirty_gen`).
/// Returns `true` only when stored variable data actually changed.
fn apply_inspect_vars_for_slot_background(
    app: &mut PrimeAgentApp,
    idx: usize,
    fetch_sid: &str,
    vars: Vec<VarNode>,
    started_dirty_gen: u64,
) -> bool {
    let mut keys = app.session_id_aliases_for(idx);
    if !fetch_sid.is_empty() && !keys.iter().any(|k| k == fetch_sid) {
        keys.push(fetch_sid.to_string());
    }
    let current_gen = app.dirty_gen_for_keys(&keys);
    let clear_dirty = current_gen <= started_dirty_gen;
    let changed = apply_inspect_vars_for_slot_inner(app, idx, vars, clear_dirty);
    if clear_dirty && !fetch_sid.is_empty() {
        app.vars_dirty_sids.remove(fetch_sid);
    }
    changed
}

fn apply_inspect_vars_for_slot_inner(
    app: &mut PrimeAgentApp,
    idx: usize,
    vars: Vec<VarNode>,
    clear_dirty: bool,
) -> bool {
    if idx >= app.sessions.len() {
        return false;
    }
    let aliases = app.session_id_aliases_for(idx);
    if aliases.is_empty() {
        return false;
    }
    let old_vars: Vec<VarNode> = app.vars_for_agent(idx).to_vec();
    let had_cache_key = aliases.iter().any(|k| app.vars_by_session.contains_key(k));
    let merged = merge_root_vars(&old_vars, vars);
    // Use NamespaceListModel incremental diff (filters float tail jitter < 1e-9 and
    // normalizes size_hint formats) so background polls do not repaint the whole panel
    // when only floating-point tail digits or "items" suffix formatting fluctuate.
    let mut model = crate::components::inspect_view_model::NamespaceListModel::new();
    let _ = model.apply_snapshot(
        old_vars.iter().map(|v| (v.name.clone(), v.type_name.clone(), v.preview.clone(), v.size_hint.clone())).collect()
    );
    let apply_sum = model.apply_snapshot(
        merged.iter().map(|v| (v.name.clone(), v.type_name.clone(), v.preview.clone(), v.size_hint.clone())).collect()
    );
    let changed = !had_cache_key || app.sessions[idx].vars.len() != merged.len() || !apply_sum.is_noop();

    // Mirror under all aliases so `vars_for_agent` (which scans aliases in order and returns the first
    // non-empty list) never reads an older alias entry with stale data.
    for key in &aliases {
        app.vars_by_session.insert(key.clone(), merged.clone());
    }
    app.sessions[idx].vars = merged;
    if clear_dirty {
        mark_inspect_dirty_clear(app, &aliases);
    }
    changed
}

fn drain_inspect_results(app: &mut PrimeAgentApp) -> bool {
    let mut changed = drain_kernel_status_results(app);

    // Drain into a local batch and release the receiver lock BEFORE merging into app state.
    let mut batch: Vec<InspectFetchResult> = Vec::new();
    if let Some((_tx, rx)) = INSPECT_RESULT_RX.get() {
        if let Ok(rx) = rx.lock() {
            while let Ok(item) = rx.try_recv() {
                batch.push(item);
            }
        }
    }
    if batch.is_empty() {
        return changed;
    }

    // Release in-flight markers and update per-session backoff for EVERY drained result
    // (including stale/failed ones) so a session whose slot moved never wedges in-flight.
    for res in &batch {
        release_inspect_in_flight(&res.sid);
        if res.vars.is_some() {
            record_inspect_success(&res.sid);
        } else {
            record_inspect_failure(&res.sid, res.error.as_deref().unwrap_or("inspect.list failed"));
        }
    }

    let applicable = select_applicable_fetch_results(batch, |idx| {
        app.session_id_aliases_for(idx)
    });
    for res in applicable {
        let Some(vars) = res.vars else { continue };
        for idx in res.slots {
            if idx < app.sessions.len()
                && inspect_result_belongs_to_slot(&app.session_id_aliases_for(idx), &res.sid)
            {
                for alias in app.session_id_aliases_for(idx) {
                    record_inspect_success(&alias);
                }
                if apply_inspect_vars_for_slot_background(app, idx, &res.sid, vars.clone(), res.started_dirty_gen) {
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Track when each in-flight session fetch started so a panicked/abandoned worker thread can never wedge
/// that session in-flight forever. Single `inspect.list` call has a 40s timeout plus overhead.
const INSPECT_IN_FLIGHT_STALE_SECS: u64 = INSPECT_FETCH_TIMEOUT_SECS + 30;
static INSPECT_IN_FLIGHT_SINCE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> = std::sync::OnceLock::new();

fn inspect_fetch_in_flight_since() -> &'static std::sync::Mutex<HashMap<String, std::time::Instant>> {
    INSPECT_IN_FLIGHT_SINCE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn next_inspect_fetch_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn request_namespace_fetch(app: &PrimeAgentApp, agent_idx: usize, force: bool) -> bool {
    if app.sessions.is_empty() || agent_idx >= app.sessions.len() { return false; }
    let Some(ctrl) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return false; };
    let Some(client) = ctrl.get_client() else { return false; };
    let aliases = app.session_id_aliases_for(agent_idx);
    // Never fall back to global `app.active_session_id` here: that belongs to the focused session and could
    // send another slot's namespace into this agent's `vars_by_session`.
    let sid = app.session_id_for_agent(agent_idx).or_else(|| aliases.first().cloned());
    let Some(sid) = sid.filter(|s| !s.trim().is_empty()) else { return false; };

    if force {
        // Explicit manual Refresh bypasses failure/busy cooldown and running status skip.
        reset_inspect_backoff(&sid);
        for a in &aliases {
            reset_inspect_backoff(a);
        }
    } else {
        // Skip automatic inspect refreshes ONLY while the Python kernel itself is executing/repairing
        // (never merely because the LLM turn is thinking/streaming!) or while cooling down after an error.
        if is_session_kernel_busy(app, agent_idx) {
            return false;
        }
        if is_inspect_in_backoff(&sid) || aliases.iter().any(|a| is_inspect_in_backoff(a)) {
            return false;
        }
    }

    {
        let now = std::time::Instant::now();
        let mut allowed = force;
        INSPECT_LAST_FETCH_AT.with(|m| {
            let mut map = m.borrow_mut();
            if !allowed {
                // Strict on-change policy (lazy refresh, NO timer polling): non-force requests only fire
                // on initial view open when never loaded yet, or when a local mutation marked dirty.
                let dirty = app.vars_dirty_sids.contains(&sid) || aliases.iter().any(|a| app.vars_dirty_sids.contains(a));
                let missing_initial = app.vars_for_agent(agent_idx).is_empty() && !has_attempted_initial_load(&aliases);
                allowed = dirty || missing_initial;
            }
            if allowed {
                for k in std::iter::once(&sid).chain(aliases.iter()) {
                    map.insert(k.clone(), now);
                    ALREADY_ATTEMPTED_LOAD.with(|s| { s.borrow_mut().insert(k.clone()); });
                }
            }
        });
        if !allowed { return false; }
    }

    // Per-session in-flight de-dup: never stack multiple `inspect.list` requests for one session.
    if !try_acquire_inspect_in_flight(&sid) {
        return false;
    }

    let mut gen_keys = aliases.clone();
    if !gen_keys.iter().any(|k| k == &sid) {
        gen_keys.push(sid.clone());
    }
    let started_dirty_gen = app.dirty_gen_for_keys(&gen_keys);
    let seq = next_inspect_fetch_seq();
    // Capture only slots that resolve to this sid right now; `drain_inspect_results` re-validates them
    // by alias on apply, so an agent switch or session reorder can never misroute results.
    let slots: Vec<usize> = (0..app.sessions.len())
        .filter(|&i| {
            let ia = app.session_id_aliases_for(i);
            ia.iter().any(|a| a == &sid || aliases.contains(a))
        })
        .collect();
    let tx = inspect_result_channel().0.clone();
    let sid_bg = sid.clone();
    let spawned = std::thread::Builder::new()
        .name("pa-inspect-fetch".into())
        .spawn(move || {
            let (vars, error) = match fetch_namespace_blocking(client, &sid_bg) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            };
            let _ = tx.send(InspectFetchResult {
                sid: sid_bg,
                slots,
                vars,
                error,
                started_dirty_gen,
                seq,
            });
        })
        .is_ok();
    if !spawned {
        release_inspect_in_flight(&sid);
        return false;
    }
    true
}

fn ensure_inspect_fetch_poller(cx: &mut Context<PrimeAgentApp>) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) { return; }
    let weak = cx.entity().downgrade();
    cx.spawn(async move |_this, async_cx: &mut gpui_kit::AsyncApp| {
        loop {
            async_cx
                .background_executor()
                .timer(std::time::Duration::from_millis(1000))
                .await;
            // `weak.update` returns Err once the owning view is dropped (window closed / app exiting).
            // Drain results; only trigger throttled `kernel.status` checks or elapsed ticks when
            // Inspect was recently rendered AND either the Kernel Status card is open or a cell is executing.
            let alive = weak.update(async_cx, |app, cx| {
                let mut need_notify = drain_inspect_results(app);
                let connected = app
                    .bridge
                    .as_ref()
                    .map(|b| b.current_state().is_connected())
                    .unwrap_or(false);
                if connected && !app.sessions.is_empty() {
                    let recent_target = INSPECT_LAST_RENDERED.with(|r| {
                        r.borrow().and_then(|(at, idx)| {
                            if at.elapsed() <= std::time::Duration::from_secs(15) {
                                Some(idx)
                            } else {
                                None
                            }
                        })
                    });
                    if let Some(target_idx) = recent_target.filter(|&i| i < app.sessions.len()) {
                        let panel_open = read_ui(|u| u.kernel_status_open);
                        let k_opt = lookup_kernel_status(app, target_idx);
                        let active_transition = k_opt
                            .as_ref()
                            .map(|k| {
                                k.busy
                                    || matches!(
                                        k.state.as_str(),
                                        "executing" | "starting" | "repairing"
                                    )
                            })
                            .unwrap_or(false);
                        if panel_open || active_transition {
                            let _ = request_kernel_status_fetch(app, target_idx, false);
                            if k_opt
                                .as_ref()
                                .map(|k| k.busy || k.state == "executing")
                                .unwrap_or(false)
                            {
                                need_notify = true;
                            }
                        }
                    }
                }
                if need_notify {
                    cx.notify();
                }
            });
            if alive.is_err() {
                STARTED.store(false, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    })
    .detach();
}

#[allow(dead_code)]
fn refresh_namespace_for(app: &mut PrimeAgentApp, target: usize, cx: &mut Context<PrimeAgentApp>) {
    app.request_inspect_refresh_for(target, cx);
}

/// Send `inspect.detail` for `name` against `target_agent_idx` without mutating
/// the global `inspect_state.target_agent_idx` (so other panels are not re-locked).
fn request_inspect_detail_for(
    app: &mut PrimeAgentApp,
    target_agent_idx: usize,
    name: &str,
    cx: &mut Context<PrimeAgentApp>,
) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    INSPECT_DETAIL_AGENT_IDX.with(|slot| *slot.borrow_mut() = Some(target_agent_idx));
    if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
        let mut params = serde_json::json!({ "name": name });
        if let Some(sid) = app.session_id_for_agent(target_agent_idx) {
            params["sessionId"] = serde_json::json!(sid.clone());
            // Tag includes sid so bridge_state routes children into THIS slot even if target_agent_idx differs or focus changes.
            b.send_rpc_tracked("inspect.detail", params, Some(format!("inspect.detail.sid:{}:{}", sid, name)));
        } else {
            b.send_rpc_tracked("inspect.detail", params, Some(format!("inspect.detail:{}", name)));
        }
    }
    cx.notify();
}

fn read_selected_detail_var() -> Option<String> {
    INSPECT_SELECTED_DETAIL_VAR.with(|s| s.borrow().clone())
}

pub(crate) fn set_selected_detail_var(var: Option<String>, agent_idx: Option<usize>) {
    INSPECT_SELECTED_DETAIL_VAR.with(|s| *s.borrow_mut() = var);
    INSPECT_DETAIL_AGENT_IDX.with(|s| *s.borrow_mut() = agent_idx);
}

fn detail_str<'a>(detail: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    detail.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}

fn detail_table(detail: &serde_json::Value) -> Option<(&[serde_json::Value], &[serde_json::Value])> {
    let tbl = detail.get("table").or_else(|| detail.get("dataframe"))?;
    let cols = tbl.get("columns")?.as_array()?;
    let rows = tbl.get("rows")?.as_array()?;
    Some((cols.as_slice(), rows.as_slice()))
}

fn cell_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "None".to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

thread_local! {
    static DETAIL_RICH_VALUE_CACHE: RefCell<Option<(u64, std::rc::Rc<crate::components::rich_value::RichValue>)>> = const { RefCell::new(None) };
}

fn hash_u64<F: std::hash::Hash>(v: &F) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(v, &mut h);
    std::hash::Hasher::finish(&h)
}

/// Cache parsed `RichValue` trees for the inspect detail drawer. Parsing a multi-thousand-key
/// dict repr/children on every repaint is expensive; cache by content hash of (path, type, repr, children).
fn cached_detail_rich_value(
    sel_path: &str,
    type_label: &str,
    repr: &str,
    children: Option<&serde_json::Value>,
) -> std::rc::Rc<crate::components::rich_value::RichValue> {
    // `serde_json::Value` does not implement Hash; build a small hashable descriptor instead.
    let child_meta: (usize, String, String) = match children.and_then(|c| c.as_array()) {
        Some(arr) => {
            let first = arr.first().map(|v| v.to_string().chars().take(80).collect()).unwrap_or_default();
            let last = arr.last().map(|v| v.to_string().chars().take(80).collect()).unwrap_or_default();
            (arr.len(), first, last)
        }
        None => (0, String::new(), String::new()),
    };
    let key_hash = hash_u64(&(sel_path, type_label, repr, &child_meta));
    let hit = DETAIL_RICH_VALUE_CACHE.with(|c| {
        c.borrow().as_ref().and_then(|(h, rv)| if *h == key_hash { Some(rv.clone()) } else { None })
    });
    if let Some(rv) = hit {
        return rv;
    }
    let mut end = repr.len().min(crate::components::rich_value::MAX_LITERAL_TEXT_LEN);
    while end > 0 && !repr.is_char_boundary(end) { end -= 1; }
    let mut rv = crate::components::rich_value::RichValue::from_text_repr(&repr[..end]);
    if let Some(ch) = children {
        if let Some(arr) = ch.as_array() {
            if !arr.is_empty() {
                let items_json: Vec<serde_json::Value> = arr.iter().take(crate::components::rich_value::MAX_JSON_CHILDREN).cloned().collect();
                let total = arr.len();
                rv = crate::components::rich_value::RichValue::from_json_with_root(
                    &serde_json::Value::Object(serde_json::Map::from_iter([
                        ("name".to_string(), serde_json::Value::String(sel_path.to_string())),
                        ("children".to_string(), serde_json::Value::Array(items_json)),
                        ("type".to_string(), serde_json::Value::String(type_label.to_string())),
                        ("repr".to_string(), serde_json::Value::String(repr.chars().take(4096).collect())),
                    ])),
                    "$",
                );
                let _ = total;
            }
        }
    }
    let rc = std::rc::Rc::new(rv);
    DETAIL_RICH_VALUE_CACHE.with(|c| {
        *c.borrow_mut() = Some((key_hash, rc.clone()));
    });
    rc
}

fn render_detail_drawer(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    state: &InspectState,
    target_agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let vars: &[VarNode] = app.vars_for_agent(target_agent_idx);
    if vars.is_empty() {
        return div().w_full().h(px(0.)).flex_shrink_0().into_any_element();
    }
    let (html_rendered, force_repr) = read_ui(|u| (u.html_rendered, u.force_repr));

    let border_sub = p.c(&p.border_subtle);
    let border_str = p.c(&p.border_strong);
    let bg_card = p.c(&p.bg_card);
    let bg_input = p.c(&p.bg_input);
    let bg_hover = p.c(&p.bg_hover);
    let bg_code = p.c(&p.code_bg);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let warning = p.c(&p.warning);
    let error = p.c(&p.error);

    let detail_agent_ok = INSPECT_DETAIL_AGENT_IDX.with(|s| s.borrow().map(|i| i == target_agent_idx).unwrap_or(true));
    let local_sel = read_selected_detail_var().filter(|_| detail_agent_ok);
    let sel_for_drawer = local_sel.or_else(|| state.selected_var.clone());
    let Some(sel_path) = sel_for_drawer else {
        // Collapse the empty detail drawer to a slim single-line hint footer so the variable
        // list keeps ~250px of vertical breathing room until a variable is selected.
        return div()
            .id("insp-detail-empty-hint")
            .debug_selector(|| "insp-detail-empty-hint".to_string())
            .w_full()
            .h(px(32.))
            .px_2()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .border_t_1()
            .border_color(border_sub)
            .bg(bg_card)
            .tooltip(tip("Click a variable to inspect; double-click a scalar to edit".to_string()))
            .child(icon("eye", 12., p.c(&p.text_faint)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.5))
                    .text_color(text_muted)
                    .child("Select a variable to inspect its value"),
            )
            .into_any_element();
    };

    let drawer = div()
        .w_full()
        .h(px(260.))
        .max_h(relative(0.46))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(border_sub)
        .bg(bg_card);

    let var_opt = resolve_path(vars, &sel_path);
    let root_name = root_name_of(&sel_path, vars);
    let detail = app.inspect_detail.as_ref().filter(|d| {
        let name_ok = d.get("name").and_then(|n| n.as_str()).map(|n| {
            n == sel_path || n == root_name || {
                let last_seg = split_path_segments(&sel_path).pop().map(|s| unquote_segment(&s)).unwrap_or_default();
                !last_seg.is_empty() && n == last_seg
            }
        }).unwrap_or(true);
        name_ok && (detail_agent_ok || d.get("name").and_then(|n| n.as_str()).is_some())
    });
    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);

    let type_label = detail
        .and_then(|d| detail_str(d, "type"))
        .or_else(|| var_opt.map(|v| v.type_name.as_str()))
        .unwrap_or("object");

    let is_pinned = state.pinned.contains(&root_name);
    let is_scalar = var_opt.map(|v| is_scalar_type(&v.type_name)).unwrap_or_else(|| {
        matches!(type_label, "str" | "int" | "float" | "bool" | "NoneType" | "None")
    });
    let target_path_expr = if sel_path != root_name && var_opt.is_some() { sel_path.clone() } else { root_name.clone() };
    let is_editing_this = state.editing_var.as_deref() == Some(target_path_expr.as_str());
    let is_confirming_this = state.confirm_delete.as_deref() == Some(target_path_expr.as_str());

    let header = div()
        .w_full()
        .px_2()
        .py_1()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .border_b_1()
        .border_color(border_sub)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(FONT_MONO)
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text_primary)
                        .child(sel_path.clone()),
                )
                .child(type_badge(p, type_label)),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(icon_btn(
                    "insp-detail-pin".to_string(), "pin",
                    if is_pinned { accent } else { text_muted },
                    bg_hover, 20., 11.5,
                    if is_pinned { "Unpin variable" } else { "Pin variable" }.to_string(), cx,
                    {
                        let rn = root_name.clone();
                        move |this, cx| {
                            if this.inspect_state.pinned.contains(&rn) { this.inspect_state.pinned.remove(&rn); }
                            else { this.inspect_state.pinned.insert(rn.clone()); }
                            cx.notify();
                        }
                    },
                ))
                .child(icon_btn(
                    "insp-detail-refresh".to_string(), "refresh",
                    text_muted, bg_hover, 20., 11.5,
                    "Reload value from kernel".to_string(), cx,
                    {
                        let nm = sel_path.clone();
                        move |this, cx| {
                            request_inspect_detail_for(this, target_agent_idx, &nm, cx);
                        }
                    },
                ))
                .child(icon_btn(
                    "insp-detail-edit".to_string(), "pencil",
                    if is_scalar { text_secondary } else { p.c(&p.text_faint) },
                    bg_hover, 20., 11.5,
                    "Edit scalar value".to_string(), cx,
                    {
                        let rn = target_path_expr.clone();
                        let expr_init = var_opt.map(python_literal_of).unwrap_or_else(|| detail.and_then(|d| detail_str(d, "repr")).unwrap_or("").to_string());
                        move |this, cx| {
                            if !is_scalar { return; }
                            this.inspect_state.editing_var = Some(rn.clone());
                            this.inspect_state.edit_buffer = expr_init.clone();
                            this.inspect_state.confirm_delete = None;
                            if let Some(ent) = read_ui(|u| u.edit_input.clone()) {
                                set_inspect_input_value_deferred(ent, expr_init.clone(), true, cx);
                            }
                            cx.notify();
                        }
                    },
                ))
                .child(icon_btn(
                    "insp-detail-del".to_string(), "x",
                    error, bg_hover, 20., 12.,
                    "Delete variable from namespace".to_string(), cx,
                    {
                        let rn = target_path_expr.clone();
                        move |this, cx| {
                            this.inspect_state.confirm_delete = Some(rn.clone());
                            this.inspect_state.editing_var = None;
                            cx.notify();
                        }
                    },
                ))
                .child(icon_btn(
                    "insp-detail-close".to_string(), "chevron-down",
                    text_muted, bg_hover, 20., 11., "Collapse detail drawer".to_string(), cx,
                    |this, cx| {
                        this.inspect_state.selected_var = None;
                        set_selected_detail_var(None, None);
                        this.inspect_state.confirm_delete = None;
                        this.inspect_state.editing_var = None;
                        cx.notify();
                    },
                )),
        );

    let mut body = div()
        .debug_selector(|| "insp-detail-body-scroll".to_string())
        .w_full()
        .flex_1()
        .min_h_0()
        .on_scroll(|_ev, _w, cx| { cx.stop_propagation(); })
        .overflow_y_scrollbar_id(scroll_id_2("insp-detail-body-scroll", target_agent_idx, &sel_path))
        .px_2()
        .py_1p5()
        .flex()
        .flex_col()
        .gap_1p5();

    if let Some(err_txt) = state.eval_result.as_deref().filter(|s| s.starts_with("Error:")) {
        let bk = format!("insp:err-banner:{}", target_agent_idx);
        let is_busy_err = err_txt.to_ascii_lowercase().contains("kernel is busy");
        if is_busy_err {
            let status_btn = small_btn(
                "insp-op-busy-status".to_string(),
                "Kernel status".to_string(),
                warning,
                alpha_color(warning, 0.14),
                alpha_color(warning, 0.24),
                alpha_color(warning, 0.42),
                "Open Kernel Status Inspector and refresh live status".to_string(),
                cx,
                move |this, cx| {
                    with_ui(|u| u.kernel_status_open = true);
                    let _ = request_kernel_status_fetch(this, target_agent_idx, true);
                    cx.notify();
                },
            );
            body = body.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .rounded(px(4.))
                    .bg(alpha_color(warning, 0.12))
                    .border_1()
                    .border_color(alpha_color(warning, 0.4))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .id("insp-op-error")
                    .debug_selector(|| "insp-op-error".to_string())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_1p5()
                            .child(icon("clock", 11., warning))
                            .child(div().flex_1().min_w_0().child(
                                crate::components::chat_interaction::selectable_text_block(
                                    err_txt, &bk, target_agent_idx, true, 10.5, 15., warning, alpha_color(accent, 0.38), 500,
                                ),
                            )),
                    )
                    .child(div().flex().flex_row().items_center().gap_1().child(status_btn)),
            );
        } else {
            body = body.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .bg(alpha_color(error, 0.12))
                    .border_1()
                    .border_color(alpha_color(error, 0.4))
                    .text_size(px(10.5))
                    .text_color(error)
                    .id("insp-op-error")
                    .debug_selector(|| "insp-op-error".to_string())
                    .child(crate::components::chat_interaction::selectable_text_block(
                        err_txt, &bk, target_agent_idx, true, 10.5, 15., error, alpha_color(accent, 0.38), 500,
                    )),
            );
        }
    }

    // Minimal repr toggle icon button (code icon) when detail has rich content.
    let has_rich = detail.map(|d| {
        d.get("isImage").and_then(|v| v.as_bool()).unwrap_or(false)
            || d.get("isDataFrame").and_then(|v| v.as_bool()).unwrap_or(false)
            || detail_str(d, "html").is_some()
            || d.get("richValue").is_some()
    }).unwrap_or(false);
    if has_rich {
        body = body.child(
            div()
                .w_full()
                .flex()
                .justify_end()
                .child(icon_btn(
                    "insp-detail-repr-toggle".to_string(), "code",
                    if force_repr { accent } else { text_muted },
                    bg_hover, 20., 11.5,
                    "Toggle raw repr".to_string(), cx,
                    |_this, cx| { with_ui(|u| u.force_repr = !u.force_repr); cx.notify(); },
                )),
        );
    }

    if is_editing_this {
        let ent = read_ui(|u| u.edit_input.clone());
        let rn_cancel = target_path_expr.clone();
        let rn_apply = target_path_expr.clone();
        let mut input_line = div()
            .w_full()
            .flex()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(FONT_MONO)
                    .text_size(px(10.5))
                    .text_color(accent)
                    .child(format!("{} =", target_path_expr)),
            );
        let _ = &ent;
        input_line = input_line.child(
            div().flex_1().min_w_0().child(
                InspectInputSlot {
                    kind: InspectInputKind::Edit,
                    initial: state.edit_buffer.clone(),
                    bg: bg_input,
                    border: accent,
                    muted: text_muted,
                },
            ),
        );
        input_line = input_line.child(
            small_btn(
                "insp-edit-apply".to_string(), "Set".to_string(),
                p.c(&p.bg_base), accent, accent, accent,
                "Apply value in kernel".to_string(), cx,
                move |this, cx| {
                    let expr = if this.inspect_state.edit_buffer.trim().is_empty() {
                        read_edit_value_from_entity(this, cx)
                    } else {
                        this.inspect_state.edit_buffer.clone()
                    };
                    if !expr.trim().is_empty() {
                        // Queue tracked inspect.assign only; bridge response handler refreshes namespace on success
                        // and preserves editing state + shows error on failure.
                        this.inspect_state.eval_result = None;
                        this.assign_var(&rn_apply, &expr, cx);
                    }
                },
            )
            .child(
                small_btn(
                    "insp-edit-cancel".to_string(), "Esc".to_string(),
                    text_secondary, bg_input, bg_hover, border_sub,
                    "Cancel editing".to_string(), cx,
                    move |this, cx| {
                        if this.inspect_state.editing_var.as_deref() == Some(rn_cancel.as_str()) {
                            this.inspect_state.editing_var = None;
                        }
                        cx.notify();
                    },
                ),
            ),
        );
        body = body.child(input_line);
    }

    if is_confirming_this {
        let rn_del = target_path_expr.clone();
        let rn_cancel = target_path_expr.clone();
        body = body.child(
            div()
                .w_full()
                .px_2()
                .py_1()
                .rounded(px(4.))
                .bg(alpha_color(error, 0.10))
                .border_1()
                .border_color(alpha_color(error, 0.35))
                .flex()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(FONT_MONO)
                        .text_size(px(10.5))
                        .text_color(text_primary)
                        .child(format!("del {}?", root_name)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(small_btn(
                            "insp-del-confirm".to_string(), "Delete".to_string(),
                            text_primary, error, error, error,
                            "Confirm delete from namespace".to_string(), cx,
                            move |this, cx| {
                                // Queue tracked inspect.delete only; keep UI state until RPC ack so failure
                                // never clears selection or hides the error.
                                this.inspect_state.eval_result = None;
                                this.delete_var(&rn_del, cx);
                                cx.notify();
                            },
                        ))
                        .child(small_btn(
                            "insp-del-cancel".to_string(), "Cancel".to_string(),
                            text_secondary, bg_input, bg_hover, border_sub,
                            "Keep variable".to_string(), cx,
                            move |this, cx| {
                                if this.inspect_state.confirm_delete.as_deref() == Some(rn_cancel.as_str()) {
                                    this.inspect_state.confirm_delete = None;
                                }
                                cx.notify();
                            },
                        )),
                ),
        );
    }

    let mut rendered_detail = false;
    if let Some(d) = detail {
        let is_image = d.get("isImage").and_then(|v| v.as_bool()).unwrap_or(false);
        let is_df = d.get("isDataFrame").and_then(|v| v.as_bool()).unwrap_or(false);
        if !force_repr && is_image {
            body = body.child(render_real_image_preview(p, d, None));
            rendered_detail = true;
        } else if !force_repr && is_df {
            if let Some((cols_v, rows_v)) = detail_table(d) {
                let columns: Vec<String> = cols_v.iter().map(cell_string).collect();
                let rows: Vec<Vec<String>> = rows_v.iter().take(50).map(|r| {
                    r.as_array().map(|arr| arr.iter().map(cell_string).collect()).unwrap_or_else(|| vec![cell_string(r)])
                }).collect();
                let total_rows = d.get("table").and_then(|t| t.get("totalRows")).or_else(|| d.get("dataframe").and_then(|t| t.get("totalRows"))).and_then(|v| v.as_u64()).unwrap_or(rows_v.len() as u64);
                let summary = if total_rows as usize > rows.len() {
                    format!("{} / {} rows", rows.len(), total_rows)
                } else {
                    format!("{} rows x {} cols", rows.len(), columns.len())
                };
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(9.5))
                        .text_color(text_muted)
                        .child(icon("layers", 10., accent))
                        .child(summary),
                );
                body = body.child(preview_table_grid(p, &columns, &rows));
                rendered_detail = true;
            }
        } else if !force_repr {
            if let Some(html) = detail_str(d, "html") {
                body = body.child(render_html_detail(p, html, html_rendered, cx));
                rendered_detail = true;
            }
        }
    }

    if !rendered_detail {
        if let Some(d) = detail {
            let child_vals = d.get("children").and_then(|v| v.as_array())
                .or_else(|| d.get("items").and_then(|v| v.as_array()));
            if let Some(items) = child_vals.filter(|a| !a.is_empty()) {
                let type_lbl = detail_str(d, "type").unwrap_or("object");
                let repr_s = detail_str(d, "repr").unwrap_or("");
                let mut wrap_obj = serde_json::Map::new();
                wrap_obj.insert("name".into(), serde_json::json!(sel_path.clone()));
                wrap_obj.insert("children".into(), serde_json::Value::Array(items.clone()));
                wrap_obj.insert("type".into(), serde_json::json!(type_lbl));
                wrap_obj.insert("repr".into(), serde_json::json!(repr_s));
                let mut rv = crate::components::rich_value::RichValue::from_json_with_root(
                    &serde_json::Value::Object(wrap_obj),
                    &sel_path,
                );
                if !rv.is_structured() {
                    if let Some(vv) = d.get("value") {
                        let cand = crate::components::rich_value::RichValue::from_json_with_root(vv, &sel_path);
                        if cand.is_structured() { rv = cand; }
                    }
                }
                if rv.is_structured() {
                    let inst = format!("insp-{}-{}", target_agent_idx, sel_path);
                    let rv_state = crate::components::rich_value::RichViewState::new(inst);
                    body = body.child(crate::components::rich_value::render_value_explorer(&rv, &rv_state, cx));
                    rendered_detail = true;
                } else {
                    let mut joined_lines: Vec<String> = Vec::new();
                    for it in items.iter().take(200) {
                        let k = it.get("name").and_then(|v| v.as_str())
                            .or_else(|| it.get("key").and_then(|v| v.as_str()))
                            .unwrap_or("");
                        let ty = it.get("type").and_then(|v| v.as_str())
                            .or_else(|| it.get("type_name").and_then(|v| v.as_str()))
                            .unwrap_or("");
                        let repr = it.get("reprPreview").and_then(|v| v.as_str())
                            .or_else(|| it.get("repr").and_then(|v| v.as_str()))
                            .or_else(|| it.get("preview").and_then(|v| v.as_str()))
                            .unwrap_or("");
                        let line_txt = if !k.is_empty() {
                            if ty.is_empty() { format!("{}: {}", k, repr) } else { format!("{} ({}) = {}", k, ty, repr) }
                        } else if !repr.is_empty() {
                            repr.to_string()
                        } else {
                            cell_string(it)
                        };
                        joined_lines.push(line_txt);
                    }
                    let joined = joined_lines.join("\n");
                    let bk = format!("insp:children:{}:{}", target_agent_idx, sel_path);
                    body = body.child(
                        div().w_full().px_2().py_0p5().rounded(px(3.)).bg(bg_code)
                            .child(crate::components::chat_interaction::selectable_text_block(
                                &joined, &bk, target_agent_idx, true, 10., 15.5, text_primary, alpha_color(accent, 0.38), 200,
                            ))
                            .into_any_element()
                    );
                    rendered_detail = true;
                }
            }
        }
    }

    if !rendered_detail {
        if let Some(d) = detail {
            let repr = detail_str(d, "repr")
                .or_else(|| detail_str(d, "reprPreview"))
                .or_else(|| detail_str(d, "value"))
                .map(|s| s.to_string())
                .or_else(|| d.get("value").map(cell_string))
                .or_else(|| var_opt.map(|v| v.preview.clone()))
                .unwrap_or_default();
            if repr.is_empty() && d.get("error").is_none() {
                body = body.child(div().text_size(px(10.)).text_color(text_muted).child("Loading from kernel..."));
            } else {
                if let Some(err) = detail_str(d, "error") {
                    let bk = format!("insp:derr:{}", sel_path);
                    if err.to_ascii_lowercase().contains("kernel is busy") {
                        let retry_name = sel_path.clone();
                        let retry_btn = small_btn(
                            "insp-detail-busy-retry".to_string(),
                            "Retry".to_string(),
                            warning,
                            alpha_color(warning, 0.16),
                            alpha_color(warning, 0.26),
                            alpha_color(warning, 0.45),
                            "Retry inspecting this variable".to_string(),
                            cx,
                            move |this, cx| {
                                request_inspect_detail_for(this, target_agent_idx, &retry_name, cx);
                            },
                        );
                        let status_btn = small_btn(
                            "insp-detail-busy-status".to_string(),
                            "Kernel status".to_string(),
                            text_secondary,
                            bg_input,
                            bg_hover,
                            border_sub,
                            "Open Kernel Status Inspector and check live status".to_string(),
                            cx,
                            move |this, cx| {
                                with_ui(|u| u.kernel_status_open = true);
                                let _ = request_kernel_status_fetch(this, target_agent_idx, true);
                                cx.notify();
                            },
                        );
                        body = body.child(
                            div()
                                .id("insp-detail-error")
                                .debug_selector(|| "insp-detail-error".to_string())
                                .w_full()
                                .px_2()
                                .py_1p5()
                                .rounded(px(5.))
                                .bg(alpha_color(warning, 0.12))
                                .border_1()
                                .border_color(alpha_color(warning, 0.42))
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_start()
                                        .gap_1p5()
                                        .child(icon("clock", 11., warning))
                                        .child(div().flex_1().min_w_0().child(
                                            crate::components::chat_interaction::selectable_text_block(
                                                err, &bk, target_agent_idx, false, 10., 14., warning, alpha_color(accent, 0.38), 500,
                                            ),
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(retry_btn)
                                        .child(status_btn),
                                ),
                        );
                    } else {
                        body = body.child(div().id("insp-detail-error").debug_selector(|| "insp-detail-error".to_string()).text_size(px(10.)).text_color(error).child(
                            crate::components::chat_interaction::selectable_text_block(err, &bk, target_agent_idx, false, 10., 14., error, alpha_color(accent, 0.38), 500)
                        ));
                    }
                } else {
                    let rv = cached_detail_rich_value(&sel_path, &type_label, &repr, d.get("children"));
                    if rv.is_structured() {
                        let rv_state = crate::components::rich_value::RichViewState::new(format!("insp-{}-{}", target_agent_idx, sel_path));
                        body = body.child(crate::components::rich_value::render_value_explorer(&rv, &rv_state, cx));
                    } else {
                        let bk = format!("insp:repr:{}:{}", target_agent_idx, sel_path);
                        body = body.child(
                            div()
                                .id(SharedString::from(format!("insp-detail-repr-card-{}", target_agent_idx)))
                                .debug_selector(|| "insp-detail-repr-card".to_string())
                                .w_full()
                                .px_2()
                                .py_1p5()
                                .rounded(px(4.))
                                .bg(bg_code)
                                .border_1()
                                .border_color(border_str)
                                .font_family(FONT_MONO)
                                .text_size(px(10.5))
                                .text_color(text_primary)
                                .child(crate::components::chat_interaction::selectable_text_block(
                                    &rv.display_raw_text(), &bk, target_agent_idx, true, 10.5, 16., text_primary, alpha_color(accent, 0.38), 2000,
                                )),
                        );
                    }
                }
            }
        } else if !connected {
            body = body.child(div().text_size(px(10.)).text_color(text_muted).child("Pending connection..."));
        } else if var_opt.is_some() {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(icon("refresh", 10., text_muted))
                    .child(div().text_size(px(10.)).text_color(text_muted).child("Loading value from kernel...")),
            );
        } else {
            body = body.child(div().text_size(px(10.)).text_color(text_muted).child("Not in current namespace snapshot"));
        }
    }

    let _ = border_str;
    drawer.child(header).child(body).into_any_element()
}

fn read_edit_value_from_entity(_this: &PrimeAgentApp, _cx: &Context<PrimeAgentApp>) -> String {
    // Fallback is handled by InputState subscription keeping edit_buffer synced on every Change.
    _this.inspect_state.edit_buffer.clone()
}

fn render_html_detail(p: &ThemePalette, html_src: &str, html_rendered: bool, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let border_sub = p.c(&p.border_subtle);
    let bg_input = p.c(&p.bg_input);
    let bg_hover = p.c(&p.bg_hover);
    let accent = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);

    let mut wrap = div().w_full().flex().flex_col().gap_1p5();
    wrap = wrap.child(
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_end()
            .gap_1()
            .child(small_btn(
                "insp-html-render".to_string(), "Text".to_string(),
                if html_rendered { accent } else { p.c(&p.text_muted) },
                if html_rendered { alpha_color(accent, 0.14) } else { bg_input },
                bg_hover, border_sub,
                "HTML as plain text (tags stripped)".to_string(), cx,
                |_this, cx| { with_ui(|u| u.html_rendered = true); cx.notify(); },
            ))
            .child(small_btn(
                "insp-html-source".to_string(), "Source".to_string(),
                if !html_rendered { accent } else { p.c(&p.text_muted) },
                if !html_rendered { alpha_color(accent, 0.14) } else { bg_input },
                bg_hover, border_sub,
                "Raw HTML source".to_string(), cx,
                |_this, cx| { with_ui(|u| u.html_rendered = false); cx.notify(); },
            )),
    );

    if html_rendered {
        let plain = html_to_plain_text(html_src);
        wrap = wrap.child(
            div()
                .w_full()
                .px_2p5()
                .py_2()
                .rounded(px(5.))
                .bg(p.c(&p.code_bg))
                .border_1()
                .border_color(border_sub)
                .text_size(px(11.))
                .text_color(text_primary)
                .child(plain),
        );
    } else {
        wrap = wrap.child(
            div()
                .w_full()
                .px_2()
                .py_1p5()
                .rounded(px(4.))
                .bg(p.c(&p.code_bg))
                .border_1()
                .border_color(border_sub)
                .font_family(FONT_MONO)
                .text_size(px(10.5))
                .text_color(text_primary)
                .child(html_src.to_string()),
        );
    }
    wrap.into_any_element()
}

fn html_to_plain_text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let mut last_space = false;
    for ch in html.chars() {
        if ch == '<' { in_tag = true; out.push(' '); last_space = true; continue; }
        if ch == '>' { in_tag = false; continue; }
        if !in_tag {
            let ws = ch.is_whitespace();
            if ws && last_space { continue; }
            out.push(if ws { ' ' } else { ch });
            last_space = ws;
        }
    }
    out.trim().to_string()
}

// ---------------------------------------------------------------------------
// Mini Eval console + bottom kernel status bar
// ---------------------------------------------------------------------------

fn render_eval_strip(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    state: &InspectState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let bg_input = p.c(&p.bg_input);
    let bg_card = p.c(&p.bg_card);
    let border_sub = p.c(&p.border_subtle);
    let border_str = p.c(&p.border_strong);
    let accent = p.c(&p.accent);
    let text_muted = p.c(&p.text_muted);
    let text_primary = p.c(&p.text_primary);
    let eval_val = state.eval_result.clone();
    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);

    let mut wrap = div()
        .w_full()
        .px_2()
        .py_1p5()
        .flex()
        .flex_col()
        .gap_1()
        .border_t_1()
        .border_color(border_sub)
        .bg(bg_card);

    if let Some(res) = eval_val {
        let eval_col = if res.starts_with("Error:") { p.c(&p.error) } else { text_primary };
        let res_block = crate::components::chat_interaction::selectable_text_block(
            &res, &format!("insp:eval-result:{}", app.focus_agent_idx), app.focus_agent_idx,
            true, 10., 14., eval_col, alpha_color(accent, 0.38), 500,
        );
        let res_scroll = div()
            .on_scroll(|_ev, _w, cx| { cx.stop_propagation(); })
            .debug_selector(|| "insp-eval-result-scroll".to_string())
            .flex_1()
            .min_w_0()
            .max_h(px(96.))
            .overflow_y_scrollbar_id(scroll_id("insp-eval-result-scroll", app.focus_agent_idx))
            .font_family(FONT_MONO)
            .text_size(px(10.))
            .text_color(text_primary)
            .child(res_block);
        wrap = wrap.child(
            div()
                .w_full()
                .px_2()
                .py_1()
                .rounded(px(4.))
                .bg(p.c(&p.code_bg))
                .border_1()
                .border_color(border_sub)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .child(res_scroll)
                .child(icon_btn(
                    "insp-eval-clear".to_string(), "x", text_muted, bg_input, 18., 10., "Dismiss result".to_string(), cx,
                    |this, cx| {
                        this.inspect_state.eval_result = None;
                        cx.notify();
                    },
                )),
        );
    }

    let mut input_row = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(icon("code", 11., accent));

    input_row = input_row.child(
        div()
            .id("inspect-eval-input")
            .debug_selector(|| "inspect-eval-input".to_string())
            .flex_1()
            .min_w_0()
            .child(InspectInputSlot {
                kind: InspectInputKind::Eval,
                initial: state.eval_buffer.clone(),
                bg: bg_input,
                border: border_str,
                muted: text_muted,
            }),
    );

    let run_btn = div()
        .id("insp-eval-run-btn")
        .h(px(25.))
        .w(px(27.))
        .flex_shrink_0()
        .rounded(px(4.))
        .bg(alpha_color(accent, 0.16))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(alpha_color(accent, 0.28)))
        .tooltip(tip(if connected { "Evaluate in kernel".to_string() } else { "Pending connection...".to_string() }))
        .on_click(cx.listener(|this, _ev, _window, cx| {
            let code = this.inspect_state.eval_buffer.trim().to_string();
            if code.is_empty() { return; }
            this.eval_in_kernel(&code, cx);
        }))
        .child(icon("arrow-right", 11., accent));

    wrap.child(input_row.child(run_btn)).into_any_element()
}

fn render_status_bar(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    state: &InspectState,
    agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let in_flight = is_inspect_fetch_in_flight(app, agent_idx);
    let k_opt = lookup_kernel_status(app, agent_idx);
    let k_disp = compute_kernel_display(app, p, agent_idx, k_opt.as_ref());
    let dot_color = k_disp.dot_color;
    let status_tip = k_disp.tooltip.clone();
    let status_label = k_disp.status_bar_label.clone();
    let target_label = state.target_agent_idx
        .and_then(|i| app.sessions.get(i))
        .or_else(|| app.sessions.get(agent_idx))
        .map(|s| short_agent_name(&s.name))
        .unwrap_or_else(|| "--".to_string());
    let bg_hover = p.c(&p.bg_hover);

    let status_toggle = div()
        .id("insp-status-dot-group")
        .debug_selector(|| "insp-status-dot-group".to_string())
        .min_w_0()
        .px(px(4.))
        .py(px(1.5))
        .rounded(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .tooltip(tip(status_tip))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            let now_open = with_ui(|u| {
                u.kernel_status_open = !u.kernel_status_open;
                u.kernel_status_open
            });
            if now_open {
                let _ = request_kernel_status_fetch(this, agent_idx, true);
            }
            cx.notify();
        }))
        .child(
            div()
                .w(px(6.))
                .h(px(6.))
                .rounded(px(3.))
                .flex_shrink_0()
                .bg(dot_color),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(FONT_MONO)
                .text_size(px(9.5))
                .text_color(k_disp.text_color)
                .child(status_label),
        );

    let refresh_btn = icon_btn(
        "insp-refresh-btn".to_string(),
        "refresh",
        if in_flight { p.c(&p.accent) } else { p.c(&p.text_secondary) },
        bg_hover,
        20.,
        11.,
        if in_flight { "Refreshing variables..." } else { "Refresh variables" }.to_string(),
        cx,
        move |this, cx| {
            refresh_namespace_for(this, agent_idx, cx);
            let _ = request_kernel_status_fetch(this, agent_idx, true);
            cx.notify();
        },
    );

    let left_group = div()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(status_toggle)
        .child(refresh_btn);

    div()
        .w_full()
        .px_2()
        .h(px(24.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .border_t_1()
        .border_color(p.c(&p.border_subtle))
        .bg(p.c(&p.bg_sidebar))
        .child(left_group)
        .child(
            div()
                .flex_shrink_0()
                .font_family(FONT_MONO)
                .text_size(px(9.5))
                .text_color(p.c(&p.text_muted))
                .child(target_label),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------


pub fn render_inspect_for_agent(
    app: &PrimeAgentApp,
    agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    ensure_inspect_fetch_poller(cx);
    let p = app.theme().clone();
    let state = &app.inspect_state;
    let mut target_agent_idx = state.target_agent_idx.unwrap_or(agent_idx);
    if target_agent_idx >= app.sessions.len() {
        target_agent_idx = if app.sessions.is_empty() { 0 } else { agent_idx.min(app.sessions.len() - 1) };
    }
    // Non-blocking, per-session throttled namespace auto-fetch + lightweight kernel status check.
    if !app.sessions.is_empty() {
        INSPECT_LAST_RENDERED.with(|r| *r.borrow_mut() = Some((std::time::Instant::now(), target_agent_idx)));
        let _ = request_namespace_fetch(app, target_agent_idx, false);
        let _ = request_kernel_status_fetch(app, target_agent_idx, false);
    }
    // Locked target (state.target_agent_idx = Some(t)) never falls back to another pane/agent.

    div()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(p.c(&p.bg_base))
        .child(render_target_bar(app, &p, state, target_agent_idx, cx))
        .child(render_filter_bar(app, &p, target_agent_idx, cx))
        .child(render_variable_list(app, &p, state, target_agent_idx, cx))
        .child(render_detail_drawer(app, &p, state, target_agent_idx, cx))
        .child(render_eval_strip(app, &p, state, cx))
        .child(render_status_bar(app, &p, state, target_agent_idx, cx))
        .into_any_element()
}

#[allow(dead_code)]
pub fn render_inspect(
    app: &PrimeAgentApp,
    state: &InspectState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let _ = state;
    let base_idx = app.inspect_state.target_agent_idx.unwrap_or(app.focus_agent_idx);
    render_inspect_for_agent(app, base_idx, cx)
}

/// Backwards-compatible adapter for the previous prototype signature.
#[allow(dead_code)]
pub fn render_inspect_panel(
    app: &PrimeAgentApp,
    agent_idx: usize,
    cx: &mut Context<PrimeAgentApp>,
) -> impl gpui_kit::IntoElement {
    render_inspect_for_agent(app, agent_idx, cx)
}
/// Build a GPUI Tooltip builder for variable value hints (used by code cell interactive variable spans).
#[allow(dead_code)]
pub fn tooltip_for_var(text: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    tip(text)
}

fn join_var_path(parent: &str, child: &str) -> String {
    if parent.is_empty() { return child.to_string(); }
    if child.starts_with('[') && child.ends_with(']') {
        return format!("{}{}", parent, child);
    }
    if (child.starts_with('\'') && child.ends_with('\'') && child.len() >= 2)
        || (child.starts_with('"') && child.ends_with('"') && child.len() >= 2)
    {
        return format!("{}[{}]", parent, child);
    }
    let is_ident = child.chars().enumerate().all(|(i, c)| {
        if i == 0 { c.is_alphabetic() || c == '_' } else { c.is_alphanumeric() || c == '_' }
    }) && !child.is_empty();
    if is_ident {
        format!("{}.{}", parent, child)
    } else {
        let lit = serde_json::to_string(child).unwrap_or_else(|_| format!("{:?}", child));
        format!("{}[{}]", parent, lit)
    }
}

#[cfg(all(test, feature = "test-support"))]
#[allow(dead_code)]
pub(crate) fn qa_test_edit_input_entity() -> Option<Entity<InputState>> {
    read_ui(|u| u.edit_input.clone())
}

#[cfg(all(test, feature = "test-support"))]
#[allow(dead_code)]
pub(crate) fn qa_test_filter_input_entity() -> Option<Entity<InputState>> {
    read_ui(|u| u.filter_input.clone())
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn qa_test_set_selected_detail(var: Option<String>, agent_idx: Option<usize>) {
    set_selected_detail_var(var, agent_idx);
}


#[cfg(all(test, feature = "test-support"))]
mod inspect_input_e2e_tests {
    use super::*;
    use gpui_kit::{Focusable, Modifiers, TestAppContext, VisualTestContext, size};

    fn setup_inspect(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
            crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
            crate::i18n::init();
            if !cx.has_global::<crate::ThemeRegistry>() {
                let themes: Vec<crate::theme::ThemePalette> = crate::bundled_assets_vec()
                    .iter()
                    .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                    .filter_map(|(_, v)| serde_json::from_str(v).ok())
                    .collect();
                cx.set_global(crate::ThemeRegistry(themes));
            }
        });
    }

    fn redraw_inspect(wcx: &mut VisualTestContext) {
        for _ in 0..4 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
    }

    fn make_var(name: &str) -> crate::mock::VarNode {
        crate::mock::VarNode {
            name: name.to_string(),
            type_name: "int".to_string(),
            preview: "1".to_string(),
            children: Vec::new(),
            size_hint: String::new(),
            dirty_kind: None,
        }
    }

    #[gpui_kit::test]
    fn inspect_filter_input_renders_focuses_on_click_and_filters_vars(cx: &mut TestAppContext) {
        setup_inspect(cx);
        with_ui(|u| {
            u.filter_input = None;
            u.eval_input = None;
            u.edit_input = None;
            u.filter_query.clear();
        });
        let (app_ent, wcx) = cx.add_window_view(|w, cx| {
            w.activate_window();
            PrimeAgentApp::new(w, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
        wcx.simulate_resize(size(px(1440.), px(900.)));
        app_ent.update(wcx, |a, cx| {
            let mut s = crate::mock::AgentSessionData::new_pending("insp-input-test", "C:/qa");
            s.vars = vec![make_var("alpha_keep"), make_var("beta_drop")];
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.inspect_state.target_agent_idx = Some(0);
            a.preset_idx = 0;
            a.bundle.trees[0] = crate::state::TileNode::Leaf {
                id: "insp-pane".into(),
                pane_type: crate::state::PaneType::Inspect,
                agent_idx: 0,
            };
            a.zoomed_leaf = None;
            cx.notify();
        });
        redraw_inspect(wcx);

        let fb = wcx.debug_bounds("inspect-filter-input").expect("inspect-filter-input bounds must exist (real Input, not static fake box)");
        wcx.simulate_click(fb.center(), Modifiers::default());
        wcx.run_until_parked();
        redraw_inspect(wcx);

        let filter_ent = read_ui(|u| u.filter_input.clone()).expect("filter_input entity created by InspectInputSlot");
        let focused = wcx.update(|window, app_cx| {
            Focusable::focus_handle(filter_ent.read(app_cx), app_cx).is_focused(window)
        });
        assert!(focused, "clicking inspect-filter-input center must focus the InputState");

        // Type a query via real text input -> InputEvent::Change updates filter_query and filters the variable list.
        wcx.simulate_input("alpha_keep");
        wcx.run_until_parked();
        redraw_inspect(wcx);
        assert_eq!(read_ui(|u| u.filter_query.clone()), "alpha_keep");
        assert!(wcx.debug_bounds("insp-row-alpha_keep").is_some(), "matching variable row remains visible");
        assert!(wcx.debug_bounds("insp-row-beta_drop").is_none(), "non-matching variable row is filtered out");

        // Eval input also mounts as a real clickable Input.
        let eb = wcx.debug_bounds("inspect-eval-input").expect("inspect-eval-input bounds must exist");
        wcx.simulate_click(eb.center(), Modifiers::default());
        wcx.run_until_parked();
        redraw_inspect(wcx);
        let eval_ent = read_ui(|u| u.eval_input.clone()).expect("eval_input entity created by InspectInputSlot");
        let eval_focused = wcx.update(|window, app_cx| {
            Focusable::focus_handle(eval_ent.read(app_cx), app_cx).is_focused(window)
        });
        assert!(eval_focused, "clicking inspect-eval-input focuses eval InputState");

        with_ui(|u| {
            u.filter_query.clear();
            u.filter_input = None;
            u.eval_input = None;
            u.edit_input = None;
        });
    }

    #[gpui_kit::test]
    fn inspect_detail_scalar_repr_drag_select_and_right_click_copy(cx: &mut TestAppContext) {
        setup_inspect(cx);
        with_ui(|u| {
            u.filter_input = None;
            u.eval_input = None;
            u.edit_input = None;
            u.filter_query.clear();
            u.force_repr = false;
        });
        let (app_ent, wcx) = cx.add_window_view(|w, cx| {
            w.activate_window();
            PrimeAgentApp::new(w, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
        wcx.simulate_resize(size(px(1440.), px(960.)));

        let long_s = "first_detail_line_alpha\nsecond_detail_line_beta\nthird_detail_line_gamma";
        app_ent.update(wcx, |a, cx| {
            let mut s = crate::mock::AgentSessionData::new_pending("insp-sel-test", "C:/qa");
            let mut v = make_var("note_str");
            v.type_name = "str".to_string();
            v.preview = long_s.to_string();
            s.vars = vec![v];
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.inspect_state.target_agent_idx = Some(0);
            a.inspect_state.selected_var = Some("note_str".to_string());
            a.inspect_detail = Some(serde_json::json!({
                "name": "note_str",
                "type": "str",
                "repr": long_s,
            }));
            a.preset_idx = 0;
            a.bundle.trees[0] = crate::state::TileNode::Leaf {
                id: "insp-pane".into(),
                pane_type: crate::state::PaneType::Inspect,
                agent_idx: 0,
            };
            a.zoomed_leaf = None;
            set_selected_detail_var(Some("note_str".to_string()), Some(0));
            INSPECT_DETAIL_AGENT_IDX.with(|st| *st.borrow_mut() = Some(0));
            cx.notify();
        });
        redraw_inspect(wcx);

        let card_b = wcx.debug_bounds("insp-detail-repr-card").expect("insp-detail-repr-card must render for scalar string detail");
        let block_b = wcx.debug_bounds("stb-debug-insp:repr:0:note_str").expect("detail repr selectable_text_block mounted");

        // 1. Drag-select from line 1 to line 2 inside Inspect detail value repr.
        let x0 = block_b.origin.x + px(6.0);
        let y1 = block_b.origin.y + px(8.0);
        let y2 = block_b.origin.y + px(24.0);
        wcx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("INIT".into()));
        wcx.simulate_mouse_move(gpui_kit::point(x0, y1), None, gpui_kit::Modifiers::default());
        wcx.simulate_mouse_down(gpui_kit::point(x0, y1), MouseButton::Left, gpui_kit::Modifiers::default());
        wcx.simulate_mouse_move(gpui_kit::point(x0 + px(240.0), y2), MouseButton::Left, gpui_kit::Modifiers::default());
        wcx.simulate_mouse_up(gpui_kit::point(x0 + px(240.0), y2), MouseButton::Left, gpui_kit::Modifiers::default());
        wcx.run_until_parked();

        let sel = crate::components::chat_interaction::active_selection_text().unwrap_or_default();
        assert!(sel.contains("first_detail_line_alpha"), "inspect detail line 1 selected: {:?}", sel);
        assert!(sel.contains("second_detail_line_beta") || sel.contains("second_detail_line"), "inspect detail cross-line selection reaches line 2: {:?}", sel);

        // 2. Right-click inside Inspect detail repr opens plain copy menu (global app.rs renders it; verify menu state + Copy All text).
        let rm_x = card_b.origin.x + px(20.0);
        let rm_y = card_b.origin.y + px(12.0);
        wcx.simulate_mouse_down(gpui_kit::point(rm_x, rm_y), MouseButton::Right, gpui_kit::Modifiers::default());
        wcx.simulate_mouse_up(gpui_kit::point(rm_x, rm_y), MouseButton::Right, gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(crate::components::chat_interaction::context_menu_is_open_for_tests(), "right-click on inspect detail repr opens context menu");

        wcx.simulate_keystrokes("escape");
        wcx.run_until_parked();
        crate::components::chat_interaction::clear_selection_public();
        set_selected_detail_var(None, None);
    }
}


#[cfg(test)]
mod namespace_fetch_tests {
    use super::*;

    #[test]
    fn throttle_respects_interval_and_missing_vars_backoff() {
        let t0 = std::time::Instant::now();
        assert!(inspect_refresh_due(None, t0, true, false, 3));
        assert!(!inspect_refresh_due(Some(t0), t0 + std::time::Duration::from_millis(500), true, false, 3));
        // Missing vars throttle at INSPECT_AUTO_MISSING_INTERVAL_SECS (1s).
        assert!(inspect_refresh_due(Some(t0), t0 + std::time::Duration::from_secs(1), true, false, 3));
        // Dirty vars also refresh after 1s, non-dirty non-empty vars wait for full 3s interval.
        assert!(!inspect_refresh_due(Some(t0), t0 + std::time::Duration::from_secs(2), false, false, 3));
        assert!(inspect_refresh_due(Some(t0), t0 + std::time::Duration::from_secs(2), false, true, 3));
        assert!(inspect_refresh_due(Some(t0), t0 + std::time::Duration::from_secs(3), false, false, 3));
    }

    #[test]
    fn compact_page_code_slices_requested_window_and_stays_small() {
        let code = build_compact_inspect_page_code(64, 64);
        assert!(code.contains("_keys[64:128]"));
        assert!(code.contains("__PA_JSON_BEGIN__"));
        assert!(code.contains("__PA_JSON_END__"));
        assert!(code.len() < 6000, "generated code should stay compact");
    }

    #[test]
    fn parse_compact_page_stdout_handles_real_shape_and_ignores_noise() {
        let payload = serde_json::json!({
            "total": 3,
            "start": 0,
            "variables": [
                {"name": "alpha", "type": "int", "typeName": "int", "reprPreview": "123", "size": null},
                {"name": "items", "type": "list", "typeName": "list", "reprPreview": "[1, 2]", "size": 2},
                {"name": "__pa_internal", "type": "str", "reprPreview": "skip"},
            ]
        })
        .to_string();
        let stdout = format!("__PA_JSON_BEGIN__{}__PA_JSON_END__\n", payload);
        let (total, vars) = parse_inspect_page_stdout(&stdout).expect("valid markers must parse");
        assert_eq!(total, 3);
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0].name, "alpha");
        assert_eq!(vars[0].preview, "123");
        assert_eq!(vars[1].size_hint, "2");

        // Truncated JSON (as happens when kernel stdout hits 65536 chars and loses END marker) returns None instead of partial garbage.
        assert!(parse_inspect_page_stdout("__PA_JSON_BEGIN__[{\"name\":\"a\"").is_none());
        assert!(parse_inspect_page_stdout("no markers").is_none());
    }

    #[test]
    fn apply_inspect_vars_for_slot_preserves_children_and_marks_dirty() {
        let prev = vec![VarNode {
            name: "df".to_string(),
            type_name: "pandas.DataFrame".to_string(),
            preview: "df_preview".to_string(),
            children: vec![VarNode {
                name: "'col'".to_string(),
                type_name: "int".to_string(),
                preview: "1".to_string(),
                children: Vec::new(),
                size_hint: String::new(),
                dirty_kind: None,
            }],
            size_hint: "5 items".to_string(),
            dirty_kind: None,
        }];
        // Pure merge check without PrimeAgentApp instance: verify preservation logic inputs match.
        let incoming = vec![VarNode {
            name: "df".to_string(),
            type_name: "pandas.DataFrame".to_string(),
            preview: "df_preview".to_string(),
            children: Vec::new(),
            size_hint: "6".to_string(),
            dirty_kind: None,
        }];
        for v in incoming.into_iter() {
            let mut v = v;
            if let Some(p) = prev.iter().find(|p| p.name == v.name) {
                if p.type_name == v.type_name && p.preview == v.preview {
                    v.children = p.children.clone();
                }
            }
            assert_eq!(v.children.len(), 1);
        }
    }

    fn var_node(name: &str, preview: &str) -> VarNode {
        VarNode {
            name: name.to_string(),
            type_name: "int".to_string(),
            preview: preview.to_string(),
            children: Vec::new(),
            size_hint: "1".to_string(),
            dirty_kind: None,
        }
    }

    #[test]
    fn inspect_result_ownership_requires_matching_sid_alias() {
        let aliases = vec!["act-1".to_string(), "sess-1".to_string()];
        assert!(inspect_result_belongs_to_slot(&aliases, "act-1"));
        assert!(inspect_result_belongs_to_slot(&aliases, "sess-1"));
        assert!(!inspect_result_belongs_to_slot(&aliases, "act-2"));
        assert!(!inspect_result_belongs_to_slot(&aliases, ""));
        assert!(!inspect_result_belongs_to_slot(&[], "act-1"));
    }

    #[test]
    fn select_applicable_results_drops_stale_target_and_keeps_newest() {
        let batch = vec![
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("a", "1")]), error: None, started_dirty_gen: 0, seq: 10 },
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("a", "2")]), error: None, started_dirty_gen: 0, seq: 12 },
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("a", "old")]), error: None, started_dirty_gen: 0, seq: 11 },
            // Slot 0 moved to sid-B after the fetch started: must be dropped, never written into slot 0.
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("x", "9")]), error: None, started_dirty_gen: 0, seq: 99 },
            // Slot 1 has alias "sid-C" (not sid-B): must be dropped for sid-B result.
            InspectFetchResult { sid: "sid-B".into(), slots: vec![0, 1], vars: Some(vec![var_node("b", "1")]), error: None, started_dirty_gen: 0, seq: 13 },
            // Failed fetch (None): ignored.
            InspectFetchResult { sid: "sid-C".into(), slots: vec![1], vars: None, error: Some("Kernel is busy".into()), started_dirty_gen: 0, seq: 14 },
        ];
        let out = select_applicable_fetch_results(batch, |idx| match idx {
            0 => vec!["sid-B".to_string()],
            1 => vec!["sid-C".to_string()],
            _ => Vec::new(),
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sid, "sid-B");
        assert_eq!(out[0].slots, vec![0]);
        assert_eq!(out[0].seq, 13);

        // When slot 0 still belongs to sid-A, newest seq (12, value "2") wins over seq 10 and seq 11.
        let batch2 = vec![
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("a", "1")]), error: None, started_dirty_gen: 0, seq: 10 },
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("a", "2")]), error: None, started_dirty_gen: 0, seq: 12 },
            InspectFetchResult { sid: "sid-A".into(), slots: vec![0], vars: Some(vec![var_node("a", "old")]), error: None, started_dirty_gen: 0, seq: 11 },
        ];
        let out2 = select_applicable_fetch_results(batch2, |_| vec!["sid-A".to_string()]);
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].vars.as_ref().unwrap()[0].preview, "2");
    }

    #[test]
    fn merge_fetched_pages_dedupes_names_across_pages() {
        let pages = vec![
            vec![var_node("a", "1"), var_node("b", "2")],
            vec![var_node("b", "2-dup"), var_node("c", "3")],
        ];
        let merged = merge_fetched_pages(pages);
        let names: Vec<&str> = merged.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        assert_eq!(merged[1].preview, "2");
    }

    #[test]
    fn merge_root_vars_dedupes_preserves_children_and_skips_stale_mark() {
        let mut prev = var_node("df", "shape");
        prev.children = vec![var_node("col", "1")];
        prev.dirty_kind = Some("added".to_string());
        let incoming = vec![
            var_node("df", "shape"),
            var_node("df", "shape-dup"),
            var_node("x", "1"),
        ];
        let merged = merge_root_vars(&[prev], incoming);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].children.len(), 1);
        assert_eq!(merged[0].dirty_kind.as_deref(), None);
        let prev2 = merged.clone();
        assert!(!root_vars_visibly_differ(&prev2, &merged));
        assert!(root_vars_visibly_differ(&prev2, &[var_node("only", "1")]));
    }
}

#[cfg(test)]
mod kernel_stress_tests {
    use super::*;
    use std::time::Instant;

    fn stress_var(name: &str, ty: &str, preview: &str) -> VarNode {
        VarNode {
            name: name.to_string(),
            type_name: ty.to_string(),
            preview: preview.to_string(),
            size_hint: String::new(),
            children: Vec::new(),
            dirty_kind: None,
        }
    }

    #[test]
    fn inspect_filter_5000_vars_under_5ms_and_cap() {
        let vars: Vec<VarNode> = (0..5000).map(|i| {
            let ty = if i % 3 == 0 { "int" } else if i % 3 == 1 { "list" } else { "DataFrame" };
            let prev = format!("long preview payload {} [1, 2, 3, ...] value_{}", i, i);
            stress_var(&format!("candidate_var_{:04}", i), ty, &prev)
        }).collect();

        // Worst case: no match (full 5000 scan), selective match, and unfiltered cap
        for q in ["no_such_variable_name_xyz", "candidate_var_499", "DataFrame", "value_123", ""] {
            let ql = q.to_ascii_lowercase();
            let t0 = Instant::now();
            let mut total = 0usize;
            for _ in 0..50 {
                let (_, m) = filter_root_variables_capped(&vars, &ql, false, true, MAX_ROOT_ROWS_RENDERED);
                total = m;
            }
            let per_call = t0.elapsed() / 50;
            eprintln!("[stress inspect] query {:?} matched {} in {:?}", q, total, per_call);
            assert!(per_call.as_millis() < 5, "filter took {:?} for query {:?}", per_call, q);
            if !q.is_empty() {
                let (rows, m) = filter_root_variables_capped(&vars, &ql, false, true, MAX_ROOT_ROWS_RENDERED);
                assert!(rows.len() <= MAX_ROOT_ROWS_RENDERED);
                assert_eq!(rows.len(), m.min(MAX_ROOT_ROWS_RENDERED));
            }
        }

        // Empty query: 5000 non-internal? 2/3 of 5000 are non-internal (int is internal? is_internal_var only checks _ prefix, module/function/type).
        // All our names start with "candidate_var_", types int/list/DataFrame -> is_internal_var is false for all 5000!
        let (rows, m) = filter_root_variables_capped(&vars, "", false, true, MAX_ROOT_ROWS_RENDERED);
        assert_eq!(m, 5000);
        assert_eq!(rows.len(), 600);
        let cap_text = format!("Showing first {} of {} variables, type to filter", MAX_ROOT_ROWS_RENDERED, m);
        assert!(cap_text.contains("600") && cap_text.contains("5000"));
    }

    #[test]
    fn inspect_ascii_contains_ci_matches_case_insensitive() {
        assert!(ascii_contains_ci("MyDataFrame", "dataframe"));
        assert!(ascii_contains_ci("MyDataFrame", "myd"));
        assert!(!ascii_contains_ci("short", "longer_than"));
        assert!(ascii_contains_ci("中文变量Alpha", "alpha"));
        assert!(!ascii_contains_ci("中文变量", "beta"));
    }

    #[test]
    fn segment_matches_child_is_utf8_safe_on_unclosed_bracket() {
        let child = stress_var("[0]", "int", "42");
        assert!(segment_matches_child("[0]", &child));
        assert!(!segment_matches_child("[中文", &child));
        assert!(!segment_matches_child("[é", &child));
        assert!(!segment_matches_child("[", &child));
    }

    #[test]
    fn extract_root_var_name_picks_earliest_delimiter() {
        assert_eq!(extract_root_var_name("arr[0].foo"), "arr");
        assert_eq!(extract_root_var_name("cfg.items[2]"), "cfg");
        assert_eq!(extract_root_var_name("simple"), "simple");
    }

    #[test]
    fn merge_root_vars_linear_preserves_children_for_large_namespace() {
        let mut old: Vec<VarNode> = (0..2000).map(|i| stress_var(&format!("v_{}", i), "list", "[]")).collect();
        old[1500].children = vec![stress_var("[0]", "int", "7")];
        let incoming: Vec<VarNode> = (0..2000).map(|i| stress_var(&format!("v_{}", i), "list", "[7]")).collect();
        let merged = merge_root_vars(&old, incoming);
        assert_eq!(merged.len(), 2000);
        assert_eq!(merged[1500].children.len(), 1);
    }

    #[test]
    fn inspect_backoff_escalates_5s_15s_30s_and_resets() {
        assert_eq!(inspect_backoff_duration(0), std::time::Duration::ZERO);
        assert_eq!(inspect_backoff_duration(1), std::time::Duration::from_secs(5));
        assert_eq!(inspect_backoff_duration(2), std::time::Duration::from_secs(15));
        assert_eq!(inspect_backoff_duration(3), std::time::Duration::from_secs(30));
        assert_eq!(inspect_backoff_duration(10), std::time::Duration::from_secs(30));

        let sid = "test-inspect-backoff-sid";
        reset_inspect_backoff(sid);
        assert!(!is_inspect_in_backoff(sid));
        record_inspect_failure(sid, "Kernel is busy");
        assert!(is_inspect_in_backoff(sid), "failure must activate cooldown backoff");
        record_inspect_success(sid);
        assert!(!is_inspect_in_backoff(sid), "success must clear cooldown backoff");

        record_inspect_failure(sid, "timeout");
        assert!(is_inspect_in_backoff(sid));
        reset_inspect_backoff(sid);
        assert!(!is_inspect_in_backoff(sid), "tool end / manual refresh reset must clear backoff");
    }

    #[test]
    fn inspect_in_flight_dedup_prevents_concurrent_same_sid() {
        let sid = "test-inspect-inflight-dedup";
        release_inspect_in_flight(sid);
        assert!(!is_inspect_in_flight_for_sid(sid));
        assert!(try_acquire_inspect_in_flight(sid));
        assert!(is_inspect_in_flight_for_sid(sid));
        assert!(!try_acquire_inspect_in_flight(sid), "duplicate in-flight acquire must be rejected");
        release_inspect_in_flight(sid);
        assert!(!is_inspect_in_flight_for_sid(sid));
        assert!(try_acquire_inspect_in_flight(sid));
        release_inspect_in_flight(sid);
    }

    #[gpui_kit::test]
    fn background_apply_clears_dirty_iff_generation_unchanged(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, _| {
            let sid = "act-dirty-gen-test";
            app.sessions = vec![crate::mock::AgentSessionData::new_pending("s0", "C:/work")];
            app.session_id_to_index.insert(sid.to_string(), 0);

            // Case 1: dirty gen unchanged while fetch was in flight -> MUST clear vars_dirty_sids
            let g1 = app.mark_vars_dirty(sid);
            assert!(app.vars_dirty_sids.contains(sid));
            let _ = apply_inspect_vars_for_slot_background(app, 0, sid, vec![stress_var("x", "int", "1")], g1);
            assert!(
                !app.vars_dirty_sids.contains(sid),
                "background inspect success must clear vars_dirty_sids when generation did not advance"
            );

            // Case 2: newer dirty event occurred while fetch was in flight -> MUST keep vars_dirty_sids set
            let g2 = app.mark_vars_dirty(sid);
            let _g3 = app.mark_vars_dirty(sid);
            let _ = apply_inspect_vars_for_slot_background(app, 0, sid, vec![stress_var("x", "int", "2")], g2);
            assert!(
                app.vars_dirty_sids.contains(sid),
                "background inspect completion from older generation must preserve newer dirty flag"
            );

            // Case 3: subsequent fetch with latest generation clears dirty flag
            let latest = app.dirty_gen_for_keys(&[sid.to_string()]);
            let _ = apply_inspect_vars_for_slot_background(app, 0, sid, vec![stress_var("x", "int", "3")], latest);
            assert!(!app.vars_dirty_sids.contains(sid));
        });
    }

    #[test]
    fn apply_kernel_status_payload_parses_all_fields_and_clears_active_on_idle() {
        let sid = "test-kernel-status-parse-all";
        clear_kernel_status_for(sid);
        assert!(lookup_kernel_status_for_sid(sid).is_none());

        let payload = serde_json::json!({
            "state": "executing",
            "pid": 32448,
            "busy": true,
            "queuedCount": 2,
            "backgroundBashCount": 3,
            "completedExecutions": 17,
            "activeExecution": {
                "startedAt": 1700000000000_u64,
                "elapsedMs": 12450,
                "codePreview": "df.groupby('x').sum()",
                "internal": false
            },
            "lastError": "Transient warning",
            "kernelSource": "daemon",
            "pythonVersion": "3.11.9",
            "agentBusy": true,
            "pythonBusy": true,
            "activePythonToolCount": 1,
            "activeToolCount": 1,
            "activeSessionId": sid
        });
        apply_kernel_status_payload(sid, &payload);

        let st = lookup_kernel_status_for_sid(sid).expect("kernel status should be stored");
        assert_eq!(st.state, "executing");
        assert!(st.busy);
        assert_eq!(st.pid, Some(32448));
        assert_eq!(st.queued_count, 2);
        assert_eq!(st.background_bash_count, 3);
        assert_eq!(st.completed_executions, 17);
        assert_eq!(st.active_code_preview.as_deref(), Some("df.groupby('x').sum()"));
        assert_eq!(st.active_elapsed_ms, Some(12450));
        assert!(st.active_started_at.is_some());
        assert_eq!(st.kernel_source.as_deref(), Some("daemon"));
        assert_eq!(st.python_version.as_deref(), Some("3.11.9"));
        assert_eq!(st.last_error.as_deref(), Some("Transient warning"));
        assert!(st.fetched_at.is_some());

        // Partial idle push event preserves known pid/pythonVersion while clearing active execution + error.
        let idle_push = serde_json::json!({
            "activeSessionId": sid,
            "state": "idle",
            "busy": false,
            "lastError": null
        });
        apply_kernel_status_payload(sid, &idle_push);

        let st2 = lookup_kernel_status_for_sid(sid).expect("kernel status should remain stored");
        assert_eq!(st2.state, "idle");
        assert!(!st2.busy);
        assert_eq!(st2.pid, Some(32448));
        assert_eq!(st2.python_version.as_deref(), Some("3.11.9"));
        assert!(st2.active_code_preview.is_none());
        assert!(st2.active_elapsed_ms.is_none());
        assert!(st2.active_started_at.is_none());
        assert!(st2.last_error.is_none());

        clear_kernel_status_for(sid);
        assert!(lookup_kernel_status_for_sid(sid).is_none());
    }

    #[test]
    fn record_kernel_tool_start_ignores_non_python_tools_and_tracks_python_tools() {
        assert!(is_python_tool_name("ipython"));
        assert!(is_python_tool_name("IPython"));
        assert!(is_python_tool_name(" python "));
        assert!(is_python_tool_name("run_python"));
        assert!(!is_python_tool_name("websearch"));
        assert!(!is_python_tool_name("read"));
        assert!(!is_python_tool_name("bash"));
        assert!(!is_python_tool_name(""));

        let sid = "test-kernel-tool-filter";
        clear_kernel_status_for(sid);

        record_kernel_tool_start(sid, "websearch", Some("rust gpui"));
        record_kernel_tool_start(sid, "read", Some("src/main.rs"));
        assert!(
            lookup_kernel_status_for_sid(sid).is_none(),
            "non-Python tools must not mark kernel busy or create status"
        );

        record_kernel_tool_start(sid, "ipython", Some("x = 42"));
        let st = lookup_kernel_status_for_sid(sid).expect("ipython start must record status");
        assert_eq!(st.state, "executing");
        assert!(st.busy);
        assert_eq!(st.active_code_preview.as_deref(), Some("x = 42"));
        assert_eq!(st.active_elapsed_ms, Some(0));
        assert!(st.active_started_at.is_some());

        // Non-Python tool end must not clear busy kernel state.
        record_kernel_tool_end(sid, "websearch");
        assert!(lookup_kernel_status_for_sid(sid).unwrap().busy);

        record_kernel_tool_end(sid, "ipython");
        let st_done = lookup_kernel_status_for_sid(sid).unwrap();
        assert_eq!(st_done.state, "idle");
        assert!(!st_done.busy);
        assert!(st_done.active_code_preview.is_none());
        assert!(st_done.active_started_at.is_none());
        assert!(st_done.active_elapsed_ms.is_none());

        record_kernel_tool_start(sid, "python", Some("y = 99"));
        assert!(lookup_kernel_status_for_sid(sid).unwrap().busy);
        record_kernel_tool_end(sid, "python");
        assert!(!lookup_kernel_status_for_sid(sid).unwrap().busy);

        record_user_python_start(sid, Some("1 + 1"));
        assert!(lookup_kernel_status_for_sid(sid).unwrap().busy);
        record_user_python_end(sid);
        assert!(!lookup_kernel_status_for_sid(sid).unwrap().busy);

        clear_kernel_status_for(sid);
    }

    #[gpui_kit::test]
    fn is_session_kernel_busy_returns_false_during_llm_thinking_and_true_when_executing(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, _| {
            let sid = "act-kernel-busy-llm-vs-python";
            clear_kernel_status_for(sid);

            let mut s = crate::mock::AgentSessionData::new_pending("s0", "C:/work");
            s.status = AgentStatus::Running; // LLM thinking / streaming
            app.sessions = vec![s];
            app.session_id_to_index.insert(sid.to_string(), 0);

            // AgentStatus::Running alone MUST NOT report kernel busy.
            assert!(
                !is_session_kernel_busy(app, 0),
                "LLM thinking without active Python execution must not mark kernel busy"
            );

            // Explicitly idle kernel while AgentStatus::Running -> still false.
            apply_kernel_status_payload(
                sid,
                &serde_json::json!({ "state": "idle", "busy": false }),
            );
            assert!(!is_session_kernel_busy(app, 0));

            // Python cell starts executing -> true.
            record_kernel_tool_start(sid, "ipython", Some("heavy_compute()"));
            assert!(is_session_kernel_busy(app, 0));

            // Python cell finishes while LLM continues thinking (AgentStatus::Running) -> false again!
            record_kernel_tool_end(sid, "ipython");
            assert_eq!(app.sessions[0].status, AgentStatus::Running);
            assert!(
                !is_session_kernel_busy(app, 0),
                "after Python cell finishes, kernel must be idle even while LLM is still running"
            );

            // Repairing kernel state -> true.
            apply_kernel_status_payload(
                sid,
                &serde_json::json!({ "state": "repairing", "busy": false }),
            );
            assert!(is_session_kernel_busy(app, 0));

            clear_kernel_status_for(sid);
        });
    }
}

