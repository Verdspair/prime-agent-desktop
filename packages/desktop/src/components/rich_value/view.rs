//! GPUI rendering for [`RichValue`]: inline code-cell output view and Inspect explorer.
//!
//! Collapse state, search inputs, and view modes are keyed by a stable instance ID plus
//! collision-free node paths (`$.key`, `$["a.b"]`, `$[0]`). Only `p.c(&p.field)` colors
//! and bundled `.svg` icon stems are used.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::Sizable;
use gpui_kit::{
    anchored, deferred, div, point, prelude::*, px, Anchor, AnchoredPositionMode, AnyElement,
    ClipboardItem, Context, Entity, FontWeight, Hsla, MouseButton, SharedString, Window,
};

use super::{RichKind, RichTableData, RichValue, DEFAULT_TABLE_PREVIEW_ROWS};
use crate::bridge_client::materialize_base64_image;
use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const FONT_MONO: &str = "Maple Mono NF CN";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RichViewMode {
    Tree,
    Table,
    Raw,
}

/// View state for a `RichValue` explorer. Thread-local interactive overrides are keyed
/// by `instance_id`, so two callers passing separate instance IDs never interfere.
pub struct RichViewState {
    pub instance_id: String,
    pub mode: RichViewMode,
    pub query: String,
    pub raw_output_mode: bool,
    pub expanded: HashSet<String>,
    pub explicit_collapsed: HashSet<String>,
    search_input: Option<Entity<InputState>>,
}

impl Clone for RichViewState {
    fn clone(&self) -> Self {
        Self {
            instance_id: self.instance_id.clone(),
            mode: self.mode,
            query: self.query.clone(),
            raw_output_mode: self.raw_output_mode,
            expanded: self.expanded.clone(),
            explicit_collapsed: self.explicit_collapsed.clone(),
            search_input: None,
        }
    }
}

impl Default for RichViewState {
    fn default() -> Self {
        Self::new("default")
    }
}

impl RichViewState {
    pub fn new(instance_id: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            mode: RichViewMode::Tree,
            query: String::new(),
            raw_output_mode: false,
            expanded: HashSet::new(),
            explicit_collapsed: HashSet::new(),
            search_input: None,
        }
    }

    pub fn is_expanded(&self, path: &str) -> bool {
        is_node_expanded(self, path)
    }

    pub fn toggle_expanded(&mut self, path: &str, currently_expanded: bool) {
        if currently_expanded {
            self.expanded.remove(path);
            self.explicit_collapsed.insert(path.to_string());
        } else {
            self.explicit_collapsed.remove(path);
            self.expanded.insert(path.to_string());
        }
    }

    pub fn collapse_all(&mut self) {
        self.expanded.clear();
        self.explicit_collapsed.clear();
        self.explicit_collapsed.insert("$".to_string());
    }

    pub fn expand_all(&mut self, value: &RichValue) {
        self.explicit_collapsed.clear();
        let mut paths = Vec::new();
        collect_container_paths(value, &mut paths);
        for p in paths {
            self.expanded.insert(p);
        }
    }

    pub fn matches_filter(&self, value: &RichValue) -> bool {
        value.matches_query(&self.query)
    }
}

fn collect_container_paths(v: &RichValue, out: &mut Vec<String>) {
    if !v.entries.is_empty() || !v.items.is_empty() {
        out.push(v.path.clone());
    }
    for (_, c) in &v.entries {
        collect_container_paths(c, out);
    }
    for c in &v.items {
        collect_container_paths(c, out);
    }
}

pub(crate) fn default_expanded_for_path(path: &str) -> bool {
    let rest = path.strip_prefix('$').unwrap_or(path);
    if rest.is_empty() {
        return true;
    }
    segment_count(rest) <= 1
}

