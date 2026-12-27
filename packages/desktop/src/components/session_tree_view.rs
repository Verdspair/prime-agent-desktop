//! Session Branch Tree (`/tree` / Esc Esc) and Fork Position Selector (`/fork`) modal overlay.
//!
//! Independent component contract:
//! - Main integration only needs `pub mod session_tree_view;` in `src/components/mod.rs`,
//!   then render with `render_session_tree_view(...)` when `session_tree_view_is_open()` is true
//!   and drain `take_session_tree_actions()` to dispatch RPCs through the bridge.
//! - All colors come from `p.c(&p.xxx)`, all icons come from `assets/icons/` via `crate::icons::icon`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    deferred, div, prelude::*, px, AnyElement, AnyView, App, FocusHandle, FontWeight, Hsla,
    MouseButton, ScrollHandle, SharedString, Window,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";
const TREE_CARD_W: f32 = 680.0;
const TREE_MAX_H: f32 = 560.0;
const LIST_MAX_H: f32 = 436.0;
const TREE_ROW_H: f32 = 36.0;
const FORK_ROW_H: f32 = 50.0;
const FORK_VISIBLE_ROWS: usize = 10;
const PREVIEW_MAX_CHARS: usize = 160;

const BOOKKEEPING_TYPES: &[&str] = &[
    "label",
    "custom",
    "model_change",
    "thinking_level_change",
    "service_tier_change",
    "session_info",
    "session_state",
    "agent_status",
    "git_state",
    "child_usage_attributed",
];

#[derive(Clone, Debug, PartialEq)]
pub enum SessionTreeAction {
    /// Request fetching `get_session_tree` (`{ "type": "get_session_tree" }`).
    OpenTree,
    /// Send `navigate_tree` with `targetId` (non-user target node).
    Navigate { entry_id: String },
    /// Send `navigate_tree` for a user node; on response fill `editorText` into the composer.
    FillEditorAndTreeNav { entry_id: String, editor_text: String },
    /// Fork from this user message (`fork` with `entryId` and `position: "before"`).
    ForkFrom { entry_id: String },
    /// Refresh the session tree snapshot.
    Refresh,
    /// Overlay closed by Escape, background click, or close button.
    Close,
}

thread_local! {
    static TREE_OPEN: Cell<bool> = const { Cell::new(false) };
    static FORK_MODE: Cell<bool> = const { Cell::new(false) };
    static TREE_FILTER_TOOLS: Cell<bool> = const { Cell::new(true) };
    static TREE_FILTER_USER: Cell<bool> = const { Cell::new(false) };
    static TREE_FILTER_LABELED: Cell<bool> = const { Cell::new(false) };
    static TREE_SEARCH: RefCell<String> = const { RefCell::new(String::new()) };
    static TREE_LOCAL_SEL: Cell<usize> = const { Cell::new(0) };
    static LAST_EXTERNAL_SEL: Cell<usize> = const { Cell::new(usize::MAX) };
    static TREE_INIT_DONE: Cell<bool> = const { Cell::new(false) };
    static FORK_INIT_DONE: Cell<bool> = const { Cell::new(false) };
    static TREE_SCROLL: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static FORK_SCROLL: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static TREE_FOCUS: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static FOCUS_PENDING: Cell<bool> = const { Cell::new(false) };
    static LAST_STATUS: RefCell<String> = const { RefCell::new(String::new()) };
    static TREE_ACTIONS: RefCell<Vec<SessionTreeAction>> = const { RefCell::new(Vec::new()) };
}

pub fn session_tree_view_is_open() -> bool {
    TREE_OPEN.with(|o| o.get())
}

pub fn set_session_tree_view_open(open: bool) {
    TREE_OPEN.with(|o| o.set(open));
    if open {
        FOCUS_PENDING.with(|p| p.set(true));
        TREE_INIT_DONE.with(|i| i.set(false));
        FORK_INIT_DONE.with(|i| i.set(false));
        TREE_LOCAL_SEL.with(|s| s.set(0));
        LAST_EXTERNAL_SEL.with(|s| s.set(usize::MAX));
        TREE_SEARCH.with(|q| q.borrow_mut().clear());
        LAST_STATUS.with(|s| s.borrow_mut().clear());
    }
}

/// Open `/fork` mode (user message selector) inside the same overlay shell.
pub fn set_session_fork_view_open(open: bool) {
    FORK_MODE.with(|m| m.set(open));
    if open {
        set_session_tree_view_open(true);
    }
}

pub fn session_fork_view_is_open() -> bool {
    session_tree_view_is_open() && FORK_MODE.with(|m| m.get())
}

pub fn toggle_session_tree_tools_filter() {
    TREE_FILTER_TOOLS.with(|f| f.set(!f.get()));
    TREE_LOCAL_SEL.with(|s| s.set(0));
}

pub fn session_tree_tools_filter_enabled() -> bool {
    TREE_FILTER_TOOLS.with(|f| f.get())
}

pub fn take_session_tree_actions() -> Vec<SessionTreeAction> {
    TREE_ACTIONS.with(|q| q.borrow_mut().drain(..).collect())
}

pub fn drain_tree_actions_via_take() -> Vec<SessionTreeAction> {
    take_session_tree_actions()
}

fn push_action(action: SessionTreeAction) {
    TREE_ACTIONS.with(|q| q.borrow_mut().push(action));
}

fn tip(label: impl Into<String>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let s = label.into();
    move |window, cx| Tooltip::new(s.clone()).build(window, cx)
}

fn alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a.clamp(0.0, 1.0);
    c
}

// ---------------------------------------------------------------------------
// Pure tree model + public `build_tree_display_rows`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TreeDisplayRow {
    pub entry_id: String,
    pub depth: usize,
    pub is_last_sibling: bool,
    pub role_label: String,
    pub preview: String,
    pub has_label: bool,
    pub label: String,
    pub is_current_leaf: bool,
    pub is_user: bool,
}

#[derive(Clone, Debug)]
struct RawNode {
    entry_id: String,
    parent_id: Option<String>,
    timestamp: String,
    input_order: usize,
    role_label: String,
    preview: String,
    has_label: bool,
    label: String,
    is_current_leaf: bool,
    is_user: bool,
    is_tool: bool,
    is_bookkeeping: bool,
    has_text: bool,
    is_error_or_aborted: bool,
    search_text: String,
}

fn extract_text_from_content(content: &serde_json::Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        let mut out = String::new();
        for block in arr {
            if let Some(obj) = block.as_object() {
                let btype = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if btype == "text" || btype == "input_text" || btype.is_empty() {
                    if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
                        out.push_str(t);
                    }
                }
            } else if let Some(s) = block.as_str() {
                out.push_str(s);
            }
        }
        return out;
    }
    String::new()
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let take_n = max_chars.saturating_sub(3).max(1);
    let mut out: String = s.chars().take(take_n).collect();
    out.push_str("...");
    out
}

fn tool_call_summary(name: &str, args: &serde_json::Value) -> String {
    let get_str = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(s) = args.get(k).and_then(|v| v.as_str()) {
                return s.to_string();
            }
        }
        String::new()
    };
    match name {
        "bash" | "shell" | "exec" => {
            let cmd = truncate_chars(&normalize_ws(&get_str(&["command", "cmd"])), 60);
            format!("[bash: {}]", cmd)
        }
        "edit" | "write" | "read" => {
            let p = get_str(&["path", "file_path", "filePath"]);
            format!("[{}: {}]", name, p)
        }
        _ => {
            let extra = normalize_ws(&args.to_string());
            format!("[{}: {}]", name, truncate_chars(&extra, 50))
        }
    }
}

