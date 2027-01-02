#[path = "components/chat_virtualizer.rs"]
pub(crate) mod chat_virtualizer;

use crate::icons::icon;

use crate::components::pane_local_state as pls;

fn conv_scroll_handle_for(leaf_id: &str) -> ScrollHandle {
    pls::scroll_handle_for(leaf_id)
}

thread_local! {
    /// Active focused pane `(leaf_id, focus_agent_idx_snapshot)` so at most one pane
    /// (conversation or tool pane) shows the active focus border at a time.
    static FOCUSED_LEAF_STATE: std::cell::RefCell<Option<(String, usize)>> =
        const { std::cell::RefCell::new(None) };
    /// Per-leaf scroll-to-bottom pill state `(downward_wheel_dismissed, last_off_y)`.
    static SCROLL_PILL_STATE: std::cell::RefCell<std::collections::HashMap<String, (bool, f32)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub(crate) fn set_focused_leaf_state(leaf_id: &str, focus_agent_idx: usize) -> bool {
    FOCUSED_LEAF_STATE.with(|f| {
        let mut guard = f.borrow_mut();
        let changed = guard.as_ref().map(|(id, idx)| id != leaf_id || *idx != focus_agent_idx).unwrap_or(true);
        *guard = Some((leaf_id.to_string(), focus_agent_idx));
        changed
    })
}

pub(crate) fn resolve_focused_leaf_id(app: &PrimeAgentApp) -> Option<String> {
    let tree = app.bundle.trees.get(app.preset_idx)?;
    let live_ids = crate::tile_ops::all_leaf_ids(tree);
    if let Some(ref open_id) = app.open_dropdown {
        if live_ids.iter().any(|id| id == open_id) {
            return Some(open_id.clone());
        }
    }
    if let Some((fid, saved_agent_idx)) = FOCUSED_LEAF_STATE.with(|f| f.borrow().clone()) {
        if saved_agent_idx == app.focus_agent_idx && live_ids.iter().any(|id| id == &fid) {
            return Some(fid);
        }
    }
    let mut convs: Vec<(String, usize)> = Vec::new();
    collect_conversation_leaves(tree, &mut convs);
    if let Some((id, _)) = convs.iter().find(|(id, idx)| app.bound_agent(id, *idx) == app.focus_agent_idx) {
        return Some(id.clone());
    }
    first_conversation_leaf_of(tree).or_else(|| live_ids.into_iter().next())
}

fn get_scroll_pill_state(leaf_id: &str) -> (bool, f32) {
    SCROLL_PILL_STATE.with(|m| m.borrow().get(leaf_id).copied().unwrap_or((false, 0.0)))
}

fn set_scroll_pill_state(leaf_id: &str, dismissed: bool, last_off_y: f32) {
    SCROLL_PILL_STATE.with(|m| {
        m.borrow_mut().insert(leaf_id.to_string(), (dismissed, last_off_y));
    });
}

fn set_downward_dismissed(leaf_id: &str, dismissed: bool) {
    SCROLL_PILL_STATE.with(|m| {
        let mut map = m.borrow_mut();
        let entry = map.entry(leaf_id.to_string()).or_insert((false, 0.0));
        entry.0 = dismissed;
    });
}

/// Compute whether the viewport is currently at (or very near) the bottom of the content.

#[allow(dead_code)]
pub fn debug_scroll_metrics(leaf_id: &str) -> (f32, f32, bool) {
    let h = conv_scroll_handle_for(leaf_id);
    let fy = pls::scroll_follow_bottom(leaf_id);
    (f32::from(h.offset().y), f32::from(h.max_offset().y), fy)
}

use std::collections::HashSet;
use gpui_kit::ScrollHandle;

use crate::components::scroll_scope::{scroll_id, scroll_id_2, ScopedScrollableElement};
use gpui_kit::{prelude::*, div, px, Context, AnyElement, IntoElement, SharedString, FontWeight};
use crate::state::{PrimeAgentApp, TileNode, PaneType};
use crate::components::cards;
use crate::components::types::ComposerProps;
use crate::mock::{AgentRole, AgentStatus, Block};

#[allow(dead_code)]
pub fn render_node(app: &PrimeAgentApp, node: &TileNode, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let p = app.theme().clone();
    let gap_px = app.pane_dock.gap_px;
    crate::components::pane_dock::view::render_tree_with_leaf(
        node,
        gap_px,
        &p,
        cx,
        &|leaf_node: &TileNode, lcx: &mut Context<PrimeAgentApp>| {
            if let TileNode::Leaf { id, pane_type, agent_idx } = leaf_node {
                render_leaf(app, id, pane_type, *agent_idx, lcx).into_any_element()
            } else {
                unreachable!()
            }
        },
    )
}

#[allow(dead_code)]
pub(crate) fn render_node_at_path(app: &PrimeAgentApp, node: &TileNode, _current_path: &[usize], cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    render_node(app, node, cx)
}

pub(crate) fn render_leaf(app: &PrimeAgentApp, id: &str, pane_type: &PaneType, default_agent: usize, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    let p = app.theme().clone();
    let bound_idx = app.bound_agent(id, default_agent);
    let is_conv = matches!(pane_type, PaneType::Conversation);

    use crate::components::pane_frame::{self, PaneFrameProps};

    let tool_tabs = crate::agent_gui::tool_tabs_for_leaf(app, pane_type);
    let active_tab = app.leaf_tool_tabs.get(id).copied().unwrap_or_else(|| {
        tool_tabs.iter().position(|t| t.pane_type == *pane_type).unwrap_or(0)
    });
    let effective_pt = if !is_conv {
        tool_tabs.get(active_tab).map(|t| t.pane_type.clone()).unwrap_or(pane_type.clone())
    } else { pane_type.clone() };

    // Unlocked tool slots follow the focused agent; conversation slots and locked tool slots use their bound agent.
    let base_idx = if !is_conv && !app.locked_leaves.contains(id) {
        app.focus_agent_idx
    } else {
        bound_idx
    };
    let desired_idx = if !is_conv {
        crate::components::tool_link_badge::resolve_tool_agent(app, id, base_idx)
    } else {
        base_idx
    };
    let agent_idx = if app.sessions.is_empty() { desired_idx } else { desired_idx.min(app.sessions.len() - 1) };
    let bound_session = app.sessions.get(agent_idx).or_else(|| app.sessions.first());
    let effective_agent_idx = bound_session
        .and_then(|target| app.sessions.iter().position(|s| std::ptr::eq(s, target)))
        .unwrap_or(agent_idx);
    // Exactly one pane (conversation OR tool pane) receives the active focus highlight at a time.
    let main_conv_leaf = app.bundle.trees.get(app.preset_idx).and_then(first_conversation_leaf_of);
    let active_focused_leaf = resolve_focused_leaf_id(app);
    let is_focused = active_focused_leaf.as_deref() == Some(id);

    let props = PaneFrameProps {
        leaf_id: id.to_string(),
        pane_type: effective_pt.clone(),
        agent_idx: effective_agent_idx,
        is_focused,
        locked: app.locked_leaves.contains(id),
        tool_tabs,
        active_tool_tab: active_tab,
        dropdown_open: app.open_dropdown.as_deref() == Some(id),
    };
    let sel_id = id.to_string();
    let radius = pane_frame::pane_radius_px();
    let focus_leaf_id = id.to_string();
    let focus_is_conv = is_conv;
    let focus_eff_idx = effective_agent_idx;

    let mut pane = div().id(SharedString::from(format!("leaf-{}", id)))
        .h_full().min_w_0().min_h_0().overflow_hidden()
        .bg(p.pane_bg()).rounded(px(radius)).border_1()
        .border_color(pane_frame::pane_border_color(&p, is_focused))
        .debug_selector(move || sel_id.clone())
        .capture_any_mouse_down(cx.listener(move |this, _ev: &gpui_kit::MouseDownEvent, _w, cx| {
            let mut changed = false;
            if focus_is_conv && focus_eff_idx < this.sessions.len() && this.focus_agent_idx != focus_eff_idx {
                let prev_idx = this.focus_agent_idx;
                this.focus_agent_idx = focus_eff_idx;
                crate::state::MOUSE_COMPOSER_TARGET.with(|c| c.set(None));
                this.composer_target_agent = None;
                this.sync_focused_session_mirror_on_switch(prev_idx, focus_eff_idx);
                if let Some(sid) = this.session_id_for_agent(focus_eff_idx) {
                    this.active_session_id = Some(sid.clone());
                    if this.sessions[focus_eff_idx].available_thinking_levels.is_none() && this.is_bridge_connected() {
                        crate::bridge_state::request_state_refresh_for_sid(this, Some(&sid));
                    }
                }
                changed = true;
            }
            if set_focused_leaf_state(&focus_leaf_id, this.focus_agent_idx) {
                changed = true;
            }
            if changed {
                cx.notify();
            }
        }))
        .flex().flex_col()
        .child(pane_frame::render_pane_header(app, &props, cx));

    if matches!(effective_pt, PaneType::Conversation) {
        let stream: AnyElement = match bound_session {
            Some(s) if !s.blocks.is_empty() => {
                render_conversation_blocks(app, id, effective_agent_idx, cx).into_any_element()
            }
            _ => {
                let show_optimistic_loading = is_focused || main_conv_leaf.as_deref() == Some(id);
                if show_optimistic_loading {
                    if let Some(notice) = crate::components::sidebar::optimistic_saved_open_notice() {
                        crate::components::session_loading_view::render_session_loading_view(
                            &notice.name, notice.error.as_deref(), notice.started_at.elapsed().as_secs(), &p,
                        )
                    } else if let Some(ld) = app.session_loading.as_ref().filter(|l| l.agent_idx == effective_agent_idx) {
                        crate::components::session_loading_view::render_session_loading_view(
                            &ld.target_label, ld.error.as_deref(), ld.started_at.elapsed().as_secs(), &p,
                        )
                    } else {
                        render_conversation_empty_state(app).into_any_element()
                    }
                } else {
                    render_conversation_empty_state(app).into_any_element()
                }
            }
        };
        let ctx_percent = bound_session.and_then(|s| s.ctx_percent);
        let model_name = bound_session
            .map(|s| s.model.clone())
            .filter(|m| !m.is_empty() && m != "...")
            .unwrap_or_else(|| {
                if app.model_name != "..." { app.model_name.clone() } else { String::new() }
            });
        let is_running = bound_session
            .map(|s| matches!(s.status, AgentStatus::Running))
            .unwrap_or(false);
        let thinking_level = app.resolved_thinking_level_for_agent(effective_agent_idx);
        let available_thinking_levels = app.resolved_thinking_levels_for_agent(effective_agent_idx);
        let props_c = ComposerProps {
            leaf_id: id.to_string(),
            agent_idx: effective_agent_idx,
            model_name,
            thinking_level,
            available_thinking_levels,
            ctx_percent: if app.context_visible { ctx_percent } else { None },
            py_mode: app.py_mode,
            is_running,
            attachments: app.attachments.clone(),
            placeholder: "Message agent...  /  type / for commands".into(),
        };
        crate::components::composer::set_rendering_composer_target(id, effective_agent_idx);
        crate::components::composer::sync_composer_render_cache(&app.available_models);
        pane = pane
            .child(
                div().flex_1().w_full().min_w_0().min_h_0().flex().flex_col().overflow_hidden()
                    .when(crate::components::chat_search::chat_search_is_open(id), |d| d.child(div().px_2p5().pt(px(8.)).child(crate::components::chat_search::render_chat_search_bar(app, id, &app.sessions.get(effective_agent_idx).map(|s| s.blocks.as_slice()).unwrap_or(&[]), &p, cx))))
                    .child(div().flex_1().w_full().min_w_0().min_h_0().overflow_hidden().child(stream))
            )
            .when_some(crate::components::activity_status::render_activity_status_strip(effective_agent_idx, &p), |d, strip| d.child(strip))
            .child(crate::components::composer::render_composer(&p, &props_c, &app.composer, cx));
    } else {
        let body: AnyElement = match effective_pt {
            PaneType::Inspect => crate::components::inspect::render_inspect_for_agent(app, effective_agent_idx, cx).into_any_element(),
            PaneType::Trace => crate::components::trace_panel::render_trace_panel(app, effective_agent_idx, &p, cx),
            PaneType::Graph => crate::components::agent_graph_canvas::render_agent_graph_canvas(app, effective_agent_idx, &p, cx),
            PaneType::Widget => crate::agent_gui::render_widgets_tab_readonly(app, cx),
            PaneType::Conversation => div().into_any_element(),
        };
        pane = pane.child(div().flex_1().w_full().min_h_0().overflow_hidden().child(body));
    }
    pane
}

fn render_conversation_empty_state(app: &PrimeAgentApp) -> impl IntoElement {
    let p = app.theme();
    let connected = app.bridge_connected;
    let title = if connected { "Ready" } else { "Connecting to Prime Agent daemon..." };
    let subtitle = if connected {
        "Type a message below or /py <code> to run Python in this agent kernel"
    } else {
        "Sessions and messages will appear once the daemon bridge is ready"
    };
    div()
        .id("conversation-empty-state")
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .px_6()
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.c(&p.text_secondary))
                .child(title),
        )
        .child(
            div()
                .max_w(px(360.))
                .text_center()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_muted))
                .child(subtitle),
        )
}

