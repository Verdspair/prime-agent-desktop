use std::collections::HashSet;

use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::{prelude::*, div, px, Context, AnyElement, IntoElement, SharedString, FontWeight};
use crate::state::{PrimeAgentApp, TileNode, PaneType};
use crate::components::cards;
use crate::components::types::ComposerProps;
use crate::mock::{AgentRole, AgentStatus, Block};

pub fn render_node(app: &PrimeAgentApp, node: &TileNode, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    match node {
        TileNode::Split { horizontal, ratio, first, second } => {
            let r: f32 = (*ratio).clamp(0.1, 0.9) as f32;
            let aw = (r * 100.0).max(1.0);
            let bw = ((1.0 - r) * 100.0).max(1.0);

            let a_div = div()
                .flex_basis(px(0.)).flex_grow(aw).flex_shrink(1.0).min_w_0().min_h_0().overflow_hidden()
                .when(*horizontal, |d| d.h_full())
                .when(!*horizontal, |d| d.w_full())
                .flex().flex_col()
                .child(render_node(app, first, cx));

            let b_div = div()
                .flex_basis(px(0.)).flex_grow(bw).flex_shrink(1.0).min_w_0().min_h_0().overflow_hidden()
                .when(*horizontal, |d| d.h_full())
                .when(!*horizontal, |d| d.w_full())
                .flex().flex_col()
                .child(render_node(app, second, cx));

            div()
                .when(*horizontal, |d| d.flex().flex_row().h_full().w_full())
                .when(!*horizontal, |d| d.flex().flex_col().w_full().h_full())
                .min_w_0().min_h_0().overflow_hidden()
                .child(a_div)
                .child(div().when(*horizontal, |d| d.w(px(8.)).h_full()).when(!*horizontal, |d| d.h(px(8.)).w_full()).flex_shrink_0())
                .child(b_div)
                .into_any_element()
        }
        TileNode::Leaf { id, pane_type, agent_idx } => render_leaf(app, id, pane_type, *agent_idx, cx).into_any_element(),
    }
}

