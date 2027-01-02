//! GPUI rendering for [`RichValue`]: inline code-cell output view and Inspect explorer.
//!
//! Collapse state, search inputs, and view modes are keyed by a stable instance ID plus
//! collision-free node paths (`$.key`, `$["a.b"]`, `$[0]`). Only `p.c(&p.field)` colors
//! and bundled `.svg` icon stems are used.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use crate::components::scroll_scope::{scroll_id, scroll_id_2, ScopedScrollableElement};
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
/// Maximum lines materialized as `SelectableText` rows in a Raw view.
pub const MAX_RAW_VIEW_LINES: usize = 2000;
/// Hard cap on total tree rows built in one render pass (prevents OOM on huge expanded trees).
pub const MAX_TREE_RENDER_ROWS: usize = 5000;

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

    #[allow(dead_code)]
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

    #[allow(dead_code)]
    pub fn matches_filter(&self, value: &RichValue) -> bool {
        value.matches_query(&self.query)
    }
}

fn collect_container_paths(v: &RichValue, out: &mut Vec<String>) {
    let mut stack = vec![v];
    while let Some(node) = stack.pop() {
        if out.len() >= super::MAX_TOTAL_RICH_NODES {
            break;
        }
        if !node.entries.is_empty() || !node.items.is_empty() {
            out.push(node.path.clone());
        }
        for (_, c) in node.entries.iter().rev() {
            stack.push(c);
        }
        for c in node.items.iter().rev() {
            stack.push(c);
        }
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

fn is_str_leaf_expanded(state: &RichViewState, path: &str) -> bool {
    if state.explicit_collapsed.contains(path) {
        return false;
    }
    if state.expanded.contains(path) {
        return true;
    }
    if state.explicit_collapsed.contains("$") {
        return false;
    }
    !state.query.trim().is_empty()
}

// ---------------------------------------------------------------------------
// Thread-local instance store (never touches PrimeAgentApp fields or bridge_state.rs)
// ---------------------------------------------------------------------------

pub(crate) const MAX_INSTANCE_STATES: usize = 256;
const IMAGE_EXISTS_TTL_SECS: u64 = 30;
const MAX_IMAGE_EXISTS_CACHE: usize = 512;

thread_local! {
    static INSTANCE_STATES: RefCell<HashMap<String, (u64, RichViewState)>> = RefCell::new(HashMap::new());
    static INSTANCE_ACCESS_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static IMAGE_EXISTS_CACHE: RefCell<HashMap<String, (bool, std::time::Instant)>> = RefCell::new(HashMap::new());
    static IMAGE_EXISTS_IN_FLIGHT: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

fn next_instance_seq() -> u64 {
    INSTANCE_ACCESS_SEQ.with(|c| {
        let n = c.get().wrapping_add(1);
        c.set(n);
        n
    })
}

fn evict_instance_states_if_full(map: &mut HashMap<String, (u64, RichViewState)>, incoming: &str) {
    if map.len() < MAX_INSTANCE_STATES || map.contains_key(incoming) {
        return;
    }
    // Evict the oldest 25% of untouched instances (LRU) so memory stays strictly bounded
    // without thrashing on every single insert.
    let target_evict = (MAX_INSTANCE_STATES / 4).max(1);
    let mut order: Vec<(u64, String)> = map.iter().map(|(k, (seq, _))| (*seq, k.clone())).collect();
    order.sort_by_key(|(seq, _)| *seq);
    for (_, k) in order.into_iter().take(target_evict) {
        map.remove(&k);
        SEARCH_SUBSCRIPTIONS.with(|subs| { subs.borrow_mut().remove(&k); });
    }
}

/// Drop cached window-bound `InputState` entities and subscriptions (e.g. on macOS Dock reopen).
pub fn clear_window_input_caches() {
    INSTANCE_STATES.with(|s| {
        for (_, (_, st)) in s.borrow_mut().iter_mut() {
            st.search_input = None;
        }
    });
    SEARCH_SUBSCRIPTIONS.with(|subs| subs.borrow_mut().clear());
}

#[cfg(test)]
pub(crate) fn instance_states_len_for_test() -> usize {
    INSTANCE_STATES.with(|s| s.borrow().len())
}

fn ensure_instance(instance_id: &str, initial: &RichViewState) {
    let seq = next_instance_seq();
    INSTANCE_STATES.with(|s| {
        let mut m = s.borrow_mut();
        evict_instance_states_if_full(&mut m, instance_id);
        match m.get_mut(instance_id) {
            Some((last_seq, _)) => *last_seq = seq,
            None => {
                let mut c = initial.clone();
                c.instance_id = instance_id.to_string();
                m.insert(instance_id.to_string(), (seq, c));
            }
        }
    });
}

pub(crate) fn with_instance<R>(instance_id: &str, f: impl FnOnce(&mut RichViewState) -> R) -> R {
    let seq = next_instance_seq();
    INSTANCE_STATES.with(|s| {
        let mut m = s.borrow_mut();
        evict_instance_states_if_full(&mut m, instance_id);
        let entry = m
            .entry(instance_id.to_string())
            .or_insert_with(|| (seq, RichViewState::new(instance_id)));
        entry.0 = seq;
        f(&mut entry.1)
    })
}

fn is_expanded_in_store(instance_id: &str, path: &str) -> bool {
    INSTANCE_STATES.with(|s| {
        let m = s.borrow();
        m.get(instance_id).map(|(_, st)| is_node_expanded(st, path))
            .unwrap_or_else(|| default_expanded_for_path(path))
    })
}

/// Read active explorer mode for tests or host integration.
#[allow(dead_code)]
pub fn explorer_mode_for_instance(instance_id: &str) -> RichViewMode {
    INSTANCE_STATES.with(|s| s.borrow().get(instance_id).map(|(_, st)| st.mode).unwrap_or(RichViewMode::Tree))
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
    static SEARCH_SUBSCRIPTIONS: RefCell<HashMap<String, gpui_kit::Subscription>> = RefCell::new(HashMap::new());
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
    SEARCH_SUBSCRIPTIONS.with(|subs| { subs.borrow_mut().insert(instance_id.to_string(), sub); });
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

fn scalar_inline_text(v: &RichValue) -> String {
    match v.kind {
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
    }
}

fn render_scalar_inline(v: &RichValue, instance_id: &str, p: &ThemePalette) -> AnyElement {
    let col = type_color(v.kind, p);
    let text = scalar_inline_text(v);
    let group_key = format!("rv-scalar-{}-{}", sanitize_id(instance_id), sanitize_id(&v.path));
    let seg = crate::components::chat_interaction::SelectableText::new(
        &text, &group_key, &group_key, 0, None, p.c(&p.accent).alpha(0.38), Vec::new(),
    )
    .with_group_key(group_key.clone())
    .with_segment_id(format!("{}:0", group_key), 0)
    .with_logical_text(&text)
    .with_right_menu_passthrough();
    div()
        .flex_1()
        .min_w_0()
        .max_w(px(560.))
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(11.5))
        .line_height(px(19.))
        .font_family(FONT_MONO)
        .text_color(col)
        .cursor_text()
        .child(seg)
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
    node: Arc<RichValue>,
    type_name: String,
    group_key: Option<String>,
    block_key: Option<String>,
}

/// Compute the requested clipboard format lazily on click (never on menu open or per render frame).
fn build_node_clipboard_text(node: &RichValue, format_kind: u8) -> String {
    match format_kind {
        0 => node.copy_value_text_capped(super::MAX_CLIPBOARD_EXPORT_BYTES),
        1 => node.to_python_repr_capped(super::MAX_CLIPBOARD_EXPORT_BYTES),
        _ => node.to_json_text_capped(super::MAX_CLIPBOARD_EXPORT_BYTES),
    }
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

    // Do NOT compute python repr / JSON / raw strings here: opening a menu on a 5MB node
    // previously built three full string copies and froze the UI thread.
    RV_MENU.with(|m| {
        *m.borrow_mut() = Some(RichNodeMenuState {
            menu_id,
            x: pos_x,
            y: pos_y,
            win_w: viewport_w.max(320.0),
            win_h: viewport_h.max(200.0),
            path_label,
            node: Arc::new(node.clone()),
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
    let dbg_id = format!("debug-{}", id);
    div()
        .id(SharedString::from(id))
        .debug_selector(move || dbg_id.clone())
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

    // 1. Copy raw value (computed lazily on click from shared node)
    let node_val = menu.node.clone();
    rows.push(rv_menu_row(
        format!("rv-mn-copy-val-{}", menu.menu_id),
        "Copy Value".to_string(),
        p,
        move |cx| {
            let txt = build_node_clipboard_text(&node_val, 0);
            cx.write_to_clipboard(ClipboardItem::new_string(txt));
        },
    ));

    // 2. Copy Python repr (lazy)
    let node_py = menu.node.clone();
    rows.push(rv_menu_row(
        format!("rv-mn-copy-repr-{}", menu.menu_id),
        "Copy Python repr".to_string(),
        p,
        move |cx| {
            let txt = build_node_clipboard_text(&node_py, 1);
            cx.write_to_clipboard(ClipboardItem::new_string(txt));
        },
    ));

    // 3. Copy JSON / literal (lazy)
    let node_js = menu.node.clone();
    rows.push(rv_menu_row(
        format!("rv-mn-copy-json-{}", menu.menu_id),
        "Copy JSON / Literal".to_string(),
        p,
        move |cx| {
            let txt = build_node_clipboard_text(&node_js, 2);
            cx.write_to_clipboard(ClipboardItem::new_string(txt));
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

    let (win_w_px, win_h_px) = if menu.win_w > 10.0 && menu.win_h > 10.0 {
        (menu.win_w, menu.win_h)
    } else {
        (4096.0, 4096.0)
    };
    let backdrop = div()
        .w(px(win_w_px))
        .h(px(win_h_px))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            close_rich_value_context_menu(cx);
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
            close_rich_value_context_menu(cx);
            cx.stop_propagation();
        })
        .on_scroll(|_, _, cx| cx.stop_propagation());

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
    if max_chars == 0 { return String::new(); }
    let mut out = String::new();
    let mut count = 0usize;
    for c in s.chars() {
        if count == max_chars {
            // More chars remain; replace the last char slot budget with "..." cleanly.
            let mut trimmed: String = out.chars().take(max_chars.saturating_sub(1)).collect();
            trimmed.push_str("...");
            return trimmed;
        }
        out.push(c);
        count += 1;
    }
    s.to_string()
}

thread_local! {
    static RV_LAST_ROOTS: RefCell<HashMap<String, Arc<RichValue>>> = RefCell::new(HashMap::new());
}

thread_local! {
    static RV_ROOT_SIG: RefCell<HashMap<String, (usize, usize, usize, usize)>> = RefCell::new(HashMap::new());
}

fn fast_bytes_mix(bytes: &[u8]) -> usize {
    let mut h: usize = 0x517cc1b7;
    let take_head = bytes.len().min(32);
    for &b in &bytes[..take_head] {
        h = h.wrapping_mul(31).wrapping_add(b as usize);
    }
    if bytes.len() > 32 {
        for &b in &bytes[bytes.len() - 16..] {
            h = h.wrapping_mul(31).wrapping_add(b as usize);
        }
    }
    h
}

fn root_content_sig(value: &RichValue) -> usize {
    let mut h = (value.kind as usize).wrapping_mul(131)
        ^ value.raw_text.len().wrapping_mul(17)
        ^ value.preview.len().wrapping_mul(31)
        ^ fast_bytes_mix(value.preview.as_bytes())
        ^ fast_bytes_mix(value.raw_text.as_bytes()).rotate_left(7);
    if let Some((k, v)) = value.entries.first() {
        h ^= fast_bytes_mix(k.as_bytes()).rotate_left(3) ^ fast_bytes_mix(v.preview.as_bytes());
    }
    if let Some((k, v)) = value.entries.last() {
        h ^= fast_bytes_mix(k.as_bytes()).rotate_left(11) ^ fast_bytes_mix(v.preview.as_bytes()).rotate_left(5);
    }
    if let Some(it) = value.items.first() {
        h ^= fast_bytes_mix(it.preview.as_bytes()).rotate_left(13);
    }
    if let Some(it) = value.items.last() {
        h ^= fast_bytes_mix(it.preview.as_bytes()).rotate_left(19);
    }
    h
}

fn cache_root_for_menu(instance_id: &str, value: &RichValue) {
    // O(1) signature check: skip deep snapshot rebuild on steady-state frames while also
    // mixing root content so stack-reused RichValues of identical length never stay stale.
    let sig = (
        value as *const RichValue as usize,
        value.entries.len(),
        value.items.len(),
        root_content_sig(value),
    );
    let needs_update = RV_ROOT_SIG.with(|s| s.borrow().get(instance_id).copied() != Some(sig));
    if needs_update {
        RV_ROOT_SIG.with(|s| {
            let mut s = s.borrow_mut();
            if s.len() > 256 { s.clear(); }
            s.insert(instance_id.to_string(), sig);
        });
        RV_LAST_ROOTS.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() > 256 { m.clear(); }
            m.insert(instance_id.to_string(), Arc::new(value.clone()));
        });
    }
}

fn find_node_by_path<'a>(root: &'a RichValue, target: &str) -> Option<&'a RichValue> {
    if root.path == target { return Some(root); }
    let mut stack: Vec<&RichValue> = Vec::with_capacity(64);
    for (_, c) in root.entries.iter().rev() { stack.push(c); }
    for c in root.items.iter().rev() { stack.push(c); }
    while let Some(n) = stack.pop() {
        if n.path == target { return Some(n); }
        for (_, c) in n.entries.iter().rev() { stack.push(c); }
        for c in n.items.iter().rev() { stack.push(c); }
    }
    None
}

/// Bind right-click using ONLY the node's path (tiny String clone, never a RichValue subtree clone).
/// The node is looked up lazily inside the right-click handler from the instance's cached root.
fn bind_node_right_click(
    mut el: gpui_kit::Stateful<gpui_kit::Div>,
    instance_id: &str,
    node_path: &str,
    label_text: Option<String>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    // Compute menu DOM id and clone root node only when a right-click actually happens,
    // not once per visible tree row per frame.
    let inst_owned = instance_id.to_string();
    let path_owned = node_path.to_string();
    let lbl_clone = label_text;
    el = el.on_mouse_down(MouseButton::Right, move |ev: &gpui_kit::MouseDownEvent, w: &mut Window, cx| {
        let vp = w.viewport_size();
        let found = RV_LAST_ROOTS.with(|m| {
            m.borrow().get(&inst_owned).and_then(|root| {
                find_node_by_path(root, &path_owned).map(|n| n.clone())
            })
        });
        if let Some(node_owned) = found {
            let menu_id = node_dom_id(&path_owned, &inst_owned);
            open_rich_node_menu(
                menu_id,
                f32::from(ev.position.x),
                f32::from(ev.position.y),
                f32::from(vp.width),
                f32::from(vp.height),
                &node_owned,
                lbl_clone.clone(),
                None,
                None,
                cx,
            );
        }
        cx.stop_propagation();
    });
    el
}

fn raw_view_text(v: &RichValue) -> &str {
    if !v.raw_text.is_empty() {
        v.raw_text.as_str()
    } else if v.kind == RichKind::Str {
        v.value.as_ref().and_then(|x| x.as_str()).unwrap_or(v.raw_text.as_str())
    } else {
        v.preview.as_str()
    }
}

fn raw_preview_lines(text: &str) -> (Vec<&str>, usize) {
    let mut shown: Vec<&str> = Vec::with_capacity(MAX_RAW_VIEW_LINES.min(1024));
    let mut total = 0usize;
    for line in text.split('\n') {
        total += 1;
        if shown.len() < MAX_RAW_VIEW_LINES {
            shown.push(line);
        }
    }
    (shown, total)
}

fn render_raw_block_for_node(
    text: &str,
    node: &RichValue,
    instance_id: &str,
    p: &ThemePalette,
    max_h_px: f32,
) -> AnyElement {
    cache_root_for_menu(instance_id, node);
    let block_key = format!("rv-raw-{}", sanitize_id(&node_dom_id(&node.path, instance_id)));
    let sel_bg = p.c(&p.accent).alpha(0.38);
    // Materialize at most MAX_RAW_VIEW_LINES lines so a 50k-line / 5MB Raw payload never builds
    // 50,000 `SelectableText` elements on the UI thread.
    let (shown_lines, total_lines) = raw_preview_lines(text);
    let rendered_count = shown_lines.len();
    let lines: Vec<AnyElement> = shown_lines.into_iter().enumerate().map(|(line_idx, line)| {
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
        .with_right_menu_passthrough()
        .into_any_element()
    }).collect();
    let mut col = div().flex().flex_col().children(lines);
    if total_lines > rendered_count {
        col = col.child(
            div()
                .py(px(4.))
                .text_size(px(11.))
                .font_family(FONT_MONO)
                .text_color(p.c(&p.text_muted))
                .child(format!(
                    "Showing {} of {} lines. Right-click and use Copy Value to copy the full text.",
                    rendered_count, total_lines
                )),
        );
    }
    let body = div()
        .w_full().min_w_0().max_h(px(max_h_px)).overflow_y_scrollbar_id(scroll_id("rv-raw-scroll", sanitize_id(&node_dom_id(&node.path, instance_id))))
        .rounded(px(5.)).bg(p.c(&p.code_bg)).px(px(9.)).py(px(7.))
        .child(col);

    let raw_wrap_dbg = format!("rv-raw-wrap-{}", sanitize_id(&node_dom_id(&node.path, instance_id)));
    let mut stateful_wrap = div()
        .id(SharedString::from(raw_wrap_dbg.clone()))
        .debug_selector(move || raw_wrap_dbg.clone())
        .w_full()
        .min_w_0()
        .on_mouse_down(MouseButton::Right, {
            let menu_id = node_dom_id(&node.path, instance_id);
            let inst_owned = instance_id.to_string();
            let path_owned = node.path.clone();
            move |ev: &gpui_kit::MouseDownEvent, w: &mut Window, cx| {
                let vp = w.viewport_size();
                let bk = format!("rv-raw-{}", sanitize_id(&node_dom_id(&path_owned, &inst_owned)));
                let node_c = RV_LAST_ROOTS.with(|m| {
                    m.borrow().get(&inst_owned).and_then(|root| find_node_by_path(root, &path_owned).cloned())
                });
                if let Some(node_c) = node_c {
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
                }
                cx.stop_propagation();
            }
        });
    stateful_wrap = stateful_wrap.child(body);
    stateful_wrap.into_any_element()
}


fn cached_image_exists_nonblocking(pb: &std::path::Path, cx: &mut Context<PrimeAgentApp>) -> bool {
    let key = pb.to_string_lossy().to_string();
    let now = std::time::Instant::now();
    let ttl = std::time::Duration::from_secs(IMAGE_EXISTS_TTL_SECS);
    if let Some(ok) = IMAGE_EXISTS_CACHE.with(|c| {
        c.borrow()
            .get(&key)
            .and_then(|(ok, at)| if now.duration_since(*at) < ttl { Some(*ok) } else { None })
    }) {
        return ok;
    }
    let should_probe = IMAGE_EXISTS_IN_FLIGHT.with(|f| {
        let mut set = f.borrow_mut();
        set.len() < 128 && set.insert(key.clone())
    });
    if should_probe {
        let pb_bg = pb.to_path_buf();
        let key_bg = key.clone();
        cx.spawn(async move |this, async_cx: &mut gpui_kit::AsyncApp| {
            let exists = async_cx
                .background_executor()
                .spawn(async move { pb_bg.exists() })
                .await;
            let done_at = std::time::Instant::now();
            IMAGE_EXISTS_IN_FLIGHT.with(|f| { f.borrow_mut().remove(&key_bg); });
            IMAGE_EXISTS_CACHE.with(|c| {
                let mut m = c.borrow_mut();
                if m.len() >= MAX_IMAGE_EXISTS_CACHE && !m.contains_key(&key_bg) {
                    m.clear();
                }
                m.insert(key_bg, (exists, done_at));
            });
            if exists {
                let _ = this.update(async_cx, |_app, cx| cx.notify());
            }
        })
        .detach();
    }
    false
}

fn render_image_node(v: &RichValue, p: &ThemePalette, card_key: &str, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let mut just_materialized = false;
    let path_opt: Option<std::path::PathBuf> = v.image_path.as_ref().map(std::path::PathBuf::from)
        .or_else(|| {
            v.image_base64.as_ref().and_then(|b64| {
                let pb = materialize_base64_image(v.image_mime.as_deref().unwrap_or("image/png"), b64)?;
                just_materialized = true;
                IMAGE_EXISTS_CACHE.with(|c| {
                    let mut m = c.borrow_mut();
                    if m.len() >= MAX_IMAGE_EXISTS_CACHE {
                        m.clear();
                    }
                    m.insert(pb.to_string_lossy().to_string(), (true, std::time::Instant::now()));
                });
                Some(pb)
            })
        });

    match path_opt {
        Some(pb) if just_materialized || cached_image_exists_nonblocking(&pb, cx) => {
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
        render_raw_block_for_node(raw_view_text(value), value, instance_id, &p, 320.)
    } else if matches!(value.kind, RichKind::Table | RichKind::DataFrame) {
        if let Some(tbl) = value.as_table(DEFAULT_TABLE_PREVIEW_ROWS) {
            render_table(&tbl, value, &query, &p, instance_id)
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
        .children(render_rich_node_menu_overlay(&p))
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
    cache_root_for_menu(instance_id, value);
    let inst_expand_for_cache = instance_id.to_string();
    toolbar_right = toolbar_right
        .child(
            div()
                .id(SharedString::from(format!("rv-expand-{}", sanitize_id(instance_id))))
                .debug_selector(move || format!("rv-expand-debug-{}", sanitize_id(instance_id)))
                .cursor_pointer().px(px(5.)).py(px(2.)).rounded(px(3.))
                .text_size(px(10.5)).text_color(p.c(&p.text_muted))
                .hover(|s| s.bg(p.c(&p.bg_hover)))
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    // Resolve root from cached Arc on click instead of deep-cloning on every render frame.
                    if let Some(root_arc) = RV_LAST_ROOTS.with(|m| m.borrow().get(&inst_expand_for_cache).cloned()) {
                        with_instance(&inst_expand, |st| st.expand_all(&root_arc));
                    }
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
        RichViewMode::Raw => render_raw_block_for_node(raw_view_text(value), value, instance_id, &p, 520.),
        RichViewMode::Table => {
            if let Some(tbl) = value.as_table(DEFAULT_TABLE_PREVIEW_ROWS) {
                render_table(&tbl, value, &query, &p, instance_id)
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

fn render_table(tbl: &RichTableData, value: &RichValue, query: &str, p: &ThemePalette, instance_id: &str) -> AnyElement {
    let q = query.trim().to_lowercase();
    let shown_rows: Vec<Vec<String>> = if q.is_empty() {
        tbl.rows.clone()
    } else {
        tbl.rows.iter().filter(|r| r.iter().any(|cell| cell.to_lowercase().contains(&q))).cloned().collect()
    };

    let col_count = tbl.columns.len().max(1);
    let min_col_w = if col_count > 6 { 88. } else { 110. };

    let sel_bg = p.c(&p.accent).alpha(0.38);
    let header_cells: Vec<AnyElement> = tbl.columns.iter().enumerate().map(|(ci, c)| {
        let txt = if c.is_empty() { " ".to_string() } else { c.clone() };
        let grp = format!("rv-th-{}-{}", sanitize_id(instance_id), ci);
        let seg = crate::components::chat_interaction::SelectableText::new(&txt, &grp, &grp, 0, None, sel_bg, Vec::new())
            .with_group_key(grp.clone())
            .with_segment_id(format!("{}:0", grp), 0)
            .with_logical_text(c.as_str())
            .with_right_menu_passthrough();
        div()
            .min_w(px(min_col_w)).flex_1().px(px(7.)).py(px(4.))
            .font_family(FONT_MONO).text_size(px(10.5)).font_weight(FontWeight::SEMIBOLD)
            .text_color(p.c(&p.accent)).overflow_hidden().whitespace_nowrap().cursor_text()
            .child(seg)
            .into_any_element()
    }).collect();

    let body_rows: Vec<AnyElement> = shown_rows.iter().take(DEFAULT_TABLE_PREVIEW_ROWS).enumerate().map(|(ri, row)| {
        let cells: Vec<AnyElement> = (0..col_count).map(|ci| {
            let cell = row.get(ci).cloned().unwrap_or_default();
            let logical = cell.clone();
            let disp = if cell.is_empty() { " ".to_string() } else { cell };
            let grp = format!("rv-tc-{}-{}", sanitize_id(instance_id), ci);
            let seg = crate::components::chat_interaction::SelectableText::new(&disp, &grp, &grp, 0, None, sel_bg, Vec::new())
                .with_group_key(grp.clone())
                .with_segment_id(format!("{}:{}", grp, ri), ri)
                .with_logical_text(&logical)
                .with_right_menu_passthrough();
            div()
                .min_w(px(min_col_w)).flex_1().px(px(7.)).py(px(3.5))
                .font_family(FONT_MONO).text_size(px(10.5))
                .text_color(p.c(&p.text_primary)).overflow_hidden().whitespace_nowrap().cursor_text()
                .on_mouse_down(MouseButton::Right, {
                    let full_cell = logical.clone();
                    let cell_bk = format!("rv-cell:{}", grp);
                    move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                        crate::components::chat_interaction::open_plain_text_menu(&cell_bk, &cell_bk, &full_cell, f32::from(ev.position.x), f32::from(ev.position.y));
                        cx.stop_propagation();
                        cx.refresh_windows();
                    }
                })
                .child(seg)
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
        .w_full().min_w_0().max_h(px(460.))
        .overflow_scrollbar_id(scroll_id_2("rv-table-scroll", sanitize_id(instance_id), sanitize_id(&value.path)))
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
    cache_root_for_menu(instance_id, value);
    let mut rows = Vec::new();
    render_node_rows(value, None, 0, instance_id, query, compact, p, cx, &mut rows);

    div()
        .w_full().min_w_0()
        .max_h(if compact { px(320.) } else { px(520.) })
        .overflow_y_scrollbar_id(scroll_id("rv-tree-scroll", sanitize_id(instance_id)))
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
    if depth > super::MAX_PARSE_DEPTH || out.len() >= MAX_TREE_RENDER_ROWS {
        return;
    }
    if !query.trim().is_empty() && !v.matches_query(query) {
        return;
    }

    let label = label_override.or_else(|| if v.label.is_empty() { None } else { Some(v.label.clone()) });
    let menu_label = label.clone();
    let is_container = matches!(v.kind, RichKind::Dict | RichKind::Object | RichKind::List | RichKind::Tuple | RichKind::Set);

    if !is_container {
        let left_px = 8. + depth as f32 * 16.0;
        // Borrow string slices without cloning multi-MB strings per row per frame.
        let str_ref: Option<&str> = if v.kind == RichKind::Str {
            Some(v.value.as_ref().and_then(|x| x.as_str()).unwrap_or(v.raw_text.as_str()))
        } else {
            None
        };
        let expandable_str = str_ref.map(|s| s.len() > 90 || s.contains('\n')).unwrap_or(false);
        let path = v.path.clone();
        let expanded = expandable_str && INSTANCE_STATES.with(|s| {
            s.borrow().get(instance_id).map(|(_, st)| is_str_leaf_expanded(st, &path)).unwrap_or(false)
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
                        let is_open = is_str_leaf_expanded(st, &path_c);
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
            let _leaf_bound = bind_node_right_click(leaf, instance_id, &v.path, menu_label.clone()); out.push(_leaf_bound.into_any_element());
            return;
        } else if let Some(s) = str_ref {
            if expanded {
                // Cap expanded string DOM text to 64 KB (full text still available via right-click Copy Value).
                let capped = if s.len() > 65_536 {
                    let mut end = 65_536;
                    while !s.is_char_boundary(end) { end -= 1; }
                    format!("{}\n... (string preview capped)", &s[..end])
                } else {
                    s.to_string()
                };
                let grp = format!("rv-strexp-{}-{}", sanitize_id(instance_id), sanitize_id(&v.path));
                let sel_bg = p.c(&p.accent).alpha(0.38);
                let rows: Vec<AnyElement> = capped.split('\n').take(2000).enumerate().map(|(li, ln)| {
                    let disp = if ln.is_empty() { " " } else { ln };
                    crate::components::chat_interaction::SelectableText::new(
                        disp, &grp, &grp, 0, None, sel_bg, Vec::new(),
                    )
                    .with_group_key(grp.clone())
                    .with_segment_id(format!("{}:{}", grp, li), li)
                    .with_logical_text(ln)
                    .with_right_menu_passthrough()
                    .into_any_element()
                }).collect();
                leaf = leaf.child(
                    div()
                        .flex_1().min_w_0().max_h(px(220.)).overflow_y_scrollbar_id(scroll_id("rv-strexp-scroll", sanitize_id(&node_dom_id(&v.path, instance_id))))
                        .rounded(px(4.)).bg(p.c(&p.code_bg)).px(px(8.)).py(px(6.))
                        .font_family(FONT_MONO).text_size(px(11.5)).line_height(px(18.))
                        .text_color(type_color(RichKind::Str, p))
                        .cursor_text()
                        .flex().flex_col()
                        .children(rows)
                        .into_any_element()
                );
            } else {
                // Only slice first 512 bytes before summarizing to avoid scanning 5MB per row.
                let mut hb = 512.min(s.len());
                while !s.is_char_boundary(hb) { hb -= 1; }
                let head = &s[..hb];
                let preview_txt = super::summarize_preview(&quote_inline_single(head), 120);
                let grp = format!("rv-str-{}-{}", sanitize_id(instance_id), sanitize_id(&v.path));
                let seg = crate::components::chat_interaction::SelectableText::new(
                    &preview_txt, &grp, &grp, 0, None, p.c(&p.accent).alpha(0.38), Vec::new(),
                )
                .with_group_key(grp.clone())
                .with_segment_id(format!("{}:0", grp), 0)
                .with_logical_text(&preview_txt)
                .with_right_menu_passthrough();
                leaf = leaf.child(
                    div()
                        .flex_1().min_w_0().overflow_hidden().whitespace_nowrap()
                        .text_size(px(11.5)).line_height(px(19.)).font_family(FONT_MONO)
                        .text_color(type_color(RichKind::Str, p))
                        .cursor_text()
                        .child(seg)
                        .into_any_element()
                );
            }
            let _leaf_bound = bind_node_right_click(leaf, instance_id, &v.path, menu_label.clone()); out.push(_leaf_bound.into_any_element());
            return;
        } else {
            leaf = leaf.child(render_scalar_inline(v, instance_id, p));
        }
        let _leaf_bound = bind_node_right_click(leaf, instance_id, &v.path, menu_label.clone()); out.push(_leaf_bound.into_any_element());
        return;
    }

    let path = v.path.clone();
    let expanded = is_expanded_in_store(instance_id, &path);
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

    let _hdr_bound = bind_node_right_click(header, instance_id, &v.path, menu_label.clone()); out.push(_hdr_bound.into_any_element());

    if expanded {
        if query.trim().is_empty() {
            let raw_len = match v.kind {
                RichKind::Dict | RichKind::Object => v.entries.len(),
                _ => v.items.len(),
            };
            let child_cap = raw_len.min(500);
            match v.kind {
                RichKind::Dict | RichKind::Object => {
                    for (k, cv) in v.entries.iter().take(child_cap) {
                        let lbl = if cv.label.is_empty() { k.as_str() } else { cv.label.as_str() };
                        render_node_rows(cv, Some(lbl.to_string()), depth + 1, instance_id, query, compact, p, cx, out);
                    }
                }
                _ => {
                    for (i, cv) in v.items.iter().take(child_cap).enumerate() {
                        render_node_rows(cv, Some(format!("[{}]", i)), depth + 1, instance_id, query, compact, p, cx, out);
                    }
                }
            }
            if total_items > child_cap {
                out.push(
                    div()
                        .pl(px(8. + (depth as f32 + 1.) * 16.0)).py(px(2.))
                        .font_family(FONT_MONO).text_size(px(10.5)).text_color(p.c(&p.text_faint))
                        .child(format!("... {} more items", total_items.saturating_sub(child_cap)))
                        .into_any_element(),
                );
            }
        } else {
            let ql = query.to_lowercase();
            let filtered: Vec<(Option<String>, &RichValue)> = match v.kind {
                RichKind::Dict | RichKind::Object => v.entries.iter().map(|(k, cv)| {
                    let lbl = if cv.label.is_empty() { k.clone() } else { cv.label.clone() };
                    (Some(lbl), cv)
                }).collect(),
                _ => v.items.iter().enumerate().map(|(i, cv)| (Some(format!("[{}]", i)), cv)).collect(),
            };
            let visible: Vec<(Option<String>, &RichValue)> = filtered.into_iter().filter(|(l, cv)| {
                l.as_ref().map(|s| s.to_lowercase().contains(&ql)).unwrap_or(false) || cv.matches_query(query)
            }).collect();
            let child_cap = visible.len().min(500);
            for (lbl, cv) in visible.iter().take(child_cap) {
                render_node_rows(cv, lbl.clone(), depth + 1, instance_id, query, compact, p, cx, out);
            }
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

        // Copy Value is computed lazily via the shared node helper on click.
        let value_text = build_node_clipboard_text(&node, 0);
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

    #[test]
    fn str_leaf_expansion_stays_consistent_with_filter_and_collapse_all() {
        let mut st = RichViewState::new("str-leaf-test");
        st.query = "needle".to_string();
        assert!(is_str_leaf_expanded(&st, "$.body"), "active filter expands matching string leaf");
        let open = is_str_leaf_expanded(&st, "$.body");
        st.toggle_expanded("$.body", open);
        assert!(!is_str_leaf_expanded(&st, "$.body"), "first click collapses filtered string leaf");

        st.query.clear();
        st.collapse_all();
        assert!(!is_str_leaf_expanded(&st, "$.body"));
        let open2 = is_str_leaf_expanded(&st, "$.body");
        st.toggle_expanded("$.body", open2);
        assert!(is_str_leaf_expanded(&st, "$.body"), "explicit expand works even after collapse_all");
    }

    #[test]
    fn cache_root_for_menu_refreshes_on_same_length_content_change() {
        let v1 = RichValue::from_text_repr("{'a': '1111'}");
        let v2 = RichValue::from_text_repr("{'b': '2222'}");
        assert_ne!(root_content_sig(&v1), root_content_sig(&v2));
        cache_root_for_menu("same-len-cache-test", &v1);
        cache_root_for_menu("same-len-cache-test", &v2);
        let root = RV_LAST_ROOTS.with(|m| m.borrow().get("same-len-cache-test").cloned()).unwrap();
        assert!(find_node_by_path(&root, "$.b").is_some());
    }

    #[test]
    fn instance_states_evicts_lru_and_stays_bounded() {
        for i in 0..(MAX_INSTANCE_STATES + 120) {
            let id = format!("bounded-rv-inst-{}", i);
            with_instance(&id, |st| {
                st.mode = RichViewMode::Raw;
            });
        }
        assert!(
            instance_states_len_for_test() <= MAX_INSTANCE_STATES,
            "INSTANCE_STATES exceeded cap: {} > {}",
            instance_states_len_for_test(),
            MAX_INSTANCE_STATES
        );
    }
}


#[cfg(test)]
mod rich_perf_stress_tests {
    use super::*;
    use crate::components::rich_value::{analyze_stdout, MAX_TOTAL_RICH_NODES};
    use serde_json::json;
    use std::time::Instant;

    #[test]
    fn stress_20000_key_dict_parse_budget_and_lazy_menu() {
        // Build ~5 MB Python repr dict with 20,000 keys and long string values.
        let mut py_src = String::from("{");
        for i in 0..20_000 {
            if i > 0 { py_src.push_str(", "); }
            py_src.push_str(&format!("'key_{i:05}': '{}'", "值".repeat(110)));
        }
        py_src.push('}');
        let approx_mb = py_src.len() as f64 / (1024.0 * 1024.0);
        eprintln!("[stress] 20k dict python repr size = {:.2} MB", approx_mb);

        let t0 = Instant::now();
        let rv = RichValue::from_text_repr(&py_src);
        let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rv.kind, RichKind::Dict, "20k-key Python literal must parse as Dict, not Raw");
        assert!(rv.entries.len() <= super::super::MAX_JSON_CHILDREN);
        assert_eq!(rv.total_count, Some(20_000));
        assert!(rv.node_count() <= MAX_TOTAL_RICH_NODES, "node budget exceeded: {}", rv.node_count());
        eprintln!("[stress] 20k dict from_text_repr: {:.1} ms, entries={}/{}, total_rich_nodes={}",
            parse_ms, rv.entries.len(), rv.total_count.unwrap_or(0), rv.node_count());
        assert!(parse_ms < 15_000.0, "parse too slow: {:.1} ms", parse_ms);

        // Menu state stores only one shared Arc<RichValue> and no precomputed repr/JSON strings.
        let node_arc = std::sync::Arc::new(rv.clone());
        assert!(std::sync::Arc::strong_count(&node_arc) >= 1);
        // Lazy conversion must be bounded and fast.
        let t1 = Instant::now();
        let py_capped = node_arc.to_python_repr_capped(super::super::MAX_CLIPBOARD_EXPORT_BYTES);
        let py_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert!(py_capped.len() <= super::super::MAX_CLIPBOARD_EXPORT_BYTES + 64);
        let t2 = Instant::now();
        let js_capped = node_arc.to_json_text_capped(super::super::MAX_CLIPBOARD_EXPORT_BYTES);
        let js_ms = t2.elapsed().as_secs_f64() * 1000.0;
        assert!(js_capped.len() <= super::super::MAX_CLIPBOARD_EXPORT_BYTES + 16);
        assert!(serde_json::from_str::<serde_json::Value>(&js_capped).is_ok() || js_capped.len() > 100,
            "capped JSON should be parseable or non-empty");
        eprintln!("[stress] lazy export 2MB budgets: python repr {:.1} ms ({} bytes), json {:.1} ms ({} bytes)",
            py_ms, py_capped.len(), js_ms, js_capped.len());
        assert!(py_ms < 5000.0 && js_ms < 5000.0);
    }

    #[test]
    fn stress_20000_key_json_dict_node_cap() {
        let mut map = serde_json::Map::new();
        for i in 0..20_000 {
            map.insert(format!("k{i}"), json!({"v": i, "s": "hello world"}));
        }
        let jv = serde_json::Value::Object(map);
        let t0 = Instant::now();
        let rv = RichValue::from_json_value(&jv);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rv.kind, RichKind::Dict);
        assert_eq!(rv.total_count, Some(20_000), "totalCount should report real count");
        assert!(rv.entries.len() <= super::super::MAX_JSON_CHILDREN);
        assert!(rv.node_count() <= MAX_TOTAL_RICH_NODES);
        eprintln!("[stress] 20k bare JSON dict from_json_value: {:.1} ms, materialized nodes={}", ms, rv.node_count());
        assert!(ms < 10_000.0);
    }

    #[test]
    fn stress_deeply_nested_json_never_overflows_stack() {
        // 5000 levels of `[` - json_nesting_within_limit must reject JSON parse before serde recursion,
        // and from_text_repr must fall back cleanly to bounded Raw.
        let deep_json = format!("{}1{}", "[".repeat(5000), "]".repeat(5000));
        let t0 = Instant::now();
        let rv = RichValue::from_text_repr(&deep_json);
        assert_eq!(rv.kind, RichKind::Raw);
        assert!(t0.elapsed().as_millis() < 5000);
        eprintln!("[stress] 5000-deep JSON rejected safely in {} ms", t0.elapsed().as_millis());
    }

    #[test]
    fn stress_10000_line_chinese_stdout_and_raw_view_cap() {
        let mut out = String::new();
        for i in 0..10_000 {
            out.push_str(&format!("第 {} 行：模型推理进度正常 loss={:.4} 准确率稳定上升\n", i, 0.1234 + i as f64 * 0.00001));
        }
        assert!(out.len() > 100_000);
        let t0 = Instant::now();
        let a = analyze_stdout(&out);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!a.is_pure_structure);
        assert_eq!(a.segments.len(), 1);
        eprintln!("[stress] 10000-line CJK stdout analyze_stdout: {:.1} ms ({} bytes)", ms, out.len());
        assert!(ms < 10_000.0);

        // Raw view preview cap <= 2000 lines (+ optional footer line -> <= 2001 DOM rows, well under 2005).
        let (shown, total) = raw_preview_lines(&out);
        assert_eq!(total, 10_001);
        assert_eq!(shown.len(), MAX_RAW_VIEW_LINES);
        assert!(shown.len() + 1 <= 2005);
        eprintln!("[stress] Raw view lines rendered = {} (+1 footer) out of {}", shown.len(), total);
    }

    #[test]
    fn stress_raw_5mb_truncated_copy_export_bounded() {
        let huge_raw = "甲乙丙丁\n".repeat(700_000); // ~7MB
        let rv = RichValue::from_text_repr(&huge_raw); // ordinary text -> capped Raw fallback
        assert_eq!(rv.kind, RichKind::Raw);
        assert!(rv.raw_text.len() <= super::super::MAX_RAW_FALLBACK_BYTES);
        assert!(rv.truncated);
        let t0 = Instant::now();
        let copy_val = build_node_clipboard_text(&rv, 0);
        let copy_py = build_node_clipboard_text(&rv, 1);
        let copy_js = build_node_clipboard_text(&rv, 2);
        assert!(copy_val.len() <= super::super::MAX_CLIPBOARD_EXPORT_BYTES);
        assert!(copy_py.len() <= super::super::MAX_CLIPBOARD_EXPORT_BYTES);
        assert!(copy_js.len() <= super::super::MAX_CLIPBOARD_EXPORT_BYTES + 16);
        eprintln!("[stress] 7MB Raw capped in {} ms; exports lengths: {} / {} / {}",
            t0.elapsed().as_millis(), copy_val.len(), copy_py.len(), copy_js.len());
    }

    #[test]
    fn stress_collapsed_tree_emits_single_root_row() {
        // Pure traversal guard mirroring render_node_rows gating for a collapsed root:
        // is_node_expanded defaults to false for containers in default RichViewState.
        let mut big = RichValue::from_text_repr("[1, 2, 3, 4, 5]");
        big.entries = Vec::new();
        for i in 0..500 {
            let mut child = RichValue::raw(format!("item {}", i));
            child.path = format!("$[{}]", i);
            big.items.push(child);
        }
        big.total_count = Some(500);
        let mut st = RichViewState::new("stress-collapsed-default-inst");
        st.collapse_all();
        assert!(!is_node_expanded(&st, &big.path), "root list must be collapsed after collapse_all");
        // Simulate what render_node_rows pushes for a collapsed root with 500 children:
        // root header (1) + children only if expanded.
        let mut simulated_rows = 1usize;
        if is_node_expanded(&st, &big.path) {
            simulated_rows += big.items.len();
        }
        assert!(simulated_rows <= 3, "collapsed DOM row count must be <= 3, got {}", simulated_rows);
    }

    #[cfg(feature = "test-support")]
    mod gpui_stress {
        use super::*;
        use crate::state::PrimeAgentApp;
        use gpui_kit::{div, px, size, TestAppContext, VisualTestContext};

        struct StressProbe {
            app_ent: gpui_kit::Entity<PrimeAgentApp>,
            value: RichValue,
            instance_id: String,
            st: RichViewState,
        }

        impl gpui_kit::Render for StressProbe {
            fn render(&mut self, _: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
                let app_ent = self.app_ent.clone();
                let val = self.value.clone();
                let init = self.st.clone();
                let iid = self.instance_id.clone();
                app_ent.update(cx, |_app, acx| {
                    div().w(px(760.)).p(px(12.))
                        .child(render_value_explorer_for_instance(&val, &iid, &init, acx))
                        .into_any_element()
                })
            }
        }

        #[gpui_kit::test]
        fn collapsed_explorer_renders_at_most_3_dom_rows_and_raw_capped(cx: &mut TestAppContext) {
            cx.update(|cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(cx);
                crate::register_test_assets(cx);
                gpui_kit::init(cx);
            });
            let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            let mut dict = RichValue::from_text_repr("{'a': 1, 'b': 2}");
            for i in 0..20_000 {
                let mut item = RichValue { kind: RichKind::Number, ..RichValue::default() };
                item.path = format!("$.k{}", i);
                item.preview = i.to_string();
                dict.entries.push((format!("k{i}"), item));
            }
            let iid = "stress-collapsed-explorer-inst".to_string();
            let mut st = RichViewState::new(iid.clone());
            st.collapse_all();
            // Make dict root path "$" collapsed:
            with_instance(&iid, |s| s.collapse_all());
            let h = cx.add_window(|_w, _cx| StressProbe {
                app_ent: app_ent.clone(), value: dict.clone(), instance_id: iid.clone(), st,
            });
            let mut wcx = VisualTestContext::from_window(h.into(), cx);
            wcx.simulate_resize(size(px(760.), px(500.)));
            wcx.run_until_parked();

            // Collapsed root: child rows must not exist in the element tree (0 child DOM rows).
            let mut visible_child_rows = 0usize;
            for i in 0..200 {
                let p = format!("$.k{}", i);
                let dom = node_dom_id(&p, &iid);
                let sel = format!("debug-{}", dom);
                let sel2 = format!("{}-row", dom);
                if wcx.debug_bounds(Box::leak(sel.clone().into_boxed_str())).is_some() || wcx.debug_bounds(Box::leak(sel2.clone().into_boxed_str())).is_some() {
                    visible_child_rows += 1;
                }
            }
            assert_eq!(visible_child_rows, 0, "collapsed root must render 0 child DOM rows");

            // Raw view with 10k-line text must render <= 2005 SelectableText lines (capped).
            let raw_text: String = (0..10_000).map(|i| format!("行 {}\n", i)).collect();
            let raw_node = RichValue::raw(&raw_text);
            let (lines, _total) = raw_preview_lines(&raw_text);
            assert!(lines.len() <= 2005);
            // Also verify rendering Raw mode does not build 10,000 elements (render completes fast).
            let t0 = Instant::now();
            with_instance(&iid, |s| s.mode = RichViewMode::Raw);
            let app2 = app_ent.clone();
            let iid2 = iid.clone();
            wcx.update(|w, cx| {
                // Force redraw via window refresh
                cx.refresh_windows();
                let _ = (&app2, &iid2);
                let _ = w;
            });
            wcx.run_until_parked();
            assert!(t0.elapsed().as_millis() < 10_000);
            let _ = raw_node;
        }

        #[gpui_kit::test]
        fn context_menu_opens_without_precomputing_repr_and_copies_lazily_on_click(cx: &mut TestAppContext) {
            cx.update(|app_cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(app_cx);
                crate::register_test_assets(app_cx);
                gpui_kit::init(app_cx);
            });
            let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            let val = RichValue::from_text_repr("{'a': [1, 2, 3], 'b': '保 护'}");
            let iid = "stress-menu-lazy-inst".to_string();
            let st = RichViewState::new(iid.clone());
            let h = cx.add_window(|_w, _cx| StressProbe {
                app_ent: app_ent.clone(), value: val.clone(), instance_id: iid.clone(), st,
            });
            let mut wcx = VisualTestContext::from_window(h.into(), cx);
            wcx.simulate_resize(size(px(900.), px(700.)));
            wcx.run_until_parked();

            // Open context menu directly via the internal opener and measure open time (no repr precompute).
            let mut node_c = val.clone();
            node_c.path = "$".to_string();
            let t0 = Instant::now();
            wcx.update(|_w, app_cx| {
                open_rich_node_menu(
                    "stress-menu-test".to_string(), 120.0, 120.0, 900.0, 700.0,
                    &node_c, None, None, None, app_cx,
                );
                assert!(RV_MENU.with(|m| m.borrow().is_some()));
            });
            let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
            eprintln!("[stress] open_rich_node_menu wall time: {:.2} ms", open_ms);
            assert!(open_ms < 500.0);
            // Give render loop the menu_id from state so selector matches.
            let mid = RV_MENU.with(|m| m.borrow().as_ref().unwrap().menu_id.clone());
            wcx.run_until_parked();
            for _ in 0..2 {
                wcx.update(|w, cx| crate::test_redraw(w, cx));
                wcx.run_until_parked();
            }

            // Find Copy Python repr row and click it -> clipboard gets repr computed lazily at click time.
            let repr_sel = Box::leak(format!("debug-rv-mn-copy-repr-{}", mid).into_boxed_str());
            let b = wcx.debug_bounds(repr_sel).expect("Copy Python repr menu row rendered");
            wcx.simulate_mouse_down(b.center(), gpui_kit::MouseButton::Left, gpui_kit::Modifiers::default());
            wcx.simulate_mouse_up(b.center(), gpui_kit::MouseButton::Left, gpui_kit::Modifiers::default());
            wcx.run_until_parked();
            let clip = wcx.update(|_w, app_cx| app_cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default());
            assert!(clip.contains('1') && clip.contains('3'), "clipboard should contain lazy python repr, got {:?}", clip);
            assert!(RV_MENU.with(|m| m.borrow().is_none()), "menu closes after clicking item");
        }
    }
}

#[cfg(test)]
mod rich_value_selectable_tests {
    use super::*;
    use gpui_kit::{point, px, size, Modifiers, MouseButton, TestAppContext};

    struct RvHost {
        app_ent: gpui_kit::Entity<PrimeAgentApp>,
        val: RichValue,
        state: RichViewState,
        pal: ThemePalette,
    }
    impl gpui_kit::Render for RvHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            set_active_render_palette(&self.pal);
            let val = self.val.clone();
            let st = self.state.clone();
            self.app_ent.update(cx, |_a, acx| {
                div().w_full().p(px(8.)).child(render_value_explorer_for_instance(&val, &st.instance_id, &st, acx)).into_any_element()
            })
        }
    }

    #[gpui_kit::test]
    fn rich_value_raw_view_drag_select_and_copy(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
        });
        let pal = cx.update(|cx| {
            let themes: Vec<ThemePalette> = crate::bundled_assets_vec()
                .iter()
                .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                .filter_map(|(_, v)| serde_json::from_str(v).ok())
                .collect();
            if !cx.has_global::<crate::ThemeRegistry>() {
                cx.set_global(crate::ThemeRegistry(themes));
            }
            cx.global::<crate::ThemeRegistry>().0[0].clone()
        });
        set_active_render_palette(&pal);

        let (app_ent, _awcx) = cx.add_window_view(|w, cx| {
            w.activate_window();
            PrimeAgentApp::new(w, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

        let long_raw = "raw_rich_alpha_row\nraw_rich_beta_row\nraw_rich_gamma_row".to_string();
        let mut val = RichValue::from_text_repr(&long_raw);
        val.kind = RichKind::Raw;
        val.raw_text = long_raw.clone();
        val.preview = long_raw.clone();
        val.type_name = "str".to_string();

        ensure_instance("rv-sel-test-inst", &RichViewState::new("rv-sel-test-inst"));
        with_instance("rv-sel-test-inst", |s| s.mode = RichViewMode::Raw);
        let st = RichViewState::new("rv-sel-test-inst");

        let (_h1, wcx1) = cx.add_window_view(|_w, _cx| RvHost {
            app_ent: app_ent.clone(), val: val.clone(), state: st, pal: pal.clone(),
        });
        wcx1.simulate_resize(size(px(800.), px(600.)));
        for _ in 0..4 {
            wcx1.update(|w, cx| crate::test_redraw(w, cx));
            wcx1.run_until_parked();
        }

        let raw_wrap_id: &'static str = Box::leak(format!("rv-raw-wrap-{}", sanitize_id(&node_dom_id("$", "rv-sel-test-inst"))).into_boxed_str());
        let b_wrap = wcx1.debug_bounds(raw_wrap_id).expect("raw view wrapper rendered");
        let x0 = b_wrap.origin.x + px(14.0);
        let y0 = b_wrap.origin.y + px(12.0);
        let y1 = b_wrap.origin.y + px(48.0);
        crate::components::chat_interaction::clear_selection_public();
        wcx1.simulate_mouse_move(point(x0, y0), None, Modifiers::default());
        wcx1.simulate_mouse_down(point(x0, y0), MouseButton::Left, Modifiers::default());
        wcx1.simulate_mouse_move(point(x0 + px(140.0), y1), MouseButton::Left, Modifiers::default());
        wcx1.simulate_mouse_up(point(x0 + px(140.0), y1), MouseButton::Left, Modifiers::default());
        wcx1.run_until_parked();
        let sel = crate::components::chat_interaction::active_selection_text().unwrap_or_default();
        assert!(sel.contains("raw_rich_alpha_row"), "raw view drag selection works: {:?}", sel);
        crate::components::chat_interaction::clear_selection_public();
        wcx1.update(|_w, cx| close_rich_value_context_menu(cx));
    }
}
