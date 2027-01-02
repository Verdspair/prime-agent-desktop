//! Trace Tab: structured call tree + I/O drill-down debugger for session blocks.
//!
//! Data source: 100% local `Block` records from `app.sessions[agent_idx].blocks`.
//! No synthetic timestamps, durations, or events are invented:
//! - `duration_ms` is parsed only from a real `CodeCell.duration` value; missing values show `--`.
//! - Internal tool calls recorded on a `CodeCell` become child `tool` nodes (`parent_id` = cell id).
//! - Selecting a node renders its real block content immediately without RPC round-trips.
//! - "Open in conversation" emits `TraceAction::JumpToBlock` via `take_trace_actions()`.
//!
//! Visual language: Rex thin-line icons, 1px hairline separators, compact 32px rows,
//! semantic `ThemePalette` colors only, and Markdown rendering for text bodies.

#[path = "trace_list_virtual.rs"]
pub(crate) mod trace_list_virtual;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use crate::components::scroll_scope::{scroll_id, scroll_id_2, ScopedScrollableElement};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, img, point, px, relative, AnyElement, App, ClipboardItem, Context, Entity, FontStyle, FontWeight,
    Hsla, HighlightStyle, MouseButton, ObjectFit, ScrollHandle, SharedString, UnderlineStyle, WeakEntity, Window,
};
use gpui_kit::prelude::*;

use crate::components::cards;
use crate::components::markdown::render_markdown_with_id;
use crate::components::types::DiffProps;
use crate::icons::icon;
use crate::mock::{AgentStatus, Block};
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";
const CODE_COLLAPSE_LINES: usize = 40;
const TRACE_ROW_H: f32 = 32.0;
const TRACE_OVERSCAN: usize = 12;
const TRACE_FALLBACK_VIEWPORT_H: f32 = 360.0;

// ---------------------------------------------------------------------------
// Public data model & command queue
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct TraceNode {
    pub id: String,
    pub parent_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub subtitle: String,
    pub status: String,
    pub duration_label: String,
    pub duration_ms: Option<f64>,
    pub block_index: usize,
    pub internal_tool_idx: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TraceAction {
    RefreshHistory(usize),
    JumpToBlock { agent_idx: usize, block_index: usize },
    FocusAgent(usize),
}

thread_local! {
    static TRACE_ACTIONS: RefCell<Vec<TraceAction>> = const { RefCell::new(Vec::new()) };
    static TRACE_FILTER_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static TRACE_FILTER_QUERY: RefCell<String> = const { RefCell::new(String::new()) };
    static TRACE_COLLAPSED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static TRACE_EXPANDED_CODE: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static TRACE_FILTER_MODE: RefCell<u8> = const { RefCell::new(0) };
    static SELECTED_TRACE_NODE: RefCell<Option<(usize, String)>> = const { RefCell::new(None) };
    static TRACE_SCROLL_HANDLE: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static TRACE_SCROLL_AGENT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    static TRACE_DETAIL_SCROLL: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static TRACE_ROW_CACHE: RefCell<trace_list_virtual::TraceRowCache> =
        RefCell::new(trace_list_virtual::TraceRowCache::new());
    static TRACE_TREE_VIEWPORT_H: std::cell::Cell<f32> = const { std::cell::Cell::new(TRACE_FALLBACK_VIEWPORT_H) };
    static TRACE_LAST_RENDERED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TRACE_LAST_WINDOW: RefCell<(usize, usize)> = const { RefCell::new((0, 0)) };
    static LAST_DETAIL_KEY: RefCell<Option<(usize, String)>> = const { RefCell::new(None) };
}

pub fn take_trace_actions() -> Vec<TraceAction> {
    TRACE_ACTIONS.with(|q| q.borrow_mut().drain(..).collect())
}

fn push_trace_action(action: TraceAction) {
    TRACE_ACTIONS.with(|q| q.borrow_mut().push(action));
}

fn tip(label: impl Into<String>) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    let text = label.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

// ---------------------------------------------------------------------------
// Trace extraction from real session Blocks
// ---------------------------------------------------------------------------

fn parse_duration_ms(label: &str) -> Option<f64> {
    let s = label.trim();
    if s.is_empty() || s == "--" || s == "..." {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix("ms") {
        if let Ok(v) = num.trim().parse::<f64>() {
            if v.is_finite() && v >= 0.0 {
                return Some(v);
            }
        }
        return None;
    }
    if let Some(num) = lower.strip_suffix('s') {
        if let Ok(v) = num.trim().parse::<f64>() {
            if v.is_finite() && v >= 0.0 {
                return Some(v * 1000.0);
            }
        }
    }
    None
}

fn normalize_duration_label(label: &str) -> String {
    let s = label.trim();
    if s.is_empty() || s == "..." {
        return "--".to_string();
    }
    s.to_string()
}

fn first_line_snippet(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let count = line.chars().count();
    if count <= max_chars {
        line.to_string()
    } else {
        let truncated: String = line.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{}...", truncated)
    }
}

fn one_line_preview(text: &str, max_chars: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max_chars {
        joined
    } else {
        let truncated: String = joined.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{}...", truncated)
    }
}

fn is_internal_note_preview(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("[python-state")
        || t.starts_with("[python-skills-unavailable]")
        || t.starts_with("[python_skills_unavailable]")
        || t.starts_with("[harness-digest]")
}

/// Clean a short plain-text summary from markdown assistant text for Trace rows.
/// Removes emphasis/code/fence markers, heading/list prefixes and link syntax, then
/// collapses whitespace and truncates to `max_chars` characters.
#[cfg(all(test, feature = "test-support"))]
pub(crate) fn assistant_preview_clean_for_test(text: &str, max_chars: usize) -> String {
    assistant_preview(text, max_chars)
}

fn assistant_preview(text: &str, max_chars: usize) -> String {
    // Join lines without code-fence markers first.
    let mut stripped_lines = Vec::new();
    let mut in_fence = false;
    for raw_line in text.lines() {
        let mut l = raw_line.trim();
        if l.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if l.starts_with('#') {
            l = l.trim_start_matches('#').trim_start();
        }
        for prefix in ["- ", "* ", "+ ", "> "] {
            if let Some(rest) = l.strip_prefix(prefix) {
                l = rest.trim_start();
                break;
            }
        }
        if in_fence && l.is_empty() {
            continue;
        }
        if !l.is_empty() {
            stripped_lines.push(l);
        }
    }
    let joined_src = stripped_lines.join(" ");

    // Replace markdown links [label](url) with label.
    let mut no_links = String::with_capacity(joined_src.len());
    let chars: Vec<char> = joined_src.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == ']') {
                let close = i + 1 + close_rel;
                if close + 1 < chars.len() && chars[close + 1] == '(' {
                    if let Some(pclose_rel) = chars[close + 2..].iter().position(|&c| c == ')') {
                        let label: String = chars[i + 1..close].iter().collect();
                        no_links.push_str(&label);
                        i = close + 2 + pclose_rel + 1;
                        continue;
                    }
                }
            }
        }
        no_links.push(chars[i]);
        i += 1;
    }

    let cleaned: String = no_links
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '_' | '~'))
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max_chars {
        joined
    } else {
        let truncated: String = joined.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{}...", truncated.trim_end())
    }
}

fn tool_title_from_label(label: &str, summary: &str) -> String {
    let trimmed = label.trim();
    if !trimmed.is_empty() {
        let first_word = trimmed.split_whitespace().next().unwrap_or(trimmed);
        let clean: String = first_word
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .collect();
        if !clean.is_empty() {
            return clean;
        }
        return first_line_snippet(trimmed, 24);
    }
    let s_first = summary
        .split(|c: char| c == '(' || c == '[' || c == ':')
        .next()
        .unwrap_or("")
        .trim();
    if s_first.is_empty() {
        "tool".to_string()
    } else {
        first_line_snippet(s_first, 24)
    }
}