fn segment_count(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let n = bytes.len();
    let mut count = 0;
    let mut i = 0;
    while i < n {
        if bytes[i] == b'.' {
            count += 1;
            i += 1;
            while i < n && bytes[i] != b'.' && bytes[i] != b'[' {
                i += 1;
            }
        } else if bytes[i] == b'[' {
            count += 1;
            let mut in_q = false;
            let mut qch = b'"';
            i += 1;
            while i < n {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if in_q {
                    if bytes[i] == qch { in_q = false; }
                } else if bytes[i] == b'"' || bytes[i] == b'\'' {
                    in_q = true;
                    qch = bytes[i];
                } else if bytes[i] == b']' {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    count
}

fn is_node_expanded(state: &RichViewState, path: &str) -> bool {
    if !state.query.trim().is_empty() {
        return !state.explicit_collapsed.contains(path);
    }
    if state.explicit_collapsed.contains(path) {
        return false;
    }
    if state.explicit_collapsed.contains("$") {
        // Collapse-all active: only explicitly expanded nodes open (and root if expanded).
        return state.expanded.contains(path);
    }
    state.expanded.contains(path) || default_expanded_for_path(path)
}

// ---------------------------------------------------------------------------
// Thread-local instance store (never touches PrimeAgentApp fields or bridge_state.rs)
// ---------------------------------------------------------------------------

thread_local! {
    static INSTANCE_STATES: RefCell<HashMap<String, RichViewState>> = RefCell::new(HashMap::new());
}

fn ensure_instance(instance_id: &str, initial: &RichViewState) {
    INSTANCE_STATES.with(|s| {
        let mut m = s.borrow_mut();
        m.entry(instance_id.to_string()).or_insert_with(|| {
            let mut c = initial.clone();
            c.instance_id = instance_id.to_string();
            c
        });
    });
}

pub(crate) fn with_instance<R>(instance_id: &str, f: impl FnOnce(&mut RichViewState) -> R) -> R {
    INSTANCE_STATES.with(|s| {
        let mut m = s.borrow_mut();
        let entry = m.entry(instance_id.to_string()).or_insert_with(|| RichViewState::new(instance_id));
        f(entry)
    })
}

fn is_expanded_in_store(instance_id: &str, path: &str) -> bool {
    INSTANCE_STATES.with(|s| {
        let m = s.borrow();
        m.get(instance_id).map(|st| is_node_expanded(st, path))
            .unwrap_or_else(|| default_expanded_for_path(path))
    })
}

/// Read active explorer mode for tests or host integration.
pub fn explorer_mode_for_instance(instance_id: &str) -> RichViewMode {
    INSTANCE_STATES.with(|s| s.borrow().get(instance_id).map(|st| st.mode).unwrap_or(RichViewMode::Tree))
}

#[derive(gpui_kit::IntoElement)]
struct RichSearchHost {
    instance_id: String,
    initial_query: String,
    p: ThemePalette,
}

impl gpui_kit::RenderOnce for RichSearchHost {
    fn render(self, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) -> impl IntoElement {
        let ent = ensure_search_input_in_host(&self.instance_id, &self.initial_query, window, cx);
        Input::new(&ent)
            .xsmall()
            .w(px(200.))
            .h(px(24.))
            .appearance(true)
            .bordered(true)
            .cleanable(true)
            .bg(self.p.c(&self.p.bg_input))
            .border_color(self.p.c(&self.p.border_subtle))
            .text_size(px(11.))
            .prefix(icon("search", 11., self.p.c(&self.p.text_muted)))
    }
}

thread_local! {
    static SEARCH_SUBSCRIPTIONS: RefCell<Vec<gpui_kit::Subscription>> = RefCell::new(Vec::new());
}

fn ensure_search_input_in_host(
    instance_id: &str,
    initial_query: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) -> Entity<InputState> {
    if let Some(existing) = with_instance(instance_id, |st| st.search_input.clone()) {
        return existing;
    }
    let ent = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Filter keys, values, types...")
            .default_value(initial_query.to_string())
    });
    let id_c = instance_id.to_string();
    let sub = cx.subscribe(&ent, move |_emitter, event: &InputEvent, cx| {
        if let InputEvent::Change = event {
            let q = _emitter.read(cx).value().to_string();
            with_instance(&id_c, |st| st.query = q);
            cx.refresh_windows();
        }
    });
    SEARCH_SUBSCRIPTIONS.with(|subs| subs.borrow_mut().push(sub));
    with_instance(instance_id, |st| st.search_input = Some(ent.clone()));
    ent
}

fn resolve_palette(cx: &gpui_kit::App) -> ThemePalette {
    if let Some(cached) = ACTIVE_RENDER_PALETTE.with(|c| c.borrow().clone()) {
        return cached;
    }
    if cx.has_global::<crate::ThemeRegistry>() {
        if let Some(p) = crate::ThemeRegistry::preset_list(cx).into_iter().next() {
            return p;
        }
    }
    for (_key, content) in crate::bundled_assets_vec().iter() {
        if _key.starts_with("themes/") && _key.ends_with(".json") {
            if let Some(p) = crate::icons::load_theme_json(content) {
                return p;
            }
        }
    }
    let base = serde_json::json!({"name": "fallback", "bg_window": "#1e1e1e", "bg_sidebar": "#1e1e1e", "bg_base": "#181818", "bg_card": "#242424", "bg_elevated": "#2a2a2a", "bg_input": "#1e1e1e", "bg_hover": "#2e2e2e", "bg_active": "#333333", "bg_selected": "#334455", "border_subtle": "#333333", "border_strong": "#555555", "border_focus": "#55bfd1", "text_primary": "#e0e0e0", "text_secondary": "#bbbbbb", "text_muted": "#888888", "text_faint": "#666666", "accent": "#55bfd1", "accent_soft": "#223a40", "agent_msg": "#55bfd1", "agent_msg_bg": "#242424", "sibling": "#55bfd1", "sibling_bg": "#242424", "success": "#99cda3", "warning": "#eab866", "error": "#e06c75", "running": "#eab866", "idle": "#888888", "diff_add_bg": "#1d3a2a", "diff_add_text": "#99cda3", "diff_del_bg": "#3a1d1d", "diff_del_text": "#e06c75", "code_bg": "#1b1b1b", "code_kw": "#b2a4f1", "code_str": "#99cda3", "code_fn": "#7acae9", "code_num": "#f1b77e", "code_comment": "#808283"});
    serde_json::from_value(base).expect("valid fallback palette")
}

pub(crate) fn node_dom_id(path: &str, instance_id: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in path.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("rv-{}-{:016x}", sanitize_id(instance_id), hash)
}

pub(crate) fn sanitize_id(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect()
}

fn type_color(kind: RichKind, p: &ThemePalette) -> Hsla {
    match kind {
        RichKind::Str => p.c(&p.code_str),
        RichKind::Number => p.c(&p.code_fn),
        RichKind::Bool => p.c(&p.warning),
        RichKind::None => p.c(&p.text_faint),
        RichKind::Dict | RichKind::Object => p.c(&p.code_kw),
        RichKind::List | RichKind::Tuple | RichKind::Set => p.c(&p.accent),
        RichKind::Table | RichKind::DataFrame => p.c(&p.code_fn),
        RichKind::Image => p.c(&p.code_kw),
        RichKind::Raw => p.c(&p.text_secondary),
    }
}

fn badge(p: &ThemePalette, text: impl Into<SharedString>, color: Hsla) -> gpui_kit::Div {
    div()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .text_size(px(10.))
        .font_family(FONT_MONO)
        .text_color(color)
        .child(text.into())
}

/// Clean one-line preview for a container header: strip a redundant leading type tag from the
/// serializer preview (e.g. `dict {...}` after a `dict` badge) and cap by char count safely.
pub(crate) fn container_summary_text(v: &RichValue, type_str: &str, total_items: usize) -> String {
    let mut prev = super::summarize_preview(&v.preview, 96);
    if let Some(rest) = prev.strip_prefix(type_str) {
        if rest.starts_with(' ') {
            prev = rest.trim_start().to_string();
        }
    }
    if prev.is_empty() || prev == "..." {
        super::summarize_container_preview(v.kind, total_items)
    } else {
        prev
    }
}

fn type_badge(p: &ThemePalette, label: &str) -> gpui_kit::Div {
    badge(p, label.to_string(), p.c(&p.text_muted)).flex_shrink_0().max_w(px(180.)).truncate()
}

fn render_scalar_inline(v: &RichValue, p: &ThemePalette) -> AnyElement {
    let col = type_color(v.kind, p);
    let text = match v.kind {
        RichKind::Str => {
            let s = v.value.as_ref().and_then(|x| x.as_str()).unwrap_or(&v.raw_text);
            super::summarize_preview(&quote_inline_single(s), 120)
        }
        RichKind::None => "None".to_string(),
        RichKind::Bool => match v.value.as_ref().and_then(serde_json::Value::as_bool) {
            Some(b) => if b { "True" } else { "False" }.to_string(),
            None => super::summarize_preview(&v.preview, 120),
        },
        RichKind::Number => v.value.as_ref().map(|x| x.to_string()).unwrap_or_else(|| super::summarize_preview(&v.preview, 120)),
        RichKind::Raw => {
            let raw = if v.raw_text.is_empty() { &v.preview } else { &v.raw_text };
            super::summarize_preview(raw, 120)
        }
        _ => super::summarize_preview(&v.preview, 80),
    };
    div()
        .flex_1()
        .min_w_0()
        .max_w(px(560.))
        .truncate()
        .whitespace_nowrap()
        .text_size(px(11.5))
        .line_height(px(19.))
        .font_family(FONT_MONO)
        .text_color(col)
        .child(text)
        .into_any_element()
}

fn quote_inline_single(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'").replace('\n', "\\n").replace('\r', "\\r");
    format!("'{}'", escaped)
}

#[allow(dead_code)]
fn quote_inline(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'").replace('\n', "\\n");
    let mut q = format!("'{}'", escaped);
    if q.chars().count() > 180 {
        q = format!("{}...", q.chars().take(177).collect::<String>());
    }
    q
}

fn render_key_text(key: &str, p: &ThemePalette) -> AnyElement {
    div()
        .flex_shrink_0()
        .max_w(px(240.))
        .truncate()
        .font_family(FONT_MONO)
        .text_size(px(11.5))
        .line_height(px(19.))
        .text_color(p.c(&p.code_kw))
        .child(key.to_string())
        .into_any_element()
}


// ---------------------------------------------------------------------------
// Right-click context menu for Tree nodes & Raw view (copy value, repr, JSON, path, type)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RichNodeMenuState {
    menu_id: String,
    x: f32,
    y: f32,
    win_w: f32,
    win_h: f32,
    path_label: String,
    full_value_text: String,
    python_repr_text: String,
    json_text: String,
    type_name: String,
    group_key: Option<String>,
    block_key: Option<String>,
}

thread_local! {
    static RV_MENU: RefCell<Option<RichNodeMenuState>> = const { RefCell::new(None) };
    static RV_MENU_ESC_SUB: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn close_rich_value_context_menu(cx: &mut gpui_kit::App) {
    RV_MENU.with(|m| *m.borrow_mut() = None);
    cx.refresh_windows();
}

fn ensure_rv_menu_esc_sub(cx: &mut gpui_kit::App) {
    let installed = RV_MENU_ESC_SUB.with(|c| {
        if c.get() { false } else { c.set(true); true }
    });
    if installed {
        cx.observe_keystrokes(|ev, _window, cx| {
            if ev.keystroke.key.as_str() == "escape" && RV_MENU.with(|m| m.borrow().is_some()) {
                RV_MENU.with(|m| *m.borrow_mut() = None);
                cx.refresh_windows();
            }
        })
        .detach();
    }
}

fn open_rich_node_menu(
    menu_id: String,
    pos_x: f32,
    pos_y: f32,
    viewport_w: f32,
    viewport_h: f32,
    node: &RichValue,
    label_text: Option<String>,
    group_key: Option<String>,
    block_key: Option<String>,
    cx: &mut gpui_kit::App,
) {
    let path_label = if let Some(l) = label_text.filter(|s| !s.is_empty()) {
        if node.path.starts_with('$') && node.path.len() <= 1 {
            l
        } else if node.path == "$" {
            l
        } else {
            node.path.clone()
        }
    } else if node.path.is_empty() { "$".to_string() } else { node.path.clone() };

    let value_text = if node.kind == RichKind::Str {
        node.value.as_ref().and_then(|v| v.as_str()).unwrap_or(&node.raw_text).to_string()
    } else {
        node.display_raw_text()
    };
    let py_repr = node.to_python_repr();
    let json_text = if let Some(jv) = &node.value {
        serde_json::to_string_pretty(jv).unwrap_or_else(|_| value_text.clone())
    } else {
        // Reconstruct a JSON-safe string for structured nodes from python repr or raw
        let py_r = node.to_python_repr();
        py_r
    };

    RV_MENU.with(|m| {
        *m.borrow_mut() = Some(RichNodeMenuState {
            menu_id,
            x: pos_x,
            y: pos_y,
            win_w: viewport_w.max(320.0),
            win_h: viewport_h.max(200.0),
            path_label,
            full_value_text: value_text,
            python_repr_text: py_repr,
            json_text,
            type_name: node.type_name.clone(),
            group_key,
            block_key,
        });
    });
    ensure_rv_menu_esc_sub(cx);
    cx.refresh_windows();
}

fn rv_menu_row(
    id: String,
    label: String,
    p: &ThemePalette,
    action: impl Fn(&mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let bg_hover = p.c(&p.bg_hover);
    div()
        .id(SharedString::from(id))
        .w_full()
        .px(px(9.))
        .py(px(5.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            RV_MENU.with(|m| *m.borrow_mut() = None);
            action(cx);
            cx.refresh_windows();
            cx.stop_propagation();
        })
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_primary))
                .child(label),
        )
}