impl PrimeAgentApp {
    pub fn bound_agent(&self, id: &str, default_idx: usize) -> usize {
        self.bindings.get(id).copied().unwrap_or(default_idx)
    }
}

thread_local! {
    static HISTORY_RENDER_BUDGET: std::cell::RefCell<std::collections::HashMap<String, usize>> = std::cell::RefCell::new(std::collections::HashMap::new());
}
const DEFAULT_HISTORY_RENDER_BLOCKS: usize = 500;

thread_local! {
    static SELECTION_NAV_SIG: std::cell::RefCell<std::collections::HashMap<String, (String, usize, usize)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

thread_local! {
    static RENDERED_BLOCK_COUNTER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LAST_BUILT_BLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Number of blocks instantiated during the most recent `render_conversation_blocks` call.
#[allow(dead_code)]
pub fn debug_last_built_block_count() -> usize {
    LAST_BUILT_BLOCKS.with(|c| c.get())
}
#[cfg(feature = "test-support")]
thread_local! {
    static LEGACY_WINDOW_OVERRIDE_FOR_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(feature = "test-support")]
#[allow(dead_code)]
pub fn set_legacy_window_override_for_test(n: usize) {
    LEGACY_WINDOW_OVERRIDE_FOR_TEST.with(|c| c.set(n));
}

fn render_budget_for_leaf(leaf_id: &str) -> usize {
    HISTORY_RENDER_BUDGET.with(|m| m.borrow().get(leaf_id).copied().unwrap_or(DEFAULT_HISTORY_RENDER_BLOCKS))
}

/// Build a session-scoped block UI state key so switching sessions in the same pane
/// never bleeds expand/collapse/rich-value state across sessions.
pub(crate) fn block_ui_state_key(session_key: &str, leaf_id: &str, b_idx: usize) -> String {
    format!("{}:{}:{}", session_key, leaf_id, b_idx)
}

/// Returns `true` if `blocks[idx]` is a user-attached `Block::ImageCard { caption: "Attached image", .. }`
/// that belongs to an immediately preceding `Block::UserText` (possibly separated by other attached images)
/// and therefore renders inside that `UserText` bubble rather than as a standalone image row.
pub(crate) fn is_user_attached_image_block(blocks: &[Block], idx: usize) -> bool {
    let Some(Block::ImageCard { caption, .. }) = blocks.get(idx) else {
        return false;
    };
    if caption != "Attached image" {
        return false;
    }
    let mut cur = idx;
    while cur > 0 {
        cur -= 1;
        match &blocks[cur] {
            Block::ImageCard { caption: c, .. } if c == "Attached image" => continue,
            Block::UserText { .. } => return true,
            _ => return false,
        }
    }
    false
}

fn spawn_dedup_key(child_name: &str, child_agent_idx: usize) -> String {
    if !child_name.trim().is_empty() {
        format!("name:{}", child_name.trim())
    } else {
        format!("idx:{}", child_agent_idx)
    }
}

/// Compute initial height estimate for block `idx`, returning `0.0` for hidden/deduplicated/consumed blocks
/// so `HeightModel` does not inflate scroll offsets with phantom height.
pub(crate) fn estimate_block_height(
    blocks: &[Block],
    idx: usize,
    show_thinking: bool,
    seen_spawns: &mut std::collections::HashSet<String>,
) -> f32 {
    let Some(b) = blocks.get(idx) else { return 0.0; };
    match b {
        Block::Thinking { text } => {
            if !show_thinking {
                0.0
            } else {
                chat_virtualizer::default_estimate_for_kind(false, true, false, text.len())
            }
        }
        Block::AssistantText { text } => {
            if text.starts_with("[thinking] ") && !show_thinking {
                0.0
            } else {
                chat_virtualizer::default_estimate_for_kind(false, false, false, text.len())
            }
        }
        Block::Spawn { child_name, child_agent_idx, .. } => {
            if !seen_spawns.insert(spawn_dedup_key(child_name, *child_agent_idx)) {
                0.0
            } else {
                chat_virtualizer::default_estimate_for_kind(false, false, false, 120)
            }
        }
        Block::ImageCard { .. } => {
            if is_user_attached_image_block(blocks, idx) {
                0.0
            } else {
                // Standalone ImageCards are deferred into `pending_imgs` and flushed on the next
                // non-ImageCard block or at the end of the loop; their own slot wrapper is empty (0px).
                0.0
            }
        }
        Block::CodeCell { .. } => chat_virtualizer::default_estimate_for_kind(true, false, false, 0),
        Block::UserText { text, .. } => chat_virtualizer::default_estimate_for_kind(false, false, true, text.len()),
        Block::ErrorCard { kind, title, message, detail, .. } => {
            crate::components::error_card::estimate_error_card_height(kind, title, message, detail, false)
        }
        _ => chat_virtualizer::default_estimate_for_kind(false, false, false, 120),
    }
}

pub(crate) fn render_conversation_blocks(app: &PrimeAgentApp, leaf_id: &str, agent_idx: usize, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    if let Some(sid) = app.session_id_for_agent(agent_idx) {
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(cache) = ctrl.session_list_cache.lock() {
                if let Some(cwd_str) = cache.get(&sid).and_then(|s| s.get("cwd")).and_then(|c| c.as_str()) {
                    if !cwd_str.is_empty() { crate::components::path_pills::set_workspace_root_hint(cwd_str); }
                }
            }
        }
    }
    let p = app.theme().clone();
    let verbosity = pls::effective_verbosity_for(leaf_id, app.verbosity);
    if let Some(ld) = app.session_loading.as_ref().filter(|l| l.agent_idx == agent_idx) {
        let empty_or_stream = app.sessions.get(agent_idx).map(|s| s.blocks.is_empty()).unwrap_or(true);
        if empty_or_stream || ld.error.is_some() {
            let elapsed = ld.started_at.elapsed().as_secs();
            return crate::components::session_loading_view::render_session_loading_view(
                &ld.target_label, ld.error.as_deref(), elapsed, &p,
            );
        }
    }
    let Some(s) = app.sessions.get(agent_idx) else {
        if let Some(ld) = app.session_loading.as_ref().filter(|l| l.agent_idx == agent_idx) {
            return crate::components::session_loading_view::render_session_loading_view(
                &ld.target_label, ld.error.as_deref(), ld.started_at.elapsed().as_secs(), &p,
            );
        }
        return render_conversation_empty_state(app).into_any_element();
    };

    const COL_GAP_PX: f32 = 14.0;
    let session_key = app
        .session_id_for_agent(agent_idx)
        .filter(|id| !id.is_empty())
        .map(|id| id.replace(':', "_"))
        .unwrap_or_else(|| format!("s{}", agent_idx));

    let mut col = div().w_full().px_4().py_3p5().flex().flex_col().gap_3p5();
    let mut pending_imgs: Vec<gpui_kit::AnyElement> = Vec::new();

    let total_blocks = s.blocks.len();
    let handle = conv_scroll_handle_for(leaf_id);
    let _budget_compat = render_budget_for_leaf(leaf_id);

    // Keep `CS_UI` match indices populated against the FULL global block list so
    // `active_selected_match_for_leaf` returns an exact global `b_idx` even for off-screen matches.
    let search_open = crate::components::chat_search::chat_search_is_open(leaf_id);
    let search_query = if search_open {
        let q = crate::components::chat_search::active_search_query_for_leaf(leaf_id);
        crate::components::chat_search::compute_matches_for_leaf(leaf_id, &s.blocks);
        q
    } else { String::new() };
    let has_active_search = search_open && !search_query.trim().is_empty();
    let sel_b_idx = if has_active_search {
        crate::components::chat_search::active_selected_match_for_leaf(leaf_id)
    } else { None };

    chat_virtualizer::with_leaf_state(leaf_id, |st| {
        st.sync_session(
            &session_key,
            verbosity.show_thinking(),
            total_blocks,
            chat_virtualizer::DEFAULT_BLOCK_HEIGHT,
            COL_GAP_PX,
        );
        if let Some(m) = st.model.as_mut() {
            let mut seen_est_spawns: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (i, b) in s.blocks.iter().enumerate() {
                if m.is_measured(i) {
                    // Still track spawn dedup keys across measured blocks so later unmeasured duplicates estimate 0px.
                    if let Block::Spawn { child_name, child_agent_idx, .. } = b {
                        seen_est_spawns.insert(spawn_dedup_key(child_name, *child_agent_idx));
                    }
                    continue;
                }
                let est = estimate_block_height(&s.blocks, i, verbosity.show_thinking(), &mut seen_est_spawns);
                m.set_estimate(i, est);
            }
        }
    });

    let live_vh = f32::from(handle.bounds().size.height);
    let viewport_h = if live_vh > 32.0 {
        chat_virtualizer::with_leaf_state(leaf_id, |st| st.viewport_h = live_vh);
        live_vh
    } else {
        chat_virtualizer::with_leaf_state(leaf_id, |st| st.viewport_h)
    };
    const OVERSCAN_PX: f32 = 900.0;

    let sig_now: usize = s.blocks.iter().map(|b| match b {
        Block::AssistantText { text } => text.len(),
        Block::Thinking { text } => text.len(),
        Block::CodeCell { code, stdout, stderr, result, .. } => code.len() + stdout.len() + stderr.len() + result.len(),
        Block::UserText { text, .. } => text.len(),
        Block::ErrorCard { kind, title, message, detail, .. } => kind.len() + title.len() + message.len() + detail.len(),
        _ => 24,
    }).sum::<usize>() + s.blocks.len() * 97;
    let (sig_changed, is_first_mount) = pls::record_scroll_signature(leaf_id, sig_now);

    // Detect Ctrl+F match navigation (query or selected ordinal changed) so we jump to off-screen matches.
    let mut sel_changed_nav = false;
    if has_active_search {
        let ord = crate::components::chat_search::selected_match_ordinal_for_leaf(leaf_id);
        let nav_sig = SELECTION_NAV_SIG.with(|m| {
            let mut map = m.borrow_mut();
            let prev = map.get(leaf_id).cloned();
            let cur = (search_query.clone(), ord, sel_b_idx.unwrap_or(0));
            map.insert(leaf_id.to_string(), cur.clone());
            if prev.as_ref() != Some(&cur) {
                prev.map(|(pq, po, pi): (String, usize, usize)| pq != cur.0 || po != cur.1 || pi != cur.2).unwrap_or(false)
            } else { false }
        });
        sel_changed_nav = nav_sig;
    }

    let jump_req = pls::scroll_jump_requested(leaf_id);
    let follow_flag = pls::scroll_follow_bottom(leaf_id);
    let off_y_now = f32::from(handle.offset().y);
    let max_y_prev = f32::from(handle.max_offset().y);
    let at_bottom_px = max_y_prev <= 32.0 || (off_y_now + max_y_prev).abs() <= 32.0;

    if jump_req || is_first_mount || (sig_changed && follow_flag) || (follow_flag && !pls::scroll_up_intent(leaf_id) && at_bottom_px) {
        handle.scroll_to_bottom();
        let max_y = f32::from(handle.max_offset().y);
        if max_y > 0.0 {
            handle.set_offset(gpui_kit::point(px(0.), px(-max_y)));
        }
        pls::set_scroll_follow_bottom(leaf_id, true);
        pls::set_scroll_up_intent(leaf_id, false);
        pls::set_scroll_jump_requested(leaf_id, false);
        set_downward_dismissed(leaf_id, false);
    }

    // If Ctrl+F selected a match that is far outside our current pixel position, center the
    // estimated offset of that block so the selected block lands inside the window immediately.
    if let Some(sb) = sel_b_idx.filter(|i| *i < total_blocks) {
        let cur_y = (-f32::from(handle.offset().y)).max(0.0);
        let target_center_y = chat_virtualizer::with_leaf_state(leaf_id, |st| {
            st.model.as_ref().map(|m| m.offset_of(sb)).unwrap_or(0.0)
        });
        let target_scroll = (target_center_y - viewport_h * 0.45).max(0.0);
        if sel_changed_nav || (cur_y - target_scroll).abs() > (viewport_h * 1.5 + 900.0) {
            handle.set_offset(gpui_kit::point(px(0.), px(-target_scroll)));
            pls::set_scroll_follow_bottom(leaf_id, false);
            pls::set_scroll_up_intent(leaf_id, false);
            pls::set_scroll_jump_requested(leaf_id, false);
            set_downward_dismissed(leaf_id, false);
        }
    }

    let use_tail_window = sel_b_idx.is_none()
        && ((pls::scroll_follow_bottom(leaf_id) && !pls::scroll_up_intent(leaf_id)) || is_first_mount);

    let (win_first, win_last, top_spacer_h, bottom_spacer_h) = chat_virtualizer::with_leaf_state(leaf_id, |st| {
        let m = st.model.as_mut().expect("model initialized");
        let vw = if use_tail_window {
            // Bottom-anchored pixel window: ends exactly at total model height so bottom_spacer == 0
            // and tail blocks sit flush at the bottom under `handle.scroll_to_bottom()`.
            let bottom_y = (m.total_height() - viewport_h).max(0.0);
            m.visible_window(bottom_y, viewport_h, OVERSCAN_PX)
        } else {
            let scroll_y = (-f32::from(handle.offset().y)).max(0.0);
            m.visible_window(scroll_y, viewport_h, OVERSCAN_PX)
        };
        st.last_frame_window = vw;
        (vw.first, vw.last_exclusive, vw.top_spacer, vw.bottom_spacer)
    });
    let mut win_first = win_first;
    let mut win_last = win_last;
    let mut top_spacer_h = top_spacer_h;
    let mut bottom_spacer_h = bottom_spacer_h;
    if let Some(sb) = sel_b_idx.filter(|i| *i < total_blocks) {
        if sb < win_first || sb >= win_last {
            let f = win_first.min(sb.saturating_sub(20));
            let l = win_last.max((sb + 21).min(total_blocks)).min((f + 180).max(sb + 1).min(total_blocks));
            let f2 = if l < sb + 1 { sb.saturating_sub(20) } else { f };
            chat_virtualizer::with_leaf_state(leaf_id, |st| {
                let m = st.model.as_ref().unwrap();
                let vw2 = m.range_window(f2, l.max(sb + 1).min(total_blocks));
                win_first = vw2.first;
                win_last = vw2.last_exclusive;
                top_spacer_h = vw2.top_spacer;
                bottom_spacer_h = vw2.bottom_spacer;
                st.last_frame_window = vw2;
            });
        }
    }

    // Note on spacers and flex `gap_3p5` (14px):
    // `HeightModel` stores `(heights[i] + COL_GAP_PX)` per slot, so `offset_of(win_first)` equals
    // the exact y-origin of `block_{win_first}` including all inter-block gaps above it.
    // Hosting the "Load earlier history" pill inside the single top-spacer container keeps
    // `top_spacer_actual + COL_GAP_PX == offset_of(win_first)` (zero button-height drift) and
    // preserves the affine child ordinal mapping:
    //   ord(b_idx) = (b_idx - win_first) + 1  when win_first > 0, else (b_idx - win_first).
    if win_first > 0 {
        let hidden_count = win_first;
        let lid_more = leaf_id.to_string();
        let h = (top_spacer_h - COL_GAP_PX).max(28.0);
        col = col.child(
            div()
                .w_full()
                .h(px(h))
                .min_h(px(0.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_end()
                .pb_1()
                .id(SharedString::from(format!("chat-virt-top-spacer-{}", leaf_id)))
                .child(
                    div()
                        .id(SharedString::from(format!("history-load-earlier-{}", leaf_id)))
                        .cursor_pointer()
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .bg(p.c(&p.bg_elevated))
                        .border_1()
                        .border_color(p.c(&p.border_subtle))
                        .text_size(px(11.))
                        .text_color(p.c(&p.text_secondary))
                        .hover(|s| s)
                        .child(format!("Load earlier history ({} older blocks hidden)", hidden_count))
                        .on_click(cx.listener(move |_this, _ev, _w, cx| {
                            HISTORY_RENDER_BUDGET.with(|m| {
                                let mut map = m.borrow_mut();
                                let cur = map.get(&lid_more).copied().unwrap_or(DEFAULT_HISTORY_RENDER_BLOCKS);
                                map.insert(lid_more.clone(), cur.saturating_add(DEFAULT_HISTORY_RENDER_BLOCKS));
                            });
                            let h = conv_scroll_handle_for(&lid_more);
                            let cur_y = f32::from(h.offset().y);
                            let max_y = f32::from(h.max_offset().y).max(0.0);
                            let new_y = chat_virtualizer::with_leaf_state(&lid_more, |st| {
                                if let Some(m) = st.model.as_ref() {
                                    chat_virtualizer::compute_load_earlier_offset(
                                        m,
                                        st.last_frame_window.first,
                                        cur_y,
                                        max_y,
                                        st.viewport_h,
                                    )
                                } else {
                                    let step = (st.viewport_h * 1.5).max(600.0);
                                    (cur_y + step).clamp(-max_y, 0.0)
                                }
                            });
                            h.set_offset(gpui_kit::point(px(0.), px(new_y)));
                            pls::set_scroll_follow_bottom(&lid_more, false);
                            pls::set_scroll_up_intent(&lid_more, true);
                            cx.notify();
                        })),
                ),
        );
    }
    #[cfg(feature = "test-support")]
    {
        let ov = LEGACY_WINDOW_OVERRIDE_FOR_TEST.with(|c| c.get());
        if ov > 0 {
            win_first = total_blocks.saturating_sub(ov);
            win_last = total_blocks;
            bottom_spacer_h = 0.0;
        }
    }
    let mut consumed_attached_imgs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut seen_spawn_children: std::collections::HashSet<String> = std::collections::HashSet::new();
    RENDERED_BLOCK_COUNTER.with(|c| c.set(0));
    for (b_idx, b_ref) in s.blocks.iter().enumerate() {
        if b_idx < win_first || b_idx >= win_last {
            continue;
        }
        let b: &crate::mock::Block = b_ref;
        let key = block_ui_state_key(&session_key, leaf_id, b_idx);
        let btn_key = format!("{}:{}", leaf_id, b_idx);
        let heal_key = format!("block-render-{}", key);
        let guarded = crate::diagnostics::run_guarded(&heal_key, "block-render", || {
            RENDERED_BLOCK_COUNTER.with(|c| c.set(c.get() + 1));
            let mut __els: Vec<gpui_kit::AnyElement> = Vec::new();
        if !matches!(b, Block::ImageCard { .. }) && !pending_imgs.is_empty() {
            let imgs = std::mem::take(&mut pending_imgs);
            __els.push(gpui_kit::IntoElement::into_any_element(div().w_full().flex().flex_row().flex_wrap().gap_2p5().children(imgs).into_any_element()));
        }
        match b {
            Block::Thinking { text } => {
                if verbosity.show_thinking() {
                    __els.push(gpui_kit::IntoElement::into_any_element(crate::components::thinking_block::thinking_block(&key, text, verbosity.thinking_default_open(), &p, cx)));
                }
            }
            Block::UserText { text, .. } => {
                let u_btns = div().flex().flex_row().gap_1().items_center()
                    .child(crate::components::chat_interaction::reply_block_button_scoped(&btn_key, &key, text, None, &p, cx))
                    .child(crate::components::chat_interaction::copy_block_button_scoped(&btn_key, &key, text, &p, cx));
                // Gather immediately-following user-attached image cards to render under this bubble (right-aligned)
                let mut attached_thumbs: Vec<gpui_kit::AnyElement> = Vec::new();
                let mut peek = b_idx + 1;
                while peek < s.blocks.len() {
                    if let Block::ImageCard { path, caption, dimensions } = &s.blocks[peek] {
                        if caption == "Attached image" {
                            consumed_attached_imgs.insert(peek);
                            let thumb_key = format!("{}-uimg-{}", key, peek);
                            attached_thumbs.push(crate::components::image_view::user_attached_image_thumb(&p, &thumb_key, path, dimensions).into_any_element());
                            peek += 1;
                            continue;
                        }
                    }
                    break;
                }
                let mut bubble_col = div().w_full().flex().flex_col().items_end().gap(px(2.));
                if !text.trim().is_empty() {
                    bubble_col = bubble_col.child(u_btns).child(cards::user_card_selectable(&p, text.as_str(), &key, agent_idx, cx));
                }
                if !attached_thumbs.is_empty() {
                    bubble_col = bubble_col.child(
                        div()
                            .id(SharedString::from(format!("user-attached-imgs-{}", key)))
                            .debug_selector(|| "user-attached-imgs".to_string())
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(6.))
                            .mt(px(2.))
                            .children(attached_thumbs),
                    );
                }
                __els.push(gpui_kit::IntoElement::into_any_element(bubble_col));
            }
            Block::AssistantText { text } => {
                let is_thinking = text.starts_with("[thinking] ");
                if is_thinking && !verbosity.show_thinking() {
                    return __els;
                }
                let msg_key = format!("msg-{}", key);
                let a_btns = div().flex().flex_row().gap_1().items_center()
                    .child(crate::components::chat_interaction::reply_block_button_scoped(&btn_key, &msg_key, text, None, &p, cx))
                    .child(crate::components::chat_interaction::copy_block_button_scoped(&btn_key, &key, text, &p, cx));
                let leaf_ctx = leaf_id.to_string();
                let key_ctx = msg_key.clone();
                let text_ctx = crate::components::markdown::chat_history_cache::shared_block_text(text);
                __els.push(gpui_kit::IntoElement::into_any_element(
                    div().w_full().pl_3p5().flex().flex_col().gap(px(2.))
                        .child(div().flex().flex_row().justify_end().child(a_btns))
                        .child(
                            div().w_full()
                                .on_mouse_down(gpui_kit::MouseButton::Right, cx.listener(move |_t, ev: &gpui_kit::MouseDownEvent, _w, cx| {
                                    crate::components::chat_interaction::open_context_menu_for_block(&leaf_ctx, &key_ctx, text_ctx.as_ref(), f32::from(ev.position.x), f32::from(ev.position.y), agent_idx, None);
                                    cx.notify();
                                }))
                                .child(crate::components::markdown::render_markdown_with_id(&msg_key, text, None, &p, cx))
                        )
                ));
            }
            Block::AgentMessage { direction, peer_name, peer_role, peer_agent_idx, label: _, body, delivery, time } => {
                let props = crate::components::types::AgentMessageProps {
                    card_key: key.clone(),
                    session_idx: agent_idx,
                    expanded: app.expanded_blocks.contains(&key),
                    body: body.clone(),
                    direction_in: direction == "in",
                    peer_name: peer_name.clone(),
                    peer_role: peer_role.clone(),
                    peer_agent_idx: *peer_agent_idx,
                    delivery: delivery.clone(),
                    time: time.clone(),
                };
                __els.push(gpui_kit::IntoElement::into_any_element(cards::agent_message_card(&p, &props, cx).into_any_element()));
            }
            Block::Spawn { child_name, child_agent_idx, task, model } => {
                // Guard against spawn-card flooding from historical transcripts or repeated spawn
                // blocks: render at most one card per distinct child name (or index) per conversation.
                let dedup_key = if !child_name.trim().is_empty() {
                    format!("name:{}", child_name.trim())
                } else {
                    format!("idx:{}", child_agent_idx)
                };
                if !seen_spawn_children.insert(dedup_key) {
                    return __els;
                }
                let spawn_status = app.sessions.get(*child_agent_idx)
                    .map(|cs| match cs.status {
                        crate::mock::AgentStatus::Running => "running",
                        crate::mock::AgentStatus::Idle => "idle",
                        crate::mock::AgentStatus::Inactive => "inactive",
                    })
                    .unwrap_or("unknown");
                cards::set_spawn_card_status(&key, spawn_status);
                let props = crate::components::types::SpawnProps {
                    card_key: key.clone(),
                    child_name: child_name.clone(),
                    task: task.clone(),
                    child_agent_idx: *child_agent_idx,
                    model: model.clone(),
                    expanded: app.expanded_blocks.contains(&key),
                };
                __els.push(gpui_kit::IntoElement::into_any_element(cards::spawn_card(&p, &props, cx).into_any_element()));
            }
            Block::CodeCell { code, status, duration, result, stdout, stderr, persistent_vars, .. } => {
                let expanded = cards::code_cell_is_expanded(&key, app.expanded_blocks.contains(&key) || (crate::components::code_display_prefs::code_expanded_by_default() && verbosity.expand_tool_details()));
                let fields = cards::CodeCellRefProps {
                    card_key: &key,
                    session_idx: agent_idx,
                    code: code.as_str(),
                    status: status.as_str(),
                    duration: duration.as_str(),
                    result: result.as_str(),
                    stdout: stdout.as_str(),
                    stderr: stderr.as_str(),
                    expanded,
                    persistent_vars: persistent_vars.as_slice(),
                };
                __els.push(gpui_kit::IntoElement::into_any_element(cards::code_cell_card_ref(&p, &fields, cx).into_any_element()));
            }
            Block::ImageCard { path, caption, dimensions } => {
                if consumed_attached_imgs.contains(&b_idx) || is_user_attached_image_block(&s.blocks, b_idx) {
                    return __els;
                }
                pending_imgs.push(crate::components::image_view::image_preview_card(&p, &key, path.as_str(), caption.as_str(), dimensions.as_str(), false, cx).into_any_element());
            }
            Block::DiffCard { file, adds, dels, lines } => {
                let props = crate::components::types::DiffProps { file: file.clone(), adds: *adds, dels: *dels, lines: lines.clone() };
                __els.push(gpui_kit::IntoElement::into_any_element(cards::diff_card_with_key(&p, &key, &props).into_any_element()));
            }
            Block::Refinement { summary, scope, edits, time } => {
                __els.push(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(crate::components::refinement_card::refinement_card(&p, &key, summary, scope, edits, time, cx))
                        .into_any_element(),
                );
            }
            Block::ErrorCard { kind, title, message, detail, time } => {
                let global_expanded = app.expanded_blocks.contains(&key);
                __els.push(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(crate::components::error_card::error_card(
                            &p,
                            &key,
                            agent_idx,
                            kind,
                            title,
                            message,
                            detail,
                            time,
                            global_expanded,
                            cx,
                        ))
                        .into_any_element(),
                );
            }
        }
    
            __els
        });
        match guarded {
            crate::diagnostics::HealOutcome::Ok(items) => {
                let wrap = div()
                    .id(scroll_id_2("chat-block", agent_idx, &key))
                    .w_full()
                    .flex()
                    .flex_col()
                    .children(items);
                col = col.child(wrap);
            }
            crate::diagnostics::HealOutcome::TransientRetry { .. } => {
                col = col.child(div().w_full().h(px(16.)));
            }
            crate::diagnostics::HealOutcome::FallbackRecommended { .. } => {
                if let Block::AssistantText { text } = b {
                    let short_txt: String = text.chars().take(2000).collect();
                    col = col.child(div().w_full().text_size(px(12.)).text_color(p.c(&p.text_secondary)).child(short_txt));
                } else {
                    col = col.child(div().w_full().h(px(16.)));
                }
            }
        }
    }
    // Flush any trailing Block::ImageCard batch that had no subsequent non-ImageCard block.
    if !pending_imgs.is_empty() {
        let imgs = std::mem::take(&mut pending_imgs);
        col = col.child(
            div()
                .id(scroll_id_2("chat-trailing-imgs", agent_idx, leaf_id))
                .debug_selector(|| "chat-trailing-imgs".to_string())
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2p5()
                .children(imgs),
        );
    }
    if bottom_spacer_h > 0.5 || win_last < total_blocks {
        let h = bottom_spacer_h.max(1.0);
        col = col.child(
            div().w_full().h(px(h)).min_h(px(0.)).flex_shrink_0()
                .id(SharedString::from(format!("chat-virt-bottom-spacer-{}", leaf_id)))
        );
    }
    LAST_BUILT_BLOCKS.with(|c| c.set(RENDERED_BLOCK_COUNTER.with(|r| r.get())));

    crate::components::code_vars::update_peek_snapshot(app);
    let model_total_h = chat_virtualizer::with_leaf_state(leaf_id, |st| {
        st.model.as_ref().map(|m| m.total_height()).unwrap_or(0.0)
    });
    let off_y = f32::from(handle.offset().y);
    let live_max_y = f32::from(handle.max_offset().y);
    let est_max_y = (model_total_h - viewport_h).max(0.0);
    let effective_max_y = if live_max_y > 1.0 { live_max_y } else { est_max_y };
    let distance_from_bottom = (effective_max_y + off_y).max(0.0);
    let near_bottom_after = effective_max_y <= 1.0 || distance_from_bottom <= 32.0;
    let (mut downward_dismissed, prev_off_y) = get_scroll_pill_state(leaf_id);
    // Detect scrollbar-thumb drag upward (moves offset away from bottom without wheel events).
    if live_max_y > 48.0 && distance_from_bottom > 48.0 && off_y > prev_off_y + 4.0 {
        pls::set_scroll_follow_bottom(leaf_id, false);
        downward_dismissed = false;
    }
    if near_bottom_after && !pls::scroll_up_intent(leaf_id) {
        pls::set_scroll_follow_bottom(leaf_id, true);
        downward_dismissed = false;
    }
    set_scroll_pill_state(leaf_id, downward_dismissed, off_y);
    let show_jump_btn = effective_max_y > 48.0
        && distance_from_bottom > 48.0
        && !pls::scroll_follow_bottom(leaf_id)
        && !downward_dismissed;
    let is_streaming_session = matches!(s.status, AgentStatus::Running);

    // Prepaint callback on `col`: measures every rendered block wrapper's exact height into
    // HeightModel and (when Ctrl+F is open) centers + outlines the selected block.
    let search_leaf = leaf_id.to_string();
    let search_accent = p.c(&p.accent);
    let prepaint_win_first = win_first;
    let prepaint_win_last = win_last;
    let has_prefix_children = win_first > 0;
    let col_with_search = col.on_children_prepainted(move |children_bounds, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let prefix_ord = if has_prefix_children { 1usize } else { 0usize };
            let mut heights_dirty = false;
            let mut delta_above_anchor = 0.0_f32;
            let mut model_total_after = 0.0_f32;
            let mut viewport_h_after = 800.0_f32;
            chat_virtualizer::with_leaf_state(&search_leaf, |st| {
                let Some(m) = st.model.as_mut() else { return; };
                let cur_scroll_y = (-f32::from(conv_scroll_handle_for(&search_leaf).offset().y)).max(0.0);
                let mut sig = 1u64;
                let measurements: Vec<(usize, f32, u64)> = (prepaint_win_first..prepaint_win_last)
                    .filter_map(|b_idx| {
                        let ord = (b_idx - prepaint_win_first) + prefix_ord;
                        let cb = children_bounds.get(ord).copied()?;
                        let h = f32::from(cb.size.height);
                        sig = sig.wrapping_mul(1_000_003);
                        Some((b_idx, h, sig))
                    })
                    .collect();
                let (dirty, delta_above) = m.measure_window_and_anchor_delta(
                    prepaint_win_first,
                    prepaint_win_last,
                    cur_scroll_y,
                    measurements,
                );
                heights_dirty = dirty;
                delta_above_anchor = delta_above;
                model_total_after = m.total_height();
                viewport_h_after = st.viewport_h;
                if has_active_search {
                    let vb = conv_scroll_handle_for(&search_leaf).bounds();
                    if vb.size.height <= px(0.) {
                        return;
                    }
                    let vh = f32::from(vb.size.height);
                    let mut target_bounds = sel_b_idx.and_then(|sb| {
                        if sb < prepaint_win_first || sb >= prepaint_win_last { return None; }
                        let ord = (sb - prepaint_win_first) + prefix_ord;
                        children_bounds.get(ord).copied()
                    });
                    if target_bounds.is_none() && sel_changed_nav {
                        // Scroll immediately to estimated offset of `sb` so next frame renders it.
                        if let Some(sb) = sel_b_idx {
                            let off = m.offset_of(sb);
                            let max_off = f32::from(conv_scroll_handle_for(&search_leaf).max_offset().y).max(0.0);
                            let new_off_y = (-(off - vh * 0.45).max(0.0)).max(-max_off);
                            let h = conv_scroll_handle_for(&search_leaf);
                            h.set_offset(gpui_kit::point(px(0.), px(new_off_y)));
                        }
                        return;
                    }
                    if let Some(cb) = target_bounds.take() {
                        let handle = conv_scroll_handle_for(&search_leaf);
                        let max_y = f32::from(handle.max_offset().y).max(0.0);
                        let cur_off_y = f32::from(handle.offset().y);
                        let ch = f32::from(cb.size.height);
                        let rel_top = f32::from(cb.origin.y - vb.origin.y);
                        let desired_rel_top = if ch < vh - 48.0 { (vh - ch) * 0.5 } else { 20.0 };
                        let mut shift_y = 0.0f32;
                        // Only auto-center on navigation change; never fight user wheel scrolling.
                        let is_far_offscreen = rel_top < -vh * 0.75 || rel_top > vh * 1.75;
                        if sel_changed_nav || is_far_offscreen {
                            let want_delta = desired_rel_top - rel_top;
                            let new_off_y = (cur_off_y + want_delta).clamp(-max_y, 0.0);
                            shift_y = new_off_y - cur_off_y;
                            if shift_y.abs() > 0.25 {
                                handle.set_offset(gpui_kit::point(px(0.), px(new_off_y)));
                            }
                            pls::set_scroll_follow_bottom(&search_leaf, false);
                            pls::set_scroll_up_intent(&search_leaf, false);
                            pls::set_scroll_jump_requested(&search_leaf, false);
                            set_downward_dismissed(&search_leaf, false);
                            window.on_next_frame(|w, _cx| w.refresh());
                        }

                        let x0 = cb.origin.x - px(3.);
                        let y0 = cb.origin.y + px(shift_y) - px(3.);
                        let w = cb.size.width + px(6.);
                        let h = cb.size.height + px(6.);
                        if w > px(0.) && h > px(0.) {
                            let box_bounds = gpui_kit::Bounds { origin: gpui_kit::point(x0, y0), size: gpui_kit::size(w, h) };
                            let inter = box_bounds.intersect(&vb);
                            if inter.size.width > px(0.) && inter.size.height > px(0.) {
                                let mask = Some(window.content_mask());
                                let mut outline = div()
                                    .w(w)
                                    .h(h)
                                    .rounded(px(6.))
                                    .bg(search_accent.alpha(0.10))
                                    .border_1()
                                    .border_color(search_accent.alpha(0.95))
                                    .into_any_element();
                                outline.request_layout(window, cx);
                                window.defer_draw(outline, box_bounds.origin, 50, mask);
                            }
                        }
                    }
                }
            });
            if heights_dirty {
                // Keep the reading anchor block (first visible block at scroll_y) visually stationary
                // when unmeasured overscan blocks above it change height during prepaint measurement.
                if !has_active_search && !pls::scroll_follow_bottom(&search_leaf) && delta_above_anchor.abs() > 1.0 {
                    let h = conv_scroll_handle_for(&search_leaf);
                    let cur_y = f32::from(h.offset().y);
                    let max_y = f32::from(h.max_offset().y)
                        .max((model_total_after - viewport_h_after).max(0.0));
                    let new_y = (cur_y - delta_above_anchor).clamp(-max_y, 0.0);
                    h.set_offset(gpui_kit::point(px(0.), px(new_y)));
                    // Disable tail follow so next frame computes window from corrected offset.
                    pls::set_scroll_up_intent(&search_leaf, true);
                }
                // Ask for one extra paint next frame so spacers / visible window converge to exact measured heights.
                window.on_next_frame(|w, _cx| w.refresh());
            }
        }));
    });

    let lid_scroll = leaf_id.to_string();
    let lid_vh = leaf_id.to_string();
    let scroll_box = div()
        .on_children_prepainted(move |_children_bounds, _w: &mut gpui_kit::Window, _cx: &mut gpui_kit::App| {
            let vb_h = f32::from(conv_scroll_handle_for(&lid_vh).bounds().size.height);
            if vb_h > 32.0 {
                chat_virtualizer::with_leaf_state(&lid_vh, |st| st.viewport_h = vb_h);
            }
        })
        .id(SharedString::from(format!("conv-scroll-{}", leaf_id)))
        .debug_selector({
            let sel = format!("conv-scroll-{}", leaf_id);
            move || sel.clone()
        })
        .w_full().h_full()
        .overflow_y_scroll()
        .track_scroll(&handle)
        .on_scroll(move |ev: &gpui_kit::ScrollEvent, window, cx| {
            let dy = f32::from(ev.delta.pixel_delta(window.line_height()).y);
            if !pls::is_divider_resize_active(&lid_scroll) {
                if dy > 0.5 {
                    pls::set_scroll_follow_bottom(&lid_scroll, false);
                    pls::set_scroll_jump_requested(&lid_scroll, false);
                    pls::set_scroll_up_intent(&lid_scroll, true);
                    set_downward_dismissed(&lid_scroll, false);
                } else if dy < -0.5 {
                    let h = conv_scroll_handle_for(&lid_scroll);
                    let my = f32::from(h.max_offset().y).max(0.0);
                    let oy = f32::from(h.offset().y);
                    let near_bot = my <= 1.0 || (my + oy).max(0.0) <= 48.0;
                    if dy <= -120.0 {
                        pls::set_scroll_up_intent(&lid_scroll, false);
                        set_downward_dismissed(&lid_scroll, true);
                    } else if near_bot {
                        pls::set_scroll_up_intent(&lid_scroll, false);
                        set_downward_dismissed(&lid_scroll, false);
                    }
                }
            }
            // Stop wheel propagation to enclosing panels/modals AFTER our own scroll intent handling.
            // Note: GPUI's built-in scroll listener is registered right after `on_scroll` on the same
            // div, so it runs earlier in bubble `.rev()` and still updates ScrollHandle.
            cx.stop_propagation();
        })
        .child(col_with_search);

    let lid_btn = leaf_id.to_string();
    let jump_sel = format!("jump-bottom-{}", leaf_id);
    let p_hover = p.clone();
    let lid_resize = leaf_id.to_string();
    div()
        .w_full().h_full().relative()
        .on_children_prepainted(move |children_bounds, _w: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            let lid_c = lid_resize.clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let max_w = children_bounds.iter().map(|b| f32::from(b.size.width)).fold(0.0_f32, f32::max);
                if pls::record_viewport_width_change(&lid_c, max_w) {
                    pls::mark_divider_resize_activity(&lid_c);
                    if pls::scroll_follow_bottom(&lid_c) && !pls::scroll_up_intent(&lid_c) {
                        let h = conv_scroll_handle_for(&lid_c);
                        h.scroll_to_bottom();
                        let my = f32::from(h.max_offset().y);
                        if my > 0.0 {
                            h.set_offset(gpui_kit::point(px(0.), px(-my)));
                        }
                    }
                }
            }));
            let _ = cx;
        })
        .child(scroll_box)
        .child(
            gpui_kit::component::scroll::Scrollbar::vertical(&handle)
                .mode(gpui_kit::component::scroll::ScrollbarMode::Always)
        )
        .when(show_jump_btn, |d| {
            let lid_c = lid_btn.clone();
            let jump_sel_c = jump_sel.clone();
            d.child(
                div()
                    .absolute()
                    .bottom(px(14.))
                    .right(px(24.))
                    .id(SharedString::from(format!("jump-bottom-{}", lid_btn)))
                    .debug_selector(move || jump_sel_c.clone())
                    .cursor_pointer()
                    .h(px(28.)).px(px(10.)).rounded_full()
                    .bg(p.c(&p.bg_elevated))
                    .border_1().border_color(p.c(&p.accent))
                    .shadow_md()
                    .flex().flex_row().items_center().justify_center().gap(px(4.))
                    .hover(move |s| s.bg(p_hover.c(&p_hover.bg_hover)))
                    .on_mouse_down(gpui_kit::MouseButton::Left, cx.listener(move |_this, _, _window, cx| {
                        let h = conv_scroll_handle_for(&lid_c);
                        let max_y = f32::from(h.max_offset().y);
                        h.set_offset(gpui_kit::point(px(0.), px(-max_y)));
                        h.scroll_to_bottom();
                        pls::set_scroll_follow_bottom(&lid_c, true);
                        pls::set_scroll_up_intent(&lid_c, false);
                        set_downward_dismissed(&lid_c, false);
                        cx.notify();
                        cx.stop_propagation();
                    }))
                    .when(is_streaming_session, |b| {
                        b.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(p.c(&p.accent)).flex_shrink_0())
                    })
                    .child(icon("chevron-down", 12., p.c(&p.accent)))
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(14.))
                            .text_color(p.c(&p.accent))
                            .child(if is_streaming_session { "New output" } else { "Bottom" }),
                    )
            )
        })
        .into_any_element()
}