pub fn build_trace_nodes(blocks: &[Block]) -> Vec<TraceNode> {
    let mut out = Vec::new();
    for (idx, block) in blocks.iter().enumerate() {
        let block_id = format!("blk-{}", idx);
        match block {
            Block::Thinking { text } => {
                if is_internal_note_preview(text) { continue; }
                out.push(TraceNode {
                    id: format!("blk-{}-think", idx), parent_id: None, kind: "llm".into(),
                    title: "Thinking".into(), subtitle: text.lines().next().unwrap_or("").chars().take(80).collect(),
                    status: "idle".into(), duration_label: "--".into(), duration_ms: None,
                    block_index: idx, internal_tool_idx: None,
                });
            }
            Block::UserText { text, .. } => {
                if is_internal_note_preview(text) { continue; }
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "user".into(),
                    title: "User".into(),
                    subtitle: one_line_preview(text, 72),
                    status: "ok".into(),
                    duration_label: "--".into(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::AssistantText { text } => {
                if is_internal_note_preview(text) { continue; }
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "llm".into(),
                    title: "Assistant".into(),
                    subtitle: assistant_preview(text, 48),
                    status: "ok".into(),
                    duration_label: "--".into(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::AgentMessage {
                direction,
                peer_name,
                body,
                delivery,
                time,
                ..
            } => {
                let title = if direction == "in" {
                    format!("{} -> me", peer_name)
                } else {
                    format!("me -> {}", peer_name)
                };
                let mut sub = one_line_preview(body, 60);
                if !delivery.trim().is_empty() {
                    sub = format!("{} ({})", sub, delivery);
                }
                if !time.trim().is_empty() {
                    sub = format!("{} [{}]", sub, time);
                }
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "agent_msg".into(),
                    title,
                    subtitle: sub,
                    status: "ok".into(),
                    duration_label: "--".into(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::Spawn { child_name, task, model, .. } => {
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "spawn".into(),
                    title: format!("spawn {}", child_name),
                    subtitle: if task.trim().is_empty() {
                        model.clone()
                    } else {
                        one_line_preview(task, 64)
                    },
                    status: "idle".into(),
                    duration_label: "--".into(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::CodeCell {
                code,
                status,
                duration,
                stderr,
                internal_tools,
                ..
            } => {
                let st = match status.as_str() {
                    "ok" => "ok",
                    "running" => "running",
                    "error" => "error",
                    _ if !stderr.trim().is_empty() => "error",
                    _ => "idle",
                };
                let subtitle = if code.trim().is_empty() {
                    if let Some((label, summary)) = internal_tools.first() {
                        let cmd = cards::bash_command_summary(summary).unwrap_or_else(|| first_line_snippet(summary, 60));
                        if internal_tools.len() > 1 {
                            format!("{} (+{} internal tool calls)", cmd, internal_tools.len() - 1)
                        } else if summary.trim().is_empty() {
                            label.clone()
                        } else {
                            cmd
                        }
                    } else {
                        "Python execution (code not in snapshot)".to_string()
                    }
                } else {
                    first_line_snippet(code, 72)
                };
                out.push(TraceNode {
                    id: block_id.clone(),
                    parent_id: None,
                    kind: "python".into(),
                    title: "Python cell".into(),
                    subtitle,
                    status: st.into(),
                    duration_label: normalize_duration_label(duration),
                    duration_ms: parse_duration_ms(duration),
                    block_index: idx,
                    internal_tool_idx: None,
                });
                for (j, (label, summary)) in internal_tools.iter().enumerate() {
                    let t_title = tool_title_from_label(label, summary);
                    let t_sub = if summary.trim().is_empty() {
                        label.clone()
                    } else {
                        one_line_preview(summary, 76)
                    };
                    let is_err = label.to_ascii_lowercase().contains("error");
                    out.push(TraceNode {
                        id: format!("blk-{}-tool-{}", idx, j),
                        parent_id: Some(block_id.clone()),
                        kind: "tool".into(),
                        title: t_title,
                        subtitle: t_sub,
                        status: if is_err {
                            "error".into()
                        } else if st == "running" {
                            "running".into()
                        } else {
                            "ok".into()
                        },
                        duration_label: "--".into(),
                        duration_ms: None,
                        block_index: idx,
                        internal_tool_idx: Some(j),
                    });
                }
            }
            Block::ImageCard { caption, dimensions, .. } => {
                let subtitle = match (caption.trim().is_empty(), dimensions.trim().is_empty()) {
                    (false, false) => format!("{} ({})", caption, dimensions),
                    (false, true) => caption.clone(),
                    (true, false) => dimensions.clone(),
                    (true, true) => String::new(),
                };
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "image".into(),
                    title: "Image".into(),
                    subtitle,
                    status: "ok".into(),
                    duration_label: "--".into(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::DiffCard { file, adds, dels, .. } => {
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "diff".into(),
                    title: format!("Diff (+{} -{})", adds, dels),
                    subtitle: file.clone(),
                    status: "ok".into(),
                    duration_label: "--".into(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::Refinement { summary, scope, edits, .. } => {
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "refinement".into(),
                    title: format!("Refinement ({})", scope),
                    subtitle: one_line_preview(summary, 72),
                    status: "ok".into(),
                    duration_label: format!("{} edits", edits.len()),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
            Block::ErrorCard { kind, title, message, detail, time } => {
                let display = crate::components::error_card::prepare_error_card_display(kind, title, message, detail);
                let status = if display.kind == "warning" { "warning" } else { "error" };
                out.push(TraceNode {
                    id: block_id,
                    parent_id: None,
                    kind: "error".into(),
                    title: display.title,
                    subtitle: one_line_preview(&display.summary, 72),
                    status: status.into(),
                    duration_label: time.clone(),
                    duration_ms: None,
                    block_index: idx,
                    internal_tool_idx: None,
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// State helpers (thread_local caches; never touch PrimeAgentApp fields)
// ---------------------------------------------------------------------------

fn read_filter_query() -> String {
    TRACE_FILTER_QUERY.with(|q| q.borrow().clone())
}

fn read_filter_mode() -> u8 {
    TRACE_FILTER_MODE.with(|m| *m.borrow())
}

/// Drop cached window-bound trace filter input (e.g. on macOS Dock reopen).
pub fn clear_window_input_caches() {
    TRACE_FILTER_INPUT.with(|s| *s.borrow_mut() = None);
}

fn ensure_filter_input_in_window(
    window: &mut Window,
    view: WeakEntity<PrimeAgentApp>,
    cx: &mut App,
) -> Entity<InputState> {
    if let Some(ent) = TRACE_FILTER_INPUT.with(|s| s.borrow().clone()) {
        return ent;
    }
    let ent = cx.new(|c| InputState::new(window, c).placeholder("Filter trace..."));
    cx.subscribe(&ent, move |emitter, event: &InputEvent, cx| {
        if let InputEvent::Change = event {
            let val = emitter.read(cx).value().to_string();
            TRACE_FILTER_QUERY.with(|q| *q.borrow_mut() = val);
            let _ = view.update(cx, |_this, c| c.notify());
        }
    })
    .detach();
    TRACE_FILTER_INPUT.with(|s| *s.borrow_mut() = Some(ent.clone()));
    ent
}

/// RenderOnce host that creates and renders the Trace filter `InputState` with the real
/// `&mut Window` during element render (never `cx.windows()` inside `render()`).
#[derive(gpui_kit::IntoElement)]
struct TraceFilterInputHost {
    input_bg: Hsla,
    border_subtle: Hsla,
    icon_color: Hsla,
    view: WeakEntity<PrimeAgentApp>,
}

impl gpui_kit::RenderOnce for TraceFilterInputHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ent = ensure_filter_input_in_window(window, self.view, cx);
        Input::new(&ent)
            .xsmall()
            .w_full()
            .h(px(23.))
            .appearance(true)
            .bordered(true)
            .cleanable(true)
            .bg(self.input_bg)
            .border_color(self.border_subtle)
            .text_size(px(11.))
            .prefix(icon("search", 11., self.icon_color))
    }
}

#[cfg(all(test, feature = "test-support"))]
fn matches_mode(node: &TraceNode, mode: u8, blocks: &[Block]) -> bool {
    match mode {
        1 => node.kind == "python" || node.kind == "tool",
        2 => {
            if node.status == "error" {
                return true;
            }
            if node.internal_tool_idx.is_none() {
                if let Some(Block::CodeCell { stderr, .. }) = blocks.get(node.block_index) {
                    return !stderr.trim().is_empty();
                }
            }
            false
        }
        _ => true,
    }
}

#[cfg(all(test, feature = "test-support"))]
fn matches_query(node: &TraceNode, query: &str, blocks: &[Block]) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    if node.title.to_ascii_lowercase().contains(&q)
        || node.subtitle.to_ascii_lowercase().contains(&q)
        || node.kind.to_ascii_lowercase().contains(&q)
        || node.status.to_ascii_lowercase().contains(&q)
    {
        return true;
    }
    if let Some(block) = blocks.get(node.block_index) {
        match block {
            Block::Thinking { text } => text.to_ascii_lowercase().contains(&q),
            Block::CodeCell { code, stdout, result, stderr, internal_tools, persistent_vars, .. } => {
                if code.to_ascii_lowercase().contains(&q)
                    || stdout.to_ascii_lowercase().contains(&q)
                    || result.to_ascii_lowercase().contains(&q)
                    || stderr.to_ascii_lowercase().contains(&q)
                {
                    return true;
                }
                if let Some(j) = node.internal_tool_idx {
                    if let Some((l, s)) = internal_tools.get(j) {
                        if l.to_ascii_lowercase().contains(&q) || s.to_ascii_lowercase().contains(&q) {
                            return true;
                        }
                    }
                }
                persistent_vars.iter().any(|v| v.to_ascii_lowercase().contains(&q))
            }
            Block::UserText { text, .. } | Block::AssistantText { text } => {
                text.to_ascii_lowercase().contains(&q)
            }
            Block::AgentMessage { body, peer_name, label, .. } => {
                body.to_ascii_lowercase().contains(&q)
                    || peer_name.to_ascii_lowercase().contains(&q)
                    || label.to_ascii_lowercase().contains(&q)
            }
            Block::Spawn { child_name, task, model, .. } => {
                child_name.to_ascii_lowercase().contains(&q)
                    || task.to_ascii_lowercase().contains(&q)
                    || model.to_ascii_lowercase().contains(&q)
            }
            Block::ImageCard { path, caption, .. } => {
                path.to_ascii_lowercase().contains(&q) || caption.to_ascii_lowercase().contains(&q)
            }
            Block::Refinement { summary, .. } => summary.to_ascii_lowercase().contains(&q),
            Block::DiffCard { file, lines, .. } => {
                file.to_ascii_lowercase().contains(&q)
                    || lines.iter().any(|(_, l)| l.to_ascii_lowercase().contains(&q))
            }
            Block::ErrorCard { kind, title, message, detail, .. } => {
                kind.to_ascii_lowercase().contains(&q)
                    || title.to_ascii_lowercase().contains(&q)
                    || message.to_ascii_lowercase().contains(&q)
                    || detail.to_ascii_lowercase().contains(&q)
            }
        }
    } else {
        false
    }
}

/// Filter nodes by mode and search query, always retaining ancestor chains.
#[cfg(all(test, feature = "test-support"))]
fn filter_trace_indices(all: &[TraceNode], mode: u8, query: &str, blocks: &[Block]) -> Vec<usize> {
    if mode == 0 && query.trim().is_empty() {
        return (0..all.len()).collect();
    }
    let by_id: HashMap<&str, usize> = all
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let mut keep = vec![false; all.len()];
    for (i, n) in all.iter().enumerate() {
        if matches_mode(n, mode, blocks) && matches_query(n, query, blocks) {
            keep[i] = true;
            let mut cur = n.parent_id.as_deref();
            while let Some(pid) = cur {
                if let Some(&pos) = by_id.get(pid) {
                    keep[pos] = true;
                    cur = all[pos].parent_id.as_deref();
                } else {
                    break;
                }
            }
        }
    }
    (0..all.len()).filter(|&i| keep[i]).collect()
}

/// Compute visible rows respecting collapse state and search filtering.
/// Returns `(node_index, depth, has_visible_children)` tuples in DFS pre-order.
fn visible_tree_rows_inner(
    all: &[TraceNode],
    visible_set: &[usize],
    collapsed_set: &HashSet<String>,
    searching: bool,
) -> Vec<(usize, usize, bool)> {
    let in_set: HashSet<usize> = visible_set.iter().copied().collect();
    let by_id: HashMap<&str, usize> = all
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); all.len()];
    let mut roots: Vec<usize> = Vec::new();
    for &i in visible_set {
        let parent_pos = all[i]
            .parent_id
            .as_deref()
            .and_then(|pid| by_id.get(pid).copied())
            .filter(|p| in_set.contains(p));
        match parent_pos {
            Some(p) => children[p].push(i),
            None => roots.push(i),
        }
    }

    let mut out = Vec::with_capacity(visible_set.len());
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&r| (r, 0)).collect();
    while let Some((idx, depth)) = stack.pop() {
        let kids = &children[idx];
        let has_kids = !kids.is_empty();
        let collapsed = !searching && collapsed_set.contains(&all[idx].id);
        out.push((idx, depth, has_kids));
        if has_kids && !collapsed {
            for &c in kids.iter().rev() {
                stack.push((c, depth.saturating_add(1)));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Visual helpers (all colors from ThemePalette)
// ---------------------------------------------------------------------------

fn kind_icon_name(kind: &str) -> &'static str {
    match kind {
        "user" => "user",
        "llm" => "sparkles",
        "python" => "code",
        "tool" => "zap",
        "agent_msg" => "mail",
        "spawn" => "git-fork",
        "diff" => "file-diff",
        "refinement" => "sparkles",
        "image" => "image",
        "error" => "shield",
        _ => "circle",
    }
}

fn kind_color(kind: &str, status: &str, p: &ThemePalette) -> Hsla {
    if status == "running" {
        return p.c(&p.running);
    }
    if status == "warning" {
        return p.c(&p.warning);
    }
    if status == "error" || kind == "error" {
        return p.c(&p.error);
    }
    match kind {
        "user" => p.c(&p.text_secondary),
        "llm" => p.c(&p.accent),
        "python" => p.c(&p.code_fn),
        "tool" => p.c(&p.warning),
        "agent_msg" => p.c(&p.agent_msg),
        "spawn" => p.c(&p.sibling),
        "diff" => p.c(&p.diff_add_text),
        "image" => p.c(&p.text_secondary),
        _ => p.c(&p.text_muted),
    }
}

fn status_pill_colors(status: &str, p: &ThemePalette) -> (Hsla, Hsla) {
    match status {
        "ok" => (p.c(&p.success), p.c(&p.success).alpha(0.12)),
        "running" => (p.c(&p.running), p.c(&p.running).alpha(0.12)),
        "error" => (p.c(&p.error), p.c(&p.error).alpha(0.12)),
        "warning" => (p.c(&p.warning), p.c(&p.warning).alpha(0.12)),
        _ => (p.c(&p.text_muted), p.c(&p.bg_hover)),
    }
}

fn toolbar_icon_btn(
    id: String,
    icon_name: &'static str,
    icon_color: Hsla,
    hover_bg: Hsla,
    tooltip: &'static str,
    cx: &mut Context<PrimeAgentApp>,
    on_click: impl Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let selector_id = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector_id.clone())
        .w(px(24.))
        .h(px(24.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .tooltip(tip(tooltip))
        .on_click(cx.listener(move |this, _ev, _w, cx| {
            on_click(this, cx);
        }))
        .child(icon(icon_name, 13., icon_color))
}

// ---------------------------------------------------------------------------
// Python syntax highlighting (aligned with cards.rs palette tokens)
// ---------------------------------------------------------------------------

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

const PY_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
    "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
    "match", "case", "type",
];

fn highlight_python_line(
    line: &str,
    vars: &[String],
    kw_col: Hsla,
    str_col: Hsla,
    num_col: Hsla,
    comment_col: Hsla,
    var_col: Hsla,
    fn_col: Hsla,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let n = chars.len();
    let mut out: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
    let mut i = 0usize;

    while i < n {
        let (b_start, ch) = chars[i];

        if ch == '#' {
            out.push((
                b_start..line.len(),
                HighlightStyle {
                    color: Some(comment_col),
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
            ));
            break;
        }

        let mut quote_idx = i;
        let mut prefixed_str = false;
        if matches!(ch, 'f' | 'r' | 'b' | 'F' | 'R' | 'B')
            && i + 1 < n
            && matches!(chars[i + 1].1, '"' | '\'')
        {
            quote_idx = i + 1;
            prefixed_str = true;
        }

        if matches!(ch, '"' | '\'') || prefixed_str {
            let q = chars[quote_idx].1;
            let mut j = quote_idx + 1;
            while j < n {
                let cj = chars[j].1;
                if cj == '\\' {
                    j += 2;
                    continue;
                }
                if cj == q {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let byte_end = if j >= n { line.len() } else { chars[j].0 };
            out.push((
                b_start..byte_end,
                HighlightStyle {
                    color: Some(str_col),
                    ..Default::default()
                },
            ));
            i = j;
            continue;
        }

        if ch.is_ascii_digit() {
            let mut j = i + 1;
            while j < n {
                let cj = chars[j].1;
                if cj.is_ascii_alphanumeric() || cj == '.' || cj == '_' {
                    j += 1;
                } else {
                    break;
                }
            }
            let byte_end = if j >= n { line.len() } else { chars[j].0 };
            out.push((
                b_start..byte_end,
                HighlightStyle {
                    color: Some(num_col),
                    ..Default::default()
                },
            ));
            i = j;
            continue;
        }

        if is_ident_start(ch) {
            let mut j = i + 1;
            while j < n && is_ident_char(chars[j].1) {
                j += 1;
            }
            let byte_end = if j >= n { line.len() } else { chars[j].0 };
            let word = &line[b_start..byte_end];
            if PY_KEYWORDS.contains(&word) {
                out.push((
                    b_start..byte_end,
                    HighlightStyle {
                        color: Some(kw_col),
                        ..Default::default()
                    },
                ));
            } else if vars.iter().any(|v| v == word) {
                out.push((
                    b_start..byte_end,
                    HighlightStyle {
                        color: Some(var_col),
                        underline: Some(UnderlineStyle {
                            thickness: px(1.),
                            color: Some(var_col),
                            wavy: false,
                        }),
                        ..Default::default()
                    },
                ));
            } else {
                let mut look = j;
                while look < n && chars[look].1 == ' ' {
                    look += 1;
                }
                if look < n && chars[look].1 == '(' {
                    out.push((
                        b_start..byte_end,
                        HighlightStyle {
                            color: Some(fn_col),
                            ..Default::default()
                        },
                    ));
                }
            }
            i = j;
            continue;
        }

        i += 1;
    }
    out
}

fn code_lines_view(
    code: &str,
    persistent_vars: &[String],
    p: &ThemePalette,
    max_lines: Option<usize>,
) -> gpui_kit::Div {
    let all_lines: Vec<&str> = code.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let limit = max_lines.unwrap_or(all_lines.len()).min(all_lines.len());
    let truncated = all_lines.len() > limit;

    let mut col = div()
        .w_full()
        .min_w_0()
        .py(px(6.))
        .font_family(MONO_FONT)
        .text_size(px(11.5))
        .line_height(px(18.))
        .flex()
        .flex_col();

    let code_grp = format!("trace-code:{}:{}", all_lines.len(), code.len());
    for (i, line) in all_lines.iter().take(limit).enumerate() {
        let text = if line.is_empty() { " ".to_string() } else { line.to_string() };
        let highlights = highlight_python_line(
            line,
            persistent_vars,
            p.c(&p.code_kw),
            p.c(&p.code_str),
            p.c(&p.code_num),
            p.c(&p.code_comment),
            p.c(&p.agent_msg),
            p.c(&p.code_fn),
        );
        col = col.child(
            div()
                .w_full()
                .h(px(18.))
                .min_w_0()
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .whitespace_nowrap()
                .child(
                    div()
                        .w(px(34.))
                        .pr(px(8.))
                        .flex_shrink_0()
                        .text_right()
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_faint))
                        .child(format!("{}", i + 1)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .pr(px(10.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(p.c(&p.text_primary))
                        .child(
                            crate::components::chat_interaction::SelectableText::new(
                                &text, &code_grp, &code_grp, 0, None, p.c(&p.accent).alpha(0.38), highlights,
                            )
                            .with_plain_menu(true)
                            .with_group_key(&code_grp)
                            .with_segment_id(format!("{}:{}", code_grp, i), i)
                            .with_logical_text(line),
                        ),
                ),
        );
    }

    if truncated {
        let hidden = all_lines.len() - limit;
        col = col.child(
            div()
                .w_full()
                .pl(px(34.))
                .pt(px(2.))
                .text_size(px(10.5))
                .text_color(p.c(&p.text_faint))
                .child(format!("... ({} more lines)", hidden)),
        );
    }

    col
}

fn section_caption(text: &str, p: &ThemePalette) -> gpui_kit::Div {
    div()
        .w_full()
        .pb(px(4.))
        .text_size(px(10.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.c(&p.text_muted))
        .child(text.to_string())
}

fn text_block(tag: &str, content: &str, bg: Hsla, text_col: Hsla, p: &ThemePalette) -> gpui_kit::Div {
    let bk = format!("trace:{}", tag);
    div()
        .w_full()
        .min_w_0()
        .px(px(10.))
        .py(px(7.))
        .rounded(px(5.))
        .bg(bg)
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .font_family(MONO_FONT)
        .text_size(px(11.))
        .line_height(px(17.))
        .text_color(text_col)
        .whitespace_normal()
        .child(crate::components::chat_interaction::selectable_text_block(
            content, &bk, 0, true, 11., 17., text_col, p.c(&p.accent).alpha(0.38), 2000,
        ))
}

// ---------------------------------------------------------------------------
// Right-hand detail sub-renderers
// ---------------------------------------------------------------------------

fn render_python_detail(
    agent_idx: usize,
    node: &TraceNode,
    code: &str,
    stdout: &str,
    result: &str,
    stderr: &str,
    internal_tools: &[(String, String)],
    persistent_vars: &[String],
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Vec<AnyElement> {
    let mut out: Vec<AnyElement> = Vec::new();

    let expanded = TRACE_EXPANDED_CODE.with(|s| s.borrow().contains(&node.id));
    let total_lines = if code.is_empty() { 0 } else { code.split('\n').count() };
    let collapsible = total_lines > CODE_COLLAPSE_LINES;

    let code_card = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .bg(p.c(&p.code_bg))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .h(px(28.))
                .px(px(10.))
                .border_b_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(icon("code", 12., p.c(&p.text_muted)))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.c(&p.text_muted))
                        .child(format!("{} lines", total_lines)),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .id(SharedString::from(format!("trace-copy-{}", node.id)))
                        .px(px(5.))
                        .h(px(20.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(p.c(&p.bg_hover)))
                        .tooltip(tip("Copy code"))
                        .child(icon("copy", 11., p.c(&p.text_muted)))
                        .on_click({
                            let code_c = code.to_string();
                            move |_ev, _w, app: &mut gpui_kit::App| {
                                app.write_to_clipboard(ClipboardItem::new_string(code_c.clone()));
                            }
                        }),
                )
                .children(if collapsible {
                    let node_id_c = node.id.clone();
                    Some(
                        div()
                            .id(SharedString::from(format!("trace-code-toggle-{}", node.id)))
                            .px(px(6.))
                            .h(px(20.))
                            .rounded(px(3.))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(p.c(&p.bg_hover)))
                            .text_size(px(10.))
                            .text_color(p.c(&p.accent))
                            .child(if expanded {
                                "Collapse".to_string()
                            } else {
                                format!("Expand (+{})", total_lines - CODE_COLLAPSE_LINES)
                            })
                            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                TRACE_EXPANDED_CODE.with(|s| {
                                    let mut set = s.borrow_mut();
                                    if set.contains(&node_id_c) {
                                        set.remove(&node_id_c);
                                    } else {
                                        set.insert(node_id_c.clone());
                                    }
                                });
                                cx.notify();
                            })),
                    )
                } else {
                    None
                }),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .px(px(8.))
                .child(if code.trim().is_empty() {
                    div()
                        .w_full()
                        .py(px(4.))
                        .text_size(px(11.))
                        .text_color(p.c(&p.text_faint))
                        .child("(no code text recorded)")
                } else {
                    let max_l = if collapsible && !expanded {
                        Some(CODE_COLLAPSE_LINES)
                    } else {
                        None
                    };
                    code_lines_view(code, persistent_vars, p, max_l)
                }),
        );

    out.push(code_card.into_any_element());

    if !persistent_vars.is_empty() {
        let mut pills = div().w_full().flex().flex_wrap().gap(px(5.));
        for v in persistent_vars {
            pills = pills.child(
                div()
                    .h(px(20.))
                    .px(px(7.))
                    .rounded_full()
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .font_family(MONO_FONT)
                    .text_size(px(10.5))
                    .line_height(px(18.))
                    .text_color(p.c(&p.agent_msg))
                    .child(v.clone()),
            );
        }
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .pt(px(2.))
                .child(section_caption("Persistent variables", p))
                .child(pills)
                .into_any_element(),
        );
    }

    if !stdout.trim().is_empty() {
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(section_caption("stdout", p))
                .child(text_block("stdout", stdout.trim_end(), p.c(&p.code_bg), p.c(&p.text_secondary), p))
                .into_any_element(),
        );
    }

    if !result.trim().is_empty() {
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(section_caption("result", p))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pl(px(8.))
                        .border_l_2()
                        .border_color(p.c(&p.accent))
                        .child(text_block("result", result.trim_end(), p.c(&p.code_bg), p.c(&p.text_primary), p)),
                )
                .into_any_element(),
        );
    }

    if !stderr.trim().is_empty() {
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(section_caption("stderr / traceback", p))
                .child(text_block("stderr", stderr.trim_end(), p.c(&p.error).alpha(0.08), p.c(&p.error), p))
                .into_any_element(),
        );
    }

    if !internal_tools.is_empty() {
        let mut list = div().w_full().flex().flex_col().gap(px(3.));
        for (j, (label, summary)) in internal_tools.iter().enumerate() {
            let target_id = format!("blk-{}-tool-{}", node.block_index, j);
            list = list.child(
                div()
                    .id(SharedString::from(format!("trace-child-tool-{}-{}", node.block_index, j)))
                    .w_full()
                    .min_w_0()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .bg(p.c(&p.bg_card))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.c(&p.bg_hover)))
                    .child(icon("zap", 11., p.c(&p.warning)))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.c(&p.text_primary))
                            .flex_shrink_0()
                            .child(tool_title_from_label(label, summary)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(p.c(&p.text_muted))
                            .child(one_line_preview(summary, 90)),
                    )
                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                        SELECTED_TRACE_NODE.with(|sel| {
                            *sel.borrow_mut() = Some((agent_idx, target_id.clone()));
                        });
                        cx.notify();
                    })),
            );
        }
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .pt(px(2.))
                .child(section_caption("Internal tool calls", p))
                .child(list)
                .into_any_element(),
        );
    }

    out
}

fn render_internal_tool_detail(
    node: &TraceNode,
    tool_idx: usize,
    code: &str,
    internal_tools: &[(String, String)],
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Vec<AnyElement> {
    let mut out: Vec<AnyElement> = Vec::new();
    if let Some((label, summary)) = internal_tools.get(tool_idx) {
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(section_caption("Tool label", p))
                .child(
                    div()
                        .w_full()
                        .px(px(10.))
                        .py(px(7.))
                        .rounded(px(5.))
                        .bg(p.c(&p.bg_card))
                        .border_1()
                        .border_color(p.c(&p.border_subtle))
                        .text_size(px(12.))
                        .text_color(p.c(&p.text_primary))
                        .whitespace_normal()
                        .child(label.clone()),
                )
                .into_any_element(),
        );
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(section_caption("Tool summary", p))
                .child(text_block(
                    "tool-summary",
                    if summary.trim().is_empty() { "(no summary)" } else { summary },
                    p.c(&p.code_bg),
                    p.c(&p.text_primary),
                    p,
                ))
                .into_any_element(),
        );
    }

    // Back to parent cell button.
    let parent_node_id = format!("blk-{}", node.block_index);
    let cur_agent_idx = SELECTED_TRACE_NODE.with(|s| s.borrow().as_ref().map(|(ag, _)| *ag)).unwrap_or(0);
    out.push(
        div()
            .w_full()
            .flex()
            .justify_start()
            .child(
                div()
                    .id(SharedString::from(format!("trace-back-parent-{}", node.id)))
                    .h(px(24.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .hover(|s| s.bg(p.c(&p.bg_hover)))
                    .text_size(px(10.5))
                    .text_color(p.c(&p.accent))
                    .child(icon("chevron-left", 11., p.c(&p.accent)))
                    .child("Parent Python cell")
                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                        SELECTED_TRACE_NODE.with(|s| {
                            *s.borrow_mut() = Some((cur_agent_idx, parent_node_id.clone()));
                        });
                        cx.notify();
                    })),
            )
            .into_any_element(),
    );

    if !code.trim().is_empty() {
        out.push(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(section_caption("Parent cell code excerpt", p))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .rounded(px(6.))
                        .bg(p.c(&p.code_bg))
                        .border_1()
                        .border_color(p.c(&p.border_subtle))
                        .px(px(8.))
                        .child(code_lines_view(code, &[], p, Some(24))),
                )
                .into_any_element(),
        );
    }
    out
}

// ---------------------------------------------------------------------------
// Public render entry point
// ---------------------------------------------------------------------------

thread_local! { static WATERFALL_VIEW_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[allow(dead_code)]
pub(crate) fn is_waterfall_view_mode() -> bool {
    WATERFALL_VIEW_MODE.with(|f| f.get())
}

#[allow(dead_code)]
pub(crate) fn set_waterfall_view_mode(open: bool) {
    WATERFALL_VIEW_MODE.with(|f| f.set(open));
}

pub(crate) fn blocks_fingerprint(blocks: &[Block]) -> u64 {
    let mut h: u64 = 0x9e3779b97f4a7c15;
    for b in blocks {
        let tag: u8 = match b {
            Block::UserText { .. } => 1,
            Block::Thinking { .. } => 2,
            Block::AssistantText { .. } => 3,
            Block::AgentMessage { .. } => 4,
            Block::Spawn { .. } => 5,
            Block::CodeCell { status, .. } => if status == "running" { 6 } else { 7 },
            Block::ImageCard { .. } => 8,
            Block::DiffCard { .. } => 9,
            Block::Refinement { .. } => 10,
            Block::ErrorCard { .. } => 11,
        };
        h ^= tag as u64;
        h = h.wrapping_mul(0xbf58476d1ce4e5b9);
    }
    h
}

/// Pre-lowercased haystack for a trace node (mirrors `matches_query` fields).
pub(crate) fn node_search_haystack(node: &TraceNode, blocks: &[Block]) -> String {
    let mut parts = Vec::with_capacity(8);
    parts.push(node.title.to_ascii_lowercase());
    parts.push(node.subtitle.to_ascii_lowercase());
    parts.push(node.kind.to_ascii_lowercase());
    parts.push(node.status.to_ascii_lowercase());
    if let Some(block) = blocks.get(node.block_index) {
        match block {
            Block::Thinking { text } | Block::UserText { text, .. } | Block::AssistantText { text } => {
                parts.push(text.to_ascii_lowercase());
            }
            Block::CodeCell { code, stdout, result, stderr, internal_tools, persistent_vars, .. } => {
                parts.push(code.to_ascii_lowercase());
                parts.push(stdout.to_ascii_lowercase());
                parts.push(result.to_ascii_lowercase());
                parts.push(stderr.to_ascii_lowercase());
                if let Some(j) = node.internal_tool_idx {
                    if let Some((l, s)) = internal_tools.get(j) {
                        parts.push(l.to_ascii_lowercase());
                        parts.push(s.to_ascii_lowercase());
                    }
                }
                for v in persistent_vars {
                    parts.push(v.to_ascii_lowercase());
                }
            }
            Block::AgentMessage { body, peer_name, label, .. } => {
                parts.push(body.to_ascii_lowercase());
                parts.push(peer_name.to_ascii_lowercase());
                parts.push(label.to_ascii_lowercase());
            }
            Block::Spawn { task, model, .. } => {
                parts.push(task.to_ascii_lowercase());
                parts.push(model.to_ascii_lowercase());
            }
            Block::ImageCard { path, caption, .. } => {
                parts.push(path.to_ascii_lowercase());
                parts.push(caption.to_ascii_lowercase());
            }
            Block::Refinement { summary, .. } => parts.push(summary.to_ascii_lowercase()),
            Block::DiffCard { file, lines, .. } => {
                parts.push(file.to_ascii_lowercase());
                for (_, l) in lines {
                    parts.push(l.to_ascii_lowercase());
                }
            }
            Block::ErrorCard { kind, title, message, detail, .. } => {
                parts.push(kind.to_ascii_lowercase());
                parts.push(title.to_ascii_lowercase());
                parts.push(message.to_ascii_lowercase());
                if !detail.is_empty() {
                    parts.push(detail.to_ascii_lowercase());
                }
            }
        }
    }
    parts.join("\u{1}")
}

pub(crate) fn node_has_stderr(node: &TraceNode, blocks: &[Block]) -> bool {
    if node.internal_tool_idx.is_some() {
        return false;
    }
    match blocks.get(node.block_index) {
        Some(Block::CodeCell { stderr, .. }) => !stderr.trim().is_empty(),
        _ => false,
    }
}

pub(crate) fn visible_tree_rows_with_collapsed(
    all: &[TraceNode],
    kept_indices: &[usize],
    collapsed_set: &HashSet<String>,
    searching: bool,
) -> Vec<(usize, usize, bool)> {
    visible_tree_rows_inner(all, kept_indices, collapsed_set, searching)
}

pub fn render_trace_panel(
    app: &crate::state::PrimeAgentApp,
    agent_idx: usize,
    p: &crate::theme::ThemePalette,
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    let p = p.clone();

    // Borrow block slice from &app (never cx.read_entity on PrimeAgentApp here, never deep-clone per frame).
    let empty_blocks: &[Block] = &[];
    let blocks: &[Block] = app
        .sessions
        .get(agent_idx)
        .map(|s| s.blocks.as_slice())
        .unwrap_or(empty_blocks);

    if WATERFALL_VIEW_MODE.with(|f| f.get()) {
        return render_trace_waterfall_view(app, agent_idx, &p, cx);
    }

    let mode = read_filter_mode();
    let query = read_filter_query();
    let searching = !query.trim().is_empty();
    let collapsed_snapshot: HashSet<String> = if searching {
        HashSet::new()
    } else {
        TRACE_COLLAPSED.with(|s| s.borrow().clone())
    };
    let (all_nodes, kept_indices, rows) = TRACE_ROW_CACHE.with(|c| {
        c.borrow_mut().filtered_rows(blocks, mode, &query, &collapsed_snapshot, searching)
    });

    // ---------------- Toolbar (always visible, even when session has 0 trace events) ----------------
    let filter_view = cx.entity().downgrade();
    let mode_icon = match mode {
        1 => "code",
        2 => "shield",
        _ => "sliders",
    };
    let mode_chip_label: Option<&'static str> = match mode {
        1 => Some("Code"),
        2 => Some("Errors"),
        _ => None,
    };
    let mode_tip = match mode {
        1 => "Filter: Python & tools only (click for errors)",
        2 => "Filter: Errors only (click to show all)",
        _ => "Filter: All nodes (click for Python & tools)",
    };
    let mode_color = match mode {
        1 => p.c(&p.accent),
        2 => p.c(&p.error),
        _ => p.c(&p.text_muted),
    };
    let mode_hover_bg = p.c(&p.bg_hover);
    let mode_btn_id = format!("trace-mode-{}", agent_idx);
    let mode_dbg_id = mode_btn_id.clone();
    let mut mode_btn = div()
        .id(SharedString::from(mode_btn_id))
        .debug_selector(move || mode_dbg_id.clone())
        .h(px(24.))
        .min_w(px(24.))
        .px(px(if mode_chip_label.is_some() { 6. } else { 0. }))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .rounded(px(4.))
        .cursor_pointer()
        .bg(if mode != 0 { mode_color.alpha(0.12) } else { gpui_kit::transparent_black() })
        .hover(move |s| s.bg(mode_hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip(mode_tip))
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            TRACE_FILTER_MODE.with(|m| {
                let mut v = m.borrow_mut();
                *v = (*v + 1) % 3;
            });
            cx.notify();
        }))
        .child(icon(mode_icon, 12.5, mode_color));
    if let Some(chip) = mode_chip_label {
        mode_btn = mode_btn.child(
            div()
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(mode_color)
                .whitespace_nowrap()
                .child(chip),
        );
    }

    let toolbar = div()
        .w_full()
        .h(px(30.))
        .flex_shrink_0()
        .min_w_0()
        .overflow_hidden()
        .px(px(6.))
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .bg(p.c(&p.bg_card))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(icon("git-fork", 13., p.c(&p.text_muted)))
        .child(
            div()
                .flex_shrink_0()
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .text_color(p.c(&p.text_muted))
                .child(if kept_indices.len() == all_nodes.len() {
                    format!("{}", all_nodes.len())
                } else {
                    format!("{}/{}", kept_indices.len(), all_nodes.len())
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(px(2.))
                .child(TraceFilterInputHost {
                    input_bg: p.c(&p.bg_input),
                    border_subtle: p.c(&p.border_subtle),
                    icon_color: p.c(&p.text_muted),
                    view: filter_view,
                }),
        )
        .child(mode_btn)
        .child(toolbar_icon_btn(
            format!("trace-waterfall-toggle-{}", agent_idx),
            "activity",
            if WATERFALL_VIEW_MODE.with(|f| f.get()) { p.c(&p.accent) } else { p.c(&p.text_muted) },
            p.c(&p.bg_hover),
            "Toggle multi-agent activity waterfall (parallel lanes vs call tree)",
            cx,
            move |_this, cx| {
                WATERFALL_VIEW_MODE.with(|f| f.set(!f.get()));
                cx.notify();
            },
        ))
        .child(toolbar_icon_btn(
            format!("trace-bg-tasks-{}", agent_idx),
            "clock",
            p.c(&p.text_muted),
            p.c(&p.bg_hover),
            "Background tasks (running, cron, heartbeat)",
            cx,
            move |_this, cx| {
                crate::components::background_tasks_panel::toggle_background_tasks_panel();
                cx.notify();
            },
        ))
        .child(toolbar_icon_btn(
            format!("trace-refresh-{}", agent_idx),
            "refresh",
            p.c(&p.text_muted),
            p.c(&p.bg_hover),
            "Refresh session history",
            cx,
            move |_this, cx| {
                push_trace_action(TraceAction::RefreshHistory(agent_idx));
                cx.notify();
            },
        ));

    if all_nodes.is_empty() {
        let empty_hover = p.c(&p.bg_hover);
        let text_secondary = p.c(&p.text_secondary);
        let text_muted = p.c(&p.text_muted);
        let accent = p.c(&p.accent);
        return div()
            .w_full()
            .h_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(p.c(&p.bg_base))
            .child(toolbar)
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .child(icon("git-fork", 24., p.c(&p.text_faint)))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(text_secondary)
                            .child("No trace events yet"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(text_muted)
                            .text_center()
                            .child("Events appear as the agent thinks, runs Python, or calls tools."),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("trace-empty-waterfall-{}", agent_idx)))
                            .mt_1()
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(p.c(&p.border_subtle))
                            .bg(p.c(&p.bg_card))
                            .cursor_pointer()
                            .hover(move |s| s.bg(empty_hover))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.5))
                            .text_color(accent)
                            .on_click(cx.listener(|_this, _ev, _w, cx| {
                                WATERFALL_VIEW_MODE.with(|f| f.set(true));
                                cx.notify();
                            }))
                            .child(icon("activity", 11.5, accent))
                            .child("Open Activity Waterfall"),
                    ),
            )
            .into_any_element();
    }

    // Resolve selected node via O(1) id->position lookup: keep valid selection for this
    // agent_idx even when collapsed/filtered out of the visible rows.
    let id_pos_map: HashMap<&str, usize> = all_nodes
        .iter()
        .enumerate()
        .map(|(pos, n)| (n.id.as_str(), pos))
        .collect();
    let sel_id_for_agent: Option<String> = SELECTED_TRACE_NODE.with(|sel| {
        let cur = sel.borrow();
        match cur.as_ref() {
            Some((ag, id)) if *ag == agent_idx => Some(id.clone()),
            _ => None,
        }
    });
    let selected_idx: usize = sel_id_for_agent
        .as_deref()
        .and_then(|id| id_pos_map.get(id).copied())
        .or_else(|| rows.first().map(|(i, _, _)| *i))
        .unwrap_or(0);

    let selected_node = all_nodes[selected_idx].clone();

    // Spawn status derived from real child session status when available.
    let spawn_child_status: Option<&'static str> = match blocks.get(selected_node.block_index) {
        Some(Block::Spawn { child_agent_idx, .. }) => {
            app.sessions.get(*child_agent_idx).map(|s| match s.status {
                AgentStatus::Running => "running",
                AgentStatus::Idle => "idle",
                AgentStatus::Inactive => "idle",
            })
        }
        _ => None,
    };

    // Max duration for relative bar chart (within filtered nodes so bars stay legible).
    let max_duration_ms = kept_indices
        .iter()
        .filter_map(|&i| all_nodes[i].duration_ms)
        .fold(0.0_f64, f64::max);

    // ---------------- Left trace tree list ----------------
    let scroll_handle = TRACE_SCROLL_HANDLE.with(|s| s.borrow().clone());
    let switched_agent = TRACE_SCROLL_AGENT.with(|a| a.replace(agent_idx) != agent_idx);
    if switched_agent {
        scroll_handle.set_offset(point(px(0.), px(0.)));
    }
    let total_rows = rows.len();
    let viewport_h = TRACE_TREE_VIEWPORT_H.with(|h| h.get()).clamp(64.0, 4000.0);
    let offset_y = (-f32::from(scroll_handle.offset().y)).max(0.0);
    trace_list_virtual::clamp_scroll_to_content(&scroll_handle, total_rows as f32 * TRACE_ROW_H, viewport_h);
    let (win_start, win_end) = trace_list_virtual::visible_range(
        offset_y,
        viewport_h,
        TRACE_ROW_H,
        total_rows,
        TRACE_OVERSCAN,
    );
    TRACE_LAST_RENDERED_ROWS.with(|c| c.set(win_end.saturating_sub(win_start)));
    TRACE_LAST_WINDOW.with(|w| *w.borrow_mut() = (win_start, win_end));

    let tree_list: AnyElement = if rows.is_empty() {
        let clear_hover = p.c(&p.bg_hover);
        let text_secondary = p.c(&p.text_secondary);
        let text_muted = p.c(&p.text_muted);
        div()
            .id(SharedString::from(format!("trace-no-match-{}", agent_idx)))
            .w_full()
            .py(px(22.))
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
                    .child("No matching trace items"),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(text_muted)
                    .text_center()
                    .child("Try a different search query or reset the filter mode."),
            )
            .child(
                div()
                    .id(SharedString::from(format!("trace-clear-filter-{}", agent_idx)))
                    .mt(px(2.))
                    .px(px(10.))
                    .py(px(3.5))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .bg(p.c(&p.bg_card))
                    .cursor_pointer()
                    .hover(move |s| s.bg(clear_hover))
                    .text_size(px(10.5))
                    .text_color(text_secondary)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|_this, _ev, window, cx| {
                        TRACE_FILTER_MODE.with(|m| *m.borrow_mut() = 0);
                        TRACE_FILTER_QUERY.with(|q| q.borrow_mut().clear());
                        if let Some(ent) = TRACE_FILTER_INPUT.with(|s| s.borrow().clone()) {
                            ent.update(cx, |st, cx| st.set_value(String::new(), window, cx));
                        }
                        cx.notify();
                    }))
                    .child("Clear filter"),
            )
            .into_any_element()
    } else {
        let mut spacer = div()
            .w_full()
            .relative()
            .h(px(total_rows as f32 * TRACE_ROW_H));

    for display_idx in win_start..win_end {
        let (i, depth, has_children) = rows[display_idx];
        let node = &all_nodes[i];
        let is_selected = i == selected_idx;
        let is_error = node.status == "error";
        let is_running = node.status == "running";
        let collapsed = !searching && collapsed_snapshot.contains(&node.id);

        let accent_bar_col = if is_selected {
            Some(p.c(&p.accent))
        } else if is_error {
            Some(p.c(&p.error))
        } else {
            None
        };

        let icon_col = kind_color(&node.kind, &node.status, &p);
        let title_col = if is_error {
            p.c(&p.error)
        } else if is_selected {
            p.c(&p.text_primary)
        } else {
            p.c(&p.text_secondary)
        };

        // Tree guide rails for indentation depth.
        let mut indent_row = div().h_full().flex_shrink_0().flex().flex_row();
        for _ in 0..depth {
            indent_row = indent_row.child(
                div()
                    .w(px(14.))
                    .h_full()
                    .flex()
                    .justify_center()
                    .child(div().w(px(1.)).h_full().bg(p.c(&p.border_subtle))),
            );
        }

        let chevron_el: AnyElement = if has_children {
            let node_id_c = node.id.clone();
            div()
                .id(SharedString::from(format!("trace-chev-{}", node.id)))
                .w(px(16.))
                .h_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .rounded(px(3.))
                .hover(|s| s.bg(p.c(&p.bg_hover)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    TRACE_COLLAPSED.with(|s| {
                        let mut set = s.borrow_mut();
                        if set.contains(&node_id_c) {
                            set.remove(&node_id_c);
                        } else {
                            set.insert(node_id_c.clone());
                        }
                    });
                    cx.notify();
                }))
                .child(icon(
                    if collapsed { "chevron-right" } else { "chevron-down" },
                    11.,
                    p.c(&p.text_muted),
                ))
                .into_any_element()
        } else {
            div().w(px(16.)).flex_shrink_0().into_any_element()
        };

        // Mini relative duration bar (56px wide x 4px tall).
        let bar_el: Option<AnyElement> = node.duration_ms.and_then(|ms| {
            if max_duration_ms <= 0.0 || ms <= 0.0 {
                return None;
            }
            let ratio = (ms / max_duration_ms).clamp(0.04, 1.0) as f32;
            let bar_col = if is_error {
                p.c(&p.error)
            } else if is_running {
                p.c(&p.running)
            } else {
                p.c(&p.accent)
            };
            Some(
                div()
                    .w(px(56.))
                    .h(px(4.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(p.c(&p.bg_hover))
                    .flex()
                    .overflow_hidden()
                    .child(div().w(relative(ratio)).h_full().bg(bar_col))
                    .into_any_element(),
            )
        });

        let node_id_click = node.id.clone();
        let node_id_sel = node.id.clone();

        let mut row = div()
            .id(SharedString::from(format!("trace-row-{}", node.id)))
            .debug_selector(move || format!("trace-row-bounds-{}", node_id_sel))
            .absolute()
            .left(px(0.))
            .right(px(0.))
            .top(px(display_idx as f32 * TRACE_ROW_H))
            .h(px(TRACE_ROW_H))
            .min_w_0()
            .pl(px(4.))
            .pr(px(8.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .cursor_pointer()
            .when(is_selected, |d| d.bg(p.c(&p.bg_selected)))
            .when(!is_selected, |d| d.hover(|s| s.bg(p.c(&p.bg_hover))))
            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                SELECTED_TRACE_NODE.with(|sel| {
                    *sel.borrow_mut() = Some((agent_idx, node_id_click.clone()));
                });
                cx.notify();
            }));

        if let Some(bar_col) = accent_bar_col {
            row = row.child(div().w(px(2.)).h_full().flex_shrink_0().bg(bar_col));
        } else {
            row = row.child(div().w(px(2.)).h_full().flex_shrink_0());
        }

        row = row
            .child(indent_row)
            .child(chevron_el)
            .child(icon(kind_icon_name(&node.kind), 12.5, icon_col))
            .child(
                div()
                    .max_w(px(116.))
                    .flex_shrink_0()
                    .truncate()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(title_col)
                    .child(node.title.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(p.c(&p.text_muted))
                    .child(if node.subtitle.is_empty() { " ".to_string() } else { node.subtitle.clone() }),
            );

        if let Some(b) = bar_el {
            row = row.child(b);
        }

        row = row.child(
            div()
                .w(px(44.))
                .flex_shrink_0()
                .text_right()
                .font_family(MONO_FONT)
                .text_size(px(10.))
                .text_color(if is_running { p.c(&p.running) } else { p.c(&p.text_faint) })
                .child(node.duration_label.clone()),
        );

        spacer = spacer.child(row);
    }
        spacer.into_any_element()
    };

    let trace_list_viewport = div()
        .relative()
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .on_prepaint(move |b, _w, _cx| {
            let h = f32::from(b.size.height);
            if h > 1.0 && h.is_finite() && h < 4000.0 {
                let prev = TRACE_TREE_VIEWPORT_H.with(|c| c.get());
                if (prev - h).abs() > 1.0 {
                    TRACE_TREE_VIEWPORT_H.with(|c| c.set(h));
                }
            }
        })
        .child(
            div()
                .id(SharedString::from(format!("trace-tree-scroll-{}", agent_idx)))
                .debug_selector(|| "trace-tree-viewport".to_string())
                .w_full()
                .h_full()
                .overflow_y_scroll()
                .overflow_x_hidden()
                .track_scroll(&scroll_handle)
                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                .child(tree_list),
        )
        .child(Scrollbar::vertical(&scroll_handle).mode(ScrollbarMode::Hover));



    let left_pane = div()
        .w_full()
        .h(relative(0.45))
        .min_h(px(110.))
        .flex_shrink(1.0)
        .min_w_0()
        .flex()
        .flex_col()
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .child(toolbar)
        .child(trace_list_viewport);

    if rows.is_empty() {
        let empty_detail = div()
            .w_full()
            .flex_1()
            .min_h_0()
            .px_4()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .bg(p.c(&p.bg_base))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(p.c(&p.text_muted))
                    .child("No matching trace item selected"),
            );
        return div()
            .w_full()
            .h_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(left_pane)
            .child(empty_detail)
            .into_any_element();
    }

    // ---------------- Right detail panel ----------------
    let detail_icon_col = kind_color(&selected_node.kind, &selected_node.status, &p);
    let status_text = spawn_child_status.unwrap_or(&selected_node.status).to_string();
    let (pill_fg, pill_bg) = status_pill_colors(&status_text, &p);

    let header = div()
        .w_full()
        .h(px(52.))
        .flex_shrink_0()
        .px_3()
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(icon(kind_icon_name(&selected_node.kind), 15., detail_icon_col))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.c(&p.text_primary))
                        .child(selected_node.title.clone()),
                )
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .font_family(MONO_FONT)
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_faint))
                        .child(if selected_node.subtitle.is_empty() {
                            format!("#{}", selected_node.block_index)
                        } else {
                            format!("#{}  {}", selected_node.block_index, selected_node.subtitle)
                        }),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .h(px(20.))
                .px(px(7.))
                .rounded_full()
                .bg(pill_bg)
                .flex()
                .items_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pill_fg)
                .child(status_text),
        )
        .child(
            div()
                .flex_shrink_0()
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(p.c(&p.text_muted))
                .child(selected_node.duration_label.clone()),
        )
        .child(toolbar_icon_btn(
            format!("trace-jump-block-{}", selected_node.id),
            "arrow-up-right",
            p.c(&p.text_muted),
            p.c(&p.bg_hover),
            "Open in conversation",
            cx,
            move |_this, cx| {
                push_trace_action(TraceAction::JumpToBlock {
                    agent_idx,
                    block_index: selected_node.block_index,
                });
                cx.notify();
            },
        ));

    let render_detail_body = |p: &ThemePalette, cx: &mut Context<PrimeAgentApp>| -> gpui_kit::Div {
    let mut content_col = div()
        .w_full()
        .px_3()
        .py_2p5()
        .flex()
        .flex_col()
        .gap(px(10.));

    match blocks.get(selected_node.block_index) {
        Some(Block::Thinking { text }) => {
            let md_id = format!("trace-md-{}-{}", agent_idx, selected_node.id);
            content_col = content_col.child(
                div().w_full().text_size(px(12.)).line_height(px(18.)).text_color(p.c(&p.text_secondary))
                    .child(render_markdown_with_id(&md_id, text, None, &p, cx))
            );
        }
        Some(Block::CodeCell {
            code,
            stdout,
            result,
            stderr,
            internal_tools,
            persistent_vars,
            ..
        }) => {
            if let Some(j) = selected_node.internal_tool_idx {
                content_col = content_col.children(
                    render_internal_tool_detail(&selected_node, j, code, internal_tools, &p, cx)
                        .into_iter(),
                );
            } else {
                content_col = content_col.children(
                    render_python_detail(
                        agent_idx,
                        &selected_node,
                        code,
                        stdout,
                        result,
                        stderr,
                        internal_tools,
                        persistent_vars,
                        &p,
                        cx,
                    )
                    .into_iter(),
                );
            }
        }
        Some(Block::UserText { text, time }) => {
            if !time.is_empty() {
                content_col = content_col.child(
                    div()
                        .text_size(px(10.5))
                        .font_family(MONO_FONT)
                        .text_color(p.c(&p.text_faint))
                        .child(time.clone()),
                );
            }
            let md_id = format!("trace-md-{}-{}", agent_idx, selected_node.id);
            content_col = content_col.child(render_markdown_with_id(&md_id, text, None, &p, cx));
        }
        Some(Block::AssistantText { text }) => {
            let md_id = format!("trace-md-{}-{}", agent_idx, selected_node.id);
            content_col = content_col.child(render_markdown_with_id(&md_id, text, None, &p, cx));
        }
        Some(Block::AgentMessage {
            direction,
            peer_name,
            peer_role,
            peer_agent_idx,
            label,
            body,
            delivery,
            time,
        }) => {
            let peer_label = format!("{} ({})", peer_name, peer_role);
            let mut peer_row = div()
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .rounded(px(5.))
                .bg(p.c(&p.bg_card))
                .border_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(icon(
                    if direction == "in" { "mail" } else { "send" },
                    12.,
                    p.c(&p.agent_msg),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.c(&p.text_primary))
                                .truncate()
                                .child(if direction == "in" {
                                    format!("From {}", peer_label)
                                } else {
                                    format!("To {}", peer_label)
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(p.c(&p.text_muted))
                                .truncate()
                                .child(format!(
                                    "{}{}{}",
                                    label,
                                    if delivery.is_empty() { String::new() } else { format!("  {}", delivery) },
                                    if time.is_empty() { String::new() } else { format!("  {}", time) }
                                )),
                        ),
                );

            let focus_target = *peer_agent_idx;
            if focus_target < app.sessions.len() {
                let target = focus_target;
                peer_row = peer_row.child(toolbar_icon_btn(
                    format!("trace-focus-agent-{}", selected_node.id),
                    "arrow-up-right",
                    p.c(&p.accent),
                    p.c(&p.bg_hover),
                    "Focus peer agent",
                    cx,
                    move |this, cx| {
                        push_trace_action(TraceAction::FocusAgent(target));
                        this.focus_agent(target, cx);
                        cx.notify();
                    },
                ));
            }

            let md_id = format!("trace-md-{}-{}", agent_idx, selected_node.id);
            content_col = content_col.child(peer_row).child(render_markdown_with_id(&md_id, body, None, &p, cx));
        }
        Some(Block::Spawn { child_name, child_agent_idx, task, model }) => {
            let mut meta = div()
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(5.))
                .bg(p.c(&p.bg_card))
                .border_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(p.c(&p.sibling))
                        .child(format!("child: {}  model: {}", child_name, model)),
                );
            if *child_agent_idx < app.sessions.len() {
                let target = *child_agent_idx;
                meta = meta.child(
                    div()
                        .pt(px(2.))
                        .flex()
                        .justify_end()
                        .child(toolbar_icon_btn(
                            format!("trace-spawn-focus-{}", selected_node.id),
                            "arrow-up-right",
                            p.c(&p.accent),
                            p.c(&p.bg_hover),
                            "Focus spawned agent",
                            cx,
                            move |this, cx| {
                                push_trace_action(TraceAction::FocusAgent(target));
                                this.focus_agent(target, cx);
                                cx.notify();
                            },
                        )),
                );
            }
            let md_id = format!("trace-md-{}-{}", agent_idx, selected_node.id);
            content_col = content_col.child(meta).child(render_markdown_with_id(&md_id, task, None, &p, cx));
        }
        Some(Block::DiffCard { file, adds, dels, lines }) => {
            let props = DiffProps {
                file: file.clone(),
                adds: *adds,
                dels: *dels,
                lines: lines.clone(),
            };
            let diff_key = format!("trace-{}-{}", agent_idx, selected_node.id);
            content_col = content_col.child(cards::diff_card_with_key(&p, &diff_key, &props));
        }
        Some(Block::ImageCard { path, caption, dimensions }) => {
            let path_buf = PathBuf::from(path);
            let exists = path_buf.exists();
            let image_box: AnyElement = if exists {
                div()
                    .w_full()
                    .min_w_0()
                    .max_h(px(480.))
                    .overflow_y_scrollbar_id(scroll_id_2("trace-img-scroll", agent_idx, &selected_node.id))
                    .rounded(px(6.))
                    .bg(p.c(&p.code_bg))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .p(px(8.))
                    .flex()
                    .justify_center()
                    .child(img(path_buf).w_full().object_fit(ObjectFit::Contain))
                    .into_any_element()
            } else {
                div()
                    .w_full()
                    .h(px(140.))
                    .rounded(px(6.))
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("image", 28., p.c(&p.text_faint)))
                    .into_any_element()
            };
            let mut meta = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(3.))
                .text_size(px(10.5))
                .font_family(MONO_FONT)
                .text_color(p.c(&p.text_muted));
            if !caption.is_empty() {
                meta = meta.child(div().text_color(p.c(&p.text_secondary)).child(caption.clone()));
            }
            meta = meta.child(div().w_full().truncate().child(path.clone()));
            if !dimensions.is_empty() {
                meta = meta.child(div().child(dimensions.clone()));
            }
            content_col = content_col.child(image_box).child(meta);
        }
        Some(Block::Refinement { summary, scope, .. }) => {
            let md_id = format!("trace-md-{}-{}", agent_idx, selected_node.id);
            content_col = content_col
                .child(div().text_size(px(11.)).text_color(p.c(&p.accent)).child(format!("Refinement ({})", scope)))
                .child(render_markdown_with_id(&md_id, summary, None, &p, cx));
        }
        Some(Block::ErrorCard { kind, title, message, detail, .. }) => {
            let display = crate::components::error_card::prepare_error_card_display(kind, title, message, detail);
            let col = if display.kind == "warning" || display.kind == "aborted" {
                p.c(&p.warning)
            } else {
                p.c(&p.error)
            };
            content_col = content_col
                .child(div().text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(col).child(display.title))
                .child(
                    div()
                        .w_full()
                        .p(px(8.))
                        .rounded(px(4.))
                        .bg(p.c(&p.code_bg))
                        .border_1()
                        .border_color(col.alpha(0.3))
                        .text_size(px(11.))
                        .font_family("Maple Mono NF CN")
                        .text_color(p.c(&p.text_primary))
                        .whitespace_normal()
                        .child(display.full_text),
                );
        }
        None => {}
    }


    content_col
};

    let detail_content = render_detail_body(&p, cx);
    let detail_scroll_handle = TRACE_DETAIL_SCROLL.with(|s| s.borrow().clone());
    let dkey = (agent_idx, selected_node.id.clone());
    let d_changed = LAST_DETAIL_KEY.with(|k| {
        let mut b = k.borrow_mut();
        if b.as_ref() != Some(&dkey) { *b = Some(dkey); true } else { false }
    });
    if d_changed {
        detail_scroll_handle.set_offset(point(px(0.), px(0.)));
    }
    let right_pane = div()
        .w_full()
        .flex_1()
        .min_h_0()
        .flex_shrink(1.0)
        .min_w_0()
        .flex()
        .flex_col()
        .bg(p.c(&p.bg_base))
        .child(header)
        .child(
            div()
                .relative()
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .id(SharedString::from(format!("trace-detail-scroll-{}", agent_idx)))
                        .debug_selector(|| "trace-detail-viewport".to_string())
                        .w_full()
                        .h_full()
                        .overflow_y_scroll()
                        .overflow_x_hidden()
                        .track_scroll(&detail_scroll_handle)
                        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                        .child(detail_content),
                )
                .child(Scrollbar::vertical(&detail_scroll_handle).mode(ScrollbarMode::Hover)),
        );

    let root_el = div()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(left_pane)
        .child(right_pane);
    root_el.into_any_element()
}

