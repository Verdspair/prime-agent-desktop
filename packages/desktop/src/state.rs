use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use base64::Engine;

use crate::mock::{AgentSessionData, AgentStatus, Block, VarNode};
use crate::protocol::{map_slash_command, SlashAction};
use crate::theme::ThemePalette;
use crate::components::composer::ComposerState;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PaneType { Conversation, Inspect, Trace, Graph }

#[derive(Clone, Debug, Deserialize)]
pub struct JsonNode {
    #[serde(rename = "type")]
    pub node_type: String,
    pub id: String,
    pub direction: Option<String>,
    pub ratio: Option<f32>,
    pub children: Option<Vec<JsonNode>>,
    pub pane_type: Option<PaneType>,
    pub agent_role: Option<String>,
}

#[derive(Clone, Debug)]
pub enum TileNode {
    Leaf { id: String, pane_type: PaneType, agent_idx: usize },
    Split { horizontal: bool, ratio: f32, first: Box<TileNode>, second: Box<TileNode> },
}

#[derive(Deserialize)]
struct PresetEntry { tree: JsonNode }

pub struct PresetBundle {
    pub trees: Vec<TileNode>,
    pub content_max_width: f32,
}

pub fn load_preset_bundle(assets: &[(String, String)]) -> PresetBundle {
    let mut raw: Option<serde_json::Value> = None;
    for (k, v) in assets {
        if k == "layouts/presets.json" { raw = serde_json::from_str(v).ok(); }
    }
    let raw = raw.expect("layouts/presets.json missing");
    let content_max_width = raw["leaf_defaults"]["conversation"]["content_max_width_px"].as_f64().unwrap_or(760.0) as f32;

    fn parse(n: &JsonNode, focus_idx: usize, sessions: &[AgentSessionData]) -> TileNode {
        if n.node_type == "split" {
            let horiz = n.direction.as_deref() != Some("column");
            let ch = n.children.as_ref().unwrap();
            TileNode::Split {
                horizontal: horiz,
                ratio: n.ratio.unwrap_or(0.5),
                first: Box::new(parse(&ch[0], focus_idx, sessions)),
                second: Box::new(parse(&ch[1], focus_idx, sessions)),
            }
        } else {
            let role = n.agent_role.as_deref().unwrap_or("focus");
            let agent_idx = if role == "child_of_focus" {
                sessions.iter().position(|s| s.parent_idx == Some(focus_idx)).unwrap_or(focus_idx)
            } else { focus_idx };
            TileNode::Leaf {
                id: n.id.clone(),
                pane_type: n.pane_type.clone().unwrap_or(PaneType::Conversation),
                agent_idx,
            }
        }
    }

    let sessions = crate::mock::empty_sessions();
    let presets_obj = raw["presets"].as_object().unwrap();
    let names = vec!["focus".to_string(), "command".to_string(), "debug".to_string()];
    let mut trees = Vec::new();
    for k in &names {
        if presets_obj.contains_key(k) {
            let entry: PresetEntry = serde_json::from_value(presets_obj[k].clone()).unwrap();
            trees.push(parse(&entry.tree, 0, &sessions));
        }
    }
    PresetBundle { trees, content_max_width }
}

pub struct PrimeAgentApp {
    pub themes: Vec<ThemePalette>,
    pub theme_idx: usize,
    pub sessions: Vec<AgentSessionData>,
    pub inspect_state: crate::components::inspect::InspectState,
    pub bundle: PresetBundle,
    pub preset_idx: usize,
    pub focus_agent_idx: usize,
    pub bindings: HashMap<String, usize>,
    pub expanded_blocks: HashSet<String>,
    pub expanded_vars: HashSet<String>,
    pub composer: ComposerState,
    pub model_name: String,
    pub thinking_level: String,
    pub py_mode: bool,
    pub settings_open: bool,
    pub open_dropdown: Option<String>,
    pub leaf_tool_tabs: HashMap<String, usize>,
    pub locked_leaves: HashSet<String>,
    pub zoomed_leaf: Option<String>,
    pub hidden_rail_agents: HashSet<usize>,
    pub sidebar_menu: Option<(String, f32, f32)>,
    pub sidebar_state: crate::components::sidebar::SidebarState,
    pub collapsed_projects: HashSet<String>,
    pub settings: crate::components::settings::SettingsState,
    pub is_maximized: bool,
    pub last_vp_w: f32,
    pub last_vp_h: f32,
    pub attachments: Vec<String>,
    pub attachment_paths: Vec<String>,
    pub available_models: Vec<String>,
    pub sidebar_open: bool,
    pub bridge: Option<std::sync::Arc<crate::bridge_state::BridgeController>>,
    pub bridge_state_label: String,
    pub bridge_connected: bool,
    pub bridge_real_sessions_seeded: bool,
    pub bridge_status_color: u32,
    // Real backend state caches (all keyed by real activeSessionId; never populated with mock data)
    pub vars_by_session: HashMap<String, Vec<VarNodeAlias>>,
    pub vars_dirty_sids: HashSet<String>,
    pub inspect_detail: Option<serde_json::Value>,
    pub leaf_locked_agents: std::collections::HashMap<String, usize>,
    pub undo_close_tree_stack: Vec<crate::state::TileNode>,
    pub session_id_to_index: HashMap<String, usize>,
    pub history_loaded_sids: HashSet<String>,
    pub active_session_id: Option<String>,
    pub pending_focus_sid: Option<String>,
    pub session_refresh_in_flight: bool,
    pub context_window: Option<u64>,
}

pub type VarNodeAlias = crate::mock::VarNode;

