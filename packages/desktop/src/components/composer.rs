// Delivery mode label for prompts sent while the target agent is streaming: "steer" (default) or "followUp" (queue).
thread_local! {
    static DELIVERY_MODE: std::cell::RefCell<&'static str> = const { std::cell::RefCell::new("steer") };
}

pub fn normalize_delivery_mode(mode: &str) -> Option<&'static str> {
    match mode.trim() {
        "steer" => Some("steer"),
        "followUp" | "queue" | "Queue" => Some("followUp"),
        _ => None,
    }
}

pub fn current_delivery_mode() -> &'static str {
    DELIVERY_MODE.with(|m| *m.borrow())
}

pub fn set_delivery_mode(mode: &str) -> bool {
    match normalize_delivery_mode(mode) {
        Some(normalized) => {
            DELIVERY_MODE.with(|m| *m.borrow_mut() = normalized);
            true
        }
        None => false,
    }
}

pub fn cycle_delivery_mode() -> &'static str {
    let next = if current_delivery_mode() == "steer" { "followUp" } else { "steer" };
    DELIVERY_MODE.with(|m| *m.borrow_mut() = next);
    next
}

pub fn delivery_mode_short_label(mode: &str) -> &'static str {
    if mode == "followUp" { "Queue" } else { "Steer" }
}

use gpui_kit::MouseButton;
use std::cell::{Cell, RefCell};

use gpui_kit::{
    prelude::*,
    AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px, transparent_black,
};
use gpui_kit::component::input::{
    Enter, Escape, MoveDown, MoveUp, Textarea, TextareaState,
};

pub use crate::components::types::ComposerProps;
// Main app can subscribe via `gpui_kit::component::input::InputEvent` on `state.input`.

use crate::components::slash_catalog::SlashCommandItem;
use crate::icons::icon;
use crate::theme::ThemePalette;

// Re-export so callers can reference `composer::ComposerProps` as well as `types::ComposerProps`.


const FONT_MONO: &str = "Maple Mono NF CN";
const SLASH_PAGE_SIZE: usize = 10;

