//! Unified GUI command registry, actor-aware `layout_history`, Python `gui` bridge,
//! and dynamic UI extension surface (`gui.mount_widget` / `pi.ui.setWidget`).
//!
//! Design invariant (`docs/gui/ui-design-notes.md` section 6, `pane-ux-report.md` section 6/8.3):
//! Buttons, keyboard shortcuts, and Python `gui` commands all call
//! [`execute_gui_command`] on the GPUI main thread, mutating the same
//! `PrimeAgentApp` fields and pushing structural changes into the same
//! `app.layout_history` undo stack. Pure focus changes do not enter `layout_history`
//! (they only update `focus_history` via `focus_agent_idx`).

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::components::scroll_scope::ScopedScrollableElement;
use gpui_kit::{div, px, prelude::*, AnyElement, Context, FontWeight, Hsla, SharedString};
use serde_json::{json, Map, Value};

use crate::components::dynamic_ui::{
    extension_reply_wire_json, render_dynamic_node, render_extension_ui_request,
    take_extension_ui_responses,
};
use crate::components::pane_frame::ToolTabItem;
use crate::components::verbosity::Verbosity;
use crate::icons::icon;
use crate::mock::{AgentRole, AgentStatus, Block};
use crate::state::{PaneType, PrimeAgentApp, TileNode};
use crate::theme::ThemePalette;
use crate::tile_ops::{all_leaf_ids, find_leaf};

pub const LAYOUT_HISTORY_DEPTH: usize = 50;
pub const SOFT_PANE_CAP: usize = usize::MAX;
pub const HARD_PANE_CAP: usize = usize::MAX;
pub const WIDGET_TAB_INDEX: usize = 3;
pub const MAX_TOOL_TABS: usize = 8;

// ---------------------------------------------------------------------------
// Data types stored on `PrimeAgentApp`
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LayoutSnapshot {
    pub preset_idx: usize,
    pub tree: TileNode,
    pub bindings: HashMap<String, usize>,
    pub leaf_tool_tabs: HashMap<String, usize>,
    pub zoomed_leaf: Option<String>,
}