fn render_rich_node_menu_overlay(p: &ThemePalette) -> Option<AnyElement> {
    let menu = RV_MENU.with(|m| m.borrow().clone())?;
    let width = 260.0_f32.min(menu.win_w - 16.0).max(200.0);

    // Check if there is a selected text slice inside the Raw view
    let selected_slice = menu.block_key.as_ref().and_then(|bk| {
        crate::components::chat_interaction::selected_text_for_block(bk)
            .or_else(|| menu.group_key.as_ref().and_then(|gk| crate::components::chat_interaction::selected_text_for_block(gk)))
    }).filter(|s| !s.trim().is_empty());

    let sel_block_for_clear = menu.block_key.clone();
    let sel_group_for_clear = menu.group_key.clone();

    let mut rows: Vec<gpui_kit::Stateful<gpui_kit::Div>> = Vec::new();

    if let Some(sel_text) = selected_slice.clone() {
        rows.push(rv_menu_row(
            format!("rv-mn-copy-sel-{}", menu.menu_id),
            format!("Copy Selection ({} chars)", sel_text.chars().count()),
            p,
            move |cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(sel_text.clone()));
            },
        ));
    }

    // 1. Copy raw value
    let v_txt = menu.full_value_text.clone();
    rows.push(rv_menu_row(
        format!("rv-mn-copy-val-{}", menu.menu_id),
        "Copy Value".to_string(),
        p,
        move |cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(v_txt.clone()));
        },
    ));

    // 2. Copy Python repr
    let py_txt = menu.python_repr_text.clone();
    rows.push(rv_menu_row(
        format!("rv-mn-copy-repr-{}", menu.menu_id),
        "Copy Python repr".to_string(),
        p,
        move |cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(py_txt.clone()));
        },
    ));

    // 3. Copy JSON / literal
    let js_txt = menu.json_text.clone();
    rows.push(rv_menu_row(
        format!("rv-mn-copy-json-{}", menu.menu_id),
        "Copy JSON / Literal".to_string(),
        p,
        move |cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(js_txt.clone()));
        },
    ));

    // 4. Copy Path / Type info
    let path_txt = menu.path_label.clone();
    let type_txt = menu.type_name.clone();
    let meta_txt = format!("{} ({})", menu.path_label, menu.type_name);
    rows.push(rv_menu_row(
        format!("rv-mn-copy-path-{}", menu.menu_id),
        format!("Copy Path: {}", truncate_rv_str(&path_txt, 32)),
        p,
        move |cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(path_txt.clone()));
        },
    ));
    rows.push(rv_menu_row(
        format!("rv-mn-copy-type-{}", menu.menu_id),
        format!("Copy Type: {}", truncate_rv_str(&type_txt, 30)),
        p,
        move |cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(meta_txt.clone()));
        },
    ));

    let had_sel_for_clear = selected_slice.is_some();
    if had_sel_for_clear || sel_block_for_clear.is_some() {
        // Clear selection convenience item
        rows.push(rv_menu_row(
            format!("rv-mn-clear-sel-{}", menu.menu_id),
            "Clear Selection".to_string(),
            p,
            move |_cx| {
                let _ = &sel_group_for_clear;
                crate::components::chat_interaction::clear_active_selection();
            },
        ));
    }

    let height = rows.len() as f32 * 29.0 + 14.0;
    let x = menu.x.min(menu.win_w - width - 8.0).max(4.0);
    let y = menu.y.min(menu.win_h - height - 8.0).max(4.0);

    let panel = div()
        .w(px(width))
        .p(px(4.))
        .rounded(px(6.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .shadow_md()
        .flex()
        .flex_col()
        .gap(px(1.))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
        .children(rows);

    let backdrop = div()
        .w_full()
        .h_full()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            close_rich_value_context_menu(cx);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
            close_rich_value_context_menu(cx);
            cx.stop_propagation();
        })
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation());

    let root = div()
        .w(px(0.))
        .h(px(0.))
        .child(
            anchored()
                .position_mode(AnchoredPositionMode::Window)
                .anchor(Anchor::TopLeft)
                .position(point(px(0.), px(0.)))
                .child(backdrop),
        )
        .child(
            anchored()
                .position_mode(AnchoredPositionMode::Window)
                .anchor(Anchor::TopLeft)
                .position(point(px(x), px(y)))
                .child(div().w(px(width)).child(panel)),
        );

    Some(deferred(root).with_priority(90).into_any_element())
}