thread_local! {
    pub static MODEL_DROPDOWN_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MODEL_RENDER_CACHE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static RENDERING_COMPOSER_LEAF: RefCell<Option<(String, usize)>> = const { RefCell::new(None) };
    static MODEL_DROPDOWN_LEAF: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Per-window cache of non-primary composer input entities keyed by (window_id, leaf_id).
    /// Only the single primary conversation leaf of a layout tree uses `ComposerState::input`;
    /// every other conversation leaf owns a distinct `TextareaState` (and therefore a distinct
    /// `FocusHandle`). This eliminates the `set_focus called more than once in a single frame`
    /// accessibility panic caused by two Textareas sharing `app.composer.input`.
    static LEAF_INPUTS: RefCell<std::collections::BTreeMap<(u64, String), Entity<TextareaState>>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
    /// Input entity ids that already have a PressEnter/Change subscription on PrimeAgentApp.
    static LEAF_INPUT_SUBSCRIPTIONS: RefCell<std::collections::HashSet<gpui_kit::EntityId>> =
        RefCell::new(std::collections::HashSet::new());
    static SLASH_MENU_SELECTED: RefCell<std::collections::HashMap<String, usize>> =
        RefCell::new(std::collections::HashMap::new());
    static SLASH_MENU_DISMISSED_FOR: RefCell<std::collections::HashMap<String, Option<String>>> =
        RefCell::new(std::collections::HashMap::new());
    static LEAF_ID_FOR_INPUT: RefCell<std::collections::HashMap<gpui_kit::EntityId, String>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Build a `TextareaState` with the same configuration as the main composer input.
pub fn new_leaf_textarea(
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> Entity<TextareaState> {
    create_leaf_input_entity(window, cx)
}

/// Create a standalone `TextareaState` entity bound to `window`.
pub fn create_leaf_input_entity(
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> Entity<TextareaState> {
    let entity = cx.new(|cx| TextareaState::new(window, cx)
        .placeholder("Message agent...  /  type / for commands")
        .auto_grow(1, 6)
        .submit_on_enter(true));
    cx.observe(&entity, |_e, app: &mut gpui_kit::App| {
        app.refresh_windows();
    }).detach();
    entity
}

pub fn window_id_of(w: &Window) -> u64 {
    w.window_handle().window_id().as_u64()
}

fn current_leaf_id_for_input(entity_id: &gpui_kit::EntityId, fallback: &str) -> String {
    LEAF_ID_FOR_INPUT.with(|m| m.borrow().get(entity_id).cloned()).unwrap_or_else(|| fallback.to_string())
}

/// Register PressEnter / Change handling once for a leaf input entity.
/// Uses `Context::subscribe_in` directly with the already-owned `window` (safe during render:
/// never calls `cx.windows()`). Each input entity is subscribed at most once per process/window.
pub fn subscribe_leaf_input_events_for_window(
    entity: &Entity<TextareaState>,
    leaf_id: &str,
    window: &Window,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) {
    let entity_id = entity.entity_id();
    let already = LEAF_INPUT_SUBSCRIPTIONS.with(|set| !set.borrow_mut().insert(entity_id));
    if already {
        return;
    }
    if !leaf_id.is_empty() {
        LEAF_ID_FOR_INPUT.with(|m| { m.borrow_mut().insert(entity_id, leaf_id.to_string()); });
    }
    let fallback_leaf = leaf_id.to_string();
    cx.subscribe_in(entity, window, move |this, emitter, event: &gpui_kit::component::input::InputEvent, w, cx| {
        use gpui_kit::component::input::InputEvent;
        let live_leaf = current_leaf_id_for_input(&emitter.entity_id(), &fallback_leaf);
        match event {
            InputEvent::Change => {
                let text = emitter.read(cx).value().to_string();
                if !live_leaf.is_empty() {
                    crate::components::composer_history::note_text_changed(&live_leaf, &text);
                    this.composer_drafts.insert(live_leaf, text);
                }
            }
            InputEvent::PressEnter { shift: false, .. } => {
                submit_leaf_input(this, emitter, &live_leaf, w, cx);
            }
            _ => {}
        }
    }).detach();
}

/// Back-compat signature: callers without a `window` cannot resolve a window in render-time
/// `cx.windows()`, so callers holding `window` should prefer `subscribe_leaf_input_events_for_window`.
/// This fallback subscribes without a window handle and resolves one at event-dispatch time via
/// `cx.windows()` only if a subscription was somehow not yet registered by prewarm/ensure.
#[allow(dead_code)]
pub fn subscribe_leaf_input_events_for(
    entity: &Entity<TextareaState>,
    leaf_id: &str,
    _agent_idx: usize,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) {
    let entity_id = entity.entity_id();
    let already = LEAF_INPUT_SUBSCRIPTIONS.with(|set| !set.borrow_mut().insert(entity_id));
    if already {
        return;
    }
    if !leaf_id.is_empty() {
        LEAF_ID_FOR_INPUT.with(|m| { m.borrow_mut().insert(entity_id, leaf_id.to_string()); });
    }
    let leaf_c = leaf_id.to_string();
    cx.subscribe(entity, move |this, emitter, event: &gpui_kit::component::input::InputEvent, cx| {
        use gpui_kit::component::input::InputEvent;
        let leaf_c = current_leaf_id_for_input(&emitter.entity_id(), &leaf_c);
        match event {
            InputEvent::Change => {
                let text = emitter.read(cx).value().to_string();
                if !leaf_c.is_empty() {
                    crate::components::composer_history::note_text_changed(&leaf_c, &text);
                    this.composer_drafts.insert(leaf_c.clone(), text);
                }
            }
            InputEvent::PressEnter { shift: false, .. } => {
                // Defer outside the current App lease so we can resolve a live Window cleanly.
                cx.defer(move |app_cx| {
                    let Some(h) = app_cx.windows().into_iter().next() else { return; };
                    let Some(app_ent) = crate::MAIN_APP.with(|m| m.borrow().as_ref().and_then(|h| h.upgrade())) else { return; };
                    let _ = h.update(app_cx, |_root, window, wcx| {
                        app_ent.update(wcx, |this, cx| submit_leaf_input(this, &emitter, &leaf_c, window, cx));
                    });
                });
            }
            _ => {}
        }
    }).detach();
}

pub fn bind_leaf_id_to_input(entity: &Entity<TextareaState>, leaf_id: &str) {
    LEAF_ID_FOR_INPUT.with(|m| { m.borrow_mut().insert(entity.entity_id(), leaf_id.to_string()); });
}

pub fn bound_leaf_id_for_input(entity: &Entity<TextareaState>) -> String {
    LEAF_ID_FOR_INPUT.with(|m| m.borrow().get(&entity.entity_id()).cloned()).unwrap_or_default()
}

pub fn mark_leaf_input_subscribed(entity: &Entity<TextareaState>) {
    LEAF_INPUT_SUBSCRIPTIONS.with(|set| { set.borrow_mut().insert(entity.entity_id()); });
}

/// Remove a specific leaf from non-primary composer caches (e.g. when promoted to primary).
pub fn detach_non_primary_leaf_cache(leaf_id: &str) {
    LEAF_INPUTS.with(|m| m.borrow_mut().retain(|(_, lid), _| lid != leaf_id));
    PREBUILT_NON_PRIMARY_IDS.with(|ids| { ids.borrow_mut().remove(leaf_id); });
}

/// Prune closed split panes from composer caches so `PREBUILT_NON_PRIMARY_IDS`, `LEAF_INPUTS`,
/// `LEAF_ID_FOR_INPUT`, and `LEAF_INPUT_SUBSCRIPTIONS` remain bounded to live panes.
pub fn prune_closed_leaf_caches(
    live_leaves: &std::collections::HashSet<String>,
    primary_input_id: &gpui_kit::EntityId,
) {
    let mut removed_entity_ids: Vec<gpui_kit::EntityId> = Vec::new();
    LEAF_INPUTS.with(|m| {
        let mut map = m.borrow_mut();
        map.retain(|(_, lid), ent| {
            let keep = live_leaves.contains(lid);
            if !keep && ent.entity_id() != *primary_input_id {
                removed_entity_ids.push(ent.entity_id());
            }
            keep
        });
    });
    PREBUILT_NON_PRIMARY_IDS.with(|ids| {
        let mut map = ids.borrow_mut();
        map.retain(|lid, eid| {
            let keep = live_leaves.contains(lid);
            if !keep && eid != primary_input_id {
                removed_entity_ids.push(*eid);
            }
            keep
        });
    });
    LEAF_ID_FOR_INPUT.with(|m| {
        let mut map = m.borrow_mut();
        map.retain(|eid, lid| {
            eid == primary_input_id || lid.is_empty() || live_leaves.contains(lid)
        });
    });
    if !removed_entity_ids.is_empty() {
        LEAF_INPUT_SUBSCRIPTIONS.with(|set| {
            let mut s = set.borrow_mut();
            for eid in &removed_entity_ids {
                if eid != primary_input_id {
                    s.remove(eid);
                }
            }
        });
    }
}

#[allow(dead_code)]
pub fn is_leaf_input_subscribed(entity: &Entity<TextareaState>) -> bool {
    LEAF_INPUT_SUBSCRIPTIONS.with(|set| set.borrow().contains(&entity.entity_id()))
}

/// Shared submit logic for a specific leaf's input entity.
fn apply_history_text_to_input(leaf_input: &gpui_kit::Entity<TextareaState>, text: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    let len = text.len();
    leaf_input.update(cx, |s, cx| {
        s.set_value(text.to_string(), window, cx);
        s.set_selected_range(len..len, cx);
    });
}

fn history_entries_for_agent(app: &crate::state::PrimeAgentApp, agent_idx: usize) -> Vec<String> {
    app.sessions
        .get(agent_idx)
        .map(|s| crate::components::composer_history::history_entries_from_blocks(&s.blocks))
        .unwrap_or_default()
}

pub fn submit_leaf_input(
    this: &mut crate::state::PrimeAgentApp,
    emitter: &Entity<TextareaState>,
    leaf_id: &str,
    w: &mut Window,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) {
    let text = emitter.read(cx).value().to_string();
    let has_attachments = !this.attachments_for_leaf(leaf_id).is_empty();
    if text.trim().is_empty() && !has_attachments { return; }
    let target_agent = if leaf_id.is_empty() {
        this.focus_agent_idx
    } else {
        let default_idx = default_agent_for_leaf(&this.bundle.trees.get(this.preset_idx).cloned(), leaf_id)
            .unwrap_or(this.focus_agent_idx);
        this.bound_agent(leaf_id, default_idx)
    };
    if let Some((_, entries)) = slash_matches(&text) {
        if !entries.is_empty() && menu_is_open_for_leaf(leaf_id, &text, &entries) {
            let idx = slash_menu_selected_for(leaf_id, entries.len());
            let entry_name = entries[idx].name.clone();
            let is_exact = entry_name.eq_ignore_ascii_case(&text[1..]) || text.contains(char::is_whitespace);
            if !is_exact {
                choose_slash_command_for(this, emitter, &entry_name, w, cx);
                cx.stop_propagation();
                return;
            }
        }
    }
    // Capture running state BEFORE submit_composer_text_for_leaf synchronously marks the session Running,
    // so prompts sent to an idle session do not fabricate a phantom `Pending prompts [Steer 1]` local echo.
    let was_running_before_submit = target_agent < this.sessions.len()
        && matches!(this.sessions[target_agent].status, crate::mock::AgentStatus::Running);
    this.submit_composer_text_for_leaf(&text, leaf_id, target_agent, w, cx);
    if this.last_prompt_send_accepted {
        emitter.update(cx, |s, cx| s.set_value("", w, cx));
        crate::components::composer_history::clear_history_browse(leaf_id);
        // If target session was already running before submit, the prompt may sit in daemon queues:
        // show optimistic local echo immediately and refresh queue shortly after submit.
        let mode = current_delivery_mode();
        let sid_hint = this
            .bridge
            .as_ref()
            .and_then(|b| b.active_session_id_for_slot(target_agent).or_else(|| b.session_id_for(target_agent)))
            .or_else(|| this.session_id_for_agent(target_agent));
        if let Some(ref sid) = sid_hint {
            crate::components::queue_panel::note_slot_session_id(target_agent, sid);
            if was_running_before_submit && !text.trim().starts_with('/') {
                let preview = if text.trim().is_empty() { "[Attachment]" } else { text.as_str() };
                crate::components::queue_panel::note_local_submission(target_agent, Some(sid), preview, mode);
            }
            crate::components::queue_panel::schedule_queue_refresh_after_submit(target_agent, sid.clone());
        }
        this.composer_drafts.insert(leaf_id.to_string(), String::new());
    } else {
        let cur = emitter.read(cx).value().to_string();
        this.composer_drafts.insert(leaf_id.to_string(), cur);
    }
    cx.notify();
}

pub fn default_agent_for_leaf(tree: &Option<crate::state::TileNode>, leaf_id: &str) -> Option<usize> {
    fn find(n: &crate::state::TileNode, target: &str) -> Option<usize> {
        match n {
            crate::state::TileNode::Leaf { id, agent_idx, .. } => if id == target { Some(*agent_idx) } else { None },
            crate::state::TileNode::Split { first, second, .. } => find(first, target).or_else(|| find(second, target)),
        }
    }
    tree.as_ref().and_then(|t| find(t, leaf_id))
}

fn slash_menu_selected_for(leaf_id: &str, len: usize) -> usize {
    if len == 0 { return 0; }
    SLASH_MENU_SELECTED.with(|m| m.borrow().get(leaf_id).copied().unwrap_or(0).min(len - 1))
}

fn slash_menu_is_open_for(leaf_id: &str, text: &str, entries: &[SlashEntry]) -> bool {
    if entries.is_empty() { return false; }
    SLASH_MENU_DISMISSED_FOR.with(|m| m.borrow().get(leaf_id).and_then(|v| v.as_deref()).map(|d| d != text).unwrap_or(true))
}

/// Register a per-leaf input entity in the cache for `window_id`.
pub fn register_leaf_input_for_window_id(window_id: u64, leaf_id: &str, entity: &Entity<TextareaState>) {
    LEAF_INPUTS.with(|m| {
        m.borrow_mut().insert((window_id, leaf_id.to_string()), entity.clone());
    });
}

/// Fetch a cached per-leaf input entity for the current window (if already created).
pub fn cached_leaf_input(leaf_id: &str) -> Option<Entity<TextareaState>> {
    LEAF_INPUTS.with(|m| {
        let m = m.borrow();
        m.iter().find(|(k, _)| k.1 == leaf_id).map(|(_, v)| v.clone())
    })
}

thread_local! {
    static PRIMARY_LEAF_HINT: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub fn set_primary_leaf_hint(leaf_id: Option<String>) {
    PRIMARY_LEAF_HINT.with(|p| *p.borrow_mut() = leaf_id);
}

pub fn primary_leaf_hint() -> Option<String> {
    PRIMARY_LEAF_HINT.with(|p| p.borrow().clone())
}

/// Clear all thread-local composer input caches bound to a closed window (macOS reopen safety).
pub fn clear_window_input_caches() {
    LEAF_INPUTS.with(|m| m.borrow_mut().clear());
    LEAF_INPUT_SUBSCRIPTIONS.with(|s| s.borrow_mut().clear());
    LEAF_ID_FOR_INPUT.with(|m| m.borrow_mut().clear());
    PREBUILT_NON_PRIMARY_IDS.with(|ids| ids.borrow_mut().clear());
    PRIMARY_LEAF_HINT.with(|p| *p.borrow_mut() = None);
    MODEL_DROPDOWN_OPEN.with(|o| o.set(false));
    MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = None);
}

/// Restore keyboard focus to the active conversation pane's composer input.
pub fn restore_composer_focus(window: &mut Window, cx: &mut gpui_kit::App) {
    let app_ent = crate::MAIN_APP.with(|m| m.borrow().as_ref().and_then(|w| w.upgrade()));
    if let Some(app_ent) = app_ent {
        app_ent.update(cx, |this, wcx| {
            let idx = this.focus_agent_idx.min(this.sessions.len().saturating_sub(1));
            this.focus_composer_agent_in_window(idx, window, wcx);
        });
    }
}

/// Defer restoring focus to the active composer input once the current dispatch cycle completes
/// and no modal overlay remains open. Safe to call from global action handlers and modal close paths.
pub fn request_composer_focus(cx: &mut gpui_kit::App) {
    cx.defer(|app_cx| {
        if crate::ui_orchestrator::any_modal_overlay_open(app_cx) {
            return;
        }
        if let Some(win) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
            let _ = win.update(app_cx, |_root, window, cx| {
                restore_composer_focus(window, cx);
            });
        }
    });
}

/// Resolve the dedicated input entity for a composer leaf.
/// The primary conversation leaf uses `state.input`; all other leaves get an isolated entity.
pub fn input_entity_for_leaf(
    leaf_id: &str,
    _props_agent_idx: usize,
    state: &ComposerState,
    cx: &mut gpui_kit::App,
) -> Entity<TextareaState> {
    let hint = primary_leaf_hint();
    let is_primary = leaf_id.is_empty() || hint.as_deref() == Some(leaf_id);
    if is_primary {
        LEAF_ID_FOR_INPUT.with(|m| { m.borrow_mut().insert(state.input.entity_id(), leaf_id.to_string()); });
        return state.input.clone();
    }
    // NEVER call `cx.windows()` during render and NEVER overwrite primary `state.input`'s leaf binding!
    if let Some(ent) = crate::state::leaf_input_from_cache(leaf_id).filter(|e| e != &state.input) {
        PREBUILT_NON_PRIMARY_IDS.with(|ids| { ids.borrow_mut().insert(leaf_id.to_string(), ent.entity_id()); });
        LEAF_ID_FOR_INPUT.with(|m| { m.borrow_mut().insert(ent.entity_id(), leaf_id.to_string()); });
        return ent;
    }
    // Claim and REMOVE an unclaimed spare from `SPARE_LEAF_INPUTS` so `prewarm_conversation_leaf_inputs`
    // replenishes the pool on the next frame and >4 split panes never exhaust spares.
    let spare = crate::state::SPARE_LEAF_INPUTS.with(|s| {
        let mut s_mut = s.borrow_mut();
        let pos = s_mut.iter().position(|cand| {
            if *cand == state.input {
                return false;
            }
            !PREBUILT_NON_PRIMARY_IDS.with(|ids| {
                ids.borrow().values().any(|existing| *existing == cand.entity_id())
            })
        });
        pos.map(|idx| s_mut.remove(idx))
    });
    if let Some(spare) = spare {
        PREBUILT_NON_PRIMARY_IDS.with(|ids| { ids.borrow_mut().insert(leaf_id.to_string(), spare.entity_id()); });
        crate::state::PREBUILT_LEAF_INPUTS.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), spare.clone()); });
        LEAF_ID_FOR_INPUT.with(|m| { m.borrow_mut().insert(spare.entity_id(), leaf_id.to_string()); });
        return spare;
    }
    // If more than the spare pool size of panes were created inside a single frame before prewarm ran,
    // schedule immediate deferred allocation of a dedicated entity for `leaf_id` without corrupting
    // `LEAF_ID_FOR_INPUT[state.input.entity_id()]` or `PREBUILT_NON_PRIMARY_IDS`.
    let lid_defer = leaf_id.to_string();
    cx.defer(move |app_cx: &mut gpui_kit::App| {
        if crate::state::leaf_input_from_cache(&lid_defer).is_some() {
            return;
        }
        let Some(app_ent) = crate::MAIN_APP.with(|m| m.borrow().as_ref().and_then(|w| w.upgrade())) else {
            return;
        };
        if let Some(h) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
            let _ = h.update(app_cx, |_root, window, wcx| {
                app_ent.update(wcx, |app, c| {
                    let _ = app.ensure_composer_input_for_leaf(&lid_defer, window, c);
                    c.notify();
                });
            });
        }
    });
    state.input.clone()
}

