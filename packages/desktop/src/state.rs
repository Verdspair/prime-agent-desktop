use gpui_kit::Entity;
use gpui_kit::component::input::TextareaState;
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
pub enum PaneType { Conversation, Inspect, Trace, Graph, Widget }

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
            if let Some(ch) = n.children.as_ref().filter(|c| c.len() >= 2) {
                let horiz = n.direction.as_deref() != Some("column");
                return TileNode::Split {
                    horizontal: horiz,
                    ratio: n.ratio.unwrap_or(0.5),
                    first: Box::new(parse(&ch[0], focus_idx, sessions)),
                    second: Box::new(parse(&ch[1], focus_idx, sessions)),
                };
            }
        }
        {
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

#[derive(Clone, Debug)]
pub struct SessionLoadingState {
    pub agent_idx: usize,
    pub target_label: String,
    pub target_sid: Option<String>,
    pub session_path: Option<String>,
    pub started_at: std::time::Instant,
    pub error: Option<String>,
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
    /// Per-leaf composer drafts, keyed by conversation leaf id, so panes never share draft text.
    pub composer_drafts: std::collections::HashMap<String, String>,
    /// Dedicated TextareaState entities for non-primary conversation leaves (owned here as well as
    /// cached per window by the composer renderer so entities are never shared across windows).
    pub composer_inputs: std::collections::HashMap<String, Entity<TextareaState>>,
    pub composer_draft_leaf: Option<String>,
    pub session_loading: Option<SessionLoadingState>,
    pub composer_target_agent: Option<usize>,
    pub model_name: String,
    pub thinking_level: String,
    pub thinking_level_prev_by_sid: HashMap<String, String>,
    pub model_switch_prev_thinking: HashMap<String, String>,
    pub model_switch_prev_model_and_avail: HashMap<String, (String, Option<Vec<String>>)>,
    pub model_change_pending_by_sid: HashMap<String, std::time::Instant>,
    pub py_mode: bool,
    pub settings_open: bool,
    pub open_dropdown: Option<String>,
    pub leaf_tool_tabs: HashMap<String, usize>,
    pub locked_leaves: HashSet<String>,
    pub zoomed_leaf: Option<String>,
    pub pane_dock: crate::components::pane_dock::PaneDockController,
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
    /// Per-pane attachment file paths, keyed by conversation `leaf_id` so panes do
    /// not share pasted or picked attachments with each other.
    pub leaf_attachments: HashMap<String, Vec<String>>,
    pub available_models: Vec<String>,
    pub sidebar_open: bool,
    pub bridge: Option<std::sync::Arc<crate::bridge_state::BridgeController>>,
    pub bridge_state_label: String,
    pub last_prompt_send_accepted: bool,
    pub bridge_connected: bool,
    pub bridge_real_sessions_seeded: bool,
    pub bridge_status_color: u32,
    // Real backend state caches (all keyed by real activeSessionId; never populated with mock data)
    pub vars_by_session: HashMap<String, Vec<VarNodeAlias>>,
    pub vars_dirty_sids: HashSet<String>,
    /// Monotonic per-session dirty generation counter: incremented whenever a session's vars are marked
    /// dirty so background `inspect.list` completions clear `vars_dirty_sids` iff no newer dirty event
    /// happened while the fetch was in flight.
    pub vars_dirty_gen: HashMap<String, u64>,
    pub vars_dirty_seq: u64,
    pub inspect_detail: Option<serde_json::Value>,
    pub model_change_pending_at: Option<std::time::Instant>,
    pub last_models_catalog_request: Option<std::time::Instant>,
    pub pending_workspaces: crate::workspace_placeholder::PendingWorkspaceList,
    pub leaf_locked_agents: std::collections::HashMap<String, usize>,
    pub undo_close_tree_stack: Vec<crate::state::TileNode>,
    pub session_id_to_index: HashMap<String, usize>,
    pub history_loaded_sids: HashSet<String>,
    pub active_session_id: Option<String>,
    pub pending_focus_sid: Option<String>,
    pub session_refresh_in_flight: bool,
    pub context_window: Option<u64>,
    // Unified GUI command + layout_history + dynamic UI + agent bridge fields
    pub layout_history: Vec<crate::agent_gui::LayoutHistoryEntry>,
    pub gui_idempotency: std::collections::HashMap<String, (serde_json::Value, std::time::Instant)>,
    pub gui_cards: Vec<crate::agent_gui::WidgetCard>,
    pub gui_toasts: Vec<crate::agent_gui::GuiToast>,
    pub gui_ext_dialogs: Vec<crate::agent_gui::PendingExtDialog>,
    pub gui_ext_dialog_deadlines: std::collections::HashMap<String, u64>,
    pub gui_statuses: std::collections::HashMap<String, String>,
    pub gui_pending_open_targets: std::collections::HashMap<String, (String, u64)>,
    pub gui_pending_saved_session_queries: std::collections::HashMap<String, String>,
    pub gui_pending_new_session: std::collections::HashMap<String, u64>,
    pub gui_deferred_session_focus: Vec<(String, String, u64)>,
    pub verbosity: crate::components::verbosity::Verbosity,
    pub context_visible: bool,
    pub session_tree_json: Option<serde_json::Value>,
    pub session_tree_loading: bool,
    pub heartbeat_items: Vec<crate::components::heartbeat_panel::HeartbeatItem>,
    pub heartbeat_jobs: std::collections::HashMap<String, serde_json::Value>,
    pub heartbeat_panel_open: bool,
    pub context_card_data: crate::components::context_card::ContextCardData,
    pub root_focus_handle: gpui_kit::FocusHandle,
}

thread_local! {
    pub static MOUSE_COMPOSER_TARGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}



pub type VarNodeAlias = crate::mock::VarNode;

thread_local! {
    pub static PREBUILT_LEAF_INPUTS: std::cell::RefCell<std::collections::HashMap<String, Entity<TextareaState>>> = std::cell::RefCell::new(std::collections::HashMap::new());
    pub static SPARE_LEAF_INPUTS: std::cell::RefCell<Vec<Entity<TextareaState>>> = const { std::cell::RefCell::new(Vec::new()) };
    pub static PREBUILT_PRIMARY_INPUT: std::cell::RefCell<Option<Entity<TextareaState>>> = const { std::cell::RefCell::new(None) };
}

/// Clear thread-local window-bound input entity caches when the last window closes
/// (required on macOS so clicking the Dock icon to reopen creates fresh window-bound inputs).
pub fn clear_window_input_caches_for_reopen() {
    MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
    PREBUILT_LEAF_INPUTS.with(|m| m.borrow_mut().clear());
    SPARE_LEAF_INPUTS.with(|s| s.borrow_mut().clear());
    PREBUILT_PRIMARY_INPUT.with(|p| *p.borrow_mut() = None);
    crate::components::composer::clear_window_input_caches();
    crate::components::model_selector::clear_window_input_caches();
    crate::components::dynamic_ui::clear_window_input_caches();
    crate::components::trace_panel::clear_window_input_caches();
    crate::components::layout_profiles::clear_window_input_caches();
    crate::components::heartbeat_panel::clear_window_input_caches();
    crate::components::chat_search::clear_window_input_caches();
    crate::components::rich_value::view::clear_window_input_caches();
    crate::components::sidebar::reset_for_reopen();
    crate::ui_orchestrator::clear_window_input_caches();
}

pub fn leaf_input_from_cache(leaf_id: &str) -> Option<Entity<TextareaState>> {
    if let Some(ent) = PREBUILT_LEAF_INPUTS.with(|m| m.borrow().get(leaf_id).cloned()) {
        return Some(ent);
    }
    let primary = PREBUILT_PRIMARY_INPUT.with(|p| p.borrow().clone());
    crate::components::composer::cached_leaf_input(leaf_id).filter(|e| Some(e) != primary.as_ref())
}

fn first_conv_leaf_id_in(n: &crate::state::TileNode) -> Option<String> {
    match n {
        crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => Some(id.clone()),
        crate::state::TileNode::Split { first, second, .. } => first_conv_leaf_id_in(first).or_else(|| first_conv_leaf_id_in(second)),
        _ => None,
    }
}

pub fn prewarm_conversation_leaf_inputs(app: &mut PrimeAgentApp, tree: &crate::state::TileNode, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    let mut leaves: Vec<(String, usize)> = Vec::new();
    fn collect(n: &crate::state::TileNode, out: &mut Vec<(String, usize)>) {
        match n {
            crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, agent_idx } => out.push((id.clone(), *agent_idx)),
            crate::state::TileNode::Split { first, second, .. } => { collect(first, out); collect(second, out); }
            _ => {}
        }
    }
    collect(tree, &mut leaves);
    let wid = crate::components::composer::window_id_of(window);

    // Collect all live conversation leaves across all layout trees to prune closed panes cleanly.
    let mut all_live_leaves: std::collections::HashSet<String> = leaves.iter().map(|(id, _)| id.clone()).collect();
    for t in &app.bundle.trees {
        let mut extra = Vec::new();
        collect(t, &mut extra);
        for (id, _) in extra {
            all_live_leaves.insert(id);
        }
    }

    let primary_id = app.primary_conversation_leaf_id().unwrap_or_default();
    if !primary_id.is_empty() {
        let prev_primary_leaf = crate::components::composer::bound_leaf_id_for_input(&app.composer.input);
        crate::components::composer::set_primary_leaf_hint(Some(primary_id.clone()));

        // If the primary leaf changed (because the old primary pane was closed or reordered),
        // migrate the surviving primary pane's draft into `app.composer.input` and, if the old
        // primary pane is still alive in the layout (reordered), preserve its draft on a dedicated entity.
        if !prev_primary_leaf.is_empty() && prev_primary_leaf != primary_id {
            let old_text = app.composer.input.read(cx).value().to_string();
            let mut promoted_ent = app
                .composer_inputs
                .remove(&primary_id)
                .or_else(|| PREBUILT_LEAF_INPUTS.with(|m| m.borrow_mut().remove(&primary_id)))
                .or_else(|| crate::components::composer::cached_leaf_input(&primary_id))
                .filter(|e| *e != app.composer.input);
            let new_primary_text = if let Some(ref ent) = promoted_ent {
                ent.read(cx).value().to_string()
            } else {
                app.composer_drafts.get(&primary_id).cloned().unwrap_or_default()
            };

            app.composer_drafts.insert(prev_primary_leaf.clone(), old_text.clone());
            // If old primary leaf still exists in `leaves` (pane reordered, not closed), give it its own entity with `old_text`.
            if leaves.iter().any(|(lid, _)| lid == &prev_primary_leaf) {
                let relocated_ent = promoted_ent
                    .take()
                    .unwrap_or_else(|| crate::components::composer::new_leaf_textarea(window, cx));
                relocated_ent.update(cx, |st, c| st.set_value(old_text.clone(), window, c));
                crate::components::composer::bind_leaf_id_to_input(&relocated_ent, &prev_primary_leaf);
                crate::components::composer::subscribe_leaf_input_events_for_window(&relocated_ent, &prev_primary_leaf, window, cx);
                PREBUILT_LEAF_INPUTS.with(|m| { m.borrow_mut().insert(prev_primary_leaf.clone(), relocated_ent.clone()); });
                app.composer_inputs.insert(prev_primary_leaf.clone(), relocated_ent.clone());
                crate::components::composer::register_leaf_input_for_window_id(wid, &prev_primary_leaf, &relocated_ent);
            }

            // Detach promoted leaf from non-primary caches and load its preserved draft into `composer.input`.
            PREBUILT_LEAF_INPUTS.with(|m| { m.borrow_mut().remove(&primary_id); });
            crate::components::composer::detach_non_primary_leaf_cache(&primary_id);
            crate::components::composer::bind_leaf_id_to_input(&app.composer.input, &primary_id);
            if old_text != new_primary_text {
                app.composer.input.update(cx, |st, c| st.set_value(new_primary_text.clone(), window, c));
            }
            app.composer_drafts.insert(primary_id.clone(), new_primary_text);
        } else {
            // Same primary leaf (or initial bind): bind primary input cleanly without clobbering.
            let had_non_primary = app.composer_inputs.remove(&primary_id);
            if let Some(ent) = had_non_primary.filter(|e| *e != app.composer.input) {
                let txt = ent.read(cx).value().to_string();
                let cur_primary = app.composer.input.read(cx).value().to_string();
                if cur_primary.is_empty() && !txt.is_empty() {
                    app.composer.input.update(cx, |st, c| st.set_value(txt.clone(), window, c));
                    app.composer_drafts.insert(primary_id.clone(), txt);
                }
            }
            PREBUILT_LEAF_INPUTS.with(|m| { m.borrow_mut().remove(&primary_id); });
            crate::components::composer::detach_non_primary_leaf_cache(&primary_id);
            crate::components::composer::bind_leaf_id_to_input(&app.composer.input, &primary_id);
        }
    }

    for (_pos, (lid, _aidx)) in leaves.iter().enumerate() {
        // Primary conversation leaf uses `composer.input` (subscribed via cx.subscribe_in in PrimeAgentApp::new).
        if lid.is_empty() || (!primary_id.is_empty() && lid == &primary_id) {
            continue;
        }
        let ent = crate::components::composer::cached_leaf_input(lid)
            .or_else(|| PREBUILT_LEAF_INPUTS.with(|m| m.borrow().get(lid).cloned()))
            .or_else(|| app.composer_inputs.get(lid).cloned())
            .filter(|e| *e != app.composer.input)
            .unwrap_or_else(|| {
                let created = crate::components::composer::new_leaf_textarea(window, cx);
                if let Some(saved_draft) = app.composer_drafts.get(lid).filter(|d| !d.is_empty()).cloned() {
                    created.update(cx, |st, c| st.set_value(saved_draft, window, c));
                }
                created
            });
        crate::components::composer::bind_leaf_id_to_input(&ent, lid);
        crate::components::composer::subscribe_leaf_input_events_for_window(&ent, lid, window, cx);
        PREBUILT_LEAF_INPUTS.with(|m| { m.borrow_mut().insert(lid.clone(), ent.clone()); });
        app.composer_inputs.insert(lid.clone(), ent.clone());
        crate::components::composer::register_leaf_input_for_window_id(wid, lid, &ent);
    }

    // Prune closed split panes so thread-local composer caches cannot leak unboundedly.
    app.composer_inputs.retain(|lid, _| all_live_leaves.contains(lid));
    PREBUILT_LEAF_INPUTS.with(|m| m.borrow_mut().retain(|lid, _| all_live_leaves.contains(lid)));
    crate::components::composer::prune_closed_leaf_caches(&all_live_leaves, &app.composer.input.entity_id());

    // Keep an unclaimed spare pool of 8 entities available for brand-new split leaves created before
    // the next prewarm pass, ensuring each spare is subscribed for immediate Enter handling.
    let claimed_ids: std::collections::HashSet<gpui_kit::EntityId> = PREBUILT_LEAF_INPUTS
        .with(|m| m.borrow().values().map(|e| e.entity_id()).collect());
    SPARE_LEAF_INPUTS.with(|s| {
        s.borrow_mut().retain(|cand| *cand != app.composer.input && !claimed_ids.contains(&cand.entity_id()));
    });
    let cur_spares = SPARE_LEAF_INPUTS.with(|s| s.borrow().len());
    const SPARE_POOL_TARGET: usize = 8;
    if cur_spares < SPARE_POOL_TARGET {
        for _ in cur_spares..SPARE_POOL_TARGET {
            let spare = crate::components::composer::new_leaf_textarea(window, cx);
            crate::components::composer::subscribe_leaf_input_events_for_window(&spare, "", window, cx);
            SPARE_LEAF_INPUTS.with(|s| s.borrow_mut().push(spare));
        }
    }
}