impl PrimeAgentApp {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> Self {
        let themes = crate::ThemeRegistry::preset_list(cx);
        let assets = crate::bundled_assets_vec().clone();
        let bundle = load_preset_bundle(&assets);
        let init_preset = std::env::var("PA_PRESET").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(bundle.trees.len().saturating_sub(1));
        let composer_state = ComposerState::new(window, cx);
        let input_handle = composer_state.input.clone();
        cx.subscribe_in(&input_handle, window, |this, _input, event: &gpui_kit::component::input::InputEvent, window, cx| {
            use gpui_kit::component::input::InputEvent;
            if let InputEvent::PressEnter { shift: false, .. } = event {
                let text = _input.read(cx).value().to_string();
                if !text.trim().is_empty() {
                    let connected = this.is_bridge_connected();
                    this.submit_composer_text(&text, window, cx);
                    // Only clear input when prompt was actually accepted by the daemon.
                    if connected {
                        _input.update(cx, |s, cx| {
                            s.set_value("", window, cx);
                        });
                    }
                }
            }
        }).detach();

        let init_theme_idx = resolve_initial_theme_idx(&themes);
        let init_theme = &themes[init_theme_idx];
        let bg = init_theme.bg_base.trim_start_matches('#');
        let r = u32::from_str_radix(bg.get(0..2).unwrap_or("00"), 16).unwrap_or(0);
        let g = u32::from_str_radix(bg.get(2..4).unwrap_or("00"), 16).unwrap_or(0);
        let b = u32::from_str_radix(bg.get(4..6).unwrap_or("00"), 16).unwrap_or(0);
        let luma = 0.2126 * (r as f32) + 0.7152 * (g as f32) + 0.0722 * (b as f32);
        let init_mode = if luma > 140.0 { gpui_kit::component::theme::ThemeMode::Light } else { gpui_kit::component::theme::ThemeMode::Dark };
        gpui_kit::component::theme::Theme::change(init_mode, None, cx);

        let mut app = Self {
            themes,
            theme_idx: init_theme_idx,
            // Pending connection shell: 1 placeholder session with empty conversation, `--%` context, `...` model.
            // No mock blocks, no fake vars, no fabricated metrics.
            sessions: vec![AgentSessionData::new_pending("Connecting...", "")],
            inspect_state: crate::components::inspect::InspectState::new(),
            bundle,
            preset_idx: init_preset,
            focus_agent_idx: 0,
            bindings: HashMap::new(),
            expanded_blocks: HashSet::new(),
            expanded_vars: HashSet::new(),
            composer: composer_state,
            model_name: "...".into(),
            thinking_level: "--".into(),
            py_mode: false,
            settings_open: std::env::var("PA_OPEN_SETTINGS").ok().as_deref() == Some("1"),
            open_dropdown: None,
            leaf_tool_tabs: HashMap::new(),
            locked_leaves: HashSet::new(),
            zoomed_leaf: None,
            hidden_rail_agents: HashSet::new(),
            sidebar_menu: None,
            sidebar_state: crate::components::sidebar::SidebarState::new(),
            collapsed_projects: HashSet::new(),
            settings: crate::components::settings::SettingsState::new(),
            is_maximized: false,
            last_vp_w: 0.0,
            last_vp_h: 0.0,
            attachments: Vec::new(),
            attachment_paths: Vec::new(),
            available_models: Vec::new(),
            sidebar_open: true,
            bridge: None,
            bridge_state_label: "pending connection".into(),
            bridge_connected: false,
            bridge_real_sessions_seeded: false,
            bridge_status_color: 0x94a3b8,
            vars_by_session: HashMap::new(),
            vars_dirty_sids: HashSet::new(),
            inspect_detail: None,
            leaf_locked_agents: std::collections::HashMap::new(),
            undo_close_tree_stack: Vec::new(),
            session_id_to_index: HashMap::new(),
            history_loaded_sids: HashSet::new(),
            active_session_id: None,
            pending_focus_sid: None,
            session_refresh_in_flight: false,
            context_window: None,
        };
        crate::bridge_state::start_for_app(&mut app, cx);
        app
    }

