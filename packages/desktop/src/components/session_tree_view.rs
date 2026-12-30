//! Session Branch Tree (`/tree` / Esc Esc) and Fork Position Selector (`/fork`) modal overlay.
//!
//! Independent component contract:
//! - Main integration only needs `pub mod session_tree_view;` in `src/components/mod.rs`,
//!   then render with `render_session_tree_view(...)` when `session_tree_view_is_open()` is true
//!   and drain `take_session_tree_actions()` to dispatch RPCs through the bridge.
//! - All colors come from `p.c(&p.xxx)`, all icons come from `assets/icons/` via `crate::icons::icon`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::base::ElementExt as _;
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
const TREE_MAX_H: f32 = 600.0;
const LIST_MAX_H: f32 = 420.0;
const TREE_ROW_H: f32 = 30.0;
const FORK_ROW_H: f32 = 44.0;
const FORK_VISIBLE_ROWS: usize = 9;
const VIRTUAL_OVERSCAN: usize = 6;
const MAX_CONNECTOR_COLS: usize = 6;
const CONNECTOR_SLOT_W: f32 = 16.0;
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
    #[allow(dead_code)]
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
    static TREE_MODEL_CACHE: RefCell<CachedTreeRows> = RefCell::new(CachedTreeRows::default());
    static TREE_LAST_RENDERED_ROWS: Cell<usize> = const { Cell::new(0) };
    static LAST_CLICK_INFO: Cell<(usize, u64)> = const { Cell::new((0, 0)) };
    static LAST_SCROLL_ANCHOR: Cell<(usize, usize)> = const { Cell::new((usize::MAX, usize::MAX)) };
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
        reset_tree_scroll_offsets();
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
    reset_tree_scroll_offsets();
}

fn reset_tree_scroll_offsets() {
    LAST_SCROLL_ANCHOR.with(|a| a.set((usize::MAX, usize::MAX)));
    TREE_SCROLL.with(|s| s.borrow().set_offset(gpui_kit::point(px(0.), px(0.))));
    FORK_SCROLL.with(|s| s.borrow().set_offset(gpui_kit::point(px(0.), px(0.))));
}

#[allow(dead_code)]
pub fn session_tree_tools_filter_enabled() -> bool {
    TREE_FILTER_TOOLS.with(|f| f.get())
}

pub fn take_session_tree_actions() -> Vec<SessionTreeAction> {
    TREE_ACTIONS.with(|q| q.borrow_mut().drain(..).collect())
}

#[allow(dead_code)]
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
    pub timestamp: String,
    pub has_prior_sibling: bool,
}

#[allow(dead_code)]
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
                        out.push(' ');
                    }
                }
            } else if let Some(s) = block.as_str() {
                out.push_str(s);
                out.push(' ');
            }
        }
        return out;
    }
    if let Some(obj) = content.as_object() {
        if let Some(t) = obj.get("text").and_then(|v| v.as_str()) {
            return t.to_string();
        }
    }
    String::new()
}

/// Secondary text used when an assistant turn has no visible `text` blocks:
/// summarizes thinking-only turns, tool calls, image attachments, or summary fields
/// so a rendered row never ends up with an invisible/empty label.
fn fallback_message_text(msg: &serde_json::Value, obj: &serde_json::Value, entry_id: &str) -> String {
    let content = msg.get("content").unwrap_or(&serde_json::Value::Null);
    if let Some(arr) = content.as_array() {
        let mut tool_names: Vec<&str> = Vec::new();
        let mut thinking_text = String::new();
        let mut image_count = 0usize;
        for b in arr {
            if let Some(bo) = b.as_object() {
                let bt = bo.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if bt == "toolCall" || bt == "tool_call" {
                    let n = bo.get("name").or_else(|| bo.get("toolName")).and_then(|v| v.as_str()).unwrap_or("tool");
                    tool_names.push(n);
                } else if bt == "thinking" && thinking_text.is_empty() {
                    if let Some(th) = bo.get("thinking").and_then(|v| v.as_str()) {
                        thinking_text = normalize_ws(th);
                    }
                } else if bt == "image" {
                    image_count += 1;
                }
            }
        }
        if !tool_names.is_empty() {
            let head = tool_names[0];
            if tool_names.len() > 1 {
                return truncate_chars(&format!("[{}] (+{} more tool calls)", head, tool_names.len() - 1), PREVIEW_MAX_CHARS);
            }
            return truncate_chars(&format!("[{} call]", head), PREVIEW_MAX_CHARS);
        }
        if !thinking_text.is_empty() {
            return truncate_chars(&format!("(thinking) {}", thinking_text), PREVIEW_MAX_CHARS);
        }
        if image_count > 0 {
            return format!("[{} image attachment{}]", image_count, if image_count > 1 { "s" } else { "" });
        }
    }
    for key in ["summary", "title", "text", "label", "preview", "content"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            let norm = normalize_ws(s);
            if !norm.is_empty() {
                return truncate_chars(&norm, PREVIEW_MAX_CHARS);
            }
        }
    }
    format!("(no text message {})", short_id(entry_id))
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
        .or_else(|| flat.get("parentId"))
        .or_else(|| flat.get("parent_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && *s != entry_id.as_str())
        .map(|s| s.to_string());

    let timestamp = obj
        .get("timestamp")
        .or_else(|| flat.get("timestamp"))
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
                    } else {
                        fallback_message_text(msg, entry, &entry_id)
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
            let body = if text.is_empty() { format!("[{}] (no content)", custom_type) } else { format!("[{}] {}", custom_type, text) };
            ("message".to_string(), truncate_chars(&body, PREVIEW_MAX_CHARS))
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
            let detail = obj.get("data").and_then(|d| d.get("summary").or_else(|| d.get("message"))).and_then(|v| v.as_str()).unwrap_or("");
            let text = if detail.is_empty() { format!("Custom: {}", ct) } else { format!("[{}] {}", ct, normalize_ws(detail)) };
            ("custom".to_string(), truncate_chars(&text, PREVIEW_MAX_CHARS))
        }
        "service_tier_change" => {
            let tier = obj.get("serviceTier").or_else(|| obj.get("service_tier")).and_then(|v| v.as_str()).unwrap_or("default");
            ("service tier".to_string(), format!("Service tier: {}", tier))
        }
        "session_info" => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("untitled");
            ("session".to_string(), format!("Title: {}", name))
        }
        other => {
            let preview = obj.get("summary").and_then(|v| v.as_str()).map(normalize_ws).filter(|s| !s.is_empty())
                .unwrap_or_else(|| other.replace('_', " "));
            let text = if preview.is_empty() { format!("[{} {}]", other, short_id(&entry_id)) } else { preview };
            ("entry".to_string(), truncate_chars(&text, PREVIEW_MAX_CHARS))
        }
    };

    let preview = if preview.trim().is_empty() {
        format!("[{} {}]", role_label, short_id(&entry_id))
    } else {
        preview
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
    parent_idx: Vec<Option<usize>>,
    dfs_order: Vec<usize>,
}

