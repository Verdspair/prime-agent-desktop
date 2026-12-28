use crate::icons::icon;

use crate::components::pane_local_state as pls;

fn conv_scroll_handle_for(leaf_id: &str) -> ScrollHandle {
    pls::scroll_handle_for(leaf_id)
}

/// Compute whether the viewport is currently at (or very near) the bottom of the content.

pub fn debug_scroll_metrics(leaf_id: &str) -> (f32, f32, bool) {
    let h = conv_scroll_handle_for(leaf_id);
    let fy = pls::scroll_follow_bottom(leaf_id);
    (f32::from(h.offset().y), f32::from(h.max_offset().y), fy)
}


fn is_scroll_near_bottom(h: &ScrollHandle) -> bool {
    let off_y = f32::from(h.offset().y);
    let max_y = f32::from(h.max_offset().y);
    max_y <= 1.0 || (off_y + max_y).abs() <= 32.0
}
use std::collections::HashSet;
use gpui_kit::{ScrollHandle, relative};

use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::{prelude::*, div, px, Context, AnyElement, IntoElement, SharedString, FontWeight};
use crate::state::{PrimeAgentApp, TileNode, PaneType};
use crate::components::cards;
use crate::components::types::ComposerProps;
use crate::mock::{AgentRole, AgentStatus, Block};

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
    // A conversation leaf is the active input target when its session is focused or it owns the main-focus leaf slot.
    let main_conv_leaf = first_conversation_leaf_of(&app.bundle.trees[app.preset_idx]);
    let is_focused = is_conv && bound_session.is_some() && (
        app.focus_agent_idx == effective_agent_idx
            || app.open_dropdown.as_deref() == Some(id)
            || main_conv_leaf.as_deref() == Some(id)
    );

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

    let mut pane = div().id(SharedString::from(format!("leaf-{}", id)))
        .h_full().min_w_0().min_h_0().overflow_hidden()
        .bg(p.pane_bg()).rounded(px(radius)).border_1()
        .border_color(pane_frame::pane_border_color(&p, is_focused))
        .debug_selector(move || sel_id.clone())
        .flex().flex_col()
        .child(pane_frame::render_pane_header(app, &props, cx));

    if matches!(effective_pt, PaneType::Conversation) {
        let stream: AnyElement = match bound_session {
            Some(s) if !s.blocks.is_empty() => {
                render_conversation_blocks(app, id, effective_agent_idx, cx).into_any_element()
            }
            _ => {
                if let Some(notice) = crate::components::sidebar::optimistic_saved_open_notice() {
                    crate::components::session_loading_view::render_session_loading_view(
                        &notice.name, notice.error.as_deref(), notice.started_at.elapsed().as_secs(), &p,
                    )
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
        let props_c = ComposerProps {
            leaf_id: id.to_string(),
            agent_idx: effective_agent_idx,
            model_name,
            thinking_level: app.thinking_level.clone(),
            ctx_percent: if app.context_visible { ctx_percent } else { None },
            py_mode: app.py_mode,
            is_running,
            attachments: app.attachments.clone(),
            placeholder: "Message agent...  /  type / for commands".into(),
        };
        crate::components::composer::set_rendering_composer_target(id, effective_agent_idx);
        // Decouple dropdown open state from background-polled app.open_dropdown to avoid polling flicker.
        let model_open = crate::components::composer::is_model_dropdown_open_for(id);
        crate::components::composer::sync_composer_render_cache(
            &app.available_models,
            model_open,
        );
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

fn render_budget_for_leaf(leaf_id: &str) -> usize {
    HISTORY_RENDER_BUDGET.with(|m| m.borrow().get(leaf_id).copied().unwrap_or(DEFAULT_HISTORY_RENDER_BLOCKS))
}

fn render_conversation_blocks(app: &PrimeAgentApp, leaf_id: &str, agent_idx: usize, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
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
    let mut col = div().w_full().px_4().py_3p5().flex().flex_col().gap_3p5();

    let mut pending_imgs: Vec<gpui_kit::AnyElement> = Vec::new();
    col = crate::components::chat_search::attach_chat_search_to_column(col, leaf_id, &s.blocks, verbosity.show_thinking(), p.c(&p.accent));

    let mut seen_spawn_children: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Windowed history rendering: cap rendered blocks to the most recent window (preserving
    // absolute b_idx indices so chat_search block-index mapping stays exact). Users can expand
    // older history with the top button, or opening Ctrl+F automatically widens the window.
    let total_blocks = s.blocks.len();
    let mut budget = render_budget_for_leaf(leaf_id);
    if crate::components::chat_search::chat_search_is_open(leaf_id) {
        if let Some(sel_b_idx) = crate::components::chat_search::active_selected_match_for_leaf(leaf_id) {
            let needed = total_blocks.saturating_sub(sel_b_idx).saturating_add(120);
            if needed > budget { budget = needed; }
        }
        budget = budget.max(total_blocks.min(1200));
    }
    let window_start = total_blocks.saturating_sub(budget);
    if window_start > 0 {
        let hidden_count = window_start;
        let lid_more = leaf_id.to_string();
        col = col.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .py_1p5()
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
                            cx.refresh_windows();
                        })),
                ),
        );
    }
    for (b_idx, b_ref) in s.blocks.iter().enumerate() {
        if b_idx < window_start {
            continue;
        }
        let b: &crate::mock::Block = b_ref;
        let key = format!("{}:{}", leaf_id, b_idx);
        let heal_key = format!("block-render-{}:{}", leaf_id, b_idx);
        let guarded = crate::diagnostics::run_guarded(&heal_key, "block-render", || {
            let mut __els: Vec<gpui_kit::AnyElement> = Vec::new();
            
        if b_idx < window_start {
            return __els;
        }
        let b: &crate::mock::Block = b_ref;
        let key = format!("{}:{}", leaf_id, b_idx);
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
                    .child(crate::components::chat_interaction::reply_block_button(&key, text, None, &p, cx))
                    .child(crate::components::chat_interaction::copy_block_button(&key, text, &p, cx));
                __els.push(gpui_kit::IntoElement::into_any_element(
                    div().w_full().flex().flex_col().items_end().gap(px(2.))
                        .child(u_btns)
                        .child(cards::user_card_selectable(&p, text.as_str(), &key, agent_idx, cx))
                ));
            }
            Block::AssistantText { text } => {
                let is_thinking = text.starts_with("[thinking] ");
                if is_thinking && !verbosity.show_thinking() {
                    return __els;
                }
                let a_btns = div().flex().flex_row().gap_1().items_center()
                    .child(crate::components::chat_interaction::reply_block_button(&key, text, None, &p, cx))
                    .child(crate::components::chat_interaction::copy_block_button(&key, text, &p, cx));
                let leaf_ctx = leaf_id.to_string();
                let key_ctx = key.clone();
                let text_ctx = text.clone();
                __els.push(gpui_kit::IntoElement::into_any_element(
                    div().w_full().pl_3p5().flex().flex_col().gap(px(2.))
                        .child(div().flex().flex_row().justify_end().child(a_btns))
                        .child(
                            div().w_full()
                                .on_mouse_down(gpui_kit::MouseButton::Right, cx.listener(move |_t, ev: &gpui_kit::MouseDownEvent, _w, cx| {
                                    crate::components::chat_interaction::open_context_menu_for_block(&leaf_ctx, &key_ctx, &text_ctx, f32::from(ev.position.x), f32::from(ev.position.y), agent_idx, None);
                                    cx.notify();
                                }))
                                .child(crate::components::markdown::render_markdown_with_id(&format!("msg-{}", key), text, None, &p, cx))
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
                let props = crate::components::types::CodeCellProps {
                    card_key: key.clone(),
                    session_idx: agent_idx,
                    code: code.clone(),
                    status: status.clone(),
                    duration: duration.clone(),
                    result: result.clone(),
                    stdout: stdout.clone(),
                    stderr: stderr.clone(),
                    expanded: cards::code_cell_is_expanded(&key, app.expanded_blocks.contains(&key) || (crate::components::code_display_prefs::code_expanded_by_default() && verbosity.expand_tool_details())),
                    persistent_vars: persistent_vars.clone(),
                };
                __els.push(gpui_kit::IntoElement::into_any_element(cards::code_cell_card(&p, &props, cx).into_any_element()));
            }
            Block::ImageCard { path, caption, dimensions } => {
                pending_imgs.push(crate::components::image_view::image_preview_card(&p, &key, path.as_str(), caption.as_str(), dimensions.as_str(), false, cx).into_any_element());
            }
            Block::DiffCard { file, adds, dels, lines } => {
                let props = crate::components::types::DiffProps { file: file.clone(), adds: *adds, dels: *dels, lines: lines.clone() };
                __els.push(gpui_kit::IntoElement::into_any_element(cards::diff_card(&p, &props).into_any_element()));
            }
        }
    
            __els
        });
        match guarded {
            crate::diagnostics::HealOutcome::Ok(items) => {
                for item in items {
                    col = col.child(item);
                }
            }
            crate::diagnostics::HealOutcome::TransientRetry { .. } => {
                // Self-healing: skip only this block for one frame; next frame retries automatically.
            }
            crate::diagnostics::HealOutcome::FallbackRecommended { .. } => {
                // Quarantined component: render cheap plain-text fallback so user still sees content.
                if let Block::AssistantText { text } = b {
                    let short_txt: String = text.chars().take(2000).collect();
                    col = col.child(div().w_full().text_size(px(12.)).text_color(p.c(&p.text_secondary)).child(short_txt));
                }
            }
        }
    }
    if !pending_imgs.is_empty() {
        col = col.child(div().w_full().flex().flex_row().flex_wrap().gap_2p5().children(pending_imgs).into_any_element());
    }

    crate::components::code_vars::update_peek_snapshot(app);
    let handle = conv_scroll_handle_for(leaf_id);

    // Content signature to detect new messages / streaming text growth
    let sig_now: usize = s.blocks.iter().map(|b| match b {
        Block::AssistantText { text } => text.len(),
        Block::Thinking { text } => text.len(),
        Block::CodeCell { code, stdout, stderr, result, .. } => code.len() + stdout.len() + stderr.len() + result.len(),
        Block::UserText { text, .. } => text.len(),
        _ => 24,
    }).sum::<usize>() + s.blocks.len() * 97;

    let (sig_changed, is_first_mount) = pls::record_scroll_signature(leaf_id, sig_now);

    let follow_flag_before = pls::scroll_follow_bottom(leaf_id);
    if (is_first_mount || sig_changed) && (is_first_mount || follow_flag_before) {
        handle.scroll_to_bottom();
        let max_y = f32::from(handle.max_offset().y);
        if max_y > 0.0 {
            handle.set_offset(gpui_kit::point(px(0.), px(-max_y)));
        }
        pls::set_scroll_follow_bottom(leaf_id, true);
    }

    let jump_req = pls::scroll_jump_requested(leaf_id);
    if jump_req {
        handle.scroll_to_bottom();
        let jmax = f32::from(handle.max_offset().y);
        handle.set_offset(gpui_kit::point(px(0.), px(-jmax)));
        pls::set_scroll_follow_bottom(leaf_id, true);
    }

    // Compute jump button visibility from live scroll offset (bottom is negative offset: off_y + max_y == 0).
    let off_y = f32::from(handle.offset().y);
    let max_y_after = f32::from(handle.max_offset().y);
    let near_bottom_after = max_y_after <= 1.0 || (off_y + max_y_after).abs() <= 32.0;
    if near_bottom_after {
        pls::set_scroll_follow_bottom(leaf_id, true);
        pls::set_scroll_up_intent(leaf_id, false);
    }
    let up_intent = pls::scroll_up_intent(leaf_id);
    let show_jump_btn = max_y_after > 32.0 && !near_bottom_after && up_intent;

    let lid_scroll = leaf_id.to_string();
    let scroll_box = div()
        .id(SharedString::from(format!("conv-scroll-{}", leaf_id)))
        .debug_selector({
            let sel = format!("conv-scroll-{}", leaf_id);
            move || sel.clone()
        })
        .w_full().h_full()
        .overflow_y_scroll()
        .track_scroll(&handle)
        .on_scroll(move |ev: &gpui_kit::ScrollEvent, window, cx| {
            // Ignore scroll events generated by layout reflow during pane divider drag/resize:
            // they are not user wheel scrolling and must not cancel bottom follow.
            if pls::is_divider_resize_active(&lid_scroll) {
                return;
            }
            let delta_y = ev.delta.pixel_delta(window.line_height()).y;
            if f32::from(delta_y) > 0.5 {
                pls::set_scroll_follow_bottom(&lid_scroll, false);
                pls::set_scroll_jump_requested(&lid_scroll, false);
                pls::set_scroll_up_intent(&lid_scroll, true);
                cx.refresh_windows();
                window.refresh();
            } else if f32::from(delta_y) < -0.5 {
                pls::set_scroll_up_intent(&lid_scroll, false);
                cx.refresh_windows();
                window.refresh();
            }
        })
        .child(col);

    let lid_btn = leaf_id.to_string();
    let jump_sel = format!("jump-bottom-{}", leaf_id);
    let p_hover = p.clone();
    let lid_resize = leaf_id.to_string();
    div()
        .w_full().h_full().relative()
        .on_children_prepainted(move |children_bounds, _w: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            let lid_c = lid_resize.clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                // Measure widest direct child width (the scroll viewport width reflects current pane width)
                let max_w = children_bounds.iter().map(|b| f32::from(b.size.width)).fold(0.0_f32, f32::max);
                if pls::record_viewport_width_change(&lid_c, max_w) {
                    pls::mark_divider_resize_activity(&lid_c);
                    // During pane resize, keep bottom-locked view anchored to the bottom (after this frame's layout)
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
                    .on_mouse_down(gpui_kit::MouseButton::Left, cx.listener(move |_this, _, window, cx| {
                        let h = conv_scroll_handle_for(&lid_c);
                        let max_y = f32::from(h.max_offset().y);
                        h.set_offset(gpui_kit::point(px(0.), px(-max_y)));
                        h.scroll_to_bottom();
                        pls::set_scroll_follow_bottom(&lid_c, true);
                        pls::set_scroll_up_intent(&lid_c, false);
                        cx.refresh_windows();
                        window.refresh();
                        cx.stop_propagation();
                    }))
                    .child(icon("chevron-down", 12., p.c(&p.accent)))
                    .child(div().text_size(px(11.)).line_height(px(14.)).text_color(p.c(&p.accent)).child("Bottom"))
            )
        })
        .into_any_element()
}