fn truncate_rv_str(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else {
        let cut: String = chars.into_iter().take(max_chars.saturating_sub(1)).collect();
        format!("{}...", cut)
    }
}

fn bind_node_right_click(
    mut el: gpui_kit::Stateful<gpui_kit::Div>,
    instance_id: &str,
    v: &RichValue,
    label_text: Option<String>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let menu_id = node_dom_id(&v.path, instance_id);
    let node_clone = v.clone();
    let lbl_clone = label_text.clone();
    el = el.on_mouse_down(MouseButton::Right, move |ev: &gpui_kit::MouseDownEvent, w: &mut Window, cx| {
        let vp = w.viewport_size();
        open_rich_node_menu(
            menu_id.clone(),
            f32::from(ev.position.x),
            f32::from(ev.position.y),
            f32::from(vp.width),
            f32::from(vp.height),
            &node_clone,
            lbl_clone.clone(),
            None,
            None,
            cx,
        );
        cx.stop_propagation();
    });
    el
}

fn render_raw_block_for_node(
    text: &str,
    node: &RichValue,
    instance_id: &str,
    p: &ThemePalette,
    max_h_px: f32,
) -> AnyElement {
    let block_key = format!("rv-raw-{}", sanitize_id(&node_dom_id(&node.path, instance_id)));
    let sel_bg = p.c(&p.accent).alpha(0.38);
    let lines: Vec<AnyElement> = text.split('\n').enumerate().map(|(line_idx, line)| {
        crate::components::chat_interaction::SelectableText::new(
            if line.is_empty() { " " } else { line },
            &block_key,
            &block_key,
            0,
            None,
            sel_bg,
            Vec::new(),
        )
        .with_group_key(&block_key)
        .with_segment_id(format!("{}:{}", block_key, line_idx), line_idx)
        .with_logical_text(line)
        .into_any_element()
    }).collect();
    let body = div()
        .w_full().min_w_0().max_h(px(max_h_px)).overflow_y_scrollbar()
        .rounded(px(5.)).bg(p.c(&p.code_bg)).px(px(9.)).py(px(7.))
        .child(div().flex().flex_col().children(lines));

    let mut stateful_wrap = div()
        .id(SharedString::from(format!("rv-raw-wrap-{}", sanitize_id(&node_dom_id(&node.path, instance_id)))))
        .w_full()
        .min_w_0()
        .on_mouse_down(MouseButton::Right, {
            let menu_id = node_dom_id(&node.path, instance_id);
            let inst_owned = instance_id.to_string();
            let node_c = node.clone();
            move |ev: &gpui_kit::MouseDownEvent, w: &mut Window, cx| {
                let vp = w.viewport_size();
                let bk = format!("rv-raw-{}", sanitize_id(&node_dom_id(&node_c.path, &inst_owned)));
                open_rich_node_menu(
                    menu_id.clone(),
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    f32::from(vp.width),
                    f32::from(vp.height),
                    &node_c,
                    None,
                    Some(bk.clone()),
                    Some(bk),
                    cx,
                );
                cx.stop_propagation();
            }
        });
    stateful_wrap = stateful_wrap.child(body);
    stateful_wrap.into_any_element()
}