impl TreeIndex {
    fn build(tree_result: &serde_json::Value) -> Self {
        // Unwrap common RPC envelopes `{ data: { flatNodes... } }` or `{ result: { flatNodes... } }` defensively.
        let inner = ["data", "result"]
            .iter()
            .filter_map(|k| tree_result.get(*k))
            .find(|v| v.get("flatNodes").is_some() || v.get("flat_nodes").is_some() || v.get("tree").is_some())
            .unwrap_or(tree_result);
        let tree_result = inner;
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
            // Support nested tree format `{ tree: [{ entry, label, children: [...] }] }` iteratively (stack-safe on deep trees).
            let mut stack: Vec<&serde_json::Value> = arr.iter().rev().collect();
            while let Some(n) = stack.pop() {
                flat_nodes.push(n.clone());
                if let Some(ch) = n.get("children").and_then(|c| c.as_array()) {
                    for child in ch.iter().rev() {
                        stack.push(child);
                    }
                }
            }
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
        // Memoized cycle detection over parent links so a 500-node chain is O(N), never O(N^2).
        let mut parent_state: Vec<u8> = vec![0; raws.len()]; // 0=unknown, 1=visiting, 2=acyclic, 3=cyclic
        let mut cyclic_node: Vec<bool> = vec![false; raws.len()];
        for start in 0..raws.len() {
            if parent_state[start] != 0 { continue; }
            let mut chain: Vec<usize> = Vec::new();
            let mut cur = Some(start);
            let mut end_state = 2u8;
            while let Some(c) = cur {
                if parent_state[c] == 1 {
                    if let Some(cyc_start) = chain.iter().position(|&x| x == c) {
                        for &cn in &chain[cyc_start..] { cyclic_node[cn] = true; }
                    }
                    break;
                }
                if parent_state[c] >= 2 {
                    end_state = parent_state[c];
                    break;
                }
                parent_state[c] = 1;
                chain.push(c);
                cur = raws[c].parent_id.as_ref().and_then(|pid| by_id.get(pid).copied()).filter(|&p| p != c);
            }
            for cn in chain {
                parent_state[cn] = if cyclic_node[cn] { 3 } else { end_state.min(2) };
            }
        }

        let mut parent_idx: Vec<Option<usize>> = vec![None; raws.len()];
        for (i, n) in raws.iter().enumerate() {
            let p = n
                .parent_id
                .as_ref()
                .and_then(|pid| by_id.get(pid).copied())
                .filter(|&p| p != i && !cyclic_node[p]);

            parent_idx[i] = p;
            if let Some(p) = p {
                children_all.entry(p).or_default().push(i);
            } else {
                // Missing parent (orphan) or cyclic link: attach as root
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

        Self { raws, parent_idx, dfs_order }
    }

    fn find_nearest_visible_ancestor(&self, start_idx: usize, visible: &HashSet<usize>) -> Option<usize> {
        // `parent_idx` is already cycle-free from `TreeIndex::build`, so a single bounded walk suffices.
        let mut cur = self.parent_idx.get(start_idx).copied().flatten();
        let mut steps = 0;
        while let Some(p) = cur {
            steps += 1;
            if p == start_idx || steps > self.raws.len() {
                return None;
            }
            if visible.contains(&p) {
                return Some(p);
            }
            cur = self.parent_idx.get(p).copied().flatten();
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
                } else if n.role_label == "assistant" && n.preview.trim().is_empty() {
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
    let mut stack: Vec<(usize, usize, bool, bool)> = Vec::new();
    let mut emitted_rows = vec![false; ti.raws.len()];
    for (pos, &r) in roots_visible.iter().enumerate().rev() {
        stack.push((r, 0, pos + 1 == roots_visible.len(), pos > 0));
    }
    while let Some((idx, depth, is_last, has_prior)) = stack.pop() {
        if idx >= ti.raws.len() || emitted_rows[idx] {
            continue;
        }
        emitted_rows[idx] = true;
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
            timestamp: n.timestamp.clone(),
            has_prior_sibling: has_prior,
        });
        if let Some(ch) = visible_children.get(&Some(idx)) {
            for (pos, &c) in ch.iter().enumerate().rev() {
                stack.push((c, depth + 1, pos + 1 == ch.len(), pos > 0));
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
#[allow(dead_code)]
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
            .or_else(|| item.get("entry_id"))
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if entry_id.is_empty() {
            continue;
        }
        let text = normalize_ws(item.get("text").and_then(|v| v.as_str()).unwrap_or(""));
        if !q.is_empty() && !text.to_lowercase().contains(&q) {
            let lbl = item.get("label").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            if !lbl.contains(&q) { continue; }
        }
        let label = item.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let preview = if text.is_empty() { "(empty message)".to_string() } else { truncate_chars(&text, 220) };
        rows.push(TreeDisplayRow {
            entry_id,
            depth: 0,
            is_last_sibling: true,
            role_label: "user".into(),
            preview,
            has_label: !label.is_empty(),
            label,
            is_current_leaf: false,
            is_user: true,
            timestamp: String::new(),
            has_prior_sibling: false,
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
    tooltip_label: impl Into<String>,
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
    crate::components::composer::request_composer_focus(cx);
}

/// Handle Escape for the Session Tree / Fork modal from `EscapeGlobal`.
/// Returns `(handled, closed_overlay)`: clears an active search query before closing.
pub fn handle_session_tree_escape(cx: &mut gpui_kit::Context<PrimeAgentApp>) -> (bool, bool) {
    if !session_tree_view_is_open() && !session_fork_view_is_open() {
        return (false, false);
    }
    let cleared_search = TREE_SEARCH.with(|q| {
        let mut b = q.borrow_mut();
        if b.is_empty() {
            false
        } else {
            b.clear();
            true
        }
    });
    if cleared_search {
        TREE_LOCAL_SEL.with(|s| s.set(0));
        reset_tree_scroll_offsets();
        cx.notify();
        return (true, false);
    }
    close_tree_overlay(cx);
    (true, true)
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


#[derive(Default)]
struct CachedTreeRows {
    json_ptr: usize,
    is_fork: bool,
    tools_visible: bool,
    filter_user: bool,
    filter_labeled: bool,
    query: String,
    rows: Vec<TreeDisplayRow>,
    built_once: bool,
}

fn rows_for_render(
    tree_json: Option<&serde_json::Value>,
    is_fork_mode: bool,
    tools_visible: bool,
    filter_user: bool,
    filter_labeled: bool,
    query: &str,
) -> Vec<TreeDisplayRow> {
    let ptr = tree_json.map(|t| t as *const serde_json::Value as usize).unwrap_or(0);
    let hit = TREE_MODEL_CACHE.with(|c| {
        let c = c.borrow();
        c.built_once
            && c.json_ptr == ptr
            && c.is_fork == is_fork_mode
            && c.tools_visible == tools_visible
            && c.filter_user == filter_user
            && c.filter_labeled == filter_labeled
            && c.query == query
    });
    if hit {
        return TREE_MODEL_CACHE.with(|c| c.borrow().rows.clone());
    }

    let rows: Vec<TreeDisplayRow> = if is_fork_mode {
        match tree_json {
            Some(tree) => {
                let has_flat = tree.get("flatNodes").is_some()
                    || tree.get("flat_nodes").is_some()
                    || tree.is_array()
                    || tree.get("tree").is_some();
                if has_flat {
                    build_fork_display_rows(tree, query)
                } else {
                    build_fork_rows_from_user_messages(tree, query)
                }
            }
            None => Vec::new(),
        }
    } else {
        let filter_mode: u8 = if filter_user { 1 } else if filter_labeled { 2 } else { 0 };
        match tree_json {
            Some(tree) => build_filtered_tree_rows(tree, tools_visible, filter_mode, query),
            None => Vec::new(),
        }
    };
    let out = rows.clone();
    TREE_MODEL_CACHE.with(|c| {
        *c.borrow_mut() = CachedTreeRows {
            json_ptr: ptr,
            is_fork: is_fork_mode,
            tools_visible,
            filter_user,
            filter_labeled,
            query: query.to_string(),
            rows: out,
            built_once: true,
        };
    });
    rows
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn scroll_selection_into_view(sh: &ScrollHandle, cur_sel: usize, total: usize, viewport_h: f32, row_h: f32) {
    if total == 0 || viewport_h <= 0.0 || row_h <= 0.0 {
        return;
    }
    let cur_off_y = f32::from(sh.offset().y).abs().min(sh.max_offset().y.to_f64() as f32);
    let max_off_y = sh.max_offset().y.to_f64() as f32;
    let top_row = (cur_off_y / row_h).floor().max(0.0) as usize;
    let vis = ((viewport_h / row_h).floor() as usize).max(1);
    let target_off = if cur_sel < top_row {
        (cur_sel as f32) * row_h
    } else if cur_sel >= top_row + vis {
        ((cur_sel + 1 - vis) as f32) * row_h
    } else {
        cur_off_y
    };
    let clamped = target_off.clamp(0.0, if max_off_y > 0.0 { max_off_y } else { (total as f32) * row_h - viewport_h }.max(0.0));
    if (clamped - cur_off_y).abs() > 0.5 {
        sh.set_offset(gpui_kit::point(px(0.), px(-clamped)));
    }
}

/// Compute the virtualized row window `[start, end)` for a vertical scroll offset in pixels.
/// `offset_px` is the positive scroll distance from the top. Overscan rows are included
/// above and below the viewport so fast scrolling and wheel ticks never show blank gaps.
pub fn visible_range(offset_px: f32, viewport_h: f32, row_h: f32, total: usize, overscan: usize) -> (usize, usize) {
    if total == 0 || row_h <= 0.0 || viewport_h <= 0.0 {
        return (0, 0);
    }
    let first = (offset_px.max(0.0) / row_h).floor() as usize;
    let span = (viewport_h / row_h).ceil() as usize + 1;
    let start = first.saturating_sub(overscan).min(total);
    let end = (first.saturating_add(span).saturating_add(overscan)).min(total);
    (start, end.max(start))
}

/// Connector continuation flags for at most `max_cols` visual gutter columns of a row at
/// `index` with visual `depth`, without any O(depth) backward scan per row.
fn connector_flags_for_row(rows: &[TreeDisplayRow], index: usize, depth: usize, max_cols: usize) -> Vec<bool> {
    if depth == 0 || max_cols == 0 {
        return Vec::new();
    }
    // Display indentation: for huge linear chains we compress visual columns so text is never pushed out.
    let vis_depth = visual_depth(depth);
    let target_cols = vis_depth.min(max_cols);
    if target_cols == 0 {
        return Vec::new();
    }
    let mut flags = vec![true; target_cols];
    // Outermost (leftmost) gutter continuation: find nearest ancestor with visible sibling below.
    // Walk backwards at most to the start of the current contiguous block or until we find levels.
    let mut levels_found: Vec<usize> = Vec::new();
    if target_cols <= depth {
        for j in (0..index).rev() {
            let d = visual_depth(rows[j].depth);
            if d < vis_depth {
                // Found an ancestor at display level d (if not already recorded)
                if !levels_found.contains(&d) {
                    // Only relevant when d maps to one of our leftmost columns
                    if d >= 1 {
                        let col = (d - 1).min(target_cols - 1);
                        if col < target_cols {
                            flags[col] = !rows[j].is_last_sibling;
                        }
                    }
                    levels_found.push(d);
                    if levels_found.len() >= target_cols {
                        break;
                    }
                }
            }
        }
    }
    // Current level stem continues iff this row has a later sibling
    if let Some(last) = flags.last_mut() {
        *last = !rows[index].is_last_sibling;
    }
    flags
}

/// Compress deep linear chains into bounded visual indentation so row text stays inside the card.
/// 0..=8 levels indent normally; beyond 8 levels it steps by 1 per 4 levels up to 14 columns,
/// and the renderer caps painted connector columns at `MAX_CONNECTOR_COLS`.
fn visual_depth(raw_depth: usize) -> usize {
    if raw_depth <= 8 {
        raw_depth
    } else {
        8 + (raw_depth - 8) / 4
    }
}

/// Effective indent slot count actually drawn for a row (capped so text always fits).
fn effective_indent_cols(depth: usize) -> usize {
    visual_depth(depth).min(MAX_CONNECTOR_COLS)
}

fn format_short_time(ts: &str) -> String {
    // ISO8601 "2026-12-29T11:27:13.873Z" -> "11:27"
    if let Some(t_pos) = ts.find('T') {
        if let Some(t) = ts.get(t_pos + 1..) {
            let mut chars = t.chars();
            let prefix: String = (&mut chars).take(5).collect();
            if prefix.chars().count() == 5 {
                return prefix;
            }
        }
    }
    String::new()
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

    // Build visible rows (cached per JSON pointer + filter state so hover/wheel frames do not re-parse 419+ nodes)
    let rows: Vec<TreeDisplayRow> = rows_for_render(
        tree_json,
        is_fork_mode,
        tools_visible,
        filter_user,
        filter_labeled,
        &query,
    );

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
    let row_h = if is_fork_mode { FORK_ROW_H } else { TREE_ROW_H };
    let visible_cap = if is_fork_mode { FORK_VISIBLE_ROWS } else { 12 };
    let list_h = ((total.min(visible_cap).max(1) as f32) * row_h + 12.0).min(LIST_MAX_H);
    let anchor = (cur_sel, total);
    if LAST_SCROLL_ANCHOR.with(|a| a.get()) != anchor {
        scroll_selection_into_view(&scroll_handle, cur_sel, total, list_h, row_h);
        LAST_SCROLL_ANCHOR.with(|a| a.set(anchor));
    }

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
        if is_fork_mode {
            "Toggle user filter".to_string()
        } else if tools_visible {
            format!("Hide tool results ({})", crate::platform::fmt_shortcut("Ctrl+T"))
        } else {
            format!("Show tool results ({})", crate::platform::fmt_shortcut("Ctrl+T"))
        },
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
    let has_search_or_filter = !query.is_empty() || filter_user || filter_labeled || (!tools_visible && !is_fork_mode);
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
        if !tools_visible && !is_fork_mode {
            bar = bar.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(accent_soft)
                    .text_size(px(10.))
                    .text_color(accent)
                    .child(format!("No tools ({} to show)", crate::platform::fmt_shortcut("Ctrl+T"))),
            );
        }
        search_bar_opt = Some(bar);
    }

    // ---- List body (virtualized + scrollbar) ----
    let offset_y = (-f32::from(scroll_handle.offset().y)).max(0.0);

    let list_viewport: AnyElement = if loading && total == 0 {
        div()
            .w_full()
            .h(px(180.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(icon("branch", 22.0, text_faint))
            .child(div().text_size(px(12.)).text_color(text_muted).child("Loading session tree..."))
            .into_any_element()
    } else if total == 0 {
        let empty_text = if is_fork_mode {
            "No user messages available to fork from"
        } else if tree_json.is_none() {
            "No tree data yet - click refresh to load"
        } else {
            "No nodes match the current filter"
        };
        div()
            .w_full()
            .h(px(180.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(icon("message", 22.0, text_faint))
            .child(div().text_size(px(12.)).text_color(text_muted).child(empty_text))
            .into_any_element()
    } else {
        let (win_start, win_end) = visible_range(offset_y, list_h, row_h, total, VIRTUAL_OVERSCAN);
        TREE_LAST_RENDERED_ROWS.with(|c| c.set(win_end.saturating_sub(win_start)));
        LAST_SCROLL_ANCHOR.with(|a| a.set((cur_sel, total)));

        // Precompute visible children presence per row index (O(1) lookup instead of per-row scan)
        let mut spacer = div()
            .w_full()
            .relative()
            .h(px((total as f32) * row_h));

        for idx in win_start..win_end {
            let row = &rows[idx];
            let selected = idx == cur_sel;
            let is_user = row.is_user;
            let is_current_leaf = row.is_current_leaf;
            let entry_id = row.entry_id.clone();
            let preview = row.preview.clone();
            let label_text = row.label.clone();
            let has_label = row.has_label;
            let role_label = row.role_label.clone();
            let short_time = format_short_time(&row.timestamp);

            let icon_col = if is_user {
                accent
            } else if role_label == "compaction" {
                warning
            } else if is_current_leaf {
                accent
            } else {
                text_muted
            };
            let icon_name = icon_for_role(&role_label, is_user);

            let mut main_row = div()
                .w_full()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .overflow_hidden();

            // Tree connectors + optional branch dot + role icon
            let indent_cols = if is_fork_mode { 0 } else { effective_indent_cols(row.depth) };
            let mut indent_wrap = div().flex().flex_row().items_center().flex_shrink_0();
            if indent_cols > 0 {
                let flags = connector_flags_for_row(&rows, idx, row.depth, MAX_CONNECTOR_COLS);
                let line_color = if is_current_leaf { alpha(accent, 0.55) } else { border_strong };
                for (level_i, cont) in flags.iter().enumerate() {
                    let is_cur_level = level_i + 1 == indent_cols;
                    let mut col = div()
                        .w(px(CONNECTOR_SLOT_W))
                        .h(px(row_h))
                        .flex_shrink_0()
                        .relative();
                    if !is_cur_level {
                        if *cont {
                            col = col.child(div().absolute().left(px(7.)).top_0().bottom_0().w(px(1.)).bg(line_color));
                        }
                    } else {
                        col = col
                            .child(div().absolute().left(px(7.)).top_0().h(px(row_h / 2.0)).w(px(1.)).bg(line_color))
                            .child(div().absolute().left(px(7.)).top(px(row_h / 2.0)).w(px(7.)).h(px(1.)).bg(line_color))
                            .when(*cont, |d| {
                                d.child(div().absolute().left(px(7.)).top(px(row_h / 2.0)).bottom_0().w(px(1.)).bg(line_color))
                            });
                    }
                    indent_wrap = indent_wrap.child(col);
                }
            }

            let mut icon_cell = div()
                .w(px(22.))
                .h(px(22.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center();
            icon_cell = icon_cell.child(icon(icon_name, 13.5, icon_col));

            // Compact role tag badge
            let role_badge_text: &'static str = if is_user {
                "User"
            } else if role_label == "assistant" {
                "Asst"
            } else if role_label == "tool" {
                "Tool"
            } else if role_label == "bash" {
                "Bash"
            } else if role_label == "compaction" {
                "Compact"
            } else {
                "Note"
            };

            main_row = main_row
                .child(indent_wrap)
                .child(icon_cell)
                .child(
                    div()
                        .w(px(44.))
                        .flex_shrink_0()
                        .text_size(px(10.))
                        .text_color(if is_user { accent } else { text_muted })
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(role_badge_text),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .font_weight(if selected || is_current_leaf { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                        .text_color(if role_label == "tool" && !selected { text_secondary } else { text_primary })
                        .child(preview.clone()),
                );

            // Right side accessories: label badge, timestamp, fork button, current-leaf marker
            let mut right_side = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_shrink_0();

            if has_label {
                right_side = right_side.child(
                    div()
                        .max_w(px(130.))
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
            if !short_time.is_empty() {
                right_side = right_side.child(
                    div()
                        .text_size(px(10.))
                        .font_family(MONO_FONT)
                        .text_color(text_faint)
                        .child(short_time),
                );
            }

            if is_fork_mode {
                right_side = right_side.child(
                    div()
                        .text_size(px(10.))
                        .font_family(MONO_FONT)
                        .text_color(text_muted)
                        .child(format!("#{}", idx + 1)),
                );
            }

            if is_user {
                let fork_entry_id = entry_id.clone();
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

            // Selected indicator bar (2px accent on left edge)
            let left_bar = div().w(px(2.)).h(px(row_h - 10.)).flex_shrink_0().rounded(px(1.)).bg(if selected { accent } else { gpui_kit::Hsla::transparent_black() });

            let row_bg = if selected {
                bg_selected
            } else {
                gpui_kit::Hsla::transparent_black()
            };

            let row_idx = idx;
            let click_entry_id = entry_id.clone();
            let click_preview = preview.clone();
            let row_el = div()
                .id(SharedString::from(format!("tree-row-{}", idx)))
                .debug_selector(move || format!("session-tree-row-{}", row_idx))
                .absolute()
                .left(px(4.))
                .right(px(16.))
                .top(px(idx as f32 * row_h + 3.))
                .h(px(row_h - 4.))
                .pl(px(4.))
                .pr(px(8.))
                .rounded(px(5.))
                .bg(row_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .overflow_hidden()
                .cursor_pointer()
                .hover(move |s| s.bg(if selected { bg_selected } else { bg_hover }))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, ev: &gpui_kit::ClickEvent, _w, cx| {
                    cx.stop_propagation();
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let prev_click = LAST_CLICK_INFO.with(|c| c.get());
                    LAST_CLICK_INFO.with(|c| c.set((row_idx, now_ms)));
                    TREE_LOCAL_SEL.with(|s| s.set(row_idx));
                    LAST_SCROLL_ANCHOR.with(|a| a.set((row_idx, total)));
                    cx.notify();
                    if ev.click_count() >= 2 || (now_ms.saturating_sub(prev_click.1) < 320 && prev_click.0 == row_idx) {
                        select_row_fields(
                            click_entry_id.clone(),
                            click_preview.clone(),
                            is_current_leaf,
                            is_user,
                            is_fork_mode,
                            cx,
                        );
                    }
                }))
                .child(left_bar)
                .child(main_row)
                .child(right_side);

            spacer = spacer.child(row_el);
        }

        div()
            .relative()
            .w_full()
            .h(px(list_h))
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("session-tree-list-scroll")
                    .debug_selector(|| "session-tree-list-viewport".to_string())
                    .w_full()
                    .h_full()
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .track_scroll(&scroll_handle)
                    .on_scroll(cx.listener(move |_this, _ev: &gpui_kit::ScrollEvent, _w, cx| {
                        // Consume scroll inside the modal so background chat never scrolls together.
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .child(spacer),
            )
            .child(Scrollbar::vertical(&scroll_handle).mode(ScrollbarMode::Always))
            .into_any_element()
    };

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
                        .child(kbd_chip(&crate::platform::fmt_shortcut("Ctrl+T"), p))
                        .child(div().text_size(px(10.)).text_color(text_faint).child(if tools_visible { "No tools" } else { "With tools" })),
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
        .debug_selector(|| "session-tree-card".to_string())
        .w(px(TREE_CARD_W))
        .min_w(px(520.))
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
        .on_prepaint({
            let fh = focus_handle.clone();
            move |_bounds, window, cx| {
                if FOCUS_PENDING.with(|p| p.get()) {
                    FOCUS_PENDING.with(|p| p.set(false));
                    fh.focus(window, cx);
                }
            }
        })
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .capture_key_down(cx.listener({
            let rows_for_keys = rows.clone();
            move |_this, ev: &gpui_kit::KeyDownEvent, _window, cx| {
            let ks = &ev.keystroke;
            let key = ks.key.as_str();
            let secondary = ks.modifiers.secondary(cx);

            if key == "escape" {
                cx.stop_propagation();
                let _ = handle_session_tree_escape(cx);
                return;
            }

            if secondary && !ks.modifiers.alt {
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
                        reset_tree_scroll_offsets();
                        cx.notify();
                    }
                    "l" => {
                        cx.stop_propagation();
                        TREE_FILTER_LABELED.with(|f| f.set(!f.get()));
                        TREE_LOCAL_SEL.with(|s| s.set(0));
                        reset_tree_scroll_offsets();
                        cx.notify();
                    }
                    "a" => {
                        cx.stop_propagation();
                        TREE_FILTER_USER.with(|f| f.set(false));
                        TREE_FILTER_LABELED.with(|f| f.set(false));
                        TREE_FILTER_TOOLS.with(|f| f.set(true));
                        TREE_LOCAL_SEL.with(|s| s.set(0));
                        reset_tree_scroll_offsets();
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

            // Compute current visible count for movement (no wrap-around on Up/Down like VS Code)
            let n_now = rows_for_keys.len();
            let page_step = if is_fork_mode { FORK_VISIBLE_ROWS } else { 12 };
            let move_to = |next: usize, sh: &ScrollHandle, cx: &mut gpui_kit::Context<PrimeAgentApp>| {
                let clamped = next.min(n_now.saturating_sub(1));
                TREE_LOCAL_SEL.with(|s| s.set(clamped));
                // Anchor tracking ensures scroll_selection_into_view only runs on selection change.
                LAST_SCROLL_ANCHOR.with(|a| a.set((clamped, n_now)));
                scroll_selection_into_view(sh, clamped, n_now, page_step as f32 * row_h + 12.0, row_h);
                cx.notify();
            };
            match key {
                "up" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        move_to(cur.saturating_sub(1), &scroll_handle, cx);
                    }
                }
                "down" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        move_to(cur + 1, &scroll_handle, cx);
                    }
                }
                "pageup" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        move_to(cur.saturating_sub(page_step), &scroll_handle, cx);
                    }
                }
                "pagedown" => {
                    cx.stop_propagation();
                    if n_now > 0 {
                        let cur = TREE_LOCAL_SEL.with(|s| s.get()).min(n_now - 1);
                        move_to(cur + page_step, &scroll_handle, cx);
                    }
                }
                "home" => {
                    cx.stop_propagation();
                    if n_now > 0 { move_to(0, &scroll_handle, cx); }
                }
                "end" => {
                    cx.stop_propagation();
                    if n_now > 0 { move_to(n_now - 1, &scroll_handle, cx); }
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
                    reset_tree_scroll_offsets();
                    cx.notify();
                }
                _ => {
                    // TUI `Type to search`: append printable characters directly to searchQuery
                    if !ks.modifiers.alt && !ks.modifiers.control && !ks.modifiers.platform {
                        if let Some(ch_str) = ks.key_char.as_ref().or_else(|| if key.chars().count() == 1 { Some(&ks.key) } else { None }) {
                            if ch_str.chars().all(|c| !c.is_control()) && !ch_str.is_empty() {
                                cx.stop_propagation();
                                TREE_SEARCH.with(|q| q.borrow_mut().push_str(ch_str));
                                TREE_LOCAL_SEL.with(|s| s.set(0));
                                reset_tree_scroll_offsets();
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
    card = card.child(list_viewport).child(footer);

    let mut scrim = p.c(&p.bg_window);
    scrim.a = 0.52;

    deferred(
        div()
            .id("session-tree-backdrop")
            // Occlude background hitboxes so wheel scrolling never scrolls the chat behind this modal.
            .occlude()
            .absolute()
            .left(px(0.))
            .top(px(0.))
            .size_full()
            .bg(scrim)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .on_scroll(|_ev, _window, cx: &mut App| {
                cx.stop_propagation();
            })
            .on_click(|_ev, _window, cx: &mut App| {
                set_session_tree_view_open(false);
                push_action(SessionTreeAction::Close);
                cx.refresh_windows();
                crate::components::composer::request_composer_focus(cx);
            })
            .child(card),
    )
    .with_priority(115)
    .into_any_element()
}

/// Whether the vertical connector for depth level `level` (1-indexed) continues below row `idx`.
/// A parent branch line continues past this node iff its next sibling row (or subtree continuation)
/// exists further down the visible list at that depth level.
#[allow(dead_code)]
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

#[allow(dead_code)]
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

fn request_focus(_fh: FocusHandle, _cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    // Focus is applied synchronously in the card's prepaint pass on the exact window rendering the modal.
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

    #[test]
    fn visible_range_boundaries_and_overscan() {
        assert_eq!(visible_range(0.0, 300.0, 30.0, 0, 6), (0, 0));
        assert_eq!(visible_range(0.0, 0.0, 30.0, 100, 6), (0, 0));
        assert_eq!(visible_range(0.0, 300.0, 30.0, 100, 6), (0, 17));
        // middle: offset 600 -> first=20, start=14, end=20+12=32
        assert_eq!(visible_range(600.0, 300.0, 30.0, 100, 6), (14, 37));
        // near end: never out of bounds and end >= start
        let (s, e) = visible_range(100_000.0, 300.0, 30.0, 419, 6);
        assert!(s <= e && e == 419);
        // small list smaller than overscan
        assert_eq!(visible_range(0.0, 300.0, 30.0, 5, 6), (0, 5));
    }

    #[test]
    fn format_short_time_utf8_and_empty_or_nested_deep_tree_safe() {
        assert_eq!(format_short_time("2026-12-29T11:27:13.873Z"), "11:27");
        // Multibyte UTF-8 right after 'T' must never panic on byte slicing.
        assert_eq!(format_short_time("2026-12-29T中文时间戳测试"), "中文时间戳");
        assert_eq!(format_short_time("2026-12-29T短"), "");

        // Empty payload produces zero rows cleanly.
        assert!(build_tree_display_rows(&serde_json::json!({ "flatNodes": [] }), true).is_empty());

        // Deeply nested `{ tree: [...] }` format builds iteratively without stack overflow.
        let mut cur = serde_json::json!({
            "entry": { "id": "leaf", "parentId": "n599", "type": "message", "message": { "role": "user", "content": [{"type": "text", "text": "bottom"}] } },
            "children": []
        });
        for i in (0..600).rev() {
            cur = serde_json::json!({
                "entry": {
                    "id": format!("n{}", i),
                    "parentId": if i == 0 { serde_json::Value::Null } else { serde_json::Value::String(format!("n{}", i - 1)) },
                    "type": "message",
                    "message": { "role": "user", "content": [{"type": "text", "text": format!("msg {}", i)}] }
                },
                "children": [cur]
            });
        }
        let rows = build_tree_display_rows(&serde_json::json!({ "leafId": "leaf", "tree": [cur] }), true);
        assert_eq!(rows.len(), 601);
        assert_eq!(rows.last().unwrap().entry_id, "leaf");
    }

    #[test]
    fn deep_linear_chain_compresses_indent_and_never_produces_empty_labels() {
        // 419-node linear chain like the real session screenshot (targetId 9b4d4ce5, count 419)
        let mut flat = Vec::new();
        for i in 0..419 {
            let parent = if i == 0 { None } else { Some(format!("n{:03}", i - 1)) };
            flat.push(serde_json::json!({
                "entry": {
                    "id": format!("n{:03}", i),
                    "parentId": parent,
                    "type": "message",
                    "timestamp": "2026-12-29T11:00:00Z",
                    "message": { "role": if i % 2 == 0 { "user" } else { "assistant" }, "content": [{"type": "text", "text": format!("step {}", i)}] }
                }
            }));
        }
        let tree = serde_json::json!({ "leafId": "n418", "flatNodes": flat });
        let rows = build_tree_display_rows(&tree, true);
        assert_eq!(rows.len(), 419);
        assert!(rows.iter().all(|r| !r.preview.trim().is_empty()));
        assert!(rows.iter().all(|r| effective_indent_cols(r.depth) <= MAX_CONNECTOR_COLS));
        // The last node in a 419-long chain previously had depth 418 -> 6688px of indent!
        assert!(effective_indent_cols(418) * 16 <= 200);

        // Assistant nodes with thinking-only content or tool-only content must also have non-empty labels
        let special = serde_json::json!({
            "flatNodes": [
                {"entry": {"id": "a1", "type": "message", "message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "Let me think through this problem"}]}}},
                {"entry": {"id": "a2", "type": "message", "message": {"role": "assistant", "content": [{"type": "toolCall", "name": "ipython", "arguments": {"code": "1+1"}}]}}},
                {"entry": {"id": "c1", "type": "custom_message", "customType": "agent_message", "content": "child progress update"}},
                {"entry": {"id": "g1", "type": "git_state", "git": {"branch": "main"}}},
                {"entry": {"id": "x1", "type": "custom", "customType": "prime.refinement", "data": {"summary": "checkpoint summary"}}}
            ]
        });
        let r2 = build_filtered_tree_rows(&special, true, 3, "");
        assert!(r2.iter().all(|r| !r.preview.trim().is_empty()), "fallback labels must be non-empty: {:?}", r2);
        assert!(r2.iter().any(|r| r.preview.contains("thinking")));
        assert!(r2.iter().any(|r| r.preview.contains("ipython")));
        assert!(r2.iter().any(|r| r.preview.contains("agent_message")));
        assert!(r2.iter().any(|r| r.preview.contains("checkpoint summary")));

        // Wrapped payload forms also parse cleanly (data wrapper / nested tree with entry wrapper)
        let wrapped = serde_json::json!({
            "data": { "leafId": "z2", "flatNodes": [
                {"entry": {"id": "z1", "type": "message", "message": {"role": "user", "content": "hello"}}},
                {"id": "z2", "parentId": "z1", "type": "message", "message": {"role": "assistant", "content": "world"}}
            ]}
        });
        let r3 = build_tree_display_rows(&wrapped, true);
        assert_eq!(r3.len(), 2);
        assert!(r3.iter().all(|r| !r.preview.is_empty()));
    }
}

#[cfg(all(test, feature = "test-support"))]
mod gpui_session_tree_tests {
    use super::*;
    use gpui_kit::{Entity, TestAppContext};

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn make_chain_tree(n: usize) -> serde_json::Value {
        let mut flat = Vec::with_capacity(n);
        for i in 0..n {
            let parent = if i == 0 { serde_json::Value::Null } else { serde_json::Value::String(format!("id{:04}", i - 1)) };
            let (role, text) = if i % 3 == 0 {
                ("user", format!("User prompt number {} with visible label text", i))
            } else if i % 3 == 1 {
                ("assistant", format!("Assistant reply {} explaining the branch result clearly", i))
            } else {
                ("toolResult", format!("tool stdout result {}", i))
            };
            flat.push(serde_json::json!({
                "entry": {
                    "id": format!("id{:04}", i),
                    "parentId": parent,
                    "type": "message",
                    "timestamp": format!("2026-12-29T11:{:02}:{:02}Z", (i / 60) % 60, i % 60),
                    "message": { "role": role, "content": [{"type": "text", "text": text}] }
                },
                "label": if i % 25 == 0 { serde_json::json!(format!("checkpoint-{}", i)) } else { serde_json::Value::Null }
            }));
        }
        let last_id = format!("id{:04}", n.saturating_sub(1));
        serde_json::json!({ "leafId": last_id, "flatNodes": flat })
    }

    fn tree_focus_handle(wcx: &mut gpui_kit::VisualTestContext) -> FocusHandle {
        let _ = wcx;
        TREE_FOCUS.with(|f| f.borrow().clone().expect("focus handle created"))
    }
    fn redraw(wcx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
    }

    fn mount_app<'a>(cx: &'a mut TestAppContext, tree: serde_json::Value) -> (Entity<PrimeAgentApp>, &'a mut gpui_kit::VisualTestContext) {
        setup(cx);
        set_session_tree_view_open(false);
        let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
        wcx.simulate_resize(gpui_kit::size(px(1280.0), px(900.0)));
        app_ent.update(wcx, |app, _| {
            app.sidebar_open = false;
            app.settings_open = false;
            app.open_dropdown = None;
            app.session_tree_json = Some(tree);
            app.session_tree_loading = false;
        });
        set_session_tree_view_open(true);
        TREE_FILTER_TOOLS.with(|f| f.set(true));
        TREE_FILTER_USER.with(|f| f.set(false));
        TREE_FILTER_LABELED.with(|f| f.set(false));
        reset_tree_scroll_offsets();
        TREE_INIT_DONE.with(|i| i.set(false));
        redraw(wcx);
        (app_ent, wcx)
    }

    #[gpui_kit::test]
    fn session_tree_virtualizes_5000_rows_and_shows_rows(cx: &mut TestAppContext) {
        let tree5000 = make_chain_tree(5000);
        let (_app_ent, wcx) = mount_app(cx, tree5000);
        assert!(wcx.debug_bounds("session-tree-card").is_some(), "modal card must render");
        assert!(wcx.debug_bounds("session-tree-list-viewport").is_some(), "list viewport must render");
        let rendered = TREE_LAST_RENDERED_ROWS.with(|c| c.get());
        assert!(rendered > 0 && rendered <= 60, "virtualized rendered row count {} must be in 1..=60", rendered);

        // Initial selection is current leaf (index 4999), so bottom rows are rendered and visible
        assert!(wcx.debug_bounds("session-tree-row-4999").is_some(), "selected leaf row rendered in virtual window");

        // Scroll to top and verify row bounds exist with healthy width/height
        TREE_LOCAL_SEL.with(|s| s.set(0));
        LAST_SCROLL_ANCHOR.with(|a| a.set((0, 5000)));
        let sh = TREE_SCROLL.with(|s| s.borrow().clone());
        scroll_selection_into_view(&sh, 0, 5000, LIST_MAX_H, TREE_ROW_H);
        redraw(wcx);
        let b0 = wcx.debug_bounds("session-tree-row-0").expect("row 0 rendered");
        assert!(f32::from(b0.size.width) > 200.0, "row width should be wide enough for text, got {}", f32::from(b0.size.width));
        assert!(f32::from(b0.size.height) >= 20.0, "row height must be >=20, got {}", f32::from(b0.size.height));

        // Focus modal card directly and simulate Down keys on its window
        let fh = tree_focus_handle(wcx);
        wcx.update(|w, cx_app| fh.focus(w, cx_app));
        redraw(wcx);
        for _ in 0..5 {
            wcx.simulate_keystrokes("down");
        }
        redraw(wcx);
        assert_eq!(TREE_LOCAL_SEL.with(|s| s.get()), 5);
        assert!(wcx.debug_bounds("session-tree-row-5").is_some(), "selected row 5 rendered after down keys");

        // Scroll wheel event over the list viewport moves offset and virtualized window
        let vp_b = wcx.debug_bounds("session-tree-list-viewport").expect("viewport bounds");
        let off_before = -f32::from(sh.offset().y);
        wcx.simulate_event(gpui_kit::ScrollEvent {
            position: vp_b.center(),
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-600.))),
            modifiers: gpui_kit::Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        redraw(wcx);
        let off_after = -f32::from(sh.offset().y);
        assert!(off_after > off_before + 100.0, "wheel scroll must advance scroll offset: {} -> {}", off_before, off_after);
        let rendered_after = TREE_LAST_RENDERED_ROWS.with(|c| c.get());
        assert!(rendered_after <= 60, "still virtualized after wheel scroll, rendered {}", rendered_after);

        // Press End jumps selection to last row and scrolls viewport to bottom
        let fh2 = tree_focus_handle(wcx);
        wcx.update(|w, cx_app| fh2.focus(w, cx_app));
        wcx.simulate_keystrokes("end");
        redraw(wcx);
        assert_eq!(TREE_LOCAL_SEL.with(|s| s.get()), 4999);
        assert!(wcx.debug_bounds("session-tree-row-4999").is_some(), "End key brings last row into view");
        set_session_tree_view_open(false);
    }

    #[gpui_kit::test]
    fn session_tree_419_deep_chain_rows_fit_card_width(cx: &mut TestAppContext) {
        let tree419 = make_chain_tree(419);
        let rows = build_tree_display_rows(&tree419, true);
        assert_eq!(rows.len(), 419);
        assert!(rows.iter().all(|r| !r.preview.trim().is_empty()), "every node preview must be non-empty");
        assert!(effective_indent_cols(rows.last().unwrap().depth) <= MAX_CONNECTOR_COLS);

        let (_ent, wcx) = mount_app(cx, tree419);
        TREE_LOCAL_SEL.with(|s| s.set(0));
        LAST_SCROLL_ANCHOR.with(|a| a.set((0, 419)));
        let sh = TREE_SCROLL.with(|s| s.borrow().clone());
        scroll_selection_into_view(&sh, 0, 419, LIST_MAX_H, TREE_ROW_H);
        redraw(wcx);
        let rb = wcx.debug_bounds("session-tree-row-1").expect("row 1 rendered");
        let card_b = wcx.debug_bounds("session-tree-card").expect("card rendered");
        assert!(f32::from(rb.origin.x + rb.size.width) <= f32::from(card_b.origin.x + card_b.size.width) + 1.0,
            "deep chain row must fit inside card width without pushing text out");
        set_session_tree_view_open(false);
    }
}