#[allow(dead_code)]
struct TraceEventRow {
    icon: &'static str,
    #[allow(dead_code)]
    kind: &'static str,
    summary: String,
    status: String,
    duration: String,
}

/// Real trace stream derived from the session's CodeCell, AgentMessage, Spawn and DiffCard blocks.
#[allow(dead_code)]
pub fn render_trace_panel(app: &PrimeAgentApp, agent_idx: usize, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let _ = cx;
    let p = app.theme().clone();
    let events: Vec<TraceEventRow> = app
        .sessions
        .get(agent_idx)
        .map(|s| {
            s.blocks
                .iter()
                .filter_map(|b| match b {
                    Block::CodeCell { code, status, duration, result, .. } => {
                        let first_line = code.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                        let summary = if status == "error" && !result.is_empty() {
                            first_line.to_string()
                        } else {
                            first_line.to_string()
                        };
                        Some(TraceEventRow {
                            icon: "code",
                            kind: "CodeCell",
                            summary,
                            status: status.clone(),
                            duration: if duration.is_empty() { "--".into() } else { duration.clone() },
                        })
                    }
                    Block::AgentMessage { direction, peer_name, delivery, body, time, .. } => {
                        let preview: String = body.chars().take(90).collect();
                        Some(TraceEventRow {
                            icon: "mail",
                            kind: "AgentMessage",
                            summary: format!("{} {}: {} ({})", direction, peer_name, preview, delivery),
                            status: "".into(),
                            duration: if time.is_empty() { "--".into() } else { time.clone() },
                        })
                    }
                    Block::Spawn { child_name, child_agent_idx, model, .. } => {
                        let child_status = app.sessions.get(*child_agent_idx).map(|cs| match cs.status {
                            AgentStatus::Running => "running",
                            AgentStatus::Idle => "idle",
                            AgentStatus::Inactive => "",
                        }).unwrap_or("");
                        Some(TraceEventRow {
                            icon: "git-fork",
                            kind: "Spawn",
                            summary: format!("Spawned {} ({})", child_name, model),
                            status: child_status.into(),
                            duration: "--".into(),
                        })
                    }
                    Block::DiffCard { file, adds, dels, .. } => Some(TraceEventRow {
                        icon: "file-diff",
                        kind: "DiffCard",
                        summary: format!("{} (+{}, -{})", file, adds, dels),
                        status: "".into(),
                        duration: "--".into(),
                    }),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let mut col = div().w_full().px_3().py_2().flex().flex_col().gap_1();
    if events.is_empty() {
        col = col.child(
            div()
                .id("trace-empty-state")
                .w_full()
                .py_6()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_muted))
                .child("No trace events in this session yet"),
        );
    } else {
        for ev in events {
            let status_col = match ev.status.as_str() {
                "error" => p.c(&p.error),
                "running" => p.c(&p.warning),
                _ => p.c(&p.text_muted),
            };
            col = col.child(
                div()
                    .w_full()
                    .min_h(px(32.))
                    .py_1()
                    .border_b_1()
                    .border_color(p.c(&p.border_subtle))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(crate::icons::icon(ev.icon, 12., p.c(&p.text_secondary)))
                    .child(
                        div()
                            .w(px(12.))
                            .h(px(12.))
                            .flex_shrink_0()
                            .when(ev.status.is_empty(), |d| d.child(crate::icons::icon("circle", 6., p.c(&p.text_faint))))
                            .when(!ev.status.is_empty(), |d| {
                                d.child(div().w(px(6.)).h(px(6.)).ml(px(3.)).mt(px(3.)).rounded_full().bg(status_col))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(p.c(&p.text_secondary))
                            .child(ev.summary),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.))
                            .text_color(p.c(&p.text_muted))
                            .child(ev.duration),
                    )
                    .child(
                        div()
                            .w(px(46.))
                            .flex_shrink_0()
                            .text_right()
                            .text_size(px(10.))
                            .text_color(status_col)
                            .child(ev.status),
                    ),
            );
        }
    }

    div()
        .w_full()
        .h_full()
        .overflow_y_scrollbar_id(scroll_id("trace-scroll", agent_idx))
        .child(col)
        .into_any_element()
}

#[allow(dead_code)]
fn graph_status_label(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Running => "running",
        AgentStatus::Idle => "idle",
        AgentStatus::Inactive => "inactive",
    }
}

#[allow(dead_code)]
fn graph_role_label(role: &AgentRole) -> &'static str {
    match role {
        AgentRole::Root => "root",
        AgentRole::Child => "child",
        AgentRole::Sibling => "sibling",
    }
}