    pub fn is_bridge_connected(&self) -> bool {
        self.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false)
    }

    pub fn session_id_for_agent(&self, idx: usize) -> Option<String> {
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Some(sid) = ctrl.session_id_for(idx) {
                return Some(sid);
            }
        }
        self.session_id_to_index.iter().find(|(_, &i)| i == idx).map(|(sid, _)| sid.clone())
    }

    /// Variables for the session at `idx` (empty slice when unknown/unloaded).
    pub fn vars_for_agent(&self, idx: usize) -> &[crate::mock::VarNode] {
        if let Some(sid) = self.session_id_for_agent(idx) {
            if let Some(vs) = self.vars_by_session.get(&sid) {
                return vs.as_slice();
            }
        }
        self.sessions.get(idx).map(|s| s.vars.as_slice()).unwrap_or(&[])
    }

    pub fn theme(&self) -> &ThemePalette { &self.themes[self.theme_idx % self.themes.len().max(1)] }

    pub fn apply_preset(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        self.preset_idx = idx % self.bundle.trees.len().max(1);
        self.bindings.clear();
        cx.notify();
    }

    pub fn cycle_theme(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.theme_idx = (self.theme_idx + 1) % self.themes.len().max(1);
        self.sync_component_theme_mode(cx);
        cx.notify();
    }

    pub fn sync_component_theme_mode(&self, cx: &mut gpui_kit::Context<Self>) {
        let p = self.theme();
        let bg = p.bg_base.trim_start_matches('#');
        let r = u32::from_str_radix(bg.get(0..2).unwrap_or("00"), 16).unwrap_or(0);
        let g = u32::from_str_radix(bg.get(2..4).unwrap_or("00"), 16).unwrap_or(0);
        let b = u32::from_str_radix(bg.get(4..6).unwrap_or("00"), 16).unwrap_or(0);
        let luma = 0.2126 * (r as f32) + 0.7152 * (g as f32) + 0.0722 * (b as f32);
        let mode = if luma > 140.0 { gpui_kit::component::theme::ThemeMode::Light } else { gpui_kit::component::theme::ThemeMode::Dark };
        gpui_kit::component::theme::Theme::change(mode, None, cx);
    }

    pub fn focus_agent(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if idx >= self.sessions.len() { return; }
        self.focus_agent_idx = idx;
        let s_model = self.sessions[idx].model.clone();
        if s_model != "..." && !s_model.is_empty() {
            self.model_name = s_model;
        }
        // Ensure main conversation leaf binding follows focused session for pane header alignment.
        let main_leaf = first_conversation_leaf(&self.bundle.trees[self.preset_idx]);
        if let Some(leaf) = main_leaf {
            self.bindings.insert(leaf, idx);
        }
        if let Some(sid) = self.session_id_for_agent(idx) {
            self.active_session_id = Some(sid.clone());
            if !self.vars_by_session.contains_key(&sid) {
                if let Some(b) = self.bridge.as_ref() { b.request_inspect_refresh_for(&sid); }
            }
            if !self.history_loaded_sids.contains(&sid) {
                if let Some(b) = self.bridge.as_ref() {
                    b.send_rpc_tracked("session.history", serde_json::json!({ "sessionId": sid }), Some(format!("history:{}", sid)));
                }
            }
        }
        cx.notify();
    }

    pub fn toggle_block(&mut self, key: &str, cx: &mut gpui_kit::Context<Self>) {
        if self.expanded_blocks.contains(key) { self.expanded_blocks.remove(key); }
        else { self.expanded_blocks.insert(key.to_string()); }
        cx.notify();
    }

    pub fn toggle_var(&mut self, path: &str, _name: &str, has_ch: bool, cx: &mut gpui_kit::Context<Self>) {
        if has_ch {
            if self.expanded_vars.contains(path) { self.expanded_vars.remove(path); }
            else { self.expanded_vars.insert(path.to_string()); }
        }
        cx.notify();
    }

    pub fn open_agent_beside(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if idx >= self.sessions.len() { return; }
        let cur = self.focus_agent_idx.min(self.sessions.len() - 1);
        let leaf_a = TileNode::Leaf { id: "beside-a".into(), pane_type: PaneType::Conversation, agent_idx: cur };
        let leaf_b = TileNode::Leaf { id: "beside-b".into(), pane_type: PaneType::Conversation, agent_idx: idx };
        let new_tree = TileNode::Split { horizontal: true, ratio: 0.5, first: Box::new(leaf_a), second: Box::new(leaf_b) };
        if let Some(slot) = self.bundle.trees.get_mut(1) { *slot = new_tree; }
        self.preset_idx = 1.min(self.bundle.trees.len().saturating_sub(1));
        self.bindings.clear();
        self.bindings.insert("beside-a".into(), cur);
        self.bindings.insert("beside-b".into(), idx);
        cx.notify();
    }

    pub fn reply_to_agent(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if idx >= self.sessions.len() || idx == usize::MAX { return; }
        self.focus_agent(idx, cx);
    }

    pub fn submit_composer_text(&mut self, raw: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        let txt = raw.trim().to_string();
        if txt.is_empty() { return; }

        let is_py_slash = txt == "/py" || txt.starts_with("/py ");
        if txt.starts_with('/') && !is_py_slash {
            self.handle_slash_command(&txt, window, cx);
            return;
        }

        // Unconnected: NO local fake execution, NO fabricated CodeCell/UserText results.
        // Keep composer input intact and show a clear status notice.
        if !self.is_bridge_connected() {
            self.bridge_state_label = "Not connected to daemon yet".into();
            self.bridge_status_color = 0x94a3b8;
            cx.notify();
            return;
        }

        let Some(idx) = (if self.sessions.is_empty() { None } else { Some(self.focus_agent_idx.min(self.sessions.len() - 1)) }) else {
            self.bridge_state_label = "Session not ready yet".into();
            cx.notify();
            return;
        };

        if txt.starts_with("/py ") || self.py_mode {
            let code = if txt.starts_with("/py ") { txt[4..].trim_start().to_string() } else { txt.clone() };
            if code.is_empty() { return; }
            let sent = self.bridge.as_ref().and_then(|b| b.submit_python(idx, &code, 60_000));
            if sent.is_some() {
                self.sessions[idx].blocks.push(Block::CodeCell {
                    code: code.clone(),
                    status: "running".into(),
                    duration: "...".into(),
                    stdout: String::new(),
                    result: String::new(),
                    stderr: String::new(),
                    internal_tools: vec![],
                    persistent_vars: extract_code_assigned_vars(&code),
                });
                self.sessions[idx].status = AgentStatus::Running;
                self.py_mode = false;
            } else {
                self.bridge_state_label = "python.exec failed to send".into();
            }
            cx.notify();
            return;
        }

        // Plain prompt: attach image files as base64 images and append non-image paths to prompt text.
        use base64::engine::general_purpose::STANDARD;
        let mut prompt_text = txt.clone();
        let mut images: Vec<serde_json::Value> = Vec::new();
        for p_str in &self.attachment_paths {
            let path = PathBuf::from(p_str);
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            let mime = match ext.as_str() {
                "png" => Some("image/png"),
                "jpg" | "jpeg" => Some("image/jpeg"),
                "gif" => Some("image/gif"),
                "webp" => Some("image/webp"),
                _ => None,
            };
            if let Some(m) = mime {
                if let Ok(bytes) = std::fs::read(&path) {
                    images.push(serde_json::json!({
                        "mimeType": m,
                        "dataBase64": STANDARD.encode(&bytes),
                    }));
                }
            } else {
                prompt_text.push_str(&format!("\n[Attached file: {}]", path.to_string_lossy()));
            }
        }

        let sent = self.bridge.as_ref().map(|b| b.submit_prompt_with_images(idx, &prompt_text, &images)).unwrap_or(false);
        if sent {
            self.sessions[idx].blocks.push(Block::UserText { text: txt, time: now_hm() });
            self.sessions[idx].status = AgentStatus::Running;
            if let Some(sid) = self.session_id_for_agent(idx) {
                self.history_loaded_sids.insert(sid);
            }
            self.attachments.clear();
            self.attachment_paths.clear();
            self.py_mode = false;
        } else {
            self.bridge_state_label = "Failed to send prompt to daemon".into();
        }
        cx.notify();
    }

    pub fn add_attachment_path(&mut self, path: PathBuf, cx: &mut gpui_kit::Context<Self>) {
        let full = path.to_string_lossy().to_string();
        if self.attachment_paths.contains(&full) { return; }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(&full).to_string();
        self.attachments.push(name);
        self.attachment_paths.push(full);
        cx.notify();
    }

    pub fn remove_attachment(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if idx < self.attachment_paths.len() { self.attachment_paths.remove(idx); }
        if idx < self.attachments.len() { self.attachments.remove(idx); }
        cx.notify();
    }

    pub fn request_models_catalog(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if let Some(b) = self.bridge.as_ref() {
            if b.current_state().is_connected() {
                b.send_rpc_tracked("models.list", serde_json::json!({}), Some("models.list".into()));
                cx.notify();
            }
        }
    }

    pub fn select_model(&mut self, model: String, cx: &mut gpui_kit::Context<Self>) {
        let model = model.trim().to_string();
        if model.is_empty() { return; }
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({ "model": model });
        if let Some(sid) = self.session_id_for_agent(self.focus_agent_idx) {
            params["sessionId"] = serde_json::json!(sid);
        }
        b.send_rpc_tracked("model.set", params, Some(format!("model.set:{}", model)));
        self.model_name = model.clone();
        if let Some(s) = self.sessions.get_mut(self.focus_agent_idx) {
            s.model = model;
        }
        cx.notify();
    }

    pub fn set_thinking_level(&mut self, level: String, cx: &mut gpui_kit::Context<Self>) {
        let level = level.trim().to_string();
        if level.is_empty() || level == "--" { return; }
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({ "level": level });
        if let Some(sid) = self.session_id_for_agent(self.focus_agent_idx) {
            params["sessionId"] = serde_json::json!(sid);
        }
        b.send_rpc_tracked("thinking.set", params, Some(format!("thinking.set:{}", level)));
        self.thinking_level = level;
        cx.notify();
    }

    pub fn abort_current(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({});
        if let Some(sid) = self.session_id_for_agent(self.focus_agent_idx) {
            params["sessionId"] = serde_json::json!(sid);
        }
        b.send_rpc("agent.abort", params);
        if let Some(s) = self.sessions.get_mut(self.focus_agent_idx) {
            if s.status == AgentStatus::Running { s.status = AgentStatus::Idle; }
        }
        cx.notify();
    }

    pub fn bind_leaf_agent(&mut self, leaf_id: &str, target_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if target_idx >= self.sessions.len() { return; }
        self.bindings.insert(leaf_id.to_string(), target_idx);
        self.focus_agent_idx = target_idx;
        let m = self.sessions[target_idx].model.clone();
        if m != "..." && !m.is_empty() { self.model_name = m; }
        self.open_dropdown = None;
        cx.notify();
    }

    pub fn open_session_in_main_pane(&mut self, target_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if target_idx >= self.sessions.len() { return; }
        let leaf = first_conversation_leaf(&self.bundle.trees[self.preset_idx]);
        if let Some(leaf_id) = leaf {
            self.bind_leaf_agent(&leaf_id, target_idx, cx);
        } else {
            self.focus_agent(target_idx, cx);
        }
    }

    pub fn handle_sidebar_session_click(&mut self, idx: usize, ctrl: bool, shift: bool, cx: &mut gpui_kit::Context<Self>) {
        if idx >= self.sessions.len() { return; }
        use crate::components::interaction_prefs::{self, SidebarClickAction};
        let action = if ctrl { SidebarClickAction::NewPane } else if shift { SidebarClickAction::MainPane } else { interaction_prefs::sidebar_click_action() };
        match action {
            SidebarClickAction::MainPane => self.open_session_in_main_pane(idx, cx),
            SidebarClickAction::FocusOnly => self.focus_agent(idx, cx),
            SidebarClickAction::NewPane => self.open_agent_beside(idx, cx),
        }
    }

    pub fn toggle_leaf_dropdown(&mut self, leaf_id: &str, cx: &mut gpui_kit::Context<Self>) {
        if self.open_dropdown.as_deref() == Some(leaf_id) { self.open_dropdown = None; }
        else { self.open_dropdown = Some(leaf_id.to_string()); }
        cx.notify();
    }

    pub fn select_tool_tab(&mut self, leaf_id: &str, tab_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        self.leaf_tool_tabs.insert(leaf_id.to_string(), tab_idx);
        cx.notify();
    }

    pub fn toggle_leaf_lock(&mut self, leaf_id: &str, cx: &mut gpui_kit::Context<Self>) {
        if self.locked_leaves.contains(leaf_id) {
            self.locked_leaves.remove(leaf_id);
            self.leaf_locked_agents.remove(leaf_id);
        } else {
            self.locked_leaves.insert(leaf_id.to_string());
            if self.is_tool_leaf_id(leaf_id) {
                let cur_agent = self.focus_agent_idx;
                self.leaf_locked_agents.insert(leaf_id.to_string(), cur_agent);
            }
        }
        cx.notify();
    }

    fn is_tool_leaf_id(&self, leaf_id: &str) -> bool {
        fn find(n: &TileNode, id: &str) -> Option<PaneType> {
            match n {
                TileNode::Leaf { id: lid, pane_type, .. } if lid == id => Some(pane_type.clone()),
                TileNode::Leaf { .. } => None,
                TileNode::Split { first, second, .. } => find(first, id).or_else(|| find(second, id)),
            }
        }
        if let Some(pt) = find(&self.bundle.trees[self.preset_idx], leaf_id) {
            return !matches!(pt, PaneType::Conversation);
        }
        // Tool slots created dynamically or tabbed into a tool view also track via leaf_tool_tabs.
        self.leaf_tool_tabs.contains_key(leaf_id)
    }

    pub fn inspect_target_for_leaf(&self, leaf_id: &str, default_agent: usize) -> usize {
        if self.locked_leaves.contains(leaf_id) {
            if let Some(&locked_idx) = self.leaf_locked_agents.get(leaf_id) {
                if locked_idx < self.sessions.len() { return locked_idx; }
            }
        }
        default_agent
    }

    pub fn zoom_leaf(&mut self, leaf_id: &str, cx: &mut gpui_kit::Context<Self>) {
        if self.zoomed_leaf.as_deref() == Some(leaf_id) { self.zoomed_leaf = None; }
        else { self.zoomed_leaf = Some(leaf_id.to_string()); }
        cx.notify();
    }

    pub fn close_leaf(&mut self, leaf_id: &str, cx: &mut gpui_kit::Context<Self>) {
        if let Some(tree) = self.bundle.trees.get(self.preset_idx) {
            self.undo_close_tree_stack.push(tree.clone());
        }
        Self::remove_leaf_from(&mut self.bundle.trees[self.preset_idx], leaf_id);
        self.locked_leaves.remove(leaf_id);
        self.leaf_locked_agents.remove(leaf_id);
        self.leaf_tool_tabs.remove(leaf_id);
        if self.zoomed_leaf.as_deref() == Some(leaf_id) { self.zoomed_leaf = None; }
        cx.notify();
    }

    pub fn undo_close_leaf(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if let Some(tree) = self.undo_close_tree_stack.pop() {
            if let Some(slot) = self.bundle.trees.get_mut(self.preset_idx) {
                *slot = tree;
            }
            self.zoomed_leaf = None;
        }
        cx.notify();
    }

    fn remove_leaf_from(node: &mut TileNode, target_id: &str) {
        match node {
            TileNode::Split { first, second, .. } => {
                let first_is_target = matches!(&**first, TileNode::Leaf { id, .. } if id == target_id);
                let second_is_target = matches!(&**second, TileNode::Leaf { id, .. } if id == target_id);
                if first_is_target {
                    let replacement = (**second).clone();
                    *node = replacement;
                } else if second_is_target {
                    let replacement = (**first).clone();
                    *node = replacement;
                } else {
                    Self::remove_leaf_from(first, target_id);
                    Self::remove_leaf_from(second, target_id);
                }
            }
            _ => {}
        }
    }

    pub fn create_session_in_project(&mut self, project_root_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        let cwd = self.sessions.get(project_root_idx).map(|s| s.cwd.clone()).unwrap_or_default();
        if cwd.is_empty() {
            if let Some(first_cwd) = self.sessions.iter().map(|s| &s.cwd).find(|c| !c.is_empty()) {
                let _ = first_cwd;
            }
        }
        self.create_real_session(cwd, cx);
    }

    pub fn create_real_session(&mut self, cwd: String, cx: &mut gpui_kit::Context<Self>) {
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let params = if cwd.is_empty() { serde_json::json!({}) } else { serde_json::json!({ "cwd": cwd }) };
        b.send_rpc_tracked("session.new", params, Some("session.new:".into()));
        // Session list refresh happens after the async RPC response arrives.
        cx.notify();
    }

    pub fn fork_session(&mut self, agent_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if agent_idx >= self.sessions.len() { return; }
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({});
        if let Some(sid) = self.session_id_for_agent(agent_idx) {
            params["sessionId"] = serde_json::json!(sid);
        }
        let cwd = self.sessions[agent_idx].cwd.clone();
        if !cwd.is_empty() { params["cwd"] = serde_json::json!(cwd); }
        b.send_rpc_tracked("session.fork", params, Some(format!("session.fork:{}", agent_idx)));
        cx.notify();
    }

    pub fn rename_session(&mut self, agent_idx: usize, new_name: String, cx: &mut gpui_kit::Context<Self>) {
        let trimmed = new_name.trim().to_string();
        if trimmed.is_empty() || agent_idx >= self.sessions.len() { return; }
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({ "name": trimmed });
        if let Some(sid) = self.session_id_for_agent(agent_idx) {
            params["sessionId"] = serde_json::json!(sid);
        }
        b.send_rpc_tracked("session.rename", params, Some(format!("session.rename:{}", agent_idx)));
        if let Some(s) = self.sessions.get_mut(agent_idx) {
            s.name = trimmed;
        }
        cx.notify();
    }

    pub fn rename_agent(&mut self, agent_idx: usize, new_name: String, cx: &mut gpui_kit::Context<Self>) {
        self.rename_session(agent_idx, new_name, cx);
    }

    pub fn hide_agent_from_rail(&mut self, agent_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if agent_idx < self.sessions.len() {
            self.hidden_rail_agents.insert(agent_idx);
        }
        cx.notify();
    }

    pub fn copy_to_clipboard(&self, text: &str, cx: &mut gpui_kit::Context<Self>) {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.to_string()));
    }

    pub fn eval_in_kernel(&mut self, code: &str, cx: &mut gpui_kit::Context<Self>) {
        let trimmed = code.trim();
        if trimmed.is_empty() { return; }
        if let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            let mut params = serde_json::json!({ "expr": trimmed });
            let target_idx = self.inspect_state.target_agent_idx.unwrap_or(self.focus_agent_idx);
            if let Some(sid) = self.session_id_for_agent(target_idx) {
                params["sessionId"] = serde_json::json!(sid);
            }
            b.send_rpc_tracked("inspect.eval", params, Some("inspect.eval".into()));
            self.inspect_state.eval_result = Some("Evaluating in kernel...".into());
        } else {
            self.inspect_state.eval_result = Some("Not connected to daemon yet".into());
        }
        cx.notify();
    }

    pub fn request_inspect_detail<S: AsRef<str>>(&mut self, name: S, cx: &mut gpui_kit::Context<Self>) {
        let target_idx = self.inspect_state.target_agent_idx.unwrap_or(self.focus_agent_idx);
        self.request_inspect_detail_for(target_idx, name, cx);
    }

    pub fn request_inspect_detail_for(&mut self, agent_idx: usize, name: impl AsRef<str>, cx: &mut gpui_kit::Context<Self>) {
        let name = name.as_ref().trim().to_string();
        if name.is_empty() || agent_idx >= self.sessions.len() { return; }
        if let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            let mut params = serde_json::json!({ "name": name });
            if let Some(sid) = self.session_id_for_agent(agent_idx) {
                params["sessionId"] = serde_json::json!(sid.clone());
                b.send_rpc_tracked("inspect.detail", params, Some(format!("inspect.detail.sid:{}:{}", sid, name)));
            } else {
                b.send_rpc_tracked("inspect.detail", params, Some(format!("inspect.detail:{}", name)));
            }
        }
        cx.notify();
    }

    pub fn assign_var(&mut self, name: &str, expr: &str, cx: &mut gpui_kit::Context<Self>) {
        let idx = self.inspect_state.target_agent_idx.unwrap_or(self.focus_agent_idx);
        if let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            b.assign_var_for(idx, name, &format!("{} = {}", name, expr));
            if let Some(sid) = self.session_id_for_agent(idx) {
                self.vars_dirty_sids.insert(sid);
            }
        }
        cx.notify();
    }

    pub fn delete_var(&mut self, name: &str, cx: &mut gpui_kit::Context<Self>) {
        let idx = self.inspect_state.target_agent_idx.unwrap_or(self.focus_agent_idx);
        if let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            b.delete_var_for(idx, name);
            if let Some(sid) = self.session_id_for_agent(idx) {
                self.vars_dirty_sids.insert(sid);
            }
        }
        cx.notify();
    }

    fn push_slash_notice(&mut self, text: impl Into<String>, cx: &mut gpui_kit::Context<Self>) {
        let text = text.into();
        if let Some(s) = self.sessions.get_mut(self.focus_agent_idx) {
            s.blocks.push(Block::AssistantText { text });
        }
        cx.notify();
    }

    fn open_composer_model_dropdown(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.open_dropdown = Some("composer-model".into());
        crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.set(true));
        self.request_models_catalog(cx);
        cx.notify();
    }

    fn handle_slash_command(&mut self, line: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        // Local non-catalog conveniences first.
        let after = line.trim_start_matches('/').trim_start();
        let (raw_cmd, args) = match after.find(char::is_whitespace) {
            Some(i) => (&after[..i], after[i..].trim()),
            None => (after, ""),
        };
        if raw_cmd == "layout" {
            let preset = match args {
                "focus" | "0" => Some(0),
                "command" | "1" => Some(1),
                "debug" | "2" => Some(2),
                _ => None,
            };
            if let Some(p) = preset {
                self.apply_preset(p, cx);
            } else {
                self.push_slash_notice("Usage: /layout focus|command|debug", cx);
            }
            return;
        }

        let action = map_slash_command(line, args);
        match action {
            SlashAction::SendPrompt { text } => {
                if text.trim().is_empty() { return; }
                if !self.is_bridge_connected() {
                    self.bridge_state_label = "Not connected to daemon yet".into();
                    self.bridge_status_color = 0x94a3b8;
                    cx.notify();
                    return;
                }
                let Some(idx) = self.sessions.get(self.focus_agent_idx).map(|_| self.focus_agent_idx.min(self.sessions.len() - 1)) else {
                    self.bridge_state_label = "Session not ready yet".into();
                    cx.notify();
                    return;
                };
                let images: Vec<serde_json::Value> = Vec::new();
                let sent = self.bridge.as_ref().map(|b| b.submit_prompt_with_images(idx, &text, &images)).unwrap_or(false);
                if sent {
                    self.sessions[idx].blocks.push(Block::UserText { text: text.clone(), time: now_hm() });
                    self.sessions[idx].status = AgentStatus::Running;
                    if let Some(sid) = self.session_id_for_agent(idx) {
                        self.history_loaded_sids.insert(sid);
                    }
                    self.py_mode = false;
                } else {
                    self.bridge_state_label = "Failed to send command to daemon".into();
                }
                cx.notify();
            }
            SlashAction::RpcMethod { method, mut params } => {
                if let Some(rest) = method.strip_prefix("daemon.") {
                    if rest.is_empty() { return; }
                    if !self.is_bridge_connected() {
                        self.bridge_state_label = "Not connected to daemon yet".into();
                        self.bridge_status_color = 0x94a3b8;
                        cx.notify();
                        return;
                    }
                    let idx = self.focus_agent_idx.min(self.sessions.len().saturating_sub(1));
                    if let Some(sid) = self.session_id_for_agent(idx).or_else(|| self.active_session_id.clone()) {
                        params["sessionId"] = serde_json::json!(sid.clone());
                        // gui-host daemonRaw injects activeSessionId of primary session if missing; pass the focused session explicitly.
                        params["activeSessionId"] = serde_json::json!(sid);
                    }
                    let tag = format!("slash.exec:{}", method);
                    if let Some(b) = self.bridge.as_ref() {
                        b.send_rpc_tracked(&method, params, Some(tag));
                    }
                    self.bridge_state_label = format!("Running /{}", raw_cmd);
                    cx.notify();
                    return;
                }

                if let Some(gui) = method.strip_prefix("gui.") {
                    let gui_args = params.get("args").and_then(|v| v.as_str()).unwrap_or(args).trim().to_string();
                    match gui {
                        "settings" => {
                            self.settings_open = true;
                            cx.notify();
                        }
                        "model" => {
                            if !gui_args.is_empty() && self.available_models.iter().any(|m| m == &gui_args) {
                                self.select_model(gui_args, cx);
                            } else {
                                self.open_composer_model_dropdown(cx);
                            }
                        }
                        "effort" | "thinking" => {
                            let action_kind = params.get("action").and_then(|v| v.as_str()).unwrap_or("");
                            if action_kind == "invalid_level" {
                                self.push_slash_notice(format!("Invalid thinking level: {}", gui_args), cx);
                            } else if !gui_args.is_empty() {
                                self.set_thinking_level(gui_args, cx);
                            } else {
                                self.push_slash_notice(format!("Current thinking level: {}", self.thinking_level), cx);
                            }
                        }
                        "tree" => {
                            self.apply_preset(1, cx);
                        }
                        "name" => {
                            self.push_slash_notice("Usage: /name <new session name>", cx);
                        }
                        "resume" => {
                            self.open_dropdown = Some("resume".into());
                            cx.notify();
                        }
                        "fork" => {
                            if let Some(idx) = self.sessions.get(self.focus_agent_idx).map(|_| self.focus_agent_idx) {
                                self.fork_session(idx, cx);
                            }
                        }
                        "fullscreen" => {
                            window.toggle_fullscreen();
                        }
                        "copy" => {
                            let last_txt = self.sessions.get(self.focus_agent_idx)
                                .and_then(|s| s.blocks.iter().rev().find_map(|b| match b {
                                    Block::AssistantText { text } if !text.starts_with('[') => Some(text.clone()),
                                    _ => None,
                                }));
                            if let Some(t) = last_txt {
                                self.copy_to_clipboard(&t, cx);
                            }
                        }
                        "quit" => {
                            cx.quit();
                        }
                        _ => {
                            // Unimplemented gui.* surface: do not fake success. Ignore silently.
                            let _ = gui_args;
                        }
                    }
                }
            }
        }
    }

    pub fn request_inspect_refresh_for(&mut self, agent_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            b.send_inspect_list_tracked(agent_idx, self.session_id_for_agent(agent_idx));
        }
        cx.notify();
    }

    pub fn vars_children_for(&self, _agent_idx: usize, _name: &str) -> Vec<VarNode> { Vec::new() }
}