thread_local! {
    static PREBUILT_NON_PRIMARY_IDS: RefCell<std::collections::HashMap<String, gpui_kit::EntityId>> =
        RefCell::new(std::collections::HashMap::new());
}

thread_local! {
    static SPARE_TEST_FALLBACK: std::cell::RefCell<Option<Entity<TextareaState>>> = const { std::cell::RefCell::new(None) };
}

/// Record which pane leaf is currently rendering a composer (for per-pane dropdown & session targeting).
pub fn set_rendering_composer_target(leaf_id: &str, agent_idx: usize) {
    RENDERING_COMPOSER_LEAF.with(|l| *l.borrow_mut() = Some((leaf_id.to_string(), agent_idx)));
}

#[allow(dead_code)]
pub fn is_model_dropdown_owner(leaf_id: &str) -> bool {
    MODEL_DROPDOWN_LEAF.with(|l| l.borrow().as_deref() == Some(leaf_id))
}

#[allow(dead_code)]
pub fn has_model_dropdown_owner() -> bool {
    MODEL_DROPDOWN_LEAF.with(|l| l.borrow().is_some())
}

pub fn clear_model_dropdown_state() {
    MODEL_DROPDOWN_OPEN.with(|o| o.set(false));
    MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = None);
}

pub fn model_dropdown_leaf() -> Option<String> {
    MODEL_DROPDOWN_LEAF.with(|l| l.borrow().clone())
}

/// Open the model selector popover bound to a specific conversation leaf.
pub fn open_model_dropdown_for_leaf(leaf_id: &str) {
    MODEL_DROPDOWN_OPEN.with(|o| o.set(true));
    MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = Some(leaf_id.to_string()));
    crate::components::model_selector::set_model_selector_open(true);
}

/// Close the model selector dropdown cleanly across composer + model_selector state.
pub fn close_model_dropdown_state() {
    clear_model_dropdown_state();
    crate::components::model_selector::set_model_selector_open(false);
}

/// Frame-level reconciliation between global model-dropdown state and the currently
/// rendered conversation leaves. Returns `true` if an orphaned open state was closed.
pub fn reconcile_model_dropdown_with_tree(
    tree: &crate::state::TileNode,
    zoomed_leaf: Option<&str>,
) -> bool {
    let open = MODEL_DROPDOWN_OPEN.with(|o| o.get());
    let selector_open = crate::components::model_selector::is_model_selector_open();
    if !open && !selector_open {
        return false;
    }

    fn collect_conv_leaves(n: &crate::state::TileNode, out: &mut Vec<String>) {
        match n {
            crate::state::TileNode::Leaf {
                id,
                pane_type: crate::state::PaneType::Conversation,
                ..
            } => out.push(id.clone()),
            crate::state::TileNode::Leaf { .. } => {}
            crate::state::TileNode::Split { first, second, .. } => {
                collect_conv_leaves(first, out);
                collect_conv_leaves(second, out);
            }
        }
    }

    let effective_tree = zoomed_leaf
        .and_then(|zoom_id| crate::components::pane_dock::view::find_leaf_node(tree, zoom_id))
        .unwrap_or(tree);
    let mut visible = Vec::new();
    collect_conv_leaves(effective_tree, &mut visible);

    if visible.is_empty() {
        close_model_dropdown_state();
        return true;
    }

    // Legacy tests/callers may flip MODEL_DROPDOWN_OPEN directly without calling
    // set_model_selector_open(true); sync once at frame level (never per-leaf false).
    if open && !selector_open {
        crate::components::model_selector::set_model_selector_open(true);
    } else if !open && selector_open {
        MODEL_DROPDOWN_OPEN.with(|o| o.set(true));
    }

    let current_owner = MODEL_DROPDOWN_LEAF.with(|l| l.borrow().clone());
    match current_owner {
        Some(ref owner) if visible.iter().any(|id| id == owner) => false,
        Some(_) => {
            close_model_dropdown_state();
            true
        }
        None => {
            let fallback = primary_leaf_hint()
                .filter(|hint| visible.iter().any(|id| id == hint))
                .or_else(|| visible.first().cloned());
            if let Some(target) = fallback {
                MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = Some(target));
                false
            } else {
                close_model_dropdown_state();
                true
            }
        }
    }
}