pub fn is_session_lookup_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("session_not_found")
        || lower.contains("not attached")
        || lower.contains("session is not attached")
        || lower.contains("not found on the connected daemon")
        || lower.contains("no active session")
}

pub(crate) fn push_prompt_error_notice(app: &mut PrimeAgentApp, idx: usize, err_text: &str) {
    if let Some(s) = app.sessions.get_mut(idx) {
        let trimmed = err_text.trim();
        let body = if crate::components::error_card::should_collapse_error_details(trimmed) {
            format!("{}

Your draft was restored to the input box.", trimmed)
        } else {
            format!("{} — Your draft was restored to the input box.", trimmed)
        };
        if let Some(block) = crate::components::error_card::error_block_from_notice(
            "error",
            Some("Prompt rejected"),
            &body,
            String::new(),
        ) {
            crate::components::error_card::push_error_card_dedup(&mut s.blocks, block);
        }
    }
}

impl PrimeAgentApp {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> Self {
        let themes = crate::ThemeRegistry::preset_list(cx);
        let assets = crate::bundled_assets_vec().clone();
        let bundle = load_preset_bundle(&assets);
        let init_preset = std::env::var("PA_PRESET").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(bundle.trees.len().saturating_sub(1));
        let composer_state = ComposerState::new(window, cx);
        PREBUILT_PRIMARY_INPUT.with(|p| *p.borrow_mut() = Some(composer_state.input.clone()));
        let input_handle = composer_state.input.clone();
        cx.subscribe_in(&input_handle, window, |this, _input, event: &gpui_kit::component::input::InputEvent, window, cx| {
            use gpui_kit::component::input::InputEvent;
            if let InputEvent::Change = event {
                let leaf_id = this.primary_conversation_leaf_id().unwrap_or_default();
                let text = _input.read(cx).value().to_string();
                if !leaf_id.is_empty() {
                    crate::components::composer_history::note_text_changed(&leaf_id, &text);
                    this.composer_drafts.insert(leaf_id, text);
                }
                return;
            }
            if let InputEvent::PressEnter { shift: false, .. } = event {
                crate::components::composer::submit_leaf_input(this, _input, &this.primary_conversation_leaf_id().unwrap_or_default(), window, cx);
            }
        }).detach();
        crate::components::composer::mark_leaf_input_subscribed(&composer_state.input);
        if let Some(plid) = bundle.trees.get(init_preset).and_then(first_conv_leaf_id_in) {
            crate::components::composer::bind_leaf_id_to_input(&composer_state.input, &plid);
        }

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
            composer_drafts: std::collections::HashMap::new(),
            composer_inputs: HashMap::new(),
            composer_draft_leaf: None,
            session_loading: None,
            composer_target_agent: None,
            model_name: "...".into(),
            thinking_level: "--".into(),
            thinking_level_prev_by_sid: HashMap::new(),
            model_switch_prev_thinking: HashMap::new(),
            model_switch_prev_model_and_avail: HashMap::new(),
            model_change_pending_by_sid: HashMap::new(),
            py_mode: false,
            settings_open: std::env::var("PA_OPEN_SETTINGS").ok().as_deref() == Some("1"),
            open_dropdown: None,
            leaf_tool_tabs: HashMap::new(),
            locked_leaves: HashSet::new(),
            zoomed_leaf: None,
            pane_dock: crate::components::pane_dock::PaneDockController::new(),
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
            leaf_attachments: HashMap::new(),
            available_models: Vec::new(),
            sidebar_open: true,
            bridge: None,
            bridge_state_label: "pending connection".into(),
            last_prompt_send_accepted: false,
            bridge_connected: false,
            bridge_real_sessions_seeded: false,
            bridge_status_color: 0x94a3b8,
            vars_by_session: HashMap::new(),
            vars_dirty_sids: HashSet::new(),
            vars_dirty_gen: HashMap::new(),
            vars_dirty_seq: 0,
            inspect_detail: None,
            model_change_pending_at: None,
            last_models_catalog_request: None,
            pending_workspaces: crate::workspace_placeholder::PendingWorkspaceList::default(),
            leaf_locked_agents: std::collections::HashMap::new(),
            undo_close_tree_stack: Vec::new(),
            session_id_to_index: HashMap::new(),
            history_loaded_sids: HashSet::new(),
            active_session_id: None,
            pending_focus_sid: None,
            session_refresh_in_flight: false,
            context_window: None,
            layout_history: Vec::new(),
            gui_idempotency: std::collections::HashMap::new(),
            gui_cards: Vec::new(),
            gui_toasts: Vec::new(),
            gui_ext_dialogs: Vec::new(),
            gui_ext_dialog_deadlines: std::collections::HashMap::new(),
            gui_statuses: std::collections::HashMap::new(),
            gui_pending_open_targets: std::collections::HashMap::new(),
            gui_pending_saved_session_queries: std::collections::HashMap::new(),
            gui_pending_new_session: std::collections::HashMap::new(),
            gui_deferred_session_focus: Vec::new(),
            verbosity: crate::components::verbosity::Verbosity::default(),
            context_visible: true,
            session_tree_json: None,
            session_tree_loading: false,
            heartbeat_items: Vec::new(),
            heartbeat_jobs: HashMap::new(),
            heartbeat_panel_open: false,
            context_card_data: Default::default(),
            root_focus_handle: cx.focus_handle(),
        };
        SPARE_LEAF_INPUTS.with(|s| {
            let mut b = s.borrow_mut();
            if b.is_empty() {
                for _ in 0..6 {
                    b.push(crate::components::composer::new_leaf_textarea(window, cx));
                }
            }
        });
        crate::bridge_state::start_for_app(&mut app, cx);
        app
    }

    pub fn is_bridge_connected(&self) -> bool {
        self.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false)
    }

    pub fn session_id_for_agent(&self, idx: usize) -> Option<String> {
        // Prefer activeSessionId (present in session_list_cache, registered in ctrl.session_ids, or with `act-` prefix),
        // then first non-path session_id_to_index match, then ctrl mapping.
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Some(sid) = ctrl.active_session_id_for_slot(idx).filter(|s| !s.trim().is_empty()) {
                // Keep historical preference when session_id_to_index already resolves a cached/act key.
                if self.session_id_to_index.get(&sid) == Some(&idx) || !self.session_id_to_index.keys().any(|k| k.starts_with("act-") || k == &sid) {
                    return Some(sid);
                }
            }
        }
        let mut keys: Vec<&String> = self.session_id_to_index.iter()
            .filter(|(_, &i)| i == idx).map(|(sid, _)| sid).collect();
        keys.sort_by_key(|sid| {
            let cached = self.bridge.as_ref().and_then(|c| c.session_list_cache.lock().ok().map(|m| m.contains_key(sid.as_str()))).unwrap_or(false);
            let act_pref = sid.starts_with("act-") || cached;
            let is_path = sid.contains('/') || sid.contains('\\') || sid.ends_with(".jsonl");
            (!act_pref, is_path, (*sid).clone())
        });
        if let Some(k) = keys.first() { return Some((*k).clone()); }
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Some(sid) = ctrl.session_id_for(idx).filter(|s| !s.trim().is_empty()) { return Some(sid); }
        }
        None
    }

    /// All known session-id aliases (activeSessionId, persistent sessionId, sessionFile, map keys)
    /// that belong to the session slot at `idx`, ordered with the preferred activeSessionId first.
    pub(crate) fn session_id_aliases_for(&self, idx: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        fn push_unique(out: &mut Vec<String>, s: &str) -> bool {
            let t = s.trim();
            if !t.is_empty() && !out.iter().any(|x| x.as_str() == t) {
                out.push(t.to_string());
                true
            } else {
                false
            }
        }
        if let Some(sid) = self.session_id_for_agent(idx) {
            push_unique(&mut out, &sid);
        }
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Some(sid) = ctrl.session_id_for(idx) { push_unique(&mut out, &sid); }
            if let Some(sid) = ctrl.active_session_id_for_slot(idx) { push_unique(&mut out, &sid); }
            if let Some(sid) = ctrl.persistent_session_id_for(idx) { push_unique(&mut out, &sid); }
        }
        for (sid, &i) in self.session_id_to_index.iter() {
            if i == idx { push_unique(&mut out, sid); }
        }

        // Multi-hop transitive closure over cache items and alias maps using non-empty tokens only.
        // `push_unique` only sets `changed` when it actually inserts a new non-empty string, so empty
        // alias values can NEVER cause an infinite loop.
        if let Some(ctrl) = self.bridge.as_ref() {
            let slot_active = ctrl.active_session_id_for_slot(idx).or_else(|| ctrl.session_id_for(idx));
            let mut known_active: std::collections::HashSet<String> = std::collections::HashSet::new();
            if let Ok(map) = ctrl.session_ids.lock() {
                for v in map.values() {
                    let t = v.trim();
                    if !t.is_empty() { known_active.insert(t.to_string()); }
                }
            }
            if let Ok(cache) = ctrl.session_list_cache.lock() {
                for k in cache.keys() {
                    let t = k.trim();
                    if !t.is_empty() { known_active.insert(t.to_string()); }
                }
            }
            let blocks_other_active = |token: &str| -> bool {
                !token.is_empty()
                    && known_active.contains(token)
                    && slot_active.as_deref().map(|sa| sa != token).unwrap_or(false)
            };
            let mut changed = true;
            let mut rounds = 0usize;
            while changed && rounds < 32 {
                changed = false;
                rounds += 1;
                if let Ok(cache) = ctrl.session_list_cache.lock() {
                    for (key, item) in cache.iter() {
                        let key_t = key.trim();
                        let asid = item.get("activeSessionId").and_then(serde_json::Value::as_str).unwrap_or("").trim();
                        if blocks_other_active(key_t) || blocks_other_active(asid) {
                            continue;
                        }
                        let psid = item.get("sessionId").and_then(serde_json::Value::as_str).unwrap_or("").trim();
                        let file = item.get("sessionFile").and_then(serde_json::Value::as_str).unwrap_or("").trim();
                        let belongs = (!key_t.is_empty() && out.iter().any(|s| s == key_t))
                            || (!asid.is_empty() && out.iter().any(|s| s == asid))
                            || (!psid.is_empty() && out.iter().any(|s| s == psid))
                            || (!file.is_empty() && out.iter().any(|s| s == file))
                            || self.session_id_to_index.get(key_t) == Some(&idx);
                        if belongs {
                            for token in [key_t, asid, psid, file] {
                                if !blocks_other_active(token) && push_unique(&mut out, token) { changed = true; }
                            }
                        }
                    }
                }
                if let Ok(aliases) = ctrl.session_alias_ids.lock() {
                    for (k, v) in aliases.iter() {
                        let kt = k.trim();
                        let vt = v.as_str().trim();
                        if blocks_other_active(kt) || blocks_other_active(vt) {
                            continue;
                        }
                        let linked = (!kt.is_empty() && out.iter().any(|s| s.as_str() == kt))
                            || (!vt.is_empty() && out.iter().any(|s| s.as_str() == vt));
                        if linked {
                            if push_unique(&mut out, kt) { changed = true; }
                            if push_unique(&mut out, vt) { changed = true; }
                        }
                    }
                }
            }
        }
        out
    }

    /// Variables for the session at `idx` (empty slice when unknown/unloaded).
    /// Looks up `vars_by_session` across every known alias for this slot so results cached under
    /// either `activeSessionId` or persistent `sessionId` (or sessionFile) are found reliably.
    pub fn vars_for_agent(&self, idx: usize) -> &[crate::mock::VarNode] {
        for sid in self.session_id_aliases_for(idx) {
            if let Some(vs) = self.vars_by_session.get(&sid) {
                if !vs.is_empty() {
                    return vs.as_slice();
                }
            }
        }
        self.sessions.get(idx).map(|s| s.vars.as_slice()).unwrap_or(&[])
    }

    pub fn theme(&self) -> &ThemePalette { &self.themes[self.theme_idx % self.themes.len().max(1)] }

    pub fn apply_preset(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        crate::diagnostics::record_breadcrumb("layout", &format!("Apply preset {}", idx));
        if self.open_dropdown.as_deref() == Some("composer-model")
            || crate::components::model_selector::is_model_selector_open()
            || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
        {
            crate::components::composer::close_model_dropdown_state();
            if self.open_dropdown.as_deref() == Some("composer-model") {
                self.open_dropdown = None;
            }
        }
        self.preset_idx = idx % self.bundle.trees.len().max(1);
        self.bindings.clear();
        if !self.sessions.is_empty() {
            let f = self.focus_agent_idx.min(self.sessions.len() - 1);
            fn conv_leaves(n: &crate::state::TileNode, out: &mut Vec<String>) {
                match n {
                    crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => out.push(id.clone()),
                    crate::state::TileNode::Leaf { .. } => {}
                    crate::state::TileNode::Split { first, second, .. } => { conv_leaves(first, out); conv_leaves(second, out); }
                }
            }
            let mut convs = Vec::new();
            if let Some(tree) = self.bundle.trees.get(self.preset_idx) { conv_leaves(tree, &mut convs); }
            if let Some(first) = convs.first() { self.bindings.insert(first.clone(), f); }
            if convs.len() > 1 {
                let child_idx = self.sessions.iter().position(|s| s.parent_idx == Some(f)).unwrap_or(f);
                for extra in convs.iter().skip(1) { self.bindings.insert(extra.clone(), child_idx); }
            }
        }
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
        let prev_idx = self.focus_agent_idx;
        self.focus_agent_idx = idx;
        MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
        self.composer_target_agent = None;
        self.sync_focused_session_mirror_on_switch(prev_idx, idx);
        // Ensure main conversation leaf binding follows focused session for pane header alignment.
        let main_leaf = self.bundle.trees.get(self.preset_idx).and_then(first_conversation_leaf);
        if let Some(leaf) = main_leaf {
            self.bindings.insert(leaf, idx);
        }
        if let Some(sid) = self.session_id_for_agent(idx) {
            self.active_session_id = Some(sid.clone());
            if let Some(b) = self.bridge.as_ref() {
                if let Some(sf) = b.session_file_for_id(&sid) {
                    b.set_last_focused_session_path(Some(sf));
                }
            }
            let is_running = self.sessions[idx].status == AgentStatus::Running;
            if !is_running
                && !self.vars_by_session.contains_key(&sid)
                && !crate::components::inspect::is_inspect_in_flight_for_sid(&sid)
                && !crate::components::inspect::is_inspect_in_backoff(&sid)
            {
                if let Some(b) = self.bridge.as_ref() { b.request_inspect_refresh_for(&sid); }
            }
            if !self.history_loaded_sids.contains(&sid) {
                if let Some(b) = self.bridge.as_ref() {
                    b.send_rpc_tracked("session.history", serde_json::json!({ "sessionId": sid }), Some(format!("history:{}", sid)));
                }
            }
            if self.sessions[idx].available_thinking_levels.is_none() && self.is_bridge_connected() {
                crate::bridge_state::request_state_refresh_for_sid(self, Some(&sid));
            }
        }
        self.sync_focused_context_state(true);
        cx.notify();
    }

    fn sync_focused_context_state(&mut self, request_refresh: bool) {
        self.context_window = self.sessions.get(self.focus_agent_idx).and_then(|s| s.ctx_window);
        self.context_card_data = crate::ui_orchestrator::build_context_card_data_for_app(self);
        if request_refresh {
            if let Some(sid) = self.session_id_for_agent(self.focus_agent_idx) {
                if self.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false) {
                    crate::bridge_state::request_stats_for_sid(self, &sid);
                }
            }
        }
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
        if idx >= self.sessions.len() || self.bundle.trees.is_empty() { return; }
        self.preset_idx = self.preset_idx.min(self.bundle.trees.len() - 1);
        thread_local! {
            static BESIDE_SERIAL: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
            static LAST_BESIDE_LEAF: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        }
        // Anchor on a conversation pane, preferring the focused pane unless it was just created by
        // a consecutive open_agent_beside call (avoids endlessly nesting splits on the new pane).
        let focused = self.focused_leaf_id_real();
        let prev_created = LAST_BESIDE_LEAF.with(|l| l.borrow().clone());
        let target = if prev_created.as_deref() == Some(focused.as_str()) {
            self.primary_conversation_leaf_id().unwrap_or(focused)
        } else {
            focused
        };
        fn all_ids(n: &TileNode, out: &mut Vec<String>) {
            match n {
                TileNode::Leaf { id, .. } => out.push(id.clone()),
                TileNode::Split { first, second, .. } => { all_ids(first, out); all_ids(second, out); }
            }
        }
        let Some(tree) = self.bundle.trees.get(self.preset_idx) else { return; };
        let mut ids = Vec::new();
        all_ids(tree, &mut ids);
        let mut next_leaf_id = String::new();
        for _ in 0..10000 {
            let s = BESIDE_SERIAL.with(|c| { let v = c.get(); c.set(v.wrapping_add(1)); v });
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) as u64;
            let cand = format!("split-beside-{}-{}", nanos % 100000, s);
            if !ids.contains(&cand) { next_leaf_id = cand; break; }
        }
        if let Some(tree_mut) = self.bundle.trees.get_mut(self.preset_idx) {
            if crate::tile_ops::split_leaf_with(tree_mut, &target, true,
                TileNode::Leaf { id: next_leaf_id.clone(), pane_type: PaneType::Conversation, agent_idx: idx }) {
            self.bindings.insert(next_leaf_id.clone(), idx);
                LAST_BESIDE_LEAF.with(|l| *l.borrow_mut() = Some(next_leaf_id));
                crate::components::composer::set_primary_leaf_hint(self.primary_conversation_leaf_id());
                cx.notify();
            }
        }
    }