impl LayoutSnapshot {
    pub fn capture(app: &PrimeAgentApp) -> Self {
        Self {
            preset_idx: app.preset_idx,
            tree: app.bundle.trees.get(app.preset_idx).cloned().unwrap_or(TileNode::Leaf {
                id: "fallback".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
            bindings: app.bindings.clone(),
            leaf_tool_tabs: app.leaf_tool_tabs.clone(),
            zoomed_leaf: app.zoomed_leaf.clone(),
        }
    }

    pub fn apply(&self, app: &mut PrimeAgentApp) {
        if let Some(slot) = app.bundle.trees.get_mut(self.preset_idx) {
            *slot = self.tree.clone();
        }
        app.preset_idx = self.preset_idx.min(app.bundle.trees.len().saturating_sub(1));
        app.bindings = self.bindings.clone();
        app.leaf_tool_tabs = self.leaf_tool_tabs.clone();
        app.zoomed_leaf = self.zoomed_leaf.clone();
    }
}

#[derive(Clone, Debug)]
pub struct LayoutHistoryEntry {
    pub undo_token: String,
    pub actor: String,
    pub kind: String,
    pub timestamp_ms: u64,
    pub before: LayoutSnapshot,
}

#[derive(Clone, Debug)]
pub struct WidgetCard {
    pub id: String,
    pub title: String,
    pub placement: String, // "tool_tab" | "drawer" | "overlay"
    pub node: Value,       // declarative node tree for `dynamic_ui::render_dynamic_node`
    pub updated_ms: u64,
    pub pinned: bool,
}

#[derive(Clone, Debug)]
pub struct GuiToast {
    pub id: String,
    pub message: String,
    pub level: String,
    pub expires_at: Instant,
}

#[derive(Clone, Debug)]
pub struct PendingExtDialog {
    pub request_id: String,
    pub session_id: Option<String>,
    pub method: String,
    pub title: String,
    pub message: String,
    pub options: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct GuiCommandError {
    pub code: String,
    pub message: String,
}

impl GuiCommandError {
    pub fn new(code: &str, msg: impl Into<String>) -> Self {
        Self { code: code.to_string(), message: msg.into() }
    }
}

// ---------------------------------------------------------------------------
// Unified command enum (shared by mouse, keyboard, and Python `gui`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuiCommand {
    ListAgents,
    ListPanes,
    FocusAgent,
    SwapAgentInSlot,
    SplitPane,
    ClosePane,
    MovePane,
    SetLayoutPreset,
    SetTheme,
    SetVerbosity,
    OpenSession,
    NewSession,
    SetContextVisibility,
    ShowToast,
    RenderWidget,
    GetUiState,
    UndoLayout,
    ListCommands,
}

impl GuiCommand {
    pub fn parse(name: &str) -> Option<Self> {
        let norm = name.trim().to_ascii_lowercase().replace('-', "_");
        match norm.as_str() {
            "list_agents" | "agents" => Some(Self::ListAgents),
            "list_panes" | "panes" => Some(Self::ListPanes),
            "focus_agent" | "focus" => Some(Self::FocusAgent),
            "swap_agent_in_slot" | "bind_agent" => Some(Self::SwapAgentInSlot),
            "split_pane" | "split" => Some(Self::SplitPane),
            "close_pane" | "close" => Some(Self::ClosePane),
            "move_pane" | "move" => Some(Self::MovePane),
            "set_layout_preset" | "layout" | "apply_preset" => Some(Self::SetLayoutPreset),
            "set_theme" | "theme" => Some(Self::SetTheme),
            "set_verbosity" | "verbosity" => Some(Self::SetVerbosity),
            "open_session" => Some(Self::OpenSession),
            "new_session" => Some(Self::NewSession),
            "set_context_visibility" | "context_visibility" => Some(Self::SetContextVisibility),
            "show_toast" | "toast" | "notify" => Some(Self::ShowToast),
            "render_widget" | "mount_widget" => Some(Self::RenderWidget),
            "get_ui_state" | "state" | "ui_state" => Some(Self::GetUiState),
            "undo_layout" | "undo" => Some(Self::UndoLayout),
            "list_commands" => Some(Self::ListCommands),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ListAgents => "list_agents",
            Self::ListPanes => "list_panes",
            Self::FocusAgent => "focus_agent",
            Self::SwapAgentInSlot => "swap_agent_in_slot",
            Self::SplitPane => "split_pane",
            Self::ClosePane => "close_pane",
            Self::MovePane => "move_pane",
            Self::SetLayoutPreset => "set_layout_preset",
            Self::SetTheme => "set_theme",
            Self::SetVerbosity => "set_verbosity",
            Self::OpenSession => "open_session",
            Self::NewSession => "new_session",
            Self::SetContextVisibility => "set_context_visibility",
            Self::ShowToast => "show_toast",
            Self::RenderWidget => "render_widget",
            Self::GetUiState => "get_ui_state",
            Self::UndoLayout => "undo_layout",
            Self::ListCommands => "list_commands",
        }
    }

    pub fn all() -> [Self; 18] {
        [
            Self::ListAgents,
            Self::ListPanes,
            Self::FocusAgent,
            Self::SwapAgentInSlot,
            Self::SplitPane,
            Self::ClosePane,
            Self::MovePane,
            Self::SetLayoutPreset,
            Self::SetTheme,
            Self::SetVerbosity,
            Self::OpenSession,
            Self::NewSession,
            Self::SetContextVisibility,
            Self::ShowToast,
            Self::RenderWidget,
            Self::GetUiState,
            Self::UndoLayout,
            Self::ListCommands,
        ]
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Self::ListAgents | Self::ListPanes | Self::GetUiState | Self::ListCommands)
    }

    /// Whether a successful call mutates layout topology/bindings and should be undoable.
    pub fn enters_layout_history(self) -> bool {
        matches!(
            self,
            Self::SplitPane | Self::ClosePane | Self::MovePane | Self::SetLayoutPreset | Self::SwapAgentInSlot
        )
    }
}

pub fn verbosity_canonical_name(v: Verbosity) -> &'static str {
    match v {
        Verbosity::Overview => "compact",
        Verbosity::Details => "normal",
        Verbosity::All => "full",
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn new_id(prefix: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{:x}-{:x}", prefix, now_ms(), n)
}

// ---------------------------------------------------------------------------
// Layout tree helpers built on `tile_ops`
// ---------------------------------------------------------------------------

pub fn leaf_count(tree: &TileNode) -> usize {
    match tree {
        TileNode::Leaf { .. } => 1,
        TileNode::Split { first, second, .. } => leaf_count(first) + leaf_count(second),
    }
}

fn find_first_leaf(node: &TileNode) -> Option<String> {
    match node {
        TileNode::Leaf { id, .. } => Some(id.clone()),
        TileNode::Split { first, second, .. } => find_first_leaf(first).or_else(|| find_first_leaf(second)),
    }
}

pub fn focused_pane_id(app: &PrimeAgentApp) -> Option<String> {
    if let Some(z) = &app.zoomed_leaf {
        return Some(z.clone());
    }
    let tree = app.bundle.trees.get(app.preset_idx)?;
    let ids = all_leaf_ids(tree);
    for id in &ids {
        if app.bindings.get(id).copied() == Some(app.focus_agent_idx) {
            if let Some((_, PaneType::Conversation)) = find_leaf(tree, id) {
                return Some(id.clone());
            }
        }
    }
    for id in &ids {
        if matches!(find_leaf(tree, id), Some((_, PaneType::Conversation))) {
            return Some(Some(id.clone()).filter(|lid| app.bindings.get(lid) == Some(&app.focus_agent_idx)).unwrap_or_else(|| id.clone()));
        }
    }
    find_first_leaf(tree)
}

fn tool_leaf_id(app: &PrimeAgentApp) -> Option<String> {
    let tree = app.bundle.trees.get(app.preset_idx)?;
    for id in all_leaf_ids(tree) {
        if let Some((_, pt)) = find_leaf(tree, &id) {
            if !matches!(pt, PaneType::Conversation) { return Some(id); }
        }
    }
    None
}

fn node_to_json(node: &TileNode, app: &PrimeAgentApp, focused_leaf: Option<&str>) -> Value {
    match node {
        TileNode::Split { horizontal, ratio, first, second } => json!({
            "type": "split",
            "direction": if *horizontal { "row" } else { "column" },
            "horizontal": horizontal,
            "ratio": ratio,
            "children": [node_to_json(first, app, focused_leaf), node_to_json(second, app, focused_leaf)],
        }),
        TileNode::Leaf { id, pane_type, agent_idx } => {
            let bound = app.bindings.get(id).copied().unwrap_or(*agent_idx);
            let kind = match pane_type {
                PaneType::Conversation => "conversation",
                PaneType::Inspect => "inspect",
                PaneType::Trace => "trace",
                PaneType::Graph => "graph",
                PaneType::Widget => "widget",
            };
            let tabs = tool_tabs_for_leaf(app, pane_type);
            let active_tab_idx = app.leaf_tool_tabs.get(id).copied().unwrap_or(0);
            let active_tab_label = tabs.get(active_tab_idx).map(|t| t.label.clone()).unwrap_or_else(|| kind.into());
            json!({
                "id": id,
                "pane_id": id,
                "type": "leaf",
                "pane_type": kind,
                "kind": kind,
                "agent_idx": bound,
                "session_id": app.session_id_for_agent(bound),
                "agent_name": app.sessions.get(bound).map(|s| s.name.clone()),
                "is_conversation": matches!(pane_type, PaneType::Conversation),
                "locked": app.locked_leaves.contains(id),
                "active_tab_index": active_tab_idx,
                "active_tab_label": active_tab_label,
                "tabs": tabs.iter().map(|t| json!({"label": t.label, "pane_type": format!("{:?}", t.pane_type).to_lowercase()})).collect::<Vec<_>>(),
                "focused": focused_leaf == Some(id.as_str()),
            })
        }
    }
}

pub fn tool_tabs_for_leaf(_app: &PrimeAgentApp, pane_type: &PaneType) -> Vec<ToolTabItem> {
    if matches!(pane_type, PaneType::Conversation) {
        return Vec::new();
    }
    let mut tabs = vec![
        ToolTabItem { pane_type: PaneType::Inspect, label: "Inspect".into() },
        ToolTabItem { pane_type: PaneType::Trace, label: "Trace".into() },
        ToolTabItem { pane_type: PaneType::Graph, label: "Graph".into() },
    ];
    if tabs.len() < MAX_TOOL_TABS {
        tabs.push(ToolTabItem { pane_type: PaneType::Widget, label: "Widgets".into() });
    }
    tabs
}

fn push_layout_entry(app: &mut PrimeAgentApp, kind: &str, actor: &str, before: LayoutSnapshot) {
    app.layout_history.push(LayoutHistoryEntry {
        undo_token: new_id("layop"),
        actor: actor.to_string(),
        kind: kind.to_string(),
        timestamp_ms: now_ms(),
        before,
    });
    while app.layout_history.len() > LAYOUT_HISTORY_DEPTH {
        app.layout_history.remove(0);
    }
}

fn push_toast(app: &mut PrimeAgentApp, message: &str, level: &str, timeout_ms: u64) {
    app.gui_toasts.push(GuiToast {
        id: new_id("toast"),
        message: message.to_string(),
        level: level.to_string(),
        expires_at: Instant::now() + Duration::from_millis(timeout_ms.clamp(500, 60_000)),
    });
    while app.gui_toasts.len() > 5 {
        app.gui_toasts.remove(0);
    }
}

pub fn tick_gui(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    let before_toasts = app.gui_toasts.len();
    let now = Instant::now();
    app.gui_toasts.retain(|t| t.expires_at > now);
    let mut changed = app.gui_toasts.len() != before_toasts;

    // Flush extension UI dialog replies (from `dynamic_ui` button closures).
    for reply in take_extension_ui_responses() {
        let wire = extension_reply_wire_json(&reply);
        let mut params = json!({ "requestId": reply.request_id });
        if let Some(obj) = params.as_object_mut() {
            if let Some(wobj) = wire.as_object() {
                for (k, v) in wobj { obj.insert(k.clone(), v.clone()); }
            }
        }
        if let Some(pos) = app.gui_ext_dialogs.iter().position(|d| d.request_id == reply.request_id) {
            let dlg = app.gui_ext_dialogs.remove(pos);
            if let Some(sid) = dlg.session_id {
                if let Some(pobj) = params.as_object_mut() {
                    pobj.insert("sessionId".into(), Value::String(sid));
                }
            }
        }
        if let Some(ctrl) = app.bridge.as_ref() {
            ctrl.send_rpc("extension_ui.respond", params);
        }
        changed = true;
    }

    // Apply timeout expirations for dialog requests.
    if !app.gui_ext_dialogs.is_empty() {
        let now_wall = now_ms();
        let mut expired: Vec<String> = Vec::new();
        if let Some(dl) = Some(&app.gui_ext_dialog_deadlines) {
            let expired_ids: Vec<String> = dl.iter().filter_map(|(id, until)| if *until <= now_wall { Some(id.clone()) } else { None }).collect();
            for id in expired_ids {
                expired.push(id);
            }
        }
        for id in expired {
            crate::components::dynamic_ui::cancel_extension_ui_request(&id);
            app.gui_ext_dialogs.retain(|d| d.request_id != id);
            app.gui_ext_dialog_deadlines.remove(&id);
            changed = true;
        }
    }

    if changed { cx.notify(); }
}

// ---------------------------------------------------------------------------
// Agent target resolution (name, index, sessionId prefix)
// ---------------------------------------------------------------------------

fn resolve_agent_index(app: &PrimeAgentApp, params: &Value) -> Result<usize, GuiCommandError> {
    let idx_opt = params.get("index").and_then(Value::as_i64).or_else(|| {
        params.get("target").and_then(Value::as_i64)
    });
    if app.sessions.is_empty() {
        return Err(GuiCommandError::new("sessions_empty", "No sessions are loaded in the desktop GUI yet"));
    }
    if let Some(i) = idx_opt {
        if i < 0 {
            return Err(GuiCommandError::new("invalid_params", format!("Negative agent index {i}")));
        }
        let ui = i as usize;
        if ui < app.sessions.len() { return Ok(ui); }
        if i >= 1 && ui <= app.sessions.len() { return Ok(ui - 1); }
        return Err(GuiCommandError::new(
            "agent_not_found",
            format!("Agent index {i} out of range (sessions: {})", app.sessions.len()),
        ));
    }
    let target = params
        .get("target")
        .or_else(|| params.get("agent_id"))
        .or_else(|| params.get("agent"))
        .or_else(|| params.get("sessionId"));
    let Some(t) = target else {
        return Ok(app.focus_agent_idx.min(app.sessions.len() - 1));
    };
    let s = t.as_str().unwrap_or("").trim();
    if s.is_empty() { return Ok(app.focus_agent_idx.min(app.sessions.len() - 1)); }

    // Exact session id match
    for i in 0..app.sessions.len() {
        if let Some(sid) = app.session_id_for_agent(i) {
            if sid.eq_ignore_ascii_case(s) { return Ok(i); }
        }
    }
    // Session id prefix
    let prefix_matches: Vec<usize> = (0..app.sessions.len())
        .filter(|&i| app.session_id_for_agent(i).map(|sid| sid.to_ascii_lowercase().starts_with(&s.to_ascii_lowercase())).unwrap_or(false))
        .collect();
    if prefix_matches.len() == 1 { return Ok(prefix_matches[0]); }
    // Exact name
    let exact_name: Vec<usize> = app.sessions.iter().enumerate().filter(|(_, s0)| s0.name.eq_ignore_ascii_case(s)).map(|(i, _)| i).collect();
    if exact_name.len() == 1 { return Ok(exact_name[0]); }
    // Substring
    let sl = s.to_ascii_lowercase();
    let sub: Vec<usize> = app.sessions.iter().enumerate().filter(|(_, s0)| s0.name.to_ascii_lowercase().contains(&sl)).map(|(i, _)| i).collect();
    if sub.len() == 1 { return Ok(sub[0]); }
    let candidates = if sub.is_empty() { exact_name } else { sub };
    if candidates.len() > 1 {
        let names: Vec<String> = candidates.iter().map(|&i| format!("{}[{}]", app.sessions[i].name, i)).collect();
        return Err(GuiCommandError::new("ambiguous_agent", format!("Ambiguous agent target {s:?}: {}", names.join(", "))));
    }
    Err(GuiCommandError::new("agent_not_found", format!("No agent matches {s:?}")))
}

// ---------------------------------------------------------------------------
// Main unified command entry point
// ---------------------------------------------------------------------------

pub fn execute_gui_command(
    app: &mut PrimeAgentApp,
    command_name: &str,
    params: &Value,
    actor: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> Value {
    let Some(cmd) = GuiCommand::parse(command_name) else {
        return json!({ "ok": false, "error": { "code": "unknown_command", "message": format!("Unknown GUI command {command_name:?}") } });
    };

    if !app.settings.allow_agent_gui_commands && !cmd.is_read_only() && !actor.starts_with("human") {
        return json!({ "ok": false, "error": { "code": "permission_denied", "message": "Agent GUI write commands are disabled (settings.allow_agent_gui_commands = false)" } });
    }

    let idem_key = params.get("idempotency_key").and_then(Value::as_str).map(str::to_string);
    if !cmd.is_read_only() {
        if let Some(k) = &idem_key {
            app.gui_idempotency.retain(|_, (_, ts)| ts.elapsed() < Duration::from_secs(60));
            if let Some((cached, _)) = app.gui_idempotency.get(k) {
                let mut v = cached.clone();
                if let Some(o) = v.as_object_mut() { o.insert("deduplicated".into(), Value::Bool(true)); }
                return v;
            }
        }
    }

    let before = LayoutSnapshot::capture(app);
    let preset_before = app.preset_idx;
    let tree_before = app.bundle.trees.get(app.preset_idx).cloned();

    let res = run_command(app, cmd, params, actor, cx);
    match res {
        Ok(mut val) => {
            let structural_changed = match (&tree_before, app.bundle.trees.get(app.preset_idx)) {
                (Some(a), Some(b)) => tile_tree_eq(a, b) == false || preset_before != app.preset_idx || before.bindings != app.bindings,
                _ => false,
            };
            if cmd.enters_layout_history() && structural_changed {
                push_layout_entry(app, cmd.as_str(), actor, before);
                if let Some(o) = val.as_object_mut() {
                    if let Some(last) = app.layout_history.last() {
                        o.insert("undo_token".into(), Value::String(last.undo_token.clone()));
                    }
                    o.insert("layout_history_depth".into(), json!(app.layout_history.len()));
                }
            }
            if let Some(o) = val.as_object_mut() {
                o.entry("ok".to_string()).or_insert(Value::Bool(true));
            }
            if let Some(k) = idem_key {
                app.gui_idempotency.insert(k, (val.clone(), Instant::now()));
            }
            cx.notify();
            val
        }
        Err(err) => json!({ "ok": false, "error": { "code": err.code, "message": err.message } }),
    }
}

fn tile_tree_eq(a: &TileNode, b: &TileNode) -> bool {
    match (a, b) {
        (TileNode::Leaf { id: ia, pane_type: pa, .. }, TileNode::Leaf { id: ib, pane_type: pb, .. }) => ia == ib && pa == pb,
        (TileNode::Split { horizontal: ha, ratio: ra, first: fa, second: sa }, TileNode::Split { horizontal: hb, ratio: rb, first: fb, second: sb }) => {
            ha == hb && (ra - rb).abs() < 1e-5 && tile_tree_eq(fa, fb) && tile_tree_eq(sa, sb)
        }
        _ => false,
    }
}

fn run_command(app: &mut PrimeAgentApp, cmd: GuiCommand, params: &Value, actor: &str, cx: &mut Context<PrimeAgentApp>) -> Result<Value, GuiCommandError> {
    match cmd {
        GuiCommand::ListCommands => {
            Ok(json!({
                "commands": GuiCommand::all().iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                "allow_agent_gui_commands": app.settings.allow_agent_gui_commands,
            }))
        }

        GuiCommand::GetUiState => {
            let focused = focused_pane_id(app);
            let mut panes = Vec::new();
            if let Some(t) = app.bundle.trees.get(app.preset_idx) {
                for id in all_leaf_ids(t) {
                    if let Some((_, _)) = find_leaf(t, &id) {
                        if let Some(v) = tree_leaf_value(t, &id, app, focused.as_deref()) { panes.push(v); }
                    }
                }
            }
            let preset_name = ["focus", "command", "debug"].get(app.preset_idx).copied().unwrap_or("focus");
            let cards: Vec<Value> = app.gui_cards.iter().map(|c| json!({
                "id": c.id, "title": c.title, "placement": c.placement, "pinned": c.pinned, "updated_ms": c.updated_ms,
            })).collect();
            Ok(json!({
                "theme": app.theme().name,
                "theme_idx": app.theme_idx,
                "themes": app.themes.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
                "verbosity": verbosity_canonical_name(app.verbosity),
                "verbosity_label": app.verbosity.label(),
                "preset": preset_name,
                "layout": preset_name,
                "preset_idx": app.preset_idx,
                "context_visible": app.context_visible,
                "sidebar_open": app.sidebar_open,
                "focused_pane_id": focused,
                "focus_agent_idx": app.focus_agent_idx,
                "active_session_id": app.active_session_id,
                "panes": panes,
                "layout_tree": app.bundle.trees.get(app.preset_idx).map(|t| node_to_json(t, app, focused.as_deref())),
                "cards": cards,
                "toasts": app.gui_toasts.len(),
                "layout_history_depth": app.layout_history.len(),
                "allow_agent_gui_commands": app.settings.allow_agent_gui_commands,
                "bridge_connected": app.bridge_connected,
            }))
        }

        GuiCommand::ListPanes => {
            let focused = focused_pane_id(app);
            let mut panes = Vec::new();
            if let Some(t) = app.bundle.trees.get(app.preset_idx) {
                for id in all_leaf_ids(t) {
                    if let Some(v) = tree_leaf_value(t, &id, app, focused.as_deref()) { panes.push(v); }
                }
            }
            Ok(json!({
                "panes": panes,
                "active_tiled_panes": panes.len(),
                "focused_pane_id": focused,
                "soft_cap": Value::Null,
                "hard_cap": Value::Null,
                "unbounded": true,
                "layout_tree": app.bundle.trees.get(app.preset_idx).map(|t| node_to_json(t, app, focused.as_deref())),
            }))
        }

        GuiCommand::ListAgents => {
            let agents: Vec<Value> = (0..app.sessions.len()).map(|i| {
                let s = &app.sessions[i];
                let sid = app.session_id_for_agent(i);
                json!({
                    "index": i,
                    "name": s.name,
                    "sessionId": sid,
                    "id": app.session_id_for_agent(i),
                    "activeSessionId": app.session_id_for_agent(i),
                    "model": s.model,
                    "cwd": s.cwd,
                    "status": match s.status { AgentStatus::Running => "running", AgentStatus::Idle => "idle", AgentStatus::Inactive => "inactive" },
                    "role": match s.role { AgentRole::Root => "root", AgentRole::Child => "child", AgentRole::Sibling => "sibling" },
                    "ctx_percent": s.ctx_percent,
                    "focused": i == app.focus_agent_idx,
                })
            }).collect();
            Ok(json!({ "agents": agents, "focused_idx": app.focus_agent_idx }))
        }

        GuiCommand::FocusAgent => {
            let idx = resolve_agent_index(app, params)?;
            let target_pane = params.get("pane_id").and_then(Value::as_str).unwrap_or("focused");
            // If agent is already bound in a visible conversation pane, focus that pane (no duplicate).
            let mut already_leaf = None;
            if target_pane == "focused" || target_pane == "auto" {
                if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
                    for lid in all_leaf_ids(tree) {
                        if matches!(find_leaf(tree, &lid), Some((_, PaneType::Conversation))) {
                            if app.bindings.get(&lid).copied() == Some(idx) { already_leaf = Some(lid); break; }
                        }
                    }
                }
            }
            let placement = params.get("placement").and_then(Value::as_str).unwrap_or("existing");
            if placement == "split_right" || params.get("beside").and_then(Value::as_bool).unwrap_or(false) {
                let sid = app.session_id_for_agent(idx);
                return run_command(app, GuiCommand::SplitPane, &json!({ "direction": "right", "index": idx, "agent": sid, "agent_id": sid }), actor, cx);
            }
            if let Some(lid) = already_leaf {
                app.bindings.insert(lid, idx);
                app.focus_agent(idx, cx);
            } else if target_pane != "focused" && target_pane != "auto" {
                if app.bundle.trees.get(app.preset_idx).and_then(|t| find_leaf(t, target_pane)).is_none() {
                    return Err(GuiCommandError::new("pane_not_found", format!("Pane {target_pane:?} not found")));
                }
                app.bind_leaf_agent(target_pane, idx, cx);
            } else {
                app.focus_agent(idx, cx);
            }
            Ok(json!({ "agent_idx": idx, "session_id": app.session_id_for_agent(idx), "name": app.sessions[idx].name }))
        }

        GuiCommand::SwapAgentInSlot => {
            let idx = resolve_agent_index(app, params)?;
            let pid = params.get("pane_id").and_then(Value::as_str).unwrap_or("focused");
            let lid = if pid == "focused" || pid.is_empty() { focused_pane_id(app) } else { Some(pid.to_string()) };
            let Some(lid) = lid else { return Err(GuiCommandError::new("pane_not_found", "No target pane")); };
            if app.bundle.trees.get(app.preset_idx).and_then(|t| find_leaf(t, &lid)).is_none() {
                return Err(GuiCommandError::new("pane_not_found", format!("Pane {lid:?} not found")));
            }
            app.bind_leaf_agent(&lid, idx, cx);
            Ok(json!({ "pane_id": lid, "agent_idx": idx }))
        }

        GuiCommand::SetLayoutPreset => {
            let preset = params.get("preset").or_else(|| params.get("name")).and_then(Value::as_str).unwrap_or("focus");
            let idx = match preset.trim().to_ascii_lowercase().as_str() {
                "focus" | "0" => 0usize,
                "command" | "1" => 1usize,
                "debug" | "2" => 2usize,
                other => return Err(GuiCommandError::new("invalid_preset", format!("Unknown preset {other:?}; expected focus/command/debug"))),
            };
            // Preserve `focus_agent_idx` bindings on preset switch by restoring focused session after apply.
            app.apply_preset(idx, cx);
            let f = app.focus_agent_idx.min(app.sessions.len().saturating_sub(1));
            if !app.sessions.is_empty() {
                if let Some(main_leaf) = app.bundle.trees.get(app.preset_idx).and_then(|t| all_leaf_ids(t).into_iter().find(|lid| matches!(find_leaf(t, lid), Some((_, PaneType::Conversation))))) {
                    app.bindings.insert(main_leaf, f);
                }
            }
            Ok(json!({ "preset": preset, "preset_idx": idx }))
        }

        GuiCommand::SetTheme => {
            let name = params.get("name").and_then(Value::as_str).map(str::to_string);
            if let Some(n) = name {
                let nl = n.trim().to_ascii_lowercase();
                if nl.is_empty() {
                    return Err(GuiCommandError::new("theme_not_found", "Theme name cannot be empty"));
                }
                let pos = app.themes.iter().position(|t| t.name.to_ascii_lowercase() == nl)
                    .or_else(|| app.themes.iter().position(|t| t.name.to_ascii_lowercase().contains(&nl)));
                match pos {
                    Some(idx) => {
                        app.theme_idx = idx;
                        app.sync_component_theme_mode(cx);
                        return Ok(json!({ "theme": app.theme().name, "theme_idx": idx }));
                    }
                    None => return Err(GuiCommandError::new("theme_not_found", format!("Theme {n:?} not found"))),
                }
            }
            Ok(json!({ "theme": app.theme().name }))
        }

        GuiCommand::SetVerbosity => {
            if let Some(level) = params.get("level").and_then(Value::as_str) {
                let Some(v) = Verbosity::from_label(level) else {
                    return Err(GuiCommandError::new("invalid_verbosity", format!("Invalid verbosity {level:?}; expected compact/normal/detailed/full")));
                };
                app.verbosity = v;
                // Seed `expanded_blocks` from verbosity defaults for existing cards.
                apply_verbosity_expansion(app, v);
            }
            Ok(json!({ "verbosity": verbosity_canonical_name(app.verbosity), "verbosity_tui_label": app.verbosity.label() }))
        }

        GuiCommand::SetContextVisibility => {
            if let Some(v) = params.get("visible").and_then(Value::as_bool) {
                app.context_visible = v;
            } else {
                app.context_visible = !app.context_visible;
            }
            Ok(json!({ "context_visible": app.context_visible }))
        }

        GuiCommand::ShowToast => {
            let msg = params.get("message").and_then(Value::as_str).unwrap_or("");
            if msg.trim().is_empty() {
                return Err(GuiCommandError::new("invalid_params", "show_toast requires a non-empty message"));
            }
            let level = params.get("level").or_else(|| params.get("type")).and_then(Value::as_str).unwrap_or("info");
            let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(4000);
            push_toast(app, msg, level, timeout_ms);
            Ok(json!({ "message": msg, "level": level }))
        }

        GuiCommand::RenderWidget => render_widget_command(app, params, cx),

        GuiCommand::UndoLayout => undo_layout_command(app, params, cx),

        GuiCommand::SplitPane => {
            if app.sessions.is_empty() { return Err(GuiCommandError::new("sessions_empty", "No sessions loaded")); }
            let dir = params.get("direction").and_then(Value::as_str).unwrap_or("right");
            let (horizontal, new_first) = match dir.to_ascii_lowercase().as_str() {
                "right" => (true, false),
                "left" => (true, true),
                "down" | "bottom" => (false, false),
                "up" | "top" => (false, true),
                other => return Err(GuiCommandError::new("invalid_params", format!("Invalid split direction {other:?}"))),
            };
            if app.bundle.trees.get(app.preset_idx).is_none() {
                return Err(GuiCommandError::new("no_tree", "Current preset tree missing"));
            }
            // Tiled panes are unbounded; accept `allow_soft_cap_exceed` for backward compatibility.
            let _ = params.get("allow_soft_cap_exceed").and_then(Value::as_bool);

            let anchor = params.get("target_pane").or_else(|| params.get("anchor")).and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "focused")
                .map(str::to_string)
                .or_else(|| focused_pane_id(app))
                .ok_or_else(|| GuiCommandError::new("pane_not_found", "No anchor pane to split"))?;

            // Resolve agent for the new leaf.
            let has_explicit_agent = ["index", "target", "agent_id", "agent", "sessionId"]
                .iter()
                .any(|k| params.get(*k).is_some_and(|v| !v.is_null()));
            let agent_idx = if has_explicit_agent {
                resolve_agent_index(app, params)?
            } else {
                (0..app.sessions.len()).find(|&i| i != app.focus_agent_idx).unwrap_or(app.focus_agent_idx)
            };

            let prev_tree = app.bundle.trees.get(app.preset_idx).cloned();
            let new_leaf_id = format!("split-{}-{}", if horizontal { "r" } else { "d" }, new_id("l").replace('-', ""));
            let new_leaf = TileNode::Leaf { id: new_leaf_id.clone(), pane_type: PaneType::Conversation, agent_idx };

            let Some(tree_mut) = app.bundle.trees.get_mut(app.preset_idx) else {
                return Err(GuiCommandError::new("layout_unavailable", "No active layout tree"));
            };
            // `split_leaf_with` appends as second child; for left/up, insert into anchor then swap leaf positions to order correctly.
            if !crate::tile_ops::split_leaf_with(tree_mut, &anchor, horizontal, new_leaf) {
                return Err(GuiCommandError::new("pane_not_found", format!("Anchor pane {anchor:?} not found")));
            }
            if new_first {
                swap_in_parent(tree_mut, &anchor, &new_leaf_id);
            }
            // Push undo snapshot only after verifying the anchor existed and the tree changed.
            if let Some(t) = prev_tree {
                app.undo_close_tree_stack.push(t);
            }
            app.bindings.insert(new_leaf_id.clone(), agent_idx);
            let prev_idx = app.focus_agent_idx;
            app.focus_agent_idx = agent_idx;
            crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
            app.composer_target_agent = None;
            app.sync_focused_session_mirror_on_switch(prev_idx, agent_idx);
            // Clear zoom so both original and newly split panes are immediately visible.
            app.zoomed_leaf = None;
            Ok(json!({ "pane_id": new_leaf_id, "anchor_pane": anchor, "agent_idx": agent_idx, "created_pane": true }))
        }

        GuiCommand::ClosePane => {
            let pid = params.get("pane_id").and_then(Value::as_str).unwrap_or("focused");
            let lid = if pid == "focused" || pid.is_empty() { focused_pane_id(app) } else { Some(pid.to_string()) };
            let Some(lid) = lid else { return Err(GuiCommandError::new("pane_not_found", "No pane to close")); };
            // Mirror legacy close_leaf behavior (pushes undo_close_tree_stack, cleans tabs/locks).
            let count = app.bundle.trees.get(app.preset_idx).map(leaf_count).unwrap_or(0);
            if count <= 1 {
                return Err(GuiCommandError::new("last_pane", "Cannot close the last pane; switch preset instead"));
            }
            if app.bundle.trees.get(app.preset_idx).and_then(|t| find_leaf(t, &lid)).is_none() {
                return Err(GuiCommandError::new("pane_not_found", format!("Pane {lid:?} not found")));
            }
            app.close_leaf(&lid, cx);
            app.prune_orphaned_pane_local_state();
            Ok(json!({ "closed_pane": lid, "detach_only": true }))
        }

        GuiCommand::MovePane => {
            let src = params.get("source_id").or_else(|| params.get("pane_id")).and_then(Value::as_str).unwrap_or("focused");
            let src_id = if src == "focused" || src.is_empty() { focused_pane_id(app) } else { Some(src.to_string()) };
            let Some(src_id) = src_id else { return Err(GuiCommandError::new("pane_not_found", "Source pane not found")); };
            let dst_id = params.get("target_id").or_else(|| params.get("anchor_pane_id")).and_then(Value::as_str).unwrap_or("");
            let edge_str = params.get("edge").and_then(Value::as_str).unwrap_or("right").to_ascii_lowercase();
            if src_id == dst_id || dst_id.is_empty() {
                return Err(GuiCommandError::new("invalid_params", "source_id and target_id must differ"));
            }
            if app.bundle.trees.get(app.preset_idx).is_none() {
                return Err(GuiCommandError::new("no_tree", "No layout tree"));
            }
            if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
                if find_leaf(tree, &src_id).is_none() || find_leaf(tree, dst_id).is_none() {
                    return Err(GuiCommandError::new("pane_not_found", "Source or target pane missing in layout tree"));
                }
            }
            let edge = match edge_str.as_str() {
                "center" | "swap" => crate::components::pane_dock::DropEdge::Center,
                "left" => crate::components::pane_dock::DropEdge::Left,
                "right" => crate::components::pane_dock::DropEdge::Right,
                "top" | "up" => crate::components::pane_dock::DropEdge::Top,
                "bottom" | "down" => crate::components::pane_dock::DropEdge::Bottom,
                other => return Err(GuiCommandError::new("invalid_params", format!("Invalid move edge {other:?}"))),
            };
            // Shared Reducer handles tree restructure, auto-unzoom and 1 Undo entry (outer execute_gui_command pushes it).
            if !app.dock_move_pane_by_edge_opts(&src_id, &dst_id, edge, actor, false, cx) {
                return Err(GuiCommandError::new("move_failed", "Could not move pane to target position"));
            }
            // Preserve bindings of moved pane (close/dock operations on `bindings` map only reference leaf ids, which are preserved).
            Ok(json!({ "moved": src_id, "target": dst_id, "edge": edge_str }))
        }

        GuiCommand::OpenSession => {
            let target = params.get("sessionPath").or_else(|| params.get("sessionId")).or_else(|| params.get("session")).and_then(Value::as_str)
                .unwrap_or("").trim().to_string();
            if target.is_empty() { return Err(GuiCommandError::new("invalid_params", "open_session requires sessionId or sessionPath")); }
            // 1. Already attached & in app.sessions -> instant local rebind/focus.
            for i in 0..app.sessions.len() {
                if app.session_id_for_agent(i).map(|sid| sid.eq_ignore_ascii_case(&target)).unwrap_or(false) {
                    let pane_id = params.get("pane_id").and_then(Value::as_str).unwrap_or("main");
                    if pane_id != "main" && !pane_id.is_empty() && app.bundle.trees.get(app.preset_idx).and_then(|t| find_leaf(t, pane_id)).is_some() {
                        app.bind_leaf_agent(pane_id, i, cx);
                    } else {
                        app.open_session_in_main_pane(i, cx);
                    }
                    return Ok(json!({ "opened_in_place": true, "agent_idx": i, "session_id": target }));
                }
            }
            // 2. Ask gui-host to open by path or resolve id -> sessionFile via savedSessions first.
            let looks_path = target.ends_with(".jsonl") || target.contains('/') || target.contains('\\');
            let tag_id = new_id("open");
            if looks_path {
                app.gui_pending_open_targets.insert(tag_id.clone(), (params.get("pane_id").and_then(Value::as_str).unwrap_or("main").to_string(), now_ms()));
                if let Some(ctrl) = app.bridge.as_ref() {
                    ctrl.send_rpc_tracked("session.open", json!({ "sessionPath": target, "setPrimary": false }), Some(format!("agentgui.op:{tag_id}")));
                } else {
                    return Err(GuiCommandError::new("not_connected", "GUI bridge is not connected"));
                }
            } else {
                app.gui_pending_open_targets.insert(tag_id.clone(), (params.get("pane_id").and_then(Value::as_str).unwrap_or("main").to_string(), now_ms()));
                app.gui_pending_saved_session_queries.insert(tag_id.clone(), target.clone());
                if let Some(ctrl) = app.bridge.as_ref() {
                    ctrl.send_rpc_tracked("sessions.saved", json!({}), Some(format!("agentgui.saved_sessions:{tag_id}")));
                    ctrl.send_rpc_tracked("sessions.list", json!({}), Some(format!("agentgui.active_sessions:{tag_id}")));
                } else {
                    return Err(GuiCommandError::new("not_connected", "GUI bridge is not connected"));
                }
            }
            Ok(json!({ "queued": true, "session": target }))
        }

        GuiCommand::NewSession => {
            let cwd = params.get("cwd").and_then(Value::as_str).map(str::to_string);
            if let Some(ctrl) = app.bridge.as_ref() {
                let mut p = json!({ "setPrimary": false });
                if let Some(c) = cwd { p["cwd"] = Value::String(c); }
                let tag_id = new_id("new");
                app.gui_pending_new_session.insert(tag_id.clone(), now_ms());
                ctrl.send_rpc_tracked("session.new", p, Some(format!("agentgui.op:{tag_id}")));
                Ok(json!({ "queued": true }))
            } else {
                Err(GuiCommandError::new("not_connected", "GUI bridge is not connected"))
            }
        }
    }
}