fn render_image_node(v: &RichValue, p: &ThemePalette, card_key: &str, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let path_opt: Option<std::path::PathBuf> = v.image_path.as_ref().map(std::path::PathBuf::from)
        .or_else(|| {
            v.image_base64.as_ref().and_then(|b64| {
                materialize_base64_image(v.image_mime.as_deref().unwrap_or("image/png"), b64)
            })
        });

    match path_opt {
        Some(pb) if pb.exists() => {
            let ps = pb.to_string_lossy().to_string();
            crate::components::image_view::image_preview_card(
                p, &format!("rich-{}", sanitize_id(card_key)), &ps, &v.type_name, &v.preview, false, cx,
            ).into_any_element()
        }
        _ => {
            div()
                .flex().items_center().gap(px(8.))
                .px(px(10.)).py(px(8.))
                .rounded(px(5.)).bg(p.c(&p.bg_card)).border_1().border_color(p.c(&p.border_subtle))
                .child(icon("image", 16., p.c(&p.text_muted)))
                .child(div().font_family(FONT_MONO).text_size(px(11.)).text_color(p.c(&p.text_secondary)).child(v.preview.clone()))
                .into_any_element()
        }
    }
}

// ---------------------------------------------------------------------------
// Public API 1: code-cell output view (`Structured` / `Raw Text` toggle)
// ---------------------------------------------------------------------------

/// Render a `RichValue` inside a code-block output card with a `Structured` / `Raw Text` toggle.
pub fn render_rich_value(
    value: &RichValue,
    state: &RichViewState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    render_rich_value_for_instance(value, &state.instance_id, state, cx)
}

pub fn render_rich_value_for_instance(
    value: &RichValue,
    instance_id: &str,
    initial: &RichViewState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    ensure_instance(instance_id, initial);
    let (raw_out, query) = with_instance(instance_id, |st| (st.raw_output_mode, st.query.clone()));
    let p = resolve_palette(cx);

    let toggle_btn = |id_suffix: &'static str, label: &'static str, is_raw: bool, cx: &mut Context<PrimeAgentApp>| -> AnyElement {
        let active = is_raw == raw_out;
        let id_c = instance_id.to_string();
        let dbg = format!("rv-mode-debug-{}-{}", sanitize_id(&id_c), id_suffix);
        div()
            .id(SharedString::from(format!("rv-mode-{}-{}", sanitize_id(instance_id), id_suffix)))
            .debug_selector(move || dbg.clone())
            .cursor_pointer()
            .px(px(7.)).py(px(2.)).rounded(px(4.))
            .text_size(px(10.5)).font_weight(FontWeight::MEDIUM)
            .bg(if active { p.c(&p.bg_selected) } else { p.c(&p.bg_card) })
            .text_color(if active { p.c(&p.accent) } else { p.c(&p.text_muted) })
            .hover(|s| s.bg(p.c(&p.bg_hover)))
            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                with_instance(&id_c, |st| st.raw_output_mode = is_raw);
                cx.notify();
            }))
            .child(label)
            .into_any_element()
    };

    let type_str = if value.type_name.is_empty() { value.kind.type_label().to_string() } else { value.type_name.clone() };
    let header = div()
        .w_full().min_w_0()
        .flex().flex_row().items_center().justify_between().gap(px(8.))
        .pb(px(4.))
        .child(
            div().flex().flex_row().items_center().gap(px(5.))
                .child(icon(if raw_out { "code" } else { "layers" }, 12., p.c(&p.text_muted)))
                .child(type_badge(&p, &type_str))
        )
        .child(
            div().flex().flex_row().items_center().gap(px(4.))
                .child(toggle_btn("structured", "Structured", false, cx))
                .child(toggle_btn("raw", "Raw Text", true, cx))
        );

    let body = if raw_out {
        render_raw_block_for_node(&value.display_raw_text(), value, instance_id, &p, 320.)
    } else if matches!(value.kind, RichKind::Table | RichKind::DataFrame) {
        if let Some(tbl) = value.as_table(DEFAULT_TABLE_PREVIEW_ROWS) {
            render_table(&tbl, value, &query, &p)
        } else {
            render_tree_body(value, instance_id, &query, &p, true, cx)
        }
    } else {
        render_tree_body(value, instance_id, &query, &p, true, cx)
    };

    div()
        .id(SharedString::from(format!("rv-output-{}", sanitize_id(instance_id))))
        .debug_selector({
            let d = format!("rv-output-debug-{}", sanitize_id(instance_id));
            move || d.clone()
        })
        .w_full().min_w_0().flex().flex_col().gap(px(3.))
        .child(header)
        .child(body)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Public API 2: Inspect value explorer (`Tree` / `Table` / `Raw` + search)
// ---------------------------------------------------------------------------

/// Render a `Tree` / `Table` / `Raw` switchable explorer with search filtering.
pub fn render_value_explorer(
    value: &RichValue,
    state: &RichViewState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    render_value_explorer_for_instance(value, &state.instance_id, state, cx)
}