fn render_leaf(app: &PrimeAgentApp, id: &str, pane_type: &PaneType, default_agent: usize, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    let p = app.theme().clone();
    let bound_idx = app.bound_agent(id, default_agent);
    let is_conv = matches!(pane_type, PaneType::Conversation);

    use crate::components::pane_frame::{self, PaneFrameProps, ToolTabItem};

    let mut tool_tabs = Vec::new();
    if !is_conv {
        tool_tabs = vec![
            ToolTabItem { pane_type: PaneType::Inspect, label: "Inspect".into() },
            ToolTabItem { pane_type: PaneType::Trace, label: "Trace".into() },
            ToolTabItem { pane_type: PaneType::Graph, label: "Graph".into() },
        ];
    }
    let active_tab = app.leaf_tool_tabs.get(id).copied().unwrap_or(0);
    let effective_pt = if !is_conv {
        tool_tabs.get(active_tab).map(|t| t.pane_type.clone()).unwrap_or(pane_type.clone())
    } else { pane_type.clone() };

    // Unlocked tool slots follow the focused agent; conversation slots and locked tool slots use their bound agent.
    let desired_idx = if !is_conv && !app.locked_leaves.contains(id) {
        app.focus_agent_idx
    } else {
        bound_idx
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
            _ => render_conversation_empty_state(app).into_any_element(),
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
            model_name,
            thinking_level: app.thinking_level.clone(),
            ctx_percent,
            py_mode: app.py_mode,
            is_running,
            attachments: app.attachments.clone(),
            placeholder: "Message agent...  /  type / for commands".into(),
        };
        crate::components::composer::set_rendering_composer_target(id, effective_agent_idx);
        let model_open = app.open_dropdown.as_deref() == Some("composer-model")
            && if crate::components::composer::has_model_dropdown_owner() {
                crate::components::composer::is_model_dropdown_owner(id)
            } else {
                is_focused
            };
        crate::components::composer::sync_composer_render_cache(
            &app.available_models,
            model_open,
        );
        pane = pane
            .child(div().flex_1().w_full().min_w_0().min_h_0().overflow_hidden().child(stream))
            .child(crate::components::composer::render_composer(&p, &props_c, &app.composer, cx));
    } else {
        let body: AnyElement = match effective_pt {
            PaneType::Inspect => crate::components::inspect::render_inspect_for_agent(app, effective_agent_idx, cx).into_any_element(),
            PaneType::Trace => render_trace_panel(app, effective_agent_idx, cx),
            PaneType::Graph => render_graph_panel(app, effective_agent_idx, cx),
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

fn render_conversation_blocks(app: &PrimeAgentApp, leaf_id: &str, agent_idx: usize, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    let p = app.theme();
    let Some(s) = app.sessions.get(agent_idx) else {
        return render_conversation_empty_state(app).into_any_element();
    };
    let mut col = div().w_full().px_4().py_3p5().flex().flex_col().gap_3p5();

    let mut pending_imgs: Vec<gpui_kit::AnyElement> = Vec::new();
    for (b_idx, b_ref) in s.blocks.iter().enumerate() {
        let b: &crate::mock::Block = b_ref;
        let key = format!("{}:{}", leaf_id, b_idx);
        if !matches!(b, Block::ImageCard { .. }) && !pending_imgs.is_empty() {
            let imgs = std::mem::take(&mut pending_imgs);
            col = col.child(div().w_full().flex().flex_row().flex_wrap().gap_2p5().children(imgs).into_any_element());
        }
        match b {
            Block::UserText { text, .. } => {
                col = col.child(cards::user_card(p, text.as_str()).into_any_element());
            }
            Block::AssistantText { text } => {
                col = col.child(div().w_full().pl_3p5().text_size(px(12.5)).line_height(px(20.)).text_color(p.c(&p.text_secondary)).child(text.clone()).into_any_element());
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
                col = col.child(cards::agent_message_card(p, &props, cx).into_any_element());
            }
            Block::Spawn { child_name, child_agent_idx, task, model } => {
                let props = crate::components::types::SpawnProps {
                    card_key: key.clone(),
                    child_name: child_name.clone(),
                    task: task.clone(),
                    child_agent_idx: *child_agent_idx,
                    model: model.clone(),
                    expanded: app.expanded_blocks.contains(&key),
                };
                col = col.child(cards::spawn_card(p, &props, cx).into_any_element());
            }
            Block::CodeCell { code, status, duration, result, stdout, stderr, persistent_vars, .. } => {
                let persistent_vars = persistent_vars.clone();
                let props = crate::components::types::CodeCellProps {
                    card_key: key.clone(),
                    session_idx: agent_idx,
                    code: code.clone(),
                    status: status.clone(),
                    duration: duration.clone(),
                    result: result.clone(),
                    stdout: stdout.clone(),
                    stderr: stderr.clone(),
                    expanded: app.expanded_blocks.contains(&key),
                    persistent_vars,
                };
                col = col.child(cards::code_cell_card(p, &props, cx).into_any_element());
            }
            Block::ImageCard { path, caption, dimensions } => {
                pending_imgs.push(crate::components::image_view::image_preview_card(p, &key, path.as_str(), caption.as_str(), dimensions.as_str(), false, cx).into_any_element());
            }
            Block::DiffCard { file, adds, dels, lines } => {
                let props = crate::components::types::DiffProps { file: file.clone(), adds: *adds, dels: *dels, lines: lines.clone() };
                col = col.child(cards::diff_card(p, &props).into_any_element());
            }
        }
    }
    if !pending_imgs.is_empty() {
        col = col.child(div().w_full().flex().flex_row().flex_wrap().gap_2p5().children(pending_imgs).into_any_element());
    }

    div().id(SharedString::from(format!("conv-scroll-{}", leaf_id)))
        .w_full().h_full().overflow_y_scrollbar()
        .child(col)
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
pub fn render_bridge_status_bar(app: &PrimeAgentApp) -> impl IntoElement {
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
        let mut handled = false;
        if crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some()) {
            crate::components::image_view::close_image_modal(cx);
            return;
        }
        if self.settings_open {
            self.settings_open = false;
            handled = true;
        }
        if self.open_dropdown.is_some() {
            self.open_dropdown = None;
            crate::components::composer::clear_model_dropdown_state();
            handled = true;
        }
        if self.sidebar_menu.is_some() {
            self.sidebar_menu = None;
            handled = true;
        }
        if self.zoomed_leaf.is_some() && !self.settings_open {
            self.zoomed_leaf = None;
            handled = true;
        }
        if handled { cx.notify(); }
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