fn swap_in_parent(node: &mut TileNode, anchor_id: &str, new_id: &str) {
    match node {
        TileNode::Leaf { .. } => {}
        TileNode::Split { first, second, .. } => {
            let f_is_anchor = matches!(&**first, TileNode::Leaf { id, .. } if id == anchor_id);
            let s_is_new = matches!(&**second, TileNode::Leaf { id, .. } if id == new_id);
            if f_is_anchor && s_is_new {
                std::mem::swap(first, second);
                return;
            }
            swap_in_parent(first, anchor_id, new_id);
            swap_in_parent(second, anchor_id, new_id);
        }
    }
}

fn tree_leaf_value(tree: &TileNode, leaf_id: &str, app: &PrimeAgentApp, focused: Option<&str>) -> Option<Value> {
    match tree {
        TileNode::Leaf { id, .. } if id == leaf_id => Some(node_to_json(tree, app, focused)),
        TileNode::Split { first, second, .. } => tree_leaf_value(first, leaf_id, app, focused).or_else(|| tree_leaf_value(second, leaf_id, app, focused)),
        TileNode::Leaf { .. } => None,
    }
}

fn apply_verbosity_expansion(app: &mut PrimeAgentApp, v: Verbosity) {
    // Default card expanded state: CodeCell & Spawn cards expand when detailed/full.
    for (si, s) in app.sessions.iter().enumerate() {
        for (bi, b) in s.blocks.iter().enumerate() {
            let key = format!("s{}:b{}", si, bi);
            match b {
                Block::CodeCell { status, .. } => {
                    if v.expand_tool_details() || status == "error" {
                        app.expanded_blocks.insert(key);
                    } else if v == Verbosity::Overview {
                        app.expanded_blocks.remove(&key);
                    }
                }
                Block::AgentMessage { .. } => {
                    if v == Verbosity::All { app.expanded_blocks.insert(key); }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Undo layout command (`layout_history`)
// ---------------------------------------------------------------------------

fn undo_layout_command(app: &mut PrimeAgentApp, params: &Value, cx: &mut Context<PrimeAgentApp>) -> Result<Value, GuiCommandError> {
    if app.layout_history.is_empty() {
        // Legacy fallback to close-undo stack.
        app.undo_close_leaf(cx);
        return Ok(json!({ "source": "undo_close_tree_stack" }));
    }
    let chosen: Option<usize> = if let Some(token) = params.get("token").and_then(Value::as_str) {
        app.layout_history.iter().rposition(|e| e.undo_token == token)
    } else if let Some(actor) = params.get("actor").and_then(Value::as_str) {
        app.layout_history.iter().rposition(|e| e.actor == actor)
    } else {
        let steps = params.get("steps").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        app.layout_history.len().checked_sub(steps)
    };
    let Some(i) = chosen else {
        return Err(GuiCommandError::new("undo_not_found", "No matching layout history entry to undo"));
    };
    let target = app.layout_history[i].clone();
    // Restore the `before` snapshot of entry i and drop entries from i onward so `layout_history` stays linear.
    target.before.apply(app);
    app.layout_history.truncate(i);
    Ok(json!({
        "reverted_kind": target.kind,
        "reverted_actor": target.actor,
        "undo_token": target.undo_token,
        "layout_history_depth": app.layout_history.len(),
    }))
}

// ---------------------------------------------------------------------------
// Dynamic widgets / cards (`render_widget`, `show_card`, `mount_widget`)
// ---------------------------------------------------------------------------

fn convert_body_item(item: &Value) -> Value {
    if item.is_string() {
        return json!({ "type": "markdown", "text": item.as_str().unwrap_or("") });
    }
    let mut v = item.clone();
    if let Some(obj) = v.as_object_mut() {
        if !obj.contains_key("type") {
            if let Some(kind) = obj.get("kind").and_then(Value::as_str).map(str::to_string) {
                let t = match kind.as_str() {
                    "metric" | "stat" => "metric".to_string(),
                    other => other.to_string(),
                };
                obj.insert("type".into(), Value::String(t));
            } else if obj.get("label").is_some() && obj.get("value").is_some() {
                obj.insert("type".into(), Value::String("metric".into()));
            }
        }
        if let Some(arr) = obj.get("body").cloned() {
            if let Some(children) = obj.get("children").cloned() {
                // keep explicit children
                let _ = children;
            } else {
                obj.insert("children".into(), Value::Array(arr.as_array().map(|a| a.iter().map(convert_body_item).collect()).unwrap_or_default()));
            }
        }
        // Normalize child arrays
        if let Some(ch) = obj.get("children").and_then(Value::as_array).cloned() {
            obj.insert("children".into(), Value::Array(ch.iter().map(convert_body_item).collect()));
        }
    }
    v
}

fn spec_to_node(spec: &Value, default_title: &str) -> (String, String, Value) {
    let obj = spec.as_object();
    let id = obj.and_then(|o| o.get("id").or_else(|| o.get("card_id")).or_else(|| o.get("widgetKey")))
        .and_then(Value::as_str).unwrap_or("").to_string();
    let title = obj.and_then(|o| o.get("title")).and_then(Value::as_str).unwrap_or(default_title).to_string();
    let node = if let Some(explicit_node) = spec.get("node") {
        explicit_node.clone()
    } else if let Some(body) = spec.get("body").and_then(Value::as_array) {
        let children: Vec<Value> = body.iter().map(convert_body_item).collect();
        json!({ "type": "card", "title": title, "icon": "layers", "children": children })
    } else if let Some(lines) = spec.get("widgetLines").or_else(|| spec.get("lines")).and_then(Value::as_array) {
        // Official setWidget string array
        let children: Vec<Value> = lines.iter().map(convert_body_item).collect();
        json!({ "type": "card", "title": title, "icon": "layers", "children": children })
    } else if let Some(md) = spec.get("markdown").and_then(Value::as_str) {
        json!({ "type": "card", "title": title, "icon": "layers", "children": [{ "type": "markdown", "text": md }] })
    } else if spec.get("type").is_some() {
        spec.clone()
    } else {
        json!({ "type": "card", "title": title, "children": [convert_body_item(spec)] })
    };
    (id, title, node)
}

fn render_widget_command(app: &mut PrimeAgentApp, params: &Value, _cx: &mut Context<PrimeAgentApp>) -> Result<Value, GuiCommandError> {
    let action = params.get("action").and_then(Value::as_str).map(str::to_ascii_lowercase).unwrap_or_else(|| {
        if params.get("card").is_some() || params.get("widget").is_some() || params.get("spec").is_some() || params.get("body").is_some() || params.get("widgetLines").is_some() {
            "mount".into()
        } else {
            "list".into()
        }
    });

    match action.as_str() {
        "list" => {
            let cards: Vec<Value> = app.gui_cards.iter().map(|c| json!({
                "id": c.id, "title": c.title, "placement": c.placement, "node": c.node,
            })).collect();
            Ok(json!({ "cards": cards }))
        }
        "close" | "remove" | "unmount" => {
            let id = params.get("card_id").or_else(|| params.get("id")).or_else(|| params.get("widgetKey")).and_then(Value::as_str).unwrap_or("");
            let before = app.gui_cards.len();
            app.gui_cards.retain(|c| c.id != id);
            if before == app.gui_cards.len() {
                return Err(GuiCommandError::new("card_not_found", format!("Card {id:?} not found")));
            }
            Ok(json!({ "closed_card": id }))
        }
        "update" | "patch" => {
            let id = params.get("card_id").or_else(|| params.get("id")).and_then(Value::as_str).unwrap_or("").to_string();
            let pos = app.gui_cards.iter().position(|c| c.id == id).ok_or_else(|| GuiCommandError::new("card_not_found", format!("Card {id:?} not found")))?;
            // Merge into spec and rebuild node cleanly
            let mut spec = params.get("card").or_else(|| params.get("widget")).cloned().unwrap_or_else(|| json!({}));
            if let Some(obj) = spec.as_object_mut() {
                if let Some(body) = params.get("body") { obj.insert("body".into(), body.clone()); }
                if let Some(title) = params.get("title") { obj.insert("title".into(), title.clone()); }
            }
            if let Some(patch) = params.get("patch").and_then(Value::as_object) {
                if let Some(obj) = spec.as_object_mut() {
                    for (k, v) in patch { obj.insert(k.clone(), v.clone()); }
                }
            }
            // Reconstruct from previous raw spec stored in node for fields not overridden:
            // For update with body, body takes precedence (most common usage).
            let title = spec.get("title").and_then(Value::as_str).unwrap_or(&app.gui_cards[pos].title).to_string();
            let node = if let Some(body) = spec.get("body").and_then(Value::as_array) {
                json!({ "type": "card", "title": title, "icon": "layers", "children": body.iter().map(convert_body_item).collect::<Vec<_>>() })
            } else {
                // Shallow merge body children by appending or replacing node spec
                spec_to_node(&spec, &title).2
            };
            app.gui_cards[pos].title = title;
            app.gui_cards[pos].node = node;
            app.gui_cards[pos].updated_ms = now_ms();
            Ok(json!({ "card_id": id, "updated": true }))
        }
        _ => {
            let spec = params.get("card").or_else(|| params.get("widget")).or_else(|| params.get("spec")).cloned().unwrap_or_else(|| {
                let mut c = params.clone();
                if let Some(o) = c.as_object_mut() {
                    for k in ["action", "background", "placement", "focus", "reveal"] { o.remove(k); }
                }
                c
            });
            if !spec.is_object() {
                return Err(GuiCommandError::new("invalid_params", "Widget spec must be a JSON object"));
            }
            let (mut id, title, mut node) = spec_to_node(&spec, "Widget");
            if id.is_empty() { id = new_id("card"); node["id"] = Value::String(id.clone()); }
            if spec.get("widgetKey").is_some() { node = spec.clone(); }
            let placement = params.get("placement").and_then(Value::as_str)
                .or_else(|| spec.get("placement").and_then(Value::as_str))
                .or_else(|| spec.get("widgetPlacement").and_then(Value::as_str))
                .map(|s| match s {
                    "belowEditor" | "bottom" | "bottom_drawer" | "drawer" => "drawer",
                    _ => "tool_tab",
                })
                .unwrap_or("tool_tab")
                .to_string();
            let pinned = params.get("pinned").and_then(Value::as_bool).unwrap_or(false);

            let existed = app.gui_cards.iter().any(|c| c.id == id);
            if let Some(existing) = app.gui_cards.iter_mut().find(|c| c.id == id) {
                existing.title = title;
                existing.node = node;
                existing.placement = placement.clone();
                existing.updated_ms = now_ms();
                existing.pinned = pinned || existing.pinned;
            } else {
                app.gui_cards.push(WidgetCard { id: id.clone(), title, placement: placement.clone(), node, updated_ms: now_ms(), pinned });
            }

            let background = params.get("background").and_then(Value::as_bool).unwrap_or(false);
            let explicit_focus = params
                .get("focus")
                .or_else(|| params.get("reveal"))
                .and_then(Value::as_bool);
            // Only auto-reveal/switch to the Widgets tab on FIRST mount (when not background),
            // or if the caller explicitly passes `focus: true` / `reveal: true`.
            // Periodic refreshes of an existing card MUST NOT yank the user away from Inspect/Trace/Graph!
            let should_reveal_tab = match explicit_focus {
                Some(f) => f && !background,
                None => !existed && !background,
            };
            if placement == "tool_tab" && should_reveal_tab {
                // Open Widgets tab in existing tool pane (never disrupt conversation slots), or open it in current tool slot.
                let target_tool = params.get("pane_id").and_then(Value::as_str).filter(|pid| *pid != "focused").map(str::to_string).or_else(|| tool_leaf_id(app));
                if let Some(tlid) = target_tool {
                    app.leaf_tool_tabs.insert(tlid, WIDGET_TAB_INDEX);
                } else {
                    // No tool slot in current layout (e.g. pure conversation preset): split a non-conversation pane on the right (undoable).
                    if let Some(tree) = app.bundle.trees.get(app.preset_idx).cloned() {
                        if let Some(focus_id) = focused_pane_id(app) {
                            app.undo_close_tree_stack.push(tree.clone());
                            let new_tid = format!("widget-slot-{}", new_id("t").replace('-', ""));
                            let w_leaf = TileNode::Leaf { id: new_tid.clone(), pane_type: PaneType::Widget, agent_idx: app.focus_agent_idx };
                            let before_bindings = app.bindings.clone();
                            let before_tabs = app.leaf_tool_tabs.clone();
                            if let Some(tm) = app.bundle.trees.get_mut(app.preset_idx) {
                                if crate::tile_ops::split_leaf_with(tm, &focus_id, true, w_leaf) {
                                    app.bindings.insert(new_tid.clone(), app.focus_agent_idx);
                                    app.leaf_tool_tabs.insert(new_tid.clone(), WIDGET_TAB_INDEX);
                                    push_layout_entry(app, "render_widget:split_tool_slot", "system:widget", LayoutSnapshot { preset_idx: app.preset_idx, tree, bindings: before_bindings, leaf_tool_tabs: before_tabs, zoomed_leaf: app.zoomed_leaf.clone() });
                                }
                            }
                        }
                    }
                }
            }
            Ok(json!({ "card_id": id, "placement": placement, "mounted": true, "updated": existed }))
        }
    }
}

// ---------------------------------------------------------------------------
// Extension UI (`extension_ui_request`) -> cards / dialogs / status / toast
// ---------------------------------------------------------------------------

pub fn handle_extension_ui_request_event(app: &mut PrimeAgentApp, session_id_opt: Option<String>, data: &Value, cx: &mut Context<PrimeAgentApp>) {
    // Accept both `{ id, method, payload, sessionId }` (from gui-host) and `{ request: { ... } }` wrappers.
    let req = data.get("request").filter(|r| r.is_object()).unwrap_or(data);
    let request_id = req.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    let payload = req.get("payload").cloned().unwrap_or_else(|| data.get("payload").cloned().unwrap_or(Value::Null));
    let session_id = req.get("sessionId").and_then(Value::as_str).map(str::to_string).or(session_id_opt);

    match method.as_str() {
        "select" | "confirm" | "input" | "editor" => {
            let title = payload.get("title").and_then(Value::as_str).unwrap_or(&method).to_string();
            let message = payload.get("message").and_then(Value::as_str)
                .or_else(|| payload.get("placeholder").and_then(Value::as_str)).unwrap_or("").to_string();
            let options: Vec<String> = payload.get("options").and_then(Value::as_array).map(|a| {
                a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect()
            }).unwrap_or_default();
            if !request_id.is_empty() && !app.gui_ext_dialogs.iter().any(|d| d.request_id == request_id) {
                let timeout_ms = payload.get("timeout").and_then(Value::as_u64).unwrap_or(300_000).min(600_000);
                app.gui_ext_dialog_deadlines.insert(request_id.clone(), now_ms() + timeout_ms);
                app.gui_ext_dialogs.push(PendingExtDialog { request_id: request_id.clone(), session_id, method, title, message, options });
            }
            cx.notify();
        }
        "setWidget" => {
            let key = payload.get("widgetKey").or_else(|| payload.get("key")).and_then(Value::as_str).unwrap_or("extension-widget").to_string();
            let lines = payload.get("widgetLines").or_else(|| payload.get("content"));
            match lines {
                None | Some(Value::Null) => {
                    app.gui_cards.retain(|c| c.id != key);
                }
                Some(v) => {
                    let spec = json!({
                        "id": key,
                        "title": key,
                        "widgetLines": v.clone(),
                        "placement": "tool_tab",
                    });
                    let _ = render_widget_command(app, &json!({ "action": "mount", "card": spec, "background": true }), cx);
                }
            }
            cx.notify();
        }
        "notify" => {
            let msg = payload.get("message").and_then(Value::as_str).unwrap_or("");
            let level = payload.get("notifyType").or_else(|| payload.get("type")).and_then(Value::as_str).unwrap_or("info");
            push_toast(app, msg, level, 4500);
            cx.notify();
        }
        "setStatus" => {
            let key = payload.get("statusKey").or_else(|| payload.get("key")).and_then(Value::as_str).unwrap_or("status").to_string();
            let text = payload.get("statusText").or_else(|| payload.get("text")).and_then(Value::as_str);
            match text {
                Some(t) if !t.is_empty() => { app.gui_statuses.insert(key, t.to_string()); }
                _ => { app.gui_statuses.remove(&key); }
            }
            cx.notify();
        }
        "setEditorText" | "pasteToEditor" => {
            if let Some(txt) = payload.get("text").and_then(Value::as_str) {
                app.gui_statuses.insert("composer_suggestion".into(), txt.to_string());
                cx.notify();
            }
        }
        "setTitle" => {
            if let Some(t) = payload.get("title").and_then(Value::as_str) {
                app.gui_statuses.insert("window_title".into(), t.to_string());
                cx.notify();
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Python `gui` command relay handler (executed inside pump_bridge_events on GPUI thread)
// ---------------------------------------------------------------------------

pub fn handle_remote_gui_command(app: &mut PrimeAgentApp, data: &Value, cx: &mut Context<PrimeAgentApp>) -> (String, Value) {
    let request_id = data.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
    let command = data.get("command").and_then(Value::as_str).unwrap_or("");
    let actor = data.get("actor").and_then(Value::as_str).unwrap_or("model:gui-python");
    let params_in = data.get("params").cloned().unwrap_or(Value::Object(Map::new()));
    let mut params = params_in;
    if let Some(idem) = data.get("idempotency_key").and_then(Value::as_str) {
        if let Some(o) = params.as_object_mut() { o.insert("idempotency_key".into(), Value::String(idem.to_string())); }
    }
    let res = execute_gui_command(app, command, &params, actor, cx);
    let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(true);
    if ok { (request_id, res) } else { (request_id, res.get("error").cloned().unwrap_or(res)) }
}

pub fn handle_bridge_rpc_callback(app: &mut PrimeAgentApp, op_key: &str, ok: bool, result: &Value, error: Option<&str>, cx: &mut Context<PrimeAgentApp>) {
    if op_key.starts_with("agentgui.saved_sessions:") {
        let tag_id = op_key.trim_start_matches("agentgui.saved_sessions:");
        let target = app.gui_pending_saved_session_queries.get(tag_id).cloned();
        app.gui_pending_saved_session_queries.remove(tag_id);
        if !ok { return; }
        let Some(target) = target else { return; };
        // Search saved sessions list for matching sessionId / path prefix.
        let arr = result.as_array().cloned()
            .or_else(|| result.get("sessions").and_then(Value::as_array).cloned())
            .or_else(|| result.get("items").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let tl = target.to_ascii_lowercase();
        for item in &arr {
            let sid = item.get("sessionId").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or("");
            let file = item.get("sessionFile").or_else(|| item.get("path")).or_else(|| item.get("file")).and_then(Value::as_str).unwrap_or("");
            let name = item.get("sessionName").or_else(|| item.get("name")).and_then(Value::as_str).unwrap_or("");
            if sid.eq_ignore_ascii_case(&target) || file.to_ascii_lowercase().contains(&tl) || (!name.is_empty() && name.to_ascii_lowercase() == tl) {
                if !file.is_empty() {
                    if let Some(ctrl) = app.bridge.as_ref() {
                        ctrl.send_rpc_tracked("session.open", json!({ "sessionPath": file, "setPrimary": false }), Some(format!("agentgui.op:{}", tag_id)));
                    }
                }
                return;
            }
        }
        // Fallback: try passing target as sessionPath to session.open (daemon resolves some ids)
        if let Some(ctrl) = app.bridge.as_ref() {
            ctrl.send_rpc_tracked("session.open", json!({ "sessionPath": target, "setPrimary": false }), Some(format!("agentgui.op:{tag_id}")));
        }
        return;
    }
    if op_key.starts_with("agentgui.active_sessions:") {
        // Active session list also checked in on_bridge_rpc_result open callback via `app` state after refresh; nothing extra needed here.
        return;
    }
    if !op_key.starts_with("agentgui.op:") { return; }
    let tag_id = op_key.trim_start_matches("agentgui.op:");
    let target_pane = app.gui_pending_open_targets.get(tag_id).map(|(p, _)| p.clone()).unwrap_or_else(|| "main".to_string());
    app.gui_pending_open_targets.remove(tag_id);
    app.gui_pending_new_session.remove(tag_id);

    if !ok {
        push_toast(app, &format!("Session operation failed: {}", error.unwrap_or("unknown error")), "error", 5000);
        cx.notify();
        return;
    }

    // Extract activeSessionId from session.open / session.new result.
    let res_sid = result.get("activeSessionId").and_then(Value::as_str).map(str::to_string)
        .or_else(|| result.get("state").and_then(|s| s.get("activeSessionId")).and_then(Value::as_str).map(str::to_string));

    if let Some(sid) = res_sid {
        app.pending_focus_sid = Some(sid.clone());
        // Refresh sessions list via the main BridgeController tracked tag it already understands.
        if let Some(ctrl) = app.bridge.as_ref() {
            app.session_refresh_in_flight = true;
            let _ = ctrl.send_rpc_tracked("sessions.list", json!({}), Some("sessions.list.refresh".into()));
        }
        app.gui_deferred_session_focus.push((sid, target_pane, now_ms() + 5_000));
    }
    cx.notify();
}

/// Called from `bridge_state::apply_sessions_list_result` after indices have been rebuilt,
/// to bind a newly opened session into the pane requested by Python `open_session`/`new_session`.
pub fn apply_deferred_session_focus(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    if app.gui_deferred_session_focus.is_empty() { return; }
    let now = now_ms();
    let pending = std::mem::take(&mut app.gui_deferred_session_focus);
    let mut keep = Vec::new();
    for (sid, pane_id, deadline) in pending {
        let found = (0..app.sessions.len()).find(|&i| app.session_id_for_agent(i).map(|s| s == sid).unwrap_or(false));
        if let Some(idx) = found {
            if pane_id != "main" && !pane_id.is_empty() && pane_id != "focused" {
                if app.bundle.trees.get(app.preset_idx).and_then(|t| find_leaf(t, &pane_id)).is_some() {
                    app.bind_leaf_agent(&pane_id, idx, cx);
                } else {
                    app.focus_agent(idx, cx);
                }
            } else if pane_id == "focused" {
                if let Some(fid) = focused_pane_id(app) { app.bind_leaf_agent(&fid, idx, cx); } else { app.focus_agent(idx, cx); }
            } else {
                app.open_session_in_main_pane(idx, cx);
            }
            let prev_idx = app.focus_agent_idx;
            app.focus_agent_idx = idx;
            crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
            app.composer_target_agent = None;
            app.sync_focused_session_mirror_on_switch(prev_idx, idx);
            app.active_session_id = Some(sid);
            cx.notify();
            continue;
        }
        if now < deadline {
            keep.push((sid, pane_id, deadline));
        }
    }
    app.gui_deferred_session_focus = keep;
}

// ---------------------------------------------------------------------------
// Rendering: Widgets tab (index 3 in tool slots) + drawer + toasts + dialogs
// ---------------------------------------------------------------------------

pub fn render_widgets_tab_readonly(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    render_widgets_tab(app, cx)
}

fn render_widgets_tab(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let p = app.theme().clone();
    let cards: Vec<WidgetCard> = app.gui_cards.iter().filter(|c| c.placement == "tool_tab").cloned().collect();

    let mut col = div().w_full().px_3().py_3().flex().flex_col().gap_3();

    // Status chips from `pi.ui.setStatus`
    if !app.gui_statuses.is_empty() {
        let mut srow = div().w_full().flex().flex_row().flex_wrap().gap_2();
        let mut keys: Vec<&String> = app.gui_statuses.keys().collect();
        keys.sort();
        for k in keys {
            if k == "composer_suggestion" || k == "window_title" { continue; }
            let txt = format!("{}: {}", k, app.gui_statuses[k]);
            srow = srow.child(div().px_2().py_0p5().rounded(px(4.)).bg(p.c(&p.bg_elevated)).text_size(px(10.5)).text_color(p.c(&p.text_secondary)).child(txt));
        }
        col = col.child(srow);
    }

    if cards.is_empty() {
        col = col.child(
            div()
                .w_full().py_8().px_4()
                .rounded(px(6.))
                .bg(p.c(&p.bg_card))
                .border_1().border_color(p.c(&p.border_subtle))
                .flex().flex_col().items_center().gap_2()
                .child(icon("layers", 24., p.c(&p.text_muted)))
                .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(p.c(&p.text_secondary)).child("No dynamic widgets mounted"))
                .child(div().text_size(px(11.)).text_color(p.c(&p.text_muted)).child("Python: gui.mount_widget(\"metrics\", {...})"))
                .child(div().text_size(px(11.)).text_color(p.c(&p.text_muted)).child("Extension: pi.ui.setWidget(\"key\", [\"...\"])")),
        );
    } else {
        for card in &cards {
            col = col.child(render_card_wrapper(app, &p, card, cx));
        }
    }

    div()
        .w_full().h_full().overflow_y_scrollbar_id(SharedString::from("widgets-tab-scroll"))
        .child(col)
        .into_any_element()
}

fn tag_buttons_with_card(node: &Value, card_id: &str) -> Value {
    // Recursively tag button nodes with card_id in payload so `take_dynamic_ui_events` identifies source card.
    match node {
        Value::Array(arr) => Value::Array(arr.iter().map(|v| tag_buttons_with_card(v, card_id)).collect()),
        Value::Object(obj) => {
            let mut m = obj.clone();
            let t = m.get("type").and_then(Value::as_str).unwrap_or("");
            if t == "button" {
                let mut payload = m.get("payload").cloned().unwrap_or(Value::Object(Map::new()));
                if let Some(po) = payload.as_object_mut() {
                    po.insert("cardId".into(), Value::String(card_id.to_string()));
                    if let Some(act) = m.get("action").cloned() {
                        po.entry("action".to_string()).or_insert(act);
                    }
                } else {
                    payload = json!({ "cardId": card_id, "payload": payload });
                }
                m.insert("payload".into(), payload);
                if m.get("action").is_none() {
                    if let Some(id) = m.get("id").cloned() { m.insert("action".into(), id); }
                }
            }
            if let Some(ch) = m.get("children").cloned() {
                m.insert("children".into(), tag_buttons_with_card(&ch, card_id));
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

fn render_card_wrapper(_app: &PrimeAgentApp, p: &ThemePalette, card: &WidgetCard, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let cid = card.id.clone();
    let cid_rm = card.id.clone();

    let header = div()
        .w_full().px_3().py_2()
        .flex().flex_row().items_center().justify_between()
        .border_b_1().border_color(p.c(&p.border_subtle))
        .child(
            div().flex().flex_row().items_center().gap_2()
                .child(icon("layers", 12., p.c(&p.accent)))
                .child(div().text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(p.c(&p.text_primary)).child(card.title.clone())),
        )
        .child(
            div()
                .id(SharedString::from(format!("close-card-{cid}")))
                .w(px(20.)).h(px(20.)).rounded(px(4.)).cursor_pointer()
                .flex().items_center().justify_center()
                .hover({ let bg = p.c(&p.bg_hover); move |s| s.bg(bg) })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.gui_cards.retain(|c| c.id != cid_rm);
                    cx.notify();
                }))
                .child(icon("x", 11., p.c(&p.text_muted))),
        );

    let mut clean_node = card.node.clone();
    if let Some(obj) = clean_node.as_object_mut() {
        // Avoid double-rendering title: wrapper header already shows card.title
        if obj.get("type").and_then(|t| t.as_str()) == Some("card") {
            obj.remove("title");
        }
    }
    let tagged = tag_buttons_with_card(&clean_node, &card.id);
    let body = render_dynamic_node(&tagged, &format!("card-{}", card.id), p, cx);

    div()
        .id(SharedString::from(format!("widget-card-{}", card.id)))
        .w_full().rounded(px(6.)).bg(p.c(&p.bg_card))
        .border_1().border_color(p.c(&p.border_subtle))
        .flex().flex_col()
        .child(header)
        .child(body)
        .into_any_element()
}

pub fn render_overlays(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> Vec<AnyElement> {
    let p = app.theme().clone();
    let mut out: Vec<AnyElement> = Vec::new();

    // 1. Bottom drawer cards
    let drawer_cards: Vec<WidgetCard> = app.gui_cards.iter().filter(|c| c.placement == "drawer").cloned().collect();
    if !drawer_cards.is_empty() {
        let mut col = div().flex().flex_col().gap_2().w(px(360.));
        for c in &drawer_cards {
            col = col.child(render_card_wrapper(app, &p, c, cx));
        }
        out.push(
            div().id("widget-drawer-overlay").absolute().right(px(12.)).bottom(px(56.))
                .child(col)
                .into_any_element(),
        );
    }

    // 2. Non-blocking toasts bottom-right
    if !app.gui_toasts.is_empty() {
        let mut stack = div().flex().flex_col().items_end().gap_2();
        for t in &app.gui_toasts {
            let col: Hsla = match t.level.as_str() {
                "error" => p.c(&p.error),
                "warning" => p.c(&p.warning),
                _ => p.c(&p.accent),
            };
            stack = stack.child(
                div()
                    .px_3().py_2().rounded(px(6.)).bg(p.c(&p.bg_elevated))
                    .border_1().border_color(col)
                    .flex().flex_row().items_center().gap_2()
                    .child(icon("circle", 8., col))
                    .child(div().text_size(px(11.5)).text_color(p.c(&p.text_primary)).child(t.message.clone())),
            );
        }
        out.push(
            div().id("gui-toast-stack").absolute().right(px(12.)).bottom(px(12.))
                .child(stack)
                .into_any_element(),
        );
    }

    // 3. Extension UI dialog overlay (select / confirm / input / editor) -- topmost modal
    if let Some(dlg) = app.gui_ext_dialogs.first().cloned() {
        let card = render_extension_ui_request(&dlg.request_id, &dlg.method, &dlg.title, &dlg.message, &dlg.options, &p, cx);
        let mut veil: Hsla = p.c(&p.bg_base);
        veil.a = 0.45;
        out.push(
            div()
                .id("extension-ui-dialog-veil")
                .absolute().left(px(0.)).top(px(0.)).size_full()
                .bg(veil)
                .flex().items_center().justify_center()
                .on_click(cx.listener(|_this, _, _, cx| {
                    // Click outside does NOT dismiss; only explicit buttons or cancel icon reply.
                    cx.stop_propagation();
                }))
                .child(card)
                .into_any_element(),
        );
    }

    out
}

/// Process button events emitted by `dynamic_ui` inside cards: forward to `gui-host` so
/// connected Python `gui` modules receive `gui.card_action` events (and update cards optimistically).
pub fn flush_widget_action_events(ctrl: Option<&std::sync::Arc<crate::bridge_state::BridgeController>>) {
    for (btn_id, payload) in crate::components::dynamic_ui::take_dynamic_ui_events() {
        if let Some(ctrl) = ctrl {
            ctrl.send_rpc("gui.card_action", json!({
                "buttonId": btn_id,
                "payload": payload,
            }));
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests for pure helpers (run with `cargo test --lib agent_gui`)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_parse_and_undo_rules() {
        assert_eq!(GuiCommand::parse("focus_agent"), Some(GuiCommand::FocusAgent));
        assert_eq!(GuiCommand::parse("set_theme"), Some(GuiCommand::SetTheme));
        assert_eq!(GuiCommand::parse("split"), Some(GuiCommand::SplitPane));
        assert!(GuiCommand::GetUiState.is_read_only());
        assert!(GuiCommand::SplitPane.enters_layout_history());
        assert!(!GuiCommand::FocusAgent.enters_layout_history());
        assert_eq!(GuiCommand::all().len(), 18);
    }

    #[test]
    fn convert_body_and_card_node_normalization() {
        let spec = json!({
            "id": "m1",
            "title": "Benchmark",
            "body": [
                { "kind": "metric", "label": "p99", "value": "42ms" },
                "plain markdown line"
            ]
        });
        let (id, title, node) = spec_to_node(&spec, "fallback");
        assert_eq!(id, "m1");
        assert_eq!(title, "Benchmark");
        assert_eq!(node["type"], "card");
        assert_eq!(node["children"][0]["type"], "metric");
        assert_eq!(node["children"][1]["type"], "markdown");
    }

    #[test]
    fn button_card_tagging_preserves_payload_and_adds_card_id() {
        let node = serde_json::json!({
            "type": "card",
            "title": "Ops",
            "children": [
                { "type": "button", "id": "ping-1", "label": "Ping", "payload": { "action": "ping" } },
                { "type": "row", "children": [ { "type": "button", "id": "stop-1", "label": "Stop" } ] }
            ]
        });
        let tagged = tag_buttons_with_card(&node, "metrics-card");
        assert_eq!(tagged["children"][0]["payload"]["cardId"], "metrics-card");
        assert_eq!(tagged["children"][0]["payload"]["action"], "ping");
        assert_eq!(tagged["children"][1]["children"][0]["action"], "stop-1");
        assert_eq!(tagged["children"][1]["children"][0]["payload"]["cardId"], "metrics-card");
    }

    #[test]
    fn metric_and_table_specs_map_to_native_dynamic_ui_types() {
        let body = vec![
            serde_json::json!({ "kind": "metric", "label": "CPU", "value": 42 }),
            serde_json::json!({ "type": "table", "columns": ["k"], "rows": [["v"]] }),
        ];
        let converted: Vec<Value> = body.iter().map(convert_body_item).collect();
        assert_eq!(converted[0]["type"], "metric");
        assert_eq!(converted[1]["type"], "table");
    }

    #[test]
    fn pane_cap_constants_are_unbounded() {
        assert_eq!(SOFT_PANE_CAP, usize::MAX);
        assert_eq!(HARD_PANE_CAP, usize::MAX);
    }
}

#[cfg(all(test, feature = "test-support"))]
mod pane_and_widget_gpui_tests {
    use super::*;
    use gpui_kit::{App, TestAppContext};
    use crate::mock::AgentSessionData;

    fn fixture_session(name: &str) -> AgentSessionData {
        let mut s = AgentSessionData::new_pending(name, "C:/test-work");
        s.role = AgentRole::Root;
        s.status = AgentStatus::Idle;
        s.model = "test/model".to_string();
        s
    }

    fn setup_app<'a>(
        cx: &'a mut TestAppContext,
        tree: TileNode,
    ) -> (gpui_kit::Entity<PrimeAgentApp>, &'a mut gpui_kit::VisualTestContext) {
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
        let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(wcx, |app, _| {
            app.sessions = vec![fixture_session("root-a"), fixture_session("child-b")];
            app.settings.allow_agent_gui_commands = true;
            app.preset_idx = 0;
            app.bundle.trees[0] = tree;
            app.zoomed_leaf = None;
            app.bindings.clear();
            app.bindings.insert("conv-0".to_string(), 0);
            app.leaf_tool_tabs.clear();
            app.gui_cards.clear();
        });
        (app_ent, wcx)
    }

    #[gpui_kit::test]
    fn split_pane_succeeds_past_six_panes_and_widget_splits_without_cap(cx: &mut TestAppContext) {
        let initial_tree = TileNode::Leaf {
            id: "conv-0".to_string(),
            pane_type: PaneType::Conversation,
            agent_idx: 0,
        };
        let (app_ent, wcx) = setup_app(cx, initial_tree);

        app_ent.update(wcx, |app, cx| {
            // Split 7 times to reach 8 panes (past both legacy soft cap 4 and hard cap 6),
            // even while passing legacy `allow_soft_cap_exceed: false`.
            for i in 0..7 {
                let res = execute_gui_command(
                    app,
                    "split_pane",
                    &json!({ "direction": "right", "allow_soft_cap_exceed": false }),
                    "model:test",
                    cx,
                );
                assert_eq!(
                    res.get("ok").and_then(Value::as_bool),
                    Some(true),
                    "split_pane #{i} must succeed past 6 panes: {res}"
                );
                assert_eq!(res.get("created_pane").and_then(Value::as_bool), Some(true));
            }
            assert_eq!(leaf_count(&app.bundle.trees[0]), 8);

            let listed = execute_gui_command(app, "list_panes", &json!({}), "model:test", cx);
            assert_eq!(listed.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(listed.get("active_tiled_panes").and_then(Value::as_u64), Some(8));
            assert_eq!(listed.get("soft_cap"), Some(&Value::Null));
            assert_eq!(listed.get("hard_cap"), Some(&Value::Null));
            assert_eq!(listed.get("unbounded").and_then(Value::as_bool), Some(true));
            assert_eq!(listed.get("panes").and_then(Value::as_array).map(Vec::len), Some(8));

            // Mounting a widget when 8 conversation panes are open (no tool pane yet) splits a 9th pane.
            let wres = execute_gui_command(
                app,
                "render_widget",
                &json!({ "card": { "id": "live-9th", "title": "Live 9th", "body": ["metrics ok"] } }),
                "model:test",
                cx,
            );
            assert_eq!(wres.get("ok").and_then(Value::as_bool), Some(true), "render_widget result: {wres}");
            assert_eq!(wres.get("mounted").and_then(Value::as_bool), Some(true));
            assert_eq!(wres.get("updated").and_then(Value::as_bool), Some(false));
            assert_eq!(leaf_count(&app.bundle.trees[0]), 9, "widget must split in past 6 panes");
        });
    }

    #[gpui_kit::test]
    fn render_widget_refresh_does_not_steal_tool_tab_unless_focus_explicit(cx: &mut TestAppContext) {
        let tree = TileNode::Split {
            horizontal: true,
            ratio: 0.6,
            first: Box::new(TileNode::Leaf {
                id: "conv-0".to_string(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(TileNode::Leaf {
                id: "tool-0".to_string(),
                pane_type: PaneType::Inspect,
                agent_idx: 0,
            }),
        };
        let (app_ent, wcx) = setup_app(cx, tree);

        app_ent.update(wcx, |app, cx| {
            app.leaf_tool_tabs.insert("tool-0".to_string(), 0);

            // 1. First mount switches tool pane to Widgets tab.
            let r1 = execute_gui_command(
                app,
                "render_widget",
                &json!({ "card": { "id": "live-card", "title": "Monitor", "body": ["tick 1"] } }),
                "model:test",
                cx,
            );
            assert_eq!(r1.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(r1.get("mounted").and_then(Value::as_bool), Some(true));
            assert_eq!(r1.get("updated").and_then(Value::as_bool), Some(false));
            assert_eq!(app.leaf_tool_tabs.get("tool-0"), Some(&WIDGET_TAB_INDEX));

            // 2. User switches tool pane to Inspect (tab 0); periodic refresh must NOT steal tab.
            app.leaf_tool_tabs.insert("tool-0".to_string(), 0);
            let r2 = execute_gui_command(
                app,
                "render_widget",
                &json!({ "card": { "id": "live-card", "title": "Monitor", "body": ["tick 2"] } }),
                "model:test",
                cx,
            );
            assert_eq!(r2.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(r2.get("mounted").and_then(Value::as_bool), Some(true));
            assert_eq!(r2.get("updated").and_then(Value::as_bool), Some(true));
            assert_eq!(app.leaf_tool_tabs.get("tool-0"), Some(&0), "refresh must not steal Inspect tab");
            assert_eq!(app.gui_cards.len(), 1);
            assert_eq!(app.gui_cards[0].node["children"][0]["text"], json!("tick 2"));

            // 3. User switches tool pane to Graph (tab 2); periodic refresh still preserves tab 2.
            app.leaf_tool_tabs.insert("tool-0".to_string(), 2);
            let r3 = execute_gui_command(
                app,
                "render_widget",
                &json!({ "card": { "id": "live-card", "title": "Monitor", "body": ["tick 3"] } }),
                "model:test",
                cx,
            );
            assert_eq!(r3.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(r3.get("updated").and_then(Value::as_bool), Some(true));
            assert_eq!(app.leaf_tool_tabs.get("tool-0"), Some(&2), "refresh must not steal Graph tab");
            assert_eq!(app.gui_cards[0].node["children"][0]["text"], json!("tick 3"));

            // 4. Explicit `focus: true` switches tool pane back to Widgets tab.
            let r4 = execute_gui_command(
                app,
                "render_widget",
                &json!({
                    "card": { "id": "live-card", "title": "Monitor", "body": ["tick 4"] },
                    "focus": true
                }),
                "model:test",
                cx,
            );
            assert_eq!(r4.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(r4.get("updated").and_then(Value::as_bool), Some(true));
            assert_eq!(app.leaf_tool_tabs.get("tool-0"), Some(&WIDGET_TAB_INDEX));
            assert_eq!(app.gui_cards[0].node["children"][0]["text"], json!("tick 4"));

            // 5. Explicit `reveal: true` also switches back, while `background: true` suppresses focus.
            app.leaf_tool_tabs.insert("tool-0".to_string(), 0);
            let r5 = execute_gui_command(
                app,
                "render_widget",
                &json!({
                    "card": { "id": "live-card", "title": "Monitor", "body": ["tick 5"] },
                    "reveal": true
                }),
                "model:test",
                cx,
            );
            assert_eq!(r5.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(app.leaf_tool_tabs.get("tool-0"), Some(&WIDGET_TAB_INDEX));

            app.leaf_tool_tabs.insert("tool-0".to_string(), 0);
            let r6 = execute_gui_command(
                app,
                "render_widget",
                &json!({
                    "card": { "id": "live-card", "title": "Monitor", "body": ["tick 6"] },
                    "focus": true,
                    "background": true
                }),
                "model:test",
                cx,
            );
            assert_eq!(r6.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(app.leaf_tool_tabs.get("tool-0"), Some(&0), "background:true suppresses focus");
        });
    }
}