fn focus_composer_session_for_leaf(
    leaf_id: &str,
    agent_idx: usize,
    this: &mut crate::state::PrimeAgentApp,
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) {
    if agent_idx < this.sessions.len() {
        if this.focus_agent_idx != agent_idx {
            this.bind_leaf_agent(leaf_id, agent_idx, cx);
        }
        crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(Some(agent_idx)));
        this.composer_target_agent = Some(agent_idx);
    }
}

/// Called by layout render (outside entity borrow) to mirror real catalog data into composer.
/// Must NOT mutate global model-dropdown open flags (doing so from non-owner leaves in a
/// multi-pane layout would clobber the active owner leaf's open state in the same frame).
pub fn sync_composer_render_cache(available_models: &[String]) {
    MODEL_RENDER_CACHE.with(|c| {
        *c.borrow_mut() = available_models.to_vec();
    });
}

fn try_cycle_thinking_for_composer_leaf(
    this: &mut crate::state::PrimeAgentApp,
    leaf_id: &str,
    agent_idx: usize,
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> bool {
    if crate::ui_orchestrator::any_modal_overlay_open_for_app(this)
        || crate::components::model_selector::is_model_selector_open()
        || MODEL_DROPDOWN_OPEN.with(|o| o.get())
    {
        return false;
    }
    let leaf_input = input_entity_for_leaf(leaf_id, agent_idx, &this.composer, cx);
    let text = leaf_input.read(cx).value().to_string();
    if let Some((_, entries)) = slash_matches(&text) {
        if menu_is_open_for_leaf(leaf_id, &text, &entries) {
            return false;
        }
    }
    let target_agent = this
        .bound_agent(leaf_id, agent_idx)
        .min(this.sessions.len().saturating_sub(1));
    focus_composer_session_for_leaf(leaf_id, target_agent, this, cx);
    this.cycle_thinking_level_for_agent(target_agent, cx);
    true
}

#[derive(Clone)]
struct SlashEntry {
    name: String,
    description: String,
    hint: String,
}

/// Persistent composer state owned by `PrimeAgentApp`.
pub struct ComposerState {
    /// Public textarea entity so the main app can subscribe to `InputEvent` (Enter, Change, etc.).
    pub input: Entity<TextareaState>,
    /// Currently highlighted item in the Slash completion menu.
    pub menu_selected: usize,
    /// Whether the Slash completion menu is open on the latest render.
    pub menu_open: Cell<bool>,
    /// Input text for which the user explicitly pressed Escape to dismiss the menu.
    menu_dismissed_for: RefCell<Option<String>>,
}

impl ComposerState {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Message agent...  /  type / for commands")
                .auto_grow(1, 6)
                .submit_on_enter(true)
        });

        // Keep `input` observed by GPUI view invalidation and let the main app subscribe to InputEvent.
        // Also refresh windows on text edits when `render_composer` reads the value without explicit view tracking.
        cx.observe(&input, |_entity, app: &mut gpui_kit::App| {
            app.refresh_windows();
        })
        .detach();

        Self {
            input,
            menu_selected: 0,
            menu_open: Cell::new(false),
            menu_dismissed_for: RefCell::new(None),
        }
    }

    pub fn clone_state_for_input(&self, input: Entity<TextareaState>) -> Self {
        Self {
            input,
            menu_selected: self.menu_selected,
            menu_open: Cell::new(self.menu_open.get()),
            menu_dismissed_for: RefCell::new(self.menu_dismissed_for.borrow().clone()),
        }
    }

    pub fn clone_state_for_leaf(&self, input: Option<Entity<TextareaState>>) -> Self {
        self.clone_state_for_input(input.unwrap_or_else(|| self.input.clone()))
    }

    /// Programmatically replace the input text (useful for main-app shortcuts).
    pub fn set_input_text(&self, text: &str, window: &mut Window, cx: &mut Context<crate::state::PrimeAgentApp>) {
        let value = text.to_string();
        self.input.update(cx, |s, cx| {
            apply_text(s, value, window, cx);
        });
    }
}

fn apply_text(
    s: &mut TextareaState,
    text: String,
    window: &mut Window,
    cx: &mut Context<TextareaState>,
) {
    let character = text.encode_utf16().count() as u32;
    let has_newline = text.contains('\n');
    s.set_value(text, window, cx);
    if !has_newline {
        s.set_cursor_position(
            gpui_kit::base::input::Position { line: 0, character },
            window,
            cx,
        );
    }
    s.focus(window, cx);
}

fn slash_catalog_items() -> Vec<SlashCommandItem> {
    let from_asset = crate::components::slash_catalog::commands();
    if !from_asset.is_empty() {
        return from_asset;
    }
    [
        ("py", "Run Python directly in the persistent kernel", "<code>"),
        ("spawn", "Spawn a new child agent", "[task]"),
        ("compact", "Compact conversation context", ""),
        ("fork", "Branch the current session", ""),
        ("model", "Select model", "[search]"),
        ("effort", "Select reasoning/thinking level", "[level]"),
        ("thinking", "Select thinking level", "[level]"),
        ("goal", "Set or inspect thread goal", "[objective]"),
        ("refine", "Refine skills, memory, or harness", "[target]"),
        ("tree", "Show session branch tree", ""),
        ("export", "Export current session transcript", ""),
        ("clear", "Clear conversation view", ""),
    ]
    .into_iter()
    .map(|(name, description, hint)| SlashCommandItem {
        name: name.to_string(),
        description: description.to_string(),
        hint: hint.to_string(),
    })
    .collect()
}

fn icon_for_command(name: &str) -> &'static str {
    match name {
        "py" => "code",
        "spawn" | "plus" => "plus",
        "compact" | "refine" | "model" | "effort" | "thinking" => "sparkles",
        "fork" | "tree" => "arrow-up-right",
        "export" | "goal" => "arrow-up-right",
        "clear" => "x",
        _ => "command",
    }
}

/// If the input is a Slash command query (starts with `/` and has no whitespace after it),
/// return the lowercased prefix and matching commands (exact match ranked first).
fn slash_matches(text: &str) -> Option<(String, Vec<SlashEntry>)> {
    if !text.starts_with('/') {
        return None;
    }
    let prefix = &text[1..];
    if prefix.chars().any(|c| c.is_whitespace()) || prefix.contains('\n') {
        return None;
    }
    let q = prefix.to_lowercase();
    let mut entries: Vec<SlashEntry> = slash_catalog_items()
        .into_iter()
        .filter(|item| item.name.to_lowercase().starts_with(&q))
        .map(|item| SlashEntry {
            name: item.name,
            description: item.description,
            hint: item.hint,
        })
        .collect();
    entries.sort_by_key(|e| if e.name.to_lowercase() == q { 0 } else { 1 });
    Some((q, entries))
}

fn menu_is_open_for_leaf(leaf_id: &str, text: &str, entries: &[SlashEntry]) -> bool {
    slash_menu_is_open_for(leaf_id, text, entries)
}

fn set_slash_menu_selected(leaf_id: &str, idx: usize) {
    SLASH_MENU_SELECTED.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), idx); });
}

fn dismiss_slash_menu_for(leaf_id: &str, text: &str) {
    SLASH_MENU_DISMISSED_FOR.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), Some(text.to_string())); });
}

fn reset_slash_menu_for(leaf_id: &str) {
    SLASH_MENU_SELECTED.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), 0); });
    SLASH_MENU_DISMISSED_FOR.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), None); });
}

fn choose_slash_command_for(
    this: &mut crate::state::PrimeAgentApp,
    input: &Entity<TextareaState>,
    command_name: &str,
    window: &mut Window,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) {
    choose_slash_command_on(this, input.clone(), window, cx, command_name);
}

fn choose_slash_command_on(
    this: &mut crate::state::PrimeAgentApp,
    input: Entity<TextareaState>,
    window: &mut Window,
    cx: &mut Context<crate::state::PrimeAgentApp>,
    command_name: &str,
) {
    let next_value = format!("/{} ", command_name);
    input.update(cx, |s, cx| {
        apply_text(s, next_value, window, cx);
    });
    if command_name == "py" {
        this.py_mode = true;
    } else if command_name == "model" {
        // Keep py_mode untouched; cycling handled by the model pill if clicked.
    }
    if let Some(leaf_id) = LEAF_ID_FOR_INPUT.with(|m| m.borrow().get(&input.entity_id()).cloned()) {
        reset_slash_menu_for(&leaf_id);
    }
    cx.notify();
}