fn parse_raw_node(flat: &serde_json::Value, idx: usize, leaf_id: Option<&str>) -> Option<RawNode> {
    let entry = flat.get("entry").unwrap_or(flat);
    let obj = entry.as_object()?;
    let entry_id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| flat.get("entryId").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    if entry_id.is_empty() {
        return None;
    }

    let parent_id = obj
        .get("parentId")
        .or_else(|| obj.get("parent_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && *s != entry_id.as_str())
        .map(|s| s.to_string());

    let timestamp = obj
        .get("timestamp")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let entry_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("message")
        .to_string();

    let label = flat
        .get("label")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| obj.get("label").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
        .map(|s| s.to_string())
        .unwrap_or_default();
    let has_label = !label.is_empty();

    let is_current_leaf = leaf_id.map(|l| l == entry_id.as_str()).unwrap_or(false);
    let role: String;
    let mut is_tool = false;
    let mut is_user = false;
    let mut has_text = false;
    let mut is_error_or_aborted = false;

    let (role_label, preview) = match entry_type.as_str() {
        "message" => {
            let msg = obj.get("message").unwrap_or(entry);
            role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("").to_string();
            is_user = role == "user";
            is_tool = role == "toolResult" || role == "tool_result" || role == "tool";
            let content_val = msg.get("content").unwrap_or(&serde_json::Value::Null);
            let text = normalize_ws(&extract_text_from_content(content_val));
            has_text = !text.is_empty();

            let stop_reason = msg
                .get("stopReason")
                .or_else(|| msg.get("stop_reason"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            is_error_or_aborted = !stop_reason.is_empty() && stop_reason != "stop" && stop_reason != "toolUse";

            if is_user {
                (
                    "user".to_string(),
                    if text.is_empty() { "(empty message)".into() } else { truncate_chars(&text, PREVIEW_MAX_CHARS) },
                )
            } else if role == "assistant" {
                if !text.is_empty() {
                    ("assistant".into(), truncate_chars(&text, PREVIEW_MAX_CHARS))
                } else {
                    let mut tc_summary = None;
                    if let Some(arr) = content_val.as_array() {
                        for b in arr {
                            if let Some(bo) = b.as_object() {
                                let bt = bo.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                if bt == "toolCall" || bt == "tool_call" {
                                    let name = bo.get("name").or_else(|| bo.get("toolName")).and_then(|v| v.as_str()).unwrap_or("tool");
                                    let args = bo.get("arguments").or_else(|| bo.get("args")).cloned().unwrap_or(serde_json::Value::Null);
                                    tc_summary = Some(tool_call_summary(name, &args));
                                    break;
                                }
                            }
                        }
                    }
                    let body = if let Some(s) = tc_summary {
                        s
                    } else if stop_reason == "aborted" {
                        "(aborted)".to_string()
                    } else if let Some(err) = msg.get("errorMessage").and_then(|v| v.as_str()).filter(|e| !e.is_empty()) {
                        truncate_chars(&normalize_ws(err), 80)
                    } else if is_current_leaf {
                        "(assistant)".to_string()
                    } else {
                        String::new()
                    };
                    ("assistant".into(), body)
                }
            } else if is_tool {
                let tname = msg.get("toolName").or_else(|| msg.get("tool_name")).and_then(|v| v.as_str()).unwrap_or("tool");
                ("tool".to_string(), if text.is_empty() { format!("[{}]", tname) } else { format!("[{}] {}", tname, truncate_chars(&text, 110)) })
            } else if role == "bashExecution" || role == "bash" {
                is_tool = true;
                let cmd = normalize_ws(msg.get("command").and_then(|v| v.as_str()).unwrap_or(""));
                ("bash".to_string(), format!("[bash] {}", truncate_chars(&cmd, 110)))
            } else {
                let _ = &role;
                ("message".to_string(), truncate_chars(&text, PREVIEW_MAX_CHARS))
            }
        }
        "compaction" => {
            let tokens = obj.get("tokensBefore").or_else(|| obj.get("tokens_before")).and_then(|v| v.as_f64()).unwrap_or(0.0);
            let summary = normalize_ws(obj.get("summary").and_then(|v| v.as_str()).unwrap_or(""));
            let prefix = if tokens >= 1000.0 {
                format!("Compacted ({}k tokens)", (tokens / 1000.0).round() as i64)
            } else {
                "Compacted".to_string()
            };
            ("compaction".to_string(), if summary.is_empty() { prefix } else { format!("{}: {}", prefix, truncate_chars(&summary, 120)) })
        }
        "branch_summary" => {
            let summary = normalize_ws(obj.get("summary").and_then(|v| v.as_str()).unwrap_or(""));
            ("branch summary".to_string(), if summary.is_empty() { "Branch summary".into() } else { truncate_chars(&summary, PREVIEW_MAX_CHARS) })
        }
        "custom_message" => {
            let custom_type = obj.get("customType").or_else(|| obj.get("custom_type")).and_then(|v| v.as_str()).unwrap_or("custom");
            let text = normalize_ws(&extract_text_from_content(obj.get("content").unwrap_or(&serde_json::Value::Null)));
            has_text = !text.is_empty();
            ("note".to_string(), truncate_chars(&format!("[{}] {}", custom_type, text), PREVIEW_MAX_CHARS))
        }
        "model_change" => {
            let m = obj.get("modelId").or_else(|| obj.get("model_id")).and_then(|v| v.as_str()).unwrap_or("unknown");
            ("model".to_string(), format!("Model: {}", m))
        }
        "thinking_level_change" => {
            let lvl = obj.get("thinkingLevel").or_else(|| obj.get("thinking_level")).and_then(|v| v.as_str()).unwrap_or("default");
            ("thinking".to_string(), format!("Thinking level: {}", lvl))
        }
        "label" => {
            let l = obj.get("label").and_then(|v| v.as_str()).unwrap_or("cleared");
            ("label".to_string(), format!("Label: {}", l))
        }
        "custom" => {
            let ct = obj.get("customType").or_else(|| obj.get("custom_type")).and_then(|v| v.as_str()).unwrap_or("custom");
            ("custom".to_string(), format!("Custom: {}", ct))
        }
        other => {
            let preview = obj.get("summary").and_then(|v| v.as_str()).map(normalize_ws).unwrap_or_else(|| other.to_string());
            ("entry".to_string(), truncate_chars(&preview, PREVIEW_MAX_CHARS))
        }
    };

    let is_bookkeeping = BOOKKEEPING_TYPES.contains(&entry_type.as_str());
    let search_text = format!("{} {} {} {}", label, role_label, preview, entry_type).to_lowercase();

    Some(RawNode {
        entry_id,
        parent_id,
        timestamp,
        input_order: idx,
        role_label,
        preview,
        has_label,
        label,
        is_current_leaf,
        is_user,
        is_tool,
        is_bookkeeping,
        has_text,
        is_error_or_aborted,
        search_text,
    })
}

struct TreeIndex {
    raws: Vec<RawNode>,
    by_id: HashMap<String, usize>,
    dfs_order: Vec<usize>,
}

impl TreeIndex {
    fn build(tree_result: &serde_json::Value) -> Self {
        let leaf_id = tree_result
            .get("leafId")
            .or_else(|| tree_result.get("leaf_id"))
            .and_then(|v| v.as_str());

        let mut flat_nodes: Vec<serde_json::Value> = Vec::new();
        if let Some(arr) = tree_result.as_array() {
            flat_nodes = arr.clone();
        } else if let Some(arr) = tree_result.get("flatNodes").or_else(|| tree_result.get("flat_nodes")).and_then(|v| v.as_array()) {
            flat_nodes = arr.clone();
        } else if let Some(arr) = tree_result.get("tree").and_then(|v| v.as_array()) {
            // Support nested tree format `{ tree: [{ entry, label, children: [...] }] }`
            fn collect_nested(nodes: &[serde_json::Value], out: &mut Vec<serde_json::Value>) {
                for n in nodes {
                    out.push(n.clone());
                    if let Some(ch) = n.get("children").and_then(|c| c.as_array()) {
                        collect_nested(ch, out);
                    }
                }
            }
            collect_nested(arr, &mut flat_nodes);
        }

        let mut raws: Vec<RawNode> = Vec::new();
        for (idx, item) in flat_nodes.iter().enumerate() {
            if let Some(n) = parse_raw_node(item, idx, leaf_id) {
                raws.push(n);
            }
        }

        let mut seen = HashSet::new();
        raws.retain(|n| seen.insert(n.entry_id.clone()));
        let by_id: HashMap<String, usize> = raws.iter().enumerate().map(|(i, n)| (n.entry_id.clone(), i)).collect();

        let mut children_all: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut roots_all: Vec<usize> = Vec::new();

        for (i, n) in raws.iter().enumerate() {
            let p = n
                .parent_id
                .as_ref()
                .and_then(|pid| by_id.get(pid).copied())
                .filter(|&p| p != i);

            if let Some(p) = p {
                // Cycle guard along ancestor chain
                let mut cur = Some(p);
                let mut steps = 0;
                let mut cyclic = false;
                while let Some(c) = cur {
                    steps += 1;
                    if c == i || steps > raws.len() {
                        cyclic = true;
                        break;
                    }
                    cur = raws[c].parent_id.as_ref().and_then(|pid| by_id.get(pid).copied());
                }
                if cyclic {
                    roots_all.push(i);
                } else {
                    children_all.entry(p).or_default().push(i);
                }
            } else {
                // Missing parent (orphan) or null parentId: attach as root
                roots_all.push(i);
            }
        }

        // Sort sibling groups deterministically by timestamp (if both present), then input order.
        let sort_indices = |v: &mut Vec<usize>| {
            v.sort_by(|&a, &b| {
                let ta = &raws[a].timestamp;
                let tb = &raws[b].timestamp;
                let cmp = if !ta.is_empty() && !tb.is_empty() {
                    ta.cmp(tb)
                } else {
                    raws[a].input_order.cmp(&raws[b].input_order)
                };
                cmp.then(raws[a].input_order.cmp(&raws[b].input_order))
            });
        };
        sort_indices(&mut roots_all);
        for ch in children_all.values_mut() {
            sort_indices(ch);
        }

        let mut dfs_order: Vec<usize> = Vec::with_capacity(raws.len());
        let mut stack: Vec<usize> = roots_all.iter().rev().copied().collect();
        let mut visited = HashSet::new();
        while let Some(n) = stack.pop() {
            if !visited.insert(n) {
                continue;
            }
            dfs_order.push(n);
            if let Some(ch) = children_all.get(&n) {
                for &c in ch.iter().rev() {
                    stack.push(c);
                }
            }
        }
        for i in 0..raws.len() {
            if visited.insert(i) {
                dfs_order.push(i);
            }
        }

        Self { raws, by_id, dfs_order }
    }

    fn find_nearest_visible_ancestor(&self, start_idx: usize, visible: &HashSet<usize>) -> Option<usize> {
        let mut cur = self.raws[start_idx].parent_id.as_ref().and_then(|pid| self.by_id.get(pid).copied());
        let mut steps = 0;
        while let Some(p) = cur {
            steps += 1;
            if p == start_idx || steps > self.raws.len() {
                return None;
            }
            if visible.contains(&p) {
                // Guard against attaching into a cycle among visible nodes:
                // ensure walking p's visible ancestors terminates rather than looping back to start_idx.
                let mut check = self.raws[p].parent_id.as_ref().and_then(|pid| self.by_id.get(pid).copied());
                let mut check_steps = 0;
                while let Some(cp) = check {
                    check_steps += 1;
                    if cp == start_idx || check_steps > self.raws.len() {
                        return None;
                    }
                    check = self.raws[cp].parent_id.as_ref().and_then(|pid| self.by_id.get(pid).copied());
                }
                return Some(p);
            }
            cur = self.raws[p].parent_id.as_ref().and_then(|pid| self.by_id.get(pid).copied());
        }
        None
    }
}

/// Build tree rows with custom filter flags (used by keyboard shortcuts in the overlay).
/// `filter_mode`: 0 = default/no-tools, 1 = user-only (`Ctrl+U`), 2 = labeled-only (`Ctrl+L`), 3 = all (`Ctrl+A`).
pub fn build_filtered_tree_rows(
    tree_result: &serde_json::Value,
    show_tool_rows: bool,
    filter_mode: u8,
    search_query: &str,
) -> Vec<TreeDisplayRow> {
    let ti = TreeIndex::build(tree_result);
    let q = search_query.trim().to_lowercase();
    let tokens: Vec<&str> = q.split_whitespace().filter(|s| !s.is_empty()).collect();

    let passes = |n: &RawNode| -> bool {
        let base_ok = match filter_mode {
            1 => n.is_user,
            2 => n.has_label,
            3 => true,
            _ => {
                if n.is_bookkeeping {
                    n.is_current_leaf
                } else if n.is_tool {
                    show_tool_rows || n.is_current_leaf
                } else if n.role_label == "assistant" && !n.has_text && !n.is_error_or_aborted && n.preview.is_empty() {
                    n.is_current_leaf
                } else {
                    true
                }
            }
        };
        if !base_ok {
            return false;
        }
        if tokens.is_empty() {
            return true;
        }
        tokens.iter().all(|tok| n.search_text.contains(tok))
    };

    let mut visible_set: HashSet<usize> = HashSet::new();
    for (i, n) in ti.raws.iter().enumerate() {
        if passes(n) {
            visible_set.insert(i);
        }
    }

    // Re-attach visible nodes to their nearest visible ancestor (TUI recalculateVisualStructure).
    let mut visible_children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    for &idx in &ti.dfs_order {
        if visible_set.contains(&idx) {
            let va = ti.find_nearest_visible_ancestor(idx, &visible_set);
            visible_children.entry(va).or_default().push(idx);
        }
    }

    let mut result = Vec::new();
    let roots_visible = visible_children.get(&None).cloned().unwrap_or_default();
    let mut stack: Vec<(usize, usize, bool)> = Vec::new();
    for (pos, &r) in roots_visible.iter().enumerate().rev() {
        stack.push((r, 0, pos + 1 == roots_visible.len()));
    }
    while let Some((idx, depth, is_last)) = stack.pop() {
        let n = &ti.raws[idx];
        result.push(TreeDisplayRow {
            entry_id: n.entry_id.clone(),
            depth,
            is_last_sibling: is_last,
            role_label: n.role_label.clone(),
            preview: n.preview.clone(),
            has_label: n.has_label,
            label: n.label.clone(),
            is_current_leaf: n.is_current_leaf,
            is_user: n.is_user,
        });
        if let Some(ch) = visible_children.get(&Some(idx)) {
            for (pos, &c) in ch.iter().enumerate().rev() {
                stack.push((c, depth + 1, pos + 1 == ch.len()));
            }
        }
    }

    result
}

/// Convert backend `get_session_tree` result into display rows with depth, sibling tail flags,
/// role label, text preview, label badge, current-leaf flag, and user flag.
///
/// Accepts `{ "flatNodes": [...], "leafId": ... }` (canonical daemon RPC payload), `{ "tree": [...] }`,
/// or a direct array of flat nodes. `parentId` and `parent_id` are both accepted.
/// `show_tool_rows = false` implements the TUI `Ctrl+T` `no-tools` filter (hides tool results and
/// bookkeeping rows, always preserving the active leaf). If a hidden intermediate node has visible
/// descendants, those descendants re-attach to their nearest visible ancestor.
pub fn build_tree_display_rows(tree_result: &serde_json::Value, show_tool_rows: bool) -> Vec<TreeDisplayRow> {
    build_filtered_tree_rows(tree_result, show_tool_rows, 0, "")
}

/// Rows for `/fork` selector mode: user messages in chronological order.
pub fn build_fork_display_rows(tree_result: &serde_json::Value, query: &str) -> Vec<TreeDisplayRow> {
    build_filtered_tree_rows(tree_result, true, 1, query)
}

/// Rows for `/fork` when data comes directly from `get_user_messages_for_forking`:
/// accepts `{ "messages": [{ "entryId": ..., "text": ... }] }` or a bare array.
pub fn build_fork_rows_from_user_messages(value: &serde_json::Value, query: &str) -> Vec<TreeDisplayRow> {
    let empty = Vec::new();
    let list = value
        .get("messages")
        .or_else(|| value.get("userMessages"))
        .and_then(|v| v.as_array())
        .or_else(|| value.as_array())
        .unwrap_or(&empty);

    let q = query.trim().to_lowercase();
    let mut rows = Vec::new();
    for item in list {
        let entry_id = item
            .get("entryId")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if entry_id.is_empty() {
            continue;
        }
        let text = normalize_ws(item.get("text").and_then(|v| v.as_str()).unwrap_or(""));
        if !q.is_empty() && !text.to_lowercase().contains(&q) {
            continue;
        }
        let label = item.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string();
        rows.push(TreeDisplayRow {
            entry_id,
            depth: 0,
            is_last_sibling: true,
            role_label: "user".into(),
            preview: truncate_chars(&text, 220),
            has_label: !label.is_empty(),
            label,
            is_current_leaf: false,
            is_user: true,
        });
    }
    rows
}

/// Default selected index: current active leaf if visible, else last row (fork mode defaults to latest user message).
pub fn default_selected_index(rows: &[TreeDisplayRow], tree_result: Option<&serde_json::Value>) -> usize {
    if rows.is_empty() {
        return 0;
    }
    if let Some(tree) = tree_result {
        let leaf = tree.get("leafId").or_else(|| tree.get("leaf_id")).and_then(|v| v.as_str());
        if let Some(leaf) = leaf {
            if let Some(pos) = rows.iter().position(|r| r.entry_id == leaf) {
                return pos;
            }
        }
    }
    rows.len() - 1
}


// ---------------------------------------------------------------------------
// Rendering helpers
// ---------------------------------------------------------------------------

fn kbd_chip(text: &str, p: &ThemePalette) -> gpui_kit::Div {
    div()
        .h(px(17.))
        .px(px(5.))
        .rounded(px(3.))
        .bg(p.c(&p.bg_input))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(10.))
        .font_family(MONO_FONT)
        .text_color(p.c(&p.text_secondary))
        .child(text.to_string())
}

fn toolbar_icon_button(
    id: &'static str,
    icon_name: &'static str,
    icon_color: Hsla,
    btn_bg: Hsla,
    btn_border: Hsla,
    hover_bg: Hsla,
    tooltip_label: &'static str,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
    on_click: impl Fn(&mut PrimeAgentApp, &mut gpui_kit::Context<PrimeAgentApp>) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w(px(28.))
        .h(px(26.))
        .rounded(px(5.))
        .border_1()
        .border_color(btn_border)
        .bg(btn_bg)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(tip(tooltip_label))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _ev, _w, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }))
        .child(icon(icon_name, 14.0, icon_color))
}