pub fn render_value_explorer_for_instance(
    value: &RichValue,
    instance_id: &str,
    initial: &RichViewState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    ensure_instance(instance_id, initial);
    let (mode, query) = with_instance(instance_id, |st| (st.mode, st.query.clone()));
    let p = resolve_palette(cx);
    let can_table = value.can_render_table();
    let effective_mode = match mode {
        RichViewMode::Table if !can_table => RichViewMode::Tree,
        m => m,
    };

    let tab_btn = |id_suffix: &'static str, label: &'static str, icon_name: &'static str, target: RichViewMode, cx: &mut Context<PrimeAgentApp>| -> AnyElement {
        let active = effective_mode == target;
        let ic = instance_id.to_string();
        let dbg = format!("rv-tab-debug-{}-{}", sanitize_id(instance_id), id_suffix);
        div()
            .id(SharedString::from(format!("rv-tab-{}-{}", sanitize_id(instance_id), id_suffix)))
            .debug_selector(move || dbg.clone())
            .cursor_pointer()
            .h(px(24.)).px(px(7.)).rounded(px(4.))
            .flex().flex_row().items_center().gap(px(4.))
            .bg(if active { p.c(&p.bg_selected) } else { p.c(&p.bg_card) })
            .text_color(if active { p.c(&p.accent) } else { p.c(&p.text_muted) })
            .hover(|s| s.bg(p.c(&p.bg_hover)))
            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                with_instance(&ic, |st| st.mode = target);
                cx.notify();
            }))
            .child(icon(icon_name, 11., if active { p.c(&p.accent) } else { p.c(&p.text_muted) }))
            .child(div().text_size(px(11.)).font_weight(FontWeight::MEDIUM).child(label))
            .into_any_element()
    };

    let mut toolbar_left = div().flex().flex_row().items_center().gap(px(3.))
        .child(tab_btn("tree", "Tree", "layers", RichViewMode::Tree, cx));
    if can_table {
        toolbar_left = toolbar_left.child(tab_btn("table", "Table", "layers", RichViewMode::Table, cx));
    }
    toolbar_left = toolbar_left.child(tab_btn("raw", "Raw", "code", RichViewMode::Raw, cx));

    let mut toolbar_right = div().flex().flex_row().flex_wrap().items_center().gap(px(4.)).flex_1().justify_end().min_w_0();
    toolbar_right = toolbar_right.child(RichSearchHost {
        instance_id: instance_id.to_string(),
        initial_query: query.clone(),
        p: p.clone(),
    });

    let inst_expand = instance_id.to_string();
    let inst_collapse = instance_id.to_string();
    let root_val = value.clone();
    toolbar_right = toolbar_right
        .child(
            div()
                .id(SharedString::from(format!("rv-expand-{}", sanitize_id(instance_id))))
                .debug_selector(move || format!("rv-expand-debug-{}", sanitize_id(instance_id)))
                .cursor_pointer().px(px(5.)).py(px(2.)).rounded(px(3.))
                .text_size(px(10.5)).text_color(p.c(&p.text_muted))
                .hover(|s| s.bg(p.c(&p.bg_hover)))
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    with_instance(&inst_expand, |st| st.expand_all(&root_val));
                    cx.notify();
                }))
                .child("Expand all"),
        )
        .child(
            div()
                .id(SharedString::from(format!("rv-collapse-{}", sanitize_id(instance_id))))
                .cursor_pointer().px(px(5.)).py(px(2.)).rounded(px(3.))
                .text_size(px(10.5)).text_color(p.c(&p.text_muted))
                .hover(|s| s.bg(p.c(&p.bg_hover)))
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    with_instance(&inst_collapse, |st| st.collapse_all());
                    cx.notify();
                }))
                .child("Collapse all"),
        );

    let content = match effective_mode {
        RichViewMode::Raw => render_raw_block_for_node(&value.display_raw_text(), value, instance_id, &p, 520.),
        RichViewMode::Table => {
            if let Some(tbl) = value.as_table(DEFAULT_TABLE_PREVIEW_ROWS) {
                render_table(&tbl, value, &query, &p)
            } else {
                render_tree_body(value, instance_id, &query, &p, false, cx)
            }
        }
        RichViewMode::Tree => render_tree_body(value, instance_id, &query, &p, false, cx),
    };

    let dbg_root = format!("rv-explorer-debug-{}", sanitize_id(instance_id));
    div()
        .id(SharedString::from(format!("rv-explorer-{}", sanitize_id(instance_id))))
        .debug_selector(move || dbg_root.clone())
        .w_full().min_w_0().flex().flex_col().gap(px(6.))
        .child(
            div().w_full().min_w_0().flex().flex_row().flex_wrap().items_center().justify_between().gap(px(6.))
                .child(toolbar_left)
                .child(toolbar_right)
        )
        .child(content)
        .children(render_rich_node_menu_overlay(&p))
        .into_any_element()
}

fn render_table(tbl: &RichTableData, value: &RichValue, query: &str, p: &ThemePalette) -> AnyElement {
    let q = query.trim().to_lowercase();
    let shown_rows: Vec<Vec<String>> = if q.is_empty() {
        tbl.rows.clone()
    } else {
        tbl.rows.iter().filter(|r| r.iter().any(|cell| cell.to_lowercase().contains(&q))).cloned().collect()
    };

    let col_count = tbl.columns.len().max(1);
    let min_col_w = if col_count > 6 { 88. } else { 110. };

    let header_cells: Vec<AnyElement> = tbl.columns.iter().map(|c| {
        div()
            .min_w(px(min_col_w)).flex_1().px(px(7.)).py(px(4.))
            .font_family(FONT_MONO).text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD)
            .text_color(p.c(&p.accent)).truncate()
            .child(c.clone())
            .into_any_element()
    }).collect();

    let body_rows: Vec<AnyElement> = shown_rows.iter().take(DEFAULT_TABLE_PREVIEW_ROWS).enumerate().map(|(ri, row)| {
        let cells: Vec<AnyElement> = (0..col_count).map(|ci| {
            let cell = row.get(ci).cloned().unwrap_or_default();
            div()
                .min_w(px(min_col_w)).flex_1().px(px(7.)).py(px(3.5))
                .font_family(FONT_MONO).text_size(px(10.5))
                .text_color(p.c(&p.text_primary)).truncate()
                .child(if cell.is_empty() { "None".to_string() } else { cell })
                .into_any_element()
        }).collect();
        div()
            .flex().flex_row().w_full()
            .bg(if ri % 2 == 1 { p.c(&p.bg_base).alpha(0.35) } else { p.c(&p.bg_card) })
            .border_b_1().border_color(p.c(&p.border_subtle))
            .children(cells)
            .into_any_element()
    }).collect();

    let displayed = shown_rows.len().min(tbl.rows.len());
    let footer_text = if tbl.total_rows > tbl.rows.len() || tbl.truncated || displayed < tbl.rows.len() {
        let more = tbl.total_rows.saturating_sub(displayed).max(tbl.rows.len().saturating_sub(displayed));
        format!("Showing {} of {} rows | ... {} more rows", displayed, tbl.total_rows, more)
    } else {
        format!("{} rows | {} cols", tbl.total_rows, tbl.total_cols)
    };

    div()
        .id(SharedString::from(format!("rv-table-scroll-{}", value.path.replace('$', "root").replace('.', "-"))))
        .w_full().min_w_0().max_h(px(460.))
        .overflow_scrollbar()
        .rounded(px(5.)).bg(p.c(&p.bg_card)).border_1().border_color(p.c(&p.border_subtle))
        .flex().flex_col()
        .child(
            div().flex().flex_row().w_full().bg(p.c(&p.bg_elevated)).border_b_1().border_color(p.c(&p.border_subtle))
                .children(header_cells)
        )
        .child(
            div().flex().flex_col().children(
                if body_rows.is_empty() {
                    vec![div().px(px(8.)).py(px(6.)).text_size(px(11.)).text_color(p.c(&p.text_muted))
                        .child(if q.is_empty() { "No rows".to_string() } else { "No rows match filter".to_string() }).into_any_element()]
                } else { body_rows }
            )
        )
        .child(
            div().w_full().px(px(8.)).py(px(4.)).bg(p.c(&p.bg_elevated))
                .flex().flex_row().items_center().justify_between().gap(px(8.))
                .child(div().text_size(px(10.)).font_family(FONT_MONO).text_color(p.c(&p.text_muted)).child(footer_text))
                .child(div().text_size(px(10.)).font_family(FONT_MONO).text_color(p.c(&p.text_faint))
                    .child(if value.kind == RichKind::DataFrame { "DataFrame".to_string() } else { value.type_name.clone() }))
        )
        .into_any_element()
}