/// Split `name` into `(matched_prefix, remainder)` matching `query` case-insensitively at
/// valid UTF-8 character boundaries of `name` (never panicking on chars whose `.to_lowercase()`
/// changes UTF-8 byte length such as Turkish `İ` U+0130 or Kelvin `K` U+212A).
pub(crate) fn split_case_insensitive_prefix(name: &str, query: &str) -> (String, String) {
    let q_low = query.to_lowercase();
    if q_low.is_empty() {
        return (String::new(), name.to_string());
    }
    let mut lowered_acc = String::new();
    for (byte_idx, ch) in name.char_indices() {
        for lc in ch.to_lowercase() {
            lowered_acc.push(lc);
        }
        let end = byte_idx + ch.len_utf8();
        if lowered_acc == q_low {
            return (name[..end].to_string(), name[end..].to_string());
        }
        if lowered_acc.len() > q_low.len() {
            if lowered_acc.starts_with(&q_low) {
                return (name[..end].to_string(), name[end..].to_string());
            }
            return (String::new(), name.to_string());
        }
        if !q_low.starts_with(&lowered_acc) {
            return (String::new(), name.to_string());
        }
    }
    (String::new(), name.to_string())
}

fn command_label_row(
    p: &ThemePalette,
    query: &str,
    entry: &SlashEntry,
    selected: bool,
    idx: usize,
    target_input: &Entity<TextareaState>,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let target_input = target_input.clone();
    let row_bg = if selected {
        p.c(&p.bg_active)
    } else {
        transparent_black()
    };
    let hover_bg = p.c(&p.bg_hover);
    let chevron_color = p.c(&p.border_strong);
    let name = entry.name.clone();
    let (prefix_part, rest_part) = split_case_insensitive_prefix(&name, query);
    let primary = p.c(&p.text_primary);
    let accent = p.c(&p.accent);
    let muted = p.c(&p.text_muted);
    let faint = p.c(&p.text_faint);
    let icon_name = icon_for_command(&entry.name);
    let icon_color = if selected { accent } else { muted };
    let name_weight = if name == "py" || selected {
        FontWeight::BOLD
    } else {
        FontWeight::MEDIUM
    };
    let desc = entry.description.clone();
    let hint = entry.hint.clone();

    div()
        .id(SharedString::from(format!("slash-item-{}-{}-{}", target_input.entity_id(), idx, name)))
        .w_full()
        .h(px(28.))
        .px_2()
        .rounded(px(4.))
        .bg(row_bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_2()
        .on_click(cx.listener(move |this, _, window, cx| {
            choose_slash_command_for(this, &target_input, &name, window, cx);
        }))
        .child(icon(icon_name, 12.0, icon_color))
        .child(
            div()
                .flex()
                .items_center()
                .w(px(104.))
                .flex_shrink_0()
                .font_family(FONT_MONO)
                .text_size(px(12.))
                .font_weight(name_weight)
                .child(div().text_color(accent).child(prefix_part))
                .child(div().text_color(primary).child(rest_part)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(10.5))
                .text_color(muted)
                .truncate()
                .child(desc),
        )
        .when(!hint.is_empty(), |d| {
            d.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.))
                    .text_color(faint)
                    .child(hint),
            )
        })
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .when(selected, |d| d.child(icon("corner-down-left", 11.0, chevron_color))),
        )
}