#[allow(dead_code)]
fn render_graph_node_card(
    app: &PrimeAgentApp,
    idx: usize,
    focused_idx: usize,
    depth: usize,
    _is_last_child: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let p = app.theme();
    let Some(s) = app.sessions.get(idx) else {
        return div().into_any_element();
    };
    let is_focus = idx == focused_idx;
    let border_col = if is_focus { p.c(&p.accent) } else { p.c(&p.border_subtle) };
    let dot_col = match s.status {
        AgentStatus::Running => p.c(&p.running),
        AgentStatus::Idle => p.c(&p.idle),
        AgentStatus::Inactive => p.c(&p.text_faint),
    };
    let ctx_text = if s.ctx_label.is_empty() {
        match s.ctx_percent {
            Some(pct) => format!("{}%", pct),
            None => "--%".to_string(),
        }
    } else {
        s.ctx_label.clone()
    };
    let model_text = if s.model.is_empty() { "--".to_string() } else { s.model.clone() };
    let meta_text = format!("{} | {} | {}", graph_role_label(&s.role), graph_status_label(&s.status), ctx_text);

    let card = div()
        .id(SharedString::from(format!("graph-node-{}", idx)))
        .cursor_pointer()
        .w_full()
        .rounded(px(6.))
        .bg(if is_focus { p.c(&p.bg_elevated) } else { p.c(&p.bg_card) })
        .border_1()
        .border_color(border_col)
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.open_session_in_main_pane(idx, cx);
        }))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(dot_col).flex_shrink_0())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.c(&p.text_primary))
                        .child(s.name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family("Maple Mono NF CN")
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_muted))
                        .child(ctx_text),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family("Maple Mono NF CN")
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_secondary))
                        .child(model_text),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_muted))
                        .child(meta_text),
                ),
        );

    // Indent child cards and draw real parent-child connector lines along the left edge.
    if depth == 0 {
        return card.into_any_element();
    }
    let connector_color = p.c(&p.border_strong);
    div()
        .w_full()
        .flex()
        .items_stretch()
        .pl(px((depth.saturating_sub(1)) as f32 * 16.))
        .child(
            div()
                .w(px(16.))
                .flex_shrink_0()
                .border_l_1()
                .border_color(connector_color)
                .flex()
                .items_center()
                .child(div().w_full().h(px(1.)).bg(connector_color)),
        )
        .child(div().flex_1().min_w_0().child(card))
        .into_any_element()
}