fn now_hm() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let hm = (secs % 86400) / 60;
    format!("{:02}:{:02}", hm / 60, hm % 60)
}

fn first_conversation_leaf(node: &TileNode) -> Option<String> {
    match node {
        TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, PaneType::Conversation) => Some(id.clone()),
        TileNode::Leaf { .. } => None,
        TileNode::Split { first, second, .. } => first_conversation_leaf(first).or_else(|| first_conversation_leaf(second)),
    }
}


/// Extract top-level Python identifiers assigned or defined by a single code cell.
/// Never uses the global inspect namespace; returns only names this cell binds.
pub fn extract_code_assigned_vars(code: &str) -> Vec<String> {
    fn is_ident_start(c: char) -> bool { c.is_ascii_alphabetic() || c == '_' }
    fn is_ident_char(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' }
    fn is_valid_name(s: &str) -> bool {
        if s.is_empty() || s.starts_with('_') { return false; }
        let mut chars = s.chars();
        let Some(first) = chars.next() else { return false; };
        if !is_ident_start(first) || !chars.all(is_ident_char) { return false; }
        !matches!(s,
            "False" | "None" | "True" | "and" | "as" | "assert" | "async" | "await" |
            "break" | "class" | "continue" | "def" | "del" | "elif" | "else" | "except" |
            "finally" | "for" | "from" | "global" | "if" | "import" | "in" | "is" |
            "lambda" | "nonlocal" | "not" | "or" | "pass" | "raise" | "return" |
            "try" | "while" | "with" | "yield")
    }
    fn push_name(out: &mut Vec<String>, raw: &str) {
        let name = raw.trim();
        if is_valid_name(name) && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    fn parse_lhs_targets(lhs: &str, out: &mut Vec<String>) {
        let lhs = lhs.trim();
        for kw in ["global ", "nonlocal "] {
            if let Some(rest) = lhs.strip_prefix(kw) { parse_lhs_targets(rest, out); return; }
        }
        for part in lhs.trim_matches(|c| c == '(' || c == ')').split(',') {
            let p = part.trim().trim_start_matches('*').trim();
            if p.contains('.') || p.contains('[') || p.contains(']') { continue; }
            push_name(out, p);
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut in_triple: Option<String> = None;
    for raw_line in code.lines() {
        let mut line = raw_line.trim_start();
        if let Some(q) = in_triple.clone() {
            if let Some(pos) = line.find(&q) {
                line = line[pos + q.len()..].trim_start();
                in_triple = None;
            } else {
                continue;
            }
        }
        loop {
            let q3: String = if line.starts_with("\"\"\"") { "\"\"\"".into() }
                else if line.starts_with(&String::from(char::from(39)).repeat(3)) { String::from(char::from(39)).repeat(3) } else { String::new() };
            if q3.is_empty() { break; }
            if let Some(end) = line[3..].find(&q3) {
                line = line[3 + end + 3..].trim_start();
                continue;
            } else {
                in_triple = Some(q3);
                line = "";
            }
            break;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with('@') { continue; }

        let mut clean = String::new();
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for c in line.chars() {
            if escaped { escaped = false; clean.push(c); continue; }
            if c == '\\' && quote.is_some() { escaped = true; clean.push(c); continue; }
            if let Some(q) = quote {
                clean.push(c);
                if c == q { quote = None; }
                continue;
            }
            if c == '\x27' || c == '"' { quote = Some(c); clean.push(c); continue; }
            if c == '#' { break; }
            clean.push(c);
        }
        let stmt = clean.trim();
        if stmt.is_empty() { continue; }

        for kw in ["def ", "class "] {
            if let Some(rest) = stmt.strip_prefix(kw) {
                let ident: String = rest.chars().take_while(|c| is_ident_char(*c)).collect();
                push_name(&mut out, &ident);
            }
        }
        if let Some(rest) = stmt.strip_prefix("for ") {
            if let Some(in_pos) = rest.find(" in ") {
                parse_lhs_targets(&rest[..in_pos], &mut out);
            }
        } else if let Some(rest) = stmt.strip_prefix("async for ") {
            if let Some(in_pos) = rest.find(" in ") {
                parse_lhs_targets(&rest[..in_pos], &mut out);
            }
        }
        if let Some(rest) = stmt.strip_prefix("import ") {
            for piece in rest.split(',') {
                let piece = piece.trim();
                if piece.is_empty() { continue; }
                if let Some((_, alias)) = piece.split_once(" as ") {
                    push_name(&mut out, alias);
                } else {
                    let root = piece.split('.').next().unwrap_or(piece);
                    push_name(&mut out, root);
                }
            }
        } else if let Some(idx) = stmt.find(" import ") {
            if stmt[..idx].trim_start().starts_with("from ") {
                let names = stmt[idx + 8..].trim().trim_matches(|c| c == '(' || c == ')');
                for piece in names.split(',') {
                    let piece = piece.trim();
                    if piece == "*" || piece.is_empty() { continue; }
                    if let Some((_, alias)) = piece.split_once(" as ") {
                        push_name(&mut out, alias);
                    } else {
                        push_name(&mut out, piece);
                    }
                }
            }
        }

        let mut b_depth = 0i32;
        let mut q: Option<char> = None;
        let mut esc = false;
        let mut chars = stmt.char_indices().peekable();
        while let Some((idx, c)) = chars.next() {
            if esc { esc = false; continue; }
            if c == '\\' && q.is_some() { esc = true; continue; }
            if let Some(qc) = q {
                if c == qc { q = None; }
                continue;
            }
            if c == '\x27' || c == '"' { q = Some(c); continue; }
            if c == '(' || c == '[' || c == '{' { b_depth += 1; continue; }
            if c == ')' || c == ']' || c == '}' { b_depth -= 1; continue; }
            if b_depth != 0 { continue; }
            let rest = &stmt[idx..];
            if rest.starts_with("==") || rest.starts_with("!=") || rest.starts_with("<=") || rest.starts_with(">=") || rest.starts_with(":=") || rest.starts_with("->") {
                continue;
            }
            if rest.starts_with('=') {
                parse_lhs_targets(&stmt[..idx], &mut out);
                break;
            }
            let two = rest.get(..2).unwrap_or("");
            if matches!(two, "+=" | "-=" | "*=" | "/=" | "%=" | "|=" | "&=" | "^=" | "~=") {
                parse_lhs_targets(&stmt[..idx], &mut out);
                break;
            }
        }
    }
    out
}

fn resolve_initial_theme_idx(themes: &[ThemePalette]) -> usize {
    if themes.is_empty() { return 0; }
    if let Ok(want) = std::env::var("PA_THEME") {
        if let Some(i) = themes.iter().position(|t| t.name == want) { return i; }
    }
    if let Ok(s) = std::fs::read_to_string("assets/theme_pref.json") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
            if let Some(name) = v.get("theme_name").and_then(|x| x.as_str()) {
                if let Some(i) = themes.iter().position(|t| t.name == name) { return i; }
            }
        }
    }
    themes.iter().position(|t| t.name == "Neutral Graphite").unwrap_or(0)
}


#[cfg(test)]
mod group_a_tests {
    use super::extract_code_assigned_vars;

    #[test]
    fn extracts_only_cell_assigned_vars() {
        let vars = extract_code_assigned_vars("x = 1\nmy_df = make_df(a=2)\nif x == 1:\n    pass\n_internal = 3\nobj.attr = 4\ny, z = 1, 2\ncnt += 1");
        assert_eq!(vars, vec!["x", "my_df", "y", "z", "cnt"]);
        let imp = extract_code_assigned_vars("import pandas as pd, os\nfrom math import sqrt as sq");
        assert_eq!(imp, vec!["pd", "os", "sq"]);
    }
}