fn icon_for_role<'a>(role_label: &str, is_user: bool) -> &'static str {
    if is_user {
        "user"
    } else if role_label == "tool" || role_label == "bash" {
        "code"
    } else if role_label == "compaction" {
        "compress"
    } else if role_label == "branch summary" {
        "branch"
    } else if role_label == "model" || role_label == "thinking" {
        "cpu"
    } else {
        "sparkles"
    }
}

fn set_status_msg(msg: String) {
    LAST_STATUS.with(|s| *s.borrow_mut() = msg);
}

fn close_tree_overlay(cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    set_session_tree_view_open(false);
    push_action(SessionTreeAction::Close);
    set_status_msg(String::new());
    cx.notify();
    cx.refresh_windows();
}

fn select_row_fields(
    entry_id: String,
    preview: String,
    is_current_leaf: bool,
    is_user: bool,
    is_fork_mode: bool,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) {
    // Official TUI behavior: selecting the already-current leaf is a local no-op that closes the overlay.
    if is_current_leaf && !is_fork_mode {
        close_tree_overlay(cx);
        return;
    }

    if is_fork_mode {
        push_action(SessionTreeAction::ForkFrom { entry_id });
    } else if is_user {
        push_action(SessionTreeAction::FillEditorAndTreeNav {
            entry_id,
            editor_text: preview,
        });
    } else {
        push_action(SessionTreeAction::Navigate { entry_id });
    }

    set_session_tree_view_open(false);
    cx.notify();
    cx.refresh_windows();
}