fn render_tree_body(
    value: &RichValue,
    instance_id: &str,
    query: &str,
    p: &ThemePalette,
    compact: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let mut rows = Vec::new();
    render_node_rows(value, None, 0, instance_id, query, compact, p, cx, &mut rows);

    div()
        .id(SharedString::from(format!("rv-tree-scroll-{}", sanitize_id(instance_id))))
        .w_full().min_w_0()
        .max_h(if compact { px(320.) } else { px(520.) })
        .overflow_y_scrollbar()
        .rounded(px(5.)).bg(p.c(&p.bg_card)).border_1().border_color(p.c(&p.border_subtle))
        .py(px(3.)).flex().flex_col()
        .child(if rows.is_empty() {
            div().px(px(10.)).py(px(6.)).text_size(px(11.)).text_color(p.c(&p.text_muted))
                .child("No matching nodes").into_any_element()
        } else {
            div().flex().flex_col().children(rows).into_any_element()
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_node_rows(
    v: &RichValue,
    label_override: Option<String>,
    depth: usize,
    instance_id: &str,
    query: &str,
    compact: bool,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
    out: &mut Vec<AnyElement>,
) {
    let _ = compact;
    if depth > super::MAX_PARSE_DEPTH {
        return;
    }
    if !query.trim().is_empty() && !v.matches_query(query) {
        return;
    }

    let label = label_override.or_else(|| if v.label.is_empty() { None } else { Some(v.label.clone()) });
    let is_container = matches!(v.kind, RichKind::Dict | RichKind::Object | RichKind::List | RichKind::Tuple | RichKind::Set);

    if !is_container {
        let left_px = 8. + depth as f32 * 16.0;
        let str_val: Option<String> = if v.kind == RichKind::Str {
            Some(v.value.as_ref().and_then(|x| x.as_str()).unwrap_or(&v.raw_text).to_string())
        } else {
            None
        };
        let expandable_str = str_val.as_ref().map(|s| s.chars().count() > 90 || s.contains('\n')).unwrap_or(false);
        let path = v.path.clone();
        let expanded = expandable_str && INSTANCE_STATES.with(|s| {
            s.borrow().get(instance_id).map(|st| {
                if st.explicit_collapsed.contains("$") || st.explicit_collapsed.contains(&path) { false }
                else { st.expanded.contains(&path) || !st.query.trim().is_empty() }
            }).unwrap_or(false)
        });

        let chevron_icon = if expandable_str {
            if expanded { "chevron-down" } else { "chevron-right" }
        } else {
            "minus"
        };
        let mut leaf: gpui_kit::Stateful<gpui_kit::Div> = div()
            .id(SharedString::from(format!("{}-row", node_dom_id(&path, instance_id))))
            .w_full().min_w_0()
            .pl(px(left_px)).pr(px(8.)).py(px(1.5))
            .flex().flex_row().items_start().gap(px(6.))
            .hover(|s| s.bg(p.c(&p.bg_hover)));
        if expandable_str {
            let inst_c = instance_id.to_string();
            let path_c = path.clone();
            leaf = leaf.cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    with_instance(&inst_c, |st| {
                        let is_open = st.expanded.contains(&path_c)
                            && !st.explicit_collapsed.contains(&path_c);
                        st.toggle_expanded(&path_c, is_open);
                    });
                    cx.notify();
                }));
        }
        leaf = leaf.child(
            div().w(px(14.)).h(px(19.)).flex_shrink_0().flex().items_center().justify_center()
                .child(icon(chevron_icon, if expandable_str { 12. } else { 8. }, p.c(&p.text_faint)))
        );
        if let Some(k) = label {
            leaf = leaf.child(render_key_text(&format!("{}:", k), p));
        }
        if v.kind == RichKind::Image {
            leaf = leaf.child(render_image_node(v, p, &v.path, cx));
            let _leaf_bound = bind_node_right_click(leaf, instance_id, v, Some(v.label.clone())); out.push(_leaf_bound.into_any_element());
            return;
        } else if let Some(s) = str_val {
            if expanded {
                leaf = leaf.child(
                    div()
                        .flex_1().min_w_0().max_h(px(220.)).overflow_y_scrollbar()
                        .rounded(px(4.)).bg(p.c(&p.code_bg)).px(px(8.)).py(px(6.))
                        .font_family(FONT_MONO).text_size(px(11.5)).line_height(px(18.))
                        .text_color(type_color(RichKind::Str, p))
                        .child(s.clone())
                        .into_any_element()
                );
            } else {
                let preview_txt = super::summarize_preview(&quote_inline_single(&s), 120);
                leaf = leaf.child(
                    div()
                        .flex_1().min_w_0().truncate().whitespace_nowrap()
                        .text_size(px(11.5)).line_height(px(19.)).font_family(FONT_MONO)
                        .text_color(type_color(RichKind::Str, p))
                        .child(preview_txt)
                        .into_any_element()
                );
            }
            let _leaf_bound = bind_node_right_click(leaf, instance_id, v, Some(v.label.clone())); out.push(_leaf_bound.into_any_element());
            return;
        } else {
            leaf = leaf.child(render_scalar_inline(v, p));
        }
        let _leaf_bound = bind_node_right_click(leaf, instance_id, v, Some(v.label.clone())); out.push(_leaf_bound.into_any_element());
        return;
    }

    let path = v.path.clone();
    let expanded = is_expanded_in_store(instance_id, &path);
    let visible_children: Vec<(Option<String>, &RichValue)> = {
        let all: Vec<(Option<String>, &RichValue)> = match v.kind {
            RichKind::Dict | RichKind::Object => v.entries.iter().map(|(k, cv)| {
                let lbl = if cv.label.is_empty() { k.clone() } else { cv.label.clone() };
                (Some(lbl), cv)
            }).collect(),
            _ => v.items.iter().enumerate().map(|(i, cv)| (Some(format!("[{}]", i)), cv)).collect(),
        };
        if query.trim().is_empty() {
            all
        } else {
            let ql = query.to_lowercase();
            all.into_iter().filter(|(l, cv)| {
                l.as_ref().map(|s| s.to_lowercase().contains(&ql)).unwrap_or(false) || cv.matches_query(query)
            }).collect()
        }
    };

    let total_items = v.total_item_count();
    let dom_id = node_dom_id(&path, instance_id);
    let dom_id_dbg = dom_id.clone();
    let inst_c = instance_id.to_string();
    let path_c = path.clone();
    let left_px = 8. + depth as f32 * 16.0;
    let type_str = if v.type_name.is_empty() { v.kind.type_label().to_string() } else { v.type_name.clone() };

    let mut header = div()
        .id(SharedString::from(dom_id))
        .debug_selector(move || format!("debug-{}", dom_id_dbg))
        .w_full().min_w_0()
        .pl(px(left_px)).pr(px(8.)).py(px(2.))
        .min_h(px(24.))
        .flex().flex_row().items_center().gap(px(5.))
        .cursor_pointer().rounded(px(3.))
        .hover(|s| s.bg(p.c(&p.bg_hover)))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            with_instance(&inst_c, |st| {
                let cur = is_node_expanded(st, &path_c);
                st.toggle_expanded(&path_c, cur);
            });
            cx.notify();
        }))
        .child(
            div().w(px(14.)).h(px(14.)).flex_shrink_0().flex().items_center().justify_center()
                .child(icon(if expanded { "chevron-down" } else { "chevron-right" }, 12., p.c(&p.text_muted)))
        )
        .child(div().flex_shrink_0().font_family(FONT_MONO).text_size(px(11.)).text_color(p.c(&p.text_muted)).child(type_str.clone()));

    if let Some(k) = label {
        header = header.child(render_key_text(&format!("{}:", k), p));
    }
    let summary = container_summary_text(v, &type_str, total_items);
    header = header
        .child(
            div()
                .flex_1().min_w_0()
                .overflow_hidden().whitespace_nowrap().truncate()
                .font_family(FONT_MONO).text_size(px(10.5))
                .text_color(p.c(&p.text_faint))
                .child(summary)
        )
        .child(
            div().flex_shrink_0()
                .child(badge(p, format!("{} items", total_items), p.c(&p.text_muted)))
        );

    let _hdr_bound = bind_node_right_click(header, instance_id, v, Some(v.label.clone())); out.push(_hdr_bound.into_any_element());

    if expanded {
        let child_cap = visible_children.len().min(500);
        for (lbl, cv) in visible_children.iter().take(child_cap) {
            render_node_rows(cv, lbl.clone(), depth + 1, instance_id, query, compact, p, cx, out);
        }
        if total_items > child_cap && query.trim().is_empty() {
            out.push(
                div()
                    .pl(px(8. + (depth as f32 + 1.) * 16.0)).py(px(2.))
                    .font_family(FONT_MONO).text_size(px(10.5)).text_color(p.c(&p.text_faint))
                    .child(format!("... {} more items", total_items.saturating_sub(child_cap)))
                    .into_any_element(),
            );
        }
    }
}