#[allow(dead_code)]
fn collect_graph_children(
    parent_indices: &[Option<usize>],
    parent: usize,
) -> Vec<(usize, bool)> {
    let mut kids: Vec<usize> = Vec::new();
    for (i, p_idx) in parent_indices.iter().enumerate() {
        if i == parent {
            continue;
        }
        if *p_idx == Some(parent) {
            kids.push(i);
        }
    }
    let last = kids.len().saturating_sub(1);
    kids.into_iter().enumerate().map(|(i, idx)| (idx, i == last)).collect()
}

#[allow(dead_code)]
fn append_graph_subtree(
    app: &PrimeAgentApp,
    idx: usize,
    focused_idx: usize,
    depth: usize,
    is_last: bool,
    visited: &mut HashSet<usize>,
    out: &mut Vec<AnyElement>,
    cx: &mut Context<PrimeAgentApp>,
) {
    if !visited.insert(idx) || idx >= app.sessions.len() {
        return;
    }
    out.push(render_graph_node_card(app, idx, focused_idx, depth, is_last, cx));
    let parents: Vec<Option<usize>> = app.sessions.iter().map(|s| s.parent_idx).collect();
    for (child_idx, child_last) in collect_graph_children(&parents, idx) {
        append_graph_subtree(app, child_idx, focused_idx, depth + 1, child_last, visited, out, cx);
    }
}