fn select_entry_at(
    rows: &[TreeDisplayRow],
    idx: usize,
    is_fork_mode: bool,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) {
    if let Some(row) = rows.get(idx) {
        select_row_fields(
            row.entry_id.clone(),
            row.preview.clone(),
            row.is_current_leaf,
            row.is_user,
            is_fork_mode,
            cx,
        );
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn scroll_selection_into_view(sh: &ScrollHandle, cur_sel: usize, total: usize, max_visible: usize, row_h: f32) {
    if total == 0 {
        return;
    }
    let cur_off_y = sh.offset().y.to_f64() as f32;
    let top_row = (-cur_off_y / row_h).floor().max(0.0) as usize;
    let vis = max_visible.min(total).max(1);
    if cur_sel < top_row {
        sh.set_offset(gpui_kit::point(px(0.), px(-(cur_sel as f32) * row_h)));
    } else if cur_sel >= top_row + vis {
        sh.set_offset(gpui_kit::point(px(0.), px(-((cur_sel + 1 - vis) as f32) * row_h)));
    }
}

/// Render the session tree overlay when open. Returns an empty `AnyElement` when closed so
/// callers can unconditionally include `render_session_tree_view(...)` in their root overlay stack.
pub fn render_session_tree_view(
    tree_json: Option<&serde_json::Value>,
    loading: bool,
    selected_idx: usize,
    p: &ThemePalette,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> AnyElement {
    if !session_tree_view_is_open() {
        return div().into_any_element();
    }

    let is_fork_mode = FORK_MODE.with(|m| m.get());
    let tools_visible = TREE_FILTER_TOOLS.with(|f| f.get());
    let filter_user = TREE_FILTER_USER.with(|f| f.get());
    let filter_labeled = TREE_FILTER_LABELED.with(|f| f.get());
    let query = TREE_SEARCH.with(|q| q.borrow().clone());

    // Build visible rows
    let rows: Vec<TreeDisplayRow> = if is_fork_mode {
        if let Some(tree) = tree_json {
            let has_flat = tree.get("flatNodes").is_some() || tree.get("flat_nodes").is_some() || tree.is_array() || tree.get("tree").is_some();
            if has_flat {
                build_fork_display_rows(tree, &query)
            } else {
                build_fork_rows_from_user_messages(tree, &query)
            }
        } else {
            Vec::new()
        }
    } else {
        let filter_mode: u8 = if filter_user { 1 } else if filter_labeled { 2 } else { 0 };
        match tree_json {
            Some(tree) => build_filtered_tree_rows(tree, tools_visible, filter_mode, &query),
            None => Vec::new(),
        }
    };

    let total = rows.len();
    let cur_sel = if total == 0 {
        0
    } else {
        // Sync external `selected_idx` changes; default on first open/data-load to leafId (or last row).
        if selected_idx != LAST_EXTERNAL_SEL.with(|l| l.get()) {
            LAST_EXTERNAL_SEL.with(|l| l.set(selected_idx));
            let internal = TREE_LOCAL_SEL.with(|s| s.get());
            if selected_idx != internal && selected_idx < total {
                TREE_LOCAL_SEL.with(|s| s.set(selected_idx));
            }
        }
        let init_flag = if is_fork_mode { FORK_INIT_DONE.with(|i| i.get()) } else { TREE_INIT_DONE.with(|i| i.get()) };
        if !init_flag && total > 0 {
            let def = default_selected_index(&rows, tree_json);
            TREE_LOCAL_SEL.with(|s| s.set(def));
            if is_fork_mode {
                FORK_INIT_DONE.with(|i| i.set(true));
            } else {
                TREE_INIT_DONE.with(|i| i.set(true));
            }
        }
        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(total - 1);
        TREE_LOCAL_SEL.with(|s| s.set(cur));
        cur
    };

    let scroll_handle = if is_fork_mode {
        FORK_SCROLL.with(|s| s.borrow().clone())
    } else {
        TREE_SCROLL.with(|s| s.borrow().clone())
    };
    scroll_selection_into_view(&scroll_handle, cur_sel, total, FORK_VISIBLE_ROWS, if is_fork_mode { FORK_ROW_H } else { TREE_ROW_H });

    let focus_handle = ensure_focus_handle(cx);
    if FOCUS_PENDING.with(|p| p.get()) {
        FOCUS_PENDING.with(|p| p.set(false));
        request_focus(focus_handle.clone(), cx);
    }

    // Colors strictly via `p.c(&p.xxx)`
    let bg_elevated = p.c(&p.bg_elevated);
    let bg_card = p.c(&p.bg_card);
    let bg_input = p.c(&p.bg_input);
    let bg_hover = p.c(&p.bg_hover);
    let bg_selected = p.c(&p.bg_selected);
    let accent_soft = p.c(&p.accent_soft);
    let border_subtle = p.c(&p.border_subtle);
    let border_strong = p.c(&p.border_strong);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);
    let warning = p.c(&p.warning);

    // ---- Toolbar ----
    let title_text = if is_fork_mode { "Fork from Message" } else { "Session tree" };
    let count_label = format!("{}", total);

    let mut header_left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(9.))
        .min_w_0()
        .child(icon(if is_fork_mode { "git-fork" } else { "branch" }, 15.0, accent))
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(text_primary)
                .child(title_text),
        )
        .child(
            div()
                .h(px(18.))
                .px(px(6.))
                .rounded(px(9.))
                .bg(bg_input)
                .border_1()
                .border_color(border_subtle)
                .flex()
                .items_center()
                .text_size(px(10.5))
                .font_family(MONO_FONT)
                .text_color(text_secondary)
                .child(count_label),
        );

    if loading {
        header_left = header_left.child(
            div()
                .text_size(px(10.5))
                .text_color(text_muted)
                .child("Loading..."),
        );
    }

    let eye_icon = if tools_visible { "eye" } else { "eye-off" };
    let eye_active = tools_visible;
    let eye_btn = toolbar_icon_button(
        "tree-btn-eye",
        eye_icon,
        if eye_active { accent } else { text_muted },
        if eye_active { accent_soft } else { bg_card },
        if eye_active { alpha(accent, 0.35) } else { border_subtle },
        bg_hover,
        if is_fork_mode { "Toggle user filter" } else { if tools_visible { "Hide tool results (Ctrl+T)" } else { "Show tool results (Ctrl+T)" } },
        cx,
        move |_this, cx| {
            if is_fork_mode {
                FORK_MODE.with(|m| m.set(false));
            } else {
                toggle_session_tree_tools_filter();
            }
            TREE_LOCAL_SEL.with(|s| s.set(0));
            cx.notify();
        },
    );

    let refresh_btn = toolbar_icon_button(
        "tree-btn-refresh",
        "refresh",
        text_secondary,
        bg_card,
        border_subtle,
        bg_hover,
        "Refresh tree",
        cx,
        move |_this, cx| {
            push_action(SessionTreeAction::Refresh);
            cx.notify();
        },
    );

    let close_btn = toolbar_icon_button(
        "tree-btn-close",
        "x",
        text_secondary,
        bg_card,
        border_subtle,
        bg_hover,
        "Close (Esc)",
        cx,
        move |_this, cx| {
            close_tree_overlay(cx);
        },
    );

    let header = div()
        .w_full()
        .h(px(44.))
        .px(px(14.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(border_subtle)
        .child(header_left)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .children(if is_fork_mode { None } else { Some(eye_btn) })
                .child(refresh_btn)
                .child(close_btn),
        );

    // Optional filter/search bar (only shown when user typed a query or toggled a non-default filter)
    let has_search_or_filter = !query.is_empty() || filter_user || filter_labeled;
    let mut search_bar_opt: Option<gpui_kit::Div> = None;
    if has_search_or_filter {
        let mut bar = div()
            .w_full()
            .px(px(14.))
            .py(px(7.))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .border_b_1()
            .border_color(border_subtle)
            .bg(bg_input)
            .child(icon("search", 12.5, text_muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.))
                    .font_family(MONO_FONT)
                    .text_color(if query.is_empty() { text_faint } else { text_primary })
                    .child(if query.is_empty() { "Type to search...".to_string() } else { query.clone() }),
            );
        if filter_user {
            bar = bar.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(accent_soft)
                    .text_size(px(10.))
                    .text_color(accent)
                    .child("user"),
            );
        }
        if filter_labeled {
            bar = bar.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(alpha(warning, 0.16))
                    .text_size(px(10.))
                    .text_color(warning)
                    .child("labeled"),
            );
        }
        search_bar_opt = Some(bar);
    }

    // ---- List body ----
    let row_h = if is_fork_mode { FORK_ROW_H } else { TREE_ROW_H };
    let visible_count = if is_fork_mode { FORK_VISIBLE_ROWS } else { 11 };
    let list_h = (total.min(visible_count).max(1) as f32) * row_h + 12.0;

    let mut list = div()
        .id("session-tree-list-scroll")
        .w_full()
        .max_h(px(LIST_MAX_H.min(list_h + 40.0)))
        .h(px(list_h))
        .overflow_y_scroll()
        .track_scroll(&scroll_handle)
        .flex()
        .flex_col()
        .p(px(6.))
        .gap(px(1.));

    if loading && total == 0 {
        list = list.child(
            div()
                .w_full()
                .h(px(140.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(icon("branch", 22.0, text_faint))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(text_muted)
                        .child("Loading session tree..."),
                ),
        );
    } else if total == 0 {
        let empty_text = if is_fork_mode {
            "No user messages available to fork from"
        } else if tree_json.is_none() {
            "No tree data yet - click refresh to load"
        } else {
            "No nodes match the current filter"
        };
        list = list.child(
            div()
                .w_full()
                .h(px(140.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(icon("message", 22.0, text_faint))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(text_muted)
                        .child(empty_text),
                ),
        );
    } else {
        for (idx, row) in rows.iter().enumerate() {
            let selected = idx == cur_sel;
            let is_user = row.is_user;
            let is_current_leaf = row.is_current_leaf;
            let entry_id = row.entry_id.clone();
            let row_is_in_branch = row.depth > 0 && row_ancestor_has_siblings(&rows, idx);
            let preview = row.preview.clone();
            let label_text = row.label.clone();
            let has_label = row.has_label;
            let depth = row.depth;

            let row_bg = if selected {
                bg_selected
            } else {
                bg_card
            };
            let row_border = if selected { alpha(accent, 0.45) } else { gpui_kit::Hsla::transparent_black() };
            let icon_col = if is_user {
                accent
            } else if row.role_label == "compaction" {
                warning
            } else if is_current_leaf {
                accent
            } else {
                text_muted
            };
            let icon_name = icon_for_role(&row.role_label, is_user);
            let text_col = if selected { text_primary } else { text_primary };


            // Build connector columns for depth levels 1..depth.
            // A vertical line at level L continues below this row only when an ancestor at level L
            // has another sibling after the current subtree (i.e. `is_last_sibling` of that ancestor is false).
            let mut connectors = div().flex().flex_row().items_stretch().h_full().flex_shrink_0();
            if !is_fork_mode && depth > 0 {
                for level in 1..=depth {
                    let is_cur_level = level == depth;
                    let cont = row_ancestor_continues(&rows, idx, level);
                    let line_color = if is_current_leaf { alpha(accent, 0.5) } else { border_strong };
                    let slot_w = px(16.);
                    let mut col = div()
                        .w(slot_w)
                        .h_full()
                        .flex_shrink_0()
                        .relative();
                    if !is_cur_level {
                        if cont {
                            col = col.child(div().absolute().left(px(7.)).top_0().bottom_0().w(px(1.)).bg(line_color));
                        }
                    } else {
                        // Upper stem + horizontal branch bar into the node
                        col = col
                            .child(div().absolute().left(px(7.)).top_0().h(px(17.)).w(px(1.)).bg(line_color))
                            .child(div().absolute().left(px(7.)).top(px(17.)).w(px(9.)).h(px(1.)).bg(line_color))
                            .when(cont, |d| {
                                d.child(div().absolute().left(px(7.)).top(px(17.)).bottom_0().w(px(1.)).bg(line_color))
                            });
                    }
                    connectors = connectors.child(col);
                }
            }

            let mut icon_cell = div()
                .w(px(24.))
                .h_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center();
            if row_is_in_branch {
                icon_cell = icon_cell.child(
                    div()
                        .w(px(5.))
                        .h(px(5.))
                        .rounded(px(2.5))
                        .bg(if is_current_leaf { accent } else { alpha(accent, 0.65) })
                        .mr(px(2.)),
                );
            }
            icon_cell = icon_cell.child(icon(icon_name, 13.5, icon_col));

            let mut main_col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(1.));

            let preview_div = div()
                .w_full()
                .text_size(px(12.))
                .line_clamp(if is_fork_mode { 1 } else { 1 })
                .text_ellipsis()
                .font_weight(if selected || is_current_leaf { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .text_color(if row.role_label == "tool" && !selected { text_secondary } else { text_col })
                .child(preview.clone());

            if is_fork_mode {
                main_col = main_col.child(preview_div).child(
                    div()
                        .text_size(px(10.))
                        .font_family(MONO_FONT)
                        .text_color(text_muted)
                        .child(format!("Message {} of {}", idx + 1, total)),
                );
            } else {
                main_col = main_col.child(preview_div);
            }

            // Right side accessories: label badge, fork-on-hover icon (user rows), current-leaf check
            let mut right_side = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_shrink_0();

            if has_label {
                right_side = right_side.child(
                    div()
                        .max_w(px(140.))
                        .px(px(6.))
                        .h(px(19.))
                        .rounded(px(9.5))
                        .bg(alpha(warning, 0.14))
                        .border_1()
                        .border_color(alpha(warning, 0.32))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .text_size(px(10.))
                        .text_color(warning)
                        .child(label_text.clone()),
                );
            }

            let fork_entry_id = entry_id.clone();
            if is_user {
                let fork_bg = bg_input;
                let fork_hover_bg = accent_soft;
                let fork_btn = div()
                    .id(SharedString::from(format!("tree-fork-btn-{}", idx)))
                    .w(px(22.))
                    .h(px(22.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(fork_bg)
                    .cursor_pointer()
                    .tooltip(tip("Fork new branch from here"))
                    .hover(move |s| s.bg(fork_hover_bg))
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                        cx.stop_propagation();
                        push_action(SessionTreeAction::ForkFrom { entry_id: fork_entry_id.clone() });
                        close_tree_overlay(cx);
                    }))
                    .child(icon("git-fork", 12.5, accent));
                right_side = right_side.child(fork_btn);
            }

            if is_current_leaf {
                right_side = right_side.child(icon("check", 14.0, accent));
            }

            let row_el = div()
                .id(SharedString::from(format!("tree-row-{}", idx)))
                .w_full()
                .h(px(row_h))
                .px(px(8.))
                .rounded(px(5.))
                .border_1()
                .border_color(row_border)
                .bg(row_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    cx.stop_propagation();
                    select_row_fields(entry_id.clone(), preview.clone(), is_current_leaf, is_user, is_fork_mode, cx);
                }))
                .child(connectors)
                .child(icon_cell)
                .child(main_col)
                .child(right_side);

            list = list.child(row_el);
        }
    }

    // ---- Footer status bar ----
    let status_override = LAST_STATUS.with(|s| s.borrow().clone());
    let right_status = if !status_override.is_empty() {
        status_override
    } else if let Some(sel_row) = rows.get(cur_sel) {
        format!("targetId: {}", short_id(&sel_row.entry_id))
    } else {
        "No selection".to_string()
    };

    let position_label = if total > 0 {
        format!("{}/{}", cur_sel + 1, total)
    } else {
        "0/0".to_string()
    };

    let footer = div()
        .w_full()
        .min_h(px(32.))
        .px(px(12.))
        .py(px(6.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .border_t_1()
        .border_color(border_subtle)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.))
                .flex_wrap()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(kbd_chip("Up/Down", p))
                        .child(div().text_size(px(10.)).text_color(text_faint).child("Select")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(kbd_chip("Enter", p))
                        .child(div().text_size(px(10.)).text_color(text_faint).child("Jump")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(kbd_chip("Ctrl+T", p))
                        .child(div().text_size(px(10.)).text_color(text_faint).child(if tools_visible { "No tools" } else { "Tools" })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(kbd_chip("Esc", p))
                        .child(div().text_size(px(10.)).text_color(text_faint).child("Close")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .flex_shrink_0()
                .child(
                    div()
                        .text_size(px(10.))
                        .font_family(MONO_FONT)
                        .text_color(text_secondary)
                        .child(position_label),
                )
                .child(
                    div()
                        .max_w(px(170.))
                        .text_size(px(10.))
                        .font_family(MONO_FONT)
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_color(text_faint)
                        .child(right_status),
                ),
        );

    let mut card = div()
        .id("session-tree-card")
        .w(px(TREE_CARD_W))
        .max_w_full()
        .max_h(px(TREE_MAX_H))
        .rounded(px(8.))
        .bg(bg_elevated)
        .border_1()
        .border_color(border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        .track_focus(&focus_handle)
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .capture_key_down(cx.listener({
            let rows_for_keys = rows.clone();
            move |_this, ev: &gpui_kit::KeyDownEvent, _window, cx| {
            let ks = &ev.keystroke;
            let key = ks.key.as_str();
            let ctrl = ks.modifiers.control || ks.modifiers.platform;

            if key == "escape" {
                cx.stop_propagation();
                if !TREE_SEARCH.with(|q| q.borrow().is_empty()) {
                    TREE_SEARCH.with(|q| q.borrow_mut().clear());
                } else {
                    close_tree_overlay(cx);
                }
                cx.notify();
                return;
            }

            if ctrl {
                match key {
                    "t" => {
                        cx.stop_propagation();
                        toggle_session_tree_tools_filter();
                        cx.notify();
                    }
                    "u" => {
                        cx.stop_propagation();
                        TREE_FILTER_USER.with(|f| f.set(!f.get()));
                        TREE_LOCAL_SEL.with(|s| s.set(0));
                        cx.notify();
                    }
                    "l" => {
                        cx.stop_propagation();
                        TREE_FILTER_LABELED.with(|f| f.set(!f.get()));
                        TREE_LOCAL_SEL.with(|s| s.set(0));
                        cx.notify();
                    }
                    "a" => {
                        cx.stop_propagation();
                        TREE_FILTER_USER.with(|f| f.set(false));
                        TREE_FILTER_LABELED.with(|f| f.set(false));
                        TREE_FILTER_TOOLS.with(|f| f.set(true));
                        TREE_LOCAL_SEL.with(|s| s.set(0));
                        cx.notify();
                    }
                    "d" => {
                        cx.stop_propagation();
                        TREE_FILTER_USER.with(|f| f.set(false));
                        TREE_FILTER_LABELED.with(|f| f.set(false));
                        TREE_FILTER_TOOLS.with(|f| f.set(true));
                        TREE_LOCAL_SEL.with(|s| s.set(0));
                        cx.notify();
                    }
                    "c" => {
                        cx.stop_propagation();
                        close_tree_overlay(cx);
                    }
                    _ => {}
                }
                return;
            }

            // Compute current visible count for wrap-around movement
            let n_now = rows_for_keys.len();
            match key {
                "up" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        TREE_LOCAL_SEL.with(|s| s.set((cur + n_now - 1) % n_now));
                        scroll_handle.scroll_to_item(TREE_LOCAL_SEL.with(|s| s.get()));
                    }
                    cx.notify();
                }
                "down" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        TREE_LOCAL_SEL.with(|s| s.set((cur + 1) % n_now));
                        scroll_handle.scroll_to_item(TREE_LOCAL_SEL.with(|s| s.get()));
                    }
                    cx.notify();
                }
                "pageup" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        let next = cur.saturating_sub(FORK_VISIBLE_ROWS);
                        TREE_LOCAL_SEL.with(|s| s.set(next));
                        scroll_handle.scroll_to_item(next);
                    }
                    cx.notify();
                }
                "pagedown" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        let next = (cur + FORK_VISIBLE_ROWS).min(n_now - 1);
                        TREE_LOCAL_SEL.with(|s| s.set(next));
                        scroll_handle.scroll_to_item(next);
                    }
                    cx.notify();
                }
                "home" => {
                    cx.stop_propagation();
                    TREE_LOCAL_SEL.with(|s| s.set(0));
                    scroll_handle.scroll_to_item(0);
                    cx.notify();
                }
                "end" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        TREE_LOCAL_SEL.with(|s| s.set(n_now - 1));
                        scroll_handle.scroll_to_item(n_now - 1);
                    }
                    cx.notify();
                }
                "enter" => {
                    cx.stop_propagation();
                    let cur = TREE_LOCAL_SEL.with(|s| s.get());
                    select_entry_at(&rows_for_keys, cur, is_fork_mode, cx);
                }
                "backspace" => {
                    cx.stop_propagation();
                    TREE_SEARCH.with(|q| {
                        let mut b = q.borrow_mut();
                        b.pop();
                    });
                    TREE_LOCAL_SEL.with(|s| s.set(0));
                    cx.notify();
                }
                _ => {
                    // TUI `Type to search`: append printable characters directly to searchQuery
                    if !ks.modifiers.alt {
                        if let Some(ch_str) = ks.key_char.as_ref().or_else(|| if key.chars().count() == 1 { Some(&ks.key) } else { None }) {
                            if ch_str.chars().all(|c| !c.is_control()) && !ch_str.is_empty() {
                                cx.stop_propagation();
                                TREE_SEARCH.with(|q| q.borrow_mut().push_str(ch_str));
                                TREE_LOCAL_SEL.with(|s| s.set(0));
                                cx.notify();
                            }
                        }
                    }
                }
            }
            }
        }))
        .child(header);

    if let Some(bar) = search_bar_opt {
        card = card.child(bar);
    }
    card = card.child(list).child(footer);

    let mut scrim = p.c(&p.bg_window);
    scrim.a = 0.52;

    deferred(
        div()
            .id("session-tree-backdrop")
            .absolute()
            .left(px(0.))
            .top(px(0.))
            .size_full()
            .bg(scrim)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .on_click(|_ev, _window, cx: &mut App| {
                set_session_tree_view_open(false);
                push_action(SessionTreeAction::Close);
                cx.refresh_windows();
            })
            .child(card),
    )
    .into_any_element()
}