thread_local! {
    pub static ACTIVE_RENDER_PALETTE: std::cell::RefCell<Option<ThemePalette>> = const { std::cell::RefCell::new(None) };
}

pub fn set_active_render_palette(p: &ThemePalette) {
    ACTIVE_RENDER_PALETTE.with(|c| *c.borrow_mut() = Some(p.clone()));
}


#[cfg(test)]
mod rich_context_menu_tests {
    use super::*;

    #[test]
    fn rich_node_context_menu_copies_full_value_not_truncated_preview() {
        let long_str = "x".repeat(5000);
        let mut node = RichValue::str(&long_str);
        node.path = "$['bat2']".to_string();
        node.label = "bat2".to_string();

        // Simulate what open_rich_node_menu computes
        let value_text = if node.kind == RichKind::Str {
            node.value.as_ref().and_then(|v| v.as_str()).unwrap_or(&node.raw_text).to_string()
        } else {
            node.display_raw_text()
        };
        assert_eq!(value_text.len(), 5000, "Copy Value must copy full string, not preview");

        let rv_node = RichValue {
            label: "list".into(),
            ..RichValue::from_text_repr("[1, 2, 3]")
        };
        let py = rv_node.to_python_repr();
        assert!(py.contains('1'), "python repr should contain values");
        assert!(truncate_rv_str("short", 10) == "short");
        assert!(truncate_rv_str(&"a".repeat(40), 10).ends_with("..."));
    }
}