pub fn reply_to_agent(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if idx >= self.sessions.len() || idx == usize::MAX { return; }
        self.focus_agent(idx, cx);
    }

    pub fn begin_session_loading(&mut self, agent_idx: usize, label: String, sid: Option<String>, session_path: Option<String>) {
        self.session_loading = Some(SessionLoadingState {
            agent_idx, target_label: label, target_sid: sid, session_path,
            started_at: std::time::Instant::now(), error: None,
        });
    }

    pub fn clear_session_loading_for_agent(&mut self, agent_idx: usize) {
        if self.session_loading.as_ref().map(|l| l.agent_idx == agent_idx).unwrap_or(false) {
            self.session_loading = None;
        }
    }

    pub fn tick_session_loading(&mut self) -> bool {
        let mut changed = false;
        if let Some(l) = self.session_loading.as_mut() {
            if l.error.is_none() && l.started_at.elapsed().as_secs() >= 10 {
                l.error = Some("Session wake timed out after 10s. Click to retry or open another session.".into());
                changed = true;
            }
        }
        changed
    }

    /// Resolve canonical activeSessionId for `idx` plus alternate ids (persistent sessionId, aliases).
    pub fn prompt_session_candidates_for(&self, idx: usize) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Ok(map) = ctrl.session_ids.lock() {
                if let Some(s) = map.get(&idx) { all.push(s.clone()); }
            }
        }
        if let Some(sid) = self.session_id_for_agent(idx) {
            if !all.contains(&sid) { all.push(sid); }
        }
        for (sid, i) in &self.session_id_to_index {
            if *i == idx && !all.contains(sid) { all.push(sid.clone()); }
        }
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Ok(cache) = ctrl.session_list_cache.lock() {
                for cand in all.clone() {
                    if let Some(v) = cache.get(&cand) {
                        if let Some(asid) = v.get("activeSessionId").and_then(serde_json::Value::as_str) {
                            if !all.contains(&asid.to_string()) { all.insert(0, asid.to_string()); }
                        }
                        if let Some(psid) = v.get("sessionId").and_then(serde_json::Value::as_str) {
                            if !all.contains(&psid.to_string()) { all.push(psid.to_string()); }
                        }
                    }
                }
                for v in cache.values() {
                    let asid = v.get("activeSessionId").and_then(serde_json::Value::as_str);
                    let psid = v.get("sessionId").and_then(serde_json::Value::as_str);
                    if let (Some(a), Some(p)) = (asid, psid) {
                        if all.iter().any(|x| x == p) {
                            if !all.contains(&a.to_string()) { all.insert(0, a.to_string()); }
                        }
                    }
                }
            }
        }
        // Prefer session_list_cache key (activeSessionId) if it matches one of the candidates.
        if let Some(ctrl) = self.bridge.as_ref() {
            if let Ok(cache) = ctrl.session_list_cache.lock() {
                for cand in all.clone() {
                    if cache.contains_key(&cand) {
                        all.retain(|x| x != &cand);
                        all.insert(0, cand);
                        break;
                    }
                }
            }
        }
        all
    }

    pub fn active_target_agent_idx(&self) -> usize {
        let mouse_target = MOUSE_COMPOSER_TARGET.with(|c| c.get());
        if let Some(t) = mouse_target.filter(|t| *t < self.sessions.len()) {
            return t;
        }
        if let Some(t) = self.composer_target_agent.filter(|t| *t < self.sessions.len()) {
            return t;
        }
        self.focus_agent_idx.min(self.sessions.len().saturating_sub(1))
    }

    pub fn focus_composer_agent_in_window(&mut self, idx: usize, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        MOUSE_COMPOSER_TARGET.with(|c| c.set(Some(idx)));
        self.composer_target_agent = Some(idx);
        if idx < self.sessions.len() && self.focus_agent_idx != idx {
            let prev_idx = self.focus_agent_idx;
            self.focus_agent_idx = idx;
            self.sync_focused_session_mirror_on_switch(prev_idx, idx);
            if let Some(sid) = self.session_id_for_agent(idx) {
                self.active_session_id = Some(sid.clone());
                if self.sessions[idx].available_thinking_levels.is_none() && self.is_bridge_connected() {
                    crate::bridge_state::request_state_refresh_for_sid(self, Some(&sid));
                }
            }
            self.sync_focused_context_state(true);
        }
        // Focus the input entity that actually belongs to a conversation pane showing `idx`,
        // never a shared entity used by another simultaneously rendered pane.
        let mut convs = Vec::new();
        fn find_conv(n: &TileNode, out: &mut Vec<(String, usize)>) {
            match n {
                TileNode::Leaf { id, pane_type, agent_idx } if matches!(pane_type, PaneType::Conversation) => out.push((id.clone(), *agent_idx)),
                TileNode::Split { first, second, .. } => { find_conv(first, out); find_conv(second, out); }
                _ => {}
            }
        }
        if let Some(tree) = self.bundle.trees.get(self.preset_idx) { find_conv(tree, &mut convs); }
        let target_leaf = convs.iter()
            .find(|(id, def_idx)| self.bound_agent(id, *def_idx) == idx)
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| self.active_conversation_leaf_id());
        let entity = self.ensure_composer_input_for_leaf(&target_leaf, window, cx);
        entity.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn sync_composer_draft_for_focus(&mut self, _window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        // Each pane owns a distinct TextareaState entity that holds its own draft. Keep only the
        // primary-leaf hint synced and record primary's current text under its bound leaf id;
        // never overwrite a newly-promoted surviving pane's draft with the closed pane's text.
        let primary_id = self.primary_conversation_leaf_id();
        crate::components::composer::set_primary_leaf_hint(primary_id.clone());
        if let Some(pid) = primary_id {
            let bound = crate::components::composer::bound_leaf_id_for_input(&self.composer.input);
            if bound.is_empty() || bound == pid {
                let val = self.composer.input.read(cx).value().to_string();
                self.composer_drafts.insert(pid, val);
            }
        }
    }

    pub fn active_conversation_leaf_id(&self) -> String {
        fn find_conv(n: &crate::state::TileNode, out: &mut Vec<String>) {
            match n {
                crate::state::TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, crate::state::PaneType::Conversation) => out.push(id.clone()),
                crate::state::TileNode::Split { first, second, .. } => { find_conv(first, out); find_conv(second, out); }
                _ => {}
            }
        }
        let mut convs = Vec::new();
        if let Some(tree) = self.bundle.trees.get(self.preset_idx) {
            find_conv(tree, &mut convs);
        }
        if convs.is_empty() { return String::new(); }
        for lid in &convs {
            if self.bound_agent(lid, self.focus_agent_idx) == self.focus_agent_idx {
                return lid.clone();
            }
        }
        convs[0].clone()
    }

    /// Return the primary conversation leaf id for the current layout tree.
    pub fn primary_conversation_leaf_id(&self) -> Option<String> {
        fn find_first(n: &crate::state::TileNode) -> Option<String> {
            match n {
                crate::state::TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, crate::state::PaneType::Conversation) => Some(id.clone()),
                crate::state::TileNode::Leaf { .. } => None,
                crate::state::TileNode::Split { first, second, .. } => find_first(first).or_else(|| find_first(second)),
            }
        }
        let found = self.bundle.trees.get(self.preset_idx).and_then(find_first);
        crate::components::composer::set_primary_leaf_hint(found.clone());
        found
    }

    pub fn ensure_composer_input_for_leaf(&mut self, leaf_id: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> Entity<TextareaState> {
        if leaf_id.is_empty() || self.primary_conversation_leaf_id().as_deref() == Some(leaf_id) {
            crate::components::composer::set_primary_leaf_hint(self.primary_conversation_leaf_id());
            crate::components::composer::bind_leaf_id_to_input(&self.composer.input, leaf_id);
            return self.composer.input.clone();
        }
        let wid = crate::components::composer::window_id_of(window);
        let existing = self.composer_inputs.get(leaf_id).cloned()
            .or_else(|| PREBUILT_LEAF_INPUTS.with(|m| m.borrow().get(leaf_id).cloned()))
            .or_else(|| crate::components::composer::cached_leaf_input(leaf_id))
            .filter(|e| *e != self.composer.input);
        let input = match existing {
            Some(ent) => ent,
            None => {
                // Claim and remove an unclaimed spare from SPARE_LEAF_INPUTS so prewarm replenishes the pool.
                let claimed_ids: std::collections::HashSet<gpui_kit::EntityId> = PREBUILT_LEAF_INPUTS.with(|m| m.borrow().values().map(|e| e.entity_id()).collect());
                let spare = SPARE_LEAF_INPUTS.with(|s| {
                    let mut s_mut = s.borrow_mut();
                    let pos = s_mut.iter().position(|cand| *cand != self.composer.input && !claimed_ids.contains(&cand.entity_id()));
                    pos.map(|idx| s_mut.remove(idx))
                });
                match spare {
                    Some(sp) => sp,
                    None => crate::components::composer::new_leaf_textarea(window, cx),
                }
            }
        };
        crate::components::composer::bind_leaf_id_to_input(&input, leaf_id);
        crate::components::composer::subscribe_leaf_input_events_for_window(&input, leaf_id, window, cx);
        self.composer_inputs.insert(leaf_id.to_string(), input.clone());
        PREBUILT_LEAF_INPUTS.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), input.clone()); });
        crate::components::composer::register_leaf_input_for_window_id(wid, leaf_id, &input);
        input
    }

    pub fn composer_input_for_leaf(&self, leaf_id: &str) -> Entity<TextareaState> {
        if leaf_id.is_empty() || self.primary_conversation_leaf_id().as_deref() == Some(leaf_id) {
            return self.composer.input.clone();
        }
        if let Some(existing) = self.composer_inputs.get(leaf_id) {
            return existing.clone();
        }
        if let Some(existing) = PREBUILT_LEAF_INPUTS.with(|m| m.borrow().get(leaf_id).cloned()) {
            return existing;
        }
        crate::components::composer::cached_leaf_input(leaf_id)
            .filter(|e| *e != self.composer.input)
            .unwrap_or_else(|| self.composer.input.clone())
    }

    pub fn submit_composer_text_for(&mut self, raw: &str, target_idx: usize, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        let leaf = self.target_leaf_id_for_submission(target_idx, None);
        self.submit_composer_text_for_leaf(raw, &leaf, target_idx, window, cx);
    }

    /// Submit text originating from `leaf_id` (the specific pane composer the user submitted from).
    /// Only this leaf's input entity and draft entry are cleared on acceptance; other panes' drafts
    /// and the primary input (if this was a secondary pane) are never touched.
    pub fn submit_composer_text_for_leaf(&mut self, raw: &str, leaf_id: &str, target_idx: usize, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        let prev_target = self.composer_target_agent;
        let prev_mouse = MOUSE_COMPOSER_TARGET.with(|c| { let v = c.get(); c.set(Some(target_idx)); v });
        let was_model_open = crate::components::model_selector::is_model_selector_open();
        self.composer_target_agent = Some(target_idx);
        self.submit_composer_text_internal(raw, Some((leaf_id.to_string(), target_idx)), window, cx);
        if was_model_open || !crate::components::model_selector::is_model_selector_open() {
            self.composer_target_agent = prev_target;
            MOUSE_COMPOSER_TARGET.with(|c| c.set(prev_mouse));
        }
    }

    fn target_leaf_id_for_submission(&self, target_idx: usize, explicit_leaf: Option<&str>) -> String {
        if let Some(l) = explicit_leaf {
            if !l.is_empty() { return l.to_string(); }
        }
        let primary_id = self.primary_conversation_leaf_id().unwrap_or_default();
        // Prefer a conversation leaf whose current bound agent equals target_idx.
        fn collect(n: &crate::state::TileNode, out: &mut Vec<String>) {
            match n {
                crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => out.push(id.clone()),
                crate::state::TileNode::Split { first, second, .. } => { collect(first, out); collect(second, out); }
                _ => {}
            }
        }
        let mut convs = Vec::new();
        if let Some(t) = self.bundle.trees.get(self.preset_idx) { collect(t, &mut convs); }
        for lid in &convs {
            let def_idx = crate::components::composer::default_agent_for_leaf(&self.bundle.trees.get(self.preset_idx).cloned(), lid).unwrap_or(self.focus_agent_idx);
            if self.bound_agent(lid, def_idx) == target_idx {
                return lid.clone();
            }
        }
        if target_idx == self.focus_agent_idx && !primary_id.is_empty() {
            return primary_id;
        }
        primary_id
    }

    pub fn submit_composer_text(&mut self, raw: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        self.submit_composer_text_internal(raw, None, window, cx);
    }

    fn submit_composer_text_internal(&mut self, raw: &str, origin: Option<(String, usize)>, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        crate::diagnostics::record_breadcrumb("prompt", &format!("Submit text ({} chars): {}", raw.len(), raw.chars().take(60).collect::<String>()));
        let txt = raw.trim().to_string();
        let att_leaf_id = origin.as_ref().map(|(l, _)| l.as_str()).unwrap_or("");
        let leaf_attachment_paths = self.attachments_for_leaf(att_leaf_id);
        if txt.is_empty() && leaf_attachment_paths.is_empty() { return; }

        let is_py_slash = txt == "/py" || txt.starts_with("/py ");
        if txt.starts_with('/') && !is_py_slash {
            let origin_leaf = origin.as_ref().map(|(l, _)| l.as_str()).filter(|l| !l.is_empty());
            self.handle_slash_command(&txt, origin_leaf, window, cx);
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

        let Some(idx) = (if self.sessions.is_empty() { None } else { Some(self.active_target_agent_idx()) }) else {
            self.bridge_state_label = "Session not ready yet".into();
            cx.notify();
            return;
        };

        if txt.starts_with("/py ") || (self.py_mode && !txt.is_empty()) {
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
            crate::components::activity_status::note_local_send(idx);
                self.py_mode = false;
            } else {
                self.bridge_state_label = "python.exec failed to send".into();
            }
            cx.notify();
            return;
        }

        // Plain prompt: separate image attachments (read + base64 offloaded to background executor)
        // from non-image file path references.
        let mut prompt_text = txt.clone();
        let mut image_tasks: Vec<(PathBuf, &'static str)> = Vec::new();
        for p_str in &leaf_attachment_paths {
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
                image_tasks.push((path, m));
            } else {
                if !prompt_text.is_empty() {
                    prompt_text.push('\n');
                }
                prompt_text.push_str(&format!("[Attached file: {}]", path.to_string_lossy()));
            }
        }

        if image_tasks.is_empty() {
            let display_text = if txt.is_empty() { prompt_text.clone() } else { txt };
            let origin_for_send = origin.clone();
            self.send_prompt_tracked_internal(idx, prompt_text, Vec::new(), display_text, origin_for_send, Some(window), cx);
            if self.last_prompt_send_accepted {
                self.clear_attachments_for_leaf(att_leaf_id);
                cx.notify();
            }
            return;
        }

        // Verify bridge + session readiness before offloading image I/O to the background executor.
        let has_client = self.bridge.as_ref().and_then(|b| b.get_client()).is_some();
        let has_candidate = !self.prompt_session_candidates_for(idx).is_empty();
        if !has_client || !has_candidate {
            self.bridge_state_label = if !has_client {
                "Bridge client disconnected: prompt not sent".into()
            } else {
                "Session id not ready: prompt not sent".into()
            };
            self.bridge_status_color = 0xef4444;
            self.last_prompt_send_accepted = false;
            cx.notify();
            return;
        }

        let origin_leaf = origin
            .as_ref()
            .map(|(l, _)| l.clone())
            .unwrap_or_else(|| self.target_leaf_id_for_submission(idx, None));
        let att_leaf_owned = att_leaf_id.to_string();
        let saved_att_paths: Vec<PathBuf> = leaf_attachment_paths.iter().map(PathBuf::from).collect();
        self.clear_composer_draft_for_leaf(&origin_leaf, window, cx);
        self.clear_attachments_for_leaf(&att_leaf_owned);
        self.bridge_state_label = "Encoding attached image(s)...".into();
        self.bridge_status_color = 0x38bdf8;
        self.last_prompt_send_accepted = true;
        cx.notify();

        let txt_owned = txt;
        let origin_for_send = origin;
        cx.spawn(async move |this, async_cx: &mut gpui_kit::AsyncApp| {
            let images: Vec<serde_json::Value> = async_cx
                .background_executor()
                .spawn(async move {
                    use base64::engine::general_purpose::STANDARD;
                    const MAX_ATTACH_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
                    let mut out = Vec::with_capacity(image_tasks.len());
                    for (path, mime) in image_tasks {
                        if let Ok(md) = std::fs::metadata(&path) {
                            if md.len() > MAX_ATTACH_IMAGE_BYTES {
                                continue;
                            }
                        }
                        if let Ok(bytes) = std::fs::read(&path) {
                            if bytes.len() as u64 <= MAX_ATTACH_IMAGE_BYTES {
                                out.push(serde_json::json!({
                                    "mimeType": mime,
                                    "dataBase64": STANDARD.encode(&bytes),
                                }));
                            }
                        }
                    }
                    out
                })
                .await;

            let _ = this.update(async_cx, |app, cx| {
                let mut final_prompt = prompt_text;
                if final_prompt.trim().is_empty() {
                    if !images.is_empty() {
                        final_prompt = if images.len() == 1 {
                            "[Attached image]".to_string()
                        } else {
                            format!("[Attached {} images]", images.len())
                        };
                    } else {
                        for p in saved_att_paths {
                            app.add_attachment_for_leaf(&att_leaf_owned, p, cx);
                        }
                        app.restore_failed_prompt_draft(&origin_leaf, &txt_owned, cx);
                        app.bridge_state_label = "Failed to read attached image(s)".into();
                        app.bridge_status_color = 0xef4444;
                        app.last_prompt_send_accepted = false;
                        cx.notify();
                        return;
                    }
                }
                let display_text = if txt_owned.is_empty() { final_prompt.clone() } else { txt_owned.clone() };
                app.send_prompt_tracked_internal(idx, final_prompt, images, display_text, origin_for_send, None, cx);
                if !app.last_prompt_send_accepted {
                    for p in saved_att_paths {
                        app.add_attachment_for_leaf(&att_leaf_owned, p, cx);
                    }
                    app.restore_failed_prompt_draft(&origin_leaf, &txt_owned, cx);
                }
            });
        })
        .detach();
    }

    pub fn send_prompt_tracked(&mut self, idx: usize, prompt_text: String, images: Vec<serde_json::Value>, raw_text: String, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        self.send_prompt_tracked_internal(idx, prompt_text, images, raw_text, None, Some(window), cx);
    }

    fn send_prompt_tracked_internal(&mut self, idx: usize, prompt_text: String, images: Vec<serde_json::Value>, raw_text: String, origin: Option<(String, usize)>, window: Option<&mut gpui_kit::Window>, cx: &mut gpui_kit::Context<Self>) {
        self.last_prompt_send_accepted = false;
        if !self.is_bridge_connected() {
            self.bridge_state_label = "Not connected to daemon yet".into();
            self.bridge_status_color = 0x94a3b8;
            cx.notify();
            return;
        }
        let Some(b) = self.bridge.clone() else {
            self.bridge_state_label = "Bridge unavailable: prompt not sent".into();
            self.bridge_status_color = 0xef4444;
            cx.notify();
            return;
        };
        let candidates = self.prompt_session_candidates_for(idx);
        let Some(first_sid) = candidates.first().cloned() else {
            self.bridge_state_label = "Session id not ready: prompt not sent".into();
            self.bridge_status_color = 0xef4444;
            cx.notify();
            return;
        };
        // Prompting an agent directly means its session is live for the user: clear any stale wake placeholder.
        self.clear_session_loading_for_agent(idx);
        if idx < self.sessions.len() && self.sessions[idx].status != AgentStatus::Running {
            self.sessions[idx].status = AgentStatus::Running;
        }
        let mode = crate::components::composer::current_delivery_mode();
        let images_for_local_echo = images.clone();
        let build_params = move |sid: &str| {
            let mut params = serde_json::json!({
                "text": prompt_text,
                "sessionId": sid,
                "activeSessionId": sid,
                "streamingBehavior": mode,
                "queueIfBusy": true,
            });
            if !images.is_empty() { params["images"] = serde_json::json!(images); }
            params
        };
        let Some(client) = b.get_client() else {
            self.bridge_state_label = "Bridge client disconnected: prompt not sent".into();
            self.bridge_status_color = 0xef4444;
            cx.notify();
            return;
        };
        for sid in candidates.iter().take(2) {
            self.session_id_to_index.insert(sid.clone(), idx);
        }
        b.register_session_index(idx, &first_sid);
        let _ = client.send_request("session.watch", serde_json::json!({ "sessionId": first_sid }));
        match client.send_request_with_channel("prompt.send", build_params(&first_sid)) {
            Ok((_req_id, rx)) => {
                let block_label = raw_text.clone();
                if let Some(s) = self.sessions.get_mut(idx) {
                    s.blocks.push(Block::UserText { text: block_label.clone(), time: now_hm() });
                    for img_val in &images_for_local_echo {
                        if let Some(path) = img_val.get("path").and_then(|v| v.as_str()) {
                            let dims = img_val.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image/png").to_string();
                            s.blocks.push(Block::ImageCard {
                                path: path.to_string(),
                                caption: "Attached image".to_string(),
                                dimensions: dims,
                            });
                        } else {
                            crate::bridge_state::push_image_values_for_state(&mut s.blocks, std::slice::from_ref(img_val), "Attached image");
                        }
                    }
                    s.status = AgentStatus::Running;
                }
                crate::components::activity_status::note_local_send(idx);
                if let Some(sid) = self.session_id_for_agent(idx) {
                    self.history_loaded_sids.insert(sid);
                }
                let origin_leaf = origin.as_ref().map(|(l, _)| l.clone()).unwrap_or_else(|| self.target_leaf_id_for_submission(idx, None));
                let origin_leaf_async = origin_leaf.clone();
                // Clear ONLY the originating leaf's draft/entity; never touch other panes' drafts.
                if let Some(win) = window {
                    self.clear_composer_draft_for_leaf(&origin_leaf, win, cx);
                }
                self.py_mode = false;
                let mode_label = crate::components::composer::delivery_mode_short_label(mode);
                self.bridge_state_label = format!("Sending ({} mode)...", mode_label);
                self.bridge_status_color = 0x38bdf8;
                self.last_prompt_send_accepted = true;

                let retry_sids: Vec<String> = candidates.into_iter().skip(1).collect();
                let client_c = client.clone();
                cx.spawn(async move |this, async_cx: &mut gpui_kit::AsyncApp| {
                    let mut current_rx = rx;
                    let mut remaining_sids = retry_sids;
                    let mut retries = 0usize;
                    loop {
                        let started = std::time::Instant::now();
                        let outcome = loop {
                            match current_rx.try_recv() {
                                Ok(v) => break Some(v),
                                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                    break Some((false, serde_json::Value::Null, Some("bridge connection closed".into())));
                                }
                                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                            }
                            if started.elapsed() > std::time::Duration::from_secs(45) {
                                break Some((false, serde_json::Value::Null, Some("prompt.send timed out after 45s".into())));
                            }
                            async_cx.background_executor().timer(std::time::Duration::from_millis(20)).await;
                        };
                        let Some((ok, result, err_opt)) = outcome else { break; };
                        let result_err = result.get("error").and_then(|e| e.as_str()).map(|s| s.to_string());
                        let accepted = ok && result_err.is_none() && result.get("accepted").and_then(|v| v.as_bool()).unwrap_or(true);
                        let err_text = err_opt.or(result_err).unwrap_or_else(|| "Prompt rejected by daemon".into());

                        if !accepted && !remaining_sids.is_empty() && is_session_lookup_error(&err_text) {
                            let next_sid = remaining_sids.remove(0);
                            retries += 1;
                            if retries <= 3 {
                                if let Ok((_id, new_rx)) = client_c.send_request_with_channel("prompt.send", build_params(&next_sid)) {
                                    current_rx = new_rx;
                                    continue;
                                }
                            }
                        }

                        let resp_sids: Vec<String> = [result.get("activeSessionId"), result.get("sessionId")].into_iter().flatten()
                            .filter_map(|v| v.as_str().map(|s| s.to_string())).filter(|s| !s.is_empty()).collect();
                        let canonical_resp_sid: Option<String> = result
                            .get("activeSessionId")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .or_else(|| resp_sids.first().cloned());
                        let _ = this.update(async_cx, |app, cx| {
                            for rs in &resp_sids {
                                app.session_id_to_index.insert(rs.clone(), idx);
                            }
                            if let Some(ctrl) = app.bridge.as_ref() {
                                if let Some(ref csid) = canonical_resp_sid {
                                    ctrl.register_session_index(idx, csid);
                                }
                            }
                            if accepted {
                                app.clear_session_loading_for_agent(idx);
                                app.bridge_state_label = format!("Sent ({} mode)", crate::components::composer::delivery_mode_short_label(mode));
                                app.bridge_status_color = 0x22c55e;
                            } else {
                                app.bridge_state_label = format!("Prompt rejected: {}", err_text);
                                app.bridge_status_color = 0xef4444;
                                if let Some(s) = app.sessions.get_mut(idx) {
                                    if let Some(pos) = s.blocks.iter().rposition(|blk| matches!(blk, Block::UserText { text, .. } if text == &block_label)) {
                                        s.blocks.remove(pos);
                                    }
                                    s.status = AgentStatus::Idle;
                                }
                                app.restore_failed_prompt_draft(&origin_leaf_async, &block_label, cx);
                                push_prompt_error_notice(app, idx, &err_text);
                            }
                            cx.notify();
                        });
                        break;
                    }
                })
                .detach();
            }
            Err(e) => {
                self.bridge_state_label = format!("Failed to send prompt to daemon: {}", e);
                self.bridge_status_color = 0xef4444;
                self.last_prompt_send_accepted = false;
            }
        }
        cx.notify();
    }

    fn restore_failed_prompt_draft(&mut self, leaf_id: &str, draft: &str, cx: &mut gpui_kit::Context<Self>) {
        if draft.trim().is_empty() { return; }
        self.composer_drafts.insert(leaf_id.to_string(), draft.to_string());
        let target = self.composer_input_for_leaf(leaf_id);
        let draft_owned = draft.to_string();
        cx.defer(move |app_cx: &mut gpui_kit::App| {
            if let Some(h) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
                let _ = h.update(app_cx, |_root, window, inner_cx| {
                    target.update(inner_cx, |st, c| {
                        st.set_value(draft_owned.clone(), window, c);
                    });
                });
            }
        });
    }

    /// Clear only the composer entity and draft entry belonging to `leaf_id`.
    pub fn clear_composer_draft_for_leaf(&mut self, leaf_id: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        self.composer_drafts.remove(leaf_id);
        let ent = self.composer_input_for_leaf(leaf_id);
        ent.update(cx, |st, c| {
            st.set_value(String::new(), window, c);
        });
    }

    /// Canonical storage key for a leaf's attachment list. The primary conversation
    /// leaf and `submit_composer_text` (origin = None) both map to `primary_leaf_key`.
    fn canonical_attachment_key(&self, leaf_id: &str) -> String {
        if !leaf_id.is_empty() {
            return leaf_id.to_string();
        }
        self.primary_conversation_leaf_id().unwrap_or_default()
    }

    /// Read attachment paths attached to a specific pane leaf (without mutating).
    pub fn attachments_for_leaf(&self, leaf_id: &str) -> Vec<String> {
        let key = self.canonical_attachment_key(leaf_id);
        if let Some(paths) = self.leaf_attachments.get(&key) {
            return paths.clone();
        }
        // Backward compatibility: if nothing is stored per-leaf yet and this is the
        // primary leaf, surface legacy global `attachment_paths`.
        let primary_key = self.primary_conversation_leaf_id().unwrap_or_default();
        if key == primary_key {
            return self.attachment_paths.clone();
        }
        Vec::new()
    }

    /// Add a file/image attachment to `leaf_id` only (deduplicated by full path).
    pub fn add_attachment_for_leaf(&mut self, leaf_id: &str, path: PathBuf, cx: &mut gpui_kit::Context<Self>) {
        let key = self.canonical_attachment_key(leaf_id);
        let primary_key = self.primary_conversation_leaf_id().unwrap_or_default();
        let full = path.to_string_lossy().to_string();
        let is_primary = key == primary_key;
        let legacy_seed: Vec<String> = if is_primary && self.leaf_attachments.get(&key).map(|v| v.is_empty()).unwrap_or(true) {
            self.attachment_paths.clone()
        } else {
            Vec::new()
        };
        {
            let entry = self.leaf_attachments.entry(key.clone()).or_default();
            for ex in legacy_seed {
                if !entry.contains(&ex) { entry.push(ex); }
            }
            if !entry.contains(&full) {
                entry.push(full);
            }
        }
        if is_primary {
            let merged = self.leaf_attachments.get(&key).cloned().unwrap_or_default();
            self.attachment_paths = merged.clone();
            self.attachments = merged.iter().map(|p| {
                PathBuf::from(p).file_name().and_then(|n| n.to_str()).unwrap_or(p).to_string()
            }).collect();
        }
        let snapshot = self.leaf_attachments.get(&key).cloned().unwrap_or_default();
        LEAF_ATTACHMENTS_RENDER_CACHE.with(|m| { m.borrow_mut().insert(key.clone(), snapshot); });
        cx.notify();
    }

    /// Remove attachment at `idx` from `leaf_id` only.
    pub fn remove_attachment_for_leaf(&mut self, leaf_id: &str, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        let key = self.canonical_attachment_key(leaf_id);
        let mut removed = false;
        if let Some(paths) = self.leaf_attachments.get_mut(&key) {
            if idx < paths.len() {
                paths.remove(idx);
                removed = true;
            }
        }
        if !removed {
            let current = self.attachments_for_leaf(leaf_id);
            if idx < current.len() {
                let mut updated = current;
                updated.remove(idx);
                self.leaf_attachments.insert(key.clone(), updated);
            }
        }
        let primary_key = self.primary_conversation_leaf_id().unwrap_or_default();
        if key == primary_key {
            let updated = self.leaf_attachments.get(&key).cloned().unwrap_or_default();
            self.attachment_paths = updated.clone();
            self.attachments = updated.iter().map(|p| {
                PathBuf::from(p).file_name().and_then(|n| n.to_str()).unwrap_or(p).to_string()
            }).collect();
        }
        let snapshot = self.leaf_attachments.get(&key).cloned().unwrap_or_default();
        LEAF_ATTACHMENTS_RENDER_CACHE.with(|m| { m.borrow_mut().insert(key.clone(), snapshot); });
        cx.notify();
    }

    /// Clear attachments belonging to `leaf_id` only, leaving other panes intact.
    pub fn clear_attachments_for_leaf(&mut self, leaf_id: &str) {
        let key = self.canonical_attachment_key(leaf_id);
        self.leaf_attachments.remove(&key);
        // Insert an explicit empty list so primary fallback to legacy globals doesn't
        // resurrect anything.
        self.leaf_attachments.insert(key.clone(), Vec::new());
        let primary_key = self.primary_conversation_leaf_id().unwrap_or_default();
        if key == primary_key {
            self.attachment_paths.clear();
            self.attachments.clear();
        }
        LEAF_ATTACHMENTS_RENDER_CACHE.with(|m| { m.borrow_mut().insert(key, Vec::new()); });
    }

    pub fn add_attachment_path(&mut self, path: PathBuf, cx: &mut gpui_kit::Context<Self>) {
        let leaf = self.primary_conversation_leaf_id().unwrap_or_default();
        self.add_attachment_for_leaf(&leaf, path, cx);
    }

    pub fn remove_attachment(&mut self, idx: usize, cx: &mut gpui_kit::Context<Self>) {
        let leaf = self.primary_conversation_leaf_id().unwrap_or_default();
        self.remove_attachment_for_leaf(&leaf, idx, cx);
    }

    pub fn request_models_catalog(&mut self, cx: &mut gpui_kit::Context<Self>) {
        // Throttle catalog pulls: backend get_model_catalog refreshes provider
        // catalogs and can reorder models. Pulling on every click/focus caused
        // repeated catalog replacement and redraw flicker.
        if let Some(t) = self.last_models_catalog_request {
            if t.elapsed() < std::time::Duration::from_secs(30)
                && !crate::components::model_selector::models_catalog_cache().is_empty()
            {
                return;
            }
        }
        if let Some(b) = self.bridge.as_ref() {
            if b.current_state().is_connected() {
                self.last_models_catalog_request = Some(std::time::Instant::now());
                b.send_rpc_tracked("models.list", serde_json::json!({}), Some("models.list".into()));
                cx.notify();
            }
        }
    }

    pub fn select_model(&mut self, model: String, cx: &mut gpui_kit::Context<Self>) {
        self.select_model_with_provider(model, None, cx);
    }

    /// Keep the focused-session `app.thinking_level` mirror in sync with `self.sessions[self.focus_agent_idx]`.
    pub fn sync_focused_thinking_level(&mut self) {
        if let Some(tl) = self
            .sessions
            .get(self.focus_agent_idx)
            .and_then(|s| s.thinking_level.as_deref())
            .and_then(crate::thinking_levels::normalize_thinking_level_str)
        {
            self.thinking_level = tl;
        }
    }

    /// Sync `app.model_name` and `app.thinking_level` mirrors when focus moves from `prev_idx` to `new_idx`.
    /// When switching to a different session whose `thinking_level` is not yet known (`None`), clears
    /// `self.thinking_level` to `"--"` so the previous pane's level never leaks into the newly focused pane.
    pub fn sync_focused_session_mirror_on_switch(&mut self, prev_idx: usize, new_idx: usize) {
        if let Some(s) = self.sessions.get(new_idx) {
            if s.model != "..." && !s.model.is_empty() {
                self.model_name = s.model.clone();
            }
            if let Some(tl) = s
                .thinking_level
                .as_deref()
                .and_then(crate::thinking_levels::normalize_thinking_level_str)
            {
                self.thinking_level = tl;
            } else if prev_idx != new_idx {
                self.thinking_level = "--".into();
            }
        }
    }

    /// Centralized mutator for a session's thinking level and/or supported level list.
    /// Automatically mirrors into `self.thinking_level` whenever `idx` is the focused session.
    pub fn apply_session_thinking_state(
        &mut self,
        idx: usize,
        level: Option<String>,
        available: Option<Vec<String>>,
    ) {
        let normalized_level = level
            .as_deref()
            .and_then(crate::thinking_levels::normalize_thinking_level_str);
        let normalized_avail = available.and_then(|raw| {
            let norm = crate::thinking_levels::normalize_thinking_levels(&raw);
            (!norm.is_empty()).then_some(norm)
        });
        if let Some(s) = self.sessions.get_mut(idx) {
            if let Some(avail) = normalized_avail { s.available_thinking_levels = Some(avail); }
            if let Some(tl) = normalized_level { s.thinking_level = Some(tl); }
            if idx == self.focus_agent_idx { self.sync_focused_thinking_level(); }
        } else if let Some(tl) = normalized_level {
            self.thinking_level = tl;
        }
    }

    /// Resolved thinking level for a specific session slot.
    /// Only falls back to global `app.thinking_level` for the focused slot (or when `sessions` is empty);
    /// unfocused panes with unknown `thinking_level: None` return `"--"` so they never inherit another pane's level.
    pub fn resolved_thinking_level_for_agent(&self, idx: usize) -> String {
        if let Some(tl) = self
            .sessions
            .get(idx)
            .and_then(|s| s.thinking_level.as_deref())
            .and_then(crate::thinking_levels::normalize_thinking_level_str)
        {
            return tl;
        }
        if self.sessions.is_empty() || idx == self.focus_agent_idx {
            self.thinking_level.clone()
        } else {
            "--".to_string()
        }
    }

    /// Resolve supported thinking levels for `idx` via the priority chain; returns `(levels, is_authoritative)`.
    pub fn resolved_thinking_capabilities_for_agent(&self, idx: usize) -> (Vec<String>, bool) {
        let session = self.sessions.get(idx);
        let session_levels = session.and_then(|s| s.available_thinking_levels.as_deref());
        let catalog_levels = session_levels.is_none().then(|| {
            let model_ref = session
                .map(|s| s.model.as_str())
                .filter(|m| !m.is_empty() && *m != "...")
                .or_else(|| (self.sessions.is_empty() || idx == self.focus_agent_idx).then_some(self.model_name.as_str()))?;
            crate::components::model_selector::supported_thinking_levels_for_model(model_ref)
        }).flatten();
        let current = self.resolved_thinking_level_for_agent(idx);
        crate::thinking_levels::resolve_levels(session_levels, catalog_levels, &current)
    }

    pub fn resolved_thinking_levels_for_agent(&self, idx: usize) -> Vec<String> {
        self.resolved_thinking_capabilities_for_agent(idx).0
    }

    pub(crate) fn thinking_tracking_key(&self, idx: usize, sid: Option<&str>) -> String {
        sid.filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.session_id_for_agent(idx))
            .unwrap_or_else(|| format!("slot:{}", idx))
    }

    pub(crate) fn is_model_change_pending_for(&self, idx: Option<usize>, sid: Option<&str>) -> bool {
        let window = std::time::Duration::from_secs(12);
        if !self.model_change_pending_by_sid.is_empty() {
            if let Some(s) = sid.filter(|s| !s.is_empty()) {
                if self.model_change_pending_by_sid.get(s).map(|t| t.elapsed() < window).unwrap_or(false) {
                    return true;
                }
            }
            if let Some(i) = idx {
                if let Some(s) = self.session_id_for_agent(i) {
                    if self.model_change_pending_by_sid.get(&s).map(|t| t.elapsed() < window).unwrap_or(false) {
                        return true;
                    }
                }
                let slot_key = format!("slot:{}", i);
                if self.model_change_pending_by_sid.get(&slot_key).map(|t| t.elapsed() < window).unwrap_or(false) {
                    return true;
                }
            }
            return false;
        }
        self.model_change_pending_at
            .map(|t| t.elapsed() < window)
            .unwrap_or(false)
    }

    pub(crate) fn mark_model_change_pending(&mut self, key: String) {
        let now = std::time::Instant::now();
        self.model_change_pending_by_sid.insert(key, now);
        self.model_change_pending_at = Some(now);
    }

    pub(crate) fn clear_model_change_pending_for(&mut self, key: Option<&str>) {
        let window = std::time::Duration::from_secs(12);
        if let Some(k) = key.filter(|s| !s.is_empty()) {
            self.model_change_pending_by_sid.remove(k);
        }
        self.model_change_pending_by_sid.retain(|_, t| t.elapsed() < window);
        self.model_change_pending_at = self.model_change_pending_by_sid.values().copied().max();
    }

    pub(crate) fn clear_session_thinking_tracking(&mut self, keys: &[&str]) {
        for &k in keys {
            if k.is_empty() {
                continue;
            }
            self.thinking_level_prev_by_sid.remove(k);
            self.model_switch_prev_thinking.remove(k);
            self.model_switch_prev_model_and_avail.remove(k);
            self.model_change_pending_by_sid.remove(k);
        }
        let window = std::time::Duration::from_secs(12);
        self.model_change_pending_by_sid.retain(|_, t| t.elapsed() < window);
        if self.model_change_pending_by_sid.is_empty() {
            if self.model_change_pending_at.map(|t| t.elapsed() >= window).unwrap_or(false) {
                self.model_change_pending_at = None;
            }
        } else {
            self.model_change_pending_at = self.model_change_pending_by_sid.values().copied().max();
        }
    }

    pub fn select_model_with_provider(&mut self, model: String, provider: Option<String>, cx: &mut gpui_kit::Context<Self>) {
        let model = model.trim().to_string();
        if model.is_empty() { return; }
        let Some(b) = self.bridge.clone().filter(|b| b.current_state().is_connected()) else { return; };
        let canonical = match provider.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(p) if !model.contains('/') => format!("{}/{}", p, model),
            _ => model.clone(),
        };
        let full_lookup = provider
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty() && !canonical.starts_with(&format!("{}/", p)))
            .map(|p| format!("{}/{}", p, canonical));
        let rpc_model = full_lookup.as_deref().unwrap_or(&canonical);

        let at_idx = self.active_target_agent_idx();
        let target_sid = self.session_id_for_agent(at_idx);
        let prev_key = self.thinking_tracking_key(at_idx, target_sid.as_deref());
        let prev_thinking = self.resolved_thinking_level_for_agent(at_idx);
        if let Some(prev) = crate::thinking_levels::normalize_thinking_level_str(&prev_thinking) {
            self.model_switch_prev_thinking.entry(prev_key.clone()).or_insert(prev);
        }
        if let Some(s) = self.sessions.get(at_idx) {
            self.model_switch_prev_model_and_avail
                .entry(prev_key.clone())
                .or_insert_with(|| (s.model.clone(), s.available_thinking_levels.clone()));
        }

        self.mark_model_change_pending(prev_key);
        if let Some(sid) = target_sid.as_ref().filter(|_| at_idx == self.focus_agent_idx) {
            self.active_session_id = Some(sid.clone());
        }
        let mut params = serde_json::json!({ "model": rpc_model });
        if let Some(sid) = target_sid.as_ref() { params["sessionId"] = serde_json::json!(sid); }
        let tag = crate::thinking_levels::format_scoped_rpc_tag("model.set:", target_sid.as_deref(), rpc_model);
        b.send_rpc_tracked("model.set", params, Some(tag));

        if at_idx == self.focus_agent_idx || self.sessions.is_empty() {
            self.model_name = canonical.clone();
        }
        if let Some(s) = self.sessions.get_mut(at_idx) { s.model = canonical.clone(); }

        let supported = full_lookup
            .as_deref()
            .and_then(crate::components::model_selector::supported_thinking_levels_for_model)
            .or_else(|| crate::components::model_selector::supported_thinking_levels_for_model(&canonical));
        if let Some(levels) = supported {
            let clamped = crate::thinking_levels::normalize_thinking_level_str(&prev_thinking)
                .filter(|prev| !levels.iter().any(|l| l.eq_ignore_ascii_case(prev)))
                .map(|prev| crate::thinking_levels::clamp_thinking_level(&prev, &levels));
            self.apply_session_thinking_state(at_idx, clamped, Some(levels));
        } else if let Some(s) = self.sessions.get_mut(at_idx) {
            s.available_thinking_levels = None;
        }
        cx.notify();
    }

    pub fn set_thinking_level_for_agent(&mut self, target_idx: usize, level: String, cx: &mut gpui_kit::Context<Self>) {
        let Some(level) = crate::thinking_levels::normalize_thinking_level_str(&level) else { return; };
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let target_sid = self.session_id_for_agent(target_idx);
        let prev_key = self.thinking_tracking_key(target_idx, target_sid.as_deref());
        if let Some(prev) = crate::thinking_levels::normalize_thinking_level_str(
            &self.resolved_thinking_level_for_agent(target_idx),
        ) {
            self.thinking_level_prev_by_sid.entry(prev_key).or_insert(prev);
        }
        let mut params = serde_json::json!({ "level": level });
        if let Some(sid) = target_sid.as_ref() { params["sessionId"] = serde_json::json!(sid); }
        let tag = crate::thinking_levels::format_scoped_rpc_tag("thinking.set:", target_sid.as_deref(), &level);
        b.send_rpc_tracked("thinking.set", params, Some(tag));
        self.apply_session_thinking_state(target_idx, Some(level), None);
        cx.notify();
    }

    pub fn set_thinking_level(&mut self, level: String, cx: &mut gpui_kit::Context<Self>) {
        let target_idx = self.active_target_agent_idx();
        self.set_thinking_level_for_agent(target_idx, level, cx);
    }

    pub fn cycle_thinking_level_for_agent(&mut self, target_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        let (available, authoritative) = self.resolved_thinking_capabilities_for_agent(target_idx);
        match crate::thinking_levels::pill_display_mode(&available) {
            crate::thinking_levels::ThinkingPillMode::Hidden if authoritative => {
                self.bridge_state_label = crate::thinking_levels::unsupported_notice().to_string();
                cx.notify();
            }
            crate::thinking_levels::ThinkingPillMode::Fixed(lvl) if authoritative => {
                self.bridge_state_label = crate::thinking_levels::fixed_level_notice(lvl);
                cx.notify();
            }
            _ => {
                let current = self.resolved_thinking_level_for_agent(target_idx);
                if let Some(next) = crate::thinking_levels::next_cycled_level(&current, &available) {
                    self.set_thinking_level_for_agent(target_idx, next, cx);
                }
            }
        }
    }

    fn handle_effort_slash_command(
        &mut self,
        raw_arg: &str,
        invalid_syntax: bool,
        origin_leaf: Option<&str>,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let target_idx = origin_leaf
            .and_then(|lid| self.bindings.get(lid).copied())
            .filter(|&i| i < self.sessions.len())
            .unwrap_or_else(|| self.active_target_agent_idx());
        let (available, authoritative) = self.resolved_thinking_capabilities_for_agent(target_idx);
        let current = self.resolved_thinking_level_for_agent(target_idx);
        match crate::thinking_levels::evaluate_effort_slash(raw_arg, invalid_syntax, &current, &available, authoritative) {
            crate::thinking_levels::EffortSlashOutcome::Notice(msg) => self.push_slash_notice_for_agent(target_idx, msg, cx),
            crate::thinking_levels::EffortSlashOutcome::Set(level) => {
                if !self.is_bridge_connected() {
                    self.push_slash_notice_for_agent(
                        target_idx,
                        "/effort requires daemon connection (currently offline).".to_string(),
                        cx,
                    );
                } else {
                    self.set_thinking_level_for_agent(target_idx, level, cx);
                }
            }
        }
    }

    pub fn mark_vars_dirty(&mut self, sid: impl Into<String>) -> u64 {
        let sid = sid.into();
        if sid.trim().is_empty() {
            return self.vars_dirty_seq;
        }
        self.vars_dirty_seq = self.vars_dirty_seq.wrapping_add(1).max(1);
        let gen = self.vars_dirty_seq;
        self.vars_dirty_sids.insert(sid.clone());
        self.vars_dirty_gen.insert(sid, gen);
        gen
    }

    pub fn dirty_gen_for_keys(&self, keys: &[String]) -> u64 {
        keys.iter()
            .filter_map(|k| self.vars_dirty_gen.get(k).copied())
            .max()
            .unwrap_or(0)
    }

    pub fn record_focused_session_path_for_reconnect(&self) {
        let Some(b) = self.bridge.as_ref() else { return; };
        let sid = self
            .session_id_for_agent(self.focus_agent_idx)
            .or_else(|| self.active_session_id.clone());
        if let Some(sid) = sid {
            if let Some(sf) = b.session_file_for_id(&sid) {
                b.set_last_focused_session_path(Some(sf));
            }
        }
    }

    pub fn abort_agent(&mut self, target_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        let idx = target_idx.min(self.sessions.len().saturating_sub(1));
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({});
        let op_tag = if let Some(sid) = self.session_id_for_agent(idx) {
            params["sessionId"] = serde_json::json!(sid);
            format!("agent.abort:{}", sid)
        } else {
            format!("agent.abort:idx:{}", idx)
        };
        if b.send_rpc_tracked("agent.abort", params, Some(op_tag)).is_none() {
            self.gui_toasts.push(crate::agent_gui::GuiToast {
                id: format!("abort-toast-{}", crate::ui_orchestrator::now_ms()),
                message: "Stop failed: bridge write unavailable.".to_string(),
                level: "error".to_string(),
                expires_at: std::time::Instant::now() + std::time::Duration::from_millis(6_000),
            });
            while self.gui_toasts.len() > 5 {
                self.gui_toasts.remove(0);
            }
        }
        // Do NOT optimistically force `AgentStatus::Idle` here: keep the Stop button
        // visible and clickable to retry until the daemon delivers `agent_end` / idle status.
        cx.notify();
    }

    pub fn abort_current(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let at_idx = self.active_target_agent_idx();
        self.abort_agent(at_idx, cx);
    }

    pub fn request_session_history_for(&self, sid: &str) {
        if let Some(b) = self.bridge.as_ref() {
            b.send_rpc_tracked("session.history", serde_json::json!({ "sessionId": sid }), Some(format!("history:{}", sid)));
        }
    }

    pub fn bind_leaf_agent(&mut self, leaf_id: &str, target_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if target_idx >= self.sessions.len() { return; }
        let prev_idx = self.focus_agent_idx;
        self.bindings.insert(leaf_id.to_string(), target_idx);
        self.focus_agent_idx = target_idx;
        MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
        self.composer_target_agent = None;
        self.sync_focused_session_mirror_on_switch(prev_idx, target_idx);
        if self.open_dropdown.as_deref() == Some("composer-model")
            || crate::components::model_selector::is_model_selector_open()
        {
            crate::components::composer::close_model_dropdown_state();
        }
        self.open_dropdown = None;
        if let Some(sid) = self.session_id_for_agent(target_idx) {
            self.active_session_id = Some(sid.clone());
            if let Some(b) = self.bridge.as_ref() {
                if let Some(sf) = b.session_file_for_id(&sid) {
                    b.set_last_focused_session_path(Some(sf));
                }
            }
            if !self.history_loaded_sids.contains(&sid) {
                self.request_session_history_for(&sid);
            }
            if self.sessions[target_idx].available_thinking_levels.is_none() && self.is_bridge_connected() {
                crate::bridge_state::request_state_refresh_for_sid(self, Some(&sid));
            }
        }
        self.sync_focused_context_state(true);
        cx.notify();
    }

    pub fn open_session_in_main_pane(&mut self, target_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if target_idx >= self.sessions.len() { return; }
        let leaf = self.bundle.trees.get(self.preset_idx).and_then(first_conversation_leaf);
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
        if self.open_dropdown.as_deref() == Some(leaf_id) {
            self.open_dropdown = None;
        } else {
            if crate::components::model_selector::is_model_selector_open()
                || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
            {
                crate::components::composer::close_model_dropdown_state();
            }
            self.open_dropdown = Some(leaf_id.to_string());
        }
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
        if let Some(pt) = self.bundle.trees.get(self.preset_idx).and_then(|t| find(t, leaf_id)) {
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
        let Some(tree) = self.bundle.trees.get(self.preset_idx) else {
            return;
        };
        let before_count = crate::tile_ops::all_leaf_ids(tree).len();
        if before_count <= 1 {
            return;
        }
        let prev = tree.clone();
        let Some(tree_mut) = self.bundle.trees.get_mut(self.preset_idx) else {
            return;
        };
        Self::remove_leaf_from(tree_mut, leaf_id);
        if crate::tile_ops::all_leaf_ids(tree_mut).len() == before_count {
            return;
        }
        self.undo_close_tree_stack.push(prev);
        self.locked_leaves.remove(leaf_id);
        self.leaf_locked_agents.remove(leaf_id);
        self.leaf_tool_tabs.remove(leaf_id);
        if self.zoomed_leaf.as_deref() == Some(leaf_id) { self.zoomed_leaf = None; }
        if crate::components::composer::model_dropdown_leaf().as_deref() == Some(leaf_id) {
            crate::components::composer::close_model_dropdown_state();
            if self.open_dropdown.as_deref() == Some("composer-model") {
                self.open_dropdown = None;
            }
        }
        self.prune_orphaned_pane_local_state();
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
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else {
            self.gui_toasts.push(crate::agent_gui::GuiToast {
                id: format!("ws-offline-{}", crate::ui_orchestrator::now_ms()),
                message: "Cannot create session: bridge is not connected".to_string(),
                level: "error".to_string(),
                expires_at: std::time::Instant::now() + std::time::Duration::from_millis(6_000),
            });
            cx.notify();
            return;
        };
        let now_ms = crate::ui_orchestrator::now_ms();
        let known_sids: Vec<String> = (0..self.sessions.len())
            .filter_map(|i| self.session_id_for_agent(i))
            .collect();
        let clean_cwd = if cwd.trim().is_empty() {
            self.sessions
                .get(self.focus_agent_idx)
                .map(|s| s.cwd.clone())
                .unwrap_or_default()
        } else {
            cwd.trim().to_string()
        };
        let (key, created) = self.pending_workspaces.begin(&clean_cwd, now_ms, &known_sids);
        if created {
            let tag = self.pending_workspaces.rpc_tag(&key);
            let params = if clean_cwd.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::json!({ "cwd": clean_cwd })
            };
            let sent = b.send_rpc_tracked("session.new", params, Some(tag));
            if sent.is_none() {
                let fail_tag = self.pending_workspaces.rpc_tag(&key);
                self.pending_workspaces.mark_rpc_result(
                    &fail_tag,
                    false,
                    None,
                    Some("Failed to send session.new RPC to bridge".to_string()),
                    now_ms,
                );
            }
            // Expand the target project group immediately so the row is visible.
            if !clean_cwd.is_empty() {
                let proj_key = crate::workspace_placeholder::sidebar_project_key(&clean_cwd);
                self.collapsed_projects.remove(&proj_key);
            }
        }
        cx.notify();
    }

    pub fn dismiss_pending_workspace(&mut self, key: &str, cx: &mut gpui_kit::Context<Self>) {
        if self.pending_workspaces.dismiss(key) {
            cx.notify();
        }
    }

    pub fn fork_session(&mut self, agent_idx: usize, cx: &mut gpui_kit::Context<Self>) {
        if agent_idx >= self.sessions.len() { return; }
        let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) else { return; };
        let mut params = serde_json::json!({});
        if let Some(sid) = self.session_id_for_agent(agent_idx) {
            params["sessionId"] = serde_json::json!(sid);
            params["activeSessionId"] = serde_json::json!(sid);
            if let Some(sf) = b.session_file_for_id(&sid).filter(|p| !p.trim().is_empty()) {
                params["sessionPath"] = serde_json::json!(sf);
            }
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
            if let Some(sf) = b.session_file_for_id(&sid) {
                params["sessionPath"] = serde_json::json!(sf);
                crate::components::sidebar::update_saved_session_name_optimistic(&sf, &trimmed);
            }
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
                self.mark_vars_dirty(sid);
            }
        }
        cx.notify();
    }

    pub fn delete_var(&mut self, name: &str, cx: &mut gpui_kit::Context<Self>) {
        let idx = self.inspect_state.target_agent_idx.unwrap_or(self.focus_agent_idx);
        if let Some(b) = self.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            b.delete_var_for(idx, name);
            if let Some(sid) = self.session_id_for_agent(idx) {
                self.mark_vars_dirty(sid);
            }
        }
        cx.notify();
    }

    fn push_slash_notice(&mut self, text: impl Into<String>, cx: &mut gpui_kit::Context<Self>) {
        self.push_slash_notice_for_agent(self.focus_agent_idx, text, cx);
    }

    fn push_slash_notice_for_agent(&mut self, target_idx: usize, text: impl Into<String>, cx: &mut gpui_kit::Context<Self>) {
        let text = text.into();
        if let Some(s) = self.sessions.get_mut(target_idx) {
            s.blocks.push(Block::AssistantText { text });
        }
        cx.notify();
    }

    pub(crate) fn open_composer_model_dropdown(&mut self, cx: &mut gpui_kit::Context<Self>) -> bool {
        self.open_composer_model_dropdown_for_leaf(None, cx)
    }

    pub(crate) fn open_composer_model_dropdown_for_leaf(
        &mut self,
        preferred_leaf: Option<&str>,
        cx: &mut gpui_kit::Context<Self>,
    ) -> bool {
        fn find_conv_leaf(n: &TileNode, id: &str) -> Option<usize> {
            match n {
                TileNode::Leaf {
                    id: lid,
                    pane_type: PaneType::Conversation,
                    agent_idx,
                } if lid == id => Some(*agent_idx),
                TileNode::Leaf { .. } => None,
                TileNode::Split { first, second, .. } => {
                    find_conv_leaf(first, id).or_else(|| find_conv_leaf(second, id))
                }
            }
        }
        fn first_conv_leaf_with_agent(n: &TileNode) -> Option<(String, usize)> {
            match n {
                TileNode::Leaf {
                    id,
                    pane_type: PaneType::Conversation,
                    agent_idx,
                } => Some((id.clone(), *agent_idx)),
                TileNode::Leaf { .. } => None,
                TileNode::Split { first, second, .. } => {
                    first_conv_leaf_with_agent(first).or_else(|| first_conv_leaf_with_agent(second))
                }
            }
        }

        let target_leaf: Option<(String, Option<usize>)> =
            if let Some(tree) = self.bundle.trees.get(self.preset_idx) {
                let effective_tree = self
                    .zoomed_leaf
                    .as_deref()
                    .and_then(|zid| crate::components::pane_dock::view::find_leaf_node(tree, zid))
                    .unwrap_or(tree);
                let resolved_focus = crate::layout::resolve_focused_leaf_id(self);
                let focused = self.focused_leaf_id_real();

                if let Some((lid, def_idx)) = preferred_leaf
                    .filter(|l| !l.is_empty())
                    .and_then(|l| find_conv_leaf(effective_tree, l).map(|a| (l.to_string(), a)))
                {
                    Some((lid, Some(def_idx)))
                } else if let Some((lid, def_idx)) = resolved_focus
                    .as_deref()
                    .and_then(|l| find_conv_leaf(effective_tree, l).map(|a| (l.to_string(), a)))
                {
                    Some((lid, Some(def_idx)))
                } else if let Some((lid, def_idx)) = (!focused.is_empty())
                    .then(|| find_conv_leaf(effective_tree, &focused).map(|a| (focused.clone(), a)))
                    .flatten()
                {
                    Some((lid, Some(def_idx)))
                } else {
                    match first_conv_leaf_with_agent(effective_tree) {
                        Some((lid, def_idx)) => Some((lid, Some(def_idx))),
                        // No visible conversation pane (e.g., a tool pane is zoomed):
                        // do not open an unrenderable ghost popover.
                        None => return false,
                    }
                }
            } else {
                crate::components::composer::primary_leaf_hint().map(|lid| (lid, None))
            };

        if let Some((leaf_id, default_agent)) = target_leaf {
            if let Some(def_idx) = default_agent {
                if !self.sessions.is_empty() {
                    let target_agent = self
                        .bound_agent(&leaf_id, def_idx)
                        .min(self.sessions.len() - 1);
                    let prev_idx = self.focus_agent_idx;
                    self.bindings.insert(leaf_id.clone(), target_agent);
                    self.focus_agent_idx = target_agent;
                    MOUSE_COMPOSER_TARGET.with(|c| c.set(Some(target_agent)));
                    self.composer_target_agent = Some(target_agent);
                    self.sync_focused_session_mirror_on_switch(prev_idx, target_agent);
                    if let Some(sid) = self.session_id_for_agent(target_agent) {
                        self.active_session_id = Some(sid);
                    }
                }
            }
            crate::components::composer::open_model_dropdown_for_leaf(&leaf_id);
        } else {
            crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.set(true));
            crate::components::model_selector::set_model_selector_open(true);
        }
        self.open_dropdown = Some("composer-model".into());
        self.request_models_catalog(cx);
        cx.notify();
        true
    }

    fn handle_slash_command(&mut self, line: &str, origin_leaf: Option<&str>, window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) {
        if let Some(first) = line.split_whitespace().next() { crate::diagnostics::record_breadcrumb("slash", &format!("Slash command {}", first)); }
        // Local non-catalog conveniences first.
        let after = line.trim_start_matches('/').trim_start();
        let (raw_cmd, args) = match after.find(char::is_whitespace) {
            Some(i) => (&after[..i], after[i..].trim()),
            None => (after, ""),
        };
        if raw_cmd.eq_ignore_ascii_case("steer") || raw_cmd.eq_ignore_ascii_case("queue") || raw_cmd.eq_ignore_ascii_case("delivery") {
            let mode_now = crate::components::composer::current_delivery_mode();
            let next = match args.trim().to_ascii_lowercase().as_str() {
                "steer" => Some("steer"),
                "queue" | "followup" | "follow_up" => Some("followUp"),
                _ if raw_cmd.eq_ignore_ascii_case("steer") => Some("steer"),
                _ if raw_cmd.eq_ignore_ascii_case("queue") => Some("followUp"),
                _ => None,
            }.unwrap_or_else(|| crate::components::composer::cycle_delivery_mode());
            if crate::components::composer::normalize_delivery_mode(&next).is_some() {
                crate::components::composer::set_delivery_mode(&next);
            }
            let mode_label = crate::components::composer::delivery_mode_short_label(crate::components::composer::current_delivery_mode());
            let desc = if mode_now == crate::components::composer::current_delivery_mode() {
                format!("Delivery mode is already {} ({}).", mode_label, if next == "steer" { "interrupt current turn immediately" } else { "queue after current turn finishes" })
            } else {
                format!("Switched delivery mode to {} ({}).", mode_label, if next == "steer" { "interrupt current turn immediately" } else { "queue after current turn finishes" })
            };
            self.bridge_state_label = format!("Delivery mode: {}", mode_label);
            self.bridge_status_color = 0x38bdf8;
            self.push_slash_notice(desc, cx);
            cx.notify();
            return;
        }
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

        if raw_cmd == "theme" {
            if args.is_empty() {
                self.cycle_theme(cx);
            } else {
                let arg_l = args.to_ascii_lowercase();
                if let Some(idx) = self.themes.iter().position(|t| t.name.to_ascii_lowercase().contains(&arg_l)) {
                    self.theme_idx = idx;
                    self.sync_component_theme_mode(cx);
                    cx.notify();
                } else {
                    self.push_slash_notice(format!("Theme '{}' not found. Run /theme with no args to cycle.", args), cx);
                }
            }
            return;
        }
        if raw_cmd == "agent" || raw_cmd == "agents" {
            if raw_cmd == "agents" && args.is_empty() {
                self.sidebar_open = true;
                cx.notify();
            } else if !args.is_empty() {
                let target = self.sessions.iter().position(|s| s.name.eq_ignore_ascii_case(args))
                    .or_else(|| args.parse::<usize>().ok().filter(|i| *i < self.sessions.len()));
                if let Some(t) = target {
                    let prev_idx = self.focus_agent_idx;
                    self.focus_agent_idx = t;
                    MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
                    self.composer_target_agent = None;
                    self.sync_focused_session_mirror_on_switch(prev_idx, t);
                    self.active_session_id = self.session_id_for_agent(t).or_else(|| self.active_session_id.clone());
                    cx.notify();
                } else {
                    self.push_slash_notice(format!("No agent matching '{}'. Use /agents to list agents.", args), cx);
                }
            } else {
                self.push_slash_notice(format!("Focused agent: {} (index {})", self.sessions.get(self.focus_agent_idx).map(|s| s.name.as_str()).unwrap_or("--"), self.focus_agent_idx), cx);
            }
            return;
        }
        if raw_cmd == "context" || raw_cmd == "usage" {
            crate::components::context_card::set_context_card_open(true);
            cx.refresh_windows();
            cx.notify();
            return;
        }
        if raw_cmd == "hotkeys" {
            self.settings_open = true;
            cx.notify();
            return;
        }

        let is_known_canonical = crate::protocol::resolve_builtin_slash_name(raw_cmd).is_some();
        let local_extras = ["layout", "theme", "agent", "agents", "context", "usage", "hotkeys", "py", "steer", "queue"];
        if !is_known_canonical && !local_extras.contains(&raw_cmd) {
            self.push_slash_notice(
                format!(
                    "Unknown command /{}. Type / or press {} to see available commands.",
                    raw_cmd,
                    crate::platform::fmt_shortcut("Ctrl+Shift+P")
                ),
                cx,
            );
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
                let Some(idx) = self.sessions.get(self.active_target_agent_idx()).map(|_| self.active_target_agent_idx()) else {
                    self.bridge_state_label = "Session not ready yet".into();
                    cx.notify();
                    return;
                };
                let images: Vec<serde_json::Value> = Vec::new();
                self.send_prompt_tracked_internal(idx, text.clone(), images, text, None, Some(window), cx);
            }
            SlashAction::RpcMethod { method, mut params } => {
                if method == "daemon.set_thinking_level" {
                    let level_arg = params
                        .get("level")
                        .and_then(|v| v.as_str())
                        .unwrap_or(args);
                    self.handle_effort_slash_command(level_arg, false, origin_leaf, cx);
                    return;
                }
                if let Some(rest) = method.strip_prefix("daemon.") {
                    if rest.is_empty() { return; }
                    if !self.is_bridge_connected() {
                        self.push_slash_notice(format!("/{} requires daemon connection (currently offline).", raw_cmd), cx);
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
                                let _ = self.open_composer_model_dropdown_for_leaf(origin_leaf, cx);
                            }
                        }
                        "effort" | "thinking" => {
                            let action_kind = params.get("action").and_then(|v| v.as_str()).unwrap_or("");
                            self.handle_effort_slash_command(&gui_args, action_kind == "invalid_level", origin_leaf, cx);
                        }
                        "tree" => {
                            self.apply_preset(1, cx);
                        }
                        "name" => {
                            self.push_slash_notice("Usage: /name <new session name>", cx);
                        }
                        "resume" => {
                            if crate::components::model_selector::is_model_selector_open()
                                || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
                            {
                                crate::components::composer::close_model_dropdown_state();
                            }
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
        // Strictly fetch for the requested slot: never override with `inspect_state.target_agent_idx`,
        // which may be locked to a different pane or stale index after sessions.list reorders slots.
        if agent_idx < self.sessions.len() {
            crate::components::inspect::request_namespace_fetch(self, agent_idx, true);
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
                let _ = chars.next();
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
    for pref_path in crate::platform::ui_pref_read_paths("theme_pref.json") {
        if let Ok(s) = std::fs::read_to_string(&pref_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                if let Some(name) = v.get("theme_name").and_then(|x| x.as_str()) {
                    if let Some(i) = themes.iter().position(|t| t.name == name) { return i; }
                }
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


#[cfg(all(test, feature = "test-support"))]
mod composer_multi_pane_regression_tests {
    use super::*;
    use gpui_kit::component::input::InputEvent;
    use gpui_kit::{App, TestAppContext};

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    struct TestPipeServer {
        client: std::sync::Arc<crate::bridge_client::BridgeClient>,
        received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl TestPipeServer {
        fn start() -> Self {
            let (client, mut conn) = crate::ipc::test_server::TestIpcServer::connect_pair("st");
            let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let rec_c = received.clone();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_c = stop.clone();
            let handle = std::thread::spawn(move || {
                while !stop_c.load(std::sync::atomic::Ordering::SeqCst) {
                    let msgs = conn.try_read_json_lines();
                    if msgs.is_empty() {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    for v in msgs {
                        rec_c.lock().unwrap().push(v.clone());
                        if v.get("method").and_then(|m| m.as_str()) == Some("prompt.send") {
                            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("");
                            let _ = conn.send_response(id, true, serde_json::json!({ "sent": true }), None);
                        }
                    }
                }
            });
            Self { client, received, stop, handle: Some(handle) }
        }

        fn attach(&self, app: &mut PrimeAgentApp) {
            let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());
            ctrl.set_state(crate::bridge_state::BridgeConnectionState::Connected);
            if let Ok(mut slot) = ctrl.client.lock() { *slot = Some(self.client.clone()); }
            app.bridge = Some(ctrl);
            app.bridge_connected = true;
        }

        fn prompt_requests(&self) -> Vec<serde_json::Value> {
            self.received.lock().unwrap().iter().filter(|v| v.get("method").and_then(|m| m.as_str()) == Some("prompt.send")).cloned().collect()
        }
    }

    impl Drop for TestPipeServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            // Server thread polls `stop` every 2ms and exits on its own; no CancelIoEx needed.
            if let Some(h) = self.handle.take() { let _ = h.join(); }
        }
    }

    fn seed_app(app: &mut PrimeAgentApp) {
        let mut s0 = AgentSessionData::new_pending("root", "C:\\work");
        let mut s1 = AgentSessionData::new_pending("child-1", "C:\\work");
        let mut s2 = AgentSessionData::new_pending("child-2", "C:\\work");
        s0.status = AgentStatus::Idle; s1.status = AgentStatus::Idle; s2.status = AgentStatus::Idle;
        app.sessions = vec![s0, s1, s2];
        app.focus_agent_idx = 0;
        app.session_id_to_index.insert("sid-root".into(), 0);
        app.session_id_to_index.insert("sid-c1".into(), 1);
        app.session_id_to_index.insert("sid-c2".into(), 2);
        if let Some(b) = &app.bridge {
            b.register_session_index(0, "sid-root");
            b.register_session_index(1, "sid-c1");
            b.register_session_index(2, "sid-c2");
        }
        app.preset_idx = 0;
        app.bundle.trees[0] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf { id: "reg-leaf-a".into(), pane_type: PaneType::Conversation, agent_idx: 0 }),
            second: Box::new(TileNode::Leaf { id: "reg-leaf-b".into(), pane_type: PaneType::Conversation, agent_idx: 1 }),
        };
        app.bindings.insert("reg-leaf-a".into(), 0);
        app.bindings.insert("reg-leaf-b".into(), 1);
    }

    #[gpui_kit::test]
    fn clearing_one_leaf_draft_preserves_all_other_leaf_drafts(cx: &mut TestAppContext) {
        setup(cx);
        let server = TestPipeServer::start();
        let (app_ent, cx) = cx.add_window_view(|window, cx| {
            let mut a = PrimeAgentApp::new(window, cx);
            a.bridge = None;
            a
        });
        cx.update(|w, app_cx| {
            app_ent.update(app_cx, |a, cx| {
                a.bridge = None;
                seed_app(a);
                server.attach(a);
                let eb = a.ensure_composer_input_for_leaf("reg-leaf-b", w, cx);
                let ea = a.ensure_composer_input_for_leaf("reg-leaf-a", w, cx);
                assert_eq!(ea, a.composer.input, "reg-leaf-a is primary and uses main input");
                a.composer.input.update(cx, |s, c| s.set_value("draft in primary A", w, c));
                eb.update(cx, |s, c| s.set_value("draft in pane B", w, c));
                a.composer_drafts.insert("reg-leaf-a".into(), "draft in primary A".into());
                a.composer_drafts.insert("reg-leaf-b".into(), "draft in pane B".into());

                // Focus sync must NOT overwrite leaf B's draft with primary's text.
                a.sync_composer_draft_for_focus(w, cx);
                assert_eq!(a.composer_drafts.get("reg-leaf-b").map(String::as_str), Some("draft in pane B"));

                // Clear ONLY B (helper level).
                a.clear_composer_draft_for_leaf("reg-leaf-b", w, cx);
                assert_eq!(eb.read(cx).value().to_string(), "");
                assert_eq!(a.composer.input.read(cx).value().to_string(), "draft in primary A");
            });
        });

        // Full submit via submit_composer_text_for_leaf on B must also leave A's draft intact.
        cx.update(|w, app_cx| {
            app_ent.update(app_cx, |a, cx| {
                let eb = a.composer_input_for_leaf("reg-leaf-b");
                eb.update(cx, |s, c| s.set_value("hello from pane B", w, c));
                a.submit_composer_text_for_leaf("hello from pane B", "reg-leaf-b", 1, w, cx);
                assert!(a.last_prompt_send_accepted, "prompt.send accepted for pane B");
                assert_eq!(a.composer.input.read(cx).value().to_string(), "draft in primary A", "pane A draft survived pane B send");
                assert_eq!(eb.read(cx).value().to_string(), "", "pane B input cleared on accepted send");
            });
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        let reqs = server.prompt_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["params"]["sessionId"].as_str(), Some("sid-c1"));
        assert_eq!(reqs[0]["params"]["text"].as_str(), Some("hello from pane B"));
    }

    #[gpui_kit::test]
    fn leaf_input_subscription_is_idempotent_and_press_enter_uses_live_binding(cx: &mut TestAppContext) {
        setup(cx);
        let server = TestPipeServer::start();
        let (app_ent, cx) = cx.add_window_view(|window, cx| {
            let mut a = PrimeAgentApp::new(window, cx);
            a.bridge = None;
            a
        });
        cx.update(|w, app_cx| {
            app_ent.update(app_cx, |a, _cx| {
                let _ = w;
                seed_app(a);
                server.attach(a);
            });
        });
        // Prewarm twice during render-like passes; must not double-subscribe.
        for _ in 0..3 {
            cx.update(|w, app_cx| {
                app_ent.update(app_cx, |a, cx| {
                    let tree = a.bundle.trees[0].clone();
                    prewarm_conversation_leaf_inputs(a, &tree, w, cx);
                });
            });
            cx.run_until_parked();
        }
        cx.update(|w, app_cx| {
            app_ent.update(app_cx, |a, cx| {
                let tree = a.bundle.trees[0].clone();
                prewarm_conversation_leaf_inputs(a, &tree, w, cx);
                let ent = a.composer_input_for_leaf("reg-leaf-b");
                assert_ne!(ent, a.composer.input);
                assert!(crate::components::composer::is_leaf_input_subscribed(&ent));
                // Re-subscribe explicitly several times: dedup by EntityId must hold.
                for _ in 0..4 {
                    crate::components::composer::subscribe_leaf_input_events_for_window(&ent, "reg-leaf-b", w, cx);
                }
                // Rebind reg-leaf-b to agent 2 AFTER subscription; Enter must route to live binding (agent 2 / sid-c2).
                a.bindings.insert("reg-leaf-b".into(), 2);
                ent.update(cx, |s, c| s.set_value("route to live bound child 2", w, c));
                ent.update(cx, |_s, c| c.emit(InputEvent::PressEnter { secondary: false, shift: false }));
            });
        });
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(40));
        cx.run_until_parked();
        let reqs = server.prompt_requests();
        assert_eq!(reqs.len(), 1, "exactly one prompt.send emitted per Enter despite multiple subscribe calls, got {}", reqs.len());
        assert_eq!(reqs[0]["params"]["sessionId"].as_str(), Some("sid-c2"), "prompt went to live bound agent, not prewarm-time agent_idx");
        assert_eq!(reqs[0]["params"]["text"].as_str(), Some("route to live bound child 2"));
    }
}


#[cfg(test)]
mod leaf_attachment_tests {
    #[cfg(feature = "test-support")]
    #[gpui_kit::test]
    fn attachments_are_isolated_per_leaf_and_cleared_per_leaf(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|window, cx| super::PrimeAgentApp::new(window, cx));
        cx.update(|_w, app_cx| {
            app_ent.update(app_cx, |app, cx| {
                let dir = std::env::temp_dir();
                let a1 = dir.join("leaf-a-1.png");
                let a2 = dir.join("leaf-a-2.txt");
                let b1 = dir.join("leaf-b-1.png");
                app.add_attachment_for_leaf("leaf-a", a1.clone(), cx);
                app.add_attachment_for_leaf("leaf-a", a2.clone(), cx);
                app.add_attachment_for_leaf("leaf-a", a1.clone(), cx); // dedup
                assert_eq!(app.attachments_for_leaf("leaf-a").len(), 2);
                assert!(app.attachments_for_leaf("leaf-b").is_empty());

                app.add_attachment_for_leaf("leaf-b", b1.clone(), cx);
                assert_eq!(app.attachments_for_leaf("leaf-b"), vec![b1.to_string_lossy().to_string()]);
                assert_eq!(app.attachments_for_leaf("leaf-a").len(), 2);

                // Remove one from leaf-a; leaf-b untouched.
                app.remove_attachment_for_leaf("leaf-a", 0, cx);
                assert_eq!(app.attachments_for_leaf("leaf-a"), vec![a2.to_string_lossy().to_string()]);
                assert_eq!(app.attachments_for_leaf("leaf-b").len(), 1);

                // Clear leaf-a; leaf-b still intact.
                app.clear_attachments_for_leaf("leaf-a");
                assert!(app.attachments_for_leaf("leaf-a").is_empty());
                assert_eq!(app.attachments_for_leaf("leaf-b").len(), 1);
            });
        });
    }
}


thread_local! {
    static LEAF_ATTACHMENTS_RENDER_CACHE: std::cell::RefCell<HashMap<String, Vec<String>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Render-safe snapshot of a leaf's attachment paths (no entity borrow needed).
pub fn render_cached_attachments_for_leaf(leaf_id: &str) -> Vec<String> {
    LEAF_ATTACHMENTS_RENDER_CACHE.with(|m| {
        let m = m.borrow();
        m.get(leaf_id).cloned().unwrap_or_default()
    })
}


#[cfg(all(test, feature = "test-support"))]
mod inspect_vars_state_tests {
    use super::*;

    fn make_node(name: &str) -> VarNode {
        VarNode {
            name: name.to_string(),
            type_name: "int".to_string(),
            preview: "42".to_string(),
            children: Vec::new(),
            size_hint: String::new(),
            dirty_kind: None,
        }
    }

    #[gpui_kit::test]
    fn vars_for_agent_resolves_all_sid_aliases(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, _cx| {
            app.sessions = vec![AgentSessionData::new_pending("s0", "C:/work")];
            let asid = "act-001".to_string();
            let psid = "uuid-0001-0002".to_string();
            let sfile = "C:/sessions/uuid-0001-0002.jsonl".to_string();
            app.session_id_to_index.clear();
            app.session_id_to_index.insert(asid.clone(), 0);
            app.session_id_to_index.insert(psid.clone(), 0);
            app.session_id_to_index.insert(sfile.clone(), 0);
            app.vars_by_session.clear();

            // 1) Cached under activeSessionId
            app.vars_by_session.insert(asid.clone(), vec![make_node("from_asid")]);
            assert_eq!(app.vars_for_agent(0).first().map(|v| v.name.as_str()), Some("from_asid"));

            // 2) Cached ONLY under persistent sessionId alias
            app.vars_by_session.remove(&asid);
            app.vars_by_session.insert(psid.clone(), vec![make_node("from_psid")]);
            assert_eq!(app.vars_for_agent(0).first().map(|v| v.name.as_str()), Some("from_psid"));

            // 3) Cached ONLY under sessionFile alias
            app.vars_by_session.remove(&psid);
            app.vars_by_session.insert(sfile.clone(), vec![make_node("from_sfile")]);
            assert_eq!(app.vars_for_agent(0).first().map(|v| v.name.as_str()), Some("from_sfile"));

            // 4) Empty cached entry under primary must not shadow non-empty vars under another alias
            app.vars_by_session.insert(asid.clone(), Vec::new());
            assert_eq!(app.vars_for_agent(0).first().map(|v| v.name.as_str()), Some("from_sfile"));

            // 5) Bridge session_list_cache also bridges aliases not in session_id_to_index
            app.vars_by_session.clear();
            app.session_id_to_index.clear();
            app.session_id_to_index.insert(asid.clone(), 0);
            if app.bridge.is_none() {
                app.bridge = Some(std::sync::Arc::new(crate::bridge_state::BridgeController::new()));
            }
            if let Some(b) = app.bridge.as_ref() {
                b.register_session_index(0, &asid);
                if let Ok(mut cache) = b.session_list_cache.lock() {
                    cache.insert(asid.clone(), serde_json::json!({
                        "activeSessionId": asid,
                        "sessionId": psid,
                        "sessionFile": sfile,
                    }));
                }
            }
            app.vars_by_session.insert(psid.clone(), vec![make_node("via_cache_psid")]);
            assert_eq!(app.vars_for_agent(0).first().map(|v| v.name.as_str()), Some("via_cache_psid"));

            // 6) Falls back to session.vars when vars_by_session is empty
            app.vars_by_session.clear();
            app.sessions[0].vars = vec![make_node("fallback_session_var")];
            assert_eq!(app.vars_for_agent(0).first().map(|v| v.name.as_str()), Some("fallback_session_var"));
        });
    }

    #[gpui_kit::test]
    fn request_inspect_refresh_targets_argument_not_locked_target(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, cx| {
            app.sessions = vec![
                AgentSessionData::new_pending("s0", "C:/work"),
                AgentSessionData::new_pending("s1", "C:/work"),
            ];
            app.inspect_state.target_agent_idx = Some(0); // locked to 0
            // Calling refresh for slot 1 must not panic or redirect to 0; offline bridge -> returns cleanly.
            app.request_inspect_refresh_for(1, cx);
            app.request_inspect_refresh_for(5, cx); // out of range is safe no-op
        });
    }

    #[gpui_kit::test]
    fn abort_agent_keeps_running_status_until_daemon_confirms(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, cx| {
            let mut s0 = AgentSessionData::new_pending("s0", "C:/work");
            s0.status = AgentStatus::Running;
            app.sessions = vec![s0];
            app.session_id_to_index.insert("act-abort-1".into(), 0);
            let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());
            ctrl.set_state(crate::bridge_state::BridgeConnectionState::Connected);
            app.bridge = Some(ctrl);

            app.abort_agent(0, cx);
            // Status MUST stay Running so Stop button remains visible/clickable to retry
            // until the daemon delivers `agent_end` / idle status.
            assert_eq!(app.sessions[0].status, AgentStatus::Running);
            // With no live BridgeClient attached, send_rpc_tracked fails and surfaces an error toast.
            assert!(
                app.gui_toasts.iter().any(|t| t.level == "error" && t.message.contains("Stop failed")),
                "failed abort send must surface error toast"
            );
        });
    }

    #[gpui_kit::test]
    fn mark_vars_dirty_increments_per_session_generation(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, cx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        app_ent.update(cx, |app, _| {
            assert_eq!(app.dirty_gen_for_keys(&["sid-a".to_string()]), 0);
            let g1 = app.mark_vars_dirty("sid-a");
            let g2 = app.mark_vars_dirty("sid-b");
            let g3 = app.mark_vars_dirty("sid-a");
            assert!(g1 > 0 && g2 > g1 && g3 > g2);
            assert!(app.vars_dirty_sids.contains("sid-a"));
            assert_eq!(app.dirty_gen_for_keys(&["sid-a".to_string()]), g3);
            assert_eq!(app.dirty_gen_for_keys(&["sid-b".to_string()]), g2);
        });
    }
}

#[cfg(test)]
mod code_var_scanner_tests {
    use super::extract_code_assigned_vars;

    #[test]
    fn comparison_operators_do_not_produce_false_assignments() {
        let code = "a, b == 1\nx, y != 2\np, q <= 3\nm, n >= 4\nreal_var = 42\n";
        let vars = extract_code_assigned_vars(code);
        assert_eq!(vars, vec!["real_var".to_string()]);
    }
}
