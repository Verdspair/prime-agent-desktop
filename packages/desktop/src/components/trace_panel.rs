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

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, img, px, relative, AnyElement, ClipboardItem, Context, Entity, FontStyle, FontWeight, Hsla,
    HighlightStyle, MouseButton, ObjectFit, SharedString, StyledText, UnderlineStyle,
};
use gpui_kit::prelude::*;

use crate::components::cards;
use crate::components::markdown::render_markdown;
use crate::components::types::DiffProps;
use crate::icons::icon;
use crate::mock::{AgentStatus, Block};
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";
const CODE_COLLAPSE_LINES: usize = 40;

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
#[cfg(test)]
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

fn ensure_filter_input(cx: &mut Context<PrimeAgentApp>) {
    let existing = TRACE_FILTER_INPUT.with(|s| s.borrow().is_some());
    if existing {
        return;
    }
    for h in cx.windows() {
        let res = h.update(cx, |_v, window, app_cx| {
            app_cx.new(|cx| InputState::new(window, cx).placeholder("Filter trace..."))
        });
        if let Ok(ent) = res {
            cx.subscribe(&ent, |this, emitter, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let val = emitter.read(cx).value().to_string();
                    TRACE_FILTER_QUERY.with(|q| *q.borrow_mut() = val);
                    let _ = this;
                    cx.notify();
                }
            })
            .detach();
            TRACE_FILTER_INPUT.with(|s| *s.borrow_mut() = Some(ent));
            break;
        }
    }
}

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
            Block::DiffCard { file, lines, .. } => {
                file.to_ascii_lowercase().contains(&q)
                    || lines.iter().any(|(_, l)| l.to_ascii_lowercase().contains(&q))
            }
        }
    } else {
        false
    }
}

/// Filter nodes by mode and search query, always retaining ancestor chains.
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
fn visible_tree_rows(
    all: &[TraceNode],
    visible_set: &[usize],
    searching: bool,
) -> Vec<(usize, usize, bool)> {
    let in_set: HashSet<usize> = visible_set.iter().copied().collect();
    let by_id: HashMap<&str, usize> = all
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();

    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for &i in visible_set {
        let parent_pos = all[i]
            .parent_id
            .as_deref()
            .and_then(|pid| by_id.get(pid).copied())
            .filter(|p| in_set.contains(p));
        match parent_pos {
            Some(p) => children.entry(p).or_default().push(i),
            None => roots.push(i),
        }
    }

    fn walk(
        idx: usize,
        depth: usize,
        all: &[TraceNode],
        children: &HashMap<usize, Vec<usize>>,
        searching: bool,
        out: &mut Vec<(usize, usize, bool)>,
    ) {
        let kids = children.get(&idx).cloned().unwrap_or_default();
        let has_kids = !kids.is_empty();
        let collapsed = !searching && TRACE_COLLAPSED.with(|s| s.borrow().contains(&all[idx].id));
        out.push((idx, depth, has_kids));
        if has_kids && !collapsed {
            for c in kids {
                walk(c, depth + 1, all, children, searching, out);
            }
        }
    }

    let mut out = Vec::new();
    for r in roots {
        walk(r, 0, all, &children, searching, &mut out);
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
        "image" => "image",
        "error" => "shield",
        _ => "circle",
    }
}