/// Whether the vertical connector for depth level `level` (1-indexed) continues below row `idx`.
/// A parent branch line continues past this node iff its next sibling row (or subtree continuation)
/// exists further down the visible list at that depth level.
fn row_ancestor_continues(rows: &[TreeDisplayRow], idx: usize, level: usize) -> bool {
    // Find the row's ancestor at `level` (or itself when `level == rows[idx].depth`).
    let target_depth = level.min(rows[idx].depth);
    let mut anc_idx = idx;
    if rows[idx].depth > target_depth {
        for j in (0..idx).rev() {
            if rows[j].depth == target_depth {
                anc_idx = j;
                break;
            }
            if rows[j].depth < target_depth {
                break;
            }
        }
    }
    !rows[anc_idx].is_last_sibling
}

fn row_ancestor_has_siblings(rows: &[TreeDisplayRow], idx: usize) -> bool {
    let d = rows[idx].depth;
    // check siblings above
    for j in (0..idx).rev() {
        if rows[j].depth < d { break; }
        if rows[j].depth == d { return true; }
    }
    false
}

fn ensure_focus_handle(cx: &mut gpui_kit::Context<PrimeAgentApp>) -> FocusHandle {
    TREE_FOCUS.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    })
}

fn request_focus(fh: FocusHandle, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    if let Some(h) = cx.windows().into_iter().next() {
        let _ = h.update(cx, move |_view, window, app| {
            fh.focus(window, app);
        });
    }
}