struct TraceEventRow {
    icon: &'static str,
    #[allow(dead_code)]
    kind: &'static str,
    summary: String,
    status: String,
    duration: String,
}

/// Real trace stream derived from the session's CodeCell, AgentMessage, Spawn and DiffCard blocks.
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
        .id(SharedString::from(format!("trace-scroll-{}", agent_idx)))
        .w_full()
        .h_full()
        .overflow_y_scrollbar()
        .child(col)
        .into_any_element()
}

fn graph_status_label(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Running => "running",
        AgentStatus::Idle => "idle",
        AgentStatus::Inactive => "inactive",
    }
}

fn graph_role_label(role: &AgentRole) -> &'static str {
    match role {
        AgentRole::Root => "root",
        AgentRole::Child => "child",
        AgentRole::Sibling => "sibling",
    }
}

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
        .id(SharedString::from(format!("graph-scroll-{}", agent_idx)))
        .w_full()
        .h_full()
        .overflow_y_scrollbar()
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
    let (label, dot_color) = if app.bridge_connected {
        ("connected", 0x34d399)
    } else {
        let lbl = app.bridge_state_label.to_lowercase();
        if lbl.contains("connecting") || lbl.contains("daemon start") {
            ("connecting", 0xfbbf24)
        } else {
            ("pending", 0x94a3b8)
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
        .bg(p.c(&p.bg_sidebar))
        .border_t_1()
        .border_color(p.c(&p.border_subtle))
        .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(gpui_kit::rgb(dot_color)).flex_shrink_0())
        .child(
            div()
                .text_size(px(10.))
                .text_color(p.c(&p.text_muted))
                .child(label)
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
        let tree = &self.bundle.trees[self.preset_idx];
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
            let tree = self.bundle.trees[self.preset_idx].clone();
            if count_leaves(&tree) >= 6 { return; }
            let target = self.focused_leaf_id_real();
            let focus_idx = self.focus_agent_idx.min(self.sessions.len() - 1);
            // Prefer opening another real session beside the focused one when one exists.
            let other_idx = self.sessions.iter().position(|s| !std::ptr::eq(s, &self.sessions[focus_idx])).unwrap_or(focus_idx);
            let next_leaf_id = format!("split-{}-{}", if horizontal { "r" } else { "d" }, next_split_serial());
            if split_leaf_with_node(&mut self.bundle.trees[self.preset_idx], &target, next_leaf_id.clone(), other_idx, horizontal) {
                self.bindings.insert(next_leaf_id, other_idx);
                cx.notify();
            }
        }
    }

    pub fn close_focus_pane_real(&mut self, cx: &mut Context<Self>) {
        let target = self.focused_leaf_id_real();
        let tree = &self.bundle.trees[self.preset_idx];
        if count_leaves(tree) > 1 {
            self.close_leaf(&target, cx);
        }
    }

    pub fn restore_preset_layout_real(&mut self, cx: &mut Context<Self>) {
        // Restore the current preset's initial clean tree so closed/split panes are recoverable.
        let fresh = crate::state::load_preset_bundle(crate::bundled_assets_vec());
        if let Some(t) = fresh.trees.get(self.preset_idx) {
            self.bundle.trees[self.preset_idx] = t.clone();
        }
        self.zoomed_leaf = None;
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
    if self.open_dropdown.is_some() {
        self.open_dropdown = None;
        crate::components::composer::clear_model_dropdown_state();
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

static INITIAL_PRESET_TREES: std::sync::OnceLock<Vec<TileNode>> = std::sync::OnceLock::new();

pub fn preset_tree_is_modified(app: &PrimeAgentApp) -> bool {
    let init = INITIAL_PRESET_TREES.get_or_init(|| {
        crate::state::load_preset_bundle(crate::bundled_assets_vec()).trees
    });
    init.get(app.preset_idx).map(|orig| format!("{:?}", orig) != format!("{:?}", app.bundle.trees[app.preset_idx])).unwrap_or(false)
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