fn kind_color(kind: &str, status: &str, p: &ThemePalette) -> Hsla {
    if status == "running" {
        return p.c(&p.running);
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
                        .child(StyledText::new(text).with_highlights(highlights)),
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

fn text_block(content: &str, bg: Hsla, text_col: Hsla, p: &ThemePalette) -> gpui_kit::Div {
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
        .child(content.to_string())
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
                .child(text_block(stdout.trim_end(), p.c(&p.code_bg), p.c(&p.text_secondary), p))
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
                        .child(text_block(result.trim_end(), p.c(&p.code_bg), p.c(&p.text_primary), p)),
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
                .child(text_block(stderr.trim_end(), p.c(&p.error).alpha(0.08), p.c(&p.error), p))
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

pub(crate) fn is_waterfall_view_mode() -> bool {
    WATERFALL_VIEW_MODE.with(|f| f.get())
}

pub(crate) fn set_waterfall_view_mode(open: bool) {
    WATERFALL_VIEW_MODE.with(|f| f.set(open));
}

pub fn render_trace_panel(
    app: &crate::state::PrimeAgentApp,
    agent_idx: usize,
    p: &crate::theme::ThemePalette,
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    ensure_filter_input(cx);
    let p = p.clone();

    // Clone block data from the &app reference (never cx.read_entity on PrimeAgentApp here).
    let blocks: Vec<Block> = app
        .sessions
        .get(agent_idx)
        .map(|s| s.blocks.clone())
        .unwrap_or_default();

    let all_nodes = build_trace_nodes(&blocks);

    if WATERFALL_VIEW_MODE.with(|f| f.get()) {
        return render_trace_waterfall_view(app, agent_idx, &p, cx);
    }

    if all_nodes.is_empty() {
        return div()
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(p.c(&p.bg_base))
            .child(icon("activity", 28., p.c(&p.text_faint)))
            .into_any_element();
    }

    let mode = read_filter_mode();
    let query = read_filter_query();
    let searching = !query.trim().is_empty();
    let kept_indices = filter_trace_indices(&all_nodes, mode, &query, &blocks);
    let rows = visible_tree_rows(&all_nodes, &kept_indices, searching);

    // Resolve selected node: keep valid selection for this agent_idx; otherwise first visible row.
    let selected_idx: usize = SELECTED_TRACE_NODE
        .with(|sel| {
            let cur = sel.borrow().clone();
            if let Some((ag, id)) = cur {
                if ag == agent_idx {
                    if let Some(pos) = all_nodes.iter().position(|n| n.id == id) {
                        return Some(pos);
                    }
                }
            }
            None
        })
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

    // ---------------- Left toolbar ----------------
    let filter_input_el = TRACE_FILTER_INPUT.with(|s| s.borrow().clone());
    let mode_icon = match mode {
        1 => "code",
        2 => "shield",
        _ => "layers",
    };
    let mode_tip = match mode {
        1 => "Filter: Python & tools only (click for errors)",
        2 => "Filter: Errors only (click to show all)",
        _ => "Filter: All nodes (click for Python & tools)",
    };
    let mode_color = if mode == 0 { p.c(&p.text_muted) } else { p.c(&p.accent) };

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
        .child(icon("activity", 13., p.c(&p.text_muted)))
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
                .children(filter_input_el.as_ref().map(|ent| {
                    Input::new(ent)
                        .xsmall()
                        .w_full()
                        .h(px(23.))
                        .appearance(true)
                        .bordered(true)
                        .cleanable(true)
                        .bg(p.c(&p.bg_input))
                        .border_color(p.c(&p.border_subtle))
                        .text_size(px(11.))
                        .prefix(icon("search", 11., p.c(&p.text_muted)))
                        .into_any_element()
                })),
        )
        .child(toolbar_icon_btn(
            format!("trace-mode-{}", agent_idx),
            mode_icon,
            mode_color,
            p.c(&p.bg_hover),
            mode_tip,
            cx,
            move |_this, cx| {
                TRACE_FILTER_MODE.with(|m| {
                    let mut v = m.borrow_mut();
                    *v = (*v + 1) % 3;
                });
                cx.notify();
            },
        ))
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
            "layers",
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

    // ---------------- Left trace tree list ----------------
    let mut tree_col = div().w_full().py(px(3.)).flex().flex_col();

    if rows.is_empty() {
        tree_col = tree_col.child(
            div()
                .w_full()
                .py(px(16.))
                .flex()
                .items_center()
                .justify_center()
                .child(icon("search", 16., p.c(&p.text_faint))),
        );
    }

    for (i, depth, has_children) in rows {
        let node = all_nodes[i].clone();
        let node = &node;
        let is_selected = i == selected_idx;
        let is_error = node.status == "error";
        let is_running = node.status == "running";
        let collapsed = !searching && TRACE_COLLAPSED.with(|s| s.borrow().contains(&node.id));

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
            .w_full()
            .h(px(32.))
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

        tree_col = tree_col.child(row);
    }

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
        .child(
            div()
                .id(SharedString::from(format!("trace-tree-scroll-{}", agent_idx)))
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(tree_col),
        );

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

    let mut content_col = div()
        .w_full()
        .px_3()
        .py_2p5()
        .flex()
        .flex_col()
        .gap(px(10.));

    match blocks.get(selected_node.block_index) {
        Some(Block::Thinking { text }) => {
            content_col = content_col.child(
                div().w_full().text_size(px(12.)).line_height(px(18.)).text_color(p.c(&p.text_secondary))
                    .child(crate::components::markdown::render_markdown(text, &p, cx))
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
            content_col = content_col.child(render_markdown(text, &p, cx));
        }
        Some(Block::AssistantText { text }) => {
            content_col = content_col.child(render_markdown(text, &p, cx));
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

            content_col = content_col.child(peer_row).child(render_markdown(body, &p, cx));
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
            content_col = content_col.child(meta).child(render_markdown(task, &p, cx));
        }
        Some(Block::DiffCard { file, adds, dels, lines }) => {
            let props = DiffProps {
                file: file.clone(),
                adds: *adds,
                dels: *dels,
                lines: lines.clone(),
            };
            content_col = content_col.child(cards::diff_card(&p, &props));
        }
        Some(Block::ImageCard { path, caption, dimensions }) => {
            let path_buf = PathBuf::from(path);
            let exists = path_buf.exists();
            let image_box: AnyElement = if exists {
                div()
                    .id(SharedString::from(format!("trace-img-scroll-{}", selected_node.id)))
                    .w_full()
                    .min_w_0()
                    .max_h(px(480.))
                    .overflow_y_scrollbar()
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
        None => {}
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
                .id(SharedString::from(format!("trace-detail-scroll-{}", agent_idx)))
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(content_col),
        );

    div()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(left_pane)
        .child(right_pane)
        .into_any_element()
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
        .child(
            toolbar_icon_btn(
                format!("trace-waterfall-toggle-lanes-{}", agent_idx),
                "layers",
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
        .id(SharedString::from(format!("trace-waterfall-scroll-{}", agent_idx)))
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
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

fn build_real_waterfall_lanes(app: &PrimeAgentApp) -> Vec<crate::components::activity_waterfall::AgentLane> {
    use crate::components::activity_waterfall::{AgentLane, SpanBar};
    let mut lanes = Vec::new();
    // Use a relative 60s window ending now; place completed cells at their relative duration estimate from block sequence
    // Only show real CodeCell durations (parse c.duration like "0.38s") and running cells as live bars at the end!
    let mut cursor_ms = 0i64;
    for (idx, s) in app.sessions.iter().take(12).enumerate() {
        let mut spans = Vec::new();
        cursor_ms = 0;
        for (bi, b) in s.blocks.iter().enumerate() {
            match b {
                crate::mock::Block::CodeCell { code, status, duration, .. } => {
                    let dur_ms: i64 = duration.trim_end_matches("s").parse::<f64>().map(|v| (v * 1000.0) as i64).unwrap_or(0).clamp(200, 60_000);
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
                    cursor_ms += dur_ms;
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