/// Real Agent Spawn topology derived from live `app.sessions` parent/child relationships.
#[allow(dead_code)]
pub fn render_graph_panel(app: &PrimeAgentApp, agent_idx: usize, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let p = app.theme().clone();
    let mut cards: Vec<AnyElement> = Vec::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let n = app.sessions.len();

    // Roots: no parent, or parent index out of range / self-referential.
    let roots: Vec<usize> = app
        .sessions
        .iter()
        .enumerate()
        .filter(|(i, s)| match s.parent_idx {
            None => true,
            Some(p) => p >= n || p == *i,
        })
        .map(|(i, _)| i)
        .collect();

    for (i, r) in roots.iter().enumerate() {
        append_graph_subtree(app, *r, app.focus_agent_idx, 0, i + 1 == roots.len(), &mut visited, &mut cards, cx);
    }
    // Any sessions left unreachable due to cycles are still real sessions; list them without recursion loops.
    for i in 0..n {
        if !visited.contains(&i) {
            append_graph_subtree(app, i, app.focus_agent_idx, 0, true, &mut visited, &mut cards, cx);
        }
    }

    let mut col = div().w_full().p_3().flex().flex_col().gap_2().children(cards);
    if n == 0 {
        col = col.child(
            div()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_muted))
                .child("No agents available"),
        );
    } else if n == 1 {
        col = col.child(
            div()
                .pt_1()
                .text_size(px(11.))
                .text_color(p.c(&p.text_muted))
                .child("No child or sibling agents spawned yet"),
        );
    }

    div()
        .w_full()
        .h_full()
        .overflow_y_scrollbar_id(scroll_id("graph-scroll", agent_idx))
        .child(col)
        .into_any_element()
}