// ---------------------------------------------------------------------------
// Unit tests (pure functions + action queue)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(id: &str, parent: Option<&str>, role: &str, text: &str, ts: &str) -> serde_json::Value {
        json!({
            "entry": {
                "id": id,
                "parentId": parent,
                "timestamp": ts,
                "type": "message",
                "message": {
                    "role": role,
                    "content": if text.is_empty() { json!([]) } else { json!([{"type": "text", "text": text}]) }
                }
            }
        })
    }

    #[test]
    fn single_branch_chain_depth_and_preview() {
        let tree = json!({
            "leafId": "n3",
            "flatNodes": [
                node("n1", None, "user", "Hello\nworld\t test", "2026-01-01T00:00:01Z"),
                node("n2", Some("n1"), "assistant", "Reply one", "2026-01-01T00:00:02Z"),
                node("n3", Some("n2"), "user", "Follow up", "2026-01-01T00:00:03Z")
            ]
        });
        let rows = build_tree_display_rows(&tree, true);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].entry_id, "n1");
        assert_eq!(rows[0].depth, 0);
        assert!(rows[0].is_last_sibling);
        assert!(rows[0].is_user);
        assert_eq!(rows[0].role_label, "user");
        assert_eq!(rows[0].preview, "Hello world test");
        assert_eq!(rows[1].entry_id, "n2");
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].role_label, "assistant");
        assert_eq!(rows[2].entry_id, "n3");
        assert_eq!(rows[2].depth, 2);
        assert!(rows[2].is_current_leaf);
        assert!(rows[2].is_user && rows[2].is_current_leaf);
    }

    #[test]
    fn branching_siblings_is_last_sibling_and_ordering() {
        // Out-of-order parentId / sibling input order: children of root are b2, b1, b3, sorted by timestamp.
        let tree = json!({
            "leafId": "b2",
            "flatNodes": [
                node("b3", Some("r"), "user", "third", "2026-01-01T00:00:04Z"),
                node("r", None, "user", "root", "2026-01-01T00:00:01Z"),
                node("b2", Some("r"), "assistant", "second", "2026-01-01T00:00:03Z"),
                node("b1", Some("r"), "assistant", "first", "2026-01-01T00:00:02Z"),
                node("b1-c", Some("b1"), "assistant", "child of b1", "2026-01-01T00:00:05Z")
            ]
        });
        let rows = build_tree_display_rows(&tree, true);
        let ids: Vec<&str> = rows.iter().map(|r| r.entry_id.as_str()).collect();
        // r -> [b1 (ts 02), b2 (ts 03), b3 (ts 04)]
        assert_eq!(ids, vec!["r", "b1", "b1-c", "b2", "b3"]);
        assert_eq!(rows[1].entry_id, "b1");
        assert!(!rows[1].is_last_sibling);
        assert_eq!(rows[2].entry_id, "b1-c");
        assert_eq!(rows[2].depth, 2);
        assert!(rows[2].is_last_sibling);
        assert_eq!(rows[3].entry_id, "b2");
        assert!(!rows[3].is_last_sibling);
        assert_eq!(rows[4].entry_id, "b3");
        assert!(rows[4].is_last_sibling);
        assert!(rows[3].is_current_leaf);
        // Default selected index finds current leaf
        assert_eq!(default_selected_index(&rows, Some(&tree)), 3);
    }

    #[test]
    fn missing_parent_and_self_cycle_defense() {
        let tree = json!({
            "leafId": "orphan1",
            "flatNodes": [
                node("orphan1", Some("missing-parent"), "user", "orphan", "2026-01-01T00:00:01Z"),
                node("self", Some("self"), "user", "self-loop", "2026-01-01T00:00:02Z"),
                {
                    "entry": { "id": "cycle-a", "parentId": "cycle-b", "type": "message", "message": {"role": "assistant", "content": "a"} },
                },
                {
                    "entry": { "id": "cycle-b", "parentId": "cycle-a", "type": "message", "message": {"role": "assistant", "content": "b"} },
                }
            ]
        });
        let rows = build_tree_display_rows(&tree, true);
        // Must not hang, must not lose nodes.
        assert_eq!(rows.len(), 4);
        let orphan = rows.iter().find(|r| r.entry_id == "orphan1").unwrap();
        assert_eq!(orphan.depth, 0);
        assert!(rows.iter().any(|r| r.entry_id == "self"));
    }

    #[test]
    fn filter_tool_rows_hides_tool_results_and_bookkeeping_keeps_leaf() {
        let tree = json!({
            "leafId": "tr-last",
            "flatNodes": [
                node("u1", None, "user", "run a command", "2026-01-01T00:00:01Z"),
                node("a-tool", Some("u1"), "assistant", "", "2026-01-01T00:00:02Z"),
                node("tr1", Some("a-tool"), "toolResult", "stdout output", "2026-01-01T00:00:03Z"),
                {
                    "entry": { "id": "mc", "parentId": "tr1", "type": "model_change", "modelId": "gpt" },
                    "timestamp": "2026-01-01T00:00:04Z"
                },
                node("tr-last", Some("tr1"), "toolResult", "latest tool result", "2026-01-01T00:00:05Z")
            ]
        });
        let with_tools = build_tree_display_rows(&tree, true);
        assert!(with_tools.iter().any(|r| r.entry_id == "tr1"));
        // model_change bookkeeping hidden in default mode even when show_tool_rows = true
        assert!(!with_tools.iter().any(|r| r.entry_id == "mc"));

        let no_tools = build_tree_display_rows(&tree, false);
        let ids: Vec<&str> = no_tools.iter().map(|r| r.entry_id.as_str()).collect();
        assert!(ids.contains(&"u1"));
        assert!(!ids.contains(&"tr1"));
        // Current active leaf is always preserved (TUI guarantee)
        assert!(ids.contains(&"tr-last"));
        assert!(no_tools.iter().find(|r| r.entry_id == "tr-last").unwrap().is_current_leaf);
    }

    #[test]
    fn filtered_hidden_parent_reconnects_descendants_to_nearest_visible_ancestor() {
        // u1 -> tool-result (hidden in no-tools) -> u2 (visible): u2 must appear as child of u1 (depth 1)
        let tree = json!({
            "leafId": "u2",
            "flatNodes": [
                node("u1", None, "user", "start", "2026-01-01T00:00:01Z"),
                node("tr", Some("u1"), "toolResult", "tool output", "2026-01-01T00:00:02Z"),
                node("u2", Some("tr"), "user", "next prompt", "2026-01-01T00:00:03Z")
            ]
        });
        let rows = build_tree_display_rows(&tree, false);
        let ids: Vec<&str> = rows.iter().map(|r| r.entry_id.as_str()).collect();
        assert_eq!(ids, vec!["u1", "u2"]);
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].depth, 1);
    }

    #[test]
    fn label_compaction_and_content_string_formats() {
        let tree = json!({
            "leafId": "c1",
            "flatNodes": [
                {
                    "entry": { "id": "u1", "parentId": null, "timestamp": "2026-01-01T00:00:01Z", "type": "message", "message": { "role": "user", "content": "plain string content" } },
                    "label": "checkpoint-1",
                    "labelTimestamp": "2026-01-01T00:00:09Z"
                },
                {
                    "entry": { "id": "c1", "parentId": "u1", "timestamp": "2026-01-01T00:00:02Z", "type": "compaction", "summary": "Old conversation compressed", "tokensBefore": 23500 },
                }
            ]
        });
        let rows = build_tree_display_rows(&tree, true);
        assert_eq!(rows[0].has_label, true);
        assert_eq!(rows[0].label, "checkpoint-1");
        assert_eq!(rows[0].preview, "plain string content");
        assert_eq!(rows[1].role_label, "compaction");
        assert!(rows[1].preview.contains("24k tokens") || rows[1].preview.contains("Compacted"));
        assert!(rows[1].preview.contains("Old conversation compressed"));
    }

    #[test]
    fn snake_case_parent_and_null_leaf_compat() {
        let tree = json!({
            "leaf_id": null,
            "flat_nodes": [
                { "entry": { "id": "a", "parent_id": null, "type": "message", "message": { "role": "user", "content": "first" } } },
                { "entry": { "id": "b", "parent_id": "a", "type": "message", "message": { "role": "assistant", "content": "second" } } }
            ]
        });
        let rows = build_tree_display_rows(&tree, true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].preview, "second");
    }

    #[test]
    fn fork_rows_from_user_messages_payload() {
        let payload = json!({
            "messages": [
                { "entryId": "e1", "text": "first prompt" },
                { "entryId": "e2", "text": "second\nprompt\nline" }
            ]
        });
        let rows = build_fork_rows_from_user_messages(&payload, "");
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_user);
        assert_eq!(rows[0].entry_id, "e1");
        assert_eq!(rows[1].preview, "second prompt line");
        let filtered = build_fork_rows_from_user_messages(&payload, "second");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].entry_id, "e2");
    }

    #[test]
    fn open_close_and_action_queue_contract() {
        assert!(!session_tree_view_is_open());
        set_session_tree_view_open(true);
        assert!(session_tree_view_is_open());
        assert!(!session_fork_view_is_open());
        set_session_fork_view_open(true);
        assert!(session_fork_view_is_open());
        set_session_tree_view_open(false);
        assert!(!session_tree_view_is_open());

        let _ = take_session_tree_actions();
        assert!(take_session_tree_actions().is_empty());
        push_action(SessionTreeAction::Refresh);
        push_action(SessionTreeAction::ForkFrom { entry_id: "x".into() });
        assert_eq!(
            drain_tree_actions_via_take(),
            vec![SessionTreeAction::Refresh, SessionTreeAction::ForkFrom { entry_id: "x".into() }]
        );
        assert!(take_session_tree_actions().is_empty());
    }

    #[test]
    fn multi_token_search_and_filter_modes() {
        let tree = json!({
            "leafId": "u2",
            "flatNodes": [
                node("u1", None, "user", "Fix auth token refresh", "2026-01-01T00:00:01Z"),
                node("a1", Some("u1"), "assistant", "Implemented retry logic", "2026-01-01T00:00:02Z"),
                node("u2", Some("a1"), "user", "Update docs now", "2026-01-01T00:00:03Z")
            ]
        });
        let s = build_filtered_tree_rows(&tree, true, 0, "auth  refresh");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].entry_id, "u1");

        let user_only = build_filtered_tree_rows(&tree, true, 1, "");
        assert_eq!(user_only.len(), 2);
        assert!(user_only.iter().all(|r| r.is_user));
        // When u1 (parent of hidden a1) and u2 are both user-only visible, u2 re-attaches to u1 at depth 1.
        assert_eq!(user_only[1].depth, 1);
    }

    #[test]
    fn connector_continuation_flags_follow_branch_boundaries() {
        // root
        //  |- b1
        //  |   |- b1-child
        //  |- b2 (last)
        let tree = json!({
            "leafId": "b2",
            "flatNodes": [
                node("root", None, "user", "root", "2026-01-01T00:00:01Z"),
                node("b1", Some("root"), "user", "b1", "2026-01-01T00:00:02Z"),
                node("b1-child", Some("b1"), "assistant", "c", "2026-01-01T00:00:03Z"),
                node("b2", Some("root"), "user", "b2", "2026-01-01T00:00:04Z")
            ]
        });
        let rows = build_tree_display_rows(&tree, true);
        assert_eq!(rows.len(), 4);
        // Row b1 (depth 1, not last): level 1 stem continues below
        assert!(row_ancestor_continues(&rows, 1, 1));
        // Row b1-child (depth 2, last): its own level 2 stem stops, but root's level 1 stem continues
        assert!(!row_ancestor_continues(&rows, 2, 2));
        assert!(row_ancestor_continues(&rows, 2, 1));
        // Row b2 (depth 1, last): level 1 stem stops
        assert!(!row_ancestor_continues(&rows, 3, 1));
    }
}