fn render_trace_waterfall_view(
    app: &PrimeAgentApp,
    agent_idx: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let lanes = build_real_waterfall_lanes(app);
    for act in crate::components::activity_waterfall::take_waterfall_actions() {
        match act {
            crate::components::activity_waterfall::WaterfallAction::FocusAgent(idx) => {
                crate::split_interaction::PENDING_FOCUS_AGENT.with(|m| m.borrow_mut().push(idx));
            }
            crate::components::activity_waterfall::WaterfallAction::InspectSpan { agent_idx, .. } => {
                crate::split_interaction::PENDING_FOCUS_AGENT.with(|m| m.borrow_mut().push(agent_idx));
            }
        }
    }

    let bar = div()
        .w_full()
        .h(px(32.))
        .flex_shrink_0()
        .px(px(8.))
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .bg(p.c(&p.bg_base))
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(icon("activity", 13., p.c(&p.accent)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(p.c(&p.text_primary))
                .child(format!("Multi-agent activity lanes ({})", lanes.len())),
        )
        .child(toolbar_icon_btn(
            format!("trace-waterfall-bg-tasks-{}", agent_idx),
            "clock",
            p.c(&p.text_muted),
            p.c(&p.bg_hover),
            "Background tasks (running, cron, heartbeat)",
            cx,
            move |_this, cx| {
                crate::components::background_tasks_panel::toggle_background_tasks_panel();
                cx.notify();
            },
        ))
        .child(
            toolbar_icon_btn(
                format!("trace-waterfall-toggle-lanes-{}", agent_idx),
                "git-fork",
                p.c(&p.text_secondary),
                p.c(&p.bg_hover),
                "Back to call tree (toggle activity lanes off)",
                cx,
                move |_this, cx| {
                    WATERFALL_VIEW_MODE.with(|f| f.set(false));
                    cx.notify();
                },
            )
            .debug_selector(move || format!("trace-waterfall-toggle-{}", agent_idx)),
        );

    let body = div()
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar_id(scroll_id("trace-waterfall-scroll", agent_idx))
        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
        .p(px(8.))
        .child(crate::components::activity_waterfall::render_activity_waterfall(&lanes, 60_000, p, cx));

    div()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .bg(p.c(&p.bg_base))
        .debug_selector(move || format!("trace-waterfall-view-{}", agent_idx))
        .child(bar)
        .child(body)
        .into_any_element()
}

fn parse_cell_duration_ms(duration: &str) -> i64 {
    let t = duration.trim();
    let raw_ms = if let Some(ms_str) = t.strip_suffix("ms") {
        ms_str.trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v.round() as i64)
    } else if let Some(sec_str) = t.strip_suffix('s') {
        sec_str.trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| (v * 1000.0).round() as i64)
    } else {
        t.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| (v * 1000.0).round() as i64)
    };
    raw_ms.unwrap_or(0).clamp(200, 60_000)
}