fn first_conversation_leaf_of(node: &TileNode) -> Option<String> {
    match node {
        TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, PaneType::Conversation) => Some(id.clone()),
        TileNode::Leaf { .. } => None,
        TileNode::Split { first, second, .. } => first_conversation_leaf_of(first).or_else(|| first_conversation_leaf_of(second)),
    }
}

/// Replace a leaf with a horizontal split whose second half is a new conversation pane.
/// Returns the new leaf id on success.
pub fn split_leaf_with_node(
    node: &mut TileNode,
    target_id: &str,
    new_leaf_id: String,
    agent_idx: usize,
    horizontal: bool,
) -> bool {
    match node {
        TileNode::Leaf { id, .. } if id == target_id => {
            let old = node.clone();
            *node = TileNode::Split {
                horizontal,
                ratio: 0.5,
                first: Box::new(old),
                second: Box::new(TileNode::Leaf {
                    id: new_leaf_id,
                    pane_type: PaneType::Conversation,
                    agent_idx,
                }),
            };
            true
        }
        TileNode::Leaf { .. } => false,
        TileNode::Split { first, second, .. } => {
            split_leaf_with_node(first, target_id, new_leaf_id.clone(), agent_idx, horizontal)
                || split_leaf_with_node(second, target_id, new_leaf_id, agent_idx, horizontal)
        }
    }
}

pub fn count_leaves(node: &TileNode) -> usize {
    match node {
        TileNode::Leaf { .. } => 1,
        TileNode::Split { first, second, .. } => count_leaves(first) + count_leaves(second),
    }
}

pub fn collect_conversation_leaves(node: &TileNode, out: &mut Vec<(String, usize)>) {
    match node {
        TileNode::Leaf { id, pane_type, agent_idx } if matches!(pane_type, PaneType::Conversation) => {
            out.push((id.clone(), *agent_idx));
        }
        TileNode::Leaf { .. } => {}
        TileNode::Split { first, second, .. } => {
            collect_conversation_leaves(first, out);
            collect_conversation_leaves(second, out);
        }
    }
}

/// Render the fixed 24px connection status row pinned to the bottom of the sidebar column.
pub fn render_bridge_status_bar(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    let p = app.theme();
    let (label, dot_color, status_tip) = if app.bridge_connected {
        ("connected", p.c(&p.success), "Daemon bridge connected".to_string())
    } else {
        let lbl = app.bridge_state_label.to_lowercase();
        if lbl.contains("error") || lbl.contains("fail") || lbl.contains("disconnect") {
            (
                "disconnected",
                p.c(&p.error),
                format!("Daemon bridge status: {}", app.bridge_state_label),
            )
        } else if lbl.contains("connecting") || lbl.contains("daemon start") {
            (
                "connecting",
                p.c(&p.warning),
                format!("Daemon bridge status: {}", app.bridge_state_label),
            )
        } else {
            (
                "pending",
                p.c(&p.idle),
                format!("Daemon bridge status: {}", app.bridge_state_label),
            )
        }
    };
    let settings_hover_bg = p.c(&p.bg_hover);
    div()
        .id("bridge-status-bar")
        .w_full()
        .h(px(24.))
        .px_3()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .flex_shrink_0()
        .bg(p.sidebar_bg())
        .border_t_1()
        .border_color(p.c(&p.border_subtle))
        .child(
            div()
                .id("bridge-status-indicator")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(status_tip.clone()).build(w, cx))
                .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(dot_color).flex_shrink_0())
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_muted))
                        .child(label),
                ),
        )
        .child(div().flex_1())
        .child(
            div()
                .id("sidebar-settings-btn")
                .cursor_pointer()
                .h(px(20.))
                .px_2()
                .rounded(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .hover(move |s| s.bg(settings_hover_bg))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.settings_open = !this.settings_open;
                    cx.notify();
                }))
                .child(icon("sliders", 12., p.c(&p.text_secondary)))
                .child(div().text_size(px(10.5)).text_color(p.c(&p.text_secondary)).child("Settings"))
        )
}


