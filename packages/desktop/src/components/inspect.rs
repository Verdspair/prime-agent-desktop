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
use std::collections::HashSet;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, img, prelude::*, px, AnyElement, Context, Entity, FontWeight, Hsla,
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
    let label = if type_name.chars().count() > 13 {
        format!("{}...", type_name.chars().take(11).collect::<String>())
    } else {
        type_name.to_string()
    };
    div()
        .flex_shrink_0()
        .px(px(4.))
        .py(px(0.5))
        .rounded(px(3.))
        .bg(alpha_color(col, 0.12))
        .text_size(px(9.5))
        .font_family(FONT_MONO)
        .text_color(col)
        .child(label)
}

fn is_scalar_type(type_name: &str) -> bool {
    let t = type_name.to_ascii_lowercase();
    t.starts_with("str") || t.starts_with("int") || t.starts_with("float")
        || t.starts_with("bool") || t == "none"
}

fn is_internal_var(v: &VarNode) -> bool {
    let t = v.type_name.to_ascii_lowercase();
    v.name.starts_with('_')
        || t.contains("module")
        || t.contains("function")
        || t.contains("method")
        || t == "type"
}

fn structural_summary(v: &VarNode) -> String {
    let t = v.type_name.to_ascii_lowercase();
    let sh = v.size_hint.trim();
    if t.contains("dataframe") {
        return sh.replace("items", "x");
    }
    if t.starts_with("dict") || t.starts_with("set") {
        if sh.contains("key") { return sh.to_string(); }
        if !sh.is_empty() { return sh.to_string(); }
        return format!("{} keys", v.children.len());
    }
    if t.starts_with("list") || t.starts_with("tuple") {
        if sh.contains("item") {
            let n: String = sh.chars().take_while(|c| c.is_ascii_digit()).collect();
            return format!("len={}", n);
        }
        if !sh.is_empty() { return sh.to_string(); }
        return format!("len={}", v.children.len());
    }
    if t.starts_with("str") {
        let cleaned = v.preview.trim_matches(|c| c == '\'' || c == '"');
        let len = cleaned.chars().count();
        if cleaned.chars().count() <= 22 { return format!("\"{}\"", cleaned); }
        let short: String = cleaned.chars().take(18).collect();
        return format!("\"{}...\" {}", short, len);
    }
    if !sh.is_empty() { return sh.to_string(); }
    let pv = v.preview.trim();
    if pv.chars().count() > 22 {
        format!("{}...", pv.chars().take(20).collect::<String>())
    } else {
        pv.to_string()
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
    if seg.starts_with('[') {
        let inner = seg[1..seg.len().saturating_sub(1)].trim();
        if let Ok(idx) = inner.parse::<usize>() {
            let bracket_name = format!("[{}]", idx);
            if child.name == bracket_name { return true; }
            if child.name == inner { return true; }
        }
    }
    unquote_segment(seg) == unquote_segment(&child.name)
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

fn ensure_inputs(cx: &mut Context<PrimeAgentApp>) {
    let (need_filter, need_eval, need_edit) = read_ui(|u| {
        (u.filter_input.is_none(), u.eval_input.is_none(), u.edit_input.is_none())
    });
    if !need_filter && !need_eval && !need_edit {
        return;
    }
    for h in cx.windows() {
        if need_filter {
            if let Ok(ent) = h.update(cx, |_v, window, app_cx| {
                app_cx.new(|cx| InputState::new(window, cx).placeholder("Filter variables by name or type..."))
            }) {
                cx.subscribe(&ent, |this, emitter, event: &InputEvent, cx| {
                    match event {
                        InputEvent::Change => {
                            let q = emitter.read(cx).value().to_string();
                            with_ui(|u| u.filter_query = q);
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } => {
                            let idx = this.inspect_state.target_agent_idx.unwrap_or(this.focus_agent_idx);
                            let q = emitter.read(cx).value().to_string().to_ascii_lowercase();
                            let found = this.vars_for_agent(idx).iter().find(|v| {
                                q.is_empty() || v.name.to_ascii_lowercase().contains(&q)
                                    || v.type_name.to_ascii_lowercase().contains(&q)
                            }).map(|v| v.name.clone());
                            if let Some(vname) = found {
                                this.inspect_state.selected_var = Some(vname.clone());
                                this.inspect_state.confirm_delete = None;
                                set_selected_detail_var(Some(vname.clone()), Some(idx));
                                request_inspect_detail_for(this, idx, &vname, cx);
                                cx.notify();
                            }
                        }
                        _ => {}
                    }
                })
                .detach();
                with_ui(|u| u.filter_input = Some(ent));
            }
        }
        if need_eval {
            if let Ok(ent) = h.update(cx, |_v, window, app_cx| {
                app_cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Evaluate expression...")
                })
            }) {
                cx.subscribe(&ent, |this, emitter, event: &InputEvent, cx| {
                    match event {
                        InputEvent::Change => {
                            this.inspect_state.eval_buffer = emitter.read(cx).value().to_string();
                            cx.notify();
                        }
                        InputEvent::PressEnter { shift: false, .. } => {
                            let code = emitter.read(cx).value().to_string();
                            if !code.trim().is_empty() {
                                this.inspect_state.eval_buffer = code.clone();
                                this.eval_in_kernel(&code, cx);
                            }
                        }
                        _ => {}
                    }
                })
                .detach();
                with_ui(|u| u.eval_input = Some(ent));
            }
        }
        if need_edit {
            if let Ok(ent) = h.update(cx, |_v, window, app_cx| {
                app_cx.new(|cx| InputState::new(window, cx).placeholder("Python expression for value..."))
            }) {
                cx.subscribe(&ent, |this, emitter, event: &InputEvent, cx| {
                    match event {
                        InputEvent::Change => {
                            this.inspect_state.edit_buffer = emitter.read(cx).value().to_string();
                        }
                        InputEvent::PressEnter { shift: false, .. } => {
                            if let Some(var) = this.inspect_state.editing_var.clone() {
                                let expr = emitter.read(cx).value().to_string();
                                if !expr.trim().is_empty() {
                                    this.inspect_state.edit_buffer = expr.clone();
                                    this.assign_var(&var, &expr, cx);
                                    let target_idx = this.inspect_state.target_agent_idx.unwrap_or(this.focus_agent_idx);
                                    refresh_namespace_for(this, target_idx, cx);
                                    this.request_inspect_detail(&var, cx);
                                }
                            }
                        }
                        _ => {}
                    }
                    cx.notify();
                })
                .detach();
                with_ui(|u| u.edit_input = Some(ent));
            }
        }
        break;
    }
}