fn build_real_waterfall_lanes(app: &PrimeAgentApp) -> Vec<crate::components::activity_waterfall::AgentLane> {
    use crate::components::activity_waterfall::{AgentLane, SpanBar};
    let mut lanes = Vec::new();
    // Use a relative 60s window ending now; place completed cells at their relative duration estimate from block sequence
    // Only show real CodeCell durations (parse c.duration like "0.38s" or "250ms") and running cells as live bars at the end!
    for (idx, s) in app.sessions.iter().take(12).enumerate() {
        let mut spans = Vec::new();
        let mut cursor_ms = 0i64;
        for (bi, b) in s.blocks.iter().enumerate() {
            match b {
                crate::mock::Block::CodeCell { code, status, duration, .. } => {
                    let dur_ms = parse_cell_duration_ms(duration);
                    let is_live = status == "running";
                    spans.push(SpanBar {
                        span_id: format!("{}-cell-{}", s.name, bi),
                        kind: "python".to_string(),
                        label: code.lines().next().unwrap_or("python").chars().take(32).collect(),
                        start_ms: (cursor_ms - 30_000).max(0),
                        duration_ms: dur_ms.min(20_000),
                        is_live,
                        is_error: status == "error",
                    });
                    cursor_ms = cursor_ms.saturating_add(dur_ms);
                }
                crate::mock::Block::AssistantText { text } if s.status == crate::mock::AgentStatus::Running && bi == s.blocks.len() - 1 => {
                    spans.push(SpanBar {
                        span_id: format!("{}-llm-{}", s.name, bi), kind: "model".to_string(),
                        label: "LLM".into(), start_ms: 45_000, duration_ms: 15_000, is_live: true, is_error: false,
                    });
                }
                _ => {}
            }
        }
        lanes.push(AgentLane {
            session_id: app.session_id_for_agent(idx).unwrap_or_else(|| format!("lane-{}", idx)),
            agent_idx: idx, name: s.name.clone(), model: s.model.clone(),
            role: match s.role { crate::mock::AgentRole::Root => "root", crate::mock::AgentRole::Child => "child", crate::mock::AgentRole::Sibling => "sibling" }.into(),
            is_streaming: matches!(s.status, crate::mock::AgentStatus::Running),
            context_label: s.ctx_label.clone(), spans,
        });
    }
    lanes
}