pub fn is_model_dropdown_open_for(leaf_id: &str) -> bool {
    if !MODEL_DROPDOWN_OPEN.with(|o| o.get()) {
        return false;
    }
    let owner = MODEL_DROPDOWN_LEAF.with(|l| l.borrow().clone());
    match owner {
        Some(ref o) => o == leaf_id,
        None => primary_leaf_hint().as_deref().map(|p| p == leaf_id).unwrap_or(true),
    }
}
pub fn render_composer(
    p: &ThemePalette,
    props: &ComposerProps,
    state: &ComposerState,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> AnyElement {
    let leaf_input = input_entity_for_leaf(&props.leaf_id, props.agent_idx, state, cx);
    let value = leaf_input.read(cx).value().to_string();
    let query_and_entries = slash_matches(&value);
    let entries_all = query_and_entries.as_ref().map(|(_, e)| e.as_slice()).unwrap_or(&[]);
    let is_menu_open = menu_is_open_for_leaf(&props.leaf_id, &value, entries_all);
    let query_str = query_and_entries.as_ref().map(|(q, _)| q.as_str()).unwrap_or("");
    let selected_idx = if is_menu_open {
        slash_menu_selected_for(&props.leaf_id, entries_all.len())
    } else {
        0
    };

    let border_color = if props.py_mode {
        p.c(&p.border_focus)
    } else {
        p.c(&p.border_subtle)
    };
    let box_bg = if props.py_mode {
        p.c(&p.code_bg)
    } else {
        p.c(&p.bg_input)
    };

    // ---- 1. Top toolbar ----
    let model_color = p.c(&p.text_primary);
    let model_hover_bg = p.c(&p.bg_hover);
    let chip_dot_color = p.c(&p.accent);
    let chevron_color = p.c(&p.text_muted);

    let model_dropdown_open = is_model_dropdown_open_for(&props.leaf_id);
    let btn_leaf_id = props.leaf_id.clone();
    let btn_agent_idx = props.agent_idx;
    let btn_bounds_leaf_id = props.leaf_id.clone();
    let btn_dbg_leaf_id = props.leaf_id.clone();
    let model_btn_inner = div()
        .id("composer-model-btn")
        .debug_selector(|| "composer-model-btn".to_string())
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .bg(if model_dropdown_open { p.c(&p.bg_active) } else { transparent_black() })
        .hover(move |s| s.bg(model_hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1p5()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            let was_open_here = is_model_dropdown_open_for(&btn_leaf_id);
            if !was_open_here {
                if btn_agent_idx < this.sessions.len() {
                    this.bindings.insert(btn_leaf_id.clone(), btn_agent_idx);
                    let prev_idx = this.focus_agent_idx;
                    this.focus_agent_idx = btn_agent_idx;
                    crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(Some(btn_agent_idx)));
                    this.composer_target_agent = Some(btn_agent_idx);
                    this.sync_focused_session_mirror_on_switch(prev_idx, btn_agent_idx);
                    if let Some(sid) = this.session_id_for_agent(btn_agent_idx) {
                        this.active_session_id = Some(sid);
                    }
                }
                open_model_dropdown_for_leaf(&btn_leaf_id);
                this.open_dropdown = Some("composer-model".into());
                this.request_models_catalog(cx);
            } else {
                close_model_dropdown_state();
                if this.open_dropdown.as_deref() == Some("composer-model") {
                    this.open_dropdown = None;
                }
            }
            cx.notify();
        }))
        .flex_shrink_0()
        .min_w(px(132.))
        .max_w(px(210.))
        .tooltip({
            let full_tip = if props.model_name.is_empty() {
                "Select model".to_string()
            } else {
                format!("Model: {}", props.model_name)
            };
            move |w: &mut Window, cx: &mut gpui_kit::App| {
                gpui_kit::component::tooltip::Tooltip::new(full_tip.clone()).build(w, cx)
            }
        })
        .child(div().flex_shrink_0().w(px(6.)).h(px(6.)).rounded_full().bg(chip_dot_color))
        .child(
            div()
                .text_size(px(11.))
                .text_color(model_color)
                .min_w(px(88.))
                .max_w(px(162.))
                .truncate()
                .child(if props.model_name.is_empty() {
                    "Select model".to_string()
                } else {
                    // Show compact model id (strip leading provider/ prefix only for the
                    // chip label; full `provider/id` stays in tooltip and dropdown).
                    props.model_name
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&props.model_name)
                        .to_string()
                }),
        )
        .child(icon("chevron-down", 11.0, chevron_color));

    let model_btn = div()
        .relative()
        .flex_shrink_0()
        .debug_selector(move || format!("composer-model-btn-{}", btn_dbg_leaf_id))
        .child(model_btn_inner)
        .child(
            gpui_kit::canvas(
                move |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, _w, _cx| {
                    crate::components::model_selector::set_trigger_bounds_for_leaf(&btn_bounds_leaf_id, bounds);
                },
                |_b, _p, _w, _cx| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .w_full()
            .h_full(),
        );

    let thinking_pill: Option<AnyElement> = match crate::thinking_levels::pill_display_mode(&props.available_thinking_levels) {
        crate::thinking_levels::ThinkingPillMode::Hidden => None,
        crate::thinking_levels::ThinkingPillMode::Fixed(level) => {
            let dbg_id = format!("thinking-{}-{}", props.leaf_id, level);
            let tip = crate::thinking_levels::composer_tooltip(level, true);
            Some(
                div()
                    .flex_shrink_0()
                    .h(px(22.))
                    .px_0p5()
                    .rounded(px(4.))
                    .bg(p.c(&p.bg_card))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(dbg_id.clone()))
                            .debug_selector(move || dbg_id.clone())
                            .h(px(18.))
                            .px_1p5()
                            .rounded(px(3.))
                            .bg(p.c(&p.bg_active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.c(&p.text_primary))
                            .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                            .child(level.to_string()),
                    )
                    .into_any_element(),
            )
        }
        crate::thinking_levels::ThinkingPillMode::Selectable { levels, compact } => {
            let mut pill = div()
                .flex_shrink_0()
                .h(px(22.))
                .px_0p5()
                .rounded(px(4.))
                .bg(p.c(&p.bg_card))
                .flex()
                .items_center()
                .gap(px(1.));

            for level in levels {
                let is_active = props.thinking_level.eq_ignore_ascii_case(level);
                let bg = if is_active { p.c(&p.bg_active) } else { transparent_black() };
                let fg = if is_active { p.c(&p.text_primary) } else { p.c(&p.text_muted) };
                let hover_fg = p.c(&p.text_primary);
                let level_str = level.clone();
                let dbg_id = format!("thinking-{}-{}", props.leaf_id, level);
                let label = crate::thinking_levels::compact_label(level, compact);
                let tip = crate::thinking_levels::composer_tooltip(level, false);
                let think_leaf_id = props.leaf_id.clone();
                let think_agent_idx = props.agent_idx;
                let btn = div()
                    .id(SharedString::from(dbg_id.clone()))
                    .debug_selector(move || dbg_id.clone())
                    .h(px(18.))
                    .when(compact, |d| d.px_1())
                    .when(!compact, |d| d.px_1p5())
                    .rounded(px(3.))
                    .bg(bg)
                    .hover(move |s| s.text_color(hover_fg))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.5))
                    .font_weight(if is_active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(fg)
                    .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(w, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        let target_agent = this
                            .bound_agent(&think_leaf_id, think_agent_idx)
                            .min(this.sessions.len().saturating_sub(1));
                        focus_composer_session_for_leaf(&think_leaf_id, target_agent, this, cx);
                        this.set_thinking_level_for_agent(target_agent, level_str.clone(), cx);
                    }))
                    .child(label);
                pill = pill.child(btn);
            }
            Some(pill.into_any_element())
        }
    };

    let ctx_pill_hover_bg = p.c(&p.bg_hover);
    // Context indicator: exact percentage + bar, or `--%` with hollow track when None.
    let ctx_label = match props.ctx_percent {
        Some(pct) => format!("{}%", pct.min(100)),
        None => "--%".to_string(),
    };
    let ctx_fill_color = match props.ctx_percent {
        Some(pct) if pct > 80 => p.c(&p.warning),
        _ => p.c(&p.accent),
    };
    let ctx_bar = match props.ctx_percent {
        Some(pct) => {
            let clamped = pct.min(100) as f32;
            let fill_w = (48.0 * clamped / 100.0).max(if pct > 0 { 2.0 } else { 0.0 });
            div()
                .w(px(48.))
                .h(px(3.))
                .rounded_full()
                .bg(p.c(&p.bg_active))
                .overflow_hidden()
                .flex()
                .items_center()
                .child(
                    div()
                        .w(px(fill_w))
                        .h(px(3.))
                        .bg(ctx_fill_color),
                )
        }
        None => div()
            .w(px(48.))
            .h(px(3.))
            .rounded_full()
            .border_1()
            .border_color(p.c(&p.border_strong))
            .bg(transparent_black()),
    };

    let attach_hover_bg = p.c(&p.bg_hover);
    let paperclip_leaf_id = props.leaf_id.clone();
    let paperclip_btn = div()
        .id("composer-attach-btn")
        .w(px(24.))
        .h(px(24.))
        .rounded(px(4.))
        .hover(move |s| s.bg(attach_hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .tooltip(|_window, _cx| {
            gpui_kit::component::tooltip::Tooltip::new("Attach files or images").build(_window, _cx)
        })
        .on_click(cx.listener(move |_this, _, _, cx| {
            let attach_leaf = paperclip_leaf_id.clone();
            let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some("Attach files or images".into()),
            });
            cx.spawn(async move |this, async_cx| {
                match rx.await {
                    Ok(Ok(Some(paths))) => {
                        let _ = this.update(async_cx, |app, cx| {
                            for path in paths {
                                app.add_attachment_for_leaf(&attach_leaf, path, cx);
                            }
                            cx.notify();
                        });
                    }
                    Ok(Ok(None)) => {
                        // User dismissed the file picker without selecting files.
                    }
                    Ok(Err(err)) => {
                        let (log_detail, ui_status) = format_file_picker_error_notice(&err.to_string());
                        crate::diagnostics::append_event_log("composer-file-picker", &log_detail);
                        let _ = this.update(async_cx, |app, cx| {
                            app.bridge_state_label = ui_status;
                            cx.notify();
                        });
                    }
                    Err(_) => {
                        crate::diagnostics::append_event_log(
                            "composer-file-picker",
                            "Attachment file picker channel closed before returning a result",
                        );
                    }
                }
            })
            .detach();
        }))
        .child(icon("paperclip", 13.0, p.c(&p.text_secondary)));

    let history_badge_chip: Option<gpui_kit::AnyElement> = crate::components::composer_history::active_history_status(&props.leaf_id).map(|(idx, total)| {
        let label = if total > 0 { format!("History {}/{}", idx + 1, total) } else { "History".to_string() };
        let lid = props.leaf_id.clone();
        let aidx = props.agent_idx;
        div()
            .id(SharedString::from(format!("composer-history-badge-{}", props.leaf_id)))
            .debug_selector(|| "composer-history-badge".to_string())
            .cursor_pointer()
            .px_1p5()
            .py(px(2.))
            .mr_1p5()
            .rounded(px(4.))
            .bg(p.c(&p.bg_elevated))
            .text_size(px(10.5))
            .font_family(FONT_MONO)
            .text_color(p.c(&p.text_secondary))
            .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Browsing input history: Up/Down to navigate, Esc to restore draft").build(w, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(draft) = crate::components::composer_history::cancel_history_browse(&lid) {
                    let li = input_entity_for_leaf(&lid, aidx, &this.composer, cx);
                    apply_history_text_to_input(&li, &draft, window, cx);
                    this.composer_drafts.insert(lid.clone(), draft);
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .child(label)
            .into_any_element()
    });

    let toolbar = div()
        .w_full()
        .min_h(px(30.))
        .py(px(3.))
        .px_2p5()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x_1p5()
        .gap_y_1()
        .child(model_btn)
        .children(thinking_pill)
        .child(delivery_mode_badge(&props, p, cx))
        .child(div().flex_1())
        .children(history_badge_chip)
        .child(
            div()
                .relative()
                .flex_shrink_0()
                .child(
                    div()
                        .id("composer-ctx-pill")
                        .debug_selector(|| "composer-ctx-pill".to_string())
                        .cursor_pointer()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .px_1p5()
                        .py(px(2.))
                        .rounded(px(4.))
                        .hover(move |s| s.bg(ctx_pill_hover_bg))
                        .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Context details").build(w, cx))
                        .on_click(cx.listener(|_this, _, _, cx| {
                            cx.stop_propagation();
                            crate::components::context_card::push_context_card_action(crate::components::context_card::ContextCardAction::ToggleOpen);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .font_family(FONT_MONO)
                                .text_size(px(10.5))
                                .text_color(p.c(&p.text_secondary))
                                .child(ctx_label),
                        )
                        .child(ctx_bar),
                )
                .child(
                    gpui_kit::canvas(
                        |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, _w, _cx| {
                            crate::components::context_card::set_ctx_pill_bounds(Some(bounds));
                        },
                        |_b, _p, _w, _cx| {},
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h_full(),
                )
                .mr_0p5(),
        )
        .child(paperclip_btn);

    // ---- 2. Attachment chips ----
    let mut card = div()
        .w_full()
        .rounded(px(6.))
        .bg(box_bg)
        .border_1()
        .border_color(border_color)
        .flex()
        .flex_col()
        .child(toolbar);

    // Model selector popover floats above the composer card (rendered on `outer` below).


    let mut leaf_attach_paths = crate::state::render_cached_attachments_for_leaf(&props.leaf_id);
    if leaf_attach_paths.is_empty() && props.leaf_id.is_empty() {
        leaf_attach_paths = props.attachments.clone();
    }
    let leaf_attach_labels: Vec<String> = leaf_attach_paths.iter().map(|p| {
        std::path::Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or(p).to_string()
    }).collect();
    if !leaf_attach_labels.is_empty() {
        let mut row = div()
            .w_full()
            .px_2p5()
            .pb_1p5()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5();
        for (idx, att) in leaf_attach_labels.iter().enumerate() {
            let chip_hover = p.c(&p.bg_hover);
            let att_text = att.clone();
            let rm_leaf_id = props.leaf_id.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("attach-chip-{}-{}", props.leaf_id, idx)))
                    .max_w(px(220.))
                    .h(px(22.))
                    .px_1p5()
                    .rounded(px(4.))
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        icon(
                            if matches!(att.to_lowercase().rsplit('.').next(), Some("png" | "jpg" | "jpeg" | "webp" | "gif")) {
                                "image"
                            } else {
                                "paperclip"
                            },
                            11.0,
                            p.c(&p.text_muted),
                        ),
                    )
                    .child(
                        div()
                            .max_w(px(160.))
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(p.c(&p.text_secondary))
                            .child(att_text.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("attach-remove-{}-{}", props.leaf_id, idx)))
                            .w(px(16.))
                            .h(px(16.))
                            .rounded(px(3.))
                            .hover(move |s| s.bg(chip_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_attachment_for_leaf(&rm_leaf_id, idx, cx);
                            }))
                            .child(icon("x", 10.0, p.c(&p.text_muted))),
                    ),
            );
        }
        card = card.child(row);
    }

    // ---- 3. Input row + send/stop button ----
    let paste_leaf_id = props.leaf_id.clone();
    let textarea_el = Textarea::new(&leaf_input)
        .appearance(false)
        .bordered(false)
        .w_full()
        .min_h(px(36.))
        .text_size(px(13.))
        .on_paste(move |item, _window, app_cx| {
            crate::components::paste_attachments::handle_textarea_paste(&paste_leaf_id, item, app_cx)
        });

    let send_leaf_c = props.leaf_id.clone();
    let stop_leaf_c = props.leaf_id.clone();
    let stop_agent_c = props.agent_idx;
    let accent = p.c(&p.accent);
    let send_btn = div()
        .id(SharedString::from(format!("composer-send-btn-{}", send_leaf_c)))
        .w(px(28.))
        .h(px(28.))
        .flex_shrink_0()
        .rounded(px(6.))
        .bg(accent)
        .opacity(0.9)
        .hover(move |s| s.opacity(1.0))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .on_click(cx.listener(move |this, _, window, cx| {
            let leaf_input = this.ensure_composer_input_for_leaf(&send_leaf_c, window, cx);
            submit_leaf_input(this, &leaf_input, &send_leaf_c, window, cx);
            if this.last_prompt_send_accepted {
                this.clear_attachments_for_leaf(&send_leaf_c);
                leaf_input.update(cx, |st, cx| {
                    st.focus(window, cx);
                });
            }
            cx.notify();
        }))
        .child(icon("send", 13.0, p.c(&p.bg_base)));

    let action_btns = if props.is_running {
        let stop_hover_bg = p.c(&p.bg_hover);
        let stop_btn = div()
            .id(SharedString::from(format!("composer-stop-btn-{}", stop_leaf_c)))
            .w(px(28.))
            .h(px(28.))
            .flex_shrink_0()
            .rounded(px(6.))
            .bg(p.c(&p.bg_active))
            .hover(move |s| s.bg(stop_hover_bg))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.abort_agent(stop_agent_c, cx);
            }))
            .child(icon("square", 12.0, p.c(&p.text_primary)));
        div()
            .flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .child(stop_btn)
            .child(send_btn)
    } else {
        div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .child(send_btn)
    };

    let input_row = div()
        .w_full()
        .min_h(px(40.))
        .px_2p5()
        .pb_2()
        .pt_0p5()
        .flex()
        .items_end()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(textarea_el),
        )
        .child(action_btns);

    let drop_leaf_id = props.leaf_id.clone();
    card = card
        .can_drop(|any, _w, _cx| any.is::<gpui_kit::ExternalPaths>())
        .on_drop(move |paths: &gpui_kit::ExternalPaths, _w, app_cx| {
            crate::components::paste_attachments::handle_external_drop(&drop_leaf_id, paths, app_cx);
        })
        .child(input_row);

    // ---- Pending Queue / Steer prompts panel (above input row) ----
    let queue_sid_hint = crate::components::queue_panel::sid_for_slot(props.agent_idx);
    let queue_panel_el = crate::components::queue_panel::render_queue_panel_for_leaf(&props.leaf_id, props.agent_idx, queue_sid_hint, p, cx);

    // ---- Slash completion menu (float above the composer card) ----
    let outer_agent_idx = props.agent_idx;
    let cap_leaf_id = props.leaf_id.clone();
    let up_leaf_id = props.leaf_id.clone();
    let down_leaf_id = props.leaf_id.clone();
    let esc_leaf_id = props.leaf_id.clone();
    let tab_act_leaf_id = props.leaf_id.clone();
    let tab_key_leaf_id = props.leaf_id.clone();
    let mut outer = div()
        .id(SharedString::from(format!("composer-root-{}", props.leaf_id)))
        .w_full()
        .relative()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, window, cx| {
            this.focus_composer_agent_in_window(outer_agent_idx, window, cx);
        }))
        .capture_action(cx.listener(move |this, _: &gpui_kit::component::input::OutdentInline, _w, cx| {
            if try_cycle_thinking_for_composer_leaf(this, &tab_act_leaf_id, outer_agent_idx, cx) {
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .capture_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            let is_shift_tab = !ks.modifiers.control
                && !ks.modifiers.alt
                && !ks.modifiers.platform
                && ((ks.modifiers.shift && ks.key.eq_ignore_ascii_case("tab"))
                    || ks.key.eq_ignore_ascii_case("backtab"));
            if is_shift_tab && try_cycle_thinking_for_composer_leaf(this, &tab_key_leaf_id, outer_agent_idx, cx) {
                cx.stop_propagation();
            }
        }))
        .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            let alt_s = ks.modifiers.alt
                && !ks.modifiers.control
                && !ks.modifiers.shift
                && !ks.modifiers.platform
                && ks.key.eq_ignore_ascii_case("s");
            let sec_shift_s = ks.modifiers.secondary(cx)
                && ks.modifiers.shift
                && !ks.modifiers.alt
                && ks.key.eq_ignore_ascii_case("s");
            if alt_s || sec_shift_s {
                let next = cycle_delivery_mode();
                this.bridge_state_label = format!("Delivery mode: {}", delivery_mode_short_label(next));
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .capture_action(cx.listener(move |this, _: &Enter, window, cx| {
            if crate::components::model_selector::is_model_selector_open() { cx.propagate(); return; }
            let leaf_input = input_entity_for_leaf(&cap_leaf_id, outer_agent_idx, &this.composer, cx);
            let text = leaf_input.read(cx).value().to_string();
            if let Some((q, entries)) = slash_matches(&text) {
                if !entries.is_empty() && menu_is_open_for_leaf(&cap_leaf_id, &text, &entries) {
                    let idx = slash_menu_selected_for(&cap_leaf_id, entries.len());
                    let entry = &entries[idx];
                    let is_exact_match = entry.name.eq_ignore_ascii_case(&q) || text.contains(char::is_whitespace);
                    if is_exact_match {
                        cx.propagate();
                        return;
                    }
                    let name = entry.name.clone();
                    choose_slash_command_for(this, &leaf_input, &name, window, cx);
                    cx.stop_propagation();
                    return;
                }
            }
            // Normal text or non-menu slash input: propagate Enter so Textarea submits via PressEnter
            cx.propagate();
        }))
        .capture_action(cx.listener(move |this, _: &MoveUp, window, cx| {
            if crate::components::model_selector::is_model_selector_open() { return; }
            let leaf_input = input_entity_for_leaf(&up_leaf_id, outer_agent_idx, &this.composer, cx);
            let (text, cursor_off) = {
                let st = leaf_input.read(cx);
                (st.value().to_string(), st.cursor())
            };
            // Slash menu open -> arrows navigate slash menu, never prompt history.
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open_for_leaf(&up_leaf_id, &text, &entries) && !entries.is_empty() {
                    let len = entries.len();
                    let cur = slash_menu_selected_for(&up_leaf_id, len);
                    set_slash_menu_selected(&up_leaf_id, (cur + len - 1) % len);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
            }
            // Only resolve target agent if session list has entries (avoid borrowing during empty state).
            let target_agent = this.bound_agent(&up_leaf_id, outer_agent_idx).min(this.sessions.len().saturating_sub(1));
            let entries = history_entries_for_agent(this, target_agent);
            let at_first_line = crate::components::composer_history::cursor_is_on_first_line(&text, cursor_off);
            if let Some((chosen, _)) = crate::components::composer_history::history_step_up(&up_leaf_id, &entries, &text, at_first_line) {
                apply_history_text_to_input(&leaf_input, &chosen, window, cx);
                this.composer_drafts.insert(up_leaf_id.clone(), chosen);
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .capture_action(cx.listener(move |this, _: &MoveDown, window, cx| {
            if crate::components::model_selector::is_model_selector_open() { return; }
            let leaf_input = input_entity_for_leaf(&down_leaf_id, outer_agent_idx, &this.composer, cx);
            let text = leaf_input.read(cx).value().to_string();
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open_for_leaf(&down_leaf_id, &text, &entries) && !entries.is_empty() {
                    let len = entries.len();
                    let cur = slash_menu_selected_for(&down_leaf_id, len);
                    set_slash_menu_selected(&down_leaf_id, (cur + 1) % len);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
            }
            let target_agent = this.bound_agent(&down_leaf_id, outer_agent_idx).min(this.sessions.len().saturating_sub(1));
            let entries = history_entries_for_agent(this, target_agent);
            if let Some((next_text, _)) = crate::components::composer_history::history_step_down(&down_leaf_id, &entries) {
                apply_history_text_to_input(&leaf_input, &next_text, window, cx);
                this.composer_drafts.insert(down_leaf_id.clone(), next_text);
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .capture_action(cx.listener(move |this, _: &Escape, window, cx| {
            if crate::ui_orchestrator::any_modal_overlay_open_for_app(this) {
                cx.propagate();
                return;
            }
            if MODEL_DROPDOWN_OPEN.with(|open| open.get())
                || crate::components::model_selector::is_model_selector_open()
            {
                close_model_dropdown_state();
                if this.open_dropdown.as_deref() == Some("composer-model") {
                    this.open_dropdown = None;
                }
                cx.notify();
                cx.stop_propagation();
                return;
            }
            let leaf_input = input_entity_for_leaf(&esc_leaf_id, outer_agent_idx, &this.composer, cx);
            let text = leaf_input.read(cx).value().to_string();
            let mut handled = false;
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open_for_leaf(&esc_leaf_id, &text, &entries) {
                    dismiss_slash_menu_for(&esc_leaf_id, &text);
                    cx.notify();
                    cx.stop_propagation();
                    handled = true;
                }
            }
            if !handled {
                if let Some(draft) = crate::components::composer_history::cancel_history_browse(&esc_leaf_id) {
                    apply_history_text_to_input(&leaf_input, &draft, window, cx);
                    this.composer_drafts.insert(esc_leaf_id.clone(), draft);
                    handled = true;
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            if !handled && this.py_mode {
                this.py_mode = false;
                cx.stop_propagation();
                cx.notify();
            }
        }));

    let mut card_shell = div().w_full().relative().flex().flex_col().child(card);
    let queue_above_card = true;
    let _ = queue_above_card;

    if is_menu_open {
        let total = entries_all.len();
        let window_start = if selected_idx >= SLASH_PAGE_SIZE {
            selected_idx + 1 - SLASH_PAGE_SIZE
        } else {
            0
        };
        let window_end = (window_start + SLASH_PAGE_SIZE).min(total);

        let mut menu = div()
            .w_full()
            .mb_1p5()
            .p_1()
            .rounded(px(6.))
            .bg(p.c(&p.bg_elevated))
            .border_1()
            .border_color(p.c(&p.border_strong))
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(1.));

        for (local_i, entry) in entries_all[window_start..window_end].iter().enumerate() {
            let abs_idx = window_start + local_i;
            menu = menu.child(command_label_row(
                p,
                query_str,
                entry,
                abs_idx == selected_idx,
                abs_idx,
                &leaf_input,
                cx,
            ));
        }

        outer = outer.child(menu);
    }

    if model_dropdown_open {
        let popover = crate::components::model_selector::render_model_selector_popover_for_leaf(
            Some(props.leaf_id.as_str()),
            crate::components::model_selector::POPOVER_WIDTH,
            &props.model_name,
            p,
            cx,
        );
        card_shell = card_shell.child(popover);
    }

    outer = outer.children(queue_panel_el).child(card_shell);
    outer.into_any_element()
}



/// Compact clickable pill showing the active delivery mode (Steer vs Queue) for streaming turns.
pub fn delivery_mode_badge(
    props: &ComposerProps,
    p: &ThemePalette,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> AnyElement {
    let mode = current_delivery_mode();
    let is_steer = mode == "steer";
    let label = delivery_mode_short_label(mode);
    let accent = p.c(&p.accent);
    let idle_bg = p.c(&p.bg_hover);
    let idle_fg = p.c(&p.text_secondary);
    let bg = if is_steer { accent.opacity(0.18) } else { idle_bg };
    let fg = if is_steer { accent } else { idle_fg };
    let delivery_shortcut = if cfg!(target_os = "macos") {
        format!("{} / {}", crate::platform::fmt_shortcut("Ctrl+Shift+S"), crate::platform::fmt_shortcut("Alt+S"))
    } else {
        crate::platform::fmt_shortcut("Alt+S")
    };
    let tooltip_text: SharedString = format!(
        "Prompt delivery while agent is running: {} (click to switch, {}, or /steer /queue)",
        if is_steer { "Steer (interrupt current turn)" } else { "Queue (follow up after current turn)" },
        delivery_shortcut,
    )
    .into();
    let mut el = div()
        .id(SharedString::from(format!("composer-delivery-mode-{}", props.leaf_id)))
        .h(px(22.))
        .px(px(7.))
        .rounded(px(4.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .bg(bg)
        .text_size(px(11.))
        .text_color(fg)
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            let next = cycle_delivery_mode();
            this.bridge_state_label = format!(
                "Delivery mode: {} ({})",
                delivery_mode_short_label(next),
                if next == "steer" { "interrupt now" } else { "queue after turn" }
            );
            cx.notify();
        }))
        .child(label);
    el = el.tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tooltip_text.clone()).build(window, cx));
    el.into_any_element()
}

fn format_file_picker_error_notice(err: &str) -> (String, String) {
    let trimmed = err.trim();
    let reason = if trimmed.is_empty() { "unknown error" } else { trimmed };
    let log_detail = format!(
        "Attachment file picker failed (on Linux, ensure xdg-desktop-portal is running; drag-and-drop and clipboard paste remain available): {}",
        reason
    );
    let short_reason = if reason.chars().count() > 80 {
        let head: String = reason.chars().take(77).collect();
        format!("{}...", head)
    } else {
        reason.to_string()
    };
    let ui_status = format!("File picker unavailable: {} (try drag-and-drop or paste)", short_reason);
    (log_detail, ui_status)
}

#[cfg(test)]
mod delivery_mode_tests {
    use super::{
        current_delivery_mode, cycle_delivery_mode, delivery_mode_short_label,
        format_file_picker_error_notice, normalize_delivery_mode, set_delivery_mode,
    };

    #[test]
    fn delivery_mode_switching_and_normalization() {
        assert_eq!(set_delivery_mode("steer"), true);
        assert_eq!(current_delivery_mode(), "steer");
        assert_eq!(delivery_mode_short_label(current_delivery_mode()), "Steer");

        assert_eq!(cycle_delivery_mode(), "followUp");
        assert_eq!(current_delivery_mode(), "followUp");
        assert_eq!(delivery_mode_short_label(current_delivery_mode()), "Queue");

        assert_eq!(cycle_delivery_mode(), "steer");
        assert_eq!(current_delivery_mode(), "steer");

        assert_eq!(set_delivery_mode("queue"), true);
        assert_eq!(current_delivery_mode(), "followUp");
        assert_eq!(set_delivery_mode("bogus"), false);
        assert_eq!(current_delivery_mode(), "followUp");
        assert_eq!(normalize_delivery_mode("followUp"), Some("followUp"));
        assert_eq!(normalize_delivery_mode("steer"), Some("steer"));

        assert!(set_delivery_mode("steer"));
    }

    #[test]
    fn file_picker_error_notice_formats_and_truncates_utf8_safely() {
        let (log, ui) = format_file_picker_error_notice("org.freedesktop.portal.Desktop not found");
        assert!(log.contains("xdg-desktop-portal"));
        assert!(log.contains("org.freedesktop.portal.Desktop not found"));
        assert!(ui.contains("File picker unavailable"));
        assert!(ui.contains("drag-and-drop"));

        let (empty_log, empty_ui) = format_file_picker_error_notice("   ");
        assert!(empty_log.contains("unknown error"));
        assert!(empty_ui.contains("unknown error"));

        let long_cjk = "门户服务错误".repeat(25);
        let (_, truncated_ui) = format_file_picker_error_notice(&long_cjk);
        assert!(truncated_ui.contains("..."));
    }

    #[test]
    fn split_case_insensitive_prefix_safe_on_unicode_length_changes() {
        use super::split_case_insensitive_prefix;
        let (p1, r1) = split_case_insensitive_prefix("İstanbul", "i\u{307}st");
        assert_eq!(p1, "İst");
        assert_eq!(r1, "anbul");

        let (p2, r2) = split_case_insensitive_prefix("Kelvin", "kel");
        assert_eq!(p2, "Kel");
        assert_eq!(r2, "vin");

        let (p3, r3) = split_case_insensitive_prefix("Ⱦest", "ⱦe");
        assert_eq!(p3, "Ⱦe");
        assert_eq!(r3, "st");

        let (p4, r4) = split_case_insensitive_prefix("compact", "COM");
        assert_eq!(p4, "com");
        assert_eq!(r4, "pact");

        let (p5, r5) = split_case_insensitive_prefix("İstanbul", "xyz");
        assert_eq!(p5, "");
        assert_eq!(r5, "İstanbul");
    }
}

#[cfg(all(test, feature = "test-support"))]
#[path = "composer_crash_tests.rs"]
mod composer_crash_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "composer_history_tests.rs"]
mod composer_history_tests;