fn status_color(p: &ThemePalette, status: &AgentStatus) -> Hsla {
    match status {
        AgentStatus::Running => p.c(&p.running),
        AgentStatus::Idle => p.c(&p.idle),
        AgentStatus::Inactive => p.c(&p.text_faint),
    }
}

fn status_label(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Running => "busy",
        AgentStatus::Idle => "idle",
        AgentStatus::Inactive => "offline",
    }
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
    let s_color = session.map(|s| status_color(p, &s.status)).unwrap_or_else(|| p.c(&p.idle));
    let s_label = session.map(|s| status_label(&s.status)).unwrap_or("idle");
    let locked = state.target_agent_idx.is_some();
    let menu_open = read_ui(|u| u.target_menu_open);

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
                .bg(s_color)
                .tooltip(tip(format!("Kernel status: {} (Python 3.11 IPython)", s_label))),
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

    let mut info_row = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1()
        .text_size(px(9.5))
        .text_color(text_muted)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(icon("activity", 10., s_color))
                .child(if app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false) {
                    let src = app.inspect_detail.as_ref().and_then(|d| d.get("kernelSource")).and_then(|v| v.as_str());
                    match src {
                        Some("fallback-isolated") => "Python (fallback-isolated)",
                        _ => "Python 3.11 (daemon kernel)",
                    }
                } else { "Pending" }),
        )
        .child(
            div()
                .font_family(FONT_MONO)
                .child(if app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false) { "kernel ready" } else { "Pending" }),
        );

    if session.map(|s| matches!(s.status, AgentStatus::Running)).unwrap_or(false) {
        info_row = info_row.child(
            div()
                .text_color(p.c(&p.warning))
                .child(icon("clock", 9., p.c(&p.warning))),
        );
    }

    bar = bar.child(pill_row).child(info_row);

    if menu_open {
        let mut menu = div()
            .w_full()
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

    if let Some(ent) = read_ui(|u| u.filter_input.clone()) {
        bar = bar.child(
            div()
                .id("inspect-filter-input")
                .debug_selector(|| "inspect-filter-input".to_string())
                .flex_1()
                .min_w_0()
                .child(
                    Input::new(&ent)
                        .xsmall()
                        .w_full()
                        .h(px(25.))
                        .appearance(true)
                        .bordered(true)
                        .cleanable(false)
                        .bg(bg_input)
                        .border_color(border_sub)
                        .text_size(px(11.))
                        .prefix(icon("search", 11., p.c(&p.text_muted))),
                ),
        );
    } else {
        bar = bar.child(
            div()
                .flex_1()
                .h(px(25.))
                .rounded(px(4.))
                .bg(bg_input)
                .px_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(icon("search", 11., p.c(&p.text_muted)))
                .child(div().text_size(px(10.5)).text_color(p.c(&p.text_faint)).child("Filter variables")),
        );
    }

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
                    for h in cx.windows() {
                        let e2 = ent.clone();
                        if h.update(cx, |_v, window, app_cx| {
                            e2.update(app_cx, |s, cx| s.set_value("", window, cx));
                        }).is_ok() { break; }
                    }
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

fn row_matches_filter(v: &VarNode, q: &str) -> bool {
    if q.is_empty() { return true; }
    let ql = q.to_ascii_lowercase();
    v.name.to_ascii_lowercase().contains(&ql)
        || v.type_name.to_ascii_lowercase().contains(&ql)
        || v.preview.to_ascii_lowercase().contains(&ql)
}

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
    let dirty_dot = v.dirty_kind.as_deref().map(|kind| {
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
        .h(px(25.))
        .pl(px(5. + depth as f32 * 12.))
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
                            for h in cx.windows() {
                                let e2 = ent.clone();
                                let ex = expr.clone();
                                if h.update(cx, |_v, window, app_cx| {
                                    e2.update(app_cx, |s, cx| {
                                        s.set_value(ex.clone(), window, cx);
                                        s.select_all(window, cx);
                                    });
                                }).is_ok() { break; }
                            }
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
                .min_w_0()
                .truncate()
                .font_family(FONT_MONO)
                .text_size(px(11.5))
                .text_color(name_color)
                .child(v.name.clone()),
        )
        .child(type_badge(p, &v.type_name))
        .child(
            div()
                .max_w(px(124.))
                .min_w_0()
                .truncate()
                .text_size(px(10.))
                .font_family(FONT_MONO)
                .text_color(text_secondary)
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
    let mut out = Vec::new();
    for v in nodes {
        if !is_pinned_section && depth == 0 && !row_matches_filter(v, query) {
            continue;
        }
        let cur_path = join_var_path(parent_path, &v.name);
        let root_name = if depth == 0 {
            v.name.clone()
        } else {
            let end = parent_path.find('.').or_else(|| parent_path.find('[')).unwrap_or(parent_path.len());
            parent_path[..end].to_string()
        };
        out.push(render_var_row(
            target_agent_idx, p, v, &cur_path, &root_name, depth, expanded, pinned, selected_var, query,
            is_pinned_section && depth == 0, cx,
        ));

        if expanded.contains(&cur_path) && !v.children.is_empty() {
            let visible_limit = if expanded.contains(&format!("{}#all", cur_path)) {
                v.children.len()
            } else {
                CHILD_PAGE
            };
            let filtered: Vec<VarNode> = v.children.iter()
                .filter(|c| row_matches_filter(c, query) || query.is_empty())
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
    out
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
        return div()
            .id("inspect-vars-empty").debug_selector(|| "inspect-vars-empty".to_string())
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .tooltip(tip(if connected {
                "Namespace is empty. Run Python in this session to create variables.".to_string()
            } else {
                "Connecting to Prime Agent daemon...".to_string()
            }))
            .child(icon(if connected { "eye" } else { "clock" }, 20., p.c(&p.text_faint)))
            .into_any_element();
    }

    let scroll = div()
        .id("inspect-vars-scroll")
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_1()
        .pb_2()
        .flex()
        .flex_col();

    let mut col = div().w_full().flex().flex_col();

    let pinned_vars: Vec<VarNode> = vars.iter().filter(|v| state.pinned.contains(&v.name)).cloned().collect();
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

    let session_vars: Vec<VarNode> = vars.iter().filter(|v| !is_internal_var(v)).cloned().collect();
    let internal_vars: Vec<VarNode> = vars.iter().filter(|v| is_internal_var(v)).cloned().collect();

    if !session_vars.is_empty() {
        col = col.child(section_header(
            "session", "Variables", session_vars.len(), sess_open,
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
        }
    }

    if !internal_vars.is_empty() {
        col = col.child(section_header(
            "internal", "Internals", internal_vars.len(), int_open,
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
        }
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
        frame = frame.child(
            img(pth)
                .max_w_full()
                .max_h(px(164.))
                .object_fit(ObjectFit::Contain)
                .with_fallback(|| {
                    div()
                        .text_size(px(11.))
                        .text_color(gpui_kit::rgb(0x999999))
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
            params["sessionId"] = serde_json::json!(sid);
        }
        b.send_rpc_tracked("inspect.detail", params, Some(format!("inspect.detail:{}", name)));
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
    let error = p.c(&p.error);

    let drawer = div()
        .w_full()
        .h(px(280.))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(border_sub)
        .bg(bg_card);

    let local_sel = read_selected_detail_var();
    let sel_for_drawer = local_sel.clone().or_else(|| state.selected_var.clone());
    let Some(sel_path) = sel_for_drawer else {
        // When namespace is empty, avoid a second competing eye icon: keep drawer collapsed cleanly.
        if vars.is_empty() {
            return div()
                .w_full()
                .h(px(0.))
                .flex_shrink_0()
                .into_any_element();
        }
        // Minimal visual-only empty state: centered eye icon with tooltip guidance.
        return drawer
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .id("insp-detail-empty-icon").debug_selector(|| "insp-detail-empty-icon".to_string())
                    .tooltip(tip("Click a variable to inspect; double-click a scalar to edit".to_string()))
                    .child(icon("eye", 20., p.c(&p.text_faint))),
            )
            .into_any_element();
    };

    let var_opt = resolve_path(vars, &sel_path);
    let root_name = root_name_of(&sel_path, vars);
    let detail_agent_ok = INSPECT_DETAIL_AGENT_IDX.with(|s| s.borrow().map(|i| i == target_agent_idx).unwrap_or(true));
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
                                for h in cx.windows() {
                                    let e2 = ent.clone();
                                    let ex = expr_init.clone();
                                    if h.update(cx, |_v, window, app_cx| {
                                        e2.update(app_cx, |s, cx| {
                                            s.set_value(ex.clone(), window, cx);
                                            s.select_all(window, cx);
                                        });
                                    }).is_ok() { break; }
                                }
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
                    "insp-detail-close".to_string(), "collapse-all",
                    text_muted, bg_hover, 20., 11., "Clear selection".to_string(), cx,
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
        .id("insp-detail-body-scroll")
        .debug_selector(|| "insp-detail-body-scroll".to_string())
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_2()
        .py_1p5()
        .flex()
        .flex_col()
        .gap_1p5();

    if let Some(err_txt) = state.eval_result.as_deref().filter(|s| s.starts_with("Error:")) {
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
                .child(err_txt.to_string()),
        );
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
        if let Some(ent) = ent {
            input_line = input_line.child(
                div().flex_1().min_w_0().child(
                    Input::new(&ent)
                        .xsmall()
                        .w_full()
                        .h(px(24.))
                        .appearance(true)
                        .bordered(true)
                        .cleanable(false)
                        .bg(bg_input)
                        .text_size(px(10.5)),
                ),
            );
        }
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
                    let mut list = div().w_full().flex().flex_col().gap(px(2.)).font_family(FONT_MONO).text_size(px(10.));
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
                        list = list.child(
                            div().w_full().px_2().py_0p5().rounded(px(3.)).bg(bg_code)
                                .text_color(text_primary).truncate().child(line_txt)
                        );
                    }
                    body = body.child(list);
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
                    body = body.child(div().id("insp-detail-error").debug_selector(|| "insp-detail-error".to_string()).text_size(px(10.)).text_color(error).child(err.to_string()));
                } else {
                    let mut rv = crate::components::rich_value::RichValue::from_text_repr(&repr);
                    // Merge rich entries from backend detail children if present (legacy inspect detail)

                    let has_children_items = d.get("children").and_then(|c| c.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
                    if has_children_items {
                        let items_json: Vec<serde_json::Value> = d.get("children").and_then(|c| c.as_array()).cloned().unwrap_or_default();
                        rv = crate::components::rich_value::RichValue::from_json_with_root(
                            &serde_json::Value::Object(serde_json::Map::from_iter([
                                ("name".to_string(), serde_json::Value::String(sel_path.clone())),
                                ("children".to_string(), serde_json::Value::Array(items_json)),
                                ("type".to_string(), serde_json::Value::String(type_label.to_string())),
                                ("repr".to_string(), serde_json::Value::String(repr.clone())),
                            ])),
                            "$",
                        );
                    }
                    if rv.is_structured() {
                        let rv_state = crate::components::rich_value::RichViewState::new(format!("insp-{}-{}", target_agent_idx, sel_path));
                        body = body.child(crate::components::rich_value::render_value_explorer(&rv, &rv_state, cx));
                    } else {
                        body = body.child(
                            div()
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
                                .child(rv.display_raw_text()),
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
        let res_scroll = div()
            .id("insp-eval-result-scroll")
            .flex_1()
            .min_w_0()
            .max_h(px(72.))
            .overflow_y_scrollbar()
            .font_family(FONT_MONO)
            .text_size(px(10.))
            .text_color(text_primary)
            .child(res);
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

    if let Some(ent) = read_ui(|u| u.eval_input.clone()) {
        input_row = input_row.child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    Input::new(&ent)
                        .xsmall()
                        .w_full()
                        .h(px(25.))
                        .appearance(true)
                        .bordered(true)
                        .cleanable(false)
                        .bg(bg_input)
                        .border_color(border_str)
                        .text_size(px(10.5)),
                ),
        );
    }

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
    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
    let is_busy = app.sessions.get(agent_idx).map(|s| matches!(s.status, AgentStatus::Running)).unwrap_or(false);
    let dot_color = if !connected { p.c(&p.text_faint) } else if is_busy { p.c(&p.warning) } else { p.c(&p.success) };
    let status_tip = if !connected { "Pending connection..." } else if is_busy { "Python kernel busy" } else { "Python 3.11 (daemon kernel)" };
    let target_label = state.target_agent_idx
        .and_then(|i| app.sessions.get(i))
        .or_else(|| app.sessions.get(agent_idx))
        .map(|s| short_agent_name(&s.name))
        .unwrap_or_else(|| "--".to_string());
    let bg_hover = p.c(&p.bg_hover);

    div()
        .w_full()
        .px_2()
        .h(px(24.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .border_t_1()
        .border_color(p.c(&p.border_subtle))
        .bg(p.c(&p.bg_sidebar))
        .child(
            div()
                .id("insp-status-dot-group")
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .tooltip(tip(status_tip.to_string()))
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded(px(3.))
                        .bg(dot_color),
                )
                .child(icon_btn(
                    "insp-refresh-btn".to_string(), "refresh", p.c(&p.text_secondary), bg_hover, 20., 11.,
                    "Refresh variables".to_string(), cx,
                    move |this, cx| {
                        refresh_namespace_for(this, agent_idx, cx);
                        cx.notify();
                    },
                )),
        )
        .child(
            div()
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
    ensure_inputs(cx);
    let p = app.theme().clone();
    let state = &app.inspect_state;
    let mut target_agent_idx = state.target_agent_idx.unwrap_or(agent_idx);
    if target_agent_idx >= app.sessions.len() && !app.sessions.is_empty() {
        target_agent_idx = agent_idx.min(app.sessions.len() - 1);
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
pub(crate) fn qa_test_edit_input_entity() -> Option<Entity<InputState>> {
    read_ui(|u| u.edit_input.clone())
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn qa_test_filter_input_entity() -> Option<Entity<InputState>> {
    read_ui(|u| u.filter_input.clone())
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn qa_test_set_selected_detail(var: Option<String>, agent_idx: Option<usize>) {
    set_selected_detail_var(var, agent_idx);
}