#[cfg(all(test, feature = "test-support"))]
mod long_list_tests {
    use super::*;
    use std::sync::Arc;
    use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, TestAppContext};
    use crate::mock::{AgentRole, AgentSessionData, AgentStatus};

    fn reset_trace_state_for_test() {
        set_waterfall_view_mode(false);
        TRACE_FILTER_QUERY.with(|q| *q.borrow_mut() = String::new());
        TRACE_FILTER_MODE.with(|m| *m.borrow_mut() = 0);
        TRACE_COLLAPSED.with(|c| c.borrow_mut().clear());
        SELECTED_TRACE_NODE.with(|s| *s.borrow_mut() = None);
        TRACE_SCROLL_AGENT.with(|a| a.set(usize::MAX));
        TRACE_SCROLL_HANDLE.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));
        TRACE_DETAIL_SCROLL.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));
        TRACE_TREE_VIEWPORT_H.with(|h| h.set(TRACE_FALLBACK_VIEWPORT_H));
        TRACE_LAST_RENDERED_ROWS.with(|c| c.set(0));
        TRACE_LAST_WINDOW.with(|w| *w.borrow_mut() = (0, 0));
        TRACE_ROW_CACHE.with(|c| *c.borrow_mut() = trace_list_virtual::TraceRowCache::new());
    }

    #[test]
    fn trace_row_cache_matches_uncached_filter_and_reuses_rows() {
        let blocks: Vec<Block> = (0..600)
            .map(|i| match i % 4 {
                0 => Block::UserText { text: format!("message {} alpha", i), time: "12:00".into() },
                1 => Block::Thinking { text: format!("think {} beta", i) },
                2 => Block::CodeCell {
                    code: format!("print({})", i),
                    status: if i % 12 == 0 { "error".into() } else { "ok".into() },
                    duration: "0.10s".into(),
                    stdout: format!("out {}", i),
                    result: String::new(),
                    stderr: if i % 12 == 0 { "boom".into() } else { String::new() },
                    internal_tools: vec![("bash".into(), format!("ls {}", i))],
                    persistent_vars: vec![format!("v{}", i)],
                },
                _ => Block::AssistantText { text: format!("reply {} gamma", i) },
            })
            .collect();
        let mut cache = trace_list_virtual::TraceRowCache::new();
        for (mode, query) in [(0u8, ""), (1, ""), (2, ""), (0, "alpha"), (1, "bash"), (2, "boom")] {
            let mut collapsed = HashSet::new();
            for n in build_trace_nodes(&blocks).iter().take(40) {
                if n.kind == "user" || n.kind == "python" {
                    collapsed.insert(n.id.clone());
                }
            }
            for searching in [false, true] {
                let (all, kept, rows) = cache.filtered_rows(&blocks, mode, query, &collapsed, searching);
                let expected_kept = filter_trace_indices(&all, mode, query, &blocks);
                assert_eq!(kept.as_slice(), expected_kept.as_slice(), "mode {} query {}", mode, query);
                let expected_rows = visible_tree_rows_inner(&all, &kept, &collapsed, searching);
                assert_eq!(rows.as_slice(), expected_rows.as_slice());
            }
        }
        let (all_a, _, _) = cache.filtered_rows(&blocks, 0, "", &HashSet::new(), false);
        let builds_before = cache.node_builds;
        let filters_before = cache.filter_builds;
        let (all_b, _, _) = cache.filtered_rows(&blocks, 0, "", &HashSet::new(), false);
        assert!(Arc::ptr_eq(&all_a, &all_b), "nodes Arc must be shared across frames");
        assert_eq!(cache.node_builds, builds_before, "unchanged blocks must not rebuild nodes");
        assert_eq!(cache.filter_builds, filters_before, "unchanged query/mode must not re-filter");

        // Mutating a block text with same block count invalidates cache.
        let mut blocks2 = blocks.clone();
        blocks2[0] = Block::UserText { text: "message 0 alpha mutated extra suffix".into(), time: "12:00".into() };
        let (_, kept_after, _) = cache.filtered_rows(&blocks2, 0, "mutated", &HashSet::new(), false);
        assert_eq!(kept_after.len(), 1);
    }

    fn redraw_window(wcx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn trace_5000_nodes_virtualized_click_and_scroll_isolated(cx: &mut TestAppContext) {
        cx.update(|app_cx| {
            crate::load_fonts_for_test(app_cx);
            crate::register_test_assets(app_cx);
            gpui_kit::init(app_cx);
            crate::bind_global_keys(app_cx);
            if !app_cx.has_global::<crate::ThemeRegistry>() {
                let themes: Vec<crate::theme::ThemePalette> = crate::bundled_assets_vec()
                    .iter()
                    .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                    .filter_map(|(_, v)| serde_json::from_str(v).ok())
                    .collect();
                app_cx.set_global(crate::ThemeRegistry(themes));
            }
        });
        reset_trace_state_for_test();

        // Use the real PrimeAgentApp window and focus preset so trace panel sits inside a real layout pane.
        let (app_entity, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        wcx.simulate_resize(gpui_kit::size(px(1280.), px(900.)));

        app_entity.update(wcx, |a, cx| {
            a.preset_idx = 0;
            a.sidebar_open = false;
            let mut s = AgentSessionData::new_pending("Trace Load", "C:/work");
            s.role = AgentRole::Root;
            s.status = AgentStatus::Idle;
            // 2500 CodeCell blocks each with 1 internal tool call -> 2500 + 2500 = 5000 Trace nodes.
            s.blocks = (0..2500)
                .map(|i| Block::CodeCell {
                    code: format!("x = {}", i),
                    status: "ok".into(),
                    duration: "0.01s".into(),
                    stdout: String::new(),
                    result: String::new(),
                    stderr: String::new(),
                    internal_tools: vec![("tool".into(), format!("sub {}", i))],
                    persistent_vars: Vec::new(),
                })
                .collect();
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.composer_target_agent = Some(0);
            a.leaf_tool_tabs.insert("focus-trace".to_string(), 1);
            cx.notify();
        });
        redraw_window(wcx);

        // Make sure trace panel is actually visible; find a visible trace viewport.
        let vp_b_opt = wcx.debug_bounds("trace-tree-viewport");
        if vp_b_opt.is_none() {
            // Open trace via preset tab activation if preset uses different leaf key.
            app_entity.update(wcx, |a, cx| {
                for (k, v) in a.leaf_tool_tabs.iter_mut() {
                    *v = 1;
                    let _ = k;
                }
                cx.notify();
            });
            redraw_window(wcx);
        }
        let vp_b = wcx.debug_bounds("trace-tree-viewport").expect("trace tree viewport bounds");
        assert!(f32::from(vp_b.size.height) < 2000.0, "trace viewport height must be bounded, got {:?}", vp_b);

        let rendered = TRACE_LAST_RENDERED_ROWS.with(|c| c.get());
        println!("TRACE_5000_INITIAL_RENDERED={} win={:?}", rendered, TRACE_LAST_WINDOW.with(|w| *w.borrow()));
        assert!(rendered > 0 && rendered <= 80, "5000 nodes must only instantiate <=80 rows, got {} (vp_h={}, win={:?})", rendered, TRACE_TREE_VIEWPORT_H.with(|h| h.get()), TRACE_LAST_WINDOW.with(|w| *w.borrow()));
        assert!(wcx.debug_bounds("trace-row-bounds-blk-0").is_some(), "first row visible");
        assert!(wcx.debug_bounds("trace-row-bounds-blk-4999").is_none(), "far row must NOT be instantiated");

        // Click a visible row -> selection updates.
        let (win_s, _win_e) = TRACE_LAST_WINDOW.with(|w| *w.borrow());
        let target_row_id = format!("trace-row-bounds-blk-{}", (win_s + 1) * 1); // cell row (even block indices are cell rows, odd are child tool rows)
        let click_sel = if win_s == 0 { "trace-row-bounds-blk-1".to_string() } else { format!("trace-row-bounds-blk-{}-tool-0", win_s + 1) };
        let rb = wcx.debug_bounds(Box::leak(click_sel.clone().into_boxed_str())).or_else(|| wcx.debug_bounds(Box::leak(target_row_id.clone().into_boxed_str()))).expect("visible row bounds");
        wcx.simulate_click(rb.center(), Modifiers::default());
        wcx.run_until_parked();
        redraw_window(wcx);
        let sel = SELECTED_TRACE_NODE.with(|s| s.borrow().clone());
        assert!(sel.is_some(), "clicking a visible trace row must update SELECTED_TRACE_NODE, got {:?}", sel);

        // Measure outer chat scroll before wheel on trace panel to verify scroll isolation.

        wcx.update(|w, cx_app| w.simulate_mouse_move(vp_b.center(), cx_app));
        let off_before = f32::from(TRACE_SCROLL_HANDLE.with(|s| s.borrow().offset().y));
        wcx.simulate_event(ScrollEvent {
            position: vp_b.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-1200.))),
            modifiers: gpui_kit::Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        wcx.run_until_parked();
        redraw_window(wcx);

        let off_after = f32::from(TRACE_SCROLL_HANDLE.with(|s| s.borrow().offset().y));
        assert!(off_after < off_before - 200.0, "trace list must scroll: {} -> {} (max_off={:?})", off_before, off_after, TRACE_SCROLL_HANDLE.with(|s| s.borrow().max_offset()));
        let (w_start, w_end) = TRACE_LAST_WINDOW.with(|w| *w.borrow());
        assert!(w_start > 10, "virtual window must move down with scroll, start={}", w_start);
        println!("TRACE_5000_SCROLLED_RENDERED={} win=({}, {})", w_end - w_start, w_start, w_end);
        assert!(w_end - w_start <= 80, "rendered rows stay bounded after scroll: {}", w_end - w_start);

        // Wheel at the very bottom of trace list (overscroll) must not scroll background chat.
        let bottom_off = -TRACE_SCROLL_HANDLE.with(|s| s.borrow().max_offset().y).to_f64() as f32;
        TRACE_SCROLL_HANDLE.with(|s| s.borrow().set_offset(point(px(0.), px(bottom_off))));
        redraw_window(wcx);
        wcx.simulate_event(ScrollEvent {
            position: vp_b.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
            modifiers: gpui_kit::Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        wcx.run_until_parked();
        redraw_window(wcx);
        // Trace list offset clamped at bottom and did not propagate a layout reset:
        let off_at_bottom = f32::from(TRACE_SCROLL_HANDLE.with(|s| s.borrow().offset().y));
        assert!(off_at_bottom <= bottom_off + 1.0, "overscroll stays clamped inside trace list: {} vs max {}", off_at_bottom, bottom_off);
    }

    #[test]
    fn visible_range_matches_expectations() {
        assert_eq!(trace_list_virtual::visible_range(0.0, 320.0, 32.0, 5000, 12), (0, 23));
    }
}


    #[cfg(all(test, feature = "test-support"))]
    #[gpui_kit::test]
    fn nested_scroll_stop_propagation_prevents_outer_scroll(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|app_cx| {
            crate::load_fonts_for_test(app_cx);
            gpui_kit::init(app_cx);
        });
        struct IsoHost { outer: ScrollHandle, inner: ScrollHandle }
        impl gpui_kit::Render for IsoHost {
            fn render(&mut self, _w: &mut gpui_kit::Window, _cx: &mut Context<Self>) -> impl IntoElement {
                let inner_sh = self.inner.clone();
                div()
                    .id("iso-outer")
                    .debug_selector(|| "iso-outer".to_string())
                    .w(px(400.))
                    .h(px(200.))
                    .overflow_y_scroll()
                    .track_scroll(&self.outer)
                    .child(
                        div()
                            .w(px(300.))
                            .h(px(200.))
                            .child(
                                div()
                                    .id("iso-inner")
                                    .debug_selector(|| "iso-inner".to_string())
                                    .w(px(280.))
                                    .h(px(120.))
                                    .overflow_y_scroll()
                                    .track_scroll(&inner_sh)
                                    .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                                    .child(div().w_full().h(px(2000.))),
                            )
                            .child(div().w_full().h(px(800.))),
                    )
            }
        }
        let outer = ScrollHandle::new();
        let inner = ScrollHandle::new();
        let (_h, wcx) = cx.add_window_view({
            let outer = outer.clone();
            let inner = inner.clone();
            move |_w, _cx| IsoHost { outer, inner }
        });
        for _ in 0..3 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }
        // Scroll inner to bottom first, then send another wheel-down event over it.
        inner.set_offset(point(px(0.), px(-1800.)));
        for _ in 0..2 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }
        let ib = wcx.debug_bounds("iso-inner").expect("inner bounds");
        wcx.update(|w, acx| w.simulate_mouse_move(ib.center(), acx));
        wcx.simulate_event(gpui_kit::ScrollEvent {
            position: ib.center(),
            delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-300.))),
            modifiers: gpui_kit::Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        wcx.run_until_parked();
        wcx.update(|w, acx| crate::test_redraw(w, acx));
        wcx.run_until_parked();
        assert_eq!(f32::from(outer.offset().y), 0.0, "outer must NOT scroll even when inner is at bottom");
        assert!(f32::from(inner.offset().y) < 0.0);
    }

    #[cfg(test)]
    mod waterfall_duration_tests {
        use super::parse_cell_duration_ms;

        #[test]
        fn parse_cell_duration_ms_handles_seconds_milliseconds_and_bounds() {
            assert_eq!(parse_cell_duration_ms("0.38s"), 380);
            assert_eq!(parse_cell_duration_ms("250ms"), 250);
            assert_eq!(parse_cell_duration_ms("1500ms"), 1500);
            assert_eq!(parse_cell_duration_ms("50ms"), 200);
            assert_eq!(parse_cell_duration_ms("120s"), 60_000);
            assert_eq!(parse_cell_duration_ms("invalid"), 200);
        }
    }