impl PrimeAgentApp {
    pub fn toggle_sidebar_real(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    pub fn focused_leaf_id_real(&self) -> String {
        let Some(tree) = self.bundle.trees.get(self.preset_idx).or_else(|| self.bundle.trees.first()) else {
            return "pane-main".to_string();
        };
        let mut convs: Vec<(String, usize)> = Vec::new();
        collect_conversation_leaves(tree, &mut convs);
        // Match a conversation leaf bound to the currently focused agent.
        if let Some((id, _)) = convs.iter().find(|(id, idx)| {
            self.bound_agent(id, *idx) == self.focus_agent_idx
        }) {
            return id.clone();
        }
        first_conversation_leaf_of(tree).unwrap_or_else(|| "pane-main".to_string())
    }

    pub fn split_focus_pane(&mut self, horizontal: bool, cx: &mut Context<Self>) {
        if !self.sessions.is_empty() {
            let target = self.focused_leaf_id_real();
            let focus_idx = self.focus_agent_idx.min(self.sessions.len() - 1);
            // Prefer opening another real session beside the focused one when one exists.
            let other_idx = self.sessions.iter().position(|s| !std::ptr::eq(s, &self.sessions[focus_idx])).unwrap_or(focus_idx);
            let next_leaf_id = format!("split-{}-{}", if horizontal { "r" } else { "d" }, next_split_serial());
            if let Some(tree) = self.bundle.trees.get_mut(self.preset_idx) {
                if split_leaf_with_node(tree, &target, next_leaf_id.clone(), other_idx, horizontal) {
                    self.bindings.insert(next_leaf_id, other_idx);
                    self.zoomed_leaf = None;
                    cx.notify();
                }
            }
        }
    }

    /// Prune orphaned per-leaf UI state (`pane_local_state`) for leaves that no longer exist
    /// in any layout tree in `self.bundle.trees` (prevents unbounded growth and stale state).
    pub(crate) fn prune_orphaned_pane_local_state(&self) {
        let mut live: HashSet<String> = HashSet::new();
        for t in &self.bundle.trees {
            for id in crate::tile_ops::all_leaf_ids(t) {
                live.insert(id);
            }
        }
        pls::retain_live_leaves(&live);
        FOCUSED_LEAF_STATE.with(|f| {
            let mut g = f.borrow_mut();
            if let Some((ref id, _)) = *g {
                if !live.contains(id) {
                    *g = None;
                }
            }
        });
        SCROLL_PILL_STATE.with(|m| {
            m.borrow_mut().retain(|k, _| live.contains(k));
        });
        chat_virtualizer::retain_live_leaves(&live);
        crate::components::model_selector::retain_trigger_bounds_for_leaves(&live);
        crate::components::error_card::retain_live_leaves(&live);
    }

    pub fn close_focus_pane_real(&mut self, cx: &mut Context<Self>) {
        let target = self.focused_leaf_id_real();
        let Some(tree) = self.bundle.trees.get(self.preset_idx) else { return; };
        if count_leaves(tree) > 1 {
            self.close_leaf(&target, cx);
            self.prune_orphaned_pane_local_state();
        }
    }

    pub fn restore_preset_layout_real(&mut self, cx: &mut Context<Self>) {
        // Restore the current preset's initial clean tree so closed/split panes are recoverable.
        let fresh = crate::state::load_preset_bundle(crate::bundled_assets_vec());
        if let (Some(t), Some(slot)) = (fresh.trees.get(self.preset_idx), self.bundle.trees.get_mut(self.preset_idx)) {
            *slot = t.clone();
        }
        self.zoomed_leaf = None;
        self.prune_orphaned_pane_local_state();
        cx.notify();
    }

    pub fn handle_escape_real(&mut self, cx: &mut Context<Self>) {
    if self.escape_pane_dock(cx) {
        return;
    }
    // Close topmost modal/overlay only, never close several unrelated things at once.
    if crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some()) {
        crate::components::image_view::close_image_modal(cx);
        return;
    }
    if crate::components::rename_modal::rename_modal_is_open() {
        crate::components::rename_modal::close_rename_modal(cx);
        cx.stop_propagation();
        cx.refresh_windows();
        return;
    }
    if crate::components::command_palette::command_palette_is_open() {
        crate::components::command_palette::set_command_palette_open(false);
        cx.refresh_windows();
        return;
    }
    if crate::components::verbosity_pill::is_verbosity_menu_open() {
        crate::components::verbosity_pill::set_verbosity_menu_open(false);
        cx.refresh_windows();
        return;
    }
    if self.settings_open {
        self.settings_open = false;
        cx.notify();
        return;
    }
    if self.open_dropdown.is_some()
        || crate::components::model_selector::is_model_selector_open()
        || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
    {
        self.open_dropdown = None;
        crate::components::composer::close_model_dropdown_state();
        cx.notify();
        return;
    }
    if self.sidebar_menu.is_some() {
        self.sidebar_menu = None;
        cx.notify();
        return;
    }
    if self.zoomed_leaf.is_some() {
        self.zoomed_leaf = None;
        cx.notify();
        return;
    }
}
}

thread_local! {
    static SPLIT_SERIAL: std::cell::Cell<usize> = const { std::cell::Cell::new(1) };
}

fn next_split_serial() -> usize {
    SPLIT_SERIAL.with(|s| {
        let v = s.get();
        s.set(v + 1);
        v
    })
}

#[allow(dead_code)]
static INITIAL_PRESET_TREES: std::sync::OnceLock<Vec<TileNode>> = std::sync::OnceLock::new();

#[allow(dead_code)]
pub fn preset_tree_is_modified(app: &PrimeAgentApp) -> bool {
    let init = INITIAL_PRESET_TREES.get_or_init(|| {
        crate::state::load_preset_bundle(crate::bundled_assets_vec()).trees
    });
    init.get(app.preset_idx).zip(app.bundle.trees.get(app.preset_idx)).map(|(orig, cur)| format!("{:?}", orig) != format!("{:?}", cur)).unwrap_or(false)
}




/// Visible error & recovery banner shown below the title bar whenever an isolated error occurred.
/// Never silently hides errors: the user sees what happened and can click Attempt Recovery,
/// Copy Details, or Dismiss.
pub fn render_error_recovery_banner(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> Option<gpui_kit::AnyElement> {
    let items = crate::diagnostics::soft_error_snapshot();
    let active: Vec<_> = items.into_iter().filter(|e| !e.recovered).collect();
    if active.is_empty() {
        return None;
    }
    let p = app.theme().clone();
    let first = &active[0];
    let mut summary_short: String = first.summary.chars().take(140).collect();
    if first.summary.chars().count() > 140 { summary_short.push_str("..."); }

    let details_for_copy = active.iter().map(|e| format!("{}\n{}", e.summary, e.details)).collect::<Vec<_>>().join("\n\n");

    Some(
        div()
            .w_full()
            .flex_shrink_0()
            .px_3p5()
            .py_1p5()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .bg(alpha_color_bg(&p, 0.14))
            .border_b_1()
            .border_color(p.c(&p.warning))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .flex_1()
                    .child(icon("activity", 13., p.c(&p.warning))) // fallback icon below if info missing
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.5))
                            .text_color(p.c(&p.text_primary))
                            .child(format!("Recovered from error: {}", summary_short)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("err-banner-recover-btn")
                            .cursor_pointer()
                            .px_2p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(p.c(&p.warning))
                            .text_size(px(11.))
                            .text_color(p.c(&p.bg_base))
                            .child("Attempt Recovery")
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                // Real recovery action: clear cached view faults, re-request history & state
                                crate::diagnostics::mark_soft_errors_recovered();
                                let idx = this.focus_agent_idx.min(this.sessions.len().saturating_sub(1));
                                if let Some(sid) = this.session_id_for_agent(idx) {
                                    if let Some(b) = this.bridge.as_ref() {
                                        b.send_rpc_tracked("session.history", serde_json::json!({ "sessionId": sid }), Some(format!("history:{}", sid)));
                                        b.send_rpc_tracked("sessions.list", serde_json::json!({ "refresh": true }), Some("sessions.list.refresh".to_string()));
                                    }
                                }
                                crate::diagnostics::dismiss_all_soft_error_notices();
                                cx.notify();
                                cx.refresh_windows();
                            })),
                    )
                    .child(
                        div()
                            .id("err-banner-copy-btn")
                            .cursor_pointer()
                            .px_2()
                            .py_0p5()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.c(&p.border_subtle))
                            .text_size(px(11.))
                            .text_color(p.c(&p.text_primary))
                            .child("Copy Error Info")
                            .on_click(cx.listener(move |_this, _, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(details_for_copy.clone()));
                            })),
                    )
                    .child(
                        div()
                            .id("err-banner-dismiss-btn")
                            .cursor_pointer()
                            .px_2()
                            .py_0p5()
                            .text_size(px(11.))
                            .text_color(p.c(&p.text_muted))
                            .child("Dismiss")
                            .on_click(cx.listener(move |_this, _, _, cx| {
                                crate::diagnostics::mark_soft_errors_recovered();
                                crate::diagnostics::dismiss_all_soft_error_notices();
                                cx.notify();
                                cx.refresh_windows();
                            })),
                    ),
            )
            .into_any_element(),
    )
}

fn alpha_color_bg(p: &crate::theme::ThemePalette, a: f32) -> gpui_kit::Hsla {
    let mut c = p.c(&p.warning);
    c.a = a;
    c
}

#[cfg(test)]
mod layout_stability_unit_tests {
    use super::*;

    #[test]
    fn user_attached_image_detection_and_trailing_standalone_image() {
        let blocks = vec![
            Block::UserText { text: "see attached".into(), time: "".into() },
            Block::ImageCard { path: "/tmp/a.png".into(), caption: "Attached image".into(), dimensions: "10x10".into() },
            Block::ImageCard { path: "/tmp/b.png".into(), caption: "Attached image".into(), dimensions: "10x10".into() },
            Block::AssistantText { text: "done".into() },
            Block::ImageCard { path: "/tmp/plot.png".into(), caption: "Plot".into(), dimensions: "640x480".into() },
        ];
        assert!(!is_user_attached_image_block(&blocks, 0));
        assert!(is_user_attached_image_block(&blocks, 1));
        assert!(is_user_attached_image_block(&blocks, 2));
        assert!(!is_user_attached_image_block(&blocks, 4), "trailing standalone ImageCard must NOT be skipped as user-attached");
    }

    #[test]
    fn block_ui_state_key_includes_session_scope_and_extracts_leaf_id() {
        let k1 = block_ui_state_key("sess-alpha", "leaf-right", 3);
        let k2 = block_ui_state_key("sess-beta", "leaf-right", 3);
        assert_ne!(k1, k2);
        assert_eq!(
            crate::components::chat_interaction::extract_leaf_id_from_block_key(&k1),
            "leaf-right"
        );
        assert_eq!(
            crate::components::chat_interaction::extract_leaf_id_from_block_key(&format!("msg-{}", k1)),
            "leaf-right"
        );
    }

    #[test]
    fn estimate_block_height_zeros_hidden_thinking_and_duplicate_spawns() {
        let blocks = vec![
            Block::Thinking { text: "secret thoughts".into() },
            Block::AssistantText { text: "[thinking] inline".into() },
            Block::Spawn {
                child_name: "worker-1".into(),
                child_agent_idx: 1,
                task: "run".into(),
                model: "default".into(),
            },
            Block::Spawn {
                child_name: "worker-1".into(),
                child_agent_idx: 1,
                task: "run".into(),
                model: "default".into(),
            },
        ];
        let mut seen = std::collections::HashSet::new();
        assert_eq!(estimate_block_height(&blocks, 0, false, &mut seen), 0.0);
        assert_eq!(estimate_block_height(&blocks, 1, false, &mut seen), 0.0);
        assert!(estimate_block_height(&blocks, 2, false, &mut seen) > 0.0);
        assert_eq!(estimate_block_height(&blocks, 3, false, &mut seen), 0.0);
    }
}

#[cfg(all(test, feature = "test-support"))]
#[path = "components/chat_virtual_tests.rs"]
mod chat_virtual_tests;
